<h1 align="center">R E J E N T T</h1>

<p align="center">
  <strong>Local-first AI agent CLI &amp; embedded execution runtime</strong>
</p>

<p align="center">
  Built in Rust · Open Source · Workspace-oriented
</p>

<p align="center">
  <a href="https://www.rust-lang.org/"><img alt="Language: Rust" src="https://img.shields.io/badge/language-Rust-B7410E?logo=rust&amp;logoColor=white"></a>
  <a href="LICENSE"><img alt="License: Apache 2.0" src="https://img.shields.io/badge/license-Apache%202.0-2563EB"></a>
  <a href="#platform-support"><img alt="Status: In development" src="https://img.shields.io/badge/status-in%20development-64748B"></a>
  <a href="https://github.com/sponsors/BomThatchakorn"><img alt="Sponsor Rejentt on GitHub" src="https://img.shields.io/badge/Sponsor-Rejentt-ea4aaa?logo=githubsponsors&amp;logoColor=white"></a>
</p>

<p align="center">
  <a href="#quick-start">Getting Started</a> ·
  <a href="#core-capabilities">Capabilities</a> ·
  <a href="#documentation">Documentation</a> ·
  <a href="#support-rejentt">Community</a>
</p>

---

## What is Rejentt?

**Harness Anything.** Our long-term vision is an open-source AI agent that can adapt to many kinds of work.

Rejentt is a local-first command-line application with an embedded, in-process agent task runtime. It brings workspace operations, model-assisted decisions, and user-controlled execution together in one Rust application.

Use it to inspect a workspace, work with files, run bounded task turns, or connect to supported AI model providers. Local workspace operations do not require a hosted model; using a hosted provider requires network access and may send task data to that provider.

Rejentt was previously named Krypper. The existing `krypper` and `krypper-tui` commands and per-user data paths are unchanged during this transition.

Rejentt is in active development. The capabilities below describe the current product, not a promise of future functionality.

## Core capabilities

| Capability | What you can do today |
| --- | --- |
| **Agent execution** | Run caller-directed or model-selected task actions with an explicit action budget. |
| **Workspace tools** | List, read, create, search, and perform supported file edits within bounded task workspaces. |
| **Model connectivity** | Browse an offline model catalog, configure supported providers, and opt in to automatic model routing. |
| **Permission controls** | Choose Ask, Risk-based, or supported Full Access behavior with the documented authorization boundaries. |
| **Task continuity** | Save and resume at supported checkpoint boundaries and inspect saved task history. |
| **Events and integration** | Export structured task events as JSONL, use supported provider text previews, and connect to MCP servers over stdio on supported platforms. |

See the [CLI and runtime reference](docs/CLI_REFERENCE.md) for scope, prerequisites, and limitations.

## Quick start

### 1. Get Rejentt CLI

Rejentt is in development. There is no public installer, package-manager
release, or downloadable release bundle yet.

**Already have a trusted local CLI/TUI test bundle?** With Python 3, a trusted
checkout and a SHA-256 obtained separately from the archive, follow one of
the local installation guides:

| Platform tested in CI | Local installation guide |
| --- | --- |
| Ubuntu 24.04 x86_64 | [Install the Linux tarball](docs/local-cli-binary-smoke.md#install-a-verified-local-bundle-into-a-new-directory) |
| macOS 15 arm64 | [Install the macOS ZIP](docs/local-cli-binary-smoke.md#install-a-local-test-zip-on-macos) |
| Native Windows x64 | [Install the Windows ZIP](docs/local-cli-binary-smoke.md#install-a-local-test-zip-on-windows-x64) |

The commands install into a new folder without changing `PATH` or
downloading files. The local guides do not promise other architectures,
in-place upgrades, signing, or full platform parity.

**No test bundle?** Install the Rust toolchain described in
[CONTRIBUTING.md](CONTRIBUTING.md), then build from source:

```sh
git clone https://github.com/rejenttai/rejentt.git
cd rejentt
cargo build --release --locked
```

### 2. Open the CLI

From the bundle directory created by the local installer, without changing `PATH`:

| Platform | Command |
| --- | --- |
| Linux or macOS | `./bin/krypper --version` |
| Windows PowerShell | `.\bin\krypper.exe --version` |

From a source checkout after building:

| Platform | Command |
| --- | --- |
| Linux or macOS | `./target/release/krypper --version` |
| Windows PowerShell | `.\target\release\krypper.exe --version` |

If Rejentt is already on your `PATH`, run `krypper --version`.

### 3. Run your first task without an API key

Use the command that matches how you opened Rejentt above:

| How you opened Rejentt | Command |
| --- | --- |
| On `PATH` | `krypper task --no-config --goal "Try Rejentt" --max-actions 1` |
| Linux or macOS test bundle | `./bin/krypper task --no-config --goal "Try Rejentt" --max-actions 1` |
| Windows test bundle (PowerShell) | `.\bin\krypper.exe task --no-config --goal "Try Rejentt" --max-actions 1` |
| Linux or macOS source build | `./target/release/krypper task --no-config --goal "Try Rejentt" --max-actions 1` |
| Windows source build (PowerShell) | `.\target\release\krypper.exe task --no-config --goal "Try Rejentt" --max-actions 1` |

At the action prompt, enter `complete Hello from Rejentt`. You should see
`Task outcome: succeeded`. This example makes no model request and does not edit
the workspace. The caller supplies the action; Rejentt does not interpret the
goal as a model prompt in this mode.

### 4. Connect a model (optional)

Native Windows can run the caller-directed example above, but its workspace
backend cannot run model-directed tasks. On Windows, use the Linux workflow
inside WSL2 for the model-directed task.

Use the same executable to run `setup` (for example, `./bin/krypper setup` from
an extracted Linux or macOS bundle). Select a supported provider and model.
Then follow the [model-backed task instructions](docs/CLI_REFERENCE.md).
If you are using a bundle, replace `cargo run -- task` in the linked examples
with `./bin/krypper task` from the bundle directory, or `krypper task` if it is on
`PATH`. Keep all task arguments and provider environment settings. When working
from a different directory, use the absolute path to the bundle executable
(or use `PATH`). Keep credentials local and check the provider's data handling
before sending workspace context.

## Commands at a glance

The examples below assume the executable is on your PATH.

| Command | Purpose |
| --- | --- |
| `krypper list [path]` | List entries in a workspace directory |
| `krypper show <path>` | Display a UTF-8 file |
| `krypper write <path> <text>` | Create a new file |
| `krypper task --goal <goal> --max-actions <n>` | Run a bounded task |
| `krypper models` | Browse the offline catalog; refresh and show provenance explicitly |
| `krypper context --goal <goal>` | Show bounded offline repository context, or an opt-in Rust module map |
| `krypper setup` | Choose a provider, model, and permission mode for this user |

## Platform support

Rejentt is in development. This table describes what has been exercised, not
which platforms have a published installer or full feature parity.

| Platform | Current runtime and terminal evidence | Packaging evidence |
| --- | --- | --- |
| **Linux** | Workspace operations, MCP stdio, and the opt-in sandboxed Cargo test profile. The opt-in [TUI preview](docs/tui-spike.md) is exercised in an Ubuntu CI pseudo-terminal. | A [local Linux tarball smoke test](docs/local-cli-binary-smoke.md) runs the extracted CLI and TUI. It does not establish compatibility across distributions. |
| **macOS** | Workspace operations and MCP stdio. Sandboxed Cargo tests return `SandboxUnavailable`. The TUI preview and read-only event viewers are exercised in a macOS 15 ARM64 CI pseudo-terminal. | The same [native macOS CI job](https://github.com/rejenttai/rejentt/actions/runs/48287054417/job/148244442510) runs the extracted CLI/TUI ZIP, including the pseudo-terminal test. |
| **Native Windows** | The TUI preview is exercised in a Windows CI pseudoconsole. The packaged CLI completes a caller-directed task that makes no workspace changes. Workspace containment, MCP stdio, sandboxed Cargo tests, and the read-only TUI event viewers are unavailable. | [Native Windows CI](https://github.com/rejenttai/rejentt/actions/runs/48287054417/job/148244442304) runs the extracted CLI/TUI ZIP and verifies that a workspace write is refused without creating a file. |

On native Windows, `TaskSession::new_in_workspace` returns
`TaskSessionWorkspaceErrorKind::PlatformUnavailable` once the workspace path
resolves. If path resolution fails, it returns `CaptureFailed` instead.

The bundles above are disposable test artifacts, not signed distributions.
CI exercised installation into new folders on the targets listed in Quick
start; upgrades and public distribution have not been verified. Use WSL2 for
the Linux workflow on Windows; WSL2 is not evidence of native Windows support.

## Execution and permissions

Ask is the default permission mode. Workspace restrictions, provider routing, credential handling, and process authorization are documented in the [CLI reference](docs/CLI_REFERENCE.md).

**Full Access is not sandboxed execution.** It is Linux-only for the registered direct-argv host process action and requires a trusted terminal confirmation for each task before provider startup. The process runs as the current OS user without a Rejentt sandbox, workspace boundary, or egress restriction.

<details>
<summary>Provider configuration, credentials, routing, and Cloudflare setup</summary>

Run `krypper setup` from any directory to choose a provider, search the offline model catalog, review the selection, and save your default model. On later runs, press Enter to keep the saved provider, model, or credential; model choices show names and IDs. Credential input is hidden. Saved provider values are encrypted in the per-user config file with a key stored in the system credential vault; if that vault is locked or unavailable, Rejentt fails closed and does not use a plaintext copy. Existing plaintext credential files require explicit consent in `krypper setup` before migration. Environment variables override saved credentials. Use `krypper setup --status` or `krypper setup --status --json` to inspect routing/readiness without showing credential values. Automatic routing is opt-in with `krypper setup --routing-mode automatic`; cross-provider data transfer and bounded fallback require separate flags. Choose a per-user task permission profile with `krypper setup --permission-mode ask|risk-based|full-access`; Ask is the default. Full Access is a preference only: each Linux task requires a trusted terminal confirmation before provider startup, then the registered direct-argv host process runs with the current OS user's filesystem and network access without a Rejentt sandbox, workspace boundary, or egress restriction. `krypper setup --reset` removes local settings, including the permission mode, stored credentials and routing evidence.

For a temporary Cloudflare Workers AI or AI Gateway setup that keeps credentials only in the current shell, source the Bash helper from the repository root:

```sh
source scripts/cloudflare-workers-ai-env.sh
```

It prompts for the account ID, a hidden API token, and an optional AI Gateway ID, then exports them in the current shell. Use `--provider cloudflare` for Workers AI or `--provider cloudflare-ai-gateway` for Gateway routing. The token remains available to child processes until you run `unset CLOUDFLARE_API_TOKEN CLOUDFLARE_ACCOUNT_ID CLOUDFLARE_AI_GATEWAY_ID` or close that shell.

</details>

## Documentation

- [CLI and runtime reference](docs/CLI_REFERENCE.md) — commands, model providers, checkpoints, streaming, and safety constraints
- [Context model evaluation](docs/context-model-evaluation.md) — offline preflight and opt-in same-model comparison runner
- [Model routing evaluation](docs/model-routing-evaluation.md) — offline preflight and opt-in manual/automatic route comparison
- [Provider routing migration](docs/provider-routing-migration.md) — compatibility, automatic routing setup, and rollback
- [Safe impact analysis](docs/safe-impact-analysis.md) — bounded multi-file plan review and revision checks
- [Changelog](CHANGELOG.md) — notable user-visible changes
- [Development guide](DEVELOPMENT.md) — code layout, architectural boundaries, and migration notes
- [Documentation directory](docs/) — focused technical guides

## Support Rejentt

Rejentt is an independent open-source project. You can help make it better by:

- Trying the current CLI and sharing reproducible feedback.
- Reporting bugs and proposing improvements through [GitHub Issues](https://github.com/rejenttai/rejentt/issues).
- Contributing code, tests, and documentation.
- Starring the [repository](https://github.com/rejenttai/rejentt) and sharing it with others.

### Financial support

Support Rejentt through [GitHub Sponsors](https://github.com/sponsors/BomThatchakorn). Sponsorships are received through the project maintainer's account, `@BomThatchakorn`, to help sustain independent open-source development, testing, infrastructure, and AI model experimentation.

Monthly and one-time sponsorship options are available through the Sponsors page. Sponsorship is voluntary and does not imply a commitment to specific features, delivery dates, or support services.

### Sponsors & supporters

Thank you to everyone who supports Rejentt, financially or through contributions, feedback, and community participation.

Visit the [GitHub Sponsors profile](https://github.com/sponsors/BomThatchakorn) for public sponsor recognition and current sponsorship options. Sponsor names or logos may be acknowledged here with their consent and appropriate attribution; private sponsorships will not be disclosed.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for the Rust toolchain, validation commands, and pull request guidance.

## License

Rejentt is licensed under the [Apache License, Version 2.0](LICENSE).

Third-party components and vendored data retain their own licenses. In particular, the checked-in [models.dev snapshot](snapshots/models-dev/) is MIT-licensed; its upstream copyright and license notice are preserved in [`snapshots/models-dev/LICENSE`](snapshots/models-dev/LICENSE). See [third-party licensing notes](docs/third-party-licenses.md) for review scope and limitations.

---

<p align="center">
  <strong>Created by Bom Thatchakorn</strong><br>
  <a href="https://github.com/rejenttai">RejenttAI</a> · Origin: Thailand 🇹🇭
</p>
