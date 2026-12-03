# Checkpoint history cursor implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Continue `task-history` from an acknowledged cursor across checkpoints that append to the same authoritative history, while expiring cursors whose acknowledged prefix changed or disappeared.

**Architecture:** Keep `TaskSession` as the sole history owner. `task-history` v2 cursors bind session/task IDs, independent history positions, and a digest of the versioned metadata events through those positions. Preserve v1 cursors for their original exact checkpoint bytes.

**Tech Stack:** Rust 1.89, existing `ring` SHA-256, `serde_json`, base64 URL-safe tokens, existing TaskSession and streaming projection.

**Spec:** `docs/superpowers/specs/2026-12-04-history-prefix-cursor-design.md`

## Global Constraints

- Do not add a dependency, change checkpoint format, or mutate TaskSession.
- Preserve separate lifecycle/activity positions and read-only event projection.
- Keep output metadata-only and preserve the existing snapshot/event response shapes.
- Version 1 cursors remain valid only for the exact checkpoint bytes they identify.
- A cursor is not authorization; never treat it as permission or an event sequence.
- `MAX_TASK_SESSION_CHECKPOINT_BYTES` remains 1 MiB and bounds cursor validation work.
- Do not claim active tailing or recovery of events absent from a saved checkpoint.

## Review Focus

- Checkpoint appends validate only if every event already acknowledged has the same projected content.
- Changed, shortened, cross-task, and cross-session prefixes expire before any page is written.
- Lifecycle and activity are hashed independently; envelope sequence is excluded.
- Legacy v1 cursor behavior remains exact-byte-bound.
- Cursor validation does not start a provider, prompt, or workspace effect.

## File Map

- `tests/cli.rs`: cross-process checkpoint paging, append continuation, prefix mismatch/truncation, and legacy token compatibility.
- `src/streaming/projection.rs`: expose the existing single-record projections internally so the cursor digest hashes exactly the event records consumers receive.
- `src/cli/task_history.rs`: decode v1/v2 cursors, validate v2 prefixes, issue v2 cursors, and return a clear expired-cursor result.
- `docs/CLI_REFERENCE.md` and `DEVELOPMENT.md`: document append continuation, expiration, v1 compatibility, and remaining non-goals.

## Interfaces

- Task 1 tests exercise only the existing `task-history` CLI interface. Cursor
  bytes and digest helpers stay private in `src/cli/task_history.rs` and the
  internal streaming projection; no public Rust API changes are required.
- Task 2 documentation describes the behavior implemented by Task 1 and must
  preserve the existing no-live-tail/no-unsaved-recovery limits.

## Tasks

### Task 1 — Implement append-safe cursors with a test-first cycle

- [x] Add an end-to-end test that checkpoints a task, reads a cursor, resumes and appends history to a new checkpoint, then reads only the new records with the earlier cursor.
- [x] Add a fork test proving a cursor expires when the acknowledged activity prefix differs in a sibling checkpoint.
- [x] Add a rewind/truncation test proving a cursor expires when its acknowledged positions do not exist in the supplied checkpoint.
- [x] Add separate cross-session and cross-task tests proving a cursor cannot be reused for a different checkpoint identity.
- [x] Add a compatibility test proving a v1 cursor works only for the exact checkpoint bytes and expires after a byte change.
- [x] Run `cargo test --locked --offline --test cli task_history` and observe failures that demonstrate the current whole-checkpoint binding rejects a valid append continuation.
- [x] Factor one lifecycle-record and one activity-record projector for reuse by event emission and cursor hashing.
- [x] Add an internal SHA-256 history-prefix digest over the projected lifecycle and activity records through requested positions. Bind it to domain, session ID, task ID, and independent positions; exclude delivery-only sequence numbers.
- [x] Parse exact-length v1 and v2 tokens. Keep v1 whole-checkpoint digest validation and add v2 ID, position, and prefix validation.
- [x] Map missing positions or mismatched prefix to a usage-level expired-cursor error before writing output.
- [x] Issue v2 tokens for all new pages.
- [x] Run `cargo test --locked --offline --test cli task_history` and verify the append, fork, rewind, paging, redaction, and v1 compatibility cases.
- [x] Commit the cursor implementation and focused regressions after the red-green cycle.

### Task 2 — Document and verify the delivery

- [x] Update CLI and development docs to explain prefix continuation and expiry while keeping unsaved-event recovery and live tailing explicitly out of scope.
- [x] Run `cargo fmt --all -- --check`.
- [x] Run `cargo check --all-targets --locked`.
- [x] Run `cargo clippy --all-targets --locked -- -D warnings`.
- [x] Run `cargo test --all-targets --locked`.
- [ ] Commit the documentation and plan/spec with the verification evidence recorded.
- [ ] Review the final diff and attach review/CI evidence to a focused PR linked to Engineer #75.

## Verification Evidence

Against base `b49ccf44c57ad1a5f62245c96f7bd05b67087a69`:

- `cargo test --locked --offline --test cli task_history -- --nocapture` — 5 passed.
- After the independent Spec review, added separate session-only and task-only mismatch cases; the focused command then passed 6/6 and `cargo test --all-targets --locked` passed again (1,049 library unit tests, 101 CLI tests, and all remaining targets).
- `cargo test --locked --offline --lib streaming::tests::projection -- --nocapture` — 9 passed.
- `cargo fmt --all -- --check` — passed.
- `cargo check --all-targets --locked` — passed.
- `cargo clippy --all-targets --locked -- -D warnings` — passed after simplifying the digest helper's `Some(...?)` return flagged by Clippy.
- `cargo test --all-targets --locked` — passed (1,049 library unit tests and the remaining CLI, integration, and example targets completed successfully).
- Final Standards review identified duplicate sequence-validation loops; the shared iteration helper preserves independent lifecycle/activity hash domains. After that refactor, the focused 6-case CLI suite, formatting, all-target check, strict Clippy, and full all-target suite were rerun successfully (1,049 library unit tests and 101 CLI tests).

Final independent review and exact-head GitHub checks remain pending until the focused PR is opened.

## Verification Checklist

- [x] Same bytes and same prefix: cursor paging remains repeatable.
- [x] Same prefix with later appended records: cursor returns only records after its positions.
- [x] Changed or missing acknowledged records: cursor expires and stdout stays empty.
- [x] Session-only and task-only mismatches: each expires the cursor and leaves stdout empty.
- [x] V1 token: accepted on exact bytes, rejected on changed bytes.
- [x] No model provider, approval prompt, TaskSession mutation, or workspace action is used by `task-history`.
- [x] Cursor hashes only the metadata projection, not private outcomes, workspace paths/content, prompts, or provider text.
