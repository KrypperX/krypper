"""Exercise checkout identity in the disposable bundle smoke helper."""

import importlib.util
from pathlib import Path
import os
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "smoke-portable-bundle.py"
SPEC = importlib.util.spec_from_file_location("smoke_portable_bundle", SCRIPT)
SMOKE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SMOKE)


@unittest.skipUnless(shutil.which("git"), "requires Git")
class BundleSourceTest(unittest.TestCase):
    def create_checkout(self, root, label):
        root.mkdir()
        env = {name: value for name, value in os.environ.items() if not name.upper().startswith("GIT_")}
        env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)

        def git(*args):
            return subprocess.check_output(
                ["git", *args], cwd=root, env=env, text=True, timeout=10,
            ).strip()

        git("init", "--quiet")
        git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
            "-c", "commit.gpgSign=false", "commit", "--quiet", "--allow-empty", "-m", label)
        return git("rev-parse", "HEAD")

    def test_foreign_git_dir_cannot_replace_the_own_checkout_sha(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "own"
            foreign = Path(directory) / "foreign"
            expected = self.create_checkout(root, "own commit")
            self.assertNotEqual(self.create_checkout(foreign, "foreign commit"), expected)
            with patch.object(SMOKE, "ROOT", root), patch.dict(
                os.environ, {"GIT_DIR": str(foreign / ".git")}
            ):
                os.environ.pop("GITHUB_SHA", None)
                self.assertEqual(SMOKE.checkout_revision(), expected)

    def test_expected_ci_sha_must_match_actual_checkout(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "own"
            expected = self.create_checkout(root, "own commit")
            with patch.object(SMOKE, "ROOT", root):
                with patch.dict(os.environ, {"GITHUB_SHA": expected}):
                    self.assertEqual(SMOKE.checkout_revision(), expected)
                with patch.dict(os.environ, {"GITHUB_SHA": "0" * 40}):
                    with self.assertRaisesRegex(RuntimeError, "does not match GITHUB_SHA"):
                        SMOKE.checkout_revision()
