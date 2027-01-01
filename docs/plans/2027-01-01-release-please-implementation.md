# Release Please Implementation Status

**Status:** implementation is prepared in the migration branch. GitHub-side
verification remains pending; do not use this automation for a real release
until the external gates below are complete.

## Implemented

- [x] Replace manual release preparation with an automatic Release Please
  workflow on pushes to `main`; skip GitHub release creation.
- [x] Configure a `simple` release backed by `version.txt`, pre-1.0 SemVer
  behavior, labels, and a prevalidated synchronizer for Cargo, Laravel,
  Composer, docs, and README.
- [x] Preserve edited release limitations through generated PR updates and
  reject missing, empty, or placeholder notes in CI and at tag time.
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

## Local verification performed

- [x] `rtk ./scripts/check.sh` — passed; 579 tests passed and 2 were skipped.
- [x] `rtk ./scripts/check-docs.sh` — passed.
- [x] `python3 -m unittest discover -s scripts/tests -v` — 45 tests passed.
- [x] `actionlint` — passed for `release-pr.yml`, `release-tag.yml`, and `ci.yml`.
- [x] Release references and strict notes check — passed at the current
  `0.5.0` version.
- [x] `git diff --check` — passed.

## Remaining before the first production release

- [ ] Configure `RELEASE_PR_TOKEN` with repository Contents read/write,
  Pull requests read/write, and Issues read/write permissions.
- [ ] Confirm `MIRROR_TOKEN` can push tags and that its pushes start the
  release-tag workflow.
- [ ] Verify the repository has the `autorelease: pending` and
  `autorelease: tagged` labels, or confirm Release Please creates them.
- [ ] In a disposable GitHub repository, run two full release-PR/tag cycles;
  during one cycle, edit `Known limitations`, push another conventional
  commit to `main`, and verify the edit remains in the updated PR.
- [ ] Require green CI on the migration PR, then merge the migration before
  enabling the first real release.

Do not claim the two-cycle GitHub test passed until it has actually run in
the disposable repository. Dependency auditing reports duplicate-version
warnings for `synstructure`, `thiserror`/`thiserror-impl`, `windows-link`,
and `windows-sys`; advisories, bans, licenses, and sources all pass.