<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\Config\ConnectionCompiler;
use Goopil\RabbitRs\Laravel\Support\NativePoolFactory;
use Goopil\RabbitRs\Laravel\Support\RabbitRsConnections;
use Illuminate\Support\Facades\Log;

require_once __DIR__.'/AuditLab.php';

it('reports a mandatory return produced during factory close', function (): void {
    if (! extension_loaded('rabbit_rs')) {
        skip('ext-rabbit_rs is required for this experiment');
    }
    payloadAuditBrokerIdentity();
    $id = 'factory-close-'.bin2hex(random_bytes(12));
    $route = 'rabbit-rs-it-unbound-'.bin2hex(random_bytes(12));
    $config = array_merge(liveConfig($route), [
        'topology_mode' => 'external',
        'flush_interval' => 3600000,
    ]);
    $native = ConnectionCompiler::compile('factory-close-test', $config, RabbitRsConnections::packageDefaults())['native'];
    $factory = new NativePoolFactory;
    $pool = $factory->make($native);
    Log::spy();

    try {
        $pool->publish([
            'broker' => 'factory-close-test',
            'exchange' => '',
            'routing_key' => $route,
            'payload' => '{}',
            'message_id' => $id,
        ]);
        $factory->flush();
        Log::shouldHaveReceived('error')->withArgs(static function (string $message, array $context) use ($id): bool {
            return $message === 'rabbit-rs: publication outcomes retained at pool close'
                && in_array(['kind' => 'Returned', 'message_id_sha256' => hash('sha256', $id)], $context['errors'] ?? [], true);
        })->once();
    } finally {
        $factory->flush();
    }
});
