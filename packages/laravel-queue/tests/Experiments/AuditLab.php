<?php

declare(strict_types=1);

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
    foreach (getenv() as $name => $_value) {
        if (str_starts_with($name, 'DOCKER_')) {
            throw new RuntimeException('Docker environment overrides are not allowed');
        }
    }
    $context = trim(payloadAuditDocker(['context', 'show']));
    $contexts = json_decode(payloadAuditDocker(['context', 'inspect', $context]), true, flags: JSON_THROW_ON_ERROR);
    $endpoint = $contexts[0]['Endpoints']['docker']['Host'] ?? null;
    if (! is_string($endpoint) || ! str_starts_with($endpoint, 'unix:///')) {
        throw new RuntimeException('Docker context must use a local Unix socket');
    }
    $inspection = json_decode(payloadAuditDocker(['--context', $context, 'inspect', $container]), true, flags: JSON_THROW_ON_ERROR);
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
    $node = trim(payloadAuditDocker(['--context', $context, 'exec', $id, 'rabbitmqctl', 'eval', 'node().']));
    $node = trim($node, "'\"\n\r ");
    if ($node === '' || ! is_array($overview) || ($overview['node'] ?? null) !== $node) {
        throw new RuntimeException('Management API and audit container report different RabbitMQ nodes');
    }

    return $id;
}
