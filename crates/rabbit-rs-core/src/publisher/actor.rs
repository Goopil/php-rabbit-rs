use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::{self, Future},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    time,
};

use crate::{
    metrics::{Metrics, MetricsSnapshot},
    topology::delay::{DelayStrategy, TtlBucketPlan},
    transport::{
        PublishConfirmation, PublishReceipt, PublisherChannel, TransportError, TransportResult,
    },
};

use super::{
    ByteBudget, PublishError, PublishErrorKind, PublishOutcome, PublishRequest, PublishWaiter,
    PublisherConfig, PublisherConnectionEvent, ReturnInfo, delay,
};

pub struct PublisherActor;

impl PublisherActor {
    /// Spawns the actor with delay routing and shared metrics.
    ///
    /// When `delay_strategy` is `Some`, the actor routes messages with `delay_ms > 0`
    /// through the `DelayRouter` before publishing.
    #[must_use]
    pub fn spawn_with_delay_strategy_and_metrics(
        channel: Arc<dyn PublisherChannel>,
        config: PublisherConfig,
        metrics: Metrics,
        delay_strategy: Option<DelayStrategy>,
    ) -> PublisherHandle {
        Self::spawn_inner(channel, config, metrics, delay_strategy)
    }

    /// A handle whose blind publish pump is already closed (intake receiver
    /// gone): every blind hand-off fails with [`PublishErrorKind::Closed`]
    /// deterministically. Test-support only — pins the closed-pump publish
    /// contract without racing on pump task exit.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_closed_pump_for_tests(
        channel: Arc<dyn PublisherChannel>,
        config: PublisherConfig,
    ) -> PublisherHandle {
        let mut handle = Self::spawn_inner(channel, config, Metrics::default(), None);
        handle.pump = Some(Arc::new(super::pump::PublishPump::closed_for_tests()));
        handle
    }

    #[must_use]
    fn spawn_inner(
        channel: Arc<dyn PublisherChannel>,
        config: PublisherConfig,
        metrics: Metrics,
        delay_strategy: Option<DelayStrategy>,
    ) -> PublisherHandle {
        let capacity = Arc::new(Semaphore::new(config.buffer_capacity.max(1)));
        let byte_budget = Arc::new(ByteBudget::new(config.max_buffered_bytes));
        let (commands, receiver) = mpsc::channel(config.buffer_capacity.max(1));
        let pump = if matches!(config.safety, crate::config::SafetyMode::Blind) {
            Some(Arc::new(super::pump::PublishPump::spawn(
                channel.clone(),
                config.buffer_capacity,
                byte_budget.clone(),
                delay_strategy.clone(),
            )))
        } else {
            None
        };
        // Invariant: the blind pump exists exactly when the publisher runs in
        // Blind mode. `publish_blind` routes on this and keeps its defined
        // non-panicking `try_publish` fallback for the `None` side (Phase B
        // ruling) — this assertion must stay cohabitable with that fallback
        // and never become a panic path in production builds.
        debug_assert_eq!(
            pump.is_some(),
            matches!(config.safety, crate::config::SafetyMode::Blind),
            "the publish pump must exist if and only if the safety mode is Blind",
        );
        let reliable_delay_plan = match &delay_strategy {
            Some(DelayStrategy::TtlBuckets(plan)) if !plan.expires() => {
                Some(Arc::new(plan.clone()))
            }
            _ => None,
        };
        tokio::spawn(run_actor(
            channel,
            config,
            receiver,
            metrics.clone(),
            delay_strategy,
        ));
        PublisherHandle {
            commands,
            capacity,
            byte_budget,
            metrics,
            confirm_timeout: config.confirm_timeout,
            confirms_and_mandatory: config.enables_confirms() && config.mandatory_flag(),
            reliable_delay_plan,
            pump,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PublisherHandle {
    commands: mpsc::Sender<Command>,
    capacity: Arc<Semaphore>,
    byte_budget: Arc<ByteBudget>,
    metrics: Metrics,
    confirm_timeout: Duration,
    confirms_and_mandatory: bool,
    reliable_delay_plan: Option<Arc<TtlBucketPlan>>,
    /// When `Some`, blind-mode publishes go directly to the pump instead of the actor.
    pump: Option<Arc<super::pump::PublishPump>>,
}

impl PublisherHandle {
    pub(crate) const fn confirms_and_mandatory(&self) -> bool {
        self.confirms_and_mandatory
    }

    pub(crate) fn has_reliable_delay_plan(&self, plan: &TtlBucketPlan) -> bool {
        self.reliable_delay_plan.as_deref() == Some(plan)
    }

    #[must_use]
    pub const fn confirm_timeout(&self) -> Duration {
        self.confirm_timeout
    }

    /// Returns the number of available publisher capacity permits.
    ///
    /// Combined with the configured `buffer_capacity`, this yields the current
    /// in-flight publication count: `buffer_capacity - available_permits()`.
    #[must_use]
    pub fn available_permits(&self) -> usize {
        self.capacity.available_permits()
    }

    /// The total payload bytes currently reserved against the publisher byte
    /// budget. Test-support only — pins the byte-reservation release
    /// contract, including the shutdown race: a publish command still queued
    /// in the command channel when the actor exits must not leak its
    /// reservation.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    #[must_use]
    pub fn buffered_bytes(&self) -> u64 {
        self.byte_budget.current()
    }

    /// Enqueues a publish while retaining one global capacity permit until its terminal outcome.
    ///
    /// # Errors
    ///
    /// Returns [`PublishErrorKind::Backpressure`] when all global permits are
    /// retained or [`PublishErrorKind::Closed`] when the actor has stopped.
    pub fn try_publish(&self, request: PublishRequest) -> Result<PublishWaiter, PublishError> {
        let payload_bytes = u64::try_from(request.payload.len()).unwrap_or(u64::MAX);

        if !self.byte_budget.try_reserve(payload_bytes) {
            self.metrics.record_backpressure();
            return Err(PublishError::new(
                PublishErrorKind::Backpressure,
                "publisher byte budget is exhausted",
            ));
        }
        // The reservation becomes an RAII guard that travels with the
        // publication: it is released exactly once when the publication is
        // dropped at a terminal outcome — or while the command is still
        // queued when the actor exits.
        let reservation = BudgetGuard {
            budget: Arc::clone(&self.byte_budget),
            bytes: payload_bytes,
        };

        let Ok(permit) = self.capacity.clone().try_acquire_owned() else {
            drop(reservation);
            self.metrics.record_backpressure();
            return Err(PublishError::new(
                PublishErrorKind::Backpressure,
                "publisher global capacity is exhausted",
            ));
        };
        let (completion, receiver) = oneshot::channel();
        let timeout = request
            .deadline
            .saturating_duration_since(time::Instant::now());
        let command = Command::Publish(Box::new(RetainedPublish {
            timeout,
            retried: false,
            request,
            completion,
            accepted_at: Instant::now(),
            _permit: permit,
            sequence: 0,
            _reservation: reservation,
        }));

        match self.commands.try_send(command) {
            Ok(()) => {
                self.metrics.record_publish();
                Ok(PublishWaiter::new(receiver))
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Dropping the rejected command releases its byte reservation.
                self.metrics.record_backpressure();
                Err(PublishError::new(
                    PublishErrorKind::Backpressure,
                    "publisher command buffer is full",
                ))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                // Dropping the rejected command releases its byte reservation.
                Err(PublishError::new(
                    PublishErrorKind::Closed,
                    "publisher actor is closed",
                ))
            }
        }
    }

    /// Blind-mode publish: hands the request to the background publish pump
    /// and returns a pre-resolved waiter.
    ///
    /// The request's payload bytes are reserved against the publisher byte
    /// budget before the hand-off — the same ceiling the confirmed path
    /// enforces — and released by the pump when the job leaves it. Backpressure
    /// is expressed both by that byte budget and by blocking: the returned
    /// future resolves once the request has been enqueued in the pump's bounded
    /// intake queue — never on a transport outcome. The returned
    /// [`PublishWaiter`] is already resolved with a synthetic `Confirmed`
    /// outcome; blind mode never observes confirmations, returns, or transport
    /// failures after the hand-off (silent loss — see
    /// [`SafetyMode::Blind`](crate::config::SafetyMode::Blind)).
    ///
    /// Falls back to [`try_publish`](Self::try_publish) when no pump is
    /// configured (non-blind safety mode), preserving outcome visibility for
    /// that fallback.
    ///
    /// # Errors
    ///
    /// Returns [`PublishErrorKind::Backpressure`] when the byte budget is
    /// exhausted, a configuration or routing error for invalid input,
    /// [`PublishErrorKind::Closed`] when the pump is closed, or the fallback
    /// [`try_publish`](Self::try_publish) errors when no pump is configured.
    pub async fn publish_blind(
        &self,
        request: PublishRequest,
    ) -> Result<PublishWaiter, PublishError> {
        let Some(pump) = &self.pump else {
            return self.try_publish(request);
        };
        let payload_bytes = u64::try_from(request.payload.len()).unwrap_or(u64::MAX);
        if !self.byte_budget.try_reserve(payload_bytes) {
            self.metrics.record_backpressure();
            return Err(PublishError::new(
                PublishErrorKind::Backpressure,
                "publisher byte budget is exhausted",
            ));
        }
        let message_id = Arc::clone(&request.properties.message_id);
        // The pump performs the delay routing and its lazy infrastructure
        // declaration at publish time — the same single routing point the
        // confirmed path uses, so a blind delayed publish can never land on
        // the original exchange with an ignored `x-delay` header.
        // The reservation travels with the job: the pump releases it when the
        // job leaves the pump (transport exit, silent drop for lack of a
        // channel, or a failed hand-off on a closed pump).
        pump.send(request).await?;
        self.metrics.record_publish();
        Ok(PublishWaiter::resolved(PublishOutcome::Confirmed {
            message_id,
        }))
    }

    /// Flush barrier for blind-mode publishers: resolves once every request
    /// enqueued before this call has been handed to the transport (or dropped
    /// for lack of a channel during recovery). Resolves immediately when no
    /// pump is configured (non-blind safety mode — those publishers resolve
    /// every outcome before their publish call returns).
    ///
    /// # Errors
    ///
    /// Returns [`PublishErrorKind::Closed`] when the pump is closed before
    /// the barrier could complete.
    pub async fn flush_blind(&self) -> Result<(), PublishError> {
        match &self.pump {
            Some(pump) => pump.flush().await,
            None => Ok(()),
        }
    }

    #[must_use]
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Delivers an ordered connection lifecycle event to the publisher actor.
    ///
    /// The blind publish pump is driven alongside the actor: the transport
    /// channel is cleared as soon as recovery starts (queued jobs are dropped,
    /// blind semantics) and the replacement channel is installed before the
    /// actor resumes, so the pump is ready when the pool starts publishing.
    ///
    /// # Errors
    ///
    /// Returns a typed error for a closed actor, stale generation, missing
    /// topology reconciliation or channel initialization failure.
    pub async fn connection_event(
        &self,
        event: PublisherConnectionEvent,
    ) -> Result<(), PublishError> {
        match &event {
            PublisherConnectionEvent::Recovering { .. }
            | PublisherConnectionEvent::FailedPermanent { .. } => {
                if let Some(pump) = &self.pump {
                    pump.clear_channel();
                }
            }
            PublisherConnectionEvent::Ready { channel, .. } => {
                if let Some(pump) = &self.pump {
                    pump.update_channel(Arc::clone(channel));
                }
            }
        }

        let (completed, completion) = oneshot::channel();
        self.commands
            .send(Command::ConnectionEvent(event, completed))
            .await
            .map_err(|_| {
                PublishError::new(PublishErrorKind::Closed, "publisher actor is closed")
            })?;
        completion.await.unwrap_or_else(|_| {
            Err(PublishError::new(
                PublishErrorKind::Closed,
                "publisher actor stopped while handling a connection event",
            ))
        })
    }

    /// Suspends the current generation without resolving ambiguous publishes.
    ///
    /// # Errors
    ///
    /// Returns [`PublishErrorKind::Closed`] if the actor is no longer running.
    pub async fn connection_lost(&self) -> Result<(), PublishError> {
        self.connection_event(PublisherConnectionEvent::Recovering { generation: 0 })
            .await
    }

    /// Stops the actor and wakes every retained waiter.
    ///
    /// # Errors
    ///
    /// Returns [`PublishErrorKind::Closed`] if the actor already stopped.
    pub async fn close(&self) -> Result<(), PublishError> {
        let (completed, completion) = oneshot::channel();
        self.commands
            .send(Command::Close(completed))
            .await
            .map_err(|_| {
                PublishError::new(PublishErrorKind::Closed, "publisher actor is closed")
            })?;
        completion.await.map_err(|_| {
            PublishError::new(
                PublishErrorKind::Closed,
                "publisher actor stopped during shutdown",
            )
        })
    }
}

enum Command {
    Publish(Box<RetainedPublish>),
    ConnectionEvent(
        PublisherConnectionEvent,
        oneshot::Sender<Result<(), PublishError>>,
    ),
    Close(oneshot::Sender<()>),
}

struct RetainedPublish {
    request: PublishRequest,
    completion: oneshot::Sender<Result<PublishOutcome, PublishError>>,
    accepted_at: Instant,
    _permit: OwnedSemaphorePermit,
    /// Wire-attempt ordinal: `0` while the publication has never been
    /// attempted — it is assigned only when the publication reaches the wire
    /// write (see `publish_queue`). Deliberately NOT a submission index:
    /// submission order is not part of the at-least-once contract. The
    /// post-suspend replay uses this field to order never-attempted
    /// publications before attempted ones (see `suspend`).
    sequence: u64,
    /// RAII byte-budget reservation, released when the publication is
    /// dropped at a terminal outcome — or while the command is still queued
    /// when the actor exits. Never read: carried for its `Drop`.
    _reservation: BudgetGuard,
    timeout: Duration,
    retried: bool,
}

struct InFlightPublish {
    retained: RetainedPublish,
    generation: u64,
}

enum ConfirmationResult {
    Completed(TransportResult<PublishConfirmation>),
    TimedOut,
}

type ConfirmationFuture = Pin<Box<dyn Future<Output = (u64, u64, ConfirmationResult)> + Send>>;

/// Outcome of the actor's bounded wire-write phase: either the transport
/// publish future completed with its receipt result, or the write phase
/// exceeded its bound — `min(request deadline, now + confirm timeout)` —
/// while the transport publish was still pending.
enum WireWriteOutcome {
    Completed(TransportResult<Box<dyn PublishReceipt>>),
    TimedOut,
}

/// A publish future carrying its sequence number: the bounded wire-write
/// future wrapping [`PublisherChannel::publish`], paired with the tag used to
/// bookkeep its completion.
type PublishFuture = Pin<Box<dyn Future<Output = (u64, WireWriteOutcome)> + Send>>;

/// RAII guard holding one retained publication's reservation against the
/// publisher byte budget: released exactly once when the guard is dropped —
/// the actor-side twin of the blind pump's `BudgetGuard`. The reservation
/// travels inside [`RetainedPublish`], so a publication that leaves the actor
/// by any route (terminal outcome, replay queue, or a command dropped while
/// still queued when the actor exits) releases its bytes exactly once.
struct BudgetGuard {
    budget: Arc<ByteBudget>,
    bytes: u64,
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Ready,
    Suspended,
    FailedPermanent,
}

struct ActorState {
    config: PublisherConfig,
    phase: Phase,
    generation: u64,
    channel: Option<Arc<dyn PublisherChannel>>,
    replay: VecDeque<RetainedPublish>,
    publishing: HashMap<u64, RetainedPublish>,
    ledger: HashMap<u64, InFlightPublish>,
    confirmations: FuturesUnordered<ConfirmationFuture>,
    publish_in_flight: FuturesUnordered<PublishFuture>,
    sequence: u64,
    permanent_error: Option<PublishError>,
    metrics: Metrics,
    delay_strategy: Option<DelayStrategy>,
    declared_ttl_queues: HashSet<Arc<str>>,
}

impl ActorState {
    fn new(
        channel: Arc<dyn PublisherChannel>,
        config: PublisherConfig,
        metrics: Metrics,
        delay_strategy: Option<DelayStrategy>,
    ) -> Self {
        Self {
            config,
            phase: Phase::Ready,
            generation: 1,
            channel: Some(channel),
            replay: VecDeque::new(),
            publishing: HashMap::new(),
            ledger: HashMap::with_capacity(config.buffer_capacity),
            confirmations: FuturesUnordered::new(),
            publish_in_flight: FuturesUnordered::new(),
            sequence: 0,
            permanent_error: None,
            metrics,
            delay_strategy,
            declared_ttl_queues: HashSet::new(),
        }
    }

    fn next_deadline(&self) -> Option<time::Instant> {
        match self.phase {
            Phase::Ready | Phase::FailedPermanent => None,
            Phase::Suspended => self
                .replay
                .iter()
                .map(|pending| pending.request.deadline)
                .min(),
        }
    }

    /// Suspends the actor for a recovery generation: everything still held —
    /// queued for attempt, on the wire, or awaiting its confirmation — is
    /// consolidated into the replay queue for the next establishment.
    ///
    /// The replay ordering is intentional: the consolidation stable-sorts by
    /// wire-attempt `sequence`, so never-attempted publications
    /// (`sequence == 0`, in submission order among themselves) replay before
    /// attempted ones (in wire-attempt order). Submission order is otherwise
    /// NOT part of the at-least-once contract: a publication may replay after
    /// one submitted later, and what bounds the wait is each publication's
    /// deadline, not its position.
    fn suspend(&mut self, generation: u64) {
        if generation > 0 {
            self.generation = self.generation.max(generation);
        }
        self.phase = Phase::Suspended;
        self.channel = None;
        let mut all: Vec<RetainedPublish> = std::mem::take(&mut self.replay).into_iter().collect();
        all.extend(self.publishing.drain().map(|(_, retained)| retained));
        all.extend(
            std::mem::take(&mut self.ledger)
                .into_values()
                .map(|in_flight| in_flight.retained),
        );
        all.sort_by_key(|retained| retained.sequence);
        self.replay = all.into_iter().collect();
        self.confirmations = FuturesUnordered::new();
        self.publish_in_flight = FuturesUnordered::new();
    }

    fn fail_all(&mut self, error: &PublishError) {
        for retained in self.replay.drain(..) {
            complete_error(retained, error.clone());
        }
        for in_flight in std::mem::take(&mut self.ledger).into_values() {
            complete_error(in_flight.retained, error.clone());
        }
        for (_, retained) in self.publishing.drain() {
            complete_error(retained, error.clone());
        }
        self.confirmations = FuturesUnordered::new();
        self.publish_in_flight = FuturesUnordered::new();
    }

    fn expire_replay(&mut self) {
        let now = time::Instant::now();
        let mut retained = VecDeque::new();
        while let Some(mut pending) = self.replay.pop_front() {
            if pending.request.deadline <= now {
                if pending.retried {
                    complete_error(
                        pending,
                        PublishError::new(
                            PublishErrorKind::Timeout,
                            "publish deadline expired during connection recovery",
                        ),
                    );
                } else {
                    pending.retried = true;
                    pending.request.deadline = now + pending.timeout;
                    self.metrics.record_publication_retry();
                    retained.push_back(pending);
                }
            } else {
                retained.push_back(pending);
            }
        }
        self.replay = retained;
    }

    /// Returns whether any publication is still held somewhere in the actor:
    /// queued for (re)attempt, on the wire, or awaiting its confirmation.
    fn has_pending_publications(&self) -> bool {
        !self.replay.is_empty()
            || !self.publishing.is_empty()
            || !self.ledger.is_empty()
            || !self.confirmations.is_empty()
            || !self.publish_in_flight.is_empty()
    }
}

async fn run_actor(
    initial_channel: Arc<dyn PublisherChannel>,
    config: PublisherConfig,
    mut commands: mpsc::Receiver<Command>,
    metrics: Metrics,
    delay_strategy: Option<DelayStrategy>,
) {
    let mut state = ActorState::new(initial_channel, config, metrics, delay_strategy);
    if state.config.enables_confirms()
        && let Some(channel) = &state.channel
        && let Err(error) = channel.enable_confirms().await
    {
        let error = transport_publish_error(&error);
        state.phase = Phase::FailedPermanent;
        state.permanent_error = Some(error);
    }

    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else {
                    let error = PublishError::new(
                        PublishErrorKind::Closed,
                        "all publisher handles were dropped",
                    );
                    state.fail_all(&error);
                    return;
                };
                // Coalesce every already-queued publish command into one
                // drain: one clock read and one task wakeup for the whole
                // ready batch instead of one per publication (the pump hot
                // path). The drain stops at the first non-publish command so
                // suspend and close keep their FIFO position; that command
                // is deferred, never dropped.
                let mut deferred = None;
                if let Command::Publish(retained) = command {
                    let mut pending = VecDeque::from([*retained]);
                    while deferred.is_none() {
                        match commands.try_recv() {
                            Ok(Command::Publish(next)) => pending.push_back(*next),
                            Ok(other) => deferred = Some(other),
                            Err(_) => break,
                        }
                    }
                    accept_publish(&mut state, pending).await;
                } else {
                    deferred = Some(command);
                }
                if let Some(command) = deferred {
                    match command {
                        Command::Publish(retained) => {
                            accept_publish(&mut state, VecDeque::from([*retained])).await;
                        }
                        Command::ConnectionEvent(event, completed) => {
                            let result = handle_connection_event(&mut state, event).await;
                            let _ = completed.send(result);
                        }
                        Command::Close(completed) => {
                            quiesce_and_close(&mut state).await;
                            let _ = completed.send(());
                            return;
                        }
                    }
                }
            }
            () = wait_for_deadline(state.next_deadline()) => {
                match state.phase {
                    Phase::Ready | Phase::FailedPermanent => {}
                    Phase::Suspended => state.expire_replay(),
                }
            }
            confirmation = state.confirmations.next(), if !state.confirmations.is_empty() => {
                if let Some((sequence, generation, result)) = confirmation {
                    resolve_confirmation(&mut state, sequence, generation, result);
                }
            }
            Some((sequence, result)) = state.publish_in_flight.next(), if !state.publish_in_flight.is_empty() => {
                handle_publish_completion(&mut state, sequence, result);
            }
        }
    }
}

async fn accept_publish(state: &mut ActorState, pending: VecDeque<RetainedPublish>) {
    match state.phase {
        Phase::Ready => {
            publish_queue(state, pending).await;
        }
        Phase::Suspended => {
            state.replay.extend(pending);
        }
        Phase::FailedPermanent => {
            for retained in pending {
                complete_error(
                    retained,
                    state.permanent_error.clone().unwrap_or_else(|| {
                        PublishError::new(
                            PublishErrorKind::Transport,
                            "publisher connection failed permanently",
                        )
                    }),
                );
            }
        }
    }
}

async fn handle_connection_event(
    state: &mut ActorState,
    event: PublisherConnectionEvent,
) -> Result<(), PublishError> {
    match event {
        PublisherConnectionEvent::Recovering { generation } => {
            state.suspend(generation);
            Ok(())
        }
        PublisherConnectionEvent::Ready {
            generation,
            channel,
            topology_restored,
        } => {
            if !topology_restored {
                return Err(PublishError::new(
                    PublishErrorKind::Transport,
                    "publisher topology is not restored",
                ));
            }
            if generation < state.generation {
                return Err(PublishError::new(
                    PublishErrorKind::Transport,
                    "publisher recovery generation is stale",
                ));
            }
            if state.config.enables_confirms() {
                channel
                    .enable_confirms()
                    .await
                    .map_err(|error| transport_publish_error(&error))?;
            }
            state.generation = generation;
            state.channel = Some(channel);
            state.phase = Phase::Ready;
            state.permanent_error = None;
            flush_replay(state).await;
            Ok(())
        }
        PublisherConnectionEvent::FailedPermanent { generation, error } => {
            state.generation = state.generation.max(generation);
            // Same contract as the acquisition readiness wait (issue #285,
            // see #297): every publication failing through the actor must
            // identify the permanent failure and carry the published reason.
            let error = PublishError::new(
                PublishErrorKind::Transport,
                format!("publisher connection failed permanently: {error}"),
            );
            state.fail_all(&error);
            state.phase = Phase::FailedPermanent;
            state.channel = None;
            state.permanent_error = Some(error);
            Ok(())
        }
    }
}

/// Drains the replay queue consolidated by [`ActorState::suspend`] into the
/// freshly re-established channel.
///
/// The queue's order is the intentional post-suspend ordering (stable sort
/// by wire-attempt `sequence`): never-attempted publications go out before
/// attempted ones. Each publication replays with its original `message_id`
/// and deadline — a deadline that expired while parked is re-armed exactly
/// once by [`expire_replay`] before the publication fails terminally. The
/// ordering is a recovery-time courtesy, not a contract: submission order is
/// not part of the at-least-once guarantee, so a suspended publication may
/// replay after one submitted later.
async fn flush_replay(state: &mut ActorState) {
    state.expire_replay();
    let pending = std::mem::take(&mut state.replay);
    publish_queue(state, pending).await;
}

async fn publish_queue(state: &mut ActorState, mut pending: VecDeque<RetainedPublish>) {
    // One clock read per drain stretch: between items the loop is CPU-only,
    // so a per-publication read bought nothing. Re-read after the only
    // in-loop await (delay topology) — real time may pass there, and a
    // publication whose deadline lapsed during the wait must fail Timeout
    // instead of being attempted.
    let mut now = time::Instant::now();
    while let Some(mut retained) = pending.pop_front() {
        if retained.request.deadline <= now {
            fail_deadline_expired(retained);
            continue;
        }

        let Some(channel) = state.channel.clone() else {
            state.replay.push_back(retained);
            state.replay.extend(pending);
            return;
        };

        let topology = ensure_delay_topology(state, &channel, &retained).await;
        now = time::Instant::now();
        match topology {
            DelayTopologyOutcome::Ready => {}
            DelayTopologyOutcome::Failed(error) => {
                complete_error(retained, error);
                continue;
            }
        }

        state.sequence = state.sequence.saturating_add(1);
        let sequence = state.sequence;
        retained.sequence = sequence;

        let request = match delay::route_transport_request(
            &retained.request,
            state.delay_strategy.as_ref(),
            state.config.mandatory_flag(),
        ) {
            Ok(request) => request,
            // A delay the compiled strategy cannot route must fail the
            // publication terminally here: publishing it to the original
            // exchange with an `x-delay` header a normal exchange ignores
            // would execute the job immediately.
            Err(error) => {
                complete_error(retained, error);
                continue;
            }
        };

        // The wire-write phase is bounded by the same budget as the confirm
        // phase: min(request deadline, now + confirm timeout). A transport
        // publish future that never resolves must not hold the capacity
        // permit, the byte reservation, and the waiter forever — on expiry
        // the publication fails through the shared deadline-expiry path.
        let write_deadline = retained
            .request
            .deadline
            .min(now + state.config.confirm_timeout);

        state.publishing.insert(sequence, retained);

        let channel_for_pub = Arc::clone(&channel);
        let sequence_for_pub = sequence;
        let mut tagged: PublishFuture = Box::pin(async move {
            let outcome =
                match time::timeout_at(write_deadline, channel_for_pub.publish(request)).await {
                    Ok(result) => WireWriteOutcome::Completed(result),
                    Err(_) => WireWriteOutcome::TimedOut,
                };
            (sequence_for_pub, outcome)
        });

        match tagged.as_mut().now_or_never() {
            Some((seq, result)) => {
                drop(tagged);
                handle_publish_completion(state, seq, result);
                if matches!(state.phase, Phase::Suspended) {
                    state.replay.extend(pending);
                    return;
                }
            }
            None => {
                state.publish_in_flight.push(tagged);
            }
        }
    }
}

fn handle_publish_completion(state: &mut ActorState, sequence: u64, result: WireWriteOutcome) {
    let Some(retained) = state.publishing.remove(&sequence) else {
        return;
    };

    match result {
        WireWriteOutcome::Completed(Ok(receipt)) => {
            if state.config.enables_confirms() {
                let generation = state.generation;
                let deadline = retained
                    .request
                    .deadline
                    .min(time::Instant::now() + state.config.confirm_timeout);
                state.ledger.insert(
                    sequence,
                    InFlightPublish {
                        retained,
                        generation,
                    },
                );
                state.confirmations.push(Box::pin(async move {
                    let result = match time::timeout_at(deadline, receipt.wait()).await {
                        Ok(result) => ConfirmationResult::Completed(result),
                        Err(_) => ConfirmationResult::TimedOut,
                    };
                    (sequence, generation, result)
                }));
            } else {
                let _ = retained.completion.send(Ok(PublishOutcome::Confirmed {
                    message_id: retained.request.properties.message_id.clone(),
                }));
            }
        }
        WireWriteOutcome::TimedOut => {
            // The wire-write phase outlived its bound: fail through the same
            // terminal deadline-expiry path as a publication whose deadline
            // expired at attempt time.
            fail_deadline_expired(retained);
        }
        WireWriteOutcome::Completed(Err(error)) if error.is_recoverable() => {
            state.replay.push_back(retained);
            state.publish_in_flight.clear();
            state.suspend(state.generation);
        }
        WireWriteOutcome::Completed(Err(error)) => {
            complete_error(retained, transport_publish_error(&error));
        }
    }
}

enum DelayTopologyOutcome {
    Ready,
    Failed(PublishError),
}

/// Declares the delay infrastructure the actor's strategy routes this
/// publication through, lazily before the first delayed publish.
async fn ensure_delay_topology(
    state: &mut ActorState,
    channel: &Arc<dyn PublisherChannel>,
    retained: &RetainedPublish,
) -> DelayTopologyOutcome {
    let Some(strategy) = &state.delay_strategy else {
        return DelayTopologyOutcome::Ready;
    };
    let Some(delay_ms) = retained.request.properties.delay_ms else {
        return DelayTopologyOutcome::Ready;
    };
    if delay_ms == 0 {
        return DelayTopologyOutcome::Ready;
    }

    match delay::ensure_delay_topology(
        channel,
        strategy,
        &retained.request.destination,
        delay_ms,
        &mut state.declared_ttl_queues,
    )
    .await
    {
        Ok(()) => DelayTopologyOutcome::Ready,
        Err(error) => DelayTopologyOutcome::Failed(error),
    }
}

fn resolve_confirmation(
    state: &mut ActorState,
    sequence: u64,
    generation: u64,
    result: ConfirmationResult,
) {
    let Some(in_flight) = state.ledger.remove(&sequence) else {
        return;
    };
    if in_flight.generation != generation {
        state.ledger.insert(sequence, in_flight);
        return;
    }

    if matches!(
        &result,
        ConfirmationResult::Completed(Ok(
            PublishConfirmation::Ack(_) | PublishConfirmation::Nack(_)
        ))
    ) {
        state
            .metrics
            .record_confirmation(in_flight.retained.accepted_at.elapsed());
    }

    match result {
        ConfirmationResult::TimedOut => {
            complete_error(
                in_flight.retained,
                PublishError::new(
                    PublishErrorKind::Timeout,
                    "publisher confirmation timed out",
                ),
            );
        }
        ConfirmationResult::Completed(Err(error)) if error.is_recoverable() => {
            // Recoverable errors keep the payload budgeted: the message is
            // re-queued for replay, so its byte reservation travels with it
            // and is released when it reaches a terminal outcome.
            state.replay.push_back(in_flight.retained);
            state.suspend(generation);
        }
        ConfirmationResult::Completed(Err(error)) => {
            complete_error(in_flight.retained, transport_publish_error(&error));
        }
        ConfirmationResult::Completed(Ok(
            PublishConfirmation::Ack(Some(returned)) | PublishConfirmation::Nack(Some(returned)),
        )) => {
            state.metrics.record_return();
            let message_id = in_flight.retained.request.properties.message_id.clone();
            complete_outcome(
                in_flight.retained,
                PublishOutcome::Returned {
                    message_id,
                    reply: ReturnInfo {
                        code: returned.reply_code,
                        text: returned.reply_text,
                        exchange: returned.exchange,
                        routing_key: returned.routing_key,
                    },
                },
            );
        }
        ConfirmationResult::Completed(Ok(PublishConfirmation::Ack(None))) => {
            let message_id = in_flight.retained.request.properties.message_id.clone();
            complete_outcome(in_flight.retained, PublishOutcome::Confirmed { message_id });
        }
        ConfirmationResult::Completed(Ok(PublishConfirmation::Nack(None))) => {
            complete_error(
                in_flight.retained,
                PublishError::new(
                    PublishErrorKind::Nack,
                    "broker negatively acknowledged the message",
                ),
            );
        }
        ConfirmationResult::Completed(Ok(PublishConfirmation::NotRequested)) => {
            complete_error(
                in_flight.retained,
                PublishError::new(
                    PublishErrorKind::Unconfirmed,
                    "publisher confirms were not enabled",
                ),
            );
        }
    }
}

fn complete_outcome(retained: RetainedPublish, outcome: PublishOutcome) {
    let _ = retained.completion.send(Ok(outcome));
}

/// Terminal deadline-expiry path shared by the attempt-time expiry check in
/// [`publish_queue`] and the bounded wire-write phase: resolves the waiter
/// with the typed timeout error. The byte reservation is released when the
/// retained publication is dropped.
fn fail_deadline_expired(retained: RetainedPublish) {
    complete_error(
        retained,
        PublishError::new(PublishErrorKind::Timeout, "publish deadline expired"),
    );
}

fn complete_error(retained: RetainedPublish, error: PublishError) {
    let _ = retained.completion.send(Err(error));
}

fn transport_publish_error(error: &TransportError) -> PublishError {
    PublishError::from_transport(error.clone())
}

async fn wait_for_deadline(deadline: Option<time::Instant>) {
    if let Some(deadline) = deadline {
        time::sleep_until(deadline).await;
    } else {
        future::pending::<()>().await;
    }
}

/// Quiesces pending publications, then closes the channel (issue #194).
///
/// The terminating close must not silently discard publications the caller
/// already accepted: while the publisher is `Ready`, everything still held
/// is attempted on the wire and awaited within a bounded deadline — the
/// publisher's confirm timeout, the same budget a confirmed publish wait or
/// a publisher acquisition gets. Publications that resolve within the window
/// finish with their real outcome; anything that genuinely cannot be
/// attempted or confirmed before the deadline (wedged transport, expired
/// publication deadline, a suspension with no channel) is resolved with a
/// loud [`PublishErrorKind::Closed`] error, never dropped silently —
/// re-buffering callers count it in their dropped-publications total.
///
/// A `Suspended` publisher has no channel, so its replayed publications
/// cannot be attempted at all: they fail immediately instead of waiting for
/// a recovery that `close()` is about to terminate. `FailedPermanent` is in
/// the same situation by definition.
async fn quiesce_and_close(state: &mut ActorState) {
    if matches!(state.phase, Phase::Ready) {
        let deadline = time::Instant::now() + state.config.confirm_timeout;
        let pending = std::mem::take(&mut state.replay);
        publish_queue(state, pending).await;
        while matches!(state.phase, Phase::Ready) && state.has_pending_publications() {
            tokio::select! {
                biased;
                () = time::sleep_until(deadline) => break,
                confirmation = state.confirmations.next(), if !state.confirmations.is_empty() => {
                    if let Some((sequence, generation, result)) = confirmation {
                        resolve_confirmation(state, sequence, generation, result);
                    }
                }
                Some((sequence, result)) = state.publish_in_flight.next(), if !state.publish_in_flight.is_empty() => {
                    handle_publish_completion(state, sequence, result);
                }
            }
        }
    }
    state.fail_all(&PublishError::new(
        PublishErrorKind::Closed,
        "publisher actor was closed before the publication could be attempted",
    ));
    if let Some(channel) = state.channel.take() {
        let _ = tokio::time::timeout(Duration::from_secs(2), channel.close()).await;
    }
}
