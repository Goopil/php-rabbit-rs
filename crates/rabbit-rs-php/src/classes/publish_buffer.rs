//! Shared application-side publish buffer.
//!
//! The buffer batches PHP-to-transport boundary crossings: `Pool::publish`
//! enqueues accepted publications and flushes them in batches once a
//! threshold or interval is reached. The threshold/interval auto-flush is
//! **pipelined** (Round D, issue #41): the batch is spawned on the runtime
//! and `publish` returns before confirmations resolve, while every
//! non-confirmed outcome is surfaced to PHP through the pending-error queue
//! (`drainErrors` / the next publish/flush/pop/stats operation). Explicit
//! flush paths (`flush_all`, teardown) stay synchronous with full-deadline
//! semantics and quiesce outstanding pipelined drains first, so their
//! documented flush-barrier contracts are unchanged.
//!
//! The interval deadline is armed by the first publication of a batch and
//! enforced by a background timer task, so a batch is flushed once its
//! oldest publication is older than the interval even when the process
//! never publishes, pops, or flushes again (a lone FPM publish reaches the
//! broker within the interval instead of sitting in process memory).
//! Consumers additionally hold a clone of this buffer and drain it before
//! waiting for deliveries: this keeps the pop-visible guarantee synchronous
//! even when the configured interval is large.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use std::time::Instant;

use ext_php_rs::prelude::PhpResult;
use tokio::task::JoinHandle;

use rabbit_rs_core::client::{ClientError, ClientErrorKind, ClientPool};
use rabbit_rs_core::pool::ConnectionHandle;
use rabbit_rs_core::publisher::{PublishOutcome, PublishRequest};

use crate::classes::exception::{
    backpressure_exception, client_exception, rabbit_exception, rabbit_exception_message,
};
use crate::conversion::NativePublish;

/// Buffer threshold: flush when this many messages are buffered.
pub(crate) const BUFFER_THRESHOLD: usize = 64;
/// Maximum number of buffered publish requests before flushing is forced.
pub(crate) const PUBLISH_BUFFER_MAX_MESSAGES: usize = 4096;
/// Maximum cumulative buffered payload bytes before flushing is forced.
pub(crate) const PUBLISH_BUFFER_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Fixed wall-clock budget for the destructor flush (audit F-18): a stalled
/// broker must not hold process teardown hostage for up to the per-message
/// timeout (30 s default, 24 h ceiling). Explicit `flush()` keeps the
/// caller's full-deadline semantics. The budget is ONE shared deadline across
/// the whole destructor flush: outstanding pipelined drains are quiesced and
/// the still-buffered batch is flushed inside it, not one budget each.
/// `block_on` scheduling overhead around the deadline is not part of the
/// bound.
pub(crate) const TEARDOWN_FLUSH_BUDGET: Duration = Duration::from_millis(500);
/// Cap on concurrent spawned drains: when the cap is hit the flushing
/// `publish()` blocks briefly and then reports backpressure, so the drain
/// pipeline cannot pile up unbounded tasks (Round D Phase 2).
const MAX_CONCURRENT_DRAINS: usize = 8;
/// Cap on pending error records awaiting PHP surfacing. On overflow the
/// oldest record is evicted and counted in `dropped_error_records_total`
/// (surfaced by `stats()` and `droppedErrorRecordsTotal()`).
const MAX_PENDING_ERRORS: usize = 4096;

/// One non-confirmed publish outcome awaiting PHP surfacing.
///
/// The pipelined drain cannot raise from `publish()` (it already returned),
/// so outcomes land here and surface at the next PHP-visible operation —
/// the same pattern as consumer settlement errors after a pop.
#[derive(Clone, Debug)]
pub struct PendingPublishError {
    pub(crate) message_id: String,
    pub(crate) kind: String,
    pub(crate) message: String,
}

/// Buffered publications and their cumulative payload bytes.
///
/// One mutex guards both so a concurrent `take` can never observe the Vec
/// without its byte accounting (or vice versa): `rebuffer` runs on drain
/// threads while `enqueue`/`take` run on the PHP thread, and split updates
/// left a window where `take` subtracted payload bytes the counter had not
/// credited yet — `attempt to subtract with overflow` under debug builds,
/// poisoned mutexes, and a process abort in the Coverage CI job.
#[derive(Default)]
struct Buffered {
    publishes: Vec<NativePublish>,
    bytes: usize,
}

#[derive(Default)]
struct TimerState {
    handles: Vec<JoinHandle<()>>,
    // Timed-out quiesce can restore a handle without restoring its ownership.
    owner: Option<tokio::task::Id>,
}

/// Shared publish buffer with batched flush semantics.
pub struct PublishBuffer {
    client: Arc<ClientPool>,
    handle: Arc<ConnectionHandle>,
    buffer: std::sync::Mutex<Buffered>,
    last_flush: std::sync::Mutex<Option<Instant>>,
    /// Publications discarded without confirmed delivery: deadline-expired
    /// drops in `rebuffer`, unattempted batches on a closing client, and
    /// unconfirmed leftovers at teardown (audit F-18).
    dropped_publications: AtomicU64,
    /// Non-confirmed publish outcomes awaiting PHP surfacing (bounded).
    pending_errors: std::sync::Mutex<VecDeque<PendingPublishError>>,
    /// Pending error records evicted by the bounded queue before PHP could
    /// observe them.
    dropped_error_records: AtomicU64,
    /// Spawned pipelined drains, retained for explicit flush and teardown.
    drain_handles: std::sync::Mutex<Vec<JoinHandle<()>>>,
    /// Spawned deadline timers, abortable while they sleep: `quiesce`
    /// cancels them so an explicit flush keeps full-deadline semantics over
    /// the still-buffered batch (a timer never holds a taken batch).
    timer_handles: std::sync::Mutex<TimerState>,
    /// Bounded concurrent spawned drains (backpressure when the pipeline
    /// falls behind production).
    drain_permits: Arc<tokio::sync::Semaphore>,
    /// Set once the destructor flush ran: drains completing afterwards
    /// count their publications as dropped instead of re-buffering them
    /// into a buffer nobody will flush again.
    tearing_down: AtomicBool,
    #[cfg(test)]
    timer_saturation_hook: std::sync::Mutex<
        Option<(
            std::sync::mpsc::SyncSender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    timer_start_hook: std::sync::Mutex<
        Option<(
            std::sync::mpsc::SyncSender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    timer_permit_hook: std::sync::Mutex<
        Option<(
            std::sync::mpsc::SyncSender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    /// Time-based flush trigger interval. Wired from the validated
    /// configuration (`publisher.flush_interval`, default 1 millisecond —
    /// issue #194); the test surface overrides it so tests can fill the
    /// buffer past the message ceiling without a flush trigger stealing the
    /// publications mid-fill.
    flush_interval: Duration,
    /// Message-count flush trigger. Defaults to [`BUFFER_THRESHOLD`]; the
    /// test surface overrides it (above the message ceiling) so tests can
    /// drive the buffer to the ceiling through the synchronous overflow
    /// path instead of pipelined drains, whose re-buffer/flush cycling is
    /// scheduling-dependent.
    flush_threshold: usize,
}

impl PublishBuffer {
    pub fn new(
        client: Arc<ClientPool>,
        handle: Arc<ConnectionHandle>,
        flush_interval: Duration,
    ) -> Self {
        Self {
            client,
            handle,
            buffer: std::sync::Mutex::new(Buffered::default()),
            last_flush: std::sync::Mutex::new(None),
            dropped_publications: AtomicU64::new(0),
            pending_errors: std::sync::Mutex::new(VecDeque::new()),
            dropped_error_records: AtomicU64::new(0),
            drain_handles: std::sync::Mutex::new(Vec::new()),
            timer_handles: std::sync::Mutex::new(TimerState::default()),
            drain_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DRAINS)),
            tearing_down: AtomicBool::new(false),
            #[cfg(test)]
            timer_saturation_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            timer_start_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            timer_permit_hook: std::sync::Mutex::new(None),
            flush_interval,
            flush_threshold: BUFFER_THRESHOLD,
        }
    }

    /// Overrides the message-count flush trigger (test surface only: a
    /// threshold above the message ceiling disables the pipelined auto-flush
    /// so the synchronous overflow path drives the ceiling refusal
    /// deterministically).
    #[cfg(feature = "extension-tests")]
    pub(crate) fn with_flush_threshold(mut self, threshold: usize) -> Self {
        self.flush_threshold = threshold;
        self
    }

    /// Returns the number of publications discarded without confirmed
    /// delivery (deadline-expired, closing-client, or teardown drops).
    pub fn dropped_publications(&self) -> u64 {
        self.dropped_publications.load(Ordering::Relaxed)
    }

    /// Returns the number of pending error records evicted before PHP could
    /// observe them.
    pub fn dropped_error_records(&self) -> u64 {
        self.dropped_error_records.load(Ordering::Relaxed)
    }

    /// Records a non-confirmed publish outcome for PHP surfacing.
    ///
    /// The queue is bounded: past [`MAX_PENDING_ERRORS`] the oldest record
    /// is evicted and counted, so a drain storm can never grow memory
    /// unbounded and the loss remains observable via the pool's counter.
    fn record_error(&self, error: PendingPublishError) {
        let mut pending = self
            .pending_errors
            .lock()
            .expect("pending publish errors mutex poisoned");
        if pending.len() >= MAX_PENDING_ERRORS {
            pending.pop_front();
            self.dropped_error_records.fetch_add(1, Ordering::Relaxed);
        }
        pending.push_back(error);
    }

    /// Removes only the oldest error, leaving the rest available to callers.
    pub(crate) fn take_next_error(&self) -> Option<PendingPublishError> {
        self.pending_errors
            .lock()
            .expect("pending publish errors mutex poisoned")
            .pop_front()
    }

    /// Drains and returns every pending publish error record.
    ///
    /// # Panics
    ///
    /// Panics if the guarded internal mutex was poisoned by a panicked drain.
    pub fn take_errors(&self) -> Vec<PendingPublishError> {
        self.pending_errors
            .lock()
            .expect("pending publish errors mutex poisoned")
            .drain(..)
            .collect()
    }

    /// Returns whether the buffer cannot accept `payload_bytes` more bytes.
    ///
    /// # Panics
    ///
    /// Panics if the guarded internal mutex was poisoned by a panicked drain.
    pub fn would_overflow(&self, payload_bytes: usize) -> bool {
        let buffered = self.buffer.lock().expect("publish buffer mutex poisoned");
        buffered.publishes.len() >= PUBLISH_BUFFER_MAX_MESSAGES
            || buffered.bytes + payload_bytes > PUBLISH_BUFFER_MAX_BYTES
    }

    /// Buffers one accepted publication.
    ///
    /// The first publication of a batch arms the interval deadline so a
    /// batch is time-flushed even when it never reaches the size threshold
    /// (issue #96): the deadline is enforced by [`Self::ensure_flush_timer`]
    /// and evaluated by the next publish, whichever comes first.
    ///
    /// Returns whether this publication started a new batch (the buffer was
    /// empty), so the caller can arm the interval timer.
    ///
    /// # Panics
    ///
    /// Panics if the guarded internal mutex was poisoned by a panicked drain.
    pub fn enqueue(&self, publish: NativePublish) -> bool {
        let payload_bytes = publish.request.payload.len();
        let was_empty;
        {
            let mut buffered = self.buffer.lock().expect("publish buffer mutex poisoned");
            was_empty = buffered.publishes.is_empty();
            buffered.publishes.push(publish);
            buffered.bytes += payload_bytes;
        }
        if was_empty {
            *self.last_flush.lock().expect("last_flush mutex poisoned") = Some(Instant::now());
        }
        was_empty
    }

    /// Returns whether the buffer reached a flush trigger.
    ///
    /// The interval clock is armed by the first publication of each batch
    /// (an enqueue into an empty buffer) and reset by every flush, so the
    /// deadline measures how long the oldest buffered publication has been
    /// waiting: a batch is flushed once it is older than the interval even
    /// if it never reaches the size threshold.
    ///
    /// # Panics
    ///
    /// Panics if the guarded internal mutex was poisoned by a panicked drain.
    pub fn should_flush(&self) -> bool {
        self.buffered_len() >= self.flush_threshold
            || self
                .last_flush
                .lock()
                .expect("last_flush mutex poisoned")
                .is_some_and(|instant| instant.elapsed() >= self.flush_interval)
    }

    /// Returns the number of buffered publications.
    ///
    /// # Panics
    ///
    /// Panics if the guarded internal mutex was poisoned by a panicked drain.
    pub fn buffered_len(&self) -> usize {
        self.buffer
            .lock()
            .expect("publish buffer mutex poisoned")
            .publishes
            .len()
    }

    /// Returns the cumulative buffered payload bytes.
    ///
    /// # Panics
    ///
    /// Panics if the guarded internal mutex was poisoned by a panicked drain.
    pub fn buffered_bytes(&self) -> usize {
        self.buffer
            .lock()
            .expect("publish buffer mutex poisoned")
            .bytes
    }

    /// Returns whether the buffer holds at least one publication.
    fn is_empty(&self) -> bool {
        self.buffered_len() == 0
    }

    /// Drains the buffer, keeping the byte counter in sync.
    fn take(&self) -> Vec<NativePublish> {
        let mut buffered = self.buffer.lock().expect("publish buffer mutex poisoned");
        buffered.bytes = 0;
        std::mem::take(&mut buffered.publishes)
    }

    /// Re-buffers publications whose flush failed, keeping the byte counter
    /// in sync, or counts them as dropped after teardown or pool closure.
    /// Publications whose deadline already expired are dropped
    /// (counted in `dropped_publications`): they can never succeed and would
    /// poison every subsequent flush.
    /// Re-buffered publications may exceed the buffer ceiling: they were
    /// already accepted (a `message_id` was returned) and are never dropped
    /// while they can still be delivered.
    fn rebuffer_or_drop(&self, publishes: Vec<NativePublish>) {
        let mut buffered = self.buffer.lock().expect("publish buffer mutex poisoned");
        if self.tearing_down.load(Ordering::Acquire) || self.client.is_closed() {
            self.dropped_publications.fetch_add(
                u64::try_from(publishes.len()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
            return;
        }
        let now = tokio::time::Instant::now();
        let total = publishes.len();
        let retriable: Vec<NativePublish> = publishes
            .into_iter()
            .filter(|publish| publish.request.deadline > now)
            .collect();
        let expired = total - retriable.len();
        if expired > 0 {
            self.dropped_publications.fetch_add(
                u64::try_from(expired).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        let bytes = Self::payload_bytes(&retriable);
        buffered.publishes.extend(retriable);
        buffered.bytes += bytes;
    }

    /// Waits for every spawned drain to complete.
    ///
    /// Called before every synchronous flush so re-buffered publications
    /// are visible to it, and by the explicit `flush()`/`close()`/destructor
    /// paths.
    ///
    /// # Panics
    ///
    /// Panics if the drain-handle mutex was poisoned by a panicked drain.
    pub fn quiesce(&self) {
        self.quiesce_within(None);
    }

    /// [`Self::quiesce`] bounded by a caller-provided deadline: the
    /// destructor shares one deadline between this wait and the final batch
    /// flush instead of composing two sequential budgets (audit F-18).
    ///
    /// # Panics
    ///
    /// Panics if the drain-handle mutex was poisoned by a panicked drain.
    fn quiesce_within(&self, deadline: Option<tokio::time::Instant>) {
        self.handle.runtime().block_on(async {
            loop {
                let timers = {
                    let mut timers = self
                        .timer_handles
                        .lock()
                        .expect("timer handles mutex poisoned");
                    timers.owner = None;
                    std::mem::take(&mut timers.handles)
                };
                for timer in &timers {
                    timer.abort();
                }
                // A firing timer may already be registering a drain. Join it
                // before collecting drains so that registration cannot race us.
                let mut timers = timers.into_iter();
                while let Some(mut timer) = timers.next() {
                    if let Some(deadline) = deadline {
                        if tokio::time::timeout_at(deadline, &mut timer).await.is_err() {
                            let mut handles = self
                                .timer_handles
                                .lock()
                                .expect("timer handles mutex poisoned");
                            handles.handles.push(timer);
                            handles.handles.extend(timers);
                            return;
                        }
                    } else {
                        let _ = timer.await;
                    }
                }
                let handles = std::mem::take(
                    &mut *self
                        .drain_handles
                        .lock()
                        .expect("drain handles mutex poisoned"),
                );
                if handles.is_empty() {
                    if self
                        .timer_handles
                        .lock()
                        .expect("timer handles mutex poisoned")
                        .handles
                        .is_empty()
                    {
                        return;
                    }
                    continue;
                }
                let mut handles = handles.into_iter();
                while let Some(mut handle) = handles.next() {
                    if let Some(deadline) = deadline {
                        if tokio::time::timeout_at(deadline, &mut handle)
                            .await
                            .is_err()
                        {
                            let mut tracked = self
                                .drain_handles
                                .lock()
                                .expect("drain handles mutex poisoned");
                            tracked.push(handle);
                            tracked.extend(handles);
                            return;
                        }
                    } else {
                        let _ = handle.await;
                    }
                }
                // A saturated drain may have armed another timer.
            }
        });
    }

    /// Sends one batch through the client synchronously, re-buffering on
    /// failure. Kept for the explicit full-deadline flush paths.
    fn flush_batch(&self, publishes: Vec<NativePublish>, record_all: bool) -> PhpResult<()> {
        if publishes.is_empty() {
            return Ok(());
        }

        // Keep the original requests so a failed flush can re-buffer them.
        let requests = Self::drain_requests(&publishes);

        match self
            .handle
            .runtime()
            .block_on(self.client.publish_batch(requests))
        {
            Ok(outcomes) => {
                // Every outcome is inspected before anything is raised so a
                // failure never short-circuits the buffer decisions. With the
                // current `publish_batch` contract this arm only ever sees
                // `Confirmed` and `Returned` outcomes: per-message failures
                // such as backpressure or timeout are folded into the
                // batch-level `Err` below, which re-buffers every request.
                let mut first_error = None;
                for outcome in outcomes {
                    let PublishOutcome::Returned { message_id, reply } = outcome else {
                        continue;
                    };
                    // `Returned` is the only non-confirmed outcome here. An
                    // unroutable message is definitive: re-buffering it would
                    // loop forever. The first failure is raised when the
                    // flush returns; every surplus outcome is recorded in the
                    // pending-error queue so it surfaces at the next
                    // operation — exactly like the pipelined drains record
                    // their returned outcomes — instead of being discarded.
                    let error = PendingPublishError {
                        message_id: message_id.as_ref().to_owned(),
                        kind: "Returned".to_owned(),
                        message: format!(
                            "message {message_id} was returned as unroutable (AMQP {})",
                            reply.code
                        ),
                    };
                    if first_error.is_none() && !record_all {
                        first_error = Some(rabbit_exception_message(error.message.clone()));
                    } else {
                        self.record_error(error);
                    }
                }
                first_error.map_or(Ok(()), Err)
            }
            Err(error) => {
                if record_all {
                    for publish in &publishes {
                        self.record_error(PendingPublishError {
                            message_id: publish.request.properties.message_id.as_ref().to_owned(),
                            kind: client_error_kind(&error).to_owned(),
                            message: error.to_string(),
                        });
                    }
                }
                // `publish_batch` discards per-message results after the first
                // terminal failure, so every request of this flush is
                // un-attempted or of unknown state. Conservatively re-buffer
                // the retriable ones, oldest first, so the next flush retries
                // them; duplicates are permitted and identifiable via
                // `message_id`. A closing pool must not re-buffer: those
                // publications can never be sent again, so they are counted
                // as dropped instead of vanishing silently (audit F-18).
                if matches!(error.kind(), ClientErrorKind::Closed) {
                    self.dropped_publications.fetch_add(
                        u64::try_from(publishes.len()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                } else {
                    self.rebuffer_or_drop(publishes);
                }
                client_exception(&error)
            }
        }
    }

    /// Flushes the buffer by spawning the batch on the runtime (pipelined).
    ///
    /// Called by the `publish()` auto-flush triggers. The PHP thread returns
    /// immediately; the spawned drain awaits the batch outcomes and records
    /// every non-confirmed outcome in the pending-error queue for PHP to
    /// surface at the next operation. Backpressure when the drain falls
    /// behind: the caller briefly waits for a drain slot, and past the
    /// budget the publications are re-buffered and a `BackpressureException`
    /// is raised.
    fn flush_pipelined(self: &Arc<Self>, publishes: Vec<NativePublish>) -> PhpResult<()> {
        if publishes.is_empty() {
            return Ok(());
        }

        // Bounded pile-up: block briefly for a drain slot. Steady state at
        // the measured ceiling holds ~1-3 concurrent drains, so the cap
        // never binds in normal operation. The timeout is created inside
        // the async block so the timer registers on the runtime the
        // `block_on` enters.
        let Ok(Ok(permit)) = self.handle.runtime().block_on(async {
            tokio::time::timeout(
                TEARDOWN_FLUSH_BUDGET,
                self.drain_permits.clone().acquire_owned(),
            )
            .await
        }) else {
            self.rebuffer_or_drop(publishes);
            // The re-buffered batch must still be flushed within the flush
            // interval (issue #218): arm the timer so a saturated pipeline
            // retries it even if PHP never publishes again. Idempotent: a
            // timer already covering the batch makes this a no-op.
            self.ensure_flush_timer();
            return backpressure_exception(
                "publish drain pipeline is saturated; retry after flush",
            );
        };

        // Keep the original publications so a failed drain can re-buffer a
        // conservative superset (the same contract as the sync flush).
        let requests = Self::drain_requests(&publishes);

        let buffer = Arc::clone(self);
        let task = self.handle.runtime().spawn(async move {
            // The permit is held for the drain's whole life so concurrent
            // spawned drains stay bounded.
            let _permit = permit;
            buffer.run_drain(publishes, requests).await;
        });
        {
            // Push and prune under one lock: completed drains are pruned on
            // every push so a publish-only process cannot accumulate one
            // finished handle per flush cycle. `is_finished` stays false for
            // aborted-but-running drains, so quiesce's abort-safety
            // semantics are unchanged.
            let mut handles = self
                .drain_handles
                .lock()
                .expect("drain handles mutex poisoned");
            handles.push(task);
            handles.retain(|handle| !handle.is_finished());
        }
        Ok(())
    }

    /// Drains the buffer and spawns the batch on the runtime.
    ///
    /// # Errors
    ///
    /// Raises the backpressure exception when no drain slot frees up within
    /// the teardown budget: the batch is re-buffered (or counted as dropped
    /// once teardown started), so nothing is lost.
    pub fn flush_triggered(self: &Arc<Self>) -> PhpResult<()> {
        let publishes = self.take();
        self.flush_pipelined(publishes)
    }

    /// Arms the interval deadline for a freshly started batch.
    ///
    /// Without this, the deadline is evaluated only by the next `publish()`
    /// and a process that stops publishing holds the batch in memory until
    /// a pop, an explicit flush, or close (issue #96 regression report:
    /// lone FPM publishes invisible for 15 s+). The timer enforces the
    /// documented `flush_interval` contract: the batch is flushed once its
    /// oldest publication is older than the interval, even with no further
    /// PHP operation.
    ///
    /// # Panics
    ///
    /// Panics if the timer-handle mutex was poisoned by a panicked drain.
    pub fn ensure_flush_timer(self: &Arc<Self>) {
        let mut timers = self
            .timer_handles
            .lock()
            .expect("timer handles mutex poisoned");
        if timers.owner.is_some() {
            // A timer already covers the current batch: its deadline is the
            // oldest publication's, so the whole batch flushes on time.
            return;
        }
        let buffer = Arc::clone(self);
        let task = self.handle.runtime().spawn(async move {
            buffer.run_flush_timer().await;
        });
        timers.owner = Some(task.id());
        {
            // Bounded tracking: a finished (fired or aborted) timer handle is
            // pruned when the next timer is armed, so repeated arm/fire
            // cycles cannot accumulate handles.
            timers.handles.push(task);
            timers.handles.retain(|handle| !handle.is_finished());
        }
    }

    fn release_timer(&self) -> bool {
        let mut timers = self
            .timer_handles
            .lock()
            .expect("timer handles mutex poisoned");
        if timers.owner != Some(tokio::task::id()) {
            return false;
        }
        timers.owner = None;
        true
    }

    /// Enforces the armed batch deadline (runs on the runtime).
    ///
    /// The timer never drains inline: it hands the batch off to a spawned
    /// drain registered with the other pipelined drains, so aborting a
    /// sleeping timer during [`Self::quiesce`] can never cancel a batch
    /// that was already taken. An explicit flush therefore keeps
    /// full-deadline semantics: quiesce aborts the sleeping timer, the
    /// batch stays buffered, and the synchronous flush owns it.
    async fn run_flush_timer(self: Arc<Self>) {
        tokio::time::sleep(self.flush_interval).await;
        #[cfg(test)]
        if let Some((started, release)) = self.timer_start_hook.lock().unwrap().take() {
            started.send(()).unwrap();
            let _ = release.recv_timeout(Duration::from_secs(3));
        }
        if !self.should_flush() {
            if !self.release_timer() {
                return;
            }
            if !self.is_empty() {
                self.ensure_flush_timer();
            }
            return;
        }
        let permit = tokio::time::timeout(
            TEARDOWN_FLUSH_BUDGET,
            self.drain_permits.clone().acquire_owned(),
        )
        .await;
        let Ok(Ok(permit)) = permit else {
            #[cfg(test)]
            if let Some((started, release)) = self.timer_saturation_hook.lock().unwrap().take() {
                started.send(()).unwrap();
                let _ = release.recv_timeout(Duration::from_secs(3));
            }
            if !self.release_timer() {
                return;
            }
            let message_id = self
                .buffer
                .lock()
                .expect("publish buffer mutex poisoned")
                .publishes
                .first()
                .map(|publish| publish.request.properties.message_id.as_ref().to_owned());
            if let Some(message_id) = message_id {
                self.ensure_flush_timer();
                self.record_error(PendingPublishError {
                    message_id,
                    kind: "Backpressure".to_owned(),
                    message: "publish drain pipeline is saturated; retry after flush".to_owned(),
                });
            }
            return;
        };
        #[cfg(test)]
        if let Some((started, release)) = self.timer_permit_hook.lock().unwrap().take() {
            started.send(()).unwrap();
            let _ = release.recv_timeout(Duration::from_secs(3));
        }
        let mut timers = self
            .timer_handles
            .lock()
            .expect("timer handles mutex poisoned");
        if timers.owner != Some(tokio::task::id()) {
            return;
        }
        // Register the drain before quiesce can revoke this timer's ownership.
        let buffer = Arc::clone(&self);
        let task = self.handle.runtime().spawn(async move {
            buffer.run_timer_drain(permit).await;
        });
        {
            // Same bounded tracking as `flush_pipelined`: prune completed
            // handles on push so a long-lived process with a short interval
            // cannot accumulate finished timer-initiated drains.
            let mut handles = self
                .drain_handles
                .lock()
                .expect("drain handles mutex poisoned");
            handles.push(task);
            handles.retain(|handle| !handle.is_finished());
        }
        timers.owner = None;
    }

    /// Timer-initiated pipelined drain (runs on the runtime). Mirrors
    /// `flush_pipelined` after the timer has acquired its drain permit.
    async fn run_timer_drain(self: Arc<Self>, _permit: tokio::sync::OwnedSemaphorePermit) {
        let publishes = self.take();
        if publishes.is_empty() {
            return;
        }
        let requests = Self::drain_requests(&publishes);
        self.run_drain(publishes, requests).await;
    }

    /// Processes one spawned batch's outcomes (runs on the runtime).
    ///
    /// Contract (at-least-once): confirmed publications are released;
    /// returned publications are recorded for PHP surfacing and never
    /// re-buffered (unroutable is definitive); a batch-level failure
    /// re-buffers the whole batch (conservative superset — duplicates are
    /// permitted and identifiable via `message_id`) or counts it as dropped
    /// on a closing pool/teardown; the failure is recorded for PHP
    /// surfacing either way.
    async fn run_drain(
        &self,
        publishes: Vec<NativePublish>,
        requests: Vec<(Arc<str>, PublishRequest)>,
    ) {
        let message_id = publishes
            .first()
            .map(|publish| publish.request.properties.message_id.as_ref().to_owned())
            .unwrap_or_default();
        match self.client.publish_batch(requests).await {
            Ok(outcomes) => {
                for outcome in outcomes {
                    if let PublishOutcome::Returned { message_id, reply } = outcome {
                        self.record_error(PendingPublishError {
                            message_id: message_id.as_ref().to_owned(),
                            kind: "Returned".to_owned(),
                            message: format!(
                                "message {message_id} was returned as unroutable (AMQP {})",
                                reply.code
                            ),
                        });
                    }
                }
            }
            Err(error) => {
                if matches!(error.kind(), ClientErrorKind::Closed) {
                    self.dropped_publications.fetch_add(
                        u64::try_from(publishes.len()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                } else {
                    self.rebuffer_or_drop(publishes);
                }
                self.record_error(PendingPublishError {
                    message_id,
                    kind: client_error_kind(&error).to_owned(),
                    message: error.to_string(),
                });
            }
        }
    }

    /// Flushes buffered publications under the fixed teardown budget.
    ///
    /// Used by the destructor path only: unlike `flush_all`, failures are
    /// never re-buffered — the process is going away, so anything the budget
    /// could not confirm is counted in `dropped_publications` and released.
    /// `tearing_down` is set before quiescing so every drain completing from
    /// here on counts its publications as dropped instead of re-buffering
    /// them into a buffer whose only remaining flush is the one below
    /// (setting the flag after quiesce left a microsecond window where a
    /// drain re-buffered after the batch was taken, uncounted). Quiesce and
    /// the batch flush share one [`TEARDOWN_FLUSH_BUDGET`] deadline.
    pub(crate) fn flush_teardown(&self) {
        self.tearing_down.store(true, Ordering::Release);
        let deadline = tokio::time::Instant::now() + TEARDOWN_FLUSH_BUDGET;
        self.quiesce_within(Some(deadline));
        if self.is_empty() {
            return;
        }
        let publishes = self.take();
        let requests = Self::drain_requests(&publishes);
        let attempted = self.handle.runtime().block_on(async {
            tokio::time::timeout_at(deadline, self.client.publish_batch(requests)).await
        });
        match attempted {
            Ok(Ok(outcomes)) => {
                // Every outcome is inspected: `Confirmed` deliveries need no
                // accounting, but a `Returned` outcome is not a confirmation —
                // it is a definitive unroutable disposition, recorded for PHP
                // surfacing exactly like the pipelined drains record it
                // instead of being treated as delivered.
                for outcome in outcomes {
                    if let PublishOutcome::Returned { message_id, reply } = outcome {
                        self.record_error(PendingPublishError {
                            message_id: message_id.as_ref().to_owned(),
                            kind: "Returned".to_owned(),
                            message: format!(
                                "message {message_id} was returned as unroutable (AMQP {})",
                                reply.code
                            ),
                        });
                    }
                }
            }
            // Wall-clock timeout or batch-level failure: the outcomes are of
            // unknown state, so every publication of the batch is counted as
            // dropped exactly once (audit F-18). Confirmations that land
            // after the budget stay unobservable by design — the client
            // metrics still count them.
            Err(_) | Ok(Err(_)) => {
                self.dropped_publications.fetch_add(
                    u64::try_from(publishes.len()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
            }
        }
    }

    /// Flushes every buffered publication synchronously after outstanding
    /// pipelined drains have completed.
    pub(crate) fn flush_all(&self) -> PhpResult<()> {
        self.quiesce();
        *self.last_flush.lock().expect("last_flush mutex poisoned") = Some(Instant::now());
        let publishes = self.take();
        self.flush_batch(publishes, false)
    }

    /// Flushes on explicit close, retaining every failure for a later drain.
    pub(crate) fn flush_all_for_close(&self) -> PhpResult<()> {
        self.quiesce();
        *self.last_flush.lock().expect("last_flush mutex poisoned") = Some(Instant::now());
        let publishes = self.take();
        self.flush_batch(publishes, true)
    }

    /// Flushes the buffer when it holds publications; a no-op otherwise.
    ///
    /// Consumers call this before waiting for deliveries so publications
    /// accepted earlier are visible to the broker before the consumer blocks.
    /// Waits up to 500 ms for prior drains, which remain tracked on timeout.
    pub(crate) fn flush_nonempty(&self) -> PhpResult<()> {
        self.quiesce_within(Some(tokio::time::Instant::now() + TEARDOWN_FLUSH_BUDGET));
        let publishes = self.take();
        if !publishes.is_empty() {
            *self.last_flush.lock().expect("last_flush mutex poisoned") = Some(Instant::now());
        }
        self.flush_batch(publishes, false)
    }

    /// Clones the batch into the wire-level request list a failed flush
    /// re-buffers (shared by the sync, pipelined, and teardown drains).
    ///
    /// The broker key is an `Arc<str>` bump and `PublishRequest` clones are
    /// zero-copy (payload `Bytes`, `Arc`-held properties), so this is
    /// allocation-free for the common single-headerless case (issue #261).
    fn drain_requests(publishes: &[NativePublish]) -> Vec<(Arc<str>, PublishRequest)> {
        publishes
            .iter()
            .map(|publish| (publish.broker.clone(), publish.request.clone()))
            .collect()
    }

    /// Total payload bytes of the given buffered publications.
    fn payload_bytes(publishes: &[NativePublish]) -> usize {
        publishes
            .iter()
            .map(|publish| publish.request.payload.len())
            .sum()
    }
}

/// Maps a batch-level failure to the pending-error kind that PHP maps to an
/// exception class (mirroring `client_exception`).
fn client_error_kind(error: &ClientError) -> &'static str {
    match error.kind() {
        ClientErrorKind::Backpressure => "Backpressure",
        ClientErrorKind::Transport => "Transport",
        ClientErrorKind::Closed => "Closed",
        ClientErrorKind::Configuration => "Configuration",
        ClientErrorKind::Publish | ClientErrorKind::Consumer => "Publish",
    }
}

pub(crate) fn publish_message_id(outcome: PublishOutcome) -> PhpResult<String> {
    match outcome {
        PublishOutcome::Confirmed { message_id } => Ok(message_id.as_ref().to_owned()),
        PublishOutcome::Returned { message_id, reply } => rabbit_exception(format!(
            "message {message_id} was returned as unroutable (AMQP {})",
            reply.code
        )),
    }
}

/// Focused unit tests for the buffer-internal invariants the state-machine
/// harness cannot reach: the bounded handle-tracking vecs, the saturation-path
/// timer re-arm, and teardown ordering/accounting. Time runs real — the
/// buffer's `Handle::block_on` facade requires a multi-thread runtime, where
/// paused Tokio time is unsupported (see the state-machine harness) — so
/// waits are bounded real-time polls against generous ceilings, never bare
/// sleeps.
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use bytes::Bytes;
    use zend_link_stubs as _;

    use rabbit_rs_core::config::{
        BrokerConfig, Config, Credentials, DelayConfig, Endpoint, PublisherConfigSection,
        TlsConfig, TopologyMode,
    };
    use rabbit_rs_core::publisher::{Destination, MessageProperties};
    use rabbit_rs_core::runtime::{PidProvider, RuntimeFactory, RuntimeRegistry};
    use rabbit_rs_core::transport::mock::{MockTransport, TransportOperation};
    use rabbit_rs_core::transport::{PublishConfirmation, ReturnedMessage, TransportError};

    use super::*;

    /// Timer-inert interval for tests that must not depend on the background
    /// timer (oversized, like the state-machine harness's interval).
    const NO_TIMER: Duration = Duration::from_secs(3600);
    /// Short interval proving the saturation path re-arms the flush timer.
    const SHORT_INTERVAL: Duration = Duration::from_millis(10);
    /// Validity window of a healthy publication: a case finishes in
    /// milliseconds, so healthy deadlines never expire mid-case.
    const HEALTHY_DEADLINE: Duration = Duration::from_secs(10);
    /// How long a released gate stays comfortably inside quiesce's 500 ms
    /// wait, so a mid-quiesce drain completion is deterministic.
    const QUIESCE_RELEASE_DELAY: Duration = Duration::from_millis(20);
    const PAYLOAD: &[u8] = b"job";
    const BROKER: &str = "main";

    struct FixedPid;

    impl PidProvider for FixedPid {
        fn current_pid(&self) -> u32 {
            424_242
        }
    }

    /// The production runtime shape: a single-worker multi-thread runtime.
    struct BackgroundRuntimeFactory(usize);

    impl RuntimeFactory for BackgroundRuntimeFactory {
        fn create(&self) -> std::io::Result<tokio::runtime::Runtime> {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(self.0)
                .enable_all()
                .build()
        }
    }

    /// One buffer wired to a real client pool over the scriptable mock
    /// transport (same shape as the state-machine harness).
    struct Fixture {
        transport: Arc<MockTransport>,
        handle: Arc<ConnectionHandle>,
        buffer: Arc<PublishBuffer>,
        /// Owns the runtime the handle borrows; declared last so it drops
        /// after every other field.
        _registry: RuntimeRegistry,
    }

    impl Fixture {
        fn new(flush_interval: Duration) -> Self {
            Self::with_workers(flush_interval, 1)
        }

        fn with_workers(flush_interval: Duration, workers: usize) -> Self {
            let transport = Arc::new(MockTransport::default());
            let registry = RuntimeRegistry::with_dependencies(
                Arc::new(FixedPid),
                Arc::new(BackgroundRuntimeFactory(workers)),
            );
            let config = Self::config();
            let handle = registry
                .acquire(rabbit_rs_core::pool::ConnectionKey::from_config(&config))
                .expect("connection handle");
            let client = Arc::new(ClientPool::new(
                Arc::clone(&config),
                Arc::clone(&transport) as _,
            ));
            let buffer = Arc::new(PublishBuffer::new(
                client,
                Arc::clone(&handle),
                flush_interval,
            ));
            Fixture {
                transport,
                handle,
                buffer,
                _registry: registry,
            }
        }

        fn config() -> Arc<rabbit_rs_core::config::ValidatedConfig> {
            Config {
                brokers: vec![BrokerConfig {
                    name: BROKER.to_owned(),
                    hosts: vec![Endpoint::new("rabbit.local", 5672)],
                    vhost: "/".to_owned(),
                    credentials: Credentials::new("guest", "secret"),
                    tls: TlsConfig::disabled(),
                    heartbeat: Duration::from_secs(30),
                }],
                workers: Vec::new(),
                topology_mode: TopologyMode::External,
                routes: std::collections::BTreeMap::new(),
                delay: DelayConfig::default(),
                dead_letter: None,
                delivery_limit: None,
                publisher: PublisherConfigSection::default(),
                consumer: rabbit_rs_core::config::ConsumerConfigSection::default(),
                queue_type: rabbit_rs_core::transport::QueueKind::Quorum,
                queue_durable: true,
            }
            .validate()
            .expect("valid config")
            .into()
        }

        /// One healthy publication carrying the given message id.
        fn publish(id: u32) -> NativePublish {
            NativePublish {
                broker: BROKER.into(),
                request: PublishRequest::new(
                    Destination::new("jobs", "orders"),
                    Bytes::from_static(PAYLOAD),
                    MessageProperties::new(format!("{id}")),
                    tokio::time::Instant::now() + HEALTHY_DEADLINE,
                ),
            }
        }

        /// Message ids of every publish observed on the wire, in send order.
        fn wire_ids(&self) -> Vec<Arc<str>> {
            self.transport
                .operations()
                .into_iter()
                .filter_map(|operation| match operation {
                    TransportOperation::Publish(request) => request
                        .properties
                        .message_id
                        .as_ref()
                        .map(ToOwned::to_owned),
                    _ => None,
                })
                .collect()
        }

        fn wire_count(&self, id: &str) -> usize {
            self.wire_ids()
                .iter()
                .filter(|sent| sent.as_ref() == id)
                .count()
        }

        fn drain_handle_count(&self) -> usize {
            self.buffer
                .drain_handles
                .lock()
                .expect("drain handles mutex poisoned")
                .len()
        }

        fn timer_pending(&self) -> bool {
            self.buffer.timer_handles.lock().unwrap().owner.is_some()
        }
    }

    struct PausedFixture {
        transport: Arc<MockTransport>,
        buffer: Arc<PublishBuffer>,
    }

    impl PausedFixture {
        fn new(flush_interval: Duration) -> Self {
            let transport = Arc::new(MockTransport::default());
            let client = Arc::new(ClientPool::new(
                Fixture::config(),
                Arc::clone(&transport) as _,
            ));
            let handle = Arc::new(ConnectionHandle::for_test_runtime(
                tokio::runtime::Handle::current(),
            ));
            let buffer = Arc::new(PublishBuffer::new(client, handle, flush_interval));
            Self { transport, buffer }
        }

        fn spawn_drain(&self) -> JoinHandle<()> {
            let publishes = self.buffer.take();
            let requests = PublishBuffer::drain_requests(&publishes);
            let permit = self
                .buffer
                .drain_permits
                .clone()
                .try_acquire_owned()
                .expect("drain permit");
            let buffer = Arc::clone(&self.buffer);
            tokio::spawn(async move {
                let _permit = permit;
                buffer.run_drain(publishes, requests).await;
            })
        }

        fn wire_count(&self, id: &str) -> usize {
            self.transport
                .operations()
                .iter()
                .filter(|operation| {
                    matches!(operation, TransportOperation::Publish(request)
                    if request.properties.message_id.as_deref() == Some(id))
                })
                .count()
        }
    }

    /// Bounded real-time wait for `condition`. The buffer's `block_on` facade
    /// requires a multi-thread runtime, where paused Tokio time is unsupported
    /// (see the state-machine harness), so time runs real: the poll loop
    /// sleeps on the runtime in 2 ms ticks until the condition holds or the
    /// timeout elapses. Returns whether the condition was observed — callers
    /// assert.
    fn wait_for(fixture: &Fixture, timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        fixture.handle.runtime().block_on(async {
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                if condition() {
                    return true;
                }
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    }

    fn start_timer_waiting_for_permit(fixture: &Fixture) {
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        *fixture.buffer.timer_start_hook.lock().unwrap() = Some((started_tx, release_rx));
        fixture.buffer.ensure_flush_timer();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        release_tx.send(()).unwrap();
        let (marker_tx, marker_rx) = std::sync::mpsc::channel();
        fixture.handle.runtime().spawn(async move {
            marker_tx.send(()).unwrap();
        });
        marker_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn close_flush_counts_evicted_error_records() {
        let fixture = Fixture::new(NO_TIMER);
        for id in 0..MAX_PENDING_ERRORS {
            fixture.buffer.record_error(PendingPublishError {
                message_id: id.to_string(),
                kind: "Returned".to_owned(),
                message: "unroutable".to_owned(),
            });
        }
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(Some(ReturnedMessage {
                reply_code: 312,
                reply_text: "NO_ROUTE".to_owned(),
                exchange: "jobs".to_owned(),
                routing_key: "orders".to_owned(),
                payload: Bytes::from_static(PAYLOAD),
            }))));
        fixture.buffer.enqueue(Fixture::publish(9999));

        fixture.buffer.flush_all_for_close().expect("close flush");

        assert_eq!(fixture.buffer.dropped_error_records(), 1);
        let errors = fixture.buffer.take_errors();
        assert_eq!(errors.len(), MAX_PENDING_ERRORS);
        assert_eq!(errors.first().unwrap().message_id, "1");
        assert_eq!(errors.last().unwrap().message_id, "9999");
        assert_eq!(fixture.buffer.dropped_error_records(), 1);
    }

    /// Sustained pipelined flushing without any `quiesce()` must not
    /// accumulate one finished `JoinHandle` per flush cycle: the tracking vec
    /// is pruned on every push and stays bounded by the concurrent-drain cap.
    #[test]
    fn pipelined_flush_cycles_prune_completed_drain_handles() {
        let fixture = Fixture::new(NO_TIMER);
        for id in 0..10_000u32 {
            fixture
                .transport
                .push_confirmation(Ok(PublishConfirmation::Ack(None)));
            let publish = Fixture::publish(id);
            fixture.buffer.enqueue(publish);
            fixture.buffer.flush_triggered().expect("pipelined flush");
        }
        // No quiesce, no explicit flush: only the per-push pruning bounds the
        // vec. Today every completed handle is retained until a quiesce.
        let handles = fixture.drain_handle_count();
        assert!(
            handles <= 64,
            "completed drain handles must be pruned on push; {handles} accumulated"
        );
        assert_eq!(fixture.buffer.dropped_publications(), 0);
    }

    #[test]
    fn timer_keeps_batches_buffered_until_a_drain_slot_is_available() {
        let fixture = Fixture::new(SHORT_INTERVAL);
        let mut permits: Vec<_> = (0..MAX_CONCURRENT_DRAINS)
            .map(|_| {
                fixture
                    .buffer
                    .drain_permits
                    .clone()
                    .try_acquire_owned()
                    .expect("available drain permit")
            })
            .collect();

        for id in 0..3 {
            fixture.buffer.enqueue(Fixture::publish(id));
            fixture.buffer.ensure_flush_timer();
            assert!(wait_for(&fixture, Duration::from_secs(2), || {
                fixture.drain_handle_count() > id as usize
                    || fixture.buffer.pending_errors.lock().unwrap().len() > id as usize
            }));
        }

        assert_eq!(
            fixture.buffer.buffered_len(),
            3,
            "timer extracted work while saturated"
        );
        assert_eq!(fixture.drain_handle_count(), 0);
        assert!(fixture.timer_pending());
        for _ in 0..3 {
            fixture
                .transport
                .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        }
        drop(permits.pop());
        assert!(wait_for(&fixture, Duration::from_secs(5), || {
            fixture.wire_ids().len() == 3
        }));
        assert_eq!(fixture.buffer.buffered_len(), 0);
        assert_eq!(fixture.buffer.dropped_publications(), 0);
    }

    #[test]
    fn timer_rearms_when_a_batch_arrives_during_saturation_timeout() {
        let fixture = Fixture::new(SHORT_INTERVAL);
        let permits: Vec<_> = (0..MAX_CONCURRENT_DRAINS)
            .map(|_| {
                fixture
                    .buffer
                    .drain_permits
                    .clone()
                    .try_acquire_owned()
                    .unwrap()
            })
            .collect();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        *fixture.buffer.timer_saturation_hook.lock().unwrap() = Some((started_tx, release_rx));
        fixture.buffer.enqueue(Fixture::publish(0));
        let batch = fixture.buffer.take();
        fixture.buffer.ensure_flush_timer();
        let timer = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .last()
            .unwrap()
            .abort_handle();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        fixture.buffer.rebuffer_or_drop(batch);
        fixture.buffer.ensure_flush_timer();
        release_tx.send(()).unwrap();
        assert!(wait_for(&fixture, Duration::from_secs(2), || timer.is_finished()));
        assert!(fixture.timer_pending(), "new batch lost its timer");
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        drop(permits);
        assert!(wait_for(&fixture, Duration::from_secs(5), || fixture
            .wire_count("0")
            == 1));
    }

    #[test]
    fn timer_rearms_if_an_older_batch_was_flushed_before_it_fired() {
        let fixture = Fixture::new(SHORT_INTERVAL);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        *fixture.buffer.timer_start_hook.lock().unwrap() = Some((started_tx, release_rx));
        for _ in 0..2 {
            fixture
                .transport
                .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        }
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.ensure_flush_timer();
        let timer = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .last()
            .unwrap()
            .abort_handle();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        fixture.buffer.flush_triggered().unwrap();
        fixture.buffer.enqueue(Fixture::publish(1));
        fixture.buffer.ensure_flush_timer();
        *fixture.buffer.last_flush.lock().unwrap() = Some(Instant::now() + Duration::from_secs(60));
        release_tx.send(()).unwrap();
        assert!(wait_for(&fixture, Duration::from_secs(2), || timer.is_finished()));
        assert!(fixture.timer_pending(), "new batch lost its timer");
        *fixture.buffer.last_flush.lock().unwrap() = Some(
            Instant::now()
                .checked_sub(SHORT_INTERVAL)
                .expect("test instant is in range"),
        );
        assert!(wait_for(&fixture, Duration::from_secs(5), || {
            fixture.wire_count("0") == 1 && fixture.wire_count("1") == 1
        }));
    }

    #[test]
    fn quiesced_timer_cannot_clear_a_new_timers_pending_flag() {
        let fixture = Fixture::new(Duration::from_millis(250));
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        *fixture.buffer.timer_start_hook.lock().unwrap() = Some((started_tx, release_rx));
        fixture.buffer.enqueue(Fixture::publish(0));
        *fixture.buffer.last_flush.lock().unwrap() = Some(Instant::now() + Duration::from_secs(60));
        fixture.buffer.ensure_flush_timer();
        let old_timer = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .last()
            .unwrap()
            .abort_handle();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let drain_guard = fixture.buffer.drain_handles.lock().unwrap();
        let buffer = Arc::clone(&fixture.buffer);
        let worker = std::thread::spawn(move || buffer.quiesce());
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let registry_was_empty = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .is_empty();
        fixture.buffer.ensure_flush_timer();
        let new_timer_id = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .last()
            .unwrap()
            .id();
        release_tx.send(()).unwrap();
        let finished = wait_for(&fixture, Duration::from_secs(2), || old_timer.is_finished());
        let live_timers = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .iter()
            .filter(|timer| !timer.is_finished())
            .count();
        drop(drain_guard);
        worker.join().unwrap();
        assert!(registry_was_empty, "quiesce did not take the old timer");
        assert_ne!(new_timer_id, old_timer.id());
        assert!(finished);
        assert_eq!(live_timers, 1, "an old timer cleared the new timer's flag");
    }

    #[test]
    fn restored_old_timer_cannot_clear_a_new_owner() {
        let fixture = Fixture::with_workers(Duration::from_millis(250), 2);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        *fixture.buffer.timer_start_hook.lock().unwrap() = Some((started_tx, release_rx));
        fixture.buffer.enqueue(Fixture::publish(0));
        *fixture.buffer.last_flush.lock().unwrap() = Some(Instant::now() + Duration::from_secs(60));
        fixture.buffer.ensure_flush_timer();
        let old = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .last()
            .unwrap()
            .abort_handle();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        fixture.buffer.quiesce_within(Some(
            tokio::time::Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
        ));
        let restored = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .iter()
            .any(|timer| timer.id() == old.id());
        fixture.buffer.ensure_flush_timer();
        let new_id = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .last()
            .unwrap()
            .id();
        release_tx.send(()).unwrap();
        let finished = wait_for(&fixture, Duration::from_secs(2), || old.is_finished());
        let live: Vec<_> = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .iter()
            .filter(|timer| !timer.is_finished())
            .map(JoinHandle::id)
            .collect();
        fixture.buffer.quiesce();
        assert!(
            restored,
            "quiesce did not restore the old timer after timeout"
        );
        assert_ne!(old.id(), new_id);
        assert!(finished);
        assert_eq!(
            live,
            vec![new_id],
            "restored timer cleared the new owner's flag"
        );
    }

    #[test]
    fn timed_out_quiesce_prevents_nonowner_timer_from_starting_drain() {
        let fixture = Fixture::with_workers(SHORT_INTERVAL, 2);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        *fixture.buffer.timer_permit_hook.lock().unwrap() = Some((started_tx, release_rx));
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.ensure_flush_timer();
        let old = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .last()
            .unwrap()
            .abort_handle();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        fixture.buffer.quiesce_within(Some(
            tokio::time::Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap(),
        ));
        let restored = fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .iter()
            .any(|timer| timer.id() == old.id());
        release_tx.send(()).unwrap();
        let finished = wait_for(&fixture, Duration::from_secs(2), || old.is_finished());
        let handles = fixture.drain_handle_count();
        let buffered = fixture.buffer.buffered_len();
        fixture.buffer.quiesce();
        assert!(
            restored,
            "quiesce did not restore the old timer after timeout"
        );
        assert!(finished);
        assert_eq!(handles, 0, "nonowner timer started a drain");
        assert_eq!(buffered, 1, "nonowner timer extracted the batch");
    }

    #[test]
    fn saturated_timer_reports_backpressure_and_retries() {
        let fixture = Fixture::new(SHORT_INTERVAL);
        let permits: Vec<_> = (0..MAX_CONCURRENT_DRAINS)
            .map(|_| {
                fixture
                    .buffer
                    .drain_permits
                    .clone()
                    .try_acquire_owned()
                    .unwrap()
            })
            .collect();
        fixture.buffer.enqueue(Fixture::publish(7));
        fixture.buffer.ensure_flush_timer();
        assert!(wait_for(&fixture, Duration::from_secs(2), || {
            !fixture.buffer.pending_errors.lock().unwrap().is_empty()
        }));
        let errors = fixture.buffer.take_errors();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].message_id, "7");
        assert_eq!(errors[0].kind, "Backpressure");
        assert_eq!(fixture.buffer.buffered_len(), 1);
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        drop(permits);
        assert!(wait_for(&fixture, Duration::from_secs(5), || fixture
            .wire_count("7")
            == 1));
    }

    #[test]
    fn quiesce_and_teardown_cancel_timer_waiting_for_a_permit() {
        let fixture = Fixture::new(SHORT_INTERVAL);
        let permits: Vec<_> = (0..MAX_CONCURRENT_DRAINS)
            .map(|_| {
                fixture
                    .buffer
                    .drain_permits
                    .clone()
                    .try_acquire_owned()
                    .unwrap()
            })
            .collect();
        fixture.buffer.enqueue(Fixture::publish(7));
        start_timer_waiting_for_permit(&fixture);
        fixture.buffer.quiesce();
        assert!(!fixture.timer_pending());
        assert_eq!(fixture.buffer.buffered_len(), 1);
        assert_eq!(fixture.drain_handle_count(), 0);

        start_timer_waiting_for_permit(&fixture);
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        fixture.buffer.flush_teardown();
        drop(permits);
        fixture.buffer.quiesce();
        assert_eq!(fixture.wire_count("7"), 1);
        assert_eq!(fixture.buffer.buffered_len(), 0);
        assert_eq!(fixture.buffer.dropped_publications(), 0);
    }

    /// A permit-timeout re-buffer must leave the batch with an armed flush
    /// timer: the re-buffered publication is retried within the flush
    /// interval even though PHP never publishes again (issue #218 contract).
    #[test]
    fn saturation_rebuffer_rearms_the_flush_timer() {
        let fixture = Fixture::new(SHORT_INTERVAL);
        // Saturate the drain pipeline: every permit held by a drain parked on
        // a controlled confirmation that stays unresolved (healthy deadline,
        // so no expiry).
        let drain_cap = u32::try_from(MAX_CONCURRENT_DRAINS).expect("small const");
        let mut controllers = Vec::new();
        for id in 0..drain_cap {
            controllers.push(fixture.transport.push_controlled_confirmation());
            let publish = Fixture::publish(id);
            fixture.buffer.enqueue(publish);
            fixture.buffer.flush_triggered().expect("drain spawned");
        }
        // One publication more: the flushing publish times out waiting for a
        // drain slot, re-buffers the batch and raises backpressure.
        fixture.buffer.enqueue(Fixture::publish(8));
        let raised = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.buffer.flush_triggered()
        }));
        assert!(raised.is_err(), "a saturated flush must raise backpressure");
        assert_eq!(fixture.buffer.buffered_len(), 1);
        // The re-buffered batch must not wait for the next publish: a timer
        // covers it (the oversized interval in the other tests keeps the
        // timer inert, so the saturation path is the only arming here).
        assert!(
            fixture.timer_pending(),
            "a re-buffered batch must have a flush timer armed"
        );
        // Free the pipeline and script the retry's confirmation: the armed
        // timer must flush the re-buffered publication within the interval.
        for controller in &controllers {
            controller.resolve(Ok(PublishConfirmation::Ack(None)));
        }
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        let flushed = wait_for(&fixture, Duration::from_secs(5), || {
            fixture.wire_ids().len() == MAX_CONCURRENT_DRAINS + 1
        });
        assert!(
            flushed,
            "the re-buffered batch must flush within the flush interval (wire: {:?})",
            fixture.wire_ids()
        );
        assert_eq!(fixture.buffer.buffered_len(), 0);
        assert_eq!(fixture.buffer.dropped_publications(), 0);
        assert!(fixture.buffer.take_errors().is_empty());
    }

    #[test]
    fn explicit_flush_waits_for_prior_drain_and_its_returned_outcome() {
        use std::sync::mpsc::{self, RecvTimeoutError};

        let fixture = Fixture::new(NO_TIMER);
        let confirmation = fixture.transport.push_controlled_confirmation();
        let mut publish = Fixture::publish(0);
        publish.request.deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        fixture.buffer.enqueue(publish);
        fixture.buffer.flush_triggered().expect("drain spawned");

        // A recorded mock transport operation proves the request reached the
        // mock, while the controller keeps its confirmation unresolved.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while fixture.wire_count("0") == 0 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(fixture.wire_count("0"), 1, "publish must reach the mock");

        let buffer = Arc::clone(&fixture.buffer);
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).expect("test is listening");
            let success = buffer.flush_all().is_ok();
            let errors = buffer
                .take_errors()
                .into_iter()
                .map(|error| (error.message_id, error.kind))
                .collect::<Vec<_>>();
            finished_tx
                .send((success, errors))
                .expect("test is listening");
        });
        started_rx.recv().expect("flush thread started");
        assert!(wait_for(&fixture, Duration::from_secs(5), || fixture
            .drain_handle_count()
            == 0));

        // Use a bounded channel wait rather than sleeping. The gate remains
        // closed beyond the old 500 ms teardown budget, and is released even
        // when the assertion will fail so the worker can always be joined.
        let early = finished_rx.recv_timeout(Duration::from_secs(2));
        let returned_early = early.is_ok();
        assert!(
            confirmation.resolve(Ok(PublishConfirmation::Ack(Some(ReturnedMessage {
                reply_code: 312,
                reply_text: "NO_ROUTE".to_owned(),
                exchange: "jobs".to_owned(),
                routing_key: "orders".to_owned(),
                payload: Bytes::from_static(PAYLOAD),
            }))))
        );
        let result = match early {
            Ok(result) => Some(result),
            Err(RecvTimeoutError::Timeout) => Some(
                finished_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("flush must finish after confirmation"),
            ),
            Err(RecvTimeoutError::Disconnected) => None,
        };
        worker.join().expect("flush thread must not panic");

        assert!(
            !returned_early,
            "explicit flush returned before the prior confirmation resolved"
        );
        assert_eq!(
            result,
            Some((true, vec![("0".to_owned(), "Returned".to_owned())]))
        );
    }

    #[test]
    fn explicit_flush_waits_for_timer_to_register_its_drain() {
        use std::sync::mpsc;

        let fixture = Fixture::new(NO_TIMER);
        let confirmation = fixture.transport.push_controlled_confirmation();
        fixture.buffer.enqueue(Fixture::publish(0));
        let (started_tx, started_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let buffer = Arc::clone(&fixture.buffer);
        let timer = fixture.handle.runtime().spawn(async move {
            let publishes = buffer.take();
            let requests = PublishBuffer::drain_requests(&publishes);
            let drain_buffer = Arc::clone(&buffer);
            let drain = buffer.handle.runtime().spawn(async move {
                drain_buffer.run_drain(publishes, requests).await;
            });
            started_tx.send(()).expect("test is listening");
            release_rx.recv().expect("test releases timer");
            buffer.drain_handles.lock().unwrap().push(drain);
        });
        fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .push(timer);
        started_rx.recv().expect("timer handed off its batch");

        let buffer = Arc::clone(&fixture.buffer);
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            buffer.quiesce();
            finished_tx.send(()).expect("test is listening");
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !fixture
            .buffer
            .timer_handles
            .lock()
            .unwrap()
            .handles
            .is_empty()
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        assert!(
            fixture
                .buffer
                .timer_handles
                .lock()
                .unwrap()
                .handles
                .is_empty()
        );
        let returned_early = finished_rx.recv_timeout(Duration::from_secs(1)).is_ok();
        release_tx.send(()).expect("timer is waiting");
        confirmation.resolve(Ok(PublishConfirmation::Ack(None)));
        if !returned_early {
            finished_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("flush completes");
        }
        worker.join().expect("flush thread must not panic");
        assert!(
            !returned_early,
            "flush missed a timer registering its drain"
        );
    }

    #[test]
    fn consumer_flush_sends_publications_rebuffered_during_quiesce() {
        use std::sync::mpsc;

        let fixture = Fixture::new(NO_TIMER);
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let buffer = Arc::clone(&fixture.buffer);
        let drain = fixture.handle.runtime().spawn(async move {
            release_rx.await.expect("test releases drain");
            buffer.rebuffer_or_drop(vec![Fixture::publish(0)]);
        });
        fixture.buffer.drain_handles.lock().unwrap().push(drain);

        let buffer = Arc::clone(&fixture.buffer);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            done_tx.send(buffer.flush_nonempty().is_ok()).unwrap();
        });
        assert!(wait_for(&fixture, Duration::from_secs(5), || {
            fixture.drain_handle_count() == 0
        }));
        release_tx.send(()).expect("drain is waiting");
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        worker.join().unwrap();
        assert_eq!(
            fixture.buffer.buffered_len(),
            0,
            "rebuffered publication must be flushed"
        );
        assert_eq!(fixture.wire_count("0"), 1);
    }

    #[test]
    fn consumer_wait_timeout_keeps_drain_for_explicit_flush() {
        use std::sync::mpsc;

        let fixture = Fixture::new(NO_TIMER);
        let confirmation = fixture.transport.push_controlled_confirmation();
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.flush_triggered().expect("drain spawned");
        assert!(fixture.buffer.flush_nonempty().is_ok());
        let buffer = Arc::clone(&fixture.buffer);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            done_tx.send(buffer.flush_all().is_ok()).unwrap();
        });
        assert!(wait_for(&fixture, Duration::from_secs(5), || fixture
            .drain_handle_count()
            == 0));
        let returned_early = done_rx.recv_timeout(Duration::from_secs(1)).is_ok();
        confirmation.resolve(Ok(PublishConfirmation::Ack(None)));
        if !returned_early {
            assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        worker.join().unwrap();
        assert!(
            !returned_early,
            "explicit flush must still wait after the consumer timeout"
        );
    }

    #[test]
    fn consumer_flush_with_buffered_work_does_not_wait_for_prior_deadline() {
        use std::sync::mpsc;

        let fixture = Fixture::new(NO_TIMER);
        let confirmation = fixture.transport.push_controlled_confirmation();
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.flush_triggered().expect("drain spawned");
        assert!(wait_for(&fixture, Duration::from_secs(5), || fixture
            .wire_count("0")
            == 1));
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        fixture.buffer.enqueue(Fixture::publish(1));

        let buffer = Arc::clone(&fixture.buffer);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            done_tx.send(buffer.flush_nonempty().is_ok()).unwrap();
        });
        let result = done_rx.recv_timeout(Duration::from_secs(2));
        confirmation.resolve(Ok(PublishConfirmation::Ack(None)));
        let completed_in_time = result.is_ok();
        if result.is_err() {
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("flush completes");
        }
        worker.join().unwrap();
        assert!(
            completed_in_time,
            "consumer waited for the earlier confirmation"
        );
        assert_eq!(fixture.wire_count("1"), 1);
    }

    #[test]
    #[ignore = "Known issue: a failed drain is re-buffered without re-arming its timer"]
    fn late_failed_drain_rearms_timer_after_consumer_timeout() {
        let fixture = Fixture::new(NO_TIMER);
        let confirmation = fixture.transport.push_controlled_confirmation();
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.flush_triggered().expect("drain spawned");
        assert!(wait_for(&fixture, Duration::from_secs(5), || fixture
            .wire_count("0")
            == 1));
        assert!(fixture.buffer.flush_nonempty().is_ok());
        assert!(confirmation.resolve(Err(TransportError::protocol("test failure"))));
        assert!(
            wait_for(&fixture, Duration::from_secs(5), || fixture.timer_pending()),
            "rebuffered publication needs a timer"
        );
        assert_eq!(fixture.buffer.buffered_len(), 1);
    }

    #[tokio::test(start_paused = true)]
    #[ignore = "Known issue: late rebuffering does not schedule an autonomous retry"]
    async fn late_failed_drain_retries_the_same_message_without_another_php_call() {
        let fixture = PausedFixture::new(Duration::ZERO);
        let first_gate = fixture.transport.push_publish_gate();
        let first_confirmation = fixture.transport.push_controlled_confirmation();
        let publish = Fixture::publish(0);
        let deadline = publish.request.deadline;
        fixture.buffer.enqueue(publish);
        let mut drain = fixture.spawn_drain();

        tokio::time::timeout_at(deadline, first_gate.wait_entered())
            .await
            .expect("first send before deadline");
        assert!(first_gate.release());

        // Simulate the consumer's timeout; the actual sync facade is not called here.
        assert!(
            tokio::time::timeout_at(tokio::time::Instant::now(), &mut drain)
                .await
                .is_err()
        );
        let retry_gate = fixture.transport.push_publish_gate();
        let retry_confirmation = fixture.transport.push_controlled_confirmation();
        assert!(first_confirmation.resolve(Err(TransportError::protocol("test failure"))));
        tokio::time::timeout_at(deadline, &mut drain)
            .await
            .expect("failed drain completes")
            .expect("drain task succeeds");
        tokio::time::timeout_at(deadline, retry_gate.wait_entered())
            .await
            .expect("a live rebuffered message must be retried before its original deadline");
        assert!(retry_gate.release());
        assert!(retry_confirmation.resolve(Ok(PublishConfirmation::Ack(None))));
        tokio::time::timeout_at(deadline, async {
            while fixture.buffer.client.metrics_snapshot().confirmations_total == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the retry is confirmed before its original deadline");
        assert_eq!(
            fixture.wire_count("0"),
            2,
            "the retry must retain the original ID"
        );
        assert_eq!(fixture.buffer.buffered_len(), 0);
        assert_eq!(fixture.buffer.dropped_publications(), 0);
    }

    #[tokio::test(start_paused = true)]
    #[ignore = "Known issue: batch-level errors retain only the first message ID"]
    async fn failed_batch_reports_each_rebuffered_message_identity() {
        let fixture = PausedFixture::new(NO_TIMER);
        let first_confirmation = fixture.transport.push_controlled_confirmation();
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        let first = Fixture::publish(0);
        let second = Fixture::publish(1);
        let deadlines = [first.request.deadline, second.request.deadline];
        fixture.buffer.enqueue(first);
        fixture.buffer.enqueue(second);
        let mut drain = fixture.spawn_drain();
        assert!(first_confirmation.resolve(Err(TransportError::protocol("test failure"))));
        tokio::time::timeout(Duration::from_secs(5), &mut drain)
            .await
            .expect("failed drain completes")
            .expect("drain task succeeds");

        assert_eq!(
            fixture.buffer.client.metrics_snapshot().confirmations_total,
            1,
            "the second publication was already confirmed before the batch failed"
        );
        let buffered = fixture.buffer.buffer.lock().unwrap();
        assert!(
            buffered
                .publishes
                .iter()
                .any(|publish| { publish.request.properties.message_id.as_ref() == "0" })
        );
        let errors = fixture.buffer.take_errors();
        for publish in &buffered.publishes {
            let id = publish.request.properties.message_id.as_ref();
            let index = id.parse::<usize>().expect("test message ID");
            assert_eq!(publish.request.deadline, deadlines[index]);
            assert!(
                errors.iter().any(|error| error.message_id == id),
                "rebuffered message {id} must remain identifiable"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_drain_failures_keep_the_message_identifiable() {
        let fixture = PausedFixture::new(NO_TIMER);
        let publish = Fixture::publish(0);
        let deadline = publish.request.deadline;
        fixture.buffer.enqueue(publish);

        for _ in 0..2 {
            let confirmation = fixture.transport.push_controlled_confirmation();
            let mut drain = fixture.spawn_drain();
            assert!(confirmation.resolve(Err(TransportError::protocol("test failure"))));
            tokio::time::timeout(Duration::from_secs(5), &mut drain)
                .await
                .expect("failed drain completes")
                .expect("drain task succeeds");
            let buffered = fixture.buffer.buffer.lock().unwrap();
            assert_eq!(buffered.publishes.len(), 1);
            assert_eq!(buffered.publishes[0].request.deadline, deadline);
        }

        let errors = fixture.buffer.take_errors();
        let ids: Vec<_> = errors
            .iter()
            .map(|error| error.message_id.as_str())
            .collect();
        assert!(!ids.is_empty());
        assert!(ids.iter().all(|id| *id == "0"));
        assert_eq!(fixture.wire_count("0"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn rebuffer_drops_only_expired_publications_and_retains_live_deadlines() {
        let fixture = PausedFixture::new(NO_TIMER);
        let mut expired = Fixture::publish(0);
        expired.request.deadline = tokio::time::Instant::now() - Duration::from_secs(1);
        let live = Fixture::publish(1);
        let deadline = live.request.deadline;
        fixture.buffer.rebuffer_or_drop(vec![expired, live]);

        let buffered = fixture.buffer.buffer.lock().unwrap();
        assert_eq!(buffered.publishes.len(), 1);
        assert_eq!(
            buffered.publishes[0].request.properties.message_id.as_ref(),
            "1"
        );
        assert_eq!(buffered.publishes[0].request.deadline, deadline);
        assert_eq!(fixture.buffer.dropped_publications(), 1);
    }

    /// The teardown flush's `Ok` batch must not treat `Returned` outcomes as
    /// confirmed deliveries: they are definitive unroutable dispositions,
    /// recorded for PHP surfacing exactly like pipelined drains record them.
    #[test]
    fn teardown_reports_returned_publications_distinctly() {
        let fixture = Fixture::new(NO_TIMER);
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.enqueue(Fixture::publish(1));
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(Some(ReturnedMessage {
                reply_code: 312,
                reply_text: "NO_ROUTE".to_owned(),
                exchange: "jobs".to_owned(),
                routing_key: "orders".to_owned(),
                payload: Bytes::from_static(PAYLOAD),
            }))));
        fixture
            .transport
            .push_confirmation(Ok(PublishConfirmation::Ack(None)));
        fixture.buffer.flush_teardown();
        assert_eq!(fixture.buffer.dropped_publications(), 0);
        assert_eq!(fixture.buffer.buffered_len(), 0);
        let errors = fixture.buffer.take_errors();
        assert_eq!(
            errors.len(),
            1,
            "the returned publication must be recorded, not treated as confirmed"
        );
        assert_eq!(errors[0].message_id, "0");
        assert_eq!(errors[0].kind, "Returned");
    }

    /// `tearing_down` is set before quiesce: a drain failing during the
    /// quiesce window must count its batch as dropped, not re-buffer it into
    /// the teardown flush. The pre-fix ordering re-sent the already-failed
    /// batch on the wire after its terminal resolution.
    #[test]
    fn teardown_sets_tearing_down_before_quiescing_drains() {
        let fixture = Fixture::new(NO_TIMER);
        let gate = fixture.transport.push_publish_gate();
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.flush_triggered().expect("drain spawned");
        // The drain is parked on the gated wire write; the second publication
        // stays buffered for the teardown batch flush.
        fixture.buffer.enqueue(Fixture::publish(1));
        // Release the gated send while teardown's quiesce is still awaiting
        // the drain: it then fails (scripted protocol error) mid-quiesce.
        let transport = Arc::clone(&fixture.transport);
        fixture.handle.runtime().spawn(async move {
            tokio::time::sleep(QUIESCE_RELEASE_DELAY).await;
            let _released = gate.release();
            transport.push_confirmation(Err(TransportError::protocol(
                "simulated non-recoverable publish failure",
            )));
        });
        fixture.buffer.flush_teardown();
        // Message 0 reached the wire exactly once (the gated send); the
        // failed drain's batch was counted as dropped, never re-buffered and
        // re-sent by the teardown flush. Message 1 went out once too.
        assert_eq!(
            fixture.wire_count("0"),
            1,
            "a drain failing under teardown must not re-buffer its batch (wire: {:?})",
            fixture.wire_ids()
        );
        assert_eq!(fixture.buffer.dropped_publications(), 2);
        assert_eq!(fixture.buffer.buffered_len(), 0);
    }

    /// The destructor composes quiesce and the final batch flush inside ONE
    /// teardown budget: a drain parked past the budget must not buy the batch
    /// flush a second full budget (audit F-18's single fixed shutdown
    /// ceiling).
    #[test]
    fn teardown_bounds_quiesce_and_batch_flush_in_one_budget() {
        let fixture = Fixture::new(NO_TIMER);
        // Park a drain forever on a gated wire write: quiesce spends its
        // whole wait on it.
        let _gate = fixture.transport.push_publish_gate();
        fixture.buffer.enqueue(Fixture::publish(0));
        fixture.buffer.flush_triggered().expect("drain spawned");
        // One buffered publication for the teardown batch flush, parked on a
        // pending confirmation so the batch flush consumes its whole budget.
        fixture.buffer.enqueue(Fixture::publish(1));
        fixture.transport.push_pending_confirmation();
        let started = std::time::Instant::now();
        fixture.buffer.flush_teardown();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(750),
            "teardown must bound quiesce + batch flush in one shared 500 ms budget; took {elapsed:?}"
        );
        // The buffered publication could not be confirmed within the
        // remaining budget: counted as dropped exactly once.
        assert_eq!(fixture.buffer.dropped_publications(), 1);
    }
}
