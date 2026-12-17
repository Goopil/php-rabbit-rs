<?php

declare(strict_types=1);

describe('flush re-buffering', function () {
    // The tests below pin publications as buffered until the explicit
    // flush(), so the interval timer must stay out of the way (one hour =
    // disabled for the scenario, like the backpressure ceiling test).
    $noTimer = ['buffer_flush_interval_ms' => 3_600_000];

    it('re-buffers and retries a publication rejected by admission backpressure', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publisher_capacity' => 1,
            'publication_outcomes' => ['pending', 'ack'],
        ]);

        try {
            $pool->publish(pubMessage('occupier', timeoutMs: 1000));
            $pool->publish(pubMessage('flush-retry'));
            $pool->flush();
            expect(false)->toBeTrue('failed flush must throw');
        } catch (\Goopil\RabbitRs\BackpressureException $e) {
            expect($e->getMessage())->toContain('capacity');
            expect($e->getMessage())->toContain('flush-retry');
        }

        $errors = array_column($pool->drainErrors(), 'message_id');
        expect($errors)->toContain('occupier')
            ->and($errors)->not->toContain('flush-retry');
        // The unadmitted message is retained and sent by the next flush.
        $pool->flush();
        expect($pool->stats()['publishes_total'])->toBe(2);

        $pool->close();
    });

    it('does not re-buffer a message returned as unroutable', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['returned', 'ack'],
        ]);

        try {
            $pool->publish(pubMessage('unroutable'));
            $pool->flush();
            expect(false)->toBeTrue('returned publication must throw');
        } catch (\Goopil\RabbitRs\Exception $e) {
            expect($e->getMessage())->toContain('unroutable');
            expect($e->getMessage())->toContain('312');
        }

        // Unroutable is definitive: the next flush must be a no-op instead of
        // republishing the returned message in an endless loop.
        $pool->flush();
        expect($pool->stats()['publishes_total'])->toBe(1);

        $pool->close();
    });

    it('retries re-buffered messages before newer buffered messages', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publisher_capacity' => 1,
            'publication_outcomes' => ['pending', 'returned', 'ack'],
        ]);

        try {
            $pool->publish(pubMessage('occupier', timeoutMs: 1000));
            $pool->publish(pubMessage('older'));
            $pool->flush();
            expect(false)->toBeTrue('failed flush must throw');
        } catch (\Goopil\RabbitRs\BackpressureException) {
            // Expected: the older publication was not admitted.
        }
        $pool->drainErrors();

        try {
            $pool->publish(pubMessage('newer'));
            $pool->flush();
            expect(false)->toBeTrue('newer message must encounter backpressure');
        } catch (\Goopil\RabbitRs\BackpressureException) {
            $errors = $pool->drainErrors();
            expect($errors)->toContainEqual([
                'kind' => 'Returned',
                'message_id' => 'older',
                'message' => 'message older was returned as unroutable (AMQP 312)',
            ]);
        }

        // The returned message is terminal; the newer one remains eligible.
        $pool->flush();
        expect($pool->stats()['publishes_total'])->toBe(3);

        $pool->close();
    });
});
