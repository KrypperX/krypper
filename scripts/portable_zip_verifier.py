"""Verify one locally supplied Rejentt CI ZIP without installing or running it."""

import argparse
from contextlib import contextmanager
import hashlib
import hmac
import os
from pathlib import Path
import re
import stat
import tempfile
from zipfile import BadZipFile, ZIP_STORED, ZipFile

MIB = 1024 * 1024
MAX_ARCHIVE = 384 * MIB
COMMON_MEMBERS = {
    "LICENSE": MIB,
    "SOURCE_COMMIT": 41,
    "VERSION": 128,
    "notices/crossterm/LICENSE": MIB,
    "notices/models-dev/LICENSE": MIB,
    "notices/models-dev/metadata.json": MIB,
}
SOURCE_ID = re.compile(rb"[a-f0-9]{40}\n")
VERSION = re.compile(rb"rejentt [0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?\n")


@contextmanager
def verified_snapshot(archive, expected_digest, target):
    """Yield only the exact checksummed bytes after verifying every fixed member."""
    if not re.fullmatch(r"[a-f0-9]{64}", expected_digest):
        raise ValueError("expected 64 lowercase hexadecimal SHA-256 digits")
    if target not in ("macos", "windows"):
        raise ValueError("expected macos or windows ZIP layout")
    names = dict(COMMON_MEMBERS)
    suffix = ".exe" if target == "windows" else ""
    names.update({
        f"bin/{name}{suffix}": 192 * MIB
        for name in ("rejentt", "rejentt-tui")
    })

    flags = os.O_RDONLY | getattr(os, "O_BINARY", 0) | getattr(os, "O_NONBLOCK", 0)
    with tempfile.TemporaryFile() as snapshot:
        digest = hashlib.sha256()
        size = 0
        with os.fdopen(os.open(archive, flags), "rb") as source:
            info = os.fstat(source.fileno())
            if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= MAX_ARCHIVE:
                raise ValueError("expected a nonempty regular ZIP within the size limit")
            while chunk := source.read(MIB):
                size += len(chunk)
                if size > MAX_ARCHIVE:
                    raise ValueError("ZIP exceeds the size limit")
                digest.update(chunk)
                snapshot.write(chunk)
        if not hmac.compare_digest(digest.hexdigest(), expected_digest):
            raise ValueError("SHA-256 mismatch")
        snapshot.seek(0)

        with ZipFile(snapshot) as bundle:
            members = bundle.infolist()
            if len(members) != len(names) or {m.orig_filename for m in members} != set(names):
                raise ValueError("unexpected, duplicate or missing bundle members")
            for member in members:
                name = member.orig_filename
                mode = member.external_attr >> 16
                if (
                    member.compress_type != ZIP_STORED
                    or member.compress_size != member.file_size
                    or member.flag_bits & ~0x800
                    or stat.S_IFMT(mode) not in (0, stat.S_IFREG)
                    or mode & 0o7000
                    or member.external_attr & 0x10
                    or not 0 < member.file_size <= names[name]
                ):
                    raise ValueError(f"invalid ZIP member: {name}")
                with bundle.open(member) as content:
                    if name == "SOURCE_COMMIT" or name == "VERSION":
                        pattern = SOURCE_ID if name == "SOURCE_COMMIT" else VERSION
                        if not pattern.fullmatch(content.read()):
                            raise ValueError(f"invalid {name}")
                    else:
                        while content.read(MIB):
                            pass  # Read to EOF so ZipFile checks the CRC.
        snapshot.seek(0)
        yield snapshot


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--expected-sha256", required=True)
    parser.add_argument("--target", choices=("macos", "windows"), required=True)
    args = parser.parse_args()
    try:
        with verified_snapshot(args.archive, args.expected_sha256, args.target):
            print("Portable ZIP SHA-256 and layout verified before extraction")
    except (OSError, ValueError, BadZipFile) as error:
        parser.exit(1, f"Portable ZIP verification failed: {error}\n")


if __name__ == "__main__":
    main()
