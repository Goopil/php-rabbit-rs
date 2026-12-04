<?php

declare(strict_types=1);

// This benchmark must use the test fake, not a real broker connection.
if (extension_loaded('rabbit_rs')) {
    throw new RuntimeException('Run without the rabbit_rs extension loaded.');
}

require __DIR__.'/../packages/laravel-queue/tests/bootstrap.php';

$count = (int) ($argv[1] ?? 0);
if ($count < 1) {
    throw new InvalidArgumentException('Supply a positive job count.');
}

$makeQueue = static function (): array {
    $pool = new \Goopil\RabbitRs\Pool;
    $queue = new \Goopil\RabbitRs\Laravel\RabbitMqQueue($pool, [
        'default' => [
            'broker' => 'default-broker',
            'exchange' => 'bulk.jobs',
            'routing_key' => '{queue}',
        ],
    ], 'default');
    $queue->setContainer(new \Illuminate\Container\Container);

    return [$queue, $pool];
};

[$warmup] = $makeQueue();
$warmup->bulk(array_fill(0, 10, 'App\\Jobs\\Warmup'));
unset($warmup);
[$queue, $pool] = $makeQueue();
memory_reset_peak_usage();
$jobs = array_fill(0, $count, 'App\\Jobs\\BulkBench');
$start = hrtime(true);
$ids = $queue->bulk($jobs);
$elapsed = hrtime(true) - $start;
if (count($ids) !== $count) {
    throw new RuntimeException('Missing message IDs.');
}

$usage = getrusage();
echo json_encode([
    'jobs' => $count,
    'elapsed_ms' => $elapsed / 1_000_000,
    'peak_php_bytes' => memory_get_peak_usage(true),
    // ru_maxrss is bytes on macOS and KiB on Linux.
    'peak_rss_bytes' => $usage['ru_maxrss'] * (PHP_OS_FAMILY === 'Linux' ? 1024 : 1),
    'chunks' => count($pool->publishedBatches),
], JSON_THROW_ON_ERROR), PHP_EOL;
