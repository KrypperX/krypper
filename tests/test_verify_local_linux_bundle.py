"""Check the read-only bundle verifier through its CLI."""

import gzip
import hashlib
import io
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "scripts/verify-local-linux-bundle.py"
DIRECTORIES = ["bin", "notices", "notices/crossterm", "notices/models-dev"]
FILES = {
    "bin/krypper": b"fixture",
    "bin/krypper-tui": b"fixture",
    "bin/krypper-sandbox-runner": b"fixture",
    "LICENSE": b"fixture",
    "VERSION": b"krypper 0.1.0\n",
    "SOURCE_COMMIT": b"a" * 40 + b"\n",
    "notices/crossterm/LICENSE": b"fixture",
    "notices/models-dev/LICENSE": b"fixture",
    "notices/models-dev/metadata.json": b"{}\n",
}


@unittest.skipUnless(sys.platform == "linux", "local Linux bundle verifier")
class LocalLinuxBundleTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="krypper verify bundle ")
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

    def invoke(self, digest=None, archive=None):
        if digest is None:
            digest = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        return subprocess.run(
            [sys.executable, str(SCRIPT), str(archive or self.archive),
             "--expected-sha256", digest],
            cwd=self.root, stdin=subprocess.DEVNULL, capture_output=True,
            text=True, check=False, timeout=10,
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
            ("missing", {"missing": "bin/krypper-tui"}, "required bundle members are missing"),
            ("duplicate", {"extra": tarfile.TarInfo("VERSION")}, "duplicate bundle member"),
            ("unknown", {"extra": tarfile.TarInfo("other.txt")}, "unexpected bundle member"),
        ):
            with self.subTest(mode=mode):
                self.write_archive(**options)
                result = self.invoke()
                self.assertEqual(result.returncode, 1)
                self.assertIn(expected, result.stderr)

    def test_rejects_link_in_place_of_known_member(self):
        link = tarfile.TarInfo("bin/krypper")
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
