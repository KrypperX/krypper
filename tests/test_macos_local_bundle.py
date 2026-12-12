"""Exercise macOS installer prerequisites and thin Mach-O header validation."""

import importlib.util
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "install-macos-local.py"
SPEC = importlib.util.spec_from_file_location("install_macos_local", SCRIPT)
INSTALLER = importlib.util.module_from_spec(SPEC)
with patch.object(sys, "path", [str(SCRIPT.parent), *sys.path]):
    SPEC.loader.exec_module(INSTALLER)


class LocalMacOSInstallTest(unittest.TestCase):
    def test_native_thin_header_requires_matching_executable_type(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "rejentt"
            for architecture, cpu, other in (
                ("arm64", 0x0100000C, 0x01000007), ("x86_64", 0x01000007, 0x0100000C),
            ):
                with self.subTest(architecture=architecture):
                    path.write_bytes(struct.pack("<8I", 0xFEEDFACF, cpu, 0, 2, 0, 0, 0, 0))
                    INSTALLER.check_native_executable(path, architecture)
                    for magic, machine, kind in (
                        (0xFEEDFACF, other, 2), (0xFEEDFACF, cpu, 6), (0xCAFEBABE, cpu, 2),
                    ):
                        path.write_bytes(struct.pack("<8I", magic, machine, 0, kind, 0, 0, 0, 0))
                        with self.assertRaisesRegex(ValueError, "expected a thin macOS"):
                            INSTALLER.check_native_executable(path, architecture)

    @unittest.skipIf(sys.platform == "darwin", "requires a non-macOS host")
    def test_other_hosts_refuse_without_creating_a_prefix(self):
        with tempfile.TemporaryDirectory() as temporary:
            prefix = Path(temporary) / "new prefix"
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "never-open.zip",
                 "--expected-sha256", "0" * 64, "--prefix", str(prefix)],
                capture_output=True, text=True, timeout=10, check=False,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("requires macOS", result.stderr)
            self.assertFalse(prefix.exists())
