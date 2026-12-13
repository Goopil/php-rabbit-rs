<?php

declare(strict_types=1);

use Goopil\RabbitRs\Laravel\Support\ObservedFailedJobProvider;
use Illuminate\Queue\Failed\FailedJobProviderInterface;
use Illuminate\Queue\Failed\FileFailedJobProvider;

it('does not count a nested failed job as persistence for the outer delivery', function (): void {
    $provider = Mockery::mock(FailedJobProviderInterface::class);
    $provider->shouldReceive('log')->once()->andReturn('record-id');
    $provider->shouldNotReceive('find');
    $outer = new ObservedFailedJobProvider($provider, 'rabbit', 'orders', 'same payload', static fn (): bool => false);
    $inner = new ObservedFailedJobProvider($outer, 'rabbit', 'orders', 'same payload', static fn (): bool => false);

    $inner->log('rabbit', 'orders', 'same payload', new RuntimeException('failure'));

    expect($inner->recorded())->toBeTrue()
        ->and($outer->recorded())->toBeFalse();
});

it('does not treat a null failed-job identifier as persisted', function (): void {
    $provider = Mockery::mock(FailedJobProviderInterface::class);
    $provider->shouldReceive('log')->once()->andReturnNull();
    $observed = new ObservedFailedJobProvider($provider, 'rabbit', 'orders', 'payload', static fn (): bool => false);

    $observed->log('rabbit', 'orders', 'payload', new RuntimeException('failure'));

    expect($observed->recorded())->toBeFalse();
});

it('does not confirm persistence if a failure listener deletes a record', function (): void {
    $provider = Mockery::mock(FailedJobProviderInterface::class);
    $provider->shouldReceive('log')->once()->andReturn('record-id');
    $provider->shouldReceive('forget')->once()->andReturnTrue();
    $observed = new ObservedFailedJobProvider($provider, 'rabbit', 'orders', 'payload', static fn (): bool => false);

    $observed->log('rabbit', 'orders', 'payload', new RuntimeException('failure'));
    $observed->forget('record-id');

    expect($observed->recorded())->toBeFalse();
});

it('does not confirm persistence if a failure listener prunes records', function (): void {
    $provider = Mockery::mock(FailedJobProviderInterface::class);
    $provider->shouldReceive('log')->once()->andReturn('record-id');
    $provider->shouldReceive('prune')->once()->andReturn(1);
    $observed = new ObservedFailedJobProvider($provider, 'rabbit', 'orders', 'payload', static fn (): bool => false);

    $observed->log('rabbit', 'orders', 'payload', new RuntimeException('failure'));
    $observed->prune(new DateTimeImmutable);

    expect($observed->recorded())->toBeFalse();
});

it('does not confirm bounded file-provider records', function (int $limit, bool $nested): void {
    if (! class_exists(FileFailedJobProvider::class)) {
        skip('This Laravel version does not provide a file failed-job provider');
    }

    $path = tempnam(sys_get_temp_dir(), 'rabbit-failed-test-');
    $provider = new FileFailedJobProvider($path, $limit);
    $payload = '{"uuid":"file-job-a"}';
    $outer = new ObservedFailedJobProvider($provider, 'rabbit', 'orders', $payload, static fn (): bool => false);

    try {
        $outer->log('rabbit', 'orders', $payload, new RuntimeException('failure'));
        if ($nested) {
            $inner = new ObservedFailedJobProvider($outer, 'rabbit', 'orders', '{"uuid":"file-job-b"}', static fn (): bool => false);
            $inner->log('rabbit', 'orders', '{"uuid":"file-job-b"}', new RuntimeException('failure'));
        }

        expect($outer->recorded())->toBeFalse();
    } finally {
        unlink($path);
    }
})->with(['zero limit' => [0, false], 'nested eviction' => [1, true], 'positive limit' => [10, false]]);
