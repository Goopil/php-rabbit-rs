//! Tests for `RabbitRsJob` settlement — ack/release wire mappings and
//! `Reservation::Lost` on stale generations.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::driver;
use laravel::queue::{Driver as _, Reservation, ReservedJob as _};
use rabbit_rs_core::consumer::APPLICATION_ATTEMPTS_HEADER;
use rabbit_rs_core::transport::mock::{MockTransport, TransportOperation};
use rabbit_rs_core::transport::{Delivery, HeaderValue, PublishConfirmation, TransportError};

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
    let (driver, transport) = driver();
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
async fn release_rejects_requeues_for_redelivery() {
    let (_driver, job, transport) = reserved_job().await;

    let reservation = job.release(Duration::ZERO).await.expect("release settles");

    assert_eq!(reservation, Reservation::Held);
    wait_for(&transport, "wire requeue", |operation| {
        matches!(
            operation,
            TransportOperation::Reject {
                delivery_tag: 1,
                requeue: true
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
async fn delayed_release_at_the_attempt_limit_fails_explicitly() {
    let (_driver, job, transport) = reserved_job_with_attempts(20).await;

    // Core caps attempts at 20 by default: a delayed release at attempt 20
    // would republish attempt 21, breach the cap, and settle THIS delivery
    // terminally (ack-and-drop without a dead-letter queue) after the driver
    // already reported `Held`. The driver must refuse up front.
    let error = job
        .release(Duration::from_secs(5))
        .await
        .expect_err("a delayed release at the attempt cap must fail explicitly");

    assert!(
        error.to_string().contains("max attempts"),
        "error must name the attempt cap: {error}"
    );
    assert!(
        !transport.operations().iter().any(|operation| matches!(
            operation,
            TransportOperation::Reject { .. } | TransportOperation::Publish(_)
        )),
        "a refused release must not settle or republish anything: {:?}",
        transport.operations()
    );

    // An immediate release is a requeue and consumes no attempt, so it stays
    // allowed at the cap.
    let reservation = job
        .release(Duration::ZERO)
        .await
        .expect("an immediate release at the cap still settles");
    assert_eq!(reservation, Reservation::Held);
}

#[tokio::test(start_paused = true)]
async fn delayed_release_to_an_unreachable_default_exchange_key_is_refused() {
    let config = laravel_queue_rabbit_rs::RabbitMqSettings {
        routing_key: Some("jobs.key".to_owned()),
        ..common::settings()
    }
    .compile()
    .expect("valid settings");
    let transport = Arc::new(MockTransport::default());
    let driver =
        laravel_queue_rabbit_rs::RabbitRsDriver::connect_with_transport(config, transport.clone());
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, 1)));
    let job = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("a job is available");

    // A queue is implicitly bound to the default exchange under its own name
    // only: the delayed release dead-letters to `jobs.key`, which nothing
    // declares, and core acks THIS delivery once the bucket publication
    // confirms — the retry would drop at expiry under a `Held` report. The
    // driver must refuse up front.
    let error = job
        .release(Duration::from_secs(5))
        .await
        .expect_err("a delayed release to an unreachable key must fail explicitly");

    assert!(
        error.to_string().contains("no reachable destination"),
        "error must name the unreachable destination: {error}"
    );
    assert!(
        !transport.operations().iter().any(|operation| matches!(
            operation,
            TransportOperation::Reject { .. } | TransportOperation::Publish(_)
        )),
        "a refused release must not settle or republish anything: {:?}",
        transport.operations()
    );

    // An immediate release is a requeue on the delivery's own channel; it
    // stays allowed.
    let reservation = job
        .release(Duration::ZERO)
        .await
        .expect("an immediate release still settles");
    assert_eq!(reservation, Reservation::Held);
}

#[tokio::test(start_paused = true)]
async fn delayed_release_refuses_when_the_subscription_name_differs_from_the_queue() {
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
        "queue_type": "quorum",
        "queue_durable": true,
    }))
    .expect("the wire config is valid");
    let transport = Arc::new(MockTransport::default());
    let driver = laravel_queue_rabbit_rs::RabbitRsDriver::connect_with_transport(
        Arc::new(config.validate().expect("the config validates")),
        transport.clone(),
    );
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, 1)));
    let job = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("a job is available");

    // The subscription's queue routes the default exchange under the foreign
    // key `jobs.key`; the guard must resolve the subscription to its queue —
    // not its name — to see it.
    let error = job
        .release(Duration::from_secs(5))
        .await
        .expect_err("a delayed release to an unreachable key must fail explicitly");

    assert!(
        error.to_string().contains("no reachable destination"),
        "error must name the unreachable destination: {error}"
    );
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
