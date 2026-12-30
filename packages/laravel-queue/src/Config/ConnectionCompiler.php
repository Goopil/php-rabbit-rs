<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Config;

use Goopil\RabbitRs\Laravel\Support\DelayPluginGuard;
use InvalidArgumentException;

/**
 * Compiles one queue.php connection into the native config shape expected by
 * the extension: one broker, one route, and one worker profile named after
 * the connection.
 */
final class ConnectionCompiler
{
    private const DEFAULT_AMQP_PORT = 5672;

    private const DEFAULT_CONSUMER_WAIT_TIMEOUT_MS = 30_000;

    private const MAX_CONSUMER_WAIT_TIMEOUT_MS = 86_400_000;

    private const DEFAULT_MAX_ATTEMPTS = 20;

    private const DEFAULT_PUBLISH_FLUSH_INTERVAL_MS = 1;

    private const MAX_PUBLISH_FLUSH_INTERVAL_MS = 3_600_000;

    private const MSG_MUST_BE_ARRAY = 'must be an array';

    private const MSG_MUST_BE_NULL_OR_STRING = 'must be null or a string';

    private const PATH_QUEUE = '.queue';

    private const PATH_NO_ACK = '.no_ack';

    private const PATH_MODE = '.mode';

    /**
     * Top-level connection keys the compiler consumes. `driver` is read by
     * the queue dispatcher before compilation, not here; `after_commit` and
     * `block_for` are framework keys read by the connector from the raw
     * connection — listed so they ride through validation.
     */
    private const CONNECTION_KEYS = [
        'driver', 'queue', 'subscriptions', 'management_url',
        'hosts', 'vhost', 'username', 'password', 'tls', 'heartbeat',
        'exchange', 'routing_key',
        'safety', 'confirm_timeout', 'flush_interval',
        'prefetch', 'wait_timeout', 'max_attempts',
        'best_effort', 'auto_subscribe',
        'topology_mode',
        'queue_type', 'queue_durable', 'delivery_limit', 'dead_letter',
        'delay',
        'after_commit', 'block_for',
    ];

    /**
     * Sections whose package default merges per sub-key instead of
     * wholesale.
     */
    private const MERGED_SECTIONS = ['tls', 'delay', 'dead_letter'];

    /**
     * @param  array<string, mixed>  $config
     * @param  array<string, mixed>  $defaults  package defaults merged under $config: every key the connection omits falls back to these (per sub-key for tls, delay, and dead_letter), and unknown top-level connection keys are only tolerated when a default covers them
     * @return array{
     *     native: array<string, mixed>,
     *     routes: array<string, array<string, mixed>>,
     *     publisher: array{safety: string, confirms: bool, mandatory: bool, confirm_timeout: int, flush_interval: int},
     *     topology: array<string, mixed>,
     *     best_effort: bool,
     *     auto_subscribe: false
     * }
     */
    public static function compile(string $name, array $config, array $defaults = []): array
    {
        $path = 'queue.connections.'.$name;

        $config = self::mergeDefaults($config, $defaults);
        self::rejectUnknownKeys($config, array_merge(self::CONNECTION_KEYS, array_keys($defaults)), $path);
        self::rejectAutoSubscribe($config, $path);

        $queue = self::queue($config, $path);
        $broker = self::broker($name, $config, $path);
        $bestEffort = self::boolean($config['best_effort'] ?? false, $path.'.best_effort');
        $worker = self::worker($name, $queue, $config, $bestEffort, $path);
        $topology = self::topology($config, $path);
        $publisher = self::publisher($config, $path);

        // The default route rides inside `native` so the extension declares
        // the publish-side topology (exchange + {queue} bindings, issue #205)
        // from the same source the PHP-side route resolution reads.
        $routes = [
            'default' => [
                'broker' => $name,
                'exchange' => self::exchange($config, $path),
                'routing_key' => self::routingKey($config, $path),
            ],
        ];

        $native = [
            'brokers' => [$broker],
            'workers' => [$worker],
            'topology_mode' => self::topologyMode($config['topology_mode'] ?? 'declare', $path.'.topology_mode'),
            'delay' => self::delay($config['delay'] ?? [], $path.'.delay'),
            'dead_letter' => $topology['dead_letter'],
            'delivery_limit' => $topology['queue']['delivery_limit'],
            'publisher' => $publisher,
            'consumer' => self::consumer($config, $path),
            'queue_type' => $topology['queue']['type'],
            'queue_durable' => $topology['queue']['durable'],
            'routes' => $routes,
        ];

        if ($native['delay']['mode'] === 'ttl_reliable') {
            if ($publisher['safety'] !== 'safe') {
                self::invalid($path.'.safety', 'must be safe for ttl_reliable mode');
            }
            foreach ($worker['subscriptions'] as $subscription) {
                $subscriptionPath = $path.'.subscriptions.'.$subscription['name'];
                if ($subscription['no_ack']) {
                    self::invalid($subscriptionPath.self::PATH_NO_ACK, 'ttl_reliable requires manual consumer acknowledgements');
                }
                if ($subscription['early_ack']) {
                    self::invalid($subscriptionPath.'.early_ack', 'ttl_reliable requires manual consumer acknowledgements');
                }
            }
        }

        // Auto resolves against the broker here — not in the connector — so
        // every compile site (doctor, status, topology, the depth sampler,
        // runtime apps re-deriving a pool from raw config) lands on the same
        // effective mode and therefore the same pool fingerprint: on a broker
        // without the delayed-message plugin the native plugin strategy
        // publishes deferred jobs into the main queue until a sweep re-buckets
        // them (early-execution window), so auto degrades to the ttl bucket
        // queues. The effective mode also arms the queue's publish-time
        // plugin guard.
        $native['delay']['mode'] = DelayPluginGuard::resolveAutoMode(
            $name,
            $native['delay']['mode'],
        );

        return [
            'native' => $native,
            'routes' => $routes,
            'publisher' => $publisher,
            'topology' => $topology,
            'best_effort' => $bestEffort,
            // Always false: the option is rejected above (issue #164-2). The
            // key stays in the compiled shape because the connector reads it
            // to build the queue; the runtime branch it feeds is unreachable.
            'auto_subscribe' => false,
        ];
    }

    /**
     * Package defaults fill every key the connection omits; the connection
     * value — including an explicit null — always wins. Only the three known
     * nested sections merge per sub-key; every other key merges wholesale.
     * Keys unknown to the compiler may ride in through $defaults (e.g.
     * worker, production_warning) and are ignored downstream.
     *
     * @param  array<string, mixed>  $config
     * @param  array<string, mixed>  $defaults
     * @return array<string, mixed>
     */
    private static function mergeDefaults(array $config, array $defaults): array
    {
        foreach ($defaults as $key => $default) {
            if (! array_key_exists($key, $config)) {
                $config[$key] = $default;

                continue;
            }
            if (! in_array($key, self::MERGED_SECTIONS, true)
                || ! is_array($default)
                || ! is_array($config[$key])
            ) {
                continue;
            }
            foreach ($default as $subKey => $subDefault) {
                if (! array_key_exists($subKey, $config[$key])) {
                    $config[$key][$subKey] = $subDefault;
                }
            }
        }

        return $config;
    }

    /**
     * @param  array<string, mixed>  $config
     * @return array<string, mixed>
     */
    private static function broker(string $name, array $config, string $path): array
    {
        self::managementUrl($config['management_url'] ?? null, $path.'.management_url');

        $password = $config['password'] ?? 'guest';
        if (! is_string($password)) {
            self::invalid($path.'.password', 'must be a string');
        }

        return [
            'name' => $name,
            'hosts' => self::hosts($config['hosts'] ?? '127.0.0.1:5672', $path.'.hosts'),
            'vhost' => self::string($config['vhost'] ?? '/', $path.'.vhost'),
            'credentials' => [
                'username' => self::string($config['username'] ?? 'guest', $path.'.username'),
                'password' => $password,
            ],
            'tls' => self::tls($config['tls'] ?? [], $path.'.tls'),
            'heartbeat' => self::positiveInt($config['heartbeat'] ?? 30, $path.'.heartbeat'),
        ];
    }

    /**
     * Accepts a flat comma-separated string (env-friendly) or an array of
     * such strings. IPv6 endpoints must be bracketed: [::1]:5672.
     *
     * @return list<array{host: string, port: int}>
     */
    private static function hosts(mixed $hosts, string $path): array
    {
        if (is_string($hosts)) {
            $hosts = explode(',', $hosts);
        }

        if (! is_array($hosts) || $hosts === []) {
            self::invalid($path, 'must contain at least one host');
        }

        $endpoints = [];
        foreach ($hosts as $index => $host) {
            $endpoints[] = self::endpoint($host, $path.'.'.$index);
        }
        usort($endpoints, static fn (array $left, array $right): int => [
            $left['host'],
            $left['port'],
        ] <=> [
            $right['host'],
            $right['port'],
        ]);

        return $endpoints;
    }

    /**
     * @return array{host: string, port: int}
     */
    private static function endpoint(mixed $endpoint, string $path): array
    {
        if (! is_string($endpoint) || trim($endpoint) === '') {
            self::invalid($path, 'must be a non-empty host or host:port string');
        }

        $endpoint = trim($endpoint);
        $host = $endpoint;
        $port = self::DEFAULT_AMQP_PORT;

        if (str_starts_with($endpoint, '[')) {
            if (preg_match('/^\[([^]]+)](?::(\d+))?$/', $endpoint, $matches) !== 1) {
                self::invalid($path, 'contains an invalid bracketed IPv6 endpoint');
            }
            $host = $matches[1];
            $port = isset($matches[2]) ? (int) $matches[2] : self::DEFAULT_AMQP_PORT;
        } elseif (substr_count($endpoint, ':') === 1) {
            [$host, $rawPort] = explode(':', $endpoint, 2);
            if ($rawPort === '' || ! ctype_digit($rawPort)) {
                self::invalid($path, 'contains an invalid port');
            }
            $port = (int) $rawPort;
        }

        if ($host === '') {
            self::invalid($path, 'contains an empty host');
        }
        if ($port < 1 || $port > 65535) {
            self::invalid($path, 'port must be between 1 and 65535');
        }

        return ['host' => $host, 'port' => $port];
    }

    /**
     * @return array{enabled: bool, ca_cert: ?string, client_cert: ?string, client_key: ?string}
     */
    private static function tls(mixed $tls, string $path): array
    {
        if (! is_array($tls)) {
            self::invalid($path, self::MSG_MUST_BE_ARRAY);
        }
        self::rejectUnknownKeys($tls, ['enabled', 'ca_cert', 'client_cert', 'client_key'], $path);

        $caCert = $tls['ca_cert'] ?? null;
        if ($caCert !== null && ! is_string($caCert)) {
            self::invalid($path.'.ca_cert', self::MSG_MUST_BE_NULL_OR_STRING);
        }

        $clientCert = $tls['client_cert'] ?? null;
        if ($clientCert !== null && ! is_string($clientCert)) {
            self::invalid($path.'.client_cert', self::MSG_MUST_BE_NULL_OR_STRING);
        }

        $clientKey = $tls['client_key'] ?? null;
        if ($clientKey !== null && ! is_string($clientKey)) {
            self::invalid($path.'.client_key', self::MSG_MUST_BE_NULL_OR_STRING);
        }

        return [
            'enabled' => self::boolean($tls['enabled'] ?? false, $path.'.enabled'),
            'ca_cert' => $caCert,
            'client_cert' => $clientCert,
            'client_key' => $clientKey,
        ];
    }

    /**
     * The connection `queue` key: required without `subscriptions` (it names
     * the derived subscription), optional with them — {@see worker()} then
     * only accepts a value one of the subscriptions covers. An explicit null
     * behaves like an absent key.
     *
     * @param  array<string, mixed>  $config
     */
    private static function queue(array $config, string $path): ?string
    {
        $queue = $config['queue'] ?? null;
        if ($queue !== null) {
            return self::string($queue, $path.self::PATH_QUEUE);
        }

        if (($config['subscriptions'] ?? null) === null) {
            self::invalid($path.self::PATH_QUEUE, 'must be a non-empty string');
        }

        return null;
    }

    /**
     * Without the `subscriptions` key, one subscription named "default" is
     * derived from the connection's queue. With it, the escape-hatch list
     * replaces the derivation: the alias is the array key and the broker is
     * always this connection. The `queue` key stays optional in that case —
     * it feeds the connector's pop(null) target and the work plan — but when
     * present it must be covered: a queue no subscription consumes would only
     * fail at pop time (no profile subscribes to it), so the mismatch is
     * rejected here instead.
     *
     * @param  array<string, mixed>  $config
     * @return array{name: string, subscriptions: list<array<string, mixed>>, scheduler: array{strategy: string}}
     */
    private static function worker(string $name, ?string $queue, array $config, bool $bestEffort, string $path): array
    {
        $subscriptions = $config['subscriptions'] ?? null;

        if ($subscriptions === null) {
            // compile() already required the queue key in this branch: it is
            // the name of the derived subscription.
            return [
                'name' => $name,
                'subscriptions' => [
                    self::subscription($name, 'default', ['queue' => $queue], $config, $bestEffort, $path),
                ],
                'scheduler' => ['strategy' => 'weighted_fair'],
            ];
        }

        if (! is_array($subscriptions) || $subscriptions === []) {
            self::invalid($path.'.subscriptions', 'must contain at least one subscription');
        }

        $seenQueues = [];
        $compiled = [];
        foreach ($subscriptions as $alias => $entry) {
            $alias = (string) $alias;
            if ($alias === '') {
                self::invalid($path.'.subscriptions', 'subscription keys must be non-empty strings');
            }

            $subscriptionPath = $path.'.subscriptions.'.$alias;
            if (! is_array($entry)) {
                self::invalid($subscriptionPath, self::MSG_MUST_BE_ARRAY);
            }

            $queueName = self::string($entry['queue'] ?? null, $subscriptionPath.self::PATH_QUEUE);
            if (isset($seenQueues[$queueName])) {
                self::invalid($subscriptionPath.self::PATH_QUEUE, "duplicates the queue of subscription '{$seenQueues[$queueName]}'");
            }
            $seenQueues[$queueName] = $alias;

            $compiled[] = self::subscription($name, $alias, $entry, $config, $bestEffort, $subscriptionPath);
        }

        if ($queue !== null && ! isset($seenQueues[$queue])) {
            self::invalid(
                $path.self::PATH_QUEUE,
                sprintf(
                    "the queue key is ignored when subscriptions are defined and no subscription consumes '%s' — "
                    .'remove the key, or add it as a subscription (covered queues: %s)',
                    $queue,
                    implode(', ', array_keys($seenQueues)),
                ),
            );
        }

        return [
            'name' => $name,
            'subscriptions' => $compiled,
            'scheduler' => ['strategy' => 'weighted_fair'],
        ];
    }

    /**
     * Ack flags follow the reliable-mode rules: early_ack and no_ack both
     * require best_effort, and no_ack additionally requires early_ack.
     *
     * @param  array<string, mixed>  $subscription
     * @param  array<string, mixed>  $config
     * @return array{name: string, broker: string, queue: string, weight: int, prefetch: int|array{mode: string, initial: int, min: int, max: int, target_buffer_seconds: int}, early_ack: bool, no_ack: bool}
     */
    private static function subscription(string $name, string $alias, array $subscription, array $config, bool $bestEffort, string $path): array
    {
        self::rejectUnknownKeys(
            $subscription,
            ['queue', 'weight', 'prefetch', 'early_ack', 'no_ack'],
            $path,
        );

        $earlyAck = self::boolean($subscription['early_ack'] ?? false, $path.'.early_ack');
        if ($earlyAck && ! $bestEffort) {
            self::invalid($path.'.early_ack', 'early_ack is not allowed in reliable mode — set best_effort=true to opt in');
        }

        $noAck = self::boolean($subscription['no_ack'] ?? false, $path.self::PATH_NO_ACK);
        if ($noAck && ! $earlyAck) {
            self::invalid($path.self::PATH_NO_ACK, "no_ack=true requires early_ack=true for subscription '{$alias}'");
        }
        // no_ack => best_effort holds transitively: no_ack implies early_ack
        // (checked above) and early_ack implies best_effort (checked above).

        return [
            'name' => $alias,
            'broker' => $name,
            'queue' => self::string($subscription['queue'] ?? null, $path.self::PATH_QUEUE),
            'weight' => self::positiveInt($subscription['weight'] ?? 1, $path.'.weight', 65535),
            'prefetch' => self::prefetch(
                $subscription['prefetch'] ?? ($config['prefetch'] ?? 64),
                $path.'.prefetch',
                $earlyAck,
                $noAck,
            ),
            'early_ack' => $earlyAck,
            'no_ack' => $noAck,
        ];
    }

    /**
     * A plain integer compiles to a fixed prefetch (unchanged wire form); an
     * env-style integer string casts the same way, and a JSON object string
     * (the documented `RABBIT_RS_PREFETCH` env form) decodes into the `fixed`
     * or `adaptive` array form. The `fixed` array form does the same, and the
     * `adaptive` form rides through to the native config — which learns the
     * job duration and adjusts the broker prefetch between min and max.
     * Adaptive requires consumer acknowledgements: it is meaningless with
     * early_ack or no_ack, where the settlement latency the EWMA learns does
     * not exist.
     *
     * @return int|array{mode: string, initial: int, min: int, max: int, target_buffer_seconds: int}
     */
    private static function prefetch(mixed $prefetch, string $path, bool $earlyAck, bool $noAck): int|array
    {
        if (is_string($prefetch) && str_starts_with(ltrim($prefetch), '{')) {
            try {
                $prefetch = json_decode($prefetch, true, 512, JSON_THROW_ON_ERROR);
            } catch (\JsonException) {
                self::invalid($path, 'must be an integer or a JSON object (fixed or adaptive prefetch)');
            }
            if (! is_array($prefetch) && ! is_int($prefetch)) {
                self::invalid($path, 'must be an integer or a JSON object (fixed or adaptive prefetch)');
            }
        }
        if (is_int($prefetch) || is_string($prefetch)) {
            return self::positiveInt($prefetch, $path, 65535);
        }
        if (! is_array($prefetch)) {
            self::invalid($path, 'must be an integer or an array with a mode');
        }

        $mode = $prefetch['mode'] ?? null;
        if ($mode === 'fixed') {
            return self::positiveInt($prefetch['value'] ?? null, $path.'.value', 65535);
        }
        if ($mode === 'adaptive') {
            $min = self::positiveInt($prefetch['min'] ?? null, $path.'.min', 65535);
            $max = self::positiveInt($prefetch['max'] ?? null, $path.'.max', 65535);
            if ($max < $min) {
                self::invalid($path.'.max', 'must be greater than or equal to min');
            }
            $initial = self::positiveInt($prefetch['initial'] ?? null, $path.'.initial', 65535);
            if ($initial < $min || $initial > $max) {
                self::invalid($path.'.initial', 'must be within [min, max]');
            }
            $targetBufferSeconds = self::positiveInt(
                $prefetch['target_buffer_seconds'] ?? null,
                $path.'.target_buffer_seconds',
            );
            if ($earlyAck || $noAck) {
                self::invalid(
                    $path.self::PATH_MODE,
                    'adaptive prefetch requires consumer acknowledgements: early_ack and no_ack must be false',
                );
            }

            return [
                'mode' => 'adaptive',
                'initial' => $initial,
                'min' => $min,
                'max' => $max,
                'target_buffer_seconds' => $targetBufferSeconds,
            ];
        }

        self::invalid($path.self::PATH_MODE, 'must be fixed or adaptive');
    }

    /**
     * safety is the only wire-level opt-out (safe confirms+mandatory, unsafe
     * and blind neither — the core gates confirms and mandatory on the safety
     * mode, where unsafe performs a synchronous socket write without outcome
     * tracking). The confirms/mandatory fields below are deprecated wire
     * fields the core ignores: the core config rejects mandatory=false
     * (Round G #78) and the publisher actor branches on the safety mode,
     * never on these flags. flush_interval is the publish buffer's age-flush
     * trigger (issue #194): it only batches PHP-to-transport boundary
     * crossings and never affects connections.
     *
     * @param  array<string, mixed>  $config
     * @return array{safety: string, confirms: bool, mandatory: bool, confirm_timeout: int, flush_interval: int}
     */
    private static function publisher(array $config, string $path): array
    {
        $safety = self::safetyMode($config['safety'] ?? 'safe', $path.'.safety');

        return [
            'safety' => $safety,
            'confirms' => $safety !== 'blind',
            'mandatory' => true,
            'confirm_timeout' => self::confirmTimeout($config['confirm_timeout'] ?? 30_000, $path.'.confirm_timeout'),
            'flush_interval' => self::flushInterval($config['flush_interval'] ?? self::DEFAULT_PUBLISH_FLUSH_INTERVAL_MS, $path.'.flush_interval'),
        ];
    }

    private static function safetyMode(mixed $mode, string $path): string
    {
        if (! is_string($mode) || ! in_array($mode, ['safe', 'unsafe', 'blind'], true)) {
            self::invalid($path, 'must be safe, unsafe, or blind');
        }

        return $mode;
    }

    /**
     * `auto_subscribe` is removed in v1 (issue #164-2): runtime
     * worker-profile registration is not supported, so the option could only
     * produce the native `unknown worker profile` error at first pop. The
     * key is rejected wherever the merged config carries it (connection or
     * package defaults) with the migration path.
     *
     * @param  array<string, mixed>  $config
     */
    private static function rejectAutoSubscribe(array $config, string $path): void
    {
        if (array_key_exists('auto_subscribe', $config)) {
            self::invalid(
                $path.'.auto_subscribe',
                'auto_subscribe is removed in v1: '
                .'runtime worker-profile registration is not supported — '
                .'declare the queue profile explicitly (queue key or subscriptions)',
            );
        }
    }

    private static function confirmTimeout(mixed $value, string $path): int
    {
        $value = self::integer($value, $path);
        if ($value < 1000) {
            self::invalid($path, 'must be at least 1000');
        }

        return $value;
    }

    /**
     * Publish buffer age-flush trigger, mirrored from the core bound
     * (`publisher.flush_interval`): 0..3600000 ms, default 1 ms.
     */
    private static function flushInterval(mixed $value, string $path): int
    {
        $value = self::integer($value, $path);
        if ($value < 0 || $value > self::MAX_PUBLISH_FLUSH_INTERVAL_MS) {
            self::invalid($path, 'must be between 0 and '.self::MAX_PUBLISH_FLUSH_INTERVAL_MS);
        }

        return $value;
    }

    /**
     * @param  array<string, mixed>  $config
     * @return array{wait_timeout: int, max_attempts: int}
     */
    private static function consumer(array $config, string $path): array
    {
        $waitTimeout = self::integer($config['wait_timeout'] ?? self::DEFAULT_CONSUMER_WAIT_TIMEOUT_MS, $path.'.wait_timeout');
        if ($waitTimeout < 1000 || $waitTimeout > self::MAX_CONSUMER_WAIT_TIMEOUT_MS) {
            self::invalid($path.'.wait_timeout', 'must be between 1000 and '.self::MAX_CONSUMER_WAIT_TIMEOUT_MS);
        }

        return [
            'wait_timeout' => $waitTimeout,
            'max_attempts' => self::positiveInt($config['max_attempts'] ?? self::DEFAULT_MAX_ATTEMPTS, $path.'.max_attempts'),
        ];
    }

    /**
     * @return array{mode: string, buckets: list<int>, max_buckets: int, queue_expiry_margin: int, reliable?: array{max_messages: int, max_bytes: int, destinations: list<array{exchange: string, routing_key: string}>}}
     */
    private static function delay(mixed $delay, string $path): array
    {
        if (! is_array($delay)) {
            self::invalid($path, self::MSG_MUST_BE_ARRAY);
        }
        self::rejectUnknownKeys($delay, ['mode', 'buckets', 'max_buckets', 'queue_expiry_margin', 'reliable'], $path);

        $mode = $delay['mode'] ?? 'auto';
        if (! is_string($mode) || ! in_array($mode, ['auto', 'plugin', 'ttl', 'ttl_reliable'], true)) {
            self::invalid($path.self::PATH_MODE, 'must be auto, plugin, ttl, or ttl_reliable');
        }

        $buckets = $delay['buckets'] ?? [1, 5, 30, 120];
        if (! is_array($buckets) || $buckets === []) {
            self::invalid($path.'.buckets', 'must contain at least one bucket');
        }
        $normalizedBuckets = [];
        foreach ($buckets as $index => $bucket) {
            $normalizedBuckets[] = self::positiveInt($bucket, $path.'.buckets.'.$index, $mode === 'ttl_reliable' ? 4_294_967 : null);
        }

        $maxBuckets = self::positiveInt($delay['max_buckets'] ?? 8, $path.'.max_buckets');
        if (count($normalizedBuckets) > $maxBuckets) {
            self::invalid($path.'.buckets', "bucket count exceeds configured maximum {$maxBuckets}");
        }

        $compiled = [
            'mode' => $mode,
            'buckets' => $normalizedBuckets,
            'max_buckets' => $maxBuckets,
            'queue_expiry_margin' => self::positiveInt($delay['queue_expiry_margin'] ?? 60, $path.'.queue_expiry_margin'),
        ];

        if ($mode === 'ttl_reliable') {
            $compiled['reliable'] = self::reliableDelay($delay['reliable'] ?? null, $path.'.reliable');
        } elseif (array_key_exists('reliable', $delay)) {
            self::invalid($path.'.reliable', 'is only valid for ttl_reliable mode');
        }

        return $compiled;
    }

    /**
     * @return array{max_messages: int, max_bytes: int, destinations: list<array{exchange: string, routing_key: string}>}
     */
    private static function reliableDelay(mixed $reliable, string $path): array
    {
        if (! is_array($reliable)) {
            self::invalid($path, self::MSG_MUST_BE_ARRAY);
        }
        self::rejectUnknownKeys($reliable, ['max_messages', 'max_bytes', 'destinations'], $path);
        $maxMessages = self::reliableLimit($reliable['max_messages'] ?? null, $path.'.max_messages');
        $maxBytes = self::reliableLimit($reliable['max_bytes'] ?? null, $path.'.max_bytes');
        $entries = $reliable['destinations'] ?? null;
        if (! is_array($entries) || ! array_is_list($entries) || count($entries) < 1 || count($entries) > 128) {
            self::invalid($path.'.destinations', 'must be a list of 1 to 128 destinations');
        }

        $destinations = [];
        foreach ($entries as $index => $entry) {
            $entryPath = $path.'.destinations.'.$index;
            if (! is_array($entry)) {
                self::invalid($entryPath, self::MSG_MUST_BE_ARRAY);
            }
            self::rejectUnknownKeys($entry, ['exchange', 'routing_key'], $entryPath);
            $destination = [];
            foreach (['exchange', 'routing_key'] as $field) {
                $value = self::string($entry[$field] ?? null, $entryPath.'.'.$field, true);
                if (strlen($value) > 255 || str_contains($value, "\0") || preg_match('//u', $value) !== 1) {
                    self::invalid($entryPath.'.'.$field, 'must be valid UTF-8, at most 255 bytes, without NUL');
                }
                $destination[$field] = $value;
            }
            if (in_array($destination, $destinations, true)) {
                self::invalid($entryPath, 'duplicate destination');
            }
            $destinations[] = $destination;
        }

        return ['max_messages' => $maxMessages, 'max_bytes' => $maxBytes, 'destinations' => $destinations];
    }

    private static function reliableLimit(mixed $value, string $path): int
    {
        if (is_string($value) && preg_match('/^\d+$/', $value) === 1) {
            $digits = ltrim($value, '0');
            $limit = (string) PHP_INT_MAX;
            if (strlen($digits) > strlen($limit) || (strlen($digits) === strlen($limit) && strcmp($digits, $limit) > 0)) {
                self::invalid($path, 'exceeds the supported integer range');
            }
        }

        return self::positiveInt($value, $path);
    }

    /**
     * @param  array<string, mixed>  $config
     * @return array{queue: array{type: string, durable: bool, delivery_limit: ?int}, dead_letter: ?array<string, mixed>}
     */
    private static function topology(array $config, string $path): array
    {
        $type = $config['queue_type'] ?? 'quorum';
        if (! is_string($type) || ! in_array($type, ['quorum', 'classic'], true)) {
            self::invalid($path.'.queue_type', 'must be quorum or classic');
        }

        $durable = self::boolean($config['queue_durable'] ?? true, $path.'.queue_durable');
        if ($type === 'quorum' && ! $durable) {
            self::invalid(
                $path.'.queue_durable',
                'quorum queues are always durable — set queue_durable=true or queue_type=classic',
            );
        }

        $deliveryLimit = $config['delivery_limit'] ?? null;
        if ($deliveryLimit !== null) {
            $deliveryLimit = self::positiveInt($deliveryLimit, $path.'.delivery_limit');
        }

        $deadLetter = self::deadLetter($config['dead_letter'] ?? null, $path.'.dead_letter');

        // RabbitMQ 4.x accepts `x-delivery-limit` only on quorum queues; reject
        // the classic combination here (before the dead_letter coupling) so the
        // misconfiguration surfaces without the extension loaded.
        if ($type === 'classic' && $deliveryLimit !== null) {
            self::invalid(
                $path.'.delivery_limit',
                'delivery_limit is only supported on quorum queues — '
                .'remove it or set queue_type=quorum',
            );
        }

        if ($deliveryLimit !== null && $deadLetter === null) {
            self::invalid(
                $path.'.dead_letter',
                'dead_letter must be configured when delivery_limit is set — '
                .'without it, poison messages are silently dropped by the quorum queue',
            );
        }

        return [
            'queue' => [
                'type' => $type,
                'durable' => $durable,
                'delivery_limit' => $deliveryLimit,
            ],
            'dead_letter' => $deadLetter,
        ];
    }

    /**
     * @return array<string, mixed>|null
     */
    private static function deadLetter(mixed $deadLetter, string $path): ?array
    {
        if ($deadLetter === null) {
            return null;
        }
        if (! is_array($deadLetter)) {
            self::invalid($path, 'must be null or an array');
        }
        self::rejectUnknownKeys($deadLetter, ['exchange', 'queue', 'routing_key'], $path);

        $routingKey = $deadLetter['routing_key'] ?? null;
        if ($routingKey !== null && (! is_string($routingKey) || $routingKey === '')) {
            self::invalid($path.'.routing_key', 'must be null or a non-empty string');
        }

        return [
            'enabled' => true,
            'exchange' => self::string($deadLetter['exchange'] ?? null, $path.'.exchange'),
            'queue' => self::string($deadLetter['queue'] ?? null, $path.self::PATH_QUEUE),
            'routing_key' => $routingKey,
        ];
    }

    /**
     * null publishes through the default exchange (direct-to-queue); an
     * explicit value must be a string (empty string is the default exchange).
     *
     * @param  array<string, mixed>  $config
     */
    private static function exchange(array $config, string $path): string
    {
        $exchange = array_key_exists('exchange', $config) ? $config['exchange'] : 'laravel.jobs';
        if ($exchange === null) {
            return '';
        }
        if (! is_string($exchange)) {
            self::invalid($path.'.exchange', 'must be a string or null');
        }

        return $exchange;
    }

    /**
     * null means "no routing key" (default-exchange and fanout usage).
     *
     * @param  array<string, mixed>  $config
     */
    private static function routingKey(array $config, string $path): string
    {
        $routingKey = array_key_exists('routing_key', $config) ? $config['routing_key'] : '{queue}';
        if ($routingKey === null) {
            return '';
        }
        if (! is_string($routingKey)) {
            self::invalid($path.'.routing_key', 'must be a string or null');
        }

        return $routingKey;
    }

    private static function topologyMode(mixed $mode, string $path): string
    {
        if (! is_string($mode) || ! in_array($mode, ['declare', 'verify', 'external'], true)) {
            self::invalid($path, 'must be declare, verify, or external');
        }

        return $mode;
    }

    /**
     * Management API base URL is a Laravel-only key (used by rabbit-rs:status,
     * not by the native extension): validated here, never propagated to native
     * config. Null or blank disables the feature.
     */
    private static function managementUrl(mixed $url, string $path): void
    {
        if ($url === null || (is_string($url) && trim($url) === '')) {
            return;
        }
        if (! is_string($url)) {
            self::invalid($path, self::MSG_MUST_BE_NULL_OR_STRING);
        }
    }

    private static function string(mixed $value, string $path, bool $allowEmpty = false): string
    {
        if (! is_string($value) || (! $allowEmpty && $value === '')) {
            self::invalid($path, $allowEmpty ? 'must be a string' : 'must be a non-empty string');
        }

        return $value;
    }

    /**
     * Casts a config value to bool, accepting Laravel env() strings (e.g.
     * "1", "true") and rejecting anything else strictly. Public so the
     * connector casts the framework keys it reads raw (after_commit) with
     * the same rules and error paths as compilation.
     */
    public static function boolean(mixed $value, string $path): bool
    {
        if (is_bool($value)) {
            return $value;
        }

        // Laravel env() returns strings for .env flags (e.g. '1', 'true'),
        // so accept those forms and reject anything else strictly.
        if (is_string($value)) {
            $normalized = filter_var($value, FILTER_VALIDATE_BOOLEAN, FILTER_NULL_ON_FAILURE);
            if ($normalized !== null) {
                return $normalized;
            }
        }

        self::invalid($path, 'must be a boolean or an env-style boolean string (e.g. "1", "true")');
    }

    /**
     * Casts a config value to int, accepting signed digit strings (Laravel
     * env() returns strings for .env numbers, e.g. "64") and rejecting
     * anything else strictly; the caller range-checks. Public so the
     * connector casts the framework keys it reads raw (block_for) with the
     * same rules and error paths as compilation.
     */
    public static function integer(mixed $value, string $path): int
    {
        if (is_int($value)) {
            return $value;
        }

        // Laravel env() returns strings for .env numbers (e.g. '64'), so
        // accept signed integer strings and let the caller range-check.
        if (is_string($value) && preg_match('/^-?\d+$/', $value) === 1) {
            return (int) $value;
        }

        self::invalid($path, 'must be an integer or an env-style integer string (e.g. "64")');
    }

    private static function positiveInt(mixed $value, string $path, ?int $max = null): int
    {
        $value = self::integer($value, $path);
        if ($value < 1) {
            self::invalid($path, 'must be a positive integer');
        }
        if ($max !== null && $value > $max) {
            self::invalid($path, 'must be at most '.$max);
        }

        return $value;
    }

    /**
     * @param  array<mixed>  $section
     * @param  list<string>  $known
     */
    private static function rejectUnknownKeys(array $section, array $known, string $path): void
    {
        foreach (array_keys($section) as $key) {
            if (! in_array($key, $known, true)) {
                self::invalid($path.'.'.$key, 'unknown key');
            }
        }
    }

    private static function invalid(string $path, string $message): never
    {
        throw new InvalidArgumentException($path.': '.$message);
    }
}
