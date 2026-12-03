//! Process supervision: leases, bounded pipes, reaping and the two run entry points.

use crate::host::effective_uid;
use crate::{
    runner_contract::RUNNER_MOUNT_PATH,
    runner_protocol::{ACK_FD, STATUS_FD},
    LandlockRequirement, ProcessOutputObserver, SandboxBackend, SandboxExecutionBackend,
    SandboxIsolationEvidence, SandboxRunRequest, SandboxRunResult, ValidatedExecutionRequirements,
};
use std::io;

mod cgroup;
mod contained_run;
mod outcome;
mod process;
mod recovery;
mod supervision;

use contained_run::run_with_containment;

const RUNNER_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
use cgroup::record_event;
use cgroup::Supervisor;
use outcome::{resolve_outcome, StopReason};
struct Backend;

pub(super) fn backend() -> &'static dyn SandboxExecutionBackend {
    static BACKEND: Backend = Backend;
    &BACKEND
}

impl SandboxExecutionBackend for Backend {
    fn identity(&self) -> Option<SandboxBackend> {
        Some(SandboxBackend::Bubblewrap)
    }

    fn supports_control(&self, control: crate::SandboxControl) -> bool {
        match control {
            crate::SandboxControl::LandlockFilesystemWrites => true,
            crate::SandboxControl::IsolatedLoopbackNetwork => true,
            crate::SandboxControl::BoundedWorkspaceSnapshot
            | crate::SandboxControl::SeccompFilter => {
                cfg!(all(
                    target_endian = "little",
                    any(
                        target_arch = "x86_64",
                        target_arch = "aarch64",
                        target_arch = "riscv64"
                    )
                ))
            }
            _ => true,
        }
    }

    fn run(
        &self,
        request: SandboxRunRequest,
        observer: &mut dyn ProcessOutputObserver,
    ) -> SandboxRunResult {
        run_with_containment(request, effective_uid() != 0, observer)
    }
}

#[cfg(test)]
fn run_without_containment(request: SandboxRunRequest) -> SandboxRunResult {
    run_with_containment(request, false, &mut crate::DiscardProcessOutputObserver)
}

fn confirm_setup(
    evidence: &mut SandboxIsolationEvidence,
    readiness_output: io::Result<String>,
    verify_cgroup: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !readiness_output?.is_empty() {
        return Err(io::Error::other("unexpected sandbox output"));
    }
    verify_cgroup()?;
    evidence.mark_applied();
    Ok(())
}

fn settle_before_launch(
    result: &mut SandboxRunResult,
    supervisor: &mut Supervisor,
    stop: StopReason,
) {
    result.cleanup_confirmed = supervisor.clean();
    result.outcome = resolve_outcome(stop, &[], result.cleanup_confirmed);
}

fn cargo_command_args(
    requirements: &ValidatedExecutionRequirements,
    test_filter: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        std::ffi::OsString::from("--"),
        requirements.executable().path().into(),
    ];
    args.extend(
        requirements
            .arguments()
            .iter()
            .map(std::ffi::OsString::from),
    );
    if let Some(test_filter) = test_filter {
        args.push("--".into());
        args.push(test_filter.into());
    }
    args
}

pub(super) fn landlock_runner_command_args(
    requirement: LandlockRequirement,
    requirements: &ValidatedExecutionRequirements,
    test_filter: Option<&str>,
) -> io::Result<Vec<std::ffi::OsString>> {
    let bounded_copy = requirements.workspace() == crate::WorkspaceRequirement::BoundedCopyV1;
    if bounded_copy && (requirement != LandlockRequirement::Required || test_filter.is_some()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bounded workspace requires direct argv and mandatory Landlock",
        ));
    }
    let mut args = vec![
        "--".into(),
        RUNNER_MOUNT_PATH.into(),
        "--krypper-landlock-runner-v1".into(),
        "--status-fd".into(),
        STATUS_FD.to_string().into(),
        "--ack-fd".into(),
        ACK_FD.to_string().into(),
        match requirement {
            LandlockRequirement::Disabled => unreachable!("disabled mode has no runner"),
            LandlockRequirement::Optional => "--optional".into(),
            LandlockRequirement::Required => "--required".into(),
        },
    ];
    if bounded_copy
        || crate::runner_contract::is_read_only_exec_profile_id(requirements.profile_id())
    {
        args.extend(["--profile".into(), requirements.profile_id().into()]);
        if requirements.uses_isolated_loopback() || requirements.uses_managed_connect() {
            use std::os::unix::fs::MetadataExt;
            let namespace = std::fs::metadata("/proc/self/ns/net")?;
            args.extend([
                "--parent-netns-v1".into(),
                format!("{}:{}", namespace.dev(), namespace.ino()).into(),
            ]);
        }
        args.extend(["--cwd".into(), requirements.working_directory().into()]);
    }
    args.extend(cargo_command_args(requirements, test_filter));
    Ok(args)
}

#[cfg(test)]
mod internal_outcome_tests {
    use super::{
        record_event, resolve_outcome, run_without_containment, SandboxRunRequest, StopReason,
    };
    use crate::{RunLimits, SandboxOutcome, SandboxResource, SpawnGateError};
    use std::fs::File;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use uuid::Uuid;

    #[test]
    fn cancellation_after_probe_resolves_before_any_child_launch() {
        let path = std::env::temp_dir().join(format!("krypper-sandbox-cancel-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        let mut supervisor =
            super::cgroup::Supervisor::test_fixture(path.clone(), RunLimits::offline_cargo_test());
        let mut result = crate::SandboxRunResult::empty(
            Uuid::new_v4(),
            SandboxOutcome::SandboxUnavailable,
            256 * 1024,
        );
        super::settle_before_launch(&mut result, &mut supervisor, StopReason::Cancelled);
        assert_eq!(result.outcome, SandboxOutcome::Cancelled);
        assert!(result.cleanup_confirmed);
        assert_eq!(result.output_bytes, 0);
        assert!(result.resource_events.is_empty());
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn missing_containment_never_launches_workspace_code() {
        let workspace =
            std::env::temp_dir().join(format!("krypper-sandbox-uncontained-{}", Uuid::new_v4()));
        std::fs::create_dir(&workspace).unwrap();
        let marker = workspace.join("launched");
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname=\"sandbox_fixture\"\nversion=\"0.1.0\"\nedition=\"2021\"\nbuild=\"build.rs\"\n",
        ).unwrap();
        std::fs::write(
            workspace.join("build.rs"),
            format!(
                "fn main() {{ std::fs::write({:?}, b\"launched\").unwrap(); }}",
                marker
            ),
        )
        .unwrap();
        let directories = crate::DirectoryDescriptors::new(
            File::open(&workspace).unwrap(),
            File::open(&workspace).unwrap(),
            File::open(&workspace).unwrap(),
        );
        let request = SandboxRunRequest::new(
            Uuid::new_v4(),
            Some(directories),
            None,
            RunLimits::new(2_000, 1_000_000, 1024 * 1024, 8192, 1).unwrap(),
            Arc::new(AtomicBool::new(false)),
        )
        .with_spawn_gate(Box::new(|command, spawn| {
            spawn(command).map_err(SpawnGateError::Spawn)
        }));
        let result = run_without_containment(request);
        assert_eq!(result.outcome, SandboxOutcome::SandboxUnavailable);
        assert!(result.cleanup_confirmed);
        assert!(!marker.exists(), "no workspace code may launch");
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn requested_landlock_remains_unknown_when_containment_is_not_reached() {
        let request = SandboxRunRequest::new(
            Uuid::new_v4(),
            None,
            None,
            RunLimits::offline_cargo_test(),
            Arc::new(AtomicBool::new(false)),
        )
        .with_landlock_requirement(crate::LandlockRequirement::Optional)
        .with_spawn_gate(Box::new(|command, spawn| {
            spawn(command).map_err(SpawnGateError::Spawn)
        }));

        let result = run_without_containment(request);
        assert_eq!(result.outcome, SandboxOutcome::SandboxUnavailable);
        let evidence = result.sandbox_evidence.expect("Landlock evidence");
        assert!(evidence.controls().iter().any(|record| {
            record.control == crate::SandboxControl::LandlockFilesystemWrites
                && record.status == crate::SandboxEvidenceStatus::Unknown
        }));
    }

    #[test]
    fn busy_supervisor_keeps_the_unlaunched_result_shape() {
        let workspace =
            std::env::temp_dir().join(format!("krypper-sandbox-busy-{}", Uuid::new_v4()));
        std::fs::create_dir(&workspace).unwrap();
        let directories = crate::DirectoryDescriptors::new(
            File::open(&workspace).unwrap(),
            File::open(&workspace).unwrap(),
            File::open(&workspace).unwrap(),
        );
        let request = SandboxRunRequest::new(
            Uuid::new_v4(),
            Some(directories),
            None,
            RunLimits::offline_cargo_test(),
            Arc::new(AtomicBool::new(false)),
        )
        .with_spawn_gate(Box::new(|command, spawn| {
            spawn(command).map_err(SpawnGateError::Spawn)
        }));

        let result = {
            let _guard = super::recovery::try_active_lock().unwrap();
            super::run_with_containment(request, true, &mut crate::DiscardProcessOutputObserver)
        };

        assert_eq!(result.outcome, SandboxOutcome::Denied);
        assert_eq!(result.output_limit, 0);
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[test]
    fn kernel_limit_events_are_deduplicated_and_ordered() {
        let mut events = Vec::new();
        for resource in [
            SandboxResource::FileSize,
            SandboxResource::Processes,
            SandboxResource::Memory,
            SandboxResource::Cpu,
            SandboxResource::Memory,
        ] {
            record_event(&mut events, resource);
        }
        assert_eq!(
            events,
            [
                SandboxResource::Processes,
                SandboxResource::Memory,
                SandboxResource::Cpu,
                SandboxResource::FileSize
            ]
        );
        assert_eq!(
            resolve_outcome(StopReason::Exited(0), &events, true),
            SandboxOutcome::ResourceLimitExceeded {
                resource: SandboxResource::Processes
            }
        );
    }
}

#[cfg(test)]
mod isolation_evidence_tests {
    use super::{confirm_setup, landlock_runner_command_args};
    use crate::{
        OfflineReadOnlyExecRequest, SandboxBackend, SandboxControl, SandboxEvidenceStatus,
        SandboxExecutable, SandboxIsolationEvidence,
    };
    use std::cell::Cell;
    use std::io;

    fn requested_evidence() -> SandboxIsolationEvidence {
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        evidence.request(SandboxControl::NetworkNamespace);
        evidence.request(SandboxControl::MemoryLimit);
        evidence
    }

    #[test]
    fn setup_is_applied_only_after_readiness_and_cgroup_readback_succeed() {
        let mut evidence = requested_evidence();
        confirm_setup(&mut evidence, Ok(String::new()), || Ok(())).unwrap();

        assert!(evidence
            .controls()
            .iter()
            .all(|record| record.status == SandboxEvidenceStatus::Applied));
        assert!(!evidence
            .controls()
            .iter()
            .any(|record| record.status == SandboxEvidenceStatus::Observed));
    }

    #[test]
    fn loopback_evidence_waits_for_runner_and_does_not_misattribute_failure() {
        let mut evidence = requested_evidence();
        evidence.request(SandboxControl::IsolatedLoopbackNetwork);
        evidence.request(SandboxControl::LandlockFilesystemWrites);
        confirm_setup(&mut evidence, Ok(String::new()), || Ok(())).unwrap();
        for control in [
            SandboxControl::IsolatedLoopbackNetwork,
            SandboxControl::LandlockFilesystemWrites,
        ] {
            assert!(evidence
                .controls()
                .iter()
                .any(|record| record.control == control
                    && record.status == SandboxEvidenceStatus::Requested));
        }
        let mut failed = evidence.clone();
        failed.runner_failed();
        for control in [
            SandboxControl::IsolatedLoopbackNetwork,
            SandboxControl::LandlockFilesystemWrites,
        ] {
            assert!(failed
                .controls()
                .iter()
                .any(|record| record.control == control
                    && record.status == SandboxEvidenceStatus::Unknown));
        }
        evidence.landlock_applied();
        evidence.loopback_applied();
        assert!(evidence
            .controls()
            .iter()
            .all(|record| record.status == SandboxEvidenceStatus::Applied));
    }

    #[test]
    fn managed_connect_broker_failure_replaces_applied_setup_evidence() {
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        evidence.request(SandboxControl::ManagedConnectProxy);
        evidence.request(SandboxControl::ManagedBrokerSeccompFilter);
        evidence.request(SandboxControl::ManagedBrokerNoFilesystemAccess);
        evidence.managed_connect_applied();
        evidence.managed_connect_failed();
        evidence.mark_unknown();

        assert_eq!(
            evidence.controls(),
            &[
                crate::SandboxControlEvidence {
                    control: SandboxControl::ManagedConnectProxy,
                    status: SandboxEvidenceStatus::Failed,
                },
                crate::SandboxControlEvidence {
                    control: SandboxControl::ManagedBrokerSeccompFilter,
                    status: SandboxEvidenceStatus::Applied,
                },
                crate::SandboxControlEvidence {
                    control: SandboxControl::ManagedBrokerNoFilesystemAccess,
                    status: SandboxEvidenceStatus::Applied,
                },
            ]
        );
    }

    #[test]
    fn managed_connect_runner_failure_keeps_broker_controls_unknown() {
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        evidence.request(SandboxControl::ManagedConnectProxy);
        evidence.request(SandboxControl::ManagedBrokerSeccompFilter);
        evidence.request(SandboxControl::ManagedBrokerNoFilesystemAccess);
        evidence.runner_failed();
        evidence.mark_unknown();

        assert!(evidence
            .controls()
            .iter()
            .all(|record| { record.status == SandboxEvidenceStatus::Unknown }));
    }

    #[test]
    fn managed_runner_command_includes_parent_network_namespace_before_cwd() {
        use std::os::unix::fs::MetadataExt;

        let request = OfflineReadOnlyExecRequest::new_managed_connect(
            SandboxExecutable::Cargo,
            vec!["check".into(), "--offline".into(), "--locked".into()],
            ".",
            "api.example.com",
            443,
        )
        .unwrap();
        let args = landlock_runner_command_args(
            crate::LandlockRequirement::Required,
            &request.requirements(),
            None,
        )
        .unwrap();
        let args = args
            .iter()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>();
        let namespace = std::fs::metadata("/proc/self/ns/net").unwrap();
        let expected_namespace = format!("{}:{}", namespace.dev(), namespace.ino());
        let parent_netns = args
            .iter()
            .position(|argument| argument == "--parent-netns-v1");
        let cwd = args.iter().position(|argument| argument == "--cwd");

        assert!(parent_netns.is_some());
        let parent_netns = parent_netns.unwrap();
        assert_eq!(args[parent_netns + 1], expected_namespace);
        assert_eq!(args[parent_netns + 2], "--cwd");
        assert_eq!(cwd, Some(parent_netns + 2));
    }

    #[test]
    fn failed_readiness_keeps_payload_unlaunched_and_controls_unknown() {
        let mut evidence = requested_evidence();
        let cgroup_readback_called = Cell::new(false);
        let payload_started = Cell::new(false);
        let attempt = (|| {
            confirm_setup(
                &mut evidence,
                Err(io::Error::other("readiness failed")),
                || {
                    cgroup_readback_called.set(true);
                    Ok(())
                },
            )?;
            payload_started.set(true);
            Ok::<(), io::Error>(())
        })();
        evidence.mark_unknown();

        assert!(attempt.is_err());
        assert!(!cgroup_readback_called.get());
        assert!(!payload_started.get());
        assert!(evidence
            .controls()
            .iter()
            .all(|record| record.status == SandboxEvidenceStatus::Unknown));
    }

    #[test]
    fn failed_cgroup_readback_does_not_mark_controls_applied() {
        let mut evidence = requested_evidence();
        let result = confirm_setup(&mut evidence, Ok(String::new()), || {
            Err(io::Error::other("cgroup readback failed"))
        });

        assert!(result.is_err());
        evidence.mark_unknown();
        assert!(evidence
            .controls()
            .iter()
            .all(|record| record.status == SandboxEvidenceStatus::Unknown));
    }
}
