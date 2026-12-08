#!/usr/bin/env python3
"""Verify the local Windows parser backport against the published Cargo package."""

import argparse
import hashlib
import io
from pathlib import Path, PurePosixPath
import subprocess
import tarfile
import tempfile
from urllib.request import urlopen

PACKAGE = "crossterm-0.29.0"
SOURCE = f"https://static.crates.io/crates/crossterm/{PACKAGE}.crate"
CHECKSUM = "d8b9f2e4c67f833b660cdb0a3523065869fb35570177239812ed4c905aeff87b"
WINDOWS_INPUT = (
    "src/event/sys/windows/parse.rs",
    "src/event/source/windows.rs",
)
ROOT = Path(__file__).resolve().parent.parent
ARCHIVE_LIMIT = 256 * 1024
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


def verify_vendor(archive):
    if hashlib.sha256(archive).hexdigest() != CHECKSUM:
        raise SystemExit("published Crossterm archive checksum mismatch")
    expected = {}
    preserved = {"LICENSE", "README.md", "Cargo.toml", "Cargo.toml.orig", ".cargo_vcs_info.json"}
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as package:
        for member in package:
            relative = PurePosixPath(member.name).relative_to(PACKAGE).as_posix()
            if member.isfile() and (relative in preserved or relative.startswith(("src/", "examples/"))):
                expected[relative] = package.extractfile(member).read()

    patch = ROOT / "vendor" / "patches" / f"{PACKAGE}-windows-input.patch"
    with tempfile.TemporaryDirectory() as scratch:
        for relative in WINDOWS_INPUT:
            parser_file = Path(scratch) / relative
            parser_file.parent.mkdir(parents=True, exist_ok=True)
            parser_file.write_bytes(expected[relative].replace(b"\r\n", b"\n"))
        subprocess.run(
            ["git", "apply", "--whitespace=error",
             *(f"--include={relative}" for relative in WINDOWS_INPUT), str(patch)],
            cwd=scratch,
            check=True,
        )
        for relative in WINDOWS_INPUT:
            original = expected[relative]
            patched = (Path(scratch) / relative).read_bytes()
            expected[relative] = patched.replace(b"\n", b"\r\n") if b"\r\n" in original else patched
            if expected[relative] == original:
                raise SystemExit(f"Windows input backport did not modify {relative}")

    vendor = ROOT / "vendor" / PACKAGE
    files = {
        path.relative_to(vendor).as_posix(): path
        for path in vendor.rglob("*")
        if path.is_symlink() or path.is_file()
    }
    if files.keys() != expected.keys():
        raise SystemExit(f"unexpected vendored paths: {sorted(files.keys() ^ expected.keys())}")
    for relative, path in sorted(files.items()):
        if path.is_symlink() or path.read_bytes() != expected[relative]:
            raise SystemExit(f"vendored Crossterm differs from the verified archive + patch: {relative}")
    print("Verified published Crossterm files and isolated Windows parser patch")


def prepare_registry_view():
    """Restore just Crossterm's registry identity in the disposable Audit checkout."""
    manifest = ROOT / "Cargo.toml"
    lock = ROOT / "Cargo.lock"
    manifest_text = manifest.read_text(encoding="utf-8")
    lock_text = lock.read_text(encoding="utf-8")
    replacement = (
        "\n[patch.crates-io]\n"
        "# Remove after the registry release passes the native Windows input regression.\n"
        f'crossterm = {{ path = "vendor/{PACKAGE}" }}\n'
    )
    stanza = '[[package]]\nname = "crossterm"\nversion = "0.29.0"\ndependencies = ['
    identity = f'source = "{REGISTRY}"\nchecksum = "{CHECKSUM}"\n'
    if manifest_text.count(replacement) != 1 or lock_text.count(stanza) != 1:
        raise SystemExit("cannot restore the exact locked Crossterm registry package for auditing")
    manifest.write_text(manifest_text.replace(replacement, ""), encoding="utf-8")
    lock.write_text(
        lock_text.replace(stanza, stanza.replace("dependencies = [", identity + "dependencies = [")),
        encoding="utf-8",
    )


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--archive", type=Path, help="optional already-downloaded crates.io archive")
    cli.add_argument("--registry-view", action="store_true", help="mutates the disposable CI checkout")
    args = cli.parse_args()
    if args.archive:
        with args.archive.open("rb") as archive:
            data = archive.read(ARCHIVE_LIMIT + 1)
    else:
        with urlopen(SOURCE, timeout=20) as archive:
            data = archive.read(ARCHIVE_LIMIT + 1)
    if len(data) > ARCHIVE_LIMIT:
        raise SystemExit("published Crossterm archive exceeded expected size limit")
    verify_vendor(data)
    if args.registry_view:
        prepare_registry_view()


if __name__ == "__main__":
    main()
