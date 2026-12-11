"""Install a verified local macOS Krypper test ZIP into a new directory."""

import argparse
import ctypes
import os
from pathlib import Path
import platform
import shutil
import stat
import struct
import sys
import tempfile
from zipfile import BadZipFile, ZipFile

from portable_zip_verifier import verified_snapshot


CPU_TYPE = {"x86_64": 0x01000007, "arm64": 0x0100000C}
EXECUTABLES = {"bin/krypper", "bin/krypper-tui"}


def check_native_executable(path, architecture):
    with path.open("rb") as binary:
        header = binary.read(32)
    if len(header) == 32:
        magic, cpu, _, kind = struct.unpack_from("<4I", header)
        # Thin, little-endian MH_MAGIC_64 and MH_EXECUTE; no universal or dylib claim.
        if magic == 0xFEEDFACF and cpu == CPU_TYPE[architecture] and kind == 2:
            return
    raise ValueError(f"expected a thin macOS {architecture} executable: {path.name}")


def install(snapshot, prefix, architecture):
    prefix = prefix.absolute()
    if prefix.name in ("", ".", ".."):
        raise ValueError("choose a new prefix directory")
    rename = getattr(ctypes.CDLL(None, use_errno=True), "renameatx_np", None)
    if rename is None:
        raise ValueError("atomic no-replace installation is unavailable on this host")
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    rename.restype = ctypes.c_int

    parent = prefix.parent
    parent_fd = os.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        parent_info = os.fstat(parent_fd)
        if parent_info.st_uid != os.geteuid() or parent_info.st_mode & 0o022:
            raise ValueError("install parent must be owned by you and not writable by others")
        staging = Path(tempfile.mkdtemp(prefix="krypper-stage-", dir=parent))
        identity = staging.lstat()
        try:
            staging.chmod(0o700)
            # Create parents before children and restore owner traversal even
            # when the inherited umask removes owner permission bits.
            for directory in ("bin", "notices", "notices/crossterm", "notices/models-dev"):
                child = staging / directory
                child.mkdir(mode=0o700)
                child.chmod(0o700)
            with ZipFile(snapshot) as bundle:
                for member in bundle.infolist():
                    name = member.orig_filename
                    path = staging / name
                    with bundle.open(member) as source, path.open("xb") as output:
                        os.fchmod(output.fileno(), 0o700 if name in EXECUTABLES else 0o600)
                        shutil.copyfileobj(source, output, 1024 * 1024)
            for name in EXECUTABLES:
                check_native_executable(staging / name, architecture)

            if not os.path.samestat(parent_info, parent.lstat()) or not os.path.samestat(
                identity, os.stat(staging.name, dir_fd=parent_fd, follow_symlinks=False),
            ):
                raise ValueError("install parent or staging directory changed")
            # Darwin RENAME_EXCL: do not silently fall back to a replacing rename.
            if rename(parent_fd, os.fsencode(staging.name), parent_fd, os.fsencode(prefix.name), 0x00000004):
                error = ctypes.get_errno()
                raise OSError(error, os.strerror(error), str(prefix))
        finally:
            try:
                current = staging.lstat()
            except FileNotFoundError:
                pass
            else:
                if stat.S_ISDIR(current.st_mode) and os.path.samestat(identity, current):
                    shutil.rmtree(staging)
    finally:
        os.close(parent_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--expected-sha256", required=True)
    parser.add_argument("--prefix", required=True, type=Path)
    args = parser.parse_args()
    architecture = platform.machine()
    if sys.platform != "darwin" or architecture not in CPU_TYPE:
        parser.error("local installation requires macOS arm64 or x86_64")
    if os.geteuid() == 0:
        parser.error("local installation must not run as root")
    try:
        with verified_snapshot(args.archive, args.expected_sha256, "macos") as snapshot:
            install(snapshot, args.prefix, architecture)
    except (OSError, ValueError, BadZipFile) as error:
        parser.exit(1, f"Local macOS installation failed: {error}\n")


if __name__ == "__main__":
    main()
