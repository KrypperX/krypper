"""Launch an explicit model-backed CLI task and follow it in a separate viewer."""

import argparse
import os
from pathlib import Path
import selectors
import signal
import subprocess
import sys
import time


def executable(value):
    path = Path(value)
    if not path.is_absolute() or not path.is_file() or not os.access(path, os.X_OK):
        raise argparse.ArgumentTypeError("supply a trusted absolute executable path")
    return path


def action_budget(value):
    count = int(value)
    if not 1 <= count <= 64:
        raise argparse.ArgumentTypeError("use an action budget from 1 to 64")
    return count


_POLL_SECONDS = 0.1
_READY_SECONDS = 5


class Shutdown:
    def __init__(self):
        self.signum = None

    def request(self, signum, _frame):
        # Signal delivery must not interrupt process assignment or cleanup.
        if self.signum is None:
            self.signum = signum

    def check(self):
        if self.signum is not None:
            raise SystemExit(128 + self.signum)


def relay(source, sink, shutdown):
    # Never offer a partial record to the viewer. Detach rather than buffer
    # a slow viewer and keep draining until the CLI exits or the host stops.
    pending = b""
    try:
        limit = min(16 * 1024, os.fpathconf(sink, "PC_PIPE_BUF"))
        with selectors.DefaultSelector() as ready:
            ready.register(source, selectors.EVENT_READ)
            while True:
                shutdown.check()
                if not ready.select(_POLL_SECONDS):
                    continue
                chunk = os.read(source.fileno(), limit)
                if not chunk:
                    return
                if sink is None:
                    continue
                records = (pending + chunk).split(b"\n")
                pending = records.pop()
                try:
                    for event in records:
                        event += b"\n"
                        if len(event) > limit or os.write(sink, event) != len(event):
                            raise BlockingIOError
                    if len(pending) >= limit:
                        raise BlockingIOError
                except (BlockingIOError, BrokenPipeError):
                    os.close(sink)
                    sink = None
                    pending = b""
    finally:
        if sink is not None:
            os.close(sink)


def wait_child(process, shutdown):
    while True:
        shutdown.check()
        try:
            return process.wait(timeout=_POLL_SECONDS)
        except subprocess.TimeoutExpired:
            pass


def await_viewer(fd, shutdown):
    deadline = time.monotonic() + _READY_SECONDS
    with selectors.DefaultSelector() as ready:
        ready.register(fd, selectors.EVENT_READ)
        while True:
            shutdown.check()
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            if ready.select(min(_POLL_SECONDS, remaining)):
                return os.read(fd, 1) == b"R"


def run(args, shutdown):
    shutdown.check()
    fd, sink = os.pipe()
    producer = viewer = None
    ready_read = ready_write = None
    try:
        os.set_blocking(fd, False)
        os.set_blocking(sink, False)
        ready_read, ready_write = os.pipe()
        os.set_blocking(ready_write, False)
        viewer = subprocess.Popen(
            [args.tui, "--take-terminal", "--follow-events-fd", str(fd),
             "--ready-fd", str(ready_write)],
            pass_fds=(fd, ready_write),
        )
        os.close(ready_write)
        ready_write = None
        if not await_viewer(ready_read, shutdown):
            shutdown.check()
            return 1, "Rejentt viewer did not become ready; no CLI task was started."
        os.close(ready_read)
        ready_read = None
        shutdown.check()
        command = [args.cli, "task", "--json", "--task-start-event", "--task-history-events",
                   "--task-outcome-events", "--permission-mode", "ask", "--provider", args.provider,
                   "--model", args.model, "--workspace", args.workspace, "--max-actions",
                   str(args.max_actions), "--goal", args.goal]
        if args.task_model_usage_events:
            # The CLI owns eligibility and provider validation.
            command.append("--task-model-usage-events")
        producer = subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        shutdown.check()
        os.close(fd)
        fd = None
        owned_sink, sink = sink, None
        with producer.stdout:
            relay(producer.stdout, owned_sink, shutdown)
        status = wait_child(producer, shutdown)
        viewer_status = wait_child(viewer, shutdown)
        shutdown.check()
        if status:
            advice = (
                "check task state before retrying; token report delivery may have failed."
                if args.task_model_usage_events
                else "use the CLI directly for diagnostics."
            )
            return status if status > 0 else 128 - status, f"Rejentt CLI exited with status {status}; {advice}"

        if viewer_status not in {0, 130}:
            return 1, "Rejentt CLI completed, but the viewer did not exit normally."
        return 0, None
    finally:
        for descriptor in (fd, sink, ready_read, ready_write):
            if descriptor is not None:
                os.close(descriptor)
        for process in (viewer, producer):
            if process is not None and process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def report_failure(message):
    # Runtime diagnostics are best effort after cleanup. An isolated writer
    # can be stopped on backpressure without modifying the caller's stderr.
    writer = (
        "import os, sys\n"
        "try:\n"
        "    os.write(2, (sys.argv[1] + '\\n').encode('utf-8', 'backslashreplace'))\n"
        "except OSError:\n"
        "    pass\n"
    )
    try:
        subprocess.run(
            [sys.executable, "-I", "-S", "-c", writer, message],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            timeout=0.5, check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=executable, required=True)
    parser.add_argument("--tui", type=executable, required=True)
    parser.add_argument("--provider", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--goal", required=True)
    parser.add_argument("--max-actions", type=action_budget, default=4)
    parser.add_argument("--task-model-usage-events", action="store_true",
                        help="show final token reports from an eligible built-in provider and model")
    args = parser.parse_args()
    if sys.platform not in {"linux", "darwin"} or not os.isatty(0) or not os.isatty(1):
        parser.error("run from a standalone Linux or macOS terminal")
    if not args.workspace.is_absolute() or not args.workspace.is_dir():
        parser.error("select an existing absolute workspace directory")
    if not args.provider or not args.model or not args.goal.strip():
        parser.error("provide an explicit provider, model, and nonempty goal")
    shutdown = Shutdown()
    for signum in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(signum, shutdown.request)
    try:
        status, message = run(args, shutdown)
    except OSError as error:
        status = 1
        message = f"Could not run the local viewer host: {error.strerror}"
    shutdown.check()
    if message is not None:
        report_failure(message)
    shutdown.check()
    return status


if __name__ == "__main__":
    sys.exit(main())
