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


if __name__ == "__main__":
    unittest.main()
