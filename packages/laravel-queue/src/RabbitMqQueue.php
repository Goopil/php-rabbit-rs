<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel;

use Goopil\RabbitRs\BackpressureException;
use Goopil\RabbitRs\ConnectionException;
use Goopil\RabbitRs\Consumer;
use Goopil\RabbitRs\Delivery;
use Goopil\RabbitRs\Exception as NativeException;
use Goopil\RabbitRs\Laravel\Events\BackpressureDetected;
use Goopil\RabbitRs\Laravel\Events\ConnectionStateChanged;
use Goopil\RabbitRs\Laravel\Exceptions\QueueException;
use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;
use Goopil\RabbitRs\Laravel\Support\DelayPluginGuard;
use Goopil\RabbitRs\Laravel\Support\MessageMapper;
use Goopil\RabbitRs\Laravel\Support\ProbeStatefile;
use Goopil\RabbitRs\Laravel\Support\WorkerProfileResolver;
use Goopil\RabbitRs\Pool;
use Illuminate\Contracts\Queue\ClearableQueue;
use Illuminate\Contracts\Queue\Queue as QueueContract;
use Illuminate\Queue\Attributes\Delay;
use Illuminate\Queue\Queue;
use InvalidArgumentException;

/**
 * @noinspection PhpTooManyMethodsInspection
 *
 * Method count is dictated by the Illuminate\Contracts\Queue\Queue interface
 * and Laravel's Queue base class. Splitting would add indirection on the hot path.
 */
class RabbitMqQueue extends Queue implements ClearableQueue, QueueContract
{
    protected const CONTENT_TYPE_JSON = 'application/json';

    /**
     * Native publishBatch bounds, mirrored from the extension's conversion
     * budget (crates/rabbit-rs-php/src/conversion.rs): a call carrying more
     * than 256 messages or 1 MiB of cumulative payload is rejected wholesale,
     * before anything is sent. bulk() chunks prepared batches under them.
     */
    public const BATCH_MAX_MESSAGES = 256;

    public const BATCH_MAX_PAYLOAD_BYTES = 1_048_576;

    /**
     * Exact message the native consumer carries when the set is closed
     * (core's `ConsumerError::closed()`): the seam used to recognize a
     * closed-set pop without a dedicated exception kind.
     */
    private const CLOSED_SET_MESSAGE = 'consumer set is closed';

    /**
     * Bounded inline re-fetches after a closed-set pop (#309): the window
     * usually outlasts the recovery suspension, so the episode costs zero
     * throws instead of one per Laravel pop-loop iteration.
     */
    private const CLOSED_REFETCH_ATTEMPTS = 2;

    private const CLOSED_REFETCH_BACKOFF_MICROSECONDS = 250_000;

    /** @var array<string, Consumer> */
    private array $consumers = [];

    /** @var list<array{kind: string, message_id: string, message: string}> */
    private array $pendingPublishErrors = [];

    /** @var list<array{delivery_tag: int, subscription: string, error_kind: string, message: string}> */
    private array $pendingSettlementErrors = [];

    private bool $drainingSettlementErrors = false;

    private MessageMapper $messages;

    /**
     * @param  array<string, array<string, mixed>>  $routes
     * @param  array{confirm_timeout?: int}  $publisherConfig
     * @param  bool  $autoSubscribe  kept for call-site compatibility; the compiler pins the value to false
     */
    public function __construct(
        private readonly Pool $pool,
        private readonly array $routes,
        private readonly string $defaultQueue,
        bool $dispatchAfterCommit = false,
        ?MessageMapper $messages = null,
        private readonly WorkerProfileResolver $workerProfiles = new WorkerProfileResolver([]),
        private readonly int $blockForMilliseconds = 0,
        array $publisherConfig = [],
        // Deliberately write-only: the runtime branch is gone (v1 compile-time
        // rejection pins the compiled value to false), but dropping this
        // property means dropping the compiled key and the connector arg in
        // the same sweep (owner follow-up, outside this change's scope).
        private readonly bool $autoSubscribe = false, // @phpstan-ignore property.onlyWritten (deliberate compat shim, see comment above)
        private readonly bool $hasDeadLetter = false,
        // Effective delay mode as resolved at compile time: auto may have
        // degraded to ttl at connection compile (plugin absent), and only a
        // still-plugin-mode connection guards its delayed publishes below.
        private readonly string $delayMode = 'auto',
    ) {
        $this->dispatchAfterCommit = $dispatchAfterCommit;
        $this->messages = $messages ?? new MessageMapper($publisherConfig);
        $this->registerDefaultCallbacks();
    }

    private function registerDefaultCallbacks(): void
    {
        // Native callbacks accumulate on a shared pool, so re-registering the
        // defaults without clearing first would make every event fire once
        // per queue construction (worker/pool reuse). Clearing keeps the
        // default registration idempotent: the most recently constructed
        // queue on a pool owns the default event dispatch.
        $this->pool->clearEventCallbacks();
        $weak = \WeakReference::create($this);
        $this->pool->onConnectionState(
            static function (string $broker, string $state, int $generation) use ($weak): void {
                $queue = $weak->get();
                if ($queue !== null) {
                    $queue->onConnectionState($broker, $state, $generation);
                }
            },
        );
        $this->pool->onBackpressure(
            static function (string $broker, int $inFlight, int $capacity) use ($weak): void {
                $queue = $weak->get();
                if ($queue !== null) {
                    $queue->onBackpressure($broker, $inFlight, $capacity);
                }
            },
        );
    }

    /**
     * Default handler for connection state changes, dispatching the
     * ConnectionStateChanged event through the Laravel event system.
     *
     * Register a custom callback via Pool::onConnectionState() to replace
     * this default behavior; native callbacks accumulate, so call
     * Pool::clearEventCallbacks() first to drop the defaults.
     */
    public function onConnectionState(string $broker, string $state, int $generation): void
    {
        $this->probeStatefile()?->recordConnectionState($broker, $state);
        app('events')->dispatch(new ConnectionStateChanged($broker, $state, $generation));
    }

    /**
     * Default handler for backpressure detection, dispatching the
     * BackpressureDetected event through the Laravel event system.
     *
     * Register a custom callback via Pool::onBackpressure() to replace
     * this default behavior; native callbacks accumulate, so call
     * Pool::clearEventCallbacks() first to drop the defaults.
     */
    public function onBackpressure(string $broker, int $inFlight, int $capacity): void
    {
        app('events')->dispatch(new BackpressureDetected($broker, $inFlight, $capacity));
    }

    public function size($queue = null)
    {
        $this->surfaceRetainedPublishError();
        $queueName = $this->queueName($queue);
        $route = $this->route($queueName);

        try {
            // Force-flush the publish buffer before reading so a size() right
            // after a same-process dispatch sees the real depth (issue #194).
            $this->pool->flush();

            return $this->pool->size($route['broker'], $queueName);
        } catch (BackpressureException|ConnectionException $exception) {
            throw $exception;
        } catch (NativeException $exception) {
            throw QueueException::fromNative($exception);
        }
    }

    public function pendingSize($queue = null)
    {
        return $this->size($queue);
    }

    /**
     * Delayed jobs are not a state AMQP exposes on the job queue: delayed
     * publishes park in the TTL bucket queues (or on the plugin), and
     * nothing on the wire marks a ready message as delayed — there is no
     * gauge to read. Always 0 by design.
     *
     * @param  string|null  $queue
     */
    public function delayedSize($queue = null)
    {
        return 0;
    }

    /**
     * Reserved jobs are not a state AMQP exposes: an unacked delivery shows
     * up in the queue's unacked gauge, never in the ready count this driver
     * reads via a passive size probe — there is no per-job reserved gauge to
     * read. Always 0 by design.
     *
     * @param  string|null  $queue
     */
    public function reservedSize($queue = null)
    {
        return 0;
    }

    /**
     * The oldest pending job's creation time is not a state AMQP exposes:
     * the broker reports a ready-message count only, never per-message
     * metadata over a passive probe — there is no timestamp to read. Always
     * null by design.
     *
     * @param  string|null  $queue
     */
    public function creationTimeOfOldestPendingJob($queue = null)
    {
        return null;
    }

    public function clear($queue = null): int
    {
        $this->surfaceRetainedPublishError();
        $queueName = $this->queueName($queue);
        $route = $this->route($queueName);

        try {
            // Force-flush the publish buffer first (issue #194) so the
            // measured count and the purge see publications buffered by
            // same-process dispatches.
            $this->pool->flush();

            // The native purge does not surface the AMQP message count, so the
            // pending count is measured before purging: this is the number of
            // jobs the purge removes (messages racing the purge are counted
            // but may survive). queue:clear sums the returned counts.
            $purged = $this->pool->size($route['broker'], $queueName);
            $this->pool->clear($route['broker'], $queueName);
        } catch (BackpressureException|ConnectionException $exception) {
            throw $exception;
        } catch (NativeException $exception) {
            throw QueueException::fromNative($exception);
        }

        return $purged;
    }

    public function push($job, $data = '', $queue = null)
    {
        $this->surfaceRetainedPublishError();
        $queueName = $this->queueName($queue);

        return $this->enqueueUsing(
            $job,
            $this->createPayload($job, $queueName, $data),
            $queue,
            null,
            fn (string $payload, ?string $queue): string => $this->publish(
                $payload,
                $queue,
                ['content_type' => self::CONTENT_TYPE_JSON],
            ),
        );
    }

    /**
     * @param  string  $payload
     * @param  string|null  $queue
     * @param  array<string, mixed>  $options
     */
    public function pushRaw($payload, $queue = null, array $options = [])
    {
        $this->surfaceRetainedPublishError();

        return $this->publish($payload, $queue, $options);
    }

    public function later($delay, $job, $data = '', $queue = null)
    {
        $this->surfaceRetainedPublishError();
        $queueName = $this->queueName($queue);

        return $this->enqueueUsing(
            $job,
            $this->createPayload($job, $queueName, $data, $delay),
            $queue,
            $delay,
            fn (string $payload, ?string $queue, mixed $delay): string => $this->publish(
                $payload,
                $queue,
                ['content_type' => self::CONTENT_TYPE_JSON],
                $this->delayMilliseconds($delay),
            ),
        );
    }

    /**
     * Returns the native message ids of the jobs published immediately
     * (after-commit jobs are deferred and reported through the transaction
     * callback), or null when only deferred jobs were given.
     *
     * Immediate jobs publish through `publishBatch` in chunks that respect
     * the native batch bounds ({@see BATCH_MAX_MESSAGES},
     * {@see BATCH_MAX_PAYLOAD_BYTES}) instead of one oversized call the
     * native layer would reject wholesale. Delivery stays at-least-once
     * with partial success: if a chunk fails, earlier publications are not
     * rolled back. A new bulk call normally creates
     * new payload UUIDs; use a durable business key to identify duplicates.
     *
     * @param  array<array-key, \Closure|string|object>|string  $jobs
     * @param  mixed  $data
     * @param  string|null  $queue
     * @return list<string>|null
     */
    public function bulk($jobs, $data = '', $queue = null)
    {
        $this->surfaceRetainedPublishError();
        $jobs = array_values((array) $jobs);
        if ($jobs === []) {
            return [];
        }

        [$afterCommit, $immediate] = $this->partitionJobsByAfterCommit($jobs);
        $messageIds = $immediate === []
            ? []
            : $this->publishBatchChunked($this->prepareBatch($immediate, $data, $queue), $queue);

        if ($afterCommit !== []) {
            // The parent method only exists since Laravel 13; the driver still
            // supports Laravel 12, where this registration is simply absent.
            // @phpstan-ignore function.alreadyNarrowedType (parent method is absent in Laravel 12)
            if (method_exists($this, 'registerRollbackCallbacksForJobsThatDispatchAfterCommit')) {
                foreach ($afterCommit as $job) {
                    $this->registerRollbackCallbacksForJobsThatDispatchAfterCommit($job);
                }
            }

            $messages = $this->prepareBatch($afterCommit, $data, $queue);
            $this->container->make('db.transactions')->addCallback(
                fn (): array => $this->publishBatchChunked($messages, $queue),
            );
        }

        return $messageIds === [] ? null : $messageIds;
    }

    /**
     * @param  list<mixed>  $jobs
     * @return array{list<mixed>, list<mixed>}
     */
    protected function partitionJobsByAfterCommit(array $jobs): array
    {
        // Same typed-property initialization check as drainSettlementErrors:
        // fake-driven tests construct the queue without a container, and the
        // graceful fallback treats every job as immediate.
        if (! isset($this->container) || ! $this->container->bound('db.transactions')) { // @phpstan-ignore-line
            return [[], $jobs];
        }

        $afterCommit = [];
        $immediate = [];
        foreach ($jobs as $job) {
            if ($this->shouldDispatchAfterCommit($job)) {
                $afterCommit[] = $job;
            } else {
                $immediate[] = $job;
            }
        }

        return [$afterCommit, $immediate];
    }

    /**
     * @param  list<mixed>  $jobs
     * @return list<array{job: mixed, delay: mixed, payload: string, native: array<string, mixed>}>
     */
    protected function prepareBatch(array $jobs, mixed $data, mixed $queue): array
    {
        $queueName = $this->queueName($queue);
        $route = $this->route($queueName);

        return array_map(function (mixed $job) use ($data, $queueName, $route): array {
            $delay = $this->jobDelay($job);
            $delayMilliseconds = $delay === null ? null : $this->delayMilliseconds($delay);
            $this->assertDelayPlugin($delayMilliseconds);
            $payload = $this->createPayload($job, $queueName, $data, $delay);

            return [
                'job' => $job,
                'delay' => $delay,
                'payload' => $payload,
                'native' => $this->messages->map(
                    $payload,
                    $route,
                    $queueName,
                    ['content_type' => self::CONTENT_TYPE_JSON],
                    $delayMilliseconds,
                ),
            ];
        }, $jobs);
    }

    /**
     * @param  list<array{job: mixed, delay: mixed, payload: string, native: array<string, mixed>}>  $messages
     * @return list<string>
     */
    protected function publishBatch(array $messages, mixed $queue): array
    {
        $this->surfaceRetainedPublishError();
        foreach ($messages as $message) {
            $this->raiseJobQueueingEvent(
                $queue,
                $message['job'],
                $message['payload'],
                $message['delay'],
            );
        }

        try {
            $messageIds = $this->pool->publishBatch(array_column($messages, 'native'));
        } catch (BackpressureException|ConnectionException $exception) {
            throw $exception;
        } catch (NativeException $exception) {
            throw QueueException::fromNative($exception);
        }

        foreach ($messages as $index => $message) {
            $this->raiseJobQueuedEvent(
                $queue,
                $messageIds[$index] ?? null,
                $message['job'],
                $message['payload'],
                $message['delay'],
            );
        }

        return $messageIds;
    }

    /**
     * Publishes a prepared batch in chunks that respect the native
     * `publishBatch` bounds ({@see BATCH_MAX_MESSAGES},
     * {@see BATCH_MAX_PAYLOAD_BYTES}): the native layer rejects any single
     * call beyond either bound wholesale, before sending anything, so an
     * unchunked bulk past 256 messages or 1 MiB of payload would publish
     * nothing at all.
     *
     * Each chunk is a regular `publishBatch` (the Horizon subclass keeps
     * firing its batch events per chunk), and settlement errors drain after
     * every chunk so a pipelined publish failure surfaces with its chunk
     * instead of deferring past the whole bulk. A chunk failure does not
     * roll back earlier publications. A new bulk
     * call normally creates new payload UUIDs; identify logical retries with a
     * durable business key rather than relying on the generated message_id.
     *
     * @param  list<array{job: mixed, delay: mixed, payload: string, native: array<string, mixed>}>  $messages
     * @return list<string>
     */
    protected function publishBatchChunked(array $messages, mixed $queue): array
    {
        $messageIds = [];
        foreach ($this->chunkBatchWithinNativeBounds($messages) as $chunk) {
            foreach ($this->publishBatch($chunk, $queue) as $messageId) {
                $messageIds[] = $messageId;
            }
            $this->drainSettlementErrors();
        }

        return $messageIds;
    }

    /**
     * Splits a prepared batch into chunks within the native publishBatch
     * bounds: at most {@see BATCH_MAX_MESSAGES} messages carrying at most
     * {@see BATCH_MAX_PAYLOAD_BYTES} cumulative payload bytes each. Payload
     * size is measured on the native message payload — the exact bytes the
     * native conversion budget accumulates. A single payload beyond the
     * payload bound cannot be split: it forms its own chunk and fails in the
     * native per-message conversion with the limit named in the error.
     *
     * @param  list<array{job: mixed, delay: mixed, payload: string, native: array<string, mixed>}>  $messages
     * @return list<list<array{job: mixed, delay: mixed, payload: string, native: array<string, mixed>}>>
     */
    private function chunkBatchWithinNativeBounds(array $messages): array
    {
        $chunks = [];
        $chunk = [];
        $chunkPayloadBytes = 0;

        foreach ($messages as $message) {
            $payloadBytes = strlen((string) $message['native']['payload']);
            if ($chunk !== []
                && (count($chunk) >= self::BATCH_MAX_MESSAGES
                    || $chunkPayloadBytes + $payloadBytes > self::BATCH_MAX_PAYLOAD_BYTES)) {
                $chunks[] = $chunk;
                $chunk = [];
                $chunkPayloadBytes = 0;
            }

            $chunk[] = $message;
            $chunkPayloadBytes += $payloadBytes;
        }

        if ($chunk !== []) {
            $chunks[] = $chunk;
        }

        return $chunks;
    }

    private function jobDelay(mixed $job): mixed
    {
        if (! is_object($job)) {
            return null;
        }

        if (class_exists(Delay::class)) {
            return $this->getAttributeValue($job, Delay::class, 'delay');
        }

        return $job->delay ?? null;
    }

    /**
     * Drains async publish errors recorded by the native pipelined flush,
     * then async settlement errors from all cached consumers.
     *
     * Publish outcomes surface at the next operation (same pattern as
     * settlement errors after a pop): connection-level failures
     * (`Transport`) throw {@see ConnectionException}; every other kind —
     * returned as unroutable, nack, timeout, backpressure, including
     * `Closed`, which `client_exception` maps to the base native exception —
     * throws {@see QueueException}, mirroring how a synchronous publish
     * failure surfaces.
     *
     * Consumer settlement errors resolve differently: the first
     * connection-level kind (`StaleGeneration`, `Transport`) throws
     * {@see ConnectionException} carrying the drained message and ends the
     * sweep — the link or the connection generation is gone, and the broker
     * redelivers. A `MaxAttempts` or `InvalidDelay` settlement is terminal
     * poison policy (attempts above the cap, or a release delay the compiled
     * delay strategy refuses): with no dead-letter exchange it is an
     * explicit, documented loss, so it is logged at error level with the
     * core's error context. Every other kind is logged at warning level and
     * swept past.
     */
    public function drainSettlementErrors(): void
    {
        if ($this->drainingSettlementErrors) {
            return;
        }

        $this->drainingSettlementErrors = true;
        try {
            $this->drainPublishErrors();
            $this->surfaceRetainedSettlementErrors();
            foreach ($this->consumers as $consumer) {
                // Only drain another bounded native queue after the previous one
                // is fully accounted for. An exception leaves its remainder here.
                $this->pendingSettlementErrors = $consumer->drainErrors();
                $this->surfaceRetainedSettlementErrors();
            }
        } finally {
            $this->drainingSettlementErrors = false;
        }
    }

    private function surfaceRetainedSettlementErrors(): void
    {
        while ($this->pendingSettlementErrors !== []) {
            $error = array_shift($this->pendingSettlementErrors);
            if (in_array($error['error_kind'], ['StaleGeneration', 'Transport'], true)) {
                ConnectionException::throw($error['message']);
            }
            if (isset($this->container)) { // @phpstan-ignore-line
                $this->logSettlementErrorAtTeardown($error);
            } else {
                $this->fallbackSettlementLog($error);
            }
        }
    }

    /** @param array{delivery_tag: int, subscription: string, error_kind: string, message: string, settlement_status?: string} $error */
    private function logSettlementError(array $error): void
    {
        if (in_array($error['error_kind'], ['MaxAttempts', 'InvalidDelay'], true)) {
            $message = ($error['settlement_status'] ?? null) === 'pending'
                ? 'rabbit-rs: poison settlement pending'
                : 'rabbit-rs: poison delivery settled';
            $this->container->make('log')->error($message, $error);

            return;
        }
        $this->container->make('log')->warning('rabbit-rs settlement error', $error);
    }

    /** @param array{delivery_tag: int, subscription: string, error_kind: string, message: string} $error */
    private function fallbackSettlementLog(array $error): void
    {
        error_log('rabbit-rs: settlement error could not be logged through Laravel: '.json_encode($error, JSON_INVALID_UTF8_SUBSTITUTE | JSON_PARTIAL_OUTPUT_ON_ERROR));
    }

    /** @param array{delivery_tag: int, subscription: string, error_kind: string, message: string} $error */
    private function logSettlementErrorAtTeardown(array $error): void
    {
        try {
            $this->logSettlementError($error);
        } catch (\Throwable) {
            $this->fallbackSettlementLog($error);
        }
    }

    /**
     * Surfaces one drained pipelined publish failure per call and retains
     * the rest for subsequent calls. Connection-level failures (`Transport`) throw
     * {@see ConnectionException}; everything else — including `Closed`,
     * which `client_exception` maps to the base native exception — throws
     * {@see QueueException}.
     */
    private function drainPublishErrors(): void
    {
        if ($this->pendingPublishErrors === []) {
            $this->pendingPublishErrors = $this->pool->drainErrors();
        }
        $this->surfaceRetainedPublishError();
    }

    private function surfaceRetainedPublishError(): void
    {
        if ($this->pendingPublishErrors === []) {
            return;
        }

        $error = array_shift($this->pendingPublishErrors);
        $message = $error['message'];
        if ($error['message_id'] !== '') {
            $message = 'message '.$error['message_id'].': '.$message;
        }
        if ($error['kind'] === 'Transport') {
            ConnectionException::throw($message);
        }
        // Older supported versions of the extension do not expose this factory.
        if ($error['kind'] === 'Backpressure' && method_exists(BackpressureException::class, 'throw')) { // @phpstan-ignore function.alreadyNarrowedType
            BackpressureException::throw($message);
        }

        throw new QueueException($message);
    }

    /**
     * @param  string|null  $queue
     * @param  int  $index
     */
    public function pop($queue = null, $index = 0)
    {
        $probe = $this->probeTurn();
        $this->drainSettlementErrors();

        $queueName = $queue === null ? $this->defaultQueue : $this->queueName($queue);
        $profile = $this->workerProfiles->profileForQueue($queueName);
        if ($profile !== null) {
            // A profile covering several queues round-robins them all, so a
            // pop addressed to one queue must not draw from the others:
            // resolve a dedicated single-queue implicit profile instead.
            // The implicit profile is built with subscription defaults (not
            // the compiled subscription's custom prefetch), matching the
            // core's synthesized profiles. The compiled profile remains for
            // topology, doctor, and publishing.
            if ($this->workerProfiles->isShared($profile)) {
                $profile = $this->workerProfiles->registerAutoProfile($queueName);
            }
        } else {
            // No profile subscribes to the queue name itself. The name may
            // still double as a worker profile — pop(null) targets the
            // default queue's profile, an explicit pop may address the
            // profile by name. Anything else would reach the native pool and
            // die with its opaque `unknown worker profile` error, so it fails
            // here with the actionable message instead (same message as the
            // rejected explicit pop, mirrored for the pop(null) fallback).
            if (! $this->workerProfiles->hasProfile($queueName)) {
                throw new InvalidArgumentException(
                    "No worker profile subscribes to queue '{$queueName}': declare it in "
                    .'queue.connections.<name> (queue key or subscriptions).',
                );
            }
            $profile = $queueName;
        }
        try {
            $consumer = $this->consumers[$profile] ??= $this->pool->consumer($profile);
            $delivery = $consumer->next($this->blockForMilliseconds);
        } catch (ConnectionException $exception) {
            // Connection-level consumer errors (SourceReplaced, StaleGeneration,
            // Transport) mean the handle is retired or stale: evict it so the
            // next pop re-fetches a fresh consumer from the pool instead of
            // replaying the retired handle's one-shot error forever.
            unset($this->consumers[$profile]);
            throw $exception;
        } catch (NativeException $exception) {
            // Closed surfaces as the base native exception: the handle is
            // terminal, the next pop must re-fetch. Instead of throwing per
            // pop — Laravel's pop loop then floods the log with one ERROR per
            // child per second during a recovery suspension (#309) — evict and
            // retry inline within a bounded budget first.
            unset($this->consumers[$profile]);
            if (! $this->isClosedSetError($exception)) {
                throw QueueException::fromNative($exception);
            }

            $delivery = $this->refetchAfterClosed($profile, $exception);
        }
        $probe?->markRunning();
        if ($delivery === null) {
            return null;
        }
        $metadata = $delivery->metadata();
        $queueName = $this->workerProfiles->queue($profile, $metadata['subscription']);

        // Only job-construction failures (unmarshable payload, missing
        // message id) are settled here; routing errors above must keep
        // surfacing to the caller.
        try {
            return $this->marshalJob($delivery, $queueName);
        } catch (InvalidArgumentException $exception) {
            // A delivery that cannot be marshalled into a job would otherwise
            // be redelivered forever with the prefetch slot burned. Settle it
            // terminally per the documented poison policy instead of leaving
            // it pending.
            $this->settleUnmarshable($delivery, $metadata, $exception);

            return null;
        }
    }

    private function isClosedSetError(NativeException $exception): bool
    {
        return str_contains($exception->getMessage(), self::CLOSED_SET_MESSAGE);
    }

    /**
     * Bounded inline re-fetch after a closed-set pop (#309): the fresh
     * handle rides out the recovery suspension when it is shorter than the
     * budget, so the episode costs zero throws. Every failed attempt evicts
     * the handle it was given; a non-closed error keeps its terminal
     * semantics; exhausting the budget rethrows the original exception.
     */
    private function refetchAfterClosed(string $profile, NativeException $original): ?Delivery
    {
        for ($attempt = 0; $attempt < self::CLOSED_REFETCH_ATTEMPTS; $attempt++) {
            usleep(self::CLOSED_REFETCH_BACKOFF_MICROSECONDS * (2 ** $attempt));
            try {
                $consumer = $this->consumers[$profile] ??= $this->pool->consumer($profile);

                return $consumer->next($this->blockForMilliseconds);
            } catch (ConnectionException $exception) {
                unset($this->consumers[$profile]);
                throw $exception;
            } catch (NativeException $exception) {
                unset($this->consumers[$profile]);
                if (! $this->isClosedSetError($exception)) {
                    throw QueueException::fromNative($exception);
                }
            }
        }

        throw QueueException::fromNative($original);
    }

    /**
     * Settles an unmarshable delivery terminally: rejected with
     * requeue=false toward the dead-letter exchange when one is configured,
     * otherwise explicitly acknowledged. The action is logged loudly on the
     * Log facade in both cases.
     *
     * @param  array<string, mixed>  $metadata
     */
    private function settleUnmarshable(
        Delivery $delivery,
        array $metadata,
        InvalidArgumentException $exception,
    ): void {
        if ($this->hasDeadLetter) {
            $delivery->reject(false);
            $action = 'rejected with requeue=false toward the dead-letter exchange';
        } else {
            $delivery->ack();
            $action = 'acknowledged and dropped (no dead-letter exchange configured)';
        }

        // Same typed-property initialization check as drainSettlementErrors:
        // unit tests construct the queue without a container.
        if (isset($this->container)) { // @phpstan-ignore-line
            $this->container->make('log')->error('rabbit-rs: poison delivery settled', [
                'message_id' => $metadata['message_id'] ?? null,
                'attempts' => $metadata['attempts'] ?? null,
                'reason' => $exception->getMessage(),
                'action' => $action,
            ]);
        }
    }

    /**
     * Resolves the process-wide probe statefile writer; null when the
     * runtime cannot provide one (no container, or the singleton not bound
     * outside the service provider).
     */
    private function probeStatefile(): ?ProbeStatefile
    {
        // Same typed-property initialization check as drainSettlementErrors:
        // unit tests construct the queue without a container.
        if (! isset($this->container) || ! $this->container->bound(ProbeStatefile::class)) { // @phpstan-ignore-line
            return null;
        }

        return $this->container->make(ProbeStatefile::class);
    }

    /**
     * Refreshes the worker probe statefile at the start of each consume-loop
     * turn (throttled to the heartbeat window): the pool stats fetch happens
     * only when a write is due. A pending pipelined publish failure surfaced
     * by stats() propagates like any other pool operation in pop().
     */
    private function probeTurn(): ?ProbeStatefile
    {
        $probe = $this->probeStatefile();
        if ($probe === null || ! $probe->due()) {
            return $probe;
        }

        $stats = $this->pool->stats();
        $probe->heartbeat(
            $stats['deliveries_total'],
            $stats['acks_total'],
            $stats['rejects_total'],
        );

        return $probe;
    }

    /**
     * Process-local native pool metrics for observability: delivery/ack/reject
     * totals plus the publish-outcome counters — returns_total (mandatory
     * publications returned as unroutable) and dropped_publications_total
     * (publications dropped on a closed client, never handed off, never
     * returned). These are per-process; a short-lived process takes them to
     * the grave, so drain them before exit when they matter.
     *
     * @return array<string, int|string|bool>
     *                                        Counter keys: deliveries_total, acks_total, rejects_total, returns_total,
     *                                        dropped_publications_total, dropped_error_records_total. Pool identity
     *                                        keys: handle (string), pid (int), closed (bool).
     */
    public function stats(): array
    {
        $this->surfaceRetainedPublishError();

        return $this->pool->stats();
    }

    /**
     * Closes all cached consumers and clears the cache.
     *
     * Each consumer's undrained settlement error records are surfaced first
     * (see logPendingSettlementErrors): close would otherwise take them to
     * the grave, the same silent loss the publish side guards against in
     * logPendingPublishErrors.
     *
     * This prevents AMQP channel leaks in long-lived processes (Octane,
     * daemons) where consumers would otherwise accumulate across requests
     * or worker lifecycles without ever being closed.
     */
    public function closeConsumers(): void
    {
        if (isset($this->container)) { // @phpstan-ignore-line
            while ($this->pendingSettlementErrors !== []) {
                $error = array_shift($this->pendingSettlementErrors);
                $this->logSettlementErrorAtTeardown($error);
            }
        }
        foreach ($this->consumers as $consumer) {
            $this->logPendingSettlementErrors($consumer);
            try {
                $consumer->close();
            } catch (NativeException) {
                // Best-effort: a closed or stale consumer is already cleaned up.
            }
            $this->logPendingSettlementErrors($consumer);
        }
        $this->consumers = [];
    }

    public function __destruct()
    {
        $this->logPendingPublishErrors();
        $this->closeConsumers();
    }

    /**
     * Last-resort net at process teardown: pipelined publish outcomes surface
     * at the next operation, and a process whose final publish was returned
     * as unroutable (or otherwise failed) without a follow-up operation would
     * otherwise take the record to the grave — a lone safe-mode dispatch in a
     * CLI one-shot or an FPM request that never touches the queue again was
     * lost silently (probe F of the 0.2.2 safety-mode matrix). Destructors
     * cannot propagate exceptions, so each unsurfaced record is logged at
     * error level with its native context instead of being thrown.
     */
    private function logPendingPublishErrors(): void
    {
        // Same typed-property initialization check as drainSettlementErrors:
        // unit tests construct the queue without a container.
        if (! isset($this->container)) { // @phpstan-ignore-line
            return;
        }

        try {
            foreach ($this->pendingPublishErrors as $error) {
                $this->logPublishErrorAtTeardown($error);
            }
            $this->pendingPublishErrors = [];
            $errors = $this->pool->drainErrors();
            foreach ($errors as $error) {
                $this->logPublishErrorAtTeardown($error);
            }
        } catch (\Throwable) {
            // Best-effort: the pool may already be closed or the container
            // partially torn down. The record is lost either way — surfacing
            // it must never fail the process teardown.
        }
    }

    /** @param array{kind: string, message_id: string, message: string} $error */
    private function logPublishErrorAtTeardown(array $error): void
    {
        try {
            $this->container->make('log')->error(
                'rabbit-rs: publication outcome never surfaced before process teardown',
                $error,
            );
        } catch (\Throwable) {
            error_log('rabbit-rs: publication outcome could not be logged through Laravel: '.json_encode($error, JSON_INVALID_UTF8_SUBSTITUTE | JSON_PARTIAL_OUTPUT_ON_ERROR));
        }
    }

    /**
     * Last-resort net at consumer teardown, mirroring
     * {@see logPendingPublishErrors} on the publish side: settlement errors
     * surface at the next operation ({@see drainSettlementErrors}), and a
     * consumer closed before that next operation — process shutdown, Octane
     * request teardown — would take its undrained records to the grave.
     * Teardown cannot propagate exceptions, so each record is logged with
     * the native context instead of being thrown, at the same level and
     * message the drain path uses.
     */
    private function logPendingSettlementErrors(Consumer $consumer): void
    {
        // Same typed-property initialization check as drainSettlementErrors:
        // unit tests construct the queue without a container.
        if (! isset($this->container)) { // @phpstan-ignore-line
            return;
        }

        try {
            foreach ($consumer->drainErrors() as $error) {
                $this->logSettlementErrorAtTeardown($error);
            }
        } catch (\Throwable) {
            // Best-effort: the consumer may already be closed or the container
            // partially torn down. The record is lost either way — surfacing
            // it must never fail the close path.
        }
    }

    /**
     * @param  string|null  $queue
     */
    public function marshalJob(Delivery $delivery, $queue = null): RabbitMqJob
    {
        return new RabbitMqJob(
            $this->container,
            $delivery,
            $this->connectionName,
            $this->queueName($queue),
        );
    }

    /**
     * @param  array<string, mixed>  $options
     */
    protected function publish(
        string $payload,
        ?string $queue,
        array $options,
        ?int $delayMilliseconds = null,
    ): string {
        $this->surfaceRetainedPublishError();
        $this->assertDelayPlugin($delayMilliseconds);

        $queueName = $this->queueName($queue);
        $message = $this->messages->map(
            $payload,
            $this->route($queueName),
            $queueName,
            $options,
            $delayMilliseconds,
        );

        // BackpressureException and ConnectionException propagate untouched:
        // the pool surface throws them directly and no translation applies.
        try {
            return $this->pool->publish($message);
        } catch (BackpressureException|ConnectionException $exception) {
            // Shield: these dedicated types extend the native base, so the
            // broader translation catch below would wrap them.
            throw $exception;
        } catch (NativeException $exception) {
            throw QueueException::fromNative($exception);
        }
    }

    protected function queueName(mixed $queue): string
    {
        $queue ??= $this->defaultQueue;
        if (! is_string($queue) || $queue === '') {
            throw new InvalidArgumentException('queue must be a non-empty string');
        }

        return $queue;
    }

    /**
     * @return array{broker: string, exchange: string, routing_key: string}
     */
    private function route(string $queue): array
    {
        $route = $this->routes[$queue] ?? $this->routes['default'] ?? null;
        if ($route === null) {
            throw new InvalidArgumentException("routes.{$queue} is not configured and no default route exists");
        }

        /** @var array{broker: string, exchange: string, routing_key: string} $route */
        return $route;
    }

    protected function delayMilliseconds(mixed $delay): ?int
    {
        $seconds = max(0, $this->secondsUntil($delay));
        if ($seconds === 0) {
            return null;
        }

        if ($seconds > intdiv(PHP_INT_MAX, 1000)) {
            throw new InvalidArgumentException('delay exceeds the supported millisecond range');
        }

        return $seconds * 1000;
    }

    /**
     * Plugin mode loses every deferred message when the broker lacks the
     * delayed-message plugin, so a delayed publish refuses loudly instead.
     * The other modes never reach the guard: auto resolved its mode against
     * the broker at connection compile time (degrading to ttl without the
     * plugin), and ttl routes through bucket queues without the plugin.
     * An undelayed publish takes neither strategy.
     */
    private function assertDelayPlugin(?int $delayMilliseconds): void
    {
        if ($delayMilliseconds === null || $this->delayMode !== 'plugin') {
            return;
        }

        DelayPluginGuard::assertPluginEnabled((string) $this->connectionName);
    }
}
