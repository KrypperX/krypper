# Contributing

Rejentt is a local-first Rust CLI and in-process agent runtime. Keep changes
focused on a user-visible problem and preserve the existing workspace, task,
provider, and permission boundaries.

## Before changing code

- Check the current product behavior, open issues and pull requests, and the
  relevant development notes for existing or overlapping functionality.
- Describe the user outcome, current behavior, and an acceptance condition that
  can be checked independently.
- Prefer a small change with focused regression coverage. Keep unverified
  behavior and limitations explicit in the pull request.
- Do not include API keys, tokens, prompts containing private data, or raw
  provider responses in source, tests, screenshots, or logs.

## Toolchain and validation

The minimum supported Rust version is `1.89.0` (`Cargo.toml` is the source of
truth). Before opening a pull request that changes Rust code, run:

```sh
cargo fmt --all -- --check
cargo check --all-targets --locked
cargo clippy --all-targets --locked -- -D warnings
cargo test --all-targets --locked
```

The required GitHub checks are the final evidence for the exact pull request
head. The platform matrix runs the full suite on Linux and macOS; Windows is
compile-checked and does not run the platform tests. Catalog changes also need
the offline catalog check:

```sh
cargo run --locked --example generate_model_catalog -- --check
```

For changes to public Rust API documentation, test examples and check the
generated reference for all workspace crates, including the sandbox crate.
From the repository root in a POSIX shell:

```sh
cargo test --workspace --doc --locked
RUSTDOCFLAGS='-D rustdoc::broken_intra_doc_links -D rustdoc::private_intra_doc_links' cargo doc --workspace --locked --lib --no-deps
```

Add `--offline` to both commands if the locked dependencies are already
cached. This builds a local reference; it does not publish documentation
or replace the required GitHub checks.

Host-only sandbox fixtures are intentionally ignored in ordinary test runs.
Run them only on a provisioned Linux host after checking the requirements in
[`docs/real-sandbox-fixtures.md`](docs/real-sandbox-fixtures.md), and report
which fixtures actually ran. Do not treat ignored tests or a local mock as
host-containment evidence. Live provider checks require explicit credentials;
never put those credentials or private request content in a pull request.

## Local source archive dry run

On Linux, generate a source archive from a committed revision using Bash,
Git and gzip, then verify it with Python 3 and `sha256sum`. Run the whole
block from the checkout root. Each run creates a private staging directory
and uses the full commit ID when recording evidence.

```sh
commit="$(git rev-parse --verify HEAD)" &&
  stage="$(mktemp -d)" &&
  archive_name="rejentt-$commit.tar.gz" &&
  bash scripts/build-source-archive.sh "$commit" > "$stage/$archive_name.partial" &&
  mv -- "$stage/$archive_name.partial" "$stage/$archive_name" &&
  python3 scripts/release_checksums.py --write "$stage" "$archive_name" &&
  (cd "$stage" && sha256sum --check SHA256SUMS)
```

If any command fails, stop and start again with a fresh directory. Discard
any `.partial` file from the failed run without checksumming or installing it.

The archive uses the committed Git tree, not staged, modified or untracked
files. It ignores local Git replacement refs, omits checkout metadata and
preserves tracked license files. Run the helper from a Rejentt Git checkout
without repository overrides such as `GIT_DIR` or `GIT_WORK_TREE`.
The helper fixes the gzip compression level, ignores ambient `GZIP` options,
and omits the filename and timestamp from the gzip header. Compare repeated
builds with the same Git/gzip versions and archive attributes. A checksum verifies the
archive bytes, not the origin of an untrusted archive. This is a local source
artifact, not a signed release, a binary package or a registry publication.
Review the archive contents before sharing it.

Do not share the staging directory between runs or change its artifacts
during verification. The helper checksums only the completed artifact
basenames you pass to it; it does not discover or publish files. With
`--write`, a failed generation leaves any existing list intact. The list
records file contents, not who built or published them.

### Smoke-test a local install without a model

Only continue after the archive and checksum block succeeds and you have
reviewed the archive. Keep `stage`, `archive_name` and `commit` from that run.
This installs a debug build into a disposable directory, not into your usual
Cargo bin path. Add `--offline` to `cargo install` if the locked dependencies
are cached.

```sh
(
  set -eu
  archive="$stage/$archive_name"
  pilot="$(mktemp -d)"
  printf 'Pilot directory: %s\n' "$pilot"
  mkdir "$pilot/home" "$pilot/workspace"
  tar -xzf "$archive" -C "$pilot"
  cd "$pilot/rejentt-$commit"
  cargo install --path . --root "$pilot/install" --locked --debug
  cd "$pilot/workspace"
  run_rejentt() {
    env -i HOME="$pilot/home" PATH=/usr/bin:/bin "$pilot/install/bin/rejentt" "$@"
  }
  run_rejentt --version
  printf '%s\n' 'complete smoke check' |
    run_rejentt task --no-config --goal "Check the local install" --max-actions 1 > "$pilot/complete.log"
  grep -Fx 'Task outcome: succeeded' "$pilot/complete.log"

  printf '%s\n' 'create first.txt before pause' 'continue' |
    run_rejentt task --no-config --goal "Check pause and resume" --max-actions 3 \
      --checkpoint-out "$pilot/checkpoint.json" > "$pilot/pause.log"
  grep -Fx 'Task outcome: paused (still running)' "$pilot/pause.log"
  test -s "$pilot/checkpoint.json"
  test "$(cat first.txt)" = 'before pause'
  printf '%s' 'edited between runs' > first.txt

  printf '%s\n' 'create second.txt after resume' 'complete resume check' |
    run_rejentt task --no-config --resume "$pilot/checkpoint.json" --max-actions 2 > "$pilot/resume.log"
  grep -Fx 'Task outcome: succeeded' "$pilot/resume.log"
  test "$(cat first.txt)" = 'edited between runs'
  test "$(cat second.txt)" = 'after resume'
)
```

The resume check verifies that the earlier write does not replace the edited
file, and that a new action still runs. A zero exit code alone does not
distinguish a saved pause from success, so the smoke test checks both outcomes.
It leaves the temporary directory for inspection. This checks a caller-directed
local install only, not a release package or live provider compatibility.

To exercise a prebuilt package without Cargo on the runtime PATH, follow the
[local Linux binary bundle smoke test](docs/local-cli-binary-smoke.md).

### Install and remove the opt-in TUI alongside the CLI on Linux

Use the same checked source archive, but install both binaries into a new
temporary root. This is a local source-install check, not a published package.
It does not install the separate sandbox runner. If dependencies are already
cached, add `--offline` to the install command.

```sh
(
  set -eu
  archive="$stage/$archive_name"
  pilot="$(mktemp -d)"
  printf 'CLI/TUI install check: %s\n' "$pilot"
  mkdir "$pilot/home" "$pilot/workspace"
  tar -xzf "$archive" -C "$pilot"
  cd "$pilot/rejentt-$commit"
  cargo install --path . --root "$pilot/install" --locked --debug \
    --features tui --bin rejentt --bin rejentt-tui
  cd "$pilot/workspace"
  run_installed() {
    program="$1"
    shift
    env -i HOME="$pilot/home" PATH=/usr/bin:/bin "$pilot/install/bin/$program" "$@"
  }

  cli_output="$(run_installed rejentt --version)"
  package_version="${cli_output#rejentt }"
  test "$cli_output" != "$package_version"
  test -n "$package_version"
  test "$(run_installed rejentt-tui --version)" = "rejentt-tui $package_version"
  run_installed rejentt-tui --help > "$pilot/tui-help.log"
  grep -F 'rejentt-tui --take-terminal' "$pilot/tui-help.log"
  printf '%s\n' 'complete smoke check' |
    run_installed rejentt task --no-config --goal "Check the local install" --max-actions 1 > "$pilot/complete.log"
  grep -Fx 'Task outcome: succeeded' "$pilot/complete.log"

  cargo uninstall --root "$pilot/install" rejentt
  test ! -e "$pilot/install/bin/rejentt"
  test ! -e "$pilot/install/bin/rejentt-tui"
)
```

This checks version identity, help without terminal takeover, a no-model
CLI invocation, and removal of both binaries from the temporary root. The
normal Cargo install directory, PATH, and user configuration are not changed
by the installed binaries. The temporary directory is left for inspection.

### Rehearse the renamed binaries without losing a saved task

This Linux dry run installs two trusted source revisions in a disposable
install root. Set `OLD_REV` and `NEW_REV` to two different
commits already present in the trusted checkout. Use revisions with the
opt-in TUI and checkpoint support: the older CLI must save a task using
`--checkpoint-out`, and the newer TUI and CLI must support
`--inspect-checkpoint` and `--resume`, respectively. A tested pair is
`407c268d71ba906bb04933c2243b1246751b1685` (old) and
`ae7411efc627c5d90dee9d4e1adf21e850caca27` (new). Both report version
`0.1.0`. The commands read each revision's CLI and TUI target names from its
own manifest. Since the package identities differ, Cargo leaves both sets of
binary names in this disposable install root; the rehearsal checks that the
saved task remains usable through the identity change. Run from the repository
root. This does not test a published upgrade, an automatic update, signature
verification or compatibility across releases.

```sh
(
  set -eu
  old="$(git --no-replace-objects rev-parse --verify --end-of-options "${OLD_REV:?Set OLD_REV}^{commit}")"
  new="$(git --no-replace-objects rev-parse --verify --end-of-options "${NEW_REV:?Set NEW_REV}^{commit}")"
  test "$old" != "$new"
  pilot="$(mktemp -d /tmp/rejentt-replacement.XXXXXXXX)"
  printf 'Replacement dry run: %s\n' "$pilot"
  mkdir "$pilot/home" "$pilot/workspace"
  for rev in "$old" "$new"; do
    name="rejentt-$rev.tar.gz"
    bash scripts/build-source-archive.sh "$rev" > "$pilot/$name.partial"
    mv "$pilot/$name.partial" "$pilot/$name"
  done
  python3 scripts/release_checksums.py --write "$pilot" \
    "rejentt-$old.tar.gz" "rejentt-$new.tar.gz"
  (cd "$pilot" && sha256sum --check SHA256SUMS)
  for rev in "$old" "$new"; do
    tar -xzf "$pilot/rejentt-$rev.tar.gz" -C "$pilot"
  done

  binary_targets() {
    (cd "$1" && cargo metadata --no-deps --format-version 1) |
      python3 -c 'import json,sys; m=json.load(sys.stdin); p=next(p for p in m["packages"] if p["manifest_path"] == m["workspace_root"] + "/Cargo.toml"); cli=p.get("default_run") or p["name"]; tui=next(t["name"] for t in p["targets"] if "bin" in t["kind"] and "tui" in t.get("required-features", [])); print(cli, tui)'
  }
  old_targets="$(binary_targets "$pilot/rejentt-$old")"
  old_cli="${old_targets%% *}"
  old_tui="${old_targets#* }"
  new_targets="$(binary_targets "$pilot/rejentt-$new")"
  new_cli="${new_targets%% *}"
  new_tui="${new_targets#* }"
  install_pair() {
    source_dir="$1"
    cli="$2"
    tui="$3"
    shift 3
    cargo install --path "$source_dir" --root "$pilot/install" --locked \
      --debug --features tui --bin "$cli" --bin "$tui" "$@"
  }
  run_installed() {
    binary="$1"
    shift
    env -i HOME="$pilot/home" PATH=/usr/bin:/bin "$pilot/install/bin/$binary" "$@"
  }
  install_pair "$pilot/rejentt-$old" "$old_cli" "$old_tui"
  cd "$pilot/workspace"
  printf '%s\n' 'create first.txt before pause' 'continue' |
    run_installed "$old_cli" task --no-config --goal "Rehearse replacement" \
      --max-actions 3 --checkpoint-out "$pilot/checkpoint.json" > "$pilot/pause.log"
  grep -Fx 'Task outcome: paused (still running)' "$pilot/pause.log"
  test "$(cat first.txt)" = 'before pause'
  printf '%s' 'edited between builds' > first.txt
  cp "$pilot/checkpoint.json" "$pilot/original.json"

  install_pair "$pilot/rejentt-$new" "$new_cli" "$new_tui" --force
  run_installed "$new_tui" --inspect-checkpoint "$pilot/checkpoint.json" > "$pilot/inspect.log"
  grep -Fx 'Recorded state: running (saved; not resumed)' "$pilot/inspect.log"
  cmp "$pilot/original.json" "$pilot/checkpoint.json"
  test "$(cat first.txt)" = 'edited between builds'
  test ! -e second.txt
  printf '%s\n' 'create second.txt after resume' 'complete replacement check' |
    run_installed "$new_cli" task --no-config --resume "$pilot/checkpoint.json" \
      --max-actions 2 > "$pilot/resume.log"
  grep -Fx 'Task outcome: succeeded' "$pilot/resume.log"
  test "$(cat first.txt)" = 'edited between builds'
  test "$(cat second.txt)" = 'after resume'
)
```

The TUI inspects the checkpoint without resuming; only the explicit CLI command
continues it. The earlier file edit staying in place checks that the first
action was not replayed. Never use this recipe's `--force` on your normal
Cargo root. When you are done inspecting, remove the **exact** directory
printed by this dry run, including its archives, binaries and checkpoint.
Replace the example path below with that printed path. Unlike
`cargo uninstall`, this removes the entire disposable directory:

```sh
pilot='/tmp/rejentt-replacement.abcdefgh'
case "$pilot" in
  /tmp/rejentt-replacement.????????)
    test "$(dirname -- "$pilot")" = /tmp &&
      test -d "$pilot" && test ! -L "$pilot" && rm -r -- "$pilot"
    ;;
  *) printf '%s
' 'Use only the printed replacement dry-run directory.' >&2 ;;
esac
```

## CI queue and recovery

Verify runs Linux and macOS tests and Windows compile checks on separate standard GitHub-hosted runners. The macOS ARM64 image is pinned to `macos-15` to avoid automatic OS image changes; it does not guarantee shorter runner queues. The required `verify` check succeeds only when all platform jobs succeed. PR and main-push validation remain enabled.

Each workflow cancels superseded runs only within the same pull request. Main pushes, scheduled runs and manual runs retain independent evidence. A queued job with no setup steps has not demonstrated a code or test failure. Inspect the job status and logs before retrying; if GitHub reports cancellation or a runner provisioning failure, rerun only the affected job and its dependent gate on the same revision once, then reassess. Do not repeatedly retry an unchanged failing test or count missing, cancelled, or skipped platform verification as a pass. The default-branch `Verify runner recovery` workflow automatically requests one targeted retry on the first failed Verify attempt when the current same-repository PR or main revision has an isolated macOS cancellation with no setup steps, Linux and Windows succeeded, and the final gate failed. It does not execute PR code with write permissions, change a check result, retry a started test, or retry a superseded revision. A no-step cancellation is a suspected allocation failure, not proof of the provider's internal cause. After the retry limit, inspect the run manually. Persistent runner allocation problems should be investigated via GitHub Actions status/support rather than weakening required checks.

## Pull requests

Independent review follows the [code review guidelines](AGENTS.md#code-review-guidelines). These guidelines do not replace required CI or repository protections.

- Link every pull request to its issue or issues and keep each one independently
  reviewable.
- Explain what changed, how it was verified, and what the evidence does not
  establish.
- Separate offline tests, live-provider results, host-only results, and
  unverified behavior.
- Wait for the required checks and independent review before merging. Close an
  issue only after its full acceptance criteria are satisfied or its remaining
  work has been transferred to a tracked follow-up.
