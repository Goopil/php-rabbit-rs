# Retry attempt-count characterization

## Environment and scope

- Date: 2026-12-12. Base revision: `dc72b2c3378747e75849b829323129b53cd6e1ec`, with the tests and documentation in the current uncommitted worktree.
- Isolated Compose project `rabbitrs-audit-7f3e`; RabbitMQ **4.2.9**, PHP 8.5.6 NTS, Laravel 13.35.0. The extension was built from this worktree with `extension-tests`. Composer dependencies were copied from the primary checkout and the autoloader was regenerated locally.
- The opt-in experiments verify the Docker context, container ID, Compose labels, ports and management node through `AuditLab.php`. They do not reset the broker, proxies, permissions, policies or foreign resources.
- These runs characterize the current implementation on this broker version; they do not establish behavior on RabbitMQ 4.3, under a broker restart, or for arbitrary externally injected headers and DLX histories.

## Immediate releases

From this worktree, after verifying the isolated lab and building the extension:

```sh
PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 rtk ./scripts/test-laravel.sh --with-extension tests/Experiments/RetryAttemptsBrokerTest.php --filter='immediate retry attempts'
```

Four scenarios passed with 72 assertions. Each published one unique ID to a uniquely named queue, received it five times, performed four immediate releases, verified the same ID and payload on every delivery, and acknowledged the final delivery. The queues were deleted only after their owning pool closed and broker identity was rechecked.

| Queue | Application header at publication | Observed `attempts()` |
|---|---:|---|
| classic | absent | 1, 2, 2, 2, 2 |
| classic | 5 | 5, 5, 5, 5, 5 |
| quorum | absent | 1, 2, 3, 4, 5 |
| quorum | 5 | 5, 5, 5, 5, 5 |

The header was deliberately injected by the test publisher in these four runs; they establish masking and the immediate-release behavior, not the origin of a header after a delayed release.

## Actual TTL transfer followed by immediate release

```sh
PAYLOAD_AUDIT_CONTAINER=rabbitrs-audit-7f3e-rabbitmq-1-1 rtk ./scripts/test-laravel.sh --with-extension tests/Experiments/RetryAttemptsBrokerTest.php --filter='actual ttl dead-letter'
```

The repeated run passed one test with 17 assertions. A native, confirmed publication carried an application attempt of 5. On the first delivery, the ID and attempt were verified, and `release(1000)` sent the message through an owned TTL bucket and its dead-letter exchange. The next delivery retained the same ID, had application header 6, reported attempt 6, and carried `x-death` with `reason=expired` and the test's `rabbit-rs.delay.*` bucket. After `release(0)`, the same ID was redelivered with application header 6 and `x-delivery-count=1`; the reported attempt remained 6. The final delivery was acknowledged and the pool closed.

An initial attempt seeded through management before creating a consumer, without first initializing the native publisher. It received the initial message but did not observe the TTL delivery within 30 seconds. After pool closure, broker inspection showed one message in the original queue. That run did not capture settlement errors and is **inconclusive** about the failure cause and TTL transfer; it is not evidence of message loss or successful TTL routing. The later successful scenario publishes and flushes through the native pool first and checks settlement errors while polling.

These observations do not justify summing the two counters universally. RabbitMQ 4.3 has reports of broker delivery-count headers being retained across dead lettering ([RabbitMQ discussion #17131](https://github.com/rabbitmq/rabbitmq-server/discussions/17131)); blindly summing a previously counted header could prematurely trigger a terminal poison path. Establish counter provenance across all supported broker versions and paths before changing the resolver.

The test preserved its own TTL resources rather than deleting a bucket that could hold pending work. The unique queue and exchange names are:

- First, inconclusive run: `rabbit-rs-it-retry-ttl-6403a01692e157a1260a909e`.
- Successful run: `rabbit-rs-it-retry-ttl-5077da6bdcea2de5dbbf819a`; observed bucket `rabbit-rs.delay.1a334e05b5630fd3.0392130e.1000`.
- Repeated successful run: `rabbit-rs-it-retry-ttl-c6d1aa7112e59b346c29a988`; observed bucket `rabbit-rs.delay.a206d8d2e0efae28.ee3e36d2.1000`.

The TTL buckets may expire independently. Do not delete retained resources without rechecking the lab identity and proving there is no pending work.

## Deterministic tests and open acceptance case

`rtk cargo test -p rabbit-rs-core --test attempts_retry` passed six characterization tests with one acceptance candidate ignored. Before it was ignored, that candidate failed as expected: application header 5 plus broker `x-delivery-count=1` resolved to 5 rather than its proposed value of 6. It is not a universally valid acceptance contract until broker-count provenance is established. `rtk cargo test -p rabbit-rs-core --test consumer` passed 75 tests, `--test poison` passed 8 and `--test topology` passed 52. There is no production behavior change in this worktree.

## Conditions for a safe correction

The same headers and `redelivered=true` can occur on multiple consecutive classic-queue deliveries. A stateless resolver cannot distinguish them, so an exact counter requires a protocol or storage change; changing arithmetic alone cannot fix that case. Immediate release currently uses `basic.reject(requeue=true)`, which does not update application headers. Any replacement must also preserve a delivery if publishing or confirmation fails and must account for duplicate processing when confirmation succeeds but acknowledgement is lost.

For quorum queues, the fact that delayed republishing removes the two broker counter headers does not by itself prove the provenance of counters visible after a later dead-letter transfer. In particular, delay buckets are quorum queues too. RabbitMQ's [quorum queue documentation](https://www.rabbitmq.com/docs/quorum-queues) distinguishes acquisition counts from failed delivery counts in 4.3; a [4.3 dead-lettering report](https://github.com/rabbitmq/rabbitmq-server/discussions/17131) describes counters retained across queues. The latter report is a compatibility warning, not a reproduction of this library's delayed-release path.

Before adopting an additive calculation or a provenance marker, test independently on supported 4.2 and 4.3 brokers with classic and quorum destination queues, plugin and TTL routing where supported, and both newly published and externally supplied application headers. Record broker headers on the first delivery, after a delayed republish, and after each immediate redelivery. Include at least one delivery-limit or dead-letter transition, a broker restart or consumer disconnect, and near-limit cases proving that retained counts do not cause premature terminal settlement. A marker must unambiguously identify the baseline for every supported transition; a marker that only says the message was once republished is insufficient. The current audit lab runs 4.2.9; no RabbitMQ 4.3 image was present locally on 2026-12-13.
