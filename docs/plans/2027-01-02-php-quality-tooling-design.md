# PHP Quality Tooling: PHPStan 8 + Strict Rules + Rector — Design

Date: 2027-01-02
Status: Approved (option A), implemented
Scope: `packages/laravel-queue` (the only PHP package) + its CI job

## Intent

Raise static-analysis guarantees on the Laravel queue driver to the level of
`Goopil/laravel-redis-sentinel`: PHPStan level 8 with
`thecodingmachine/phpstan-strict-rules`, plus Rector guards that both modernize
toward the PHP 8.2 floor and prove the floor is respected. The queue driver
enforces at-least-once delivery; type holes in option/config handling are
exactly where silent misbehavior hides.

## Goals

- PHPStan level 8 + strict rules, zero baseline. No new inline
  `@phpstan-ignore` suppressions in `src/` — the 12 pre-existing directives
  (10 in `RabbitMqQueue.php`, 2 in `NativePoolFactory.php`) are left
  untouched; removing them is out of scope.
- The two architecture-level strict-rules identifiers
  (`exceptionMustBeRethrown`, `emptyCatch`) are ignored at config level with a
  documented comment: retry loops, supervisor catch-and-continue, and the
  probe/telemetry swallow contract are intentional (logging must never break
  the queue path). Same rationale as the reference repository.
- Fix the 16 existing level-8 findings properly (types only, no behavior
  change). Counts re-measured on the post-TTL main; the reliable-TTL merge
  added two `PauseSignal.php` offset findings to the original 14.
- Rector upgrade guard: `SetList::PHP_VERSION_BASED_SET` pinned to PHP 8.2 on
  `src/`, wired as `composer rector` / `composer rector:check`.
- Rector downgrade guard: `DowngradeLevelSetList::DOWN_TO_PHP_82` as
  `composer rector:downgrade`; CI fails on any git diff. This is the only
  automated check of the `^8.2` composer floor — CI tests PHP 8.4–8.6 only.
- CI `php-analysis` job runs: Pint, PHPStan (level 8 + strict rules), Rector
  upgrade check, Rector downgrade check.

## Non-goals

- No baseline file, no inline ignore suppressions.
- No new features, no behavior changes in `src/`.
- No changes to `scripts/check.sh` (Rust gate keeps `composer validate` only;
  adding PHP analysis would require a composer install there).
- No rename of the existing `analyse` composer script (CI calls it).

## Constraints

- All repository artifacts in English (docs, comments, commit messages).
- Config `allow-plugins` must trust `phpstan/extension-installer`.
- Rector skips that fight the codebase or test seams:
  - `StringClassNameToClassConstantRector` — Horizon is optional; connector
    class names must stay plain strings.
  - `ClassPropertyAssignToConstructorPromotionRector` — promoted defaults are
    not applied when the constructor is bypassed (Mockery partials);
    declared defaults are.
- `ReadOnlyClassRector`/`ReadOnlyPropertyRector` changes are accepted only if
  the full Pest suite (Unit + Feature) stays green; otherwise skipped with a
  comment.

## Approaches considered

1. **Option A (chosen) — full mirror of the reference repo.** Level 8 +
   strict rules with the two documented ignores + Rector upgrade and downgrade
   guards. Trades: 3 dev dependencies and a 4-line ignore block for parity
   with the reference setup and the only 8.2-floor check in CI. The two
   package-wide ignores mean a NEW empty catch or swallowed exception would
   not fail CI; tightening them with `paths` scoping is a documented option
   if the catch-and-continue contract erodes.
   Measured on this code: 63 findings, 47 covered by the two documented
   ignores, 16 real ones fixed in this change.
2. **Option B — level 8 only, no strict rules.** Same 16 fixes, fewer
   dependencies, but no future protection on empty catches / swallowed
   exceptions and (without the downgrade guard) no 8.2-floor check. Rejected:
   the marginal cost of A is four lines of config for those guarantees.
3. **Baseline approach** — level 8 with a generated baseline. Rejected: hides
   the 16 real findings, adds a file to maintain, against the fix-properly
   culture of this repository.

## Decided

- PHPStan: `level: 8`, paths unchanged (`src`, `config`), bootstrap unchanged,
  `ignoreErrors` with the two identifiers and an English comment adapted to
  this package's swallow/retry semantics.
- Dev dependencies: `phpstan/extension-installer ^1.4`,
  `thecodingmachine/phpstan-strict-rules ^2.0`, `rector/rector ^2.0`.
- Composer scripts added: `rector`, `rector:check`, `rector:downgrade`
  (mirroring the reference repo's shape).
- `rector.php` and `rector-downgrade.php` at `packages/laravel-queue/` root,
  modeled on the reference repo.
- CI: `.github/workflows/ci.yml` `php-analysis` job gains two steps (rector
  check, downgrade + `git diff --exit-code -- packages/laravel-queue/src`);
  job step names updated to reflect level 8 + strict rules.
- The 16 level-8 findings are fixed in place; each fix is type-level only
  (input narrowing at trust boundaries, `list<>` shapes, closure returns).

## Left to the builder

- Exact shape of each of the 16 fixes (narrowing vs cast vs type annotation)
  per site, chosen to preserve behavior.
- Whether Rector's readonly rules pass the Pest suite unchanged (decision rule
  in Constraints).
- `composer.lock` is not tracked; CI resolves fresh, nothing to commit there.
