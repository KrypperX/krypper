//! The `task` command: option parsing, model selection wiring and the turn loop output.

use super::checkpoint_files::{
    read_task_checkpoint, validate_checkpoint_output_path, write_task_checkpoint,
};
use super::config::{ModelDefaults, RoutingMode};
use super::fallback_runtime::{CliFallbackRuntime, CliFallbackRuntimeConfig, TaskDecisionSource};
use super::help::{contains_help_before_terminator, usage_error, write_task_help};
use super::model_routing::ModelRoutingService;
use super::model_selection::{
    configured_model_defaults, parse_provider_selection, prepare_model_source_for_selection,
    ProviderSelection,
};
use super::outcome::{write_observation, write_turn_outcome};
use super::settings::{
    load_offline_process_configuration, load_permission_mode, user_settings_paths,
};
use super::task_args::parse_task_action;
use super::task_routing_state::{
    enabled_fallback_policy, has_task_routing_state, remove_task_routing_state,
};
#[path = "verified_task.rs"]
mod verified_task;
use self::verified_task::{
    normalize_verification_path, run_verified_turn, VerifiedTaskControl, VerifiedTaskReport,
};
use super::MAX_FILE_SIZE;
use crate::agent_loop::{
    BoundedDecisionSource, GoalTurnStopReason, WorkspaceAction, WorkspaceObservation,
};
use crate::brain::ModelDecisionSource;
use crate::brain::{ModelProvider, OLLAMA_ADDRESS};
use crate::harness::context::{
    MAX_OBSERVATION_BYTES, MAX_REPOSITORY_CONTEXT_BYTES, MAX_REPOSITORY_CONTEXT_JSON_BYTES,
};
use crate::harness::execution::{
    run_goal_turn_with_budget_and_permission_gate, workspace_action_name, ActionPermissionGate,
    GoalTurnResult, ProcessInterruptRegistrar,
};
use crate::harness::recovery::{
    prepare_checkpoint_for_pause, prepare_resumed_session, ResumeError,
};
use crate::harness::verification::{reconcile_task_state, MAX_COMPLETION_CHECKS};
use crate::task_lifecycle::{TaskSession, TaskState, TurnState};
use crate::tools::permission_policy::PermissionMode;
use serde_json::Value;
use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

// Leave room for the action command and path beside a maximum-size file body.
const MAX_TASK_ACTION_LINE_BYTES: usize = MAX_FILE_SIZE + 4096;

#[derive(Debug)]
enum RepositoryContextReadError {
    Read(PathBuf, io::Error),
    FileTooLarge,
    InvalidJson,
    ExpectedObject,
    ExpectedEntries,
    MissingByteCount,
    ByteCountTooLarge,
    EncodeEntries,
    EntriesTooLarge,
    ByteCountMismatch,
}

impl std::fmt::Display for RepositoryContextReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(path, cause) => write!(
                formatter,
                "cannot read repository context file '{}': {cause}",
                path.display()
            ),
            Self::FileTooLarge => write!(
                formatter,
                "repository context JSON must not exceed {MAX_REPOSITORY_CONTEXT_JSON_BYTES} bytes"
            ),
            Self::InvalidJson => {
                formatter.write_str("repository context file must contain valid JSON")
            }
            Self::ExpectedObject => {
                formatter.write_str("repository context JSON must be an object")
            }
            Self::ExpectedEntries => formatter.write_str(
                "repository context JSON must contain exactly one snippets or modules array",
            ),
            Self::MissingByteCount => {
                formatter.write_str("repository context JSON must include a byte count")
            }
            Self::ByteCountTooLarge => write!(
                formatter,
                "repository context byte count must not exceed {MAX_REPOSITORY_CONTEXT_BYTES}"
            ),
            Self::EncodeEntries => {
                formatter.write_str("repository context entries could not be encoded")
            }
            Self::EntriesTooLarge => write!(
                formatter,
                "repository context entries must not exceed {MAX_REPOSITORY_CONTEXT_BYTES} bytes"
            ),
            Self::ByteCountMismatch => {
                formatter.write_str("repository context byte count does not match its entries")
            }
        }
    }
}

impl std::error::Error for RepositoryContextReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(_, cause) => Some(cause),
            _ => None,
        }
    }
}

fn read_repository_context_json(path: &Path) -> Result<Value, RepositoryContextReadError> {
    let file = std::fs::File::open(path)
        .map_err(|cause| RepositoryContextReadError::Read(path.to_owned(), cause))?;
    let mut bytes = Vec::new();
    file.take((MAX_REPOSITORY_CONTEXT_JSON_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|cause| RepositoryContextReadError::Read(path.to_owned(), cause))?;
    if bytes.len() > MAX_REPOSITORY_CONTEXT_JSON_BYTES {
        return Err(RepositoryContextReadError::FileTooLarge);
    }

    let context: Value =
        serde_json::from_slice(&bytes).map_err(|_| RepositoryContextReadError::InvalidJson)?;
    if !context.is_object() {
        return Err(RepositoryContextReadError::ExpectedObject);
    }
    let context_entries = match (
        context.get("snippets").filter(|value| value.is_array()),
        context.get("modules").filter(|value| value.is_array()),
    ) {
        (Some(entries), None) | (None, Some(entries)) => entries,
        _ => return Err(RepositoryContextReadError::ExpectedEntries),
    };
    let Some(context_bytes) = context.get("bytes").and_then(Value::as_u64) else {
        return Err(RepositoryContextReadError::MissingByteCount);
    };
    if context_bytes > MAX_REPOSITORY_CONTEXT_BYTES as u64 {
        return Err(RepositoryContextReadError::ByteCountTooLarge);
    }
    let measured_bytes = serde_json::to_vec(context_entries)
        .map_err(|_| RepositoryContextReadError::EncodeEntries)?
        .len();
    if measured_bytes > MAX_REPOSITORY_CONTEXT_BYTES {
        return Err(RepositoryContextReadError::EntriesTooLarge);
    }
    if context_bytes != measured_bytes as u64 {
        return Err(RepositoryContextReadError::ByteCountMismatch);
    }
    Ok(context)
}

pub(super) fn run_task(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
) -> io::Result<i32> {
    run_task_with_options(arguments, input, output, error, OLLAMA_ADDRESS, true)
}

/// Runs a task without reading the user configuration file, so unit tests stay
/// independent of the machine they run on.
#[cfg(test)]
pub(super) fn run_task_with_endpoint(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
    model_endpoint: SocketAddr,
) -> io::Result<i32> {
    run_task_with_options(arguments, input, output, error, model_endpoint, false)
}

pub(super) fn run_task_with_options(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
    model_endpoint: SocketAddr,
    use_config: bool,
) -> io::Result<i32> {
    run_task_with_selection_loader(
        arguments,
        input,
        output,
        error,
        model_endpoint,
        use_config,
        configured_model_defaults,
    )
}

struct TaskArguments {
    goal: Option<String>,
    max_actions: Option<usize>,
    model: Option<String>,
    provider: Option<ProviderSelection>,
    requested_permission_mode: Option<PermissionMode>,
    sandbox_profile_offline: bool,
    workspace: Option<PathBuf>,
    checkpoint_out: Option<PathBuf>,
    resume: Option<PathBuf>,
    no_config: bool,
    activity_jsonl: bool,
    stream_events_jsonl: bool,
    model_usage_jsonl: bool,
    repository_context_json: Option<PathBuf>,
    observation_context_budget_bytes: Option<usize>,
    verified: bool,
    verify_files: Vec<PathBuf>,
}

fn parse_task_arguments(arguments: &[OsString]) -> Result<TaskArguments, Cow<'static, str>> {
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
    let mut model_usage_jsonl = false;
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
            "--activity-jsonl" => {
                if activity_jsonl {
                    return Err(Cow::Borrowed("--activity-jsonl may be provided only once"));
                }
                activity_jsonl = true;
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
        model_usage_jsonl,
        repository_context_json,
        observation_context_budget_bytes,
        verified,
        verify_files,
    })
}

fn run_task_with_selection_loader<F>(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
    model_endpoint: SocketAddr,
    use_config: bool,
    mut load_configured_selection: F,
) -> io::Result<i32>
where
    F: FnMut(
        &mut dyn Write,
    ) -> Result<
        Option<ModelDefaults>,
        super::model_selection::ConfiguredModelSelectionError,
    >,
{
    if contains_help_before_terminator(arguments) {
        write_task_help(output)?;
        return Ok(0);
    }

    let TaskArguments {
        goal,
        max_actions,
        mut model,
        mut provider,
        requested_permission_mode,
        sandbox_profile_offline,
        workspace,
        checkpoint_out,
        resume,
        no_config,
        activity_jsonl,
        stream_events_jsonl,
        model_usage_jsonl,
        repository_context_json,
        observation_context_budget_bytes,
        verified,
        verify_files,
    } = match parse_task_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(error_message) => return usage_error(error, Some("task"), &error_message),
    };

    let (offline_process_configuration, offline_process_settings_path) = if sandbox_profile_offline
    {
        if !cfg!(target_os = "linux") {
            return usage_error(
                error,
                Some("task"),
                "the offline sandbox profile is currently available only on Linux; no task was started",
            );
        }
        let Some(paths) = user_settings_paths() else {
            return usage_error(
                error,
                Some("task"),
                "the offline sandbox profile needs a per-user settings directory; configure HOME or XDG_CONFIG_HOME",
            );
        };
        let configuration = match load_offline_process_configuration(&paths.offline_process) {
            Ok(Some(configuration)) => configuration,
            Ok(None) => {
                return usage_error(
                    error,
                    Some("task"),
                    "the offline sandbox profile is not configured; run `krypper setup --offline-process --toolchain-root PATH --registry-root PATH`",
                )
            }
            Err(message) => return usage_error(error, Some("task"), &message.to_string()),
        };
        (Some(configuration), Some(paths.offline_process))
    } else {
        (None, None)
    };
    #[cfg(not(target_os = "linux"))]
    let _ = &offline_process_settings_path;
    #[cfg(target_os = "linux")]
    if let (Some(configuration), Some(settings_path)) = (
        offline_process_configuration.as_ref(),
        offline_process_settings_path.as_deref(),
    ) {
        if let Err(message) = configuration
            .policy
            .validate_profile_settings_outside_workspace_path(
                workspace.as_deref().unwrap_or_else(|| Path::new(".")),
                settings_path,
            )
        {
            return usage_error(error, Some("task"), message);
        }
    }

    let permission_mode = match requested_permission_mode {
        Some(mode) => mode,
        None if use_config && !no_config => {
            match user_settings_paths().map(|paths| load_permission_mode(&paths.permission_mode)) {
                Some(Ok(mode)) => mode,
                Some(Err(cause)) => return usage_error(error, Some("task"), &cause.to_string()),
                None => PermissionMode::Ask,
            }
        }
        None => PermissionMode::Ask,
    };

    let Some(max_actions) = max_actions else {
        return usage_error(
            error,
            Some("task"),
            "the following argument is required: --max-actions",
        );
    };
    if resume.is_some() && goal.is_some() {
        return usage_error(
            error,
            Some("task"),
            "--goal cannot be used with --resume; the checkpoint stores the task description",
        );
    }
    if repository_context_json.is_some() && (resume.is_some() || checkpoint_out.is_some()) {
        return usage_error(
            error,
            Some("task"),
            "--repository-context-json cannot be combined with --resume or --checkpoint-out",
        );
    }
    if resume.is_none() {
        let Some(goal) = goal.as_deref() else {
            return usage_error(
                error,
                Some("task"),
                "the following argument is required: --goal",
            );
        };
        if goal.trim().is_empty() {
            return usage_error(error, Some("task"), "goal must not be empty");
        }
    }
    if verified {
        if verify_files.is_empty() {
            return usage_error(
                error,
                Some("task"),
                "--verified requires at least one --verify-file PATH",
            );
        }
        if max_actions < 2 {
            return usage_error(
                error,
                Some("task"),
                "--verified requires --max-actions of at least 2 for a plan and task control",
            );
        }
    } else if !verify_files.is_empty() {
        return usage_error(error, Some("task"), "--verify-file requires --verified");
    }
    // A command-line selection is a deliberate manual override, even when the
    // saved user default enables automatic routing.
    let explicitly_selected = model.is_some() || provider.is_some();
    let mut configured_defaults = None;
    if use_config && !no_config && !explicitly_selected {
        match load_configured_selection(error) {
            Ok(Some(defaults)) => {
                model = Some(defaults.model.clone());
                if let Some(name) = defaults.provider.as_deref() {
                    let Some(selection) = parse_provider_selection(name) else {
                        return usage_error(
                            error,
                            Some("task"),
                            "unsupported provider or invalid profile ID in saved defaults",
                        );
                    };
                    provider = Some(selection);
                }
                configured_defaults = Some(defaults);
            }
            Ok(None) => {}
            Err(message) => return usage_error(error, Some("task"), &message.to_string()),
        }
    }
    if verified && model.is_none() {
        return usage_error(
            error,
            Some("task"),
            "--verified requires --model or a saved Ollama model default",
        );
    }
    if verified
        && provider
            .as_ref()
            .is_some_and(|provider| provider != &ProviderSelection::BuiltIn(ModelProvider::Ollama))
    {
        return usage_error(
            error,
            Some("task"),
            "--verified requires the local Ollama provider",
        );
    }

    if verified
        && configured_defaults
            .as_ref()
            .is_some_and(|defaults| defaults.routing_mode == RoutingMode::Automatic)
    {
        return usage_error(error, Some("task"), "--verified requires manual routing");
    }

    if verified && observation_context_budget_bytes.is_some() {
        return usage_error(
            error,
            Some("task"),
            "--observation-context-budget-bytes is not supported with --verified",
        );
    }

    let repository_context = if let Some(path) = repository_context_json.as_deref() {
        match read_repository_context_json(path) {
            Ok(context) => Some(context),
            Err(message) => return usage_error(error, Some("task"), &message.to_string()),
        }
    } else {
        None
    };
    let mut automatic_resolution = None;
    let automatic_defaults = configured_defaults.as_ref().filter(|defaults| {
        !explicitly_selected && !verified && defaults.routing_mode == RoutingMode::Automatic
    });
    if let Some(defaults) = automatic_defaults {
        let Some(model_routing) = ModelRoutingService::for_current_user() else {
            return usage_error(
                error,
                Some("task"),
                "automatic routing needs a per-user settings directory",
            );
        };
        let resolution = match model_routing.resolve_for_task(
            defaults,
            repository_context_json.is_some() || model_usage_jsonl,
            true,
        ) {
            Ok(resolution) => resolution,
            Err(message) => return usage_error(error, Some("task"), &message.to_string()),
        };
        let Some(provider_name) = resolution.selection.provider.as_deref() else {
            return usage_error(
                error,
                Some("task"),
                "automatic routing selected no provider",
            );
        };
        let Some(selected_provider) = parse_provider_selection(provider_name) else {
            return usage_error(
                error,
                Some("task"),
                "automatic routing selected an unknown provider",
            );
        };
        writeln!(
            error,
            "krypper: selected route {}/{} ({})",
            provider_name,
            resolution.selection.model,
            resolution.selection.reason.as_str()
        )?;
        model = Some(resolution.selection.model.clone());
        provider = Some(selected_provider);
        automatic_resolution = Some(resolution);
    }

    let full_access_confirmed = if permission_mode == PermissionMode::FullAccess {
        if !cfg!(target_os = "linux") {
            return usage_error(
                error,
                Some("task"),
                "Full Access host execution is currently available only on Linux; no task was started",
            );
        }
        match confirm_full_access_for_task() {
            Ok(true) => true,
            Ok(false) => {
                return usage_error(
                    error,
                    Some("task"),
                    "Full Access was not confirmed; no task was started",
                )
            }
            Err(cause) => {
                return usage_error(
                    error,
                    Some("task"),
                    &format!(
                        "Full Access needs a trusted controlling-terminal confirmation ({cause}); no task was started"
                    ),
                )
            }
        }
    } else {
        false
    };

    let mut model_source = match prepare_model_source_for_selection(
        model,
        provider,
        max_actions,
        model_endpoint,
        use_config && !no_config,
    ) {
        Ok(source) => source,
        Err(message) => return usage_error(error, Some("task"), message),
    };
    if let Some(budget_bytes) = observation_context_budget_bytes {
        let Some(source) = model_source.as_mut() else {
            return usage_error(
                error,
                Some("task"),
                "--observation-context-budget-bytes requires a model-backed task",
            );
        };
        if let Err(message) = source.set_observation_context_budget(budget_bytes) {
            return usage_error(error, Some("task"), message);
        }
    }
    if let Some(context) = repository_context.as_ref() {
        let Some(source) = model_source.as_mut() else {
            return usage_error(
                error,
                Some("task"),
                "--repository-context-json requires an OpenAI-compatible model provider",
            );
        };
        if let Err(message) = source.set_repository_context(context.clone()) {
            return usage_error(error, Some("task"), message);
        }
    }
    if model_usage_jsonl {
        match model_source.as_ref() {
            None => {
                return usage_error(
                    error,
                    Some("task"),
                    "--model-usage-jsonl requires a model-backed compatible provider",
                );
            }
            Some(source) if !source.supports_token_usage() => {
                return usage_error(
                    error,
                    Some("task"),
                    "--model-usage-jsonl is supported by OpenAI-compatible providers",
                );
            }
            Some(_) => {}
        }
    }

    if let Some(path) = checkpoint_out.as_deref() {
        if let Err(cause) = validate_checkpoint_output_path(path) {
            return usage_error(
                error,
                Some("task"),
                &format!(
                    "invalid checkpoint output path '{}': {cause}",
                    path.display()
                ),
            );
        }
    }

    let PreparedTaskSession {
        mut session,
        task_id,
        turn_id,
        goal,
    } = match prepare_task_session(goal, workspace.as_deref(), resume.as_deref()) {
        Ok(prepared) => prepared,
        Err(TaskSessionSetupError::Usage(message)) => {
            return usage_error(error, Some("task"), &message);
        }
        Err(TaskSessionSetupError::Io(cause)) => return Err(cause),
    };
    #[cfg(target_os = "linux")]
    if let (Some(configuration), Some(settings_path)) = (
        offline_process_configuration.as_ref(),
        offline_process_settings_path.as_deref(),
    ) {
        let workspace_root = session
            .task_workspace_root(task_id)
            .map_err(io::Error::other)?;
        if let Err(message) = configuration
            .policy
            .validate_profile_settings_outside_captured_workspace(workspace_root, settings_path)
        {
            return usage_error(error, Some("task"), message);
        }
    }
    session
        .set_task_permission_mode(task_id, permission_mode, full_access_confirmed)
        .map_err(io::Error::other)?;
    let task_cancellation = session.task_cancellation_flag(task_id);
    let _task_cancellation_signal = if full_access_confirmed
        || offline_process_configuration.is_some()
    {
        let Some(cancellation) = task_cancellation.as_ref().cloned() else {
            return Err(io::Error::other("task cancellation state was unavailable"));
        };
        match TaskCancellationSignal::register(cancellation) {
            Ok(registration) => Some(registration),
            Err(cause) => {
                return usage_error(
                    error,
                    Some("task"),
                    &format!(
                        "cannot register task cancellation handling ({cause}); no model request was made"
                    ),
                );
            }
        }
    } else {
        None
    };
    if resume.is_some() {
        if let Some(paths) = user_settings_paths() {
            let has_fallback_state =
                has_task_routing_state(&paths, task_id).map_err(io::Error::other)?;
            if has_fallback_state
                && (automatic_resolution.is_none()
                    || configured_defaults
                        .as_ref()
                        .and_then(|defaults| defaults.fallback_budget_micro_usd)
                        .is_none())
            {
                return usage_error(
                    error,
                    Some("task"),
                    "this task has bounded-routing state; resume with its saved automatic routing settings and no explicit provider/model override",
                );
            }
        }
    }
    let mut task_decision_source = None;
    let mut fallback_task_id = None;
    if !verified {
        if let Some(source) = model_source.take() {
            let automatic_selection = automatic_resolution
                .as_ref()
                .map(|resolution| resolution.selection.clone());
            let fallback_budget = configured_defaults
                .as_ref()
                .and_then(|defaults| defaults.fallback_budget_micro_usd);
            if let (Some(mut resolution), Some(budget)) =
                (automatic_resolution.take(), fallback_budget)
            {
                let Some(paths) = user_settings_paths() else {
                    return usage_error(
                        error,
                        Some("task"),
                        "bounded fallback needs a per-user settings directory",
                    );
                };
                let cross_provider = configured_defaults
                    .as_ref()
                    .is_some_and(|defaults| defaults.allow_cross_provider_data_transfer);
                let policy = match enabled_fallback_policy(budget, cross_provider) {
                    Ok(policy) => policy,
                    Err(cause) => {
                        let message = cause.to_string();
                        return usage_error(error, Some("task"), &message);
                    }
                };
                let runtime = match CliFallbackRuntime::new(CliFallbackRuntimeConfig {
                    paths: &paths,
                    task_id,
                    resumed: resume.is_some(),
                    initial_selection: resolution.selection.clone(),
                    initial_source: source,
                    action_budget: max_actions,
                    ollama_endpoint: model_endpoint,
                    repository_context: repository_context.clone(),
                    observation_context_budget_bytes,
                }) {
                    Ok(runtime) => runtime,
                    Err(cause) => {
                        let message = cause.to_string();
                        return usage_error(error, Some("task"), &message);
                    }
                };
                let fallback = match crate::fallback::FallbackDecisionSource::new(
                    policy,
                    resolution.request,
                    resolution.selection,
                    std::mem::take(&mut resolution.candidates),
                    runtime,
                ) {
                    Ok(source) => source,
                    Err(message) => return usage_error(error, Some("task"), &message.to_string()),
                };
                fallback_task_id = Some(task_id);
                task_decision_source = Some(TaskDecisionSource::Fallback(Box::new(fallback)));
            } else {
                task_decision_source = Some(TaskDecisionSource::Single {
                    source,
                    selection: automatic_selection,
                });
            }
        }
    }
    let reader = BufReader::new(input);
    let mut offline_terminal = if offline_process_configuration.is_some() {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()
    } else {
        None
    };
    let mut offline_permission_prompt = |_, _, action: &WorkspaceAction| {
        confirm_offline_profile_action_with_terminal(
            offline_terminal
                .as_mut()
                .map(|terminal| terminal as &mut dyn ReadWrite),
            action,
        )
        .map_err(|_| ())
    };
    let mut offline_interrupt_registrar: &mut ProcessInterruptRegistrar<'_> = &mut |cancellation| {
        TaskCancellationSignal::register(cancellation)
            .map(|registration| Box::new(registration) as Box<dyn std::any::Any>)
    };
    let mut permission_gate = match offline_process_configuration.as_ref() {
        Some(configuration) => ActionPermissionGate::with_offline_policy(
            permission_mode,
            &configuration.policy,
            Some(&mut offline_permission_prompt),
        )
        .with_process_interrupt_registrar(&mut offline_interrupt_registrar),
        None => ActionPermissionGate::new(permission_mode, false, None),
    };
    writeln!(
        output,
        "Permission mode: {}",
        permission_mode.display_name()
    )?;
    if full_access_confirmed {
        writeln!(
            output,
            "Full Access: confirmed for this task; direct host processes run without Krypper sandbox, workspace boundary, or egress restriction"
        )?;
    }
    let TaskTurnRun {
        turn_id,
        turn_results,
        verified_report,
        paused_checkpoint,
        actions_taken,
    } = run_task_turns(
        &mut session,
        reader,
        output,
        error,
        &mut permission_gate,
        TaskTurnOptions {
            task_id,
            goal: &goal,
            max_actions,
            verified,
            verify_files: &verify_files,
            checkpoint_out: checkpoint_out.as_deref(),
            activity_jsonl,
            stream_events_jsonl,
            model_usage_jsonl,
        },
        TaskTurnSources {
            turn_id,
            model_source: &mut model_source,
            task_decision_source: &mut task_decision_source,
            task_cancellation: task_cancellation.as_deref(),
            initial_selection: automatic_resolution
                .as_ref()
                .map(|resolution| resolution.selection.clone()),
        },
    )?;

    let task_state = write_task_report(
        output,
        &session,
        task_id,
        turn_id,
        TaskReport {
            turn_results: &turn_results,
            paused_checkpoint: paused_checkpoint.as_deref(),
            verified_report: verified_report.as_ref(),
            actions_taken,
            max_actions,
        },
    )?;
    let succeeded = task_state == TaskState::Succeeded;
    let cancelled = task_state == TaskState::Cancelled;

    if fallback_task_id.is_some() && task_state != TaskState::Running {
        if let Some(paths) = user_settings_paths() {
            remove_task_routing_state(&paths, task_id).map_err(io::Error::other)?;
        }
    }

    Ok(if succeeded || paused_checkpoint.is_some() {
        0
    } else if cancelled {
        130
    } else {
        1
    })
}

struct TaskTurnOptions<'a> {
    task_id: uuid::Uuid,
    goal: &'a str,
    max_actions: usize,
    verified: bool,
    verify_files: &'a [PathBuf],
    checkpoint_out: Option<&'a Path>,
    activity_jsonl: bool,
    stream_events_jsonl: bool,
    model_usage_jsonl: bool,
}

struct TaskTurnSources<'a> {
    turn_id: uuid::Uuid,
    model_source: &'a mut Option<ModelDecisionSource>,
    task_decision_source: &'a mut Option<TaskDecisionSource>,
    task_cancellation: Option<&'a AtomicBool>,
    initial_selection: Option<crate::routing::RoutingSelection>,
}

struct TaskTurnRun {
    turn_id: uuid::Uuid,
    turn_results: Vec<GoalTurnResult>,
    verified_report: Option<VerifiedTaskReport>,
    paused_checkpoint: Option<PathBuf>,
    actions_taken: usize,
}

fn run_task_turns(
    session: &mut TaskSession,
    mut reader: BufReader<&mut dyn Read>,
    output: &mut dyn Write,
    error: &mut dyn Write,
    permission_gate: &mut ActionPermissionGate<'_>,
    options: TaskTurnOptions<'_>,
    sources: TaskTurnSources<'_>,
) -> io::Result<TaskTurnRun> {
    let TaskTurnOptions {
        task_id,
        goal,
        max_actions,
        verified,
        verify_files,
        checkpoint_out,
        activity_jsonl,
        stream_events_jsonl,
        model_usage_jsonl,
    } = options;
    let TaskTurnSources {
        mut turn_id,
        model_source,
        task_decision_source,
        task_cancellation,
        initial_selection: mut last_reported_selection,
    } = sources;
    let mut line = Vec::new();
    let mut observation_number = 0;
    let mut decisions = 0;
    let mut stream_error = None;
    let mut actions_taken = 0;
    let mut turn_results = Vec::new();
    let mut verified_report = None;
    let mut correction_used = false;
    let mut paused_checkpoint = None;
    // The emitter's sequence is scoped to this CLI invocation, not TaskSession history.
    let mut stream_event_sequence = 1_u64;
    let mut last_stream_positions = Vec::new();
    loop {
        let mut displayed_observations = 0;
        let (result, stop_reason, reconcile_after_run, iteration_actions) = if verified {
            let Some(source) = model_source
                .as_mut()
                .and_then(ModelDecisionSource::ollama_source_mut)
            else {
                return Err(io::Error::other(
                    "verified mode requires a local Ollama model",
                ));
            };
            let mut control = VerifiedTaskControl {
                reader: &mut reader,
                line: &mut line,
                error,
            };
            let mut batch = run_verified_turn(
                session,
                task_id,
                turn_id,
                goal,
                max_actions - actions_taken,
                verify_files,
                !correction_used,
                checkpoint_out.is_some(),
                source,
                &mut control,
                permission_gate,
            )?;
            correction_used |= batch.correction_attempted;
            let stop_reason = batch.stop_reason;
            let report = VerifiedTaskReport {
                verification: batch.verification,
                correction_status: batch.correction_status,
                stop_reason,
                test_verification: batch.test_verification,
            };
            let iteration_actions = batch.actions_taken;
            let result = batch
                .turns
                .pop()
                .ok_or_else(|| io::Error::other("verified task did not produce a turn result"))?;
            for earlier_result in batch.turns {
                for observation in earlier_result.observations() {
                    write_observation(output, observation_number + 1, observation)?;
                    observation_number += 1;
                }
                turn_results.push(earlier_result);
            }
            for observation in result.observations() {
                write_observation(output, observation_number + 1, observation)?;
                observation_number += 1;
            }
            displayed_observations = result.observations().len();
            turn_id = result.turn_id();
            verified_report = Some(report);
            (result, stop_reason, false, iteration_actions)
        } else {
            let result = {
                let mut decision_source = CliDecisionSource {
                    needs_project_guidance: task_decision_source.is_some(),
                    decide: |decision_goal: &str,
                             observations: &[WorkspaceObservation],
                             project_guidance: Option<&str>| {
                        while displayed_observations < observations.len() {
                            if let Err(cause) = write_observation(
                                output,
                                observation_number + 1,
                                &observations[displayed_observations],
                            ) {
                                stream_error = Some(cause);
                                return WorkspaceAction::Unsupported {
                                    action: "unable to display action observation".to_owned(),
                                };
                            }
                            displayed_observations += 1;
                            observation_number += 1;
                        }
                        if let Err(cause) = output.flush() {
                            stream_error = Some(cause);
                            return WorkspaceAction::Unsupported {
                                action: "unable to display action observation".to_owned(),
                            };
                        }

                        if task_cancellation
                            .is_some_and(|cancellation| cancellation.load(Ordering::SeqCst))
                        {
                            return WorkspaceAction::Cancel;
                        }

                        decisions += 1;
                        if let Some(decision_source) = task_decision_source.as_mut() {
                            if let Err(cause) =
                                writeln!(error, "model decision {decisions}/{max_actions}")
                                    .and_then(|()| error.flush())
                            {
                                stream_error = Some(cause);
                                return WorkspaceAction::Unsupported {
                                    action: "unable to display model decision progress".to_owned(),
                                };
                            }
                            let model_started = Instant::now();
                            let action = decision_source.choose_action_with_root_project_guidance(
                                decision_goal,
                                observations,
                                project_guidance,
                            );
                            if task_cancellation
                                .is_some_and(|cancellation| cancellation.load(Ordering::SeqCst))
                            {
                                return WorkspaceAction::Cancel;
                            }
                            if let Some(report) = decision_source.take_observation_compaction() {
                                let event = serde_json::json!({
                                    "type": "observation_context_compacted",
                                    "decision": decisions,
                                    "original_bytes": report.original_bytes,
                                    "sent_bytes": report.sent_bytes,
                                    "compacted_fields": report.compacted_fields,
                                    "omitted_bytes": report.omitted_bytes,
                                });
                                if let Err(cause) =
                                    writeln!(error, "KRYPPER_CONTEXT_COMPACTION {event}")
                                        .and_then(|()| error.flush())
                                {
                                    stream_error = Some(cause);
                                    return WorkspaceAction::Unsupported {
                                        action: "unable to display context compaction report"
                                            .to_owned(),
                                    };
                                }
                            }
                            if let Some(selection) = decision_source.current_selection() {
                                if last_reported_selection.as_ref() != Some(&selection) {
                                    let _ = writeln!(
                                        error,
                                        "krypper: selected route {}/{} ({})",
                                        selection.provider.as_deref().unwrap_or("unknown"),
                                        selection.model,
                                        selection.reason.as_str()
                                    );
                                    last_reported_selection = Some(selection);
                                }
                            }
                            if model_usage_jsonl {
                                let elapsed_ms = model_started.elapsed().as_millis() as u64;
                                let usage = decision_source.take_token_usage();
                                let event = serde_json::json!({
                                    "type": "model_token_usage",
                                    "decision": decisions,
                                    "elapsed_ms": elapsed_ms,
                                    "prompt_tokens": usage.and_then(|value| value.prompt_tokens),
                                    "completion_tokens": usage.and_then(|value| value.completion_tokens),
                                    "total_tokens": usage.and_then(|value| value.total_tokens),
                                });
                                if let Err(cause) = writeln!(error, "KRYPPER_MODEL_USAGE {event}")
                                    .and_then(|()| error.flush())
                                {
                                    stream_error = Some(cause);
                                    return WorkspaceAction::Unsupported {
                                        action: "unable to display model usage event".to_owned(),
                                    };
                                }
                            }
                            if let Err(cause) = writeln!(
                                output,
                                "Model selected action: {}",
                                workspace_action_name(&action)
                            ) {
                                stream_error = Some(cause);
                                return WorkspaceAction::Unsupported {
                                    action: "unable to display model action".to_owned(),
                                };
                            }
                            return action;
                        }
                        if let Err(cause) = if activity_jsonl {
                            writeln!(error, "action {decisions}/{max_actions}> ")
                        } else {
                            write!(error, "action {decisions}/{max_actions}> ")
                        }
                        .and_then(|()| error.flush())
                        {
                            stream_error = Some(cause);
                            return WorkspaceAction::Unsupported {
                                action: "unable to display action prompt".to_owned(),
                            };
                        }

                        line.clear();
                        match (&mut reader)
                            .take(MAX_TASK_ACTION_LINE_BYTES as u64 + 1)
                            .read_until(b'\n', &mut line)
                        {
                            Ok(0) => WorkspaceAction::Unsupported {
                                action: "end of input before the next action".to_owned(),
                            },
                            Ok(bytes_read) if bytes_read > MAX_TASK_ACTION_LINE_BYTES => {
                                WorkspaceAction::Unsupported {
                                    action: format!(
                                "action line exceeds limit of {MAX_TASK_ACTION_LINE_BYTES} bytes"
                            ),
                                }
                            }
                            Ok(_) => match std::str::from_utf8(&line) {
                                Ok(line) => parse_task_action(line),
                                Err(cause) => WorkspaceAction::Unsupported {
                                    action: format!("input error: {cause}"),
                                },
                            },
                            Err(cause) => WorkspaceAction::Unsupported {
                                action: format!("input error: {cause}"),
                            },
                        }
                    },
                };
                run_goal_turn_with_budget_and_permission_gate(
                    session,
                    task_id,
                    turn_id,
                    goal,
                    max_actions - actions_taken,
                    &mut decision_source,
                    permission_gate,
                )
                .map_err(io::Error::other)?
            };
            let stop_reason = result.stop_reason();
            let iteration_actions = result.actions_taken();
            (result, stop_reason, true, iteration_actions)
        };
        actions_taken += iteration_actions;

        if reconcile_after_run {
            if stop_reason != GoalTurnStopReason::Cancelled {
                if let Some(decision_source) = task_decision_source.as_mut() {
                    decision_source
                        .reconcile_completed_turn(result.observations())
                        .map_err(io::Error::other)?;
                }
            }
            reconcile_task_state(session, task_id, stop_reason)?;
        }
        if activity_jsonl {
            crate::streaming::write_activity_positions(session, error)?;
        }
        if stream_events_jsonl {
            // Reuse the authoritative metadata-only snapshot. Do not project
            // raw model deltas, tool arguments, or workspace observations.
            let positions = crate::streaming::snapshot_positions(session);
            for position in &positions {
                if last_stream_positions
                    .iter()
                    .any(|old: &crate::streaming::ActivityPosition| old == position)
                {
                    continue;
                }
                let next = stream_event_sequence
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("stream event sequence exhausted"))?;
                let envelope = crate::streaming::StreamEnvelope {
                    version: 1,
                    sequence: stream_event_sequence,
                    event: crate::streaming::StreamEvent::ActivityPositionUpdated {
                        task_id: position.task_id.clone(),
                        lifecycle_position: position.lifecycle_position,
                        activity_position: position.activity_position,
                    },
                };
                serde_json::to_writer(&mut *error, &envelope).map_err(io::Error::other)?;
                error.write_all(b"\n")?;
                error.flush()?;
                stream_event_sequence = next;
            }
            last_stream_positions = positions;
        }

        if let Some(cause) = stream_error.take() {
            return Err(cause);
        }
        for observation in result.observations().iter().skip(displayed_observations) {
            write_observation(output, observation_number + 1, observation)?;
            observation_number += 1;
        }
        turn_results.push(result);

        match advance_task_turn(session, task_id, stop_reason, checkpoint_out)? {
            TaskTurnProgress::Next(next_turn_id) => turn_id = next_turn_id,
            TaskTurnProgress::Paused(path) => {
                paused_checkpoint = Some(path);
                break;
            }
            TaskTurnProgress::Stopped => break,
        }
    }

    Ok(TaskTurnRun {
        turn_id,
        turn_results,
        verified_report,
        paused_checkpoint,
        actions_taken,
    })
}

enum TaskTurnProgress {
    Next(uuid::Uuid),
    Paused(PathBuf),
    Stopped,
}

fn advance_task_turn(
    session: &mut TaskSession,
    task_id: uuid::Uuid,
    stop_reason: GoalTurnStopReason,
    checkpoint_out: Option<&Path>,
) -> io::Result<TaskTurnProgress> {
    if stop_reason != GoalTurnStopReason::Continued {
        return Ok(TaskTurnProgress::Stopped);
    }
    if let Some(path) = checkpoint_out {
        let checkpoint = prepare_checkpoint_for_pause(session, task_id)?;
        write_task_checkpoint(path, &checkpoint)?;
        return Ok(TaskTurnProgress::Paused(path.to_path_buf()));
    }
    let task = session
        .get_task_mut(task_id)
        .ok_or_else(|| io::Error::other("task was not found in its session"))?;
    let turn_id = task.create_turn().map_err(io::Error::other)?;
    task.transition_turn(turn_id, TurnState::Running)
        .map_err(io::Error::other)?;
    Ok(TaskTurnProgress::Next(turn_id))
}

struct PreparedTaskSession {
    session: TaskSession,
    task_id: uuid::Uuid,
    turn_id: uuid::Uuid,
    goal: String,
}

enum TaskSessionSetupError {
    Usage(Cow<'static, str>),
    Io(io::Error),
}

impl From<io::Error> for TaskSessionSetupError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn prepare_task_session(
    goal: Option<String>,
    workspace: Option<&Path>,
    resume: Option<&Path>,
) -> Result<PreparedTaskSession, TaskSessionSetupError> {
    if let Some(path) = resume {
        let checkpoint = match read_task_checkpoint(path) {
            Ok(checkpoint) => checkpoint,
            Err(cause) => {
                return Err(TaskSessionSetupError::Usage(Cow::Owned(format!(
                    "cannot read checkpoint '{}': {cause}",
                    path.display()
                ))));
            }
        };
        let prepared = match prepare_resumed_session(&checkpoint, workspace) {
            Ok(prepared) => prepared,
            Err(ResumeError::Checkpoint(cause)) => {
                return Err(TaskSessionSetupError::Usage(Cow::Owned(format!(
                    "cannot restore checkpoint '{}': {cause}",
                    path.display()
                ))));
            }
            Err(cause @ (ResumeError::TaskCount(_) | ResumeError::TaskNotRunning(_))) => {
                return Err(TaskSessionSetupError::Usage(Cow::Owned(cause.to_string())));
            }
            Err(ResumeError::SessionSetup(cause)) => return Err(TaskSessionSetupError::Io(cause)),
        };
        Ok(PreparedTaskSession {
            session: prepared.session,
            task_id: prepared.task_id,
            turn_id: prepared.turn_id,
            goal: prepared.goal,
        })
    } else {
        let Some(goal) = goal else {
            return Err(TaskSessionSetupError::Usage(Cow::Borrowed(
                "the following argument is required: --goal",
            )));
        };
        let mut session = match workspace {
            Some(path) => match TaskSession::new_in_workspace(path) {
                Ok(session) => session,
                Err(cause) => {
                    return Err(TaskSessionSetupError::Usage(Cow::Owned(format!(
                        "invalid workspace path '{}': {cause}",
                        path.display()
                    ))));
                }
            },
            None => TaskSession::new(),
        };
        let task_id = session.create_task(goal.clone()).id();
        let turn_id = {
            let task = session
                .get_task_mut(task_id)
                .ok_or_else(|| io::Error::other("task was not found in its session"))?;
            task.transition(TaskState::Running)
                .map_err(io::Error::other)?;
            let turn_id = task.create_turn().map_err(io::Error::other)?;
            task.transition_turn(turn_id, TurnState::Running)
                .map_err(io::Error::other)?;
            turn_id
        };
        Ok(PreparedTaskSession {
            session,
            task_id,
            turn_id,
            goal,
        })
    }
}

struct TaskReport<'a> {
    turn_results: &'a [GoalTurnResult],
    paused_checkpoint: Option<&'a Path>,
    verified_report: Option<&'a VerifiedTaskReport>,
    actions_taken: usize,
    max_actions: usize,
}

fn write_task_report(
    output: &mut dyn Write,
    session: &TaskSession,
    task_id: uuid::Uuid,
    turn_id: uuid::Uuid,
    report: TaskReport<'_>,
) -> io::Result<TaskState> {
    let TaskReport {
        turn_results,
        paused_checkpoint,
        verified_report,
        actions_taken,
        max_actions,
    } = report;
    let task = session
        .get_task(task_id)
        .ok_or_else(|| io::Error::other("task was not found in its session"))?;
    let result = turn_results
        .last()
        .ok_or_else(|| io::Error::other("task did not produce a turn result"))?;
    let turn = task
        .get_turn(turn_id)
        .ok_or_else(|| io::Error::other("turn was not found in its task"))?;
    let (task_state, turn_state) = snapshot_task_and_turn_state(session, task_id, turn_id)?;

    if turn_results.len() > 1 {
        writeln!(output, "Turn results (in order):")?;
        for (index, turn_result) in turn_results.iter().enumerate() {
            write_turn_outcome(
                output,
                &format!("Turn {} result: ", index + 1),
                turn_result.outcome(),
            )?;
            writeln!(
                output,
                "Turn {} actions: {}",
                index + 1,
                turn_result.actions_taken()
            )?;
        }
    }

    writeln!(output, "Task state: {task_state}")?;
    let task_outcome = if paused_checkpoint.is_some() {
        "paused (still running)"
    } else {
        match task_state {
            TaskState::Succeeded => "succeeded",
            TaskState::Failed => "failed",
            TaskState::Cancelled => "cancelled by caller",
            TaskState::Pending | TaskState::Running => "still running",
        }
    };
    writeln!(output, "Task outcome: {task_outcome}")?;
    if let Some(path) = paused_checkpoint {
        writeln!(output, "Checkpoint saved: {}", path.display())?;
    }
    writeln!(output, "Turn state: {turn_state}")?;
    write_turn_outcome(output, "Turn outcome: ", result.outcome())?;
    writeln!(output, "Actions: {actions_taken}/{max_actions}")?;
    if let Some(report) = verified_report {
        writeln!(output, "Verification: {:?}", report.verification.status)?;
        if let Some(status) = report.test_verification {
            writeln!(output, "Test verification: {status:?}")?;
        }
        for check in &report.verification.checks {
            write!(output, "- {}: {:?}", check.description, check.status)?;
            if let Some(summary) = check.evidence_summary.as_deref() {
                write!(output, " ({summary})")?;
            }
            writeln!(output)?;
        }
        writeln!(output, "Correction: {}", report.correction_status)?;
        writeln!(output, "Stop reason: {:?}", report.stop_reason)?;
        writeln!(output, "Actions remaining: {}", max_actions - actions_taken)?;
    }

    if task.turns().len() > 1 {
        writeln!(output, "Task/turn lifecycle history (metadata only):")?;
        for event in task.history() {
            writeln!(
                output,
                "- sequence {}: {:?}",
                event.sequence(),
                event.transition()
            )?;
        }
    }

    writeln!(output, "Task lifecycle history (metadata only):")?;
    for event in task.events() {
        writeln!(
            output,
            "- sequence {}: task_transition {} -> {}",
            event.sequence(),
            event.previous_state(),
            event.new_state()
        )?;
    }
    writeln!(output, "Turn lifecycle history (metadata only):")?;
    for event in turn.events() {
        writeln!(
            output,
            "- sequence {}: turn_transition {} -> {}",
            event.sequence(),
            event.previous_state(),
            event.new_state()
        )?;
    }

    writeln!(output, "Activity history (metadata only):")?;
    if task.turns().len() == 1 {
        for summary in turn.activity_history() {
            writeln!(output, "- {summary:?}")?;
        }
    } else {
        for event in task.activity_history() {
            writeln!(
                output,
                "- sequence {}: {:?}",
                event.sequence(),
                event.summary()
            )?;
        }
    }

    Ok(task_state)
}

trait ReadWrite: Read + Write {}

impl<T: Read + Write> ReadWrite for T {}

struct TaskCancellationSignal {
    registration: signal_hook::SigId,
}

impl TaskCancellationSignal {
    fn register(cancellation: Arc<AtomicBool>) -> io::Result<Self> {
        Self::register_for(signal_hook::consts::SIGINT, cancellation)
    }

    fn register_for(signal: i32, cancellation: Arc<AtomicBool>) -> io::Result<Self> {
        signal_hook::flag::register(signal, cancellation).map(|registration| Self { registration })
    }
}

impl Drop for TaskCancellationSignal {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.registration);
    }
}

fn confirm_full_access_with_terminal(terminal: Option<&mut dyn ReadWrite>) -> io::Result<bool> {
    let Some(terminal) = terminal else {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no controlling terminal is available",
        ));
    };
    writeln!(
        terminal,
        "Full Access can run direct-argv programs as your current OS user, read and change files you can access, inherit your environment, and use your network. Process output may be sent to the selected AI provider as part of the next request. Krypper applies no process sandbox, workspace boundary, or network egress restriction. Your outer OS/container rules still apply; this does not grant root."
    )?;
    write!(
        terminal,
        "Confirm Full Access for this task only? Type yes to continue: "
    )?;
    terminal.flush()?;
    let mut answer = Vec::with_capacity(4);
    let mut byte = [0_u8; 1];
    while answer.len() < 16 {
        match terminal.read(&mut byte)? {
            0 => break,
            _ if byte[0] == b'\n' => break,
            _ if byte[0] == b'\r' => continue,
            _ => answer.push(byte[0]),
        }
    }
    Ok(answer.eq_ignore_ascii_case(b"yes"))
}

fn confirm_full_access_for_task() -> io::Result<bool> {
    let mut terminal = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    confirm_full_access_with_terminal(Some(&mut terminal))
}

fn confirm_offline_profile_action_with_terminal(
    terminal: Option<&mut dyn ReadWrite>,
    action: &WorkspaceAction,
) -> io::Result<bool> {
    let Some(terminal) = terminal else {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no controlling terminal is available",
        ));
    };
    match action {
        WorkspaceAction::OfflineReadOnlyExec { request } => {
            use crate::tools::process::SandboxExecutable;
            let executable = match request.executable() {
                SandboxExecutable::Cargo => "cargo",
                SandboxExecutable::Rustc => "rustc",
            };
            if let Some(destination) = request.managed_connect() {
                writeln!(
                    terminal,
                    "Approve one sandboxed process action with this exact managed TCP destination?"
                )?;
                writeln!(
                    terminal,
                    "Only HTTP CONNECT to {}:{} is routed; direct egress and every other destination are denied.",
                    destination.hostname(),
                    destination.port()
                )?;
            } else if request.network() == krypper_sandbox::NetworkRequirement::IsolatedLoopback {
                writeln!(
                    terminal,
                    "Approve one sandboxed process action with isolated IPv4/IPv6 loopback only?"
                )?;
                writeln!(
                    terminal,
                    "External network access is unavailable; the host loopback is isolated."
                )?;
            } else {
                writeln!(terminal, "Approve one sandboxed offline process action?")?;
            }
            writeln!(terminal, "Executable: {executable}")?;
            writeln!(terminal, "Arguments (passed directly, one item per line):")?;
            for (index, argument) in request.arguments().iter().enumerate() {
                writeln!(
                    terminal,
                    "  [{index}] \"{}\"",
                    escape_terminal_argument(argument)
                )?;
            }
            writeln!(
                terminal,
                "Workspace-relative working directory: \"{}\"",
                escape_terminal_argument(request.working_directory())
            )?;
        }
        WorkspaceAction::OfflineCargoTest { test_filter } => {
            writeln!(
                terminal,
                "Approve one fixed sandboxed offline Cargo test action?"
            )?;
            match test_filter {
                Some(filter) => writeln!(
                    terminal,
                    "Exact test filter: \"{}\"",
                    escape_terminal_argument(filter)
                )?,
                None => writeln!(terminal, "Exact test filter: none")?,
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "action is not an offline process profile request",
            ));
        }
    }
    write!(terminal, "Type yes to approve this action only: ")?;
    terminal.flush()?;
    let mut answer = Vec::with_capacity(4);
    let mut byte = [0_u8; 1];
    while answer.len() < 16 {
        match terminal.read(&mut byte)? {
            0 => break,
            _ if byte[0] == b'\n' => break,
            _ if byte[0] == b'\r' => continue,
            _ => answer.push(byte[0]),
        }
    }
    Ok(answer.eq_ignore_ascii_case(b"yes"))
}

fn escape_terminal_argument(value: &str) -> String {
    value.escape_debug().to_string()
}

#[cfg(test)]
mod full_access_confirmation_tests {
    use super::confirm_full_access_with_terminal;
    use std::io::{self, Cursor, Read, Write};

    struct ScriptedTerminal {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for ScriptedTerminal {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.input.read(buffer)
        }
    }

    impl Write for ScriptedTerminal {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn unavailable_terminal_fails_closed_and_decline_is_not_authorization() {
        assert!(confirm_full_access_with_terminal(None).is_err());

        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"no\n".to_vec()),
            output: Vec::new(),
        };
        assert!(!confirm_full_access_with_terminal(Some(&mut terminal)).unwrap());
        assert!(String::from_utf8_lossy(&terminal.output).contains("no process sandbox"));
    }

    #[test]
    fn exact_yes_confirms_only_after_the_full_risk_text_is_written() {
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"yes\n".to_vec()),
            output: Vec::new(),
        };
        assert!(confirm_full_access_with_terminal(Some(&mut terminal)).unwrap());
        let warning = String::from_utf8_lossy(&terminal.output);
        assert!(warning.contains("network egress restriction"));
        assert!(warning.contains("may be sent to the selected AI provider"));
    }
}

#[cfg(test)]
mod offline_profile_prompt_tests {
    use super::confirm_offline_profile_action_with_terminal;
    use crate::agent_loop::WorkspaceAction;
    use crate::tools::process::{OfflineReadOnlyExecRequest, SandboxExecutable};
    use std::io::{self, Cursor, Read, Write};

    struct ScriptedTerminal {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for ScriptedTerminal {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.input.read(buffer)
        }
    }

    impl Write for ScriptedTerminal {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn direct_argv_prompt_shows_each_escaped_argument_and_requires_exact_yes() {
        let request = OfflineReadOnlyExecRequest::new(
            SandboxExecutable::Cargo,
            vec!["test".to_owned(), "line\"quote\\slash".to_owned()],
            "crates/example",
        )
        .expect("valid direct-argv fixture");
        let action = WorkspaceAction::OfflineReadOnlyExec { request };
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"yes\n".to_vec()),
            output: Vec::new(),
        };

        assert!(
            confirm_offline_profile_action_with_terminal(Some(&mut terminal), &action).unwrap()
        );
        let prompt = String::from_utf8(terminal.output).unwrap();
        assert!(prompt.contains("Executable: cargo"));
        assert!(prompt.contains("[0] \"test\""));
        assert!(prompt.contains(r#"line\"quote\\slash"#));
        assert!(prompt.contains("Workspace-relative working directory: \"crates/example\""));
        assert!(!prompt.contains(r#"line"quote\slash"#));
    }

    #[test]
    fn isolated_loopback_prompt_names_scope_and_denies_external_network() {
        let request = OfflineReadOnlyExecRequest::new_isolated_loopback(
            SandboxExecutable::Cargo,
            vec!["check".to_owned()],
            ".",
        )
        .expect("valid isolated-loopback request");
        let action = WorkspaceAction::OfflineReadOnlyExec { request };
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"yes\n".to_vec()),
            output: Vec::new(),
        };

        assert!(
            confirm_offline_profile_action_with_terminal(Some(&mut terminal), &action).unwrap()
        );
        let prompt = String::from_utf8(terminal.output).unwrap();
        assert!(prompt.contains("isolated IPv4/IPv6 loopback only"));
        assert!(prompt.contains("External network access is unavailable"));
        assert!(prompt.contains("host loopback is isolated"));
    }

    #[test]
    fn unavailable_terminal_and_decline_do_not_approve_an_action() {
        let action = WorkspaceAction::OfflineCargoTest {
            test_filter: Some("exact_case".to_owned()),
        };
        assert!(confirm_offline_profile_action_with_terminal(None, &action).is_err());
        let mut terminal = ScriptedTerminal {
            input: Cursor::new(b"no\n".to_vec()),
            output: Vec::new(),
        };
        assert!(
            !confirm_offline_profile_action_with_terminal(Some(&mut terminal), &action).unwrap()
        );
        assert!(String::from_utf8(terminal.output)
            .unwrap()
            .contains("Exact test filter: \"exact_case\""));
    }
}

struct CliDecisionSource<F> {
    needs_project_guidance: bool,
    decide: F,
}

impl<F> BoundedDecisionSource for CliDecisionSource<F>
where
    F: FnMut(&str, &[WorkspaceObservation], Option<&str>) -> WorkspaceAction,
{
    fn choose_action(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        (self.decide)(goal, observations, None)
    }

    fn needs_root_project_guidance(&self) -> bool {
        self.needs_project_guidance
    }

    fn choose_action_with_root_project_guidance(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
    ) -> WorkspaceAction {
        (self.decide)(goal, observations, guidance)
    }
}

pub(super) fn snapshot_task_and_turn_state(
    session: &TaskSession,
    task_id: uuid::Uuid,
    turn_id: uuid::Uuid,
) -> io::Result<(TaskState, TurnState)> {
    let snapshot = session.snapshot();
    let task = snapshot
        .tasks()
        .iter()
        .find(|task| task.id() == task_id)
        .ok_or_else(|| io::Error::other("task was not found in its snapshot"))?;
    let turn = task
        .turns()
        .iter()
        .find(|turn| turn.id() == turn_id)
        .ok_or_else(|| io::Error::other("turn was not found in its task snapshot"))?;

    Ok((task.state(), turn.state()))
}

#[cfg(test)]
#[path = "task_tests.rs"]
mod tests;

#[cfg(test)]
mod task_routing_state_error_tests {
    use super::super::fallback_runtime::CliFallbackRuntimeError;
    use super::super::help::usage_error;
    use super::super::settings::UserSettingsPaths;
    use super::super::task_routing_state::{
        has_task_routing_state, remove_task_routing_state, TaskRoutingStateError,
    };
    use crate::test_support::TempDir;
    use std::error::Error;
    use std::fs;
    use std::io;
    use uuid::Uuid;

    fn paths(directory: &TempDir) -> UserSettingsPaths {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }

        UserSettingsPaths {
            model: directory.path().join("config.toml"),
            credentials: directory.path().join("credentials.json"),
            permission_mode: directory.path().join("permission-mode"),
            provider_profiles: directory.path().join("provider-profiles.json"),
            model_evidence: directory.path().join("model-evidence.json"),
            model_evidence_key: directory.path().join("model-evidence.key"),
            offline_process: directory.path().join("offline-process.json"),
        }
    }

    #[test]
    fn state_presence_and_removal_keep_typed_sources_through_io_errors() {
        let directory = TempDir::new();
        let paths = paths(&directory);
        let task_id = Uuid::new_v4();
        let corrupt_path = paths
            .model
            .with_file_name(format!("task-routing-{task_id}.json"));
        fs::write(&corrupt_path, b"{").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&corrupt_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let presence_error = has_task_routing_state(&paths, task_id)
            .map_err(io::Error::other)
            .unwrap_err();
        let state_error = presence_error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TaskRoutingStateError>())
            .expect("io error preserves the typed presence cause");
        assert!(matches!(
            state_error,
            TaskRoutingStateError::InvalidFormat(_)
        ));
        assert_eq!(
            state_error.to_string(),
            "task routing state is invalid or unsupported"
        );
        assert!(state_error.source().is_some());

        let removal_id = Uuid::new_v4();
        let removal_path = paths
            .model
            .with_file_name(format!("task-routing-{removal_id}.json"));
        fs::create_dir(&removal_path).unwrap();
        let removal_error = remove_task_routing_state(&paths, removal_id)
            .map_err(io::Error::other)
            .unwrap_err();
        let state_error = removal_error
            .get_ref()
            .and_then(|source| source.downcast_ref::<TaskRoutingStateError>())
            .expect("io error preserves the typed removal cause");
        assert!(matches!(
            state_error,
            TaskRoutingStateError::Io {
                action: super::super::task_routing_state::TaskRoutingStateIoAction::Remove,
                ..
            }
        ));
        assert!(state_error.source().is_some());
    }

    #[test]
    fn fallback_runtime_error_keeps_the_existing_cli_diagnostic() {
        let parse_error = serde_json::from_slice::<serde_json::Value>(b"{").unwrap_err();
        let runtime_error = CliFallbackRuntimeError::TaskRoutingState(
            TaskRoutingStateError::InvalidFormat(parse_error),
        );
        let message = runtime_error.to_string();
        let mut output = Vec::new();
        assert_eq!(usage_error(&mut output, Some("task"), &message).unwrap(), 2);
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.ends_with("krypper task: error: task routing state is invalid or unsupported\n")
        );
        assert!(!output.contains("EOF while parsing"));
    }
}
