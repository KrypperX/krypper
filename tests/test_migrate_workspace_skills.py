import importlib.util
import json
from pathlib import Path
import stat
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "migrate-workspace-skills.py"
SPEC = importlib.util.spec_from_file_location("migrate_workspace_skills", SCRIPT)
MIGRATOR = importlib.util.module_from_spec(SPEC)
assert SPEC is not None and SPEC.loader is not None
SPEC.loader.exec_module(MIGRATOR)


class WorkspaceSkillMigrationTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.workspace = Path(self.temporary.name)
        self.previous = self.workspace / ".krypper" / "skills"
        self.canonical = self.workspace / ".rejentt" / "skills"
        self.previous.mkdir(parents=True)

    def manifest(self, *, instructions="Preserve the exact text."):
        return (
            "{\n"
            '  "schema": "krypper-skill/v1",\n'
            '  "name": "review",\n'
            '  "description": "Review code",\n'
            f'  "instructions": {json.dumps(instructions)}\n'
            "}\n"
        ).encode()

    def test_dry_run_does_not_change_or_move_previous_data(self):
        source = self.previous / "review.json"
        original = self.manifest()
        source.write_bytes(original)

        self.assertEqual(MIGRATOR.migrate(self.workspace, apply=False), (1, True))
        self.assertEqual(source.read_bytes(), original)
        self.assertFalse(self.canonical.exists())

    def test_apply_renames_all_data_and_replaces_only_the_schema_value(self):
        source = self.previous / "review.json"
        original = self.manifest(instructions="The text krypper-skill/v1 stays as authored.")
        source.write_bytes(original)
        (self.previous / "notes.txt").write_bytes(b"preserved auxiliary file")
        (self.previous / "nested").mkdir()
        nested_manifest = self.previous / "nested" / "other.json"
        nested_manifest.write_bytes(
            b'{"schema":"krypper-skill\\/v1","instructions":"krypper-skill/v1"}'
        )

        self.assertEqual(MIGRATOR.migrate(self.workspace, apply=True), (2, True))

        migrated = (self.canonical / "review.json").read_bytes()
        document = json.loads(migrated)
        self.assertEqual(document["schema"], "rejentt-skill/v1")
        self.assertEqual(document["instructions"], "The text krypper-skill/v1 stays as authored.")
        self.assertEqual((self.canonical / "notes.txt").read_bytes(), b"preserved auxiliary file")
        nested = json.loads((self.canonical / "nested" / "other.json").read_bytes())
        self.assertEqual(nested["schema"], "rejentt-skill/v1")
        self.assertEqual(nested["instructions"], "krypper-skill/v1")
        self.assertFalse(self.previous.exists())

    def test_nested_schema_properties_are_not_rewritten_as_top_level_manifests(self):
        source = self.previous / "metadata.json"
        source.write_bytes(b'{"metadata":{"schema":"krypper-skill/v1"}}')

        self.assertEqual(MIGRATOR.migrate(self.workspace, apply=True), (0, True))
        self.assertEqual(
            (self.canonical / "metadata.json").read_bytes(),
            b'{"metadata":{"schema":"krypper-skill/v1"}}',
        )

    def test_read_only_manifest_keeps_its_permissions_and_converts(self):
        source = self.previous / "review.json"
        source.write_bytes(self.manifest())
        source.chmod(0o444)

        MIGRATOR.migrate(self.workspace, apply=True)

        migrated = self.canonical / "review.json"
        self.assertEqual(json.loads(migrated.read_bytes())["schema"], "rejentt-skill/v1")
        self.assertEqual(stat.S_IMODE(migrated.stat().st_mode), 0o444)

    def test_empty_destination_created_during_rename_is_not_replaced(self):
        source = self.previous / "review.json"
        original = self.manifest()
        source.write_bytes(original)
        rename = MIGRATOR._rename_directory_no_replace

        def create_destination_then_rename(origin, destination):
            destination.mkdir(parents=True)
            return rename(origin, destination)

        with patch.object(
            MIGRATOR, "_rename_directory_no_replace", side_effect=create_destination_then_rename
        ):
            with self.assertRaises(MIGRATOR.MigrationError):
                MIGRATOR.migrate(self.workspace, apply=True)

        self.assertTrue(source.is_file())
        self.assertEqual(source.read_bytes(), original)
        self.assertTrue(self.canonical.is_dir())
        self.assertEqual(list(self.canonical.iterdir()), [])

    def test_retry_finishes_after_atomic_manifest_replacement_was_interrupted(self):
        source = self.previous / "review.json"
        original = self.manifest()
        source.write_bytes(original)

        with patch.object(MIGRATOR, "_replace_manifest", side_effect=OSError("simulated failure")):
            with self.assertRaises(OSError):
                MIGRATOR.migrate(self.workspace, apply=True)

        self.assertFalse(self.previous.exists())
        self.assertEqual((self.canonical / "review.json").read_bytes(), original)
        self.assertEqual(list(self.canonical.glob(".rejentt-manifest-*")), [])

        self.assertEqual(MIGRATOR.migrate(self.workspace, apply=True), (1, True))
        self.assertEqual(
            json.loads((self.canonical / "review.json").read_bytes())["schema"],
            "rejentt-skill/v1",
        )

    def test_canonical_collision_preserves_both_directories(self):
        source = self.previous / "review.json"
        source.write_bytes(self.manifest())
        self.canonical.mkdir(parents=True)
        destination = self.canonical / "existing.json"
        destination.write_bytes(b"existing canonical file")

        with self.assertRaises(MIGRATOR.MigrationError):
            MIGRATOR.migrate(self.workspace, apply=True)

        self.assertEqual(source.read_bytes(), self.manifest())
        self.assertEqual(destination.read_bytes(), b"existing canonical file")

    def test_invalid_json_is_preserved_while_the_directory_is_renamed(self):
        source = self.previous / "broken.json"
        source.write_bytes(b"{")

        MIGRATOR.migrate(self.workspace, apply=True)

        self.assertEqual((self.canonical / "broken.json").read_bytes(), b"{")
        self.assertFalse(self.previous.exists())

    def test_duplicate_schema_fields_are_refused_before_directory_rename(self):
        source = self.previous / "review.json"
        source.write_bytes(b'{"schema":"krypper-skill/v1","schema":"other"}')
        original = source.read_bytes()

        with self.assertRaises(MIGRATOR.MigrationError):
            MIGRATOR.migrate(self.workspace, apply=True)

        self.assertEqual(source.read_bytes(), original)
        self.assertFalse(self.canonical.exists())


if __name__ == "__main__":
    unittest.main()
