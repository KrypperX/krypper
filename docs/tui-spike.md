# Offline TUI integration spike

Run the separate, opt-in binary from an interactive terminal:

```sh
cargo run --locked --features tui --bin krypper-tui -- --take-terminal
```

Pass `--take-terminal` only in a standalone terminal you control, with its
normal screen and visible cursor. Do not launch it inside another program
that owns the same terminal display: the fixture does not detect or preserve
an enclosing application's alternate screen or hidden cursor. Without the
flag it exits before editing terminal state.

Type a short message and press Enter. The fixture displays scripted text as
incremental events; Ctrl+C cancels the task, and Escape exits. The message
stays in the view. No provider, model, credentials, workspace action, or
service is used. The normal `krypper` binary does not enable the TUI feature.

The prototype draws inspiration from Codex TUI's separate
[composer](https://github.com/openai/codex/blob/fad661242b21a739d24407d9053c4a2b91d2768b/codex-rs/tui/src/bottom_pane/mod.rs)
and [conversation viewport](https://github.com/openai/codex/blob/fad661242b21a739d24407d9053c4a2b91d2768b/codex-rs/tui/src/transcript_view.rs).
No Codex source or runtime is included. Ratatui and Crossterm are separate
MIT-licensed dependencies; a distributed TUI must retain applicable
third-party notices.

The terminal view consumes the shared frontend snapshot and typed events.
The fixture adapter owns its in-memory task, uses the existing TaskSession
for completion and cancellation, and delivers bounded metadata through the
existing history contract. The renderer has no execution authority.

Run the adapter and in-memory rendering tests everywhere:

```sh
cargo test --locked --features tui --bin krypper-tui
```

To exercise a real pseudo-terminal on Linux or macOS:

```sh
cargo build --locked --features tui --bin krypper-tui
python3 scripts/smoke-tui-pty.py target/debug/krypper-tui
```

This checks streamed text, cancellation, completion and terminal-mode
restoration. It does not test a native Windows console; the Windows runner's
in-memory tests alone are not console acceptance. Layout, interaction and
recovery coverage beyond this offline fixture is not implied. Escape
allows normal terminal cleanup. On Unix, SIGTERM also restores the terminal
while idle or streaming and returns exit status 143 when cleanup succeeds.
If cleanup fails, the executable reports the error and exits unsuccessfully.
An uncatchable kill such as SIGKILL still bypasses cleanup. If a Unix shell
remains in a broken terminal mode, run `reset` from that terminal.

For a local Linux performance spot check, explicitly use the release binary:

```sh
cargo build --release --locked --features tui --bin krypper-tui
python3 scripts/smoke-tui-pty.py target/release/krypper-tui --measure-linux
```

On Debian x86_64 with Rust 1.89, a local run of the offline fixture drew
its first frame in 2.1 ms, used about 1.8 MiB of resident memory while idle,
and consumed no measurable CPU ticks in a two-second idle sample. The
unstripped release binary was 1,074,440 bytes.
These measurements describe the fixture on that host, not performance
guarantees or results on macOS or Windows.
