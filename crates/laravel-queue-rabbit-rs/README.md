# laravel-queue-rabbit-rs

A [RabbitMQ](https://www.rabbitmq.com) queue driver for the
[Laravel Rust](https://docs.rs/laravel-rust) framework, powered by
[`rabbit-rs-core`](../rabbit-rs-core) — native Rust AMQP with publisher
confirms, TTL delay buckets, and connection recovery.

```rust,ignore
use laravel_queue_rabbit_rs::RabbitMqQueueServiceProvider;

Application::configure()
    .with_providers(|providers| {
        providers.add(RabbitMqQueueServiceProvider);
    })
```

Connections select the driver with `"driver" => "rabbitmq"` and carry their
settings on the connection:

```json
{
    "hosts": [["localhost", 5672]],
    "vhost": "/orders-eu",
    "username": "rabbit_rs",
    "password": "…",
    "queue": "jobs"
}
```

## Settings

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `hosts` | `Vec<(String, u16)>` | required | Broker endpoints, tried in order until one accepts the connection (failover). |
| `vhost` | `String` | required | AMQP virtual host. Each vhost owns a distinct connection. |
| `username` / `password` | `String` | required | Credentials. Never rendered by `Debug`. |
| `queue` | `String` | required | The connection's default queue. It is declared (or verified) and consumed through the profile of the same name. |
| `exchange` | `Option<String>` | `None` | Publish exchange; empty string = AMQP default exchange. Core's route topology declares direct exchanges only. |
| `routing_key` | `Option<String>` | `"{queue}"` | Routing key template; `{queue}` expands to the dispatched queue's name. |
| `prefetch` | `u16` | — (required) | Consumer `basic.qos` prefetch. |
| `confirm_timeout` | `Duration` | — (required) | Publisher-confirm deadline per publish. |
| `topology` | `TopologyMode` | — (required) | `Declare` (driver owns topology), `Verify` (assert it exists), or `External` (broker-managed). |
| `queue_kind` | `QueueKind` | — (required) | `Quorum` or `Classic` for declared queues. |
| `tls` | `Option<TlsSettings>` | `None` | Optional CA cert, client cert/key, and server-name override. |

## Wire conventions

Both Rust and PHP drivers (`goopil/rabbit-rs-laravel`) sit on `rabbit-rs-core`
and share its wire conventions, so jobs published by one stack are consumable
by the other:

- Payloads are UTF-8 JSON with content type `application/json`.
- Every message carries a UUID `message_id`.
- The attempt count rides the `x-rabbit-rs-attempts` AMQP header. A first
  push starts at `1`; core resolves redeliveries from the broker's
  `x-delivery-count` (quorum queues) or the redelivered flag, and a delayed
  release rewrites the header with the next attempt.
- Delayed publishes are routed through per-bucket TTL delay queues
  (`rabbit-rs.delay.*`, quorum, dead-lettered back to the source queue), with
  `x-message-ttl` / `x-expires` arguments the driver manages.

### Documented limits

- **Delays snap to buckets.** A delay is served by the first TTL bucket that
  cannot deliver before the requested delay (default buckets: 1s, 5s, 30s,
  2min). A delay beyond the largest bucket fails the push explicitly instead
  of creating unbounded delay queues.
- **`clear` is an approximation.** The returned count is read immediately
  before the purge; AMQP has no atomic purge-and-count, so jobs published in
  between are counted but not purged.
- **`sizes` reports `pending` only**, marked `approximate`. Delayed jobs sit
  in delay buckets and reserved jobs are unacked deliveries; v0 does not
  attribute them back to the logical queue.
- **Interop is at-least-once, not byte-parity.** Envelopes published by the
  PHP driver carry its own metadata; this driver surfaces the shared core
  conventions (JSON payload, `message_id`, attempts header). Application
  payload shapes (`displayName`/`job`/`data`) pass through untouched — the
  driver never parses them.
- **Duplicate deliveries are permitted** by the at-least-once contract and
  remain identifiable via `message_id`; silent loss is not.

## Testing

- Unit and driver tests: `cargo test -p laravel-queue-rabbit-rs` (no broker
  needed; the mock transport and paused time make them deterministic).
- Real-broker tests: `./scripts/test-integration.sh` starts the lab and runs
  the `integration` feature's suites, including cross-stack interop through
  the broker's management API.
