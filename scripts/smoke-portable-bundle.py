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


def scripted_cli_task(binary, work):
    workspace = work / "task"
    home = work / "task-home"
    runtime_path = work / "task-path"
    for directory in (workspace, home, runtime_path):
        directory.mkdir()
    # Keep Windows system-directory settings while excluding provider keys
    # and replacing the home, temp directories and runtime PATH.
    env = {name: os.environ[name] for name in ("SystemRoot", "WINDIR") if name in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), PATH=str(runtime_path),
               TEMP=str(work), TMP=str(work), TMPDIR=str(work))
    result = subprocess.run(
        [str(binary), "task", "--no-config", "--goal", "Check the local ZIP",
         "--max-actions", "2"],
        cwd=workspace, env=env, input="create smoke.txt installed bundle\ncomplete done\n",
        capture_output=True, timeout=15, text=True, encoding="utf-8",
    )
    if result.returncode != 0 or "Task outcome: succeeded" not in result.stdout.splitlines():
        raise RuntimeError(f"extracted scripted CLI task failed: {result.stderr}")
    output = workspace / "smoke.txt"
    if not output.is_file() or output.read_bytes() != b"installed bundle":
        raise RuntimeError("extracted scripted CLI task did not write the expected file")
    print("Extracted CLI completed a scripted task and verified its output file")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("tui", type=Path)
    parser.add_argument("--scripted-cli", action="store_true", help="run a no-model CLI task after extraction")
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
        if args.scripted_cli:
            scripted_cli_task(cli, work)


if __name__ == "__main__":
    main()
