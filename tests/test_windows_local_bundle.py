"""Exercise local Windows installer prerequisites and executable markers."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "install-windows-local.py"
SPEC = importlib.util.spec_from_file_location("install_windows_local", SCRIPT)
INSTALLER = importlib.util.module_from_spec(SPEC)
with patch.object(sys, "path", [str(SCRIPT.parent), *sys.path]):
    SPEC.loader.exec_module(INSTALLER)


class LocalWindowsInstallTest(unittest.TestCase):
    def test_pe_marker_accepts_only_the_expected_machine(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "test.exe"
            header = bytearray(64)
            header[:2] = b"MZ"
            header[60:64] = (64).to_bytes(4, "little")
            path.write_bytes(header + b"PE\0\0\x64\x86")
            INSTALLER.check_x64_executable(path)
            for invalid in (b"PE\0\0\x64\xaa", b"PE\0\0", b"unknown"):
                with self.subTest(marker=invalid):
                    path.write_bytes(header + invalid)
                    with self.assertRaisesRegex(ValueError, "expected a Windows x64 executable"):
                        INSTALLER.check_x64_executable(path)

    @unittest.skipIf(os.name == "nt", "requires a non-Windows host")
    def test_other_hosts_refuse_without_creating_a_prefix(self):
        with tempfile.TemporaryDirectory() as temporary:
            prefix = Path(temporary) / "new prefix"
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "never-open.zip",
                 "--expected-sha256", "0" * 64, "--prefix", str(prefix)],
                capture_output=True, text=True, timeout=10, check=False,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("requires native Windows x64", result.stderr)
            self.assertFalse(prefix.exists())
