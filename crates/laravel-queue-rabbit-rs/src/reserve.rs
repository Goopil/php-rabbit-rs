//! The driver's consume side: one long-polling consumer over the configured
//! profile, lazily opened on the first reserve.

use rabbit_rs_core::client::ClientPool;
use rabbit_rs_core::consumer::ConsumerHandle;

use crate::error::DriverError;

/// Lazily-opened consumer state shared by the driver's reserves.
#[derive(Default)]
pub(crate) struct ReserveState {
    consumer: tokio::sync::OnceCell<ConsumerHandle>,
}

impl std::fmt::Debug for ReserveState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReserveState")
            .field("opened", &self.consumer.initialized())
            .finish()
    }
}

impl ReserveState {
    /// Returns the profile's consumer handle, opening it on first use.
    ///
    /// # Errors
    ///
    /// Fails when the pool cannot open the consumer (closed pool, terminal
    /// transport error).
    pub(crate) async fn handle(
        &self,
        pool: &ClientPool,
        profile: &str,
    ) -> Result<ConsumerHandle, DriverError> {
        self.consumer
            .get_or_try_init(|| pool.consumer(profile))
            .await
            .cloned()
            .map_err(DriverError::from)
    }
}

/// Rejects a delivery that cannot be handed to the framework: the payload
/// cannot become a Laravel job, ever.
pub(crate) fn poison_payload(delivery: &rabbit_rs_core::consumer::Delivery) -> DriverError {
    // Fire-and-forget: settlement errors surface via the consumer's
    // drain_errors; the reserve failure is the caller's signal.
    let _ = delivery.try_reject(false);
    DriverError::new(
        "payload",
        "delivery payload is not valid UTF-8 and cannot be a Laravel job",
    )
}
