#!/usr/bin/env python3
"""Run one explicitly authorized NVIDIA NIM CLI accounting smoke test."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

OUTPUT_LIMIT = 64 * 1024
COUNTS = ("prompt_tokens", "completion_tokens", "total_tokens")
DETAILS = ("cached_prompt_tokens", "reasoning_completion_tokens")


def verify_events(raw, model):
    """Return only validated counts; never include event payloads in errors."""
    events = [json.loads(line) for line in raw.splitlines()]
    if len(events) != 4 or not all(isinstance(event, dict) for event in events):
        raise ValueError
    for index, event in enumerate(events, 1):
        if type(event.get("version")) is not int or event["version"] != 1:
            raise ValueError
        if type(event.get("sequence")) is not int or event["sequence"] != index:
            raise ValueError
    if [event.get("type") for event in events] != [
        "turn_started", "task_model_usage_final", "activity_position_updated", "task_outcome",
    ]:
        raise ValueError
    start, usage, activity, end = events
    if activity.get("task_id") != start.get("task_id"):
        raise ValueError
    for field in ("task_id", "turn_id"):
        value = start.get(field)
        if not isinstance(value, str) or not value:
            raise ValueError
        if usage.get(field) != value or end.get(field) != value:
            raise ValueError
    if any(type(usage.get(field)) is not int or usage[field] != 1
           for field in ("decision", "attempt")):
        raise ValueError
    if (usage.get("provider"), usage.get("model"), end.get("outcome")) != (
        "nvidia_nim", model, "succeeded",
    ):
        raise ValueError
    counts = {field: usage[field] for field in COUNTS + DETAILS if field in usage}
    if not any(field in counts for field in COUNTS):
        raise ValueError
    if any(type(value) is not int or not 0 <= value <= (1 << 64) - 1
           for value in counts.values()):
        raise ValueError
    return {field: counts.get(field) for field in COUNTS + DETAILS}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="trusted, already built Rejentt binary")
    parser.add_argument("model", help="explicit model ID available on the test account")
    parser.add_argument("--live", action="store_true", help="allow one real provider decision")
    args = parser.parse_args(argv)
    if not args.live:
        parser.error("real provider access requires --live")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._/:@-]{0,255}", args.model):
        parser.error("invalid model ID")
    key = os.environ.get("NVIDIA_API_KEY")
    if not key:
        parser.error("NVIDIA_API_KEY must be available in the approved test environment")
    try:
        binary = args.binary.resolve(strict=True)
        with tempfile.TemporaryDirectory(prefix="rejentt-nim-smoke-") as tmp:
            workspace = Path(tmp, "workspace")
            home = Path(tmp, "home")
            workspace.mkdir()
            home.mkdir()
            # Supply only the one explicitly selected credential and isolated paths.
            env = {"NVIDIA_API_KEY": key, "HOME": str(home), "PATH": os.defpath}
            with tempfile.TemporaryFile(dir=tmp) as output:
                result = subprocess.run(
                    [str(binary), "task", "--no-config", "--permission-mode", "ask",
                     "--provider", "nvidia_nim", "--model", args.model,
                     "--workspace", str(workspace), "--max-actions", "1",
                     "--goal", "Do not read or modify files. Call complete_task with smoke-ok.",
                     "--json", "--task-start-event", "--task-outcome-events",
                     "--task-model-usage-events"],
                    env=env, cwd=workspace, stdin=subprocess.DEVNULL,
                    stdout=output, stderr=subprocess.DEVNULL, timeout=90, check=False,
                )
                if result.returncode != 0:
                    print("smoke=task_failed")
                    return 1
                output.seek(0)
                raw = output.read(OUTPUT_LIMIT + 1)
            if len(raw) > OUTPUT_LIMIT:
                raise ValueError
            counts = verify_events(raw, args.model)
    except subprocess.TimeoutExpired:
        print("smoke=timeout")
        return 1
    except OSError:
        print("smoke=local_error")
        return 1
    except (ValueError, RecursionError):
        print("smoke=usage_unverified")
        return 1
    print(json.dumps({"smoke": "passed", "outcome": "succeeded", "counts": counts}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
