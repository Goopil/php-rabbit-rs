//! The framework `Driver` bridged onto a core [`ClientPool`].

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rabbit_rs_core::client::ClientPool;
use rabbit_rs_core::config::ValidatedConfig;
use rabbit_rs_core::consumer::APPLICATION_ATTEMPTS_HEADER;
use rabbit_rs_core::publisher::{
    Destination, MessageProperties, PublishOutcome, PublishRequest, PublisherConfig,
};
use rabbit_rs_core::topology::delay::DelayStrategy;
use rabbit_rs_core::transport::HeaderValue;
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
    /// delay routing is plugin-based and therefore unbounded.
    max_release_delay: Option<Duration>,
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

impl RabbitRsDriver {
    /// Connects the driver to the brokers named by the compiled configuration.
    ///
    /// Connections are lazy and process-local (core registry semantics); no
    /// broker traffic happens until the first push or reserve.
    #[must_use]
    pub fn connect(config: Arc<ValidatedConfig>) -> Self {
        let max_release_delay = max_release_delay(&config);
        Self {
            pool: ClientPool::production(Arc::clone(&config)),
            config,
            max_release_delay,
            reserve: ReserveState::default(),
        }
    }

    /// Test constructor: same wiring over a mock transport.
    #[must_use]
    pub fn connect_with_transport(
        config: Arc<ValidatedConfig>,
        transport: Arc<MockTransport>,
    ) -> Self {
        let publisher = PublisherConfig::with_safety(
            1024,
            config.publisher().confirm_timeout,
            rabbit_rs_core::config::SafetyMode::Safe,
        );
        let max_release_delay = max_release_delay(&config);
        Self {
            pool: ClientPool::new_for_tests(Arc::clone(&config), transport, publisher),
            config,
            max_release_delay,
            reserve: ReserveState::default(),
        }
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
        self.pool
            .simulate_connection_loss_for_tests(broker, error)
            .await
    }

    /// Resolves the publish destination and broker for a queue.
    ///
    /// Queues beyond the configured default publish through the AMQP default
    /// exchange keyed by queue name — core's own empty-routes rule — so jobs
    /// dispatched to secondary queues of the same connection still land.
    fn route(&self, queue: &str) -> (Arc<str>, Destination) {
        match self.config.routes().get(queue) {
            Some(route) => (
                Arc::from(route.broker.as_str()),
                Destination::new(
                    route.exchange.clone(),
                    route.routing_key.replace("{queue}", queue),
                ),
            ),
            None => (
                // Settings always name the single broker; derive the
                // fallback from the config instead of assuming the name.
                Arc::from(
                    self.config.worker_profiles()[0].subscriptions[0]
                        .broker
                        .as_str(),
                ),
                Destination::new(String::new(), queue.to_owned()),
            ),
        }
    }
    /// Resolves the broker and queue for admin operations (`clear`, `sizes`).
    ///
    /// Admin paths are strict: the queue must be a configured route, because
    /// an unconfigured queue has no declared broker to ask.
    fn admin_target(&self, queue: &str) -> Result<(String, String), DriverError> {
        match self.config.routes().get(queue) {
            Some(route) => Ok((route.broker.clone(), queue.to_owned())),
            None => Err(DriverError::settings(
                "queue",
                format!("queue {queue:?} is not configured on this connection"),
            )),
        }
    }
}

impl laravel::queue::Driver for RabbitRsDriver {
    type Job = crate::job::RabbitRsJob;

    async fn push(&self, queue: &str, payload: String, delay: Duration) -> laravel::Result<()> {
        let (broker, destination) = self.route(queue);
        let mut properties = MessageProperties::new(Uuid::new_v4().to_string());
        properties.content_type = Some(Arc::from("application/json"));
        properties.headers.insert(
            APPLICATION_ATTEMPTS_HEADER.to_owned(),
            HeaderValue::Integer(1),
        );
        if delay > Duration::ZERO {
            properties.delay_ms = Some(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX));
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
    async fn reserve(&self, _queues: &[String]) -> laravel::Result<Option<Self::Job>> {
        // v0 consumes the single configured profile; the framework's queue
        // list is advisory (the connection's own settings define the queues).
        let profile = self
            .config
            .worker_profiles()
            .first()
            .map(|worker| worker.name.clone())
            .ok_or_else(|| DriverError::settings("queue", "no consumer profile configured"))?;
        let (delivery, handle) = self.reserve.next_delivery(&self.pool, &profile).await?;
        if std::str::from_utf8(&delivery.payload).is_err() {
            return Err(crate::reserve::poison_payload(&delivery).into());
        }
        Ok(Some(crate::job::RabbitRsJob::new(
            delivery,
            handle,
            self.max_release_delay,
        )))
    }

    async fn clear(&self, queue: &str) -> laravel::Result<u64> {
        let (broker, name) = self.admin_target(queue)?;
        // Documented approximation: the count is read just before the purge,
        // so concurrent publishers between the two calls are counted but not
        // purged (AMQP has no atomic purge-and-count).
        let count = u64::from(self.pool.queue_size(&broker, &name).await?);
        self.pool.purge_queue(&broker, &name).await?;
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
