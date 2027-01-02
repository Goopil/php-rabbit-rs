use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use rabbit_rs_core::{
    client::{ClientErrorKind, ClientPool},
    config::{
        BrokerConfig, Config, ConsumerConfigSection, DelayConfig, DelayMode, PrefetchConfig,
        PublisherConfigSection, ReliableDelayConfig, ReliableDelayDestination, SafetyMode,
        SchedulerConfig, SubscriptionConfig, TopologyMode, WorkerProfile,
    },
    consumer::{
        ConsumerErrorKind, ConsumerSet, DeliveryState, PauseCause, PauseReason, Subscription,
        SubscriptionId, SubscriptionPolicy,
    },
    metrics::Metrics,
    pool::ConnectionKey,
    publisher::{Destination, MessageProperties, PublishRequest, PublisherActor, PublisherConfig},
    topology::delay::{DelayStrategy, TtlBucketPlan},
    transport::{
        Delivery as TransportDelivery, PublishConfirmation, QueueKind, ReturnedMessage, Transport,
        TransportError,
        mock::{MockTransport, TransportOperation},
    },
};

mod common;

mod helper {
    use super::*;

    pub fn broker(name: &str, vhost: &str) -> BrokerConfig {
        crate::common::broker(name, vhost, "guest")
    }

    pub fn worker_profile(name: &str, broker_name: &str, queue: &str) -> WorkerProfile {
        WorkerProfile {
            name: name.to_owned(),
            subscriptions: vec![SubscriptionConfig {
                name: queue.to_owned(),
                broker: broker_name.to_owned(),
                queue: queue.to_owned(),
                weight: 1,
                prefetch: PrefetchConfig::Fixed(8),
                max_buffered_bytes: 64 * 1024 * 1024,
                early_ack: false,
                no_ack: false,
            }],
            scheduler: SchedulerConfig::weighted_fair(),
        }
    }

    pub fn connection_key(name: &str, vhost: &str) -> ConnectionKey {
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

    pub fn delivery(tag: u64, payload: &'static [u8]) -> TransportDelivery {
        TransportDelivery {
            delivery_tag: tag,
            exchange: "jobs".to_owned(),
            routing_key: "high".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(BTreeMap::new()),
            payload: Bytes::from_static(payload),
        }
    }

    pub fn delivery_with_properties(
        tag: u64,
        payload: &'static [u8],
        message_id: &str,
        correlation_id: &str,
    ) -> TransportDelivery {
        let mut delivery = delivery(tag, payload);
        delivery.message_id = Some(message_id.to_owned());
        delivery.correlation_id = Some(correlation_id.to_owned());
        delivery
    }

    pub async fn subscription(
        transport: &MockTransport,
        id: &str,
        key: ConnectionKey,
        prefetch: u16,
    ) -> Subscription {
        // These tests exercise set/actor behavior, not subscription death:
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
            .prefetch(prefetch)
            .channel_id(prefetch)
            .policy(SubscriptionPolicy::new(1))
    }

    /// The production publisher shape: the pool always compiles a delay
    /// strategy, so delayed-release tests must exercise the routing actor.
    pub async fn publisher_with_strategy(
        transport: &MockTransport,
        delay_strategy: Option<rabbit_rs_core::topology::delay::DelayStrategy>,
    ) -> rabbit_rs_core::publisher::PublisherHandle {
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

    pub async fn let_sources_fill() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    pub async fn adaptive_subscription(
        transport: &MockTransport,
        id: &str,
        key: ConnectionKey,
    ) -> Subscription {
        subscription(transport, id, key, 16)
            .await
            .prefetch_config(PrefetchConfig::Adaptive {
                initial: 16,
                min: 1,
                max: 256,
                target_buffer: Duration::from_secs(5),
            })
    }

    pub async fn let_actor_process() {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    pub fn close_channel_count(transport: &MockTransport) -> usize {
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::CloseChannel))
            .count()
    }
}

use helper::*;

// ---------------------------------------------------------------------------
// Consumer semantics tests (from consumer_semantics.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn publisher_handle_exposes_its_confirm_timeout() {
    let transport = MockTransport::default();
    let channel = transport
        .connect(&broker("publisher", "/"))
        .await
        .expect("connection")
        .open_publisher()
        .await
        .expect("publisher channel");
    let timeout = Duration::from_millis(17);
    let publisher = PublisherActor::spawn_with_delay_strategy_and_metrics(
        Arc::from(channel),
        PublisherConfig::with_safety(8, timeout, SafetyMode::Safe),
        Metrics::default(),
        None,
    );

    assert_eq!(publisher.confirm_timeout(), timeout);
}

#[tokio::test]
async fn multiplexes_subscriptions_across_two_connections() {
    let first_transport = MockTransport::default();
    let second_transport = MockTransport::default();
    first_transport.push_delivery(Ok(delivery(1, b"first")));
    second_transport.push_delivery(Ok(delivery(2, b"second")));
    let subscriptions = vec![
        subscription(
            &first_transport,
            "first",
            connection_key("first", "/one"),
            4,
        )
        .await,
        subscription(
            &second_transport,
            "second",
            connection_key("second", "/two"),
            8,
        )
        .await,
    ];
    let consumer = ConsumerSet::spawn_with_metrics(subscriptions, Metrics::default())
        .await
        .expect("consumer set");
    let_sources_fill().await;

    let first = consumer.next().await.expect("first delivery");
    let second = consumer.next().await.expect("second delivery");
    let ids = BTreeSet::from([first.subscription.clone(), second.subscription.clone()]);

    assert_eq!(
        ids,
        BTreeSet::from([SubscriptionId::new("first"), SubscriptionId::new("second")])
    );
}

#[tokio::test]
async fn scheduler_selects_the_highest_priority_ready_buffer() {
    let low_transport = MockTransport::default();
    let high_transport = MockTransport::default();
    low_transport.push_delivery(Ok(delivery(1, b"low")));
    high_transport.push_delivery(Ok(delivery(2, b"high")));
    // Gate the low delivery so the low pump blocks until the high delivery
    // has been pushed. This ensures both deliveries are buffered before the
    // actor dispatches, so the scheduler can select by priority.
    let low_gate = low_transport.push_delivery_gate();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&low_transport, "low", connection_key("low", "/"), 4).await,
            subscription(&high_transport, "high", connection_key("high", "/"), 4).await,
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    // Let the high pump push its delivery.
    let_sources_fill().await;
    // Release the low gate so both deliveries are now buffered.
    let _ = low_gate.release();
    let_sources_fill().await;

    let selected = consumer.next().await.expect("delivery");

    assert_eq!(selected.subscription, SubscriptionId::new("high"));
}

#[tokio::test]
async fn applies_broker_qos_per_subscription_and_streams_deliveries() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 7).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    // There is no worker-level dispatch budget: broker QoS (prefetch=7) is the
    // only structural bound on un-acked deliveries, so both deliveries stream
    // through without waiting for a settlement.
    let first = consumer.next().await.expect("first");
    let second = consumer.next().await.expect("second");

    assert!(
        transport
            .operations()
            .contains(&TransportOperation::Qos { prefetch: 7 })
    );
    assert_eq!(first.payload, Bytes::from_static(b"first"));
    assert_eq!(second.payload, Bytes::from_static(b"second"));
}

#[tokio::test(start_paused = true)]
async fn expired_next_waiter_does_not_consume_the_following_delivery() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    // Each stream poll pops one gate: the first gate holds the first delivery
    // until released, the second gate holds the second delivery after the
    // first has been consumed.
    let first_gate = transport.push_delivery_gate();
    let second_gate = transport.push_delivery_gate();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let _ = first_gate.release();
    let first = consumer.next().await.expect("first delivery");

    // The second delivery is held at the pump — the waiter must time out
    // without consuming anything.
    let expired = tokio::time::timeout(Duration::from_millis(1), consumer.next()).await;
    assert!(expired.is_err());
    first.ack().await.expect("ACK");

    // The following delivery arrives after the waiter expired: it must still
    // be consumable.
    let _ = second_gate.release();
    let second = tokio::time::timeout(Duration::from_millis(1), consumer.next())
        .await
        .expect("second waiter receives buffered delivery")
        .expect("second delivery");
    assert_eq!(second.payload, Bytes::from_static(b"second"));
}

#[tokio::test(start_paused = true)]
async fn multiple_expired_waiters_preserve_buffer_order() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    transport.push_delivery(Ok(delivery(3, b"third")));
    let first_gate = transport.push_delivery_gate();
    let second_gate = transport.push_delivery_gate();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let _ = first_gate.release();
    let _first = consumer.next().await.expect("first delivery");

    // Both the second and third waiters expire while the second delivery is
    // held at the pump.
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_millis(1), consumer.next())
                .await
                .is_err()
        );
    }

    // Release the second delivery; the third flows freely behind it.
    let _ = second_gate.release();
    let second = consumer.next().await.expect("second delivery");
    assert_eq!(second.payload, Bytes::from_static(b"second"));
    let third = consumer.next().await.expect("third delivery");
    assert_eq!(third.payload, Bytes::from_static(b"third"));
}

#[tokio::test]
async fn consumer_tag_uses_the_raw_subscription_id() {
    let transport = MockTransport::default();

    let _consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let request = transport
        .operations()
        .into_iter()
        .find_map(|operation| match operation {
            TransportOperation::Consume(request) => Some(request),
            _ => None,
        })
        .expect("consume request");
    assert_eq!(request.consumer_tag, "rabbit-rs.jobs");
}

#[tokio::test(start_paused = true)]
async fn ack_uses_the_delivery_generation_and_channel() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(42, b"job")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.ack().await.expect("ACK");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    assert_eq!(item.state(), DeliveryState::Acked);
    assert!(transport.operations().contains(&TransportOperation::Ack {
        delivery_tag: 42,
        multiple: true,
    }));
}

#[tokio::test]
async fn preserves_incoming_message_and_correlation_ids() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_properties(
        42,
        b"job",
        "broker-message-id",
        "trace-id",
    )));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let item = consumer.next().await.expect("delivery");

    assert_eq!(item.id.as_str(), "broker-message-id");
    assert_eq!(item.correlation_id.as_deref(), Some("trace-id"));
}

#[tokio::test]
async fn synthesizes_message_id_only_when_the_transport_property_is_absent() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(42, b"job")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let item = consumer.next().await.expect("delivery");

    assert_eq!(item.id.as_str(), "1:4:42");
    assert_eq!(item.correlation_id, None);
}

#[tokio::test]
async fn partial_consumer_spawn_closes_all_open_channels() {
    let transport = MockTransport::default();
    let first = subscription(&transport, "first", connection_key("first", "/"), 4).await;
    let second = subscription(&transport, "second", connection_key("second", "/"), 4).await;
    transport.push_consumer_result(Ok(()));
    transport.push_consumer_result(Ok(()));
    transport.push_consumer_result(Ok(()));
    transport.push_consumer_result(Err(TransportError::connection("consume failed")));

    ConsumerSet::spawn_with_metrics(vec![first, second], Metrics::default())
        .await
        .expect_err("second consumer registration fails");

    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|operation| matches!(operation, TransportOperation::CloseChannel))
            .count(),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn source_errors_are_bounded_so_a_delivery_cannot_be_starved() {
    let transport = MockTransport::default();
    for index in 0..100 {
        transport.push_delivery(Err(TransportError::connection(format!(
            "source failure {index}"
        ))));
    }
    transport.push_delivery(Ok(delivery(42, b"job")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 1).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    // Let pumps push all deliveries and errors, and let the actor drain
    // source_errors into the flume buffer. The source_errors deque is
    // bounded to SOURCE_ERROR_CAPACITY (64) and the flume handoff window
    // adds at most 2 (prefetch 1 × 2), so at most 66 errors can surface
    // before the delivery; older errors are dropped on the floor.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let mut surfaced_errors = 0;
    loop {
        match consumer.next().await {
            Ok(delivery) => {
                assert_eq!(delivery.payload, b"job"[..]);
                break;
            }
            Err(error) => {
                assert_eq!(error.kind(), ConsumerErrorKind::Transport);
                surfaced_errors += 1;
                assert!(
                    surfaced_errors <= 66,
                    "source errors must be bounded (64 retained + 2 buffered), got {surfaced_errors}"
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn transport_settlement_error_marks_the_delivery_lost() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(42, b"job")));
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await;
    transport.push_consumer_result(Ok(()));
    transport.push_consumer_result(Ok(()));
    transport.push_consumer_result(Err(TransportError::connection("channel closed")));
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.ack().await.expect("ACK enqueued (fire-and-forget)");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let errors = consumer.drain_errors();
    assert!(!errors.is_empty(), "expected transport settlement error");
    assert_eq!(errors[0].kind, ConsumerErrorKind::Transport);
    assert_eq!(item.state(), DeliveryState::Lost);
    assert_eq!(
        item.ack()
            .await
            .expect_err("lost token remains terminal")
            .kind(),
        ConsumerErrorKind::AlreadySettled
    );
}

#[tokio::test(start_paused = true)]
async fn release_zero_uses_basic_reject_with_requeue() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(9, b"job")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.release(Duration::ZERO)
        .await
        .expect("release enqueued");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    assert_eq!(item.state(), DeliveryState::Rejected);
    assert!(
        transport
            .operations()
            .contains(&TransportOperation::Reject {
                delivery_tag: 9,
                requeue: true,
            })
    );
}

#[tokio::test(start_paused = true)]
async fn classic_style_immediate_redeliveries_keep_the_same_reported_attempt() {
    let transport = MockTransport::default();
    for tag in 1..=5 {
        let mut item = delivery(tag, b"same message");
        item.redelivered = tag > 1;
        item.message_id = Some("stable-id".to_owned());
        transport.push_delivery(Ok(item));
    }
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    for tag in 1..=5 {
        let item = consumer.next().await.expect("scripted delivery");
        assert_eq!(item.id.as_str(), "stable-id");
        assert_eq!(item.attempts, if tag == 1 { 1 } else { 2 });
        item.release(Duration::ZERO)
            .await
            .expect("release enqueued");
    }
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    for tag in 1..=5 {
        assert!(
            transport
                .operations()
                .contains(&TransportOperation::Reject {
                    delivery_tag: tag,
                    requeue: true,
                })
        );
    }
}

#[tokio::test(start_paused = true)]
async fn delayed_release_publishes_confirms_then_acks_original() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_properties(
        11,
        b"job",
        "broker-message-id",
        "trace-id",
    )));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    // The production publisher always carries the compiled delay strategy:
    // the release request carries the ORIGINAL destination and the raw delay,
    // and the publisher actor performs the (single) delayed routing.
    let publisher = publisher_with_strategy(&transport, Some(DelayStrategy::Plugin)).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("jobs", "high"))
        .delay_strategy(DelayStrategy::Plugin);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.release(Duration::from_secs(5))
        .await
        .expect("delayed release enqueued");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let operations = transport.operations();
    let publish = operations
        .iter()
        .position(|operation| matches!(operation, TransportOperation::Publish(_)))
        .expect("republish");
    let transport_request = operations
        .iter()
        .find_map(|operation| match operation {
            TransportOperation::Publish(request) => Some(request),
            _ => None,
        })
        .expect("published request");
    let ack = operations
        .iter()
        .position(|operation| {
            matches!(
                operation,
                TransportOperation::Ack {
                    delivery_tag: 11,
                    ..
                }
            )
        })
        .expect("ACK original");
    assert!(publish < ack);
    assert_eq!(transport_request.exchange.as_ref(), "jobs.delayed");
    assert_ne!(
        transport_request.exchange.as_ref(),
        "jobs.delayed.delayed",
        "the delayed exchange must be routed exactly once, not re-routed onto a nested name"
    );
    assert!(
        operations.iter().any(|operation| matches!(
            operation,
            TransportOperation::DeclareExchange(spec) if spec.name == "jobs.delayed"
        )),
        "the delayed exchange must be declared before the first delayed release"
    );
    assert_eq!(
        transport_request.properties.message_id.as_deref(),
        Some("broker-message-id")
    );
    assert_eq!(
        transport_request.properties.correlation_id.as_deref(),
        Some("trace-id")
    );
    assert_eq!(
        transport_request.properties.delay_ms,
        Some(5_000),
        "the x-delay header must carry the release delay"
    );
}

/// A delayed release under TTL mode must declare the synthesized delay queue
/// before publishing to it: the release request carries the original
/// destination and raw delay, and the publisher actor lazily declares the
/// queue its routing selects (a publish to a never-declared queue would close
/// the channel with 404 and loop the redelivery).
#[tokio::test(start_paused = true)]
async fn delayed_release_ttl_declares_the_delay_queue_before_publishing() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(13, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let plan = TtlBucketPlan::compile(&DelayConfig::default()).expect("TTL plan");
    let publisher =
        publisher_with_strategy(&transport, Some(DelayStrategy::TtlBuckets(plan.clone()))).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("jobs", "high"))
        .delay_strategy(DelayStrategy::TtlBuckets(plan));
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.release(Duration::from_secs(5))
        .await
        .expect("delayed release enqueued");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let operations = transport.operations();
    let publish_position = operations
        .iter()
        .position(|operation| matches!(operation, TransportOperation::Publish(_)))
        .expect("republish");
    assert!(
        operations[..publish_position]
            .iter()
            .any(|operation| matches!(
                operation,
                TransportOperation::DeclareQueue(spec)
                    if spec.message_ttl == Some(Duration::from_secs(5))
                        && spec.dead_letter_exchange.as_deref() == Some("jobs")
            )),
        "the TTL delay queue must be declared before the delayed release publish"
    );

    let transport_request = operations
        .iter()
        .find_map(|operation| match operation {
            TransportOperation::Publish(request) => Some(request),
            _ => None,
        })
        .expect("published request");
    assert_eq!(transport_request.exchange.as_ref(), "");
    assert!(
        transport_request
            .routing_key
            .starts_with("rabbit-rs.delay."),
        "the release must publish to the synthesized delay queue, got {}",
        transport_request.routing_key
    );
    assert_eq!(
        transport_request.properties.delay_ms, None,
        "TTL deferral goes through the queue TTL, not an x-delay header"
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_delayed_release_retries_timeout_with_same_identity() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_properties(
        21,
        b"job",
        "stable-timeout-id",
        "trace",
    )));
    let late = transport.push_controlled_confirmation();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".into(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_secs(6)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!consumer.drain_errors().is_empty());
    assert!(!transport.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 21,
            ..
        }
    )));
    let _ = late.resolve(Ok(PublishConfirmation::Ack(None)));
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    let ops = transport.operations();
    let requests: Vec<_> = ops
        .iter()
        .filter_map(|op| match op {
            TransportOperation::Publish(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].properties.message_id,
        requests[1].properties.message_id
    );
    assert!(ops.iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 21,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn reliable_delayed_release_returned_keeps_original_unacknowledged() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(20, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(Some(ReturnedMessage {
        reply_code: 312,
        reply_text: "NO_ROUTE".into(),
        exchange: String::new(),
        routing_key: "missing".into(),
        payload: Bytes::from_static(b"job"),
    }))));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".into(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(!consumer.drain_errors().is_empty());
    assert_eq!(item.state(), DeliveryState::Pending);
    assert!(!transport.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 20,
            ..
        } | TransportOperation::Reject {
            delivery_tag: 20,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn reliable_retry_preserves_unacked_hole_when_later_delivery_is_acked() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(18, b"first")));
    transport.push_delivery(Ok(delivery(19, b"second")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let first = consumer.next().await.unwrap();
    let second = consumer.next().await.unwrap();
    first.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!consumer.drain_errors().is_empty());
    let ack_gate = transport.push_ack_gate();
    second.ack().await.unwrap();
    ack_gate.wait_entered().await;
    tokio::time::advance(Duration::from_millis(500)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let before_retry = transport.operations();
    assert!(!before_retry.iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 18,
            ..
        } | TransportOperation::Ack {
            delivery_tag: 19,
            multiple: true
        }
    )));
    assert!(
        before_retry.iter().any(|op| matches!(
            op,
            TransportOperation::Ack {
                delivery_tag: 19,
                multiple: false
            }
        )),
        "a later completed delivery must be acknowledged during backoff"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        1,
        "a retry must wait until the previous channel settlement completes"
    );
    assert!(ack_gate.release());
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let ops = transport.operations();
    let first_ack = ops
        .iter()
        .position(|op| {
            matches!(
                op,
                TransportOperation::Ack {
                    delivery_tag: 18,
                    ..
                }
            )
        })
        .expect("confirmed retry acked");
    let second_ack = ops
        .iter()
        .position(|op| {
            matches!(
                op,
                TransportOperation::Ack {
                    delivery_tag: 19,
                    ..
                }
            )
        })
        .expect("later delivery acked");
    assert!(second_ack < first_ack);
}

fn reliable_jobs_strategy() -> DelayStrategy {
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap())
}

#[tokio::test(start_paused = true)]
async fn reliable_queued_first_release_is_lost_when_close_drain_times_out() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let first = consumer.next().await.unwrap();
    let second = consumer.next().await.unwrap();
    let gate = transport.push_ack_gate();
    first.ack().await.unwrap();
    gate.wait_entered().await;
    second.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    consumer.close().await.unwrap();
    assert_eq!(second.state(), DeliveryState::Lost);
    assert!(!gate.release());
    assert!(
        !transport
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Publish(_)))
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_in_flight_first_release_is_lost_when_close_drain_times_out() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"job")));
    let confirmation = transport.push_controlled_confirmation();
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..100 {
        if transport
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Publish(_)))
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        transport
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Publish(_)))
    );
    consumer.close().await.unwrap();
    assert_eq!(item.state(), DeliveryState::Lost);
    let _ = confirmation.resolve(Ok(PublishConfirmation::Ack(None)));
}

#[tokio::test(start_paused = true)]
async fn reliable_in_flight_retry_can_finish_during_close_drain() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    let confirmation = transport.push_controlled_confirmation();
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..100 {
        if !consumer.drain_errors().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..100 {
        if transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count()
            == 2
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        2
    );
    let close = tokio::spawn(async move { consumer.close().await });
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(!close.is_finished());
    assert!(confirmation.resolve(Ok(PublishConfirmation::Ack(None))));
    close.await.unwrap().unwrap();
    assert_eq!(item.state(), DeliveryState::Acked);
}

#[tokio::test(start_paused = true)]
async fn reliable_in_flight_retry_is_lost_when_close_drain_times_out() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    let confirmation = transport.push_controlled_confirmation();
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..100 {
        if !consumer.drain_errors().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..100 {
        if transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count()
            == 2
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        2
    );
    consumer.close().await.unwrap();
    assert_eq!(
        item.state(),
        DeliveryState::Lost,
        "a timed-out in-flight retry must not remain pending"
    );
    let _ = confirmation.resolve(Ok(PublishConfirmation::Ack(None)));
}

#[tokio::test(start_paused = true)]
async fn reliable_queued_retry_does_not_publish_during_close() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let first = consumer.next().await.unwrap();
    let second = consumer.next().await.unwrap();
    first.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(!consumer.drain_errors().is_empty());
    let gate = transport.push_ack_gate();
    second.ack().await.unwrap();
    gate.wait_entered().await;
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    let close = tokio::spawn(async move { consumer.close().await });
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(gate.release());
    close.await.unwrap().unwrap();
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        1
    );
    assert_eq!(first.state(), DeliveryState::Lost);
}

#[tokio::test(start_paused = true)]
async fn reliable_queued_retry_is_lost_when_close_drain_times_out() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let first = consumer.next().await.unwrap();
    let second = consumer.next().await.unwrap();
    first.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(!consumer.drain_errors().is_empty());
    let gate = transport.push_ack_gate();
    second.ack().await.unwrap();
    gate.wait_entered().await;
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    consumer.close().await.unwrap();
    assert_eq!(first.state(), DeliveryState::Lost);
    assert!(!gate.release());
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_delayed_release_retries_nack_without_acking_original() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_properties(
        15,
        b"job",
        "stable-id",
        "trace",
    )));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;
    assert!(!transport.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 15,
            ..
        }
    )));
    assert!(!consumer.drain_errors().is_empty());
    tokio::time::advance(Duration::from_millis(500)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        1
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let operations = transport.operations();
    let requests: Vec<_> = operations
        .iter()
        .filter_map(|op| match op {
            TransportOperation::Publish(request) => Some(request),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].properties.message_id,
        requests[1].properties.message_id
    );
    assert_eq!(requests[0].payload, requests[1].payload);
    assert!(operations.iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 15,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn reliable_delayed_release_does_not_retry_durable_failure_forever() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(22, b"job")));
    for _ in 0..20 {
        transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    }
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..12 {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(32)).await;
    }
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let operations = transport.operations();
    let send_count = operations
        .iter()
        .filter(|op| matches!(op, TransportOperation::Publish(_)))
        .count();
    assert!(
        send_count <= 5,
        "durable failure retried {send_count} times"
    );
    assert!(send_count > 1, "transient failures should be retried");
    assert_eq!(item.state(), DeliveryState::Pending);
    assert!(!operations.iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 22,
            ..
        } | TransportOperation::Reject {
            delivery_tag: 22,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn reliable_delayed_release_does_not_retry_after_consumer_close() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(16, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    tokio::time::advance(Duration::from_millis(10)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(consumer.drain_errors().len(), 1);
    tokio::time::advance(Duration::from_millis(700)).await;
    consumer.close().await.unwrap();
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        1
    );
    assert!(!transport.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 16,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn repeated_public_close_returns_without_waiting_for_actor() {
    let transport = MockTransport::default();
    let gate = transport.push_close_channel_gate();
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let first = tokio::spawn({
        let consumer = consumer.clone();
        async move { consumer.close().await }
    });
    gate.wait_entered().await;
    consumer.close().await.unwrap();
    first.abort();
    consumer.close().await.unwrap();
    let _ = gate.release();
    consumer.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reliable_delayed_release_over_largest_bucket_does_not_ack_original() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(17, b"job")));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        buckets: vec![Duration::from_secs(1)],
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    tokio::time::advance(Duration::from_millis(10)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!consumer.drain_errors().is_empty());
    let incidents = consumer.paused_subscriptions().await.unwrap();
    assert_eq!(incidents[0].cause, PauseCause::DelayNotSupported);
    assert_eq!(incidents[0].message_id_sha256, None);
    assert_eq!(item.state(), DeliveryState::Pending);
    assert!(!transport.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 17,
            ..
        } | TransportOperation::Reject {
            delivery_tag: 17,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn reliable_consumer_rejects_duplicate_subscription_ids_before_broker_io() {
    let transport = MockTransport::default();
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let a = subscription(&transport, "jobs", connection_key("a", "/"), 4)
        .await
        .delay_strategy(strategy.clone());
    let b = subscription(&transport, "jobs", connection_key("b", "/"), 4)
        .await
        .delay_strategy(strategy);
    let operations_before = transport.operations().len();
    let Err(error) = ConsumerSet::spawn_with_metrics(vec![a, b], Metrics::default()).await else {
        panic!("duplicate subscription IDs must be rejected");
    };
    assert_eq!(error.kind(), ConsumerErrorKind::InvalidSubscription);
    assert_eq!(transport.operations().len(), operations_before);
}

#[tokio::test(start_paused = true)]
async fn reliable_delay_disallowed_release_keeps_original_pending() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(14, b"job")));
    let delay = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    let strategy = DelayStrategy::TtlBuckets(TtlBucketPlan::compile(&delay).unwrap());
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("jobs", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    assert_eq!(item.state(), DeliveryState::Pending);
    assert!(!transport.operations().iter().any(|operation| matches!(
        operation,
        TransportOperation::Ack {
            delivery_tag: 14,
            ..
        } | TransportOperation::Reject {
            delivery_tag: 14,
            ..
        } | TransportOperation::Publish(_)
    )));
    let errors = consumer.drain_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind, ConsumerErrorKind::Publish);
}

#[tokio::test(start_paused = true)]
async fn reliable_subscription_rejects_nonconfirming_publishers_before_consume() {
    for safety in [SafetyMode::Unsafe, SafetyMode::Blind] {
        let transport = MockTransport::default();
        let channel = transport
            .connect(&broker("publisher", "/"))
            .await
            .unwrap()
            .open_publisher()
            .await
            .unwrap();
        let strategy = reliable_jobs_strategy();
        let publisher = PublisherActor::spawn_with_delay_strategy_and_metrics(
            Arc::from(channel),
            PublisherConfig::with_safety(32, Duration::from_secs(5), safety),
            Metrics::default(),
            Some(strategy.clone()),
        );
        let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
            .await
            .delayed_publisher(publisher, Destination::new("", "jobs"))
            .delay_strategy(strategy);
        let result = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default()).await;
        let Err(error) = result else {
            panic!("reliable TTL must reject a {safety:?} publisher");
        };
        assert_eq!(error.kind(), ConsumerErrorKind::InvalidSubscription);
        assert!(
            !transport
                .operations()
                .iter()
                .any(|operation| matches!(operation, TransportOperation::Consume { .. }))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn reliable_subscription_rejects_publishers_with_a_different_delay_strategy() {
    let different_plan = DelayConfig {
        mode: DelayMode::TtlReliable,
        reliable: Some(ReliableDelayConfig {
            max_messages: 101,
            max_bytes: 10000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: "jobs".to_owned(),
            }],
        }),
        ..DelayConfig::default()
    };
    for publisher_strategy in [
        None,
        Some(DelayStrategy::Plugin),
        Some(DelayStrategy::TtlBuckets(
            TtlBucketPlan::compile(&different_plan).unwrap(),
        )),
    ] {
        let transport = MockTransport::default();
        let publisher = publisher_with_strategy(&transport, publisher_strategy).await;
        let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
            .await
            .delayed_publisher(publisher, Destination::new("", "jobs"))
            .delay_strategy(reliable_jobs_strategy());
        let result = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default()).await;
        let Err(error) = result else {
            panic!("reliable TTL must reject a mismatched publisher strategy");
        };
        assert_eq!(error.kind(), ConsumerErrorKind::InvalidSubscription);
        assert!(
            !transport
                .operations()
                .iter()
                .any(|operation| matches!(operation, TransportOperation::Consume { .. }))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn legacy_subscription_still_accepts_nonconfirming_publisher() {
    let transport = MockTransport::default();
    let channel = transport
        .connect(&broker("publisher", "/"))
        .await
        .unwrap()
        .open_publisher()
        .await
        .unwrap();
    let publisher = PublisherActor::spawn_with_delay_strategy_and_metrics(
        Arc::from(channel),
        PublisherConfig::with_safety(32, Duration::from_secs(5), SafetyMode::Unsafe),
        Metrics::default(),
        Some(DelayStrategy::Plugin),
    );
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("", "jobs"))
        .delay_strategy(DelayStrategy::Plugin);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    assert!(
        transport
            .operations()
            .iter()
            .any(|operation| matches!(operation, TransportOperation::Consume { .. }))
    );
    consumer.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reliable_release_after_source_pause_reports_its_sanitized_cause() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_properties(
        23,
        b"job",
        "amqp://secret:password@host/\nprivate",
        "",
    )));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("not-allowed", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    transport.push_delivery(Err(TransportError::connection("secret broker error")));
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    let incidents = consumer.paused_subscriptions().await.unwrap();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].kind, PauseReason::SourceUnavailable);

    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert_eq!(item.state(), DeliveryState::Pending);
    assert_eq!(consumer.paused_subscriptions().await.unwrap(), incidents);
    let errors = consumer.drain_errors();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].message.contains("DestinationNotAllowed"));
    assert!(
        errors[0]
            .message
            .contains("981d1505a417fe780a228a845c3c8e78ea0fa54420ff30bea49fb4c9625e27fa")
    );
    assert!(!errors[0].message.contains("secret"));
    assert!(!errors[0].message.contains('\n'));
}

#[tokio::test(start_paused = true)]
async fn reliable_permanent_release_failure_pauses_affected_subscription() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_properties(
        23,
        b"job",
        "amqp://secret:password@host/\nprivate",
        "",
    )));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("not-allowed", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let item = consumer.next().await.unwrap();
    item.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert_eq!(item.state(), DeliveryState::Pending);
    let incidents = consumer.paused_subscriptions().await.unwrap();
    assert_eq!(incidents.len(), 1);
    assert_eq!(incidents[0].subscription.as_str(), "jobs");
    assert_eq!(incidents[0].delivery_tag, 23);
    assert_eq!(incidents[0].kind, PauseReason::Publish);
    assert_eq!(incidents[0].cause, PauseCause::DestinationNotAllowed);
    assert_eq!(
        incidents[0].message_id_sha256.as_deref(),
        Some("981d1505a417fe780a228a845c3c8e78ea0fa54420ff30bea49fb4c9625e27fa")
    );
    assert!(!format!("{incidents:?}").contains("secret"));
    let errors = consumer.drain_errors();
    assert!(!format!("{errors:?}").contains("secret"));
    assert_eq!(consumer.paused_subscriptions().await.unwrap(), incidents);
    assert_eq!(
        item.ack().await.unwrap_err().kind(),
        ConsumerErrorKind::AlreadySettled
    );
    assert!(
        transport.operations().iter().any(|operation| matches!(
            operation,
            TransportOperation::Cancel { consumer_tag } if consumer_tag == "rabbit-rs.jobs"
        )),
        "a permanent failure must stop admission for the affected subscription"
    );
    assert!(!transport.operations().iter().any(|operation| matches!(
        operation,
        TransportOperation::Ack {
            delivery_tag: 23,
            ..
        } | TransportOperation::Reject {
            delivery_tag: 23,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn reliable_paused_delivery_cannot_be_crossed_by_settle_through() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&transport, Some(strategy.clone())).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("not-allowed", "jobs"))
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();
    let first = consumer.next().await.unwrap();
    let second = consumer.next().await.unwrap();
    first.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    let _ = consumer.drain_errors();
    consumer
        .try_settle_through(second.inner_token().clone())
        .unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(
        !transport
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Ack { .. }))
    );
    assert_eq!(first.state(), DeliveryState::Pending);
    assert_eq!(second.state(), DeliveryState::Pending);
    assert!(
        consumer
            .drain_errors()
            .iter()
            .any(|error| error.kind == ConsumerErrorKind::SettlementInProgress)
    );
}

#[tokio::test(start_paused = true)]
async fn reliable_pause_does_not_block_other_subscription() {
    let affected = MockTransport::default();
    let other = MockTransport::default();
    affected.push_delivery(Ok(delivery(23, b"first")));
    let strategy = reliable_jobs_strategy();
    let publisher = publisher_with_strategy(&affected, Some(strategy.clone())).await;
    let first = subscription(&affected, "jobs", connection_key("jobs", "/"), 2)
        .await
        .delayed_publisher(publisher, Destination::new("not-allowed", "jobs"))
        .delay_strategy(strategy.clone());
    let second = subscription(&other, "other", connection_key("other", "/"), 2)
        .await
        .delay_strategy(strategy);
    let consumer = ConsumerSet::spawn_with_metrics(vec![first, second], Metrics::default())
        .await
        .unwrap();
    let failed = consumer.next().await.unwrap();
    failed.release(Duration::from_secs(5)).await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(
        affected
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Cancel { .. }))
    );
    other.push_delivery(Ok(delivery(24, b"other")));
    let next = tokio::time::timeout(Duration::from_millis(100), consumer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.subscription.as_str(), "other");
    next.ack().await.unwrap();
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    assert!(other.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 24,
            ..
        }
    )));
    assert_eq!(failed.state(), DeliveryState::Pending);
}

#[tokio::test(start_paused = true)]
async fn failed_delayed_publish_does_not_ack_the_original() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(12, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    let publisher = publisher_with_strategy(&transport, Some(DelayStrategy::Plugin)).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("jobs", "high"))
        .delay_strategy(DelayStrategy::Plugin);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .expect("consumer set");
    let item = consumer.next().await.expect("delivery");

    item.release(Duration::from_secs(5))
        .await
        .expect("release enqueued (fire-and-forget)");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    assert_eq!(item.state(), DeliveryState::Pending);
    assert!(!transport.operations().iter().any(|operation| matches!(
        operation,
        TransportOperation::Ack {
            delivery_tag: 12,
            ..
        }
    )));
    assert!(
        !consumer.drain_errors().is_empty(),
        "expected a settlement error for the failed publish"
    );
}

#[tokio::test(start_paused = true)]
async fn retryable_settlement_failure_preserves_ledger_and_allows_retry() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    // The delayed release will fail with a Nack confirmation (retryable:
    // ConsumerErrorKind::Publish, NOT StaleGeneration/Transport).
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    let publisher = publisher_with_strategy(&transport, Some(DelayStrategy::Plugin)).await;
    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4)
        .await
        .delayed_publisher(publisher, Destination::new("jobs", "high"))
        .delay_strategy(DelayStrategy::Plugin);
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .expect("consumer set");

    let d1 = consumer.next().await.expect("delivery 1");
    let d2 = consumer.next().await.expect("delivery 2");

    // Attempt delayed release — fire-and-forget enqueues the command.
    d1.release(Duration::from_secs(5))
        .await
        .expect("release enqueued");

    // Let the actor process the settlement. The publish gets a Nack
    // confirmation, which is a retryable error (ConsumerErrorKind::Publish).
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let errors = consumer.drain_errors();
    assert!(!errors.is_empty(), "expected a retryable settlement error");
    assert!(
        !matches!(
            errors[0].kind,
            ConsumerErrorKind::StaleGeneration | ConsumerErrorKind::Transport
        ),
        "failure must be retryable, not terminal"
    );
    assert_eq!(
        d1.state(),
        DeliveryState::Pending,
        "delivery stays Pending for retry"
    );

    // Retry the release with a zero delay (immediate reject) — should succeed,
    // proving the ledger entry was preserved for retry.
    d1.release(Duration::ZERO)
        .await
        .expect("retry release enqueued");
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;
    assert_eq!(d1.state(), DeliveryState::Rejected);

    // The second delivery is unaffected and can still be settled.
    d2.ack().await.expect("ack d2 enqueued");
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;
    assert_eq!(d2.state(), DeliveryState::Acked);

    let _ = consumer.close().await;
}

#[tokio::test]
async fn consumer_tag_uses_subscription_name_without_debug_wrapper() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"job")));
    let _consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(
                &transport,
                "orders_high",
                connection_key("orders_high", "/"),
                4,
            )
            .await,
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let consume_ops: Vec<_> = transport
        .operations()
        .into_iter()
        .filter(|op| matches!(op, TransportOperation::Consume(_)))
        .collect();
    assert!(!consume_ops.is_empty(), "consume was registered");

    if let TransportOperation::Consume(request) = &consume_ops[0] {
        assert!(
            request.consumer_tag.contains("orders_high"),
            "tag should contain the subscription name: {}",
            request.consumer_tag
        );
        assert!(
            !request.consumer_tag.contains("SubscriptionId"),
            "tag must not contain the Debug wrapper: {}",
            request.consumer_tag
        );
        assert!(
            !request.consumer_tag.contains('"'),
            "tag must not contain quotes from Debug: {}",
            request.consumer_tag
        );
    }
}

#[tokio::test]
async fn source_errors_are_bounded_so_deliveries_are_not_starved() {
    let transport = MockTransport::default();
    for _ in 0..200 {
        transport.push_delivery(Err(rabbit_rs_core::transport::TransportError::connection(
            "flapping",
        )));
    }
    transport.push_delivery(Ok(delivery(1, b"job")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    let mut got_errors = 0;
    let mut got_delivery = false;
    for _ in 0..300 {
        match consumer.next().await {
            Ok(item) => {
                item.ack().await.expect("ACK");
                got_delivery = true;
                break;
            }
            Err(error) => {
                assert_eq!(error.kind(), ConsumerErrorKind::Transport);
                got_errors += 1;
            }
        }
    }
    assert!(
        got_delivery,
        "good delivery must surface after bounded errors"
    );
    assert!(
        got_errors <= 64 + 8,
        "source errors must be bounded (64 retained + 8 buffered for prefetch 4), got {got_errors}"
    );
}

#[tokio::test]
async fn close_wakes_pending_next_with_a_typed_error() {
    let transport = MockTransport::default();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let waiting_consumer = consumer.clone();
    let waiting = tokio::spawn(async move { waiting_consumer.next().await });
    tokio::task::yield_now().await;

    consumer.close().await.expect("close");
    let error = waiting.await.expect("join").expect_err("closed consumer");

    assert_eq!(error.kind(), ConsumerErrorKind::Closed);
}

// ---------------------------------------------------------------------------
// Consumer cleanup tests (from consumer_cleanup.rs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drop_closes_subscription_channels_without_explicit_close() {
    let transport = MockTransport::default();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    drop(consumer);
    let_actor_process().await;

    assert_eq!(
        close_channel_count(&transport),
        1,
        "dropping ConsumerHandle must close all subscription channels"
    );
}

#[tokio::test]
async fn drop_closes_channels_for_multiple_subscriptions() {
    let transport = MockTransport::default();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            subscription(&transport, "first", connection_key("first", "/"), 4).await,
            subscription(&transport, "second", connection_key("second", "/"), 4).await,
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    drop(consumer);
    let_actor_process().await;

    assert_eq!(
        close_channel_count(&transport),
        2,
        "dropping ConsumerHandle must close every subscription channel"
    );
}

#[tokio::test]
async fn drop_does_not_double_close_when_close_was_already_called() {
    let transport = MockTransport::default();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    consumer.close().await.expect("explicit close");
    let closes_after_close = close_channel_count(&transport);

    drop(consumer);
    let_actor_process().await;

    assert_eq!(
        close_channel_count(&transport),
        closes_after_close,
        "Drop must not send a second Close after explicit close()"
    );
}

#[tokio::test]
async fn drop_sends_close_only_once_across_clones() {
    let transport = MockTransport::default();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let clone = consumer.clone();
    drop(consumer);
    let_actor_process().await;
    let closes_after_first_drop = close_channel_count(&transport);

    drop(clone);
    let_actor_process().await;

    assert_eq!(
        close_channel_count(&transport),
        closes_after_first_drop,
        "Drop must not close channels twice when the last clone is dropped"
    );
}

#[tokio::test(start_paused = true)]
async fn next_after_drop_returns_typed_error_not_panic() {
    let transport = MockTransport::default();
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let clone = consumer.clone();
    drop(consumer);
    let_actor_process().await;

    let result = tokio::time::timeout(Duration::from_millis(100), clone.next()).await;
    match result {
        Ok(Err(error)) => assert_eq!(
            error.kind(),
            ConsumerErrorKind::Closed,
            "next() after drop must return a Closed error"
        ),
        Ok(Ok(_)) => panic!("next() must not succeed after drop"),
        Err(elapsed) => panic!(
            "next() must not hang after drop — it should return a typed error (elapsed: {elapsed:?})"
        ),
    }
}

#[tokio::test]
async fn drop_with_pending_delivery_still_closes_channels() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"job")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_actor_process().await;
    let _item = consumer.next().await.expect("delivery");

    drop(consumer);
    let_actor_process().await;

    assert_eq!(
        close_channel_count(&transport),
        1,
        "channels must be closed even with an in-flight delivery"
    );
}

#[tokio::test]
async fn total_prefetch_does_not_overflow_u16() {
    let transport = MockTransport::default();
    let subs = vec![
        subscription(&transport, "a", connection_key("a", "/"), 60000).await,
        subscription(&transport, "b", connection_key("b", "/"), 60000).await,
    ];
    // 60000 + 60000 = 120000 — overflows u16 (max 65535)
    // Should not panic; buffer_size should be computed correctly
    let consumer = ConsumerSet::spawn_with_metrics(subs, Metrics::default()).await;
    assert!(consumer.is_ok());
    let consumer = consumer.unwrap();
    consumer.close().await.expect("close");
}

/// In `no_ack` mode the broker auto-acks, so `prefetch` gives no backpressure:
/// a consumer that stops draining would push every delivery into the actor's
/// over-budget `pending_incoming` deque. The deque must be count-bounded (the
/// command channel then applies pump backpressure), and no delivery may be
/// lost to the bound (audit F-04).
#[tokio::test(start_paused = true)]
async fn no_ack_flood_is_bounded_and_every_delivery_still_arrives() {
    let transport = MockTransport::default();
    transport.keep_delivery_stream_open();
    let channel = transport
        .connect(&broker("flood", "/"))
        .await
        .expect("connection")
        .open_consumer()
        .await
        .expect("consumer channel");
    let subscription = Subscription::new(
        "flood",
        connection_key("flood", "/"),
        "queue.flood",
        Arc::from(channel),
    )
    .prefetch(4)
    .early_ack(true)
    .no_ack(true)
    .max_buffered_bytes(7);
    let metrics = Metrics::default();
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], metrics.clone())
        .await
        .expect("consumer set");
    for tag in 1..=1024u64 {
        transport.push_delivery(Ok(delivery(tag, b"payload")));
    }

    // The embedder never drains in this phase: absorption must stop at the
    // pending bound plus the command channel capacity.
    for _ in 0..500 {
        tokio::time::advance(Duration::from_millis(2)).await;
    }
    let backpressure = metrics.snapshot().backpressure_total;
    assert!(
        backpressure <= 520,
        "over-budget deliveries must not be absorbed without bound (recorded {backpressure})"
    );

    // Draining must unblock the pipeline and lose nothing.
    let mut delivered = 0;
    for _ in 0..20_000 {
        let _ = consumer.try_next();
        tokio::time::advance(Duration::from_millis(2)).await;
        delivered = metrics.snapshot().deliveries_total;
        if delivered == 1024 {
            break;
        }
    }
    assert_eq!(
        delivered, 1024,
        "every flooded delivery must still be dispatched"
    );

    consumer.close().await.expect("close");
}

/// Regression (audit 2026-09-14 #1): when `pending_incoming` is saturated,
/// the command channel must stay drained — a PHP settlement must still reach
/// the wire and reopen the gate. Before the control-channel fix, the gated
/// `receiver.recv()` arm starves Settle commands and the actor deadlocks.
#[tokio::test(start_paused = true)]
async fn settle_progresses_while_pending_incoming_is_saturated() {
    let transport = MockTransport::default();
    let mut sub = subscription(&transport, "sat", connection_key("sat", "/"), 1).await;
    // Budget holds exactly one payload: after the first delivery dispatches,
    // every further delivery is over-budget and lands in `pending_incoming`.
    sub = sub.max_buffered_bytes(7);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer set");

    transport.push_delivery(Ok(delivery(1, b"payload")));
    let_sources_fill().await;
    let held = consumer.next().await.expect("first delivery dispatched");
    assert_eq!(held.delivery_tag(), 1);

    // Saturate `pending_incoming` (capacity = max(256, total prefetch)) with
    // over-budget deliveries so the incoming gate closes.
    for tag in 2..=512u64 {
        transport.push_delivery(Ok(delivery(tag, b"payload")));
    }
    for _ in 0..500 {
        tokio::time::advance(Duration::from_millis(2)).await;
    }
    // Pin the precondition: the settle phase below is only meaningful if
    // saturation actually happened.
    let snapshot = consumer.metrics_snapshot();
    assert!(
        snapshot.backpressure_total > 0,
        "pending_incoming must be saturated (backpressure recorded) before settling"
    );

    // The embedder settles the held delivery. This must reach the wire even
    // though the incoming gate is closed.
    held.ack().await.expect("settlement accepted");

    let mut acked = false;
    for _ in 0..500 {
        tokio::time::advance(Duration::from_millis(2)).await;
        acked = transport.operations().iter().any(|op| {
            matches!(
                op,
                TransportOperation::Ack {
                    delivery_tag: 1,
                    ..
                }
            )
        });
        if acked {
            break;
        }
    }
    assert!(
        acked,
        "settlement must reach the wire while pending_incoming is saturated"
    );

    // Liveness: freeing the budget must make flooded deliveries dispatchable.
    let mut dispatched = 0;
    for _ in 0..2_000 {
        tokio::time::advance(Duration::from_millis(2)).await;
        dispatched = consumer.metrics_snapshot().deliveries_total;
        if dispatched > 1 {
            break;
        }
    }
    assert!(
        dispatched > 1,
        "drained budget must reopen the gate and dispatch flooded deliveries"
    );

    consumer.close().await.expect("close");
}

/// Regression (audit 2026-09-14 #2): a delivery whose size alone exceeds
/// `max_buffered_bytes` can never satisfy the capacity predicate; it must be
/// settled terminally (poison contract) instead of blocking the shared
/// `pending_incoming` deque head-of-line forever.
#[tokio::test(start_paused = true)]
async fn oversized_message_is_settled_terminally_and_never_blocks_the_pipeline() {
    const LARGE: &[u8] = b"0123456789abcdef"; // 16 bytes > 8-byte budget
    let transport = MockTransport::default();
    transport.keep_delivery_stream_open();
    let mut sub = subscription(&transport, "big", connection_key("big", "/"), 4).await;
    sub = sub.max_buffered_bytes(8);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer set");

    // Hold a small delivery first so the oversized settlement happens while
    // `buffered_bytes` is non-zero: the count-then-release accounting must
    // leave the budget intact for subsequent deliveries.
    transport.push_delivery(Ok(delivery(2, b"tiny")));
    let_sources_fill().await;
    let held = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .expect("small delivery 2 dispatches")
        .expect("delivery 2");
    assert_eq!(held.delivery_tag(), 2);

    transport.push_delivery(Ok(delivery(1, LARGE))); // oversized
    transport.push_delivery(Ok(delivery(3, b"tiny")));
    let_sources_fill().await;

    let d3 = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .expect("small delivery 3 dispatches (no head-of-line blocking)")
        .expect("delivery 3");
    assert_eq!(d3.delivery_tag(), 3);

    // No dead-letter target in the default helper config: the documented
    // ack-and-log policy applies — an explicit acknowledge on the wire.
    let mut acked = false;
    for _ in 0..500 {
        tokio::time::advance(Duration::from_millis(2)).await;
        acked = transport.operations().iter().any(|op| {
            matches!(
                op,
                TransportOperation::Ack {
                    delivery_tag: 1,
                    ..
                }
            )
        });
        if acked {
            break;
        }
    }
    assert!(
        acked,
        "oversized delivery must be acknowledged terminally, never parked"
    );

    // The embedder observes a typed settlement error.
    let errors = consumer.drain_errors();
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("exceeds max_buffered_bytes")),
        "oversized settlement must surface a typed error, got {errors:?}"
    );

    // Byte accounting invariant: the embedder still holds two tiny deliveries
    // (4 bytes each = 8 = the whole budget). A fourth tiny delivery must
    // therefore be parked as backpressure — if the oversized settlement had
    // corrupted the budget downward, it would flow instead.
    transport.push_delivery(Ok(delivery(4, b"tiny")));
    let_sources_fill().await;
    let snapshot = consumer.metrics_snapshot();
    assert_eq!(
        snapshot.backpressure_total, 1,
        "held bytes must stay within the budget after oversized settlement"
    );

    consumer.close().await.expect("close");
}

/// Regression (audit 2026-09-14 #2, dead-letter variant): with a dead-letter
/// target configured, the oversized delivery is rejected with `requeue=false`
/// so the broker routes it to the DLX — mirroring `settle_poison`'s policy.
#[tokio::test(start_paused = true)]
async fn oversized_message_with_dead_letter_target_is_rejected_without_requeue() {
    const LARGE: &[u8] = b"0123456789abcdef"; // 16 bytes > 8-byte budget
    let transport = MockTransport::default();
    transport.keep_delivery_stream_open();
    let sub = subscription(&transport, "bigdlx", connection_key("bigdlx", "/"), 4)
        .await
        .max_buffered_bytes(8)
        .dead_letter(true);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer set");

    transport.push_delivery(Ok(delivery(1, LARGE))); // oversized
    transport.push_delivery(Ok(delivery(2, b"tiny")));
    transport.push_delivery(Ok(delivery(3, b"tiny")));
    let_sources_fill().await;

    let d2 = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .expect("small delivery 2 dispatches (no head-of-line blocking)")
        .expect("delivery 2");
    assert_eq!(d2.delivery_tag(), 2);

    let mut rejected = false;
    for _ in 0..500 {
        tokio::time::advance(Duration::from_millis(2)).await;
        rejected = transport.operations().iter().any(|op| {
            matches!(
                op,
                TransportOperation::Reject {
                    delivery_tag: 1,
                    requeue: false
                }
            )
        });
        if rejected {
            break;
        }
    }
    assert!(
        rejected,
        "oversized delivery must be rejected with requeue=false toward the DLX"
    );

    let errors = consumer.drain_errors();
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("exceeds max_buffered_bytes")),
        "oversized settlement must surface a typed error, got {errors:?}"
    );

    consumer.close().await.expect("close");
}

/// Regression (audit 2026-09-14 #6): in `no_ack` mode the broker auto-acks at
/// delivery, so any wire `basic_ack`/`basic.reject` for such a tag hits an
/// unknown delivery tag — `PRECONDITION_FAILED` (406) closes the channel and
/// the broker redelivers the same oversized message in a deterministic churn
/// loop. The oversized terminal path must therefore skip the wire settlement
/// entirely and surface only the typed error; subsequent deliveries keep
/// flowing on a healthy channel.
#[tokio::test(start_paused = true)]
async fn oversized_delivery_in_no_ack_mode_never_touches_the_wire() {
    const LARGE: &[u8] = b"0123456789abcdef"; // 16 bytes > 8-byte budget
    let transport = MockTransport::default();
    let mut sub = subscription(&transport, "bigack", connection_key("bigack", "/"), 4).await;
    sub = sub.early_ack(true).no_ack(true).max_buffered_bytes(8);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer set");

    transport.push_delivery(Ok(delivery(1, LARGE))); // oversized
    transport.push_delivery(Ok(delivery(2, b"tiny")));
    transport.push_delivery(Ok(delivery(3, b"tiny")));
    let_sources_fill().await;

    let d2 = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .expect("small delivery 2 dispatches (no head-of-line blocking)")
        .expect("delivery 2");
    assert_eq!(d2.delivery_tag(), 2);

    // Let the oversized settlement path run to completion.
    for _ in 0..500 {
        tokio::time::advance(Duration::from_millis(2)).await;
    }

    // The broker already auto-acked the delivery: zero wire settlement for
    // the oversized tag.
    let wire_settlements = transport
        .operations()
        .iter()
        .filter(|op| {
            matches!(
                op,
                TransportOperation::Ack {
                    delivery_tag: 1,
                    ..
                } | TransportOperation::Reject {
                    delivery_tag: 1,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        wire_settlements, 0,
        "no_ack oversized settlement must not ack or reject on the wire (406 churn loop)"
    );

    // The terminal outcome is still surfaced as the typed settlement error.
    let errors = consumer.drain_errors();
    assert!(
        errors
            .iter()
            .any(|e| e.message.contains("exceeds max_buffered_bytes")),
        "oversized settlement must surface a typed error, got {errors:?}"
    );

    // The channel stays healthy: subsequent small deliveries still dispatch.
    let d3 = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .expect("small delivery 3 dispatches after the oversized settlement")
        .expect("delivery 3");
    assert_eq!(d3.delivery_tag(), 3);

    consumer.close().await.expect("close");
}

/// At-least-once delivery permits duplicates, but they must remain measurable:
/// a delivery that the broker flags as redelivered is counted exactly once as
/// a duplicate when it is dispatched to the caller.
#[tokio::test(start_paused = true)]
async fn redelivered_messages_are_counted_as_duplicates() {
    let transport = MockTransport::default();
    let mut redelivered = delivery(1, b"payload");
    redelivered.redelivered = true;
    transport.push_delivery(Ok(redelivered));
    transport.push_delivery(Ok(delivery(2, b"fresh")));

    let sub = subscription(&transport, "dups", connection_key("dups", "/"), 4).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let _ = consumer.next().await.expect("redelivered delivery");
    let _ = consumer.next().await.expect("fresh delivery");
    let_actor_process().await;

    let snapshot = consumer.metrics_snapshot();
    assert_eq!(snapshot.duplicates_total, 1, "one redelivery counted");
    assert_eq!(snapshot.deliveries_total, 2, "both deliveries counted");

    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn settle_through_acks_contiguous_prefix() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    transport.push_delivery(Ok(delivery(3, b"msg3")));

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 3).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("d1");
    let d2 = consumer.next().await.expect("d2");
    let d3 = consumer.next().await.expect("d3");

    // Ack through d3 — should ack 1, 2, 3 with multiple=true
    consumer
        .try_settle_through(d3.inner_token().clone())
        .expect("ack through enqueued");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let ops = transport.operations();
    let acks: Vec<_> = ops
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { multiple: true, .. }))
        .collect();
    assert_eq!(acks.len(), 1); // One ack call with multiple=true

    // All three deliveries should be acked
    assert_eq!(d1.state(), DeliveryState::Acked);
    assert_eq!(d2.state(), DeliveryState::Acked);
    assert_eq!(d3.state(), DeliveryState::Acked);

    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn settle_through_rejects_non_contiguous_prefix() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(3, b"msg3"))); // gap: tag 2 missing

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 3).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let _d1 = consumer.next().await.expect("d1"); // tag 1
    let d3 = consumer.next().await.expect("d3"); // tag 3

    consumer
        .try_settle_through(d3.inner_token().clone())
        .expect("ack through enqueued (fire-and-forget)");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let errors = consumer.drain_errors();
    assert!(!errors.is_empty(), "expected non-contiguous prefix error");
    assert_eq!(errors[0].kind, ConsumerErrorKind::Transport);
    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn try_next_batch_drains_buffer() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    transport.push_delivery(Ok(delivery(3, b"msg3")));

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 3).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let_sources_fill().await;

    let batch = consumer.try_next_batch(10).expect("batch");
    assert_eq!(batch.len(), 3);
    for d in batch {
        d.ack().await.expect("ack");
    }
    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn try_next_batch_returns_partial_batch_on_error() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    // Push an error into the buffer (after the two deliveries)
    transport.push_delivery(Err(TransportError::connection("test error")));
    transport.push_delivery(Ok(delivery(3, b"msg3")));

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 4).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    // Let deliveries flow into the buffer
    tokio::time::advance(Duration::from_millis(50)).await;
    tokio::task::yield_now().await;

    // try_next_batch(10) should return 2 deliveries + stash the error
    let batch = consumer.try_next_batch(10).expect("partial batch");
    assert_eq!(
        batch.len(),
        2,
        "should return partial batch, not discard it"
    );
    assert_eq!(batch[0].delivery_tag(), 1);
    assert_eq!(batch[1].delivery_tag(), 2);

    // Next call should return delivery 3 (error was stashed, surfaced when batch is empty)
    let batch2 = consumer.try_next_batch(10).expect("batch with delivery 3");
    assert_eq!(batch2.len(), 1);
    assert_eq!(batch2[0].delivery_tag(), 3);

    // Now the stashed error should surface
    let result = consumer.try_next_batch(10);
    assert!(
        result.is_err(),
        "stashed error should surface on empty batch"
    );

    let _ = consumer.close().await;
}

#[tokio::test(start_paused = true)]
async fn flume_holds_two_prefetches_so_next_batch_fills_completely() {
    let transport = MockTransport::default();
    for tag in 1..=256_u64 {
        transport.push_delivery(Ok(delivery(tag, b"payload")));
    }

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 128).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    // Let the pumps push everything and the actor fill the flume buffer to
    // capacity before any drain.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // With prefetch=128 the flume holds 2x128=256, so nextBatch(256) can fill
    // a complete batch in one call.
    let batch = consumer.try_next_batch(256).expect("full batch");
    assert_eq!(
        batch.len(),
        256,
        "nextBatch(256) must fill completely from the flume buffer"
    );

    let _ = consumer.close().await;
}

#[tokio::test(start_paused = true)]
async fn spawn_with_large_prefetch_delivers_beyond_the_legacy_command_capacity() {
    let transport = MockTransport::default();
    // More deliveries than the legacy fixed command capacity (256).
    for tag in 1..=600_u64 {
        transport.push_delivery(Ok(delivery(tag, b"payload")));
    }

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 512).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer set with prefetch 512");

    // Let the pumps push everything and the actor fill the flume buffer.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let first = consumer.try_next_batch(256).expect("first batch");
    assert_eq!(first.len(), 256, "first full batch");
    let second = consumer.try_next_batch(256).expect("second batch");
    assert_eq!(second.len(), 256, "second full batch");

    let _ = consumer.close().await;
}

// ---------------------------------------------------------------------------
// Settlement lane and event-driven dispatch tests
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn slow_ack_does_not_block_incoming() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 2).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("delivery 1");
    // Ack d1 — with default mock, ack is fast. But the key assertion is that
    // delivery 2 is available immediately after, without waiting for d1's ack.
    d1.ack().await.expect("ack1");

    let d2 = consumer.next().await.expect("delivery 2");
    assert_eq!(d2.payload.as_ref(), b"msg2");
    d2.ack().await.expect("ack2");
    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn settlements_on_same_channel_are_serialized() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    // Gate the first ack so it blocks until we release it.
    let ack_gate = transport.push_ack_gate();
    let sub = subscription(&transport, "s1", connection_key("b", "/"), 2).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("d1");
    let d2 = consumer.next().await.expect("d2");

    // Start acking d1 — it will block at the gate.
    let ack1 = tokio::spawn(async move { d1.ack().await });
    // Let the settlement lane reach the gate.
    ack_gate.wait_entered().await;

    // The first Ack operation should already be recorded (the mock records
    // before applying the gate), but the second must NOT have been sent yet
    // because settlements on the same channel are serialized.
    let ops_before = transport.operations();
    let acks_before: Vec<_> = ops_before
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { .. }))
        .collect();
    assert_eq!(
        acks_before.len(),
        1,
        "only the first ack should be in-flight on the same channel"
    );

    // Start acking d2 — it should queue behind d1's settlement, not execute.
    let ack2 = tokio::spawn(async move { d2.ack().await });

    // Give the actor a chance to process the second Settle command.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // The second ack must still not have been sent.
    let ops_still = transport.operations();
    let acks_still: Vec<_> = ops_still
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { .. }))
        .collect();
    assert_eq!(
        acks_still.len(),
        1,
        "second ack must wait for the first to complete (same-channel serialization)"
    );

    // Release the gate — d1's ack completes, then d2's ack executes.
    let _ = ack_gate.release();
    ack1.await.expect("ack1 join").expect("ack1");
    ack2.await.expect("ack2 join").expect("ack2");

    // Let the second settlement complete.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    let ops_after = transport.operations();
    let acks_after: Vec<_> = ops_after
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { .. }))
        .collect();
    assert_eq!(acks_after.len(), 2, "both acks must complete after release");
    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn close_works_with_pending_settlements() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    let sub = subscription(&transport, "s1", connection_key("b", "/"), 1).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("d1");
    // Don't ack — just close
    drop(d1);
    consumer.close().await.expect("close should succeed");
}

#[tokio::test(start_paused = true)]
async fn close_resolves_within_deadline_with_hanging_channel() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    // Gate the channel close so it would hang indefinitely without a deadline.
    let _close_gate = transport.push_close_channel_gate();
    let sub = subscription(&transport, "s1", connection_key("b", "/"), 1).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("d1");
    drop(d1);

    let close_result = tokio::time::timeout(Duration::from_secs(10), consumer.close()).await;
    assert!(
        close_result.is_ok(),
        "close should complete within deadline even if channel close hangs"
    );
}

/// Close fans the per-subscription channel closes out concurrently under one
/// total ~2 s bound: a set with several stalled channels must not pay the
/// per-channel deadline once per subscription (5 subscriptions with 4 stalled
/// channels close in ~2 s, not ~8 s).
#[tokio::test(start_paused = true)]
async fn close_fanout_bounds_hanging_channels_at_the_total_budget() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    // Four of the five subscription channels hang on close; the fifth
    // completes immediately. Sequential per-channel 2 s deadlines would hold
    // the close for ~8 s.
    let _close_gates: Vec<_> = (0..4)
        .map(|_| transport.push_close_channel_gate())
        .collect();
    let subscriptions = vec![
        subscription(&transport, "s1", connection_key("b", "/"), 1).await,
        subscription(&transport, "s2", connection_key("b", "/"), 1).await,
        subscription(&transport, "s3", connection_key("b", "/"), 1).await,
        subscription(&transport, "s4", connection_key("b", "/"), 1).await,
        subscription(&transport, "s5", connection_key("b", "/"), 1).await,
    ];
    let consumer = ConsumerSet::spawn_with_metrics(subscriptions, Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("d1");
    drop(d1);

    let started = tokio::time::Instant::now();
    let close_result = tokio::time::timeout(Duration::from_secs(10), consumer.close()).await;
    let elapsed = started.elapsed();
    assert!(
        close_result.is_ok(),
        "close should complete even with hanging channels"
    );
    assert!(
        elapsed >= Duration::from_secs(2),
        "the hanging channels must hold the close for the full ~2 s total budget: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "close must fan the channel closes out under one ~2 s total bound, \
         not pay the 2 s deadline per hanging channel: {elapsed:?}"
    );
}

// ---------------------------------------------------------------------------
// Early-ACK best-effort mode tests
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn early_ack_acks_before_dispatch_to_buffer() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));

    let mut sub = subscription(&transport, "s1", connection_key("b", "/"), 1).await;
    sub = sub.early_ack(true);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let_sources_fill().await;
    let d = consumer.next().await.expect("delivery");

    assert_eq!(d.state(), DeliveryState::AutoAcked);

    let ops = transport.operations();
    let acks: Vec<_> = ops
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { .. }))
        .collect();
    assert_eq!(acks.len(), 1, "delivery should have been auto-acked");

    consumer.close().await.expect("close");
}

/// Regression (audit 2026-09-14 #3): in `early_ack` mode the network ack is
/// spawned before the PHP handoff. If the handoff fails, the delivery is
/// re-pushed and re-dispatched — the same tag must NOT be acked on the wire a
/// second time (`RabbitMQ` answers the duplicate with `PRECONDITION_FAILED` /
/// 406 and closes the channel).
#[tokio::test(start_paused = true)]
async fn early_ack_fires_at_most_once_per_delivery_tag_across_redispatches() {
    let transport = MockTransport::default();
    // Prefetch 1 sizes the embedder buffer at `total_prefetch × 2` = 2: tags 1
    // and 2 fill it, tag 3's handoff fails and the delivery is re-pushed, and
    // tag 4's arrival re-runs dispatch over the re-pushed tag 3. No `next()`
    // call: the buffer stays saturated for the whole test.
    let mut sub = subscription(&transport, "once", connection_key("once", "/"), 1).await;
    sub = sub.early_ack(true);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer set");

    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    transport.push_delivery(Ok(delivery(3, b"msg3")));
    transport.push_delivery(Ok(delivery(4, b"msg4")));

    let_sources_fill().await;
    for _ in 0..8 {
        tokio::time::advance(Duration::from_millis(2)).await;
    }

    // Pin the scenario precondition: the embedder buffer is exactly
    // `total_prefetch × BUFFER_CAPACITY_MULTIPLIER` = 2, so tags 1 and 2 hand
    // off, tag 3's handoff fails and the delivery is re-dispatched. If this
    // count drifts (e.g. the multiplier grows), tag 3 is simply handed off
    // and the at-most-once assertions below pass vacuously.
    assert_eq!(
        consumer.metrics_snapshot().deliveries_total,
        2,
        "buffer must saturate at 2 handoffs; tag 3 must have failed its handoff"
    );

    let ops = transport.operations();
    for tag in 1..=3 {
        let ack_count = ops
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    TransportOperation::Ack { delivery_tag, .. } if *delivery_tag == tag
                )
            })
            .count();
        assert_eq!(ack_count, 1, "tag {tag} must be acked exactly once");
    }

    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn early_ack_does_not_block_subsequent_deliveries() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));

    let mut sub = subscription(&transport, "s1", connection_key("b", "/"), 2).await;
    sub = sub.early_ack(true);
    // Auto-acked deliveries must not hold back subsequent dispatches: both
    // deliveries flow through without any manual settlement.
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let_sources_fill().await;
    let d1 = consumer.next().await.expect("delivery 1");
    let d2 = consumer.next().await.expect("delivery 2");

    assert_eq!(d1.state(), DeliveryState::AutoAcked);
    assert_eq!(d2.state(), DeliveryState::AutoAcked);

    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn early_ack_delivery_settle_returns_error() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));

    let mut sub = subscription(&transport, "s1", connection_key("b", "/"), 1).await;
    sub = sub.early_ack(true);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let_sources_fill().await;
    let d = consumer.next().await.expect("delivery");

    let err = d
        .ack()
        .await
        .expect_err("ack should fail on auto-acked delivery");
    assert_eq!(err.kind(), ConsumerErrorKind::AlreadySettled);

    let err = d.reject(false).await.expect_err("reject should fail");
    assert_eq!(err.kind(), ConsumerErrorKind::AlreadySettled);

    let err = d
        .release(Duration::ZERO)
        .await
        .expect_err("release should fail");
    assert_eq!(err.kind(), ConsumerErrorKind::AlreadySettled);

    consumer.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn early_ack_preserves_delivery_metadata() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery_with_properties(
        7,
        b"payload",
        "broker-msg-id",
        "trace-id",
    )));

    let mut sub = subscription(&transport, "s1", connection_key("b", "/"), 1).await;
    sub = sub.early_ack(true);
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let_sources_fill().await;
    let d = consumer.next().await.expect("delivery");

    assert_eq!(d.id.as_str(), "broker-msg-id");
    assert_eq!(d.correlation_id.as_deref(), Some("trace-id"));
    assert_eq!(d.subscription, SubscriptionId::new("s1"));
    assert_eq!(d.delivery_tag(), 7);

    consumer.close().await.expect("close");
}

// ---------------------------------------------------------------------------
// Fire-and-forget settlement tests
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn fire_and_forget_ack_returns_immediately() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"hello")));
    transport.push_delivery(Ok(delivery(2, b"world")));
    transport.push_consumer_result(Ok(()));

    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await;
    let handle = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();

    let delivery = handle.next().await.unwrap();

    delivery.ack().await.expect("ack enqueued");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let errors = handle.drain_errors();
    assert_eq!(errors.len(), 0);

    let _ = handle.close().await;
}

#[tokio::test(start_paused = true)]
async fn settlement_error_surfaces_via_drain_errors() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"hello")));
    transport.push_consumer_result(Ok(())); // set_qos
    transport.push_consumer_result(Ok(())); // consume
    transport.push_consumer_result(Err(TransportError::connection("test-stale-generation"))); // ack fails

    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await;
    let handle = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();

    let delivery = handle.next().await.unwrap();

    delivery.ack().await.expect("ack enqueued");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let errors = handle.drain_errors();
    assert!(!errors.is_empty(), "expected at least one settlement error");
    assert_eq!(errors[0].delivery_tag, 1);

    let _ = handle.close().await;
}

// ---------------------------------------------------------------------------
// no_ack mode tests
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn no_ack_propagates_to_transport_and_skips_ack_frames() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"hello")));

    let mut sub = subscription(&transport, "s1", connection_key("b", "/"), 1).await;
    sub = sub.early_ack(true).no_ack(true);
    let handle = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .unwrap();

    let delivery = handle.next().await.unwrap();
    assert_eq!(delivery.state(), DeliveryState::AutoAcked);

    let ops = transport.operations();
    let consume_op = ops
        .iter()
        .find(|op| matches!(op, TransportOperation::Consume(_)));
    assert!(consume_op.is_some(), "expected Consume operation");
    if let Some(TransportOperation::Consume(request)) = consume_op {
        assert!(request.no_ack, "expected no_ack=true in ConsumerRequest");
    }

    let acks: Vec<_> = ops
        .iter()
        .filter(|op| matches!(op, TransportOperation::Ack { .. }))
        .collect();
    assert_eq!(acks.len(), 0, "no_ack must not send ack frames");

    let _ = handle.close().await;
}

#[tokio::test(start_paused = true)]
async fn no_ack_defaults_to_false_in_consume_request() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"hello")));

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 1).await;
    let handle = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .unwrap();

    let _ = handle.next().await;

    let ops = transport.operations();
    let consume_op = ops.iter().find_map(|op| match op {
        TransportOperation::Consume(req) => Some(req),
        _ => None,
    });
    assert!(consume_op.is_some(), "expected Consume operation");
    assert!(
        !consume_op.unwrap().no_ack,
        "no_ack should default to false"
    );

    let _ = handle.close().await;
}

#[tokio::test(start_paused = true)]
async fn settlement_errors_never_stall_the_actor_when_never_drained() {
    let transport = MockTransport::default();
    transport.push_consumer_result(Ok(())); // set_qos
    transport.push_consumer_result(Ok(())); // consume

    let subscription = subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await;
    let handle = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .unwrap();

    // Consume and acknowledge the 300 messages without ever draining the
    // errors. Each message is pushed one at a time so the dispatch stock
    // drains between acknowledgements: the stock-aware flush then settles
    // every ack against its own (failing) wire ack, producing the 300
    // settlement errors that overflow the bounded buffer. The bounded error
    // channel must never stall the actor loop.
    let consume_all = async {
        for tag in 1..=300u64 {
            transport.push_delivery(Ok(delivery(tag, b"payload")));
            transport.push_consumer_result(Err(TransportError::connection("ack-failure")));
            let delivery = handle.next().await.expect("delivery must keep flowing");
            assert_eq!(delivery.delivery_tag(), tag);
            delivery.ack().await.expect("ack enqueued");
            tokio::time::advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), consume_all)
        .await
        .expect("actor must not stall while settlement errors are never drained");

    // Let the last settlement result land before draining.
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    // The actor did not stall: the error buffer is full but bounded, with the
    // oldest errors dropped and the newest kept.
    let errors = handle.drain_errors();
    assert_eq!(errors.len(), 256, "oldest errors dropped, newest kept");
    assert_eq!(errors.last().expect("last error").delivery_tag, 300);

    let _ = handle.close().await;
}

// ---------------------------------------------------------------------------
// Consumer acquisition deadline (issue #45)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn consumer_wait_deadline_expires_when_the_broker_never_becomes_ready() {
    let transport = Arc::new(MockTransport::default());
    // The connect gate is never released and no connect result is pushed: the
    // coordinator never leaves Connecting — a black-holed broker with no
    // connect timeout. The acquisition must fail at the deadline instead of
    // blocking forever.
    let _gate = transport.push_connect_gate();

    let config = Config {
        brokers: vec![broker("b", "/")],
        workers: vec![worker_profile("main", "b", "main.jobs")],
        topology_mode: TopologyMode::External,
        routes: BTreeMap::new(),
        delay: rabbit_rs_core::config::DelayConfig::default(),
        dead_letter: None,
        delivery_limit: None,
        publisher: PublisherConfigSection::default(),
        queue_type: QueueKind::Quorum,
        queue_durable: true,
        consumer: ConsumerConfigSection {
            // Minimum valid value (validation bounds wait_timeout to 1s..24h).
            wait_timeout: Duration::from_secs(1),
            max_attempts: None,
        },
    };

    let pool = ClientPool::new(
        Arc::new(config.validate().expect("valid config")),
        transport,
    );

    let started = tokio::time::Instant::now();
    let result = pool.consumer("main").await;

    let Err(error) = result else {
        panic!("acquisition must not succeed against a black-holed broker");
    };
    assert!(
        matches!(error.kind(), ClientErrorKind::Transport),
        "deadline expiry must surface as a typed transport error: {error:?}"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(1));
}

/// Issue #285: the acquisition deadline must append the coordinator's typed
/// error to the readiness text instead of discarding it with `.ok()`, so PHP
/// surfaces the underlying cause after the preserved timeout prefix.
#[tokio::test(start_paused = true)]
async fn consumer_deadline_reports_the_typed_coordinator_error_after_the_readiness_text() {
    let transport = Arc::new(MockTransport::default());
    // Same black-holed broker as the deadline test above: the actor never
    // leaves Connecting, so every acquisition round fails with the typed
    // not-ready coordinator error while the deadline elapses.
    let _gate = transport.push_connect_gate();

    let config = Config {
        brokers: vec![broker("b", "/")],
        workers: vec![worker_profile("main", "b", "main.jobs")],
        topology_mode: TopologyMode::External,
        routes: BTreeMap::new(),
        delay: rabbit_rs_core::config::DelayConfig::default(),
        dead_letter: None,
        delivery_limit: None,
        publisher: PublisherConfigSection::default(),
        queue_type: QueueKind::Quorum,
        queue_durable: true,
        consumer: ConsumerConfigSection {
            wait_timeout: Duration::from_secs(1),
            max_attempts: None,
        },
    };

    let pool = ClientPool::new(
        Arc::new(config.validate().expect("valid config")),
        transport,
    );

    let Err(error) = pool.consumer("main").await else {
        panic!("acquisition must not succeed against a black-holed broker");
    };
    let error = format!("{error}");
    assert!(
        error.contains("did not become ready within"),
        "the fabricated timeout prefix must be preserved, got: {error}"
    );
    assert!(
        error.contains(": consumer profile 'main' is not ready"),
        "the typed coordinator error must be appended, got: {error}"
    );
}

// ---------------------------------------------------------------------------
// Lazy consumer establishment (issue #49)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn only_requested_worker_profiles_are_consumed() {
    let transport = Arc::new(MockTransport::default());

    // Two declared worker profiles on the same broker: "main" (queue
    // main.jobs) and "side" (queue side.jobs).
    let config = Config {
        brokers: vec![broker("b", "/")],
        workers: vec![
            worker_profile("main", "b", "main.jobs"),
            worker_profile("side", "b", "side.jobs"),
        ],
        topology_mode: TopologyMode::External,
        routes: BTreeMap::new(),
        delay: rabbit_rs_core::config::DelayConfig::default(),
        dead_letter: None,
        delivery_limit: None,
        publisher: PublisherConfigSection::default(),
        consumer: ConsumerConfigSection::default(),
        queue_type: QueueKind::Quorum,
        queue_durable: true,
    };

    let pool = ClientPool::new(
        Arc::new(config.validate().expect("valid config")),
        transport.clone(),
    );

    // The process only requests the "main" profile.
    let _handle = pool.consumer("main").await.expect("main consumer");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let operations = transport.operations();
    let consumed_queues: Vec<&str> = operations
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Consume(request) => Some(request.queue.as_str()),
            _ => None,
        })
        .collect();

    assert!(
        consumed_queues.contains(&"main.jobs"),
        "requested profile consumed: {consumed_queues:?}"
    );
    assert!(
        !consumed_queues.contains(&"side.jobs"),
        "unrequested profile must not be consumed: {consumed_queues:?}"
    );

    pool.close().await.expect("close pool");
}

#[tokio::test(start_paused = true)]
async fn profile_requested_after_a_publishing_phase_is_established_on_demand() {
    let transport = Arc::new(MockTransport::default());

    let config = Config {
        brokers: vec![broker("b", "/")],
        workers: vec![
            worker_profile("main", "b", "main.jobs"),
            worker_profile("side", "b", "side.jobs"),
        ],
        topology_mode: TopologyMode::External,
        routes: BTreeMap::new(),
        delay: rabbit_rs_core::config::DelayConfig::default(),
        dead_letter: None,
        delivery_limit: None,
        publisher: PublisherConfigSection::default(),
        consumer: ConsumerConfigSection::default(),
        queue_type: QueueKind::Quorum,
        queue_durable: true,
    };

    let pool = ClientPool::new(
        Arc::new(config.validate().expect("valid config")),
        transport.clone(),
    );

    // A publishing phase starts the coordinator: generation 1 runs with no
    // requested profile, so no queue is consumed.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let properties = MessageProperties::new("msg-1");
    let request = PublishRequest::new(
        Destination::new("main.jobs", "main.jobs"),
        Bytes::from_static(b"payload"),
        properties,
        tokio::time::Instant::now() + Duration::from_secs(30),
    );
    pool.publish_batch(vec![("b".into(), request)])
        .await
        .expect("publish");
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let operations_before = transport.operations();
    assert!(
        !operations_before
            .iter()
            .any(|operation| matches!(operation, TransportOperation::Consume(_))),
        "no queue is consumed while no profile has been requested"
    );

    // The "main" profile is requested afterwards: it must be established
    // without waiting for a reconnection, and "side" must stay dormant.
    let _handle = pool.consumer("main").await.expect("main consumer");

    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;

    let operations = transport.operations();
    let consumed_queues: Vec<&str> = operations
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Consume(request) => Some(request.queue.as_str()),
            _ => None,
        })
        .collect();

    assert!(
        consumed_queues.contains(&"main.jobs"),
        "requested profile consumed: {consumed_queues:?}"
    );
    assert!(
        !consumed_queues.contains(&"side.jobs"),
        "unrequested profile must not be consumed: {consumed_queues:?}"
    );

    pool.close().await.expect("close pool");
}

// ---------------------------------------------------------------------------
// Adaptive prefetch
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn adaptive_prefetch_grows_to_max_after_fast_jobs() {
    let transport = MockTransport::default();
    for tag in 1..=4 {
        transport.push_delivery(Ok(delivery(tag, b"job")));
    }
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![adaptive_subscription(&transport, "adaptive", connection_key("adaptive", "/")).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    // Drain the dispatch stock first: with the stock-aware flush, the
    // cumulative ack only settles once nothing is buffered. Pop everything,
    // then acknowledge sequentially so each ack settles through its own
    // settle-through and feeds one EWMA sample per settlement.
    let mut deliveries = Vec::new();
    for _ in 0..4 {
        deliveries.push(consumer.next().await.expect("delivery"));
    }
    for delivery in deliveries {
        delivery.ack().await.expect("ack");
        let_actor_process().await;
    }
    let_actor_process().await;
    // Deterministically fire the 1s controller tick under paused time, then
    // let the detached set_qos task record its operation.
    tokio::time::advance(Duration::from_secs(1)).await;
    let_actor_process().await;

    let qos_values: Vec<u16> = transport
        .operations()
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Qos { prefetch } => Some(*prefetch),
            _ => None,
        })
        .collect();
    // Record-time samples carry real (std) clock latencies, so the exact
    // desired value is machine-dependent; the clamp arithmetic itself is
    // pinned by the prefetch.rs unit tests. Here only the mechanism must
    // hold: the initial Qos plus one upward adjustment.
    assert_eq!(qos_values.len(), 2, "one tick adjustment expected");
    assert!(
        qos_values[1] > qos_values[0],
        "fast jobs must grow: {qos_values:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn adaptive_prefetch_holds_when_hysteresis_band_not_crossed() {
    let transport = MockTransport::default();
    for tag in 1..=4 {
        transport.push_delivery(Ok(delivery(tag, b"job")));
    }
    let subscription = subscription(&transport, "adaptive", connection_key("adaptive", "/"), 16)
        .await
        .prefetch_config(PrefetchConfig::Adaptive {
            initial: 16,
            min: 16,
            max: 16,
            target_buffer: Duration::from_secs(5),
        });
    let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
        .await
        .expect("consumer set");
    let_sources_fill().await;

    for _ in 0..3 {
        let delivery = consumer.next().await.expect("delivery");
        delivery.ack().await.expect("ack");
        let_actor_process().await;
    }
    tokio::time::advance(Duration::from_secs(1)).await;
    let_actor_process().await;

    let qos_values: Vec<u16> = transport
        .operations()
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Qos { prefetch } => Some(*prefetch),
            _ => None,
        })
        .collect();
    assert_eq!(
        qos_values,
        vec![16],
        "target clamps to the band; no extra QoS"
    );
}

#[tokio::test(start_paused = true)]
async fn adaptive_prefetch_resize_failure_surfaces_a_terminal_error() {
    let transport = MockTransport::default();
    for tag in 1..=5 {
        transport.push_delivery(Ok(delivery(tag, b"job")));
    }
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![adaptive_subscription(&transport, "adaptive", connection_key("adaptive", "/")).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    // Drain the dispatch stock first (the stock-aware flush defers
    // settlement while deliveries remain buffered), then acknowledge
    // sequentially to accumulate the three samples the controller tick
    // requires.
    let mut deliveries = Vec::new();
    for _ in 0..5 {
        deliveries.push(consumer.next().await.expect("delivery"));
    }
    for delivery in deliveries.drain(..3) {
        delivery.ack().await.expect("ack");
        let_actor_process().await;
    }
    let_actor_process().await;

    // The resize's first broker call (the deliberate cancel) fails.
    transport.push_consumer_result(Err(TransportError::connection("cancel rejected")));
    tokio::time::advance(Duration::from_secs(1)).await;
    let_actor_process().await;

    // A failed resize leaves the subscription's channel suspect: the pump
    // surfaces a terminal error on next() instead of parking the consumer
    // with a stale window. Recovery re-spawns the set (covered by the
    // recovery suite).
    let error = tokio::time::timeout(Duration::from_secs(30), consumer.next())
        .await
        .expect("next() must not park forever on a failed resize")
        .expect_err("resize failure must surface a terminal error");
    assert_eq!(error.kind(), ConsumerErrorKind::Transport);
    assert!(
        error.to_string().contains("adaptive prefetch"),
        "terminal error must identify the failed resize, got: {error}"
    );

    // The actor itself survives: the set handle still answers stats calls.
    let stats = consumer.prefetch_stats().await.expect("stats");
    assert_eq!(stats.len(), 1);

    let _ = consumer.close().await;
}

#[tokio::test(start_paused = true)]
async fn settle_through_observations_feed_the_adaptive_controller() {
    let transport = MockTransport::default();
    for tag in 1..=9 {
        transport.push_delivery(Ok(delivery(tag, b"job")));
    }
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![adaptive_subscription(&transport, "adaptive", connection_key("adaptive", "/")).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    // Three contiguous-prefix settlements (tags 1..=3, 4..=6, 7..=9): each
    // completion must feed one EWMA sample through the SettleThrough path.
    let first = consumer.next().await.expect("third of prefix one");
    let _ = consumer.next().await.expect("delivery");
    let _ = consumer.next().await.expect("delivery");
    consumer
        .try_settle_through(first.inner_token().clone())
        .expect("settle prefix one");
    let_actor_process().await;

    let second = consumer.next().await.expect("third of prefix two");
    let _ = consumer.next().await.expect("delivery");
    let _ = consumer.next().await.expect("delivery");
    consumer
        .try_settle_through(second.inner_token().clone())
        .expect("settle prefix two");
    let_actor_process().await;

    let third = consumer.next().await.expect("third of prefix three");
    let _ = consumer.next().await.expect("delivery");
    let _ = consumer.next().await.expect("delivery");
    consumer
        .try_settle_through(third.inner_token().clone())
        .expect("settle prefix three");
    let_actor_process().await;

    tokio::time::advance(Duration::from_secs(1)).await;
    let_actor_process().await;

    let qos_values: Vec<u16> = transport
        .operations()
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Qos { prefetch } => Some(*prefetch),
            _ => None,
        })
        .collect();
    assert_eq!(
        qos_values.len(),
        2,
        "SettleThrough records must feed the EWMA"
    );
    assert!(
        qos_values[1] > qos_values[0],
        "SettleThrough record-time samples must grow the window: {qos_values:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn adaptive_controller_learns_at_ack_record_time_not_at_settlement_completion() {
    let transport = MockTransport::default();
    for tag in 1..=4 {
        transport.push_delivery(Ok(delivery(tag, b"job")));
    }
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![adaptive_subscription(&transport, "adaptive", connection_key("adaptive", "/")).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    // Three acks whose batched settle-through can never complete: no consumer
    // result is pushed for the wire ack, so the completion never lands. With
    // completion-time sampling the controller would never be fed (0 samples,
    // no Qos adjustment); with record-time sampling every ack feeds the EWMA
    // at the moment it is recorded, and the 1s tick adjusts the prefetch.
    let d1 = consumer.next().await.expect("delivery");
    let d2 = consumer.next().await.expect("delivery");
    let d3 = consumer.next().await.expect("delivery");
    d1.ack().await.expect("ack");
    let_actor_process().await;
    d2.ack().await.expect("ack");
    let_actor_process().await;
    let _ = consumer.next().await.expect("delivery");
    d3.ack().await.expect("ack");
    let_actor_process().await;
    let_actor_process().await;

    tokio::time::advance(Duration::from_secs(1)).await;
    let_actor_process().await;

    let qos_values: Vec<u16> = transport
        .operations()
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Qos { prefetch } => Some(*prefetch),
            _ => None,
        })
        .collect();
    assert_eq!(
        qos_values.len(),
        2,
        "record-time sampling must feed the controller even when the \
         settlement completion never lands"
    );
    assert!(
        qos_values[1] > qos_values[0],
        "record-time samples must drive an upward adjustment: {qos_values:?}"
    );

    // Unblock the pending settle-through so the close sweep can drain it.
    transport.push_consumer_result(Ok(()));
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;
    let _ = consumer.close().await;
}

#[tokio::test]
async fn prefetch_stats_reports_fixed_and_adaptive_state() {
    let transport = MockTransport::default();
    let fixed_subscription =
        subscription(&transport, "fixed", connection_key("fixed", "/"), 16).await;
    let adaptive_sub =
        helper::adaptive_subscription(&transport, "adaptive", connection_key("adaptive", "/"))
            .await;
    let consumer =
        ConsumerSet::spawn_with_metrics(vec![fixed_subscription, adaptive_sub], Metrics::default())
            .await
            .expect("consumer set");

    let stats = consumer.prefetch_stats().await.expect("stats");

    assert_eq!(stats.len(), 2);
    let adaptive = stats
        .iter()
        .find(|stat| stat.subscription == "adaptive")
        .expect("adaptive stat");
    assert_eq!(adaptive.mode, "adaptive");
    assert_eq!(adaptive.current, 16);
    assert_eq!(adaptive.ewma, Duration::ZERO);
    let fixed = stats
        .iter()
        .find(|stat| stat.subscription == "fixed")
        .expect("fixed stat");
    assert_eq!(fixed.mode, "fixed");
    assert_eq!(fixed.current, 16);
    assert_eq!(fixed.ewma, Duration::ZERO);
}

/// The controller's window adjustment must actually reach the broker for the
/// running consumer: `RabbitMQ` applies per-consumer qos only to consumers
/// created after the call (and quorum queues reject global qos), so the pump
/// cancels the tag, drains the in-flight stream, applies the new window and
/// re-consumes. Deliveries pushed after the resize must flow without a
/// terminal error (issue #300).
#[tokio::test(start_paused = true)]
async fn adaptive_adjustment_cancels_and_reconsumes_with_the_new_window() {
    let transport = MockTransport::default();
    for tag in 1..=3 {
        transport.push_delivery(Ok(delivery(tag, b"job")));
    }
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![
            helper::adaptive_subscription(&transport, "adaptive", connection_key("adaptive", "/"))
                .await,
        ],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    // Feed the controller three record-time samples through sequential acks.
    for _ in 0..3 {
        let delivery = consumer.next().await.expect("delivery");
        delivery.ack().await.expect("ack");
        let_actor_process().await;
    }

    // Fire the controller tick under paused time; the pump performs the
    // resize: cancel, drain the old stream, set_qos, re-consume.
    tokio::time::advance(Duration::from_secs(1)).await;
    let_actor_process().await;
    let_actor_process().await;
    let_actor_process().await;

    // Deliveries published after the resize must flow through the new stream
    // without surfacing a terminal stream-ended error.
    transport.push_delivery(Ok(delivery(4, b"job")));
    let_sources_fill().await;
    let post_resize = consumer.next().await.expect("post-resize delivery");
    post_resize.ack().await.expect("ack");

    let operations = transport.operations();
    let cancels = operations
        .iter()
        .filter(|op| matches!(op, TransportOperation::Cancel { .. }))
        .count();
    let consume_ops = operations
        .iter()
        .filter(|op| matches!(op, TransportOperation::Consume(_)))
        .count();
    let qos_values: Vec<u16> = operations
        .iter()
        .filter_map(|op| match op {
            TransportOperation::Qos { prefetch } => Some(*prefetch),
            _ => None,
        })
        .collect();
    assert_eq!(cancels, 1, "exactly one deliberate cancel");
    assert_eq!(consume_ops, 2, "initial subscribe plus re-consume");
    assert_eq!(qos_values[0], 16, "initial window");
    assert!(qos_values[1] > 16, "resized window grows: {qos_values:?}");

    let _ = consumer.close().await;
}

#[tokio::test(start_paused = true)]
async fn reliable_adaptive_resize_drains_old_stream_and_reconsumes() {
    let transport = MockTransport::default();
    for tag in 1..=3 {
        transport.push_delivery(Ok(delivery(tag, b"job")));
    }
    let sub = helper::adaptive_subscription(&transport, "jobs", connection_key("jobs", "/"))
        .await
        .delay_strategy(reliable_jobs_strategy());
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .unwrap();
    for _ in 0..3 {
        consumer.next().await.unwrap().ack().await.unwrap();
        let_actor_process().await;
    }
    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..30 {
        tokio::task::yield_now().await;
    }
    let subscription_count = transport
        .operations()
        .iter()
        .filter(|op| matches!(op, TransportOperation::Consume(_)))
        .count();
    assert_eq!(subscription_count, 2, "resize must re-consume exactly once");
    transport.push_delivery(Ok(delivery(4, b"job")));
    let item = tokio::time::timeout(Duration::from_millis(100), consumer.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.delivery_tag(), 4);
    assert_eq!(consumer.paused_subscriptions().await.unwrap(), []);
}

// ---------------------------------------------------------------------------
// Client cache closedness (issue #232)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn the_client_cache_never_serves_a_closed_consumer() {
    let transport = Arc::new(MockTransport::default());
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(delivery(1, b"first-request")));

    let config = Config {
        brokers: vec![broker("b", "/")],
        workers: vec![worker_profile("main", "b", "main.jobs")],
        topology_mode: TopologyMode::External,
        routes: BTreeMap::new(),
        delay: DelayConfig::default(),
        dead_letter: None,
        delivery_limit: None,
        publisher: PublisherConfigSection::default(),
        consumer: ConsumerConfigSection::default(),
        queue_type: QueueKind::Quorum,
        queue_durable: true,
    };
    let pool = ClientPool::new(
        Arc::new(config.validate().expect("valid config")),
        transport.clone(),
    );

    // Request-scoped consumer lifecycle (Octane): acquire at the start of a
    // request, close at the end of it.
    let first = pool.consumer("main").await.expect("first consumer");
    tokio::time::sleep(Duration::from_millis(50)).await;
    first.close().await.expect("close first consumer");

    // The next request must get a NEW consumer whose operations succeed —
    // never the closed one from the client-level cache.
    let second = pool.consumer("main").await.expect("second consumer");
    assert!(
        !second.same_handle(&first),
        "the cache must not serve the closed consumer"
    );
    let stats = tokio::time::timeout(Duration::from_millis(100), second.prefetch_stats())
        .await
        .expect("the second acquire must not hang")
        .expect("operations on the second consumer must succeed");
    assert_eq!(stats.len(), 1, "the rebuilt consumer serves the profile");

    pool.close().await.expect("close pool");
}

// ---------------------------------------------------------------------------
// Close-time settlement drain (issue #233)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn close_flushes_queued_settlements_within_a_bounded_budget() {
    let transport = MockTransport::default();
    transport.keep_delivery_stream_open();
    transport.push_delivery(Ok(delivery(1, b"one")));
    transport.push_delivery(Ok(delivery(2, b"two")));
    // Park the first broker ack mid-transport-call so the second ack queues
    // behind the busy channel — the shape a short-lived CLI consumer hits
    // when it acks its last deliveries and exits.
    let gate = transport.push_ack_gate();

    let handle = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 8).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");

    let one = handle.next().await.expect("delivery one");
    let two = handle.next().await.expect("delivery two");
    one.ack().await.expect("ack one");
    two.ack().await.expect("ack two");
    // Let the actor process both settlements: tag 1 launches and parks on
    // the gate mid-transport-call, tag 2 queues behind it.
    tokio::time::sleep(Duration::from_millis(20)).await;

    // The release fires 1ms in: on the unfixed code close has already
    // dropped everything and the release lands on nothing.
    let releaser = {
        let gate = gate.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            let _ = gate.release();
        })
    };

    // Close WITHOUT any explicit drain: the queued ack must reach the
    // transport within the bounded close budget instead of being dropped.
    handle.close().await.expect("close drains settlements");
    releaser.await.expect("releaser task");

    // Cumulative acks cover contiguous ranges: expand them so the set holds
    // every settled delivery tag, not just the batch watermarks.
    let mut acked_upto = 0_u64;
    let mut acked_tags = BTreeSet::new();
    for operation in transport.operations() {
        if let TransportOperation::Ack {
            delivery_tag,
            multiple,
        } = operation
        {
            if multiple {
                acked_tags.extend(acked_upto + 1..=delivery_tag);
            } else {
                acked_tags.insert(delivery_tag);
            }
            acked_upto = acked_upto.max(delivery_tag);
        }
    }
    assert_eq!(
        acked_tags,
        BTreeSet::from([1, 2]),
        "close must flush queued settlements to the transport"
    );
}

#[tokio::test(start_paused = true)]
async fn coalesces_a_sequential_ack_burst_into_one_wire_ack() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    transport.push_delivery(Ok(delivery(3, b"third")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    let first = consumer.next().await.expect("first delivery");
    let second = consumer.next().await.expect("second delivery");
    let third = consumer.next().await.expect("third delivery");

    first.try_ack().expect("ack 1");
    second.try_ack().expect("ack 2");
    third.try_ack().expect("ack 3");

    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;
    let_actor_process().await;

    let operations = transport.operations();
    let acks: Vec<&TransportOperation> = operations
        .iter()
        .filter(|operation| matches!(operation, TransportOperation::Ack { .. }))
        .collect();
    assert_eq!(
        acks,
        vec![&TransportOperation::Ack {
            delivery_tag: 3,
            multiple: true,
        }],
        "a contiguous ack burst must land as one cumulative wire ack"
    );
}

#[tokio::test(start_paused = true)]
async fn flushes_acks_beyond_a_hole_individually() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"first")));
    transport.push_delivery(Ok(delivery(2, b"second")));
    transport.push_delivery(Ok(delivery(3, b"third")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    let first = consumer.next().await.expect("first delivery");
    let second = consumer.next().await.expect("second delivery");
    let third = consumer.next().await.expect("third delivery");

    // Ack 1 and 3, leave 2 unacked: 1 is the contiguous prefix (batched),
    // 3 sits beyond the hole and must not wait for it.
    first.try_ack().expect("ack 1");
    third.try_ack().expect("ack 3");
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;
    let_actor_process().await;

    let acks: BTreeSet<(u64, bool)> = transport
        .operations()
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Ack {
                delivery_tag,
                multiple,
            } => Some((*delivery_tag, *multiple)),
            _ => None,
        })
        .collect();
    assert_eq!(
        acks,
        BTreeSet::from([(1, true), (3, false)]),
        "prefix acks batch, hole-downstream acks flush individually"
    );

    // Acking 2 fills the hole: 2 lands as a cumulative ack on its own.
    second.try_ack().expect("ack 2");
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;
    let_actor_process().await;

    let acks: BTreeSet<(u64, bool)> = transport
        .operations()
        .iter()
        .filter_map(|operation| match operation {
            TransportOperation::Ack {
                delivery_tag,
                multiple,
            } => Some((*delivery_tag, *multiple)),
            _ => None,
        })
        .collect();
    assert_eq!(
        acks,
        BTreeSet::from([(1, true), (3, false), (2, true)]),
        "the hole-fill ack resumes the contiguous watermark"
    );
}

#[tokio::test(start_paused = true)]
async fn defers_the_cumulative_ack_until_the_dispatch_stock_is_drained() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"one")));
    transport.push_delivery(Ok(delivery(2, b"two")));
    transport.push_delivery(Ok(delivery(3, b"three")));
    transport.push_delivery(Ok(delivery(4, b"four")));
    let consumer = ConsumerSet::spawn_with_metrics(
        vec![subscription(&transport, "jobs", connection_key("jobs", "/"), 4).await],
        Metrics::default(),
    )
    .await
    .expect("consumer set");
    let_sources_fill().await;

    // Pop one and ack it while three deliveries are still stocked in the
    // hand-off flume: holding the wire ack back lets later acks coalesce.
    let first = consumer.next().await.expect("first delivery");
    first.try_ack().expect("ack one");

    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;
    let_actor_process().await;

    let operations = transport.operations();
    let acks: Vec<&TransportOperation> = operations
        .iter()
        .filter(|operation| matches!(operation, TransportOperation::Ack { .. }))
        .collect();
    assert!(
        acks.is_empty(),
        "no wire ack while the dispatch stock still holds deliveries"
    );

    // Drain the stock: with nothing dispatchable left, the accumulated acks
    // free their broker credits in one cumulative wire ack.
    for _ in 2..=4_u64 {
        let item = consumer.next().await.expect("stocked delivery");
        item.try_ack().expect("ack");
    }
    tokio::time::advance(Duration::from_millis(10)).await;
    let_actor_process().await;
    let_actor_process().await;

    let operations = transport.operations();
    let acks: Vec<&TransportOperation> = operations
        .iter()
        .filter(|operation| matches!(operation, TransportOperation::Ack { .. }))
        .collect();
    assert_eq!(
        acks,
        vec![&TransportOperation::Ack {
            delivery_tag: 4,
            multiple: true,
        }],
        "the ack batch flushes as one cumulative wire ack when the stock drains"
    );
}

// ---------------------------------------------------------------------------
// Settle-through guards (audit 2026-10-01, HIGH 1-3)
// ---------------------------------------------------------------------------

/// Advances paused time until the transport recorded `expected` cumulative
/// (`multiple=true`) wire acks, letting the actor process settle-throughs.
async fn wait_for_cumulative_acks(transport: &MockTransport, expected: usize) {
    for _ in 0..200 {
        let acks = transport
            .operations()
            .iter()
            .filter(|operation| matches!(operation, TransportOperation::Ack { multiple: true, .. }))
            .count();
        if acks >= expected {
            return;
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
    }
    panic!("transport never recorded {expected} cumulative wire acks");
}

/// Advances paused time until the actor recorded at least one settlement
/// error, then drains it.
async fn wait_for_settlement_errors(
    consumer: &rabbit_rs_core::consumer::ConsumerSetHandle,
) -> Vec<rabbit_rs_core::consumer::SettlementError> {
    for _ in 0..200 {
        let errors = consumer.drain_errors();
        if !errors.is_empty() {
            return errors;
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
    }
    panic!("no settlement error was recorded");
}

/// A second settle-through over an already-settled prefix must be rejected
/// with a recorded `AlreadySettled` error — never panic the actor. The panic
/// shape it replaces: `validate_contiguous_prefix` computing the ledger range
/// `acked_prefix + 1..=target_tag` with start > end after the first
/// settle-through advanced the watermark, killing the actor task so no
/// subscription ever settles again and `close()` hangs.
#[tokio::test(start_paused = true)]
async fn double_settle_through_returns_already_settled_and_actor_survives() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    transport.push_delivery(Ok(delivery(3, b"msg3")));

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 3).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("d1");
    let d2 = consumer.next().await.expect("d2");
    let d3 = consumer.next().await.expect("d3");

    consumer
        .try_settle_through(d3.inner_token().clone())
        .expect("first settle-through enqueued");
    wait_for_cumulative_acks(&transport, 1).await;
    assert_eq!(d1.state(), DeliveryState::Acked);
    assert_eq!(d2.state(), DeliveryState::Acked);
    assert_eq!(d3.state(), DeliveryState::Acked);

    // Second settle-through over the settled prefix: fire-and-forget enqueue
    // succeeds, the actor must reject it instead of panicking.
    consumer
        .try_settle_through(d3.inner_token().clone())
        .expect("second settle-through enqueued");

    let errors = wait_for_settlement_errors(&consumer).await;
    let already = errors
        .iter()
        .find(|error| error.kind == ConsumerErrorKind::AlreadySettled)
        .expect("double settle-through must record AlreadySettled, not panic");
    assert_eq!(already.delivery_tag, 3);
    assert_eq!(
        already.subscription,
        SubscriptionId::new("s1"),
        "the error must identify the settled subscription"
    );

    // The actor survived: a fresh delivery still dispatches and settles.
    transport.push_delivery(Ok(delivery(4, b"msg4")));
    let d4 = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .expect("actor must survive the double settle-through")
        .expect("d4 dispatches after the rejected settle-through");
    assert_eq!(d4.delivery_tag(), 4);
    consumer
        .try_settle_through(d4.inner_token().clone())
        .expect("settle-through of tag 4 enqueued");
    wait_for_cumulative_acks(&transport, 2).await;
    assert_eq!(
        d4.state(),
        DeliveryState::Acked,
        "the live settle-through must complete after the rejection"
    );

    consumer.close().await.expect("close");
}

/// `flush_acked` advanced the settled watermark past the target: a
/// settle-through over the flushed prefix must be rejected with
/// `AlreadySettled` instead of computing an empty inverse ledger range.
#[tokio::test(start_paused = true)]
async fn settle_through_after_ack_returns_already_settled() {
    let transport = MockTransport::default();
    transport.push_delivery(Ok(delivery(1, b"msg1")));
    transport.push_delivery(Ok(delivery(2, b"msg2")));
    transport.push_delivery(Ok(delivery(3, b"msg3")));

    let sub = subscription(&transport, "s1", connection_key("b", "/"), 3).await;
    let consumer = ConsumerSet::spawn_with_metrics(vec![sub], Metrics::default())
        .await
        .expect("consumer");

    let d1 = consumer.next().await.expect("d1");
    let d2 = consumer.next().await.expect("d2");
    let d3 = consumer.next().await.expect("d3");

    // Plain acks coalesce: flush_acked bursts the contiguous prefix into one
    // cumulative wire ack and advances the watermark past tag 3.
    d1.ack().await.expect("ack 1");
    d2.ack().await.expect("ack 2");
    d3.ack().await.expect("ack 3");
    wait_for_cumulative_acks(&transport, 1).await;
    assert_eq!(d3.state(), DeliveryState::Acked, "prefix flushed");

    // Settle-through over the flushed prefix: must be rejected, not panicked.
    consumer
        .try_settle_through(d3.inner_token().clone())
        .expect("settle-through enqueued");

    let errors = wait_for_settlement_errors(&consumer).await;
    let already = errors
        .iter()
        .find(|error| error.kind == ConsumerErrorKind::AlreadySettled)
        .expect("settle-through after ack must record AlreadySettled, not panic");
    assert_eq!(already.delivery_tag, 3);

    // The actor survived: a fresh delivery still dispatches and settles.
    transport.push_delivery(Ok(delivery(4, b"msg4")));
    let d4 = tokio::time::timeout(Duration::from_secs(5), consumer.next())
        .await
        .expect("actor must survive the rejected settle-through")
        .expect("d4 dispatches after the rejected settle-through");
    assert_eq!(d4.delivery_tag(), 4);
    consumer
        .try_settle_through(d4.inner_token().clone())
        .expect("settle-through of tag 4 enqueued");
    wait_for_cumulative_acks(&transport, 2).await;
    assert_eq!(d4.state(), DeliveryState::Acked);

    consumer.close().await.expect("close");
}

/// Builds a direct subscription with an explicit generation so two consumer
/// sets can share the subscription id, connection key and channel id while
/// only the generation moves — the shape a coordinator recovery produces.
async fn generation_subscription(
    transport: &Arc<MockTransport>,
    generation: u64,
    key: ConnectionKey,
    max_buffered_bytes: u64,
) -> Subscription {
    // Keep the delivery stream open like a live broker subscription so
    // deliveries pushed after the pump parks still surface.
    transport.keep_delivery_stream_open();
    let channel = transport
        .connect(&broker("collide", "/"))
        .await
        .expect("connection")
        .open_consumer()
        .await
        .expect("consumer channel");
    Subscription::new("jobs", key, "jobs", Arc::from(channel))
        .generation(generation)
        .prefetch(4)
        .channel_id(1)
        .max_buffered_bytes(max_buffered_bytes)
}

/// Audit 2026-10-01 HIGH 3: a stale-generation settle-through whose numeric
/// tag collides with a live token must be rejected by a generation fence
/// BEFORE the ledger scan stages tokens. Without the fence, the live token is
/// staged, then the wire-time generation check fails, and the completion arm
/// marks the live token `Lost` and subtracts its bytes from the buffer budget
/// for a settlement that never touched it.
#[tokio::test(start_paused = true)]
async fn stale_generation_settle_through_leaves_live_tokens_settleable() {
    let stale_transport = Arc::new(MockTransport::default());
    let live_transport = Arc::new(MockTransport::default());
    let key = connection_key("collide", "/");

    // Generation 1: capture a token for tag 1, then retire the set the way
    // recovery replaces a consumer set with a newer generation.
    let stale_set = ConsumerSet::spawn_with_metrics(
        vec![generation_subscription(&stale_transport, 1, key, 64).await],
        Metrics::default(),
    )
    .await
    .expect("generation 1 consumer set");
    stale_transport.push_delivery(Ok(delivery(1, b"stale")));
    let stale = stale_set.next().await.expect("generation 1 delivery");
    assert_eq!(stale.delivery_tag(), 1);
    stale_set.close().await.expect("close generation 1 set");
    let_actor_process().await;

    // Generation 2: same subscription id, channel id and numeric tag — the
    // delivery a stale settle-through would wrongly settle. The byte budget
    // equals one payload: a phantom byte subtraction becomes observable
    // because the second delivery only fits once tag 1 settles for real.
    let live_set = ConsumerSet::spawn_with_metrics(
        vec![generation_subscription(&live_transport, 2, key, 4).await],
        Metrics::default(),
    )
    .await
    .expect("generation 2 consumer set");
    live_transport.push_delivery(Ok(delivery(1, b"live")));
    live_transport.push_delivery(Ok(delivery(2, b"more")));
    let live = live_set.next().await.expect("generation 2 delivery");
    assert_eq!(live.delivery_tag(), 1);

    // Route the generation-1 token into the generation-2 actor: its numeric
    // tag collides with the live tag-1 delivery.
    live_set
        .try_settle_through(stale.inner_token().clone())
        .expect("stale settle-through enqueued");

    let mut errors = Vec::new();
    for _ in 0..200 {
        errors = live_set.drain_errors();
        if errors
            .iter()
            .any(|error| error.kind == ConsumerErrorKind::StaleGeneration)
        {
            break;
        }
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
    }
    let stale_error = errors
        .iter()
        .find(|error| error.kind == ConsumerErrorKind::StaleGeneration)
        .expect("stale-generation settle-through must be rejected");
    assert_eq!(stale_error.delivery_tag, 1);

    // Zero token mutations: the live token is not poisoned to Lost...
    assert_eq!(
        live.state(),
        DeliveryState::Pending,
        "the live token must not be marked Lost by a stale settlement"
    );
    // ...its bytes are not subtracted from the buffer budget (the parked
    // delivery must still be held back by delivery 1's bytes)...
    assert!(
        matches!(live_set.try_next(), Ok(None)),
        "the byte budget must still hold delivery 1's bytes"
    );
    // ...and nothing reached the wire.
    let settlements = live_transport
        .operations()
        .iter()
        .filter(|operation| {
            matches!(
                operation,
                TransportOperation::Ack { .. } | TransportOperation::Reject { .. }
            )
        })
        .count();
    assert_eq!(
        settlements, 0,
        "a stale settle-through must produce zero wire settlements"
    );

    // The live token still settles: exactly one cumulative wire ack, and the
    // budget frees the parked delivery.
    live_set
        .try_settle_through(live.inner_token().clone())
        .expect("live settle-through enqueued");
    wait_for_cumulative_acks(&live_transport, 1).await;
    assert_eq!(live.state(), DeliveryState::Acked);
    let acks = live_transport
        .operations()
        .iter()
        .filter(|operation| matches!(operation, TransportOperation::Ack { .. }))
        .count();
    assert_eq!(
        acks, 1,
        "exactly the live settle-through may reach the wire"
    );
    let released = live_set
        .try_next()
        .expect("buffer observable")
        .expect("parked delivery admitted once the budget freed");
    assert_eq!(released.delivery_tag(), 2);

    drop(stale_set);
    drop(live_set);
}
