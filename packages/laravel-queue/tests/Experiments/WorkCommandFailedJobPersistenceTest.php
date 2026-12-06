<?php

declare(strict_types=1);

use Goopil\RabbitRs\Delivery;
use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;
use Illuminate\Contracts\Debug\ExceptionHandler;
use Illuminate\Database\QueryException;
use Illuminate\Queue\Connectors\ConnectorInterface;
use Illuminate\Queue\Failed\DatabaseUuidFailedJobProvider;
use Illuminate\Queue\SyncQueue;

final class WorkCommandFailedPersistenceHandler
{
    public function fire(): void
    {
        throw new RuntimeException('job failed');
    }
}

it('retains a failed delivery when queue work cannot insert its failed job', function (): void {
    $this->app['config']->set('database.connections.failed_job_outage', [
        'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
    ]);
    $this->app['config']->set('queue.connections.failed_job_audit', [
        'driver' => 'failed_job_audit', 'queue' => 'orders.high',
    ]);

    $db = $this->app['db']->connection('failed_job_outage');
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
        $this->app['db'], 'failed_job_outage', 'failed_jobs',
    ));
    $successfulDelivery = new Delivery(json_encode([
        'uuid' => 'b11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => WorkCommandFailedPersistenceHandler::class.'@fire',
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'work-command-provider-available', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $delivery = new Delivery(json_encode([
        'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
        'job' => WorkCommandFailedPersistenceHandler::class.'@fire',
        'data' => [],
    ], JSON_THROW_ON_ERROR), [
        'message_id' => 'work-command-provider-outage', 'subscription' => 'orders_high',
        'attempts' => 1, 'state' => 'pending', 'headers' => [],
    ]);
    $job = new RabbitMqJob($this->app, $delivery, 'failed_job_audit', 'orders.high');
    $successfulJob = new RabbitMqJob($this->app, $successfulDelivery, 'failed_job_audit', 'orders.high');
    $queue = Mockery::mock(SyncQueue::class)->makePartial();
    $queue->shouldReceive('pop')->twice()->andReturn($successfulJob, $job);
    $this->app['queue']->extend('failed_job_audit', static fn () => new class($queue) implements ConnectorInterface
    {
        public function __construct(private readonly SyncQueue $queue) {}

        public function connect(array $config): SyncQueue
        {
            return $this->queue;
        }
    });

    $reported = [];
    $handler = Mockery::mock(ExceptionHandler::class);
    $handler->shouldReceive('report')->andReturnUsing(static function (Throwable $e) use (&$reported): void {
        $reported[] = $e;
    });
    $this->app->instance(ExceptionHandler::class, $handler);

    $this->artisan('queue:work', ['connection' => 'failed_job_audit', '--once' => true, '--tries' => 1]);

    expect($db->table('failed_jobs')->count())->toBe(1)
        ->and($successfulDelivery->ackCalls)->toBe(1)
        ->and($reported)->toHaveCount(1)
        ->and($reported[0]->getMessage())->toBe('job failed');

    // Keep the database connection available while making the next INSERT fail.
    $db->getSchemaBuilder()->drop('failed_jobs');
    $reported = [];
    $this->artisan('queue:work', ['connection' => 'failed_job_audit', '--once' => true, '--tries' => 1]);

    expect($reported)->toHaveCount(1)
        ->and($reported[0])->toBeInstanceOf(QueryException::class)
        ->and($delivery->ackCalls)->toBe(0)
        ->and($delivery->rejectRequeues)->not->toContain(false);
});
