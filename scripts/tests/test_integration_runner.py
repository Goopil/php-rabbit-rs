import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class IntegrationRunnerTest(unittest.TestCase):
    def test_runs_php_integration_suite_from_laravel_package(self):
        target = ROOT / "target"
        target.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=target) as tmp:
            root = Path(tmp)
            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copy2(ROOT / "scripts/test-integration.sh", scripts)
            (scripts / "lib-extension.sh").write_text(
                'ext_project_root() { printf "%s\\n" "$TEST_ROOT"; }\n'
                'ext_ensure_built() { :; }\n'
                'ext_artifact_path() { printf "%s\\n" "$TEST_ROOT/extension.so"; }\n'
                'ext_verify_loads() { :; }\n'
            )
            for name in ("lab-up.sh", "lab-ready.sh", "lab-down.sh"):
                script = scripts / name
                script.write_text("#!/bin/sh\nexit 0\n")
                script.chmod(0o755)
            package = root / "packages/laravel-queue"
            package.mkdir(parents=True)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            for name in ("docker", "composer", "cargo"):
                command = bin_dir / name
                command.write_text("#!/bin/sh\nexit 0\n")
                command.chmod(0o755)
            php = bin_dir / "php"
            php.write_text('#!/bin/sh\nprintf "%s\\n" "$PWD" > "$PHP_CWD_LOG"\n')
            php.chmod(0o755)
            log = root / "php-cwd"
            env = os.environ.copy()
            env.update(
                TEST_ROOT=str(root),
                PHP_BIN=str(php),
                PHP_CWD_LOG=str(log),
                PATH=f"{bin_dir}{os.pathsep}{env['PATH']}",
            )
            result = subprocess.run(
                ["bash", str(scripts / "test-integration.sh")],
                env=env,
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(Path(log.read_text().strip()), package)


if __name__ == "__main__":
    unittest.main()