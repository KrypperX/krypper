//! Task host for the bounded provider fallback decision source.

use super::model_selection::{prepare_model_source_for_selection, ProviderSelection};
use super::settings::UserSettingsPaths;
use super::task_routing_state::{TaskRoutingLease, TaskRoutingStateError, TaskRoutingStateStore};
use crate::agent_loop::{
    BoundedDecisionSource, DecisionFailureCode, DecisionSelection, WorkspaceAction,
    WorkspaceObservation,
};
use crate::brain::{AdapterId, ModelDecisionSource, ModelProvider};
use crate::contracts::goal_turn::task_cancellation_requested;
use crate::fallback::{
    FallbackCheckpoint, FallbackCheckpointState, FallbackDecisionSource, FallbackProviderResponse,
    FallbackRuntime, FallbackStopReason, FallbackTaskState, ProviderCompletion,
};
use crate::harness::context::ObservationCompactionReport;
use crate::routing::{AutomaticRoutingRequest, RoutingCandidate, RoutingSelection};
use serde_json::Value;
use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub(super) struct CliFallbackRuntime {
    store: TaskRoutingStateStore,
    _lease: TaskRoutingLease,
    task_state: FallbackTaskState,
    initial_source: Option<(RoutingSelection, ModelDecisionSource)>,
    action_budget: usize,
    ollama_endpoint: SocketAddr,
    repository_context: Option<Value>,
    observation_context_budget_bytes: Option<usize>,
    last_observation_compaction: Option<ObservationCompactionReport>,
    last_token_usage: Option<crate::brain::ModelTokenUsage>,
    turn_boundary_confirmed: bool,
    cancellation: Arc<AtomicBool>,
}

#[derive(Debug)]
pub(super) enum CliFallbackRuntimeError {
    TaskRoutingState(TaskRoutingStateError),
}

impl fmt::Display for CliFallbackRuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TaskRoutingState(error) => error.fmt(formatter),
        }
    }
}

impl Error for CliFallbackRuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TaskRoutingState(error) => Some(error),
        }
    }
}

pub(super) struct CliFallbackRuntimeConfig<'a> {
    pub(super) paths: &'a UserSettingsPaths,
    pub(super) task_id: Uuid,
    pub(super) cancellation: Arc<AtomicBool>,
    pub(super) resumed: bool,
    pub(super) initial_selection: RoutingSelection,
    pub(super) initial_source: ModelDecisionSource,
    pub(super) action_budget: usize,
    pub(super) ollama_endpoint: SocketAddr,
    pub(super) repository_context: Option<Value>,
    pub(super) observation_context_budget_bytes: Option<usize>,
}

impl CliFallbackRuntime {
    pub(super) fn new(
        config: CliFallbackRuntimeConfig<'_>,
    ) -> Result<Self, CliFallbackRuntimeError> {
        let lease = TaskRoutingLease::acquire(config.paths, config.task_id)
            .map_err(CliFallbackRuntimeError::TaskRoutingState)?;
        let (store, _) = TaskRoutingStateStore::open(config.paths, config.task_id)
            .map_err(CliFallbackRuntimeError::TaskRoutingState)?;
        Ok(Self {
            task_state: cli_fallback_task_state(config.resumed, store.checkpoint().as_ref()),
            store,
            _lease: lease,
            initial_source: Some((config.initial_selection, config.initial_source)),
            action_budget: config.action_budget,
            ollama_endpoint: config.ollama_endpoint,
            repository_context: config.repository_context,
            observation_context_budget_bytes: config.observation_context_budget_bytes,
            last_observation_compaction: None,
            last_token_usage: None,
            turn_boundary_confirmed: false,
            cancellation: config.cancellation,
        })
    }

    pub(super) fn take_token_usage(&mut self) -> Option<crate::brain::ModelTokenUsage> {
        self.last_token_usage.take()
    }

    pub(super) fn take_observation_compaction(&mut self) -> Option<ObservationCompactionReport> {
        self.last_observation_compaction.take()
    }

    fn clear_attempt_diagnostics(&mut self) {
        self.last_token_usage = None;
        self.last_observation_compaction = None;
    }

    fn source_for(
        &mut self,
        selection: &RoutingSelection,
    ) -> Result<ModelDecisionSource, &'static str> {
        let source = match self.initial_source.take() {
            Some((initial_selection, source)) if initial_selection == *selection => source,
            Some((initial_selection, source)) => {
                self.initial_source = Some((initial_selection, source));
                self.new_source(selection)?
            }
            None => self.new_source(selection)?,
        };
        let mut source = source;
        if let Some(context) = self.repository_context.as_ref() {
            if source.adapter_id() != AdapterId::OPENAI_COMPATIBLE {
                return Err("automatic route does not support repository context");
            }
            source.set_repository_context(context.clone())?;
        }
        if let Some(budget_bytes) = self.observation_context_budget_bytes {
            source.set_observation_context_budget(budget_bytes)?;
        }
        Ok(source)
    }

    fn new_source(
        &self,
        selection: &RoutingSelection,
    ) -> Result<ModelDecisionSource, &'static str> {
        let provider = selection
            .provider
            .as_deref()
            .and_then(ModelProvider::parse)
            .ok_or("automatic route has an unsupported provider")?;
        prepare_model_source_for_selection(
            Some(selection.model.clone()),
            Some(ProviderSelection::BuiltIn(provider)),
            self.action_budget,
            self.ollama_endpoint,
            true,
        )?
        .ok_or("automatic route could not create a provider adapter")
    }
}

fn cli_fallback_task_state(
    resumed: bool,
    checkpoint: Option<&FallbackCheckpoint>,
) -> FallbackTaskState {
    if !resumed {
        FallbackTaskState::New
    } else if checkpoint.is_some_and(|checkpoint| {
        checkpoint.state() == FallbackCheckpointState::ActionPendingReconciliation
    }) {
        // The CLI checkpoint has no durable action or observation to reconcile against.
        FallbackTaskState::ResumedUnreconciled
    } else {
        FallbackTaskState::ResumedReconciled
    }
}

impl FallbackRuntime for CliFallbackRuntime {
    fn task_state(&self) -> FallbackTaskState {
        self.task_state
    }

    fn load_checkpoint(&mut self) -> Option<FallbackCheckpoint> {
        self.store.checkpoint()
    }

    fn persist_routing_snapshot(
        &mut self,
        request: &AutomaticRoutingRequest,
        candidates: &[RoutingCandidate],
        policy: &crate::fallback::FallbackPolicy,
        routing_strategy_id: Option<&str>,
    ) -> bool {
        self.store
            .persist_routing_snapshot(request, candidates, *policy, routing_strategy_id)
    }

    fn routing_snapshot_matches(
        &self,
        request: &AutomaticRoutingRequest,
        candidates: &[RoutingCandidate],
        policy: &crate::fallback::FallbackPolicy,
        routing_strategy_id: Option<&str>,
    ) -> bool {
        self.store
            .routing_snapshot_matches(request, candidates, *policy, routing_strategy_id)
    }

    fn persist_checkpoint(&mut self, checkpoint: &FallbackCheckpoint) -> bool {
        self.store.persist_checkpoint(checkpoint)
    }

    fn reconcile_action_handoff(
        &mut self,
        action: &WorkspaceAction,
        observations: &[WorkspaceObservation],
    ) -> bool {
        if self.turn_boundary_confirmed {
            self.turn_boundary_confirmed = false;
            return true;
        }
        let Some(observation) = observations.last() else {
            return false;
        };
        action_matches_observation(action, observation)
    }

    fn confirm_turn_boundary(&mut self) {
        self.turn_boundary_confirmed = true;
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation.load(Ordering::SeqCst)
    }

    fn wait_cancellable(&mut self, delay: Duration) -> bool {
        wait_until_or_cancelled(&self.cancellation, delay)
    }

    fn decide(
        &mut self,
        selection: &RoutingSelection,
        goal: &str,
        observations: &[WorkspaceObservation],
        root_project_guidance: Option<&str>,
    ) -> FallbackProviderResponse {
        self.decide_with_cancellation(selection, goal, observations, root_project_guidance, None)
    }

    fn decide_with_cancellation(
        &mut self,
        selection: &RoutingSelection,
        goal: &str,
        observations: &[WorkspaceObservation],
        root_project_guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> FallbackProviderResponse {
        // An early return before provider entry has no attempt diagnostics.
        self.clear_attempt_diagnostics();
        if self.is_cancelled() || task_cancellation_requested(cancellation) {
            return FallbackProviderResponse::complete(WorkspaceAction::Cancel);
        }
        let mut source = match self.source_for(selection) {
            Ok(source) => source,
            Err(_) => {
                return FallbackProviderResponse::complete(WorkspaceAction::Unsupported {
                    action: format!(
                        "decision_failure:{}",
                        DecisionFailureCode::InvalidModelName.as_code()
                    ),
                })
            }
        };
        let selection = source.choose_action_with_metadata(
            goal,
            observations,
            root_project_guidance,
            cancellation,
        );
        self.last_token_usage = source.take_token_usage();
        self.last_observation_compaction = source.take_observation_compaction();
        let completion = match &selection.action {
            WorkspaceAction::Unsupported { action: label }
                if matches!(
                    selection.action.decision_failure_code(),
                    Some(
                        DecisionFailureCode::ProviderUnavailable
                            | DecisionFailureCode::ProviderRateLimited
                            | DecisionFailureCode::ProviderRejected
                    )
                ) =>
            {
                if DecisionFailureCode::http_status_from_action_label(label).is_some() {
                    ProviderCompletion::ExplicitHttpError
                } else {
                    ProviderCompletion::Ambiguous
                }
            }
            _ => ProviderCompletion::Complete,
        };
        FallbackProviderResponse::with_selection_and_completion(selection, completion)
    }

    fn needs_root_project_guidance(&self) -> bool {
        true
    }
}

fn wait_until_or_cancelled(cancellation: &AtomicBool, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        if cancellation.load(Ordering::SeqCst) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return !cancellation.load(Ordering::SeqCst);
        }
        thread::sleep(remaining.min(CANCELLATION_POLL_INTERVAL));
    }
}

pub(super) enum TaskDecisionSource {
    Single {
        source: ModelDecisionSource,
        selection: Option<RoutingSelection>,
    },
    Fallback(Box<FallbackDecisionSource<CliFallbackRuntime>>),
}

#[derive(Debug)]
pub(super) struct FallbackReconciliationError(FallbackStopReason);

impl fmt::Display for FallbackReconciliationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "fallback task state could not be reconciled: {:?}",
            self.0
        )
    }
}

impl Error for FallbackReconciliationError {}

impl TaskDecisionSource {
    fn clear_fallback_attempt_diagnostics(&mut self) {
        // Routing may stop before CliFallbackRuntime::decide is called.
        if let Self::Fallback(source) = self {
            source.runtime_mut().clear_attempt_diagnostics();
        }
    }

    pub(super) fn choose_action_with_text_deltas(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
        on_text: &mut dyn FnMut(String),
    ) -> DecisionSelection {
        self.clear_fallback_attempt_diagnostics();
        match self {
            Self::Single { source, .. } => source.choose_action_with_text_deltas(
                goal,
                observations,
                guidance,
                cancellation,
                on_text,
            ),
            Self::Fallback(_) => DecisionSelection {
                action: WorkspaceAction::Unsupported {
                    action: "automatic fallback cannot stream provider text".to_owned(),
                },
                tool_call_id: None,
            },
        }
    }

    pub(super) fn take_token_usage(&mut self) -> Option<crate::brain::ModelTokenUsage> {
        match self {
            Self::Single { source, .. } => source.take_token_usage(),
            Self::Fallback(source) => source.runtime_mut().take_token_usage(),
        }
    }

    pub(super) fn take_observation_compaction(&mut self) -> Option<ObservationCompactionReport> {
        match self {
            Self::Single { source, .. } => source.take_observation_compaction(),
            Self::Fallback(source) => source.runtime_mut().take_observation_compaction(),
        }
    }

    pub(super) fn current_selection(&self) -> Option<RoutingSelection> {
        match self {
            Self::Single { selection, .. } => selection.clone(),
            Self::Fallback(source) => Some(source.current_selection().clone()),
        }
    }

    pub(super) fn reconcile_completed_turn(
        &mut self,
        observations: &[WorkspaceObservation],
    ) -> Result<(), FallbackReconciliationError> {
        match self {
            Self::Single { .. } => Ok(()),
            Self::Fallback(source) => source
                .reconcile_completed_turn(observations)
                .map_err(FallbackReconciliationError),
        }
    }
}

impl BoundedDecisionSource for TaskDecisionSource {
    fn choose_action(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
    ) -> WorkspaceAction {
        self.clear_fallback_attempt_diagnostics();
        match self {
            Self::Single { source, .. } => source.choose_action(goal, observations),
            Self::Fallback(source) => source.choose_action(goal, observations),
        }
    }

    fn discard_unexecuted_action(&mut self, action: &WorkspaceAction) -> bool {
        match self {
            Self::Single { .. } => true,
            Self::Fallback(source) => source.discard_unexecuted_action(action),
        }
    }

    fn needs_root_project_guidance(&self) -> bool {
        match self {
            Self::Single { source, .. } => source.needs_root_project_guidance(),
            Self::Fallback(source) => source.needs_root_project_guidance(),
        }
    }

    fn choose_action_with_root_project_guidance(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
    ) -> WorkspaceAction {
        self.clear_fallback_attempt_diagnostics();
        match self {
            Self::Single { source, .. } => {
                source.choose_action_with_root_project_guidance(goal, observations, guidance)
            }
            Self::Fallback(source) => {
                source.choose_action_with_root_project_guidance(goal, observations, guidance)
            }
        }
    }

    fn choose_action_with_cancellation(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> WorkspaceAction {
        self.clear_fallback_attempt_diagnostics();
        match self {
            Self::Single { source, .. } => {
                source.choose_action_with_cancellation(goal, observations, guidance, cancellation)
            }
            Self::Fallback(source) => {
                source.choose_action_with_cancellation(goal, observations, guidance, cancellation)
            }
        }
    }

    fn choose_action_with_metadata(
        &mut self,
        goal: &str,
        observations: &[WorkspaceObservation],
        guidance: Option<&str>,
        cancellation: Option<&AtomicBool>,
    ) -> crate::contracts::goal_turn::DecisionSelection {
        self.clear_fallback_attempt_diagnostics();
        match self {
            Self::Single { source, .. } => {
                source.choose_action_with_metadata(goal, observations, guidance, cancellation)
            }
            Self::Fallback(source) => {
                source.choose_action_with_metadata(goal, observations, guidance, cancellation)
            }
        }
    }
}

fn action_matches_observation(
    action: &WorkspaceAction,
    observation: &WorkspaceObservation,
) -> bool {
    use WorkspaceAction as A;
    use WorkspaceObservation as O;
    match (action, observation) {
        (A::OfflineCargoTest { .. }, O::ProcessFinished { .. }) => true,
        (A::ReadFile { path }, O::FileRead { path: observed, .. })
        | (A::ListDirectory { path }, O::DirectoryListed { path: observed, .. })
        | (A::CreateDirectory { path }, O::DirectoryCreated { path: observed })
        | (A::CreateFile { path, .. }, O::FileCreated { path: observed, .. })
        | (A::ReplaceText { path, .. }, O::TextReplaced { path: observed, .. })
        | (A::ApplyPatch { path, .. }, O::PatchApplied { path: observed, .. }) => path == observed,
        (A::ReadRange { path, .. }, O::FileRangeRead { path: observed, .. }) => path == observed,
        (
            A::SearchText { directory, .. },
            O::TextSearched {
                directory: observed,
                ..
            },
        ) => directory == observed,
        (
            A::SearchTreeText { directory, .. },
            O::TreeTextSearched {
                directory: observed,
                ..
            },
        ) => directory == observed,
        (A::Extension { name, .. }, O::ExtensionCompleted { name: observed, .. }) => {
            name == observed
        }
        (
            action,
            O::ActionFailed {
                action: observed, ..
            },
        ) => action == observed,
        (A::CreateFile { path, .. }, O::FileCreationFailed { path: observed, .. }) => {
            path == observed
        }
        (A::CreateDirectory { path }, O::DirectoryCreationFailed { path: observed, .. }) => {
            path == observed
        }
        (A::ReplaceText { path, .. }, O::TextReplacementFailed { path: observed, .. }) => {
            path == observed
        }
        (A::ApplyPatch { path, .. }, O::PatchFailed { path: observed, .. }) => path == observed,
        (
            A::SearchText { directory, .. },
            O::TextSearchFailed {
                directory: observed,
                ..
            },
        ) => directory == observed,
        (
            A::SearchTreeText { directory, .. },
            O::TreeTextSearchFailed {
                directory: observed,
                ..
            },
        ) => directory == observed,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::error::Error;
    use std::fs;

    #[test]
    fn cli_resume_does_not_assume_pending_action_was_reconciled() {
        let checkpoint = FallbackCheckpoint::restore(
            crate::fallback::FallbackUsage {
                total_provider_requests: 1,
                total_estimated_cost_micro_usd: Some(10),
            },
            RoutingSelection {
                provider: Some("fixture".into()),
                model: "fixture".into(),
                reason: crate::routing::SelectionReasonCode::StableTieBreak,
            },
            FallbackCheckpointState::ActionPendingReconciliation,
        );
        assert_eq!(
            cli_fallback_task_state(true, Some(&checkpoint)),
            FallbackTaskState::ResumedUnreconciled,
        );
        assert_eq!(
            cli_fallback_task_state(false, Some(&checkpoint)),
            FallbackTaskState::New
        );
    }

    #[test]
    fn cancellable_wait_returns_when_cancelled_and_completes_when_not_cancelled() {
        let cancellation = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&cancellation);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            signal.store(true, Ordering::SeqCst);
        });
        assert!(!wait_until_or_cancelled(
            &cancellation,
            Duration::from_secs(1)
        ));
        canceller.join().unwrap();

        let cancellation = AtomicBool::new(false);
        assert!(wait_until_or_cancelled(
            &cancellation,
            Duration::from_millis(1)
        ));
    }

    #[test]
    fn runtime_construction_fails_closed_and_preserves_saved_state_error() {
        let directory = TempDir::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let paths = UserSettingsPaths {
            model: directory.path().join("config.toml"),
            credentials: directory.path().join("credentials.json"),
            permission_mode: directory.path().join("permission-mode"),
            provider_profiles: directory.path().join("provider-profiles.json"),
            model_evidence: directory.path().join("model-evidence.json"),
            model_evidence_key: directory.path().join("model-evidence.key"),
            offline_process: directory.path().join("offline-process.json"),
        };
        let task_id = Uuid::new_v4();
        let state_path = paths
            .model
            .with_file_name(format!("task-routing-{task_id}.json"));
        fs::write(&state_path, b"{").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let source = prepare_model_source_for_selection(
            Some("qwen2.5:0.5b".to_owned()),
            Some(ProviderSelection::BuiltIn(ModelProvider::Ollama)),
            1,
            SocketAddr::from(([127, 0, 0, 1], 11434)),
            false,
        )
        .unwrap()
        .unwrap();
        let error = CliFallbackRuntime::new(CliFallbackRuntimeConfig {
            paths: &paths,
            task_id,
            cancellation: Arc::new(AtomicBool::new(false)),
            resumed: true,
            initial_selection: RoutingSelection {
                provider: Some("ollama".to_owned()),
                model: "qwen2.5:0.5b".to_owned(),
                reason: crate::routing::SelectionReasonCode::OnlyEligibleCandidate,
            },
            initial_source: source,
            action_budget: 1,
            ollama_endpoint: SocketAddr::from(([127, 0, 0, 1], 11434)),
            repository_context: None,
            observation_context_budget_bytes: None,
        })
        .err()
        .unwrap();

        assert!(matches!(
            error,
            CliFallbackRuntimeError::TaskRoutingState(TaskRoutingStateError::InvalidFormat(_))
        ));
        assert_eq!(
            error.to_string(),
            "task routing state is invalid or unsupported"
        );
        let state_error = error
            .source()
            .and_then(|source| source.downcast_ref::<TaskRoutingStateError>())
            .expect("runtime error preserves task-state source");
        assert!(state_error.source().is_some());
    }

    #[test]
    fn fallback_reconciliation_error_preserves_the_reason_and_message() {
        let error = FallbackReconciliationError(FallbackStopReason::UnresolvedProviderRequest);
        assert!(matches!(
            error.0,
            FallbackStopReason::UnresolvedProviderRequest
        ));
        assert_eq!(
            error.to_string(),
            "fallback task state could not be reconciled: UnresolvedProviderRequest"
        );
    }

    #[test]
    fn cli_fallback_runtime_forwards_task_cancellation_to_the_selected_provider() {
        use crate::brain::{AdapterId, ModelTokenUsage, ProviderDecisionSource};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct CancellationProbe {
            forwarded: Arc<AtomicBool>,
        }

        impl BoundedDecisionSource for CancellationProbe {
            fn choose_action(
                &mut self,
                _goal: &str,
                _observations: &[WorkspaceObservation],
            ) -> WorkspaceAction {
                WorkspaceAction::Cancel
            }

            fn choose_action_with_cancellation(
                &mut self,
                _goal: &str,
                _observations: &[WorkspaceObservation],
                _guidance: Option<&str>,
                cancellation: Option<&AtomicBool>,
            ) -> WorkspaceAction {
                self.forwarded
                    .store(cancellation.is_some(), Ordering::SeqCst);
                WorkspaceAction::Cancel
            }
        }

        const USAGE: ModelTokenUsage = ModelTokenUsage {
            prompt_tokens: Some(10),
            completion_tokens: Some(2),
            total_tokens: Some(12),
            cached_prompt_tokens: None,
            reasoning_completion_tokens: None,
        };

        impl ProviderDecisionSource for CancellationProbe {
            fn take_token_usage(&mut self) -> Option<ModelTokenUsage> {
                self.forwarded.load(Ordering::SeqCst).then_some(USAGE)
            }
        }

        let directory = TempDir::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let paths = UserSettingsPaths {
            model: directory.path().join("config.toml"),
            credentials: directory.path().join("credentials.json"),
            permission_mode: directory.path().join("permission-mode"),
            provider_profiles: directory.path().join("provider-profiles.json"),
            model_evidence: directory.path().join("model-evidence.json"),
            model_evidence_key: directory.path().join("model-evidence.key"),
            offline_process: directory.path().join("offline-process.json"),
        };
        let selection = RoutingSelection {
            provider: Some("openai".to_owned()),
            model: "test-model".to_owned(),
            reason: crate::routing::SelectionReasonCode::ManualOverride,
        };
        let forwarded = Arc::new(AtomicBool::new(false));
        let cancellation = Arc::new(AtomicBool::new(false));
        let initial_source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("cli-fallback-cancellation-test"),
            CancellationProbe {
                forwarded: Arc::clone(&forwarded),
            },
        );
        let mut runtime = CliFallbackRuntime::new(CliFallbackRuntimeConfig {
            paths: &paths,
            task_id: Uuid::new_v4(),
            cancellation: Arc::clone(&cancellation),
            resumed: false,
            initial_selection: selection.clone(),
            initial_source,
            action_budget: 1,
            ollama_endpoint: SocketAddr::from(([127, 0, 0, 1], 11434)),
            repository_context: None,
            observation_context_budget_bytes: Some(1024),
        })
        .expect("new CLI fallback runtime");

        let observations = [WorkspaceObservation::FileRead {
            path: std::path::PathBuf::from("synthetic.txt"),
            contents: "fixture observation\n".repeat(1_000),
        }];
        let response = runtime.decide_with_cancellation(
            &selection,
            "goal",
            &observations,
            None,
            Some(&cancellation),
        );
        assert_eq!(response.action(), &WorkspaceAction::Cancel);
        assert!(forwarded.load(Ordering::SeqCst));
        assert!(runtime.last_observation_compaction.is_some());
        assert_eq!(runtime.last_token_usage, Some(USAGE));

        // The next attempted decision starts cancelled and has no report of
        // its own. The previous report was deliberately left unread.
        forwarded.store(false, Ordering::SeqCst);
        cancellation.store(true, Ordering::SeqCst);
        let response = runtime.decide_with_cancellation(
            &selection,
            "already cancelled",
            &[],
            None,
            Some(&cancellation),
        );
        assert_eq!(response.action(), &WorkspaceAction::Cancel);
        assert!(!forwarded.load(Ordering::SeqCst));
        assert!(runtime.take_observation_compaction().is_none());
        assert_eq!(runtime.take_token_usage(), None);

        cancellation.store(false, Ordering::SeqCst);
        runtime.initial_source = Some((
            selection.clone(),
            ModelDecisionSource::from_source_for_test(
                AdapterId::new("cli-fallback-cancellation-test"),
                CancellationProbe {
                    forwarded: Arc::clone(&forwarded),
                },
            ),
        ));
        runtime.decide_with_cancellation(
            &selection,
            "another attempt",
            &observations,
            None,
            Some(&cancellation),
        );
        assert!(runtime.last_observation_compaction.is_some());
        assert_eq!(runtime.last_token_usage, Some(USAGE));

        let invalid_selection = RoutingSelection {
            provider: Some("unsupported-fixture-provider".to_owned()),
            ..selection.clone()
        };
        let response = runtime.decide_with_cancellation(
            &invalid_selection,
            "invalid selection",
            &[],
            None,
            Some(&cancellation),
        );
        assert_eq!(
            response.action().decision_failure_code(),
            Some(DecisionFailureCode::InvalidModelName),
        );
        assert!(runtime.take_observation_compaction().is_none());
        assert_eq!(runtime.take_token_usage(), None);

        runtime.initial_source = Some((
            selection.clone(),
            ModelDecisionSource::from_source_for_test(
                AdapterId::new("cli-fallback-cancellation-test"),
                CancellationProbe {
                    forwarded: Arc::clone(&forwarded),
                },
            ),
        ));
        runtime.decide_with_cancellation(
            &selection,
            "attempt with unread diagnostics",
            &observations,
            None,
            Some(&cancellation),
        );
        assert_eq!(runtime.last_token_usage, Some(USAGE));
        assert!(runtime.last_observation_compaction.is_some());
        let mut source = TaskDecisionSource::Fallback(Box::new(
            FallbackDecisionSource::new(
                crate::fallback::FallbackPolicy::default(),
                AutomaticRoutingRequest::default(),
                selection,
                vec![],
                runtime,
            )
            .expect("wrap the fallback runtime"),
        ));
        forwarded.store(false, Ordering::SeqCst);
        cancellation.store(true, Ordering::SeqCst);
        let response = source.choose_action_with_metadata(
            "stopped before the fallback runtime dispatches",
            &[],
            None,
            Some(&cancellation),
        );
        assert_eq!(response.action, WorkspaceAction::Cancel);
        assert!(!forwarded.load(Ordering::SeqCst));
        assert!(source.take_observation_compaction().is_none());
        assert_eq!(source.take_token_usage(), None);
    }

    #[cfg(unix)]
    #[test]
    fn cli_fallback_runtime_forwards_its_signal_cancellation_to_the_provider() {
        use crate::brain::{AdapterId, ProviderDecisionSource};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct SignalProbe {
            observed_cancellation: Arc<AtomicBool>,
        }

        impl BoundedDecisionSource for SignalProbe {
            fn choose_action(
                &mut self,
                _goal: &str,
                _observations: &[WorkspaceObservation],
            ) -> WorkspaceAction {
                WorkspaceAction::Continue
            }

            fn choose_action_with_cancellation(
                &mut self,
                _goal: &str,
                _observations: &[WorkspaceObservation],
                _guidance: Option<&str>,
                cancellation: Option<&AtomicBool>,
            ) -> WorkspaceAction {
                // SAFETY: this test registered SIGUSR1 to set the fallback runtime's flag.
                unsafe {
                    libc::raise(signal_hook::consts::SIGUSR1);
                }
                self.observed_cancellation.store(
                    cancellation.is_some_and(|flag| flag.load(Ordering::SeqCst)),
                    Ordering::SeqCst,
                );
                WorkspaceAction::Cancel
            }
        }

        impl ProviderDecisionSource for SignalProbe {}

        let directory = TempDir::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let paths = UserSettingsPaths {
            model: directory.path().join("config.toml"),
            credentials: directory.path().join("credentials.json"),
            permission_mode: directory.path().join("permission-mode"),
            provider_profiles: directory.path().join("provider-profiles.json"),
            model_evidence: directory.path().join("model-evidence.json"),
            model_evidence_key: directory.path().join("model-evidence.key"),
            offline_process: directory.path().join("offline-process.json"),
        };
        let selection = RoutingSelection {
            provider: Some("openai".to_owned()),
            model: "test-model".to_owned(),
            reason: crate::routing::SelectionReasonCode::ManualOverride,
        };
        let observed_cancellation = Arc::new(AtomicBool::new(false));
        let task_cancellation = Arc::new(AtomicBool::new(false));
        let _registration = signal_hook::flag::register(
            signal_hook::consts::SIGUSR1,
            Arc::clone(&task_cancellation),
        )
        .expect("register fallback signal");
        let initial_source = ModelDecisionSource::from_source_for_test(
            AdapterId::new("cli-fallback-signal-cancellation-test"),
            SignalProbe {
                observed_cancellation: Arc::clone(&observed_cancellation),
            },
        );
        let mut runtime = CliFallbackRuntime::new(CliFallbackRuntimeConfig {
            paths: &paths,
            task_id: Uuid::new_v4(),
            cancellation: Arc::clone(&task_cancellation),
            resumed: false,
            initial_selection: selection.clone(),
            initial_source,
            action_budget: 1,
            ollama_endpoint: SocketAddr::from(([127, 0, 0, 1], 11434)),
            repository_context: None,
            observation_context_budget_bytes: None,
        })
        .expect("new CLI fallback runtime");

        let response = runtime.decide_with_cancellation(
            &selection,
            "goal",
            &[],
            None,
            Some(&task_cancellation),
        );

        assert_eq!(response.action(), &WorkspaceAction::Cancel);
        assert!(observed_cancellation.load(Ordering::SeqCst));
    }
}
