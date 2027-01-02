use std::{pin::Pin, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use lapin::{
    BasicProperties, Channel, Confirmation, Connection, ConnectionProperties,
    options::{
        BasicAckOptions, BasicCancelOptions, BasicConsumeOptions, BasicGetOptions,
        BasicPublishOptions, BasicQosOptions, BasicRejectOptions, ConfirmSelectOptions,
        ExchangeDeclareOptions, ExchangeDeleteOptions, QueueBindOptions, QueueDeclareOptions,
        QueueDeleteOptions, QueuePurgeOptions,
    },
    tcp::OwnedTLSConfig,
    types::{AMQPValue, FieldArray, FieldTable},
};
use url::Url;

use super::validation::{
    validate_exchange_spec, validate_publish_request, validate_queue_spec, validate_short_string,
};
use super::{
    BindingSpec, ConsumerChannel, ConsumerRequest, Delivery, DeliveryStream, ExchangeKind,
    ExchangeSpec, FetchedMessage, HeaderValue, PublishConfirmation, PublishReceipt, PublishRequest,
    PublisherChannel, QueueKind, QueueSpec, ReturnedMessage, TopologyChannel, Transport,
    TransportConnection, TransportError, TransportEvent, TransportResult,
};
use crate::config::{BrokerConfig, Endpoint};

/// Production AMQP 0-9-1 adapter. No Lapin type crosses this module boundary.
#[derive(Clone, Copy, Debug, Default)]
pub struct LapinTransport;

#[async_trait]
impl Transport for LapinTransport {
    async fn connect(
        &self,
        config: &BrokerConfig,
    ) -> TransportResult<Box<dyn TransportConnection>> {
        let properties = ConnectionProperties::default()
            .with_connection_name(format!("rabbit-rs:{}", config.name).into());
        let tls_config = build_tls_config(config)?;
        let mut last_error = None;

        for endpoint in config.hosts() {
            let uri = connection_uri(config, endpoint)?;
            let result = if config.tls.is_enabled() {
                Connection::connect_with_config(
                    uri.as_str(),
                    properties.clone(),
                    tls_config.clone(),
                    lapin::runtime::default_runtime()
                        .map_err(|error| TransportError::connection(error.to_string()))?,
                )
                .await
            } else {
                Connection::connect(uri.as_str(), properties.clone()).await
            };
            match result {
                Ok(connection) => return Ok(Box::new(LapinConnection { inner: connection })),
                Err(error) => last_error = Some(map_lapin_error(error)),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            TransportError::connection(format!(
                "broker '{}' has no endpoint to connect",
                config.name
            ))
        }))
    }
}

struct LapinConnection {
    inner: Connection,
}

/// Maps the lapin connection event stream onto transport events.
///
/// Connection-fatal errors are classified through the connection status (see
/// the comment in `next`); `ConnectionBlocked`/`ConnectionUnblocked` carry
/// the broker's resource-alarm backpressure signal and are informational
/// only — they must never affect the connection lifecycle.
struct LapinEventStream {
    events: Pin<Box<dyn futures_util::Stream<Item = lapin::Event> + Send>>,
    connection_alive: Box<dyn Fn() -> bool + Send>,
}

#[async_trait]
impl super::TransportEventStream for LapinEventStream {
    async fn next(&mut self) -> Option<TransportEvent> {
        loop {
            let event = self.events.as_mut().next().await?;
            match event {
                lapin::Event::ConnectionBlocked(reason) => {
                    return Some(TransportEvent::Blocked(reason));
                }
                lapin::Event::ConnectionUnblocked => return Some(TransportEvent::Unblocked),
                lapin::Event::Error(error) => {
                    // lapin surfaces channel-scoped failures (e.g. a failed
                    // passive declare on an admin channel) on the connection
                    // event stream while the connection itself stays
                    // `Connected`; it flips the connection state *before*
                    // emitting connection-fatal errors. The status is
                    // therefore read at event time: a live connection proves
                    // the failure was channel-scoped and must not tear the
                    // connection down — the owning channel already reports it
                    // to its caller, and `DelayKeepAlive` containment depends
                    // on this.
                    if (self.connection_alive)() {
                        continue;
                    }
                    return Some(TransportEvent::Error(map_event_stream_error(error)));
                }
                // `Connected` and `SendFlow` carry no backpressure or
                // liveness signal relevant to this stream.
                _ => {}
            }
        }
    }
}

#[async_trait]
impl TransportConnection for LapinConnection {
    fn event_stream(&self) -> Box<dyn super::TransportEventStream> {
        let status = self.inner.status().clone();
        Box::new(LapinEventStream {
            events: Box::pin(self.inner.events_listener()),
            connection_alive: Box::new(move || status.connected()),
        })
    }

    async fn open_publisher(&self) -> TransportResult<Box<dyn PublisherChannel>> {
        let channel = self.inner.create_channel().await.map_err(map_lapin_error)?;
        Ok(Box::new(LapinChannel { inner: channel }))
    }

    async fn open_consumer(&self) -> TransportResult<Box<dyn ConsumerChannel>> {
        let channel = self.inner.create_channel().await.map_err(map_lapin_error)?;
        Ok(Box::new(LapinChannel { inner: channel }))
    }

    async fn close(&self) -> TransportResult<()> {
        match self.inner.close(200, "OK".into()).await {
            Ok(()) => Ok(()),
            // Closing an already-dead connection is trivially complete: the
            // socket is gone, so there is nothing left to shut down. Pool
            // shutdown must stay graceful after self-recovery replaced the
            // connection the pool still caches.
            Err(error)
                if matches!(
                    error.kind(),
                    lapin::ErrorKind::InvalidConnectionState(
                        lapin::ConnectionState::Error | lapin::ConnectionState::Closed
                    )
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(map_lapin_error(error)),
        }
    }
}

struct LapinChannel {
    inner: Channel,
}

#[async_trait]
impl TopologyChannel for LapinChannel {
    async fn declare_exchange(&self, spec: &ExchangeSpec) -> TransportResult<()> {
        declare_exchange(&self.inner, spec, false).await
    }

    async fn verify_exchange(&self, spec: &ExchangeSpec) -> TransportResult<()> {
        declare_exchange(&self.inner, spec, true).await
    }

    async fn declare_queue(&self, spec: &QueueSpec) -> TransportResult<()> {
        declare_queue(&self.inner, spec, false).await
    }

    async fn verify_queue(&self, spec: &QueueSpec) -> TransportResult<()> {
        declare_queue(&self.inner, spec, true).await
    }

    async fn bind_queue(&self, spec: &BindingSpec) -> TransportResult<()> {
        bind_queue(&self.inner, spec).await
    }

    async fn queue_size(&self, queue: &str) -> TransportResult<u32> {
        queue_size(&self.inner, queue).await
    }

    async fn purge_queue(&self, queue: &str) -> TransportResult<()> {
        validate_short_string(queue, "queue")?;
        self.inner
            .queue_purge(queue.to_owned().into(), QueuePurgeOptions::default())
            .await
            .map(|_| ())
            .map_err(map_lapin_error)
    }

    async fn delete_queue(&self, queue: &str) -> TransportResult<()> {
        delete_queue(&self.inner, queue).await
    }

    async fn delete_exchange(&self, exchange: &str) -> TransportResult<()> {
        delete_exchange(&self.inner, exchange).await
    }

    async fn get_message(
        &self,
        queue: &str,
        requeue: bool,
    ) -> TransportResult<Option<FetchedMessage>> {
        validate_short_string(queue, "queue")?;
        let Some(message) = self
            .inner
            .basic_get(queue.to_owned().into(), BasicGetOptions::default())
            .await
            .map_err(map_lapin_error)?
        else {
            return Ok(None);
        };
        let delivery = &message.delivery;
        let fetched = FetchedMessage {
            delivery_tag: delivery.delivery_tag,
            exchange: delivery.exchange.to_string(),
            routing_key: delivery.routing_key.to_string(),
            redelivered: delivery.redelivered,
            message_id: delivery
                .properties
                .message_id()
                .as_ref()
                .map(ToString::to_string),
            headers: Arc::new(map_headers(delivery.properties.headers().as_ref())),
            payload: Bytes::from(delivery.data.clone()),
        };
        // Settle before returning so the broker's disposition is already
        // final when the caller inspects the snapshot.
        if requeue {
            self.inner
                .basic_reject(fetched.delivery_tag, BasicRejectOptions { requeue: true })
                .await
                .map_err(map_lapin_error)?;
        } else {
            self.inner
                .basic_ack(fetched.delivery_tag, BasicAckOptions::default())
                .await
                .map_err(map_lapin_error)?;
        }
        Ok(Some(fetched))
    }

    async fn close(&self) -> TransportResult<()> {
        close_channel(&self.inner).await
    }
}

#[async_trait]
impl PublisherChannel for LapinChannel {
    async fn enable_confirms(&self) -> TransportResult<()> {
        self.inner
            .confirm_select(ConfirmSelectOptions::default())
            .await
            .map_err(map_lapin_error)
    }

    async fn publish(&self, request: PublishRequest) -> TransportResult<Box<dyn PublishReceipt>> {
        let properties = publish_properties(&request)?;
        let exchange = request.exchange;
        let routing_key = request.routing_key;
        let confirmation = self
            .inner
            .basic_publish(
                exchange.as_ref().into(),
                routing_key.as_ref().into(),
                BasicPublishOptions {
                    mandatory: request.mandatory,
                    immediate: false,
                },
                &request.payload,
                properties,
            )
            .await
            .map_err(map_lapin_error)?;

        Ok(Box::new(LapinPublishReceipt {
            inner: confirmation,
        }))
    }
}

struct LapinPublishReceipt {
    inner: lapin::PublisherConfirm,
}

#[async_trait]
impl PublishReceipt for LapinPublishReceipt {
    async fn wait(self: Box<Self>) -> TransportResult<PublishConfirmation> {
        match self.inner.await.map_err(map_lapin_error)? {
            Confirmation::Ack(returned) => {
                Ok(PublishConfirmation::Ack(returned.map(map_returned_message)))
            }
            Confirmation::Nack(returned) => Ok(PublishConfirmation::Nack(
                returned.map(map_returned_message),
            )),
            Confirmation::NotRequested => Ok(PublishConfirmation::NotRequested),
        }
    }
}

#[async_trait]
impl ConsumerChannel for LapinChannel {
    async fn set_qos(&self, prefetch: u16) -> TransportResult<()> {
        self.inner
            .basic_qos(prefetch, BasicQosOptions { global: false })
            .await
            .map_err(map_lapin_error)
    }

    async fn cancel(&self, consumer_tag: &str) -> TransportResult<()> {
        validate_short_string(consumer_tag, "consumer_tag")?;
        self.inner
            .basic_cancel(
                lapin::types::ShortString::from(consumer_tag),
                BasicCancelOptions::default(),
            )
            .await
            .map_err(map_lapin_error)
    }

    async fn consume(&self, request: ConsumerRequest) -> TransportResult<Box<dyn DeliveryStream>> {
        validate_short_string(&request.queue, "queue")?;
        validate_short_string(&request.consumer_tag, "consumer_tag")?;
        let consumer = self
            .inner
            .basic_consume(
                request.queue.into(),
                request.consumer_tag.into(),
                BasicConsumeOptions {
                    no_local: false,
                    no_ack: request.no_ack,
                    exclusive: request.exclusive,
                    nowait: false,
                },
                FieldTable::default(),
            )
            .await
            .map_err(map_lapin_error)?;

        Ok(Box::new(LapinDeliveryStream { inner: consumer }))
    }

    async fn ack(&self, delivery_tag: u64, multiple: bool) -> TransportResult<()> {
        self.inner
            .basic_ack(delivery_tag, BasicAckOptions { multiple })
            .await
            .map_err(map_lapin_error)
    }

    async fn reject(&self, delivery_tag: u64, requeue: bool) -> TransportResult<()> {
        self.inner
            .basic_reject(delivery_tag, BasicRejectOptions { requeue })
            .await
            .map_err(map_lapin_error)
    }
}

struct LapinDeliveryStream {
    inner: lapin::Consumer,
}

#[async_trait]
impl DeliveryStream for LapinDeliveryStream {
    async fn next(&mut self) -> Option<TransportResult<Delivery>> {
        self.inner.next().await.map(|result| {
            result.map_or_else(
                |error| Err(map_lapin_error(error)),
                |delivery| {
                    Ok(Delivery {
                        delivery_tag: delivery.delivery_tag,
                        exchange: delivery.exchange.to_string(),
                        routing_key: delivery.routing_key.to_string(),
                        redelivered: delivery.redelivered,
                        message_id: delivery
                            .properties
                            .message_id()
                            .as_ref()
                            .map(ToString::to_string),
                        correlation_id: delivery
                            .properties
                            .correlation_id()
                            .as_ref()
                            .map(ToString::to_string),
                        headers: Arc::new(map_headers(delivery.properties.headers().as_ref())),
                        payload: Bytes::from(delivery.data),
                    })
                },
            )
        })
    }
}

fn build_tls_config(config: &BrokerConfig) -> TransportResult<OwnedTLSConfig> {
    let tls = &config.tls;
    if !tls.is_enabled() {
        return Ok(OwnedTLSConfig::default());
    }

    // The transport is the last line of defense for the TLS contract: callers
    // may bypass `Config::validate` and hand a raw [`BrokerConfig`] to
    // [`LapinTransport::connect`], so the policy is enforced again here.
    // (`verify` needs no re-check: `TlsVerify` has a single valid variant, so
    // the deserializer already rejected everything else.)
    if let Some(server_name) = tls.server_name() {
        let first_host = config
            .hosts()
            .first()
            .map_or(String::new(), |endpoint| endpoint.host().to_owned());
        if server_name != first_host {
            return Err(TransportError::config(format!(
                "brokers.{}.tls.server_name: '{server_name}' overrides the TLS server name, \
                 which the AMQP transport (lapin 4.10) cannot do: SNI is always the connection \
                 host; supported value: '{first_host}'",
                config.name
            )));
        }
    }

    let identity = build_tls_identity(tls)?;
    let cert_chain = match tls.ca_cert() {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|error| {
            TransportError::config(format!(
                "tls.ca_cert: cannot read '{}': {error}",
                path.display()
            ))
        })?),
        None => None,
    };

    Ok(OwnedTLSConfig {
        identity,
        cert_chain,
    })
}

fn build_tls_identity(
    tls: &crate::config::TlsConfig,
) -> TransportResult<Option<lapin::tcp::OwnedIdentity>> {
    let (Some(cert_path), Some(key_path)) = (tls.client_cert(), tls.client_key()) else {
        return Ok(None);
    };

    let pem = std::fs::read(cert_path).map_err(|error| {
        TransportError::config(format!(
            "tls.client_cert: cannot read '{}': {error}",
            cert_path.display()
        ))
    })?;
    let key = std::fs::read(key_path).map_err(|error| {
        TransportError::config(format!(
            "tls.client_key: cannot read '{}': {error}",
            key_path.display()
        ))
    })?;

    Ok(Some(lapin::tcp::OwnedIdentity::PKCS8 { pem, key }))
}

/// Builds the AMQP URI for the given broker endpoint.
///
/// The scheme is `amqps` when TLS is enabled, `amqp` otherwise.
///
/// # Errors
///
/// Returns a [`TransportError`] when the URI cannot be constructed (invalid host, port, username, password, or vhost).
pub fn connection_uri(config: &BrokerConfig, endpoint: &Endpoint) -> TransportResult<Url> {
    validate_short_string(&config.vhost, "brokers[].vhost")?;
    let scheme = if config.tls.is_enabled() {
        "amqps"
    } else {
        "amqp"
    };
    let mut uri = Url::parse(&format!("{scheme}://localhost"))
        .map_err(|error| TransportError::protocol(error.to_string()))?;
    uri.set_host(Some(endpoint.host()))
        .map_err(|error| TransportError::protocol(error.to_string()))?;
    uri.set_port(Some(endpoint.port()))
        .map_err(|()| TransportError::protocol("invalid broker port"))?;
    uri.set_username(config.credentials.username())
        .map_err(|()| TransportError::protocol("invalid broker username"))?;
    uri.set_password(Some(config.credentials.password()))
        .map_err(|()| TransportError::protocol("invalid broker password"))?;
    uri.path_segments_mut()
        .map_err(|()| TransportError::protocol("broker URI cannot contain a vhost"))?
        .clear()
        .push(&config.vhost);
    uri.query_pairs_mut()
        .append_pair("heartbeat", &config.heartbeat.as_secs().to_string())
        // Negotiate a 1 MB frame size (up from the 128 KB default) so larger
        // payloads can be sent in a single frame, reducing per-frame overhead.
        .append_pair("frame_max", "1048576");

    Ok(uri)
}

async fn declare_exchange(
    channel: &Channel,
    spec: &ExchangeSpec,
    passive: bool,
) -> TransportResult<()> {
    validate_exchange_spec(spec)?;
    let mut arguments = FieldTable::default();
    if let ExchangeKind::Delayed(underlying) = &spec.kind {
        arguments.insert(
            "x-delayed-type".into(),
            AMQPValue::LongString(underlying.amqp_type_name().into()),
        );
    }
    for (name, value) in &spec.arguments {
        arguments.insert(name.clone().into(), publish_header_value(value));
    }

    let exchange_type = match &spec.kind {
        ExchangeKind::Direct => lapin::ExchangeKind::Direct,
        ExchangeKind::Fanout => lapin::ExchangeKind::Fanout,
        ExchangeKind::Topic => lapin::ExchangeKind::Topic,
        ExchangeKind::Headers => lapin::ExchangeKind::Headers,
        ExchangeKind::Delayed(_) => lapin::ExchangeKind::Custom("x-delayed-message".into()),
    };

    channel
        .exchange_declare(
            spec.name.clone().into(),
            exchange_type,
            ExchangeDeclareOptions {
                passive,
                durable: spec.durable,
                auto_delete: spec.auto_delete,
                internal: spec.internal,
                nowait: false,
            },
            arguments,
        )
        .await
        .map_err(map_lapin_error)
}

async fn declare_queue(channel: &Channel, spec: &QueueSpec, passive: bool) -> TransportResult<()> {
    validate_queue_spec(spec)?;
    let mut arguments = FieldTable::default();
    if spec.kind == QueueKind::Quorum {
        arguments.insert(
            "x-queue-type".into(),
            AMQPValue::LongString("quorum".into()),
        );
    }
    if let Some(exchange) = &spec.dead_letter_exchange {
        arguments.insert(
            "x-dead-letter-exchange".into(),
            AMQPValue::LongString(exchange.clone().into()),
        );
    }
    if let Some(routing_key) = &spec.dead_letter_routing_key {
        arguments.insert(
            "x-dead-letter-routing-key".into(),
            AMQPValue::LongString(routing_key.clone().into()),
        );
    }
    if let Some(message_ttl) = spec.message_ttl {
        arguments.insert(
            "x-message-ttl".into(),
            AMQPValue::LongUInt(duration_millis(message_ttl)),
        );
    }
    if let Some(expires) = spec.expires {
        arguments.insert(
            "x-expires".into(),
            AMQPValue::LongUInt(duration_millis(expires)),
        );
    }
    if let Some(delivery_limit) = spec.delivery_limit {
        arguments.insert(
            "x-delivery-limit".into(),
            AMQPValue::LongUInt(delivery_limit),
        );
    }
    for (name, value) in &spec.arguments {
        arguments.insert(name.clone().into(), publish_header_value(value));
    }

    channel
        .queue_declare(
            spec.name.clone().into(),
            QueueDeclareOptions {
                passive,
                durable: spec.durable,
                exclusive: spec.exclusive,
                auto_delete: spec.auto_delete,
                nowait: false,
            },
            arguments,
        )
        .await
        .map(|_| ())
        .map_err(map_lapin_error)
}

async fn queue_size(channel: &Channel, queue: &str) -> TransportResult<u32> {
    validate_short_string(queue, "queue")?;
    channel
        .queue_declare(
            queue.to_owned().into(),
            QueueDeclareOptions {
                passive: true,
                durable: false,
                exclusive: false,
                auto_delete: false,
                nowait: false,
            },
            FieldTable::default(),
        )
        .await
        .map(|queue| queue.message_count())
        .map_err(map_lapin_error)
}

fn duration_millis(duration: std::time::Duration) -> u32 {
    u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}

/// Deletes a queue. A missing queue resolves successfully (idempotent
/// deletion). `RabbitMQ` quorum queues — which the synthesized delay queues
/// are — do not support the `if-unused`/`if-empty` flags (hard
/// `NOT_IMPLEMENTED` that also closes the channel), so emptiness must be
/// ensured by the caller; a passive queue size probe cannot establish it.
async fn delete_queue(channel: &Channel, queue: &str) -> TransportResult<()> {
    validate_short_string(queue, "queue")?;
    channel
        .queue_delete(queue.to_owned().into(), QueueDeleteOptions::default())
        .await
        .map(|_| ())
        .map_err(map_lapin_error)
}

/// Deletes an exchange. A missing exchange resolves successfully (idempotent
/// deletion), mirroring [`delete_queue`].
async fn delete_exchange(channel: &Channel, exchange: &str) -> TransportResult<()> {
    validate_short_string(exchange, "exchange")?;
    channel
        .exchange_delete(exchange.to_owned().into(), ExchangeDeleteOptions::default())
        .await
        .map_err(map_lapin_error)
}

async fn bind_queue(channel: &Channel, spec: &BindingSpec) -> TransportResult<()> {
    validate_short_string(&spec.queue, "queue")?;
    validate_short_string(&spec.exchange, "exchange")?;
    validate_short_string(&spec.routing_key, "routing_key")?;
    channel
        .queue_bind(
            spec.queue.clone().into(),
            spec.exchange.clone().into(),
            spec.routing_key.clone().into(),
            QueueBindOptions::default(),
            FieldTable::default(),
        )
        .await
        .map_err(map_lapin_error)
}

async fn close_channel(channel: &Channel) -> TransportResult<()> {
    channel
        .close(200, "OK".into())
        .await
        .map_err(map_lapin_error)
}

pub(crate) fn publish_properties(request: &PublishRequest) -> TransportResult<BasicProperties> {
    validate_publish_request(request)?;
    let mut properties = BasicProperties::default();
    if request.properties.persistent {
        properties = properties.with_delivery_mode(2);
    }
    // Each property materializes exactly one owned short-string here — the
    // only conversion allocation on the publish path, since the transport
    // request shares the caller's `Arc<str>` instead of re-owning the value.
    if let Some(content_type) = &request.properties.content_type {
        properties = properties.with_content_type(content_type.as_ref().into());
    }
    if let Some(correlation_id) = &request.properties.correlation_id {
        properties = properties.with_correlation_id(correlation_id.as_ref().into());
    }
    if let Some(message_id) = &request.properties.message_id {
        properties = properties.with_message_id(message_id.as_ref().into());
    }
    let mut headers = FieldTable::default();
    for (name, value) in &request.properties.headers {
        headers.insert(name.clone().into(), publish_header_value(value));
    }
    if let Some(delay_ms) = request.properties.delay_ms {
        headers.insert(
            "x-delay".into(),
            AMQPValue::LongLongInt(i64::try_from(delay_ms).unwrap_or(i64::MAX)),
        );
    }
    if !request.properties.headers.is_empty() || request.properties.delay_ms.is_some() {
        properties = properties.with_headers(headers);
    }
    Ok(properties)
}

fn publish_header_value(value: &HeaderValue) -> AMQPValue {
    match value {
        HeaderValue::Void => AMQPValue::Void,
        HeaderValue::Boolean(value) => AMQPValue::Boolean(*value),
        HeaderValue::Integer(value) => AMQPValue::LongLongInt(*value),
        HeaderValue::Double(value) => AMQPValue::Double(value.get()),
        HeaderValue::Binary(value) => AMQPValue::LongString(value.to_vec().into()),
        HeaderValue::Array(values) => AMQPValue::FieldArray(FieldArray::from(
            values.iter().map(publish_header_value).collect::<Vec<_>>(),
        )),
        HeaderValue::Table(values) => {
            let mut table = FieldTable::default();
            for (name, value) in values {
                table.insert(name.clone().into(), publish_header_value(value));
            }
            AMQPValue::FieldTable(table)
        }
        HeaderValue::Decimal { scale, value } => {
            AMQPValue::DecimalValue(lapin::types::DecimalValue {
                scale: *scale,
                value: *value,
            })
        }
    }
}

fn map_headers(headers: Option<&FieldTable>) -> super::Headers {
    headers.map_or_else(super::Headers::new, |headers| {
        headers
            .into_iter()
            .filter_map(|(name, value)| {
                map_header_value(value).map(|value| (name.to_string(), value))
            })
            .collect()
    })
}

fn map_header_value(value: &AMQPValue) -> Option<HeaderValue> {
    match value {
        AMQPValue::Boolean(value) => Some(HeaderValue::Boolean(*value)),
        AMQPValue::ShortShortInt(value) => Some(HeaderValue::Integer(i64::from(*value))),
        AMQPValue::ShortShortUInt(value) => Some(HeaderValue::Integer(i64::from(*value))),
        AMQPValue::ShortInt(value) => Some(HeaderValue::Integer(i64::from(*value))),
        AMQPValue::ShortUInt(value) => Some(HeaderValue::Integer(i64::from(*value))),
        AMQPValue::LongInt(value) => Some(HeaderValue::Integer(i64::from(*value))),
        AMQPValue::LongUInt(value) => Some(HeaderValue::Integer(i64::from(*value))),
        AMQPValue::LongLongInt(value) => Some(HeaderValue::Integer(*value)),
        AMQPValue::Float(value) => {
            super::HeaderFloat::new(f64::from(*value)).map(HeaderValue::Double)
        }
        AMQPValue::Double(value) => super::HeaderFloat::new(*value).map(HeaderValue::Double),
        AMQPValue::ShortString(value) => Some(HeaderValue::Binary(Bytes::copy_from_slice(
            value.as_str().as_bytes(),
        ))),
        AMQPValue::LongString(value) => Some(HeaderValue::Binary(Bytes::copy_from_slice(
            value.as_bytes(),
        ))),
        AMQPValue::Timestamp(value) => i64::try_from(*value).ok().map(HeaderValue::Integer),
        AMQPValue::FieldArray(values) => values
            .as_slice()
            .iter()
            .map(map_header_value)
            .collect::<Option<Vec<_>>>()
            .map(HeaderValue::Array),
        AMQPValue::FieldTable(values) => Some(HeaderValue::Table(map_headers(Some(values)))),
        AMQPValue::ByteArray(value) => Some(HeaderValue::Binary(Bytes::copy_from_slice(
            value.as_slice(),
        ))),
        AMQPValue::Void => Some(HeaderValue::Void),
        AMQPValue::DecimalValue(decimal) => Some(HeaderValue::Decimal {
            scale: decimal.scale,
            value: decimal.value,
        }),
    }
}

fn map_returned_message(message: lapin::message::BasicReturnMessage) -> ReturnedMessage {
    let lapin::message::BasicReturnMessage {
        delivery,
        reply_code,
        reply_text,
    } = message;

    ReturnedMessage {
        reply_code,
        reply_text: reply_text.to_string(),
        exchange: delivery.exchange.to_string(),
        routing_key: delivery.routing_key.to_string(),
        payload: Bytes::from(delivery.data),
    }
}

/// Maps an event-stream lapin failure once the connection is down.
///
/// The connection's death is the event being reported, so the surfaced error
/// must keep the loss retryable: a channel-scoped 404/406 queued just before
/// the death (a passive keep-alive declare, a refused consume) was already
/// reported to its owning caller, and classifying the stale copy permanent
/// would fail the pool on what is only a socket loss. Refused-permission
/// verdicts (403, 530) keep their authentication classification, matching
/// [`map_lapin_error`].
fn map_event_stream_error(error: lapin::Error) -> TransportError {
    let message = error.to_string();
    let authentication = matches!(error.kind(), lapin::ErrorKind::AuthProviderError(_))
        || matches!(
            error.kind(),
            lapin::ErrorKind::ProtocolError(protocol)
                if matches!(protocol.get_id(), 403 | 530)
        );
    let recoverable = error.can_be_recovered();
    drop(error);

    if authentication {
        TransportError::authentication(message)
    } else if recoverable {
        TransportError::connection(message)
    } else {
        TransportError::protocol(message)
    }
}

/// Maps a lapin operation failure onto the stability-oriented transport
/// classification.
///
/// AMQP conditions recovery can never fix stay non-recoverable: refused
/// permissions (403) and not-allowed commands (530) classify as
/// [`TransportErrorKind::Authentication`], while missing topology (404) and
/// incompatible arguments (406) classify as [`TransportErrorKind::Protocol`] —
/// reconnecting and re-declaring hits the same verdict forever, so both must
/// fail the pool instead of looping recovery (the "406 storm" class, #79).
/// Everything else keeps lapin's own recoverability answer.
///
/// Protocol exceptions also carry their AMQP reply code on the mapped error
/// ([`TransportError::protocol_code`]) so callers can classify by code
/// instead of matching broker- and client-dependent Display text.
///
/// Passive declares (`verify_*`) can legitimately observe 404 from callers
/// that probe existence — the delay keep-alive tick and the delay sweep treat
/// the error themselves and never route it through recovery, so the permanent
/// classification does not affect them. Active declares are create-if-missing
/// and never raise 404, so the lazily-declared TTL bucket queues keep their
/// create-if-missing semantics.
fn map_lapin_error(error: lapin::Error) -> TransportError {
    let message = error.to_string();
    let mut protocol_code = None;
    let (authentication, permanent_topology) = match error.kind() {
        lapin::ErrorKind::AuthProviderError(_) => (true, false),
        lapin::ErrorKind::ProtocolError(protocol) => {
            protocol_code = Some(protocol.get_id());
            match protocol.get_id() {
                403 | 530 => (true, false),
                404 | 406 => (false, true),
                _ => (false, false),
            }
        }
        _ => (false, false),
    };
    let recoverable = error.can_be_recovered();
    drop(error);

    if authentication {
        TransportError::authentication(message)
    } else if permanent_topology {
        match protocol_code {
            Some(code) => TransportError::protocol_with_code(code, message),
            None => TransportError::protocol(message),
        }
    } else if recoverable {
        TransportError::connection(message)
    } else {
        match protocol_code {
            Some(code) => TransportError::protocol_with_code(code, message),
            None => TransportError::protocol(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use bytes::Bytes;
    use lapin::protocol::{AMQPError, AMQPErrorKind, AMQPSoftError};
    use lapin::tcp::OwnedTLSConfig;
    use lapin::types::{AMQPValue, FieldTable};

    use super::{
        LapinEventStream, build_tls_config, connection_uri, map_header_value, map_headers,
        map_lapin_error, publish_header_value, publish_properties, validate_exchange_spec,
        validate_queue_spec,
    };
    use crate::config::{BrokerConfig, Credentials, Endpoint, TlsConfig, TlsVerify};
    use crate::transport::TransportEventStream;
    use crate::transport::validation::MAX_HEADER_NESTING;
    use crate::transport::{HeaderFloat, HeaderValue, PublishProperties, PublishRequest};

    fn protocol_error(kind: AMQPErrorKind, message: &str) -> lapin::Error {
        lapin::Error::from(lapin::ErrorKind::ProtocolError(AMQPError::new(
            kind,
            message.into(),
        )))
    }

    #[tokio::test]
    async fn channel_scoped_errors_do_not_kill_a_live_connection() {
        let mut stream = LapinEventStream {
            events: Box::pin(futures_util::stream::iter(vec![lapin::Event::Error(
                protocol_error(
                    AMQPErrorKind::Soft(AMQPSoftError::NOTFOUND),
                    "no queue 'rabbit-rs.delay.x' in vhost '/'",
                ),
            )])),
            connection_alive: Box::new(|| true),
        };

        assert!(
            stream.next().await.is_none(),
            "a channel-scoped failure must not be reported as a connection loss"
        );
    }

    #[tokio::test]
    async fn connection_refusals_surface_once_the_connection_is_down() {
        let mut stream = LapinEventStream {
            events: Box::pin(futures_util::stream::iter(vec![lapin::Event::Error(
                protocol_error(
                    AMQPErrorKind::Soft(AMQPSoftError::ACCESSREFUSED),
                    "vhost access refused",
                ),
            )])),
            connection_alive: Box::new(|| false),
        };

        let event = stream
            .next()
            .await
            .expect("a connection.close refusal must surface");
        let crate::transport::TransportEvent::Error(error) = event else {
            panic!("a refusal must surface as a transport error");
        };

        assert_eq!(
            error.kind(),
            crate::transport::TransportErrorKind::Authentication
        );
    }

    /// `NOT_FOUND` (404) and `PRECONDITION_FAILED` (406) are topology verdicts a
    /// reconnect can never heal: re-declaring hits the same missing queue or
    /// the same argument mismatch forever. Both must classify permanent, like
    /// the refused-permission ids before them — the recovery-level "406
    /// storm" class the project eliminated for delay queues (#79).
    #[test]
    fn not_found_and_precondition_failed_classify_permanent() {
        let precondition_failed = map_lapin_error(protocol_error(
            AMQPErrorKind::Soft(AMQPSoftError::PRECONDITIONFAILED),
            "PRECONDITION_FAILED - inequivalent arg 'x-queue-type' for queue 'jobs' in vhost '/': received none but current is the value 'quorum'",
        ));
        assert!(
            !precondition_failed.is_recoverable(),
            "a 406 argument mismatch must not be retried by reconnecting"
        );
        assert_eq!(
            precondition_failed.kind(),
            crate::transport::TransportErrorKind::Protocol
        );

        let not_found = map_lapin_error(protocol_error(
            AMQPErrorKind::Soft(AMQPSoftError::NOTFOUND),
            "NOT_FOUND - no queue 'jobs' in vhost '/'",
        ));
        assert!(
            !not_found.is_recoverable(),
            "a 404 missing-topology verdict must not be retried by reconnecting"
        );
        assert_eq!(
            not_found.kind(),
            crate::transport::TransportErrorKind::Protocol
        );

        // The refused-permission classification is unchanged (regression).
        let access_refused = map_lapin_error(protocol_error(
            AMQPErrorKind::Soft(AMQPSoftError::ACCESSREFUSED),
            "ACCESS_REFUSED - no read permission on queue 'jobs'",
        ));
        assert_eq!(
            access_refused.kind(),
            crate::transport::TransportErrorKind::Authentication
        );
    }

    #[tokio::test]
    async fn blocked_events_surface_with_the_broker_reason() {
        let mut stream = LapinEventStream {
            events: Box::pin(futures_util::stream::iter(vec![
                lapin::Event::ConnectionBlocked("memory alarm triggered".into()),
            ])),
            connection_alive: Box::new(|| true),
        };

        let event = stream.next().await.expect("a blocked event must surface");
        let crate::transport::TransportEvent::Blocked(reason) = event else {
            panic!("blocked must surface with a reason, got {event:?}");
        };

        assert_eq!(reason, "memory alarm triggered");
    }

    #[tokio::test]
    async fn unblocked_events_surface() {
        let mut stream = LapinEventStream {
            events: Box::pin(futures_util::stream::iter(vec![
                lapin::Event::ConnectionUnblocked,
            ])),
            connection_alive: Box::new(|| false),
        };

        let event = stream
            .next()
            .await
            .expect("an unblocked event must surface");

        assert!(matches!(event, crate::transport::TransportEvent::Unblocked));
    }

    #[tokio::test(start_paused = true)]
    async fn errors_surface_again_once_the_connection_dies_mid_stream() {
        let alive = Arc::new(AtomicBool::new(true));
        let events_alive = alive.clone();
        let stream_alive = alive.clone();

        let events =
            futures_util::stream::unfold((0u8, events_alive), |(step, alive)| async move {
                match step {
                    0 => Some((
                        lapin::Event::Error(protocol_error(
                            AMQPErrorKind::Soft(AMQPSoftError::NOTFOUND),
                            "no queue 'rabbit-rs.delay.x' in vhost '/'",
                        )),
                        (1, alive),
                    )),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Some((
                            lapin::Event::Error(protocol_error(
                                AMQPErrorKind::Soft(AMQPSoftError::NOTFOUND),
                                "second channel failure after the connection died",
                            )),
                            (2, alive),
                        ))
                    }
                    _ => None,
                }
            });
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            alive.store(false, Ordering::Relaxed);
        });

        let mut stream = LapinEventStream {
            events: Box::pin(events),
            connection_alive: Box::new(move || stream_alive.load(Ordering::Relaxed)),
        };

        let event = stream
            .next()
            .await
            .expect("errors must surface again once the connection is down");
        let crate::transport::TransportEvent::Error(error) = event else {
            panic!("a connection-fatal error must surface as a transport error");
        };
        assert_eq!(
            error.kind(),
            crate::transport::TransportErrorKind::Connection
        );
    }

    fn broker_with_tls(host: &str, tls: TlsConfig) -> BrokerConfig {
        BrokerConfig {
            name: "primary".to_owned(),
            hosts: vec![Endpoint::new(host, 5671)],
            vhost: "/".to_owned(),
            credentials: Credentials::new("guest", "guest"),
            tls,
            heartbeat: Duration::from_secs(30),
        }
    }

    fn tls_from_json(value: serde_json::Value) -> TlsConfig {
        serde_json::from_value(value).expect("valid TLS config")
    }

    #[test]
    fn tls_server_name_mismatch_is_rejected_by_the_transport() {
        let config = broker_with_tls(
            "rabbit.example.com",
            tls_from_json(serde_json::json!({
                "enabled": true,
                "server_name": "other.example.com"
            })),
        );

        let error = build_tls_config(&config).expect_err("SNI mismatch must be rejected");

        assert_eq!(
            error.kind(),
            crate::transport::TransportErrorKind::Configuration
        );
        assert!(
            error
                .to_string()
                .contains("brokers.primary.tls.server_name"),
            "error must identify the exact input path: {error}"
        );
    }

    #[test]
    fn tls_server_name_matching_host_is_accepted() {
        let config = broker_with_tls(
            "rabbit.example.com",
            tls_from_json(serde_json::json!({
                "enabled": true,
                "server_name": "rabbit.example.com"
            })),
        );

        build_tls_config(&config).expect("matching server name must be accepted");
    }

    #[test]
    fn tls_ca_cert_is_read_into_the_tls_config() {
        let ca_path = std::env::temp_dir().join(format!(
            "rabbit-rs-tls-ca-{}-{}.pem",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::write(
            &ca_path,
            "-----BEGIN CERTIFICATE-----\nlab\n-----END CERTIFICATE-----\n",
        )
        .expect("write CA fixture");
        let config = broker_with_tls(
            "rabbit.example.com",
            tls_from_json(serde_json::json!({
                "enabled": true,
                "ca_cert": ca_path.to_string_lossy()
            })),
        );

        let tls_config = build_tls_config(&config).expect("valid TLS config");

        assert_eq!(
            tls_config.cert_chain.as_deref(),
            Some("-----BEGIN CERTIFICATE-----\nlab\n-----END CERTIFICATE-----\n")
        );
        assert!(tls_config.identity.is_none());

        std::fs::remove_file(&ca_path).expect("remove CA fixture");
    }

    #[test]
    fn tls_disabled_yields_default_tls_config() {
        let config = broker_with_tls("rabbit.example.com", TlsConfig::disabled());

        let tls_config = build_tls_config(&config).expect("valid TLS config");

        assert_eq!(tls_config, OwnedTLSConfig::default());
        assert_eq!(config.tls.verify(), TlsVerify::Peer);
    }

    #[test]
    fn uri_rejects_invalid_vhost_without_exposing_it() {
        let mut config = broker_with_tls("rabbit.example.com", TlsConfig::disabled());
        config.name = "sensitive-broker-name".to_owned();
        for invalid in ["s".repeat(256), "secret\0vhost".to_owned()] {
            config.vhost = invalid.clone();
            let error = connection_uri(&config, &config.hosts[0]).expect_err("invalid vhost");
            assert_eq!(
                error.kind(),
                crate::transport::TransportErrorKind::Configuration
            );
            assert!(error.to_string().contains("brokers[].vhost"));
            assert!(!error.to_string().contains(&config.name));
            assert!(!error.to_string().contains(&invalid));
        }
        config.vhost = "é".repeat(127) + "a";
        assert!(connection_uri(&config, &config.hosts[0]).is_ok());
    }

    #[test]
    fn uri_percent_encodes_credentials_and_vhost_as_segments() {
        let config = BrokerConfig {
            name: "primary".to_owned(),
            hosts: vec![Endpoint::new("rabbit.internal", 5671)],
            vhost: "tenant/one".to_owned(),
            credentials: Credentials::new("user@example.com", "p@ss/word"),
            tls: TlsConfig::disabled(),
            heartbeat: Duration::from_secs(30),
        };

        let uri = connection_uri(&config, &config.hosts[0]).expect("valid URI");

        assert_eq!(uri.username(), "user%40example.com");
        assert_eq!(uri.password(), Some("p%40ss%2Fword"));
        assert_eq!(uri.path(), "/tenant%2Fone");
        assert_eq!(uri.query(), Some("heartbeat=30&frame_max=1048576"));
    }

    #[test]
    fn incoming_headers_preserve_scalar_amqp_types() {
        let mut table = FieldTable::default();
        table.insert("x-acquired-count".into(), AMQPValue::LongLongInt(7));
        table.insert("enabled".into(), AMQPValue::Boolean(true));
        table.insert("ratio".into(), AMQPValue::Double(1.5));
        table.insert(
            "name".into(),
            AMQPValue::LongString(b"worker".to_vec().into()),
        );
        table.insert("nothing".into(), AMQPValue::Void);

        let headers = map_headers(Some(&table));

        assert_eq!(
            headers.get("x-acquired-count"),
            Some(&HeaderValue::Integer(7))
        );
        assert_eq!(headers.get("enabled"), Some(&HeaderValue::Boolean(true)));
        assert_eq!(
            headers.get("ratio"),
            Some(&HeaderValue::Double(HeaderFloat::new(1.5).unwrap()))
        );
        assert_eq!(
            headers.get("name"),
            Some(&HeaderValue::Binary(Bytes::from_static(b"worker")))
        );
        assert_eq!(headers.get("nothing"), Some(&HeaderValue::Void));
    }

    #[test]
    fn overlong_message_id_does_not_panic_during_encoding() {
        let request = PublishRequest {
            exchange: "jobs".into(),
            routing_key: "high".into(),
            payload: Bytes::from_static(b"job"),
            mandatory: true,
            properties: PublishProperties {
                message_id: Some("a".repeat(256).into()),
                ..PublishProperties::default()
            },
        };
        let error = publish_properties(&request).expect_err("invalid message_id must fail");
        assert_eq!(
            error.kind(),
            crate::transport::TransportErrorKind::Configuration
        );
        assert!(!error.is_recoverable());
        assert!(error.to_string().contains("message_id"));
    }

    #[test]
    fn plugin_exchange_name_does_not_panic_after_suffix() {
        let name = crate::topology::delay::delayed_exchange_name(&"e".repeat(250));
        let spec = crate::topology::delay::delayed_exchange_spec(&name);
        let error = validate_exchange_spec(&spec).expect_err("oversized plugin exchange must fail");
        assert_eq!(
            error.kind(),
            crate::transport::TransportErrorKind::Configuration
        );
        assert!(!error.is_recoverable());
        assert!(error.to_string().contains("exchange.name"));
        assert!(!error.to_string().contains(&name));
    }

    #[test]
    fn topology_specs_reject_invalid_names_and_nested_argument_keys() {
        let mut queue = crate::transport::QueueSpec {
            name: "valid".to_owned(),
            durable: true,
            exclusive: false,
            auto_delete: false,
            kind: crate::transport::QueueKind::Quorum,
            dead_letter_exchange: None,
            dead_letter_routing_key: None,
            message_ttl: None,
            expires: None,
            delivery_limit: None,
            arguments: crate::transport::Headers::new(),
        };
        queue.name = "q".repeat(256);
        let error = validate_queue_spec(&queue).expect_err("queue name must be bounded");
        assert!(error.to_string().contains("queue.name"));
        queue.name = "valid".to_owned();
        let mut nested = crate::transport::Headers::new();
        nested.insert("secret\0name".to_owned(), HeaderValue::Void);
        queue.arguments.insert(
            "outer".to_owned(),
            HeaderValue::Array(vec![HeaderValue::Table(nested.clone())]),
        );
        let error = validate_queue_spec(&queue).expect_err("invalid queue argument key");
        assert!(
            error
                .to_string()
                .contains("queue.arguments[0].array[0].table[0].key")
        );
        assert!(!error.to_string().contains("secret"));
        let mut exchange = crate::topology::delay::delayed_exchange_spec("valid");
        exchange
            .arguments
            .insert("outer".to_owned(), HeaderValue::Table(nested));
        let error = validate_exchange_spec(&exchange).expect_err("invalid exchange argument key");
        assert!(
            error
                .to_string()
                .contains("exchange.arguments[0].table[0].key")
        );
        assert!(!error.is_recoverable());
    }

    #[test]
    fn publication_short_strings_are_bounded_without_exposing_values() {
        for field in [
            "exchange",
            "routing_key",
            "content_type",
            "correlation_id",
            "message_id",
            "headers key",
        ] {
            for invalid in ["s".repeat(256), "secret\0value".to_owned()] {
                let mut request = PublishRequest {
                    exchange: "jobs".into(),
                    routing_key: "high".into(),
                    payload: Bytes::new(),
                    mandatory: true,
                    properties: PublishProperties::default(),
                };
                match field {
                    "exchange" => request.exchange = invalid.clone().into(),
                    "routing_key" => request.routing_key = invalid.clone().into(),
                    "content_type" => {
                        request.properties.content_type = Some(invalid.clone().into());
                    }
                    "correlation_id" => {
                        request.properties.correlation_id = Some(invalid.clone().into());
                    }
                    "message_id" => request.properties.message_id = Some(invalid.clone().into()),
                    "headers key" => {
                        request
                            .properties
                            .headers
                            .insert(invalid.clone(), HeaderValue::Void);
                    }
                    _ => unreachable!(),
                }
                let error = publish_properties(&request).expect_err("invalid value must fail");
                assert_eq!(
                    error.kind(),
                    crate::transport::TransportErrorKind::Configuration
                );
                assert!(!error.is_recoverable());
                assert!(error.to_string().contains(if field == "headers key" {
                    "headers[0].key"
                } else {
                    field
                }));
                assert!(!error.to_string().contains(&invalid));
            }
        }
    }

    #[test]
    fn short_string_limit_counts_utf8_bytes() {
        let mut request = PublishRequest {
            exchange: "jobs".into(),
            routing_key: "high".into(),
            payload: Bytes::new(),
            mandatory: true,
            properties: PublishProperties::default(),
        };
        request.properties.message_id = Some(format!("{}x", "é".repeat(127)).into());
        assert!(publish_properties(&request).is_ok());
        request.properties.message_id = Some("é".repeat(128).into());
        assert!(publish_properties(&request).is_err());
    }

    #[test]
    fn nested_header_keys_obey_the_same_short_string_limits() {
        let mut request = PublishRequest {
            exchange: "jobs".into(),
            routing_key: "high".into(),
            payload: Bytes::new(),
            mandatory: true,
            properties: PublishProperties::default(),
        };
        for invalid in ["k".repeat(256), "secret\0key".to_owned()] {
            let mut nested = super::super::Headers::new();
            nested.insert(invalid.clone(), HeaderValue::Void);
            request.properties.headers.insert(
                "outer".to_owned(),
                HeaderValue::Array(vec![HeaderValue::Table(nested)]),
            );
            let error = publish_properties(&request).expect_err("invalid nested key must fail");
            assert_eq!(
                error.kind(),
                crate::transport::TransportErrorKind::Configuration
            );
            assert!(!error.is_recoverable());
            assert!(
                error
                    .to_string()
                    .contains("headers[0].array[0].table[0].key")
            );
            assert!(!error.to_string().contains(&invalid));
        }
    }

    #[test]
    fn invalid_header_paths_identify_sorted_entries_without_exposing_keys() {
        let mut headers = crate::transport::Headers::new();
        headers.insert("a".to_owned(), HeaderValue::Void);
        let mut nested = crate::transport::Headers::new();
        nested.insert("a".to_owned(), HeaderValue::Void);
        nested.insert("secret\0key".to_owned(), HeaderValue::Void);
        headers.insert(
            "z".to_owned(),
            HeaderValue::Array(vec![HeaderValue::Void, HeaderValue::Table(nested)]),
        );
        let error = crate::transport::validation::validate_headers(&headers, "headers")
            .expect_err("invalid nested key");
        assert!(
            error
                .to_string()
                .contains("headers[1].array[1].table[1].key")
        );
        assert!(!error.to_string().contains("secret"));
    }

    #[test]
    fn nested_headers_respect_the_codec_depth_limit() {
        let mut request = PublishRequest {
            exchange: "jobs".into(),
            routing_key: "high".into(),
            payload: Bytes::new(),
            mandatory: true,
            properties: PublishProperties::default(),
        };
        let mut value = HeaderValue::Void;
        for _ in 1..MAX_HEADER_NESTING {
            value = HeaderValue::Array(vec![value]);
        }
        request
            .properties
            .headers
            .insert("outer".to_owned(), value.clone());
        assert!(publish_properties(&request).is_ok());
        request
            .properties
            .headers
            .insert("outer".to_owned(), HeaderValue::Array(vec![value]));
        let error = publish_properties(&request).expect_err("excessive nesting must fail");
        assert_eq!(
            error.kind(),
            crate::transport::TransportErrorKind::Configuration
        );
        assert!(!error.is_recoverable());
    }

    #[test]
    fn outgoing_application_headers_are_merged_with_delay_header() {
        let mut request = PublishRequest {
            exchange: "jobs.delayed".into(),
            routing_key: "high".into(),
            payload: Bytes::from_static(b"job"),
            mandatory: true,
            properties: PublishProperties::default(),
        };
        request
            .properties
            .headers
            .insert("x-rabbit-rs-attempts".to_owned(), HeaderValue::Integer(3));
        request.properties.delay_ms = Some(5_000);

        let properties = publish_properties(&request).expect("valid properties");
        let headers = properties.headers().as_ref().expect("AMQP headers");

        assert!(matches!(
            headers.inner().get("x-rabbit-rs-attempts"),
            Some(AMQPValue::LongLongInt(3))
        ));
        assert_eq!(
            headers.inner().get("x-delay"),
            Some(&AMQPValue::LongLongInt(5_000))
        );
    }

    #[test]
    fn outgoing_headers_preserve_scalar_amqp_types() {
        let mut request = PublishRequest {
            exchange: "jobs".into(),
            routing_key: "default".into(),
            payload: Bytes::from_static(b"job"),
            mandatory: true,
            properties: PublishProperties::default(),
        };
        request
            .properties
            .headers
            .insert("nothing".to_owned(), HeaderValue::Void);
        request
            .properties
            .headers
            .insert("enabled".to_owned(), HeaderValue::Boolean(true));
        request
            .properties
            .headers
            .insert("count".to_owned(), HeaderValue::Integer(42));
        request.properties.headers.insert(
            "ratio".to_owned(),
            HeaderValue::Double(HeaderFloat::new(1.5).unwrap()),
        );
        request.properties.headers.insert(
            "name".to_owned(),
            HeaderValue::Binary(Bytes::from_static(b"worker")),
        );

        let properties = publish_properties(&request).expect("valid properties");
        let headers = properties.headers().as_ref().expect("AMQP headers");

        assert_eq!(headers.inner().get("nothing"), Some(&AMQPValue::Void));
        assert_eq!(
            headers.inner().get("enabled"),
            Some(&AMQPValue::Boolean(true))
        );
        assert_eq!(
            headers.inner().get("count"),
            Some(&AMQPValue::LongLongInt(42))
        );
        assert_eq!(headers.inner().get("ratio"), Some(&AMQPValue::Double(1.5)));
        assert!(matches!(
            headers.inner().get("name"),
            Some(AMQPValue::LongString(value)) if value.as_bytes() == b"worker"
        ));
    }

    #[test]
    fn decimal_headers_round_trip_through_amqp() {
        let value = lapin::types::DecimalValue {
            scale: 2,
            value: 1_990,
        };

        let mapped = map_header_value(&AMQPValue::DecimalValue(value))
            .expect("decimal headers must not be silently dropped");
        assert_eq!(
            mapped,
            HeaderValue::Decimal {
                scale: 2,
                value: 1_990
            }
        );

        let republished = publish_header_value(&mapped);
        assert_eq!(republished, AMQPValue::DecimalValue(value));
    }

    #[test]
    fn normalized_headers_cannot_reproduce_all_incoming_wire_types() {
        for original in [
            AMQPValue::ShortInt(7),
            AMQPValue::LongUInt(7),
            AMQPValue::Timestamp(7),
            AMQPValue::ShortString("test".into()),
            AMQPValue::Float(1.5),
        ] {
            let normalized = map_header_value(&original).expect("supported normalized value");
            assert_ne!(publish_header_value(&normalized), original);
        }
        assert!(map_header_value(&AMQPValue::Double(f64::NAN)).is_none());
    }

    #[test]
    fn canonical_headers_round_trip_without_changing_wire_types() {
        let mut nested = FieldTable::default();
        nested.insert("count".into(), AMQPValue::LongLongInt(3));
        nested.insert(
            "text".into(),
            AMQPValue::LongString(b"payload".to_vec().into()),
        );
        let original = AMQPValue::FieldTable(nested);

        let normalized = map_header_value(&original).expect("supported canonical headers");
        assert_eq!(publish_header_value(&normalized), original);
    }
}
