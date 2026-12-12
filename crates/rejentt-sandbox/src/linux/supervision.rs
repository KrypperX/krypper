//! Linux payload child supervision and bounded output collection.

use super::cgroup::{cpu_usage_usec, record_cgroup_limit_events, record_event, Supervisor};
use super::outcome::{resolve_outcome, StopReason};
use super::process::{nonblocking, reap, ManagedChild, PostExitDrain};
use crate::{
    CgroupMemoryEventEvidence, ProcessOutputDelivery, ProcessOutputObserver, ProcessOutputStream,
    RunLimits, SandboxOutcome, SandboxResource, SandboxRunResult, MAX_PROCESS_OUTPUT_CHUNK_BYTES,
};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const POST_EXIT_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct PayloadResult {
    outcome: SandboxOutcome,
    cleanup_confirmed: bool,
    truncated: bool,
    output_bytes: usize,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    resource_events: Vec<SandboxResource>,
    memory_event_evidence: CgroupMemoryEventEvidence,
    diagnostic: Option<String>,
    test_evidence_available: bool,
    managed_connect_broker_failed: bool,
}

pub(super) struct PayloadInputs<'a> {
    pub(super) child: &'a mut ManagedChild,
    pub(super) supervisor: &'a mut Supervisor,
    pub(super) limits: RunLimits,
    pub(super) output_limit: usize,
    pub(super) cancelled: &'a AtomicBool,
    pub(super) started: Instant,
    pub(super) test_evidence_available: bool,
    pub(super) broker_child: Option<&'a mut ManagedChild>,
    pub(super) run_id: uuid::Uuid,
    pub(super) output_observer: Option<&'a mut dyn ProcessOutputObserver>,
}

impl PayloadResult {
    pub(super) fn apply_to(self, result: &mut SandboxRunResult) -> bool {
        let managed_connect_broker_failed = self.managed_connect_broker_failed;
        result.outcome = self.outcome;
        result.cleanup_confirmed = self.cleanup_confirmed;
        result.truncated = self.truncated;
        result.output_bytes = self.output_bytes;
        result.stdout = self.stdout;
        result.stderr = self.stderr;
        result.test_evidence_available = self.test_evidence_available;
        result.resource_events = self.resource_events;
        result.memory_event_evidence = Some(self.memory_event_evidence);
        if self.diagnostic.is_some() {
            result.diagnostic = self.diagnostic;
        }
        managed_connect_broker_failed
    }
}

pub(super) fn supervise(
    inputs: PayloadInputs<'_>,
    mut out: impl Read + AsRawFd,
    mut err: impl Read + AsRawFd,
) -> io::Result<PayloadResult> {
    let PayloadInputs {
        child,
        supervisor,
        limits,
        output_limit,
        cancelled,
        started,
        test_evidence_available,
        mut broker_child,
        run_id,
        output_observer,
    } = inputs;
    nonblocking(&out)?;
    nonblocking(&err)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut out_eof = false;
    let mut err_eof = false;
    let mut events = Vec::new();
    let mut cgroup_events_recorded = false;
    let mut memory_oom_activity_observed = false;
    let mut memory_oom_kill_observed = false;
    let mut memory_event_evidence = None;
    let mut output_drain_confirmed = true;
    let mut truncated = false;
    let mut diagnostic: Option<String> = None;
    let mut managed_connect_broker_failed = false;
    let mut output_observer_stopped = false;
    let mut output_observer_panicked = false;
    let mut output_delivery = ProcessOutputDelivery::new(run_id, output_observer);
    let wall = Duration::from_millis(limits.wall_millis);
    let cpu_budget = limits.cpu_budget_usec;

    let stop = loop {
        let remaining = output_limit.saturating_sub(stdout.len() + stderr.len());
        match drain_observed(
            &mut out,
            &mut stdout,
            remaining,
            ProcessOutputStream::Stdout,
            &mut output_delivery,
        )? {
            DrainOutcome::Eof => out_eof = true,
            DrainOutcome::Progress => {}
            DrainOutcome::ObserverStopped => {
                output_observer_stopped = true;
            }
            DrainOutcome::ObserverPanicked => {
                output_observer_panicked = true;
                break StopReason::Unknown;
            }
        }
        if output_observer_stopped {
            break StopReason::Cancelled;
        }
        let remaining = output_limit.saturating_sub(stdout.len() + stderr.len());
        match drain_observed(
            &mut err,
            &mut stderr,
            remaining,
            ProcessOutputStream::Stderr,
            &mut output_delivery,
        )? {
            DrainOutcome::Eof => err_eof = true,
            DrainOutcome::Progress => {}
            DrainOutcome::ObserverStopped => {
                output_observer_stopped = true;
            }
            DrainOutcome::ObserverPanicked => {
                output_observer_panicked = true;
                break StopReason::Unknown;
            }
        }
        if output_observer_stopped {
            break StopReason::Cancelled;
        }
        if stdout.len() + stderr.len() >= output_limit {
            truncated = true;
            break StopReason::OutputLimit;
        }
        if cancelled.load(Ordering::SeqCst) {
            break StopReason::Cancelled;
        }
        if let Some(exit) = child.child_mut()?.try_wait()? {
            let cpu_budget_exceeded = cpu_usage_usec(supervisor.group())? >= cpu_budget;
            record_cgroup_limit_events(supervisor.group(), &mut events);
            let observed = supervisor.memory_event_evidence();
            memory_oom_activity_observed = memory_oom_activity(&observed);
            memory_oom_kill_observed = memory_oom_kill(&observed);
            memory_event_evidence = Some(observed);
            cgroup_events_recorded = true;
            let _ = supervisor.clean();
            let (post_exit_drain, observer_stopped) = if out_eof && err_eof {
                (PostExitDrain::Complete, false)
            } else {
                drain_after_child_exit_observed(
                    &mut out,
                    &mut err,
                    &mut stdout,
                    &mut stderr,
                    PostExitDrainLimits {
                        output_limit,
                        timeout: POST_EXIT_PIPE_DRAIN_TIMEOUT,
                    },
                    || cancelled.load(Ordering::SeqCst),
                    &mut output_delivery,
                )?
            };
            if observer_stopped {
                output_observer_stopped = true;
            }
            break match post_exit_drain {
                PostExitDrain::Complete => {
                    if cpu_budget_exceeded {
                        StopReason::CpuBudget
                    } else if started.elapsed() >= wall {
                        StopReason::WallTimeout
                    } else if let Some(code) = exit.code() {
                        StopReason::Exited(code)
                    } else {
                        StopReason::Signaled(exit.signal().unwrap_or(0))
                    }
                }
                PostExitDrain::OutputLimit => {
                    truncated = true;
                    StopReason::OutputLimit
                }
                PostExitDrain::Cancelled => StopReason::Cancelled,
                PostExitDrain::ObserverPanicked => {
                    output_observer_panicked = true;
                    StopReason::Unknown
                }
                PostExitDrain::DeadlineExpired => {
                    truncated = true;
                    output_drain_confirmed = false;
                    diagnostic =
                        Some("output pipes remained open after bounded cgroup cleanup".into());
                    StopReason::Unknown
                }
            };
        }
        if let Some(broker) = broker_child.as_deref_mut() {
            if broker.child_mut()?.try_wait()?.is_some() {
                managed_connect_broker_failed = true;
                diagnostic = Some(
                    "managed network broker exited while the sandbox payload was running".into(),
                );
                break StopReason::BrokerFailed;
            }
        }
        if started.elapsed() >= wall {
            break StopReason::WallTimeout;
        }
        if cpu_usage_usec(supervisor.group())? >= cpu_budget {
            break StopReason::CpuBudget;
        }
        thread::sleep(Duration::from_millis(5));
    };

    if !cgroup_events_recorded {
        record_cgroup_limit_events(supervisor.group(), &mut events);
        let observed = supervisor.memory_event_evidence();
        memory_oom_activity_observed = memory_oom_activity(&observed);
        memory_oom_kill_observed = memory_oom_kill(&observed);
        memory_event_evidence = Some(observed);
    }
    if matches!(stop, StopReason::Signaled(libc::SIGXCPU)) {
        record_event(&mut events, SandboxResource::Cpu);
    }
    if matches!(stop, StopReason::Signaled(libc::SIGXFSZ)) {
        record_event(&mut events, SandboxResource::FileSize);
    }

    if memory_oom_activity_observed {
        const OOM_DIAGNOSTIC: &str =
            "cgroup memory OOM activity was observed, but the kernel counters cannot attribute it to the sandbox memory limit";
        if let Some(diagnostic) = &mut diagnostic {
            diagnostic.push_str("; ");
            diagnostic.push_str(OOM_DIAGNOSTIC);
        } else {
            diagnostic = Some(OOM_DIAGNOSTIC.into());
        }
    }
    if output_observer_stopped {
        if let Some(diagnostic) = &mut diagnostic {
            diagnostic.push_str("; process output observer stopped; process cancelled");
        } else {
            diagnostic = Some("process output observer stopped; process cancelled".into());
        }
    }
    if output_observer_panicked {
        if let Some(diagnostic) = &mut diagnostic {
            diagnostic.push_str("; process output observer panicked");
        } else {
            diagnostic = Some("process output observer panicked".into());
        }
    }
    let oom_obscures_stop = matches!(
        stop,
        StopReason::Exited(_) | StopReason::Signaled(libc::SIGKILL) | StopReason::Unknown
    );
    let memory_obscures_stop = memory_oom_kill_observed && oom_obscures_stop;
    let outcome_stop = if memory_obscures_stop && events.is_empty() && oom_obscures_stop {
        StopReason::Unknown
    } else {
        stop
    };

    let mut cleanup_confirmed = supervisor.clean() && output_drain_confirmed;
    if !reap(child.child_mut()?) {
        cleanup_confirmed = false;
    }
    if let Some(broker) = broker_child {
        if !reap(broker.child_mut()?) {
            cleanup_confirmed = false;
        }
    }
    let outcome = resolve_outcome(outcome_stop, &events, cleanup_confirmed);
    Ok(PayloadResult {
        outcome,
        cleanup_confirmed,
        truncated,
        output_bytes: stdout.len().saturating_add(stderr.len()),
        stdout,
        stderr,
        resource_events: events,
        memory_event_evidence: memory_event_evidence
            .unwrap_or_else(CgroupMemoryEventEvidence::unavailable),
        diagnostic,
        test_evidence_available,
        managed_connect_broker_failed,
    })
}

enum DrainOutcome {
    Eof,
    Progress,
    ObserverStopped,
    ObserverPanicked,
}

struct PostExitDrainLimits {
    output_limit: usize,
    timeout: Duration,
}

fn drain_observed(
    pipe: &mut impl Read,
    retained: &mut Vec<u8>,
    remaining: usize,
    stream: ProcessOutputStream,
    output_delivery: &mut ProcessOutputDelivery<'_>,
) -> io::Result<DrainOutcome> {
    let mut buffer = [0_u8; MAX_PROCESS_OUTPUT_CHUNK_BYTES];
    let count = remaining.min(buffer.len());
    if count == 0 {
        return Ok(DrainOutcome::Progress);
    }
    match pipe.read(&mut buffer[..count]) {
        Ok(0) => Ok(DrainOutcome::Eof),
        Ok(count) => {
            retained.extend_from_slice(&buffer[..count]);
            match output_delivery.deliver(stream, &buffer[..count]) {
                Ok(result) if result.is_break() => return Ok(DrainOutcome::ObserverStopped),
                Ok(_) => {}
                Err(_) if output_delivery.observer_panicked() => {
                    return Ok(DrainOutcome::ObserverPanicked);
                }
                Err(error) => return Err(error),
            }
            Ok(DrainOutcome::Progress)
        }
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(DrainOutcome::Progress),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(DrainOutcome::Progress),
        Err(error) => Err(error),
    }
}

fn drain_after_child_exit_observed(
    stdout_pipe: &mut impl Read,
    stderr_pipe: &mut impl Read,
    stdout: &mut Vec<u8>,
    stderr: &mut Vec<u8>,
    limits: PostExitDrainLimits,
    mut cancelled: impl FnMut() -> bool,
    output_delivery: &mut ProcessOutputDelivery<'_>,
) -> io::Result<(PostExitDrain, bool)> {
    let PostExitDrainLimits {
        output_limit,
        timeout,
    } = limits;
    let started = Instant::now();
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    loop {
        let remaining = output_limit.saturating_sub(stdout.len() + stderr.len());
        match drain_observed(
            stdout_pipe,
            stdout,
            remaining,
            ProcessOutputStream::Stdout,
            output_delivery,
        )? {
            DrainOutcome::Eof => stdout_eof = true,
            DrainOutcome::Progress => {}
            DrainOutcome::ObserverStopped => {
                return Ok((PostExitDrain::Cancelled, true));
            }
            DrainOutcome::ObserverPanicked => {
                return Ok((PostExitDrain::ObserverPanicked, false));
            }
        }
        let remaining = output_limit.saturating_sub(stdout.len() + stderr.len());
        match drain_observed(
            stderr_pipe,
            stderr,
            remaining,
            ProcessOutputStream::Stderr,
            output_delivery,
        )? {
            DrainOutcome::Eof => stderr_eof = true,
            DrainOutcome::Progress => {}
            DrainOutcome::ObserverStopped => {
                return Ok((PostExitDrain::Cancelled, true));
            }
            DrainOutcome::ObserverPanicked => {
                return Ok((PostExitDrain::ObserverPanicked, false));
            }
        }
        if stdout.len() + stderr.len() >= output_limit {
            return Ok((PostExitDrain::OutputLimit, false));
        }
        if cancelled() {
            return Ok((PostExitDrain::Cancelled, false));
        }
        if stdout_eof && stderr_eof {
            return Ok((PostExitDrain::Complete, false));
        }
        if started.elapsed() >= timeout {
            return Ok((PostExitDrain::DeadlineExpired, false));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn memory_oom_activity(evidence: &CgroupMemoryEventEvidence) -> bool {
    evidence.oom_delta.is_some_and(|count| count > 0) || memory_oom_kill(evidence)
}

fn memory_oom_kill(evidence: &CgroupMemoryEventEvidence) -> bool {
    evidence.oom_kill_delta.is_some_and(|count| count > 0)
        || evidence.oom_group_kill_delta.is_some_and(|count| count > 0)
}

#[cfg(test)]
mod tests {
    use super::{supervise, PayloadInputs};
    use crate::linux::cgroup::Supervisor;
    use crate::linux::process::ManagedChild;
    use crate::{
        ProcessOutputObserver, ProcessOutputStream, RunLimits, SandboxOutcome, SandboxResource,
        SandboxRunResult, MAX_PROCESS_OUTPUT_CHUNK_BYTES,
    };
    use std::fs;
    use std::ops::ControlFlow;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    use uuid::Uuid;

    fn run_shell(
        script: &str,
        output_limit: usize,
        cancelled: bool,
        with_process_limit_event: bool,
        memory_events: Option<&str>,
        with_cpu_budget_exceeded: bool,
    ) -> SandboxRunResult {
        let group = std::env::temp_dir().join(format!("rejentt-supervision-{}", Uuid::new_v4()));
        fs::create_dir(&group).unwrap();
        let limits = RunLimits::offline_cargo_test();
        fs::write(
            group.join("cpu.stat"),
            format!(
                "usage_usec {}\n",
                if with_cpu_budget_exceeded {
                    limits.cpu_budget_usec
                } else {
                    0
                }
            ),
        )
        .unwrap();
        if let Some(memory_events) = memory_events {
            fs::write(group.join("memory.events"), memory_events).unwrap();
        }
        fs::write(
            group.join("pids.events"),
            if with_process_limit_event {
                "max 1\n"
            } else {
                "max 0\n"
            },
        )
        .unwrap();

        let mut supervisor = Supervisor::test_fixture(group.clone(), limits);
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = super::super::process::ManagedChild::new(command.spawn().unwrap());
        let (out, err) = {
            let child = child.child_mut().unwrap();
            (child.stdout.take().unwrap(), child.stderr.take().unwrap())
        };
        let cancelled = AtomicBool::new(cancelled);
        let payload = supervise(
            PayloadInputs {
                child: &mut child,
                supervisor: &mut supervisor,
                limits,
                output_limit,
                cancelled: &cancelled,
                started: Instant::now(),
                test_evidence_available: true,
                broker_child: None,
                run_id: Uuid::new_v4(),
                output_observer: None,
            },
            out,
            err,
        )
        .unwrap();
        let mut result = SandboxRunResult::empty(
            Uuid::new_v4(),
            SandboxOutcome::SandboxUnavailable,
            output_limit,
        );
        payload.apply_to(&mut result);
        fs::remove_dir_all(group).unwrap();
        result
    }

    fn run_shell_with_observer(
        script: &str,
        output_limit: usize,
        observer: &mut dyn ProcessOutputObserver,
    ) -> SandboxRunResult {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        run_command_with_observer(command, output_limit, observer)
    }

    fn run_command_with_observer(
        command: Command,
        output_limit: usize,
        observer: &mut dyn ProcessOutputObserver,
    ) -> SandboxRunResult {
        run_command_with_observer_wall_limit(
            command,
            output_limit,
            observer,
            RunLimits::offline_cargo_test().wall_millis,
        )
    }

    fn run_command_with_observer_wall_limit(
        mut command: Command,
        output_limit: usize,
        observer: &mut dyn ProcessOutputObserver,
        wall_millis: u64,
    ) -> SandboxRunResult {
        let group = std::env::temp_dir().join(format!("rejentt-supervision-{}", Uuid::new_v4()));
        fs::create_dir(&group).unwrap();
        let mut limits = RunLimits::offline_cargo_test();
        limits.wall_millis = wall_millis;
        fs::write(group.join("cpu.stat"), "usage_usec 0\n").unwrap();
        fs::write(group.join("pids.events"), "max 0\n").unwrap();

        let mut supervisor = Supervisor::test_fixture(group.clone(), limits);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = ManagedChild::new(command.spawn().unwrap());
        let (out, err) = {
            let child = child.child_mut().unwrap();
            (child.stdout.take().unwrap(), child.stderr.take().unwrap())
        };
        let cancelled = AtomicBool::new(false);
        let run_id = Uuid::new_v4();
        let payload = supervise(
            PayloadInputs {
                child: &mut child,
                supervisor: &mut supervisor,
                limits,
                output_limit,
                cancelled: &cancelled,
                started: Instant::now(),
                test_evidence_available: true,
                broker_child: None,
                run_id,
                output_observer: Some(observer),
            },
            out,
            err,
        )
        .unwrap();
        let mut result =
            SandboxRunResult::empty(run_id, SandboxOutcome::SandboxUnavailable, output_limit);
        payload.apply_to(&mut result);
        fs::remove_dir_all(group).unwrap();
        result
    }

    #[test]
    fn direct_argv_output_observer_receives_captured_output() {
        let mut command = Command::new("/usr/bin/printf");
        command.args(["%s", "direct-argv"]);
        let mut observed = Vec::new();
        let mut observer = |run_id, sequence, stream, bytes: &[u8]| {
            observed.push((run_id, sequence, stream, bytes.to_vec()));
            ControlFlow::Continue(())
        };

        let result = run_command_with_observer(command, 1024, &mut observer);

        assert_eq!(result.outcome, SandboxOutcome::Exited(0));
        assert_eq!(result.stdout, b"direct-argv");
        assert_eq!(
            observed,
            [(
                result.run_id,
                1,
                ProcessOutputStream::Stdout,
                b"direct-argv".to_vec()
            )]
        );
    }

    #[test]
    fn output_observer_receives_bounded_separate_streams_with_monotonic_sequence() {
        let mut observed = Vec::new();
        let mut observer = |run_id, sequence, stream, bytes: &[u8]| {
            observed.push((run_id, sequence, stream, bytes.to_vec()));
            ControlFlow::Continue(())
        };
        let result = run_shell_with_observer("printf out; printf err >&2", 5, &mut observer);

        assert_eq!(result.outcome, SandboxOutcome::OutputLimitExceeded);
        assert_eq!(result.stdout, b"out");
        assert_eq!(result.stderr, b"er");
        assert_eq!(result.output_bytes, 5);
        assert_eq!(
            observed.iter().map(|event| event.1).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(observed[0].2, ProcessOutputStream::Stdout);
        assert_eq!(observed[0].3, b"out");
        assert_eq!(observed[1].2, ProcessOutputStream::Stderr);
        assert_eq!(observed[1].3, b"er");
        assert!(observed.iter().all(|event| event.0 == result.run_id));
        assert!(observed.iter().all(|event| event.3.len() <= 8 * 1024));
    }

    #[test]
    fn output_observer_receives_bytes_drained_after_the_leader_exits() {
        let mut observed = Vec::new();
        let mut observer = |_run_id, sequence, stream, bytes: &[u8]| {
            observed.push((sequence, stream, bytes.to_vec()));
            ControlFlow::Continue(())
        };
        let result = run_shell_with_observer(
            "head -c 20000 /dev/zero | tr '\\000' x; head -c 10000 /dev/zero | tr '\\000' y >&2",
            32 * 1024,
            &mut observer,
        );

        assert_eq!(result.outcome, SandboxOutcome::Exited(0));
        assert_eq!(result.stdout.len(), 20_000);
        assert_eq!(result.stderr.len(), 10_000);
        assert_eq!(
            observed.iter().map(|event| event.0).collect::<Vec<_>>(),
            (1..=observed.len() as u64).collect::<Vec<_>>()
        );
        assert!(observed
            .iter()
            .all(|event| event.2.len() <= MAX_PROCESS_OUTPUT_CHUNK_BYTES));
        let mut delivered_stdout = Vec::new();
        let mut delivered_stderr = Vec::new();
        for (_, stream, bytes) in &observed {
            match stream {
                ProcessOutputStream::Stdout => delivered_stdout.extend_from_slice(bytes),
                ProcessOutputStream::Stderr => delivered_stderr.extend_from_slice(bytes),
            }
        }
        assert_eq!(delivered_stdout, result.stdout);
        assert_eq!(delivered_stderr, result.stderr);
        assert!(delivered_stdout.iter().all(|byte| *byte == b'x'));
        assert!(delivered_stderr.iter().all(|byte| *byte == b'y'));
    }

    #[test]
    fn slow_output_observer_applies_synchronous_backpressure() {
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let (observed_tx, observed_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut first = true;
            let mut observer = |_run_id, _sequence, _stream, bytes: &[u8]| {
                if first {
                    first = false;
                    observed_tx.send(bytes.to_vec()).unwrap();
                    resume_rx.recv().unwrap();
                }
                ControlFlow::Continue(())
            };
            run_shell_with_observer(
                "printf first; sleep 0.02; printf later",
                1024,
                &mut observer,
            )
        });

        assert_eq!(
            observed_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            b"first"
        );
        assert!(!worker.is_finished());
        resume_tx.send(()).unwrap();
        let result = worker.join().unwrap();
        assert_eq!(result.outcome, SandboxOutcome::Exited(0));
        assert_eq!(result.stdout, b"firstlater");
    }

    #[test]
    fn slow_output_observer_cannot_hide_a_wall_timeout() {
        use std::thread;
        use std::time::Duration;

        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf payload; sleep 0.02; exit 0"]);
        let mut observer = |_run_id, _sequence, _stream, _bytes: &[u8]| {
            thread::sleep(Duration::from_millis(100));
            ControlFlow::Continue(())
        };

        let result = run_command_with_observer_wall_limit(command, 1024, &mut observer, 40);

        assert_eq!(result.outcome, SandboxOutcome::TimedOut);
    }

    #[test]
    fn output_observer_stop_cancels_the_run_without_delivering_later_chunks() {
        let mut observed = Vec::new();
        let mut observer = |_run_id, _sequence, _stream, bytes: &[u8]| {
            observed.push(bytes.to_vec());
            ControlFlow::Break(())
        };
        let result = run_shell_with_observer(
            "printf first; sleep 0.02; printf later",
            1024,
            &mut observer,
        );

        assert_eq!(result.outcome, SandboxOutcome::Cancelled);
        assert!(result.cleanup_confirmed);
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0], b"first");
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("process output observer stopped; process cancelled")
        );
    }

    #[test]
    fn output_observer_panic_preserves_captured_prefix_and_returns_failure() {
        let mut observer = |_run_id, _sequence, _stream, _bytes: &[u8]| -> ControlFlow<()> {
            panic!("observer failed");
        };
        let result = run_shell_with_observer("printf prefix", 1024, &mut observer);

        assert_eq!(result.outcome, SandboxOutcome::OutcomeUnknown);
        assert_eq!(result.stdout, b"prefix");
        assert!(result.cleanup_confirmed);
        assert!(result
            .diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("process output observer panicked")));
    }

    #[test]
    fn output_limit_keeps_separate_streams_under_one_combined_cap() {
        let result = run_shell("printf out; printf err >&2", 5, false, false, None, false);

        assert_eq!(result.outcome, SandboxOutcome::OutputLimitExceeded);
        assert!(result.truncated);
        assert_eq!(result.stdout, b"out");
        assert_eq!(result.stderr, b"er");
        assert_eq!(result.output_bytes, 5);
        assert!(result.cleanup_confirmed);
        assert!(result.test_evidence_available);
    }

    #[test]
    fn known_cgroup_limit_event_outranks_an_unattributed_memory_oom() {
        let result = run_shell(
            "exit 0",
            1024,
            false,
            true,
            Some("low 0\nmax 2\noom 1\noom_kill 1\n"),
            false,
        );

        assert_eq!(result.resource_events, [SandboxResource::Processes]);
        assert_eq!(
            result.outcome,
            SandboxOutcome::ResourceLimitExceeded {
                resource: SandboxResource::Processes
            }
        );
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("cgroup memory OOM activity was observed, but the kernel counters cannot attribute it to the sandbox memory limit")
        );
    }

    #[test]
    fn unattributed_oom_kill_does_not_claim_a_memory_limit_failure() {
        let result = run_shell(
            "exit 0",
            1024,
            false,
            false,
            Some("low 0\nmax 2\noom 1\noom_kill 1\n"),
            false,
        );

        assert_eq!(result.outcome, SandboxOutcome::OutcomeUnknown);
        assert!(result.resource_events.is_empty());
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("cgroup memory OOM activity was observed, but the kernel counters cannot attribute it to the sandbox memory limit")
        );
        let evidence = result.memory_event_evidence.expect("memory event evidence");
        assert_eq!(evidence.oom_kill_delta, Some(1));
        assert_eq!(
            evidence.source,
            crate::CgroupMemoryEventSource::MemoryEvents
        );
    }

    #[test]
    fn max_pressure_alone_does_not_reclassify_sigkill() {
        let result = run_shell(
            "kill -KILL $$",
            1024,
            false,
            false,
            Some("low 0\nmax 2\noom 0\noom_kill 0\n"),
            false,
        );

        assert_eq!(result.outcome, SandboxOutcome::Signaled(libc::SIGKILL));
        let evidence = result.memory_event_evidence.expect("memory event evidence");
        assert_eq!(evidence.max_delta, Some(2));
        assert_eq!(evidence.oom_delta, Some(0));
        assert_eq!(
            evidence.source,
            crate::CgroupMemoryEventSource::MemoryEvents
        );
        assert_eq!(result.diagnostic, None);
    }

    #[test]
    fn oom_allocation_event_without_a_kill_preserves_sigkill_outcome() {
        let result = run_shell(
            "kill -KILL $$",
            1024,
            false,
            false,
            Some("low 0\nmax 2\noom 1\noom_kill 0\n"),
            false,
        );

        assert_eq!(result.outcome, SandboxOutcome::Signaled(libc::SIGKILL));
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("cgroup memory OOM activity was observed, but the kernel counters cannot attribute it to the sandbox memory limit")
        );
    }

    #[test]
    fn sigkill_with_oom_kill_event_stays_unknown_without_causal_evidence() {
        let result = run_shell(
            "kill -KILL $$",
            1024,
            false,
            false,
            Some("low 0\nmax 2\noom 1\noom_kill 1\n"),
            false,
        );

        assert_eq!(result.outcome, SandboxOutcome::OutcomeUnknown);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("cgroup memory OOM activity was observed, but the kernel counters cannot attribute it to the sandbox memory limit")
        );
    }

    #[test]
    fn cpu_budget_outcome_is_preserved_and_oom_ambiguity_is_diagnostic() {
        let result = run_shell(
            "exit 0",
            1024,
            false,
            false,
            Some("low 0\nmax 2\noom 1\noom_kill 1\n"),
            true,
        );

        assert_eq!(result.resource_events, []);
        assert_eq!(
            result.outcome,
            SandboxOutcome::ResourceLimitExceeded {
                resource: SandboxResource::Cpu
            }
        );
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("cgroup memory OOM activity was observed, but the kernel counters cannot attribute it to the sandbox memory limit")
        );
    }

    #[test]
    fn cancellation_after_payload_launch_is_reported_after_cleanup() {
        let result = run_shell("sleep 0.01", 1024, true, false, None, false);

        assert_eq!(result.outcome, SandboxOutcome::Cancelled);
        assert!(result.cleanup_confirmed);
        assert!(result.resource_events.is_empty());
    }

    #[test]
    fn broker_exit_during_payload_marks_the_result_unknown_and_reports_failure() {
        let group = std::env::temp_dir().join(format!("rejentt-supervision-{}", Uuid::new_v4()));
        fs::create_dir(&group).unwrap();
        fs::write(group.join("cpu.stat"), "usage_usec 0\n").unwrap();
        fs::write(group.join("pids.events"), "max 0\n").unwrap();
        let limits = RunLimits::offline_cargo_test();
        let mut supervisor = Supervisor::test_fixture(group.clone(), limits);

        let mut payload_command = Command::new("/bin/sh");
        payload_command
            .args(["-c", "sleep 0.1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut payload_child = ManagedChild::new(payload_command.spawn().unwrap());
        let (out, err) = {
            let child = payload_child.child_mut().unwrap();
            (child.stdout.take().unwrap(), child.stderr.take().unwrap())
        };
        let mut broker_child = ManagedChild::new(Command::new("/bin/true").spawn().unwrap());
        let cancelled = AtomicBool::new(false);
        let payload = supervise(
            PayloadInputs {
                child: &mut payload_child,
                supervisor: &mut supervisor,
                limits,
                output_limit: 1024,
                cancelled: &cancelled,
                started: Instant::now(),
                test_evidence_available: false,
                broker_child: Some(&mut broker_child),
                run_id: Uuid::new_v4(),
                output_observer: None,
            },
            out,
            err,
        )
        .unwrap();
        let mut result =
            SandboxRunResult::empty(Uuid::new_v4(), SandboxOutcome::SandboxUnavailable, 1024);
        assert!(payload.apply_to(&mut result));
        assert_eq!(result.outcome, SandboxOutcome::OutcomeUnknown);
        assert!(result.cleanup_confirmed);
        drop(payload_child);
        drop(broker_child);
        fs::remove_dir_all(group).unwrap();
    }

    #[test]
    fn inherited_pipe_deadline_makes_payload_result_unknown() {
        struct ProcessGroup(libc::pid_t);
        impl Drop for ProcessGroup {
            fn drop(&mut self) {
                // SAFETY: this test created the process group with the child PID as its ID.
                unsafe {
                    libc::kill(-self.0, libc::SIGKILL);
                }
            }
        }

        let group = std::env::temp_dir().join(format!("rejentt-supervision-{}", Uuid::new_v4()));
        fs::create_dir(&group).unwrap();
        fs::write(group.join("cpu.stat"), "usage_usec 0\n").unwrap();
        let limits = RunLimits::offline_cargo_test();
        let mut supervisor = Supervisor::test_fixture(group.clone(), limits);
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "(sleep 30) & printf 'leader output\\n'; exit 0"])
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = ManagedChild::new(command.spawn().unwrap());
        let process_group = ProcessGroup(child.child_mut().unwrap().id() as libc::pid_t);
        let (out, err) = {
            let child = child.child_mut().unwrap();
            (child.stdout.take().unwrap(), child.stderr.take().unwrap())
        };
        let cancelled = AtomicBool::new(false);
        let payload = supervise(
            PayloadInputs {
                child: &mut child,
                supervisor: &mut supervisor,
                limits,
                output_limit: 1024,
                cancelled: &cancelled,
                started: Instant::now(),
                test_evidence_available: true,
                broker_child: None,
                run_id: Uuid::new_v4(),
                output_observer: None,
            },
            out,
            err,
        )
        .unwrap();
        let mut result =
            SandboxRunResult::empty(Uuid::new_v4(), SandboxOutcome::SandboxUnavailable, 1024);
        payload.apply_to(&mut result);

        assert_eq!(result.outcome, SandboxOutcome::OutcomeUnknown);
        assert!(!result.cleanup_confirmed);
        assert!(result.truncated);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("output pipes remained open after bounded cgroup cleanup")
        );
        drop(process_group);
        fs::remove_dir_all(group).unwrap();
    }
}
