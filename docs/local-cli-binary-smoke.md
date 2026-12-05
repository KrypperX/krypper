# Local Linux CLI binary bundle smoke test

This dry run builds from one committed source revision, packages the two
Linux binaries, then runs the CLI from the extracted bundle with an empty
home and no Cargo on its PATH. It requires Bash, Rust/Cargo and standard
Linux archive tools on the build host. It is not an installer, a signed
artifact, or proof the binaries run on another Linux distribution.

From a trusted Krypper checkout, run this block as a unit. Set
`CARGO_NET_OFFLINE=true` before running it if the locked dependencies are
already cached.

```sh
(
  set -eu
  checkout="$PWD"
  revision="$(git rev-parse --verify HEAD)"
  work="$(mktemp -d)"
  printf 'Dry-run directory: %s\n' "$work"
  bash scripts/build-source-archive.sh "$revision" > "$work/source.tar.gz"
  tar -xzf "$work/source.tar.gz" -C "$work"
  cd "$work/krypper-$revision"
  cargo build --release --locked --target-dir "$work/build" \
    --bin krypper --bin krypper-sandbox-runner

  bundle="$work/bundle"
  name="krypper-local-linux-$(uname -m).tar.gz"
  mkdir -p "$bundle/bin" "$work/extracted" "$work/home" "$work/workspace"
  install -m 755 "$work/build/release/krypper" "$bundle/bin/"
  install -m 755 "$work/build/release/krypper-sandbox-runner" "$bundle/bin/"
  cp LICENSE "$bundle/"
  "$bundle/bin/krypper" --version > "$bundle/VERSION"
  printf '%s\n' "$revision" > "$bundle/SOURCE_COMMIT"
  tar -czf "$work/$name.partial" -C "$bundle" bin LICENSE VERSION SOURCE_COMMIT
  mv -- "$work/$name.partial" "$work/$name"
  python3 "$checkout/scripts/release_checksums.py" --write "$work" "$name"
  (cd "$work" && sha256sum --check SHA256SUMS)

  tar -xzf "$work/$name" -C "$work/extracted"
  cmp LICENSE "$work/extracted/LICENSE"
  test "$(cat "$work/extracted/SOURCE_COMMIT")" = "$revision"
  test -x "$work/extracted/bin/krypper-sandbox-runner"
  cd "$work/workspace"
  run_krypper() {
    env -i HOME="$work/home" PATH=/usr/bin:/bin "$work/extracted/bin/krypper" "$@"
  }
  run_krypper --version > "$work/extracted-version"
  cmp "$work/extracted/VERSION" "$work/extracted-version"
  printf '%s\n' 'create smoke.txt installed bundle' 'complete done' |
    run_krypper task --no-config --goal "Check the local bundle" --max-actions 2 > "$work/outcome"
  grep -Fx 'Task outcome: succeeded' "$work/outcome"
  test "$(cat smoke.txt)" = 'installed bundle'
)
```

The test retains the temporary directory for inspection. It checks both
packaged paths but does not run the sandbox helper. A checksum is not a
signature; separately verify third-party notices, runtime prerequisites and
target coverage before distributing a real release.
