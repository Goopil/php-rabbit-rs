//! Tests for `RabbitMqSettings` → core `ValidatedConfig` compilation.

use std::{sync::Arc, time::Duration};

use laravel_queue_rabbit_rs::{RabbitMqSettings, RabbitRsDriver};
use rabbit_rs_core::config::{Config, DelayMode, SafetyMode, TopologyMode, ValidatedConfig};
use rabbit_rs_core::transport::QueueKind;

fn settings_with_hosts() -> RabbitMqSettings {
    RabbitMqSettings {
        hosts: vec![("localhost".to_owned(), 5672)],
        vhost: "test-vhost".to_owned(),
        username: "app".to_owned(),
        password: "s3cret".to_owned(),
        queue: "jobs".to_owned(),
        exchange: None,
        routing_key: None,
        prefetch: 10,
        confirm_timeout: Duration::from_secs(5),
        topology: TopologyMode::Declare,
        queue_kind: QueueKind::Quorum,
        tls: None,
    }
}

fn direct_config(
    safety: &str,
    confirms: bool,
    max_attempts: Option<u32>,
    delay_mode: &str,
) -> Arc<ValidatedConfig> {
    let max_attempts =
        max_attempts.map_or(serde_json::Value::Null, |value| serde_json::json!(value));
    let config: Config = serde_json::from_value(serde_json::json!({
        "brokers": [{
            "name": "default",
            "hosts": [{"host": "localhost", "port": 5672}],
            "vhost": "test-vhost",
            "credentials": {"username": "guest", "password": "guest"},
            "tls": {},
            "heartbeat": 60,
        }],
        "workers": [{
            "name": "jobs",
            "subscriptions": [{
                "name": "jobs",
                "broker": "default",
                "queue": "jobs",
                "weight": 1,
                "prefetch": 10,
            }],
            "scheduler": {"strategy": "weighted_fair"},
        }],
        "topology_mode": "declare",
        "routes": {"jobs": {"broker": "default", "exchange": "", "routing_key": "{queue}"}},
        "delay": {"mode": delay_mode},
        "publisher": {"safety": safety, "confirms": confirms},
        "consumer": {"max_attempts": max_attempts},
        "queue_type": "quorum",
        "queue_durable": true,
    }))
    .expect("direct config deserializes");
    Arc::new(config.validate().expect("direct config validates"))
}

#[test]
fn compile_maps_settings_to_core_config() {
    let validated = settings_with_hosts().compile().expect("settings compile");

    let broker = validated
        .broker("default")
        .expect("single broker named 'default'");
    assert_eq!(broker.hosts().len(), 1);
    assert_eq!(broker.hosts()[0].host(), "localhost");
    assert_eq!(broker.hosts()[0].port(), 5672);
    assert_eq!(broker.vhost, "test-vhost");

    let route = validated
        .routes()
        .get("jobs")
        .expect("route named after the default queue");
    assert_eq!(route.exchange, "");
    assert_eq!(route.routing_key, "{queue}");

    let worker = validated.worker("jobs").expect("worker profile per queue");
    assert_eq!(worker.subscriptions.len(), 1);
    assert_eq!(worker.subscriptions[0].queue, "jobs");
    assert_eq!(worker.subscriptions[0].prefetch.initial_value(), 10);

    assert_eq!(validated.topology_mode(), TopologyMode::Declare);
    assert_eq!(validated.queue_type(), QueueKind::Quorum);
    assert_eq!(validated.publisher().safety, SafetyMode::Safe);
    assert_eq!(validated.publisher().effective_safety(), SafetyMode::Safe);
    assert_eq!(validated.consumer().max_attempts, None);
    assert_eq!(
        validated.publisher().confirm_timeout,
        Duration::from_secs(5)
    );
    assert_eq!(validated.delay().mode, DelayMode::Ttl);
}

#[test]
fn configured_exchange_overrides_default() {
    let mut settings = settings_with_hosts();
    settings.exchange = Some("laravel".to_owned());
    settings.routing_key = Some("jobs.key".to_owned());

    let validated = settings.compile().expect("settings compile");
    let route = validated.routes().get("jobs").expect("route exists");
    assert_eq!(route.exchange, "laravel");
    assert_eq!(route.routing_key, "jobs.key");
}

#[test]
fn debug_masks_credentials() {
    let settings = settings_with_hosts();
    let rendered = format!("{settings:?}");
    assert!(
        !rendered.contains("s3cret"),
        "password leaked in Debug: {rendered}"
    );
    assert!(
        !rendered.contains(&settings.username),
        "username leaked in Debug: {rendered}"
    );
}

#[test]
fn missing_host_names_field() {
    let settings = RabbitMqSettings {
        hosts: Vec::new(),
        ..settings_with_hosts()
    };

    let error = settings.compile().expect_err("empty hosts must fail");
    assert!(
        error.to_string().to_lowercase().contains("hosts"),
        "error must identify the offending field: {error}"
    );
}

#[test]
fn public_driver_constructor_requires_safe_confirms_and_no_core_retry_cap() {
    for (safety, confirms) in [("blind", true), ("unsafe", true), ("safe", false)] {
        let Err(error) = RabbitRsDriver::connect(direct_config(safety, confirms, None, "ttl"))
        else {
            panic!("non-confirmed publication must be rejected");
        };
        assert_eq!(error.field(), "publisher.safety");
    }

    let Err(error) = RabbitRsDriver::connect(direct_config("safe", true, Some(20), "ttl")) else {
        panic!("the Laravel driver must own the attempts limit");
    };
    assert_eq!(error.field(), "consumer.max_attempts");

    RabbitRsDriver::connect(direct_config("safe", true, None, "ttl"))
        .expect("safe confirmed configuration without a core cap is accepted");

    for delay_mode in ["plugin", "auto"] {
        let Err(error) = RabbitRsDriver::connect(direct_config("safe", true, None, delay_mode))
        else {
            panic!("the Rust driver must reject {delay_mode} delay mode");
        };
        assert_eq!(error.field(), "delay.mode");
    }
}
