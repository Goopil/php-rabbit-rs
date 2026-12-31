use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    fmt,
    sync::{Arc, Mutex as StdMutex, MutexGuard},
};

use tokio::sync::Mutex as AsyncMutex;

use crate::{
    config::{DelayMode, SafetyMode, ValidatedConfig, WorkerProfile},
    consumer::{ConsumerError, ConsumerHandle},
    metrics::{Metrics, MetricsSnapshot},
    pool::{RecoveryCoordinator, RecoveryCoordinatorConfig, RecoveryCoordinatorHandle},
    publisher::{
        Destination, PublishError, PublishErrorKind, PublishOutcome, PublishRequest, PublishWaiter,
        PublisherConfig, PublisherHandle,
    },
    recovery::ConnectionState,
    topology::delay::DelayStrategy,
    transport::{
        BindingSpec, ExchangeKind, ExchangeSpec, FetchedMessage, Headers, PublisherChannel,
        QueueSpec, Transport, TransportError, TransportErrorKind, lapin::LapinTransport,
    },
};

#[cfg(any(test, feature = "test-support"))]
use crate::publisher::PublisherActor;

const DEFAULT_BUFFER_CAPACITY: usize = 1024;

/// Name of the throwaway exchange the delay-plugin probe declares.
const DELAY_PROBE_EXCHANGE: &str = "rabbit-rs.probe.delayed";

/// Upper bound on runtime-synthesized profiles per process (the
/// `__auto__.` `auto_subscribe` path). Config profiles are not counted.
const MAX_SYNTHESIZED_PROFILES: usize = 64;

/// Typed delay-plugin verdict for a failed probe declare: the broker
/// answered on a live channel that the `x-delayed-message` exchange type
/// does not exist, so the plugin is provably absent.
///
/// The AMQP reply code decides, not the Display text:
/// - `540` `NOT_IMPLEMENTED` — the reply code a `RabbitMQ` 3.x broker emits
///   for an unknown exchange type;
/// - `406` `PRECONDITION_FAILED` whose reply text names the exchange type —
///   the channel-closing verdict a `RabbitMQ` 4.x broker emits instead.
///
/// The one text check on `406` separates the unknown-exchange-type verdict
/// from an unrelated `406` argument mismatch (e.g. a stale probe exchange
/// re-created with different arguments), which must stay inconclusive — an
/// argument mismatch says nothing about the plugin. An error without a typed
/// code never classifies: the code travels on the mapped transport error
/// precisely so callers do not scrape Display text.
fn delay_plugin_absent(error: &TransportError) -> bool {
    match error.protocol_code() {
        Some(540) => true,
        Some(406) => error.to_string().contains("unknown exchange type"),
        _ => false,
    }
}

/// Returns the distinct broker names of a worker profile's subscriptions, in
/// subscription order.
fn worker_brokers(worker: &crate::config::WorkerProfile) -> Vec<String> {
    let mut brokers: Vec<String> = Vec::with_capacity(worker.subscriptions.len());
    for subscription in &worker.subscriptions {
        if !brokers.contains(&subscription.broker) {
            brokers.push(subscription.broker.clone());
        }
    }
    brokers
}

/// Destinations whose TTL bucket queues can hold deferred jobs for `queue`
/// on `broker`: the `(queue, queue)` retry destination the consumer-side
/// delayed release publishes through, plus every configured publish route of
/// the broker with its `{queue}` template resolved to the cleared queue name
/// (the destination a delayed publish through that route used). Mirrors the
/// delay keep-alive's destination derivation, scoped to the cleared queue;
/// the result is bounded by the configured route count (deduplicated).
fn clear_route_destinations(
    config: &ValidatedConfig,
    broker: &str,
    queue: &str,
) -> Vec<Destination> {
    let mut destinations = vec![Destination::new(queue, queue)];
    if config.delay().mode == DelayMode::TtlReliable {
        destinations.push(Destination::new("", queue));
    }
    for route in config.routes().values() {
        if route.broker != broker {
            continue;
        }
        let destination = Destination::new(
            route.exchange.clone(),
            route.routing_key.replace("{queue}", queue),
        );
        if !destinations.contains(&destination) {
            destinations.push(destination);
        }
    }
    destinations
}

pub(crate) fn validate_retry_destinations(
    config: &ValidatedConfig,
    worker: &WorkerProfile,
) -> Result<(), ClientError> {
    if config.delay().mode != DelayMode::TtlReliable {
        return Ok(());
    }
    let DelayStrategy::TtlBuckets(plan) = DelayStrategy::compile(config) else {
        unreachable!("validated reliable TTL configuration uses buckets");
    };
    for subscription in &worker.subscriptions {
        let queue = &subscription.queue;
        if queue.is_empty() || !plan.allows_destination(&Destination::new("", queue.as_str())) {
            return Err(ClientError::new(
                ClientErrorKind::Configuration,
                format!(
                    "workers.{}.subscriptions.{}.queue: reliable TTL retry destination must be listed in delay.reliable.destinations",
                    worker.name, subscription.name
                ),
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PoolLifecycle {
    Open { generation: u64 },
    Closing,
    Closed,
}

type Initializers = StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>;

/// Per-input outcomes retained for the native publish buffer.
///
/// A missing entry was not accepted; in blind mode a confirmed outcome means
/// hand-off to the pump, not a broker confirmation. `first_error` preserves
/// the public batch API's existing error selection.
#[doc(hidden)]
pub struct BatchPublishReport {
    /// Outcomes in input order, with `None` for unaccepted publications.
    pub outcomes: Vec<Option<Result<PublishOutcome, ClientError>>>,
    /// Whether the corresponding request was not admitted and may be retried.
    pub retryable: Vec<bool>,
    /// The error selected by the batch API, if any.
    pub first_error: Option<ClientError>,
}

fn first_batch_error(
    outcomes: &[Option<Result<PublishOutcome, ClientError>>],
    mut error: Option<ClientError>,
) -> Option<ClientError> {
    for outcome in outcomes {
        match outcome {
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                error.get_or_insert_with(|| e.clone());
            }
            None => {
                error.get_or_insert(ClientError::publish(&PublishError::new(
                    PublishErrorKind::Backpressure,
                    "publication was not accepted by the actor",
                )));
            }
        }
    }
    error
}

fn group_batch_requests(
    requests: Vec<(Arc<str>, PublishRequest)>,
) -> HashMap<Arc<str>, Vec<(usize, PublishRequest)>> {
    let mut by_broker: HashMap<Arc<str>, Vec<(usize, PublishRequest)>> = HashMap::new();
    for (index, (broker, request)) in requests.into_iter().enumerate() {
        by_broker.entry(broker).or_default().push((index, request));
    }
    by_broker
}

/// A process-local, lazily connected pool shared by the PHP boundary.
pub struct ClientPool {
    config: Arc<ValidatedConfig>,
    transport: Arc<dyn Transport>,
    publisher_config: PublisherConfig,
    lifecycle: StdMutex<PoolLifecycle>,
    coordinators: StdMutex<HashMap<String, RecoveryCoordinatorHandle>>,
    coordinator_initializers: Initializers,
    publishers: StdMutex<HashMap<String, PublisherHandle>>,
    publisher_initializers: Initializers,
    consumers: StdMutex<HashMap<String, ConsumerHandle>>,
    consumer_initializers: Initializers,
    /// Worker profiles explicitly requested through [`ClientPool::consumer`],
    /// carrying their payload: entries enter only through `consumer()`
    /// resolution, so requested and established stay the same set. Shared with
    /// every coordinator so recovery only establishes requested consumers;
    /// declared-but-unrequested profiles stay dormant.
    requested_profiles: Arc<StdMutex<BTreeMap<String, WorkerProfile>>>,
    metrics: Metrics,
}

impl ClientPool {
    /// Creates a pool backed by the production Lapin transport without opening sockets.
    #[must_use]
    pub fn production(config: Arc<ValidatedConfig>) -> Self {
        Self::new(config, Arc::new(LapinTransport))
    }

    /// Creates a pool with an injectable transport.
    #[must_use]
    pub fn new(config: Arc<ValidatedConfig>, transport: Arc<dyn Transport>) -> Self {
        let pc = publisher_config(&config);
        Self::with_publisher_config(config, transport, pc)
    }

    /// Creates a pool with an injectable transport and publisher limits for extension tests.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn new_for_tests(
        config: Arc<ValidatedConfig>,
        transport: Arc<dyn Transport>,
        publisher_config: PublisherConfig,
    ) -> Self {
        Self::with_publisher_config(config, transport, publisher_config)
    }

    fn with_publisher_config(
        config: Arc<ValidatedConfig>,
        transport: Arc<dyn Transport>,
        publisher_config: PublisherConfig,
    ) -> Self {
        Self {
            config,
            transport,
            publisher_config,
            lifecycle: StdMutex::new(PoolLifecycle::Open { generation: 1 }),
            coordinators: StdMutex::new(HashMap::new()),
            coordinator_initializers: StdMutex::new(HashMap::new()),
            publishers: StdMutex::new(HashMap::new()),
            publisher_initializers: StdMutex::new(HashMap::new()),
            consumers: StdMutex::new(HashMap::new()),
            consumer_initializers: StdMutex::new(HashMap::new()),
            requested_profiles: Arc::new(StdMutex::new(BTreeMap::new())),
            metrics: Metrics::default(),
        }
    }

    /// Enqueues a complete batch through cached per-broker publishers,
    /// preserving input order in the returned outcomes.
    ///
    /// The publisher handle is cached per broker so that repeated brokers in
    /// the batch reuse a single actor instead of performing one lookup per
    /// message.
    ///
    /// In [`SafetyMode::Safe`] and [`SafetyMode::Unsafe`] modes the batch
    /// awaits every outcome before returning; outcomes are returned in the
    /// original input order regardless of how requests are grouped by broker
    /// internally. An individual deadline may expire before the batch returns
    /// while other accepted publications are still awaiting their outcomes.
    /// Publisher acquisition is sequential across brokers, so waiting for one
    /// broker can also exhaust another broker's deadline before admission.
    ///
    /// In [`SafetyMode::Blind`] mode the batch returns as soon as every
    /// request has been handed off to the bounded publish pump (backpressure
    /// by blocking); no transport outcome is awaited and every returned
    /// outcome is the synthetic `Confirmed` resolved at hand-off. A closed
    /// pump or an exhausted publisher byte budget fails the batch immediately,
    /// leaving the requests that were not yet enqueued with the caller —
    /// re-buffering callers therefore re-publish a conservative superset, and
    /// duplicates are permitted and identifiable through their `message_id`.
    ///
    /// # Errors
    ///
    /// Returns the first terminal failure after resolving every publication
    /// that was already accepted by an actor. In blind mode a byte-budget
    /// exhaustion (`Backpressure`) or a closed pump (`Closed`) fails the batch
    /// immediately.
    pub async fn publish_batch(
        &self,
        requests: Vec<(Arc<str>, PublishRequest)>,
    ) -> Result<Vec<PublishOutcome>, ClientError> {
        let report = self.publish_batch_report(requests).await?;
        if let Some(error) = report.first_error {
            return Err(error);
        }
        Ok(report
            .outcomes
            .into_iter()
            .filter_map(|outcome| outcome.and_then(Result::ok))
            .collect())
    }

    /// Publishes a batch while retaining per-input outcomes for buffer recovery.
    ///
    /// # Errors
    ///
    /// Returns an error if the pool is already closed before batch admission.
    #[doc(hidden)]
    pub async fn publish_batch_report(
        &self,
        requests: Vec<(Arc<str>, PublishRequest)>,
    ) -> Result<BatchPublishReport, ClientError> {
        self.ensure_open()?;
        let total = requests.len();
        let blind = matches!(self.publisher_config.safety, SafetyMode::Blind);
        let by_broker = group_batch_requests(requests);

        let mut outcomes: Vec<Option<Result<PublishOutcome, ClientError>>> = vec![None; total];
        let mut retryable = vec![true; total];
        let mut waiters: Vec<(usize, PublishWaiter)> = Vec::new();
        let mut terminal_error = None;

        for (broker, mut msgs) in by_broker {
            let Some(acquired) = self
                .acquire_batch_publisher(
                    &broker,
                    &mut msgs,
                    &mut outcomes,
                    &mut retryable,
                    &mut terminal_error,
                )
                .await
            else {
                continue;
            };
            let publisher = match acquired {
                Ok(publisher) => publisher,
                Err(error) => {
                    if blind {
                        // Same contract as a closed pump: fail the batch
                        // immediately, leaving the un-enqueued requests with
                        // the caller (Task 1 contract).
                        for (original_index, _) in msgs {
                            outcomes[original_index] = Some(Err(error.clone()));
                            retryable[original_index] = error.retryable_before_admission;
                        }
                        return Ok(BatchPublishReport {
                            outcomes,
                            retryable,
                            first_error: Some(error),
                        });
                    }
                    // Publications already accepted by earlier brokers'
                    // actors must still be resolved (issue #83): record a
                    // terminal error for this broker's indices and keep
                    // collecting the remaining brokers.
                    terminal_error.get_or_insert_with(|| error.clone());
                    for (original_index, _request) in msgs {
                        outcomes[original_index] = Some(Err(error.clone()));
                        retryable[original_index] = error.retryable_before_admission;
                    }
                    continue;
                }
            };
            for (original_index, request) in msgs {
                let result = if blind {
                    let message_id = Arc::clone(&request.properties.message_id);
                    publisher
                        .publish_blind(request)
                        .await
                        .map(|_| PublishOutcome::Confirmed { message_id })
                        .map_err(|error| {
                            retryable[original_index] =
                                error.kind() == PublishErrorKind::Backpressure;
                            ClientError::publish(&error)
                        })
                } else {
                    match publisher.try_publish(request) {
                        Ok(waiter) => {
                            retryable[original_index] = false;
                            waiters.push((original_index, waiter));
                            continue;
                        }
                        Err(error) => {
                            retryable[original_index] =
                                error.kind() == PublishErrorKind::Backpressure;
                            Err(ClientError::publish(&error))
                        }
                    }
                };
                match result {
                    Ok(outcome) => {
                        retryable[original_index] = false;
                        outcomes[original_index] = Some(Ok(outcome));
                    }
                    Err(client_err) if blind => {
                        // A rejected hand-off leaves later requests unadmitted. Fail
                        // the batch immediately: un-enqueued requests stay
                        // with the caller, which re-buffers a conservative
                        // superset (Task 1 contract).
                        outcomes[original_index] = Some(Err(client_err.clone()));
                        return Ok(BatchPublishReport {
                            outcomes,
                            retryable,
                            first_error: Some(client_err),
                        });
                    }
                    Err(client_err) => {
                        terminal_error.get_or_insert_with(|| client_err.clone());
                        outcomes[original_index] = Some(Err(client_err));
                    }
                }
            }
        }

        if !blind {
            Self::resolve_batch_waiters(waiters, &mut outcomes, &mut terminal_error).await;
        }

        Ok(BatchPublishReport {
            first_error: first_batch_error(&outcomes, terminal_error),
            outcomes,
            retryable,
        })
    }

    async fn resolve_batch_waiters(
        waiters: Vec<(usize, PublishWaiter)>,
        outcomes: &mut [Option<Result<PublishOutcome, ClientError>>],
        terminal_error: &mut Option<ClientError>,
    ) {
        for (index, result) in PublishWaiter::wait_all(waiters).await {
            match result {
                Ok(outcome) => outcomes[index] = Some(Ok(outcome)),
                Err(error) => {
                    let client_err = ClientError::publish(&error);
                    terminal_error.get_or_insert_with(|| client_err.clone());
                    outcomes[index] = Some(Err(client_err));
                }
            }
        }
    }

    async fn acquire_batch_publisher(
        &self,
        broker: &str,
        msgs: &mut Vec<(usize, PublishRequest)>,
        outcomes: &mut [Option<Result<PublishOutcome, ClientError>>],
        retryable: &mut [bool],
        terminal_error: &mut Option<ClientError>,
    ) -> Option<Result<PublisherHandle, ClientError>> {
        loop {
            let now = tokio::time::Instant::now();
            msgs.retain(|(index, request)| {
                if request.deadline > now {
                    true
                } else {
                    let error = ClientError::publish(&PublishError::new(
                        PublishErrorKind::Timeout,
                        "publish deadline expired before publisher acquisition",
                    ));
                    terminal_error.get_or_insert_with(|| error.clone());
                    outcomes[*index] = Some(Err(error));
                    retryable[*index] = false;
                    false
                }
            });
            let deadline = msgs.iter().map(|(_, request)| request.deadline).min()?;
            if let Ok(result) = tokio::time::timeout_at(deadline, self.publisher(broker)).await {
                return Some(result);
            }
        }
    }

    /// Flush barrier for blind-mode publishing: resolves once every request
    /// enqueued before this call has been handed to the transport (or dropped
    /// for lack of a channel during recovery) on every cached publisher.
    ///
    /// Never fails when no publisher is cached yet, and resolves immediately
    /// for non-blind pools: those publishers have no pump and no outstanding
    /// hand-offs — their outcomes are resolved before `publish` and
    /// `publish_batch` return.
    ///
    /// # Errors
    ///
    /// Returns the first [`PublishErrorKind::Closed`] raised by a cached
    /// publisher's pump.
    pub async fn flush_blind(&self) -> Result<(), ClientError> {
        let publishers: Vec<PublisherHandle> = lock(&self.publishers).values().cloned().collect();
        let mut first_error = None;
        for publisher in publishers {
            if let Err(error) = publisher.flush_blind().await {
                first_error.get_or_insert(ClientError::publish(&error));
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Returns a cached consumer handle if every broker coordinator's
    /// current generation still matches the handle's per-source generations,
    /// evicting stale handles when any generation has advanced. Returns
    /// `Ok(None)` when no cached handle exists, it has been evicted, or a
    /// coordinator is not `Ready`.
    fn consumer_if_fresh(
        &self,
        generation: u64,
        worker: &crate::config::WorkerProfile,
        profile: &str,
    ) -> Result<Option<ConsumerHandle>, ClientError> {
        let Some(consumer) = self.ready(generation, &self.consumers, profile)? else {
            return Ok(None);
        };
        let brokers = worker_brokers(worker);
        let source_generations = consumer.source_generations();
        if source_generations.len() != brokers.len() {
            lock(&self.consumers).remove(profile);
            return Ok(None);
        }
        let stale = {
            let coordinators = lock(&self.coordinators);
            brokers
                .iter()
                .zip(&source_generations)
                .any(|(broker, source_generation)| {
                    coordinators
                        .get(broker)
                        .is_none_or(|coord| match coord.state() {
                            crate::recovery::ConnectionState::Ready { generation } => {
                                generation != *source_generation
                            }
                            _ => true,
                        })
                })
        };
        if stale {
            // Stale — evict and fall through to fetch a fresh handle.
            lock(&self.consumers).remove(profile);
            return Ok(None);
        }
        if consumer.is_closed() {
            // Closed (request-scoped lifecycle, issue #232): evict and fall
            // through so the next acquire rebuilds a live consumer instead
            // of serving the dead handle for the life of the process.
            lock(&self.consumers).remove(profile);
            return Ok(None);
        }
        Ok(Some(consumer))
    }

    /// Opens or reuses the composed consumer for one worker profile.
    ///
    /// The returned handle merges the per-broker consumer sets of the
    /// profile: deliveries from every broker surface through one API, while
    /// each delivery's settlements route back to its originating broker and
    /// each broker keeps its own recovery coordinator.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown profile or broker, connection/channel
    /// failure, `QoS` failure, or consumer registration failure.
    pub async fn consumer(&self, profile: &str) -> Result<ConsumerHandle, ClientError> {
        let generation = self.open_generation()?;
        let worker = match self.config.worker(profile) {
            Some(worker) => {
                validate_retry_destinations(&self.config, worker)?;
                worker.clone()
            }
            None if profile.starts_with(crate::config::AUTO_PROFILE_PREFIX) => {
                self.synthesized_worker(profile)?
            }
            None => {
                return Err(ClientError::new(
                    ClientErrorKind::Configuration,
                    format!("workers.{profile}: unknown worker profile"),
                ));
            }
        };

        // Record the request before any coordinator is triggered so that the
        // current or next recovery generation establishes this profile's
        // consumer channels (see `recover_generation`).
        lock(&self.requested_profiles)
            .entry(profile.to_owned())
            .or_insert_with(|| worker.clone());

        // Check for a cached consumer handle. If the coordinator has moved to a
        // newer generation, the cached handle is stale and must be evicted.
        if let Some(consumer) = self.consumer_if_fresh(generation, &worker, profile)? {
            return Ok(consumer);
        }

        let initializer = initializer(&self.consumer_initializers, profile);
        let _initializing = initializer.lock().await;

        // Double-check after acquiring the initializer lock.
        if let Some(consumer) = self.consumer_if_fresh(generation, &worker, profile)? {
            return Ok(consumer);
        }

        // Ensure coordinators for all distinct brokers in the worker profile are
        // started so that every subscription's broker has a recovery coordinator
        // running. The coordinator for each broker only creates consumers for
        // subscriptions that belong to that broker (see `recover_generation`).
        let wait_timeout = self.config.consumer().wait_timeout;
        let profile_owned = profile.to_owned();
        // The last typed coordinator error, shared with the acquisition
        // future so a readiness timeout can surface the underlying cause
        // (issue #285) instead of bare fabricated text.
        let last_coordinator_error: StdMutex<Option<String>> = StdMutex::new(None);
        let error_slot = &last_coordinator_error;
        let acquisition = async {
            let brokers = worker_brokers(&worker);
            for broker in &brokers {
                self.coordinator(broker).await?;
            }

            // Compose the profile's consumer from every broker's coordinator:
            // each source multiplexes the subscriptions of one broker, and the
            // composite merges deliveries fairly while routing every
            // settlement back to the broker the delivery came from.
            let mut sources = Vec::with_capacity(brokers.len());
            for broker in &brokers {
                let coordinator = self.coordinator(broker).await?;
                let profile_ref = &profile_owned;
                let consumer = self
                    .wait_for_coordinator_ready(
                        &coordinator,
                        true,
                        self.config.delay().mode == DelayMode::TtlReliable,
                        || async {
                            match coordinator.consumer(profile_ref).await {
                                Ok(consumer) => Some(consumer),
                                Err(error) => {
                                    *lock(error_slot) = Some(error.to_string());
                                    None
                                }
                            }
                        },
                    )
                    .await?;
                sources.push(consumer);
            }

            Ok(ConsumerHandle::from_sources(sources))
        };

        let consumer = tokio::time::timeout(wait_timeout, acquisition)
            .await
            .map_err(|_elapsed| {
                let cause = last_reported_cause(&last_coordinator_error);
                ClientError::transport(&TransportError::connection(format!(
                    "consumer profile '{profile}' did not become ready within {wait_timeout:?}{cause}"
                )))
            })??;

        if self.commit(generation, &self.consumers, profile, consumer.clone()) {
            Ok(consumer)
        } else {
            let _ = consumer.close().await;
            Err(ClientError::closed())
        }
    }

    /// Synthesizes and records the payload for an `__auto__.` profile,
    /// enforcing the process-wide bound on synthesized profiles.
    fn synthesized_worker(&self, profile: &str) -> Result<WorkerProfile, ClientError> {
        let worker = self
            .config
            .synthesize_auto_profile(profile)
            .map_err(|error| ClientError::new(ClientErrorKind::Configuration, error.to_string()))?;
        validate_retry_destinations(&self.config, &worker)?;
        let mut requested = lock(&self.requested_profiles);
        let synthesized = requested
            .values()
            .filter(|worker| self.config.worker(&worker.name).is_none())
            .count();
        if !requested.contains_key(profile) && synthesized >= MAX_SYNTHESIZED_PROFILES {
            return Err(ClientError::new(
                ClientErrorKind::Configuration,
                format!(
                    "workers.{profile}: profile registry is full \
                     ({MAX_SYNTHESIZED_PROFILES} synthesized profiles)"
                ),
            ));
        }
        requested
            .entry(profile.to_owned())
            .or_insert_with(|| worker.clone());
        Ok(worker)
    }

    /// Returns a lock-free metrics snapshot shared by all actors in this pool.
    #[must_use]
    pub fn metrics_snapshot(&self) -> MetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Returns the current connection state for each known broker coordinator.
    ///
    /// Brokers whose coordinator has not been started yet are absent from the
    /// returned map. The map is a point-in-time snapshot and may be stale by
    /// the time it is inspected.
    #[must_use]
    pub fn connection_states(&self) -> HashMap<String, ConnectionState> {
        lock(&self.coordinators)
            .iter()
            .map(|(broker, handle)| (broker.clone(), handle.state()))
            .collect()
    }

    /// Returns the publisher safety mode this pool was configured with.
    #[must_use]
    pub fn safety_mode(&self) -> SafetyMode {
        self.publisher_config.safety
    }

    /// Returns the aggregate publisher utilization across all known brokers.
    ///
    /// `in_flight` is the total number of retained capacity permits across
    /// every publisher actor (i.e., publications awaiting a terminal
    /// outcome). `capacity` is the total configured buffer capacity across
    /// all publishers. Brokers whose publisher has not been started yet
    /// contribute zero in-flight messages and zero capacity.
    #[must_use]
    pub fn publisher_utilization(&self) -> (usize, usize) {
        let publishers = lock(&self.publishers);
        let capacity_per_publisher = self.publisher_config.buffer_capacity.max(1);
        let publisher_count = publishers.len();
        let total_capacity = capacity_per_publisher.saturating_mul(publisher_count);
        let in_flight = publishers
            .values()
            .map(|handle| capacity_per_publisher.saturating_sub(handle.available_permits()))
            .sum::<usize>();
        (in_flight, total_capacity)
    }

    /// Returns the number of pending messages in a queue on the given broker.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// channel failure.
    pub async fn queue_size(&self, broker: &str, queue: &str) -> Result<u32, ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        channel
            .queue_size(queue)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Purges all messages from a queue on the given broker.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// channel failure.
    pub async fn purge_queue(&self, broker: &str, queue: &str) -> Result<(), ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        channel
            .purge_queue(queue)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Purges a queue and the TTL delay bucket queues its publish route
    /// synthesizes (`delay.mode = ttl`).
    ///
    /// This is the queue-clearing operation behind `queue:clear`: a plain
    /// [`Self::purge_queue`] leaves deferred jobs sitting in the plan's
    /// synthesized `rabbit-rs.delay.*` bucket queues, where they dead-letter
    /// back into the cleared queue and still execute after the clear. The
    /// swept buckets are derived from the compiled delay plan for
    /// [`clear_route_destinations`] of the queue's broker.
    ///
    /// In plugin mode there is nothing to purge beyond the queue itself:
    /// plugin-mode delayed messages live on the delayed exchange path and
    /// cannot be purged selectively (they are already en route to their
    /// destination queues).
    ///
    /// A bucket that is already gone — swept, GC'd by its `x-expires`, or
    /// never declared — has nothing to purge. In `ttl_reliable` mode, only a
    /// typed `NOT_FOUND` (404) is skipped; other protocol errors propagate.
    /// Legacy TTL mode retains its historical behavior of skipping all
    /// protocol errors. Connection and authentication failures propagate.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure,
    /// channel failure, or a main-queue/bucket purge failure not skipped by
    /// the policy above.
    pub async fn clear_route(&self, broker: &str, queue: &str) -> Result<(), ClientError> {
        self.purge_queue(broker, queue).await?;

        let DelayStrategy::TtlBuckets(plan) = DelayStrategy::compile(&self.config) else {
            // Plugin and auto strategies route deferred messages through the
            // delayed exchange path; there are no bucket queues to sweep.
            return Ok(());
        };

        for destination in clear_route_destinations(&self.config, broker, queue) {
            for bucket in plan.buckets() {
                // `queue_for` only fails for a delay past the largest bucket;
                // a plan bucket always resolves into a concrete spec.
                let Ok(spec) = plan.queue_for(&destination, *bucket) else {
                    continue;
                };
                // A channel per bucket (the delay keep-alive's discipline): a
                // missing bucket's channel-closing 404 must not poison the
                // remaining buckets' purges.
                let channel = self.admin_channel(broker).await?;
                match channel.purge_queue(&spec.name).await {
                    Ok(()) => {}
                    // Legacy TTL keeps its historical protocol-error policy;
                    // reliable mode skips only a proven missing queue.
                    Err(error)
                        if error.kind() == TransportErrorKind::Protocol
                            && (self.config.delay().mode != DelayMode::TtlReliable
                                || error.protocol_code() == Some(404)) => {}
                    Err(error) => return Err(ClientError::transport(&error)),
                }
            }
        }
        Ok(())
    }

    /// Declares a queue on the given broker from a full spec.
    ///
    /// A failed declare closes the returned channel only: the admin-channel
    /// factory hands out a fresh channel on every call, so a protocol error
    /// (missing exchange, argument mismatch) never poisons the pool.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// channel failure.
    pub async fn declare_queue(&self, broker: &str, spec: &QueueSpec) -> Result<(), ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        channel
            .declare_queue(spec)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Declares a queue binding on the given broker.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// channel failure.
    pub async fn bind_queue(&self, broker: &str, spec: &BindingSpec) -> Result<(), ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        channel
            .bind_queue(spec)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Deletes a queue on the given broker.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// channel failure.
    pub async fn delete_queue(&self, broker: &str, queue: &str) -> Result<(), ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        channel
            .delete_queue(queue)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Deletes an exchange on the given broker.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// channel failure.
    pub async fn delete_exchange(&self, broker: &str, exchange: &str) -> Result<(), ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        channel
            .delete_exchange(exchange)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Verifies an exchange's existence with a passive declare, without
    /// creating it. The spec's kind and flags are ignored by the broker for
    /// a passive declaration.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the exchange is missing or the broker
    /// rejects the probe.
    pub async fn verify_exchange(&self, broker: &str, exchange: &str) -> Result<(), ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        let spec = ExchangeSpec {
            name: exchange.to_owned(),
            kind: ExchangeKind::Direct,
            durable: false,
            auto_delete: false,
            internal: false,
            arguments: Headers::new(),
        };
        channel
            .verify_exchange(&spec)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Fetches one message with `basic.get` on a dedicated admin channel,
    /// settling it according to `requeue` (`true`: inspect without consuming,
    /// `false`: acknowledge away). Returns `None` when the queue is empty.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// channel failure.
    pub async fn get_message(
        &self,
        broker: &str,
        queue: &str,
        requeue: bool,
    ) -> Result<Option<FetchedMessage>, ClientError> {
        self.ensure_open()?;
        let channel = self.admin_channel(broker).await?;
        channel
            .get_message(queue, requeue)
            .await
            .map_err(|error| ClientError::transport(&error))
    }

    /// Probes whether the broker supports the delayed-message plugin by
    /// declaring a throwaway `x-delayed-message` exchange.
    ///
    /// `Ok(false)` means the plugin is provably absent; an error means the
    /// probe was inconclusive (broker unreachable, permission denied, or any
    /// unexpected declare failure), leaving the caller free to degrade.
    ///
    /// The probe exchange is deleted before and after a successful declare,
    /// so a leftover exchange of another type can never turn a later probe
    /// into a false negative. A failed declare closes only its own channel.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, connection failure, or
    /// any declare error other than `NOT-IMPLEMENTED`.
    pub async fn probe_delay_plugin(&self, broker: &str) -> Result<bool, ClientError> {
        self.ensure_open()?;
        // Delete any stale probe exchange first: an exchange left over from
        // a previous process with different arguments would turn the declare
        // below into PRECONDITION_FAILED instead of NOT-IMPLEMENTED.
        let _ = self.delete_exchange(broker, DELAY_PROBE_EXCHANGE).await;

        // A fresh channel per probe: an unknown exchange type is a channel-
        // closing protocol error, and the admin-channel factory hands out a
        // new channel on every call, so the failed probe poisons nothing.
        let channel = self.admin_channel(broker).await?;
        let spec = ExchangeSpec {
            name: DELAY_PROBE_EXCHANGE.to_owned(),
            kind: ExchangeKind::Delayed(Box::new(ExchangeKind::Direct)),
            durable: true,
            auto_delete: false,
            internal: false,
            arguments: Headers::new(),
        };
        match channel.declare_exchange(&spec).await {
            Ok(()) => {
                let _ = channel.delete_exchange(DELAY_PROBE_EXCHANGE).await;
                Ok(true)
            }
            // The broker answered on a live channel that the exchange type
            // does not exist: the plugin is provably absent. The verdict keys
            // on the typed AMQP reply code — never on the Display text, whose
            // phrasing depends on the client and broker version.
            Err(error) if delay_plugin_absent(&error) => Ok(false),
            Err(error) => Err(ClientError::transport(&error)),
        }
    }

    /// Opens a publisher channel for admin operations on the broker
    /// coordinator's single connection, waiting for readiness.
    ///
    /// Admin operations ride the connection actor's recovery machinery
    /// instead of caching a second raw connection (issue #77, audit F-13):
    /// the channel fails while the connection is down and works again once
    /// recovery restores it, and no second AMQP connection per vhost is
    /// ever opened. The readiness wait is bounded by the configured
    /// consumer `wait_timeout` so a prolonged outage surfaces as a typed
    /// timeout instead of blocking the caller forever.
    ///
    /// # Errors
    ///
    /// Returns a typed error for an unknown broker, a permanently failed
    /// connection, a closed pool, or the readiness timeout elapsing.
    async fn admin_channel(&self, broker: &str) -> Result<Box<dyn PublisherChannel>, ClientError> {
        let coordinator = self.coordinator(broker).await?;
        let wait_timeout = self.config.consumer().wait_timeout;
        // The last typed coordinator error, shared with the acquisition
        // future so a readiness timeout can surface the underlying cause
        // (issue #285) instead of bare fabricated text.
        let last_coordinator_error: StdMutex<Option<String>> = StdMutex::new(None);
        let error_slot = &last_coordinator_error;
        let acquisition = async {
            // Spin on Ready like the consumer path: the actor's command
            // replies race the state watch (a channel request queued a beat
            // before the Ready transition is answered after the caller reads
            // the state), so a stable Ready cannot be treated as "wait for a
            // transition" — that parks against a healthy connection until the
            // deadline. Retrying under the same wait_timeout keeps the bound.
            self.wait_for_coordinator_ready(&coordinator, true, false, || async {
                match coordinator.admin_channel().await {
                    Ok(channel) => Some(channel),
                    Err(error) => {
                        *lock(error_slot) = Some(error.to_string());
                        None
                    }
                }
            })
            .await
        };
        tokio::time::timeout(wait_timeout, acquisition)
            .await
            .map_err(|_elapsed| {
                let cause = last_reported_cause(&last_coordinator_error);
                ClientError::transport(&TransportError::connection(format!(
                    "broker '{broker}' did not become ready for the admin operation within {wait_timeout:?}{cause}"
                )))
            })?
    }

    /// Waits for a coordinator-owned resource to become available.
    ///
    /// Loops: bail when the client closed, try the operation, then handle the
    /// coordinator's state — `FailedPermanent` and `Closed` are terminal, on
    /// `Ready` the resource may appear at any moment (`spin_on_ready` retries
    /// with a yield; reliable consumers first await publisher adoption), and
    /// any other state can only produce
    /// the resource through a transition: wait for the coordinator to leave
    /// what was just observed so the deadline — and other tasks — can make
    /// progress.
    async fn wait_for_coordinator_ready<T, F, Fut>(
        &self,
        coordinator: &RecoveryCoordinatorHandle,
        spin_on_ready: bool,
        wait_for_adoption: bool,
        try_op: F,
    ) -> Result<T, ClientError>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Option<T>>,
    {
        loop {
            if self.is_closed() {
                return Err(ClientError::closed());
            }
            if let Some(value) = try_op().await {
                return Ok(value);
            }
            match coordinator.state() {
                crate::recovery::ConnectionState::FailedPermanent { kind, reason } => {
                    return Err(ClientError::transport(
                        &crate::pool::recovery_coordinator::transport_error_from_kind(
                            kind,
                            format!("broker connection failed permanently: {reason}"),
                        ),
                    ));
                }
                crate::recovery::ConnectionState::Closed => {
                    return Err(ClientError::closed());
                }
                crate::recovery::ConnectionState::Ready { .. } if spin_on_ready => {
                    if wait_for_adoption
                        && coordinator.wait_for_publisher_adoption().await.is_none()
                    {
                        return Err(ClientError::closed());
                    }
                    tokio::task::yield_now().await;
                }
                observed => {
                    if coordinator.wait_for_transition(&observed).await.is_none() {
                        return Err(ClientError::closed());
                    }
                }
            }
        }
    }

    /// Spawns the broker coordinator (and its connection actor) without
    /// waiting for readiness, so tests can trigger connection establishment
    /// on a runtime and then observe the state off-runtime.
    #[cfg(test)]
    pub(crate) async fn establish_coordinator_for_tests(
        &self,
        broker: &str,
    ) -> Result<(), ClientError> {
        self.coordinator(broker).await.map(drop)
    }

    /// Replaces the cached publisher for `broker` with one whose blind
    /// publish pump is already closed (its intake receiver is gone), keeping
    /// the pool itself open so tests can pin the closed-pump contract of the
    /// blind publish paths.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the broker connection or channel fails.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn install_closed_pump_publisher_for_tests(
        &self,
        broker: &str,
    ) -> Result<(), ClientError> {
        let channel = self.admin_channel(broker).await?;
        let publisher =
            PublisherActor::with_closed_pump_for_tests(channel.into(), self.publisher_config);
        lock(&self.publishers).insert(broker.to_owned(), publisher);
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn simulate_connection_loss_for_tests(
        &self,
        broker: &str,
        error: TransportError,
    ) -> Result<(), ClientError> {
        let coord = lock(&self.coordinators)
            .get(broker)
            .cloned()
            .ok_or_else(|| {
                ClientError::new(ClientErrorKind::Configuration, "coordinator not found")
            })?;
        coord
            .connection_lost(error)
            .await
            .map_err(|_| ClientError::closed())
    }

    /// Returns whether this pool has entered its terminal closed state.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        !matches!(*lock(&self.lifecycle), PoolLifecycle::Open { .. })
    }

    /// Closes publisher actors and broker connections exactly once.
    ///
    /// # Errors
    ///
    /// Returns the first actor or transport shutdown failure.
    pub async fn close(&self) -> Result<(), ClientError> {
        {
            let mut lifecycle = lock(&self.lifecycle);
            match *lifecycle {
                PoolLifecycle::Open { .. } => *lifecycle = PoolLifecycle::Closing,
                PoolLifecycle::Closing | PoolLifecycle::Closed => return Ok(()),
            }
        }

        let consumers = std::mem::take(&mut *lock(&self.consumers));
        let mut first_error = None;
        for consumer in consumers.into_values() {
            if let Err(error) = consumer.close().await
                && first_error.is_none()
            {
                first_error = Some(ClientError::consumer(&error));
            }
        }

        let coordinators = std::mem::take(&mut *lock(&self.coordinators));
        for coordinator in coordinators.into_values() {
            if let Err(error) = coordinator.close().await
                && first_error.is_none()
            {
                first_error = Some(ClientError::new(
                    ClientErrorKind::Transport,
                    error.to_string(),
                ));
            }
        }

        let publishers = std::mem::take(&mut *lock(&self.publishers));
        for publisher in publishers.into_values() {
            if let Err(error) = publisher.close().await
                && error.kind() != PublishErrorKind::Closed
                && first_error.is_none()
            {
                first_error = Some(ClientError::publish(&error));
            }
        }

        *lock(&self.lifecycle) = PoolLifecycle::Closed;
        first_error.map_or(Ok(()), Err)
    }

    async fn publisher(&self, broker: &str) -> Result<PublisherHandle, ClientError> {
        let generation = self.open_generation()?;
        if let Some(publisher) = self.ready(generation, &self.publishers, broker)? {
            return Ok(publisher);
        }
        let initializer = initializer(&self.publisher_initializers, broker);
        let _initializing = initializer.lock().await;
        if let Some(publisher) = self.ready(generation, &self.publishers, broker)? {
            return Ok(publisher);
        }

        let coordinator = self.coordinator(broker).await?;
        let confirm_timeout = self.publisher_config.confirm_timeout;
        let acquisition = async {
            let publisher = loop {
                if self.is_closed() {
                    return Err(ClientError::closed());
                }
                if let Ok(publisher) = coordinator.publisher().await {
                    break publisher;
                }
                // Park on a real signal, never a spin: the previous
                // `wait_for_state` predicate matched the current
                // Connecting/Recovering state instantly, burning the caller
                // hot until the broker became reachable (issue #196). The
                // publisher slot is installed AFTER the `Ready` transition
                // with no further state change, so the wait selects on both
                // the slot's own readiness signal and any state transition
                // (terminal failures must fail fast, not at the timeout).
                let observed = coordinator.state();
                if let crate::recovery::ConnectionState::FailedPermanent { kind, reason } = observed
                {
                    // Same contract as the consumer/admin readiness wait
                    // (issue #285): surface the pool's published reason — the
                    // actual refusal text — not a bare state notice.
                    return Err(ClientError::transport(
                        &crate::pool::recovery_coordinator::transport_error_from_kind(
                            kind,
                            format!("broker connection failed permanently: {reason}"),
                        ),
                    ));
                }
                if matches!(observed, crate::recovery::ConnectionState::Closed) {
                    return Err(ClientError::closed());
                }
                let wake = tokio::select! {
                    publisher = coordinator.wait_for_publisher() => publisher.map(Some),
                    next = coordinator.wait_for_transition(&observed) => next.map(|_| None),
                };
                match wake {
                    Some(Some(publisher)) => break publisher,
                    Some(None) => {}
                    None => return Err(ClientError::closed()),
                }
                if self.is_closed() {
                    return Err(ClientError::closed());
                }
            };
            if self.commit(generation, &self.publishers, broker, publisher.clone()) {
                Ok(publisher)
            } else {
                let _ = publisher.close().await;
                Err(ClientError::closed())
            }
        };
        // The publisher acquisition shares the publication's own confirm
        // budget: a publication that cannot even reach an actor must fail at
        // the same timeout the confirmed wait would (bounded, loud — issue
        // #196). Re-buffering callers retry with the same request.
        if let Ok(result) = tokio::time::timeout(confirm_timeout, acquisition).await {
            result
        } else {
            Err(ClientError::retryable_acquisition(format!(
                "broker '{broker}': publisher acquisition timed out after {confirm_timeout:?} (confirm timeout)"
            )))
        }
    }

    async fn coordinator(&self, broker: &str) -> Result<RecoveryCoordinatorHandle, ClientError> {
        let broker_config = self.config.broker(broker).cloned().ok_or_else(|| {
            ClientError::new(
                ClientErrorKind::Configuration,
                format!("brokers.{broker}: unknown broker"),
            )
        })?;
        let generation = self.open_generation()?;
        if let Some(coordinator) = self.ready(generation, &self.coordinators, broker)? {
            return Ok(coordinator);
        }
        let initializer = initializer(&self.coordinator_initializers, broker);
        let _initializing = initializer.lock().await;
        if let Some(coordinator) = self.ready(generation, &self.coordinators, broker)? {
            return Ok(coordinator);
        }

        let coordinator_config = RecoveryCoordinatorConfig {
            broker: broker_config,
            policy: crate::recovery::RecoveryPolicy::default(),
            publisher_config: self.publisher_config,
            config: self.config.clone(),
            metrics: self.metrics.clone(),
            requested_profiles: self.requested_profiles.clone(),
        };
        let coordinator = RecoveryCoordinator::spawn(&self.transport, coordinator_config);
        if self.commit(generation, &self.coordinators, broker, coordinator.clone()) {
            Ok(coordinator)
        } else {
            let _ = coordinator.close().await;
            Err(ClientError::closed())
        }
    }

    fn ensure_open(&self) -> Result<(), ClientError> {
        self.open_generation().map(|_| ())
    }

    fn open_generation(&self) -> Result<u64, ClientError> {
        match *lock(&self.lifecycle) {
            PoolLifecycle::Open { generation } => Ok(generation),
            PoolLifecycle::Closing | PoolLifecycle::Closed => Err(ClientError::closed()),
        }
    }

    fn ready<T: Clone>(
        &self,
        generation: u64,
        registry: &StdMutex<HashMap<String, T>>,
        key: &str,
    ) -> Result<Option<T>, ClientError> {
        let lifecycle = lock(&self.lifecycle);
        if !matches!(
            *lifecycle,
            PoolLifecycle::Open {
                generation: current
            } if current == generation
        ) {
            return Err(ClientError::closed());
        }
        Ok(lock(registry).get(key).cloned())
    }

    fn commit<T>(
        &self,
        generation: u64,
        registry: &StdMutex<HashMap<String, T>>,
        key: &str,
        resource: T,
    ) -> bool {
        let lifecycle = lock(&self.lifecycle);
        if !matches!(
            *lifecycle,
            PoolLifecycle::Open {
                generation: current
            } if current == generation
        ) {
            return false;
        }
        lock(registry).insert(key.to_owned(), resource);
        true
    }
}

fn lock<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The formatted cause of the last failed acquisition attempt, empty when no
/// attempt reported an error before the readiness timeout fired.
fn last_reported_cause(slot: &StdMutex<Option<String>>) -> String {
    lock(slot)
        .as_ref()
        .map_or(String::new(), |error| format!(": {error}"))
}

fn initializer(initializers: &Initializers, key: &str) -> Arc<AsyncMutex<()>> {
    lock(initializers)
        .entry(key.to_owned())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

fn publisher_config(config: &ValidatedConfig) -> PublisherConfig {
    let publisher = config.publisher();
    let safety = publisher.effective_safety();
    PublisherConfig::with_safety(DEFAULT_BUFFER_CAPACITY, publisher.confirm_timeout, safety)
}

/// Stable classification for failures at the integrated client-pool boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientErrorKind {
    Configuration,
    Backpressure,
    Publish,
    Consumer,
    Transport,
    Closed,
}

/// Error returned by the integrated process-local client pool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientError {
    kind: ClientErrorKind,
    message: String,
    retryable_before_admission: bool,
}

impl ClientError {
    #[must_use]
    pub const fn kind(&self) -> ClientErrorKind {
        self.kind
    }

    fn new(kind: ClientErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable_before_admission: false,
        }
    }

    fn closed() -> Self {
        Self::new(ClientErrorKind::Closed, "native client pool is closed")
    }

    fn retryable_acquisition(message: impl Into<String>) -> Self {
        let mut error = Self::new(ClientErrorKind::Publish, message);
        error.retryable_before_admission = true;
        error
    }

    fn publish(error: &PublishError) -> Self {
        let kind = match error.kind() {
            PublishErrorKind::Transport
                if error
                    .transport_source()
                    .is_some_and(|source| source.kind() == TransportErrorKind::Configuration) =>
            {
                ClientErrorKind::Configuration
            }
            PublishErrorKind::Backpressure => ClientErrorKind::Backpressure,
            PublishErrorKind::Closed => ClientErrorKind::Closed,
            PublishErrorKind::Transport => ClientErrorKind::Transport,
            PublishErrorKind::InvalidRequest
            | PublishErrorKind::Nack
            | PublishErrorKind::Timeout
            | PublishErrorKind::Unconfirmed => ClientErrorKind::Publish,
        };
        Self::new(kind, error.to_string())
    }

    fn transport(error: &TransportError) -> Self {
        let kind = if error.kind() == TransportErrorKind::Configuration {
            ClientErrorKind::Configuration
        } else {
            ClientErrorKind::Transport
        };
        Self::new(kind, error.to_string())
    }

    fn consumer(error: &ConsumerError) -> Self {
        let kind = if error
            .transport_source()
            .is_some_and(|source| source.kind() == TransportErrorKind::Configuration)
        {
            ClientErrorKind::Configuration
        } else {
            ClientErrorKind::Consumer
        };
        Self::new(kind, error.to_string())
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ClientError {}

#[cfg(test)]
mod tests {
    use super::{ClientError, ClientErrorKind, delay_plugin_absent};
    use crate::consumer::ConsumerError;
    use crate::publisher::PublishError;
    use crate::transport::TransportError;

    #[test]
    fn transport_configuration_errors_keep_their_client_classification() {
        let error = TransportError::config("properties.message_id: invalid");
        assert_eq!(
            ClientError::transport(&error).kind(),
            ClientErrorKind::Configuration
        );
        assert_eq!(
            ClientError::publish(&PublishError::from_transport(error.clone())).kind(),
            ClientErrorKind::Configuration
        );
        assert_eq!(
            ClientError::consumer(&ConsumerError::from_transport(error)).kind(),
            ClientErrorKind::Configuration
        );
        let ordinary = TransportError::connection("disconnected");
        assert_eq!(
            ClientError::transport(&ordinary).kind(),
            ClientErrorKind::Transport
        );
        assert_eq!(
            ClientError::publish(&PublishError::from_transport(ordinary.clone())).kind(),
            ClientErrorKind::Transport
        );
        assert_eq!(
            ClientError::consumer(&ConsumerError::from_transport(ordinary)).kind(),
            ClientErrorKind::Consumer
        );
    }

    /// The delay-plugin verdict keys on the AMQP reply code the transport
    /// extracted from the broker's exception, never on the Display text: a
    /// typed `540 NOT_IMPLEMENTED` with arbitrary text classifies as
    /// plugin-absent, a typed `406` whose text does not name the exchange
    /// type stays inconclusive, and an error without a typed code never
    /// classifies — even when its Display text repeats the legacy strings the
    /// detection used to scrape.
    #[test]
    fn delay_plugin_absent_keys_on_typed_reply_codes() {
        let not_implemented = TransportError::protocol_with_code(
            540,
            "broker phrasing that names neither the legacy code nor the exchange type",
        );
        assert!(
            delay_plugin_absent(&not_implemented),
            "a typed 540 must classify as plugin-absent regardless of Display text"
        );

        // RabbitMQ 4.x answers the unknown exchange type with a channel-
        // closing PRECONDITION_FAILED that names the type.
        let precondition_unknown_type = TransportError::protocol_with_code(
            406,
            "PRECONDITION_FAILED - unknown exchange type 'x-delayed-message'",
        );
        assert!(
            delay_plugin_absent(&precondition_unknown_type),
            "a typed 406 naming the exchange type must classify as plugin-absent"
        );

        // An unrelated 406 argument mismatch must stay inconclusive: a probe
        // declare that clashed with existing topology must not report the
        // plugin as absent.
        let precondition_mismatch = TransportError::protocol_with_code(
            406,
            "PRECONDITION_FAILED - inequivalent arg 'durable' for exchange 'rabbit-rs.probe.delayed'",
        );
        assert!(
            !delay_plugin_absent(&precondition_mismatch),
            "a 406 argument mismatch must stay inconclusive"
        );

        let untyped =
            TransportError::protocol("NOT-IMPLEMENTED - unknown exchange type 'x-delayed-message'");
        assert!(
            !delay_plugin_absent(&untyped),
            "an error without a typed reply code must never classify, \
             whatever its Display text says"
        );
    }
}
