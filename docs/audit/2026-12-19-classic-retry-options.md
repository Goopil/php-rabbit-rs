# Classic retry counting: decision options

## Observed behavior

On RabbitMQ 4.2.9, five classic-queue deliveries with four immediate
`release(0)` calls reported attempts `1, 2, 2, 2, 2`. With an application
attempt header of 5 they reported `5, 5, 5, 5, 5`. The same experiment on a
quorum queue reported `1, 2, 3, 4, 5` without the application header, but
`5, 5, 5, 5, 5` with it. See
[the broker evidence](2026-12-12-retry-attempts-evidence.md) for scope and the
delayed-retry experiment. These results do not establish 4.3 behavior.

Immediate release uses `basic.reject(requeue=true)`. A classic redelivery can
have identical headers and redelivery flag on every retry, so a stateless
resolver cannot determine the number of prior deliveries. Its current maximum
of the broker and application counts also masks broker redeliveries following a
delayed republish. A local counter would not survive worker or host changes,
and adding these counts without provenance can overcount and prematurely
settle a message terminally.

## Product choices

1. **Keep the current contract.** Preserve immediate requeue and its routing,
   permissions and ordering characteristics. Continue documenting that classic
   immediate retries can run indefinitely despite Laravel or native attempt
   limits, and that an application header can mask broker redeliveries. A
   quorum queue with a broker delivery limit and a configured dead-letter
   destination provides a separate per-queue broker limit, not a total across
   republish operations. This option does not correct the counting issue.
2. **Offer an explicit confirmed-republish mode for application releases.**
   Publish a replacement carrying the incremented application count and the
   same message identity; acknowledge the original only after a confirmed and
   appropriately routed replacement. This can advance the count for successful
   explicit releases, but cannot count all crash or connection-loss
   redeliveries of the original classic message. Confirmation followed by lost
   acknowledgement can leave both copies; their identities and potentially
   different counts must remain visible. A timeout or ambiguous confirmation
   must retain the original and can also produce a duplicate. This changes
   routing, ordering, publisher availability, permissions and potentially
   latency. The target must identify the originating queue rather than merely
   an exchange that could route to a different queue or multiple queues;
   mandatory routing and confirms are necessary but a generic exchange confirm
   alone does not prove delivery to that particular queue. Define behavior for
   custom subscriptions, missing publishers, unsafe/blind publisher modes,
   unroutable messages, `reject(true)`, early/no-ack and a missing original
   message ID before implementation. Delivery tokens currently retain payload,
   ID, correlation ID and headers; preservation of other AMQP properties must
   be assessed before making republish a general replacement for requeue.
3. **Reject configurations that require reliable classic attempt limits.**
   Make the requirement explicit and reject incompatible classic consumers
   rather than silently promising a limit. This changes compatibility and
   requires a precise definition of the configurations rejected, including
   existing queues whose effective type may not be known from local config.
   Rejecting classic queues alone does not solve counts masked after delayed
   republishes on quorum queues. Existing installations need a migration path.
4. **Use durable external accounting.** A shared persistent store and stable
   unique identity could track a chosen application-level attempt definition
   across workers. This adds an operational dependency and requires explicit
   atomicity, failure, identity-collision, expiry and duplicate semantics. It
   does not automatically provide an exact count of every broker acquisition
   across a crash between the broker delivery and the store update.

The selected direction preserves the current default and investigates option 2
as an opt-in. See [the integration proposal](2026-12-19-confirmed-retry-proposal.md).
Neither a republish count nor a quorum delivery limit should be described as an
exact total across arbitrary worker crashes, dead-letter histories and delayed
retries without further evidence.

## Acceptance work after a decision

Exercise classic and quorum queues on supported 4.2 and 4.3 brokers, with
immediate and delayed releases, fresh and externally supplied headers, TTL and
plugin transfers where supported, and dead-letter transitions. Capture headers
and identity at each delivery. Include near-limit cases, consumer disconnects,
broker restart, confirmation failure and ambiguity, and a successful confirm
followed by lost original acknowledgement. Verify no original ACK before the
replacement is confirmed and routed under the chosen contract, preserved
properties, duplicate behavior, terminal poison handling and compatibility of
existing configurations. The current broker evidence is characterization, not
validation of a proposed implementation.
