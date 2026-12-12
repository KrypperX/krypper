use super::*;
use crate::core::lifecycle::process_authorization::{GrantMode, GrantScope};
use crate::test_support::TempDir;
use std::fs;
use std::ops::ControlFlow;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

fn policy_fixture() -> (TempDir, crate::OfflineCargoPolicy) {
    let runtime = TempDir::with_prefix("process-grant-api-");
    let toolchain = runtime.path().join("toolchain");
    let registry = runtime.path().join("registry");
    fs::create_dir_all(toolchain.join("bin")).unwrap();
    fs::create_dir_all(&registry).unwrap();
    for name in ["cargo", "rustc"] {
        fs::write(toolchain.join("bin").join(name), b"\x7fELF").unwrap();
    }
    let policy = crate::OfflineCargoPolicy::new(&toolchain, &registry).unwrap();
    (runtime, policy)
}

fn running_turn(session: &mut TaskSession, task_id: Uuid) -> Uuid {
    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let turn = task.create_turn().unwrap();
    task.transition_turn(turn, TurnState::Running).unwrap();
    turn
}

#[test]
fn output_observer_entry_points_preserve_grant_authority_and_session_history() {
    let workspace = TempDir::with_prefix("process-observer-authority-workspace-");
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("process observer authority").id();
    let turn_id = running_turn(&mut session, task_id);
    let snapshot_before = session.snapshot();
    let checkpoint_error_before = format!("{:?}", session.export_checkpoint().unwrap_err());
    let history_before = {
        let task = session.get_task(task_id).unwrap();
        let turn = task.get_turn(turn_id).unwrap();
        (
            task.events().to_vec(),
            task.history().to_vec(),
            task.activity_history().to_vec(),
            turn.events().to_vec(),
            turn.activity_history().to_vec(),
        )
    };

    let direct_request = crate::tools::process::OfflineReadOnlyExecRequest::new(
        crate::tools::process::SandboxExecutable::Cargo,
        vec!["--version".into()],
        ".",
    )
    .unwrap();
    let host_request = crate::tools::process::HostProcessRequest::new(
        "/usr/bin/printf".into(),
        vec!["observer-must-not-run".into()],
        workspace.path().display().to_string(),
    )
    .unwrap();
    let mut delivered = 0;
    let mut observer = |_run_id, _sequence, _stream, _bytes: &[u8]| {
        delivered += 1;
        ControlFlow::Continue(())
    };

    assert_eq!(
        session
            .run_offline_cargo_tests_with_output_observer(task_id, turn_id, None, &mut observer,)
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied
    );
    assert_eq!(
        session
            .run_offline_read_only_exec_with_output_observer(
                task_id,
                turn_id,
                &direct_request,
                &mut observer,
            )
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied
    );
    assert_eq!(
        session
            .run_full_access_host_process_with_output_observer(
                task_id,
                turn_id,
                &host_request,
                &mut observer,
            )
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied
    );

    assert_eq!(
        delivered, 0,
        "denied execution must not invoke its observer"
    );
    assert_eq!(session.snapshot(), snapshot_before);
    let task = session.get_task(task_id).unwrap();
    let turn = task.get_turn(turn_id).unwrap();
    assert_eq!(
        (
            task.events(),
            task.history(),
            task.activity_history(),
            turn.events(),
            turn.activity_history(),
        ),
        (
            history_before.0.as_slice(),
            history_before.1.as_slice(),
            history_before.2.as_slice(),
            history_before.3.as_slice(),
            history_before.4.as_slice(),
        )
    );
    assert_eq!(
        format!("{:?}", session.export_checkpoint().unwrap_err()),
        checkpoint_error_before
    );
}

#[test]
fn bounded_workspace_grant_does_not_authorize_read_only_or_fixed_cargo() {
    let workspace = TempDir::with_prefix("bounded-workspace-exec-grant-");
    let (_runtime, policy) = policy_fixture();
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("bounded workspace grant").id();
    let turn_id = running_turn(&mut session, task_id);
    session
        .authorize_offline_cargo_tests(task_id, policy)
        .unwrap();
    let bounded = crate::OfflineBoundedWorkspaceExecRequest::new(
        crate::SandboxExecutable::Cargo,
        vec!["check".into()],
        "nested/project",
    )
    .unwrap();
    assert_eq!(
        session
            .run_offline_bounded_workspace_exec(task_id, turn_id, &bounded)
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied,
        "legacy Cargo approval cannot authorize a writeable-copy mode"
    );
    session
        .authorize_offline_bounded_workspace_exec_once_from_current_policy(
            task_id,
            bounded.clone(),
            Duration::from_secs(60),
        )
        .unwrap();

    let read_only = crate::OfflineReadOnlyExecRequest::new(
        crate::SandboxExecutable::Cargo,
        vec!["check".into()],
        "nested/project",
    )
    .unwrap();
    assert_eq!(
        session
            .run_offline_read_only_exec(task_id, turn_id, &read_only)
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied
    );
    assert_eq!(
        session
            .run_offline_cargo_tests(task_id, turn_id, None)
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied
    );
    {
        let grants = session.process_grants.lock().unwrap();
        let state = grants.get(&task_id).unwrap().lock().unwrap();
        let grant = state.current.as_ref().unwrap();
        assert_eq!(grant.mode, GrantMode::OneShot);
        assert_eq!(grant.scope, GrantScope::ExactIntent);
        assert_eq!(
            grant.direct_exec,
            Some(DirectExecIntent::BoundedWorkspace(bounded.clone()))
        );
        assert!(grant.approved_digest.is_some());
        assert!(!grant.consumed);
    }
    session.queue_offline_cargo_results_for_test(
        task_id,
        [crate::ProcessResult::empty(crate::ProcessOutcome::Exited(
            0,
        ))],
    );
    let changed = crate::OfflineBoundedWorkspaceExecRequest::new(
        crate::SandboxExecutable::Cargo,
        vec!["test".into()],
        "nested/project",
    )
    .unwrap();
    assert_eq!(
        session
            .run_offline_bounded_workspace_exec(task_id, turn_id, &changed)
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied,
        "a changed argv cannot consume or use the exact approval"
    );
    let result = session
        .run_offline_bounded_workspace_exec(task_id, turn_id, &bounded)
        .unwrap();
    assert!(result.succeeded());
    assert_eq!(
        result.profile,
        crate::ProcessExecutionProfile::OfflineBoundedWorkspaceExecV1
    );
    assert_eq!(
        session
            .run_offline_bounded_workspace_exec(task_id, turn_id, &bounded)
            .unwrap()
            .outcome,
        crate::ProcessOutcome::Denied,
        "approval cannot be replayed"
    );
}

#[test]
fn approved_read_only_exec_is_bound_to_one_request_and_consumed_once() {
    let workspace = TempDir::with_prefix("read-only-exec-grant-workspace-");
    let (_runtime, policy) = policy_fixture();
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("direct process grant").id();
    let turn_id = running_turn(&mut session, task_id);
    session
        .authorize_offline_cargo_tests(task_id, policy)
        .unwrap();
    let grant_state = session
        .process_grants
        .lock()
        .unwrap()
        .get(&task_id)
        .unwrap()
        .clone();
    let source_cancellation = {
        let state = grant_state.lock().unwrap();
        state.current.as_ref().unwrap().policy.cancellation()
    };
    session.queue_offline_cargo_results_for_test(
        task_id,
        [
            crate::ProcessResult::empty(crate::ProcessOutcome::Exited(0)),
            crate::ProcessResult::empty(crate::ProcessOutcome::Exited(0)),
        ],
    );

    let approved = crate::tools::process::OfflineReadOnlyExecRequest::new(
        crate::tools::process::SandboxExecutable::Cargo,
        vec!["--version".into()],
        ".",
    )
    .unwrap();
    let widened = crate::tools::process::OfflineReadOnlyExecRequest::new(
        crate::tools::process::SandboxExecutable::Cargo,
        vec!["--help".into()],
        ".",
    )
    .unwrap();
    let source_facts = {
        let state = grant_state.lock().unwrap();
        state
            .current
            .as_ref()
            .unwrap()
            .policy
            .authorization_facts_for_read_only_exec(&approved)
            .unwrap()
    };
    session
        .authorize_offline_read_only_exec_once_from_current_policy(
            task_id,
            approved.clone(),
            Duration::from_secs(60),
        )
        .unwrap();

    {
        let state = grant_state.lock().unwrap();
        let grant = state.current.as_ref().unwrap();
        assert_eq!(grant.mode, GrantMode::OneShot);
        assert_eq!(grant.scope, GrantScope::ExactIntent);
        assert_eq!(
            grant.direct_exec,
            Some(DirectExecIntent::ReadOnly(approved.clone()))
        );
        assert!(grant.approved_digest.is_some());
    }
    let approved_cancellation = {
        let state = grant_state.lock().unwrap();
        let grant = state.current.as_ref().unwrap();
        let approved_facts = grant
            .policy
            .authorization_facts_for_read_only_exec(&approved)
            .unwrap();
        assert_eq!(
            approved_facts.toolchain_identity, source_facts.toolchain_identity,
            "the approved grant retains the pinned toolchain identity"
        );
        assert_eq!(
            approved_facts.registry_identity, source_facts.registry_identity,
            "the approved grant retains the pinned registry identity"
        );
        grant.policy.cancellation()
    };
    assert!(
        source_cancellation.load(Ordering::SeqCst),
        "replacing the source grant cancels work already using its policy"
    );
    assert!(
        !approved_cancellation.load(Ordering::SeqCst),
        "the new exact-intent grant must have independent cancellation state"
    );
    assert!(
        !Arc::ptr_eq(&source_cancellation, &approved_cancellation),
        "each grant epoch owns a distinct cancellation handle"
    );

    let widened_result = session
        .run_offline_read_only_exec(task_id, turn_id, &widened)
        .unwrap();
    assert_eq!(widened_result.outcome, crate::ProcessOutcome::Denied);
    assert_eq!(
        widened_result.profile,
        crate::ProcessExecutionProfile::OfflineReadOnlyExecV1
    );
    assert!(
        !grant_state
            .lock()
            .unwrap()
            .current
            .as_ref()
            .unwrap()
            .consumed
    );

    let accepted = session
        .run_offline_read_only_exec(task_id, turn_id, &approved)
        .unwrap();
    assert_eq!(accepted.outcome, crate::ProcessOutcome::Exited(0));
    assert_eq!(
        accepted.profile,
        crate::ProcessExecutionProfile::OfflineReadOnlyExecV1
    );
    assert!(
        grant_state
            .lock()
            .unwrap()
            .current
            .as_ref()
            .unwrap()
            .consumed
    );

    let stale_cargo_grant = session
        .run_offline_cargo_tests(task_id, turn_id, None)
        .unwrap();
    assert_eq!(
        stale_cargo_grant.outcome,
        crate::ProcessOutcome::Denied,
        "the exact approval replaces the former standing Cargo grant"
    );

    let replay = session
        .run_offline_read_only_exec(task_id, turn_id, &approved)
        .unwrap();
    assert_eq!(replay.outcome, crate::ProcessOutcome::Denied);
}

#[test]
fn extension_effect_read_lease_blocks_managed_writer_until_effect_returns() {
    let workspace = TempDir::with_prefix("extension-workspace-lease-");
    let mut effect_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let effect_task_id = effect_session.create_task("extension effect").id();
    let effect_turn_id = running_turn(&mut effect_session, effect_task_id);
    let mut writer_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let writer_task_id = writer_session.create_task("managed writer").id();
    let writer_turn_id = running_turn(&mut writer_session, writer_task_id);
    let (identity, revision) = effect_session
        .extension_workspace_snapshot(effect_task_id, effect_turn_id)
        .unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let effect_result = effect_session
        .with_extension_workspace_snapshot(
            effect_task_id,
            effect_turn_id,
            identity,
            revision,
            || {
                let writer = thread::spawn(move || {
                    started_tx.send(()).unwrap();
                    let result = writer_session.create_workspace_file(
                        writer_task_id,
                        writer_turn_id,
                        Path::new("writer.txt"),
                        "committed",
                    );
                    done_tx.send(result).unwrap();
                });
                started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
                assert!(matches!(
                    done_rx.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ));
                writer
            },
        )
        .unwrap()
        .expect("captured revision remains current");

    // The effect closure's return drops the read lease, allowing the queued writer to finish.
    effect_result.join().unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .unwrap();
    let (_, final_revision) = effect_session
        .extension_workspace_snapshot(effect_task_id, effect_turn_id)
        .unwrap();
    assert_eq!(final_revision, revision + 1);
}

fn command_for_intent(intent: &ProcessIntent) -> Command {
    let mut command = Command::new("/usr/bin/bwrap");
    command.arg("--unshare-net");
    for (fd, path) in rejentt_sandbox::runner_contract::FIXED_FD_MOUNTS {
        command.arg("--ro-bind-fd").arg(fd.to_string()).arg(path);
    }
    command.arg("--clearenv");
    for (name, value) in rejentt_sandbox::OFFLINE_CARGO_TEST_ENVIRONMENT {
        command.args(["--setenv", name, value]);
    }
    command.args([
        "--chdir",
        rejentt_sandbox::runner_contract::WORKSPACE_MOUNT.1,
        "--",
        rejentt_sandbox::runner_contract::RUNNER_MOUNT_PATH,
        "--rejentt-landlock-runner-v1",
        "--status-fd",
    ]);
    command
        .arg(rejentt_sandbox::runner_protocol::STATUS_FD.to_string())
        .arg("--ack-fd")
        .arg(rejentt_sandbox::runner_protocol::ACK_FD.to_string())
        .args(["--optional", "--"]);
    command.arg(&intent.facts.executable);
    command.args(&intent.facts.arguments);
    if let Some(filter) = &intent.filter {
        command.arg("--").arg(filter);
    }
    command
}

fn command_with_extra_separator(intent: &ProcessIntent) -> Command {
    let mut command = Command::new("/usr/bin/bwrap");
    command.arg("--").arg("--clearenv");
    for (fd, path) in rejentt_sandbox::runner_contract::FIXED_FD_MOUNTS {
        command.arg("--ro-bind-fd").arg(fd.to_string()).arg(path);
    }
    for (name, value) in rejentt_sandbox::OFFLINE_CARGO_TEST_ENVIRONMENT {
        command.args(["--setenv", name, value]);
    }
    command.args([
        "--chdir",
        rejentt_sandbox::runner_contract::WORKSPACE_MOUNT.1,
        "--",
        rejentt_sandbox::runner_contract::RUNNER_MOUNT_PATH,
        "--rejentt-landlock-runner-v1",
        "--status-fd",
    ]);
    command
        .arg(rejentt_sandbox::runner_protocol::STATUS_FD.to_string())
        .arg("--ack-fd")
        .arg(rejentt_sandbox::runner_protocol::ACK_FD.to_string())
        .args(["--optional", "--"]);
    command.arg(&intent.facts.executable);
    command.args(&intent.facts.arguments);
    if let Some(filter) = &intent.filter {
        command.arg("--").arg(filter);
    }
    command
}

#[test]
fn public_grant_apis_preserve_session_scope_validate_filter_expiry_and_revoke() {
    let workspace = TempDir::with_prefix("process-grant-workspace-");
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("grant API fixture").id();

    let (_runtime, policy) = policy_fixture();
    session
        .authorize_offline_cargo_tests(task_id, policy)
        .unwrap();
    let grant_state = session
        .process_grants
        .lock()
        .unwrap()
        .get(&task_id)
        .unwrap()
        .clone();
    let cancellation = {
        let state = grant_state.lock().unwrap();
        let grant = state.current.as_ref().unwrap();
        assert_eq!(grant.mode, GrantMode::Standing);
        assert_eq!(grant.scope, GrantScope::Session);
        assert!(grant.expiry.is_none());
        assert!(grant.allows_filter(None));
        assert!(grant.allows_filter(Some("any_valid_filter")));
        grant.policy.cancellation()
    };

    let (_runtime, policy) = policy_fixture();
    session
        .authorize_offline_cargo_tests_scoped(
            task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(60),
        )
        .unwrap();
    assert!(cancellation.load(Ordering::SeqCst));
    {
        let state = grant_state.lock().unwrap();
        let grant = state.current.as_ref().unwrap();
        assert_eq!(grant.mode, GrantMode::Standing);
        assert_eq!(grant.scope, GrantScope::ExactFilter);
        assert_eq!(grant.exact_filter.as_deref(), Some("selected_case"));
        assert!(grant.expiry.is_some());
        assert!(grant.allows_filter(Some("selected_case")));
        assert!(!grant.allows_filter(Some("other_case")));
        assert!(!grant.allows_filter(None));
    }

    let (_runtime, policy) = policy_fixture();
    assert!(session
        .authorize_offline_cargo_tests_scoped(
            task_id,
            policy,
            Some("--help"),
            Duration::from_secs(60),
        )
        .is_err());
    let (_runtime, policy) = policy_fixture();
    assert!(session
        .authorize_offline_cargo_test_once(task_id, policy, Some("selected_case"), Duration::ZERO)
        .is_err());

    let (_runtime, policy) = policy_fixture();
    assert!(session
        .authorize_offline_cargo_tests_scoped(
            task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(24 * 60 * 60 + 1),
        )
        .is_err());

    let (_runtime, policy) = policy_fixture();
    session
        .authorize_offline_cargo_test_once(
            task_id,
            policy,
            Some("selected_case"),
            Duration::from_millis(1),
        )
        .unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let expired_grant_cancellation = {
        let state = grant_state.lock().unwrap();
        let grant = state.current.as_ref().unwrap();
        assert_eq!(grant.mode, GrantMode::OneShot);
        assert!(grant.expired());
        grant.policy.cancellation()
    };

    let active_cancellation = grant_state
        .lock()
        .unwrap()
        .current
        .as_ref()
        .unwrap()
        .policy
        .cancellation();
    session.revoke_offline_cargo_tests(task_id).unwrap();
    assert!(active_cancellation.load(Ordering::SeqCst));
    assert!(expired_grant_cancellation.load(Ordering::SeqCst));
    let state = grant_state.lock().unwrap();
    assert!(state.current.is_none());
    assert_eq!(state.epoch, 4);
}

#[test]
fn one_shot_install_does_not_hold_grant_lock_while_waiting_on_run_revision_lease() {
    let workspace = TempDir::with_prefix("process-grant-lock-order-");
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("grant lock ordering fixture").id();
    let revision = Arc::clone(&session.get_task(task_id).unwrap().workspace_revision);
    let (_old_runtime, old_policy) = policy_fixture();
    session
        .authorize_offline_cargo_tests(task_id, old_policy)
        .unwrap();
    let state = session
        .process_grants
        .lock()
        .unwrap()
        .get(&task_id)
        .unwrap()
        .clone();
    let old_cancellation = state
        .lock()
        .unwrap()
        .current
        .as_ref()
        .unwrap()
        .policy
        .cancellation();

    let (run_lease, _) = revision.begin_read().unwrap();
    let writer_revision = Arc::clone(&revision);
    let (writer_done_tx, writer_done_rx) = mpsc::sync_channel(1);
    let writer = thread::spawn(move || {
        {
            let _mutation = writer_revision.begin_mutation().unwrap();
        }
        writer_done_tx.send(()).unwrap();
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while revision.pending_mutations() == 0 && std::time::Instant::now() < deadline {
        thread::yield_now();
    }
    let mutation_queued = revision.pending_mutations() == 1;

    let (_runtime, policy) = policy_fixture();
    let read_attempt = revision.pause_next_read_for_test();
    let (installer_done_tx, installer_done_rx) = mpsc::sync_channel(1);
    let installer = thread::spawn(move || {
        let result = session.authorize_offline_cargo_test_once(
            task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(60),
        );
        installer_done_tx.send(result).unwrap();
    });

    let read_attempt_result = read_attempt.wait_until_read_attempted();
    if read_attempt_result.is_err() {
        read_attempt.allow_read();
        drop(run_lease);
        let _ = installer_done_rx.recv_timeout(Duration::from_secs(10));
        let _ = writer_done_rx.recv_timeout(Duration::from_secs(10));
        panic!("one-shot installer did not reach the workspace read lease");
    }
    read_attempt_result
        .expect("one-shot installer must reach the workspace read lease before probing state");
    let gate_state_available = state.try_lock().is_ok();
    read_attempt.allow_read();
    drop(run_lease);
    let install_result = installer_done_rx.recv_timeout(Duration::from_secs(10));
    let writer_finished = writer_done_rx.recv_timeout(Duration::from_secs(10)).is_ok();
    if install_result.is_ok() {
        installer.join().unwrap();
    }
    if writer_finished {
        writer.join().unwrap();
    }
    assert!(
        mutation_queued,
        "workspace mutation writer should be queued"
    );
    assert!(
        gate_state_available,
        "grant installer must release its state lock before waiting for workspace access"
    );
    install_result
        .expect("one-shot grant installation should finish within the timeout")
        .unwrap();
    assert!(writer_finished, "queued workspace mutation should finish");
    assert!(old_cancellation.load(Ordering::SeqCst));
    let state = state.lock().unwrap();
    assert_eq!(state.epoch, 2);
    let grant = state.current.as_ref().unwrap();
    assert_eq!(grant.mode, GrantMode::OneShot);
    assert_eq!(grant.scope, GrantScope::ExactFilter);
    assert_eq!(grant.exact_filter.as_deref(), Some("selected_case"));
}

#[test]
fn workspace_mutation_invalidates_one_shot_approval_before_run() {
    let workspace = TempDir::with_prefix("process-grant-revision-");
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let task_id = session.create_task("one-shot revision fixture").id();
    let (_runtime, policy) = policy_fixture();
    session
        .authorize_offline_cargo_test_once(
            task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(60),
        )
        .unwrap();
    let task = session.get_task(task_id).unwrap();
    let initial_revision = task.workspace_revision.current_revision();
    let grant_state = session
        .process_grants
        .lock()
        .unwrap()
        .get(&task_id)
        .unwrap()
        .clone();
    let approved_digest = grant_state
        .lock()
        .unwrap()
        .current
        .as_ref()
        .unwrap()
        .approved_digest
        .unwrap();

    let turn_id = running_turn(&mut session, task_id);
    session
        .create_workspace_file(task_id, turn_id, Path::new("created.txt"), "new content")
        .unwrap();
    let task = session.get_task(task_id).unwrap();
    let current_revision = task.workspace_revision.current_revision();
    assert_eq!(current_revision, initial_revision + 1);
    {
        let state = grant_state.lock().unwrap();
        let grant = state.current.as_ref().unwrap();
        let root = task.workspace_root.as_ref().unwrap();
        let identity = root.identity().unwrap();
        let current_intent = process_intent(
            grant,
            session.id,
            Some("selected_case"),
            root,
            current_revision,
        )
        .unwrap();
        assert_ne!(current_intent.digest().unwrap(), approved_digest);
        assert_eq!(
            grant.approved_digest,
            Some(
                process_intent(
                    grant,
                    session.id,
                    Some("selected_case"),
                    root,
                    initial_revision,
                )
                .unwrap()
                .digest()
                .unwrap()
            )
        );
        assert_eq!(identity, current_intent.workspace_identity);
    }

    let result = session
        .run_offline_cargo_tests(task_id, turn_id, Some("selected_case"))
        .unwrap();
    assert_eq!(result.outcome, crate::ProcessOutcome::Denied);
    assert!(
        !grant_state
            .lock()
            .unwrap()
            .current
            .as_ref()
            .unwrap()
            .consumed
    );
}

#[test]
fn sibling_task_workspace_mutation_invalidates_one_shot_approval() {
    let workspace = TempDir::with_prefix("process-grant-sibling-revision-");
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let authorized_task_id = session.create_task("authorized task").id();
    let sibling_task_id = session.create_task("sibling writer task").id();
    let authorized_revision = Arc::clone(
        &session
            .get_task(authorized_task_id)
            .unwrap()
            .workspace_revision,
    );
    let sibling_revision = Arc::clone(
        &session
            .get_task(sibling_task_id)
            .unwrap()
            .workspace_revision,
    );
    assert!(Arc::ptr_eq(&authorized_revision, &sibling_revision));

    let (_runtime, policy) = policy_fixture();
    session
        .authorize_offline_cargo_test_once(
            authorized_task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(60),
        )
        .unwrap();
    let authorized_turn = running_turn(&mut session, authorized_task_id);
    let sibling_turn = running_turn(&mut session, sibling_task_id);
    session
        .create_workspace_file(
            sibling_task_id,
            sibling_turn,
            Path::new("sibling-created.txt"),
            "changed by another task",
        )
        .unwrap();

    assert_eq!(authorized_revision.current_revision(), 1);
    let result = session
        .run_offline_cargo_tests(authorized_task_id, authorized_turn, Some("selected_case"))
        .unwrap();
    assert_eq!(result.outcome, crate::ProcessOutcome::Denied);
    assert!(
        !session
            .process_grants
            .lock()
            .unwrap()
            .get(&authorized_task_id)
            .unwrap()
            .lock()
            .unwrap()
            .current
            .as_ref()
            .unwrap()
            .consumed
    );
}

#[test]
fn another_session_mutation_invalidates_one_shot_for_same_workspace() {
    let workspace = TempDir::with_prefix("process-grant-other-session-revision-");
    let mut authorized_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let mut writer_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let authorized_task_id = authorized_session.create_task("authorized task").id();
    let writer_task_id = writer_session.create_task("writer task").id();
    let authorized_revision = Arc::clone(
        &authorized_session
            .get_task(authorized_task_id)
            .unwrap()
            .workspace_revision,
    );
    let writer_revision = Arc::clone(
        &writer_session
            .get_task(writer_task_id)
            .unwrap()
            .workspace_revision,
    );
    assert!(Arc::ptr_eq(&authorized_revision, &writer_revision));

    let (_runtime, policy) = policy_fixture();
    authorized_session
        .authorize_offline_cargo_test_once(
            authorized_task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(60),
        )
        .unwrap();
    let authorized_turn = running_turn(&mut authorized_session, authorized_task_id);
    let writer_turn = running_turn(&mut writer_session, writer_task_id);
    writer_session
        .create_workspace_file(
            writer_task_id,
            writer_turn,
            Path::new("other-session-created.txt"),
            "changed by another session",
        )
        .unwrap();

    let result = authorized_session
        .run_offline_cargo_tests(authorized_task_id, authorized_turn, Some("selected_case"))
        .unwrap();
    assert_eq!(result.outcome, crate::ProcessOutcome::Denied);
    assert!(
        !authorized_session
            .process_grants
            .lock()
            .unwrap()
            .get(&authorized_task_id)
            .unwrap()
            .lock()
            .unwrap()
            .current
            .as_ref()
            .unwrap()
            .consumed
    );
}

#[test]
fn recovered_workspace_identity_cannot_authorize_with_a_private_fallback_fence() {
    let workspace = TempDir::with_prefix("process-grant-fallback-fence-");
    let mut authorized_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let mut writer_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let authorized_task_id = authorized_session.create_task("authorized task").id();
    let writer_task_id = writer_session.create_task("writer task").id();

    let shared_revision = Arc::clone(
        &authorized_session
            .get_task(authorized_task_id)
            .unwrap()
            .workspace_revision,
    );
    let writer_revision = Arc::clone(
        &writer_session
            .get_task(writer_task_id)
            .unwrap()
            .workspace_revision,
    );
    assert!(Arc::ptr_eq(&shared_revision, &writer_revision));

    let (_runtime, policy) = policy_fixture();
    authorized_session
        .authorize_offline_cargo_tests(authorized_task_id, policy)
        .unwrap();

    // A private default fence models identity lookup failing at task creation and
    // succeeding later. Such a task can still use workspace helpers, but process
    // authorization must not treat its task-local revision as workspace-wide.
    let fallback_revision = Arc::new(WorkspaceRevisionFence::default());
    authorized_session
        .get_task_mut(authorized_task_id)
        .unwrap()
        .workspace_revision = Arc::clone(&fallback_revision);
    let root = authorized_session
        .get_task(authorized_task_id)
        .unwrap()
        .workspace_root
        .as_ref()
        .unwrap();
    assert!(!workspace_revision_fence_is_registered_for_root(
        &fallback_revision,
        root
    ));

    let (_runtime, policy) = policy_fixture();
    assert!(authorized_session
        .authorize_offline_cargo_test_once(
            authorized_task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(60),
        )
        .is_err());

    let writer_turn = running_turn(&mut writer_session, writer_task_id);
    writer_session
        .create_workspace_file(
            writer_task_id,
            writer_turn,
            Path::new("fallback-fence-write.txt"),
            "managed mutation",
        )
        .unwrap();
    assert_eq!(writer_revision.current_revision(), 1);
    assert_eq!(fallback_revision.current_revision(), 0);

    let authorized_turn = running_turn(&mut authorized_session, authorized_task_id);
    let result = authorized_session
        .run_offline_cargo_tests(authorized_task_id, authorized_turn, None)
        .unwrap();
    assert_eq!(result.outcome, crate::ProcessOutcome::Denied);
}

#[test]
fn managed_workspace_mutations_fail_closed_with_a_private_fallback_fence() {
    let workspace = TempDir::with_prefix("process-grant-fallback-writer-fence-");
    fs::write(workspace.path().join("existing.txt"), "before\n").unwrap();
    let mut authorized_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let mut writer_session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let authorized_task_id = authorized_session.create_task("authorized task").id();
    let writer_task_id = writer_session.create_task("writer task").id();

    let shared_revision = Arc::clone(
        &authorized_session
            .get_task(authorized_task_id)
            .unwrap()
            .workspace_revision,
    );
    let registered_writer_revision = Arc::clone(
        &writer_session
            .get_task(writer_task_id)
            .unwrap()
            .workspace_revision,
    );
    assert!(Arc::ptr_eq(&shared_revision, &registered_writer_revision));

    let (_runtime, policy) = policy_fixture();
    authorized_session
        .authorize_offline_cargo_test_once(
            authorized_task_id,
            policy,
            Some("selected_case"),
            Duration::from_secs(60),
        )
        .unwrap();
    let grant_state = authorized_session
        .process_grants
        .lock()
        .unwrap()
        .get(&authorized_task_id)
        .unwrap()
        .clone();
    let approved_digest = grant_state
        .lock()
        .unwrap()
        .current
        .as_ref()
        .unwrap()
        .approved_digest
        .unwrap();

    // Model a task created while identity lookup failed, then used after it recovers.
    let fallback_revision = Arc::new(WorkspaceRevisionFence::default());
    writer_session
        .get_task_mut(writer_task_id)
        .unwrap()
        .workspace_revision = Arc::clone(&fallback_revision);
    let writer_turn = running_turn(&mut writer_session, writer_task_id);

    // An unregistered fence must not bypass a process read lease held on the shared fence.
    let (read_lease, revision_at_approval) = shared_revision.begin_read().unwrap();
    assert_eq!(revision_at_approval, 0);
    assert!(writer_session
        .create_workspace_directory(writer_task_id, writer_turn, Path::new("new-directory"),)
        .is_err());
    assert!(writer_session
        .create_workspace_file(
            writer_task_id,
            writer_turn,
            Path::new("new-file.txt"),
            "new content",
        )
        .is_err());
    assert!(writer_session
        .replace_workspace_text_with_revision(
            writer_task_id,
            writer_turn,
            Path::new("existing.txt"),
            "before",
            "replaced",
            None,
        )
        .is_err());
    assert!(writer_session
        .apply_workspace_patch_with_revision(
            writer_task_id,
            writer_turn,
            Path::new("existing.txt"),
            "--- a/existing.txt\n+++ b/existing.txt\n@@ -1 +1 @@\n-before\n+patched\n",
            None,
        )
        .is_err());
    drop(read_lease);

    assert!(!workspace.path().join("new-directory").exists());
    assert!(!workspace.path().join("new-file.txt").exists());
    assert_eq!(
        fs::read_to_string(workspace.path().join("existing.txt")).unwrap(),
        "before\n"
    );
    assert_eq!(shared_revision.current_revision(), 0);
    assert_eq!(fallback_revision.current_revision(), 0);
    let state = grant_state.lock().unwrap();
    let grant = state.current.as_ref().unwrap();
    assert_eq!(grant.approved_digest, Some(approved_digest));
    assert!(!grant.consumed);
}

#[test]
fn sibling_task_workspace_mutation_waits_for_process_read_lease() {
    let workspace = TempDir::with_prefix("process-grant-sibling-lease-");
    let mut session = TaskSession::new_in_workspace(workspace.path()).unwrap();
    let first_task_id = session.create_task("process task").id();
    let sibling_task_id = session.create_task("sibling writer task").id();
    let first_revision = Arc::clone(&session.get_task(first_task_id).unwrap().workspace_revision);
    let sibling_revision = Arc::clone(
        &session
            .get_task(sibling_task_id)
            .unwrap()
            .workspace_revision,
    );
    assert!(Arc::ptr_eq(&first_revision, &sibling_revision));

    let (read_lease, _) = first_revision.begin_read().unwrap();
    let mutation_revision = Arc::clone(&sibling_revision);
    let (mutation_done, mutation_result) = mpsc::sync_channel(1);
    let writer = thread::spawn(move || {
        let _mutation = mutation_revision.begin_mutation().unwrap();
        mutation_done.send(()).unwrap();
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while sibling_revision.pending_mutations() == 0 && std::time::Instant::now() < deadline {
        thread::yield_now();
    }
    assert_eq!(sibling_revision.pending_mutations(), 1);
    assert!(mutation_result.try_recv().is_err());

    drop(read_lease);
    mutation_result
        .recv_timeout(Duration::from_secs(2))
        .expect("sibling mutation should proceed after the process read lease ends");
    writer.join().unwrap();
    assert_eq!(first_revision.current_revision(), 1);
}

#[test]
fn product_spawn_gate_rechecks_workspace_fence_and_consumes_one_shot_at_spawn() {
    let workspace = TempDir::with_prefix("process-grant-gate-workspace-");
    let root = Arc::new(capture_workspace_root_at_with_error(workspace.path()).unwrap());
    let identity = root.identity().unwrap();
    let revision = WorkspaceRevisionFence::for_identity(identity);
    let (_runtime, policy) = policy_fixture();
    let expiry = GrantExpiry::from_lifetime(Duration::from_secs(60)).unwrap();
    let mut grant = ProcessGrant {
        task_id: Uuid::from_u128(501),
        grant_id: Uuid::from_u128(502),
        epoch: 1,
        mode: GrantMode::OneShot,
        scope: GrantScope::ExactFilter,
        exact_filter: Some("selected_case".into()),
        expiry: Some(expiry),
        policy: Arc::new(policy),
        direct_exec: None,
        consumed: false,
        approved_digest: None,
    };
    let session_id = Uuid::from_u128(503);
    let intent = process_intent(
        &grant,
        session_id,
        Some("selected_case"),
        &root,
        revision.current_revision(),
    )
    .unwrap();
    let digest = intent.digest().unwrap();
    grant.approved_digest = Some(digest);
    let state = Arc::new(Mutex::new(ProcessGrantState {
        epoch: grant.epoch,
        current: Some(grant.clone()),
    }));
    let gate = process_spawn_gate(ProcessSpawnGateContext {
        state: Arc::clone(&state),
        expected: grant.clone(),
        expected_intent: intent.clone(),
        expected_digest: digest,
        revision: Arc::clone(&revision),
        root: Arc::clone(&root),
        session_id,
        test_filter: Some("selected_case".into()),
    });
    let spawn_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let spawn_calls_for_denied = Arc::clone(&spawn_calls);
    let denied = gate(
        command_with_extra_separator(&intent),
        Box::new(move |_command| {
            spawn_calls_for_denied.fetch_add(1, Ordering::SeqCst);
            Err::<std::process::Child, _>(std::io::Error::other("injected spawn failure"))
        }),
    );
    assert!(matches!(denied, Err(SpawnGateError::Denied)));
    assert_eq!(spawn_calls.load(Ordering::SeqCst), 0);
    assert!(!state.lock().unwrap().current.as_ref().unwrap().consumed);

    let fallback_revision = Arc::new(WorkspaceRevisionFence::default());
    assert!(!workspace_revision_fence_is_registered_for_root(
        &fallback_revision,
        &root
    ));
    let fence_gate = process_spawn_gate(ProcessSpawnGateContext {
        state: Arc::clone(&state),
        expected: grant.clone(),
        expected_intent: intent.clone(),
        expected_digest: digest,
        revision: fallback_revision,
        root: Arc::clone(&root),
        session_id,
        test_filter: Some("selected_case".into()),
    });
    let spawn_calls_for_fence = Arc::clone(&spawn_calls);
    let fence_denied = fence_gate(
        command_for_intent(&intent),
        Box::new(move |_command| {
            spawn_calls_for_fence.fetch_add(1, Ordering::SeqCst);
            Err::<std::process::Child, _>(std::io::Error::other("injected spawn failure"))
        }),
    );
    assert!(matches!(fence_denied, Err(SpawnGateError::Denied)));
    assert_eq!(spawn_calls.load(Ordering::SeqCst), 0);
    assert!(!state.lock().unwrap().current.as_ref().unwrap().consumed);

    let gate = process_spawn_gate(ProcessSpawnGateContext {
        state: Arc::clone(&state),
        expected: grant,
        expected_intent: intent.clone(),
        expected_digest: digest,
        revision,
        root,
        session_id,
        test_filter: Some("selected_case".into()),
    });
    let spawn_calls_for_failed = Arc::clone(&spawn_calls);
    let result = gate(
        command_for_intent(&intent),
        Box::new(move |_command| {
            spawn_calls_for_failed.fetch_add(1, Ordering::SeqCst);
            Err::<std::process::Child, _>(std::io::Error::other("injected spawn failure"))
        }),
    );

    assert!(matches!(result, Err(SpawnGateError::Spawn(_))));
    assert_eq!(spawn_calls.load(Ordering::SeqCst), 1);
    assert!(state.lock().unwrap().current.as_ref().unwrap().consumed);
}
