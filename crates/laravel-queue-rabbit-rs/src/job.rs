//! Reserved-job state: settlement authority over one delivery.

use std::{future::Future, time::Duration};

use laravel::queue::Reservation;
use rabbit_rs_core::consumer::{ConsumerError, ConsumerErrorKind, ConsumerHandle, Delivery};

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
    /// Attempt cap from the validated config; the public driver constructor
    /// currently requires it to be disabled so Laravel owns this limit.
    max_attempts: Option<u32>,
    delayed_release_supported: bool,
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
        delayed_release_supported: bool,
        queue: String,
    ) -> Self {
        let payload = String::from_utf8_lossy(&delivery.payload).into_owned();
        Self {
            queue,
            payload,
            attempts: delivery.attempts,
            delivery,
            consumer,
            max_release_delay,
            max_attempts,
            delayed_release_supported,
        }
    }

    /// Returns the stable AMQP message identifier associated with this job.
    #[must_use]
    pub fn message_id(&self) -> &str {
        self.delivery.id.as_str()
    }
}

/// Maps the completed core operation onto the framework's reservation
/// contract. Transport or generation errors mean the framework no longer
/// owns the delivery; rejected requests remain visible as errors.
async fn settle(
    operation: impl Future<Output = Result<rabbit_rs_core::consumer::DeliveryState, ConsumerError>>,
) -> laravel::Result<Reservation> {
    match operation.await {
        Ok(
            rabbit_rs_core::consumer::DeliveryState::Acked
            | rabbit_rs_core::consumer::DeliveryState::Rejected,
        ) => Ok(Reservation::Held),
        Ok(_) => Ok(Reservation::Lost),
        Err(error)
            if matches!(
                error.kind(),
                ConsumerErrorKind::AlreadySettled
                    | ConsumerErrorKind::AlreadySettling
                    | ConsumerErrorKind::Closed
                    | ConsumerErrorKind::InvalidSubscription
                    | ConsumerErrorKind::SourceReplaced
                    | ConsumerErrorKind::StaleGeneration
                    | ConsumerErrorKind::Transport
            ) =>
        {
            Ok(Reservation::Lost)
        }
        Err(error) => Err(DriverError::broker(error.to_string()).into()),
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
        // The framework's heartbeat asks whether this exact delivery still
        // belongs to a live source generation, not merely whether another
        // broker in the composite remains open.
        Ok(if self.consumer.is_delivery_current(&self.delivery) {
            Reservation::Held
        } else {
            Reservation::Lost
        })
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn delete(&self) -> laravel::Result<Reservation> {
        settle(self.delivery.ack_and_wait()).await
    }

    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    async fn release(&self, delay: Duration) -> laravel::Result<Reservation> {
        if delay > Duration::ZERO && !self.delayed_release_supported {
            return Err(DriverError::settings(
                "delay.mode",
                "positive release delays require Declare topology mode and the TTL delay strategy",
            )
            .into());
        }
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
        // A confirmed release always republishes with the next attempt. Keep
        // this guard as a defense in depth if a future construction path ever
        // permits a core cap; the public constructor rejects that config.
        if self
            .max_attempts
            .is_some_and(|maximum| self.attempts >= maximum)
        {
            return Err(DriverError::new(
                "release",
                format!(
                    "release at attempt {attempts} would exceed the configured core max \
                     attempts ({maximum}); the driver requires this cap disabled so Laravel \
                     can own its retry limit",
                    attempts = self.attempts,
                    maximum = self.max_attempts.expect("checked above"),
                ),
            )
            .into());
        }
        settle(self.delivery.release_and_wait(delay)).await
    }
}
