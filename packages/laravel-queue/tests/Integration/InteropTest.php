<?php

declare(strict_types=1);

beforeEach(function () {
    $direction = getenv('RABBIT_RS_INTEROP_DIRECTION');
    $queueName = getenv('RABBIT_RS_INTEROP_QUEUE');
    $payload = getenv('RABBIT_RS_INTEROP_PAYLOAD');

    if (extension_loaded('rabbit_rs') === false || is_string($direction) === false || is_string($queueName) === false || is_string($payload) === false) {
        $this->markTestSkipped('the Rust/PHP transport bridge is only enabled by the integration gate');
    }

    grantRabbitRsConfigure();
    $this->queueName = $queueName;
    $this->payload = $payload;
    declareQueue($this->queueName);
    [$this->pool, $this->queue] = integrationPoolAndQueue(
        $this->app,
        $this->queueName,
        connectOverrides: ['block_for' => 3],
    );
});

afterEach(function () {
    if (isset($this->pool) && (bool) $this->pool->stats()['closed'] === false) {
        $this->pool->close();
    }
});

it('publishes with the real PHP driver for Rust to consume', function () {
    if (getenv('RABBIT_RS_INTEROP_DIRECTION') !== 'publish') {
        $this->markTestSkipped('not the PHP publish leg');
    }

    $this->queue->pushRaw($this->payload, $this->queueName);
    $this->pool->flush();

    $messages = json_decode(managementRequest(
        'POST',
        'http://localhost:15672/api/queues/'.rawurlencode(ORDERS_VHOST).'/'.urlencode($this->queueName).'/get',
        json_encode([
            'count' => 1,
            'ackmode' => 'ack_requeue_false',
            'encoding' => 'auto',
            'truncate' => 50000,
        ], JSON_THROW_ON_ERROR),
    ), true, flags: JSON_THROW_ON_ERROR);
    expect($messages)->toHaveCount(1);
    expect(array_key_exists('x-rabbit-rs-attempts', $messages[0]['properties']['headers'] ?? []))
        ->toBeFalse('ordinary PHP raw publish intentionally omits the Rust attempts header');

    // The inspection above consumes the first copy. Publish a fresh message
    // so the Rust driver sees an initial quorum delivery with no broker retry.
    $this->queue->pushRaw($this->payload, $this->queueName);
    $this->pool->flush();
});

it('consumes a Rust publication with the real PHP driver', function () {
    if (getenv('RABBIT_RS_INTEROP_DIRECTION') !== 'consume') {
        $this->markTestSkipped('not the PHP consume leg');
    }

    $job = $this->queue->pop();
    expect($job)->not->toBeNull()
        ->and($job->getRawBody())->toBe($this->payload);
    $job->delete();
});
