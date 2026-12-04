# Checkpoint history cursors across appended snapshots

## Intent

Let a `task-history` consumer continue from an acknowledged cursor when a newer
checkpoint contains the same task history prefix plus later records. This
supports reconnecting across checkpoint updates without replaying the complete
saved history.

## Current behavior

The CLI cursor hashes the complete checkpoint bytes. Any byte change expires
the cursor, even when the new checkpoint only appends authoritative lifecycle
or activity records. The consumer must restart from the beginning and
deduplicate records it has already accepted.

## Goals

- Issue a version 2 cursor bound to one TaskSession, one task, independent
  lifecycle/activity positions, and the projected history accepted through
  those positions.
- Accept that cursor against a later checkpoint only when both acknowledged
  history prefixes still match; then return records after the saved positions.
- Expire the cursor when its session/task differs, its positions are missing,
  or either acknowledged prefix changed or was truncated.
- Continue accepting version 1 cursors only when the checkpoint bytes match
  their original whole-checkpoint digest.
- Keep TaskSession history authoritative, the two log positions independent,
  and all existing metadata redaction and read-only behavior.

## Non-goals

- Tailing a running task or adding a watcher, subscription, queue, or second
  event store.
- Recovering events absent from the latest saved checkpoint.
- Exactly-once delivery, changing history retention, or replaying workspace
  actions.

## Approaches considered

1. Keep the whole-checkpoint digest. It is simple but makes every appended
   checkpoint expire the cursor and requires replaying an already accepted
   prefix.
2. Bind the cursor to hashes of the accepted projected history prefixes.
   This preserves append-only continuation and detects edits or truncation in
   acknowledged history without adding another authority. **Chosen.**
3. Add a durable event journal. It could support active tailing and unsaved-event
   recovery, but it introduces a second persisted history owner and is outside
   this slice.

## Cursor v2 contract

The opaque URL-safe token carries a version, TaskSession ID, task ID, lifecycle
position, activity position, and SHA-256 digest of the two independently
projected history prefixes. The digest uses a domain separator and the
versioned metadata `StreamEvent` representation; delivery-only envelope
sequence numbers are excluded. The outer digest also binds both IDs and both
positions.

On `--after`, the CLI restores the checkpoint, checks IDs and that the
positions exist, recomputes the projected prefix digest from TaskSession, and
compares it before producing output. Appends after the positions do not affect
the digest. A changed or shortened acknowledged prefix expires the cursor and
requires a fresh read. New output cursors use v2. V1 tokens remain readable for
the exact checkpoint bytes they already identify.

The cursor is a read position, not authorization. The 1 MiB checkpoint bound
also bounds the data scanned to validate a cursor. Projection-format changes
that alter hashed event bytes expire old v2 cursors; changing the fingerprint
encoding requires a cursor version change.

## Constraints and acceptance

- Do not add a dependency, mutate TaskSession, or change checkpoint format.
- Keep snapshot and event output shapes unchanged except that newly issued
  cursor tokens use version 2.
- Prove same-checkpoint paging, continuation across an appended checkpoint,
  expiry after a changed or shortened prefix, cross-task/session rejection,
  and version 1 exact-byte compatibility.
- State explicitly that saved-checkpoint replay does not tail running tasks or
  recover events that were never saved.
