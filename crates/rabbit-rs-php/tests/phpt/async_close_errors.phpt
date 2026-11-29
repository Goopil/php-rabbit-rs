--TEST--
Close retains two asynchronously failed publications for drainErrors
--FILE--
<?php
$pool = Goopil\RabbitRs\testing_pool([
    'brokers' => [[
        'name' => 'default',
        'hosts' => [['host' => '127.0.0.1', 'port' => 5672]],
        'vhost' => '/',
        'credentials' => ['username' => 'guest', 'password' => 'secret'],
        'tls' => ['enabled' => false],
        'heartbeat' => 30,
    ]],
    'workers' => [],
    'topology_mode' => 'external',
], [
    'buffer_flush_threshold' => 1,
    'publication_outcomes' => ['pending', 'pending'],
]);
foreach (['first', 'second'] as $id) {
    $pool->publish([
        'broker' => 'default',
        'exchange' => 'jobs',
        'routing_key' => 'default',
        'payload' => 'payload',
        'message_id' => $id,
        'timeout_ms' => 1500,
    ]);
}
$pool->close();
$ids = array_column($pool->drainErrors(), 'message_id');
sort($ids);
echo implode(',', $ids), "\n";
?>
--EXPECT--
first,second
