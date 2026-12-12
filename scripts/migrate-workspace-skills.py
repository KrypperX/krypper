#!/usr/bin/env python3
"""Rename repository-local skill data to the canonical Product identity."""

from __future__ import annotations

import argparse
import ctypes
import errno
import json
import os
from pathlib import Path
import shutil
import stat
import sys
import tempfile


PREVIOUS_DIRECTORY = Path(".krypper/skills")
CANONICAL_DIRECTORY = Path(".rejentt/skills")
PREVIOUS_SCHEMA = "krypper-skill/v1"
CANONICAL_SCHEMA = "rejentt-skill/v1"


class MigrationError(Exception):
    pass


class JsonObject:
    def __init__(self, pairs):
        self.pairs = pairs


def _entry_paths(root: Path) -> set[Path]:
    paths = {Path(".")}

    def raise_walk_error(error):
        raise error

    for current, directories, files in os.walk(
        root, followlinks=False, onerror=raise_walk_error
    ):
        current_path = Path(current)
        for name in directories + files:
            paths.add((current_path / name).relative_to(root))
    return paths


def _manifest_paths(root: Path) -> list[Path]:
    manifests = []
    for relative in sorted(path for path in _entry_paths(root) if path.suffix == ".json"):
        path = root / relative
        mode = path.lstat().st_mode
        if not stat.S_ISREG(mode):
            raise MigrationError(f"a discovered skill manifest is not a regular file: {relative}")
        manifests.append(path)
    return manifests


def _top_level_schema_span(text: str) -> tuple[int, int, object] | None:
    decoder = json.JSONDecoder()
    index = 0

    def skip_whitespace(position: int) -> int:
        while position < len(text) and text[position] in " \t\r\n":
            position += 1
        return position

    index = skip_whitespace(index)
    if index >= len(text) or text[index] != "{":
        return None
    index += 1

    while True:
        index = skip_whitespace(index)
        if index >= len(text) or text[index] == "}":
            return None
        key, key_end = decoder.raw_decode(text, index)
        if not isinstance(key, str):
            return None
        index = skip_whitespace(key_end)
        if index >= len(text) or text[index] != ":":
            return None
        value_start = skip_whitespace(index + 1)
        value, value_end = decoder.raw_decode(text, value_start)
        if key == "schema":
            return value_start, value_end, value
        index = skip_whitespace(value_end)
        if index >= len(text) or text[index] != ",":
            return None
        index += 1


def transform_manifest(contents: bytes, path: Path) -> bytes:
    try:
        text = contents.decode("utf-8")
    except UnicodeDecodeError:
        return contents

    duplicates = []

    def object_pairs(pairs):
        keys = set()
        for key, _value in pairs:
            if key in keys:
                duplicates.append(key)
            keys.add(key)
        return JsonObject(pairs)

    try:
        document = json.loads(text, object_pairs_hook=object_pairs)
    except json.JSONDecodeError:
        return contents

    if not isinstance(document, JsonObject):
        return contents
    schemas = [value for key, value in document.pairs if key == "schema"]
    if PREVIOUS_SCHEMA not in schemas:
        return contents
    if len(schemas) != 1 or duplicates:
        raise MigrationError(f"cannot safely update duplicate JSON fields in {path}")

    span = _top_level_schema_span(text)
    if span is None:
        raise MigrationError(f"cannot safely locate the schema field in {path}")
    start, end, value = span
    if value != PREVIOUS_SCHEMA:
        raise MigrationError(f"cannot safely update the schema field in {path}")
    return (
        text[:start]
        + json.dumps(CANONICAL_SCHEMA, ensure_ascii=False)
        + text[end:]
    ).encode("utf-8")


def validate_tree(root: Path) -> None:
    for relative in _entry_paths(root):
        path = root if relative == Path(".") else root / relative
        mode = path.lstat().st_mode
        if not (stat.S_ISLNK(mode) or stat.S_ISDIR(mode) or stat.S_ISREG(mode)):
            raise MigrationError(f"the skill directory contains an unsupported entry: {relative}")


def _sync_directory(path: Path) -> None:
    if os.name == "nt":
        return
    flags = os.O_RDONLY
    if hasattr(os, "O_DIRECTORY"):
        flags |= os.O_DIRECTORY
    descriptor = os.open(path, flags)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def _replace_manifest(path: Path, contents: bytes) -> None:
    original = path.stat(follow_symlinks=False)
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=".rejentt-manifest-", dir=path.parent
    )
    temporary = Path(temporary_name)
    source_mode = stat.S_IMODE(original.st_mode)
    try:
        with os.fdopen(descriptor, "wb", closefd=False) as staged:
            staged.write(contents)
            staged.flush()
            os.fsync(descriptor)

        if hasattr(original, "st_uid") and hasattr(os, "chown"):
            staged_stat = temporary.stat()
            if (staged_stat.st_uid, staged_stat.st_gid) != (original.st_uid, original.st_gid):
                os.chown(temporary, original.st_uid, original.st_gid)
        shutil.copystat(path, temporary, follow_symlinks=False)
        if hasattr(original, "st_atime_ns"):
            os.utime(
                temporary,
                ns=(original.st_atime_ns, original.st_mtime_ns),
                follow_symlinks=False,
            )
        os.fsync(descriptor)

        if os.name == "nt" and not source_mode & stat.S_IWRITE:
            os.chmod(path, source_mode | stat.S_IWRITE)
        try:
            os.replace(temporary, path)
        except OSError:
            if os.name == "nt" and not source_mode & stat.S_IWRITE:
                os.chmod(path, source_mode)
            raise
        _sync_directory(path.parent)
    finally:
        try:
            os.close(descriptor)
        except OSError:
            pass
        try:
            if os.name == "nt" and temporary.exists():
                temporary.chmod(stat.S_IMODE(temporary.stat().st_mode) | stat.S_IWRITE)
            temporary.unlink()
        except FileNotFoundError:
            pass


def _rename_directory_no_replace(source: Path, destination: Path) -> None:
    source_bytes = os.fsencode(source)
    destination_bytes = os.fsencode(destination)
    if sys.platform.startswith("linux"):
        function = getattr(ctypes.CDLL(None, use_errno=True), "renameat2", None)
        if function is None:
            raise MigrationError("this Linux runtime does not provide atomic no-replace rename")
        function.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
        function.restype = ctypes.c_int
        result = function(-100, source_bytes, -100, destination_bytes, 1)
    elif sys.platform == "darwin":
        function = getattr(ctypes.CDLL(None, use_errno=True), "renamex_np", None)
        if function is None:
            raise MigrationError("this macOS runtime does not provide exclusive directory rename")
        function.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint]
        function.restype = ctypes.c_int
        result = function(source_bytes, destination_bytes, 0x00000004)
    elif os.name == "nt":
        os.rename(source, destination)
        return
    else:
        raise MigrationError("this platform does not provide a verified no-replace directory rename")

    if result != 0:
        error_number = ctypes.get_errno()
        if error_number == errno.EEXIST:
            raise FileExistsError(error_number, os.strerror(error_number), destination)
        raise OSError(error_number, os.strerror(error_number), destination)


def _pending_manifests(root: Path, manifests: list[Path]) -> list[tuple[Path, bytes]]:
    pending = []
    for manifest in manifests:
        original = manifest.read_bytes()
        transformed = transform_manifest(original, manifest.relative_to(root))
        if transformed != original:
            if manifest.stat(follow_symlinks=False).st_nlink > 1:
                raise MigrationError(
                    f"a legacy skill manifest has hard links and cannot be renamed safely: {manifest.relative_to(root)}"
                )
            pending.append((manifest, transformed))
    return pending


def _apply_manifest_updates(root: Path, pending: list[tuple[Path, bytes]]) -> None:
    for manifest, transformed in pending:
        _replace_manifest(root / manifest.relative_to(root), transformed)


def migrate(workspace: Path, apply: bool) -> tuple[int, bool]:
    root = workspace.resolve(strict=True)
    if not root.is_dir():
        raise MigrationError("workspace must be a directory")

    previous = root / PREVIOUS_DIRECTORY
    canonical = root / CANONICAL_DIRECTORY
    previous_parent = previous.parent
    canonical_parent = canonical.parent

    if previous_parent.is_symlink() or previous.is_symlink():
        raise MigrationError("the previous skill directory must not contain a symbolic link")
    if canonical_parent.is_symlink() or canonical.is_symlink():
        raise MigrationError("the canonical skill path must not contain a symbolic link")

    if previous.exists():
        if not previous.is_dir():
            raise MigrationError("the previous skill path is not a directory")
        if canonical.exists():
            raise MigrationError("the canonical skill directory already exists; neither directory was changed")
        source = previous
    elif canonical.exists():
        if not canonical.is_dir():
            raise MigrationError("the canonical skill path is not a directory")
        source = canonical
    else:
        return 0, False

    validate_tree(source)
    manifests = _manifest_paths(source)
    pending = _pending_manifests(source, manifests)
    needed = previous.exists() or bool(pending)
    if not needed:
        return 0, False
    if not apply:
        return len(pending), True

    if previous.exists():
        canonical_parent.mkdir(parents=True, exist_ok=True)
        try:
            _rename_directory_no_replace(previous, canonical)
        except FileExistsError as error:
            raise MigrationError(
                "the canonical skill directory appeared during migration; the previous directory was preserved"
            ) from error
        source = canonical
        manifests = _manifest_paths(source)
        pending = _pending_manifests(source, manifests)

    _apply_manifest_updates(source, pending)
    if previous.exists():
        raise MigrationError(
            "the previous skill directory reappeared during migration; both copies were preserved"
        )
    try:
        previous_parent.rmdir()
    except OSError:
        pass
    return len(pending), True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    parser.add_argument(
        "--apply",
        action="store_true",
        help="rename the directory and update verified top-level schema values",
    )
    args = parser.parse_args()
    try:
        count, needed = migrate(args.workspace, args.apply)
    except (OSError, MigrationError) as error:
        print(f"workspace skill migration failed: {error}", file=sys.stderr)
        return 1

    if not needed:
        print("No previous skill directory or legacy schema values were found.")
    elif args.apply:
        print(
            f"Renamed repository-local skill data and updated {count} legacy schema value(s)."
        )
    else:
        print(
            f"Would rename repository-local skill data and update {count} legacy schema value(s). "
            "Review the workspace, then rerun with --apply."
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
