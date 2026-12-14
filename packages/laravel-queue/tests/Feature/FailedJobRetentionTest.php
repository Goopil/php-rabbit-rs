<?php

declare(strict_types=1);

use Goopil\RabbitRs\Delivery;
use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;
use Illuminate\Contracts\Queue\ShouldQueue;
use Illuminate\Queue\Events\JobFailed;
use Illuminate\Queue\Failed\DatabaseUuidFailedJobProvider;
use Illuminate\Queue\Failed\NullFailedJobProvider;
use Illuminate\Queue\InteractsWithQueue;
use Illuminate\Queue\WorkerOptions;

final class FailedJobPersistenceOutageHandler
{
    public function fire(): void
    {
        throw new RuntimeException('job failed');
    }
}

final class CatchesFailedPersistenceJob implements ShouldQueue
{
    use InteractsWithQueue;

    public function handle(): void
    {
        try {
            $this->fail('job failed');
        } catch (Throwable) {
            // The framework still attempts to delete this job after handle returns.
        }
    }
}

final class ReleasesFromFailedCallback
{
    public function failed(array $data, ?Throwable $exception, string $uuid, RabbitMqJob $job): void
    {
        $job->release(60);
    }
}

/**
 * Exercise Laravel's actual UUID failed-job provider with an in-memory DB.
 * No broker or extension is required: the delivery fake records settlement.
 *
 * @return array{Delivery, Throwable|null, int}
 */
function exerciseUuidFailedJobForRawPayload($app): array
{
    $app['config']->set('database.connections.payload_failure_test', [
        'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
    ]);
    $db = $app['db'];
    $db->connection('payload_failure_test')->getSchemaBuilder()->create('failed_jobs', function ($table): void {
        $table->id();
        $table->string('uuid')->unique();
        $table->text('connection');
        $table->text('queue');
        $table->longText('payload');
        $table->longText('exception');
        $table->timestamp('failed_at');
    });
    $provider = new DatabaseUuidFailedJobProvider($db, 'payload_failure_test', 'failed_jobs');
    $app['events']->listen(JobFailed::class, static function ($event) use ($provider): void {
        $provider->log($event->connectionName, $event->job->getQueue(), $event->job->getRawBody(), $event->exception);
    });
    $delivery = new Delivery('{}', [
        'message_id' => 'invalid-no-failed-record', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($app, $delivery, 'rabbit-main', 'orders.high');
    $failure = null;
    try {
        $app->make('queue.worker')->process('rabbit-main', $job, new WorkerOptions(maxTries: 1));
    } catch (Throwable $exception) {
        $failure = $exception;
    }

    return [$delivery, $failure, $db->connection('payload_failure_test')->table('failed_jobs')->count()];
}

it('keeps a raw payload without UUID unacknowledged when Laravel cannot record it', function (): void {
    [$delivery, $failure, $rows] = exerciseUuidFailedJobForRawPayload($this->app);

    expect($failure)->toBeInstanceOf(ErrorException::class)
        ->and($failure->getMessage())->toContain('uuid')
        ->and($rows)->toBe(0)
        ->and($delivery->ackCalls)->toBe(0);
});

it('preserves raw JSON while retaining malformed worker payloads when failure storage is unavailable', function (string $body): void {
    $this->app->instance('queue.failer', new NullFailedJobProvider);
    $delivery = new Delivery($body, [
        'message_id' => 'raw-json-retention', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    expect($job->getRawBody())->toBe($body);

    try {
        $this->app->make('queue.worker')->process('rabbit-main', $job, new WorkerOptions(maxTries: 1));
    } catch (Throwable) {
        // Invalid worker payloads and unconfirmed failed-job persistence must not settle the delivery.
    }

    expect($job->hasFailed())->toBeTrue()
        ->and($delivery->ackCalls)->toBe(0)
        ->and($delivery->releaseDelays)->toBe([])
        ->and($delivery->rejectRequeues)->toBe([]);
})->with([
    'null' => ['null'],
    'boolean' => ['true'],
    'number' => ['42'],
    'string' => ['"hello"'],
    'empty list' => ['[]'],
    'empty object' => ['{}'],
    'missing handler' => ['{"uuid":"job-missing"}'],
    'null handler' => ['{"uuid":"job-null","job":null,"data":[]}'],
    'numeric handler' => ['{"uuid":"job-numeric","job":42,"data":[]}'],
]);

it('records malformed Laravel payloads with UUID before acknowledging them', function (array $payload): void {
    $this->app['config']->set('database.connections.malformed_failed_job', [
        'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
    ]);
    $db = $this->app['db']->connection('malformed_failed_job');
    $db->getSchemaBuilder()->create('failed_jobs', static function ($table): void {
        $table->id();
        $table->string('uuid')->unique();
        $table->text('connection');
        $table->text('queue');
        $table->longText('payload');
        $table->longText('exception');
        $table->timestamp('failed_at');
    });
    $provider = new DatabaseUuidFailedJobProvider($this->app['db'], 'malformed_failed_job', 'failed_jobs');
    $this->app->instance('queue.failer', $provider);
    $this->app['events']->listen(JobFailed::class, function (JobFailed $event): void {
        $this->app['queue.failer']->log(
            $event->connectionName, $event->job->getQueue(), $event->job->getRawBody(), $event->exception,
        );
    });
    $body = json_encode($payload, JSON_THROW_ON_ERROR);
    $delivery = new Delivery($body, [
        'message_id' => 'malformed-with-uuid', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    try {
        $this->app->make('queue.worker')->process('rabbit-main', $job, new WorkerOptions(maxTries: 1));
    } catch (Throwable) {
        // Malformed payload dispatch can throw after the failure has been recorded.
    }

    $record = $db->table('failed_jobs')->first();
    expect($job->hasFailed())->toBeTrue()
        ->and($db->table('failed_jobs')->count())->toBe(1)
        ->and($record->uuid)->toBe($payload['uuid'])
        ->and($record->payload)->toBe($body)
        ->and($delivery->ackCalls)->toBe(1);
})->with([
    'missing handler' => [['uuid' => 'bad-missing']],
    'null handler' => [['uuid' => 'bad-null', 'job' => null, 'data' => []]],
    'numeric handler' => [['uuid' => 'bad-number', 'job' => 42, 'data' => []]],
]);

it('requires a valid failed job to be retained when the failure provider is unavailable', function (): void {
    $providerFailure = new RuntimeException('failed-job provider unavailable');
    $this->app['events']->listen(JobFailed::class, static function () use ($providerFailure): void {
        throw $providerFailure;
    });
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => FailedJobPersistenceOutageHandler::class.'@fire',
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'valid-provider-outage', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    try {
        $this->app->make('queue.worker')->process('rabbit-main', $job, new WorkerOptions(maxTries: 1));
        self::fail('The failed-job provider exception was not propagated.');
    } catch (RuntimeException $exception) {
        self::assertSame($providerFailure, $exception);
    }

    expect($delivery->ackCalls)->toBe(0)
        ->and($delivery->rejectRequeues)->not->toContain(false);
});

it('requires retention when a listener stops failed-job event propagation', function (): void {
    $providerCalls = 0;
    $this->app['events']->listen(JobFailed::class, static fn (): bool => false);
    $this->app['events']->listen(JobFailed::class, static function () use (&$providerCalls): void {
        $providerCalls++;
    });
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => FailedJobPersistenceOutageHandler::class.'@fire',
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'valid-halted-event', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    try {
        $this->app->make('queue.worker')->process('rabbit-main', $job, new WorkerOptions(maxTries: 1));
        self::fail('The missing failed-job record was not reported.');
    } catch (RuntimeException $exception) {
        self::assertStringContainsString('persistence was not confirmed', $exception->getMessage());
    }

    expect($providerCalls)->toBe(0)
        ->and($delivery->ackCalls)->toBe(0);
});

it('retains a failed job when the configured provider does not store failures', function (): void {
    $provider = new NullFailedJobProvider;
    $this->app->instance('queue.failer', $provider);
    $this->app['events']->listen(JobFailed::class, function (JobFailed $event): void {
        $this->app['queue.failer']->log(
            $event->connectionName, $event->job->getQueue(), $event->job->getRawBody(), $event->exception,
        );
    });
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => FailedJobPersistenceOutageHandler::class.'@fire',
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'null-failed-provider', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    expect(fn () => $job->fail(new RuntimeException('job failed')))
        ->toThrow(RuntimeException::class, 'persistence was not confirmed')
        ->and($delivery->ackCalls)->toBe(0)
        ->and($this->app['queue.failer'])->toBe($provider);
});

it('keeps a plain job unacknowledged when a failure listener calls fail again', function (): void {
    $this->app->instance('queue.failer', new NullFailedJobProvider);
    $failures = 0;
    $this->app['events']->listen(JobFailed::class, static function (JobFailed $event) use (&$failures): void {
        $failures++;
        if ($failures === 1) {
            $event->job->fail(new RuntimeException('nested failure'));
        }
    });
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => FailedJobPersistenceOutageHandler::class.'@fire',
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'plain-reentrant-failure', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    expect(fn () => $job->fail(new RuntimeException('outer failure')))
        ->toThrow(RuntimeException::class, 'persistence was not confirmed')
        ->and($failures)->toBe(1)
        ->and($delivery->ackCalls)->toBe(0)
        ->and($delivery->releaseDelays)->toBe([]);
});

it('retains a failed job while its failure event is deferred', function (): void {
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => FailedJobPersistenceOutageHandler::class.'@fire',
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'deferred-failed-event', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    expect(fn () => $this->app['events']->defer(
        fn () => $job->fail(new RuntimeException('job failed')), [JobFailed::class],
    ))->toThrow(RuntimeException::class, 'persistence was not confirmed')
        ->and($delivery->ackCalls)->toBe(0);
});

it('does not acknowledge when a queued command catches the persistence failure', function (): void {
    $command = new CatchesFailedPersistenceJob;
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => 'Illuminate\\Queue\\CallQueuedHandler@call',
        'data' => ['commandName' => CatchesFailedPersistenceJob::class, 'command' => serialize($command)],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'caught-persistence-failure', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    try {
        $this->app->make('queue.worker')->process('rabbit-main', $job, new WorkerOptions(maxTries: 1));
    } catch (RuntimeException) {
        // The worker may report the refused terminal settlement.
    }

    expect($job->hasFailed())->toBeTrue()
        ->and($delivery->ackCalls)->toBe(0)
        ->and($job->isDeleted())->toBeFalse();
});

it('does not release a delivery from its failure callback before persistence', function (): void {
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => ReleasesFromFailedCallback::class,
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'failed-callback-release', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    expect(fn () => $job->fail(new RuntimeException('job failed')))
        ->toThrow(RuntimeException::class, 'persistence was not confirmed')
        ->and($delivery->releaseDelays)->toBe([])
        ->and($delivery->ackCalls)->toBe(0);
});
