<?php

declare(strict_types=1);

use Goopil\RabbitRs\Delivery;
use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;

require_once __DIR__.'/AuditLab.php';

it('characterizes immediate retry attempts without a broker or application count assumption', function (string $queueKind, ?int $applicationAttempt): void {
    if (! extension_loaded('rabbit_rs')) {
        $this->fail('ext-rabbit_rs is required for this experiment');
    }

    $brokerId = payloadAuditBrokerIdentity();
    $queueName = 'rabbit-rs-it-retry-attempts-'.bin2hex(random_bytes(12));
    $queuePath = '/queues/'.rawurlencode(ORDERS_VHOST).'/'.rawurlencode($queueName);
    $pool = null;
    $owned = false;
    try {
        expect(payloadAuditRequest('GET', $queuePath, allowNotFound: true))->toBeNull();
        // The randomly named queue did not exist on the verified audit broker.
        // Mark it owned before PUT so a successful request with a lost response
        // still receives cleanup; no pre-existing resource can be deleted.
        $owned = true;
        payloadAuditRequest('PUT', $queuePath, [
            'durable' => true,
            'arguments' => ['x-queue-type' => $queueKind],
        ]);
        [$pool, $queue] = integrationPoolAndQueue(
            $this->app,
            $queueName,
            configOverrides: ['topology_mode' => 'external', 'queue_type' => $queueKind],
            connectOverrides: ['block_for' => 1],
            connectionName: 'attempt-audit-'.bin2hex(random_bytes(8)),
        );

        $id = 'attempt-'.bin2hex(random_bytes(8));
        $properties = ['message_id' => $id];
        if ($applicationAttempt !== null) {
            $properties['headers'] = ['x-rabbit-rs-attempts' => $applicationAttempt];
        }
        $published = payloadAuditRequest('POST', '/exchanges/'.rawurlencode(ORDERS_VHOST).'/amq.default/publish', [
            'properties' => $properties,
            'routing_key' => $queueName,
            'payload' => '{}',
            'payload_encoding' => 'string',
        ]);
        expect($published['routed'] ?? null)->toBeTrue();

        $attempts = [];
        for ($iteration = 0; $iteration < 5; $iteration++) {
            $deadline = hrtime(true) + 15_000_000_000;
            do {
                $job = $queue->pop($queueName);
            } while ($job === null && hrtime(true) < $deadline);
            expect($job)->toBeInstanceOf(RabbitMqJob::class)
                ->and($job->getJobId())->toBe($id)
                ->and($job->getRawBody())->toBe('{}');
            $attempts[] = $job->attempts();
            if ($iteration < 4) {
                $job->release(0);
            } else {
                $job->delete();
            }
        }
        fwrite(STDERR, json_encode([
            'queue_kind' => $queueKind,
            'application_attempt' => $applicationAttempt,
            'message_id' => $id,
            'attempts' => $attempts,
        ], JSON_THROW_ON_ERROR).PHP_EOL);

        $expected = match ([$queueKind, $applicationAttempt]) {
            ['classic', null] => [1, 2, 2, 2, 2],
            ['classic', 5], ['quorum', 5] => [5, 5, 5, 5, 5],
            ['quorum', null] => [1, 2, 3, 4, 5],
        };
        expect($attempts)->toBe($expected);
    } finally {
        if ($pool !== null) {
            $pool->close();
        }
        if ($owned) {
            payloadAuditBrokerIdentity($brokerId);
            payloadAuditRequest('DELETE', $queuePath, allowNotFound: true);
        }
    }
})->with([
    ['classic', null],
    ['classic', 5],
    ['quorum', null],
    ['quorum', 5],
]);

it('observes attempt headers after an actual ttl dead-letter transfer and quorum redelivery', function (): void {
    if (! extension_loaded('rabbit_rs')) {
        $this->fail('ext-rabbit_rs is required for this experiment');
    }

    $brokerId = payloadAuditBrokerIdentity();
    $name = 'rabbit-rs-it-retry-ttl-'.bin2hex(random_bytes(12));
    $vhost = rawurlencode(ORDERS_VHOST);
    $queuePath = '/queues/'.$vhost.'/'.rawurlencode($name);
    $exchangePath = '/exchanges/'.$vhost.'/'.rawurlencode($name);
    $pool = null;
    $owned = false;
    try {
        expect(payloadAuditRequest('GET', $queuePath, allowNotFound: true))->toBeNull()
            ->and(payloadAuditRequest('GET', $exchangePath, allowNotFound: true))->toBeNull();
        $owned = true;
        payloadAuditRequest('PUT', $queuePath, [
            'durable' => true,
            'arguments' => ['x-queue-type' => 'quorum'],
        ]);
        payloadAuditRequest('PUT', $exchangePath, ['type' => 'direct', 'durable' => true]);
        payloadAuditRequest('POST', '/bindings/'.$vhost.'/e/'.rawurlencode($name).'/q/'.rawurlencode($name), [
            'routing_key' => $name,
            'arguments' => new stdClass,
        ]);

        $connectionName = 'attempt-ttl-audit-'.bin2hex(random_bytes(8));
        [$pool] = integrationPoolAndQueue(
            $this->app,
            $name,
            configOverrides: [
                'topology_mode' => 'external',
                'exchange' => $name,
                'routing_key' => '{queue}',
                'delay' => ['mode' => 'ttl', 'buckets' => [1], 'max_buckets' => 1, 'queue_expiry_margin' => 60],
            ],
            connectionName: $connectionName,
        );
        $id = 'ttl-attempt-'.bin2hex(random_bytes(8));
        expect($pool->publish([
            'broker' => $connectionName,
            'exchange' => $name,
            'routing_key' => $name,
            'payload' => '{}',
            'message_id' => $id,
            'headers' => ['x-rabbit-rs-attempts' => 5],
        ]))->toBe($id);
        $pool->flush();
        $consumer = $pool->consumer($connectionName);

        $next = static function () use ($consumer): Delivery {
            $deadline = hrtime(true) + 30_000_000_000;
            do {
                $delivery = $consumer->next(1000);
                $errors = $consumer->drainErrors();
                if ($errors !== []) {
                    throw new RuntimeException('Consumer settlement failed: '.json_encode($errors, JSON_THROW_ON_ERROR));
                }
            } while ($delivery === null && hrtime(true) < $deadline);
            expect($delivery)->toBeInstanceOf(Delivery::class);

            return $delivery;
        };
        $first = $next();
        $firstMetadata = $first->metadata();
        expect($firstMetadata['message_id'])->toBe($id)
            ->and($firstMetadata['attempts'])->toBe(5);
        $first->release(1000);

        $afterTtl = $next();
        $ttlMetadata = $afterTtl->metadata();
        expect($ttlMetadata['message_id'])->toBe($id)
            ->and($ttlMetadata['attempts'])->toBe(6)
            ->and($ttlMetadata['headers']['x-rabbit-rs-attempts'] ?? null)->toBe(6)
            ->and($ttlMetadata['headers']['x-death'][0]['reason'] ?? null)->toBe('expired')
            ->and($ttlMetadata['headers']['x-death'][0]['queue'] ?? '')->toStartWith('rabbit-rs.delay.');
        $afterTtl->release(0);

        $redelivery = $next();
        $redeliveryMetadata = $redelivery->metadata();
        expect($redeliveryMetadata['message_id'])->toBe($id)
            ->and($redeliveryMetadata['headers']['x-rabbit-rs-attempts'] ?? null)->toBe(6)
            ->and($redeliveryMetadata['headers']['x-delivery-count'] ?? null)->toBe(1)
            ->and($redeliveryMetadata['attempts'])->toBe(6);
        fwrite(STDERR, json_encode([
            'queue' => $name,
            'message_id' => $id,
            'first' => $firstMetadata,
            'after_ttl' => $ttlMetadata,
            'after_immediate_requeue' => $redeliveryMetadata,
        ], JSON_THROW_ON_ERROR).PHP_EOL);
        $redelivery->ack();
    } finally {
        if ($pool !== null) {
            $pool->close();
        }
        if ($owned) {
            // TTL buckets cannot be conditionally deleted on this broker.
            // Preserve all unique resources for inspection rather than delete
            // a queue or exchange while a confirmed transfer may be pending.
            payloadAuditBrokerIdentity($brokerId);
            fwrite(STDERR, 'Retained owned retry TTL resources: '.json_encode(['queue' => $name, 'exchange' => $name], JSON_THROW_ON_ERROR).PHP_EOL);
        }
    }
});
