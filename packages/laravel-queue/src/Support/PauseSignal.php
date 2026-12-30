<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Support;

/** Incrementally parses the bounded, sanitized native TTL pause record. */
final class PauseSignal
{
    private const MAX_LINE = 256;

    private string $pending = '';

    private bool $discarding = false;

    /** @param callable(array{pid: string, subscription_sha256: string, generation: string, delivery_tag: string, kind: string}): void $emit */
    public function feed(string $chunk, callable $emit): void
    {
        $offset = 0;
        $length = strlen($chunk);
        while ($offset < $length) {
            $newline = strpos($chunk, "\n", $offset);
            $end = $newline === false ? $length : $newline;
            $size = $end - $offset;
            if (! $this->discarding) {
                if (strlen($this->pending) + $size > self::MAX_LINE) {
                    $this->pending = '';
                    $this->discarding = true;
                } else {
                    $this->pending .= substr($chunk, $offset, $size);
                }
            }
            if ($newline === false) {
                break;
            }
            if (! $this->discarding && preg_match('/\A\[rabbit-rs\.ttl_pause\] error: version=1 pid=([0-9]{1,10}) subscription_sha256=([a-f0-9]{64}) generation=([0-9]{1,20}) delivery_tag=([0-9]{1,20}) kind=(Publish|MissingPublisher|SourceCapacity)\z/D', $this->pending, $fields) === 1) {
                $emit([
                    'pid' => $fields[1],
                    'subscription_sha256' => $fields[2],
                    'generation' => $fields[3],
                    'delivery_tag' => $fields[4],
                    'kind' => $fields[5],
                ]);
            }
            $this->pending = '';
            $this->discarding = false;
            $offset = $newline + 1;
        }
    }
}
