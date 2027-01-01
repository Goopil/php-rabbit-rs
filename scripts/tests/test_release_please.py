"""Regression tests for the Release Please integration."""

import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[2]
NOTES_SYNC = ROOT / "scripts/release-please-notes.py"


class ReleasePleaseNotesTest(unittest.TestCase):
    def run_sync(self, old_text, new_text):
        with tempfile.TemporaryDirectory() as tmp:
            old = Path(tmp) / "old.md"
            changelog = Path(tmp) / "CHANGELOG.md"
            old.write_text(old_text)
            changelog.write_text(new_text)
            result = subprocess.run(
                ["python3", str(NOTES_SYNC), "--previous", str(old), "--changelog", str(changelog)],
                text=True,
                capture_output=True,
                check=False,
            )
            return result, changelog.read_text()

    def test_adds_editorial_placeholder_to_new_release_section(self):
        result, changelog = self.run_sync(
            "",
            "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
            "### Added\n\n- A feature.\n\n## [0.5.0] - 2026-12-31\n\nOld.\n",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        section = changelog.split("## [0.6.0]", 1)[1].split("## [0.5.0]", 1)[0]
        self.assertIn("### Known limitations", section)
        self.assertIn("TODO: fill before merge", section)

    def test_preserves_human_limitations_when_release_please_rebuilds_changelog(self):
        previous = (
            "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
            "### Added\n\n- A feature.\n\n"
            "### Known limitations\n\n- Manual compatibility note.\n"
            "- Manual deployment caveat.\n\n## [0.5.0] - 2026-12-31\n\nOld.\n"
        )
        generated = (
            "## [0.7.0](https://example.test/compare/v0.6.0...v0.7.0) (2027-01-02)\n\n"
            "### Fixed\n\n- Another fix.\n\n## [0.6.0] - 2027-01-01\n\nOld.\n"
        )
        result, changelog = self.run_sync(previous, generated)
        self.assertEqual(result.returncode, 0, result.stderr)
        section = changelog.split("## [0.7.0]", 1)[1].split("## [0.6.0]", 1)[0]
        self.assertIn("- Manual compatibility note.", section)
        self.assertIn("- Manual deployment caveat.", section)
        self.assertNotIn("TODO: fill before merge", section)


class ReleaseWorkspaceNormalizationTest(unittest.TestCase):
    def test_keeps_private_workspace_member_unpublished(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "crates/rabbit-rs-php/zend-link-stubs/Cargo.toml"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(
                '[package]\nname = "zend-link-stubs"\nversion = "0.6.0"\n'
                'publish = false\n'
            )
            lock = root / "Cargo.lock"
            lock.write_text(
                'version = 4\n\n[[package]]\nname = "zend-link-stubs"\nversion = "0.6.0"\n\n'
                '[[package]]\nname = "rabbit-rs-core"\nversion = "0.6.0"\n'
            )
            result = subprocess.run(
                ["python3", str(ROOT / "scripts/normalize-release-please-workspace.py"), "--root", tmp],
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn('version = "0.0.0"', manifest.read_text())
            normalized_lock = lock.read_text()
            self.assertIn('version = 4', normalized_lock)
            self.assertIn('name = "zend-link-stubs"\nversion = "0.0.0"', normalized_lock)
            self.assertIn('name = "rabbit-rs-core"\nversion = "0.6.0"', normalized_lock)

    def test_missing_lock_entry_fails_before_writing_manifest(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "crates/rabbit-rs-php/zend-link-stubs/Cargo.toml"
            manifest.parent.mkdir(parents=True)
            original = '[package]\nname = "zend-link-stubs"\nversion = "0.6.0"\npublish = false\n'
            manifest.write_text(original)
            (root / "Cargo.lock").write_text("version = 4\n")
            result = subprocess.run(
                ["python3", str(ROOT / "scripts/normalize-release-please-workspace.py"), "--root", tmp],
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(manifest.read_text(), original)


class ReleasePleaseConfigTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.config_path = ROOT / ".release-please-config.json"
        cls.manifest_path = ROOT / ".release-please-manifest.json"
        cls.workflow_path = ROOT / ".github/workflows/release-pr.yml"
        cls.tag_workflow_path = ROOT / ".github/workflows/release-tag.yml"
        cls.ci_workflow_path = ROOT / ".github/workflows/ci.yml"
        cls.config = json.loads(cls.config_path.read_text())
        cls.manifest = json.loads(cls.manifest_path.read_text())
        cls.workflow = cls.workflow_path.read_text()
        cls.tag_workflow = cls.tag_workflow_path.read_text()
        cls.ci_workflow = cls.ci_workflow_path.read_text()

    def test_manifest_starts_from_the_current_release(self):
        self.assertEqual(self.manifest, {".": "0.5.0"})

    def test_rust_workspace_and_pre_major_policy_are_configured(self):
        package = self.config["packages"]["."]
        self.assertEqual(package["release-type"], "rust")
        self.assertTrue(self.config["bump-minor-pre-major"])
        self.assertFalse(self.config["include-component-in-tag"])
        self.assertEqual(self.config["pull-request-title-pattern"], "chore(release): Prepare ${version} distribution")
        self.assertEqual(package["extra-files"][-1]["path"], "README.md")

    def test_extra_files_cover_every_non_rust_release_reference(self):
        package = self.config["packages"]["."]
        extras = package["extra-files"]
        by_path = {entry["path"]: entry for entry in extras}
        expected = {
            "packages/laravel-queue/src/RabbitMqServiceProvider.php",
            "packages/laravel-queue/src/Support/ExtensionConstraint.php",
            "packages/laravel-queue/composer.json",
            "docs/reference.md",
            "README.md",
        }
        self.assertTrue(expected.issubset(by_path))
        self.assertEqual(by_path["packages/laravel-queue/composer.json"]["type"], "json")
        self.assertEqual(
            by_path["packages/laravel-queue/composer.json"]["jsonpath"],
            "$.suggest.ext-rabbit_rs",
        )

        expected_markers = {
            "packages/laravel-queue/src/RabbitMqServiceProvider.php": 1,
            "packages/laravel-queue/src/Support/ExtensionConstraint.php": 1,
            "docs/reference.md": 5,
            "README.md": 1,
        }
        for path, count in expected_markers.items():
            with self.subTest(path=path):
                content = (ROOT / path).read_text()
                markers = re.findall(r"x-release-please-(?:start-)?version", content)
                self.assertEqual(len(markers), count)

    def test_release_please_opens_prs_without_creating_releases(self):
        self.assertRegex(self.workflow, r"googleapis/release-please-action@[^\s]+")
        self.assertIn("push:", self.workflow)
        self.assertIn("branches: [main]", self.workflow)
        self.assertIn("skip-github-release: true", self.workflow)
        self.assertIn("secrets.RELEASE_PR_TOKEN", self.workflow)
        self.assertEqual(self.config["label"], "autorelease: pending")
        self.assertEqual(self.config["release-label"], "autorelease: tagged")

    def test_tagging_resolves_release_please_state_and_is_retryable(self):
        self.assertIn("autorelease: pending", self.tag_workflow)
        self.assertIn("autorelease: tagged", self.tag_workflow)
        self.assertRegex(self.tag_workflow, re.compile(r"tag.*current|current.*tag", re.I | re.S))
        self.assertIn("--check-complete", self.tag_workflow)
        self.assertIn("--check-complete", self.ci_workflow)


class ReleaseReferenceCheckTest(unittest.TestCase):
    def run_check(self, root=ROOT):
        return subprocess.run(
            ["python3", str(ROOT / "scripts/check-release-references.py"), "--root", str(root)],
            text=True,
            capture_output=True,
            check=False,
        )

    def copy_fixture(self, root):
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())
        paths = [
            Path("Cargo.toml"),
            Path("Cargo.lock"),
            Path(".release-please-manifest.json"),
            Path("packages/laravel-queue/src/RabbitMqServiceProvider.php"),
            Path("packages/laravel-queue/src/Support/ExtensionConstraint.php"),
            Path("packages/laravel-queue/composer.json"),
            Path("docs/reference.md"),
            Path("README.md"),
        ]
        paths.extend(Path(member) / "Cargo.toml" for member in workspace["workspace"]["members"])
        for path in paths:
            destination = root / path
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / path, destination)

    def test_current_versions_are_coherent(self):
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_detects_a_stale_readme_reference(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.copy_fixture(root)
            readme = root / "README.md"
            readme.write_text(readme.read_text().replace("v0.5.0-php", "v0.4.0-php"))
            result = self.run_check(root)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("README.md Docker tag", result.stderr)


if __name__ == "__main__":
    unittest.main()