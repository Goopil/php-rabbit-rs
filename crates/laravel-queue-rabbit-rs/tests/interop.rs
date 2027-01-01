//! Cross-stack transport tests against the `RabbitMQ` lab, using both the real
//! PHP queue driver and the Rust driver. They do not promise that either
//! framework can execute the other runtime's job object.

#![cfg(feature = "integration")]

use std::{env, path::Path, process::Command, time::Duration};

use laravel::queue::{Driver as _, ReservedJob as _};
use laravel_queue_rabbit_rs::{RabbitMqSettings, RabbitRsDriver, TlsSettings};
use rabbit_rs_core::client::ClientPool;
use rabbit_rs_core::config::TopologyMode;
use rabbit_rs_core::consumer::APPLICATION_ATTEMPTS_HEADER;
use rabbit_rs_core::transport::{HeaderValue, QueueKind};

/// Lab settings on the orders vhost, Declare mode (driver owns topology).
fn settings(queue: &str) -> RabbitMqSettings {
    RabbitMqSettings {
        hosts: vec![("localhost".to_owned(), 5672)],
        vhost: "/orders-eu".to_owned(),
        username: "rabbit_rs".to_owned(),
        password: "rabbit_rs_lab".to_owned(),
        queue: queue.to_owned(),
        exchange: None,
        routing_key: None,
        prefetch: 10,
        confirm_timeout: Duration::from_secs(10),
        topology: TopologyMode::Declare,
        queue_kind: QueueKind::Quorum,
        tls: None::<TlsSettings>,
    }
}

fn unique_queue(label: &str) -> String {
    format!(
        "rabbit-rs-it-laravel-interop-{label}-{}",
        std::process::id()
    )
}

fn php_bridge_enabled() -> bool {
    env::var_os("RABBIT_RS_PHP_BIN").is_some() && env::var_os("RABBIT_RS_PHP_EXTENSION").is_some()
}

/// Runs a focused Pest test against the real PHP driver when the integration
/// script provides its built extension and Composer dependencies.
fn run_php_driver(direction: &str, queue: &str, payload: &str) -> bool {
    let (Ok(php), Ok(extension)) = (
        env::var("RABBIT_RS_PHP_BIN"),
        env::var("RABBIT_RS_PHP_EXTENSION"),
    ) else {
        eprintln!("skipping PHP interop leg: integration script did not provide PHP");
        return false;
    };
    let package = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/laravel-queue");
    let extension_argument = format!("extension={extension}");
    let output = Command::new(php)
        .args([
            "-d",
            &extension_argument,
            "vendor/bin/pest",
            "tests/Integration/InteropTest.php",
        ])
        .env("RABBIT_RS_INTEROP_DIRECTION", direction)
        .env("RABBIT_RS_INTEROP_QUEUE", queue)
        .env("RABBIT_RS_INTEROP_PAYLOAD", payload)
        .current_dir(package)
        .output()
        .expect("PHP must run for the integration interop leg");
    assert!(
        output.status.success(),
        "PHP driver interop ({direction}) failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[tokio::test]
async fn rust_push_carries_the_php_visible_conventions() {
    let queue = unique_queue("rust-push");
    let driver = RabbitRsDriver::connect(settings(&queue).compile().expect("settings compile"))
        .expect("the driver settings require Safe mode without a core attempt cap");
    let _ = driver.clear(&queue).await;

    let payload =
        r#"{"displayName":"App\\Jobs\\ShipOrder","job":"App\\Jobs\\ShipOrder","data":{"id":7}}"#;
    driver
        .push(&queue, payload.to_owned(), Duration::ZERO)
        .await
        .expect("push");

    // Consume raw with a core pool to inspect the wire-level envelope the
    // PHP worker would receive.
    let pool = ClientPool::production(settings(&queue).compile().expect("settings compile"));
    let consumer = pool.consumer(&queue).await.expect("raw consumer");
    let delivery = tokio::time::timeout(Duration::from_secs(15), consumer.next())
        .await
        .expect("delivery within timeout")
        .expect("delivery");

    assert_eq!(delivery.payload.as_ref(), payload.as_bytes());
    let message_id = delivery.id.as_str();
    assert!(
        uuid::Uuid::parse_str(message_id).is_ok(),
        "message_id must be a UUID: {message_id}"
    );
    assert_eq!(delivery.attempts, 1, "attempts start at 1");
    assert_eq!(
        delivery.headers.get(APPLICATION_ATTEMPTS_HEADER),
        Some(&HeaderValue::Integer(1)),
        "attempts ride the shared header name"
    );
    let _ = delivery.try_ack();
    pool.close().await.expect("close");
}

#[tokio::test]
async fn real_php_driver_publish_is_consumable_by_rust() {
    let queue = unique_queue("php-dispatch");
    let payload =
        r#"{"displayName":"App\\Jobs\\ShipOrder","job":"App\\Jobs\\ShipOrder","data":{"id":9}}"#;
    if !run_php_driver("publish", &queue, payload) {
        return;
    }
    let driver = RabbitRsDriver::connect(settings(&queue).compile().expect("settings compile"))
        .expect("the driver settings require Safe mode without a core attempt cap");

    let job = tokio::time::timeout(
        Duration::from_secs(15),
        driver.reserve(std::slice::from_ref(&queue)),
    )
    .await
    .expect("reserve within timeout")
    .expect("reserve succeeds")
    .expect("php-shaped job is consumable");
    assert_eq!(job.payload(), payload);
    assert_eq!(job.queue(), queue);
    assert_eq!(job.attempts(), 1);
    assert_ne!(job.message_id(), "");
    assert_eq!(
        job.delete().await.expect("delete"),
        laravel::queue::Reservation::Held
    );
}

#[tokio::test]
async fn real_php_driver_consumes_rust_publication() {
    if !php_bridge_enabled() {
        eprintln!("skipping PHP interop leg: integration script did not provide PHP");
        return;
    }
    let queue = unique_queue("rust-dispatch");
    let payload =
        r#"{"displayName":"App\\Jobs\\ShipOrder","job":"App\\Jobs\\ShipOrder","data":{"id":11}}"#;
    let driver = RabbitRsDriver::connect(settings(&queue).compile().expect("settings compile"))
        .expect("the driver settings require Safe mode without a core attempt cap");
    driver
        .push(&queue, payload.to_owned(), Duration::ZERO)
        .await
        .expect("Rust publish confirmed");

    run_php_driver("consume", &queue, payload);
    driver.close().await;
}
