<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\Support\NativePoolFactory;
use Goopil\RabbitRs\Pool;
use Illuminate\Support\Facades\Log;

describe('flush', function (): void {
    it('accounts for pending and close-time publish errors and overflow counters', function (): void {
        $pool = new Pool;
        $pool->pushPublishError(['kind' => 'Returned', 'message_id' => 'before-close', 'message' => 'amqp://private:secret@broker']);
        $pool->closePublishErrors = [
            ['kind' => 'Transport', 'message_id' => 'during-close', 'message' => 'private payload'],
        ];
        $pool->closeDroppedPublishErrors = 2;
        $pool->closeDroppedSettlementErrors = 3;
        $factory = new NativePoolFactory(createPool: static fn (array $config): Pool => $pool);
        $factory->make(['key' => 'a']);
        Log::spy();

        $factory->flush();

        Log::shouldHaveReceived('error')->withArgs(fn (string $message, array $context): bool => ($context['errors'] ?? null) === [
            ['kind' => 'Returned', 'message_id_sha256' => hash('sha256', 'before-close')],
            ['kind' => 'Transport', 'message_id_sha256' => hash('sha256', 'during-close')],
        ]
        )->once();
        Log::shouldHaveReceived('error')->withArgs(fn (string $message, array $context): bool => ($context['dropped_error_records_total'] ?? null) === 2
                && ($context['dropped_settlement_errors_total'] ?? null) === 3
        )->once();
        expect($pool->drainErrors())->toBe([]);
    });

    it('falls back to the PHP error log for every record when the Laravel logger fails', function (): void {
        $pool = new Pool;
        $ids = array_map(static fn (int $i): string => 'amqp://user:secret@broker/'.$i, range(1, 17));
        $pool->closePublishErrors = array_map(static fn (string $id): array => [
            'kind' => 'Returned', 'message_id' => $id, 'message' => 'private payload',
        ], $ids);
        $factory = new NativePoolFactory(createPool: static fn (array $config): Pool => $pool);
        $factory->make(['key' => 'a']);
        Log::shouldReceive('error')->twice()->andThrow(new RuntimeException('logger unavailable'));
        $log = tmpfile();
        $previous = ini_get('error_log');
        ini_set('error_log', stream_get_meta_data($log)['uri']);

        try {
            $factory->flush();
            rewind($log);
            $contents = stream_get_contents($log);
        } finally {
            ini_set('error_log', $previous);
            fclose($log);
        }

        foreach ($ids as $id) {
            expect($contents)->toContain(hash('sha256', $id));
        }
        expect($contents)->not->toContain('amqp://', 'user:secret', 'private payload');
    });

    it('reports inspection failure but still reads overflow counters', function (): void {
        $pool = new Pool;
        $pool->throwOnNextDrainErrors(new RuntimeException('amqp://private:secret@broker'));
        $pool->closeDroppedPublishErrors = 1;
        $factory = new NativePoolFactory(createPool: static fn (array $config): Pool => $pool);
        $factory->make(['key' => 'a']);
        Log::spy();

        $factory->flush();

        Log::shouldHaveReceived('error')->withArgs(fn (string $message, array $context): bool => str_contains($message, 'could not inspect publication outcomes')
                && ($context['exception_type'] ?? null) === RuntimeException::class
                && ! array_key_exists('message', $context)
        )->once();
        Log::shouldHaveReceived('error')->withArgs(fn (string $message, array $context): bool => ($context['dropped_error_records_total'] ?? null) === 1
        )->once();
    });

    it('does not close a pool twice when logging reenters flush', function (): void {
        $pool = new Pool;
        $pool->closePublishErrors = [
            ['kind' => 'Returned', 'message_id' => 'reentrant', 'message' => 'failure'],
        ];
        $factory = new NativePoolFactory(createPool: static fn (array $config): Pool => $pool);
        $factory->make(['key' => 'a']);
        $reentered = false;
        Log::shouldReceive('error')->once()->andReturnUsing(function () use ($factory, &$reentered): void {
            $reentered = true;
            $factory->flush();
        });

        $factory->flush();

        expect($reentered)->toBeTrue()->and($pool->closeCalls)->toBe(1);
    });

    it('retains a pool created by a logger while flushing the previous pool', function (): void {
        $oldPool = new Pool;
        $newPool = new Pool;
        $oldPool->closePublishErrors = [
            ['kind' => 'Returned', 'message_id' => 'old', 'message' => 'failure'],
        ];
        $created = 0;
        $factory = new NativePoolFactory(createPool: static function (array $config) use ($oldPool, $newPool, &$created): Pool {
            $created++;

            return $config['key'] === 'old' ? $oldPool : $newPool;
        });
        $factory->make(['key' => 'old']);
        Log::shouldReceive('error')->once()->andReturnUsing(function () use ($factory): void {
            $factory->make(['key' => 'new']);
        });

        $factory->flush();

        expect($factory->make(['key' => 'new']))->toBe($newPool)
            ->and($created)->toBe(2)
            ->and($newPool->closeCalls)->toBe(0);
        $factory->flush();
        expect($newPool->closeCalls)->toBe(1);
    });

    it('closes all cached pools before clearing', function (): void {
        $pool = new Pool;

        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pool,
        );

        $factory->make(['broker' => 'a']);

        expect($pool->closeCalls)->toBe(0)
            ->and($pool->stats()['closed'])->toBeFalse();

        $factory->flush();

        expect($pool->closeCalls)->toBe(1)
            ->and($pool->stats()['closed'])->toBeTrue();
    });

    it('closes every pool when multiple are cached', function (): void {
        $poolA = new Pool;
        $poolB = new Pool;

        $pools = ['a' => $poolA, 'b' => $poolB];
        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pools[$config['key']] ?? throw new TestException('unknown'),
        );

        $factory->make(['key' => 'a']);
        $factory->make(['key' => 'b']);

        $factory->flush();

        expect($poolA->closeCalls)->toBe(1)
            ->and($poolB->closeCalls)->toBe(1);
    });

    it('is safe to flush when no pools are cached', function (): void {
        $factory = new NativePoolFactory;

        $factory->flush();

        expect(true)->toBeTrue();
    });

    it('does not throw when a pool close raises', function (): void {
        $pool = new Pool;
        $pool->throwOnNextClose(new RuntimeException('already disconnected'));

        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pool,
        );

        $factory->make(['key' => 'a']);

        $factory->flush();

        expect($pool->closeCalls)->toBe(1);
    });

    it('creates a fresh pool after flush', function (): void {
        $pool = new Pool;
        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pool,
        );

        $factory->make(['key' => 'a']);
        $factory->flush();

        expect($pool->closeCalls)->toBe(1)
            ->and($pool->stats()['closed'])->toBeTrue();
    });
});

describe('resetAfterFork', function (): void {
    it('does not consume inherited publish errors in the child process', function (): void {
        $processId = 100;
        $pool = new Pool;
        $pool->pushPublishError(['kind' => 'Returned', 'message_id' => 'parent-only', 'message' => 'failure']);
        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pool,
            resolveProcessId: static function () use (&$processId): int {
                return $processId;
            },
        );
        $factory->make(['key' => 'a']);
        Log::spy();

        $processId = 101;
        $factory->make(['key' => 'a']);

        Log::shouldNotHaveReceived('error');
        expect($pool->drainErrors())->toHaveCount(1);
    });

    it('closes inherited pools when the process id changes', function (): void {
        $processId = 100;
        $pool = new Pool;

        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pool,
            resolveProcessId: static function () use (&$processId): int {
                return $processId;
            },
        );

        $factory->make(['key' => 'a']);

        expect($pool->closeCalls)->toBe(0);

        $processId = 101;
        $factory->make(['key' => 'a']);

        expect($pool->closeCalls)->toBe(1)
            ->and($pool->stats()['closed'])->toBeTrue();
    });

    it('does not close pools when the process id is unchanged', function (): void {
        $processId = 100;
        $pool = new Pool;

        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pool,
            resolveProcessId: static function () use (&$processId): int {
                return $processId;
            },
        );

        $factory->make(['key' => 'a']);
        $factory->make(['key' => 'a']);

        expect($pool->closeCalls)->toBe(0);
    });

    it('does not throw when an inherited pool close raises', function (): void {
        $processId = 100;
        $pool = new Pool;
        $pool->throwOnNextClose(new RuntimeException('already disconnected'));

        $factory = new NativePoolFactory(
            createPool: static fn (array $config): Pool => $pool,
            resolveProcessId: static function () use (&$processId): int {
                return $processId;
            },
        );

        $factory->make(['key' => 'a']);
        $processId = 101;

        $factory->make(['key' => 'a']);

        expect($pool->closeCalls)->toBe(1);
    });

    it('creates a fresh pool after fork detection', function (): void {
        $processId = 100;
        $parentPool = new Pool;
        $childPool = new Pool;
        $createCount = 0;

        $factory = new NativePoolFactory(
            createPool: static function () use (&$parentPool, &$childPool, &$createCount): Pool {
                $createCount++;

                return $createCount === 1 ? $parentPool : $childPool;
            },
            resolveProcessId: static function () use (&$processId): int {
                return $processId;
            },
        );

        $factory->make(['key' => 'a']);
        $processId = 101;
        $result = $factory->make(['key' => 'a']);

        expect($parentPool->closeCalls)->toBe(1)
            ->and($result)->toBe($childPool);
    });
});
