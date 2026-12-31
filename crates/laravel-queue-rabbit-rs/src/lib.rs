//! `RabbitMQ` queue driver for [Laravel Rust](https://laravel.com/rust), powered by Rabbit RS.
//!
//! Bridges the framework's [`laravel::queue::Driver`] contract onto
//! [`rabbit_rs_core`]: push consumption with prefetch, publisher confirms,
//! TTL-based delayed delivery, and recovery-aware reservations.
#![forbid(unsafe_code)]

pub mod error;
pub mod settings;

pub use error::DriverError;
pub use settings::{RabbitMqSettings, TlsSettings};
