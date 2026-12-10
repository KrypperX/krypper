"""Check one local Linux dry-run bundle without extracting or executing it."""

import argparse
import gzip
import hashlib
import hmac
import os
from pathlib import Path
import re
import stat
import tarfile
import tempfile
import zlib


BLOCK = 512
MIB = 1024 * 1024
MAX_COMPRESSED = 128 * MIB
# The Linux dry run packages the existing default Cargo debug binaries too.
# Keep fixed limits without copying the complete decoded archive into memory.
MAX_EXECUTABLE = 192 * MIB
MAX_CONTENT = 384 * MIB
MAX_TRAILING_PADDING = 20 * BLOCK
DIRECTORIES = {"bin", "notices", "notices/crossterm", "notices/models-dev"}
FILES = {
    "bin/krypper": MAX_EXECUTABLE,
    "bin/krypper-tui": MAX_EXECUTABLE,
    "bin/krypper-sandbox-runner": MAX_EXECUTABLE,
    "LICENSE": MIB,
    "SOURCE_COMMIT": 41,
    "VERSION": 128,
    "notices/crossterm/LICENSE": MIB,
    "notices/models-dev/LICENSE": MIB,
    "notices/models-dev/metadata.json": MIB,
}
HEX_DIGEST = re.compile(r"[a-f0-9]{64}")
SOURCE_ID = re.compile(rb"[a-f0-9]{40}\n")
VERSION = re.compile(rb"krypper [0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?\n")


def snapshot_archive(path, destination, expected_digest):
    # Check the opened object, not a previously checked pathname. NONBLOCK
    # avoids waiting on a FIFO; final-component symlinks are not accepted.
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    digest = hashlib.sha256()
    remaining = MAX_COMPRESSED
    with os.fdopen(os.open(path, flags), "rb") as source:
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= MAX_COMPRESSED:
            raise ValueError("expected a nonempty regular archive within the compressed size limit")
        while data := source.read(min(remaining + 1, MIB)):
            remaining -= len(data)
            if remaining < 0:
                raise ValueError("archive exceeds the compressed size limit")
            digest.update(data)
            destination.write(data)
    if not hmac.compare_digest(digest.hexdigest(), expected_digest):
        raise ValueError("SHA-256 mismatch")
    destination.seek(0)


def read_exact(stream, size):
    data = stream.read(size)
    if len(data) != size:
        raise ValueError("truncated tar data")
    return data


def scan_bundle(stream):
    seen = set()
    total = 0
    while True:
        block = read_exact(stream, BLOCK)
        if block == bytes(BLOCK):
            break
        if block[257:265] != b"ustar\x0000":
            raise ValueError("expected USTAR member header")
        member = tarfile.TarInfo.frombuf(block, "ascii", "strict")
        name = member.name
        if name in seen:
            raise ValueError("duplicate bundle member")
        if name in DIRECTORIES:
            if member.type != tarfile.DIRTYPE or member.size != 0:
                raise ValueError("expected a zero-size directory record")
        elif name in FILES:
            if member.type != tarfile.REGTYPE:
                raise ValueError(f"{name}: expected a regular file")
            if not 0 < member.size <= FILES[name]:
                raise ValueError(
                    f"{name}: size {member.size} is not within its member size limit "
                    f"({FILES[name]} bytes)"
                )
        else:
            raise ValueError("unexpected bundle member")
        if member.mode & 0o7000 or member.linkname:
            raise ValueError("unexpected special mode or link target")
        seen.add(name)
        total += member.size
        if total > MAX_CONTENT:
            raise ValueError("archive exceeds the uncompressed content limit")

        if name == "SOURCE_COMMIT":
            if not SOURCE_ID.fullmatch(read_exact(stream, member.size)):
                raise ValueError("invalid SOURCE_COMMIT")
        elif name == "VERSION":
            if not VERSION.fullmatch(read_exact(stream, member.size)):
                raise ValueError("invalid VERSION")
        else:
            remaining = member.size
            while remaining:
                remaining -= len(read_exact(stream, min(remaining, MIB)))
        if any(read_exact(stream, -member.size % BLOCK)):
            raise ValueError("nonzero member padding")

    if read_exact(stream, BLOCK) != bytes(BLOCK):
        raise ValueError("expected two tar end blocks")
    trailing = stream.read(MAX_TRAILING_PADDING + 1)
    if len(trailing) > MAX_TRAILING_PADDING or len(trailing) % BLOCK or any(trailing):
        raise ValueError("unexpected data after the tar end blocks")
    if seen != DIRECTORIES | set(FILES):
        raise ValueError("required bundle members are missing")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--expected-sha256", required=True, help="digest obtained separately")
    args = parser.parse_args()
    if not HEX_DIGEST.fullmatch(args.expected_sha256):
        parser.error("expected 64 lowercase hexadecimal SHA-256 digits")
    if not hasattr(os, "O_NOFOLLOW") or not hasattr(os, "O_NONBLOCK"):
        parser.error("this dry-run checker requires a POSIX host")
    try:
        with tempfile.TemporaryFile() as snapshot:
            snapshot_archive(args.archive, snapshot, args.expected_sha256)
            with gzip.GzipFile(fileobj=snapshot) as stream:
                scan_bundle(stream)
    except (OSError, EOFError, ValueError, tarfile.TarError, zlib.error) as error:
        parser.exit(1, f"Bundle verification failed: {error}\n")
    print("Local bundle SHA-256 and layout verified")


if __name__ == "__main__":
    main()
