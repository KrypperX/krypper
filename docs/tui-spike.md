# Rejentt TUI preview and read-only viewers

Use `rejentt-tui --help` (or `-h`) to see the modes available on your platform
without taking over the terminal.

## Choose a mode

| What you want to do | Mode | Availability and limits |
| --- | --- | --- |
| Try the interface | `--take-terminal` | Linux, macOS, Windows. Scripted replies only; no model or workspace tool. |
| Read a saved CLI event stream | `--take-terminal --view-events-fd FD` | Linux and macOS. Uses a caller-supplied read-only descriptor for a regular file. |
| Follow a running CLI task | `--take-terminal --follow-events-fd FD` | Linux and macOS. Read-only; uses a caller-supplied nonblocking pipe. Exiting the viewer sends no cancellation request to the CLI task. |
| Inspect a saved task | `--inspect-checkpoint FILE` | Linux and macOS. Prints saved IDs and state without taking over the terminal or resuming. [Resume separately through the CLI](#saved-task-boundary). |
| Try a real local read | `--take-terminal --read-local WORKSPACE` | Linux and macOS. [The local pilot](#local-read-pilot) reads one workspace-relative path per submission without displaying file contents. It does not start a model or save a checkpoint. |
The TUI does not connect to a model itself. Provider examples below start the
normal CLI separately and only display its events in the TUI. The Windows
preview has automated ConPTY coverage; it does not provide the read-only event
viewers, checkpoint inspection, or local-read pilot.

The model composer is exercised only in the Rust test binary against a
synthetic loopback service, not through an installed TUI command. An address on
the same machine does not authenticate the service that receives a draft.
To run the isolated smoke, use the test executable reported by
`cargo test --locked --features tui --bin rejentt-tui --no-run` as the
first argument to `python3 -B scripts/smoke-tui-pty.py TEST_BINARY --local-model-pilot-only`.
The script binds the fixture before starting the test. The test executable
validates and retains that listener for its lifetime, so a launcher exit cannot
release the port underneath an in-flight test. It does not fall back to an
existing service. Run it with synthetic data only.

Run `rejentt-tui --version` to check the built package version without an
interactive terminal. It uses the same Cargo package version as
`rejentt --version`, not a Git revision or release channel.

Run the separate, opt-in binary from an interactive terminal:

```sh
cargo run --locked --features tui --bin rejentt-tui -- --take-terminal
```

Pass `--take-terminal` only in a standalone terminal you control, with its
normal screen and visible cursor. Do not launch it inside another program
that owns the same terminal display: the fixture does not detect or preserve
an enclosing application's alternate screen or hidden cursor. Without the
flag it exits before editing terminal state.

Type a short message and press Enter. Ctrl+O inserts a line break without
submitting; Shift+Enter does the same on terminals that send a distinct key
event. Left/Right move by visible character clusters, Home/End move within
the current draft line, and Backspace/Delete remove adjacent clusters.
Up/Down move between draft lines, keeping the preferred display column when
a shorter line temporarily clamps the caret. The
composer retains the existing 256-byte limit.
On Linux and macOS, pasting in a terminal that supports bracketed paste inserts
text into the idle preview draft without running it. Line endings become
newlines, tabs become spaces, and a paste that would exceed the draft limit or
contains other control characters is ignored as a whole. The preview does not
read the system clipboard; Windows and the read-only viewers are unchanged.
The preview streams scripted replies. New content follows at the bottom
unless you scroll back. **Page Up / Page Down** move one page; reaching the
latest page with Page Down resumes following. **Ctrl+Home / Ctrl+End** jump
to the first available or newest row without moving the draft caret. Plain
Home and End still edit the current draft line. The preview keeps the current
exchange and up to seven previous exchanges in memory. It marks when older
exchanges have been omitted. Neither drafts nor preview history are saved.

When idle in the preview or local-read pilot, press **Ctrl+P**, or type
`/help` and press Enter, to open the command palette. Typing `/` or the
start of `/help` shows the available command; Tab completes it without
opening the menu or submitting the draft. Other slash input is unchanged.
It searches only the
viewport commands available here: First reply and Latest reply. Up and Down
move the selection, Enter runs it, and Escape closes the palette without
submitting or changing an existing draft. The search box is separate from
the composer. Read-only viewers have their own controls and do not open it.

Ctrl+C cancels the current preview task; Escape exits when the palette is
closed. Short conversations
start at the top, and older rows scroll above the composer as the screen
fills. The composer stays near the bottom with a task-state line above it
when a task exists. At 64 columns by 16 rows or larger, the preview and both
read-only viewers leave one cell around each edge. Smaller terminals use the
full area and may hide secondary key hints.

A short heading appears before the first submission. Scripted replies are
not a product offline mode: the preview does not use a provider, model,
credentials, workspace tools, or a service. The normal `rejentt` binary
does not enable the TUI feature.

The Rejentt TUI layout is inspired by the OpenAI Codex CLI TUI: an open
transcript, a composer at the bottom, and live status near the composer.
Layout references: pinned Codex
[session header](https://github.com/openai/codex/blob/fad661242b21a739d24407d9053c4a2b91d2768b/codex-rs/tui/src/chatwidget/snapshots/codex_tui__chatwidget__tests__catalog_model_session_header_startup.snap),
[running-state view](https://github.com/openai/codex/blob/fad661242b21a739d24407d9053c4a2b91d2768b/codex-rs/tui/src/chatwidget/snapshots/codex_tui__chatwidget__tests__single_line_partial_answer_keeps_working_status.snap),
and [composer](https://github.com/openai/codex/blob/fad661242b21a739d24407d9053c4a2b91d2768b/codex-rs/tui/src/bottom_pane/chat_composer.rs).
The references are from the upstream
[Apache-2.0 project](https://github.com/openai/codex/blob/fad661242b21a739d24407d9053c4a2b91d2768b/LICENSE).
This is design attribution; no Codex source, runtime, or branding is included
in the Rejentt TUI. Ratatui and Crossterm are separate
MIT-licensed dependencies; a distributed TUI must retain applicable
third-party notices.

The terminal view consumes the shared frontend snapshot and typed events.
The fixture adapter owns its in-memory task, uses the existing TaskSession
for completion and cancellation, and delivers bounded metadata through the
existing history contract. It sends the terminal task outcome through the same
stream as text deltas using the existing authoritative task projection.
A terminal event is separate from reply text; subsequent text and duplicate
outcomes for that run are rejected. This preview does not send saved-pause
events or connect a model. The renderer has no execution authority.

The shared `JsonlEventReader` can read the regular CLI's existing event
format one record at a time with a caller-supplied byte limit. End of input
does not imply task success. The CLI integration test verifies that it can
receive events from a running headless task before the next turn finishes.

To open a **recorded** CLI event stream read-only on Linux or macOS, capture
the JSONL output of the usual CLI command. Pass the completed file on a
read-only descriptor from a terminal you control; the viewer never opens a
path. Use only a capture file you trust, not a device or pipe. These examples
create a fresh owner-only directory and file and remove them when the viewer
exits normally. Run from the repository root. The commands assume Cargo's
default local debug output; adjust both binary paths if using a different
target directory.

```sh
cargo build --locked --features tui --bin rejentt --bin rejentt-tui && (
  umask 077
  capture_dir=$(mktemp -d "${TMPDIR:-/tmp}/rejentt-capture.XXXXXXXX") || exit 1
  capture="$capture_dir/events.jsonl"
  trap 'rm -f "$capture"; rmdir "$capture_dir"' 0

  ./target/debug/rejentt task --no-config --json --task-outcome-events --max-actions 1 \
    --goal "Example" > "$capture"
  # At the action prompt, enter: complete done
  ./target/debug/rejentt-tui --take-terminal --view-events-fd 3 3<"$capture"
)
```

That command records task events and the outcome, not provider text. To
record text as well, set `PROVIDER` to `openai` (Responses), `xai` (Responses)
or `anthropic` (Messages), and set `MODEL` to an enabled model on that provider.
Export the matching key in your shell: `OPENAI_API_KEY`, `XAI_API_KEY`, or
`ANTHROPIC_API_KEY`, respectively. This example uses `--no-config`, so it does
not read credentials saved by setup. Use the binaries built above:

```sh
(
  umask 077
  capture_dir=$(mktemp -d "${TMPDIR:-/tmp}/rejentt-capture.XXXXXXXX") || exit 1
  capture="$capture_dir/events.jsonl"
  trap 'rm -f "$capture"; rmdir "$capture_dir"' 0

  ./target/debug/rejentt task --no-config --provider "${PROVIDER:?Set PROVIDER}" \
    --model "${MODEL:?Set MODEL}" --max-actions 1 \
    --goal "Give a brief reply, then complete without using workspace tools." \
    --json --task-outcome-events --stream-text-jsonl > "$capture"
  ./target/debug/rejentt-tui --take-terminal --view-events-fd 3 3<"$capture"
)
```

Only emitted provider text is recorded; a model may return an action with
no text. If you need to keep a capture after the viewer exits, use a private
directory and a new owner-only file from the start, not a pre-existing file
that might already be readable by others.

By default, a recorded capture must end with a complete JSONL record. If an
interrupted writer left a partial last line, add `--recover-incomplete-tail`
after the descriptor, for example
`rejentt-tui --take-terminal --view-events-fd 3 --recover-incomplete-tail 3<capture.jsonl`.
This read-only option validates every complete line using the usual size,
sequence and task-identity checks, and discards only the final unterminated
bytes. It marks the view as an incomplete capture (an `!` on very narrow
terminals) and does not infer a task outcome. It rejects a capture with no
complete records, an invalid complete record, or trailing bytes after a
recorded outcome. It does not modify the capture, recover missing data, or
resume the task.

For a complete JSONL capture, a wide terminal can show the last decision's
recorded token report beside, but independent of, the recorded outcome.
The producer must opt in with `--task-model-usage-events` on a supported
route. Only reported input/output/total counts are shown, including zero.
The viewer never fills missing counts, adds cached or reasoning subsets,
or treats these numbers as session totals. A narrower terminal can show
a shortened report such as `Last I:18 O:4 T:22` (input, output, total)
without rounding. In the recorded viewer, if the full status and every
known count do not fit, only the status is shown. Recovered incomplete
captures always leave counts hidden.

This viewer is not a live connection. It shows bounded recorded text in
arrival order, breaks between distinct text items, and reports the recorded
outcome independently, if one exists. Complete code blocks get
visual emphasis when they use at least three backticks or tildes and an
optional simple language label. The closing line uses the same character
and at least as many markers. Either marker line may start with up to three
spaces; the viewer preserves the original indentation. These are a subset of the
[CommonMark fence rules](https://spec.commonmark.org/0.31.2/#fenced-code-blocks).
Left-aligned reply headings with one to six `#` characters plus a space
get bold emphasis once the line is complete, except inside fenced code.
Markers and text stay visible and unchanged; this is not a Markdown parser
or a full syntax highlighter. In a completed block labeled `diff`, the viewer
colors lines beginning with `+` or `-` only in complete, unambiguous unified
diff hunks, and leaves the markers visible. This only styles reply text; it does not retrieve a workspace diff
or apply changes. The live viewer emphasizes these blocks only within
one reply item, after the closing line is complete. A typed invocation
outcome or clean end of the stream settles a valid final closing line even
without a newline. Activity rows and unfinished blocks stay plain. In both
read-only viewers, press `d` to hide or show completed diff example bodies.
The default is expanded. The shortcut row shows the next action, `d:hide`
or `d:show`, when it fits. A hidden body is replaced with `[Diff hidden]`;
fence markers, other text and the task status stay visible. The toggle is
local to the viewer and never modifies the source or runs an action.
Up / Down scroll one displayed row. Page Up / Page Down scroll one page;
Home / End jump to the first or last available rows. Escape returns to the
shell; Ctrl+C exits the viewer with status 130 without touching the capture.
The compact shortcut row writes Ctrl+C as `^C` when it fits.
When you scroll back in a recorded capture, a width change keeps the same
text line in view as it wraps again. End still follows the last available rows.
The viewer does not start,
cancel, approve, replay or resume anything, or show tool/process payloads.
The capture must be a complete regular file (up to 256 KiB and 1024 events,
with up to 4 KiB of displayable reply text). Invalid captures are rejected
before terminal takeover. Windows retains the existing interactive preview.

## Read-only live event pipe

The live timeline shows `[Turn changed]` when visible activity switches
between two valid turn IDs, without displaying the IDs or inferring an
invocation outcome. Recorded view behavior is unchanged.

On Linux or macOS, a local host may pass the existing CLI JSONL invocation
over an inherited pipe to `rejentt-tui --take-terminal --follow-events-fd FD`.
The host must retain control of the producer and its input, set its pipe's
read end nonblocking before handing it to the viewer, and leave the viewer
as the only reader without changing the flags. The FD must be at least 3.
The viewer never changes the
descriptor's flags or starts a producer. Keep terminal input and output
separate from the pipe; Windows does not provide this mode yet.

The screen shows bounded text and an indicator when task activity arrives.
With the CLI's opt-in `--json --task-start-event`, the viewer can show
`Task running` before the first provider decision or action returns.
On an eligible producer route, adding `--task-model-usage-events` lets the
live viewer display the latest final token report for the observed turn as
it arrives. With both flags, the CLI announces the start of each continued
turn in the same invocation before sending that turn's report. The row keeps
the task status first and shows only provider-reported counts. On a narrow
terminal, the live viewer can shorten the status to keep the exact report,
for example `Running | Last I:18 O:4 T:22` at 32 columns. If the shorter
status and every reported count still do not fit, the status takes
precedence. New-turn activity with no matching start clears the prior report
without enabling a new one. Disconnecting without an outcome also clears
the report. The viewer does not count tokens while the provider generates a
reply, accumulate a session total, or change the launcher defaults.
A file-read event can display the fixed label `Activity: file read`, even when
the same batch also reports a continuation. Each file or range read also
adds a fixed `[File read]` line in arrival order among live reply text.
File creation and text replacement add fixed `[File created]` and
`[Text replaced]` lines without showing a diff. Text and recursive text
searches add a fixed `[Text search]` line without showing the query, matches,
or whether any matches were found. Directory creation and listing add fixed
`[Directory created]` and `[Directory listed]` lines without showing a path or
entries. Process completion and offline read-only
execution completion add a fixed `[Process finished]` line, not an exit code,
a success statement or raw output. A completed Cargo test adds
`[Cargo test finished]` without showing test output or implying that the test
passed. A failed action adds a fixed `[Action failed]`
line without revealing its diagnostic or implying the final task outcome.
The fixed `[Action budget exhausted]` line likewise describes activity, not
the final outcome. While the task is still in progress, the latest action warning
also appears in the live status row, even while reading older lines. An observed
invocation outcome still takes precedence. Continuation markers do not add lines,
and other actions retain the generic status-only label. The panel does not show paths, arguments, or tool-call IDs.
On very short terminals the read-only view hides the title and then the
shortcut row to preserve the outcome and as much reply space as possible.
Escape still works even if its hint is hidden. Ctrl+C exits the live viewer
with status 130; it does not cancel the host-owned CLI task. The host still
needs to drain the event stream as shown above.
The live timeline follows the latest content. Up or Page Up holds an earlier
reading position while more text arrives; Down or Page Down at the bottom
resumes following. Home jumps to the first available row and holds it. End jumps to
the latest rows and resumes following. When there are newer rows below the
viewport, both viewers show `End: latest` if the shortcut row has room. A
recorded capture still opens at the beginning. The live viewer
does not show raw tool output or act on events. A running task transition can
show `Task running` before any activity, while a terminal transition by itself
shows `Awaiting task outcome`. The outcome is shown only if it is received.
For example, `Outcome: paused` reports that the CLI saved a pause; it
does not resume the task. EOF without an outcome leaves it unknown. The viewer handles one invocation, at most 1,024 events
of 16 KiB each and up to 4 KiB of reply text plus one fixed activity label
per eligible event. If a reply fragment would exceed that limit, the live
viewer keeps the whole prefix already displayed, omits that fragment and any
later text, and inserts one `[More text omitted]` line. Validated
activity and outcome events still appear. Recorded captures still reject
over-limit replies; malformed or oversized frames stop the view without
showing raw input. Escape exits the viewer
without sending a task command. If the task should continue after the viewer
closes, do not give the viewer the producer's only output reader: a broken
pipe can interrupt CLI output delivery and prevent a subsequent turn. Keep
the CLI output reader in the host and relay to a separate nonblocking viewer
pipe. On viewer close or backpressure, detach that relay and keep draining
the producer until it finishes. The viewer does not supply this relay or
change the CLI's existing behavior when its output is disconnected.

To start and follow one explicitly configured CLI task without setting up
descriptors by hand, run the optional source-checkout helper from a standalone
Linux or macOS terminal. Replace the provider and model with a route you have
already configured. Set `WORKSPACE` to an existing absolute path to a
disposable workspace for the first try:

```sh
python3 scripts/follow-cli-task.py \
  --cli "$PWD/target/debug/rejentt" --tui "$PWD/target/debug/rejentt-tui" \
  --workspace "$WORKSPACE" --provider "$PROVIDER" --model "$MODEL" \
  --goal "Finish with a short reply without editing any files."
```

Add `--task-model-usage-events` to that helper command to show final
provider-reported counts when they fit next to the status. Use an explicit
built-in Ollama or OpenAI-compatible provider and model. For Ollama, this
view uses the input and output counts from a completed
[chat response](https://docs.ollama.com/api/chat); missing values and the
unreported total remain unknown. The CLI rejects unsupported routes. The helper
does not substitute another model or rerun the task. If it exits with a missing
outcome, check the task state or saved
checkpoint before retrying: a delivery error does not mean the task did not run.

The helper waits up to five seconds for a compatible viewer to draw its first
frame. If the viewer fails to initialize or does not confirm readiness, the CLI
task does not start. Once ready, the helper starts a normal model-backed CLI
task in its existing Ask permission mode. It does not feed interactive
approvals, grant extra permissions, accept manual input or add credentials. The viewer is read-only; the CLI task is not.
Escape or Ctrl+C in the viewer restores the terminal and detaches the display.
A terminal hangup sent to the launcher instead stops its child processes.
The helper keeps draining a detached task and waits for its exit; use the normal CLI
for interactive use, cancellation or diagnostics. The helper reports runtime
errors after cleanup when stderr can accept them; an unread diagnostic stream
does not keep the task host alive. A frame that cannot be
forwarded atomically, or a full viewer pipe, ends the display without stopping
the CLI. This helper uses Python 3 and does not change installed binaries.

With both binaries built as above, the native smoke uses a real local CLI
and proves both that the view displays activity before the CLI finishes and
that the host can keep draining after the view closes. It returns the CLI's
success or failure separately without exposing the provider's raw diagnostics.
It also confirms no task starts if terminal setup is refused. A separate case
uses a credential-free loopback Ollama protocol
fixture: the CLI invokes a read and completes, and the viewer shows the fixed
read label and explicit task outcome without showing the file path or contents.
When the fixture instead returns an HTTP error after that read, the viewer
retains the read activity and displays failure without the provider diagnostic.
For a separate check of the real CLI-to-viewer token path from a source
checkout, run the opt-in case below on Linux or macOS. It needs
`127.0.0.1:11434` free, because that is the built-in provider's local port.
It exits without launching the CLI if it cannot bind the port, and does not use
a running Ollama service, credentials, or model downloads.

```sh
python3 -B scripts/smoke-tui-pty.py target/debug/rejentt-tui \
  --cli-binary target/debug/rejentt --builtin-ollama-usage-only
```

The fixture holds the reply until the viewer shows the task running without
token counts. It then verifies exact input and output (including zero), no
inferred total, a successful outcome, and terminal restoration. This is a
read-only viewer rehearsal with a synthetic provider, not an interactive TUI
chat or a live model test.

This does not test streamed provider text or connecting a model from the TUI. It also checks that the viewer shows a real saved pause without
modifying the checkpoint:

```sh
python3 scripts/smoke-tui-pty.py target/debug/rejentt-tui --cli-binary target/debug/rejentt
```

## Saved-task boundary

The interactive fixture still does not save or resume tasks. To copy the
session ID, task ID and recorded state of a single existing checkpoint, run
the separate read-only mode from the checkpoint's original workspace on Linux
or macOS:

```sh
cargo run --locked --features tui --bin rejentt-tui -- --inspect-checkpoint /path/to/checkpoint.json
```

Do not combine this with `--take-terminal`. The command prints only the saved
summary and exits without changing the terminal or checkpoint. It opens only
the explicitly selected file and never starts a provider or replays actions.
A recorded running state does not mean a worker is running. No checkpoint is
created on Escape. Keep the checkpoint file: a displayed ID is for reference,
not an argument to resume. To continue a saved, resumable task explicitly,
follow the [CLI checkpoint and resume guide](CLI_REFERENCE.md#pause-and-resume-a-task)
using `rejentt task --resume <checkpoint-file> --max-actions N`. The CLI starts
a new turn without replaying earlier workspace actions. This checkpoint mode
is unavailable on Windows; the interactive scripted preview is separate.

## Return to the CLI without the TUI

The TUI is a separate opt-in binary, not a replacement for `rejentt`. To
return to the regular CLI, exit the TUI with Escape and use the existing
`rejentt` binary. For a source checkout, verify the renderer-free path without
building the TUI:

```sh
cargo build --locked --no-default-features --bin rejentt
cargo run --locked --no-default-features --bin rejentt -- --help
```

No adapter removal, checkout rollback, or configuration reset is needed.
Keep existing CLI configuration, credentials, workspace files, and checkpoint
files in place. A draft in the scripted preview is not a saved session and
will not transfer to the CLI. For a real saved task, resume only via the
[CLI checkpoint guide](CLI_REFERENCE.md#pause-and-resume-a-task) when you
intend to continue it; neither exiting the viewer nor reading a checkpoint
resumes it. If a live viewer was attached, detach it without interrupting the
producer's output; the host must already be draining the CLI as described in
[Read-only live event pipe](#read-only-live-event-pipe).

A renderer-free consumer can use the
[headless task-view example](../examples/headless_task_view.rs) after its
dependencies are cached:

```sh
cargo run --locked --offline --no-default-features --example headless_task_view
```

This example exercises the shared read-only contract, not the TUI or a live
provider. Re-enable the optional TUI by building with `--features tui` again;
the regular CLI command, configuration and checkpoint format do not change.

## Verification

Linux CI also keeps a copy of the default CLI before enabling the TUI. The
checkpoint test saves with the opt-in build, inspects the checkpoint without
writing it, and resumes the same task with that separate default CLI. It
checks that the resumed turn does not replay the earlier file effect. A separate
test uses an isolated home directory to check that a saved permission preference
is unchanged after TUI inspection and still reads correctly in the default CLI.
This tests a same-revision build switch, not compatibility across releases,
credential migration, or persistence of unsent TUI drafts.

The default CLI does not pull in Ratatui or Crossterm. The existing Verify
matrix checks both dependency graphs on each host. To repeat locally from
the repository root, run:

```sh
python scripts/check-tui-dependency-boundary.py
```

Run the adapter, in-memory rendering, and checkpoint command tests:

```sh
cargo test --locked --features tui --bin rejentt-tui --test tui_checkpoint
```

To exercise a real pseudo-terminal on Linux or macOS with Python 3.11 or newer:

```sh
cargo build --locked --features tui --bin rejentt-tui
python3 scripts/smoke-tui-pty.py target/debug/rejentt-tui
```

This checks streamed text, cancellation, completion and terminal-mode
restoration on Unix. A separate 32-column, 9-row Unix PTY checks that idle,
running, cancellation and success stay visible and Escape restores terminal
mode. The Windows runner separately exercises the native
pseudoconsole with Python 3.11 or newer and a Windows version that supports
ConPTY:

```powershell
cargo build --locked --features tui --bin rejentt-tui
python scripts/smoke-tui-conpty.py target/debug/rejentt-tui.exe
```

The Windows fixture checks startup, streaming, Ctrl+C cancellation, resize,
a second successful turn and exit after Escape. A fresh 32-column, 9-row
pseudoconsole checks that idle, running, success and cancellation remain visible
at compact width before exiting. A separate compact session shrinks from nine
rows to five and back, inserting text at the existing caret after each resize
without submitting the draft. The Windows fixtures compare the original and
returned console input modes, including an echo-disabled mode. This does not
verify display restoration inside an existing interactive Windows console.
Layout, interaction and
recovery coverage beyond these offline fixtures is not implied. Escape
allows normal terminal cleanup. On Unix the launcher must leave the handled
shutdown signals unblocked; the spike rejects a blocked signal before changing
terminal state. External SIGHUP, SIGTERM, SIGINT and SIGQUIT also request cleanup and exit with status 128 plus the signal number
when cleanup succeeds. If the terminal has already disconnected, restoration
can still fail. If the launcher sends a catchable job-control stop signal
(SIGTSTP, SIGTTIN or SIGTTOU) while the TUI still owns the terminal, the same
cleanup-and-exit path runs instead of suspending. The launcher must not
reassign the terminal before that exit; background terminal access and
suspend/resume are not supported. Typing Ctrl+C inside the TUI still cancels
only its current task. The Unix implementation restores keyboard input first
and uses a separate nonblocking terminal writer. It briefly retries a
temporarily full output queue; if a write cannot make progress, the fixture
exits with an error instead of waiting indefinitely. The display may not accept
restoration commands or the diagnostic. Redirected error output
is best-effort: a reader that stops draining cannot block exit. An
uncatchable stop or kill (SIGSTOP or SIGKILL) still bypasses cleanup. If a Unix
shell remains in a broken terminal mode, run `reset` from that terminal.

For a local Linux performance spot check, explicitly use the release binary:

```sh
cargo build --release --locked --features tui --bin rejentt-tui
python3 scripts/smoke-tui-pty.py target/release/rejentt-tui --measure-linux
```

The opt-in run reports three separate 80×24 samples: the scripted preview,
the open live viewer with no events or CLI producer, and the local-read pilot
before any path is submitted. No model is started. First draw is the time
from process launch until the first expected screen text. For the local-read
pilot, the idle sample starts after its hints and composer cursor are visible.
The two-second CPU/RSS sample uses Linux `/proc`; reported ticks are coarse
observations, not proof that no CPU work occurred. Normal CI smoke does not
run the measurement.

On Debian x86_64 with Rust 1.89, a local run of the scripted preview drew
its first frame in 2.1 ms, used about 1.8 MiB of resident memory while idle,
and consumed no measurable CPU ticks in a two-second idle sample. The
unstripped release binary was 1,074,440 bytes.
These measurements describe the fixture on that host, not performance
guarantees or results on macOS or Windows.

## Local read pilot

With the `tui` feature, the internal frontend integration can call
`rejentt::cli::run_tui_local_read` on Linux and macOS with an absolute workspace
selected before entering the terminal, and a bounded, relative UTF-8 path. The
captured directory identity is reused instead of reopening a replacement path.
The adapter runs one workspace
read through the usual CLI task owner and permission boundary. It passes only
metadata-only task history and the terminal outcome over the existing event
format, not file contents, CLI logs, or provider calls. Validation failures
before a task starts may produce no events. On Windows the host seam reports
unsupported rather than attempting an unconfined read.

Open the pilot with `rejentt-tui --take-terminal --read-local WORKSPACE`,
where `WORKSPACE` is an absolute path to a directory you choose. Type one
workspace-relative file path and press Enter. The local UI displays only
metadata and the actual task outcome, not file contents. A read or action
failure can appear in the timeline while the worker is still running, without
implying a successful or failed invocation. A multiline or invalid path is
not submitted and the draft remains available for editing.
Only one local read can run at a time. A small dot pulses beside `running`
after the task host reports that it started. Set
`REJENTT_TUI_REDUCED_MOTION=1` to keep the status static. The dot is not
shown while starting, after a cancellation request, or after completion.
Ctrl+C requests cancellation at the next safe task boundary; it does not interrupt a filesystem call that is
already blocked. The status row shows `cancelling` while the request is
pending, even when the transcript is scrolled back. It reports `cancelled`
only after the host records that outcome.
Esc exits and restores the terminal without waiting for an in-flight read to
return and is not a cancellation request. This pilot does not provide model
requests or checkpoint resume. The scripted preview and read-only viewers do
not submit work.

### Try the local pilot in a disposable workspace

Use a Linux or macOS terminal and a development build with the `tui`
feature. Run this block from the repository root with Cargo's default target directory.
If any setup step fails, stop and fix the error before continuing:

```sh
cargo build --locked --features tui --bin rejentt --bin rejentt-tui &&
bin_dir="$(pwd -P)/target/debug" &&
pilot="$(mktemp -d)" &&
test -n "$pilot" &&
pilot="$(cd "$pilot" && pwd -P)" &&
printf '%s\n' 'Synthetic pilot text' > "$pilot/sample.txt" &&
"$bin_dir/rejentt-tui" --take-terminal --read-local "$pilot"
```

1. Submit `sample.txt`. Check for `[File read]` and `succeeded`, not the
   contents of the file.
2. Submit `missing.txt`. Check for `[Action failed]` and `failed`. Submit
   `sample.txt` again: the new read should succeed and the earlier failure
   should remain in the conversation.
3. Shrink the terminal until earlier turns scroll off, then use **Page Up /
   Page Down** to review them. Press **Esc** and confirm the shell accepts
   typing again. These steps exercise real local work, not the scripted
   preview or a model.

The local read pilot does not create a checkpoint. To try a **separate**
caller-directed CLI task and its checkpoint handoff, run the following in the
same shell after the pilot exits successfully. This uses the temporary
workspace without loading user configuration or selecting a model:

```sh
(
  set -e
  test -n "$pilot"
  cd "$pilot"
  printf '%s\n' 'read sample.txt' 'continue' |
    "$bin_dir/rejentt" task --no-config --permission-mode ask \
      --goal 'Verify a saved local turn' --max-actions 3 --checkpoint-out saved.json
  "$bin_dir/rejentt-tui" --inspect-checkpoint saved.json
  printf '%s\n' 'complete' |
    "$bin_dir/rejentt" task --no-config --permission-mode ask \
      --resume saved.json --max-actions 2
)
```

Expect a saved pause from the first CLI command, a recorded session/task
summary from the read-only inspection, and completion only after the explicit
CLI resume. Resume starts a new turn; it does not rerun the earlier read.
The file, not the displayed ID, is the resume argument. This drill does not
verify a live model, interactive approvals, or Windows local workspace access.
