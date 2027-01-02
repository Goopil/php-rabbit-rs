//! Poison-message terminal settlement (issue #70 — audit F-07 + F-11).
//!
//! Deliveries whose resolved attempts exceed the configured maximum must be
//! settled terminally instead of being dispatched with fabricated attempt
//! counts, and delayed releases at the cap must settle the original delivery
//! instead of leaving it pending in a hot redelivery loop.

use std::{collections::BTreeMap, num::NonZeroU32, sync::Arc, time::Duration};

use bytes::Bytes;
use rabbit_rs_core::{
    config::{DelayConfig, DelayMode, ReliableDelayConfig, ReliableDelayDestination, SafetyMode},
    consumer::{
        APPLICATION_ATTEMPTS_HEADER, ConsumerErrorKind, ConsumerSet, DeliveryState, PauseReason,
        Subscription, SubscriptionPolicy,
    },
    metrics::Metrics,
    pool::ConnectionKey,
    publisher::{Destination, PublisherActor, PublisherConfig, PublisherHandle},
    topology::delay::{DelayStrategy, TtlBucketPlan},
    transport::{
        Delivery as TransportDelivery, HeaderValue, PublishConfirmation, Transport, TransportError,
        mock::{MockTransport, TransportOperation},
    },
};

mod common;

mod helper {
    use super::*;

    pub fn broker(name: &str, vhost: &str) -> rabbit_rs_core::config::BrokerConfig {
        crate::common::broker(name, vhost, "guest")
    }

    pub fn connection_key(name: &str, vhost: &str) -> ConnectionKey {
        use rabbit_rs_core::{
            config::{Config, ConsumerConfigSection, PublisherConfigSection, TopologyMode},
            transport::QueueKind,
        };
        let config = Config {
            brokers: vec![broker(name, vhost)],
            workers: vec![],
            topology_mode: TopologyMode::External,
            routes: BTreeMap::new(),
            delay: rabbit_rs_core::config::DelayConfig::default(),
            dead_letter: None,
            delivery_limit: None,
            publisher: PublisherConfigSection::default(),
            consumer: ConsumerConfigSection::default(),
            queue_type: QueueKind::Quorum,
            queue_durable: true,
        }
        .validate()
        .expect("valid config");
        ConnectionKey::from_config(&config)
    }

    pub fn delivery_with_attempts(tag: u64, attempts: &str) -> TransportDelivery {
        let mut headers = BTreeMap::new();
        headers.insert(
            APPLICATION_ATTEMPTS_HEADER.to_owned(),
            HeaderValue::Binary(Bytes::copy_from_slice(attempts.as_bytes())),
        );
        TransportDelivery {
            delivery_tag: tag,
            exchange: "jobs".to_owned(),
            routing_key: "high".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(headers),
            payload: Bytes::from_static(b"poison"),
        }
    }

    pub async fn subscription(
        transport: &MockTransport,
        id: &str,
        key: ConnectionKey,
    ) -> Subscription {
        // These tests exercise poison settlement, not subscription death:
        // keep the delivery stream open like a live broker subscription so
        // the scripted deliveries end without surfacing a terminal
        // stream-ended error (see tests/transport_liveness.rs).
        transport.keep_delivery_stream_open();
        let channel = transport
            .connect(&broker(id, "/"))
            .await
            .expect("connection")
            .open_consumer()
            .await
            .expect("consumer channel");
        Subscription::new(id, key, format!("queue.{id}"), Arc::from(channel))
            .prefetch(4)
            .channel_id(1)
            .policy(SubscriptionPolicy::new(1))
    }

    pub async fn publisher(transport: &MockTransport) -> PublisherHandle {
        publisher_with_strategy(transport, None).await
    }

    /// The production publisher always carries the compiled delay strategy:
    /// a delayed release publishes with `delay_ms` set, and the publisher
    /// actor performs the (single) delayed routing.
    pub async fn publisher_with_strategy(
        transport: &MockTransport,
        delay_strategy: Option<DelayStrategy>,
    ) -> PublisherHandle {
        let channel = transport
            .connect(&broker("publisher", "/"))
            .await
            .expect("connection")
            .open_publisher()
            .await
            .expect("publisher channel");
        PublisherActor::spawn_with_delay_strategy_and_metrics(
            Arc::from(channel),
            PublisherConfig::with_safety(32, Duration::from_secs(5), SafetyMode::Safe),
            Metrics::default(),
            delay_strategy,
        )
    }

    pub async fn let_actor_process() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    pub fn ack_operations(transport: &MockTransport, delivery_tag: u64) -> usize {
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Ack { delivery_tag: tag, .. } if *tag == delivery_tag))
            .count()
    }

    pub fn reject_operations(transport: &MockTransport, delivery_tag: u64, requeue: bool) -> usize {
        transport
            .operations()
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    TransportOperation::Reject { delivery_tag: tag, requeue: r }
                        if *tag == delivery_tag && *r == requeue
                )
            })
            .count()
    }

    pub fn publish_operations(transport: &MockTransport) -> usize {
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count()
    }

    pub fn ttl_strategy() -> DelayStrategy {
        DelayStrategy::TtlBuckets(
            TtlBucketPlan::compile(&DelayConfig {
                mode: DelayMode::Ttl,
                buckets: vec![
                    Duration::from_secs(1),
                    Duration::from_secs(5),
                    Duration::from_secs(30),
                ],
                max_buckets: 8,
                queue_expiry_margin: Duration::from_mins(1),
                reliable: None,
            })
            .expect("TTL plan"),
        )
    }
}

use helper::*;

fn reliable_strategy() -> DelayStrategy {
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).expect("valid reliable plan"))
}

#[tokio::test(start_paused = true)]
async fn reliable_source_error_preserves_an_existing_pause() {
    let affected = MockTransport::default();
    let other = MockTransport::default();
    let healthy = MockTransport::default();
    affected.push_delivery(Ok(delivery_with_attempts(1, "1")));
    let strategy = reliable_strategy();
    let first = subscription(&affected, "jobs", connection_key("jobs", "/"))
        .await
        .delay_strategy(strategy.clone());
    let second = subscription(&other, "other", connection_key("other", "/"))
        .await
        .channel_id(2)
        .delay_strategy(strategy.clone());
    let third = subscription(&healthy, "healthy", connection_key("healthy", "/"))
        .await
        .channel_id(3)
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![first, second, third], Metrics::default())
        .await
        .unwrap();
    let delivery = consumer.next().await.unwrap();
    delivery.release(Duration::from_secs(1)).await.unwrap();
    for _ in 0..100 {
        if !consumer.paused_subscriptions().await.unwrap().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(consumer.paused_subscriptions().await.unwrap().len(), 1);
    other.push_delivery(Err(TransportError::connection("other source closed")));
    for _ in 0..100 {
        if consumer.paused_subscriptions().await.unwrap().len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    let incidents = consumer.paused_subscriptions().await.unwrap();
    assert_eq!(incidents.len(), 2);
    assert!(
        incidents
            .iter()
            .any(|incident| incident.subscription.as_str() == "other")
    );
    healthy.push_delivery(Ok(delivery_with_attempts(2, "1")));
    let next = consumer.next().await.unwrap();
    assert_eq!(next.subscription.as_str(), "healthy");
    next.ack().await.unwrap();
    assert_eq!(delivery.state(), DeliveryState::Pending);
    consumer.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reliable_full_prefetch_still_reports_source_failure() {
    let transport = MockTransport::default();
    let gate = transport.push_ack_gate();
    transport.push_delivery(Ok(delivery_with_attempts(1, "25")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .prefetch(1)
                .delay_strategy(reliable_strategy()),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    gate.wait_entered().await;
    transport.push_delivery(Err(TransportError::connection("source closed")));

    for _ in 0..100 {
        if !consumer.paused_subscriptions().await.unwrap().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        consumer.paused_subscriptions().await.unwrap().len(),
        1,
        "source failure must surface as a pause with no free permit"
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_source_failure_is_not_hidden_behind_multiple_deliveries() {
    let transport = MockTransport::default();
    let gates: Vec<_> = (0..3).map(|_| transport.push_ack_gate()).collect();
    for tag in 1..=3 {
        transport.push_delivery(Ok(delivery_with_attempts(tag, "25")));
    }
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .prefetch(3)
                .delay_strategy(reliable_strategy()),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    for gate in &gates {
        gate.wait_entered().await;
    }

    // ACKs may have freed broker credit while their local futures are pending.
    for tag in 4..=6 {
        transport.push_delivery(Ok(delivery_with_attempts(tag, "1")));
    }
    transport.push_delivery(Err(TransportError::connection("source closed")));

    for _ in 0..100 {
        if !consumer.paused_subscriptions().await.unwrap().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        consumer.paused_subscriptions().await.unwrap().len(),
        1,
        "source failure must not be hidden by queued deliveries"
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_source_lookahead_overflow_pauses_only_affected_subscription() {
    let blocked = MockTransport::default();
    let healthy = MockTransport::default();
    let gate = blocked.push_ack_gate();
    blocked.push_delivery(Ok(delivery_with_attempts(1, "25")));
    let strategy = reliable_strategy();
    let first = subscription(&blocked, "jobs", connection_key("jobs", "/"))
        .await
        .prefetch(1)
        .delay_strategy(strategy.clone());
    let second = subscription(&healthy, "other", connection_key("other", "/"))
        .await
        .prefetch(1)
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![first, second], Metrics::default())
        .await
        .unwrap();
    gate.wait_entered().await;
    blocked.push_delivery(Ok(delivery_with_attempts(2, "1")));
    blocked.push_delivery(Ok(delivery_with_attempts(3, "1")));
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    let incidents = consumer.paused_subscriptions().await.unwrap();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].subscription.as_str(), "jobs");
    assert_eq!(incidents[0].delivery_tag, 3);
    assert_eq!(incidents[0].kind, PauseReason::SourceCapacity);
    assert!(
        blocked
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Cancel { .. }))
    );
    assert!(!blocked.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 2 | 3,
            ..
        } | TransportOperation::Reject {
            delivery_tag: 2 | 3,
            ..
        }
    )));
    healthy.push_delivery(Ok(delivery_with_attempts(10, "1")));
    let item = tokio::time::timeout(Duration::from_millis(100), consumer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.subscription.as_str(), "other");
    item.ack().await.unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(ack_operations(&healthy, 10), 1);
}

#[tokio::test(start_paused = true)]
async fn reliable_source_delivers_lookahead_in_order_after_permit_is_released() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(1, "1")));
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"))
        .await
        .prefetch(1)
        .delay_strategy(reliable_strategy());
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let first = consumer.next().await.unwrap();
    assert_eq!(first.delivery_tag(), 1);
    transport.push_delivery(Ok(delivery_with_attempts(2, "1")));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(consumer.paused_subscriptions().await.unwrap().is_empty());
    first.ack().await.unwrap();
    let second = tokio::time::timeout(Duration::from_millis(100), consumer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.delivery_tag(), 2);
    second.ack().await.unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(ack_operations(&transport, 1), 1);
    assert_eq!(ack_operations(&transport, 2), 1);
}

#[tokio::test(start_paused = true)]
async fn reliable_source_lookahead_byte_limit_pauses_without_acknowledging_overflow() {
    let transport = MockTransport::default();
    let gates = [transport.push_ack_gate(), transport.push_ack_gate()];
    for tag in 1..=2 {
        transport.push_delivery(Ok(delivery_with_attempts(tag, "25")));
    }
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"))
        .await
        .prefetch(2)
        .max_buffered_bytes(6)
        .delay_strategy(reliable_strategy());
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    for gate in &gates {
        gate.wait_entered().await;
    }
    for tag in 3..=4 {
        let mut delivery = delivery_with_attempts(tag, "1");
        delivery.payload = Bytes::from_static(b"four");
        transport.push_delivery(Ok(delivery));
    }
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    let incidents = consumer.paused_subscriptions().await.unwrap();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].delivery_tag, 4);
    assert_eq!(incidents[0].kind, PauseReason::SourceCapacity);
    assert_eq!(ack_operations(&transport, 3), 0);
    assert_eq!(ack_operations(&transport, 4), 0);
}

#[tokio::test(start_paused = true)]
async fn reliable_source_lookahead_bounds_retained_header_bytes() {
    let transport = MockTransport::default();
    let gate = transport.push_ack_gate();
    transport.push_delivery(Ok(delivery_with_attempts(1, "25")));
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"))
        .await
        .prefetch(1)
        .max_buffered_bytes(6)
        .delay_strategy(reliable_strategy());
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    gate.wait_entered().await;
    let mut delivery = delivery_with_attempts(2, "1");
    Arc::make_mut(&mut delivery.headers).insert(
        "large".to_owned(),
        HeaderValue::Binary(Bytes::from(vec![0; 1_048_577])),
    );
    transport.push_delivery(Ok(delivery));
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    let incidents = consumer.paused_subscriptions().await.unwrap();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].delivery_tag, 2);
    assert_eq!(incidents[0].kind, PauseReason::SourceCapacity);
    assert_eq!(ack_operations(&transport, 2), 0);
}

#[tokio::test(start_paused = true)]
async fn reliable_close_cancels_a_stalled_source_cancellation() {
    let transport = MockTransport::default();
    let ack_gate = transport.push_ack_gate();
    let cancel_gate = transport.push_cancel_gate();
    transport.push_delivery(Ok(delivery_with_attempts(1, "25")));
    let sub = subscription(&transport, "jobs", connection_key("jobs", "/"))
        .await
        .prefetch(1)
        .delay_strategy(reliable_strategy());
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .unwrap();
    ack_gate.wait_entered().await;
    transport.push_delivery(Ok(delivery_with_attempts(2, "1")));
    transport.push_delivery(Ok(delivery_with_attempts(3, "1")));
    cancel_gate.wait_entered().await;
    consumer.close().await.unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !cancel_gate.release(),
        "close must cancel the stalled source task"
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_byte_budget_does_not_block_other_subscription() {
    let blocked = MockTransport::default();
    let healthy = MockTransport::default();
    let mut first = delivery_with_attempts(1, "1");
    first.payload = Bytes::from_static(b"aaaa");
    blocked.push_delivery(Ok(first));
    let strategy = reliable_strategy();
    let a = subscription(&blocked, "jobs", connection_key("jobs", "/"))
        .await
        .max_buffered_bytes(4)
        .delay_strategy(strategy.clone());
    let b = subscription(&healthy, "other", connection_key("other", "/"))
        .await
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![a, b], Metrics::default())
        .await
        .expect("consumer set");
    let first = consumer.next().await.expect("first delivery");
    let mut waiting = delivery_with_attempts(2, "1");
    waiting.payload = Bytes::from_static(b"a");
    blocked.push_delivery(Ok(waiting));
    let mut later = delivery_with_attempts(4, "1");
    later.payload = Bytes::from_static(b"c");
    blocked.push_delivery(Ok(later));
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let mut other = delivery_with_attempts(3, "1");
    other.payload = Bytes::from_static(b"b");
    healthy.push_delivery(Ok(other));

    let result = tokio::time::timeout(Duration::from_millis(10), consumer.next()).await;
    assert!(
        matches!(result, Ok(Ok(delivery)) if delivery.subscription.as_str() == "other"),
        "healthy subscription must progress past byte-blocked subscription"
    );
    first.ack().await.expect("release A's byte budget");
    let second = tokio::time::timeout(Duration::from_millis(10), consumer.next())
        .await
        .expect("second A delivery")
        .expect("consumer open");
    assert_eq!(second.payload, Bytes::from_static(b"a"));
    second.ack().await.expect("ack second A delivery");
    let third = tokio::time::timeout(Duration::from_millis(10), consumer.next())
        .await
        .expect("third A delivery")
        .expect("consumer open");
    assert_eq!(third.payload, Bytes::from_static(b"c"));
}

#[tokio::test(start_paused = true)]
async fn close_allows_in_flight_poison_ack_to_finish_within_budget() {
    let transport = MockTransport::default();
    let gate = transport.push_ack_gate();
    let metrics = Metrics::default();
    transport.push_delivery(Ok(delivery_with_attempts(91, "25")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delay_strategy(reliable_strategy()),
        ],
        metrics.clone(),
    )
    .await
    .unwrap();
    gate.wait_entered().await;
    let close = tokio::spawn(async move { consumer.close().await });
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(
        !close.is_finished(),
        "close must wait for an in-flight poison ACK within its budget"
    );
    assert!(
        gate.release(),
        "the poison ACK must still be active during the close drain"
    );
    close.await.unwrap().unwrap();
    assert_eq!(metrics.snapshot().acks_total, 1);
}

#[tokio::test(start_paused = true)]
async fn closing_reliable_consumer_cancels_a_blocked_poison_ack() {
    let transport = MockTransport::default();
    let ack_gate = transport.push_ack_gate();
    transport.push_delivery(Ok(delivery_with_attempts(91, "25")));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).expect("delay plan"));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delay_strategy(strategy),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    ack_gate.wait_entered().await;
    consumer.close().await.expect("close completes");
    assert!(
        !ack_gate.release(),
        "a poison ACK must not remain in flight after the consumer reports closed"
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_poison_ack_in_flight_remains_a_hole_for_later_acks() {
    let transport = MockTransport::default();
    let ack_gate = transport.push_ack_gate();
    transport.push_delivery(Ok(delivery_with_attempts(1, "25")));
    transport.push_delivery(Ok(delivery_with_attempts(2, "1")));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).expect("delay plan"));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delay_strategy(strategy),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    ack_gate.wait_entered().await;
    let second = consumer.next().await.expect("second delivery");
    second.ack().await.expect("enqueue ACK");
    let_actor_process().await;
    assert!(
        !transport.operations().iter().any(|operation| matches!(
            operation,
            TransportOperation::Ack {
                delivery_tag: 2,
                multiple: true
            }
        )),
        "a multiple ACK cannot cross the blocked poison delivery"
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_poison_settlements_are_bounded_when_transport_stalls() {
    let transport = MockTransport::default();
    let gates: Vec<_> = (0..257).map(|_| transport.push_ack_gate()).collect();
    for tag in 1..=257 {
        transport.push_delivery(Ok(delivery_with_attempts(tag, "25")));
    }
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).expect("delay plan"));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .prefetch(256)
                .delay_strategy(strategy),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let _ = tokio::time::timeout(Duration::from_secs(1), gates[255].wait_entered()).await;
    let_actor_process().await;
    let ack_count = transport
        .operations()
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { .. }))
        .count();
    assert!(
        ack_count <= 256,
        "poison settlements must stop at the actor's bound"
    );
    assert!(ack_count > 0, "the test must observe settlement attempts");
    consumer.close().await.expect("close completes");
}

#[tokio::test(start_paused = true)]
async fn saturated_reliable_poison_does_not_block_other_subscriptions() {
    let blocked = MockTransport::default();
    let healthy = MockTransport::default();
    let gates: Vec<_> = (0..256).map(|_| blocked.push_ack_gate()).collect();
    for tag in 1..=256 {
        blocked.push_delivery(Ok(delivery_with_attempts(tag, "25")));
    }
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).expect("delay plan"));
    let a = subscription(&blocked, "jobs", connection_key("jobs", "/"))
        .await
        .prefetch(256)
        .delay_strategy(strategy.clone());
    let b = subscription(&healthy, "other", connection_key("other", "/"))
        .await
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![a, b], Metrics::default())
        .await
        .expect("consumer set");

    gates[255].wait_entered().await;
    healthy.push_delivery(Ok(delivery_with_attempts(301, "1")));
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    let delivery = consumer
        .try_next()
        .expect("consumer open")
        .expect("healthy subscription must progress");
    delivery.ack().await.expect("enqueue ACK");
    let_actor_process().await;
    assert_eq!(ack_operations(&healthy, 301), 1);
}

#[tokio::test(start_paused = true)]
async fn reliable_poison_error_does_not_disclose_message_id() {
    let transport = MockTransport::default();
    let mut delivery = delivery_with_attempts(99, "25");
    delivery.message_id = Some("amqp://secret:password@example/\nprivate".to_owned());
    transport.push_delivery(Ok(delivery));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delay_strategy(strategy),
        ],
        Metrics::default(),
    )
    .await
    .unwrap();
    let_actor_process().await;
    let errors = consumer.drain_errors();
    assert_eq!(errors.len(), 1);
    assert!(!errors[0].message.contains("secret"));
    assert!(!errors[0].message.contains('\n'));
}

#[tokio::test(start_paused = true)]
async fn reliable_direct_subscription_rejects_zero_prefetch_before_consume() {
    let transport = MockTransport::default();
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"))
        .await
        .prefetch(0)
        .delay_strategy(strategy);
    assert!(
        ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
            .await
            .is_err()
    );
    assert!(
        !transport
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Consume { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_failed_ack_keeps_prefetch_permit_until_close() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(1, "1")));
    transport.push_delivery(Ok(delivery_with_attempts(2, "1")));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .prefetch(1)
                .delay_strategy(strategy),
        ],
        Metrics::default(),
    )
    .await
    .unwrap();
    let first = consumer.next().await.unwrap();
    transport.push_consumer_result(Err(TransportError::connection("ack failed")));
    first.ack().await.unwrap();
    let_actor_process().await;
    assert!(!consumer.drain_errors().is_empty());
    assert!(
        consumer.try_next().unwrap().is_none(),
        "failed ACK must retain credit until close"
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_poison_prefetch_bound_is_per_subscription() {
    let blocked = MockTransport::default();
    let healthy = MockTransport::default();
    let gates: Vec<_> = (0..5).map(|_| blocked.push_ack_gate()).collect();
    for tag in 1..=5 {
        blocked.push_delivery(Ok(delivery_with_attempts(tag, "25")));
    }
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "queue.jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).expect("delay plan"));
    let a = subscription(&blocked, "jobs", connection_key("jobs", "/"))
        .await
        .delay_strategy(strategy.clone());
    let b = subscription(&healthy, "other", connection_key("other", "/"))
        .await
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![a, b], Metrics::default())
        .await
        .expect("consumer set");

    gates[3].wait_entered().await;
    healthy.push_delivery(Ok(delivery_with_attempts(301, "1")));
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    let attempts = blocked
        .operations()
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { .. }))
        .count();
    assert!(
        attempts <= 4,
        "subscription exceeded poison prefetch bound: {attempts}"
    );
    let delivery = consumer
        .try_next()
        .expect("consumer open")
        .expect("healthy subscription must progress");
    delivery.ack().await.expect("enqueue ACK");
    let_actor_process().await;
    assert_eq!(ack_operations(&healthy, 301), 1);
}

// ---------------------------------------------------------------------------
// Dispatch-time attempts above the cap
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn poison_delivery_without_a_dlx_is_settled_with_an_explicit_documented_ack() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(1, "25")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/")).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_actor_process().await;

    assert!(
        consumer.try_next().expect("consumer open").is_none(),
        "a delivery above the attempt cap must never be dispatched"
    );
    assert_eq!(
        ack_operations(&transport, 1),
        1,
        "without a DLX the documented policy is an explicit ack-and-log"
    );
    let errors = consumer.drain_errors();
    assert_eq!(errors.len(), 1, "the resolve error must surface");
    assert_eq!(errors[0].kind, ConsumerErrorKind::MaxAttempts);
    assert!(
        errors[0]
            .message
            .contains("exceeds the configured maximum of 20"),
        "the error must carry the true attempt count, got: {}",
        errors[0].message
    );
    assert!(
        errors[0].message.contains("acknowledged"),
        "the explicit-loss action must be documented in the error, got: {}",
        errors[0].message
    );
}

#[tokio::test(start_paused = true)]
async fn poison_delivery_with_a_dlx_is_dead_lettered_with_requeue_false() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(1, "25")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .dead_letter(true),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_actor_process().await;

    assert!(
        consumer.try_next().expect("consumer open").is_none(),
        "a delivery above the attempt cap must never be dispatched"
    );
    assert_eq!(
        reject_operations(&transport, 1, false),
        1,
        "with a DLX the delivery is rejected with requeue=false so the broker dead-letters it"
    );
    assert_eq!(
        ack_operations(&transport, 1),
        0,
        "no ack when dead-lettering"
    );
}

#[tokio::test(start_paused = true)]
async fn configured_max_attempts_dispatches_deliveries_beyond_the_default_cap() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(1, "25")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .max_attempts(NonZeroU32::new(30)),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_actor_process().await;

    let item = consumer.next().await.expect("delivery dispatched");
    assert_eq!(
        item.attempts, 25,
        "the resolved attempts value is preserved"
    );
    assert_eq!(item.state(), DeliveryState::Pending);
}

// ---------------------------------------------------------------------------
// Delayed release at the cap
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn reliable_close_settles_a_capped_delayed_release() {
    for has_dead_letter in [false, true] {
        let transport = MockTransport::default();
        transport.push_delivery(Ok(delivery_with_attempts(7, "20")));
        let strategy = reliable_strategy();
        let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
        let consumer = ConsumerSet::spawn_with_metrics(
            vec![
                subscription(&transport, "jobs", connection_key("jobs", "/"))
                    .await
                    .dead_letter(has_dead_letter)
                    .delayed_publisher(publisher, Destination::new("", "queue.jobs"))
                    .delay_strategy(strategy),
            ],
            Metrics::default(),
        )
        .await
        .unwrap();
        let item = consumer.next().await.unwrap();
        item.release(Duration::from_secs(1)).await.unwrap();
        consumer.close().await.unwrap();

        assert_eq!(ack_operations(&transport, 7), usize::from(!has_dead_letter));
        assert_eq!(
            reject_operations(&transport, 7, false),
            usize::from(has_dead_letter)
        );
        assert_eq!(publish_operations(&transport), 0);
        assert_eq!(
            item.state(),
            if has_dead_letter {
                DeliveryState::Rejected
            } else {
                DeliveryState::Acked
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn reliable_close_abandons_a_stalled_capped_poison_ack() {
    let transport = MockTransport::default();
    let gate = transport.push_ack_gate();
    transport.push_delivery(Ok(delivery_with_attempts(7, "20")));
    let strategy = reliable_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delayed_publisher(publisher, Destination::new("", "queue.jobs"))
                .delay_strategy(strategy),
        ],
        Metrics::default(),
    )
    .await
    .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(1)).await.unwrap();
    consumer.close().await.unwrap();

    assert_eq!(ack_operations(&transport, 7), 1);
    assert!(
        !gate.release(),
        "the bounded close must cancel the stalled ACK"
    );
    assert_eq!(item.state(), DeliveryState::Lost);
}

#[tokio::test(start_paused = true)]
async fn delayed_release_at_the_cap_settles_the_original_instead_of_requeueing_it() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(7, "20")));
    let publisher = publisher(&transport).await;
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delayed_publisher(publisher, Destination::new("jobs", "high"))
                .delay_strategy(DelayStrategy::Plugin),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let item = consumer.next().await.expect("delivery");
    assert_eq!(item.attempts, 20);

    item.release(Duration::from_secs(5))
        .await
        .expect("release enqueued (fire-and-forget)");
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;

    assert_eq!(
        item.state(),
        DeliveryState::Acked,
        "the capped delayed release must settle the original delivery terminally"
    );
    assert_eq!(
        publish_operations(&transport),
        0,
        "no republish may happen at the cap"
    );
    assert_eq!(
        ack_operations(&transport, 7),
        1,
        "without a DLX the documented policy is an explicit ack-and-log"
    );
    let errors = consumer.drain_errors();
    assert!(
        errors.iter().any(|error| {
            error.kind == ConsumerErrorKind::MaxAttempts
                && error
                    .message
                    .contains("exceeds the configured maximum of 20")
        }),
        "the capped release must surface the MaxAttempts error, got: {errors:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_release_at_the_cap_with_a_dlx_dead_letters_the_original() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(7, "20")));
    let publisher = publisher(&transport).await;
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .dead_letter(true)
                .delayed_publisher(publisher, Destination::new("jobs", "high"))
                .delay_strategy(DelayStrategy::Plugin),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.release(Duration::from_secs(5))
        .await
        .expect("release enqueued (fire-and-forget)");
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;

    assert_eq!(item.state(), DeliveryState::Rejected);
    assert_eq!(
        reject_operations(&transport, 7, false),
        1,
        "with a DLX the capped release dead-letters the original delivery"
    );
    assert_eq!(
        ack_operations(&transport, 7),
        0,
        "no ack when dead-lettering"
    );
    assert_eq!(publish_operations(&transport), 0, "no republish at the cap");
}

// ---------------------------------------------------------------------------
// Delayed release below the configured cap
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn delayed_release_below_the_configured_cap_republishes_with_the_next_attempt() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(7, "21")));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let publisher = publisher_with_strategy(&transport, Some(DelayStrategy::Plugin)).await;
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delayed_publisher(publisher, Destination::new("jobs", "high"))
                .delay_strategy(DelayStrategy::Plugin)
                .max_attempts(NonZeroU32::new(50)),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let item = consumer.next().await.expect("delivery");
    assert_eq!(item.attempts, 21, "dispatch honors the configured cap");

    item.release(Duration::from_secs(5))
        .await
        .expect("release enqueued (fire-and-forget)");
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;

    assert_eq!(
        publish_operations(&transport),
        1,
        "attempt 21 is below the configured cap of 50: the delayed release must republish, not settle terminally"
    );
    let operations = transport.operations();
    let next_attempt = operations
        .iter()
        .find_map(|operation| match operation {
            TransportOperation::Publish(request) => Some(request),
            _ => None,
        })
        .expect("the republished request")
        .properties
        .headers
        .get(APPLICATION_ATTEMPTS_HEADER)
        .cloned();
    assert_eq!(
        next_attempt,
        Some(HeaderValue::Integer(22)),
        "the republish must carry the next attempt count"
    );
    assert_eq!(
        item.state(),
        DeliveryState::Acked,
        "the original delivery is settled once the republish is confirmed"
    );
    assert_eq!(
        ack_operations(&transport, 7),
        1,
        "the original delivery is acked after the confirmed republish"
    );
    let errors = consumer.drain_errors();
    assert!(
        !errors
            .iter()
            .any(|error| error.kind == ConsumerErrorKind::MaxAttempts),
        "no MaxAttempts error below the configured cap, got: {errors:?}"
    );
}

// ---------------------------------------------------------------------------
// Delayed release beyond the largest TTL bucket (issue #73 — audit F-06)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn delayed_release_beyond_the_largest_ttl_bucket_settles_the_original_instead_of_requeueing_it()
 {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(7, "1")));
    let publisher = publisher(&transport).await;
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .delayed_publisher(publisher, Destination::new("jobs", "high"))
                .delay_strategy(ttl_strategy()),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.release(Duration::from_mins(1))
        .await
        .expect("release enqueued (fire-and-forget)");
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;

    assert_eq!(
        item.state(),
        DeliveryState::Acked,
        "a refused delayed release must settle the original delivery terminally, not redeliver it"
    );
    assert_eq!(
        publish_operations(&transport),
        0,
        "no republish may happen for a delay no bucket can honor"
    );
    assert_eq!(
        ack_operations(&transport, 7),
        1,
        "without a DLX the documented policy is an explicit ack-and-log"
    );
    let errors = consumer.drain_errors();
    assert!(
        errors.iter().any(|error| {
            error.kind == ConsumerErrorKind::InvalidDelay && error.message.contains("30000 ms")
        }),
        "the refused release must surface the delay limit, got: {errors:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn delayed_release_beyond_the_largest_ttl_bucket_with_a_dlx_dead_letters_the_original() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_attempts(7, "1")));
    let publisher = publisher(&transport).await;
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "jobs", connection_key("jobs", "/"))
                .await
                .dead_letter(true)
                .delayed_publisher(publisher, Destination::new("jobs", "high"))
                .delay_strategy(ttl_strategy()),
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.release(Duration::from_mins(1))
        .await
        .expect("release enqueued (fire-and-forget)");
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;

    assert_eq!(item.state(), DeliveryState::Rejected);
    assert_eq!(
        reject_operations(&transport, 7, false),
        1,
        "with a DLX the refused release dead-letters the original delivery"
    );
    assert_eq!(
        ack_operations(&transport, 7),
        0,
        "no ack when dead-lettering"
    );
    assert_eq!(
        publish_operations(&transport),
        0,
        "no republish may happen for a delay no bucket can honor"
    );
}

// ---------------------------------------------------------------------------
// Real-broker verification (requires the RabbitMQ lab)
// ---------------------------------------------------------------------------

#[cfg(feature = "integration")]
mod real_broker {
    use super::*;
    use rabbit_rs_core::{
        client::ClientPool,
        config::{
            ConsumerConfigSection, Credentials, DeadLetterConfig, DelayConfig, Endpoint,
            PrefetchConfig, PublisherConfigSection, SchedulerConfig, SubscriptionConfig, TlsConfig,
            TopologyMode, WorkerProfile,
        },
        publisher::{MessageProperties, PublishRequest},
        topology::{
            DeadLetterDefinition, QueueDefinition, TopologyDefinition, TopologyPlan,
            TopologyReconciler,
        },
        transport::{QueueKind, lapin::LapinTransport},
    };

    fn lab_broker(name: &str, vhost: &str) -> rabbit_rs_core::config::BrokerConfig {
        rabbit_rs_core::config::BrokerConfig {
            name: name.to_owned(),
            hosts: vec![Endpoint::new("localhost", 5672)],
            vhost: vhost.to_owned(),
            credentials: Credentials::new("rabbit_rs", "rabbit_rs_lab"),
            tls: TlsConfig::disabled(),
            heartbeat: Duration::from_secs(30),
        }
    }

    fn unique_suffix() -> String {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos()
            .to_string()
    }

    async fn declare(vhost: &str, source: &str, dead_letter: Option<(&str, &str, &str)>) {
        let conn = LapinTransport
            .connect(&lab_broker("topology", vhost))
            .await
            .expect("connect to lab");
        let channel = conn.open_publisher().await.expect("publisher channel");

        let mut definition =
            TopologyDefinition::new(vec![], vec![QueueDefinition::new(source)], vec![]);
        if let Some((dlx, dlq, routing_key)) = dead_letter {
            definition = definition.with_dead_letter(DeadLetterDefinition::new(
                source,
                dlx,
                dlq,
                routing_key,
            ));
        }
        let plan = TopologyPlan::compile(TopologyMode::Declare, definition).expect("compile plan");
        TopologyReconciler::new()
            .reconcile(channel.as_ref(), &plan, 1)
            .await
            .expect("declare topology");

        channel.close().await.expect("close channel");
        conn.close().await.expect("close connection");
    }

    fn pool_config(
        queue: &str,
        dead_letter: Option<DeadLetterConfig>,
    ) -> Arc<rabbit_rs_core::config::ValidatedConfig> {
        Arc::new(
            rabbit_rs_core::config::Config {
                brokers: vec![lab_broker("primary", "/orders-eu")],
                workers: vec![WorkerProfile {
                    name: "main".to_owned(),
                    subscriptions: vec![SubscriptionConfig {
                        name: "poison".to_owned(),
                        broker: "primary".to_owned(),
                        queue: queue.to_owned(),
                        weight: 1,
                        prefetch: PrefetchConfig::Fixed(8),
                        max_buffered_bytes: 64 * 1024 * 1024,
                        early_ack: false,
                        no_ack: false,
                    }],
                    scheduler: SchedulerConfig::weighted_fair(),
                }],
                topology_mode: TopologyMode::External,
                routes: BTreeMap::new(),
                delay: DelayConfig::default(),
                dead_letter,
                delivery_limit: None,
                publisher: PublisherConfigSection::default(),
                consumer: ConsumerConfigSection::default(),
                queue_type: QueueKind::Quorum,
                queue_durable: true,
            }
            .validate()
            .expect("valid config"),
        )
    }

    fn poison_request(message_id: &str, queue: &str) -> PublishRequest {
        let mut headers = rabbit_rs_core::transport::Headers::new();
        headers.insert(
            APPLICATION_ATTEMPTS_HEADER.to_owned(),
            HeaderValue::Binary(Bytes::from_static(b"25")),
        );
        let mut properties = MessageProperties::new(message_id);
        properties.headers = headers;
        PublishRequest::new(
            Destination::new("", queue),
            Bytes::from_static(b"poison"),
            properties,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
    }

    #[tokio::test]
    async fn real_broker_poison_with_a_dlx_dead_letters_and_never_dispatches() {
        let suffix = unique_suffix();
        let source = format!("rabbit-rs-it-poison-dlx-{suffix}");
        let dlx = format!("{source}.dlx");
        let dlq = format!("{source}.failed");
        declare("/orders-eu", &source, Some((&dlx, &dlq, ""))).await;

        let pool = ClientPool::production(pool_config(
            &source,
            Some(DeadLetterConfig {
                enabled: true,
                exchange: dlx.clone(),
                queue: dlq.clone(),
                routing_key: Some(String::new()),
            }),
        ));

        pool.publish_batch(vec![(
            "primary".into(),
            poison_request(&format!("poison-dlx-{suffix}"), &source),
        )])
        .await
        .expect("publish poison");

        let consumer = pool.consumer("main").await.expect("consumer");
        let dispatched = tokio::time::timeout(Duration::from_secs(2), consumer.next()).await;
        assert!(
            dispatched.is_err(),
            "a poison delivery must never be dispatched to the application"
        );

        assert_eq!(
            pool.queue_size("primary", &source)
                .await
                .expect("source size"),
            0,
            "the poison delivery must be settled out of the source queue"
        );
        assert_eq!(
            pool.queue_size("primary", &dlq).await.expect("dlq size"),
            1,
            "with a DLX the poison delivery must be dead-lettered"
        );
        let errors = consumer.drain_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.kind == ConsumerErrorKind::MaxAttempts),
            "the poison settlement must surface a MaxAttempts error, got: {errors:?}"
        );

        pool.close().await.expect("close pool");
    }

    #[tokio::test]
    async fn real_broker_poison_without_a_dlx_is_acked_and_reported() {
        let suffix = unique_suffix();
        let source = format!("rabbit-rs-it-poison-ack-{suffix}");
        declare("/orders-eu", &source, None).await;

        let pool = ClientPool::production(pool_config(&source, None));

        pool.publish_batch(vec![(
            "primary".into(),
            poison_request(&format!("poison-ack-{suffix}"), &source),
        )])
        .await
        .expect("publish poison");

        let consumer = pool.consumer("main").await.expect("consumer");
        let dispatched = tokio::time::timeout(Duration::from_secs(2), consumer.next()).await;
        assert!(
            dispatched.is_err(),
            "a poison delivery must never be dispatched to the application"
        );

        assert_eq!(
            pool.queue_size("primary", &source)
                .await
                .expect("source size"),
            0,
            "without a DLX the documented policy is an explicit ack-and-log"
        );
        let errors = consumer.drain_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.kind == ConsumerErrorKind::MaxAttempts),
            "the poison settlement must surface a MaxAttempts error, got: {errors:?}"
        );

        pool.close().await.expect("close pool");
    }

    #[tokio::test]
    async fn real_broker_shared_dead_letter_queue_routes_per_source_routing_keys() {
        // Two source queues share ONE dead-letter queue with per-source
        // default routing keys. Before the F-05 fix only the first
        // (dlq, routing_key) binding was declared, so a poison message from
        // the second subscription was silently dropped by the DLX (its
        // republish is not mandatory). This test dead-letters through the
        // SECOND binding end to end.
        let suffix = unique_suffix();
        let (source_one, source_two, dlx, dlq) = declare_shared_dlq_topology(&suffix).await;

        let pool = ClientPool::production(shared_dlq_pool_config(
            source_one.clone(),
            source_two.clone(),
            dlx.clone(),
            dlq.clone(),
        ));

        // Poison the SECOND subscription: it must be dead-lettered into the
        // shared DLQ through the second (dlq, routing_key) binding.
        pool.publish_batch(vec![(
            "primary".into(),
            poison_request(&format!("dlq-share-{suffix}"), &source_two),
        )])
        .await
        .expect("publish poison to the second source");

        let consumer = pool.consumer("main").await.expect("consumer");
        let dispatched = tokio::time::timeout(Duration::from_secs(2), consumer.next()).await;
        assert!(
            dispatched.is_err(),
            "a poison delivery must never be dispatched to the application",
        );

        assert_eq!(
            pool.queue_size("primary", &source_two)
                .await
                .expect("source two size"),
            0,
            "the poison delivery must be settled out of the source queue",
        );
        assert_eq!(
            pool.queue_size("primary", &dlq).await.expect("dlq size"),
            1,
            "the second subscription's dead-letter routing key must reach the shared DLQ",
        );
        let errors = consumer.drain_errors();
        assert!(
            errors
                .iter()
                .any(|error| error.kind == ConsumerErrorKind::MaxAttempts),
            "the poison settlement must surface a MaxAttempts error, got: {errors:?}",
        );

        pool.close().await.expect("close pool");
    }

    /// Declares two source queues and a DLX/DLQ pair shared by both, one
    /// dead-letter binding per (DLQ, routing key) pair, against the lab.
    async fn declare_shared_dlq_topology(suffix: &str) -> (String, String, String, String) {
        let source_one = format!("rabbit-rs-it-dlq-share-a-{suffix}");
        let source_two = format!("rabbit-rs-it-dlq-share-b-{suffix}");
        let dlx = format!("rabbit-rs-it-dlq-share-{suffix}.dlx");
        let dlq = format!("rabbit-rs-it-dlq-share-{suffix}.failed");

        let conn = LapinTransport
            .connect(&lab_broker("topology", "/orders-eu"))
            .await
            .expect("connect to lab");
        let channel = conn.open_publisher().await.expect("publisher channel");

        let definition = TopologyDefinition::new(
            vec![],
            vec![
                QueueDefinition::new(&source_one),
                QueueDefinition::new(&source_two),
            ],
            vec![],
        )
        .with_dead_letter(DeadLetterDefinition::new(
            &source_one,
            &dlx,
            &dlq,
            &source_one,
        ))
        .with_dead_letter(DeadLetterDefinition::new(
            &source_two,
            &dlx,
            &dlq,
            &source_two,
        ));
        let plan = TopologyPlan::compile(TopologyMode::Declare, definition).expect("compile plan");
        assert_eq!(
            plan.bindings()
                .iter()
                .filter(|binding| binding.queue == dlq)
                .count(),
            2,
            "one binding per (dlq, routing_key) pair in the compiled plan",
        );

        TopologyReconciler::new()
            .reconcile(channel.as_ref(), &plan, 1)
            .await
            .expect("declare shared-dlq topology");

        channel.close().await.expect("close channel");
        conn.close().await.expect("close connection");

        (source_one, source_two, dlx, dlq)
    }

    /// Pool with one worker subscribing to both sources, dead-lettering into
    /// the shared DLQ (default per-source routing keys, `TopologyMode::External`).
    fn shared_dlq_pool_config(
        source_one: String,
        source_two: String,
        dlx: String,
        dlq: String,
    ) -> Arc<rabbit_rs_core::config::ValidatedConfig> {
        let subscription = |name: &str, queue: String| SubscriptionConfig {
            name: name.to_owned(),
            broker: "primary".to_owned(),
            queue,
            weight: 1,
            prefetch: PrefetchConfig::Fixed(8),
            max_buffered_bytes: 64 * 1024 * 1024,
            early_ack: false,
            no_ack: false,
        };

        Arc::new(
            rabbit_rs_core::config::Config {
                brokers: vec![lab_broker("primary", "/orders-eu")],
                workers: vec![WorkerProfile {
                    name: "main".to_owned(),
                    subscriptions: vec![
                        subscription("share-a", source_one),
                        subscription("share-b", source_two),
                    ],
                    scheduler: SchedulerConfig::weighted_fair(),
                }],
                topology_mode: TopologyMode::External,
                routes: BTreeMap::new(),
                delay: DelayConfig::default(),
                dead_letter: Some(DeadLetterConfig {
                    enabled: true,
                    exchange: dlx,
                    queue: dlq,
                    routing_key: None,
                }),
                delivery_limit: None,
                publisher: PublisherConfigSection::default(),
                consumer: ConsumerConfigSection::default(),
                queue_type: QueueKind::Quorum,
                queue_durable: true,
            }
            .validate()
            .expect("valid config"),
        )
    }
}
