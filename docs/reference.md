# Reference

Reference documentation for the native extension: the reliability contract, troubleshooting, and installation/distribution.

**Find what you need**

- **First steps:** [native PHP getting started](getting-started.md), [using the extension](usage.md), [PHP API signatures](../crates/rabbit-rs-php/stubs/rabbit_rs.stub.php), [migrate from php-amqplib](migration-from-php-amqplib.md).
- **Delivery and recovery:** [at-least-once contract](#at-least-once-contract), [publisher confirms](#publisher-confirms), [mandatory returns](#mandatory-returns), [connection recovery](#connection-recovery), [replay buffer](#replay-buffer), [duplicates](#duplicates), [external outbox](#when-to-use-an-external-outbox).
- **Diagnose a problem:** [common errors and solutions](#common-errors-and-solutions), [TLS](#tls), [error typing](#error-typing).
- **Install or upgrade:** [prerequisites](#prerequisites), [install the extension](#step-1--install-the-native-extension), [multiple PHP versions](#multiple-php-versions), [upgrading and rollback](#upgrading-and-rollback).
- **Laravel:** [getting started](../packages/laravel-queue/docs/getting-started.md) and [driver reference](../packages/laravel-queue/docs/reference.md).

## Reliability

Rabbit RS targets at-least-once delivery for the confirmed delivery path: silent loss is unacceptable, and duplicates must remain identifiable. The limitations below include cases where that target is not established. The publisher replay buffer is process memory, and a PHP crash can drop publications the broker never received — see [What the replay buffer is not](#what-the-replay-buffer-is-not).

**Known limitations:** Failed Laravel jobs can remain unacknowledged when
failed-job storage cannot be confirmed; broker redelivery limits and
dead-letter configuration still determine their ultimate retention. See the
[Laravel failed-job guidance](../packages/laravel-queue/docs/reference.md#failed-job-persistence).
Asynchronous publication errors are stored in a bounded queue, and errors
at native pool destruction may not be observable after the object is gone.
Delayed publications have no established end-to-end at-least-once guarantee: a confirm
does not prove later routing or dead-letter transfer. Classic-queue retries
have separate limits described below. See the
[broker evidence](audit/2026-11-25-real-broker-evidence.md) for the tested
scenarios and remaining investigations.

This contract applies to `safety = safe`. Both `unsafe` (no confirms or mandatory routing) and `blind` (fire-and-forget) can lose publications silently. Select the mode per connection (`safety` key), package-wide (`RABBIT_RS_SAFETY`), or in the native extension configuration. Laravel derives publisher confirms and mandatory routing from the connection’s `safety` key; separate `confirms` and `mandatory` connection keys are not accepted. The native publisher configuration still accepts legacy fields for compatibility; prefer `publisher.safety` for new configurations. See [Safety modes](../packages/laravel-queue/docs/reference.md#safety-modes).

### At-least-once contract

The target delivery contract, subject to the known limitations above, is:

- **No silent loss** — every publish on the confirmed delivery path (`safe` mode) is either confirmed or the caller is notified of failure
- **Duplicates permitted** — in failure windows, the same message may be delivered more than once
- **Duplicates identifiable** — each publication retains its `message_id` across recovery replay and redelivery
- **Redeliveries observable** — metrics provide partial signals; identifying repeated business operations requires application-level tracking

This means your jobs **must be idempotent**. Use the `message_id` to recognize repeats of the same publication. Separate Laravel dispatches normally generate new payload UUIDs: use a durable business operation identifier, reused for retries and distinct for separate operations, to recognize logical duplicates across dispatches.

### Publisher confirms

Publisher confirms are **enabled by default** (`safety = "safe"`, the default, derives `confirms = true`). When enabled:

1. The publisher calls `confirm.select` on the channel
2. Each published message is assigned a sequence number
3. The broker sends `basic.ack` (confirmed) or `basic.nack` (rejected) with the sequence number
4. The native `Pool::publish()` may return its message ID while the publication is buffered. In `safe` mode, call `Pool::flush()` to wait for buffered confirmations or an error; asynchronous failures can also surface on a later pool operation or through `Pool::drainErrors()`. `Pool::publishBatch()` awaits the batch outcomes.

A confirm timeout (connection key `confirm_timeout`, default 30000 ms) ensures the call does not hang indefinitely. During a recovery, a publish parked in replay is retried once with a fresh deadline; a confirm timeout on a live connection stays terminal (unknown outcome → no automatic resend).

#### Lone-publish landing latency

The publish buffer's age-flush timer (`publisher.flush_interval`, default 1 ms) arms on the first buffered publication, so a lone publish is flushed to the broker even if the process never publishes, pops, or flushes again. Measured on the reference lab (RabbitMQ 4.2.9, 3-node cluster, release extension): publish-to-delivery p50 ≈ 1.9 ms, p99 ≤ 6.4 ms, max 7.3 ms across 630 lone publishes — cold, warm, and under concurrent integration-suite load, in `safe` and `blind` modes (`benchmarks/results/flush-timer-latency/`).

Measuring this yourself? Do not observe with the management API's sampled per-queue depth: on RabbitMQ 4.2.9 the `messages_ready` sample does not surface promptly (often never appears for a fresh queue, on classic and quorum queues alike). Observe the landing with a consumer arrival timestamp or the management API's live `POST /api/queues/{vhost}/{queue}/get` endpoint — sampled depth produced the phantom multi-second tails reported against v0.2.2 (issue #255).

### Mandatory returns

Mandatory routing is enabled in safe mode (`safety = "safe"`) for immediate publications and the initial publication into a TTL delay bucket. When enabled:

- The broker returns unroutable messages via `basic.return` instead of silently dropping them
- `basic.return` is processed **before** the corresponding `basic.ack` — a return takes precedence over a following ACK
- A returned publication is reported as an error; depending on timing it may surface during a later operation or an explicit `flush()`

In the Laravel connection configuration, `mandatory` is derived from `safety` and is not a separate connection key. `safe` uses confirms and mandatory routing for ordinary publishes; `unsafe` and `blind` use neither. See [Safety modes](../packages/laravel-queue/docs/reference.md#safety-modes).

#### Delayed publishes

Publications carrying the `x-delay` header (delay plugin mode) are **never mandatory** on the wire, even in safe mode: the `rabbitmq_delayed_message_exchange` plugin returns every mandatory delayed publish as unroutable (`basic.return`), so mandatory routing is suppressed for plugin-routed delayed messages. In safe mode the broker still confirms acceptance, but that confirmation does **not** establish that a destination binding will exist when the delay expires. A missing or removed binding can therefore cause the delayed message not to reach its destination. Provision and maintain the bindings described in [Topology — Delay routing](../packages/laravel-queue/docs/reference.md#delay-routing), including the bindings for custom route exchanges. TTL bucket publications carry no `x-delay` header and their initial enqueue remains mandatory in safe mode; the later dead-letter transfer and bucket lifecycle are not covered by that confirmation. Experiments have not established eventual delivery when the destination binding is temporarily absent, even with an at-least-once dead-letter policy. See the [broker evidence](audit/2026-11-25-real-broker-evidence.md).

The optional `ttl_reliable` mode requests bounded quorum buckets with
at-least-once dead-letter transfer and no queue expiry. It depends on compatible
effective broker policies, a bounded queue lifecycle and operator intervention;
it does not prove delivery to a particular destination queue. See
[Reliable TTL prerequisites and recovery](../packages/laravel-queue/docs/reference.md#reliable-ttl-prerequisites-and-recovery)
and the limited [broker follow-up](audit/2026-12-20-reliable-ttl-acceptance.md).
Direct Rust subscriptions with an assigned publisher require safe confirms,
mandatory routing and the same reliable TTL plan on both sides; invalid
combinations are rejected before consumption. Direct callers must also ensure
the publisher uses the subscription's broker and vhost: this is not verified.

### Connection recovery

Rabbit RS handles connection loss automatically. The connection states are `Disconnected`, `Connecting`, `Ready`, `Recovering`, `FailedPermanent`, and `Closed`:

```
Disconnected → Connecting → Ready → Recovering → Ready
                 |                       |
                 +→ FailedPermanent ←----+
             (permanent errors: authentication failure,
              incompatible topology)

close() → Closed (from any state)
```

#### Recovery sequence

Recovery follows a **deterministic order**:

1. **Connection** — re-establish the TCP connection and AMQP negotiation (the generation increments)
2. **Publisher channel** — open a fresh publisher channel
3. **Topology** — declare or verify exchanges, then queues, then bindings
4. **Publisher replay** — replay unconfirmed publications from the bounded buffer
5. **Consumers** — per subscription: open the consumer channel, re-apply QoS, re-register `basic.consume`

This order ensures that consumers are only re-registered after their queues and bindings exist, and that publishers resume — replay included — after the topology is restored, before consumers re-register.

With multiple brokers, each broker recovers independently through its own coordinator: one broker recovering never blocks consumption from the others. When a broker's consumer set is replaced after recovery, the composed multi-broker consumer surfaces a one-shot `ConnectionException` ("broker source replaced by recovery; re-fetch consumer") — re-fetch the consumer to resume deliveries from that broker (see [Multiple brokers and vhosts](../packages/laravel-queue/docs/reference.md#multiple-brokers-and-vhosts)).

#### Backoff

Retries use exponential backoff with jitter:

- Initial backoff: 100 ms
- Multiplier: 2x
- Maximum: 30 seconds
- Jitter: 20%

Permanent errors (authentication failures, incompatible topology) are not retried in publish contexts. Consumer workers may continue retrying according to their own policy.

### Delivery tokens and stale ACK rejection

Each delivery carries an opaque token containing:

- Connection identity
- Channel ID
- Consumer tag
- Delivery tag
- **Connection generation**

After a connection recovery, the generation increments. If the PHP code attempts to ACK a delivery from an old generation, the extension **rejects the stale ACK**. RabbitMQ redelivers the message.

This handles the race condition where:
1. A job is delivered to PHP
2. The job completes, but the ACK hasn't reached the broker
3. The connection drops
4. The connection recovers (new generation)
5. PHP attempts to ACK the old delivery
6. The extension rejects the stale ACK
7. RabbitMQ redelivers the message

The job may be executed twice. This is expected and why jobs must be idempotent.

Closing a consumer (or its pool) flushes pending and queued acknowledgements to the broker within a bounded 500 ms budget before the channels close; settlements still unacknowledged after the budget are abandoned to redelivery, preserving at-least-once. A closed consumer set never serves deliveries again: every entry point (`next()`, `tryNext()`, `nextBatch()`) refuses a closed set with the recoverable pop-time closed error instead of handing out buffered deliveries whose settlements would route to a dead actor — unserviced orphans are left to the broker's redelivery on the next generation.

### Oversized deliveries

Deliveries whose size alone exceeds `max_buffered_bytes` are settled terminally using the poison policy: `basic.reject(requeue=false)` toward the dead-letter exchange when one is configured, otherwise an explicit acknowledge with a typed settlement error. In `no_ack` mode the broker has already auto-acked the delivery at hand-off, so no wire settlement is issued for it — a wire ack or reject would hit an unknown delivery tag (`PRECONDITION_FAILED` 406), close the channel, and redeliver the same message in a churn loop; the terminal outcome is recorded as the typed settlement error only. They are never requeued and never parked indefinitely. Operators should align the broker's `max_message_size` with consumer `max_buffered_bytes` so oversized payloads are rejected at publish time; the consumer-side terminal path is the last line of defense.

In `ttl_reliable` mode, an oversized delivery encountered by the bounded source
lookahead pauses that subscription with `SourceCapacity` instead. The delivery
remains unacknowledged while the channel is open; the operator must correct the
limit or message handling and control the worker restart.

### Replay buffer

When a connection drops before a publish is confirmed, the state is ambiguous — the broker may or may not have received the message. Rabbit RS handles this by:

1. **Classifying unconfirmed publications as ambiguous** — the publish call does not resolve immediately
2. **Placing them in a bounded in-memory replay buffer** — with the same `message_id`, payload, destination, and original deadline
3. **Replaying them after recovery** — once the topology is restored and a new confirm-enabled channel is open
4. **Preserving the deadline** — if it expires while the publication is parked during recovery, it is re-armed once with a fresh deadline; a live-connection confirm timeout remains terminal

The replay buffer is **bounded** by the publisher's global buffer capacity — a shared budget for in-flight confirms and replayed publications (1024 publications and 64 MiB of buffered payload bytes by default). When the budget is exhausted, new publications receive `Backpressure` instead of being accepted.

#### What the replay buffer is not

The replay buffer is **in-memory only**. It survives connection drops but **not** a PHP process crash. If the PHP process crashes, all unconfirmed publications in the buffer are lost.

For durability beyond a process crash, use an **external outbox** pattern:

1. Write the job to a persistent store (database) within the same transaction as your business operation
2. A separate process reads from the outbox and publishes to RabbitMQ
3. Delete the outbox entry after a publisher confirm

Rabbit RS does not include an outbox in V1. The in-memory replay buffer covers the common case of transient network failures.

### Duplicates

Duplicates are expected and normal. They occur in these scenarios:

| Scenario | Cause |
|----------|-------|
| Connection drop after delivery, before ACK | Stale ACK rejected, RabbitMQ redelivers |
| Connection drop after publish, before confirm | Replay buffer republicates; broker may have received the original |
| Worker crash with in-flight jobs | RabbitMQ redelivers unacked messages |

#### Handling duplicates

1. **Make jobs idempotent** — use `message_id` or business keys to detect duplicate work
2. **Inspect `attempts()`** — `RabbitMqJob::attempts()` resolves broker and application headers, but repeated immediate requeues on classic queues may not advance the count. An application count from a delayed retry can also mask later broker redeliveries, including on quorum queues; see [Attempt counts and classic queues](../packages/laravel-queue/docs/reference.md#attempt-counts-and-classic-queues)
3. **Set `delivery_limit`** — quorum queues dead-letter messages that exceed the limit; `dead_letter` must be configured when `delivery_limit` is set
4. **Monitor duplicates** — see *Measuring duplicates* below; cross-process `messages_redelivered` is the observable duplicate signal

#### Measuring duplicates

Native pool metrics — including `duplicates_total` — are **per-process by design**: they count deliveries that the broker flagged as redeliveries and that *that* process settled. Every worker process has its own counters, and `rabbit-rs:status` creates a brand-new pool inside the artisan CLI process, so the native metrics it prints are **same-process only** and read zero in a fresh CLI process.

`php artisan rabbit-rs:status` therefore observes two distinct things:

**Native pool metrics (same-process only).** Useful inside a long-lived process; a fresh CLI process cannot report counters from existing workers:

- `reconnects_total` — number of connection recoveries (each can cause duplicates)
- `deliveries_total` — total deliveries received
- `acks_total` / `rejects_total` — settlement counts
- `duplicates_total` — deliveries the broker flagged as redeliveries, settled by this process

**Queue counters (cross-process).** Set the optional per-connection key `queue.connections.<name>.management_url` (e.g. `http://broker-host:15672`) and the status command fetches per-queue counters from the RabbitMQ management API, across every process touching the queue:

- `messages_delivered` / `messages_acked` — broker-side delivery and settlement totals
- `messages_redelivered` — an **approximate duplicate signal**: at-least-once also redelivers after a consumer crash, so a redelivery is not necessarily a duplicate. Watch for sustained growth correlated with reconnects.

An in-process Prometheus exporter is the planned evolution for per-process counters; it is deliberately not provided today.

For operating on these signals — incident playbooks, example alert rules, and a dashboard definition — see `docs/operations/` ([runbook.md](operations/runbook.md), [alerts.md](operations/alerts.md), [dashboard.json](operations/dashboard.json)).

### When to use an external outbox

Use an external outbox when:

- You need durability across PHP process crashes (not just connection drops)
- You publish within a database transaction and need the publish to be transactional with the database write
- You cannot tolerate any message loss, even in the ambiguous window

Without an outbox, the in-memory replay buffer covers transient network failures but not process crashes. For most Laravel applications, the default behavior is sufficient — PHP workers are typically supervised by Supervisor or Kubernetes and restart automatically.

### Panic policy

Rabbit RS runs as a native PHP extension: an uncaught Rust unwind crossing the FFI boundary aborts the whole PHP process. The core therefore keeps panics out of every code path reachable from a PHP operation, and routes diagnostics through the log facade (`rabbit_rs_core::log`) instead of stderr.

1. Production code must not call `unwrap()`, `expect()`, or the `panic!` family on paths reachable from a PHP operation. Prefer typed errors with actionable context.
2. A remaining `expect`/`unwrap` is accepted only as a documented, proven invariant — one that cannot fire without a prior logic bug in the same synchronous block (see the audit below).
3. Panics in `#[cfg(test)]` code are out of scope; tests may panic freely.
4. Background Tokio tasks must terminate cleanly on failure (log through the facade, then return) instead of panicking inside a spawned task.

### Log facade

- The core depends on no logging framework and never writes to stderr.
- Embedders install one process-wide sink (`rabbit_rs_core::log::install`); the first installation wins and later calls are rejected, which keeps forks and repeated initializations deterministic.
- Without an installed sink the core is silent; records emitted before the first install are dropped, so install at startup before spawning pools.
- Redaction contract: call sites only log broker names, connection generations, and transport error messages — never credentials, complete broker URIs, or private certificate material. Sinks must preserve this when forwarding.

### Panic audit (2026-09-01, issue #56)

`rg -n 'unwrap\(\)|expect\(|panic!|unreachable!|todo!|unimplemented!'` over `crates/rabbit-rs-core/src` and `crates/rabbit-rs-php/src`, restricted to production code (`#[cfg(test)]` modules excluded).

#### Fixed in this round

| Site | Problem | Resolution |
| --- | --- | --- |
| `pool/recovery_coordinator.rs` `wait_for_state` | `expect` on the state watch when the coordinator task had stopped: panic reachable from PHP-facing waits | Returns `ConnectionState::Closed` when the watch dies; `state()` also reports `Closed` for a dead watch so pool loops observe a terminal state |
| `pool/recovery_coordinator.rs` `run_coordinator` | `expect("connection actor started")` inside a spawned task | Logs through the facade (`Level::Error`) and terminates the task cleanly |
| `pool/recovery_coordinator.rs` recovery failure | `eprintln!` leaked diagnostics to stderr | Routed through the log facade (`Level::Warn`), carrying the typed `CoordinatorError` |

#### Accepted invariants (documented, no runtime conversion)

| Site | Invariant |
| --- | --- |
| `client.rs` `topology_plan()` fallback `.expect("external mode always compiles")` | `TopologyPlan::compile` on an empty `External`-mode plan validates nothing and cannot fail; the expect guards a compile-time-true property |
| `consumer/actor.rs` `drain_pending` `.expect("front checked above")` | `pop_front` runs only after `front()` returned `Some` in the same synchronous block with no mutation in between |
| `consumer/attempts.rs` `DEFAULT_MAX_ATTEMPTS_NON_ZERO` | Const-evaluated `match`; the `panic!` fires at compile time if the constant is ever zero, never at runtime |
| `topology/delay.rs` `write!(...).expect("writing to String is infallible")` | `fmt::Write for String` cannot fail |

#### PHP extension (`crates/rabbit-rs-php`)

`callbacks.rs` (callback registry), `classes/bridge.rs`, and `classes/publish_buffer.rs` call `.expect("... mutex poisoned")` on `std::sync::Mutex` locks. A poisoned mutex requires a prior panic while the lock was held; the critical sections in these types perform no panicking operations, so the poison state is unreachable in practice. These sites stay documented rather than converted: converting them would trade a proven invariant for error propagation through FFI paths that have no meaningful recovery.

### Error typing

`CoordinatorError` is a typed enum (`Topology`/`Transport`/`Publisher`/`Consumer`/`Internal`) whose variants carry the typed source error; `Display` messages keep the previously surfaced context. Callers must classify through variants, never through string matching.

Permanent failures surface their reason. A pool whose connection has failed permanently fails admin operations and consumer acquisition immediately with its published permanent-failure reason (instead of waiting out a timeout and surfacing raw transport state text such as `invalid connection state: Closed`), and a publish that fails on the publisher actor's permanent-failure path carries the same reason (`broker connection failed permanently: {reason}`) instead of a generic failure. The reason is what the typed error already carried internally — an authentication rejection, an incompatible topology, and so on — now visible at every entry point that reports the failure.

### TLS

The AMQP transport always verifies the broker certificate (rustls, `verify: peer` — the only accepted value, and the default). A custom `ca_cert` chain extends the platform trust store, and a client identity (`client_cert` + `client_key`) enables mTLS: it is supported and certified by the lab test suite, which proves a connection with a client certificate succeeds against a broker listener that rejects anonymous clients (`fail_if_no_peer_cert = true`), and that the same listener rejects connections without one.

TLS server name indication (SNI) and certificate hostname verification always use the AMQP connection host. A `server_name` override is not possible with the underlying AMQP transport (lapin 4.11) and is rejected at validation when it differs from the first configured host — a documented gap tracked for post-1.0 (#164, #166).

## Troubleshooting

### Common errors and solutions

#### Extension not loaded

**Error:**
```
The Rabbit RS Laravel driver requires ext-rabbit_rs ^0.6.0 to be loaded.
```

**Solution:**

Install the native extension:

```bash
pie install goopil/rabbit-rs-native
```

Verify it is loaded:

```bash
php -m | grep rabbit_rs
php --ri rabbit_rs
```

If the extension is installed but not loaded, check your PHP configuration:

```bash
# Find the PHP config directory
php --ini

# Check if the extension is enabled
grep rabbit_rs /path/to/php.ini
# Should show: extension=rabbit_rs
```

#### Connection failures

**Error:**
```
ConnectionException: Failed to connect to broker
```

**Diagnosis:**

1. Verify RabbitMQ is reachable:

```bash
# Check TCP connectivity
nc -zv rabbit-host 5672

# With a configured management API, use its HTTP port (normally 15672)
rabbitmqadmin --host=rabbit-host --port=15672 list vhosts
```

2. Check credentials and vhost:

```bash
# Verify vhost exists
rabbitmqctl list_vhosts | grep '/your-vhost'

# Verify user permissions
rabbitmqctl list_permissions -p /your-vhost
```

3. Check TLS configuration:

```bash
# Test TLS connection
openssl s_client -connect rabbit-host:5671 -CAfile /path/to/ca.pem
```

4. For Laravel, run `php artisan rabbit-rs:doctor`; for standalone PHP, inspect
   connection errors and callbacks in the process that owns the pool.

**Common causes:**

| Cause | Solution |
|-------|----------|
| Wrong host/port | Check `RABBIT_RS_HOSTS` env var |
| Wrong vhost | Check `RABBIT_RS_VHOST` — vhosts are case-sensitive |
| Wrong credentials | Check `RABBIT_RS_USERNAME` and `RABBIT_RS_PASSWORD` |
| TLS mismatch | Ensure `RABBIT_RS_TLS=true` when broker requires TLS |
| Firewall | Ensure port 5672 (or 5671 for TLS) is open |
| RabbitMQ not running | Start the RabbitMQ service |

#### Topology errors

**Error:**
```
PRECONDITION_FAILED - inequivalent arg 'x-queue-type' for queue 'orders'
```

**Cause:** The queue exists with different arguments than what Rabbit RS is trying to declare.

**Solutions:**

1. **Use `verify` mode** to check without modifying:

```bash
RABBIT_RS_TOPOLOGY_MODE=verify
```

2. **Use `external` mode** if an external system manages topology:

```bash
RABBIT_RS_TOPOLOGY_MODE=external
```

3. **Align your configuration** with the existing queue arguments (type, durability, delivery limit). If the queue must be recreated, first plan for its existing messages and coordinate the change with the broker operator.

**Error:**
```
NOT_FOUND - no exchange 'laravel.jobs'
```

**Cause:** In `external` or `verify` mode, the exchange does not exist.

**Solution:** Switch to `declare` mode, or create the exchange manually:

```bash
rabbitmqadmin declare exchange name=laravel.jobs type=direct durable=true
```

#### Permission errors

**Error:**
```
ACCESS_REFUSED - access to queue 'orders' refused
```

**Cause:** The configured user lacks permissions on the vhost or queue.

**Solution:**

```bash
# Grant permissions
rabbitmqctl set_permissions -p /your-vhost username ".*" ".*" ".*"
```

**Error:**
```
ACCESS_REFUSED - access to vhost '/production' refused
```

**Cause:** The user does not have access to the vhost.

**Solution:**

```bash
# Grant vhost access
rabbitmqctl set_permissions -p /production username ".*" ".*" ".*"
```

#### Recovery diagnostics

**Symptom:** The worker reconnects frequently (high `reconnects_total`).

**Diagnosis:**

Read `$pool->stats()` in the long-lived PHP process that owns the pool. Check `reconnects_total`, `backpressure_total`, and `confirmation_latency_p99`. A separate `php artisan rabbit-rs:status` process cannot read another process's native counters.

**Common causes:**

| Cause | Diagnostic | Solution |
|-------|------------|----------|
| Heartbeat timeout | Check `RABBIT_RS_HEARTBEAT` (default 30s) | Increase heartbeat or check network |
| Network instability | Check for packet loss, DNS issues | Fix network or use direct IP |
| Broker overload | Check RabbitMQ management UI | Scale RabbitMQ or reduce publish rate |
| Firewall idle timeout | Connection drops after N seconds of idle | Reduce heartbeat below the idle timeout |

**Symptom:** Messages are redelivered after recovery.

**This is expected behavior.** When a connection drops, RabbitMQ redelivers unacked messages. The worker may process the same message twice. Ensure your jobs are idempotent. See [Reliability — Duplicates](#duplicates).

#### Debug logging

For Laravel, listen to events in a service provider. Standalone PHP applications can register `Pool::onConnectionState()` and `Pool::onBackpressure()` callbacks instead:

```php
// In a service provider or EventServiceProvider
use Goopil\RabbitRs\Laravel\Events\ConnectionStateChanged;
use Goopil\RabbitRs\Laravel\Events\BackpressureDetected;
use Illuminate\Support\Facades\Log;

Event::listen(ConnectionStateChanged::class, function (ConnectionStateChanged $event) {
    Log::debug("Rabbit RS: broker {$event->broker} → {$event->state} (gen {$event->generation})");
});

Event::listen(BackpressureDetected::class, function (BackpressureDetected $event) {
    Log::warning("Rabbit RS: backpressure on {$event->broker}: {$event->inFlight}/{$event->capacity}");
});
```

#### Queue depth monitoring

Check queue depth:

```bash
# Via Rabbit RS
php artisan tinker
>>> Queue::connection('rabbit-rs')->size('orders.high')

# Via rabbitmqctl
rabbitmqctl list_queues -p /your-vhost name messages
```

#### Stale ACK rejection

**Symptom:** Log shows stale generation warnings during recovery.

**This is expected behavior.** After a connection recovery, ACKs from the old generation are rejected to prevent double-settlement. RabbitMQ redelivers the message. The job may execute twice — ensure idempotency. See [Reliability — Stale ACK rejection](#delivery-tokens-and-stale-ack-rejection).

#### Backpressure

**Symptom:** `BackpressureException` thrown during publish.

**Cause:** The publisher's bounded capacity is full (in-flight confirms + replay buffer).

**Solutions:**

1. Reduce publish rate — batch jobs, add delays
2. Scale consumers — more workers drain queues faster
3. Check broker health — high confirmation latency indicates broker saturation
4. Scale the publisher buffer — the publisher's bounded capacity (1024 publications by default) is currently **not configurable**: it is not exposed through the Laravel package config (`config/rabbit-rs.php`), and the raw native extension configuration does not accept a `buffer_capacity` key either. Until it is plumbed through, the mitigations above are the only levers.

See [Operations — Backpressure](../packages/laravel-queue/docs/reference.md#backpressure-detection-and-response).

#### Delayed messages not arriving

**Symptom:** `later()` jobs are not delivered after the delay.

**Diagnosis:**

1. Check the delay mode:

```bash
RABBIT_RS_DELAY_MODE=auto
```

2. If using `plugin` mode, verify the plugin is installed:

```bash
rabbitmq-plugins list | grep delay
# Should show: rabbitmq_delayed_message_exchange
```

The Laravel driver checks this. With a `management_url` configured, the
guard probes the management API; without one it probes the broker natively
through the `rabbit_rs` extension (a throwaway delayed-exchange declare that
only succeeds with the plugin installed). Either way, `plugin`
mode throws `DelayPluginMissingException` on a delayed publish when the probe
proves the plugin absent. Laravel's `auto` mode selects `ttl` buckets at
connection compile time if the probe is negative or inconclusive. Neither
strategy guarantees eventual delayed delivery after a successful publisher
confirmation. The raw native extension resolves `auto` directly to plugin
mode and does not perform Laravel's fallback. See the Laravel package's
[Management API usage](../packages/laravel-queue/docs/management-api.md) for
the per-feature path matrix.

3. If using `ttl` mode, check the TTL queues exist:

```bash
rabbitmqctl list_queues -p /your-vhost name messages | grep delay
```

4. Check the delay buckets — delays are rounded up to the nearest bucket:

```bash
# With buckets [1, 5, 30, 120]
# A 3-second delay → bucket 5 (delivered after ~5 seconds)
```

5. Check the publisher safety mode. `blind` mode uses delay routing but does not confirm the publication, so a failure after hand-off can lose it. For confirmed publishing, use `safe`:

```bash
RABBIT_RS_SAFETY=safe
```

#### Getting help

If you cannot resolve an issue, collect `php --ri rabbit_rs`, the PHP and RabbitMQ versions, and sanitized errors and relevant configuration. Check [existing issues](https://github.com/Goopil/php-rabbit-rs/issues), then open an issue with a minimal reproduction. Remove credentials and private certificate material before sharing diagnostics.
## Installation

Installing the Rabbit RS native extension and the Laravel queue driver.

### Prerequisites

- PHP 8.2, 8.3, 8.4, or 8.5 (NTS and ZTS on Linux; NTS only on macOS — ZTS deferred, see [Thread safety](#thread-safety))
- Linux x86_64 or ARM64 (glibc or musl), or macOS Apple Silicon
- RabbitMQ 4.2.9 or newer (reachable from your PHP process — the CI lab runs 4.2.9)
- [PIE](https://github.com/php/pie) 1.6.4+ for extension installation (the version the release pipeline validates against)
- [Composer](https://getcomposer.org) for the Laravel queue driver

> **macOS** (Apple Silicon) installs through PIE like Linux — `composer.json` declares `os-families: ["linux", "darwin"]` — and the release pipeline validates the macOS `pie install` path on an Apple Silicon runner. Homebrew remains an alternative channel (see [How pre-packaged binaries work](#how-pre-packaged-binaries-work)). Windows is not supported in V1.

#### Thread safety

ZTS binaries ship from 0.3.14 across the **full Linux grid** (glibc and musl, x86_64 and arm64 — the same matrix grpc-php-rs publishes); macOS ZTS is deliberately deferred — ZTS demand is Linux/Docker (the official FrankenPHP images), revisit on demand. PIE selects the matching binary for a ZTS PHP installation (`composer.json` declares `"support-zts": true`).

The extension keeps a process-global runtime and connection registry whose shared state is mutex/atomic-protected — the Rust core is memory-safe under concurrent PHP threads, and Zend values never cross threads. The ZTS-specific lifecycle hazard is fixed: the module's MSHUTDOWN no longer closes the process-global registry on ZTS builds (the close is gated on non-ZTS), so a worker-thread teardown — a FrankenPHP worker recycle — never kills the shared runtime under surviving threads ([thread-safety audit](zts-thread-safety-audit.md)). Shared pools give competing-consumer semantics: deliveries are split between PHP threads, a one-shot re-fetch signal can be consumed by whichever thread calls `next()` next, and one request closing a `Consumer` closes the shared composite for every request on that fingerprint.

Certification: the nightly FrankenPHP harness runs three workers recycling under sustained publish load (`scripts/test-octane-runtime.sh`) with an in-image ZTS build, green both before and after the MSHUTDOWN fix (runs 40231010571 and 40231733197). The fix is kept as static-analysis hardening — the teardown panic it guards against was not reproducible through the graceful recycle path.

### Step 1 — Install the native extension

```bash
pie install goopil/rabbit-rs-native
```

PIE selects the correct pre-compiled binary for your environment:

- PHP version (8.2, 8.3, 8.4, or 8.5)
- Architecture (x86_64 or arm64)
- Operating system (linux or darwin)
- libc (glibc or musl on Linux, bsdlibc on macOS)
- Thread safety (NTS and ZTS on Linux; NTS only on macOS)

It copies the shared object (`rabbit_rs.so`) to your PHP extension directory and enables it in the active PHP configuration.

#### Verify installation

```bash
php --ri rabbit_rs
```

Expected output:

```
rabbit_rs

Version => <installed version>
...
```

#### Dockerfile usage

Use PIE in a multi-stage Dockerfile. No dedicated Rabbit RS image is needed:

```dockerfile
FROM php:8.4-cli AS base

# Install PIE
RUN curl -L https://github.com/php/pie/releases/latest/download/pie.phar -o /usr/local/bin/pie \
    && chmod +x /usr/local/bin/pie

# Install the extension
RUN pie install goopil/rabbit-rs-native

# Verify
RUN php --ri rabbit_rs

# Install Composer and the Laravel queue driver
COPY --from=composer:latest /usr/bin/composer /usr/bin/composer
RUN composer require goopil/rabbit-rs-laravel

# ... your application
```

For a complete Dockerfile example, see [examples/laravel/Dockerfile](../examples/laravel/Dockerfile).

#### macOS: Homebrew and manual install

Apple Silicon (ARM64) users have two alternatives to PIE:

**Homebrew:**

```bash
brew tap goopil/rabbit-rs
brew install rabbit-rs
```

The tap installs `php@8.5` and configures that PHP version. Use PIE or the
manual binary for PHP 8.2, 8.3, or 8.4; the unversioned Homebrew `php` formula
may select a newer PHP version without a compatible Rabbit RS binary.

**Manual binary install** — download the pre-compiled binary from [GitHub Releases](https://github.com/Goopil/php-rabbit-rs/releases) and load it by hand:

```bash
# Download the matching asset for your PHP version
unzip php_rabbit_rs-*_php8.4-arm64-darwin-bsdlibc-nts.zip
cp rabbit_rs.so $(php-config --extension-dir)/rabbit_rs.so
echo "extension=rabbit_rs" > $(php-config --ini-dir)/ext-rabbit_rs.ini
php -m | grep rabbit_rs
```

Intel Macs (x86_64) are not distributed as pre-compiled binaries — build from source instead (see [Local compilation with Cargo](#local-compilation-with-cargo)).

### Step 2 — Install the Laravel queue driver

```bash
composer require goopil/rabbit-rs-laravel
```

Composer installs the PHP package. It does **not** install or modify system PHP binaries — that is PIE's job — and it does not verify the extension either: `ext-rabbit_rs` is a Composer *suggestion* (`^0.6.0`), so `composer install` succeeds without it, and a connection resolved without the extension (or with a version outside the constraint) fails at connection resolution with a typed error naming the install command (see [Why Composer doesn't modify system PHP](#why-composer-doesnt-modify-system-php)).

The package auto-discovers the service provider in Laravel 12 and 13. If you disabled auto-discovery, register it manually:

```php
// config/app.php
'providers' => [
    // ...
    Goopil\RabbitRs\Laravel\RabbitMqServiceProvider::class,
],
```

### Step 3 — Publish the configuration (optional)

```bash
php artisan vendor:publish --tag="rabbit-rs-config"
```

This creates `config/rabbit-rs.php` with cross-cutting defaults. The package loads its defaults without publishing; configure your queue connection separately in `config/queue.php`. See [Configuration](../packages/laravel-queue/docs/reference.md#configuration) for the full reference.

### Step 4 — Verify the installation

```bash
php artisan rabbit-rs:status
```

This displays a snapshot for the status command’s own PHP process, not the native counters of existing workers. Optional management API counters reflect broker-side queue activity. For machine-readable output:

```bash
php artisan rabbit-rs:status --format=json
```

### Local compilation with Cargo

For contributors or environments without PIE:

```bash
# Clone the repository
git clone https://github.com/Goopil/php-rabbit-rs.git
cd php-rabbit-rs

# Build the extension in release mode
cargo build --release -p rabbit-rs-php

# Install into the current PHP
./scripts/install.sh --release
```

The `install.sh` script wraps `cargo php install` with the correct manifest path (the workspace root `Cargo.toml` is workspace-only, so `cargo-php` needs the package manifest at `crates/rabbit-rs-php/Cargo.toml`).

#### Requirements for local compilation

- Rust 1.99.1 (pinned in `rust-toolchain.toml`)
- `cargo-php` (install with `cargo install cargo-php`)
- PHP 8.2, 8.3, 8.4, or 8.5 with development headers
- `libssl-dev` (or `openssl-devel` / `openssl-dev` depending on your distro)

### Why Composer doesn't modify system PHP

The native extension is a binary shared object (`rabbit_rs.so`) that must be compiled for your specific PHP version, architecture, libc, and thread-safety mode. Composer is a PHP dependency manager — it handles PHP source packages, not system binaries.

The separation is:

| Tool | Responsibility |
|------|---------------|
| PIE | Downloads and installs the correct pre-compiled `.so` binary |
| Composer | Installs the Laravel queue driver (PHP source); `ext-rabbit_rs` stays a suggestion — connections fail at connection resolution until the extension is loaded |

The Laravel driver's `composer.json` declares `ext-rabbit_rs` as a *suggestion* (`^0.6.0`), not a requirement: `composer install` succeeds without the extension. The constraint is enforced at connection resolution — the driver fails with a typed error when the extension is missing or its version falls outside the constraint. Composer never installs the binary — that is PIE's role.

### Multiple PHP versions

If you have multiple PHP installations, PIE and `cargo-php` target the PHP found in your `PATH`. To target a specific PHP, run them with that PHP's interpreter and ensure its `php-config`/`phpize` come first in the `PATH`:

```bash
# With PIE (uses the php-config/phpize in PATH)
/path/to/php/bin/php /usr/local/bin/pie install goopil/rabbit-rs-native

# With cargo-php (php-config of the target PHP first in PATH)
PATH="/path/to/php/bin:$PATH" ./scripts/install.sh --release
```

### Upgrading and rollback

PIE installs are versioned replacements: installing a different version swaps the `rabbit_rs.so` binary and updates the active PHP configuration in place. Upgrades and rollbacks use the same `pie install` command with an explicit release tag.

To upgrade or roll back, replace `<release-tag>` with the desired published tag:

```bash
pie install "goopil/rabbit-rs-native:<release-tag>"
```

When using Laravel, choose a tag compatible with the installed driver's extension constraint.

Check which version is active before and after:

```bash
php --ri rabbit_rs
```

Keep the Laravel queue driver in sync: `goopil/rabbit-rs-laravel` tracks a specific `ext-rabbit_rs` constraint (`^0.6.0`). Upgrade the extension before the driver and roll back the driver before the extension, checking compatibility at each step. Composer cannot check the loaded extension because the constraint lives in `suggest`; the driver checks it at connection resolution. A new driver rejects an extension older than its minimum, but an older driver may accept a newer extension within its caret range, so a passing check is not proof that every mixed-version combination has been tested.

Every release exercises these paths in CI before it is finalized: the release pipeline installs the previous published release, upgrades it to the new release, and rolls back again (see [End-to-end PIE validation](#end-to-end-pie-validation)).

### Distribution model

Rabbit RS distributes two packages in synchronized releases:

- **`goopil/rabbit-rs-native`** — the native PHP extension, installed via [PIE](https://github.com/php/pie)
- **`goopil/rabbit-rs-laravel`** — the Laravel queue driver, installed via [Composer](https://getcomposer.org)

Both packages share the same version number: a release `1.2.0` produces `goopil/rabbit-rs-native 1.2.0` and `goopil/rabbit-rs-laravel 1.2.0`. The Laravel package suggests `ext-rabbit_rs ^0.6.0` — the constraint tracks the extension version until 1.0 and is enforced by a typed error at connection resolution (see [Why Composer doesn't modify system PHP](#why-composer-doesnt-modify-system-php)).

#### PIE build matrix

The CI produces **45 pre-compiled release artifacts** per release — 40 Linux cells (PHP 8.2–8.6 × x86_64/arm64 × glibc/musl × NTS/ZTS — the same Linux grid grpc-php-rs ships) plus 5 macOS arm64 cells (8.2–8.6, NTS) — covering every supported combination. macOS ZTS is deliberately deferred (see [Thread safety](#thread-safety)). The 8.6 NTS cells pin the dedicated `php:8.6-nts*` base images: for 8.6, the default `cli`/`fpm`/`apache` tags alias the ZTS build (docker-library/php #1722), and the build smoke's thread-safety assertion catches a wrong-tag pin.

The authoritative matrix is the build matrix in [`.github/workflows/release.yml`](../.github/workflows/release.yml). `release/pie-matrix.json` and `scripts/validate-distribution.sh` were updated alongside it and track the same 45-entry shape — the script fails on any drift between the distribution metadata, the release workflow, and this document.

#### Functional coverage of the matrix

Every cell above is compiled, load-smoked, checksum-verified, and attested by the release pipeline — but "loads" is not "works against a broker". Real-broker coverage (publish + confirms, consume + ack, one Toxiproxy outage/recovery scenario via [`scripts/amqp-smoke.sh`](../scripts/amqp-smoke.sh), issue #227) is narrower and proven per tier:

| PHP | Architecture | libc | Functional proof |
|-----|-------------|------|------------------|
| 8.4 | x86_64 | glibc | Release `verify-pie-install` cell (PIE install + AMQP smoke on a native runner) |
| 8.4 | x86_64 | musl | Nightly [functional matrix](../.github/workflows/functional-matrix.yml) docker cell and the release PIE install smoke |
| 8.4 | arm64 | glibc | Nightly functional matrix docker cell and the release PIE install smoke |
| 8.4 | arm64 | musl | Nightly functional matrix docker cell and the release PIE install smoke |
| 8.5 | x86_64 | glibc | Release `verify-pie-install` cell (PIE install + AMQP smoke on a native runner) |
| 8.5 | x86_64 | musl | Build-only (shares the musl runtime path proven by the 8.4 musl smoke) |
| 8.5 | arm64 | glibc | Build-only (shares the glibc runtime path proven by the 8.5 glibc x86_64 cell) |
| 8.5 | arm64 | musl | Build-only (shares the musl runtime path proven by the 8.4 musl smoke) |
| 8.6 | x86_64 | glibc | Release `verify-pie-install` cell (PIE install + AMQP smoke on a native runner) and the functional matrix's PHP 8.6 full-integration job (Rust + Laravel integration suites) |
| 8.6 | x86_64 | musl | Build-only (shares the musl runtime path proven by the 8.4 musl smoke) |
| 8.6 | arm64 | glibc | Build-only (shares the glibc runtime path proven by the 8.6 glibc x86_64 cell) |
| 8.6 | arm64 | musl | Build-only (shares the musl runtime path proven by the 8.4 musl smoke) |
| 8.4 | arm64 | darwin | Nightly functional matrix `macos-arm64` cell (dispatch/manual only): load + publish/confirm + consume/ack against a local Homebrew rabbitmq — no recovery scenario (no Toxiproxy on macOS runners) |
| 8.5 | arm64 | darwin | Build-only (shares the 8.4 macOS ARM64 functional cell) |
| 8.6 | arm64 | darwin | Build-only (shares the 8.4 macOS ARM64 functional cell) |

"Build-only" means the release pipeline compiles the artifact for that cell and proves it loads with the target PHP, but no AMQP traffic is exercised there; the runtime path it shares with a functional sibling is the only broker-level evidence. The functional bar itself is deliberately small — extension load, 5 messages published and confirmed, consumed and acked with the queue drained, and one outage/recovery scenario (publish 2 into a disabled Toxiproxy proxy, require both to buffer and confirm after the network heals) — so a release asset that cannot deliver against a real broker fails somewhere in CI, not in production.

The ZTS Linux cells follow the same bar: every ZTS cell is load-smoked against its pinned `php:N-zts` image at build time with an explicit thread-safety assertion, and the glibc x86_64 ZTS path (PHP 8.4, 8.5, and 8.6) additionally runs the release PIE install + AMQP smoke; the remaining ZTS cells share those runtime paths.

#### How pre-packaged binaries work

Each artifact is a ZIP archive containing a single `rabbit_rs.so` compiled for the exact combination of PHP version, architecture, operating system, libc, and thread-safety mode. The naming convention follows PIE's expected format, which includes the `v` prefix from the git tag:

```
php_rabbit_rs-v{version}_php{php}-{arch}-{os}-{libc}-{ts}.zip
```

For example:

```
php_rabbit_rs-v1.2.0_php8.5-x86_64-linux-glibc-nts.zip
php_rabbit_rs-v1.2.0_php8.4-x86_64-linux-glibc-zts.zip
php_rabbit_rs-v1.2.0_php8.5-arm64-darwin-bsdlibc-nts.zip
```

Every artifact carries an **explicit** thread-safety suffix (`-nts` or `-zts`). PIE (1.6.4+, the version the release pipeline validates) resolves NTS assets matched either with or without the `-nts` suffix (and requires `-zts` for ZTS builds); the explicit suffix is the repository convention so that asset names are unambiguous and self-describing. On macOS, PIE derives the `bsdlibc` libc token from its `LibcFlavour` detection (`otool`, shipped with Xcode Command Line Tools, resolves to `bsdlibc`). The authoritative build matrix lives in `.github/workflows/release.yml` (`-${{ matrix.ts }}` appended to every asset name) via the `.github/actions/package-release-asset` composite action; `release/pie-matrix.json` and `scripts/validate-distribution.sh` check that the distribution metadata matches it.

macOS artifacts (`arm64-darwin-bsdlibc-nts`) are part of the PIE matrix — `composer.json` declares `os-families: ["linux", "darwin"]`; macOS ZTS is deliberately deferred (see [Thread safety](#thread-safety)). The release pipeline compiles and smoke-loads the macOS builds, and the Homebrew formula (alternative install channel) consumes the same assets, so there is a single name per binary; the formula is audited and install-tested on a macOS ARM64 runner by [`homebrew-formula-test.yml`](../.github/workflows/homebrew-formula-test.yml) (formula-affecting pull requests and manual dispatch). The release pipeline itself does not reinstall through Homebrew on macOS — if that install path regresses, the formula test workflow fails on its next run rather than blocking the release.

#### End-to-end PIE validation

Once the release is published, the release pipeline blocks on two verification stages against the published release:

- **`verify-pie-install`** runs a real `pie install` on the install paths: Linux glibc x86_64 (PHP 8.2–8.6) on native runners, Linux glibc arm64, musl x86_64, and musl arm64 (PHP 8.4) plus the ZTS glibc x86_64 path (PHP 8.4, 8.5, and 8.6) inside the same digest-pinned, multi-arch PHP images the build job uses, and macOS arm64 (PHP 8.4) on an Apple Silicon runner. Each job asserts that `rabbit_rs` loads and that `phpversion('rabbit_rs')` equals the release version.
- **`verify-pie-upgrade-rollback`** installs the previous published release, upgrades it to the new release, then rolls back to the previous one, asserting the installed extension version at each step. A missing previous release fails the job loudly instead of silently skipping the gate.

The Homebrew formula update and the Laravel package split run only after both stages succeed, so a release that PIE cannot install, upgrade, or roll back never reaches those channels.

Each release archive is accompanied by:

- A **SHA-256** checksum file (`.sha256`)
- A **CycloneDX SBOM** in JSON format (`.sbom.json`), generated from the `rabbit-rs-php` crate via `cargo-cyclonedx` 0.5.9
- A **GitHub build provenance attestation** (SLSA v1), signed with Sigstore using the workflow's OIDC identity
- A **GitHub SBOM attestation** binding the SBOM to the ZIP artifact

Attestations are stored in the GitHub attestations API and verified with:

    gh attestation verify <asset.zip> --repo Goopil/php-rabbit-rs \
        --predicate-type https://slsa.dev/provenance/v1

Each release therefore contains **135 assets**: 45 ZIPs, 45 SHA256 files, and 45 SBOM files, plus 90 attestations (provenance + SBOM) stored in the attestations API (not listed as release assets).

#### Build characteristics

- **Static linking** — Rust dependencies and TLS libraries are linked statically into the `.so` whenever possible; the only expected system dependency is **libc** (glibc or musl). No Rust, OpenSSL, or other runtime library is needed on production systems.
- **Minimum glibc 2.31** — covers Debian 11 and later, Ubuntu 20.04 and later, CentOS 9 Stream and later. Alpine is not affected (uses musl). On an older glibc, use the musl build or compile from source.
- **No debug builds** — every release artifact is a release-optimized build, ensuring consistent performance and avoiding debug-assertion overhead.

#### Release synchronization

Releases follow a strict order to ensure version coherence:

1. **CI builds all 45 PIE artifacts** — each tested with the target PHP, checksum verified
2. **Laravel package is split** — the monorepo's `packages/laravel-queue/` is split into the `Goopil/php-rabbit-rs-laravel` mirror repository via `scripts/split-laravel-package.sh`
3. **Native extension is tagged on Packagist** — `goopil/rabbit-rs-native` appears as a PIE package
4. **Laravel package is tagged on Packagist** — `goopil/rabbit-rs-laravel` appears as a Composer package
5. **GitHub release is published** — only after all binaries are produced, the Laravel tag is pushed, and both Packagist metadata entries are verified

The validation script [`scripts/validate-distribution.sh`](../scripts/validate-distribution.sh) checks: root package name and type (`goopil/rabbit-rs-native`, `php-ext`), extension name, download method, thread-safety flags, dual Linux/darwin OS family, Laravel package name and namespace, version coherence between Cargo and both packages, the PIE matrix entries with unique suffixes, the minimum glibc version, the PIE asset naming convention across the packaging script, the release workflow and this document, and — when archives are present — the per-cell ZIP + SHA-256 + SBOM inventory with verified checksums and CycloneDX SBOMs. The script tracks the current 45-entry matrix and fails on any drift from it.

#### Not V1 distribution channels

| Channel | Status | Alternative |
|---------|--------|-------------|
| PECL | Not supported | Use `pie install goopil/rabbit-rs-native` |
| Debian packages (apt) | Not maintained | Use PIE in your Dockerfile |
| RPM packages (dnf/yum) | Not maintained | Use PIE in your Dockerfile |
| APK packages (Alpine) | Not maintained | Use PIE (musl binary works on Alpine) |
| Composer plugins installing binaries | Not used | PIE handles binaries, Composer handles PHP source |
| Full PHP images bundling the extension | Not provided | Install PIE in your own Dockerfile |

This is a deliberate design decision: PIE is the PHP ecosystem's official extension installer and handles the binary dimension correctly (version matching, architecture selection, activation). Keeping binary distribution in PIE and source distribution in Composer maintains a clean separation of concerns.

### Next steps

- [Using the PHP extension](usage.md)
- [PHP API signatures](../crates/rabbit-rs-php/stubs/rabbit_rs.stub.php)
- [Reliability](#reliability)
- [Laravel configuration](../packages/laravel-queue/docs/reference.md#configuration)

