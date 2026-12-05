import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]


class ExtensionRunnerDiscoveryTest(unittest.TestCase):
    def test_finds_runner_in_both_php_layouts(self):
        for layout in ("prefix", "extension"):
            with self.subTest(layout=layout), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                scripts = root / "scripts"
                scripts.mkdir()
                shutil.copy2(ROOT / "scripts/test-extension.sh", scripts)
                (scripts / "lib-extension.sh").write_text(
                    f'ext_project_root() {{ echo "{root}"; }}\n'
                    'ext_ensure_built() { :; }\n'
                    'ext_artifact_path() { echo /tmp/fake-extension; }\n'
                )
                prefix = root / "prefix"
                extension = root / "extension"
                build = prefix / "lib/php/build" if layout == "prefix" else extension / "build"
                build.mkdir(parents=True)
                (build / "run-tests.php").write_text("<?php\n")
                php = root / "php"
                php.write_text('#!/bin/sh\ncase "$2" in *PHP_VERSION*) echo 8.4.1;; *) echo RUNNER_FOUND >&2; exit 42;; esac\n')
                php.chmod(0o755)
                config = root / "php-config"
                config.write_text(
                    '#!/bin/sh\ncase "$1" in\n'
                    f'--version) echo 8.4.1;;\n--prefix) echo "{prefix}";;\n'
                    f'--extension-dir) echo "{extension}";;\nesac\n'
                )
                config.chmod(0o755)
                env = os.environ.copy()
                env.update(PHP_BIN=str(php), PHP_CONFIG=str(config))
                result = subprocess.run(["bash", str(scripts / "test-extension.sh")], env=env,
                                        text=True, capture_output=True)
                self.assertIn("RUNNER_FOUND", result.stderr, result.stderr)
                self.assertEqual(result.returncode, 42)


if __name__ == "__main__":
    unittest.main()
