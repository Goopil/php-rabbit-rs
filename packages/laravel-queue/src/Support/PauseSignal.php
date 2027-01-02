<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Support;

/**
 * Incrementally parses the bounded, sanitized native TTL pause record that the
 * rabbit-rs extension writes to a worker's stderr when a reliable TTL
 * subscription is paused.
 *
 * Child stderr is an untrusted stream: only lines matching the documented
 * record shape are relayed — version 1 without cause fields, version 2 with
 * `cause` and `message_id_sha256` — and every field is a sanitized value
 * (hash, digits, or a known enum). Any other stderr output is dropped.
 */
final class PauseSignal
{
    private const MAX_LINE = 512;

    private const PREFIX = '[rabbit-rs.ttl_pause] error: ';

    /** @var list<string> */
    private const KINDS = ['Publish', 'MissingPublisher', 'SourceCapacity', 'SourceUnavailable'];

    /** @var list<string> */
    private const CAUSES = [
        'SourceUnavailable',
        'SourceCapacity',
        'MissingPublisher',
        'MissingDestination',
        'MissingDelayStrategy',
        'DelayNotSupported',
        'DestinationNotAllowed',
        'PublisherBackpressure',
        'PublisherNack',
        'PublisherTimeout',
        'PublisherUnconfirmed',
        'PublisherTransport',
        'PublisherClosed',
        'PublisherInvalidRequest',
        'PublisherReturned',
        'Unknown',
    ];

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
            $event = $this->parse($this->pending);
            if ($event !== null) {
                $emit($event);
            }
            $this->pending = '';
            $this->discarding = false;
            $offset = $newline + 1;
        }
    }

    /**
     * Validates one complete stderr line and returns its sanitized fields, or
     * null when the line is not a well-formed pause record.
     *
     * @return array{pid: string, subscription_sha256: string, generation: string, delivery_tag: string, kind: string, cause?: string, message_id_sha256?: string|null}|null
     */
    private function parse(string $line): ?array
    {
        if (! str_starts_with($line, self::PREFIX)) {
            return null;
        }

        $fields = [];
        foreach (explode(' ', substr($line, strlen(self::PREFIX))) as $pair) {
            $separator = strpos($pair, '=');
            $key = $separator === false ? null : substr($pair, 0, $separator);
            if ($key === null || $key === '' || array_key_exists($key, $fields)) {
                return null;
            }
            $fields[$key] = substr($pair, $separator + 1);
        }

        // The record shape fixes the key set and the key order: version 1
        // carries no cause fields, version 2 always carries cause and
        // message_id_sha256. This one comparison rejects missing, unknown,
        // and reordered fields; the pair loop above rejects duplicated ones.
        $version = $fields['version'] ?? null;
        if ($version !== '1' && $version !== '2') {
            return null;
        }
        $expectedKeys = $version === '2'
            ? ['version', 'pid', 'subscription_sha256', 'generation', 'delivery_tag', 'kind', 'cause', 'message_id_sha256']
            : ['version', 'pid', 'subscription_sha256', 'generation', 'delivery_tag', 'kind'];
        if (array_keys($fields) !== $expectedKeys) {
            return null;
        }

        if (! self::isSha256($fields['subscription_sha256'])
            || ! self::isDigits($fields['pid'], 10)
            || ! self::isDigits($fields['generation'], 20)
            || ! self::isDigits($fields['delivery_tag'], 20)
            || ! in_array($fields['kind'], self::KINDS, true)) {
            return null;
        }

        $event = [
            'pid' => $fields['pid'],
            'subscription_sha256' => $fields['subscription_sha256'],
            'generation' => $fields['generation'],
            'delivery_tag' => $fields['delivery_tag'],
            'kind' => $fields['kind'],
        ];

        if ($version === '2') {
            if (! in_array($fields['cause'], self::CAUSES, true)
                || ($fields['message_id_sha256'] !== 'none' && ! self::isSha256($fields['message_id_sha256']))) {
                return null;
            }
            $event['cause'] = $fields['cause'];
            $event['message_id_sha256'] = $fields['message_id_sha256'] === 'none' ? null : $fields['message_id_sha256'];
        }

        return $event;
    }

    private static function isSha256(string $value): bool
    {
        return preg_match('/\A[a-f0-9]{64}\z/', $value) === 1;
    }

    private static function isDigits(string $value, int $maxLength): bool
    {
        return ctype_digit($value) && strlen($value) <= $maxLength;
    }
}
