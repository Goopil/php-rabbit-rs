"""Tests for scripts/watch-release.sh run selection and failure handling."""

from pathlib import Path
import os
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/watch-release.sh"
RELEASE_SHA = "a" * 40
STALE_SHA = "b" * 40


class WatchReleaseTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.bin_dir = self.tmp / "bin"
        self.bin_dir.mkdir()
        self.log = self.tmp / "gh.log"
        self.write_executable(
            "git",
            "#!/bin/sh\n"
            "case \"$1\" in\n"
            "  fetch) exit 0 ;;\n"
            "  rev-parse) printf '%s\\n' \"$RELEASE_SHA\" ;;\n"
            "  *) exit 2 ;;\n"
            "esac\n",
        )
        self.write_executable(
            "gh",
            "#!/bin/bash\n"
            "printf '%s\\n' \"$*\" >> \"$GH_LOG\"\n"
            "if [[ \"$1\" == run && \"$2\" == list ]]; then\n"
            "  if [[ \"$*\" == *release.yml* ]]; then\n"
            "    current=\"${MOCK_RELEASE_RUN_ID:-}\"; stale=\"${STALE_RELEASE_RUN_ID:-}\"\n"
            "  elif [[ \"$*\" == *install-images.yml* ]]; then\n"
            "    current=\"${MOCK_IMAGES_RUN_ID:-}\"; stale=\"${STALE_IMAGES_RUN_ID:-}\"\n"
            "  else\n"
            "    exit 2\n"
            "  fi\n"
            "  if [[ \"$*\" == *install-images.yml* && -n \"${MOCK_IMAGES_WRONG_VERSION_RUN_ID:-}\" ]]; then\n"
            "    if [[ \"$*\" == *'and .displayTitle == \"Install images v0.5.0\"'* && \"$*\" == *'displayTitle'* ]]; then\n"
            "      printf '%s\\n' \"$current\"\n"
            "    else\n"
            "      printf '%s\\n' \"$MOCK_IMAGES_WRONG_VERSION_RUN_ID\"\n"
            "    fi\n"
            "  elif [[ \"$*\" == *\"$RELEASE_SHA\"* ]]; then\n"
            "    printf '%s\\n' \"$current\"\n"
            "  else\n"
            "    printf '%s\\n' \"$stale\"\n"
            "  fi\n"
            "  exit 0\n"
            "fi\n"
            "if [[ \"$1\" == run && \"$2\" == view ]]; then\n"
            "  id=\"$3\"\n"
            "  case \"$id\" in\n"
            "    101) printf '101\\tRelease Pipeline\\tRelease Pipeline\\t%s\\tpush\\t%s\\t%s\\n' \"$RELEASE_SHA\" \"${RELEASE_STATUS:-completed}\" \"${RELEASE_CONCLUSION:-success}\" ;;\n"
            "    202) printf '202\\tInstall images\\t%s\\t%s\\t%s\\t%s\\t%s\\n' \"${IMAGES_TITLE:-Install images v0.5.0}\" \"${IMAGES_SHA:-$RELEASE_SHA}\" \"${IMAGES_EVENT:-release}\" \"${IMAGES_STATUS:-completed}\" \"${IMAGES_CONCLUSION:-success}\" ;;\n"
            "    204) printf '204\\tInstall images\\tInstall images v0.4.0\\t%s\\tworkflow_dispatch\\tcompleted\\tsuccess\\n' \"$RELEASE_SHA\" ;;\n"
            "    303|909) printf '%s\\t%s\\tInstall images v0.5.0\\t%s\\t%s\\tcompleted\\tsuccess\\n' \"$id\" \"${STALE_WORKFLOW:-Install images}\" \"$STALE_SHA\" \"${STALE_EVENT:-release}\" ;;\n"
            "    *) exit 2 ;;\n"
            "  esac\n"
            "  exit 0\n"
            "fi\n"
            "exit 2\n",
        )
        self.write_executable("sleep", "#!/bin/sh\nexit 0\n")

    def write_executable(self, name, contents):
        path = self.bin_dir / name
        path.write_text(contents)
        path.chmod(0o755)

    def run_watch(self, *args, **env_extra):
        env = dict(os.environ)
        env.update({
            "PATH": f"{self.bin_dir}:{os.environ['PATH']}",
            "GH_LOG": str(self.log),
            "RELEASE_SHA": RELEASE_SHA,
            "WATCH_MAX_POLLS": "2",
            "WATCH_POLL_SECONDS": "1",
        })
        env.update(env_extra)
        return subprocess.run(
            ["bash", str(SCRIPT), "0.5.0", *args],
            text=True,
            capture_output=True,
            check=False,
            env=env,
        )

    def test_selects_current_tag_sha_instead_of_older_tag_runs(self):
        result = self.run_watch(
            MOCK_RELEASE_RUN_ID="101",
            MOCK_IMAGES_RUN_ID="202",
            STALE_RELEASE_RUN_ID="909",
            STALE_IMAGES_RUN_ID="303",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("101", result.stdout)
        self.assertIn("202", result.stdout)
        queries = self.log.read_text()
        self.assertGreaterEqual(queries.count(RELEASE_SHA), 2)

    def test_accepts_an_explicit_successful_manual_images_retry(self):
        result = self.run_watch(
            "--images-run", "202",
            MOCK_RELEASE_RUN_ID="101",
            IMAGES_EVENT="workflow_dispatch",
            IMAGES_SHA=STALE_SHA,
            STALE_IMAGES_RUN_ID="303",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("202", result.stdout)
        self.assertNotIn("run list --workflow=install-images.yml", self.log.read_text())

    def test_automatic_selection_ignores_newer_images_run_for_another_version(self):
        result = self.run_watch(
            MOCK_RELEASE_RUN_ID="101",
            MOCK_IMAGES_RUN_ID="202",
            MOCK_IMAGES_WRONG_VERSION_RUN_ID="204",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("202", result.stdout)
        self.assertNotIn("204", result.stdout)

    def test_automatic_selection_waits_when_only_another_version_exists(self):
        result = self.run_watch(
            MOCK_RELEASE_RUN_ID="101",
            MOCK_IMAGES_WRONG_VERSION_RUN_ID="204",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("timed out", result.stderr)
        self.assertNotIn("204", result.stdout)

    def test_automatic_selection_accepts_same_sha_manual_run_for_version(self):
        result = self.run_watch(
            MOCK_RELEASE_RUN_ID="101",
            MOCK_IMAGES_RUN_ID="202",
            MOCK_IMAGES_WRONG_VERSION_RUN_ID="204",
            IMAGES_EVENT="workflow_dispatch",
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("202", result.stdout)

    def test_rejects_manual_images_run_for_a_different_version(self):
        result = self.run_watch(
            "--images-run", "202",
            MOCK_RELEASE_RUN_ID="101",
            IMAGES_EVENT="workflow_dispatch",
            IMAGES_SHA=STALE_SHA,
            IMAGES_TITLE="Install images v0.4.0",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not identify v0.5.0", result.stderr)

    def test_fails_when_no_matching_run_appears_before_timeout(self):
        result = self.run_watch(
            MOCK_RELEASE_RUN_ID="",
            STALE_RELEASE_RUN_ID="909",
            WATCH_MAX_POLLS="2",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("timed out", result.stderr)

    def test_fails_when_the_matching_run_concludes_unsuccessfully(self):
        result = self.run_watch(
            MOCK_RELEASE_RUN_ID="101",
            RELEASE_CONCLUSION="failure",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("failure", result.stderr)


if __name__ == "__main__":
    unittest.main()