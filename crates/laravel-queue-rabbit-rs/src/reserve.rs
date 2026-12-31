//! The driver's consume side: one long-polling consumer over the configured
//! profile, lazily opened on the first reserve and re-opened when a recovery
//! generation replaces its set.

use rabbit_rs_core::client::ClientPool;
use rabbit_rs_core::consumer::{ConsumerErrorKind, ConsumerHandle, Delivery};

use crate::error::DriverError;

/// Lazily-opened consumer state shared by the driver's reserves.
pub(crate) struct ReserveState {
    consumer: tokio::sync::Mutex<Option<ConsumerHandle>>,
}

impl Default for ReserveState {
    fn default() -> Self {
        Self {
            consumer: tokio::sync::Mutex::new(None),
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
            let handle = self.handle(pool, profile).await?;
            match handle.next().await {
                Ok(delivery) => return Ok((delivery, handle)),
                Err(error) if error.kind() == ConsumerErrorKind::Closed => {
                    *self.consumer.lock().await = None;
                }
                Err(error) => return Err(DriverError::from(error)),
            }
        }
        Err(DriverError::broker(
            "consumer kept closing across recovery attempts",
        ))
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

/// Rejects a delivery that cannot be handed to the framework: the payload
/// cannot become a Laravel job, ever.
pub(crate) fn poison_payload(delivery: &Delivery) -> DriverError {
    // Fire-and-forget: settlement errors surface via the consumer's
    // drain_errors; the reserve failure is the caller's signal.
    let _ = delivery.try_reject(false);
    DriverError::new(
        "payload",
        "delivery payload is not valid UTF-8 and cannot be a Laravel job",
    )
}
