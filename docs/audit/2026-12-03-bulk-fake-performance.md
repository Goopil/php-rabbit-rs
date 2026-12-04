# Laravel bulk fake-publisher measurements

The benchmark runs `RabbitMqQueue::bulk()` with the Laravel test fake `Pool`.
It makes no broker connection and records the native batch count and all
returned IDs. Each sample is a fresh PHP process, warmed up with 10 jobs before
the measured call. Run it with the Laravel package's development dependencies
installed and the native extension disabled:

```sh
php -d xdebug.mode=off benchmarks/bulk-fake.php 256
php -d xdebug.mode=off benchmarks/bulk-fake.php 2560
php -d xdebug.mode=off benchmarks/bulk-fake.php 25600
```

Measured on 2026-12-03 on Apple M2 Max, macOS arm64, PHP 8.5.6 and Laravel
13.35.0. The baseline is commit `0996e3c`; the comparison uses the same source
with append-in-place replacing repeated spread-copy accumulation of IDs. The
test fake records complete published batches, so the results include its memory
cost. Results are not broker throughput measurements.

| Jobs | Chunks | Median time before, ms (range) | Median time after, ms (range) | Median peak RSS before / after, MiB | Peak PHP allocation before / after, MiB |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 256 | 1 | 1.923 (1.885–1.962) | 1.935 (1.856–2.038) | 37.14 / 37.27 | 10 / 10 |
| 2,560 | 10 | 19.162 (19.078–19.678) | 19.799 (19.624–20.150) | 39.81 / 39.97 | 12 / 12 |
| 25,600 | 100 | 196.812 (196.185–199.018) | 194.787 (193.284–197.495) | 68.53 / 68.03 | 42 / 40 |

Five independent samples were taken per size and implementation. RSS is the
process high-water mark, including warmup and PHP runtime; PHP allocation is
the allocator's peak after resetting its peak counter before each call. The
smaller PHP allocation at 25,600 jobs held for these five samples but was not
reproduced in a subsequent independent series. The elapsed-time results do not
establish a reliable speedup at this size.

Raw elapsed times in milliseconds, in acquisition order:

- 256 before: 1.931250, 1.884792, 1.922667, 1.962292, 1.892167.
- 256 after: 2.038416, 1.855625, 1.950833, 1.935125, 1.891625.
- 2,560 before: 19.082333, 19.161666, 19.078375, 19.433750, 19.677791.
- 2,560 after: 19.623667, 19.799292, 20.149750, 19.678792, 20.018833.
- 25,600 before: 199.018209, 196.576042, 196.911208, 196.184500, 196.811834.
- 25,600 after: 193.284000, 194.733792, 196.217500, 197.494958, 194.787458.

## Additional paired measurements, 2026-12-04

The following measurements use the same machine, runtime, fake and commit.
The baseline implementation was extracted from `0996e3c` and loaded before the
benchmark using PHP's `auto_prepend_file`; the comparison loaded the worktree
implementation normally. Each pair ran in a fresh process, baseline first,
with `memory_limit=768M`. This larger limit matters: a baseline run at
100,000 jobs exhausted the local CLI's default 128 MiB limit before publishing.

| Jobs | Chunks | Median before, ms (range) | Median after, ms (range) | Median peak RSS before / after, MiB | Peak PHP allocation before / after, MiB |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 25,600 | 100 | 202.495 (199.836–210.534) | 198.790 (194.476–200.347) | 69.56 / 68.69 | 42 / 42 |
| 100,000 | 391 | 925.409 (916.882–1132.254) | 824.360 (821.739–834.088) | 163.09 / 159.95 | 136.06 / 134.05 |

Raw elapsed times in milliseconds, in acquisition order:

- 25,600 before: 202.495000, 210.533500, 199.835833, 199.925292, 207.651292.
- 25,600 after: 194.476250, 200.079042, 200.346542, 198.705625, 198.789542.
- 100,000 before: 920.551416, 916.882250, 1132.254459, 928.039583, 925.408542.
- 100,000 after: 824.360208, 834.088250, 831.327125, 821.738875, 822.527333.

To reproduce the paired run, extract the baseline implementation into a
temporary file and prepare a PHP preload file that loads the current worktree's
`packages/laravel-queue/vendor/autoload.php`, then requires that baseline
file. Run the benchmark once with `php -d memory_limit=768M -d xdebug.mode=off
-d auto_prepend_file=<preload> benchmarks/bulk-fake.php 100000`, then once
without `auto_prepend_file`; alternate five times. The change removes repeated
copying of accumulated IDs. At 100,000 jobs this fake-only run measured a
lower median elapsed time; it still prepares the entire batch in memory and
does not establish a production workload's benefit.

Real-broker measurements and keep-alive channel costs remain open in the
remediation plan. These measurements do not establish a benefit for networked
workloads or an end-to-end throughput gain.
