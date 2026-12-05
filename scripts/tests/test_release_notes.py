from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/release-notes.sh"


class ReleaseNotesTest(unittest.TestCase):
    def run_notes(self, version, changelog):
        self.assertTrue(SCRIPT.is_file(), "release notes extractor is missing")
        return subprocess.run(
            ["bash", str(SCRIPT), version, str(changelog)],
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
