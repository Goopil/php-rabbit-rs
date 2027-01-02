# Rabbit RS Repository Guide

## Project Overview

Rabbit RS is a high-performance RabbitMQ transport for PHP and Laravel, powered by Rust. The workspace contains a runtime-independent Rust core, a native PHP extension, and a Laravel queue driver package.

The delivery contract is at-least-once: silent loss is unacceptable, while duplicates are permitted and must remain identifiable and measurable.

## Sources of Truth

- `docs/plans/2026-07-30-rabbitmq-native-design.md` defines the approved product architecture, supported platforms, delivery semantics, and operational constraints.
- `docs/plans/2026-07-30-rabbitmq-native-implementation.md` defines the task sequence, current milestone status, and expected file layout.
- `docs/plans/2027-01-01-release-please-design.md` defines the approved release-automation architecture.
- `docs/plans/2027-01-01-release-please-implementation.md` tracks implementation progress and the remaining external release-cycle validation.
- Read the relevant plan sections before changing behavior. Keep milestone details in those documents instead of duplicating them here.

## Language Policy

- All repository artifacts are written in English: documentation under `docs/` (plans, specs, audits, roadmaps), READMEs, code comments, commit messages, and GitHub issues.
- Conversations with AI assistants may happen in any language, but everything committed to the repository must always be in English.

## Workspace Map

- `crates/rabbit-rs-core/`: runtime-independent configuration, connection pooling, topology, publishing, consuming, recovery, metrics, and transport abstractions.
- `crates/rabbit-rs-core/tests/`: consolidated Rust integration tests (12 files: blind_pump, consumer, integration, log_facade, metrics, poison, pool_clear, publisher, recovery, topology, transport_liveness, transport_tuning).
- `crates/rabbit-rs-php/`: `cdylib` for the native PHP extension; depends on the core crate. Pest tests in `tests/`.
- `packages/laravel-queue/`: Laravel queue driver package (`goopil/rabbit-rs-laravel`). Pest tests in `tests/`.
- `crates/rabbit-rs-core/benches/` + `crates/rabbit-rs-php/benches/`: divan micro-benchmarks (config, topology, consumer, publisher pump, consumer delivery loop, publish buffer) behind the `bench` feature, run on CodSpeed via `.github/workflows/codspeed.yml`; they touch no broker or PHP runtime. Run locally with `cargo codspeed build --workspace --features rabbit-rs-core/bench,rabbit-rs-php/bench && cargo codspeed run` (or `cargo bench -p <crate> --features bench`).
- `benchmarks/`: PHP benchmark suite with AbstractBenchmark pattern, 4 drivers, 3 scenarios.
- `composer.json`: PIE package metadata for `rabbit-rs/native`.
- `scripts/check.sh`: Rust quality gate (fmt + clippy + nextest + composer validate).
- `.release-please-config.json` + `.release-please-manifest.json`: automatic release PR configuration and current Rust workspace version.
- `scripts/release-please-notes.py`: preserve optional human-edited Known limitations across generated release PR updates and remove empty Unreleased sections.
- `scripts/sync-release-please-references.py`: prevalidate and synchronize `version.txt` to Cargo, Laravel, Composer, docs, and README while retaining the Zend linker stub's `0.0.0` version.
- `scripts/check-release-tag-state.py`: defer Release Please until merged release commits are tagged; validate same-commit tag retries.
- `scripts/check-release-references.py`: verify Cargo, Laravel, Composer, docs, and README release versions agree.
- `scripts/watch-release.sh`: watch `release.yml` and `install-images.yml` by tag SHA; supports explicit run IDs for version-checked manual recovery.
- `scripts/coverage.sh`: local coverage orchestrator (Rust + PHP ext + Laravel).
- `scripts/lib-extension.sh`: shared helpers for building and loading ext-rabbit_rs in test scripts.
- `scripts/test-laravel.sh`: run Laravel Pest tests (Unit + Feature without extension, Integration with extension).
- `scripts/test-extension.sh`: build and test the PHP extension (Pest + PHPT).
- `scripts/test-integration.sh`: run integration tests with RabbitMQ lab (Rust + Laravel Integration).
- `scripts/test-fpm.sh`: FPM multi-worker pool handle isolation test.
- `scripts/test-octane.sh`: Octane lifecycle tests (fake classes, no extension).

## Toolchain and Commands

- Rust is pinned to 1.99.1 and uses edition 2024.
- Run focused checks while iterating:
  - `rtk cargo test -p rabbit-rs-core config::tests`
  - `rtk cargo test -p rabbit-rs-core --test publisher_safety`
  - `rtk cargo test -p rabbit-rs-core`
- Run individual quality checks when diagnosing failures:
  - `rtk cargo fmt --all -- --check`
  - `rtk cargo clippy --workspace --all-targets --all-features -- -D warnings`
  - `rtk cargo test --workspace --all-targets`
  - `rtk cargo nextest run --workspace --all-targets --no-fail-fast` (preferred when nextest is installed)
  - `rtk cargo deny check` (supply chain: advisories, licenses, bans)
  - `rtk composer validate --strict`
- Before claiming completion, run the complete gate: `rtk ./scripts/check.sh`.
- Clippy SARIF is generated in CI via `clippy-sarif` crate and uploaded to GitHub Code Scanning. No local action needed.

## PHP Extension Tooling

- `cargo php install` and `cargo php stubs` fail at the workspace root because the root `Cargo.toml` is a workspace manifest, not a package manifest. `cargo-php` (v0.1.21) does not resolve workspace members automatically.
- Use the wrapper scripts instead:
  - `./scripts/install.sh [--release] [--yes]` — builds and installs the extension into the current PHP.
  - `./scripts/stubs.sh [--stdout] [-o <path>]` — generates PHP stubs from the compiled extension.
- Both scripts pass `--manifest crates/rabbit-rs-php/Cargo.toml` to `cargo-php` under the hood.
- `cargo php stubs` (cargo-php ≥ 0.1.21) does not need the PHP embed SAPI: it builds the cdylib, dlopens it, and reads its exported metadata. On macOS, install cargo-php with `RUSTFLAGS="-C link-arg=-Wl,-undefined,dynamic_lookup" cargo install cargo-php` (upstream build.rs is missing the macOS link flag).
- The authoritative stub is `crates/rabbit-rs-php/stubs/rabbit_rs.stub.php`, regenerated via `./scripts/stubs.sh --out crates/rabbit-rs-php/stubs/rabbit_rs.stub.php` and validated by `php -l`, the Pest suite, and the PHPT tests. Its docblocks come from the Rust `///` docs in `crates/rabbit-rs-php/src/classes/*.rs` — edit there, then regenerate.

## Extension Loading in Test Scripts

- The extension should NOT be installed system-wide on the development machine. Test scripts load it from `target/debug/` (or `target/release/`) via `-d extension=<artifact>`.
- If the extension is installed system-wide (e.g. via `./scripts/install.sh`), remove it first: `cargo php remove --manifest crates/rabbit-rs-php/Cargo.toml --yes` and delete any `ext-rabbit_rs.ini` in the PHP conf.d directory.
- `scripts/lib-extension.sh` provides shared helpers:
  - `ext_artifact_path()`: resolves `target/debug/librabbit_rs_php.{dylib|so}`, building it in debug mode when missing; it only falls back to `target/release/` after printing a readable staleness warning (never silently).
  - `ext_ensure_built()`: builds the extension with `--features extension-tests` if the artifact is missing.
  - `ext_php_cmd()`: echoes `php -d extension=<artifact>` for tests that need the extension.
  - `ext_php_no_ext_cmd()`: echoes `php` for Unit/Feature tests that must run without the extension.
- Laravel Unit/Feature tests must run without the extension so the "missing extension" assertion in `RabbitMqServiceProviderTest` passes.

## Rust Conventions

- Unsafe Rust is forbidden. Do not weaken `#![forbid(unsafe_code)]` or the workspace lint configuration.
- Keep Lapin behind the `Transport` abstraction so broker behavior remains mockable and replaceable.
- Prefer typed errors with actionable context over strings; configuration failures must identify their exact input path.
- Document public APIs and retain useful `#[must_use]` annotations.
- Keep queues, channels, in-flight work, retries, and replay buffers explicitly bounded.
- Never expose credentials, complete broker URIs, or private certificate material through `Debug`, errors, metrics, or logs.
- Do not retain Zend values, PHP objects, callbacks, requests, or service-container state in Rust threads.

## Reliability Invariants

- Unconfirmed publications survive connection recovery only in bounded process memory and are replayed with the same `message_id` and original deadline. A publication whose deadline expired while parked during a recovery suspension is re-armed exactly once with a fresh deadline before failing terminally (measured by `publication_retries_total`).
- Never describe in-memory replay as durable across a PHP process crash; durability beyond a crash requires an external outbox.
- Publisher confirms, mandatory returns, timeouts, and terminal errors resolve each waiter once. A mandatory return takes precedence over its following ACK.
- Runtime and connection registries are lazy and process-local. A PID change invalidates inherited resources after a fork.
- A vhost owns a distinct AMQP connection. Consumer channels remain dedicated; publisher channels may be pooled.
- Delivery tokens and acknowledgements are connection-generation-aware. Stale ACKs must be rejected so RabbitMQ can redeliver.
- Recovery order remains deterministic: connection, channels, exchanges, queues, bindings, QoS, then consumers.

## Testing and Workflow

- Follow test-driven development for behavior changes: add a focused failing test, observe the intended failure, implement minimally, and rerun the focused test.
- Use paused Tokio time and the scriptable mock transport for deterministic asynchronous tests. Do not add real sleeps to unit tests.
- Add cross-module behavior tests under `crates/rabbit-rs-core/tests/`; keep private unit details next to their modules.
- PHP tests use Pest (not PHPUnit). Laravel Unit/Feature tests use fake classes (no extension needed). Integration tests require ext-rabbit_rs loaded.
- Run `rtk cargo fmt --all` after Rust edits, then run focused tests and the full quality gate.
- Preserve unrelated work in a dirty tree. Never discard or overwrite changes you did not create.
- Keep commits logical and scoped when the active plan calls for commits. Do not include `.air/`, IDE metadata, build artifacts, or unrelated changes.
- Update the implementation plan when completing a planned task so its progress and next step stay accurate.

## Coverage and Analytics Pipeline

- `cargo-nextest` replaces `cargo test` in CI and `scripts/check.sh` (with fallback to `cargo test` if not installed). Config in `.config/nextest.toml` (profile `ci` emits JUnit XML to `target/nextest/junit.xml`).
- `cargo-llvm-cov` collects Rust coverage as LCOV. Local: `./scripts/coverage-rust.sh`.
- PHP extension coverage uses `-Cinstrument-coverage` on the cdylib + PHP tests, then `llvm-profdata`/`llvm-cov` from the rustup toolchain (not system LLVM — version must match Rust 1.99). Local: `./scripts/coverage-php-ext.sh`.
- Laravel coverage uses PCOV + Pest `--coverage-clover`. Local: `./scripts/coverage-laravel.sh`.
- `./scripts/coverage.sh` runs all three locally and prints a summary.
- CI workflow `.github/workflows/coverage.yml` has 3 jobs: `coverage-rust`, `coverage-php-ext`, `coverage-laravel`.
- Codecov receives LCOV + JUnit from the rust job, LCOV from the php-ext job, and Clover + JUnit from the laravel job. SonarCloud analysis comes from the SonarCloud GitHub App (automatic analysis on project `Goopil_php-rabbit-rs`, key aligned with the repo `Goopil/php-rabbit-rs`) — CI-based Sonar analysis was removed because automatic analysis and CI-based analysis are mutually exclusive; SonarCloud therefore does not receive coverage reports (Codecov still does).
- `cargo-deny` runs in CI (`deny` job) with config in `deny.toml`. Checks advisories (RUSTSEC), licenses, bans, and sources.
- Clippy SARIF is generated in CI (`clippy-sarif` job) via the `clippy-sarif` crate and uploaded to GitHub Code Scanning.
- Required GitHub secrets: `CODECOV_TOKEN`, `RELEASE_PR_TOKEN` (repository-scoped Contents, Pull requests, and Issues read/write for Release Please), and `MIRROR_TOKEN` with tag-push permission so tag pushes start the release pipeline. (`SONAR_TOKEN` is no longer used by CI.)

## Release Process

Full walkthrough: `docs/release-process.md` (walked and validated on v0.4.0, 2026-12-20). The rules below are hard gates enforced by `.github/workflows/release.yml`'s `create-release` job — a tag that fails one is dead: delete the tag, fix, re-tag.

- **Default path:** every push to `main` runs Release Please (`release-pr.yml`) and opens or updates a release PR when Conventional Commits require a version bump. The PR updates Cargo, Laravel, Composer, docs, and README references; CI checks their coherence and the Known limitations notes. Squash-merge it and `release-tag.yml` tags `main` idempotently and records the tagged PR state. `RELEASE_PR_TOKEN` is required for Release Please; `MIRROR_TOKEN` pushes the tag so `release.yml` starts. `scripts/watch-release.sh X.Y.Z [--release-run ID] [--images-run ID]` tracks the tag SHA and validates manual image runs by version.
- The Release Please PR updates the six release references atomically: `Cargo.toml` `[workspace.package] version`, `Cargo.lock`, `EXTENSION_CONSTRAINT` in `packages/laravel-queue/src/RabbitMqServiceProvider.php` (`^X.Y.Z`, gate: constraint↔Cargo), its docblock in `Support/ExtensionConstraint.php`, `packages/laravel-queue/composer.json` suggest text, and the `^X.Y.Z`-style constraint mentions in `docs/reference.md`; the CI and tag gates reject drift.
- `Cargo.toml` version MUST equal the git tag (gate "Verify Cargo.toml version matches tag"). There is no partial release: extension and Laravel bridge ship in lockstep.
- The release notes come from the Release Please-generated top section of `CHANGELOG.md` (linked heading — `scripts/release-notes.sh` extracts it). Release Please owns the generated commit-type sections; human edits belong in an optional `### Known limitations` section. Omit it when there are no known limitations; if present, it must be nonempty and contain no unresolved placeholder. Never write notes in the GitHub UI or pre-create the release: `release.yml` creates the draft and publishes only after builds pass.
- Tag `vX.Y.Z` on the prep commit (`chore(release): Prepare X.Y.Z distribution`, squash-merged to main). Prerelease tags (`v*-rc*`) are rejected by `create-release` — RC validation runs through `release-candidate.yml` instead.
- Asset-count invariants live in four files that change together: `release/pie-matrix.json`, `scripts/validate-distribution.sh` (`EXPECTED_MATRIX_ARCHIVE_COUNT`), `scripts/tests/test_validate_distribution.py`, and the hardcoded counts in `release.yml` `verify-release`. Digest pins for new PHP versions: re-resolve with `docker buildx imagetools inspect php:<tag>` and add the case arm — the `*` arm fails loudly on a new matrix cell by design.
- After tagging, the pipeline is fully automatic: gates → build (36 cells, 8.2–8.5; 8.6 distribution deferred — see below; digest-pinned bases, attestations) → publish (108 assets) → `verify-release` → real `pie install` + upgrade/rollback cells (asserts `php --ri rabbit_rs` version) → Homebrew tap bump (`scripts/update-homebrew-formula.sh`) → Laravel mirror split + Packagist trigger (secret-gated) → `install-images.yml` publishes the ghcr install images. Watch it green, then close tracking issues.
