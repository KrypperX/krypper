#!/usr/bin/env python3
"""Move repository-local skill manifests to the canonical Product identity."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import stat
import sys
import tempfile


PREVIOUS_DIRECTORY = Path(".krypper/skills")
CANONICAL_DIRECTORY = Path(".rejentt/skills")
PREVIOUS_SCHEMA = "krypper-skill/v1"
CANONICAL_SCHEMA = "rejentt-skill/v1"
SCHEMA_PROPERTY = re.compile(r'("schema"\s*:\s*)"krypper-skill/v1"')


class MigrationError(Exception):
    pass


class DuplicateJsonKey(ValueError):
    pass


def _object_without_duplicate_keys(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise DuplicateJsonKey(key)
        result[key] = value
    return result


def transform_manifest(contents: bytes, path: Path) -> bytes:
    try:
        value = json.loads(contents, object_pairs_hook=_object_without_duplicate_keys)
    except DuplicateJsonKey as error:
        if PREVIOUS_SCHEMA.encode("ascii") in contents:
            raise MigrationError(f"cannot safely update duplicate JSON fields in {path}") from error
        return contents
    except (UnicodeDecodeError, json.JSONDecodeError):
        return contents
    if not isinstance(value, dict) or value.get("schema") != PREVIOUS_SCHEMA:
        return contents

    text = contents.decode("utf-8")
    migrated, replacements = SCHEMA_PROPERTY.subn(
        lambda match: f'{match.group(1)}"{CANONICAL_SCHEMA}"', text, count=1
    )
    if replacements != 1:
        raise MigrationError(f"cannot safely update the schema field in {path}")
    return migrated.encode("utf-8")


def _entry_paths(root: Path) -> set[Path]:
    paths = {Path(".")}
    for current, directories, files in os.walk(root, followlinks=False):
        current_path = Path(current)
        for name in directories + files:
            paths.add((current_path / name).relative_to(root))
    return paths


def verify_copy(source: Path, target: Path) -> None:
    source_paths = _entry_paths(source)
    target_paths = _entry_paths(target)
    if source_paths != target_paths:
        raise MigrationError("the staged skill copy does not contain every source entry")

    for relative in source_paths:
        original = source if relative == Path(".") else source / relative
        copied = target if relative == Path(".") else target / relative
        original_stat = original.lstat()
        copied_stat = copied.lstat()
        if stat.S_ISLNK(original_stat.st_mode):
            if not stat.S_ISLNK(copied_stat.st_mode) or os.readlink(original) != os.readlink(copied):
                raise MigrationError(f"the staged skill copy changed a symbolic link: {relative}")
            continue
        if stat.S_IMODE(original_stat.st_mode) != stat.S_IMODE(copied_stat.st_mode):
            raise MigrationError(f"the staged skill copy changed permissions: {relative}")
        if stat.S_ISDIR(original_stat.st_mode):
            if not stat.S_ISDIR(copied_stat.st_mode):
                raise MigrationError(f"the staged skill copy changed an entry type: {relative}")
            continue
        if not stat.S_ISREG(original_stat.st_mode) or not stat.S_ISREG(copied_stat.st_mode):
            raise MigrationError(f"the skill directory contains an unsupported entry: {relative}")

        expected = original.read_bytes()
        if relative.parent == Path(".") and relative.suffix == ".json":
            expected = transform_manifest(expected, relative)
        if copied.read_bytes() != expected:
            raise MigrationError(f"the staged skill copy did not verify: {relative}")


def validate_tree(root: Path) -> None:
    for relative in _entry_paths(root):
        path = root if relative == Path(".") else root / relative
        mode = path.lstat().st_mode
        if not (stat.S_ISLNK(mode) or stat.S_ISDIR(mode) or stat.S_ISREG(mode)):
            raise MigrationError(f"the skill directory contains an unsupported entry: {relative}")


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
    if not previous.exists():
        return 0, False
    if not previous.is_dir():
        raise MigrationError("the previous skill path is not a directory")
    if canonical.exists():
        raise MigrationError("the canonical skill directory already exists; neither copy was changed")
    validate_tree(previous)

    manifests = sorted(path for path in previous.iterdir() if path.suffix == ".json")
    for manifest in manifests:
        if manifest.is_symlink() or (manifest.exists() and not manifest.is_file()):
            raise MigrationError(f"a discovered skill manifest is not a regular file: {manifest.name}")
        if manifest.is_file():
            transform_manifest(manifest.read_bytes(), manifest.name)

    if not apply:
        return len(manifests), True

    with tempfile.TemporaryDirectory(prefix=".rejentt-skill-migration-", dir=root) as temporary:
        staged = Path(temporary) / "skills"
        shutil.copytree(previous, staged, symlinks=True, copy_function=shutil.copy2)
        for manifest in manifests:
            if manifest.is_file() and not manifest.is_symlink():
                copied = staged / manifest.name
                original_stat = manifest.stat(follow_symlinks=False)
                copied.write_bytes(transform_manifest(manifest.read_bytes(), manifest.name))
                shutil.copystat(manifest, copied, follow_symlinks=False)
                os.utime(copied, ns=(original_stat.st_atime_ns, original_stat.st_mtime_ns))

        verify_copy(previous, staged)
        canonical_parent.mkdir(parents=True, exist_ok=True)
        try:
            os.rename(staged, canonical)
        except FileExistsError as error:
            raise MigrationError(
                "the canonical skill directory appeared during migration; neither source was removed"
            ) from error
        verify_copy(previous, canonical)
        shutil.rmtree(previous)
        try:
            previous_parent.rmdir()
        except OSError:
            pass
    return len(manifests), True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    parser.add_argument(
        "--apply",
        action="store_true",
        help="write the verified replacement; without this flag, show a dry run",
    )
    args = parser.parse_args()
    try:
        count, needed = migrate(args.workspace, args.apply)
    except (OSError, MigrationError) as error:
        print(f"workspace skill migration failed: {error}", file=sys.stderr)
        return 1

    if not needed:
        print("No previous repository-local skill directory was found.")
    elif args.apply:
        print(f"Migrated {count} repository-local skill manifest(s) to the canonical directory.")
    else:
        print(
            f"Would migrate {count} repository-local skill manifest(s). "
            "Review the workspace, then rerun with --apply."
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
