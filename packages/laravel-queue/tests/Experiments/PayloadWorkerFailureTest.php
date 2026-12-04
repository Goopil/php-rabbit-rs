<?php

declare(strict_types=1);

use Goopil\RabbitRs\Delivery;
use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;
use Illuminate\Queue\Events\JobFailed;
use Illuminate\Queue\Failed\DatabaseUuidFailedJobProvider;
use Illuminate\Queue\WorkerOptions;

final class FailedJobPersistenceOutageHandler
{
    public function fire(): void
    {
        throw new RuntimeException('job failed');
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

it('characterizes an ACK call without a failed-job record for a raw payload without UUID', function (): void {
    [$delivery, $failure, $rows] = exerciseUuidFailedJobForRawPayload($this->app);

    expect($failure)->toBeInstanceOf(ErrorException::class)
        ->and($failure->getMessage())->toContain('uuid')
        ->and($rows)->toBe(0)
        ->and($delivery->ackCalls)->toBe(1);
});

it('requires a failed raw payload to be retained when failed-job persistence fails', function (): void {
    [$delivery, $failure, $rows] = exerciseUuidFailedJobForRawPayload($this->app);

    expect($failure)->toBeInstanceOf(Throwable::class)
        ->and($rows > 0 || ($delivery->ackCalls === 0 && ! in_array(false, $delivery->rejectRequeues, true)))
        ->toBeTrue('Without a failed-job record or DLX, the delivery must not be settled terminally');
});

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
        self::fail('The original job exception was not propagated.');
    } catch (RuntimeException $exception) {
        self::assertSame('job failed', $exception->getMessage());
    }

    expect($providerCalls)->toBe(0)
        ->and($delivery->ackCalls)->toBe(0);
});
