import hashlib
import itertools
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class DistributionValidationTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for relative in (
            "Cargo.toml",
            "rust-toolchain.toml",
            "composer.json",
            "packages/laravel-queue/composer.json",
            "packages/laravel-queue/src/RabbitMqServiceProvider.php",
            "release/pie-matrix.json",
            ".github/workflows/release.yml",
            "docs/reference.md",
            "scripts/lib-release.sh",
            "scripts/split-laravel-package.sh",
            "scripts/validate-distribution.sh",
        ):
            destination = self.root / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / relative, destination)

    def validate(self, *args):
        env = os.environ.copy()
        env.pop("GITHUB_REF", None)
        return subprocess.run(
            ["bash", str(self.root / "scripts/validate-distribution.sh"), *args],
            cwd=self.root,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )

    def test_current_metadata_covers_the_release_matrix(self):
        matrix = json.loads((self.root / "release/pie-matrix.json").read_text())
        actual = {
            (item["php"], item["arch"], item["os"], item["libc"], item["thread_safety"])
            for item in matrix["matrix"]
        }
        expected = {
            (php, arch, "linux", libc, ts)
            for php, arch, libc, ts in itertools.product(
                ("8.2", "8.3", "8.4", "8.5", "8.6"),
                ("x86_64", "arm64"),
                ("glibc", "musl"),
                ("nts", "zts"),
            )
            # 8.6 ships nts only: upstream 8.6-zts tags alias CLI builds.
            if (php, ts) != ("8.6", "zts")
        }
        expected.update(
            (php, "arm64", "darwin", "bsdlibc", "nts")
            for php in ("8.2", "8.3", "8.4", "8.5", "8.6")
        )
        self.assertEqual(actual, expected)
        self.assertEqual(len(matrix["matrix"]), len(expected))
        result = self.validate()
        self.assertEqual(result.returncode, 0, result.stdout)

    def test_missing_matrix_entry_is_rejected(self):
        matrix_path = self.root / "release/pie-matrix.json"
        matrix = json.loads(matrix_path.read_text())
        matrix["matrix"][-1] = matrix["matrix"][0]
        matrix_path.write_text(json.dumps(matrix))
        result = self.validate()
        self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_mismatched_extension_constraint_is_rejected(self):
        cargo = self.root / "Cargo.toml"
        contents = cargo.read_text()
        version = next(line for line in contents.splitlines() if line.startswith("version = "))
        cargo.write_text(contents.replace(version, 'version = "99.0.0"', 1))
        result = self.validate()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("does not match the extension version policy", result.stdout)

    def test_workflow_matrix_drift_is_rejected(self):
        workflow = self.root / ".github/workflows/release.yml"
        before = 'php: ["8.2", "8.3", "8.4", "8.5", "8.6"]'
        contents = workflow.read_text()
        self.assertIn(before, contents)
        workflow.write_text(contents.replace(before, 'php: ["8.2", "8.3", "8.4", "8.5"]'))
        result = self.validate()
        self.assertNotEqual(result.returncode, 0, result.stdout)

    def test_toolchain_drift_is_rejected(self):
        matrix_path = self.root / "release/pie-matrix.json"
        matrix = json.loads(matrix_path.read_text())
        matrix["rust_toolchain"] = "0.0.0"
        matrix_path.write_text(json.dumps(matrix))
        result = self.validate()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("does not match rust-toolchain.toml", result.stdout)

    def test_prerelease_tags_are_rejected_before_creating_a_release(self):
        workflow = (self.root / ".github/workflows/release.yml").read_text()
        guard = workflow.split("      - name: Reject prerelease tags\n", 1)[1].split("\n      - name:", 1)[0]
        command = guard.split("        run: |\n", 1)[1]
        for tag, expected in (("v0.3.15-rc.1", 1), ("v0.3.15", 0)):
            env = os.environ.copy()
            env["GITHUB_REF_NAME"] = tag
            result = subprocess.run(["bash", "-c", command], env=env, capture_output=True)
            self.assertEqual(result.returncode, expected)
        self.assertLess(workflow.index("      - name: Reject prerelease tags"), workflow.index("      - name: Create GitHub Release"))

    def test_release_workflow_checks_downloaded_artifacts_before_publishing(self):
        workflow = (self.root / ".github/workflows/release.yml").read_text()
        verification = workflow.split("  verify-release:\n", 1)[1].split("\n  verify-pie-install:", 1)[0]
        publication = workflow.split("  publish-release:\n", 1)[1].split("\n  update-homebrew-formula:", 1)[0]
        self.assertIn('gh release download "$GITHUB_REF_NAME" --dir /tmp/assets', verification)
        self.assertIn('./scripts/validate-distribution.sh --release-dir /tmp/assets', verification)
        self.assertIn("verify-release]", publication)

    def test_artifact_checksums_are_verified(self):
        matrix = json.loads((self.root / "release/pie-matrix.json").read_text())
        version_line = next(
            line for line in (self.root / "Cargo.toml").read_text().splitlines()
            if line.startswith("version = ")
        )
        version = version_line.split('"')[1]
        artifact_dir = self.root / "test-artifacts"
        artifact_dir.mkdir()
        for item in matrix["matrix"]:
            base = f"php_rabbit_rs-v{version}_{item['artifact_suffix']}"
            archive = artifact_dir / f"{base}.zip"
            archive.write_bytes(base.encode())
            (artifact_dir / f"{base}.zip.sha256").write_text(
                hashlib.sha256(archive.read_bytes()).hexdigest() + "\n"
            )
            (artifact_dir / f"{base}.sbom.json").write_text(
                json.dumps({"bomFormat": "CycloneDX", "specVersion": "1.5"})
            )
        result = self.validate("--release-dir", str(artifact_dir))
        self.assertEqual(result.returncode, 0, result.stdout)
        archive.write_bytes(b"corrupt")
        result = self.validate("--release-dir", str(artifact_dir))
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("SHA-256 mismatch", result.stdout)
        archive.write_bytes(base.encode())
        (artifact_dir / f"{base}.sbom.json").write_text("{}")
        result = self.validate("--release-dir", str(artifact_dir))
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("invalid CycloneDX SBOM", result.stdout)


if __name__ == "__main__":
    unittest.main()
