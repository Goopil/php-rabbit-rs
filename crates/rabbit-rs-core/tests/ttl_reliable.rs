use rabbit_rs_core::{
    config::{Config, DelayConfig, DelayMode, SafetyMode},
    publisher::{Destination, delay::DelayRouter},
    topology::delay::{DelayStrategy, TtlBucketPlan},
    transport::{HeaderValue, QueueKind},
};
use serde_json::{Value, json};

fn config(delay: Value) -> Config {
    let mut value = json!({
        "brokers": [{
            "name": "default",
            "hosts": [{"host": "rabbit.local", "port": 5672}],
            "vhost": "/",
            "credentials": {"username": "guest", "password": "secret"},
            "tls": {"enabled": false},
            "heartbeat": 30
        }],
        "workers": [],
        "topology_mode": "declare"
    });
    value["delay"] = delay;
    serde_json::from_value(value).expect("configuration deserializes")
}

fn reliable() -> Value {
    json!({
        "mode": "ttl_reliable",
        "buckets": [1, 5],
        "reliable": {
            "max_messages": 100,
            "max_bytes": 10000,
            "destinations": [{"exchange": "", "routing_key": "jobs"}]
        }
    })
}

#[test]
fn reliable_mode_requires_bounded_explicit_configuration() {
    let error = config(json!({"mode": "ttl_reliable"}))
        .validate()
        .expect_err("reliable config must be supplied");
    assert_eq!(error.path(), "delay.reliable");
}

#[test]
fn reliable_auto_profile_enforces_expanded_binding_limits() {
    let mut input = config(reliable());
    input.routes.insert(
        "events".to_owned(),
        rabbit_rs_core::config::RouteConfig {
            broker: "default".to_owned(),
            exchange: "events".to_owned(),
            routing_key: "events.{queue}".to_owned(),
        },
    );
    let validated = input.validate().unwrap();
    let worker = validated.synthesize_auto_profile("__auto__.jobs").unwrap();
    assert!(!worker.subscriptions[0].early_ack);
    assert!(!worker.subscriptions[0].no_ack);
    let error = validated
        .synthesize_auto_profile(&format!("__auto__.{}", "q".repeat(250)))
        .unwrap_err();
    assert!(error.path().starts_with("routes."));
}

#[test]
fn direct_reliable_bucket_compilation_rejects_missing_settings() {
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        ..DelayConfig::default()
    };
    assert!(TtlBucketPlan::compile(&delay).is_err());
}

#[test]
fn direct_bucket_compilation_rejects_invalid_bucket_lists() {
    use std::time::Duration;

    for buckets in [
        vec![],
        vec![Duration::ZERO],
        vec![Duration::from_secs(1); 9],
    ] {
        let delay = DelayConfig {
            mode: DelayMode::Ttl,
            buckets,
            max_buckets: 8,
            ..DelayConfig::default()
        };
        assert!(TtlBucketPlan::compile(&delay).is_err());
    }
}

#[test]
fn validated_strategy_matches_direct_bucket_compilation() {
    for mut delay in [json!({"mode": "ttl"}), reliable()] {
        delay["buckets"] = json!([5, 1, 5]);
        let validated = config(delay).validate().unwrap();
        let direct = TtlBucketPlan::compile(validated.delay()).unwrap();
        assert_eq!(
            DelayStrategy::compile(&validated),
            DelayStrategy::TtlBuckets(direct)
        );
    }
}

#[test]
fn reliable_queue_is_bounded_versioned_and_never_expires() {
    let validated = config(reliable()).validate().unwrap();
    let route = DelayRouter::route(
        &DelayStrategy::compile(&validated),
        &Destination::new("", "jobs"),
        1000,
    )
    .unwrap();
    let queue = route.queue.unwrap();
    assert_eq!(queue.kind, QueueKind::Quorum);
    assert!(queue.durable);
    assert_eq!(queue.expires, None);
    assert_eq!(queue.dead_letter_exchange.as_deref(), Some(""));
    assert_eq!(queue.dead_letter_routing_key.as_deref(), Some("jobs"));
    assert_eq!(
        queue.arguments.get("x-dead-letter-strategy"),
        Some(&HeaderValue::Binary("at-least-once".into()))
    );
    assert_eq!(
        queue.arguments.get("x-overflow"),
        Some(&HeaderValue::Binary("reject-publish".into()))
    );
    assert_eq!(
        queue.arguments.get("x-max-length"),
        Some(&HeaderValue::Integer(100))
    );
    assert_eq!(
        queue.arguments.get("x-max-length-bytes"),
        Some(&HeaderValue::Integer(10000))
    );

    let legacy = config(json!({"mode":"ttl", "buckets":[1,5]}))
        .validate()
        .unwrap();
    let legacy_queue = DelayRouter::route(
        &DelayStrategy::compile(&legacy),
        &Destination::new("", "jobs"),
        1000,
    )
    .unwrap()
    .queue
    .unwrap();
    assert_ne!(queue.name, legacy_queue.name);
    assert!(legacy_queue.expires.is_some());
}

#[test]
fn reliable_mode_rejects_destinations_outside_its_allowlist() {
    let validated = config(reliable()).validate().unwrap();
    let error = DelayRouter::route(
        &DelayStrategy::compile(&validated),
        &Destination::new("", "other"),
        1000,
    )
    .unwrap_err();
    assert!(error.to_string().contains("not allowed"));
}

#[test]
fn reliable_mode_rejects_invalid_limits_and_destinations() {
    let mut cases = Vec::new();
    let mut zero_messages = reliable();
    zero_messages["reliable"]["max_messages"] = json!(0);
    cases.push(zero_messages);
    let mut zero_bytes = reliable();
    zero_bytes["reliable"]["max_bytes"] = json!(0);
    cases.push(zero_bytes);
    let mut no_destinations = reliable();
    no_destinations["reliable"]["destinations"] = json!([]);
    cases.push(no_destinations);
    let mut too_many_destinations = reliable();
    too_many_destinations["reliable"]["destinations"] = json!(
        (0..129)
            .map(|i| json!({"exchange": "", "routing_key": format!("job-{i}")}))
            .collect::<Vec<_>>()
    );
    cases.push(too_many_destinations);
    let mut duplicates = reliable();
    duplicates["reliable"]["destinations"] = json!([
        {"exchange": "", "routing_key": "jobs"},
        {"exchange": "", "routing_key": "jobs"}
    ]);
    cases.push(duplicates);
    let mut long_key = reliable();
    long_key["reliable"]["destinations"][0]["routing_key"] = json!("a".repeat(256));
    cases.push(long_key);
    let mut nul_key = reliable();
    nul_key["reliable"]["destinations"][0]["routing_key"] = json!("jobs\0bad");
    cases.push(nul_key);
    let mut legacy_with_reliable = reliable();
    legacy_with_reliable["mode"] = json!("ttl");
    cases.push(legacy_with_reliable);
    for delay in cases {
        assert!(
            config(delay.clone()).validate().is_err(),
            "accepted {delay}"
        );
    }
}

#[test]
fn reliable_queue_identity_changes_with_limits() {
    let first = config(reliable()).validate().unwrap();
    let mut second_config = reliable();
    second_config["reliable"]["max_messages"] = json!(101);
    let second = config(second_config).validate().unwrap();
    let destination = Destination::new("", "jobs");
    let first_queue = DelayRouter::route(&DelayStrategy::compile(&first), &destination, 1000)
        .unwrap()
        .queue
        .unwrap();
    let second_queue = DelayRouter::route(&DelayStrategy::compile(&second), &destination, 1000)
        .unwrap()
        .queue
        .unwrap();
    assert_ne!(first_queue.name, second_queue.name);
    assert_ne!(first.fingerprint(), second.fingerprint());
}

#[test]
fn reliable_destination_order_does_not_change_pool_identity() {
    let mut first = reliable();
    first["reliable"]["destinations"] = json!([
        {"exchange": "jobs", "routing_key": "b"},
        {"exchange": "jobs", "routing_key": "a"}
    ]);
    let mut second = first.clone();
    second["reliable"]["destinations"] = json!([
        {"exchange": "jobs", "routing_key": "a"},
        {"exchange": "jobs", "routing_key": "b"}
    ]);
    assert_eq!(
        config(first).validate().unwrap().fingerprint(),
        config(second).validate().unwrap().fingerprint()
    );
}

#[test]
fn reliable_mode_requires_real_publisher_confirms() {
    for safety in [SafetyMode::Unsafe, SafetyMode::Blind] {
        let mut value = config(reliable());
        value.publisher.safety = safety;
        assert!(value.validate().is_err());
    }
    let mut value = config(reliable());
    value.publisher.confirms = false;
    assert!(value.validate().is_err());
}

#[test]
fn reliable_mode_rejects_consumer_auto_acknowledgements() {
    for (early_ack, no_ack, field) in [
        (true, false, "early_ack"),
        (true, true, "no_ack"),
        (false, true, "no_ack"),
    ] {
        let worker = json!({
            "name": "worker",
            "subscriptions": [{
                "name": "jobs", "broker": "default", "queue": "jobs",
                "weight": 1, "prefetch": 10,
                "early_ack": early_ack, "no_ack": no_ack
            }],
            "scheduler": {"strategy": "weighted_fair"}
        });
        let mut reliable_config = config(reliable());
        reliable_config.workers = vec![serde_json::from_value(worker.clone()).unwrap()];
        let error = reliable_config
            .validate()
            .expect_err("auto-ack must be rejected");
        assert_eq!(
            error.path(),
            format!("workers.worker.subscriptions.jobs.{field}")
        );

        if early_ack {
            for mode in ["ttl", "plugin", "auto"] {
                let mut legacy_config = config(json!({"mode": mode, "buckets": [1, 5]}));
                legacy_config.workers = vec![serde_json::from_value(worker.clone()).unwrap()];
                legacy_config
                    .validate()
                    .expect("legacy best-effort modes remain available");
            }
        }
    }

    let mut reliable_config = config(reliable());
    reliable_config.workers = vec![
        serde_json::from_value(json!({
            "name": "worker", "subscriptions": [{
                "name": "jobs", "broker": "default", "queue": "jobs",
                "weight": 1, "prefetch": 10
            }], "scheduler": {"strategy": "weighted_fair"}
        }))
        .unwrap(),
    ];
    reliable_config
        .validate()
        .expect("manual acknowledgements remain valid");
}

#[test]
fn reliable_buckets_must_fit_the_broker_millisecond_range() {
    let mut valid = reliable();
    valid["buckets"] = json!([4_294_967]);
    assert!(config(valid).validate().is_ok());
    let mut invalid = reliable();
    invalid["buckets"] = json!([4_294_968]);
    assert!(config(invalid).validate().is_err());
}
