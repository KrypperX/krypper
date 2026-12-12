"""Exercise the scripted TUI preview on a Unix PTY. Does not test Windows ConPTY."""
import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import signal
import struct
import subprocess
import sys
import termios
import threading
import tempfile
import time

from tui_loopback_fixture import OllamaFixture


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
            return bytes(seen)
        if len(seen) > 65536:
            raise RuntimeError("unexpected amount of terminal output")
    raise RuntimeError(f"missing terminal text {marker!r}; tail={bytes(seen[-240:])!r}")


def assert_viewer_never_toggled_paste(master, slave, output, label):
    # Once the viewer has exited and termios is checked, queue a marker behind
    # its last write. The parent still holds the slave open, so EOF won't arrive.
    end = b"<end-of-viewer-pty-output>"
    if os.write(slave, end) != len(end):
        raise RuntimeError("could not mark the end of viewer output")
    output += wait_for(master, end, timeout=5)
    if b"\x1b[?2004h" in output or b"\x1b[?2004l" in output:
        raise RuntimeError(f"{label} viewer changed bracketed-paste mode")


def linux_usage(pid):
    stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    ticks = int(stat[11]) + int(stat[12])
    status = Path(f"/proc/{pid}/status").read_text().splitlines()
    rss_kib = int(next(line for line in status if line.startswith("VmRSS:")).split()[1])
    return ticks, rss_kib


def report_linux_measurement(label, binary, pid, startup_ms):
    ticks_before, _ = linux_usage(pid)
    sample_start = time.monotonic()
    time.sleep(2)
    ticks_after, rss = linux_usage(pid)
    sample_seconds = time.monotonic() - sample_start
    print(
        f"{label}: first draw: {startup_ms:.1f} ms; idle RSS: {rss} KiB; "
        f"idle CPU: {ticks_after - ticks_before} ticks over {sample_seconds:.3f} s "
        f"at {os.sysconf('SC_CLK_TCK')} Hz; binary: {binary.stat().st_size} B"
    )


def measure_idle_live_view(binary):
    master, slave = pty.openpty()
    read_fd, write_fd = os.pipe()
    proc = None
    try:
        original = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        os.set_blocking(read_fd, False)
        start = time.monotonic()
        proc = subprocess.Popen(
            [str(binary), "--take-terminal", "--follow-events-fd", str(read_fd)],
            stdin=slave, stdout=slave, stderr=slave, pass_fds=(read_fd,),
            start_new_session=True, env={**os.environ, "TERM": "xterm-256color"},
        )
        # Keep the write end open and empty: EOF would stop the live reader.
        StatusRow(80, rows=(3,)).wait_for(master, b" Waiting for task activity", row=3)
        report_linux_measurement(
            "Live view, open idle pipe", binary, proc.pid, (time.monotonic() - start) * 1000,
        )
        os.write(master, b"\x1b")
        wait_for(master, b"\x1b[?1049l")
        if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
            raise RuntimeError("idle live measurement did not restore the terminal")
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        for fd in (master, slave, read_fd, write_fd):
            os.close(fd)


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
        opening = wait_for(master, b"preview")
        if b"\x1b[?2004h" not in opening:
            raise RuntimeError("interactive preview did not enable bracketed paste")
        top = StatusRow(80, rows=(1, 2))
        top.feed(opening)
        if top.rows[1].strip() or top.rows[2].rstrip() != b" Krypper preview":
            raise RuntimeError("wide preview did not leave its top and left margin")
        print("Unix PTY 80x24: wide preview starts inside the top and left edge")
        if measure:
            report_linux_measurement(
                "Scripted preview", binary, proc.pid, (time.monotonic() - start) * 1000,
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
        wait_for(master, b"scripted")
        os.write(master, b"\x03")
        wait_for(master, b"cancelled")
        os.write(master, b"another fixture\r")
        wait_for(master, b"succeeded")
        # Type a Thai base and tone mark as separate key input. One Left
        # and Backspace must remove the whole cluster without touching L/R.
        os.write(master, "Lก".encode("utf-8"))
        wait_for(master, "ก".encode("utf-8"))
        os.write(master, "้R".encode("utf-8"))
        wait_for(master, "ก้".encode("utf-8"))
        # Insert a prefix to shift all three draft cells and force a repaint.
        # Wait before sending Enter so the transcript cannot satisfy the test.
        os.write(master, b"\x1b[D\x7fX\x1b[H!")
        wait_for(master, b"!LXR")
        os.write(master, b"\r")
        wait_for(master, b"succeeded")
        print("Unix PTY: Thai draft grapheme edit keeps adjacent characters")
        # Real PTY input: a newline in bracketed paste edits the draft;
        # it does not submit an invocation or get treated as a key.
        os.write(master, b"\x1b[200~first\r\nsecond\x1b[201~")
        screen = StatusRow(80, rows=(20, 21, 22))
        screen.wait_for(master, b" succeeded | draft (2 lines)", row=20, cursor=(22, 10))
        if b"first" not in screen.rows[21] or b"second" not in screen.rows[22]:
            raise RuntimeError("bracketed paste did not preserve both draft lines")
        os.write(master, b"\x1b")
        closing = wait_for(master, b"\x1b[?1049l")
        if b"\x1b[?2004l" not in closing:
            raise RuntimeError("interactive preview did not disable bracketed paste")
        if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != before:
            raise RuntimeError("TUI did not exit cleanly and restore the original terminal mode")
        print("Unix PTY: interactive bracketed paste edits the draft and is disabled at exit")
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
        screen = StatusRow(32, rows=range(1, 9))
        # On a 9-row terminal the composer is on row 8 before typing,
        # during a run and after the transcript grows above it.
        screen.wait_for(master, b"Krypper preview", row=1, cursor=(8, 3))
        os.write(master, b"compact cancel\r")
        screen.wait_for(master, b"running", row=7, cursor=(8, 3))
        if screen.rows[1].rstrip() != b"You: compact cancel":
            raise RuntimeError("a short prompt did not start at the top")
        os.write(master, b"\x03")
        screen.wait_for(master, b"cancelled", row=7, cursor=(8, 3))

        os.write(master, b"OLDEST " + b"alpha " * 26 + b"newest\r")
        screen.wait_for(master, b"succeeded", row=7, cursor=(8, 3))
        if any(b"OLDEST" in screen.rows[row] for row in range(1, 7)):
            raise RuntimeError("oldest transcript rows still show at the tail after overflow")
        if any(b"compact cancel" in screen.rows[row] for row in range(1, 7)):
            raise RuntimeError("the previous preview exchange is still visible at the tail")
        tail_top = bytes(screen.rows[1]).rstrip()
        # The compact palette is usable without dedicated Page Up/Down keys.
        # One page may show the same repeated words at the top, and the
        # status/caret can match a stale frame. Wait for distinct transcript
        # content after two pages, then require the actual tail to return.
        os.write(master, b"/help\rpage u\r/help\rpage u\r")
        screen.wait_for(master, b"You: compact cancel", row=1, cursor=(8, 3))
        os.write(master, b"/help\rpage d\r/help\rpage d\r")
        screen.wait_for(master, tail_top, row=1, cursor=(8, 3))
        # Two pages reach the earlier exchange, not just the current prompt.
        os.write(master, b"\x1b[5~\x1b[5~")
        screen.wait_for(master, b"You: compact cancel", row=1, cursor=(8, 3))
        # At this height a multiline draft follows the active line without
        # moving the composer or the pinned conversation above it.
        os.write(master, b"first\x0fsecond")
        screen.wait_for(master, b"succeeded | draft (2 lines)", row=7, cursor=(8, 9))
        if b"second" not in screen.rows[8] or b"first" in screen.rows[8]:
            raise RuntimeError("the active second line is not visible in the compact composer")
        os.write(master, b"\x1b[A")
        screen.wait_for(master, b"succeeded | draft (2 lines)", row=7, cursor=(8, 8))
        if b"first" not in screen.rows[8] or b"second" in screen.rows[8]:
            raise RuntimeError("moving up did not reveal the first compact draft line")
        if screen.rows[1].rstrip() != b"You: compact cancel":
            raise RuntimeError("editing the compact draft moved the pinned transcript")
        os.write(master, b"\x1b[1;5F")
        screen.wait_for(master, tail_top, row=1, cursor=(8, 8))
        os.write(master, b"\x1b[1;5H")
        screen.wait_for(master, b"You: compact cancel", row=1, cursor=(8, 8))
        if b"first" not in screen.rows[8] or b"second" in screen.rows[8]:
            raise RuntimeError("jumping the transcript changed the active draft")
        # The other draft line is not painted at 32x9. Visit it explicitly
        # so an edit that dropped its text cannot pass the shortcut test.
        os.write(master, b"\x1b[B")
        screen.wait_for(master, b"succeeded | draft (2 lines)", row=7, cursor=(8, 9))
        if b"second" not in screen.rows[8] or b"first" in screen.rows[8]:
            raise RuntimeError("jumping the transcript changed the hidden draft line")
        if screen.rows[1].rstrip() != b"You: compact cancel":
            raise RuntimeError("revealing the hidden draft line moved the transcript")
        print("Unix PTY: Ctrl+Home and Ctrl+End navigate preview history without editing")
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
    print("Unix PTY: Page Up recovers the previous preview exchange")
    print("Unix PTY 32x9: ready, running, cancelled, succeeded, Escape and terminal mode verified")
    print("Unix PTY 32x9: preview composer stays on row 8 while the transcript scrolls above")
    print("Unix PTY 32x9: editing a multiline draft keeps the composer and pinned transcript in place")


def smoke_short_preview_resize(binary):
    master, slave = pty.openpty()
    proc = None

    def resize(height):
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", height, 32, 0, 0))
        if proc is not None:
            # This detached child has no foreground group for TIOCSWINSZ.
            proc.send_signal(signal.SIGWINCH)

    try:
        original = termios.tcgetattr(slave)
        resize(1)
        proc = launch(binary, slave)
        screen = StatusRow(32, rows=(1, 2), track_prompt_marker=True)
        # The draft begins at column 3; check the actual terminal cursor too.
        screen.wait_for(master, b">", row=1, cursor=(1, 3))
        os.write(master, b"tin")
        screen.wait_for(master, b"> tin", row=1, cursor=(1, 6))

        resize(2)
        screen.wait_for(master, b"> tin", row=2, cursor=(2, 6))
        os.write(master, b"y")
        screen.wait_for(master, b"> tiny", row=2, cursor=(2, 7))

        resize(1)
        screen.wait_for(master, b"> tiny", row=1, cursor=(1, 7))
        os.write(master, b"\x1b")
        wait_for(master, b"\x1b[?1049l")
        if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
            raise RuntimeError("short preview did not restore the terminal")
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(slave)
        os.close(master)
    print("Unix PTY: preview draft and caret survive one-to-two-row resize and back")


def smoke_event_capture(binary):
    master, slave = pty.openpty()
    proc = None
    try:
        original = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        with tempfile.TemporaryDirectory() as directory:
            capture = Path(directory) / "events.jsonl"
            def args(fd, *, recover=False):
                command = [str(binary), "--take-terminal", "--view-events-fd", str(fd)]
                if recover:
                    command.append("--recover-incomplete-tail")
                return command

            def reject(fd, diagnostic, *, inherit=True, recover=False):
                rejected = subprocess.run(
                    args(fd, recover=recover), stdin=slave, stdout=slave, stderr=subprocess.PIPE,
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

            recovered_reply = dict(version=1, sequence=1, type="text_delta",
                                   item_id="reply", text="RECOVERED-REPLY")
            damaged = (json.dumps(recovered_reply) + "\n").encode() + b'{"type":"task_model_usage_final"'
            capture.write_bytes(damaged)
            with capture.open("rb") as source:
                source.seek(1)
                fd = source.fileno()
                reject(fd, b"event record")
                for width, status_row, expected_status, visible_reply in (
                    (80, 3, b"Incomplete capture: no outcome recorded", b"RECOVERED-REPLY"),
                    (9, 2, b"!", b"RECOVERED"),
                ):
                    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
                    proc = subprocess.Popen(
                        args(fd, recover=True), stdin=slave, stdout=slave, stderr=slave,
                        pass_fds=(fd,), start_new_session=True, env={**os.environ, "TERM": "xterm-256color"},
                    )
                    output = wait_for(master, visible_reply)
                    screen = StatusRow(width, rows=(status_row, status_row + 1))
                    screen.feed(output)
                    if (
                        screen.rows[status_row].strip() != expected_status
                        or screen.rows[status_row + 1].strip() != visible_reply
                    ):
                        raise RuntimeError("recovery did not mark the visible reply as incomplete")
                    os.write(master, b"\x1b")
                    output += wait_for(master, b"\x1b[?1049l")
                    if (
                        proc.wait(timeout=5) != 0
                        or termios.tcgetattr(slave) != original
                        or source.tell() != 1
                        or capture.read_bytes() != damaged
                    ):
                        raise RuntimeError("recovery changed its input or did not restore the terminal")
                    assert_viewer_never_toggled_paste(master, slave, output, "recovered recorded")
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            print("Unix PTY: recovery shows the validated reply and marks the recording incomplete")

            events = [
                dict(version=1, sequence=1, type="text_delta", item_id="reply",
                     text="CAPTURED-REPLY\n   ~~~~text\n  CODE-LINE\n```\n ~~~~~\nAFTER-CODE"),
                dict(
                    version=1, sequence=2, type="task_model_usage_final",
                    task_id="00000000-0000-4000-8000-000000000001",
                    turn_id="00000000-0000-4000-8000-000000000002",
                    decision=1, attempt=1, provider="groq", model="private-fixture-model",
                    prompt_tokens=345, completion_tokens=123, total_tokens=468,
                ),
                dict(
                    version=1, sequence=3, type="task_model_usage_final",
                    task_id="00000000-0000-4000-8000-000000000001",
                    turn_id="00000000-0000-4000-8000-000000000002",
                    decision=2, attempt=1, provider="groq", model="private-fixture-model",
                    completion_tokens=0, total_tokens=12,
                ),
                dict(
                    version=1, sequence=4, type="task_outcome",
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
                # Collect through the final cursor move in the initial frame.
                output = wait_for(master, b"\x1b[23;79H")
                screen = StatusRow(80, rows=(1, 2, 3, 4, 5, 6, 7, 8, 9, 24))
                screen.feed(output)
                if (
                    screen.rows[1].strip() or screen.rows[24].strip()
                    or screen.rows[2].rstrip() != b" Captured events (read-only)"
                    or screen.rows[3].rstrip() != (
                        b" Recorded outcome: succeeded | Last token report: out 0 total 12"
                    )
                    or screen.rows[4].rstrip() != b" CAPTURED-REPLY"
                    or screen.rows[5].rstrip() != b"    ~~~~text"
                    or screen.rows[6].rstrip() != b"   CODE-LINE"
                    or screen.rows[7].rstrip() != b" ```"
                    or screen.rows[8].rstrip() != b"  ~~~~~"
                    or screen.rows[9].rstrip() != b" AFTER-CODE"
                ):
                    raise RuntimeError("wide recorded viewer lost its inset, outcome, token report or reply")
                if b"private-fixture-model" in output:
                    raise RuntimeError("recorded token report exposed model identity")
                print("Unix PTY 80x24: recorded viewer shows inset, outcome and reply")
                print("Unix PTY: latest recorded token report preserves zero and omits unknown counts")
                print("Unix PTY: recorded viewer keeps tilde and inner backtick fences literal")
                os.write(master, b"\x1b")
                output += wait_for(master, b"\x1b[?1049l")
                if (
                    proc.wait(timeout=5) != 0
                    or termios.tcgetattr(slave) != original
                    or source.tell() != 1
                    or capture.read_text(encoding="utf-8") != payload
                ):
                    raise RuntimeError("capture viewer altered its input or did not restore the terminal")
                assert_viewer_never_toggled_paste(master, slave, output, "recorded")

            # A short recorded capture cannot distinguish initial top from tail.
            # On a fresh compact screen, cover both ends of a multi-page capture.
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
            def capture_row(n):
                return f"CAPTURE-ROW-{n:02d}" + (" ccccccccccccccccc" if n < 7 else "")

            events[0]["text"] = "\n".join(capture_row(n) for n in range(1, 17))
            payload = "".join(json.dumps(event) + "\n" for event in events)
            capture.write_text(payload, encoding="utf-8")
            with capture.open("rb") as source:
                source.seek(1)
                fd = source.fileno()
                proc = subprocess.Popen(
                    args(fd), stdin=slave, stdout=slave, stderr=slave, pass_fds=(fd,),
                    start_new_session=True, env={**os.environ, "TERM": "xterm-256color"},
                )
                screen = StatusRow(32, rows=(2, 3, 4, 8, 9))
                screen.wait_for(master, capture_row(1).encode(), row=3)
                screen.wait_for(master, b"End: latest d:hide Esc/^C", row=9)
                screen.wait_for(master, b"Recorded outcome: succeeded")
                os.write(master, b"\x1b[B")
                screen.wait_for(master, capture_row(2).encode(), row=3)
                screen.wait_for(master, b"CAPTURE-ROW-07", row=8)
                os.write(master, b"\x1b[A")
                screen.wait_for(master, capture_row(1).encode(), row=3)
                screen.wait_for(master, capture_row(6).encode(), row=8)
                print("Unix PTY: recorded viewer scrolls one row with Up and Down")
                os.write(master, b"\x1b[F")
                screen.wait_for(master, b"CAPTURE-ROW-11", row=3)
                screen.wait_for(master, b"CAPTURE-ROW-16", row=8)
                screen.wait_for(master, b"Up/Down PgUp/Dn d:hide Esc/^C", row=9)
                screen.wait_for(master, b"Recorded outcome: succeeded")
                os.write(master, b"\x1b[H")
                screen.wait_for(master, capture_row(1).encode(), row=3)
                screen.wait_for(master, capture_row(6).encode(), row=8)
                screen.wait_for(master, b"Recorded outcome: succeeded")

                # Start reading a middle page before resizing. The detached
                # viewer needs an explicit SIGWINCH, as in the live resize test.
                os.write(master, b"\x1b[6~")
                screen.wait_for(master, b"CAPTURE-ROW-07", row=3)
                screen.wait_for(master, b"CAPTURE-ROW-12", row=8)
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 4, 32, 0, 0))
                proc.send_signal(signal.SIGWINCH)
                screen.wait_for(master, b"Recorded outcome: succeeded", row=2, cursor=(4, 32))
                screen.wait_for(master, b"CAPTURE-ROW-07", row=3)
                screen.wait_for(master, b"End: latest d:hide Esc/^C", row=4)

                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
                proc.send_signal(signal.SIGWINCH)
                screen.wait_for(master, b"Recorded outcome: succeeded", row=2, cursor=(9, 32))
                screen.wait_for(master, b"CAPTURE-ROW-07", row=3)
                screen.wait_for(master, b"CAPTURE-ROW-12", row=8)

                # The six earlier lines each wrap at 24 columns. A raw
                # wrapped-row index would jump backwards to the fourth line.
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 24, 0, 0))
                proc.send_signal(signal.SIGWINCH)
                narrow = StatusRow(24, rows=(2, 3, 8))
                narrow.wait_for(master, b"Succeeded", row=2, cursor=(9, 24))
                narrow.wait_for(master, b"CAPTURE-ROW-07", row=3)
                narrow.wait_for(master, b"CAPTURE-ROW-12", row=8)
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
                proc.send_signal(signal.SIGWINCH)
                wide_again = StatusRow(32, rows=(2, 3, 8))
                wide_again.wait_for(master, b"Recorded outcome: succeeded", row=2, cursor=(9, 32))
                wide_again.wait_for(master, b"CAPTURE-ROW-07", row=3)
                wide_again.wait_for(master, b"CAPTURE-ROW-12", row=8)
                print("Unix PTY: recorded viewer keeps its reading line across width reflow")
                os.write(master, b"\x03")
                wait_for(master, b"\x1b[?1049l")
                if (
                    proc.wait(timeout=5) != 130
                    or termios.tcgetattr(slave) != original
                    or source.tell() != 1
                    or capture.read_text(encoding="utf-8") != payload
                ):
                    raise RuntimeError("paging the recorded viewer changed its input or terminal")
                print("Unix PTY 32x9: recorded viewer starts at the top and End/Home review both ends")
                print("Unix PTY: recorded viewer keeps its middle page and outcome through height resize")
                print("Unix PTY: Ctrl+C exits the recorded viewer without changing terminal or capture")
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(slave)
        os.close(master)
    print("Unix PTY: read-only event capture and invalid-input terminal preservation verified")
    print("Unix PTY: recorded viewer leaves bracketed-paste mode untouched")


class StatusRow:
    """Read selected rows, including cursor-positioned patches."""

    escape = re.compile(rb"\x1b\[([0-?]*)([ -/]*)([@-~])")

    def __init__(self, width, rows=(2, 3), *, track_prompt_marker=False, track_foreground=False):
        self.track_prompt_marker = track_prompt_marker
        self.rows = {row: bytearray(b" " * width) for row in rows}
        self.foreground_rows = {row: [None] * width for row in self.rows} if track_foreground else {}
        self.foreground = None
        self.row, self.column = 1, 1
        self.pending = b""
        self.recent = b""

    def feed(self, data):
        if b"SYNTHETIC_ONLY" in self.recent + data:
            raise RuntimeError("raw task data was displayed")
        self.recent = (self.recent + data)[-16:]
        data = self.pending + data
        self.pending = b""
        index = 0
        while index < len(data):
            byte = data[index]
            if byte == 27:
                match = self.escape.match(data, index)
                if not match:
                    # A terminal read may end in the middle of a CSI.
                    self.pending = data[index:]
                    if len(self.pending) > 64:
                        raise RuntimeError("unexpected terminal control in ASCII fixture")
                    return
                params, _, final = match.groups()
                if final in (b"H", b"f"):
                    values = params.split(b";")
                    self.row = int(values[0] or b"1")
                    self.column = int(values[1] or b"1") if len(values) > 1 else 1
                elif (final == b"J" and params == b"2") or (final == b"h" and params == b"?1049"):
                    for cells in self.rows.values():
                        cells[:] = b" " * len(cells)
                    for colors in self.foreground_rows.values():
                        colors[:] = [None] * len(colors)
                elif final == b"m" and self.foreground_rows:
                    # Only the SGR commands emitted for this fixture's
                    # Ratatui/Crossterm indexed colors and resets.
                    if params in (b"", b"0", b"39", b"39;49"):
                        self.foreground = None
                    elif params.startswith(b"38;5;"):
                        self.foreground = int(params.split(b";", 3)[2])
                index = match.end()
                continue
            if self.track_prompt_marker and byte == 0xe2:
                marker = b"\xe2\x80\xba"  # one terminal cell, shown here as ASCII ">"
                tail = data[index:index + len(marker)]
                if marker.startswith(tail) and len(tail) < len(marker):
                    self.pending = tail
                    return
                if tail == marker:
                    byte = ord(">")
                    index += len(marker) - 1
            if byte == 13:
                self.column = 1
            elif byte == 10:
                self.row += 1
            elif 32 <= byte <= 126:
                cells = self.rows.get(self.row)
                if cells is not None and 1 <= self.column <= len(cells):
                    cells[self.column - 1] = byte
                    if self.row in self.foreground_rows:
                        self.foreground_rows[self.row][self.column - 1] = self.foreground
                self.column += 1
            index += 1

    def wait_for(self, fd, expected, timeout=8, row=2, cursor=None, first_cell_colors=None):
        deadline = time.monotonic() + timeout
        cells = self.rows[row]
        while cells.rstrip() != expected or (
            cursor is not None and (self.row, self.column) != cursor
        ) or (
            first_cell_colors is not None
            and self.foreground_rows[row][:len(first_cell_colors)] != first_cell_colors
        ):
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([fd], [], [], left)[0]:
                colors = ""
                if first_cell_colors is not None:
                    actual = self.foreground_rows[row][:len(first_cell_colors)]
                    colors = f"; expected foreground {first_cell_colors}, saw {actual}"
                raise RuntimeError(f"wanted row {row}: {expected!r}, saw {cells!r}{colors}")
            data = os.read(fd, 4096)
            if not data:
                raise RuntimeError("terminal closed before expected status")
            self.feed(data)



def smoke_diff_reply_styles(binary):
    """Check actual PTY foreground and literal diff markers in both viewers."""
    task = "00000000-0000-4000-8000-000000000001"

    def record(sequence, kind, **event):
        return (json.dumps(dict(version=1, sequence=sequence, type=kind, **event)) + "\n").encode()

    def reply(sequence, text):
        return record(sequence, "text_delta", item_id="diff-example", text=text)

    body = reply(1, "~~~diff\n@@ -1 +1 @@\n-old\n+new\n~~~")
    outcome = record(2, "task_outcome", task_id=task, turn_id=task, outcome="failed")
    env = {**os.environ, "TERM": "xterm-256color"}
    env.pop("NO_COLOR", None)

    for mode in ("recorded", "live"):
        master, slave = pty.openpty()
        proc = None
        try:
            original = termios.tcgetattr(slave)
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
            with tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "capture.jsonl"
                path.write_bytes(body + outcome)
                with path.open("rb") as capture:
                    read_fd, writer = os.pipe()
                    try:
                        os.set_blocking(read_fd, False)
                        fd = capture.fileno() if mode == "recorded" else read_fd
                        flag = "--view-events-fd" if mode == "recorded" else "--follow-events-fd"
                        proc = subprocess.Popen(
                            [str(binary), "--take-terminal", flag, str(fd)],
                            stdin=slave, stdout=slave, stderr=slave, pass_fds=(fd,),
                            start_new_session=True, env=env,
                        )
                        screen = StatusRow(32, rows=(2, 4, 5, 6, 9), track_foreground=True)
                        if mode == "live":
                            screen.wait_for(master, b"Waiting for task activity")
                            os.write(writer, body)
                            screen.wait_for(master, b"-old", row=5, first_cell_colors=[None] * 4)
                            screen.wait_for(master, b"+new", row=6, first_cell_colors=[None] * 4)
                            os.write(writer, outcome)
                        status = b"Recorded outcome: failed" if mode == "recorded" else b"Outcome: failed"
                        screen.wait_for(master, status, first_cell_colors=[None] * len(status))
                        screen.wait_for(master, b"-old", row=5, first_cell_colors=[1] * 4)
                        screen.wait_for(master, b"+new", row=6, first_cell_colors=[2] * 4)
                        screen.wait_for(master, b"Up/Down PgUp/Dn d:hide Esc/^C", row=9)
                        os.write(master, b"d")
                        screen.wait_for(master, b"[Diff hidden]", row=4)
                        screen.wait_for(master, b"Up/Down PgUp/Dn d:show Esc/^C", row=9)
                        screen.wait_for(master, b"~~~", row=5)
                        screen.wait_for(master, b"", row=6)
                        screen.wait_for(master, status)
                        os.write(master, b"d")
                        screen.wait_for(master, b"Up/Down PgUp/Dn d:hide Esc/^C", row=9)
                        screen.wait_for(master, b"-old", row=5, first_cell_colors=[1] * 4)
                        screen.wait_for(master, b"+new", row=6, first_cell_colors=[2] * 4)
                        os.write(master, b"\x1b")
                        wait_for(master, b"\x1b[?1049l")
                        if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                            raise RuntimeError(f"{mode} diff viewer did not restore the terminal")
                    finally:
                        os.close(read_fd)
                        os.close(writer)
        finally:
            if proc is not None and proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(slave)
            os.close(master)
    print("Unix PTY: recorded and settled live diff lines retain markers and distinct foreground")


def smoke_live_final_token_report(binary, *, compact=False):
    """Drive the existing nonblocking-viewer pipe without a provider connection."""
    task, first, second = [
        f"00000000-0000-4000-8000-{index:012d}" for index in (1, 2, 3)
    ]
    master, slave = pty.openpty()
    read_fd, writer = os.pipe()
    proc = None
    sequence = 0
    width, status_row = (32, 2) if compact else (80, 3)
    inset = b"" if compact else b" "

    def expect(screen, status, full=b"", short=b""):
        screen.wait_for(master, inset + status + (short if compact else full), row=status_row)

    def send(event_type, turn, **fields):
        nonlocal sequence
        sequence += 1
        event = dict(version=1, sequence=sequence, type=event_type, task_id=task,
                     turn_id=turn, **fields)
        os.write(writer, (json.dumps(event) + "\n").encode())

    def usage(turn, decision, **counts):
        send("task_model_usage_final", turn, decision=decision, attempt=1,
             provider="groq", model="SYNTHETIC_ONLY", **counts)

    try:
        original = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
        os.set_blocking(read_fd, False)
        proc = subprocess.Popen(
            [str(binary), "--take-terminal", "--follow-events-fd", str(read_fd)],
            stdin=slave, stdout=slave, stderr=slave, pass_fds=(read_fd,),
            start_new_session=True, env={**os.environ, "TERM": "xterm-256color"},
        )
        screen = StatusRow(width, rows=(status_row,))
        expect(screen, b"Waiting for task activity")
        send("turn_started", first)
        expect(screen, b"Task running")
        usage(first, 1, prompt_tokens=18, completion_tokens=4, total_tokens=22)
        expect(screen, b"Running" if compact else b"Task running", b" | Last token report: in 18 out 4 total 22", b" | Last I:18 O:4 T:22")
        usage(first, 2, completion_tokens=0)
        expect(screen, b"Task running", b" | Last token report: out 0", b" | Last O:0")
        # Model a wholly unsent start for the second turn. Activity is
        # visible immediately, but cannot carry or authorize usage.
        send("task_activity_recorded", second, activity_position=1, kind="file_read")
        expect(screen, b"Activity: file read")
        usage(first, 3, completion_tokens=99)
        send("turn_started", second)
        usage(second, 1, total_tokens=14)
        expect(screen, b"Activity: file read", b" | Last token report: total 14", b" | Last T:14")
        send("task_outcome", second, outcome="failed")
        expect(screen, b"Outcome: failed", b" | Last token report: total 14", b" | Last T:14")
        os.write(master, b"\x1b")
        wait_for(master, b"\x1b[?1049l")
        if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
            raise RuntimeError("live token report viewer did not restore the terminal")
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        for fd in (master, slave, read_fd, writer):
            os.close(fd)
    if compact:
        print("Unix PTY 32 columns: exact live token reports fit beside the shorter task status")
        return
    print("Unix PTY: live final token reports follow the observed turn and preserve separate outcome")
    print("Unix PTY: new activity without a start clears the prior live token report")


def check_fragmented_status_row():
    screen = StatusRow(32)
    screen.feed(b"\x1b[2;1HActivity received")
    screen.feed(b"\x1b[2;1HOu\x1b[2;4Hcome:\x1b[2;10Hsu\x1b[2;")
    screen.feed(b"13Hceeded")
    if screen.rows[2].rstrip() != b"Outcome: succeeded":
        raise RuntimeError("fixture failed to reconstruct a fragmented outcome repaint")

def relay_fixture_events(source, sink, result, outcomes=None):
    """Host owns CLI stdout. Viewer receives a best-effort separate pipe."""
    outcome = None
    viewer_lost = False
    try:
        with source:
            while line := source.readline(16 * 1024 + 1):
                if len(line) > 16 * 1024 or not line.endswith(b"\n"):
                    raise RuntimeError("unexpected test event frame size")
                event = json.loads(line)
                if event.get("type") == "task_outcome":
                    if outcome is not None:
                        raise RuntimeError("fixture emitted two outcomes")
                    outcome = event.get("outcome")
                    if outcomes is not None:
                        outcomes.append(event)
                if sink is not None:
                    try:
                        forwarded = os.write(sink, line)
                    except (BrokenPipeError, BlockingIOError):
                        forwarded = 0
                    if forwarded != len(line):
                        os.close(sink)
                        sink = None
                        viewer_lost = True
            result.append((outcome, viewer_lost))
    except Exception as error:
        result.append(error)
    finally:
        if sink is not None:
            os.close(sink)


def smoke_live_events(binary, cli):
    master, slave = pty.openpty()
    original = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))

    def viewer(fd, stderr=slave):
        return subprocess.Popen(
            [str(binary), "--take-terminal", "--follow-events-fd", str(fd)],
            stdin=slave, stdout=slave, stderr=stderr, pass_fds=(fd,),
            start_new_session=True, env={**os.environ, "TERM": "xterm-256color"},
        )

    def reap(proc):
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)

    capture = producer = None
    try:
        fd, writer = os.pipe()
        try:
            refused = subprocess.run(
                [str(binary), "--take-terminal", "--follow-events-fd", str(fd)],
                stdin=slave, stdout=slave, stderr=subprocess.PIPE, pass_fds=(fd,),
                start_new_session=True, timeout=5, check=False,
            )
            if (
                refused.returncode == 0 or b"nonblocking read end" not in refused.stderr
                or termios.tcgetattr(slave) != original or select.select([master], [], [], 0)[0]
            ):
                raise RuntimeError("blocking pipe must be refused before terminal takeover")
            os.set_blocking(fd, False)
            capture = viewer(fd)
            output = wait_for(master, b"read-only")
            # Split inside the first UTF-8 scalar of a Thai grapheme, not just
            # between JSON tokens. The reader must retain the incomplete frame.
            grapheme = "ก้"
            marker = grapheme.encode("utf-8")
            frame = (
                json.dumps(
                    dict(version=1, sequence=1, type="text_delta", item_id="reply",
                         text=f"LIVE-REPLY {grapheme} 日"),
                    ensure_ascii=False,
                ) + "\n"
            ).encode("utf-8")
            split = frame.index(marker) + 1
            os.write(writer, frame[:split])
            time.sleep(0.1)
            if capture.poll() is not None:
                raise RuntimeError("split UTF-8 bytes stopped the live viewer")
            os.write(writer, frame[split:])
            output += wait_for(master, marker)

            # Also split at complete JSONL record boundaries. Wait for each
            # prefix to be rendered before sending the rest of the same item.
            clusters = [("ກ", "້"), ("👩", "\u200d💻"), ("ن", "ُ"), ("ש", "ָ")]
            for sequence, (prefix, suffix) in enumerate(clusters, 1):
                item_id = f"split-item-{sequence}"
                for index, text in enumerate((prefix, suffix)):
                    event = dict(
                        version=1, sequence=sequence * 2 + index,
                        type="text_delta", item_id=item_id, text=text,
                    )
                    os.write(writer, (json.dumps(event, ensure_ascii=False) + "\n").encode())
                    expected = prefix if index == 0 else prefix + suffix
                    output += wait_for(master, expected.encode("utf-8"))
            print("Unix PTY: live reply assembles graphemes across separate text records")
            # PTY bytes verify character preservation, not physical bidi layout.
            print("Unix PTY: live Arabic and Hebrew combining marks survive split records")
            os.write(writer, b'{"version":')
            time.sleep(0.1)
            os.write(master, b"\x1b")
            output += wait_for(master, b"\x1b[?1049l")
            if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                raise RuntimeError("partial frame prevented safe Escape")
            assert_viewer_never_toggled_paste(master, slave, output, "live")
            print("Unix PTY: live viewer leaves bracketed-paste mode untouched")
        finally:
            reap(capture)
            os.close(fd)
            os.close(writer)

        fd, writer = os.pipe()
        try:
            os.set_blocking(fd, False)
            capture = viewer(fd)
            screen = StatusRow(32, rows=(2, 3, 4, 5, 6))
            screen.wait_for(master, b"Waiting for task activity")
            for sequence, fragment, expected, row in (
                (1, "   ~~~txt\n  CODE-LINE", b"  CODE-LINE", 4),
                (2, "\n ~~", b" ~~", 5),
                (3, "~\n", b" ~~~", 5),
            ):
                delta = dict(version=1, sequence=sequence, type="text_delta",
                             item_id="fence-reply", text=fragment)
                os.write(writer, (json.dumps(delta) + "\n").encode())
                screen.wait_for(master, expected, row=row)
            activity = dict(
                version=1, sequence=4, type="task_activity_recorded",
                task_id="00000000-0000-4000-8000-000000000001",
                turn_id="00000000-0000-4000-8000-000000000002",
                activity_position=1, kind="file_read",
            )
            os.write(writer, (json.dumps(activity) + "\n").encode())
            screen.wait_for(master, b"Activity: file read", cursor=(9, 32))
            screen.wait_for(master, b"[File read]", row=6)
            screen.wait_for(master, b"   ~~~txt", row=3)
            screen.wait_for(master, b"  CODE-LINE", row=4)
            os.write(master, b"\x1b")
            wait_for(master, b"\x1b[?1049l")
            if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                raise RuntimeError("live fence view prevented terminal restoration")
            print("Unix PTY: split live code fence and separate activity keep their literal rows")
        finally:
            reap(capture)
            os.close(fd)
            os.close(writer)

        for omit_text in (False, True):
            fd, writer = os.pipe()
            try:
                os.set_blocking(fd, False)
                capture = viewer(fd, stderr=subprocess.PIPE)
                screen = StatusRow(32)
                screen.feed(wait_for(master, b"read-only"))
                if omit_text:
                    large = dict(version=1, sequence=1, type="text_delta", item_id="reply",
                                 text="a" * 4097)
                    os.write(writer, (json.dumps(large) + "\n").encode())
                    screen.wait_for(master, b"[More text omitted]", row=3)
                    sentinel = b"test_only_omitted_control"
                    invalid = dict(large, sequence=2, text=sentinel.decode() + "\a")
                    record = (json.dumps(invalid) + "\n").encode()
                    expected_error = b"unsafe or oversized event capture text"
                else:
                    os.write(writer, frame)
                    wait_for(master, b"LIVE-REPLY")
                    sentinel = b"test_only_unsupported_record"
                    record = b'{"version":1,"sequence":2,"type":"' + sentinel + b'"}\n'
                    expected_error = b"invalid event record"
                os.write(writer, record)
                terminal = wait_for(master, b"\x1b[?1049l")
                _, diagnostic = capture.communicate(timeout=5)
                # Check any bytes the child wrote after terminal restoration, too.
                while select.select([master], [], [], 0)[0]:
                    terminal += os.read(master, 4096)
                    if len(terminal) > 65536:
                        raise RuntimeError("unexpected output after live view failure")
                if (
                    capture.returncode != 1
                    or expected_error not in diagnostic
                    or sentinel in terminal
                    or sentinel in diagnostic
                    or termios.tcgetattr(slave) != original
                ):
                    raise RuntimeError("invalid live event did not fail safely after terminal takeover")
            finally:
                reap(capture)
                os.close(fd)
                os.close(writer)

        fd, writer = os.pipe()
        try:
            os.set_blocking(fd, False)
            capture = viewer(fd)
            screen = StatusRow(32)
            screen.feed(wait_for(master, b"read-only"))
            task_id = "00000000-0000-4000-8000-000000000001"
            for sequence, previous, current, expected in (
                (1, "pending", "running", b"Task running"),
                (2, "running", "succeeded", b"Awaiting task outcome"),
            ):
                transition = {"type": "task", "from": previous, "to": current}
                event = dict(
                    version=1, sequence=sequence, type="task_lifecycle_changed",
                    task_id=task_id, history_position=sequence, transition=transition,
                )
                os.write(writer, (json.dumps(event) + "\n").encode())
                screen.wait_for(master, expected)
            os.close(writer)
            writer = None
            screen.wait_for(master, b"Stream ended; outcome unknown")
            os.write(master, b"\x1b")
            wait_for(master, b"\x1b[?1049l")
            if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                raise RuntimeError("stream EOF without outcome did not stay unknown")
        finally:
            reap(capture)
            os.close(fd)
            if writer is not None:
                os.close(writer)

        fd, writer = os.pipe()
        try:
            os.set_blocking(fd, False)
            capture = viewer(fd)
            screen = StatusRow(32, rows=(2, 3, 7, 8, 9))
            screen.feed(wait_for(master, b"read-only"))
            reply = dict(
                version=1, sequence=1, type="text_delta", item_id="fixture",
                text="\n".join(f"Reply {i:02d}" for i in range(1, 9)),
            )
            os.write(writer, (json.dumps(reply) + "\n").encode())
            screen.wait_for(master, b"Reply 03", row=3)
            screen.wait_for(master, b"Reply 08", row=8)
            os.write(master, b"\x1b[5~")
            screen.wait_for(master, b"Reply 01", row=3)
            screen.wait_for(master, b"Reply 06", row=8)
            screen.wait_for(master, b"End: latest d:hide Esc/^C", row=9)

            # The separate status row acknowledges receipt while the timeline
            # remains pinned to the same earlier rows.
            activity = dict(
                version=1, sequence=2, type="task_activity_recorded",
                task_id="00000000-0000-4000-8000-000000000001",
                turn_id="00000000-0000-4000-8000-000000000002",
                activity_position=1, kind="file_read",
            )
            os.write(writer, (json.dumps(activity) + "\n").encode())
            # Wait for the render's final cursor move too, so a fragmented
            # terminal write cannot hide a later viewport update in this frame.
            screen.wait_for(master, b"Activity: file read", cursor=(9, 32))
            if screen.rows[3].rstrip() != b"Reply 01" or screen.rows[8].rstrip() != b"Reply 06":
                raise RuntimeError("new activity moved the pinned live timeline")
            os.write(master, b"\x1b[6~")
            screen.wait_for(master, b"Reply 04", row=3)
            screen.wait_for(master, b"[File read]", row=8)
            os.write(master, b"\x1b[H")
            screen.wait_for(master, b"Reply 01", row=3)
            screen.wait_for(master, b"Reply 06", row=8)
            screen.wait_for(master, b"End: latest d:hide Esc/^C", row=9)
            os.write(master, b"\x1b[F")
            screen.wait_for(master, b"Reply 04", row=3)
            screen.wait_for(master, b"[File read]", row=8)
            screen.wait_for(master, b"Up/Down PgUp/Dn d:hide Esc/^C", row=9)

            tail = dict(reply, sequence=3, item_id="next", text="New reply")
            os.write(writer, (json.dumps(tail) + "\n").encode())
            screen.wait_for(master, b"Reply 05", row=3)
            screen.wait_for(master, b"New reply", row=8)
            print("Unix PTY: Home jumps to the start and End follows new live events")
            print("Unix PTY: pinned live scrolling shows End: latest and clears it at the tail")
            os.write(master, b"\x1b[A")
            screen.wait_for(master, b"Reply 04", row=3)
            screen.wait_for(master, b"[File read]", row=8)
            created = dict(activity, sequence=4, activity_position=4, kind="file_created",
                           tool_call_id="SYNTHETIC_ONLY")
            os.write(writer, (json.dumps(created) + "\n").encode())
            screen.wait_for(master, b"Activity received", cursor=(9, 32))
            if screen.rows[3].rstrip() != b"Reply 04" or screen.rows[8].rstrip() != b"[File read]":
                raise RuntimeError("new activity moved the live timeline after Up")
            os.write(master, b"\x1b[B")
            screen.wait_for(master, b"Reply 05", row=3)
            screen.wait_for(master, b"New reply", row=8)
            os.write(master, b"\x1b[B")
            screen.wait_for(master, b"Reply 06", row=3)
            screen.wait_for(master, b"[File created]", row=8)
            replaced = dict(created, sequence=5, activity_position=5, kind="text_replaced")
            os.write(writer, (json.dumps(replaced) + "\n").encode())
            screen.wait_for(master, b"Reply 07", row=3)
            screen.wait_for(master, b"[Text replaced]", row=8)
            screen.wait_for(master, b"Activity received")
            print("Unix PTY: Up pins the live timeline and Down resumes following at the tail")
            # Feed a typed process record through the real terminal path;
            # the raw bytes must not become a row before the neutral label.
            output = dict(
                version=1, sequence=6, type="process_output_delta", item_id="fixture-process",
                run_id="00000000-0000-4000-8000-000000000003", output_sequence=1,
                task_id=activity["task_id"], turn_id=activity["turn_id"], stream="stdout",
                bytes=list(b"SYNTHETIC_ONLY"),
            )
            finished = dict(activity, sequence=7, activity_position=6, kind="process_finished")
            os.write(writer, (json.dumps(output) + "\n" + json.dumps(finished) + "\n").encode())
            screen.wait_for(master, b"[Process finished]", row=8, cursor=(9, 32))
            screen.wait_for(master, b"[Text replaced]", row=7)
            large = dict(reply, sequence=8, item_id="oversized-reply", text="a" * 4097)
            os.write(writer, (json.dumps(large) + "\n").encode())
            screen.wait_for(master, b"[More text omitted]", row=8)
            os.write(master, b"\x1b[H")
            screen.wait_for(master, b"Reply 01", row=3, cursor=(9, 32))
            warning = dict(activity, sequence=9, activity_position=7, kind="action_failed",
                           tool_call_id="SYNTHETIC_ONLY")
            os.write(writer, (json.dumps(warning) + "\n").encode())
            screen.wait_for(master, b"Activity: action failed", row=2, cursor=(9, 32))
            if screen.rows[3].rstrip() != b"Reply 01" or screen.rows[8].rstrip() != b"Reply 06":
                raise RuntimeError("warning status moved the pinned live timeline")
            os.write(master, b"\x1b[F")
            screen.wait_for(master, b"[Action failed]", row=8)
            outcome = dict(
                version=1, sequence=10, type="task_outcome", outcome="succeeded",
                task_id=activity["task_id"], turn_id=activity["turn_id"],
            )
            os.write(writer, (json.dumps(outcome) + "\n").encode())
            screen.wait_for(master, b"Outcome: succeeded", row=2)
            screen.wait_for(master, b"[More text omitted]", row=7)
            print("Unix PTY: action warning remains visible while reading older rows")
            os.write(master, b"\x1b")
            wait_for(master, b"\x1b[?1049l")
            if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                raise RuntimeError("paging the live timeline prevented terminal restoration")
        finally:
            reap(capture)
            os.close(fd)
            os.close(writer)

        fd, writer = os.pipe()
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 2, 32, 0, 0))
            os.set_blocking(fd, False)
            capture = viewer(fd)
            screen = StatusRow(32, rows=(1, 2, 3, 4))
            screen.wait_for(master, b"Waiting for task activity", row=1)
            reply = dict(version=1, sequence=1, type="text_delta", item_id="reply",
                         text="Two-row reply")
            result = dict(
                version=1, sequence=2, type="task_outcome", outcome="failed",
                task_id="00000000-0000-4000-8000-000000000001",
                turn_id="00000000-0000-4000-8000-000000000002",
            )
            os.write(writer, (json.dumps(reply) + "\n" + json.dumps(result) + "\n").encode())
            screen.wait_for(master, b"Outcome: failed", row=1, cursor=(2, 32))
            screen.wait_for(master, b"Two-row reply", row=2)

            # A detached fixture has no foreground process group to receive
            # the PTY's size-change notification. Deliver that signal to it.
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 4, 32, 0, 0))
            capture.send_signal(signal.SIGWINCH)
            screen.wait_for(master, b"Live events (read-only)", row=1, cursor=(4, 32))
            screen.wait_for(master, b"Outcome: failed", row=2)
            screen.wait_for(master, b"Two-row reply", row=3)
            screen.wait_for(master, b"Up/Down PgUp/Dn d:hide Esc/^C", row=4)

            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 2, 32, 0, 0))
            capture.send_signal(signal.SIGWINCH)
            screen.wait_for(master, b"Outcome: failed", row=1, cursor=(2, 32))
            screen.wait_for(master, b"Two-row reply", row=2)
            os.write(master, b"\x1b")
            wait_for(master, b"\x1b[?1049l")
            if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                raise RuntimeError("two-row live view prevented terminal restoration")
        finally:
            reap(capture)
            os.close(fd)
            os.close(writer)
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))

        fd, writer = os.pipe()
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 1, 12, 0, 0))
            os.set_blocking(fd, False)
            capture = viewer(fd)
            screen = StatusRow(12, rows=(1,))
            screen.wait_for(master, b"Waiting", row=1)
            identity = dict(
                task_id="00000000-0000-4000-8000-000000000001",
                turn_id="00000000-0000-4000-8000-000000000002",
            )
            activity = dict(
                version=1, sequence=1, type="task_activity_recorded",
                activity_position=1, kind="offline_cargo_test_finished", **identity,
            )
            os.write(writer, (json.dumps(activity) + "\n").encode())
            screen.wait_for(master, b"Test ended", row=1)
            warning = dict(activity, sequence=2, activity_position=2, kind="action_failed")
            os.write(writer, (json.dumps(warning) + "\n").encode())
            screen.wait_for(master, b"Action error", row=1)
            budget = dict(activity, sequence=3, activity_position=3, kind="budget_exhausted")
            os.write(writer, (json.dumps(budget) + "\n").encode())
            screen.wait_for(master, b"Budget limit", row=1)
            outcome = dict(version=1, sequence=4, type="task_outcome", outcome="failed", **identity)
            os.write(writer, (json.dumps(outcome) + "\n").encode())
            screen.wait_for(master, b"Failed", row=1)
            os.write(master, b"\x1b")
            wait_for(master, b"\x1b[?1049l")
            if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                raise RuntimeError("the compact warning view did not restore the terminal")
            print("Unix PTY: 12-column warnings differ from the final outcome")
            print("Unix PTY: Cargo test completion stays distinct from the failed invocation")
        finally:
            reap(capture)
            os.close(fd)
            os.close(writer)
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))

        # The terminal is only an observer; the CLI owns the real read and
        # sends the outcome for either the completion or provider failure.
        for second_reply, outcome, cli_status, marker in (
            (
                ("complete_task", {"result": "fixture completed"}),
                b"Outcome: succeeded", 0,
                "Unix PTY: real CLI loopback model read and outcome reached the live viewer",
            ),
            (
                None, b"Outcome: failed", 1,
                "Unix PTY: loopback provider failure reached the live viewer without raw diagnostics",
            ),
        ):
            replies = [("read_file", {"path": "SYNTHETIC_ONLY-local.txt"}), second_reply]
            with tempfile.TemporaryDirectory() as directory, OllamaFixture(replies) as model:
                root = Path(directory)
                workspace = root / "workspace"
                workspace.mkdir()
                sample = workspace / "SYNTHETIC_ONLY-local.txt"
                sample.write_text("SYNTHETIC_ONLY-content", encoding="utf-8")
                config = root / "krypper"
                config.mkdir(mode=0o700)
                profile = config / "provider-profiles.json"
                with os.fdopen(os.open(profile, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
                    json.dump({"version": 1, "profiles": [{
                        "id": "tui-fixture", "label": "Local fixture", "enabled": True,
                        "protocol": "ollama-chat", "endpoint": model.endpoint,
                    }]}, f)
                fd, writer = os.pipe()
                try:
                    os.set_blocking(fd, False)
                    capture = viewer(fd)
                    screen = StatusRow(32, rows=range(2, 9))
                    screen.feed(wait_for(master, b"read-only"))
                    producer = subprocess.Popen(
                        [str(cli), "task", "--no-config", "--provider", "tui-fixture",
                         "--model", "fixture-model", "--json", "--task-start-event",
                         "--task-outcome-events",
                         "--task-history-events", "--max-actions", "2", "--goal", "fixture read"],
                        stdin=subprocess.DEVNULL, stdout=writer, stderr=subprocess.DEVNULL,
                        cwd=workspace,
                        env={"HOME": directory, "XDG_CONFIG_HOME": directory, "PATH": os.defpath},
                    )
                finally:
                    os.close(fd)
                    os.close(writer)
                try:
                    # No response has been sent yet; the state must come
                    # from the CLI's initial running event, not its outcome.
                    screen.wait_for(master, b"Task running")
                    print("Unix PTY: CLI start event reached the live viewer before local provider reply")
                    model.step(1)
                    if producer.poll() is not None:
                        raise RuntimeError("provider task finished without the completion reply")
                    model.step(2)
                    screen.wait_for(master, b"[File read]", row=3)
                    screen.wait_for(master, outcome)
                    if second_reply is None:
                        screen.wait_for(master, b"[Action failed]", row=4)
                    if (
                        producer.wait(timeout=5) != cli_status
                        or list(workspace.iterdir()) != [sample]
                        or sample.read_text(encoding="utf-8") != "SYNTHETIC_ONLY-content"
                    ):
                        raise RuntimeError("local model fixture did not preserve the read-only boundary")
                    os.write(master, b"\x1b")
                    wait_for(master, b"\x1b[?1049l")
                    if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                        raise RuntimeError("local model viewer did not restore the terminal")
                    print(marker)
                finally:
                    reap(capture)
                    reap(producer)

        for detach_key, viewer_exit in ((None, 0), (b"\x1b", 0), (b"\x03", 130)):
            detach_early = detach_key is not None
            rows = 9 if detach_early else 11
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, 32, 0, 0))
            with tempfile.TemporaryDirectory() as directory:
                Path(directory, "sample.txt").write_text("SYNTHETIC_ONLY", encoding="utf-8")
                if not detach_early:
                    listing = Path(directory, "SYNTHETIC_ONLY-existing")
                    listing.mkdir()
                    (listing / "SYNTHETIC_ONLY-entry").touch()
                producer = subprocess.Popen(
                    [str(cli), "task", "--no-config", "--json", "--task-outcome-events",
                     "--task-history-events", "--max-actions", "4" if detach_early else "10",
                     "--goal", "live event smoke"],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                    cwd=directory, env={"HOME": directory, "PATH": os.defpath},
                )
                fd, writer = os.pipe()
                try:
                    os.set_blocking(fd, False)
                    os.set_blocking(writer, False)
                    capture = viewer(fd)
                except OSError:
                    os.close(writer)
                    raise
                finally:
                    os.close(fd)
                result = []
                relay = threading.Thread(
                    target=relay_fixture_events, args=(producer.stdout, writer, result),
                    daemon=True,
                )
                relay.start()
                try:
                    screen = StatusRow(32, rows=range(2, rows))
                    screen.feed(wait_for(master, b"read-only"))
                    producer.stdin.write(b"read sample.txt\ncontinue\n")
                    producer.stdin.flush()
                    screen.wait_for(master, b"Activity: file read")
                    screen.wait_for(master, b"[File read]", row=3)
                    if producer.poll() is not None:
                        raise RuntimeError("activity was not displayed before the real CLI finished")
                    if detach_key is not None:
                        os.write(master, detach_key)
                        wait_for(master, b"\x1b[?1049l")
                        if capture.wait(timeout=5) != viewer_exit or termios.tcgetattr(slave) != original:
                            raise RuntimeError("live view failed to restore terminal on early exit")
                        if producer.poll() is not None:
                            raise RuntimeError("closing the viewer stopped the host-controlled task")
                        producer.stdin.write(b"read sample.txt\n")
                    else:
                        producer.stdin.write(
                            b"create SYNTHETIC_ONLY.txt SYNTHETIC_ONLY-OLD\n"
                            b"replace SYNTHETIC_ONLY.txt SYNTHETIC_ONLY-OLD => SYNTHETIC_ONLY-NEW\n"
                            b"search . SYNTHETIC_ONLY-NEW\n"
                            b"search-tree . SYNTHETIC_ONLY-NO-MATCH\n"
                            b"mkdir SYNTHETIC_ONLY-directory\n"
                            b"list SYNTHETIC_ONLY-existing\n"
                            b"continue\n"
                        )
                        producer.stdin.flush()
                        # The CLI publishes activity history when this turn
                        # closes, not after each individual workspace action.
                        screen.wait_for(master, b"[Turn changed]", row=4)
                        screen.wait_for(master, b"[File created]", row=5)
                        screen.wait_for(master, b"[Text replaced]", row=6)
                        screen.wait_for(master, b"[Text search]", row=7)
                        screen.wait_for(master, b"[Text search]", row=8)
                        screen.wait_for(master, b"[Directory created]", row=9)
                        screen.wait_for(master, b"[Directory listed]", row=10)
                        screen.wait_for(master, b"[File read]", row=3)
                    producer.stdin.write(b"complete finished\n")
                    producer.stdin.close()
                    if producer.wait(timeout=5) != 0:
                        raise RuntimeError("real CLI task failed")
                    relay.join(timeout=5)
                    if result != [("succeeded", detach_early)]:
                        raise RuntimeError(f"host did not drain the expected outcome: {result!r}")
                    if detach_key == b"\x03":
                        print("Unix PTY: Ctrl+C detaches live viewer and host task still succeeds")
                    if not detach_early:
                        screen.wait_for(master, b"Outcome: succeeded")
                        actual = Path(directory, "SYNTHETIC_ONLY.txt").read_text(encoding="utf-8")
                        if actual != "SYNTHETIC_ONLY-NEW":
                            raise RuntimeError("the real CLI did not replace the fixture content")
                        if not Path(directory, "SYNTHETIC_ONLY-directory").is_dir():
                            raise RuntimeError("the real CLI did not create the fixture directory")
                        os.write(master, b"\x1b")
                        wait_for(master, b"\x1b[?1049l")
                        if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                            raise RuntimeError("live view failed to restore terminal")
                finally:
                    reap(capture)
                    reap(producer)
                    relay.join(timeout=5)

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory, "SYNTHETIC_ONLY-existing.txt")
            path.write_text("original", encoding="utf-8")
            fd, writer = os.pipe()
            try:
                os.set_blocking(fd, False)
                capture = viewer(fd)
                screen = StatusRow(32, rows=(2, 3))
                screen.feed(wait_for(master, b"read-only"))
                result = subprocess.run(
                    [str(cli), "task", "--no-config", "--json", "--task-outcome-events",
                     "--task-history-events", "--max-actions", "2", "--goal", "expected local failure"],
                    input=b"replace SYNTHETIC_ONLY-existing.txt SYNTHETIC_ONLY-NO-MATCH => notwritten\n",
                    stdout=writer, stderr=subprocess.DEVNULL, cwd=directory,
                    env={"HOME": directory, "PATH": os.defpath}, timeout=5, check=False,
                )
                if result.returncode != 1 or path.read_text(encoding="utf-8") != "original":
                    raise RuntimeError("the real CLI did not reproduce the expected safe action failure")
                screen.wait_for(master, b"[Action failed]", row=3)
                screen.wait_for(master, b"Outcome: failed")
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                    raise RuntimeError("the failed action view did not restore the terminal")
            finally:
                reap(capture)
                os.close(fd)
                os.close(writer)

        # A host cancellation is an invocation outcome, unlike a key that
        # only detaches the read-only viewer.
        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory, "SYNTHETIC_ONLY-cancel.txt")
            fixture.write_text("unchanged", encoding="utf-8")
            unexpected = Path(directory, "SYNTHETIC_ONLY-unexpected.txt")
            fd, writer = os.pipe()
            try:
                os.set_blocking(fd, False)
                capture = viewer(fd)
                screen = StatusRow(32, rows=(2, 3))
                screen.wait_for(master, b"Waiting for task activity")
                result = subprocess.run(
                    [str(cli), "task", "--no-config", "--json", "--task-outcome-events",
                     "--task-history-events", "--max-actions", "4", "--goal", "host cancellation smoke"],
                    input=b"read SYNTHETIC_ONLY-cancel.txt\ncancel\n"
                          b"create SYNTHETIC_ONLY-unexpected.txt should-not-run\n",
                    stdout=writer, stderr=subprocess.DEVNULL, cwd=directory,
                    env={"HOME": directory, "PATH": os.defpath}, timeout=5, check=False,
                )
                if result.returncode != 130:
                    raise RuntimeError("the host CLI did not report cancellation")
                os.close(writer)
                writer = None
                screen.wait_for(master, b"[File read]", row=3)
                screen.wait_for(master, b"Outcome: cancelled", cursor=(9, 32))
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                    raise RuntimeError("viewing host cancellation did not restore the terminal")
                if fixture.read_text(encoding="utf-8") != "unchanged" or unexpected.exists():
                    raise RuntimeError("unexpected workspace changes after host cancellation")
                print("Unix PTY: live viewer shows the real host CLI cancellation")
            finally:
                reap(capture)
                os.close(fd)
                if writer is not None:
                    os.close(writer)

        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "SYNTHETIC_ONLY-budget.txt").write_text("fixture", encoding="utf-8")
            fd, writer = os.pipe()
            try:
                os.set_blocking(fd, False)
                capture = viewer(fd)
                screen = StatusRow(32, rows=(2, 3, 4))
                screen.feed(wait_for(master, b"read-only"))
                result = subprocess.run(
                    [str(cli), "task", "--no-config", "--json", "--task-outcome-events",
                     "--task-history-events", "--max-actions", "1", "--goal", "budget smoke"],
                    input=b"read SYNTHETIC_ONLY-budget.txt\n",
                    stdout=writer, stderr=subprocess.DEVNULL, cwd=directory,
                    env={"HOME": directory, "PATH": os.defpath}, timeout=5, check=False,
                )
                if result.returncode != 1:
                    raise RuntimeError("CLI did not stop after its single allowed action")
                screen.wait_for(master, b"[File read]", row=3)
                screen.wait_for(master, b"[Action budget exhausted]", row=4)
                screen.wait_for(master, b"Outcome: failed")
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                    raise RuntimeError("the budget-limited view did not restore the terminal")
                print("Unix PTY: real CLI action budget is shown separately from its failed outcome")
            finally:
                reap(capture)
                os.close(fd)
                os.close(writer)

        with tempfile.TemporaryDirectory() as directory:
            fixture = Path(directory, "SYNTHETIC_ONLY-pause.txt")
            fixture.write_text("original", encoding="utf-8")
            checkpoint = Path(directory, "SYNTHETIC_ONLY-saved.json")
            fd, writer = os.pipe()
            try:
                os.set_blocking(fd, False)
                capture = viewer(fd)
                screen = StatusRow(32, rows=(2, 3))
                screen.wait_for(master, b"Waiting for task activity")
                result = subprocess.run(
                    [str(cli), "task", "--no-config", "--json", "--task-outcome-events",
                     "--task-history-events", "--max-actions", "3", "--goal", "saved pause smoke",
                     "--checkpoint-out", str(checkpoint)],
                    input=b"read SYNTHETIC_ONLY-pause.txt\ncontinue\n",
                    stdout=writer, stderr=subprocess.DEVNULL, cwd=directory,
                    env={"HOME": directory, "PATH": os.defpath}, timeout=5, check=False,
                )
                if result.returncode != 0 or not checkpoint.is_file():
                    raise RuntimeError("the real CLI did not save the fixture pause")
                saved = checkpoint.read_bytes()
                os.close(writer)
                writer = None
                screen.wait_for(master, b"[File read]", row=3)
                screen.wait_for(master, b"Outcome: paused")
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                    raise RuntimeError("the saved pause viewer did not restore the terminal")
                if checkpoint.read_bytes() != saved or fixture.read_text(encoding="utf-8") != "original":
                    raise RuntimeError("the read-only pause viewer modified the saved task or workspace")
                print("Unix PTY: live viewer shows the real CLI saved pause without resuming it")
            finally:
                reap(capture)
                os.close(fd)
                if writer is not None:
                    os.close(writer)

        # The host explicitly resumes a saved invocation; the viewer observes
        # the host stream (including saved history) and has no resume authority.
        with tempfile.TemporaryDirectory() as directory:
            previous = Path(directory, "SYNTHETIC_ONLY-before.txt")
            created = Path(directory, "SYNTHETIC_ONLY-after.txt")
            checkpoint = Path(directory, "SYNTHETIC_ONLY-resume.json")
            common = [str(cli), "task", "--no-config", "--json", "--task-outcome-events",
                      "--task-history-events", "--max-actions", "3"]
            isolated = {"cwd": directory, "env": {"HOME": directory, "PATH": os.defpath}}
            stopped = subprocess.run(
                [*common, "--goal", "resume live view fixture", "--checkpoint-out", str(checkpoint)],
                input=b"create SYNTHETIC_ONLY-before.txt original\ncontinue\n",
                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=5, check=True, **isolated,
            )
            paused = [event for line in stopped.stdout.splitlines()
                      if (event := json.loads(line)).get("type") == "task_outcome"]
            if len(paused) != 1 or paused[0].get("outcome") != "paused":
                raise RuntimeError("the explicit resume fixture did not produce one saved pause")
            if previous.read_text(encoding="utf-8") != "original" or created.exists():
                raise RuntimeError("the saved fixture effects did not match the expected pause")
            saved = checkpoint.read_bytes()
            previous.write_text("edited between invocations", encoding="utf-8")

            fd, writer = os.pipe()
            relay = None
            outcome_events = []
            relayed = []
            try:
                os.set_blocking(fd, False)
                os.set_blocking(writer, False)
                capture = viewer(fd)
                screen = StatusRow(32, rows=(2, 3, 4, 5, 6))
                screen.wait_for(master, b"Waiting for task activity")
                producer = subprocess.Popen(
                    [*common, "--resume", str(checkpoint)],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                    **isolated,
                )
                relay = threading.Thread(
                    target=relay_fixture_events,
                    args=(producer.stdout, writer, relayed, outcome_events),
                    daemon=True,
                )
                relay.start()
                writer = None
                producer.stdin.write(b"read SYNTHETIC_ONLY-before.txt\n"
                                     b"create SYNTHETIC_ONLY-after.txt resumed\ncomplete done\n")
                producer.stdin.close()
                if producer.wait(timeout=5) != 0:
                    raise RuntimeError("the real CLI did not complete its explicit resume")
                relay.join(timeout=5)
                if relay.is_alive() or relayed != [("succeeded", False)] or len(outcome_events) != 1:
                    raise RuntimeError("the native viewer did not receive one real resumed outcome")
                outcome = outcome_events[0]
                if (outcome["task_id"] != paused[0]["task_id"]
                        or outcome["turn_id"] == paused[0]["turn_id"]):
                    raise RuntimeError("the resume did not keep the task and start a new turn")
                # The stream projects the earlier create as history, then
                # the new read and create. The unchanged prior file proves
                # that showing the history is not replaying the effects.
                screen.wait_for(master, b"[File created]", row=3)
                screen.wait_for(master, b"[Turn changed]", row=4)
                screen.wait_for(master, b"[File read]", row=5)
                screen.wait_for(master, b"[File created]", row=6)
                screen.wait_for(master, b"Outcome: succeeded")
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if capture.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                    raise RuntimeError("the resumed invocation viewer did not restore the terminal")
                if (checkpoint.read_bytes() != saved
                        or previous.read_text(encoding="utf-8") != "edited between invocations"
                        or created.read_text(encoding="utf-8") != "resumed"):
                    raise RuntimeError("explicit resume replayed a prior action or mutated the checkpoint")
                print("Unix PTY: explicit CLI resume separates the new activity turn without replay")
            finally:
                reap(capture)
                reap(producer)
                if relay is not None:
                    relay.join(timeout=5)
                os.close(fd)
                if writer is not None:
                    os.close(writer)
    finally:
        reap(capture)
        reap(producer)
        os.close(slave)
        os.close(master)
    print("Unix PTY: real CLI activity displayed before its outcome; EOF and partial-frame Escape verified")
    print("Unix PTY: typed file-read activity displayed without raw file contents")
    print("Unix PTY: real CLI file read appears in the live timeline body")
    print("Unix PTY: live timeline stays pinned through activity and follows again at the tail")
    print("Unix PTY: live file change events show fixed labels without their metadata")
    print("Unix PTY: process completion shows only a neutral timeline label")
    print("Unix PTY: synthetic process output stays hidden before completion and outcome")
    print("Unix PTY: live reply limit shown without losing the invocation outcome")
    print("Unix PTY: real CLI created and replaced a fixture file without exposing metadata")
    print("Unix PTY: real CLI text searches show fixed labels without exposing queries or matches")
    print("Unix PTY: real CLI directory activity shows fixed labels without exposing paths or entries")
    print("Unix PTY: real CLI failed action appears separately from the invocation outcome")
    print("Unix PTY: live task transition displayed without inferring an outcome")
    print("Unix PTY: split UTF-8 grapheme restored and displayed in the live reply")
    print("Unix PTY: host drained CLI events to successful outcome after viewer exited")
    print("Unix PTY: invalid live event rejected without echo; terminal restored")
    print("Unix PTY: omitted reply text still rejects terminal controls and restores the terminal")
    print("Unix PTY: two-row live view keeps the outcome and reply visible")
    print("Unix PTY: resizing the live view preserves the observed outcome and reply")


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
        opening = wait_for(master, b"preview")
        if b"\x1b[?2004h" not in opening:
            raise RuntimeError("preview did not enable bracketed paste before shutdown")
        if active:
            os.write(master, b"stream until shutdown\r")
            wait_for(master, b"scripted")
        if stall:
            stall_output(slave)
        proc.send_signal(signum)
        if not stall:
            closing = wait_for(master, b"\x1b[?1049l")
            if b"\x1b[?2004l" not in closing:
                raise RuntimeError(f"{signum.name} left bracketed paste enabled")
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
        smoke_launcher_requires_viewer(binary, stderr=write_fd)
        if fcntl.fcntl(write_fd, fcntl.F_GETFL) != before:
            raise RuntimeError("launcher did not preserve the caller's stderr flags")
        print("Unix PTY: task launcher exits on setup failure with stalled diagnostics")
    finally:
        os.close(write_fd)
        os.close(read_fd)


def smoke_local_read(binary, measure=False):
    with tempfile.TemporaryDirectory() as directory:
        parent = Path(directory).resolve()
        root = parent / "workspace"
        root.mkdir()
        (root / "ok.txt").write_text("SYNTHETIC_ONLY", encoding="utf-8")
        (root / "last.txt").write_text("SYNTHETIC_ONLY", encoding="utf-8")
        suffix = "thai-clipboard.txt"
        pasted_path = f"ก้ {suffix}"
        (root / pasted_path).write_text("SYNTHETIC_ONLY", encoding="utf-8")
        outside = parent / "outside.txt"
        outside.write_text("SYNTHETIC_ONLY", encoding="utf-8")
        (root / "link.txt").symlink_to(outside)
        master, slave = pty.openpty()
        before = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        proc = None
        try:
            start = time.monotonic() if measure else None
            proc = subprocess.Popen(
                [str(binary), "--take-terminal", "--read-local", str(root)],
                stdin=slave,
                stdout=slave,
                stderr=slave,
                start_new_session=True,
                env={**os.environ, "TERM": "xterm-256color"},
            )
            screen = StatusRow(80, rows=(2, 3, 4, 7, 8, 11, 19, 20, 21, 22, 23), track_prompt_marker=True)
            hints = b" Enter: read | Esc: exit | /help: menu | PgUp/PgDn: reply | Ctrl+Home/End"
            screen.wait_for(master, b" Krypper local read", row=2)
            if start is None:
                screen.wait_for(master, hints, row=23)
            else:
                startup_ms = (time.monotonic() - start) * 1000
                # A split terminal write may expose the title before the
                # remaining cells and final cursor position have arrived.
                screen.wait_for(master, hints, row=23, cursor=(22, 4))
                report_linux_measurement("Local read, idle composer", binary, proc.pid, startup_ms)
            os.write(master, b"ok.txt\x0fextra\r")
            screen.wait_for(master, b" Enter one relative file path.", row=4)
            screen.wait_for(master, b"   extra", row=22)
            screen.wait_for(master, hints, row=23)
            # Clear the preserved invalid draft through the editor.
            os.write(master, b"\x7f" * len(b"ok.txt\nextra") + b"ok.txt\r")
            screen.wait_for(master, b" succeeded", row=21)
            screen.wait_for(master, b" Krypper: [File read]", row=3)
            # A real file exists, but outside the selected workspace. The
            # terminal must show the task host's failure, not a file read.
            os.write(master, b"link.txt\r")
            screen.wait_for(master, b" failed", row=21)
            screen.wait_for(master, b" Krypper: [Action failed]", row=7)
            # The denied read must not block a subsequent in-scope read or
            # rewrite the denied turn's outcome in the visible history.
            os.write(master, b"ok.txt\r")
            screen.wait_for(master, b" succeeded", row=21)
            screen.wait_for(master, b" [Failed]", row=8)
            screen.wait_for(master, b" Krypper: [File read]", row=11)
            screen.wait_for(master, hints, row=23)
            os.write(master, b"missing.txt\r")
            screen.wait_for(master, b" failed", row=21)
            # Paste edits the draft, not the task. At the end of a
            # one-cell Thai grapheme, space, and ASCII suffix, the caret
            # moves but the previous result remains until explicit Enter.
            os.write(master, b"\x1b[200~" + pasted_path.encode("utf-8") + b"\x1b[201~")
            screen.wait_for(master, b" failed", row=21, cursor=(22, 4 + 2 + len(suffix)))
            if suffix.encode("ascii") not in screen.rows[22]:
                raise RuntimeError("pasted local filename did not remain in the draft")

            # Move the caret inside the name, then shrink and expand the
            # same terminal. Both redraws must retain the unsent name, the
            # caret and the previous failure, not trigger a second read.
            os.write(master, b"\x1b[D")
            wide_caret = 4 + 2 + len(suffix) - 1
            screen.wait_for(master, b" failed", row=21, cursor=(22, wide_caret))
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
            proc.send_signal(signal.SIGWINCH)
            compact = StatusRow(32, rows=(7, 8, 9), track_prompt_marker=True)
            # The hint row paints after the draft. Do not mistake a partial
            # write's cursor position for the final composer caret.
            compact.wait_for(master, b"Enter: read | Esc: exit | /help", row=9, cursor=(8, wide_caret - 1))
            if compact.rows[7].rstrip() != b"failed" or suffix.encode("ascii") not in compact.rows[8]:
                raise RuntimeError("compact local composer lost the pasted filename or previous outcome")
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            proc.send_signal(signal.SIGWINCH)
            screen = StatusRow(80, rows=(2, 3, 4, 7, 8, 11, 19, 20, 21, 22, 23), track_prompt_marker=True)
            screen.wait_for(master, hints, row=23, cursor=(22, wide_caret))
            if screen.rows[21].rstrip() != b" failed" or suffix.encode("ascii") not in screen.rows[22]:
                raise RuntimeError("expanded local composer lost the pasted filename or previous outcome")

            os.write(master, b"\r")
            screen.wait_for(master, b" succeeded", row=21)
            screen.wait_for(master, b" Krypper: [File read]", row=19)
            # One more real read fills the visible transcript. Editing an
            # unsent path and browsing the transcript are separate controls.
            os.write(master, b"last.txt\r")
            screen.wait_for(master, b" You: last.txt", row=19)
            screen.wait_for(master, b" Krypper: [File read]", row=20)
            screen.wait_for(master, b" succeeded", row=21)
            os.write(master, b"draft.txt\x1b[D\x1b[D")
            caret = (22, 11)
            screen.wait_for(master, b" > draft.txt", row=22, cursor=caret)
            if screen.rows[2].rstrip() == b" You: ok.txt":
                raise RuntimeError("the first local read should be above the visible tail")
            os.write(master, b"\x1b[1;5H")
            screen.wait_for(master, b" You: ok.txt", row=2, cursor=caret)
            screen.wait_for(master, b" Krypper: [Action failed]", row=7)
            screen.wait_for(master, b" [Failed]", row=8)
            screen.wait_for(master, b" > draft.txt", row=22, cursor=caret)
            screen.wait_for(master, b" succeeded", row=21)
            os.write(master, b"\x1b[1;5F")
            screen.wait_for(master, b" You: last.txt", row=19, cursor=caret)
            screen.wait_for(master, b" Krypper: [File read]", row=20)
            screen.wait_for(master, b" > draft.txt", row=22, cursor=caret)
            screen.wait_for(master, b" succeeded", row=21)
            os.write(master, b"\x1b")
            wait_for(master, b"\x1b[?1049l")
            if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != before:
                raise RuntimeError("local read did not restore the terminal")
        finally:
            if proc is not None and proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(master)
            os.close(slave)
    print(
        "Unix PTY: local read rejects multiline and outside-symlink reads, "
        "recovers for an in-workspace read, restores terminal"
    )
    print(
        "Unix PTY: local read keeps mode-specific key hints through invalid draft and success"
    )

    print("Unix PTY: local Thai paste keeps its draft and caret across resize until Enter")
    print("Unix PTY: local read scrollback preserves the draft, caret and latest outcome")


def smoke_follow_launcher_token_option(binary):
    """Use a synthetic producer to verify opt-in wiring, not provider support."""
    script = Path(__file__).with_name("follow-cli-task.py")
    with tempfile.TemporaryDirectory() as directory:
        cli = Path(directory) / "fixture-cli"
        # Packaged smoke intentionally starts without interpreters on PATH.
        # Reuse the test runner's interpreter; the shell only quotes argv.
        producer_fixture = (
            "import json, sys\n"
            "args = sys.argv[1:]\n"
            "assert args[:7] == ['task', '--json', '--task-start-event', '--task-history-events',"
            " '--task-outcome-events', '--permission-mode', 'ask']\n"
            "assert args[7:11] == ['--provider', 'groq', '--model', 'fixture-model']\n"
            "assert args[11] == '--workspace' and args[13:17] == ['--max-actions', '4', '--goal', 'fixture']\n"
            "assert args[17:] in ([], ['--task-model-usage-events'])\n"
            "task = '00000000-0000-4000-8000-000000000001'\n"
            "turn = '00000000-0000-4000-8000-000000000002'\n"
            "events = [dict(type='turn_started')]\n"
            "if args[17:]:\n"
            "    events.append(dict(type='task_model_usage_final', decision=1, attempt=1,"
            " provider='groq', model='SYNTHETIC_ONLY', completion_tokens=0, total_tokens=12))\n"
            "events.append(dict(type='task_outcome', outcome='succeeded'))\n"
            "for sequence, event in enumerate(events, 1):\n"
            "    print(json.dumps(dict(version=1, sequence=sequence, task_id=task, turn_id=turn, **event)))\n"
        )
        cli.write_text(
            f'#!/bin/sh\nexec {shlex.quote(sys.executable)} -I -S -c {shlex.quote(producer_fixture)} "$@"\n',
            encoding="utf-8",
        )
        cli.chmod(0o700)
        runtime_path = Path(directory) / "empty-path"
        runtime_path.mkdir()
        for enabled in (False, True):
            master, slave = pty.openpty()
            proc = None
            try:
                original = termios.tcgetattr(slave)
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
                command = [sys.executable, str(script), "--cli", str(cli), "--tui", str(binary),
                           "--workspace", directory, "--provider", "groq", "--model",
                           "fixture-model", "--goal", "fixture"]
                if enabled:
                    command.append("--task-model-usage-events")
                proc = subprocess.Popen(
                    command, stdin=slave, stdout=slave, stderr=slave,
                    start_new_session=True,
                    env={"HOME": directory, "PATH": str(runtime_path), "TERM": "xterm-256color"},
                )
                expected = b" Outcome: succeeded"
                if enabled:
                    expected += b" | Last token report: out 0 total 12"
                StatusRow(80, rows=(3,)).wait_for(master, expected, row=3)
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if proc.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                    raise RuntimeError("launcher usage opt-in did not preserve outcome or terminal")
            finally:
                if proc is not None and proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=5)
                os.close(slave)
                os.close(master)
    print("Unix PTY: launcher relays final token reports only when explicitly requested")


def smoke_launcher_requires_viewer(binary, *, stderr=subprocess.PIPE):
    script = Path(__file__).with_name("follow-cli-task.py")
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        cli = root / "cli-sentinel"
        marker = root / "started"
        cli.write_text('#!/bin/sh\nprintf started > "$HOME/started"\n')
        cli.chmod(0o700)
        master, slave = pty.openpty()
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
            before = termios.tcgetattr(slave)
            # The actual viewer refuses takeover when SIGQUIT is blocked.
            # The harmless CLI sentinel records whether it was ever started.
            previous = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGQUIT})
            try:
                refused = subprocess.run(
                    [sys.executable, "-B", str(script), "--cli", str(cli), "--tui", str(binary),
                     "--provider", "unused", "--model", "unused", "--workspace", directory,
                     "--goal", "This task must not start"],
                    stdin=slave, stdout=slave, stderr=stderr, start_new_session=True,
                    env={"HOME": directory, "PATH": os.defpath, "TERM": "xterm-256color"},
                    timeout=10, check=False,
                )
            finally:
                signal.pthread_sigmask(signal.SIG_SETMASK, previous)
            if (
                refused.returncode != 1
                or (
                    stderr == subprocess.PIPE
                    and (
                        b"launcher blocks required shutdown signal" not in refused.stderr
                        or b"no CLI task was started" not in refused.stderr
                    )
                )
                or marker.exists()
                or select.select([master], [], [], 0)[0]
                or termios.tcgetattr(slave) != before
            ):
                raise RuntimeError("launcher did not refuse an unready viewer without starting a CLI")
        finally:
            os.close(slave)
            os.close(master)
    if stderr == subprocess.PIPE:
        print("Unix PTY: task launcher requires a ready viewer before starting the CLI")


def smoke_follow_launcher(binary, cli, *, hangup=False, provider_error=False):
    script = Path(__file__).with_name("follow-cli-task.py")
    replies = [None if provider_error else ("complete_task", {"result": "fixture completed"})]
    with tempfile.TemporaryDirectory() as directory, OllamaFixture(replies) as model:
        root = Path(directory)
        work = root / "work"
        work.mkdir()
        config = root / "krypper"
        config.mkdir(mode=0o700)
        profile = config / "provider-profiles.json"
        with os.fdopen(os.open(profile, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as f:
            json.dump({"version": 1, "profiles": [{
                "id": "tui-fixture", "label": "Local fixture", "enabled": True,
                "protocol": "ollama-chat", "endpoint": model.endpoint,
            }]}, f)
        master, slave = pty.openpty()
        original = termios.tcgetattr(slave)
        process = None
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
            process = subprocess.Popen(
                [sys.executable, "-B", str(script), "--cli", str(cli), "--tui", str(binary),
                 "--provider", "tui-fixture", "--model", "fixture-model", "--workspace",
                 str(work), "--goal", "Complete the fixture", "--max-actions", "1"],
                stdin=slave, stdout=slave,
                stderr=subprocess.PIPE if provider_error else slave, start_new_session=True,
                env={"HOME": directory, "XDG_CONFIG_HOME": directory,
                     "PATH": os.defpath, "TERM": "xterm-256color"},
            )
            screen = StatusRow(32)
            screen.feed(wait_for(master, b"read-only"))
            screen.wait_for(master, b"Task running")
            if hangup:
                # Confirm the separate CLI connected before stopping only
                # the launcher. No reply is sent in this scenario.
                model.socket.settimeout(5)
                connection, _ = model.get_request()
                with connection:
                    connection.settimeout(5)
                    if not connection.recv(8192):
                        raise RuntimeError("fixture CLI did not send its request")
                    process.send_signal(signal.SIGHUP)
                    if process.wait(timeout=8) != 128 + signal.SIGHUP:
                        raise RuntimeError("launcher did not finish handled hangup cleanup")
                    try:
                        for _ in range(8):
                            if not connection.recv(8192):
                                break
                        else:
                            raise RuntimeError("hangup did not close the CLI connection")
                    except ConnectionResetError:
                        pass
                if termios.tcgetattr(slave) != original or list(work.iterdir()):
                    raise RuntimeError("hangup did not preserve the terminal and workspace")
            else:
                os.write(master, b"\x1b")
                wait_for(master, b"\x1b[?1049l")
                if process.poll() is not None or termios.tcgetattr(slave) != original:
                    raise RuntimeError("launcher did not preserve the detached task or terminal")
                # Release the fixture only after the viewer has detached and
                # the launcher is still responsible for the pending CLI.
                model.step(1)
                if provider_error:
                    _, diagnostics = process.communicate(timeout=5)
                    expected = b"Krypper CLI exited with status 1; use the CLI directly for diagnostics."
                    end = b"<detached-failure-output-end>"
                    if os.write(slave, end) != len(end):
                        raise RuntimeError("could not mark the detached launcher output")
                    tail = wait_for(master, end, timeout=5)
                    if (
                        process.returncode != 1
                        or diagnostics.splitlines() != [expected]
                        or b"SYNTHETIC_ONLY-provider-unavailable" in tail
                    ):
                        raise RuntimeError("launcher did not preserve failure without raw diagnostics")
                elif process.wait(timeout=5) != 0:
                    raise RuntimeError("launcher did not drain the detached task to a clean exit")
                if termios.tcgetattr(slave) != original or list(work.iterdir()):
                    raise RuntimeError("detached task changed the terminal or workspace")
        finally:
            if process is not None and process.poll() is None:
                process.terminate()
                process.wait(timeout=5)
            os.close(slave)
            os.close(master)
    if hangup:
        print("Unix PTY: task launcher closes the separate CLI connection on host hangup")
    elif provider_error:
        print("Unix PTY: task launcher returns the CLI failure after viewer exit without raw diagnostics")
    else:
        print("Unix PTY: task launcher restores the terminal and drains the CLI after viewer exit")


def smoke_command_palette(binary):
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    process = None
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
        process = launch(binary, slave)
        screen = StatusRow(80, rows=(4, 22, 23), track_prompt_marker=True)
        screen.wait_for(master, b" Commands: Ctrl+P or /help", row=4)
        hints = b" Enter: run | Esc: exit | /help: menu | Ctrl+O: newline | PgUp/PgDn: reply"
        screen.wait_for(master, hints, row=23)
        # CSI-u Alt+Enter must not submit. A following character proves the
        # original draft survives without relying on a redraw of unchanged text.
        os.write(master, b"draft\x1b[13;3uX")
        screen.wait_for(master, b" > draftX", row=22, cursor=(22, 10))
        os.write(master, b"\x1b[H" + b"\x1b[3~" * 6)
        # Move the caret into the draft, then type a query entirely in the menu.
        os.write(master, b"draft\x1b[D\x1b[D")
        screen.wait_for(master, b" > draft", row=22, cursor=(22, 7))
        os.write(master, b"\x10")
        screen.feed(wait_for(master, b"Ctrl+Home"))
        os.write(master, b"z")
        screen.feed(wait_for(master, b"matching"))
        os.write(master, b"\r")
        # Enter with no match must leave the menu open. Escape closes only the menu.
        os.write(master, b"\x1b")
        screen.wait_for(master, b" > draft", row=22, cursor=(22, 7))
        os.write(master, b"X")
        screen.wait_for(master, b" > draXft", row=22, cursor=(22, 8))
        screen.wait_for(master, hints, row=23)
        os.write(master, b"\x1b[H" + b"\x1b[3~" * 6 + b"/h")
        screen.wait_for(master, b" /help | Tab: complete | Esc: exit", row=23)
        os.write(master, b"\t")
        screen.wait_for(master, b" > /help", row=22, cursor=(22, 9))
        screen.wait_for(master, b" /help | Enter: menu | Esc: exit", row=23)
        # CSI-u Ctrl+Enter must not consume the slash draft or open the menu.
        os.write(master, b"\x1b[13;5ux")
        screen.wait_for(master, b" > /helpx", row=22, cursor=(22, 10))
        os.write(master, b"\x7f")
        screen.wait_for(master, b" /help | Enter: menu | Esc: exit", row=23)
        os.write(master, b"\r")
        screen.feed(wait_for(master, b"Ctrl+End"))
        # A partial alias selects the existing viewport action without submitting a draft.
        os.write(master, b"new\r")
        screen.wait_for(master, b" >", row=22, cursor=(22, 4))
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 9, 32, 0, 0))
        process.send_signal(signal.SIGWINCH)
        compact = StatusRow(32, rows=(8, 9), track_prompt_marker=True)
        compact_hint = b"Enter: run | Esc: exit | /help"
        compact.wait_for(master, compact_hint, row=9)
        os.write(master, b"/help\r")
        compact.feed(wait_for(master, b"First reply"))
        os.write(master, b"\x1b")
        compact.wait_for(master, compact_hint, row=9, cursor=(8, 3))
        os.write(master, b"\x1b")
        wait_for(master, b"\x1b[?1049l")
        if process.wait(timeout=5) != 0 or termios.tcgetattr(slave) != before:
            raise RuntimeError("command palette did not restore the terminal")
    finally:
        if process is not None and process.poll() is None:
            process.kill()
            process.wait(timeout=5)
        os.close(master)
        os.close(slave)
    print("Unix PTY: command search restores the draft; literal /help opens the menu at 32 columns")


def smoke_local_model_pilot(binary):
    """Submit a literal multiline draft to the real host with a synthetic local provider."""
    goal = "fixture alpha\nfixture beta"
    file_name = "SYNTHETIC_ONLY-local.txt"
    for case in ("read", "denied", "cancelled"):
        replies = (
            [("create_file", {"path": "SYNTHETIC_ONLY-denied.txt", "contents": "no write"})]
            if case == "denied" else [
                ("read_file", {"path": file_name}),
                ("complete_task", {"result": "fixture completed"}),
            ]
        )
        if case == "cancelled":
            # The cancelled turn may receive its one in-flight response. A
            # subsequent submission must get its own read and completion.
            replies = [replies[0], *replies]
        # Bind first: do not contact an Ollama service the user already runs.
        with OllamaFixture(replies, port=11434, literal_goal=goal) as model, tempfile.TemporaryDirectory() as directory:
            work = Path(directory) / "workspace"
            work.mkdir()
            document = work / file_name
            document.write_text("SYNTHETIC_ONLY-local-data", encoding="utf-8")
            master, slave = pty.openpty()
            original = termios.tcgetattr(slave)
            process = None
            try:
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
                process = subprocess.Popen(
                    [str(binary), "--ignored", "--exact", "local_model_composer_fixture", "--nocapture"],
                    stdin=slave, stdout=slave, stderr=slave, start_new_session=True,
                    pass_fds=(model.fileno(),),
                    env={"HOME": directory, "XDG_CONFIG_HOME": directory,
                         "PATH": os.defpath, "TERM": "xterm-256color",
                         "KRYPPER_TUI_REDUCED_MOTION": "1",
                         "KRYPPER_TUI_FIXTURE_WORKSPACE": str(work),
                         "KRYPPER_TUI_FIXTURE_LISTENER_FD": str(model.fileno())},
                )
                screen = StatusRow(80, rows=range(2, 22))
                screen.feed(wait_for(master, b"Ollama."))
                os.write(master, b"fixture alpha\x0ffixture beta")
                screen.feed(wait_for(master, b"lines)"))
                if select.select([model.socket], [], [], 0)[0]:
                    raise RuntimeError("editing a draft should not contact the provider")
                os.write(master, b"\r")
                screen.wait_for(master, b" running", row=21)
                if case == "cancelled":
                    if not select.select([model.socket], [], [], 4)[0]:
                        raise RuntimeError("provider request was not in flight before cancellation")
                    os.write(master, b"\x03")
                    screen.wait_for(master, b" cancelling", row=21)
                    model.step(1)
                    screen.wait_for(master, b" cancelled", row=21)
                    if select.select([model.socket], [], [], 0)[0]:
                        raise RuntimeError("a cancelled turn sent a follow-up provider request")
                    if any(b"[File read]" in row for row in screen.rows.values()):
                        raise RuntimeError("a cancelled turn reported that it read the file")
                    os.write(master, b"fixture alpha\x0ffixture beta")
                    screen.feed(wait_for(master, b"lines)"))
                    if select.select([model.socket], [], [], 0)[0]:
                        raise RuntimeError("editing after cancellation contacted the provider")
                    os.write(master, b"\r")
                    screen.wait_for(master, b" running", row=21)
                    model.step(2)
                    model.step(3)
                    screen.feed(wait_for(master, b"[File"))
                    screen.wait_for(master, b" succeeded", row=21)
                else:
                    model.step(1)
                    if case == "denied":
                        screen.feed(wait_for(master, b"refused"))
                    else:
                        model.step(2)
                        screen.feed(wait_for(master, b"[File"))
                        screen.wait_for(master, b" succeeded", row=21)
                if list(work.iterdir()) != [document] or document.read_text(encoding="utf-8") != "SYNTHETIC_ONLY-local-data":
                    raise RuntimeError("read-only model task changed the workspace")
                os.write(master, b"\x1b")
                screen.feed(wait_for(master, b"\x1b[?1049l"))
                if process.wait(timeout=5) != 0 or termios.tcgetattr(slave) != original:
                    raise RuntimeError("local model pilot did not restore the terminal")
            finally:
                if process is not None and process.poll() is None:
                    process.kill()
                    process.wait(timeout=5)
                os.close(master)
                os.close(slave)
    print("Unix PTY: local model composer completes a read, refuses a write and submits a fresh successful turn after cancellation")


def smoke_builtin_ollama_final_usage(binary, cli):
    """Exercise the two real binaries without starting or contacting an Ollama service."""
    script = Path(__file__).with_name("follow-cli-task.py")
    # Acquire the real built-in local port before starting the launcher.
    # If it is occupied, fail without ever contacting the existing listener.
    with OllamaFixture(
        [("complete_task", {"result": "fixture completed"})],
        port=11434,
        terminal_usage=(7, 0),
    ) as provider, tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        work = root / "workspace"
        work.mkdir()
        master, slave = pty.openpty()
        original = termios.tcgetattr(slave)
        process = None
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            process = subprocess.Popen(
                [
                    sys.executable, "-B", str(script), "--cli", str(cli), "--tui", str(binary),
                    "--provider", "ollama", "--model", "fixture-model", "--workspace", str(work),
                    "--goal", "Complete the fixture", "--max-actions", "1",
                    "--task-model-usage-events",
                ],
                stdin=slave, stdout=slave, stderr=slave, start_new_session=True,
                env={"HOME": directory, "XDG_CONFIG_HOME": directory,
                     "PATH": os.defpath, "TERM": "xterm-256color"},
            )
            screen = StatusRow(80, rows=(3,))
            # The wide view leaves a one-cell inset and ends its draw by
            # moving the cursor to the lower-right cell inside that inset.
            # Require the frame-end cursor (one-based), not a partial status row.
            frame_end = (23, 79)
            screen.wait_for(master, b" Task running", row=3, cursor=frame_end)
            provider.step(1)
            expected = b" Outcome: succeeded | Last token report: in 7 out 0"
            screen.wait_for(master, expected, row=3, cursor=frame_end)
            os.write(master, b"\x1b")
            wait_for(master, b"\x1b[?1049l")
            if (
                process.wait(timeout=5) != 0
                or termios.tcgetattr(slave) != original
                or any(work.iterdir())
            ):
                raise RuntimeError("usage smoke did not preserve exit, terminal and workspace")
        finally:
            if process is not None and process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
            os.close(master)
            os.close(slave)
    print("Unix PTY: real CLI and viewer show Ollama input/output, no unreported total")


def check_model_pilot_not_exposed(binary):
    common = dict(capture_output=True, check=False, timeout=5)
    help_result = subprocess.run([str(binary), "--help"], **common)
    if help_result.returncode != 0 or b"--model-local-read" in help_result.stdout:
        raise RuntimeError("the production TUI must not advertise the fixture model mode")
    with tempfile.TemporaryDirectory() as directory:
        master, slave = pty.openpty()
        process = None
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
            process = subprocess.Popen(
                [str(binary), "--take-terminal", "--model-local-read", directory, "fixture-model"],
                stdin=slave, stdout=slave, stderr=slave, start_new_session=True,
                env={"PATH": os.defpath, "TERM": "xterm-256color"},
            )
            code = process.wait(timeout=5)
            output = bytearray()
            while select.select([master], [], [], 0)[0]:
                output.extend(os.read(master, 4096))
            if code == 0 or b"\x1b[?1049h" in output:
                raise RuntimeError("the production TUI must reject the fixture mode before terminal takeover")
        finally:
            if process is not None and process.poll() is None:
                process.kill()
                process.wait(timeout=5)
            os.close(master)
            os.close(slave)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--measure-linux", action="store_true", help="read local Linux /proc metrics")
    parser.add_argument("--cli-binary", type=Path, help="exercise real CLI live event delivery")
    parser.add_argument(
        "--builtin-ollama-usage-only",
        action="store_true",
        help="only test local Ollama usage with a synthetic fixture; needs a free port 11434",
    )
    parser.add_argument("--local-model-pilot-only", action="store_true",
                        help="exercise the local composer in its Rust test binary; requires a free loopback port 11434")
    args = parser.parse_args()
    if args.local_model_pilot_only:
        if args.builtin_ollama_usage_only or args.measure_linux or args.cli_binary:
            parser.error("--local-model-pilot-only runs just the local model pilot")
        smoke_local_model_pilot(args.binary.resolve(strict=True))
        return
    if args.builtin_ollama_usage_only:
        if not args.cli_binary or args.measure_linux:
            parser.error("--builtin-ollama-usage-only needs --cli-binary and no --measure-linux")
        smoke_builtin_ollama_final_usage(
            args.binary.resolve(strict=True), args.cli_binary.resolve(strict=True),
        )
        return
    if args.measure_linux and sys.platform != "linux":
        parser.error("--measure-linux requires Linux /proc")
    binary = args.binary.resolve(strict=True)
    check_model_pilot_not_exposed(binary)
    smoke(binary, args.measure_linux)
    if args.measure_linux:
        measure_idle_live_view(binary)
    smoke_compact(binary)
    smoke_command_palette(binary)
    smoke_local_read(binary, args.measure_linux)
    smoke_short_preview_resize(binary)
    smoke_event_capture(binary)
    smoke_diff_reply_styles(binary)
    smoke_live_final_token_report(binary)
    smoke_live_final_token_report(binary, compact=True)
    smoke_follow_launcher_token_option(binary)
    if args.cli_binary:
        check_fragmented_status_row()
        cli = args.cli_binary.resolve(strict=True)
        smoke_live_events(binary, cli)
        smoke_launcher_requires_viewer(binary)
        smoke_follow_launcher(binary, cli)
        smoke_follow_launcher(binary, cli, hangup=True)
        smoke_follow_launcher(binary, cli, provider_error=True)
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
    print("Unix PTY: caught shutdown signals disable bracketed paste when display is writable")


if __name__ == "__main__":
    main()
