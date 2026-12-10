"""Check the ELF64 architecture of trusted Linux bundle inputs without running them."""

import argparse
from pathlib import Path
import struct


ELF_HEADER = struct.Struct("<16sHHIQQQIHHHHHH")
MACHINES = {"x86_64": 62, "aarch64": 183}


def check_target(path, architecture):
    with path.open("rb") as binary:
        header = binary.read(ELF_HEADER.size)
    if len(header) != ELF_HEADER.size:
        raise ValueError("truncated ELF header")
    ident, kind, machine, version, *rest = ELF_HEADER.unpack(header)
    if (
        ident[:7] != b"\x7fELF\x02\x01\x01"
        or kind not in (2, 3)  # ET_EXEC or ET_DYN (PIE)
        or version != 1
        or rest[4] != ELF_HEADER.size
    ):
        raise ValueError("expected a current little-endian ELF64 executable header")
    if machine != MACHINES[architecture]:
        raise ValueError(f"ELF machine {machine} does not match {architecture}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("architecture", choices=MACHINES)
    parser.add_argument("binaries", nargs="+", type=Path)
    args = parser.parse_args()
    for binary in args.binaries:
        try:
            check_target(binary, args.architecture)
        except (OSError, ValueError) as error:
            parser.exit(1, f"{binary.name}: {error}\n")
    print(f"ELF64 architecture verified: {args.architecture}")


if __name__ == "__main__":
    main()
