"""Print a SHA256SUMS list for explicitly selected local release candidates."""

import argparse
import hashlib
from pathlib import Path
import re
import sys


def checksum(path):
    digest = hashlib.sha256()
    with path.open("rb") as artifact:
        for chunk in iter(lambda: artifact.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="local artifact staging directory")
    parser.add_argument("artifacts", nargs="+", help="explicit artifact basenames")
    args = parser.parse_args()
    if len(set(args.artifacts)) != len(args.artifacts):
        parser.error("artifact names must be unique")

    lines = []
    for name in sorted(args.artifacts):
        if name == "SHA256SUMS" or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name):
            parser.error("expected a portable artifact basename other than SHA256SUMS")
        path = args.directory / name
        if path.is_symlink() or not path.is_file():
            parser.error(f"not a regular artifact file: {name}")
        try:
            lines.append(f"{checksum(path)}  {name}\n")
        except OSError as error:
            parser.error(str(error))

    # Emit nothing until every artifact has been read; use LF on every host.
    sys.stdout.buffer.write("".join(lines).encode("ascii"))


if __name__ == "__main__":
    main()
