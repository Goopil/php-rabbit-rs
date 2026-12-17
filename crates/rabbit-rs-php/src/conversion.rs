use std::{borrow::Cow, collections::HashSet, sync::Arc};

use bytes::Bytes;
use ext_php_rs::types::{ArrayKey, ZendHashTable, Zval};
use rabbit_rs_core::{
    config::{Config, ValidatedConfig},
    publisher::{Destination, MessageProperties, PublishRequest, delay::DelayRouter},
    topology::delay::DelayStrategy,
    transport::{HeaderFloat, HeaderValue, PublishHeaders},
};
use serde_json::{Map, Number, Value};
use tokio::time::Instant;

const MAX_CONFIG_DEPTH: usize = 64;
pub(crate) const MAX_BATCH_MESSAGES: usize = 256;
pub(crate) const MAX_BATCH_PAYLOAD_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_HEADER_ENTRIES: usize = 128;
pub(crate) const MAX_HEADER_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TIMEOUT_MS: u64 = 86_400_000;

#[derive(Default)]
struct ConversionBudget {
    payload_bytes: usize,
    header_entries: usize,
    header_bytes: usize,
}

impl ConversionBudget {
    fn add_payload(&mut self, path: &str, bytes: usize) -> Result<(), String> {
        self.payload_bytes = self
            .payload_bytes
            .checked_add(bytes)
            .ok_or_else(|| format!("{path}: payload size overflow"))?;
        if self.payload_bytes > MAX_BATCH_PAYLOAD_BYTES {
            return Err(format!(
                "{path}: cumulative payload exceeds the {MAX_BATCH_PAYLOAD_BYTES} byte limit"
            ));
        }
        Ok(())
    }

    fn add_headers(&mut self, parent_path: &str, entries: usize) -> Result<(), String> {
        self.header_entries = self
            .header_entries
            .checked_add(entries)
            .ok_or_else(|| format!("{parent_path}.headers: header count overflow"))?;
        if self.header_entries > MAX_HEADER_ENTRIES {
            return Err(format!(
                "{parent_path}.headers: exceeds the {MAX_HEADER_ENTRIES} header entry limit"
            ));
        }
        Ok(())
    }

    fn add_header_bytes(
        &mut self,
        parent_path: &str,
        key: Option<&str>,
        bytes: usize,
    ) -> Result<(), String> {
        let location = match key {
            Some(key) => format!("{parent_path}.headers.{key}"),
            None => format!("{parent_path}.headers"),
        };
        self.header_bytes = self
            .header_bytes
            .checked_add(bytes)
            .ok_or_else(|| format!("{location}: header size overflow"))?;
        if self.header_bytes > MAX_HEADER_BYTES {
            return Err(format!(
                "{location}: cumulative headers exceed the {MAX_HEADER_BYTES} byte limit"
            ));
        }
        Ok(())
    }
}

pub struct NativePublish {
    pub broker: Arc<str>,
    pub request: PublishRequest,
    pub retry_after: Option<Instant>,
    pub retry_token: Option<Arc<()>>,
}

pub(crate) fn validated_config(table: &ZendHashTable) -> Result<ValidatedConfig, String> {
    let mut active_arrays = HashSet::new();
    let mut value = array_value(table, "config", 0, &mut active_arrays)?;
    pin_single_broker(&mut value);
    let config: Config = serde_json::from_value(value)
        .map_err(|error| format!("config: invalid structure: {error}"))?;
    config.validate().map_err(|error| error.to_string())
}

/// Pins subscriptions to the sole broker when the pool declares exactly one
/// and the subscription omits the pin: hand-written single-broker configs
/// should not have to repeat the broker name on every subscription. Nothing
/// is injected when the key is present, when there is no sole broker, or
/// when a worker/subscriptions section is malformed (the deserializer
/// reports those with its own actionable path).
fn pin_single_broker(config: &mut Value) {
    let Some(name) = config
        .get("brokers")
        .and_then(Value::as_array)
        .filter(|brokers| brokers.len() == 1)
        .and_then(|brokers| brokers[0].get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let Some(workers) = config.get_mut("workers").and_then(Value::as_array_mut) else {
        return;
    };
    for worker in workers.iter_mut() {
        let Some(subscriptions) = worker
            .get_mut("subscriptions")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for subscription in subscriptions.iter_mut() {
            if let Some(object) = subscription.as_object_mut()
                && !object.contains_key("broker")
            {
                object.insert("broker".to_owned(), Value::String(name.clone()));
            }
        }
    }
}

pub(crate) fn publish(
    table: &ZendHashTable,
    path: &str,
    delay_strategy: &DelayStrategy,
) -> Result<NativePublish, String> {
    publish_with_budget(
        table,
        path,
        &mut ConversionBudget::default(),
        delay_strategy,
    )
}

fn publish_with_budget(
    table: &ZendHashTable,
    path: &str,
    budget: &mut ConversionBudget,
    delay_strategy: &DelayStrategy,
) -> Result<NativePublish, String> {
    // Key validation must not depend on the build profile: a release build
    // silently ignoring a `delay_ms` typo publishes immediately (audit F-19).
    reject_unknown_keys(
        table,
        path,
        &[
            "broker",
            "exchange",
            "routing_key",
            "payload",
            "message_id",
            "content_type",
            "correlation_id",
            "headers",
            "delay_ms",
            "timeout_ms",
        ],
    )?;

    let broker: Arc<str> = required_string(table, "broker", path)?.into();
    let exchange = required_string(table, "exchange", path)?;
    let routing_key = required_string(table, "routing_key", path)?;
    let message_id = required_string(table, "message_id", path)?;
    if message_id.is_empty() {
        return Err(format!("{path}.message_id: must not be empty"));
    }
    if message_id.len() > 255 || message_id.as_bytes().contains(&0) {
        return Err(format!(
            "{path}.message_id: must be at most 255 UTF-8 bytes and contain no NUL"
        ));
    }
    let payload = required_payload(table, path, budget)?;
    let timeout_ms = optional_non_negative_integer(table, "timeout_ms", path)?.unwrap_or(30_000);
    if timeout_ms == 0 {
        return Err(format!("{path}.timeout_ms: must be greater than zero"));
    }
    if timeout_ms > MAX_TIMEOUT_MS {
        return Err(format!(
            "{path}.timeout_ms: exceeds the {MAX_TIMEOUT_MS} millisecond limit"
        ));
    }
    let deadline = Instant::now()
        .checked_add(std::time::Duration::from_millis(timeout_ms))
        .ok_or_else(|| format!("{path}.timeout_ms: deadline overflow"))?;

    let mut properties = MessageProperties::new(message_id);
    properties.content_type = optional_string(table, "content_type", path)?.map(Arc::from);
    properties.correlation_id = optional_string(table, "correlation_id", path)?.map(Arc::from);
    properties.delay_ms = optional_non_negative_integer(table, "delay_ms", path)?;
    properties.headers = optional_headers(table, path, budget)?;

    let destination = Destination::new(exchange, routing_key);
    validate_delay(&properties, &destination, path, delay_strategy)?;

    Ok(NativePublish {
        broker,
        request: PublishRequest::new(destination, payload, properties, deadline),
        retry_after: None,
        retry_token: None,
    })
}

/// Rejects a delay the compiled strategy cannot honor before the publication
/// is accepted: publishing it with an `x-delay` header a normal exchange
/// ignores would deliver the message immediately.
fn validate_delay(
    properties: &MessageProperties,
    destination: &Destination,
    path: &str,
    delay_strategy: &DelayStrategy,
) -> Result<(), String> {
    let Some(delay_ms) = properties.delay_ms else {
        return Ok(());
    };
    if delay_ms == 0 {
        return Ok(());
    }
    let delay_ms = i64::try_from(delay_ms)
        .map_err(|_| format!("{path}.delay_ms: delay exceeds the supported range"))?;
    DelayRouter::route(delay_strategy, destination, delay_ms)
        .map(|_| ())
        .map_err(|error| format!("{path}.delay_ms: {error}"))
}

pub(crate) fn publish_batch(
    table: &ZendHashTable,
    delay_strategy: &DelayStrategy,
) -> Result<Vec<NativePublish>, String> {
    if !is_list(table) {
        return Err("messages: publishBatch expects a list".to_owned());
    }
    if table.len() > MAX_BATCH_MESSAGES {
        return Err(format!(
            "messages: exceeds the {MAX_BATCH_MESSAGES} message limit"
        ));
    }
    let mut budget = ConversionBudget::default();
    let mut publishes = Vec::with_capacity(table.len());
    for (index, (_, value)) in table.iter().enumerate() {
        let path = format!("messages[{index}]");
        let message = value
            .dereference()
            .array()
            .ok_or_else(|| format!("{path}: expected an array"))?;
        publishes.push(publish_with_budget(
            message,
            &path,
            &mut budget,
            delay_strategy,
        )?);
    }
    Ok(publishes)
}

fn value(
    input: &Zval,
    path: &str,
    depth: usize,
    active_arrays: &mut HashSet<usize>,
) -> Result<Value, String> {
    if depth > MAX_CONFIG_DEPTH {
        return Err(format!("{path}: maximum nesting depth exceeded"));
    }

    let input = input.dereference();
    if input.is_null() {
        return Ok(Value::Null);
    }
    if let Some(value) = input.bool() {
        return Ok(Value::Bool(value));
    }
    if let Some(value) = input.long() {
        return Ok(Value::Number(Number::from(value)));
    }
    if let Some(value) = input.double() {
        return Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| format!("{path}: non-finite floating-point value is unsupported"));
    }
    if input.is_string() {
        return input
            .str()
            .map(|value| Value::String(value.to_owned()))
            .ok_or_else(|| format!("{path}: configuration strings must be valid UTF-8"));
    }
    if let Some(array) = input.array() {
        return array_value(array, path, depth, active_arrays);
    }

    Err(format!(
        "{path}: resources, objects, and callable values are unsupported"
    ))
}

fn array_value(
    input: &ZendHashTable,
    path: &str,
    depth: usize,
    active_arrays: &mut HashSet<usize>,
) -> Result<Value, String> {
    let identity = std::ptr::from_ref(input).addr();
    if !active_arrays.insert(identity) {
        return Err(format!("{path}: recursive arrays are unsupported"));
    }

    let result = if is_list(input) {
        input
            .iter()
            .enumerate()
            .map(|(index, (_, item))| {
                value(
                    item,
                    &format!("{path}.{index}"),
                    depth.saturating_add(1),
                    active_arrays,
                )
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array)
    } else {
        let mut object = Map::with_capacity(input.len());
        for (key, item) in input {
            let key = string_key(key, path)?;
            let item_path = format!("{path}.{key}");
            object.insert(
                key,
                value(item, &item_path, depth.saturating_add(1), active_arrays)?,
            );
        }
        Ok(Value::Object(object))
    };

    active_arrays.remove(&identity);
    result
}

pub(crate) fn is_list(input: &ZendHashTable) -> bool {
    input.iter().enumerate().all(|(index, (key, _))| {
        matches!(key, ArrayKey::Long(value) if value == i64::try_from(index).unwrap_or(i64::MAX))
    })
}

pub(crate) fn string_key(key: ArrayKey<'_>, path: &str) -> Result<String, String> {
    match key {
        ArrayKey::String(value) => Ok(value),
        ArrayKey::Str(value) => Ok(value.to_owned()),
        ArrayKey::ZendString(value) => value
            .as_str()
            .map(ToOwned::to_owned)
            .map_err(|_| format!("{path}: array keys must be valid UTF-8 strings")),
        ArrayKey::Long(value) => Err(format!(
            "{path}.{value}: associative configuration arrays require string keys"
        )),
    }
}

fn required<'a>(table: &'a ZendHashTable, key: &str, path: &str) -> Result<&'a Zval, String> {
    table
        .get(key)
        .map(Zval::dereference)
        .ok_or_else(|| format!("{path}.{key}: required field is missing"))
}

fn required_string(table: &ZendHashTable, key: &str, path: &str) -> Result<String, String> {
    required(table, key, path)?
        .str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("{path}.{key}: expected a valid UTF-8 string"))
}

fn optional_string(table: &ZendHashTable, key: &str, path: &str) -> Result<Option<String>, String> {
    let Some(value) = table.get(key).map(Zval::dereference) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    value
        .str()
        .map(|value| Some(value.to_owned()))
        .ok_or_else(|| format!("{path}.{key}: expected a valid UTF-8 string or null"))
}

fn required_payload(
    table: &ZendHashTable,
    path: &str,
    budget: &mut ConversionBudget,
) -> Result<Bytes, String> {
    let value = required(table, "payload", path)?
        .zend_str()
        .ok_or_else(|| format!("{path}.payload: expected a binary PHP string"))?;
    budget.add_payload(&format!("{path}.payload"), value.as_bytes().len())?;
    Ok(Bytes::copy_from_slice(value.as_bytes()))
}

pub(crate) fn optional_non_negative_integer(
    table: &ZendHashTable,
    key: &str,
    path: &str,
) -> Result<Option<u64>, String> {
    let Some(value) = table.get(key).map(Zval::dereference) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let value = value
        .long()
        .ok_or_else(|| format!("{path}.{key}: expected a non-negative integer"))?;
    u64::try_from(value)
        .map(Some)
        .map_err(|_| format!("{path}.{key}: expected a non-negative integer"))
}

fn optional_headers(
    table: &ZendHashTable,
    path: &str,
    budget: &mut ConversionBudget,
) -> Result<PublishHeaders, String> {
    let Some(value) = table.get("headers").map(Zval::dereference) else {
        return Ok(PublishHeaders::new());
    };
    if value.is_null() {
        return Ok(PublishHeaders::new());
    }
    let headers = value
        .array()
        .ok_or_else(|| format!("{path}.headers: expected an associative array"))?;
    budget.add_headers(path, headers.len())?;
    let mut output = PublishHeaders::new();
    for (key, value) in headers {
        let key = match key {
            ArrayKey::Str(key) => Cow::Borrowed(key),
            ArrayKey::String(key) => Cow::Owned(key),
            ArrayKey::ZendString(key) => Cow::Borrowed(
                key.as_str()
                    .map_err(|_| format!("{path}.headers: key must be valid UTF-8"))?,
            ),
            ArrayKey::Long(key) => {
                return Err(format!(
                    "{path}.headers.{key}: integer keys are unsupported"
                ));
            }
        };
        budget.add_header_bytes(path, None, key.len())?;
        let value_path = format!("{path}.headers.{key}");
        let value = header_value(value, &value_path, path, key.as_ref(), budget)?;
        output.insert(key.into_owned(), value);
    }
    Ok(output)
}

fn header_value(
    input: &Zval,
    path: &str,
    parent_path: &str,
    key: &str,
    budget: &mut ConversionBudget,
) -> Result<HeaderValue, String> {
    let input = input.dereference();
    if input.is_null() {
        return Ok(HeaderValue::Void);
    }
    if let Some(value) = input.bool() {
        budget.add_header_bytes(parent_path, Some(key), 1)?;
        return Ok(HeaderValue::Boolean(value));
    }
    if let Some(value) = input.long() {
        budget.add_header_bytes(parent_path, Some(key), size_of::<i64>())?;
        return Ok(HeaderValue::Integer(value));
    }
    if let Some(value) = input.double() {
        let value = HeaderFloat::new(value)
            .map(HeaderValue::Double)
            .ok_or_else(|| format!("{path}: non-finite floating-point value is unsupported"))?;
        budget.add_header_bytes(parent_path, Some(key), size_of::<f64>())?;
        return Ok(value);
    }
    if let Some(value) = input.zend_str() {
        budget.add_header_bytes(parent_path, Some(key), value.as_bytes().len())?;
        return Ok(HeaderValue::Binary(Bytes::copy_from_slice(
            value.as_bytes(),
        )));
    }
    if input.array().is_some() {
        return Err(format!(
            "{path}: nested arrays are unsupported; headers must be flat"
        ));
    }

    Err(format!(
        "{path}: expected null, bool, int, finite float, or string"
    ))
}

pub(crate) fn reject_unknown_keys(
    table: &ZendHashTable,
    path: &str,
    allowed: &[&str],
) -> Result<(), String> {
    for (key, _) in table {
        let key = string_key(key, path)?;
        if !allowed.contains(&key.as_str()) {
            return Err(format!("{path}.{key}: unknown field"));
        }
    }
    Ok(())
}
#[cfg(test)]
mod pin_tests {
    use serde_json::json;

    use super::pin_single_broker;

    #[test]
    fn pins_subscriptions_to_the_sole_broker_when_omitted() {
        let mut config = json!({
            "brokers": [{"name": "main", "hosts": []}],
            "workers": [{
                "name": "worker",
                "subscriptions": [
                    {"name": "jobs", "queue": "jobs", "weight": 1, "prefetch": 16},
                    {"name": "pinned", "broker": "main", "queue": "other", "weight": 1, "prefetch": 16}
                ]
            }]
        });

        pin_single_broker(&mut config);

        assert_eq!(
            config["workers"][0]["subscriptions"][0]["broker"],
            json!("main")
        );
        assert_eq!(
            config["workers"][0]["subscriptions"][1]["broker"],
            json!("main")
        );
    }

    #[test]
    fn leaves_multi_broker_configs_unpinned() {
        let mut config = json!({
            "brokers": [{"name": "main", "hosts": []}, {"name": "other", "hosts": []}],
            "workers": [{
                "name": "worker",
                "subscriptions": [{"name": "jobs", "queue": "jobs", "weight": 1, "prefetch": 16}]
            }]
        });

        pin_single_broker(&mut config);

        assert!(
            config["workers"][0]["subscriptions"][0]
                .get("broker")
                .is_none()
        );
    }
}
