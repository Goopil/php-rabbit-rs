<?php

// Stubs for rabbit_rs

namespace Goopil\RabbitRs {
    /**
     * Thrown when the bounded publish buffer is full (backpressure): retry
     * with the same message later; already-buffered messages are never dropped.
     */
    class BackpressureException extends \Goopil\RabbitRs\Exception {
        public function __construct() {}

        /**
         * Throws a backpressure exception carrying the given message.
         *
         * @return never
         *
         * @param string $message
         */
        public static function throw(string $message): void {}
    }

    /**
     * Thrown on broker connection-level failures (transport errors, stale
     * connection generations, source replacement).
     */
    class ConnectionException extends \Goopil\RabbitRs\Exception {
        public function __construct() {}

        /**
         * Throws a connection exception carrying the given message; never returns.
         *
         * A native exception's message can only be set when the exception is
         * thrown (the base PHP exception message is written by the throw
         * machinery), so PHP userland that must surface a connection-level
         * failure itself — e.g. the Laravel queue draining an async settlement
         * error — calls this factory instead of constructing the class.
         *
         * @return never
         *
         * @param string $message
         */
        public static function throw(string $message): void {}
    }

    /**
     * Native consumer for an aggregated subscription profile.
     *
     * Obtained via `Pool::consumer()`; not constructible from PHP.
     */
    class Consumer {
        public function __construct() {}

        /**
         * Closes the consumer handle when PHP garbage-collects the object.
         *
         * This is a best-effort safety net that prevents AMQP channel leaks in
         * long-lived processes (Octane, daemons) when `close()` is never called
         * explicitly. The underlying `ConsumerHandle::Drop` also sends `Close` to
         * the actor so channels are closed even if PHP never calls `close()`.
         */
        public function __destruct() {}

        /**
         * Acknowledges a batch of deliveries across potentially different channels.
         *
         * Fire-and-forget: enqueues each settlement command without blocking.
         * Bounded to 256 deliveries per call. The cap is checked before any
         * settlement is enqueued so a rejected call has no side effects
         * (audit F-20).
         *
         * Settlement is partial when an entry fails mid-loop (already-settled
         * token, closed consumer set, or a settlement channel that stays full
         * through backpressure): entries enqueued before the failing one stay
         * settled, and the error surfaces after the loop returns.
         *
         * @param list<\Goopil\RabbitRs\Delivery> $deliveries
         *
         * @param array $deliveries
         * @return void
         */
        public function ackBatch(array $deliveries): void {}

        /**
         * Acknowledges a contiguous prefix of deliveries up to and including the
         * given delivery using a single AMQP `basic.ack` with `multiple=true`.
         *
         * Fire-and-forget: enqueues the command and returns immediately.
         *
         * @param \Goopil\RabbitRs\Delivery $delivery
         * @return void
         */
        public function ackThrough(\Goopil\RabbitRs\Delivery $delivery): void {}

        /**
         * Closes this consumer handle.
         *
         * @return void
         */
        public function close(): void {}

        /**
         * Drains settlement errors that have surfaced asynchronously since the
         * last call. Returns an array of error hashes, each containing
         * `delivery_tag`, `subscription`, `error_kind`, and `message`. It also
         * remains available after close, including errors recorded during close.
         *
         * @return list<array{delivery_tag: int, subscription: string,
         *   error_kind: string, message: string}>
         */
        public function drainErrors(): array {}

        /**
         * Returns the current process-local reliable TTL pause incidents.
         * Reading this snapshot does not clear it; delivery tags are scoped to
         * the listed connection generation and are not stable message IDs.
         *
         * The message ID hash is provided only when the producer supplied a
         * nonempty ID; predictable IDs can still be guessed from their hashes.
         *
         * @return list<array{subscription: string, error_kind: string, cause: string, message_id_sha256?: string, delivery_tag: int, generation: int}>
         */
        public function getPausedSubscriptions(): array {}

        /**
         * Returns per-subscription prefetch state for observability.
         *
         * Returns an array keyed by subscription name; each entry contains
         * `mode` (`"fixed"` or `"adaptive"`), `prefetch` (currently applied
         * value), and `ewma_ms` (EWMA of acknowledged settlement latency in
         * milliseconds, 0 before any acknowledged job).
         *
         * @return array
         */
        public function getPrefetchStats(): array {}

        /**
         * Returns the next delivery within the requested timeout.
         *
         * The fast path checks the lock-free buffer without crossing into the
         * async runtime. The slow path blocks on the async runtime with the
         * specified timeout.
         *
         * `timeoutMs` shares the publish deadline's 24 h ceiling
         * (`MAX_TIMEOUT_MS`): a value beyond 86_400_000 ms throws a PHP
         * `\ValueError` naming the bound before any delivery is drained, so an
         * oversized timeout can never park the calling thread indefinitely.
         *
         * @param int $timeoutMs
         * @return \Goopil\RabbitRs\Delivery|null
         */
        public function next(int $timeoutMs): ?\Goopil\RabbitRs\Delivery {}

        /**
         * Drains up to `max` deliveries from the buffer in one call.
         *
         * The fast path checks the lock-free buffer without crossing into the
         * async runtime. When the buffer is empty, the slow path blocks on the
         * async runtime with the specified timeout, then drains whatever is
         * available. `max` is clamped to `1..=256`.
         *
         * `timeoutMs` shares the publish deadline's 24 h ceiling
         * (`MAX_TIMEOUT_MS`): a value beyond 86_400_000 ms throws a PHP
         * `\ValueError` naming the bound before any delivery is drained.
         *
         * @return list<\Goopil\RabbitRs\Delivery>
         *
         * @param int $max
         * @param int $timeoutMs
         */
        public function nextBatch(int $max, int $timeoutMs): array {}

        /**
         * Attempts to return the next delivery without blocking.
         *
         * Returns `Some(Delivery)` when one is available in the buffer,
         * or `None` when the buffer is empty. No timeout, no async wait.
         *
         * @return \Goopil\RabbitRs\Delivery|null
         */
        public function tryNext(): ?\Goopil\RabbitRs\Delivery {}
    }

    /**
     * Native delivery and its acknowledgement token.
     *
     * Obtained via `Consumer::next()`, `Consumer::tryNext()`, or
     * `Consumer::nextBatch()`; not constructible from PHP.
     */
    class Delivery {
        public function __construct() {}

        /**
         * Acknowledges the delivery (fire-and-forget with bounded backpressure).
         *
         * @return void
         */
        public function ack(): void {}

        /**
         * Returns the AMQP delivery tag.
         *
         * @return int
         */
        public function deliveryTag(): int {}

        /**
         * Returns delivery metadata as a PHP array.
         *
         * @return array{message_id: string, correlation_id?: string,
         *   subscription: string, attempts: int, state: string,
         *   headers: array<string, bool|int|float|string|array|null>}
         *
         * Nested broker structures (e.g. dead-letter `x-death` tables and field
         * arrays) round-trip as nested PHP arrays. Binary header values become
         * byte strings, and AMQP decimal values are dropped with a PHP notice
         * (PHP has no decimal scalar).
         */
        public function metadata(): array {}

        /**
         * Returns the binary-safe delivery payload.
         *
         * @return string
         */
        public function payload(): string {}

        /**
         * Rejects the delivery with optional requeueing (fire-and-forget).
         *
         * @param bool $requeue
         * @return void
         */
        public function reject(bool $requeue = false): void {}

        /**
         * Releases the delivery immediately or after a delay (fire-and-forget).
         *
         * @param int $delayMs
         * @return void
         */
        public function release(int $delayMs = 0): void {}
    }

    /**
     * Base exception for all `rabbit_rs` native errors.
     */
    class Exception extends \Exception {
        public function __construct() {}
    }

    /**
     * Native `RabbitMQ` connection and operation pool.
     *
     * Each pool object holds one claim on its shared `ConnectionHandle` (the
     * process-local handle behind the config fingerprint). `close()` releases
     * that claim; the shared connection is torn down only when the last claim
     * closes, so transient probe pools (doctor, topology) never kill their
     * sibling pools (issue #221).
     */
    class Pool {
        /**
         * Creates a native pool from its PHP configuration.
         *
         * The `$config` array follows the normalized native configuration schema.
         * The optional `consumer.wait_timeout` key (integer milliseconds, default
         * 30000, bounded 1000..86400000) caps how long `consumer()` blocks while
         * a broker connection becomes ready before failing with a
         * ConnectionException.
         *
         * The optional `publisher.flush_interval` key (integer milliseconds,
         * default 1, bounded 0..3600000) sets the publish buffer's age-flush
         * trigger: a batch is flushed once it is older than this interval at the
         * next publish call (or other buffer-touching operation), even if it
         * never reaches the size threshold. `0` flushes on every triggering
         * operation. The interval only batches boundary crossings — it never
         * affects connections, so pools differing only in this value share one
         * connection.
         *
         * @param array $config
         */
        public function __construct(array $config) {}

        /**
         * Auto-flushes buffered messages when the pool is garbage collected.
         *
         * The pool's claim on the shared connection handle is released here
         * too, so a pool object that is dropped without an explicit `close()`
         * never leaks a claim. Releasing the last claim without a close keeps
         * the connection available for registry reuse.
         */
        public function __destruct() {}

        /**
         * Declares a binding from `$queue` to `$exchange` with `$routingKey`.
         * Binding declarations are idempotent on the broker.
         *
         * @param string $broker
         * @param string $exchange
         * @param string $queue
         * @param string $routing_key
         * @return void
         */
        public function bindQueue(string $broker, string $exchange, string $queue, string $routing_key): void {}

        /**
         * Purges all messages from a queue on the given broker.
         *
         * Flushes the publish buffer first (quiescing outstanding pipelined
         * drains) so buffered publications cannot repopulate the queue after
         * the purge.
         *
         * @param string $broker
         * @param string $queue
         * @return void
         */
        public function clear(string $broker, string $queue): void {}

        /**
         * Removes every registered event callback, returning how many were
         * removed (connection-state and backpressure combined).
         *
         * Connections sharing one native pool each register their own callbacks;
         * clearing allows a fresh registration to start from a clean slate.
         *
         * @return int
         */
        public function clearEventCallbacks(): int {}

        /**
         * Closes this pool handle.
         *
         * Closing releases this pool's claim on the shared connection handle:
         * sibling pools built from the same configuration fingerprint keep
         * working, and the shared connection itself is torn down only when the
         * last claim closes. Publication failures retained during the flush can
         * be read with `drainErrors()` after closing.
         *
         * @return void
         */
        public function close(): void {}

        /**
         * Opens a consumer for a configured profile.
         *
         * @param string $profile
         * @return \Goopil\RabbitRs\Consumer
         */
        public function consumer(string $profile): \Goopil\RabbitRs\Consumer {}

        /**
         * Declares a queue on the given broker.
         *
         * `$kind` is `'quorum'` (default) or `'classic'`; `$durable` defaults to
         * true. The declaration uses the full expected spec, so it doubles as an
         * argument-mismatch check: an existing queue with different arguments
         * fails with a precondition error.
         *
         * @param string|null $kind 'quorum'|'classic'|null
         *
         * @param string $broker
         * @param string $queue
         * @param string|null $kind
         * @param bool $durable
         * @return void
         */
        public function declareQueue(string $broker, string $queue, ?string $kind = null, bool $durable = true): void {}

        /**
         * Deletes a queue on the given broker. A missing queue resolves
         * successfully (idempotent deletion).
         *
         * @param string $broker
         * @param string $queue
         * @return void
         */
        public function deleteQueue(string $broker, string $queue): void {}

        /**
         * Drains non-confirmed publish outcomes recorded by the pipelined
         * flush, returning one hash per record with `kind`, `message_id`, and
         * `message`. The queue is cleared by this call; the same records would
         * otherwise surface as exceptions at the next publish/flush/size/
         * clear/stats operation. It remains available after an explicit close so
         * callers can inspect failures retained during shutdown.
         *
         * @return list<array{kind: string, message_id: string, message: string}>
         */
        public function drainErrors(): array {}

        /**
         * Returns publish error records evicted before they could be read.
         *
         * The counter remains readable after explicit close without consuming
         * pending publish errors. It belongs to this pool's publish buffer.
         *
         * @return int
         */
        public function droppedErrorRecordsTotal(): int {}

        /**
         * Returns settlement error records evicted before they could be read.
         *
         * The counter remains readable after explicit close. It is shared by
         * pools using the same client and may grow while another pool is open.
         *
         * @return int
         */
        public function droppedSettlementErrorsTotal(): int {}

        /**
         * Flushes the publish buffer, sending all buffered messages to the broker.
         *
         * Outstanding pipelined drains are quiesced first so their re-buffered
         * publications are visible to this drain. Every buffered
         * publication is confirmed — or its failure raised — when `flush`
         * returns.
         *
         * In blind mode this is a barrier: every request enqueued on the publish
         * pump before this call — including buffered publications flushed just
         * above and any earlier blind publish — has been handed to the transport
         * (or dropped for lack of a channel during recovery) when `flush`
         * returns. Hand-off is not delivery: per the blind fire-and-forget
         * contract, a later transport failure is a silent loss.
         *
         * @return void
         */
        public function flush(): void {}

        /**
         * Fetches one message from a queue with `basic.get` on a dedicated
         * channel, settling it immediately: `$requeue = true` inspects without
         * consuming (the message returns to the queue), `$requeue = false`
         * acknowledges it away. Returns null when the queue is empty.
         *
         * Flushes the publish buffer first (quiescing outstanding pipelined
         * drains) so a buffered publication is on the broker before the fetch.
         *
         * @return array{message_id: string, payload: string}|null null = queue empty
         *
         * @param string $broker
         * @param string $queue
         * @param bool $requeue
         */
        public function getMessage(string $broker, string $queue, bool $requeue = true): ?array {}

        /**
         * Registers a PHP callback invoked when publisher backpressure is detected.
         *
         * The callback receives `(string $broker, int $inFlight, int $capacity)`.
         * It is invoked synchronously on the PHP thread during publish, consume,
         * and `stats()` operations.
         *
         * @param callable(string, int, int): void $callback
         *
         * @param mixed $callback
         * @return void
         */
        public function onBackpressure(mixed $callback): void {}

        /**
         * Registers a PHP callback invoked when a broker connection state changes.
         *
         * The callback receives `(string $broker, string $state, int $generation)`.
         * It is invoked synchronously on the PHP thread during publish, consume,
         * and `stats()` operations.
         *
         * @param callable(string, string, int): void $callback
         *
         * @param mixed $callback
         * @return void
         */
        public function onConnectionState(mixed $callback): void {}

        /**
         * Probes whether the broker supports the delayed-message plugin by
         * declaring and deleting a throwaway `x-delayed-message` exchange.
         * Returns false when the plugin is provably absent, and throws when the
         * probe is inconclusive (broker unreachable, permission denied, or any
         * unexpected failure) so callers can degrade deliberately.
         *
         * @param string $broker
         * @return bool
         */
        public function probeDelayPlugin(string $broker): bool {}

        /**
         * Publishes one message and returns its stable message identifier.
         *
         * @param array{broker: string, exchange: string, routing_key: string,
         *   payload: string, message_id: string, content_type?: string,
         *   correlation_id?: string, delay_ms?: int, timeout_ms?: int,
         *   headers?: array<string, bool|int|float|string|null>} $message
         *
         * Message IDs must be nonempty, at most 255 UTF-8 bytes, and contain no NUL.
         * Payload and all headers are limited to 1 MiB and 64 KiB per call
         * respectively. Headers are flat, contain at most 128 entries, and
         * `timeout_ms` is between 1 and 86,400,000.
         *
         * @throws \Goopil\RabbitRs\BackpressureException when the bounded publish
         *   buffer is full (outage with sustained traffic); retry with the same
         *   message later. Already-buffered messages are never dropped.
         * @throws \Goopil\RabbitRs\ConnectionException on connection-level
         *   transport failures (stale generation, source replacement, closed
         *   pool); catch it before the broader base exception to keep the
         *   dedicated type.
         * @throws \Goopil\RabbitRs\Exception for any other native publish
         *   failure not covered by the dedicated types above.
         *
         * @param array $message
         * @return string
         */
        public function publish(array $message): string {}

        /**
         * Publishes multiple messages in one boundary crossing.
         *
         * @param list<array{broker: string, exchange: string, routing_key: string,
         *   payload: string, message_id: string, content_type?: string,
         *   correlation_id?: string, delay_ms?: int, timeout_ms?: int,
         *   headers?: array<string, bool|int|float|string|null>}> $messages
         * @return list<string>
         *
         * A batch contains at most 256 messages and 1 MiB of cumulative payload.
         * Each message ID must be nonempty, at most 255 UTF-8 bytes, and contain no NUL.
         * Header count and size limits are cumulative across the complete call.
         *
         * Partial success: the batch is submitted as one boundary crossing and
         * every outcome is awaited, but outcomes are evaluated in input order
         * and the call short-circuits on the first `Returned` outcome, whose
         * unroutable error is raised. The messages that follow it were still
         * submitted and may be confirmed — their message identifiers are not
         * returned with the exception (duplicates are permitted and identifiable
         * via `message_id`); the metrics snapshot remains the source of truth
         * for what reached the broker.
         *
         * @param array $messages
         */
        public function publishBatch(array $messages): array {}

        /**
         * Returns the number of pending messages in a queue on the given broker.
         *
         * Flushes the publish buffer first (quiescing outstanding pipelined
         * drains) so publications accepted by this pool are counted.
         *
         * @param string $broker
         * @param string $queue
         * @return int
         */
        public function size(string $broker, string $queue): int {}

        /**
         * Returns the current native metrics snapshot.
         *
         * A pending pipelined publish failure surfaces here (thrown) before the
         * snapshot is built, so a failed publish is observable at the next
         * stats operation at the latest.
         *
         * @return array{closed: bool, pid: int, handle: string,
         *   publishes_total: int, confirmations_total: int, returns_total: int,
         *   backpressure_total: int, publication_retries_total: int,
         *   connection_blocked: int, connection_blocked_total: int,
         *   reconnects_total: int, deliveries_total: int,
         *   duplicates_total: int, acks_total: int, rejects_total: int,
         *   dropped_publications_total: int, dropped_error_records_total: int,
         *   dropped_settlement_errors_total: int,
         *   publish_buffered: int, publish_buffered_bytes: int,
         *   confirmation_latency_p50: int, confirmation_latency_p95: int,
         *   confirmation_latency_p99: int, settlement_latency_p50: int,
         *   settlement_latency_p95: int, settlement_latency_p99: int}
         *
         * Latency percentiles are integer milliseconds (`0` when no samples have
         * been recorded yet).
         */
        public function stats(): array {}

        /**
         * Verifies an exchange's existence with a passive declare, without
         * creating it. Throws when the exchange is missing or the broker
         * rejects the probe.
         *
         * @param string $broker
         * @param string $exchange
         * @return void
         */
        public function verifyExchange(string $broker, string $exchange): void {}
    }
}
