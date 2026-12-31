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
use rabbit_rs_core::transport::{Delivery, HeaderValue, TransportError};

fn scripted_delivery(tag: u64) -> Delivery {
    Delivery {
        delivery_tag: tag,
        exchange: String::new(),
        routing_key: "jobs".to_owned(),
        redelivered: false,
        message_id: Some(format!("m-{tag}")),
        correlation_id: None,
        headers: Arc::new(BTreeMap::from([(
            APPLICATION_ATTEMPTS_HEADER.to_owned(),
            HeaderValue::Integer(1),
        )])),
        payload: Bytes::from_static(br#"{"job":"App\Job"}"#),
    }
}

async fn reserved_job() -> (
    laravel_queue_rabbit_rs::RabbitRsDriver,
    laravel_queue_rabbit_rs::RabbitRsJob,
    Arc<rabbit_rs_core::transport::mock::MockTransport>,
) {
    let (driver, transport) = driver().await;
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(scripted_delivery(1)));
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
        if transport
            .operations()
            .iter()
            .any(|operation| predicate(operation))
        {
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
                multiple: false
            }
        )
    });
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
    });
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
