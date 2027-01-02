# Confirmed immediate retry

**Status:** Investigation; no behavior change. Based on main `3aa04e4` after reliable TTL PR #450.

## Goal and compatibility

Keep immediate `release(0)` as broker requeue by default. Investigate an opt-in
per-subscription mode that republishes to the originating queue and counts
successful explicit releases. It cannot count every crash or connection-loss
redelivery. An ambiguous confirm or lost original ACK can produce duplicates;
the replacement and original must retain the same producer-supplied message ID.
`reject(true)` and positive-delay releases keep their existing behavior.

## Preconditions and blockers

- The consumer must use manual acknowledgements and a publisher known to use
  mandatory routing and real publisher confirms. Do not infer this from a
  `Confirmed` outcome produced by a non-confirming publisher.
- Publish on the same vhost to the default exchange with the originating queue
  name as routing key. An arbitrary exchange confirm does not establish that
  this queue received a replacement. Queue deletion and recreation, broker
  policy and permissions remain operational constraints.
- Do not ACK the original until the replacement is confirmed and not returned;
  fence settlement by the original connection generation and channel. Preserve
  an actionable recovery path on failed admission, NACK, return, timeout,
  missing publisher or missing producer ID. A synthesized delivery-tag ID is
  not stable across redelivery.
- The current transport delivery retains only payload, normalized headers,
  message ID and correlation ID. It discards other basic properties. In
  `transport/lapin.rs`, `map_header_value` normalizes numeric and binary types,
  and `map_headers` drops values it cannot represent. The publish path therefore
  cannot faithfully recreate an arbitrary incoming message. Do not enable
  confirmed republish until metadata can be retained and reproduced or the
  unsupported message is rejected visibly without ACK.
- Retained metadata must remain bounded, including nested headers and the
  reliable TTL lookahead in `consumer/set.rs`. The existing TTL pause, bounded
  retry, generation and shutdown logic is relevant but is currently restricted
  to positive-delay releases; do not assume it covers immediate releases.
- Treat broker-owned headers and expiration separately: an unchanged copy can
  misrepresent broker history or alter expiration. Establish their behavior and
  the attempt-count provenance before claiming fidelity or combining counts.

## Compatibility investigation

`transport::Delivery`, `PublishRequest` and `PublishProperties` have public
fields and are constructed with struct literals by existing callers. Adding a
required field to them would break Rust source compatibility. The consumer
also has separate ordinary and reliable source pumps; the latter budgets
lookahead metadata independently of payload bytes. Any opt-in metadata path
must cover both pumps and every resubscription after an adaptive resize.

One candidate is an additional delivery-stream operation returning the existing
delivery together with optional replay metadata, with a default implementation
that reports metadata unavailable. Existing transport implementations retain
their current interface and an opt-in release without metadata must retain the
original and expose an actionable incident. A separate publish operation could
carry replay metadata without extending existing public request literals. This
is a design candidate, not yet a proven implementation: it still needs a
bounded representation, cancellation/recovery behavior, transport parity and
tests demonstrating no overhead or behavior change for the default mode.

For a smaller first version, a transport may accept only metadata that it can
round-trip faithfully. Rejection must happen visibly without ACK, including
unknown basic properties, lossy header types and expiration semantics. Typical
Laravel messages include `content_type`, so an implementation that rejects
every message carrying that property would not satisfy the intended use case.

## Implementation and verification

1. Add focused tests for wire metadata fidelity and unsupported values before
   changing transport representations. Cover basic properties, absent fields,
   nested header types and bounded memory. Preserve public transport and PHP
   behavior for existing callers.
2. Define configuration and publisher-capability validation for this opt-in
   mode in Rust and Laravel, including direct Rust subscriptions, pool
   fingerprints, unsafe modes, no-ack and early-ack. Keep the default unchanged.
3. Test direct queue routing, preserved message identity and increasing counts;
   prove no original ACK before a non-returned confirm. Exercise failures,
   generation changes, duplicate windows, capped attempts, actor shutdown and
   operator recovery. Reuse existing bounded settlement machinery only where
   its conditions and invariants apply.
4. Run broker scenarios for classic and quorum queues on supported RabbitMQ
   versions, including queue deletion/recreation, missing permissions,
   confirmation ambiguity, disconnects, metadata and mixed delayed histories.
   Update the native and Laravel contracts and run the full quality gate.

Prior characterization on RabbitMQ 4.2.9 observed classic attempts
`1, 2, 2, 2, 2` across immediate requeues; an existing application header could
also mask quorum redeliveries. This is evidence of the limitation, not proof of
the proposed solution. No broker-version matrix or full feature test has run.
