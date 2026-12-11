import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import unittest
from contextlib import redirect_stdout
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = runpy.run_path(str(ROOT / "scripts" / "smoke-nvidia-nim-usage.py"))
MODEL = "nvidia/fixture-model"


def events():
    common = {"version": 1, "task_id": "sample-task", "turn_id": "sample-turn"}
    return [
        dict(common, sequence=1, type="turn_started"),
        dict(common, sequence=2, type="task_model_usage_final", provider="nvidia_nim",
             model=MODEL, decision=1, attempt=1, completion_tokens=0),
        {"version": 1, "sequence": 3, "type": "activity_position_updated",
         "task_id": common["task_id"], "lifecycle_position": 4, "activity_position": 1},
        dict(common, sequence=4, type="task_outcome", outcome="succeeded"),
    ]


def wire(rows):
    return "".join(json.dumps(row) + "\n" for row in rows).encode()


class NvidiaNimUsageSmokeTests(unittest.TestCase):
    def test_zero_is_distinct_from_missing(self):
        result = SCRIPT["verify_events"](wire(events()), MODEL)
        self.assertEqual(result["completion_tokens"], 0)
        self.assertIsNone(result["prompt_tokens"])
        self.assertIsNone(result["total_tokens"])

    def test_rejects_wrong_task_provider_model_decision_or_failed_outcome(self):
        for index, field, value in [
            (1, "task_id", "other-task"), (1, "provider", "groq"), (1, "model", "other"),
            (1, "attempt", True), (1, "decision", 2), (1, "completion_tokens", None),
            (1, "completion_tokens", -1), (1, "completion_tokens", True),
            (2, "task_id", "other"), (3, "outcome", "failed"), (3, "sequence", 5),
        ]:
            rows = events()
            rows[index][field] = value
            with self.subTest(field=field), self.assertRaises(ValueError):
                SCRIPT["verify_events"](wire(rows), MODEL)
        rows = events()
        del rows[1]["completion_tokens"]
        with self.assertRaises(ValueError):
            SCRIPT["verify_events"](wire(rows), MODEL)

    @mock.patch.dict(os.environ, {"NVIDIA_API_KEY": "synthetic-key",
                                  "OPENAI_API_KEY": "other-key"}, clear=True)
    def test_invocation_is_opt_in_and_never_discloses_raw_output(self):
        def run(args, **kwargs):
            self.assertEqual(args[args.index("--provider") + 1], "nvidia_nim")
            self.assertEqual(args[args.index("--max-actions") + 1], "1")
            self.assertEqual(args[args.index("--permission-mode") + 1], "ask")
            self.assertEqual(kwargs["stdin"], subprocess.DEVNULL)
            self.assertEqual(kwargs["stderr"], subprocess.DEVNULL)
            self.assertEqual(set(kwargs["env"]), {"NVIDIA_API_KEY", "HOME", "PATH"})
            self.assertEqual(list(kwargs["cwd"].iterdir()), [])
            rows = events()
            rows[1]["unused_private_text"] = "should-not-be-printed"
            kwargs["stdout"].write(wire(rows))
            return subprocess.CompletedProcess(args, 0)

        with mock.patch.object(subprocess, "run", side_effect=run) as mocked:
            with self.assertRaises(SystemExit) as denied, mock.patch("sys.stderr", io.StringIO()):
                SCRIPT["main"]([sys.executable, MODEL])
            self.assertEqual(denied.exception.code, 2)
            mocked.assert_not_called()
            output = io.StringIO()
            with redirect_stdout(output):
                self.assertEqual(SCRIPT["main"]([sys.executable, MODEL, "--live"]), 0)
            mocked.assert_called_once()
        report = json.loads(output.getvalue())
        self.assertEqual(report["smoke"], "passed")
        self.assertEqual(report["counts"]["completion_tokens"], 0)
        self.assertNotIn("should-not-be-printed", output.getvalue())
        self.assertNotIn("synthetic-key", output.getvalue())
