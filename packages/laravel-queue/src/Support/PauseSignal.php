<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Support;

/** Incrementally parses the bounded, sanitized native TTL pause record. */
final class PauseSignal
{
    private const MAX_LINE = 512;

    private string $pending = '';

    private bool $discarding = false;

    /** @param callable(array{pid: string, subscription_sha256: string, generation: string, delivery_tag: string, kind: string, cause?: string, message_id_sha256?: string|null}): void $emit */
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
            if (! $this->discarding && preg_match('/\A\[rabbit-rs\.ttl_pause\] error: version=(1|2) pid=([0-9]{1,10}) subscription_sha256=([a-f0-9]{64}) generation=([0-9]{1,20}) delivery_tag=([0-9]{1,20}) kind=(Publish|MissingPublisher|SourceCapacity|SourceUnavailable)(?: cause=(SourceUnavailable|SourceCapacity|MissingPublisher|MissingDestination|MissingDelayStrategy|DelayNotSupported|DestinationNotAllowed|PublisherBackpressure|PublisherNack|PublisherTimeout|PublisherUnconfirmed|PublisherTransport|PublisherClosed|PublisherInvalidRequest|PublisherReturned|Unknown) message_id_sha256=(none|[a-f0-9]{64}))?\z/D', $this->pending, $fields) === 1 && (($fields[1] === '1' && ! isset($fields[7])) || ($fields[1] === '2' && isset($fields[7], $fields[8])))) {
                $event = [
                    'pid' => $fields[2],
                    'subscription_sha256' => $fields[3],
                    'generation' => $fields[4],
                    'delivery_tag' => $fields[5],
                    'kind' => $fields[6],
                ];
                if ($fields[1] === '2' && isset($fields[7], $fields[8])) {
                    $event['cause'] = $fields[7];
                    $event['message_id_sha256'] = $fields[8] === 'none' ? null : $fields[8];
                }
                $emit($event);
            }
            $this->pending = '';
            $this->discarding = false;
            $offset = $newline + 1;
        }
    }
}
