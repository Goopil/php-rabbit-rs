//! Reserved-job scaffolding — filled in by the reserve/settlement tasks.
//!
//! Stubs: several methods are async by trait contract but settle nothing yet.
#![allow(clippy::unused_async, clippy::unused_async_trait_impl)]
#![allow(clippy::unnecessary_literal_bound)]

use std::time::Duration;

/// A job the driver reserved for a worker.
///
/// Stub for the `Driver::push` task; the reserve task fills the payload,
/// attempts, and settlement mapping.
#[derive(Debug)]
pub struct RabbitRsJob;

impl laravel::queue::ReservedJob for RabbitRsJob {
    fn queue(&self) -> &str {
        ""
    }

    fn payload(&self) -> &str {
        ""
    }

    fn attempts(&self) -> u32 {
        0
    }

    async fn renew(&self) -> laravel::Result<laravel::queue::Reservation> {
        Ok(laravel::queue::Reservation::Lost)
    }

    async fn delete(&self) -> laravel::Result<laravel::queue::Reservation> {
        Ok(laravel::queue::Reservation::Lost)
    }

    async fn release(&self, _delay: Duration) -> laravel::Result<laravel::queue::Reservation> {
        Ok(laravel::queue::Reservation::Lost)
    }
}
