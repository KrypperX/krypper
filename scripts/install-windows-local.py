"""Install a verified, local Windows x64 Rejentt test ZIP into a new folder."""

import argparse
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import tempfile
from zipfile import BadZipFile, ZipFile

from portable_zip_verifier import verified_snapshot


def check_x64_executable(path):
    with path.open("rb") as binary:
        header = binary.read(64)
        if len(header) == 64 and header.startswith(b"MZ"):
            offset = int.from_bytes(header[60:64], "little")
            if 64 <= offset <= path.stat().st_size - 6:
                binary.seek(offset)
                if binary.read(6) == b"PE\0\0\x64\x86":
                    return
    raise ValueError(f"expected a Windows x64 executable: {path.name}")


def validate_destination(prefix):
    # Keep this dry run on an ordinary local drive, without namespace aliases.
    prefix = prefix.absolute()
    if not re.fullmatch(r"[A-Za-z]:", prefix.drive) or not prefix.is_absolute():
        raise ValueError("choose a new prefix on a local drive")
    for part in prefix.parts[1:]:
        if (
            part.endswith((".", " "))
            or re.search(r'[<>:"|?*\x00-\x1f]', part)
            or re.fullmatch(r"(?:CON|PRN|AUX|NUL|COM[1-9¹²³]|LPT[1-9¹²³]|CONIN\$|CONOUT\$)",
                            part.split(".", 1)[0].rstrip().upper())
        ):
            raise ValueError("choose a destination without reserved Windows path components")
    if not prefix.name:
        raise ValueError("choose a new prefix directory, not a drive root")
    for path in reversed(prefix.parents):
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            raise ValueError("install parent must be an existing directory without reparse points")
    return prefix


def install(snapshot, prefix):
    parent = prefix.parent
    parent_info = parent.lstat()
    staging = Path(tempfile.mkdtemp(prefix="krypper-stage-", dir=parent))
    identity = staging.lstat()
    try:
        # verified_snapshot already accepted only the fixed Windows names and
        # ordinary files. Do not use ZipFile.extract (or open the source again).
        with ZipFile(snapshot) as bundle:
            for member in bundle.infolist():
                path = staging / member.orig_filename
                path.parent.mkdir(parents=True, exist_ok=True)
                with bundle.open(member) as source, path.open("xb") as output:
                    shutil.copyfileobj(source, output, 1024 * 1024)
        for executable in ("krypper.exe", "krypper-tui.exe"):
            check_x64_executable(staging / "bin" / executable)
        current_parent = parent.lstat()
        if not stat.S_ISDIR(current_parent.st_mode) or not os.path.samestat(parent_info, current_parent):
            raise ValueError("install parent changed during staging")
        # On Windows only, os.rename fails if the destination already exists.
        # Never replace, modify, or remove an existing prefix.
        os.rename(staging, prefix)
    finally:
        try:
            current = staging.lstat()
        except FileNotFoundError:
            pass
        else:
            if os.path.samestat(identity, current):
                shutil.rmtree(staging)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--expected-sha256", required=True)
    parser.add_argument("--prefix", required=True, type=Path)
    args = parser.parse_args()
    if os.name != "nt" or platform.machine().lower() not in ("amd64", "x86_64"):
        parser.error("local installation requires native Windows x64")
    try:
        prefix = validate_destination(args.prefix)
        with verified_snapshot(args.archive, args.expected_sha256, "windows") as snapshot:
            install(snapshot, prefix)
    except (OSError, ValueError, BadZipFile) as error:
        parser.exit(1, f"Local Windows installation failed: {error}\n")


if __name__ == "__main__":
    main()
