# Laravel Rust Queue Driver (laravel-queue-rabbit-rs) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship `laravel-queue-rabbit-rs`, a RabbitMQ queue driver for Laravel Rust built on `rabbit-rs-core`, implementing the framework's `Driver`/`ReservedJob` traits with push consumption, publisher confirms, TTL delay queues, and recovery-aware reservations.

**Architecture:** A thin adapter crate (`crates/laravel-queue-rabbit-rs/`) mapping laravel-rust's `Driver` trait onto `rabbit-rs-core`'s `ClientPool`: `push` → confirmed `publish_batch` in effective Safe mode, `reserve` → one `ConsumerHandle` over all configured queues (long-poll `next()`), and Rust settlement → additive wait-for-result ACK/reject/release APIs. Explicit Laravel releases, including zero delay, republish with an incremented attempt header, await confirmation, then ACK the original. Typed settings compile to core's `ValidatedConfig`; core owns topology, delay buckets, and recovery.

**Tech Stack:** Rust 1.99 (edition 2024), `rabbit-rs-core` (path dep), `laravel-rust` 0.7, `bytes`, `uuid`, `tokio` (time/sync). Mock transport + paused Tokio time for unit tests; Docker RabbitMQ lab for integration.

**Spec:** `docs/plans/2026-12-31-laravel-rust-queue-driver-design.md` (GitHub issue #455)

**Status:** all 7 tasks complete (see the SDD ledger for per-task commits and rulings); the toolchain bump to 1.99.1 ships separately in PR #456.

## Global Constraints

- Rust pinned 1.99.1 (bumped from 1.98.1 in PR #456), edition 2024, workspace lint `unsafe_code = "forbid"` + clippy `pedantic` — inherited via `[workspace.lints]`, do not weaken.
- All artifacts in English.
- No real sleeps in unit tests: scriptable mock transport + paused Tokio time (repo convention). Integration tests use the Docker lab only.
- Credentials must never appear in `Debug`, errors, metrics, or logs — `RabbitMqSettings` gets a hand-written masking `Debug`.
- Buffers stay bounded: rely on core defaults, never bypass the publish pump.
- Dependencies limited to: `rabbit-rs-core` (path), `laravel-rust = "0.7"`, `bytes`, `uuid`. Anything else needs a line of justification.
- Quality gate before any "done" claim: `rtk ./scripts/check.sh`.

## Review Focus

1. **Ack after reconnect** — a `delete()`/`release()` on a delivery whose connection generation died must return `Reservation::Lost` (framework redelivers), never hang and never silently succeed. Pinned by Task 4 (stale-settlement unit test) and Task 7 (reconnect integration test).
2. **`reserve` with all queues empty** — must long-poll without busy-looping and be cancellable when the worker stops, leaving no job stranded in a lost reservation. Pinned by Task 3 (paused-time long-poll test) and Task 7 (stopped-worker test).
3. **Delay outside configured buckets** — must fail the push explicitly (documented; better than a nearest-bucket guess), never create unbounded delay queues. Pinned by Task 2 (out-of-bucket delay test).
4. **Settings with credentials** — `format!("{settings:?}")` must not contain the password. Pinned by Task 1 (masking test).
5. **Publisher backpressure / closed pump** — `push` must return `Err`, never drop the payload silently. Pinned by Task 2 (closed-pump test).

---

### Task 1: Crate scaffold, settings, config compilation

**Files:**
- Create: `crates/laravel-queue-rabbit-rs/Cargo.toml`, `crates/laravel-queue-rabbit-rs/src/lib.rs`, `crates/laravel-queue-rabbit-rs/src/settings.rs`, `crates/laravel-queue-rabbit-rs/src/error.rs`
- Modify: `Cargo.toml` (add `"crates/laravel-queue-rabbit-rs"` to `[workspace] members`)
- Test: `crates/laravel-queue-rabbit-rs/tests/settings.rs`

**Interfaces:**
- Consumes: `rabbit_rs_core::config::{Config, ValidatedConfig}` (pub fields, `validate() -> Result<ValidatedConfig, ConfigError>`), `DelayMode::Ttl`, `TopologyMode::Declare`, `SafetyMode::Safe`.
- Produces: `RabbitMqSettings` (pub fields: `hosts: Vec<(String, u16)>`, `vhost: String`, `username`, `password`, `queue: String`, `exchange: Option<String>`, `exchange_type: Option<String>`, `routing_key: Option<String>`, `prefetch: u16`, `confirm_timeout: Duration`, `topology: TopologyMode`, `queue_kind: QueueKind`, `tls: Option<TlsSettings>`), `RabbitMqSettings::compile(&self) -> Result<Arc<ValidatedConfig>, DriverError>`, `DriverError` (typed, identifies the offending settings field; `From<ConfigError>`).

- [ ] **Step 1: Write the failing tests** — `tests/settings.rs`:
  - `compile_maps_settings_to_core_config`: default-ish settings → `ValidatedConfig` has one broker host/port/vhost as given, route named for `settings.queue` with exchange `""` + routing key = queue (or configured exchange), `topology_mode == Declare`, `queue_type` from settings, publisher `SafetyMode::Safe`, delay mode `Ttl`.
  - `debug_masks_password`: `format!("{settings:?}")` contains no password substring.
  - `missing_host_names_field`: empty hosts → `Err`, message mentions `hosts`.
- [ ] **Step 2: Run** `rtk cargo test -p laravel-queue-rabbit-rs --test settings` → expected FAIL (crate not in workspace / types undefined).
- [ ] **Step 3: Implement** `Cargo.toml` (deps: `rabbit-rs-core`, `laravel-rust = "0.7"`, `bytes`, `uuid`; workspace lints inherited; crate also added to root members), `settings.rs` (struct + `compile()` building `Config` and calling `validate()`), `error.rs` (`DriverError`), masked `Debug`.
- [ ] **Step 4: Run** `rtk cargo test -p laravel-queue-rabbit-rs --test settings` → PASS. Also `rtk cargo check --workspace` → compiles (proves `laravel-rust` 0.7 resolves and its MSRV ≤ 1.98; if MSRV is higher, stop and report before pinning alternatives).
- [ ] **Step 5: Commit** `feat(rust): scaffold laravel-queue-rabbit-rs with settings compilation (#455)`

### Task 2: `Driver::push` with confirms and delay

**Files:**
- Create: `crates/laravel-queue-rabbit-rs/src/driver.rs`
- Test: `crates/laravel-queue-rabbit-rs/tests/push.rs`

**Interfaces:**
- Consumes: `ClientPool::production(config)` / `ClientPool::new(config, Arc<dyn Transport>)` (mock), `publish_batch(Vec<(Arc<str>, PublishRequest)>) -> Result<Vec<PublishOutcome>, ClientError>`, `PublishRequest { destination: Destination::new(exchange, routing_key), payload: Bytes, properties: MessageProperties::new(message_id) with content_type/correlation_id/delay_ms/headers, deadline: Instant }`, `PublishHeaders = Headers`.
- Produces: `RabbitRsDriver::connect(config: Arc<ValidatedConfig>) -> Result<Self, DriverError>` (test variant `connect_with_transport(config, transport)`), and a stub `RabbitRsJob` struct in `driver.rs` (empty; Task 3 moves it to `job.rs` and fills it) so `impl Driver for RabbitRsDriver { type Job = RabbitRsJob; ... }` compiles with `reserve`/`clear` returning `Err(DriverError::not_implemented())`. Push sets: `message_id` = uuid v4, `content_type = "application/json"`, header `laravel.attempts` = 1, `delay_ms = Some(d.as_millis())` when `d > 0`. Delay out-of-bucket → core's nearest-bucket mapping (assert wire shows a bucket delay, not the raw value, and bucket count stays ≤ `DelayConfig::max_buckets`).

- [ ] **Step 1: Write failing tests** — `tests/push.rs` (mock transport, paused time):
  - `push_publishes_payload_with_confirms`: script transport to confirm → `Ok(())`; assert wire exchange/routing_key/payload/content_type/message_id/attempts header.
  - `push_with_delay_uses_ttl_bucket`: `delay = 2s` → wire publish carries `delay_ms` (core maps to its bucket set; assert `Some` and ≤ max bucket), main queue name unchanged.
  - `push_surfaces_publish_failure`: script transport to reject/timeout → `Err`.
  - `push_fails_when_pump_closed`: `install_closed_pump_publisher_for_tests` or closed client → `Err`, not silent.
- [ ] **Step 2: Run** `rtk cargo test -p laravel-queue-rabbit-rs --test push` → FAIL.
- [ ] **Step 3: Implement** `driver.rs`: hold `ClientPool`; `push` builds one `PublishRequest` (deadline = now + confirm_timeout) and awaits the confirmed outcome; map `ClientError` → `DriverError` → `laravel::Error` (use `laravel::Error`'s constructor per docs.rs 0.7 — check `From` impls; prefer the documented conversion).
- [ ] **Step 4: Run** focused tests → PASS; `rtk cargo clippy -p laravel-queue-rabbit-rs --all-targets -- -D warnings` → clean.
- [ ] **Step 5: Commit** `feat(rust): implement Driver::push with confirms and TTL delay (#455)`

### Task 3: `reserve` and `RabbitRsJob`

**Files:**
- Create: `crates/laravel-queue-rabbit-rs/src/job.rs`, `crates/laravel-queue-rabbit-rs/src/reserve.rs`
- Test: `crates/laravel-queue-rabbit-rs/tests/reserve.rs`

**Interfaces:**
- Consumes: `ClientPool::consumer(profile: &str) -> Result<ConsumerHandle, ClientError>`, `ValidatedConfig::synthesize_auto_profile(name)` (auto profile per route; verify signature at implementation), `ConsumerHandle::next() -> Result<Delivery, ConsumerError>` (long poll), `Delivery { payload: Bytes, attempts: u32, subscription: SubscriptionId, .. }` (pub fields).
- Produces: `RabbitRsJob { /* driver handle + delivery + queue name */ }` implementing `ReservedJob` (`queue()` = subscription's queue name, `payload()` = `&str` of payload, `attempts()` = `delivery.attempts`, `message_id()` = stable AMQP identifier). Invalid UTF-8 leaves the delivery unacknowledged, closes the composite source under a bound, and suspends the reserve loop until a new driver is created; it is not rejected without a reliable quarantine destination.

- [ ] **Step 1: Write failing tests** — `tests/reserve.rs` (mock transport, paused time):
  - `reserve_returns_job_from_mock_delivery`: script a delivery on queue Q → `Some(job)` with `payload()`, `attempts()`, `queue()` correct.
  - `reserve_long_polls_without_busy_loop`: paused time, no delivery → still pending after N virtual minutes (no wake storm; assert via mock-transport call count), then script a delivery → resolves.
  - `reserve_errors_when_consumer_closed`: close pool → `Err`.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement** `reserve.rs` (lazily-opened consumer held in the driver; profile name = configured queue's auto profile) and `job.rs`. **Step 4: Run** → PASS + clippy clean. **Step 5: Commit** `feat(rust): implement Driver::reserve with push consumption (#455)`

### Task 4: Settlement — `delete`, `release`, `renew`, `Reservation::Lost`

**Files:**
- Modify: `crates/laravel-queue-rabbit-rs/src/job.rs`
- Test: `crates/laravel-queue-rabbit-rs/tests/settlement.rs`

**Interfaces:**
- Consumes: additive `Delivery::{ack_and_wait, release_and_wait, reject_and_wait}` results; legacy `try_*` methods remain for PHP.
- Produces: on `RabbitRsJob`: `delete()` and `release(delay)` await core settlement; `Held` is returned only after the operation completes, while transport/source errors return `Lost` or a surfaced error. `release(0)` republishes and increments attempts. `renew()` checks the exact source generation. The broker still does not provide an individual confirmation for an AMQP ACK.

- [ ] **Step 1: Write failing tests** — `tests/settlement.rs`:
  - `delete_acks_and_reports_held`: assert wire ack observed + `Reservation::Held`.
  - `release_rejects_requeues_for_redelivery`: wire reject(requeue=true) observed (core handles delay bucketing) + `Held`.
  - `stale_delivery_reports_lost`: `simulate_connection_loss_for_tests`, then settle → `Reservation::Lost`, no panic.
  - `renew_holds_while_consumer_alive_and_lost_after_close`.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS + clippy. **Step 5: Commit** `feat(rust): map settlements to reservations with Lost on stale generations (#455)`

### Task 5: `clear` and `sizes`

**Files:**
- Modify: `crates/laravel-queue-rabbit-rs/src/driver.rs`
- Test: `crates/laravel-queue-rabbit-rs/tests/clear_sizes.rs`

**Interfaces:**
- Consumes: `ClientPool::queue_size(broker, queue) -> Result<u32, ClientError>`, `clear_route(broker, queue)`, `QueueSizes` (check exact fields on docs.rs 0.7 at implementation; fill what the type exposes).
- Produces: `clear(queue)` reads the approximate main-queue count, purges the main queue and safe TTL buckets for the source retry destination/effective configured route, then returns the main count. Shared or externally unverifiable named-exchange destinations fail before purging; concurrent publishes/reservations are not an atomic snapshot. Plugin-stored messages and historical ambiguous buckets require explicit operator drainage.

- [ ] **Step 1: Failing tests** — `tests/clear_sizes.rs`: `clear_purges_and_returns_count` (mock reports size 7 → clear returns 7, purge observed); `sizes_reports_depth` (→ `Some`, depth 7); `sizes_of_unknown_queue_errors` → `Err`. **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS + clippy. **Step 5: Commit** `feat(rust): implement Driver::clear and sizes (#455)`

### Task 6: ServiceProvider registration

**Files:**
- Create: `crates/laravel-queue-rabbit-rs/src/provider.rs`
- Test: `crates/laravel-queue-rabbit-rs/tests/provider.rs`

**Interfaces:**
- Consumes: `laravel::foundation::ServiceProvider` (`fn register(&self, app: &mut Registrar)`), `app.queue().extend("rabbitmq", factory)` where factory is `async |app, definition| -> Result<impl Driver>` and `definition.settings::<RabbitMqSettings>()` (exact signatures per docs.rs 0.7 / the "Writing a driver" guide).
- Produces: `RabbitMqQueueServiceProvider` (unit struct, `Debug`/`Clone`) — factory: `definition.settings::<RabbitMqSettings>()` → `RabbitMqSettings::compile()` → `RabbitRsDriver::connect()`. Export from `lib.rs` alongside `RabbitMqSettings`.

- [ ] **Step 1: Failing test** — `tests/provider.rs`: type-level test asserting `RabbitMqQueueServiceProvider: ServiceProvider` and that the registered factory name is `"rabbitmq"` (structure the factory so its name is a const `pub const DRIVER_NAME: &str = "rabbitmq"`), plus a test constructing the driver from a settings instance through the same code path the factory uses (no full app needed if the framework's `Registrar` isn't constructible in tests — check the framework's testing guide section 14 first and prefer a real registration if it is cheap). **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS + clippy. **Step 5: Commit** `feat(rust): register rabbitmq driver via ServiceProvider (#455)`

### Task 7: Integration tests, PHP interop, docs, gates

**Files:**
- Create: `crates/laravel-queue-rabbit-rs/tests/integration.rs`, `crates/laravel-queue-rabbit-rs/tests/interop.rs`, `crates/laravel-queue-rabbit-rs/README.md`
- Modify: `scripts/test-integration.sh` (extend the Rust leg's test filter to include the new crate's integration tests, same env-guard pattern as existing suites)

**Interfaces:**
- Consumes: the RabbitMQ lab from `scripts/test-integration.sh` (env vars for broker URL), existing integration-test env-guard pattern from `crates/rabbit-rs-core/tests/integration.rs`, the PHP wire conventions used by `goopil/rabbit-rs-laravel` (both sides share core, so conventions are the core ones: JSON payload, attempts header, TTL delay queues).

- [ ] **Step 1: Failing tests** — `tests/integration.rs`, env-gated (skip when no lab):
  - `push_reserve_delete_happy_path` (real broker).
  - `release_redelivers_to_second_reserve`.
  - `delayed_job_arrives_after_expiry` (1s bucket).
  - `clear_empties_queue`.
  - `two_workers_reserve_without_duplicate_within_lease` (two consumers, same queue, disjoint deliveries).
  - `ack_survives_reconnect_only_when_generation_current` (kill broker conn mid-job per lab tooling → Lost; after recovery new deliveries ack fine).
  - `tests/interop.rs` (env-gated): use the real PHP queue driver in both directions for raw JSON payload transport; verify PHP raw publish omits the Rust attempts header and Rust resolves the initial attempt. Do not claim cross-runtime job-object execution.
- [ ] **Step 2: Run** with lab: `./scripts/test-integration.sh` → FAIL (new tests not wired) or tests fail.
- [ ] **Step 3: Implement** tests + wire into script; write `README.md` (driver name, settings table, wire conventions + documented limits: nearest-bucket delays, clear is approximate, interop guarantees limited).
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Gates** — `rtk cargo fmt --all`, `rtk cargo deny check` (new deps `laravel-rust`, `uuid`, `bytes` pass advisories/licenses), `rtk ./scripts/check.sh` → all green.
- [ ] **Step 6: Commit** `test(rust): integration and PHP interop coverage for laravel-queue-rabbit-rs (#455)`

## PR #458 reliability hardening

The original seven-task implementation above records the crate's initial delivery. The subsequent PR #458 hardening adds the following invariants:

- Rust driver constructors reject non-Safe publication, a non-null core retry cap, and plugin/auto delay modes. Positive delays require declared TTL topology; external topology remains available for immediate work and returns an explicit error for delayed operations.
- TTL buckets are quorum queues with reliable dead-letter strategy/overflow arguments and no `x-expires`. RabbitMQ version and operator policies remain deployment preconditions; integration must be validated on the supported lab before making a broker-wide guarantee.
- Retries use the source queue's default-exchange destination, and purge/keep-alive share that resolver. Purge refuses shared or unverifiable destinations; historical buckets must be drained before cleanup.
- Recovery invalidates only the cached composite handle that reported replacement. Renewal is source-generation-aware; invalid UTF-8 leaves the job unacknowledged and suspends the driver under a bounded close.
- Settlement error, cancellation, retry count, and source-recovery cases are covered by mock tests. Real PHP/Rust interop is transport-only and requires the integration script's PHP extension bridge.
