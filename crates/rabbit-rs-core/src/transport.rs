pub(crate) mod validation;
use std::{collections::BTreeMap, error::Error, fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use serde::Deserialize;

use crate::config::BrokerConfig;

pub mod lapin;
#[cfg(any(test, feature = "test-support"))]
pub mod mock;

pub type TransportResult<T> = Result<T, TransportError>;
pub type Headers = BTreeMap<String, HeaderValue>;
pub type PublishHeaders = Headers;

/// A PHP-compatible value that can be represented in an AMQP field table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HeaderValue {
    Void,
    Boolean(bool),
    Integer(i64),
    Double(HeaderFloat),
    Binary(Bytes),
    Array(Vec<Self>),
    Table(PublishHeaders),
    /// AMQP decimal carried losslessly between transports. PHP has no decimal
    /// scalar, so the extension surface reports it with a once-only notice
    /// instead of dropping it silently (audit F-22).
    Decimal {
        scale: u8,
        value: u32,
    },
}

/// A finite AMQP double stored with deterministic equality semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeaderFloat(u64);

impl HeaderFloat {
    /// Creates a value when the input is finite.
    #[must_use]
    pub fn new(value: f64) -> Option<Self> {
        value.is_finite().then(|| Self(value.to_bits()))
    }

    /// Returns the represented floating-point value.
    #[must_use]
    pub fn get(self) -> f64 {
        f64::from_bits(self.0)
    }
}

impl From<Bytes> for HeaderValue {
    fn from(value: Bytes) -> Self {
        Self::Binary(value)
    }
}

/// Stability-oriented classification used by connection recovery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportErrorKind {
    Authentication,
    Configuration,
    Connection,
    Protocol,
    Closed,
}

/// Transport failure without exposing a concrete AMQP client error type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransportError {
    kind: TransportErrorKind,
    message: String,
    /// The AMQP reply code the transport extracted from the broker's
    /// protocol exception, when one was raised (e.g. `540` for
    /// `NOT_IMPLEMENTED`). Callers classify on this instead of matching the
    /// Display text, whose phrasing depends on the client and broker version.
    protocol_code: Option<u16>,
}

impl TransportError {
    #[must_use]
    pub fn authentication(message: impl Into<String>) -> Self {
        Self::new(TransportErrorKind::Authentication, message)
    }

    /// Configuration failure that retries cannot fix (e.g. unreadable TLS file).
    #[must_use]
    pub fn config(message: impl Into<String>) -> Self {
        Self::new(TransportErrorKind::Configuration, message)
    }

    #[must_use]
    pub fn connection(message: impl Into<String>) -> Self {
        Self::new(TransportErrorKind::Connection, message)
    }

    #[must_use]
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(TransportErrorKind::Protocol, message)
    }

    /// A protocol failure carrying the AMQP reply code the transport
    /// extracted from the broker's exception (e.g. `540` for
    /// `NOT_IMPLEMENTED`).
    #[must_use]
    pub fn protocol_with_code(code: u16, message: impl Into<String>) -> Self {
        Self {
            kind: TransportErrorKind::Protocol,
            message: message.into(),
            protocol_code: Some(code),
        }
    }

    #[must_use]
    pub fn closed(message: impl Into<String>) -> Self {
        Self::new(TransportErrorKind::Closed, message)
    }

    #[must_use]
    pub const fn kind(&self) -> TransportErrorKind {
        self.kind
    }

    /// The AMQP reply code carried by a protocol failure, when the transport
    /// could extract one from the broker's exception.
    #[must_use]
    pub const fn protocol_code(&self) -> Option<u16> {
        self.protocol_code
    }

    #[must_use]
    pub const fn is_recoverable(&self) -> bool {
        matches!(
            self.kind,
            TransportErrorKind::Connection | TransportErrorKind::Closed
        )
    }

    fn new(kind: TransportErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            protocol_code: None,
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for TransportError {}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum QueueKind {
    Classic,
    #[default]
    Quorum,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueSpec {
    pub name: String,
    pub durable: bool,
    pub exclusive: bool,
    pub auto_delete: bool,
    pub kind: QueueKind,
    pub dead_letter_exchange: Option<String>,
    pub dead_letter_routing_key: Option<String>,
    pub message_ttl: Option<Duration>,
    pub expires: Option<Duration>,
    pub delivery_limit: Option<u32>,
    pub arguments: Headers,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ExchangeKind {
    #[default]
    Direct,
    Fanout,
    Topic,
    Headers,
    /// `x-delayed-message` exchange backed by the `RabbitMQ` delayed-message plugin.
    ///
    /// The inner kind specifies the underlying exchange type used by the plugin
    /// (direct, topic, etc.) and is emitted as the `x-delayed-type` argument.
    Delayed(Box<ExchangeKind>),
}

impl ExchangeKind {
    /// Returns the AMQP exchange type string used when declaring this exchange.
    #[must_use]
    pub fn amqp_type_name(&self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Fanout => "fanout",
            Self::Topic => "topic",
            Self::Headers => "headers",
            Self::Delayed(_) => "x-delayed-message",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExchangeSpec {
    pub name: String,
    pub kind: ExchangeKind,
    pub durable: bool,
    pub auto_delete: bool,
    pub internal: bool,
    pub arguments: Headers,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BindingSpec {
    pub queue: String,
    pub exchange: String,
    pub routing_key: String,
}

/// The per-publication wire properties.
///
/// The string fields share the caller's `Arc<str>` allocations (see
/// [`crate::publisher::MessageProperties`]) instead of re-owning a fresh
/// `String` per publish: routing and the wire conversion clone the `Arc`
/// pointer, and the adapter materializes exactly one owned short-string per
/// property at the wire boundary. This is a minor breaking change of the
/// public field types (documented in the changelog).
/// The Lapin adapter rejects string properties and header keys over 255 UTF-8
/// bytes or containing NUL when publishing, without including their values in
/// the error. Exchange and routing key follow the same AMQP limit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishProperties {
    pub content_type: Option<Arc<str>>,
    pub correlation_id: Option<Arc<str>>,
    pub message_id: Option<Arc<str>>,
    pub delay_ms: Option<u64>,
    pub headers: PublishHeaders,
    pub persistent: bool,
}

impl Default for PublishProperties {
    fn default() -> Self {
        Self {
            content_type: None,
            correlation_id: None,
            message_id: None,
            delay_ms: None,
            headers: PublishHeaders::new(),
            persistent: true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishRequest {
    pub exchange: Arc<str>,
    pub routing_key: Arc<str>,
    pub payload: Bytes,
    pub mandatory: bool,
    pub properties: PublishProperties,
}

/// Builds the wire `BasicProperties` the Lapin adapter sends for `request`,
/// without a broker connection.
///
/// Test-support only: the mock transport records the pre-wire
/// [`PublishRequest`], and this exposes the final property conversion so
/// parity tests can pin the serialized properties (content type, correlation
/// id, message id, headers) across refactors. It deliberately surfaces the
/// adapter-internal AMQP type for that purpose and is never compiled outside
/// test builds.
///
/// # Panics
///
/// Panics when the request cannot be encoded.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn wire_publish_properties(request: &PublishRequest) -> ::lapin::protocol::BasicProperties {
    self::lapin::publish_properties(request).expect("invalid wire properties")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReturnedMessage {
    pub reply_code: u16,
    pub reply_text: String,
    pub exchange: String,
    pub routing_key: String,
    pub payload: Bytes,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PublishConfirmation {
    Ack(Option<ReturnedMessage>),
    Nack(Option<ReturnedMessage>),
    NotRequested,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsumerRequest {
    pub queue: String,
    pub consumer_tag: String,
    pub exclusive: bool,
    pub no_ack: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Delivery {
    pub delivery_tag: u64,
    pub exchange: String,
    pub routing_key: String,
    pub redelivered: bool,
    pub message_id: Option<String>,
    pub correlation_id: Option<String>,
    pub headers: Arc<Headers>,
    pub payload: Bytes,
}

/// One message fetched with `basic.get`, already settled by the channel: a
/// read-only snapshot the caller can inspect freely, since the broker will
/// neither redeliver it (acked away) nor withhold it (requeued) after the
/// call returns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FetchedMessage {
    pub delivery_tag: u64,
    pub exchange: String,
    pub routing_key: String,
    pub redelivered: bool,
    pub message_id: Option<String>,
    pub headers: Arc<Headers>,
    pub payload: Bytes,
}

#[async_trait]
pub trait Transport: Send + Sync {
    /// # Errors
    ///
    /// Returns a classified error when no broker endpoint can be connected.
    async fn connect(&self, config: &BrokerConfig)
    -> TransportResult<Box<dyn TransportConnection>>;
}

#[async_trait]
pub trait TransportConnection: Send + Sync {
    /// Returns a stream of connection-level events that reports the liveness
    /// and backpressure state of this connection.
    ///
    /// The caller should create the stream once per connection and select
    /// over it: a [`TransportEvent::Error`] means the connection is lost and
    /// recovery must run. Stream termination (`None`) also means the
    /// connection is gone.
    fn event_stream(&self) -> Box<dyn TransportEventStream>;

    /// # Errors
    ///
    /// Returns an error when the broker cannot allocate a publisher channel.
    async fn open_publisher(&self) -> TransportResult<Box<dyn PublisherChannel>>;

    /// # Errors
    ///
    /// Returns an error when the broker cannot allocate a consumer channel.
    async fn open_consumer(&self) -> TransportResult<Box<dyn ConsumerChannel>>;

    /// # Errors
    ///
    /// Returns an error when graceful connection shutdown fails.
    async fn close(&self) -> TransportResult<()>;
}

/// Connection-level events surfaced by an active connection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransportEvent {
    /// Connection-fatal error: the connection is lost and recovery must run.
    Error(TransportError),
    /// The broker applied backpressure (resource alarm) and stopped reading
    /// from publishers on this connection. Carries the broker-provided
    /// reason string.
    Blocked(String),
    /// The broker lifted backpressure; publications flow again.
    Unblocked,
}

/// Connection-level events, one connection per stream.
#[async_trait]
pub trait TransportEventStream: Send {
    /// Waits for the next connection event. Returns `None` when the source is
    /// gone (the underlying connection no longer exists).
    async fn next(&mut self) -> Option<TransportEvent>;
}

#[async_trait]
pub trait TopologyChannel: Send + Sync {
    /// # Errors
    ///
    /// Returns an error when the exchange cannot be declared.
    async fn declare_exchange(&self, spec: &ExchangeSpec) -> TransportResult<()>;

    /// # Errors
    ///
    /// Returns an error when the exchange is absent or incompatible.
    async fn verify_exchange(&self, spec: &ExchangeSpec) -> TransportResult<()>;

    /// # Errors
    ///
    /// Returns an error when the queue cannot be declared.
    async fn declare_queue(&self, spec: &QueueSpec) -> TransportResult<()>;

    /// # Errors
    ///
    /// Returns an error when the queue is absent or incompatible.
    async fn verify_queue(&self, spec: &QueueSpec) -> TransportResult<()>;

    /// # Errors
    ///
    /// Returns an error when the queue binding cannot be declared.
    async fn bind_queue(&self, spec: &BindingSpec) -> TransportResult<()>;

    /// Returns the number of ready messages in the queue; unacknowledged
    /// deliveries and pending dead-letter transfers are excluded.
    ///
    /// Uses a passive `queue.declare` so the queue is not created if absent.
    ///
    /// # Errors
    ///
    /// Returns an error when the queue does not exist or the broker rejects the request.
    async fn queue_size(&self, queue: &str) -> TransportResult<u32>;

    /// Removes all messages from the queue.
    ///
    /// # Errors
    ///
    /// Returns an error when the queue does not exist or the broker rejects the purge.
    async fn purge_queue(&self, queue: &str) -> TransportResult<()>;

    /// Deletes a queue. A missing queue resolves successfully (idempotent
    /// deletion).
    ///
    /// Emptiness is NOT enforced by the broker: quorum queues reject
    /// `if-unused`/`if-empty` deletes. Callers must ensure the queue is safe
    /// to delete immediately before calling. [`Self::queue_size`] alone
    /// cannot establish emptiness because it excludes other pending work.
    ///
    /// # Errors
    ///
    /// Returns an error when the broker rejects the deletion request.
    async fn delete_queue(&self, queue: &str) -> TransportResult<()>;

    /// Deletes an exchange. A missing exchange resolves successfully
    /// (idempotent deletion), mirroring [`Self::delete_queue`].
    ///
    /// # Errors
    ///
    /// Returns an error when the broker rejects the deletion request.
    async fn delete_exchange(&self, exchange: &str) -> TransportResult<()>;

    /// Fetches one message with `basic.get` and settles it on this channel:
    /// `requeue = true` inspects without consuming (`basic.reject` requeue —
    /// the message returns to the queue), `requeue = false` acknowledges it
    /// away. Returns `None` when the queue is empty (get-empty).
    ///
    /// The message is fully read before settlement, so the returned snapshot
    /// is always complete regardless of the requeue choice.
    ///
    /// # Errors
    ///
    /// Returns an error when the queue does not exist or the broker rejects
    /// the fetch or the settlement.
    async fn get_message(
        &self,
        queue: &str,
        requeue: bool,
    ) -> TransportResult<Option<FetchedMessage>>;

    /// # Errors
    ///
    /// Returns an error when graceful channel shutdown fails.
    async fn close(&self) -> TransportResult<()>;
}

#[async_trait]
pub trait PublisherChannel: TopologyChannel {
    /// # Errors
    ///
    /// Returns an error when confirm mode cannot be enabled.
    async fn enable_confirms(&self) -> TransportResult<()>;

    /// Enqueues a publish and returns a separately awaitable confirmation.
    ///
    /// # Errors
    ///
    /// Returns an error when the publish cannot be written to the channel.
    async fn publish(&self, request: PublishRequest) -> TransportResult<Box<dyn PublishReceipt>>;
}

#[async_trait]
pub trait PublishReceipt: Send {
    /// # Errors
    ///
    /// Returns an error when the broker confirmation cannot be obtained.
    async fn wait(self: Box<Self>) -> TransportResult<PublishConfirmation>;
}

#[async_trait]
pub trait ConsumerChannel: TopologyChannel {
    /// # Errors
    ///
    /// Returns an error when `QoS` cannot be applied to the channel.
    async fn set_qos(&self, prefetch: u16) -> TransportResult<()>;

    /// # Errors
    ///
    /// Returns an error when the consumer cannot be registered.
    async fn consume(&self, request: ConsumerRequest) -> TransportResult<Box<dyn DeliveryStream>>;

    /// Cancels the consumer registered under `consumer_tag`. Deliveries
    /// already dispatched remain acknowledged-able on the channel; only new
    /// dispatches stop. The consumer's delivery stream ends once its
    /// in-flight deliveries drained.
    ///
    /// # Errors
    ///
    /// Returns an error when the cancellation cannot be sent or confirmed.
    async fn cancel(&self, consumer_tag: &str) -> TransportResult<()>;

    /// # Errors
    ///
    /// Returns an error when the acknowledgement cannot be sent.
    async fn ack(&self, delivery_tag: u64, multiple: bool) -> TransportResult<()>;

    /// # Errors
    ///
    /// Returns an error when the rejection cannot be sent.
    async fn reject(&self, delivery_tag: u64, requeue: bool) -> TransportResult<()>;
}

#[async_trait]
pub trait DeliveryStream: Send {
    async fn next(&mut self) -> Option<TransportResult<Delivery>>;
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use bytes::Bytes;

    use super::{
        ConsumerRequest, Delivery, Headers, PublishConfirmation, PublishProperties, PublishRequest,
        QueueKind, QueueSpec, Transport, TransportError, TransportErrorKind,
        lapin::LapinTransport,
        mock::{MockTransport, TransportOperation},
    };
    use crate::config::{BrokerConfig, Credentials, Endpoint, TlsConfig};

    fn broker() -> BrokerConfig {
        BrokerConfig {
            name: "primary".to_owned(),
            hosts: vec![Endpoint::new("localhost", 5672)],
            vhost: "/".to_owned(),
            credentials: Credentials::new("guest", "guest"),
            tls: TlsConfig::disabled(),
            heartbeat: Duration::from_secs(30),
        }
    }

    fn quorum_queue(name: &str) -> QueueSpec {
        QueueSpec {
            name: name.to_owned(),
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
        }
    }

    fn publish_request() -> PublishRequest {
        PublishRequest {
            exchange: "".into(),
            routing_key: "jobs".into(),
            payload: Bytes::from_static(b"payload"),
            mandatory: true,
            properties: PublishProperties::default(),
        }
    }

    #[tokio::test]
    async fn mock_transport_records_a_pipelined_publish() {
        let transport = MockTransport::default();
        transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

        let queue = quorum_queue("jobs");
        let request = publish_request();

        let connection = transport.connect(&broker()).await.expect("connection");
        let publisher = connection.open_publisher().await.expect("publisher");
        publisher
            .declare_queue(&queue)
            .await
            .expect("queue declaration");
        publisher
            .enable_confirms()
            .await
            .expect("publisher confirms");
        let receipt = publisher.publish(request.clone()).await.expect("publish");

        assert_eq!(
            transport.operations(),
            vec![
                TransportOperation::Connect {
                    broker: "primary".to_owned(),
                },
                TransportOperation::OpenPublisher,
                TransportOperation::DeclareQueue(queue),
                TransportOperation::EnableConfirms,
                TransportOperation::Publish(request),
            ]
        );
        assert_eq!(
            receipt.wait().await.expect("confirmation"),
            PublishConfirmation::Ack(None)
        );
    }

    #[tokio::test]
    async fn mock_transport_scripts_connection_failures() {
        let transport = MockTransport::default();
        transport.push_connect_result(Err(TransportError::authentication("access refused")));

        let result = transport.connect(&broker()).await;
        let Err(error) = result else {
            panic!("the scripted connection should fail");
        };

        assert_eq!(error.kind(), TransportErrorKind::Authentication);
        assert!(!error.is_recoverable());
    }

    #[tokio::test]
    async fn mock_consumer_supports_qos_delivery_ack_and_reject() {
        let transport = MockTransport::default();
        transport.push_delivery(Ok(Delivery {
            delivery_tag: 42,
            exchange: "events".to_owned(),
            routing_key: "jobs".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(super::Headers::new()),
            payload: Bytes::from_static(b"job"),
        }));

        let connection = transport.connect(&broker()).await.expect("connection");
        let consumer = connection.open_consumer().await.expect("consumer");
        consumer.set_qos(64).await.expect("qos");
        let mut deliveries = consumer
            .consume(ConsumerRequest {
                queue: "jobs".to_owned(),
                consumer_tag: "worker-1".to_owned(),
                exclusive: false,
                no_ack: false,
            })
            .await
            .expect("consumer stream");
        let delivery = deliveries
            .next()
            .await
            .expect("scripted delivery")
            .expect("valid delivery");
        consumer
            .ack(delivery.delivery_tag, false)
            .await
            .expect("ack");
        consumer
            .reject(delivery.delivery_tag + 1, true)
            .await
            .expect("reject");

        assert!(
            transport
                .operations()
                .contains(&TransportOperation::Qos { prefetch: 64 })
        );
        assert!(transport.operations().contains(&TransportOperation::Ack {
            delivery_tag: 42,
            multiple: false,
        }));
        assert!(
            transport
                .operations()
                .contains(&TransportOperation::Reject {
                    delivery_tag: 43,
                    requeue: true,
                })
        );
    }

    #[test]
    fn lapin_adapter_implements_the_transport_boundary() {
        fn assert_transport<T: Transport>() {}

        assert_transport::<LapinTransport>();
    }
}
