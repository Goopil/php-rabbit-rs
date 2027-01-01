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

Connections select the driver with `"driver" => "rabbitmq"`; the provider
reads the connection's settings from the framework config:

```rust,ignore
use laravel_queue_rabbit_rs::{RabbitMqQueueServiceProvider, RabbitMqSettings, TlsSettings};

// Registered by RabbitMqQueueServiceProvider — each `rabbitmq` connection
// carries its settings as RabbitMqSettings:
let settings = RabbitMqSettings {
    hosts: vec![("localhost".to_owned(), 5672)],
    vhost: "/orders-eu".to_owned(),
    username: "rabbit_rs".to_owned(),
    password: "…".to_owned(),
    queue: "jobs".to_owned(),
    exchange: None,
    routing_key: None,
    prefetch: 10,
    confirm_timeout: std::time::Duration::from_secs(5),
    topology: rabbit_rs_core::config::TopologyMode::Declare,
    queue_kind: rabbit_rs_core::transport::QueueKind::Quorum,
    tls: None::<TlsSettings>,
};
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

The Rust driver and PHP driver (`goopil/rabbit-rs-laravel`) share AMQP
transport conventions. The integration suite publishes and consumes through
both real drivers using the agreed raw JSON payload format:

- Payloads are UTF-8 JSON with content type `application/json`.
- Every message carries a UUID `message_id`.
- Rust publications set the `x-rabbit-rs-attempts` AMQP header to `1`; raw PHP
  publications may omit it, in which case core starts at `1`. Core resolves
  redeliveries from the broker's `x-delivery-count` (quorum queues) or the
  redelivered flag. Every Laravel `release`, including `release(0)`, republishes
  with the next attempt in the header, waits for publisher confirmation, then
  acknowledges the original.
- Delayed publishes are routed through per-bucket TTL delay queues
  (`rabbit-rs.delay.*`, quorum, dead-lettered back to the source queue) with
  `x-message-ttl` and reliable quorum dead-lettering arguments; occupied
  buckets have no `x-expires`.

This is a transport/payload contract only. It does not make an ordinary
Laravel PHP serialized job executable by a Rust worker, or a Rust worker's
payload executable as a Laravel job object.

### Documented limits

- **Laravel owns the retry limit.** The Rust driver disables the core's
  default attempt cap so that Laravel can apply the job's configured `tries`;
  a directly supplied core config with a non-null `consumer.max_attempts` is
  rejected by the driver constructor.
- **The Rust driver supports declared TTL delays only.** `plugin` and `auto`
  delay modes are rejected because final plugin routing and purge cannot be
  guaranteed. Immediate operations remain available with external topology,
  but positive delays fail before publication unless the core can declare the
  TTL buckets and bindings.
- **Broker support is a precondition for reliable TTL transfer.** The core
  declares quorum delay queues with `x-dead-letter-strategy=at-least-once` and
  `x-overflow=reject-publish`; the RabbitMQ cluster must support those quorum
  queue arguments. A confirmed bucket publish is not an unconditional
  guarantee across unsupported broker versions or operator policy overrides.
- **Classic-queue crash redeliveries are not exactly countable.** An explicit
  Laravel release advances the application attempt header, but after a worker
  or broker crash a classic queue exposes only a redelivered flag, not an exact
  delivery number. Repeated crash redeliveries may therefore share the same
  resolved attempt count; the driver does not claim an exact count for them.
- **Confirmed releases can duplicate.** If the retry publish is confirmed and
  the process or connection fails before the original is acknowledged, both
  copies may be delivered. Their `message_id` is preserved so applications
  can identify duplicates.
- **Invalid payloads suspend the driver for broker redelivery.** A non-UTF-8
  delivery is left unacknowledged, the composite consumer is closed under a
  bounded deadline, and subsequent reserves fail until a new driver is
  created. The driver does not reject or discard a payload without a reliable
  quarantine destination.
- **Renewal is source-specific.** `RabbitRsJob::renew()` returns `Lost` when
  that job's broker connection generation has been replaced, even if other
  broker sources in the same composite consumer remain live. The concrete job
  exposes its stable identifier through `message_id()`.
- **Delays snap to buckets.** A delay is served by the first TTL bucket that
  cannot deliver before the requested delay (default buckets: 1s, 5s, 30s,
  2min). A push or a job `release` beyond the largest bucket fails
  explicitly instead of creating unbounded delay queues or dropping the
  job.
- **`clear` is a bounded, non-atomic purge.** It reads the approximate count
  from the main queue, then purges that queue and the TTL buckets for its
  exclusive retry destination and effective configured publish route. Jobs
  published concurrently or already reserved are not part of an atomic
  snapshot, and the returned count includes only the main queue. A shared
  destination, or a named-exchange destination whose ownership cannot be
  verified in non-declare topology mode, makes `clear` fail before purging.
  Messages already stored by the delayed-exchange plugin are not TTL buckets
  and are not purged by this operation.
- **Legacy retry buckets need an explicit migration.** Buckets created by an
  older release under a different destination may be shared or cannot be
  attributed safely from the current configuration. Stop new delayed
  publications, drain those buckets through their existing routes, and verify
  they are empty before removing legacy topology; if ownership is uncertain,
  coordinate a broker-side drain rather than purging by guessed bucket name.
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
