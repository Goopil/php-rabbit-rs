# PHP Quality Tooling Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Enforce PHPStan level 8 + `thecodingmachine/phpstan-strict-rules` and Rector upgrade/downgrade guards on `packages/laravel-queue`, fixing all real findings with type-only changes.

**Architecture:** Mirror the `Goopil/laravel-redis-sentinel` setup: strict PHPStan with two documented architecture-level ignores, Rector version-based set pinned to the PHP 8.2 floor plus a downgrade check that is currently the only automated proof of that floor (CI tests PHP 8.4–8.6 only). Wire both into the existing `php-analysis` CI job.

**Tech Stack:** PHPStan 2 + thecodingmachine/phpstan-strict-rules 2 + phpstan/extension-installer, Rector 2, Composer scripts, GitHub Actions.

**Spec:** `docs/plans/2027-01-02-php-quality-tooling-design.md` (this branch; counts were re-measured on the current main after the reliable-TTL merge: 63 findings, 47 covered by the two documented ignores, **16 real ones** to fix — the design doc says 14, it gets updated in Task 5).

## Global Constraints

- All repository artifacts in English (code comments, composer scripts, CI step names, commit messages).
- Zero baseline file, zero inline `@phpstan-ignore` / inline `@var` suppressions in `src/`.
- Native types on every edit; behavior-preserving only (no user-visible change).
- `packages/laravel-queue/composer.json` keeps the existing `analyse` script name (CI calls it).
- `phpstan.neon` paths stay `src` + `config`; `phpstan-bootstrap.php` unchanged.
- Conventional Commits (Release Please parses them): this change is `chore(quality)` — it must not trigger a version bump.

## Review Focus

- `PauseSignal` regex field access: offsets 7/8 are optional regex groups; the outer condition already `isset`-checks them, so the fix must repeat the guard without weakening the `version=2` contract (expect: `version=2` lines always carry `cause` + `message_id_sha256`).
- `WorkerSupervisor` entry states: `$entryStates[$slot['entry']]['cleanExits']++` auto-vivifies a partial `array{cleanExits: int}` state that would later crash `settleEntry` on missing `reArms`; the isset guard must skip the increment instead of creating the partial state.
- `RabbitMqStatusCommand` JSON: `json_encode` returning `false` would currently crash `explode` with a TypeError; `JSON_THROW_ON_ERROR` swaps it for a clear exception on the same unreachable-with-sane-config path (house pattern: `ProbeStatefile.php:229`).
- Horizon `event()`: no parent method exists in framework 12 or 13 (verified: `Queue::event` replaced by `raiseJobQueuedEvent`), so narrowing `object $event` to the four Horizon event classes cannot break the override.
- Rector readonly rules (`ReadOnlyClassRector`, `ReadOnlyPropertyRector`): accepted only if the full Pest suite stays green; otherwise skipped in `rector.php` with a comment (decision rule from the design doc).

---

### Task 1: Composer dependencies and scripts

**Files:**
- Modify: `packages/laravel-queue/composer.json`

**Interfaces:**
- Produces: composer scripts `analyse` (existing), `rector`, `rector:check`, `rector:downgrade`; dev deps `phpstan/extension-installer ^1.4`, `thecodingmachine/phpstan-strict-rules ^2.0`, `rector/rector ^2.0`.

- [ ] **Step 1: Add dev dependencies and plugin trust**

In `packages/laravel-queue/composer.json`:
- `require-dev`: add `phpstan/extension-installer: "^1.4"`, `thecodingmachine/phpstan-strict-rules: "^2.0"`, `rector/rector: "^2.0"` (sorted).
- `config.allow-plugins`: add `"phpstan/extension-installer": true`.

These are already installed in the worktree vendor from the measurement pass; ensure `composer.json` matches `composer install` state (run `composer install` after editing if needed).

- [ ] **Step 2: Add the three rector scripts**

In `composer.json` `scripts`, mirroring the reference repo's shape, keeping `analyse`/`lint`/`test` untouched:

```json
"rector": ["@php vendor/bin/rector process src --config rector.php --no-progress-bar"],
"rector:check": ["@php vendor/bin/rector process src --dry-run --config rector.php --no-progress-bar"],
"rector:downgrade": ["@php vendor/bin/rector process src --clear-cache --config rector-downgrade.php --no-progress-bar"]
```

- [ ] **Step 3: Verify**

Run: `cd packages/laravel-queue && composer validate --strict`
Expected: valid, no warnings.

### Task 2: PHPStan level 8 + documented ignores

**Files:**
- Modify: `packages/laravel-queue/phpstan.neon`

**Interfaces:**
- Produces: analysis config that reports exactly the 16 real findings (all non-`thecodingmachine.*` identifiers) and zero `thecodingmachine.*` findings.

- [ ] **Step 1: Raise the level and add the ignores**

```neon
parameters:
    level: 8
    paths:
        - src
        - config
    bootstrapFiles:
        - phpstan-bootstrap.php
    ignoreErrors:
        # The driver's architecture is built on catch-and-continue: teardown
        # paths (pool close, statefile writes, canary DLQ teardown) and the
        # probe/telemetry contract must never let a secondary failure break
        # the queue flow — close/logging errors are swallowed by design so the
        # original failure or the job itself is preserved. Same rationale as
        # the reference setup in goopil/laravel-redis-sentinel.
        -
            identifier: thecodingmachine.exceptionMustBeRethrown
        -
            identifier: thecodingmachine.emptyCatch
```

- [ ] **Step 2: Verify the ignore set is exact**

Run: `cd packages/laravel-queue && vendor/bin/phpstan analyse --no-progress --memory-limit=1G --error-format=raw | grep -c "identifier="`
Expected: `16` — and no line matches `identifier=thecodingmachine`.

### Task 3: Fix the 16 real findings (type-only)

**Files:**
- Modify: `packages/laravel-queue/src/Connectors/RabbitMqConnector.php`
- Modify: `packages/laravel-queue/src/Console/DoctorProbe.php`
- Modify: `packages/laravel-queue/src/Console/RabbitMqDoctorCommand.php`
- Modify: `packages/laravel-queue/src/Console/RabbitMqProbeCommand.php`
- Modify: `packages/laravel-queue/src/Console/RabbitMqStatusCommand.php`
- Modify: `packages/laravel-queue/src/Console/RabbitMqTopologyCommand.php`
- Modify: `packages/laravel-queue/src/Console/RabbitMqWorkCommand.php`
- Modify: `packages/laravel-queue/src/Console/WorkerSupervisor.php`
- Modify: `packages/laravel-queue/src/Horizon/RabbitMqQueue.php`
- Modify: `packages/laravel-queue/src/RabbitMqServiceProvider.php`
- Modify: `packages/laravel-queue/src/Support/PauseSignal.php`

**Interfaces:**
- Consumes: nothing new.
- Produces: `RabbitMqWorkCommand::stringOption(string $name): ?string` (private helper used 3×); `RabbitMqConnector::workerClass()` now returns `class-string<RabbitMqQueue>`.

- [ ] **Step 1: `RabbitMqConnector.php:98` — narrow `workerClass` return type**

`public static function workerClass(array $config, array $defaults): string` → `: class-string<RabbitMqQueue>`. Both branches return `HorizonRabbitMqQueue::class` / `RabbitMqQueue::class`; `HorizonRabbitMqQueue extends RabbitMqQueue`. This makes `new $class(...)` at line 75 resolve to `RabbitMqQueue` and fixes `connect()`'s return. No other caller is affected (`RabbitMqDoctorCommand:148` assigns it to `string` — class-string is a subtype).

- [ ] **Step 2: `DoctorProbe.php:566` — filter to the declared shape**

`return is_array($messages) ? $messages : [];` →
`return is_array($messages) ? array_values(array_filter($messages, 'is_array')) : [];`
(house idiom, same as `TopologyCommand.php:473`).

- [ ] **Step 3: `RabbitMqDoctorCommand.php:74` and `RabbitMqTopologyCommand.php:39` — feed `list<string>` to `RabbitRsConnections::targeted()`**

`(array) $this->option('connection')` → `array_values(array_map('strval', (array) $this->option('connection')))`
(both options are `{--connection=*}`: runtime value is already a list of strings; `strval` is the identity there).

- [ ] **Step 4: `RabbitMqDoctorCommand.php:540` — `list<string>` for `auditSupervisor()`**

```php
$supervisorQueues = is_string($supervisorQueues)
    ? array_map('trim', explode(',', $supervisorQueues))
    : array_values(array_map('strval', (array) $supervisorQueues));
```

- [ ] **Step 5: `RabbitMqProbeCommand.php:33` — narrow the required argument**

```php
$probe = $this->argument('probe');
$probe = is_string($probe) ? $probe : '';
```

- [ ] **Step 6: `RabbitMqStatusCommand.php:37` — throw on unencodable stats**

`json_encode($stats, JSON_PRETTY_PRINT)` → `json_encode($stats, JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR)`
(house pattern from `ProbeStatefile.php:229`; today a `false` return would crash `explode` with a TypeError anyway).

- [ ] **Step 7: `RabbitMqWorkCommand.php` — add `stringOption()` helper and use it 3×**

Add a private helper:

```php
/**
 * Narrow a single-value command option to its runtime shape (string|null).
 */
private function stringOption(string $name): ?string
{
    $value = $this->option($name);

    return is_string($value) ? $value : null;
}
```

Then: line 41 → `WorkPlanResolver::resolve($this->stringOption('connection'), $this->stringOption('queue'))`; line 178 → `RabbitMqWorkCommandExtension::fromOption($this->stringOption('rabbit-rs-worker'))`. Both options are `=` (single-value), so runtime behavior is unchanged.

- [ ] **Step 8: `WorkerSupervisor.php:686` — stop auto-vivifying partial entry states**

`if ($exit === self::EXIT_CLEAN) { $entryStates[$slot['entry']]['cleanExits']++; }` →
`if ($exit === self::EXIT_CLEAN && isset($entryStates[$slot['entry']])) { $entryStates[$slot['entry']]['cleanExits']++; }`
(slots only ever reference plan entries, so the guard is a no-op in practice; it removes the partial `array{cleanExits: int}` arm that widens the `EntryState` map and trips `settleEntry`/`runScalePass` call sites at lines 701/712).

- [ ] **Step 9: `Horizon/RabbitMqQueue.php:146` — type the event parameter**

`protected function event(string $queue, object $event): void` →
`protected function event(string $queue, JobPending|JobPushed|JobReserved|JobDeleted $event): void`
(the only four events passed; the test bootstrap fakes already declare `connection()`/`queue()`; no parent `event()` exists in framework 12 or 13).

- [ ] **Step 10: `RabbitMqServiceProvider.php:116` — bool the environment check**

`static fn (): bool => $app->environment('production')` →
`static fn (): bool => (bool) $app->environment('production')`
(runtime identical: `environment()` with an argument returns bool; PHPStan sees the framework's `bool|string` phpdoc).

- [ ] **Step 11: `PauseSignal.php:44` — repeat the isset guard inside the version branch**

`if ($fields[1] === '2') {` →
`if ($fields[1] === '2' && isset($fields[7], $fields[8])) {`
(the outer condition already requires `isset` exactly when version is `2`; PHPStan cannot carry that correlation through the regex shape).

- [ ] **Step 12: Verify — analysis clean, tests green**

Run: `cd packages/laravel-queue && vendor/bin/phpstan analyse --no-progress --memory-limit=1G`
Expected: `[OK] No errors`.

Run: `./scripts/test-laravel.sh` (from the repo root)
Expected: Unit + Feature suites pass without the extension (Integration is skipped without a broker).

### Task 4: Rector upgrade + downgrade guards

**Files:**
- Create: `packages/laravel-queue/rector.php`
- Create: `packages/laravel-queue/rector-downgrade.php`

**Interfaces:**
- Consumes: composer scripts from Task 1.
- Produces: `composer rector`, `composer rector:check`, `composer rector:downgrade` working against `src/`.

- [ ] **Step 1: Write `rector.php`**

```php
<?php

declare(strict_types=1);

use Rector\Config\RectorConfig;
use Rector\Php55\Rector\String_\StringClassNameToClassConstantRector;
use Rector\Php80\Rector\Class_\ClassPropertyAssignToConstructorPromotionRector;
use Rector\Set\ValueObject\SetList;
use Rector\ValueObject\PhpVersion;

// Upgrade guard: src/ must stay at PHP 8.2 idioms (composer floor is ^8.2).
return static function (RectorConfig $rectorConfig): void {
    $rectorConfig->paths([
        __DIR__.'/src',
    ]);
    $rectorConfig->autoloadPaths([
        __DIR__.'/vendor/autoload.php',
    ]);
    $rectorConfig->phpVersion(PhpVersion::PHP_82);
    $rectorConfig->sets([
        SetList::PHP_VERSION_BASED_SET,
    ]);
    // Horizon stays optional: event/connector class names must remain plain
    // strings (no use-import, no autoload trigger).
    // Constructor promotion skipped: promoted defaults are NOT applied when
    // the constructor is bypassed (Mockery partials) — declared defaults are.
    $rectorConfig->skip([
        StringClassNameToClassConstantRector::class,
        ClassPropertyAssignToConstructorPromotionRector::class,
    ]);
};
```

- [ ] **Step 2: Apply and evaluate the readonly rules**

Run: `cd packages/laravel-queue && composer rector && git diff --stat -- src`
Expected: a small set of files changes (first-class callables, possibly readonly class/property tightening).

Run: `cd packages/laravel-queue && composer analyse && vendor/bin/pint --test`
Expected: both clean (pint may need a follow-up `vendor/bin/pint` on rector-touched files).

Run: `./scripts/test-laravel.sh`
Expected: Unit + Feature suites pass.

If Pest fails after the readonly rules: add `Rector\Php81\Rector\Property\ReadOnlyPropertyRector::class` and `Rector\Php82\Rector\Class_\ReadOnlyClassRector::class` to the `skip` list in `rector.php` with a one-line comment, run `composer rector`, re-run the suite, and continue. (Decision rule from the design doc.) Note: re-running Rector with a rule skipped does NOT undo its already-applied conversions — first restore the converted files (`git checkout -- <converted files>`, then re-apply this plan's Task 3 fixes), or revert the readonly hunks by hand, before re-running.

- [ ] **Step 3: Write `rector-downgrade.php`**

```php
<?php

declare(strict_types=1);

use Rector\Config\RectorConfig;
use Rector\Set\ValueObject\DowngradeLevelSetList;

// Downgrade guard: proves src/ compiles down to PHP 8.2 (the declared floor).
// CI runs it then fails on any git diff — nothing else checks the floor,
// CI test jobs run PHP 8.4–8.6 only.
return static function (RectorConfig $rectorConfig): void {
    $rectorConfig->paths([
        __DIR__.'/src',
    ]);
    $rectorConfig->autoloadPaths([
        __DIR__.'/vendor/autoload.php',
    ]);
    $rectorConfig->sets([
        DowngradeLevelSetList::DOWN_TO_PHP_82,
    ]);
};
```

- [ ] **Step 4: Verify both guards are silent**

Run: `cd packages/laravel-queue && composer rector:check`
Expected: `[OK] 0 files would have been changed`.

Run: `cd packages/laravel-queue && composer rector:downgrade && git diff --exit-code -- src`
Expected: exit code 0 (no diff). Caveat: with this task's edits still
uncommitted, the diff shows them too — while the tree is dirty, verify the
downgrade is a no-op by comparing `git diff -- src | shasum` before and
after instead. `git diff --exit-code` is exact once the tree is committed
(Task 6) and is what CI enforces on a clean checkout.

### Task 5: CI wiring

**Files:**
- Modify: `.github/workflows/ci.yml` (job `php-analysis`, around lines 159–190)

- [ ] **Step 1: Update the PHPStan step and add the two Rector steps**

In the `php-analysis` job, after the existing `composer install` step:

```yaml
      - name: Pint (style)
        run: cd packages/laravel-queue && composer lint

      - name: PHPStan (level 8 + strict rules)
        run: cd packages/laravel-queue && composer analyse

      - name: Rector upgrade check
        run: cd packages/laravel-queue && composer rector:check

      - name: Rector downgrade check
        run: cd packages/laravel-queue && composer rector:downgrade && git diff --exit-code -- src
```

- [ ] **Step 2: Verify the workflow parses**

Run: `ruby -e 'require "yaml"; YAML.load_file(".github/workflows/ci.yml"); puts "ok"'` (or equivalent lint)
Expected: `ok`.

### Task 6: Docs sync, gate, commit, PR

**Files:**
- Modify: `docs/plans/2027-01-02-php-quality-tooling-design.md` (update the re-measured counts: 14 → 16 real findings, 44 → 47 ignored; mark status implemented)

- [ ] **Step 1: Sync the design doc counts**

Update the design doc: "Fix the 14 existing level-8 findings" → 16 (the reliable-TTL merge added two `PauseSignal.php` offset findings); approach-1 measured counts 58/44 → 63/47.

- [ ] **Step 2: Run the full local gate**

Run, all from the repo root:
1. `cd packages/laravel-queue && composer validate --strict`
2. `cd packages/laravel-queue && composer lint` (pint)
3. `cd packages/laravel-queue && composer analyse`
4. `cd packages/laravel-queue && composer rector:check`
5. `cd packages/laravel-queue && composer rector:downgrade && git diff --exit-code -- src`
   (exact once the tree is committed in the next step; while dirty, compare
   `git diff -- src | shasum` before/after instead)
6. `./scripts/test-laravel.sh`

Expected: all green.

- [ ] **Step 3: Commit (single scoped commit)**

```bash
git add packages/laravel-queue/composer.json packages/laravel-queue/phpstan.neon \
  packages/laravel-queue/rector.php packages/laravel-queue/rector-downgrade.php \
  packages/laravel-queue/src packages/laravel-queue/vendor 2>/dev/null
git add .github/workflows/ci.yml docs/plans/2027-01-02-php-quality-tooling-design.md \
  docs/plans/2027-01-02-php-quality-tooling-implementation.md
git commit -m "chore(quality): enforce PHPStan level 8 with strict rules and Rector guards"
```

(`composer.lock` and `vendor/` are not tracked; nothing to commit from there.)

- [ ] **Step 4: Push and open the PR**

```bash
git push -u origin php-quality-tooling
gh pr create --title "chore(quality): enforce PHPStan level 8 with strict rules and Rector guards" \
  --fill-first
```

PR body: summary of the design doc (what, why, the two documented ignores, the 8.2-floor downgrade check), the 16 fixes list, and the local gate results.
