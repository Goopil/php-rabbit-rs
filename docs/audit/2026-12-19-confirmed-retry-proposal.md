# Opt-in confirmed retry: integration proposal

## Scope and proposed interface

Keep `release(0)` as `basic.reject(requeue=true)` by default. Add a per-subscription
`immediate_retry` field with values `requeue` (default) and
`confirmed_republish`. The latter applies only to `release(0)`; `reject(true)`
remains an explicit broker requeue and positive-delay release keeps its existing
contract. The resulting attempt count measures successful explicit release
transitions and whatever broker counts the resolver can safely interpret; it is
not an exact acquisition count. A classic crash or connection loss can redeliver
the old copy without advancing the application counter. Duplicate copies can
have different counts. Existing max-attempts and poison policy still apply.

Expose this field in `SubscriptionConfig` and Laravel's subscription compiler,
configuration example and reference. Validate it before establishing a worker:
the subscription needs manual acknowledgements and an effective `safe` publisher
(confirms and mandatory routing); reject `early_ack`, `no_ack`, `unsafe`,
`blind` and legacy `confirms=false` with exact configuration paths. Add it to
the connection/config fingerprint so pools with different behavior cannot share
the wrong consumer. The Rust `Subscription` builder must enforce the same
preconditions, including for callers bypassing `Config::validate`. Exposing
safe-publisher capability on `PublisherHandle` is necessary: its current
`PublishOutcome::Confirmed` can also be produced by a non-confirming publisher
after a socket write. Do not infer safety from that outcome alone. The recovery
coordinator currently snapshots an optional publisher when constructing a
consumer profile; establish or safely acquire a confirmed publisher for this
mode even when the consumer is created first, without racing recovery or
blocking the consumer actor indefinitely. Define a bounded failure path.

This field name and validation policy are a concrete proposal for review, not
an implemented public API. Refusing unsafe/blind configurations changes only
the explicitly enabled mode; it does not silently upgrade the user's publisher.

## Delivery and settlement

Route the replacement to the originating subscription's exact queue on the
same vhost, using the AMQP default exchange and the queue name as routing key.
The existing `Subscription` knows its queue, but the current delayed publisher
destination uses a configured exchange and routing key and is not proof of
arrival in that queue. An immediate publish with no delay must use `mandatory`
and broker confirms, and the publisher must resolve a return ahead of the
following ACK. A broker confirm with no return for this direct target indicates
acceptance and routing at that time, subject to broker queue policies and
subsequent failures; it does not prove indefinite retention. Define queue
deletion and same-name recreation as an operational limitation and exercise
both in broker tests. Require appropriate default-exchange publish permissions.

For each release, preserve payload and the original nonempty broker message ID,
increment `x-rabbit-rs-attempts` with checked bounds and apply the existing
inclusive cap. Clear or reset broker-owned delivery counters only with a
version-tested provenance rule; simply summing broker and application counters
can prematurely settle work. The current actor synthesizes an ID from generation,
channel and delivery tag when the broker ID is absent; it is not stable across
redeliveries. In this mode reject that release visibly without acknowledging
the original, rather than claiming this generated ID is a stable identity.
Document how an operator can recover or republish such messages. Clarify the
count at the maximum before wiring it to the existing terminal poison path.

Wait for a confirmed, non-returned replacement before sending the original ACK.
The original channel and generation must still match after the asynchronous
confirmation, not just before publishing; an old token must never ACK a new
channel's reused tag. If admission, publishing, routing or confirmation fails,
do not ACK the original. Keep the token retryable or surface a settlement error
with a defined recovery path that closes/requeues the consumer channel; do not
leave an inaccessible unacked message indefinitely consuming prefetch. If a
confirmation is ambiguous or the ACK is lost, a replacement and original may
both be delivered. The identity stays the same; applications must be idempotent.
Settlements are currently fire-and-forget, with errors surfaced via the consumer
error drain, so document that enqueue success is not settlement success.

## Property-preservation blocker

Do not implement the republish path by copying the current `DeliveryTokenInner`
alone. `transport::Delivery` and the token retain payload, ID, correlation ID
and normalized headers, but drop AMQP properties including content type, delivery
mode, expiration, priority, timestamp and other basic properties. The publisher
currently constructs a narrower property set and defaults to persistent messages.
Also, `map_headers` can omit unsupported values, collapses several wire types
into integers or binary, and publishing re-encodes them differently. A generic
republish based on this representation would silently alter or lose message
metadata. This is a concrete blocker to promising property preservation.

First define a runtime-independent, lossless transport representation for all
supported AMQP basic properties and field-table types, including nested values,
without leaking Lapin outside its adapter. Preserve original absence versus
presence and field types; if any input cannot be faithfully represented or
republished, fail visibly without ACK rather than stripping it. Explicitly
define handling of broker-owned headers and expiration so a copied header does
not create a delay, invalidate a broker counter or alter TTL semantics. Validate
the AMQP boundary without exposing values in errors. Account for retained
metadata in the existing bounded-memory policy, and assess compatibility of
public transport structs and mock fixtures. This may require a separately
reviewed transport change before the mode itself.

## Testable implementation sequence

1. Add failing Rust and Laravel configuration tests for the default, explicit
   mode, malformed values, both ACK flags, effective safety modes, direct Rust
   callers and fingerprint isolation. Implement validation and plumbing.
2. Add wire-level round-trip tests with all AMQP basic properties, nested field
   tables and type distinctions, absent fields, malformed or unrepresentable
   values, and bounded metadata. Test rejection without original ACK. Preserve
   existing transport users and fixtures.
3. With paused time and the mock transport, test four explicit releases with a
   stable ID and increasing application counter, queue-specific default-exchange
   routing and mandatory flag. Gate confirmations to prove no ACK before a
   successful confirm and no ACK for return followed by ACK, NACK, timeout,
   admission failure, publisher loss or stale generation. Test max-attempts,
   missing ID, repeated and concurrent settlement, recovery, duplicate windows,
   and both `reject(true)` and delayed-release controls.
4. On isolated 4.2 and 4.3 brokers, test classic and quorum queues, exact queue
   targeting with other exchange bindings present, no binding/deleted queue,
   queue recreation, permission failure, crash/disconnect before and after
   confirmation, metadata fidelity, duplicate IDs and attempt histories. Include
   delayed TTL/plugin transitions and near-limit externally supplied headers
   before making claims about mixed retry histories. Preserve test-owned broker
   resources until their state is known.
5. Update native and Laravel references with publisher requirements, failure
   recovery, duplicates, permissions and limitations; run focused Rust and Pest
   tests and the complete repository gate. Do not claim exact crash counting or
   eventual retention merely from a publisher confirm.
