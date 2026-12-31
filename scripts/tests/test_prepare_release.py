"""Tests for scripts/prepare-release.sh subcommands."""

from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/prepare-release.sh"


class InferVersionTest(unittest.TestCase):
    def run_infer(self, current, subjects_text):
        self.assertTrue(SCRIPT.is_file(), "prepare-release.sh is missing")
        with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as subjects:
            subjects.write(subjects_text)
            path = subjects.name
        return subprocess.run(
            ["bash", str(SCRIPT), "_infer", current, path],
            text=True, capture_output=True, check=False,
        )

    def test_feat_bumps_minor(self):
        self.assertEqual(self.run_infer("0.4.0", "feat: Support PHP 8.6\n").stdout.strip(), "0.5.0")

    def test_fix_bumps_patch(self):
        result = self.run_infer("0.4.0", "fix(core): Reject invalid AMQP short strings (#443)\n")
        self.assertEqual(result.stdout.strip(), "0.4.1")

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


FIXTURE_CHANGELOG = (
    "# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n- Folded hand-written fix (#443).\n\n"
    "## [0.4.0] - 2026-12-20\n\n### Added\n\n- Old.\n\n"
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
        self.assertNotIn("fix(core): Reject", out)                # deduped by PR number 443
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


if __name__ == "__main__":
    unittest.main()
