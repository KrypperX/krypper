import os
import pathlib
import platform
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = pathlib.Path(__file__).resolve().parents[1] / "scripts"
CHECK = SCRIPTS / "check-linux-bundle-target.py"
PACKAGER = SCRIPTS / "smoke-linux-binary-bundle.sh"
NATIVE_MACHINES = {"x86_64": (62, 183), "aarch64": (183, 62)}
BINARY_NAMES = (
    "rejentt", "rejentt-tui", "rejentt-sandbox-runner",
)
PACKAGING_TOOLS = ("bash", "git", "python3", "gzip", "tar", "chmod", "sha256sum")


def elf_header(machine, *, kind=3):
    return struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01", kind, machine, 1, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0,
    )


class LinuxBundleTargetTest(unittest.TestCase):
    def invoke(self, architecture, *headers):
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for binary, header in zip(BINARY_NAMES, headers):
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
                result = self.invoke(
                    architecture,
                    *(elf_header(machine, kind=2) if index == 0 else elf_header(machine)
                      for index in range(len(BINARY_NAMES))),
                )
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_mixed_architecture_in_a_companion(self):
        result = self.invoke(
            "x86_64",
            *(elf_header(183) if index == 2 else elf_header(62)
              for index in range(len(BINARY_NAMES))),
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("rejentt-sandbox-runner: ELF machine 183 does not match x86_64", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_rejects_truncated_header_wrong_format_and_relocatable_elf(self):
        for header in (elf_header(62)[:63], b"MZ" + bytes(62), elf_header(62, kind=1)):
            with self.subTest(header=header[:7]):
                result = self.invoke("x86_64", *(header if index == 0 else elf_header(62)
                                                  for index in range(len(BINARY_NAMES))))
                self.assertEqual(result.returncode, 1)
                self.assertIn("rejentt:", result.stderr)

    @unittest.skipUnless(
        sys.platform == "linux"
        and platform.machine() in NATIVE_MACHINES
        and all(shutil.which(tool) for tool in PACKAGING_TOOLS),
        "requires a supported Linux packaging host",
    )
    def test_packager_rejects_wrong_companion_before_staging(self):
        native, wrong = NATIVE_MACHINES[platform.machine()]
        with tempfile.TemporaryDirectory(prefix="rejentt bundle target ") as directory:
            root = pathlib.Path(directory)
            checkout = root / "checkout"
            scripts = checkout / "scripts"
            inputs = root / "inputs"
            staging = root / "staging"
            home = root / "home"
            for path in (scripts, inputs, staging, home):
                path.mkdir(parents=True)
            for source in (CHECK, PACKAGER):
                shutil.copyfile(source, scripts / source.name)
            env = {
                "PATH": os.environ.get("PATH", os.defpath),
                "HOME": str(home),
                "TMPDIR": str(staging),
                "GIT_CONFIG_NOSYSTEM": "1",
            }

            def git(*args):
                subprocess.run(
                    ["git", *args], cwd=checkout, env=env,
                    check=True, capture_output=True, timeout=10,
                )

            git("init", "-q")
            git("add", "scripts")
            git(
                "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                "commit", "-qm", "bundle target fixture",
            )
            for name, machine in (
                ("rejentt", native),
                ("rejentt-tui", native),
                ("rejentt-sandbox-runner", wrong),
            ):
                path = inputs / name
                path.write_bytes(elf_header(machine))
                path.chmod(0o755)

            result = subprocess.run(
                ["bash", str(scripts / PACKAGER.name), str(inputs)],
                cwd=root, env=env, capture_output=True, text=True, timeout=10, check=False,
            )
            self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
            self.assertEqual(result.stdout, "")
            self.assertIn(
                f"rejentt-sandbox-runner: ELF machine {wrong} does not match {platform.machine()}",
                result.stderr,
            )
            self.assertEqual(list(staging.iterdir()), [])
