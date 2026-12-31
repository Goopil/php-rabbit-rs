//! Tests for `Driver::reserve` — push consumption, long-poll, poison payload.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::driver;
use laravel::queue::{Driver as _, ReservedJob as _};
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
    let (driver, transport) = driver().await;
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
}

#[tokio::test(start_paused = true)]
async fn reserve_long_polls_without_busy_loop() {
    let (driver, transport) = driver().await;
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
async fn reserve_rejects_non_utf8_payload_and_fails() {
    let (driver, transport) = driver().await;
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
}

#[tokio::test(start_paused = true)]
async fn reserve_errors_when_consumer_closed() {
    let (driver, _transport) = driver().await;
    driver.close().await;

    let error = driver
        .reserve(&["jobs".to_owned()])
        .await
        .expect_err("a closed pool must fail the reserve");
    assert_ne!(error.to_string(), "");
}
