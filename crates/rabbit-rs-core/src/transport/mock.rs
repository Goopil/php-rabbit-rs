use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

use async_trait::async_trait;
use tokio::sync::oneshot;

use super::{
    BindingSpec, ConsumerChannel, ConsumerRequest, Delivery, DeliveryStream, ExchangeSpec,
    FetchedMessage, PublishConfirmation, PublishReceipt, PublishRequest, PublisherChannel,
    QueueSpec, TopologyChannel, Transport, TransportConnection, TransportError, TransportEvent,
    TransportResult,
};
use crate::config::BrokerConfig;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransportOperation {
    Connect { broker: String },
    OpenPublisher,
    OpenConsumer,
    DeclareExchange(ExchangeSpec),
    VerifyExchange(ExchangeSpec),
    DeclareQueue(QueueSpec),
    VerifyQueue(QueueSpec),
    BindQueue(BindingSpec),
    QueueSize { queue: String },
    PurgeQueue { queue: String },
    DeleteQueue { queue: String },
    DeleteExchange { exchange: String },
    GetMessage { queue: String, requeue: bool },
    EnableConfirms,
    Publish(PublishRequest),
    Qos { prefetch: u16 },
    Consume(ConsumerRequest),
    Cancel { consumer_tag: String },
    Ack { delivery_tag: u64, multiple: bool },
    Reject { delivery_tag: u64, requeue: bool },
    CloseChannel,
    CloseConnection,
}

#[derive(Default)]
struct MockState {
    operations: Vec<TransportOperation>,
    connect_results: VecDeque<TransportResult<()>>,
    confirmations: VecDeque<MockConfirmation>,
    deliveries: VecDeque<TransportResult<Delivery>>,
    keep_delivery_stream_open: bool,
    /// Bumped by `cancel`: delivery streams created before the bump end once
    /// drained, mirroring a live broker that stops dispatching to a cancelled
    /// consumer. Overrides `keep_delivery_stream_open` for stale streams.
    stream_epoch: u64,
    /// Wakes delivery streams parked on an empty queue so a fill pushed
    /// after a stream parked still surfaces, like a live broker
    /// subscription. Only armed while `keep_delivery_stream_open` holds.
    delivery_notify: Arc<tokio::sync::Notify>,
    operation_results: VecDeque<TransportResult<()>>,
    consumer_results: VecDeque<TransportResult<()>>,
    /// Publisher-channel confirm-mode results, mirroring a broker that
    /// rejects `confirm.select` transiently during recovery.
    enable_confirms_results: VecDeque<TransportResult<()>>,
    /// Gates the next `enable_confirms` so a test can park the caller mid
    /// round-trip — the publisher actor handles `Ready` inline, so parking
    /// here parks everything upstream (the coordinator's publisher-slot
    /// adoption) with it.
    enable_confirms_gates: VecDeque<MockOperationGateWait>,
    /// Connection-level events armed on the event stream, mirroring a broker
    /// connection that dies (socket reset, heartbeat timeout) or applies
    /// backpressure (resource alarm).
    connection_events: VecDeque<TransportEvent>,
    /// Wakes event streams parked on an empty queue so an event pushed after
    /// a stream parked still surfaces. Always armed.
    error_notify: Arc<tokio::sync::Notify>,
    queue_sizes: VecDeque<TransportResult<u32>>,
    /// Scripted `basic.get` results: one entry per `get_message` call,
    /// defaulting to an empty queue (`Ok(None)`).
    get_messages: VecDeque<TransportResult<Option<FetchedMessage>>>,
    /// Queue names passed to `queue_declare` on any channel, in call order.
    declared_queues: Mutex<Vec<String>>,
    connect_gates: VecDeque<MockOperationGateWait>,
    /// Gates the next `open_publisher` so a test can park the connection
    /// actor mid channel-open — the actor runs the open inline inside its
    /// command arm, so parking here parks every queued command (including
    /// `Close`) behind it.
    open_publisher_gates: VecDeque<MockOperationGateWait>,
    open_consumer_gates: VecDeque<MockOperationGateWait>,
    /// Gates the next `declare_queue` so a test can park the caller mid
    /// declaration — the channel operation runs on the caller's task, not
    /// inside the connection actor loop, so everything else stays live.
    declare_queue_gates: VecDeque<MockOperationGateWait>,
    close_connection_gates: VecDeque<MockOperationGateWait>,
    close_channel_gates: VecDeque<MockOperationGateWait>,
    cancel_gates: VecDeque<MockOperationGateWait>,
    qos_gates: VecDeque<MockOperationGateWait>,
    consume_gates: VecDeque<MockOperationGateWait>,
    ack_gates: VecDeque<MockOperationGateWait>,
    delivery_gates: VecDeque<MockOperationGateWait>,
    publish_gates: VecDeque<MockOperationGateWait>,
}

#[derive(Clone, Default)]
pub struct MockTransport {
    state: Arc<Mutex<MockState>>,
}

impl MockTransport {
    pub fn push_connect_result(&self, result: TransportResult<()>) {
        self.state().connect_results.push_back(result);
    }

    pub fn push_confirmation(&self, result: TransportResult<PublishConfirmation>) {
        self.state()
            .confirmations
            .push_back(MockConfirmation::Ready(result));
    }

    pub fn push_pending_confirmation(&self) {
        self.state()
            .confirmations
            .push_back(MockConfirmation::Pending);
    }

    #[must_use]
    pub fn push_controlled_confirmation(&self) -> MockConfirmationController {
        let (sender, receiver) = oneshot::channel();
        self.state()
            .confirmations
            .push_back(MockConfirmation::Controlled(receiver));
        MockConfirmationController {
            sender: Arc::new(Mutex::new(Some(sender))),
        }
    }

    pub fn push_delivery(&self, delivery: TransportResult<Delivery>) {
        let mut state = self.state();
        state.deliveries.push_back(delivery);
        // Wake a stream parked on an empty queue (open stream mode) so the
        // delivery surfaces like it would from a live broker subscription.
        state.delivery_notify.notify_one();
    }

    pub fn keep_delivery_stream_open(&self) {
        self.state().keep_delivery_stream_open = true;
    }

    /// Scripts a connection-level error: every `event_stream()` created by
    /// the current mock connection yields it once, like lapin's event
    /// listener reporting a socket reset or heartbeat failure.
    pub fn push_connection_error(&self, error: TransportError) {
        let mut state = self.state();
        state
            .connection_events
            .push_back(TransportEvent::Error(error));
        state.error_notify.notify_one();
    }

    /// Scripts a broker backpressure episode: every `event_stream()` created
    /// by the current mock connection yields it once, like lapin reporting
    /// `connection.blocked`.
    pub fn push_blocked(&self, reason: &str) {
        let mut state = self.state();
        state
            .connection_events
            .push_back(TransportEvent::Blocked(reason.to_owned()));
        state.error_notify.notify_one();
    }

    /// Scripts the end of a broker backpressure episode
    /// (`connection.unblocked`).
    pub fn push_unblocked(&self) {
        let mut state = self.state();
        state.connection_events.push_back(TransportEvent::Unblocked);
        state.error_notify.notify_one();
    }

    pub fn push_operation_result(&self, result: TransportResult<()>) {
        self.state().operation_results.push_back(result);
    }

    pub fn push_enable_confirms_result(&self, result: TransportResult<()>) {
        self.state().enable_confirms_results.push_back(result);
    }

    pub fn push_consumer_result(&self, result: TransportResult<()>) {
        self.state().consumer_results.push_back(result);
    }

    pub fn push_queue_size(&self, result: TransportResult<u32>) {
        self.state().queue_sizes.push_back(result);
    }

    pub fn push_get_message(&self, result: TransportResult<Option<FetchedMessage>>) {
        self.state().get_messages.push_back(result);
    }

    #[must_use]
    pub fn push_connect_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().connect_gates.push_back(wait);
        gate
    }

    /// Gates the next `open_publisher` so a test can park the caller mid
    /// channel-open, like a broker that accepts `channel.open` but never
    /// answers.
    #[must_use]
    pub fn push_open_publisher_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().open_publisher_gates.push_back(wait);
        gate
    }

    /// Gates the next consumer channel open for deterministic recovery tests.
    #[must_use]
    pub fn push_open_consumer_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().open_consumer_gates.push_back(wait);
        gate
    }

    /// Pushes a gate that makes the next `declare_queue` call pending until
    /// the returned gate is released, parking the declaring task mid
    /// declaration.
    #[must_use]
    pub fn push_declare_queue_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().declare_queue_gates.push_back(wait);
        gate
    }

    #[must_use]
    pub fn push_close_connection_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().close_connection_gates.push_back(wait);
        gate
    }

    /// Pushes a gate that makes the next `PublisherChannel::close()` or
    /// `ConsumerChannel::close()` call pending until the returned gate is
    /// released.
    ///
    /// This simulates a broker or transport that stalls during channel
    /// shutdown, allowing tests to verify that close deadlines are enforced.
    #[must_use]
    pub fn push_close_channel_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().close_channel_gates.push_back(wait);
        gate
    }

    #[must_use]
    pub fn push_ack_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().ack_gates.push_back(wait);
        gate
    }

    /// Gates the next consumer cancellation for close-race tests.
    #[must_use]
    pub fn push_cancel_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().cancel_gates.push_back(wait);
        gate
    }

    /// Gates the next `QoS` operation for lifecycle tests.
    #[must_use]
    pub fn push_qos_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().qos_gates.push_back(wait);
        gate
    }

    /// Gates the next consumer registration for lifecycle tests.
    #[must_use]
    pub fn push_consume_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().consume_gates.push_back(wait);
        gate
    }

    #[must_use]
    pub fn push_delivery_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        {
            let mut state = self.state();
            state.delivery_gates.push_back(wait);
            state.delivery_notify.notify_one();
        }
        gate
    }

    /// Pushes a publish gate that makes the next `publish()` call pending
    /// until the returned [`MockOperationGate`] is released.
    ///
    /// This simulates Lapin's buffer-full scenario where `basic_publish`
    /// does not complete on the first poll, exercising the slow-path
    /// (`FuturesUnordered`) in the publisher actor.
    #[must_use]
    pub fn push_publish_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().publish_gates.push_back(wait);
        gate
    }

    /// Gates the next `enable_confirms` so a test can park the caller mid
    /// round-trip.
    #[must_use]
    pub fn push_enable_confirms_gate(&self) -> MockOperationGate {
        let (wait, gate) = operation_gate();
        self.state().enable_confirms_gates.push_back(wait);
        gate
    }

    /// Queue names passed to `queue_declare` on any channel, in call order.
    pub fn declared_queues(&self) -> Vec<String> {
        self.state()
            .declared_queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn operations(&self) -> Vec<TransportOperation> {
        self.state().operations.clone()
    }

    fn state(&self) -> MutexGuard<'_, MockState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct MockOperationGateWait {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

#[derive(Clone)]
pub struct MockOperationGate {
    entered: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    release: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl MockOperationGate {
    pub async fn wait_entered(&self) {
        let Some(receiver) = self
            .entered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let _ = receiver.await;
    }

    #[must_use]
    pub fn release(&self) -> bool {
        self.release
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some_and(|sender| sender.send(()).is_ok())
    }
}

fn operation_gate() -> (MockOperationGateWait, MockOperationGate) {
    let (entered_sender, entered_receiver) = oneshot::channel();
    let (release_sender, release_receiver) = oneshot::channel();
    (
        MockOperationGateWait {
            entered: entered_sender,
            release: release_receiver,
        },
        MockOperationGate {
            entered: Arc::new(Mutex::new(Some(entered_receiver))),
            release: Arc::new(Mutex::new(Some(release_sender))),
        },
    )
}

async fn wait_for_gate(gate: Option<MockOperationGateWait>) {
    if let Some(gate) = gate {
        let _ = gate.entered.send(());
        let _ = gate.release.await;
    }
}

#[async_trait]
impl Transport for MockTransport {
    async fn connect(
        &self,
        config: &BrokerConfig,
    ) -> TransportResult<Box<dyn TransportConnection>> {
        let (gate, result) = {
            let mut state = self.state();
            state.operations.push(TransportOperation::Connect {
                broker: config.name.clone(),
            });
            (
                state.connect_gates.pop_front(),
                state.connect_results.pop_front().unwrap_or(Ok(())),
            )
        };
        wait_for_gate(gate).await;
        result?;

        Ok(Box::new(MockConnection {
            state: self.state.clone(),
        }))
    }
}

struct MockConnection {
    state: Arc<Mutex<MockState>>,
}

/// Pends like a live connection with no events until one is scripted.
struct MockEventStream {
    state: Arc<Mutex<MockState>>,
}

#[async_trait]
impl super::TransportEventStream for MockEventStream {
    async fn next(&mut self) -> Option<TransportEvent> {
        loop {
            let event = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.connection_events.pop_front()
            };
            if let Some(event) = event {
                return Some(event);
            }
            let notified = Arc::clone(
                &self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .error_notify,
            );
            notified.notified().await;
        }
    }
}

impl MockConnection {
    fn state(&self) -> MutexGuard<'_, MockState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl TransportConnection for MockConnection {
    fn event_stream(&self) -> Box<dyn super::TransportEventStream> {
        Box::new(MockEventStream {
            state: self.state.clone(),
        })
    }

    async fn open_publisher(&self) -> TransportResult<Box<dyn PublisherChannel>> {
        let gate = {
            let mut state = self.state();
            state.operations.push(TransportOperation::OpenPublisher);
            state.open_publisher_gates.pop_front()
        };
        wait_for_gate(gate).await;
        Ok(Box::new(MockPublisherChannel {
            state: self.state.clone(),
        }))
    }

    async fn open_consumer(&self) -> TransportResult<Box<dyn ConsumerChannel>> {
        let gate = {
            let mut state = self.state();
            state.operations.push(TransportOperation::OpenConsumer);
            state.open_consumer_gates.pop_front()
        };
        wait_for_gate(gate).await;
        Ok(Box::new(MockConsumerChannel {
            state: self.state.clone(),
        }))
    }

    async fn close(&self) -> TransportResult<()> {
        let gate = {
            let mut state = self.state();
            state.operations.push(TransportOperation::CloseConnection);
            state.close_connection_gates.pop_front()
        };
        wait_for_gate(gate).await;
        Ok(())
    }
}

struct MockPublisherChannel {
    state: Arc<Mutex<MockState>>,
}

impl MockPublisherChannel {
    fn record(&self, operation: TransportOperation) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .operations
            .push(operation);
    }

    fn record_topology(&self, operation: TransportOperation) -> TransportResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.operations.push(operation);
        state.operation_results.pop_front().unwrap_or(Ok(()))
    }
}

/// Implements [`TopologyChannel`] for both mock channel types. The only
/// behavioral difference is `declare_queue`: the publisher channel consults
/// the declare gates (a test can park the caller mid-declaration); the
/// consumer channel does not.
macro_rules! impl_topology_channel {
    ($name:ty, $gate_declare:literal) => {
        #[async_trait]
        impl TopologyChannel for $name {
            async fn declare_exchange(&self, spec: &ExchangeSpec) -> TransportResult<()> {
                self.record_topology(TransportOperation::DeclareExchange(spec.clone()))
            }

            async fn verify_exchange(&self, spec: &ExchangeSpec) -> TransportResult<()> {
                self.record_topology(TransportOperation::VerifyExchange(spec.clone()))
            }

            async fn declare_queue(&self, spec: &QueueSpec) -> TransportResult<()> {
                self.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .declared_queues
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(spec.name.clone());
                let gate = if $gate_declare {
                    self.state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .declare_queue_gates
                        .pop_front()
                } else {
                    None
                };
                self.record_topology(TransportOperation::DeclareQueue(spec.clone()))?;
                wait_for_gate(gate).await;
                Ok(())
            }

            async fn verify_queue(&self, spec: &QueueSpec) -> TransportResult<()> {
                self.record_topology(TransportOperation::VerifyQueue(spec.clone()))
            }

            async fn bind_queue(&self, spec: &BindingSpec) -> TransportResult<()> {
                self.record_topology(TransportOperation::BindQueue(spec.clone()))
            }

            async fn queue_size(&self, queue: &str) -> TransportResult<u32> {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.operations.push(TransportOperation::QueueSize {
                    queue: queue.to_owned(),
                });
                state.queue_sizes.pop_front().unwrap_or(Ok(0))
            }

            async fn purge_queue(&self, queue: &str) -> TransportResult<()> {
                self.record_topology(TransportOperation::PurgeQueue {
                    queue: queue.to_owned(),
                })
            }

            async fn delete_queue(&self, queue: &str) -> TransportResult<()> {
                self.record_topology(TransportOperation::DeleteQueue {
                    queue: queue.to_owned(),
                })
            }

            async fn delete_exchange(&self, exchange: &str) -> TransportResult<()> {
                self.record_topology(TransportOperation::DeleteExchange {
                    exchange: exchange.to_owned(),
                })
            }

            async fn get_message(
                &self,
                queue: &str,
                requeue: bool,
            ) -> TransportResult<Option<FetchedMessage>> {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.operations.push(TransportOperation::GetMessage {
                    queue: queue.to_owned(),
                    requeue,
                });
                state.get_messages.pop_front().unwrap_or(Ok(None))
            }

            async fn close(&self) -> TransportResult<()> {
                let gate = {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.operations.push(TransportOperation::CloseChannel);
                    state.close_channel_gates.pop_front()
                };
                wait_for_gate(gate).await;
                Ok(())
            }
        }
    };
}

impl_topology_channel!(MockPublisherChannel, true);
impl_topology_channel!(MockConsumerChannel, false);

#[async_trait]
impl PublisherChannel for MockPublisherChannel {
    async fn enable_confirms(&self) -> TransportResult<()> {
        let gate = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.operations.push(TransportOperation::EnableConfirms);
            state.enable_confirms_gates.pop_front()
        };
        wait_for_gate(gate).await;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.enable_confirms_results.pop_front().unwrap_or(Ok(()))
    }

    async fn publish(&self, request: PublishRequest) -> TransportResult<Box<dyn PublishReceipt>> {
        let gate = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.publish_gates.pop_front()
        };
        wait_for_gate(gate).await;

        self.record(TransportOperation::Publish(request));
        let result = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .confirmations
            .pop_front()
            .unwrap_or(MockConfirmation::Ready(Ok(
                PublishConfirmation::NotRequested,
            )));

        Ok(Box::new(MockPublishReceipt {
            confirmation: Some(result),
        }))
    }
}

enum MockConfirmation {
    Ready(TransportResult<PublishConfirmation>),
    Pending,
    Controlled(oneshot::Receiver<TransportResult<PublishConfirmation>>),
}

#[derive(Clone)]
pub struct MockConfirmationController {
    sender: Arc<Mutex<Option<oneshot::Sender<TransportResult<PublishConfirmation>>>>>,
}

impl MockConfirmationController {
    pub fn resolve(&self, result: TransportResult<PublishConfirmation>) -> bool {
        self.sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some_and(|sender| sender.send(result).is_ok())
    }
}

struct MockPublishReceipt {
    confirmation: Option<MockConfirmation>,
}

#[async_trait]
impl PublishReceipt for MockPublishReceipt {
    async fn wait(mut self: Box<Self>) -> TransportResult<PublishConfirmation> {
        match self
            .confirmation
            .take()
            .ok_or_else(|| TransportError::closed("confirmation already consumed"))?
        {
            MockConfirmation::Ready(result) => result,
            MockConfirmation::Pending => std::future::pending().await,
            MockConfirmation::Controlled(receiver) => receiver
                .await
                .unwrap_or_else(|_| Err(TransportError::closed("confirmation was cancelled"))),
        }
    }
}

struct MockConsumerChannel {
    state: Arc<Mutex<MockState>>,
}

impl MockConsumerChannel {
    fn record_topology(&self, operation: TransportOperation) -> TransportResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.operations.push(operation);
        state.operation_results.pop_front().unwrap_or(Ok(()))
    }

    fn record_consumer(&self, operation: TransportOperation) -> TransportResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.operations.push(operation);
        state.consumer_results.pop_front().unwrap_or(Ok(()))
    }
}

#[async_trait]
impl ConsumerChannel for MockConsumerChannel {
    async fn set_qos(&self, prefetch: u16) -> TransportResult<()> {
        self.record_consumer(TransportOperation::Qos { prefetch })?;
        let gate = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .qos_gates
            .pop_front();
        wait_for_gate(gate).await;
        Ok(())
    }

    async fn consume(&self, request: ConsumerRequest) -> TransportResult<Box<dyn DeliveryStream>> {
        self.record_consumer(TransportOperation::Consume(request))?;
        let gate = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .consume_gates
            .pop_front();
        wait_for_gate(gate).await;
        let epoch = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stream_epoch;
        Ok(Box::new(MockDeliveryStream {
            state: self.state.clone(),
            epoch,
        }))
    }

    async fn cancel(&self, consumer_tag: &str) -> TransportResult<()> {
        self.record_consumer(TransportOperation::Cancel {
            consumer_tag: consumer_tag.to_owned(),
        })?;
        let gate = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel_gates
            .pop_front();
        wait_for_gate(gate).await;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.stream_epoch += 1;
            state.delivery_notify.notify_one();
        }
        Ok(())
    }

    async fn ack(&self, delivery_tag: u64, multiple: bool) -> TransportResult<()> {
        let (gate, result) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.operations.push(TransportOperation::Ack {
                delivery_tag,
                multiple,
            });
            (
                state.ack_gates.pop_front(),
                state.consumer_results.pop_front().unwrap_or(Ok(())),
            )
        };
        wait_for_gate(gate).await;
        result
    }

    async fn reject(&self, delivery_tag: u64, requeue: bool) -> TransportResult<()> {
        self.record_consumer(TransportOperation::Reject {
            delivery_tag,
            requeue,
        })
    }
}

struct MockDeliveryStream {
    state: Arc<Mutex<MockState>>,
    /// Stream creation epoch: once the mock bumps past this (via `cancel`),
    /// the stream ends after draining instead of parking.
    epoch: u64,
}

#[async_trait]
impl DeliveryStream for MockDeliveryStream {
    async fn next(&mut self) -> Option<TransportResult<Delivery>> {
        loop {
            let (gate, delivery, keep_open, cancelled) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (
                    state.delivery_gates.pop_front(),
                    state.deliveries.pop_front(),
                    state.keep_delivery_stream_open,
                    state.stream_epoch > self.epoch,
                )
            };
            wait_for_gate(gate).await;
            if let Some(delivery) = delivery {
                return Some(delivery);
            }
            if cancelled {
                // A deliberately cancelled stream ends once drained, even in
                // keep-open mode: the pump reads this as "apply the resize
                // and re-consume".
                return None;
            }
            if !keep_open {
                return None;
            }
            // Open stream mode: park until the next push wakes this stream,
            // mirroring a live broker subscription that stays open between
            // deliveries. The notified future is created after the empty
            // check, so a push racing this park is not lost (`notify_one`
            // stores a permit when no waiter is registered yet).
            let notified = Arc::clone(
                &self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .delivery_notify,
            );
            notified.notified().await;
        }
    }
}

#[cfg(test)]
mod stream_epoch_tests {
    use std::collections::BTreeMap;

    use bytes::Bytes;

    use super::*;
    use crate::config::{Credentials, Endpoint, TlsConfig};
    use std::time::Duration;

    fn broker_config() -> BrokerConfig {
        BrokerConfig {
            name: "mock".to_owned(),
            hosts: vec![Endpoint::new("localhost", 5672)],
            vhost: "/".to_owned(),
            credentials: Credentials::new("guest", "guest"),
            tls: TlsConfig::disabled(),
            heartbeat: Duration::from_secs(30),
        }
    }

    fn delivery(tag: u64) -> Delivery {
        Delivery {
            delivery_tag: tag,
            exchange: "jobs".to_owned(),
            routing_key: "high".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(BTreeMap::new()),
            payload: Bytes::from_static(b"job"),
        }
    }

    /// A deliberately cancelled consumer stream must end after draining its
    /// in-flight deliveries — even with `keep_delivery_stream_open` set — so
    /// the pump can distinguish "cancel, then re-consume" from a dead
    /// subscription. Mirrors the live lapin behavior of `basic.cancel`.
    #[tokio::test(start_paused = true)]
    async fn cancelled_delivery_stream_ends_after_draining_in_flight() {
        let transport = MockTransport::default();
        transport.keep_delivery_stream_open();
        let channel = transport
            .connect(&broker_config())
            .await
            .expect("connection")
            .open_consumer()
            .await
            .expect("consumer channel");
        let mut stream = channel
            .consume(ConsumerRequest {
                queue: "queue.mock".to_owned(),
                consumer_tag: "rabbit-rs.default".to_owned(),
                exclusive: false,
                no_ack: false,
            })
            .await
            .expect("subscribe");

        transport.push_delivery(Ok(delivery(1)));
        channel.cancel("rabbit-rs.default").await.expect("cancel");

        // The in-flight delivery still surfaces after the cancel request...
        let first = stream.next().await.expect("in-flight delivery");
        assert!(first.is_ok(), "in-flight delivery must survive the cancel");

        // ...then the cancelled stream ends instead of parking forever.
        assert!(
            stream.next().await.is_none(),
            "a cancelled stream must end once drained"
        );
    }
}
