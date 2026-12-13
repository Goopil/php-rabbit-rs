# Real-Broker Reliability Evidence

## Run 2026-12-13: quorum queue expiry despite redeclarations

After verifying the local audit lab identity, the opt-in `delay_expiry_experiment` compared three uniquely named, empty queues on RabbitMQ 4.2.9. All had `x-expires=4000` ms. Once a second it passively verified one quorum queue, passively verified and actively redeclared another quorum queue, and did the same active redeclaration for a classic queue. The test verified existence before every active declaration so a recreated queue could not masquerade as a survivor.

Both quorum queues disappeared after approximately 5.06 seconds; the classic queue survived the full 12-second observation. The acceptance assertion that active redeclaration renewed the quorum lease failed. This result was repeated with automatic lab identity verification; an earlier two-quorum-queue run also lost the active control. Broker logs reported deletion of both empty queues. This establishes a keep-alive failure under the tested configuration, not that an occupied queue was deleted. The automatic expiration of these empty test queues provides cleanup; no existing resources were removed.

Command: `rtk proxy env PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 cargo test -p rabbit-rs-core --test delay_expiry_experiment -- --ignored --nocapture`. The test verifies Docker context, container identity, ports and management node before connecting. A safe correction must address inactive processes and configuration rotation, not just the live coordinator; removing expiry also changes queue lifecycle and needs an explicit bounded-resource design. At-least-once dead lettering must additionally be effective before publishing; these tests did not alter that default.

## Run 2026-12-13: pending dead letter immediately before source expiry

The verified-binding-removal experiment was repeated with the effective at-least-once policy on RabbitMQ 4.2.9 and unique test-owned resources. The confirmed experiment message ID was `ac06a286-d92f-49b5-9024-eb885ce97164`; the control had already been consumed. The source was `rabbit-rs.delay.6250d8e8b03efef1.c3bebec9.30000`, with `x-message-ttl=30000`, `x-expires=90000`, `dead-letter-strategy=at-least-once`, and `overflow=reject-publish`. The destination was `rabbit-rs-it-delay-accept-f024e23297887b3573498955`.

RabbitMQ logged that it could not forward dead letters from the source at 17:54:30 UTC. At 17:55:34, `rabbitmqctl list_queues` reported source `messages=1`, `messages_ready=0`, `messages_unacknowledged=0`, and destination `messages=0`. At 17:55:35 the broker logged deletion of the source quorum queue; samples from 17:55:39 through 17:55:52 showed no source queue and an empty destination. The experiment also observed the bucket disappear while the pool remained open and failed its eventual-delivery assertion after a 90-second observation (one failed test, 96 assertions). This tightly bounds a pending-message loss around source expiration, but is not an atomic observation at the exact deletion instant; the broker counters alone do not expose the pending message ID. Resources were retained, including the test-scoped policy; do not delete them without confirming ownership and state.

## Run 2026-12-12: verified pre-expiry binding removal

- Revision: `dc72b2c3378747e75849b829323129b53cd6e1ec`; debug extension freshly built from that worktree with `extension-tests`; PHP 8.5.6; RabbitMQ 4.2.9. The locally identified `rabbitrs-audit-7f3e` lab was used without stopping it or resetting shared resources.
- Command: `PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 ./scripts/test-laravel.sh --with-extension tests/Experiments/DelayedRoutingAcceptanceTest.php`.
- Result: three acceptance cases failed and the custom-route control passed (157 assertions total). In each failed case the test's healthy control arrived, the publication was confirmed, management verified removal of its uniquely owned binding before the earliest possible expiry, and the test restored the binding after the nominal due time. The publication was not consumed in the subsequent 10-second observation for plugin and default TTL, or 90-second observation for TTL with an effective `dead-letter-strategy=at-least-once` and `overflow=reject-publish` policy. This establishes the acceptance failure under the tested fault, not a proof of when or why the broker discarded a message or a general bound on delivery latency.
- TTL test buckets reported `x-message-ttl=30000` and `x-expires=90000`. In the at-least-once-policy case the bucket disappeared 62.608 seconds after the binding was restored while the pool was still open. The experiment did not capture its message contents or broker deletion event at that instant, so it does not prove queue expiry deleted an in-flight message. Both TTL tests retained their uniquely named resources and the test-scoped policy for inspection; do not remove them without confirming their state and ownership.
- The plugin custom-exchange test passed after provisioning its test-owned binding and verifying it before the due time. This does not make plugin confirmation proof of future routing. Each case ran once; repeat and inspect broker-side dead-letter state before selecting a durable transfer or lifecycle correction.

## Run 2026-12-13: failed-job retention candidate

The local failed-job persistence branch, based on `514fb69` with uncommitted Laravel changes, was tested against the identified RabbitMQ 4.2.9 audit lab. The extension was rebuilt from this worktree with `extension-tests`. Running `PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 ./scripts/test-laravel.sh --with-extension tests/Experiments/PayloadBrokerAuditTest.php tests/Experiments/WorkCommandFailedJobBrokerTest.php` passed four cases with 48 assertions, including the full worker's failed-insert and subsequent redelivery scenario. These runs do not establish retention after repeated outages, exhaustion of broker delivery limits, or dead-letter transfer. The isolated Laravel 12.77.0 focused suite passed 47 tests with 181 assertions after the failure-callback and Horizon reentrancy fixes.

## Run 2026-11-26: initial plugin and TTL binding experiments

- Tested revision: `778ec9d043b93110f1f6cbfee4ff3f8cfcbba51b` (`origin/main` as locally fetched); branch `test/broker-reliability`. The test files were uncommitted additions at the time of this run.
- Environment: isolated Compose project `rabbitrs-audit-7f3e`, three healthy RabbitMQ 4.2.9 nodes, delayed-message plugin 4.2.0, Toxiproxy. PHP dependencies were installed separately in the worktree; the local extension was rebuilt with `extension-tests`.
- Baseline `rtk ./scripts/check.sh`: failed at `cargo-deny` on `url 2.5.8`, `RUSTSEC-2026-0592`. A separate existing branch `fix/url-rustsec-2026-0592` contains the dependency fix; it was not modified here.
- Existing `rtk ./scripts/test-laravel.sh tests/Integration/DelayedJobTest.php`: 2 passed, 3 assertions.
- New `rtk ./scripts/test-laravel.sh tests/Integration/RealBrokerReliabilityTest.php`: 2 passed, 31 assertions. The first verified the returned message ID through a private proxy. The second established an AMQP handshake, applied upstream and downstream timeout toxics, observed the socket close, removed the toxics, and established another handshake. Proxy creation/removal and toxic state were checked via the API.

### Delayed routing when a binding disappears

Command (requires the isolated audit lab and Docker identity checks): `PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 rtk ./scripts/test-laravel.sh --with-extension tests/Experiments/DelayedRoutingAcceptanceTest.php`.

For plugin mode, a custom exchange's delayed binding was created explicitly. A confirmed control message arrived with its original ID. A second delayed publication was confirmed; the binding was deleted and its absence verified through management, then restored after seven seconds. The original experiment did not record enough timing information to prove that removal completed before the four-second delay elapsed. No corresponding job arrived during the following ten-second observation window. The acceptance assertion failed at the expected delivery assertion.

For TTL mode the same experiment was repeated with a broker-declared quorum bucket. Management reported `x-message-ttl=5000`, `x-expires=65000`, the expected dead-letter target and no effective policy. The bound control arrived; the second publication was confirmed before its target binding was removed. No corresponding job arrived within ten seconds of restoring the binding. A follow-up isolated TTL-only run reproduced the expected delivery assertion failure (15 assertions); the bucket and destination resources were retained for inspection.

**Interpretation:** These runs did not meet the stated eventual-delivery acceptance window. The original experiment did not prove that binding removal completed before delivery was due, so the timing of the missing-binding fault remains unverified. They do not establish an upper bound on broker latency or prove when a message was discarded. The initial runs did not print individual message IDs; the experiment was subsequently updated to print them. Repeat with verified timing, separately verified at-least-once dead-letter policy and more detailed broker-side evidence before selecting or certifying a correction.

### TTL with an effective at-least-once dead-letter policy

Command: `PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 rtk ./scripts/test-laravel.sh --with-extension tests/Experiments/DelayedRoutingAcceptanceTest.php --filter=ttl_at_least_once`.

The experiment created a policy matching only its unique bucket and verified through management that `dead-letter-strategy=at-least-once` and `overflow=reject-publish` were effective. The positive control arrived. A second publication was confirmed with message ID `c2e6638b-f2a4-4563-8fcb-c09c7433940b`; its routing binding was removed and later restored, but the original test did not prove the removal preceded expiry of the five-second message TTL. The job did not arrive during the next 90 seconds. Management polling observed that the bucket disappeared 63.784 seconds after restoration, while the PHP pool was still open. The bucket's recorded `x-expires` was 65 seconds. A previous run with the same effective policy also failed to deliver within 90 seconds.

This narrows the lifecycle risk: turning on the safer dead-letter policy alone did not meet the acceptance test, and the bucket itself disappeared during the observation window. The test does **not** establish whether the message remained in the bucket at the instant of disappearance or whether queue expiry caused its disappearance. Capture broker-side pending dead-letter state and a deletion event before making that causal claim. The test-owned destination and policy remain in the isolated lab for inspection; do not switch off the policy while it might still protect pending work.

An earlier plugin run without a manually created custom delayed binding failed its positive control. Inspection of `topology/plan.rs` shows the plan binds the shared `rabbit-rs.delayed` exchange but does not add bindings for `{custom-exchange}.delayed`. Treat this as a separate candidate finding: add a focused regression with explicit management observations before classifying its scope.

Further source review found that the topology plan explicitly treats custom delayed-exchange bindings as an infrastructure responsibility even in declare mode. The Laravel reference clearly describes this responsibility for external and verify modes, but does not state it equally clearly for declare mode. The earlier failed control therefore establishes a documentation/operational gap, not by itself a violation of the implementation's intended topology contract. Verify management bindings and the documented configuration before deciding whether to change topology behavior.

On 2026-11-27, `DelayedRoutingAcceptanceTest.php --filter='observes custom delayed routing'` passed against the isolated broker (1 test, 7 assertions). After a confirmed plugin-delayed publication on a unique custom route in declare mode, the management API showed that the custom delayed exchange existed but had no binding to the test queue. The test then created and verified the queue-name binding, and the control message arrived with its original ID and was acknowledged. The original test did not record whether the binding was confirmed before the delay elapsed. It does not establish safe routing if the binding disappears later.

## Run 2026-11-27: publish error retention

The focused `PublishErrorRetentionTest.php` passed against the isolated real broker from the remediation worktree (1 test, 5 assertions): three distinct mandatory returns were accounted for, and the native publish-error eviction counter remained zero. This test covers the scenario it exercises, not the separate destructor-time or bounded-queue overflow cases.

## Run 2026-11-27: pool recovery through Toxiproxy

After updating the investigation branch to include main revision `1c1aea2ace67b2fc486f521495c7d9865f51f0d3`, all three `RealBrokerReliabilityTest.php` scenarios passed against the isolated lab (62 assertions). The recovery scenario publishes a control message, cuts both proxy directions, observes a non-ready pool state, accepts a second message into the local publish buffer during the outage, restores the proxy, observes a reconnect and ready state, and consumes both messages with distinct original IDs. It allows duplicate deliveries and does not acknowledge the control immediately before the cut. The tests create unique queues and proxies, verify their deletion, and do not rewrite the vhost's shared permissions.

A fourth scenario then established a consumer, received a uniquely identified publication without acknowledging it, cut and restored both proxy directions, and observed the pool reconnect. The broker redelivered the same ID and payload after recovery, with the Laravel attempt count increasing from one to more than one; the replacement delivery was acknowledged. The complete file passed four tests with 88 assertions. This observation does not test an acknowledgement issued with the stale pre-outage delivery token.

The second publication was deliberately held in the local buffer until after recovery. This proves this buffered-outage path; it does **not** establish replay of an unconfirmed publication that had already reached the broker before the cut, nor durability across process termination. Those cases remain open.

### Cleanup limitation

RabbitMQ 4.2.9 rejected both `if-unused=true` and `if-empty=true` queue-delete options for quorum queues with HTTP 400. The original TTL test's cleanup assertion therefore masked its main delivery failure. The experiment now retains TTL resources instead of forcing deletion. Do not run the lab's `down -v` scripts against a shared Compose project. The owned isolated lab remains available for inspection; cleanup requires verifying ownership and an explicit safe lifecycle for the retained test messages.

## Laravel failed-job persistence for raw JSON without UUID

On 2026-11-29, against revision `8e3d1110fe7877671e44ec1b27dde2346eaba809`, the opt-in `tests/Experiments/PayloadWorkerFailureTest.php` characterization used Laravel's real `Worker` and `DatabaseUuidFailedJobProvider`, an in-memory SQLite `failed_jobs` table, and a fake native delivery. For the raw JSON body `{}` with one allowed attempt, the provider raised an `ErrorException` on the missing `uuid`, no failed-job row was inserted, and the delivery fake observed one ACK request. The characterization passed (1 test, 4 assertions); the separate acceptance assertion that a delivery must either be persisted or not acknowledged failed.

The separate opt-in `PayloadBrokerAuditTest.php` repeated the scenario against RabbitMQ 4.2.9 using the extension built from revision `85754a0d52f45720a388f4231899218f1259d8e1` (2 tests passed). It called `Worker::process` with an explicit failed-job provider listener; it did not exercise the complete `queue:work` command. The job arrived on its first attempt, failed on missing `job`, and failed-job persistence then failed on missing `uuid`. The native ACK counter increased and no `failed_jobs` row existed. After the consumer closed, broker-side `rabbitmqctl` reported zero consumers and unacknowledged messages, and no redelivery was observed over three seconds. An unacknowledged control was redelivered after closure. The native counter records successful transport settlement, not an AMQP confirmation of the ACK; the broker observations and control support loss in this tested scenario, within the observation window.

At that time both experiments were excluded from the regular suite and characterized pre-fix behavior. A proposed constructor-level validation was rejected because `pop()` is also used by custom consumers of raw JSON; a later `fire()`-level prototype did not solve failure-provider persistence or Horizon events and remains unpublished.

On 2026-12-03, an additional opt-in `PayloadWorkerFailureTest.php` acceptance test used Laravel's `Worker::process` with a valid Laravel payload and a `JobFailed` listener that throws to simulate an unavailable failed-job provider. The provider exception propagated, but the delivery fake recorded one ACK request, so the no-terminal-settlement assertion failed. This is a fake-delivery test: it does not establish broker-side settlement, full `queue:work` behavior, or recovery under repeated provider outages. Laravel's worker can continue after an exception, so merely leaving the message unacknowledged may stall the prefetch window; repeated requeueing can also encounter native poison or broker delivery limits. Test those paths before claiming an at-least-once fix.

A second fake-delivery acceptance test registers a listener that returns `false` before a simulated failure-provider listener. Laravel stops event propagation, the provider listener is not called, and the delivery is nevertheless ACKed. The acceptance assertion fails. Laravel's dispatcher can also defer events, so a successful return from `dispatch(JobFailed)` alone does not prove that failure persistence ran; any proposed fix needs an explicit persistence outcome.

The same day, `PayloadBrokerAuditTest.php` repeated the valid-payload provider-outage scenario against the isolated RabbitMQ 4.2.9 lab, using an extension built from `0996e3cc4f6dc3081232d08ea06d7bdea79f1ff6`. The opt-in run passed two characterization tests with 41 assertions: a control delivery was redelivered after its pool closed; the valid failed job propagated the provider exception, incremented the native ACK counter, and was not returned by broker management during the three-second observation after its consumer closed. This uses `Worker::process` with a simulated throwing listener, not the full `queue:work` command or a real unavailable database. It characterizes the pre-fix behavior and does not prove what happens after the observation window.

On 2026-12-06, two opt-in acceptance tests extended this evidence to the full `queue:work --once --tries=1` command and Laravel's actual SQLite UUID failed-job provider. `WorkCommandFailedJobPersistenceTest.php` first confirms a failed job is recorded and ACKed when the table exists; after the table is dropped, the worker reports the actual `QueryException` but the fake delivery still records an ACK. Its no-ACK acceptance assertion fails (8 assertions reached). `WorkCommandFailedJobBrokerTest.php` runs the same failing insert with a real quorum queue on the isolated audit broker: an unacknowledged control is redelivered after pool closure, but the failed job is not returned by the management API within three seconds after closure, so its retention assertion fails (8 assertions reached). The test used the existing debug extension from the main checkout, not a freshly built release artifact; it exercised the current PHP worktree. Dropping the table simulates a failed insert, not a network outage of the database. The broker test deletes only its uniquely named test queue after verifying the broker identity. Neither test is part of the default suite until the failure is fixed.

After the PHP driver change, the real-broker acceptance test passed: the worker left the delivery unacknowledged after the failed INSERT, the same message ID and payload were redelivered after pool closure, and a subsequent worker recorded and ACKed the failure after the SQLite table was restored. The existing debug extension from the main checkout was reused. The control and the raw-payload and simulated-provider-outage broker tests also passed. These tests do not establish behavior across repeated connection failures, delivery-limit exhaustion, dead-letter transfer, or a database network outage. The fake-delivery retention cases now run in `tests/Feature/FailedJobRetentionTest.php`.

Commands, from `packages/laravel-queue` without the native extension:

```bash
php vendor/bin/pest tests/Feature/FailedJobRetentionTest.php tests/Feature/FailedJobTransactionTest.php
php vendor/bin/pest tests/Experiments/WorkCommandFailedJobPersistenceTest.php
```

The feature tests are part of the regular suite. The full `queue:work` acceptance test remains opt-in.

The broker experiment is specific to the isolated audit lab. Build the extension first, then from `packages/laravel-queue` run:

```bash
PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 php -d extension=../../target/debug/librabbit_rs_php.dylib vendor/bin/pest tests/Experiments/PayloadBrokerAuditTest.php tests/Experiments/WorkCommandFailedJobBrokerTest.php
```

This command assumes macOS, a local Docker daemon and no intermediary proxy on the broker ports. Use the platform-specific extension artifact where applicable. Before creating or deleting a uniquely named queue, the test verifies the container identity, Compose labels, host ports and management node. It does not alter vhost permissions. The tests invoke `rabbitmqctl` in the named lab container to obtain counters unavailable through this lab's management API.

## Open investigations

- Inspect the broker-side pending dead-letter state and queue deletion event under the test-scoped at-least-once policy; test a missing DLQ destination separately.
- Investigate `x-expires` after all publishers stop and after bucket configuration rotation; an empty queue disappearing does not prove loss.
- Test classic-queue retries, invalid Laravel payloads, multiple asynchronous errors, and bulk partial success with real broker evidence.
- Exercise plugin and auto-mode resolution without the plugin; use a separate owned Compose project or a serial profile transition after checking lab ownership.
- Capture baseline and post-change performance measurements. No performance gain has been measured yet.
