# Context and retrieval baseline (refreshed 2026-12-03)

This source-reviewed baseline is pinned to Product `c88f368e117fbd28e24b3e1fb0e8b6d28cf92836`.
It maps current context assembly, workspace search, byte limits, guidance and checkpoint behavior.
It does not measure model quality, task completion, latency or token savings.

The earlier retrieval snapshot at `ef75809` is historical. The following reflects the current
Product source at the pinned revision; update the revision and this map together when those
contracts change.

## Ownership and active paths

- **Core / TaskSession** owns task, turn, workspace identity, lifecycle history and checkpoint
  state. Checkpoints do not store a model prompt or workspace observations.
- **Tools / workspace safety** owns bounded workspace search, safe file reads and applicable
  `AGENTS.md` guidance. Retrieved text does not grant capabilities or execution authority.
- **Harness** owns repository-context collection and the optional Rust module map. Collectors read
  through the active `TaskSession` and label repository content as advisory.
- **Brain / model context contract** owns prompt formatting and provider request encoding. The
  shared formatter inserts goal, observations and optional project guidance; optional repository
  excerpts are appended as untrusted data.
- **CLI `rejentt context`** emits bounded-search JSON by default or a module-map JSON with
  `--repository-map`. **CLI `rejentt task --repository-context-json PATH`** accepts either a
  `snippets` or `modules` array, validates its declared and measured byte counts, and passes it to
  an OpenAI-compatible provider. Task does not collect repository context automatically in this
  CLI path.
- The Harness exposes `create_plan_with_repository_context` for a host that opts into the helper;
  no in-tree production caller appears at this revision. Skill and memory prompt-composition
  helpers are also present, but are not wired into the in-tree CLI/Brain request path. Memory
  recall itself is host opt-in and returns no context when no store is supplied.

These are prompt inputs only. Model output, project guidance, repository excerpts, observations,
skills and memory remain untrusted. Existing Tools registration and authorization continue to own
effects.

## Bounds in force

| Layer | Bound | Current source |
| --- | --- | --- |
| Bounded repository excerpts | 4 KiB encoded snippets; at most 3 goal-derived queries, 4 snippets, 3 lines per snippet and 160 bytes per line; query term minimum 3 bytes | [`context.rs`](../src/harness/context.rs), [`model_context.rs`](../src/contracts/model_context.rs) |
| Workspace search | Query at most 4 KiB; each file at most 1 MiB; at most 16 MiB scanned per search; tree walk depth 16 and 4,096 entries total per tree traversal; one-directory listing at most 1,024 entries; at most 10,000 result locations per query | [`search.rs`](../src/tools/workspace_safety/search.rs), [`types.rs`](../src/tools/workspace_safety/types.rs) |
| Applicable project guidance | 16 KiB aggregate across root-to-target `AGENTS.md` files; root-to-target order; sibling guidance excluded | [`read.rs`](../src/tools/workspace_safety/read.rs), [`types.rs`](../src/tools/workspace_safety/types.rs) |
| Observation context | 2 MiB estimated-size ceiling; optional `--observation-context-budget-bytes` accepts 1 byte through 2 MiB and creates a model-facing copy | [`model_context.rs`](../src/contracts/model_context.rs), [`compaction.rs`](../src/contracts/model_context/compaction.rs), [`options.rs`](../src/cli/task/options.rs) |
| Compaction input | At most 16 MiB serialized source before compaction; the selected output budget is checked against serialized bytes as well as the estimated observation ceiling | [`compaction.rs`](../src/contracts/model_context/compaction.rs) |
| Skills (composition API) | At most 4 activated skills and 2 KiB total description/instruction text, shared evenly | [`activation.rs`](../src/tools/skills/activation.rs) |
| Memory (host opt-in) | At most 4 KiB rendered context; default recall policy is 16 records / 4 KiB; a query may request up to 64 records / 32 KiB | [`integration.rs`](../src/memory/integration.rs), [`contract.rs`](../src/memory/contract.rs), [`retrieval.rs`](../src/memory/retrieval.rs) |
| External repository-context JSON | At most 8 KiB for the JSON file and 4 KiB for the encoded `snippets` or `modules` array; declared bytes must match measured entry bytes | [`repository_context.rs`](../src/cli/task/repository_context.rs), [`model_context.rs`](../src/contracts/model_context.rs) |
| Rust module map | At most 64 source files / 2 MiB of source reads, 128 module entries and 4 KiB encoded map entries | [`repository_map.rs`](../src/harness/repository_map.rs) |
| Checkpoint | At most 1 MiB encoded TaskSession checkpoint | [`checkpoint.rs`](../src/core/lifecycle/checkpoint.rs) |
| Provider request/response | At most 4 MiB encoded request and 2 MiB response; Anthropic requests cap output at 4,096 tokens | [`limits.rs`](../src/brain/limits.rs), [`http.rs`](../src/brain/http.rs), [`request.rs`](../src/brain/request.rs) |

These limits belong to separate layers. There is no shared per-layer allocation or common input-
tokenizer/window budget. The provider request has a final 4 MiB encoded-body ceiling; exceeding it
rejects the request rather than reallocating context. Provider usage output reports token counts
only when the selected provider returns them.

## Provenance, stale results and unknown content

- A repository snippet includes `path`, inclusive `start_line`/`end_line`, query, excerpt and a
  revision formed from the first six bytes of SHA-256 over the file content read for that snippet.
  Goal-derived queries preserve token order and are de-duplicated. A term above the existing
  4 KiB search-query limit is skipped without shortening it, and collection reports truncation
  while still considering later eligible terms. This does not claim that filesystem
  search-result order is stable. The collector validates the task and running turn even if no eligible\n  query remains.
- After search, the collector safely reads each candidate again. An unsafe path, unreadable file,
  zero/out-of-range line or line that no longer contains the query is skipped and increments
  `stale_skipped` unless the read hit the file-size cap. A file above 1 MiB during search or
  excerpt reading, or a 16 MiB search scan-limit error, increments `oversized_skipped`.
  A size limit that ends a search marks the collection incomplete without skipping later
  eligible searches. A size rejection during excerpt reading does not itself end a search.
  Other search failures stop context collection.
- Repository snippet paths must be representable as UTF-8. A native path that cannot be
  represented is skipped before the excerpt read and counted with stale/unusable candidates.
  The collector does not substitute a replacement-character path that might name another file.
- Repository lines containing one of five known instruction-like markers are replaced with a
  neutralized placeholder and counted. Empty results are rendered explicitly as “no bounded matches
  were available”; the prompt does not invent replacement content. If an empty result has stale or
  unsafe skips, size-related skips, or a collection limit, the prompt keeps those warnings without
  displaying omitted paths or query text. An empty excerpt set is not proof that no file matches.
- A snippet line clipped to its byte budget ends in `[line clipped]`, within the same budget and
  at a valid UTF-8 boundary. This describes the excerpt, not the full source line or the
  collection-level `truncated` flag.
- At the pinned baseline, exceeding the 4 KiB encoded-snippet budget removed the last candidate and
  set `truncated`, while reaching the four-snippet cap did not set it. The collector now also sets
  it when the snippet cap leaves an unexamined file hit or an unrun selected query. Filling exactly
  four slots does not set the flag when no such work remains. The flag is not a count of valid
  omitted matches or a statement that the entire repository was covered. More than 10,000 search
  result locations is still an error, not a truncated result.
- The module map independently reports stale, oversized and truncated sources. It parses only
  bounded Rust module declarations and remains opt-in; its path-candidate output does not show that
  a model will select the right file. Like excerpts, the map skips source paths that cannot be
  represented as UTF-8 rather than publishing a substitute path. This opt-in map can skip an
  individual regular file whose size already exceeds 1 MiB before opening it; it reports that
  omission and marks the map incomplete. Invalid UTF-8 in a successfully read regular source
  also counts as an unusable omission, without emitting its path or contents. Its bytes still
  count toward the scan cap. Containment, ignore-file validation, read-time errors and aggregate
  ceilings are unchanged. Direct/native search and ordinary snippets remain strict.
  Delimited macro token groups are not top-level declarations. The map does not expand
  macros. Outer attributes may end on the declaration line. A direct or conditional Rust path
  override still suppresses conventional candidates without reading an override target;
  the map does not evaluate build settings. When more than 64 Rust source paths qualify, the map first
  considers matching files named lib.rs or main.rs, which can hold useful root declarations.
  These names are hints, not proof of Cargo crate roots. The remaining source paths are
  ordered from shallower to deeper, with native path order among equal depths and among
  conventional roots. At or below the cap, native path order is unchanged. Source limits,
  byte ceilings and path rules do not change.
- Observation compaction changes only a model-facing copy. It preserves structured outcome
  metadata, compacts older text first, and annotates shortened text with original byte count and a
  digest. The TaskSession observations remain authoritative. If required structure cannot fit, the
  context build fails instead of silently dropping it.
- Skill activation reports truncation and neutralizes known directive-like lines. Invalid JSON
  manifests are skipped individually; schema-invalid manifests and workspace-boundary errors fail
  closed. These composition helpers currently have no in-tree production request caller.
- Memory recall is deterministically ordered by newest provenance, then record ID. It reports
  truncation, expired records and provenance in the rendered context; it is advisory and only runs
  when a host supplies a store.
- `AGENTS.md` guidance is read through the workspace-safety boundary, in root-to-target order for
  planned targets. Symlinks, non-regular files, invalid UTF-8, oversized or changed-during-read
  guidance fail closed. Guidance is lower-priority and untrusted; it cannot change the task goal,
  permissions or execution policy.

## Checkpoint and resume semantics

TaskSession writes a versioned checkpoint only at a safe boundary with no running turn. Its bounded
record contains task descriptions/states, lifecycle events and history, metadata-only activity
summaries, and canonical workspace path plus device/inode identity. It excludes workspace action
inputs and observations. Restore validates the workspace binding and reconstructs state without
repeating a workspace action. CLI resume requires exactly one running task and creates a fresh
running turn; the next model prompt and retrieval context are built again from that turn's inputs.
Consequently, observation compaction and repository excerpts are not persisted across resumes.

## Measured retrieval and remaining gaps

The module-map retrieval comparison is documented in
[`context-module-map-evaluation.md`](context-module-map-evaluation.md). It uses small hand-authored
fixtures and measures path reachability, bytes read and retrieval time only; it is not a held-out
model-quality or user-outcome result. A separate opt-in same-model evaluation protocol is documented
in [`context-model-evaluation.md`](context-model-evaluation.md); live mode contacts Cloudflare and
can incur provider charges, so this source-mapping task did not run it.

The next contract gap is an explicit allocation/reporting policy across goal, applicable guidance,
observations and retrieved context, including a real input-token budget. Current attribution and
stale-hit checks already exist for repository snippets; persistent cross-turn compaction is not
stored in checkpoint state, and checkpoint history remains authoritative. Keep module-map,
observation compaction,
repository-context injection and memory opt-in; default CLI/provider behavior should remain unchanged
until a measured acceptance result supports a change.

## Source map

- Prompt assembly and repository snippets: [`harness/context.rs`](../src/harness/context.rs),
  [`contracts/model_context.rs`](../src/contracts/model_context.rs),
  [`brain/request.rs`](../src/brain/request.rs).
- Search and guidance boundary: [`workspace_safety/search.rs`](../src/tools/workspace_safety/search.rs),
  [`workspace_safety/read.rs`](../src/tools/workspace_safety/read.rs),
  [`workspace_safety/types.rs`](../src/tools/workspace_safety/types.rs).
- CLI context export and import: [`cli/context.rs`](../src/cli/context.rs),
  [`cli/task/repository_context.rs`](../src/cli/task/repository_context.rs),
  [`cli/task/selection.rs`](../src/cli/task/selection.rs).
- Checkpoint and resume: [`core/lifecycle/checkpoint.rs`](../src/core/lifecycle/checkpoint.rs),
  [`harness/recovery.rs`](../src/harness/recovery.rs).
