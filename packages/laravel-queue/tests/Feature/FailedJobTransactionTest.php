<?php

declare(strict_types=1);

use Goopil\RabbitRs\Delivery;
use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;
use Illuminate\Database\UniqueConstraintViolationException;
use Illuminate\Queue\Events\JobFailed;
use Illuminate\Queue\Failed\DatabaseUuidFailedJobProvider;

final class TransactionFailureHandler {}

it('does not acknowledge a failed-job record that can be rolled back', function (bool $insideListeners): void {
    $this->app['config']->set('database.connections.failed_job_transaction', [
        'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
    ]);
    $db = $this->app['db']->connection('failed_job_transaction');
    $db->getSchemaBuilder()->create('failed_jobs', static function ($table): void {
        $table->id();
        $table->string('uuid')->unique();
        $table->text('connection');
        $table->text('queue');
        $table->longText('payload');
        $table->longText('exception');
        $table->timestamp('failed_at');
    });
    $this->app->instance('queue.failer', new DatabaseUuidFailedJobProvider(
        $this->app['db'], 'failed_job_transaction', 'failed_jobs',
    ));
    if ($insideListeners) {
        $this->app['events']->listen(JobFailed::class, static function () use ($db): void {
            $db->beginTransaction();
        });
    }
    $this->app['events']->listen(JobFailed::class, function (JobFailed $event): void {
        $this->app['queue.failer']->log(
            $event->connectionName, $event->job->getQueue(), $event->job->getRawBody(), $event->exception,
        );
    });
    if ($insideListeners) {
        $this->app['events']->listen(JobFailed::class, static function () use ($db): void {
            $db->rollBack();
        });
    }
    $delivery = new Delivery(json_encode([
        'uuid' => 'c11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => TransactionFailureHandler::class,
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'failed-job-transaction', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    if (! $insideListeners) {
        $db->beginTransaction();
    }
    try {
        $job->fail(new RuntimeException('job failed'));
    } catch (RuntimeException) {
        // Failure to confirm persistence is an acceptable way to stop settlement.
    } finally {
        if ($db->transactionLevel() > 0) {
            $db->rollBack();
        }
    }

    expect($db->table('failed_jobs')->count())->toBe(0)
        ->and($delivery->ackCalls)->toBe(0);
})->with(['open at return' => [false], 'rolled back inside listeners' => [true]]);

it('retains a redelivery when its UUID already has a failed-job record', function (bool $samePayload): void {
    $this->app['config']->set('database.connections.failed_job_duplicate', [
        'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
    ]);
    $db = $this->app['db']->connection('failed_job_duplicate');
    $db->getSchemaBuilder()->create('failed_jobs', static function ($table): void {
        $table->id();
        $table->string('uuid')->unique();
        $table->text('connection');
        $table->text('queue');
        $table->longText('payload');
        $table->longText('exception');
        $table->timestamp('failed_at');
    });
    $provider = new DatabaseUuidFailedJobProvider($this->app['db'], 'failed_job_duplicate', 'failed_jobs');
    $this->app->instance('queue.failer', $provider);
    $this->app['events']->listen(JobFailed::class, function (JobFailed $event): void {
        $this->app['queue.failer']->log(
            $event->connectionName, $event->job->getQueue(), $event->job->getRawBody(), $event->exception,
        );
    });
    $payload = json_encode([
        'uuid' => 'd11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => TransactionFailureHandler::class,
        'data' => [],
    ], JSON_THROW_ON_ERROR);
    $existingPayload = $samePayload ? $payload : json_encode([
        'uuid' => 'd11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => TransactionFailureHandler::class,
        'data' => ['different' => true],
    ], JSON_THROW_ON_ERROR);
    $provider->log('rabbit-main', 'orders.high', $existingPayload, new RuntimeException('first failure'));
    $delivery = new Delivery($payload, [
        'message_id' => 'failed-job-duplicate', 'subscription' => 'orders_high',
        'attempts' => 2, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'rabbit-main', 'orders.high');

    expect(fn () => $job->fail(new RuntimeException('redelivered failure')))
        ->toThrow(UniqueConstraintViolationException::class);

    expect($db->table('failed_jobs')->count())->toBe(1)
        ->and($delivery->ackCalls)->toBe(0);
})->with(['matching' => [true], 'different' => [false]]);
