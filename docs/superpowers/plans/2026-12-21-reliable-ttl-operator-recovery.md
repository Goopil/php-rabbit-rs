# Reliable TTL: operator recovery proposal

This document proposes an operational contract for a paused delayed release.
The worktree contains a preliminary process-local snapshot and live supervisor
log relay, but the complete pause, recovery and broker contract is **not yet
validated**. Do not treat this proposal as an availability guarantee.

## Selected local operating model

The operator selected a process-local pause and controlled restart after the
cause is corrected, without a new shared-state dependency. The affected worker
keeps running so its other subscriptions and outstanding settlements can
progress. A pause does not intentionally terminate a child process. It is not a
fleet-wide queue pause and does not prevent another worker from consuming the
same queue.

The pause is lost when the worker or its native consumer generation is
replaced. Before enabling this mode, operators must arrange for supervision and
deployments to leave affected workers running until intervention. In
`rabbit-rs:work`, disable autoscaling and do not set `--max-jobs`, `--max-time`,
`--once`, or `--stop-when-empty`; avoid an unrelated `queue:restart` or rolling
deployment during an incident. The default child memory limit can also recycle
a worker; configure memory and alerting with that behavior in mind. A crash,
job timeout, connection failure, broker acknowledgement timeout, external
orchestrator decision, or an operator signal can still end the pause and cause
redelivery. This local design cannot make an operator gate survive such events.

## Concrete signal and recovery work

The current worktree prototype retains one pause incident per subscription,
exposes `Consumer::getPausedSubscriptions()` to its owning PHP process, emits
a versioned native pause record, and relays validated records through
`rabbit-rs:work` while the child is alive. The record identifies the configured
subscription by SHA-256, the worker PID and index, the connection generation,
the channel-scoped delivery tag, and a broad error kind. A hash of a predictable
subscription name is not secret; the tag is not a stable message identifier.
Operators can hash names from the affected worker profile to map an alert back
to its configuration. Subscriptions are unique within a validated profile.
The record is unauthenticated stderr, not a durable alert channel. Enable the
PHP sink with `RABBIT_RS_LOG=error` or a more verbose level, collect supervisor
logs, and monitor logging itself. The snapshot is local to the owning process;
it cannot be queried by a separate Artisan command. Neither the full PHP-to-
broker path nor crash/restart recovery has yet been validated.

The candidate uses a per-subscription lookahead to observe source failures
while delivery permits are held. Lookahead stores at most the configured
prefetch ceiling, with a payload budget equal to `max_buffered_bytes` and a
separate metadata budget equal to the greater of that value or 1 MiB. Nested
header traversal is capped at 32 levels. If either budget or the message count
is exceeded, the source is cancelled and the subscription pauses with reason
`SourceCapacity`; retained and overflow deliveries remain unacknowledged on the
broker until the channel closes. Previously dispatched work remains settleable.
Operators should investigate saturation or message size before a controlled
restart. These budgets apply to the additional lookahead, not the entire
process, and metadata accounting is an estimate rather than an allocator-level
measurement.

1. Keep one bounded, non-evicting current incident per subscription in the
   owning native actor. A read-only snapshot exposed through the consumer set,
   composite consumer, and PHP `Consumer` must remain available while paused;
   the existing drainable settlement-error queue is not that snapshot. Include
   a bounded typed cause and safe identifiers, and avoid broker response text,
   credentials, payloads, and uncontrolled log formatting. If the original
   message has no ID, the generated generation/channel/tag fallback is not a
   stable identity across redelivery and must be labeled accordingly.
2. Emit one native error-level pause transition from the owning process using
   the existing core log sink. Include the process identity and a bounded,
   escaped or opaque subscription identity so an operator can find the worker
   and configuration without exposing raw secrets. The PHP stderr sink is
   disabled unless `RABBIT_RS_LOG` is set to an enabled severity; require
   `RABBIT_RS_LOG=error` or a more verbose setting and a working log collector.
   Neither sink emission nor a collector is durable, so the snapshot remains
   separately observable from the owner process and alert delivery must be
   monitored independently.
3. `rabbit-rs:work` currently captures child stderr in Symfony Process and reads
   it only after an abnormal exit. A live paused child's stderr is therefore
   not currently an operator alert. Add a bounded live relay for the dedicated,
   sanitized pause record in both the normal polling loop and the single-child
   inline path. Handle partial and multiple lines, oversized lines, logger
   failure and child exit without creating an unbounded buffer or emitting
   arbitrary child output as a trusted structured event. Preserve existing
   crash diagnostics. For direct `queue:work` and Horizon, verify separately
   that the process manager captures stderr. No PHP callback may run on a Rust
   runtime thread.
4. Optionally surface the native snapshot through Laravel's existing consumer
   polling on the PHP thread, deduplicating by incident transition. This can
   enrich Laravel logs but is not the prompt alert: `Consumer::next` may block
   for a configured timeout and a job may run for an arbitrary period.
   A separate `rabbit-rs:status` process cannot inspect the live worker state.
5. After correcting the broker or configuration, an operator deliberately
   replaces the identified worker using its process manager. For the existing
   `rabbit-rs:work` supervisor, a clean child exit is restarted immediately;
   that behavior is useful only after the fix. A broad `queue:restart` may
   affect other workers sharing its cache. A long `block_for` can delay a
   graceful stop; confirm the old PID exited, the replacement uses the updated
   configuration, the pause alert stops, and processing resumes. Redelivery and
   duplicates are possible; never purge retained buckets to clear the alert.

Tests must cover a live paused child without exiting, fragmented and oversized
stderr, silent or failing logging, direct versus supervised workers, multiple
subscriptions in one worker, and a controlled restart after the fault is
fixed. The pause itself still requires independent boundedness, acknowledgement,
generation, and real-broker tests described below.

## Existing behavior and limits

- Native consumer settlement is asynchronous. The owning worker can read
  records through `Consumer::drainErrors()`; records contain a delivery tag,
  subscription, error kind and message. A delivery tag is scoped to a channel
  generation, so it is not a stable job identity. The bounded error buffer can
  evict records; the pool exposes `droppedSettlementErrorsTotal()`.
- Laravel's `RabbitMqQueue::pop()` drains errors from its cached consumers.
  `StaleGeneration` and `Transport` are raised as connection errors; other
  kinds are logged. Draining and teardown logging are best effort, not a durable
  incident record. A worker that never returns to `pop()` may not log promptly.
- `rabbit-rs:status` obtains process-local native pool statistics in the process
  running the command. Its optional RabbitMQ management queue counters are
  cross-process, but do not report a worker's in-memory paused delivery. They
  can lag and a zero ready count does not prove there is no pending dead letter.
- `rabbit-rs:work` supervises child `queue:work` processes. Laravel's existing
  `queue:restart` broadcasts through its cache and is observed by restartable
  workers on their next worker-loop check; it can affect other workers sharing
  that cache.
  It is a restart signal, not a targeted resume API or proof that every worker
  has stopped. Runtime configuration changes require an appropriate config
  cache refresh and worker replacement under the deployment's normal procedure.
- The supervisor restarts clean worker exits immediately. When one crashed
  worker exceeds its restart budget, it stops all child slots and exits; this
  is not an isolated pause of the affected subscription. The existing
  `WorkerSupervisorIntegrationTest` covers that shutdown behavior.

## Minimal proposed contract

When a delayed release cannot safely progress after a durable failure, retain
the original delivery unacknowledged and pause admission of new deliveries for
the affected subscription. Allow other subscriptions and already admitted
settlements to progress without an ACK that crosses an unsettled delivery.
Bound retained state and avoid application-driven reject/requeue or automatic
restart loops. Broker acknowledgement timeout, network failure, process death,
and quorum delivery limits remain outside this guarantee and can still cause
redelivery or dead-lettering; provision and monitor the destination and its
own durability accordingly.

Emit an alertable, structured pause event from the **owning worker**, not a new
short-lived Artisan process. At minimum include a bounded cause code, worker
identity, configured broker/vhost and queue/subscription identifiers, and a
stable opaque message identity. Reuse the existing SHA-256 message-identity
logging convention and restrict log access; a hash of a predictable ID is not
a confidentiality guarantee. Never emit credentials, broker URI, payload, or
arbitrary broker response text.
Include enough safe context to distinguish capacity, missing or incompatible
topology, permission/policy, invalid delay configuration and transport causes.
Emit one pause event per incident with a transition/metric indicating recovery;
do not rely solely on a drainable, evicting queue or an unbounded stream of
repeated warnings. Define behavior if logging or an exporter is unavailable.

The minimum recovery mechanism is a **controlled worker restart after operator
intervention**, not a new cross-process resume command. The supervisor or
orchestrator must be able to keep affected workers stopped until a human or a
deployment explicitly starts them again. Prevent `rabbit-rs:work` or the
external process manager from immediately restarting an intentionally stopped
worker into the same failure. An in-place cross-process resume is out of scope
until a worker-addressed control channel, authorization, stale-generation
handling and tests exist.

## Proposed runbook after implementation

1. Alert on the structured pause event or a persistent saturation signal;
   identify the worker and affected subscription using restricted logs. Use the
   configured broker/vhost and queue to inspect the effective queue arguments,
   operator and regular policies, capacity, bindings, destination availability,
   and permissions. Do not trust an absent `messages_ready` count as proof that
   a reliable delay bucket is empty. Do not purge or delete old buckets.
2. Correct the specific cause. Broker-only fixes may be applied in place;
   configuration changes must be deployed and caches refreshed before workers
   restart. Keep compatible dead-letter strategy and overflow policies in force
   throughout the lifetime of retained messages. Check broker acknowledgement
   timeouts, quorum delivery limits and dead-letter behavior before restarting.
3. Once the fault is fixed, explicitly restart the affected deployment through
   its process manager. Where `queue:restart` is appropriate, verify the cache
   is shared by the intended workers and understand its broad scope; the
   external supervisor must start replacement workers and avoid a restart storm.
   A controlled restart can redeliver unacknowledged jobs and can duplicate
   successful work. Consumers must be idempotent and duplicates identifiable.
4. Confirm the intended workers actually restarted on the corrected config,
   the pause alert clears, deliveries and acknowledgements resume, and no
   further pause events occur. Investigate remaining old bucket generations
   separately; the current `queue:clear` does not enumerate every old target.

## Required implementation and verification

- Add bounded subscription-scoped pause state and cancellation/fencing that
  preserves unsettled deliveries across concurrent close and recovery, while
  allowing independent subscriptions and eligible ACKs to progress.
- Add a safe worker-originated pause/resume event and bounded counters with an
  explicit overflow/failure policy; propagate sufficient sanitized context
  through Rust, the PHP extension and Laravel logging/monitoring. Exact API and
  serialization names are undecided and must not be advertised prematurely.
- Test permanent versus transient causes, bounded retry/backoff, no hot
  requeue, no premature ACK, multiple subscriptions and ACK holes, memory and
  error-buffer bounds, log sanitization, unavailable logging, worker restart
  and shared-cache behavior, close/recovery races and late confirmations.
- On disposable brokers, test stopped workers, acknowledgement timeouts,
  quorum delivery limits and configured DLX, operator intervention, restart,
  identity-preserving redelivery and duplicate detection. Test broker policy
  changes and management-statistic lag; do not claim guarantees across cluster
  versions or process crashes without corresponding evidence.
