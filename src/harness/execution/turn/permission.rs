use super::super::{workspace_action_name, GoalTurnError, WorkspaceAction};
use super::TurnExtensions;
use crate::task_lifecycle::TaskSession;
use crate::tools::permission_policy::{
    classify_registered_operation, decide, EffectClass, PermissionDecision, PermissionMode,
};
use std::any::Any;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const OFFLINE_PROCESS_APPROVAL_LIFETIME: Duration = Duration::from_secs(60);

/// Synchronous host confirmation for one exact task action. The action and both IDs are
/// borrowed only for this dispatch attempt; a successful answer is never retained or reused.
pub(crate) type PermissionPrompt<'a> =
    dyn FnMut(Uuid, Uuid, &WorkspaceAction) -> Result<bool, ()> + 'a;

/// Installs a host-owned interrupt handler for one exact offline process grant and returns an
/// opaque RAII guard that remains alive only until that action dispatch finishes.
pub(crate) type ProcessInterruptRegistrar<'a> =
    dyn FnMut(Arc<AtomicBool>) -> io::Result<Box<dyn Any>> + 'a;

/// Host-owned per-turn action gate. The process capability flag describes whether the embedding
/// has provisioned the inputs used by the offline profiles; TaskSession remains the final grant
/// authority for each process request.
pub(crate) struct ActionPermissionGate<'a> {
    mode: PermissionMode,
    offline_process_available: bool,
    workspace_reads_only: bool,
    offline_policy: Option<&'a crate::OfflineCargoPolicy>,
    prompt: Option<&'a mut PermissionPrompt<'a>>,
    interrupt_registrar: Option<&'a mut ProcessInterruptRegistrar<'a>>,
}

impl<'a> ActionPermissionGate<'a> {
    pub(crate) fn new(
        mode: PermissionMode,
        offline_process_available: bool,
        prompt: Option<&'a mut PermissionPrompt<'a>>,
    ) -> Self {
        Self {
            mode,
            offline_process_available,
            workspace_reads_only: false,
            offline_policy: None,
            prompt,
            interrupt_registrar: None,
        }
    }

    /// Build the CLI gate around a captured host policy. It forks that immutable template into a
    /// new one-shot grant only after each process action passes this gate.
    pub(crate) fn with_offline_policy(
        mode: PermissionMode,
        offline_policy: &'a crate::OfflineCargoPolicy,
        prompt: Option<&'a mut PermissionPrompt<'a>>,
    ) -> Self {
        Self {
            mode,
            offline_process_available: true,
            workspace_reads_only: false,
            offline_policy: Some(offline_policy),
            prompt,
            interrupt_registrar: None,
        }
    }

    /// Further restrict an embedding to task control and registered workspace reads.
    /// This cannot grant capabilities or replace the selected permission mode.
    pub(crate) fn with_workspace_reads_only(mut self) -> Self {
        self.workspace_reads_only = true;
        self
    }

    /// Implicit file reads are outside the read-only host's registered action policy.
    pub(super) fn allows_automatic_project_guidance(&self) -> bool {
        !self.workspace_reads_only
    }

    /// Attach the CLI's scoped signal handler. Embedders can continue to manage cancellation
    /// through `TaskSession` directly without installing process-global signal handlers.
    pub(crate) fn with_process_interrupt_registrar(
        mut self,
        registrar: &'a mut ProcessInterruptRegistrar<'a>,
    ) -> Self {
        self.interrupt_registrar = Some(registrar);
        self
    }

    pub(super) fn authorize(
        &mut self,
        task_id: Uuid,
        turn_id: Uuid,
        action: &WorkspaceAction,
        _extensions: Option<&TurnExtensions<'_>>,
    ) -> Result<(), GoalTurnError> {
        self.authorize_decision(task_id, turn_id, action)
            .map(|_| ())
    }

    pub(super) fn authorize_for_dispatch(
        &mut self,
        session: &TaskSession,
        task_id: Uuid,
        turn_id: Uuid,
        action: &WorkspaceAction,
        extensions: Option<&TurnExtensions<'_>>,
    ) -> Result<Option<Box<dyn Any>>, GoalTurnError> {
        if let WorkspaceAction::FullAccessHostProcess { .. } = action {
            if self.mode != PermissionMode::FullAccess
                || !session.task_has_confirmed_full_access(task_id)
            {
                return Err(GoalTurnError::PermissionUnavailable {
                    action: "full_access_host_process",
                });
            }
            return self
                .authorize(task_id, turn_id, action, extensions)
                .map(|()| None);
        }
        match action {
            WorkspaceAction::OfflineReadOnlyExec { request } => {
                let operation = workspace_action_name(action);
                let host_approved = self.authorize_decision(task_id, turn_id, action)?;
                if !host_approved {
                    return Err(GoalTurnError::PermissionUnavailable { action: operation });
                }
                let authorization = if let Some(policy) = self.offline_policy {
                    let policy = policy
                        .fork_for_new_grant()
                        .map_err(|_| GoalTurnError::PermissionUnavailable { action: operation })?;
                    session.authorize_offline_read_only_exec_once(
                        task_id,
                        policy,
                        request.clone(),
                        OFFLINE_PROCESS_APPROVAL_LIFETIME,
                    )
                } else {
                    session.authorize_offline_read_only_exec_once_from_current_policy(
                        task_id,
                        request.clone(),
                        OFFLINE_PROCESS_APPROVAL_LIFETIME,
                    )
                };
                authorization
                    .map_err(|_| GoalTurnError::PermissionUnavailable { action: operation })?;
                self.register_interrupt_for_grant(session, task_id, operation)
            }
            WorkspaceAction::OfflineBoundedWorkspaceExec { request } => {
                let operation = workspace_action_name(action);
                let host_approved = self.authorize_decision(task_id, turn_id, action)?;
                if !host_approved {
                    return Err(GoalTurnError::PermissionUnavailable { action: operation });
                }
                let authorization = if let Some(policy) = self.offline_policy {
                    let policy = policy
                        .fork_for_new_grant()
                        .map_err(|_| GoalTurnError::PermissionUnavailable { action: operation })?;
                    session.authorize_offline_bounded_workspace_exec_once(
                        task_id,
                        policy,
                        request.clone(),
                        OFFLINE_PROCESS_APPROVAL_LIFETIME,
                    )
                } else {
                    session.authorize_offline_bounded_workspace_exec_once_from_current_policy(
                        task_id,
                        request.clone(),
                        OFFLINE_PROCESS_APPROVAL_LIFETIME,
                    )
                };
                authorization
                    .map_err(|_| GoalTurnError::PermissionUnavailable { action: operation })?;
                self.register_interrupt_for_grant(session, task_id, operation)
            }
            WorkspaceAction::OfflineCargoTest { test_filter } => {
                self.authorize_decision(task_id, turn_id, action)?;
                if let Some(policy) = self.offline_policy {
                    let policy = policy.fork_for_new_grant().map_err(|_| {
                        GoalTurnError::PermissionUnavailable {
                            action: "offline_cargo_test",
                        }
                    })?;
                    session
                        .authorize_offline_cargo_test_once(
                            task_id,
                            policy,
                            test_filter.as_deref(),
                            OFFLINE_PROCESS_APPROVAL_LIFETIME,
                        )
                        .map_err(|_| GoalTurnError::PermissionUnavailable {
                            action: "offline_cargo_test",
                        })?;
                }
                self.register_interrupt_for_grant(session, task_id, "offline_cargo_test")
            }
            _ => self
                .authorize(task_id, turn_id, action, extensions)
                .map(|()| None),
        }
    }

    fn register_interrupt_for_grant(
        &mut self,
        session: &TaskSession,
        task_id: Uuid,
        action: &'static str,
    ) -> Result<Option<Box<dyn Any>>, GoalTurnError> {
        let Some(registrar) = self.interrupt_registrar.as_mut() else {
            return Ok(None);
        };
        let Some(cancellation) = session.offline_process_grant_cancellation(task_id) else {
            let _ = session.revoke_offline_cargo_tests(task_id);
            return Err(GoalTurnError::PermissionUnavailable { action });
        };
        match registrar(Arc::clone(&cancellation)) {
            Ok(registration) => Ok(Some(registration)),
            Err(_) => {
                cancellation.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = session.revoke_offline_cargo_tests(task_id);
                Err(GoalTurnError::PermissionUnavailable { action })
            }
        }
    }

    fn authorize_decision(
        &mut self,
        task_id: Uuid,
        turn_id: Uuid,
        action: &WorkspaceAction,
    ) -> Result<bool, GoalTurnError> {
        use WorkspaceAction;

        // Unsupported actions are inert error reports handled by the dispatcher. Let them reach
        // that path so malformed input and provider failures retain their normal turn outcome.
        if matches!(action, WorkspaceAction::Unsupported { .. }) {
            return Ok(false);
        }

        let action_name = workspace_action_name(action);
        if self.workspace_reads_only
            && !matches!(
                action,
                WorkspaceAction::Complete { .. }
                    | WorkspaceAction::Continue
                    | WorkspaceAction::Cancel
            )
            && !matches!(
                crate::tools::registry::effect_class_for(action_name),
                Some(crate::tools::registry::EffectClass::ReadOnlyWorkspaceAccess)
            )
        {
            return Err(GoalTurnError::PermissionDenied {
                action: action_name,
            });
        }
        let effect = match action {
            WorkspaceAction::Complete { .. }
            | WorkspaceAction::Continue
            | WorkspaceAction::Cancel => EffectClass::TaskControl,
            WorkspaceAction::Extension { .. } => {
                // A generic action prompt does not expose the exact extension intent.
                return Err(GoalTurnError::PermissionPromptUnavailable {
                    action: "registered extension",
                });
            }
            WorkspaceAction::Unsupported { .. } => EffectClass::Unsupported,
            // The registry is the only source of effect classifications for executable tools.
            // An action without registered metadata is treated as risky and prompts in Ask or
            // fails closed when no trusted prompt channel exists.
            _ => classify_registered_operation(action_name),
        };

        if (effect == EffectClass::FixedOfflineProcess
            || matches!(
                action,
                WorkspaceAction::OfflineReadOnlyExec { .. }
                    | WorkspaceAction::OfflineBoundedWorkspaceExec { .. }
            ))
            && !self.offline_process_available
        {
            return Err(GoalTurnError::PermissionUnavailable {
                action: action_name,
            });
        }

        match decide(self.mode, effect) {
            PermissionDecision::Allow => Ok(false),
            PermissionDecision::Deny => Err(GoalTurnError::PermissionDenied {
                action: action_name,
            }),
            PermissionDecision::Unavailable => Err(GoalTurnError::PermissionUnavailable {
                action: action_name,
            }),
            PermissionDecision::Ask => {
                let prompt = self.prompt.as_deref_mut().ok_or(
                    GoalTurnError::PermissionPromptUnavailable {
                        action: action_name,
                    },
                )?;
                match prompt(task_id, turn_id, action) {
                    Ok(true) => Ok(true),
                    Ok(false) => Err(GoalTurnError::PermissionDenied {
                        action: action_name,
                    }),
                    Err(()) => Err(GoalTurnError::PermissionPromptFailed {
                        action: action_name,
                    }),
                }
            }
        }
    }
}
