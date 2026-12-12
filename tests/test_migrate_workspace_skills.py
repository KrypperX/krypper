import importlib.util
import json
from pathlib import Path
import tempfile
import unittest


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
            '{\n'
            '  "schema": "krypper-skill/v1",\n'
            '  "name": "review",\n'
            '  "description": "Review code",\n'
            f'  "instructions": {json.dumps(instructions)}\n'
            '}\n'
        ).encode()

    def test_dry_run_does_not_change_or_remove_the_previous_data(self):
        source = self.previous / "review.json"
        original = self.manifest()
        source.write_bytes(original)

        self.assertEqual(MIGRATOR.migrate(self.workspace, apply=False), (1, True))
        self.assertEqual(source.read_bytes(), original)
        self.assertFalse(self.canonical.exists())

    def test_apply_copies_verifies_and_replaces_the_schema_name(self):
        source = self.previous / "review.json"
        original = self.manifest(instructions="The text krypper-skill/v1 stays as authored.")
        source.write_bytes(original)
        (self.previous / "notes.txt").write_bytes(b"preserved auxiliary file")

        self.assertEqual(MIGRATOR.migrate(self.workspace, apply=True), (1, True))

        migrated = (self.canonical / "review.json").read_bytes()
        document = json.loads(migrated)
        self.assertEqual(document["schema"], "rejentt-skill/v1")
        self.assertEqual(document["instructions"], "The text krypper-skill/v1 stays as authored.")
        self.assertEqual((self.canonical / "notes.txt").read_bytes(), b"preserved auxiliary file")
        self.assertFalse(self.previous.exists())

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

    def test_invalid_json_is_preserved_while_the_directory_is_moved(self):
        source = self.previous / "broken.json"
        source.write_bytes(b"{")

        MIGRATOR.migrate(self.workspace, apply=True)

        self.assertEqual((self.canonical / "broken.json").read_bytes(), b"{")
        self.assertFalse(self.previous.exists())

    def test_schema_update_refuses_unrepresentable_legacy_manifest_without_writing(self):
        source = self.previous / "review.json"
        source.write_bytes(b'{"schema":"krypper-skill/v1"}')
        source.write_text('{"schema":"krypper-skill/v1","schema":"other"}')
        original = source.read_bytes()

        with self.assertRaises(MIGRATOR.MigrationError):
            MIGRATOR.migrate(self.workspace, apply=True)

        self.assertEqual(source.read_bytes(), original)
        self.assertFalse(self.canonical.exists())


if __name__ == "__main__":
    unittest.main()
