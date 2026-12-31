# Laravel Rust queue driver powered by Rabbit RS

**Status:** approved — 2026-12-31

## Goal

A new Rust crate, `laravel-queue-rabbit-rs`, providing a RabbitMQ queue driver for [Laravel Rust](https://laravel.com/rust), built on `rabbit-rs-core`. It gives the framework a production-grade RabbitMQ backend with push consumption, publisher confirms, and automatic recovery — and puts Rabbit RS in front of a brand-new ecosystem.

**Why now:** laravel-rust reached 582k downloads in its first 4 weeks (v0.7.0); the existing driver (`laravel-queue-rabbitmq-rs` 0.1.0, 138 downloads, published 2026-12-04, untouched since) is effectively abandoned and polls with `basic.get`. The ecosystem window is open now.

## Approaches considered

1. **Contribute to the incumbent** — rejected: single dead release, built on laravel-rust 0.2 (framework is at 0.7), `basic.get` polling, no recovery story; a rewrite is cheaper than archaeology.
2. **New crate on `rabbit-rs-core`** — **chosen**: the core crate already provides pooling, confirms, recovery, bounded buffers, topology, metrics. The driver becomes a thin, high-value adapter.
3. **New crate on `lapin` directly** — rejected: rebuilds everything rabbit-rs-core already solves.

## Scope v0

**In:**

- `Driver` trait: `push`, `reserve`, `clear`; override `sizes`.
- `ReservedJob`: `renew`, `delete`, `release` (ack / reject+requeue semantics).
- Push consumption: dedicated consumer per queue with prefetch; `reserve` pulls from an in-memory delivery buffer — no `basic.get` polling.
- Publisher confirms: `push` resolves after broker acceptance.
- Delayed jobs via per-delay TTL queues (`<queue>.delay.<ms>`, `x-message-ttl` + `x-expires`, DLX back to main queue) — bounded delay buckets, no plugin dependency.
- Attempts carried in a message header (set on push, incremented on `release`), matching `laravel.attempts` conventions.
- Recovery: rabbit-rs-core reconnects; stale acks/rejects map to `Reservation::Lost` so the framework redelivers — at-least-once preserved.
- TLS via rustls (core already supports it).
- `ServiceProvider` registering the `rabbitmq` driver via `app.queue().extend(...)`, with typed settings (`hosts`, `vhost`, `queue`, `exchange` routing, `prefetch`, `confirm_timeout`, `tls`, `timeout`).
- **PHP cross-stack interop (light)**: one integration test in the Docker lab exercising dispatch-from-PHP → consume-in-Rust and the reverse, plus documented wire conventions (headers, topology). Guarantees limited and documented as such.
- Workspace integration: `crates/laravel-queue-rabbit-rs/`, quality gates (`fmt`, `clippy`, `nextest`, `cargo deny`) applied to the new crate.

**Out of v0** (each is a cheap follow-up once real users ask):

- `bulk` push.
- Programmatic byte-parity with `vladimir-yuldashev/laravel-queue-rabbitmq`'s wire format, with versioned compat guarantees — triggered by a real user issue, not speculation.
- Priority queues and quorum-queue knobs beyond core defaults.
- Failed-job rerouting to a dead-letter exchange (framework records failed jobs in the database by default).

## Key design decisions

- **Crate name** `laravel-queue-rabbit-rs` (crates.io search pattern `laravel-queue-*`), crate dir `crates/laravel-queue-rabbit-rs/`.
- **No visibility timeout problem**: RabbitMQ holds an unacked delivery indefinitely, so `renew()` returns `Reservation::Held` while the channel is alive; only a recovery generation mismatch turns `renew`/`delete`/`release` into `Reservation::Lost`. The framework's HEARTBEAT/LEASE machinery stays untouched.
- **One connection per vhost, dedicated consumer channels, pooled publisher channels** — per the existing reliability invariants; the driver adds no new concurrency model of its own.
- **Framework churn containment**: depend on `laravel-rust` with a caret-pinned minor, CI runs the integration suite against the current stable framework version, and releases are cut per framework minor rather than batching.
- **Errors**: typed `BrokerError` distinguishing recoverable (retry once after reconnect) from terminal, reusing core's error taxonomy.

## Testing

- Unit tests with the scriptable mock transport and paused Tokio time (repo convention — no real sleeps).
- Integration tests against a Docker RabbitMQ lab (reuses `scripts/test-integration.sh` patterns): push/reserve/delete/release happy paths, reconnect mid-flight → redelivery, delay queue expiry, `clear`, concurrent workers on one queue.
- PHP cross-stack interop test (see scope).
- A conformance test asserting the driver contract the framework documents (lease renewal, `Lost` propagation).

## Risks

- **Beta API churn** — the main risk. Driver surface is deliberately thin so breaks are cheap; CI pins the framework minor in use.
- RabbitMQ share of laravel-rust apps is unproven (built-ins are database/redis/sqs). Acceptable: the crate is the marketing vehicle for the whole Rabbit RS stack, not the revenue line.
- Single maintainer across a fast-moving dependency — mitigated by thin adapter + CI matrix.

## Left to the builder

Exact settings struct fields, consumer profile shapes, delay-bucket naming/cleanup policy, and crate metadata (docs.rs badges, example app) — sensible defaults, decided during implementation.
