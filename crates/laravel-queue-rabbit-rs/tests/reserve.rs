//! Tests for `Driver::reserve` — push consumption, long-poll, poison payload.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::driver;
use laravel::queue::{Driver as _, ReservedJob as _};
use laravel_queue_rabbit_rs::RabbitRsDriver;
use rabbit_rs_core::consumer::APPLICATION_ATTEMPTS_HEADER;
use rabbit_rs_core::transport::mock::TransportOperation;
use rabbit_rs_core::transport::{Delivery, HeaderValue};

fn scripted_delivery(tag: u64, payload: &'static [u8], attempts: i64) -> Delivery {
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
        payload: Bytes::from_static(payload),
    }
}

#[tokio::test(start_paused = true)]
async fn reserve_returns_job_from_mock_delivery() {
    let (driver, transport) = driver();
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, br#"{"job":"App\\Job"}"#, 3)));

    let job = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("a job is available");

    assert_eq!(job.queue(), "jobs");
    assert_eq!(job.payload(), r#"{"job":"App\\Job"}"#);
    assert_eq!(job.attempts(), 3);
    assert_eq!(job.message_id(), "m-1");
}

#[tokio::test(start_paused = true)]
async fn reserve_rejects_queues_the_connection_does_not_consume() {
    let (driver, _transport) = driver();

    let error = driver
        .reserve(&["other-queue".to_owned()])
        .await
        .expect_err("reserve must refuse queues outside the connection's subscriptions");

    assert!(
        error.to_string().contains("other-queue"),
        "error must name the offending queue: {error}"
    );
}

#[tokio::test(start_paused = true)]
async fn reserve_long_polls_without_busy_loop() {
    let (driver, transport) = driver();
    transport.keep_delivery_stream_open();

    let handle = tokio::spawn(async move {
        driver
            .reserve(&["jobs".to_owned()])
            .await
            .expect("reserve succeeds")
            .expect("a job is available")
    });

    // Ten virtual minutes with no delivery: the consumer must stay subscribed
    // exactly once — no re-subscribe storm while the long poll is parked.
    for _ in 0..600 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    let opens = transport
        .operations()
        .iter()
        .filter(|operation| matches!(operation, TransportOperation::OpenConsumer))
        .count();
    assert_eq!(opens, 1, "long poll must not re-open consumers");

    transport.push_delivery(Ok(scripted_delivery(1, br#"{"x":1}"#, 1)));
    let job = handle.await.expect("reserve task completes");
    assert_eq!(job.payload(), r#"{"x":1}"#);
}

#[tokio::test(start_paused = true)]
async fn reserve_suspends_on_non_utf8_payload_and_leaves_it_for_redelivery() {
    let (driver, transport) = driver();
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, b"\xff\xfe invalid utf8", 1)));

    let error = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect_err("a non-UTF-8 payload cannot be a Laravel job");

    assert!(
        error.to_string().to_lowercase().contains("utf-8"),
        "error must name the payload problem: {error}"
    );
    assert!(
        transport
            .operations()
            .iter()
            .any(|operation| matches!(operation, TransportOperation::CloseChannel))
    );
    assert!(
        !transport.operations().iter().any(|operation| matches!(
            operation,
            TransportOperation::Reject { requeue: false, .. }
        ))
    );

    let open_consumers = transport
        .operations()
        .iter()
        .filter(|operation| matches!(operation, TransportOperation::OpenConsumer))
        .count();
    let suspended = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect_err("repeated reserve stays suspended instead of hot-looping");
    assert!(suspended.to_string().contains("suspended"));
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|operation| matches!(operation, TransportOperation::OpenConsumer))
            .count(),
        open_consumers,
        "suspended reserves do not reacquire the source"
    );
}

#[tokio::test(start_paused = true)]
async fn reserve_errors_when_consumer_closed() {
    let (driver, _transport) = driver();
    driver.close().await;

    let error = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect_err("a closed pool must fail the reserve");
    assert_ne!(error.to_string(), "");
}

#[tokio::test(start_paused = true)]
async fn abandoned_reserve_leaves_no_stranded_job() {
    let (driver, transport) = driver();
    transport.keep_delivery_stream_open();

    // The framework drops a pending reserve when the worker stops. The
    // abandoned poll must not poison the consumer state: the next reserve
    // still receives deliveries.
    let driver = std::sync::Arc::new(driver);
    let task_driver = std::sync::Arc::clone(&driver);
    let handle = tokio::spawn(async move { task_driver.reserve(&["jobs".to_owned()]).await });
    for _ in 0..10 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }
    handle.abort();
    let _ = handle.await;

    transport.push_delivery(Ok(scripted_delivery(1, br#"{"after":"stop"}"#, 1)));
    let job = tokio::time::timeout(
        Duration::from_secs(30),
        driver.reserve(&["jobs".to_owned()]),
    )
    .await
    .expect("reserve resolves after an abandoned poll")
    .expect("reserve succeeds")
    .expect("the delivery is not stranded");
    assert_eq!(job.payload(), r#"{"after":"stop"}"#);
}

#[tokio::test(start_paused = true)]
async fn reserve_reopens_after_a_recovery_generation_change() {
    let (driver, transport) = driver();
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, br#"{"n":1}"#, 1)));

    let first = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect("first reserve succeeds")
        .expect("a job is available");
    assert_eq!(first.payload(), r#"{"n":1}"#);
    drop(first);

    // The broker connection dies and recovery spawns a new generation; the
    // cached consumer's set is closed by the coordinator. Give the recovery
    // clock a few ticks, then let the bounded reserve do the waiting.
    driver
        .simulate_connection_loss(rabbit_rs_core::transport::TransportError::connection(
            "socket reset",
        ))
        .await
        .expect("loss reported");
    for _ in 0..20 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }

    // A delivery arrives on the new generation; the second reserve must
    // re-open the consumer instead of failing on the closed one.
    transport.push_delivery(Ok(scripted_delivery(2, br#"{"n":2}"#, 1)));
    let second = tokio::time::timeout(
        Duration::from_secs(30),
        driver.reserve(&["jobs".to_owned()]),
    )
    .await
    .expect("reserve resolves after recovery")
    .expect("second reserve succeeds")
    .expect("a job is available");
    assert_eq!(second.payload(), r#"{"n":2}"#);
}

#[tokio::test(start_paused = true)]
async fn renew_loses_only_when_the_delivery_source_is_replaced() {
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
            "subscriptions": [
                {"name": "jobs", "broker": "primary", "queue": "jobs", "weight": 1, "prefetch": 10},
                {"name": "billing", "broker": "secondary", "queue": "billing", "weight": 1, "prefetch": 10},
            ],
            "scheduler": {"strategy": "weighted_fair"},
        }],
        "topology_mode": "external",
        "routes": {},
        "delay": {"mode": "ttl"},
        "publisher": {"safety": "safe", "confirms": true},
        "consumer": {"max_attempts": null},
        "queue_type": "quorum",
        "queue_durable": true,
    }))
    .expect("multi-broker config deserializes");
    let config = Arc::new(config.validate().expect("multi-broker config validates"));
    let transport = Arc::new(rabbit_rs_core::transport::mock::MockTransport::default());
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1, br#"{"n":1}"#, 1)));
    let driver = RabbitRsDriver::connect_with_transport(config, transport.clone())
        .expect("safe multi-broker config");
    let job = driver
        .reserve(&["jobs".to_owned(), "billing".to_owned()])
        .await
        .expect("reserve succeeds")
        .expect("a job is available");
    assert_eq!(
        job.renew().await.expect("current source"),
        laravel::queue::Reservation::Held
    );
    let broker = if job.queue() == "jobs" {
        "primary"
    } else {
        "secondary"
    };

    driver
        .simulate_connection_loss_for_broker(
            broker,
            rabbit_rs_core::transport::TransportError::connection("source replaced"),
        )
        .await
        .expect("source loss reported");
    for _ in 0..20 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }

    assert_eq!(
        job.renew().await.expect("stale source is lost"),
        laravel::queue::Reservation::Lost
    );
}
