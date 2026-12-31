use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    path::PathBuf,
    str::FromStr,
    time::Duration,
};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

use crate::error::ConfigError;
use crate::transport::QueueKind;
use crate::transport::validation::{SHORT_STRING_ERROR, is_valid_short_string};

/// A `RabbitMQ` network endpoint.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    host: String,
    port: u16,
}

impl Endpoint {
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }

    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }
}

/// Authentication material for a broker connection.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    username: String,
    password: SecretString,
}

impl Credentials {
    #[must_use]
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        let password: String = password.into();

        Self {
            username: username.into(),
            password: SecretString::from(password),
        }
    }

    pub(crate) fn username(&self) -> &str {
        &self.username
    }

    pub(crate) fn password(&self) -> &str {
        self.password.expose_secret()
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

/// How the transport verifies the broker's TLS certificate.
///
/// `Peer` (default, the only valid value): full rustls verification against
/// the platform trust store plus any `ca_cert` chain. The verified server
/// name is always the AMQP connection host: the underlying AMQP transport
/// (lapin 4.10) derives TLS SNI from the URI host and exposes no override.
/// Any other `verify` value fails deserialization: lapin 4.10 does not allow
/// disabling certificate verification, so a "none" value would silently do
/// nothing.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TlsVerify {
    #[default]
    Peer,
}

/// TLS parameters that are safe to retain in normalized configuration.
///
/// Contract enforced by [`Config::validate`] and the transport:
///
/// - `verify` is `Peer` (default); any other value fails deserialization (see
///   [`TlsVerify`]).
/// - `server_name` is an explicit assertion of the TLS server name. The
///   transport always uses the AMQP connection host (its first endpoint) as
///   SNI, so a `server_name` different from the first host is rejected with a
///   typed [`ConfigError`] instead of being silently ignored. A matching
///   value is accepted as a no-op.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct TlsConfig {
    enabled: bool,
    ca_cert: Option<PathBuf>,
    client_cert: Option<PathBuf>,
    client_key: Option<PathBuf>,
    verify: TlsVerify,
    server_name: Option<String>,
}

impl TlsConfig {
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            ca_cert: None,
            client_cert: None,
            client_key: None,
            verify: TlsVerify::Peer,
            server_name: None,
        }
    }

    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[must_use]
    pub fn ca_cert(&self) -> Option<&PathBuf> {
        self.ca_cert.as_ref()
    }

    #[must_use]
    pub fn client_cert(&self) -> Option<&PathBuf> {
        self.client_cert.as_ref()
    }

    #[must_use]
    pub fn client_key(&self) -> Option<&PathBuf> {
        self.client_key.as_ref()
    }

    #[must_use]
    pub const fn verify(&self) -> TlsVerify {
        self.verify
    }

    #[must_use]
    pub fn server_name(&self) -> Option<&str> {
        self.server_name.as_deref()
    }
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

/// A named broker connection configuration.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerConfig {
    pub name: String,
    pub hosts: Vec<Endpoint>,
    pub vhost: String,
    pub credentials: Credentials,
    pub tls: TlsConfig,
    #[serde(deserialize_with = "deserialize_duration_seconds")]
    pub heartbeat: Duration,
}

impl BrokerConfig {
    #[must_use]
    pub fn hosts(&self) -> &[Endpoint] {
        &self.hosts
    }
}

/// Per-subscription scheduling and flow-control parameters.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionConfig {
    pub name: String,
    pub broker: String,
    pub queue: String,
    pub weight: u16,
    pub prefetch: PrefetchConfig,
    #[serde(default = "default_max_buffered_bytes")]
    pub max_buffered_bytes: u64,
    /// Best-effort mode: ACK the delivery to the broker before dispatch to PHP.
    ///
    /// When `true`, the consumer auto-acks each delivery immediately and
    /// presents it with [`DeliveryState::AutoAcked`]. Settlement calls
    /// (`ack`, `release`, `reject`) on such a delivery return
    /// [`ConsumerErrorKind::AlreadySettled`].
    #[serde(default)]
    pub early_ack: bool,

    /// Broker-side auto-ack: `RabbitMQ` auto-acks each delivery at the protocol level,
    /// eliminating all ack frames. Requires `early_ack = true` (enforced by
    /// `Config::validate`); best-effort opt-in is additionally gated by the
    /// Laravel `best_effort` flag.
    #[serde(default)]
    pub no_ack: bool,
}

/// Scheduler algorithms supported by the stable configuration format.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SchedulerStrategy {
    WeightedFair,
}

/// Per-subscription prefetch policy: a fixed `QoS` value or an adaptive
/// controller driven by observed job duration.
///
/// Wire forms accepted: a plain integer (`16`), `{"mode": "fixed", "value": N}`,
/// or `{"mode": "adaptive", "initial": N, "min": N, "max": N,
/// "target_buffer_seconds": S}`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrefetchConfig {
    Fixed(u16),
    Adaptive {
        initial: u16,
        min: u16,
        max: u16,
        target_buffer: Duration,
    },
}

impl PrefetchConfig {
    /// The prefetch applied when the subscription starts.
    #[must_use]
    pub const fn initial_value(&self) -> u16 {
        match self {
            Self::Fixed(value) => *value,
            Self::Adaptive { initial, .. } => *initial,
        }
    }

    /// The highest prefetch the policy can reach; bounds spawn buffer capacity.
    #[must_use]
    pub const fn ceiling(&self) -> u16 {
        match self {
            Self::Fixed(value) => *value,
            Self::Adaptive { max, .. } => *max,
        }
    }
}

impl<'de> Deserialize<'de> for PrefetchConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de;

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Plain(u16),
            Mapped(PrefetchMap),
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PrefetchMap {
            mode: PrefetchMode,
            value: Option<u16>,
            initial: Option<u16>,
            min: Option<u16>,
            max: Option<u16>,
            #[serde(default, deserialize_with = "deserialize_duration_seconds_opt")]
            target_buffer_seconds: Option<Duration>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum PrefetchMode {
            Fixed,
            Adaptive,
        }

        match Wire::deserialize(deserializer)? {
            Wire::Plain(value) => Ok(Self::Fixed(value)),
            Wire::Mapped(map) => match map.mode {
                PrefetchMode::Fixed => {
                    let value = map.value.ok_or_else(|| de::Error::missing_field("value"))?;
                    Ok(Self::Fixed(value))
                }
                PrefetchMode::Adaptive => Ok(Self::Adaptive {
                    initial: map
                        .initial
                        .ok_or_else(|| de::Error::missing_field("initial"))?,
                    min: map.min.ok_or_else(|| de::Error::missing_field("min"))?,
                    max: map.max.ok_or_else(|| de::Error::missing_field("max"))?,
                    target_buffer: map
                        .target_buffer_seconds
                        .ok_or_else(|| de::Error::missing_field("target_buffer_seconds"))?,
                }),
            },
        }
    }
}

/// Worker-level scheduler parameters.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SchedulerConfig {
    pub strategy: SchedulerStrategy,
    /// Deserialized for wire compatibility with existing hand-written configs,
    /// then ignored: broker `QoS` structurally bounds un-acked deliveries per
    /// channel, so a worker-level dispatch budget would be dead weight.
    #[serde(default)]
    #[allow(dead_code)]
    max_in_flight: Option<u16>,
}

impl SchedulerConfig {
    #[must_use]
    pub const fn weighted_fair() -> Self {
        Self {
            strategy: SchedulerStrategy::WeightedFair,
            max_in_flight: None,
        }
    }
}

/// A set of subscriptions consumed by one Laravel worker profile.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkerProfile {
    pub name: String,
    pub subscriptions: Vec<SubscriptionConfig>,
    pub scheduler: SchedulerConfig,
}

/// Controls whether Rabbit RS mutates or only observes broker topology.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TopologyMode {
    Declare,
    Verify,
    External,
}

/// Preferred delayed-delivery backend.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DelayMode {
    Auto,
    Plugin,
    Ttl,
    TtlReliable,
}

/// Bounds and destinations for non-expiring reliable TTL queues.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReliableDelayConfig {
    pub max_messages: i64,
    pub max_bytes: i64,
    pub destinations: Vec<ReliableDelayDestination>,
}

/// An exact permitted dead-letter destination.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct ReliableDelayDestination {
    pub exchange: String,
    pub routing_key: String,
}

/// Bounded delayed-delivery configuration shared by topology and publishers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct DelayConfig {
    pub mode: DelayMode,
    #[serde(deserialize_with = "deserialize_duration_seconds_vec")]
    pub buckets: Vec<Duration>,
    pub max_buckets: usize,
    #[serde(deserialize_with = "deserialize_duration_seconds")]
    pub queue_expiry_margin: Duration,
    pub reliable: Option<ReliableDelayConfig>,
}

impl Default for DelayConfig {
    fn default() -> Self {
        Self {
            mode: DelayMode::Auto,
            buckets: vec![
                Duration::from_secs(1),
                Duration::from_secs(5),
                Duration::from_secs(30),
                Duration::from_mins(2),
            ],
            max_buckets: 8,
            queue_expiry_margin: Duration::from_mins(1),
            reliable: None,
        }
    }
}

impl FromStr for TopologyMode {
    type Err = ConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "declare" => Ok(Self::Declare),
            "verify" => Ok(Self::Verify),
            "external" => Ok(Self::External),
            _ => Err(ConfigError::new(
                "topology.mode",
                format!("unsupported topology mode '{value}'"),
            )),
        }
    }
}

/// Dead-letter configuration attached to the application topology.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DeadLetterConfig {
    pub enabled: bool,
    pub exchange: String,
    pub queue: String,
    pub routing_key: Option<String>,
}

/// Publisher safety mode determining the delivery guarantee level.
///
/// Only [`SafetyMode::Unsafe`] and [`SafetyMode::Safe`] provide
/// at-least-once delivery: publications are retained in bounded process
/// memory and replayed with their original `message_id` across connection
/// recovery. [`SafetyMode::Blind`] is an explicit fire-and-forget contract
/// with no replay.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SafetyMode {
    /// Fire-and-forget: publishing hands the message to a bounded background
    /// pump (backpressure by blocking) and returns without waiting for any
    /// transport outcome. A transport failure after the hand-off — including
    /// a channel cleared during recovery — is a silent loss: no confirmation,
    /// no mandatory return, no replay. A flush barrier
    /// ([`PublisherHandle::flush_blind`](crate::publisher::PublisherHandle::flush_blind))
    /// is the only completion point.
    Blind,
    /// Synchronous socket write, no confirms. Message reached kernel socket buffer.
    Unsafe,
    /// Confirm mode + mandatory routing. At-least-once delivery guarantee.
    #[default]
    Safe,
}

/// Publisher configuration section controlling confirms, mandatory routing,
/// and confirmation timeout.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct PublisherConfigSection {
    pub safety: SafetyMode,
    /// Deprecated: use `safety = "safe"` instead. Defaults to true for backward compat.
    pub confirms: bool,
    /// Deprecated: must be `true` (or omitted). `false` is rejected at validation —
    /// mandatory routing is part of the safe delivery guarantee; opt out with
    /// `safety = "unsafe"` or `"blind"`.
    pub mandatory: bool,
    #[serde(deserialize_with = "deserialize_duration_millis")]
    pub confirm_timeout: Duration,
    /// Maximum age of the oldest publication in the application-side publish
    /// buffer before its age-flush trigger fires (issue #194).
    ///
    /// This knob configures the boundary-crossing publish buffer built on top
    /// of the core (the PHP extension's `PublishBuffer`): accepted
    /// publications batch there and are flushed once the size threshold is
    /// reached or a batch is older than this interval. The age deadline is
    /// armed by the first publication of each batch and enforced by a one-shot
    /// background timer, so a batch is flushed once its oldest publication is
    /// older than the interval even when the process never publishes, pops,
    /// or flushes again (issue #218: a lone FPM publish reaches the broker
    /// within the interval instead of sitting in process memory). Explicit
    /// flush paths (`flush`, `close`, the bounded teardown flush at buffer
    /// disposal) stay synchronous with full-deadline semantics and quiesce
    /// the timer.
    ///
    /// Bounded to at most one hour so a misconfiguration cannot strand
    /// publications for a day; `0` flushes on every triggering operation.
    /// The default of 1 millisecond preserves the pre-knob behavior (flush on
    /// the next triggering call). The interval never affects connections and
    /// is excluded from the configuration fingerprint: pools differing only
    /// in this value share one connection.
    #[serde(deserialize_with = "deserialize_duration_millis")]
    pub flush_interval: Duration,
}

impl PublisherConfigSection {
    /// Returns the effective safety mode, deriving from legacy `confirms`/`mandatory`
    /// flags when `safety` was not explicitly set.
    ///
    /// - `safety != Safe` → returned as-is (explicitly chosen).
    /// - `safety == Safe` (default) + `confirms=false` → `Unsafe`.
    /// - `safety == Safe` (default) + `confirms=true` → `Safe`.
    #[must_use]
    pub fn effective_safety(&self) -> SafetyMode {
        if !matches!(self.safety, SafetyMode::Safe) {
            return self.safety;
        }
        if self.confirms {
            SafetyMode::Safe
        } else {
            SafetyMode::Unsafe
        }
    }
}

impl Default for PublisherConfigSection {
    fn default() -> Self {
        Self {
            safety: SafetyMode::Safe,
            confirms: true,
            mandatory: true,
            confirm_timeout: Duration::from_secs(30),
            flush_interval: Duration::from_millis(1),
        }
    }
}

/// Consumer acquisition settings.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ConsumerConfigSection {
    /// Maximum wall-clock time a caller waits for a consumer handle to become
    /// ready (connection + topology + `basic_consume`) before a typed
    /// transport error is returned. Prevents unbounded blocking on
    /// black-holed brokers.
    #[serde(deserialize_with = "deserialize_duration_millis")]
    pub wait_timeout: Duration,
    /// Inclusive cap on resolved delivery attempts per message. Deliveries
    /// above the cap are settled terminally (dead-lettered, or explicitly
    /// acknowledged and logged when no dead-letter exchange is bound) instead
    /// of being dispatched to the caller.
    pub max_attempts: Option<u32>,
}

/// Serde default for the optional `max_attempts` key: the wrap is intentional
/// (an explicit JSON `null` must disable the cap, the omitted key defaults to
/// the documented limit).
#[allow(clippy::unnecessary_wraps)]
fn default_max_attempts() -> Option<u32> {
    Some(crate::consumer::DEFAULT_MAX_ATTEMPTS)
}

impl Default for ConsumerConfigSection {
    fn default() -> Self {
        Self {
            wait_timeout: Duration::from_secs(30),
            max_attempts: default_max_attempts(),
        }
    }
}

/// Serde default for the optional route `routing_key` key: a fresh route
/// publishes to each subscription queue by name.
#[allow(clippy::unnecessary_wraps)]
fn default_route_routing_key() -> String {
    "{queue}".to_owned()
}

/// Publish-side route configuration: where publications targeting a queue's
/// routing key go, and what the declared topology must provision for them.
///
/// The topology plan declares the route exchange (direct, durable) and binds
/// every subscription hosted by [`RouteConfig::broker`] to it with the
/// `{queue}`-resolved routing key, so the consume side and the publish side
/// always agree. An empty `exchange` is the AMQP default exchange:
/// publications route by queue name and nothing needs declaring or binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    pub broker: String,
    /// Empty string = the AMQP default exchange: publishing routes by queue
    /// name and nothing needs declaring.
    pub exchange: String,
    /// `{queue}` resolves to each subscription queue name; empty string binds
    /// the empty routing key.
    #[serde(default = "default_route_routing_key")]
    pub routing_key: String,
}

/// Unvalidated user configuration.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub brokers: Vec<BrokerConfig>,
    pub workers: Vec<WorkerProfile>,
    pub topology_mode: TopologyMode,
    /// Publish-side routes keyed by route name. An empty map means every
    /// connection publishes through the AMQP default exchange.
    #[serde(default)]
    pub routes: BTreeMap<String, RouteConfig>,
    #[serde(default)]
    pub delay: DelayConfig,
    #[serde(default)]
    pub dead_letter: Option<DeadLetterConfig>,
    #[serde(default)]
    pub delivery_limit: Option<u32>,
    #[serde(default)]
    pub publisher: PublisherConfigSection,
    #[serde(default)]
    pub consumer: ConsumerConfigSection,
    #[serde(default = "default_queue_type")]
    pub queue_type: QueueKind,
    #[serde(default = "default_true")]
    pub queue_durable: bool,
}

fn default_queue_type() -> QueueKind {
    QueueKind::Quorum
}

fn default_true() -> bool {
    true
}

impl Config {
    /// Validates and canonicalizes configuration before any connection is opened.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] with the exact invalid configuration path.
    pub fn validate(mut self) -> Result<ValidatedConfig, ConfigError> {
        if self.brokers.is_empty() {
            return Err(ConfigError::new(
                "brokers",
                "at least one broker is required",
            ));
        }
        if self.queue_type == QueueKind::Quorum && !self.queue_durable {
            return Err(ConfigError::new(
                "queue_durable",
                "quorum queues are always durable: set queue_durable=true or queue_type=classic",
            ));
        }
        if self.queue_type == QueueKind::Classic && self.delivery_limit.is_some() {
            return Err(ConfigError::new(
                "delivery_limit",
                "delivery_limit is only supported on quorum queues: remove it or set queue_type=quorum",
            ));
        }
        Self::validate_unique_broker_names(&self.brokers)?;
        for broker in &mut self.brokers {
            if broker.hosts.is_empty() {
                return Err(ConfigError::new(
                    format!("brokers.{}.hosts", broker.name),
                    "at least one host is required",
                ));
            }
            if broker.heartbeat < Duration::from_secs(1)
                || broker.heartbeat > Duration::from_secs(u64::from(u16::MAX))
            {
                return Err(ConfigError::new(
                    format!("brokers.{}.heartbeat", broker.name),
                    "heartbeat must be between 1 and 65535 seconds (AMQP wire limit)",
                ));
            }

            broker.hosts.sort_unstable();
            Self::validate_broker_tls(broker)?;
        }
        self.brokers
            .sort_unstable_by(|left, right| left.name.cmp(&right.name));
        let broker_names: HashSet<_> = self
            .brokers
            .iter()
            .map(|broker| broker.name.as_str())
            .collect();

        Self::validate_unique_worker_names(&self.workers)?;
        for worker in &mut self.workers {
            Self::validate_worker(worker, &broker_names, self.delay.mode)?;

            worker
                .subscriptions
                .sort_unstable_by(|left, right| left.name.cmp(&right.name));
        }
        self.workers
            .sort_unstable_by(|left, right| left.name.cmp(&right.name));

        Self::validate_routes(&self.routes, self.topology_mode, &broker_names)?;
        Self::validate_route_bindings(&self.routes, self.topology_mode, &self.workers)?;

        Self::validate_dead_letter(self.dead_letter.as_ref(), self.topology_mode)?;

        Self::validate_delay(&self.delay)?;
        if self.delay.mode == DelayMode::TtlReliable
            && self.publisher.effective_safety() != SafetyMode::Safe
        {
            return Err(ConfigError::new(
                "publisher.safety",
                "ttl_reliable requires safe publisher confirms",
            ));
        }
        if let Some(reliable) = &mut self.delay.reliable {
            reliable.destinations.sort_unstable();
        }

        if self.consumer.wait_timeout < Duration::from_secs(1)
            || self.consumer.wait_timeout > Duration::from_hours(24)
        {
            return Err(ConfigError::new(
                "consumer.wait_timeout",
                "wait_timeout must be between 1 second and 24 hours",
            ));
        }

        if self.consumer.max_attempts == Some(0) {
            return Err(ConfigError::new(
                "consumer.max_attempts",
                "max_attempts must be a positive integer",
            ));
        }

        Self::validate_publisher(&self.publisher)?;

        let fingerprint = ConfigFingerprint::calculate(&self);

        Ok(ValidatedConfig {
            brokers: self.brokers,
            workers: self.workers,
            topology_mode: self.topology_mode,
            routes: self.routes,
            delay: self.delay,
            dead_letter: self.dead_letter,
            delivery_limit: self.delivery_limit,
            publisher: self.publisher,
            consumer: self.consumer,
            queue_type: self.queue_type,
            queue_durable: self.queue_durable,
            fingerprint,
        })
    }

    /// Broker names index the validated registry: `ValidatedConfig::broker()`
    /// resolves by name, so a duplicate would silently shadow the later entry.
    fn validate_unique_broker_names(brokers: &[BrokerConfig]) -> Result<(), ConfigError> {
        let mut seen: HashSet<&str> = HashSet::new();
        for broker in brokers {
            if !seen.insert(broker.name.as_str()) {
                return Err(ConfigError::new(
                    format!("brokers.{}", broker.name),
                    "broker name must be unique",
                ));
            }
        }
        Ok(())
    }

    /// Worker names index the validated registry: `ValidatedConfig::worker()`
    /// resolves by name, so a duplicate would silently shadow the later entry.
    fn validate_unique_worker_names(workers: &[WorkerProfile]) -> Result<(), ConfigError> {
        let mut seen: HashSet<&str> = HashSet::new();
        for worker in workers {
            if !seen.insert(worker.name.as_str()) {
                return Err(ConfigError::new(
                    format!("workers.{}", worker.name),
                    "worker name must be unique",
                ));
            }
        }
        Ok(())
    }

    /// Publisher settings that no longer have a valid non-default form are
    /// rejected with the safety opt-out spelled out.
    fn validate_publisher(publisher: &PublisherConfigSection) -> Result<(), ConfigError> {
        if !publisher.mandatory {
            return Err(ConfigError::new(
                "publisher.mandatory",
                "mandatory=false is no longer supported: mandatory routing is part of the safe \
                 delivery guarantee; opt out with publisher.safety = \"unsafe\" or \"blind\" \
                 instead",
            ));
        }
        if publisher.confirm_timeout < Duration::from_secs(1) {
            return Err(ConfigError::new(
                "publisher.confirm_timeout",
                "confirm_timeout must be at least 1 second",
            ));
        }
        if publisher.flush_interval > Duration::from_hours(1) {
            return Err(ConfigError::new(
                "publisher.flush_interval",
                "flush_interval must be at most 1 hour",
            ));
        }
        Ok(())
    }

    /// Publish routes must name an existing broker: a route pointing at a
    /// broker that never connects would declare its exchange on nothing and
    /// bind no queue. Route exchanges are declared (Declare) or passively
    /// verified (Verify) from the compiled plan, so an exchange name over
    /// the AMQP short-string bound fails here instead of at the transport.
    fn validate_routes(
        routes: &BTreeMap<String, RouteConfig>,
        topology_mode: TopologyMode,
        broker_names: &HashSet<&str>,
    ) -> Result<(), ConfigError> {
        for (name, route) in routes {
            if !broker_names.contains(route.broker.as_str()) {
                return Err(ConfigError::new(
                    format!("routes.{name}.broker"),
                    "references an unknown broker",
                ));
            }
            if topology_mode != TopologyMode::External && !is_valid_short_string(&route.exchange) {
                return Err(ConfigError::new(
                    format!("routes.{name}.exchange"),
                    SHORT_STRING_ERROR,
                ));
            }
        }
        Ok(())
    }

    /// Expanded route bindings only exist in Declare mode: the reconciler
    /// applies bindings there and nowhere else, so a `{queue}`-resolved key
    /// over the AMQP short-string bound is rejected at configuration time
    /// instead of failing `bind_queue` and permanently failing the shared
    /// pool.
    fn validate_route_binding(
        routes: &BTreeMap<String, RouteConfig>,
        topology_mode: TopologyMode,
        queue: &str,
        broker: &str,
    ) -> Result<(), ConfigError> {
        if topology_mode != TopologyMode::Declare {
            return Ok(());
        }
        for (name, route) in routes {
            if route.exchange.is_empty() || route.broker != broker {
                continue;
            }
            let occurrences = route.routing_key.matches("{queue}").count();
            if Self::expanded_key_overflows(&route.routing_key, occurrences, queue) {
                return Err(ConfigError::new(
                    format!("routes.{name}.routing_key"),
                    "the expanded binding key must contain at most 255 UTF-8 bytes and no NUL: \
                     the '{queue}' template resolves every hosted subscription queue name into \
                     this route's binding key",
                ));
            }
        }
        Ok(())
    }

    /// Config-wide variant of [`Self::validate_route_binding`]: routes are
    /// the outer loop so the `{queue}` occurrence count — whose substring
    /// search dominates the check — is computed once per route instead of
    /// once per route and subscription pair.
    fn validate_route_bindings(
        routes: &BTreeMap<String, RouteConfig>,
        topology_mode: TopologyMode,
        workers: &[WorkerProfile],
    ) -> Result<(), ConfigError> {
        if topology_mode != TopologyMode::Declare {
            return Ok(());
        }
        for (name, route) in routes {
            if route.exchange.is_empty() {
                continue;
            }
            let occurrences = route.routing_key.matches("{queue}").count();
            for worker in workers {
                for subscription in &worker.subscriptions {
                    if subscription.broker != route.broker {
                        continue;
                    }
                    if Self::expanded_key_overflows(
                        &route.routing_key,
                        occurrences,
                        &subscription.queue,
                    ) {
                        return Err(ConfigError::new(
                            format!("routes.{name}.routing_key"),
                            "the expanded binding key must contain at most 255 UTF-8 bytes and no NUL: \
                             the '{queue}' template resolves every hosted subscription queue name into \
                             this route's binding key",
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Overflow test for a `{queue}`-expanded binding key, without
    /// materializing the expansion: every occurrence contributes the queue
    /// name instead of the template, and the template bytes it replaces
    /// cannot exceed the template length, so the subtraction cannot
    /// underflow.
    fn expanded_key_overflows(routing_key: &str, occurrences: usize, queue: &str) -> bool {
        let expanded_len =
            routing_key.len() - "{queue}".len() * occurrences + queue.len() * occurrences;
        expanded_len > u8::MAX as usize
            || routing_key.as_bytes().contains(&0)
            || queue.as_bytes().contains(&0)
    }

    /// Dead-letter destinations are declared (Declare) or verified (Verify)
    /// whenever the dead-letter topology is enabled; External applies
    /// nothing. `routing_key: None` resolves to each subscription's
    /// (already validated) queue name, so only the configured values can
    /// overflow the AMQP short-string bound.
    fn validate_dead_letter(
        dead_letter: Option<&DeadLetterConfig>,
        topology_mode: TopologyMode,
    ) -> Result<(), ConfigError> {
        let Some(dead_letter) = dead_letter.filter(|dead_letter| dead_letter.enabled) else {
            return Ok(());
        };
        if topology_mode == TopologyMode::External {
            return Ok(());
        }
        for (field, value) in [
            ("exchange", &dead_letter.exchange),
            ("queue", &dead_letter.queue),
        ] {
            if !is_valid_short_string(value) {
                return Err(ConfigError::new(
                    format!("dead_letter.{field}"),
                    SHORT_STRING_ERROR,
                ));
            }
        }
        if let Some(routing_key) = &dead_letter.routing_key
            && !is_valid_short_string(routing_key)
        {
            return Err(ConfigError::new(
                "dead_letter.routing_key",
                SHORT_STRING_ERROR,
            ));
        }
        Ok(())
    }

    /// Enforces the TLS contract documented on [`TlsConfig`]: a `server_name`
    /// differing from the first (sorted) host is rejected instead of being
    /// silently ignored by the transport.
    fn validate_broker_tls(broker: &BrokerConfig) -> Result<(), ConfigError> {
        let tls = &broker.tls;
        if !tls.enabled {
            return Ok(());
        }
        let first_host = broker
            .hosts
            .first()
            .map(|endpoint| endpoint.host.as_str())
            .unwrap_or_default();
        if let Some(server_name) = &tls.server_name
            && server_name != first_host
        {
            return Err(ConfigError::new(
                format!("brokers.{}.tls.server_name", broker.name),
                format!(
                    "'{server_name}' overrides the TLS server name, which the AMQP transport \
                     (lapin 4.10) cannot do: SNI is always the connection host; supported \
                     value: '{first_host}'"
                ),
            ));
        }
        Ok(())
    }

    /// The consumer tag derived at consume time as
    /// `rabbit-rs.{subscription.name}` (consumer/set.rs) must stay a valid
    /// AMQP short string: a tag over the bound would fail `basic.consume`
    /// and permanently fail the shared pool. The path stays bounded so the
    /// diagnostic never echoes the oversized name.
    fn validate_generated_consumer_tag(worker_name: &str, name: &str) -> Result<(), ConfigError> {
        // `rabbit-rs.` is ASCII, so the tag overflows or contains NUL only
        // through the name; the check stays allocation-free because it runs
        // for every subscription of every validated configuration.
        const TAG_PREFIX: &str = "rabbit-rs.";
        if u8::try_from(name.len() + TAG_PREFIX.len()).is_ok() && !name.as_bytes().contains(&0) {
            return Ok(());
        }
        Err(ConfigError::new(
            format!("workers.{worker_name}.subscriptions.name"),
            "subscription name is too long: the generated consumer tag (\"rabbit-rs.\" \
             prefix plus the name) must contain at most 255 UTF-8 bytes and no NUL",
        ))
    }

    fn validate_worker(
        worker: &WorkerProfile,
        broker_names: &HashSet<&str>,
        delay_mode: DelayMode,
    ) -> Result<(), ConfigError> {
        let worker_name = worker.name.as_str();
        if worker.subscriptions.is_empty() {
            return Err(ConfigError::new(
                format!("workers.{worker_name}.subscriptions"),
                "at least one subscription is required",
            ));
        }
        let mut subscription_names: HashSet<&str> = HashSet::new();
        for subscription in &worker.subscriptions {
            let path = format!("workers.{worker_name}.subscriptions.{}", subscription.name);
            if !subscription_names.insert(subscription.name.as_str()) {
                return Err(ConfigError::new(
                    path,
                    "subscription name must be unique within a worker profile",
                ));
            }
            // The consumer tag is derived at consume time as
            // `rabbit-rs.{subscription.name}` (consumer/set.rs); see
            // `validate_generated_consumer_tag`.
            Self::validate_generated_consumer_tag(worker_name, &subscription.name)?;
            if !broker_names.contains(subscription.broker.as_str()) {
                return Err(ConfigError::new(
                    path + ".broker",
                    "references an unknown broker",
                ));
            }
            if !is_valid_short_string(&subscription.queue) {
                return Err(ConfigError::new(path + ".queue", SHORT_STRING_ERROR));
            }
            if subscription.weight == 0 {
                return Err(ConfigError::new(
                    path + ".weight",
                    "weight must be greater than zero",
                ));
            }
            if subscription.max_buffered_bytes == 0 {
                return Err(ConfigError::new(
                    path + ".max_buffered_bytes",
                    "max_buffered_bytes must be greater than zero: zero classifies every \
                     delivery as oversized, which the consumer then acknowledges and discards",
                ));
            }
            Self::validate_reliable_consumer_ack(subscription, delay_mode, &path)?;
            let prefetch_base = format!(
                "workers.{worker_name}.subscriptions.{}.prefetch",
                subscription.name
            );
            match subscription.prefetch {
                PrefetchConfig::Fixed(0) => {
                    return Err(ConfigError::new(
                        prefetch_base,
                        "prefetch must be greater than zero",
                    ));
                }
                PrefetchConfig::Fixed(_) => {}
                PrefetchConfig::Adaptive {
                    initial,
                    min,
                    max,
                    target_buffer,
                } => {
                    if min == 0 {
                        return Err(ConfigError::new(
                            format!("{prefetch_base}.min"),
                            "min must be greater than zero",
                        ));
                    }
                    if max < min {
                        return Err(ConfigError::new(
                            format!("{prefetch_base}.max"),
                            "max must be greater than or equal to min",
                        ));
                    }
                    if initial < min || initial > max {
                        return Err(ConfigError::new(
                            format!("{prefetch_base}.initial"),
                            "initial must be within [min, max]",
                        ));
                    }
                    if target_buffer.is_zero() {
                        return Err(ConfigError::new(
                            format!("{prefetch_base}.target_buffer_seconds"),
                            "target_buffer_seconds must be greater than zero",
                        ));
                    }
                    if subscription.early_ack || subscription.no_ack {
                        return Err(ConfigError::new(
                            format!("{prefetch_base}.mode"),
                            "adaptive prefetch requires consumer acknowledgements: \
                             early_ack and no_ack must be false",
                        ));
                    }
                }
            }
            if subscription.no_ack && !subscription.early_ack {
                return Err(ConfigError::new(
                    path + ".no_ack",
                    "no_ack requires early_ack: broker-side auto-ack bypasses prefetch, so an \
                     unattended consumer would buffer deliveries without any bound",
                ));
            }
        }
        Ok(())
    }

    fn validate_reliable_consumer_ack(
        subscription: &SubscriptionConfig,
        delay_mode: DelayMode,
        path: &str,
    ) -> Result<(), ConfigError> {
        if delay_mode == DelayMode::TtlReliable {
            let field = if subscription.no_ack {
                Some("no_ack")
            } else if subscription.early_ack {
                Some("early_ack")
            } else {
                None
            };
            if let Some(field) = field {
                return Err(ConfigError::new(
                    format!("{path}.{field}"),
                    "ttl_reliable requires manual consumer acknowledgements",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_delay(delay: &DelayConfig) -> Result<(), ConfigError> {
        match (delay.mode, &delay.reliable) {
            (DelayMode::TtlReliable, Some(reliable)) => {
                if delay
                    .buckets
                    .iter()
                    .any(|bucket| bucket.as_millis() > u128::from(u32::MAX))
                {
                    return Err(ConfigError::new(
                        "delay.buckets",
                        "ttl_reliable buckets must fit the broker millisecond range",
                    ));
                }
                if reliable.max_messages <= 0 {
                    return Err(ConfigError::new(
                        "delay.reliable.max_messages",
                        "must be greater than zero",
                    ));
                }
                if reliable.max_bytes <= 0 {
                    return Err(ConfigError::new(
                        "delay.reliable.max_bytes",
                        "must be greater than zero",
                    ));
                }
                if reliable.destinations.is_empty() || reliable.destinations.len() > 128 {
                    return Err(ConfigError::new(
                        "delay.reliable.destinations",
                        "must contain between 1 and 128 destinations",
                    ));
                }
                let mut seen = HashSet::new();
                for (index, destination) in reliable.destinations.iter().enumerate() {
                    for (field, value) in [
                        ("exchange", &destination.exchange),
                        ("routing_key", &destination.routing_key),
                    ] {
                        if value.len() > 255 || value.contains('\0') {
                            return Err(ConfigError::new(
                                format!("delay.reliable.destinations.{index}.{field}"),
                                "must be at most 255 bytes and contain no NUL",
                            ));
                        }
                    }
                    if !seen.insert((&destination.exchange, &destination.routing_key)) {
                        return Err(ConfigError::new(
                            format!("delay.reliable.destinations.{index}"),
                            "duplicate destination",
                        ));
                    }
                }
            }
            (DelayMode::TtlReliable, None) => {
                return Err(ConfigError::new(
                    "delay.reliable",
                    "required for ttl_reliable mode",
                ));
            }
            (_, Some(_)) => {
                return Err(ConfigError::new(
                    "delay.reliable",
                    "only allowed for ttl_reliable mode",
                ));
            }
            (_, None) => {}
        }
        if delay.buckets.is_empty() {
            return Err(ConfigError::new(
                "delay.buckets",
                "at least one TTL bucket is required",
            ));
        }
        if delay.buckets.len() > delay.max_buckets {
            return Err(ConfigError::new(
                "delay.buckets",
                format!(
                    "TTL bucket count {} exceeds configured maximum {}",
                    delay.buckets.len(),
                    delay.max_buckets
                ),
            ));
        }
        if delay.buckets.contains(&Duration::ZERO) {
            return Err(ConfigError::new(
                "delay.buckets",
                "TTL buckets must be greater than zero",
            ));
        }
        Ok(())
    }
}

/// Canonical configuration accepted by the runtime registry.
#[derive(Clone, Debug)]
pub struct ValidatedConfig {
    brokers: Vec<BrokerConfig>,
    workers: Vec<WorkerProfile>,
    topology_mode: TopologyMode,
    routes: BTreeMap<String, RouteConfig>,
    delay: DelayConfig,
    dead_letter: Option<DeadLetterConfig>,
    delivery_limit: Option<u32>,
    publisher: PublisherConfigSection,
    consumer: ConsumerConfigSection,
    queue_type: QueueKind,
    queue_durable: bool,
    fingerprint: ConfigFingerprint,
}

/// Prefix marking a worker profile name synthesized on first use (the
/// Laravel `auto_subscribe` contract). Synthesized profiles carry exactly
/// one subscription named `auto`, mirroring the defaults the Laravel
/// compiler emits for a fixed-prefetch connection.
pub const AUTO_PROFILE_PREFIX: &str = "__auto__.";

impl ValidatedConfig {
    #[must_use]
    pub fn broker(&self, name: &str) -> Option<&BrokerConfig> {
        self.brokers.iter().find(|broker| broker.name == name)
    }

    #[must_use]
    pub fn worker(&self, name: &str) -> Option<&WorkerProfile> {
        self.workers.iter().find(|worker| worker.name == name)
    }

    /// Synthesizes the default worker profile for an `__auto__.name` profile.
    ///
    /// The auto path resolves queues that no configured profile covers: the
    /// synthesized profile subscribes to the queue named after the prefix on
    /// the single configured broker, with the same defaults the Laravel
    /// compiler emits (weight 1, priority class 0, fixed prefetch 64,
    /// 30 s starvation, acknowledgements on). The profile is validated with
    /// the same rules as configured profiles, so every bound applies.
    ///
    /// # Errors
    ///
    /// Returns a [`ConfigError`] when the name lacks the `__auto__.` prefix,
    /// carries an empty queue part, more than one broker is configured, or the
    /// synthesized profile fails validation.
    pub fn synthesize_auto_profile(&self, profile: &str) -> Result<WorkerProfile, ConfigError> {
        const SUBSCRIPTION_NAME: &str = "auto";
        let Some(queue) = profile.strip_prefix(AUTO_PROFILE_PREFIX) else {
            return Err(ConfigError::new(
                format!("workers.{profile}"),
                "unknown worker profile",
            ));
        };
        if queue.is_empty() {
            return Err(ConfigError::new(
                format!("workers.{profile}"),
                "automatic profile names must carry a queue after __auto__.",
            ));
        }
        if !is_valid_short_string(queue) {
            return Err(ConfigError::new(
                format!("workers.__auto__.subscriptions.{SUBSCRIPTION_NAME}.queue"),
                SHORT_STRING_ERROR,
            ));
        }
        if self.brokers.len() != 1 {
            return Err(ConfigError::new(
                format!("workers.{profile}.subscriptions.{SUBSCRIPTION_NAME}.broker"),
                "automatic profiles require a single configured broker; \
                 declare this profile under workers.*",
            ));
        }
        let worker = WorkerProfile {
            name: profile.to_owned(),
            subscriptions: vec![SubscriptionConfig {
                name: SUBSCRIPTION_NAME.to_owned(),
                broker: self.brokers[0].name.clone(),
                queue: queue.to_owned(),
                weight: 1,
                prefetch: PrefetchConfig::Fixed(64),
                max_buffered_bytes: default_max_buffered_bytes(),
                early_ack: false,
                no_ack: false,
            }],
            scheduler: SchedulerConfig::weighted_fair(),
        };
        let broker_names: HashSet<&str> = self.brokers.iter().map(|b| b.name.as_str()).collect();
        Config::validate_worker(&worker, &broker_names, self.delay.mode)?;
        Config::validate_route_binding(
            self.routes(),
            self.topology_mode(),
            queue,
            &self.brokers[0].name,
        )?;
        Ok(worker)
    }

    /// Returns all worker profiles in canonical order.
    #[must_use]
    pub fn worker_profiles(&self) -> &[WorkerProfile] {
        &self.workers
    }

    #[must_use]
    pub const fn topology_mode(&self) -> TopologyMode {
        self.topology_mode
    }

    /// Returns the publish-side routes keyed by route name (deterministic,
    /// name-sorted iteration order).
    #[must_use]
    pub const fn routes(&self) -> &BTreeMap<String, RouteConfig> {
        &self.routes
    }

    #[must_use]
    pub const fn delay(&self) -> &DelayConfig {
        &self.delay
    }

    #[must_use]
    pub const fn dead_letter(&self) -> Option<&DeadLetterConfig> {
        self.dead_letter.as_ref()
    }

    #[must_use]
    pub const fn delivery_limit(&self) -> Option<u32> {
        self.delivery_limit
    }

    #[must_use]
    pub const fn publisher(&self) -> PublisherConfigSection {
        self.publisher
    }

    #[must_use]
    pub const fn consumer(&self) -> ConsumerConfigSection {
        self.consumer
    }

    #[must_use]
    pub const fn queue_type(&self) -> QueueKind {
        self.queue_type
    }

    #[must_use]
    pub const fn queue_durable(&self) -> bool {
        self.queue_durable
    }

    #[must_use]
    pub const fn fingerprint(&self) -> &ConfigFingerprint {
        &self.fingerprint
    }
}

/// A non-reversible identity for normalized configuration, including credentials.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConfigFingerprint([u8; 32]);

impl ConfigFingerprint {
    pub(crate) const fn into_bytes(self) -> [u8; 32] {
        self.0
    }

    fn calculate(config: &Config) -> Self {
        let mut digest = Sha256::new();

        hash_value(&mut digest, topology_mode_name(config.topology_mode));
        for broker in &config.brokers {
            hash_broker(&mut digest, broker);
        }
        for worker in &config.workers {
            hash_value(&mut digest, &worker.name);
            hash_value(&mut digest, scheduler_name(worker.scheduler.strategy));
            for subscription in &worker.subscriptions {
                hash_value(&mut digest, &subscription.name);
                hash_value(&mut digest, &subscription.broker);
                hash_value(&mut digest, &subscription.queue);
                digest.update(subscription.weight.to_be_bytes());
                match subscription.prefetch {
                    PrefetchConfig::Fixed(value) => {
                        hash_value(&mut digest, "prefetch:fixed");
                        digest.update(value.to_be_bytes());
                    }
                    PrefetchConfig::Adaptive {
                        initial,
                        min,
                        max,
                        target_buffer,
                    } => {
                        hash_value(&mut digest, "prefetch:adaptive");
                        digest.update(initial.to_be_bytes());
                        digest.update(min.to_be_bytes());
                        digest.update(max.to_be_bytes());
                        digest.update(
                            u64::try_from(target_buffer.as_millis())
                                .unwrap_or(u64::MAX)
                                .to_be_bytes(),
                        );
                    }
                }
                digest.update(subscription.max_buffered_bytes.to_be_bytes());
                hash_value(
                    &mut digest,
                    if subscription.early_ack {
                        "early_ack"
                    } else {
                        "no_early_ack"
                    },
                );
                hash_value(
                    &mut digest,
                    if subscription.no_ack { "no_ack" } else { "ack" },
                );
            }
        }

        hash_delay(&mut digest, &config.delay);

        if let Some(dl) = &config.dead_letter {
            hash_value(&mut digest, "dead_letter");
            hash_value(&mut digest, if dl.enabled { "1" } else { "0" });
            hash_value(&mut digest, &dl.exchange);
            hash_value(&mut digest, &dl.queue);
            hash_value(&mut digest, dl.routing_key.as_deref().unwrap_or_default());
        } else {
            hash_value(&mut digest, "no_dead_letter");
        }
        if let Some(limit) = config.delivery_limit {
            hash_value(&mut digest, "delivery_limit");
            digest.update(limit.to_be_bytes());
        } else {
            hash_value(&mut digest, "no_delivery_limit");
        }

        // Routes declare broker topology, so unlike `flush_interval` they
        // split the fingerprint: a different declared route is a different
        // pool. BTreeMap iteration keeps the digest deterministic.
        for (name, route) in &config.routes {
            hash_value(&mut digest, "route");
            hash_value(&mut digest, name);
            hash_value(&mut digest, &route.broker);
            hash_value(&mut digest, &route.exchange);
            hash_value(&mut digest, &route.routing_key);
        }

        hash_publisher(&mut digest, &config.publisher);
        hash_consumer(&mut digest, &config.consumer);

        hash_value(
            &mut digest,
            match config.queue_type {
                QueueKind::Classic => "queue_type:classic",
                QueueKind::Quorum => "queue_type:quorum",
            },
        );
        hash_value(
            &mut digest,
            if config.queue_durable {
                "queue_durable:true"
            } else {
                "queue_durable:false"
            },
        );

        Self(digest.finalize().into())
    }
}

fn hash_delay(digest: &mut Sha256, delay: &DelayConfig) {
    hash_value(digest, delay_mode_name(delay.mode));
    hash_value(digest, &format!("{:?}", delay.buckets));
    digest.update(delay.max_buckets.to_be_bytes());
    digest.update(delay.queue_expiry_margin.as_secs().to_be_bytes());
    if let Some(reliable) = &delay.reliable {
        digest.update(reliable.max_messages.to_be_bytes());
        digest.update(reliable.max_bytes.to_be_bytes());
        for destination in &reliable.destinations {
            hash_value(digest, &destination.exchange);
            hash_value(digest, &destination.routing_key);
        }
    }
}

fn hash_broker(digest: &mut Sha256, broker: &BrokerConfig) {
    hash_value(digest, &broker.name);
    hash_value(digest, &broker.vhost);
    hash_value(digest, &broker.credentials.username);
    hash_value(digest, broker.credentials.password.expose_secret());
    hash_value(digest, if broker.tls.enabled { "tls" } else { "plain" });
    hash_value(digest, tls_verify_name(broker.tls.verify));
    hash_value(
        digest,
        broker.tls.server_name.as_deref().unwrap_or_default(),
    );
    hash_value(
        digest,
        broker
            .tls
            .ca_cert
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .as_deref()
            .unwrap_or_default(),
    );
    hash_value(
        digest,
        broker
            .tls
            .client_cert
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .as_deref()
            .unwrap_or_default(),
    );
    hash_value(
        digest,
        broker
            .tls
            .client_key
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .as_deref()
            .unwrap_or_default(),
    );
    digest.update(broker.heartbeat.as_secs().to_be_bytes());
    for endpoint in &broker.hosts {
        hash_value(digest, &endpoint.host);
        digest.update(endpoint.port.to_be_bytes());
    }
}

fn hash_publisher(digest: &mut Sha256, publisher: &PublisherConfigSection) {
    hash_value(digest, "publisher");
    hash_value(digest, safety_mode_name(publisher.safety));
    hash_value(
        digest,
        if publisher.confirms {
            "confirms"
        } else {
            "no_confirms"
        },
    );
    // `publisher.mandatory` is validated to `true` before fingerprinting, so a
    // dead value must not split pools.
    digest.update(publisher.confirm_timeout.as_millis().to_be_bytes());
}

fn hash_consumer(digest: &mut Sha256, consumer: &ConsumerConfigSection) {
    hash_value(digest, "consumer");
    digest.update(consumer.wait_timeout.as_millis().to_be_bytes());
    digest.update(consumer.max_attempts.unwrap_or(0).to_be_bytes());
}

fn hash_value(digest: &mut Sha256, value: &str) {
    digest.update(value.len().to_be_bytes());
    digest.update(value.as_bytes());
}

const fn tls_verify_name(verify: TlsVerify) -> &'static str {
    match verify {
        TlsVerify::Peer => "peer",
    }
}

const fn topology_mode_name(mode: TopologyMode) -> &'static str {
    match mode {
        TopologyMode::Declare => "declare",
        TopologyMode::Verify => "verify",
        TopologyMode::External => "external",
    }
}

const fn scheduler_name(strategy: SchedulerStrategy) -> &'static str {
    match strategy {
        SchedulerStrategy::WeightedFair => "weighted_fair",
    }
}

const fn delay_mode_name(mode: DelayMode) -> &'static str {
    match mode {
        DelayMode::Auto => "auto",
        DelayMode::Plugin => "plugin",
        DelayMode::Ttl => "ttl",
        DelayMode::TtlReliable => "ttl_reliable",
    }
}

const fn safety_mode_name(mode: SafetyMode) -> &'static str {
    match mode {
        SafetyMode::Blind => "blind",
        SafetyMode::Unsafe => "unsafe",
        SafetyMode::Safe => "safe",
    }
}

fn deserialize_duration_seconds<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    u64::deserialize(deserializer).map(Duration::from_secs)
}

fn deserialize_duration_seconds_opt<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<u64>::deserialize(deserializer).map(|seconds| seconds.map(Duration::from_secs))
}

fn deserialize_duration_millis<'de, D>(deserializer: D) -> Result<Duration, D::Error>
where
    D: Deserializer<'de>,
{
    u64::deserialize(deserializer).map(Duration::from_millis)
}

fn deserialize_duration_seconds_vec<'de, D>(deserializer: D) -> Result<Vec<Duration>, D::Error>
where
    D: Deserializer<'de>,
{
    Vec::<u64>::deserialize(deserializer)
        .map(|secs| secs.into_iter().map(Duration::from_secs).collect())
}

fn default_max_buffered_bytes() -> u64 {
    64 * 1024 * 1024
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use serde_json::json;

    use super::{
        BrokerConfig, Config, ConfigFingerprint, ConsumerConfigSection, Credentials,
        DeadLetterConfig, DelayConfig, Endpoint, PrefetchConfig, PublisherConfigSection,
        RouteConfig, SafetyMode, SchedulerConfig, SchedulerStrategy, SubscriptionConfig, TlsConfig,
        TlsVerify, TopologyMode, ValidatedConfig, WorkerProfile,
    };
    use crate::transport::QueueKind;
    use crate::transport::lapin::connection_uri;

    fn broker(hosts: Vec<Endpoint>) -> BrokerConfig {
        BrokerConfig {
            name: "default".to_owned(),
            hosts,
            vhost: "/".to_owned(),
            credentials: Credentials::new("guest", "super-secret"),
            tls: TlsConfig::disabled(),
            heartbeat: Duration::from_secs(30),
        }
    }

    fn subscription(prefetch: u16) -> SubscriptionConfig {
        SubscriptionConfig {
            name: "default".to_owned(),
            broker: "default".to_owned(),
            queue: "jobs".to_owned(),
            weight: 1,
            prefetch: PrefetchConfig::Fixed(prefetch),
            max_buffered_bytes: 64 * 1024 * 1024,
            early_ack: false,
            no_ack: false,
        }
    }

    fn worker(prefetch: u16) -> WorkerProfile {
        WorkerProfile {
            name: "main".to_owned(),
            subscriptions: vec![subscription(prefetch)],
            scheduler: SchedulerConfig::weighted_fair(),
        }
    }

    fn config(hosts: Vec<Endpoint>) -> Config {
        Config {
            brokers: vec![broker(hosts)],
            workers: vec![worker(16)],
            topology_mode: TopologyMode::Declare,
            routes: BTreeMap::new(),
            delay: DelayConfig::default(),
            dead_letter: None,
            delivery_limit: None,
            publisher: PublisherConfigSection::default(),
            consumer: ConsumerConfigSection::default(),
            queue_type: QueueKind::Quorum,
            queue_durable: true,
        }
    }

    #[test]
    fn rejects_broker_without_host() {
        let error = config(Vec::new()).validate().unwrap_err();

        assert_eq!(error.path(), "brokers.default.hosts");
    }

    #[test]
    fn rejects_zero_prefetch() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers = vec![worker(0)];

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "workers.main.subscriptions.default.prefetch");
    }

    #[test]
    fn subscription_queue_names_obey_amqp_short_string_limits_in_every_topology_mode() {
        for topology_mode in [
            TopologyMode::Declare,
            TopologyMode::Verify,
            TopologyMode::External,
        ] {
            for queue in ["q".repeat(256), "queue\0name".to_owned(), "é".repeat(128)] {
                let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
                candidate.topology_mode = topology_mode;
                candidate.workers[0].subscriptions[0].queue = queue.clone();

                let Err(error) = candidate.validate() else {
                    panic!(
                        "invalid queue short strings must fail configuration ({topology_mode:?})"
                    );
                };

                assert_eq!(
                    error.path(),
                    "workers.main.subscriptions.default.queue",
                    "unexpected path for {topology_mode:?}"
                );
                assert!(
                    !error.to_string().contains(&queue),
                    "diagnostic must not repeat the invalid queue value"
                );
            }

            let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
            candidate.topology_mode = topology_mode;
            candidate.workers[0].subscriptions[0].queue = "é".repeat(127) + "a";
            candidate
                .validate()
                .expect("a 255-byte UTF-8 queue name is valid");
        }
    }

    #[test]
    fn subscription_names_keep_the_generated_consumer_tag_within_amqp_limits() {
        for name in ["n".repeat(246), "bad\0name".to_owned()] {
            let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
            candidate.workers[0].subscriptions[0].name = name.clone();

            let Err(error) = candidate.validate() else {
                panic!("an overflowing generated consumer tag must fail configuration");
            };

            assert_eq!(
                error.path(),
                "workers.main.subscriptions.name",
                "the bounded path must not embed the invalid subscription name"
            );
            assert!(
                error.to_string().contains("consumer tag"),
                "the diagnostic must name the generated consumer tag limit, got: {error}"
            );
            assert!(
                !error.to_string().contains(&name),
                "diagnostic must not repeat the invalid subscription name"
            );
        }

        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].name = "n".repeat(245);
        candidate
            .validate()
            .expect("a 255-byte generated consumer tag is valid");
    }

    #[test]
    fn route_exchanges_and_expanded_bindings_obey_amqp_short_string_limits() {
        let events_route = |exchange: String, routing_key: &str| RouteConfig {
            broker: "default".to_owned(),
            exchange,
            routing_key: routing_key.to_owned(),
        };

        // An expanded binding key over the AMQP bound fails configuration in
        // Declare mode, where the reconciler binds every hosted queue.
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].queue = "q".repeat(250);
        candidate.routes.insert(
            "events".to_owned(),
            events_route("events".to_owned(), "events.{queue}"),
        );

        let Err(error) = candidate.validate() else {
            panic!("an overflowing expanded binding key must fail configuration");
        };
        assert_eq!(error.path(), "routes.events.routing_key");
        assert!(
            !error.to_string().contains(&"q".repeat(250)),
            "diagnostic must not repeat the expanded binding value"
        );

        // External mode never binds: the same configuration stays valid.
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.topology_mode = TopologyMode::External;
        candidate.workers[0].subscriptions[0].queue = "q".repeat(250);
        candidate.routes.insert(
            "events".to_owned(),
            events_route("events".to_owned(), "events.{queue}"),
        );
        candidate
            .validate()
            .expect("external mode never applies route bindings");

        // A 255-byte expanded key sits exactly at the bound.
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].queue = "q".repeat(255);
        candidate.routes.insert(
            "events".to_owned(),
            events_route("events".to_owned(), "{queue}"),
        );
        candidate
            .validate()
            .expect("a 255-byte expanded binding key is valid");

        // The route exchange itself is declared (Declare) or passively
        // verified (Verify); both must reject an overflow at config time.
        for topology_mode in [TopologyMode::Declare, TopologyMode::Verify] {
            let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
            candidate.topology_mode = topology_mode;
            candidate.routes.insert(
                "events".to_owned(),
                events_route("e".repeat(256), "{queue}"),
            );

            let Err(error) = candidate.validate() else {
                panic!("an overflowing route exchange must fail configuration ({topology_mode:?})");
            };
            assert_eq!(
                error.path(),
                "routes.events.exchange",
                "unexpected path for {topology_mode:?}"
            );
            assert!(
                !error.to_string().contains(&"e".repeat(256)),
                "diagnostic must not repeat the invalid exchange value ({topology_mode:?})"
            );
        }
    }

    #[test]
    fn dead_letter_destinations_obey_amqp_short_string_limits() {
        for (field, value) in [
            ("exchange", "s".repeat(256)),
            ("queue", "s".repeat(256)),
            ("routing_key", "s".repeat(256)),
            ("exchange", "bad\0value".to_owned()),
            ("queue", "bad\0value".to_owned()),
            ("routing_key", "bad\0value".to_owned()),
        ] {
            // Enabled: the destinations are declared or verified from the
            // compiled plan, so every overflow fails configuration.
            let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
            let mut dead_letter = DeadLetterConfig {
                enabled: true,
                exchange: "dead".to_owned(),
                queue: "dead-letters".to_owned(),
                routing_key: None,
            };
            match field {
                "exchange" => dead_letter.exchange = value.clone(),
                "queue" => dead_letter.queue = value.clone(),
                _ => dead_letter.routing_key = Some(value.clone()),
            }
            candidate.dead_letter = Some(dead_letter);

            let Err(error) = candidate.validate() else {
                panic!("an invalid dead-letter destination must fail configuration ({field})");
            };
            assert_eq!(
                error.path(),
                format!("dead_letter.{field}"),
                "unexpected path for {field}"
            );
            assert!(
                !error.to_string().contains(&value),
                "diagnostic must not repeat the invalid dead-letter value ({field})"
            );

            // Disabled: the dead-letter topology never materializes, so the
            // same values stay valid.
            let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
            let mut disabled = DeadLetterConfig {
                enabled: false,
                exchange: "dead".to_owned(),
                queue: "dead-letters".to_owned(),
                routing_key: None,
            };
            match field {
                "exchange" => disabled.exchange = value.clone(),
                "queue" => disabled.queue = value.clone(),
                _ => disabled.routing_key = Some(value.clone()),
            }
            candidate.dead_letter = Some(disabled);
            candidate
                .validate()
                .expect("disabled dead letters are never materialized");
        }

        // The default routing key falls back to each subscription's
        // (already validated) queue name.
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.dead_letter = Some(DeadLetterConfig {
            enabled: true,
            exchange: "dead".to_owned(),
            queue: "dead-letters".to_owned(),
            routing_key: None,
        });
        candidate
            .validate()
            .expect("routing_key None falls back to the validated queue name");
    }

    fn prefetch_candidate_json() -> serde_json::Value {
        json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false, "server_name": null},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {"strategy": "weighted_fair"}
            }],
            "topology_mode": "external"
        })
    }

    fn prefetch_candidate(prefetch: &serde_json::Value) -> Result<Config, serde_json::Error> {
        let mut value = prefetch_candidate_json();
        value["workers"][0]["subscriptions"][0]["prefetch"] = prefetch.clone();
        serde_json::from_value(value)
    }

    #[test]
    fn parses_plain_integer_prefetch_as_fixed() {
        let candidate = prefetch_candidate(&json!(16)).expect("plain integer prefetch parses");

        assert!(matches!(
            candidate.workers[0].subscriptions[0].prefetch,
            PrefetchConfig::Fixed(16)
        ));
    }

    #[test]
    fn subscription_rejects_legacy_scheduler_knobs() {
        for knob in ["priority_class", "starvation_after"] {
            let mut value = prefetch_candidate_json();
            value["workers"][0]["subscriptions"][0][knob] = json!(0);

            let error = serde_json::from_value::<Config>(value)
                .expect_err("weight-only scheduling rejects legacy scheduler knobs");

            assert!(
                error
                    .to_string()
                    .contains(&format!("unknown field `{knob}`")),
                "expected unknown field `{knob}`, got: {error}"
            );
        }
    }

    #[test]
    fn parses_fixed_union_prefetch() {
        let candidate = prefetch_candidate(&json!({"mode": "fixed", "value": 8}))
            .expect("fixed union prefetch parses");

        assert!(matches!(
            candidate.workers[0].subscriptions[0].prefetch,
            PrefetchConfig::Fixed(8)
        ));
    }

    #[test]
    fn parses_adaptive_union_prefetch() {
        let candidate = prefetch_candidate(&json!({
            "mode": "adaptive",
            "initial": 64,
            "min": 1,
            "max": 256,
            "target_buffer_seconds": 5
        }))
        .expect("adaptive union prefetch parses");

        assert_eq!(
            candidate.workers[0].subscriptions[0].prefetch,
            PrefetchConfig::Adaptive {
                initial: 64,
                min: 1,
                max: 256,
                target_buffer: Duration::from_secs(5),
            }
        );
    }

    #[test]
    fn rejects_unknown_prefetch_mode() {
        let result = prefetch_candidate(&json!({"mode": "dynamic", "value": 8}));

        assert!(result.is_err(), "unknown prefetch mode must fail to parse");
    }

    #[test]
    fn rejects_adaptive_union_missing_field() {
        let result = prefetch_candidate(&json!({"mode": "adaptive", "initial": 16, "max": 256}));

        assert!(
            result.is_err(),
            "adaptive union missing `min` must fail to parse"
        );
    }

    fn subscription_with(prefetch: PrefetchConfig) -> SubscriptionConfig {
        SubscriptionConfig {
            name: "default".to_owned(),
            broker: "default".to_owned(),
            queue: "jobs".to_owned(),
            weight: 1,
            prefetch,
            max_buffered_bytes: 64 * 1024 * 1024,
            early_ack: false,
            no_ack: false,
        }
    }

    fn worker_with(prefetch: PrefetchConfig) -> WorkerProfile {
        WorkerProfile {
            name: "main".to_owned(),
            subscriptions: vec![subscription_with(prefetch)],
            scheduler: SchedulerConfig::weighted_fair(),
        }
    }

    fn config_with(prefetch: PrefetchConfig) -> Config {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers = vec![worker_with(prefetch)];
        candidate
    }

    fn adaptive(initial: u16, min: u16, max: u16, target_buffer: Duration) -> PrefetchConfig {
        PrefetchConfig::Adaptive {
            initial,
            min,
            max,
            target_buffer,
        }
    }

    #[test]
    fn rejects_adaptive_min_zero() {
        let error = config_with(adaptive(16, 0, 256, Duration::from_secs(5)))
            .validate()
            .unwrap_err();
        assert_eq!(
            error.path(),
            "workers.main.subscriptions.default.prefetch.min"
        );
    }

    #[test]
    fn rejects_adaptive_max_below_min() {
        let error = config_with(adaptive(16, 8, 4, Duration::from_secs(5)))
            .validate()
            .unwrap_err();
        assert_eq!(
            error.path(),
            "workers.main.subscriptions.default.prefetch.max"
        );
    }

    #[test]
    fn rejects_adaptive_initial_outside_bounds() {
        let error = config_with(adaptive(512, 1, 256, Duration::from_secs(5)))
            .validate()
            .unwrap_err();
        assert_eq!(
            error.path(),
            "workers.main.subscriptions.default.prefetch.initial"
        );
    }

    #[test]
    fn rejects_adaptive_zero_target_buffer() {
        let error = config_with(adaptive(16, 1, 256, Duration::ZERO))
            .validate()
            .unwrap_err();
        assert_eq!(
            error.path(),
            "workers.main.subscriptions.default.prefetch.target_buffer_seconds"
        );
    }

    #[test]
    fn rejects_adaptive_with_early_ack() {
        let mut candidate = config_with(adaptive(16, 1, 256, Duration::from_secs(5)));
        candidate.workers[0].subscriptions[0].early_ack = true;
        let error = candidate.validate().unwrap_err();
        assert_eq!(
            error.path(),
            "workers.main.subscriptions.default.prefetch.mode"
        );
        assert!(
            error.to_string().contains("acknowledgements"),
            "error must explain the acknowledgement requirement, got: {error}"
        );
    }

    #[test]
    fn rejects_adaptive_with_no_ack() {
        let mut candidate = config_with(adaptive(16, 1, 256, Duration::from_secs(5)));
        candidate.workers[0].subscriptions[0].no_ack = true;
        let error = candidate.validate().unwrap_err();
        assert_eq!(
            error.path(),
            "workers.main.subscriptions.default.prefetch.mode"
        );
    }

    #[test]
    fn accepts_valid_adaptive_prefetch() {
        config_with(adaptive(16, 1, 256, Duration::from_secs(5)))
            .validate()
            .expect("valid adaptive prefetch");
    }

    #[test]
    fn fingerprint_distinguishes_prefetch_policies() {
        let fixed = config_with(PrefetchConfig::Fixed(16)).validate().unwrap();
        let adaptive = config_with(adaptive(16, 1, 256, Duration::from_secs(5)))
            .validate()
            .unwrap();
        let other_fixed = config_with(PrefetchConfig::Fixed(32)).validate().unwrap();

        assert_ne!(fixed.fingerprint(), adaptive.fingerprint());
        assert_ne!(fixed.fingerprint(), other_fixed.fingerprint());
        assert_eq!(
            fixed.fingerprint(),
            config_with(PrefetchConfig::Fixed(16))
                .validate()
                .unwrap()
                .fingerprint()
        );
    }

    #[test]
    fn rejects_duplicate_subscription_names_within_a_worker() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        let mut duplicated = worker(16);
        duplicated.subscriptions.push(SubscriptionConfig {
            name: "default".to_owned(),
            broker: "default".to_owned(),
            queue: "jobs.other".to_owned(),
            ..subscription(16)
        });
        candidate.workers = vec![duplicated];

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "workers.main.subscriptions.default");
        assert!(
            error
                .to_string()
                .contains("subscription name must be unique within a worker profile")
        );
    }

    #[test]
    fn rejects_duplicate_broker_names() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate
            .brokers
            .push(broker(vec![Endpoint::new("rabbit-2.local", 5672)]));

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "brokers.default");
        assert!(
            error.to_string().contains("broker name must be unique"),
            "error must state the uniqueness rule, got: {error}"
        );
    }

    #[test]
    fn rejects_duplicate_worker_names() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers.push(worker(16));

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "workers.main");
        assert!(
            error.to_string().contains("worker name must be unique"),
            "error must state the uniqueness rule, got: {error}"
        );
    }

    #[test]
    fn accepts_config_without_scheduler_max_in_flight() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair"
                }
            }],
            "topology_mode": "external"
        }))
        .expect("scheduler.max_in_flight is optional");

        candidate
            .validate()
            .expect("config without scheduler.max_in_flight is valid");
    }

    #[test]
    fn ignores_scheduler_max_in_flight_value() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair",
                    "max_in_flight": 8
                }
            }],
            "topology_mode": "external"
        }))
        .expect("scheduler.max_in_flight is deserialized but ignored");

        candidate
            .validate()
            .expect("max_in_flight below prefetch must not be validated");
    }

    #[test]
    fn accepts_scheduler_budget_at_the_canonical_path() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair",
                    "max_in_flight": 64
                }
            }],
            "topology_mode": "external"
        }))
        .expect("scheduler.max_in_flight is canonical");

        let validated = candidate
            .validate()
            .expect("canonical worker configuration");
        let worker = validated.worker("main").expect("worker");
        assert_eq!(worker.scheduler.strategy, SchedulerStrategy::WeightedFair);
    }

    #[test]
    fn rejects_the_legacy_worker_budget_with_an_actionable_path() {
        let error = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "max_in_flight": 64,
                "scheduler": {
                    "strategy": "weighted_fair"
                }
            }],
            "topology_mode": "external"
        }))
        .expect_err("legacy worker-level max_in_flight must be rejected");

        assert!(error.to_string().contains("unknown field"));
        assert!(error.to_string().contains("max_in_flight"));
    }

    #[test]
    fn rejects_unknown_topology_mode() {
        let error = "automatic".parse::<TopologyMode>().unwrap_err();

        assert_eq!(error.path(), "topology.mode");
    }

    #[test]
    fn normalizes_host_order() {
        let validated = config(vec![
            Endpoint::new("rabbit-b.local", 5672),
            Endpoint::new("rabbit-a.local", 5672),
        ])
        .validate()
        .unwrap();

        let hosts = validated.broker("default").unwrap().hosts();

        assert_eq!(hosts[0].host(), "rabbit-a.local");
        assert_eq!(hosts[1].host(), "rabbit-b.local");
    }

    #[test]
    fn debug_output_masks_credentials() {
        let candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);

        let debug = format!("{candidate:?}");

        assert!(!debug.contains("super-secret"));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn equivalent_configurations_have_the_same_fingerprint() {
        let first = config(vec![
            Endpoint::new("rabbit-b.local", 5672),
            Endpoint::new("rabbit-a.local", 5672),
        ])
        .validate()
        .unwrap();
        let second = config(vec![
            Endpoint::new("rabbit-a.local", 5672),
            Endpoint::new("rabbit-b.local", 5672),
        ])
        .validate()
        .unwrap();

        assert_eq!(first.fingerprint(), second.fingerprint());
    }

    #[test]
    fn credentials_remain_part_of_the_internal_fingerprint() {
        let first = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();
        let mut second = config(vec![Endpoint::new("rabbit.local", 5672)]);
        second.brokers[0].credentials = Credentials::new("guest", "different-secret");
        let second = second.validate().unwrap();

        assert_ne!(first.fingerprint(), second.fingerprint());
    }

    #[test]
    fn weight_is_part_of_the_fingerprint() {
        let mut base = config(vec![Endpoint::new("rabbit.local", 5672)]);
        base.workers = vec![worker(16)];
        let mut weight_changed = base.clone();
        weight_changed.workers[0].subscriptions[0].weight = 2;

        let base = base.validate().unwrap();
        let weight_changed = weight_changed.validate().unwrap();

        assert_ne!(base.fingerprint(), weight_changed.fingerprint());
    }

    #[test]
    fn retains_validated_worker_profiles() {
        let validated = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();

        let worker = validated.worker("main").unwrap();
        assert_eq!(worker.name, "main");
        assert_eq!(worker.subscriptions.len(), 1);
    }

    #[test]
    fn retains_validated_topology_mode() {
        let validated = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();

        assert_eq!(validated.topology_mode(), TopologyMode::Declare);
    }

    #[test]
    fn rejects_zero_subscription_weight() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].weight = 0;

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "workers.main.subscriptions.default.weight");
    }

    #[test]
    fn rejects_zero_max_buffered_bytes_with_exact_path() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].max_buffered_bytes = 0;

        let error = candidate.validate().unwrap_err();

        assert_eq!(
            error.path(),
            "workers.main.subscriptions.default.max_buffered_bytes"
        );
        assert!(
            error.to_string().contains("greater than zero"),
            "error must state the bound, got: {error}"
        );
    }

    #[test]
    fn rejects_subscription_with_unknown_broker() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].broker = "missing".to_owned();

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "workers.main.subscriptions.default.broker");
    }

    #[test]
    fn rejects_no_ack_without_early_ack() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].no_ack = true;

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "workers.main.subscriptions.default.no_ack");
        assert!(
            error.to_string().contains("no_ack requires early_ack"),
            "error must explain the required combination, got: {error}"
        );
    }

    #[test]
    fn accepts_no_ack_with_early_ack() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions[0].early_ack = true;
        candidate.workers[0].subscriptions[0].no_ack = true;

        candidate
            .validate()
            .expect("no_ack with early_ack is the documented opt-in combination");
    }

    #[test]
    fn rejects_worker_without_subscriptions() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.workers[0].subscriptions.clear();

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "workers.main.subscriptions");
    }

    #[test]
    fn publisher_section_defaults_to_safe_values() {
        let validated = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();

        let publisher = validated.publisher();
        assert!(publisher.confirms);
        assert!(publisher.mandatory);
        assert_eq!(publisher.confirm_timeout, Duration::from_secs(30));
    }

    #[test]
    fn consumer_section_defaults_to_thirty_seconds() {
        let validated = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();

        assert_eq!(validated.consumer().wait_timeout, Duration::from_secs(30));
    }

    #[test]
    fn deserializes_consumer_wait_timeout_from_milliseconds() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair",
                    "max_in_flight": 64
                }
            }],
            "topology_mode": "external",
            "consumer": {
                "wait_timeout": 5000
            }
        }))
        .expect("consumer section deserializes");

        let validated = candidate.validate().expect("valid config");
        assert_eq!(validated.consumer().wait_timeout, Duration::from_secs(5));
    }

    #[test]
    fn rejects_consumer_wait_timeout_below_one_second() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.consumer.wait_timeout = Duration::from_millis(999);

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "consumer.wait_timeout");
    }

    #[test]
    fn rejects_consumer_wait_timeout_above_twenty_four_hours() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.consumer.wait_timeout = Duration::from_secs(24 * 60 * 60 + 1);

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "consumer.wait_timeout");
    }

    #[test]
    fn consumer_section_is_part_of_the_fingerprint() {
        let base = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();
        let mut changed = config(vec![Endpoint::new("rabbit.local", 5672)]);
        changed.consumer.wait_timeout = Duration::from_secs(31);
        let changed = changed.validate().unwrap();

        assert_ne!(base.fingerprint(), changed.fingerprint());
    }

    #[test]
    fn consumer_max_attempts_defaults_to_twenty() {
        let validated = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();

        assert_eq!(validated.consumer().max_attempts, Some(20));
    }

    #[test]
    fn deserializes_consumer_max_attempts_from_native_config() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair",
                    "max_in_flight": 64
                }
            }],
            "topology_mode": "external",
            "consumer": {
                "max_attempts": 30
            }
        }))
        .expect("consumer section deserializes");

        let validated = candidate.validate().expect("valid config");
        assert_eq!(validated.consumer().max_attempts, Some(30));
    }

    #[test]
    fn rejects_zero_consumer_max_attempts() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.consumer.max_attempts = Some(0);

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "consumer.max_attempts");
    }

    #[test]
    fn consumer_max_attempts_is_part_of_the_fingerprint() {
        let base = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();
        let mut changed = config(vec![Endpoint::new("rabbit.local", 5672)]);
        changed.consumer.max_attempts = Some(30);
        let changed = changed.validate().unwrap();

        assert_ne!(base.fingerprint(), changed.fingerprint());
    }

    #[test]
    fn rejects_route_broker_pointing_at_an_unknown_broker() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.routes = BTreeMap::from([(
            "default".to_owned(),
            RouteConfig {
                broker: "ghost".to_owned(),
                exchange: "app.jobs".to_owned(),
                routing_key: "{queue}".to_owned(),
            },
        )]);

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "routes.default.broker");
    }

    #[test]
    fn routes_split_the_fingerprint() {
        let base = config(vec![Endpoint::new("rabbit.local", 5672)]);
        let mut changed = config(vec![Endpoint::new("rabbit.local", 5672)]);
        changed.routes = BTreeMap::from([(
            "default".to_owned(),
            RouteConfig {
                broker: "default".to_owned(),
                exchange: "app.jobs".to_owned(),
                routing_key: "{queue}".to_owned(),
            },
        )]);

        assert_ne!(
            ConfigFingerprint::calculate(&base),
            ConfigFingerprint::calculate(&changed),
            "a different declared route topology must not share a pool"
        );
    }

    #[test]
    fn route_routing_key_defaults_to_the_queue_template() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {"strategy": "weighted_fair"}
            }],
            "topology_mode": "external",
            "routes": {
                "default": {"broker": "default", "exchange": "app.jobs"}
            }
        }))
        .expect("route without routing_key deserializes");

        assert_eq!(
            candidate.routes["default"].routing_key, "{queue}",
            "the omitted routing key defaults to the per-queue template"
        );
    }

    #[test]
    fn rejects_deprecated_mandatory_false_with_safety_guidance() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.publisher.mandatory = false;

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "publisher.mandatory");
        assert!(
            error.to_string().contains("publisher.safety"),
            "error must point at the safety replacement, got: {error}"
        );
    }

    #[test]
    fn rejects_zero_confirm_timeout() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.publisher.confirm_timeout = Duration::ZERO;

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "publisher.confirm_timeout");
    }

    #[test]
    fn accepts_confirm_timeout_of_one_second() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.publisher.confirm_timeout = Duration::from_secs(1);

        candidate
            .validate()
            .expect("confirm_timeout at the 1s lower bound is valid");
    }

    #[test]
    fn rejects_zero_heartbeat_with_the_broker_path() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.brokers[0].heartbeat = Duration::ZERO;

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "brokers.default.heartbeat");
    }

    #[test]
    fn rejects_heartbeat_above_the_amqp_wire_limit() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.brokers[0].heartbeat = Duration::from_secs(u64::from(u16::MAX) + 1);

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "brokers.default.heartbeat");
    }

    #[test]
    fn accepts_heartbeat_at_the_amqp_wire_limit() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.brokers[0].heartbeat = Duration::from_secs(u64::from(u16::MAX));

        candidate
            .validate()
            .expect("65535s is the AMQP wire limit and must be accepted");
    }

    #[test]
    fn mandatory_no_longer_splits_the_fingerprint() {
        let base = config(vec![Endpoint::new("rabbit.local", 5672)]);
        let mut changed = config(vec![Endpoint::new("rabbit.local", 5672)]);
        changed.publisher.mandatory = false;

        assert_eq!(
            ConfigFingerprint::calculate(&base),
            ConfigFingerprint::calculate(&changed),
            "the deprecated mandatory flag must not influence the fingerprint"
        );
    }

    #[test]
    fn deserializes_publisher_section_from_milliseconds() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair",
                    "max_in_flight": 64
                }
            }],
            "topology_mode": "external",
            "publisher": {
                "confirms": false,
                "mandatory": true,
                "confirm_timeout": 5000
            }
        }))
        .expect("publisher section deserializes");

        let validated = candidate.validate().expect("valid config");
        let publisher = validated.publisher();
        assert!(!publisher.confirms);
        assert!(publisher.mandatory);
        assert_eq!(publisher.confirm_timeout, Duration::from_secs(5));
    }

    fn publisher_candidate(publisher: &serde_json::Value) -> Config {
        serde_json::from_value(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {"strategy": "weighted_fair"}
            }],
            "topology_mode": "external",
            "publisher": publisher
        }))
        .expect("config with publisher section parses")
    }

    #[test]
    fn flush_interval_defaults_to_the_timer_enforced_age_flush_behavior() {
        assert_eq!(
            PublisherConfigSection::default().flush_interval,
            Duration::from_millis(1),
            "the default age-flush interval must keep the pre-knob trigger latency"
        );
    }

    #[test]
    fn parses_flush_interval_from_milliseconds() {
        let candidate = publisher_candidate(&json!({"flush_interval": 250}));

        let validated = candidate.validate().expect("valid config");
        assert_eq!(
            validated.publisher().flush_interval,
            Duration::from_millis(250)
        );
    }

    #[test]
    fn rejects_flush_interval_above_one_hour() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.publisher.flush_interval = Duration::from_hours(1) + Duration::from_millis(1);

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "publisher.flush_interval");
    }

    #[test]
    fn flush_interval_does_not_split_the_fingerprint() {
        let base = config(vec![Endpoint::new("rabbit.local", 5672)]);
        let mut changed = config(vec![Endpoint::new("rabbit.local", 5672)]);
        changed.publisher.flush_interval = Duration::from_mins(1);

        assert_eq!(
            ConfigFingerprint::calculate(&base),
            ConfigFingerprint::calculate(&changed),
            "the publish-buffer age-flush interval must not influence the fingerprint: it \
             never affects a connection, so pools with different batching windows share one \
             connection"
        );
    }

    #[test]
    fn publisher_section_omitted_uses_defaults() {
        let candidate = serde_json::from_value::<Config>(json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair",
                    "max_in_flight": 64
                }
            }],
            "topology_mode": "external"
        }))
        .expect("config without publisher section");

        let validated = candidate.validate().expect("valid config");
        let publisher = validated.publisher();
        assert!(publisher.confirms);
        assert!(publisher.mandatory);
        assert_eq!(publisher.confirm_timeout, Duration::from_secs(30));
    }

    #[test]
    fn publisher_section_is_part_of_the_fingerprint() {
        let base = config(vec![Endpoint::new("rabbit.local", 5672)])
            .validate()
            .unwrap();
        let mut changed = config(vec![Endpoint::new("rabbit.local", 5672)]);
        changed.publisher.confirms = false;
        let changed = changed.validate().unwrap();

        assert_ne!(base.fingerprint(), changed.fingerprint());
    }

    fn broker_with_tls(tls: TlsConfig) -> BrokerConfig {
        BrokerConfig {
            name: "primary".to_owned(),
            hosts: vec![Endpoint::new("rabbit.example.com", 5671)],
            vhost: "/".to_owned(),
            credentials: Credentials::new("guest", "guest"),
            tls,
            heartbeat: Duration::from_secs(30),
        }
    }

    fn config_with_broker_tls(tls: TlsConfig) -> Config {
        Config {
            brokers: vec![broker_with_tls(tls)],
            workers: vec![WorkerProfile {
                name: "main".to_owned(),
                subscriptions: vec![SubscriptionConfig {
                    name: "jobs".to_owned(),
                    broker: "primary".to_owned(),
                    ..subscription(8)
                }],
                scheduler: SchedulerConfig::weighted_fair(),
            }],
            topology_mode: TopologyMode::Declare,
            routes: BTreeMap::new(),
            delay: DelayConfig::default(),
            dead_letter: None,
            delivery_limit: None,
            publisher: PublisherConfigSection::default(),
            consumer: ConsumerConfigSection::default(),
            queue_type: QueueKind::Quorum,
            queue_durable: true,
        }
    }

    #[test]
    fn tls_enabled_uses_amqps_scheme() {
        let enabled: TlsConfig =
            serde_json::from_value(serde_json::json!({"enabled": true})).expect("valid TLS config");
        let broker = broker_with_tls(enabled);
        let uri = connection_uri(&broker, &broker.hosts()[0]).expect("valid URI");
        assert_eq!(uri.scheme(), "amqps");
    }

    #[test]
    fn tls_disabled_uses_amqp_scheme() {
        let broker = broker_with_tls(TlsConfig::disabled());
        let uri = connection_uri(&broker, &broker.hosts()[0]).expect("valid URI");
        assert_eq!(uri.scheme(), "amqp");
    }

    #[test]
    fn tls_config_deserializes_ca_and_client_certs() {
        let tls: TlsConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "ca_cert": "/etc/ssl/certs/ca.pem",
            "client_cert": "/etc/ssl/client/cert.pem",
            "client_key": "/etc/ssl/client/key.pem"
        }))
        .expect("valid TLS config");

        assert!(tls.is_enabled());
        assert_eq!(tls.ca_cert(), Some(&PathBuf::from("/etc/ssl/certs/ca.pem")));
        assert_eq!(
            tls.client_cert(),
            Some(&PathBuf::from("/etc/ssl/client/cert.pem"))
        );
        assert_eq!(
            tls.client_key(),
            Some(&PathBuf::from("/etc/ssl/client/key.pem"))
        );
    }

    #[test]
    fn tls_config_without_certs_defaults_to_none() {
        let tls: TlsConfig = serde_json::from_value(serde_json::json!({
            "enabled": true
        }))
        .expect("valid TLS config");

        assert!(tls.ca_cert().is_none());
        assert!(tls.client_cert().is_none());
        assert!(tls.client_key().is_none());
    }

    #[test]
    fn tls_changes_affect_config_fingerprint() {
        let validated_with = serde_json::from_value::<Config>(serde_json::json!({
            "brokers": [{
                "name": "primary",
                "hosts": [{"host": "rabbit.example.com", "port": 5671}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {
                    "enabled": true,
                    "ca_cert": "/etc/ssl/certs/ca.pem"
                },
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "jobs",
                    "broker": "primary",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 8,
                }],
                "scheduler": {"strategy": "weighted_fair", "max_in_flight": 16}
            }],
            "topology_mode": "declare"
        }))
        .expect("valid config with CA")
        .validate()
        .expect("valid");

        let validated_without = serde_json::from_value::<Config>(serde_json::json!({
            "brokers": [{
                "name": "primary",
                "hosts": [{"host": "rabbit.example.com", "port": 5671}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {
                    "enabled": true
                },
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "jobs",
                    "broker": "primary",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 8,
                }],
                "scheduler": {"strategy": "weighted_fair", "max_in_flight": 16}
            }],
            "topology_mode": "declare"
        }))
        .expect("valid config without CA")
        .validate()
        .expect("valid");

        assert_ne!(
            validated_with.fingerprint(),
            validated_without.fingerprint(),
            "different TLS CA cert paths must produce different fingerprints"
        );
    }

    #[test]
    fn tls_verify_none_fails_deserialization() {
        let error = serde_json::from_value::<TlsConfig>(json!({
            "enabled": true,
            "verify": "none"
        }))
        .expect_err("verify none must be rejected at deserialization");

        assert!(
            error.to_string().contains("unknown variant"),
            "the removed variant must fail deserialization with a typed unknown-variant error: \
             {error}"
        );
    }

    #[test]
    fn tls_server_name_mismatch_is_rejected_at_validation() {
        let tls: TlsConfig = serde_json::from_value(json!({
            "enabled": true,
            "server_name": "other.example.com"
        }))
        .expect("valid TLS config");
        let config = config_with_broker_tls(tls);

        let error = config
            .validate()
            .expect_err("SNI mismatch must be rejected");

        assert_eq!(error.path(), "brokers.primary.tls.server_name");
        assert!(
            error.to_string().contains("rabbit.example.com"),
            "error must name the supported server name: {error}"
        );
    }

    #[test]
    fn tls_server_name_matching_first_host_is_accepted() {
        let tls: TlsConfig = serde_json::from_value(json!({
            "enabled": true,
            "server_name": "rabbit.example.com"
        }))
        .expect("valid TLS config");
        let config = config_with_broker_tls(tls);

        config.validate().expect("matching server name is valid");
    }

    #[test]
    fn tls_verify_defaults_to_peer() {
        let tls: TlsConfig =
            serde_json::from_value(json!({"enabled": true})).expect("valid TLS config");

        assert_eq!(tls.verify(), TlsVerify::Peer);
        assert_eq!(tls.server_name(), None);
    }

    #[test]
    fn tls_verify_and_server_name_changes_affect_fingerprint() {
        let base: TlsConfig =
            serde_json::from_value(json!({"enabled": true})).expect("valid TLS config");
        let renamed: TlsConfig = serde_json::from_value(json!({
            "enabled": true,
            "server_name": "rabbit.example.com"
        }))
        .expect("valid TLS config");

        let base = config_with_broker_tls(base).validate().expect("valid");
        let renamed = config_with_broker_tls(renamed).validate().expect("valid");

        assert_ne!(base.fingerprint(), renamed.fingerprint());
    }

    #[test]
    fn safety_mode_defaults_to_safe() {
        assert_eq!(SafetyMode::default(), SafetyMode::Safe);
    }

    #[test]
    fn publisher_section_defaults_safety_to_safe() {
        let publisher = PublisherConfigSection::default();
        assert_eq!(publisher.safety, SafetyMode::Safe);
    }

    #[test]
    fn effective_safety_returns_explicit_non_safe_mode() {
        let publisher = PublisherConfigSection {
            safety: SafetyMode::Blind,
            ..PublisherConfigSection::default()
        };
        assert_eq!(publisher.effective_safety(), SafetyMode::Blind);

        let publisher = PublisherConfigSection {
            safety: SafetyMode::Unsafe,
            ..PublisherConfigSection::default()
        };
        assert_eq!(publisher.effective_safety(), SafetyMode::Unsafe);
    }

    #[test]
    fn effective_safety_derives_from_legacy_confirms_when_safe() {
        let publisher = PublisherConfigSection {
            confirms: false,
            ..PublisherConfigSection::default()
        };
        assert_eq!(publisher.effective_safety(), SafetyMode::Unsafe);

        let publisher = PublisherConfigSection {
            confirms: true,
            ..PublisherConfigSection::default()
        };
        assert_eq!(publisher.effective_safety(), SafetyMode::Safe);
    }

    #[test]
    fn deserializes_safety_blind() {
        let candidate = serde_json::from_value::<Config>(serde_json::json!({
            "brokers": [{
                "name": "default",
                "hosts": [{"host": "rabbit.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "secret"},
                "tls": {"enabled": false},
                "heartbeat": 30
            }],
            "workers": [{
                "name": "main",
                "subscriptions": [{
                    "name": "default",
                    "broker": "default",
                    "queue": "jobs",
                    "weight": 1,
                    "prefetch": 16
                }],
                "scheduler": {
                    "strategy": "weighted_fair",
                    "max_in_flight": 64
                }
            }],
            "topology_mode": "external",
            "publisher": {
                "safety": "blind",
                "confirm_timeout": 5000
            }
        }))
        .expect("publisher section with safety=blind deserializes");

        let validated = candidate.validate().expect("valid config");
        let publisher = validated.publisher();
        assert_eq!(publisher.safety, SafetyMode::Blind);
        assert_eq!(publisher.effective_safety(), SafetyMode::Blind);
    }

    fn broker_config(name: &str) -> BrokerConfig {
        BrokerConfig {
            name: name.to_owned(),
            hosts: vec![Endpoint::new("rabbit.local", 5672)],
            vhost: "/".to_owned(),
            credentials: Credentials::new("guest", "super-secret"),
            tls: TlsConfig::disabled(),
            heartbeat: Duration::from_secs(30),
        }
    }

    fn single_broker_config() -> ValidatedConfig {
        Config {
            brokers: vec![broker_config("main")],
            workers: vec![],
            topology_mode: TopologyMode::Declare,
            routes: BTreeMap::new(),
            delay: DelayConfig::default(),
            dead_letter: None,
            delivery_limit: None,
            publisher: PublisherConfigSection::default(),
            consumer: ConsumerConfigSection::default(),
            queue_type: QueueKind::Quorum,
            queue_durable: true,
        }
        .validate()
        .expect("valid config")
    }

    #[test]
    fn synthesizes_default_profile_for_auto_name() {
        let config = single_broker_config();

        let worker = config
            .synthesize_auto_profile("__auto__.emails")
            .expect("synthesis succeeds");

        assert_eq!(worker.name, "__auto__.emails");
        assert_eq!(worker.scheduler, SchedulerConfig::weighted_fair());
        let [subscription] = worker.subscriptions.as_slice() else {
            panic!("expected exactly one subscription");
        };
        assert_eq!(subscription.name, "auto");
        assert_eq!(subscription.queue, "emails");
        assert_eq!(subscription.broker, "main");
        assert_eq!(subscription.weight, 1);
        assert_eq!(subscription.prefetch, PrefetchConfig::Fixed(64));
        assert!(!subscription.early_ack);
        assert!(!subscription.no_ack);
    }

    #[test]
    fn synthesizes_only_for_auto_prefix() {
        let config = single_broker_config();

        let error = config
            .synthesize_auto_profile("orders")
            .expect_err("plain names are not synthesizable");

        assert_eq!(error.to_string(), "workers.orders: unknown worker profile");
    }

    #[test]
    fn synthesizes_rejects_empty_queue_part() {
        let config = single_broker_config();

        let error = config
            .synthesize_auto_profile("__auto__.")
            .expect_err("empty queue part must be rejected");

        assert!(error.to_string().contains("must carry a queue"));
    }

    #[test]
    fn synthesizes_rejects_multi_broker() {
        let config = Config {
            brokers: vec![broker_config("one"), broker_config("two")],
            workers: vec![],
            topology_mode: TopologyMode::Declare,
            routes: BTreeMap::new(),
            delay: DelayConfig::default(),
            dead_letter: None,
            delivery_limit: None,
            publisher: PublisherConfigSection::default(),
            consumer: ConsumerConfigSection::default(),
            queue_type: QueueKind::Quorum,
            queue_durable: true,
        }
        .validate()
        .expect("valid config");

        let error = config
            .synthesize_auto_profile("__auto__.emails")
            .expect_err("multi-broker synthesis must fail");

        assert!(error.to_string().contains("single configured broker"));
    }

    #[test]
    fn rejects_delivery_limit_on_classic_queues() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.queue_type = QueueKind::Classic;
        candidate.delivery_limit = Some(20);

        let error = candidate.validate().unwrap_err();

        assert_eq!(error.path(), "delivery_limit");
        assert!(
            error.to_string().contains("quorum queues"),
            "error must name the supported queue type, got: {error}"
        );
    }

    #[test]
    fn accepts_classic_queues_without_delivery_limit() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.queue_type = QueueKind::Classic;

        candidate
            .validate()
            .expect("classic queue without delivery_limit is valid");
    }

    #[test]
    fn accepts_durable_quorum_queue_with_delivery_limit() {
        let mut candidate = config(vec![Endpoint::new("rabbit.local", 5672)]);
        candidate.delivery_limit = Some(20);

        candidate
            .validate()
            .expect("durable quorum queue with delivery_limit is valid");
    }
}
