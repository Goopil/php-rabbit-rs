//! Destructive only to a newly created, uniquely named queue on a disposable broker.

mod common;

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use rabbit_rs_core::{
    config::{DelayConfig, DelayMode, Endpoint, ReliableDelayConfig, ReliableDelayDestination},
    consumer::{ConsumerSet, PauseReason, Subscription},
    metrics::Metrics,
    pool::ConnectionKey,
    topology::delay::{DelayStrategy, TtlBucketPlan},
    transport::{
        Headers, PublishConfirmation, PublishProperties, PublishRequest, PublisherChannel,
        QueueKind, QueueSpec, Transport, lapin::LapinTransport,
    },
};

fn reliable_strategy(queue: &str) -> DelayStrategy {
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 10,
            max_bytes: 1024,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: queue.to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap())
}

fn queue_spec(queue: &str) -> QueueSpec {
    QueueSpec {
        name: queue.to_owned(),
        durable: true,
        exclusive: false,
        auto_delete: false,
        kind: QueueKind::Quorum,
        dead_letter_exchange: None,
        dead_letter_routing_key: None,
        message_ttl: None,
        expires: None,
        delivery_limit: None,
        arguments: Headers::new(),
    }
}

async fn publish_fixture(
    publisher: &dyn PublisherChannel,
    queue: &str,
    payload: &'static [u8],
    id: &str,
) {
    let receipt = publisher
        .publish(PublishRequest {
            exchange: "".into(),
            routing_key: queue.into(),
            payload: Bytes::from_static(payload),
            mandatory: true,
            properties: PublishProperties {
                message_id: Some(id.into()),
                ..PublishProperties::default()
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        receipt.wait().await.unwrap(),
        PublishConfirmation::Ack(None)
    ));
}

#[tokio::test]
#[ignore = "requires an explicitly authorized disposable local RabbitMQ broker; deletes its test queue"]
async fn reliable_full_prefetch_observes_real_broker_consumer_cancel() {
    assert_eq!(
        std::env::var("RABBIT_RS_DISPOSABLE_TTL_BROKER").as_deref(),
        Ok("1")
    );
    let port: u16 = std::env::var("RABBIT_RS_TTL_LIVENESS_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let queue = format!("rabbit-rs-liveness-{}-{suffix}", std::process::id());
    let mut broker = common::broker("ttl-liveness", "/", "guest");
    broker.hosts = vec![Endpoint::new("127.0.0.1", port)];
    let connection = LapinTransport
        .connect(&broker)
        .await
        .expect("disposable broker");
    let publisher = connection.open_publisher().await.unwrap();
    publisher.declare_queue(&queue_spec(&queue)).await.unwrap();
    publisher.enable_confirms().await.unwrap();
    publish_fixture(
        publisher.as_ref(),
        &queue,
        b"liveness-test",
        "liveness-test",
    )
    .await;
    let config = common::config(vec![broker], Vec::new());
    let channel = connection.open_consumer().await.unwrap();
    let subscription = Subscription::new(
        "liveness",
        ConnectionKey::from_config(&config),
        queue.clone(),
        Arc::from(channel),
    )
    .prefetch(1)
    .delay_strategy(reliable_strategy(&queue));
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let held = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.payload.as_ref(), b"liveness-test");
    publisher.delete_queue(&queue).await.unwrap();
    let incidents = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let incidents = consumer.paused_subscriptions().await.unwrap();
            if !incidents.is_empty() {
                break incidents;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("broker cancellation was hidden while prefetch was full");
    assert_eq!(incidents[0].kind, PauseReason::SourceUnavailable);
}

#[tokio::test]
#[ignore = "requires an explicitly authorized disposable local RabbitMQ broker; deletes its test queue"]
#[allow(clippy::too_many_lines)]
async fn reliable_pause_retains_original_until_controlled_close() {
    assert_eq!(
        std::env::var("RABBIT_RS_DISPOSABLE_TTL_BROKER").as_deref(),
        Ok("1")
    );
    let port: u16 = std::env::var("RABBIT_RS_TTL_LIVENESS_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let queue = format!("rabbit-rs-pause-{}-{suffix}", std::process::id());
    let other_queue = format!("{queue}-other");
    let mut broker = common::broker("ttl-pause", "/", "guest");
    broker.hosts = vec![Endpoint::new("127.0.0.1", port)];
    let connection = LapinTransport.connect(&broker).await.unwrap();
    let publisher = connection.open_publisher().await.unwrap();
    publisher.declare_queue(&queue_spec(&queue)).await.unwrap();
    publisher
        .declare_queue(&queue_spec(&other_queue))
        .await
        .unwrap();
    publisher.enable_confirms().await.unwrap();
    publish_fixture(
        publisher.as_ref(),
        &queue,
        b"retained-original",
        "pause-test-id",
    )
    .await;
    let config = common::config(vec![broker], Vec::new());
    let channel = connection.open_consumer().await.unwrap();
    let subscription = Subscription::new(
        "pause",
        ConnectionKey::from_config(&config),
        queue.clone(),
        Arc::from(channel),
    )
    .prefetch(1)
    .delay_strategy(reliable_strategy(&queue));
    let other_channel = connection.open_consumer().await.unwrap();
    let other = Subscription::new(
        "other",
        ConnectionKey::from_config(&config),
        other_queue.clone(),
        Arc::from(other_channel),
    )
    .channel_id(2)
    .prefetch(1)
    .delay_strategy(reliable_strategy(&other_queue));
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription, other], Metrics::default())
        .await
        .unwrap();
    let item = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .unwrap()
        .unwrap();
    item.release(Duration::from_secs(1)).await.unwrap();
    let incidents = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let incidents = consumer.paused_subscriptions().await.unwrap();
            if !incidents.is_empty() {
                break incidents;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(incidents.len(), 1);
    assert_eq!(
        item.state(),
        rabbit_rs_core::consumer::DeliveryState::Pending
    );
    assert_eq!(publisher.queue_size(&queue).await.unwrap(), 0);
    publish_fixture(publisher.as_ref(), &other_queue, b"independent", "other-id").await;
    let other_item = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other_item.subscription.as_str(), "other");
    other_item.ack().await.unwrap();
    assert_eq!(consumer.paused_subscriptions().await.unwrap().len(), 1);
    consumer.close().await.unwrap();
    let received = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(message) = publisher.get_message(&queue, true).await.unwrap() {
                break message;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(received.payload.as_ref(), b"retained-original");
    assert_eq!(received.message_id.as_deref(), Some("pause-test-id"));
    assert!(
        publisher
            .get_message(&other_queue, false)
            .await
            .unwrap()
            .is_none()
    );
    publisher.delete_queue(&queue).await.unwrap();
    publisher.delete_queue(&other_queue).await.unwrap();
}
