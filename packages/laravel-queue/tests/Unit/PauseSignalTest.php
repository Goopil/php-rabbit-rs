<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\Support\PauseSignal;

it('parses fragmented pause signals and discards oversized or untrusted lines', function (): void {
    $reader = new PauseSignal;
    $events = [];
    $record = static function (array $event) use (&$events): void {
        $events[] = $event;
    };
    $line = '[rabbit-rs.ttl_pause] error: version=1 pid=123 subscription_sha256='.str_repeat('a', 64).' generation=4 delivery_tag=7 kind=Publish';
    $reader->feed(substr($line, 0, 31), $record);
    $reader->feed(substr($line, 31)."\n".str_repeat('x', 600)."\n".$line." secret\n", $record);
    $reader->feed($line."\n", $record);
    $reader->feed(str_replace('kind=Publish', 'kind=SourceCapacity', $line)."\n", $record);
    $lineV2 = '[rabbit-rs.ttl_pause] error: version=2 pid=123 subscription_sha256='.str_repeat('a', 64).' generation=4 delivery_tag=7 kind=Publish cause=DelayNotSupported message_id_sha256='.str_repeat('b', 64);
    $reader->feed($lineV2."\n", $record);
    $reader->feed(str_replace('cause=DelayNotSupported', 'cause=secret', $lineV2)."\n", $record);
    $reader->feed(str_replace('version=2', 'version=1', $lineV2)."\n", $record);
    $reader->feed(str_replace('version=1', 'version=2', $line)."\n", $record);
    $reader->feed(str_replace(['kind=Publish', 'cause=DelayNotSupported', str_repeat('b', 64)], ['kind=SourceUnavailable', 'cause=SourceUnavailable', 'none'], $lineV2)."\n", $record);

    expect($events)->toHaveCount(5)
        ->and($events[0])->toBe([
            'pid' => '123',
            'subscription_sha256' => str_repeat('a', 64),
            'generation' => '4',
            'delivery_tag' => '7',
            'kind' => 'Publish',
        ])
        ->and($events[1])->toBe($events[0])
        ->and($events[2]['kind'])->toBe('SourceCapacity')
        ->and($events[3]['cause'])->toBe('DelayNotSupported')
        ->and($events[3]['message_id_sha256'])->toBe(str_repeat('b', 64))
        ->and($events[4]['kind'])->toBe('SourceUnavailable')
        ->and($events[4]['cause'])->toBe('SourceUnavailable')
        ->and($events[4]['message_id_sha256'])->toBeNull();
});

it('rejects records with malformed, duplicated, or missing fields', function (): void {
    $reader = new PauseSignal;
    $events = [];
    $record = static function (array $event) use (&$events): void {
        $events[] = $event;
    };
    $line = '[rabbit-rs.ttl_pause] error: version=1 pid=123 subscription_sha256='.str_repeat('a', 64).' generation=4 delivery_tag=7 kind=Publish';

    $reader->feed(str_replace('kind=Publish', 'notapair kind=Publish', $line)."\n", $record);
    $reader->feed(str_replace('generation=4', 'generation=4 generation=5', $line)."\n", $record);
    $reader->feed(str_replace('delivery_tag=7 ', '', $line)."\n", $record);
    $reader->feed(str_replace('version=1', 'version=3', $line)."\n", $record);
    $reader->feed("\n", $record);
    $reader->feed('[rabbit-rs.ttl_pause] error:'."\n", $record);

    expect($events)->toBe([]);
});
