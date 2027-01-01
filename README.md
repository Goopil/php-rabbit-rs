# Rabbit RS

> **Keep writing PHP. Let Rust handle RabbitMQ.**

[![CI](https://github.com/Goopil/php-rabbit-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/Goopil/php-rabbit-rs/actions/workflows/ci.yml)
[![Release](https://github.com/Goopil/php-rabbit-rs/actions/workflows/release.yml/badge.svg)](https://github.com/Goopil/php-rabbit-rs/actions/workflows/release.yml)
[![Codecov](https://img.shields.io/codecov/c/github/Goopil/php-rabbit-rs/main)](https://codecov.io/gh/Goopil/php-rabbit-rs)
[![Quality Gate](https://sonarcloud.io/api/project_badges/measure?project=Goopil_php-rabbit-rs&metric=alert_status)](https://sonarcloud.io/dashboard?id=Goopil_php-rabbit-rs)
[![CodSpeed](https://img.shields.io/endpoint?url=https://codspeed.io/badge.json)](https://app.codspeed.io/Goopil/php-rabbit-rs?utm_source=badge)
[![Packagist](https://img.shields.io/packagist/v/goopil/rabbit-rs-laravel)](https://packagist.org/packages/goopil/rabbit-rs-laravel)
[![PHP](https://img.shields.io/badge/PHP-8.2%20%7C%208.3%20%7C%208.4%20%7C%208.5%20%7C%208.6%20NTS%20%2B%20ZTS-informational)](https://www.php.net/supported-versions.php)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](https://opensource.org/licenses/MIT)

Rabbit RS is a RabbitMQ client for PHP backed by a native Rust extension, with an optional Laravel queue driver. Use the extension directly in any PHP application, or keep Laravel's standard queue API while Rabbit RS handles connections, publisher confirms, recovery, and long-running consumption.

The product is built around one feature: the **long-running consumer** — a worker that multiplexes many queues per broker connection, survives broker restarts and network failures, and keeps settling deliveries through recovery without manual intervention. A supervised fan-out command runs one worker per connection to span vhosts and brokers.

Delivery targets **at-least-once** in the confirmed path: silent loss is unacceptable, and duplicates must remain identifiable. [Known limitations](docs/reference.md#reliability) include failed-job persistence and late publication retries; those scenarios are not yet certified against the contract.

## Quick start: Laravel

You need PHP 8.2–8.5, Laravel 12 or 13, [PIE](https://github.com/php/pie), and a reachable RabbitMQ 4.2.9+ broker. The examples below use a local broker with `guest` credentials; configure your own credentials for other environments. For plain PHP, follow the [native extension guide](docs/getting-started.md).

**Step 1 — Install the native extension:**

```bash
pie install goopil/rabbit-rs-native
php --ri rabbit_rs
```

**Step 2 — Install the Laravel queue driver:**

```bash
composer require goopil/rabbit-rs-laravel
```

**Step 3 — Configure the connection:**

Add a rabbit-rs connection to `config/queue.php` (one connection = one broker = one native pool):

```php
'connections' => [
    'rabbit-rs' => [
        'driver' => 'rabbit-rs',
        'queue' => env('RABBIT_RS_QUEUE', 'default'),
        'hosts' => env('RABBIT_RS_HOSTS', '127.0.0.1:5672'),
        'vhost' => env('RABBIT_RS_VHOST', '/'),
        'username' => env('RABBIT_RS_USERNAME', 'guest'),
        'password' => env('RABBIT_RS_PASSWORD', 'guest'),
    ],
],
```

Configuration is connection-first — broker, credentials, routes, safety mode, and worker profile all live on the queue connection. The full reference (every key, defaults, validation, and the safety modes) is [packages/laravel-queue/docs/reference.md](packages/laravel-queue/docs/reference.md#configuration). Optionally publish the cross-cutting defaults:

```bash
php artisan vendor:publish --tag="rabbit-rs-config"
```

**Step 4 — Publish and consume a job:**

Set `QUEUE_CONNECTION=rabbit-rs` in `.env` (and rebuild Laravel's config cache if applicable), or choose the connection explicitly when dispatching. For an existing queued job:

```php
use App\Jobs\ProcessOrder;

ProcessOrder::dispatch(42)->onConnection('rabbit-rs');
```

```bash
# Consume
php artisan queue:work rabbit-rs
# or the supervised fan-out across every rabbit-rs connection:
php artisan rabbit-rs:work
```

No extra configuration required: pop the queue directly — it is the connection's `queue` key — or declare more queues under the `subscriptions` escape hatch. A pop addressed to one queue of a multi-queue connection gets a dedicated single-queue consumer, so it never draws from the sibling queues (see [packages/laravel-queue/docs/reference.md](packages/laravel-queue/docs/reference.md#implicit-profiles)).

## Smoke test

Run this once after installing — it proves the extension, the broker, and the AMQP path work before you wire anything else. The default delay mode needs the delayed-message plugin; the script switches to TTL mode so it works on a stock broker.

**1. Check the extension loads:**

```bash
php --ri rabbit_rs
# rabbit_rs
#
# Version => 0.5.0
```

**2. Publish one confirmed message, consume it, ack it** — save as `rabbit-rs-smoke.php`:

```php
<?php

// Publish one message, consume it back, ack it. Exits non-zero on failure.
$hosts = getenv('RABBIT_RS_HOSTS') ?: '127.0.0.1:5672';
[$host, $port] = array_pad(explode(':', $hosts, 2), 2, '5672');
// A per-run queue isolates concurrent runs; it is deleted on success.
$queue = 'rabbit-rs-smoke-' . bin2hex(random_bytes(4));

$pool = new Goopil\RabbitRs\Pool([
    'brokers' => [[
        'name' => 'default',
        'hosts' => [['host' => $host, 'port' => (int) $port]],
        'vhost' => getenv('RABBIT_RS_VHOST') ?: '/',
        'credentials' => [
            'username' => getenv('RABBIT_RS_USERNAME') ?: 'guest',
            'password' => getenv('RABBIT_RS_PASSWORD') ?: 'guest',
        ],
        'tls' => ['enabled' => false],
        'heartbeat' => 30,
    ]],
    'workers' => [[
        'name' => 'default',
        'subscriptions' => [[
            'name' => 'smoke',
            'broker' => 'default',
            'queue' => $queue,
            'weight' => 1,
            'prefetch' => 16,
        ]],
        'scheduler' => ['strategy' => 'weighted_fair'],
    ]],
    'topology_mode' => 'declare',
    'delay' => ['mode' => 'ttl'], // stock brokers have no delayed-message plugin
]);

$id = bin2hex(random_bytes(16));
$pool->publish([
    'broker' => 'default',
    'exchange' => '',
    'routing_key' => $queue,
    'payload' => json_encode(['smoke' => $id]),
    'message_id' => $id,
    'timeout_ms' => 5000,
]);
$pool->flush();

$consumer = $pool->consumer('default');
$delivery = $consumer->next(5000);
if ($delivery === null) {
    fwrite(STDERR, "FAIL: our message was not delivered within 5 s\n");
    exit(1);
}
$payload = json_decode($delivery->payload(), true);
$delivery->ack();
$consumer->close();

if (($payload['smoke'] ?? null) !== $id) {
    fwrite(STDERR, "FAIL: received a different message than the one published\n");
    exit(1);
}
$pool->deleteQueue('default', $queue);
$pool->close();
echo "OK: published, confirmed, consumed and acked ({$payload['smoke']})\n";
```

```bash
RABBIT_RS_HOSTS=127.0.0.1:5672 php rabbit-rs-smoke.php
# OK: published, confirmed, consumed and acked (d66be13991e0e9b8393bf0e317c78141)
```

**3. Laravel end to end** (driver installed): dispatch a job, drain it once, and look for `DONE` — the job ran and its ack was submitted. Settlement is asynchronous (`ack()` is fire-and-forget): at-least-once means a worker crash right after `DONE` can still cause a redelivery.

```bash
php artisan tinker --execute="App\Jobs\ProcessOrder::dispatch(42)->onConnection('rabbit-rs');"
php artisan queue:work rabbit-rs --once
# App\Jobs\ProcessOrder .. RUNNING
# App\Jobs\ProcessOrder .. 7.56ms DONE
```

Anything else — wrong credentials surface as `ACCESS-REFUSED`, an unreachable broker as a connection error naming the message id — see [Troubleshooting](docs/reference.md#troubleshooting).

## What it does

- **Long-running consumer** — one worker multiplexes subscriptions across many queues on its connection and survives broker restarts without manual intervention
- **At-least-once delivery** — publisher confirms and mandatory routing enabled by default; every publish is tracked to ACK, return, or timeout
- **Deterministic recovery** — connection, channels, exchanges, queues, bindings, QoS, then consumers, in a fixed order
- **Weighted-fair scheduling** — proportional delivery shares across subscriptions by weight
- **Connection-generation-aware tokens** — stale ACKs are rejected so RabbitMQ redelivers
- **Bounded replay buffer** — unconfirmed publications survive connection recovery in bounded memory, replayed with the same `message_id`
- **Multi-broker fan-out** — a vhost owns a distinct AMQP connection; define one connection per broker/vhost and `rabbit-rs:work` supervises them all
- **Auto-scaling supervisor** — `rabbit-rs:work` grows its fleet under load and releases idle workers, driven by management-API queue depth (`--min-workers`/`--max-workers`), with one-shot `--once`/`--stop-when-empty` modes for CI drains
- **Octane lifecycle** — flush, reload, and stop hooks prevent channel leaks
- **No unsafe Rust** — `#![forbid(unsafe_code)]` across the entire workspace

> On the lab consumption workload (transport harness, unit pop+ack — php-amqplib pulls one `basic_get` per message, rabbit-rs runs a pushed subscription with prefetch 64 and manual acks; the publish side is blind on both), rabbit-rs reaches **12 963 ops/s against 2 255 ops/s** for php-amqplib on the same session, interleaved runs (10 000 msgs/round × 10 rounds), with 0 losses and 0 duplicates in every archived run. Harness, methodology, and archived results: [benchmarks/README.md](benchmarks/README.md); the numbers above are from [benchmarks/results/round-2-rebench/README.md](benchmarks/results/round-2-rebench/README.md).

## Support contract

| Dimension | Support |
|-----------|---------|
| PHP | 8.2–8.6 — NTS and ZTS on Linux; NTS only on macOS (ZTS deferred) |
| Laravel | 12 and 13 (for the Laravel queue driver) |
| SAPIs | CLI, PHP-FPM, and Octane (FrankenPHP, RoadRunner, Open Swoole, Swoole) |
| RabbitMQ | 4.2.9 or newer (the CI lab runs 4.2.9) |
| Platforms | Linux x86_64 or ARM64 (glibc or musl) — pre-compiled binaries via PIE; macOS ARM64 — pre-compiled binary from [GitHub Releases](https://github.com/Goopil/php-rabbit-rs/releases) and Homebrew |
| Native extension | `ext-rabbit_rs` as a Composer suggestion (version range declared in the driver's `composer.json`): `composer install` succeeds without it, and connections fail at resolution with a typed error until you `pie install goopil/rabbit-rs-native` |
| Delivery | At-least-once in the confirmed delivery path; duplicates are possible and redelivery counters provide partial signals |

- **Rust** 1.99.1 (contributors only — see [Contributing](#contributing))

### Compatibility tiers

Three tiers, from strongest to weakest guarantee — don't infer one from another:

| Tier | PHP | Laravel | Platforms | Broker |
|------|-----|---------|-----------|--------|
| **Tested in CI** — broker-level functional proof (scope varies by platform) | 8.4, 8.5, 8.6 | 12, 13 | Every commit: framework tests across the matrix; broker integration + recovery chaos on Linux x86_64 (PHP 8.6). Nightly: Docker smoke on glibc/musl, x86_64/arm64 (PHP 8.4). Manual dispatch only: macOS ARM64 smoke — non-blocking, no recovery | RabbitMQ 4.2.9 |
| **Supported** — pre-compiled binaries shipped per release, load-smoked and attested; the runtime path is shared with a CI-proven sibling | 8.2–8.6 (NTS + ZTS on Linux, NTS on macOS) | 12, 13 | Linux x86_64/arm64 × glibc/musl; macOS ARM64 | RabbitMQ 4.2.9+ |
| **Should work** — no binaries, untested by us | 8.2+ (source build) | 12, 13 (enforced by Composer) | anything the source builds on | any AMQP 0-9-1 broker implementing the RabbitMQ extensions your config needs — the default safe mode requires publisher confirms |

PHP 8.6 ships pre-compiled release artifacts as of 0.5.0; its NTS cells pin the dedicated `php:8.6-nts*` base images (the default 8.6 `cli`/`fpm` tags alias the ZTS build). What each shipped cell is proven for at the broker level (functional vs build-only) is detailed in the [distribution model](docs/reference.md#distribution-model).

## Distribution channels

| Package | Channel | Purpose |
|---------|---------|---------|
| `goopil/rabbit-rs-native` | [PIE](https://github.com/php/pie) | Native PHP extension (Linux and macOS binaries) |
| `goopil/rabbit-rs-laravel` | [Packagist](https://packagist.org) | Laravel queue driver (PHP source) |
| `rabbit-rs` | [Homebrew](https://github.com/Goopil/homebrew-rabbit-rs) | Native PHP extension (macOS binary, alternative to PIE) |
| `ghcr.io/goopil/php-rabbit-rs` | Docker install images | Copy the pre-compiled extension into your PHP image (Linux) |

PIE selects the correct pre-compiled binary for your PHP version, architecture, operating system, libc, and thread-safety mode. Composer installs the Laravel bridge but does **not** install, verify, or modify system PHP: `ext-rabbit_rs` is a Composer suggestion, and the driver fails at connection resolution until the extension is loaded (PIE installs the binary).

- Linux: PIE (Quick start above) or the Docker install images below.
- macOS (Homebrew or manual binary): [docs/reference.md](docs/reference.md#installation).

Docker (Linux) — copy the pre-compiled extension into your PHP image, no build tools, no PIE step:

```dockerfile
COPY --from=ghcr.io/goopil/php-rabbit-rs:latest-php8.6 /usr/local/ /usr/local/
```

Tags: `latest-php8.2` through `latest-php8.6`, `-alpine` variants (`libgcc` bundled), and version-pinned tags (`v0.5.0-php8.6-alpine`), published on each release by [install-images.yml](.github/workflows/install-images.yml). The images carry the NTS binary only: they COPY over NTS bases — `php:N-cli` for 8.2–8.5, the dedicated `php:N-nts` tags for 8.6 (whose default `cli`/`fpm` tags alias the ZTS build). For ZTS (e.g. the official FrankenPHP images), install via PIE or download the Linux ZTS release assets directly (see [Octane notes](packages/laravel-queue/docs/octane.md)). <!-- x-release-please-version -->

PECL, Debian/RPM/APK packages, Composer binary plugins, and full PHP images bundling the extension are explicitly out of scope for V1 — see [Installation](docs/reference.md#installation).

## Stability

Stability is proven by scheduled kill-soaks, not by hope. The nightly soak
runs a sustained publish/consume worker against a real RabbitMQ cluster and
kills the broker repeatedly: the archived 60-minute run completed with
**0 missing messages** and **297/297 automatic reconnects**
(`benchmarks/results/round-k-soak/`), and every scenario in the chaos suite
asserts the zero-loss invariant. Results are re-verified nightly in CI
([soak workflow](https://github.com/Goopil/php-rabbit-rs/actions/workflows/soak.yml)).

Delivery stays **at-least-once** under all of it — see
[Limitations](#limitations) for what that means in practice.

## Limitations

Read before betting a pipeline on this.

1. **At-least-once means duplicates are possible.** A worker crash, connection loss, or replay after an ambiguous publish can cause processing more than once: **jobs must be idempotent**. Broker redelivery counters are useful signals but do not identify every duplicate, especially a republished message. See [Reliability](docs/reference.md#measuring-duplicates).
2. **The replay buffer is in-process memory, not durability.** Unconfirmed publications survive *connection* recovery in a bounded in-process buffer (1024 publications / 64 MiB by default) and are replayed with the same `message_id` and original deadline, with one fresh deadline if it expires while parked during recovery. A **PHP process crash empties it**: the broker may never have received those messages, and nothing redelivers them to you. Broker redelivery after a crash covers the consume side (duplicates, not loss) — it is not publish durability. For cross-process durability you need an **external outbox**, which Rabbit RS does not include ([What the replay buffer is not](docs/reference.md#what-the-replay-buffer-is-not)).

## Documentation

### Laravel queue driver

- [Get started](packages/laravel-queue/docs/getting-started.md) — install the driver and process your first job.
- [Use Rabbit RS with Laravel](packages/laravel-queue/docs/usage.md) — dispatch jobs, run workers, handle failures, and test.
- [Choose delivery modes](packages/laravel-queue/docs/delivery-modes.md) — idempotent effects, fire-and-forget, and combining modes.
- [Configure and operate](packages/laravel-queue/docs/reference.md) — connection settings, topology, diagnostics, and deployment.
- [Migrate from laravel-queue-rabbitmq](packages/laravel-queue/docs/migration-from-laravel-queue-rabbitmq.md) — configuration mapping and behavioral differences.
- [Octane](packages/laravel-queue/docs/octane.md), [management API](packages/laravel-queue/docs/management-api.md), and [recipes](packages/laravel-queue/docs/recipes.md) — specific integrations and operational patterns.
- [Example application](examples/laravel/) — a job, Dockerfile, and supervisor configuration.

### PHP extension

- [Get started](docs/getting-started.md) — install the extension and publish and consume in plain PHP.
- [Use the PHP extension](docs/usage.md) — publish, consume, settle, recover, and inspect a pool.
- [PHP API signatures](crates/rabbit-rs-php/stubs/rabbit_rs.stub.php) — generated class, method, and configuration documentation.
- [Installation, reliability, and troubleshooting](docs/reference.md) — supported platforms, delivery guarantees, and common errors.
- [Migrate from php-amqplib](docs/migration-from-php-amqplib.md) — API mapping and semantic differences.

For contributors: [development](docs/development.md), [benchmarks](benchmarks/README.md), and [security policy](SECURITY.md).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full guide, and [docs/development.md](docs/development.md) for architecture, build system, test strategy, and common pitfalls. Quick reference:

```bash
cargo build -p rabbit-rs-php --features extension-tests   # build the extension
./scripts/check.sh                                        # quality gate: fmt + clippy + nextest + composer validate
```

## License

MIT. See [LICENSE](LICENSE).
