# Gated real-sandbox host fixtures (#219 PR 11)

> Ordinary CI does **not** claim host-level confinement. These fixtures are local host evidence
> only, and they are opt-in twice over. This document states exactly what they verify and what
> remains unproven by required GitHub Verify.

## Why they are separated

Required CI (`cargo test --all-targets --locked`) runs on a generic runner with no
`/usr/bin/bwrap`, no delegated cgroup v2 subtree and no user systemd manager. A green CI run
therefore proves the request/authorization/dispatch contracts and typed failures, never that a
child process was actually namespace-isolated. Mixing both kinds of evidence in one suite is what
lets a green check be misread as confinement.

PR 11 puts the real-sandbox evidence in `src/tools/process/host_fixtures/`, one fixture per
boundary, behind a second gate on top of `#[ignore]`.

## The two gates

1. `#[ignore]` — ordinary `cargo test` never runs them.
2. `REJENTT_REAL_SANDBOX=1` — the fixture returns early and prints one `SKIP` line unless the
   operator sets exactly `1`. Presence of the variable is not enough.

Setting the gate is a claim about the host, so the gate then probes every prerequisite and
**fails** when one is missing rather than skipping:

| Prerequisite | Probe |
| --- | --- |
| Linux | `cfg!(target_os = "linux")` |
| Not root | `geteuid() != 0` |
| Bubblewrap | `/usr/bin/bwrap` exists |
| Unified cgroup v2 | `/sys/fs/cgroup/cgroup.controllers` is readable |
| User systemd manager | `/run/user/<uid>/systemd/private` exists |

The existence check does not validate Bubblewrap's version or option support. The fixed command
requires Bubblewrap 0.10.0 or a compatible build that accepts all options it uses, including
`--ro-bind-fd`. The product readiness probe runs the exact command before starting Cargo and fails
setup if the installed build rejects an option; ordinary CI does not establish host compatibility.

`REJENTT_TEST_TOOLCHAIN` and `REJENTT_TEST_REGISTRY` must also point at preprovisioned
directories; `OfflineCargoPolicy::new` validates that `bin/cargo` and `bin/rustc` are real ELF
executables. The toolchain must also supply any native compiler/linker needed by a fixture
workspace (for example, `cc`) under its `bin/` directory, or that executable must be available
in `/usr/bin` or `/bin`, which are the only system directories in the sandbox's fixed `PATH`.
Host-only `PATH` entries are not forwarded into the sandbox, and the gate does not probe linker
availability. These variables configure the test harness only. They are never product request
fields and are never forwarded into the sandbox.

The isolated-loopback profile launches stock `/usr/bin/bwrap --unshare-net` directly,
with no-new-privileges set before exec. Bubblewrap configures loopback in its new network
namespace. The inner runner then verifies a different namespace from the supervisor's
captured device/inode identity, only `lo` up with `127.0.0.1` and `::1`, no usable default
routes, a non-root identity, NNP, active seccomp filtering, and empty effective/permitted/inheritable capabilities.
Verification is read-only and completes before Landlock status, acknowledgement, or payload.
Linux's unreachable IPv6 `::/0` null route with `RTF_REJECT` is allowed.

The fixture checks the network namespace that the stock Bubblewrap launch creates;
it requires only loopback and no usable default route before the runner acknowledges
the setup or starts the payload. Host policy must permit the stock rootless Bubblewrap
operation and IPv6 loopback; preserve host protections when diagnosing failures.

## Running them

Build both Product binaries first so the fixed sibling runner is available beside the main
application binary:

```bash
cargo build --bins --locked
```

Runner discovery first opens the immediate sibling using `O_NOFOLLOW` and validates an
executable ELF file. Only a missing sibling permits fallback: Cargo's `deps/` layout uses
its parent profile directory; Cargo 1.100's exact
`<profile>/build/rejentt/<16 lowercase hex>/out/rejentt-<same hash>` layout uses
`<profile>/rejentt-sandbox-runner`. A present invalid sibling is terminal. No environment,
`PATH`, directory enumeration or general ancestor search supplies the runner. A separately
configured Cargo build directory is unsupported and fails closed; use the default build
directory for these fixtures. Building the binaries first is still required.


```bash
REJENTT_REAL_SANDBOX=1 \
REJENTT_TEST_TOOLCHAIN=/opt/rust-toolchain \
REJENTT_TEST_REGISTRY=/opt/cargo-registry \
cargo test --locked --offline --lib real_ -- --ignored --nocapture --test-threads=1
```

`--test-threads=1` is required: the supervisor holds one exclusive host lease, so concurrent
invocations would contend for the same host resource.

## What each fixture proves

| Fixture | Boundary |
| --- | --- |
| `real_sandbox_host_reports_supported_prerequisites` | The host really provides all five required host primitives (printed per run); Landlock support is optional and is reported per run. |
| `real_sandbox_isolation_blocks_host_paths_and_namespaces` | A workspace symlink to an outside canary is unreadable and unwritable; `/home` and `/run/user` are absent; cwd is `/workspace`; `NSpid` has a single entry; host-side create-new canaries confirm all three mount sources are writable before launch; `/proc/self/fd` is inspected and writes through mount source descriptors 200–202 are denied. |
| `real_sandbox_environment_and_network_carry_no_host_secrets` | Parent-provided `GITHUB_TOKEN` and a per-run secret canary are absent inside; a live host loopback listener is unreachable inside and still reachable outside. |
| `real_sandbox_cleanup_releases_state_for_the_next_run` | Cleanup is confirmed, no recovery hold is raised, and an immediately following run is not degraded. |
| `real_sandbox_captured_workspace_path_swap_uses_pinned_root_or_fails_closed` | Replaces the captured workspace pathname with a symlink to a distinct canary root before launch; execution uses the captured directory or fails before tests, and the outside canary remains unchanged. |
| `real_sandbox_caller_crash_retains_and_recovers_execution_lease` | Kills the Product test caller after its selected payload starts; observes that the selected payload exits while the transient systemd service remains active and its cgroup remains populated; verifies the durable receipt and service/cgroup identity; a new call reports unknown with cleanup unconfirmed and a recovery hold without stopping that service; then a fresh call succeeds after the fixture-owned service is stopped and its cgroup is empty. |
| `real_offline_cargo_behavior_is_preserved_through_the_harness` | The registered profile still runs through `WorkspacePlan` and Harness with a literal filter: the selected test executes, the unrelated test is filtered. |
| `real_sandbox_syscall_filter_covers_cargo_payload_and_descendant` | After checking the host does not already return `EPERM` for the probes, Cargo and an exec'd test descendant can call `getpid` and use `AF_UNIX`; `io_uring_enter` and `AF_VSOCK` socket calls return `EPERM`; x86_64 also checks tagged x32 and reserved syscall handling. Cargo succeeds and the supervisor confirms cleanup. |
| `real_sandbox_landlock_limits_writes_and_reaches_descendants` | Requires a supported Landlock ABI. Confirms the writable Bubblewrap `/tmp` tmpfs is Landlock-restricted, profile scratch directories remain writable, an unlisted `/tmp` path is denied, descendants inherit the denial, subprocesses can redirect output to the private `/dev/null`, and result evidence reports `applied`. |
| `real_sandbox_limits_and_cancellation_stay_bounded` | Zero matches, nonzero exit, wall timeout, output ceiling, CPU/memory/process ceilings and cancellation all return their typed outcome with confirmed cleanup. |
| `real_offline_read_only_exec_preserves_nested_cwd_and_confinement` | Exercises the exact permission prompt, one-shot grant and Harness dispatch. Direct Cargo requests launch with cwd `crates/member` and `.` (workspace root), covering both the nested-cwd FD 207 mount and the root route; the payload verifies workspace visibility, workspace-relative parents, FD hygiene, no-new-privileges, empty effective capabilities, PID namespace state, hidden host paths, offline network, read-only workspace, and seccomp denial in an exec descendant. |
| `real_offline_read_only_exec_limits_cancellation_and_cleanup` | Runs a permitted direct Cargo argv that exceeds the output ceiling, then authorizes one exact request and cancels its held policy during execution; checks the typed outcomes, confirmed cleanup and no recovery hold. |
| `real_bounded_workspace_writes_are_disposable_and_setup_fails_closed` | Exercises the distinct exact one-shot approval and Harness dispatch. A Cargo test reads the copied source, proves the lower source mount is unreadable, writes and reads a private copy file, and confirms an out-of-scope `/tmp` write is denied. The host workspace stays unchanged, applied evidence includes the snapshot and Landlock controls, and an over-quota snapshot fails before payload execution with confirmed cleanup and no recovery hold. |
| `real_isolated_loopback_is_namespace_local_and_has_no_external_route` | Uses the exact isolated-loopback one-shot grant and direct Cargo argv. Compares observed payload UID/GID against an offline-profile run and the invoking non-root host user. An exec descendant repeats confinement assertions. Namespace-creation probes fork single-thread children so libtest threading cannot produce a misleading `EINVAL`; user-namespace denial accepts `EPERM` or the `ENOSPC` from Bubblewrap's namespace-local limit. The payload proves its network namespace differs from the host; IPv4/IPv6 TCP and UDP work on namespace-local loopback; IPv4/IPv6 host TCP and UDP canaries are unreachable inside but reachable before and after outside; a workspace pathname Unix socket is reachable on the host but denied in the payload; datagram and raw AF_UNIX socket pairs are denied, and a host pathname datagram canary that is reachable by `sendto` and by a redirected pair end receives nothing from the payload, including through an allowed seqpacket pair; no AF_UNIX socket descriptor reaches the payload; only `lo` is present; usable IPv4/IPv6 default routes are absent; NNP is set; CapEff, CapPrm and CapInh are zero; and further user, network, mount, PID, IPC, UTS or cgroup namespace creation plus joining the current network namespace are denied. This is evidence for only the host and kernel where it runs. |
| `real_managed_connect_routes_one_public_destination_and_blocks_bypass` | Requires working host IPv4 and IPv6 routes to `example.com:443`. Uses the exact one-shot destination grant, confirms a distinct network namespace, verifies one HTTP CONNECT reaches the public endpoint, rejects a different hostname and port, clears proxy variables, and checks direct IPv4/IPv6 TCP plus DNS/UDP bypass attempts fail. Separately checks applied payload Landlock, broker seccomp, broker no-filesystem-access Landlock, proxy setup evidence and confirmed cgroup cleanup after Cargo and its test descendant exit. It sends no TLS or application request bytes and establishes evidence only for the tested host and kernel. |


The C3 fixtures require the same host prerequisites and pinned toolchain/registry above, with the
locked `libc` 0.2.191 crate available in the offline registry. The confinement fixture also needs
a reachable host loopback canary and a host ptrace baseline that does not already return `EPERM`;
otherwise it cannot attribute the denial to the sandbox policy. Run only these fixtures with:

```bash
REJENTT_REAL_SANDBOX=1 \
REJENTT_TEST_TOOLCHAIN=/opt/rust-toolchain \
REJENTT_TEST_REGISTRY=/opt/cargo-registry \
cargo test --locked --lib real_offline_read_only_exec -- --ignored --nocapture --test-threads=1
```

The isolated-loopback fixture additionally requires rootless user+network namespace creation,
IPv4 and IPv6 loopback support, and reachable host TCP/UDP loopback sockets for its canaries. It
fails after opt-in if any required setup or behavior is unavailable; ordinary CI does not run it.
Run it alone with:

```bash
REJENTT_REAL_SANDBOX=1 \
REJENTT_TEST_TOOLCHAIN=/opt/rust-toolchain \
REJENTT_TEST_REGISTRY=/opt/cargo-registry \
cargo test --locked --offline --lib real_isolated_loopback -- --ignored --nocapture --test-threads=1
```

The managed-CONNECT fixture also requires public IPv4 and IPv6 connectivity from the host to
`example.com:443` so it can establish a working baseline before checking the isolated payload.
The test only opens and closes an HTTP CONNECT tunnel; it sends no TLS handshake or application
request bytes. Host firewall or DNS policy that prevents this baseline makes the fixture
inconclusive rather than evidence that the sandbox blocked the route. Run it alone with:

```bash
REJENTT_REAL_SANDBOX=1 \
REJENTT_TEST_TOOLCHAIN=/opt/rust-toolchain \
REJENTT_TEST_REGISTRY=/opt/cargo-registry \
cargo test --locked --lib real_managed_connect -- --ignored --nocapture --test-threads=1
```

These results describe the one provisioned host, kernel and Bubblewrap build where they ran.
Ordinary CI checks the typed request, authorization, generated command and failure handling; it
does not run payload-controlled code or prove host namespace, seccomp, descriptor or filesystem
enforcement. No C4 umbrella completion is claimed by these C3 fixtures.

The caller-crash fixture requires an isolated run with no pre-existing cleanup receipt and no
concurrent Rejentt sandbox execution. The retained cleanup state is the durable receipt plus the
active transient systemd unit and cgroup; that state lets a later caller detect uncertain cleanup
after the original caller dies. The fixture validates the receipt's UUID, systemd unit and cgroup
against systemd before stopping only that fixture-owned unit. It leaves the receipt for Product's
normal recovery path to reconcile.

Nothing in this module grants authority, adds a profile, changes the CLI, or weakens the fixed
policy. A failing fixture is a host or product regression, never something to skip.

## What is still unproven

Ordinary CI cannot establish: Bubblewrap flag semantics, in-payload namespace behaviour,
`pre_exec` cgroup attachment, seccomp descriptor propagation and kernel enforcement, Landlock
write enforcement, ambient descriptor hygiene beyond the explicit mount-source probes, or
delegated-subtree checks. The caller-crash fixture covers payload termination and receipt-based
recovery holds for its tested caller/service path on the host where it ran; other crash points
and host configurations remain unproven. The
Landlock fixture specifically requires a supported ABI; its absence does not make the optional
control report `applied`. macOS and Windows behaviour is unknown; Linux architectures outside the
fixed profile fail before workspace code can launch.

The fixed syscall filter is defense in depth alongside the private namespaces, read-only mounts,
offline or isolated network namespace and cgroup limits. It denies a small immutable set of sensitive calls
and the vsock domain; the isolated-loopback and managed-CONNECT payload variants deny new pathname-capable
`socket(AF_UNIX, ...)` sockets while allowing only stream and seqpacket `socketpair(AF_UNIX, ...)`
communication. The managed broker receives its control socket before a separate filter is installed
and cannot create new Unix sockets. These filters do not replace filesystem confinement or make
arbitrary syscalls safe.
Ordinary CI evaluates the generated BPF policy and Bubblewrap command construction, but cannot establish
that the host Bubblewrap version accepts the descriptor or that the kernel enforces the filter.

### Draft-only disposable workspace profile

The disposable profile is not enabled for ordinary Product calls. On a compatible Linux host,
the fixture-only feature plus both exact environment opt-ins stage the same typed approval,
TaskSession gate, Bubblewrap command, trusted runner and cgroup supervisor for the behavioral
test. The host also needs a working Landlock ABI supported by the runner (currently 3 through 12)
and Bubblewrap support for pinned FD binds and sized tmpfs mounts. It must permit rootless user
and network namespaces and Bubblewrap's loopback setup; the generic prerequisite probe does not
check those capabilities. The kernel must report mount identity for pinned descriptors; the copy
rejects entries outside the captured lower mount. The generated payload links through
`/usr/bin/gcc` because the sandbox omits host `/etc/alternatives`; provision GCC at that path.
No deployment is implied by building the test fixture.

```bash
git rev-parse HEAD
cargo build --bins --locked
# Populate the local registry and compile the gated harness before offline execution.
cargo test --locked --no-run --lib --features bounded-workspace-host-fixture
REJENTT_REAL_SANDBOX=1 \
REJENTT_REAL_BOUNDED_WORKSPACE=1 \
REJENTT_TEST_TOOLCHAIN=/opt/rust-toolchain \
REJENTT_TEST_REGISTRY=/opt/cargo-registry \
cargo test --locked --offline --lib --features bounded-workspace-host-fixture \
  real_bounded_workspace -- --ignored --nocapture --test-threads=1
```

Record the printed commit SHA with the host run and confirm the log checks out that same SHA
before using the fixture result as evidence for a revision.

The fixture checks nested cwd, temporary writes and next-run freshness, unchanged source files,
denied reads/listing at the lower mount, scratch-only writes outside the snapshot, memory and
swap controls, clean teardown, and denial before payload on copy quota or cwd validation errors.
A `SKIP`, a failed host prerequisite, or ordinary CI is not evidence that these controls work on a
real host.
