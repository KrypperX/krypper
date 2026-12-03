# Context documentation drift report

Compared the context documentation with Product source at `c88f368e117fbd28e24b3e1fb0e8b6d28cf92836`.
The discrepancies below were corrected in the same documentation update.

## docs/context-retrieval-baseline.md

- The note presented a frozen `ef75809` snapshot as current and described optional skill/memory prompt composition as part of the call path without clarifying that no in-tree production request caller wires those helpers. Updated the note to distinguish current active CLI/provider paths from opt-in APIs and source the baseline at `c88f368`.
- The 4,096 tree-entry limit was labelled per-directory. Source counts 4,096 entries across a tree traversal and separately caps one-directory listings at 1,024; the note now records both bounds and the 10,000-result-location cap.
- Workspace guidance, repository-context JSON, module-map, provider request/response and checkpoint/resume limits were missing. Added their current bounds and source links.
- The note said reaching the snippet budget always removed the last snippet and set `truncated`. Source sets that flag when the encoded 4 KiB snippet array would overflow; reaching four snippets stops retrieval without setting it. Corrected the description.
- The observation limit was described as a payload size without noting estimated-size accounting, optional serialized compaction budget, or the final provider request-body limit. Added these distinctions and recorded that no shared input-token budget is enforced.

## docs/context-model-evaluation.md

- The four fixtures were called “held-out,” but the suite pins a base revision and declared baseline failures without defining or documenting a held-out partition. Changed the description to “pinned fixture tasks” and stated this limitation.

## docs/context-module-map-evaluation.md

No drift detected.
