"""Tests for scripts/prepare-release.sh subcommands."""

from pathlib import Path
import os
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/prepare-release.sh"


class InferVersionTest(unittest.TestCase):
    def run_infer(self, current, subjects_text, bodies_text=None):
        self.assertTrue(SCRIPT.is_file(), "prepare-release.sh is missing")
        with tempfile.TemporaryDirectory() as tmp:
            subjects = Path(tmp) / "subjects.txt"
            subjects.write_text(subjects_text)
            args = ["bash", str(SCRIPT), "_infer", current, str(subjects)]
            if bodies_text is not None:
                bodies = Path(tmp) / "bodies.txt"
                bodies.write_text(bodies_text)
                args.append(str(bodies))
            return subprocess.run(args, text=True, capture_output=True, check=False)

    def test_feat_bumps_minor(self):
        self.assertEqual(self.run_infer("0.4.0", "feat: Support PHP 8.6\n").stdout.strip(), "0.5.0")

    def test_fix_bumps_patch(self):
        result = self.run_infer("0.4.0", "fix(core): Reject invalid AMQP short strings (#443)\n")
        self.assertEqual(result.stdout.strip(), "0.4.1")

    def test_breaking_bumps_minor_while_pre_1(self):
        self.assertEqual(self.run_infer("0.4.0", "feat!: Rename pool API\n").stdout.strip(), "0.5.0")
        self.assertEqual(self.run_infer("0.4.0", "fix(core)!: Reject invalid names\n").stdout.strip(), "0.5.0")
        self.assertEqual(self.run_infer("0.4.0", "feat: X\n\nBREAKING CHANGE: pool API moved\n").stdout.strip(), "0.5.0")

    def test_multiline_breaking_footer_with_hash_trailer_bumps_minor(self):
        bodies = (
            "@@@rabbit-rs-commit@@@\nfix: Remove old API\n\n"
            "BREAKING CHANGE: remove the old pool method\n"
            "Callers must use the new builder instead.\n\nRefs #123\n"
        )
        result = self.run_infer("0.5.0", "fix: Remove old API\n", bodies)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "0.6.0")

    def test_lowercase_reference_trailer_preserves_breaking_footer_across_commits(self):
        bodies = (
            "@@@rabbit-rs-commit@@@\nfix: Remove old API\n\n"
            "BREAKING CHANGE: remove the old pool method\n"
            "Callers must use the new builder instead.\n\nrefs: #123\n"
            "@@@rabbit-rs-commit@@@\nfix: Correct another issue\n"
        )
        result = self.run_infer(
            "0.5.0", "fix: Remove old API\nfix: Correct another issue\n", bodies)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "0.6.0")

    def test_breaking_change_bumps_major_after_one(self):
        result = self.run_infer("1.2.3", "fix!: Remove old API\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "2.0.0")

    def test_only_chores_fails(self):
        result = self.run_infer("0.4.0", "chore(deps): bump\n\ndocs: update\n")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--version", result.stdout + result.stderr)

    def test_malformed_current_version_fails(self):
        self.assertEqual(self.run_infer("v0.4.0", "feat: x\n").returncode, 2)


FIXTURE_CHANGELOG = (
    "# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n- Folded hand-written fix (#443).\n\n"
    "## [0.4.0] - 2026-12-20\n\n### Added\n\n- Old.\n\n"
    "[Unreleased]: https://github.com/Goopil/php-rabbit-rs/compare/v0.4.0...HEAD\n"
    "[0.4.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.3.15...v0.4.0\n"
)


class ChangelogTest(unittest.TestCase):
    def run_changelog(self, changelog_text, version, subjects_text, date="2026-12-31"):
        self.assertTrue(SCRIPT.is_file(), "prepare-release.sh is missing")
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "CHANGELOG.md").write_text(changelog_text)
            subjects = Path(tmp) / "subjects.txt"
            subjects.write_text(subjects_text)
            result = subprocess.run(
                ["bash", str(SCRIPT), "_changelog", version, date, str(subjects)],
                text=True, capture_output=True, check=False, cwd=tmp,
            )
            self.changelog_out = (Path(tmp) / "CHANGELOG.md").read_text()
            return result

    def section(self, version):
        return self.changelog_out.split(f"## [{version}] - ", 1)[1].split("\n## [", 1)[0]

    def test_folds_unreleased_and_appends_inferred_bullets(self):
        result = self.run_changelog(
            FIXTURE_CHANGELOG, "0.5.0",
            "feat: New pool API (#450)\nfix(core): Reject invalid AMQP short strings (#443)\n",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        out = self.changelog_out
        self.assertIn("## [0.5.0] - 2026-12-31", out)
        self.assertIn("- Folded hand-written fix (#443).", out)   # fold preserved verbatim
        self.assertIn("## [Unreleased]", out)                     # fresh heading left behind
        self.assertIn("- New pool API (#450)", out)               # inferred bullet, prefix stripped
        self.assertNotIn("- Reject invalid AMQP short strings (#443)", out)  # deduped by PR number 443
        self.assertIn("### Known limitations", out)
        self.assertIn("TODO: fill before merge", out)
        self.assertIn("[0.5.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.4.0...v0.5.0", out)

    def test_dedupe_ignores_non_pr_parentheticals(self):
        result = self.run_changelog(FIXTURE_CHANGELOG, "0.5.0", "fix(core): tweak (wip)\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("- tweak (wip)", self.changelog_out)

    def test_requires_unreleased_heading(self):
        self.assertNotEqual(
            self.run_changelog("# Changelog\n\nno sections\n", "0.5.0", "feat: x\n").returncode, 0)

    def test_requires_compare_link_block(self):
        self.assertNotEqual(
            self.run_changelog("# Changelog\n\n## [Unreleased]\n\n- x\n", "0.5.0", "feat: x\n").returncode, 0)

    def test_no_empty_sections_created(self):
        result = self.run_changelog(FIXTURE_CHANGELOG, "0.5.0", "fix: only a fix (#999)\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("### Added", self.section("0.5.0"))

    def test_missing_unreleased_heading_fails_loudly(self):
        # Without the heading the fold would silently no-op: it must fail
        # instead (the repo CHANGELOG regains '## [Unreleased]' at each
        # release; a missing one means the tool ran against the wrong file).
        no_unreleased = FIXTURE_CHANGELOG.replace("## [Unreleased]\n\n", "")
        result = self.run_changelog(no_unreleased, "0.5.0", "feat: X (#1)\n")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("## [Unreleased]", result.stderr)

    def test_two_consecutive_preparations_keep_order_and_compare_base(self):
        first = self.run_changelog(FIXTURE_CHANGELOG, "0.5.0", "feat: Pool API (#450)\n")
        self.assertEqual(first.returncode, 0, first.stderr)
        second = self.run_changelog(self.changelog_out, "0.6.0", "fix: Buffer outcomes (#999)\n")
        self.assertEqual(second.returncode, 0, second.stderr)
        out = self.changelog_out
        # Newest first: Unreleased, then 0.6.0, then 0.5.0, then 0.4.0.
        self.assertLess(out.index("## [Unreleased]"), out.index("## [0.6.0]"))
        self.assertLess(out.index("## [0.6.0]"), out.index("## [0.5.0]"))
        self.assertLess(out.index("## [0.5.0]"), out.index("## [0.4.0]"))
        self.assertIn("[0.6.0]: https://github.com/Goopil/php-rabbit-rs/compare/v0.5.0...v0.6.0", out)
        self.assertIn("[Unreleased]: https://github.com/Goopil/php-rabbit-rs/compare/v0.6.0...HEAD", out)

    def test_appended_bullets_keep_section_headings_on_their_own_line(self):
        result = self.run_changelog(
            FIXTURE_CHANGELOG, "0.5.0",
            "feat: New pool API (#450)\nfix(core): Buffer outcomes (#999)\n",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        out = self.section("0.5.0")
        self.assertNotIn(")###", out)
        self.assertRegex(out, r"(?m)^- Buffer outcomes \(#999\)$")
        self.assertRegex(out, r"(?m)^### Added$")


FIXTURE_CONSTRAINT = "^0.4.0"


class PrepareFixtureMixin(unittest.TestCase):
    """Builds a minimal release tree with the 0.4.0 values from the repo."""

    def make_fixture(self, extra_cargo_lines=(), reference_mentions=5):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / "packages/laravel-queue/src/Support").mkdir(parents=True)
        (root / "packages/laravel-queue/src").mkdir(parents=True, exist_ok=True)
        (root / "docs").mkdir()
        cargo = ['[workspace.package]\nversion = "0.4.0"\n']
        cargo.extend(extra_cargo_lines)
        (root / "Cargo.toml").write_text("".join(cargo))
        (root / "packages/laravel-queue/src/RabbitMqServiceProvider.php").write_text(
            "<?php\nprivate const EXTENSION_CONSTRAINT = '^0.4.0';\n")
        (root / "packages/laravel-queue/src/Support/ExtensionConstraint.php").write_text(
            "<?php\n * shape the package pins (ext-rabbit_rs ^0.4.0): on 0.x the caret admits\n")
        (root / "packages/laravel-queue/composer.json").write_text(
            '{"suggest": {"ext-rabbit_rs": "Required (^0.4.0)."}}\n')
        (root / "docs/reference.md").write_text(
            "requires ext-rabbit_rs ^0.4.0 loaded\n" * reference_mentions)
        (root / "README.md").write_text(
            "version-pinned tags (`v0.4.0-php8.5-alpine`), published on each release\n")
        return root

    def run_script(self, root, *args):
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            text=True, capture_output=True, check=False, cwd=root,
        )


class BumpTest(PrepareFixtureMixin):
    def read(self, root, rel):
        return (root / rel).read_text()

    def test_bump_replaces_all_six_spots(self):
        root = self.make_fixture()
        result = self.run_script(root, "_bump", "0.4.0", "0.5.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('version = "0.5.0"', self.read(root, "Cargo.toml"))
        self.assertIn("EXTENSION_CONSTRAINT = '^0.5.0'",
                      self.read(root, "packages/laravel-queue/src/RabbitMqServiceProvider.php"))
        self.assertIn("ext-rabbit_rs ^0.5.0",
                      self.read(root, "packages/laravel-queue/src/Support/ExtensionConstraint.php"))
        self.assertIn("(^0.5.0)", self.read(root, "packages/laravel-queue/composer.json"))
        reference = self.read(root, "docs/reference.md")
        self.assertEqual(reference.count("^0.5.0"), 5)
        self.assertEqual(reference.count("^0.4.0"), 0)
        self.assertIn("v0.5.0-php8.5-alpine", self.read(root, "README.md"))

    def test_bump_ignores_dependency_versions(self):
        root = self.make_fixture(extra_cargo_lines=(
            'serde = { version = "0.4.0", features = ["derive"] }\n',))
        result = self.run_script(root, "_bump", "0.4.0", "0.5.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('serde = { version = "0.4.0"', self.read(root, "Cargo.toml"))

    def test_bump_zero_match_fails(self):
        root = self.make_fixture(reference_mentions=0)
        result = self.run_script(root, "_bump", "0.4.0", "0.5.0")
        self.assertNotEqual(result.returncode, 0)

    def test_bump_validates_every_spot_before_writing(self):
        root = self.make_fixture(reference_mentions=6)
        files = (
            "Cargo.toml",
            "packages/laravel-queue/src/RabbitMqServiceProvider.php",
            "packages/laravel-queue/src/Support/ExtensionConstraint.php",
            "packages/laravel-queue/composer.json",
            "docs/reference.md",
            "README.md",
        )
        before = {rel: (root / rel).read_text() for rel in files}
        result = self.run_script(root, "_bump", "0.4.0", "0.5.0")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual({rel: (root / rel).read_text() for rel in files}, before)

    def test_gates_pass_on_consistent_fixture(self):
        root = self.make_fixture()
        self.assertEqual(self.run_script(root, "_bump", "0.4.0", "0.5.0").returncode, 0)
        changelog = (root / "CHANGELOG.md")
        changelog.write_text("## [0.5.0] - 2026-12-31\n\n### Known limitations\n\n- None.\n")
        result = self.run_script(root, "_gates", "0.5.0")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_gates_fail_on_constraint_mismatch(self):
        root = self.make_fixture()
        cargo = root / "Cargo.toml"
        cargo.write_text(cargo.read_text().replace("0.4.0", "0.5.0"))
        result = self.run_script(root, "_gates", "0.5.0")
        self.assertNotEqual(result.returncode, 0)


class NotesCompleteTest(PrepareFixtureMixin):
    def make_changelog(self, section_body):
        root = self.make_fixture()
        (root / "CHANGELOG.md").write_text(
            f"## [0.5.0] - 2026-12-31\n\n{section_body}\n\n## [0.4.0] - 2026-12-20\n\nOld.\n")
        return root

    def test_fails_while_placeholder_present(self):
        root = self.make_changelog(
            "### Fixed\n\n- Something.\n\n### Known limitations\n\n- TODO: fill before merge.")
        self.assertNotEqual(self.run_script(root, "_notes_complete", "0.5.0").returncode, 0)

    def test_fails_without_known_limitations(self):
        root = self.make_changelog("### Fixed\n\n- Something.")
        self.assertNotEqual(self.run_script(root, "_notes_complete", "0.5.0").returncode, 0)

    def test_fails_when_known_limitations_is_empty(self):
        root = self.make_changelog("### Fixed\n\n- Something.\n\n### Known limitations")
        self.assertNotEqual(self.run_script(root, "_notes_complete", "0.5.0").returncode, 0)

    def test_passes_when_filled(self):
        root = self.make_changelog(
            "### Fixed\n\n- Something.\n\n### Known limitations\n\n- None.")
        result = self.run_script(root, "_notes_complete", "0.5.0")
        self.assertEqual(result.returncode, 0, result.stderr)


class PrepareModeTest(PrepareFixtureMixin):
    def make_git_repo(self, post_tag_subjects=("feat: New pool API (#450)\n", "docs: x\n"),
                      reference_mentions=5):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        repo = Path(tmp.name)
        root = self.make_fixture(reference_mentions=reference_mentions)
        shutil.copytree(root, repo, dirs_exist_ok=True)
        (repo / "CHANGELOG.md").write_text(FIXTURE_CHANGELOG)
        def git(*args):
            subprocess.run(["git", "-c", "commit.gpgsign=false", *args], cwd=repo, check=True,
                           capture_output=True, text=True)
        git("init", "-q", "-b", "main")
        git("config", "user.name", "test")
        git("config", "user.email", "test@example.com")
        git("add", "-A")
        git("commit", "-qm", "base")
        git("tag", "v0.4.0")
        for subject in post_tag_subjects:
            git("commit", "--allow-empty", "-qm", subject.strip())
        return repo

    def run_prepare(self, repo, *args):
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            text=True, capture_output=True, check=False, cwd=repo,
        )

    def is_clean(self, repo):
        result = subprocess.run(["git", "status", "--porcelain"], cwd=repo,
                                capture_output=True, text=True, check=True)
        return result.stdout.strip() == ""

    def test_dry_run_infers_and_prints_plan_without_writing(self):
        repo = self.make_git_repo()
        result = self.run_prepare(repo, "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0.5.0", result.stdout)
        self.assertIn("- New pool API (#450)", result.stdout)
        self.assertTrue(self.is_clean(repo))

    def test_no_arguments_defaults_to_dry_run(self):
        repo = self.make_git_repo()
        result = self.run_prepare(repo)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("dry run: nothing written", result.stdout)
        self.assertTrue(self.is_clean(repo))

    def test_version_override_works_without_explicit_mode(self):
        repo = self.make_git_repo()
        result = self.run_prepare(repo, "--version", "0.6.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0.6.0", result.stdout)
        self.assertTrue(self.is_clean(repo))

    def test_version_override_rejects_malformed(self):
        repo = self.make_git_repo()
        result = self.run_prepare(repo, "--version", "v0.5.0")
        self.assertEqual(result.returncode, 2)
        self.assertIn("malformed --version", result.stderr)

    def test_no_feat_fix_refuses_without_override(self):
        repo = self.make_git_repo(post_tag_subjects=("chore(deps): bump\n",))
        result = self.run_prepare(repo, "--dry-run")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--version", result.stdout + result.stderr)

    def make_stub_bin(self):
        """rtk/cargo shims so --no-pr runs hermetically; calls land in $STUB_LOG."""
        bin_dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, bin_dir, ignore_errors=True)
        (bin_dir / "rtk").write_text(
            '#!/bin/sh\nprintf \'rtk %s\\n\' "$*" >> "$STUB_LOG"\n'
            'case "$*" in "./scripts/test-laravel.sh") exit ${LARAVEL_TEST_EXIT:-0};; esac\n'
            'exit ${RTK_EXIT:-0}\n')
        (bin_dir / "cargo").write_text(
            '#!/bin/sh\nprintf \'cargo %s\\n\' "$*" >> "$STUB_LOG"\nexit 0\n')
        for name in ("rtk", "cargo"):
            (bin_dir / name).chmod(0o755)
        return bin_dir

    def run_prepare_env(self, repo, env_extra, *args):
        env = dict(os.environ)
        env.update(env_extra)
        return subprocess.run(
            ["bash", str(SCRIPT), *args],
            text=True, capture_output=True, check=False, cwd=repo, env=env,
        )

    def make_stub_log(self):
        log = Path(tempfile.mkdtemp()) / "stub.log"
        self.addCleanup(shutil.rmtree, log.parent, ignore_errors=True)
        return log

    def test_no_pr_runs_edits_gates_and_quality_gate(self):
        repo = self.make_git_repo()
        log = self.make_stub_log()
        bin_dir = self.make_stub_bin()
        result = self.run_prepare_env(
            repo,
            {"PATH": f"{bin_dir}:{os.environ['PATH']}", "STUB_LOG": str(log)},
            "--no-pr",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        stub_calls = log.read_text()
        self.assertIn("rtk ./scripts/check.sh", stub_calls)
        self.assertIn("rtk ./scripts/test-laravel.sh", stub_calls)
        self.assertIn("cargo update -w", stub_calls)
        self.assertIn('version = "0.5.0"', (repo / "Cargo.toml").read_text())
        self.assertFalse(self.is_clean(repo))  # edits left uncommitted for review

    def test_no_pr_fails_when_quality_gate_fails(self):
        repo = self.make_git_repo()
        log = self.make_stub_log()
        bin_dir = self.make_stub_bin()
        result = self.run_prepare_env(
            repo,
            {"PATH": f"{bin_dir}:{os.environ['PATH']}", "STUB_LOG": str(log),
             "RTK_EXIT": "1"},
            "--no-pr",
        )
        self.assertNotEqual(result.returncode, 0)

    def test_no_pr_fails_when_laravel_constraint_tests_fail(self):
        repo = self.make_git_repo()
        log = self.make_stub_log()
        bin_dir = self.make_stub_bin()
        result = self.run_prepare_env(
            repo,
            {"PATH": f"{bin_dir}:{os.environ['PATH']}", "STUB_LOG": str(log),
             "LARAVEL_TEST_EXIT": "1"},
            "--no-pr",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rtk ./scripts/test-laravel.sh", log.read_text())

    def test_release_spot_validation_precedes_changelog_writes_in_write_modes(self):
        for mode in ("--no-pr", "--ci"):
            with self.subTest(mode=mode):
                repo = self.make_git_repo(reference_mentions=6)
                changelog = repo / "CHANGELOG.md"
                before = changelog.read_text()
                result = self.run_prepare(repo, mode)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(changelog.read_text(), before)
                self.assertTrue(self.is_clean(repo))

    def test_commit_body_conventional_lines_are_not_commit_subjects(self):
        # A `feat:` line inside a commit BODY must not trigger a minor bump or
        # a phantom bullet: only subjects classify (HeyDeer finding).
        repo = self.make_git_repo(
            post_tag_subjects=("docs: explain commit conventions\nfeat: Add a queue\n",))
        result = self.run_prepare(repo, "--dry-run")
        self.assertNotEqual(result.returncode, 0)  # docs-only subject: refuse
        self.assertNotIn("- Add a queue", result.stdout)

    def test_breaking_change_footer_in_body_bumps_minor(self):
        repo = self.make_git_repo(
            post_tag_subjects=("fix: something\n\nBREAKING CHANGE: pool API moved\n",))
        result = self.run_prepare(repo, "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0.5.0", result.stdout)

    def test_breaking_change_example_in_prose_does_not_bump_minor(self):
        # Only the trailing paragraph of a commit message is a footer block:
        # a BREAKING CHANGE example followed by prose is body text, and the
        # docs-only history must still be refused (conventional commits).
        repo = self.make_git_repo(post_tag_subjects=(
            "docs: explain release conventions\n"
            "Example:\n\nBREAKING CHANGE: remove the old API\n\n"
            "The footer above marks a breaking release.\n",))
        result = self.run_prepare(repo, "--dry-run")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("0.5.0", result.stdout)

    def test_fenced_breaking_example_at_end_of_body_is_not_a_footer(self):
        repo = self.make_git_repo(post_tag_subjects=(
            "docs: explain release conventions\n"
            "```text\nBREAKING CHANGE: remove the old API\n```\n",))
        result = self.run_prepare(repo, "--dry-run")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("0.5.0", result.stdout)

    def test_breaking_footer_survives_appended_co_author_trailer(self):
        # GitHub squash merges append a separate Co-authored-by paragraph
        # after the PR description: the breaking footer above it still counts.
        repo = self.make_git_repo(post_tag_subjects=(
            "fix: update pool\n\nBREAKING CHANGE: remove the old API\n\n"
            "Co-authored-by: A <a@example.org>\n",))
        result = self.run_prepare(repo, "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("0.5.0", result.stdout)

    def test_lowercase_trailer_after_breaking_footer_in_earlier_commit(self):
        repo = self.make_git_repo(post_tag_subjects=(
            "fix: update pool\n\nBREAKING CHANGE: remove the old API\n"
            "Use the new API.\n\nrefs: #123\n",
            "fix: another correction\n",
        ))
        result = self.run_prepare(repo, "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("release plan: 0.5.0", result.stdout)


class ReleasePrWorkflowTest(unittest.TestCase):
    CHECKOUT_PIN = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"

    def test_dispatch_workflow_runs_prepare_and_opens_pr(self):
        workflow = (ROOT / ".github/workflows/release-pr.yml").read_text()
        self.assertIn("workflow_dispatch", workflow)
        self.assertIn("contents: read", workflow)
        self.assertIn("token: ${{ secrets.RELEASE_PR_TOKEN }}", workflow)
        self.assertIn("fetch-depth: 0", workflow)
        self.assertIn("scripts/prepare-release.sh --ci", workflow)
        self.assertIn("chore(release): Prepare", workflow)
        self.assertIn("gh pr create", workflow)
        self.assertIn("secrets.RELEASE_PR_TOKEN", workflow)
        self.assertIn('"chore(release): Prepare" in:title', workflow)
        self.assertIn("if ! open_release_prs=$(gh pr list", workflow)
        self.assertIn("release-pr", workflow)
        self.assertIn("concurrency", workflow)

    def test_checkout_is_sha_pinned_like_the_other_workflows(self):
        workflow = (ROOT / ".github/workflows/release-pr.yml").read_text()
        self.assertIn("uses: " + self.CHECKOUT_PIN, workflow)


class ReleaseTagWorkflowTest(unittest.TestCase):
    CHECKOUT_PIN = "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"

    def test_tag_workflow_detects_release_merge_and_verifies_safety(self):
        workflow = (ROOT / ".github/workflows/release-tag.yml").read_text()
        self.assertIn("push:", workflow)
        self.assertIn("main", workflow)
        self.assertIn(
            "chore\\(release\\): Prepare ([0-9]+\\.[0-9]+\\.[0-9]+) distribution( \\([#][0-9]+\\))?$",
            workflow)
        self.assertIn("grep '^version'", workflow)          # Review Focus #5
        self.assertIn("scripts/prepare-release.sh _notes_complete", workflow)
        self.assertIn("git tag", workflow)
        self.assertIn("fetch-depth: 0", workflow)

    def test_squash_merge_subject_with_parenthesized_pr_number_matches(self):
        # GitHub squash subjects end with " (#NNN)" — literal parentheses
        # around a hash-prefixed number.
        pattern = (
            r"^chore\(release\): Prepare ([0-9]+\.[0-9]+\.[0-9]+) distribution( \([#][0-9]+\))?$")
        self.assertRegex("chore(release): Prepare 0.5.0 distribution (#453)", pattern)
        self.assertRegex("chore(release): Prepare 0.5.0 distribution", pattern)

    def test_tag_job_checkout_does_not_persist_github_token_credentials(self):
        # A persisted GITHUB_TOKEN header would override the MIRROR_TOKEN push
        # URL and re-trigger the recursion guard (release.yml never starts).
        workflow = (ROOT / ".github/workflows/release-tag.yml").read_text()
        self.assertIn("persist-credentials: false", workflow)

    def test_tag_is_pushed_with_the_pat_so_release_yml_fires(self):
        workflow = (ROOT / ".github/workflows/release-tag.yml").read_text()
        # GITHUB_TOKEN pushes do not trigger other workflows (recursion guard):
        # the tag push must use MIRROR_TOKEN or release.yml never starts.
        self.assertIn("MIRROR_TOKEN", workflow)
        self.assertIn("x-access-token:${MIRROR_TOKEN}@", workflow)
        self.assertNotIn('git push origin "v${VERSION}"', workflow)

    def test_checkout_is_sha_pinned_like_the_other_workflows(self):
        workflow = (ROOT / ".github/workflows/release-tag.yml").read_text()
        self.assertIn("uses: " + self.CHECKOUT_PIN, workflow)


class WatchReleaseScriptTest(unittest.TestCase):
    def test_runs_are_correlated_to_tag_sha_and_manual_images_runs_are_supported(self):
        script = (ROOT / "scripts/watch-release.sh").read_text()
        self.assertIn("headSha", script)
        self.assertIn("workflow_dispatch", script)
        self.assertIn("--images-run", script)
        self.assertIn("WATCH_MAX_POLLS", script)
        workflow = (ROOT / ".github/workflows/install-images.yml").read_text()
        self.assertIn("run-name:", workflow)
        self.assertIn("inputs.version", workflow)


if __name__ == "__main__":
    unittest.main()
