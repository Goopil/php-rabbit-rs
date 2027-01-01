import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class PhpExtensionCoverageTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.helper = ROOT / "scripts/lib-php-ext-coverage.sh"

    def run_helper(self, command, env=None):
        process_env = os.environ.copy()
        process_env["COVERAGE_HELPER"] = str(self.helper)
        if env:
            process_env.update(env)
        return subprocess.run(
            ["bash", "-c", 'set -euo pipefail\nsource "$COVERAGE_HELPER"\n' + command],
            cwd=self.root,
            env=process_env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            check=False,
        )

    def fake_rustc(self, sysroot):
        bin_dir = self.root / "bin"
        bin_dir.mkdir(exist_ok=True)
        rustc = bin_dir / "rustc"
        rustc.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "--print" ] && [ "$2" = "sysroot" ]; then\n'
            '    printf "%s\\n" "$FAKE_RUSTC_SYSROOT"\n'
            'elif [ "$1" = "-vV" ]; then\n'
            '    printf "rustc fake\\nhost: fake-target\\n"\n'
            "else\n"
            "    exit 2\n"
            "fi\n"
        )
        rustc.chmod(0o755)
        return {
            "FAKE_RUSTC_SYSROOT": str(sysroot),
            "PATH": f"{bin_dir}{os.pathsep}{os.environ['PATH']}",
        }

    def test_llvm_tools_are_resolved_from_the_active_rustc_sysroot(self):
        sysroot = self.root / "active rust toolchain"
        llvm_bin = sysroot / "lib/rustlib/fake-target/bin"
        llvm_bin.mkdir(parents=True)
        for tool in ("llvm-profdata", "llvm-cov"):
            executable = llvm_bin / tool
            executable.write_text("#!/bin/sh\nexit 0\n")
            executable.chmod(0o755)

        result = self.run_helper(
            'php_ext_coverage_llvm_bin_dir "$PROJECT_ROOT"',
            {
                **self.fake_rustc(sysroot),
                "PROJECT_ROOT": str(self.root),
            },
        )

        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(result.stdout.strip(), str(llvm_bin))

    def test_missing_llvm_tools_report_the_active_toolchain_and_install_hint(self):
        sysroot = self.root / "active rust toolchain"
        (sysroot / "lib/rustlib/fake-target/bin").mkdir(parents=True)

        result = self.run_helper(
            'php_ext_coverage_llvm_bin_dir "$PROJECT_ROOT"',
            {
                **self.fake_rustc(sysroot),
                "PROJECT_ROOT": str(self.root),
            },
        )

        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("active Rust toolchain", result.stdout)
        self.assertIn("rustup component add llvm-tools-preview", result.stdout)

    def test_profile_collection_ignores_profiles_from_previous_runs(self):
        old_profile_dir = self.root / "target/debug"
        old_profile_dir.mkdir(parents=True)
        old_profile = old_profile_dir / "rabbit-rs-php-old.profraw"
        old_profile.touch()
        coverage_dir = self.root / "target/coverage"
        coverage_dir.mkdir(parents=True)

        result = self.run_helper(
            'profile_dir="$(php_ext_coverage_create_profile_dir "$COVERAGE_DIR")"\n'
            'touch "$profile_dir/rabbit-rs-php-current.profraw"\n'
            'php_ext_coverage_collect_profraw "$profile_dir"\n'
            'printf "%s\\n" "${PHP_EXT_COVERAGE_PROFRAW_FILES[@]}"',
            {"COVERAGE_DIR": str(coverage_dir)},
        )

        self.assertEqual(result.returncode, 0, result.stdout)
        profiles = result.stdout.splitlines()
        self.assertEqual(len(profiles), 1)
        self.assertTrue(profiles[0].endswith("/rabbit-rs-php-current.profraw"))
        self.assertTrue(old_profile.exists())
        self.assertNotIn(str(old_profile), profiles)

    def test_stub_minimum_rust_version_matches_workspace_msrv(self):
        workspace = (ROOT / "Cargo.toml").read_text()
        stub = (ROOT / "crates/rabbit-rs-php/zend-link-stubs/Cargo.toml").read_text()
        workspace_msrv = re.search(r'^rust-version = "([^"]+)"$', workspace, re.MULTILINE)
        stub_msrv = re.search(r'^rust-version = "([^"]+)"$', stub, re.MULTILINE)

        self.assertIsNotNone(workspace_msrv)
        self.assertIsNotNone(stub_msrv)
        self.assertEqual(stub_msrv.group(1), workspace_msrv.group(1))

    def test_ci_base_image_matches_pinned_toolchain(self):
        toolchain = (ROOT / "rust-toolchain.toml").read_text()
        dockerfile = (ROOT / ".github/docker/ci-base.Dockerfile").read_text()
        toolchain_version = re.search(r'^channel = "([^"]+)"$', toolchain, re.MULTILINE)
        image_version = re.search(r"^ARG RUST_VERSION=([^\s]+)$", dockerfile, re.MULTILINE)

        self.assertIsNotNone(toolchain_version)
        self.assertIsNotNone(image_version)
        self.assertEqual(image_version.group(1), toolchain_version.group(1))


if __name__ == "__main__":
    unittest.main()