//! Shared scaffolding for the driver tests.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use laravel_queue_rabbit_rs::{RabbitMqSettings, RabbitRsDriver};
use rabbit_rs_core::config::{SafetyMode, TopologyMode, ValidatedConfig};
use rabbit_rs_core::publisher::PublisherConfig;
use rabbit_rs_core::transport::PublishRequest;
use rabbit_rs_core::transport::mock::{MockTransport, TransportOperation};

/// Default driver settings matching the settings-suite fixture.
pub fn settings() -> RabbitMqSettings {
    RabbitMqSettings {
        hosts: vec![("localhost".to_owned(), 5672)],
        vhost: "test-vhost".to_owned(),
        username: "guest".to_owned(),
        password: "s3cret".to_owned(),
        queue: "jobs".to_owned(),
        exchange: None,
        routing_key: None,
        prefetch: 10,
        confirm_timeout: Duration::from_secs(5),
        topology: TopologyMode::Declare,
        queue_kind: rabbit_rs_core::transport::QueueKind::Quorum,
        tls: None,
    }
}

/// The first publish recorded by the mock transport.
pub fn find_publish(transport: &MockTransport) -> PublishRequest {
    transport
        .operations()
        .iter()
        .find_map(|operation| match operation {
            TransportOperation::Publish(request) => Some(request.clone()),
            _ => None,
        })
        .expect("at least one publish")
}

/// A driver over the mock transport with the default test settings.
pub fn driver() -> (RabbitRsDriver, Arc<MockTransport>) {
    let config: Arc<ValidatedConfig> = settings().compile().expect("valid settings");
    let transport = Arc::new(MockTransport::default());
    let driver = RabbitRsDriver::connect_with_transport(config, transport.clone())
        .expect("test driver config uses safe confirms without a core retry cap");
    (driver, transport)
}

/// The publisher config used by the test driver (mirrors `driver()`).
pub fn test_publisher_config(confirm_timeout: Duration) -> PublisherConfig {
    PublisherConfig::with_safety(1024, confirm_timeout, SafetyMode::Safe)
}
