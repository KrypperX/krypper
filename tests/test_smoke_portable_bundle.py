"""Exercise checkout and version identity in the disposable bundle smoke helper."""

import importlib.util
from pathlib import Path
import os
import shutil
import subprocess
import sys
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

    @unittest.skipUnless(os.name == "posix", "version fixture uses /bin/sh")
    def test_zip_rejects_matching_extracted_versions_that_disagree_with_version_member(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cli, tui = root / "cli", root / "tui"
            # These are already-extracted fixture programs, not native
            # install inputs. Do not route scripts through the Mach-O check.
            cli.write_text("#!/bin/sh\necho 'krypper 0.2.0'\n", encoding="utf-8")
            tui.write_text("#!/bin/sh\necho 'krypper-tui 0.2.0'\n", encoding="utf-8")
            for binary in (cli, tui):
                binary.chmod(0o700)
            version_file = root / "VERSION"
            version_file.write_bytes(b"krypper 0.1.0\n")
            with self.assertRaisesRegex(
                RuntimeError, "ZIP VERSION does not match extracted CLI and TUI package versions",
            ):
                SMOKE.verify_extracted_versions(cli, tui, version_file, root)
            version_file.write_bytes(b"krypper 0.2.0\n")
            self.assertEqual(SMOKE.verify_extracted_versions(cli, tui, version_file, root), "0.2.0")

    def test_extracted_cli_help_requires_optional_tui_pointer(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            cli, tui = work / "krypper", work / "krypper-tui"
            result = subprocess.CompletedProcess(
                [str(cli), "--help"], 0, "usage: krypper [--help]\n", "",
            )
            with patch.object(SMOKE.subprocess, "run", return_value=result):
                with self.assertRaisesRegex(RuntimeError, "unexpected help output from extracted krypper"):
                    SMOKE.check_help(cli, tui, work)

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
