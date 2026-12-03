use crate::contracts::goal_turn::{workspace_action_name, DecisionSelection, WorkspaceAction};
use crate::contracts::tool_call_id::ToolCallId;
use crate::task_lifecycle::WorkspaceGuidanceReadError;
use crate::tools::registry::workspace_operations;
use std::fmt;

pub(crate) const MAX_PLAN_OPERATIONS: usize = 32;

/// An ordered set of workspace operations proposed for one task turn.
///
/// Plans contain no task-control actions and do not carry a success claim. Harness executes each
/// operation through TaskSession and the Tools registry before using the existing control path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspacePlan {
    operations: Vec<WorkspaceAction>,
    operation_tool_call_ids: Vec<Option<ToolCallId>>,
    project_guidance_context: Option<String>,
}

impl WorkspacePlan {
    /// Creates a plan containing only registered workspace operations up to the requested limit.
    pub fn try_from_actions(
        operations: Vec<WorkspaceAction>,
        maximum: usize,
    ) -> Result<Self, WorkspacePlanError> {
        Self::try_from_selections(
            operations
                .into_iter()
                .map(|action| DecisionSelection {
                    action,
                    tool_call_id: None,
                })
                .collect(),
            maximum,
        )
    }

    /// Creates a plan from validated operation selections, preserving each provider call ID.
    pub(crate) fn try_from_selections(
        selections: Vec<DecisionSelection>,
        maximum: usize,
    ) -> Result<Self, WorkspacePlanError> {
        let maximum = maximum.min(MAX_PLAN_OPERATIONS);
        if selections.is_empty() {
            return Err(WorkspacePlanError::EmptyPlan);
        }
        if selections.len() > maximum {
            return Err(WorkspacePlanError::TooManyOperations { maximum });
        }
        if selections.iter().any(|selection| {
            let action = &selection.action;
            !is_workspace_operation(action)
                || !workspace_operations()
                    .iter()
                    .any(|operation| operation.name() == workspace_action_name(action))
        }) {
            return Err(WorkspacePlanError::UnsupportedOperation);
        }

        let (operations, operation_tool_call_ids): (Vec<_>, Vec<_>) = selections
            .into_iter()
            .map(|selection| (selection.action, selection.tool_call_id))
            .unzip();

        Ok(Self {
            operations,
            operation_tool_call_ids,
            project_guidance_context: None,
        })
    }

    /// Returns the operations in their proposed execution order.
    pub fn operations(&self) -> &[WorkspaceAction] {
        &self.operations
    }

    /// Returns provider IDs aligned with the operations in execution order.
    pub fn operation_tool_call_ids(&self) -> &[Option<ToolCallId>] {
        &self.operation_tool_call_ids
    }

    pub(crate) fn into_selections(self) -> Vec<DecisionSelection> {
        self.operations
            .into_iter()
            .zip(self.operation_tool_call_ids)
            .map(|(action, tool_call_id)| DecisionSelection {
                action,
                tool_call_id,
            })
            .collect()
    }

    pub(crate) fn with_project_guidance_context(
        mut self,
        project_guidance_context: Option<String>,
    ) -> Self {
        self.project_guidance_context = project_guidance_context;
        self
    }

    pub(crate) fn project_guidance_context(&self) -> Option<&str> {
        self.project_guidance_context.as_deref()
    }
}

fn is_workspace_operation(action: &WorkspaceAction) -> bool {
    matches!(
        action,
        WorkspaceAction::OfflineCargoTest { .. }
            | WorkspaceAction::ReadFile { .. }
            | WorkspaceAction::ReadRange { .. }
            | WorkspaceAction::ListDirectory { .. }
            | WorkspaceAction::CreateDirectory { .. }
            | WorkspaceAction::SearchText { .. }
            | WorkspaceAction::SearchTreeText { .. }
            | WorkspaceAction::CreateFile { .. }
            | WorkspaceAction::ReplaceText { .. }
            | WorkspaceAction::ApplyPatch { .. }
    )
}

/// Why Brain could not provide a valid bounded workspace plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspacePlanError {
    /// A plan must contain at least one workspace operation.
    EmptyPlan,
    /// The model proposed more operations than the configured bound.
    TooManyOperations { maximum: usize },
    /// The response contained a tool that is not a registered workspace operation.
    UnsupportedOperation,
    /// A workspace operation had invalid arguments.
    InvalidOperation,
    /// The model response did not contain a valid ordered plan.
    InvalidResponse,
    /// The model request could not be completed.
    ModelRequestFailed,
    /// No action-budget slot remains for a workspace operation and existing control decision.
    ActionBudgetExhausted,
    /// Applicable project guidance could not be read safely from the task workspace.
    RootGuidanceRead(WorkspaceGuidanceReadError),
    /// The target paths changed after their applicable project guidance was supplied.
    GuidanceTargetsChanged,
    /// Opt-in repository context could not be collected safely from the task workspace.
    RepositoryContextFailed,
}

impl fmt::Display for WorkspacePlanError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPlan => formatter.write_str("workspace plan contained no operations"),
            Self::TooManyOperations { maximum } => write!(
                formatter,
                "workspace plan exceeded its limit of {maximum} operations"
            ),
            Self::UnsupportedOperation => {
                formatter.write_str("workspace plan contained an unsupported operation")
            }
            Self::InvalidOperation => {
                formatter.write_str("workspace plan contained an invalid operation")
            }
            Self::InvalidResponse => {
                formatter.write_str("model response did not contain a valid workspace plan")
            }
            Self::ModelRequestFailed => {
                formatter.write_str("model request for a workspace plan failed")
            }
            Self::ActionBudgetExhausted => formatter.write_str(
                "action budget must leave room for a workspace operation and task control",
            ),
            Self::RootGuidanceRead(error) => {
                write!(formatter, "project guidance read failed: {error}")
            }
            Self::GuidanceTargetsChanged => formatter.write_str(
                "workspace plan targets changed after applicable project guidance was supplied",
            ),
            Self::RepositoryContextFailed => {
                formatter.write_str("repository context could not be collected safely")
            }
        }
    }
}

impl std::error::Error for WorkspacePlanError {}
