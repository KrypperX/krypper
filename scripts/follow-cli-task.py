"""Launch an explicit model-backed CLI task and follow it in a separate viewer."""

import argparse
import os
from pathlib import Path
import signal
import subprocess
import sys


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


def relay(source, sink):
    # No partial event is offered to a slow reader. Detach rather than buffer
    # and always keep draining the authoritative CLI process after detach.
    try:
        atomic_limit = min(16 * 1024, os.fpathconf(sink, "PC_PIPE_BUF"))
        while event := source.readline(atomic_limit + 1):
            if len(event) > atomic_limit or not event.endswith(b"\n"):
                break
            try:
                if os.write(sink, event) != len(event):
                    break
            except (BlockingIOError, BrokenPipeError):
                break
    finally:
        os.close(sink)
    while source.read(8192):
        pass


def run(args):
    fd, sink = os.pipe()
    producer = viewer = None
    try:
        os.set_blocking(fd, False)
        os.set_blocking(sink, False)
        viewer = subprocess.Popen(
            [args.tui, "--take-terminal", "--follow-events-fd", str(fd)], pass_fds=(fd,),
        )
        producer = subprocess.Popen(
            [args.cli, "task", "--json", "--task-start-event", "--task-history-events",
             "--task-outcome-events", "--permission-mode", "ask", "--provider", args.provider,
             "--model", args.model, "--workspace", args.workspace, "--max-actions",
             str(args.max_actions), "--goal", args.goal],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        os.close(fd)
        fd = None
        owned_sink, sink = sink, None
        with producer.stdout:
            relay(producer.stdout, owned_sink)
        status = producer.wait()
        viewer_status = viewer.wait()
        if status:
            print(f"Krypper CLI exited with status {status}; use the CLI directly for diagnostics.",
                  file=sys.stderr)
            return status if status > 0 else 128 - status
        if viewer_status not in {0, 130}:
            print("Krypper CLI completed, but the viewer did not exit normally.", file=sys.stderr)
            return 1
        return 0
    finally:
        for descriptor in (fd, sink):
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


def stop(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", type=executable, required=True)
    parser.add_argument("--tui", type=executable, required=True)
    parser.add_argument("--provider", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--goal", required=True)
    parser.add_argument("--max-actions", type=action_budget, default=4)
    args = parser.parse_args()
    if sys.platform not in {"linux", "darwin"} or not os.isatty(0) or not os.isatty(1):
        parser.error("run from a standalone Linux or macOS terminal")
    if not args.workspace.is_absolute() or not args.workspace.is_dir():
        parser.error("select an existing absolute workspace directory")
    if not args.provider or not args.model or not args.goal.strip():
        parser.error("provide an explicit provider, model, and nonempty goal")
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGHUP, stop)
    try:
        return run(args)
    except KeyboardInterrupt:
        return 130
    except OSError as error:
        print(f"Could not run the local viewer host: {error.strerror}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
