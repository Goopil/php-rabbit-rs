# Reliable TTL broker acceptance — 2026-12-20

## Consumer follow-up — 2026-12-24

On a separate disposable RabbitMQ 4.2.9 broker with loopback-only ports,
`ttl_broker_liveness.rs` tested the later consumer prototype. With prefetch 1
and one unacknowledged delivery, deletion of the uniquely named test queue
cancelled the broker consumer, but the next receive timed out instead of
reporting the cancellation. At that point the regression failed and blocked release.
This test deliberately deletes its own queue and message to induce the event;
it is ignored by default and must only run against a disposable broker.

On 2026-12-30 the same isolated broker scenario passed after introducing a
bounded source lookahead. On 2026-12-31 it passed again with cancellation
reported as a local `SourceUnavailable` pause instead of an exception; this
requires an operator-controlled worker replacement and does not demonstrate
automatic resubscription. The separate controlled-close retention test also
passed and confirmed a second subscription can process and acknowledge work
while the first remains paused.

An additional local end-to-end experiment used the compiled PHP extension and
`rabbit-rs:work` supervisor with the same isolated broker. A release beyond the
configured bucket produced a pause snapshot and an alert relayed while the
worker remained alive. After a controlled consumer close, a separate PHP
process received the original with its ID and payload, released it using a
valid delay, received the delayed message and acknowledged it. The local harness
is retained at `/private/tmp/rabbit-ttl-supervisor-pause-20261230.php`, with its
two worker scripts alongside it. It simulates intervention and replacement;
it does not prove an external process manager can prevent automatic restart
after a crash. These observations cover one broker and one run; they do not
establish the complete recovery or adaptive-prefetch contract.

A separate test caused a permanent delayed-release failure through a missing
publisher. It observed a pause and no ready message while the original was
unacknowledged. After a controlled consumer close, the message was available
again with the same payload and ID. The test passed once; it does not prove the
supervisor alert, actual delayed-bucket publication, crash recovery, or other
broker versions. Both tests removed their own uniquely named queues.

The following earlier publisher experiment exercises a separate local,
uncommitted snapshot. It is not validation of the later consumer retry
candidate or a general guarantee of delayed delivery.

- Broker: one disposable RabbitMQ 4.2.9 management container, isolated vhost,
  no operator or regular policies observed at the test's policy checks.
- Test: `crates/rabbit-rs-php/tests/Experiments/reliable-ttl.php`.
- Results: the disallowed destination was rejected before publication; the
  quorum bucket arguments matched the test contract; a broker capacity NACK
  was surfaced; two confirmed message IDs and payloads survived the old
  expiration threshold and a broker restart, then arrived after the missing
  destination binding was restored. No duplicates were observed in this run.
- The script completed successfully with `2 confirmed identities received`.
  The broker log is retained locally in
  `/private/tmp/rabbit-reliable-ttl-fbc34dfe-20261220.log`.

The first run stopped after an early management count was zero; a later
inspection with both `rabbitmqctl` and the management API showed one retained
message. The second run passed the retention and capacity checks but stopped
after restart because Docker reassigned its ephemeral host ports; later
inspection showed two messages retained in the source queue. The third run
re-discovered the loopback ports and re-verified the container identity and
management node after restart before continuing.

The three test-owned containers and their volumes remain intact. These
publisher observations do not cover cluster failover, the byte limit, changes
to policy between checks, alternate RabbitMQ versions, process crashes, or
the new consumer retry code. Production operators must maintain compatible effective
policies and plan retention and cleanup of old queue generations.
