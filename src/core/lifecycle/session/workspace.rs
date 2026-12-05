//! Workspace reads, searches, guidance and writes owned by a task session.

use super::super::errors::{
    WorkspaceCreateDirectoryError, WorkspaceGuidanceReadError, WorkspaceListError,
    WorkspaceReadError, WorkspaceReplaceError, WorkspaceSearchError, WorkspaceSearchLocation,
    WorkspaceWriteError,
};
use super::TaskSession;
use crate::core::task::{Task, TurnState, WorkspaceRevisionFence};
use crate::tools::{
    apply_patch_file_at_with_revision, create_directory_at, create_text_file_at,
    list_task_directory_names_at, read_project_guidance_at, read_root_agents_md_at,
    read_text_file_at, replace_text_file_at_with_revision, search_text_files_at,
    search_tree_text_files_advisory_at, search_tree_text_files_at, AdvisorySearchOmissions,
    FileIdentity, PatchEvidence, WorkspaceRoot,
};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLockReadGuard, RwLockWriteGuard};
use uuid::Uuid;

impl TaskSession {
    pub(super) fn running_workspace_task(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<&Task, WorkspaceReadError> {
        let task = self
            .get_task(task_id)
            .ok_or(WorkspaceReadError::TaskNotFound { task_id })?;
        let turn = match task.get_turn(turn_id) {
            Some(turn) => turn,
            None => {
                let owner_task_id = self
                    .tasks
                    .iter()
                    .find(|candidate| candidate.get_turn(turn_id).is_some())
                    .map(Task::id);
                return match owner_task_id {
                    Some(owner_task_id) => Err(WorkspaceReadError::ForeignTurn {
                        task_id,
                        turn_id,
                        owner_task_id,
                    }),
                    None => Err(WorkspaceReadError::TurnNotFound { task_id, turn_id }),
                };
            }
        };
        if turn.state() != TurnState::Running {
            return Err(WorkspaceReadError::TurnNotRunning {
                turn_id,
                state: turn.state(),
            });
        }
        Ok(task)
    }

    /// Returns the exact captured workspace root for trusted in-crate preflight checks.
    #[cfg(target_os = "linux")]
    pub(crate) fn task_workspace_root(
        &self,
        task_id: Uuid,
    ) -> Result<&WorkspaceRoot, &'static str> {
        let task = self.get_task(task_id).ok_or("task not found")?;
        task.workspace_root
            .as_ref()
            .map(Arc::as_ref)
            .map_err(|_| "task workspace is unavailable")
    }

    pub(crate) fn read_root_project_guidance(
        &self,
        task_id: Uuid,
    ) -> Result<Option<String>, WorkspaceGuidanceReadError> {
        let root = self
            .get_task(task_id)
            .ok_or(WorkspaceGuidanceReadError::WorkspaceUnavailable)?
            .workspace_root
            .as_ref()
            .map_err(|_| WorkspaceGuidanceReadError::WorkspaceUnavailable)?;
        read_root_agents_md_at(root).map_err(Into::into)
    }

    pub(crate) fn read_project_guidance_for_targets(
        &self,
        task_id: Uuid,
        targets: &[PathBuf],
    ) -> Result<Option<String>, WorkspaceGuidanceReadError> {
        let root = self
            .get_task(task_id)
            .ok_or(WorkspaceGuidanceReadError::WorkspaceUnavailable)?
            .workspace_root
            .as_ref()
            .map_err(|_| WorkspaceGuidanceReadError::WorkspaceUnavailable)?;
        read_project_guidance_at(root, targets).map_err(Into::into)
    }

    /// Checks task ownership and running-turn state without performing a workspace operation.
    pub(crate) fn validate_running_turn(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<(), WorkspaceReadError> {
        self.running_workspace_task(task_id, turn_id).map(|_| ())
    }

    /// Captures the current managed revision for an approved registered extension effect.
    pub(crate) fn extension_workspace_snapshot(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
    ) -> Result<(FileIdentity, u64), WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        let snapshot = capture_workspace_read_snapshot(task)?;
        Ok((snapshot.identity, snapshot.revision))
    }

    /// Runs one effect only while the captured workspace identity and revision are still current.
    /// The read lease stays held for the full synchronous effect, excluding managed writers.
    pub(crate) fn with_extension_workspace_snapshot<T>(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        expected_identity: FileIdentity,
        expected_revision: u64,
        effect: impl FnOnce() -> T,
    ) -> Result<Option<T>, WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        let snapshot = capture_workspace_read_snapshot(task)?;
        if snapshot.identity != expected_identity || snapshot.revision != expected_revision {
            return Ok(None);
        }
        Ok(Some(effect()))
    }

    /// Reads one UTF-8 file for a currently running turn owned by this session.
    ///
    /// The relative path is resolved from this task's creation directory and follows the same
    /// workspace boundary, symlink, regular-file, and 1 MiB policies as the `show` command.
    /// This operation borrows the session immutably and does not change lifecycle state or history.
    pub fn read_workspace_file(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
    ) -> Result<String, WorkspaceReadError> {
        let task = self.running_workspace_task(task_id, turn_id)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReadError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        read_text_file_at(root, path.as_os_str()).map_err(|error| WorkspaceReadError::File {
            message: error.message().to_owned(),
        })
    }

    /// Lists immediate filesystem-native entry names for a currently running owned turn.
    ///
    /// The relative path is resolved from this task's creation directory and follows the same
    /// workspace boundary, symlink, missing-path, and directory policies as the `list` command.
    /// Names use the same deterministic order as `list` and can be used directly as path
    /// components. At most 1,024 immediate names are returned; larger directories fail without a
    /// partial result. This operation borrows the session immutably and does not change lifecycle
    /// state or history.
    pub fn list_workspace_directory(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
    ) -> Result<Vec<OsString>, WorkspaceListError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceListError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceListError::Directory {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        list_task_directory_names_at(root, path.as_os_str()).map_err(|error| {
            WorkspaceListError::Directory {
                message: error.message().to_owned(),
            }
        })
    }

    /// Searches immediate regular UTF-8 files in one workspace directory for a literal query.
    ///
    /// Paths are relative to the task's captured workspace. Entry symlinks and non-regular files
    /// are skipped; directory traversal is not recursive. Queries, total bytes scanned, and
    /// returned file-line locations are bounded to 4 KiB, 16 MiB, and 10,000 locations. Each
    /// file remains limited to 1 MiB, and directories use the existing 1,024-entry limit. Query
    /// and file contents are not retained in task activity history.
    pub fn search_workspace_text(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        directory: &Path,
        query: &str,
    ) -> Result<Vec<WorkspaceSearchLocation>, WorkspaceSearchError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceSearchError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceSearchError::Search {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        workspace_search_locations(search_text_files_at(root, directory.as_os_str(), query))
    }

    /// Creates exactly one directory for a currently running turn owned by this session.
    ///
    /// The relative path is resolved from this task's captured workspace. Its parent must already
    /// exist; symlink components, escaping paths, and existing targets are rejected. Creation uses
    /// the process umask and does not change lifecycle state or history.
    pub fn create_workspace_directory(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
    ) -> Result<(), WorkspaceCreateDirectoryError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceCreateDirectoryError::from)?;
        let root = task.workspace_root.as_ref().map_err(|error| {
            WorkspaceCreateDirectoryError::Directory {
                message: format!("task workspace could not be resolved: {}", error.message()),
            }
        })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceCreateDirectoryError::Directory {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        create_directory_at(root, path.as_os_str()).map_err(|error| {
            WorkspaceCreateDirectoryError::Directory {
                message: error.message().to_owned(),
            }
        })
    }

    /// Searches regular UTF-8 files recursively under one workspace directory for a literal query.
    ///
    /// Paths are relative to the task's captured workspace. Entry symlinks and non-regular files
    /// are skipped; hidden entries are included. Queries, files, cumulative bytes, locations,
    /// traversal depth, and directory entries are bounded to 4 KiB, 1 MiB, 16 MiB, 10,000,
    /// 16 levels, and 4,096 entries. Query and file contents are not retained in activity history.
    pub fn search_workspace_tree_text(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        directory: &Path,
        query: &str,
    ) -> Result<Vec<WorkspaceSearchLocation>, WorkspaceSearchError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceSearchError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceSearchError::Search {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        workspace_search_locations(search_tree_text_files_at(
            root,
            directory.as_os_str(),
            query,
        ))
    }

    /// Advisory workspace search for an existing authorized running turn.
    /// This does not change the strict native search contract.
    pub(crate) fn search_advisory_workspace_locations(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        query: &str,
    ) -> Result<(Vec<WorkspaceSearchLocation>, AdvisorySearchOmissions), WorkspaceSearchError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceSearchError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceSearchError::Search {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        let result = search_tree_text_files_advisory_at(root, Path::new(".").as_os_str(), query);
        let (locations, omissions) = result.map_err(|error| WorkspaceSearchError::Search {
            message: error.message().to_owned(),
        })?;
        Ok((workspace_search_locations(Ok(locations))?, omissions))
    }

    /// Creates one UTF-8 file for a currently running turn owned by this session.
    ///
    /// The relative path is resolved from this task's creation directory and follows the same
    /// workspace boundary, symlink, parent-directory, create-only, and 1 MiB policies as the
    /// `write` command. This operation borrows the session immutably and does not change lifecycle
    /// state or history.
    pub fn create_workspace_file(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        text: &str,
    ) -> Result<(), WorkspaceWriteError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceWriteError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceWriteError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceWriteError::File {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        create_text_file_at(root, path.as_os_str(), text).map_err(|error| {
            WorkspaceWriteError::File {
                message: error.message().to_owned(),
            }
        })
    }

    /// Replaces one unique exact text match in an existing UTF-8 file for a running task turn.
    ///
    /// The path is resolved beneath the task's captured workspace. Symlink path components,
    /// non-regular files, missing parents, and content over 1 MiB are rejected. The replacement
    /// is staged beside the original and committed with an atomic rename; this operation does not
    /// change lifecycle state or retain either text value in task history. Returns the resulting
    /// file size in bytes.
    pub fn replace_workspace_text(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        match_text: &str,
        replacement_text: &str,
    ) -> Result<usize, WorkspaceReplaceError> {
        self.replace_workspace_text_with_revision(
            task_id,
            turn_id,
            path,
            match_text,
            replacement_text,
            None,
        )
    }

    pub(crate) fn replace_workspace_text_with_revision(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        match_text: &str,
        replacement_text: &str,
        expected_revision: Option<&str>,
    ) -> Result<usize, WorkspaceReplaceError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceReplaceError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReplaceError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceReplaceError::File {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        replace_text_file_at_with_revision(
            root,
            path.as_os_str(),
            match_text,
            replacement_text,
            expected_revision,
        )
        .map_err(|error| WorkspaceReplaceError::File {
            message: error.message().to_owned(),
        })
    }

    /// Applies one context-checked unified diff to an existing UTF-8 file in a running task.
    ///
    /// The patch is resolved beneath the task's captured workspace. It preserves the file's line
    /// endings and supported permission bits, and succeeds only after atomic replacement and
    /// exact readback verification.
    pub(crate) fn apply_workspace_patch_with_revision(
        &self,
        task_id: Uuid,
        turn_id: Uuid,
        path: &Path,
        patch: &str,
        expected_revision: Option<&str>,
    ) -> Result<PatchEvidence, WorkspaceReplaceError> {
        let task = self
            .running_workspace_task(task_id, turn_id)
            .map_err(WorkspaceReplaceError::from)?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|error| WorkspaceReplaceError::File {
                message: format!("task workspace could not be resolved: {}", error.message()),
            })?;
        let _mutation =
            begin_managed_workspace_mutation(&task.workspace_revision, root).map_err(|_| {
                WorkspaceReplaceError::File {
                    message: "workspace revision state is unavailable".into(),
                }
            })?;
        apply_patch_file_at_with_revision(root, path.as_os_str(), patch, expected_revision).map_err(
            |error| WorkspaceReplaceError::File {
                message: error.message().to_owned(),
            },
        )
    }
}

struct WorkspaceReadSnapshot<'a> {
    _lease: RwLockReadGuard<'a, ()>,
    identity: FileIdentity,
    revision: u64,
}

fn capture_workspace_read_snapshot(
    task: &Task,
) -> Result<WorkspaceReadSnapshot<'_>, WorkspaceReadError> {
    let root = task
        .workspace_root
        .as_ref()
        .map_err(|error| WorkspaceReadError::File {
            message: error.message().to_owned(),
        })?;
    if !super::workspace_revision_fence_is_registered_for_root(&task.workspace_revision, root) {
        return Err(WorkspaceReadError::File {
            message: "workspace revision state is unavailable".into(),
        });
    }
    let (lease, revision) =
        task.workspace_revision
            .begin_read()
            .map_err(|_| WorkspaceReadError::File {
                message: "workspace revision state is unavailable".into(),
            })?;
    let identity = root.identity().map_err(|error| WorkspaceReadError::File {
        message: error.to_string(),
    })?;
    Ok(WorkspaceReadSnapshot {
        _lease: lease,
        identity,
        revision,
    })
}

fn workspace_search_locations(
    result: Result<Vec<(PathBuf, usize)>, crate::tools::CliError>,
) -> Result<Vec<WorkspaceSearchLocation>, WorkspaceSearchError> {
    result
        .map(|matches| {
            matches
                .into_iter()
                .map(|(path, line)| WorkspaceSearchLocation { path, line })
                .collect()
        })
        .map_err(|error| WorkspaceSearchError::Search {
            message: error.message().to_owned(),
        })
}

fn begin_managed_workspace_mutation<'a>(
    revision: &'a Arc<WorkspaceRevisionFence>,
    root: &WorkspaceRoot,
) -> Result<RwLockWriteGuard<'a, ()>, ()> {
    if !super::workspace_revision_fence_is_registered_for_root(revision, root) {
        return Err(());
    }
    revision.begin_mutation()
}

#[cfg(test)]
mod tests {
    use super::TaskSession;
    use crate::core::lifecycle::WorkspaceReadError;
    use crate::core::task::{TaskState, TurnState};
    use uuid::Uuid;

    #[test]
    fn validate_running_turn_preserves_task_and_turn_ownership_errors() {
        let mut session = TaskSession::new();
        let (task_id, running_turn_id, pending_turn_id) = {
            let task = session.create_task("Primary task");
            task.transition(TaskState::Running).unwrap();
            let running_turn_id = task.create_turn().unwrap();
            task.transition_turn(running_turn_id, TurnState::Running)
                .unwrap();
            let pending_turn_id = task.create_turn().unwrap();
            (task.id(), running_turn_id, pending_turn_id)
        };
        let (owner_task_id, foreign_turn_id) = {
            let task = session.create_task("Turn owner");
            task.transition(TaskState::Running).unwrap();
            let turn_id = task.create_turn().unwrap();
            task.transition_turn(turn_id, TurnState::Running).unwrap();
            (task.id(), turn_id)
        };
        let missing_task_id = Uuid::new_v4();
        let missing_turn_id = Uuid::new_v4();

        assert!(matches!(
            session.validate_running_turn(missing_task_id, running_turn_id),
            Err(WorkspaceReadError::TaskNotFound { task_id }) if task_id == missing_task_id
        ));
        assert!(matches!(
            session.validate_running_turn(task_id, foreign_turn_id),
            Err(WorkspaceReadError::ForeignTurn {
                task_id: requested_task_id,
                turn_id,
                owner_task_id: actual_owner_task_id,
            }) if requested_task_id == task_id
                && turn_id == foreign_turn_id
                && actual_owner_task_id == owner_task_id
        ));
        assert!(matches!(
            session.validate_running_turn(task_id, missing_turn_id),
            Err(WorkspaceReadError::TurnNotFound {
                task_id: actual_task_id,
                turn_id,
            }) if actual_task_id == task_id && turn_id == missing_turn_id
        ));
        assert!(matches!(
            session.validate_running_turn(task_id, pending_turn_id),
            Err(WorkspaceReadError::TurnNotRunning {
                turn_id,
                state: TurnState::Pending,
            }) if turn_id == pending_turn_id
        ));
        assert_eq!(
            session.validate_running_turn(task_id, running_turn_id),
            Ok(())
        );
    }
}
