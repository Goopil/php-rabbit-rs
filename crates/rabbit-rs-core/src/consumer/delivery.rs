use std::{
    error::Error,
    fmt,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};

use super::{SubscriptionId, actor::ControlCommand};
use crate::pool::ConnectionKey;
use crate::transport::TransportError;

pub use crate::transport::Headers;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MessageId(String);

impl MessageId {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DeliveryState {
    Pending = 0,
    Acked = 2,
    Rejected = 3,
    Lost = 4,
    /// Best-effort: the delivery was auto-acked before dispatch.
    /// Settlement calls return [`ConsumerErrorKind::AlreadySettled`].
    AutoAcked = 5,
}

pub struct Delivery {
    pub id: MessageId,
    pub correlation_id: Option<String>,
    pub subscription: SubscriptionId,
    pub payload: Bytes,
    pub headers: Arc<Headers>,
    pub attempts: u32,
    token: DeliveryToken,
}

impl fmt::Debug for Delivery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Delivery")
            .field("id", &self.id)
            .field("correlation_id", &self.correlation_id)
            .field("subscription", &self.subscription)
            .field("payload_len", &self.payload.len())
            // Header keys only: header values are application payload data
            // and must never surface through Debug output (logs, error
            // contexts, traces).
            .field(
                "header_keys",
                &self.headers.keys().map(String::as_str).collect::<Vec<_>>(),
            )
            .field("attempts", &self.attempts)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl Delivery {
    pub(crate) fn new(
        id: MessageId,
        correlation_id: Option<String>,
        subscription: SubscriptionId,
        payload: Bytes,
        headers: Arc<Headers>,
        attempts: u32,
        token: DeliveryToken,
    ) -> Self {
        Self {
            id,
            correlation_id,
            subscription,
            payload,
            headers,
            attempts,
            token,
        }
    }

    /// Creates a delivery that was already auto-acked to the broker.
    ///
    /// The token is in a terminal [`DeliveryState::AutoAcked`] state; any
    /// settlement call returns [`ConsumerErrorKind::AlreadySettled`].
    #[must_use]
    pub(crate) fn new_auto_acked(
        identity: DeliveryIdentity,
        id: MessageId,
        correlation_id: Option<String>,
        payload: Bytes,
        headers: Arc<Headers>,
        attempts: u32,
    ) -> Self {
        let token = DeliveryToken::new(DeliveryTokenInner::auto_acked(
            identity.clone(),
            id.clone(),
            correlation_id.clone(),
            payload.clone(),
            headers.clone(),
            attempts,
        ));
        Self::new(
            id,
            correlation_id,
            identity.subscription,
            payload,
            headers,
            attempts,
            token,
        )
    }

    #[must_use]
    pub fn state(&self) -> DeliveryState {
        self.token.state()
    }

    /// Returns the AMQP delivery tag for this delivery.
    #[must_use]
    pub fn delivery_tag(&self) -> u64 {
        self.token.inner.delivery_tag
    }

    /// Returns the inner token for batch settlement operations.
    #[must_use]
    pub fn inner_token(&self) -> &Arc<DeliveryTokenInner> {
        self.token.inner()
    }

    /// Acknowledges this delivery exactly once.
    ///
    /// Fire-and-forget: enqueues the settlement command and returns
    /// immediately. The final state is updated asynchronously by the actor.
    /// Settlement errors surface via [`ConsumerHandle::drain_errors`].
    ///
    /// # Errors
    ///
    /// Returns a typed error if the delivery was already settled, the
    /// command channel is full, or the consumer is closed.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn ack(&self) -> Result<(), ConsumerError> {
        self.token
            .try_settle(Settlement::Ack)
            .map_err(map_settle_error)
    }

    /// Releases this delivery immediately or through its delayed publisher.
    ///
    /// Fire-and-forget: enqueues the settlement command and returns
    /// immediately. The final state is updated asynchronously by the actor.
    /// Settlement errors surface via [`ConsumerHandle::drain_errors`].
    ///
    /// # Errors
    ///
    /// Returns a typed error when the delivery was already settled, the
    /// command channel is full, or the consumer is closed.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn release(&self, delay: Duration) -> Result<(), ConsumerError> {
        self.token
            .try_settle(Settlement::Release(delay))
            .map_err(map_settle_error)
    }

    /// Rejects this delivery exactly once with the requested requeue policy.
    ///
    /// Fire-and-forget: enqueues the settlement command and returns
    /// immediately. The final state is updated asynchronously by the actor.
    /// Settlement errors surface via [`ConsumerHandle::drain_errors`].
    ///
    /// # Errors
    ///
    /// Returns a typed error for already settled deliveries, a full command
    /// channel, or a closed consumer.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn reject(&self, requeue: bool) -> Result<(), ConsumerError> {
        self.token
            .try_settle(Settlement::Reject(requeue))
            .map_err(map_settle_error)
    }

    /// Acknowledges this delivery and waits for the core settlement result.
    ///
    /// A successful result means the transport operation completed; AMQP
    /// acknowledgements do not have an individual broker confirmation.
    /// Dropping this future after the command is submitted does not cancel the
    /// core operation.
    ///
    /// # Errors
    ///
    /// Returns a typed error if the delivery is already settling, its
    /// generation is stale, or the core settlement operation fails.
    pub async fn ack_and_wait(&self) -> Result<DeliveryState, ConsumerError> {
        self.token.settle_and_wait(Settlement::Ack, false).await
    }

    /// Releases this delivery and waits for the core settlement result.
    ///
    /// A successful result means the requested transport operation completed;
    /// it is not an individual broker confirmation for an acknowledgement.
    /// Dropping this future after the command is submitted does not cancel the
    /// core operation.
    ///
    /// # Errors
    ///
    /// Returns a typed error if the delivery is already settling, its
    /// generation is stale, or the core settlement operation fails.
    pub async fn release_and_wait(&self, delay: Duration) -> Result<DeliveryState, ConsumerError> {
        self.token
            .settle_and_wait(Settlement::Release(delay), true)
            .await
    }

    /// Rejects this delivery and waits for the core settlement result.
    ///
    /// A successful result means the transport operation completed; AMQP
    /// acknowledgements do not have an individual broker confirmation.
    /// Dropping this future after the command is submitted does not cancel the
    /// core operation.
    ///
    /// # Errors
    ///
    /// Returns a typed error if the delivery is already settling, its
    /// generation is stale, or the core settlement operation fails.
    pub async fn reject_and_wait(&self, requeue: bool) -> Result<DeliveryState, ConsumerError> {
        self.token
            .settle_and_wait(Settlement::Reject(requeue), false)
            .await
    }

    /// Synchronous fire-and-forget acknowledgement.
    ///
    /// Same as [`Self::ack`] but without the async wrapper, suitable for
    /// synchronous FFI callers (e.g. PHP extension) that cannot drive a
    /// future without a runtime. Returns [`SettlementErrorKind`] so the
    /// caller can distinguish backpressure (`ChannelFull`) from terminal
    /// errors and retry accordingly.
    ///
    /// # Errors
    ///
    /// Returns [`SettlementErrorKind::AlreadySettled`], [`SettlementErrorKind::ChannelFull`],
    /// or [`SettlementErrorKind::Closed`].
    pub fn try_ack(&self) -> Result<(), SettlementErrorKind> {
        self.token.try_settle(Settlement::Ack)
    }

    /// Synchronous fire-and-forget release.
    ///
    /// See [`Self::try_ack`] for semantics.
    ///
    /// # Errors
    ///
    /// Returns [`SettlementErrorKind::AlreadySettled`], [`SettlementErrorKind::ChannelFull`],
    /// or [`SettlementErrorKind::Closed`].
    pub fn try_release(&self, delay: Duration) -> Result<(), SettlementErrorKind> {
        self.token.try_settle(Settlement::Release(delay))
    }

    /// Synchronous fire-and-forget reject.
    ///
    /// See [`Self::try_ack`] for semantics.
    ///
    /// # Errors
    ///
    /// Returns [`SettlementErrorKind::AlreadySettled`], [`SettlementErrorKind::ChannelFull`],
    /// or [`SettlementErrorKind::Closed`].
    pub fn try_reject(&self, requeue: bool) -> Result<(), SettlementErrorKind> {
        self.token.try_settle(Settlement::Reject(requeue))
    }
}

/// Maps [`SettlementErrorKind`] to a [`ConsumerError`] for the public API.
fn map_settle_error(kind: SettlementErrorKind) -> ConsumerError {
    match kind {
        SettlementErrorKind::AlreadySettled => ConsumerError::already_settled(),
        SettlementErrorKind::ChannelFull => ConsumerError::new(
            ConsumerErrorKind::SettlementInProgress,
            "settlement command channel is full",
        ),
        SettlementErrorKind::Closed => ConsumerError::closed(),
    }
}

#[derive(Clone)]
pub(crate) struct DeliveryToken {
    inner: Arc<DeliveryTokenInner>,
}

impl DeliveryToken {
    pub(crate) fn new(inner: DeliveryTokenInner) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    pub(crate) fn inner(&self) -> &Arc<DeliveryTokenInner> {
        &self.inner
    }

    fn state(&self) -> DeliveryState {
        match self.inner.state.load(Ordering::Acquire) {
            value if value == DeliveryState::Acked as u8 => DeliveryState::Acked,
            value if value == DeliveryState::Rejected as u8 => DeliveryState::Rejected,
            value if value == DeliveryState::Lost as u8 => DeliveryState::Lost,
            value if value == DeliveryState::AutoAcked as u8 => DeliveryState::AutoAcked,
            _ => DeliveryState::Pending,
        }
    }

    /// Fire-and-forget settlement.
    ///
    /// Performs the `Pending → terminal` CAS directly (Acked/Rejected),
    /// then enqueues the settlement command via `try_send`. Returns
    /// immediately without waiting for the actor to process the settlement.
    ///
    /// The terminal state is set synchronously so that `state()` reflects
    /// the outcome instantly. If the command channel is full, the state
    /// reverts to `Pending` so the caller can retry. If the channel is
    /// closed, the state becomes `Lost`.
    ///
    /// # Errors
    ///
    /// Returns [`SettlementErrorKind::AlreadySettled`] if the CAS fails,
    /// [`SettlementErrorKind::ChannelFull`] if the command channel is full
    /// (state reverts to `Pending` so the caller can retry), or
    /// [`SettlementErrorKind::Closed`] if the command channel is closed
    /// (state becomes `Lost`).
    pub(crate) fn try_settle(&self, settlement: Settlement) -> Result<(), SettlementErrorKind> {
        let terminal = match &settlement {
            Settlement::Release(delay) if delay.is_zero() => DeliveryState::Rejected as u8,
            Settlement::Ack | Settlement::Release(_) => DeliveryState::Acked as u8,
            Settlement::Reject(_) => DeliveryState::Rejected as u8,
        };

        self.inner
            .state
            .compare_exchange(
                DeliveryState::Pending as u8,
                terminal,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| SettlementErrorKind::AlreadySettled)?;

        match self.inner.control.try_send(ControlCommand::Settle {
            token: self.inner.clone(),
            settlement,
            confirmed_release: false,
            completed: None,
            // Measured embedder-side (pop stamp -> now): the adaptive
            // controller's sample must not absorb actor-internal queueing.
            job_latency: self.inner.controller_latency(),
        }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.inner
                    .state
                    .store(DeliveryState::Pending as u8, Ordering::Release);
                Err(SettlementErrorKind::ChannelFull)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.inner
                    .state
                    .store(DeliveryState::Lost as u8, Ordering::Release);
                Err(SettlementErrorKind::Closed)
            }
        }
    }

    async fn settle_and_wait(
        &self,
        settlement: Settlement,
        confirmed_release: bool,
    ) -> Result<DeliveryState, ConsumerError> {
        let terminal = match &settlement {
            Settlement::Release(delay) if delay.is_zero() && !confirmed_release => {
                DeliveryState::Rejected as u8
            }
            Settlement::Ack | Settlement::Release(_) => DeliveryState::Acked as u8,
            Settlement::Reject(_) => DeliveryState::Rejected as u8,
        };

        self.inner
            .state
            .compare_exchange(
                DeliveryState::Pending as u8,
                terminal,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| ConsumerError::already_settled())?;

        let token = self.inner.clone();
        let control = token.control.clone();
        let (completed, result) = oneshot::channel();
        let command = ControlCommand::Settle {
            token: token.clone(),
            settlement,
            confirmed_release,
            job_latency: token.controller_latency(),
            completed: Some(completed),
        };

        // The send task owns the accepted settlement command independently of
        // the caller's future. Cancellation while awaiting the result cannot
        // abandon the delivery between admission and transport settlement.
        drop(tokio::spawn(async move {
            if let Err(error) = control.send(command).await
                && let ControlCommand::Settle {
                    token,
                    completed: Some(completed),
                    ..
                } = error.0
            {
                token
                    .state
                    .store(DeliveryState::Lost as u8, Ordering::Release);
                let _ = completed.send(Err(ConsumerError::closed()));
            }
        }));

        if let Ok(result) = result.await {
            result
        } else {
            self.inner
                .state
                .store(DeliveryState::Lost as u8, Ordering::Release);
            Err(ConsumerError::closed())
        }
    }
}

pub struct DeliveryTokenInner {
    pub(crate) subscription: SubscriptionId,
    pub(crate) connection_key: ConnectionKey,
    pub(crate) generation: u64,
    pub(crate) channel_id: u16,
    pub(crate) delivery_tag: u64,
    pub(crate) message_id: MessageId,
    pub(crate) correlation_id: Option<String>,
    pub(crate) payload: Bytes,
    pub(crate) headers: Arc<Headers>,
    pub(crate) attempts: u32,
    pub(crate) reserved_at: Instant,
    /// Control sender of the originating set actor: settlements ride the
    /// never-gated control channel, not the delivery channel.
    pub(crate) control: mpsc::Sender<ControlCommand>,
    pub(crate) state: AtomicU8,
    pub(crate) settling: AtomicBool,
    /// Wall-clock nanoseconds since [`POPPED_EPOCH`] at the moment the
    /// embedder received the delivery, `0` until then. The adaptive
    /// controller learns the job latency (pop -> ack record) from this stamp:
    /// measuring from `reserved_at` would fold the flume queueing delay into
    /// the signal, and that delay grows with the prefetch window the
    /// controller is trying to size.
    popped_at: AtomicU64,
}

/// Process-start anchor for [`DeliveryTokenInner::popped_at`].
static POPPED_EPOCH: OnceLock<Instant> = OnceLock::new();

fn pop_epoch() -> Instant {
    *POPPED_EPOCH.get_or_init(Instant::now)
}

#[derive(Clone)]
pub(crate) struct DeliveryIdentity {
    pub subscription: SubscriptionId,
    pub connection_key: ConnectionKey,
    pub generation: u64,
    pub channel_id: u16,
    pub delivery_tag: u64,
}

impl DeliveryTokenInner {
    /// Creates a token in the given terminal-or-pending state: `Pending` for
    /// live deliveries (settle commands route through `control`), or
    /// `AutoAcked` for auto-acked deliveries — any settlement attempt then
    /// returns [`ConsumerErrorKind::AlreadySettled`] because the
    /// `Pending → Transitioning` compare-exchange in `settle` fails.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        identity: DeliveryIdentity,
        message_id: MessageId,
        correlation_id: Option<String>,
        payload: Bytes,
        headers: Arc<Headers>,
        attempts: u32,
        state: DeliveryState,
        control: mpsc::Sender<ControlCommand>,
    ) -> Self {
        Self {
            subscription: identity.subscription,
            connection_key: identity.connection_key,
            generation: identity.generation,
            channel_id: identity.channel_id,
            delivery_tag: identity.delivery_tag,
            message_id,
            correlation_id,
            payload,
            headers,
            attempts,
            reserved_at: Instant::now(),
            control,
            state: AtomicU8::new(state as u8),
            settling: AtomicBool::new(false),
            popped_at: AtomicU64::new(0),
        }
    }

    /// Stamps the wall-clock moment the embedder received this delivery.
    /// Called from the hand-off paths in `set.rs` (embedder thread); read by
    /// the actor at ack-record time.
    pub(crate) fn mark_popped(&self) {
        let nanos = u64::try_from(Instant::now().duration_since(pop_epoch()).as_nanos())
            .unwrap_or(u64::MAX);
        self.popped_at.store(nanos, Ordering::Release);
    }

    /// The job latency for the adaptive controller: ack-record time minus the
    /// pop stamp, falling back to the dispatch-to-now span for tokens that
    /// never travelled through a pop (defensive; tokens are only obtainable
    /// through pop paths).
    pub(crate) fn controller_latency(&self) -> Duration {
        let nanos = self.popped_at.load(Ordering::Acquire);
        if nanos == 0 {
            return self.reserved_at.elapsed();
        }
        let Some(popped) = pop_epoch().checked_add(Duration::from_nanos(nanos)) else {
            return self.reserved_at.elapsed();
        };
        Instant::now()
            .checked_duration_since(popped)
            .unwrap_or_default()
    }

    pub(crate) fn pending(
        identity: DeliveryIdentity,
        message_id: MessageId,
        correlation_id: Option<String>,
        payload: Bytes,
        headers: Arc<Headers>,
        attempts: u32,
        control: mpsc::Sender<ControlCommand>,
    ) -> Self {
        Self::new(
            identity,
            message_id,
            correlation_id,
            payload,
            headers,
            attempts,
            DeliveryState::Pending,
            control,
        )
    }

    pub(crate) fn auto_acked(
        identity: DeliveryIdentity,
        message_id: MessageId,
        correlation_id: Option<String>,
        payload: Bytes,
        headers: Arc<Headers>,
        attempts: u32,
    ) -> Self {
        Self::new(
            identity,
            message_id,
            correlation_id,
            payload,
            headers,
            attempts,
            DeliveryState::AutoAcked,
            mpsc::channel(1).0,
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Settlement {
    Ack,
    Release(Duration),
    Reject(bool),
}

pub(crate) type SettlementCompletion = oneshot::Sender<Result<DeliveryState, ConsumerError>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsumerErrorKind {
    Closed,
    StaleGeneration,
    /// A composite consumer lost one of its broker sources (its set was
    /// replaced by a recovery generation). The signal surfaces once; the
    /// caller should re-fetch the consumer from the pool to resume
    /// deliveries from that broker.
    SourceReplaced,
    AlreadySettled,
    AlreadySettling,
    SettlementInProgress,
    Transport,
    Publish,
    MissingPublisher,
    InvalidSubscription,
    MaxAttempts,
    /// A release delay no compiled delay strategy can honor (e.g. a delay
    /// beyond the largest TTL bucket). The delivery is settled terminally —
    /// it is never redelivered in a loop.
    InvalidDelay,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsumerError {
    kind: ConsumerErrorKind,
    message: String,
    /// The wrapped transport failure, when the error originates from one.
    /// Carrying it keeps the transport classification (recoverability)
    /// available to callers that route the error through recovery, instead of
    /// flattening a permanent cause into a retryable message string.
    transport_source: Option<TransportError>,
}

impl ConsumerError {
    pub(crate) fn new(kind: ConsumerErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            transport_source: None,
        }
    }

    /// Wraps a transport failure: the classification (kind, recoverability)
    /// travels with the error so recovery can honor a permanent cause.
    pub(crate) fn from_transport(error: TransportError) -> Self {
        let message = error.to_string();
        Self {
            kind: ConsumerErrorKind::Transport,
            message,
            transport_source: Some(error),
        }
    }

    /// The wrapped transport failure, when this error carries one.
    #[must_use]
    pub fn transport_source(&self) -> Option<&TransportError> {
        self.transport_source.as_ref()
    }

    pub(crate) fn closed() -> Self {
        Self::new(ConsumerErrorKind::Closed, "consumer set is closed")
    }

    pub(crate) fn already_settled() -> Self {
        Self::new(
            ConsumerErrorKind::AlreadySettled,
            "delivery token is already terminal or transitioning",
        )
    }

    #[must_use]
    pub const fn kind(&self) -> ConsumerErrorKind {
        self.kind
    }
}

impl fmt::Display for ConsumerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ConsumerError {}

/// Classification of a fire-and-forget settlement failure at the token level.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettlementErrorKind {
    /// The delivery was already settled (CAS failed).
    AlreadySettled,
    /// The actor's command channel is full.
    ChannelFull,
    /// The actor's command channel is closed.
    Closed,
}

/// Error recorded by the actor when a settlement fails asynchronously.
#[derive(Clone, Debug)]
pub struct SettlementError {
    /// The AMQP delivery tag that failed to settle.
    pub delivery_tag: u64,
    /// The subscription that owns the delivery.
    pub subscription: SubscriptionId,
    /// The kind of consumer error that caused the settlement failure.
    pub kind: ConsumerErrorKind,
    /// Human-readable error message.
    pub message: String,
}
