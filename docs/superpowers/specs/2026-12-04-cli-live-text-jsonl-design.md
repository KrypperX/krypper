# CLI Live Provider Text JSONL

## User outcome

An opt-in machine consumer can render provider text as it arrives during a task decision, while the existing validated tool-call result remains the only source of actions.

## Current behavior

`task --json` emits versioned JSONL lifecycle/activity metadata after each turn. The stream envelope already supports `TextDelta`, and the Responses and Anthropic adapters already recognize their provider-specific text deltas. The CLI does not currently connect those deltas to its JSONL output.

## Approaches

1. Forward recognized text deltas from the same native SSE decision request through the existing `TextDelta` event. This uses one request and keeps the provider adapter's final tool-call validation authoritative.
2. Make a separate text-only provider request for presentation. This adds a second request and its text may not match the action-producing response.

Choose approach 1. It reuses the existing adapter and event protocol and does not add provider cost or a second source of task decisions.

## Contract

- Add `--stream-text-jsonl`; it requires `--json`.
- When enabled, emit recognized provider text deltas as version 1 `TextDelta` JSONL records on stdout. Their `item_id` identifies the decision within this invocation; stream sequence remains invocation-local.
- Use only the same Responses or Anthropic Messages SSE request that produces the candidate action. Keep final tool-call assembly, schema validation, and action selection unchanged.
- Forward only recognized output-text/text-delta events. Do not forward function arguments, Anthropic thinking or signature deltas, prompts, tool results, credentials, or raw provider frames.
- Match each Responses event label to its payload `type`; accept an Anthropic `text_delta` only for an open content block that started as `text`.
- Reject unsupported provider adapters, configured provider profiles, verified mode, and automatic fallback before a provider request. A single resolved automatic route is allowed only when its built-in adapter supports text deltas.
- Without the new flag, keep the current `--json`, `--stream-events-jsonl`, and default human output behavior unchanged.
- Text deltas are previews of provider output. They are not action authorization, a completion claim, a replay cursor, or persisted task history. A partial text stream may precede a provider or task failure.

## Failure behavior

- A provider error continues through the existing typed decision-failure path; already delivered text remains a partial stream.
- A JSONL writer error is recorded and later text deltas are suppressed. The current task turn follows existing safe-boundary behavior: if a pause checkpoint is accepted, it is saved before the output error is returned.
- Unsupported streaming is reported before network access or workspace actions.

## Acceptance

- CLI parsing accepts the new flag only with `--json` and rejects duplicate or incompatible use.
- Responses and Anthropic adapter tests show recognized text deltas arrive in order while mismatched Responses payloads, tool arguments, and Anthropic thinking/signature deltas are absent.
- A CLI turn test observes versioned `TextDelta` records on stdout, increasing envelope sequence, and the same validated action as the non-text path.
- Tests verify default JSONL contains no text deltas and unsupported/fallback selections make no provider request.
- Profile-backed Responses and Anthropic sources do not advertise CLI text streaming, so preflight preserves their existing non-streaming request path.
- An accepted Continue pause writes a restorable checkpoint before a JSONL writer failure is returned.
- CLI reference and help describe the flag and its provider, data, and recovery limits.

## External protocol references

- OpenAI Responses streaming events: https://developers.openai.com/api/docs/guides/streaming-responses
- Anthropic Messages streaming events: https://platform.claude.com/docs/en/build-with-claude/streaming
- xAI Responses API reference: https://docs.x.ai/developers/rest-api-reference/inference/responses
