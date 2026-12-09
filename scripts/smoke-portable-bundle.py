"""Smoke-test a disposable CLI/TUI ZIP built from trusted local binaries."""

import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from zipfile import ZipFile, ZipInfo


ROOT = Path(__file__).resolve().parents[1]


def version(binary, name, cwd):
    result = subprocess.run(
        [str(binary), "--version"], cwd=cwd, stdin=subprocess.DEVNULL,
        capture_output=True, check=True, timeout=10, text=True, encoding="utf-8",
    )
    prefix = f"{name} "
    value = result.stdout.removesuffix("\n").removeprefix(prefix)
    if not result.stdout.startswith(prefix) or not value or "\n" in value or result.stderr:
        raise RuntimeError(f"unexpected version output from {name}")
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("tui", type=Path)
    args = parser.parse_args()
    suffix = ".exe" if os.name == "nt" else ""
    cli_name = f"bin/krypper{suffix}"
    tui_name = f"bin/krypper-tui{suffix}"
    inputs = {
        cli_name: args.cli,
        tui_name: args.tui,
        "LICENSE": ROOT / "LICENSE",
        "notices/crossterm/LICENSE": ROOT / "vendor/crossterm-0.29.0/LICENSE",
        "notices/models-dev/LICENSE": ROOT / "snapshots/models-dev/LICENSE",
        "notices/models-dev/metadata.json": ROOT / "snapshots/models-dev/metadata.json",
    }

    with tempfile.TemporaryDirectory(prefix="krypper-bundle-") as temporary:
        work = Path(temporary)
        artifact = work / "krypper-cli-tui-smoke.zip"
        with ZipFile(artifact, "w") as bundle:
            for name, source in sorted(inputs.items()):
                bundle.writestr(ZipInfo(name), source.read_bytes())

        subprocess.run(
            [sys.executable, str(ROOT / "scripts/release_checksums.py"),
             "--write", str(work), artifact.name],
            check=True, timeout=10,
        )
        expected = f"{hashlib.sha256(artifact.read_bytes()).hexdigest()}  {artifact.name}\n"
        if (work / "SHA256SUMS").read_bytes() != expected.encode("ascii"):
            raise RuntimeError("bundle checksum does not match its manifest")

        extracted = work / "extracted"
        # Extract only fixed member names from the ZIP we just built.
        with ZipFile(artifact) as bundle:
            if bundle.namelist() != sorted(inputs):
                raise RuntimeError("unexpected bundle members")
            for name, source in inputs.items():
                content = bundle.read(name)
                if content != source.read_bytes():
                    raise RuntimeError(f"bundle member differs from source: {name}")
                output = extracted / name
                output.parent.mkdir(parents=True, exist_ok=True)
                output.write_bytes(content)

        cli, tui = extracted / cli_name, extracted / tui_name
        if os.name != "nt":
            cli.chmod(0o755)
            tui.chmod(0o755)
        cli_version = version(cli, "krypper", work)
        if version(tui, "krypper-tui", work) != cli_version:
            raise RuntimeError("extracted CLI and TUI package versions differ")
        print(f"Extracted CLI and TUI report {cli_version}; ZIP checksum and notices verified")


if __name__ == "__main__":
    main()
