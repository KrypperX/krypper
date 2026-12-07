import importlib.util
from pathlib import Path
from unittest import TestCase
from unittest.mock import Mock, call

PATH = Path(__file__).resolve().parents[1] / "scripts" / "smoke-tui-conpty.py"
SPEC = importlib.util.spec_from_file_location("smoke_tui_conpty", PATH)
SMOKE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SMOKE)


class ConptySmokeHarness(TestCase):
    def test_markers_can_span_chunks_without_reusing_previous_output(self):
        output = SMOKE.Output()
        output.chunks.put_nowait(b"noise off")
        output.chunks.put_nowait(b"line fixture and cancelled")
        output.expect(b"offline fixture")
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
                call.output.expect(b"offline fixture"),
                call.write(b"check windows\r"),
                call.output.expect(b"example"),
                call.write(b"\x03"),
                call.output.expect(b"cancelled"),
                call.resize(100, 30),
                call.write(b"another fixture\r"),
                call.output.expect(b"succeeded"),
                call.write(b"\x1b"),
                call.wait(5000),
            ],
        )
