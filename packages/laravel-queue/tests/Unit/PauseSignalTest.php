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
    $reader->feed(substr($line, 31)."\n".str_repeat('x', 300)."\n".$line." secret\n", $record);
    $reader->feed($line."\n", $record);
    $reader->feed(str_replace('kind=Publish', 'kind=SourceCapacity', $line)."\n", $record);

    expect($events)->toHaveCount(3)
        ->and($events[0])->toBe([
            'pid' => '123',
            'subscription_sha256' => str_repeat('a', 64),
            'generation' => '4',
            'delivery_tag' => '7',
            'kind' => 'Publish',
        ])
        ->and($events[1])->toBe($events[0])
        ->and($events[2]['kind'])->toBe('SourceCapacity');
});
