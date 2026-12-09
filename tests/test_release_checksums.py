"""Exercise the local checksum command with disposable artifacts."""

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "release_checksums.py"


class ReleaseChecksumsTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "a.tar.gz").write_bytes(b"hello")
        (self.root / "z.zip").write_bytes(b"")
        (self.root / "unselected.txt").write_bytes(b"not part of this set")

    def run_checksums(self, *names):
        return subprocess.run(
            [sys.executable, str(SCRIPT), str(self.root), *names],
            cwd=self.root,
            capture_output=True,
            check=False,
            timeout=10,
        )

    def test_selected_files_have_stable_order_and_known_digests(self):
        forward = self.run_checksums("a.tar.gz", "z.zip")
        reverse = self.run_checksums("z.zip", "a.tar.gz")
        expected = (
            b"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824  a.tar.gz\n"
            b"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  z.zip\n"
        )
        for result in (forward, reverse):
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, expected)

    def test_invalid_selection_does_not_emit_a_partial_list(self):
        (self.root / "directory").mkdir()
        for invalid in ("a.tar.gz", "missing.zip", "directory", "../other.zip", "SHA256SUMS"):
            with self.subTest(invalid=invalid):
                result = self.run_checksums("a.tar.gz", invalid)
                self.assertEqual(result.returncode, 2)
                self.assertFalse(result.stdout)

    def test_rejects_nonportable_names_without_replacing_the_manifest(self):
        manifest = self.root / "SHA256SUMS"
        manifest.write_bytes(b"prior manifest\n")
        for invalid in ("NUL", "nul.tar.gz", "Con.ZIP", "pRn.zip", "aux.txt",
                        "com1.zip", "LPT9", "candidate.zip."):
            with self.subTest(invalid=invalid):
                result = self.run_checksums("--write", "a.tar.gz", invalid)
                self.assertEqual(result.returncode, 2)
                self.assertFalse(result.stdout)
                self.assertIn(b"expected a portable artifact basename", result.stderr)
                self.assertEqual(manifest.read_bytes(), b"prior manifest\n")
        self.assertEqual(list(self.root.glob(".SHA256SUMS.*")), [])

    def test_allows_names_that_merely_start_like_a_device(self):
        for name in ("console.zip", "COM10.zip", "LPT10.tar.gz", "aux-data.zip"):
            (self.root / name).write_bytes(b"payload")
            with self.subTest(name=name):
                result = self.run_checksums(name)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(result.stdout.endswith(f"  {name}\n".encode("ascii")))

    def test_symbolic_link_is_not_a_staged_artifact(self):
        alias = self.root / "alias.tar.gz"
        try:
            alias.symlink_to("a.tar.gz")
        except (OSError, NotImplementedError) as error:
            self.skipTest(f"symbolic links unavailable: {error}")
        result = self.run_checksums("alias.tar.gz")
        self.assertEqual(result.returncode, 2)
        self.assertFalse(result.stdout)

    def test_alias_of_manifest_is_not_a_staged_artifact(self):
        import os

        manifest = self.root / "SHA256SUMS"
        manifest.write_bytes(b"prior manifest\n")
        alias = self.root / "alias.txt"
        try:
            os.link(manifest, alias)
        except (OSError, NotImplementedError) as error:
            self.skipTest(f"hard links unavailable: {error}")
        result = self.run_checksums("alias.txt")
        self.assertEqual(result.returncode, 2)
        self.assertFalse(result.stdout)
        self.assertIn(b"refers to SHA256SUMS", result.stderr)

    def test_case_variant_is_allowed_only_for_a_distinct_file(self):
        manifest = self.root / "SHA256SUMS"
        manifest.write_bytes(b"prior manifest\n")
        lower = self.root / "sha256sums"
        if lower.exists():
            result = self.run_checksums(lower.name)
            self.assertEqual(result.returncode, 2)
            self.assertFalse(result.stdout)
        else:
            lower.write_bytes(b"distinct artifact\n")
            result = self.run_checksums(lower.name)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(result.stdout.endswith(b"  sha256sums\n"))

    def test_write_preserves_existing_manifest_on_failure_then_replaces_it(self):
        manifest = self.root / "SHA256SUMS"
        manifest.write_bytes(b"prior manifest\n")
        failure = self.run_checksums("--write", "a.tar.gz", "missing.zip")
        self.assertEqual(failure.returncode, 2)
        self.assertEqual(manifest.read_bytes(), b"prior manifest\n")

        expected = self.run_checksums("a.tar.gz")
        success = self.run_checksums("--write", "a.tar.gz")
        self.assertEqual(expected.returncode, 0, expected.stderr)
        self.assertEqual(success.returncode, 0, success.stderr)
        self.assertFalse(success.stdout)
        self.assertEqual(manifest.read_bytes(), expected.stdout)
        self.assertEqual(list(self.root.glob(".SHA256SUMS.*")), [])
