//! Direct host execution for a task with explicit Full Access confirmation.
//!
//! This module never parses shell text and does not create a filesystem, network, syscall, or
//! credential sandbox. Linux process-group supervision bounds retained output and lifetime and
//! cleans up descendants that remain in the launched process group.

use crate::contracts::process_execution::{ProcessOutcome, ProcessResult};
#[cfg(target_os = "linux")]
use rejentt_sandbox::{ProcessOutputDelivery, ProcessOutputStream};
use rejentt_sandbox::{ProcessOutputObserver, SpawnAuthorizationGate};
#[cfg(target_os = "linux")]
use rejentt_sandbox::{SpawnAction, SpawnGateError};
#[cfg(target_os = "linux")]
use std::io::{self, Read};
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU8;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

pub(crate) const MAX_HOST_EXEC_ARGUMENTS: usize = 32;
pub(crate) const MAX_HOST_EXEC_ARGUMENT_BYTES: usize = 1_024;
pub(crate) const MAX_HOST_EXEC_TOTAL_ARGUMENT_BYTES: usize = 4_096;
pub(crate) const MAX_HOST_EXEC_TEXT_BYTES: usize = 4_096;

const HOST_EXEC_WALL_LIMIT: Duration = Duration::from_secs(300);
const HOST_EXEC_OUTPUT_LIMIT: usize = 1024 * 1024;
#[cfg(target_os = "linux")]
const MAX_PIPE_DRAIN_READS_PER_POLL: usize = 8;
#[cfg(target_os = "linux")]
const POLL_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(target_os = "linux")]
const CLEANUP_WAIT: Duration = Duration::from_millis(500);

/// One bounded direct-argv request. Its working directory may be anywhere the current OS user
/// can access; it is not resolved through a Rejentt workspace root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostProcessRequest {
    executable: String,
    arguments: Vec<String>,
    working_directory: PathBuf,
}

impl HostProcessRequest {
    /// Validates direct argv and the unconfined host working directory.
    pub fn new(
        executable: String,
        arguments: Vec<String>,
        working_directory: String,
    ) -> Result<Self, &'static str> {
        if executable.trim().is_empty()
            || executable.len() > MAX_HOST_EXEC_TEXT_BYTES
            || executable.chars().any(char::is_control)
        {
            return Err("executable must be a nonempty bounded string without control characters");
        }
        if arguments.len() > MAX_HOST_EXEC_ARGUMENTS
            || arguments.iter().any(|argument| {
                argument.len() > MAX_HOST_EXEC_ARGUMENT_BYTES
                    || argument.chars().any(char::is_control)
            })
            || arguments
                .iter()
                .map(String::len)
                .try_fold(0_usize, usize::checked_add)
                .is_none_or(|bytes| bytes > MAX_HOST_EXEC_TOTAL_ARGUMENT_BYTES)
        {
            return Err("argv exceeds the host process argument limits");
        }
        if working_directory.trim().is_empty()
            || working_directory.len() > MAX_HOST_EXEC_TEXT_BYTES
            || working_directory.chars().any(char::is_control)
        {
            return Err(
                "working_directory must be a nonempty bounded host path without control characters",
            );
        }
        Ok(Self {
            executable,
            arguments,
            working_directory: PathBuf::from(working_directory),
        })
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn executable(&self) -> &str {
        &self.executable
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn arguments(&self) -> &[String] {
        &self.arguments
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn working_directory(&self) -> &PathBuf {
        &self.working_directory
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct CapturedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    retained: usize,
    limit_exceeded: bool,
    observer_stopped: bool,
    observer_panicked: bool,
}

#[cfg(target_os = "linux")]
impl CapturedOutput {
    fn record_observer_panic(&mut self, output_delivery: &ProcessOutputDelivery<'_>) -> bool {
        if output_delivery.observer_panicked() {
            self.observer_stopped = true;
            self.observer_panicked = true;
        }
        self.observer_panicked
    }
}

/// Drains currently available bytes without blocking in bounded chunks.
#[cfg(target_os = "linux")]
fn drain_pipe(
    pipe: &mut impl Read,
    stdout: bool,
    output: &mut CapturedOutput,
    output_limit: usize,
    stream: ProcessOutputStream,
    output_delivery: &mut ProcessOutputDelivery<'_>,
    retain_output: bool,
) -> io::Result<PipeDrainOutcome> {
    let mut buffer = [0_u8; rejentt_sandbox::MAX_PROCESS_OUTPUT_CHUNK_BYTES];
    let mut reads = 0;
    loop {
        if reads >= MAX_PIPE_DRAIN_READS_PER_POLL {
            return Ok(PipeDrainOutcome::Pending);
        }
        reads += 1;
        match pipe.read(&mut buffer) {
            Ok(0) => return Ok(PipeDrainOutcome::Eof),
            Ok(count) => {
                if retain_output {
                    let available = output_limit.saturating_sub(output.retained);
                    let retained = count.min(available);
                    if stdout {
                        output.stdout.extend_from_slice(&buffer[..retained]);
                    } else {
                        output.stderr.extend_from_slice(&buffer[..retained]);
                    }
                    output.retained += retained;
                    output.limit_exceeded |= retained < count;
                    if retained > 0
                        && output_delivery
                            .deliver(stream, &buffer[..retained])?
                            .is_break()
                    {
                        return Ok(PipeDrainOutcome::ObserverStopped);
                    }
                }
                if output.limit_exceeded {
                    return Ok(PipeDrainOutcome::Pending);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(PipeDrainOutcome::Pending)
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(target_os = "linux")]
enum PipeDrainOutcome {
    Eof,
    Pending,
    ObserverStopped,
}

#[cfg(target_os = "linux")]
const WATCHDOG_CANCELLED: u8 = 1;
#[cfg(target_os = "linux")]
const WATCHDOG_TIMED_OUT: u8 = 2;

#[cfg(target_os = "linux")]
struct ProcessGroupWatchdog {
    stop: Arc<AtomicBool>,
    outcome: Arc<AtomicU8>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl ProcessGroupWatchdog {
    fn start(
        process_group: u32,
        cancelled: Arc<AtomicBool>,
        started: Instant,
        wall_limit: Duration,
    ) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let outcome = Arc::new(AtomicU8::new(0));
        let worker_stop = Arc::clone(&stop);
        let worker_outcome = Arc::clone(&outcome);
        let worker = std::thread::Builder::new()
            .name("rejentt-host-process-watchdog".into())
            .spawn(move || loop {
                if worker_stop.load(Ordering::SeqCst) {
                    return;
                }
                let exit_code = if cancelled.load(Ordering::SeqCst) {
                    WATCHDOG_CANCELLED
                } else if started.elapsed() >= wall_limit {
                    WATCHDOG_TIMED_OUT
                } else {
                    0
                };
                if exit_code != 0 {
                    worker_outcome.store(exit_code, Ordering::SeqCst);
                    let group = process_group as libc::pid_t;
                    // SAFETY: this targets the process group created for this unreaped child.
                    unsafe {
                        libc::kill(-group, libc::SIGKILL);
                    }
                    return;
                }
                std::thread::sleep(POLL_INTERVAL);
            })?;
        Ok(Self {
            stop,
            outcome,
            worker: Some(worker),
        })
    }

    fn outcome(&self) -> Option<ProcessOutcome> {
        match self.outcome.load(Ordering::SeqCst) {
            WATCHDOG_CANCELLED => Some(ProcessOutcome::Cancelled),
            WATCHDOG_TIMED_OUT => Some(ProcessOutcome::TimedOut),
            _ => None,
        }
    }

    fn stop(&mut self) -> Option<ProcessOutcome> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.outcome()
    }
}

#[cfg(target_os = "linux")]
impl Drop for ProcessGroupWatchdog {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

pub(crate) fn run(
    request: &HostProcessRequest,
    cancelled: Arc<AtomicBool>,
    spawn_gate: SpawnAuthorizationGate,
) -> ProcessResult {
    run_observed(
        request,
        cancelled,
        spawn_gate,
        &mut super::discard_process_output,
    )
}

pub(crate) fn run_observed(
    request: &HostProcessRequest,
    cancelled: Arc<AtomicBool>,
    spawn_gate: SpawnAuthorizationGate,
    observer: &mut dyn ProcessOutputObserver,
) -> ProcessResult {
    run_with_limits_and_observer(
        request,
        cancelled,
        spawn_gate,
        HOST_EXEC_WALL_LIMIT,
        HOST_EXEC_OUTPUT_LIMIT,
        observer,
    )
}

#[cfg(all(test, target_os = "linux"))]
fn run_with_limits(
    request: &HostProcessRequest,
    cancelled: Arc<AtomicBool>,
    spawn_gate: SpawnAuthorizationGate,
    wall_limit: Duration,
    output_limit: usize,
) -> ProcessResult {
    run_with_limits_and_observer(
        request,
        cancelled,
        spawn_gate,
        wall_limit,
        output_limit,
        &mut super::discard_process_output,
    )
}

#[cfg(target_os = "linux")]
fn run_with_limits_and_observer(
    request: &HostProcessRequest,
    cancelled: Arc<AtomicBool>,
    spawn_gate: SpawnAuthorizationGate,
    wall_limit: Duration,
    output_limit: usize,
    observer: &mut dyn ProcessOutputObserver,
) -> ProcessResult {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let started = Instant::now();
    let run_id = uuid::Uuid::new_v4();
    if cancelled.load(Ordering::SeqCst) {
        return host_result(HostResultDetails::empty(
            ProcessOutcome::Cancelled,
            output_limit,
            0,
        ));
    }

    let mut command = Command::new(request.executable());
    command
        .args(request.arguments())
        .current_dir(request.working_directory())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A private process group enables cleanup of ordinary descendants. Full Access still permits
    // a child to deliberately escape the group; incomplete cleanup must never report success.
    command.process_group(0);
    let spawn: SpawnAction = Box::new(|mut command| command.spawn());
    let mut child = match spawn_gate(command, spawn) {
        Ok(child) => child,
        Err(SpawnGateError::Denied) => {
            let outcome = if cancelled.load(Ordering::SeqCst) {
                ProcessOutcome::Cancelled
            } else {
                ProcessOutcome::Denied
            };
            return host_result(HostResultDetails::empty(
                outcome,
                output_limit,
                started.elapsed().as_millis() as u64,
            ));
        }
        Err(SpawnGateError::Spawn(error)) => {
            return host_result(
                HostResultDetails::empty(
                    ProcessOutcome::SpawnFailed,
                    output_limit,
                    started.elapsed().as_millis() as u64,
                )
                .with_diagnostic(error.to_string()),
            )
        }
    };
    let process_group = child.id();
    let Some(mut stdout) = child.stdout.take() else {
        return finish_without_readers(
            &mut child,
            process_group,
            started,
            output_limit,
            "host process stdout pipe was unavailable",
        );
    };
    let Some(mut stderr) = child.stderr.take() else {
        return finish_without_readers(
            &mut child,
            process_group,
            started,
            output_limit,
            "host process stderr pipe was unavailable",
        );
    };
    if set_nonblocking(stdout.as_raw_fd()).is_err() || set_nonblocking(stderr.as_raw_fd()).is_err()
    {
        return finish_without_readers(
            &mut child,
            process_group,
            started,
            output_limit,
            "host process output could not be supervised",
        );
    }

    let mut output = CapturedOutput::default();
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut terminal_outcome = None;
    let mut terminal_diagnostic = None;
    let mut leader_exited = false;
    let mut output_delivery = ProcessOutputDelivery::new(run_id, Some(observer));
    let mut watchdog = match ProcessGroupWatchdog::start(
        process_group,
        Arc::clone(&cancelled),
        started,
        wall_limit,
    ) {
        Ok(watchdog) => watchdog,
        Err(_) => {
            return finish_without_readers(
                &mut child,
                process_group,
                started,
                output_limit,
                "host process watchdog could not be started",
            );
        }
    };
    loop {
        if cancelled.load(Ordering::SeqCst) {
            terminal_outcome = Some(ProcessOutcome::Cancelled);
            break;
        }
        match drain_pipe(
            &mut stdout,
            true,
            &mut output,
            output_limit,
            ProcessOutputStream::Stdout,
            &mut output_delivery,
            true,
        ) {
            Ok(PipeDrainOutcome::Eof) => stdout_eof = true,
            Ok(PipeDrainOutcome::Pending) => {}
            Ok(PipeDrainOutcome::ObserverStopped) => {
                output.observer_stopped = true;
            }
            Err(error) => {
                output.record_observer_panic(&output_delivery);
                terminal_outcome = Some(ProcessOutcome::OutcomeUnknown);
                terminal_diagnostic = Some(error.to_string());
                break;
            }
        }
        if output.observer_stopped {
            terminal_outcome = Some(ProcessOutcome::Cancelled);
            break;
        }
        if let Some(outcome) = watchdog.outcome() {
            terminal_outcome = Some(outcome);
            break;
        }
        match drain_pipe(
            &mut stderr,
            false,
            &mut output,
            output_limit,
            ProcessOutputStream::Stderr,
            &mut output_delivery,
            true,
        ) {
            Ok(PipeDrainOutcome::Eof) => stderr_eof = true,
            Ok(PipeDrainOutcome::Pending) => {}
            Ok(PipeDrainOutcome::ObserverStopped) => {
                output.observer_stopped = true;
            }
            Err(error) => {
                output.record_observer_panic(&output_delivery);
                terminal_outcome = Some(ProcessOutcome::OutcomeUnknown);
                terminal_diagnostic = Some(error.to_string());
                break;
            }
        }
        if output.observer_stopped {
            terminal_outcome = Some(ProcessOutcome::Cancelled);
            break;
        }
        if let Some(outcome) = watchdog.outcome() {
            terminal_outcome = Some(outcome);
            break;
        }
        if output.limit_exceeded {
            terminal_outcome = Some(ProcessOutcome::OutputLimitExceeded);
            break;
        }
        if started.elapsed() >= wall_limit {
            terminal_outcome = Some(ProcessOutcome::TimedOut);
            break;
        }
        match child_exited_without_reaping(&child) {
            Ok(true) => {
                leader_exited = true;
                break;
            }
            Ok(false) => std::thread::sleep(POLL_INTERVAL),
            Err(_) => {
                terminal_outcome = Some(ProcessOutcome::OutcomeUnknown);
                break;
            }
        }
    }

    let watchdog_outcome = watchdog.stop();
    if terminal_outcome.is_none() {
        terminal_outcome = watchdog_outcome;
    }
    let (status, process_group_cleaned) =
        terminate_process_group(process_group, &mut child, leader_exited);
    let cleanup_deadline = Instant::now() + CLEANUP_WAIT;
    while !(stdout_eof && stderr_eof) && Instant::now() < cleanup_deadline {
        let retain_output = !output.observer_stopped;
        match drain_pipe(
            &mut stdout,
            true,
            &mut output,
            output_limit,
            ProcessOutputStream::Stdout,
            &mut output_delivery,
            retain_output,
        ) {
            Ok(PipeDrainOutcome::Eof) => stdout_eof = true,
            Ok(PipeDrainOutcome::Pending) => {}
            Ok(PipeDrainOutcome::ObserverStopped) => {
                output.observer_stopped = true;
                terminal_outcome = Some(ProcessOutcome::Cancelled);
            }
            Err(error) => {
                if output.record_observer_panic(&output_delivery) {
                    terminal_outcome = Some(ProcessOutcome::OutcomeUnknown);
                    terminal_diagnostic = Some(error.to_string());
                    continue;
                }
                terminal_outcome = Some(ProcessOutcome::OutcomeUnknown);
                terminal_diagnostic = Some(error.to_string());
                break;
            }
        }
        let retain_output = !output.observer_stopped;
        match drain_pipe(
            &mut stderr,
            false,
            &mut output,
            output_limit,
            ProcessOutputStream::Stderr,
            &mut output_delivery,
            retain_output,
        ) {
            Ok(PipeDrainOutcome::Eof) => stderr_eof = true,
            Ok(PipeDrainOutcome::Pending) => {}
            Ok(PipeDrainOutcome::ObserverStopped) => {
                output.observer_stopped = true;
                terminal_outcome = Some(ProcessOutcome::Cancelled);
            }
            Err(error) => {
                if output.record_observer_panic(&output_delivery) {
                    terminal_outcome = Some(ProcessOutcome::OutcomeUnknown);
                    terminal_diagnostic = Some(error.to_string());
                    continue;
                }
                terminal_outcome = Some(ProcessOutcome::OutcomeUnknown);
                terminal_diagnostic = Some(error.to_string());
                break;
            }
        }
        if !(stdout_eof && stderr_eof) {
            std::thread::sleep(POLL_INTERVAL);
        }
    }
    // This confirms only the original process group and captured pipes. A direct-argv child
    // can call setsid or otherwise escape that group; Full Access gives us no way to discover it.
    let cleanup_confirmed = process_group_cleaned && stdout_eof && stderr_eof;
    let outcome = terminal_outcome.unwrap_or_else(|| match status {
        Some(status) if status.success() => ProcessOutcome::Exited(status.code().unwrap_or(0)),
        Some(status) => status
            .code()
            .map(ProcessOutcome::Exited)
            .unwrap_or_else(|| {
                use std::os::unix::process::ExitStatusExt;
                ProcessOutcome::Signaled(status.signal().unwrap_or(0))
            }),
        None => ProcessOutcome::OutcomeUnknown,
    });
    let mut diagnostic = terminal_diagnostic;
    if !cleanup_confirmed {
        const CLEANUP_DIAGNOSTIC: &str = "original host process-group cleanup or captured-pipe EOF could not be confirmed; a descendant may remain. Processes that escape the group are outside this check";
        if let Some(diagnostic) = &mut diagnostic {
            diagnostic.push_str("; ");
            diagnostic.push_str(CLEANUP_DIAGNOSTIC);
        } else {
            diagnostic = Some(CLEANUP_DIAGNOSTIC.into());
        }
    }
    if output.observer_panicked {
        if let Some(diagnostic) = &mut diagnostic {
            if !diagnostic.contains("process output observer panicked") {
                diagnostic.push_str("; process output observer panicked");
            }
        } else {
            diagnostic = Some("process output observer panicked".into());
        }
    } else if output.observer_stopped {
        if let Some(diagnostic) = &mut diagnostic {
            diagnostic.push_str("; process output observer stopped; process cancelled");
        } else {
            diagnostic = Some("process output observer stopped; process cancelled".into());
        }
    }
    let mut result = host_result(HostResultDetails {
        outcome,
        diagnostic,
        stdout: stdout_bytes_to_string(output.stdout),
        stderr: stdout_bytes_to_string(output.stderr),
        cleanup_confirmed,
        recovery_hold: !cleanup_confirmed,
        output_limit,
        output_bytes: output.retained,
        truncated: output.limit_exceeded,
        elapsed_ms: started.elapsed().as_millis() as u64,
    });
    result.run_id = run_id;
    result
}

#[cfg(not(target_os = "linux"))]
fn run_with_limits_and_observer(
    _request: &HostProcessRequest,
    _cancelled: Arc<AtomicBool>,
    _spawn_gate: SpawnAuthorizationGate,
    _wall_limit: Duration,
    output_limit: usize,
    _observer: &mut dyn ProcessOutputObserver,
) -> ProcessResult {
    host_result(
        HostResultDetails::empty(ProcessOutcome::HostExecutionUnavailable, output_limit, 0)
            .with_diagnostic("direct host execution is currently supported only on Linux"),
    )
}

#[cfg(target_os = "linux")]
fn set_nonblocking(fd: std::os::fd::RawFd) -> io::Result<()> {
    // SAFETY: fcntl is called with a live pipe descriptor owned by the child handle.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor remains live while the owning pipe is held by this function.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn child_exited_without_reaping(child: &Child) -> io::Result<bool> {
    // SAFETY: siginfo_t is a plain C output struct; waitid initializes it before it is read.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // WNOWAIT keeps an exited group leader as a zombie until after the group signal. This pins
    // the numeric PGID and avoids signalling an unrelated group after PID reuse.
    // SAFETY: `info` is writable and `child.id()` names this process's waitable child.
    let waited = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if waited == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: waitid initialized the siginfo value on success.
    Ok(unsafe { info.si_pid() } != 0)
}

#[cfg(target_os = "linux")]
fn terminate_process_group(
    process_group: u32,
    child: &mut Child,
    leader_exited: bool,
) -> (Option<ExitStatus>, bool) {
    let group = process_group as libc::pid_t;
    // SAFETY: negative `group` targets the process group created for this child.
    let sent = unsafe { libc::kill(-group, libc::SIGKILL) };
    let signal_error = (sent == -1).then(io::Error::last_os_error);
    let signal_ok = sent == 0
        || signal_error
            .as_ref()
            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound);
    if !signal_ok && !leader_exited {
        // Do not block forever if a host policy prevented signalling a still-running process.
        return (None, false);
    }
    let deadline = Instant::now() + CLEANUP_WAIT;
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait().ok().flatten();
        }
        // SAFETY: signal 0 only checks existence for the private process group.
        let exists = unsafe { libc::kill(-group, 0) } == 0
            || io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied;
        if !exists {
            let waited = status.is_some();
            return (status, signal_ok && waited);
        }
        if Instant::now() >= deadline {
            return (status, false);
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(target_os = "linux")]
fn finish_without_readers(
    child: &mut Child,
    process_group: u32,
    started: Instant,
    output_limit: usize,
    diagnostic: &str,
) -> ProcessResult {
    // The process group can be signalled and reaped here, but without output readers we cannot
    // verify that a detached descendant has closed the captured pipes. Do not let a successful
    // group check hide that uncertainty or release the task's recovery hold.
    let _ = terminate_process_group(process_group, child, false);
    host_result(HostResultDetails {
        outcome: ProcessOutcome::OutcomeUnknown,
        diagnostic: Some(format!(
            "{diagnostic}; captured output pipe EOF could not be checked, so cleanup remains unconfirmed"
        )),
        stdout: String::new(),
        stderr: String::new(),
        cleanup_confirmed: false,
        recovery_hold: true,
        output_limit,
        output_bytes: 0,
        truncated: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(target_os = "linux")]
fn stdout_bytes_to_string(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

struct HostResultDetails {
    outcome: ProcessOutcome,
    diagnostic: Option<String>,
    stdout: String,
    stderr: String,
    cleanup_confirmed: bool,
    recovery_hold: bool,
    output_limit: usize,
    output_bytes: usize,
    truncated: bool,
    elapsed_ms: u64,
}

impl HostResultDetails {
    fn empty(outcome: ProcessOutcome, output_limit: usize, elapsed_ms: u64) -> Self {
        Self {
            outcome,
            diagnostic: None,
            stdout: String::new(),
            stderr: String::new(),
            cleanup_confirmed: true,
            recovery_hold: false,
            output_limit,
            output_bytes: 0,
            truncated: false,
            elapsed_ms,
        }
    }

    fn with_diagnostic(mut self, diagnostic: impl Into<String>) -> Self {
        self.diagnostic = Some(diagnostic.into());
        self
    }
}

fn host_result(details: HostResultDetails) -> ProcessResult {
    let mut result = ProcessResult::empty_host_process(details.outcome);
    if let Some(diagnostic) = details.diagnostic {
        result.diagnostic = result
            .diagnostic
            .map(|baseline| format!("{baseline}; {diagnostic}"));
    }
    result.stdout = details.stdout;
    result.stderr = details.stderr;
    result.cleanup_confirmed = details.cleanup_confirmed;
    result.recovery_hold = details.recovery_hold;
    result.output_limit = details.output_limit;
    result.output_bytes = details.output_bytes;
    result.truncated = details.truncated;
    result.elapsed_ms = details.elapsed_ms;
    result
}

#[cfg(test)]
mod tests {
    use super::{
        host_result, HostProcessRequest, HostResultDetails, MAX_HOST_EXEC_ARGUMENTS,
        MAX_HOST_EXEC_ARGUMENT_BYTES,
    };
    use crate::contracts::process_execution::ProcessOutcome;

    #[cfg(target_os = "linux")]
    fn unrestricted_test_gate() -> rejentt_sandbox::SpawnAuthorizationGate {
        Box::new(|command, spawn| spawn(command).map_err(rejentt_sandbox::SpawnGateError::Spawn))
    }

    #[test]
    fn host_request_accepts_direct_argv_and_empty_arguments_without_shell_parsing() {
        let request = HostProcessRequest::new(
            "/usr/bin/printf".into(),
            vec!["%s".into(), "literal; text".into(), String::new()],
            "/tmp".into(),
        )
        .unwrap();

        assert_eq!(request.executable(), "/usr/bin/printf");
        assert_eq!(request.arguments()[1], "literal; text");
    }

    #[test]
    fn host_request_rejects_control_characters_and_oversized_argv() {
        assert!(HostProcessRequest::new("echo\n".into(), vec![], "/tmp".into()).is_err());
        assert!(HostProcessRequest::new(
            "echo".into(),
            vec!["x".repeat(MAX_HOST_EXEC_ARGUMENT_BYTES + 1)],
            "/tmp".into(),
        )
        .is_err());
        assert!(HostProcessRequest::new(
            "echo".into(),
            vec![String::new(); MAX_HOST_EXEC_ARGUMENTS + 1],
            "/tmp".into(),
        )
        .is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pipe_drain_bounds_reads_when_data_remains_available() {
        use super::{drain_pipe, CapturedOutput, PipeDrainOutcome, MAX_PIPE_DRAIN_READS_PER_POLL};
        use rejentt_sandbox::{ProcessOutputDelivery, ProcessOutputStream};
        use std::io::{self, Read};
        use uuid::Uuid;

        struct ContinuousReader(usize);

        impl Read for ContinuousReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                if self.0 > MAX_PIPE_DRAIN_READS_PER_POLL * 2 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                buffer.fill(b'x');
                Ok(buffer.len())
            }
        }

        let mut reader = ContinuousReader(0);
        let mut output = CapturedOutput::default();
        let mut delivery = ProcessOutputDelivery::new(Uuid::new_v4(), None);
        let outcome = drain_pipe(
            &mut reader,
            true,
            &mut output,
            1024,
            ProcessOutputStream::Stdout,
            &mut delivery,
            false,
        )
        .unwrap();

        assert!(matches!(outcome, PipeDrainOutcome::Pending));
        assert_eq!(reader.0, MAX_PIPE_DRAIN_READS_PER_POLL);
    }

    #[test]
    fn unconfirmed_descendant_cleanup_is_never_reported_as_success() {
        let result = host_result(HostResultDetails {
            outcome: ProcessOutcome::Exited(0),
            diagnostic: Some("host process-group cleanup could not be confirmed".into()),
            stdout: String::new(),
            stderr: String::new(),
            cleanup_confirmed: false,
            recovery_hold: true,
            output_limit: 1024,
            output_bytes: 0,
            truncated: false,
            elapsed_ms: 1,
        });

        assert_eq!(
            result.profile,
            crate::ProcessExecutionProfile::FullAccessHostProcessV1
        );
        assert!(!result.cleanup_confirmed);
        assert!(result.recovery_hold);
        assert!(!result.succeeded());
        assert!(result
            .diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("no Rejentt sandbox")
                && message.contains("cleanup could not be confirmed")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failure_to_establish_output_readers_always_latches_recovery_hold() {
        use super::finish_without_readers;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::Instant;

        let mut command = Command::new("/bin/sleep");
        command
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().expect("start host process fixture");
        let process_group = child.id();
        let result = finish_without_readers(
            &mut child,
            process_group,
            Instant::now(),
            1024,
            "host process output could not be supervised",
        );

        assert_eq!(result.outcome, ProcessOutcome::OutcomeUnknown);
        assert!(!result.cleanup_confirmed);
        assert!(result.recovery_hold);
        assert!(result
            .diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("output pipe EOF could not be checked")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancellation_at_spawn_gate_is_reported_as_cancelled_without_launch() {
        use super::{run_with_limits, HOST_EXEC_OUTPUT_LIMIT};
        use rejentt_sandbox::{SpawnAction, SpawnGateError};
        use std::process::Command;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let request = HostProcessRequest::new("/usr/bin/true".into(), Vec::new(), "/tmp".into())
            .expect("direct host request");
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation_at_gate = Arc::clone(&cancelled);
        let spawn_calls = Arc::new(AtomicUsize::new(0));
        let spawn_calls_at_gate = Arc::clone(&spawn_calls);
        let gate = Box::new(move |_command: Command, _spawn: SpawnAction| {
            cancellation_at_gate.store(true, Ordering::SeqCst);
            spawn_calls_at_gate.fetch_add(1, Ordering::SeqCst);
            Err(SpawnGateError::Denied)
        });

        let result = run_with_limits(
            &request,
            cancelled,
            gate,
            Duration::from_secs(1),
            HOST_EXEC_OUTPUT_LIMIT,
        );

        assert_eq!(result.outcome, ProcessOutcome::Cancelled);
        assert_eq!(spawn_calls.load(Ordering::SeqCst), 1);
        assert!(result.cleanup_confirmed);
        assert!(!result.recovery_hold);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelled_before_spawn_does_not_invoke_host_process() {
        use super::{run_with_limits, HOST_EXEC_OUTPUT_LIMIT};
        use rejentt_sandbox::{SpawnAction, SpawnGateError};
        use std::process::Command;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let request =
            HostProcessRequest::new("/usr/bin/true".into(), vec![], "/tmp".into()).unwrap();
        let cancelled = Arc::new(AtomicBool::new(true));
        let spawn_calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&spawn_calls);
        let gate = Box::new(move |_command: Command, _spawn: SpawnAction| {
            count.fetch_add(1, Ordering::SeqCst);
            Err(SpawnGateError::Denied)
        });

        let result = run_with_limits(
            &request,
            cancelled,
            gate,
            Duration::from_secs(1),
            HOST_EXEC_OUTPUT_LIMIT,
        );

        assert_eq!(result.outcome, ProcessOutcome::Cancelled);
        assert_eq!(spawn_calls.load(Ordering::SeqCst), 0);
        assert!(result.cleanup_confirmed);
        assert!(!result.recovery_hold);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runner_executes_outside_workspace_in_the_requested_host_directory() {
        use super::{run_with_limits, HOST_EXEC_OUTPUT_LIMIT};
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        let directory = tempfile::tempdir().expect("host fixture directory");
        let request = HostProcessRequest::new(
            "/bin/pwd".into(),
            Vec::new(),
            directory.path().to_string_lossy().into_owned(),
        )
        .expect("direct host request");
        let result = run_with_limits(
            &request,
            Arc::new(AtomicBool::new(false)),
            unrestricted_test_gate(),
            Duration::from_secs(2),
            HOST_EXEC_OUTPUT_LIMIT,
        );

        assert_eq!(result.outcome, ProcessOutcome::Exited(0));
        assert_eq!(
            result.profile,
            crate::ProcessExecutionProfile::FullAccessHostProcessV1
        );
        assert_eq!(result.stdout.trim(), directory.path().to_string_lossy());
        assert!(result.cleanup_confirmed);
        assert!(result.sandbox_evidence.is_none());
        assert!(!result.recovery_hold);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_output_observer_receives_bounded_separate_streams() {
        use super::{run_with_limits_and_observer, HOST_EXEC_OUTPUT_LIMIT};
        use rejentt_sandbox::ProcessOutputStream;
        use std::ops::ControlFlow;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;
        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec!["-c".into(), "printf out; printf err >&2".into()],
            "/tmp".into(),
        )
        .unwrap();
        let mut observed = Vec::new();
        let mut observer = |run_id, sequence, stream, bytes: &[u8]| {
            observed.push((run_id, sequence, stream, bytes.to_vec()));
            ControlFlow::Continue(())
        };
        let result = run_with_limits_and_observer(
            &request,
            Arc::new(AtomicBool::new(false)),
            unrestricted_test_gate(),
            Duration::from_secs(2),
            HOST_EXEC_OUTPUT_LIMIT,
            &mut observer,
        );

        assert_eq!(result.outcome, ProcessOutcome::Exited(0));
        assert_eq!(result.stdout, "out");
        assert_eq!(result.stderr, "err");
        assert_eq!(
            observed.iter().map(|event| event.1).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(observed.iter().all(|event| event.0 == result.run_id));
        assert!(observed
            .iter()
            .all(|event| event.3.len() <= rejentt_sandbox::MAX_PROCESS_OUTPUT_CHUNK_BYTES));
        assert!(observed
            .iter()
            .any(|event| { event.2 == ProcessOutputStream::Stdout && event.3 == b"out" }));
        assert!(observed
            .iter()
            .any(|event| { event.2 == ProcessOutputStream::Stderr && event.3 == b"err" }));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_output_observer_rejection_cancels_and_cleans_the_process_group() {
        use super::{run_with_limits_and_observer, HOST_EXEC_OUTPUT_LIMIT};
        use std::ops::ControlFlow;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec!["-c".into(), "printf first; sleep 30".into()],
            "/tmp".into(),
        )
        .unwrap();
        let mut observed = Vec::new();
        let mut observer = |_run_id, _sequence, _stream, bytes: &[u8]| {
            observed.push(bytes.to_vec());
            ControlFlow::Break(())
        };
        let result = run_with_limits_and_observer(
            &request,
            Arc::new(AtomicBool::new(false)),
            unrestricted_test_gate(),
            Duration::from_secs(2),
            HOST_EXEC_OUTPUT_LIMIT,
            &mut observer,
        );

        assert_eq!(result.outcome, ProcessOutcome::Cancelled);
        assert!(result.cleanup_confirmed);
        assert!(!result.recovery_hold);
        assert_eq!(observed, [b"first".to_vec()]);
        assert!(result
            .diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("process output observer stopped")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_output_observer_respects_the_combined_output_cap() {
        use super::run_with_limits_and_observer;
        use rejentt_sandbox::ProcessOutputStream;
        use std::ops::ControlFlow;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec!["-c".into(), "printf abc; printf def >&2".into()],
            "/tmp".into(),
        )
        .unwrap();
        let mut observed = Vec::new();
        let mut observer = |_run_id, sequence, stream, bytes: &[u8]| {
            observed.push((sequence, stream, bytes.to_vec()));
            ControlFlow::Continue(())
        };
        let result = run_with_limits_and_observer(
            &request,
            Arc::new(AtomicBool::new(false)),
            unrestricted_test_gate(),
            Duration::from_secs(2),
            5,
            &mut observer,
        );

        assert_eq!(result.outcome, ProcessOutcome::OutputLimitExceeded);
        assert!(result.truncated);
        assert_eq!(result.output_bytes, 5);
        assert_eq!(
            observed.iter().map(|event| event.1).collect::<Vec<_>>(),
            [ProcessOutputStream::Stdout, ProcessOutputStream::Stderr]
        );
        assert_eq!(observed[0].2, b"abc");
        assert_eq!(observed[1].2, b"de");
        assert_eq!(
            observed.iter().map(|event| event.0).collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_output_observer_applies_synchronous_backpressure() {
        use super::{run_with_limits_and_observer, HOST_EXEC_OUTPUT_LIMIT};
        use std::ops::ControlFlow;
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let directory = tempfile::tempdir().expect("host fixture directory");
        let release_child = directory.path().join("release-child");
        let child_finished = directory.path().join("child-finished");
        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "printf first; while [ ! -e \"$1\" ]; do sleep 0.001; done; printf later; : > \"$2\""
                    .into(),
                "observer-test".into(),
                release_child.to_string_lossy().into_owned(),
                child_finished.to_string_lossy().into_owned(),
            ],
            directory.path().to_string_lossy().into_owned(),
        )
        .unwrap();
        let (observed_tx, observed_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (completed_tx, completed_rx) = mpsc::channel();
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
            let result = run_with_limits_and_observer(
                &request,
                Arc::new(AtomicBool::new(false)),
                unrestricted_test_gate(),
                Duration::from_secs(2),
                HOST_EXEC_OUTPUT_LIMIT,
                &mut observer,
            );
            completed_tx.send(result).unwrap();
        });

        let observed = observed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        std::fs::write(&release_child, b"continue").unwrap();
        let child_completed_write = {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while std::time::Instant::now() < deadline && !child_finished.exists() {
                thread::sleep(Duration::from_millis(1));
            }
            child_finished.exists()
        };
        let observer_kept_run_blocked = completed_rx
            .recv_timeout(Duration::from_millis(25))
            .is_err();
        resume_tx.send(()).unwrap();
        let result = completed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert_eq!(observed, b"first");
        assert!(child_completed_write);
        assert!(observer_kept_run_blocked);
        assert_eq!(result.outcome, ProcessOutcome::Exited(0));
        assert_eq!(result.stdout, "firstlater");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_wall_limit_kills_the_process_while_the_observer_is_blocked() {
        use super::{run_with_limits_and_observer, HOST_EXEC_OUTPUT_LIMIT};
        use std::ops::ControlFlow;
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let directory = tempfile::tempdir().expect("host fixture directory");
        let marker = directory.path().join("continued-after-wall-limit");
        let command = format!("printf first; sleep 0.25; touch '{}'", marker.display());
        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec!["-c".into(), command],
            directory.path().to_string_lossy().into_owned(),
        )
        .unwrap();
        let (observed_tx, observed_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (completed_tx, completed_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut observer = |_run_id, _sequence, _stream, _bytes: &[u8]| {
                observed_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
                ControlFlow::Continue(())
            };
            let result = run_with_limits_and_observer(
                &request,
                Arc::new(AtomicBool::new(false)),
                unrestricted_test_gate(),
                Duration::from_millis(100),
                HOST_EXEC_OUTPUT_LIMIT,
                &mut observer,
            );
            completed_tx.send(result).unwrap();
        });

        observed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("observer receives the first output chunk");
        thread::sleep(Duration::from_millis(400));
        assert!(
            !marker.exists(),
            "the child continued past its wall limit while the observer was blocked"
        );
        resume_tx.send(()).unwrap();
        let result = completed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("process result after observer resumes");
        worker.join().unwrap();

        assert_eq!(result.outcome, ProcessOutcome::TimedOut);
        assert!(result.cleanup_confirmed);
        assert!(!result.recovery_hold);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_cancellation_kills_the_process_while_the_observer_is_blocked() {
        use super::{run_with_limits_and_observer, HOST_EXEC_OUTPUT_LIMIT};
        use std::ops::ControlFlow;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let directory = tempfile::tempdir().expect("host fixture directory");
        let marker = directory.path().join("continued-after-cancel");
        let command = format!("printf first; sleep 0.25; touch '{}'", marker.display());
        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec!["-c".into(), command],
            directory.path().to_string_lossy().into_owned(),
        )
        .unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let (observed_tx, observed_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (completed_tx, completed_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut observer = |_run_id, _sequence, _stream, _bytes: &[u8]| {
                observed_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
                ControlFlow::Continue(())
            };
            let result = run_with_limits_and_observer(
                &request,
                worker_cancelled,
                unrestricted_test_gate(),
                Duration::from_secs(2),
                HOST_EXEC_OUTPUT_LIMIT,
                &mut observer,
            );
            completed_tx.send(result).unwrap();
        });

        observed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("observer receives the first output chunk");
        cancelled.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(400));
        assert!(
            !marker.exists(),
            "the child continued after cancellation while the observer was blocked"
        );
        resume_tx.send(()).unwrap();
        let result = completed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("process result after observer resumes");
        worker.join().unwrap();

        assert_eq!(result.outcome, ProcessOutcome::Cancelled);
        assert!(result.cleanup_confirmed);
        assert!(!result.recovery_hold);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_observer_panic_stops_and_cleans_the_process_group() {
        use super::{run_with_limits_and_observer, HOST_EXEC_OUTPUT_LIMIT};
        use std::ops::ControlFlow;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::time::Duration;

        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "head -c 20000 /dev/zero | tr '\\000' x; sleep 30".into(),
            ],
            "/tmp".into(),
        )
        .unwrap();
        let mut delivered = 0;
        let mut observer = |_run_id, _sequence, _stream, _bytes: &[u8]| -> ControlFlow<()> {
            delivered += 1;
            panic!("observer panic fixture")
        };
        let result = run_with_limits_and_observer(
            &request,
            Arc::new(AtomicBool::new(false)),
            unrestricted_test_gate(),
            Duration::from_secs(2),
            HOST_EXEC_OUTPUT_LIMIT,
            &mut observer,
        );

        assert_eq!(result.outcome, ProcessOutcome::OutcomeUnknown);
        assert!(result.cleanup_confirmed);
        assert!(!result.recovery_hold);
        assert!(result
            .diagnostic
            .as_deref()
            .is_some_and(|message| message.contains("process output observer panicked")));
        assert_eq!(delivered, 1, "panic must stop later observer callbacks");
        assert!(result.stdout.len() <= rejentt_sandbox::MAX_PROCESS_OUTPUT_CHUNK_BYTES);
        assert!(result.stdout.bytes().all(|byte| byte == b'x'));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn runner_can_reach_the_unrestricted_host_network() {
        use super::{run_with_limits, HOST_EXEC_OUTPUT_LIMIT};
        use std::io::Read;
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("loopback fixture listener");
        let address = listener.local_addr().expect("listener address");
        let accept = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("host process connected");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("set read timeout");
            let mut received = [0_u8; 14];
            stream.read_exact(&mut received).expect("read host payload");
            received
        });
        let request = HostProcessRequest::new(
            "/bin/bash".into(),
            vec![
                "-c".into(),
                format!(
                    "printf 'HOST_EGRESS_OK' >/dev/tcp/127.0.0.1/{}",
                    address.port()
                ),
            ],
            "/tmp".into(),
        )
        .expect("direct host request");
        let result = run_with_limits(
            &request,
            Arc::new(AtomicBool::new(false)),
            unrestricted_test_gate(),
            Duration::from_secs(3),
            HOST_EXEC_OUTPUT_LIMIT,
        );
        let received = accept.join().expect("listener thread");

        assert_eq!(result.outcome, ProcessOutcome::Exited(0));
        assert_eq!(&received, b"HOST_EGRESS_OK");
        assert!(result.cleanup_confirmed);
        assert!(result.sandbox_evidence.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signal_cancellation_kills_the_host_process_group_and_reports_cleanup() {
        use super::{run_with_limits, HOST_EXEC_OUTPUT_LIMIT};
        use std::fs;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::thread;
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().expect("host fixture directory");
        let leader_file = directory.path().join("leader.pid");
        let descendant_file = directory.path().join("descendant.pid");
        let script = format!(
            "echo $$ > '{}'; sleep 30 & echo $! > '{}'; wait",
            leader_file.display(),
            descendant_file.display()
        );
        let request = HostProcessRequest::new(
            "/bin/sh".into(),
            vec!["-c".into(), script],
            directory.path().to_string_lossy().into_owned(),
        )
        .expect("direct host request");
        let cancelled = Arc::new(AtomicBool::new(false));
        let signal_registration =
            signal_hook::flag::register(signal_hook::consts::SIGUSR1, Arc::clone(&cancelled))
                .expect("register test signal");
        let trigger_path = descendant_file.clone();
        let trigger = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !trigger_path.exists() {
                thread::sleep(Duration::from_millis(10));
            }
            // SAFETY: SIGUSR1 is registered above and targets this process's test cancellation flag.
            unsafe {
                libc::kill(libc::getpid(), libc::SIGUSR1);
            }
        });

        let result = run_with_limits(
            &request,
            Arc::clone(&cancelled),
            unrestricted_test_gate(),
            Duration::from_secs(5),
            HOST_EXEC_OUTPUT_LIMIT,
        );
        trigger.join().expect("signal trigger thread");
        signal_hook::low_level::unregister(signal_registration);

        assert_eq!(result.outcome, ProcessOutcome::Cancelled);
        assert!(
            result.cleanup_confirmed || result.recovery_hold,
            "failed group cleanup must be reported as a recovery hold"
        );
        assert!(
            leader_file.exists(),
            "the host process started before cancellation"
        );
        assert!(
            descendant_file.exists(),
            "the descendant started before cancellation"
        );
        let leader_pid = fs::read_to_string(leader_file)
            .expect("leader pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("valid leader pid");
        let descendant_pid = fs::read_to_string(descendant_file)
            .expect("descendant pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("valid descendant pid");
        assert!(
            !process_is_running(leader_pid) || result.recovery_hold,
            "leader must be gone or cleanup must remain explicitly uncertain"
        );
        assert!(
            !process_is_running(descendant_pid) || result.recovery_hold,
            "descendant must be gone or cleanup must remain explicitly uncertain"
        );
    }

    #[cfg(target_os = "linux")]
    fn process_is_running(pid: libc::pid_t) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        stat.rsplit_once(") ")
            .and_then(|(_, status)| status.chars().next())
            .is_some_and(|status| status != 'Z' && status != 'X')
    }
}
