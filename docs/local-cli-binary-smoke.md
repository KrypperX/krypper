# Local Linux CLI and TUI binary bundle smoke test

This dry run builds from one committed source revision and packages the CLI,
TUI, and sandbox helper. The standalone version checks and CLI task run from
the extracted bundle with a fresh home and an empty directory as PATH. A
Linux pseudo-terminal (PTY) then exercises the packaged TUI and local CLI
event delivery using the existing fixture. The build host needs Bash, Git,
Rust/Cargo, Python 3, and standard Linux tools including gzip, GNU tar,
chmod, and sha256sum. The bundle retains the project's Apache-2.0 license and the
MIT notices for the embedded models.dev catalog and Crossterm, along with
recorded provenance for the catalog. This is not an installer, a signed artifact, or proof the
binaries run on another Linux distribution.

From a trusted Krypper checkout, run this block as a unit. Set
`CARGO_NET_OFFLINE=true` before running it if the locked dependencies are
already cached.

```sh
(
  set -eu
  for tool in bash git cargo python3 gzip tar chmod sha256sum; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      printf 'Missing build host tool: %s\n' "$tool" >&2
      exit 1
    fi
  done
  python3_path="$(command -v python3)"
  checkout="$PWD"
  revision="$(git rev-parse --verify HEAD)"
  epoch="$(git --no-replace-objects show -s --format=%ct "$revision")"
  work="$(mktemp -d)"
  printf 'Dry-run directory: %s\n' "$work"
  bash scripts/build-source-archive.sh "$revision" > "$work/source.tar.gz"
  tar -xzf "$work/source.tar.gz" -C "$work"
  cd "$work/krypper-$revision"
  cargo build --release --locked --features tui --target-dir "$work/build" \
    --bin krypper --bin krypper-tui --bin krypper-sandbox-runner

  bundle="$work/bundle"
  name="krypper-local-linux-$(uname -m).tar.gz"
  mkdir -p "$bundle/bin" "$work/extracted" "$work/home" "$work/workspace" "$work/runtime-path"
  cp "$work/build/release/krypper" "$work/build/release/krypper-tui" \
    "$work/build/release/krypper-sandbox-runner" "$bundle/bin/"
  cp LICENSE "$bundle/"
  mkdir -p "$bundle/notices/models-dev" "$bundle/notices/crossterm"
  cp snapshots/models-dev/LICENSE snapshots/models-dev/metadata.json "$bundle/notices/models-dev/"
  cp vendor/crossterm-0.29.0/LICENSE "$bundle/notices/crossterm/"
  "$work/build/release/krypper" --version > "$bundle/VERSION"
  printf '%s\n' "$revision" > "$bundle/SOURCE_COMMIT"
  chmod 0755 "$bundle/bin/krypper" "$bundle/bin/krypper-tui" "$bundle/bin/krypper-sandbox-runner"
  chmod 0644 "$bundle/LICENSE" "$bundle/VERSION" "$bundle/SOURCE_COMMIT" \
    "$bundle/notices/models-dev/LICENSE" "$bundle/notices/models-dev/metadata.json" \
    "$bundle/notices/crossterm/LICENSE"
  env -u TAR_OPTIONS -u GZIP LC_ALL=C tar --format=ustar --sort=name \
    --owner=0 --group=0 --numeric-owner --mtime="@$epoch" --mode='a=rX,u+w,a-s,a-t' \
    --use-compress-program='gzip -n -6' -cf "$work/$name.partial" \
    -C "$bundle" bin LICENSE VERSION SOURCE_COMMIT notices
  mv -- "$work/$name.partial" "$work/$name"
  python3 "$checkout/scripts/release_checksums.py" --write "$work" "$name"
  (cd "$work" && sha256sum --check SHA256SUMS)

  tar -xzf "$work/$name" -C "$work/extracted"
  cmp LICENSE "$work/extracted/LICENSE"
  cmp snapshots/models-dev/LICENSE "$work/extracted/notices/models-dev/LICENSE"
  cmp snapshots/models-dev/metadata.json "$work/extracted/notices/models-dev/metadata.json"
  cmp vendor/crossterm-0.29.0/LICENSE "$work/extracted/notices/crossterm/LICENSE"
  test "$(cat "$work/extracted/SOURCE_COMMIT")" = "$revision"
  test -x "$work/extracted/bin/krypper-sandbox-runner"
  cd "$work/workspace"
  env -i PATH="$work/runtime-path" /bin/sh -c '! command -v cargo >/dev/null 2>&1'
  run_krypper() {
    env -i HOME="$work/home" PATH="$work/runtime-path" "$work/extracted/bin/krypper" "$@"
  }
  run_krypper --version > "$work/extracted-version"
  cmp "$work/extracted/VERSION" "$work/extracted-version"
  env -i HOME="$work/home" PATH="$work/runtime-path" \
    "$work/extracted/bin/krypper-tui" --version </dev/null > "$work/extracted-tui-version"
  cli_version_line="$(cat "$work/extracted/VERSION")"
  case "$cli_version_line" in
    'krypper '?*) ;;
    *) printf 'Unexpected CLI version output: %s\n' "$cli_version_line" >&2; exit 1 ;;
  esac
  printf 'krypper-tui %s\n' "${cli_version_line#krypper }" > "$work/expected-tui-version"
  cmp "$work/expected-tui-version" "$work/extracted-tui-version"
  printf '%s\n' 'create smoke.txt installed bundle' 'complete done' |
    run_krypper task --no-config --goal "Check the local bundle" --max-actions 2 > "$work/outcome"
  grep -Fx 'Task outcome: succeeded' "$work/outcome"
  test "$(cat smoke.txt)" = 'installed bundle'

  mkdir -p "$work/terminal-home"
  env -i HOME="$work/terminal-home" PATH="$work/runtime-path" \
    "$python3_path" "$work/krypper-$revision/scripts/smoke-tui-pty.py" \
    "$work/extracted/bin/krypper-tui" --cli-binary "$work/extracted/bin/krypper"
)
```

Packaging the same input bytes with matching GNU tar and gzip versions gives
the same archive bytes. The recipe fixes executable bits by bundle path and
strips special permission bits from archive entries, including setgid inherited
by staging directories. Entry order, ownership, commit timestamps, and the gzip
header are normalized. This does not demonstrate reproducible binary builds.

The test retains the temporary directory for inspection. It first checks
version output without an interactive terminal, then runs the existing
[native PTY smoke](tui-spike.md) against the extracted binaries. The PTY
checks scripted input, resize, local CLI event delivery to the read-only
viewer, and terminal restoration. The PTY driver starts with an empty PATH,
but its live CLI producer uses Python's platform-default PATH (`os.defpath`).
That producer check is not evidence of empty-PATH operation; the standalone
CLI task above is the check for that. The test does not use provider credentials,
run the sandbox helper, or establish coverage on other terminals or platforms.
A checksum is not a signature. Before distributing a real release, verify the complete
third-party notice set (including Rust dependencies), runtime
prerequisites, and target coverage.
