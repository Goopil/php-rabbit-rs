<?php

declare(strict_types=1);

use Fixtures\BulkJob;
use Fixtures\CommitJob;
use Goopil\RabbitRs\Exception as NativeException;
use Goopil\RabbitRs\Laravel\Exceptions\QueueException;
use Goopil\RabbitRs\Laravel\Horizon\RabbitMqQueue;
use Goopil\RabbitRs\Laravel\Support\NativePoolFactory;
use Goopil\RabbitRs\Pool;
use Illuminate\Queue\Events\JobQueueing;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Event;
use Laravel\Horizon\Events\JobPending;
use Laravel\Horizon\Events\JobPushed;

require_once __DIR__.'/../Fixture/horizon_jobs.php';

beforeEach(function (): void {
    $this->app['config']->set('database.connections.sqlite.database', ':memory:');

    $this->pool = new Pool;
    $this->app->singleton(NativePoolFactory::class, fn (): NativePoolFactory => new NativePoolFactory(
        createPool: fn (): Pool => $this->pool,
    ));

    bootFakeNativeExtension($this->app);

    $this->app['config']->set('queue.connections.rabbit-rs-horizon', [
        'driver' => 'rabbit-rs',
        'queue' => 'default',
        'worker' => 'horizon',
    ]);
});

it('defers Horizon job publication until the transaction commits', function () {
    $queue = $this->app->make('queue')->connection('rabbit-rs-horizon');
    expect($queue)->toBeInstanceOf(RabbitMqQueue::class);

    $pool = $this->pool;

    DB::transaction(function () use ($pool) {
        dispatch(new CommitJob)->onConnection('rabbit-rs-horizon');
        expect($pool->published)->toBeEmpty('job must not be published inside the transaction');
    });

    expect($pool->published)->toHaveCount(1);
    $payload = json_decode($pool->published[0]['payload'], true, flags: JSON_THROW_ON_ERROR);
    expect($payload['type'])->toBe('job');
});

it('pushes Horizon bulk jobs with prepared payloads and events', function () {
    $queue = $this->app->make('queue')->connection('rabbit-rs-horizon');
    Event::fake([JobPushed::class]);

    $queue->bulk([new BulkJob, new BulkJob], '', 'bulk');

    Event::assertDispatchedTimes(JobPushed::class, 2);
    expect($this->pool->publishedBatches)->toHaveCount(1);
    foreach ($this->pool->publishedBatches[0] as $message) {
        $payload = json_decode($message['payload'], true, flags: JSON_THROW_ON_ERROR);
        expect($payload['type'])->toBe('job')
            ->and($payload)->toHaveKey('tags')
            ->and($payload)->toHaveKey('pushedAt');
    }
});

it('keeps distinct prepared identities and Horizon events for after-commit bulk jobs', function () {
    $queue = $this->app->make('queue')->connection('rabbit-rs-horizon');
    Event::fake([JobPending::class, JobPushed::class]);
    $pool = $this->pool;

    DB::transaction(function () use ($queue, $pool) {
        $ids = $queue->bulk([new CommitJob, new CommitJob], '', 'bulk');
        expect($ids)->toBeNull()
            ->and($pool->publishedBatches)->toBeEmpty();
        Event::assertDispatchedTimes(JobPending::class, 2);
        Event::assertNotDispatched(JobPushed::class);
    });

    Event::assertDispatchedTimes(JobPushed::class, 2);
    expect($pool->publishedBatches)->toHaveCount(1);
    $messages = $pool->publishedBatches[0];
    $ids = array_column($messages, 'message_id');
    expect($ids)->toHaveCount(2)
        ->and($ids[0])->not->toBe($ids[1]);
    foreach ($messages as $message) {
        $payload = json_decode($message['payload'], true, flags: JSON_THROW_ON_ERROR);
        expect($payload['uuid'])->toBe($message['message_id'])
            ->and($payload['type'])->toBe('job');
    }
});

it('creates new identities when an after-commit bulk is retried after partial success', function () {
    $queue = $this->app->make('queue')->connection('rabbit-rs-horizon');
    $pool = $this->pool;
    $queued = 0;
    Event::listen(JobQueueing::class, function () use ($pool, &$queued): void {
        if (++$queued === 257) {
            $pool->throwOnNextPublish(new NativeException('publisher transport failed during the batch publication'));
        }
    });
    $jobs = array_map(static fn (): CommitJob => new CommitJob, range(1, 258));

    try {
        DB::transaction(function () use ($queue, $jobs) {
            expect($queue->bulk($jobs, '', 'bulk'))->toBeNull();
        });
        self::fail('The deferred second-chunk failure was not surfaced.');
    } catch (QueueException $exception) {
        expect($exception->getMessage())->toContain('transport failed');
    }

    // The transaction callback ran after the database committed. The fake
    // records the failed batch, so only batch zero has known fake success.
    $firstIds = array_column($pool->publishedBatches[0], 'message_id');
    expect($firstIds)->toHaveCount(256);
    DB::transaction(function () use ($queue, $jobs) {
        expect($queue->bulk($jobs, '', 'bulk'))->toBeNull();
    });
    $retried = $pool->publishedBatches[2];
    $retryIds = array_column($retried, 'message_id');
    expect($retryIds)->toHaveCount(256)
        ->and(array_intersect($firstIds, $retryIds))->toBeEmpty()
        ->and($retryIds[0])->not->toBe($retryIds[1]);
    foreach ($retried as $message) {
        $payload = json_decode($message['payload'], true, flags: JSON_THROW_ON_ERROR);
        expect($payload['uuid'])->toBe($message['message_id']);
    }
});
