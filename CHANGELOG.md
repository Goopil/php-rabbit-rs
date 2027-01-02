# Changelog

All notable changes to the Rabbit RS workspace (native extension and Laravel bridge) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html) — while the project is pre-1.0, breaking changes may occur in minor releases.

Releases `v0.0.1` and `v0.0.2` predate this changelog; their tags remain available in the repository.

## [Unreleased]

### Added

- Opt-in `ttl_reliable` delayed delivery with bounded quorum buckets and a
  local subscription pause for failed delayed releases. This mode requires
  compatible broker policies and an operator-managed recovery procedure.

### Fixed

- Reject direct reliable TTL subscriptions whose publisher lacks confirms or
  mandatory routing, or uses a different delay plan.

## [0.6.0](https://github.com/Goopil/php-rabbit-rs/compare/v0.5.0...v0.6.0) (2027-01-01)


### Features

* **release:** automate release PRs with Release Please ([#461](https://github.com/Goopil/php-rabbit-rs/issues/461)) ([d0504d6](https://github.com/Goopil/php-rabbit-rs/commit/d0504d6e2ac99ff196278dd234cffc24f9a06405))
* **release:** Automate the release-PR pipeline ([#454](https://github.com/Goopil/php-rabbit-rs/issues/454)) ([a585a4b](https://github.com/Goopil/php-rabbit-rs/commit/a585a4baa33ae42e3a83b28284e0ce6a25b60bcb))


### Bug Fixes

* **release:** address automation review findings ([#460](https://github.com/Goopil/php-rabbit-rs/issues/460)) ([32d0c56](https://github.com/Goopil/php-rabbit-rs/commit/32d0c567609f5d7ea620ef9aaa6392635121fdad))
* **release:** make Known limitations optional ([#463](https://github.com/Goopil/php-rabbit-rs/issues/463)) ([78a23a9](https://github.com/Goopil/php-rabbit-rs/commit/78a23a98b83e2f183fb3b584672c4ae5ebfd9b1d))
* **release:** Point split-laravel at the canonical mirror name ([#459](https://github.com/Goopil/php-rabbit-rs/issues/459)) ([47fdef8](https://github.com/Goopil/php-rabbit-rs/commit/47fdef891c8a71d7e0f38b93854c070fc0073ed0)), refs [#395](https://github.com/Goopil/php-rabbit-rs/issues/395)

## [0.5.0] - 2026-12-31

### Added

- PHP 8.6 release distribution: the PIE matrix grows from 36 to 45 cells
  (PHP 8.2–8.6 × x86_64/arm64 × glibc/musl × NTS/ZTS, plus 5 macOS arm64
  NTS cells) — 135 release assets. The 8.6 NTS cells pin the dedicated
  `php:8.6-nts*` base images (the default 8.6 `cli`/`fpm`/`apache` tags
  alias the ZTS build), and the release `verify-pie-install` stage
  covers 8.6 natively (glibc x86_64) and through the 8.6 ZTS docker cell
  (#395).
- PHP 8.6 Docker install images (`latest-php8.6`, `-alpine` variants and
  version-pinned tags), built over the NTS 8.6 bases.
- PHP 8.6 full-integration leg in the functional matrix: the Rust and
  Laravel integration suites run on glibc x86_64 PHP 8.6 on every commit.

### Fixed

- Scope the install-image floating tags to one libc: glibc jobs publish
  the unsuffixed `latest-phpN` tags and musl jobs the `-alpine` variants,
  so whichever libc pushed last can no longer silently retag the other
  libc's name (pre-existing since the first install images).
- Reject invalid AMQP short strings with configuration errors before encoding,
  including nested header keys, vhosts, generated consumer tags, expanded
  route binding keys, route exchange names and dead-letter destinations;
  overlong inputs no longer panic and invalid derived names no longer
  permanently fail a shared broker connection.

### Changed

- Homebrew release tooling downloads and checksums the PHP 8.6 darwin
  artifact on every release and updates the tap formula's `php86`
  resource block when the formula carries it.

### Known limitations

- The Homebrew tap formula anchors PHP 8.4/8.5; PHP 8.6 macOS users
  install via PIE. Adding 8.6 to the formula means re-anchoring its
  PHP dependency, not seeding a block, so it stays out of this release.
- PHP 8.6 musl/arm64 release cells are build-only: the runtime paths are
  shared with the 8.4-proven cells, and the nightly Docker smokes stay
  pinned to PHP 8.4.
- Nightly 8.6 certification covers FrankenPHP and the glibc x86_64
  integration leg; the RoadRunner, OpenSwoole and Swoole 8.6 legs are
  deferred upstream (Laravel 12 `create_sid()` incompatibility fixed in
  Laravel 13; Swoole's hard PHP 8.5 cap) and reopen as those dependencies
  move.

## [0.4.0] - 2026-12-20

### Added

- PHP 8.6 CI certification across the Laravel 12/13, PHPT and FPM matrices, the analysis/Octane/integration jobs and the nightly Octane runtimes (8.2 on all four servers, 8.6 on FrankenPHP) (#395).

### Fixed

- Clarify how native and Laravel `auto` delay modes differ and the limits of
  delayed-publication confirmations.
- Update benchmark and runtime-test Composer lockfiles to resolve newly
  reported Guzzle and Symfony security advisories.
- Retain individual buffered publication outcomes, retry unadmitted messages
  with their original IDs and deadlines, and rearm retries after failed drains.
- Update `serde_json` and retired dependencies to resolve the currently
  reported Rust security advisories and yanked crate versions.
- Update vulnerable dependencies in the benchmark and runtime-test lockfiles.
- Keep orphaned delay queues during maintenance sweeps: a zero ready-message
  count does not rule out pending dead-letter transfers.

### Changed

- Keep failed Laravel jobs unacknowledged when failure persistence cannot be
  confirmed, including null providers and open Laravel database transactions.
  See the Laravel reference for worker recovery and broker delivery limits.

### Known limitations

- PHP 8.6 is CI-certified but its PIE/Docker distribution is deferred: every
  upstream `8.6` Docker image is a ZTS build today (checked 2026-12-20), so
  no NTS 8.6 assets could be produced; they follow in a dedicated release
  when upstream ships real NTS images (refs #395).
- The Homebrew tap formula tracks PHP 8.4/8.5.
- Nightly 8.6 certification covers FrankenPHP today; the RoadRunner,
  OpenSwoole and Swoole 8.6 legs are deferred upstream (Laravel 12
  `create_sid()` incompatibility fixed in Laravel 13; Swoole's hard PHP 8.5
  cap) and reopen as those dependencies move.

## [0.3.15] - 2026-12-06

### Added

- Expose `Pool::droppedErrorRecordsTotal()` and
  `Pool::droppedSettlementErrorsTotal()` after close so applications can
  observe evicted asynchronous error records.

### Fixed

- Retain additional asynchronous publication and settlement errors for later
  calls instead of discarding them when the first error is raised.
- Wait for previously spawned publication drains during explicit flush and
  close, and bound timer-driven drain admission under saturation.
- Report publication errors retained during Laravel pool-factory close using
  message-ID fingerprints. Reporting is best effort, not durable storage.
- Update `url` to 2.5.9 for RUSTSEC-2026-0592.
- The AMQP smoke harness reads toxiproxy response headers via the stream
  wrapper on PHP < 8.4 (`http_get_last_response_headers()` exists from
  8.4 only); the new 8.2/8.3 verify cells crashed on it after the
  extension had already passed the full AMQP scenario.

### Changed

- Accumulate `bulk()` chunk IDs without repeatedly copying prior IDs. A fake
  publisher benchmark is recorded in `docs/audit/2026-12-03-bulk-fake-performance.md`;
  no broker throughput improvement is claimed.
- Clarify classic-queue retry counts, delayed-routing bindings and the need for
  an application idempotency key when retrying a fresh `bulk()` call.

### Known limitations

- A Laravel job can be acknowledged even if failed-job persistence fails or
  its event listener does not run. This remains under investigation.
- A late failed publication drain can leave retriable messages buffered without
  rearming its timer. Some batch-level errors retain only the first message ID.
- Delayed routing and classic-queue retry guarantees have additional limits;
  see `docs/reference.md` and `docs/audit/2026-11-25-real-broker-evidence.md`.

## [0.3.14] - 2026-10-25

ZTS shipping release: Linux ZTS binaries join the distribution (the full
Linux grid — glibc and musl, x86_64 and arm64 — matching the matrix
grpc-php-rs publishes), and the PHP 8.2/8.3 install paths gain their
`pie install` validation.

### Added

- **Linux ZTS binaries** ship for PHP 8.2-8.5 on glibc and musl, x86_64
  and arm64 (8 digest-pinned `php:N-zts[-alpine]` build images, 36 build
  cells, 108 release assets). `composer.json` flips to `"support-zts":
  true`, so `pie install` now resolves on the official FrankenPHP images.
  Release matrix comment documents the deferrals: no macOS ZTS.
- **ZTS install-path validation**: `verify-pie-install` gains real ZTS
  cells (glibc x86_64, PHP 8.4 and 8.5, inside the digest-pinned ZTS
  images), plus a build-side Thread Safety assertion so a mis-pinned
  build image fails loudly.
- **PHP 8.2/8.3 install-path validation**: native runner cells for the
  8.2/8.3 glibc x86_64 paths, closing the gap tracked in issue #366.

### Fixed

- **ZTS module shutdown (issue #369, audit F1)**: the MSHUTDOWN handler
  no longer closes the process-global `RuntimeRegistry` on ZTS builds —
  under ZTS the close runs on every worker-thread teardown (FrankenPHP
  worker recycles) and would kill the shared Tokio runtime under the
  surviving threads (parked timer futures panic). The registry is
  reclaimed at process exit, the only moment the close has value. NTS
  behavior is unchanged. Certification: the nightly harness now runs 3
  workers recycling under sustained publish load, green before and after
  the fix (runs 40231010571 / 40231733197).
- **Release publish triggers downstream workflows**: the publish step
  uses the PAT instead of `GITHUB_TOKEN` (whose events GitHub drops to
  prevent recursion) — `install-images.yml` now fires automatically on
  every release (missed on v0.3.13, dispatched manually).

### Changed

- Docs: the Thread safety section reflects the shipped state (audit F3),
  the PHP requirements sections state 8.2-8.5 across both packages, and
  the Octane guide documents that `pie install` works on official
  FrankenPHP images from this release.

## [0.3.13] - 2026-10-25

Support-surface and evidence release: PHP 8.2/8.3 joins the support matrix,
Docker install images ship on every release, and the benchmark story becomes
public and reproducible — including the correction of the circulating
4-6x consumer-throughput claim (issues #366/#367/#368).

### Added

- **PHP 8.2 and 8.3** join 8.4/8.5: both `composer.json` ranges widen to
  `^8.2` (native extension and Laravel driver), and the release matrix builds
  digest-pinned PIE binaries for all four PHP versions across
  linux glibc/musl, x86_64/ARM64 and macOS ARM64 (issue #366).
- **Docker install images**: every release publishes `COPY --from`-usable
  images to `ghcr.io/goopil/php-rabbit-rs` — `latest-php8.2` …
  `latest-php8.5`, `-alpine` variants (`libgcc` bundled) and version-pinned
  tags (issue #366).
- **Migration guides** from `php-amqplib` (raw API) and
  `laravel-queue-rabbitmq` (Laravel driver), each ending in a 15-minute
  switch checklist (issue #367).
- **Public, reproducible driver comparison** (`BENCHMARK.md` +
  `benchmarks/run-comparison.sh`): pinned environment, archived raw data,
  negative results included — raw push-consume is 1.36x vs php-amqplib
  (ext-amqp leads that cell); the large multiplier is the polling-vs-push
  workload shape (9.8-10.9x on the Laravel-worker shape). Confirmed publish
  is the weakest cell and is published as-is (issue #368).
- **ZTS thread-safety audit** (`docs/zts-thread-safety-audit.md`): ZTS
  remains deferred; shipping it requires one targeted fix (gating the
  MSHUTDOWN runtime close under `!PHP_ZTS`) and a `--workers>1`
  certification run (issue #369).

### Fixed

- **Octane (FrankenPHP) reload path**: the harness now drives the worker
  recycle through FrankenPHP's graceful worker-restart endpoint. Upstream
  `octane:reload` (Caddy config PATCH) answers 500 with the ext-php-rs 0.16
  module — no recycle, no code swap, no data loss; documented workaround in
  `packages/laravel-queue/docs/octane.md`.

### Verified

- ext-php-rs 0.15 -> 0.16 same-driver A/B: +7.1% sustained-consume,
  +11.8% Laravel-worker-shape throughput, peak RSS unchanged (+-0.5%)
  (`benchmarks/results/2026-10-25-ext-php-rs-016-ab/`).

## [0.3.12] - 2026-10-25

Dependency refresh release: the native extension now builds against
ext-php-rs 0.16.3 (issue #359, PRs #364/#365).

### Changed

- **Event-callback exception precedence (ext-php-rs 0.16)**: when a user-registered
  event callback (`onBackpressure`, `onConnectionState`) throws during an operation,
  the callback's exception is now what the operation surfaces. Under ext-php-rs 0.15
  the operation's own error (e.g. `BackpressureException`) was thrown with the callback
  exception chained as `previous`; 0.16 makes throwing while an exception is pending a
  no-op, so the first exception wins. Publications are still re-buffered and counted —
  no message loss. (issue #359)
- The Laravel package's `EXTENSION_CONSTRAINT` moves to `^0.3.12` in lockstep with
  the extension release (release-policy verification in the pipeline enforces it).

## [0.3.11] - 2026-10-22

Round L — stabilization of the 2026-10-01 adversarial audit: 24 tasks across
five phases (stability, robustness, profile-first performance, launch hygiene,
contracts & observability). Full plan:
`docs/superpowers/plans/2026-10-01-post-audit-stabilization.md`.

### Fixed

- Consumer settlement is guarded against double-settle panics, stale-generation
  poisoning, and the `SourceReplaced` vs stashed-batch-error interaction (audit
  HIGH findings): a delivery can no longer corrupt consumer state by settling
  twice, after its generation closed, or through an out-of-range token.
- Topology declare failures with AMQP 404/406 — and the coordinator causes that
  carry them — are classified as permanent errors: an un-declarable topology
  fails the pool permanently instead of looping through 406 reconnect storms.
- Laravel `bulk()` chunks oversized publishes to the native batch bounds
  (256 messages / 1 MiB cumulative payload) and documents the partial-success
  outcome instead of failing the entire batch.
- Configuration validation rejects `max_buffered_bytes = 0` and duplicate
  broker/worker names with errors naming the exact config path.
- Delayed releases honor the subscription `max_attempts` instead of retrying
  past the cap.
- `Consumer::next(timeoutMs)` is bounded by the shared 24-hour ceiling.
- The publisher wire-write phase is bounded by the request deadline, so a
  stalled socket can no longer park a publish past its budget.
- The extension publish buffer bounds in-flight handle growth and makes
  teardown accounting exact (every accepted publication is resolved or
  counted).
- Connection-actor command arms carry bounded timeouts, and a permanent loss
  discovered during `Connecting` is honored instead of retried forever.
- The process-local runtime registry is bounded, evicting idle pools
  LRU-style so long-lived Octane workers cannot accumulate registries.
- The `connection_blocked` gauge counts currently blocked brokers instead of
  chattering on every set/clear.
- Laravel: the extension version caret is enforced at connection resolution,
  connector env strings are cast centrally, and `rabbit-rs:status` failures
  are isolated per connection.
- Laravel: the work command's queue key is validated against the connection's
  subscriptions and `pop(null)` fails with an actionable error.
- The worker supervisor honors drain requests so the Kubernetes preStop hook
  actually drains workers before exit.
- `clear()` purges TTL delay buckets in addition to the primary queue, and
  closing a consumer drains its settlement records.
- PHP event callbacks whose listener throws no longer have the exception
  silently dropped; the stderr sink no longer bypasses the log facade; the
  typed AMQP reply code drives delayed-exchange plugin detection.

### Added

- `TransportError::protocol_code` exposes the typed AMQP reply code for
  programmatic error handling.

### Changed

- Performance: `rabbit_rs_core::transport::PublishProperties` now shares the
  caller's per-message `Arc<str>` allocations instead of re-owning fresh
  `String`s on every publish: `content_type`, `correlation_id` and
  `message_id` changed from `Option<String>` to `Option<Arc<str>>` (minor
  breaking change for code constructing these fields directly), and the Lapin
  wire adapter materializes exactly one owned short-string per property at
  the wire boundary. The bytes put on the wire are unchanged (pinned by a
  golden parity test); the round-l profile measured the eliminated duplicate
  conversions at ≈0.3–0.6 µs of the extension-boundary publish p50.
- The event bridge skips its drain work entirely when no callbacks are
  registered (per-publish fast path).
- `Delivery` debug output is redacted and the close fan-out is bounded
  (~2 s total across connections).
- PHP stubs and docblocks are aligned with the shipped behavior: `metadata()`
  returns nested arrays, `publishBatch` reports partial success with a
  documented `ensure_open` order, `ackBatch` settles partially, and discarded
  error records are counted in `stats()`.
- Launch hygiene: community files (issue/PR templates, Code of Conduct),
  stale repo-slug/version references swept with `check-docs.sh` guards, ROAST
  reviews relocated under `docs/audits/`, README hero claim workload-scoped,
  Packagist metadata completed, workspace crates marked `publish = false`,
  CI jobs bounded with `timeout-minutes` and the Homebrew workflow gained
  concurrency control.
- driver-bench dependencies refreshed (Laravel framework 13.34,
  iamfarhad/laravel-rabbitmq 1.4.4) and CI actions bumped.

## [0.3.10] - 2026-09-26

### Fixed

- Channel-scoped AMQP errors no longer tear down the whole connection (transport adapter): lapin surfaces channel-level failures — e.g. the failed passive redeclare of an expired TTL-bucket queue on the delay keep-alive admin channel — on the connection event stream while the connection itself stays up. Every such event was mapped to a connection loss, so the 30s keep-alive tick caused one allocator-ratcheting reconnect per tick on brokers whose vhost permissions refuse the redeclare; the nightly soak measured 36 MB/h of RSS growth from the churn and is now flat (0 reconnects, single-digit MB/h). The connection status is read at event time — lapin flips the connection state to Error before emitting connection-fatal errors, so connection refusals (close 403/530) and heartbeat timeouts still surface.
- A failed recovery generation preserves its failure's recoverability: a permanent cause (authentication, protocol) now fails the pool permanently instead of being flattened into a recoverable loss that reconnected and re-declared a refused topology forever — with the caller's readiness timeout as the only bound. `rabbit-rs:topology --fix` reports `declaration failed` for an un-declarable queue again, and the un-declarable-queue post-condition test (issue #273) is green.
- The soak benchmark's leak threshold gates steady mode only: the kill segment forces one reconnection per kill cycle by design, and the resulting per-reconnect allocator ratchet tripped the 20 MB/h threshold on the segment's first-ever CI run. The kill segment still reports its slope for monitoring; steady mode remains the leak gate.

### Changed

- Test and CI stability: the nightly FrankenPHP smoke job pulls its pinned image by digest (upstream republished the moving tag), the soak kill segment runs even when the steady segment fails so recovery evidence is never masked, `AsyncFlushTest` accepts the bounded deadline-expiry outcome of an explicit flush, and the driver-bench dependency lock is refreshed to the v0.3.9 package metadata.

## [0.3.9] - 2026-09-25

### Changed

- No functional changes — this tag ships the fully-green build artifacts for the #317/#318/#319 wave. The release pipeline's macOS leg moved off `macos-14` (Sonoma) because the `shivammathur/homebrew-php` tap stopped publishing Sonoma bottles on 2026-09-23, so setup-php fell back to a silent ~20 min source build of PHP on the runner and failed; macOS runners now use `macos-15` (Sequoia, prebuilt bottles) across the release, functional-matrix and homebrew-formula-test workflows.

## [0.3.8] - 2026-09-25

### Fixed

- The fan-out one-shot re-arm is bounded per connection (issue #317): the re-arm budget was a single global counter shared by every plan entry, so a crashing connection's re-arms were renewed by another connection's progress while the auto-scaler kept admitting children for a crashing entry whose gauge never drained — a fan-out plan with one broken connection config churned the fleet in a tight crash-spawn loop and never concluded. The re-arm budget, its progress signals (clean child exits, decreasing gauge) and the drain convergence window are now tracked per connection through an EntryState; a connection whose budget burns out without progress is closed — no further re-arms and no further scaler admissions for it — while the remaining connections keep draining and the supervisor concludes instead of spinning. The convergence wait no longer parks the supervision loop: it is deadline state on the entry, so one connection's window cannot freeze the others.
- The auto-scaler admits on the ready gauge only (issue #318): the scaler read the drain gauge (`messages_ready` + `messages_unacknowledged`, the #308 semantics), so a worker claiming a burst instantly held the whole burst in its prefetch window and every burst scaled the fleet to `--max-workers` for work that was already claimed and served. The supervisor's depth callback takes a `readyOnly` flag — the scaler reads `messages_ready` alone (`ManagementApi::queueDepth` readyOnly, forwarded through `QueueDepthSampler::depths`), the one-shot drain check keeps the full reading. The native probe path is unchanged (`Pool::size()` has no unacked concept).
- An empty-since-boot `--stop-when-empty` drain no longer pays the full #308 convergence window (issue #319): each plan entry tracks whether its gauge ever read positive during this supervisor's life, and a queue that was empty since boot concludes drained immediately instead of burning the bounded 15 s poll (~19.6 s per empty drain, once per fan-out re-arm cycle). Entries that did see work keep the full window.

## [0.3.7] - 2026-09-16

### Fixed

- The documented `RABBIT_RS_PREFETCH` env JSON form works (issue #310): a JSON object string decodes into the `fixed` or `adaptive` prefetch forms instead of being routed to the integer validator and throwing at child boot. Boot failures are no longer silent either — the supervisor logs a loud error carrying the worker index and the child stderr on every non-clean exit (one-shot, inline and supervised paths), and the depth sampler warns with the compiler message when a connection config fails to compile instead of silently dropping the connection from scaling.
- `--stop-when-empty` no longer strands the in-flight window (issue #308): the drain check observed a ready gauge of 0 while the fleet's in-flight window was still unacked — the broker requeues it only seconds after the consumers leave, so the last messages were abandoned. The management API depth now reports pending messages (`messages_ready` + `messages_unacknowledged`) so an in-flight window stays visible to the drain check and to the auto-scaler, and the one-shot drain check polls the depth fresh for a bounded window (15 s) after a zero before concluding drained; shutdown interrupts the window immediately.
- The closed-set pop storm is damped (issue #309): while the consumer set is closed (recovery suspension after a broker cut), every pop threw and Laravel's worker loop flooded the log with one ERROR per child per second for the whole episode (~889 ERROR lines per 12 s cut with 48 jobs). `pop()` now recognizes the closed-set error, evicts the terminal handle and retries inline within a bounded budget (2 refetches, 250 ms then 500 ms backoff): episodes shorter than the budget cost zero throws, longer ones cost one throw per ~1.75 s. Non-closed native errors and connection errors keep their exact terminal semantics.

## [0.3.6] - 2026-09-15

### Added

- The adaptive prefetch controller now actually reaches the broker (issue #300): RabbitMQ applies per-consumer `basic.qos` only to consumers created after the call and quorum queues reject the `global` variant, so window updates were silently acknowledged without ever changing the effective prefetch — the controller believed it had grown the window while the broker kept the initial one, capping quorum-queue throughput near the 128-message floor. The consumer set now publishes window changes on a per-subscription watch and each pump performs the universal cancel → drain in-flight → `set_qos` → re-consume sequence (in-flight deliveries stay ackable, nothing requeued or lost; the worker observes nothing). A failed resize (cancel / set_qos / re-consume) leaves the channel suspect and surfaces one terminal error so recovery re-spawns the set. Measured on a quorum queue: adaptive 128→2000 rides from ~20k to a 42-48k msg/s cruise (previously pinned at ~20-23k by the no-op), with zero losses and zero duplicates; window sizes beyond 2000 plateau identically, so 2000 stays the recommended ceiling.

### Changed

- The Laravel driver's default prefetch rises from 64 to 1000: quorum-queue workers measured ~19-20k → ~47k msg/s consume throughput on the worker path. The adaptive 250→2000 profile is documented in the published config as the recommended high-throughput opt-in (it requires acknowledgements; the compiler rejects it with `early_ack`/`no_ack`, which is why it is not the default).
- Consumer ack flushes defer until the dispatch stock is drained (#296): acks recorded by the pump are handed to the wire when nothing dispatchable remains (no pending incoming, no buffered deliveries, no hand-off deliveries) instead of flushing on every actor pass — a pop-1/ack-1 embedder no longer parks every `next()` call on the broker credit round-trip (p50 pop+ack latency 40 µs → 18 µs; worker throughput ~19k → ~21k ops/s on the lab). Source-error items never produce acknowledgements and are excluded through a counter instead of holding the flush back.
- lapin is re-landed at 4.11.0.

### Fixed

- A closed consumer set no longer serves its buffered deliveries (issue #248): an orphan served after recovery routed its settlement to the dead actor and failed terminally, leaking a bare closed error to the embedder instead of the recoverable pop-time closed error its retry contract handles. Every entry point (`try_next`, `next`, `try_next_batch`) now refuses a closed set so the broker redelivers the unserviced orphans on the next generation (at-least-once preserved).
- The publisher actor's permanent-failure path now surfaces the coordinator's published reason instead of a generic failure.

### Security

- rustls is bumped to 0.23.45, clearing RUSTSEC-2026-0285 (TLS 1.3 handshake cross-protocol state confusion).

## [0.3.5] - 2026-09-14

### Fixed

- Admin operations and consumer acquisition no longer discard the coordinator's typed errors (issue #285): a permanently failed pool fails admin calls immediately with its published permanent-failure reason instead of waiting out a timeout and surfacing raw lapin state text (`invalid connection state: Closed`), and timed-out consumer establishment now reports the underlying coordinator error after the existing readiness message.
- The doctor's dead-letter canary no longer self-sandbags behind DLQ backlog (issue #288): the check now also binds a doctor-owned `rabbit-rs.canary.*` DLQ to the configured dead-letter exchange, purges and deletes it after every run, and tiers the verdict — found on the configured DLQ → ok, found only in the canary DLQ (configured DLQ backlog deeper than the 100-message scan window, foreign count reported) → warn, never reaching the canary DLQ → hard fail.

### Changed

- Plain consumer acknowledgements are batched into cumulative wire acks (#289, closing the batching track of #282): acks recorded within one actor pass coalesce into a single `ack(watermark, multiple)` for the contiguous run above the settled watermark, while acks beyond a hole flush individually so a stalled delivery never delays downstream acks on the wire. Non-ack settlements (reject, release, poison) keep their dedicated path and the PHP/FFI boundary is unchanged. Real-broker lab consume (100k messages, manual ack): 23.7k → 49–68k msg/s.

### Added

- `RabbitMqQueue::stats()` exposes the process-local native pool counters to userland — including `returns_total` (unroutable mandatory publications) and `dropped_publications_total` (publications dropped on a closed client) — and `rabbit-rs:status` now reports the drop counter and warns when it is non-zero (issue #290).

- `rabbit-rs:work --once` no longer ends its drain on a memoized stale reading (issue #287): the depth sampler's 2 s window (failures included) could report a cached 0 to the final drain check while the broker still held work — the exit decision now re-probes uncached once before concluding, and a fully failed fresh probe retries within the existing re-arm budget instead of reporting a drained plan.

## [0.3.4] - 2026-09-13

### Fixed

- The doctor's dead-letter canary no longer false-fails behind a dead-letter backlog (#275): verification pulled one message at the DLQ head with `ack_requeue_true`, never advanced past foreign traffic, and reported "not received" whenever the backlog outlived the probe's patience — healthy dead-letter wiring reported as failed. The probe now scans a bounded window per poll (`CANARY_DLQ_SCAN_WINDOW`, default 100) and classifies by coverage: the probe found in the window = delivered; the whole DLQ visible and the probe absent after the poll budget = genuine failure; a full window (scan evidence inconclusive) or competing consumers on the connection (Horizon running) = `CanaryInconclusiveException` warning instead of a fail. Live-validated behind a 63-message backlog: three connections ok, the Horizon-starved one warn.
- Safe mode no longer loses unroutable publishes at process teardown (probe F of the 0.2.2 safety-mode matrix): the broker's mandatory return already resolved the publication to a definitive `Returned` outcome — thrown from synchronous paths (`bulk()`, explicit `flush()`) and recorded for the next operation on the pipelined path — but a process whose final publish was returned and that performed no further queue operation (a lone `push()` in a CLI one-shot or an FPM request that never touches the queue again) took the pending record to the grave: HTTP 200, message lost, no exception, no log, in the mode that exists to prevent exactly that. `RabbitMqQueue::__destruct()` now drains pending publish errors and logs each one at `error` level (`rabbit-rs: publication outcome never surfaced before process teardown`, with the native `kind`/`message_id`/`message` context) — a throw is impossible from a destructor, so the log entry plus `stats()['returns_total']` is the guaranteed floor of the safe-mode contract. The 0.1.x lab's loud `QueueException` was not a regression: its probe called `size()` after the unroutable dispatch, and `size()` force-flushes — the 0.2.2 matrix probe pushed and exited, which is the shape this fix closes. The typed-throw contract stays where it exists; forcing one on the pipelined path would break the documented replay-on-recovery behavior (a publish during a broker outage buffers and replays instead of throwing).
- The `rabbit-rs:work` supervision loop no longer blocks on the native depth fallback (#272): on connections without a `management_url`, every scale pass (and once-mode drain check) paid a blocking AMQP round-trip through `Pool::size()` inside the 100 ms loop — a slow or half-open broker stalled the whole supervision (no signal handling, no slot reaping, no admission), and the failure path's pool recreation turned into a blocking retry spin. The sampler now memoizes the native probe per connection and queue for a short TTL (2 s), failures included, so the loop probes at most once per window and the pool only reconnects after it; the management API path stays uncached (its HTTP client is already bounded).
- `rabbit-rs:topology --fix` now verifies the declared objects before reporting success (#273): after the declare pass, the command re-runs its verification probes — each subscription queue through the passive probe, and (with `management_url`) the route exchange, its per-queue bindings and each queue's `x-queue-type` through the management API — and prints `topology declared` only when every object is confirmed to exist on the broker. Previously the command exited 0 on the declare's aggregate result alone while the target queue never landed (observed live on a fresh vhost), turning the incident repair path into a silent outage. An object that failed to declare keeps the `declaration failed` contract (non-zero exit); an object the declare failed to leave on the broker prints its own failure line with its config path and fails the command — which also surfaces a route-binding declare gap per object instead of hiding it behind the success line. The consumer-readiness soft warning is unchanged: a readiness timeout still warns and exits 0 when verification confirms the topology (the bootstrap scenario).
- Delay modes now refuse or degrade correctly when the broker lacks the `rabbitmq_delayed_message_exchange` plugin. `delay.mode=auto` verifies the plugin through the management API at connection compile time (once per connection per process, only with a `management_url` configured) and degrades to the `ttl` bucket queues when it is absent or unverifiable — deferred jobs no longer publish into the main queue where they could run early (the routing rode the native plugin strategy unconditionally). `delay.mode=plugin` throws the new `DelayPluginMissingException` on the first delayed publish when the management API proves the plugin absent — instead of silently losing every deferred message — and publishes through with a one-time warning when the plugin state cannot be verified, so an unrelated management outage never breaks a working plugin setup. Both probes are cached per connection for the process lifetime (failed probes included, so an unreachable management API never becomes a per-publish timeout).

## [0.3.3] - 2026-09-13

### Added

- `rabbit-rs:doctor` verifies broker-side publish outcomes (#252): the new `checkPublishOutcomes` reads `message_stats.return_unroutable` on the connection's publish exchange from the RabbitMQ management API — cross-process evidence that survives the death of the publishing process, the one gap the in-process safety-mode pin could not cover — and reports severity by compiled safety mode: fail under safe ("published as lost; fix the exchange→queue binding"), warn under unsafe/blind (fire-and-forget by contract). Silently skipped without a configured/reachable management API; a missing exchange stays the topology check's finding.
- `rabbit-rs:doctor` dead-letter canary (#219): proves the configured dead-letter wiring end-to-end — publishes a uniquely marked probe (unique `message_id`, `x-canary` header), consumes it through a transient consumer (foreign traffic `release()`d untouched), rejects it terminally, and asserts DLQ reception through the management API (`/get` `ack_requeue_true` matched on `properties.message_id`, probe removed with `ack_requeue_false`). The only check exercising the whole chain (queue args → DLX → binding → DLQ) instead of inspecting its parts: it catches a `direct` DLX whose binding never matches — wiring that passes every static check while dead-lettered messages vanish. Skipped without a reachable broker, a usable management API, or a configured `dead_letter` topology.

### Fixed

- `rabbit-rs:work --once` now drains deep queues (#269): the one-shot re-arm budget renews on observed progress — a clean child exit (the child consumed a job) or a decrease of the reported depth between re-arms — instead of capping at 3 re-arms. Quorum-queue gauges lag seconds behind consumption, so the old cap fired while the fleet was still working and the supervisor exited clean with most of the queue pending; the cap now only binds a crash loop (crashed children never renew the budget, and their exit status still fails the command). Signal handlers are now installed before the initial fleet spawns, closing the orphan window on SIGTERM/SIGINT during spawn. `--stop-when-empty` remains the authoritative drain mode (quorum-queue `messages_ready` lags seconds behind reality after a burst).

## [0.3.2] - 2026-09-12

### Added

- Auto-scaling for `rabbit-rs:work` (#257): the supervisor can grow and shrink its fleet per connection, driven by the broker's ready depth — from the RabbitMQ management API (`messages_ready`, via the new `queue.connections.<name>.management_url` sampler) when configured, otherwise through a passive native probe (`Pool::size()`, no management plugin needed; unreadable depth silently keeps a static fleet either way). `--min-workers`/`--max-workers` bound the policy (scale up when depth outpaces the live fleet, scale down after 30 s of continuous empty depth, 3 s cooldown, 2 children per pass, clamped to the bounds; long-running downscale signals the idlest children with a non-blocking `SIGTERM` escalated to `SIGKILL` after 15 s, and a released slot never consumes the crash budget). One-shot modes: `--once` and `--stop-when-empty` supervise a fleet that exits after draining (children never recycled; a final depth check re-arms the initial fleet while the broker still reports work, bounded to 3 re-arms), making CI smoke tests and cron drains first-class. `rabbit-rs:doctor` reports the per-supervisor AMQP connection math (workers × brokers). Defaults are unchanged: without the new flags the command behaves exactly as before.

### Docs

- Measured the lone-publish flush-timer latency against the 1 ms contract on main (issue #255): p99 ≤ 6.4 ms, max 7.3 ms across 630 lone publishes (cold, warm, and under concurrent suite load; safe and blind) — and documented why the v0.2.2 report's multi-second tail was a management-API sampled-depth artifact, not timer behavior (`docs/reference.md`, `benchmarks/results/flush-timer-latency/`).

## [0.3.1] - 2026-09-12

### Fixed

- The release pipeline's PIE verification cells now pass (#243, follow-up to #236): the per-cell AMQP smoke passed its `--dsn`/`--toxiproxy` arguments before the driver path, so PHP parsed them as its own CLI options and every dockerized install cell aborted with a usage error right after the extension load check (the PIE install itself resolved the correct platform asset and loaded the extension in all cells); script arguments are now passed after the driver path. The macOS install cell no longer attempts to start the dockerized lab (GitHub macOS runners ship no Docker) and stops at PIE resolution, install, load, and version match — broker coverage for the darwin binary stays with the functional matrix's `macos-arm64` cell. No runtime change: 0.3.1 ships the same code as 0.3.0.

## [0.3.0] - 2026-09-12

### Fixed

- The client-level consumer cache never serves a closed consumer (#232): `consumer_if_fresh()` handed the cached composite back without checking closedness, so after a request-scoped consumer was closed (the Octane lifecycle) every subsequent acquire returned the dead handle and every pop failed for the life of the process. The cache now evicts closed handles, and the recovery coordinator re-establishes a live set instead of returning its own closed cache entry when the profile is re-requested within the same connection generation.
- Consumer close drains queued settlements within a bounded budget (#233): the close path cancelled pending settlements and cleared the per-channel queues, so a consumer that popped, acknowledged, and exited — the standard `queue:work --stop-when-empty` shape — dropped acks that had not yet reached the transport, silently degrading confirmed acks into broker redeliveries. Close now mirrors the publish side's bounded teardown flush: settlement commands that raced the actor's command loop are swept from the channel, and in-flight and queued settlements are driven to the transport within a fixed 500 ms budget before channels close; anything still unacknowledged when the budget expires is abandoned to redelivery (the delivery contract stays at-least-once).

### Changed

- **BREAKING** — `auto_subscribe` is rejected at compile time (#228, #164-2): runtime worker-profile registration is not supported in v1, so the option could only surface the native `unknown worker profile` error at first pop. A connection carrying the key (any value, including through stale package defaults) now fails compilation with an actionable error naming the option and the migration path; declare queues explicitly with the connection `queue` key or the `subscriptions` escape hatch. Multi-queue pop scoping (the dedicated `__auto__.{queue}` consumer) is unaffected, and `RABBIT_RS_AUTO_SUBSCRIBE` is gone from the package config.
- **BREAKING** — `tls.verify: none` is no longer a valid value (#224): the value was always rejected at validation because the AMQP transport (lapin 4.10) cannot disable certificate verification, and keeping the variant made the config surface lie. It now fails deserialization with a typed `unknown variant` error; the only accepted value is `peer` (the default).

## [0.2.3] - 2026-09-12

### Added

- PIE installs on macOS Apple Silicon (#234): `composer.json` declares `os-families: ["linux", "darwin"]` and the macOS release assets are renamed to the PIE naming convention `php_rabbit_rs-v{version}_php{php}-arm64-darwin-bsdlibc-nts.zip` (PIE's `LibcFlavour` detection resolves `otool` to `bsdlibc` on macOS, matching the `BSN4/grpc-php-rs` precedent). The `pie install` path is now gated in the release pipeline by a new `macOS arm64 PHP 8.4` cell in `verify-pie-install` (`macos-14` runner, PIE phar checksum verified portably with `shasum`). The Homebrew formula consumes the same renamed assets, keeping a single URL per binary; the release inventory is unchanged (10 ZIPs / 30 files). Previously the macOS binaries were built but invisible to PIE — `pie install` refused to run on darwin and macOS users were routed to Homebrew best-effort.

## [0.2.2] - 2026-09-11

### Fixed

- The publish buffer enforces the `publisher.flush_interval` age deadline with a background timer (#218): the deadline was armed by the first publication of a batch but evaluated only by the next `publish()`, so a process that stopped publishing held its batch in memory until a pop, an explicit flush, or close — a lone FPM publish stayed invisible for 15 s+ and back-to-back publishes landed in pairs. The timer hands the batch off to the existing pipelined drain; explicit flushes keep full-deadline semantics (a sleeping timer is aborted, and can never steal a batch it already took). The bug was latent since the v0.2.0 buffer rework: earlier harness scenarios interleaved pops, whose consume-side flush masked the missing timer.

## [0.2.1] - 2026-09-10

### Fixed

- Keep-alive redeclare of live TTL bucket queues every `queue_expiry_margin`/2 (#211): the recovery coordinator passively redeclares the current plan's bucket queues so lazy quorum expiry can no longer delete a bucket queue with an in-flight delayed job; orphaned buckets keep self-cleaning through their own `x-expires`.
- The topology plan declares the publish route (#205): each configured route's exchange (direct, durable) and per-subscription `{queue}` bindings joined the core config (`routes` map), the config fingerprint, and the topology plan, making declare-mode queues reachable for publishers and letting delay-bucket and dead-letter republishing reach the main queue. Routes through the default exchange (`exchange: null`) need no declaration or binding.
- Compile-time rejection of `delivery_limit` on classic queues and of non-durable quorum queues (#204): both combinations fail broker-side with `precondition_failed`; the core config validation and the Laravel compiler now reject them with typed errors and exact paths.
- Pops on multi-queue profiles are scoped unconditionally regardless of `auto_subscribe` (#207): a `pop()` addressed to one queue of a multi-queue connection resolves a dedicated consumer for that queue and no longer draws jobs from sibling queues.
- The declare probe no longer burns the full consumer readiness wait when nothing consumes (#208): `rabbit-rs:topology --fix` bounds the probe's readiness wait to 2 s, and topology verify reports an unreachable broker as unverifiable (warn) instead of failing queues as missing.

### Changed

- The extension constraint moves to `^0.2.1` (was `^0.2`): the compiled native config now always carries the publish `routes` key, which the 0.2.0 core config (deny_unknown_fields, no `routes` field) rejects at pool creation. The package and the extension must move together.

## [0.2.0] - 2026-09-10

Breaking release: weight-only scheduling, plus honest delayed delivery and a loss-free terminating close from the early-adopter lab findings.

### Changed

- **BREAKING** — subscriptions are weight-only (#181): `priority_class` strict
  preemption and its `starvation_after` aging compensation are removed across
  the core config, the weighted-fair scheduler (which cannot starve by
  construction), the PHP stubs, the Laravel compiler, and the docs. Carrying
  either key is rejected with an actionable path.
- **BREAKING** — the native config schema no longer accepts
  `priority_class` / `starvation_after` in subscription objects; single-broker
  pools may now omit the subscription `broker` key entirely (pinned to the
  sole declared broker before deserialization; multi-broker pools keep the
  explicit pin mandatory) (#181).
- Pops on multi-queue profiles are scoped (#183): with `auto_subscribe`
  enabled, a pop addressed to one queue of a profile that round-robins several
  subscriptions resolves a dedicated `__auto__.{queue}` consumer instead of
  the shared profile — prefetch and deliveries are no longer pooled across
  queues. Single-queue connections, profile-name pops, and
  `auto_subscribe=false` keep the previous behavior.
- `Pool::close()` drains before dropping (#194): pending buffered publications
  are attempted on the wire and awaited within the publisher confirm timeout
  before channels close; only what genuinely cannot be attempted fails loudly
  through `Closed` (counted in `dropped_publications_total`). This fixes the
  multi-pool terminating-close tail loss (900 publishes → 0 in the lab).
- Documentation rework: the auto_subscribe section describes the scoped pop
  semantics, the subscriptions reference drops the removed knobs, and the
  README states the unknown-queues-just-work contract (#167).

### Added

- `publisher.flush_interval` (#194): documented, bounded knob (integer ms,
  default 1, 0..3,600,000) controlling the async age-flush latency of the
  publish buffer — wired core → PHP extension → Laravel compiler.

### Fixed

- Delayed delivery is honest across every publish path (#196): blind-pump and
  delayed-release publications route through the compiled delay strategy with
  lazy infrastructure declaration; a delay the strategy cannot route fails
  terminally instead of publishing to the original exchange where the ignored
  `x-delay` header would run the job immediately; flush honors the remaining
  broker-side delay; publisher acquisition is bounded by the confirm timeout
  instead of hot-spinning; the consumer delayed-release double-route drop is
  fixed.

## [0.1.6] - 2026-09-08

Feature release: Kubernetes probes, an optional native extension at install time, and worker termination control — plus fixes for the early-adopter lab findings.

### Added

- Kubernetes probes (#85): the worker writes a per-PID JSON statefile (atomic
  write + rename, ~1s heartbeat, state transitions), and
  `rabbit-rs:probe {startup|ready|alive|prestop}` evaluates it with dumb
  read-and-compare semantics — liveness never inspects broker reachability.
  The `RabbitRsProbeEvaluated` event lets synchronous listeners force a
  verdict, and the Laravel reference carries the K8s manifest guidance.
- `rabbit-rs:work --stop-when-empty` (#185): children run exactly once and are
  never recycled; the supervisor exits with the highest child exit status —
  for CI pipelines and pop-once tooling. Without the flag, behavior is
  unchanged.

### Changed

- `ext-rabbit_rs` moves from `require` to `suggest` (#58): `composer install`
  no longer hard-fails without the native extension; resolving a rabbit-rs
  connection raises a precise runtime error with install instructions instead.
  Pint and PHPStan (level 6) join the quality gates and CI.
- `consumers.wait_timeout` is documented as the transport acquisition
  deadline, not the pop wait (#184): the pop wait is the standard `block_for`
  connection key, honored end-to-end.

### Fixed

- Doctor: the broker probe closure now captures the native config (previously
  every healthy broker reported "Undefined variable $nativeConfig"), and the
  Horizon alignment check reads the real `environments.<env>.supervisor-<name>`
  config shape, names supervisors by their config key, and only counts
  supervisors bound to the checked connection. The contradictory
  "inheritance trap" warning is dropped (#186).
- `rabbit-rs:topology --fix` reports success on the declare step itself;
  consumer-profile readiness downgrades to a warning instead of failing the
  bootstrap scenario, and a successful fix resets pre-fix verify failures
  (#195).
- `size()` and `clear()` force-flush the publish buffer before reading,
  restoring the 0.0.9 read-after-dispatch contract (#194).

## [0.1.5] - 2026-09-07

Feature release: synthesized auto worker profiles for `auto_subscribe`, plus a documentation restructure.

### Added

- Core synthesizes default worker profiles for `__auto__.{queue}` names at
  first pop; the auto-subscribe path no longer depends on config mutation and
  works after pool creation.

### Changed

- Documentation restructured into getting-started tracks (native extension
  and Laravel driver, same four-level progression) followed by one
  `reference.md` per track; the Laravel driver reference now lives under
  `packages/laravel-queue/docs/` and travels with the split package mirror.
  The README hero leads with the benefit, and the at-least-once contract is
  scoped to the confirmed delivery path.

## [0.1.4] - 2026-09-06

Bugfix release: `rabbit-rs:status` cross-process queue counters.

### Fixed

- Laravel: the management-API section of `rabbit-rs:status` always reported
  zeros — the command read top-level `messages_delivered`/`messages_acked`/
  `messages_redelivered` keys, while the management API nests cumulative
  counters under `message_stats` and names them `deliver_get`/`ack`/
  `redeliver`. The command now reads the nested object and additionally
  exposes the current queue depth as `messages_ready`.

## [0.1.3] - 2026-09-06

Feature release: the extension binaries are rebuilt with the hardened TLS
transport, and the Laravel package gains two console commands plus
per-subscription adaptive prefetch.

### Added

- Native: the transport enforces TLS certificate verification and sends the
  SNI `server_name` to the broker.
- Native + Laravel: adaptive prefetch per subscription (#42, #162) — a
  `min`/`target buffer`/`max` policy compiled through the driver's compiler,
  adjusted at runtime by the native pool, and observable via
  `getPrefetchStats()`.
- Laravel: `rabbit-rs:doctor` (#155) — one-shot integration diagnostics per
  connection: config compilation, extension version against the composer
  constraint, broker probe, Horizon supervisor alignment, event listeners,
  and publisher safety summary; exits non-zero when a check fails.
- Laravel: `rabbit-rs:topology` (#84, #165) — preflight topology check for
  CI/deploy pipelines: passive queue probes per subscription, and (when
  `management_url` is set) verification of the dead-letter exchange, its
  binding, and each queue's `x-queue-type`; `--fix` (with `--force` outside
  declare mode) declares the missing topology.

### Fixed

- Laravel: child workers receive their index through the dedicated
  `RABBIT_RS_WORKER_INDEX` environment variable (#163) instead of reusing
  the worker-mode variable.
- PHP: extension stubs regenerate without the PHP embed SAPI (#156), so the
  cargo-php tooling builds on macOS without a special link flag.

### Changed

- Docs: the workspace README leads with the product (#161) and the package
  README documents the connection-first configuration.
- CI: the `tls_integration` suite is excluded from the integration job (#159).

## [0.1.2] - 2026-09-06

Packaging/CI release: no Rust or PHP code changes since 0.1.1 (binaries are
functionally identical apart from the version string). It re-runs the release
pipeline end to end after fixing the issues below.

### Fixed

- Release: the `verify-pie-install` container cells install from Packagist
  metadata instead of a VCS repository sync, write Composer `auth.json`
  explicitly (PIE 1.4.10 ignores `COMPOSER_AUTH_JSON`), install `unzip` in
  Debian-based cells (busybox unzip already covers Alpine), and install
  `libgcc` in musl cells (runtime dependency of the Rust-built artifact).
- Release: the Packagist update trigger uses the renamed repository slug
  `Goopil/php-rabbit-rs` (the old `Goopil/rabbit-rs` URL 404s on the
  update-package API now that the package points at the new repository).
- Release: the ext-rabbit_rs constraint policy check derives the expected
  constraint as `^major.minor` instead of `^major.0` for 0.x releases.

## [0.1.1] - 2026-09-05

### Added

- Native: `Pool::stats()` now reports the publish buffer occupancy via two
  new keys, `publish_buffered` and `publish_buffered_bytes` (Round K soak
  tripwire reads them to catch a re-buffer leak path).
- Native: `Pool::stats()` reports `publication_retries_total` — publications
  re-armed once after their deadline expired during a connection recovery
  suspension (#151).
- Benchmarks: the soak harness (`benchmarks/driver-bench/bin/soak.php`)
  records memory telemetry (RSS, PHP usage/peak, `stats()` snapshots) and
  fails on a warmup-excluded RSS-slope leak (`--leak-mb-per-hour`, default
  20 MB/h), on a non-empty publish buffer after a cycle's flush, and —
  in steady mode (`--kill-every=0`) — no longer requires a reconnection
  that only kill churn can produce.

- Native: safe-mode publishes are pipelined — `Pool::publish` no longer blocks
  on the batch flush barrier; confirmations, mandatory returns, and transport
  failures are recorded in a bounded pending-error queue and surface at the
  next pool operation (`publish`, `flush`, `publishBatch`, `stats`,
  `drainErrors`) or, on a queue, through `drainSettlementErrors()`. Explicit
  `flush()`/`publishBatch()` keep full-deadline synchronous semantics;
  process teardown quiesces in-flight drains within a fixed 500 ms budget.
  Fresh-lab benchmark: safe publish 5 729 → 20 866 ops/s (×3.64), reaching
  blind-mode parity (0.95×) and 2.19× vladimir dispatch.

### Fixed

- Core: a publication whose deadline expired while parked during a connection
  recovery suspension is re-armed exactly once with a fresh deadline before
  failing terminally, replayed with the same `message_id` — the first publish
  after an idle no longer fails with "publish deadline expired" when recovery
  outlasts `confirm_timeout`; the failure mode is measured by
  `publication_retries_total` (#151).
- Laravel: `Horizon\RabbitMqQueue` implements `readyNow()` — Horizon's
  AutoScaler calls it unconditionally on every scaling pass, so any supervisor
  pointed at a rabbit-rs connection crash-looped with `Call to undefined
  method ... readyNow()` (#152).
- Laravel: the `worker` cross-cutting default from `config/rabbit-rs.php` is
  inherited by connections that do not declare their own `worker` key (#152).
- Laravel: exhausted rabbit-rs jobs are now recorded as failed in Horizon —
  Horizon's `MarshalFailedEvent` listener only bridges framework `JobFailed`
  events for the Redis job class, so failed jobs stayed marked completed;
  the Horizon job dispatches Horizon's `JobFailed` itself (#152).
- Benchmarks: the soak's RSS-slope leak fit uses a peak-envelope estimator
  seeded by the warmup peak — the raw fit misread bounded allocator
  sawtooth under kill churn as growth (false positive measured on the
  60-min calibration run archived under `benchmarks/results/round-k-soak/`).

- Native: the publish buffer's message list and byte accounting were updated
  under two separate mutexes; a concurrent `take()` could subtract payload
  bytes not yet credited, panicking with `attempt to subtract with overflow`
  and aborting the process (Coverage CI job). Both now mutate under one
  mutex.

## [0.1.0] - 2026-09-02

### Added

- Laravel: connection-first configuration — every broker, its credentials, routes, and consumer profile now live on a single `queue.connections.*` connection in `config/queue.php` (the SQS/redis idiom); `config/rabbit-rs.php` shrinks to ~50 lines of cross-cutting defaults merged under every rabbit-rs connection (per sub-key for `tls`, `delay`, `dead_letter`). There is **no compatibility shim** for the old shape (pre-1.0 break; see the migration table below).
- Laravel: compilation is lazy, per connection, at `connect()` — a config typo only fails the queue driver's use instead of crashing the whole application at boot, Laravel env strings (`'1'`, `'true'`, `'on'`, `"64"`, …) are cast inside the driver, and any error carries the exact `queue.connections.<name>.<key>` path.
- Laravel: `rabbit-rs:work` fans out across connections — with no flags it consumes every queue defined on every rabbit-rs connection (one supervised `queue:work` child per connection); `--connection=a,b` targets connections explicitly; `--queue=x,y` resolves names **by definition** (the connection's `queue` key or a `subscriptions` alias) with a typed error listing available names; a queue defined on two targeted connections is consumed on both; `--workers` now spawns children per connection.
- Laravel: two queue connections with byte-identical arrays compile to the same fingerprint and share one native pool per process (documented feature).
- Laravel: `octane:reload` forgets the queue manager's resolved connections, so the next request recompiles each connection from the current config — broker/credential rotation via env takes effect without stale brokers.

### Changed

- **Breaking (Laravel):** the old `config/rabbit-rs.php` namespaces (`brokers.*`, `routes.*`, `workers.*`) are gone. Migrate your config:

  | Old key (`config/rabbit-rs.php`) | New location |
  |---|---|
  | `brokers.<b>.hosts` / `.credentials` / `.tls` / `.heartbeat` | connection `hosts` / `username` + `password` / `tls` / `heartbeat` |
  | `routes.<q>.exchange` / `.routing_key` | connection `exchange` / `routing_key` (`{queue}` placeholder unchanged) |
  | `workers.<w>.subscriptions.*` | connection `subscriptions` escape hatch; without it, one subscription is derived from the connection's `queue` |
  | `workers.<w>` profile targeting | `rabbit-rs:work --connection=<name>` |
  | `publisher.confirms` / `publisher.mandatory` | `safety` only (`safe`/`unsafe`/`blind` derive confirms and mandatory) |
  | `scheduler.strategy` | deleted — dead knob (a single strategy existed) |
  | `prefetch.mode` | deleted — dead knob |
  | `brokers.<b>.management_url` (env `RABBIT_RS_MANAGEMENT_URL`) | connection key `management_url`, read by `rabbit-rs:status` |
  | `consumers.max_attempts` (env `RABBIT_RS_MAX_ATTEMPTS`) | connection key `max_attempts` (default 20) |
  | `routes.default.exchange` (env `RABBIT_RS_EXCHANGE`) | connection key `exchange` (default `laravel.jobs`) |
  | `workers.default.subscriptions.default.queue` (env `RABBIT_RS_QUEUE`) | connection key `queue` (required, no default) |

  The env hooks `RABBIT_RS_MAX_ATTEMPTS`, `RABBIT_RS_EXCHANGE`, and `RABBIT_RS_QUEUE` are silently dropped from the package config — those values now live as plain connection keys (`max_attempts`, `exchange`, `queue`); wire them with `env()` directly on the connection in `queue.php` if you need an env hook (see [docs/configuration.md](docs/configuration.md)). The same applies to the former broker env hooks `RABBIT_RS_HOSTS`/`RABBIT_RS_VHOST`/`RABBIT_RS_USERNAME`/`RABBIT_RS_PASSWORD`.
- Laravel: `hosts` strings with empty segments (e.g. `"host1:5672,,host2"`) are now strictly rejected with a typed config error instead of silently skipping the empty segment; at least one host is required.
- Laravel: unknown keys — on the connection or inside `tls`, `delay`, `dead_letter`, `subscriptions` — are rejected with their full config path; strictness is otherwise unchanged (`dead_letter` required with `delivery_limit`, `no_ack` requires `early_ack` + `best_effort`, range checks).

## [0.0.9] - 2026-09-01

### Added

- `Pool::clearEventCallbacks()`: removes every registered event callback (connection-state and backpressure combined) and returns how many were removed, so a connection sharing a native pool can re-register from a clean slate.
- Conservative GC for synthesized TTL delay queues: `topology::delay::sweep_delay_queues()` (Rust core) deletes orphaned `rabbit-rs.delay.*` queues through an admin channel once a rolling deploy completes. It only touches the reserved `rabbit-rs.delay.*` prefix, only queues of destinations it is given, keeps every name the current plan still produces and every queue still draining messages, and re-probes emptiness immediately before each delete (quorum queues reject `if-empty`/`if-unused` deletes).
- `Pool::stats()` now reports `dropped_publications_total`: publications the extension discarded without confirmed delivery (deadline-expired flush retries, un-attempted batches on a closing pool, and unconfirmed leftovers at teardown).
- `Pool::stats()` now reports `duplicates_total`: deliveries the broker flags as redelivered (redelivery flag, `x-delivery-count`/`x-acquired-count` > 1) are counted once at dispatch, so duplicates stay measurable per the at-least-once contract. Poison deliveries settled terminally are not counted (they never reach the caller).
- AMQP `Array`/`Table` delivery headers are now exposed as nested PHP arrays, so dead-letter metadata such as `x-death` is visible to PHP. AMQP `Decimal` header values are dropped with a once-per-process PHP notice (PHP has no decimal scalar).
- Opt-in stderr logging from the native extension: set `RABBIT_RS_LOG` to `info`, `warn` (or `warning`) or `error` to install a severity-threshold stderr sink at startup. Without it the extension stays silent; embedders can install their own sink programmatically (first install wins).

### Changed

- TTL delay-queue names now bind the declaring arguments: `rabbit-rs.delay.{destination}.{args}.{bucket}` where `{args}` fingerprints `x-message-ttl`, `x-expires` and the dead-letter target. Two configurations with different buckets or `queue_expiry_margin` values therefore declare distinct queues instead of fighting over one name — `PRECONDITION_FAILED` (406) storms during rolling deploys are gone. Queues synthesized by the previous naming scheme drain through their own message TTL and dead-letter exchange and are eventually deleted by their `x-expires`; the new sweep accelerates the cleanup.
- `Pool::onConnectionState()` and `Pool::onBackpressure()` now register multiple callbacks instead of replacing the previous one, so connections sharing one native pool (e.g. two Laravel connections with the same fingerprint) each keep their own callbacks.
- Laravel: `RabbitMqQueue` clears existing event callbacks before registering its defaults, so worker/pool reuse no longer accumulates duplicate default callbacks (each event firing once per queue construction). To override the defaults, call `Pool::clearEventCallbacks()` before registering a custom callback.
- Publish key validation no longer depends on the build profile: release builds reject unknown publish fields exactly like debug builds (a `delay_ms` typo can no longer publish immediately).
- Configuration surface is enforced: `publisher.mandatory: false` is rejected with a `publisher.safety` migration pointer (honoring it would confirm unroutable publishes = silent loss), `publisher.confirm_timeout` must be ≥ 1 s, and `heartbeat` is bounded to 1..65535 s.
- Laravel: `rabbit-rs` config validation no longer runs at `boot()` — a typo only fails the queue driver's use instead of the whole application; Laravel env-string booleans (`'1'`, `'true'`, `'on'`, …) are accepted; `octane:reload` re-normalizes the config so env-based credential rotation takes effect.
- Blind (fire-and-forget) publishes reserve their payload bytes against the publisher byte budget: an over-budget stream is rejected with backpressure instead of silently growing process memory (the message-count bound already applied).

### Fixed

- Broker connection loss is detected and recovered from automatically: delivery-stream termination and transport error streams trigger recovery, `recovery_failures_total` counts failed generations, and a routine broker restart no longer stops consumption or bricks publishing until the PHP process restarts.
- Workers rejoin a recovered broker: cached consumers are evicted when their source is replaced or closed instead of stopping consumption after every recovery.
- Poison deliveries settle terminally: `consumer.max_attempts` caps redelivery, and over-cap or unmarshable deliveries are rejected to the dead-letter exchange (or documented ack) instead of being redelivered forever.
- Consumer delivery pressure is bounded under `no_ack` (`pending_incoming`), and pool close no longer loses buffered work.
- DLQ bindings are applied for every subscription sharing a dead-letter queue (previously only the first), so poison messages routed per source are not silently lost.
- Delays are validated against the compiled delay strategy: a TTL-mode delay larger than the largest bucket is refused terminally before any transport operation instead of executing immediately; a delayed-release refusal settles the original delivery terminally instead of hot-looping.
- Publisher wake-up: `delay.mode=auto` probes the delay plugin, and a failed topology declare no longer suspends the publisher forever (errors propagate with generation rollback).
- `size()` and `clear()` flush the publish buffer first, so both report/act on the true broker state — previously the first ≤63 publications of a fresh pool stayed in process memory: `size()` returned 0 for accepted messages and `clear()` purged a queue the buffered publications later repopulated.
- The publish buffer arms its flush deadline on the first publication of a batch, so small batches are time-flushed by age at the next trigger instead of waiting for the size threshold.
- `publishBatch()` honors its documented error contract: publications already accepted by an actor are resolved before the first terminal failure is returned, instead of being discarded when a later broker's acquisition fails mid-batch.
- Topology declaration happens before consumer subscription on the recovery and on-demand establishment paths, so a fresh quorum queue can no longer reject `basic.consume` with a 404 and burn a recovery generation.
- Admin operations (`size`, `clear`) run through the connection actor on the per-vhost connection, so they participate in recovery instead of caching a raw connection forever.
- Exceptions thrown inside `onConnectionState`/`onBackpressure` callbacks are no longer silently destroyed: the original exception object is rethrown once the event drain finishes (when the enclosing operation itself fails, the callback exception is preserved in the `$previous` chain of the surfaced error).
- Consumer `next()`, `tryNext()`, and `nextBatch()` drain native events on every call — previously the drain only ran when the delivery buffer was empty, so state/backpressure callbacks starved under steady traffic and dashboards showed healthy state during incidents.
- `Consumer::ackBatch()` now enforces the 256-delivery cap before enqueueing any settlement, so a rejected call has no side effects instead of settling 256 deliveries and then throwing.
- The pool destructor flushes buffered publications under a fixed 500 ms wall-clock budget instead of blocking for up to the per-message timeout (30 s default, 24 h ceiling) at FPM/request shutdown; unconfirmed leftovers are counted in `dropped_publications_total`. Explicit `flush()`/`close()` keep full-deadline semantics.

## [0.0.8] - 2026-08-31

### Added

- Consumer acquisition deadline: `consumer.wait_timeout` (default 30 s, validated 1 s–24 h) with a typed transport error at expiry, so FPM workers can no longer freeze against a black-holed broker; Laravel `consumers.wait_timeout` passthrough.
- Publish buffer backpressure in the extension: the buffer is bounded (4096 messages / 64 MiB) and raises an explicit `BackpressureException` when full and unable to flush; already-accepted messages are never dropped.
- Poison-message warning: a production warning is emitted once per process when `delivery_limit` and `dead_letter` are both unset (infinite redelivery for worker-crashing messages); opt-out via `production_warning => false` (per connection, package config, or `RABBIT_RS_PRODUCTION_WARNING`).
- Laravel contracts: `RabbitMqQueue` implements `ClearableQueue` (`clear(): int` returns the purge count for `queue:clear`), and `pop()` resolves plain queue names via opt-in `auto_subscribe` (connection > package > `RABBIT_RS_AUTO_SUBSCRIBE`).
- Native events (`ConnectionStateChanged`, `BackpressureDetected`) now drain from `publish()`, `publishBatch()`, `flush()` and `next()` through a shared `EventBridge` — no longer only inside `stats()`.
- Duplicate subscription names within a worker profile are rejected with a typed configuration error identifying the exact path.
- PIE end-to-end delivery validation: unified `-nts` naming convention across the release pipeline and a blocking `verify-pie-install` CI job that runs a real `pie install` against the release, gating the Homebrew formula update and the Laravel package split.

### Changed

- Horizon: `push`/`later` honor `after_commit` through `enqueueUsing` (transactional jobs no longer publish before the SQL commit) and `bulk()` routes through prepared `prepareBatch`/`publishBatch` overrides so bulk jobs surface in the dashboard with `JobPending`/`JobPushed` events.
- Recovery establishes only the requested consumer profiles; a profile first requested after a publishing phase is established on demand (publisher-only processes no longer retain unacked messages on unrelated queues at reconnection).
- Worker supervisor: the pcntl-free `--workers=1` path runs inline with the same backoff/max-restarts semantics, and restart backoff is non-blocking (other children keep being supervised during a backoff window).
- ZTS dropped from the V1 release matrix (16 → 8 assets): `support-zts: false` until thread isolation, a blocking ZTS CI job, and real concurrency tests land in V2.
- Extension version claims aligned on `^0.0` / workspace `0.0.x` until 1.0; workspace and package CHANGELOGs introduced.

### Fixed

- Consumer stall under sustained pop+ack and pre-fill missing deliveries (~2%): the publish buffer is now flushed on the consume path — one root cause, both symptoms. Round 2 re-bench: worker pop+ack +117% vs the taxed baseline (21 747 ops/s median), 0 losses, 0 stall recoveries across 30 rounds (archive: `benchmarks/results/round-2-rebench/`).
- Unreadable TLS certificate files fail loudly with a typed error identifying the exact path instead of silently connecting without the configured CA.
- Round 2 secondary scope: closed-pump batch contract pinned (immediate failure + re-buffer, superset semantics), non-vacuous `flush_blind` flush test, and `scripts/lib-extension.sh` rebuild-on-change so stale extension artifacts are rebuilt automatically instead of silently reused.

## [0.0.7] - 2026-08-26

### Added

- Homebrew distribution: formula update script, formula PR test workflow, and Homebrew update/test jobs in the release pipeline.
- Coverage pipeline: Rust (cargo-llvm-cov), PHP extension (`-Cinstrument-coverage`), and Laravel (PCOV) with Codecov upload.
- Supply-chain checks via `cargo-deny` (advisories, licenses, bans, sources).
- Horizon integration in the Laravel bridge (`worker=horizon` profile, `Horizon\RabbitMqQueue`/`Horizon\RabbitMqJob` with event dispatching and `deleteReserved`).

### Fixed

- Homebrew tap trust, token handling (`HOMEBREW_TAP_TOKEN`), and idempotent formula PR re-runs in CI.
- Coverage toolchain: rustup LLVM tools for profdata to match Rust 1.96, license allowlist and source registry for `cargo-deny`.

## [0.0.6] - 2026-08-23

### Added

- `drainSettlementErrors` in `pop()` surfaces asynchronous acknowledgement errors.
- `no_ack` transport mode gated behind `best_effort` + `early_ack`.

### Changed

- Performance: fire-and-forget settlement with bounded backpressure and error queue; `wait_all()` replaces sequential waiter polling; `TaggedFuture` eliminates a double `BoxFuture` allocation per publish; `Arc<str>` fields on `Destination`/`MessageProperties` and `Arc<Headers>` on deliveries to avoid deep clones.

### Fixed

- Backpressure hard gate stops accepting deliveries when `max_buffered_bytes` is exceeded.
- Delivery budget and ledger are only released on success or terminal settlement failures.
- `try_next_batch` returns a partial batch on error instead of discarding deliveries.
- Coordinators start for all distinct brokers in multi-broker worker profiles.
- Generation-aware handle invalidation; recovery generation is rolled back on failure and the old consumer is closed on replacement.
- Benchmark fairness: `AUTO_ACK` runs with `confirms=false`, `basic_consume` migration, prefetch 128.

## [0.0.5] - 2026-08-23

### Changed

- Documentation for macOS ARM64 pre-compiled binaries and from-source builds.

### Fixed

- Release asset names prefixed with `v` for PIE compatibility.
- Packagist API submission format (username + API token).

## [0.0.4] - 2026-08-23

### Added

- macOS NTS builds in the release pipeline.
- Dependabot configuration for Cargo, Composer, and GitHub Actions.

### Changed

- Laravel mirror split sequenced after native release publication.

## [0.0.3] - 2026-08-23

### Added

- Early-ACK best-effort mode with a Laravel reliable-mode guard.

### Changed

- Configuration defaults: prefetch raised to 64 and `max_in_flight` to 256.

### Fixed

- Worker supervisor stops all children on `max-restarts` and propagates worker options.
- `status` command returns a non-zero exit code and logs an error when stats collection fails.
- Queue type and durability from configuration are passed to the native transport.
- `message_id` and JSON payload are validated before job creation to prevent redelivery loops.
- Pools are closed before clearing the cache in `flush` and `resetAfterFork`.
- `delivery_limit` without `dead_letter` is rejected to prevent silent message loss.
- Linux builds: version-script linker fixes; Pest v4 upgrade for Laravel 13 support.

[Unreleased]: https://github.com/Goopil/php-rabbit-rs/compare/v0.6.0...HEAD
[0.5.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.15...v0.4.0
[0.3.15]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.14...v0.3.15
[0.3.14]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.13...v0.3.14
[0.3.13]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.12...v0.3.13
[0.3.12]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.11...v0.3.12
[0.0.3]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.2...v0.0.3
[0.0.4]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.3...v0.0.4
[0.0.5]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.4...v0.0.5
[0.0.6]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.5...v0.0.6
[0.0.7]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.6...v0.0.7
[0.0.8]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.7...v0.0.8
[0.0.9]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.8...v0.0.9
[0.1.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.0.9...v0.1.0
[0.1.1]: https://github.com/Goopil/php-rabbit-rs/compare/v0.1.0...v0.1.1
[0.1.2]: https://github.com/Goopil/php-rabbit-rs/compare/v0.1.1...v0.1.2
[0.1.3]: https://github.com/Goopil/php-rabbit-rs/compare/v0.1.2...v0.1.3
[0.1.4]: https://github.com/Goopil/php-rabbit-rs/compare/v0.1.3...v0.1.4
[0.1.5]: https://github.com/Goopil/php-rabbit-rs/compare/v0.1.4...v0.1.5
[0.1.6]: https://github.com/Goopil/php-rabbit-rs/compare/v0.1.5...v0.1.6
[0.2.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.1.6...v0.2.0
[0.2.1]: https://github.com/Goopil/php-rabbit-rs/compare/v0.2.0...v0.2.1
[0.2.2]: https://github.com/Goopil/php-rabbit-rs/compare/v0.2.1...v0.2.2
[0.2.3]: https://github.com/Goopil/php-rabbit-rs/compare/v0.2.2...v0.2.3
[0.3.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.2.3...v0.3.0
[0.3.1]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.0...v0.3.1
[0.3.2]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.1...v0.3.2
[0.3.3]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.2...v0.3.3
[0.3.4]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.3...v0.3.4
[0.3.5]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.4...v0.3.5
[0.3.6]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.5...v0.3.6
[0.3.7]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.6...v0.3.7
[0.3.8]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.7...v0.3.8
[0.3.9]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.8...v0.3.9
[0.3.10]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.9...v0.3.10
[0.3.11]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.10...v0.3.11
