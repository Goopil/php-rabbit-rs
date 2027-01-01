# Superseded: Self-Hosted Release Automation Implementation Plan

> This historical implementation plan was superseded on January 1, 2027.
> The current architecture and implementation status are in
> [`2027-01-01-release-please-design.md`](2027-01-01-release-please-design.md)
> and [`2027-01-01-release-please-implementation.md`](2027-01-01-release-please-implementation.md).

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Automate release preparation and tagging: one workflow dispatch opens a release PR (six version spots + CHANGELOG + README), and merging it tags `main`, triggering the existing `release.yml` pipeline unchanged.

**Architecture:** One bash script (`scripts/prepare-release.sh`) owns inference, bumping, generation, and gates, with pure `_subcommand` seams so tests run without git or network. Two thin workflows wrap it: `release-pr.yml` (dispatch → PR) and `release-tag.yml` (merge → tag). CI on the PR runs the existing quality gate; tag-time checks enforce editorial completeness.

**Tech Stack:** Bash (reusing `scripts/lib-release.sh`), GitHub Actions, Python `unittest` for script tests (CI runs `python3 -m unittest discover -s scripts/tests`).

**Spec:** `docs/plans/2026-12-31-release-automation-design.md` (approved 2026-12-31).

## Global Constraints

- All repository artifacts in English (AGENTS.md language policy).
- Portable in-place edits: use `perl -pi -e`, never `sed -i` (macOS BSD vs GNU divergence).
- Every file spot asserts its expected occurrence count before and after the edit; zero matches is a hard failure.
- Bash helpers: reuse `fail`/`ok` from `scripts/lib-release.sh` (source it via `SCRIPT_DIR`).
- Version format: `^[0-9]+\.[0-9]+\.[0-9]+$`; tags are `v` + version. RC tags (`v*-rc*`) never match.
- SemVer policy: breaking → minor while major is 0 and major after 1.0; `feat` → minor; `fix` → patch.
- Test runner: `python3 -m unittest discover -s scripts/tests` (exact CI invocation, ci.yml:408).
- Local cargo/quality commands use the `rtk` prefix (`rtk ./scripts/check.sh`).
- CHANGELOG house style: heading `## [X.Y.Z] - YYYY-MM-DD`; sections `### Added`, `### Fixed`, `### Changed`, `### Known limitations`.
- Known-limitations placeholder, exact string: `TODO: fill before merge`.
- PR title, exact: `chore(release): Prepare X.Y.Z distribution`.
- Never weaken `release.yml` gates or change release build/publish behavior or the RC pipeline. `install-images.yml` may add a version-specific run name for validating manual recovery runs.

## Review Focus

1. A CHANGELOG without a `## [Unreleased]` heading must hard-fail, never silently create one or lose content — pinned by `test_changelog_requires_unreleased_heading` (Task 2).
2. A `--version` value like `v0.5.0` or `0.5` must be rejected with a usage error, never coerced — pinned by `test_version_override_rejects_malformed` (Task 4).
3. A commit subject containing parentheses but no PR number (`fix(core): tweak (wip)`) must be appended, not deduplicated — pinned by `test_dedupe_ignores_non_pr_parentheticals` (Task 2).
4. A `Cargo.toml` containing dependency lines like `serde = { version = "1.0" }` must bump only the line-anchored `[workspace.package]` version — pinned by `test_bump_ignores_dependency_versions` (Task 3).
5. A squash merge whose title version differs from `Cargo.toml` (title edited post-hoc) must produce no tag and a failed workflow — pinned by `test_tag_workflow_verifies_cargo_version` (Task 6).

---

### Task 1: Script skeleton + version inference (`_infer`)

**Files:**
- Create: `scripts/prepare-release.sh`
- Create: `scripts/tests/test_prepare_release.py`
- Commit (no test cycle): `docs/plans/2026-12-31-release-automation-design.md` (already written and approved)

**Interfaces:**
- Produces: `scripts/prepare-release.sh _infer <current-version> <subjects-file>` → prints the next version to stdout, exit 0; prints a message suggesting `--version X.Y.Z` and exits 1 when no `feat`/`fix` subject is present; exits 2 on malformed `<current-version>`. Also produces the script skeleton with mode parsing used by Tasks 3–4.

- [ ] **Step 1: Commit the design doc**

```bash
git add docs/plans/2026-12-31-release-automation-design.md
git commit -m "docs(plans): Add the release automation design"
```

- [ ] **Step 2: Write the failing tests** in `scripts/tests/test_prepare_release.py`, following the `test_release_notes.py` pattern (module docstring, `ROOT = Path(__file__).resolve().parents[2]`, `SCRIPT = ROOT / "scripts/prepare-release.sh"`, subprocess helper `run_infer(current, subjects_text)` writing subjects to a temp file):

```python
def test_feat_bumps_minor(self):
    self.assertEqual(self.run_infer("0.4.0", "feat: Support PHP 8.6\n").stdout.strip(), "0.5.0")

def test_fix_bumps_patch(self):
    self.assertEqual(self.run_infer("0.4.0", "fix(core): Reject invalid AMQP short strings (#443)\n").stdout.strip(), "0.4.1")

def test_breaking_bumps_minor_while_pre_1(self):
    self.assertEqual(self.run_infer("0.4.0", "feat!: Rename pool API\n").stdout.strip(), "0.5.0")
    self.assertEqual(self.run_infer("0.4.0", "fix(core)!: Reject invalid names\n").stdout.strip(), "0.5.0")
    self.assertEqual(self.run_infer("0.4.0", "feat: X\n\nBREAKING CHANGE: pool API moved\n").stdout.strip(), "0.5.0")

def test_only_chores_fails(self):
    result = self.run_infer("0.4.0", "chore(deps): bump\n\ndocs: update\n")
    self.assertNotEqual(result.returncode, 0)
    self.assertIn("--version", result.stdout + result.stderr)

def test_malformed_current_version_fails(self):
    self.assertEqual(self.run_infer("v0.4.0", "feat: x\n").returncode, 2)
```

`BREAKING CHANGE:` detection scans every line of the subjects file (the main mode feeds full commit bodies via `git log --format=%B`, so footers are visible; the conventional-type pattern is line-anchored and in practice only matches real subject lines).

- [ ] **Step 3: Run tests to verify they fail**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: FAIL / module or file missing

- [ ] **Step 4: Implement the skeleton + `_infer`** in `scripts/prepare-release.sh`

Shebang `#!/usr/bin/env bash`, `set -euo pipefail`, source `scripts/lib-release.sh` via its own directory. Case dispatch on `$1`: `_infer` computes the bump from the subjects file — parse each line's leading type (`^([a-z]+)(\!)?(\([^)]*\))?:`), scan for `^BREAKING CHANGE:` lines; breaking → minor, else `feat` → minor, `fix` → patch; bump with awk on the `current` argument; other types are ignored. Emit `FAIL: no feat/fix since <current> — pass --version X.Y.Z` to stderr, exit 1, when neither appears. Mode parsing (`--dry-run|--no-pr|--ci`, `--version`) exists but errors "not implemented yet" for the non-`_infer` paths.

- [ ] **Step 5: Run tests to verify they pass**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: PASS

- [ ] **Step 6: Commit**

```bash
git add scripts/prepare-release.sh scripts/tests/test_prepare_release.py
git commit -m "feat(scripts): Add release version inference from conventional commits"
```

### Task 2: CHANGELOG generation (`_changelog`)

**Files:**
- Modify: `scripts/prepare-release.sh`
- Modify: `scripts/tests/test_prepare_release.py`

**Interfaces:**
- Consumes: subjects-file convention from Task 1.
- Produces: `scripts/prepare-release.sh _changelog <version> <YYYY-MM-DD> <subjects-file>` — edits `CHANGELOG.md` in the working directory, exit 0; hard-fails (exit 1) when the `## [Unreleased]` heading or the trailing compare-link block is absent. Test helper `run_changelog(tmpdir, changelog_text, subjects_text)` copies the changelog into a temp cwd and returns the subprocess result.

- [ ] **Step 1: Write the failing tests**

```python
FIXTURE_CHANGELOG = (
    "# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n- Folded hand-written fix (#443).\n\n"
    "## [0.4.0] - 2026-12-20\n\n### Added\n\n- Old.\n\n"
    "[0.4.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.15...v0.4.0\n"
)

def test_folds_unreleased_and_appends_inferred_bullets(self):
    result = self.run_changelog(FIXTURE_CHANGELOG, "0.5.0", "feat: New pool API (#450)\nfix(core): Reject invalid AMQP short strings (#443)\n")
    out = read changelog text
    self.assertIn("## [0.5.0] - <date passed>", out)
    self.assertIn("- Folded hand-written fix (#443).", out)          # fold preserved verbatim
    self.assertIn("## [Unreleased]", out)                             # fresh heading left behind
    self.assertIn("- New pool API (#450)", out)                       # inferred bullet, prefix stripped
    self.assertNotIn("fix(core): Reject", out)                        # deduped by PR number 443
    self.assertIn("### Known limitations", out)
    self.assertIn("TODO: fill before merge", out)
    self.assertIn("[0.5.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.4.0...v0.5.0", out)

def test_dedupe_ignores_non_pr_parentheticals(self):
    result = self.run_changelog(FIXTURE_CHANGELOG, "0.5.0", "fix(core): tweak (wip)\n")
    self.assertIn("- tweak (wip)", read changelog text)

def test_requires_unreleased_heading(self):
    self.assertNotEqual(self.run_changelog("# Changelog\n\nno sections\n", "0.5.0", "feat: x\n").returncode, 0)

def test_requires_compare_link_block(self):
    self.assertNotEqual(self.run_changelog("# Changelog\n\n## [Unreleased]\n\n- x\n", "0.5.0", "feat: x\n").returncode, 0)

def test_no_empty_sections_created(self):
    result = self.run_changelog(FIXTURE_CHANGELOG, "0.5.0", "fix: only a fix (#999)\n")
    out = read changelog text between "## [0.5.0]" and "## [0.4.0]"
    self.assertNotIn("### Added", out)   # nothing to put in Added
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: FAIL (unknown subcommand)

- [ ] **Step 3: Implement `_changelog`**

Algorithm (pinned by the design doc, `awk`-based like `release-notes.sh`): locate `## [Unreleased]`; capture its body verbatim up to the next `## [`; rebuild the file as: `## [version] - date` + Unreleased body + inferred bullets merged into existing `###` sections (create `### Added`/`### Fixed`/`### Changed` only when a bullet needs it) + `### Known limitations` with the exact placeholder line `- TODO: fill before merge.` + `## [Unreleased]` + the rest of the file; then append `[version]: .../compare/v<old>...v<version>` after the last `[...]:` link line (old version = the previous heading's version, i.e. `0.4.0` in the fixture, parsed from the heading that followed Unreleased). Bullet grouping: `feat` → Added, `fix` → Fixed, `perf` → Changed; strip the conventional prefix, keep the rest including `(#NNN)`. Dedupe: skip a bullet whose `(#NNN)` number appears anywhere in the folded Unreleased body.

- [ ] **Step 4: Run tests to verify they pass**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add scripts/prepare-release.sh scripts/tests/test_prepare_release.py
git commit -m "feat(scripts): Generate CHANGELOG release sections from commits"
```

### Task 3: Six-spot bump + gates (`_bump`, `_gates`, `_notes_complete`)

**Files:**
- Modify: `scripts/prepare-release.sh`
- Modify: `scripts/tests/test_prepare_release.py`

**Interfaces:**
- Produces:
  - `scripts/prepare-release.sh _bump <old-version> <new-version>` — edits the working tree in place; runs the four constraint spots + README + `cargo update -w` skipped (main mode runs cargo, so tests work on fixture trees without a workspace).
  - `scripts/prepare-release.sh _gates <version>` — runs gates 1–3 in the working directory (see below), `ok`/`fail` output, exit 0/1.
  - `scripts/prepare-release.sh _notes_complete <version>` — runs `scripts/release-notes.sh <version> CHANGELOG.md`, then checks the extracted notes contain `### Known limitations` and do not contain `TODO: fill before merge`; exit 0/1.
- Test helper: `make_fixture(tmpdir)` writes minimal copies of the four constraint files + Cargo.toml + README + CHANGELOG with the 0.4.0 values from the repo, `run_bump`/`run_gates`/`run_notes_complete` subprocess helpers executing in the fixture cwd.

- [ ] **Step 1: Write the failing tests**

```python
def test_bump_replaces_all_six_spots(self):
    fixture = self.make_fixture()          # Cargo.toml: version = "0.4.0"; provider: EXTENSION_CONSTRAINT = '^0.4.0';
                                           # ExtensionConstraint.php docblock: (ext-rabbit_rs ^0.4.0); composer.json: (^0.4.0);
                                           # reference.md: five `^0.4.0` mentions; README: v0.4.0-php8.5-alpine
    run_bump(fixture, "0.4.0", "0.5.0")
    assert cargo.toml contains 'version = "0.5.0"'
    assert provider contains "EXTENSION_CONSTRAINT = '^0.5.0'"
    assert extension_constraint.php contains "^0.5.0"
    assert composer.json contains "(^0.5.0)"
    assert reference.md contains exactly 5 occurrences of "^0.5.0"
    assert readme contains "v0.5.0-php8.5-alpine"

def test_bump_ignores_dependency_versions(self):
    fixture with extra Cargo.toml line: serde = { version = "1.0", features = ["derive"] }
    run_bump(...); assert serde line unchanged

def test_bump_zero_match_fails(self):
    fixture with reference.md constraint mentions removed; run_bump must exit non-zero and change nothing else is fine to assert non-zero only

def test_gates_pass_on_consistent_fixture(self):
    run_bump then run_gates("0.5.0") → exit 0

def test_gates_fail_on_constraint_mismatch(self):
    fixture bumped in Cargo.toml only; run_gates("0.5.0") → exit non-zero

def test_notes_complete_fails_while_placeholder_present(self):
    changelog fixture with 0.5.0 section containing the TODO placeholder → run_notes_complete non-zero
def test_notes_complete_fails_without_known_limitations(self):
    changelog fixture with 0.5.0 section lacking the subsection → non-zero
def test_notes_complete_passes_when_filled(self):
    section with "### Known limitations\n\n- None." → exit 0
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: FAIL (unknown subcommand)

- [ ] **Step 3: Implement `_bump`, `_gates`, `_notes_complete`**

`_bump` — per spot, one `perl -pi -e` with an occurrence count asserted via `grep -c` first:
1. `Cargo.toml`: first line matching `^version = "` → `version = "<new>"` (line-anchored; count 1).
2. Constraint spots, literal `\^<old>` → `\^<new>` with counts: `RabbitMqServiceProvider.php` 1, `ExtensionConstraint.php` 1, `composer.json` 1, `docs/reference.md` 5.
3. README: `v<old>-php` → `v<new>-php` (count 1).
Hard-fail whenever a count is not the expected one.

`_gates` — replicate `release.yml` gates verbatim (patterns already proven):
- gate 1: `grep '^version' Cargo.toml | head -1 | cut -d'"' -f2` equals `<version>`;
- gate 2: `sed -n "s/.*EXTENSION_CONSTRAINT = '\([^']*\)'.*/\1/p" packages/laravel-queue/src/RabbitMqServiceProvider.php` equals `^<version>`;
- gate 3: `bash scripts/release-notes.sh <version> CHANGELOG.md > /dev/null`.

`_notes_complete` — extraction via `scripts/release-notes.sh <version> CHANGELOG.md` into a temp file, then the two content checks.

- [ ] **Step 4: Run tests to verify they pass**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add scripts/prepare-release.sh scripts/tests/test_prepare_release.py
git commit -m "feat(scripts): Bump the six release spots and replicate release gates"
```

### Task 4: Main modes + end-to-end dry run

**Files:**
- Modify: `scripts/prepare-release.sh`
- Modify: `scripts/tests/test_prepare_release.py`

**Interfaces:**
- Consumes: `_infer` (Task 1), `_changelog` (Task 2), `_bump`/`_gates`/`_notes_complete` (Task 3).
- Produces: `scripts/prepare-release.sh [--dry-run|--no-pr|--ci] [--version X.Y.Z]` (default `--dry-run`). In `--ci`: asserts a clean tree on `main`, discovers the last non-RC tag, collects commit messages `git log <tag>..HEAD --no-merges --format=%B`, runs inference (or the override), `_bump`, `cargo update -w`, `_gates`, then commits all changes as the PR title message and pushes branch `chore/release-prepare-X.Y.Z`; prints the PR body to stdout (version considered, commit classification, review checklist) and a final `PR_VERSION=X.Y.Z` line the workflow consumes. `--dry-run` prints the same plan and diff summary, writes nothing. In `--no-pr`: performs edits + `_gates` + `rtk ./scripts/check.sh`, leaves changes uncommitted.

- [ ] **Step 1: Write the failing end-to-end test** — build a real throwaway git repo in a temp dir: `git init`, one commit with 0.4.0 fixture files (Task 3 fixtures + CHANGELOG with Unreleased), tag `v0.4.0`, then commits `feat: New pool API (#450)` and `docs: x`; copy `scripts/prepare-release.sh` + `scripts/lib-release.sh` beside it; run `--dry-run` with cwd = the fixture repo (the script must operate on `$PWD`, not its own location — pin this in the implementation).

```python
def test_dry_run_infers_and_prints_plan_without_writing(self):
    result = self.run_prepare(["--dry-run"], fixture_repo)
    self.assertIn("0.5.0", result.stdout)
    self.assertIn("- New pool API (#450)", result.stdout)
    assert fixture repo worktree is still clean (git status --porcelain empty)

def test_version_override_rejects_malformed(self):
    self.assertNotEqual(self.run_prepare(["--version", "v0.5.0"], fixture_repo).returncode, 0)

def test_no_feat_fix_refuses_without_override(self):
    fixture repo whose post-tag commits are chores only → non-zero, message mentions --version
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: FAIL

- [ ] **Step 3: Implement the mode orchestration**

Arg parsing, `--version` regex validation (`^[0-9]+\.[0-9]+\.[0-9]+$`, exit 2 otherwise), clean-tree/main assertions (skipped for `--dry-run`), last tag via `git describe --tags --abbrev=0` filtered to non-RC, subject collection piped to a temp file, then the subcommands in order. `--ci` commit/push and PR-body printing per the Interfaces block. Version comparison helper for the override (strictly greater, numeric field compare).

- [ ] **Step 4: Run the full script test suite**

Run: `python3 -m unittest discover -s scripts/tests -v`
Expected: PASS (including the pre-existing `test_release_notes.py`)

- [ ] **Step 5: Commit**

```bash
git add scripts/prepare-release.sh scripts/tests/test_prepare_release.py
git commit -m "feat(scripts): Add release preparation modes with dry-run preview"
```

### Task 5: `release-pr.yml` workflow

**Files:**
- Create: `.github/workflows/release-pr.yml`
- Modify: `scripts/tests/test_prepare_release.py`

**Interfaces:**
- Consumes: `scripts/prepare-release.sh --ci` (Task 4).
- Produces: the dispatch workflow; a content-invariant test class `ReleasePrWorkflowTest` in the script test file (pattern of `test_release_workflow_attaches_changelog_to_generated_notes`).

- [ ] **Step 1: Write the failing test**

```python
def test_dispatch_workflow_runs_prepare_and_opens_pr(self):
    workflow = read ".github/workflows/release-pr.yml"
    assert "workflow_dispatch" in workflow
    assert "contents: write" and "pull-requests: write" in permissions
    assert 'fetch-depth: 0' in checkout step                    # tags needed by git describe
    assert "scripts/prepare-release.sh --ci" in workflow
    assert 'gh pr create' with '--title "chore(release): Prepare' in workflow
    assert "concurrency" group named release-pr in workflow
```

- [ ] **Step 2: Run test to verify it fails**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: FAIL (file missing)

- [ ] **Step 3: Implement the workflow**

`workflow_dispatch` on `main`; `permissions: { contents: write, pull-requests: write }`; single job on `ubuntu-latest`: checkout `fetch-depth: 0`; guard step `gh pr list --state open --search "chore(release): Prepare in:title"` → non-empty → `::error::` + exit 1; configure git identity (`github-actions[bot]`); run `scripts/prepare-release.sh --ci` capturing stdout to `${{ runner.temp }}/pr-body.md`; `gh pr create --base main --head chore/release-prepare-X.Y.Z --title "chore(release): Prepare X.Y.Z distribution" --body-file …` (version interpolated from the script output line `PR_VERSION=X.Y.Z` written to `$GITHUB_OUTPUT`).

- [ ] **Step 4: Run test to verify it passes**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add .github/workflows/release-pr.yml scripts/tests/test_prepare_release.py
git commit -m "ci(release): Open the release PR from a workflow dispatch"
```

### Task 6: `release-tag.yml` workflow (auto-tag on merge)

**Files:**
- Create: `.github/workflows/release-tag.yml`
- Modify: `scripts/tests/test_prepare_release.py`

**Interfaces:**
- Consumes: `scripts/prepare-release.sh _notes_complete` (Task 3); PR title convention (Global Constraints).
- Produces: the tag workflow + `ReleaseTagWorkflowTest` content invariants.

- [ ] **Step 1: Write the failing test**

```python
def test_tag_workflow_detects_release_merge_and_verifies_safety(self):
    workflow = read ".github/workflows/release-tag.yml"
    assert workflow triggers on push to main
    assert 'chore\\(release\\): Prepare ([0-9]+\\.[0-9]+\\.[0-9]+) distribution( #[0-9]+)?$' in workflow   # optional squash suffix
    assert the workflow compares the parsed version against the Cargo.toml version (grep '^version')      # Review Focus #5
    assert "scripts/prepare-release.sh _notes_complete" in workflow
    assert "git tag" and "git push origin" in workflow
    assert "fetch-depth: 0" in checkout step
```

- [ ] **Step 2: Run test to verify it fails**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: FAIL

- [ ] **Step 3: Implement the workflow**

`on: push: branches: [main]`; `permissions: { contents: write }`; checkout `fetch-depth: 0`; single step: regex-match `${{ github.event.head_commit.message }}` (first line) against the detection regex with the optional ` (#NNN)` suffix → no match: `ok "not a release commit"` exit 0 (most pushes); match: extract `X.Y.Z`, then the four safety checks in order — (1) version equals `grep '^version' Cargo.toml | head -1 | cut -d'"' -f2`; (2) `git rev-parse -q --verify refs/tags/vX.Y.Z` fails; (3) `X.Y.Z` strictly greater than `git describe --tags --abbrev=0` (numeric field compare); (4) `scripts/prepare-release.sh _notes_complete X.Y.Z`; then `git tag vX.Y.Z && git push origin vX.Y.Z`. Each failed check: `::error::` + exit 1, no tag.

- [ ] **Step 4: Run test to verify it passes**

Run: `python3 -m unittest discover -s scripts/tests -p "test_prepare_release.py" -v`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add .github/workflows/release-tag.yml scripts/tests/test_prepare_release.py
git commit -m "ci(release): Tag main automatically after a release PR merge"
```

### Task 7: Watch helper + documentation

**Files:**
- Create: `scripts/watch-release.sh`
- Modify: `.github/workflows/install-images.yml` (version-specific run name for manual recovery)
- Create: `scripts/tests/test_watch_release.py`
- Modify: `docs/release-process.md` (Phase 1, Phase 2, Phase 4 sections)
- Modify: `AGENTS.md` (Release Process section)

**Interfaces:**
- Produces: `scripts/watch-release.sh <version> [--release-run <id>] [--images-run <id>]`. Automatic runs are selected by the fetched tag commit SHA; explicit manual image runs are validated by workflow and version-specific run name. Run discovery and completion polling are bounded and covered by deterministic tests.

- [ ] **Step 1: Implement `scripts/watch-release.sh`**

Use the common script skeleton (`set -euo pipefail`, `lib-release.sh`); resolve the remote tag to a commit, query the matching workflow/event by `headSha`, validate run identity and conclusion, and bound polling. Allow explicit run IDs for manual recovery; add a version-bearing `run-name` to `install-images.yml` so a dispatch from a different branch SHA can still be checked against the requested tag.

- [ ] **Step 2: Update `docs/release-process.md`**

Phase 1 → dispatch `release-pr.yml` (requires `RELEASE_PR_TOKEN`), edit notes in the PR (fill Known limitations), matrix-shape changes remain manual. Phase 2 → automatic on merge via `release-tag.yml`; manual `git tag && git push` remains the documented fallback when the workflow is red. Phase 4 → `scripts/watch-release.sh X.Y.Z [--release-run ID] [--images-run ID]` matches automatic runs by SHA and supports an explicitly selected version-checked manual image run. Keep the gate table and hard rules unchanged (they still apply at tag time).

- [ ] **Step 3: Update `AGENTS.md`**

Release Process section: point the six-spot bump at `scripts/prepare-release.sh` (the pipeline enforces the same gates); document `RELEASE_PR_TOKEN`, Laravel Unit + Feature checks, and the watcher options. Keep the asset-count invariants and CHANGELOG requirements text current.

- [ ] **Step 4: Run the full quality gate**

Run: `rtk ./scripts/check.sh && python3 -m unittest discover -s scripts/tests -v && rtk ./scripts/test-laravel.sh`
Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add scripts/watch-release.sh docs/release-process.md AGENTS.md
git commit -m "docs(release): Document the automated release-PR pipeline"
```

## Follow-up review corrections (2027-01-01)

- [x] Use `RELEASE_PR_TOKEN` for the Release PR workflow, quote its duplicate search, and fail closed when that query errors.
- [x] Fix breaking-footer parsing, apply the full SemVer breaking bump, and validate all six release spots before writing.
- [x] Default preparation to dry-run, run Laravel Unit + Feature tests in `--no-pr`, and reject empty Known limitations sections.
- [x] Match automatic workflow runs to the fetched tag SHA, support explicit version-checked manual image runs, and bound polling.
- [x] Add focused regression tests and update the release-process guidance and design constraints.

## Additional review corrections (2027-01-01)

- [x] Recognize lowercase trailers without treating commit subjects as footers.
- [x] Validate release spots before modifying the CHANGELOG in either write mode.
- [x] Filter image runs by version before selecting the newest matching run.
- [x] Document the separate discovery and completion polling limits.
