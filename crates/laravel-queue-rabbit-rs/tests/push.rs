//! Tests for `Driver::push` — confirms, wire conventions, TTL delay routing.

mod common;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::{driver, find_publish};
use laravel::queue::Driver as _;
use laravel_queue_rabbit_rs::{RabbitMqSettings, RabbitRsDriver};
use rabbit_rs_core::config::TopologyMode;
use rabbit_rs_core::consumer::APPLICATION_ATTEMPTS_HEADER;
use rabbit_rs_core::transport::mock::{MockTransport, TransportOperation};
use rabbit_rs_core::transport::{HeaderValue, PublishConfirmation, QueueSpec};

#[tokio::test(start_paused = true)]
async fn push_publishes_payload_with_confirms() {
    let (driver, transport) = driver();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    driver
        .push("jobs", r#"{"job":"App\\Job"}"#.to_owned(), Duration::ZERO)
        .await
        .expect("push confirmed");

    let publish = find_publish(&transport);
    assert_eq!(publish.exchange.as_ref(), "");
    assert_eq!(publish.routing_key.as_ref(), "jobs");
    assert_eq!(
        publish.payload,
        Bytes::from_static(br#"{"job":"App\\Job"}"#)
    );
    assert_eq!(
        publish.properties.content_type.as_deref(),
        Some("application/json")
    );
    assert!(
        publish.properties.message_id.is_some(),
        "every push carries a message_id"
    );
    assert_eq!(
        publish.properties.headers.get(APPLICATION_ATTEMPTS_HEADER),
        Some(&HeaderValue::Integer(1)),
        "first push starts the attempts count"
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_push_to_an_unconfigured_queue_is_refused() {
    let (driver, transport) = driver();

    let error = driver
        .push("undeclared", "{}".to_owned(), Duration::from_secs(5))
        .await
        .expect_err("a delayed push to an unconfigured queue must be refused");

    assert!(
        error.to_string().contains("undeclared"),
        "error must name the queue: {error}"
    );
    assert!(
        transport.operations().is_empty(),
        "a refused delayed push must not reach the transport: {:?}",
        transport.operations()
    );
}

#[tokio::test(start_paused = true)]
async fn immediate_push_to_an_unconfigured_queue_still_publishes() {
    let (driver, transport) = driver();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    driver
        .push("undeclared", "{}".to_owned(), Duration::ZERO)
        .await
        .expect("an immediate push rides the default exchange like core's empty-routes rule");

    let publish = find_publish(&transport);
    assert_eq!(publish.exchange.as_ref(), "");
    assert_eq!(publish.routing_key.as_ref(), "undeclared");
}

#[tokio::test(start_paused = true)]
async fn delayed_push_to_an_unreachable_default_exchange_key_is_refused() {
    let config = RabbitMqSettings {
        routing_key: Some("jobs.key".to_owned()),
        ..common::settings()
    }
    .compile()
    .expect("valid settings");
    let transport = Arc::new(MockTransport::default());
    let driver = RabbitRsDriver::connect_with_transport(config, transport.clone())
        .expect("settings require Safe mode without a core attempt cap");

    // A queue is implicitly bound to the default exchange under its own name
    // only: the TTL bucket dead-letters to `jobs.key`, which nothing
    // declares, so the confirmed job would drop at expiry.
    let error = driver
        .push("jobs", "{}".to_owned(), Duration::from_secs(5))
        .await
        .expect_err("a delayed push to an unreachable default-exchange key must be refused");
    assert!(
        error.to_string().contains("jobs"),
        "error must name the queue: {error}"
    );

    // Immediate pushes ride the wire; a wrong key fails loudly there through
    // core's mandatory returns.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    driver
        .push("jobs", "{}".to_owned(), Duration::ZERO)
        .await
        .expect("an immediate push is the broker's loud-failure path");
}

#[tokio::test(start_paused = true)]
async fn push_with_delay_routes_to_ttl_bucket() {
    let (driver, transport) = driver();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    driver
        .push("jobs", "{}".to_owned(), Duration::from_secs(2))
        .await
        .expect("delayed push confirmed");

    // The wire publish is routed to the synthesized delay queue, never to the
    // application queue directly.
    let publish = find_publish(&transport);
    assert_eq!(publish.exchange.as_ref(), "");
    assert_ne!(publish.routing_key.as_ref(), "jobs");

    // Exactly one delay queue is declared, with the first bucket that cannot
    // deliver before the requested delay (2s → the 5s bucket).
    let buckets: Vec<Duration> = transport
        .operations()
        .into_iter()
        .filter_map(|operation| match operation {
            TransportOperation::DeclareQueue(QueueSpec {
                name, message_ttl, ..
            }) if name != "jobs" => message_ttl,
            _ => None,
        })
        .collect();
    assert_eq!(buckets.len(), 1, "one delay bucket declared: {buckets:?}");
    assert_eq!(buckets[0], Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn positive_submillisecond_push_rounds_up_to_first_ttl_bucket() {
    let (driver, transport) = driver();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    driver
        .push("jobs", "{}".to_owned(), Duration::from_nanos(1))
        .await
        .expect("positive sub-millisecond delay is preserved");

    let buckets: Vec<Duration> = transport
        .operations()
        .into_iter()
        .filter_map(|operation| match operation {
            TransportOperation::DeclareQueue(QueueSpec {
                name, message_ttl, ..
            }) if name != "jobs" => message_ttl,
            _ => None,
        })
        .collect();
    assert_eq!(buckets, [Duration::from_secs(1)]);
    assert_ne!(find_publish(&transport).routing_key.as_ref(), "jobs");
}

#[tokio::test(start_paused = true)]
async fn external_topology_rejects_positive_delays_before_broker_operations() {
    let settings = RabbitMqSettings {
        topology: TopologyMode::External,
        ..common::settings()
    };
    let config = settings.compile().expect("valid external settings");
    let transport = Arc::new(MockTransport::default());
    let driver = RabbitRsDriver::connect_with_transport(config, transport.clone())
        .expect("external topology still supports immediate work");

    let error = driver
        .push("jobs", "{}".to_owned(), Duration::from_secs(1))
        .await
        .expect_err("delays require core-managed topology declarations");

    assert!(error.to_string().contains("Declare"));
    assert_eq!(transport.operations().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn push_delay_beyond_largest_bucket_fails() {
    let (driver, _transport) = driver();

    // Default buckets are 1s, 5s, 30s, 2min: a 10-minute delay must fail
    // explicitly instead of creating unbounded delay queues.
    let error = driver
        .push("jobs", "{}".to_owned(), Duration::from_secs(600))
        .await
        .expect_err("delay beyond the largest bucket must fail");
    assert!(
        error.to_string().contains("delay"),
        "error must describe the delay problem: {error}"
    );
}

#[tokio::test(start_paused = true)]
async fn push_surfaces_broker_rejection() {
    let (driver, transport) = driver();
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));

    let error = driver
        .push("jobs", "{}".to_owned(), Duration::ZERO)
        .await
        .expect_err("a nacked publish must surface");
    assert_ne!(error.to_string(), "");
}

#[tokio::test(start_paused = true)]
async fn push_fails_when_pool_closed() {
    let (driver, _transport) = driver();
    driver.close().await;

    let error = driver
        .push("jobs", "{}".to_owned(), Duration::ZERO)
        .await
        .expect_err("a closed pool must fail the push");
    assert_ne!(error.to_string(), "");
}
