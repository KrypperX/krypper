//! Process supervision: leases, bounded pipes, reaping and the two run entry points.

use crate::host::effective_uid;
use crate::sandbox::{sandbox, SandboxLaunch};
use crate::seccomp::compile_filter_for;
use crate::{
    runner_contract::{MANAGED_CONNECT_BROKER_EXEC_FD, RUNNER_MOUNT_PATH},
    runner_handshake::RunnerHandshakePipes,
    runner_protocol::{RunnerStatus, ACK_FD, STATUS_FD},
    validate_test_filter, LandlockRequirement, RunLimits, SandboxBackend, SandboxExecutionBackend,
    SandboxIsolationEvidence, SandboxOutcome, SandboxRunRequest, SandboxRunResult,
    SandboxRunnerPin, SpawnGateError, ValidatedExecutionRequirements,
};
use std::io;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::Instant;

mod cgroup;
mod outcome;
mod process;
mod recovery;
mod supervision;

const RUNNER_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
use cgroup::record_event;
use cgroup::Supervisor;
use outcome::{resolve_outcome, StopReason};
use process::{bounded_host, ManagedChild};
use recovery::{
    hold_for_recovery, is_cleanup_uncertain, mark_cleanup_uncertain, try_active_lock,
    ActiveLockError, HostLease, HostLeaseError,
};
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
            crate::SandboxControl::SeccompFilter => {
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

    fn run(&self, request: SandboxRunRequest) -> SandboxRunResult {
        run_with_containment(request, effective_uid() != 0)
    }
}

#[cfg(test)]
fn run_without_containment(request: SandboxRunRequest) -> SandboxRunResult {
    run_with_containment(request, false)
}

fn run_with_containment(request: SandboxRunRequest, contained: bool) -> SandboxRunResult {
    let SandboxRunRequest {
        run_id,
        directories,
        landlock_requirement,
        requirements,
        test_filter,
        limits,
        cancelled,
        mut spawn_gate,
    } = request;
    let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
    evidence.request(crate::SandboxControl::LandlockFilesystemWrites);
    if landlock_requirement == LandlockRequirement::Disabled {
        evidence.unavailable(crate::SandboxControl::LandlockFilesystemWrites);
    }
    let Some(limits) = RunLimits::new(
        limits.wall_millis,
        limits.cpu_budget_usec,
        limits.memory_bytes,
        limits.output_bytes,
        limits.processes,
    )
    .ok() else {
        let mut result = SandboxRunResult::empty(run_id, SandboxOutcome::SandboxSetupFailed, 0);
        result.diagnostic = Some("invalid fixed offline Cargo limits".into());
        return finish_before_launch(result, evidence);
    };
    let output = limits.output_bytes;
    let mut result = SandboxRunResult::empty(run_id, SandboxOutcome::SandboxUnavailable, 0);
    result.sandbox_evidence = Some(evidence.clone());
    if validate_test_filter(test_filter.as_deref()).is_err() {
        result.outcome = SandboxOutcome::InvalidTestFilter;
        result.diagnostic = Some("test_filter is invalid".into());
        return finish_before_launch(result, evidence);
    }
    if !contained {
        return finish_before_launch(result, evidence);
    }
    let runner = match landlock_requirement {
        LandlockRequirement::Disabled => None,
        LandlockRequirement::Optional | LandlockRequirement::Required => {
            match SandboxRunnerPin::resolve_sibling() {
                Ok(runner) => Some(runner),
                Err(error) => {
                    evidence.unavailable(crate::SandboxControl::LandlockFilesystemWrites);
                    result.outcome = SandboxOutcome::SandboxUnavailable;
                    result.diagnostic = Some(format!(
                        "fixed sandbox runner sibling is unavailable: {error}"
                    ));
                    return finish_before_launch(result, evidence);
                }
            }
        }
    };
    let Some(directories) = directories else {
        result.diagnostic = Some("captured sandbox directory descriptors unavailable".into());
        return finish_before_launch(result, evidence);
    };
    if !directories.all_are_directories() {
        result.outcome = SandboxOutcome::SandboxSetupFailed;
        result.diagnostic = Some("captured sandbox descriptor is not a directory".into());
        return finish_before_launch(result, evidence);
    }
    let filter = match compile_filter_for(requirements.syscall()) {
        Ok(filter) => filter,
        Err(error) => {
            result.outcome = SandboxOutcome::SandboxSetupFailed;
            result.diagnostic = Some(format!("fixed syscall filter setup failed: {error}"));
            return finish_before_launch(result, evidence);
        }
    };
    if is_cleanup_uncertain() {
        hold_for_recovery(&mut result, "previous process cleanup is unconfirmed");
        return finish_before_launch(result, evidence);
    }
    let _guard = match try_active_lock() {
        Ok(guard) => guard,
        Err(ActiveLockError::Busy) => {
            result.outcome = SandboxOutcome::Denied;
            return finish_before_launch(result, evidence);
        }
        Err(ActiveLockError::Poisoned) => {
            hold_for_recovery(
                &mut result,
                "process supervisor lock is poisoned; restart to recheck the persisted cleanup receipt",
            );
            return finish_before_launch(result, evidence);
        }
    };
    if cancelled.load(Ordering::SeqCst) {
        result.outcome = SandboxOutcome::Cancelled;
        return finish_before_launch(result, evidence);
    }
    let mut lease = match HostLease::acquire() {
        Ok(lease) => lease,
        Err(HostLeaseError::Unavailable(error)) => {
            result.diagnostic = Some(error.to_string());
            return finish_before_launch(result, evidence);
        }
        Err(HostLeaseError::CleanupUnconfirmed(error)) => {
            hold_for_recovery(&mut result, error.to_string());
            return finish_before_launch(result, evidence);
        }
    };
    let unit = format!("krypper-test-{}.service", result.run_id.simple());
    if lease.record(&format!("{unit}\n")).is_err() {
        return finish_before_launch(result, evidence);
    }
    let mut supervisor = match Supervisor::create(result.run_id, limits, &mut evidence) {
        Ok(s) => s,
        Err(e) => {
            evidence.mark_unknown();
            result.sandbox_evidence = Some(evidence);
            result.diagnostic = Some(e.to_string());
            result.cleanup_confirmed = !is_cleanup_uncertain();
            if result.cleanup_confirmed {
                let _ = lease.clear_receipt();
            } else {
                result.outcome = SandboxOutcome::OutcomeUnknown;
                result.recovery_hold = true;
            }
            return result;
        }
    };
    result.output_limit = output;
    let mut launched = false;
    let started = Instant::now();
    let execution = (|| -> io::Result<()> {
        lease.record(&format!(
            "{}\n{}\n",
            supervisor.unit(),
            supervisor.group().display()
        ))?;
        let mut probe = sandbox(
            &directories,
            &requirements,
            SandboxLaunch {
                group: supervisor.group(),
                cpu_budget_usec: limits.cpu_budget_usec,
                filter: &filter,
                runner: runner.as_ref(),
                handshake: None,
                network_handoff: None,
            },
            &mut evidence,
        )?;
        probe.args(["--", "/usr/bin/true"]);
        confirm_setup(&mut evidence, bounded_host(&mut probe), || {
            supervisor.verify()
        })?;
        if cancelled.load(Ordering::SeqCst) {
            settle_before_launch(&mut result, &mut supervisor, StopReason::Cancelled);
            return Ok(());
        }
        let (mut network_handoff, mut broker_stream) = if requirements.uses_managed_connect() {
            let (runner_stream, broker_stream) = std::os::unix::net::UnixStream::pair()?;
            (Some(runner_stream), Some(broker_stream))
        } else {
            (None, None)
        };
        let mut broker_command = if let Some(policy) = requirements.managed_connect() {
            let Some(runner) = runner.as_ref() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "managed CONNECT requires the pinned runner executable",
                ));
            };
            Some(managed_connect_broker_command(
                runner,
                policy,
                supervisor.group(),
            )?)
        } else {
            None
        };
        let broker_state = std::sync::Arc::new(std::sync::Mutex::new(None::<std::process::Child>));
        let broker_state_for_spawn = std::sync::Arc::clone(&broker_state);
        let mut handshake = runner
            .as_ref()
            .map(|_| RunnerHandshakePipes::new())
            .transpose()?;
        let mut command = sandbox(
            &directories,
            &requirements,
            SandboxLaunch {
                group: supervisor.group(),
                cpu_budget_usec: limits.cpu_budget_usec,
                filter: &filter,
                runner: runner.as_ref(),
                handshake: handshake.as_ref(),
                network_handoff: network_handoff.as_ref(),
            },
            &mut evidence,
        )?;
        if runner.is_some() {
            command.args(landlock_runner_command_args(
                landlock_requirement,
                &requirements,
                test_filter.as_deref(),
            )?);
        } else {
            command.args(cargo_command_args(&requirements, test_filter.as_deref()));
            // The direct command begins payload execution at spawn; sample first.
            supervisor.capture_memory_event_baseline();
        }
        result.outcome = SandboxOutcome::SpawnFailed;
        let Some(gate) = spawn_gate.take() else {
            result.outcome = SandboxOutcome::Denied;
            result.diagnostic = Some("product spawn authorization gate is missing".into());
            return Ok(());
        };
        let child = match gate(
            command,
            Box::new(move |mut command: Command| {
                let mut broker_child = if let Some(mut broker_command) = broker_command.take() {
                    let stream = broker_stream.take().ok_or_else(|| {
                        io::Error::other("managed broker channel was already consumed")
                    })?;
                    use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
                    let stream_fd = stream.into_raw_fd();
                    // SAFETY: `into_raw_fd` transfers the sole ownership of this live
                    // UnixStream descriptor to the new OwnedFd.
                    let stream_fd = unsafe { OwnedFd::from_raw_fd(stream_fd) };
                    broker_command.stdin(Stdio::from(stream_fd));
                    Some(broker_command.spawn()?)
                } else {
                    None
                };
                match command.spawn() {
                    Ok(child) => {
                        let mut slot = broker_state_for_spawn
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *slot = broker_child.take();
                        Ok(child)
                    }
                    Err(error) => {
                        if let Some(mut broker) = broker_child {
                            let _ = broker.kill();
                            let _ = broker.wait();
                        }
                        Err(error)
                    }
                }
            }),
        ) {
            Ok(child) => child,
            Err(SpawnGateError::Denied) => {
                result.outcome = SandboxOutcome::Denied;
                return Ok(());
            }
            Err(SpawnGateError::Spawn(error)) => return Err(error),
        };
        drop(network_handoff.take());
        let mut broker_child = broker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .map(ManagedChild::new);
        let mut child = ManagedChild::new(child);
        launched = true;
        if let Some(handshake) = handshake.as_mut() {
            handshake.close_child_ends();
            let status = handshake.receive_status(&cancelled, RUNNER_HANDSHAKE_TIMEOUT);
            match status {
                Ok(RunnerStatus::Applied { .. }) if !requirements.uses_managed_connect() => {
                    evidence.landlock_applied();
                    // The isolated runner checks network state before reporting Landlock success.
                    evidence.loopback_applied();
                }
                Ok(RunnerStatus::ManagedConnectApplied { .. })
                    if requirements.uses_managed_connect() =>
                {
                    evidence.landlock_applied();
                    evidence.managed_connect_applied();
                }
                Ok(RunnerStatus::Unavailable { abi }) => {
                    evidence.landlock_unavailable();
                    if requirements.uses_managed_connect() {
                        evidence.managed_connect_unavailable();
                    }
                    if landlock_requirement == LandlockRequirement::Required {
                        result.outcome = SandboxOutcome::SandboxUnavailable;
                        result.diagnostic = Some(format!(
                            "required Landlock filesystem-write control is unavailable (ABI {abi:?})"
                        ));
                        stop_after_runner_handshake_failure(
                            &mut child,
                            broker_child.as_mut(),
                            &mut supervisor,
                            &mut result,
                        )?;
                        return Ok(());
                    }
                }
                Ok(RunnerStatus::Failed { errno }) => {
                    evidence.runner_failed();
                    result.outcome = SandboxOutcome::SandboxSetupFailed;
                    result.diagnostic = Some(format!(
                        "sandbox runner setup failed before payload execution (errno {errno})"
                    ));
                    stop_after_runner_handshake_failure(
                        &mut child,
                        broker_child.as_mut(),
                        &mut supervisor,
                        &mut result,
                    )?;
                    return Ok(());
                }
                Ok(_) => {
                    evidence.runner_failed();
                    result.outcome = SandboxOutcome::SandboxSetupFailed;
                    result.diagnostic = Some(
                        "fixed runner reported a status incompatible with the requested profile"
                            .into(),
                    );
                    stop_after_runner_handshake_failure(
                        &mut child,
                        broker_child.as_mut(),
                        &mut supervisor,
                        &mut result,
                    )?;
                    return Ok(());
                }
                Err(error) => {
                    if cancelled.load(Ordering::SeqCst) {
                        result.outcome = SandboxOutcome::Cancelled;
                    } else {
                        evidence.runner_failed();
                        result.outcome = SandboxOutcome::SandboxSetupFailed;
                    }
                    result.diagnostic = Some(format!("fixed runner handshake failed: {error}"));
                    stop_after_runner_handshake_failure(
                        &mut child,
                        broker_child.as_mut(),
                        &mut supervisor,
                        &mut result,
                    )?;
                    return Ok(());
                }
            }
            // The fixed runner cannot start the payload until the parent acknowledges this
            // verified status frame, so this is the payload's memory-event baseline.
            supervisor.capture_memory_event_baseline();
            if let Err(error) = handshake.acknowledge() {
                result.outcome = SandboxOutcome::SandboxSetupFailed;
                result.diagnostic = Some(format!("fixed runner acknowledgement failed: {error}"));
                stop_after_runner_handshake_failure(
                    &mut child,
                    broker_child.as_mut(),
                    &mut supervisor,
                    &mut result,
                )?;
                return Ok(());
            }
        }
        let (out, err) = {
            let child = child.child_mut()?;
            let out = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing stdout"))?;
            let err = child
                .stderr
                .take()
                .ok_or_else(|| io::Error::other("missing stderr"))?;
            (out, err)
        };
        let managed_connect_broker_failed = supervision::supervise(
            supervision::PayloadInputs {
                child: &mut child,
                supervisor: &mut supervisor,
                limits,
                output_limit: output,
                cancelled: &cancelled,
                started,
                test_evidence_available: requirements.profile_id() == "offline_cargo_test",
                broker_child: broker_child.as_mut(),
            },
            out,
            err,
        )?
        .apply_to(&mut result);
        if managed_connect_broker_failed {
            evidence.managed_connect_failed();
        }
        Ok(())
    })();
    if let Err(e) = execution {
        result.diagnostic = Some(e.to_string());
        if launched {
            result.outcome = SandboxOutcome::OutcomeUnknown;
        } else if result.outcome == SandboxOutcome::SandboxUnavailable {
            result.outcome = SandboxOutcome::SandboxSetupFailed;
        }
    }
    evidence.mark_unknown();
    result.sandbox_evidence = Some(evidence);
    result.cleanup_confirmed &= supervisor.clean();
    result.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    if !result.cleanup_confirmed {
        mark_cleanup_uncertain();
        result.outcome = SandboxOutcome::OutcomeUnknown;
        result.recovery_hold = true;
    }
    if result.cleanup_confirmed {
        let _ = lease.clear_receipt();
    }
    result
}

fn finish_before_launch(
    mut result: SandboxRunResult,
    mut evidence: SandboxIsolationEvidence,
) -> SandboxRunResult {
    evidence.mark_unknown();
    result.sandbox_evidence = Some(evidence);
    result
}

fn managed_connect_broker_command(
    runner: &SandboxRunnerPin,
    policy: &crate::ManagedConnectPolicy,
    group: &std::path::Path,
) -> io::Result<Command> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let executable = runner.executable().try_clone()?;
    let executable_source_fd = executable.as_raw_fd();
    let cgroup_attach = std::fs::OpenOptions::new()
        .write(true)
        .open(group.join("cgroup.procs"))?;
    // SAFETY: getpid has no pointer arguments or preconditions.
    let expected_parent_pid = unsafe { libc::getpid() };
    let executable_path = format!("/proc/self/fd/{MANAGED_CONNECT_BROKER_EXEC_FD}");
    let port = policy.port().to_string();
    let mut command = Command::new(executable_path);
    command
        .args([
            "--krypper-managed-connect-broker-v1",
            "--hostname",
            policy.hostname(),
            "--port",
            &port,
        ])
        .env_clear()
        .env("LANG", "C")
        // Bound common libc DNS retries. The supervisor's wall limit remains authoritative.
        .env("RES_OPTIONS", "attempts:1 timeout:2")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: only async-signal-safe libc calls operate on stack data and descriptors pinned
    // before spawn. No allocation, locking, formatting, or Rust synchronization occurs here.
    unsafe {
        command.pre_exec(move || {
            // Keep the pinned executable descriptor owned until this closure runs. The
            // `/proc/self/fd` exec path is only valid while this source FD remains open.
            if executable.as_raw_fd() != executable_source_fd {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "managed broker executable descriptor changed before spawn",
                ));
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != expected_parent_pid {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "managed network broker parent exited during spawn",
                ));
            }

            let pid = libc::getpid();
            let mut digits = [0u8; 20];
            let mut value = pid as u32;
            let mut start = digits.len();
            loop {
                start -= 1;
                digits[start] = b'0' + (value % 10) as u8;
                value /= 10;
                if value == 0 {
                    break;
                }
            }
            let length = digits.len() - start;
            if libc::write(
                cgroup_attach.as_raw_fd(),
                digits[start..].as_ptr().cast(),
                length,
            ) != length as isize
            {
                return Err(io::Error::last_os_error());
            }
            if libc::dup2(executable_source_fd, MANAGED_CONNECT_BROKER_EXEC_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(MANAGED_CONNECT_BROKER_EXEC_FD, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            // Retain only stdin/stdout/stderr and the pinned executable across exec.
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                (MANAGED_CONNECT_BROKER_EXEC_FD - 1) as u32,
                0u32,
            ) != 0
                || libc::syscall(
                    libc::SYS_close_range,
                    (MANAGED_CONNECT_BROKER_EXEC_FD + 1) as u32,
                    u32::MAX,
                    0u32,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(command)
}

fn stop_after_runner_handshake_failure(
    child: &mut ManagedChild,
    broker: Option<&mut ManagedChild>,
    supervisor: &mut Supervisor,
    result: &mut SandboxRunResult,
) -> io::Result<()> {
    let cgroup_clean = supervisor.clean();
    let child_reaped = process::reap(child.child_mut()?);
    let broker_reaped = match broker {
        Some(broker) => process::reap(broker.child_mut()?),
        None => true,
    };
    result.cleanup_confirmed = cgroup_clean && child_reaped && broker_reaped;
    Ok(())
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

fn landlock_runner_command_args(
    requirement: LandlockRequirement,
    requirements: &ValidatedExecutionRequirements,
    test_filter: Option<&str>,
) -> io::Result<Vec<std::ffi::OsString>> {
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
    if crate::runner_contract::is_read_only_exec_profile_id(requirements.profile_id()) {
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
            super::run_with_containment(request, true)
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
