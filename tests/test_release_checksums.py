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

    def test_symbolic_link_is_not_a_staged_artifact(self):
        alias = self.root / "alias.tar.gz"
        try:
            alias.symlink_to("a.tar.gz")
        except (OSError, NotImplementedError) as error:
            self.skipTest(f"symbolic links unavailable: {error}")
        result = self.run_checksums("alias.tar.gz")
        self.assertEqual(result.returncode, 2)
        self.assertFalse(result.stdout)
