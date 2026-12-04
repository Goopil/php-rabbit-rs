<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Support;

use Closure;
use Goopil\RabbitRs\Laravel\Exceptions\PoolException;
use Goopil\RabbitRs\Pool;
use Illuminate\Support\Facades\Log;

final class NativePoolFactory
{
    /** @var array<string, Pool> */
    private array $pools = [];

    private int $processId;

    /** @var Closure(array<string, mixed>): Pool */
    private readonly Closure $createPool;

    /** @var Closure(): int */
    private readonly Closure $resolveProcessId;

    /**
     * @param  (Closure(array<string, mixed>): Pool)|null  $createPool
     * @param  (Closure(): int)|null  $resolveProcessId
     */
    public function __construct(
        ?Closure $createPool = null,
        ?Closure $resolveProcessId = null,
    ) {
        $this->createPool = $createPool ?? static fn (array $config): Pool => new Pool($config);
        $this->resolveProcessId = $resolveProcessId ?? static function (): int {
            $processId = getmypid();
            if ($processId === false) {
                throw new PoolException('Unable to determine the current process ID.');
            }

            return $processId;
        };
        $this->processId = ($this->resolveProcessId)();
    }

    /**
     * @param  array<string, mixed>  $nativeConfig
     */
    public function make(array $nativeConfig): Pool
    {
        $this->resetAfterFork();
        $fingerprint = hash('sha256', serialize($nativeConfig));

        return $this->pools[$fingerprint] ??= ($this->createPool)($nativeConfig);
    }

    /**
     * Clears all cached pools so the next make() creates fresh instances.
     *
     * Each cached pool is closed before being dropped so underlying AMQP
     * connections, channels, and file descriptors are released promptly.
     */
    public function flush(): void
    {
        $processId = ($this->resolveProcessId)();
        $inspectErrors = $processId === $this->processId;
        $pools = $this->pools;
        $this->pools = [];
        $this->processId = $processId;
        $this->closePools($pools, $inspectErrors);
    }

    private function resetAfterFork(): void
    {
        $processId = ($this->resolveProcessId)();
        if ($processId === $this->processId) {
            return;
        }

        $pools = $this->pools;
        $this->pools = [];
        $this->processId = $processId;
        $this->closePools($pools, false);
    }

    /** @param array<string, Pool> $pools */
    private function closePools(array $pools, bool $inspectErrors): void
    {
        foreach ($pools as $pool) {
            try {
                $pool->close();
            } catch (\Throwable $exception) {
                if ($inspectErrors) {
                    $this->logCloseError('rabbit-rs: pool close failed', ['exception_type' => $exception::class]);
                }
            }

            if (! $inspectErrors) {
                continue;
            }

            try {
                foreach (array_chunk($pool->drainErrors(), 16) as $errors) {
                    $identities = [];
                    foreach ($errors as $error) {
                        $identities[] = [
                            'kind' => in_array($error['kind'], ['Returned', 'Transport', 'Backpressure', 'Closed', 'Configuration', 'Publish'], true) ? $error['kind'] : 'Unknown',
                            'message_id_sha256' => hash('sha256', $error['message_id']),
                        ];
                    }
                    $this->logCloseError('rabbit-rs: publication outcomes retained at pool close', ['errors' => $identities]);
                }
            } catch (\Throwable $exception) {
                $this->logCloseError('rabbit-rs: could not inspect publication outcomes after pool close', [
                    'exception_type' => $exception::class,
                ]);
            }

            try {
                $publish = method_exists($pool, 'droppedErrorRecordsTotal') ? $pool->droppedErrorRecordsTotal() : null; // @phpstan-ignore function.alreadyNarrowedType
                $settlement = method_exists($pool, 'droppedSettlementErrorsTotal') ? $pool->droppedSettlementErrorsTotal() : null; // @phpstan-ignore function.alreadyNarrowedType
                if ($publish === null || $settlement === null || $publish > 0 || $settlement > 0) {
                    $this->logCloseError('rabbit-rs: pool error record counters at close', [
                        'dropped_error_records_total' => $publish,
                        'dropped_settlement_errors_total' => $settlement,
                    ]);
                }
            } catch (\Throwable $exception) {
                $this->logCloseError('rabbit-rs: could not inspect error counters after pool close', [
                    'exception_type' => $exception::class,
                ]);
            }
        }
    }

    /** @param array<string, mixed> $context */
    private function logCloseError(string $message, array $context): void
    {
        try {
            Log::error($message, $context);
        } catch (\Throwable) {
            try {
                error_log($message.' '.json_encode($context, JSON_INVALID_UTF8_SUBSTITUTE | JSON_PARTIAL_OUTPUT_ON_ERROR));
            } catch (\Throwable) {
                // Both logging paths are best effort during teardown.
            }
        }
    }
}
