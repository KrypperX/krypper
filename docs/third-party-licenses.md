# Third-party licensing and attribution

Rejentt's own source is offered under Apache-2.0; see the root [LICENSE](../LICENSE) and the package's `Cargo.toml` license field. This declaration does **not** relicense third-party components or upstream data.

## Checked-in upstream data

- `snapshots/models-dev/api.json` is a vendored snapshot of [models.dev](https://models.dev), used as offline model metadata. The upstream MIT copyright and permission notice is preserved verbatim at [`snapshots/models-dev/LICENSE`](../snapshots/models-dev/LICENSE); [`metadata.json`](../snapshots/models-dev/metadata.json) records provenance and checksum. Keep these files together when distributing the snapshot.
- The MIT terms apply to the upstream snapshot, not automatically to Rejentt's original Rust code. Apache-2.0 and MIT can coexist with their respective notices retained.

## Rust dependencies

`Cargo.toml` directly names `ignore`, `libc`, `ring`, `rpassword`, `serde`, `serde_json`, `signal-hook`, `toml`, `ureq`, and `uuid`; `ratatui` and `crossterm` are optional dependencies for the `tui` feature; `proptest` and `tempfile` are development dependencies. `Cargo.lock` pins the dependency graph. Each crate retains its own licensing; the project's Apache-2.0 declaration does not override it.

`deny.toml` defines the automated dependency policy. The CI check examines the locked graph with all features, development dependencies, and the Linux, macOS, and Windows targets listed there. It rejects unknown licenses, dependency sources, advisories, yanked crates, and wildcard requirements. The current policy accepts Apache-2.0, BSD-3-Clause, CDLA-Permissive-2.0, ISC, MIT, Unicode-3.0, and Unlicense terms. Duplicate dependency versions are warnings so compatibility-driven pairs remain visible for review.

The license decision relies on crate-supplied metadata when available; the check cannot verify that metadata against every license or notice in the package contents. It also does not verify project-code ownership, contributor authorization, every bundled source file's notice, or the notice bundle for a specific distribution. Do not treat a passing check as legal clearance.

Crates.io publication is intentionally disabled in `Cargo.toml` (`publish = false`). There is no automated release workflow because no release artifact or distribution policy has been approved. Revisit release automation after the intended artifacts, signing, and notice bundle are defined and reviewed.

The Linux coverage workflow reports line coverage for all Cargo targets on pull requests and pushes to `main`. It is report-only: no threshold is enforced until a stable baseline and target are reviewed. The report does not include doctests or branch coverage.

### Version-specific exception: foldhash 0.2.0

- **License:** Zlib (SPDX `Zlib`), copyright © 2024 Orson Peters. The optional `tui` feature brings in `foldhash` through Ratatui's dependency graph.
- **Source verified:** The original [crates.io package](https://static.crates.io/crates/foldhash/foldhash-0.2.0.crate) contains the upstream `LICENSE` and declares `Zlib` in its manifest. The package SHA-256 matches the `Cargo.lock` checksum: `77ce24cb58228fbb8aa041425bb1050850ac19177686ea6e0f41a70416f56fdb`.
- **Scope:** `deny.toml` permits Zlib only for `foldhash` at exactly `0.2.0`. Zlib is not on the global allowlist. Review the published package and policy again before changing this version.
- **Redistribution:** Do not misrepresent the origin; clearly identify modified source versions and preserve the original notice in source distributions. If a distribution includes the crate's source, keep its upstream `LICENSE` intact.

### Temporary Crossterm 0.29.0 Windows input backport

- **Base and license:** [Crossterm 0.29.0 from crates.io](https://static.crates.io/crates/crossterm/crossterm-0.29.0.crate), upstream revision `36d95b26a26e64b0f8c12edfe11f410a6d56a812`, SHA-256 `d8b9f2e4c67f833b660cdb0a3523065869fb35570177239812ed4c905aeff87b`. The original [MIT notice](../vendor/crossterm-0.29.0/LICENSE) is preserved with the vendored source.
- **Local changes:** Only the [Windows keyboard input patch](../vendor/patches/crossterm-0.29.0-windows-input.patch) modifies the retained upstream files. Completed Alt text uses the parser-side technique described in [the Crossterm compatibility patch](https://github.com/openai-oss-forks/crossterm/pull/21); see also [upstream issue #1185](https://github.com/crossterm-rs/crossterm/issues/1185). For AltGr text the local patch looks at one queued Win32 record after a fresh left Ctrl press. An adjacent, already-queued right Alt press is treated as a pair irrespective of polling cadence. Unknown or separately observed modifiers retain Ctrl and Alt. Win32 records contain no hardware timestamp or synthetic flag, so identical queued records cannot distinguish every deliberate chord from AltGr. If the ambiguous pair produces literal lowercase `c`, the original modifiers are preserved for the TUI cancellation chord. An AltGr layout producing that same literal character with identical records also takes the shortcut path; other AltGr text, including `ç` from the same virtual key, stays text. Ordinary UTF-16 key-up pairs do not emit another press. No Git fork is used as a dependency.
- **Auditing and removal:** Audit runs for checkout attribute changes as well as dependency and vendor changes, checks the actual graph, verifies vendored bytes against the published package plus the patch, and checks the same locked registry version for advisories and yanks with unchanged rules. When a crates.io release passes the same native Windows and Unix regression tests, remove the path override, regenerate the lock for the published version, and remove the vendored source, patch, and temporary audit checks together.

### Inventory dependencies for a local CLI/TUI release rehearsal

Start from a clean, trusted checkout. Set `REJENTT_INVENTORY_TARGET` to the
target you intend to build, or leave it unset for Linux x86-64. The examples
below match the targets checked by [the dependency audit](../deny.toml):

- Linux x86-64: `x86_64-unknown-linux-gnu`
- macOS Intel: `x86_64-apple-darwin`
- macOS Apple Silicon: `aarch64-apple-darwin`
- Windows x86-64 MSVC: `x86_64-pc-windows-msvc`

If needed, cache the locked packages first with
`cargo fetch --locked --target <target>`, replacing `<target>` with the value
above. The inventory writes nothing into the checkout. It compares the
renderer-free CLI graph with the opt-in CLI/TUI graph, without development-only
edges. Cargo can resolve these graphs from the same host; this is not a
cross-compiled build or proof a binary works on the selected target.

```sh
(
  set -eu
  report="$(mktemp -d)"
  printf 'Release dependency inventory: %s\n' "$report"
  target="${REJENTT_INVENTORY_TARGET:-x86_64-unknown-linux-gnu}"
  {
    printf 'Target: %s\n' "$target"
    git rev-parse --verify HEAD
    cargo --version
    rustc --version
    sha256sum Cargo.lock
  } > "$report/build-inputs.txt"

  inventory() {
    name="$1"
    shift
    cargo tree --locked --offline -p rejentt --target "$target" \
      --no-default-features --edges normal,build --prefix none \
      --format '{p} | {l}' "$@" > "$report/$name.tree"
    sed 's/ (\*)$//' "$report/$name.tree" | LC_ALL=C sort -u > "$report/$name.txt"
    test -s "$report/$name.txt"
  }

  inventory cli
  inventory cli-tui --features tui
  if grep -Eq '^(ratatui|crossterm) v' "$report/cli.txt"; then
    printf '%s\n' 'Unexpected TUI dependency in the renderer-free CLI inventory.' >&2
    exit 1
  fi
  grep -E '^ratatui v' "$report/cli-tui.txt"
  grep -E '^crossterm v' "$report/cli-tui.txt"
)
```

If the run fails, do not use its reports. Absolute paths for workspace
packages are local to the checkout. The inventory records declared Cargo
licenses, not the final linked contents, license texts, or notice coverage
of any shipped artifact. It does not include checked-in assets such as the
models.dev snapshot, and is not a complete software bill of materials (SBOM)
or a substitute for the existing dependency audit. Review missing or ambiguous
declarations and gather the actual package and asset notices before releasing.

## Distribution checklist

- [x] Root Apache-2.0 license text present and package metadata declared.
- [x] Vendored models.dev MIT license retained at its source location.
- [x] README identifies the project license and third-party exception.
- [x] Automated license, advisory, dependency-source, wildcard, and duplicate-version checks cover the configured locked Cargo graph.
- [ ] Inspect bundled source/asset notices and retain required notices in each intended release artifact.
- [ ] Verify ownership or contributor authorization for all project code before release.
- [ ] Review third-party notice and redistribution obligations for each intended release artifact.
