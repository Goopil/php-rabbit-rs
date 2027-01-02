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
- After 1.0, a breaking release bumps the major version; `feat` remains a
  minor bump and `fix` remains a patch bump.
- Prereleases use the RC pipeline (see below), not a `v*` tag.

## Phase 1 — Prepare the distribution

**Automated path (default):** every push to `main` runs Release Please.
When conventional commits since the last release require a version bump,
it creates or updates one release PR; otherwise it makes no PR. `feat`
bumps the minor version before 1.0, `fix` bumps the patch, and breaking
changes bump the minor before 1.0 and the major after 1.0. The PR title is
`chore(release): Prepare X.Y.Z distribution`.

The repository root is a virtual Cargo workspace, so Release Please uses
the `simple` strategy and `version.txt` as its version source. After it
creates or updates the PR, `scripts/sync-release-please-references.py`
prevalidates and synchronizes the workspace version, `Cargo.lock`, Laravel
constraint and docblock, Composer suggestion, the five version mentions in
`docs/reference.md`, and the version-pinned Docker example in `README.md`.
The private `zend-link-stubs` workspace crate intentionally remains at
`0.0.0`. `scripts/check-release-references.py` verifies the version file,
manifest, workspace, lockfile, and distribution references in CI and again
before a tag.

The generated top section of `CHANGELOG.md` is the release note. Review the
automatically grouped commit sections in the PR; Release Please owns those
sections and their links. Add human-authored notes to the optional
`### Known limitations` section when needed; omit the section when there are
no known limitations. The workflow preserves human-written notes when Release
Please regenerates the PR after another push to `main`, and removes the old
placeholder if one remains. CI and the tag gate reject an empty limitations
section or an unresolved placeholder, but do not require the section to exist.
Empty `## [Unreleased]` headings are removed; nonempty sections are preserved.
`scripts/release-notes.sh` accepts Release Please's linked version heading
and extracts that section for the existing draft-release pipeline.

The workflow requires the repository secret `RELEASE_PR_TOKEN`, scoped to
this repository with Contents read/write, Pull requests read/write, and
Issues read/write permissions (the latter is used for the PR state labels).
The token is required for the release branch and PR updates and ensures
normal pull-request CI runs; the workflow fails clearly when it is absent.
Release Please is configured with `skip-github-release: true`: it does not
create a GitHub release or publish assets.

The following references must stay atomic; the automated updaters handle
them and the checker rejects drift:

| # | File | Version reference |
|---|------|-------------------|
| 1 | `version.txt` + `.release-please-manifest.json` | canonical Release Please version |
| 2 | `Cargo.toml` | `[workspace.package] version = "X.Y.Z"` |
| 3 | `Cargo.lock` | local workspace package versions; `zend-link-stubs` stays `0.0.0` |
| 4 | `packages/laravel-queue/src/RabbitMqServiceProvider.php` | `EXTENSION_CONSTRAINT = '^X.Y.Z'` |
| 5 | `packages/laravel-queue/src/Support/ExtensionConstraint.php` | docblock constraint |
| 6 | `packages/laravel-queue/composer.json` | `ext-rabbit_rs` suggestion |
| 7 | `docs/reference.md` | five `^X.Y.Z` constraints |
| — | `README.md` | version-pinned Docker tag `vX.Y.Z-phpA.B-alpine` |

After the release PR is green and editorially complete, squash-merge it.
For new PHP versions or platforms, keep the asset-matrix updates together:
`release/pie-matrix.json`, `scripts/validate-distribution.sh`
(`EXPECTED_MATRIX_ARCHIVE_COUNT`), `scripts/tests/test_validate_distribution.py`,
and the hardcoded counts in `release.yml` `verify-release`. Resolve new
digest pins with `docker buildx imagetools inspect php:<tag>` and verify
the image is NTS before pinning. Run `rtk ./scripts/check.sh` and
`rtk ./scripts/test-laravel.sh` when preparing a release.

## Phase 2 — Tag

Merging the release PR triggers `release-tag.yml`. It verifies version
reference coherence, Cargo/tag parity, strict version ordering, and note
completeness, then pushes `vX.Y.Z` to the merge commit. The workflow finds
the merged PR associated with the commit SHA (not only a `(#PR)` squash
suffix), records the Release Please PR as tagged after the tag exists, and
dispatches `release-pr.yml` to process any later `main` commits that were
deferred while the tag was pending. It is safe to rerun if that tag already
points to the same merge commit; a tag pointing elsewhere is a hard failure.

The tag must be pushed with `MIRROR_TOKEN`, not `GITHUB_TOKEN`, so the tag
event starts the existing `release.yml` pipeline. Configure the repository
secret with permission to push tags. Do not create the GitHub release
manually: `release.yml` creates the draft after its gates and publishes it
only after the assets are built and verified. If the tagging workflow
fails, rerun it after addressing the reported condition; do not move or
replace a release tag.

Prerelease tags (`v*-rc*`) are rejected by `create-release` ("Use the
manually dispatched release-candidate workflow"). RC validation remains
on `release-candidate.yml`; RC tags do not build distribution assets through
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
tags, multi-arch — one libc per unsuffixed tag. The workflow run name includes
the version input so a manually dispatched recovery can be checked safely.

Typical end-to-end duration: 40–60 minutes.

## Phase 4 — Human closeout

- Watch `release.yml` and `install-images.yml` with
  `scripts/watch-release.sh X.Y.Z [--release-run ID] [--images-run ID]`.
  Automatic runs are matched to the fetched tag commit; image runs must
  also have the version-specific run name. Run discovery and completion
  polling each default to 1,080 attempts with five seconds between attempts
  (up to 89 minutes 55 seconds of sleeps each). Each workflow can therefore
  take almost three hours of polling plus GitHub call time; the calls have
  no deadline imposed by the watcher. `WATCH_MAX_POLLS` and
  `WATCH_POLL_SECONDS` adjust both limits. For a manually dispatched
  install-images recovery, use
  input `vX.Y.Z` and pass its run ID with `--images-run`; the watcher checks
  the workflow name and version-specific run name even if the run used a
  different `main` SHA.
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
