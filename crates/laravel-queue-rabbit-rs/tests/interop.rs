//! Cross-stack interop tests against the `RabbitMQ` lab: the wire conventions
//! the PHP driver (`goopil/rabbit-rs-laravel`) and this driver share because
//! both publish and consume through `rabbit-rs-core`.
//!
//! The PHP leg is emulated through the broker's management API with the exact
//! envelope and headers the PHP driver emits; a full PHP round-trip lives in
//! the Laravel package's own Integration suite.

#![cfg(feature = "integration")]

use std::time::Duration;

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

/// Publishes a Laravel-PHP-shaped envelope through the management API, the
/// same default-exchange route and conventions the PHP driver uses.
fn php_style_publish(queue: &str, payload: &str, message_id: &str) {
    let body = serde_json::json!({
        "properties": {
            "content_type": "application/json",
            "message_id": message_id,
            "delivery_mode": 2,
            "headers": { APPLICATION_ATTEMPTS_HEADER: 1 },
        },
        "routing_key": queue,
        "payload": payload,
        "payload_encoding": "string",
    });
    let output = std::process::Command::new("curl")
        .args([
            "-sf",
            "-u",
            "admin:admin_lab",
            "-H",
            "content-type: application/json",
            "-X",
            "POST",
            "http://localhost:15672/api/exchanges/%2Forders-eu/amq.default/publish",
            "-d",
            &body.to_string(),
        ])
        .output()
        .expect("curl must be available in the lab environment");
    assert!(
        output.status.success(),
        "management publish failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = String::from_utf8_lossy(&output.stdout);
    assert!(
        response.contains("\"routed\":true"),
        "the php-style publish must be routed to the queue: {response}"
    );
}

#[tokio::test]
async fn rust_push_carries_the_php_visible_conventions() {
    let queue = unique_queue("rust-push");
    let driver = RabbitRsDriver::connect(settings(&queue).compile().expect("settings compile"));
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
async fn php_style_dispatch_is_consumable_by_rust() {
    let queue = unique_queue("php-dispatch");
    let driver = RabbitRsDriver::connect(settings(&queue).compile().expect("settings compile"));
    // Declare the queue first (declare-on-use) so the management publish is
    // routable, then empty it.
    driver
        .push(&queue, r#"{"warm":true}"#.to_owned(), Duration::ZERO)
        .await
        .expect("declare push");
    assert_eq!(driver.clear(&queue).await.expect("clear"), 1);

    let payload =
        r#"{"displayName":"App\\Jobs\\ShipOrder","job":"App\\Jobs\\ShipOrder","data":{"id":9}}"#;
    php_style_publish(&queue, payload, "018f1c00-0000-7000-8000-000000000009");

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
    assert_eq!(
        job.delete().await.expect("delete"),
        laravel::queue::Reservation::Held
    );
}
