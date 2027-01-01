# Release Process

How to cut a release of the Rabbit RS workspace: the native PHP extension
(`goopil/rabbit-rs-native`, distributed through PIE release assets) and the
Laravel bridge (`goopil/rabbit-rs-laravel`, distributed through Packagist)
ship in lockstep from a single tag. One tag drives the whole pipeline;
almost everything after the tag is automatic.

Walked and validated on v0.4.0 (2026-12-20). Hard rules are enforced by
`.github/workflows/release.yml`'s `create-release` job — a tag that fails a
gate is dead: delete the tag, fix, re-tag.

## Version policy

- Both packages share the release version. The Laravel package's
  `EXTENSION_CONSTRAINT` is `^X.Y.Z` (full-version pin while pre-1.0): an
  older extension must never satisfy a newer package (the compiled native
  config schema evolves with every release and `deny_unknown_fields`
  rejects unknown keys at pool creation).
- Pre-1.0 follows SemVer with minor releases allowed to break. Feature
  releases bump the minor (`0.4.0`); fixes bump the patch.
- Prereleases use the RC pipeline (see below), not a `v*` tag.

## Phase 1 — Prepare the distribution

Do this on main (direct commit or PR; convention:
`chore(release): Prepare X.Y.Z distribution`). Bump the version atomically
in all six places — the pipeline rejects the tag on any mismatch:

| # | File | Change | Enforced by |
|---|------|--------|-------------|
| 1 | `Cargo.toml` | `[workspace.package] version = "X.Y.Z"` | gate "Verify Cargo.toml version matches tag" |
| 2 | `Cargo.lock` | member versions (run `cargo update -w`) | consistency |
| 3 | `packages/laravel-queue/src/RabbitMqServiceProvider.php` | `EXTENSION_CONSTRAINT = '^X.Y.Z'` | gate "Verify Laravel package ext-rabbit_rs constraint matches version policy" |
| 4 | `packages/laravel-queue/src/Support/ExtensionConstraint.php` | docblock version mention | consistency |
| 5 | `packages/laravel-queue/composer.json` | `ext-rabbit_rs` suggest text | consistency |
| 6 | `docs/reference.md` | `^X.Y.Z` constraint mentions (5 spots) | doc lint / review |

Then:

- **CHANGELOG**: add `## [X.Y.Z] - YYYY-MM-DD` at the top of the version
  sections. This section IS the release notes — `scripts/release-notes.sh`
  extracts it verbatim and `create-release` fails on a missing or empty
  entry. Use `### Added / Fixed / Changed` and a `### Known limitations`
  subsection (house style since 0.3.15).
- **README**: refresh the version-pinned Docker tag example
  (`vX.Y.Z-phpA.B-alpine`) in the install-images paragraph.
- If the asset matrix shape changed (new PHP version, new platform):
  `release/pie-matrix.json`, `scripts/validate-distribution.sh`
  (`EXPECTED_MATRIX_ARCHIVE_COUNT`), `scripts/tests/test_validate_distribution.py`
  and the hardcoded counts in `release.yml` `verify-release` change
  together — four files, one shape. Digest pins for new PHP versions come
  from `docker buildx imagetools inspect php:<tag>` (glibc → `php:X-cli`,
  musl → `php:X-alpine`; 8.6+ → the dedicated `php:X-nts[-alpine]` tags —
  for 8.6 the default `cli`/`fpm`/`apache` tags alias the ZTS build,
  docker-library/php #1722); the `*` case arm fails loudly on a new cell by
  design. Verify a candidate base image is truly NTS before pinning:
  `docker run --rm <pin> php -r 'echo PHP_ZTS ? "ZTS" : "NTS";'` — the
  2026-12-20 "every upstream 8.6 tag is ZTS" finding deferred the 8.6
  distribution until the dedicated `-nts` tags shipped (refs #395).
- Replicate the three gates locally before tagging:

  ```bash
  CARGO_VERSION=$(grep '^version' Cargo.toml | head -1 | cut -d'"' -f2)
  # gate 1: Cargo version = tag version
  # gate 2: EXTENSION_CONSTRAINT = "^$CARGO_VERSION"
  bash ./scripts/release-notes.sh X.Y.Z CHANGELOG.md > /dev/null  # gate 3
  ```

- Run the quality gate: `rtk ./scripts/check.sh`, plus the constraint tests
  (`packages/laravel-queue` Unit suite runs without the extension).

## Phase 2 — Tag

```bash
git tag vX.Y.Z && git push origin vX.Y.Z
```

- Tag the prep commit on main. **Never create the GitHub release manually**
  — the workflow creates the draft itself (`gh release create --draft …
  --generate-notes`) and a pre-existing release collides with it.
- Prerelease tags (`v*-rc*`) are rejected by `create-release` ("Use the
  manually dispatched release-candidate workflow"). Note:
  `docs/release-checklist.md`'s workflow-map paragraph predates that
  rejection gate — RC tags do not build release assets through
  `release.yml`.

## Phase 3 — The pipeline (automatic)

`release.yml` runs, in order:

1. `create-release` — gates: prerelease rejection, Cargo version ↔ tag,
   `EXTENSION_CONSTRAINT` ↔ Cargo version, Packagist secret presence,
   release notes extraction, then creates the **draft** release.
2. `build-linux` — 40 Linux matrix cells (PHP 8.2–8.6 × 2 arches × 2 libcs
   × 2 thread-safety modes; the 8.6
   NTS cells pin the dedicated `php:8.6-nts*` images — see Phase 1),
   compiled inside digest-pinned `php:X` images, attested.
3. `build-macos` — 5 arm64 NTS cells (PHP 8.2–8.6).
4. `publish-release` — uploads the assets (ZIP + SHA256 + SBOM per cell —
   135 files at the current shape) and flips the draft to published
   (`--latest`).
5. `verify-release` — asserts asset counts and naming against
   `pie-matrix.json` (`validate-distribution.sh`).
6. `verify-pie-install` — real `pie install` end-to-end cells on several
   platform/PHP combinations (each runs the AMQP smoke against a real
   broker), plus install → upgrade → rollback from the previous tag
   asserting `php --ri rabbit_rs` reports the new version.
7. `update-homebrew-formula` — bumps the tap formula to X.Y.Z.
8. Laravel package: subtree-split to the `Goopil/php-rabbit-rs-laravel` mirror
   and Packagist update trigger (both secret-gated; skipped without
   secrets).

In parallel, `install-images.yml` (trigger: release published) builds and
publishes the ghcr install images: `latest-phpA.B` (glibc),
`latest-phpA.B-alpine` (musl) and version-pinned `vX.Y.Z-phpA.B[-alpine]`
tags, multi-arch — one libc per unsuffixed tag.

Typical end-to-end duration: 40–60 minutes.

## Phase 4 — Human closeout

- Watch `release.yml` and `install-images.yml` green
  (`gh run watch <id> --exit-status`).
- Spot-check: release page shows the full asset set; `php --ri rabbit_rs`
  on an install cell reports X.Y.Z; ghcr has the new tags.
- Close or annotate tracking issues (#395 closes with the dedicated 8.6
  release — the 45-cell pipeline is already on main; the same prep commit
  flips the README 8.6 claims).
- The README/doc examples refreshed in Phase 1 go stale for the *next*
  release by design; refresh them in the next release's prep commit.
- A digest pin proves immutability, not thread safety: run the Phase 1
  `PHP_ZTS` check inside the pinned image before tagging (for 8.6, the
  default `cli`/`fpm` tags resolve to the ZTS build — pin the
  `8.6-nts*` tags and keep the check).

## RC path (prereleases)

For 1.0-candidate validation: push an `vX.Y.Z-rcN` tag — this runs
`release-candidate.yml`, which calls `nightly.yml` +
`functional-matrix.yml` and archives `scripts/verify-release-candidate.sh`
evidence. The 1.0 go/no-go evidence table (≥7 green RC-tag soaks, per-cell
certification) lives in `docs/release-checklist.md`. Distribution assets
for a final release are built from the final non-RC tag only.
