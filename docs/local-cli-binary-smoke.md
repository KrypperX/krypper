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
  checkout="$PWD"
  revision="$(git rev-parse --verify HEAD)"
  work="$(mktemp -d)"
  printf 'Dry-run directory: %s\n' "$work"
  bash scripts/build-source-archive.sh "$revision" > "$work/source.tar.gz"
  env -u TAR_OPTIONS -u GZIP tar -xzf "$work/source.tar.gz" -C "$work"
  cd "$work/krypper-$revision"
  cargo build --release --locked --features tui --target-dir "$work/build" \
    --bin krypper --bin krypper-tui --bin krypper-sandbox-runner

  GITHUB_SHA="$revision" bash "$checkout/scripts/smoke-linux-binary-bundle.sh" \
    "$work/build/release"
)
```

Linux repository CI also uses the helper with its already-built debug
binaries. The existing native PTY test runs once from the extracted archive
instead of from the build directory. This is a disposable CI smoke, not a
release build or an uploaded distribution artifact.

Packaging the same input bytes with matching GNU tar and gzip versions gives
the same archive bytes. The recipe fixes executable bits by bundle path and
strips special permission bits from archive entries, including setgid inherited
by staging directories. Entry order, ownership, commit timestamps, and the gzip
header are normalized. This does not demonstrate reproducible binary builds.

The build and the packaging helper report separate temporary directories and
retain them for inspection. The [helper](../scripts/smoke-linux-binary-bundle.sh)
can also take three already-built trusted binaries in a single directory.
Use binaries built from that checkout; the recorded checkout is not a proof
of binary origin. Bundled license and catalog notices come from that
commit, not from uncommitted worktree edits. It first checks
version output without an interactive terminal, then runs the existing
[native PTY smoke](tui-spike.md) against the extracted binaries. The PTY
checks scripted input, resize, local CLI event delivery to the read-only
viewer, and terminal restoration. The PTY driver starts with an empty PATH,
but its live CLI producer uses Python's platform-default PATH (`os.defpath`).
That producer check is not evidence of empty-PATH operation; the standalone
CLI task above is the check for that. The test does not use provider credentials,
run the sandbox helper, or establish coverage on other terminals or platforms.
On x86_64 and aarch64 build hosts, the helper reads the ELF headers of all
three binaries before packaging and again after extraction. A wrong
architecture is rejected without first executing the supplied binaries.
This check does not prove origin, libc compatibility, or support for another
distribution; the executable smoke tests still run separately.

A checksum is not a signature. Before distributing a real release, verify the complete
third-party notice set (including Rust dependencies), runtime
prerequisites, and target coverage.


## Verify one local archive without unpacking it

From a trusted checkout, set `EXPECTED_SHA256` to the lowercase digest obtained
from a trusted source separate from the archive, then run:

```sh
python3 scripts/verify-local-linux-bundle.py ./krypper-local-linux-x86_64.tar.gz \
  --expected-sha256 "$EXPECTED_SHA256"
```

The verifier checks a bounded private temporary snapshot against the digest
before parsing it. It then checks the expected USTAR members and the format
of `VERSION` and `SOURCE_COMMIT`. It keeps the compressed input under a 128 MiB
limit. The per-executable limit is 192 MiB and the aggregate file content
limit is 384 MiB so the same bounded check admits ordinary unstripped Linux
CI debug bundles without changing their binaries. It does not extract or execute the bundle,
install anything, authenticate the publisher, or establish runtime
compatibility. By default, nothing is extracted.

For an explicit dry run, the same command accepts `--stage-under DIRECTORY`,
where `DIRECTORY` already exists and is under your control. After the entire
archive passes verification, it writes the allowlisted files from the same
private snapshot into a fresh owner-only child directory. Only `bin/` files
receive execute permission; no file is run. The command prints the new
directory on success. It never replaces an existing file and removes its
new child if staging or reporting the path fails. Remove the printed directory when finished.

The packaging smoke uses this staging mode on its own disposable output
before doing the separate native execution checks. This is not an installer,
does not add anything to `PATH`, and does not publish a release.


## Ubuntu first-use rehearsal

The [Ubuntu local install rehearsal](../.github/workflows/ubuntu-local-install.yml)
is a separate, path-scoped CI check with an optional manual run. It records
the Ubuntu version, machine architecture, and libc, then builds all three
binaries with the locked dependencies and Cargo's release profile from one
checked revision. The existing bundle helper verifies and stages the tarball,
runs the existing native terminal smoke, and rehearses install and uninstall
in a disposable user prefix. It runs the first Quickstart task from that
prefix's isolated `PATH` with no Cargo and no API key. It also pauses a separate
caller-directed task, saves a checkpoint, and resumes it in a new CLI process
from the same installed prefix. It verifies a new file was written and an edit
made before resuming was not replaced by the earlier write.

This is Ubuntu runner evidence for the tested build, not a public release,
automatic installer, cross-distribution compatibility claim, or evidence of a
model-backed/TUI conversation. The workflow uploads no package.


## Install a verified local bundle into a new directory

From a trusted checkout on Linux with Python 3, set `EXPECTED_SHA256` to the
expected digest obtained independently of the archive. Choose a non-existing
prefix under an existing directory you own that is not writable by others:

```sh
EXPECTED_SHA256='replace-with-the-independently-obtained-lowercase-digest'
sh scripts/install-local-linux.sh ./krypper-local-linux-x86_64.tar.gz \
  "$EXPECTED_SHA256" "$HOME/krypper-local"
```

After a successful install, run `"$HOME/krypper-local/bin/krypper" --version` to
confirm which installed executable you are using.

The install command is silent on success. It verifies and privately stages the
archive, checks the native ELF architecture, and uses the Linux filesystem's
atomic no-replace rename to create the new prefix. It refuses root, existing
prefixes (including empty directories or symlinks), and hosts or filesystems
that do not support that operation. It also requires Linux procfs to keep staging
anchored to the opened install parent. Use an unprivileged account and keep the
parent directory stable. It does not fetch an archive, change shell settings
or PATH, perform upgrades, or run the installed binaries. No public package is
published. The Ubuntu rehearsal exercises this installation into a disposable
directory before trying the Quickstart task.

## Verify a local macOS or Windows test ZIP without installing it

The native CI smoke uses this check on the ZIP it just built. If you already
have a local test ZIP and a SHA-256 obtained independently, you can run the
same preflight from a trusted checkout. Choose `macos` or `windows` for the
bundle's filename layout:

```sh
python3 scripts/portable_zip_verifier.py ./krypper-cli-tui-smoke.zip \
  --expected-sha256 "$EXPECTED_SHA256" --target macos
```

The check verifies the digest, exact bundle members, source revision and
version format, and member CRCs. It only accepts the stored ZIP format used
by the CI rehearsal. It neither extracts nor executes files. The target
option selects the expected layout, not a CPU or runtime compatibility check.
The digest does not authenticate the publisher, and no download or installer
for macOS or Windows is made available by this check.

## Install a local test ZIP on Windows x64

From PowerShell in a trusted checkout with Python 3 available, choose a new
prefix under a local directory you control and obtain the SHA-256 separately
from the ZIP:

```powershell
$ExpectedSha256 = 'replace-with-the-independently-obtained-lowercase-digest'
python scripts/install-windows-local.py .\krypper-cli-tui-smoke.zip --expected-sha256 $ExpectedSha256 --prefix "$HOME\krypper-local"
```

After a successful install, run `& "$HOME\krypper-local\bin\krypper.exe" --version`.
Use a stable parent directory that other users cannot modify. The installer
refuses namespace aliases, reparse-point parents and existing destinations.
It verifies the local archive and checks both executable machine headers
before moving the staged files into the new prefix. It does not run them,
download anything, change PATH or the registry, or perform upgrades. No
published package or macOS installation is provided by this command.

## Install a local test ZIP on macOS

From a trusted checkout with Python 3, obtain the SHA-256 independently of
the ZIP and choose a new prefix under an existing directory you own. The
parent must not be writable by others or have an extended ACL (an additional
access policy beyond the Unix permission bits). Use a private subdirectory
instead of changing your home directory's permissions:

```sh
EXPECTED_SHA256='replace-with-the-independently-obtained-lowercase-digest'
mkdir -m 700 "$HOME/krypper-tests"
python3 scripts/install-macos-local.py ./krypper-cli-tui-smoke.zip \
  --expected-sha256 "$EXPECTED_SHA256" --prefix "$HOME/krypper-tests/local"
```

After installation, run `"$HOME/krypper-tests/local/bin/krypper" --version`.
The installer checks the archive and both executable headers for the
architecture of the running Python interpreter (arm64 or x86_64). It accepts
the same thin binaries as the local CI ZIP, not universal binaries. It refuses
to replace even an empty existing directory and requires a filesystem with
the native exclusive rename operation. Use a stable parent directory and
run without `sudo`. The command does not start the binaries, modify PATH,
download a file, or publish a package.
