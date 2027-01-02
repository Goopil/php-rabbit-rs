# Release Please Implementation Status

**Status:** the Release Please migration is merged to `main`. Changelog
follow-up fixes are in PR #463; GitHub checks are in progress. Do not merge
release PR #462 or create a release tag until the follow-up is merged, its
updated changelog is reviewed, and the remaining first-release gates below
are complete.

## Implemented

- [x] Replace manual release preparation with an automatic Release Please
  workflow on pushes to `main`; skip GitHub release creation.
- [x] Configure a `simple` release backed by `version.txt`, pre-1.0 SemVer
  behavior, labels, and a prevalidated synchronizer for Cargo, Laravel,
  Composer, docs, and README.
- [x] Preserve optional human-written release limitations through generated
  PR updates; reject empty sections or unresolved placeholders when present.
- [x] Keep the unpublished `zend-link-stubs` package and lock entry at
  `0.0.0`; validate all other workspace package and distribution versions.
- [x] Keep the tag pipeline idempotent for a rerun on the same merge commit,
  reject conflicting tags, and transition the Release Please PR label only
  after a valid tag exists.
- [x] Gate Release Please on untagged release commits, keep tag runs outside
  the release-PR concurrency queue, and dispatch release-PR reconciliation
  after a tag completes.
- [x] Update release documentation and mark the previous self-hosted design
  and implementation plan as historical.
- [x] Add focused tests for generated release headings, note preservation,
  private workspace normalization, version drift, and Release Please
  configuration.
- [x] Treat the first `version.txt` addition as initialization only when it
  matches the latest reachable release tag; let the tag workflow skip that
  commit without weakening rejection of unassociated version changes.
- [x] Keep release-reference and prevalidation tests version-derived, including
  a simulated subsequent release bump.
- [x] Remove the generated limitations placeholder, clean empty `Unreleased`
  headings without discarding nonempty notes, and allow releases without a
  Known limitations section.

## Local verification performed

- [x] `rtk ./scripts/check.sh` — passed; 579 tests passed and 2 were skipped.
- [x] `rtk ./scripts/check-docs.sh` — passed.
- [x] `python3 -m unittest discover -s scripts/tests -v` — 45 tests passed.
- [x] `actionlint` — passed for `release-pr.yml`, `release-tag.yml`, and `ci.yml`.
- [x] Release references and strict notes check — passed at the current
  `0.5.0` version.
- [x] `git diff --check` — passed.
- [x] `PYTHONDONTWRITEBYTECODE=1 rtk python3 -m unittest discover -s scripts/tests -v`
  — 50 tests passed, including bootstrap, mismatch, later-bump, and reference
  prevalidation regressions.
- [x] `rtk ./scripts/check.sh` — passed; 579 Rust tests passed and 2 were
  skipped. Dependency checks passed with the existing duplicate-version
  warnings documented below.
- [x] `rtk actionlint .github/workflows/release-tag.yml` — passed.
- [x] `PYTHONDONTWRITEBYTECODE=1 rtk python3 -m unittest discover -s scripts/tests -v`
  — 54 tests passed, including optional limitations and empty/nonempty
  `Unreleased` handling.
- [x] Release reference coherence, strict release-note extraction,
  `check-docs.sh`, `actionlint`, and `git diff --check` — passed.
- [x] `rtk ./scripts/check.sh` — passed; 579 Rust tests passed and 2 were
  skipped. Dependency checks passed with the existing duplicate-version
  warnings documented below.

## Remaining before the first production release

- [x] Verify Release Please can use `RELEASE_PR_TOKEN`: it opened PR #462
  successfully, and that PR has the `autorelease: pending` label.
- [ ] Verify the `autorelease: tagged` label can be applied during the tag
  workflow. The user confirmed `MIRROR_TOKEN` is configured, but no tag push
  has been exercised in this task.
- [ ] In a disposable GitHub repository, run two full release-PR/tag cycles;
  during one cycle, edit `Known limitations`, push another conventional
  commit to `main`, and verify the edit remains in the updated PR.
- [ ] Require green CI on PR #463 and merge it; then confirm Release Please
  updates #462 without an empty `Unreleased` section or generated placeholder.
  Review #462 before any merge or release tag.

Do not claim the two-cycle GitHub test passed until it has actually run in
the disposable repository. Dependency auditing reports duplicate-version
warnings for `synstructure`, `thiserror`/`thiserror-impl`, `windows-link`,
and `windows-sys`; advisories, bans, licenses, and sources all pass.