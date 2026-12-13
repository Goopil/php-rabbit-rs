<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Support;

use Closure;
use Illuminate\Queue\Failed\FailedJobProviderInterface;
use Illuminate\Queue\Failed\FileFailedJobProvider;

/** @internal */
final class ObservedFailedJobProvider implements FailedJobProviderInterface
{
    private int|string|null $recordId = null;

    /** @param Closure(): bool $hasOpenTransaction */
    public function __construct(
        private readonly FailedJobProviderInterface $provider,
        private readonly string $connection,
        private readonly string $queue,
        private readonly string $payload,
        private readonly Closure $hasOpenTransaction,
    ) {}

    public function log($connection, $queue, $payload, $exception)
    {
        $transactionOpen = ($this->hasOpenTransaction)();
        $id = $this->delegateLog($connection, $queue, $payload, $exception);
        if ((is_int($id) || (is_string($id) && $id !== ''))
            && $connection === $this->connection && $queue === $this->queue && $payload === $this->payload
            && ! $transactionOpen && ! ($this->hasOpenTransaction)()) {
            $this->recordId = $id;
        }

        return $id;
    }

    private function delegateLog(mixed $connection, mixed $queue, mixed $payload, mixed $exception): mixed
    {
        if ($this->provider instanceof self) {
            return $this->provider->delegateLog($connection, $queue, $payload, $exception);
        }

        return $this->provider->log($connection, $queue, $payload, $exception);
    }

    public function recorded(): bool
    {
        if ($this->recordId === null) {
            return false;
        }

        $provider = $this->provider;
        while ($provider instanceof self) {
            $provider = $provider->provider;
        }

        // The bounded file provider may evict a record before it is acknowledged.
        return ! $provider instanceof FileFailedJobProvider;
    }

    /** @return array<array-key, mixed> */
    public function ids($queue = null)
    {
        return $this->provider->ids($queue);
    }

    /** @return array<array-key, mixed> */
    public function all()
    {
        return $this->provider->all();
    }

    public function find($id)
    {
        return $this->provider->find($id);
    }

    public function forget($id)
    {
        $this->recordId = null;

        return $this->provider->forget($id);
    }

    public function flush($hours = null)
    {
        $this->recordId = null;
        $this->provider->flush(...func_get_args());
    }

    /** @param array<mixed> $arguments */
    public function __call(string $method, array $arguments): mixed
    {
        $this->recordId = null;

        return $this->provider->{$method}(...$arguments);
    }
}
