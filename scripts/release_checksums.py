"""Generate a SHA256SUMS list for explicitly selected local release candidates."""

import argparse
import hashlib
from pathlib import Path
import re
import sys
import tempfile


# Windows reserves these stems even with extensions; the ASCII basename rule
# already excludes the superscript digit variants.
# https://learn.microsoft.com/windows/win32/fileio/naming-a-file
WINDOWS_DEVICE_STEM = re.compile(r"(?:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])")


def portable_artifact_name(name):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name) or name.endswith("."):
        return False
    return not WINDOWS_DEVICE_STEM.fullmatch(name.partition(".")[0].upper())


def checksum(path):
    digest = hashlib.sha256()
    with path.open("rb") as artifact:
        for chunk in iter(lambda: artifact.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def replace_manifest(path, data):
    with tempfile.NamedTemporaryFile(
        dir=path.parent, prefix=".SHA256SUMS.", delete=False
    ) as output:
        temporary = Path(output.name)
        try:
            output.write(data)
            output.close()
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="local artifact staging directory")
    parser.add_argument("artifacts", nargs="+", help="explicit artifact basenames")
    parser.add_argument(
        "--write", action="store_true", help="atomically replace SHA256SUMS instead of printing"
    )
    args = parser.parse_args()
    if len(set(args.artifacts)) != len(args.artifacts):
        parser.error("artifact names must be unique")

    lines = []
    manifest = args.directory / "SHA256SUMS"
    for name in sorted(args.artifacts):
        if name == "SHA256SUMS" or not portable_artifact_name(name):
            parser.error("expected a portable artifact basename other than SHA256SUMS")
        path = args.directory / name
        if path.is_symlink() or not path.is_file():
            parser.error(f"not a regular artifact file: {name}")
        try:
            try:
                aliases_manifest = path.samefile(manifest)
            except FileNotFoundError:
                aliases_manifest = False
            if aliases_manifest:
                parser.error(f"artifact refers to SHA256SUMS: {name}")
            lines.append(f"{checksum(path)}  {name}\n")
        except OSError as error:
            parser.error(str(error))

    # Emit nothing until every artifact has been read; use LF on every host.
    data = "".join(lines).encode("ascii")
    try:
        if args.write:
            replace_manifest(manifest, data)
        else:
            sys.stdout.buffer.write(data)
    except OSError as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
