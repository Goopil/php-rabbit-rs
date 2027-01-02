<?php

declare(strict_types=1);

namespace Goopil\RabbitRs\Laravel\Console;

use Goopil\RabbitRs\Laravel\Exceptions\SupervisorException;
use Goopil\RabbitRs\Laravel\Support\PauseSignal;
use Goopil\RabbitRs\Laravel\Support\ProbeStatefile;
use Illuminate\Support\Facades\Log;
use Symfony\Component\Process\Process;

/**
 * @phpstan-type ProcessFactory \Closure(int): Process
 * @phpstan-type WorkPlanEntry array{connection: string, queues: list<string>}
 * @phpstan-type WorkerOptions array{timeout?: int|null, tries?: int|null, memory?: int|null, max-jobs?: int|null, max-time?: int|null, stop-when-empty?: bool}
 * @phpstan-type DepthSample array<string, int|null>
 * @phpstan-type ChildSlot array{process: Process, entry: int, restarts: int, restartAt: float, stopping: bool, stoppingAt: float}
 * @phpstan-type EntryState array{reArms: int, lastDepth: int, cleanExits: int, closed: bool, sawWork: bool, convergenceDeadline: float, convergencePollAt: float}
 */
class WorkerSupervisor
{
    public const EXIT_CLEAN = 0;

    public const EXIT_MAX_RESTARTS = 1;

    /**
     * Environment variable used to pass the worker index to child processes.
     * Deliberately distinct from RABBIT_RS_WORKER, which is the worker MODE
     * (default|horizon) read from config/rabbit-rs.php: overriding it here
     * would silently downgrade Horizon users' supervised children.
     */
    public const WORKER_ENV = 'RABBIT_RS_WORKER_INDEX';

    /**
     * Worker options that are propagated to each child `queue:work` process.
     * Null values are omitted from the child command.
     */
    private const PROPAGATED_OPTIONS = ['timeout', 'tries', 'memory', 'max-jobs', 'max-time'];

    /**
     * How many times one connection's once-mode final depth check may
     * re-arm its own fleet when it still finds work: bounds the
     * pathological loop where late-async-flushed messages keep the fleet
     * spinning. The budget is PER CONNECTION (issue #317): a connection's
     * re-arms are renewed only by that connection's own progress — another
     * connection's clean exits or gauges must not renew it.
     */
    private const MAX_ONE_SHOT_REARMS = 3;

    /**
     * Seconds between a downscale SIGTERM and the SIGKILL escalation for a
     * child that has not exited yet.
     */
    private const STOP_ESCALATION_SECONDS = 15.0;

    /**
     * How long the one-shot drain check keeps polling the depth after it saw
     * a fresh zero: the broker requeues an in-flight window seconds after the
     * consumers leave, and quorum-queue gauges lag — concluding drained on
     * the first zero strands that window (#308).
     */
    private const DRAIN_CONVERGENCE_SECONDS = 15.0;

    /**
     * Interval between the fresh depth polls of the drain convergence window.
     */
    private const DRAIN_CONVERGENCE_POLL_SECONDS = 1.0;

    private readonly int $initialWorkers;

    private readonly ?WorkScalePolicy $scalePolicy;

    /**
     * Monotonic allocator for worker indexes: dynamically spawned children
     * must never collide on --name=worker-{i} or RABBIT_RS_WORKER_INDEX,
     * including across re-arms and scaling shifts.
     */
    private int $nextWorkerIndex = 0;

    /**
     * @param  list<WorkPlanEntry>  $plan  One entry per targeted connection; each
     *                                     child consumes one entry's queues via
     *                                     `queue:work <connection> --queue=<q1,q2>` (the connection is
     *                                     the positional argument of Laravel's WorkCommand).
     * @param  int  $workers  Children spawned per plan entry (the initial fleet
     *                        when auto-scaling is configured).
     * @param  ?ProcessFactory  $processFactory  Optional override used by tests
     *                                           to spawn a stub process instead of `queue:work`.
     * @param  WorkerOptions  $options  Worker options to propagate to child processes.
     *                                  Keys: timeout, tries, memory, max-jobs, max-time. Null values are omitted.
     * @param  ?int  $minWorkers  Auto-scaling floor per connection (downscaling
     *                            never goes below it; null means 1).
     * @param  ?int  $maxWorkers  Auto-scaling ceiling per connection; null (the
     *                            default) keeps the fixed `--workers` fleet and disables scaling.
     * @param  float  $scaleCooldownSeconds  Minimum seconds between two scaling
     *                                       passes (sampling included).
     * @param  int  $scaleIdleSeconds  Seconds of continuous empty depth before a
     *                                 long-running connection releases idle workers.
     * @param  bool  $stopWhenEmpty  Once mode: children receive
     *                               `--stop-when-empty` and the supervisor exits once every child has
     *                               terminated (also honored through $options for backwards compatibility).
     * @param  bool  $once  Once mode: children receive `--once` (a single job
     *                      each) under the same supervision semantics.
     * @param  (\Closure(bool, bool=): DepthSample)|null  $depthCallback  Samples
     *                                                                    the depth
     *                                                                    per connection name (null when unknown). The first
     *                                                                    argument is fresh: true for an uncached read — only
     *                                                                    the one-shot final drain check does (issue #287). The
     *                                                                    second is readyOnly: the scaler requests the ready
     *                                                                    gauge only (issue #318), the drain check the full
     *                                                                    pending reading (ready + unacked, #308). Injected so
     *                                                                    tests can fake it without HTTP; when absent, scaling
     *                                                                    and the one-shot final depth check never fire.
     * @param  ?string  $probeDirectory  Probes directory whose fleet drain
     *                                   marker ({@see ProbeStatefile::signalDrain()}) defers recycling
     *                                   clean-exited slots while a prestop drain is in flight; null
     *                                   (tests, or a supervisor built without the probes config)
     *                                   never defers.
     * @param  ?string  $artisanPath  Absolute path to the artisan entry script
     *                                (the Laravel base path's artisan). The command resolves it
     *                                via the application so children spawn correctly no matter
     *                                what the supervisor's working directory is; null (direct
     *                                constructions, tests) keeps the cwd-relative `artisan`
     *                                fallback.
     */
    public function __construct(
        private readonly array $plan,
        private readonly int $workers,
        private readonly int $maxRestarts,
        private readonly int $baseBackoffSeconds,
        private readonly ?\Closure $processFactory = null,
        private readonly array $options = [],
        private readonly ?int $minWorkers = null,
        private readonly ?int $maxWorkers = null,
        private readonly float $scaleCooldownSeconds = 3.0,
        private readonly int $scaleIdleSeconds = 30,
        private readonly bool $stopWhenEmpty = false,
        private readonly bool $once = false,
        private readonly ?\Closure $depthCallback = null,
        private readonly ?string $probeDirectory = null,
        private readonly ?string $artisanPath = null,
    ) {
        $this->initialWorkers = $this->maxWorkers !== null
            ? min($this->workers, $this->maxWorkers)
            : $this->workers;
        $this->scalePolicy = $this->maxWorkers !== null
            ? new WorkScalePolicy($this->minWorkers ?? 1, $this->maxWorkers, $this->scaleCooldownSeconds, $this->scaleIdleSeconds)
            : null;
    }

    /**
     * Build one child command per plan entry × worker, with worker indexes
     * numbered across the full child list.
     *
     * The worker index is passed via the RABBIT_RS_WORKER_INDEX environment
     * variable (see {@see workerEnvironment()}) rather than as a CLI option,
     * because `queue:work` is Laravel's built-in command and Symfony Console
     * rejects unknown options. The `--name` option (recognised by `queue:work`) is
     * set to a unique value so the worker name appears in logs and metrics.
     *
     * Worker options (timeout, tries, memory, max-jobs, max-time) are
     * propagated when set; null-valued options are omitted.
     *
     * @return list<list<string>>
     */
    public function buildChildCommands(): array
    {
        $commands = [];
        $index = 0;
        foreach ($this->plan as $entry) {
            for ($worker = 0; $worker < $this->initialWorkers; $worker++) {
                $commands[] = $this->childCommand($index, $entry);
                $index++;
            }
        }

        return $commands;
    }

    /**
     * @param  WorkPlanEntry  $entry
     * @return list<string>
     */
    private function childCommand(int $workerIndex, array $entry): array
    {
        // The connection is `queue:work`'s positional argument (Laravel's
        // WorkCommand signature is `queue:work {connection?}`): passing it as
        // an option would be rejected by Symfony Console.
        //
        // The artisan script is referenced absolutely when the command injected
        // the app base path: a supervisor launched from a foreign working
        // directory (systemd unit, container entrypoint) would otherwise make
        // every child die instantly with "Could not open input file: artisan".
        $cmd = [
            PHP_BINARY,
            $this->artisanPath ?? 'artisan',
            'queue:work',
            $entry['connection'],
            '--queue='.implode(',', $entry['queues']),
            '--name=worker-'.$workerIndex,
        ];

        foreach (self::PROPAGATED_OPTIONS as $opt) {
            $value = $this->options[$opt] ?? null;
            if ($value !== null) {
                $cmd[] = "--{$opt}={$value}";
            }
        }

        if ($this->once) {
            $cmd[] = '--once';
        }

        if ($this->stopsWhenEmpty()) {
            $cmd[] = '--stop-when-empty';
        }

        return $cmd;
    }

    /**
     * Returns the environment variable name used to pass the worker index.
     */
    public static function workerEnv(): string
    {
        return self::WORKER_ENV;
    }

    /**
     * Whether the once mode (one-shot supervision) is active: children run
     * once (`--once` and/or `--stop-when-empty` propagated to the child) and
     * are never recycled or restarted; the supervisor exits once every child
     * has terminated, propagating the highest child exit status.
     */
    private function isOneShot(): bool
    {
        return $this->once || $this->stopsWhenEmpty();
    }

    private function stopsWhenEmpty(): bool
    {
        return $this->stopWhenEmpty || (bool) ($this->options['stop-when-empty'] ?? false);
    }

    /**
     * Returns the environment variables to set when spawning the given worker.
     *
     * @return array<string, string>
     */
    public function workerEnvironment(int $workerIndex): array
    {
        return [self::WORKER_ENV => (string) $workerIndex];
    }

    public function shouldRestart(int $currentRestarts): bool
    {
        return $currentRestarts < $this->maxRestarts;
    }

    public function backoffSeconds(int $currentRestarts): int
    {
        $seconds = $this->baseBackoffSeconds * (2 ** $currentRestarts);

        return min($seconds, 60);
    }

    /**
     * Starts the supervisor loop. Each child runs queue:work with its plan
     * entry's connection and queues. On signal SIGTERM/SIGINT, children are
     * stopped gracefully. A clean child exit (exit code 0, e.g. --max-jobs
     * recycling) restarts the child immediately and resets its crash budget;
     * a non-zero exit is a crash: the child is restarted with backoff until
     * maxRestarts is reached.
     *
     * Once mode ({@see isOneShot()}): exited children are never recycled; the
     * supervisor exits when the fleet drains, after a final depth check that
     * may re-arm the initial fleet when the management API still reports work.
     *
     * Auto-scaling (a maxWorkers bound plus an injected depth callback):
     * admission scales the fleet up per connection while the depth outpaces
     * the live workers, respecting the policy's cooldown and shift bounds.
     *
     * When ext-pcntl is not available and a single child is configured, the
     * child runs in the foreground without forking ({@see runInline()}); no
     * pcntl function is needed on that path.
     *
     * @throws SupervisorException when ext-pcntl is not available and more
     *                             than one child is configured
     */
    public function run(): int
    {
        if (! $this->canFork()) {
            $children = $this->buildChildCommands();
            if (count($children) === 1) {
                return $this->runInline($children);
            }

            throw new SupervisorException('ext-pcntl is required to supervise multiple workers. Install ext-pcntl or target a single connection.');
        }

        return $this->isOneShot() ? $this->runOneShot() : $this->runSupervised();
    }

    /**
     * Whether ext-pcntl is available for forking child processes.
     *
     * Overridden by test subclasses to simulate the absence of pcntl.
     */
    protected function canFork(): bool
    {
        return function_exists('pcntl_fork');
    }

    /**
     * Run a single child in the foreground without forking.
     *
     * Fallback for PHP builds without ext-pcntl (e.g. Windows): the child
     * process runs inline and the supervisor blocks until it exits, keeping
     * the same backoff and max-restarts semantics as the forking path.
     * Without pcntl there is no graceful signal handling: the default signal
     * disposition terminates the supervisor, leaving the child to stop on
     * its own.
     *
     * @param  list<list<string>>  $children  Exactly one child command.
     */
    private function runInline(array $children): int
    {
        $restarts = 0;
        $process = $this->startProcess(0, $children[0]);

        while (true) {
            $process->wait();

            if (! $this->isCleanExit($process)) {
                $this->reportNonCleanExit(0, $process);
            }

            if ($this->isOneShot()) {
                // Once mode: the child's exit is terminal, its status is the
                // supervisor's.
                return $process->getExitCode() ?? self::EXIT_CLEAN;
            }

            if ($this->isCleanExit($process)) {
                // Planned recycling (e.g. --max-jobs reached): reset the
                // crash budget and restart immediately, without backoff.
                $restarts = 0;
                $process = $this->startProcess(0, $children[0]);

                continue;
            }

            if (! $this->shouldRestart($restarts)) {
                return self::EXIT_MAX_RESTARTS;
            }

            sleep($this->backoffSeconds($restarts));
            $restarts++;
            $process = $this->startProcess(0, $children[0]);
        }
    }

    /**
     * Whether the child exited cleanly (planned recycling, e.g. --max-jobs
     * or --max-time reached): exit code 0. A clean exit resets the crash
     * budget and restarts immediately; only non-zero exits are treated as
     * crashes and consume the restart budget with backoff.
     */
    private function isCleanExit(Process $process): bool
    {
        return $process->getExitCode() === self::EXIT_CLEAN;
    }

    /**
     * Registers the SIGTERM/SIGINT handlers that flip the shutdown flag.
     *
     * @return \Closure(): bool the shared shutdown flag getter
     */
    private function installSignalHandlers(): \Closure
    {
        $shutdown = false;
        $signalHandler = static function () use (&$shutdown): void {
            $shutdown = true;
        };

        pcntl_async_signals(true);
        pcntl_signal(SIGTERM, $signalHandler);
        pcntl_signal(SIGINT, $signalHandler);

        return static function () use (&$shutdown): bool {
            return $shutdown;
        };
    }

    /**
     * Spawns the initial fleet: initialWorkers children per plan entry,
     * indexed by the monotonic allocator.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function spawnInitialChildren(array &$slots): void
    {
        foreach (array_keys($this->plan) as $entryIndex) {
            $this->spawnEntryChildren($slots, (int) $entryIndex);
        }
    }

    /**
     * Spawns the initial fleet of ONE plan entry under fresh, never-reused
     * indexes (the once-mode re-arm unit — issue #317).
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function spawnEntryChildren(array &$slots, int $entryIndex): void
    {
        for ($i = 0; $i < $this->initialWorkers; $i++) {
            $this->spawnSlot($slots, $entryIndex);
        }
    }

    /**
     * Spawns one child for a plan entry under a fresh, never-reused index.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function spawnSlot(array &$slots, int $entryIndex): int
    {
        $index = $this->nextWorkerIndex++;
        $slots[$index] = [
            'process' => $this->startProcess($index, $this->childCommand($index, $this->plan[$entryIndex])),
            'entry' => $entryIndex,
            'restarts' => 0,
            'restartAt' => 0.0,
            'stopping' => false,
            'stoppingAt' => 0.0,
        ];

        return $index;
    }

    /**
     * @return array<int, ScaleState> one per plan entry, keyed by entry index
     */
    private function newScaleStates(): array
    {
        $states = [];
        foreach (array_keys($this->plan) as $entryIndex) {
            $states[(int) $entryIndex] = new ScaleState;
        }

        return $states;
    }

    /**
     * @return array<int, EntryState> once-mode drain bookkeeping per plan
     *                                entry (issue #317: the re-arm budget,
     *                                its progress signals, and the drain
     *                                convergence window are per connection)
     */
    private function newEntryStates(): array
    {
        $states = [];
        foreach (array_keys($this->plan) as $entryIndex) {
            $states[(int) $entryIndex] = [
                'reArms' => 0,
                'lastDepth' => 0,
                'cleanExits' => 0,
                'closed' => false,
                'sawWork' => false,
                'convergenceDeadline' => 0.0,
                'convergencePollAt' => 0.0,
            ];
        }

        return $states;
    }

    /**
     * Whether auto-scaling is active: a max-workers bound and a depth source
     * are both required; anything less leaves the fleet static.
     */
    private function scalingEnabled(): bool
    {
        return $this->scalePolicy !== null && $this->depthCallback !== null;
    }

    /**
     * Pending depth of ONE plan entry's connection: the per-connection
     * gauge from the depth callback, or -1 when that connection's lookup
     * failed (inconclusive). The once-mode drain bookkeeping is per
     * connection (issue #317): a crashing connection's re-arm budget must
     * not be renewed or consumed by another connection's progress.
     */
    private function pendingDepthFor(int $entryIndex, bool $fresh = false): int
    {
        $depthCallback = $this->depthCallback;
        if ($depthCallback === null) {
            return 0;
        }

        $depths = $depthCallback($fresh);
        $depth = $depths[$this->plan[$entryIndex]['connection']] ?? null;

        return is_int($depth) ? $depth : -1;
    }

    /**
     * Seconds the per-entry drain check keeps polling the depth after it
     * saw a fresh zero (hook overridable by tests). See
     * {@see DRAIN_CONVERGENCE_SECONDS}.
     */
    protected function drainConvergenceSeconds(): float
    {
        return self::DRAIN_CONVERGENCE_SECONDS;
    }

    /**
     * Resolves one empty-slots plan entry's drain state for the current
     * loop tick: re-arms its fleet while work remains and its own budget
     * allows, retries an inconclusive depth within the same budget, waits
     * out the drain convergence window, or closes it when the budget burns
     * out without progress. Returns true when the entry needs no further
     * supervision (drained, or closed — issue #317). A gauge that never
     * read positive during this supervisor's life skips the convergence
     * window entirely — there is no in-flight work for it to catch
     * (issue #319).
     *
     * Non-blocking by design (issue #317): the convergence wait is deadline
     * state on the entry, not a sleep, so the loop keeps supervising the
     * other connections meanwhile.
     *
     * @param  array<int, ChildSlot>  $slots
     * @param  array<int, EntryState>  $entryStates
     */
    private function settleEntry(int $entryIndex, array &$slots, array &$entryStates, float $now, \Closure $isShutdown): bool
    {
        $state = $entryStates[$entryIndex];

        $pending = $this->pendingDepthFor($entryIndex);
        if ($pending > 0) {
            // The gauge read positive: this connection demonstrably held
            // work during this supervisor's life (issue #319).
            $state['sawWork'] = true;
        }

        if ($pending === 0) {
            // The memoized read can be a stale 0 or a memoized failed probe:
            // re-probe uncached before concluding the entry is drained (#287).
            $pending = $this->pendingDepthFor($entryIndex, fresh: true);
            if ($pending > 0) {
                $state['sawWork'] = true;
            }
        }

        if ($pending === 0 && ! $state['sawWork']) {
            // The gauge never read positive during this supervisor's life:
            // the queue was empty since boot, so nothing can have been
            // claimed and hidden from the gauge — the #308 convergence
            // window has nothing to catch. Conclude drained immediately
            // (issue #319).
            $entryStates[$entryIndex] = $state;

            return true;
        }

        if ($pending === 0) {
            // The ready gauge hits 0 while the fleet's in-flight window is
            // still unacked: the broker requeues it seconds after the
            // consumers leave and quorum gauges lag. Poll fresh for a
            // bounded window before concluding drained (#308) — per entry
            // and without parking the loop (#317). A deadline of 0.0 means
            // the window has not started yet.
            if ($state['convergenceDeadline'] === 0.0) {
                $state['convergenceDeadline'] = $now + $this->drainConvergenceSeconds();
                $entryStates[$entryIndex] = $state;
            }

            if ($now >= $state['convergencePollAt']) {
                $state['convergencePollAt'] = $now + self::DRAIN_CONVERGENCE_POLL_SECONDS;
                $entryStates[$entryIndex] = $state;
                $pending = $this->pendingDepthFor($entryIndex, fresh: true);
            }

            if ($pending !== 0) {
                // Work came back inside the window: leave the re-arm
                // decision below to handle it with a clean slate.
                $state['convergenceDeadline'] = 0.0;
                $entryStates[$entryIndex] = $state;
            } elseif ($now < $state['convergenceDeadline']) {
                if (! $isShutdown()) {
                    return false;
                }
            }
        }

        if ($pending > 0
            && ($state['reArms'] < self::MAX_ONE_SHOT_REARMS
                || $state['cleanExits'] > 0
                || $pending < $state['lastDepth'])) {
            $state['reArms']++;
            $state['lastDepth'] = $pending;
            $state['cleanExits'] = 0;
            $state['closed'] = false;
            $state['convergenceDeadline'] = 0.0;
            $entryStates[$entryIndex] = $state;
            $this->spawnEntryChildren($slots, $entryIndex);

            return false;
        }

        if ($pending < 0 && $state['reArms'] < self::MAX_ONE_SHOT_REARMS) {
            // Every lookup failed for this connection: inconclusive, retry
            // within the same bounded budget instead of reporting it drained.
            $state['reArms']++;
            $state['cleanExits'] = 0;
            $entryStates[$entryIndex] = $state;

            return false;
        }

        if ($pending !== 0) {
            // The budget burned out without this connection showing progress
            // (crash loop, or a gauge that never converges): the entry is
            // closed — no further re-arms and no further scaler admissions
            // for it (issue #317).
            $state['closed'] = true;
            $entryStates[$entryIndex] = $state;
        }

        return true;
    }

    /**
     * Once mode: every child runs exactly once and is never restarted — a
     * clean exit removes its slot, a crash is remembered as the command's
     * exit status without touching the other children. When a connection's
     * fleet drains, a final depth check re-arms that connection's initial
     * fleet while work remains on its queues. Each plan entry carries its
     * OWN re-arm budget, renewed only by that connection's progress (a
     * clean child exit, or a decreasing gauge) — issue #317: the budget used
     * to be global, so a healthy connection's clean exits kept renewing a
     * crashing connection's re-arms and the fan-out supervisor spawn-stormed
     * forever. The absolute cap then only binds an entry that produces
     * neither clean exits nor a decreasing gauge; a closed entry receives no
     * further re-arms and no further scaler admissions. Without a depth
     * source, or once every entry stops progressing, the supervisor returns
     * with the highest child exit status. On SIGTERM/SIGINT, children are
     * stopped gracefully and the command exits clean.
     */
    private function runOneShot(): int
    {
        $isShutdown = $this->installSignalHandlers();

        $slots = [];
        $this->spawnInitialChildren($slots);

        $maxExit = null;
        $entryStates = $this->newEntryStates();
        $scaleStates = $this->newScaleStates();
        $lastScalePass = 0.0;

        while (! $isShutdown()) {
            $now = microtime(true);

            foreach (array_keys($slots) as $index) {
                $slot = $slots[$index];

                if ($slot['process']->isRunning()) {
                    continue;
                }

                // Once mode: every exit is terminal for its slot; a crashed
                // child's status fails the command instead of recycling.
                $exit = $slot['process']->getExitCode() ?? self::EXIT_CLEAN;
                $maxExit = $maxExit === null ? $exit : max($maxExit, $exit);
                unset($slots[$index]);

                if ($exit !== self::EXIT_CLEAN) {
                    $this->reportNonCleanExit($index, $slot['process']);
                }

                // A clean exit means this entry's child consumed a job —
                // observed progress that renews THIS entry's re-arm budget
                // (issue #317: never another connection's).
                if ($exit === self::EXIT_CLEAN && isset($entryStates[$slot['entry']])) {
                    $entryStates[$slot['entry']]['cleanExits']++;
                }
            }

            $allSettled = true;
            foreach (array_keys($this->plan) as $entryIndex) {
                $entryIndex = (int) $entryIndex;

                if ($this->liveCount($slots, $entryIndex) > 0) {
                    $allSettled = false;

                    continue;
                }

                if (! $this->settleEntry($entryIndex, $slots, $entryStates, $now, $isShutdown)) {
                    $allSettled = false;
                }
            }

            if ($allSettled) {
                break;
            }

            if ($this->scalingEnabled() && $now - $lastScalePass >= $this->scaleCooldownSeconds) {
                $lastScalePass = $now;
                $this->runScalePass($now, $slots, $scaleStates, admitOnly: true, entryStates: $entryStates);
            }

            usleep(100_000);
        }

        if ($isShutdown()) {
            $this->stopAllSlots($slots);

            return self::EXIT_CLEAN;
        }

        return $maxExit ?? self::EXIT_CLEAN;
    }

    /**
     * Long-running supervision: children are recycled on clean exit and
     * restarted with backoff on crash; the loop also runs the scaling passes
     * when auto-scaling is configured.
     */
    private function runSupervised(): int
    {
        $isShutdown = $this->installSignalHandlers();

        $slots = [];
        $this->spawnInitialChildren($slots);

        $scaleStates = $this->newScaleStates();
        $lastScalePass = 0.0;

        while (! $isShutdown()) {
            $now = microtime(true);

            foreach (array_keys($slots) as $index) {
                $slot = $slots[$index];

                if ($slot['process']->isRunning()) {
                    // A downscaled child that outlives its SIGTERM grace
                    // period gets SIGKILLed (it may be parked in a blocking
                    // native call that never wakes for the signal).
                    if ($slot['stopping'] && $now - $slot['stoppingAt'] > self::STOP_ESCALATION_SECONDS) {
                        $this->killSlot($slot['process']);
                    }

                    continue;
                }

                if ($slot['stopping']) {
                    // The released child exited: remove the slot without
                    // touching the crash budget — downscaling is not a crash.
                    unset($slots[$index]);

                    continue;
                }

                $exit = $this->superviseDeadSlot($index, $slots, $now);
                if ($exit !== null) {
                    return $exit;
                }
            }

            if ($this->scalingEnabled() && $now - $lastScalePass >= $this->scaleCooldownSeconds) {
                $lastScalePass = $now;
                $this->runScalePass($now, $slots, $scaleStates, admitOnly: false);
            }

            usleep(100_000);
        }

        $this->stopAllSlots($slots);

        return self::EXIT_CLEAN;
    }

    /**
     * One scaling pass: samples the per-connection depths through the
     * injected callback and applies the scale policy per plan entry. Depth
     * entries that are null (no management url, failed request) are skipped
     * silently, leaving that connection static.
     *
     * In one-shot mode the pass is admission-only: children self-terminate,
     * so no signals are ever sent. In long-running mode a Stop decision
     * releases the idlest children of the connection.
     *
     * @param  array<int, ChildSlot>  $slots
     * @param  array<int, ScaleState>  $scaleStates
     * @param  array<int, EntryState>  $entryStates  once-mode drain state:
     *                                               a closed entry (re-arm
     *                                               budget burned out without
     *                                               progress, issue #317)
     *                                               receives no admission
     */
    private function runScalePass(float $now, array &$slots, array $scaleStates, bool $admitOnly, array $entryStates = []): void
    {
        $depthCallback = $this->depthCallback;
        if ($depthCallback === null || $this->scalePolicy === null) {
            return;
        }

        // The scaler admits on the READY gauge only (second positional arg):
        // the summed drain gauge includes this fleet's own unacked window, so
        // every burst used to scale to max-workers for work that was already
        // claimed (issue #318). The drain check keeps the summed reading.
        $depths = $depthCallback(false, true);

        foreach (array_keys($this->plan) as $entryIndex) {
            $entryIndex = (int) $entryIndex;
            $entry = $this->plan[$entryIndex];
            $depth = $depths[$entry['connection']] ?? null;
            if ($depth === null) {
                continue;
            }

            if ($admitOnly && ($entryStates[$entryIndex]['closed'] ?? false)) {
                continue;
            }

            // One release at a time per connection: re-signaling a child
            // stuck in its graceful shutdown would keep pushing the SIGKILL
            // escalation forward, and walking the fleet below its floor
            // before the previous release lands is never wanted.
            if ($this->hasPendingRelease($slots, (int) $entryIndex)) {
                continue;
            }

            $action = $this->scalePolicy->decide(
                $now,
                (int) $depth,
                $this->liveCount($slots, (int) $entryIndex),
                $scaleStates[(int) $entryIndex],
            );

            for ($i = 0; $i < $action['up']; $i++) {
                $this->spawnSlot($slots, (int) $entryIndex);
            }

            if (! $admitOnly && $action['down'] > 0) {
                $this->releaseIdleSlots($slots, (int) $entryIndex, $action['down'], $now);
            }
        }
    }

    /**
     * Whether a downscaled child of one plan entry has not exited yet.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function hasPendingRelease(array $slots, int $entryIndex): bool
    {
        foreach ($slots as $slot) {
            if ($slot['entry'] === $entryIndex && $slot['stopping']) {
                return true;
            }
        }

        return false;
    }

    /**
     * Releases the idlest children of one plan entry: the highest-index live
     * slots receive a NON-BLOCKING SIGTERM and their slot is marked stopping;
     * the poll loop observes the exit and removes the slot. Deliberately not
     * `Process::stop(10, ...)`, which would freeze the supervision loop for
     * up to 10 s per child — the loop must keep polling.
     *
     * Caveat (blocking native calls freeze signal handlers): with a
     * `block_for > 0` driver config, a child parked inside the extension's
     * blocking `next()` may not observe SIGTERM promptly; run auto-scaling
     * with `block_for=0` (the default) so released children exit promptly.
     * A child that outlives the grace period is escalated to SIGKILL
     * ({@see STOP_ESCALATION_SECONDS}).
     *
     * Requires ext-posix for `posix_kill`, which ships alongside ext-pcntl
     * on the platforms the forking path supports (same requirement as
     * Laravel Horizon); without it the fleet is left as is.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function releaseIdleSlots(array &$slots, int $entryIndex, int $count, float $now): void
    {
        if (! function_exists('posix_kill')) {
            return;
        }

        $victims = [];
        foreach ($slots as $index => $slot) {
            if ($slot['entry'] === $entryIndex && $slot['process']->isRunning()) {
                $victims[] = $index;
            }
        }

        rsort($victims);
        $victims = array_slice($victims, 0, $count);

        foreach ($victims as $index) {
            $this->signalSlotStop($slots, $index, $now);
        }
    }

    /**
     * Sends one child the non-blocking stop signal: SIGTERM via posix_kill,
     * with the slot marked stopping so the poll loop's escalation deadline
     * ({@see STOP_ESCALATION_SECONDS}, {@see killSlot()}) starts now.
     *
     * Returns false when the child cannot be signaled — it exited between
     * the poll and the signal — leaving the slot to the regular clean-exit
     * path.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function signalSlotStop(array &$slots, int $index, float $now): bool
    {
        $slot = $slots[$index];
        $pid = $slot['process']->getPid();
        if ($pid === null || ! posix_kill($pid, SIGTERM)) {
            return false;
        }

        $slot['stopping'] = true;
        $slot['stoppingAt'] = $now;
        $slots[$index] = $slot;

        return true;
    }

    /**
     * Sends SIGKILL to one running child (escalation path).
     */
    private function killSlot(Process $process): void
    {
        $pid = $process->getPid();
        if ($pid !== null && function_exists('posix_kill')) {
            posix_kill($pid, SIGKILL);
        }
    }

    /**
     * Number of running children of one plan entry (children waiting out a
     * crash backoff are not consuming yet and do not count as live).
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function liveCount(array $slots, int $entryIndex): int
    {
        $live = 0;
        foreach ($slots as $slot) {
            if ($slot['entry'] === $entryIndex && $slot['process']->isRunning()) {
                $live++;
            }
        }

        return $live;
    }

    /**
     * Handles one dead child slot: recycles a clean exit immediately (crash
     * budget reset), restarts a crashed child once its backoff window has
     * elapsed, or schedules the next backoff. Returns EXIT_MAX_RESTARTS when
     * a crashed child exhausted its restart budget (all children stopped),
     * null when supervision continues.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function superviseDeadSlot(int $index, array &$slots, float $now): ?int
    {
        $slot = $slots[$index];

        if ($this->isCleanExit($slot['process'])) {
            if ($this->drainRequested()) {
                // A prestop drain is in flight: the hook signaled the fleet
                // and is waiting for quiescence. Recycling here would
                // respawn a consumer under a fresh PID (new statefile) while
                // the hook reports success. Defer the recycle: this dead
                // slot is re-examined on every tick, and restarts through
                // this same path once the hook clears its marker.
                return null;
            }

            // Planned recycling (e.g. --max-jobs reached): reset the
            // crash budget and restart immediately, without backoff.
            $slot['restarts'] = 0;
            $slots[$index] = $this->restartSlot($index, $slot);
        } elseif ($slot['restartAt'] !== 0.0) {
            // A restart is already scheduled for this worker: wait for
            // its backoff window to elapse, then restart it. The other
            // children keep being supervised in the meantime.
            if ($now >= $slot['restartAt']) {
                $slot['restartAt'] = 0.0;
                $slots[$index] = $this->restartSlot($index, $slot);
            }
        } else {
            // First observation of this crash (the backoff-wait branch above
            // only re-visits an already-reported one).
            $this->reportNonCleanExit($index, $slot['process']);

            if (! $this->shouldRestart($slot['restarts'])) {
                $this->stopAllSlots($slots);

                return self::EXIT_MAX_RESTARTS;
            }

            // Schedule the restart with its backoff; the loop keeps
            // polling the other children meanwhile (non-blocking backoff).
            $slot['restartAt'] = $now + $this->backoffSeconds($slot['restarts']);
            $slot['restarts']++;
            $slots[$index] = $slot;
        }

        return null;
    }

    /**
     * Whether a prestop drain is currently in flight: the probe hook sets a
     * marker file in the probes directory for its whole bounded wait ({@see
     * ProbeStatefile::drainSignaled()}) and the recycle path defers
     * clean-exit restarts while it exists. A null probe directory never
     * defers.
     */
    private function drainRequested(): bool
    {
        return $this->probeDirectory !== null
            && ProbeStatefile::drainSignaled($this->probeDirectory);
    }

    /**
     * Restarts one slot's child in place: same worker index and plan entry,
     * fresh process.
     *
     * @param  ChildSlot  $slot
     * @return ChildSlot
     */
    private function restartSlot(int $index, array $slot): array
    {
        $slot['process'] = $this->startProcess($index, $this->childCommand($index, $this->plan[$slot['entry']]));

        return $slot;
    }

    /**
     * Stops the whole fleet on the supervisor's own shutdown paths: every
     * running child receives a NON-BLOCKING SIGTERM and the loop below waits
     * out ONE shared grace period for the fleet (polling, like the
     * supervision loop), escalating the stragglers to SIGKILL via
     * {@see killSlot()}. Deliberately not `Process::stop(10, ...)`, which
     * would park the shutdown for up to 10 s per child, serially — the same
     * rationale as the scale-down path ({@see releaseIdleSlots()}): signal
     * everything first, then escalate only the children that outlive the
     * grace period.
     *
     * Caveat (blocking native calls freeze signal handlers): with a
     * `block_for > 0` driver config, a child parked inside the extension's
     * blocking `next()` may not observe SIGTERM promptly; run the supervisor
     * with `block_for=0` (the default) so children exit promptly. SIGKILL
     * still guarantees the exit at the deadline.
     *
     * Requires ext-posix for `posix_kill`, which ships alongside ext-pcntl
     * on the platforms the forking path supports (same requirement as
     * Laravel Horizon); without it the fleet is left as is.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function stopAllSlots(array $slots): void
    {
        if (! function_exists('posix_kill')) {
            return;
        }

        $now = microtime(true);
        foreach (array_keys($slots) as $index) {
            if ($slots[$index]['process']->isRunning()) {
                $this->signalSlotStop($slots, $index, $now);
            }
        }

        // One shared grace window for the whole fleet — concurrent, not the
        // per-child serial 10 s of Process::stop.
        $deadline = $now + self::STOP_ESCALATION_SECONDS;
        while (microtime(true) < $deadline && $this->anySlotRunning($slots)) {
            usleep(100_000);
        }

        foreach ($slots as $slot) {
            if ($slot['process']->isRunning()) {
                $this->killSlot($slot['process']);
            }
        }
    }

    /**
     * Whether any child slot is still running.
     *
     * @param  array<int, ChildSlot>  $slots
     */
    private function anySlotRunning(array $slots): bool
    {
        foreach ($slots as $slot) {
            if ($slot['process']->isRunning()) {
                return true;
            }
        }

        return false;
    }

    /**
     * A worker died on a non-clean exit: surface it loudly. Issue #310 — a
     * misconfigured child (e.g. a broken env JSON value) used to die silently
     * because the supervisor never emitted its stderr anywhere.
     */
    private function reportNonCleanExit(int $workerIndex, Process $process): void
    {
        $exit = $process->getExitCode() ?? self::EXIT_CLEAN;
        Log::error("rabbit-rs: worker exited with status {$exit}", [
            'worker_index' => $workerIndex,
            'stderr' => trim($process->getErrorOutput()),
        ]);
    }

    /**
     * @param  list<string>  $command  The child command for this worker index.
     */
    private function startProcess(int $workerIndex, array $command): Process
    {
        if ($this->processFactory !== null) {
            $process = ($this->processFactory)($workerIndex);
        } else {
            $process = new Process(
                $command,
                null,
                $this->workerEnvironment($workerIndex),
            );
        }
        $pauseSignal = new PauseSignal;
        $process->start(static function (string $type, string $chunk) use ($pauseSignal, $workerIndex): void {
            if ($type !== Process::ERR) {
                return;
            }
            $pauseSignal->feed($chunk, static function (array $event) use ($workerIndex): void {
                $context = ['worker_index' => $workerIndex, ...$event];
                try {
                    Log::error('rabbit-rs: reliable TTL subscription paused', $context);
                } catch (\Throwable) {
                    try {
                        error_log('rabbit-rs: reliable TTL subscription paused '.json_encode($context));
                    } catch (\Throwable) {
                        // The worker's native snapshot remains available if both log sinks fail.
                    }
                }
            });
        });

        return $process;
    }
}
