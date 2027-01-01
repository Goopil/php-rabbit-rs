//! The framework `Driver` bridged onto a core [`ClientPool`].

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rabbit_rs_core::client::ClientPool;
use rabbit_rs_core::config::{SafetyMode, TopologyMode, ValidatedConfig};
use rabbit_rs_core::consumer::APPLICATION_ATTEMPTS_HEADER;
#[cfg(feature = "test-support")]
use rabbit_rs_core::publisher::PublisherConfig;
use rabbit_rs_core::publisher::{Destination, MessageProperties, PublishOutcome, PublishRequest};
use rabbit_rs_core::topology::delay::DelayStrategy;
use rabbit_rs_core::transport::HeaderValue;
#[cfg(feature = "test-support")]
use rabbit_rs_core::transport::mock::MockTransport;
use tokio::time::Instant;
use uuid::Uuid;

use crate::error::DriverError;
use crate::reserve::ReserveState;

impl From<rabbit_rs_core::consumer::ConsumerError> for DriverError {
    fn from(error: rabbit_rs_core::consumer::ConsumerError) -> Self {
        Self::broker(error.to_string())
    }
}

/// The `RabbitMQ` queue driver for Laravel Rust.
pub struct RabbitRsDriver {
    pool: ClientPool,
    config: Arc<ValidatedConfig>,
    reserve: ReserveState,
    /// Largest release delay the compiled delay plan can honor; `None` when
    /// the compiled delay plan has no bounded TTL buckets.
    max_release_delay: Option<Duration>,
    /// Delays require core-managed topology declarations and a TTL plan.
    delayed_operations_supported: bool,
    /// Attempt cap from the validated config; normally `None` because the
    /// public constructor requires Laravel to own the retry limit.
    max_attempts: Option<u32>,
}

/// Largest delay a delayed release may carry under the compiled plan: a
/// release beyond it makes core ack-and-drop the delivery (poison
/// settlement), so the driver refuses it up front instead.
fn max_release_delay(config: &ValidatedConfig) -> Option<Duration> {
    match DelayStrategy::compile(config) {
        DelayStrategy::Plugin => None,
        DelayStrategy::TtlBuckets(plan) => plan.buckets().iter().max().copied(),
    }
}

fn delay_millis_ceil(delay: Duration) -> Result<u64, DriverError> {
    let millis = delay.as_nanos().div_ceil(1_000_000);
    u64::try_from(millis)
        .map_err(|_| DriverError::new("delay", "delay is too large to represent in milliseconds"))
}

impl RabbitRsDriver {
    /// Connects the driver to the brokers named by the compiled configuration.
    ///
    /// Connections are lazy and process-local (core registry semantics); no
    /// broker traffic happens until the first push or reserve.
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration does not use confirmed,
    /// mandatory publication or leaves the core delivery-attempt cap enabled.
    pub fn connect(config: Arc<ValidatedConfig>) -> Result<Self, DriverError> {
        validate_driver_config(&config)?;
        let max_release_delay = max_release_delay(&config);
        let delayed_operations_supported = delayed_operations_supported(&config);
        Ok(Self {
            pool: ClientPool::production(Arc::clone(&config)),
            max_attempts: config.consumer().max_attempts,
            config,
            max_release_delay,
            delayed_operations_supported,
            reserve: ReserveState::default(),
        })
    }

    /// Test constructor: same wiring over a mock transport.
    ///
    /// # Errors
    ///
    /// Returns an error when the supplied config does not use effective Safe
    /// publication or retains the core attempt cap.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn connect_with_transport(
        config: Arc<ValidatedConfig>,
        transport: Arc<MockTransport>,
    ) -> Result<Self, DriverError> {
        validate_driver_config(&config)?;
        let publisher = PublisherConfig::with_safety(
            1024,
            config.publisher().confirm_timeout,
            rabbit_rs_core::config::SafetyMode::Safe,
        );
        let max_release_delay = max_release_delay(&config);
        let delayed_operations_supported = delayed_operations_supported(&config);
        Ok(Self {
            pool: ClientPool::new_for_tests(Arc::clone(&config), transport, publisher),
            max_attempts: config.consumer().max_attempts,
            config,
            max_release_delay,
            delayed_operations_supported,
            reserve: ReserveState::default(),
        })
    }

    /// Closes the pool: publishers stop accepting, consumers shut down.
    pub async fn close(&self) {
        let _ = self.pool.close().await;
    }

    /// Test constructor: injects a broker connection loss into the pool.
    ///
    /// # Errors
    ///
    /// Fails when the broker is unknown to the pool.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn simulate_connection_loss(
        &self,
        error: rabbit_rs_core::transport::TransportError,
    ) -> Result<(), rabbit_rs_core::client::ClientError> {
        let broker = &self.config.worker_profiles()[0].subscriptions[0].broker;
        self.simulate_connection_loss_for_broker(broker, error)
            .await
    }

    /// Test constructor: injects a broker loss into the named pool source.
    ///
    /// # Errors
    ///
    /// Fails when the broker is unknown to the pool.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn simulate_connection_loss_for_broker(
        &self,
        broker: &str,
        error: rabbit_rs_core::transport::TransportError,
    ) -> Result<(), rabbit_rs_core::client::ClientError> {
        self.pool
            .simulate_connection_loss_for_tests(broker, error)
            .await
    }

    /// Resolves the queue a delivery came from: `Delivery.subscription`
    /// carries the subscription's config name, which the settings path equals
    /// to the queue but a direct `ValidatedConfig` may name differently. An
    /// unknown name falls back to the id itself.
    fn queue_of(&self, subscription_id: &str) -> String {
        self.config
            .worker_profiles()
            .iter()
            .flat_map(|worker| worker.subscriptions.iter())
            .find(|subscription| subscription.name == subscription_id)
            .map_or_else(
                || subscription_id.to_owned(),
                |subscription| subscription.queue.clone(),
            )
    }

    /// Resolves the publish destination and broker for a queue.
    ///
    /// Queues beyond the configured default publish through the AMQP default
    /// exchange keyed by queue name — core's own empty-routes rule — so jobs
    /// dispatched to secondary queues of the same connection still land.
    fn route(&self, queue: &str) -> Result<(Arc<str>, Destination), DriverError> {
        if let Some(route) = self.config.routes().get(queue) {
            return Ok((
                Arc::from(route.broker.as_str()),
                Destination::new(
                    route.exchange.clone(),
                    route.routing_key.replace("{queue}", queue),
                ),
            ));
        }
        // Settings always name the single broker; derive the fallback from
        // the config instead of assuming the name. A publisher-only
        // configuration has no consumer profile to derive the broker from:
        // fail with a settings error instead of panicking on the missing
        // first profile.
        let broker = self
            .config
            .worker_profiles()
            .iter()
            .flat_map(|worker| worker.subscriptions.iter())
            .map(|subscription| Arc::from(subscription.broker.as_str()))
            .next()
            .ok_or_else(|| {
                DriverError::settings(
                    "queue",
                    format!(
                        "queue {queue:?} has no configured route and no consumer profile \
                         names a broker to publish through; route the queue in the \
                         connection topology"
                    ),
                )
            })?;
        Ok((broker, Destination::new(String::new(), queue.to_owned())))
    }
    /// Resolves the broker and queue for admin operations (`clear`, `sizes`).
    ///
    /// Admin paths require a configured subscription or route. When a queue
    /// is consumed, its source broker takes precedence over a homonymous
    /// route; multiple source brokers make the operation ambiguous.
    fn admin_target(&self, queue: &str) -> Result<(String, String), DriverError> {
        let mut brokers = Vec::new();
        for subscription in self
            .config
            .worker_profiles()
            .iter()
            .flat_map(|worker| worker.subscriptions.iter())
            .filter(|subscription| subscription.queue == queue)
        {
            if !brokers.contains(&subscription.broker.as_str()) {
                brokers.push(subscription.broker.as_str());
            }
        }
        match brokers.as_slice() {
            [broker] => Ok(((*broker).to_owned(), queue.to_owned())),
            [] => self
                .config
                .routes()
                .get(queue)
                .map(|route| (route.broker.clone(), queue.to_owned()))
                .ok_or_else(|| {
                    DriverError::settings(
                        "queue",
                        format!("queue {queue:?} is not configured on this connection"),
                    )
                }),
            _ => Err(DriverError::settings(
                "queue",
                format!(
                    "queue {queue:?} is configured on multiple brokers and cannot be cleared unambiguously"
                ),
            )),
        }
    }
}

fn validate_driver_config(config: &ValidatedConfig) -> Result<(), DriverError> {
    if config.publisher().effective_safety() != SafetyMode::Safe {
        return Err(DriverError::settings(
            "publisher.safety",
            "the Laravel Rust driver requires effective Safe mode (confirms and mandatory routing)",
        ));
    }
    if config.consumer().max_attempts.is_some() {
        return Err(DriverError::settings(
            "consumer.max_attempts",
            "must be null for the Laravel Rust driver so Laravel owns the retry limit",
        ));
    }
    if matches!(DelayStrategy::compile(config), DelayStrategy::Plugin) {
        return Err(DriverError::settings(
            "delay.mode",
            "the Laravel Rust driver requires TTL delays; plugin routing and purge cannot be guaranteed",
        ));
    }
    Ok(())
}

fn delayed_operations_supported(config: &ValidatedConfig) -> bool {
    config.topology_mode() == TopologyMode::Declare
        && matches!(DelayStrategy::compile(config), DelayStrategy::TtlBuckets(_))
}

impl laravel::queue::Driver for RabbitRsDriver {
    type Job = crate::job::RabbitRsJob;

    async fn push(&self, queue: &str, payload: String, delay: Duration) -> laravel::Result<()> {
        if delay > Duration::ZERO && !self.delayed_operations_supported {
            return Err(DriverError::settings(
                "delay.mode",
                "positive delays require Declare topology mode and the TTL delay strategy",
            )
            .into());
        }
        // A delayed push is confirmed into a TTL delay bucket before it
        // reaches its destination, so nothing checks it on the wire and an
        // unreachable destination drops the job at expiry. Immediate pushes
        // stay permissive — core's mandatory returns make them fail loudly.
        if delay > Duration::ZERO {
            let route = self.config.routes().get(queue);
            // A route on the default exchange is only reachable when the
            // effective routing key is the queue's own name (a queue is only
            // implicitly bound to the default exchange under its name).
            let unroutable = route.is_none_or(|route| {
                route.exchange.is_empty() && route.routing_key.replace("{queue}", queue) != queue
            });
            // In declare mode core builds queue declarations exclusively
            // from subscriptions, so a route without a matching subscription
            // on the route's broker has no destination queue to dead-letter
            // into at expiry. Observe mode leaves the topology to the
            // operator.
            let undeclared = route.is_some_and(|route| {
                self.config.topology_mode() == TopologyMode::Declare
                    && !self.config.worker_profiles().iter().any(|worker| {
                        worker.subscriptions.iter().any(|subscription| {
                            subscription.queue == queue && subscription.broker == route.broker
                        })
                    })
            });
            if unroutable || undeclared {
                return Err(DriverError::settings(
                    "queue",
                    format!(
                        "delayed push to queue {queue:?} has no reachable destination: declare \
                         the queue on a named exchange with a binding, use the queue's own \
                         name as the default-exchange routing key, or push without a delay"
                    ),
                )
                .into());
            }
        }
        let (broker, destination) = self.route(queue)?;
        let mut properties = MessageProperties::new(Uuid::new_v4().to_string());
        properties.content_type = Some(Arc::from("application/json"));
        properties.headers.insert(
            APPLICATION_ATTEMPTS_HEADER.to_owned(),
            HeaderValue::Integer(1),
        );
        if delay > Duration::ZERO {
            properties.delay_ms = Some(delay_millis_ceil(delay)?);
        }
        let deadline = Instant::now() + self.config.publisher().confirm_timeout;
        let request = PublishRequest::new(destination, Bytes::from(payload), properties, deadline);

        let outcomes = self.pool.publish_batch(vec![(broker, request)]).await?;
        for outcome in outcomes {
            if let PublishOutcome::Returned { reply, .. } = outcome {
                return Err(DriverError::publisher_returned(reply.code, &reply.text).into());
            }
        }
        Ok(())
    }

    // Stubs until the reserve/clear tasks; async stays per the trait contract.
    async fn reserve(&self, queues: &[String]) -> laravel::Result<Option<Self::Job>> {
        let profile = self
            .config
            .worker_profiles()
            .first()
            .ok_or_else(|| DriverError::settings("queue", "no consumer profile configured"))?;
        // The framework's queue list is the worker's request, not advisory:
        // silently serving another queue's jobs would process the wrong work.
        // v0 opens the single configured profile and core composes the whole
        // profile into the consumer handle, so the requested set must equal
        // the profile's subscription set — a subset would still receive the
        // unrequested deliveries. An empty list means "whatever this
        // connection consumes".
        if !queues.is_empty() {
            let served: std::collections::HashSet<&str> = profile
                .subscriptions
                .iter()
                .map(|subscription| subscription.queue.as_str())
                .collect();
            let requested: std::collections::HashSet<&str> =
                queues.iter().map(String::as_str).collect();
            if served != requested {
                return Err(DriverError::settings(
                    "queue",
                    format!(
                        "worker requested queues {requested:?} but this connection's consumer \
                         profile serves {served:?}; point the worker at exactly the queues the \
                         connection consumes or configure a dedicated profile"
                    ),
                )
                .into());
            }
        }
        let (delivery, handle) = self
            .reserve
            .next_delivery(&self.pool, &profile.name)
            .await?;
        if std::str::from_utf8(&delivery.payload).is_err() {
            return Err(self.reserve.suspend_invalid_payload(&handle).await.into());
        }
        let queue = self.queue_of(delivery.subscription.as_str());
        Ok(Some(crate::job::RabbitRsJob::new(
            delivery,
            handle,
            self.max_release_delay,
            self.max_attempts,
            self.delayed_operations_supported,
            queue,
        )))
    }

    async fn clear(&self, queue: &str) -> laravel::Result<u64> {
        let (broker, name) = self.admin_target(queue)?;
        // Documented approximation: the count is read just before the purge,
        // so jobs published between the two calls are purged without being
        // counted — the returned count undercounts (AMQP has no atomic
        // purge-and-count).
        let count = u64::from(self.pool.queue_size(&broker, &name).await?);
        self.pool.clear_route(&broker, &name).await?;
        Ok(count)
    }

    async fn sizes(&self, queue: &str) -> laravel::Result<Option<laravel::queue::QueueSizes>> {
        let (broker, name) = self.admin_target(queue)?;
        let depth = u64::from(self.pool.queue_size(&broker, &name).await?);
        // RabbitMQ reports one depth per queue; delayed jobs sit in delay
        // buckets (separate queues) and reserved jobs are unacked deliveries,
        // neither of which v0 attributes back to the logical queue.
        Ok(Some(laravel::queue::QueueSizes {
            pending: depth,
            approximate: true,
            ..laravel::queue::QueueSizes::default()
        }))
    }
}
