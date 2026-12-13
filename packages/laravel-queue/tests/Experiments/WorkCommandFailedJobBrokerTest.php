<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\RabbitMqQueue;
use Illuminate\Contracts\Debug\ExceptionHandler;
use Illuminate\Database\QueryException;
use Illuminate\Queue\Connectors\ConnectorInterface;
use Illuminate\Queue\Failed\DatabaseUuidFailedJobProvider;

require_once __DIR__.'/AuditLab.php';

final class BrokerWorkCommandFailedPersistenceHandler
{
    public function fire(): void
    {
        throw new RuntimeException('job failed');
    }
}

it('retains the broker delivery when queue work cannot insert its failed job', function (): void {
    if (! extension_loaded('rabbit_rs')) {
        skip('ext-rabbit_rs is required');
    }

    $containerId = payloadAuditBrokerIdentity();
    $queueName = 'rabbit-rs-it-failed-work-'.bin2hex(random_bytes(12));
    $queuePath = '/queues/'.rawurlencode(ORDERS_VHOST).'/'.rawurlencode($queueName);
    $pool = null;

    try {
        payloadAuditRequest('PUT', $queuePath, [
            'durable' => true, 'arguments' => ['x-queue-type' => 'quorum'],
        ]);
        [$pool, $queue] = integrationPoolAndQueue(
            $this->app, $queueName,
            configOverrides: ['topology_mode' => 'external'],
            connectOverrides: ['block_for' => 3],
            connectionName: 'failed_work_audit',
        );
        $controlId = 'failed-work-control-'.bin2hex(random_bytes(8));
        $controlPublished = payloadAuditRequest('POST', '/exchanges/'.rawurlencode(ORDERS_VHOST).'/amq.default/publish', [
            'properties' => ['message_id' => $controlId], 'routing_key' => $queueName,
            'payload' => '{}', 'payload_encoding' => 'string',
        ]);
        expect($controlPublished['routed'] ?? null)->toBeTrue();
        $control = $queue->pop($queueName);
        expect($control->getJobId())->toBe($controlId);
        $pool->close();
        $pool = null;
        $deadline = microtime(true) + 3;
        do {
            $controls = payloadAuditRequest('POST', $queuePath.'/get', [
                'count' => 1, 'ackmode' => 'ack_requeue_false', 'encoding' => 'auto', 'truncate' => 50000,
            ]);
            if ($controls !== []) {
                break;
            }
            usleep(100_000);
        } while (microtime(true) < $deadline);
        expect($controls)->toHaveCount(1)
            ->and($controls[0]['properties']['message_id'] ?? null)->toBe($controlId);

        [$pool, $queue] = integrationPoolAndQueue(
            $this->app, $queueName,
            configOverrides: ['topology_mode' => 'external'],
            connectOverrides: ['block_for' => 3],
            connectionName: 'failed_work_audit',
        );
        $this->app['config']->set('queue.connections.failed_work_audit', [
            'driver' => 'failed_work_audit', 'queue' => $queueName,
        ]);
        $this->app['config']->set('database.connections.failed_work_outage', [
            'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
        ]);
        $this->app->instance('queue.failer', new DatabaseUuidFailedJobProvider(
            $this->app['db'], 'failed_work_outage', 'failed_jobs',
        ));
        $this->app['queue']->extend('failed_work_audit', static fn () => new class($queue) implements ConnectorInterface
        {
            public function __construct(private readonly RabbitMqQueue $queue) {}

            public function connect(array $config): RabbitMqQueue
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

        $messageId = 'failed-work-'.bin2hex(random_bytes(8));
        $payload = json_encode([
            'uuid' => 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c',
            'job' => BrokerWorkCommandFailedPersistenceHandler::class.'@fire',
            'data' => [],
        ], JSON_THROW_ON_ERROR);
        $published = payloadAuditRequest('POST', '/exchanges/'.rawurlencode(ORDERS_VHOST).'/amq.default/publish', [
            'properties' => ['message_id' => $messageId], 'routing_key' => $queueName,
            'payload' => $payload, 'payload_encoding' => 'string',
        ]);
        expect($published['routed'] ?? null)->toBeTrue();
        $this->artisan('queue:work', ['connection' => 'failed_work_audit', '--once' => true, '--tries' => 1]);
        expect($reported)->toHaveCount(1)->and($reported[0])->toBeInstanceOf(QueryException::class);

        $pool->close();
        $pool = null;
        $deadline = microtime(true) + 3;
        do {
            $messages = payloadAuditRequest('POST', $queuePath.'/get', [
                'count' => 1, 'ackmode' => 'ack_requeue_true', 'encoding' => 'auto', 'truncate' => 50000,
            ]);
            if ($messages !== []) {
                break;
            }
            usleep(100_000);
        } while (microtime(true) < $deadline);

        expect($messages)->toHaveCount(1)
            ->and($messages[0]['properties']['message_id'] ?? null)->toBe($messageId)
            ->and($messages[0]['payload'] ?? null)->toBe($payload);

        $db = $this->app['db']->connection('failed_work_outage');
        $db->getSchemaBuilder()->create('failed_jobs', static function ($table): void {
            $table->id();
            $table->string('uuid')->unique();
            $table->text('connection');
            $table->text('queue');
            $table->longText('payload');
            $table->longText('exception');
            $table->timestamp('failed_at');
        });
        [$pool, $recoveredQueue] = integrationPoolAndQueue(
            $this->app, $queueName,
            configOverrides: ['topology_mode' => 'external'],
            connectOverrides: ['block_for' => 3],
            connectionName: 'failed_work_recovered',
        );
        $this->app['config']->set('queue.connections.failed_work_recovered', [
            'driver' => 'failed_work_recovered', 'queue' => $queueName,
        ]);
        $this->app['queue']->extend('failed_work_recovered', static fn () => new class($recoveredQueue) implements ConnectorInterface
        {
            public function __construct(private readonly RabbitMqQueue $queue) {}

            public function connect(array $config): RabbitMqQueue
            {
                return $this->queue;
            }
        });
        $baseline = $pool->stats()['acks_total'];
        $this->artisan('queue:work', ['connection' => 'failed_work_recovered', '--once' => true, '--tries' => 1]);
        expect($db->table('failed_jobs')->where('uuid', 'a11ddf3e-bbe0-4f56-957b-d6f2d51b092c')->count())->toBe(1);
        $deadline = microtime(true) + 10;
        do {
            $acks = $pool->stats()['acks_total'];
            if ($acks > $baseline) {
                break;
            }
            usleep(100_000);
        } while (microtime(true) < $deadline);
        expect($acks)->toBe($baseline + 1);

        $duplicate = payloadAuditRequest('POST', '/exchanges/'.rawurlencode(ORDERS_VHOST).'/amq.default/publish', [
            'properties' => ['message_id' => $messageId], 'routing_key' => $queueName,
            'payload' => $payload, 'payload_encoding' => 'string',
        ]);
        expect($duplicate['routed'] ?? null)->toBeTrue();
        $this->artisan('queue:work', ['connection' => 'failed_work_recovered', '--once' => true, '--tries' => 1]);
        expect($db->table('failed_jobs')->count())->toBe(1);
        $pool->close();
        $pool = null;
        $deadline = microtime(true) + 10;
        do {
            $redeliveries = payloadAuditRequest('POST', $queuePath.'/get', [
                'count' => 1, 'ackmode' => 'ack_requeue_true', 'encoding' => 'auto', 'truncate' => 50000,
            ]);
            if ($redeliveries !== []) {
                break;
            }
            usleep(100_000);
        } while (microtime(true) < $deadline);
        expect($redeliveries)->toHaveCount(1)
            ->and($redeliveries[0]['properties']['message_id'] ?? null)->toBe($messageId);
    } finally {
        if ($pool !== null) {
            $pool->close();
        }
        payloadAuditBrokerIdentity($containerId);
        payloadAuditRequest('DELETE', $queuePath, allowNotFound: true);
    }
});
