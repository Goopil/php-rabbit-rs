//! Reserved-job state: settlement authority over one delivery.

use std::time::Duration;

use laravel::queue::Reservation;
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
    delivery: Delivery,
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
}

/// Maps a settlement attempt onto the framework's reservation contract: an
/// accepted settlement (`ack`/`release`/`reject`) keeps the job held, while a
/// stale-generation, already-settled, or closed token means the framework no
/// longer owns the job — the broker will redeliver it.
fn settle(result: Result<(), rabbit_rs_core::consumer::SettlementErrorKind>) -> Reservation {
    match result {
        Ok(()) => Reservation::Held,
        Err(_) => Reservation::Lost,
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

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn renew(&self) -> laravel::Result<Reservation> {
        // The lease is core's reserved window; the framework's heartbeat
        // renew only asks whether the reservation is still ours.
        Ok(if self.consumer.is_closed() {
            Reservation::Lost
        } else {
            Reservation::Held
        })
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn delete(&self) -> laravel::Result<Reservation> {
        Ok(settle(self.delivery.try_ack()))
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn release(&self, delay: Duration) -> laravel::Result<Reservation> {
        Ok(settle(self.delivery.try_release(delay)))
    }
}
