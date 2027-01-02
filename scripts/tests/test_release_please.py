"""Regression tests for the Release Please integration."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[2]
NOTES_SYNC = ROOT / "scripts/release-please-notes.py"
REFERENCE_SYNC = ROOT / "scripts/sync-release-please-references.py"


def copy_release_fixture(root):
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())
    paths = [
        Path("Cargo.toml"),
        Path("Cargo.lock"),
        Path("version.txt"),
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


def next_patch_version(version):
    major, minor, patch = (int(part) for part in version.split("."))
    return f"{major}.{minor}.{patch + 1}"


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

    def test_does_not_add_editorial_placeholder_to_new_release_section(self):
        result, changelog = self.run_sync(
            "",
            "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
            "### Added\n\n- A feature.\n\n"
            "## [Unreleased]\n\n"
            "## [0.5.0] - 2026-12-31\n\nOld.\n\n"
            "[Unreleased]: https://example.test/compare/v0.5.0...HEAD\n",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        section = changelog.split("## [0.6.0]", 1)[1].split("## [0.5.0]", 1)[0]
        self.assertNotIn("### Known limitations", section)
        self.assertNotIn("TODO: fill before merge", changelog)
        self.assertNotIn("## [Unreleased]", changelog)
        self.assertNotIn("[Unreleased]:", changelog)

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

    def test_removes_only_the_stale_placeholder_and_preserves_human_notes(self):
        previous = (
            "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
            "### Known limitations\n\n- TODO: fill before merge\n"
            "- Manual compatibility note.\n\n## [0.5.0] - 2026-12-31\n\nOld.\n"
        )
        generated = (
            "## [0.7.0](https://example.test/compare/v0.6.0...v0.7.0) (2027-01-02)\n\n"
            "### Fixed\n\n- Another fix.\n\n## [Unreleased]\n\n"
            "## [0.6.0] - 2027-01-01\n\nOld.\n"
        )
        result, changelog = self.run_sync(previous, generated)
        self.assertEqual(result.returncode, 0, result.stderr)
        section = changelog.split("## [0.7.0]", 1)[1].split("## [0.6.0]", 1)[0]
        self.assertIn("- Manual compatibility note.", section)
        self.assertNotIn("TODO: fill before merge", changelog)
        self.assertNotIn("## [Unreleased]", changelog)

    def test_removes_stale_placeholder_when_no_human_limitations_remain(self):
        previous = (
            "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
            "### Known limitations\n\n- TODO: fill before merge\n\n"
            "## [0.5.0] - 2026-12-31\n\nOld.\n"
        )
        generated = (
            "## [0.7.0](https://example.test/compare/v0.6.0...v0.7.0) (2027-01-02)\n\n"
            "### Fixed\n\n- Another fix.\n\n"
            "### Known limitations\n\n- TODO: fill before merge\n\n"
            "## [0.6.0] - 2027-01-01\n\nOld.\n"
        )
        result, changelog = self.run_sync(previous, generated)
        self.assertEqual(result.returncode, 0, result.stderr)
        section = changelog.split("## [0.7.0]", 1)[1].split("## [0.6.0]", 1)[0]
        self.assertNotIn("### Known limitations", section)
        self.assertNotIn("TODO: fill before merge", changelog)

    def test_preserves_nonempty_unreleased_section(self):
        generated = (
            "## [0.6.0](https://example.test/compare/v0.5.0...v0.6.0) (2027-01-01)\n\n"
            "### Added\n\n- A feature.\n\n## [Unreleased]\n\n"
            "### Fixed\n\n- An unshipped fix.\n\n## [0.5.0] - 2026-12-31\n\nOld.\n\n"
            "[Unreleased]: https://example.test/compare/v0.5.0...HEAD\n"
        )
        result, changelog = self.run_sync("", generated)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("## [Unreleased]", changelog)
        self.assertIn("- An unshipped fix.", changelog)
        self.assertIn("[Unreleased]:", changelog)


class ReleaseReferenceSyncTest(unittest.TestCase):
    def run_sync(self, root):
        return subprocess.run(
            ["python3", str(REFERENCE_SYNC), "--root", str(root)],
            text=True,
            capture_output=True,
            check=False,
        )

    def prepare_version(self, root, version):
        (root / "version.txt").write_text(f"{version}\n")
        (root / ".release-please-manifest.json").write_text(json.dumps({".": version}) + "\n")

    def test_updates_version_references_and_preserves_surrounding_text(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_release_fixture(root)
            target_version = next_patch_version((root / "version.txt").read_text().strip())
            self.prepare_version(root, target_version)
            result = self.run_sync(root)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(f'version = "{target_version}"', (root / "Cargo.toml").read_text())
            self.assertIn(f"v{target_version}-php8.6-alpine", (root / "README.md").read_text())
            reference = (root / "docs/reference.md").read_text()
            self.assertIn("1.2.0", reference)
            self.assertEqual(len(re.findall(rf"\^{re.escape(target_version)}", reference)), 5)
            lock = tomllib.loads((root / "Cargo.lock").read_text())
            self.assertTrue((root / "Cargo.lock").read_text().startswith("# This file is automatically @generated"))
            packages = {
                package["name"]: package["version"]
                for package in lock["package"]
                if "source" not in package
            }
            self.assertEqual(packages["zend-link-stubs"], "0.0.0")
            self.assertEqual(packages["rabbit-rs-core"], target_version)
            checked = subprocess.run(
                ["python3", str(ROOT / "scripts/check-release-references.py"), "--root", tmp],
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(checked.returncode, 0, checked.stderr)

    def test_prevalidates_every_reference_before_writing(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_release_fixture(root)
            source_version = (root / "version.txt").read_text().strip()
            self.assert_prevalidation_failure(root, source_version)

    def test_prevalidation_remains_effective_after_a_simulated_release_bump(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_release_fixture(root)
            first_version = next_patch_version((root / "version.txt").read_text().strip())
            self.prepare_version(root, first_version)
            synchronized = self.run_sync(root)
            self.assertEqual(synchronized.returncode, 0, synchronized.stderr)
            self.assert_prevalidation_failure(root, first_version)

    def assert_prevalidation_failure(self, root, source_version):
        target_version = next_patch_version(source_version)
        self.prepare_version(root, target_version)
        reference = root / "docs/reference.md"
        original_reference = reference.read_text()
        corrupted_reference = original_reference.replace(f"^{source_version}", source_version, 1)
        self.assertNotEqual(corrupted_reference, original_reference)
        reference.write_text(corrupted_reference)
        original_cargo = (root / "Cargo.toml").read_text()
        original_composer = (root / "packages/laravel-queue/composer.json").read_text()
        result = self.run_sync(root)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("expected five extension constraints", result.stderr)
        self.assertEqual((root / "Cargo.toml").read_text(), original_cargo)
        self.assertEqual(
            (root / "packages/laravel-queue/composer.json").read_text(),
            original_composer,
        )


class ReleaseTagStateTest(unittest.TestCase):
    def git(self, root, *arguments):
        return subprocess.run(
            ["git", *arguments], cwd=root, text=True, capture_output=True, check=True
        )

    def create_repo(self, root, release_subject, release_version="0.6.0"):
        self.initialize_repo(root)
        (root / "CHANGELOG.md").write_text("Initial release history.\n")
        (root / "version.txt").write_text("0.5.0\n")
        self.git(root, "add", "CHANGELOG.md", "version.txt")
        self.git(root, "commit", "-q", "-m", "docs: add release history")
        self.git(root, "tag", "v0.5.0")
        (root / "version.txt").write_text(f"{release_version}\n")
        self.git(root, "add", "version.txt")
        self.git(root, "commit", "--allow-empty", "-q", "-m", release_subject)

    def initialize_repo(self, root):
        self.git(root, "init", "-q")
        self.git(root, "config", "user.name", "Release Test")
        self.git(root, "config", "user.email", "release-test@example.test")
        self.git(root, "config", "core.hooksPath", os.devnull)
        self.git(root, "config", "commit.gpgsign", "false")

    def create_bootstrap_repo(self, root, initial_version="0.5.0"):
        self.initialize_repo(root)
        (root / "CHANGELOG.md").write_text("Initial release history.\n")
        self.git(root, "add", "CHANGELOG.md")
        self.git(root, "commit", "-q", "-m", "docs: add release history")
        self.git(root, "tag", "v0.5.0")
        (root / "version.txt").write_text(f"{initial_version}\n")
        self.git(root, "add", "version.txt")
        self.git(root, "commit", "-q", "-m", "chore(release): initialize version file")

    def run_state(self, root, output, *arguments):
        return subprocess.run(
            [
                "python3",
                str(ROOT / "scripts/check-release-tag-state.py"),
                "--root",
                str(root),
                "--output",
                str(output),
                *arguments,
            ],
            text=True,
            capture_output=True,
            check=False,
        )

    def test_release_merge_without_tag_defers_release_please(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_repo(root, "docs: amend the release title")
            output = root / "github-output"
            result = self.run_state(root, output)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ready=false", output.read_text())
            self.assertIn("pending_version=0.6.0", output.read_text())

    def test_initial_version_file_matching_existing_tag_is_not_a_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_bootstrap_repo(root)
            output = root / "github-output"
            result = self.run_state(root, output)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ready=true", output.read_text())
            self.assertIn("initial_version=true", output.read_text())

    def test_initial_version_file_must_match_existing_tag_to_be_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_bootstrap_repo(root, "0.6.0")
            output = root / "github-output"
            result = self.run_state(root, output)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ready=false", output.read_text())
            self.assertIn("pending_version=0.6.0", output.read_text())
            self.assertIn("initial_version=false", output.read_text())

    def test_release_after_initial_version_adoption_remains_pending(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_bootstrap_repo(root)
            (root / "version.txt").write_text("0.6.0\n")
            self.git(root, "add", "version.txt")
            self.git(root, "commit", "-q", "-m", "chore(release): prepare 0.6.0")
            output = root / "github-output"
            result = self.run_state(root, output)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ready=false", output.read_text())
            self.assertIn("pending_version=0.6.0", output.read_text())
            self.assertIn("initial_version=false", output.read_text())

    def test_tag_workflow_skips_only_a_verified_initial_version_adoption(self):
        workflow = (ROOT / ".github/workflows/release-tag.yml").read_text()
        initial_check = workflow.index("scripts/check-release-tag-state.py --output")
        associated_prs = workflow.index('gh api "repos/${GITHUB_REPOSITORY}/commits/${CURRENT_SHA}/pulls"')
        self.assertLess(initial_check, associated_prs)
        self.assertIn('if [[ "${INITIAL_VERSION}" == "true" ]]; then', workflow)
        self.assertIn('INITIAL_VERSION=$(awk -F= \'$1 == "initial_version" { print $2 }\'', workflow)
        no_pr_guard = workflow[workflow.index("if ((PR_COUNT == 0)); then"):]
        self.assertIn("version.txt changed at ${CURRENT_SHA}, but no merged Release Please PR is associated", no_pr_guard)
        self.assertIn("exit 1", no_pr_guard)

    def test_tagging_accepts_squash_suffix_and_same_commit_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_repo(root, "chore(release): Prepare 0.6.0 distribution (#42)")
            release_sha = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=root, text=True, capture_output=True, check=True
            ).stdout.strip()
            output = root / "github-output"
            result = self.run_state(root, output, "--expect-current", "0.6.0")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ready=true", output.read_text())

            subprocess.run(["git", "tag", "v0.6.0"], cwd=root, check=True)
            output.write_text("")
            result = self.run_state(root, output, "--expect-current", "0.6.0")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ready=true", output.read_text())
            self.assertEqual(
                subprocess.run(
                    ["git", "rev-parse", "v0.6.0^{commit}"],
                    cwd=root,
                    text=True,
                    capture_output=True,
                    check=True,
                ).stdout.strip(),
                release_sha,
            )

    def test_release_tag_readiness_is_independent_of_commit_title(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_repo(root, "Merge pull request #42: revised title")
            result = self.run_state(root, root / "github-output", "--expect-current", "0.6.0")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("ready=true", (root / "github-output").read_text())

    def test_conflicting_tag_and_multiple_pending_releases_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_repo(root, "chore(release): Prepare 0.6.0 distribution")
            subprocess.run(["git", "tag", "v0.6.0", "v0.5.0"], cwd=root, check=True)
            result = self.run_state(root, root / "github-output")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("points to", result.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.create_repo(root, "chore(release): Prepare 0.6.0 distribution")
            (root / "version.txt").write_text("0.7.0\n")
            subprocess.run(["git", "add", "version.txt"], cwd=root, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "chore(release): Prepare 0.7.0 distribution"],
                cwd=root,
                check=True,
            )
            result = self.run_state(root, root / "github-output")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("multiple untagged", result.stderr)


class ReleasePleaseConfigTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.config_path = ROOT / ".release-please-config.json"
        cls.manifest_path = ROOT / ".release-please-manifest.json"
        cls.workflow_path = ROOT / ".github/workflows/release-pr.yml"
        cls.tag_workflow_path = ROOT / ".github/workflows/release-tag.yml"
        cls.ci_workflow_path = ROOT / ".github/workflows/ci.yml"
        cls.sync_script = (ROOT / "scripts/sync-release-please-references.py").read_text()
        cls.config = json.loads(cls.config_path.read_text())
        cls.manifest = json.loads(cls.manifest_path.read_text())
        cls.workflow = cls.workflow_path.read_text()
        cls.tag_workflow = cls.tag_workflow_path.read_text()
        cls.ci_workflow = cls.ci_workflow_path.read_text()

    def test_manifest_starts_from_the_current_release(self):
        current_version = (ROOT / "version.txt").read_text().strip()
        self.assertEqual(self.manifest, {".": current_version})

    def test_simple_strategy_uses_version_file_for_virtual_workspace(self):
        package = self.config["packages"]["."]
        self.assertEqual(package["release-type"], "simple")
        self.assertEqual(package["version-file"], "version.txt")
        self.assertNotIn("extra-files", package)
        self.assertTrue(self.config["bump-minor-pre-major"])
        self.assertFalse(self.config["include-component-in-tag"])
        self.assertEqual(self.config["pull-request-title-pattern"], "chore(release): Prepare ${version} distribution")

    def test_specific_synchronizer_replaces_unsafe_generic_markers(self):
        self.assertIn("version.txt", self.sync_script)
        self.assertIn("docs/reference.md", self.sync_script)
        self.assertIn("README.md version-pinned Docker tag", self.sync_script)
        for path in (
            "packages/laravel-queue/src/RabbitMqServiceProvider.php",
            "packages/laravel-queue/src/Support/ExtensionConstraint.php",
            "docs/reference.md",
            "README.md",
        ):
            with self.subTest(path=path):
                self.assertNotIn("x-release-please", (ROOT / path).read_text())

    def test_release_please_opens_prs_without_creating_releases(self):
        self.assertRegex(self.workflow, r"googleapis/release-please-action@[^\s]+")
        self.assertIn("push:", self.workflow)
        self.assertIn("branches: [main]", self.workflow)
        self.assertIn("skip-github-release: true", self.workflow)
        self.assertIn("secrets.RELEASE_PR_TOKEN", self.workflow)
        self.assertIn("scripts/sync-release-please-references.py", self.workflow)
        self.assertIn("scripts/check-release-tag-state.py", self.workflow)
        self.assertIn("workflow_dispatch:", self.workflow)
        self.assertIn("missing the autorelease: pending label", self.workflow)
        self.assertEqual(self.config["label"], "autorelease: pending")
        self.assertEqual(self.config["release-label"], "autorelease: tagged")

    def test_tagging_resolves_release_please_state_and_is_retryable(self):
        self.assertIn("autorelease: pending", self.tag_workflow)
        self.assertIn("autorelease: tagged", self.tag_workflow)
        self.assertIn("commits/${CURRENT_SHA}/pulls", self.tag_workflow)
        self.assertIn("no merged Release Please PR is associated", self.tag_workflow)
        self.assertIn("--expect-current", self.tag_workflow)
        self.assertIn("workflow run release-pr.yml", self.tag_workflow)
        self.assertIn("split(a, x, \"[.]\")", self.tag_workflow)
        self.assertIn("already points to this release commit", self.tag_workflow)
        self.assertIn("--check-complete", self.tag_workflow)
        self.assertIn("--check-complete", self.ci_workflow)

    def test_pr_association_lookup_uses_sha_and_release_label(self):
        jq_filter = (
            '[.[] | select(.merged_at != null and .base.ref == "main" and '
            'any(.labels[]?; .name == "autorelease: pending" or .name == "autorelease: tagged"))]'
        )
        self.assertIn(jq_filter, self.tag_workflow)
        associated_prs = [
            {
                "number": 42,
                "title": "Human-edited release title without a PR suffix",
                "merged_at": "2027-01-01T00:00:00Z",
                "base": {"ref": "main"},
                "labels": [{"name": "autorelease: pending"}],
            }
        ]
        result = subprocess.run(
            ["jq", "-c", jq_filter],
            input=json.dumps(associated_prs),
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), associated_prs)

    def test_release_tag_runs_are_not_canceled_by_main_pushes(self):
        self.assertNotIn("group: release-automation", self.workflow)
        self.assertNotIn("concurrency:", self.tag_workflow)
        self.assertIn("group: release-pr-${{ github.ref }}", self.workflow)
        self.assertIn("cancel-in-progress: false", self.workflow)


class ReleaseReferenceCheckTest(unittest.TestCase):
    def run_check(self, root=ROOT):
        return subprocess.run(
            ["python3", str(ROOT / "scripts/check-release-references.py"), "--root", str(root)],
            text=True,
            capture_output=True,
            check=False,
        )

    def copy_fixture(self, root):
        copy_release_fixture(root)

    def test_current_versions_are_coherent(self):
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_detects_a_stale_readme_reference(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.copy_fixture(root)
            readme = root / "README.md"
            current_version = (root / "version.txt").read_text().strip()
            stale_version = next_patch_version(current_version)
            original_readme = readme.read_text()
            stale_readme = original_readme.replace(
                f"v{current_version}-php", f"v{stale_version}-php", 1
            )
            self.assertNotEqual(stale_readme, original_readme)
            readme.write_text(stale_readme)
            result = self.run_check(root)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("README.md Docker tag", result.stderr)


if __name__ == "__main__":
    unittest.main()