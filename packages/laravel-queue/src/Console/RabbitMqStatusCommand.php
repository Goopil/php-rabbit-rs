<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Console;

use Goopil\RabbitRs\Laravel\Config\ConnectionCompiler;
use Goopil\RabbitRs\Laravel\Support\NativePoolFactory;
use Goopil\RabbitRs\Laravel\Support\RabbitRsConnections;
use Illuminate\Console\Command;
use Illuminate\Support\Facades\Http;

final class RabbitMqStatusCommand extends Command
{
    protected $signature = 'rabbit-rs:status {--format=human : Output format (human or json)}';

    protected $description = 'Display Rabbit RS native pool diagnostics';

    public function handle(NativePoolFactory $pools): int
    {
        $format = $this->option('format');

        $stats = $this->collectStats($pools);

        if ($stats === false) {
            return self::FAILURE;
        }

        $queueStats = $this->collectQueueStats();

        if ($format === 'json') {
            $stats['queue_stats'] = $queueStats;

            // One writeln per line: PendingCommand::expectsOutputToContain
            // matches per write call, so a single multi-line write would
            // satisfy only the first expected substring.
            foreach (explode("\n", json_encode($stats, JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR)) as $line) {
                $this->line($line);
            }

            return self::SUCCESS;
        }

        $this->displayHuman($stats, $queueStats);

        return self::SUCCESS;
    }

    /**
     * Native pool metrics per rabbit-rs connection, keyed by connection
     * name. Same-process only: each connection owns one pool. A connection
     * that fails to compile or to create its pool renders as an error entry
     * (`['error' => message]`) instead of aborting the whole report — the
     * healthy pools still list. FAILURE is returned only when no connection
     * produced stats at all.
     *
     * @return array<string, array<string, mixed>>|false
     */
    private function collectStats(NativePoolFactory $pools): array|false
    {
        $connections = RabbitRsConnections::all();

        if ($connections === []) {
            $this->error('Failed to collect stats: no rabbit-rs queue connection is configured');

            return false;
        }

        $stats = [];
        $errors = [];
        foreach ($connections as $name => $config) {
            try {
                $compiled = ConnectionCompiler::compile($name, $config, RabbitRsConnections::packageDefaults());
                $stats[$name] = $pools->make($compiled['native'])->stats();
            } catch (\Throwable $e) {
                // One broken connection must not abort the whole report.
                $errors[$name] = $e->getMessage();
            }
        }

        if ($errors !== [] && $stats === []) {
            // Every connection failed: the report would carry no pool data.
            $this->error('Failed to collect stats: '.self::describeErrors($errors));

            return false;
        }

        foreach ($errors as $name => $message) {
            $stats[$name] = ['error' => $message];
        }

        return $stats;
    }

    /**
     * Renders per-connection error messages as `name: message` pairs.
     *
     * @param  array<string, string>  $errors  connection name → error message
     */
    private static function describeErrors(array $errors): string
    {
        return implode('; ', array_map(
            static fn (string $name, string $message): string => "{$name}: {$message}",
            array_keys($errors),
            $errors,
        ));
    }

    /**
     * Cross-process queue counters from the RabbitMQ management API.
     *
     * Redeliveries are an approximate duplicate signal: they also count
     * crash requeues. Requires queue.connections.<name>.management_url.
     *
     * @return array{management_url_configured: bool, queues: list<array<string, mixed>>}
     */
    private function collectQueueStats(): array
    {
        $pairs = [];
        $hasManagementUrl = false;
        foreach (RabbitRsConnections::all() as $name => $config) {
            $url = $config['management_url'] ?? null;
            if (! is_string($url) || trim($url) === '') {
                continue;
            }
            $hasManagementUrl = true;

            foreach (RabbitRsConnections::definedQueues($config) as $queue) {
                $pairs[$name.'|'.$queue] = [
                    'connection' => $name,
                    'queue' => $queue,
                    'config' => $config,
                    'url' => rtrim(trim($url), '/'),
                ];
            }
        }
        ksort($pairs);

        if ($pairs === []) {
            return ['management_url_configured' => $hasManagementUrl, 'queues' => []];
        }

        $queues = [];
        foreach ($pairs as ['connection' => $name, 'queue' => $queue, 'config' => $config, 'url' => $url]) {
            $queues[] = $this->fetchQueueStats($url, $config, $name, $queue);
        }

        return ['management_url_configured' => true, 'queues' => $queues];
    }

    /**
     * @param  array<string, mixed>  $connection
     * @return array<string, mixed>
     */
    private function fetchQueueStats(string $baseUrl, array $connection, string $connectionName, string $queue): array
    {
        $entry = ['connection' => $connectionName, 'queue' => $queue];

        $username = $connection['username'] ?? '';
        $password = $connection['password'] ?? '';
        $vhost = is_string($connection['vhost'] ?? null) ? $connection['vhost'] : '/';

        $url = $baseUrl.'/api/queues/'.rawurlencode($vhost).'/'.rawurlencode($queue);

        try {
            $response = Http::withBasicAuth(
                is_string($username) ? $username : '',
                is_string($password) ? $password : '',
            )
                ->timeout(5)
                ->acceptJson()
                ->get($url);
        } catch (\Throwable $e) {
            return $entry + ['error' => $e->getMessage()];
        }

        if (! $response->successful()) {
            return $entry + ['error' => 'management api returned HTTP '.$response->status()];
        }

        $body = $response->json();
        $stats = is_array($body['message_stats'] ?? null) ? $body['message_stats'] : [];

        // Cumulative counters live in the nested message_stats object under
        // the management API's own names; the top level only carries depth
        // gauges.
        return $entry + [
            'messages_delivered' => self::counter($stats, 'deliver_get'),
            'messages_acked' => self::counter($stats, 'ack'),
            'messages_redelivered' => self::counter($stats, 'redeliver'),
            'messages_ready' => self::counter($body, 'messages_ready'),
        ];
    }

    /**
     * @param  array<string, mixed>|null  $body
     */
    private static function counter(?array $body, string $key): int
    {
        $value = $body[$key] ?? null;

        return is_numeric($value) ? (int) $value : 0;
    }

    /**
     * @param  array<string, mixed>  $stats  pools keyed by connection name
     * @param  array{management_url_configured: bool, queues: list<array<string, mixed>>}  $queueStats
     */
    private function displayHuman(array $stats, array $queueStats): void
    {
        $this->info('Rabbit RS Pool Status');
        $this->line('');
        $this->line('  Pool stats are same-process counters — a CLI run shows zeros unless a queue worker shares this process.');
        $this->line('');

        foreach ($stats as $name => $poolStats) {
            if (is_string($poolStats['error'] ?? null)) {
                // One writeln per fact: PendingCommand::expectsOutputToContain
                // matches per write call, and the first expectation to match a
                // write consumes it — the marker and the error detail must be
                // separate writes to be individually assertable.
                $this->line("  Connection:       {$name}");
                $this->line('  Stats:            unavailable');
                $this->error('  Error:            '.$poolStats['error']);
                $this->line('');

                continue;
            }

            $this->line("  Connection:       {$name}");
            $this->line("  Handle:          {$poolStats['handle']}");
            $this->line("  PID:             {$poolStats['pid']}");
            $this->line('  Closed:          '.($poolStats['closed'] ? 'yes' : 'no'));
            $this->line('');
            $this->line('  Native Pool Metrics (same-process only):');
            $this->line('  Publisher Metrics:');
            $this->line("    publishes:       {$poolStats['publishes_total']}");
            $this->line("    confirmations:   {$poolStats['confirmations_total']}");
            $this->line("    returns:         {$poolStats['returns_total']}");
            $droppedPublications = (int) ($poolStats['dropped_publications_total'] ?? 0);
            $this->line("    dropped publications: {$droppedPublications}");
            $this->line("    backpressure:    {$poolStats['backpressure_total']}");
            $this->line("    reconnects:      {$poolStats['reconnects_total']}");
            $this->line('    duplicates:      '.($poolStats['duplicates_total'] ?? 0));
            if ($droppedPublications > 0) {
                $this->warn("dropped_publications_total is {$droppedPublications} on connection {$name} — publications were dropped on a closed client; drainSettlementErrors()/safe mode surface the details");
            }
            $this->line('');
            $this->line('  Consumer Metrics:');
            $this->line("    deliveries:      {$poolStats['deliveries_total']}");
            $this->line("    acks:            {$poolStats['acks_total']}");
            $this->line("    rejects:         {$poolStats['rejects_total']}");
            $this->line('');
            $this->line('  Latency (ms):');
            $this->line("    confirmation_latency p50: {$poolStats['confirmation_latency_p50']} p95: {$poolStats['confirmation_latency_p95']} p99: {$poolStats['confirmation_latency_p99']}");
            $this->line("    settlement_latency p50:   {$poolStats['settlement_latency_p50']} p95: {$poolStats['settlement_latency_p95']} p99: {$poolStats['settlement_latency_p99']}");
            $this->line('');
        }

        $this->line('  Queue Metrics (management API, cross-process):');
        if (! $queueStats['management_url_configured']) {
            $this->line('    management url not configured (set queue.connections.<name>.management_url)');

            return;
        }
        if ($queueStats['queues'] === []) {
            $this->line('    no queue defined on a connection with a management url');

            return;
        }
        foreach ($queueStats['queues'] as $queue) {
            $label = "    {$queue['connection']}/{$queue['queue']}:";
            if (isset($queue['error'])) {
                $this->line("{$label} unavailable ({$queue['error']})");

                continue;
            }
            $this->line("{$label} delivered {$queue['messages_delivered']}, acked {$queue['messages_acked']}, redelivered {$queue['messages_redelivered']}, ready {$queue['messages_ready']}");
        }
        $this->line('    note: redelivered is an approximate duplicate signal — it also counts crash requeues');
    }
}
