//! Tests for the service provider — registration shape and factory path.

mod common;

use laravel::foundation::ServiceProvider;
use laravel::queue::Driver as _;
use laravel_queue_rabbit_rs::{RabbitMqQueueServiceProvider, RabbitRsDriver};

#[test]
fn provider_is_a_service_provider() {
    fn assert_provider<P: ServiceProvider>() {}
    assert_provider::<RabbitMqQueueServiceProvider>();
}

#[test]
fn driver_name_is_rabbitmq() {
    assert_eq!(RabbitMqQueueServiceProvider::DRIVER_NAME, "rabbitmq");
}

#[test]
fn rabbit_rs_driver_implements_the_framework_driver() {
    fn assert_driver<D: laravel::queue::Driver>() {}
    assert_driver::<RabbitRsDriver>();
}

#[tokio::test]
async fn factory_path_builds_a_driver_from_settings() {
    let settings = common::settings();

    let driver = laravel_queue_rabbit_rs::provider::connect_from_settings(&settings)
        .await
        .expect("the factory path builds a driver from valid settings");

    fn assert_driver<D: laravel::queue::Driver>(_: &D) {}
    assert_driver(&driver);
}
