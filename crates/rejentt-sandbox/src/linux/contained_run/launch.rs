//! Bubblewrap setup, authorized spawn, runner handshake, and payload supervision.

use super::super::cgroup::Supervisor;
use super::super::outcome::StopReason;
use super::super::process::{self, bounded_host, ManagedChild};
use super::super::RUNNER_HANDSHAKE_TIMEOUT;
use super::super::{
    cargo_command_args, confirm_setup, landlock_runner_command_args, settle_before_launch,
    supervision,
};
use super::{ActiveRun, PreparedRun};
use crate::sandbox::{sandbox, SandboxLaunch};
use crate::{
    runner_contract::MANAGED_CONNECT_BROKER_EXEC_FD, runner_handshake::RunnerHandshakePipes,
    runner_protocol::RunnerStatus, LandlockRequirement, ProcessOutputObserver, SandboxOutcome,
    SandboxRunResult, SandboxRunnerPin, SpawnGateError,
};
use std::io;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

pub(super) fn execute_payload(
    active: &mut ActiveRun,
    observer: &mut dyn ProcessOutputObserver,
) -> io::Result<()> {
    if !verify_sandbox_setup(active)? {
        return Ok(());
    }

    let plan = build_spawn_plan(active)?;
    let Some(mut payload) = spawn_authorized_payload(active, plan)? else {
        return Ok(());
    };
    if !confirm_runner_status(active, &mut payload)? {
        return Ok(());
    }
    supervise_payload(active, payload, observer)
}

struct SpawnPlan {
    command: Command,
    broker_command: Option<Command>,
    broker_stream: Option<std::os::unix::net::UnixStream>,
    network_handoff: Option<std::os::unix::net::UnixStream>,
    handshake: Option<RunnerHandshakePipes>,
}

struct SpawnedPayload {
    child: ManagedChild,
    broker_child: Option<ManagedChild>,
    handshake: Option<RunnerHandshakePipes>,
}

fn verify_sandbox_setup(active: &mut ActiveRun) -> io::Result<bool> {
    let PreparedRun {
        evidence,
        directories,
        requirements,
        limits,
        runner,
        filter,
        cancelled,
        result,
        ..
    } = &mut active.prepared;
    active.lease.record(&format!(
        "{}\n{}\n",
        active.supervisor.unit(),
        active.supervisor.group().display()
    ))?;
    let mut probe = sandbox(
        directories,
        requirements,
        SandboxLaunch {
            group: active.supervisor.group(),
            cpu_budget_usec: limits.cpu_budget_usec,
            filter,
            runner: runner.as_ref(),
            handshake: None,
            network_handoff: None,
        },
        evidence,
    )?;
    probe.args(["--", "/usr/bin/true"]);
    confirm_setup(evidence, bounded_host(&mut probe), || {
        active.supervisor.verify()
    })?;
    if cancelled.load(Ordering::SeqCst) {
        settle_before_launch(result, &mut active.supervisor, StopReason::Cancelled);
        return Ok(false);
    }
    Ok(true)
}

fn build_spawn_plan(active: &mut ActiveRun) -> io::Result<SpawnPlan> {
    let PreparedRun {
        evidence,
        directories,
        landlock_requirement,
        requirements,
        test_filter,
        limits,
        runner,
        filter,
        result,
        ..
    } = &mut active.prepared;
    let (network_handoff, broker_stream) = if requirements.uses_managed_connect() {
        let (runner_stream, broker_stream) = std::os::unix::net::UnixStream::pair()?;
        (Some(runner_stream), Some(broker_stream))
    } else {
        (None, None)
    };
    let broker_command = if let Some(policy) = requirements.managed_connect() {
        let Some(runner) = runner.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "managed CONNECT requires the pinned runner executable",
            ));
        };
        Some(managed_connect_broker_command(
            runner,
            policy,
            active.supervisor.group(),
        )?)
    } else {
        None
    };
    let handshake = runner
        .as_ref()
        .map(|_| RunnerHandshakePipes::new())
        .transpose()?;
    let mut command = sandbox(
        directories,
        requirements,
        SandboxLaunch {
            group: active.supervisor.group(),
            cpu_budget_usec: limits.cpu_budget_usec,
            filter,
            runner: runner.as_ref(),
            handshake: handshake.as_ref(),
            network_handoff: network_handoff.as_ref(),
        },
        evidence,
    )?;
    if runner.is_some() {
        command.args(landlock_runner_command_args(
            *landlock_requirement,
            requirements,
            test_filter.as_deref(),
        )?);
    } else {
        command.args(cargo_command_args(requirements, test_filter.as_deref()));
        // The direct command begins payload execution at spawn; sample first.
        active.supervisor.capture_memory_event_baseline();
    }
    result.outcome = SandboxOutcome::SpawnFailed;
    Ok(SpawnPlan {
        command,
        broker_command,
        broker_stream,
        network_handoff,
        handshake,
    })
}

fn spawn_authorized_payload(
    active: &mut ActiveRun,
    plan: SpawnPlan,
) -> io::Result<Option<SpawnedPayload>> {
    let SpawnPlan {
        command,
        mut broker_command,
        mut broker_stream,
        mut network_handoff,
        handshake,
    } = plan;
    let result = &mut active.prepared.result;
    let Some(gate) = active.prepared.spawn_gate.take() else {
        result.outcome = SandboxOutcome::Denied;
        result.diagnostic = Some("product spawn authorization gate is missing".into());
        return Ok(None);
    };
    let broker_state = std::sync::Arc::new(std::sync::Mutex::new(None::<std::process::Child>));
    let broker_state_for_spawn = std::sync::Arc::clone(&broker_state);
    let child = match gate(
        command,
        Box::new(move |mut command: Command| {
            let mut broker_child = if let Some(mut broker_command) = broker_command.take() {
                let stream = broker_stream.take().ok_or_else(|| {
                    io::Error::other("managed broker channel was already consumed")
                })?;
                use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
                let stream_fd = stream.into_raw_fd();
                // SAFETY: ownership of this live UnixStream descriptor transfers to OwnedFd.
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
            return Ok(None);
        }
        Err(SpawnGateError::Spawn(error)) => return Err(error),
    };
    drop(network_handoff.take());
    let broker_child = broker_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
        .map(ManagedChild::new);
    active.launched = true;
    Ok(Some(SpawnedPayload {
        child: ManagedChild::new(child),
        broker_child,
        handshake,
    }))
}

fn confirm_runner_status(active: &mut ActiveRun, payload: &mut SpawnedPayload) -> io::Result<bool> {
    let PreparedRun {
        result,
        evidence,
        landlock_requirement,
        requirements,
        cancelled,
        ..
    } = &mut active.prepared;
    let Some(handshake) = payload.handshake.as_mut() else {
        return Ok(true);
    };
    handshake.close_child_ends();
    let status = handshake.receive_status(cancelled, RUNNER_HANDSHAKE_TIMEOUT);
    let bounded_copy = requirements.workspace() == crate::WorkspaceRequirement::BoundedCopyV1;
    match status {
        Ok(RunnerStatus::Applied { .. })
            if !bounded_copy && !requirements.uses_managed_connect() =>
        {
            evidence.landlock_applied();
            // The isolated runner checks network state before reporting Landlock success.
            evidence.loopback_applied();
        }
        Ok(RunnerStatus::BoundedWorkspaceApplied { .. }) if bounded_copy => {
            evidence.landlock_applied();
            evidence.bounded_workspace_applied();
        }
        Ok(RunnerStatus::ManagedConnectApplied { .. }) if requirements.uses_managed_connect() => {
            evidence.landlock_applied();
            evidence.managed_connect_applied();
        }
        Ok(RunnerStatus::Unavailable { abi }) => {
            evidence.landlock_unavailable();
            if requirements.uses_managed_connect() {
                evidence.managed_connect_unavailable();
            }
            if *landlock_requirement == LandlockRequirement::Required {
                result.outcome = SandboxOutcome::SandboxUnavailable;
                result.diagnostic = Some(format!(
                    "required Landlock filesystem-write control is unavailable (ABI {abi:?})"
                ));
                stop_after_runner_handshake_failure(
                    &mut payload.child,
                    payload.broker_child.as_mut(),
                    &mut active.supervisor,
                    result,
                )?;
                return Ok(false);
            }
        }
        Ok(RunnerStatus::Failed { errno }) => {
            evidence.runner_failed();
            result.outcome = SandboxOutcome::SandboxSetupFailed;
            result.diagnostic = Some(format!(
                "sandbox runner setup failed before payload execution (errno {errno})"
            ));
            stop_after_runner_handshake_failure(
                &mut payload.child,
                payload.broker_child.as_mut(),
                &mut active.supervisor,
                result,
            )?;
            return Ok(false);
        }
        Ok(_) => {
            evidence.runner_failed();
            result.outcome = SandboxOutcome::SandboxSetupFailed;
            result.diagnostic = Some(
                "fixed runner reported a status incompatible with the requested profile".into(),
            );
            stop_after_runner_handshake_failure(
                &mut payload.child,
                payload.broker_child.as_mut(),
                &mut active.supervisor,
                result,
            )?;
            return Ok(false);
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
                &mut payload.child,
                payload.broker_child.as_mut(),
                &mut active.supervisor,
                result,
            )?;
            return Ok(false);
        }
    }

    // The fixed runner cannot start the payload until the parent acknowledges this verified
    // status frame, so this is the payload's memory-event baseline.
    active.supervisor.capture_memory_event_baseline();
    if let Err(error) = handshake.acknowledge() {
        result.outcome = SandboxOutcome::SandboxSetupFailed;
        result.diagnostic = Some(format!("fixed runner acknowledgement failed: {error}"));
        stop_after_runner_handshake_failure(
            &mut payload.child,
            payload.broker_child.as_mut(),
            &mut active.supervisor,
            result,
        )?;
        return Ok(false);
    }
    Ok(true)
}

fn supervise_payload(
    active: &mut ActiveRun,
    mut payload: SpawnedPayload,
    observer: &mut dyn ProcessOutputObserver,
) -> io::Result<()> {
    let PreparedRun {
        result,
        evidence,
        requirements,
        limits,
        cancelled,
        ..
    } = &mut active.prepared;
    let (out, err) = {
        let child = payload.child.child_mut()?;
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
    let run_id = result.run_id;
    let managed_connect_broker_failed = supervision::supervise(
        supervision::PayloadInputs {
            child: &mut payload.child,
            supervisor: &mut active.supervisor,
            limits: *limits,
            output_limit: limits.output_bytes,
            cancelled,
            started: active.started,
            test_evidence_available: requirements.profile_id() == "offline_cargo_test",
            broker_child: payload.broker_child.as_mut(),
            run_id,
            output_observer: Some(observer),
        },
        out,
        err,
    )?
    .apply_to(result);
    if managed_connect_broker_failed {
        evidence.managed_connect_failed();
    }
    Ok(())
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
            "--rejentt-managed-connect-broker-v1",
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
