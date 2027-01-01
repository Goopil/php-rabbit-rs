# Release Automation — Release Please

**Status:** approved and implemented locally on January 1, 2027. The first
real release remains gated on repository secrets and two-cycle validation in
a disposable GitHub repository.

## Goal

Automatically open or update one release PR from conventional commits on
`main`. A human reviews the generated version references and edits the
release notes before merging; the merge creates one tag, which starts the
existing distribution pipeline.

## Chosen architecture

- Use `googleapis/release-please-action` with a root manifest entry and the
  `simple` strategy backed by `version.txt`; the Cargo root is a virtual
  workspace, not a Rust package. Enable `bump-minor-pre-major`: `feat` is a
  minor bump, `fix` is a patch bump, breaking changes are minor before 1.0
  and major afterward.
- A project-specific synchronizer prevalidates and updates the Cargo
  workspace version and `Cargo.lock`, plus the Laravel extension constraint
  and docblock, Composer suggestion, the five references in `docs/reference.md`,
  and the version-pinned Docker example in `README.md`. Do not use generic
  marker replacements for those files: they can alter unrelated numbers or
  consume the Docker PHP-version suffix.
- Keep `zend-link-stubs` at its intentional `0.0.0` version. A narrow
  post-action reconciliation restores its manifest and lockfile entry;
  version-coherence checks cover every workspace package and distribution
  reference.
- Preserve optional human-authored `### Known limitations` notes when
  Release Please regenerates the PR. CI and tagging reject an empty section
  or unresolved placeholder when present; omit the section when there are no
  known limitations.
- Configure Release Please to skip GitHub release creation. On merge,
  `release-tag.yml` validates the PR, notes, version references, and ordering;
  it pushes the tag using `MIRROR_TOKEN` and marks the PR tagged. The existing
  `release.yml` remains the only artifact builder and publisher.
- Use `RELEASE_PR_TOKEN` to update the PR branch and open/update the PR so
  pull-request CI runs; use the least repository-scoped permissions needed
  for contents, pull requests, and labels.

## Reliability and safety

- No release PR is created without a releasable Conventional Commit.
- Only one pending release PR is allowed; an unlabelled legacy release PR
  stops automation for explicit cleanup instead of creating a duplicate.
- A rerun accepts an existing tag only when it points to the same merge
  commit. A moved or conflicting tag is a hard failure.
- Do not share a concurrency group between release PR updates and tagging.
  Tag runs must not be replaced by later `main` pushes; Release Please uses
  a separate bounded queue, and `release-tag.yml` dispatches it after a tag.
- GitHub release creation, artifact generation, publication, and the RC
  pipeline remain unchanged.
- Human release notes stay in `CHANGELOG.md`; optional notes belong in the
  `Known limitations` subsection, which automation preserves across generated
  updates and removes when it contains only the old placeholder. Release Please
  owns the generated commit-type groups.

## Validation gates

- Test the configuration, version references, private workspace exception,
  release-note extraction, and note preservation locally.
- Run CI and the repository quality gate before merging the migration.
- Before using it for a real release, exercise two consecutive complete
  release-PR/tag cycles in a disposable repository, including another `main`
  push while a release PR is being edited. Verify that only the custom tag
  workflow creates the tag and only `release.yml` creates the GitHub release.