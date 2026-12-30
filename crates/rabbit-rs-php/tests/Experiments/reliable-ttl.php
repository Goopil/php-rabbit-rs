<?php

declare(strict_types=1);

use Goopil\RabbitRs\Pool;

/*
 * Opt-in, destructive only to a dedicated disposable broker. Create a fresh
 * RabbitMQ 4.2.9 management container specifically for this test, with label
 * rabbit-rs.reliable-ttl-test=<32 random lowercase hex digits>, and publish
 * ports 5672 and 15672 on 127.0.0.1. Use guest/guest and an empty default
 * vhost with no policies. Set RABBIT_RS_TTL_CONTAINER to its full 64-digit
 * Docker ID and RABBIT_RS_TTL_TOKEN to the label value, then run:
 * RABBIT_RS_RUN_RELIABLE_TTL=1 php -d extension=<newly built extension> reliable-ttl.php
 *
 * The script restarts this verified container and retains all its resources;
 * it never creates, removes, or cleans up containers, queues, or volumes.
 * It takes at least four minutes on brokers with a 180-second DLX retry.
 */
if (getenv('RABBIT_RS_RUN_RELIABLE_TTL') !== '1') {
    fwrite(STDERR, "Set RABBIT_RS_RUN_RELIABLE_TTL=1 to run the disposable-broker test.\n");
    exit(2);
}
if (! extension_loaded('rabbit_rs') || ! extension_loaded('curl')) {
    throw new RuntimeException('rabbit_rs and curl extensions are required');
}

function check(bool $condition, string $message): void
{
    if (! $condition) {
        throw new RuntimeException($message);
    }
}

function docker(array $args): string
{
    $process = proc_open(['docker', ...$args], [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
    check(is_resource($process), 'Cannot start Docker');
    $output = stream_get_contents($pipes[1]);
    $error = stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    check(proc_close($process) === 0 && $output !== false, 'Docker failed: '.$error);

    return $output;
}

function request(string $base, string $method, string $path, ?array $data = null): array
{
    $curl = curl_init($base.'/api'.$path);
    curl_setopt_array($curl, [CURLOPT_CUSTOMREQUEST => $method, CURLOPT_RETURNTRANSFER => true,
        CURLOPT_USERPWD => 'guest:guest', CURLOPT_CONNECTTIMEOUT => 3, CURLOPT_TIMEOUT => 10]);
    if ($data !== null) {
        curl_setopt($curl, CURLOPT_POSTFIELDS, json_encode($data, JSON_THROW_ON_ERROR));
        curl_setopt($curl, CURLOPT_HTTPHEADER, ['Content-Type: application/json']);
    }
    $body = curl_exec($curl);
    $status = curl_getinfo($curl, CURLINFO_RESPONSE_CODE);
    check($body !== false, 'Management request failed: '.curl_error($curl));
    return [$status, $body === '' ? null : json_decode($body, true, flags: JSON_THROW_ON_ERROR)];
}

function ownedBroker(string $id, string $token, string $context): array
{
    $info = json_decode(docker(['--context', $context, 'inspect', $id]), true, flags: JSON_THROW_ON_ERROR)[0] ?? [];
    check(($info['Id'] ?? null) === $id && ($info['State']['Running'] ?? false)
        && ($info['Config']['Labels']['rabbit-rs.reliable-ttl-test'] ?? null) === $token,
        'Disposable container identity or label changed');
    check(($info['Config']['Image'] ?? null) === 'rabbitmq:4.2.9-management', 'Unexpected broker image');
    foreach ($info['Mounts'] ?? [] as $mount) {
        check(($mount['Type'] ?? null) === 'volume' && preg_match('/^[a-f0-9]{64}$/', $mount['Name'] ?? '') === 1,
            'Only Docker anonymous volumes are permitted');
    }
    $ports = [];
    foreach (['5672/tcp', '15672/tcp'] as $port) {
        $bindings = $info['NetworkSettings']['Ports'][$port] ?? [];
        check(count($bindings) === 1 && ($bindings[0]['HostIp'] ?? null) === '127.0.0.1'
            && ctype_digit($bindings[0]['HostPort'] ?? ''), 'Broker ports must bind only to loopback');
        $ports[$port] = (int) $bindings[0]['HostPort'];
    }

    return $ports;
}

function brokerMatches(string $id, string $token, string $context, array $ports): void
{
    check(ownedBroker($id, $token, $context) === $ports, 'Broker port mapping changed');
    [$status, $overview] = request('http://127.0.0.1:'.$ports['15672/tcp'], 'GET', '/overview');
    $node = trim(docker(['--context', $context, 'exec', $id, 'rabbitmqctl', 'eval', 'node().']), "'\"\n\r ");
    check($status === 200 && $node !== '' && ($overview['node'] ?? null) === $node
        && ($overview['cluster_name'] ?? null) === $node, 'Management endpoint is not the verified single broker');
}

function noPolicies(string $base): void
{
    foreach (['/policies/%2F', '/operator-policies/%2F'] as $path) {
        [$status, $policies] = request($base, 'GET', $path);
        check($status === 200 && $policies === [], 'A policy may override the requested queue arguments');
    }
}

function waitUntil(callable $condition, int $seconds, string $message): mixed
{
    $end = microtime(true) + $seconds;
    do {
        $result = $condition();
        if ($result) {
            return $result;
        }
        usleep(250_000);
    } while (microtime(true) < $end);
    throw new RuntimeException($message);
}

$id = (string) getenv('RABBIT_RS_TTL_CONTAINER');
$token = (string) getenv('RABBIT_RS_TTL_TOKEN');
check(preg_match('/^[a-f0-9]{64}$/', $id) === 1 && preg_match('/^[a-f0-9]{32}$/', $token) === 1,
    'Provide the full container ID and 32-digit random test token');
foreach (getenv() as $name => $_) {
    check(! str_starts_with($name, 'DOCKER_'), 'Docker environment overrides are forbidden');
}
$context = trim(docker(['context', 'show']));
$contexts = json_decode(docker(['context', 'inspect', $context]), true, flags: JSON_THROW_ON_ERROR);
check(str_starts_with($contexts[0]['Endpoints']['docker']['Host'] ?? '', 'unix:///'), 'Docker must use a local Unix socket');
$ports = ownedBroker($id, $token, $context);
$base = 'http://127.0.0.1:'.$ports['15672/tcp'];
brokerMatches($id, $token, $context, $ports);
noPolicies($base);
[$status, $vhosts] = request($base, 'GET', '/vhosts');
check($status === 200 && array_column($vhosts, 'name') === ['/'], 'Broker must have only the default vhost');
[$status, $queues] = request($base, 'GET', '/queues');
check($status === 200 && $queues === [], 'The disposable vhost must initially contain no queues');
[$status, $connections] = request($base, 'GET', '/connections');
check($status === 200 && $connections === [], 'Disposable broker must have no client connections');
[$status, $exchanges] = request($base, 'GET', '/exchanges/%2F');
check($status === 200 && array_filter($exchanges, static fn (array $exchange): bool =>
    ($exchange['name'] ?? '') !== '' && ! str_starts_with($exchange['name'], 'amq.')) === [],
    'Disposable vhost must not contain application exchanges');

$name = 'rabbit-rs-ttl-'.bin2hex(random_bytes(12));
$exchange = $name.'-exchange';
$queue = $name.'-queue';
$routing = $name.'-route';
fwrite(STDERR, "Test-owned broker and resources will be retained: {$id}, {$name}\n");
foreach (['/exchanges/%2F/'.rawurlencode($exchange), '/queues/%2F/'.rawurlencode($queue)] as $path) {
    [$status] = request($base, 'GET', $path);
    check($status === 404, 'Test resource already exists');
}
brokerMatches($id, $token, $context, $ports);
[$status] = request($base, 'PUT', '/exchanges/%2F/'.rawurlencode($exchange), [
    'type' => 'direct', 'durable' => true, 'auto_delete' => false, 'internal' => false, 'arguments' => new stdClass,
]);
check(in_array($status, [201, 204], true), 'Exchange declaration failed');
brokerMatches($id, $token, $context, $ports);
[$status] = request($base, 'PUT', '/queues/%2F/'.rawurlencode($queue), [
    'durable' => true, 'auto_delete' => false, 'arguments' => new stdClass,
]);
check(in_array($status, [201, 204], true), 'Destination queue declaration failed');
[$status, $bindings] = request($base, 'GET', '/exchanges/%2F/'.rawurlencode($exchange).'/bindings/source');
check($status === 200 && $bindings === [], 'Test exchange must initially have no binding');

$pool = new Pool([
    'brokers' => [['name' => 'default', 'hosts' => [['host' => '127.0.0.1', 'port' => $ports['5672/tcp']]],
        'vhost' => '/', 'credentials' => ['username' => 'guest', 'password' => 'guest'],
        'tls' => ['enabled' => false], 'heartbeat' => 30]],
    'workers' => [], 'topology_mode' => 'external',
    'delay' => ['mode' => 'ttl_reliable', 'buckets' => [1], 'max_buckets' => 1, 'queue_expiry_margin' => 1,
        'reliable' => ['max_messages' => 1, 'max_bytes' => 1048576,
            'destinations' => [['exchange' => $exchange, 'routing_key' => $routing]]]],
]);
$messageId = $name.'-message';
$payload = "reliable-ttl\0".$token;
$message = ['broker' => 'default', 'exchange' => $exchange, 'routing_key' => $routing,
    'payload' => $payload, 'message_id' => $messageId, 'delay_ms' => 1000, 'timeout_ms' => 10000];
$rejected = false;
try {
    $pool->publish([...$message, 'routing_key' => $routing.'-not-allowed']);
} catch (\Goopil\RabbitRs\Exception $error) {
    $rejected = str_contains($error->getMessage(), 'destination is not allowed');
}
check($rejected, 'An unlisted delayed destination must be rejected before admission');
$pool->publish($message);
$pool->flush();
$confirmed = [$messageId => $payload];
$confirmedAt = microtime(true);
[$status, $queues] = request($base, 'GET', '/queues/%2F');
check($status === 200, 'Cannot inspect queues');
$buckets = array_values(array_filter($queues, static fn (array $q): bool =>
    ($q['arguments']['x-dead-letter-exchange'] ?? null) === $exchange));
check(count($buckets) === 1, 'Expected exactly one test bucket');
$bucket = $buckets[0];
$args = $bucket['arguments'];
check(($bucket['durable'] ?? false) && ($args['x-queue-type'] ?? null) === 'quorum'
    && ($args['x-message-ttl'] ?? null) === 1000 && ! array_key_exists('x-expires', $args)
    && ($args['x-dead-letter-routing-key'] ?? null) === $routing
    && ($args['x-dead-letter-strategy'] ?? null) === 'at-least-once'
    && ($args['x-overflow'] ?? null) === 'reject-publish'
    && ($args['x-max-length'] ?? null) === 1 && ($args['x-max-length-bytes'] ?? null) === 1048576,
    'Reliable bucket arguments differ from the required contract');
noPolicies($base);
while (microtime(true) < $confirmedAt + 4) {
    usleep(250_000);
}
$bucketPath = '/queues/%2F/'.rawurlencode($bucket['name']);
waitUntil(function () use ($base, $bucketPath): bool {
    [$status, $state] = request($base, 'GET', $bucketPath);

    return $status === 200 && ($state['messages'] ?? 0) >= 1;
}, 30, 'Message was not observed in the bucket after the legacy expiry');

// The limit may be exceeded briefly; distinguish a broker NACK from a timeout.
$nack = false;
for ($i = 0; $i < 12 && ! $nack; $i++) {
    try {
        $capacityId = $name.'-capacity-'.$i;
        $pool->publish([...$message, 'message_id' => $capacityId]);
        $pool->flush();
        $confirmed[$capacityId] = $payload;
    } catch (\Goopil\RabbitRs\Exception $error) {
        check(str_contains(strtolower($error->getMessage()), 'negatively acknowledged'), 'Capacity test failed without a broker NACK');
        $nack = true;
    }
}
check($nack, 'No rejection observed within twelve additional publishes');
$pool->close();
brokerMatches($id, $token, $context, $ports);
noPolicies($base);
docker(['--context', $context, 'restart', $id]);
$ports = waitUntil(function () use ($id, $token, $context): array|false {
    try {
        $ports = ownedBroker($id, $token, $context);
        brokerMatches($id, $token, $context, $ports);

        return $ports;
    } catch (Throwable) {
        return false;
    }
}, 90, 'Restarted disposable broker did not become ready');
$base = 'http://127.0.0.1:'.$ports['15672/tcp'];
noPolicies($base);
waitUntil(function () use ($base, $bucketPath): bool {
    [$status, $state] = request($base, 'GET', $bucketPath);

    return $status === 200 && ($state['messages'] ?? 0) >= 1;
}, 30, 'Pending work was not observed after restart');
brokerMatches($id, $token, $context, $ports);
[$status] = request($base, 'POST', '/bindings/%2F/e/'.rawurlencode($exchange).'/q/'.rawurlencode($queue),
    ['routing_key' => $routing, 'arguments' => new stdClass]);
check($status === 201, 'Could not restore test-owned binding');
$received = [];
$duplicates = 0;
waitUntil(function () use ($base, $queue, $confirmed, &$received, &$duplicates): bool {
    [$status, $messages] = request($base, 'POST', '/queues/%2F/'.rawurlencode($queue).'/get',
        ['count' => 20, 'ackmode' => 'ack_requeue_false', 'encoding' => 'base64', 'truncate' => 5000000]);
    check($status === 200 && is_array($messages), 'Could not inspect destination');
    foreach ($messages as $message) {
        $messageId = $message['properties']['message_id'] ?? null;
        if (isset($confirmed[$messageId])) {
            check(base64_decode($message['payload'], true) === $confirmed[$messageId], 'Confirmed payload changed');
            if (isset($received[$messageId])) {
                $duplicates++;
            }
            $received[$messageId] = true;
        }
    }
    return count($received) === count($confirmed);
}, 240, 'Not all confirmed publications were observed within the bounded recovery window');
noPolicies($base);
fwrite(STDERR, "PASS; ".count($received)." confirmed identities received, {$duplicates} duplicates observed; resources retained\n");
