<?php

declare(strict_types=1);
use Goopil\RabbitRs\BackpressureException;
use Goopil\RabbitRs\Pool;

// Opt in: RABBIT_RS_RUN_TIMER_SATURATION_EXPERIMENT=1 php -d extension=<built extension> this-file
if (getenv('RABBIT_RS_RUN_TIMER_SATURATION_EXPERIMENT') !== '1') {
    fwrite(STDERR, "Set RABBIT_RS_RUN_TIMER_SATURATION_EXPERIMENT=1 to use the local lab.\n");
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
    stream_set_blocking($pipes[1], false);
    stream_set_blocking($pipes[2], false);
    $output = '';
    $error = '';
    $deadline = hrtime(true) + 10_000_000_000;
    do {
        $output .= stream_get_contents($pipes[1]);
        $error .= stream_get_contents($pipes[2]);
        $status = proc_get_status($process);
        if (! $status['running']) {
            break;
        }
        usleep(20_000);
    } while (hrtime(true) < $deadline);
    if ($status['running']) {
        proc_terminate($process, 9);
    }
    $output .= stream_get_contents($pipes[1]);
    $error .= stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    proc_close($process);
    requireCondition(! $status['running'] && $status['exitcode'] === 0, 'Docker failed or timed out: '.$error);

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
$proxyPath = '/proxies/timer-experiment-'.$suffix;
$toxicPath = $proxyPath.'/toxics/hold-'.$suffix;
$queueName = 'rabbit-rs-it-timer-'.$suffix;
$queuePath = '/api/queues/'.rawurlencode('/orders-eu').'/'.rawurlencode($queueName);
$proxyOwned = false;
$queueOwned = false;
$toxicOwned = false;
$child = null;
$failure = null;
$cleanupErrors = [];
$exitCode = 2;
try {
    [$status] = request(PROXY_API, 'GET', $proxyPath);
    requireCondition($status === 404, 'Proxy name is already in use');
    $proxyOwned = true;
    foreach (range(24504, 24509) as $port) {
        labIdentity($identity);
        [$status] = request(PROXY_API, 'POST', '/proxies', [
            'name' => 'timer-experiment-'.$suffix, 'listen' => '0.0.0.0:'.$port,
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
    [$status] = request(PROXY_API, 'GET', $toxicPath);
    requireCondition($status === 404, 'Toxic name is already in use');
    $toxicOwned = true;

    // The supervisor owns cleanup if the worker blocks in a native operation.
    $child = pcntl_fork();
    requireCondition($child !== -1, 'Could not fork probe worker');
    if ($child === 0) {
        try {
            $pool = new Pool([
                'brokers' => [[
                    'name' => 'default', 'hosts' => [['host' => '127.0.0.1', 'port' => $port]],
                    'vhost' => '/orders-eu', 'credentials' => ['username' => 'rabbit_rs', 'password' => 'rabbit_rs_lab'],
                    'tls' => ['enabled' => false], 'heartbeat' => 60,
                ]],
                'workers' => [], 'topology_mode' => 'external',
                'publisher' => ['flush_interval' => 100, 'confirm_timeout' => 30000],
            ]);
            $message = static fn (string $id, int $timeout): array => [
                'broker' => 'default', 'exchange' => '', 'routing_key' => $queueName,
                'payload' => $id, 'message_id' => $id, 'timeout_ms' => $timeout,
            ];
            $receive = static function () use ($queuePath): array {
                [$status, $body] = request(MANAGEMENT_API, 'POST', $queuePath.'/get', [
                    'count' => 1, 'ackmode' => 'ack_requeue_false', 'encoding' => 'auto', 'truncate' => 50000,
                ]);
                requireCondition($status === 200, 'Queue observation failed');

                return json_decode($body, true, flags: JSON_THROW_ON_ERROR);
            };
            $pool->publish($message('baseline-'.$suffix, 30000));
            $pool->flush();
            requireCondition(($receive()[0]['payload'] ?? null) === 'baseline-'.$suffix, 'Baseline was not delivered');
            $baseline = $pool->stats();
            labIdentity($identity);
            [$status] = request(PROXY_API, 'POST', $proxyPath.'/toxics', [
                'name' => 'hold-'.$suffix, 'type' => 'timeout', 'stream' => 'downstream',
                'toxicity' => 1.0, 'attributes' => ['timeout' => 0],
            ]);
            requireCondition($status === 200 || $status === 201, 'Could not install timeout toxic');
            [$status, $body] = request(PROXY_API, 'GET', $toxicPath);
            $toxic = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
            requireCondition($status === 200 && ($toxic['type'] ?? null) === 'timeout' && ($toxic['stream'] ?? null) === 'downstream' && ($toxic['attributes']['timeout'] ?? null) === 0, 'Timeout toxic did not match');
            $start = hrtime(true);
            for ($i = 1; $i <= 8; $i++) {
                $id = 'held-'.$i.'-'.$suffix;
                $pool->publish($message($id, 20000));
                $deadline = hrtime(true) + 2_000_000_000;
                do {
                    $received = $receive();
                    if ($received !== []) {
                        break;
                    }
                    usleep(20_000);
                } while (hrtime(true) < $deadline);
                requireCondition(($received[0]['payload'] ?? null) === $id, 'INCONCLUSIVE: a held batch did not reach the broker');
                $stats = $pool->stats();
                requireCondition($stats['publish_buffered'] === 0 && $stats['publishes_total'] === $baseline['publishes_total'] + $i && $stats['confirmations_total'] === $baseline['confirmations_total'], 'INCONCLUSIVE: batch admission or confirmation precondition failed');
            }
            requireCondition(hrtime(true) - $start < 10_000_000_000, 'INCONCLUSIVE: insufficient remaining held-batch deadline');
            fwrite(STDOUT, "Eight separate batches reached RabbitMQ without confirmations.\n");
            $target = 'target-'.$suffix;
            $pool->publish($message($target, 60000));
            $deadline = hrtime(true) + 3_000_000_000;
            $saturated = false;
            do {
                foreach ($pool->drainErrors() as $error) {
                    if ($error['kind'] === 'Backpressure' && $error['message_id'] === $target) {
                        $saturated = true;
                    } else {
                        throw new RuntimeException('INCONCLUSIVE: unexpected publish error during saturation');
                    }
                }
                if ($saturated) {
                    break;
                }
                try {
                    $stats = $pool->stats();
                } catch (BackpressureException $error) {
                    requireCondition(str_contains($error->getMessage(), $target), 'INCONCLUSIVE: unexpected backpressure');
                    $saturated = true;
                    break;
                }
                requireCondition(hrtime(true) - $start < 15_000_000_000 && $stats['confirmations_total'] === $baseline['confirmations_total'], 'INCONCLUSIVE: held confirmations expired during observation');
                requireCondition($stats['publishes_total'] === $baseline['publishes_total'] + 8, 'FAIL: target was transmitted while eight drains were outstanding');
                requireCondition($stats['publish_buffered'] === 1, 'FAIL: timer removed the target from the buffer before admitting a drain');
                usleep(5_000);
            } while (hrtime(true) < $deadline);
            requireCondition($saturated, 'INCONCLUSIVE: no timer saturation event observed');
            requireCondition($receive() === [], 'FAIL: target was transmitted while eight drains were outstanding');
            $stats = $pool->stats();
            requireCondition($stats['publish_buffered'] === 1 && $stats['publishes_total'] === $baseline['publishes_total'] + 8 && $stats['confirmations_total'] === $baseline['confirmations_total'], 'INCONCLUSIVE: target was not buffered with eight confirmations outstanding');
            fwrite(STDOUT, "Timer reported saturation and retained the target.\n");
            $deadline = $start + 28_000_000_000;
            do {
                $pool->drainErrors();
                $received = $receive();
                if ($received !== []) {
                    break;
                }
                usleep(50_000);
            } while (hrtime(true) < $deadline);
            requireCondition(($received[0]['payload'] ?? null) === $target, 'FAIL: timer did not retry the target after drain slots freed');
            fwrite(STDOUT, "PASS: timer retried the target without another publish or flush.\n");
            exit(0);
        } catch (Throwable $error) {
            fwrite(STDERR, $error->getMessage()."\n");
            exit(str_starts_with($error->getMessage(), 'FAIL:') ? 1 : 2);
        }
    }
    $deadline = hrtime(true) + 35_000_000_000;
    do {
        $result = pcntl_waitpid($child, $childStatus, WNOHANG);
        if ($result === $child) {
            $child = null;
            $exitCode = pcntl_wifexited($childStatus) ? pcntl_wexitstatus($childStatus) : 2;
            requireCondition($exitCode === 0, 'Probe worker failed or was inconclusive');
            break;
        }
        requireCondition($result === 0, 'Could not wait for probe worker');
        usleep(50_000);
    } while (hrtime(true) < $deadline);
    requireCondition($child === null, 'Probe worker exceeded its deadline');
} catch (Throwable $error) {
    $failure = $error;
} finally {
    if ($child !== null && $child > 0) {
        posix_kill($child, SIGKILL);
        pcntl_waitpid($child, $childStatus);
    }
    foreach ([[$toxicOwned, PROXY_API, $toxicPath], [$queueOwned, MANAGEMENT_API, $queuePath], [$proxyOwned, PROXY_API, $proxyPath]] as [$owned, $api, $path]) {
        if (! $owned) {
            continue;
        }
        try {
            labIdentity($identity);
            [$status] = request($api, 'GET', $path);
            if ($status === 200) {
                [$status] = request($api, 'DELETE', $path);
                requireCondition($status === 204, 'Resource deletion failed');
            } else {
                requireCondition($status === 404, 'Resource lookup failed');
            }
            [$status] = request($api, 'GET', $path);
            requireCondition($status === 404, 'Resource remains after deletion');
        } catch (Throwable $error) {
            $cleanupErrors[] = $error->getMessage();
        }
    }
}
if ($failure !== null || $cleanupErrors !== []) {
    fwrite(STDERR, ($failure?->getMessage() ?? '')."\n".implode("\n", $cleanupErrors)."\n");
    exit($cleanupErrors !== [] ? 2 : $exitCode);
}
