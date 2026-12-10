import pathlib
import struct
import subprocess
import sys
import tempfile
import unittest


CHECK = pathlib.Path(__file__).resolve().parents[1] / "scripts/check-linux-bundle-target.py"


def elf_header(machine, *, kind=3):
    return struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01", kind, machine, 1, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0,
    )


class LinuxBundleTargetTest(unittest.TestCase):
    def invoke(self, architecture, *headers):
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for binary, header in zip(("krypper", "krypper-tui", "krypper-sandbox-runner"), headers):
                path = pathlib.Path(directory, binary)
                path.write_bytes(header)
                paths.append(path)
            return subprocess.run(
                [sys.executable, str(CHECK), architecture, *paths],
                capture_output=True, text=True, timeout=5, check=False,
            )

    def test_accepts_matching_elf_headers(self):
        for architecture, machine in (("x86_64", 62), ("aarch64", 183)):
            with self.subTest(architecture=architecture):
                result = self.invoke(architecture, elf_header(machine, kind=2), elf_header(machine))
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_mixed_architecture_in_a_companion(self):
        result = self.invoke("x86_64", elf_header(62), elf_header(62), elf_header(183))
        self.assertEqual(result.returncode, 1)
        self.assertIn("krypper-sandbox-runner: ELF machine 183 does not match x86_64", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_rejects_truncated_header_wrong_format_and_relocatable_elf(self):
        for header in (elf_header(62)[:63], b"MZ" + bytes(62), elf_header(62, kind=1)):
            with self.subTest(header=header[:7]):
                result = self.invoke("x86_64", header)
                self.assertEqual(result.returncode, 1)
                self.assertIn("krypper:", result.stderr)
