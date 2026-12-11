#!/usr/bin/env python3
"""Exercise the scripted TUI preview using Windows' native pseudoconsole APIs."""

import argparse
import ctypes as C
from ctypes import wintypes as W
from contextlib import ExitStack
import os
import re
from pathlib import Path
from queue import Empty, Full, Queue
import subprocess
import sys
from threading import Event, Thread
from time import monotonic

TIMEOUT = 12
CHUNK = 4096
PSEUDOCONSOLE = 0x00020016
EXTENDED_STARTUPINFO_PRESENT = 0x00080000
WAIT_TIMEOUT = 258
ENABLE_PROCESSED_INPUT = 0x1
ENABLE_LINE_INPUT = 0x2
ENABLE_ECHO_INPUT = 0x4
THAI_OUTPUT_CONTROL = "host-probe:ก้:done"


class Coord(C.Structure):
    _fields_ = [("cols", W.SHORT), ("rows", W.SHORT)]


class StartupInfo(C.Structure):
    _fields_ = [
        ("cb", W.DWORD),
        ("reserved", W.LPWSTR), ("desktop", W.LPWSTR), ("title", W.LPWSTR),
        *[(name, W.DWORD) for name in
          ("x", "y", "xsize", "ysize", "xchars", "ychars", "fill", "flags")],
        ("show", W.WORD), ("reserved_size", W.WORD), ("reserved2", C.c_void_p),
        ("stdin", W.HANDLE), ("stdout", W.HANDLE), ("stderr", W.HANDLE),
    ]


class StartupInfoEx(C.Structure):
    _fields_ = [("startup", StartupInfo), ("attrs", C.c_void_p)]


class ProcessInfo(C.Structure):
    _fields_ = [("process", W.HANDLE), ("thread", W.HANDLE),
                ("pid", W.DWORD), ("tid", W.DWORD)]


class KeyRecord(C.Structure):
    # KEY_EVENT_RECORD uses fixed 32-bit BOOL and DWORD on Win32 and Win64.
    _fields_ = [("down", C.c_int32), ("repeat", C.c_uint16), ("vk", C.c_uint16),
                ("scan", C.c_uint16), ("char", C.c_uint16), ("state", C.c_uint32)]


class InputRecord(C.Structure):
    # The 16-byte INPUT_RECORD union is read as KEY_EVENT_RECORD only for
    # the KEY_EVENT tag; the other member types are not inspected.
    _fields_ = [("kind", C.c_uint16), ("key", KeyRecord)]


def configure_kernel():
    kernel = C.WinDLL("kernel32", use_last_error=True)
    handle = W.HANDLE
    size = C.c_size_t
    ptr = C.c_void_p
    dword = W.DWORD
    flag = W.BOOL
    hd = C.POINTER(handle)
    pd = C.POINTER(dword)
    signatures = {
        "CreatePipe": (flag, hd, hd, ptr, dword),
        "CloseHandle": (flag, handle),
        "GetConsoleMode": (flag, handle, pd),
        "SetConsoleMode": (flag, handle, dword),
        "CreatePseudoConsole": (W.LONG, Coord, handle, handle, dword, hd),
        "ResizePseudoConsole": (W.LONG, handle, Coord),
        "ClosePseudoConsole": (None, handle),
        "InitializeProcThreadAttributeList": (flag, ptr, dword, dword, C.POINTER(size)),
        "UpdateProcThreadAttribute": (flag, ptr, dword, size, ptr, size, ptr, ptr),
        "DeleteProcThreadAttributeList": (None, ptr),
        "CreateProcessW": (flag, W.LPCWSTR, W.LPWSTR, ptr, ptr, flag, dword,
                           ptr, W.LPCWSTR, C.POINTER(StartupInfoEx), C.POINTER(ProcessInfo)),
        "ReadFile": (flag, handle, ptr, dword, pd, ptr),
        "WriteFile": (flag, handle, ptr, dword, pd, ptr),
        "ReadConsoleInputW": (flag, handle, C.POINTER(InputRecord), dword, pd),
        "WriteConsoleW": (flag, handle, W.LPCWSTR, dword, pd, ptr),
        "WaitForSingleObject": (dword, handle, dword),
        "GetExitCodeProcess": (flag, handle, pd),
        "TerminateProcess": (flag, handle, W.UINT),
    }
    for name, (result, *args) in signatures.items():
        fn = getattr(kernel, name)
        fn.restype = result
        fn.argtypes = args
    return kernel


def require(value):
    if not value:
        raise C.WinError(C.get_last_error())


def hresult(value):
    if value < 0:
        raise RuntimeError(f"ConPTY API failed: HRESULT 0x{value & 0xffffffff:08x}")


class Output:
    """Consume each marker exactly once, even across a read boundary."""

    def __init__(self):
        self.chunks = Queue(maxsize=32)
        self.remaining = b""

    def expect(self, marker, timeout=TIMEOUT, *, allow_cursor_visibility=False):
        deadline = monotonic() + timeout
        data = self.remaining
        # Native ConPTY can toggle cursor visibility between adjacent text bytes.
        # Ignore only those toggles, never movements that change the cells.
        pattern = (
            re.compile(rb"(?:\x1b\[\?25[hl])*".join(re.escape(bytes([byte])) for byte in marker))
            if allow_cursor_visibility else None
        )
        while True:
            if pattern is None:
                index = data.find(marker)
                end = index + len(marker) if index >= 0 else None
            else:
                match = pattern.search(data)
                end = match.end() if match else None
            if end is not None:
                self.remaining = data[end:]
                return data[:end]
            try:
                chunk = self.chunks.get(timeout=max(0, deadline - monotonic()))
            except Empty:
                raise AssertionError(f"ConPTY did not show {marker!r}; tail={data[-320:]!r}") from None
            if chunk is None:
                raise AssertionError(f"ConPTY closed before showing {marker!r}; tail={data[-320:]!r}")
            if isinstance(chunk, OSError):
                raise chunk
            data = (data[-CHUNK:] + chunk)
            if monotonic() >= deadline:
                raise AssertionError(f"Timed out waiting for {marker!r}; tail={data[-320:]!r}")

    def drain(self):
        while True:
            try:
                self.chunks.get_nowait()
            except Empty:
                return


class Console:
    def __init__(self, kernel, input_handle, console, process, output):
        self.kernel = kernel
        self.input = input_handle
        self.handle = console
        self.process = process
        self.output = output

    def write(self, data):
        n = W.DWORD()
        require(self.kernel.WriteFile(self.input, data, len(data), C.byref(n), None))
        if n.value != len(data):
            raise AssertionError("incomplete ConPTY input write")

    def resize(self, cols, rows):
        hresult(self.kernel.ResizePseudoConsole(self.handle, Coord(cols, rows)))

    def wait(self, milliseconds):
        result = self.kernel.WaitForSingleObject(self.process, milliseconds)
        if result == WAIT_TIMEOUT:
            return None
        if result != 0:
            raise C.WinError(C.get_last_error())
        n = W.DWORD()
        require(self.kernel.GetExitCodeProcess(self.process, C.byref(n)))
        return n.value


def exercise(c):
    c.output.expect(b"preview")
    c.write(b"check windows\x0fsecondline")
    c.output.expect(b"lines)")
    c.write(b"\r")
    c.output.expect(b"scripted")
    c.write(b"\x03")
    c.output.expect(b"cancelled")
    c.resize(100, 30)
    c.write(b"another fixture\r")
    c.output.expect(b"succeeded")
    exit_with_escape(c)


def exercise_compact(c):
    # Start small instead of relying on when Windows delivers a resize event.
    # These markers must come from this console, not the earlier wide session.
    c.output.expect(b"preview")
    c.write(b"compact success\r")
    c.output.expect(b"running")
    c.output.expect(b"succeeded")
    # In the compact composer, Ctrl+O starts a second draft line without
    # submitting. Moving up must reveal the first line again before Enter.
    # Use single tokens so a rendered space need not be a literal byte.
    c.write(b"firstdraft")
    c.output.expect(b"firstdraft", allow_cursor_visibility=True)
    c.write(b"\x0f")
    c.output.expect(b"lines)", allow_cursor_visibility=True)
    c.write(b"seconddraft")
    c.output.expect(b"seconddraft", allow_cursor_visibility=True)
    c.write(b"\x1b[A")
    # The fresh prefix uniquely identifies line one. ConPTY writes changed
    # cells only, so the suffix may already be present and not sent again.
    c.output.expect(b"first", allow_cursor_visibility=True)
    c.write(b"\r")
    c.output.expect(b"running")
    c.write(b"\x03")
    c.output.expect(b"cancelled")
    exit_with_escape(c)


def exercise_compact_palette(c):
    c.output.expect(b"preview")
    c.write(b"draft")
    c.output.expect(b"draft", allow_cursor_visibility=True)
    c.write(b"\x1b[D\x1b[D\x10")
    c.output.expect(b"Ctrl+Home", allow_cursor_visibility=True)
    c.write(b"z")
    c.output.expect(b"matching", allow_cursor_visibility=True)
    # Close with the same control key, unambiguous even when X follows it.
    # If search leaked into the draft, or the caret jumped to the end, the
    # edited suffix would not be Xft.
    c.write(b"\x10X")
    c.output.expect(b"Xft", allow_cursor_visibility=True)
    c.write(b"\x1b[H" + b"\x1b[3~" * 6 + b"/help\r")
    c.output.expect(b"Ctrl+End", allow_cursor_visibility=True)
    c.write(b"l\r")
    # A real viewport action returns input to the same composer.
    c.write(b"freshpalette\r")
    c.output.expect(b"running")
    c.output.expect(b"succeeded")
    exit_with_escape(c)


def exercise_compact_thai(c):
    c.output.expect(b"preview")
    # Wait for the base to be painted before delivering the tone-mark key.
    c.write("Lก".encode("utf-8"))
    c.output.expect("ก".encode("utf-8"), allow_cursor_visibility=True)
    c.write("้R".encode("utf-8"))
    c.output.expect(b"R", allow_cursor_visibility=True)

    # Force a fresh paint of the composed cell at a different column.
    # Do not depend on ConPTY re-emitting a cell for an in-place mark.
    c.write(b"\x1b[HQ")
    c.output.expect("QLก้R".encode("utf-8"), allow_cursor_visibility=True)

    # The caret sits between Q and L, not at the end. Wait for a hint
    # that cannot fit at 32 columns before inserting the next character.
    c.resize(80, 24)
    c.output.expect(b"PgUp/PgDn:", allow_cursor_visibility=True)
    c.write(b"K")
    c.output.expect(b"K", allow_cursor_visibility=True)
    c.write(b"\x1b[HB")
    c.output.expect("BQKLก้R".encode("utf-8"), allow_cursor_visibility=True)

    # Go to the end, then Left to the boundary between the cluster and R.
    # After deleting the cluster and inserting X, shift the draft again to
    # repaint L and R; ConPTY can otherwise leave unchanged cells implicit.
    c.write(b"\x1b[F\x1b[D\x7fX")
    c.output.expect(b"X", allow_cursor_visibility=True)
    c.write(b"\x1b[H!")
    c.output.expect(b"!BQKLXR", allow_cursor_visibility=True)
    # No Enter: only the editable draft can satisfy the assertions above.
    exit_with_escape(c)


def exercise_compact_resize(c):
    c.output.expect(b"preview")
    c.write(b"JQ")
    c.output.expect(b"JQ", allow_cursor_visibility=True)
    # Wait for a visible insertion at the start before issuing the resize.
    # The input and resize travel separately; queuing Left alone is not enough.
    c.write(b"\x1b[HA")
    c.output.expect(b"AJQ", allow_cursor_visibility=True)

    c.resize(32, 5)
    c.write(b"X")
    c.output.expect(b"X", allow_cursor_visibility=True)
    # Shift the whole draft so unchanged cells cannot satisfy the assertion.
    # Inserting X after A proves that the pre-resize caret survived too.
    c.write(b"\x1b[HB")
    c.output.expect(b"BAXJQ", allow_cursor_visibility=True)

    c.resize(32, 9)
    c.write(b"K")
    c.output.expect(b"K", allow_cursor_visibility=True)
    c.write(b"\x1b[HC")
    c.output.expect(b"CBKAXJQ", allow_cursor_visibility=True)
    # Neither edit uses Enter; the exact markers have to come from the draft.
    exit_with_escape(c)


def exit_with_escape(c):
    c.write(b"\x1b")
    if c.wait(5000) != 0:
        raise AssertionError("ConPTY child did not exit successfully after Escape")


def console_handle(fd):
    import msvcrt

    return msvcrt.get_osfhandle(fd)


def input_mode(kernel, handle):
    value = W.DWORD()
    require(kernel.GetConsoleMode(handle, C.byref(value)))
    return value.value


def write_console(k, output, text):
    written = W.DWORD()
    require(k.WriteConsoleW(output, text, len(text), C.byref(written), None))
    if written.value != len(text):
        raise AssertionError("short Win32 host control write")


def capture_thai_input(k, source, output, original):
    # Match the console flags used during TUI input without invoking it.
    raw = original & ~(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT)
    require(k.SetConsoleMode(source, raw))
    try:
        write_console(k, output, "input-probe-ready\r\n")
        for label, scalar, sentinel in (("base", 0x0E01, "A"), ("mark", 0x0E49, "R")):
            for _ in range(64):
                record = InputRecord()
                read = W.DWORD()
                require(k.ReadConsoleInputW(source, C.byref(record), 1, C.byref(read)))
                if read.value != 1:
                    raise AssertionError("short Win32 input control read")
                if record.kind != 1:
                    continue
                key = record.key
                if key.char == scalar:
                    # Only fixed synthetic fixture characters reach logs.
                    write_console(k, output, f"{label}:{key.vk:04x}:{key.down}:{key.state:08x}\r\n")
                if key.char == ord(sentinel) and key.down:
                    break
            else:
                raise AssertionError("Win32 input control did not see its sentinel")
            write_console(k, output, f"{label}-probe-done\r\n")
    finally:
        require(k.SetConsoleMode(source, original))


def run_console_child(binary, *, no_echo=False, thai_control=False):
    # A process can be attached to ConPTY while inheriting the CI runner's
    # redirected standard streams. Open the attached console devices explicitly
    # for the TUI; keep its production is_terminal() checks intact.
    flags = os.O_RDWR | getattr(os, "O_BINARY", 0)
    with ExitStack() as devices:
        console_in = os.open("CONIN$", flags)
        devices.callback(os.close, console_in)
        console_out = os.open("CONOUT$", flags)
        devices.callback(os.close, console_out)
        kernel = configure_kernel()
        handle = console_handle(console_in)
        original = input_mode(kernel, handle)
        expected = original
        if no_echo:
            expected = (original | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT) & ~ENABLE_ECHO_INPUT
            require(kernel.SetConsoleMode(handle, expected))
        try:
            if thai_control:
                # Compare with the Win32 console API directly, without input
                # processing or the TUI renderer in the path.
                output_handle = console_handle(console_out)
                write_console(kernel, output_handle, THAI_OUTPUT_CONTROL + "\r\n")
                capture_thai_input(kernel, handle, output_handle, expected)
            if input_mode(kernel, handle) != expected:
                raise AssertionError("ConPTY input mode differs from the requested baseline")
            result = subprocess.run(
                [str(binary), "--take-terminal"],
                stdin=console_in,
                stdout=console_out,
                stderr=console_out,
                timeout=55,
                check=False,
            )
            actual = input_mode(kernel, handle)
            if actual != expected:
                raise AssertionError(
                    f"ConPTY input mode changed after exit: expected {expected:#x}, got {actual:#x}"
                )
            return result.returncode
        finally:
            if no_echo:
                require(kernel.SetConsoleMode(handle, original))


def attach_process(k, binary, hpc, resources, *, no_echo, thai_control):
    size = C.c_size_t()
    k.InitializeProcThreadAttributeList(None, 1, 0, C.byref(size))
    if not size.value:
        raise C.WinError(C.get_last_error())
    buf = C.create_string_buffer(size.value)
    require(k.InitializeProcThreadAttributeList(buf, 1, 0, C.byref(size)))
    resources.callback(k.DeleteProcThreadAttributeList, buf)
    # For PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, lpValue is the HPCON itself.
    require(k.UpdateProcThreadAttribute(buf, 0, PSEUDOCONSOLE,
                                       hpc, C.sizeof(hpc), None, None))
    startup = StartupInfoEx()
    startup.startup.cb = C.sizeof(startup)
    startup.attrs = C.cast(buf, C.c_void_p)
    proc = ProcessInfo()
    launcher = [sys.executable, str(Path(__file__).resolve()), "--console-child", str(binary)]
    if no_echo:
        launcher.append("--no-echo")
    if thai_control:
        launcher.append("--thai-console-control")
    command = C.create_unicode_buffer(subprocess.list2cmdline(launcher))
    require(k.CreateProcessW(sys.executable, command, None, None, False,
                             EXTENDED_STARTUPINFO_PRESENT, None, None,
                             C.byref(startup), C.byref(proc)))
    k.CloseHandle(proc.thread)
    resources.callback(k.CloseHandle, proc.process)
    return proc.process


def drain_pipe(k, handle, output, draining):
    storage = C.create_string_buffer(CHUNK)
    n = W.DWORD()
    while (ok := k.ReadFile(handle, storage, len(storage), C.byref(n), None)):
        if not n.value:
            break
        if not draining.is_set():
            try:
                output.chunks.put_nowait(storage.raw[:n.value])
            except Full:
                # Preserve the first meaningful error and keep draining the pipe.
                output.drain()
                output.chunks.put_nowait(OSError("ConPTY output queue overflow"))
                draining.set()
    if not draining.is_set():
        err = C.get_last_error()
        if ok or err in (109, 232):  # broken pipe or pipe closing
            terminal = None
        else:
            terminal = C.WinError(err)
        try:
            output.chunks.put_nowait(terminal)
        except Full:
            output.drain()
            output.chunks.put_nowait(OSError("ConPTY output queue overflow at EOF"))


def run(binary, exercise_case=exercise, *, cols=80, rows=24, no_echo=False, thai_control=False):
    kernel = configure_kernel()
    output = Output()
    draining = Event()
    with ExitStack() as resources:
        def pipe():
            read, write = W.HANDLE(), W.HANDLE()
            require(kernel.CreatePipe(C.byref(read), C.byref(write), None, 0))
            for handle in (read, write):
                def close(h=handle):
                    if h.value:
                        kernel.CloseHandle(h)
                        h.value = None
                resources.callback(close)
            return read, write

        con_in, input_write = pipe()
        output_read, con_out = pipe()
        hpc = W.HANDLE()
        hresult(kernel.CreatePseudoConsole(Coord(cols, rows), con_in, con_out, 0, C.byref(hpc)))
        reader = Thread(target=drain_pipe, args=(kernel, output_read, output, draining), daemon=True)
        reader.start()
        console = None
        try:
            for copy in (con_in, con_out):
                kernel.CloseHandle(copy)
                copy.value = None
            process = attach_process(kernel, binary, hpc, resources, no_echo=no_echo,
                                     thai_control=thai_control)
            console = Console(kernel, input_write, hpc, process, output)
            if thai_control:
                print(f"Windows ConPTY control: {sys.getwindowsversion()}", flush=True)
                output.expect(THAI_OUTPUT_CONTROL.encode("utf-8"), allow_cursor_visibility=True)
                print("Windows ConPTY control: direct Win32 Thai mark rendered", flush=True)
                output.expect(b"input-probe-ready")
                for keys, done in (("กA", b"base-probe-done"), ("้R", b"mark-probe-done")):
                    console.write(keys.encode("utf-8"))
                    observed = output.expect(done)
                    records = re.findall(rb"(?:base|mark):[0-9a-f]{4}:[01]:[0-9a-f]{8}", observed)
                    print(f"Windows ConPTY input control VK/down/state: {done!r} {records!r}",
                          flush=True)
            exercise_case(console)
        finally:
            # Keep consuming output through pseudoconsole teardown to avoid a full
            # output pipe blocking ClosePseudoConsole on older Windows releases.
            draining.set()
            output.drain()
            try:
                if console is not None and console.wait(0) is None:
                    require(kernel.TerminateProcess(console.process, 1))
                    if console.wait(5000) is None:
                        raise AssertionError("ConPTY child did not terminate after cleanup")
            finally:
                kernel.ClosePseudoConsole(hpc)
                reader.join(timeout=5)
            if reader.is_alive():
                raise AssertionError("ConPTY output pipe did not close after teardown")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--keyboard-probe", type=Path)
    parser.add_argument("--console-child", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--no-echo", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--thai-console-control", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("this test requires a native Windows runner")
    binary = args.binary.resolve(strict=True)
    if args.console_child:
        raise SystemExit(run_console_child(binary, no_echo=args.no_echo,
                                           thai_control=args.thai_console_control))
    if args.keyboard_probe is not None:
        def check_keyboard_probe(c):
            c.output.expect(b"Windows keyboard records verified")
            if c.wait(5000) != 0:
                raise AssertionError("native keyboard probe failed")

        run(args.keyboard_probe.resolve(strict=True), check_keyboard_probe, no_echo=True)
        print("Windows Win32: Unicode, AltGr, shortcuts, and no duplicate key-up text verified")
    run(binary)
    print("Windows ConPTY: streaming, Ctrl+C cancellation, resize, and Escape exit verified")
    run(binary, exercise_compact, cols=32, rows=9, no_echo=True)
    print("Windows ConPTY 32x9: ready, running, succeeded, cancelled and Escape exit verified")
    print("Windows ConPTY 32x9: multiline draft stays editable before submission")
    print("Windows ConPTY: original default and echo-disabled input modes restored exactly")
    run(binary, exercise_compact_palette, cols=32, rows=9, no_echo=True)
    print("Windows ConPTY 32x9: palette filtering and draft/caret restoration verified")
    run(binary, exercise_compact_thai, cols=32, rows=9, no_echo=True, thai_control=True)
    print("Windows ConPTY: Thai draft and caret survive widening before grapheme deletion")
    run(binary, exercise_compact_resize, cols=32, rows=9, no_echo=True)
    print("Windows ConPTY 32x9: draft and caret preserved after shrinking to five rows and back")


if __name__ == "__main__":
    main()
