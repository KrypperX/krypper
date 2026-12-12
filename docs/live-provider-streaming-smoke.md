# Live provider streaming smoke checks

Use this runbook only with explicit approval to send a synthetic task to a
hosted provider. These are real, potentially billable calls. CI should
continue to use local fixtures; this check is not part of ordinary CI.

## Select one built-in route

Choose an enabled model that supports tool calling in the selected account.
Export the relevant credential from your secret store into the test shell;
never paste it into a command, report, or repository file.

| Provider selector | Credential environment variable | What the live call exercises |
| --- | --- | --- |
| `openai` | `OPENAI_API_KEY` | OpenAI Responses |
| `xai` | `XAI_API_KEY` | xAI Responses |
| `anthropic` | `ANTHROPIC_API_KEY` | Anthropic Messages |

Run the check from a local build with an explicit provider and model. A
gateway using a compatible-chat endpoint, a local model, or a configured
profile does not verify these built-in decisions.

## Run one synthetic task

In a Bash shell, set `PROVIDER` and `MODEL` to the chosen selector and model
and ensure `rejentt` points to the revision you intend to verify. Use a fresh
empty workspace and the bounded Ask permission mode:

```bash
(
  set -euo pipefail
  : "${PROVIDER:?Choose openai, xai, or anthropic}"
  : "${MODEL:?Choose an enabled function-calling model}"
  case "$PROVIDER" in
    openai) : "${OPENAI_API_KEY:?Export the OpenAI test credential}" ;;
    xai) : "${XAI_API_KEY:?Export the xAI test credential}" ;;
    anthropic) : "${ANTHROPIC_API_KEY:?Export the Anthropic test credential}" ;;
    *) printf '%s\n' "Choose a built-in provider from the table." >&2; exit 2 ;;
  esac
  smoke_root=$(mktemp -d)
  trap 'rm -rf -- "$smoke_root"' EXIT
  mkdir "$smoke_root/workspace"
  if rejentt task --no-config --permission-mode ask \
      --provider "$PROVIDER" --model "$MODEL" \
      --workspace "$smoke_root/workspace" --max-actions 1 \
      --goal 'Without reading or modifying files, call complete_task with the result smoke-ok.' \
      --json --task-outcome-events --stream-text-jsonl \
      </dev/null >"$smoke_root/events.jsonl"; then
    task_status=0
  else
    task_status=$?
  fi
  printf 'task_exit_status=%s\n' "$task_status"
  if grep -Fq '"type":"text_delta"' "$smoke_root/events.jsonl"; then
    printf '%s\n' "text_preview=observed"
  else
    printf '%s\n' "text_preview=not-observed"
  fi
  if outcome_line=$(grep -F '"type":"task_outcome"' "$smoke_root/events.jsonl" | tail -n 1); then
    case "$outcome_line" in
      *'"outcome":"succeeded"'*) outcome=succeeded ;;
      *'"outcome":"failed"'*) outcome=failed ;;
      *'"outcome":"cancelled"'*) outcome=cancelled ;;
      *'"outcome":"paused"'*) outcome=paused ;;
      *) outcome=unknown ;;
    esac
  else
    outcome=missing
  fi
  printf 'task_outcome=%s\n' "$outcome"
  if [ "$task_status" -eq 0 ] && [ "$outcome" = succeeded ]; then
    printf '%s\n' "decision_smoke=passed"
  else
    printf '%s\n' "decision_smoke=failed" >&2
    exit 1
  fi
)
```

Do not confirm requests to run commands or expand permissions. The temporary
workspace and captured stdout are removed when the shell exits.

## NVIDIA NIM: separate non-streaming CLI check

For an explicitly approved NVIDIA NIM test, use a trusted Rejentt binary on the
Linux test host, an explicit model enabled on your test account, and an
`NVIDIA_API_KEY` supplied by the host's secret store. Do not enter the key into
the command or run this in PR CI.

```bash
python3 scripts/smoke-nvidia-nim-usage.py /path/to/rejentt "$NVIDIA_TEST_MODEL" --live
```

The script requests one decision in an empty workspace with no user config.
It reports only confirmed outcome and final token counts; unknown counts
remain null in the summary. It does not retry, print raw output, or test a
streaming route or the TUI. A model that completes without reporting any counts
does not pass this accounting check.

## Score and record narrowly

- Pass the decision smoke only when the command exits successfully and the
  final `task_outcome` reports `succeeded`. A text preview alone does not
  establish a complete tool call or task success.
- Track text delivery separately. A successful completion without a text
  delta can be normal when the model makes a tool call without a text
  preamble. Mark that preview check as not observed, rather than passing it.
- Record the exact revision, provider and model, exit status and whether a
  preview appeared. Record sanitized error categories when it fails; do not
  store secrets, prompts, raw provider output or tool arguments in a PR.
- Do not retry a partial response automatically. One success does not pass
  cancellation, truncation, malformed-event, or disconnect coverage. Keep
  those offline fixtures and live-provider acceptance criteria separate.

See the [CLI reference](CLI_REFERENCE.md)
and the [streaming implementation notes](../DEVELOPMENT.md#structured-streaming-foundation).
