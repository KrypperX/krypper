import importlib.util
from pathlib import Path
from unittest import TestCase
from unittest.mock import Mock, call, patch

PATH = Path(__file__).resolve().parents[1] / "scripts" / "smoke-tui-conpty.py"
SPEC = importlib.util.spec_from_file_location("smoke_tui_conpty", PATH)
SMOKE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SMOKE)


class ConptySmokeHarness(TestCase):
    def test_markers_can_span_chunks_without_reusing_previous_output(self):
        output = SMOKE.Output()
        output.chunks.put_nowait(b"noise pre")
        output.chunks.put_nowait(b"view and cancelled")
        output.expect(b"preview")
        output.expect(b"cancelled")
        with self.assertRaisesRegex(AssertionError, r"did not show.*cancelled"):
            output.expect(b"cancelled", timeout=0)

    def test_closed_pipe_cannot_be_counted_as_a_match(self):
        output = SMOKE.Output()
        output.chunks.put_nowait(b"not ready")
        output.chunks.put_nowait(None)
        with self.assertRaisesRegex(AssertionError, "closed before"):
            output.expect(b"succeeded")

    def test_native_child_must_exit_successfully_after_escape(self):
        console = Mock()
        console.wait.return_value = 9
        with self.assertRaisesRegex(AssertionError, "did not exit successfully"):
            SMOKE.exercise(console)
        self.assertEqual(
            console.mock_calls,
            [
                call.output.expect(b"preview"),
                call.write(b"check windows\x0fsecondline"),
                call.output.expect(b"lines)"),
                call.write(b"\r"),
                call.output.expect(b"scripted"),
                call.write(b"\x03"),
                call.output.expect(b"cancelled"),
                call.resize(100, 30),
                call.write(b"another fixture\r"),
                call.output.expect(b"succeeded"),
                call.write(b"\x1b"),
                call.wait(5000),
            ],
        )

    def test_draft_accepts_only_visibility_toggles_between_adjacent_bytes(self):
        output = SMOKE.Output()
        output.chunks.put_nowait(b"\x1b[8;3Hfirs\x1b[?")
        output.chunks.put_nowait(b"25htdraft\x1b[?25l")
        output.expect(b"firstdraft", allow_cursor_visibility=True)
        self.assertEqual(output.remaining, b"\x1b[?25l")
        with self.assertRaisesRegex(AssertionError, "did not show"):
            output.expect(b"firstdraft", timeout=0, allow_cursor_visibility=True)

        output.chunks.put_nowait(b"firs\x1b[1Ctdraft")
        output.chunks.put_nowait(None)
        with self.assertRaisesRegex(AssertionError, "closed before"):
            output.expect(b"firstdraft", allow_cursor_visibility=True)

    def test_command_palette_uses_modifier_and_literal_entry_in_the_same_session(self):
        console = Mock()
        console.wait.return_value = 0
        SMOKE.exercise_compact_palette(console)
        self.assertEqual(console.mock_calls, [
            call.output.expect(b"preview"),
            call.write(b"draft"),
            call.output.expect(b"draft", allow_cursor_visibility=True),
            call.write(b"\x1b[D\x1b[D\x10"),
            call.output.expect(b"Ctrl+Home", allow_cursor_visibility=True),
            call.write(b"z"),
            call.output.expect(b"matching", allow_cursor_visibility=True),
            call.write(b"\x10X"),
            call.output.expect(b"Xft", allow_cursor_visibility=True),
            call.write(b"\x1b[H" + b"\x1b[3~" * 6 + b"/help\r"),
            call.output.expect(b"Ctrl+End", allow_cursor_visibility=True),
            call.write(b"l\r"),
            call.write(b"freshpalette\r"),
            call.output.expect(b"running"),
            call.output.expect(b"succeeded"),
            call.write(b"\x1b"),
            call.wait(5000),
        ])

    def test_compact_session_requires_fresh_running_and_terminal_states(self):
        console = Mock()
        console.wait.return_value = 0
        SMOKE.exercise_compact(console)
        self.assertEqual(
            console.mock_calls,
            [
                call.output.expect(b"preview"),
                call.write(b"compact success\r"),
                call.output.expect(b"running"),
                call.output.expect(b"succeeded"),
                call.write(b"firstdraft"),
                call.output.expect(b"firstdraft", allow_cursor_visibility=True),
                call.write(b"\x0f"),
                call.output.expect(b"lines)", allow_cursor_visibility=True),
                call.write(b"seconddraft"),
                call.output.expect(b"seconddraft", allow_cursor_visibility=True),
                call.write(b"\x1b[A"),
                call.output.expect(b"first", allow_cursor_visibility=True),
                call.write(b"\r"),
                call.output.expect(b"running"),
                call.write(b"\x03"),
                call.output.expect(b"cancelled"),
                call.write(b"\x1b"),
                call.wait(5000),
            ],
        )

    def test_compact_revisit_matches_unique_prefix_in_observed_cell_patch(self):
        output = SMOKE.Output()
        output.chunks.put_nowait(b"firstdraftlines)seconddraft")
        output.expect(b"firstdraft", allow_cursor_visibility=True)
        output.expect(b"lines)", allow_cursor_visibility=True)
        output.expect(b"seconddraft", allow_cursor_visibility=True)
        with self.assertRaisesRegex(AssertionError, "did not show"):
            output.expect(b"first", timeout=0, allow_cursor_visibility=True)
        output.chunks.put_nowait(b"\x1b[?25l\x1b[8;3Hfirst\x1b[1Craft \x08\x1b[?25h")
        output.expect(b"first", allow_cursor_visibility=True)

    def test_compact_resize_checks_caret_and_draft_after_both_transitions(self):
        console = Mock()
        console.wait.return_value = 0
        SMOKE.exercise_compact_resize(console)
        self.assertEqual(
            console.mock_calls,
            [
                call.output.expect(b"preview"),
                call.write(b"JQ"),
                call.output.expect(b"JQ", allow_cursor_visibility=True),
                call.write(b"\x1b[HA"),
                call.output.expect(b"AJQ", allow_cursor_visibility=True),
                call.resize(32, 5),
                call.write(b"X"),
                call.output.expect(b"X", allow_cursor_visibility=True),
                call.write(b"\x1b[HB"),
                call.output.expect(b"BAXJQ", allow_cursor_visibility=True),
                call.resize(32, 9),
                call.write(b"K"),
                call.output.expect(b"K", allow_cursor_visibility=True),
                call.write(b"\x1b[HC"),
                call.output.expect(b"CBKAXJQ", allow_cursor_visibility=True),
                call.write(b"\x1b"),
                call.wait(5000),
            ],
        )

    def test_compact_resize_rejects_wrong_caret_before_or_after_resizing(self):
        for painted, expected, resize_count in (
            (b"preview JQ JQA", "AJQ", 0),
            (b"preview JQ AJQ X BAJQX", "BAXJQ", 1),
            (b"preview JQ AJQ X BAXJQ K CBAXJQK", "CBKAXJQ", 2),
        ):
            with self.subTest(painted=painted):
                output = SMOKE.Output()
                output.chunks.put_nowait(painted)
                output.chunks.put_nowait(None)
                console = Mock(output=output)
                with self.assertRaisesRegex(AssertionError, expected):
                    SMOKE.exercise_compact_resize(console)
                self.assertEqual(console.resize.call_count, resize_count)
                console.wait.assert_not_called()

    def test_console_child_replaces_inherited_ci_streams_with_console_devices(self):
        flags = SMOKE.os.O_RDWR | getattr(SMOKE.os, "O_BINARY", 0)
        with (
            patch.object(SMOKE.os, "open", side_effect=(7, 8)) as open_device,
            patch.object(SMOKE.os, "close") as close_device,
            patch.object(SMOKE, "configure_kernel"),
            patch.object(SMOKE, "console_handle", return_value=73),
            patch.object(SMOKE, "input_mode", return_value=7),
            patch.object(SMOKE.subprocess, "run", return_value=Mock(returncode=41)) as run,
        ):
            self.assertEqual(SMOKE.run_console_child(Path("rejentt-tui.exe")), 41)
        self.assertEqual(open_device.call_args_list, [call("CONIN$", flags), call("CONOUT$", flags)])
        run.assert_called_once_with(
            ["rejentt-tui.exe", "--take-terminal"], stdin=7, stdout=8, stderr=8,
            timeout=55, check=False,
        )
        self.assertEqual(close_device.call_args_list, [call(8), call(7)])

    def test_compact_console_rejects_changed_echo_flag_and_recovers_fixture_mode(self):
        kernel = Mock()
        with (
            patch.object(SMOKE.os, "open", side_effect=(7, 8)),
            patch.object(SMOKE.os, "close"),
            patch.object(SMOKE, "configure_kernel", return_value=kernel),
            patch.object(SMOKE, "console_handle", return_value=73),
            patch.object(SMOKE, "input_mode", side_effect=(0x17, 0x13, 0x17)),
            patch.object(SMOKE.subprocess, "run", return_value=Mock(returncode=0)),
        ):
            with self.assertRaisesRegex(AssertionError, "expected 0x13, got 0x17"):
                SMOKE.run_console_child(Path("rejentt-tui.exe"), no_echo=True)
        self.assertEqual(kernel.SetConsoleMode.call_args_list, [call(73, 0x13), call(73, 0x17)])
