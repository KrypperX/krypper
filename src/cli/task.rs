//! The `task` command: option parsing, model selection wiring and the turn loop output.

mod options;
mod permissions;
mod report;
mod repository_context;
mod selection;
mod session;
mod turns;

use options::{parse_task_arguments, TaskArguments};
use permissions::{confirm_full_access_for_task, OfflinePermissionPrompter};
use report::{write_task_report, TaskReport};
#[cfg(test)]
use repository_context::read_repository_context_json;
#[cfg(test)]
use repository_context::RepositoryContextReadError;
use session::{
    prepare_new_task_session, prepare_task_session, PreparedTaskSession, TaskSessionSetupError,
};
use turns::{run_task_turns, TaskOutput, TaskTurnOptions, TaskTurnRun, TaskTurnSources};

use super::checkpoint_files::validate_checkpoint_output_path;
use super::config::ModelDefaults;
use super::fallback_runtime::{CliFallbackRuntime, CliFallbackRuntimeConfig, TaskDecisionSource};
use super::help::{contains_help_before_terminator, usage_error, write_task_help};
use super::model_selection::configured_model_defaults;
use super::settings::user_settings_paths;
use super::task_routing_state::{
    enabled_fallback_policy, has_task_routing_state, remove_task_routing_state,
};
use selection::{
    prepare_model_source, report_task_option_error, resolve_task_options, ResolvedTaskOptions,
};
#[path = "verified_task.rs"]
mod verified_task;
use crate::agent_loop::WorkspaceAction;
use crate::brain::{ModelDecisionSource, OLLAMA_ADDRESS};
use crate::harness::execution::{ActionPermissionGate, ProcessInterruptRegistrar};
use crate::task_lifecycle::{TaskSession, TaskState, TurnState};
use crate::tools::permission_policy::PermissionMode;
use std::ffi::OsString;
use std::io::{self, BufReader, Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

// Leave room for the action command and path beside a maximum-size file body.
const MAX_TASK_ACTION_LINE_BYTES: usize = super::MAX_FILE_SIZE + 4096;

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

fn run_task_with_selection_loader<F>(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
    model_endpoint: SocketAddr,
    use_config: bool,
    load_configured_selection: F,
) -> io::Result<i32>
where
    F: FnMut(
        &mut dyn Write,
    ) -> Result<
        Option<ModelDefaults>,
        super::model_selection::ConfiguredModelSelectionError,
    >,
{
    run_task_impl(
        arguments,
        input,
        output,
        error,
        model_endpoint,
        TaskHost {
            use_config,
            workspace_reads_only: false,
            pinned_session: None,
            bind_cancellation: None,
        },
        load_configured_selection,
    )
}

type BindCancellation<'a> = dyn Fn(Arc<AtomicBool>) -> io::Result<()> + 'a;

struct TaskHost<'a> {
    use_config: bool,
    workspace_reads_only: bool,
    pinned_session: Option<TaskSession>,
    bind_cancellation: Option<&'a BindCancellation<'a>>,
}

#[cfg(feature = "tui")]
pub(super) fn run_pinned_local_task(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    session: TaskSession,
    bind_cancellation: &BindCancellation<'_>,
    workspace_reads_only: bool,
) -> io::Result<i32> {
    run_task_impl(
        arguments,
        input,
        output,
        &mut io::sink(),
        OLLAMA_ADDRESS,
        TaskHost {
            use_config: false,
            workspace_reads_only,
            pinned_session: Some(session),
            bind_cancellation: Some(bind_cancellation),
        },
        |_| Ok(None),
    )
}

fn run_task_impl<F>(
    arguments: &[OsString],
    input: &mut dyn Read,
    output: &mut dyn Write,
    error: &mut dyn Write,
    model_endpoint: SocketAddr,
    host: TaskHost<'_>,
    load_configured_selection: F,
) -> io::Result<i32>
where
    F: FnMut(
        &mut dyn Write,
    ) -> Result<
        Option<ModelDefaults>,
        super::model_selection::ConfiguredModelSelectionError,
    >,
{
    // Pinned host wrappers supply their own known arguments and literal goals.
    // In particular, a goal of "--help" is model data there.
    if host.pinned_session.is_none() && contains_help_before_terminator(arguments) {
        write_task_help(output)?;
        return Ok(0);
    }

    let arguments = match parse_task_arguments(arguments) {
        Ok(arguments) => arguments,
        Err(error_message) => return usage_error(error, Some("task"), &error_message),
    };
    let resolved =
        match resolve_task_options(arguments, host.use_config, error, load_configured_selection) {
            Ok(options) => options,
            Err(cause) => return report_task_option_error(cause, error),
        };

    let early_task_session = if resolved.arguments.task_history_after.is_some() {
        let task_arguments = &resolved.arguments;
        Some(
            match prepare_task_session(
                task_arguments.goal.clone(),
                task_arguments.workspace.as_deref(),
                task_arguments.resume.as_deref(),
                task_arguments.task_history_after.as_deref(),
            ) {
                Ok(prepared) => prepared,
                Err(cause) => {
                    return report_task_session_setup_error(
                        cause,
                        task_arguments.cursor_errors_json,
                        error,
                    )
                }
            },
        )
    } else {
        None
    };

    let full_access_confirmed = if resolved.permission_mode == PermissionMode::FullAccess {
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
                );
            }
            Err(cause) => {
                return usage_error(
                    error,
                    Some("task"),
                    &format!(
                        "Full Access needs a trusted controlling-terminal confirmation ({cause}); no task was started"
                    ),
                );
            }
        }
    } else {
        false
    };

    let stream_text_jsonl = resolved.arguments.stream_text_jsonl;
    let verified = resolved.arguments.verified;
    let mut model_source = match prepare_model_source(&resolved, model_endpoint) {
        Ok(source) => source,
        Err(cause) => return report_task_option_error(cause, error),
    };
    let bounded_fallback_enabled = !verified
        && model_source.is_some()
        && resolved.automatic_resolution.is_some()
        && resolved
            .configured_defaults
            .as_ref()
            .and_then(|defaults| defaults.fallback_budget_micro_usd)
            .is_some();
    if let Some(message) = stream_text_preflight_error(
        stream_text_jsonl,
        verified,
        bounded_fallback_enabled,
        model_source
            .as_ref()
            .map(ModelDecisionSource::supports_text_deltas),
    ) {
        return usage_error(error, Some("task"), message);
    }
    let usage_route = resolved
        .arguments
        .final_usage_route()
        .map(|(provider, model)| (provider, model.to_owned()));
    if usage_route.is_some()
        && model_source
            .as_ref()
            .is_none_or(|source| !source.supports_final_token_usage())
    {
        return usage_error(
            error,
            Some("task"),
            "--task-model-usage-events requires a provider that reports final token usage",
        );
    }
    if let Some(source) = model_source.as_mut().filter(|_| usage_route.is_some()) {
        source.enable_final_token_usage();
    }
    let ResolvedTaskOptions {
        arguments:
            TaskArguments {
                goal,
                workspace,
                checkpoint_out,
                resume,
                activity_jsonl,
                stream_events_jsonl,
                stream_text_jsonl: _,
                json,
                task_start_event,
                task_outcome_events,
                task_history_events,
                task_history_after,
                cursor_errors_json,
                model_usage_jsonl,
                observation_context_budget_bytes,
                verified,
                verify_files,
                ..
            },
        max_actions,
        permission_mode,
        offline_process_configuration,
        offline_process_settings_path,
        repository_context,
        configured_defaults,
        mut automatic_resolution,
        ..
    } = resolved;

    #[cfg(not(target_os = "linux"))]
    let _ = &offline_process_settings_path;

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

    let prepared_task_session = match (early_task_session, host.pinned_session) {
        (Some(prepared), None) => Ok(prepared),
        (None, Some(session)) if workspace.is_none() && resume.is_none() => match goal {
            Some(goal) => prepare_new_task_session(session, goal),
            None => return usage_error(error, Some("task"), "local read needs a goal"),
        },
        (None, None) => prepare_task_session(
            goal,
            workspace.as_deref(),
            resume.as_deref(),
            task_history_after.as_deref(),
        ),
        _ => return usage_error(error, Some("task"), "conflicting task workspace"),
    };
    let prepared_task_session = match prepared_task_session {
        Ok(prepared) => prepared,
        Err(cause) => return report_task_session_setup_error(cause, cursor_errors_json, error),
    };
    let PreparedTaskSession {
        mut session,
        task_id,
        turn_id,
        goal,
        history_start,
    } = prepared_task_session;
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
    if let (Some(bind), Some(flag)) = (host.bind_cancellation, task_cancellation.as_ref()) {
        bind(Arc::clone(flag))?;
    }
    let _task_cancellation_signal = if full_access_confirmed
        || offline_process_configuration.is_some()
        || bounded_fallback_enabled
    {
        let Some(cancellation) = task_cancellation.as_ref().cloned() else {
            return Err(io::Error::other("task cancellation state was unavailable"));
        };
        let registration = if bounded_fallback_enabled {
            TaskCancellationSignal::register_with_conditional_shutdown(cancellation)
        } else {
            TaskCancellationSignal::register(cancellation)
        };
        match registration {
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
                let Some(cancellation) = task_cancellation.as_ref().cloned() else {
                    return Err(io::Error::other("task cancellation state was unavailable"));
                };
                let runtime = match CliFallbackRuntime::new(CliFallbackRuntimeConfig {
                    paths: &paths,
                    task_id,
                    cancellation,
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
    let mut offline_permission_prompter =
        OfflinePermissionPrompter::new(offline_process_configuration.is_some());
    let mut offline_permission_prompt = |_, _, action: &WorkspaceAction| {
        offline_permission_prompter.confirm(action).map_err(|_| ())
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
    if host.workspace_reads_only {
        permission_gate = permission_gate.with_workspace_reads_only();
    }
    let mut writers = TaskOutput::new(output, error, json);
    writeln!(
        writers.human(),
        "Permission mode: {}",
        permission_mode.display_name()
    )?;
    if full_access_confirmed {
        writeln!(
            writers.human(),
            "Full Access: confirmed for this task; direct host processes run without Rejentt sandbox, workspace boundary, or egress restriction"
        )?;
    }
    let TaskTurnRun {
        turn_id,
        turn_results,
        verified_report,
        paused_checkpoint,
        actions_taken,
        usage_delivery_error,
    } = run_task_turns(
        &mut session,
        reader,
        &mut writers,
        &mut permission_gate,
        TaskTurnOptions {
            task_id,
            goal: &goal,
            max_actions,
            verified,
            verify_files: &verify_files,
            checkpoint_out: checkpoint_out.as_deref(),
            activity_jsonl,
            stream_events_jsonl: stream_events_jsonl || json,
            stream_text_jsonl,
            task_start_event,
            task_outcome_events,
            task_history_events,
            history_start,
            model_usage_jsonl,
            usage_route: usage_route
                .as_ref()
                .map(|(provider, model)| (*provider, model.as_str())),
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
        writers.human(),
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

    if let Some(cause) = usage_delivery_error {
        // Report the actual task state or saved pause before surfacing the
        // optional usage stream's delivery error.
        return Err(cause);
    }

    Ok(if succeeded || paused_checkpoint.is_some() {
        0
    } else if cancelled {
        130
    } else {
        1
    })
}

fn report_task_session_setup_error(
    cause: TaskSessionSetupError,
    cursor_errors_json: bool,
    error: &mut dyn Write,
) -> io::Result<i32> {
    match cause {
        TaskSessionSetupError::Usage(message) => usage_error(error, Some("task"), &message),
        TaskSessionSetupError::HistoryCursor(code) if cursor_errors_json => {
            super::task_history::write_cursor_error_json(error, code)
        }
        TaskSessionSetupError::HistoryCursor(_) => usage_error(
            error,
            Some("task"),
            "history cursor is invalid or expired for this saved checkpoint; retry without --task-history-after to rebuild",
        ),
        TaskSessionSetupError::Io(cause) => Err(cause),
    }
}

fn stream_text_preflight_error(
    requested: bool,
    verified: bool,
    automatic_fallback: bool,
    supports_text_deltas: Option<bool>,
) -> Option<&'static str> {
    if !requested {
        return None;
    }
    if verified {
        return Some("--stream-text-jsonl is not supported with --verified");
    }
    if automatic_fallback {
        return Some("--stream-text-jsonl is not supported with automatic fallback");
    }
    match supports_text_deltas {
        Some(true) => None,
        Some(false) => Some("selected provider does not support --stream-text-jsonl"),
        None => Some("--stream-text-jsonl requires a model-backed task with a supported provider"),
    }
}

struct TaskCancellationSignal {
    registration: signal_hook::SigId,
    conditional_shutdown: Option<signal_hook::SigId>,
}

impl TaskCancellationSignal {
    fn register(cancellation: Arc<AtomicBool>) -> io::Result<Self> {
        Self::register_for(signal_hook::consts::SIGINT, cancellation)
    }

    fn register_with_conditional_shutdown(cancellation: Arc<AtomicBool>) -> io::Result<Self> {
        let conditional_shutdown = signal_hook::flag::register_conditional_shutdown(
            signal_hook::consts::SIGINT,
            130,
            Arc::clone(&cancellation),
        )?;
        match signal_hook::flag::register(signal_hook::consts::SIGINT, cancellation) {
            Ok(registration) => Ok(Self {
                registration,
                conditional_shutdown: Some(conditional_shutdown),
            }),
            Err(cause) => {
                signal_hook::low_level::unregister(conditional_shutdown);
                Err(cause)
            }
        }
    }

    fn register_for(signal: i32, cancellation: Arc<AtomicBool>) -> io::Result<Self> {
        signal_hook::flag::register(signal, cancellation).map(|registration| Self {
            registration,
            conditional_shutdown: None,
        })
    }
}

impl Drop for TaskCancellationSignal {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.registration);
        if let Some(registration) = self.conditional_shutdown.take() {
            signal_hook::low_level::unregister(registration);
        }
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
            output.ends_with("rejentt task: error: task routing state is invalid or unsupported\n")
        );
        assert!(!output.contains("EOF while parsing"));
    }
}
