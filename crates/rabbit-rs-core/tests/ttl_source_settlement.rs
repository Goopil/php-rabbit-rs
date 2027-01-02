//! Characterizes settlement errors after one reliable source becomes unavailable.

mod common;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use bytes::Bytes;
use rabbit_rs_core::{
    config::{DelayConfig, DelayMode, ReliableDelayConfig, ReliableDelayDestination},
    consumer::{ConsumerErrorKind, ConsumerSet, DeliveryState, PauseReason, Subscription},
    metrics::Metrics,
    pool::ConnectionKey,
    topology::delay::{DelayStrategy, TtlBucketPlan},
    transport::{Delivery, Transport, TransportError, mock::MockTransport},
};

fn delivery(tag: u64) -> Delivery {
    Delivery {
        delivery_tag: tag,
        exchange: String::new(),
        routing_key: "jobs".to_owned(),
        redelivered: false,
        message_id: Some(format!("job-{tag}")),
        correlation_id: None,
        headers: Arc::new(BTreeMap::new()),
        payload: Bytes::from_static(b"job"),
    }
}

async fn check_ack_failure_after_source_error(ack_error: TransportError) {
    let first_transport = MockTransport::default();
    let second_transport = MockTransport::default();
    first_transport.keep_delivery_stream_open();
    second_transport.keep_delivery_stream_open();
    let broker = common::broker("test", "/", "guest");
    let config = common::config(vec![broker.clone()], Vec::new());
    let key = ConnectionKey::from_config(&config);
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 10,
            max_bytes: 1024,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let first_channel = first_transport
        .connect(&broker)
        .await
        .unwrap()
        .open_consumer()
        .await
        .unwrap();
    let second_channel = second_transport
        .connect(&broker)
        .await
        .unwrap()
        .open_consumer()
        .await
        .unwrap();
    let first = Subscription::new("first", key, "first", Arc::from(first_channel))
        .prefetch(1)
        .delay_strategy(strategy.clone());
    let second = Subscription::new("second", key, "second", Arc::from(second_channel))
        .prefetch(1)
        .channel_id(2)
        .delay_strategy(strategy);
    first_transport.push_delivery(Ok(delivery(1)));
    let consumer = ConsumerSet::spawn_with_metrics(vec![first, second], Metrics::default())
        .await
        .unwrap();
    let held = consumer.next().await.unwrap();
    held.release(Duration::from_secs(1)).await.unwrap();
    for _ in 0..100 {
        if !consumer.paused_subscriptions().await.unwrap().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(consumer.paused_subscriptions().await.unwrap().len(), 1);

    second_transport.push_delivery(Ok(delivery(2)));
    let second_delivery = consumer.next().await.unwrap();
    second_transport.push_delivery(Err(TransportError::connection("source stopped")));
    for _ in 0..100 {
        let incidents = consumer.paused_subscriptions().await.unwrap();
        if incidents
            .iter()
            .any(|incident| incident.kind == PauseReason::SourceUnavailable)
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(consumer.paused_subscriptions().await.unwrap().len(), 2);
    second_transport.push_consumer_result(Err(ack_error));
    second_delivery.ack().await.unwrap();
    let mut errors = Vec::new();
    for _ in 0..100 {
        errors.extend(consumer.drain_errors());
        if second_delivery.state() == DeliveryState::Lost {
            break;
        }
        tokio::task::yield_now().await;
    }
    errors.extend(consumer.drain_errors());
    assert_eq!(second_delivery.state(), DeliveryState::Lost);
    assert!(
        errors
            .iter()
            .any(|error| error.subscription.as_str() == "second"
                && error.kind == ConsumerErrorKind::Transport)
    );
    assert_eq!(held.state(), DeliveryState::Pending);
    assert_eq!(consumer.paused_subscriptions().await.unwrap().len(), 2);
    consumer.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn closed_channel_ack_error_is_reported_as_transport() {
    check_ack_failure_after_source_error(TransportError::protocol_with_code(406, "channel closed"))
        .await;
}

#[tokio::test(start_paused = true)]
async fn connection_loss_ack_error_is_reported_as_transport() {
    check_ack_failure_after_source_error(TransportError::connection("connection lost")).await;
}
