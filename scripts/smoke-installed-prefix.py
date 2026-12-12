"""Exercise install and uninstall in a disposable, isolated user prefix.

Only trusted executables extracted by the existing native bundle checks belong
here. This smoke does not download, publish, or change any user settings.
"""
import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(chunk)
    return checksum.hexdigest()


def run(command, args, cwd, env, input_text=None):
    return subprocess.run(
        [str(command), *args],
        cwd=cwd,
        env=env,
        input=input_text,
        stdin=subprocess.DEVNULL if input_text is None else None,
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=15,
        check=False,
    )


def verify(cli, tui, version_file, sandbox_runner=None):
    suffix = ".exe" if os.name == "nt" else ""
    names = {"rejentt": cli, "rejentt-tui": tui}
    if sandbox_runner is not None:
        if os.name != "posix":
            raise RuntimeError("unexpected sandbox companion for this host")
        names["rejentt-sandbox-runner"] = sandbox_runner
    version = version_file.read_text(encoding="ascii").rstrip("\r\n")
    if not version.startswith("rejentt ") or not version[8:] or "\n" in version:
        raise RuntimeError("unexpected bundle VERSION")
    expected_versions = {
        "rejentt": version,
        "rejentt-tui": "rejentt-tui " + version[8:],
    }
    with tempfile.TemporaryDirectory(prefix="rejentt install smoke ") as temporary:
        base = Path(temporary).resolve()
        prefix = base / "user prefix" / "bin"
        home = base / "user home"
        cwd = base / "empty workspace"
        for directory in (prefix, home, cwd):
            directory.mkdir(parents=True)
        sentinel = prefix / "unrelated-file.txt"
        sentinel.write_bytes(b"preserve this file\n")
        env = {
            "PATH": str(prefix),
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / "config"),
            "XDG_DATA_HOME": str(home / "data"),
            "USERPROFILE": str(home),
            "APPDATA": str(home / "roaming"),
            "LOCALAPPDATA": str(home / "local"),
            "TEMP": str(base),
            "TMP": str(base),
            "TMPDIR": str(base),
        }
        if os.name == "nt":
            for key in ("SYSTEMROOT", "WINDIR", "SYSTEMDRIVE"):
                if key in os.environ:
                    env[key] = os.environ[key]
            env["PATHEXT"] = ".EXE"
        installed = {}
        for name, source in names.items():
            if source.is_symlink() or not source.is_file():
                raise RuntimeError(f"expected a regular extracted executable: {name}")
            target = prefix / (name + suffix)
            if target.exists():
                raise RuntimeError(f"unexpected existing executable: {name}")
            shutil.copy2(source, target)
            if digest(target) != digest(source):
                raise RuntimeError(f"installed executable differs from extracted input: {name}")
            found = shutil.which(name + suffix, path=env["PATH"])
            if found is None or Path(found).resolve() != target:
                raise RuntimeError(f"installed executable not found in isolated PATH: {name}")
            installed[name] = target

        for name, expected in expected_versions.items():
            found = shutil.which(name + suffix, path=env["PATH"])
            result = run(found, ["--version"], cwd, env)
            if result.returncode or result.stderr or result.stdout.strip() != expected:
                raise RuntimeError(f"unexpected version from the installed {name}")
        # Exercise the copyable Quickstart command through the Linux user PATH.
        # Keep the existing direct executable launch on other hosts.
        command = installed["rejentt"]
        if sys.platform == "linux":
            if shutil.which("cargo", path=env["PATH"]) is not None:
                raise RuntimeError("Cargo unexpectedly present on the runtime PATH")
            command = "rejentt"
        task = run(
            command,
            ["task", "--no-config", "--goal", "Try Rejentt", "--max-actions", "1"],
            cwd,
            env,
            input_text="complete Hello from Rejentt\n",
        )
        if task.returncode or "Task outcome: succeeded" not in task.stdout.splitlines():
            raise RuntimeError("installed CLI did not complete the no-effect task")
        if (
            sys.platform == "linux"
            and "Turn outcome: success: Hello from Rejentt" not in task.stdout.splitlines()
        ):
            raise RuntimeError("installed CLI did not return the documented Quickstart result")
        if list(cwd.iterdir()) or list(home.iterdir()):
            raise RuntimeError("smoke wrote to the isolated workspace or user settings")
        for name, target in installed.items():
            target.unlink()
            if shutil.which(name + suffix, path=env["PATH"]) is not None:
                raise RuntimeError(f"executable is still on isolated PATH after uninstall: {name}")
        if list(prefix.iterdir()) != [sentinel] or sentinel.read_bytes() != b"preserve this file\n":
            raise RuntimeError("uninstall changed an unrelated file")
    print("Verified isolated prefix install, PATH, CLI/TUI versions, no-model task, and uninstall")
    if sys.platform == "linux":
        print("Linux Quickstart: first task succeeded on isolated PATH without Cargo or a model")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("tui", type=Path)
    parser.add_argument("version", type=Path)
    parser.add_argument("--sandbox-runner", type=Path)
    args = parser.parse_args()
    verify(args.cli, args.tui, args.version, args.sandbox_runner)


if __name__ == "__main__":
    main()
