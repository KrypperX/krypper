# CLI Live Provider Text JSONL Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add opt-in `TextDelta` JSONL output from supported provider decision streams without changing existing CLI output by default.

**Architecture:** Keep provider-specific frame parsing and action validation in the Brain adapters. Add one callback seam through the existing decision-source wrappers, then let the CLI callback write versioned text events to the existing JSON stream. Preflight unsupported modes before a provider request.

**Tech Stack:** Rust 1.89+, existing provider SSE decoders, existing `StreamEvent`/`StreamEmitter`, CLI integration tests.

**Spec:** `docs/superpowers/specs/2026-12-04-cli-live-text-jsonl-design.md`

## Global Constraints

- Text streaming requires the explicit `--json --stream-text-jsonl` option pair.
- Only built-in Responses and Anthropic adapters support CLI text streaming in this increment; configured provider profiles retain the non-streaming path.
- Preserve existing action validation, action budget, permission checks, provider request count, output routing, and default CLI behavior.
- Never emit tool arguments, Anthropic thinking/signature deltas, prompts, or credentials.
- No new dependencies, automatic fallback support, persistence, or replay-cursor claims.

## Review Focus

- A provider tool-argument delta cannot become a `TextDelta` event.
- Anthropic `thinking_delta` and `signature_delta` stay out of CLI output.
- Partial streamed text cannot authorize or alter a tool action.
- Unsupported adapters and automatic fallback fail before provider network access.
- Configured Responses and Anthropic profiles reject text streaming before provider access.
- An accepted pause checkpoint remains restorable if the text JSONL consumer disconnects.
- Text events share the invocation sequence without changing the existing stream when the flag is absent.

---

### Task 1: Pin the CLI option contract

**Files:**
- Test: `src/cli/task_tests.rs`
- Modify: `src/cli/task/options.rs`
- Modify: `src/cli/help.rs`

**Interfaces:**
- `TaskArguments` gains `stream_text_jsonl: bool`.
- `parse_task_arguments` accepts `--stream-text-jsonl` once and requires `--json`.

- [x] Add failing parser tests for accepted `--json --stream-text-jsonl`, missing `--json`, and duplicate use.
- [x] Run the focused parser tests and confirm they fail because the flag is unrecognized.
- [x] Add the option field, parsing, compatibility validation, usage line, and help text.
- [x] Run the focused parser tests and confirm they pass.

### Task 2: Add a provider text-delta decision seam

**Files:**
- Test: `src/brain/providers/tests.rs`
- Modify: `src/brain/providers.rs`
- Modify: `src/brain/providers/responses.rs`
- Modify: `src/brain/providers/anthropic.rs`

**Interfaces:**
- `ProviderDecisionSource` reports text-stream support and offers a callback-based decision method with the existing cancellation and metadata inputs.
- `ModelDecisionSource` forwards the callback through observation compaction and maps provider failures through the existing decision error path.
- Responses and Anthropic adapters use their existing validated SSE decision methods and recognized-text parsers.

- [x] Add failing tests that capture text chunks and prove the same final action is returned.
- [x] Add tests that function arguments, Anthropic thinking, and signature chunks never reach the callback.
- [x] Reject a Responses text event whose payload type is a tool-argument event, and bind Anthropic text deltas to an open block started as text.
- [x] Run the focused provider tests and confirm the new forwarding behavior is absent.
- [x] Implement the narrow trait seam and the two adapter implementations; keep unsupported adapters on the existing metadata-only path.
- [x] Run focused provider tests and confirm action validation and text filtering pass.

### Task 3: Deliver text deltas through task JSONL

**Files:**
- Test: `src/cli/task/turns.rs`
- Modify: `src/cli/fallback_runtime.rs`
- Modify: `src/cli/task.rs`
- Modify: `src/cli/task/turns.rs`

**Interfaces:**
- `TaskDecisionSource` forwards text only for a single resolved source; automatic fallback remains rejected during preflight.
- `TaskTurnOptions` gains `stream_text_jsonl: bool`.
- The CLI callback emits `StreamEvent::TextDelta` to the existing stdout JSONL writer with a decision-scoped item ID and the existing shared sequence.

- [x] Add a failing CLI turn test that uses a fake text-capable source and asserts stdout JSONL contains ordered text deltas plus the unchanged validated action result.
- [x] Add a default-mode assertion that the same fake source emits no text events when the flag is absent.
- [x] Add preflight tests proving unsupported providers and automatic fallback are rejected before the fake provider is called.
- [x] Add a CLI-level automatic-route fixture that confirms the fallback preflight sends no provider request.
- [x] Run the focused CLI turn tests and confirm they fail for the missing option flow.
- [x] Thread the option through the task runner, reject unsupported configurations before requests, and write callback events through the existing JSONL sink.
- [x] Run the focused CLI turn and option tests; verify output failures are retained and action selection remains unchanged.

### Task 4: Document output and verify the full change

**Files:**
- Modify: `docs/CLI_REFERENCE.md`
- Modify: `DEVELOPMENT.md`
- Verify: focused Rust tests, all-target suite, formatting, Clippy, and exact-head GitHub checks.

- [x] Document `--stream-text-jsonl`, supported adapters, partial-output semantics, and the absence of persistence/replay guarantees.
- [x] Run focused provider and CLI tests, then `cargo test --all-targets --locked`.
- [x] Run `cargo fmt --all -- --check`, `cargo check --all-targets --locked`, and strict Clippy.
- [x] Confirm profile endpoints reject text streaming before provider access and an accepted pause checkpoint survives output failure.
- [ ] Review the final diff and confirm defaults, provider request count, tool authorization, and existing JSONL output remain unchanged without the flag.
