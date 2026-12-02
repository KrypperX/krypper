use super::*;

impl TaskSession {
    pub(super) fn install_process_grant(
        &self,
        task_id: Uuid,
        policy: Arc<crate::OfflineCargoPolicy>,
        spec: ProcessGrantSpec,
    ) -> Result<(), &'static str> {
        let ProcessGrantSpec {
            mode,
            scope,
            exact_filter,
            expiry,
            read_only_exec,
            source_grant_id,
        } = spec;
        let task = self.get_task(task_id).ok_or("task not found")?;
        let root = task
            .workspace_root
            .as_ref()
            .map_err(|_| "task workspace is unavailable")?;
        if !workspace_revision_fence_is_registered_for_root(&task.workspace_revision, root) {
            return Err("workspace revision state is unavailable");
        }
        if matches!(scope, GrantScope::ExactFilter)
            && crate::tools::process::validate_test_filter(exact_filter.as_deref()).is_err()
        {
            return Err("test filter is invalid");
        }
        let scoped = matches!(scope, GrantScope::ExactFilter | GrantScope::ExactIntent);
        if expiry.is_some() != scoped
            || (scope == GrantScope::ExactIntent
                && (mode != GrantMode::OneShot
                    || exact_filter.is_some()
                    || read_only_exec.is_none()))
            || (scope != GrantScope::ExactIntent && read_only_exec.is_some())
        {
            return Err("grant scope and expiry are inconsistent");
        }
        if policy
            .cancellation()
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("a cancelled process policy cannot be granted");
        }

        let state = {
            let mut grants = self
                .process_grants
                .lock()
                .map_err(|_| "process grant state is unavailable")?;
            grants
                .entry(task_id)
                .or_insert_with(|| Arc::new(Mutex::new(ProcessGrantState::default())))
                .clone()
        };
        let (next_epoch, grant_id) = {
            let mut state = state
                .lock()
                .map_err(|_| "process grant state is unavailable")?;
            if let Some(source_grant_id) = source_grant_id {
                let source_is_current = state.current.as_ref().is_some_and(|grant| {
                    grant.grant_id == source_grant_id
                        && !grant.expired()
                        && !grant.consumed
                        && !grant
                            .policy
                            .cancellation()
                            .load(std::sync::atomic::Ordering::SeqCst)
                });
                if !source_is_current {
                    return Err("trusted process policy changed while authorizing");
                }
            }
            (state.candidate_epoch()?, Uuid::new_v4())
        };
        let mut grant = ProcessGrant {
            task_id,
            grant_id,
            epoch: next_epoch,
            mode,
            scope,
            exact_filter,
            expiry,
            policy,
            read_only_exec,
            consumed: false,
            approved_digest: None,
        };

        let revision_guard = if mode == GrantMode::OneShot {
            let (revision_guard, revision) = task
                .workspace_revision
                .begin_read()
                .map_err(|_| "workspace revision state is unavailable")?;
            let root = task
                .workspace_root
                .as_ref()
                .map_err(|_| "task workspace is unavailable")?;
            let intent = process_intent(
                &grant,
                self.id,
                grant.exact_filter.as_deref(),
                root,
                revision,
            )?;
            grant.approved_digest = Some(intent.digest()?);
            Some(revision_guard)
        } else {
            None
        };

        let mut state = state
            .lock()
            .map_err(|_| "process grant state is unavailable")?;
        if let Some(source_grant_id) = source_grant_id {
            let source_is_current = state.current.as_ref().is_some_and(|source| {
                source.grant_id == source_grant_id
                    && !source.expired()
                    && !source.consumed
                    && !source
                        .policy
                        .cancellation()
                        .load(std::sync::atomic::Ordering::SeqCst)
            });
            if !source_is_current {
                return Err("trusted process policy changed while authorizing");
            }
        }
        state.replace_at_epoch(next_epoch, grant)?;
        drop(revision_guard);
        Ok(())
    }
}
