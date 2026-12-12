"""Check the read-only bundle verifier through its CLI."""

import gzip
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import platform
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "scripts/verify-local-linux-bundle.py"
DIRECTORIES = ["bin", "notices", "notices/crossterm", "notices/models-dev"]
FILES = {
    "bin/rejentt": b"fixture",
    "bin/rejentt-tui": b"fixture",
    "bin/rejentt-sandbox-runner": b"fixture",
    "LICENSE": b"fixture",
    "VERSION": b"rejentt 0.1.0\n",
    "SOURCE_COMMIT": b"a" * 40 + b"\n",
    "notices/crossterm/LICENSE": b"fixture",
    "notices/models-dev/LICENSE": b"fixture",
    "notices/models-dev/metadata.json": b"{}\n",
}


@unittest.skipUnless(sys.platform == "linux", "local Linux bundle verifier")
class LocalLinuxBundleTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rejentt verify bundle ")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.archive = self.root / "local.tar.gz"

    def write_archive(self, *, missing=None, extra=None, files=FILES):
        with tarfile.open(self.archive, "w:gz", format=tarfile.USTAR_FORMAT) as archive:
            for name in DIRECTORIES:
                info = tarfile.TarInfo(name)
                info.type = tarfile.DIRTYPE
                archive.addfile(info)
            for name, data in files.items():
                if name != missing:
                    info = tarfile.TarInfo(name)
                    info.size = len(data)
                    archive.addfile(info, io.BytesIO(data))
            if extra is not None:
                archive.addfile(extra)

    def invoke(self, digest=None, archive=None, stage_under=None, umask=-1, install_prefix=None):
        if digest is None:
            digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        command = [sys.executable, str(SCRIPT), str(archive or self.archive),
                   "--expected-sha256", digest]
        if stage_under is not None:
            command.extend(["--stage-under", str(stage_under)])
        if install_prefix is not None:
            command.extend(["--install-prefix", str(install_prefix)])
        return subprocess.run(
            command,
            cwd=self.root, stdin=subprocess.DEVNULL, capture_output=True,
            text=True, check=False, timeout=10, umask=umask,
        )

    def test_verified_archive_is_not_extracted(self):
        self.write_archive()
        original = self.archive.read_bytes()
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "Local bundle SHA-256 and layout verified")
        self.assertEqual(list(self.root.iterdir()), [self.archive])
        self.assertEqual(self.archive.read_bytes(), original)

    def test_checks_digest_before_attempting_to_decode(self):
        self.archive.write_bytes(b"not compressed")
        result = self.invoke("0" * 64)
        self.assertEqual(result.returncode, 1)
        self.assertIn("SHA-256 mismatch", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_rejects_invalid_archive_with_matching_digest(self):
        self.archive.write_bytes(b"not compressed")
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertIn("Bundle verification failed", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_rejects_missing_duplicate_and_unexpected_members(self):
        for mode, options, expected in (
            ("missing", {"missing": "bin/rejentt-tui"}, "required bundle members are missing"),
            ("duplicate", {"extra": tarfile.TarInfo("VERSION")}, "duplicate bundle member"),
            ("unknown", {"extra": tarfile.TarInfo("other.txt")}, "unexpected bundle member"),
        ):
            with self.subTest(mode=mode):
                self.write_archive(**options)
                result = self.invoke()
                self.assertEqual(result.returncode, 1)
                self.assertIn(expected, result.stderr)

    def test_rejects_link_in_place_of_known_member(self):
        link = tarfile.TarInfo("bin/rejentt")
        link.type = tarfile.SYMTYPE
        link.linkname = "other"
        self.write_archive(missing=link.name, extra=link)
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertIn("expected a regular file", result.stderr)

    def test_rejects_bad_version_and_source_commit(self):
        for name, data in (("VERSION", b"unknown\n"), ("SOURCE_COMMIT", b"+" * 40 + b"\n")):
            with self.subTest(name=name):
                self.write_archive(files={**FILES, name: data})
                result = self.invoke()
                self.assertEqual(result.returncode, 1)
                self.assertIn(f"invalid {name}", result.stderr)

    def test_rejects_symlink_archive(self):
        self.write_archive()
        link = self.root / "linked.tar.gz"
        link.symlink_to(self.archive)
        result = self.invoke(archive=link)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")

    def test_rejects_oversized_archive_before_hashing(self):
        with self.archive.open("wb") as stream:
            stream.truncate(128 * 1024 * 1024 + 1)
        result = self.invoke("0" * 64)
        self.assertEqual(result.returncode, 1)
        self.assertIn("compressed size limit", result.stderr)

    def test_rejects_oversized_metadata_member(self):
        self.write_archive(files={**FILES, "VERSION": b"x" * 129})
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertIn("within its member size limit", result.stderr)

    def test_rejects_a_truncated_gzip_trailer(self):
        self.write_archive()
        self.archive.write_bytes(self.archive.read_bytes()[:-5])
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertIn("Bundle verification failed", result.stderr)
        self.assertEqual(result.stdout, "")

    def raw_tar_and_end(self):
        self.write_archive()
        raw = gzip.decompress(self.archive.read_bytes())
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:") as tar:
            last = tar.getmembers()[-1]
        end = last.offset_data + ((last.size + 511) // 512) * 512
        return raw, last, end

    def assert_invalid_tar(self, raw, diagnostic):
        self.archive.write_bytes(gzip.compress(raw))
        result = self.invoke()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertIn(diagnostic, result.stderr)

    def test_rejects_nonzero_member_padding(self):
        raw, last, _ = self.raw_tar_and_end()
        offset = last.offset_data + last.size
        self.assertEqual(raw[offset], 0)
        self.assert_invalid_tar(raw[:offset] + b"x" + raw[offset + 1:],
                                "nonzero member padding")

    def test_requires_both_zero_end_blocks(self):
        raw, _, end = self.raw_tar_and_end()
        self.assert_invalid_tar(raw[:end + 512], "truncated tar data")
        self.assert_invalid_tar(raw[:end + 512] + b"x" * 512,
                                "expected two tar end blocks")

    def test_rejects_nonzero_partial_or_excessive_trailing_data(self):
        raw, _, end = self.raw_tar_and_end()
        empty_ended = raw[:end + 1024]
        for tail in (b"x" + bytes(511), bytes(1), bytes(21 * 512)):
            with self.subTest(tail_size=len(tail)):
                self.assert_invalid_tar(empty_ended + tail,
                                        "unexpected data after the tar end blocks")


    def test_stages_only_in_a_new_private_child_and_keeps_parent_files(self):
        self.write_archive()
        unrelated = self.root / "bin"
        unrelated.write_bytes(b"leave alone")
        first = self.invoke(stage_under=self.root)
        second = self.invoke(stage_under=self.root)
        for result in (first, second):
            self.assertEqual(result.returncode, 0, result.stderr)
            staged = Path(result.stdout.rstrip("\n"))
            self.assertEqual(staged.parent, self.root)
            self.assertEqual(staged.stat().st_mode & 0o777, 0o700)
            self.assertEqual({str(p.relative_to(staged)) for p in staged.rglob("*")},
                             set(DIRECTORIES) | set(FILES))
            for name, data in FILES.items():
                output = staged / name
                self.assertEqual(output.read_bytes(), data)
                self.assertEqual(output.stat().st_mode & 0o777,
                                 0o700 if name.startswith("bin/") else 0o600)
        self.assertNotEqual(first.stdout, second.stdout)
        self.assertEqual(unrelated.read_bytes(), b"leave alone")

    def test_rejects_bad_bundle_before_creating_a_staging_directory(self):
        self.write_archive(missing="VERSION")
        for digest in (None, "0" * 64):
            with self.subTest(digest=digest):
                result = self.invoke(digest, stage_under=self.root)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stdout, "")
                self.assertEqual(list(self.root.iterdir()), [self.archive])

    def test_stage_cleanup_on_write_failure(self):
        spec = importlib.util.spec_from_file_location("bundle_verifier", SCRIPT)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)

        def fail_after_writing(stream, staging):
            (staging / "bin" / "rejentt").write_bytes(b"partial")
            raise OSError("simulated temporary storage error")

        with patch.object(verifier, "scan_bundle", side_effect=fail_after_writing):
            with self.assertRaisesRegex(OSError, "temporary storage error"):
                with verifier.stage_bundle(io.BytesIO(b""), self.root):
                    self.fail("failed stage must not be reported")
        self.assertEqual(list(self.root.iterdir()), [])


    @unittest.skipUnless(Path("/dev/full").exists(), "requires /dev/full")
    def test_stage_cleanup_when_reporting_the_directory_fails(self):
        self.write_archive()
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        with open("/dev/full", "wb") as full:
            result = subprocess.run(
                [sys.executable, str(SCRIPT), str(self.archive),
                 "--expected-sha256", digest, "--stage-under", str(self.root)],
                cwd=self.root, stdin=subprocess.DEVNULL, stdout=full,
                stderr=subprocess.PIPE, text=True, timeout=10, check=False,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Bundle verification failed", result.stderr)
        self.assertEqual(list(self.root.iterdir()), [self.archive])


    def test_stage_directories_remain_private_and_accessible_under_restrictive_umask(self):
        self.write_archive()
        result = self.invoke(stage_under=self.root, umask=0o777)
        self.assertEqual(result.returncode, 0, result.stderr)
        staged = Path(result.stdout.rstrip("\n"))
        for directory in [staged, *(staged / name for name in DIRECTORIES)]:
            self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
        self.assertEqual((staged / "bin" / "rejentt").read_bytes(), FILES["bin/rejentt"])

    @unittest.skipUnless(Path("/dev/full").exists(), "requires /dev/full")
    def test_stage_cleanup_with_umask_that_masks_owner_read(self):
        self.write_archive()
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        with open("/dev/full", "wb") as full:
            result = subprocess.run(
                [sys.executable, str(SCRIPT), str(self.archive),
                 "--expected-sha256", digest, "--stage-under", str(self.root)],
                cwd=self.root, stdin=subprocess.DEVNULL, stdout=full,
                stderr=subprocess.PIPE, text=True, timeout=10, check=False, umask=0o400,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(list(self.root.iterdir()), [self.archive])

    def test_stage_prints_path_bytes_independent_of_text_stdout_encoding(self):
        self.write_archive()
        parent = self.root / "space and ภาษา"
        parent.mkdir()
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        result = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.archive),
             "--expected-sha256", digest, "--stage-under", str(parent)],
            cwd=self.root, stdin=subprocess.DEVNULL, capture_output=True,
            env={**os.environ, "PYTHONIOENCODING": "utf-16"},
            check=False, timeout=10,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(result.stdout.endswith(b"\n"))
        staged = Path(os.fsdecode(result.stdout[:-1]))
        self.assertEqual(staged.parent, parent)
        self.assertEqual((staged / "bin" / "rejentt").read_bytes(), FILES["bin/rejentt"])


    def test_stage_cleanup_when_unbuffered_output_accepts_only_a_partial_path(self):
        self.write_archive()
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        script_with_limit = (
            "import resource, runpy, sys; "
            "resource.setrlimit(resource.RLIMIT_FSIZE, (4096, 4096)); "
            "sys.argv = sys.argv[1:]; runpy.run_path(sys.argv[0], run_name='__main__')"
        )
        report = self.root / "partial-report"
        with report.open("wb") as output:
            output.write(b"x" * 4095)
            output.flush()
            result = subprocess.run(
                [sys.executable, "-u", "-c", script_with_limit, str(SCRIPT), str(self.archive),
                 "--expected-sha256", digest, "--stage-under", str(self.root)],
                cwd=self.root, stdin=subprocess.DEVNULL, stdout=output,
                stderr=subprocess.PIPE, text=True, timeout=10, check=False,
            )
        self.assertEqual(report.stat().st_size, 4096)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("incomplete staging path report", result.stderr)
        self.assertEqual(set(self.root.iterdir()), {self.archive, report})


    def install_fixture(self, wrong_target=False):
        native = {"x86_64": 62, "aarch64": 183}.get(platform.machine())
        if not native or os.geteuid() == 0:
            self.skipTest("requires an unprivileged native Linux package host")
        files = FILES.copy()
        for name in (
            "bin/rejentt", "bin/rejentt-tui", "bin/rejentt-sandbox-runner",
        ):
            machine = (183 if native == 62 else 62) if wrong_target else native
            files[name] = struct.pack(
                "<16sHHIQQQIHHHHHH",
                b"\x7fELF\x02\x01\x01", 3, machine, 1, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0,
            )
        self.write_archive(files=files)
        return files

    def test_installs_once_into_new_prefix_and_does_not_leave_staging(self):
        files = self.install_fixture()
        prefix = self.root / "local prefix"
        result = self.invoke(install_prefix=prefix)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(set(self.root.iterdir()), {self.archive, prefix})
        self.assertEqual(prefix.stat().st_mode & 0o777, 0o700)
        for name, data in files.items():
            self.assertEqual((prefix / name).read_bytes(), data)
        (prefix / "sentinel").write_bytes(b"preserve")
        retry = self.invoke(install_prefix=prefix)
        self.assertNotEqual(retry.returncode, 0)
        self.assertEqual((prefix / "sentinel").read_bytes(), b"preserve")
        self.assertEqual(set(self.root.iterdir()), {self.archive, prefix})

    def test_rejects_bad_digest_and_wrong_target_before_creating_prefix(self):
        self.install_fixture(wrong_target=True)
        prefix = self.root / "local prefix"
        for digest, diagnostic in ((None, "native Linux executables"), ("0" * 64, "SHA-256 mismatch")):
            with self.subTest(digest=digest):
                result = self.invoke(digest=digest, install_prefix=prefix)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(diagnostic, result.stderr)
                self.assertEqual(list(self.root.iterdir()), [self.archive])

    def test_never_replaces_an_existing_empty_directory_or_symlink(self):
        self.install_fixture()
        target = self.root / "existing"
        target.mkdir()
        prefix = self.root / "prefix"
        prefix.symlink_to(target, target_is_directory=True)
        for destination in (target, prefix):
            result = self.invoke(install_prefix=destination)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(list(target.iterdir()), [])
            self.assertTrue(prefix.is_symlink())
            self.assertEqual(set(self.root.iterdir()), {self.archive, target, prefix})


    def test_rejects_symlink_and_writable_install_parents(self):
        self.install_fixture()
        writable = self.root / "writable"
        writable.mkdir()
        link = self.root / "linked"
        link.symlink_to(writable, target_is_directory=True)
        for mode in (0o720, 0o702):
            writable.chmod(mode)
            for parent in (writable, link):
                with self.subTest(mode=mode, parent=parent):
                    result = self.invoke(install_prefix=parent / "new")
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(list(writable.iterdir()), [])

        writable.chmod(0o700)
        result = self.invoke(install_prefix=link / "new")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(list(writable.iterdir()), [])


    def test_successful_install_does_not_clean_up_the_former_staging_name(self):
        self.install_fixture()
        spec = importlib.util.spec_from_file_location("bundle_verifier", SCRIPT)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        prefix = self.root / "installed"
        with self.archive.open("rb") as snapshot:
            with patch.object(verifier.shutil, "rmtree", wraps=verifier.shutil.rmtree) as cleanup:
                verifier.install_bundle(snapshot, prefix)
            cleanup.assert_not_called()
        self.assertTrue((prefix / "bin" / "rejentt").is_file())
        self.assertEqual(set(self.root.iterdir()), {self.archive, prefix})


    def test_cleanup_leaves_a_directory_with_a_different_identity_untouched(self):
        spec = importlib.util.spec_from_file_location("bundle_verifier", SCRIPT)
        verifier = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(verifier)
        original = self.root / "completed install"
        original.mkdir()
        other = self.root / "unrelated directory"
        other.mkdir()
        (other / "sentinel").write_bytes(b"preserve")
        with patch.object(verifier.shutil, "rmtree", wraps=verifier.shutil.rmtree) as cleanup:
            verifier.remove_original_stage(other, original.stat())
            verifier.remove_original_stage(self.root / "missing", original.stat())
            cleanup.assert_not_called()
        self.assertEqual((other / "sentinel").read_bytes(), b"preserve")
