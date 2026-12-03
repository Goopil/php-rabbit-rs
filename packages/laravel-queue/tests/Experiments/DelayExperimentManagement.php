<?php

declare(strict_types=1);

use PHPUnit\Framework\Assert;

require_once __DIR__.'/AuditLab.php';

final class DelayExperimentManagement
{
    private static ?string $containerId = null;

    public static function authorize(): void
    {
        self::$containerId = payloadAuditBrokerIdentity();
    }

    /** @return array{int, string} */
    public static function request(string $method, string $path, ?array $payload = null): array
    {
        if ($method !== 'GET') {
            if (self::$containerId === null) {
                throw new RuntimeException('Audit lab must be authorized before a management mutation');
            }
            payloadAuditBrokerIdentity(self::$containerId);
        }
        $curl = curl_init('http://127.0.0.1:15672'.$path);
        curl_setopt_array($curl, [
            CURLOPT_CUSTOMREQUEST => $method,
            CURLOPT_RETURNTRANSFER => true,
            CURLOPT_TIMEOUT => 5,
            CURLOPT_USERPWD => 'admin:admin_lab',
        ]);
        if ($payload !== null) {
            curl_setopt($curl, CURLOPT_POSTFIELDS, json_encode($payload, JSON_THROW_ON_ERROR));
            curl_setopt($curl, CURLOPT_HTTPHEADER, ['Content-Type: application/json']);
        }
        $body = curl_exec($curl);
        $status = curl_getinfo($curl, CURLINFO_RESPONSE_CODE);
        curl_close($curl);

        return [$status, $body === false ? '' : $body];
    }

    /** @return array<string, mixed> */
    public static function binding(string $exchange, string $queue): array
    {
        $vhost = rawurlencode(ORDERS_VHOST);
        [$status, $body] = self::request('GET', '/api/exchanges/'.$vhost.'/'.rawurlencode($exchange).'/bindings/source');
        Assert::assertSame(200, $status, 'The delayed exchange must exist');
        $bindings = json_decode($body, true, flags: JSON_THROW_ON_ERROR);
        $matching = array_values(array_filter($bindings, static fn (array $binding): bool => ($binding['destination'] ?? null) === $queue && ($binding['routing_key'] ?? null) === $queue));
        Assert::assertCount(1, $matching, 'The exact test-owned delayed binding must exist');

        return $matching[0];
    }

    /** @return list<array<string, mixed>> */
    public static function buckets(string $exchange): array
    {
        [$status, $body] = self::request('GET', '/api/queues/'.rawurlencode(ORDERS_VHOST));
        Assert::assertSame(200, $status, 'The management queue listing must be available');
        $queues = json_decode($body, true, flags: JSON_THROW_ON_ERROR);

        return array_values(array_filter($queues, static fn (array $queue): bool => str_starts_with($queue['name'] ?? '', 'rabbit-rs.delay.')
            && ($queue['arguments']['x-dead-letter-exchange'] ?? null) === $exchange));
    }
}
