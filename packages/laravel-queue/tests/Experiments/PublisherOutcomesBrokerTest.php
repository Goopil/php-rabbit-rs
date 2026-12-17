<?php

declare(strict_types=1);

use Goopil\RabbitRs\Exception as RabbitException;
use Goopil\RabbitRs\Laravel\Config\ConnectionCompiler;
use Goopil\RabbitRs\Laravel\Support\NativePoolFactory;
use Goopil\RabbitRs\Laravel\Support\RabbitRsConnections;

require_once __DIR__.'/AuditLab.php';

it('surfaces every mandatory return once for a synchronous batch', function (): void {
    if (! extension_loaded('rabbit_rs')) {
        $this->fail('ext-rabbit_rs is required for this experiment');
    }

    payloadAuditBrokerIdentity();
    $prefix = 'rabbit-rs-it-return-'.bin2hex(random_bytes(12));
    $ids = [$prefix.'-1', $prefix.'-2', $prefix.'-3'];
    $routes = [$prefix.'-route-1', $prefix.'-route-2', $prefix.'-route-3'];
    foreach ($routes as $route) {
        expect(payloadAuditRequest('GET', '/queues/'.rawurlencode(ORDERS_VHOST).'/'.rawurlencode($route), null, true))
            ->toBeNull('The test route must not name an existing queue');
    }

    $config = array_merge(liveConfig($routes[0]), [
        'topology_mode' => 'external',
        'flush_interval' => 3_600_000,
    ]);
    $native = ConnectionCompiler::compile('publisher-outcomes-test', $config, RabbitRsConnections::packageDefaults())['native'];
    $factory = new NativePoolFactory;
    $pool = $factory->make($native);

    try {
        foreach ($ids as $index => $id) {
            expect($pool->publish([
                'broker' => 'publisher-outcomes-test',
                'exchange' => '',
                'routing_key' => $routes[$index],
                'payload' => '{}',
                'message_id' => $id,
            ]))->toBe($id);
        }

        try {
            $pool->flush();
            self::fail('The first mandatory return must be reported');
        } catch (RabbitException $exception) {
            expect($exception->getMessage())->toContain($ids[0]);
        }

        $errors = $pool->drainErrors();
        expect(array_column($errors, 'kind'))->toBe(['Returned', 'Returned'])
            ->and(array_column($errors, 'message_id'))->toBe([$ids[1], $ids[2]])
            ->and($pool->drainErrors())->toBe([])
            ->and($pool->stats()['publish_buffered'])->toBe(0);
    } finally {
        $pool->drainErrors();
        $factory->flush();
    }
});
