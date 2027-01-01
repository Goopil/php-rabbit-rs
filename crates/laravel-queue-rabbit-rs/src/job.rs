//! Reserved-job state: settlement authority over one delivery.

use std::time::Duration;

use laravel::queue::Reservation;
use rabbit_rs_core::consumer::{ConsumerHandle, Delivery};

use crate::error::DriverError;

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
    /// Largest delay a `release` may carry before core's delayed release
    /// would poison the delivery; `None` when release delays are unbounded.
    max_release_delay: Option<Duration>,
    /// Attempt cap the consumer config hands to core; `None` when unlimited.
    max_attempts: Option<u32>,
    /// Whether a delayed release of this delivery can route at expiry: the
    /// subscription's route on the default exchange with a foreign routing
    /// key dead-letters into nothing.
    delay_route_reachable: bool,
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
    pub(crate) fn new(
        delivery: Delivery,
        consumer: ConsumerHandle,
        max_release_delay: Option<Duration>,
        max_attempts: Option<u32>,
        delay_route_reachable: bool,
    ) -> Self {
        let payload = String::from_utf8_lossy(&delivery.payload).into_owned();
        Self {
            queue: delivery.subscription.as_str().to_owned(),
            payload,
            attempts: delivery.attempts,
            delivery,
            consumer,
            max_release_delay,
            max_attempts,
            delay_route_reachable,
        }
    }
}

/// Maps a settlement attempt onto the framework's reservation contract: an
/// accepted settlement (`ack`/`release`/`reject`) keeps the job held, while a
/// stale-generation or closed token means the framework no longer owns the
/// job — the broker will redeliver it.
///
/// `AlreadySettled` is the one exception where nothing will redeliver (an
/// earlier call won the settlement); it still reports `Lost` so the
/// framework's accounting stays conservative.
///
/// `ChannelFull` is retryable — core reverts the token to pending and the
/// delivery stays unacked on a healthy channel — so it is retried briefly
/// and surfaced as an error rather than reported lost, which would strand a
/// live delivery.
async fn settle(
    settle: impl Fn() -> Result<(), rabbit_rs_core::consumer::SettlementErrorKind>,
) -> laravel::Result<Reservation> {
    for _ in 0..3 {
        match settle() {
            Ok(()) => return Ok(Reservation::Held),
            Err(rabbit_rs_core::consumer::SettlementErrorKind::ChannelFull) => {
                tokio::task::yield_now().await;
            }
            Err(_) => return Ok(Reservation::Lost),
        }
    }
    Err(crate::error::DriverError::broker(
        "settlement command channel stayed full; retry the settlement",
    )
    .into())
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
        settle(|| self.delivery.try_ack()).await
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn release(&self, delay: Duration) -> laravel::Result<Reservation> {
        // A release delay the delay plan cannot honor makes core's delayed
        // release fail terminally and ack-and-drop the delivery (silent
        // loss). Refuse up front: the job stays reserved and the framework
        // can retry with a shorter delay, delete, or let the lease lapse.
        if delay > Duration::ZERO
            && self
                .max_release_delay
                .is_some_and(|largest| delay > largest)
        {
            return Err(DriverError::new(
                "release",
                format!(
                    "release delay of {delay:?} exceeds the largest configured TTL bucket \
                     ({largest:?}); the job stays reserved — release with a shorter delay, \
                     delete the job, or raise the delay buckets in the settings",
                    largest = self.max_release_delay.expect("checked above"),
                ),
            )
            .into());
        }
        // A delayed release routes through the subscription's compiled route:
        // on the default exchange a foreign routing key dead-letters into
        // nothing, and core acks the original once the bucket publication
        // confirms — the job would drop at expiry under a `Held` report.
        // Refuse up front, in any topology mode (no binding to a foreign key
        // can exist on the default exchange).
        if delay > Duration::ZERO && !self.delay_route_reachable {
            return Err(DriverError::new(
                "release",
                format!(
                    "delayed release of queue {queue:?} has no reachable destination: the \
                     subscription routes the default exchange under a foreign routing key — \
                     delete the job or use the queue's own name as the routing key",
                    queue = self.queue,
                ),
            )
            .into());
        }
        // A delayed release at the attempt cap makes core republish attempt
        // cap+1 and settle THIS delivery terminally (ack-and-drop without a
        // dead-letter queue) after the command was already accepted — the
        // driver would have reported `Held` over a dropped job. Refuse up
        // front; an immediate release is a requeue and consumes no attempt.
        if delay > Duration::ZERO
            && self
                .max_attempts
                .is_some_and(|maximum| self.attempts >= maximum)
        {
            return Err(DriverError::new(
                "release",
                format!(
                    "delayed release at attempt {attempts} would exceed the configured max \
                     attempts ({maximum}); core would settle the delivery terminally — delete \
                     the job or raise consumer.max_attempts in the settings",
                    attempts = self.attempts,
                    maximum = self.max_attempts.expect("checked above"),
                ),
            )
            .into());
        }
        settle(|| self.delivery.try_release(delay)).await
    }
}
