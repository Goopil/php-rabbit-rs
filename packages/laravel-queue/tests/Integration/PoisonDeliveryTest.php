<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\Config\ConnectionCompiler;
use Goopil\RabbitRs\Laravel\Connectors\RabbitMqConnector;
use Goopil\RabbitRs\Laravel\RabbitMqQueue;
use Goopil\RabbitRs\Laravel\Support\NativePoolFactory;
use Goopil\RabbitRs\Pool;
use Illuminate\Queue\Events\JobFailed;
use Illuminate\Queue\Failed\DatabaseUuidFailedJobProvider;
use Illuminate\Queue\WorkerOptions;
use Illuminate\Support\Facades\Log;

class IntegrationPoisonFailingJob
{
    public function fire($job, $data): void
    {
        throw new RuntimeException('rabbit-rs integration: this job always fails');
    }
}

/**
 * Deletes a test exchange through the management API (afterEach cleanup).
 */
function deleteExchange(string $exchangeName): void
{
    $url = 'http://localhost:15672/api/exchanges/%2Forders-eu/'.urlencode($exchangeName);
    $ch = curl_init($url);
    curl_setopt($ch, CURLOPT_CUSTOMREQUEST, 'DELETE');
    curl_setopt($ch, CURLOPT_RETURNTRANSFER, true);
    curl_setopt($ch, CURLOPT_USERPWD, 'admin:admin_lab');
    curl_exec($ch);
    curl_close($ch);
}

/**
 * Declares the source queue with the same arguments the pool's declare-mode
 * reconcile sends (quorum, durable, dead-letter arguments). Declaring up front
 * keeps the worker's basic.consume from racing the quorum queue leader
 * election on a fresh queue.
 */
function declareSourceQueueWithDeadLetter(string $queueName, string $dlx, string $routingKey): void
{
    $url = 'http://localhost:15672/api/queues/%2Forders-eu/'.urlencode($queueName);
    $payload = json_encode([
        'durable' => true,
        'arguments' => [
            'x-queue-type' => 'quorum',
            'x-dead-letter-exchange' => $dlx,
            'x-dead-letter-routing-key' => $routingKey,
        ],
    ]);

    $ch = curl_init($url);
    curl_setopt($ch, CURLOPT_CUSTOMREQUEST, 'PUT');
    curl_setopt($ch, CURLOPT_POSTFIELDS, $payload);
    curl_setopt($ch, CURLOPT_RETURNTRANSFER, true);
    curl_setopt($ch, CURLOPT_USERPWD, 'admin:admin_lab');
    curl_setopt($ch, CURLOPT_HTTPHEADER, ['Content-Type: application/json']);
    curl_exec($ch);
    curl_close($ch);
}

/**
 * Wires the shared pool and connector used by every poison test. The pool is
 * stored on the test case so afterEach can close it. $config is the
 * connection-shaped config (queue.connections.* entry); it doubles as the
 * package defaults so the minimal per-test connect config compiles to the
 * same topology the pool was built from.
 */
function connectPoisonQueue($test, $app, array $config, string $source): RabbitMqQueue
{
    $compiled = ConnectionCompiler::compile('rabbit-rs-poison', $config);
    $test->pool = new Pool($compiled['native']);
    $connector = new RabbitMqConnector(
        new NativePoolFactory(createPool: fn (): Pool => $test->pool),
        $config,
    );
    $test->connector = $connector;

    $connectConfig = ['queue' => $source, 'block_for' => 3];
    $app['config']->set('queue.connections.rabbit-rs-poison', $connectConfig);

    return $connector->connect($connectConfig);
}

beforeEach(function () {
    if (! extension_loaded('rabbit_rs')) {
        skip('ext-rabbit_rs is required for integration tests');
    }

    // Declare-mode pools with the default auto delay strategy now provision
    // the rabbit-rs.delayed exchange themselves (issue #97); the lab's stored
    // configure permission only allows amq.* and rabbit-rs-it-* names.
    grantRabbitRsConfigure();
});

afterEach(function () {
    if (isset($this->pool) && ! $this->pool->stats()['closed']) {
        $this->pool->close();
    }
    if (isset($this->cleanupQueues)) {
        foreach ($this->cleanupQueues as $queue) {
            deleteQueue($queue);
        }
    }
    if (isset($this->cleanupExchanges)) {
        foreach ($this->cleanupExchanges as $exchange) {
            deleteExchange($exchange);
        }
    }
});

it('dead-letters an unmarshable delivery when a dead-letter exchange is configured', function () {
    $source = uniqueQueue('rabbit-rs-it-poison-dlx');
    $dlq = uniqueQueue('rabbit-rs-it-poison-dlq');
    $dlx = uniqueQueue('rabbit-rs-it-poison-dlx-ex');
    $this->cleanupQueues = [$source, $dlq];
    $this->cleanupExchanges = [$dlx];

    $config = liveConfig($source);
    $config['dead_letter'] = ['exchange' => $dlx, 'queue' => $dlq, 'routing_key' => null];

    // The declare-mode reconcile defaults the dead-letter routing key to the
    // source queue name; pre-declare with identical arguments so the worker's
    // basic.consume cannot race the quorum queue leader election.
    declareSourceQueueWithDeadLetter($source, $dlx, $source);

    $this->queue = connectPoisonQueue($this, $this->app, $config, $source);
    $this->queue->setContainer($this->app);
    $this->queue->setConnectionName('rabbit-rs-poison');

    // Warm-up pop: waits for the generation that declares the source queue
    // with its dead-letter arguments, the DLX, the DLQ and the binding.
    expect($this->queue->pop())->toBeNull();

    Log::spy();

    $this->queue->pushRaw('this is not json at all', $source);

    // The unmarshable delivery must be settled terminally, not returned.
    expect($this->queue->pop())->toBeNull();
    expect($this->queue->size($source))->toBe(0);

    // Dead-letter routing is asynchronous on the broker: the quorum
    // dead-letterer lands the message after the reject is confirmed, and
    // under CI load that lag reaches seconds (issue #191). Poll with the
    // shared generous deadline — the assertion still demands exactly one
    // dead-lettered message, never fewer.
    expect(waitForQueueSize($this->queue, $dlq, 1))->toBe(1);

    expect($this->queue->pop())->toBeNull();

    Log::shouldHaveReceived('error');
});

it('acknowledges an unmarshable delivery when no dead-letter exchange is configured', function () {
    $source = uniqueQueue('rabbit-rs-it-poison-ack');
    $this->cleanupQueues = [$source];

    $normalized = liveConfig($source);

    $this->queue = connectPoisonQueue($this, $this->app, $normalized, $source);
    $this->queue->setContainer($this->app);
    $this->queue->setConnectionName('rabbit-rs-poison');

    expect($this->queue->pop())->toBeNull();

    Log::spy();

    $this->queue->pushRaw('still not json', $source);

    expect($this->queue->pop())->toBeNull();
    expect($this->queue->size($source))->toBe(0);
    expect($this->queue->pop())->toBeNull();

    Log::shouldHaveReceived('error');
});

it('fails a job that always throws when the maximum number of tries is reached', function () {
    $source = uniqueQueue('rabbit-rs-it-poison-worker');
    $this->cleanupQueues = [$source];

    $normalized = liveConfig($source);

    $this->queue = connectPoisonQueue($this, $this->app, $normalized, $source);
    $this->queue->setContainer($this->app);
    $this->queue->setConnectionName('rabbit-rs-poison');

    $this->app['config']->set('database.connections.poison_failed_jobs', [
        'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
    ]);
    $db = $this->app['db']->connection('poison_failed_jobs');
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
        $this->app['db'], 'poison_failed_jobs', 'failed_jobs',
    ));
    // The worker resolves this connection through the app; registering the
    // exact connect config under the pool's connection name keeps the
    // reverse-lookup name (and thus the compiled worker profile) aligned
    // with the shared pool.
    $this->app['config']->set('queue.connections.rabbit-rs-poison', [
        'driver' => 'rabbit-rs',
        'queue' => $source,
        'block_for' => 3,
    ]);
    $this->app['queue']->extend('rabbit-rs', fn (): RabbitMqConnector => $this->connector);

    $failures = [];
    $this->app['events']->listen(JobFailed::class, function (JobFailed $event) use (&$failures): void {
        $failures[] = $event;
        $this->app['queue.failer']->log(
            $event->connectionName, $event->job->getQueue(), $event->job->getRawBody(), $event->exception,
        );
    });

    $this->queue->push(IntegrationPoisonFailingJob::class, ['test' => 'tries']);

    $worker = $this->app->make('queue.worker');
    // First run: the job fires once, throws, attempts (1) < maxTries (2) → release.
    $worker->runNextJob('rabbit-rs-poison', $source, new WorkerOptions(maxTries: 2));
    // Second run: the redelivered job reports attempts (2) >= maxTries (2) → fail.
    $worker->runNextJob('rabbit-rs-poison', $source, new WorkerOptions(maxTries: 2));

    expect($failures)->toHaveCount(1)
        ->and($failures[0]->job->attempts())->toBe(2)
        ->and($failures[0]->job->isDeleted())->toBeTrue()
        ->and($db->table('failed_jobs')->count())->toBe(1)
        ->and($this->queue->size($source))->toBe(0)
        ->and($this->queue->pop())->toBeNull();
});
