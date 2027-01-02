use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};

use super::{
    ConsumerError, ConsumerErrorKind, Delivery, DeliveryTokenInner, PrefetchStat, SettlementError,
    SettlementErrorKind, SubscriptionId, SubscriptionPolicy,
    actor::{ConsumerCommand, ControlCommand, run_actor},
    attempts::DEFAULT_MAX_ATTEMPTS_NON_ZERO,
};
use crate::{
    config::PrefetchConfig,
    metrics::{Metrics, MetricsSnapshot},
    pool::ConnectionKey,
    publisher::{Destination, PublisherHandle},
    topology::delay::DelayStrategy,
    transport::{ConsumerChannel, ConsumerRequest, DeliveryStream, TransportError},
};

const COMMAND_CAPACITY: usize = 256;
const BUFFER_CAPACITY_MULTIPLIER: usize = 2;
/// Upper bound on retained settlement errors. When full, the actor drops the
/// oldest errors instead of blocking — the consumer loop must never stall
/// waiting for the embedder to call `drain_errors`.
const ERROR_CHANNEL_CAPACITY: usize = 256;
const LOOKAHEAD_METADATA_FLOOR: u64 = 1024 * 1024;
const MAX_LOOKAHEAD_HEADER_DEPTH: usize = 32;

/// Reason a reliable TTL subscription is paused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PauseReason {
    /// The reliable consumer source ended or reported an error.
    SourceUnavailable,
    /// The delayed publication failed or exhausted its retry budget.
    Publish,
    /// No publisher is available for the delayed release.
    MissingPublisher,
    /// The bounded source lookahead cannot accept another delivery.
    SourceCapacity,
}

/// Current process-local incident for one paused subscription.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PausedSubscription {
    /// The configured subscription identifier.
    pub subscription: SubscriptionId,
    /// The failure category, without broker response text.
    pub kind: PauseReason,
    /// Fixed, sanitized reason for operator diagnosis.
    pub cause: super::PauseCause,
    /// Hash of a nonempty producer-provided message ID, if present.
    pub message_id_sha256: Option<String>,
    /// Delivery tag, scoped to this consumer generation.
    pub delivery_tag: u64,
    /// Connection generation that owns the delivery tag.
    pub generation: u64,
}

pub struct Subscription {
    pub(crate) id: SubscriptionId,
    pub(crate) connection_key: ConnectionKey,
    pub(crate) generation: u64,
    pub(crate) channel_id: u16,
    pub(crate) queue: String,
    pub(crate) prefetch: PrefetchConfig,
    pub(crate) policy: SubscriptionPolicy,
    pub(crate) early_ack: bool,
    pub(crate) no_ack: bool,
    pub(crate) max_buffered_bytes: u64,
    pub(crate) max_attempts: Option<NonZeroU32>,
    pub(crate) dead_letter: bool,
    pub(crate) channel: Arc<dyn ConsumerChannel>,
    pub(crate) publisher: Option<PublisherHandle>,
    pub(crate) destination: Option<Destination>,
    pub(crate) delay_strategy: Option<DelayStrategy>,
}

impl Subscription {
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        connection_key: ConnectionKey,
        queue: impl Into<String>,
        channel: Arc<dyn ConsumerChannel>,
    ) -> Self {
        Self {
            id: SubscriptionId::new(id),
            connection_key,
            generation: 1,
            channel_id: 1,
            queue: queue.into(),
            prefetch: PrefetchConfig::Fixed(16),
            policy: SubscriptionPolicy::new(1),
            early_ack: false,
            no_ack: false,
            max_buffered_bytes: 64 * 1024 * 1024,
            max_attempts: Some(DEFAULT_MAX_ATTEMPTS_NON_ZERO),
            dead_letter: false,
            channel,
            publisher: None,
            destination: None,
            delay_strategy: None,
        }
    }

    /// Sets a fixed prefetch policy for the subscription.
    #[must_use]
    pub const fn prefetch(mut self, prefetch: u16) -> Self {
        self.prefetch = PrefetchConfig::Fixed(prefetch);
        self
    }

    /// Sets the full prefetch policy (fixed or adaptive).
    #[must_use]
    pub const fn prefetch_config(mut self, prefetch: PrefetchConfig) -> Self {
        self.prefetch = prefetch;
        self
    }

    /// The prefetch applied to the channel when the subscription starts.
    #[must_use]
    pub const fn initial_prefetch(&self) -> u16 {
        self.prefetch.initial_value()
    }

    #[must_use]
    pub const fn channel_id(mut self, channel_id: u16) -> Self {
        self.channel_id = channel_id;
        self
    }

    #[must_use]
    pub const fn generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    #[must_use]
    pub const fn policy(mut self, policy: SubscriptionPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Enables or disables early-ACK best-effort mode.
    ///
    /// When `true`, deliveries are auto-acked to the broker before dispatch
    /// and presented with [`DeliveryState::AutoAcked`].
    #[must_use]
    pub const fn early_ack(mut self, early_ack: bool) -> Self {
        self.early_ack = early_ack;
        self
    }

    /// Enables or disables broker-side `no_ack` mode.
    ///
    /// When `true`, the broker auto-acks deliveries internally — no ack frames
    /// are sent from the consumer. Requires `early_ack=true` and
    /// `best_effort=true` at the configuration layer to preserve at-least-once
    /// semantics as an opt-in.
    #[must_use]
    pub const fn no_ack(mut self, no_ack: bool) -> Self {
        self.no_ack = no_ack;
        self
    }

    #[must_use]
    pub const fn max_buffered_bytes(mut self, max: u64) -> Self {
        self.max_buffered_bytes = max;
        self
    }

    /// Sets the maximum resolved delivery attempts per message. Deliveries
    /// above the cap are settled terminally instead of being dispatched.
    #[must_use]
    pub const fn max_attempts(mut self, max_attempts: Option<NonZeroU32>) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    /// Declares whether the subscription's queue is bound to a dead-letter
    /// exchange. When `true`, poison deliveries are rejected with
    /// `requeue=false` so the broker routes them to the DLX; when `false`,
    /// the explicit ack-and-log policy applies.
    #[must_use]
    pub const fn dead_letter(mut self, dead_letter: bool) -> Self {
        self.dead_letter = dead_letter;
        self
    }

    /// Assigns the publisher and destination for delayed releases.
    ///
    /// For reliable TTL, the publisher must use confirms and mandatory
    /// routing with the same delay plan. The caller must also ensure it uses
    /// the subscription's broker and vhost; this is not checked here.
    #[must_use]
    pub fn delayed_publisher(
        mut self,
        publisher: PublisherHandle,
        destination: Destination,
    ) -> Self {
        self.publisher = Some(publisher);
        self.destination = Some(destination);
        self
    }

    #[must_use]
    pub fn delay_strategy(mut self, strategy: DelayStrategy) -> Self {
        self.delay_strategy = Some(strategy);
        self
    }
}

pub struct ConsumerSet;

fn validate_reliable_publishers(subscriptions: &[Subscription]) -> Result<(), ConsumerError> {
    for subscription in subscriptions {
        let (Some(DelayStrategy::TtlBuckets(plan)), Some(publisher)) =
            (&subscription.delay_strategy, &subscription.publisher)
        else {
            continue;
        };
        if plan.expires() {
            continue;
        }
        if !publisher.confirms_and_mandatory() {
            return Err(ConsumerError::new(
                ConsumerErrorKind::InvalidSubscription,
                "reliable TTL requires a publisher with confirms and mandatory routing",
            ));
        }
        if !publisher.has_reliable_delay_plan(plan) {
            return Err(ConsumerError::new(
                ConsumerErrorKind::InvalidSubscription,
                "reliable TTL requires a publisher with the same delay plan",
            ));
        }
    }
    Ok(())
}

impl ConsumerSet {
    /// Configures the consumer set with a metrics registry shared by its caller.
    ///
    /// # Errors
    ///
    /// Returns a typed transport error when `QoS` or consumer registration fails.
    pub async fn spawn_with_metrics(
        subscriptions: Vec<Subscription>,
        metrics: Metrics,
    ) -> Result<ConsumerSetHandle, ConsumerError> {
        let generation = subscriptions.first().map_or(1, |s| s.generation);
        Self::spawn_with_generation(subscriptions, metrics, generation).await
    }

    async fn spawn_with_generation(
        subscriptions: Vec<Subscription>,
        metrics: Metrics,
        generation: u64,
    ) -> Result<ConsumerSetHandle, ConsumerError> {
        let reliable = subscriptions.iter().any(|subscription| {
            matches!(&subscription.delay_strategy, Some(DelayStrategy::TtlBuckets(plan)) if !plan.expires())
        });
        if reliable {
            let mut ids = HashSet::with_capacity(subscriptions.len());
            if subscriptions
                .iter()
                .any(|subscription| !ids.insert(&subscription.id))
            {
                return Err(ConsumerError::new(
                    ConsumerErrorKind::InvalidSubscription,
                    "reliable TTL requires unique subscription IDs",
                ));
            }
        }
        if subscriptions.iter().any(|subscription| {
            matches!(&subscription.delay_strategy, Some(DelayStrategy::TtlBuckets(plan)) if !plan.expires())
                && (subscription.early_ack || subscription.no_ack || match subscription.prefetch {
                    PrefetchConfig::Fixed(value) => value == 0,
                    PrefetchConfig::Adaptive { initial, min, max, target_buffer } => {
                        min == 0 || max < min || initial < min || initial > max || target_buffer.is_zero()
                    }
                })
        }) {
            return Err(ConsumerError::new(
                ConsumerErrorKind::InvalidSubscription,
                "reliable TTL requires manual acknowledgement and valid nonzero prefetch",
            ));
        }
        validate_reliable_publishers(&subscriptions)?;
        let total_prefetch: u64 = subscriptions
            .iter()
            .map(|subscription| u64::from(subscription.prefetch.ceiling()))
            .sum();
        // Two bounded command channels: the per-subscription pumps push
        // deliveries on the incoming channel, while settlements and stats
        // ride a dedicated control channel the actor always drains — a
        // saturated `pending_incoming` can gate deliveries but never starve
        // control commands (audit 2026-09-14 #1, same lesson as the close
        // watch signal).
        let (incoming_tx, incoming_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (control_tx, control_rx) = mpsc::channel(COMMAND_CAPACITY);
        let (qos_txs, sources) = build_sources(&subscriptions).await?;

        // With prefetch >= 128 the flume holds >= 256, so `try_next_batch(256)`
        // can fill a complete batch in one call. The actor-side dispatch stops
        // when the flume is full, so this capacity is also the natural
        // handoff window between the actor and the consumer.
        let buffer_size =
            usize::try_from(total_prefetch).unwrap_or(usize::MAX) * BUFFER_CAPACITY_MULTIPLIER;
        let (buffer_tx, buffer_rx) =
            flume::bounded::<Result<Delivery, ConsumerError>>(buffer_size.max(1));
        let (error_tx, error_rx) = flume::bounded::<SettlementError>(ERROR_CHANNEL_CAPACITY);
        let dispatch_notify = Arc::new(Notify::new());
        // Drop-close and explicit `close()` both use a dedicated watch signal
        // instead of the shared command channel: a saturated command channel
        // must never be able to discard a close request and leak the actor
        // with its broker subscriptions. The explicit close registers its
        // completion in a slot the actor resolves after closing the channels,
        // so `close()` keeps reporting an actor that died before closing.
        let (close_tx, close_rx) = watch::channel(false);
        let close_completion: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::new(Mutex::new(None));

        let actor = run_actor(
            subscriptions,
            incoming_rx,
            control_rx,
            control_tx.clone(),
            buffer_tx,
            error_tx,
            // The actor keeps its own receiver for drop-oldest; the handle
            // drains through the original receiver below.
            error_rx.clone(),
            metrics.clone(),
            dispatch_notify.clone(),
            close_rx.clone(),
            close_completion.clone(),
            // `pending_incoming` must absorb every delivery the pumps can
            // push for one full prefetch cycle: flat `COMMAND_CAPACITY` would
            // shed under high prefetch. The control channel itself stays flat
            // `COMMAND_CAPACITY` (see above).
            usize::try_from(total_prefetch)
                .unwrap_or(usize::MAX)
                .max(COMMAND_CAPACITY),
            qos_txs,
        );
        let (finished_tx, finished_rx) = watch::channel(false);
        tokio::spawn(async move {
            actor.await;
            let _ = finished_tx.send(true);
        });
        for spec in sources {
            spawn_source(
                spec,
                incoming_tx.clone(),
                control_tx.clone(),
                close_rx.clone(),
            );
        }

        Ok(ConsumerSetHandle {
            control: control_tx,
            buffer_rx,
            error_rx,
            metrics,
            closed: Arc::new(AtomicBool::new(false)),
            dispatch_notify,
            generation,
            pending_error: Arc::new(Mutex::new(None)),
            close_tx: Arc::new(close_tx),
            close_completion,
            close_finished: finished_rx,
        })
    }
}

/// One pump input bundle: the subscription parts its pump task owns.
struct SourceSpec {
    id: SubscriptionId,
    stream: Box<dyn DeliveryStream>,
    channel: Arc<dyn ConsumerChannel>,
    consumer_tag: String,
    queue: String,
    no_ack: bool,
    qos_rx: watch::Receiver<Option<u16>>,
    admission: Option<Arc<Semaphore>>,
    lookahead_capacity: usize,
    lookahead_bytes: u64,
}

/// Sets `QoS`, registers the consumer, and creates the per-subscription resize
/// watch. The actor's adaptive controller publishes window changes on that
/// watch; each pump performs the cancel + re-consume sequence on its own
/// stream. On transport failure every already-configured channel is closed
/// before the error propagates.
async fn build_sources(
    subscriptions: &[Subscription],
) -> Result<
    (
        HashMap<SubscriptionId, watch::Sender<Option<u16>>>,
        Vec<SourceSpec>,
    ),
    ConsumerError,
> {
    let mut qos_txs: HashMap<SubscriptionId, watch::Sender<Option<u16>>> =
        HashMap::with_capacity(subscriptions.len());
    let mut sources: Vec<SourceSpec> = Vec::with_capacity(subscriptions.len());
    for subscription in subscriptions {
        if let Err(error) = subscription
            .channel
            .set_qos(subscription.prefetch.initial_value())
            .await
        {
            close_subscription_channels(subscriptions).await;
            return Err(ConsumerError::from_transport(error));
        }
        let stream = match subscription
            .channel
            .consume(ConsumerRequest {
                queue: subscription.queue.clone(),
                consumer_tag: format!("rabbit-rs.{}", subscription.id.as_str()),
                exclusive: false,
                no_ack: subscription.no_ack,
            })
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                close_subscription_channels(subscriptions).await;
                return Err(ConsumerError::from_transport(error));
            }
        };
        let (qos_tx, qos_rx) = watch::channel(Some(subscription.prefetch.initial_value()));
        qos_txs.insert(subscription.id.clone(), qos_tx);
        sources.push(SourceSpec {
            id: subscription.id.clone(),
            stream,
            channel: Arc::clone(&subscription.channel),
            consumer_tag: format!("rabbit-rs.{}", subscription.id.as_str()),
            queue: subscription.queue.clone(),
            no_ack: subscription.no_ack,
            qos_rx,
            admission: matches!(&subscription.delay_strategy, Some(DelayStrategy::TtlBuckets(plan)) if !plan.expires())
                .then(|| Arc::new(Semaphore::new(usize::from(subscription.prefetch.ceiling())))),
            lookahead_capacity: usize::from(subscription.prefetch.ceiling()),
            lookahead_bytes: subscription.max_buffered_bytes,
        });
    }
    Ok((qos_txs, sources))
}

fn spawn_source(
    spec: SourceSpec,
    incoming_tx: mpsc::Sender<ConsumerCommand>,
    control_tx: mpsc::Sender<ControlCommand>,
    mut close_rx: watch::Receiver<bool>,
) {
    if spec.admission.is_some() {
        tokio::spawn(run_reliable_source(spec, incoming_tx, control_tx, close_rx));
        return;
    }
    let SourceSpec {
        id: subscription,
        mut stream,
        channel,
        consumer_tag,
        queue,
        no_ack,
        mut qos_rx,
        admission,
        lookahead_capacity: _,
        lookahead_bytes: _,
    } = spec;
    tokio::spawn(async move {
        // A pending resize: the adaptive controller changed the window and
        // the tag was cancelled. The old stream drains its in-flight
        // deliveries (they stay ackable on the channel), then ends; the
        // `None` triggers the re-consume with the new window.
        let mut pending_qos: Option<u16> = None;
        // Once the actor is gone the watch sender is dropped; `changed()`
        // then returns `Err` immediately, which would spin this loop. Park
        // the resize arm instead — close terminates the pump through the
        // command channel.
        let mut actor_alive = true;
        let mut permit = None;
        loop {
            tokio::select! {
                changed = close_rx.changed() => {
                    if changed.is_err() || *close_rx.borrow() { return; }
                }
                acquired = async { admission.as_ref().expect("guarded admission").clone().acquire_owned().await }, if admission.is_some() && permit.is_none() => {
                    let Ok(acquired) = acquired else { return; };
                    permit = Some(acquired);
                }
                result = stream.next(), if admission.is_none() || permit.is_some() => {
                    let Some(result) = result else {
                        let Some(value) = pending_qos.take() else {
                            // Unexpected stream termination: the subscription
                            // is dead (connection lost, channel closed).
                            // Surface one terminal error so `next()` unblocks
                            // instead of parking forever.
                            report_source_error(&incoming_tx, &subscription, "consumer delivery stream ended").await;
                            return;
                        };
                        if qos_rx.borrow().is_none() {
                            return;
                        }
                        // Deliberate cancellation: apply the new window and
                        // re-subscribe. In-flight deliveries were drained
                        // above; nothing is requeued or lost.
                        if let Err(error) = channel.set_qos(value).await {
                            report_source_error(&incoming_tx, &subscription, format!("adaptive prefetch resize set_qos failed: {error}")).await;
                            return;
                        }
                        if qos_rx.borrow().is_none() {
                            return;
                        }
                        match channel
                            .consume(ConsumerRequest {
                                queue: queue.clone(),
                                consumer_tag: consumer_tag.clone(),
                                exclusive: false,
                                no_ack,
                            })
                            .await
                        {
                            Ok(new_stream) => stream = new_stream,
                            Err(error) => {
                                report_source_error(&incoming_tx, &subscription, format!("adaptive prefetch re-consume failed: {error}")).await;
                                return;
                            }
                        }
                        continue;
                    };
                    if incoming_tx
                        .send(ConsumerCommand::Incoming {
                            subscription: subscription.clone(),
                            result,
                            permit: permit.take(),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                changed = qos_rx.changed(), if actor_alive => {
                    if changed.is_err() {
                        actor_alive = false;
                        continue;
                    }
                    let value = *qos_rx.borrow_and_update();
                    let Some(value) = value else {
                        if pending_qos.is_none()
                            && let Err(error) = channel.cancel(&consumer_tag).await
                        {
                            report_source_error(&incoming_tx, &subscription, format!("subscription pause cancel failed: {error}")).await;
                        }
                        return;
                    };
                    if pending_qos.is_none() {
                        // First resize request of the cycle: stop the broker
                        // from dispatching further deliveries to the old tag.
                        if let Err(error) = channel.cancel(&consumer_tag).await {
                            report_source_error(&incoming_tx, &subscription, format!("adaptive prefetch cancel failed: {error}")).await;
                            return;
                        }
                    }
                    pending_qos = Some(value);
                }
            }
        }
    });
}

async fn run_reliable_source(
    spec: SourceSpec,
    incoming_tx: mpsc::Sender<ConsumerCommand>,
    control_tx: mpsc::Sender<ControlCommand>,
    mut close_rx: watch::Receiver<bool>,
) {
    let SourceSpec {
        id: subscription,
        mut stream,
        channel,
        consumer_tag,
        queue,
        no_ack,
        mut qos_rx,
        admission,
        lookahead_capacity,
        lookahead_bytes,
    } = spec;
    let admission = admission.expect("reliable source has admission");
    let mut buffered = VecDeque::<(crate::transport::Delivery, u64)>::new();
    let mut buffered_bytes = 0_u64;
    let mut metadata_bytes = 0_u64;
    let metadata_limit = lookahead_bytes.max(LOOKAHEAD_METADATA_FLOOR);
    let mut permit = None;
    let mut pending_qos = None;
    let mut stream_ended = false;
    let mut actor_alive = true;

    loop {
        if stream_ended && buffered.is_empty() {
            let Some(value) = pending_qos.take() else {
                return;
            };
            let Some(new_stream) = resize_reliable_source(
                &channel,
                ConsumerRequest {
                    queue: queue.clone(),
                    consumer_tag: consumer_tag.clone(),
                    exclusive: false,
                    no_ack,
                },
                &qos_rx,
                &control_tx,
                &subscription,
                &mut close_rx,
                value,
            )
            .await
            else {
                return;
            };
            stream = new_stream;
            stream_ended = false;
            continue;
        }

        tokio::select! {
            biased;
            changed = close_rx.changed() => {
                if changed.is_err() || *close_rx.borrow() { return; }
            }
            changed = qos_rx.changed(), if actor_alive => {
                if changed.is_err() { actor_alive = false; continue; }
                let value = *qos_rx.borrow_and_update();
                if !update_reliable_qos(&channel, &consumer_tag, &control_tx, &subscription, &mut close_rx, &mut pending_qos, value).await {
                    return;
                }
            }
            acquired = admission.clone().acquire_owned(), if permit.is_none() => {
                let Ok(acquired) = acquired else { return; };
                permit = Some(acquired);
            }
            slot = incoming_tx.reserve(), if permit.is_some() && !buffered.is_empty() => {
                let Ok(slot) = slot else { return; };
                let (delivery, metadata) = buffered.pop_front().expect("guarded buffered delivery");
                buffered_bytes = buffered_bytes.saturating_sub(u64::try_from(delivery.payload.len()).unwrap_or(u64::MAX));
                metadata_bytes = metadata_bytes.saturating_sub(metadata);
                slot.send(ConsumerCommand::Incoming {
                    subscription: subscription.clone(), result: Ok(delivery), permit: permit.take(),
                });
            }
            result = stream.next(), if !stream_ended => match result {
                Some(Ok(delivery)) => {
                    let bytes = u64::try_from(delivery.payload.len()).unwrap_or(u64::MAX);
                    let metadata = lookahead_metadata_size(&delivery, metadata_limit.saturating_sub(metadata_bytes));
                    if buffered.len() >= lookahead_capacity || bytes > lookahead_bytes.saturating_sub(buffered_bytes) || metadata.is_none() {
                        pause_reliable_overflow(&channel, &consumer_tag, &control_tx, &mut close_rx, subscription.clone(), delivery.delivery_tag).await;
                        return;
                    }
                    buffered_bytes += bytes;
                    let metadata = metadata.expect("checked metadata budget");
                    metadata_bytes += metadata;
                    buffered.push_back((delivery, metadata));
                }
                None if pending_qos.is_some() => { stream_ended = true; }
                Some(Err(_)) | None => {
                    report_reliable_source_error(&control_tx, &subscription).await;
                    return;
                }
            }
        }
    }
}

async fn update_reliable_qos(
    channel: &Arc<dyn ConsumerChannel>,
    consumer_tag: &str,
    control_tx: &mpsc::Sender<ControlCommand>,
    subscription: &SubscriptionId,
    close_rx: &mut watch::Receiver<bool>,
    pending_qos: &mut Option<u16>,
    value: Option<u16>,
) -> bool {
    if pending_qos.is_none() {
        match cancel_reliable_source(channel, consumer_tag, close_rx).await {
            Some(Ok(())) => {}
            Some(Err(_)) => {
                report_reliable_source_error(control_tx, subscription).await;
                return false;
            }
            None => return false,
        }
    }
    if let Some(value) = value {
        *pending_qos = Some(value);
        true
    } else {
        false
    }
}

async fn pause_reliable_overflow(
    channel: &Arc<dyn ConsumerChannel>,
    consumer_tag: &str,
    control_tx: &mpsc::Sender<ControlCommand>,
    close_rx: &mut watch::Receiver<bool>,
    subscription: SubscriptionId,
    delivery_tag: u64,
) {
    let sent = tokio::select! {
        _ = close_rx.changed() => return,
        result = control_tx.send(ControlCommand::SourceCapacity {
            subscription: subscription.clone(),
            delivery_tag,
        }) => result.is_ok(),
    };
    if sent && let Some(Err(_)) = cancel_reliable_source(channel, consumer_tag, close_rx).await {
        report_reliable_source_error(control_tx, &subscription).await;
    }
}

async fn cancel_reliable_source(
    channel: &Arc<dyn ConsumerChannel>,
    consumer_tag: &str,
    close_rx: &mut watch::Receiver<bool>,
) -> Option<crate::transport::TransportResult<()>> {
    tokio::select! {
        biased;
        _ = close_rx.changed() => None,
        result = channel.cancel(consumer_tag) => Some(result),
    }
}

fn lookahead_metadata_size(delivery: &crate::transport::Delivery, limit: u64) -> Option<u64> {
    let mut remaining = limit;
    charge_metadata(&mut remaining, delivery.exchange.capacity())?;
    charge_metadata(&mut remaining, delivery.routing_key.capacity())?;
    for text in [&delivery.message_id, &delivery.correlation_id]
        .into_iter()
        .flatten()
    {
        charge_metadata(&mut remaining, text.capacity())?;
    }
    charge_header_table(&delivery.headers, &mut remaining, 0)?;
    Some(limit - remaining)
}

fn charge_metadata(remaining: &mut u64, bytes: usize) -> Option<()> {
    *remaining = remaining.checked_sub(u64::try_from(bytes).unwrap_or(u64::MAX))?;
    Some(())
}

fn charge_header_table(
    headers: &crate::transport::Headers,
    remaining: &mut u64,
    depth: usize,
) -> Option<()> {
    if depth > MAX_LOOKAHEAD_HEADER_DEPTH {
        return None;
    }
    for (key, value) in headers {
        charge_metadata(remaining, key.capacity().saturating_add(128))?;
        charge_header_value(value, remaining, depth + 1)?;
    }
    Some(())
}

fn charge_header_value(
    value: &crate::transport::HeaderValue,
    remaining: &mut u64,
    depth: usize,
) -> Option<()> {
    use crate::transport::HeaderValue;
    if depth > MAX_LOOKAHEAD_HEADER_DEPTH {
        return None;
    }
    charge_metadata(remaining, std::mem::size_of::<HeaderValue>())?;
    match value {
        HeaderValue::Binary(bytes) => charge_metadata(remaining, bytes.len())?,
        HeaderValue::Array(values) => {
            charge_metadata(
                remaining,
                values
                    .capacity()
                    .saturating_mul(std::mem::size_of::<HeaderValue>()),
            )?;
            for value in values {
                charge_header_value(value, remaining, depth + 1)?;
            }
        }
        HeaderValue::Table(headers) => charge_header_table(headers, remaining, depth + 1)?,
        HeaderValue::Void
        | HeaderValue::Boolean(_)
        | HeaderValue::Integer(_)
        | HeaderValue::Double(_)
        | HeaderValue::Decimal { .. } => {}
    }
    Some(())
}

async fn resize_reliable_source(
    channel: &Arc<dyn ConsumerChannel>,
    request: ConsumerRequest,
    qos_rx: &watch::Receiver<Option<u16>>,
    control_tx: &mpsc::Sender<ControlCommand>,
    subscription: &SubscriptionId,
    close_rx: &mut watch::Receiver<bool>,
    value: u16,
) -> Option<Box<dyn DeliveryStream>> {
    if qos_rx.borrow().is_none() {
        return None;
    }
    let qos = tokio::select! {
        _ = close_rx.changed() => return None,
        result = channel.set_qos(value) => result,
    };
    if qos.is_err() {
        report_reliable_source_error(control_tx, subscription).await;
        return None;
    }
    if qos_rx.borrow().is_none() {
        return None;
    }
    let result = tokio::select! {
        _ = close_rx.changed() => return None,
        result = channel.consume(request) => result,
    };
    if let Ok(stream) = result {
        Some(stream)
    } else {
        report_reliable_source_error(control_tx, subscription).await;
        None
    }
}

async fn report_reliable_source_error(
    control_tx: &mpsc::Sender<ControlCommand>,
    subscription: &SubscriptionId,
) {
    let _ = control_tx
        .send(ControlCommand::SourceUnavailable {
            subscription: subscription.clone(),
        })
        .await;
}

async fn report_source_error(
    incoming_tx: &mpsc::Sender<ConsumerCommand>,
    subscription: &SubscriptionId,
    message: impl Into<String>,
) {
    let _ = incoming_tx
        .send(ConsumerCommand::Incoming {
            subscription: subscription.clone(),
            result: Err(TransportError::connection(message)),
            permit: None,
        })
        .await;
}

async fn close_subscription_channels(subscriptions: &[Subscription]) {
    for subscription in subscriptions {
        let _ = subscription.channel.close().await;
    }
}

/// Maps a control-channel failure to the settlement error kind
/// (shared by the set handle and the composite router).
pub(crate) fn map_try_send_error(
    error: &mpsc::error::TrySendError<ControlCommand>,
) -> SettlementErrorKind {
    match error {
        mpsc::error::TrySendError::Full(_) => SettlementErrorKind::ChannelFull,
        mpsc::error::TrySendError::Closed(_) => SettlementErrorKind::Closed,
    }
}

/// A handle to one per-broker consumer set.
///
/// Deliveries handed out by this handle carry tokens that route settlements
/// back to this set's actor, so acknowledgements always reach the broker
/// connection the delivery came from. Use [`super::ConsumerHandle`] to merge
/// several per-broker sets into one multi-broker consumer.
#[derive(Clone, Debug)]
pub struct ConsumerSetHandle {
    control: mpsc::Sender<ControlCommand>,
    buffer_rx: flume::Receiver<Result<Delivery, ConsumerError>>,
    error_rx: flume::Receiver<SettlementError>,
    metrics: Metrics,
    closed: Arc<AtomicBool>,
    dispatch_notify: Arc<Notify>,
    generation: u64,
    pending_error: Arc<Mutex<Option<ConsumerError>>>,
    close_tx: Arc<watch::Sender<bool>>,
    close_completion: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    close_finished: watch::Receiver<bool>,
}

impl ConsumerSetHandle {
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns whether this set has been closed (explicitly or by dropping
    /// every handle). A closed set fails deliveries; caches must never serve
    /// one.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl Drop for ConsumerSetHandle {
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // The watch signal is synchronous and cannot be discarded by command
        // backpressure, unlike a `try_send` of `ConsumerCommand::Close`.
        let _ = self.close_tx.send(true);
    }
}

impl ConsumerSetHandle {
    #[must_use]
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Snapshot of per-subscription prefetch state (mode, applied value, EWMA).
    ///
    /// # Errors
    ///
    /// Returns a typed error when the consumer is closed.
    pub async fn prefetch_stats(&self) -> Result<Vec<PrefetchStat>, ConsumerError> {
        let (completed, receiver) = oneshot::channel();
        self.control
            .send(ControlCommand::GetPrefetchStats { completed })
            .await
            .map_err(|_| ConsumerError::closed())?;
        receiver.await.map_err(|_| ConsumerError::closed())
    }

    /// Returns current process-local pause incidents without consuming them.
    ///
    /// # Errors
    /// Returns a typed error when the consumer is closed.
    pub async fn paused_subscriptions(&self) -> Result<Vec<PausedSubscription>, ConsumerError> {
        let (completed, receiver) = oneshot::channel();
        self.control
            .send(ControlCommand::GetPausedSubscriptions { completed })
            .await
            .map_err(|_| ConsumerError::closed())?;
        receiver.await.map_err(|_| ConsumerError::closed())
    }

    /// Drains all settlement errors that the actor has recorded since the
    /// last call. The error buffer is bounded (256); if it fills, the actor
    /// drops the oldest errors.
    ///
    /// Settlement errors surface asynchronously because settlement is
    /// fire-and-forget: `ack()`, `release()`, and `reject()` enqueue the
    /// command and return immediately. Transport failures, stale-generation
    /// errors, and other settlement failures appear here, not in the return
    /// value of the settlement call.
    #[must_use]
    pub fn drain_errors(&self) -> Vec<SettlementError> {
        let mut errors = Vec::new();
        while let Ok(error) = self.error_rx.try_recv() {
            errors.push(error);
        }
        errors
    }

    /// Fire-and-forget batch settlement via the actor's command channel.
    ///
    /// Enqueues a `SettleThrough` command with `try_send` and returns
    /// immediately. Does not perform the CAS — the caller is responsible for
    /// ensuring the delivery is not double-settled.
    ///
    /// # Errors
    ///
    /// Returns [`SettlementErrorKind::ChannelFull`] when the command channel is at
    /// capacity, or [`SettlementErrorKind::Closed`] when the actor has stopped.
    pub fn try_settle_through(
        &self,
        token: Arc<DeliveryTokenInner>,
    ) -> Result<(), SettlementErrorKind> {
        self.control
            .try_send(ControlCommand::SettleThrough {
                // Measured embedder-side (pop stamp -> now): the adaptive
                // controller's sample must not absorb actor-internal queueing.
                job_latency: token.controller_latency(),
                token,
            })
            .map_err(|e| map_try_send_error(&e))
    }

    /// Tries to receive the next delivery without blocking.
    ///
    /// Returns `Ok(Some(delivery))` when one is available in the buffer,
    /// `Ok(None)` when the buffer is empty, or `Err` when the consumer is closed.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the consumer is closed.
    pub fn try_next(&self) -> Result<Option<Delivery>, ConsumerError> {
        // A closed set must not serve its buffered deliveries: their
        // settlement tokens route to the dead actor, so the caller would
        // observe a terminal settlement error instead of the recoverable
        // closed error its retry contract handles (issue #248). The broker
        // redelivers the unserviced deliveries (at-least-once).
        if self.is_closed() {
            return Err(ConsumerError::closed());
        }
        match self.buffer_rx.try_recv() {
            Ok(Ok(delivery)) => {
                delivery.inner_token().mark_popped();
                self.dispatch_notify.notify_one();
                Ok(Some(delivery))
            }
            Ok(Err(error)) => {
                self.dispatch_notify.notify_one();
                Err(error)
            }
            Err(flume::TryRecvError::Empty) => {
                if let Some(error) = self
                    .pending_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                {
                    return Err(error);
                }
                Ok(None)
            }
            Err(flume::TryRecvError::Disconnected) => Err(ConsumerError::closed()),
        }
    }

    /// Drains up to `max` deliveries from the buffer in a single call.
    ///
    /// The requested `max` is clamped to `1..=256`. Returns an empty vector when
    /// the buffer is empty. The effective maximum batch size equals the flume
    /// capacity (`total_prefetch × 2`), itself clamped by the `1..=256` clamp,
    /// so with prefetch ≥ 128 a full `256` batch can drain in one call. Each
    /// drained delivery wakes the actor, which refills the buffer from the
    /// transport.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the consumer is closed or a source error is
    /// encountered mid-drain.
    pub fn try_next_batch(&self, max: usize) -> Result<Vec<Delivery>, ConsumerError> {
        // Same closed-set guard as `try_next` (issue #248): buffered
        // deliveries of a closed set are not servable.
        if self.is_closed() {
            return Err(ConsumerError::closed());
        }
        let max = max.clamp(1, 256);
        let mut batch = Vec::with_capacity(max);
        for _ in 0..max {
            match self.buffer_rx.try_recv() {
                Ok(Ok(delivery)) => {
                    delivery.inner_token().mark_popped();
                    batch.push(delivery);
                }
                Ok(Err(error)) => {
                    self.dispatch_notify.notify_one();
                    if !batch.is_empty() {
                        // Stash error, return partial batch so deliveries are
                        // never discarded. The error surfaces on the next call
                        // when the buffer is empty.
                        *self
                            .pending_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
                        return Ok(batch);
                    }
                    return Err(error);
                }
                Err(flume::TryRecvError::Empty) => break,
                Err(flume::TryRecvError::Disconnected) => {
                    self.dispatch_notify.notify_one();
                    if !batch.is_empty() {
                        *self
                            .pending_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(ConsumerError::closed());
                        return Ok(batch);
                    }
                    return Err(ConsumerError::closed());
                }
            }
        }
        if !batch.is_empty() {
            self.dispatch_notify.notify_one();
            return Ok(batch);
        }
        // Buffer is empty — surface stashed error if any.
        if let Some(error) = self
            .pending_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            return Err(error);
        }
        Ok(batch)
    }

    /// Waits for the next scheduled delivery.
    ///
    /// # Errors
    ///
    /// Returns a typed source, transport, or closed-consumer error.
    pub async fn next(&self) -> Result<Delivery, ConsumerError> {
        // Same closed-set guard as `try_next` (issue #248): the guard also
        // unblocks callers parked ahead of the buffer's final values.
        if self.is_closed() {
            return Err(ConsumerError::closed());
        }
        self.dispatch_notify.notify_one();
        match self.buffer_rx.recv_async().await {
            Ok(Ok(delivery)) => {
                delivery.inner_token().mark_popped();
                self.dispatch_notify.notify_one();
                Ok(delivery)
            }
            Ok(Err(error)) => {
                self.dispatch_notify.notify_one();
                Err(error)
            }
            Err(flume::RecvError::Disconnected) => Err(ConsumerError::closed()),
        }
    }

    /// Closes the set and wakes all pending calls to [`Self::next`].
    ///
    /// The close request travels on a dedicated watch signal the actor
    /// selects on, so command-channel backpressure can never discard it.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the actor stops before closing the
    /// subscription channels.
    pub async fn close(&self) -> Result<(), ConsumerError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (completed, completion) = oneshot::channel();
        *self
            .close_completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(completed);
        let _ = self.close_tx.send(true);
        completion.await.map_err(|_| ConsumerError::closed())
    }

    pub(crate) async fn close_and_wait(&self) -> Result<(), ConsumerError> {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.close_tx.send(true);
        }
        let mut finished = self.close_finished.clone();
        while !*finished.borrow_and_update() {
            finished
                .changed()
                .await
                .map_err(|_| ConsumerError::closed())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::Duration};

    use bytes::Bytes;
    use tokio::sync::Notify;

    use super::*;
    use crate::consumer::ConsumerErrorKind;
    use crate::transport::Transport;
    use crate::{
        config::{BrokerConfig, Credentials, Endpoint, TlsConfig},
        transport::{Delivery as TransportDelivery, mock::MockTransport, mock::TransportOperation},
    };

    /// Advances paused time until the actor has dispatched `expected`
    /// deliveries into the set's buffer.
    async fn wait_until_dispatched(handle: &ConsumerSetHandle, expected: u64) {
        for _ in 0..200 {
            if handle.metrics_snapshot().deliveries_total >= expected {
                return;
            }
            tokio::time::advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
        }
        panic!("deliveries did not reach the set buffer within the advanced window");
    }

    fn test_broker() -> BrokerConfig {
        BrokerConfig {
            name: "test".to_owned(),
            hosts: vec![Endpoint::new("localhost", 5672)],
            vhost: "/".to_owned(),
            credentials: Credentials::new("guest", "guest"),
            tls: TlsConfig::disabled(),
            heartbeat: Duration::from_secs(30),
        }
    }

    #[test]
    fn reliable_lookahead_bounds_nested_metadata_and_depth() {
        use crate::transport::HeaderValue;
        let mut headers = BTreeMap::new();
        headers.insert(
            "nested".to_owned(),
            HeaderValue::Array(vec![HeaderValue::Binary(Bytes::from_static(
                b"large-value",
            ))]),
        );
        let mut delivery = TransportDelivery {
            delivery_tag: 1,
            exchange: String::new(),
            routing_key: String::new(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(headers),
            payload: Bytes::new(),
        };
        assert!(lookahead_metadata_size(&delivery, 8).is_none());
        assert!(lookahead_metadata_size(&delivery, 4096).is_some());
        let mut nested = HeaderValue::Void;
        for _ in 0..=MAX_LOOKAHEAD_HEADER_DEPTH {
            nested = HeaderValue::Array(vec![nested]);
        }
        Arc::make_mut(&mut delivery.headers).insert("nested".to_owned(), nested);
        assert!(lookahead_metadata_size(&delivery, 1_000_000).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_source_operation_failures_report_the_affected_subscription() {
        for failure in ["cancel", "qos", "consume"] {
            let transport = MockTransport::default();
            let connection = transport.connect(&test_broker()).await.unwrap();
            let channel: Arc<dyn ConsumerChannel> =
                Arc::from(connection.open_consumer().await.unwrap());
            if failure == "consume" {
                transport.push_consumer_result(Ok(()));
            }
            transport.push_consumer_result(Err(TransportError::connection("broker detail")));
            let (_close_tx, mut close_rx) = watch::channel(false);
            let (_qos_tx, qos_rx) = watch::channel(Some(1));
            let (control_tx, mut control_rx) = mpsc::channel(1);
            let subscription = SubscriptionId::new("jobs");
            if failure == "cancel" {
                let mut pending_qos = None;
                assert!(
                    !update_reliable_qos(
                        &channel,
                        "rabbit-rs.jobs",
                        &control_tx,
                        &subscription,
                        &mut close_rx,
                        &mut pending_qos,
                        Some(1)
                    )
                    .await
                );
            } else {
                let request = ConsumerRequest {
                    queue: "jobs".to_owned(),
                    consumer_tag: "rabbit-rs.jobs".to_owned(),
                    exclusive: false,
                    no_ack: false,
                };
                assert!(
                    resize_reliable_source(
                        &channel,
                        request,
                        &qos_rx,
                        &control_tx,
                        &subscription,
                        &mut close_rx,
                        1
                    )
                    .await
                    .is_none()
                );
            }
            assert!(
                matches!(control_rx.recv().await,
                Some(ControlCommand::SourceUnavailable { subscription: id }) if id == subscription),
                "{failure} failure must report the correct source"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_source_reports_errors_when_incoming_channel_is_full() {
        let transport = MockTransport::default();
        transport.keep_delivery_stream_open();
        let connection = transport.connect(&test_broker()).await.unwrap();
        let channel: Arc<dyn ConsumerChannel> =
            Arc::from(connection.open_consumer().await.unwrap());
        let stream = channel
            .consume(ConsumerRequest {
                queue: "jobs".to_owned(),
                consumer_tag: "rabbit-rs.jobs".to_owned(),
                exclusive: false,
                no_ack: false,
            })
            .await
            .unwrap();
        let admission = Arc::new(Semaphore::new(1));
        let _held = admission.clone().acquire_owned().await.unwrap();
        let (incoming_tx, _incoming_rx) = mpsc::channel(1);
        assert!(
            incoming_tx
                .try_send(ConsumerCommand::Incoming {
                    subscription: SubscriptionId::new("jobs"),
                    result: Err(TransportError::connection("occupy channel")),
                    permit: None,
                })
                .is_ok()
        );
        let (control_tx, mut control_rx) = mpsc::channel(1);
        let (_close_tx, close_rx) = watch::channel(false);
        let (_qos_tx, qos_rx) = watch::channel(Some(1));
        transport.push_delivery(Ok(TransportDelivery {
            delivery_tag: 1,
            exchange: String::new(),
            routing_key: "jobs".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(BTreeMap::new()),
            payload: Bytes::from_static(b"held"),
        }));
        transport.push_delivery(Err(TransportError::connection("source failure")));
        tokio::spawn(run_reliable_source(
            SourceSpec {
                id: SubscriptionId::new("jobs"),
                stream,
                channel,
                consumer_tag: "rabbit-rs.jobs".to_owned(),
                queue: "jobs".to_owned(),
                no_ack: false,
                qos_rx,
                admission: Some(admission),
                lookahead_capacity: 1,
                lookahead_bytes: 64,
            },
            incoming_tx,
            control_tx,
            close_rx,
        ));
        let command = tokio::time::timeout(Duration::from_millis(10), control_rx.recv())
            .await
            .unwrap();
        assert!(matches!(
            command,
            Some(ControlCommand::SourceUnavailable { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_resize_stops_stalled_qos_and_consume_on_close() {
        for gate_qos in [true, false] {
            let transport = MockTransport::default();
            let connection = transport.connect(&test_broker()).await.unwrap();
            let channel: Arc<dyn ConsumerChannel> =
                Arc::from(connection.open_consumer().await.unwrap());
            let gate = if gate_qos {
                transport.push_qos_gate()
            } else {
                transport.push_consume_gate()
            };
            let (close_tx, mut close_rx) = watch::channel(false);
            let (_qos_tx, qos_rx) = watch::channel(Some(1));
            let (control_tx, _control_rx) = mpsc::channel(1);
            let task = tokio::spawn(async move {
                resize_reliable_source(
                    &channel,
                    ConsumerRequest {
                        queue: "jobs".to_owned(),
                        consumer_tag: "rabbit-rs.jobs".to_owned(),
                        exclusive: false,
                        no_ack: false,
                    },
                    &qos_rx,
                    &control_tx,
                    &SubscriptionId::new("jobs"),
                    &mut close_rx,
                    1,
                )
                .await
            });
            gate.wait_entered().await;
            close_tx.send(true).unwrap();
            assert!(task.await.unwrap().is_none());
            assert!(!gate.release(), "stalled transport future must be dropped");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn internal_close_waits_for_actor_after_cancelled_waiter() {
        let transport = MockTransport::default();
        let gate = transport.push_close_channel_gate();
        let channel = transport
            .connect(&test_broker())
            .await
            .expect("connection")
            .open_consumer()
            .await
            .expect("consumer channel");
        let subscription = Subscription::new(
            "jobs",
            crate::pool::ConnectionKey::from_bytes([7; 32]),
            "jobs",
            Arc::from(channel),
        );
        let consumer = ConsumerSet::spawn_with_metrics(vec![subscription], Metrics::default())
            .await
            .expect("consumer set");
        let first = tokio::spawn({
            let consumer = consumer.clone();
            async move { consumer.close_and_wait().await }
        });
        gate.wait_entered().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), consumer.close_and_wait())
                .await
                .is_err()
        );
        first.abort();
        assert!(
            tokio::time::timeout(Duration::from_millis(1), consumer.close_and_wait())
                .await
                .is_err()
        );
        let _ = gate.release();
        consumer.close_and_wait().await.expect("actor finished");
    }

    /// Dropping the handle is the only close path an embedder can forget to
    /// await, so its close signal must survive a saturated command channel:
    /// the actor and its broker subscriptions must not leak (audit F-16).
    #[tokio::test(start_paused = true)]
    async fn drop_with_saturated_command_channel_still_closes_the_actor() {
        let transport = MockTransport::default();
        let channel = transport
            .connect(&test_broker())
            .await
            .expect("connection")
            .open_consumer()
            .await
            .expect("consumer channel");

        let (incoming_tx, incoming_rx) = mpsc::channel::<ConsumerCommand>(COMMAND_CAPACITY);
        let (control_tx, control_rx) = mpsc::channel::<ControlCommand>(COMMAND_CAPACITY);
        let subscription = SubscriptionId::new("jobs");
        let delivery = || TransportDelivery {
            delivery_tag: 1,
            exchange: "jobs".to_owned(),
            routing_key: "jobs".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(BTreeMap::new()),
            payload: Bytes::from_static(b"payload"),
        };
        for _ in 0..COMMAND_CAPACITY {
            incoming_tx
                .try_send(ConsumerCommand::Incoming {
                    subscription: subscription.clone(),
                    result: Ok(delivery()),
                    permit: None,
                })
                .expect("channel saturated before the actor is polled");
        }

        let (buffer_tx, buffer_rx) = flume::bounded::<Result<Delivery, ConsumerError>>(1);
        let (error_tx, error_rx) = flume::bounded::<SettlementError>(16);
        let dispatch_notify = Arc::new(Notify::new());
        let (close_tx, close_rx) = watch::channel(false);
        let close_completion: Arc<Mutex<Option<oneshot::Sender<()>>>> = Arc::new(Mutex::new(None));
        let actor_future = run_actor(
            vec![Subscription::new(
                "jobs",
                crate::pool::ConnectionKey::from_bytes([7; 32]),
                "queue.jobs",
                Arc::from(channel),
            )],
            incoming_rx,
            control_rx,
            control_tx.clone(),
            buffer_tx,
            error_tx,
            error_rx.clone(),
            Metrics::default(),
            dispatch_notify.clone(),
            close_rx,
            close_completion.clone(),
            COMMAND_CAPACITY,
            HashMap::new(),
        );
        let (finished_tx, finished_rx) = watch::channel(false);
        let actor = tokio::spawn(async move {
            actor_future.await;
            let _ = finished_tx.send(true);
        });

        let handle = ConsumerSetHandle {
            control: control_tx,
            buffer_rx,
            error_rx,
            metrics: Metrics::default(),
            closed: Arc::new(AtomicBool::new(false)),
            dispatch_notify,
            generation: 1,
            pending_error: Arc::new(Mutex::new(None)),
            close_tx: Arc::new(close_tx),
            close_completion,
            close_finished: finished_rx,
        };
        // In a current-thread runtime the actor is not polled until the test
        // awaits, so the channel is still saturated when `Drop` runs.
        drop(handle);

        let exited = tokio::time::timeout(Duration::from_secs(1), actor).await;
        assert!(
            exited.is_ok(),
            "dropping the handle with a saturated command channel must still stop the actor"
        );
        assert_eq!(
            transport
                .operations()
                .iter()
                .filter(|operation| matches!(operation, TransportOperation::CloseChannel))
                .count(),
            1,
            "drop-close must close the subscription channel"
        );
    }

    #[test]
    fn prefetch_policy_bounds_follow_mode() {
        let fixed = PrefetchConfig::Fixed(16);
        let adaptive = PrefetchConfig::Adaptive {
            initial: 16,
            min: 1,
            max: 256,
            target_buffer: Duration::from_secs(5),
        };

        assert_eq!(fixed.ceiling(), 16);
        assert_eq!(fixed.initial_value(), 16);
        assert_eq!(adaptive.ceiling(), 256);
        assert_eq!(adaptive.initial_value(), 16);
    }

    /// Issue #248: recovery closes the retired consumer set while its buffer
    /// still holds deliveries (`establish_requested_profile` runs
    /// `old.close()` on the replaced generation). A closed set must refuse to
    /// serve them: a served orphan's settlement routes to the dead actor and
    /// fails terminally, leaking a bare closed error to the embedder instead
    /// of the recoverable pop-time error its retry contract catches. The
    /// unserviced orphans stay unacked, so the broker redelivers them on the
    /// next generation (at-least-once preserved).
    #[tokio::test(start_paused = true)]
    async fn closed_set_refuses_to_serve_its_buffered_deliveries() {
        let transport = MockTransport::default();
        let channel = transport
            .connect(&test_broker())
            .await
            .expect("connection")
            .open_consumer()
            .await
            .expect("consumer channel");
        let handle = ConsumerSet::spawn_with_generation(
            vec![Subscription::new(
                "jobs",
                crate::pool::ConnectionKey::from_bytes([7; 32]),
                "queue.jobs",
                Arc::from(channel),
            )],
            Metrics::default(),
            1,
        )
        .await
        .expect("spawn");

        // Buffer three deliveries into the set's flume, mirroring the
        // recovery race: the retired generation holds deliveries nobody
        // consumed yet.
        let transport_delivery = || TransportDelivery {
            delivery_tag: 1,
            exchange: "jobs".to_owned(),
            routing_key: "jobs".to_owned(),
            redelivered: false,
            message_id: None,
            correlation_id: None,
            headers: Arc::new(BTreeMap::new()),
            payload: Bytes::from_static(b"payload"),
        };
        for _ in 0..3 {
            transport.push_delivery(Ok(transport_delivery()));
        }
        wait_until_dispatched(&handle, 3).await;

        // A live set still serves its buffer normally.
        let live = handle
            .try_next()
            .expect("live set serves its buffer")
            .expect("a buffered delivery is available");
        assert_eq!(live.delivery_tag(), 1);

        // `establish_requested_profile` closes the retired set
        // (recovery_coordinator.rs:918).
        handle.close().await.expect("close");
        // Let the actor task finish so its command receiver is dropped.
        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(1)).await;
            tokio::task::yield_now().await;
        }

        // The closed set must refuse every entry point instead of serving
        // the two still-buffered orphaned deliveries.
        let error = handle
            .try_next()
            .expect_err("closed set must refuse try_next");
        assert_eq!(error.kind(), ConsumerErrorKind::Closed);
        let error = tokio::time::timeout(Duration::from_secs(1), handle.next())
            .await
            .expect("next must not park on a closed set")
            .expect_err("closed set must refuse next");
        assert_eq!(error.kind(), ConsumerErrorKind::Closed);
        let error = handle
            .try_next_batch(8)
            .expect_err("closed set must refuse try_next_batch");
        assert_eq!(error.kind(), ConsumerErrorKind::Closed);

        // The mechanism the guard prevents: a served orphan's settlement
        // routes to the dead actor and fails terminally.
        assert_eq!(live.try_ack(), Err(SettlementErrorKind::Closed));
    }
}
