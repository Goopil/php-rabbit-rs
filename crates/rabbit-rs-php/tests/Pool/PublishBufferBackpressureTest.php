<?php

declare(strict_types=1);

describe('publish buffer backpressure', function () {
    it('reports a terminal failure when overflow forces a flush before accepting a new message', function (string $outcome) {
        $pool = testingPool(defaultConfig(), [
            'publisher_capacity' => 8192,
            'publication_outcomes' => [$outcome],
            'confirmed_publications' => 4095,
            'buffer_flush_interval_ms' => 3_600_000,
            'buffer_flush_threshold' => 8192,
        ]);

        try {
            for ($i = 0; $i < 4096; $i++) {
                $pool->publish(pubMessage("overflow-{$i}", 'x', [], 3_600_000));
            }

            try {
                $pool->publish(pubMessage('not-accepted', 'x', [], 3_600_000));
                self::fail('The forced flush must report the returned publication.');
            } catch (\Goopil\RabbitRs\Exception $exception) {
                expect($exception->getMessage())->toContain('overflow-0');
            }

            expect($pool->stats()['publish_buffered'])->toBe(0)
                ->and($pool->stats()['publishes_total'])->toBe(4096)
                ->and($pool->drainErrors())->toBe([]);
        } finally {
            $pool->drainErrors();
            $pool->close();
        }
    })->with(['returned', 'transport_error']);

    it('raises backpressure when the publish buffer cannot drain', function () {
        // Occupy the only publisher slot with a controlled pending confirmation.
        // Drains cannot admit another publication and must retain their batch.
        //
        // The auto-flush triggers are pinned above the ceiling (interval of
        // one hour, threshold of 8192 messages) so no pipelined drain ever
        // engages: pipelined drains re-buffer their failed batch and the next
        // publish takes it again, so under loaded CI scheduling the buffer can
        // stay near-empty while publications cycle buffer -> drain -> buffer,
        // and the 30 s default deadline expires on starved runners, dropping
        // re-buffered publications. With both triggers disabled the ceiling is
        // reached through the synchronous overflow path instead, which is
        // scheduling-independent (issue #139). The one-hour deadline keeps the
        // re-buffer filter from dropping anything mid-test.
        //
        // Backpressure surfaces in two forms under the pipelined flush
        // (Round D): a surfaced drain record (the flush could not be
        // attempted) or the publish buffer refusing when it is full. Both
        // raise BackpressureException; this test pins the buffer ceiling
        // itself.
        $pool = testingPool(defaultConfig(), [
            'publisher_capacity' => 1,
            'occupy_default_publisher' => 1,
            'buffer_flush_interval_ms' => 3_600_000,
            'buffer_flush_threshold' => 8192,
        ]);

        // PUBLISH_BUFFER_MAX_MESSAGES = 4096; beyond that, publish() refuses.
        // Re-buffered publications may exceed the ceiling (already accepted),
        // so the loop keeps going until the explicit refusal lands.
        $message = pubMessage('backpressure', str_repeat('x', 64), [], 3_600_000);

        $refused = null;
        for ($i = 0; $i < 16384; $i++) {
            try {
                $pool->publish($message);
            } catch (\Goopil\RabbitRs\BackpressureException $exception) {
                $refused = $exception;
                break;
            }
        }
        expect($refused)->not->toBeNull('full publish buffer must raise backpressure');
        expect($refused->getMessage())->toContain('backpressure');
        $pool->drainErrors();
        expect($pool->stats()['publish_buffered'])->toBe(4096)
            ->and($pool->stats()['dropped_publications_total'])->toBe(0);

        $pool->close();
    });

    it('surfaces a drain backpressure record at the next publish', function () {
        // Publisher capacity 1 with a blocked publisher: the first threshold
        // flush fails backpressure and re-buffers; the next publish must
        // surface that failure instead of silently continuing.
        $pool = testingPool(defaultConfig(), [
            'publisher_capacity' => 1,
            'pending_confirmations' => 1,
        ]);
        $message = pubMessage('backpressure-record', str_repeat('x', 64), [], 30000);

        $surfaced = null;
        for ($i = 0; $i < 8192; $i++) {
            try {
                $pool->publish($message);
            } catch (\Goopil\RabbitRs\BackpressureException $exception) {
                $surfaced = $exception;
                break;
            } catch (\Goopil\RabbitRs\Exception) {
                // Other surfaced outcomes; keep publishing until the
                // backpressure record lands.
            }
        }

        expect($surfaced)->not->toBeNull('drain backpressure must surface at the next publish');
        expect($surfaced->getMessage())->toContain('capacity');

        $pool->close();
    });
});
