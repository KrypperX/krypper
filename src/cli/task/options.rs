use super::super::model_selection::{parse_provider_selection, ProviderSelection};
use super::verified_task::normalize_verification_path;
use crate::brain::{provider_descriptor, ModelProvider, OpenAiCompatibleProvider};
use crate::harness::context::MAX_OBSERVATION_BYTES;
use crate::harness::verification::MAX_COMPLETION_CHECKS;
use crate::tools::permission_policy::PermissionMode;
use std::borrow::Cow;
use std::ffi::OsString;
use std::path::PathBuf;

pub(super) struct TaskArguments {
    pub(super) goal: Option<String>,
    pub(super) max_actions: Option<usize>,
    pub(super) model: Option<String>,
    pub(super) provider: Option<ProviderSelection>,
    pub(super) requested_permission_mode: Option<PermissionMode>,
    pub(super) sandbox_profile_offline: bool,
    pub(super) workspace: Option<PathBuf>,
    pub(super) checkpoint_out: Option<PathBuf>,
    pub(super) resume: Option<PathBuf>,
    pub(super) no_config: bool,
    pub(super) activity_jsonl: bool,
    pub(super) stream_events_jsonl: bool,
    pub(super) stream_text_jsonl: bool,
    pub(super) json: bool,
    pub(super) task_start_event: bool,
    pub(super) task_outcome_events: bool,
    pub(super) task_history_events: bool,
    pub(super) task_history_after: Option<String>,
    pub(super) cursor_errors_json: bool,
    pub(super) model_usage_jsonl: bool,
    pub(super) task_model_usage_events: bool,
    pub(super) repository_context_json: Option<PathBuf>,
    pub(super) observation_context_budget_bytes: Option<usize>,
    pub(super) verified: bool,
    pub(super) verify_files: Vec<PathBuf>,
}

impl TaskArguments {
    pub(super) fn final_usage_route(&self) -> Option<(&'static str, &str)> {
        if !self.task_model_usage_events {
            return None;
        }
        let provider = final_usage_provider(self.provider.as_ref())?;
        let model = self.model.as_deref()?;
        Some((provider_descriptor(provider).selector, model))
    }
}

fn final_usage_provider(provider: Option<&ProviderSelection>) -> Option<ModelProvider> {
    match provider {
        Some(ProviderSelection::BuiltIn(
            provider @ (ModelProvider::Ollama
            | ModelProvider::OpenAi
            | ModelProvider::OpenAiCompatible(_)),
        )) => Some(*provider),
        _ => None,
    }
}

pub(super) fn parse_task_arguments(
    arguments: &[OsString],
) -> Result<TaskArguments, Cow<'static, str>> {
    let mut goal = None;
    let mut max_actions = None;
    let mut model = None;
    let mut provider = None::<ProviderSelection>;
    let mut requested_permission_mode = None;
    let mut sandbox_profile_offline = false;
    let mut workspace = None;
    let mut checkpoint_out = None;
    let mut resume = None;
    let mut no_config = false;
    let mut activity_jsonl = false;
    let mut stream_events_jsonl = false;
    let mut stream_text_jsonl = false;
    let mut json = false;
    let mut task_start_event = false;
    let mut task_outcome_events = false;
    let mut task_history_events = false;
    let mut task_history_after = None;
    let mut cursor_errors_json = false;
    let mut model_usage_jsonl = false;
    let mut task_model_usage_events = false;
    let mut repository_context_json = None;
    let mut observation_context_budget_bytes = None;
    let mut verified = false;
    let mut verify_files = Vec::new();
    let mut position = 0;
    while let Some(argument) = arguments.get(position) {
        let Some(option) = argument.to_str() else {
            return Err(Cow::Borrowed("arguments must be valid UTF-8"));
        };
        position += 1;
        match option {
            "--permission-mode" => {
                if requested_permission_mode.is_some() {
                    return Err(Cow::Borrowed("--permission-mode may be provided only once"));
                }
                let Some(value) = arguments.get(position).and_then(|value| value.to_str()) else {
                    return Err(Cow::Borrowed(
                        "--permission-mode needs ask, risk-based, or full-access",
                    ));
                };
                requested_permission_mode = match PermissionMode::parse(value) {
                    Ok(mode) => Some(mode),
                    Err(message) => return Err(Cow::Borrowed(message)),
                };
                position += 1;
            }
            "--sandbox-profile" => {
                if sandbox_profile_offline {
                    return Err(Cow::Borrowed("--sandbox-profile may be provided only once"));
                }
                let Some(value) = arguments.get(position).and_then(|value| value.to_str()) else {
                    return Err(Cow::Borrowed("--sandbox-profile needs offline"));
                };
                if value != "offline" {
                    return Err(Cow::Borrowed(
                        "the only supported sandbox profile is offline",
                    ));
                }
                sandbox_profile_offline = true;
                position += 1;
            }
            "--goal" => {
                if goal.is_some() {
                    return Err(Cow::Borrowed("--goal may be provided only once"));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed("the following argument is required: --goal"));
                };
                let Some(value) = value.to_str() else {
                    return Err(Cow::Borrowed("goal must be valid UTF-8"));
                };
                goal = Some(value.to_owned());
                position += 1;
            }
            "--max-actions" => {
                if max_actions.is_some() {
                    return Err(Cow::Borrowed("--max-actions may be provided only once"));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --max-actions",
                    ));
                };
                let limit = value
                    .to_str()
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|limit| *limit > 0);
                let Some(limit) = limit else {
                    return Err(Cow::Borrowed("action limit must be a positive integer"));
                };
                max_actions = Some(limit);
                position += 1;
            }
            "--model" => {
                if model.is_some() {
                    return Err(Cow::Borrowed("--model may be provided only once"));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed("the following argument is required: --model"));
                };
                let Some(value) = value.to_str() else {
                    return Err(Cow::Borrowed("model name must be valid UTF-8"));
                };
                model = Some(value.to_owned());
                position += 1;
            }
            "--provider" => {
                if provider.is_some() {
                    return Err(Cow::Borrowed("--provider may be provided only once"));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --provider",
                    ));
                };
                let Some(value) = value.to_str() else {
                    return Err(Cow::Borrowed("provider name must be valid UTF-8"));
                };
                let Some(selected_provider) = parse_provider_selection(value) else {
                    return Err(Cow::Owned(format!(
                        "unsupported provider or invalid profile ID '{value}'"
                    )));
                };
                provider = Some(selected_provider);
                position += 1;
            }
            "--workspace" => {
                if workspace.is_some() {
                    return Err(Cow::Borrowed("--workspace may be provided only once"));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --workspace",
                    ));
                };
                workspace = Some(PathBuf::from(value.as_os_str()));
                position += 1;
            }
            "--checkpoint-out" => {
                if checkpoint_out.is_some() {
                    return Err(Cow::Borrowed("--checkpoint-out may be provided only once"));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --checkpoint-out",
                    ));
                };
                checkpoint_out = Some(PathBuf::from(value.as_os_str()));
                position += 1;
            }
            "--resume" => {
                if resume.is_some() {
                    return Err(Cow::Borrowed("--resume may be provided only once"));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --resume",
                    ));
                };
                resume = Some(PathBuf::from(value.as_os_str()));
                position += 1;
            }
            "--stream-events-jsonl" => {
                if stream_events_jsonl {
                    return Err(Cow::Borrowed(
                        "--stream-events-jsonl may be provided only once",
                    ));
                }
                stream_events_jsonl = true;
            }
            "--stream-text-jsonl" => {
                if stream_text_jsonl {
                    return Err(Cow::Borrowed(
                        "--stream-text-jsonl may be provided only once",
                    ));
                }
                stream_text_jsonl = true;
            }
            "--json" => {
                if json {
                    return Err(Cow::Borrowed("--json may be provided only once"));
                }
                json = true;
            }
            "--task-start-event" => {
                if task_start_event {
                    return Err(Cow::Borrowed(
                        "--task-start-event may be provided only once",
                    ));
                }
                task_start_event = true;
            }
            "--task-outcome-events" => {
                if task_outcome_events {
                    return Err(Cow::Borrowed(
                        "--task-outcome-events may be provided only once",
                    ));
                }
                task_outcome_events = true;
            }
            "--task-history-events" => {
                if task_history_events {
                    return Err(Cow::Borrowed(
                        "--task-history-events may be provided only once",
                    ));
                }
                task_history_events = true;
            }
            "--cursor-errors" => {
                if cursor_errors_json {
                    return Err(Cow::Borrowed("--cursor-errors may be provided only once"));
                }
                if arguments.get(position).and_then(|arg| arg.to_str()) != Some("json") {
                    return Err(Cow::Borrowed("--cursor-errors requires json"));
                }
                position += 1;
                cursor_errors_json = true;
            }
            "--task-history-after" => {
                if task_history_after.is_some() {
                    return Err(Cow::Borrowed(
                        "--task-history-after may be provided only once",
                    ));
                }
                let Some(value) = arguments.get(position).and_then(|arg| arg.to_str()) else {
                    return Err(Cow::Borrowed("--task-history-after requires a cursor"));
                };
                task_history_after = Some(value.to_owned());
                position += 1;
            }
            "--activity-jsonl" => {
                if activity_jsonl {
                    return Err(Cow::Borrowed("--activity-jsonl may be provided only once"));
                }
                activity_jsonl = true;
            }
            "--task-model-usage-events" => {
                if task_model_usage_events {
                    return Err(Cow::Borrowed(
                        "--task-model-usage-events may be provided only once",
                    ));
                }
                task_model_usage_events = true;
            }
            "--model-usage-jsonl" => {
                if model_usage_jsonl {
                    return Err(Cow::Borrowed(
                        "--model-usage-jsonl may be provided only once",
                    ));
                }
                model_usage_jsonl = true;
            }
            "--repository-context-json" => {
                if repository_context_json.is_some() {
                    return Err(Cow::Borrowed(
                        "--repository-context-json may be provided only once",
                    ));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --repository-context-json",
                    ));
                };
                let Some(value) = value.to_str() else {
                    return Err(Cow::Borrowed("repository context path must be valid UTF-8"));
                };
                repository_context_json = Some(PathBuf::from(value));
                position += 1;
            }
            "--observation-context-budget-bytes" => {
                if observation_context_budget_bytes.is_some() {
                    return Err(Cow::Borrowed(
                        "--observation-context-budget-bytes may be provided only once",
                    ));
                }
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --observation-context-budget-bytes",
                    ));
                };
                let budget = value
                    .to_str()
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|budget| (1..=MAX_OBSERVATION_BYTES).contains(budget));
                let Some(budget) = budget else {
                    return Err(Cow::Borrowed("observation context budget must be an integer from 1 through 2097152 bytes"));
                };
                observation_context_budget_bytes = Some(budget);
                position += 1;
            }
            "--verified" => {
                if verified {
                    return Err(Cow::Borrowed("--verified may be provided only once"));
                }
                verified = true;
            }
            "--verify-file" => {
                let Some(value) = arguments.get(position) else {
                    return Err(Cow::Borrowed(
                        "the following argument is required: --verify-file",
                    ));
                };
                let Some(value) = value.to_str() else {
                    return Err(Cow::Borrowed("verification file paths must be valid UTF-8"));
                };
                let path = match normalize_verification_path(value) {
                    Ok(path) => path,
                    Err(message) => return Err(Cow::Borrowed(message)),
                };
                if verify_files.iter().any(|existing| existing == &path) {
                    return Err(Cow::Borrowed(
                        "each --verify-file path may be provided only once",
                    ));
                }
                if verify_files.len() == MAX_COMPLETION_CHECKS {
                    return Err(Cow::Borrowed(
                        "at most 32 --verify-file paths may be provided",
                    ));
                }
                verify_files.push(path);
                position += 1;
            }
            "--no-config" => {
                if no_config {
                    return Err(Cow::Borrowed("--no-config may be provided only once"));
                }
                no_config = true;
            }
            _ => {
                return Err(Cow::Owned(format!("unrecognized arguments: {option}")));
            }
        }
    }
    if json && stream_events_jsonl {
        return Err(Cow::Borrowed(
            "--json cannot be combined with --stream-events-jsonl",
        ));
    }
    if task_start_event && !json {
        return Err(Cow::Borrowed("--task-start-event requires --json"));
    }
    if task_model_usage_events {
        if verified {
            return Err(Cow::Borrowed(
                "--task-model-usage-events is not supported with --verified",
            ));
        }
        if !json {
            return Err(Cow::Borrowed("--task-model-usage-events requires --json"));
        }
        let has_usage_route = final_usage_provider(provider.as_ref()).is_some();
        let is_workers_ai_route = matches!(
            provider,
            Some(ProviderSelection::BuiltIn(ModelProvider::OpenAiCompatible(
                OpenAiCompatibleProvider::Cloudflare
                    | OpenAiCompatibleProvider::CloudflareAiGateway,
            )))
        );
        let bounded_model_id = model.as_deref().is_some_and(|name| {
            let stem = if is_workers_ai_route {
                name.strip_prefix("@cf/").unwrap_or(name)
            } else {
                name
            };
            name.len() <= 256
                && stem
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._/:@".contains(&byte))
        });
        if !has_usage_route || !bounded_model_id {
            return Err(Cow::Borrowed(
                "--task-model-usage-events requires an explicit built-in Ollama, OpenAI Responses or OpenAI-compatible --provider and model ID",
            ));
        }
    }
    if task_outcome_events && !json {
        return Err(Cow::Borrowed("--task-outcome-events requires --json"));
    }
    if task_history_events && !json {
        return Err(Cow::Borrowed("--task-history-events requires --json"));
    }
    if task_history_after.is_some() && (!task_history_events || resume.is_none()) {
        return Err(Cow::Borrowed(
            "--task-history-after requires --task-history-events and --resume",
        ));
    }
    if cursor_errors_json && task_history_after.is_none() {
        return Err(Cow::Borrowed(
            "--cursor-errors requires --task-history-after",
        ));
    }
    if stream_text_jsonl && !json {
        return Err(Cow::Borrowed("--stream-text-jsonl requires --json"));
    }
    Ok(TaskArguments {
        goal,
        max_actions,
        model,
        provider,
        requested_permission_mode,
        sandbox_profile_offline,
        workspace,
        checkpoint_out,
        resume,
        no_config,
        activity_jsonl,
        stream_events_jsonl,
        stream_text_jsonl,
        json,
        task_start_event,
        task_outcome_events,
        task_history_events,
        task_history_after,
        cursor_errors_json,
        model_usage_jsonl,
        task_model_usage_events,
        repository_context_json,
        observation_context_budget_bytes,
        verified,
        verify_files,
    })
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn typed_usage_requires_json_and_an_explicit_bounded_supported_route() {
        let parse = |args: &[&str]| {
            parse_task_arguments(&args.iter().map(OsString::from).collect::<Vec<_>>())
        };
        let arguments = parse(&[
            "--json",
            "--task-model-usage-events",
            "--provider",
            "groq",
            "--model",
            "openai/gpt-oss-120b",
        ])
        .unwrap();
        assert_eq!(
            arguments.final_usage_route(),
            Some(("groq", "openai/gpt-oss-120b"))
        );
        let ollama = parse(&[
            "--json",
            "--task-model-usage-events",
            "--provider",
            "ollama",
            "--model",
            "qwen3:8b",
        ])
        .unwrap();
        assert_eq!(ollama.final_usage_route(), Some(("ollama", "qwen3:8b")));
        let openai = parse(&[
            "--json",
            "--task-model-usage-events",
            "--provider",
            "openai",
            "--model",
            "test-model",
        ])
        .unwrap();
        assert_eq!(openai.final_usage_route(), Some(("openai", "test-model")));
        assert!(parse(&[
            "--json",
            "--task-model-usage-events",
            "--provider",
            "xai",
            "--model",
            "test-model",
        ])
        .is_err());
        for provider in ["cloudflare", "cloudflare-ai-gateway"] {
            let model = "@cf/meta/llama-3.1-8b-instruct";
            let arguments = parse(&[
                "--json",
                "--task-model-usage-events",
                "--provider",
                provider,
                "--model",
                model,
            ])
            .unwrap();
            assert_eq!(arguments.final_usage_route(), Some((provider, model)));
        }
        assert!(parse(&[
            "--json",
            "--task-model-usage-events",
            "--provider",
            "cloudflare",
            "--model",
            "@cf/",
        ])
        .is_err());
        for args in [
            vec![
                "--json",
                "--task-model-usage-events",
                "--provider",
                "ollama",
                "--model",
                "model",
                "--verified",
                "--verify-file",
                "Cargo.toml",
            ],
            vec![
                "--task-model-usage-events",
                "--provider",
                "groq",
                "--model",
                "model",
            ],
            vec!["--json", "--task-model-usage-events", "--model", "model"],
            vec![
                "--json",
                "--task-model-usage-events",
                "--provider",
                "anthropic",
                "--model",
                "model",
            ],
            vec![
                "--json",
                "--task-model-usage-events",
                "--provider",
                "groq",
                "--model",
                "/tmp/fixture",
            ],
            vec![
                "--json",
                "--task-model-usage-events",
                "--provider",
                "local-profile",
                "--model",
                "model",
            ],
            vec![
                "--json",
                "--task-model-usage-events",
                "--task-model-usage-events",
            ],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }
}
