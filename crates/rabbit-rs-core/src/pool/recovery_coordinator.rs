use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    error::Error,
    fmt,
    future::pending,
    sync::{
        Arc, Mutex as StdMutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinHandle,
    time::Interval,
};

use crate::{
    config::{BrokerConfig, TopologyMode, ValidatedConfig, WorkerProfile},
    consumer::{ConsumerError, ConsumerSet, ConsumerSetHandle, Subscription, SubscriptionPolicy},
    metrics::{Metrics, MetricsSnapshot},
    publisher::{
        Destination, PublishError, PublisherActor, PublisherConfig, PublisherConnectionEvent,
        PublisherHandle,
    },
    recovery::{ConnectionState, RecoveryPolicy},
    topology::{
        TopologyPlan, TopologyReconcileError, TopologyReconciler,
        delay::{DelayStrategy, TtlBucketPlan},
    },
    transport::{ConsumerChannel, PublisherChannel, Transport, TransportError, TransportErrorKind},
};

use super::connection_actor::{ConnectionActor, ConnectionActorClosed, ConnectionActorHandle};

type SharedPublisher = Arc<Mutex<Option<PublisherHandle>>>;
type SharedConsumers = Arc<Mutex<std::collections::HashMap<String, ConsumerSetHandle>>>;
/// Worker profiles explicitly requested through the client pool, carrying
/// their payload: entries enter only through `consumer()` resolution, so
/// requested and established stay the same set. Shared between the pool and
/// every coordinator.
type RequestedProfiles = Arc<StdMutex<BTreeMap<String, WorkerProfile>>>;
/// Serializes consumer establishment between recovery generations and
/// on-demand acquisition so a profile is never established twice.
type EstablishLock = Arc<Mutex<()>>;

/// Orchestrates end-to-end recovery for one broker connection.
///
/// The coordinator spawns a [`ConnectionActor`], subscribes to its state
/// changes, and on each `Ready` generation runs the deterministic recovery
/// sequence: `connection` → `publisher channel` → `topology` →
/// `publisher replay` → `consumers` (each consumer channel re-applies `QoS`
/// before `basic.consume`).
pub struct RecoveryCoordinator;

/// Handle to a running recovery coordinator.
#[derive(Clone)]
pub struct RecoveryCoordinatorHandle {
    actor: ConnectionActorHandle,
    publisher: SharedPublisher,
    /// Reports the generation whose publisher has finished adoption.
    publisher_ready: watch::Receiver<u64>,
    consumers: SharedConsumers,
    context: Arc<CoordinatorContext>,
    establish_lock: EstablishLock,
    state: watch::Receiver<ConnectionState>,
    close_tx: mpsc::Sender<CloseCommand>,
    join: Arc<Mutex<Option<JoinHandle<()>>>>,
}

struct CloseCommand {
    completed: oneshot::Sender<()>,
}

/// Error returned by recovery coordinator operations.
///
/// Each failure carries its typed source so callers can classify it without
/// matching message strings.
#[derive(Debug)]
pub enum CoordinatorError {
    /// The topology plan could not be reconciled on the recovered channel.
    Topology(TopologyReconcileError),
    /// A connection or channel operation failed.
    Transport(TransportError),
    /// The publisher actor rejected the recovered connection event.
    Publisher(PublishError),
    /// A consumer set could not be established.
    Consumer(ConsumerError),
    /// Coordinator-internal condition that is not a transport failure.
    Internal(Cow<'static, str>),
}

impl CoordinatorError {
    fn internal(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Internal(message.into())
    }
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // `TopologyReconcileError` already identifies the failed step.
            Self::Topology(error) => write!(formatter, "{error}"),
            Self::Transport(error) => write!(formatter, "{error}"),
            Self::Publisher(error) => write!(
                formatter,
                "publisher failed to adopt the recovered channel: {error}"
            ),
            Self::Consumer(error) => write!(formatter, "consumer spawn failed: {error}"),
            Self::Internal(message) => write!(formatter, "{message}"),
        }
    }
}

impl Error for CoordinatorError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Topology(error) => Some(error),
            Self::Transport(error) => Some(error),
            Self::Publisher(error) => Some(error),
            Self::Consumer(error) => Some(error),
            Self::Internal(_) => None,
        }
    }
}

/// Configuration for spawning a [`RecoveryCoordinator`].
pub struct RecoveryCoordinatorConfig {
    /// The broker connection configuration.
    pub broker: BrokerConfig,
    /// The recovery backoff policy.
    pub policy: RecoveryPolicy,
    /// Publisher actor configuration.
    pub publisher_config: PublisherConfig,
    /// The validated application configuration.
    pub config: Arc<ValidatedConfig>,
    /// Shared metrics registry.
    pub metrics: Metrics,
    /// Worker profiles explicitly requested through the client pool. Only
    /// these profiles get consumer channels and `basic_consume` on each
    /// recovery generation; declared-but-unrequested profiles stay dormant.
    pub requested_profiles: RequestedProfiles,
}

impl RecoveryCoordinator {
    /// Spawns a coordinator that manages one broker connection end-to-end.
    ///
    /// The coordinator starts the connection actor immediately and drives
    /// the full recovery sequence on each successful reconnection.
    #[must_use]
    pub fn spawn(
        transport: &Arc<dyn Transport>,
        config: RecoveryCoordinatorConfig,
    ) -> RecoveryCoordinatorHandle {
        let actor = ConnectionActor::spawn_with_dependencies_and_metrics(
            transport.clone(),
            config.broker.clone(),
            config.policy,
            Arc::new(crate::recovery::TokioClock),
            Arc::new(crate::recovery::EqualJitter),
            config.metrics.clone(),
        );

        let state = actor.subscribe();
        let (close_tx, close_rx) = mpsc::channel(1);

        let publisher: SharedPublisher = Arc::new(Mutex::new(None));
        let (publisher_ready_tx, publisher_ready_rx) = watch::channel(0);
        let consumers: SharedConsumers = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let establish_lock: EstablishLock = Arc::new(Mutex::new(()));

        let context = Arc::new(CoordinatorContext {
            broker: config.broker,
            reconciler: Mutex::new(TopologyReconciler::new()),
            publisher_config: config.publisher_config,
            config: config.config,
            metrics: config.metrics,
            requested_profiles: config.requested_profiles,
            publisher_ready: publisher_ready_tx,
            publisher_generation: AtomicU64::new(0),
        });

        let join = tokio::spawn(run_coordinator(
            actor.clone(),
            context.clone(),
            close_rx,
            publisher.clone(),
            consumers.clone(),
            establish_lock.clone(),
        ));

        RecoveryCoordinatorHandle {
            actor,
            publisher,
            publisher_ready: publisher_ready_rx,
            consumers,
            context,
            establish_lock,
            state,
            close_tx,
            join: Arc::new(Mutex::new(Some(join))),
        }
    }
}

struct CoordinatorContext {
    broker: BrokerConfig,
    /// Shared topology reconciler: the recovery generation and the on-demand
    /// consumer establishment path both apply the plan through it, so
    /// whichever runs first declares the topology and the other observes the
    /// generation as applied (issue #95: declaration before subscription).
    reconciler: Mutex<TopologyReconciler>,
    publisher_config: PublisherConfig,
    config: Arc<ValidatedConfig>,
    metrics: Metrics,
    requested_profiles: RequestedProfiles,
    /// Notifies waiters after the publisher adopts each generation.
    publisher_ready: watch::Sender<u64>,
    publisher_generation: AtomicU64,
}

async fn wait_for_publisher_adoption(
    mut state: watch::Receiver<ConnectionState>,
    mut publisher: watch::Receiver<u64>,
) -> Option<()> {
    loop {
        let observed = state.borrow_and_update().clone();
        let adopted = *publisher.borrow_and_update();
        match observed {
            ConnectionState::Ready { generation } if generation == adopted => return Some(()),
            ConnectionState::Closed | ConnectionState::FailedPermanent { .. } => return Some(()),
            _ => {}
        }
        tokio::select! {
            result = state.changed() => { result.ok()?; }
            result = publisher.changed() => { result.ok()?; }
        }
    }
}

impl RecoveryCoordinatorHandle {
    /// Returns the current connection state.
    ///
    /// Reports [`ConnectionState::Closed`] once the coordinator task has
    /// stopped, instead of a stale pre-stop value.
    #[must_use]
    pub fn state(&self) -> ConnectionState {
        let receiver = self.state.clone();
        if receiver.has_changed().is_err() {
            return ConnectionState::Closed;
        }
        receiver.borrow().clone()
    }

    /// Returns a non-blocking view of the shared metrics registry.
    #[must_use]
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.actor.metrics_snapshot()
    }

    /// Waits for a connection state matching the predicate.
    ///
    /// When the coordinator task has stopped, no transition can ever match
    /// again; the wait resolves to [`ConnectionState::Closed`] so callers
    /// observe a terminal state instead of blocking or panicking.
    pub async fn wait_for_state(
        &self,
        predicate: impl Fn(&ConnectionState) -> bool,
    ) -> ConnectionState {
        let mut receiver = self.state.clone();
        loop {
            let current = receiver.borrow().clone();
            if predicate(&current) {
                return current;
            }
            if receiver.changed().await.is_err() {
                return ConnectionState::Closed;
            }
        }
    }

    /// Waits until the connection state leaves `observed` and returns the
    /// state it landed on.
    ///
    /// `observed` is the state the caller saw immediately before deciding to
    /// wait, so a transition that lands between that observation and this
    /// call wakes the caller instead of being lost.
    ///
    /// Returns `None` when the coordinator task has stopped, so callers can
    /// surface a clean closed-pool error instead of blocking forever. Unlike
    /// [`Self::wait_for_state`], this always awaits an actual state change,
    /// which keeps bounded waits (deadlines) enforceable.
    pub async fn wait_for_transition(&self, observed: &ConnectionState) -> Option<ConnectionState> {
        // `wait_for` checks the current value first: a transition that
        // already left `observed` resolves immediately instead of being
        // swallowed by a fresh receiver's mark, which would sleep past the
        // very transition being waited for (issue #111).
        let mut receiver = self.state.clone();
        let next = receiver.wait_for(|state| state != observed).await.ok()?;
        Some(next.clone())
    }

    /// Returns the publisher handle once the initial connection is ready.
    ///
    /// # Errors
    ///
    /// Returns an error if the publisher has not been initialized yet.
    pub async fn publisher(&self) -> Result<PublisherHandle, CoordinatorError> {
        self.publisher
            .lock()
            .await
            .clone()
            .ok_or_else(|| CoordinatorError::internal("publisher is not ready"))
    }

    /// Waits until a publisher handle becomes available and returns it.
    ///
    /// Resolves when the coordinator installs the publisher (which happens
    /// after the `Ready` transition, with no further state change to watch),
    /// so callers park here instead of polling the slot or spinning on
    /// always-true state predicates (issue #196).
    ///
    /// Returns `None` when the coordinator task has stopped, so callers can
    /// surface a clean closed-pool error instead of blocking forever.
    pub async fn wait_for_publisher(&self) -> Option<PublisherHandle> {
        let mut ready = self.publisher_ready.clone();
        loop {
            if let Ok(publisher) = self.publisher().await {
                return Some(publisher);
            }
            if ready.changed().await.is_err() {
                return None;
            }
        }
    }

    pub(crate) async fn wait_for_publisher_adoption(&self) -> Option<()> {
        wait_for_publisher_adoption(self.state.clone(), self.publisher_ready.clone()).await
    }

    /// Returns the per-broker consumer set for the given worker profile.
    ///
    /// The set contains only the profile's subscriptions that belong to this
    /// coordinator's broker. Callers that consume from several brokers must
    /// merge the per-broker sets (see `ClientPool::consumer`).
    ///
    /// Only requested profiles are ever established. A profile requested
    /// after the last recovery generation is established on demand by this
    /// call while the connection is ready, so late consumer acquisition does
    /// not wait for a reconnection. When on-demand establishment fails, the
    /// connection loss is reported to the actor so the re-establishment is
    /// retried through the deterministic recovery sequence with backoff,
    /// mirroring the recovery-generation failure path.
    ///
    /// # Errors
    ///
    /// Returns a typed consumer or coordinator error.
    pub async fn consumer(&self, profile: &str) -> Result<ConsumerSetHandle, CoordinatorError> {
        let not_ready =
            || CoordinatorError::internal(format!("consumer profile '{profile}' is not ready"));
        let ConnectionState::Ready { generation } = self.state() else {
            return Err(not_ready());
        };
        if self.context.config.delay().mode == crate::config::DelayMode::TtlReliable
            && self.context.publisher_generation.load(Ordering::Acquire) != generation
        {
            return Err(not_ready());
        }
        if let Some(handle) = self.consumers.lock().await.get(profile).cloned()
            && handle.generation() == generation
            && !handle.is_closed()
        {
            return Ok(handle);
        }
        if !is_requested(&self.context, profile) {
            return Err(not_ready());
        }
        if self.context.config.delay().mode == crate::config::DelayMode::TtlReliable
            && self.publisher.lock().await.is_none()
        {
            return Err(not_ready());
        }
        match establish_requested_profile(
            &self.actor,
            &self.context,
            &self.publisher,
            &self.consumers,
            &self.establish_lock,
            profile,
            generation,
        )
        .await
        {
            Ok(()) => self
                .consumers
                .lock()
                .await
                .get(profile)
                .cloned()
                .ok_or_else(not_ready),
            Err(error) => {
                // Surface the failure's real kind to the actor instead of a
                // generic connection loss: on a healthy connection a
                // permanent cause (e.g. ACCESS_REFUSED on `basic.consume`)
                // must fail the pool, never loop re-establishment, while a
                // transient one keeps the recoverable retry path.
                let _ = self
                    .actor
                    .connection_lost(loss_error(&error, "consumer establishment failed"))
                    .await;
                Err(error)
            }
        }
    }

    /// Reports connection loss to the underlying actor.
    ///
    /// # Errors
    ///
    /// Returns [`ConnectionActorClosed`] if the actor stopped.
    pub async fn connection_lost(
        &self,
        error: TransportError,
    ) -> Result<(), ConnectionActorClosed> {
        self.actor.connection_lost(error).await
    }

    /// Opens a publisher channel on the actor's active connection for admin
    /// operations (`queue_size`, `purge_queue`).
    ///
    /// The channel is served on the single broker connection the actor owns,
    /// so it fails while the connection is down and works again as soon as
    /// recovery restores it — admin operations never open a second AMQP
    /// connection per vhost.
    ///
    /// # Errors
    ///
    /// Returns a typed transport error when the actor is stopped or the
    /// channel cannot be opened on the active connection.
    pub async fn admin_channel(&self) -> Result<Box<dyn PublisherChannel>, TransportError> {
        self.actor.open_admin_channel().await
    }

    /// Stops the coordinator and the connection actor.
    ///
    /// # Errors
    ///
    /// Returns an error if the coordinator or actor cannot be stopped.
    pub async fn close(&self) -> Result<(), CoordinatorError> {
        let (completed, completion) = oneshot::channel();
        self.close_tx
            .send(CloseCommand { completed })
            .await
            .map_err(|_| CoordinatorError::internal("coordinator is already closed"))?;
        let _ = completion.await;
        let _ = self.actor.close().await;
        if let Some(join) = self.join.lock().await.take() {
            let _ = join.await;
        }
        Ok(())
    }
}

/// Maps a failed recovery step to the loss error the connection actor must
/// act on: a permanent underlying cause (authentication, protocol, topology
/// 404/406) stays permanent so [`route_loss`] fails the pool, while every
/// recoverable cause keeps the historical `<context>: …` connection error.
///
/// Permanence is carried by the underlying transport error, whichever layer
/// wrapped it: a `Topology` reconcile verdict, a bare `Transport` failure, or
/// the transport cause a `Consumer`/`Publisher` error wraps (a refused
/// `basic.consume`, a `QoS` precondition, a rejected `confirm.select`).
/// Flattening those causes into a retryable connection error would reconnect
/// and re-establish the refused topology forever.
fn loss_error(error: &CoordinatorError, context: &'static str) -> TransportError {
    let transport = match error {
        CoordinatorError::Topology(reconcile) => Some(reconcile.transport_error().clone()),
        CoordinatorError::Transport(transport) => Some(transport.clone()),
        CoordinatorError::Publisher(publish) => publish.transport_source().cloned(),
        CoordinatorError::Consumer(consumer) => consumer.transport_source().cloned(),
        CoordinatorError::Internal(_) => None,
    };
    match transport {
        Some(transport) if !transport.is_recoverable() => transport,
        _ => TransportError::connection(format!("{context}: {error}")),
    }
}

fn recovery_loss_error(error: &CoordinatorError) -> TransportError {
    loss_error(error, "recovery failed")
}

async fn run_coordinator(
    actor: ConnectionActorHandle,
    context: Arc<CoordinatorContext>,
    mut close_rx: mpsc::Receiver<CloseCommand>,
    publisher: SharedPublisher,
    consumers: SharedConsumers,
    establish_lock: EstablishLock,
) {
    let mut state = actor.subscribe();
    if actor.start().await.is_err() {
        // The actor stopped before the start command landed (for example the
        // handle was closed during startup). Terminate the coordinator task
        // cleanly instead of panicking inside a spawned task.
        crate::log::error(
            "recovery_coordinator",
            "connection actor stopped before the coordinator could start it; terminating",
        );
        return;
    }

    let mut last_generation: u64 = 0;
    let keep_alive = DelayKeepAlive::compile(&context.config);
    let mut keep_alive_timer = keep_alive.as_ref().map(|keep_alive| {
        let mut timer = tokio::time::interval(keep_alive.period);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        timer
    });

    loop {
        tokio::select! {
            _ = state.changed() => {
                let current = state.borrow().clone();
                match current {
                    ConnectionState::Ready { generation } => {
                        if generation == last_generation {
                            continue;
                        }
                        last_generation = generation;
                        let result = tokio::select! {
                            r = recover_generation(
                                &actor,
                                &context,
                                generation,
                                &publisher,
                                &consumers,
                                &establish_lock,
                            ) => r,
                            close = close_rx.recv() => {
                                if let Some(CloseCommand { completed }) = close {
                                    shutdown_coordinator(&publisher, &consumers, completed).await;
                                }
                                return;
                            }
                        };
                        if let Err(error) = result {
                            context.metrics.record_recovery_failure();
                            crate::log::warn(
                                "recovery_coordinator",
                                format!("recovery generation {generation} failed: {error}"),
                            );
                            // Roll back so a recoverable cause re-attempts
                            // recovery on the next Ready generation.
                            last_generation = generation.saturating_sub(1);
                            // The actor must learn the failure's
                            // recoverability: flattening a permanent cause
                            // (e.g. ACCESS_REFUSED on a topology declare)
                            // into a recoverable loss would reconnect and
                            // re-declare a refused topology forever, with
                            // the caller's readiness timeout as the only
                            // bound.
                            let _ = actor.connection_lost(recovery_loss_error(&error)).await;
                        }
                    }
                    ConnectionState::Recovering { .. } | ConnectionState::Connecting { .. } => {
                        // Same rule as the recovery path: the slot lock must
                        // not be held across the awaited actor round-trip.
                        let pub_handle = publisher.lock().await.clone();
                        if let Some(pub_handle) = pub_handle {
                            let _ = pub_handle
                                .connection_event(PublisherConnectionEvent::Recovering {
                                    generation: last_generation,
                                })
                                .await;
                        }
                    }
                    ConnectionState::FailedPermanent { kind, reason } => {
                        let pub_handle = publisher.lock().await.clone();
                        if let Some(pub_handle) = pub_handle {
                            let error = transport_error_from_kind(kind, reason);
                            let _ = pub_handle
                                .connection_event(PublisherConnectionEvent::FailedPermanent {
                                    generation: last_generation,
                                    error,
                                })
                                .await;
                        }
                    }
                    ConnectionState::Disconnected | ConnectionState::Closed => {}
                }
            }
            () = keep_alive_due(&mut keep_alive_timer), if keep_alive.is_some() => {
                keep_alive
                    .as_ref()
                    .expect("keep-alive timer is armed with it")
                    .tick(&actor, &context)
                    .await;
            }
            close = close_rx.recv() => {
                if let Some(CloseCommand { completed }) = close {
                    shutdown_coordinator(&publisher, &consumers, completed).await;
                }
                return;
            }
        }
    }
}

/// Closes the publisher and every cached consumer, then acknowledges the
/// close command (shared by both select arms of the coordinator loop).
///
/// The publisher handle is taken out of the slot before the close round-trip:
/// holding the slot lock across the awaited close would park
/// `publisher()`/`wait_for_publisher` (no deadline) behind a shutdown that
/// may itself be parked on the actor.
async fn shutdown_coordinator(
    publisher: &SharedPublisher,
    consumers: &SharedConsumers,
    completed: oneshot::Sender<()>,
) {
    let pub_handle = publisher.lock().await.take();
    if let Some(pub_handle) = pub_handle {
        let _ = pub_handle.close().await;
    }
    let consumers_map = std::mem::take(&mut *consumers.lock().await);
    for consumer in consumers_map.values() {
        let _ = consumer.close().await;
    }
    let _ = completed.send(());
}

// ---------------------------------------------------------------------------
// Delay bucket queue keep-alive (issue #211)
// ---------------------------------------------------------------------------

/// Periodic passive redeclare of the live TTL bucket queues (issue #211).
///
/// `RabbitMQ` deletes a queue after `x-expires` of idleness, and publishing
/// does not count as use — only consumers, redeclares, and `basic.get` do. A
/// bucket queue whose lazy quorum TTL expiry outlasts
/// `bucket + queue_expiry_margin` of idleness would be deleted **with the
/// delayed job inside**. The keep-alive attempts to redeclare every live
/// bucket queue every `queue_expiry_margin / 2`. `RabbitMQ` 4.2.9 experiments
/// observed quorum queue expiry despite redeclarations, so this is not a
/// guarantee that live buckets survive. Orphaned queues
/// (rotated configuration, older fingerprint) are not part of the plan and
/// are therefore not redeclared by this keep-alive. Their `x-expires` can
/// delete them even while delayed work remains; the maintenance sweep does
/// not make expiry safe.
struct DelayKeepAlive {
    plan: TtlBucketPlan,
    /// `queue_expiry_margin / 2`: even a tick missed while the coordinator
    /// drives a recovery leaves the queue idle for less than the margin.
    period: Duration,
}

impl DelayKeepAlive {
    /// Arms the keep-alive for a TTL bucket strategy; plugin and auto
    /// strategies have no bucket queues and stay idle.
    #[must_use]
    fn compile(config: &ValidatedConfig) -> Option<Self> {
        let DelayStrategy::TtlBuckets(plan) = DelayStrategy::compile(config) else {
            return None;
        };
        if !plan.expires() {
            return None;
        }
        Some(Self {
            period: (plan.expiry_margin() / 2).max(Duration::from_millis(1)),
            plan,
        })
    }

    /// Runs one keep-alive tick: at most destinations × buckets passive
    /// redeclares, each on its own short-lived admin channel.
    ///
    /// A per-queue channel keeps one absent queue (a plan destination whose
    /// queue was never created, or one already expired) from poisoning the
    /// remaining redeclares: a failed passive declare closes the AMQP
    /// channel, and the next tick alone must not be the retry path. The tick
    /// never fails the coordinator: while the connection is down the channel
    /// open fails and the tick is skipped, and a refused redeclare only
    /// logs — the next tick retries, never a hot loop.
    async fn tick(&self, actor: &ConnectionActorHandle, context: &CoordinatorContext) {
        let destinations = keep_alive_destinations(context);
        for destination in &destinations {
            for bucket in self.plan.buckets() {
                let Ok(spec) = self.plan.queue_for(destination, *bucket) else {
                    continue;
                };
                let Ok(channel) = actor.open_admin_channel().await else {
                    return;
                };
                if let Err(error) = channel.verify_queue(&spec).await {
                    crate::log::info(
                        "delay_keep_alive",
                        format!(
                            "keep-alive redeclare of bucket queue '{}' failed; the next tick retries: {error}",
                            spec.name
                        ),
                    );
                }
                let _ = channel.close().await;
            }
        }
    }
}

/// Resolves when the keep-alive period elapses; pends forever when the
/// keep-alive is not armed (no TTL bucket strategy).
async fn keep_alive_due(timer: &mut Option<Interval>) {
    match timer {
        Some(timer) => {
            timer.tick().await;
        }
        None => pending().await,
    }
}

/// Destinations whose bucket queues can be live on this broker: the retry
/// destinations of the requested worker subscriptions (the same
/// `(queue, queue)` destination the coordinator hands to each subscription's
/// delayed publisher) plus every configured publish route (issue #205).
/// Requested profiles are re-read per tick so a consumer acquired after the
/// last recovery generation joins the schedule on the next tick.
fn keep_alive_destinations(context: &CoordinatorContext) -> Vec<Destination> {
    let mut destinations: Vec<Destination> = Vec::new();
    for name in requested_snapshot(context) {
        let worker = match context.config.worker(&name) {
            Some(worker) => worker.clone(),
            None => match lock_requested(context).get(&name).cloned() {
                Some(worker) => worker,
                None => continue,
            },
        };
        for subscription in &worker.subscriptions {
            if subscription.broker == context.broker.name {
                destinations.push(Destination::new(
                    subscription.queue.clone(),
                    subscription.queue.clone(),
                ));
            }
        }
    }
    // A publish route's bucket queues hold the delayed jobs publishers
    // enqueue through the route exchange: resolve the `{queue}` template
    // exactly like the plan's route bindings, over the subscriptions hosted
    // by the route's broker. Publish-side destinations are not gated on
    // requested profiles — an application may delay-publish before the
    // queue's consumer is ever requested.
    for route in context.config.routes().values() {
        if route.broker != context.broker.name {
            continue;
        }
        for worker in context.config.worker_profiles() {
            for subscription in &worker.subscriptions {
                if subscription.broker != context.broker.name {
                    continue;
                }
                let destination = Destination::new(
                    route.exchange.clone(),
                    route.routing_key.replace("{queue}", &subscription.queue),
                );
                if !destinations.contains(&destination) {
                    destinations.push(destination);
                }
            }
        }
    }
    destinations
}

async fn recover_generation(
    actor: &ConnectionActorHandle,
    context: &CoordinatorContext,
    generation: u64,
    publisher: &SharedPublisher,
    consumers: &SharedConsumers,
    establish_lock: &EstablishLock,
) -> Result<(), CoordinatorError> {
    if generation > 1 && context.config.delay().mode == crate::config::DelayMode::TtlReliable {
        let _establishing = establish_lock.lock().await;
        let mut retired = consumers.lock().await;
        let results = tokio::time::timeout(
            Duration::from_secs(3),
            futures_util::future::join_all(retired.values().map(ConsumerSetHandle::close_and_wait)),
        )
        .await
        .map_err(|_| CoordinatorError::internal("retired consumers did not stop"))?;
        for result in results {
            result.map_err(CoordinatorError::Consumer)?;
        }
        retired.clear();
    }
    // Step 1: Open publisher channel.
    let publisher_channel: Arc<dyn PublisherChannel> =
        Arc::from(actor.open_publisher().await.map_err(|_| {
            CoordinatorError::Transport(TransportError::closed("failed to open publisher channel"))
        })?);

    // Step 2: Reconcile topology (exchanges → queues → bindings).
    //
    // The reconciler is shared with the on-demand consumer establishment
    // path: whichever runs first declares the topology, so `basic.consume`
    // is always issued after the plan is applied.
    let fresh_plan = generation_plan(context);
    context
        .reconciler
        .lock()
        .await
        .reconcile(publisher_channel.as_ref(), &fresh_plan, generation)
        .await
        .map_err(CoordinatorError::Topology)?;

    // Step 3: Initialize or update the publisher actor.
    //
    // The handle is cloned out of the slot and the lock released before the
    // actor round-trip: holding the slot lock across the awaited
    // `connection_event` would park `publisher()`/`wait_for_publisher` (no
    // deadline) behind the whole adoption.
    let adopted_publisher = publisher.lock().await.clone();
    if let Some(pub_handle) = adopted_publisher {
        // A failed adoption (e.g. transient `enable_confirms` rejection on
        // the fresh channel) must fail the generation: the coordinator rolls
        // it back and recovery re-runs on a new generation, instead of
        // leaving the publisher suspended with its generation consumed.
        pub_handle
            .connection_event(PublisherConnectionEvent::Ready {
                generation,
                channel: publisher_channel.clone(),
                topology_restored: true,
            })
            .await
            .map_err(CoordinatorError::Publisher)?;
    } else {
        let delay_strategy = crate::topology::delay::DelayStrategy::compile(&context.config);
        let handle = PublisherActor::spawn_with_delay_strategy_and_metrics(
            publisher_channel.clone(),
            context.publisher_config,
            context.metrics.clone(),
            Some(delay_strategy),
        );
        *publisher.lock().await = Some(handle);
    }

    context
        .publisher_generation
        .store(generation, Ordering::Release);
    context.publisher_ready.send_replace(generation);

    // Step 4: Re-establish consumers (open channels → QoS → basic_consume → update_generation).
    //
    // Only profiles explicitly requested through the client pool are
    // established; declared-but-unrequested profiles stay dormant so a
    // publishing process never holds unacked messages on queues it does not
    // consume from (issue #49). The deterministic recovery order —
    // connection, channels, exchanges, queues, bindings, QoS, then
    // consumers — is preserved.
    let requested = requested_snapshot(context);
    for worker in context.config.worker_profiles() {
        if !requested.contains(&worker.name) {
            continue;
        }
        establish_requested_profile(
            actor,
            context,
            publisher,
            consumers,
            establish_lock,
            &worker.name,
            generation,
        )
        .await?;
    }
    // Runtime-synthesized profiles, name-sorted for determinism.
    for name in requested_extras(context) {
        establish_requested_profile(
            actor,
            context,
            publisher,
            consumers,
            establish_lock,
            &name,
            generation,
        )
        .await?;
    }

    Ok(())
}

/// Establishes one requested worker profile for the given generation.
///
/// The established consumer set handle is registered in `consumers`; callers
/// that need the handle fetch it from the map afterwards. Consumer set
/// handles close on drop, so this function never returns a redundant clone
/// that a caller could drop by accident.
///
/// Does nothing when the profile is not requested or declares no
/// subscriptions on this coordinator's broker. Concurrent establishment
/// attempts (recovery generation and on-demand acquisition) are serialized
/// by `establish_lock` and observe each other's registrations, so a profile
/// is never established twice for one generation.
async fn establish_requested_profile(
    actor: &ConnectionActorHandle,
    context: &CoordinatorContext,
    publisher: &SharedPublisher,
    consumers: &SharedConsumers,
    establish_lock: &EstablishLock,
    profile: &str,
    generation: u64,
) -> Result<(), CoordinatorError> {
    if !is_requested(context, profile) {
        return Ok(());
    }
    let _establishing = establish_lock.lock().await;
    if consumers
        .lock()
        .await
        .get(profile)
        .is_some_and(|handle| handle.generation() == generation && !handle.is_closed())
    {
        return Ok(());
    }

    let worker = match context.config.worker(profile) {
        Some(worker) => worker.clone(),
        None => match lock_requested(context).get(profile).cloned() {
            Some(worker) => worker,
            None => return Ok(()),
        },
    };
    crate::client::validate_retry_destinations(&context.config, &worker)
        .map_err(|error| CoordinatorError::Transport(TransportError::config(error.to_string())))?;
    let connection_key = crate::pool::ConnectionKey::from_config(&context.config);
    let delay_strategy = crate::topology::delay::DelayStrategy::compile(&context.config);
    let pub_handle = publisher.lock().await.clone();

    let mut subscriptions = Vec::with_capacity(worker.subscriptions.len());
    for (index, sub_config) in worker.subscriptions.iter().enumerate() {
        if sub_config.broker != context.broker.name {
            continue;
        }
        let consumer_channel: Arc<dyn ConsumerChannel> =
            Arc::from(actor.open_consumer().await.map_err(|_| {
                CoordinatorError::Transport(TransportError::closed(
                    "failed to open consumer channel",
                ))
            })?);
        let channel_id = u16::try_from(index.saturating_add(1)).unwrap_or(u16::MAX);
        let mut sub = Subscription::new(
            sub_config.name.clone(),
            connection_key,
            sub_config.queue.clone(),
            consumer_channel,
        )
        .generation(generation)
        .prefetch_config(sub_config.prefetch)
        .channel_id(channel_id)
        .policy(SubscriptionPolicy::new(sub_config.weight))
        .early_ack(sub_config.early_ack)
        .no_ack(sub_config.no_ack)
        .max_buffered_bytes(sub_config.max_buffered_bytes)
        .max_attempts(
            context
                .config
                .consumer()
                .max_attempts
                .and_then(std::num::NonZeroU32::new),
        )
        .dead_letter(context.config.dead_letter().is_some())
        .delay_strategy(delay_strategy.clone());

        if let Some(publisher) = &pub_handle {
            sub = sub.delayed_publisher(
                publisher.clone(),
                crate::publisher::Destination::new(
                    if context.config.delay().mode == crate::config::DelayMode::TtlReliable {
                        String::new()
                    } else {
                        sub_config.queue.clone()
                    },
                    sub_config.queue.clone(),
                ),
            );
        }

        subscriptions.push(sub);
    }

    if subscriptions.is_empty() {
        return Ok(());
    }

    // Declaration before subscription (issue #95): this path can win the
    // establish lock while the recovery generation is still mid reconcile —
    // or before it even starts. A fresh quorum queue rejects `basic.consume`
    // with 404 until its `queue.declare` completes, so apply the topology
    // plan here when this generation has not been reconciled with it yet —
    // including the fresh plan of a generation already reconciled without
    // this profile's queue (declare-on-use). The shared reconciler makes the
    // two paths idempotent: whoever runs first declares, the other observes
    // the generation as applied.
    let fresh_plan = generation_plan(context);
    let mut reconciler = context.reconciler.lock().await;
    if !reconciler.is_applied(generation, &fresh_plan) {
        let channel = actor.open_publisher().await.map_err(|_| {
            CoordinatorError::Transport(TransportError::closed("failed to open topology channel"))
        })?;
        let result = reconciler
            .reconcile(channel.as_ref(), &fresh_plan, generation)
            .await;
        let _ = channel.close().await;
        result.map_err(CoordinatorError::Topology)?;
    }
    drop(reconciler);

    let consumer = ConsumerSet::spawn_with_metrics(subscriptions, context.metrics.clone())
        .await
        .map_err(CoordinatorError::Consumer)?;

    let mut guard = consumers.lock().await;
    if let Some(old) = guard.insert(profile.to_owned(), consumer) {
        let _ = old.close().await;
    }
    drop(guard);

    Ok(())
}

fn is_requested(context: &CoordinatorContext, profile: &str) -> bool {
    context
        .requested_profiles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(profile)
}

fn requested_snapshot(context: &CoordinatorContext) -> HashSet<String> {
    lock_requested(context).keys().cloned().collect()
}

fn lock_requested(context: &CoordinatorContext) -> MutexGuard<'_, BTreeMap<String, WorkerProfile>> {
    context
        .requested_profiles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Requested runtime profiles that are not in config, name-sorted.
fn requested_extras(context: &CoordinatorContext) -> Vec<String> {
    lock_requested(context)
        .keys()
        .filter(|name| context.config.worker(name).is_none())
        .cloned()
        .collect()
}

/// The plan for this generation: configured profiles plus requested
/// runtime extras (names not in config). Computed per reconcile so a
/// profile requested after the coordinator spawned still gets its queue
/// declared (declare-on-use).
///
/// Extras join the plan in Declare mode only. In Verify mode a synthesized
/// queue would passively 404 (the broker has never seen it), failing every
/// recovery generation connection-wide: publisher replay and consumer
/// re-establishment would stall until the queue appears externally. Verify
/// mode inherits the External-mode contract instead — the pop surfaces the
/// broker's 404 on `basic.consume` and the rest of the connection stays
/// healthy.
fn generation_plan(context: &CoordinatorContext) -> TopologyPlan {
    let extras: Vec<WorkerProfile> =
        if matches!(context.config.topology_mode(), TopologyMode::Declare) {
            lock_requested(context)
                .values()
                .filter(|worker| context.config.worker(&worker.name).is_none())
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
    TopologyPlan::from_config_and(&context.config, &extras)
}

pub(crate) fn transport_error_from_kind(
    kind: TransportErrorKind,
    reason: String,
) -> TransportError {
    match kind {
        TransportErrorKind::Authentication => TransportError::authentication(reason),
        TransportErrorKind::Configuration => TransportError::config(reason),
        TransportErrorKind::Connection => TransportError::connection(reason),
        TransportErrorKind::Protocol => TransportError::protocol(reason),
        TransportErrorKind::Closed => TransportError::closed(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn publisher_adoption_waits_for_matching_ready_generation_and_respects_timeout() {
        let (state_tx, state_rx) = watch::channel(ConnectionState::Ready { generation: 1 });
        let (publisher_tx, publisher_rx) = watch::channel(0_u64);
        let waiting = wait_for_publisher_adoption(state_rx.clone(), publisher_rx.clone());
        tokio::pin!(waiting);
        assert!(futures_util::poll!(&mut waiting).is_pending());
        publisher_tx.send_replace(1);
        assert!(futures_util::poll!(&mut waiting).is_ready());

        let late = wait_for_publisher_adoption(state_rx.clone(), publisher_rx.clone());
        tokio::pin!(late);
        assert!(futures_util::poll!(&mut late).is_ready());

        state_tx.send_replace(ConnectionState::Connecting { attempt: 1 });
        let transition = wait_for_publisher_adoption(state_rx.clone(), publisher_rx.clone());
        tokio::pin!(transition);
        assert!(futures_util::poll!(&mut transition).is_pending());
        publisher_tx.send_replace(2);
        assert!(futures_util::poll!(&mut transition).is_pending());
        state_tx.send_replace(ConnectionState::Ready { generation: 2 });
        assert!(futures_util::poll!(&mut transition).is_ready());

        state_tx.send_replace(ConnectionState::Ready { generation: 3 });
        let blocked = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_publisher_adoption(state_rx.clone(), publisher_rx.clone()),
        );
        tokio::pin!(blocked);
        assert!(futures_util::poll!(&mut blocked).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(blocked.await.is_err());

        let closed = wait_for_publisher_adoption(state_rx, publisher_rx);
        tokio::pin!(closed);
        assert!(futures_util::poll!(&mut closed).is_pending());
        state_tx.send_replace(ConnectionState::Closed);
        assert!(futures_util::poll!(&mut closed).is_ready());
    }

    #[test]
    fn permanent_consumer_cause_stays_permanent() {
        let error = CoordinatorError::Consumer(ConsumerError::from_transport(
            TransportError::authentication("ACCESS_REFUSED: no read permission on queue 'jobs'"),
        ));

        let loss = recovery_loss_error(&error);

        assert_eq!(loss.kind(), TransportErrorKind::Authentication);
        assert!(
            !loss.is_recoverable(),
            "a refused basic.consume must fail the pool, never loop re-establishment"
        );
    }

    #[test]
    fn permanent_publisher_cause_stays_permanent() {
        let error = CoordinatorError::Publisher(PublishError::from_transport(
            TransportError::protocol("PRECONDITION_FAILED - inequivalent arg 'x-queue-type'"),
        ));

        let loss = recovery_loss_error(&error);

        assert_eq!(loss.kind(), TransportErrorKind::Protocol);
        assert!(!loss.is_recoverable());
    }

    #[test]
    fn transient_consumer_cause_keeps_the_retryable_connection_error() {
        let error = CoordinatorError::Consumer(ConsumerError::from_transport(
            TransportError::connection("connection reset"),
        ));

        let loss = recovery_loss_error(&error);

        assert!(loss.is_recoverable());
        assert!(
            loss.to_string().starts_with("recovery failed: "),
            "the historical retryable message is preserved: {loss}"
        );
    }

    #[test]
    fn internal_causes_stay_retryable() {
        let loss =
            recovery_loss_error(&CoordinatorError::internal("coordinator is already closed"));

        assert!(loss.is_recoverable());
    }

    #[test]
    fn on_demand_context_names_the_establishment() {
        let error = CoordinatorError::Consumer(ConsumerError::from_transport(
            TransportError::connection("connection reset"),
        ));

        let loss = loss_error(&error, "consumer establishment failed");

        assert!(loss.is_recoverable());
        assert!(
            loss.to_string()
                .starts_with("consumer establishment failed: "),
            "the on-demand path keeps its own context prefix: {loss}"
        );
    }
}
