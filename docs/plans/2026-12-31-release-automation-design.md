# Superseded: Release Automation — Self-Hosted Release-PR Pipeline

**Status:** historical design; superseded on January 1, 2027 by
[`2027-01-01-release-please-design.md`](2027-01-01-release-please-design.md).

The decision below was implemented, then replaced by the Release Please
design. Use the linked design and current
[`docs/release-process.md`](../release-process.md) as the source of truth.

## Goal

Automate Phase 1 (prepare the distribution) and Phase 2 (tag) of
`docs/release-process.md`, which are the only manual parts of a release
today. One GitHub Actions dispatch opens a release PR containing every
required modification (six version spots, CHANGELOG entry, README refresh);
the maintainer edits the release notes in the PR and squash-merges; a
detection workflow tags `main` automatically, which triggers the existing
`release.yml` pipeline unchanged.

Phase 3 (build/publish/verify) and the RC path are out of scope and stay
exactly as they are.

## Why

Phase 1 today is: bump the version in six places, run `cargo update -w`,
write the CHANGELOG section, refresh the README docker tag, replicate three
gates locally, run the quality gate, then tag. Every step is mechanical and
every mistake surfaces only at tag time as a dead tag. The release notes
themselves are the only editorial work; everything else can be generated and
reviewed in a PR, where the existing CI already runs the full quality gate.

## Goals

- `workflow_dispatch` produces a PR titled
  `chore(release): Prepare X.Y.Z distribution` with the complete diff.
- The version is inferred from conventional commits since the last tag;
  `feat` → minor, `fix` → patch, breaking (`!` or `BREAKING CHANGE:`) →
  minor while the major is 0 and major after 1.0; multiline breaking
  footers and reference trailers are recognized.
- The CHANGELOG section is generated: hand-written `## [Unreleased]`
  content is folded under the new version heading, then commit-derived
  bullets are appended as a safety net, deduplicated by PR number.
- The README install-images example is refreshed to the new version tag.
- The three release gates are replicated locally before the PR is opened;
  `ci.yml` runs the full quality gate on the PR.
- Merging the release PR tags `main` automatically (no manual
  `git tag && git push`).
- The same script is callable locally: `--dry-run` (preview, writes
  nothing) and `--no-pr` (edits + gates, uncommitted — the direct-commit
  path from the release process stays available).

## Non-goals

- No changesets, release-please, or any JavaScript tooling.
- No per-PR changeset discipline or bot nagging.
- No automation of editorial content: `### Known limitations` is filled by
  the maintainer in the PR (a TODO placeholder gates tagging).
- No automation of asset-matrix shape changes (the four-file change when a
  PHP version or platform is added) — flagged in the PR checklist instead.
- No change to the build, publish, and verification behavior in `release.yml`
  or `install-images.yml`, or to the RC pipeline. `install-images.yml` adds
  a version-specific run name solely so manual recovery runs can be verified.
  The workflow gates remain the sole release authority; local replication
  is an early-warning convenience.

## Anti-goals (what would make this a failure)

- A tag pushed on `main` for anything that is not a release merge.
- A release PR whose version was silently mis-inferred. The script must
  fail loudly rather than guess (no `feat`/`fix` since the last tag →
  refuse and require `--version`).
- Hand-written `## [Unreleased]` notes lost or duplicated during the fold.

## Constraints

- Lockstep versioning: both packages share the release version; the six
  bump spots are listed in `docs/release-process.md` Phase 1.
- The CHANGELOG section for `X.Y.Z` is extracted verbatim as the release
  notes (`scripts/release-notes.sh`); `create-release` fails on a missing
  or empty entry.
- House style since 0.3.15: `### Added / Fixed / Changed` plus a
  `### Known limitations` subsection; heading format `## [X.Y.Z] - YYYY-MM-DD`.
- Commits are conventional, PRs land as squash merges, and squash-commit
  subjects usually end with the PR number `(#NNN)`.
- Prereleases never go through this path (the RC pipeline is unchanged;
  `v*-rc*` tags are rejected by `create-release`).
- Repository artifacts in English; bash scripts reuse `scripts/lib-release.sh`
  helpers; script tests live in `scripts/tests/` following
  `test_release_notes.py`.

## Approaches considered

- **A. Local script only** (`scripts/prepare-release.sh`, no CI): the
  smallest possible change, but the generated diff gets no PR review and
  the full gate runs only after the edits are on `main`. Rejected.
- **B. release-please**: needs custom updaters for all six spots, does not
  generate the `Known limitations` house style, its version inference does
  not encode the pre-1.0 minor-breaks policy, and it adds a third-party
  dependency for logic this repo ends up rewriting anyway. Rejected.
- **C. Changesets**: strong on per-PR note authorship, but it versions
  `package.json` files that do not exist here (Rust + PHP repo), so the
  same custom bump glue is still required, plus ghost `package.json`
  shims and a per-PR discipline. The gain over editing notes inside the
  release PR is nil for a project this size. Rejected.
- **D. Self-hosted release-PR pipeline (picked)**: one bash script does
  inference + bumps + generation + gates; two thin workflows wrap it
  (open the PR, tag on merge). No new dependencies, no contributor
  discipline, the tag-driven pipeline is untouched, and the notes are
  polished where they will be read: in the PR.

## Decided design

### Components

| Component | Role |
|---|---|
| `scripts/prepare-release.sh` | Inference, prevalidated six-spot bump, CHANGELOG generation, README refresh, gate replication. Defaults to `--dry-run`; also supports `--no-pr`, `--ci` (workflow mode), and `--version X.Y.Z` to override inference. |
| `.github/workflows/release-pr.yml` | `workflow_dispatch` on `main`; runs the script in `--ci` mode and opens the PR with `RELEASE_PR_TOKEN` (repository Contents and Pull requests read/write). The duplicate-PR search is quoted and fails closed. |
| `.github/workflows/release-tag.yml` | `push` to `main`; detects a release merge and pushes the `vX.Y.Z` tag. |
| `scripts/watch-release.sh` | Phase 4 helper: selects automatic runs by the fetched tag SHA, accepts explicit run IDs for manual recovery, validates the requested version, and bounds discovery/status polling. |
| `scripts/tests/test_prepare_release.py`, `scripts/tests/test_watch_release.py` | Unit tests for inference, fold, dedupe, editorial gate, six-spot preflight, workflow contracts, and run selection/recovery. |

### Version inference

- Base: last non-RC tag (`git describe --tags --abbrev=0`).
- Commits: subjects from `git log <tag>..HEAD --no-merges --format=%s` and
  full commit messages for breaking-change footer detection.
- `BREAKING CHANGE:` footer or `!` in the type position → minor while the
  major is 0, major after 1.0; `feat` → minor; `fix` → patch. Footer
  continuation lines and trailers such as `Refs #123` are supported.
- No `feat` and no `fix` since the last tag → fail loudly and suggest
  `--version X.Y.Z`. Chores, dependency bumps, docs, CI, and build commits
  alone do not justify a release on their own.
- `--version X.Y.Z` overrides inference (dedicated releases such as the
  PHP 8.6 distribution, refs #395). The override still must be strictly
  greater than the last tag.

### CHANGELOG generation

1. Fold: if `## [Unreleased]` has content, it moves verbatim under the new
   `## [X.Y.Z] - <today>` heading (hand-written notes are preserved
   byte-for-byte; a fresh `## [Unreleased]` heading is left behind).
2. Infer: commit subjects are grouped — `feat` → `### Added`, `fix` →
   `### Fixed`, `perf` → `### Changed` — as bullets cleaned of the
   conventional prefix (subject text kept, including the `(#NNN)` suffix).
3. Dedupe: a commit bullet is skipped when its PR number already appears
   in the folded Unreleased text. Commits without a PR number always
   append; the maintainer dedupes in PR review.
4. Always append a `### Known limitations` subsection containing a
   placeholder line: fill before merge.
5. Sections absent after steps 1–3 are created only when they have
   content (i.e. `Known limitations` always exists; `Added`/`Fixed`/
   `Changed` appear only if non-empty — matching how 0.4.0 was written).
6. Append the compare-link reference
   `[X.Y.Z]: https://github.com/Goopil/php-rabbit-rs/compare/v<old>...vX.Y.Z`
   to the link block at the bottom of the CHANGELOG (Keep a Changelog
   style, currently 36 entries); a missing link block is a hard failure.

The maintainer rewrites bullets into user-facing prose during PR review;
generation is a starting point, not the final text.

### Six-spot bump

Exactly the files from `docs/release-process.md` Phase 1:

1. `Cargo.toml` — `[workspace.package] version = "X.Y.Z"`.
2. `Cargo.lock` — `cargo update -w`.
3. `packages/laravel-queue/src/RabbitMqServiceProvider.php` —
   `EXTENSION_CONSTRAINT = '^X.Y.Z'`.
4. `packages/laravel-queue/src/Support/ExtensionConstraint.php` — docblock
   version mention.
5. `packages/laravel-queue/composer.json` — `ext-rabbit_rs` suggest text.
6. `docs/reference.md` — the five `^X.Y.Z` constraint mentions.

Sed patterns for spots 1 and 3 already exist in `release.yml`'s gates; the
others are new but analogous. Every spot is validated before any file is
changed and its replacement count is checked; zero or unexpected matches
are a hard failure.

### README refresh

Replace `v<old>-php` with `v<new>-php` in the install-images example
(single occurrence, README line ~128; `latest-phpA.B` tags are not
touched). Zero matches is a hard failure.

### Gate replication (early warning only)

- Gate 1: `Cargo.toml` version equals the target version after the bump.
- Gate 2: `EXTENSION_CONSTRAINT` equals `^<version>`.
- Gate 3: `scripts/release-notes.sh X.Y.Z CHANGELOG.md` extracts a
  non-empty section. (The TODO-placeholder and Known-limitations checks
  run at tag time — see `release-tag.yml` — since the placeholder is
  present by design when the PR opens.)
- In `--no-pr` local mode, additionally run `rtk ./scripts/check.sh` and
  `rtk ./scripts/test-laravel.sh` (Unit + Feature without the extension); in
  `--ci` mode `ci.yml` covers the PR checks.

### Release PR (`release-pr.yml`)

- Trigger: `workflow_dispatch` (optional cron can be added later; not in
  the initial scope). Concurrency group `release-pr` to serialize
  dispatches.
- The workflow requires a repository secret `RELEASE_PR_TOKEN`, scoped to
  this repository with Contents read/write and Pull requests read/write;
  `GITHUB_TOKEN` cannot create PRs under the current repository settings.
- Steps: checkout `main` → `scripts/prepare-release.sh --ci` →
  `gh pr create` with the conventional title and a body containing:
  the inferred version and the commits considered, and a review checklist —
  fill Known limitations (TODO must be gone), matrix shape unchanged or the
  four-file change made, notes read as user-facing prose.
- Branch: `chore/release-prepare-X.Y.Z`. If an open PR already exists for
  the same version or branch, fail with a pointer to it instead of
  creating a second one.
- Quote the release title phrase in the search and fail closed if the API
  query fails; a failed check must never permit a duplicate PR.

### Auto-tag (`release-tag.yml`)

- Trigger: `push` to `main`.
- Detection: the head commit message matches
  `^chore\(release\): Prepare (\d+\.\d+\.\d+) distribution( #\d+)?$` —
  GitHub appends the PR number to squash-merge subjects, so the suffix is
  optional (builder check: without it, detection would never fire on a
  squash merge). Direct commits with the same message also count — the
  release process allows both.
- Safety checks before tagging, each a hard failure:
  1. the version parsed from the commit message equals the `Cargo.toml`
     version on `main`;
  2. tag `vX.Y.Z` does not already exist;
  3. `X.Y.Z` compares strictly greater than the last existing non-RC tag;
  4. `scripts/release-notes.sh X.Y.Z CHANGELOG.md` succeeds, the extracted
     section contains a `### Known limitations` heading, and the TODO
     placeholder is gone. This check lives here and not at PR-creation
     time: the placeholder is always present when the PR opens, so tag
     time is the only point where editorial completeness can be enforced
     (builder check).
- Action: create the lightweight tag exactly as the manual process does
  (`git tag vX.Y.Z && git push origin vX.Y.Z`), which triggers the
  unchanged `release.yml` pipeline (whose `create-release` gates run
  regardless).
- On a failed detection check the workflow fails loudly and nothing is
  tagged; the manual one-command fallback from the release process remains.

### Local modes

- `--dry-run`: prints the planned version, the commit classification, the
  generated CHANGELOG section, and the file diffs; writes nothing. It is
  also the default when no mode is supplied.
- `--no-pr`: performs all edits and gate replication, runs the Rust quality
  gate and Laravel Unit + Feature suite, and leaves changes uncommitted for
  manual review and commit (the direct-commit path).
- `--ci`: edits + gates + commit + push branch (PR opened by the workflow).

### Tests

`scripts/tests/test_prepare_release.py` and
`scripts/tests/test_watch_release.py`, following the existing
`test_release_notes.py` pattern (subprocess against fixture trees):

- inference: feat → minor, fix → patch, breaking → minor at 0.x and major
  after 1.0, multiline footers/trailers, none → failure, default dry-run,
  `--version` override and the strictly-greater rule;
- fold: Unreleased content preserved verbatim, fresh `[Unreleased]` left
  behind, heading format matches the house style;
- dedupe: PR number in Unreleased suppresses the commit bullet, unknown
  numbers append;
- editorial gate: fails while the placeholder is present, the
  `### Known limitations` heading is missing, or that section is empty;
- six-spot edits: each pattern is prevalidated before any file is changed
  and the resulting counts are checked;
- watcher: old-tag runs are ignored, workflow failures/timeouts surface,
  and a manually dispatched image run must identify the requested version.

## Left to the builder

- Exact sed/awk expressions for spots 4, 5 and 6 (crib the style of the
  `release.yml` gates and `validate-distribution.sh`).
- Workflow YAML plumbing: runners, checkout depth (needs tags for
  `git describe`), `gh` authentication, and the concurrency groups.
- Homebrew formula: nothing to do in the prep phase — confirm the formula
  bump stays post-release (`update-homebrew-formula.sh` already runs in
  `release.yml`).
- Decide whether `release-pr.yml` should also be runnable against a target
  branch other than `main` (default: no).
