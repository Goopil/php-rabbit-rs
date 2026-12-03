#![expect(
    non_snake_case,
    clippy::doc_markdown,
    reason = "ext-php-rs preserves parameter identifiers for PHP named arguments, and PHP docblock array shapes keep snake_case keys"
)]

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
#[cfg(feature = "extension-tests")]
use std::time::Duration;

use super::{
    bridge::EventBridge,
    consumer::Consumer,
    delivery::PhpString,
    exception::{
        backpressure_exception, client_exception, connection_exception, rabbit_exception,
        rabbit_exception_message,
    },
    publish_buffer::{PublishBuffer, publish_message_id},
};
use crate::conversion;
use ext_php_rs::{
    boxed::ZBox,
    flags::ClassFlags,
    prelude::{PhpResult, php_class, php_impl},
    types::{ZendHashTable, Zval},
};
use rabbit_rs_core::{
    client::ClientPool,
    config::SafetyMode,
    pool::{ConnectionHandle, ConnectionKey},
    runtime::RuntimeRegistry,
    topology::delay::DelayStrategy,
    transport::{BindingSpec, Headers, QueueKind, QueueSpec},
};

/// Native `RabbitMQ` connection and operation pool.
///
/// Each pool object holds one claim on its shared `ConnectionHandle` (the
/// process-local handle behind the config fingerprint). `close()` releases
/// that claim; the shared connection is torn down only when the last claim
/// closes, so transient probe pools (doctor, topology) never kill their
/// sibling pools (issue #221).
#[php_class]
#[php(name = "Goopil\\RabbitRs\\Pool")]
#[php(flags = ClassFlags::Final)]
pub struct Pool {
    handle: Arc<ConnectionHandle>,
    client: Arc<ClientPool>,
    delay_strategy: DelayStrategy,
    pid: u32,
    bridge: Arc<EventBridge>,
    publish_buffer: Arc<PublishBuffer>,
    /// This pool object's claim on the shared handle; false once the pool
    /// closed its claim (explicitly or through the destructor).
    claim_open: AtomicBool,
}

#[php_impl]
impl Pool {
    /// Creates a native pool from its PHP configuration.
    ///
    /// The `$config` array follows the normalized native configuration schema.
    /// The optional `consumer.wait_timeout` key (integer milliseconds, default
    /// 30000, bounded 1000..86400000) caps how long `consumer()` blocks while
    /// a broker connection becomes ready before failing with a
    /// ConnectionException.
    ///
    /// The optional `publisher.flush_interval` key (integer milliseconds,
    /// default 1, bounded 0..3600000) sets the publish buffer's age-flush
    /// trigger: a batch is flushed once it is older than this interval at the
    /// next publish call (or other buffer-touching operation), even if it
    /// never reaches the size threshold. `0` flushes on every triggering
    /// operation. The interval only batches boundary crossings — it never
    /// affects connections, so pools differing only in this value share one
    /// connection.
    pub fn __construct(config: &ZendHashTable) -> PhpResult<Self> {
        let config =
            Arc::new(conversion::validated_config(config).map_err(rabbit_exception_message)?);
        let key = ConnectionKey::from_config(&config);
        let handle = RuntimeRegistry::global()
            .acquire(key)
            .map_err(|error| rabbit_exception_message(error.to_string()))?;
        let client = handle.client(config.clone());
        let bridge = EventBridge::shared(&client);

        Ok(Self {
            publish_buffer: Arc::new(PublishBuffer::new(
                Arc::clone(&client),
                Arc::clone(&handle),
                config.publisher().flush_interval,
            )),
            handle,
            client,
            delay_strategy: DelayStrategy::compile(&config),
            pid: std::process::id(),
            bridge,
            claim_open: AtomicBool::new(true),
        })
    }

    /// Registers a PHP callback invoked when a broker connection state changes.
    ///
    /// The callback receives `(string $broker, string $state, int $generation)`.
    /// It is invoked synchronously on the PHP thread during publish, consume,
    /// and `stats()` operations.
    ///
    /// @param callable(string, string, int): void $callback
    pub fn onConnectionState(&self, callback: &Zval) -> PhpResult<()> {
        self.bridge
            .set_connection_state_callback(callback.shallow_clone())
    }

    /// Registers a PHP callback invoked when publisher backpressure is detected.
    ///
    /// The callback receives `(string $broker, int $inFlight, int $capacity)`.
    /// It is invoked synchronously on the PHP thread during publish, consume,
    /// and `stats()` operations.
    ///
    /// @param callable(string, int, int): void $callback
    pub fn onBackpressure(&self, callback: &Zval) -> PhpResult<()> {
        self.bridge
            .set_backpressure_callback(callback.shallow_clone())
    }

    /// Removes every registered event callback, returning how many were
    /// removed (connection-state and backpressure combined).
    ///
    /// Connections sharing one native pool each register their own callbacks;
    /// clearing allows a fresh registration to start from a clean slate.
    pub fn clearEventCallbacks(&self) -> i64 {
        i64::try_from(self.bridge.clear_event_callbacks()).unwrap_or(i64::MAX)
    }

    /// Publishes one message and returns its stable message identifier.
    ///
    /// @param array{broker: string, exchange: string, routing_key: string,
    ///   payload: string, message_id: string, content_type?: string,
    ///   correlation_id?: string, delay_ms?: int, timeout_ms?: int,
    ///   headers?: array<string, bool|int|float|string|null>} $message
    ///
    /// Payload and all headers are limited to 1 MiB and 64 KiB per call
    /// respectively. Headers are flat, contain at most 128 entries, and
    /// `timeout_ms` is between 1 and 86,400,000.
    ///
    /// @throws \Goopil\RabbitRs\BackpressureException when the bounded publish
    ///   buffer is full (outage with sustained traffic); retry with the same
    ///   message later. Already-buffered messages are never dropped.
    /// @throws \Goopil\RabbitRs\ConnectionException on connection-level
    ///   transport failures (stale generation, source replacement, closed
    ///   pool); catch it before the broader base exception to keep the
    ///   dedicated type.
    /// @throws \Goopil\RabbitRs\Exception for any other native publish
    ///   failure not covered by the dedicated types above.
    pub fn publish(&self, message: &ZendHashTable) -> PhpResult<String> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::publish")?;
        let publish = conversion::publish(message, "message", &self.delay_strategy)
            .map_err(rabbit_exception_message)?;

        let message_id = publish.request.properties.message_id.as_ref().to_owned();
        let payload_bytes = publish.request.payload.len();

        if self.publish_buffer.would_overflow(payload_bytes) {
            // Best-effort flush to make room. A failed flush re-buffers every
            // already-accepted message (they are never dropped); the re-check
            // below then surfaces explicit backpressure instead of leaking a
            // transport error the caller did not cause.
            let _ = self.flush();
            if self.publish_buffer.would_overflow(payload_bytes) {
                return backpressure_exception(&format!(
                    "publish buffer is full ({} messages, {} buffered bytes); retry after flush",
                    self.publish_buffer.buffered_len(),
                    self.publish_buffer.buffered_bytes(),
                ));
            }
        }

        let started_batch = self.publish_buffer.enqueue(publish);

        if self.publish_buffer.should_flush() {
            // Pipelined flush (Round D): the batch is spawned on the runtime
            // and publish returns before confirmations resolve. Non-confirmed
            // outcomes surface at the next operation (see below).
            self.publish_buffer.flush_triggered()?;
        } else if started_batch {
            // The deadline is armed but not due yet: arm the timer so the
            // batch flushes even if this process never publishes, pops, or
            // flushes again.
            self.publish_buffer.ensure_flush_timer();
        }

        self.bridge.drain();
        self.surface_publish_errors()?;
        Ok(message_id)
    }

    /// Flushes the publish buffer, sending all buffered messages to the broker.
    ///
    /// Outstanding pipelined drains are quiesced first so their re-buffered
    /// publications are visible to this drain. Every buffered
    /// publication is confirmed — or its failure raised — when `flush`
    /// returns.
    ///
    /// In blind mode this is a barrier: every request enqueued on the publish
    /// pump before this call — including buffered publications flushed just
    /// above and any earlier blind publish — has been handed to the transport
    /// (or dropped for lack of a channel during recovery) when `flush`
    /// returns. Hand-off is not delivery: per the blind fire-and-forget
    /// contract, a later transport failure is a silent loss.
    pub fn flush(&self) -> PhpResult<()> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::flush")?;
        self.publish_buffer.flush_all()?;
        if matches!(self.client.safety_mode(), SafetyMode::Blind)
            && let Err(error) = self.handle.runtime().block_on(self.client.flush_blind())
        {
            return client_exception(&error);
        }
        self.bridge.drain();
        self.surface_publish_errors()
    }

    /// Publishes multiple messages in one boundary crossing.
    ///
    /// @param list<array{broker: string, exchange: string, routing_key: string,
    ///   payload: string, message_id: string, content_type?: string,
    ///   correlation_id?: string, delay_ms?: int, timeout_ms?: int,
    ///   headers?: array<string, bool|int|float|string|null>}> $messages
    /// @return list<string>
    ///
    /// A batch contains at most 256 messages and 1 MiB of cumulative payload.
    /// Header count and size limits are cumulative across the complete call.
    ///
    /// Partial success: the batch is submitted as one boundary crossing and
    /// every outcome is awaited, but outcomes are evaluated in input order
    /// and the call short-circuits on the first `Returned` outcome, whose
    /// unroutable error is raised. The messages that follow it were still
    /// submitted and may be confirmed — their message identifiers are not
    /// returned with the exception (duplicates are permitted and identifiable
    /// via `message_id`); the metrics snapshot remains the source of truth
    /// for what reached the broker.
    pub fn publish_batch(&self, messages: &ZendHashTable) -> PhpResult<Vec<String>> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::publishBatch")?;
        self.flush()?;
        let publishes = conversion::publish_batch(messages, &self.delay_strategy)
            .map_err(rabbit_exception_message)?;
        let requests = publishes
            .into_iter()
            .map(|publish| (publish.broker, publish.request))
            .collect();
        match self
            .handle
            .runtime()
            .block_on(self.client.publish_batch(requests))
        {
            Ok(outcomes) => {
                self.bridge.drain();
                outcomes.into_iter().map(publish_message_id).collect()
            }
            Err(error) => {
                self.bridge.drain();
                client_exception(&error)
            }
        }
    }

    /// Opens a consumer for a configured profile.
    pub fn consumer(&self, profile: &str) -> PhpResult<Consumer> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::consumer")?;
        match self
            .handle
            .runtime()
            .block_on(self.client.consumer(profile))
        {
            Ok(handle) => Ok(Consumer::new(
                handle,
                self.handle.runtime().clone(),
                self.pid,
                Arc::clone(&self.bridge),
                Arc::clone(&self.publish_buffer),
            )),
            Err(error) => client_exception(&error),
        }
    }

    /// Returns the current native metrics snapshot.
    ///
    /// A pending pipelined publish failure surfaces here (thrown) before the
    /// snapshot is built, so a failed publish is observable at the next
    /// stats operation at the latest.
    ///
    /// @return array{closed: bool, pid: int, handle: string,
    ///   publishes_total: int, confirmations_total: int, returns_total: int,
    ///   backpressure_total: int, publication_retries_total: int,
    ///   connection_blocked: int, connection_blocked_total: int,
    ///   reconnects_total: int, deliveries_total: int,
    ///   duplicates_total: int, acks_total: int, rejects_total: int,
    ///   dropped_publications_total: int, dropped_error_records_total: int,
    ///   dropped_settlement_errors_total: int,
    ///   publish_buffered: int, publish_buffered_bytes: int,
    ///   confirmation_latency_p50: int, confirmation_latency_p95: int,
    ///   confirmation_latency_p99: int, settlement_latency_p50: int,
    ///   settlement_latency_p95: int, settlement_latency_p99: int}
    ///
    /// Latency percentiles are integer milliseconds (`0` when no samples have
    /// been recorded yet).
    pub fn stats(&self) -> PhpResult<ZBox<ZendHashTable>> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::stats")?;
        self.surface_publish_errors()?;
        let mut stats = ZendHashTable::new();
        stats.insert("closed", self.handle.is_closed())?;
        stats.insert("pid", i64::from(self.pid))?;
        stats.insert("handle", self.handle.identifier())?;
        let metrics = self.client.metrics_snapshot();
        for (key, value) in [
            ("publishes_total", metrics.publishes_total),
            ("confirmations_total", metrics.confirmations_total),
            ("returns_total", metrics.returns_total),
            ("backpressure_total", metrics.backpressure_total),
            (
                "publication_retries_total",
                metrics.publication_retries_total,
            ),
            ("connection_blocked", metrics.connection_blocked),
            ("connection_blocked_total", metrics.connection_blocked_total),
            ("reconnects_total", metrics.reconnects_total),
            ("deliveries_total", metrics.deliveries_total),
            ("duplicates_total", metrics.duplicates_total),
            ("acks_total", metrics.acks_total),
            ("rejects_total", metrics.rejects_total),
            (
                "dropped_settlement_errors_total",
                metrics.dropped_settlement_errors_total,
            ),
        ] {
            stats.insert(key, i64_from_counter(value))?;
        }
        stats.insert(
            "dropped_publications_total",
            i64_from_counter(self.publish_buffer.dropped_publications()),
        )?;
        stats.insert(
            "dropped_error_records_total",
            i64_from_counter(self.publish_buffer.dropped_error_records()),
        )?;
        // Publish buffer occupancy (Round K #143): the soak tripwire reads
        // this to catch a re-buffer leak path (buffer must quiesce to zero).
        stats.insert(
            "publish_buffered",
            i64::try_from(self.publish_buffer.buffered_len()).unwrap_or(i64::MAX),
        )?;
        stats.insert(
            "publish_buffered_bytes",
            i64::try_from(self.publish_buffer.buffered_bytes()).unwrap_or(i64::MAX),
        )?;

        insert_percentile(
            &mut stats,
            "confirmation_latency_p50",
            metrics.confirmation_latency.percentile_ns(50.0),
        )?;
        insert_percentile(
            &mut stats,
            "confirmation_latency_p95",
            metrics.confirmation_latency.percentile_ns(95.0),
        )?;
        insert_percentile(
            &mut stats,
            "confirmation_latency_p99",
            metrics.confirmation_latency.percentile_ns(99.0),
        )?;
        insert_percentile(
            &mut stats,
            "settlement_latency_p50",
            metrics.settlement_latency.percentile_ns(50.0),
        )?;
        insert_percentile(
            &mut stats,
            "settlement_latency_p95",
            metrics.settlement_latency.percentile_ns(95.0),
        )?;
        insert_percentile(
            &mut stats,
            "settlement_latency_p99",
            metrics.settlement_latency.percentile_ns(99.0),
        )?;

        self.bridge.drain();

        Ok(stats)
    }

    /// Returns publish error records evicted before they could be read.
    ///
    /// The counter remains readable after explicit close without consuming
    /// pending publish errors. It belongs to this pool's publish buffer.
    pub fn droppedErrorRecordsTotal(&self) -> PhpResult<i64> {
        if self.pid != std::process::id() {
            return rabbit_exception(
                "Goopil\\RabbitRs\\Pool::droppedErrorRecordsTotal cannot use a pool inherited across fork",
            );
        }
        Ok(i64_from_counter(
            self.publish_buffer.dropped_error_records(),
        ))
    }

    /// Returns settlement error records evicted before they could be read.
    ///
    /// The counter remains readable after explicit close. It is shared by
    /// pools using the same client and may grow while another pool is open.
    pub fn droppedSettlementErrorsTotal(&self) -> PhpResult<i64> {
        if self.pid != std::process::id() {
            return rabbit_exception(
                "Goopil\\RabbitRs\\Pool::droppedSettlementErrorsTotal cannot use a pool inherited across fork",
            );
        }
        Ok(i64_from_counter(
            self.client
                .metrics_snapshot()
                .dropped_settlement_errors_total,
        ))
    }

    /// Returns the number of pending messages in a queue on the given broker.
    ///
    /// Flushes the publish buffer first (quiescing outstanding pipelined
    /// drains) so publications accepted by this pool are counted.
    pub fn size(&self, broker: &str, queue: &str) -> PhpResult<i64> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::size")?;
        self.publish_buffer.flush_all()?;
        self.surface_publish_errors()?;
        match self
            .handle
            .runtime()
            .block_on(self.client.queue_size(broker, queue))
        {
            Ok(count) => Ok(i64::from(count)),
            Err(error) => client_exception(&error),
        }
    }

    /// Purges all messages from a queue on the given broker.
    ///
    /// Flushes the publish buffer first (quiescing outstanding pipelined
    /// drains) so buffered publications cannot repopulate the queue after
    /// the purge.
    pub fn clear(&self, broker: &str, queue: &str) -> PhpResult<()> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::clear")?;
        self.publish_buffer.flush_all()?;
        self.surface_publish_errors()?;
        match self
            .handle
            .runtime()
            .block_on(self.client.clear_route(broker, queue))
        {
            Ok(()) => Ok(()),
            Err(error) => client_exception(&error),
        }
    }

    /// Declares a queue on the given broker.
    ///
    /// `$kind` is `'quorum'` (default) or `'classic'`; `$durable` defaults to
    /// true. The declaration uses the full expected spec, so it doubles as an
    /// argument-mismatch check: an existing queue with different arguments
    /// fails with a precondition error.
    ///
    /// @param string|null $kind 'quorum'|'classic'|null
    #[php(defaults(kind = None, durable = true))]
    pub fn declareQueue(
        &self,
        broker: &str,
        queue: &str,
        kind: Option<&str>,
        durable: bool,
    ) -> PhpResult<()> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::declareQueue")?;
        let kind = match kind.unwrap_or("quorum") {
            "quorum" => QueueKind::Quorum,
            "classic" => QueueKind::Classic,
            other => {
                return rabbit_exception(format!(
                    "Goopil\\RabbitRs\\Pool::declareQueue(): unsupported queue kind '{other}', expected 'quorum' or 'classic'"
                ));
            }
        };
        let spec = QueueSpec {
            name: queue.to_owned(),
            durable,
            exclusive: false,
            auto_delete: false,
            kind,
            dead_letter_exchange: None,
            dead_letter_routing_key: None,
            message_ttl: None,
            expires: None,
            delivery_limit: None,
            arguments: Headers::new(),
        };
        match self
            .handle
            .runtime()
            .block_on(self.client.declare_queue(broker, &spec))
        {
            Ok(()) => Ok(()),
            Err(error) => client_exception(&error),
        }
    }

    /// Declares a binding from `$queue` to `$exchange` with `$routingKey`.
    /// Binding declarations are idempotent on the broker.
    pub fn bindQueue(
        &self,
        broker: &str,
        exchange: &str,
        queue: &str,
        routing_key: &str,
    ) -> PhpResult<()> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::bindQueue")?;
        let spec = BindingSpec {
            queue: queue.to_owned(),
            exchange: exchange.to_owned(),
            routing_key: routing_key.to_owned(),
        };
        match self
            .handle
            .runtime()
            .block_on(self.client.bind_queue(broker, &spec))
        {
            Ok(()) => Ok(()),
            Err(error) => client_exception(&error),
        }
    }

    /// Deletes a queue on the given broker. A missing queue resolves
    /// successfully (idempotent deletion).
    pub fn deleteQueue(&self, broker: &str, queue: &str) -> PhpResult<()> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::deleteQueue")?;
        match self
            .handle
            .runtime()
            .block_on(self.client.delete_queue(broker, queue))
        {
            Ok(()) => Ok(()),
            Err(error) => client_exception(&error),
        }
    }

    /// Verifies an exchange's existence with a passive declare, without
    /// creating it. Throws when the exchange is missing or the broker
    /// rejects the probe.
    pub fn verifyExchange(&self, broker: &str, exchange: &str) -> PhpResult<()> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::verifyExchange")?;
        match self
            .handle
            .runtime()
            .block_on(self.client.verify_exchange(broker, exchange))
        {
            Ok(()) => Ok(()),
            Err(error) => client_exception(&error),
        }
    }

    /// Probes whether the broker supports the delayed-message plugin by
    /// declaring and deleting a throwaway `x-delayed-message` exchange.
    /// Returns false when the plugin is provably absent, and throws when the
    /// probe is inconclusive (broker unreachable, permission denied, or any
    /// unexpected failure) so callers can degrade deliberately.
    pub fn probeDelayPlugin(&self, broker: &str) -> PhpResult<bool> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::probeDelayPlugin")?;
        match self
            .handle
            .runtime()
            .block_on(self.client.probe_delay_plugin(broker))
        {
            Ok(present) => Ok(present),
            Err(error) => client_exception(&error),
        }
    }

    /// Fetches one message from a queue with `basic.get` on a dedicated
    /// channel, settling it immediately: `$requeue = true` inspects without
    /// consuming (the message returns to the queue), `$requeue = false`
    /// acknowledges it away. Returns null when the queue is empty.
    ///
    /// Flushes the publish buffer first (quiescing outstanding pipelined
    /// drains) so a buffered publication is on the broker before the fetch.
    ///
    /// @return array{message_id: string, payload: string}|null null = queue empty
    #[php(defaults(requeue = true))]
    pub fn getMessage(
        &self,
        broker: &str,
        queue: &str,
        requeue: bool,
    ) -> PhpResult<Option<ZBox<ZendHashTable>>> {
        self.ensure_open("Goopil\\RabbitRs\\Pool::getMessage")?;
        self.publish_buffer.flush_all()?;
        self.surface_publish_errors()?;
        match self
            .handle
            .runtime()
            .block_on(self.client.get_message(broker, queue, requeue))
        {
            Ok(Some(message)) => {
                let mut table = ZendHashTable::new();
                table.insert(
                    "message_id",
                    message.message_id.unwrap_or_default().as_str(),
                )?;
                table.insert("payload", PhpString::from_bytes(message.payload.as_ref()))?;
                Ok(Some(table))
            }
            Ok(None) => Ok(None),
            Err(error) => client_exception(&error),
        }
    }

    /// Drains non-confirmed publish outcomes recorded by the pipelined
    /// flush, returning one hash per record with `kind`, `message_id`, and
    /// `message`. The queue is cleared by this call; the same records would
    /// otherwise surface as exceptions at the next publish/flush/size/
    /// clear/stats operation. It remains available after an explicit close so
    /// callers can inspect failures retained during shutdown.
    ///
    /// @return list<array{kind: string, message_id: string, message: string}>
    pub fn drainErrors(&self) -> PhpResult<ZBox<ZendHashTable>> {
        if self.pid != std::process::id() {
            return rabbit_exception(
                "Goopil\\RabbitRs\\Pool::drainErrors cannot use a pool inherited across fork",
            );
        }
        self.bridge.drain();
        let errors = self.publish_buffer.take_errors();
        let mut table = ZendHashTable::new();
        for (i, error) in errors.iter().enumerate() {
            let mut entry = ZendHashTable::new();
            entry.insert("kind", error.kind.as_str())?;
            entry.insert("message_id", error.message_id.as_str())?;
            entry.insert("message", error.message.as_str())?;
            table.insert(i, entry)?;
        }
        Ok(table)
    }

    /// Closes this pool handle.
    ///
    /// Closing releases this pool's claim on the shared connection handle:
    /// sibling pools built from the same configuration fingerprint keep
    /// working, and the shared connection itself is torn down only when the
    /// last claim closes. Publication failures retained during the flush can
    /// be read with `drainErrors()` after closing.
    pub fn close(&self) -> PhpResult<()> {
        if self.pid != std::process::id() {
            return rabbit_exception("cannot close a pool inherited across fork");
        }
        if !self.claim_open.load(Ordering::Acquire) {
            return Ok(());
        }
        // Flush before closing under full-deadline semantics: an explicit
        // close() keeps the caller's timeout contract. Flush failures are
        // retained for drainErrors(); retriable
        // publications were re-buffered by flush_batch and are counted as
        // dropped by the destructor's bounded flush; deadline-expired
        // publications are counted by rebuffer itself (audit F-18).
        let _ = self.publish_buffer.flush_all_for_close();
        if matches!(self.client.safety_mode(), SafetyMode::Blind) {
            // As with flush(), wait until previously enqueued blind publishes
            // have been handed to the transport before releasing the claim.
            let _ = self.handle.runtime().block_on(self.client.flush_blind());
        }
        if !self.claim_open.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        match self
            .handle
            .runtime()
            .block_on(self.handle.close_claim(self.client.as_ref()))
        {
            Ok(()) => Ok(()),
            Err(error) => client_exception(&error),
        }
    }

    /// Auto-flushes buffered messages when the pool is garbage collected.
    ///
    /// The pool's claim on the shared connection handle is released here
    /// too, so a pool object that is dropped without an explicit `close()`
    /// never leaks a claim. Releasing the last claim without a close keeps
    /// the connection available for registry reuse.
    pub fn __destruct(&self) {
        if self.pid != std::process::id() {
            return;
        }
        // Fixed teardown budget (audit F-18): the destructor must not block
        // for up to the per-message timeout (30 s default, 24 h ceiling) at
        // FPM or request shutdown. Anything the budget could not confirm is
        // counted in `dropped_publications_total`; an explicit flush() or
        // close() keeps full-deadline semantics.
        self.publish_buffer.flush_teardown();
        if matches!(self.client.safety_mode(), SafetyMode::Blind) {
            let _ = self.handle.runtime().block_on(async {
                tokio::time::timeout(
                    super::publish_buffer::TEARDOWN_FLUSH_BUDGET,
                    self.client.flush_blind(),
                )
                .await
            });
        }
        if self.claim_open.swap(false, Ordering::AcqRel) {
            self.handle.release_claim();
        }
    }
}

fn i64_from_counter(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Inserts a latency percentile as integer milliseconds into the stats table.
/// A `None` percentile (no samples recorded) is stored as `0`.
fn insert_percentile(
    stats: &mut ZendHashTable,
    key: &str,
    percentile_ns: Option<u64>,
) -> PhpResult<()> {
    let millis = percentile_ns.map_or(0, |nanos| nanos / 1_000_000);
    stats.insert(key, i64::try_from(millis).unwrap_or(i64::MAX))?;
    Ok(())
}

impl Pool {
    #[cfg(feature = "extension-tests")]
    pub(crate) fn for_testing(
        handle: Arc<ConnectionHandle>,
        client: Arc<ClientPool>,
        delay_strategy: DelayStrategy,
        flush_interval: Option<Duration>,
        flush_threshold: Option<usize>,
    ) -> Self {
        let publish_buffer = PublishBuffer::new(
            Arc::clone(&client),
            Arc::clone(&handle),
            flush_interval.unwrap_or(Duration::from_millis(1)),
        );
        let publish_buffer = match flush_threshold {
            Some(threshold) => publish_buffer.with_flush_threshold(threshold),
            None => publish_buffer,
        };
        Self {
            publish_buffer: Arc::new(publish_buffer),
            handle,
            bridge: EventBridge::shared(&client),
            client,
            delay_strategy,
            pid: std::process::id(),
            claim_open: AtomicBool::new(true),
        }
    }

    fn ensure_open(&self, operation: &str) -> PhpResult<()> {
        if self.pid != std::process::id() {
            return rabbit_exception(format!(
                "{operation} cannot use a pool inherited across fork"
            ));
        }
        if !self.claim_open.load(Ordering::Acquire) || self.handle.is_closed() {
            return rabbit_exception(format!("{operation} cannot use a closed pool"));
        }
        Ok(())
    }

    /// Surfaces the oldest pending publish error (recorded by the pipelined
    /// flush or a sync flush surplus) as the exception its kind maps to,
    /// mirroring the sync `client_exception` mapping. Remaining records stay
    /// in the bounded queue for later operations or an explicit drain.
    fn surface_publish_errors(&self) -> PhpResult<()> {
        let Some(first) = self.publish_buffer.take_next_error() else {
            return Ok(());
        };
        let message = if first.message_id.is_empty() {
            first.message
        } else {
            format!("message {}: {}", first.message_id, first.message)
        };
        match first.kind.as_str() {
            "Transport" => connection_exception(&message),
            "Backpressure" => backpressure_exception(&message),
            _ => rabbit_exception(&message),
        }
    }
}

#[cfg(all(test, feature = "extension-tests"))]
mod close_tests {
    use super::*;
    use bytes::Bytes;
    use rabbit_rs_core::config::{
        BrokerConfig, Config, Credentials, DelayConfig, Endpoint, PublisherConfigSection,
        TlsConfig, TopologyMode,
    };
    use rabbit_rs_core::publisher::{
        Destination, MessageProperties, PublishRequest, PublisherConfig,
    };
    use rabbit_rs_core::transport::mock::MockTransport;
    use rabbit_rs_core::transport::{PublishConfirmation, ReturnedMessage};
    use zend_link_stubs as _;

    #[test]
    fn close_waits_for_already_enqueued_blind_publications() {
        let config: Arc<rabbit_rs_core::config::ValidatedConfig> = Config {
            brokers: vec![BrokerConfig {
                name: "main".to_owned(),
                hosts: vec![Endpoint::new("rabbit.local", 5672)],
                vhost: "/blind-close-test".to_owned(),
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
        .into();
        let handle = RuntimeRegistry::global()
            .acquire(ConnectionKey::from_config(&config))
            .expect("connection handle");
        let transport = Arc::new(MockTransport::default());
        let gate = transport.push_publish_gate();
        let client = Arc::new(ClientPool::new_for_tests(
            Arc::clone(&config),
            transport,
            PublisherConfig::with_safety(1024, Duration::from_secs(30), SafetyMode::Blind),
        ));
        let pool = Pool::for_testing(
            Arc::clone(&handle),
            Arc::clone(&client),
            DelayStrategy::compile(&config),
            None,
            None,
        );
        let request = PublishRequest::new(
            Destination::new("jobs", "orders"),
            Bytes::from_static(b"job"),
            MessageProperties::new("blind-close"),
            tokio::time::Instant::now() + Duration::from_secs(10),
        );
        handle
            .runtime()
            .block_on(client.publish_batch(vec![("main".into(), request)]))
            .expect("blind publication enqueued");
        handle.runtime().block_on(gate.wait_entered());

        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let controller = std::thread::spawn(move || {
            let closed_before_release = closed_rx.recv_timeout(Duration::from_millis(200)).is_ok();
            let _ = gate.release();
            closed_before_release
        });
        let result = pool.close();
        let _ = closed_tx.send(());
        assert!(
            !controller.join().expect("gate controller"),
            "close returned before blind handoff"
        );
        assert!(result.is_ok(), "close failed");
    }

    fn async_close_fixture() -> (Pool, Arc<MockTransport>) {
        let config: Arc<rabbit_rs_core::config::ValidatedConfig> = Config {
            brokers: vec![BrokerConfig {
                name: "main".to_owned(),
                hosts: vec![Endpoint::new("rabbit.local", 5672)],
                vhost: "/async-close-test".to_owned(),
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
        .into();
        let handle = RuntimeRegistry::global()
            .acquire(ConnectionKey::from_config(&config))
            .expect("connection handle");
        let transport = Arc::new(MockTransport::default());
        let client = Arc::new(ClientPool::new(
            Arc::clone(&config),
            Arc::clone(&transport) as _,
        ));
        let pool = Pool::for_testing(
            Arc::clone(&handle),
            Arc::clone(&client),
            DelayStrategy::compile(&config),
            None,
            None,
        );
        (pool, transport)
    }

    #[test]
    fn close_retains_two_late_async_errors() {
        let (pool, transport) = async_close_fixture();
        let confirmations = [
            transport.push_controlled_confirmation(),
            transport.push_controlled_confirmation(),
        ];
        for id in ["first", "second"] {
            pool.publish_buffer
                .enqueue(crate::conversion::NativePublish {
                    broker: "main".into(),
                    request: PublishRequest::new(
                        Destination::new("jobs", "orders"),
                        Bytes::from_static(b"job"),
                        MessageProperties::new(id),
                        tokio::time::Instant::now() + Duration::from_secs(60),
                    ),
                });
            pool.publish_buffer
                .flush_triggered()
                .expect("drain spawned");
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while transport
            .operations()
            .iter()
            .filter(|op| {
                matches!(
                    op,
                    rabbit_rs_core::transport::mock::TransportOperation::Publish(_)
                )
            })
            .count()
            < 2
            && std::time::Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        assert_eq!(
            transport
                .operations()
                .iter()
                .filter(|op| matches!(
                    op,
                    rabbit_rs_core::transport::mock::TransportOperation::Publish(_)
                ))
                .count(),
            2
        );
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        let controller = std::thread::spawn(move || {
            let early = closed_rx.recv_timeout(Duration::from_secs(1)).is_ok();
            for confirmation in confirmations {
                confirmation.resolve(Ok(PublishConfirmation::Ack(Some(ReturnedMessage {
                    reply_code: 312,
                    reply_text: "NO_ROUTE".to_owned(),
                    exchange: "jobs".to_owned(),
                    routing_key: "orders".to_owned(),
                    payload: Bytes::from_static(b"job"),
                }))));
            }
            early
        });
        let result = pool.close();
        let _ = closed_tx.send(());
        assert!(
            !controller.join().expect("confirmation controller"),
            "close returned before async errors resolved"
        );
        assert!(result.is_ok());
        let mut ids: Vec<_> = pool
            .publish_buffer
            .take_errors()
            .into_iter()
            .map(|error| error.message_id)
            .collect();
        ids.sort();
        assert_eq!(ids, ["first", "second"]);
    }
}
