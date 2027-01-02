use std::{fmt::Write as _, sync::Arc, time::Duration};

use bytes::Bytes;
use rabbit_rs_core::{
    config::{Config, DelayConfig, DelayMode, SafetyMode},
    metrics::Metrics,
    publisher::{
        Destination, MessageProperties, PublishErrorKind, PublishOutcome, PublishRequest,
        PublishWaiter, PublisherActor, PublisherConfig, PublisherConnectionEvent, PublisherHandle,
        delay::DelayRouter,
    },
    topology::delay::{DelayStrategy, TtlBucketPlan},
    transport::{
        ExchangeKind, ExchangeSpec, HeaderValue, PublishConfirmation, PublisherChannel, QueueSpec,
        ReturnedMessage, Transport, TransportError,
        mock::{MockTransport, TransportOperation},
        wire_publish_properties,
    },
};
use tokio::time::Instant;

use amq_protocol::types::{AMQPValue, ShortString};

mod common;

mod helper {
    use super::*;

    pub use crate::common::{
        broker, find_publish, publish_requests as publish_operations, wait_for_publish_count,
        wait_for_publish_count_delay,
    };

    pub fn config_safety() -> PublisherConfig {
        PublisherConfig::with_safety(32, Duration::from_secs(5), SafetyMode::Safe)
    }

    pub fn config_recovery(capacity: usize) -> PublisherConfig {
        PublisherConfig::with_safety(capacity, Duration::from_secs(5), SafetyMode::Safe)
    }

    pub fn publisher_config_delay() -> PublisherConfig {
        PublisherConfig::with_safety(32, Duration::from_secs(30), SafetyMode::Safe)
    }

    pub fn request_safety(message_id: &str, payload: &'static [u8]) -> PublishRequest {
        PublishRequest::new(
            Destination::new("jobs", "high"),
            Bytes::from_static(payload),
            MessageProperties::new(message_id),
            Instant::now() + Duration::from_secs(30),
        )
    }

    pub fn request_recovery(message_id: &str, deadline: Instant) -> PublishRequest {
        let mut properties = MessageProperties::new(message_id);
        properties.content_type = Some(Arc::from("application/json"));
        properties.correlation_id = Some(Arc::from("correlation"));
        PublishRequest::new(
            Destination::new("jobs", "high"),
            Bytes::from_static(b"payload"),
            properties,
            deadline,
        )
    }

    pub fn delayed_request(message_id: &str, delay_ms: u64) -> PublishRequest {
        let mut properties = MessageProperties::new(message_id);
        properties.delay_ms = Some(delay_ms);
        PublishRequest::new(
            Destination::new("jobs", "high"),
            Bytes::from_static(b"job"),
            properties,
            Instant::now() + Duration::from_secs(30),
        )
    }

    pub fn immediate_request(message_id: &str) -> PublishRequest {
        PublishRequest::new(
            Destination::new("jobs", "high"),
            Bytes::from_static(b"job"),
            MessageProperties::new(message_id),
            Instant::now() + Duration::from_secs(30),
        )
    }

    pub async fn actor_safety(
        transport: &MockTransport,
        config: PublisherConfig,
    ) -> PublisherHandle {
        let publisher = transport
            .connect(&broker("primary", "/", "guest"))
            .await
            .expect("connection")
            .open_publisher()
            .await
            .expect("publisher");
        PublisherActor::spawn_with_delay_strategy_and_metrics(
            Arc::from(publisher),
            config,
            Metrics::default(),
            None,
        )
    }

    pub async fn new_channel(transport: &MockTransport) -> Arc<dyn PublisherChannel> {
        Arc::from(
            transport
                .connect(&broker("primary", "/", "guest"))
                .await
                .expect("connection")
                .open_publisher()
                .await
                .expect("publisher"),
        )
    }

    pub async fn actor_recovery(transport: &MockTransport, capacity: usize) -> PublisherHandle {
        PublisherActor::spawn_with_delay_strategy_and_metrics(
            new_channel(transport).await,
            config_recovery(capacity),
            Metrics::default(),
            None,
        )
    }

    pub async fn spawn_actor_delay(
        transport: &MockTransport,
        config: PublisherConfig,
        delay_strategy: DelayStrategy,
    ) -> PublisherHandle {
        let publisher = transport
            .connect(&broker("primary", "/", "guest"))
            .await
            .expect("connection")
            .open_publisher()
            .await
            .expect("publisher");
        PublisherActor::spawn_with_delay_strategy_and_metrics(
            Arc::from(publisher),
            config,
            Metrics::default(),
            Some(delay_strategy),
        )
    }

    pub async fn suspend(actor: &PublisherHandle) {
        actor
            .connection_event(PublisherConnectionEvent::Recovering { generation: 1 })
            .await
            .expect("publisher suspended");
    }

    pub fn ttl_config() -> DelayConfig {
        DelayConfig {
            mode: DelayMode::Ttl,
            buckets: vec![
                Duration::from_secs(1),
                Duration::from_secs(5),
                Duration::from_secs(30),
            ],
            max_buckets: 8,
            queue_expiry_margin: Duration::from_mins(1),
            reliable: None,
        }
    }

    pub fn delay_config(mode: DelayMode) -> DelayConfig {
        DelayConfig {
            mode,
            buckets: vec![
                Duration::from_secs(1),
                Duration::from_secs(5),
                Duration::from_secs(30),
            ],
            max_buckets: 8,
            queue_expiry_margin: Duration::from_mins(1),
            reliable: None,
        }
    }
}

use helper::*;

// ---------------------------------------------------------------------------
// TaggedFuture baseline test (Task 11)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn tagged_future_publish_completes() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let actor = actor_safety(&transport, config_safety()).await;

    let waiter = actor
        .try_publish(request_safety("tagged-1", b"payload"))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

// ---------------------------------------------------------------------------
// Publisher safety tests (from publisher_safety.rs)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn publishes_immediately_in_ready_phase() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let actor = actor_safety(&transport, config_safety()).await;

    let waiter = actor
        .try_publish(request_safety("one", b"a"))
        .expect("publish");
    // No time advance needed — publish is immediate.
    wait_for_publish_count(&transport, 1).await;

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn resolves_acks_for_multiple_sequences() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let actor = actor_safety(&transport, config_safety()).await;

    let first = actor
        .try_publish(request_safety("one", b"a"))
        .expect("first");
    let second = actor
        .try_publish(request_safety("two", b"b"))
        .expect("second");

    assert_eq!(
        first.wait().await.expect("first ACK"),
        PublishOutcome::Confirmed {
            message_id: "one".into()
        }
    );
    assert_eq!(
        second.wait().await.expect("second ACK"),
        PublishOutcome::Confirmed {
            message_id: "two".into()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_nack_only_fails_its_target_sequence() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    let actor = actor_safety(&transport, config_safety()).await;

    let first = actor
        .try_publish(request_safety("one", b"a"))
        .expect("first");
    let second = actor
        .try_publish(request_safety("two", b"b"))
        .expect("second");

    assert!(first.wait().await.is_ok());
    assert_eq!(
        second.wait().await.expect_err("targeted NACK").kind(),
        PublishErrorKind::Nack
    );
}

#[tokio::test(start_paused = true)]
async fn mandatory_return_wins_over_the_following_ack() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(Some(ReturnedMessage {
        reply_code: 312,
        reply_text: "NO_ROUTE".to_owned(),
        exchange: "jobs".to_owned(),
        routing_key: "missing".to_owned(),
        payload: Bytes::from_static(b"job"),
    }))));
    let actor = actor_safety(&transport, config_safety()).await;

    let waiter = actor
        .try_publish(request_safety("returned", b"job"))
        .expect("publish");

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Returned { reply, .. }) if reply.code == 312
    ));
}

#[tokio::test(start_paused = true)]
async fn confirmation_timeout_is_typed() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    let actor = actor_safety(
        &transport,
        PublisherConfig::with_safety(32, Duration::from_millis(10), SafetyMode::Safe),
    )
    .await;
    let waiter = actor
        .try_publish(request_safety("slow", b"job"))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;

    tokio::time::advance(Duration::from_millis(10)).await;

    assert_eq!(
        waiter.wait().await.expect_err("timeout").kind(),
        PublishErrorKind::Timeout
    );
}

#[tokio::test(start_paused = true)]
async fn a_full_command_buffer_returns_backpressure() {
    let transport = MockTransport::default();
    let actor = actor_safety(
        &transport,
        PublisherConfig::with_safety(1, Duration::from_secs(5), SafetyMode::Safe),
    )
    .await;

    let _first = actor
        .try_publish(request_safety("one", b"a"))
        .expect("first slot");
    let error = actor
        .try_publish(request_safety("two", b"b"))
        .expect_err("buffer must be full");

    assert_eq!(error.kind(), PublishErrorKind::Backpressure);
}

#[tokio::test(start_paused = true)]
async fn connection_loss_before_confirm_is_replayed() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    let actor = actor_safety(&transport, config_safety()).await;
    let waiter = actor
        .try_publish(request_safety("uncertain", b"job"))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;

    actor.connection_lost().await.expect("loss command");
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let replacement = transport
        .connect(&broker("primary", "/", "guest"))
        .await
        .expect("replacement connection")
        .open_publisher()
        .await
        .expect("replacement channel");
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: Arc::from(replacement),
            topology_restored: true,
        })
        .await
        .expect("recovery");

    assert_eq!(
        waiter.wait().await.expect("replayed outcome"),
        PublishOutcome::Confirmed {
            message_id: "uncertain".into()
        }
    );
}

#[test]
fn republication_preserves_the_message_id() {
    let original = request_safety("stable-id", b"job");

    let retry = original.republish(Instant::now() + Duration::from_secs(30));

    assert_eq!(retry.properties.message_id.as_ref(), "stable-id");
    assert_eq!(retry.payload, original.payload);
}

#[test]
fn publish_request_clone_is_refcount_bump() {
    let request = request_safety("msg-1", b"job");
    let cloned = request.clone();
    assert!(std::ptr::eq(
        request.destination.exchange.as_ref(),
        cloned.destination.exchange.as_ref(),
    ));
    assert!(std::ptr::eq(
        request.destination.routing_key.as_ref(),
        cloned.destination.routing_key.as_ref(),
    ));
    assert!(std::ptr::eq(
        request.properties.message_id.as_ref(),
        cloned.properties.message_id.as_ref(),
    ));
}

#[tokio::test(start_paused = true)]
async fn skips_enable_confirms_when_configured_off() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::NotRequested));
    let publisher = transport
        .connect(&broker("primary", "/", "guest"))
        .await
        .expect("connection")
        .open_publisher()
        .await
        .expect("publisher");
    let config = PublisherConfig::with_safety(32, Duration::from_secs(5), SafetyMode::Unsafe);
    let actor = PublisherActor::spawn_with_delay_strategy_and_metrics(
        Arc::from(publisher),
        config,
        Metrics::default(),
        None,
    );

    let waiter = actor
        .try_publish(request_safety("one", b"a"))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;
    let _ = waiter.wait().await;

    let operations = transport.operations();
    assert!(
        !operations
            .iter()
            .any(|op| matches!(op, TransportOperation::EnableConfirms)),
        "enable_confirms must not be called in Unsafe mode"
    );
}

#[tokio::test(start_paused = true)]
async fn calls_enable_confirms_when_configured_on() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let publisher = transport
        .connect(&broker("primary", "/", "guest"))
        .await
        .expect("connection")
        .open_publisher()
        .await
        .expect("publisher");
    let config = PublisherConfig::with_safety(32, Duration::from_secs(5), SafetyMode::Safe);
    let actor = PublisherActor::spawn_with_delay_strategy_and_metrics(
        Arc::from(publisher),
        config,
        Metrics::default(),
        None,
    );

    let waiter = actor
        .try_publish(request_safety("one", b"a"))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;
    let _ = waiter.wait().await;

    let operations = transport.operations();
    assert!(
        operations
            .iter()
            .any(|op| matches!(op, TransportOperation::EnableConfirms)),
        "enable_confirms must be called when confirms=true"
    );
}

#[tokio::test(start_paused = true)]
async fn publishes_with_mandatory_true_when_configured_on() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let publisher = transport
        .connect(&broker("primary", "/", "guest"))
        .await
        .expect("connection")
        .open_publisher()
        .await
        .expect("publisher");
    let config = PublisherConfig::with_safety(32, Duration::from_secs(5), SafetyMode::Safe);
    let actor = PublisherActor::spawn_with_delay_strategy_and_metrics(
        Arc::from(publisher),
        config,
        Metrics::default(),
        None,
    );

    let waiter = actor
        .try_publish(request_safety("one", b"a"))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;
    let _ = waiter.wait().await;

    let operations = transport.operations();
    let publish = operations
        .iter()
        .find(|op| matches!(op, TransportOperation::Publish(_)))
        .expect("a publish operation");
    let TransportOperation::Publish(req) = publish else {
        panic!("expected a Publish operation");
    };
    assert!(
        req.mandatory,
        "publish must have mandatory=true when config.mandatory=true"
    );
}

#[tokio::test(start_paused = true)]
async fn confirm_timeout_from_config_is_applied() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    let publisher = transport
        .connect(&broker("primary", "/", "guest"))
        .await
        .expect("connection")
        .open_publisher()
        .await
        .expect("publisher");
    let config = PublisherConfig::with_safety(32, Duration::from_secs(5), SafetyMode::Safe);
    let actor = PublisherActor::spawn_with_delay_strategy_and_metrics(
        Arc::from(publisher),
        config,
        Metrics::default(),
        None,
    );

    let waiter = actor
        .try_publish(request_safety("slow", b"job"))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;

    tokio::time::advance(Duration::from_secs(5)).await;

    assert_eq!(
        waiter.wait().await.expect_err("timeout").kind(),
        PublishErrorKind::Timeout
    );
}

// ---------------------------------------------------------------------------
// Publisher pipeline tests (now_or_never sequential sending)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn pipeline_publishes_before_confirmation() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    transport.push_pending_confirmation();
    transport.push_pending_confirmation();

    let actor = actor_safety(&transport, config_safety()).await;

    let _w1 = actor
        .try_publish(request_safety("msg0", b"payload"))
        .expect("publish0");
    let _w2 = actor
        .try_publish(request_safety("msg1", b"payload"))
        .expect("publish1");
    let _w3 = actor
        .try_publish(request_safety("msg2", b"payload"))
        .expect("publish2");

    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    let publishes = publish_operations(&transport);
    assert_eq!(
        publishes.len(),
        3,
        "all 3 publishes should be sent before any confirmation"
    );
}

#[tokio::test(start_paused = true)]
async fn pipeline_recoverable_error_sorts_replay_by_sequence() {
    let transport = MockTransport::default();
    // First publish: succeeds, pending confirmation → stays in ledger.
    transport.push_pending_confirmation();
    // Second publish: recoverable error → triggers suspend.
    transport.push_confirmation(Err(TransportError::connection("connection lost")));
    // Recovery replays both messages; provide confirmations for the replays.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let actor = actor_safety(&transport, config_safety()).await;

    let w1 = actor
        .try_publish(request_safety("msg1", b"p1"))
        .expect("publish1");
    let w2 = actor
        .try_publish(request_safety("msg2", b"p2"))
        .expect("publish2");

    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    // After the recoverable error, the actor should be suspended.
    // Recover with a new channel.
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("recovery");

    // Both messages should be confirmed after recovery.
    assert_eq!(
        w1.wait().await.expect("msg1 confirmed"),
        PublishOutcome::Confirmed {
            message_id: "msg1".into()
        }
    );
    assert_eq!(
        w2.wait().await.expect("msg2 confirmed"),
        PublishOutcome::Confirmed {
            message_id: "msg2".into()
        }
    );

    // Verify replay order: the first two publishes are the originals (seq 1, seq 2).
    // The next two are the replays after recovery. They must be in the same order.
    let publishes = publish_operations(&transport);
    assert_eq!(publishes.len(), 4, "2 original + 2 replay publishes");
    assert_eq!(
        publishes[2].properties.message_id.as_deref(),
        Some("msg1"),
        "replay must preserve sequence order: msg1 first"
    );
    assert_eq!(
        publishes[3].properties.message_id.as_deref(),
        Some("msg2"),
        "replay must preserve sequence order: msg2 second"
    );
}

#[tokio::test(start_paused = true)]
async fn pipeline_slow_path_completes_via_publish_in_flight() {
    let transport = MockTransport::default();
    // Gate the first publish so now_or_never() returns None → slow path.
    let gate = transport.push_publish_gate();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let actor = actor_safety(&transport, config_safety()).await;

    let waiter = actor
        .try_publish(request_safety("slow-msg", b"payload"))
        .expect("publish");

    // Let the actor poll. The publish future is pending (gate not released).
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    // The publish was recorded (inside publish() after the gate), but the
    // future hasn't completed yet — the waiter should not be resolved.
    // Actually, the gate blocks before recording, so the publish op
    // should NOT be recorded yet.
    assert!(
        publish_operations(&transport).is_empty(),
        "gated publish must not be recorded until released"
    );

    // Release the gate so the slow-path future completes.
    assert!(gate.release(), "gate released");
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    // Now the publish should be recorded and confirmed.
    assert_eq!(
        publish_operations(&transport).len(),
        1,
        "gated publish completed"
    );
    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

// ---------------------------------------------------------------------------
// Publisher recovery tests (from publisher_recovery.rs)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn publication_accepted_during_recovery_is_sent_after_ready() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    suspend(&actor).await;
    let waiter = actor
        .try_publish(request_recovery(
            "during-outage",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("accepted while suspended");
    tokio::task::yield_now().await;
    assert_eq!(publish_operations(&transport).len(), 0);

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("publisher resumed");

    assert_eq!(
        waiter.wait().await.expect("confirmed after recovery"),
        PublishOutcome::Confirmed {
            message_id: "during-outage".into()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn ready_with_the_same_generation_as_recovering_resumes_publication() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    suspend(&actor).await;
    let waiter = actor
        .try_publish(request_recovery(
            "same-generation",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("accepted while suspended");

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 1,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("same generation resumes the publisher");

    assert_eq!(
        waiter.wait().await.expect("confirmed after recovery"),
        PublishOutcome::Confirmed {
            message_id: "same-generation".into()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_publish_is_replayed_identically_with_the_same_message_id() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    let actor = actor_recovery(&transport, 8).await;
    let waiter = actor
        .try_publish(request_recovery(
            "stable-id",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("initial publish");
    wait_for_publish_count(&transport, 1).await;

    suspend(&actor).await;
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("publisher resumed");
    wait_for_publish_count(&transport, 2).await;

    let attempts = publish_operations(&transport);
    assert_eq!(attempts[0], attempts[1]);
    assert_eq!(
        waiter.wait().await.expect("replayed ACK"),
        PublishOutcome::Confirmed {
            message_id: "stable-id".into()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_publish_is_retained_across_connection_loss() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    let actor = PublisherActor::spawn_with_delay_strategy_and_metrics(
        new_channel(&transport).await,
        PublisherConfig::with_safety(8, Duration::from_secs(5), SafetyMode::Safe),
        Metrics::default(),
        None,
    );
    let waiter = actor
        .try_publish(request_recovery(
            "pending",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;

    suspend(&actor).await;
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("resume");

    assert!(waiter.wait().await.is_ok());
    assert_eq!(publish_operations(&transport).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn mid_batch_connection_loss_replays_unconfirmed_publications_identically() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_pending_confirmation();
    transport.push_pending_confirmation();
    let actor = actor_recovery(&transport, 8).await;

    let deadline = Instant::now() + Duration::from_secs(30);
    let first = actor
        .try_publish(request_recovery("first", deadline))
        .expect("publish first");
    let second = actor
        .try_publish(request_recovery("second", deadline))
        .expect("publish second");
    let third = actor
        .try_publish(request_recovery("third", deadline))
        .expect("publish third");
    wait_for_publish_count(&transport, 3).await;

    assert_eq!(
        first.wait().await.expect("confirmed before the loss"),
        PublishOutcome::Confirmed {
            message_id: "first".into()
        }
    );

    // Connection lost while the second and third confirmations are pending.
    suspend(&actor).await;
    // The replays park on never-resolving confirmations so the original
    // deadline can be observed by advancing paused time.
    transport.push_pending_confirmation();
    transport.push_pending_confirmation();
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("publisher resumed");
    wait_for_publish_count(&transport, 5).await;

    let attempts = publish_operations(&transport);
    assert_eq!(attempts[3], attempts[1], "second replayed identically");
    assert_eq!(attempts[4], attempts[2], "third replayed identically");
    assert_eq!(attempts[3].properties.message_id.as_deref(), Some("second"));
    assert_eq!(attempts[4].properties.message_id.as_deref(), Some("third"));

    // The replay keeps the ORIGINAL deadline: with no confirmation scripted,
    // advancing paused time past the original 30 s deadline fails the
    // waiters with Timeout instead of waiting on a fresh confirm window.
    tokio::time::advance(Duration::from_secs(31)).await;
    assert_eq!(
        second.wait().await.expect_err("original deadline").kind(),
        PublishErrorKind::Timeout
    );
    assert_eq!(
        third.wait().await.expect_err("original deadline").kind(),
        PublishErrorKind::Timeout
    );
    assert_eq!(
        publish_operations(&transport).len(),
        5,
        "deadline expiry must not trigger further republication"
    );
}

#[tokio::test(start_paused = true)]
async fn late_confirm_from_old_generation_cannot_resolve_the_waiter() {
    let transport = MockTransport::default();
    let old_confirm = transport.push_controlled_confirmation();
    let actor = actor_recovery(&transport, 8).await;
    let waiter = actor
        .try_publish(request_recovery(
            "generation-safe",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;

    suspend(&actor).await;
    assert!(!old_confirm.resolve(Ok(PublishConfirmation::Ack(None))));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("resume");

    assert_eq!(
        waiter.wait().await.expect("new generation ACK"),
        PublishOutcome::Confirmed {
            message_id: "generation-safe".into()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn nack_remains_terminal_after_replay() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    let actor = actor_recovery(&transport, 8).await;
    let waiter = actor
        .try_publish(request_recovery(
            "nacked",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;
    suspend(&actor).await;

    transport.push_confirmation(Ok(PublishConfirmation::Nack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("resume");

    assert_eq!(
        waiter.wait().await.expect_err("NACK is terminal").kind(),
        PublishErrorKind::Nack
    );
}

#[tokio::test(start_paused = true)]
async fn topology_and_confirms_must_be_ready_before_replay() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    suspend(&actor).await;
    let _waiter = actor
        .try_publish(request_recovery(
            "gated",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("queued");
    let replacement = new_channel(&transport).await;

    assert!(
        actor
            .connection_event(PublisherConnectionEvent::Ready {
                generation: 2,
                channel: replacement.clone(),
                topology_restored: false,
            })
            .await
            .is_err()
    );
    assert_eq!(publish_operations(&transport).len(), 0);

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: replacement,
            topology_restored: true,
        })
        .await
        .expect("topology restored");
    wait_for_publish_count(&transport, 1).await;

    let operations = transport.operations();
    let confirms = operations
        .iter()
        .rposition(|operation| matches!(operation, TransportOperation::EnableConfirms))
        .expect("confirm.select");
    let publish = operations
        .iter()
        .position(|operation| matches!(operation, TransportOperation::Publish(_)))
        .expect("publish");
    assert!(confirms < publish);
}

#[tokio::test(start_paused = true)]
async fn repeated_loss_does_not_duplicate_the_replay_entry() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    let actor = actor_recovery(&transport, 8).await;
    let waiter = actor
        .try_publish(request_recovery(
            "once",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish");
    wait_for_publish_count(&transport, 1).await;
    suspend(&actor).await;
    suspend(&actor).await;

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("resume");
    assert!(waiter.wait().await.is_ok());
    assert_eq!(publish_operations(&transport).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn retained_entries_keep_global_capacity_while_mpsc_is_drained() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 1).await;
    suspend(&actor).await;
    let _first = actor
        .try_publish(request_recovery(
            "retained",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("capacity slot");
    tokio::task::yield_now().await;

    let error = actor
        .try_publish(request_recovery(
            "overflow",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect_err("global capacity exhausted");

    assert_eq!(error.kind(), PublishErrorKind::Backpressure);
}

#[tokio::test(start_paused = true)]
async fn replay_expiry_during_outage_is_retried_once_then_fails() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    suspend(&actor).await;
    let waiter = actor
        .try_publish(request_recovery(
            "expired",
            Instant::now() + Duration::from_millis(10),
        ))
        .expect("queued");
    tokio::task::yield_now().await;

    // First expiry re-arms the publication once with a fresh 10 ms window.
    tokio::time::advance(Duration::from_millis(10)).await;
    tokio::task::yield_now().await;
    // Second expiry exhausts the single retry: terminal Timeout.
    tokio::time::advance(Duration::from_millis(10)).await;
    assert_eq!(
        waiter.wait().await.expect_err("retry exhausted").kind(),
        PublishErrorKind::Timeout
    );

    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("resume after expiry");
    assert!(
        publish_operations(&transport).is_empty(),
        "expiry must never reach the wire"
    );
    assert_eq!(actor.metrics_snapshot().publication_retries_total, 1);
}

#[tokio::test(start_paused = true)]
async fn replay_expiry_during_outage_is_retried_once_and_confirmed_after_ready() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    suspend(&actor).await;
    let waiter = actor
        .try_publish(request_recovery(
            "idle-publish",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("queued");
    tokio::task::yield_now().await;

    // Recovery outage outlasts the original deadline: expiry re-arms once.
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::task::yield_now().await;

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("publisher resumed");

    assert_eq!(
        waiter.wait().await.expect("confirmed after retry"),
        PublishOutcome::Confirmed {
            message_id: "idle-publish".into()
        }
    );
    let attempts = publish_operations(&transport);
    assert_eq!(
        attempts.len(),
        1,
        "re-arm parks in replay, no early republish"
    );
    assert_eq!(
        attempts[0].properties.message_id.as_deref(),
        Some("idle-publish")
    );
}

#[tokio::test(start_paused = true)]
async fn permanent_recovery_failure_is_terminal() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    suspend(&actor).await;
    let waiter = actor
        .try_publish(request_recovery(
            "denied",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("queued");
    tokio::task::yield_now().await;

    actor
        .connection_event(PublisherConnectionEvent::FailedPermanent {
            generation: 2,
            error: TransportError::authentication("access refused"),
        })
        .await
        .expect("permanent failure handled");

    assert_eq!(
        waiter.wait().await.expect_err("terminal error").kind(),
        PublishErrorKind::Transport
    );
}

#[tokio::test(start_paused = true)]
async fn ready_with_same_generation_as_recovering_resumes() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    actor
        .connection_event(PublisherConnectionEvent::Recovering { generation: 3 })
        .await
        .expect("publisher suspended");
    let waiter = actor
        .try_publish(request_recovery(
            "same-gen",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("accepted while suspended");
    tokio::task::yield_now().await;
    assert_eq!(publish_operations(&transport).len(), 0);

    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    actor
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 3,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("publisher resumed with same generation");

    assert_eq!(
        waiter.wait().await.expect("confirmed after recovery"),
        PublishOutcome::Confirmed {
            message_id: "same-gen".into()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn explicit_close_wakes_retained_waiters() {
    let transport = MockTransport::default();
    let actor = actor_recovery(&transport, 8).await;
    suspend(&actor).await;
    let waiter = actor
        .try_publish(request_recovery(
            "closing",
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("queued");
    tokio::task::yield_now().await;

    actor.close().await.expect("close");

    assert_eq!(
        waiter.wait().await.expect_err("closed").kind(),
        PublishErrorKind::Closed
    );
}

#[tokio::test(start_paused = true)]
async fn close_resolves_within_deadline_with_pending_confirmations() {
    let transport = MockTransport::default();
    transport.push_pending_confirmation();
    transport.push_pending_confirmation();
    // Gate the channel close so it would hang indefinitely without a deadline.
    let _close_gate = transport.push_close_channel_gate();

    let actor = actor_safety(&transport, config_safety()).await;
    let _w1 = actor
        .try_publish(request_safety("msg1", b"p1"))
        .expect("publish1");
    let _w2 = actor
        .try_publish(request_safety("msg2", b"p2"))
        .expect("publish2");

    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(1)).await;
    tokio::task::yield_now().await;

    let close_result = tokio::time::timeout(Duration::from_secs(10), actor.close()).await;
    assert!(
        close_result.is_ok(),
        "close should complete within deadline"
    );
}

// ---------------------------------------------------------------------------
// Terminating close quiesce (issue #194): close() must attempt pending
// publications within a bounded deadline instead of dropping them.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn close_drains_a_pending_publication_within_the_quiesce_window() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    // Park the publication inside the transport: handed off, never attempted.
    let gate = transport.push_publish_gate();
    let actor = actor_safety(&transport, config_safety()).await;
    let waiter = actor
        .try_publish(request_safety("quiesce", b"payload"))
        .expect("publish");
    gate.wait_entered().await;
    assert!(
        publish_operations(&transport).is_empty(),
        "the gated publication must not be on the wire before close"
    );

    let closer = {
        let actor = actor.clone();
        tokio::spawn(async move { actor.close().await })
    };
    tokio::task::yield_now().await;
    // The close quiesce window (the confirm timeout) is open: a publication
    // that becomes attemptable inside it must still reach the wire.
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(gate.release(), "the parked publication must be released");

    tokio::time::timeout(Duration::from_secs(10), closer)
        .await
        .expect("close join must not hang")
        .expect("close task must not panic")
        .expect("close must succeed");
    wait_for_publish_count(&transport, 1).await;
    assert_eq!(
        find_publish(&transport).properties.message_id.as_deref(),
        Some("quiesce"),
        "close must attempt the pending publication on the wire"
    );
    assert!(
        matches!(waiter.wait().await, Ok(PublishOutcome::Confirmed { .. })),
        "a publication attempted during the close quiesce must resolve confirmed, not dropped"
    );
}

#[tokio::test(start_paused = true)]
async fn close_with_a_wedged_transport_drops_loudly_at_the_quiesce_deadline() {
    let transport = MockTransport::default();
    // Never released: the transport can never complete the attempt, so the
    // quiesce deadline (the confirm timeout, 5s here) must end close().
    let gate = transport.push_publish_gate();
    let actor = actor_safety(&transport, config_safety()).await;
    let waiter = actor
        .try_publish(request_safety("wedged", b"payload"))
        .expect("publish");
    gate.wait_entered().await;

    let closer = {
        let actor = actor.clone();
        tokio::spawn(async move { actor.close().await })
    };
    tokio::task::yield_now().await;
    for _ in 0..8 {
        tokio::time::advance(Duration::from_secs(1)).await;
        if closer.is_finished() {
            break;
        }
    }
    assert!(
        closer.is_finished(),
        "close must stay bounded by the quiesce deadline, not hang"
    );
    tokio::time::timeout(Duration::from_secs(1), closer)
        .await
        .expect("close join must not hang")
        .expect("close task must not panic")
        .expect("close must succeed");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), waiter.wait())
            .await
            .expect("the waiter must resolve once close completes")
            .expect_err("an unattemptable publication must fail loudly")
            .kind(),
        PublishErrorKind::Closed
    );
}

// ---------------------------------------------------------------------------
// Bounded wire-write phase: the pre-confirm transport publish future is
// bounded by min(request deadline, confirm timeout) like every other phase —
// a transport publish that never resolves must not hold the permit, the byte
// reservation, and the waiter forever.
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn wire_write_parked_past_the_request_deadline_fails_terminally_on_it() {
    let transport = MockTransport::default();
    // The wire-write never completes on its own: the transport publish
    // parks in its gate past the request deadline.
    let gate = transport.push_publish_gate();

    let mut config = config_safety();
    // Exactly one "payload" (7 bytes) fits the budget: a second publish of
    // the same size can only be accepted once the parked one released its
    // byte reservation.
    config.max_buffered_bytes = 7;
    let actor = actor_safety(&transport, config).await;

    let started = Instant::now();
    let deadline = started + Duration::from_secs(1);
    let request = PublishRequest::new(
        Destination::new("jobs", "high"),
        Bytes::from_static(b"payload"),
        MessageProperties::new("wedged"),
        deadline,
    );
    let waiter = actor.try_publish(request).expect("publish");
    gate.wait_entered().await;
    assert!(
        publish_operations(&transport).is_empty(),
        "the gated wire-write must not reach the transport while parked"
    );

    // Advance exactly to the request deadline. The wire-write bound is
    // min(request deadline, now + confirm timeout) — the deadline (1s)
    // elapses before the confirm timeout (5s), so the waiter must resolve
    // terminally right here.
    tokio::time::advance(Duration::from_secs(1)).await;

    let error = tokio::time::timeout(Duration::from_secs(10), waiter.wait())
        .await
        .expect("the waiter must resolve terminally once the request deadline passes")
        .expect_err("a wire-write parked past its deadline must fail, not confirm");
    assert_eq!(error.kind(), PublishErrorKind::Timeout);
    assert_eq!(
        started.elapsed(),
        Duration::from_secs(1),
        "the waiter must resolve exactly on the request deadline"
    );
    assert_eq!(
        actor.available_permits(),
        32,
        "the capacity permit must be released with the terminal outcome"
    );

    // The terminal outcome releases the byte reservation too: the same
    // payload size is accepted again, and the publisher stays alive.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let second = actor
        .try_publish(request_safety("after", b"payload"))
        .expect("the byte reservation must be released with the terminal outcome");
    assert!(
        matches!(second.wait().await, Ok(PublishOutcome::Confirmed { .. })),
        "the publisher must stay alive after a timed-out wire-write"
    );
    wait_for_publish_count(&transport, 1).await;
}

#[tokio::test(start_paused = true)]
async fn publish_commands_queued_behind_close_release_their_byte_reservation_on_exit() {
    let transport = MockTransport::default();
    // The publish gate parks the actor on the in-flight future so nothing is
    // consumed from the command channel while it is being filled.
    let gate = transport.push_publish_gate();
    let actor = actor_safety(&transport, config_safety()).await;

    let parked = actor
        .try_publish(request_safety("parked", b"payload"))
        .expect("parked publish");
    gate.wait_entered().await;

    // Enqueue Close, then a publish command behind it. One yield lets the
    // spawned closer complete its send while the actor is parked on the
    // gated write, so the command channel holds [Close, publish] — the
    // publish command is still inside the mpsc when the actor exits.
    let closer = {
        let actor = actor.clone();
        tokio::spawn(async move { actor.close().await })
    };
    tokio::task::yield_now().await;
    let queued = actor
        .try_publish(request_safety("queued", b"payload"))
        .expect("queued behind close");
    assert_eq!(actor.buffered_bytes(), 14, "two payloads are reserved");

    // The parked publication is attempted and confirmed inside the quiesce
    // window; close then exits with the queued command still in its channel.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    assert!(gate.release(), "gate released");
    tokio::time::timeout(Duration::from_secs(10), closer)
        .await
        .expect("close join must not hang")
        .expect("close task must not panic")
        .expect("close must succeed");
    assert!(
        matches!(parked.wait().await, Ok(PublishOutcome::Confirmed { .. })),
        "the parked publication must confirm within the quiesce window"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), queued.wait())
            .await
            .expect("the queued waiter must resolve once close completes")
            .expect_err("a queued-but-never-consumed publication must fail loudly")
            .kind(),
        PublishErrorKind::Closed
    );

    // The queued command's byte reservation must be released when the actor
    // exits with the command still in its channel.
    assert_eq!(
        actor.buffered_bytes(),
        0,
        "a publish command queued at actor exit must not leak its byte reservation"
    );
}

// ---------------------------------------------------------------------------
// Publisher delay tests (from publisher_delay.rs)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn plugin_mode_publishes_on_delayed_exchange_with_x_delay_header() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let strategy = DelayStrategy::Plugin;
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    let waiter = actor
        .try_publish(delayed_request("delayed-job", 5_000))
        .expect("publish");

    wait_for_publish_count_delay(&transport, 1).await;

    let request = find_publish(&transport);

    assert_ne!(
        request.exchange.as_ref(),
        "jobs",
        "plugin mode must publish on a delayed exchange, not the original"
    );
    assert!(
        request.exchange.ends_with(".delayed"),
        "exchange name should be the delayed variant, got: {}",
        request.exchange
    );
    assert_eq!(request.routing_key.as_ref(), "high");
    assert_eq!(
        request.properties.delay_ms,
        Some(5_000),
        "x-delay header must be set"
    );

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

/// The delayed-message plugin defers routing and cannot honour the mandatory
/// flag: every mandatory publish carrying an `x-delay` header is returned as
/// unroutable. Safe mode keeps publisher confirms for delayed publishes but
/// must never set the mandatory flag at the wire level (issue #97).
#[tokio::test(start_paused = true)]
async fn safe_mode_publishes_delayed_messages_without_mandatory() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let actor =
        spawn_actor_delay(&transport, publisher_config_delay(), DelayStrategy::Plugin).await;

    let waiter = actor
        .try_publish(delayed_request("delayed-job", 5_000))
        .expect("publish");

    wait_for_publish_count_delay(&transport, 1).await;

    let request = find_publish(&transport);
    assert!(
        !request.mandatory,
        "a plugin-mode delayed publish must not be mandatory at the wire level"
    );
    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn safe_mode_publishes_normal_messages_with_mandatory() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let actor =
        spawn_actor_delay(&transport, publisher_config_delay(), DelayStrategy::Plugin).await;

    let waiter = actor
        .try_publish(immediate_request("immediate-job"))
        .expect("publish");

    wait_for_publish_count_delay(&transport, 1).await;

    let request = find_publish(&transport);
    assert!(
        request.mandatory,
        "a normal publish must keep mandatory=true in safe mode"
    );
    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn ttl_mode_publishes_on_ttl_queue_with_dead_letter_to_original() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_operation_result(Ok(()));
    let plan = TtlBucketPlan::compile(&ttl_config()).expect("TTL plan");
    let strategy = DelayStrategy::TtlBuckets(plan);
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    let waiter = actor
        .try_publish(delayed_request("ttl-job", 5_000))
        .expect("publish");

    wait_for_publish_count_delay(&transport, 1).await;

    let operations = transport.operations();

    let queue_declared = operations.iter().any(|op| {
        matches!(
            op,
            TransportOperation::DeclareQueue(QueueSpec {
                dead_letter_exchange: Some(dlx),
                message_ttl: Some(ttl),
                ..
            }) if dlx == "jobs" && *ttl == Duration::from_secs(5)
        )
    });
    assert!(
        queue_declared,
        "TTL mode must lazily declare a queue with x-message-ttl and dead-letter-exchange"
    );

    let request = find_publish(&transport);

    assert_eq!(
        request.exchange.as_ref(),
        "",
        "TTL mode must publish on the default exchange"
    );
    assert!(
        request.routing_key.starts_with("rabbit-rs.delay."),
        "TTL mode must publish to a stable delay queue, got: {}",
        request.routing_key
    );
    assert_eq!(
        request.properties.delay_ms, None,
        "TTL mode must not set x-delay header"
    );

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn zero_delay_does_not_change_routing() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let strategy = DelayStrategy::Plugin;
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    let waiter = actor
        .try_publish(immediate_request("immediate-job"))
        .expect("publish");

    wait_for_publish_count_delay(&transport, 1).await;

    let request = find_publish(&transport);

    assert_eq!(
        request.exchange.as_ref(),
        "jobs",
        "zero delay must publish on the original exchange"
    );
    assert_eq!(request.routing_key.as_ref(), "high");
    assert_eq!(
        request.properties.delay_ms, None,
        "zero delay must not set x-delay header"
    );

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn ttl_mode_refuses_a_delay_beyond_the_largest_bucket_before_any_transport_operation() {
    let transport = MockTransport::default();
    let plan = TtlBucketPlan::compile(&ttl_config()).expect("TTL plan");
    let strategy = DelayStrategy::TtlBuckets(plan);
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    let waiter = actor
        .try_publish(delayed_request("too-late", 60_000))
        .expect("publish accepted by the handle");

    for _ in 0..200 {
        tokio::time::advance(Duration::from_millis(2)).await;
        tokio::task::yield_now().await;
    }

    assert!(
        publish_operations(&transport).is_empty(),
        "an oversized delay must never be published immediately to the original exchange"
    );
    assert!(
        !transport.operations().iter().any(|op| matches!(
            op,
            TransportOperation::DeclareQueue(_) | TransportOperation::DeclareExchange(_)
        )),
        "an oversized delay must be refused before any topology operation"
    );

    let error = waiter
        .wait()
        .await
        .expect_err("the oversized delay must be refused with a typed error");
    assert_eq!(
        error.kind(),
        PublishErrorKind::InvalidRequest,
        "got: {error}"
    );
    assert!(
        error.to_string().contains("30000 ms"),
        "the error must name the largest configured bucket, got: {error}"
    );
}

#[tokio::test(start_paused = true)]
async fn plugin_mode_accepts_very_large_delays() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let strategy = DelayStrategy::Plugin;
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    let waiter = actor
        .try_publish(delayed_request("long-delayed-job", 3_600_000))
        .expect("publish");

    wait_for_publish_count_delay(&transport, 1).await;

    let request = find_publish(&transport);

    assert!(
        request.exchange.ends_with(".delayed"),
        "plugin mode must publish on the delayed exchange, got: {}",
        request.exchange
    );
    assert_eq!(request.properties.delay_ms, Some(3_600_000));

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn delayed_topology_configuration_error_keeps_its_transport_cause() {
    let transport = MockTransport::default();
    let actor =
        spawn_actor_delay(&transport, publisher_config_delay(), DelayStrategy::Plugin).await;
    transport.push_operation_result(Err(rabbit_rs_core::transport::TransportError::config(
        "exchange.name: invalid",
    )));
    let error = actor
        .try_publish(delayed_request("delayed", 5_000))
        .expect("admitted")
        .wait()
        .await
        .expect_err("topology fails");
    let source = error
        .transport_source()
        .expect("transport classification survives");
    assert_eq!(
        source.kind(),
        rabbit_rs_core::transport::TransportErrorKind::Configuration
    );
}

#[tokio::test(start_paused = true)]
async fn plugin_mode_topology_includes_delayed_exchange_declaration() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let strategy = DelayStrategy::Plugin;
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    let _waiter = actor
        .try_publish(delayed_request("delayed-job", 5_000))
        .expect("publish");

    wait_for_publish_count_delay(&transport, 1).await;

    let operations = transport.operations();
    let has_delayed_exchange = operations.iter().any(|op| {
        matches!(
            op,
            TransportOperation::DeclareExchange(ExchangeSpec {
                kind: ExchangeKind::Delayed(_),
                ..
            })
        )
    });
    assert!(
        has_delayed_exchange,
        "plugin mode must declare a delayed exchange"
    );
}

#[tokio::test(start_paused = true)]
async fn ttl_mode_declares_delay_queue_lazily_on_first_delayed_publish() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_operation_result(Ok(()));
    transport.push_operation_result(Ok(()));
    let plan = TtlBucketPlan::compile(&ttl_config()).expect("TTL plan");
    let strategy = DelayStrategy::TtlBuckets(plan);
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    let _first = actor
        .try_publish(delayed_request("first", 5_000))
        .expect("first publish");
    wait_for_publish_count_delay(&transport, 1).await;

    let _second = actor
        .try_publish(delayed_request("second", 5_000))
        .expect("second publish");
    wait_for_publish_count_delay(&transport, 2).await;

    let declare_count = transport
        .operations()
        .iter()
        .filter(|op| matches!(op, TransportOperation::DeclareQueue(_)))
        .count();
    assert_eq!(
        declare_count, 1,
        "TTL queue must be declared lazily and only once per bucket"
    );
}

#[tokio::test(start_paused = true)]
async fn a_deadline_expired_during_a_gated_delay_declare_fails_timeout() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_operation_result(Ok(()));
    transport.push_operation_result(Ok(()));
    let plan = TtlBucketPlan::compile(&ttl_config()).expect("TTL plan");
    let strategy = DelayStrategy::TtlBuckets(plan);
    let actor = spawn_actor_delay(&transport, publisher_config_delay(), strategy).await;

    // The first publication's lazy TTL bucket declaration parks on a gate:
    // real (paused) time passes and the second publication's deadline
    // lapses while the drain is suspended. It must fail Timeout and never
    // reach the wire — whichever way the drain batches its clock reads.
    let gate = transport.push_declare_queue_gate();

    let first = actor
        .try_publish(delayed_request("first", 5_000))
        .expect("first accepted");
    let second = actor
        .try_publish(request_recovery(
            "second",
            Instant::now() + Duration::from_millis(100),
        ))
        .expect("second accepted");

    gate.wait_entered().await;
    tokio::time::advance(Duration::from_millis(200)).await;
    assert!(gate.release());

    assert!(
        matches!(first.wait().await, Ok(PublishOutcome::Confirmed { .. })),
        "first publication must confirm once its declare unblocks"
    );
    assert_eq!(
        second
            .wait()
            .await
            .expect_err("second deadline expired during the drain")
            .kind(),
        PublishErrorKind::Timeout
    );

    let publish_count = transport
        .operations()
        .iter()
        .filter(|op| matches!(op, TransportOperation::Publish(_)))
        .count();
    assert_eq!(
        publish_count, 1,
        "the expired publication must never be attempted"
    );
}

#[test]
fn delay_config_is_validated_and_deserialized_from_config() {
    let json = serde_json::json!({
        "brokers": [{
            "name": "default",
            "hosts": [{"host": "rabbit.local", "port": 5672}],
            "vhost": "/",
            "credentials": {"username": "guest", "password": "secret"},
            "tls": {"enabled": false},
            "heartbeat": 30
        }],
        "workers": [{
            "name": "main",
            "subscriptions": [{
                "name": "default",
                "broker": "default",
                "queue": "jobs",
                "weight": 1,
                "prefetch": 16
            }],
            "scheduler": {
                "strategy": "weighted_fair",
                "max_in_flight": 64
            }
        }],
        "topology_mode": "declare",
        "delay": {
            "mode": "ttl",
            "buckets": [1, 5, 30],
            "max_buckets": 8,
            "queue_expiry_margin": 60
        }
    });

    let config: Config = serde_json::from_value(json).expect("valid config with delay section");
    let validated = config.validate().expect("valid configuration");

    let delay = validated.delay();
    assert_eq!(delay.mode, DelayMode::Ttl);
    assert_eq!(
        delay.buckets,
        vec![
            Duration::from_secs(1),
            Duration::from_secs(5),
            Duration::from_secs(30)
        ]
    );
    assert_eq!(delay.max_buckets, 8);
    assert_eq!(delay.queue_expiry_margin, Duration::from_mins(1));
}

#[test]
fn delay_config_rejects_empty_buckets() {
    let json = serde_json::json!({
        "brokers": [{
            "name": "default",
            "hosts": [{"host": "rabbit.local", "port": 5672}],
            "vhost": "/",
            "credentials": {"username": "guest", "password": "secret"},
            "tls": {"enabled": false},
            "heartbeat": 30
        }],
        "workers": [{
            "name": "main",
            "subscriptions": [{
                "name": "default",
                "broker": "default",
                "queue": "jobs",
                "weight": 1,
                "prefetch": 16
            }],
            "scheduler": {
                "strategy": "weighted_fair",
                "max_in_flight": 64
            }
        }],
        "topology_mode": "declare",
        "delay": {
            "mode": "ttl",
            "buckets": [],
            "max_buckets": 8,
            "queue_expiry_margin": 60
        }
    });

    let config: Config = serde_json::from_value(json).expect("parse");
    let error = config
        .validate()
        .expect_err("empty buckets must be rejected");

    assert!(error.path().contains("delay.buckets"));
}

// ---------------------------------------------------------------------------
// Delay routing tests (from delay_routing.rs)
// ---------------------------------------------------------------------------

#[test]
fn ttl_rounds_up_to_the_next_bucket() {
    let plan = TtlBucketPlan::compile(&delay_config(DelayMode::Ttl)).expect("TTL plan");

    assert_eq!(
        plan.bucket_for(Duration::from_millis(1_001))
            .expect("bucket"),
        Duration::from_secs(5)
    );
}

#[test]
fn ttl_rejects_more_than_the_configured_maximum_buckets() {
    let invalid = DelayConfig {
        mode: DelayMode::Ttl,
        buckets: vec![
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(3),
        ],
        max_buckets: 2,
        queue_expiry_margin: Duration::from_mins(1),
        reliable: None,
    };

    assert!(TtlBucketPlan::compile(&invalid).is_err());
}

#[test]
fn ttl_queue_name_is_stable_and_x_expires_exceeds_message_ttl() {
    let plan = TtlBucketPlan::compile(&delay_config(DelayMode::Ttl)).expect("TTL plan");
    let destination = Destination::new("jobs", "high");

    let first = plan
        .queue_for(&destination, Duration::from_secs(5))
        .expect("queue");
    let second = plan
        .queue_for(&destination, Duration::from_secs(5))
        .expect("queue");

    assert_eq!(first.name, second.name);
    assert_eq!(first.message_ttl, Some(Duration::from_secs(5)));
    assert!(first.expires > first.message_ttl);
}

#[test]
fn negative_delay_is_rejected() {
    let strategy = DelayStrategy::TtlBuckets(
        TtlBucketPlan::compile(&delay_config(DelayMode::Ttl)).expect("TTL plan"),
    );

    assert!(DelayRouter::route(&strategy, &Destination::new("jobs", "high"), -1).is_err());
}

#[test]
fn ttl_bucket_error_names_the_largest_bucket() {
    let plan = TtlBucketPlan::compile(&delay_config(DelayMode::Ttl)).expect("TTL plan");

    let error = plan
        .bucket_for(Duration::from_mins(1))
        .expect_err("a delay beyond the largest bucket must be refused");

    assert!(
        error.to_string().contains("30000 ms"),
        "the error must name the largest configured bucket in ms, got: {error}"
    );
}

// ---------------------------------------------------------------------------
// Batch wait tests (Task 12 — wait_all)
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn wait_all_returns_results_in_original_order() {
    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let actor = actor_safety(&transport, config_safety()).await;

    let mut waiters = Vec::new();
    for i in 0..3u8 {
        let waiter = actor
            .try_publish(request_safety(&format!("msg-{i}"), b"payload"))
            .expect("publish");
        waiters.push((i as usize, waiter));
    }

    wait_for_publish_count(&transport, 3).await;

    let results = PublishWaiter::wait_all(waiters).await;
    let indices: Vec<usize> = results.iter().map(|(i, _)| *i).collect();
    assert_eq!(indices, vec![0, 1, 2], "results must be in original order");
    for (_, result) in &results {
        assert!(result.is_ok(), "result should be confirmed");
    }
}

#[tokio::test(start_paused = true)]
async fn wait_all_preserves_order_regardless_of_completion_order() {
    let transport = MockTransport::default();
    // Three confirmations pushed in order; the actor resolves them in
    // sequence. wait_all must return results indexed 0, 1, 2 regardless.
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));

    let actor = actor_safety(&transport, config_safety()).await;

    let waiters: Vec<(usize, _)> = (0..3u8)
        .map(|i| {
            let waiter = actor
                .try_publish(request_safety(&format!("msg-{i}"), b"payload"))
                .expect("publish");
            (i as usize, waiter)
        })
        .collect();

    wait_for_publish_count(&transport, 3).await;

    let results = PublishWaiter::wait_all(waiters).await;
    let indices: Vec<usize> = results.iter().map(|(i, _)| *i).collect();
    assert_eq!(indices, vec![0, 1, 2], "results must be in original order");
    for (_, result) in &results {
        assert!(result.is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn wait_all_handles_empty_input() {
    let results = PublishWaiter::wait_all(Vec::new()).await;
    assert_eq!(results.len(), 0);
}

// ---------------------------------------------------------------------------
// Blind pump recovery wiring (connection_event → pump channel hot-swap)
// ---------------------------------------------------------------------------

fn request_blind(message_id: &str) -> PublishRequest {
    PublishRequest::new(
        Destination::new("jobs", "high"),
        Bytes::from_static(b"payload"),
        MessageProperties::new(message_id),
        Instant::now() + Duration::from_secs(30),
    )
}

#[tokio::test(start_paused = true)]
async fn connection_event_clears_then_restores_the_blind_pump_channel() {
    let transport = MockTransport::default();
    let channel = new_channel(&transport).await;
    let config = PublisherConfig::with_safety(4, Duration::from_secs(5), SafetyMode::Blind);
    let handle = PublisherActor::spawn_with_delay_strategy_and_metrics(
        channel,
        config,
        Metrics::default(),
        None,
    );

    // m1 is taken in by the pump and held pending on the gate.
    let gate = transport.push_publish_gate();
    let waiter = handle
        .publish_blind(request_blind("m1"))
        .await
        .expect("blind publish accepted");
    gate.wait_entered().await;

    // Recovering clears the pump channel: sends stay accepted, queued jobs
    // are dropped silently (blind semantics).
    handle
        .connection_event(PublisherConnectionEvent::Recovering { generation: 1 })
        .await
        .expect("publisher suspended");
    handle
        .publish_blind(request_blind("m2"))
        .await
        .expect("send stays accepted while recovering");
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(
        publish_operations(&transport).is_empty(),
        "m2 must be dropped while the pump channel is cleared"
    );

    // Ready installs the new channel before the actor resumes: publishes
    // restart without waiting for the still-gated m1.
    handle
        .connection_event(PublisherConnectionEvent::Ready {
            generation: 2,
            channel: new_channel(&transport).await,
            topology_restored: true,
        })
        .await
        .expect("publisher resumed");
    handle
        .publish_blind(request_blind("m3"))
        .await
        .expect("blind publish accepted after ready");
    wait_for_publish_count(&transport, 1).await;

    // The still in-flight m1 completes once its gate is released.
    assert!(gate.release(), "gate released");
    wait_for_publish_count(&transport, 2).await;

    let published_ids: Vec<Option<Arc<str>>> = publish_operations(&transport)
        .into_iter()
        .map(|request| request.properties.message_id)
        .collect();
    assert!(published_ids.contains(&Some(Arc::from("m1"))));
    assert!(published_ids.contains(&Some(Arc::from("m3"))));
    assert!(
        !published_ids.contains(&Some(Arc::from("m2"))),
        "job queued while the channel was cleared must be dropped, got {published_ids:?}"
    );

    assert!(matches!(
        waiter.wait().await,
        Ok(PublishOutcome::Confirmed { .. })
    ));
}

// ---------------------------------------------------------------------------
// Wire property parity (Task 24 characterization: pinned before the refactor)
// ---------------------------------------------------------------------------

/// Golden AMQP bytes of the `BasicProperties` the Lapin adapter serializes for
/// the fixed request below, hex-encoded. Captured before the per-publish
/// property string-sharing refactor (branch `fix/audit-2026-10-01`, HEAD
/// `405914e`); the wire conversion must keep producing exactly these bytes —
/// one property-flags bitmask followed by the present short-string/typed
/// fields, headers in `BTreeMap` order.
const GOLDEN_WIRE_PROPERTIES_HEX: &str = "b480106170706c69636174696f6e2f6a736f6e000000380a782d617474656d7074736c000000000000000308782d6f726967696e5300000008776f726b65722d310b782d726574727961626c657401020d74726163652d6162632d31323314776972652d7061726974792d3030303030303432";

/// Serializes AMQP basic properties exactly as the wire encoder does: the
/// property-flags bitmask followed by each present field, into a byte buffer.
fn serialize_basic_properties(properties: &amq_protocol::protocol::BasicProperties) -> Vec<u8> {
    use amq_protocol::frame::WriteContext;
    use amq_protocol::protocol::basic::gen_properties;

    gen_properties(properties)(WriteContext::from(Vec::new()))
        .expect("basic properties must serialize")
        .into_inner()
        .0
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to a string cannot fail");
    }
    out
}

#[tokio::test(start_paused = true)]
async fn wire_properties_for_a_fixed_request_are_byte_identical() {
    let mut properties = MessageProperties::new("wire-parity-00000042");
    properties.content_type = Some(Arc::from("application/json"));
    properties.correlation_id = Some(Arc::from("trace-abc-123"));
    properties
        .headers
        .insert("x-attempts".to_owned(), HeaderValue::Integer(3));
    properties.headers.insert(
        "x-origin".to_owned(),
        HeaderValue::Binary(Bytes::from_static(b"worker-1")),
    );
    properties
        .headers
        .insert("x-retryable".to_owned(), HeaderValue::Boolean(true));

    let transport = MockTransport::default();
    transport.push_confirmation(Ok(PublishConfirmation::Ack(None)));
    let actor = actor_safety(&transport, config_safety()).await;

    let waiter = actor
        .try_publish(PublishRequest::new(
            Destination::new("jobs", "high"),
            Bytes::from_static(b"payload"),
            properties,
            Instant::now() + Duration::from_secs(30),
        ))
        .expect("publish accepted");
    wait_for_publish_count(&transport, 1).await;
    let _ = waiter.wait().await;

    // Pre-wire parity: the routed transport request carries the publication's
    // properties unchanged (routing, delay, and flags included).
    let recorded = find_publish(&transport);
    assert_eq!(recorded.exchange.as_ref(), "jobs");
    assert_eq!(recorded.routing_key.as_ref(), "high");
    assert!(recorded.mandatory, "safe mode publishes mandatory");
    assert_eq!(
        recorded.properties.content_type.as_deref(),
        Some("application/json")
    );
    assert_eq!(
        recorded.properties.correlation_id.as_deref(),
        Some("trace-abc-123")
    );
    assert_eq!(
        recorded.properties.message_id.as_deref(),
        Some("wire-parity-00000042")
    );
    assert_eq!(recorded.properties.delay_ms, None);
    assert!(recorded.properties.persistent);
    assert_eq!(recorded.properties.headers.len(), 3);
    assert_eq!(
        recorded.properties.headers.get("x-attempts"),
        Some(&HeaderValue::Integer(3))
    );
    assert_eq!(
        recorded.properties.headers.get("x-origin"),
        Some(&HeaderValue::Binary(Bytes::from_static(b"worker-1")))
    );
    assert_eq!(
        recorded.properties.headers.get("x-retryable"),
        Some(&HeaderValue::Boolean(true))
    );

    // Wire parity: the bytes the adapter serializes for the recorded request
    // must match the pre-refactor golden exactly.
    let wire = wire_publish_properties(&recorded);
    assert_eq!(
        hex(&serialize_basic_properties(&wire)),
        GOLDEN_WIRE_PROPERTIES_HEX
    );

    // ...and the property values themselves are the expected AMQP types.
    assert_eq!(wire.delivery_mode(), &Some(2));
    assert_eq!(
        wire.content_type().as_ref().map(ShortString::as_str),
        Some("application/json")
    );
    assert_eq!(
        wire.correlation_id().as_ref().map(ShortString::as_str),
        Some("trace-abc-123")
    );
    assert_eq!(
        wire.message_id().as_ref().map(ShortString::as_str),
        Some("wire-parity-00000042")
    );
    let wire_headers = wire.headers().as_ref().expect("AMQP headers");
    assert!(matches!(
        wire_headers.inner().get("x-attempts"),
        Some(AMQPValue::LongLongInt(3))
    ));
    assert!(matches!(
        wire_headers.inner().get("x-origin"),
        Some(AMQPValue::LongString(value)) if value.as_bytes() == b"worker-1"
    ));
    assert!(matches!(
        wire_headers.inner().get("x-retryable"),
        Some(AMQPValue::Boolean(true))
    ));
}
