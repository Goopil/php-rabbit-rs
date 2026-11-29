<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;
use Illuminate\Queue\Events\JobFailed;
use Illuminate\Queue\Failed\DatabaseUuidFailedJobProvider;
use Illuminate\Queue\WorkerOptions;

/** Make management API errors explicit rather than treating them as empty queues. */
function payloadAuditRequest(string $method, string $path, ?array $data = null, bool $allowNotFound = false): mixed
{
    $ch = curl_init('http://127.0.0.1:15672/api'.$path);
    curl_setopt_array($ch, [
        CURLOPT_CUSTOMREQUEST => $method,
        CURLOPT_RETURNTRANSFER => true,
        CURLOPT_USERPWD => 'admin:admin_lab',
        CURLOPT_CONNECTTIMEOUT => 5,
        CURLOPT_TIMEOUT => 10,
    ]);
    if ($data !== null) {
        curl_setopt($ch, CURLOPT_POSTFIELDS, json_encode($data, JSON_THROW_ON_ERROR));
        curl_setopt($ch, CURLOPT_HTTPHEADER, ['Content-Type: application/json']);
    }
    $body = curl_exec($ch);
    $error = curl_error($ch);
    $status = curl_getinfo($ch, CURLINFO_HTTP_CODE);
    curl_close($ch);
    if ($allowNotFound && $status === 404) {
        return null;
    }
    if ($body === false || $status < 200 || $status >= 300) {
        throw new RuntimeException("Management {$method} {$path} failed: HTTP {$status}, {$error}, {$body}");
    }

    return $body === '' ? null : json_decode($body, true, flags: JSON_THROW_ON_ERROR);
}

function payloadAuditQueuePath(string $queue): string
{
    return '/queues/'.rawurlencode(ORDERS_VHOST).'/'.rawurlencode($queue);
}

function payloadAuditGet(string $queue): array
{
    $result = payloadAuditRequest('POST', payloadAuditQueuePath($queue).'/get', [
        'count' => 1,
        'ackmode' => 'ack_requeue_true',
        'encoding' => 'auto',
        'truncate' => 50000,
    ]);
    if (! is_array($result) || ! array_is_list($result)) {
        throw new RuntimeException('Invalid management get response');
    }

    return $result;
}

function payloadAuditSeed(string $queue, string $id): void
{
    $result = payloadAuditRequest('POST', '/exchanges/'.rawurlencode(ORDERS_VHOST).'/amq.default/publish', [
        'properties' => ['message_id' => $id],
        'routing_key' => $queue,
        'payload' => '{}',
        'payload_encoding' => 'string',
    ]);
    expect($result['routed'] ?? null)->toBeTrue();
}

/** Run a Docker command without invoking a shell. */
function payloadAuditDocker(array $arguments): string
{
    $pipes = [];
    $process = proc_open(array_merge(['docker'], $arguments), [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
    if (! is_resource($process)) {
        throw new RuntimeException('Could not start docker');
    }
    $output = stream_get_contents($pipes[1]);
    $error = stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    $exit = proc_close($process);
    if ($exit !== 0 || $output === false) {
        throw new RuntimeException("Docker command failed with exit {$exit}: {$error}");
    }

    return $output;
}

/** Verify the explicitly authorized local lab before changing broker resources. */
function payloadAuditBrokerIdentity(?string $expectedId = null): string
{
    $container = getenv('PAYLOAD_AUDIT_CONTAINER');
    if ($container !== 'rabbitrs-audit-7f3e-rabbitmq-1-1') {
        throw new RuntimeException('Set PAYLOAD_AUDIT_CONTAINER to the explicitly authorized audit container');
    }
    $inspection = json_decode(payloadAuditDocker(['inspect', $container]), true, flags: JSON_THROW_ON_ERROR);
    $info = $inspection[0] ?? [];
    $id = $info['Id'] ?? null;
    $labels = $info['Config']['Labels'] ?? [];
    if (! is_string($id) || ! preg_match('/^[a-f0-9]{64}$/', $id)
        || ($expectedId !== null && $id !== $expectedId)
        || ($info['State']['Running'] ?? false) !== true
        || ($labels['com.docker.compose.project'] ?? null) !== 'rabbitrs-audit-7f3e'
        || ($labels['com.docker.compose.service'] ?? null) !== 'rabbitmq-1') {
        throw new RuntimeException('Audit container identity, status, or Compose labels do not match');
    }
    foreach (['15672/tcp' => '15672', '5672/tcp' => '5672'] as $port => $hostPort) {
        $bindings = $info['NetworkSettings']['Ports'][$port] ?? [];
        $matches = array_filter($bindings, static fn ($binding): bool => in_array($binding['HostIp'] ?? null, ['127.0.0.1', '0.0.0.0'], true)
            && ($binding['HostPort'] ?? null) === $hostPort
        );
        if ($matches === []) {
            throw new RuntimeException("Audit container does not publish {$port} on 127.0.0.1:{$hostPort}");
        }
    }
    $overview = payloadAuditRequest('GET', '/overview');
    $node = trim(payloadAuditDocker(['exec', $id, 'rabbitmqctl', 'eval', 'node().']));
    $node = trim($node, "'\"\n\r ");
    if ($node === '' || ! is_array($overview) || ($overview['node'] ?? null) !== $node) {
        throw new RuntimeException('Management API and audit container report different RabbitMQ nodes');
    }

    return $id;
}

/** Read live broker counters via rabbitmqctl. */
function payloadAuditBrokerCounters(string $queue): array
{
    $container = getenv('PAYLOAD_AUDIT_CONTAINER');
    if ($container !== 'rabbitrs-audit-7f3e-rabbitmq-1-1') {
        throw new RuntimeException('Set PAYLOAD_AUDIT_CONTAINER to the explicitly authorized audit container');
    }
    $output = payloadAuditDocker([
        'exec', $container, 'rabbitmqctl', 'list_queues', '-p', ORDERS_VHOST,
        'name', 'consumers', 'messages_unacknowledged', '--silent',
    ]);
    $matches = [];
    foreach (explode("\n", $output) as $line) {
        $parts = explode("\t", trim($line));
        if (($parts[0] ?? null) === $queue) {
            $matches[] = $parts;
        }
    }
    if (count($matches) !== 1 || count($matches[0]) !== 3
        || ! ctype_digit($matches[0][1]) || ! ctype_digit($matches[0][2])) {
        throw new RuntimeException('Broker queue counters are absent or invalid');
    }

    return [(int) $matches[0][1], (int) $matches[0][2]];
}

/** Require broker counters, then wait until the consumer and in-flight work are gone. */
function payloadAuditWaitForBrokerClose(string $queue): void
{
    $deadline = microtime(true) + 30;
    do {
        [$consumers, $unacknowledged] = payloadAuditBrokerCounters($queue);
        if ($consumers === 0 && $unacknowledged === 0) {
            return;
        }
        usleep(100_000);
    } while (microtime(true) < $deadline);

    throw new RuntimeException('Broker did not clear consumers and unacknowledged messages before the deadline');
}

beforeEach(function (): void {
    if (! extension_loaded('rabbit_rs')) {
        skip('ext-rabbit_rs is required for integration tests');
    }
    $this->payloadAuditContainerId = payloadAuditBrokerIdentity();
    $queueName = 'rabbit-rs-it-payload-audit-'.bin2hex(random_bytes(12));
    $this->payloadAuditPool = null;
    // Also clean up if creation succeeded but its HTTP response was lost.
    $this->payloadAuditQueue = $queueName;
    payloadAuditRequest('PUT', payloadAuditQueuePath($queueName), [
        'durable' => true,
        'arguments' => ['x-queue-type' => 'quorum'],
    ]);
    [$this->payloadAuditPool, $this->payloadAuditDriver] = integrationPoolAndQueue(
        $this->app,
        $this->payloadAuditQueue,
        configOverrides: ['topology_mode' => 'external'],
        connectOverrides: ['block_for' => 3],
        connectionName: 'payload-audit-'.bin2hex(random_bytes(8)),
    );
});

afterEach(function (): void {
    try {
        if (isset($this->payloadAuditPool)) {
            $this->payloadAuditPool->close();
        }
    } finally {
        if (isset($this->payloadAuditQueue)) {
            try {
                payloadAuditBrokerIdentity($this->payloadAuditContainerId);
            } catch (Throwable $exception) {
                throw new RuntimeException("Audit queue {$this->payloadAuditQueue} was not deleted: broker identity verification failed", previous: $exception);
            }
            payloadAuditRequest('DELETE', payloadAuditQueuePath($this->payloadAuditQueue), allowNotFound: true);
        }
    }
});

it('requeues an unacknowledged control when the native pool closes', function (): void {
    $id = 'control-'.bin2hex(random_bytes(8));
    payloadAuditSeed($this->payloadAuditQueue, $id);
    $job = $this->payloadAuditDriver->pop($this->payloadAuditQueue);
    expect($job)->toBeInstanceOf(RabbitMqJob::class)
        ->and($job->getJobId())->toBe($id);
    $this->payloadAuditPool->close();
    $this->payloadAuditPool = null;
    payloadAuditWaitForBrokerClose($this->payloadAuditQueue);

    $deadline = microtime(true) + 30;
    do {
        $messages = payloadAuditGet($this->payloadAuditQueue);
        if ($messages !== []) {
            break;
        }
        usleep(100_000);
    } while (microtime(true) < $deadline);
    expect($messages)->toHaveCount(1)
        ->and($messages[0]['payload'])->toBe('{}')
        ->and($messages[0]['properties']['message_id'])->toBe($id);
});

it('characterizes Worker process and a failed provider listener for a raw payload without uuid', function (): void {
    $this->app['config']->set('database.connections.payload_audit', [
        'driver' => 'sqlite', 'database' => ':memory:', 'prefix' => '',
    ]);
    $db = $this->app['db'];
    $db->connection('payload_audit')->getSchemaBuilder()->create('failed_jobs', function ($table): void {
        $table->id();
        $table->string('uuid')->unique();
        $table->text('connection');
        $table->text('queue');
        $table->longText('payload');
        $table->longText('exception');
        $table->timestamp('failed_at');
    });
    $provider = new DatabaseUuidFailedJobProvider($db, 'payload_audit', 'failed_jobs');
    $originalFailure = null;
    $this->app['events']->listen(JobFailed::class, static function ($event) use ($provider, &$originalFailure): void {
        $originalFailure = $event->exception;
        $provider->log($event->connectionName, $event->job->getQueue(), $event->job->getRawBody(), $event->exception);
    });

    $id = 'failure-'.bin2hex(random_bytes(8));
    payloadAuditSeed($this->payloadAuditQueue, $id);
    $job = $this->payloadAuditDriver->pop($this->payloadAuditQueue);
    expect($job)->toBeInstanceOf(RabbitMqJob::class)
        ->and($job->getRawBody())->toBe('{}')
        ->and($job->getJobId())->toBe($id)
        ->and($job->attempts())->toBe(1);
    $baseline = $this->payloadAuditPool->stats()['acks_total'];
    $failure = null;
    try {
        $this->app->make('queue.worker')->process($job->getConnectionName(), $job, new WorkerOptions(maxTries: 1));
    } catch (Throwable $exception) {
        $failure = $exception;
    }
    expect($failure)->toBeInstanceOf(ErrorException::class)
        ->and($failure->getMessage())->toContain('uuid')
        ->and($originalFailure)->toBeInstanceOf(ErrorException::class)
        ->and($originalFailure->getMessage())->toContain('job')
        ->and($db->connection('payload_audit')->table('failed_jobs')->count())->toBe(0)
        ->and($job->isDeleted())->toBeTrue();

    $deadline = microtime(true) + 30;
    do {
        $acks = $this->payloadAuditPool->stats()['acks_total'];
        if ($acks > $baseline) {
            break;
        }
        usleep(100_000);
    } while (microtime(true) < $deadline);
    // This metric records a successful native transport operation. AMQP ACKs
    // do not receive broker confirmations; inspect the broker separately.
    expect($acks)->toBe($baseline + 1);
    $this->payloadAuditPool->close();
    $this->payloadAuditPool = null;
    payloadAuditWaitForBrokerClose($this->payloadAuditQueue);
    // Absence is observed only over this bounded window after broker closure.
    $deadline = microtime(true) + 3;
    do {
        expect(payloadAuditGet($this->payloadAuditQueue))->toBe([]);
        usleep(100_000);
    } while (microtime(true) < $deadline);
});
