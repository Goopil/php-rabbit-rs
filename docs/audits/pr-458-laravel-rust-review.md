# PR #458: Laravel Rust queue driver reliability review

## Scope and evidence

The original review was a static inspection of PR #458 at commit `e84849b7f3be026fd629d9014f28779ca0702d97`. Its failure scenarios were hypotheses derived from code and configuration, not broker incidents reproduced at that time. The changes and tests below were applied to the PR worktree after reconciling its design with the current core behavior.

Mock-transport tests now reproduce the settlement, retry, routing, source-generation, and invalid-payload contracts. Real-broker fault scenarios and comparable CodSpeed benchmarks remain outstanding; the CI interop run described below was partial.

## Findings and disposition

### Settlement reported before completion

**Original finding:** `Held` represented admission of a settlement command, not completion of the core transport operation. A later publisher or transport failure could be invisible to the Rust worker.

**Disposition:** Fixed for the Rust driver with additive `Delivery::{ack_and_wait, release_and_wait, reject_and_wait}` APIs. The existing fire-and-forget and `try_*` methods remain available for the PHP extension. A failed awaited operation is returned to the caller; non-terminal transport failures close the affected consumer channel under a bounded deadline so the unacknowledged original can be redelivered. Tests cover ACK errors, failed retry publication, caller cancellation, timeout, and the original remaining unacknowledged.

**Boundary:** AMQP has no per-message ACK confirmation. A successful ACK call means the transport operation completed, not that RabbitMQ individually confirmed that ACK. Retry publication is publisher-confirmed before the original ACK, so a connection failure in between may produce a duplicate.

### Attempt accounting and the core cap

**Original finding:** `release(0)` on classic queues used a broker requeue and did not persist an incremented application count; the core's default cap could also prevent Laravel from seeing a later attempt.

**Disposition:** The Rust driver's awaited release republishes even at zero delay, preserves `message_id`, increments `x-rabbit-rs-attempts`, waits for confirmation, then ACKs the original. The driver compiles `consumer.max_attempts` as unset and rejects direct configs that retain a core cap. Tests cover repeated explicit releases on classic and quorum mock queues, the former attempt-20 boundary, `confirms=false`, and the confirm-before-ACK duplicate window.

**Boundary:** A classic queue exposes a redelivered flag rather than an exact crash-redelivery count. Repeated process/broker crash redeliveries cannot be promised an exact attempt number; this is documented rather than hidden behind an invented counter.

### Retry destination, purge, and maintenance

**Original finding:** A retry could select a same-named route from another broker or a shared routing key, while `clear_route` and keep-alive could miss the bucket actually used.

**Disposition:** Core retries use the source queue's default-exchange binding on its own broker. Retry, TTL purge, and keep-alive use the same destination resolver. `clear()` still reports only the approximate pre-purge main-queue count, purges safe TTL buckets, and is not atomic with concurrent publications or reserved jobs. It refuses a known shared route or a named-exchange route whose ownership cannot be verified in non-declare topology mode. The driver resolves clear's broker from the source subscription and refuses a queue name present on multiple brokers.

**Migration:** Historical retry buckets may use the former `(queue, queue)` destination and may overlap with configured delayed publications. They are not purged by guessed names. Stop new delayed publications, drain old buckets through their existing routes, verify them empty, and remove old topology only when its ownership is understood. Plugin delayed-exchange messages are not TTL buckets and cannot be purged by `clear()`.

### Delay safety and topology

**Original finding:** Public direct configs could bypass Safe confirms; plugin mode could confirm a delayed publish without the final binding; external topology could trigger lazy declarations; sub-millisecond positive delays could truncate to zero; TTL transfer depended on broker dead-letter policy.

**Disposition:** Driver constructors reject effective non-Safe publication (including `confirms=false`), non-null core retry caps, and plugin/auto delay strategies. Positive delays require declared TTL topology; external topology remains available for immediate operations and returns an explicit error for positive delay operations. Declared plugin topology in the shared core now provisions named delayed-exchange bindings, although the Rust driver does not accept plugin mode. Positive sub-millisecond delays round up to one millisecond before bucket selection.

TTL buckets are quorum queues with `x-dead-letter-strategy=at-least-once`, `x-overflow=reject-publish`, and no `x-expires`. RabbitMQ version support and operator policies are deployment preconditions; the local mock verifies declared arguments, not broker enforcement. Documentation does not make an unconditional delivery guarantee for unsupported broker versions or overridden policies.

### Recovery, renewal, and invalid payloads

**Original finding:** A replaced source could remain hidden in a cached multi-broker composite; `renew()` only checked whether any source was open; invalid UTF-8 rejection was fire-and-forget and could silently lose the message.

**Disposition:** Reserve-cache invalidation compares handle identity before clearing, so a stale `SourceReplaced` signal cannot erase a newer handle. Core exposes source-specific delivery currency using subscription, connection key, and generation; `renew()` returns `Lost` when that delivery's source was replaced even if another composite source remains live. `RabbitRsJob::message_id()` exposes the stable AMQP identifier.

For non-UTF-8 payloads, the driver does not issue a reject. It records a suspended state, invalidates the matching cached handle, closes the composite under a bounded deadline, leaves the delivery unacknowledged for broker redelivery, and fails subsequent reserve calls until a new driver is created. Close failures are returned in the error; there is no hot reconnect loop.

### Interoperability and lab safety

**Original finding:** The original tests used a management publish and a Rust consumer rather than both actual drivers, and the documentation could be read as promising cross-runtime job execution. The recovery integration test also selected a Docker container by host port alone.

**Disposition:** The interop test now invokes the real PHP queue driver in both directions when `scripts/test-integration.sh` provides PHP and the extension. It covers raw JSON transport and explicitly checks that a PHP raw publish can omit the Rust attempts header; it does not claim that a PHP-serialized object is executable by Rust or vice versa. The integration restart helper requires the expected `rabbitrs` Compose project, RabbitMQ service label, and host port before restart or permission changes.

The isolated CI lab exercised the integration suite and both PHP interop directions, but the interop suite failed because the inactive direction called an undefined `skip()` function. The intended PHP-side checks passed, although the PHP-to-Rust test could not complete its Rust reservation after that failure. The skip mechanism was corrected and the complete suite must be rerun.

After rebasing onto `main`, the integration runner was corrected to execute Pest from the Laravel package directory. A focused runner test reproduces and checks this working-directory requirement without starting Docker.

## Validation status

- `rtk ./scripts/check.sh`: passed after the rebase; 637 tests started across 32 binaries, 2 skipped. The dependency audit passed; it emitted a non-blocking duplicate `windows-sys` lockfile-version warning.
- The isolated integration-runner working-directory test passed after reproducing the failure before the fix.
- Focused Rust core tests: 527 passed, 2 ignored. Laravel Rust driver tests: 47 passed.
- Rust integration and interop targets: compiled with the `integration` feature using `--no-run`. `php -l` passed for `packages/laravel-queue/tests/Integration/InteropTest.php`; `bash -n` passed for `scripts/test-integration.sh`; `git diff --check` passed.
- The local RabbitMQ lab and PHP bridge were not executed: host port `5672` belonged to a different Compose project. The isolated CI lab passed the Rust integration and Laravel Rust driver suites, then found the interop skip error described above; the complete integration gate must be rerun.
- CodSpeed comparisons and broker fault scenarios remain unexecuted locally. The machine had approximately 2 GB free and no optimized benchmark build, so compiling two comparable benchmark runs was not attempted. Re-run the bridge and integration suite on an isolated, identified `rabbitrs` lab before claiming real-broker compatibility; compare benchmarks only on comparable hardware.