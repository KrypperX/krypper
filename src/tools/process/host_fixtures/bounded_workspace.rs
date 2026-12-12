//! Opt-in, fixture-only behavioral evidence for the disposable workspace.
use super::{gate, policy};
use crate::harness::execution::{
    run_goal_turn_with_budget_and_permission_gate, ActionPermissionGate, WorkspaceAction,
    WorkspaceObservation,
};
use crate::task_lifecycle::{TaskSession, TaskState, TurnState};
use crate::test_support::TempDir;
use crate::{
    OfflineBoundedWorkspaceExecRequest, ProcessExecutionProfile, ProcessOutcome, SandboxExecutable,
};
use rejentt_sandbox::{SandboxControl, SandboxEvidenceStatus};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;

const FIXTURE: &str = "real_bounded_workspace_writes_are_disposable_and_setup_fails_closed";
const PAYLOAD: &str = r#"
#[test]
fn verify_workspace_copy() {
    use std::{env, fs, io::ErrorKind, path::Path};
    let cwd = "/workspace/nested/project";
    assert_eq!(env::current_dir().unwrap(), Path::new(cwd));
    assert_eq!(env::var("PWD").unwrap(), cwd);
    assert_eq!(fs::read("canary.txt").unwrap(), b"original");
    assert!(!Path::new("created-in-copy.txt").exists());
    fs::write("canary.txt", b"updated").unwrap();
    fs::write("created-in-copy.txt", b"temporary").unwrap();
    assert_eq!(fs::read("canary.txt").unwrap(), b"updated");
    assert_eq!(fs::read("created-in-copy.txt").unwrap(), b"temporary");

    let lower = "/run/rejentt-workspace-source/nested/project";
    assert_eq!(
        fs::read(format!("{lower}/canary.txt")).unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read_dir(lower).unwrap_err().kind(), ErrorKind::PermissionDenied);
    assert_eq!(
        fs::write("/tmp/rejentt-bounded-workspace-outside", b"outside").unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
    fs::write("/tmp/tmp/within-profile-scratch", b"scratch").unwrap();
    println!("bounded workspace fixture payload completed");
}
"#;

fn run_fixture(root: &Path, host: &super::RealHost) -> crate::ProcessResult {
    let request = OfflineBoundedWorkspaceExecRequest::new(
        SandboxExecutable::Cargo,
        ["test", "--offline", "--locked", "--", "--nocapture"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        "nested/project",
    )
    .unwrap();
    let action = WorkspaceAction::OfflineBoundedWorkspaceExec { request };
    let mut session = TaskSession::new_in_workspace(root).unwrap();
    let task_id = session.create_task("disposable workspace behavior").id();
    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();

    let policy = policy(host);
    let mut prompted = false;
    let result = {
        let mut prompt = |observed_task, observed_turn, observed_action: &WorkspaceAction| {
            assert_eq!((observed_task, observed_turn), (task_id, turn_id));
            assert_eq!(observed_action, &action);
            prompted = true;
            Ok(true)
        };
        let mut gate = ActionPermissionGate::with_offline_policy(
            crate::tools::permission_policy::PermissionMode::Ask,
            &policy,
            Some(&mut prompt),
        );
        let mut decisions = |_: &str, _: &[WorkspaceObservation]| action.clone();
        let execution = run_goal_turn_with_budget_and_permission_gate(
            &mut session,
            task_id,
            turn_id,
            "verify the disposable offline workspace",
            1,
            &mut decisions,
            &mut gate,
        )
        .unwrap();
        let [WorkspaceObservation::ProcessFinished { result }] = execution.observations() else {
            panic!("fixture needs exactly one process result: {execution:?}");
        };
        result.clone()
    };
    assert!(prompted);
    assert_eq!(
        result.profile,
        ProcessExecutionProfile::OfflineBoundedWorkspaceExecV1
    );
    result
}

#[test]
#[ignore = "requires the opt-in compatible Linux host and mandatory Landlock"]
fn real_bounded_workspace_writes_are_disposable_and_setup_fails_closed() {
    if std::env::var_os("REJENTT_REAL_BOUNDED_WORKSPACE").as_deref() != Some(OsStr::new("1")) {
        eprintln!("SKIP {FIXTURE}: REJENTT_REAL_BOUNDED_WORKSPACE=1 is required");
        return;
    }
    let Some(host) = gate(FIXTURE) else {
        return;
    };
    let root = TempDir::with_prefix("rejentt-bounded-workspace-host-");
    let project = root.join("nested/project");
    fs::create_dir_all(project.join("tests")).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname='bounded_workspace_fixture'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        project.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"bounded_workspace_fixture\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(project.join(".cargo")).unwrap();
    // The sandbox omits host /etc, where /usr/bin/cc may resolve through alternatives.
    fs::write(
        project.join(".cargo/config.toml"),
        "[build]\nrustflags = [\"-C\", \"linker=/usr/bin/gcc\"]\n",
    )
    .unwrap();
    fs::write(project.join("tests/snapshot.rs"), PAYLOAD).unwrap();
    fs::write(project.join("canary.txt"), b"original").unwrap();

    for attempt in 1..=2 {
        let result = run_fixture(root.path(), &host);
        assert!(result.succeeded(), "run {attempt}: {result:?}");
        assert!(result.cleanup_confirmed, "run {attempt}: {result:?}");
        assert!(!result.recovery_hold, "run {attempt}: {result:?}");
        assert!(result
            .stdout
            .contains("bounded workspace fixture payload completed"));
        assert_eq!(fs::read(project.join("canary.txt")).unwrap(), b"original");
        assert!(!project.join("created-in-copy.txt").exists());
        let evidence = result.sandbox_evidence.unwrap();
        for control in [
            SandboxControl::BoundedWorkspaceSnapshot,
            SandboxControl::LandlockFilesystemWrites,
            SandboxControl::MemoryLimit,
            SandboxControl::SwapLimit,
            SandboxControl::CgroupCleanup,
        ] {
            assert!(
                evidence
                    .controls()
                    .iter()
                    .any(|r| r.control == control && r.status == SandboxEvidenceStatus::Applied),
                "missing {control:?}: {evidence:?}"
            );
        }
    }

    // A sparse oversized file gives a deterministic copy-stage rejection with little host I/O.
    let too_large = project.join("oversized.bin");
    let file = fs::File::create(&too_large).unwrap();
    file.set_len(33 * 1024 * 1024).unwrap();
    drop(file);
    let denied = run_fixture(root.path(), &host);
    assert_eq!(
        denied.outcome,
        ProcessOutcome::SandboxSetupFailed,
        "{denied:?}"
    );
    assert!(denied.cleanup_confirmed, "{denied:?}");
    assert!(!denied.recovery_hold, "{denied:?}");
    assert!(denied
        .diagnostic
        .as_deref()
        .is_some_and(|diagnostic| { diagnostic.contains("before payload execution") }));
    assert!(!denied
        .stdout
        .contains("bounded workspace fixture payload completed"));
    assert_eq!(fs::read(project.join("canary.txt")).unwrap(), b"original");
    assert!(!project.join("created-in-copy.txt").exists());
    fs::remove_file(too_large).unwrap();

    // The source copy preserves link entries, but the runner may not enter a linked cwd.
    let original_project = root.join("nested/original-project");
    fs::rename(&project, &original_project).unwrap();
    std::os::unix::fs::symlink("original-project", &project).unwrap();
    let denied = run_fixture(root.path(), &host);
    assert_eq!(
        denied.outcome,
        ProcessOutcome::SandboxSetupFailed,
        "{denied:?}"
    );
    assert!(denied.cleanup_confirmed, "{denied:?}");
    assert!(!denied.recovery_hold, "{denied:?}");
    assert!(!denied
        .stdout
        .contains("bounded workspace fixture payload completed"));
    assert_eq!(
        fs::read(original_project.join("canary.txt")).unwrap(),
        b"original"
    );
    assert!(!original_project.join("created-in-copy.txt").exists());
}
