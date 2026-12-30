use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use rabbit_rs_core::consumer::{ConsumerErrorKind, ConsumerSet, Subscription, SubscriptionId};
use rabbit_rs_core::metrics::Metrics;
use rabbit_rs_core::pool::ConnectionKey;
use rabbit_rs_core::{
    client::ClientPool,
    config::{
        Config, ConsumerConfigSection, DelayConfig, DelayMode, PublisherConfigSection,
        ReliableDelayConfig, ReliableDelayDestination, RouteConfig, SafetyMode, TopologyMode,
    },
    consumer::SettlementErrorKind,
    pool::connection_actor::ConnectionActor,
    pool::recovery_coordinator::{
        RecoveryCoordinator, RecoveryCoordinatorConfig, RecoveryCoordinatorHandle,
    },
    publisher::{
        Destination, MessageProperties, PublishErrorKind, PublishOutcome, PublishRequest,
        PublisherConfig,
    },
    recovery::{
        Clock, ConnectionState, EqualJitter, IdentityJitter, JitterSource, RecoveryPolicy,
        TokioClock,
    },
    topology::delay::TtlBucketPlan,
    transport::{
        Delivery as TransportDelivery, PublishConfirmation, QueueKind, QueueSpec, Transport,
        TransportError, TransportErrorKind,
        mock::{MockTransport, TransportOperation},
    },
};
use tokio::{sync::watch, time::Instant};

mod common;

fn reliable_delay(queue: &str) -> DelayConfig {
    DelayConfig {
        mode: DelayMode::TtlReliable,
        buckets: vec![Duration::from_secs(1)],
        reliable: Some(ReliableDelayConfig {
            max_messages: 100,
            max_bytes: 10_000,
            destinations: vec![ReliableDelayDestination {
                exchange: String::new(),
                routing_key: queue.to_owned(),
            }],
        }),
        ..DelayConfig::default()
    }
}

#[tokio::test(start_paused = true)]
async fn reliable_consumer_refuses_new_generation_until_publisher_adopts_it() {
    let transport = Arc::new(MockTransport::default());
    let coordinator = RecoveryCoordinator::spawn(
        &helper::dyn_transport(&transport),
        helper::coordinator_config(helper::config_with_delay(
            reliable_delay("jobs"),
            BTreeMap::new(),
        )),
    );
    helper::wait_for_state(&coordinator, |state| {
        matches!(state, ConnectionState::Ready { generation: 1 })
    })
    .await;
    let _consumer = loop {
        if let Ok(consumer) = coordinator.consumer("main").await {
            break consumer;
        }
        tokio::task::yield_now().await;
    };
    let gate = transport.push_open_publisher_gate();
    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("test loss"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), gate.wait_entered())
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_millis(1), coordinator.consumer("main"))
        .await
        .expect("consumer acquisition must refuse promptly");
    assert!(result.is_err());
    let _ = gate.release();
    coordinator.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reliable_retry_never_republishes_old_delivery_after_recovery() {
    let transport = Arc::new(MockTransport::default());
    transport.keep_delivery_stream_open();
    let coordinator = RecoveryCoordinator::spawn(
        &helper::dyn_transport(&transport),
        helper::coordinator_config(helper::config_with_delay(
            reliable_delay("jobs"),
            BTreeMap::new(),
        )),
    );
    helper::wait_for_state(&coordinator, |state| {
        matches!(state, ConnectionState::Ready { generation: 1 })
    })
    .await;
    let consumer = loop {
        if let Ok(consumer) = coordinator.consumer("main").await {
            break consumer;
        }
        tokio::task::yield_now().await;
    };
    transport.push_delivery(Ok(helper::delivery(99, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let item = consumer.next().await.expect("delivery");
    item.release(Duration::from_secs(1)).await.unwrap();
    for _ in 0..100 {
        tokio::task::yield_now().await;
        if !consumer.drain_errors().is_empty() {
            break;
        }
    }
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        1
    );
    let gate = transport.push_open_consumer_gate();
    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("test loss"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), gate.wait_entered())
        .await
        .expect("new consumer open");
    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        transport
            .operations()
            .iter()
            .filter(|op| matches!(op, TransportOperation::Publish(_)))
            .count(),
        1,
        "retired delivery must not be republished"
    );
    assert!(!transport.operations().iter().any(|op| matches!(
        op,
        TransportOperation::Ack {
            delivery_tag: 99,
            ..
        }
    )));
    let _ = gate.release();
    coordinator.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reliable_consumer_rejects_unlisted_explicit_and_automatic_profiles_before_connecting() {
    let transport = Arc::new(MockTransport::default());
    let config = helper::config_with_delay(reliable_delay("allowed"), BTreeMap::new());
    let pool = ClientPool::new(config, transport.clone());
    for profile in ["main", "__auto__.unlisted"] {
        let Err(error) = pool.consumer(profile).await else {
            panic!("unlisted profile must fail");
        };
        assert_eq!(
            error.kind(),
            rabbit_rs_core::client::ClientErrorKind::Configuration
        );
        assert!(error.to_string().contains("delay.reliable.destinations"));
    }
    assert!(
        transport.operations().is_empty(),
        "must fail before broker I/O"
    );
    let consumer = pool
        .consumer("__auto__.allowed")
        .await
        .expect("listed auto profile");
    consumer.close().await.unwrap();
    pool.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reliable_consumer_release_targets_its_queue_via_default_exchange() {
    let transport = Arc::new(MockTransport::default());
    transport.keep_delivery_stream_open();
    let pool = ClientPool::new(
        helper::config_with_delay(reliable_delay("jobs"), BTreeMap::new()),
        transport.clone(),
    );
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    pool.publish_batch(vec![(
        "primary".into(),
        helper::publish_request("warm", Instant::now() + Duration::from_secs(10)),
    )])
    .await
    .expect("publisher ready");
    transport.push_delivery(Ok(helper::delivery(1, b"job")));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let consumer = pool.consumer("main").await.expect("consumer");
    let item = consumer.next().await.expect("delivery");
    item.release(Duration::from_secs(1)).await.expect("release");
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(
        transport.operations().iter().any(|op| matches!(op,
            TransportOperation::DeclareQueue(spec)
                if spec.name.starts_with("rabbit-rs.delay.")
                    && spec.dead_letter_exchange.as_deref() == Some("")
                    && spec.dead_letter_routing_key.as_deref() == Some("jobs")
        )),
        "retry must target the source queue via the default exchange"
    );
    assert!(
        transport.operations().iter().any(|op| matches!(
            op,
            TransportOperation::Ack {
                delivery_tag: 1,
                ..
            }
        )),
        "confirmed retry must ACK the original"
    );
    consumer.close().await.unwrap();
    pool.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reliable_consumer_waits_until_publisher_is_available() {
    let transport = Arc::new(MockTransport::default());
    let gate = transport.push_declare_queue_gate();
    let config = helper::config_with_delay(reliable_delay("jobs"), BTreeMap::new());
    let coordinator = RecoveryCoordinator::spawn(
        &helper::dyn_transport(&transport),
        helper::coordinator_config(config),
    );
    helper::wait_for_state(&coordinator, |state| {
        matches!(state, ConnectionState::Ready { .. })
    })
    .await;
    gate.wait_entered().await;
    let raced = tokio::time::timeout(Duration::from_millis(1), coordinator.consumer("main"))
        .await
        .expect("must refuse without waiting for the topology lock");
    assert!(
        raced.is_err(),
        "consumer must not be exposed before publisher exists"
    );
    assert!(
        !transport
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Consume(_)))
    );
    let _ = gate.release();
    for _ in 0..100 {
        tokio::task::yield_now().await;
        if let Ok(consumer) = coordinator.consumer("main").await {
            consumer.close().await.unwrap();
            coordinator.close().await.unwrap();
            return;
        }
    }
    panic!("consumer did not become ready after the publisher");
}

#[tokio::test(start_paused = true)]
async fn reliable_coordinator_does_not_consume_unlisted_requested_profiles() {
    let transport = Arc::new(MockTransport::default());
    let config = helper::config_with_delay(reliable_delay("allowed"), BTreeMap::new());
    let coordinator = RecoveryCoordinator::spawn(
        &helper::dyn_transport(&transport),
        helper::coordinator_config(config),
    );
    tokio::time::timeout(
        Duration::from_secs(1),
        helper::wait_for_state(&coordinator, |state| {
            matches!(state, ConnectionState::FailedPermanent { .. })
        }),
    )
    .await
    .expect("invalid requested profile must fail permanently");
    assert!(
        !transport
            .operations()
            .iter()
            .any(|op| matches!(op, TransportOperation::Consume(_))),
        "an unlisted requested profile must not consume"
    );
    coordinator.close().await.unwrap();
}

mod helper {
    use super::*;

    pub use crate::common::{broker, config, worker_profile};

    pub fn publisher_config() -> PublisherConfig {
        PublisherConfig::with_safety(8, Duration::from_secs(5), SafetyMode::Safe)
    }

    pub fn publish_request(message_id: &str, deadline: Instant) -> PublishRequest {
        let mut properties = MessageProperties::new(message_id);
        properties.content_type = Some(Arc::from("application/json"));
        PublishRequest::new(
            Destination::new("jobs", "high"),
            Bytes::from_static(b"payload"),
            properties,
            deadline,
        )
    }

    pub fn delivery(tag: u64, payload: &'static [u8]) -> TransportDelivery {
        TransportDelivery {
            delivery_tag: tag,
            exchange: "jobs".to_owned(),
            routing_key: "jobs".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(BTreeMap::new()),
            payload: Bytes::from_static(payload),
        }
    }

    /// Advances paused time until `expected` deliveries have been dispatched
    /// into the consumer's set buffer.
    pub async fn wait_until_dispatched(
        handle: &rabbit_rs_core::consumer::ConsumerSetHandle,
        expected: u64,
    ) {
        for _ in 0..200 {
            if handle.metrics_snapshot().deliveries_total >= expected {
                return;
            }
            tokio::time::advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
        }
        panic!("deliveries did not reach the set buffer within the advanced window");
    }

    /// Lets pending tasks run for a few paused-time slices.
    pub async fn flush_tasks() {
        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
        }
    }

    pub fn coordinator_config(
        config: Arc<rabbit_rs_core::config::ValidatedConfig>,
    ) -> RecoveryCoordinatorConfig {
        // These tests exercise the deterministic recovery sequence with the
        // profile's consumer established, so "main" is requested up front
        // with its payload (issue #49: recovery only establishes requested
        // profiles).
        let requested = [(
            "main".to_owned(),
            config.worker("main").expect("worker profile").clone(),
        )]
        .into_iter()
        .collect();
        RecoveryCoordinatorConfig {
            broker: broker("primary", "/", "guest"),
            policy: RecoveryPolicy::default(),
            publisher_config: publisher_config(),
            config,
            metrics: rabbit_rs_core::metrics::Metrics::default(),
            requested_profiles: Arc::new(std::sync::Mutex::new(requested)),
        }
    }

    pub fn dyn_transport(transport: &Arc<MockTransport>) -> Arc<dyn Transport> {
        transport.clone() as Arc<dyn Transport>
    }

    /// A directly-spawned subscription with an explicit connection generation,
    /// mirroring what `establish_requested_profile` builds per recovery
    /// generation: same subscription id, connection key, and channel id, only
    /// the generation moves.
    pub async fn direct_subscription(
        transport: &Arc<MockTransport>,
        connection_key: ConnectionKey,
        generation: u64,
    ) -> Subscription {
        // Keep the delivery stream open like a live broker subscription so a
        // delivery pushed after the pump parks still surfaces.
        transport.keep_delivery_stream_open();
        let channel = transport
            .connect(&broker("primary", "/", "guest"))
            .await
            .expect("connection")
            .open_consumer()
            .await
            .expect("consumer channel");
        Subscription::new("jobs", connection_key, "jobs", Arc::from(channel))
            .generation(generation)
            .prefetch(4)
            .channel_id(1)
    }

    /// A validated configuration with a custom delay strategy and publish
    /// routes, one worker ("main") on queue "jobs".
    pub fn config_with_delay(
        delay: DelayConfig,
        routes: BTreeMap<String, RouteConfig>,
    ) -> Arc<rabbit_rs_core::config::ValidatedConfig> {
        Arc::new(
            Config {
                brokers: vec![broker("primary", "/", "guest")],
                workers: vec![worker_profile("main", "primary", "jobs", 4)],
                topology_mode: TopologyMode::Declare,
                routes,
                delay,
                dead_letter: None,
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

    /// TTL delay configuration with a single 1 s bucket and the given expiry
    /// margin (the keep-alive period is the margin divided by two).
    pub fn ttl_delay(margin: Duration) -> DelayConfig {
        DelayConfig {
            mode: DelayMode::Ttl,
            buckets: vec![Duration::from_secs(1)],
            max_buckets: 8,
            queue_expiry_margin: margin,
            reliable: None,
        }
    }

    /// Queue specs passively redeclared on the mock transport, in call order.
    pub fn verify_queue_specs(transport: &MockTransport) -> Vec<QueueSpec> {
        transport
            .operations()
            .into_iter()
            .filter_map(|operation| match operation {
                TransportOperation::VerifyQueue(spec) => Some(spec),
                _ => None,
            })
            .collect()
    }

    /// Advances paused time until the keep-alive passively redeclared
    /// `queue` at least `minimum` times.
    pub async fn wait_for_keep_alive_redeclares(
        transport: &MockTransport,
        queue: &str,
        minimum: usize,
    ) {
        for _ in 0..200 {
            if verify_queue_specs(transport)
                .iter()
                .filter(|spec| spec.name == queue)
                .count()
                >= minimum
            {
                return;
            }
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }
        panic!(
            "keep-alive did not redeclare '{queue}' {minimum} time(s) within the advanced window"
        );
    }

    pub async fn wait_for_state(
        handle: &RecoveryCoordinatorHandle,
        predicate: impl Fn(&ConnectionState) -> bool,
    ) -> ConnectionState {
        handle.wait_for_state(predicate).await
    }

    pub async fn wait_for_actor(
        receiver: &mut watch::Receiver<ConnectionState>,
        predicate: impl Fn(&ConnectionState) -> bool,
    ) -> ConnectionState {
        loop {
            let current = receiver.borrow().clone();
            if predicate(&current) {
                return current;
            }
            receiver.changed().await.expect("connection actor alive");
        }
    }

    #[derive(Clone, Default)]
    pub struct RecordingClock {
        delays: Arc<Mutex<Vec<Duration>>>,
    }

    impl RecordingClock {
        pub fn delays(&self) -> Vec<Duration> {
            self.delays
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    #[async_trait]
    impl Clock for RecordingClock {
        async fn sleep(&self, duration: Duration) {
            self.delays
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(duration);
            tokio::time::sleep(duration).await;
        }
    }

    pub struct AdditiveJitter(pub Duration);

    impl JitterSource for AdditiveJitter {
        fn apply(&self, delay: Duration) -> Duration {
            delay.saturating_add(self.0)
        }
    }
}

use helper::*;

// ---------------------------------------------------------------------------
// Recovery coordinator tests (from recovery_coordinator.rs)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn publisher_replays_unconfirmed_messages_after_recovery() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    transport.push_pending_confirmation();
    let waiter = coordinator
        .publisher()
        .await
        .expect("publisher ready")
        .try_publish(publish_request(
            "replay-me",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish accepted");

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

    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("heartbeat missed"))
        .await
        .expect("loss reported");

    wait_for_state(&coordinator, |s| {
        matches!(
            s,
            ConnectionState::Recovering { .. } | ConnectionState::Connecting { .. }
        )
    })
    .await;

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 2 })
    })
    .await;

    let outcome = tokio::time::timeout(Duration::from_secs(5), waiter.wait())
        .await
        .expect("timeout waiting for confirmation")
        .expect("confirmation");
    assert_eq!(
        outcome,
        PublishOutcome::Confirmed {
            message_id: "replay-me".into()
        }
    );

    coordinator.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn consumer_generation_increments_after_reconnection() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let consumer = coordinator.consumer("main").await.expect("consumer handle");

    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("socket reset"))
        .await
        .expect("loss reported");

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 2 })
    })
    .await;

    drop(consumer);

    coordinator.close().await.expect("close");
}

/// Regression (audit 2026-09-14 #5): a token captured before a reconnection
/// (generation 1) and settled after the consumer was re-established
/// (generation 2) must be rejected with `StaleGeneration` and produce ZERO
/// wire operations — never an ack or reject on the new channel, where the
/// same numeric delivery tag belongs to a different delivery.
///
/// The stale settlement rides the set-level `try_settle_through`, which
/// routes by handle rather than by token origin — the one public entry point
/// where a foreign token reaches a newer generation's actor and the
/// `ensure_live_generation` fence must fire. The coordinator's composite
/// consumer routes by token origin (retiring stale sources instead), so this
/// reproduces the guarded scenario directly: two consumer sets share the
/// subscription id, connection key, and channel id; only the generation
/// moves, exactly as across a coordinator recovery.
#[tokio::test(start_paused = true)]
async fn stale_generation_token_is_rejected_without_any_wire_settlement() {
    let stale_transport = Arc::new(MockTransport::default());
    let live_transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    let connection_key = ConnectionKey::from_config(&config);

    // Generation 1: capture a delivery token, then retire the set the way
    // recovery does when it replaces a consumer set with a newer generation.
    let stale_set = ConsumerSet::spawn_with_metrics(
        vec![direct_subscription(&stale_transport, connection_key, 1).await],
        Metrics::default(),
    )
    .await
    .expect("generation 1 consumer set");
    stale_transport.push_delivery(Ok(delivery(1, b"stale")));
    let stale = stale_set.next().await.expect("generation 1 delivery");
    assert_eq!(stale.delivery_tag(), 1);
    stale_set.close().await.expect("close generation 1 set");
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }

    // Generation 2: same subscription, same connection key, same numeric
    // delivery tag — the delivery a stale ack would wrongly settle.
    let live_set = ConsumerSet::spawn_with_metrics(
        vec![direct_subscription(&live_transport, connection_key, 2).await],
        Metrics::default(),
    )
    .await
    .expect("generation 2 consumer set");
    live_transport.push_delivery(Ok(delivery(1, b"live")));
    let live = live_set.next().await.expect("generation 2 delivery");
    assert_eq!(live.delivery_tag(), 1);

    // Route the generation-1 token into the generation-2 actor.
    live_set
        .try_settle_through(stale.inner_token().clone())
        .expect("settle-through enqueued");

    let mut errors = Vec::new();
    for _ in 0..100 {
        errors = live_set.drain_errors();
        if !errors.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }

    let stale_error = errors
        .iter()
        .find(|error| error.kind == ConsumerErrorKind::StaleGeneration)
        .expect("stale-generation settlement error recorded");
    assert_eq!(stale_error.delivery_tag, 1);
    assert_eq!(stale_error.subscription, SubscriptionId::new("jobs"));

    for transport in [&stale_transport, &live_transport] {
        let settlements = transport
            .operations()
            .iter()
            .filter(|operation| {
                matches!(
                    operation,
                    TransportOperation::Ack { .. } | TransportOperation::Reject { .. }
                )
            })
            .count();
        assert_eq!(settlements, 0, "stale token must never reach the wire");
    }

    drop(stale_set);
    drop(live_set);
}

#[tokio::test(start_paused = true)]
async fn stale_consumer_handle_evicted_after_recovery() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let consumer1 = coordinator.consumer("main").await.expect("consumer handle");
    assert_eq!(
        consumer1.generation(),
        1,
        "first consumer should be generation 1"
    );

    // Simulate connection drop + recovery.
    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("socket reset"))
        .await
        .expect("loss reported");

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 2 })
    })
    .await;

    // The consumer from the coordinator should now be generation 2.
    let consumer2 = coordinator.consumer("main").await.expect("consumer handle");
    assert_eq!(
        consumer2.generation(),
        2,
        "second consumer should be generation 2 after recovery"
    );
    assert_ne!(
        consumer1.generation(),
        consumer2.generation(),
        "stale handle should be evicted after recovery"
    );

    drop(consumer1);
    drop(consumer2);

    coordinator.close().await.expect("close");
}

/// Issue #248: a consumer handle retained across a recovery (the embedder's
/// consumer cache) must never serve deliveries from the retired generation:
/// their settlement tokens route to the dead actor, so the embedder observes
/// a bare closed error on ack instead of the recoverable pop-time error its
/// retry contract catches. The retired set must refuse its buffered
/// deliveries, and recovery must re-establish a working generation.
#[tokio::test(start_paused = true)]
async fn retired_consumer_set_refuses_its_buffered_deliveries_after_recovery() {
    let transport = Arc::new(MockTransport::default());
    // Keep subscription streams open between pushes (like a live broker) so
    // the generation-1 pump does not end its stream on the startup drain.
    transport.keep_delivery_stream_open();
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let stale = coordinator.consumer("main").await.expect("consumer handle");

    // Buffer three deliveries into the generation-1 set (prefetch 4 → the
    // flume holds up to 8), mirroring the kill-mid-consume race: the retired
    // generation holds deliveries nobody consumed yet.
    for tag in 1..=3 {
        transport.push_delivery(Ok(delivery(tag, b"orphan")));
    }
    wait_until_dispatched(&stale, 3).await;

    // A live set still serves its buffer normally.
    let live = stale
        .try_next()
        .expect("live set serves its buffer")
        .expect("a buffered delivery is available");
    assert_eq!(live.delivery_tag(), 1);

    // Cut and reconnect instantly: recovery establishes generation 2 and
    // closes the generation-1 set (`establish_requested_profile` runs
    // `old.close()`).
    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("socket reset"))
        .await
        .expect("loss reported");

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 2 })
    })
    .await;

    // The retired handle must refuse every entry point instead of serving
    // its buffered orphans. The unserviced orphans stay unacked, so the
    // broker redelivers them on generation 2 (at-least-once preserved).
    let error = stale
        .try_next()
        .expect_err("retired set must refuse try_next");
    assert_eq!(error.kind(), ConsumerErrorKind::Closed);
    let error = tokio::time::timeout(Duration::from_secs(5), stale.next())
        .await
        .expect("next must not park on a retired set")
        .expect_err("retired set must refuse next");
    assert_eq!(error.kind(), ConsumerErrorKind::Closed);
    let error = stale
        .try_next_batch(4)
        .expect_err("retired set must refuse try_next_batch");
    assert_eq!(error.kind(), ConsumerErrorKind::Closed);

    // The mechanism the guard prevents: a served orphan's settlement routes
    // to the dead actor and fails terminally.
    assert_eq!(live.try_ack(), Err(SettlementErrorKind::Closed));

    // Retire the parked generation-1 pump and prove the fresh generation
    // delivers and settles. Both generations compete on the shared mock
    // queue and the delivery `Notify` makes no ordering guarantee, so the
    // parked generation-1 pump may receive a pushed delivery before its
    // forward to the closed actor fails: each push either feeds the fresh
    // set or retires the parked pump, so pushing one delivery at a time
    // converges without depending on the wakeup order.
    let fresh = coordinator.consumer("main").await.expect("fresh handle");
    assert_eq!(fresh.generation(), 2);
    assert!(!fresh.is_closed());

    let mut delivered = None;
    for tag in 0..=3u64 {
        transport.push_delivery(Ok(delivery(tag, b"after-recovery")));
        if let Ok(next) = tokio::time::timeout(Duration::from_millis(1), fresh.next()).await {
            delivered = Some(next.expect("fresh handle must deliver after recovery"));
            break;
        }
        flush_tasks().await;
    }
    let delivered = delivered.expect("fresh set must receive a delivery after recovery");
    delivered
        .try_ack()
        .expect("an ack on the live generation must be accepted");
    flush_tasks().await;
    assert!(
        fresh.drain_errors().is_empty(),
        "an ack on the live generation must settle cleanly"
    );

    coordinator.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn deterministic_recovery_order_connection_channels_topology_consumers_publisher() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let operations = transport.operations();

    let connect_idx = operations
        .iter()
        .position(|op| matches!(op, TransportOperation::Connect { .. }))
        .expect("connect");

    let open_publisher_idx = operations
        .iter()
        .position(|op| matches!(op, TransportOperation::OpenPublisher))
        .expect("open publisher");

    let declare_queue_idx = operations
        .iter()
        .position(|op| matches!(op, TransportOperation::DeclareQueue(_)))
        .expect("declare queue");

    let enable_confirms_idx = operations
        .iter()
        .position(|op| matches!(op, TransportOperation::EnableConfirms))
        .expect("enable confirms");

    assert!(connect_idx < open_publisher_idx);
    assert!(open_publisher_idx < declare_queue_idx);
    assert!(declare_queue_idx < enable_confirms_idx);

    coordinator.close().await.expect("close");
}

/// Issue #95: a consumer acquired on demand can take the establish lock
/// while the recovery generation is still mid topology reconcile. A fresh
/// quorum queue rejects `basic.consume` with 404 until its `queue.declare`
/// completes, so the establish path must not subscribe before the
/// declaration completes — it must wait for (or perform) it.
#[tokio::test(start_paused = true)]
async fn on_demand_consumer_establishment_waits_for_the_queue_declaration() {
    let transport = Arc::new(MockTransport::default());
    // Park the recovery generation mid `queue.declare`: the topology plan is
    // not applied yet, which is exactly the window in which an on-demand
    // acquisition races the reconcile on the lab.
    let gate = transport.push_declare_queue_gate();
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;
    gate.wait_entered().await;

    // The timeout owns the establishment future: an `Elapsed` drops it, and
    // tokio's fair locks release any guard or queued waiter on drop.
    let raced = tokio::time::timeout(Duration::from_secs(1), coordinator.consumer("main")).await;
    assert!(
        raced.is_err(),
        "consumer establishment must not complete before the queue declaration: {raced:?}"
    );

    let _ = gate.release();
    let consumer = coordinator.consumer("main").await.expect("consumer handle");

    // The declaration happened exactly once: the establish path observed the
    // shared reconciler instead of re-declaring for the same generation.
    let declare_count = transport
        .operations()
        .iter()
        .filter(|op| matches!(op, TransportOperation::DeclareQueue(_)))
        .count();
    assert_eq!(declare_count, 1);

    drop(consumer);
    coordinator.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn loss_during_recovery_cancels_and_restarts() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("first loss"))
        .await
        .expect("first loss");

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Recovering { .. })
    })
    .await;

    transport.push_connect_result(Err(TransportError::connection("second loss")));
    coordinator
        .connection_lost(TransportError::connection("second loss"))
        .await
        .expect("second loss");

    transport.push_connect_result(Ok(()));
    wait_for_state(&coordinator, |s| matches!(s, ConnectionState::Ready { .. })).await;

    coordinator.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn permanent_error_stops_the_recovery_loop() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    transport.push_connect_result(Ok(()));

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    coordinator
        .connection_lost(TransportError::authentication("credentials rejected"))
        .await
        .expect("permanent loss reported");

    let state = wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::FailedPermanent { .. })
    })
    .await;

    assert!(matches!(
        state,
        ConnectionState::FailedPermanent {
            kind: TransportErrorKind::Authentication,
            ..
        }
    ));

    coordinator.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn permanent_topology_failure_fails_the_pool_instead_of_retrying_forever() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Ok(()));
    // A topology declare the broker refuses permanently (e.g. vhost
    // permissions reject the queue name): recovery must fail the pool,
    // never flatten the refusal into a recoverable loss that reconnects
    // and re-declares forever.
    transport.push_operation_result(Err(TransportError::authentication(
        "ACCESS_REFUSED: no permission to declare queue",
    )));

    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    let state = tokio::select! {
        state = coordinator.wait_for_state(|state| {
            matches!(state, ConnectionState::FailedPermanent { .. })
        }) => state,
        ready = coordinator.wait_for_state(|state| {
            matches!(state, ConnectionState::Ready { generation: 2.. })
        }) => {
            panic!("a permanent topology failure was retried and the pool reached {ready:?}")
        }
    };

    assert!(matches!(
        state,
        ConnectionState::FailedPermanent {
            kind: TransportErrorKind::Authentication,
            ..
        }
    ));

    coordinator.close().await.expect("close");
}

// ---------------------------------------------------------------------------
// Permanent-error classification (audit HIGH 4–5): topology 404/406 verdicts
// and permanent consumer/publisher establishment errors must fail the pool
// instead of being flattened into retryable connection errors that reconnect
// and re-declare forever.
// ---------------------------------------------------------------------------

/// A topology declare the broker rejects permanently with `PRECONDITION_FAILED`
/// (406 — a pre-existing queue with incompatible arguments, never
/// self-healing) must fail the pool exactly like the `ACCESS_REFUSED` case
/// above: reconnecting and re-declaring can never heal an argument mismatch.
#[tokio::test(start_paused = true)]
async fn precondition_failed_topology_declare_fails_permanently_without_reconnect_loop() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Ok(()));
    // The 406 verdict as the transport classifies it: the protocol kind, the
    // same non-recoverable class the ACCESS_REFUSED test above observes
    // through the authentication kind.
    transport.push_operation_result(Err(TransportError::protocol(
        "PRECONDITION_FAILED - inequivalent arg 'x-queue-type' for queue 'jobs' in vhost '/': received none but current is the value 'quorum'",
    )));

    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    let state = tokio::select! {
        state = coordinator.wait_for_state(|state| {
            matches!(state, ConnectionState::FailedPermanent { .. })
        }) => state,
        ready = coordinator.wait_for_state(|state| {
            matches!(state, ConnectionState::Ready { generation: 2.. })
        }) => {
            panic!("a 406 topology verdict was retried and the pool reached {ready:?}")
        }
    };

    assert!(matches!(
        state,
        ConnectionState::FailedPermanent {
            kind: TransportErrorKind::Protocol,
            ..
        }
    ));

    // The failure was counted once and never again: a permanent failure stops
    // the recovery loop, so the counter freezes instead of climbing.
    let failures = coordinator.metrics_snapshot().recovery_failures_total;
    assert_eq!(failures, 1, "exactly one failed recovery generation");
    for _ in 0..50 {
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(
        coordinator.metrics_snapshot().recovery_failures_total,
        failures,
        "a permanent topology failure must stop scheduling recovery attempts"
    );

    coordinator.close().await.expect("close");
}

/// Consumer establishment refused permanently (`ACCESS_REFUSED` on
/// `basic.consume` — no read permission on the queue — or a `QoS` precondition
/// rejection) must stay permanent through `CoordinatorError::Consumer`:
/// flattening it into a retryable connection error tears the shared
/// connection down and re-establishes it forever.
#[tokio::test(start_paused = true)]
async fn permanent_consumer_establishment_error_stays_permanent() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Ok(()));
    // `set_qos` consumes this result (same injection point as the transient
    // retry test): a refusal the broker will repeat on every generation.
    transport.push_consumer_result(Err(TransportError::authentication(
        "ACCESS_REFUSED: no read permission on queue 'jobs'",
    )));

    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    let state = tokio::select! {
        state = coordinator.wait_for_state(|state| {
            matches!(state, ConnectionState::FailedPermanent { .. })
        }) => state,
        ready = coordinator.wait_for_state(|state| {
            matches!(state, ConnectionState::Ready { generation: 2.. })
        }) => {
            panic!("a permanent consumer-establishment refusal was retried and the pool reached {ready:?}")
        }
    };

    assert!(matches!(
        state,
        ConnectionState::FailedPermanent {
            kind: TransportErrorKind::Authentication,
            ..
        }
    ));

    coordinator.close().await.expect("close");
}

/// Regression: a transient connection failure during reconcile must keep the
/// historical rollback-and-retry behavior — the permanence classification may
/// only stop the loop for causes recovery can never fix.
#[tokio::test(start_paused = true)]
async fn transient_reconcile_failure_still_retries() {
    let transport = Arc::new(MockTransport::default());
    // First connection succeeds; recovery generation 1 fails mid reconcile.
    transport.push_connect_result(Ok(()));
    transport.push_operation_result(Err(TransportError::connection(
        "connection reset during declare",
    )));
    // The retry: connect + reconcile succeed.
    transport.push_connect_result(Ok(()));

    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    // Advance time through the backoff so the retry can occur.
    tokio::time::advance(Duration::from_secs(2)).await;

    let ready2 = tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_state(
            &coordinator,
            |s| matches!(s, ConnectionState::Ready { generation: g } if *g >= 2),
        ),
    )
    .await;
    assert!(
        ready2.is_ok(),
        "a transient reconcile failure must retry with backoff, state: {:?}",
        coordinator.state()
    );

    coordinator.close().await.expect("close");
}

#[tokio::test(start_paused = true)]
async fn recovery_failure_rolls_back_and_retries() {
    let transport = Arc::new(MockTransport::default());
    // First connection succeeds; recovery generation 1 will attempt consumers.
    transport.push_connect_result(Ok(()));
    // Make the first consumer-set spawn fail (set_qos consumes this error).
    transport.push_consumer_result(Err(TransportError::connection("test failure")));
    // Pre-queue results for the retry: connect succeeds, consumer succeeds.
    transport.push_connect_result(Ok(()));
    transport.push_consumer_result(Ok(()));

    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    // Wait for the first Ready generation so recovery runs.  The state may
    // transition through Ready{1} → Recovering → Connecting → Ready{2} very
    // quickly, so we wait for Ready with any generation ≥ 1, then for the
    // consumer to appear.
    wait_for_state(&coordinator, |s| matches!(s, ConnectionState::Ready { .. })).await;

    // If the first recovery failed, the coordinator drives the actor to
    // Recovering and rolls back last_generation.  Advance time through the
    // backoff so the reconnection and second recovery can occur.
    tokio::time::advance(Duration::from_secs(2)).await;

    // Wait for the second Ready generation (the retry).
    let ready2 = tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_state(
            &coordinator,
            |s| matches!(s, ConnectionState::Ready { generation: g } if *g >= 2),
        ),
    )
    .await;
    assert!(
        ready2.is_ok(),
        "coordinator should reach Ready{{gen>=2}} after rollback+retry, state: {:?}",
        coordinator.state()
    );

    // The consumer should be available after the successful retry.
    let consumer = tokio::time::timeout(Duration::from_secs(5), coordinator.consumer("main"))
        .await
        .expect("timed out waiting for consumer")
        .expect("consumer should become available after retry");

    drop(consumer);

    coordinator.close().await.expect("close");
}

/// A transition that lands between the caller's state observation and the
/// `wait_for_transition` call must wake the caller.
///
/// The watch keeps only the latest value, so a fresh receiver that marks the
/// current value as seen before awaiting `changed()` sleeps past the very
/// transition being waited for — the lost wakeup behind issue #111's
/// 30-second readiness timeouts.
#[tokio::test(start_paused = true)]
async fn wait_for_transition_returns_when_the_transition_already_landed() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    // Observe a transitional state, the way `ClientPool::consumer`'s
    // acquisition loop does just before it decides to wait.
    let observed = wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Connecting { .. })
    })
    .await;

    // The transition to Ready lands BEFORE the caller manages to wait.
    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    // The wait must resolve immediately: the state already left what the
    // caller observed. The paused-time bound fails the test if the wakeup
    // was lost.
    let next = tokio::time::timeout(
        Duration::from_secs(1),
        coordinator.wait_for_transition(&observed),
    )
    .await
    .expect("a transition that already landed must not be lost");
    assert_eq!(next, Some(ConnectionState::Ready { generation: 1 }));

    coordinator.close().await.expect("close");
}

// ---------------------------------------------------------------------------
// Publisher wake-up (audit F-03): a failed publisher Ready event must roll
// the generation back so recovery re-runs instead of leaving the publisher
// suspended with its generation consumed.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn publisher_ready_event_failure_rolls_back_generation_and_recovers() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    // The fresh channel of the next generation rejects confirm.select once
    // (transient failure): recovery must not report success while the
    // publisher stays suspended with its generation consumed.
    transport.push_enable_confirms_result(Err(TransportError::connection("confirm.select failed")));
    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("heartbeat missed"))
        .await
        .expect("loss reported");

    tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_state(&coordinator, |s| {
            matches!(s, ConnectionState::Ready { generation: 3 })
        }),
    )
    .await
    .expect("recovery must re-run after the publisher Ready event failure");

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let waiter = coordinator
        .publisher()
        .await
        .expect("publisher ready")
        .try_publish(publish_request(
            "post-recovery",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish accepted");
    let outcome = tokio::time::timeout(Duration::from_secs(10), waiter.wait())
        .await
        .expect("confirmation within timeout")
        .expect("publish must be confirmed after recovery");
    assert_eq!(
        outcome,
        PublishOutcome::Confirmed {
            message_id: "post-recovery".into()
        }
    );

    coordinator.close().await.expect("close");
}

// ---------------------------------------------------------------------------
// Publisher wake-up (audit F-02): `delay.mode=auto` compiles to the plugin
// strategy, so the first delayed publish declares the `*.delayed` exchange.
// A channel-level declare failure (540 when the plugin is absent, classified
// recoverable by the lapin mapping) must fail that single message terminally
// and leave the actor ready — never suspend the publisher.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn delayed_publish_declare_failure_fails_that_message_and_keeps_publisher_ready() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    transport.push_operation_result(Err(TransportError::connection(
        "exchange.declare: 540 NOT_IMPLEMENTED - x-delayed-message exchange type not registered",
    )));

    let mut properties = MessageProperties::new("delayed-one");
    properties.delay_ms = Some(60_000);
    let waiter = coordinator
        .publisher()
        .await
        .expect("publisher ready")
        .try_publish(PublishRequest::new(
            Destination::new("jobs", "high"),
            Bytes::from_static(b"payload"),
            properties,
            Instant::now() + Duration::from_secs(5),
        ))
        .expect("publish accepted");

    let outcome = tokio::time::timeout(Duration::from_secs(10), waiter.wait())
        .await
        .expect("waiter resolved")
        .expect_err("the delayed publish must fail terminally");
    assert_eq!(
        outcome.kind(),
        PublishErrorKind::Transport,
        "declare failure must fail the message terminally, not suspend the publisher"
    );

    // The actor stays ready: ordinary publishing keeps working.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let follow_up = coordinator
        .publisher()
        .await
        .expect("publisher ready")
        .try_publish(publish_request(
            "still-published",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish accepted");
    let outcome = tokio::time::timeout(Duration::from_secs(10), follow_up.wait())
        .await
        .expect("confirmation within timeout")
        .expect("publishing must keep working after a delayed declare failure");
    assert_eq!(
        outcome,
        PublishOutcome::Confirmed {
            message_id: "still-published".into()
        }
    );

    coordinator.close().await.expect("close");
}

// ---------------------------------------------------------------------------
// On-demand establishment error kind (audit HIGH 5) and publisher-slot lock
// (audit MEDIUM): a failure on a healthy connection must surface its real
// kind, and the publisher slot must never be locked across an awaited actor
// round-trip.
// ---------------------------------------------------------------------------

/// On-demand establishment of a profile requested after the last generation
/// must surface the real error kind to the connection actor: a permanent
/// refusal fails the pool instead of being reported as a generic recoverable
/// `connection_lost` on a healthy connection.
#[tokio::test(start_paused = true)]
async fn on_demand_consumer_establishment_failure_surfaces_the_real_error_kind() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );
    // "main" is established by generation 1; "secondary" is requested later,
    // so its establishment rides the on-demand path.
    let requested = Arc::new(Mutex::new(
        [(
            "main".to_owned(),
            config.worker("main").expect("worker profile").clone(),
        )]
        .into_iter()
        .collect(),
    ));
    let coordinator_config = RecoveryCoordinatorConfig {
        requested_profiles: requested.clone(),
        ..coordinator_config(config)
    };

    let coordinator = RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config);

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    requested
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            "secondary".to_owned(),
            worker_profile("secondary", "primary", "jobs", 4),
        );
    // The on-demand establishment's `set_qos` is refused permanently.
    transport.push_consumer_result(Err(TransportError::authentication(
        "ACCESS_REFUSED: no read permission on queue 'jobs'",
    )));

    let error = coordinator
        .consumer("secondary")
        .await
        .expect_err("the establishment is refused");
    assert!(
        error.to_string().contains("ACCESS_REFUSED"),
        "the caller observes the real failure, got: {error}"
    );

    tokio::time::advance(Duration::from_secs(2)).await;
    let state = tokio::select! {
        state = coordinator.wait_for_state(|s| {
            matches!(s, ConnectionState::FailedPermanent { .. })
        }) => state,
        ready = coordinator.wait_for_state(|s| {
            matches!(s, ConnectionState::Ready { generation: 2.. })
        }) => {
            panic!("an on-demand permanent refusal was flattened into a retry and the pool reached {ready:?}")
        }
    };
    assert!(matches!(
        state,
        ConnectionState::FailedPermanent {
            kind: TransportErrorKind::Authentication,
            ..
        }
    ));

    coordinator.close().await.expect("close");
}

/// A `wait_for_publisher` racing a recovery generation must complete during
/// the transition: the publisher slot lock must never be held across the
/// awaited actor round-trip (`connection_event(Ready)`), or acquisition parks
/// behind it with no deadline.
#[tokio::test(start_paused = true)]
async fn wait_for_publisher_completes_while_a_generation_transition_is_in_flight() {
    let transport = Arc::new(MockTransport::default());
    let config = config(
        vec![broker("primary", "/", "guest")],
        vec![worker_profile("main", "primary", "jobs", 4)],
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));

    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    // An unconfirmed publication is retained for replay: the Ready event of
    // the next generation flushes it through the publisher actor while the
    // coordinator adopts the fresh channel.
    transport.push_pending_confirmation();
    let waiter = coordinator
        .publisher()
        .await
        .expect("publisher ready")
        .try_publish(publish_request(
            "in-flight",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish accepted");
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

    // Park the publisher actor mid `connection_event(Ready)`: the
    // `enable_confirms` gate holds the actor inside the round-trip the
    // coordinator awaits — the window in which the coordinator must not hold
    // the publisher slot lock.
    let gate = transport.push_enable_confirms_gate();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("heartbeat missed"))
        .await
        .expect("loss reported");

    wait_for_state(&coordinator, |s| {
        matches!(
            s,
            ConnectionState::Recovering { .. } | ConnectionState::Connecting { .. }
        )
    })
    .await;
    tokio::time::advance(Duration::from_millis(200)).await;
    gate.wait_entered().await;

    // The acquisition must resolve while the transition is still parked — a
    // slot lock held across the round-trip would park it with no deadline.
    let acquisition = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move { coordinator.wait_for_publisher().await })
    };
    let publisher = tokio::time::timeout(Duration::from_secs(1), acquisition)
        .await
        .expect("wait_for_publisher must complete while the generation transition is parked")
        .expect("acquisition task joined")
        .expect("publisher handle available during the transition");
    drop(publisher);

    let _ = gate.release();
    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 2 })
    })
    .await;
    let outcome = tokio::time::timeout(Duration::from_secs(5), waiter.wait())
        .await
        .expect("confirmation within timeout")
        .expect("the replayed publication must be confirmed");
    assert_eq!(
        outcome,
        PublishOutcome::Confirmed {
            message_id: "in-flight".into()
        }
    );

    coordinator.close().await.expect("close");
}

// ---------------------------------------------------------------------------
// Recovery state machine tests (from recovery_state_machine.rs)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn transitions_from_disconnected_through_connecting_to_ready() {
    let transport = Arc::new(MockTransport::default());
    let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
        transport,
        broker("primary", "/", "guest"),
        RecoveryPolicy::default(),
        Arc::new(TokioClock),
        Arc::new(EqualJitter),
        Metrics::default(),
    );
    let mut states = actor.subscribe();

    assert_eq!(*states.borrow(), ConnectionState::Disconnected);
    actor.start().await.expect("start command");
    wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Connecting { attempt: 1 })
    })
    .await;
    let ready = wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Ready { .. })
    })
    .await;

    assert_eq!(ready, ConnectionState::Ready { generation: 1 });
}

#[tokio::test(start_paused = true)]
async fn retries_with_100_200_and_400_millisecond_backoff() {
    let transport = Arc::new(MockTransport::default());
    for attempt in 1..=3 {
        transport.push_connect_result(Err(TransportError::connection(format!(
            "failure {attempt}"
        ))));
    }
    let clock = Arc::new(RecordingClock::default());
    let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
        transport,
        broker("primary", "/", "guest"),
        RecoveryPolicy::default(),
        clock.clone(),
        Arc::new(IdentityJitter),
        Metrics::default(),
    );
    let mut states = actor.subscribe();

    actor.start().await.expect("start command");
    wait_for_actor(&mut states, |state| {
        matches!(
            state,
            ConnectionState::Recovering {
                retry_in,
                ..
            } if *retry_in == Duration::from_millis(100)
        )
    })
    .await;
    assert_eq!(clock.delays(), vec![Duration::from_millis(100)]);

    tokio::time::advance(Duration::from_millis(100)).await;
    wait_for_actor(&mut states, |state| {
        matches!(
            state,
            ConnectionState::Recovering {
                retry_in,
                ..
            } if *retry_in == Duration::from_millis(200)
        )
    })
    .await;

    tokio::time::advance(Duration::from_millis(200)).await;
    wait_for_actor(&mut states, |state| {
        matches!(
            state,
            ConnectionState::Recovering {
                retry_in,
                ..
            } if *retry_in == Duration::from_millis(400)
        )
    })
    .await;

    assert_eq!(
        clock.delays(),
        vec![
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400),
        ]
    );
}

#[test]
fn exponential_backoff_is_capped_at_30_seconds() {
    let policy = RecoveryPolicy::default();

    assert_eq!(policy.delay_for_failure(20), Duration::from_secs(30));
}

#[tokio::test(start_paused = true)]
async fn injected_jitter_controls_the_observed_retry_delay() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Err(TransportError::connection("offline")));
    let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
        transport,
        broker("primary", "/", "guest"),
        RecoveryPolicy::default(),
        Arc::new(RecordingClock::default()),
        Arc::new(AdditiveJitter(Duration::from_millis(25))),
        Metrics::default(),
    );
    let mut states = actor.subscribe();

    actor.start().await.expect("start command");
    let recovering = wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Recovering { .. })
    })
    .await;

    assert!(matches!(
        recovering,
        ConnectionState::Recovering { retry_in, .. }
            if retry_in == Duration::from_millis(125)
    ));
}

#[tokio::test(start_paused = true)]
async fn authentication_failure_is_permanent() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Err(TransportError::authentication("access refused")));
    let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
        transport,
        broker("primary", "/", "guest"),
        RecoveryPolicy::default(),
        Arc::new(TokioClock),
        Arc::new(EqualJitter),
        Metrics::default(),
    );
    let mut states = actor.subscribe();

    actor.start().await.expect("start command");
    let failed = wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::FailedPermanent { .. })
    })
    .await;

    assert!(matches!(
        failed,
        ConnectionState::FailedPermanent {
            kind: TransportErrorKind::Authentication,
            ..
        }
    ));
}

#[tokio::test(start_paused = true)]
async fn ready_connection_loss_enters_recovery() {
    let transport = Arc::new(MockTransport::default());
    let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
        transport,
        broker("primary", "/", "guest"),
        RecoveryPolicy::default(),
        Arc::new(RecordingClock::default()),
        Arc::new(IdentityJitter),
        Metrics::default(),
    );
    let mut states = actor.subscribe();
    actor.start().await.expect("start command");
    wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Ready { generation: 1 })
    })
    .await;

    actor
        .connection_lost(TransportError::connection("heartbeat missed"))
        .await
        .expect("loss command");
    let recovering = wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Recovering { .. })
    })
    .await;

    assert!(matches!(
        recovering,
        ConnectionState::Recovering {
            attempt: 1,
            retry_in,
            ..
        } if retry_in == Duration::from_millis(100)
    ));
}

#[tokio::test(start_paused = true)]
async fn close_interrupts_an_active_backoff() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Err(TransportError::connection("offline")));
    let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
        transport,
        broker("primary", "/", "guest"),
        RecoveryPolicy::default(),
        Arc::new(TokioClock),
        Arc::new(EqualJitter),
        Metrics::default(),
    );
    let mut states = actor.subscribe();
    actor.start().await.expect("start command");
    wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Recovering { .. })
    })
    .await;

    actor.close().await.expect("close during backoff");

    assert_eq!(*states.borrow(), ConnectionState::Closed);
}

#[tokio::test(start_paused = true)]
async fn generation_increments_after_successful_recovery() {
    let transport = Arc::new(MockTransport::default());
    let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
        transport,
        broker("primary", "/", "guest"),
        RecoveryPolicy::default(),
        Arc::new(RecordingClock::default()),
        Arc::new(IdentityJitter),
        Metrics::default(),
    );
    let mut states = actor.subscribe();
    actor.start().await.expect("start command");
    wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Ready { generation: 1 })
    })
    .await;

    actor
        .connection_lost(TransportError::connection("socket reset"))
        .await
        .expect("loss command");
    wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Recovering { .. })
    })
    .await;
    tokio::time::advance(Duration::from_millis(100)).await;
    let ready = wait_for_actor(&mut states, |state| {
        matches!(state, ConnectionState::Ready { generation: 2 })
    })
    .await;

    assert_eq!(ready, ConnectionState::Ready { generation: 2 });
}

#[tokio::test(start_paused = true)]
async fn pool_evicts_stale_consumer_handle_after_recovery() {
    let transport = Arc::new(MockTransport::default());

    // Pre-queue results: initial connect + consumer succeed.
    transport.push_connect_result(Ok(()));
    transport.push_consumer_result(Ok(()));
    // Recovery: connect + consumer succeed.
    transport.push_connect_result(Ok(()));
    transport.push_consumer_result(Ok(()));

    let pool = ClientPool::new(
        config(
            vec![broker("primary", "/", "guest")],
            vec![worker_profile("main", "primary", "jobs", 4)],
        ),
        transport.clone() as Arc<dyn Transport>,
    );

    // Get initial consumer — generation 1.
    let consumer1 = pool.consumer("main").await.expect("consumer handle");
    assert_eq!(
        consumer1.generation(),
        1,
        "first pool consumer should be generation 1"
    );

    // Simulate connection loss + recovery.
    pool.simulate_connection_loss_for_tests("primary", TransportError::connection("socket reset"))
        .await
        .expect("loss reported");

    // Advance time through the backoff and let the recovery complete.
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }

    // Wait for recovery to complete (generation 2).
    let consumer2 = tokio::time::timeout(Duration::from_secs(10), pool.consumer("main"))
        .await
        .expect("timed out waiting for consumer")
        .expect("consumer should be available after recovery");

    assert_eq!(
        consumer2.generation(),
        2,
        "pool should return generation 2 consumer after recovery"
    );
    assert_ne!(
        consumer1.generation(),
        consumer2.generation(),
        "pool should evict stale handle and return a fresh one"
    );

    drop(consumer1);
    drop(consumer2);
    pool.close().await.expect("close pool");
}

/// Issue #77 / audit F-13: `queue_size` and `purge_queue` must ride the
/// coordinator's single connection (and its recovery machinery) instead of
/// caching a second raw connection per vhost.
///
/// Before the fix the admin path opened and cached its own connection
/// outside the actor: the `connect_count` assertion fails (two connects),
/// and after a broker restart the cached dead connection made these
/// operations fail forever.
#[tokio::test(start_paused = true)]
async fn admin_ops_ride_the_coordinator_connection_and_survive_recovery() {
    let transport = Arc::new(MockTransport::default());
    transport.keep_delivery_stream_open();
    // Initial connect + consumer, then recovery connect + consumer.
    transport.push_connect_result(Ok(()));
    transport.push_consumer_result(Ok(()));
    transport.push_connect_result(Ok(()));
    transport.push_consumer_result(Ok(()));

    let pool = ClientPool::new(
        config(
            vec![broker("primary", "/", "guest")],
            vec![worker_profile("main", "primary", "jobs", 4)],
        ),
        transport.clone() as Arc<dyn Transport>,
    );

    // Establish the coordinator connection first so the connect count
    // discriminates: admin operations must not add a second connection.
    let consumer = pool.consumer("main").await.expect("consumer handle");
    drop(consumer);

    transport.push_queue_size(Ok(42));
    let size = pool
        .queue_size("primary", "jobs")
        .await
        .expect("queue size on the live connection");
    assert_eq!(size, 42);
    pool.purge_queue("primary", "jobs")
        .await
        .expect("purge on the live connection");

    let connect_count = transport
        .operations()
        .iter()
        .filter(|op| matches!(op, TransportOperation::Connect { .. }))
        .count();
    assert_eq!(
        connect_count, 1,
        "admin operations must ride the coordinator's single connection"
    );

    // Simulate a broker restart: the actor observes the loss, recovers the
    // connection, and admin operations work again — without process restart.
    pool.simulate_connection_loss_for_tests("primary", TransportError::connection("socket reset"))
        .await
        .expect("loss reported");
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }

    transport.push_queue_size(Ok(7));
    let size = tokio::time::timeout(Duration::from_secs(10), pool.queue_size("primary", "jobs"))
        .await
        .expect("queue_size must not hang after recovery")
        .expect("queue size must succeed after recovery");
    assert_eq!(size, 7);
    assert!(transport.operations().iter().any(|op| matches!(
        op,
        TransportOperation::QueueSize { queue, .. } if queue == "jobs"
    )));

    pool.close().await.expect("close pool");
}

/// Issue #77: when the connection actor failed permanently, admin
/// operations must surface a typed error promptly instead of hanging.
#[tokio::test(start_paused = true)]
async fn admin_operations_fail_fast_when_the_connection_failed_permanently() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Err(TransportError::authentication(
        "credentials rejected by the broker",
    )));

    let pool = ClientPool::new(
        config(
            vec![broker("primary", "/", "guest")],
            vec![worker_profile("main", "primary", "jobs", 4)],
        ),
        transport.clone() as Arc<dyn Transport>,
    );

    let error = tokio::time::timeout(Duration::from_secs(5), pool.queue_size("primary", "jobs"))
        .await
        .expect("queue_size must fail instead of hanging on a permanently failed actor")
        .expect_err("queue_size must fail on a permanently failed actor");
    assert!(
        format!("{error}").contains("failed permanently"),
        "error must identify the permanent failure, got: {error}"
    );

    pool.close().await.expect("close pool");
}

/// Issue #285: when the pool has published `FailedPermanent { reason }`, admin
/// operations must surface that published reason — the actual refusal text —
/// instead of a bare state notice, and never raw lapin state text like
/// `invalid connection state: Closed`.
#[tokio::test(start_paused = true)]
async fn admin_operations_surface_the_permanent_failure_reason() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Err(TransportError::authentication(
        "credentials rejected by the broker",
    )));

    let pool = ClientPool::new(
        config(
            vec![broker("primary", "/", "guest")],
            vec![worker_profile("main", "primary", "jobs", 4)],
        ),
        transport.clone() as Arc<dyn Transport>,
    );

    let error = tokio::time::timeout(Duration::from_secs(5), pool.queue_size("primary", "jobs"))
        .await
        .expect("queue_size must fail instead of hanging on a permanently failed actor")
        .expect_err("queue_size must fail on a permanently failed actor");
    let error = format!("{error}");
    assert!(
        error.contains("broker connection failed permanently: credentials rejected by the broker"),
        "the published permanent-failure reason must be surfaced, got: {error}"
    );
    assert!(
        !error.contains("invalid connection state"),
        "raw lapin state text must not leak: {error}"
    );

    pool.close().await.expect("close pool");
}

/// Issue #285 follow-up: when the pool has published `FailedPermanent { reason }`,
/// publisher acquisition must surface that published reason too — the same
/// contract the consumer and admin paths already honor — instead of a bare
/// state notice.
#[tokio::test(start_paused = true)]
async fn publisher_acquisition_surfaces_the_permanent_failure_reason() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Err(TransportError::authentication(
        "credentials rejected by the broker",
    )));

    let pool = ClientPool::new(
        config(
            vec![broker("primary", "/", "guest")],
            vec![worker_profile("main", "primary", "jobs", 4)],
        ),
        transport.clone() as Arc<dyn Transport>,
    );

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        pool.publish_batch(vec![(
            "primary".into(),
            publish_request("m0", Instant::now() + Duration::from_secs(1)),
        )]),
    )
    .await
    .expect("publish_batch must fail instead of hanging on a permanently failed actor")
    .expect_err("publish_batch must fail on a permanently failed actor");
    let error = format!("{error}");
    assert!(
        error.contains("broker connection failed permanently: credentials rejected by the broker"),
        "the published permanent-failure reason must be surfaced, got: {error}"
    );

    pool.close().await.expect("close pool");
}

/// Issue #285 follow-up: once the pool has published `FailedPermanent { reason }`,
/// publications resolved through the publisher actor's failure path must surface
/// that published reason too — the same contract the acquisition path already
/// honors (see #297) — instead of a bare reason with no permanent-failure notice.
#[tokio::test(start_paused = true)]
async fn publisher_actor_failure_path_surfaces_the_permanent_failure_reason() {
    let transport = Arc::new(MockTransport::default());
    transport.push_connect_result(Ok(()));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let pool = ClientPool::new(
        config(
            vec![broker("primary", "/", "guest")],
            vec![worker_profile("main", "primary", "jobs", 4)],
        ),
        transport.clone() as Arc<dyn Transport>,
    );

    // Install the publisher while the connection is healthy: the follow-up
    // publish must then be resolved by the actor's failure path, not by
    // publisher acquisition.
    pool.publish_batch(vec![(
        "primary".into(),
        publish_request("m0", Instant::now() + Duration::from_secs(30)),
    )])
    .await
    .expect("publish must succeed on a healthy connection");

    pool.simulate_connection_loss_for_tests(
        "primary",
        TransportError::authentication("credentials rejected by the broker"),
    )
    .await
    .expect("permanent loss reported");

    // The connection actor publishes the failure synchronously, but the
    // coordinator forwards it to the publisher actor in its own loop pass:
    // wait for the published state, then yield a scheduling window so the
    // actor has consumed the event before the follow-up publish (paused
    // time, no timers involved — pure task scheduling).
    for _ in 0..300 {
        tokio::task::yield_now().await;
        if pool
            .connection_states()
            .get("primary")
            .is_some_and(|state| matches!(state, ConnectionState::FailedPermanent { .. }))
        {
            break;
        }
    }
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        pool.publish_batch(vec![(
            "primary".into(),
            publish_request("m1", Instant::now() + Duration::from_secs(30)),
        )]),
    )
    .await
    .expect("publish_batch must fail instead of hanging on a permanently failed actor")
    .expect_err("publish_batch must fail on a permanently failed actor");
    let error = format!("{error}");
    assert!(
        error.contains(
            "publisher connection failed permanently: credentials rejected by the broker"
        ),
        "the published permanent-failure reason must be surfaced, got: {error}"
    );

    pool.close().await.expect("close pool");
}

/// Issue #285: when the admin readiness wait times out, the last typed
/// coordinator error is appended to the fabricated timeout text instead of
/// being discarded, so the caller sees why the channel never became ready.
#[tokio::test(start_paused = true)]
async fn admin_operation_timeout_reports_the_typed_coordinator_error() {
    let transport = Arc::new(MockTransport::default());
    // The connect gate is never released: the actor stays in Connecting, so
    // every admin-channel attempt fails with the typed "connection is not
    // ready" transport error until the readiness deadline elapses.
    let _gate = transport.push_connect_gate();

    let config = Config {
        brokers: vec![broker("primary", "/", "guest")],
        workers: vec![worker_profile("main", "primary", "jobs", 4)],
        topology_mode: TopologyMode::Declare,
        routes: BTreeMap::new(),
        delay: DelayConfig::default(),
        dead_letter: None,
        delivery_limit: None,
        publisher: PublisherConfigSection::default(),
        consumer: ConsumerConfigSection {
            wait_timeout: Duration::from_secs(1),
            max_attempts: None,
        },
        queue_type: QueueKind::Quorum,
        queue_durable: true,
    };

    let pool = ClientPool::new(
        Arc::new(config.validate().expect("valid config")),
        transport,
    );

    let error = pool
        .queue_size("primary", "jobs")
        .await
        .expect_err("the admin operation must time out against a black-holed broker");
    let error = format!("{error}");
    assert!(
        error.contains("did not become ready for the admin operation within"),
        "the fabricated timeout prefix must be preserved, got: {error}"
    );
    assert!(
        error.contains(": connection is not ready"),
        "the typed coordinator error must be appended, got: {error}"
    );

    pool.close().await.expect("close pool");
}

// ---------------------------------------------------------------------------
// Delay bucket queue keep-alive (issue #211): RabbitMQ deletes a queue after
// `x-expires` of idleness, and publishing does not count as use — only
// consumers, redeclares, and `basic.get` do. A bucket queue whose lazy quorum
// TTL expiry outlasts `bucket + queue_expiry_margin` of idleness would be
// deleted with the delayed job inside. The pool therefore passively
// redeclares the current plan's live bucket queues every
// `queue_expiry_margin / 2`; orphaned queues (rotated configuration, older
// fingerprint) are not redeclared by anyone and keep self-cleaning through
// their own `x-expires`.
// ---------------------------------------------------------------------------

/// The keep-alive redeclares the live bucket queue of every known
/// destination on a `margin / 2` schedule, with the declaring arguments of
/// the current plan.
#[tokio::test(start_paused = true)]
async fn keep_alive_passively_redeclares_live_bucket_queues_on_schedule() {
    let transport = Arc::new(MockTransport::default());
    // Margin 2 s → keep-alive period 1 s; one bucket → one live queue.
    let delay = ttl_delay(Duration::from_secs(2));
    let config = config_with_delay(delay.clone(), BTreeMap::new());

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));
    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let plan = TtlBucketPlan::compile(&delay).expect("bucket plan");
    // The retry destination of the "jobs" subscription is (jobs, jobs): the
    // same destination the coordinator hands to the subscription's delayed
    // publisher.
    let live_spec = plan
        .queue_for(&Destination::new("jobs", "jobs"), Duration::from_secs(1))
        .expect("live bucket queue spec");

    wait_for_keep_alive_redeclares(&transport, &live_spec.name, 1).await;
    assert!(
        verify_queue_specs(&transport).contains(&live_spec),
        "the keep-alive must passively redeclare the live bucket queue with \
         the declaring arguments of the current plan, got {:?}",
        verify_queue_specs(&transport)
    );

    let first_tick = verify_queue_specs(&transport)
        .iter()
        .filter(|spec| spec.name == live_spec.name)
        .count();
    wait_for_keep_alive_redeclares(&transport, &live_spec.name, first_tick + 1).await;

    coordinator.close().await.expect("close");
}

/// Configured publish routes (issue #205) are destinations too: their
/// bucket queues hold the delayed jobs publishers enqueue, so the keep-alive
/// must cover them as well.
#[tokio::test(start_paused = true)]
async fn keep_alive_covers_bucket_queues_of_configured_publish_routes() {
    let transport = Arc::new(MockTransport::default());
    let delay = ttl_delay(Duration::from_secs(2));
    let config = config_with_delay(
        delay.clone(),
        BTreeMap::from([(
            "default".to_owned(),
            RouteConfig {
                broker: "primary".to_owned(),
                exchange: "laravel.jobs".to_owned(),
                routing_key: "orders".to_owned(),
            },
        )]),
    );

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));
    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let plan = TtlBucketPlan::compile(&delay).expect("bucket plan");
    let publish_spec = plan
        .queue_for(
            &Destination::new("laravel.jobs", "orders"),
            Duration::from_secs(1),
        )
        .expect("publish destination bucket queue spec");

    wait_for_keep_alive_redeclares(&transport, &publish_spec.name, 1).await;

    coordinator.close().await.expect("close");
}

/// Plugin and auto modes have no bucket queues: the keep-alive must stay
/// idle so those pools issue no extra topology traffic.
#[tokio::test(start_paused = true)]
async fn keep_alive_stays_idle_without_the_ttl_bucket_strategy() {
    for mode in [DelayMode::Plugin, DelayMode::Auto] {
        let transport = Arc::new(MockTransport::default());
        let delay = DelayConfig {
            mode,
            ..ttl_delay(Duration::from_secs(2))
        };
        let config = config_with_delay(delay, BTreeMap::new());

        let coordinator =
            RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));
        wait_for_state(&coordinator, |s| {
            matches!(s, ConnectionState::Ready { generation: 1 })
        })
        .await;

        // Several keep-alive periods' worth of idle time.
        tokio::time::advance(Duration::from_secs(5)).await;
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }

        assert!(
            verify_queue_specs(&transport).is_empty(),
            "no passive queue redeclare may run without the TTL bucket strategy \
             (mode {mode:?}), got {:?}",
            verify_queue_specs(&transport)
        );

        coordinator.close().await.expect("close");
    }
}

/// An orphaned bucket queue — produced by an older fingerprint (a margin or
/// bucket list since rotated away) — is not part of the current plan: the
/// keep-alive must never redeclare it, so its own `x-expires` keeps cleaning
/// it up.
#[tokio::test(start_paused = true)]
async fn keep_alive_never_redeclares_orphaned_bucket_queues() {
    let transport = Arc::new(MockTransport::default());
    let delay = ttl_delay(Duration::from_secs(2));
    let config = config_with_delay(delay.clone(), BTreeMap::new());

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));
    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let destination = Destination::new("jobs", "jobs");
    let orphan_queue = TtlBucketPlan::compile(&DelayConfig {
        queue_expiry_margin: Duration::from_secs(30),
        ..delay.clone()
    })
    .expect("orphan plan")
    .expected_queue_names(&destination)
    .pop()
    .expect("orphan bucket queue name");
    let live_queue = TtlBucketPlan::compile(&delay)
        .expect("current plan")
        .expected_queue_names(&destination)
        .pop()
        .expect("live bucket queue name");
    assert_ne!(orphan_queue, live_queue, "the fingerprint must differ");

    wait_for_keep_alive_redeclares(&transport, &live_queue, 1).await;
    // More keep-alive periods: the orphan must stay untouched throughout.
    tokio::time::advance(Duration::from_secs(3)).await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }

    assert!(
        !verify_queue_specs(&transport)
            .iter()
            .any(|spec| spec.name == orphan_queue),
        "an orphaned bucket queue must never be redeclared, got {:?}",
        verify_queue_specs(&transport)
    );

    coordinator.close().await.expect("close");
}

/// After a connection recovery the keep-alive rides the fresh connection:
/// each tick opens its admin channel on the actor's current generation, so
/// redeclares resume without any timer reset — no bucket queue idles past
/// the margin because of a reconnect.
#[tokio::test(start_paused = true)]
async fn keep_alive_resumes_on_the_recovered_connection() {
    let transport = Arc::new(MockTransport::default());
    let delay = ttl_delay(Duration::from_secs(2));
    let config = config_with_delay(delay.clone(), BTreeMap::new());

    let coordinator =
        RecoveryCoordinator::spawn(&dyn_transport(&transport), coordinator_config(config));
    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 1 })
    })
    .await;

    let live_queue = TtlBucketPlan::compile(&delay)
        .expect("current plan")
        .expected_queue_names(&Destination::new("jobs", "jobs"))
        .pop()
        .expect("live bucket queue name");

    transport.push_connect_result(Ok(()));
    coordinator
        .connection_lost(TransportError::connection("socket reset"))
        .await
        .expect("loss reported");
    wait_for_state(&coordinator, |s| {
        matches!(s, ConnectionState::Ready { generation: 2 })
    })
    .await;

    // No paused time has passed yet: every redeclare recorded from here on
    // belongs to the recovered generation.
    wait_for_keep_alive_redeclares(&transport, &live_queue, 1).await;

    coordinator.close().await.expect("close");
}
