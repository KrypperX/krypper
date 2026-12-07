"""Exercise the offline TUI on a Unix PTY. Does not test Windows ConPTY."""
import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import tempfile
import time


def wait_for(fd, marker, timeout=12):
    deadline = time.monotonic() + timeout
    seen = bytearray()
    while time.monotonic() < deadline:
        if not select.select([fd], [], [], max(0, deadline - time.monotonic()))[0]:
            break
        data = os.read(fd, 8192)
        if not data:
            break
        seen.extend(data)
        if marker in seen:
            return
        if len(seen) > 65536:
            raise RuntimeError("unexpected amount of terminal output")
    raise RuntimeError(f"missing terminal text {marker!r}; tail={bytes(seen[-240:])!r}")


def linux_usage(pid):
    stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    ticks = int(stat[11]) + int(stat[12])
    status = Path(f"/proc/{pid}/status").read_text().splitlines()
    rss_kib = int(next(line for line in status if line.startswith("VmRSS:")).split()[1])
    return ticks, rss_kib


def launch(binary, slave):
    return subprocess.Popen(
        [str(binary), "--take-terminal"],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        start_new_session=True,
        env={**os.environ, "TERM": "xterm-256color"},
    )


def smoke(binary, measure):
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    proc = None
    try:
        refused = subprocess.run(
            [str(binary)], stdin=slave, stdout=slave, stderr=subprocess.PIPE,
            start_new_session=True, timeout=5, check=False,
        )
        if (
            refused.returncode == 0
            or b"--take-terminal" not in refused.stderr
            or select.select([master], [], [], 0)[0]
            or termios.tcgetattr(slave) != before
        ):
            raise RuntimeError("missing ownership opt-in must not touch terminal mode or display")

        start = time.monotonic()
        proc = launch(binary, slave)
        wait_for(master, b"preview")
        if measure:
            startup_ms = (time.monotonic() - start) * 1000
            ticks_before, _ = linux_usage(proc.pid)
            time.sleep(2)
            ticks_after, rss = linux_usage(proc.pid)
            print(
                f"first draw: {startup_ms:.1f} ms; idle RSS: {rss} KiB; "
                f"idle CPU: {ticks_after - ticks_before} ticks over 2 s "
                f"at {os.sysconf('SC_CLK_TCK')} Hz; binary: {binary.stat().st_size} B"
            )
        os.write(master, b"draft\x1b[D\x1b[DZ")
        # Inserting before "ft" changes these three visible cells. A tail-only
        # edit would paint only "Z" and never produce this contiguous update.
        wait_for(master, b"Zft")
        os.write(master, b"\x0fsecondline")
        wait_for(master, b"lines)")
        # Up visits the first draft line. Inserting at its start repaints
        # the whole short line, distinguishing it from an edit on line two.
        os.write(master, b"\x1b[A\x1b[H!")
        wait_for(master, b"!draZ")
        os.write(master, b"\x1b[B\x1b[H?")
        wait_for(master, b"?secondline")
        os.write(master, b"\r")
        # The backend can move the cursor across spaces instead of writing them.
        wait_for(master, b"example")
        os.write(master, b"\x03")
        wait_for(master, b"cancelled")
        os.write(master, b"another fixture\r")
        wait_for(master, b"succeeded")
        os.write(master, b"\x1b")
        wait_for(master, b"\x1b[?1049l")
        if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != before:
            raise RuntimeError("TUI did not exit cleanly and restore the original terminal mode")
    except OSError as err:
        if err.errno == errno.EIO:
            raise RuntimeError("PTY closed before the expected fixture state") from err
        raise
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(slave)
        os.close(master)


def smoke_compact(binary):
    master, slave = pty.openpty()
    proc = None
    try:
        before = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
        proc = launch(binary, slave)
        wait_for(master, b"preview")
        os.write(master, b"compact cancel\r")
        wait_for(master, b"running")
        os.write(master, b"\x03")
        wait_for(master, b"cancelled")
        os.write(master, b"compact success\r")
        wait_for(master, b"succeeded")
        os.write(master, b"\x1b")
        wait_for(master, b"\x1b[?1049l")
        if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != before:
            raise RuntimeError("Compact TUI did not exit and restore the original terminal mode")
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(slave)
        os.close(master)
    print("Unix PTY 32x9: ready, running, cancelled, succeeded, Escape and terminal mode verified")


def smoke_event_capture(binary):
    master, slave = pty.openpty()
    proc = None
    try:
        original = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
        with tempfile.TemporaryDirectory() as directory:
            capture = Path(directory) / "events.jsonl"
            def args(fd):
                return [str(binary), "--take-terminal", "--view-events-fd", str(fd)]

            def reject(fd, diagnostic, *, inherit=True):
                rejected = subprocess.run(
                    args(fd), stdin=slave, stdout=slave, stderr=subprocess.PIPE,
                    pass_fds=(fd,) if inherit else (),
                    start_new_session=True, timeout=5, check=False,
                )
                if (
                    rejected.returncode == 0
                    or diagnostic not in rejected.stderr
                    or select.select([master], [], [], 0)[0]
                    or termios.tcgetattr(slave) != original
                ):
                    raise RuntimeError("invalid event capture must not take over the terminal")

            reject(0, b"capture descriptor >= 3", inherit=False)
            reject(slave, b"capture descriptor is not open", inherit=False)
            # Use the already-open terminal's character device descriptor; the
            # viewer must reject it without changing mode or reading a byte.
            reject(slave, b"event capture must be a regular file")
            read_end, write_end = os.pipe()
            try:
                reject(read_end, b"event capture must be a regular file")
            finally:
                os.close(read_end)
                os.close(write_end)
            capture.write_bytes(b"{incomplete")
            with capture.open("rb") as source:
                reject(source.fileno(), b"event record")
            with capture.open("rb+") as source:
                reject(source.fileno(), b"capture descriptor must be read-only")

            events = [
                dict(version=1, sequence=1, type="text_delta", item_id="reply", text="CAPTURED-REPLY"),
                dict(
                    version=1, sequence=2, type="task_outcome",
                    task_id="00000000-0000-4000-8000-000000000001",
                    turn_id="00000000-0000-4000-8000-000000000002",
                    outcome="succeeded",
                ),
            ]
            payload = "".join(json.dumps(event) + "\n" for event in events)
            capture.write_text(payload, encoding="utf-8")
            with capture.open("rb") as source:
                source.seek(1)
                fd = source.fileno()
                proc = subprocess.Popen(
                    args(fd), stdin=slave, stdout=slave, stderr=slave, pass_fds=(fd,),
                    start_new_session=True, env={**os.environ, "TERM": "xterm-256color"},
                )
                wait_for(master, b"CAPTURED-REPLY")
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if (
                    proc.wait(timeout=5) != 0
                    or termios.tcgetattr(slave) != original
                    or source.tell() != 1
                    or capture.read_text(encoding="utf-8") != payload
                ):
                    raise RuntimeError("capture viewer altered its input or did not restore the terminal")
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(slave)
        os.close(master)
    print("Unix PTY: read-only event capture and invalid-input terminal preservation verified")


def stall_output(slave):
    # Model a host that no longer reads the PTY. Fill the queue through a
    # separate descriptor without changing flow control or inherited flags.
    writer = os.open(os.ttyname(slave), os.O_WRONLY | os.O_NOCTTY | os.O_NONBLOCK)
    try:
        # The driver can move queued bytes after the first EAGAIN. Allow
        # enough single-byte writes to fill the space it frees, still bounded.
        for size, attempts in ((4096, 512), (1, 65536)):
            for _ in range(attempts):
                try:
                    os.write(writer, b"x" * size)
                except BlockingIOError:
                    break
            else:
                raise RuntimeError("could not fill the terminal output queue within the budget")
    finally:
        os.close(writer)


def smoke_signal(binary, signum, active=False, stall=False):
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    before_flags = fcntl.fcntl(slave, fcntl.F_GETFL)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    proc = None
    try:
        # Keep a non-orphaned group for signals with a job-control stop
        # disposition; otherwise an unhandled stop may be silently ignored.
        if signum in (signal.SIGTSTP, signal.SIGTTIN, signal.SIGTTOU):
            grouping = {"process_group": 0}
        else:
            grouping = {"start_new_session": True}
        proc = subprocess.Popen(
            [str(binary), "--take-terminal"],
            stdin=slave, stdout=slave, stderr=slave,
            env={**os.environ, "TERM": "xterm-256color"},
            **grouping,
        )
        wait_for(master, b"preview")
        if active:
            os.write(master, b"stream until shutdown\r")
            wait_for(master, b"example")
        if stall:
            stall_output(slave)
        proc.send_signal(signum)
        if not stall:
            wait_for(master, b"\x1b[?1049l")
        status = proc.wait(timeout=5)
        # A PTY driver may make room internally even without a master read.
        expected = {1, 128 + signum} if stall else {128 + signum}
        after = termios.tcgetattr(slave)
        if (
            sys.platform == "darwin"
            and after[3] == (before[3] | termios.PENDIN)
            and after[3] != before[3]
            and after[:3] == before[:3]
            and after[4:] == before[4:]
        ):
            # XNU sets transient PENDIN when ICANON is restored. FIONREAD
            # processes this pending-input state without changing TTY settings.
            pending = fcntl.ioctl(slave, termios.FIONREAD, struct.pack("i", 0))
            if struct.unpack("i", pending)[0] != 0:
                raise RuntimeError("unexpected input remained after terminal shutdown")
            after = termios.tcgetattr(slave)
        if status not in expected or after != before:
            raise RuntimeError(
                f"{signum.name} did not restore input (stall={stall}, exit={status}); "
                f"termios before={before!r}, after={after!r}"
            )
        if fcntl.fcntl(slave, fcntl.F_GETFL) != before_flags:
            raise RuntimeError("TUI changed the launcher's terminal descriptor flags")
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(slave)
        os.close(master)


def smoke_blocked_shutdown_signals(binary):
    master, slave = pty.openpty()
    try:
        before = termios.tcgetattr(slave)
        for signum in (
            signal.SIGHUP, signal.SIGINT, signal.SIGQUIT, signal.SIGTERM,
            signal.SIGTSTP, signal.SIGTTIN, signal.SIGTTOU,
        ):
            previous = signal.pthread_sigmask(signal.SIG_BLOCK, {signum})
            try:
                refused = subprocess.run(
                    [str(binary), "--take-terminal"], stdin=slave, stdout=slave,
                    stderr=subprocess.PIPE, start_new_session=True, timeout=5,
                    check=False,
                )
            finally:
                signal.pthread_sigmask(signal.SIG_SETMASK, previous)
            detail = f"launcher blocks required shutdown signal {int(signum)}".encode()
            if (
                refused.returncode != 1
                or detail not in refused.stderr
                or select.select([master], [], [], 0)[0]
                or termios.tcgetattr(slave) != before
            ):
                raise RuntimeError(f"did not refuse blocked {signum.name} before takeover")
    finally:
        os.close(slave)
        os.close(master)


def smoke_stalled_stderr(binary):
    read_fd, write_fd = os.pipe()
    try:
        os.set_blocking(write_fd, False)
        # Keep the reader open without draining it, and restore blocking mode
        # before launching the child so the original error path would hang.
        for size in (4096, 1):
            for _ in range(512):
                try:
                    os.write(write_fd, b"x" * size)
                except BlockingIOError:
                    break
            else:
                raise RuntimeError("could not fill the diagnostic pipe within the budget")
        os.set_blocking(write_fd, True)
        # Snapshot what the child actually inherits. Darwin can expose a
        # kernel bookkeeping flag set by the parent while prefilling the pipe.
        before = fcntl.fcntl(write_fd, fcntl.F_GETFL)
        if before & os.O_NONBLOCK:
            raise RuntimeError("the full diagnostic pipe must be blocking at launch")
        refused = subprocess.run(
            [str(binary)], stderr=write_fd, timeout=5, check=False,
        )
        after = fcntl.fcntl(write_fd, fcntl.F_GETFL)
        if refused.returncode != 1 or after != before:
            raise RuntimeError(
                f"unexpected diagnostic exit {refused.returncode}; "
                f"stderr flags before={before:#x}, after={after:#x}"
            )
    finally:
        os.close(write_fd)
        os.close(read_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--measure-linux", action="store_true", help="read local Linux /proc metrics")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    smoke(binary, args.measure_linux)
    smoke_compact(binary)
    smoke_event_capture(binary)
    smoke_blocked_shutdown_signals(binary)
    smoke_stalled_stderr(binary)
    smoke_signal(binary, signal.SIGTERM)
    smoke_signal(binary, signal.SIGTERM, active=True)
    smoke_signal(binary, signal.SIGTERM, stall=True)
    smoke_signal(binary, signal.SIGINT)
    smoke_signal(binary, signal.SIGHUP)
    for signum in (signal.SIGTSTP, signal.SIGTTIN, signal.SIGTTOU):
        smoke_signal(binary, signum, active=True)
    smoke_signal(binary, signal.SIGQUIT)


if __name__ == "__main__":
    main()
