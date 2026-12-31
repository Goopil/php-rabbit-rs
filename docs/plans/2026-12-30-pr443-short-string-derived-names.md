# PR #443 Follow-up: Config-Level Validation of Derived AMQP Short Strings

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Reject every *derived* AMQP short string (consumer tags, expanded route bindings, dead-letter destinations) at configuration time, before it can reach the transport and permanently fail a shared broker connection.

**Architecture:** The parent PR (#443) validates literal names (queues, vhosts, properties) in config and at the wire boundary, but three families of names *derived from valid config* still reach the transport, where a `Configuration` error is non-recoverable and transitions the pool to `FailedPermanent` (`recovery_coordinator.rs` `loss_error`, `transport.rs` `is_recoverable`). This plan moves those rejections into `Config::validate` / `synthesize_auto_profile` so invalid input fails with a `ConfigError` path before profile registration or topology application.

**Tech Stack:** Rust 1.98.1, edition 2024, `rtk` wrapper, nextest via `scripts/check.sh`.

**Spec:** GitHub PR #443 review findings (HeyDeer findings 9ecab490 / f5cbbc3e) plus the mode-gate matrix verified against `topology/reconciler.rs` and `topology/plan.rs` (documented in Task 2/3).

## Global Constraints

- Unsafe Rust is forbidden; `#![forbid(unsafe_code)]` untouched.
- English only in code, comments, docs, commits.
- Reuse `crate::transport::validation::{is_valid_short_string, validate_short_string, SHORT_STRING_ERROR}` — no new limit constants.
- Error diagnostics must NOT echo the invalid value (mirror existing tests: `!error.to_string().contains(&value)`).
- Gates derived from the reconciler (`topology/reconciler.rs:55-70`): bindings are applied in `TopologyMode::Declare` **only**; declared/verified entity names apply in Declare **and** Verify; External applies nothing. Never reject in External what the transport would never see.
- Preserve unrelated dirty files outside this worktree; commit only files this plan lists.
- Run `rtk cargo fmt --all` after Rust edits; full gate `rtk ./scripts/check.sh` before claiming completion.

## Review Focus

- A valid 255-byte queue whose expanded binding fits must stay accepted (no over-rejection) — pinned in Task 2.
- External mode must accept configs whose bindings would overflow (transport never binds there) — pinned in Task 2.
- The consumer-tag check must bound the *full generated tag*, not a magic name length — pinned in Task 1.
- Dead-letter defaults (`routing_key: None` falls back to the queue name) must not be rejected — pinned in Task 3.
- Verify mode must reject overflowing declared-entity names (verify_* validates specs too) — pinned in Task 2/3.

---

### Task 0: Verify the consumer tag derivation (read-only)

- [ ] **Step 1:** Read `crates/rabbit-rs-core/src/consumer/set.rs` around lines 297-340 and the `SubscriptionId` definition. Confirm the generated tag is exactly `format!("rabbit-rs.{}", subscription.id)` where `id` is the subscription name. If the id is a composite (e.g. `worker.subscription`), adjust the boundary in Task 1's test so it exercises the real composition — the check itself (validate the full tag) stays valid either way.

### Task 1: Bound the generated consumer tag in `validate_worker`

**Files:**
- Modify: `crates/rabbit-rs-core/src/config.rs` (`validate_worker`, ~line 822; tests module)
- Test: `crates/rabbit-rs-core/src/config.rs` tests module

**Interfaces:**
- Produces: `validate_worker` rejects subscription names whose generated tag `"rabbit-rs." + name` fails `is_valid_short_string`, with path `workers.<worker>.subscriptions.name` (bounded path — do not embed a 246-byte identifier) and a message naming the derived-tag limit.

- [ ] **Step 1: Write the failing test** `subscription_names_keep_the_generated_consumer_tag_within_amqp_limits` in the `config.rs` tests module, style of `subscription_queue_names_obey_amqp_short_string_limits_in_every_topology_mode`:
  - mutate `candidate.workers[0].subscriptions[0].name`;
  - `"n".repeat(245)` → `validate()` succeeds;
  - `"n".repeat(246)` and `"bad\0name"` → `Err`, `error.path()` == `workers.main.subscriptions.name`, message mentions the consumer tag limit, and message does not contain the invalid name.

- [ ] **Step 2: Run** `rtk cargo test -p rabbit-rs-core config::tests::subscription_names_keep_the_generated_consumer_tag_within_amqp_limits` — expect FAIL (name accepted).

- [ ] **Step 3: Implement** in `validate_worker`: after the uniqueness check, `let tag = format!("rabbit-rs.{}", subscription.name);` reject with `ConfigError::new(format!("workers.{worker_name}.subscriptions.name"), ...)` when `!is_valid_short_string(&tag)`.

- [ ] **Step 4: Run** the focused test — expect PASS. Run `rtk cargo test -p rabbit-rs-core config::tests` — expect no regressions.

### Task 2: Validate route exchanges and expanded binding keys

**Files:**
- Modify: `crates/rabbit-rs-core/src/config.rs` (`Config::validate`, `synthesize_auto_profile`, tests)
- Modify: `crates/rabbit-rs-core/tests/auto_profiles.rs`
- Test: both files above

**Interfaces:**
- Consumes: `Config.routes: BTreeMap<String, RouteConfig>` (`RouteConfig { broker, exchange, routing_key }`, `routing_key` carries the `{queue}` template), `Config.topology_mode`.
- Produces: private helper on `Config` (suggested signature):
  `fn validate_route_binding(&self, queue: &str, broker: &str) -> Result<(), ConfigError>`
  returning for the first offending route a `ConfigError` with path `routes.<name>.routing_key` and a message stating the expanded binding key exceeds the 255-byte AMQP short-string limit (no echoed values).

- [ ] **Step 1: Write the failing config tests** (one test fn, looped):
  - worker subscription queue 250 bytes + a route (nonempty exchange, `routing_key: "events.{queue}"`, same broker) with `topology_mode = TopologyMode::Declare` → `validate()` error, path `routes.<name>.routing_key`;
  - same config with `topology_mode = TopologyMode::External` → `validate()` succeeds;
  - queue exactly 255 bytes + `routing_key: "{queue}"` in Declare → succeeds;
  - route with `exchange` of 256 bytes in Declare → error (path `routes.<name>.exchange`);
  - route with 256-byte exchange in Verify → error (verify_exchange validates specs).

- [ ] **Step 2: Run** the new tests — expect FAIL.

- [ ] **Step 3: Implement** a dedicated pass in `Config::validate` after `validate_worker` (iterate workers × subscriptions × routes; route skipped when `exchange.is_empty()` or broker differs):
  - when `topology_mode != External`, validate `route.exchange` with `validate_short_string(&route.exchange, &format!("routes.{name}.exchange"))`;
  - when `topology_mode == Declare`, validate the expanded key `route.routing_key.replace("{queue}", &subscription.queue)` with `validate_short_string(.., &format!("routes.{name}.routing_key"))`.
  - Reuse the same helper from `synthesize_auto_profile` for the `__auto__` queue so both paths share the expansion logic.

- [ ] **Step 4: Write the pool-level test** in `tests/auto_profiles.rs`, mirroring `invalid_auto_queue_names_fail_before_transport_or_profile_registration`: config with a route (nonempty exchange, `events.{queue}`) on the single broker; `pool.consumer(&format!("__auto__.<250-byte queue>"))` → `ClientErrorKind::Configuration`, message contains `routes.` and the profile is not registered (`transport.operations()` empty).

- [ ] **Step 5: Run** `rtk cargo test -p rabbit-rs-core --test auto_profiles` and `rtk cargo test -p rabbit-rs-core config::tests` — expect PASS.

### Task 3: Validate dead-letter destinations

**Files:**
- Modify: `crates/rabbit-rs-core/src/config.rs` (same validation pass, tests)

**Interfaces:**
- Consumes: `DeadLetterConfig { enabled, exchange, queue, routing_key: Option<String> }`; `None` routing_key falls back to the (already validated) queue name in `plan.rs:361`.

- [ ] **Step 1: Write the failing test** `dead_letter_destinations_obey_amqp_short_string_limits` looping over the three fields (`exchange`, `queue`, `routing_key` as `Some(...)`) with `"s".repeat(256)` and `"bad\0value"`: `dead_letter.enabled = true` → error with path `dead_letter.<field>`; `enabled = false` with invalid values → succeeds (dead letter never materializes); `routing_key: None` → succeeds.

- [ ] **Step 2: Run** — expect FAIL.

- [ ] **Step 3: Implement** in the same `Config::validate` pass, gated on `dead_letter.enabled && topology_mode != External`: `validate_short_string` on `exchange` (`dead_letter.exchange`), `queue` (`dead_letter.queue`), and `routing_key` when `Some` (`dead_letter.routing_key`).

- [ ] **Step 4: Run** focused tests — expect PASS.

### Task 4: Gate, changelog, commits

- [ ] **Step 1:** `rtk cargo fmt --all`
- [ ] **Step 2:** `rtk cargo test -p rabbit-rs-core` — no regressions.
- [ ] **Step 3:** `rtk ./scripts/check.sh` — full quality gate must pass.
- [ ] **Step 4:** CHANGELOG `[Unreleased]` → extend the existing `### Fixed` bullet to cover generated consumer tags, expanded route bindings, and dead-letter destinations.
- [ ] **Step 5: Commit** (messages fixed by the orchestrator; conventional commits, imperative, ≤70-char subject):
  1. plan file only: `docs(plans): Add derived short-string validation plan`
  2. everything else: `fix(core): Validate derived short strings at configuration time`

---

## Out of scope (documented, do not implement)

- Double validation pump/wire (defense in depth, keep).
- `MAX_HEADER_NESTING = 64` bound (intentional, matches the newer codec).
- Username/credential bounding (SASL response is a longstr — no panic path).
- PHP buffered publications rejected at flush (author's documented follow-up).
- vhost `.`/`..` URI handling (separate existing issue).
