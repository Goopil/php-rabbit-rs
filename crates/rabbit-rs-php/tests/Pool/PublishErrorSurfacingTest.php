<?php

declare(strict_types=1);

describe('publish error surfacing', function () {
    // The tests below pin publications as buffered until the explicit
    // flush(), so the interval timer must stay out of the way (one hour =
    // disabled for the scenario, like the re-buffer tests).
    $noTimer = ['buffer_flush_interval_ms' => 3_600_000];

    it('reports the selected synchronous failure once and retains the other failed identities', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['ack', 'transport_error', 'transport_error'],
        ]);

        try {
            foreach (['confirmed', 'first-failed', 'second-failed'] as $id) {
                $pool->publish(pubMessage($id));
            }

            try {
                $pool->flush();
                self::fail('The first failed publication must be reported.');
            } catch (\Goopil\RabbitRs\ConnectionException $exception) {
                expect($exception->getMessage())->toContain('first-failed');
            }

            $errors = $pool->drainErrors();
            expect(array_column($errors, 'message_id'))->toBe(['second-failed']);
            expect($pool->stats()['publish_buffered'])->toBe(0);
        } finally {
            $pool->drainErrors();
            $pool->close();
        }
    });

    it('records the surplus returned outcomes of a sync flush for the next operation', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['returned', 'returned'],
        ]);

        try {
            $pool->publish(pubMessage('first-returned'));
            $pool->publish(pubMessage('second-returned'));

            try {
                $pool->flush();
                expect(false)->toBeTrue('the first returned publication must throw');
            } catch (\Goopil\RabbitRs\Exception $e) {
                expect($e->getMessage())->toContain('first-returned');
            }

            // The flush raised the first unroutable outcome; the surplus one
            // must not be discarded silently: it stays queued and surfaces at
            // the next operation (drainErrors() reads the pending-error queue
            // without raising).
            $errors = $pool->drainErrors();
            expect($errors)->toHaveCount(1);
            expect($errors[0]['kind'])->toBe('Returned');
            expect($errors[0]['message_id'])->toBe('second-returned');
            expect($errors[0]['message'])->toContain('unroutable');

            expect($pool->stats()['publish_buffered'])->toBe(0);
            expect($pool->stats()['publishes_total'])->toBe(2);
        } finally {
            $pool->close();
        }
    });

    it('surfaces each pending error without discarding the rest', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['returned', 'returned', 'returned'],
        ]);

        try {
            foreach (['first', 'second', 'third'] as $prefix) {
                $pool->publish(pubMessage("{$prefix}-returned"));
            }

            try {
                $pool->flush();
                expect(false)->toBeTrue('the first returned publication must throw');
            } catch (\Goopil\RabbitRs\Exception $e) {
                expect($e->getMessage())->toContain('first-returned');
            }

            // Each operation surfaces the next distinct pending record.
            try {
                $pool->stats();
                expect(false)->toBeTrue('the second returned publication must surface');
            } catch (\Goopil\RabbitRs\Exception $e) {
                expect($e->getMessage())->toContain('second-returned');
            }

            try {
                $pool->stats();
                expect(false)->toBeTrue('the third returned publication must surface');
            } catch (\Goopil\RabbitRs\Exception $e) {
                expect($e->getMessage())->toContain('third-returned');
            }

            expect($pool->stats()['dropped_error_records_total'])->toBe(0);
        } finally {
            $pool->close();
        }
    });

    it('keeps failures accessible when a pool is explicitly closed', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['returned', 'returned', 'returned'],
        ]);
        foreach (['first', 'second', 'third'] as $prefix) {
            $pool->publish(pubMessage("{$prefix}-returned"));
        }
        try {
            $pool->flush();
            expect(false)->toBeTrue('the first returned publication must throw');
        } catch (\Goopil\RabbitRs\Exception $exception) {
            expect($exception->getMessage())->toContain('first-returned');
        }

        $pool->close();
        $errors = $pool->drainErrors();
        expect(array_column($errors, 'message_id'))->toBe(['second-returned', 'third-returned']);
        $pool->close();
    });

    it('retains all returned publications generated by closing the pool', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['returned', 'returned'],
        ]);
        $pool->publish(pubMessage('close-first'));
        $pool->publish(pubMessage('close-second'));

        $pool->close();

        expect(array_column($pool->drainErrors(), 'message_id'))->toBe(['close-first', 'close-second']);
    });

    it('exposes settlement error evictions after close without consuming publish errors', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['returned', 'returned'],
        ]);
        $pool->publish(pubMessage('stats-first'));
        $pool->publish(pubMessage('stats-second'));
        $pool->close();

        expect($pool->droppedSettlementErrorsTotal())->toBe(0)
            ->and(array_column($pool->drainErrors(), 'message_id'))->toBe(['stats-first', 'stats-second']);
    });

    it('exposes publish error evictions before and after close without consuming errors', function () use ($noTimer) {
        $pool = testingPool(defaultConfig(), $noTimer + [
            'publication_outcomes' => ['returned', 'returned', 'returned'],
        ]);
        expect($pool->droppedErrorRecordsTotal())->toBe(0);
        foreach (['first', 'second', 'third'] as $id) {
            $pool->publish(pubMessage($id));
        }
        try {
            $pool->flush();
            expect(false)->toBeTrue('the first returned publication must throw');
        } catch (\Goopil\RabbitRs\Exception $exception) {
            expect($exception->getMessage())->toContain('first');
        }
        expect($pool->droppedErrorRecordsTotal())->toBe(0);
        $pool->close();
        expect($pool->droppedErrorRecordsTotal())->toBe(0)
            ->and(array_column($pool->drainErrors(), 'message_id'))->toBe(['second', 'third'])
            ->and($pool->droppedErrorRecordsTotal())->toBe(0);
    });
});
