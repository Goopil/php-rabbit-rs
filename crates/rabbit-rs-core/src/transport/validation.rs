use super::{
    ExchangeSpec, HeaderValue, Headers, PublishRequest, QueueSpec, TransportError, TransportResult,
};

pub(crate) fn validate_publish_request(request: &PublishRequest) -> TransportResult<()> {
    validate_short_string(&request.exchange, "exchange")?;
    validate_short_string(&request.routing_key, "routing_key")?;
    for (path, value) in [
        ("properties.content_type", &request.properties.content_type),
        (
            "properties.correlation_id",
            &request.properties.correlation_id,
        ),
        ("properties.message_id", &request.properties.message_id),
    ] {
        if let Some(value) = value {
            validate_short_string(value, path)?;
        }
    }
    validate_headers(&request.properties.headers, "properties.headers")
}

pub(crate) const SHORT_STRING_ERROR: &str = "must contain at most 255 UTF-8 bytes and no NUL";

pub(crate) fn is_valid_short_string(value: &str) -> bool {
    u8::try_from(value.len()).is_ok() && !value.as_bytes().contains(&0)
}

pub(crate) fn validate_short_string(value: &str, path: &str) -> TransportResult<()> {
    if !is_valid_short_string(value) {
        return Err(TransportError::config(format!(
            "{path} {SHORT_STRING_ERROR}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_exchange_spec(spec: &ExchangeSpec) -> TransportResult<()> {
    validate_short_string(&spec.name, "exchange.name")?;
    validate_headers(&spec.arguments, "exchange.arguments")
}

pub(crate) fn validate_queue_spec(spec: &QueueSpec) -> TransportResult<()> {
    validate_short_string(&spec.name, "queue.name")?;
    if let Some(exchange) = &spec.dead_letter_exchange {
        validate_short_string(exchange, "queue.dead_letter_exchange")?;
    }
    if let Some(routing_key) = &spec.dead_letter_routing_key {
        validate_short_string(routing_key, "queue.dead_letter_routing_key")?;
    }
    validate_headers(&spec.arguments, "queue.arguments")
}

// Indices follow BTreeMap order; paths are allocated only for rejected values.
pub(crate) fn validate_headers(headers: &Headers, path: &str) -> TransportResult<()> {
    for (index, (name, value)) in headers.iter().enumerate() {
        if !is_valid_short_string(name) {
            return Err(TransportError::config(format!(
                "{path}[{index}].key {SHORT_STRING_ERROR}"
            )));
        }
        if let Err(reason) = validate_header_value(value, 1) {
            return Err(TransportError::config(format!("{path}[{index}].{reason}")));
        }
    }
    Ok(())
}

// Match the newer AMQP codec's nesting bound while supporting older codecs.
pub(crate) const MAX_HEADER_NESTING: usize = 64;

fn validate_header_value(value: &HeaderValue, depth: usize) -> Result<(), String> {
    match value {
        HeaderValue::Array(values) => {
            if depth >= MAX_HEADER_NESTING {
                return Err("nesting exceeds AMQP limit".to_owned());
            }
            for (index, value) in values.iter().enumerate() {
                validate_header_value(value, depth + 1)
                    .map_err(|error| format!("array[{index}].{error}"))?;
            }
        }
        HeaderValue::Table(values) => {
            if depth >= MAX_HEADER_NESTING {
                return Err("nesting exceeds AMQP limit".to_owned());
            }
            for (index, (name, value)) in values.iter().enumerate() {
                if !is_valid_short_string(name) {
                    return Err(format!("table[{index}].key {SHORT_STRING_ERROR}"));
                }
                validate_header_value(value, depth + 1)
                    .map_err(|error| format!("table[{index}].{error}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{QueueKind, TransportErrorKind};

    #[test]
    fn queue_dead_letter_destination_must_be_valid_short_strings() {
        let mut queue = QueueSpec {
            name: "delayed".to_owned(),
            durable: true,
            exclusive: false,
            auto_delete: false,
            kind: QueueKind::Quorum,
            dead_letter_exchange: None,
            dead_letter_routing_key: None,
            message_ttl: None,
            expires: None,
            delivery_limit: None,
            arguments: Headers::new(),
        };

        for field in ["dead_letter_exchange", "dead_letter_routing_key"] {
            for value in [
                "secret".repeat(43),
                "secret\0value".to_owned(),
                "é".repeat(128),
            ] {
                if field == "dead_letter_exchange" {
                    queue.dead_letter_exchange = Some(value.clone());
                } else {
                    queue.dead_letter_routing_key = Some(value.clone());
                }
                let error =
                    validate_queue_spec(&queue).expect_err("invalid dead-letter destination");
                assert_eq!(error.kind(), TransportErrorKind::Configuration);
                assert!(!error.is_recoverable());
                assert!(error.to_string().contains(&format!("queue.{field}")));
                assert!(!error.to_string().contains(&value));
                queue.dead_letter_exchange = None;
                queue.dead_letter_routing_key = None;
            }
        }

        queue.dead_letter_exchange = Some(String::new());
        queue.dead_letter_routing_key = Some("é".repeat(127) + "a");
        validate_queue_spec(&queue).expect("empty exchange and 255-byte routing key are valid");
    }
}
