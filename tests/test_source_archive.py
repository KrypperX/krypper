"""Exercise the local archive helper against a disposable Git repository."""

import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "build-source-archive.sh"


@unittest.skipUnless(
    sys.platform.startswith("linux") and all(shutil.which(tool) for tool in ("bash", "git", "gzip")),
    "local source archive tests require Bash, Git, and gzip on Linux",
)
class SourceArchiveTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.outside = Path(temporary.name)
        self.repo = self.outside / "source tree"
        self.repo.mkdir()
        self.environment = {
            key: value for key, value in os.environ.items() if not key.startswith("GIT_") and key != "GZIP"
        }
        self.environment.update(
            GIT_CONFIG_NOSYSTEM="1",
            GIT_CONFIG_GLOBAL=os.devnull,
        )
        self.git("init", "--quiet", "--template=")
        (self.repo / "LICENSE").write_bytes(b"synthetic license\n")
        (self.repo / "Cargo.lock").write_bytes(b"synthetic lockfile\n")
        self.git("add", "LICENSE", "Cargo.lock")
        self.git(
            "-c", "user.name=Archive Fixture",
            "-c", "user.email=archive-fixture@example.invalid",
            "commit", "--quiet", "-m", "Committed fixture",
        )
        self.commit = self.git("rev-parse", "HEAD").decode().strip()
        self.script = self.repo / "scripts" / SCRIPT.name
        self.script.parent.mkdir()
        shutil.copyfile(SCRIPT, self.script)

    def git(self, *arguments):
        return subprocess.check_output(
            ["git", *arguments], cwd=self.repo, env=self.environment, timeout=10
        )

    def archive(self, *arguments, cwd=None):
        return subprocess.run(
            ["bash", str(self.script), *arguments],
            cwd=self.outside if cwd is None else cwd,
            env=self.environment,
            capture_output=True,
            check=False,
            timeout=10,
        )

    def test_pinned_archive_uses_committed_content_and_ignores_cwd(self):
        initial = self.archive(self.commit, cwd=self.repo)
        self.assertEqual(initial.returncode, 0, initial.stderr)
        self.assertTrue(initial.stdout)
        (self.repo / "Cargo.lock").write_bytes(b"staged change\n")
        self.git("add", "Cargo.lock")
        (self.repo / "Cargo.lock").write_bytes(b"unstaged change\n")
        (self.repo / "untracked.txt").write_bytes(b"untracked fixture\n")

        explicit = self.archive(self.commit)
        default = self.archive()
        self.assertEqual(explicit.returncode, 0, explicit.stderr)
        self.assertEqual(default.returncode, 0, default.stderr)
        self.assertEqual(initial.stdout, explicit.stdout)
        self.assertEqual(initial.stdout, default.stdout)

        prefix = f"krypper-{self.commit}/"
        with tarfile.open(fileobj=io.BytesIO(explicit.stdout), mode="r:gz") as archive:
            self.assertEqual(
                {entry.name for entry in archive if entry.isfile()},
                {prefix + "Cargo.lock", prefix + "LICENSE"},
            )
            with archive.extractfile(prefix + "Cargo.lock") as lockfile:
                self.assertEqual(lockfile.read(), b"synthetic lockfile\n")
            with archive.extractfile(prefix + "LICENSE") as license_file:
                self.assertEqual(license_file.read(), b"synthetic license\n")

    def test_archive_uses_commit_time_and_preserves_executable_mode(self):
        (self.repo / "run-example.sh").write_bytes(b"#!/bin/sh\nprintf 'example\\n'\n")
        self.git("add", "run-example.sh")
        self.git("update-index", "--chmod=+x", "run-example.sh")
        self.environment["GIT_AUTHOR_DATE"] = "1700000000 +0000"
        self.environment["GIT_COMMITTER_DATE"] = "1700000100 +0000"
        self.git(
            "-c", "user.name=Archive Fixture",
            "-c", "user.email=archive-fixture@example.invalid",
            "commit", "--quiet", "-m", "Executable fixture",
        )
        commit = self.git("rev-parse", "HEAD").decode().strip()
        # Neither checkout mtimes nor the working copy executable bit is authoritative.
        for name in ("run-example.sh", "Cargo.lock"):
            local_file = self.repo / name
            local_file.chmod(0o600)
            os.utime(local_file, (1750000000, 1750000000))

        result = self.archive(commit)
        self.assertEqual(result.returncode, 0, result.stderr)
        prefix = f"krypper-{commit}/"
        with tarfile.open(fileobj=io.BytesIO(result.stdout), mode="r:gz") as archive:
            executable = archive.getmember(prefix + "run-example.sh")
            regular = archive.getmember(prefix + "Cargo.lock")
            self.assertTrue(executable.isfile())
            self.assertTrue(regular.isfile())
            self.assertEqual(executable.mode, 0o755)
            self.assertEqual(regular.mode, 0o644)
            self.assertEqual(executable.mtime, 1700000100)
            self.assertEqual(regular.mtime, 1700000100)

    def test_annotated_version_tag_reproduces_its_pinned_commit_after_head_advances(self):
        tag = "v0.1.0-fixture"
        self.git(
            "-c", "user.name=Archive Fixture",
            "-c", "user.email=archive-fixture@example.invalid",
            "tag", "--annotate", "--message", "Local archive fixture", tag, self.commit,
        )
        self.assertEqual(self.git("cat-file", "-t", tag).strip(), b"tag")
        pinned = self.archive(self.commit)
        self.assertEqual(pinned.returncode, 0, pinned.stderr)

        (self.repo / "Cargo.lock").write_bytes(b"newer lockfile at HEAD\n")
        self.git("add", "Cargo.lock")
        self.git(
            "-c", "user.name=Archive Fixture",
            "-c", "user.email=archive-fixture@example.invalid",
            "commit", "--quiet", "-m", "Advance checkout past tagged fixture",
        )
        by_tag = self.archive(f"refs/tags/{tag}")
        by_head = self.archive()
        self.assertEqual(by_tag.returncode, 0, by_tag.stderr)
        self.assertEqual(by_head.returncode, 0, by_head.stderr)
        self.assertEqual(by_tag.stdout, pinned.stdout)
        self.assertNotEqual(by_tag.stdout, by_head.stdout)
        with tarfile.open(fileobj=io.BytesIO(by_tag.stdout), mode="r:gz") as archive:
            with archive.extractfile(f"krypper-{self.commit}/Cargo.lock") as lockfile:
                self.assertEqual(lockfile.read(), b"synthetic lockfile\n")

    def test_archive_bytes_ignore_ambient_gzip_options(self):
        original = self.archive(self.commit)
        self.assertEqual(original.returncode, 0, original.stderr)
        self.assertTrue(original.stdout)
        self.environment["GZIP"] = "-1"

        overridden = self.archive(self.commit)
        self.assertEqual(overridden.returncode, 0, overridden.stderr)
        self.assertTrue(
            original.stdout == overridden.stdout,
            "ambient GZIP options must not change the archive",
        )

    def test_pinned_commit_is_not_changed_by_a_local_replacement_ref(self):
        original = self.archive(self.commit)
        self.assertEqual(original.returncode, 0, original.stderr)

        (self.repo / "Cargo.lock").write_bytes(b"alternate synthetic lockfile\n")
        self.git("add", "Cargo.lock")
        self.git(
            "-c", "user.name=Archive Fixture",
            "-c", "user.email=archive-fixture@example.invalid",
            "commit", "--quiet", "-m", "Alternate fixture",
        )
        self.git("replace", self.commit, "HEAD")

        archived = self.archive(self.commit)
        self.assertEqual(archived.returncode, 0, archived.stderr)
        self.assertTrue(
            original.stdout == archived.stdout,
            "the archive must preserve the selected commit's original tree",
        )
        self.assertIn(self.commit.encode(), self.git("replace", "--list").splitlines())

    def test_invalid_revision_and_tree_do_not_emit_archive_bytes(self):
        for revision in ("missing-fixture-revision", "HEAD^{tree}"):
            with self.subTest(revision=revision):
                result = self.archive(revision)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertFalse(result.stdout)
                self.assertIn(b"existing Git commit", result.stderr)

    def test_redirected_repository_does_not_emit_archive_bytes(self):
        foreign = self.outside / "other repository"
        foreign.mkdir()
        subprocess.run(
            ["git", "init", "--quiet", "--template="],
            cwd=foreign, env=self.environment, check=True, timeout=10,
        )
        subprocess.run(
            [
                "git", "-c", "user.name=Archive Fixture",
                "-c", "user.email=archive-fixture@example.invalid",
                "commit", "--allow-empty", "--quiet", "-m", "Foreign fixture",
            ],
            cwd=foreign, env=self.environment, check=True, timeout=10,
        )
        self.environment["GIT_DIR"] = str(foreign / ".git")

        result = self.archive()
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertFalse(result.stdout)
        self.assertIn(b"GIT_DIR", result.stderr)

    def test_script_copied_under_another_repository_does_not_archive_parent(self):
        nested_script = self.repo / "nested" / "scripts" / SCRIPT.name
        nested_script.parent.mkdir(parents=True)
        shutil.copyfile(SCRIPT, nested_script)
        result = subprocess.run(
            ["bash", str(nested_script)],
            cwd=self.outside,
            env=self.environment,
            capture_output=True,
            check=False,
            timeout=10,
        )
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertFalse(result.stdout)
        self.assertIn(b"Git checkout of Krypper", result.stderr)

    def test_extra_arguments_do_not_emit_archive_bytes(self):
        result = self.archive(self.commit, "unexpected")
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertFalse(result.stdout)
        self.assertIn(b"Usage:", result.stderr)
