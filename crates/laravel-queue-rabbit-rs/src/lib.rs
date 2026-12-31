//! `RabbitMQ` queue driver for [Laravel Rust](https://laravel.com/rust), powered by Rabbit RS.
//!
//! Bridges the framework's [`laravel::queue::Driver`] contract onto
//! [`rabbit_rs_core`]: push consumption with prefetch, publisher confirms,
//! TTL-based delayed delivery, and recovery-aware reservations.
#![forbid(unsafe_code)]

pub mod driver;
pub mod error;
pub mod job;
pub mod provider;
pub mod reserve;
pub mod settings;

pub use driver::RabbitRsDriver;
pub use error::DriverError;
pub use job::RabbitRsJob;
pub use provider::RabbitMqQueueServiceProvider;
pub use settings::{RabbitMqSettings, TlsSettings};
