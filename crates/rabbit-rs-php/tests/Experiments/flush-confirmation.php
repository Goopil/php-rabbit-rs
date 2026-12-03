<?php

declare(strict_types=1);
use Goopil\RabbitRs\Exception;
use Goopil\RabbitRs\Pool;

// Opt in: RABBIT_RS_RUN_FLUSH_EXPERIMENT=1 php -d extension=<built extension> this-file
if (getenv('RABBIT_RS_RUN_FLUSH_EXPERIMENT') !== '1') {
    fwrite(STDERR, "Set RABBIT_RS_RUN_FLUSH_EXPERIMENT=1 to use the local lab.\n");
    exit(2);
}
if (! extension_loaded('rabbit_rs')) {
    throw new RuntimeException('rabbit_rs extension is required');
}

function request(string $base, string $method, string $path, ?array $payload = null): array
{
    $curl = curl_init($base.$path);
    curl_setopt_array($curl, [
        CURLOPT_CUSTOMREQUEST => $method,
        CURLOPT_RETURNTRANSFER => true,
        CURLOPT_TIMEOUT => 3,
    ]);
    if ($base === 'http://127.0.0.1:15672') {
        curl_setopt($curl, CURLOPT_USERPWD, 'admin:admin_lab');
    }
    if ($payload !== null) {
        curl_setopt($curl, CURLOPT_POSTFIELDS, json_encode($payload, JSON_THROW_ON_ERROR));
        curl_setopt($curl, CURLOPT_HTTPHEADER, ['Content-Type: application/json']);
    }
    $body = curl_exec($curl);
    $status = curl_getinfo($curl, CURLINFO_RESPONSE_CODE);
    $error = curl_error($curl);
    if ($body === false) {
        throw new RuntimeException("HTTP request failed: $error");
    }

    return [$status, $body];
}

function requireCondition(bool $condition, string $message): void
{
    if (! $condition) {
        throw new RuntimeException($message);
    }
}

function docker(array $arguments): string
{
    $process = proc_open(['docker', ...$arguments], [1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
    requireCondition(is_resource($process), 'Could not start Docker');
    $output = stream_get_contents($pipes[1]);
    $error = stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    $status = proc_close($process);
    requireCondition($status === 0 && $output !== false, 'Docker failed: '.$error);

    return $output;
}

function labIdentity(?array $expected = null): array
{
    $ids = [];
    foreach ([
        'rabbitmq-1' => ['rabbitrs-audit-7f3e-rabbitmq-1-1', ['5672/tcp' => '5672', '15672/tcp' => '15672']],
        'toxiproxy' => ['rabbitrs-audit-7f3e-toxiproxy-1', ['8474/tcp' => '18474'] + array_combine(array_map(fn ($port) => "$port/tcp", range(24504, 24509)), array_map(strval(...), range(24504, 24509)))],
    ] as $service => [$name, $ports]) {
        $info = json_decode(docker(['inspect', $name]), true, flags: JSON_THROW_ON_ERROR)[0] ?? [];
        $id = $info['Id'] ?? null;
        $labels = $info['Config']['Labels'] ?? [];
        requireCondition(is_string($id) && preg_match('/^[a-f0-9]{64}$/', $id) === 1
            && ($expected === null || ($expected[$service] ?? null) === $id)
            && ($info['State']['Running'] ?? false) === true
            && ($labels['com.docker.compose.project'] ?? null) === 'rabbitrs-audit-7f3e'
            && ($labels['com.docker.compose.service'] ?? null) === $service, 'Lab container identity changed: '.$service);
        foreach ($ports as $containerPort => $hostPort) {
            $bindings = $info['NetworkSettings']['Ports'][$containerPort] ?? [];
            requireCondition(array_filter($bindings, fn ($binding) => in_array($binding['HostIp'] ?? null, ['127.0.0.1', '0.0.0.0'], true) && ($binding['HostPort'] ?? null) === $hostPort) !== [], 'Lab port mismatch: '.$containerPort);
        }
        $ids[$service] = $id;
    }
    [$status, $body] = request(PROXY_API, 'GET', '/proxies/rabbitmq-1');
    requireCondition($status === 200 && (json_decode($body, true, flags: JSON_THROW_ON_ERROR)['upstream'] ?? null) === 'rabbitmq-1:5672', 'Foreign Toxiproxy');
    [$status, $body] = request(MANAGEMENT_API, 'GET', '/api/overview');
    $overview = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
    $node = trim(docker(['exec', $ids['rabbitmq-1'], 'rabbitmqctl', 'eval', 'node().']), "'\"\n\r ");
    requireCondition($status === 200 && $node === 'rabbit@rabbitmq-1' && ($overview['node'] ?? null) === $node && ($overview['cluster_name'] ?? null) === $node, 'Foreign RabbitMQ lab');

    return $ids;
}

const PROXY_API = 'http://127.0.0.1:18474';
const MANAGEMENT_API = 'http://127.0.0.1:15672';
$identity = labIdentity();

$suffix = bin2hex(random_bytes(10));
$proxyName = 'flush-experiment-'.$suffix;
$queueName = 'rabbit-rs-it-flush-'.$suffix;
$proxyPath = '/proxies/'.$proxyName;
$queuePath = '/api/queues/'.rawurlencode('/orders-eu').'/'.rawurlencode($queueName);
$proxyOwned = false;
$queueOwned = false;
$toxicOwned = false;
$pool = null;
$failure = null;
$cleanupErrors = [];
try {
    [$status] = request(PROXY_API, 'GET', $proxyPath);
    requireCondition($status === 404, 'Proxy name is already in use');
    $proxyOwned = true;
    foreach (range(24504, 24509) as $port) {
        labIdentity($identity);
        [$status] = request(PROXY_API, 'POST', '/proxies', [
            'name' => $proxyName, 'listen' => '0.0.0.0:'.$port,
            'upstream' => 'rabbitmq-1:5672', 'enabled' => true,
        ]);
        if ($status === 200 || $status === 201) {
            break;
        }
        [$existing] = request(PROXY_API, 'GET', $proxyPath);
        requireCondition($existing === 404, 'Proxy creation returned an unexpected status');
    }
    requireCondition($status === 200 || $status === 201, 'No isolated proxy port available');
    [$status] = request(MANAGEMENT_API, 'GET', $queuePath);
    requireCondition($status === 404, 'Queue name is already in use');
    labIdentity($identity);
    $queueOwned = true;
    [$status] = request(MANAGEMENT_API, 'PUT', $queuePath, [
        'durable' => true, 'arguments' => ['x-queue-type' => 'quorum'],
    ]);
    requireCondition($status === 201, 'Test queue creation failed');

    $pool = new Pool([
        'brokers' => [[
            'name' => 'default', 'hosts' => [['host' => '127.0.0.1', 'port' => $port]],
            'vhost' => '/orders-eu', 'credentials' => ['username' => 'rabbit_rs', 'password' => 'rabbit_rs_lab'],
            'tls' => ['enabled' => false], 'heartbeat' => 60,
        ]],
        'workers' => [], 'topology_mode' => 'external',
        'publisher' => ['flush_interval' => 0, 'confirm_timeout' => 15000],
    ]);
    $message = static fn (string $id): array => [
        'broker' => 'default', 'exchange' => '', 'routing_key' => $queueName,
        'payload' => $id, 'message_id' => $id, 'timeout_ms' => 15000,
    ];
    $pool->publish($message('baseline-'.$suffix));
    $pool->flush();
    [$status, $body] = request(MANAGEMENT_API, 'POST', $queuePath.'/get', [
        'count' => 1, 'ackmode' => 'ack_requeue_false', 'encoding' => 'auto', 'truncate' => 50000,
    ]);
    $baselineMessage = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
    requireCondition($status === 200 && ($baselineMessage[0]['payload'] ?? null) === 'baseline-'.$suffix, 'Baseline message was not confirmed and delivered');
    $baseline = $pool->stats();

    $toxicPath = $proxyPath.'/toxics/hold-'.$suffix;
    [$status] = request(PROXY_API, 'GET', $toxicPath);
    requireCondition($status === 404, 'Toxic name is already in use');
    labIdentity($identity);
    $toxicOwned = true;
    [$status] = request(PROXY_API, 'POST', $proxyPath.'/toxics', [
        'name' => 'hold-'.$suffix, 'type' => 'timeout', 'stream' => 'downstream',
        'toxicity' => 1.0, 'attributes' => ['timeout' => 0],
    ]);
    requireCondition($status === 200 || $status === 201, 'Could not install timeout toxic');
    [$status, $body] = request(PROXY_API, 'GET', $toxicPath);
    $toxic = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
    requireCondition($status === 200 && ($toxic['type'] ?? null) === 'timeout' && ($toxic['stream'] ?? null) === 'downstream' && ($toxic['attributes']['timeout'] ?? null) === 0, 'Timeout toxic did not match');

    $started = hrtime(true);
    $pool->publish($message('target-'.$suffix));
    $deadline = $started + 5_000_000_000;
    do {
        [$status, $body] = request(MANAGEMENT_API, 'POST', $queuePath.'/get', [
            'count' => 1, 'ackmode' => 'ack_requeue_true', 'encoding' => 'auto', 'truncate' => 50000,
        ]);
        requireCondition($status === 200, 'Queue observation failed');
        $messages = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
        if ($messages !== []) {
            break;
        }
        usleep(20_000);
    } while (hrtime(true) < $deadline);
    requireCondition(($messages[0]['payload'] ?? null) === 'target-'.$suffix, 'Broker did not receive the target publication');
    $beforeFlush = $pool->stats();
    requireCondition($beforeFlush['publishes_total'] > $baseline['publishes_total'], 'Target was not transmitted');
    requireCondition($beforeFlush['confirmations_total'] === $baseline['confirmations_total'], 'Target already confirmed');
    requireCondition(hrtime(true) - $started < 7_000_000_000, 'Insufficient deadline remains to test the barrier');
    fwrite(STDOUT, "Broker received target; its confirmation is outstanding.\n");

    $caught = null;
    try {
        $pool->flush();
    } catch (Exception $error) {
        $caught = $error;
    }
    requireCondition($caught !== null, 'flush returned success while target was unconfirmed');
    requireCondition(str_contains(strtolower($caught->getMessage()), 'timed out') || str_contains(strtolower($caught->getMessage()), 'deadline'), 'flush raised an unexpected error: '.$caught->getMessage());
    fwrite(STDOUT, "PASS: flush raised the confirmation deadline failure.\n");
} catch (Throwable $error) {
    $failure = $error;
} finally {
    if ($toxicOwned) {
        try {
            labIdentity($identity);
            [$status] = request(PROXY_API, 'GET', $toxicPath);
            if ($status === 200) {
                [$status] = request(PROXY_API, 'DELETE', $toxicPath);
                requireCondition($status === 204, 'Toxic deletion failed');
            } else {
                requireCondition($status === 404, 'Toxic lookup failed');
            }
            [$status] = request(PROXY_API, 'GET', $toxicPath);
            requireCondition($status === 404, 'Toxic remains after deletion');
        } catch (Throwable $error) {
            $cleanupErrors[] = $error->getMessage();
        }
    }
    if ($pool !== null) {
        try {
            $pool->close();
        } catch (Throwable $error) {
            $cleanupErrors[] = 'Pool close: '.$error->getMessage();
        }
    }
    if ($queueOwned) {
        try {
            labIdentity($identity);
            [$status] = request(MANAGEMENT_API, 'GET', $queuePath);
            if ($status === 200) {
                [$status] = request(MANAGEMENT_API, 'DELETE', $queuePath);
                requireCondition($status === 204, 'Queue deletion failed');
            } else {
                requireCondition($status === 404, 'Queue lookup failed');
            }
            [$status] = request(MANAGEMENT_API, 'GET', $queuePath);
            requireCondition($status === 404, 'Queue remains after deletion');
        } catch (Throwable $error) {
            $cleanupErrors[] = $error->getMessage();
        }
    }
    if ($proxyOwned) {
        try {
            labIdentity($identity);
            [$status] = request(PROXY_API, 'GET', $proxyPath);
            if ($status === 200) {
                [$status] = request(PROXY_API, 'DELETE', $proxyPath);
                requireCondition($status === 204, 'Proxy deletion failed');
            } else {
                requireCondition($status === 404, 'Proxy lookup failed');
            }
            [$status] = request(PROXY_API, 'GET', $proxyPath);
            requireCondition($status === 404, 'Proxy remains after deletion');
        } catch (Throwable $error) {
            $cleanupErrors[] = $error->getMessage();
        }
    }
}
if ($failure !== null || $cleanupErrors !== []) {
    fwrite(STDERR, ($failure?->getMessage() ?? '')."\n".implode("\n", $cleanupErrors)."\n");
    exit(1);
}
