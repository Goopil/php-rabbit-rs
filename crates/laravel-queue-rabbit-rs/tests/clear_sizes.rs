//! Tests for `Driver::clear` and `Driver::sizes` — purge counts and depth.

mod common;

use common::driver;
use laravel::queue::Driver as _;
use rabbit_rs_core::transport::mock::TransportOperation;

#[tokio::test(start_paused = true)]
async fn clear_purges_and_returns_count() {
    let (driver, transport) = driver().await;
    transport.push_queue_size(Ok(7));

    let count = driver.clear("jobs").await.expect("clear succeeds");

    assert_eq!(count, 7, "clear returns the pre-purge depth");
    assert!(
        transport
            .operations()
            .iter()
            .any(|operation| matches!(operation, TransportOperation::PurgeQueue { queue } if queue == "jobs")),
        "clear must purge on the wire: {:?}",
        transport.operations()
    );
}

#[tokio::test(start_paused = true)]
async fn sizes_reports_depth() {
    let (driver, transport) = driver().await;
    transport.push_queue_size(Ok(7));

    let sizes = driver
        .sizes("jobs")
        .await
        .expect("sizes read")
        .expect("the driver reports sizes");

    assert_eq!(sizes.pending, 7);
    assert!(sizes.approximate, "an AMQP depth is an estimate");
}

#[tokio::test(start_paused = true)]
async fn sizes_of_unknown_queue_errors() {
    let (driver, _transport) = driver().await;

    let error = driver
        .sizes("unknown")
        .await
        .expect_err("a queue outside this connection's routes cannot be read");

    assert!(
        error.to_string().contains("unknown"),
        "error must name the queue problem: {error}"
    );
}
