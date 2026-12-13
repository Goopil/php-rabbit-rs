<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\Jobs\RabbitMqJob;
use PHPUnit\Framework\Assert;

require_once __DIR__.'/DelayExperimentManagement.php';

it('retains a confirmed delayed publication while its binding is temporarily absent', function (string $mode) {
    if (! extension_loaded('rabbit_rs')) {
        $this->fail('ext-rabbit_rs is required for this experiment');
    }
    DelayExperimentManagement::authorize();
    $queueName = 'rabbit-rs-it-delay-accept-'.bin2hex(random_bytes(12));
    $exchange = 'rabbit-rs-it-delay-exchange-'.bin2hex(random_bytes(12));
    $delayedExchange = $exchange.'.delayed';
    $usesTtl = str_starts_with($mode, 'ttl');
    $policyName = $queueName.'-policy';
    $delaySeconds = 30;
    $pool = null;
    $owned = false;
    try {
        foreach (['queues' => $queueName, 'exchanges' => $exchange, 'delayed' => $delayedExchange] as $kind => $name) {
            $type = $kind === 'queues' ? 'queues' : 'exchanges';
            [$status] = DelayExperimentManagement::request('GET', '/api/'.$type.'/'.rawurlencode(ORDERS_VHOST).'/'.rawurlencode($name));
            Assert::assertSame(404, $status, 'Test-owned resource name must not already exist');
        }
        $owned = true;
        [$pool, $queue] = integrationPoolAndQueue(
            $this->app,
            $queueName,
            configOverrides: [
                'exchange' => $exchange,
                'routing_key' => '{queue}',
                'delay' => ['mode' => $usesTtl ? 'ttl' : 'plugin'],
            ],
            connectOverrides: ['block_for' => 1],
            connectionName: 'rabbit-rs-delay-acceptance',
        );
        $controlStarted = hrtime(true);
        $controlId = $queue->later($delaySeconds, 'stdClass', ['control' => true]);
        $pool->flush();
        $vhost = rawurlencode(ORDERS_VHOST);
        $targetExchange = $usesTtl ? $exchange : $delayedExchange;
        if ($mode === 'plugin') {
            [$status] = DelayExperimentManagement::request('POST', '/api/bindings/'.$vhost.'/e/'
                .rawurlencode($targetExchange).'/q/'.rawurlencode($queueName), [
                    'routing_key' => $queueName,
                    'arguments' => new stdClass,
                ]);
            expect($status)->toBe(201, 'The explicit control binding must be created');
        }
        DelayExperimentManagement::binding($targetExchange, $queueName);
        $controlDelayMs = $delaySeconds * 1000;
        if ($usesTtl) {
            $controlBuckets = DelayExperimentManagement::buckets($exchange);
            expect($controlBuckets)->toHaveCount(1);
            $controlDelayMs = $controlBuckets[0]['arguments']['x-message-ttl'] ?? null;
            Assert::assertIsInt($controlDelayMs, 'The TTL bucket must report its effective message TTL');
            Assert::assertGreaterThanOrEqual($delaySeconds * 1000, $controlDelayMs, 'The effective TTL must cover the requested delay');
        }
        Assert::assertLessThan($controlStarted + $controlDelayMs * 1_000_000, hrtime(true), 'Control binding was not confirmed before the earliest possible delivery');
        $deadline = microtime(true) + $controlDelayMs / 1000 + 15;
        $control = null;
        do {
            $control = $queue->pop();
        } while ($control === null && microtime(true) < $deadline);
        expect($control)->toBeInstanceOf(RabbitMqJob::class)
            ->and($control->getJobId())->toBe($controlId);
        $control->delete();

        if ($mode === 'ttl_at_least_once') {
            [$status] = DelayExperimentManagement::request('GET', '/api/policies/'.$vhost.'/'.rawurlencode($policyName));
            Assert::assertSame(404, $status, 'Test-owned policy name must not already exist');
            $buckets = DelayExperimentManagement::buckets($exchange);
            expect($buckets)->toHaveCount(1);
            [$status] = DelayExperimentManagement::request('PUT', '/api/policies/'.$vhost.'/'.rawurlencode($policyName), [
                'pattern' => '^'.preg_quote($buckets[0]['name'], '/').'$',
                'definition' => ['dead-letter-strategy' => 'at-least-once', 'overflow' => 'reject-publish'],
                'priority' => 100,
                'apply-to' => 'quorum_queues',
            ]);
            expect($status)->toBeIn([201, 204], 'The test-scoped at-least-once policy must be accepted');
            $deadline = microtime(true) + 10;
            do {
                $buckets = DelayExperimentManagement::buckets($exchange);
                if (($buckets[0]['effective_policy_definition']['dead-letter-strategy'] ?? null) === 'at-least-once'
                    && ($buckets[0]['effective_policy_definition']['overflow'] ?? null) === 'reject-publish') {
                    break;
                }
                usleep(100_000);
            } while (microtime(true) < $deadline);
            expect($buckets[0]['effective_policy_definition']['dead-letter-strategy'] ?? null)->toBe('at-least-once')
                ->and($buckets[0]['effective_policy_definition']['overflow'] ?? null)->toBe('reject-publish');
        }

        $binding = DelayExperimentManagement::binding($targetExchange, $queueName);
        $publishStarted = hrtime(true);
        $id = $queue->later($delaySeconds, 'stdClass', ['experiment' => $queueName]);
        $pool->flush();
        $publishConfirmed = hrtime(true);
        $effectiveDelayMs = $delaySeconds * 1000;
        fwrite(STDERR, 'Confirmed experiment publication: '
            .json_encode(['mode' => $mode, 'message_id' => $id, 'queue' => $queueName], JSON_THROW_ON_ERROR).PHP_EOL);
        if ($usesTtl) {
            $buckets = DelayExperimentManagement::buckets($exchange);
            expect($buckets)->toHaveCount(1);
            $effectiveDelayMs = $buckets[0]['arguments']['x-message-ttl'] ?? null;
            Assert::assertIsInt($effectiveDelayMs, 'The TTL bucket must report its effective message TTL');
            Assert::assertGreaterThanOrEqual($delaySeconds * 1000, $effectiveDelayMs, 'The effective TTL must cover the requested delay');
        }
        $path = '/api/bindings/'.$vhost.'/e/'.rawurlencode($targetExchange).'/q/'
            .rawurlencode($queueName).'/'.rawurlencode($binding['properties_key']);
        [$status] = DelayExperimentManagement::request('DELETE', $path);
        expect($status)->toBe(204, 'The delayed binding must be removed');
        [$status, $body] = DelayExperimentManagement::request(
            'GET', '/api/exchanges/'.$vhost.'/'.rawurlencode($targetExchange).'/bindings/source',
        );
        expect($status)->toBe(200)
            ->and(array_column(json_decode($body, true, flags: JSON_THROW_ON_ERROR), 'destination'))
            ->not->toContain($queueName);
        Assert::assertLessThan($publishStarted + $effectiveDelayMs * 1_000_000, hrtime(true), 'Binding removal was not confirmed before the earliest possible delivery');

        // Let the confirmed publish reach its due time while the binding is
        // absent, then restore only this test-owned binding through topology.
        $restoreAt = $publishConfirmed + ($effectiveDelayMs + 2000) * 1_000_000;
        while (($remaining = $restoreAt - hrtime(true)) > 0) {
            usleep((int) min(1_000_000, ceil($remaining / 1000)));
        }
        if ($usesTtl) {
            $observed = DelayExperimentManagement::buckets($exchange);
            fwrite(STDERR, 'TTL bucket state before binding restoration: '
                .json_encode($observed, JSON_THROW_ON_ERROR).PHP_EOL);
        }
        [$status] = DelayExperimentManagement::request('POST', '/api/bindings/'.$vhost.'/e/'
            .rawurlencode($targetExchange).'/q/'.rawurlencode($queueName), [
                'routing_key' => $queueName,
                'arguments' => new stdClass,
            ]);
        expect($status)->toBe(201);

        $observationStarted = microtime(true);
        $deadline = $observationStarted + ($mode === 'ttl_at_least_once' ? 90 : 10);
        $received = null;
        $bucketDisappearanceReported = false;
        $lastBucketState = null;
        $nextBucketReport = $observationStarted;
        do {
            $received = $queue->pop();
            if ($mode === 'ttl_at_least_once' && ! $bucketDisappearanceReported) {
                $buckets = DelayExperimentManagement::buckets($exchange);
                if ($buckets === []) {
                    $bucketDisappearanceReported = true;
                    fwrite(STDERR, 'TTL bucket disappeared '
                        .round(microtime(true) - $observationStarted, 3)
                        .' seconds after binding restoration; last state: '
                        .json_encode($lastBucketState, JSON_THROW_ON_ERROR).PHP_EOL);
                } else {
                    $lastBucketState = $buckets[0];
                    if (microtime(true) >= $nextBucketReport) {
                        fwrite(STDERR, 'TTL bucket observation: '
                            .json_encode($lastBucketState, JSON_THROW_ON_ERROR).PHP_EOL);
                        $nextBucketReport = microtime(true) + 10;
                    }
                }
            }
        } while ($received === null && microtime(true) < $deadline);
        expect($received)->toBeInstanceOf(RabbitMqJob::class)
            ->and($received->getJobId())->toBe($id);
        $received->delete();
    } finally {
        if ($pool !== null) {
            $pool->close();
        }
        $vhost = rawurlencode(ORDERS_VHOST);
        if ($owned && $usesTtl) {
            // RabbitMQ 4.2 rejects conditional deletion of quorum queues.
            // Retain the owned topology so pending work cannot be deleted.
            fwrite(STDERR, 'Retained TTL experiment resources: '
                .json_encode(['queue' => $queueName, 'exchange' => $exchange, 'policy' => $mode === 'ttl_at_least_once' ? $policyName : null], JSON_THROW_ON_ERROR).PHP_EOL);
        } elseif ($owned) {
            [$status] = DelayExperimentManagement::request('DELETE', '/api/queues/'.$vhost.'/'.rawurlencode($queueName));
            Assert::assertContains($status, [204, 404], 'Owned queue cleanup failed');
            [$status] = DelayExperimentManagement::request('DELETE', '/api/exchanges/'.$vhost.'/'.rawurlencode($exchange));
            Assert::assertContains($status, [204, 404], 'Owned exchange cleanup failed');
            [$status] = DelayExperimentManagement::request('DELETE', '/api/exchanges/'.$vhost.'/'.rawurlencode($delayedExchange));
            Assert::assertContains($status, [204, 404], 'Owned delayed exchange cleanup failed');
        }
    }
})->with(['plugin', 'ttl', 'ttl_at_least_once']);

it('observes custom delayed routing in declare mode before and after external binding', function () {
    if (! extension_loaded('rabbit_rs')) {
        $this->fail('ext-rabbit_rs is required for this experiment');
    }
    DelayExperimentManagement::authorize();
    $queueName = 'rabbit-rs-it-custom-delay-'.bin2hex(random_bytes(12));
    $exchange = 'rabbit-rs-it-custom-exchange-'.bin2hex(random_bytes(12));
    $delayedExchange = $exchange.'.delayed';
    $vhost = rawurlencode(ORDERS_VHOST);
    $pool = null;
    $owned = false;
    try {
        foreach (['queues' => $queueName, 'exchanges' => $exchange, 'delayed' => $delayedExchange] as $kind => $name) {
            $type = $kind === 'queues' ? 'queues' : 'exchanges';
            [$status] = DelayExperimentManagement::request('GET', '/api/'.$type.'/'.rawurlencode(ORDERS_VHOST).'/'.rawurlencode($name));
            Assert::assertSame(404, $status, 'Test-owned resource name must not already exist');
        }
        $owned = true;
        [$pool, $queue] = integrationPoolAndQueue(
            $this->app,
            $queueName,
            configOverrides: [
                'exchange' => $exchange,
                'routing_key' => '{queue}',
                'delay' => ['mode' => 'plugin'],
            ],
            connectOverrides: ['block_for' => 1],
            connectionName: 'rabbit-rs-custom-delay-evidence',
        );
        $delaySeconds = 30;
        $publishStarted = hrtime(true);
        $id = $queue->later($delaySeconds, 'stdClass', ['control' => true]);
        $pool->flush();
        [$status, $body] = DelayExperimentManagement::request('GET', '/api/exchanges/'.$vhost.'/'.rawurlencode($delayedExchange).'/bindings/source');
        expect($status)->toBe(200);
        $bindings = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
        $matching = array_values(array_filter($bindings, static fn (array $binding): bool => ($binding['destination'] ?? null) === $queueName));
        expect($matching)->toBe([], 'Declare mode did not provision a binding for this custom delayed exchange');

        [$status] = DelayExperimentManagement::request('POST', '/api/bindings/'.$vhost.'/e/'.rawurlencode($delayedExchange).'/q/'.rawurlencode($queueName), [
            'routing_key' => $queueName,
            'arguments' => new stdClass,
        ]);
        expect($status)->toBe(201);
        DelayExperimentManagement::binding($delayedExchange, $queueName);
        Assert::assertLessThan($publishStarted + $delaySeconds * 1_000_000_000, hrtime(true), 'Control binding was not confirmed before the earliest possible delivery');
        $deadline = microtime(true) + $delaySeconds + 15;
        $job = null;
        do {
            $job = $queue->pop();
        } while ($job === null && microtime(true) < $deadline);
        expect($job)->toBeInstanceOf(RabbitMqJob::class)
            ->and($job->getJobId())->toBe($id);
        $job->delete();
    } finally {
        if ($pool !== null) {
            $pool->close();
        }
        if ($owned) {
            [$status] = DelayExperimentManagement::request('DELETE', '/api/queues/'.$vhost.'/'.rawurlencode($queueName));
            Assert::assertContains($status, [204, 404], 'Owned queue cleanup failed');
            [$status] = DelayExperimentManagement::request('DELETE', '/api/exchanges/'.$vhost.'/'.rawurlencode($exchange));
            Assert::assertContains($status, [204, 404], 'Owned exchange cleanup failed');
            [$status] = DelayExperimentManagement::request('DELETE', '/api/exchanges/'.$vhost.'/'.rawurlencode($delayedExchange));
            Assert::assertContains($status, [204, 404], 'Owned delayed exchange cleanup failed');
        }
    }
});
