<?php

declare(strict_types=1);

require_once __DIR__.'/../Experiments/DelayExperimentManagement.php';

it('refuses management mutations before lab authorization', function (string $method): void {
    expect(fn () => DelayExperimentManagement::request($method, '/api/queues/foreign'))
        ->toThrow(RuntimeException::class, 'Audit lab must be authorized');
})->with(['PUT', 'POST', 'DELETE']);

it('refuses an unrecognized audit container before contacting docker or the broker', function (): void {
    $previous = getenv('PAYLOAD_AUDIT_CONTAINER');
    putenv('PAYLOAD_AUDIT_CONTAINER=foreign-container');
    try {
        expect(fn () => payloadAuditBrokerIdentity())
            ->toThrow(RuntimeException::class, 'explicitly authorized audit container');
    } finally {
        putenv($previous === false ? 'PAYLOAD_AUDIT_CONTAINER' : 'PAYLOAD_AUDIT_CONTAINER='.$previous);
    }
});

it('refuses Docker environment overrides before contacting Docker', function (string $name): void {
    $previousContainer = getenv('PAYLOAD_AUDIT_CONTAINER');
    $previousValue = getenv($name);
    $previousPath = getenv('PATH');
    putenv('PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1');
    putenv($name.'=redirect');
    putenv('PATH=/nonexistent');
    try {
        expect(fn () => payloadAuditBrokerIdentity())
            ->toThrow(RuntimeException::class, 'Docker environment overrides are not allowed');
    } finally {
        putenv($previousContainer === false ? 'PAYLOAD_AUDIT_CONTAINER' : 'PAYLOAD_AUDIT_CONTAINER='.$previousContainer);
        putenv($previousValue === false ? $name : $name.'='.$previousValue);
        putenv($previousPath === false ? 'PATH' : 'PATH='.$previousPath);
    }
})->with(['DOCKER_HOST', 'DOCKER_CONTEXT', 'DOCKER_CONFIG', 'DOCKER_TLS_VERIFY', 'DOCKER_CERT_PATH']);

it('refuses a remote Docker context before inspecting the broker', function (): void {
    $dir = sys_get_temp_dir().'/audit-docker-'.bin2hex(random_bytes(8));
    mkdir($dir);
    file_put_contents($dir.'/docker', <<<'SH'
#!/bin/sh
if [ "$1 $2" = 'context show' ]; then
    echo remote
elif [ "$1 $2" = 'context inspect' ]; then
    echo '[{"Endpoints":{"docker":{"Host":"tcp://remote:2375"}}}]'
else
    echo 'unexpected broker inspection' >&2
    exit 1
fi
SH);
    chmod($dir.'/docker', 0700);
    $previousContainer = getenv('PAYLOAD_AUDIT_CONTAINER');
    $previousPath = getenv('PATH');
    $dockerEnvironment = array_filter(getenv(), static fn ($name): bool => str_starts_with($name, 'DOCKER_'), ARRAY_FILTER_USE_KEY);
    foreach (array_keys($dockerEnvironment) as $name) {
        putenv($name);
    }
    putenv('PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1');
    putenv('PATH='.$dir);
    try {
        expect(fn () => payloadAuditBrokerIdentity())
            ->toThrow(RuntimeException::class, 'Docker context must use a local Unix socket');
    } finally {
        putenv($previousContainer === false ? 'PAYLOAD_AUDIT_CONTAINER' : 'PAYLOAD_AUDIT_CONTAINER='.$previousContainer);
        putenv($previousPath === false ? 'PATH' : 'PATH='.$previousPath);
        foreach ($dockerEnvironment as $name => $value) {
            putenv($name.'='.$value);
        }
        unlink($dir.'/docker');
        rmdir($dir);
    }
});
