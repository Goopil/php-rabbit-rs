//! Reserved-job state: settlement authority over one delivery.
//!
//! Settlement bodies (renew/delete/release → `Reservation`) are pinned by the
//! settlement tests.

use std::time::Duration;

use rabbit_rs_core::consumer::{ConsumerHandle, Delivery};

/// A job the driver reserved for a worker.
///
/// Holds the delivery token (settlement authority) and the consumer handle it
/// arrived on: renew/delete/release resolve against that handle's generation,
/// so a delivery whose connection died settles as
/// [`laravel::queue::Reservation::Lost`].
pub struct RabbitRsJob {
    queue: String,
    payload: String,
    attempts: u32,
    #[expect(dead_code, reason = "settlement task wires renew/delete/release next")]
    delivery: Delivery,
    #[expect(dead_code, reason = "settlement task wires renew/delete/release next")]
    consumer: ConsumerHandle,
}

impl std::fmt::Debug for RabbitRsJob {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RabbitRsJob")
            .field("queue", &self.queue)
            .field("attempts", &self.attempts)
            .finish_non_exhaustive()
    }
}

impl RabbitRsJob {
    /// Builds a job from a UTF-8-validated delivery handed over by the
    /// reserve loop.
    pub(crate) fn new(delivery: Delivery, consumer: ConsumerHandle) -> Self {
        let payload = String::from_utf8_lossy(&delivery.payload).into_owned();
        Self {
            queue: delivery.subscription.as_str().to_owned(),
            payload,
            attempts: delivery.attempts,
            delivery,
            consumer,
        }
    }

    /// The settlement authority for the delivery.
    #[expect(dead_code, reason = "settlement task wires renew/delete/release next")]
    pub(crate) fn consumer(&self) -> &ConsumerHandle {
        &self.consumer
    }

    /// The underlying delivery token for settlement calls.
    #[expect(dead_code, reason = "settlement task wires renew/delete/release next")]
    pub(crate) fn delivery(&self) -> &Delivery {
        &self.delivery
    }
}

impl laravel::queue::ReservedJob for RabbitRsJob {
    fn queue(&self) -> &str {
        &self.queue
    }

    fn payload(&self) -> &str {
        &self.payload
    }

    fn attempts(&self) -> u32 {
        self.attempts
    }

    // Settlement stubs until the settlement task; async stays per the trait
    // contract.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn renew(&self) -> laravel::Result<laravel::queue::Reservation> {
        Ok(laravel::queue::Reservation::Lost)
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn delete(&self) -> laravel::Result<laravel::queue::Reservation> {
        Ok(laravel::queue::Reservation::Lost)
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn release(&self, _delay: Duration) -> laravel::Result<laravel::queue::Reservation> {
        Ok(laravel::queue::Reservation::Lost)
    }
}
