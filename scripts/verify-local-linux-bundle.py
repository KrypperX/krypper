"""Check one local Linux dry-run bundle and optionally stage it privately."""

import argparse
import ctypes
from contextlib import ExitStack, contextmanager, nullcontext
import gzip
import hashlib
import hmac
import os
import platform
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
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


def process_file(stream, member, staging):
    name = member.name
    context = (staging / name).open("xb") if staging is not None else nullcontext(None)
    with context as output:
        if output is not None:
            os.fchmod(output.fileno(), 0o700 if name.startswith("bin/") else 0o600)
        if name in ("SOURCE_COMMIT", "VERSION"):
            data = read_exact(stream, member.size)
            pattern = SOURCE_ID if name == "SOURCE_COMMIT" else VERSION
            if not pattern.fullmatch(data):
                raise ValueError(f"invalid {name}")
            if output is not None:
                output.write(data)
        else:
            remaining = member.size
            while remaining:
                data = read_exact(stream, min(remaining, MIB))
                remaining -= len(data)
                if output is not None:
                    output.write(data)


def scan_bundle(stream, staging=None):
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

        if name in FILES:
            process_file(stream, member, staging)
        if any(read_exact(stream, -member.size % BLOCK)):
            raise ValueError("nonzero member padding")

    if read_exact(stream, BLOCK) != bytes(BLOCK):
        raise ValueError("expected two tar end blocks")
    trailing = stream.read(MAX_TRAILING_PADDING + 1)
    if len(trailing) > MAX_TRAILING_PADDING or len(trailing) % BLOCK or any(trailing):
        raise ValueError("unexpected data after the tar end blocks")
    if seen != DIRECTORIES | set(FILES):
        raise ValueError("required bundle members are missing")


def remove_original_stage(staging, identity):
    try:
        current = staging.lstat()
    except FileNotFoundError:
        return
    if os.path.samestat(identity, current):
        shutil.rmtree(staging)


@contextmanager
def stage_bundle(snapshot, parent):
    # The caller chooses an existing directory they control. Create only a
    # fresh, private child there, and never adopt archive permissions.
    staging = Path(tempfile.mkdtemp(prefix="krypper-stage-", dir=parent)).absolute()
    identity = staging.lstat()
    with ExitStack() as handles, ExitStack() as cleanup:
        cleanup.callback(remove_original_stage, staging, identity)
        # mkdir applies the inherited umask even to owner bits. Keep only
        # owner permissions, but ensure we can traverse and clean this tree.
        staging.chmod(0o700)
        stage_fd = os.open(staging, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        handles.callback(os.close, stage_fd)
        if not os.path.samestat(identity, os.fstat(stage_fd)):
            raise ValueError("private staging directory changed")
        # Retain the descriptor through cleanup so this inode cannot be reused.
        for name in sorted(DIRECTORIES):
            directory = staging / name
            directory.mkdir(mode=0o700)
            directory.chmod(0o700)
        snapshot.seek(0)
        with gzip.GzipFile(fileobj=snapshot) as stream:
            scan_bundle(stream, staging)
        yield staging
        cleanup.pop_all()


def install_bundle(snapshot, prefix):
    architecture = platform.machine()
    if sys.platform != "linux" or architecture not in ("x86_64", "aarch64"):
        raise ValueError("local installation requires Linux x86_64 or aarch64")
    if os.geteuid() == 0:
        raise ValueError("local installation must not run as root")
    prefix = prefix.absolute()
    if prefix.name in ("", ".", ".."):
        raise ValueError("expected a new directory name for the install prefix")

    # Refuse to emulate no-replace with a racy exists()+rename() sequence.
    rename = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
    if rename is None:
        raise ValueError("atomic no-replace installation is unavailable on this host")
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    rename.restype = ctypes.c_int
    rename_noreplace = 1  # Linux RENAME_NOREPLACE

    parent = prefix.parent
    parent_fd = os.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        owner = os.fstat(parent_fd)
        if owner.st_uid != os.geteuid() or owner.st_mode & 0o022:
            raise ValueError("install parent must be owned by you and not writable by others")

        # Linux procfs gives the staging helper an inode-anchored path.
        # Do not resolve this alias or reopen the caller's parent pathname.
        anchored_parent = Path("/proc/self/fd") / str(parent_fd)
        if not os.path.samestat(owner, anchored_parent.stat()):
            raise ValueError("cannot anchor staging to the opened install parent")
        with stage_bundle(snapshot, anchored_parent) as staging:
            checker = Path(__file__).with_name("check-linux-bundle-target.py")
            binaries = sorted(staging / name for name in FILES if name.startswith("bin/"))
            result = subprocess.run(
                [sys.executable, str(checker), architecture, *map(str, binaries)],
                capture_output=True, timeout=10, check=False, pass_fds=(parent_fd,),
            )
            if result.returncode:
                raise ValueError("bundle does not contain native Linux executables for this host")
            if rename(parent_fd, os.fsencode(staging.name), parent_fd, os.fsencode(prefix.name),
                      rename_noreplace):
                errno = ctypes.get_errno()
                raise OSError(errno, os.strerror(errno), str(prefix))
    finally:
        os.close(parent_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--expected-sha256", required=True, help="digest obtained separately")
    output = parser.add_mutually_exclusive_group()
    output.add_argument(
        "--stage-under", type=Path, metavar="DIRECTORY",
        help="stage in a new private child of an existing directory you control",
    )
    output.add_argument(
        "--install-prefix", type=Path, metavar="DIRECTORY",
        help="install locally into a new directory under a parent directory you own",
    )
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
            if args.install_prefix is not None:
                install_bundle(snapshot, args.install_prefix)
            elif args.stage_under is None:
                print("Local bundle SHA-256 and layout verified", flush=True)
            else:
                with stage_bundle(snapshot, args.stage_under) as staging:
                    # A shell consumes a pathname, not locale-dependent text.
                    record = os.fsencode(staging) + b"\n"
                    if sys.stdout.buffer.write(record) != len(record):
                        raise OSError("incomplete staging path report")
                    sys.stdout.buffer.flush()
    except (OSError, EOFError, ValueError, tarfile.TarError, zlib.error, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"Bundle verification failed: {error}\n")


if __name__ == "__main__":
    main()
