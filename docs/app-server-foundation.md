# Local App Server handshake probe

Rejentt's App Server starts as an explicitly built Rust child process, not a
service, a required CLI dependency, or an execution engine. This probe performs
one initialization exchange and exits. It is not included in the CLI/TUI
packages and has no network listener, task access, provider access, or mutation
commands.

## Contract and transport

- The client writes one UTF-8 JSON object followed by LF on stdin. The payload
  bound is 4,096 bytes before LF. The server reads at most one extra byte to
  distinguish a valid boundary frame from overflow.
- The required request fields are a numeric `request_id`, a protocol
  `version`, and `method: "initialize"`. The two capability arrays are
  optional. The server returns a response on stdout and exits; EOF before any
  frame sends no response. Stdout is reserved for protocol data.
- Initialization reuses the neutral in-process frontend version. It grants no
  authority, and the result has an empty capability list because this transport
  does not implement any task operation yet. Required capabilities are rejected;
  optional capabilities do not enable anything.
- Errors are fixed codes. The server correlates valid envelopes by numeric
  request ID; malformed, oversize, and truncated frames have a null request ID.
  It neither echoes input nor attempts to recover the stream after an error.
- JSON lines keep the initial local exchange small and directly inspectable
  without an HTTP stack. This is a provisional handshake format, not a
  multi-client, stable public API. Task snapshots and metadata history are later
  work and must reuse the existing host-authorized projections.

## Run and verify

```sh
printf '%s\n' '{"request_id":1,"version":1,"method":"initialize"}' |
  cargo run --locked --no-default-features --features app-server --bin rejentt-app-server
cargo test --locked --no-default-features --features app-server --bin rejentt-app-server --test app_server
```

Direct CLI and TUI builds remain independently usable. No JavaScript runtime or
GUI is needed for the probe. The feature is opt-in and adds no dependencies.

## Separate read-only process fixture

`cargo test --locked --no-default-features --features app-server --test app_server_snapshot_fixture`
runs a non-installed child with its own synthetic TaskSession over the same
bounded frame transport. The host, not the request, binds a single task.
The fixture projects its real lifecycle snapshot without returning goals or
other tasks. It rejects a supplied task identifier, unsupported version, or
mutation request. This fixture does not enable a snapshot method on the
production handshake probe and does not read an existing workspace or session.

`cargo test --locked --no-default-features --features app-server --test app_server_history_fixture`
reads two bounded pages through the existing history projection in another
non-installed child. It keeps the acknowledgement cursor in that child and
checks ordered metadata with no gaps or duplicate positions across pages. The
fixture cannot select another task, accept a wire cursor or page size, or
modify state. Production still handles initialization only.

### Run the local probe example from source

Build the optional probe and the example together, then run the example
in the same Cargo output directory:

```sh
cargo build --locked --no-default-features --features app-server --bin rejentt-app-server --example app_server_probe
cargo run --locked --no-default-features --features app-server --example app_server_probe
```

The example only launches the trusted, co-built probe next to Cargo's
`examples` directory. It takes no arguments, does not search `PATH`, and
does not install the probe. Success requires one correlated initialize
reply with no task capabilities, stdout EOF, and a successful child
exit. It does not start a session, run a task, or open a network port.
