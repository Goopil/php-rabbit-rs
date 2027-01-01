//! Typed driver errors with the offending settings field identified.

use std::fmt;

/// A driver-level failure carrying the exact settings field at fault.
#[derive(Debug)]
pub struct DriverError {
    field: String,
    message: String,
}

impl DriverError {
    pub(crate) fn new(field: &str, message: impl Into<String>) -> Self {
        Self {
            field: field.to_owned(),
            message: message.into(),
        }
    }

    /// The settings field (or configuration path) the error is about.
    #[must_use]
    pub fn field(&self) -> &str {
        &self.field
    }

    pub(crate) fn settings(field: &str, message: impl Into<String>) -> Self {
        Self::new(field, message)
    }

    /// A broker-side failure (transport, pool, or pump).
    pub(crate) fn broker(message: impl Into<String>) -> Self {
        Self::new("broker", message)
    }

    /// Wraps a mandatory-return rejection (unroutable publish).
    pub(crate) fn publisher_returned(code: u16, text: &str) -> Self {
        Self::new(
            "publisher",
            format!("message returned as unroutable ({code} {text})"),
        )
    }
}

impl fmt::Display for DriverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "settings.{}: {}", self.field, self.message)
    }
}

impl std::error::Error for DriverError {}

impl From<rabbit_rs_core::client::ClientError> for DriverError {
    fn from(error: rabbit_rs_core::client::ClientError) -> Self {
        Self::broker(error.to_string())
    }
}

impl From<rabbit_rs_core::error::ConfigError> for DriverError {
    fn from(error: rabbit_rs_core::error::ConfigError) -> Self {
        Self {
            field: "config".to_owned(),
            message: error.to_string(),
        }
    }
}
