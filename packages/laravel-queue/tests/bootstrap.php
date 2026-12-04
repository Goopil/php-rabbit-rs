<?php

declare(strict_types=1);

namespace {
    require_once dirname(__DIR__).'/vendor/autoload.php';
}

namespace Laravel\Octane {
    if (! class_exists(Octane::class, false)) {
        final class Octane {}
    }
}

namespace Laravel\Octane\Events {
    if (! class_exists(WorkerReload::class, false)) {
        final class WorkerReload {}
    }

    if (! class_exists(WorkerStopping::class, false)) {
        final class WorkerStopping {}
    }
}

namespace Laravel\Horizon {
    if (! class_exists(JobPayload::class, false)) {
        class JobPayload
        {
            public string $value;

            public array $decoded;

            public function __construct(string $value)
            {
                $this->value = $value;
                $this->decoded = json_decode($value, true) ?: [];
            }

            public function prepare(mixed $_ = null): self
            {
                $this->decoded['type'] = 'job';
                $this->decoded['tags'] = $this->decoded['tags'] ?? [];
                $this->decoded['silenced'] = false;
                $this->decoded['pushedAt'] = '1234567890.1234';
                $this->value = json_encode($this->decoded);

                return $this;
            }

            public function id(): string
            {
                return $this->decoded['uuid'] ?? $this->decoded['id'] ?? '';
            }
        }
    }
}

namespace Laravel\Horizon\Events {
    use Laravel\Horizon\JobPayload;

    if (! class_exists(RedisEvent::class, false)) {
        class RedisEvent
        {
            public ?string $connectionName = null;

            public ?string $queue = null;

            public JobPayload $payload;

            public function __construct(string $payload)
            {
                $this->payload = new JobPayload($payload);
            }

            public function connection(string $connectionName): self
            {
                $this->connectionName = $connectionName;

                return $this;
            }

            public function queue(string $queue): self
            {
                $this->queue = $queue;

                return $this;
            }
        }
    }

    if (! class_exists(JobPending::class, false)) {
        class JobPending extends RedisEvent {}
    }

    if (! class_exists(JobPushed::class, false)) {
        class JobPushed extends RedisEvent {}
    }

    if (! class_exists(JobReserved::class, false)) {
        class JobReserved extends RedisEvent {}
    }

    if (! class_exists(JobDeleted::class, false)) {
        class JobDeleted extends RedisEvent
        {
            public mixed $job;

            public function __construct(mixed $job, string $payload)
            {
                parent::__construct($payload);
                $this->job = $job;
            }
        }
    }

    if (! class_exists(JobFailed::class, false)) {
        class JobFailed extends RedisEvent
        {
            public mixed $exception;

            public mixed $job;

            public function __construct(mixed $exception, mixed $job, string $payload)
            {
                parent::__construct($payload);
                $this->exception = $exception;
                $this->job = $job;
            }
        }
    }
}

namespace Goopil\RabbitRs {
    if (! class_exists(Pool::class, false)) {
        class Exception extends \Exception {}

        final class BackpressureException extends Exception
        {
            public static function throw(string $message): never
            {
                throw new self($message);
            }
        }

        final class ConnectionException extends Exception
        {
            /** Mirrors the native factory: native messages are set only at throw time. */
            public static function throw(string $message): never
            {
                throw new self($message);
            }
        }

        final class Delivery
        {
            public int $ackCalls = 0;

            /** @var list<int> */
            public array $releaseDelays = [];

            /** @var list<bool> */
            public array $rejectRequeues = [];

            private bool $settled = false;

            private ?\Throwable $nextAckException = null;

            private ?\Closure $ackCallback = null;

            /**
             * Mirrors the native metadata() contract: every delivery carries
             * message_id, subscription, attempts, state, and headers (the
             * core synthesizes message_id as "generation:channel:tag" when
             * the AMQP property is absent).
             *
             * @param  array{message_id: string, correlation_id?: string, subscription: string, attempts: int, state: string, headers: array<string, mixed>}  $metadata
             */
            public function __construct(
                private readonly string $body,
                private array $metadata,
            ) {}

            public function payload(): string
            {
                return $this->body;
            }

            /**
             * @return array{message_id: string, correlation_id?: string, subscription: string, attempts: int, state: string, headers: array<string, mixed>}
             */
            public function metadata(): array
            {
                return $this->metadata;
            }

            public function onAck(\Closure $callback): void
            {
                $this->ackCallback = $callback;
            }

            public function throwOnNextAck(\Throwable $exception): void
            {
                $this->nextAckException = $exception;
            }

            public function ack(): void
            {
                $this->assertPending();
                $this->ackCalls++;

                if ($this->ackCallback !== null) {
                    ($this->ackCallback)();
                }

                if ($this->nextAckException !== null) {
                    $exception = $this->nextAckException;
                    $this->nextAckException = null;

                    throw $exception;
                }

                $this->settled = true;
                $this->metadata['state'] = 'acked';
            }

            public function release(int $delayMs = 0): void
            {
                $this->assertPending();
                $this->releaseDelays[] = $delayMs;
                $this->settled = true;
                $this->metadata['state'] = $delayMs === 0 ? 'rejected' : 'acked';
            }

            public function reject(bool $requeue = false): void
            {
                $this->assertPending();
                $this->rejectRequeues[] = $requeue;
                $this->settled = true;
                $this->metadata['state'] = 'rejected';
            }

            private function assertPending(): void
            {
                if ($this->settled) {
                    throw new Exception('delivery is already settled');
                }
            }
        }

        final class Consumer
        {
            /** @var list<int> */
            public array $timeouts = [];

            public int $closeCalls = 0;

            public bool $rejectDrainAfterClose = false;

            /** @var list<Delivery> */
            private array $deliveries = [];

            /** @var list<array{delivery_tag: int, subscription: string, error_kind: string, message: string}> */
            private array $errors = [];

            private ?\Throwable $nextException = null;

            private bool $closed = false;

            private ?\Closure $closeCallback = null;

            public function onClose(\Closure $callback): void
            {
                $this->closeCallback = $callback;
            }

            public function push(Delivery $delivery): void
            {
                $this->deliveries[] = $delivery;
            }

            /**
             * Mirrors the native drainErrors() record shape: exactly
             * delivery_tag, subscription, error_kind, and message.
             *
             * @param  array{delivery_tag: int, subscription: string, error_kind: string, message: string}  $error
             */
            public function pushError(array $error): void
            {
                $this->errors[] = $error;
            }

            /**
             * @return list<array{delivery_tag: int, subscription: string, error_kind: string, message: string}>
             */
            public function drainErrors(): array
            {
                if ($this->closed && $this->rejectDrainAfterClose) {
                    throw new Exception('consumer is closed');
                }
                $errors = $this->errors;
                $this->errors = [];

                return $errors;
            }

            public function throwOnNext(\Throwable $exception): void
            {
                $this->nextException = $exception;
            }

            /** Arms a persistent next() failure (one-shot for throwOnNext). */
            public function throwOnEveryNext(\Throwable $exception): void
            {
                $this->nextException = $exception;
                $this->everyNextException = $exception;
            }

            public ?\Throwable $everyNextException = null;

            public function next(int $timeoutMs): ?Delivery
            {
                if ($this->closed) {
                    throw new Exception('consumer is closed');
                }
                if ($timeoutMs < 0) {
                    throw new Exception('timeoutMs must be a non-negative integer');
                }

                $this->timeouts[] = $timeoutMs;
                if ($this->everyNextException !== null) {
                    throw $this->everyNextException;
                }
                if ($this->nextException !== null) {
                    $exception = $this->nextException;
                    $this->nextException = null;

                    throw $exception;
                }

                return array_shift($this->deliveries);
            }

            public function close(): void
            {
                $this->closeCalls++;
                if ($this->closeCallback !== null) {
                    ($this->closeCallback)();
                }
                $this->closed = true;
            }
        }

        final class Pool
        {
            /** @var list<array<string, mixed>> */
            public array $published = [];

            /** @var list<list<array<string, mixed>>> */
            public array $publishedBatches = [];

            /** @var list<string> */
            public array $consumerProfiles = [];

            /** @var list<array{broker: string, queue: string}> */
            public array $sizeCalls = [];

            /** @var list<array{broker: string, queue: string}> */
            public array $clearCalls = [];

            /** @var array<string, int> */
            public array $sizeResults = [];

            /**
             * Per-key overrides merged over the full contract-shaped stats()
             * snapshot (mirrors Pool::stats()); null returns the default.
             *
             * @var array<string, int|bool|string>|null
             */
            public ?array $statsResult = null;

            public int $statsCalls = 0;

            public int $closeCalls = 0;

            public int $flushCalls = 0;

            /** @var list<string> */
            public array $callOrder = [];

            private bool $closed = false;

            private ?\Throwable $nextPublishException = null;

            private ?\Throwable $nextDrainException = null;

            private ?\Throwable $nextSizeException = null;

            private ?\Throwable $nextClearException = null;

            private ?\Throwable $nextCloseException = null;

            /** @var array<string, Consumer> */
            private array $consumers = [];

            /** @var list<\Closure(string, string, int): void> */
            public array $connectionStateCallbacks = [];

            /** @var list<\Closure(string, int, int): void> */
            public array $backpressureCallbacks = [];

            /** @var list<array{kind: string, message_id: string, message: string}> */
            private array $publishErrors = [];

            /** @var list<array{kind: string, message_id: string, message: string}> */
            public array $closePublishErrors = [];

            public int $droppedPublishErrors = 0;

            public int $droppedSettlementErrors = 0;

            public int $closeDroppedPublishErrors = 0;

            public int $closeDroppedSettlementErrors = 0;

            /**
             * @param  array<string, mixed>  $config
             */
            public function __construct(public readonly array $config = []) {}

            public function throwOnNextPublish(\Throwable $exception): void
            {
                $this->nextPublishException = $exception;
            }

            public function throwOnNextDrainErrors(\Throwable $exception): void
            {
                $this->nextDrainException = $exception;
            }

            public function throwOnNextSize(\Throwable $exception): void
            {
                $this->nextSizeException = $exception;
            }

            public function throwOnNextClear(\Throwable $exception): void
            {
                $this->nextClearException = $exception;
            }

            public function throwOnNextClose(\Throwable $exception): void
            {
                $this->nextCloseException = $exception;
            }

            /**
             * Simulates an async publish outcome surfaced by the native
             * pipelined flush (see Pool::drainErrors()).
             *
             * @param  array{kind: string, message_id: string, message: string}  $error
             */
            public function pushPublishError(array $error): void
            {
                $this->publishErrors[] = $error;
            }

            /**
             * @return list<array{kind: string, message_id: string, message: string}>
             */
            public function drainErrors(): array
            {
                if ($this->nextDrainException !== null) {
                    $exception = $this->nextDrainException;
                    $this->nextDrainException = null;

                    throw $exception;
                }

                $errors = $this->publishErrors;
                $this->publishErrors = [];

                return $errors;
            }

            public function droppedErrorRecordsTotal(): int
            {
                return $this->droppedPublishErrors;
            }

            public function droppedSettlementErrorsTotal(): int
            {
                return $this->droppedSettlementErrors;
            }

            /**
             * @param  array<string, mixed>  $message
             */
            public function publish(array $message): string
            {
                $this->callOrder[] = 'publish';
                $this->published[] = $message;
                $this->throwPendingException();

                return $message['message_id'];
            }

            /**
             * @param  list<array<string, mixed>>  $messages
             * @return list<string>
             */
            public function publishBatch(array $messages): array
            {
                $this->callOrder[] = 'publishBatch';
                $this->publishedBatches[] = $messages;
                $this->throwPendingException();

                return array_column($messages, 'message_id');
            }

            public function flush(): void
            {
                $this->callOrder[] = 'flush';
                $this->flushCalls++;
            }

            public function pushDelivery(string $profile, Delivery $delivery): void
            {
                $this->configuredConsumer($profile)->push($delivery);
            }

            public function consumer(string $profile): Consumer
            {
                $this->consumerProfiles[] = $profile;

                return $this->configuredConsumer($profile);
            }

            public function consumerFor(string $profile): Consumer
            {
                return $this->configuredConsumer($profile);
            }

            public function size(string $broker, string $queue): int
            {
                $this->callOrder[] = 'size';
                $this->sizeCalls[] = ['broker' => $broker, 'queue' => $queue];

                if ($this->nextSizeException !== null) {
                    $exception = $this->nextSizeException;
                    $this->nextSizeException = null;

                    throw $exception;
                }

                $key = "{$broker}:{$queue}";

                return $this->sizeResults[$key] ?? 0;
            }

            public function clear(string $broker, string $queue): void
            {
                $this->callOrder[] = 'clear';
                $this->clearCalls[] = ['broker' => $broker, 'queue' => $queue];

                if ($this->nextClearException !== null) {
                    $exception = $this->nextClearException;
                    $this->nextClearException = null;

                    throw $exception;
                }
            }

            /**
             * Registers a PHP callback invoked when the connection state changes.
             *
             * Mirrors the native extension: callbacks accumulate; all of them
             * fire on each event (audit F-17).
             *
             * @param  \Closure(string, string, int): void  $callback
             */
            public function onConnectionState(\Closure $callback): void
            {
                $this->connectionStateCallbacks[] = $callback;
            }

            /**
             * Registers a PHP callback invoked when backpressure is detected.
             *
             * Mirrors the native extension: callbacks accumulate; all of them
             * fire on each event (audit F-17).
             *
             * @param  \Closure(string, int, int): void  $callback
             */
            public function onBackpressure(\Closure $callback): void
            {
                $this->backpressureCallbacks[] = $callback;
            }

            /**
             * Removes every registered event callback, returning how many
             * were removed (connection-state and backpressure combined).
             */
            public function clearEventCallbacks(): int
            {
                $removed = count($this->connectionStateCallbacks)
                    + count($this->backpressureCallbacks);
                $this->connectionStateCallbacks = [];
                $this->backpressureCallbacks = [];

                return $removed;
            }

            /**
             * Simulates a connection state change and invokes every registered callback.
             */
            public function simulateConnectionState(string $broker, string $state, int $generation): void
            {
                foreach ($this->connectionStateCallbacks as $callback) {
                    ($callback)($broker, $state, $generation);
                }
            }

            /**
             * Simulates a backpressure event and invokes every registered callback.
             */
            public function simulateBackpressure(string $broker, int $inFlight, int $capacity): void
            {
                foreach ($this->backpressureCallbacks as $callback) {
                    ($callback)($broker, $inFlight, $capacity);
                }
            }

            /**
             * Mirrors the native Pool::stats() contract shape, key order
             * included; $statsResult overrides individual counters.
             *
             * @return array{closed: bool, pid: int, handle: string,
             *   publishes_total: int, confirmations_total: int, returns_total: int,
             *   backpressure_total: int, publication_retries_total: int,
             *   connection_blocked: int, connection_blocked_total: int,
             *   reconnects_total: int, deliveries_total: int, duplicates_total: int,
             *   acks_total: int, rejects_total: int, dropped_publications_total: int,
             *   dropped_error_records_total: int, publish_buffered: int,
             *   publish_buffered_bytes: int, confirmation_latency_p50: int,
             *   confirmation_latency_p95: int, confirmation_latency_p99: int,
             *   settlement_latency_p50: int, settlement_latency_p95: int,
             *   settlement_latency_p99: int}
             */
            public function stats(): array
            {
                $this->statsCalls++;

                $stats = [
                    'closed' => $this->closed,
                    'pid' => 12345,
                    'handle' => 'conn:019f8f1a',
                    'publishes_total' => 100,
                    'confirmations_total' => 98,
                    'returns_total' => 2,
                    'backpressure_total' => 0,
                    'publication_retries_total' => 0,
                    'connection_blocked' => 0,
                    'connection_blocked_total' => 0,
                    'reconnects_total' => 1,
                    'deliveries_total' => 50,
                    'duplicates_total' => 0,
                    'acks_total' => 48,
                    'rejects_total' => 2,
                    'dropped_publications_total' => 0,
                    'dropped_error_records_total' => 0,
                    'publish_buffered' => 0,
                    'publish_buffered_bytes' => 0,
                    'confirmation_latency_p50' => 12,
                    'confirmation_latency_p95' => 45,
                    'confirmation_latency_p99' => 120,
                    'settlement_latency_p50' => 8,
                    'settlement_latency_p95' => 30,
                    'settlement_latency_p99' => 85,
                ];

                return $this->statsResult === null ? $stats : [...$stats, ...$this->statsResult];
            }

            public function close(): void
            {
                $this->closeCalls++;
                $this->closed = true;
                array_push($this->publishErrors, ...$this->closePublishErrors);
                $this->closePublishErrors = [];
                $this->droppedPublishErrors += $this->closeDroppedPublishErrors;
                $this->droppedSettlementErrors += $this->closeDroppedSettlementErrors;

                if ($this->nextCloseException !== null) {
                    $exception = $this->nextCloseException;
                    $this->nextCloseException = null;

                    throw $exception;
                }
            }

            private function throwPendingException(): void
            {
                if ($this->nextPublishException === null) {
                    return;
                }

                $exception = $this->nextPublishException;
                $this->nextPublishException = null;

                throw $exception;
            }

            private function configuredConsumer(string $profile): Consumer
            {
                foreach ($this->config['workers'] ?? [] as $worker) {
                    if (($worker['name'] ?? null) === $profile) {
                        if (! isset($this->consumers[$profile]) || $this->consumers[$profile]->closeCalls > 0) {
                            $this->consumers[$profile] = new Consumer;
                        }

                        return $this->consumers[$profile];
                    }
                }

                // Mirrors the native pool: `__auto__.` profiles are
                // synthesized on demand (client.rs), any other unknown
                // profile is rejected.
                if (! str_starts_with($profile, '__auto__.')) {
                    throw new Exception("workers.{$profile}: unknown worker profile");
                }

                if (! isset($this->consumers[$profile]) || $this->consumers[$profile]->closeCalls > 0) {
                    $this->consumers[$profile] = new Consumer;
                }

                return $this->consumers[$profile];
            }
        }
    }
}
