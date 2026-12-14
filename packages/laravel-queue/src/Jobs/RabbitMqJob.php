<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Jobs;

use Goopil\RabbitRs\Delivery;
use Goopil\RabbitRs\Laravel\Support\ObservedFailedJobProvider;
use Illuminate\Container\Container;
use Illuminate\Contracts\Queue\Job as JobContract;
use Illuminate\Queue\Jobs\Job;
use InvalidArgumentException;
use RuntimeException;

class RabbitMqJob extends Job implements JobContract
{
    private ?Delivery $delivery;

    private readonly string $rawBody;

    private readonly string $jobId;

    private readonly int $deliveryAttempts;

    protected bool $deferringFailedDelete = false;

    private bool $failedPersistenceUnconfirmed = false;

    public function __construct(
        Container $container,
        Delivery $delivery,
        string $connectionName,
        string $queue,
    ) {
        $metadata = $delivery->metadata();

        // The native metadata contract always carries message_id (the core
        // synthesizes "generation:channel:tag" when the AMQP property is
        // absent); only an empty id — a foreign publisher's empty message-id
        // property — is rejected here.
        $messageId = $metadata['message_id'];
        if ($messageId === '') {
            throw new InvalidArgumentException(
                "Delivery is missing required 'message_id' metadata — cannot create job"
            );
        }

        $rawBody = $delivery->payload();
        json_decode($rawBody, true);
        if (json_last_error() !== JSON_ERROR_NONE) {
            throw new InvalidArgumentException(
                'Delivery payload is not valid JSON: '.json_last_error_msg()
            );
        }

        $this->container = $container;
        $this->delivery = $delivery;
        $this->connectionName = $connectionName;
        $this->queue = $queue;
        $this->rawBody = $rawBody;
        $this->jobId = $messageId;
        $this->deliveryAttempts = $metadata['attempts'];
    }

    public function getJobId(): string
    {
        return $this->jobId;
    }

    public function getRawBody(): string
    {
        return $this->rawBody;
    }

    public function attempts(): int
    {
        return $this->deliveryAttempts;
    }

    public function delete(): void
    {
        if ($this->deferringFailedDelete || $this->isDeletedOrReleased() || $this->delivery === null) {
            return;
        }

        if ($this->failedPersistenceUnconfirmed) {
            throw new RuntimeException('Failed job persistence was not confirmed; the RabbitMQ delivery remains unacknowledged');
        }

        $this->delivery->ack();
        $this->delivery = null;
        parent::delete();
    }

    public function fail($e = null): void
    {
        if ($this->deferringFailedDelete) {
            return;
        }

        if ($this->isDeletedOrReleased() || $this->delivery === null) {
            parent::fail($e);

            return;
        }

        // Mark failure before resolving the provider so a resolution error cannot cause a requeue loop.
        $this->failedPersistenceUnconfirmed = true;
        $this->markAsFailed();
        $provider = $this->container->make('queue.failer');
        $observed = new ObservedFailedJobProvider(
            $provider, $this->connectionName, $this->queue, $this->rawBody,
            fn (): bool => $this->hasOpenDatabaseTransaction(),
        );
        $this->container->instance('queue.failer', $observed);
        $this->deferringFailedDelete = true;
        $recorded = false;

        try {
            parent::fail($e);
        } finally {
            $this->deferringFailedDelete = false;
            if ($this->container->make('queue.failer') === $observed) {
                $this->container->instance('queue.failer', $provider);
            }
            $recorded = $observed->recorded() && ! $this->hasOpenDatabaseTransaction();
            if ($recorded) {
                $this->failedPersistenceUnconfirmed = false;
                $this->delete();
            }
        }

        if (! $recorded) {
            throw new RuntimeException('Failed job persistence was not confirmed; the RabbitMQ delivery remains unacknowledged');
        }
    }

    private function hasOpenDatabaseTransaction(): bool
    {
        if (! $this->container->resolved('db')) {
            return false;
        }

        foreach ($this->container->make('db')->getConnections() as $connection) {
            if ($connection->transactionLevel() > 0) {
                return true;
            }
        }

        return false;
    }

    public function release($delay = 0): void
    {
        if ($this->deferringFailedDelete || $this->isDeletedOrReleased() || $this->delivery === null) {
            return;
        }

        if ($this->failedPersistenceUnconfirmed) {
            throw new RuntimeException('Failed job persistence was not confirmed; the RabbitMQ delivery remains unacknowledged');
        }

        $seconds = max(0, $this->secondsUntil($delay));
        if ($seconds > intdiv(PHP_INT_MAX, 1000)) {
            throw new InvalidArgumentException('release delay exceeds the supported millisecond range');
        }

        $this->delivery->release($seconds * 1000);
        $this->delivery = null;
        parent::release($delay);
    }
}
