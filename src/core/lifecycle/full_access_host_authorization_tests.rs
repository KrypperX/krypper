use super::{
    full_access_host_spawn_gate, full_access_host_start_available, TaskPermissionSnapshot,
};
#[cfg(target_os = "linux")]
use super::{TaskState, TurnState};
use crate::tools::permission_policy::PermissionMode;
use krypper_sandbox::{SpawnAction, SpawnGateError};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[cfg(target_os = "linux")]
#[test]
fn session_dispatch_runs_direct_argv_in_an_unfenced_host_directory() {
    let workspace = tempfile::tempdir().expect("workspace fixture");
    let host_directory = tempfile::tempdir().expect("outside host directory");
    let mut session =
        super::TaskSession::new_in_workspace(workspace.path()).expect("workspace session");
    let task_id = session.create_task("host process outside workspace").id();
    let turn_id = {
        let task = session.get_task_mut(task_id).expect("task");
        task.transition(TaskState::Running).expect("running task");
        let turn_id = task.create_turn().expect("turn");
        task.transition_turn(turn_id, TurnState::Running)
            .expect("running turn");
        turn_id
    };
    session
        .set_task_permission_mode(task_id, PermissionMode::FullAccess, true)
        .expect("confirmed Full Access mode");
    let request = crate::tools::process::HostProcessRequest::new(
        "/bin/pwd".into(),
        Vec::new(),
        host_directory.path().to_string_lossy().into_owned(),
    )
    .expect("direct host request");

    let result = session
        .run_full_access_host_process(task_id, turn_id, &request)
        .expect("host process dispatch");

    assert_eq!(result.outcome, crate::ProcessOutcome::Exited(0));
    assert_eq!(
        result.profile,
        crate::ProcessExecutionProfile::FullAccessHostProcessV1
    );
    assert_eq!(
        result.stdout.trim(),
        host_directory.path().to_string_lossy()
    );
    assert!(result.cleanup_confirmed);
    assert!(result.sandbox_evidence.is_none());
}

#[test]
fn start_gate_rejects_overlap_even_after_cancellation_until_runner_cleanup_returns() {
    let mut snapshot = TaskPermissionSnapshot {
        mode: PermissionMode::FullAccess,
        full_access_confirmed: true,
        generation: 1,
        task_cancellation: Arc::new(AtomicBool::new(false)),
        active_host_cancellation: None,
        host_process_recovery_hold: false,
    };
    assert!(full_access_host_start_available(&snapshot));

    let cancellation = Arc::new(AtomicBool::new(false));
    snapshot.active_host_cancellation = Some(Arc::clone(&cancellation));
    assert!(!full_access_host_start_available(&snapshot));
    cancellation.store(true, Ordering::SeqCst);
    assert!(!full_access_host_start_available(&snapshot));

    snapshot.active_host_cancellation = None;
    snapshot.host_process_recovery_hold = true;
    assert!(!full_access_host_start_available(&snapshot));
}

#[test]
fn changing_task_mode_cancels_and_invalidates_the_active_host_authorization() {
    let mut session = super::TaskSession::new();
    let task_id = session.create_task("mode change").id();
    session
        .set_task_permission_mode(task_id, PermissionMode::FullAccess, true)
        .unwrap();
    let cancellation = Arc::new(AtomicBool::new(false));
    let initial_generation = {
        let mut snapshots = session.permission_modes.lock().unwrap();
        let snapshot = snapshots.get_mut(&task_id).unwrap();
        snapshot.active_host_cancellation = Some(Arc::clone(&cancellation));
        snapshot.generation
    };

    session
        .set_task_permission_mode(task_id, PermissionMode::Ask, false)
        .unwrap();

    let snapshots = session.permission_modes.lock().unwrap();
    let snapshot = snapshots.get(&task_id).unwrap();
    assert!(cancellation.load(Ordering::SeqCst));
    assert_eq!(snapshot.mode, PermissionMode::Ask);
    assert!(!snapshot.full_access_confirmed);
    assert_eq!(snapshot.generation, initial_generation + 1);
    assert!(snapshot
        .active_host_cancellation
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(active, &cancellation)));
}

#[test]
fn spawn_gate_rechecks_the_task_mode_generation_and_confirmation_before_spawn() {
    let task_id = Uuid::new_v4();
    let cancellation = Arc::new(AtomicBool::new(false));
    let permission_modes = Arc::new(Mutex::new(std::collections::HashMap::from([(
        task_id,
        TaskPermissionSnapshot {
            mode: PermissionMode::FullAccess,
            full_access_confirmed: true,
            generation: 4,
            task_cancellation: Arc::clone(&cancellation),
            active_host_cancellation: Some(Arc::clone(&cancellation)),
            host_process_recovery_hold: false,
        },
    )])));
    let gate = full_access_host_spawn_gate(
        Arc::clone(&permission_modes),
        task_id,
        4,
        Arc::clone(&cancellation),
    );

    // The task changes mode after the runner is created but before the spawn boundary.
    {
        let mut snapshots = permission_modes.lock().unwrap();
        let snapshot = snapshots.get_mut(&task_id).unwrap();
        snapshot.mode = PermissionMode::Ask;
        snapshot.full_access_confirmed = false;
        snapshot.generation += 1;
        cancellation.store(true, Ordering::SeqCst);
    }

    let spawn_calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&spawn_calls);
    let spawn: SpawnAction = Box::new(move |_command| {
        count.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::other("spawn must remain unreachable"))
    });
    let result = gate(Command::new("must-not-run"), spawn);

    assert!(matches!(result, Err(SpawnGateError::Denied)));
    assert_eq!(spawn_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn spawn_gate_rejects_a_different_task_id() {
    let task_id = Uuid::new_v4();
    let other_task_id = Uuid::new_v4();
    let cancellation = Arc::new(AtomicBool::new(false));
    let permission_modes = Arc::new(Mutex::new(std::collections::HashMap::from([(
        task_id,
        TaskPermissionSnapshot {
            mode: PermissionMode::FullAccess,
            full_access_confirmed: true,
            generation: 1,
            task_cancellation: Arc::clone(&cancellation),
            active_host_cancellation: Some(Arc::clone(&cancellation)),
            host_process_recovery_hold: false,
        },
    )])));
    let gate = full_access_host_spawn_gate(permission_modes, other_task_id, 1, cancellation);
    let spawn_calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&spawn_calls);
    let spawn: SpawnAction = Box::new(move |_command| {
        count.fetch_add(1, Ordering::SeqCst);
        Err(std::io::Error::other("spawn must remain unreachable"))
    });

    assert!(matches!(
        gate(Command::new("must-not-run"), spawn),
        Err(SpawnGateError::Denied)
    ));
    assert_eq!(spawn_calls.load(Ordering::SeqCst), 0);
}
