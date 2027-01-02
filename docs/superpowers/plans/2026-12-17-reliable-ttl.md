# Opt-in Reliable TTL Delay Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement and verify the tasks below.

**Goal:** Add an opt-in TTL delay mode that retains expired messages for confirmed dead-letter transfer under explicit, continuously maintained broker prerequisites, while preserving existing modes and queues.

**Architecture:** A bounded allowlist of exact destinations and explicit per-queue limits constrain new versioned quorum buckets. Queue arguments request at-least-once dead-lettering and reject-publish, and omit queue expiry. The application cannot prevent administrator policies from overriding those arguments; the operational contract and migration procedure must state this limit.

**Tech Stack:** Rust 1.98.1, Tokio, Lapin through the transport abstraction, PHP/Pest, Laravel, RabbitMQ 4.2.9.

**Progress, 2026-12-30:** A candidate implements the opt-in route, bounded buckets, consumer pause, observable incident and operator recovery guidance. Focused tests and single-node broker experiments cover cancellation at full prefetch, retention and controlled redelivery, with one PHP extension and supervisor alert experiment. The pause remains process-local; `rabbit-rs:work` does not hold a slot after its child exits, so deployment requires explicit external supervision. Final integration checks and independent review remain pending; see `docs/audit/2026-12-20-reliable-ttl-acceptance.md` for evidence and limits. The checkboxes below retain the original acceptance criteria and do not assert completion.

**Source failure handling, 2026-12-31:** A source stream error or broker cancellation now pauses only that subscription with a non-evictable `SourceUnavailable` incident and alert. It does not throw a connection exception that would make Laravel destroy a consumer with another active pause. Other subscriptions can continue; an operator must replace the worker after addressing the failure. Automatic resubscription on the same connection is not implemented.

**Operator diagnostics, 2026-12-31:** Pauses expose a fixed, sanitized cause and a SHA-256 hash when the producer supplied a nonempty message ID. The fallback ID for messages without one is not stable across redelivery. Logs remain best-effort and operator supervision remains required.

**Shutdown follow-up, 2027-01-01:** Reliable delayed releases are tracked while queued, in flight or waiting to retry. Unfinished releases become `Lost` after the bounded close drain; releases completed within the budget retain their terminal outcome. Pending reliable poison ACKs and rejects also use that same drain before any remaining work is abandoned for broker redelivery.

**Direct publisher validation, 2027-01-02:** Direct reliable TTL subscriptions reject an assigned publisher without confirms and mandatory routing or with a different delay plan. Callers still have to ensure the publisher targets the subscription's broker and vhost; the direct API does not verify this identity.

## Global constraints

- Preserve existing `auto`, `plugin` and `ttl` behavior and every existing delay queue; never sweep, delete or purge old buckets during migration.
- `ttl_reliable` is opt-in and requires `delay.reliable` with positive `max_messages`, positive `max_bytes`, and 1–128 exact destination pairs `{exchange, routing_key}`; bounds fit signed 64-bit AMQP integers and string fields fit the AMQP short-string boundary.
- Require effective safe publisher confirms and reject TTL buckets exceeding the AMQP adapter's unsigned 32-bit millisecond range. Validate consumer destinations before consumption and preserve the original when a delayed release cannot be republished; a pending token inaccessible to Laravel is not a complete recovery path.
- Request `x-dead-letter-strategy=at-least-once`, `x-overflow=reject-publish`, `x-max-length` and `x-max-length-bytes`. Keep `x-message-ttl` and the original dead-letter destination; omit `x-expires`.
- Effective operator policies must remain compatible throughout each message's lifetime; broker quota and operator-controlled lifecycle must bound queue generations. Reject-publish limits may be exceeded briefly.
- On a durable delayed-release failure, pause only the affected subscription on the worker, retain the original delivery unacknowledged, and make the affected broker, queue, message identity and actionable cause observable without exposing credentials. Other subscriptions and settlements already in progress must remain usable. Provide and test an operator recovery procedure: inspect the cause, correct broker topology or deploy corrected configuration, then explicitly resume or perform a controlled worker restart. A restart closes the channel and can cause redelivery; prevent uncontrolled restart loops and document RabbitMQ acknowledgement timeouts and quorum delivery limits. No in-place cross-process resume mechanism is assumed until it is implemented and verified.
- Version names when broker-visible arguments change, preserve message IDs, and reject a destination outside the configured allowlist before accepting a PHP publication.
- Native pool identity must reflect the reliable configuration; `queue:clear` and migration documentation must not claim to purge unenumerated retired generations.
- Use real-broker tests only on disposable resources whose identities are verified; preserve old audit labs and volumes.

## Task 1: Native routing, validation and bucket identity

**Files:** `crates/rabbit-rs-core/src/config.rs`, `topology/delay.rs`, `publisher/delay.rs`, `pool/recovery_coordinator.rs`, `client.rs`, `crates/rabbit-rs-php/src/conversion.rs`; relevant Rust and PHP tests.

**In progress, 2026-12-19:** The uncommitted implementation rejects `early_ack` and `no_ack` in reliable mode, and its purge skips only a typed 404 rather than silently accepting other protocol failures; regression tests preserve legacy modes. The full quality gate passes locally (577 tests, 2 skipped); rerun it after the remaining fixes. Remaining blockers: out-of-range delayed releases can follow the poison path and acknowledge the original, failed delayed releases can leave an inaccessible pending token, and queue clearing does not safely account for every destination or retired generation. Real-broker verification remains required.

- [ ] Add tests showing that `ttl_reliable` rejects missing/invalid bounds, empty or oversized destination lists and out-of-list delayed destinations, and that legacy modes retain their previous behavior. A minimal valid shape is:

```json
{"mode":"ttl_reliable","buckets":[5],"max_buckets":8,"reliable":{"max_messages":1000,"max_bytes":1048576,"destinations":[{"exchange":"","routing_key":"jobs"}]}}
```

- [ ] Add tests asserting that a reliable bucket is durable quorum, has TTL and the original DLX, has no expiry, contains the four requested arguments, and has a deterministic name distinct from the legacy bucket and from other argument sets. Confirm the tests fail before implementation.
- [ ] Implement validation, pool fingerprinting and routing with the above contract. Do not silently fall back to plugin when reliable configuration is invalid. Do not arm legacy expiry keep-alive for the new non-expiring buckets.
- [ ] Run `rtk cargo fmt --all`, focused config/publisher/topology/recovery/clear tests and `rtk ./scripts/check.sh`.

## Task 2: Laravel configuration boundary

**Files:** `packages/laravel-queue/src/Config/ConnectionCompiler.php`, configuration defaults only if required, and `packages/laravel-queue/tests/Unit/ConnectionCompilerTest.php`.

**In progress, 2026-12-19:** This worktree includes uncommitted Laravel compiler validation for safe publishing, millisecond bounds, and manual acknowledgements in reliable mode. The compiler tests cover explicit and inherited settings and preserve the legacy modes; the compiler and delay-guard suites pass 165 tests / 311 assertions, and PHPStan and Pint pass. Consumer recovery after a failed delayed release and real-broker verification remain open.

- [ ] Add failing tests for the JSON shape above, missing reliable settings, invalid limits, invalid/duplicate destination entries, oversized or NUL-containing AMQP strings, and unchanged legacy modes.
- [ ] Normalize the new values to the identical native shape, keeping existing path-specific validation and the Laravel `auto` probe behavior.
- [ ] Run the focused compiler and delay guard Pest tests without loading the native extension; verify PHP 8.4/8.5 and Laravel 12/13 in CI.

## Task 3: Broker evidence and operational contract

**Files:** an opt-in test under `packages/laravel-queue/tests/Experiments/`, design/reference documentation, changelog, and the audit evidence report.

**In progress, 2026-12-20:** The opt-in experiment in `crates/rabbit-rs-php/tests/Experiments/reliable-ttl.php` passed on a dedicated RabbitMQ 4.2.9 node with no policy observed: two confirmed identities and payloads survived an absent binding and restart and arrived after the binding was restored; a capacity NACK was surfaced. It did not cover cluster failover, the byte limit, policy changes between checks or the subsequent experimental consumer retry. The test-owned brokers and volumes remain preserved.

- [ ] On a verified disposable RabbitMQ instance, confirm the effective queue arguments and policy, then test publication with the target binding absent, wait beyond the legacy expiry, restart the broker, restore the binding, and verify the original message ID and payload are delivered. Record timing and bounded observation limits.
- [ ] Exercise queue capacity and confirm rejection is surfaced; demonstrate that an operator policy can override requested arguments and document that the mode depends on compatible policy remaining in force.
- [ ] Document pre-existing queues, rolling deployments, destination/queue generation bounds, `queue:clear` limitations, monitoring and operator prerequisites. Make clear that the new mode is opt-in, conditional, and does not repair legacy queues.
- [ ] Run the complete quality gate and independent review before opening a reviewable PR; report every untested broker/version or migration case.
