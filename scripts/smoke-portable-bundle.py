"""Smoke-test a disposable CLI/TUI ZIP built from trusted local binaries."""

import argparse
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
from zipfile import ZipFile, ZipInfo


ROOT = Path(__file__).resolve().parents[1]


def checkout_revision():
    # Resolve this checkout, not a repository or object store selected by the caller.
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("GIT_")}
    result = subprocess.run(
        ["git", "--no-replace-objects", "rev-parse", "--verify", "HEAD"],
        cwd=ROOT, env=env, capture_output=True, check=True, timeout=10,
        text=True, encoding="ascii",
    )
    revision = result.stdout.strip()
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        raise RuntimeError("expected a full source checkout revision")
    expected = os.environ.get("GITHUB_SHA")
    if expected is not None and expected != revision:
        raise RuntimeError("source checkout revision does not match GITHUB_SHA")
    return revision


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



def verify_extracted_versions(cli, tui, version_file, work):
    cli_version = version(cli, "rejentt", work)
    if (
        f"rejentt {cli_version}\n".encode("utf-8") != version_file.read_bytes()
        or version(tui, "rejentt-tui", work) != cli_version
    ):
        raise RuntimeError("ZIP VERSION does not match extracted CLI and TUI package versions")
    return cli_version


def check_help(cli, tui, work):
    workspace = work / "help-workspace"
    home = work / "help-home"
    runtime_path = work / "help-path"
    for directory in (workspace, home, runtime_path):
        directory.mkdir()
    env = {name: os.environ[name] for name in ("SystemRoot", "WINDIR") if name in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), PATH=str(runtime_path),
               TEMP=str(work), TMP=str(work), TMPDIR=str(work))
    for binary, expected in (
        (cli, "rejentt-tui --help"),
        (tui, "rejentt-tui --take-terminal"),
    ):
        result = subprocess.run(
            [str(binary), "--help"], cwd=workspace, env=env, stdin=subprocess.DEVNULL,
            capture_output=True, check=True, timeout=10, text=True, encoding="utf-8",
        )
        if (expected not in {line.strip() for line in result.stdout.splitlines()}
                or result.stderr or "\x1b" in result.stdout):
            raise RuntimeError(f"unexpected help output from extracted {binary.name}")
    if any(workspace.iterdir()) or any(home.iterdir()):
        raise RuntimeError("extracted CLI/TUI help wrote to the workspace or home")
    print("Extracted CLI and TUI help verified without an interactive terminal")


def check_workspace_unavailable(binary, work):
    workspace = work / "task"
    home = work / "task-home"
    runtime_path = work / "task-path"
    for directory in (workspace, home, runtime_path):
        directory.mkdir()
    # Keep Windows system-directory settings without forwarding host
    # configuration or credentials to the extracted CLI.
    env = {name: os.environ[name] for name in ("SystemRoot", "WINDIR") if name in os.environ}
    env.update(HOME=str(home), USERPROFILE=str(home), PATH=str(runtime_path),
               TEMP=str(work), TMP=str(work), TMPDIR=str(work))

    def run_task(actions):
        return subprocess.run(
            [str(binary), "task", "--no-config", "--goal", "Check the local ZIP",
             "--max-actions", "2"],
            cwd=workspace, env=env, input=actions,
            capture_output=True, timeout=15, text=True, encoding="utf-8",
        )

    completed = run_task("complete done\n")
    if completed.returncode != 0 or "Task outcome: succeeded" not in completed.stdout.splitlines():
        raise RuntimeError(f"extracted CLI could not complete a no-effect task:\n"
                           f"{completed.stdout}\n{completed.stderr}")

    result = run_task("create smoke.txt installed bundle\ncomplete done\n")
    if (
        result.returncode != 1
        or "Task outcome: failed" not in result.stdout.splitlines()
        or "workspace operations are unavailable on this platform" not in (result.stdout + result.stderr)
        or any(workspace.iterdir())
    ):
        raise RuntimeError(f"extracted CLI did not reject an unavailable workspace operation "
                           f"without effects (exit {result.returncode}):\n"
                           f"{result.stdout}\n{result.stderr}")
    print("Extracted CLI completes a no-effect task and rejects unavailable workspace writes")


def native_pty_smoke(cli, tui, work):
    home = work / "pty-home"
    runtime_path = work / "pty-path"
    home.mkdir()
    runtime_path.mkdir()
    # The existing PTY fixture chooses its own platform-default PATH for
    # the live CLI producer; this only isolates the driver and viewer.
    # The driver owns bounded waits and child cleanup; keep the job-level timeout.
    subprocess.run(
        [sys.executable, str(ROOT / "scripts/smoke-tui-pty.py"), str(tui),
         "--cli-binary", str(cli)],
        cwd=work, env={"HOME": str(home), "PATH": str(runtime_path)},
        check=True,
    )
    print("Native PTY smoke passed with the extracted CLI and TUI")


def rehearse_local_install(archive, expected_digest, work, platform_name, script):
    prefix = work / "local install prefix"
    command = [
        sys.executable, str(ROOT / "scripts" / script),
        str(archive), "--expected-sha256", expected_digest, "--prefix", str(prefix),
    ]
    # Prove the macOS installer sets all file and directory permissions,
    # even if the inherited mask removes every permission bit.
    options = {"umask": 0o777} if platform_name == "macOS" else {}
    if platform_name == "macOS":
        acl_parent = work / "acl parent"
        acl_parent.mkdir()
        acl_prefix = acl_parent / "new prefix"
        # This disposable fixture adds only a deny rule, not write access.
        subprocess.run(["/bin/chmod", "+a", "everyone deny delete", str(acl_parent)], check=True, timeout=10)
        try:
            result = subprocess.run(
                [*command[:-1], str(acl_prefix)], capture_output=True, text=True,
                check=False, timeout=60, **options,
            )
            if (not result.returncode or "must not have an extended ACL" not in result.stderr
                    or list(acl_parent.iterdir())):
                raise RuntimeError("macOS installer did not refuse a parent with an extended ACL")
        finally:
            subprocess.run(["/bin/chmod", "-N", str(acl_parent)], check=True, timeout=10)
        print("Native macOS refused ACL-bearing install parent before staging", flush=True)
    bad_digest = command.copy()
    bad_digest[4] = "0" * 64
    result = subprocess.run(bad_digest, capture_output=True, text=True, check=False, timeout=60, **options)
    if not result.returncode or "SHA-256 mismatch" not in result.stderr or prefix.exists():
        raise RuntimeError(f"the {platform_name} installer did not reject a wrong digest before installation")
    # A replacing Unix rename can silently replace an empty directory.
    prefix.mkdir()
    empty_identity = prefix.stat()
    result = subprocess.run(command, capture_output=True, text=True, check=False, timeout=60, **options)
    if (not result.returncode or f"Local {platform_name} installation failed" not in result.stderr
            or not os.path.samestat(empty_identity, prefix.stat()) or list(prefix.iterdir())):
        raise RuntimeError(f"the {platform_name} installer did not preserve an empty existing prefix")
    prefix.rmdir()
    subprocess.run(command, check=True, timeout=60, **options)
    sentinel = prefix / "unrelated.txt"
    sentinel.write_bytes(b"keep existing user files")
    result = subprocess.run(command, capture_output=True, text=True, check=False, timeout=60, **options)
    if not result.returncode or f"Local {platform_name} installation failed" not in result.stderr:
        raise RuntimeError(f"the {platform_name} installer did not refuse an existing prefix")
    if sentinel.read_bytes() != b"keep existing user files":
        raise RuntimeError(f"the {platform_name} installer modified an existing prefix")
    if list(work.glob("rejentt-stage-*")):
        raise RuntimeError(f"local {platform_name} installer left staging behind")
    print(f"Native {platform_name} local ZIP installed and existing prefix was not replaced", flush=True)
    return prefix


def main():
    from portable_zip_verifier import verified_snapshot

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("tui", type=Path)
    parser.add_argument("--check-workspace-unavailable", action="store_true",
                        help="verify the extracted CLI rejects writes on an unsupported backend")
    parser.add_argument("--native-pty", action="store_true", help="run the existing Unix PTY smoke after extraction")
    args = parser.parse_args()
    if args.native_pty and sys.platform not in ("linux", "darwin"):
        parser.error("--native-pty requires Linux or macOS")
    suffix = ".exe" if os.name == "nt" else ""
    cli_name = f"bin/rejentt{suffix}"
    tui_name = f"bin/rejentt-tui{suffix}"
    inputs = {
        cli_name: args.cli,
        tui_name: args.tui,
        "LICENSE": ROOT / "LICENSE",
        "notices/crossterm/LICENSE": ROOT / "vendor/crossterm-0.29.0/LICENSE",
        "notices/models-dev/LICENSE": ROOT / "snapshots/models-dev/LICENSE",
        "notices/models-dev/metadata.json": ROOT / "snapshots/models-dev/metadata.json",
    }

    revision = checkout_revision()

    with tempfile.TemporaryDirectory(prefix="rejentt-bundle-") as temporary:
        work = Path(temporary)
        # Match the Linux tarball's standalone CLI version line. Query the
        # trusted input only after checking which checkout is being packaged.
        expected_version = version(args.cli.resolve(strict=True), "rejentt", work)
        metadata = {
            "SOURCE_COMMIT": (revision + "\n").encode("ascii"),
            "VERSION": f"rejentt {expected_version}\n".encode("utf-8"),
        }
        expected_members = sorted([*inputs, *metadata])
        artifact = work / "rejentt-cli-tui-smoke.zip"
        with ZipFile(artifact, "w") as bundle:
            for name in expected_members:
                data = metadata[name] if name in metadata else inputs[name].read_bytes()
                bundle.writestr(ZipInfo(name), data)

        subprocess.run(
            [sys.executable, str(ROOT / "scripts/release_checksums.py"),
             "--write", str(work), artifact.name],
            check=True, timeout=10,
        )
        manifest = (work / "SHA256SUMS").read_bytes()
        match = re.fullmatch(rb"([0-9a-f]{64})  " + re.escape(os.fsencode(artifact.name)) + rb"\n", manifest)
        if not match:
            raise RuntimeError("unexpected bundle checksum manifest")

        extracted = work / "extracted"
        # The smoke consumes the same privately verified bytes, not a reopened pathname.
        target = "windows" if os.name == "nt" else "macos"
        with verified_snapshot(artifact, match[1].decode("ascii"), target) as snapshot, ZipFile(snapshot) as bundle:
            print("Portable ZIP SHA-256 and layout verified before extraction")
            if bundle.namelist() != expected_members:
                raise RuntimeError("unexpected bundle members")
            for name in expected_members:
                content = bundle.read(name)
                source = metadata[name] if name in metadata else inputs[name].read_bytes()
                if content != source:
                    raise RuntimeError(f"bundle member differs from source: {name}")
                output = extracted / name
                output.parent.mkdir(parents=True, exist_ok=True)
                output.write_bytes(content)

        installers = {
            "win32": ("Windows", "install-windows-local.py"),
            "darwin": ("macOS", "install-macos-local.py"),
        }
        if sys.platform in installers:
            installed = rehearse_local_install(
                artifact, match[1].decode("ascii"), work, *installers[sys.platform],
            )
            for name in expected_members:
                if (installed / name).read_bytes() != (extracted / name).read_bytes():
                    raise RuntimeError(f"installed member differs from verified ZIP: {name}")
            extracted = installed

        cli, tui = extracted / cli_name, extracted / tui_name
        if sys.platform == "darwin":
            for executable in (cli, tui):
                if stat.S_IMODE(executable.stat().st_mode) != 0o700:
                    raise RuntimeError("installed macOS executable is not owner-only executable")
            print("Native macOS installed executable modes verified without repair", flush=True)
        elif os.name != "nt":
            # Raw ZIP extraction does not retain executable modes.
            cli.chmod(0o755)
            tui.chmod(0o755)
        cli_version = verify_extracted_versions(cli, tui, extracted / "VERSION", work)
        print(f"Extracted CLI and TUI report {cli_version}; ZIP checksum and notices verified")
        print(f"ZIP VERSION matches extracted CLI and TUI: {cli_version}")
        print(f"ZIP source checkout verified: {revision}")
        check_help(cli, tui, work)
        subprocess.run(
            [sys.executable, str(ROOT / "scripts/smoke-installed-prefix.py"),
             str(cli), str(tui), str(extracted / "VERSION"),
             ],
            check=True, timeout=60,
        )
        if args.check_workspace_unavailable:
            check_workspace_unavailable(cli, work)
        if args.native_pty:
            native_pty_smoke(cli, tui, work)


if __name__ == "__main__":
    main()
