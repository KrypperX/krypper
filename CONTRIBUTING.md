# Contributing

Krypper is a local-first Rust CLI and in-process agent runtime. Keep changes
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
Git and gzip. Use the full commit ID when recording build evidence:

```sh
commit="$(git rev-parse --verify HEAD)"
bash scripts/build-source-archive.sh "$commit" > "krypper-$commit.tar.gz"
sha256sum "krypper-$commit.tar.gz"
```

The archive uses the committed Git tree, not staged, modified or untracked
files. It ignores local Git replacement refs, omits checkout metadata and
preserves tracked license files. Run the helper from a Krypper Git checkout
without repository overrides such as `GIT_DIR` or `GIT_WORK_TREE`.
The helper fixes the gzip compression level, ignores ambient `GZIP` options,
and omits the filename and timestamp from the gzip header. Compare repeated
builds with the same Git/gzip versions and archive attributes. A checksum verifies the
archive bytes, not the origin of an untrusted archive. This is a local source
artifact, not a signed release, a binary package or a registry publication.
Review the archive contents before sharing it.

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
