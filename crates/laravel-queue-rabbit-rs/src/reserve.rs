//! The driver's consume side: one long-polling consumer over the configured
//! profile, lazily opened on the first reserve and re-opened when a recovery
//! generation replaces its set.

use std::time::Duration;

use rabbit_rs_core::client::ClientPool;
use rabbit_rs_core::consumer::{ConsumerErrorKind, ConsumerHandle, Delivery};

use crate::error::DriverError;

/// Lazily-opened consumer state shared by the driver's reserves.
pub(crate) struct ReserveState {
    consumer: tokio::sync::Mutex<Option<ConsumerHandle>>,
    suspended: tokio::sync::Mutex<Option<String>>,
}

impl Default for ReserveState {
    fn default() -> Self {
        Self {
            consumer: tokio::sync::Mutex::new(None),
            suspended: tokio::sync::Mutex::new(None),
        }
    }
}

impl std::fmt::Debug for ReserveState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReserveState")
            .field(
                "opened",
                &self.consumer.try_lock().map(|state| state.is_some()),
            )
            .field(
                "suspended",
                &self.suspended.try_lock().map(|state| state.is_some()),
            )
            .finish()
    }
}

impl ReserveState {
    /// Reserves the next delivery, long-polling until one arrives.
    ///
    /// A `Closed` consumer means a recovery generation replaced its set: the
    /// cache is invalidated and the pool re-fetched, so the reserve survives
    /// broker reconnects. Bounded so a terminally closed pool fails instead
    /// of spinning.
    ///
    /// # Errors
    ///
    /// Fails when the pool cannot open a consumer or the consumer surfaces a
    /// non-recoverable error.
    pub(crate) async fn next_delivery(
        &self,
        pool: &ClientPool,
        profile: &str,
    ) -> Result<(Delivery, ConsumerHandle), DriverError> {
        for _ in 0..5 {
            if let Some(reason) = self.suspended.lock().await.clone() {
                return Err(DriverError::new("payload", reason));
            }
            let handle = self.handle(pool, profile).await?;
            match handle.next().await {
                Ok(delivery) => return Ok((delivery, handle)),
                Err(error)
                    if matches!(
                        error.kind(),
                        ConsumerErrorKind::Closed | ConsumerErrorKind::SourceReplaced
                    ) =>
                {
                    self.invalidate_if_current(&handle).await;
                }
                Err(error) => return Err(DriverError::from(error)),
            }
        }
        Err(DriverError::broker(
            "consumer kept closing across recovery attempts",
        ))
    }

    async fn invalidate_if_current(&self, handle: &ConsumerHandle) {
        let mut cached = self.consumer.lock().await;
        if cached
            .as_ref()
            .is_some_and(|current| current.same_handle(handle))
        {
            *cached = None;
        }
    }

    pub(crate) async fn suspend_invalid_payload(&self, handle: &ConsumerHandle) -> DriverError {
        let initial_reason =
            "delivery payload is not valid UTF-8; source suspended for broker redelivery";
        *self.suspended.lock().await = Some(initial_reason.to_owned());
        self.invalidate_if_current(handle).await;

        let reason = match tokio::time::timeout(Duration::from_secs(3), handle.close()).await {
            Ok(Ok(())) => initial_reason.to_owned(),
            Ok(Err(error)) => format!(
                "{initial_reason}; closing the source failed and must be investigated: {error}"
            ),
            Err(_) => format!(
                "{initial_reason}; closing the source exceeded the bounded shutdown deadline"
            ),
        };
        *self.suspended.lock().await = Some(reason.clone());
        DriverError::new("payload", reason)
    }

    /// Returns the profile's consumer handle, opening it on first use.
    async fn handle(
        &self,
        pool: &ClientPool,
        profile: &str,
    ) -> Result<ConsumerHandle, DriverError> {
        let mut cached = self.consumer.lock().await;
        if let Some(handle) = cached.as_ref() {
            return Ok(handle.clone());
        }
        let handle = pool.consumer(profile).await.map_err(DriverError::from)?;
        *cached = Some(handle.clone());
        Ok(handle)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    use rabbit_rs_core::{
        client::ClientPool,
        config::{
            BrokerConfig, Config, ConsumerConfigSection, Credentials, DelayConfig, Endpoint,
            PrefetchConfig, PublisherConfigSection, SchedulerConfig, SubscriptionConfig, TlsConfig,
            TopologyMode, WorkerProfile,
        },
        transport::{QueueKind, Transport, mock::MockTransport},
    };

    use super::ReserveState;

    fn config() -> Arc<rabbit_rs_core::config::ValidatedConfig> {
        Arc::new(
            Config {
                brokers: vec![BrokerConfig {
                    name: "default".to_owned(),
                    hosts: vec![Endpoint::new("rabbit.local", 5672)],
                    vhost: "/".to_owned(),
                    credentials: Credentials::new("guest", "secret"),
                    tls: TlsConfig::disabled(),
                    heartbeat: Duration::from_secs(30),
                }],
                workers: vec![WorkerProfile {
                    name: "jobs".to_owned(),
                    subscriptions: vec![SubscriptionConfig {
                        name: "jobs".to_owned(),
                        broker: "default".to_owned(),
                        queue: "jobs".to_owned(),
                        weight: 1,
                        prefetch: PrefetchConfig::Fixed(8),
                        max_buffered_bytes: 64 * 1024 * 1024,
                        early_ack: false,
                        no_ack: false,
                    }],
                    scheduler: SchedulerConfig::weighted_fair(),
                }],
                topology_mode: TopologyMode::External,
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
            .expect("valid config"),
        )
    }

    #[tokio::test]
    async fn stale_handle_invalidation_does_not_clear_a_newer_cached_handle() {
        let config = config();
        let old_transport = Arc::new(MockTransport::default());
        let new_transport = Arc::new(MockTransport::default());
        old_transport.keep_delivery_stream_open();
        new_transport.keep_delivery_stream_open();
        let old_pool = ClientPool::new(config.clone(), old_transport as Arc<dyn Transport>);
        let new_pool = ClientPool::new(config, new_transport as Arc<dyn Transport>);
        let old_handle = old_pool.consumer("jobs").await.expect("old consumer");
        let new_handle = new_pool.consumer("jobs").await.expect("new consumer");
        let state = ReserveState::default();
        *state.consumer.lock().await = Some(new_handle.clone());

        state.invalidate_if_current(&old_handle).await;

        assert!(
            state
                .consumer
                .lock()
                .await
                .as_ref()
                .is_some_and(|cached| cached.same_handle(&new_handle)),
            "an old replacement signal must not evict the new cached composite"
        );
        old_pool.close().await.expect("close old pool");
        new_pool.close().await.expect("close new pool");
    }
}
