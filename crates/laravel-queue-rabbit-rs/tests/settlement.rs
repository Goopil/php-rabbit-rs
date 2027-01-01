//! Tests for `RabbitRsJob` settlement — ack/release wire mappings and
//! `Reservation::Lost` on stale generations.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use laravel::queue::{Driver as _, Reservation, ReservedJob as _};
use laravel_queue_rabbit_rs::{RabbitMqSettings, RabbitRsDriver};
use rabbit_rs_core::consumer::APPLICATION_ATTEMPTS_HEADER;
use rabbit_rs_core::publisher::Destination;
use rabbit_rs_core::topology::delay::TtlBucketPlan;
use rabbit_rs_core::transport::mock::{MockTransport, TransportOperation};
use rabbit_rs_core::transport::{
    Delivery, HeaderValue, PublishConfirmation, QueueKind, TransportError,
};

fn scripted_delivery(tag: u64, attempts: i64) -> Delivery {
    Delivery {
        delivery_tag: tag,
        exchange: String::new(),
        routing_key: "jobs".to_owned(),
        redelivered: false,
        message_id: Some(format!("m-{tag}")),
        correlation_id: None,
        headers: Arc::new(BTreeMap::from([(
            APPLICATION_ATTEMPTS_HEADER.to_owned(),
            HeaderValue::Integer(attempts),
        )])),
        payload: Bytes::from_static(br#"{"job":"App\Job"}"#),
    }
}

async fn reserved_job() -> (
    laravel_queue_rabbit_rs::RabbitRsDriver,
    laravel_queue_rabbit_rs::RabbitRsJob,
    Arc<rabbit_rs_core::transport::mock::MockTransport>,
) {
    reserved_job_with_attempts(1).await
}

async fn reserved_job_with_attempts(
    attempts: i64,
) -> (
    laravel_queue_rabbit_rs::RabbitRsDriver,
    laravel_queue_rabbit_rs::RabbitRsJob,
    Arc<rabbit_rs_core::transport::mock::MockTransport>,
) {
    reserved_job_with_attempts_and_kind(attempts, QueueKind::Quorum).await
}

async fn reserved_job_with_attempts_and_kind(
    attempts: i64,
    queue_kind: QueueKind,
) -> (
    laravel_queue_rabbit_rs::RabbitRsDriver,
    laravel_queue_rabbit_rs::RabbitRsJob,
    Arc<rabbit_rs_core::transport::mock::MockTransport>,
) {
    let settings = RabbitMqSettings {
        queue_kind,
        ..common::settings()
    };
    let config = settings.compile().expect("valid settings");
    let transport = Arc::new(MockTransport::default());
    let driver = RabbitRsDriver::connect_with_transport(config, transport.clone())
        .expect("settings disable the core retry cap");
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, attempts)));
    let job = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("a job is available");
    (driver, job, transport)
}

/// Waits (paused clock) until the transport records a matching operation.
async fn wait_for(
    transport: &MockTransport,
    what: &str,
    predicate: impl Fn(&TransportOperation) -> bool,
) {
    for _ in 0..100 {
        if transport.operations().iter().any(&predicate) {
            return;
        }
        tokio::time::advance(Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
    }
    panic!("{what} never observed: {:?}", transport.operations());
}

#[tokio::test(start_paused = true)]
async fn delete_acks_and_reports_held() {
    let (_driver, job, transport) = reserved_job().await;

    let reservation = job.delete().await.expect("delete settles");

    assert_eq!(reservation, Reservation::Held);
    wait_for(&transport, "wire ack", |operation| {
        matches!(
            operation,
            TransportOperation::Ack {
                delivery_tag: 1,
                ..
            }
        )
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn release_beyond_largest_bucket_fails_explicitly() {
    let (_driver, job, transport) = reserved_job().await;

    // Default buckets are 1s, 5s, 30s, 2min. Core's delayed release cannot
    // honor a 10-minute delay: it would ack-and-drop the job (silent loss).
    // The driver must refuse before anything reaches the wire.
    let error = job
        .release(Duration::from_secs(600))
        .await
        .expect_err("a release beyond the largest bucket must fail explicitly");

    assert!(
        error.to_string().contains("bucket"),
        "error must name the delay problem: {error}"
    );
    assert!(
        !transport.operations().iter().any(|operation| matches!(
            operation,
            TransportOperation::Reject { .. } | TransportOperation::Publish(_)
        )),
        "a refused release must not settle or republish anything: {:?}",
        transport.operations()
    );
}

#[tokio::test(start_paused = true)]
async fn release_at_old_core_default_attempt_cap_is_forwarded_to_laravel() {
    let (_driver, job, transport) = reserved_job_with_attempts(20).await;
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let reservation = job
        .release(Duration::ZERO)
        .await
        .expect("Laravel controls retries even above the former core default cap");
    assert_eq!(reservation, Reservation::Held);
    wait_for(&transport, "retry publish beyond old cap", |operation| {
        matches!(operation, TransportOperation::Publish(_))
    })
    .await;
    let request = transport
        .operations()
        .into_iter()
        .find_map(|operation| match operation {
            TransportOperation::Publish(request) => Some(request),
            _ => None,
        });
    assert_eq!(
        request
            .expect("retry is republished")
            .properties
            .headers
            .get(APPLICATION_ATTEMPTS_HEADER),
        Some(&HeaderValue::Integer(21))
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_release_targets_the_source_queue_not_a_foreign_default_route() {
    let config = laravel_queue_rabbit_rs::RabbitMqSettings {
        routing_key: Some("jobs.key".to_owned()),
        ..common::settings()
    }
    .compile()
    .expect("valid settings");
    let transport = Arc::new(MockTransport::default());
    let driver = laravel_queue_rabbit_rs::RabbitRsDriver::connect_with_transport(
        config.clone(),
        transport.clone(),
    )
    .expect("settings disable the core retry cap");
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, 1)));
    let job = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("a job is available");

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let reservation = job
        .release(Duration::from_secs(5))
        .await
        .expect("retry to the source queue is confirmed");
    assert_eq!(reservation, Reservation::Held);

    let expected_bucket = TtlBucketPlan::compile(config.delay())
        .expect("TTL plan")
        .queue_for(&Destination::new("", "jobs"), Duration::from_secs(5))
        .expect("source queue retry bucket")
        .name;
    assert!(transport.operations().iter().any(|operation| matches!(
        operation,
        TransportOperation::Publish(request) if request.routing_key.as_ref() == expected_bucket
    )));
}

#[tokio::test(start_paused = true)]
async fn delayed_release_uses_the_queue_when_subscription_name_differs() {
    // `Delivery.subscription` carries the subscription's config name, not the
    // queue. The settings path names them alike; a direct `ValidatedConfig`
    // may not, and the route table is keyed by queue. Pin the reachability
    // guard against that split before it silently stops firing.
    let config: rabbit_rs_core::config::Config = serde_json::from_value(serde_json::json!({
        "brokers": [{
            "name": "default",
            "hosts": [{"host": "localhost", "port": 5672}],
            "vhost": "test-vhost",
            "credentials": {"username": "guest", "password": "s3cret"},
            "tls": {},
            "heartbeat": 60,
        }],
        "workers": [{
            "name": "jobs",
            "subscriptions": [{
                "name": "worker-jobs",
                "broker": "default",
                "queue": "jobs",
                "weight": 1,
                "prefetch": 10,
            }],
            "scheduler": {"strategy": "weighted_fair"},
        }],
        "topology_mode": "declare",
        "routes": {"jobs": {"broker": "default", "exchange": "", "routing_key": "jobs.key"}},
        "delay": {"mode": "ttl"},
        "publisher": {"safety": "safe", "confirm_timeout": 5000},
        "consumer": {"max_attempts": null},
        "queue_type": "quorum",
        "queue_durable": true,
    }))
    .expect("the wire config is valid");
    let config = Arc::new(config.validate().expect("the config validates"));
    let expected_bucket = TtlBucketPlan::compile(config.delay())
        .expect("TTL plan")
        .queue_for(&Destination::new("", "jobs"), Duration::from_secs(5))
        .expect("source queue retry bucket")
        .name;
    let transport = Arc::new(MockTransport::default());
    let driver =
        laravel_queue_rabbit_rs::RabbitRsDriver::connect_with_transport(config, transport.clone())
            .expect("direct driver config disables the core retry cap");
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, 1)));
    let job = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("a job is available");

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let reservation = job
        .release(Duration::from_secs(5))
        .await
        .expect("retry to the source queue is confirmed");
    assert_eq!(reservation, Reservation::Held);
    assert!(transport.operations().iter().any(|operation| matches!(
        operation,
        TransportOperation::Publish(request) if request.routing_key.as_ref() == expected_bucket
    )));
}

#[tokio::test(start_paused = true)]
async fn external_topology_rejects_delayed_release_without_settling_the_job() {
    let settings = RabbitMqSettings {
        topology: rabbit_rs_core::config::TopologyMode::External,
        ..common::settings()
    };
    let config = settings.compile().expect("valid external settings");
    let transport = Arc::new(MockTransport::default());
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, 1)));
    let driver = RabbitRsDriver::connect_with_transport(config, transport.clone())
        .expect("external topology still supports immediate work");
    let job = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("job available");

    let error = job
        .release(Duration::from_secs(1))
        .await
        .expect_err("delayed release requires declared TTL topology");
    assert!(error.to_string().contains("Declare"));
    assert!(
        !transport
            .operations()
            .iter()
            .any(|operation| matches!(operation, TransportOperation::Publish(_)))
    );

    assert_eq!(
        job.delete().await.expect("job remains settleable"),
        Reservation::Held
    );
}

#[tokio::test(start_paused = true)]
async fn driver_clear_purges_retry_buckets_and_counts_only_the_main_queue() {
    let (driver, job, transport) = reserved_job().await;
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    job.release(Duration::from_secs(5))
        .await
        .expect("retry is confirmed");
    let retry_bucket = transport
        .operations()
        .into_iter()
        .find_map(|operation| match operation {
            TransportOperation::Publish(request) => Some(request.routing_key.to_string()),
            _ => None,
        })
        .expect("retry bucket was published");
    transport.push_queue_size(Ok(7));

    let count = driver.clear("jobs").await.expect("clear main and buckets");

    assert_eq!(count, 7, "returned count is the pre-purge main queue depth");
    let purged: Vec<String> = transport
        .operations()
        .into_iter()
        .filter_map(|operation| match operation {
            TransportOperation::PurgeQueue { queue } => Some(queue),
            _ => None,
        })
        .collect();
    assert!(purged.contains(&"jobs".to_owned()));
    assert!(purged.contains(&retry_bucket));
}

#[tokio::test(start_paused = true)]
async fn driver_clear_uses_the_subscription_broker_not_a_homonymous_route() {
    let config: rabbit_rs_core::config::Config = serde_json::from_value(serde_json::json!({
        "brokers": [
            {
                "name": "primary",
                "hosts": [{"host": "primary.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "guest"},
                "tls": {},
                "heartbeat": 60,
            },
            {
                "name": "secondary",
                "hosts": [{"host": "secondary.local", "port": 5672}],
                "vhost": "/",
                "credentials": {"username": "guest", "password": "guest"},
                "tls": {},
                "heartbeat": 60,
            },
        ],
        "workers": [{
            "name": "main",
            "subscriptions": [{
                "name": "jobs",
                "broker": "primary",
                "queue": "jobs",
                "weight": 1,
                "prefetch": 10,
            }],
            "scheduler": {"strategy": "weighted_fair"},
        }],
        "topology_mode": "declare",
        "routes": {"jobs": {
            "broker": "secondary",
            "exchange": "foreign.events",
            "routing_key": "shared",
        }},
        "delay": {"mode": "ttl"},
        "publisher": {"safety": "safe", "confirms": true},
        "consumer": {"max_attempts": null},
        "queue_type": "quorum",
        "queue_durable": true,
    }))
    .expect("direct config deserializes");
    let config = Arc::new(config.validate().expect("direct config validates"));
    let transport = Arc::new(MockTransport::default());
    let driver = RabbitRsDriver::connect_with_transport(config, transport.clone())
        .expect("safe driver config");
    transport.push_queue_size(Ok(4));

    assert_eq!(driver.clear("jobs").await.expect("clear source queue"), 4);
    let connected_brokers: Vec<String> = transport
        .operations()
        .into_iter()
        .filter_map(|operation| match operation {
            TransportOperation::Connect { broker } => Some(broker),
            _ => None,
        })
        .collect();
    assert_eq!(connected_brokers, ["primary"]);
}

#[tokio::test(start_paused = true)]
async fn release_within_buckets_uses_delayed_release() {
    let (driver, job, transport) = reserved_job().await;
    drop(driver);

    // The delayed republish is a confirmed publish; script the confirmation.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let reservation = job
        .release(Duration::from_secs(2))
        .await
        .expect("release settles");

    assert_eq!(reservation, Reservation::Held);
    wait_for(&transport, "delayed republish", |operation| {
        matches!(operation, TransportOperation::Publish(_))
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn immediate_release_republishes_with_incremented_attempts_and_same_id() {
    let (_driver, job, transport) = reserved_job_with_attempts(1).await;
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let reservation = job
        .release(Duration::ZERO)
        .await
        .expect("immediate retry publication is confirmed");

    assert_eq!(reservation, Reservation::Held);
    wait_for(&transport, "immediate retry publish", |operation| {
        matches!(operation, TransportOperation::Publish(_))
    })
    .await;
    let request = transport
        .operations()
        .into_iter()
        .find_map(|operation| match operation {
            TransportOperation::Publish(request) => Some(request),
            _ => None,
        });
    let request = request.expect("the immediate retry is republished");
    assert_eq!(request.properties.message_id.as_deref(), Some("m-1"));
    assert_eq!(
        request.properties.headers.get(APPLICATION_ATTEMPTS_HEADER),
        Some(&HeaderValue::Integer(2))
    );
    assert_eq!(request.properties.delay_ms, None);
    assert!(transport.operations().iter().any(|operation| matches!(
        operation,
        TransportOperation::Ack {
            delivery_tag: 1,
            ..
        }
    )));
    assert!(!transport.operations().iter().any(|operation| matches!(
        operation,
        TransportOperation::Reject {
            delivery_tag: 1,
            requeue: true,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn repeated_immediate_releases_increment_attempts_on_classic_and_quorum() {
    for queue_kind in [QueueKind::Classic, QueueKind::Quorum] {
        let (driver, first, transport) = reserved_job_with_attempts_and_kind(1, queue_kind).await;
        transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
        assert_eq!(
            first.release(Duration::ZERO).await.expect("first release"),
            Reservation::Held
        );

        transport.push_delivery(Ok(scripted_delivery(2, 2)));
        let second = driver
            .reserve(&["jobs".to_owned()])
            .await
            .expect("second reserve")
            .expect("second delivery");
        transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
        assert_eq!(
            second
                .release(Duration::ZERO)
                .await
                .expect("second release"),
            Reservation::Held
        );

        let attempts: Vec<i64> = transport
            .operations()
            .into_iter()
            .filter_map(|operation| match operation {
                TransportOperation::Publish(request) => {
                    match request.properties.headers.get(APPLICATION_ATTEMPTS_HEADER) {
                        Some(HeaderValue::Integer(attempts)) => Some(*attempts),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect();
        assert_eq!(attempts, [2, 3], "queue kind: {queue_kind:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn confirmed_retry_followed_by_failed_ack_exposes_duplicate_window() {
    let (_driver, job, transport) = reserved_job().await;
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_consumer_result(Err(TransportError::connection("ack failed")));

    let reservation = job.release(Duration::ZERO).await;

    assert_eq!(
        reservation.expect("settlement reports lost ownership"),
        Reservation::Lost
    );
    let operations = transport.operations();
    let publish_index = operations
        .iter()
        .position(|operation| matches!(operation, TransportOperation::Publish(_)))
        .expect("confirmed retry publication was attempted");
    let ack_index = operations
        .iter()
        .position(|operation| {
            matches!(
                operation,
                TransportOperation::Ack {
                    delivery_tag: 1,
                    ..
                }
            )
        })
        .expect("original ACK was attempted after the publication");
    assert!(publish_index < ack_index);
    let retry = operations.iter().find_map(|operation| match operation {
        TransportOperation::Publish(request) => Some(request),
        _ => None,
    });
    assert_eq!(
        retry.and_then(|request| request.properties.message_id.as_deref()),
        Some("m-1")
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_release_does_not_report_success_when_publish_confirmation_fails() {
    let (_driver, job, transport) = reserved_job().await;
    transport.push_confirmation(Err(TransportError::connection(
        "publisher confirmation failed",
    )));

    let result = job.release(Duration::from_secs(2)).await;

    assert_ne!(
        result.as_ref().ok(),
        Some(&Reservation::Held),
        "a failed retry publication must not be reported as a successful release"
    );
    wait_for(&transport, "retry publish", |operation| {
        matches!(operation, TransportOperation::Publish(_))
    })
    .await;
    assert!(
        !transport.operations().iter().any(|operation| matches!(
            operation,
            TransportOperation::Ack {
                delivery_tag: 1,
                ..
            }
        )),
        "the original must not be acked after its retry publication fails"
    );
    wait_for(&transport, "consumer channel close", |operation| {
        matches!(operation, TransportOperation::CloseChannel)
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn delete_reports_lost_when_wire_ack_fails() {
    let (_driver, job, transport) = reserved_job().await;
    transport.push_consumer_result(Err(TransportError::connection("ack failed")));

    let reservation = job.delete().await.expect("delete result is observable");

    assert_eq!(reservation, Reservation::Lost);
    wait_for(&transport, "wire ack", |operation| {
        matches!(
            operation,
            TransportOperation::Ack {
                delivery_tag: 1,
                ..
            }
        )
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn stale_delivery_reports_lost() {
    let (driver, job, _transport) = reserved_job().await;
    driver
        .simulate_connection_loss(TransportError::connection("socket reset"))
        .await
        .expect("loss reported");

    // Recovery runs on the paused clock: advance until the old generation's
    // set is closed (the coordinator closes it when the new one spawns).
    let mut lost = false;
    for _ in 0..100 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        if matches!(job.renew().await, Ok(Reservation::Lost)) {
            lost = true;
            break;
        }
    }
    assert!(lost, "renew must report Lost once the generation is stale");

    let reservation = job.delete().await.expect("delete still settles");
    assert_eq!(reservation, Reservation::Lost);
}

#[tokio::test(start_paused = true)]
async fn renew_holds_while_consumer_alive_and_lost_after_close() {
    let (driver, job, _transport) = reserved_job().await;

    let reservation = job.renew().await.expect("renew resolves");
    assert_eq!(reservation, Reservation::Held);

    driver.close().await;
    let mut lost = false;
    for _ in 0..50 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        if matches!(job.renew().await, Ok(Reservation::Lost)) {
            lost = true;
            break;
        }
    }
    assert!(lost, "renew must report Lost after the pool closes");
}
