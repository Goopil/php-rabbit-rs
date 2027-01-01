from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/release-notes.sh"


class ReleaseNotesTest(unittest.TestCase):
    def run_notes(self, version, changelog, check_complete=False):
        self.assertTrue(SCRIPT.is_file(), "release notes extractor is missing")
        arguments = ["bash", str(SCRIPT)]
        if check_complete:
            arguments.append("--check-complete")
        return subprocess.run(
            [*arguments, version, str(changelog)],
            text=True, capture_output=True, check=False,
        )

    def test_extracts_only_the_requested_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            changelog = Path(tmp) / "CHANGELOG.md"
            changelog.write_text(
                "## [Unreleased]\n\n## [0.3.15] - 2026-12-05\n\n"
                "### Known limitations\n\n- Failure records can be lost.\n\n"
                "## [0.3.14] - 2026-10-25\n\nOld release.\n"
            )
            result = self.run_notes("0.3.15", changelog)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Failure records can be lost.", result.stdout)
            self.assertNotIn("Old release.", result.stdout)

    def test_extracts_release_please_linked_heading(self):
        with tempfile.TemporaryDirectory() as tmp:
            changelog = Path(tmp) / "CHANGELOG.md"
            changelog.write_text(
                "## [0.6.0](https://github.com/Goopil/php-rabbit-rs/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
                "### Added\n\n- New feature.\n\n"
                "### Known limitations\n\n- None.\n\n"
                "## [0.5.0] - 2026-12-31\n\nOld release.\n"
            )
            result = self.run_notes("0.6.0", changelog)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("New feature.", result.stdout)
            self.assertIn("Known limitations", result.stdout)
            self.assertNotIn("Old release.", result.stdout)

    def test_strict_check_accepts_missing_limitations_section(self):
        with tempfile.TemporaryDirectory() as tmp:
            changelog = Path(tmp) / "CHANGELOG.md"
            changelog.write_text(
                "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
                "### Added\n\n- A feature.\n"
            )
            result = self.run_notes("0.6.0", changelog, check_complete=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("A feature.", result.stdout)

    def test_strict_check_accepts_explicit_none(self):
        with tempfile.TemporaryDirectory() as tmp:
            changelog = Path(tmp) / "CHANGELOG.md"
            changelog.write_text(
                "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
                "### Added\n\n- A feature.\n\n"
                "### Known limitations\n\n- None.\n"
            )
            result = self.run_notes("0.6.0", changelog, check_complete=True)
            self.assertEqual(result.returncode, 0, result.stderr)

    def test_strict_check_rejects_empty_and_placeholder_limitations(self):
        cases = {
            "empty": "### Known limitations\n\n### Fixed\n\n- A fix.\n",
            "placeholder": "### Known limitations\n\n- TODO: fill before merge\n",
        }
        for label, section in cases.items():
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                changelog = Path(tmp) / "CHANGELOG.md"
                changelog.write_text(f"## [0.6.0] - 2027-01-01\n\n{section}")
                result = self.run_notes("0.6.0", changelog, check_complete=True)
                self.assertNotEqual(result.returncode, 0)

    def test_rejects_missing_or_empty_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            changelog = Path(tmp) / "CHANGELOG.md"
            changelog.write_text("## [0.3.15] - 2026-12-05\n\n## [0.3.14] - 2026-10-25\n")
            for version in ("0.3.15", "0.3.16"):
                with self.subTest(version=version):
                    self.assertNotEqual(self.run_notes(version, changelog).returncode, 0)

    def test_release_workflow_attaches_changelog_to_generated_notes(self):
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        create = workflow.split("      - name: Create GitHub Release\n", 1)[1].split("\n  build-linux:", 1)[0]
        self.assertIn("bash ./scripts/release-notes.sh", create)
        self.assertIn('--notes-file "${RUNNER_TEMP}/release-notes.md" --generate-notes', create)
        self.assertLess(create.index("bash ./scripts/release-notes.sh"), create.index("gh release create"))


if __name__ == "__main__":
    unittest.main()
