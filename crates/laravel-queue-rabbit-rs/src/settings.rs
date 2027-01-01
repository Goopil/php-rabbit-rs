//! User-facing driver settings and their compilation to core configuration.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rabbit_rs_core::config::{Config, TopologyMode, ValidatedConfig};
use rabbit_rs_core::transport::QueueKind;

use crate::error::DriverError;

/// TLS parameters for the broker connection.
///
/// Certificate verification is always on (rustls against the platform trust
/// store plus `ca_cert`): the core transport exposes no opt-out, by design.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlsSettings {
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    /// Explicit TLS server name assertion; defaults to the first host.
    pub server_name: Option<String>,
}

/// Connection settings for the `rabbitmq` queue driver, compiled into a core
/// [`ValidatedConfig`].
#[derive(Clone)]
pub struct RabbitMqSettings {
    /// Broker endpoints, tried in order. At least one is required.
    pub hosts: Vec<(String, u16)>,
    pub vhost: String,
    pub username: String,
    pub password: String,
    /// Default queue name; also names the worker profile and route.
    pub queue: String,
    /// Publish exchange; `None` publishes through the AMQP default exchange.
    pub exchange: Option<String>,
    /// Publish routing key; `None` uses the queue name.
    pub routing_key: Option<String>,
    pub prefetch: u16,
    pub confirm_timeout: Duration,
    pub topology: TopologyMode,
    pub queue_kind: QueueKind,
    pub tls: Option<TlsSettings>,
}

impl RabbitMqSettings {
    /// Compiles the settings into a validated core configuration.
    ///
    /// The core `Config` is built through its serde wire format — the same
    /// format the PHP driver's connection compiler emits — because some core
    /// sections (notably `TlsConfig`) are only constructible by
    /// deserialization.
    ///
    /// # Errors
    ///
    /// Returns a [`DriverError`] naming the offending settings field when the
    /// settings are structurally invalid, or when core validation rejects the
    /// compiled configuration.
    pub fn compile(&self) -> Result<Arc<ValidatedConfig>, DriverError> {
        if self.hosts.is_empty() {
            return Err(DriverError::settings(
                "hosts",
                "at least one broker host is required",
            ));
        }

        let config: Config = serde_json::from_value(self.wire())
            .map_err(|error| DriverError::settings("config", error.to_string()))?;
        let validated = config.validate()?;
        Ok(Arc::new(validated))
    }

    /// Renders the settings in the core configuration wire format.
    fn wire(&self) -> serde_json::Value {
        let hosts: Vec<_> = self
            .hosts
            .iter()
            .map(|(host, port)| serde_json::json!({ "host": host, "port": port }))
            .collect();
        let tls = match &self.tls {
            None => serde_json::json!({}),
            Some(tls) => serde_json::json!({
                "enabled": true,
                "ca_cert": tls.ca_cert,
                "client_cert": tls.client_cert,
                "client_key": tls.client_key,
                "server_name": tls.server_name,
            }),
        };
        // Core's enums derive Deserialize only; render their wire forms here.
        let topology = match self.topology {
            TopologyMode::Declare => "declare",
            TopologyMode::Verify => "verify",
            TopologyMode::External => "external",
        };
        let queue_kind = match self.queue_kind {
            QueueKind::Classic => "classic",
            QueueKind::Quorum => "quorum",
        };

        serde_json::json!({
            "brokers": [{
                "name": "default",
                "hosts": hosts,
                "vhost": self.vhost,
                "credentials": {
                    "username": self.username,
                    "password": self.password,
                },
                "tls": tls,
                "heartbeat": 60,
            }],
            "workers": [{
                "name": self.queue,
                "subscriptions": [{
                    "name": self.queue,
                    "broker": "default",
                    "queue": self.queue,
                    "weight": 1,
                    "prefetch": self.prefetch,
                }],
                "scheduler": { "strategy": "weighted_fair" },
            }],
            "topology_mode": topology,
            "routes": {
                self.queue.clone(): {
                    "broker": "default",
                    "exchange": self.exchange.clone().unwrap_or_default(),
                    "routing_key": self
                        .routing_key
                        .clone()
                        .unwrap_or_else(|| "{queue}".to_owned()),
                }
            },
            "delay": { "mode": "ttl" },
            "publisher": {
                "safety": "safe",
                "confirm_timeout": self.confirm_timeout.as_millis(),
            },
            "consumer": {
                "max_attempts": null,
            },
            "queue_type": queue_kind,
            "queue_durable": true,
        })
    }
}

impl std::fmt::Debug for RabbitMqSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RabbitMqSettings")
            .field("hosts", &self.hosts)
            .field("vhost", &self.vhost)
            .field("username", &"[redacted]")
            .field("password", &"[redacted]")
            .field("queue", &self.queue)
            .field("exchange", &self.exchange)
            .field("routing_key", &self.routing_key)
            .field("prefetch", &self.prefetch)
            .field("confirm_timeout", &self.confirm_timeout)
            .field("topology", &self.topology)
            .field("queue_kind", &self.queue_kind)
            .field("tls", &self.tls)
            .finish()
    }
}
