//! Fixed, offline Cargo sandbox enforcement used by Rejentt's process Tool.
//!
//! The Product Tools layer owns authorization and passes a validated version 2 requirements
//! contract, captured directory handles, bounded effective limits, a test filter, and cancellation
//! state. The runner accepts only the exact fixed Cargo contract and does not consume caller paths
//! or environment values.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::ops::ControlFlow;
use std::process::{Child, Command};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use uuid::Uuid;

// This primitive does not enable a sandbox profile. Only the trusted runner
// will call it, with already-established lower and disposable mounts.
#[cfg(all(
    target_os = "linux",
    target_endian = "little",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
mod bounded_workspace;
#[cfg(all(
    target_os = "linux",
    target_endian = "little",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
#[doc(hidden)]
pub use bounded_workspace::copy_bounded_workspace;
#[doc(hidden)]
pub use runner_contract::WORKSPACE_TMPFS_BYTES;

pub use crate::managed_connect::{ManagedConnectPolicy, ManagedConnectPolicyError};

#[cfg(target_os = "linux")]
mod landlock;
mod managed_connect;
#[doc(hidden)]
pub mod runner_contract;
#[cfg(target_os = "linux")]
mod runner_handshake;
#[doc(hidden)]
pub mod runner_protocol;

/// Result of querying and applying the fixed filesystem-write restriction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LandlockSetupStatus {
    /// The kernel accepted the fixed write allowlist.
    Applied { abi: i32 },
    /// The kernel does not provide a supported Landlock ABI for this policy.
    Unavailable { abi: Option<i32> },
}

/// Apply the sandbox's fixed Landlock write policy from the dedicated in-sandbox runner.
///
/// A compatible ABI with any setup error is returned as `Err`; callers must not execute Cargo
/// after such an error. On non-Linux platforms Landlock is unavailable.
#[doc(hidden)]
pub fn apply_landlock_write_policy() -> io::Result<LandlockSetupStatus> {
    #[cfg(target_os = "linux")]
    {
        landlock::apply_fixed_write_policy()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(LandlockSetupStatus::Unavailable { abi: None })
    }
}

/// Apply the fixed bounded-copy workspace filesystem allowlist from the trusted runner.
#[doc(hidden)]
#[cfg(target_os = "linux")]
pub fn apply_bounded_workspace_landlock_policy() -> io::Result<LandlockSetupStatus> {
    landlock::apply_bounded_workspace_policy()
}

/// Entry point for the fixed, pinned Linux managed CONNECT helper executable.
#[doc(hidden)]
#[cfg(target_os = "linux")]
pub fn run_managed_connect_broker(hostname: &str, port: u16) -> io::Result<()> {
    managed_connect::run_broker_from_stdin(hostname, port)
}

/// Transfer the fixed runner's namespace-local loopback listener to its host-side broker.
#[doc(hidden)]
#[cfg(target_os = "linux")]
pub fn hand_managed_connect_listener(
    handoff_fd: std::os::fd::RawFd,
    listener: &std::net::TcpListener,
) -> io::Result<runner_protocol::BrokerReady> {
    managed_connect::hand_listener_to_broker(handoff_fd, listener)
}

/// A caller's choice about the optional filesystem-write restriction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LandlockRequirement {
    /// Do not run the helper or request Landlock evidence.
    Disabled,
    /// Run the helper and continue if the host kernel reports Landlock unavailable.
    Optional,
    /// Run the helper and refuse to start Cargo unless Landlock is applied.
    Required,
}

/// Identifies the payload pipe that produced a process-output chunk.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessOutputStream {
    Stdout,
    Stderr,
}

/// Receives one bounded process-output chunk synchronously while a run is supervised.
///
/// Returning `Break(())` or panicking stops further output delivery and asks
/// the supervisor to cancel the process. The callback runs inline with pipe
/// draining: a slow observer applies backpressure, and the runner does not
/// enqueue or retain additional output for it.
pub trait ProcessOutputObserver {
    fn on_output(&mut self, chunk: ProcessOutputChunk<'_>) -> ControlFlow<()>;
}

/// Correlation and payload for one observed process-output chunk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessOutputChunk<'a> {
    pub run_id: Uuid,
    pub sequence: u64,
    pub stream: ProcessOutputStream,
    pub bytes: &'a [u8],
}

/// Assigns sequence numbers and synchronously dispatches output for one run.
pub struct ProcessOutputDelivery<'a> {
    run_id: Uuid,
    next_sequence: u64,
    observer: Option<&'a mut dyn ProcessOutputObserver>,
    stopped: bool,
    observer_panicked: bool,
}

impl<'a> ProcessOutputDelivery<'a> {
    pub fn new(run_id: Uuid, observer: Option<&'a mut dyn ProcessOutputObserver>) -> Self {
        Self {
            run_id,
            next_sequence: 0,
            observer,
            stopped: false,
            observer_panicked: false,
        }
    }

    /// Reports whether a callback panicked while a chunk was being delivered.
    pub fn observer_panicked(&self) -> bool {
        self.observer_panicked
    }

    /// Delivers the next chunk inline and returns `Break` from a rejecting observer.
    pub fn deliver(
        &mut self,
        stream: ProcessOutputStream,
        bytes: &[u8],
    ) -> io::Result<ControlFlow<()>> {
        if bytes.len() > MAX_PROCESS_OUTPUT_CHUNK_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "process output chunk exceeds the fixed maximum",
            ));
        }
        if self.stopped {
            return Ok(ControlFlow::Break(()));
        }
        let Some(observer) = self.observer.as_deref_mut() else {
            return Ok(ControlFlow::Continue(()));
        };
        self.next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("process output sequence exhausted"))?;
        let chunk = ProcessOutputChunk {
            run_id: self.run_id,
            sequence: self.next_sequence,
            stream,
            bytes,
        };
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            observer.on_output(chunk)
        })) {
            Ok(result) => result,
            Err(_) => {
                self.observer_panicked = true;
                self.stopped = true;
                self.observer = None;
                return Err(io::Error::other("process output observer panicked"));
            }
        };
        if result.is_break() {
            self.stopped = true;
            self.observer = None;
        }
        Ok(result)
    }
}

pub(crate) struct DiscardProcessOutputObserver;

impl ProcessOutputObserver for DiscardProcessOutputObserver {
    fn on_output(&mut self, _chunk: ProcessOutputChunk<'_>) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

impl<F> ProcessOutputObserver for F
where
    F: FnMut(Uuid, u64, ProcessOutputStream, &[u8]) -> ControlFlow<()>,
{
    fn on_output(&mut self, chunk: ProcessOutputChunk<'_>) -> ControlFlow<()> {
        self(chunk.run_id, chunk.sequence, chunk.stream, chunk.bytes)
    }
}

#[cfg(target_os = "linux")]
mod runner_pin;
#[cfg(target_os = "linux")]
use runner_pin::SandboxRunnerPin;

const MAX_WALL_MILLIS: u64 = 300_000;
const MAX_CPU_USEC: u64 = 240_000_000;
const MAX_MEMORY_BYTES: u64 = 3 * 1024 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum raw payload offered to a process-output observer in one callback.
pub const MAX_PROCESS_OUTPUT_CHUNK_BYTES: usize = 8 * 1024;
const MAX_PROCESSES: u64 = 128;
const EXECUTION_REQUIREMENTS_VERSION: u32 = 2;
const MAX_PROFILE_ID_BYTES: usize = 64;
const MAX_ARGUMENT_BYTES: usize = 256;
const MAX_ARGUMENTS: usize = 16;
const MAX_ENVIRONMENT_NAMES: usize = 16;

const FIXED_CARGO_ENVIRONMENT_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "CARGO_HOME",
    "CARGO_BUILD_JOBS",
    "CARGO_PROFILE_DEV_DEBUG",
    "CARGO_PROFILE_TEST_DEBUG",
    "CARGO_INCREMENTAL",
    "CARGO_TARGET_DIR",
    "RUSTC",
    "LANG",
    "PWD",
];
/// The values actually installed by the fixed offline Cargo sandbox, in launch order.
pub const OFFLINE_CARGO_TEST_ENVIRONMENT: &[(&str, &str)] = &[
    ("PATH", "/toolchain/bin:/usr/bin:/bin"),
    ("HOME", runner_contract::OFFLINE_CARGO_HOME),
    ("TMPDIR", runner_contract::OFFLINE_CARGO_TMPDIR),
    ("CARGO_HOME", runner_contract::OFFLINE_CARGO_HOME),
    ("CARGO_BUILD_JOBS", "1"),
    ("CARGO_PROFILE_DEV_DEBUG", "0"),
    ("CARGO_PROFILE_TEST_DEBUG", "0"),
    ("CARGO_INCREMENTAL", "0"),
    (
        "CARGO_TARGET_DIR",
        runner_contract::OFFLINE_CARGO_TARGET_DIR,
    ),
    ("RUSTC", "/toolchain/bin/rustc"),
    ("LANG", "C"),
    // Bubblewrap sets PWD after applying --chdir, even after --clearenv.
    ("PWD", "/workspace"),
];
const FIXED_CARGO_PROFILE_LIMITS: ProfileLimits = ProfileLimits {
    wall_secs: 180,
    cpu_ms: 120_000,
    memory_bytes: MAX_MEMORY_BYTES,
    output_bytes: MAX_OUTPUT_BYTES,
    processes: MAX_PROCESSES,
};
const READ_ONLY_EXEC_PROFILE_ID: &str = runner_contract::READ_ONLY_EXEC_PROFILE_ID;
const READ_ONLY_EXEC_PROFILE_LIMITS: ProfileLimits = ProfileLimits {
    wall_secs: 90,
    cpu_ms: 60_000,
    memory_bytes: 1536 * 1024 * 1024,
    output_bytes: 128 * 1024,
    processes: 64,
};

/// Resource ceilings expressed as seconds, milliseconds, and bytes at profile-definition time.
///
/// These are ceilings, not the effective limits for one run. Convert to [`RunLimits`] with
/// checked arithmetic before dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProfileLimits {
    pub wall_secs: u64,
    pub cpu_ms: u64,
    pub memory_bytes: u64,
    pub output_bytes: usize,
    pub processes: u64,
}

impl ProfileLimits {
    /// Convert this profile ceiling to its corresponding effective runner limits.
    pub fn to_run_limits(self) -> Result<RunLimits, &'static str> {
        let wall_millis = self
            .wall_secs
            .checked_mul(1_000)
            .ok_or("profile wall-seconds conversion overflow")?;
        let cpu_budget_usec = self
            .cpu_ms
            .checked_mul(1_000)
            .ok_or("profile CPU-milliseconds conversion overflow")?;
        RunLimits::new(
            wall_millis,
            cpu_budget_usec,
            self.memory_bytes,
            self.output_bytes,
            self.processes,
        )
    }
}

/// Closed executable identities accepted by process profiles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxExecutable {
    Cargo,
    Rustc,
}

impl SandboxExecutable {
    #[cfg(target_os = "linux")]
    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Cargo => "/toolchain/bin/cargo",
            Self::Rustc => "/toolchain/bin/rustc",
        }
    }
}

/// Logical host-captured directory roles. These identifiers never contain host paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinnedResourceId {
    Workspace,
    Toolchain,
    CargoRegistry,
}

/// Access requested for one pinned resource role.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinnedResourceAccess {
    ReadOnly,
    ReadWrite,
}

/// One logical resource role and its requested access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PinnedResourceRequirement {
    pub id: PinnedResourceId,
    pub access: PinnedResourceAccess,
}

/// Network policy category requested by an execution contract.
///
/// These categories are independent of the filesystem and syscall requirements.
/// [`NetworkRequirement::DenyAll`] and [`NetworkRequirement::IsolatedLoopback`] are supported by
/// distinct fixed profiles. The remaining variants describe future policies; they do not configure
/// networking, grant authorization, or establish runtime enforcement. The sandbox rejects them
/// before backend setup or payload launch until an OS-enforced implementation and authorization
/// contract exist.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkRequirement {
    /// Deny sandbox network access.
    DenyAll,
    /// Confine networking to loopback inside the sandbox, isolated from host loopback.
    IsolatedLoopback,
    /// Permit only explicitly scoped LAN access.
    ScopedLan,
    /// Permit only explicitly restricted outbound connections.
    RestrictedEgress,
    /// Request broadly enabled network access, subject to explicit authorization.
    ///
    /// This category alone grants nothing and does not bypass filesystem or syscall controls.
    BroadEgress,
}

/// Fixed syscall policy supported by the execution contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyscallRequirement {
    OfflineCargoTestV1,
    OfflineReadOnlyExecV1,
    IsolatedLoopbackReadOnlyExecV1,
    ManagedConnectReadOnlyExecV1,
}

/// Process-session behavior supported by the execution contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessTreeRequirement {
    EphemeralTree,
}

/// Host-selected workspace access. Neither variant permits writing to the host workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceRequirement {
    /// Payload sees the pinned source mounted read-only.
    ReadOnly,
    /// Payload may write only to a bounded, disposable copy; source stays read-only.
    BoundedCopyV1,
}

/// Validation errors for a bounded host-owned execution requirements contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionRequirementsError {
    UnsupportedVersion,
    InvalidProfileId,
    InvalidArguments,
    InvalidWorkingDirectory,
    InvalidResources,
    InvalidEnvironmentNames,
    InvalidLimits,
}

/// A versioned, immutable execution requirements contract.
///
/// Its private fields prevent caller-built launch authority. Requirements describe what the
/// host-owned process profile requests; they are not sandbox result evidence and do not prove
/// that a backend applied or behaviorally enforced any control.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedExecutionRequirements {
    version: u32,
    profile_id: String,
    executable: SandboxExecutable,
    arguments: Vec<String>,
    working_directory: String,
    resources: Vec<PinnedResourceRequirement>,
    environment_names: Vec<String>,
    profile_limits: ProfileLimits,
    network: NetworkRequirement,
    managed_connect: Option<ManagedConnectPolicy>,
    workspace: WorkspaceRequirement,
    syscall: SyscallRequirement,
    process_tree: ProcessTreeRequirement,
}

impl ValidatedExecutionRequirements {
    /// Construct a bounded contract for a host-owned profile. The sandbox runner still accepts
    /// only the exact `offline_cargo_test` contract returned by its profile adapter.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        version: u32,
        profile_id: impl Into<String>,
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
        resources: Vec<PinnedResourceRequirement>,
        environment_names: Vec<String>,
        profile_limits: ProfileLimits,
        network: NetworkRequirement,
        syscall: SyscallRequirement,
        process_tree: ProcessTreeRequirement,
    ) -> Result<Self, ExecutionRequirementsError> {
        let requirements = Self {
            version,
            profile_id: profile_id.into(),
            executable,
            arguments,
            working_directory: working_directory.into(),
            resources,
            environment_names,
            profile_limits,
            network,
            managed_connect: None,
            workspace: WorkspaceRequirement::ReadOnly,
            syscall,
            process_tree,
        };
        requirements.validate()?;
        Ok(requirements)
    }

    /// The fixed requirements used by the offline Cargo test profile.
    pub fn offline_cargo_test() -> Self {
        Self::new(
            EXECUTION_REQUIREMENTS_VERSION,
            "offline_cargo_test",
            SandboxExecutable::Cargo,
            runner_contract::FIXED_CARGO_ARGUMENTS
                .iter()
                .map(|argument| (*argument).to_owned())
                .collect(),
            ".",
            fixed_resource_requirements(),
            FIXED_CARGO_ENVIRONMENT_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            FIXED_CARGO_PROFILE_LIMITS,
            NetworkRequirement::DenyAll,
            SyscallRequirement::OfflineCargoTestV1,
            ProcessTreeRequirement::EphemeralTree,
        )
        .expect("fixed offline Cargo requirements are valid")
    }

    /// Build the bounded direct-argv profile for the pinned Cargo or rustc executable.
    ///
    /// This profile accepts model-selected arguments only as a direct argv vector. It never
    /// interprets them as shell text. The sandbox still owns the executable path, environment,
    /// mounts, network namespace, syscall policy, and resource limits.
    pub fn offline_read_only_exec_v1(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
    ) -> Result<Self, ExecutionRequirementsError> {
        Self::new(
            EXECUTION_REQUIREMENTS_VERSION,
            READ_ONLY_EXEC_PROFILE_ID,
            executable,
            arguments,
            working_directory,
            fixed_resource_requirements(),
            FIXED_CARGO_ENVIRONMENT_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            READ_ONLY_EXEC_PROFILE_LIMITS,
            NetworkRequirement::DenyAll,
            SyscallRequirement::OfflineReadOnlyExecV1,
            ProcessTreeRequirement::EphemeralTree,
        )
    }

    /// Construct the exact host-owned offline temporary-workspace contract. This describes
    /// required isolation; it does not authorize or enable a launch.
    pub fn offline_bounded_copy_exec_v1(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
    ) -> Result<Self, ExecutionRequirementsError> {
        // Reuse the offline direct-argv validation, ceilings, environment and pinned roles.
        // Filesystem access is distinct from the syscall/network presets.
        let mut requirements =
            Self::offline_read_only_exec_v1(executable, arguments, working_directory)?;
        requirements.profile_id = runner_contract::BOUNDED_COPY_EXEC_PROFILE_ID.to_owned();
        requirements.workspace = WorkspaceRequirement::BoundedCopyV1;
        Ok(requirements)
    }

    /// Build direct argv for the pinned Cargo or rustc executable with isolated loopback only.
    pub fn isolated_loopback_read_only_exec_v1(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
    ) -> Result<Self, ExecutionRequirementsError> {
        Self::new(
            EXECUTION_REQUIREMENTS_VERSION,
            runner_contract::ISOLATED_LOOPBACK_READ_ONLY_EXEC_PROFILE_ID,
            executable,
            arguments,
            working_directory,
            fixed_resource_requirements(),
            FIXED_CARGO_ENVIRONMENT_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            READ_ONLY_EXEC_PROFILE_LIMITS,
            NetworkRequirement::IsolatedLoopback,
            SyscallRequirement::IsolatedLoopbackReadOnlyExecV1,
            ProcessTreeRequirement::EphemeralTree,
        )
    }

    /// Build direct argv with one exact host-and-port managed CONNECT route.
    pub fn restricted_egress_read_only_exec_v1(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
        managed_connect: ManagedConnectPolicy,
    ) -> Result<Self, ExecutionRequirementsError> {
        let mut requirements = Self::new(
            EXECUTION_REQUIREMENTS_VERSION,
            runner_contract::RESTRICTED_EGRESS_READ_ONLY_EXEC_PROFILE_ID,
            executable,
            arguments,
            working_directory,
            fixed_resource_requirements(),
            FIXED_CARGO_ENVIRONMENT_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            READ_ONLY_EXEC_PROFILE_LIMITS,
            NetworkRequirement::RestrictedEgress,
            SyscallRequirement::ManagedConnectReadOnlyExecV1,
            ProcessTreeRequirement::EphemeralTree,
        )?;
        requirements.managed_connect = Some(managed_connect);
        Ok(requirements)
    }

    fn validate(&self) -> Result<(), ExecutionRequirementsError> {
        if self.version != EXECUTION_REQUIREMENTS_VERSION {
            return Err(ExecutionRequirementsError::UnsupportedVersion);
        }
        if self.profile_id.is_empty()
            || self.profile_id.len() > MAX_PROFILE_ID_BYTES
            || !self
                .profile_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(ExecutionRequirementsError::InvalidProfileId);
        }
        let arguments_valid = if self.is_read_only_exec_v1() {
            runner_contract::is_valid_read_only_exec_arguments(&self.arguments)
        } else {
            !self.arguments.is_empty()
                && self.arguments.len() <= MAX_ARGUMENTS
                && self.arguments.iter().all(|argument| {
                    !argument.is_empty()
                        && argument.len() <= MAX_ARGUMENT_BYTES
                        && argument.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(
                                    byte,
                                    b'.' | b'_' | b'-' | b'/' | b':' | b'=' | b',' | b'@' | b'+'
                                )
                        })
                })
        };
        if !arguments_valid {
            return Err(ExecutionRequirementsError::InvalidArguments);
        }
        if !valid_workspace_relative_path(&self.working_directory) {
            return Err(ExecutionRequirementsError::InvalidWorkingDirectory);
        }
        if self.resources.is_empty()
            || self.resources.len() > 3
            || self.resources.iter().enumerate().any(|(index, resource)| {
                self.resources[..index]
                    .iter()
                    .any(|previous| previous.id == resource.id)
            })
        {
            return Err(ExecutionRequirementsError::InvalidResources);
        }
        if self.environment_names.is_empty()
            || self.environment_names.len() > MAX_ENVIRONMENT_NAMES
            || self
                .environment_names
                .iter()
                .enumerate()
                .any(|(index, name)| {
                    !FIXED_CARGO_ENVIRONMENT_NAMES.contains(&name.as_str())
                        || self.environment_names[..index].contains(name)
                })
        {
            return Err(ExecutionRequirementsError::InvalidEnvironmentNames);
        }
        if self.profile_limits.to_run_limits().is_err() {
            return Err(ExecutionRequirementsError::InvalidLimits);
        }
        Ok(())
    }

    /// Contract schema version.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Host-owned profile identifier.
    pub fn profile_id(&self) -> &str {
        &self.profile_id
    }

    /// Closed executable identity.
    pub fn executable(&self) -> SandboxExecutable {
        self.executable
    }

    /// Fixed argv prefix. Test filters are validated and appended separately.
    pub fn arguments(&self) -> &[String] {
        &self.arguments
    }

    /// Workspace-relative working directory.
    pub fn working_directory(&self) -> &str {
        &self.working_directory
    }

    /// Logical host-captured resource roles and requested access.
    pub fn resources(&self) -> &[PinnedResourceRequirement] {
        &self.resources
    }

    /// Environment names only; this contract contains no caller-supplied values.
    pub fn environment_names(&self) -> &[String] {
        &self.environment_names
    }

    /// Hard profile ceilings, separate from one run's effective limits.
    pub fn profile_limits(&self) -> ProfileLimits {
        self.profile_limits
    }

    /// Requested network policy.
    pub fn network(&self) -> NetworkRequirement {
        self.network
    }

    /// Exact managed CONNECT target for the restricted-egress profile, if selected.
    pub fn managed_connect(&self) -> Option<&ManagedConnectPolicy> {
        self.managed_connect.as_ref()
    }

    /// Workspace access required by the host-owned profile.
    pub fn workspace(&self) -> WorkspaceRequirement {
        self.workspace
    }

    /// Requested host syscall policy.
    pub fn syscall(&self) -> SyscallRequirement {
        self.syscall
    }

    /// Requested process-tree lifetime policy.
    pub fn process_tree(&self) -> ProcessTreeRequirement {
        self.process_tree
    }

    fn is_fixed_offline_cargo_test(&self) -> bool {
        self == &Self::offline_cargo_test()
    }

    fn is_offline_read_only_exec_v1(&self) -> bool {
        self.version == EXECUTION_REQUIREMENTS_VERSION
            && self.profile_id == READ_ONLY_EXEC_PROFILE_ID
            && matches!(
                self.executable,
                SandboxExecutable::Cargo | SandboxExecutable::Rustc
            )
    }

    fn is_isolated_loopback_read_only_exec_v1(&self) -> bool {
        self.version == EXECUTION_REQUIREMENTS_VERSION
            && self.profile_id == runner_contract::ISOLATED_LOOPBACK_READ_ONLY_EXEC_PROFILE_ID
            && matches!(
                self.executable,
                SandboxExecutable::Cargo | SandboxExecutable::Rustc
            )
    }

    fn is_managed_connect_read_only_exec_v1(&self) -> bool {
        self.version == EXECUTION_REQUIREMENTS_VERSION
            && self.profile_id == runner_contract::RESTRICTED_EGRESS_READ_ONLY_EXEC_PROFILE_ID
            && matches!(
                self.executable,
                SandboxExecutable::Cargo | SandboxExecutable::Rustc
            )
            && self.managed_connect.is_some()
    }

    fn is_read_only_exec_v1(&self) -> bool {
        self.is_offline_read_only_exec_v1()
            || self.is_isolated_loopback_read_only_exec_v1()
            || self.is_managed_connect_read_only_exec_v1()
    }

    /// Whether this is the fixed direct-argv isolated-loopback profile.
    pub fn uses_isolated_loopback(&self) -> bool {
        self.is_isolated_loopback_read_only_exec_v1()
            && self.network == NetworkRequirement::IsolatedLoopback
    }

    /// Whether this is the fixed exact-host-and-port managed CONNECT profile.
    pub fn uses_managed_connect(&self) -> bool {
        self.is_managed_connect_read_only_exec_v1()
            && self.network == NetworkRequirement::RestrictedEgress
            && self.syscall == SyscallRequirement::ManagedConnectReadOnlyExecV1
    }

    fn has_supported_shape(&self) -> bool {
        // The temporary workspace contract remains inert until the exact backend is wired.
        if self.workspace != WorkspaceRequirement::ReadOnly {
            return false;
        }
        if self.is_fixed_offline_cargo_test() {
            return true;
        }
        self.is_read_only_exec_v1()
            && runner_contract::is_valid_read_only_exec_arguments(&self.arguments)
            && valid_workspace_relative_path(&self.working_directory)
            && self.resources == fixed_resource_requirements()
            && self.environment_names
                == FIXED_CARGO_ENVIRONMENT_NAMES
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect::<Vec<_>>()
            && self.profile_limits == READ_ONLY_EXEC_PROFILE_LIMITS
            && ((self.profile_id == READ_ONLY_EXEC_PROFILE_ID
                && self.network == NetworkRequirement::DenyAll
                && self.syscall == SyscallRequirement::OfflineReadOnlyExecV1
                && self.managed_connect.is_none())
                || (self.profile_id
                    == runner_contract::ISOLATED_LOOPBACK_READ_ONLY_EXEC_PROFILE_ID
                    && self.network == NetworkRequirement::IsolatedLoopback
                    && self.syscall == SyscallRequirement::IsolatedLoopbackReadOnlyExecV1
                    && self.managed_connect.is_none())
                || (self.profile_id
                    == runner_contract::RESTRICTED_EGRESS_READ_ONLY_EXEC_PROFILE_ID
                    && self.network == NetworkRequirement::RestrictedEgress
                    && self.syscall == SyscallRequirement::ManagedConnectReadOnlyExecV1
                    && self.managed_connect.is_some()))
            && self.process_tree == ProcessTreeRequirement::EphemeralTree
    }
}

/// A bounded direct-argv request for one pinned Cargo or rustc executable.
///
/// The request contains no executable path, shell text, environment, or sandbox settings. The
/// host profile resolves the executable identity and constructs every execution requirement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OfflineReadOnlyExecRequest {
    requirements: ValidatedExecutionRequirements,
}

impl OfflineReadOnlyExecRequest {
    /// Validate a direct argv request under the versioned offline/read-only profile.
    pub fn new(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
    ) -> Result<Self, ExecutionRequirementsError> {
        Self::new_with_network(
            executable,
            arguments,
            working_directory.into(),
            NetworkRequirement::DenyAll,
        )
    }

    /// Validate a direct argv request that may connect only to namespace-local loopback.
    pub fn new_isolated_loopback(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
    ) -> Result<Self, ExecutionRequirementsError> {
        Self::new_with_network(
            executable,
            arguments,
            working_directory.into(),
            NetworkRequirement::IsolatedLoopback,
        )
    }

    /// Validate a direct argv request with one exact hostname and TCP port routed through a
    /// host-managed CONNECT bridge. The returned request is inert until the existing process
    /// authorization gate approves its exact intent.
    pub fn new_managed_connect(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
        hostname: &str,
        port: u16,
    ) -> Result<Self, ExecutionRequirementsError> {
        let policy = ManagedConnectPolicy::new(hostname, port)
            .map_err(|_| ExecutionRequirementsError::InvalidProfileId)?;
        let requirements = ValidatedExecutionRequirements::restricted_egress_read_only_exec_v1(
            executable,
            arguments,
            working_directory,
            policy,
        )?;
        Ok(Self { requirements })
    }

    fn new_with_network(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: String,
        network: NetworkRequirement,
    ) -> Result<Self, ExecutionRequirementsError> {
        let requirements =
            validated_read_only_requirements(network, executable, arguments, working_directory)?;
        Ok(Self { requirements })
    }

    /// Closed host-owned executable identity.
    pub fn executable(&self) -> SandboxExecutable {
        self.requirements.executable()
    }

    /// Ordered direct arguments, with no shell parsing or expansion.
    pub fn arguments(&self) -> &[String] {
        self.requirements.arguments()
    }

    /// Workspace-relative working directory.
    pub fn working_directory(&self) -> &str {
        self.requirements.working_directory()
    }

    /// Requested fixed network scope for this host-owned profile.
    pub fn network(&self) -> NetworkRequirement {
        self.requirements.network()
    }

    /// Exact host and port for the managed CONNECT route.
    pub fn managed_connect(&self) -> Option<&ManagedConnectPolicy> {
        self.requirements.managed_connect()
    }

    /// Build the immutable requirements contract checked by the sandbox boundary.
    pub fn requirements(&self) -> ValidatedExecutionRequirements {
        self.requirements.clone()
    }
}

/// An exact, offline argv request for the disposable workspace profile. Unlike the read-only
/// request type, this requires a separately selected mode and a matching one-shot approval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OfflineBoundedWorkspaceExecRequest(ValidatedExecutionRequirements);

impl OfflineBoundedWorkspaceExecRequest {
    /// Specify the closed executable, bounded argv and workspace-relative working directory.
    /// No caller-supplied mount, network, resource limits or filesystem settings are accepted.
    pub fn new(
        executable: SandboxExecutable,
        arguments: Vec<String>,
        working_directory: impl Into<String>,
    ) -> Result<Self, ExecutionRequirementsError> {
        ValidatedExecutionRequirements::offline_bounded_copy_exec_v1(
            executable,
            arguments,
            working_directory,
        )
        .map(Self)
    }

    /// Immutable, host-defined requirements for this exact request.
    pub fn requirements(&self) -> &ValidatedExecutionRequirements {
        &self.0
    }
}

fn validated_read_only_requirements(
    network: NetworkRequirement,
    executable: SandboxExecutable,
    arguments: Vec<String>,
    working_directory: String,
) -> Result<ValidatedExecutionRequirements, ExecutionRequirementsError> {
    match network {
        NetworkRequirement::DenyAll => ValidatedExecutionRequirements::offline_read_only_exec_v1(
            executable,
            arguments,
            working_directory,
        ),
        NetworkRequirement::IsolatedLoopback => {
            ValidatedExecutionRequirements::isolated_loopback_read_only_exec_v1(
                executable,
                arguments,
                working_directory,
            )
        }
        NetworkRequirement::RestrictedEgress => Err(ExecutionRequirementsError::InvalidProfileId),
        _ => Err(ExecutionRequirementsError::InvalidProfileId),
    }
}

fn fixed_resource_requirements() -> Vec<PinnedResourceRequirement> {
    [
        PinnedResourceId::Workspace,
        PinnedResourceId::Toolchain,
        PinnedResourceId::CargoRegistry,
    ]
    .into_iter()
    .map(|id| PinnedResourceRequirement {
        id,
        access: PinnedResourceAccess::ReadOnly,
    })
    .collect()
}

fn valid_workspace_relative_path(value: &str) -> bool {
    runner_contract::is_valid_workspace_relative_path(value)
}

#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod sandbox;
#[cfg(target_os = "linux")]
mod seccomp;
#[cfg(not(target_os = "linux"))]
mod unsupported;

/// A finite set of hard bounds. The runner validates these against its own fixed ceilings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunLimits {
    pub wall_millis: u64,
    pub cpu_budget_usec: u64,
    pub memory_bytes: u64,
    pub output_bytes: usize,
    pub processes: u64,
}

impl RunLimits {
    /// The fixed Product offline Cargo test profile limits.
    pub fn offline_cargo_test() -> Self {
        Self::new(
            180_000,
            120_000_000,
            3 * 1024 * 1024 * 1024,
            256 * 1024,
            128,
        )
        .expect("fixed offline Cargo limits are within the sandbox ceilings")
    }

    /// Construct limits within the runner's fixed upper bounds.
    pub fn new(
        wall_millis: u64,
        cpu_budget_usec: u64,
        memory_bytes: u64,
        output_bytes: usize,
        processes: u64,
    ) -> Result<Self, &'static str> {
        let limits = Self {
            wall_millis,
            cpu_budget_usec,
            memory_bytes,
            output_bytes,
            processes,
        };
        if wall_millis == 0
            || wall_millis > MAX_WALL_MILLIS
            || cpu_budget_usec == 0
            || cpu_budget_usec > MAX_CPU_USEC
            || memory_bytes == 0
            || memory_bytes > MAX_MEMORY_BYTES
            || output_bytes == 0
            || output_bytes > MAX_OUTPUT_BYTES
            || processes == 0
            || processes > MAX_PROCESSES
        {
            return Err("offline Cargo limits exceed the fixed sandbox bounds");
        }
        Ok(limits)
    }

    /// Ensure one effective run is non-zero, within runner bounds, and below its profile ceiling.
    pub fn validate_against(self, ceiling: ProfileLimits) -> Result<(), &'static str> {
        let effective = Self::new(
            self.wall_millis,
            self.cpu_budget_usec,
            self.memory_bytes,
            self.output_bytes,
            self.processes,
        )?;
        let ceiling = ceiling.to_run_limits()?;
        if effective.wall_millis > ceiling.wall_millis
            || effective.cpu_budget_usec > ceiling.cpu_budget_usec
            || effective.memory_bytes > ceiling.memory_bytes
            || effective.output_bytes > ceiling.output_bytes
            || effective.processes > ceiling.processes
        {
            return Err("effective limits exceed the profile ceiling");
        }
        Ok(())
    }
}

/// Captured directory descriptors for the authorized workspace and trusted offline runtime.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
pub struct DirectoryDescriptors {
    workspace: File,
    toolchain: File,
    registry: File,
    workspace_cwd: Option<File>,
}

impl DirectoryDescriptors {
    /// Transfer ownership of already captured directory descriptors into the runner.
    pub fn new(workspace: File, toolchain: File, registry: File) -> Self {
        Self {
            workspace,
            toolchain,
            registry,
            workspace_cwd: None,
        }
    }

    /// Transfer captured descriptors plus a no-symlink workspace cwd for direct-argv execution.
    pub fn with_workspace_cwd(mut self, workspace_cwd: File) -> Self {
        self.workspace_cwd = Some(workspace_cwd);
        self
    }

    fn for_resource(&self, id: PinnedResourceId) -> &File {
        match id {
            PinnedResourceId::Workspace => &self.workspace,
            PinnedResourceId::Toolchain => &self.toolchain,
            PinnedResourceId::CargoRegistry => &self.registry,
        }
    }

    fn matches_requirements(&self, requirements: &ValidatedExecutionRequirements) -> bool {
        let needs_cwd_mount =
            runner_contract::is_read_only_exec_profile_id(requirements.profile_id())
                && requirements.working_directory() != ".";
        let cwd_matches = if needs_cwd_mount {
            self.workspace_cwd.as_ref().is_some_and(|directory| {
                directory.metadata().is_ok_and(|metadata| metadata.is_dir())
            })
        } else {
            self.workspace_cwd.is_none()
        };
        cwd_matches
            && requirements.resources().len() == 3
            && requirements.resources().iter().all(|resource| {
                resource.access == PinnedResourceAccess::ReadOnly
                    && self
                        .for_resource(resource.id)
                        .metadata()
                        .is_ok_and(|metadata| metadata.is_dir())
            })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn all_are_directories(&self) -> bool {
        [&self.workspace, &self.toolchain, &self.registry]
            .iter()
            .all(|directory| directory.metadata().is_ok_and(|metadata| metadata.is_dir()))
            && self.workspace_cwd.as_ref().is_none_or(|directory| {
                directory.metadata().is_ok_and(|metadata| metadata.is_dir())
            })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn workspace_cwd(&self) -> Option<&File> {
        self.workspace_cwd.as_ref()
    }
}

/// One bounded process request accepted by the existing sandbox runner.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct SandboxRunRequest {
    pub(crate) run_id: Uuid,
    pub(crate) directories: Option<DirectoryDescriptors>,
    pub(crate) landlock_requirement: LandlockRequirement,
    pub(crate) requirements: ValidatedExecutionRequirements,
    pub(crate) test_filter: Option<String>,
    pub(crate) limits: RunLimits,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) spawn_gate: Option<SpawnAuthorizationGate>,
    #[cfg(feature = "bounded-workspace-host-fixture")]
    pub(crate) bounded_workspace_host_fixture: bool,
}

/// The action supplied by Sandbox to start its already-constructed payload command.
pub type SpawnAction = Box<dyn FnOnce(Command) -> io::Result<Child>>;

/// Product-owned authority callback invoked at the final payload effect boundary.
pub type SpawnAuthorizationGate =
    Box<dyn FnOnce(Command, SpawnAction) -> Result<Child, SpawnGateError>>;

/// Distinguishes an authorization denial from a host spawn failure.
pub enum SpawnGateError {
    Denied,
    Spawn(io::Error),
}

impl SandboxRunRequest {
    /// Build a host-owned offline Cargo request using the fixed compatibility adapter.
    pub fn new(
        run_id: Uuid,
        directories: Option<DirectoryDescriptors>,
        test_filter: Option<String>,
        limits: RunLimits,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self::new_with_requirements(
            run_id,
            directories,
            test_filter,
            limits,
            cancelled,
            ValidatedExecutionRequirements::offline_cargo_test(),
        )
    }

    /// Build a request from a host-owned validated contract. The common runner boundary checks
    /// that it is the exact supported profile before platform dispatch or sandbox probing.
    pub fn new_with_requirements(
        run_id: Uuid,
        directories: Option<DirectoryDescriptors>,
        test_filter: Option<String>,
        limits: RunLimits,
        cancelled: Arc<AtomicBool>,
        requirements: ValidatedExecutionRequirements,
    ) -> Self {
        Self {
            run_id,
            directories,
            landlock_requirement: LandlockRequirement::Disabled,
            requirements,
            test_filter,
            limits,
            cancelled,
            spawn_gate: None,
            #[cfg(feature = "bounded-workspace-host-fixture")]
            bounded_workspace_host_fixture: false,
        }
    }

    /// Attach the Product-owned authorization callback for the final payload start.
    pub fn with_spawn_gate(mut self, gate: SpawnAuthorizationGate) -> Self {
        self.spawn_gate = Some(gate);
        self
    }

    /// Select whether the fixed sibling helper must apply filesystem-write confinement.
    ///
    /// This changes only the fixed offline Cargo profile. It accepts no executable, path, or
    /// descriptor; the sandbox resolves and pins its canonical sibling itself.
    pub fn with_landlock_requirement(mut self, requirement: LandlockRequirement) -> Self {
        self.landlock_requirement = requirement;
        self
    }

    /// Allow only the opt-in host fixture to exercise the exact staged profile.
    #[cfg(feature = "bounded-workspace-host-fixture")]
    #[doc(hidden)]
    pub fn with_bounded_workspace_host_fixture(mut self) -> Self {
        self.bounded_workspace_host_fixture = true;
        self
    }

    #[cfg(feature = "bounded-workspace-host-fixture")]
    fn allows_bounded_workspace_host_fixture(&self) -> bool {
        self.bounded_workspace_host_fixture
            && std::env::var_os("REJENTT_REAL_SANDBOX").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            && std::env::var_os("REJENTT_REAL_BOUNDED_WORKSPACE").as_deref()
                == Some(std::ffi::OsStr::new("1"))
            && self.requirements.workspace == WorkspaceRequirement::BoundedCopyV1
            && ValidatedExecutionRequirements::offline_bounded_copy_exec_v1(
                self.requirements.executable,
                self.requirements.arguments.clone(),
                &self.requirements.working_directory,
            )
            .as_ref()
                == Ok(&self.requirements)
    }

    fn validate(&self) -> Result<(), &'static str> {
        let mut supported = self.requirements.has_supported_shape();
        if self.requirements.workspace() == WorkspaceRequirement::BoundedCopyV1 {
            // No released Product path opts in. The fixture separately binds the exact shape.
            #[cfg(feature = "bounded-workspace-host-fixture")]
            {
                supported = self.allows_bounded_workspace_host_fixture();
            }
            #[cfg(not(feature = "bounded-workspace-host-fixture"))]
            {
                supported = false;
            }
        }
        if !supported {
            return Err("execution requirements do not match a supported profile");
        }
        if self.requirements.is_fixed_offline_cargo_test() {
            validate_test_filter(self.test_filter.as_deref())?;
        } else if self.test_filter.is_some()
            || self.landlock_requirement != LandlockRequirement::Required
        {
            return Err(
                if self.requirements.workspace() == WorkspaceRequirement::BoundedCopyV1 {
                    "bounded workspace exec requires direct argv and mandatory Landlock"
                } else {
                    "read-only exec requires direct argv and mandatory Landlock"
                },
            );
        }
        self.limits
            .validate_against(self.requirements.profile_limits())?;
        if self
            .directories
            .as_ref()
            .is_some_and(|directories| !directories.matches_requirements(&self.requirements))
        {
            return Err("captured directory roles do not match execution requirements");
        }
        Ok(())
    }
}

pub(crate) fn validate_test_filter(test_filter: Option<&str>) -> Result<(), &'static str> {
    let Some(test_filter) = test_filter else {
        return Ok(());
    };
    if !runner_contract::is_valid_test_filter(test_filter) {
        return Err("test_filter is invalid");
    }
    Ok(())
}

/// Sandbox execution state; it does not make authorization decisions for Product Tools.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxOutcome {
    Denied,
    InvalidTestFilter,
    SandboxUnavailable,
    SandboxSetupFailed,
    SpawnFailed,
    Exited(i32),
    Signaled(i32),
    TimedOut,
    Cancelled,
    ResourceLimitExceeded { resource: SandboxResource },
    OutputLimitExceeded,
    OutcomeUnknown,
}

/// Kernel resource limit observed by the supervisor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxResource {
    Cpu,
    Memory,
    Processes,
    FileSize,
}

/// Cgroup memory-event file used to calculate one run's counter deltas.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CgroupMemoryEventSource {
    /// Counters from `memory.events.local`, limited to this cgroup.
    Local,
    /// Counters from `memory.events`; its aggregation scope depends on cgroup mount options.
    MemoryEvents,
    /// A comparable before/after counter pair was unavailable.
    Unavailable,
}

/// Bounded per-run deltas from cgroup v2 memory event counters.
///
/// `None` means that the counter could not be compared, was absent, or was malformed. The source
/// identifies the file, not necessarily its hierarchy: the `memory_localevents` mount option can
/// make `memory.events` local-only. These counters are evidence only and do not prove which
/// process caused a signal or memory failure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CgroupMemoryEventEvidence {
    pub source: CgroupMemoryEventSource,
    pub max_delta: Option<u64>,
    pub oom_delta: Option<u64>,
    pub oom_kill_delta: Option<u64>,
    pub oom_group_kill_delta: Option<u64>,
}

impl CgroupMemoryEventEvidence {
    #[cfg(target_os = "linux")]
    pub(crate) const fn unavailable() -> Self {
        Self {
            source: CgroupMemoryEventSource::Unavailable,
            max_delta: None,
            oom_delta: None,
            oom_kill_delta: None,
            oom_group_kill_delta: None,
        }
    }
}

/// Identity of the runtime selected for one sandbox run.
///
/// Backend support is negotiated separately; this identity does not prove host setup succeeded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackend {
    Bubblewrap,
}

/// Typed controls used for backend negotiation and per-run sandbox evidence.
///
/// Backend support is queried independently from the evidence records that describe one run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxControl {
    SandboxRuntime,
    UserNamespace,
    PidNamespace,
    NetworkNamespace,
    IsolatedLoopbackNetwork,
    ManagedConnectProxy,
    ManagedBrokerSeccompFilter,
    ManagedBrokerNoFilesystemAccess,
    IpcNamespace,
    UtsNamespace,
    CgroupNamespace,
    SeccompFilter,
    LandlockFilesystemWrites,
    CapabilityDrop,
    ReadOnlySystemMounts,
    ReadOnlyWorkspace,
    BoundedWorkspaceSnapshot,
    ReadOnlyToolchain,
    ReadOnlyRegistry,
    TemporaryFilesystems,
    DeviceMount,
    ProcMount,
    ReadOnlyRoot,
    ClearedEnvironment,
    ProcessLifecycle,
    MemoryLimit,
    SwapLimit,
    ProcessLimit,
    CpuLimit,
    WallClockLimit,
    CgroupCleanup,
}

// Keep the shared fixed-profile controls separate from per-run evidence and backend support so a
// successful match cannot be mistaken for controls that were applied on the current host.
const OFFLINE_CARGO_REQUIRED_CONTROLS: [SandboxControl; 25] = [
    SandboxControl::SandboxRuntime,
    SandboxControl::UserNamespace,
    SandboxControl::PidNamespace,
    SandboxControl::NetworkNamespace,
    SandboxControl::IpcNamespace,
    SandboxControl::UtsNamespace,
    SandboxControl::CgroupNamespace,
    SandboxControl::SeccompFilter,
    SandboxControl::CapabilityDrop,
    SandboxControl::ReadOnlySystemMounts,
    SandboxControl::ReadOnlyWorkspace,
    SandboxControl::ReadOnlyToolchain,
    SandboxControl::ReadOnlyRegistry,
    SandboxControl::TemporaryFilesystems,
    SandboxControl::DeviceMount,
    SandboxControl::ProcMount,
    SandboxControl::ReadOnlyRoot,
    SandboxControl::ClearedEnvironment,
    SandboxControl::ProcessLifecycle,
    SandboxControl::MemoryLimit,
    SandboxControl::SwapLimit,
    SandboxControl::ProcessLimit,
    SandboxControl::CpuLimit,
    SandboxControl::WallClockLimit,
    SandboxControl::CgroupCleanup,
];

/// A backend declares the controls it can establish for the fixed profile.
///
/// Capabilities describe backend support only. Host prerequisites, setup success and runtime
/// enforcement remain separate checks performed by the selected backend and recorded as result
/// evidence.
pub(crate) trait SandboxExecutionBackend {
    fn identity(&self) -> Option<SandboxBackend>;

    /// Report implementation support only; this must not probe or change host state.
    fn supports_control(&self, control: SandboxControl) -> bool;

    fn run(
        &self,
        request: SandboxRunRequest,
        observer: &mut dyn ProcessOutputObserver,
    ) -> SandboxRunResult;
}

/// Evidence state for a requested control. `Observed` is reserved for a direct behavioral probe;
/// ordinary command readiness never produces it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxEvidenceStatus {
    Requested,
    Applied,
    Observed,
    Unavailable,
    Failed,
    Unknown,
}

/// One typed, bounded control record. The fixed enum prevents model or host text from becoming
/// control evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct SandboxControlEvidence {
    pub control: SandboxControl,
    pub status: SandboxEvidenceStatus,
}

/// Bounded setup evidence carried with one sandbox result.
///
/// The runner can emit at most one record for each fixed control variant. Its private fields and
/// lack of `Deserialize` keep external data from populating policy-facing evidence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SandboxIsolationEvidence {
    backend: Option<SandboxBackend>,
    controls: Vec<SandboxControlEvidence>,
}

impl SandboxIsolationEvidence {
    const MAX_CONTROL_RECORDS: usize = OFFLINE_CARGO_REQUIRED_CONTROLS.len() + 4;

    /// Create an empty evidence value for serialization and result construction.
    pub fn new(backend: Option<SandboxBackend>) -> Self {
        Self {
            backend,
            controls: Vec::new(),
        }
    }

    /// Selected backend identity, absent when this platform has no sandbox backend.
    pub fn backend(&self) -> Option<SandboxBackend> {
        self.backend
    }

    /// Fixed control records in the order they were requested.
    pub fn controls(&self) -> &[SandboxControlEvidence] {
        &self.controls
    }

    pub(crate) fn request(&mut self, control: SandboxControl) {
        if self.controls.iter().any(|record| record.control == control) {
            return;
        }
        if self.controls.len() < Self::MAX_CONTROL_RECORDS {
            self.controls.push(SandboxControlEvidence {
                control,
                status: SandboxEvidenceStatus::Requested,
            });
        }
    }

    pub(crate) fn unavailable(&mut self, control: SandboxControl) {
        if let Some(record) = self
            .controls
            .iter_mut()
            .find(|record| record.control == control)
        {
            record.status = SandboxEvidenceStatus::Unavailable;
        } else if self.controls.len() < Self::MAX_CONTROL_RECORDS {
            self.controls.push(SandboxControlEvidence {
                control,
                status: SandboxEvidenceStatus::Unavailable,
            });
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mark_applied(&mut self) {
        for record in &mut self.controls {
            if record.status == SandboxEvidenceStatus::Requested
                && !matches!(
                    record.control,
                    SandboxControl::LandlockFilesystemWrites
                        | SandboxControl::BoundedWorkspaceSnapshot
                        | SandboxControl::IsolatedLoopbackNetwork
                        | SandboxControl::ManagedConnectProxy
                        | SandboxControl::ManagedBrokerSeccompFilter
                        | SandboxControl::ManagedBrokerNoFilesystemAccess
                )
            {
                record.status = SandboxEvidenceStatus::Applied;
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn landlock_applied(&mut self) {
        self.set_status(
            SandboxControl::LandlockFilesystemWrites,
            SandboxEvidenceStatus::Applied,
        );
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn bounded_workspace_applied(&mut self) {
        self.set_status(
            SandboxControl::BoundedWorkspaceSnapshot,
            SandboxEvidenceStatus::Applied,
        );
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn landlock_unavailable(&mut self) {
        self.set_status(
            SandboxControl::LandlockFilesystemWrites,
            SandboxEvidenceStatus::Unavailable,
        );
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn runner_failed(&mut self) {
        // A generic runner failure may precede either verifier or Landlock setup.
        // The status frame does not identify which control failed.
        for record in &mut self.controls {
            if matches!(
                record.control,
                SandboxControl::LandlockFilesystemWrites
                    | SandboxControl::BoundedWorkspaceSnapshot
                    | SandboxControl::IsolatedLoopbackNetwork
                    | SandboxControl::ManagedConnectProxy
                    | SandboxControl::ManagedBrokerSeccompFilter
                    | SandboxControl::ManagedBrokerNoFilesystemAccess
            ) {
                record.status = SandboxEvidenceStatus::Unknown;
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn loopback_applied(&mut self) {
        if let Some(record) = self
            .controls
            .iter_mut()
            .find(|record| record.control == SandboxControl::IsolatedLoopbackNetwork)
        {
            record.status = SandboxEvidenceStatus::Applied;
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn managed_connect_applied(&mut self) {
        self.set_status(
            SandboxControl::ManagedConnectProxy,
            SandboxEvidenceStatus::Applied,
        );
        self.set_status(
            SandboxControl::ManagedBrokerSeccompFilter,
            SandboxEvidenceStatus::Applied,
        );
        self.set_status(
            SandboxControl::ManagedBrokerNoFilesystemAccess,
            SandboxEvidenceStatus::Applied,
        );
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn managed_connect_unavailable(&mut self) {
        self.set_status(
            SandboxControl::ManagedConnectProxy,
            SandboxEvidenceStatus::Unavailable,
        );
        self.set_status(
            SandboxControl::ManagedBrokerSeccompFilter,
            SandboxEvidenceStatus::Unavailable,
        );
        self.set_status(
            SandboxControl::ManagedBrokerNoFilesystemAccess,
            SandboxEvidenceStatus::Unavailable,
        );
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn managed_connect_failed(&mut self) {
        self.set_status(
            SandboxControl::ManagedConnectProxy,
            SandboxEvidenceStatus::Failed,
        );
    }

    #[cfg(target_os = "linux")]
    fn set_status(&mut self, control: SandboxControl, status: SandboxEvidenceStatus) {
        if let Some(record) = self
            .controls
            .iter_mut()
            .find(|record| record.control == control)
        {
            record.status = status;
        } else if self.controls.len() < Self::MAX_CONTROL_RECORDS {
            self.controls
                .push(SandboxControlEvidence { control, status });
        }
    }

    pub(crate) fn mark_unknown(&mut self) {
        self.transition_requested(SandboxEvidenceStatus::Unknown);
    }

    fn transition_requested(&mut self, status: SandboxEvidenceStatus) {
        for record in &mut self.controls {
            if record.status == SandboxEvidenceStatus::Requested {
                record.status = status;
            }
        }
    }
}

/// Data returned by the supervisor. Output stays as raw bytes until Product applies its policy.
#[derive(Debug)]
pub struct SandboxRunResult {
    pub run_id: Uuid,
    pub outcome: SandboxOutcome,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub diagnostic: Option<String>,
    pub cleanup_confirmed: bool,
    pub elapsed_ms: u64,
    pub output_bytes: usize,
    pub output_limit: usize,
    pub resource_events: Vec<SandboxResource>,
    /// Per-run cgroup memory event deltas captured before cleanup.
    pub memory_event_evidence: Option<CgroupMemoryEventEvidence>,
    pub recovery_hold: bool,
    pub test_evidence_available: bool,
    pub sandbox_evidence: Option<SandboxIsolationEvidence>,
}

impl SandboxRunResult {
    pub(crate) fn empty(run_id: Uuid, outcome: SandboxOutcome, output_limit: usize) -> Self {
        Self {
            run_id,
            outcome,
            stdout: Vec::new(),
            stderr: Vec::new(),
            truncated: false,
            diagnostic: None,
            cleanup_confirmed: true,
            elapsed_ms: 0,
            output_bytes: 0,
            output_limit,
            resource_events: Vec::new(),
            memory_event_evidence: None,
            recovery_hold: false,
            test_evidence_available: false,
            sandbox_evidence: None,
        }
    }
}

/// Execute one host-owned offline process profile through the single sandbox dispatcher.
pub fn run_process(request: SandboxRunRequest) -> SandboxRunResult {
    run_process_with_output_observer(request, &mut DiscardProcessOutputObserver)
}

/// Execute one process profile while synchronously observing bounded output chunks.
///
/// The observer receives only bytes retained under the request's combined output
/// limit. A `Break(())` response cancels the run and is returned as a non-success
/// result after process cleanup.
pub fn run_process_with_output_observer(
    request: SandboxRunRequest,
    observer: &mut dyn ProcessOutputObserver,
) -> SandboxRunResult {
    run_offline_cargo_with_backend_and_output_observer(request, selected_backend(), observer)
}

/// Compatibility entry point for the original fixed offline Cargo test profile.
pub fn run_offline_cargo(request: SandboxRunRequest) -> SandboxRunResult {
    run_process(request)
}

fn selected_backend() -> &'static dyn SandboxExecutionBackend {
    #[cfg(target_os = "linux")]
    {
        linux::backend()
    }
    #[cfg(not(target_os = "linux"))]
    {
        unsupported::backend()
    }
}

// This is the only runner dispatch point: validate and negotiate once, then invoke one backend.
#[cfg(test)]
fn run_offline_cargo_with_backend(
    request: SandboxRunRequest,
    backend: &dyn SandboxExecutionBackend,
) -> SandboxRunResult {
    run_offline_cargo_with_backend_and_output_observer(
        request,
        backend,
        &mut DiscardProcessOutputObserver,
    )
}

fn run_offline_cargo_with_backend_and_output_observer(
    request: SandboxRunRequest,
    backend: &dyn SandboxExecutionBackend,
    observer: &mut dyn ProcessOutputObserver,
) -> SandboxRunResult {
    let output_limit = if request.limits.output_bytes <= MAX_OUTPUT_BYTES {
        request.limits.output_bytes
    } else {
        0
    };
    let mut evidence = SandboxIsolationEvidence::new(backend.identity());
    evidence.request(SandboxControl::LandlockFilesystemWrites);
    if request.landlock_requirement == LandlockRequirement::Disabled
        || !backend.supports_control(SandboxControl::LandlockFilesystemWrites)
    {
        evidence.unavailable(SandboxControl::LandlockFilesystemWrites);
    }
    if let Err(error) = request.validate() {
        let mut result =
            SandboxRunResult::empty(request.run_id, SandboxOutcome::Denied, output_limit);
        result.diagnostic = Some(error.into());
        evidence.mark_unknown();
        result.sandbox_evidence = Some(evidence);
        return result;
    }
    if validate_test_filter(request.test_filter.as_deref()).is_err() {
        let mut result = SandboxRunResult::empty(
            request.run_id,
            SandboxOutcome::InvalidTestFilter,
            output_limit,
        );
        result.diagnostic = Some("test_filter is invalid".into());
        evidence.mark_unknown();
        result.sandbox_evidence = Some(evidence);
        return result;
    }

    let mut required_controls = OFFLINE_CARGO_REQUIRED_CONTROLS.to_vec();
    if request.requirements.is_read_only_exec_v1() {
        required_controls.push(SandboxControl::LandlockFilesystemWrites);
    }
    if request.requirements.workspace() == WorkspaceRequirement::BoundedCopyV1 {
        required_controls.push(SandboxControl::LandlockFilesystemWrites);
        required_controls.push(SandboxControl::BoundedWorkspaceSnapshot);
    }
    if request.requirements.uses_isolated_loopback() {
        required_controls.push(SandboxControl::IsolatedLoopbackNetwork);
    }
    if request.requirements.uses_managed_connect() {
        required_controls.push(SandboxControl::ManagedConnectProxy);
        required_controls.push(SandboxControl::ManagedBrokerSeccompFilter);
        required_controls.push(SandboxControl::ManagedBrokerNoFilesystemAccess);
    }
    let missing = required_controls
        .iter()
        .copied()
        .filter(|control| !backend.supports_control(*control))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        let mut result = SandboxRunResult::empty(
            request.run_id,
            SandboxOutcome::SandboxUnavailable,
            output_limit,
        );
        result.diagnostic = Some(
            if backend.identity().is_none() {
                "process sandbox is unavailable on this platform"
            } else {
                "selected backend cannot provide required sandbox controls"
            }
            .into(),
        );

        for control in required_controls {
            if missing.contains(&control) {
                evidence.unavailable(control);
            } else {
                evidence.request(control);
            }
        }
        evidence.mark_unknown();
        result.sandbox_evidence = Some(evidence);
        return result;
    }

    if request.spawn_gate.is_none() {
        let mut result =
            SandboxRunResult::empty(request.run_id, SandboxOutcome::Denied, output_limit);
        result.diagnostic = Some("product spawn authorization gate is missing".into());
        evidence.mark_unknown();
        result.sandbox_evidence = Some(evidence);
        return result;
    }

    backend.run(request, observer)
}

#[cfg(all(test, target_os = "linux"))]
mod directory_descriptor_tests {
    use super::{DirectoryDescriptors, PinnedResourceId};
    use std::fs::{self, File};
    use std::os::fd::AsRawFd;
    use uuid::Uuid;

    #[test]
    fn descriptors_must_refer_to_directories() {
        let root = std::env::temp_dir().join(format!("rejentt-sandbox-fds-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let directory = root.join("directory");
        fs::create_dir(&directory).unwrap();
        let file = root.join("file");
        fs::write(&file, b"not a directory").unwrap();

        let valid = DirectoryDescriptors::new(
            File::open(&directory).unwrap(),
            File::open(&directory).unwrap(),
            File::open(&directory).unwrap(),
        );
        assert!(valid.all_are_directories());

        let invalid = DirectoryDescriptors::new(
            File::open(&directory).unwrap(),
            File::open(&file).unwrap(),
            File::open(&directory).unwrap(),
        );
        assert!(!invalid.all_are_directories());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn logical_resource_ids_map_to_their_captured_descriptor_slots() {
        let root =
            std::env::temp_dir().join(format!("rejentt-sandbox-resource-map-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join("workspace")).unwrap();
        fs::create_dir_all(root.join("toolchain")).unwrap();
        fs::create_dir_all(root.join("registry")).unwrap();
        let workspace = File::open(root.join("workspace")).unwrap();
        let toolchain = File::open(root.join("toolchain")).unwrap();
        let registry = File::open(root.join("registry")).unwrap();
        let workspace_fd = workspace.as_raw_fd();
        let toolchain_fd = toolchain.as_raw_fd();
        let registry_fd = registry.as_raw_fd();
        let descriptors = DirectoryDescriptors::new(workspace, toolchain, registry);
        assert_eq!(
            descriptors
                .for_resource(PinnedResourceId::Workspace)
                .as_raw_fd(),
            workspace_fd
        );
        assert_eq!(
            descriptors
                .for_resource(PinnedResourceId::Toolchain)
                .as_raw_fd(),
            toolchain_fd
        );
        assert_eq!(
            descriptors
                .for_resource(PinnedResourceId::CargoRegistry)
                .as_raw_fd(),
            registry_fd
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod execution_contract_tests {
    use super::*;
    use std::fs::{self, File};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn requirements_with_profile_id(profile_id: &str) -> ValidatedExecutionRequirements {
        let fixed = ValidatedExecutionRequirements::offline_cargo_test();
        ValidatedExecutionRequirements::new(
            fixed.version(),
            profile_id,
            fixed.executable(),
            fixed.arguments().to_vec(),
            fixed.working_directory(),
            fixed.resources().to_vec(),
            fixed.environment_names().to_vec(),
            fixed.profile_limits(),
            fixed.network(),
            fixed.syscall(),
            fixed.process_tree(),
        )
        .unwrap()
    }

    fn request_with(
        requirements: ValidatedExecutionRequirements,
        limits: RunLimits,
    ) -> SandboxRunRequest {
        SandboxRunRequest::new_with_requirements(
            Uuid::new_v4(),
            None,
            None,
            limits,
            Arc::new(AtomicBool::new(false)),
            requirements,
        )
        .with_spawn_gate(Box::new(|command, spawn| {
            spawn(command).map_err(SpawnGateError::Spawn)
        }))
    }

    fn requirements_with_network(
        requirements: &ValidatedExecutionRequirements,
        network: NetworkRequirement,
    ) -> ValidatedExecutionRequirements {
        ValidatedExecutionRequirements::new(
            requirements.version(),
            requirements.profile_id(),
            requirements.executable(),
            requirements.arguments().to_vec(),
            requirements.working_directory(),
            requirements.resources().to_vec(),
            requirements.environment_names().to_vec(),
            requirements.profile_limits(),
            network,
            requirements.syscall(),
            requirements.process_tree(),
        )
        .unwrap()
    }

    #[derive(Clone, Copy)]
    enum TestBackendBehavior {
        LaunchPayload,
        FailDuringSetup,
    }

    struct TestBackend {
        identity: Option<SandboxBackend>,
        controls: Vec<SandboxControl>,
        behavior: TestBackendBehavior,
        setup_attempts: AtomicUsize,
        payload_launches: AtomicUsize,
    }

    impl TestBackend {
        fn new(
            identity: Option<SandboxBackend>,
            controls: Vec<SandboxControl>,
            behavior: TestBackendBehavior,
        ) -> Self {
            Self {
                identity,
                controls,
                behavior,
                setup_attempts: AtomicUsize::new(0),
                payload_launches: AtomicUsize::new(0),
            }
        }
    }

    impl SandboxExecutionBackend for TestBackend {
        fn identity(&self) -> Option<SandboxBackend> {
            self.identity
        }

        fn supports_control(&self, control: SandboxControl) -> bool {
            self.controls.contains(&control)
        }

        fn run(
            &self,
            request: SandboxRunRequest,
            _observer: &mut dyn ProcessOutputObserver,
        ) -> SandboxRunResult {
            self.setup_attempts.fetch_add(1, Ordering::SeqCst);
            if matches!(self.behavior, TestBackendBehavior::FailDuringSetup) {
                let mut result = SandboxRunResult::empty(
                    request.run_id,
                    SandboxOutcome::SandboxSetupFailed,
                    request.limits.output_bytes,
                );
                result.diagnostic = Some("injected backend setup failure".into());
                return result;
            }

            self.payload_launches.fetch_add(1, Ordering::SeqCst);
            SandboxRunResult::empty(
                request.run_id,
                SandboxOutcome::Exited(0),
                request.limits.output_bytes,
            )
        }
    }

    #[test]
    fn missing_backend_control_denies_before_backend_or_payload_launch() {
        let missing = SandboxControl::MemoryLimit;
        let controls = OFFLINE_CARGO_REQUIRED_CONTROLS
            .iter()
            .copied()
            .filter(|control| *control != missing)
            .collect();
        let backend = TestBackend::new(
            Some(SandboxBackend::Bubblewrap),
            controls,
            TestBackendBehavior::LaunchPayload,
        );

        let result = run_offline_cargo_with_backend(
            request_with(
                ValidatedExecutionRequirements::offline_cargo_test(),
                RunLimits::offline_cargo_test(),
            ),
            &backend,
        );

        assert_eq!(result.outcome, SandboxOutcome::SandboxUnavailable);
        assert_eq!(backend.setup_attempts.load(Ordering::SeqCst), 0);
        assert_eq!(backend.payload_launches.load(Ordering::SeqCst), 0);
        let evidence = result.sandbox_evidence.expect("negotiation evidence");
        assert_eq!(evidence.backend(), Some(SandboxBackend::Bubblewrap));
        assert!(evidence.controls().iter().any(|record| {
            record.control == missing && record.status == SandboxEvidenceStatus::Unavailable
        }));
        assert!(evidence.controls().iter().any(|record| {
            record.control != missing && record.status == SandboxEvidenceStatus::Unknown
        }));
    }

    #[test]
    fn unsupported_backend_denies_before_backend_or_payload_launch() {
        let backend = TestBackend::new(None, Vec::new(), TestBackendBehavior::LaunchPayload);

        let result = run_offline_cargo_with_backend(
            request_with(
                ValidatedExecutionRequirements::offline_cargo_test(),
                RunLimits::offline_cargo_test(),
            ),
            &backend,
        );

        assert_eq!(result.outcome, SandboxOutcome::SandboxUnavailable);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("process sandbox is unavailable on this platform")
        );
        assert_eq!(backend.setup_attempts.load(Ordering::SeqCst), 0);
        assert_eq!(backend.payload_launches.load(Ordering::SeqCst), 0);
        let evidence = result.sandbox_evidence.expect("unsupported evidence");
        assert_eq!(evidence.backend(), None);
        assert_eq!(
            evidence.controls().len(),
            OFFLINE_CARGO_REQUIRED_CONTROLS.len() + 1
        );
        assert!(evidence
            .controls()
            .iter()
            .all(|record| record.status == SandboxEvidenceStatus::Unavailable));
    }

    #[test]
    fn missing_product_spawn_gate_denies_before_backend_or_payload_launch() {
        let backend = TestBackend::new(
            Some(SandboxBackend::Bubblewrap),
            OFFLINE_CARGO_REQUIRED_CONTROLS.to_vec(),
            TestBackendBehavior::LaunchPayload,
        );
        let request = SandboxRunRequest::new(
            Uuid::new_v4(),
            None,
            None,
            RunLimits::offline_cargo_test(),
            Arc::new(AtomicBool::new(false)),
        );

        let result = run_offline_cargo_with_backend(request, &backend);

        assert_eq!(result.outcome, SandboxOutcome::Denied);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("product spawn authorization gate is missing")
        );
        assert_eq!(backend.setup_attempts.load(Ordering::SeqCst), 0);
        assert_eq!(backend.payload_launches.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn backend_setup_failure_is_terminal_before_payload_launch() {
        let backend = TestBackend::new(
            Some(SandboxBackend::Bubblewrap),
            OFFLINE_CARGO_REQUIRED_CONTROLS.to_vec(),
            TestBackendBehavior::FailDuringSetup,
        );

        let gate_calls = Arc::new(AtomicUsize::new(0));
        let simulated_one_shot_consumed = Arc::new(AtomicBool::new(false));
        let gate_calls_for_gate = Arc::clone(&gate_calls);
        let consumed_for_gate = Arc::clone(&simulated_one_shot_consumed);
        let request = SandboxRunRequest::new(
            Uuid::new_v4(),
            None,
            None,
            RunLimits::offline_cargo_test(),
            Arc::new(AtomicBool::new(false)),
        )
        .with_spawn_gate(Box::new(move |command, spawn| {
            gate_calls_for_gate.fetch_add(1, Ordering::SeqCst);
            consumed_for_gate.store(true, Ordering::SeqCst);
            spawn(command).map_err(SpawnGateError::Spawn)
        }));

        let result = run_offline_cargo_with_backend(request, &backend);

        assert_eq!(result.outcome, SandboxOutcome::SandboxSetupFailed);
        assert_eq!(backend.setup_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(backend.payload_launches.load(Ordering::SeqCst), 0);
        assert_eq!(gate_calls.load(Ordering::SeqCst), 0);
        assert!(!simulated_one_shot_consumed.load(Ordering::SeqCst));
    }

    #[test]
    fn fixed_requirements_are_versioned_closed_and_host_owned() {
        let requirements = ValidatedExecutionRequirements::offline_cargo_test();
        assert_eq!(requirements.version(), EXECUTION_REQUIREMENTS_VERSION);
        assert_eq!(requirements.profile_id(), "offline_cargo_test");
        assert_eq!(requirements.executable(), SandboxExecutable::Cargo);
        assert_eq!(
            requirements.arguments(),
            &["test", "--offline", "--locked", "--all-targets"]
        );
        assert_eq!(requirements.working_directory(), ".");
        assert_eq!(
            requirements.resources(),
            &[
                PinnedResourceRequirement {
                    id: PinnedResourceId::Workspace,
                    access: PinnedResourceAccess::ReadOnly,
                },
                PinnedResourceRequirement {
                    id: PinnedResourceId::Toolchain,
                    access: PinnedResourceAccess::ReadOnly,
                },
                PinnedResourceRequirement {
                    id: PinnedResourceId::CargoRegistry,
                    access: PinnedResourceAccess::ReadOnly,
                },
            ]
        );
        assert_eq!(requirements.environment_names().len(), 12);
        assert_eq!(requirements.network(), NetworkRequirement::DenyAll);
        assert_eq!(
            requirements.syscall(),
            SyscallRequirement::OfflineCargoTestV1
        );
        assert_eq!(
            requirements.process_tree(),
            ProcessTreeRequirement::EphemeralTree
        );
    }

    #[test]
    fn evidence_capacity_retains_every_loopback_control_and_landlock_record() {
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        for control in OFFLINE_CARGO_REQUIRED_CONTROLS {
            evidence.request(control);
        }
        evidence.request(SandboxControl::LandlockFilesystemWrites);
        evidence.request(SandboxControl::IsolatedLoopbackNetwork);

        assert_eq!(
            evidence.controls().len(),
            OFFLINE_CARGO_REQUIRED_CONTROLS.len() + 2
        );
        for control in OFFLINE_CARGO_REQUIRED_CONTROLS.into_iter().chain([
            SandboxControl::LandlockFilesystemWrites,
            SandboxControl::IsolatedLoopbackNetwork,
        ]) {
            assert!(evidence.controls().iter().any(|record| {
                record.control == control && record.status == SandboxEvidenceStatus::Requested
            }));
        }
    }

    #[test]
    fn evidence_capacity_retains_every_managed_connect_control() {
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        for control in OFFLINE_CARGO_REQUIRED_CONTROLS {
            evidence.request(control);
        }
        for control in [
            SandboxControl::LandlockFilesystemWrites,
            SandboxControl::ManagedConnectProxy,
            SandboxControl::ManagedBrokerSeccompFilter,
            SandboxControl::ManagedBrokerNoFilesystemAccess,
        ] {
            evidence.request(control);
        }

        assert_eq!(
            evidence.controls().len(),
            OFFLINE_CARGO_REQUIRED_CONTROLS.len() + 4
        );
        for record in evidence.controls() {
            assert_eq!(record.status, SandboxEvidenceStatus::Requested);
        }
    }

    #[test]
    fn network_categories_are_closed_and_distinct() {
        let categories = [
            NetworkRequirement::DenyAll,
            NetworkRequirement::IsolatedLoopback,
            NetworkRequirement::ScopedLan,
            NetworkRequirement::RestrictedEgress,
            NetworkRequirement::BroadEgress,
        ];

        for (index, category) in categories.iter().enumerate() {
            assert!(!categories[..index].contains(category));
        }
        assert_eq!(categories.len(), 5);
    }

    #[test]
    fn direct_argv_profiles_share_one_validated_network_mapping() {
        for (network, profile_id, syscall) in [
            (
                NetworkRequirement::DenyAll,
                "offline_read_only_exec_v1",
                SyscallRequirement::OfflineReadOnlyExecV1,
            ),
            (
                NetworkRequirement::IsolatedLoopback,
                "isolated_loopback_read_only_exec_v1",
                SyscallRequirement::IsolatedLoopbackReadOnlyExecV1,
            ),
        ] {
            let request = OfflineReadOnlyExecRequest::new_with_network(
                SandboxExecutable::Cargo,
                vec!["check".into()],
                ".".into(),
                network,
            )
            .unwrap();
            let requirements = request.requirements();

            assert_eq!(requirements.network(), network);
            assert_eq!(requirements.profile_id(), profile_id);
            assert_eq!(requirements.syscall(), syscall);
            assert!(requirements.has_supported_shape());
        }

        for network in [
            NetworkRequirement::ScopedLan,
            NetworkRequirement::RestrictedEgress,
            NetworkRequirement::BroadEgress,
        ] {
            assert_eq!(
                OfflineReadOnlyExecRequest::new_with_network(
                    SandboxExecutable::Cargo,
                    vec!["check".into()],
                    ".".into(),
                    network,
                ),
                Err(ExecutionRequirementsError::InvalidProfileId),
                "{network:?}"
            );
        }
    }

    #[test]
    fn managed_connect_profile_binds_exact_host_port_and_stays_distinct() {
        let request = OfflineReadOnlyExecRequest::new_managed_connect(
            SandboxExecutable::Cargo,
            vec!["check".into()],
            ".",
            "Api.Example.COM.",
            443,
        )
        .unwrap();
        let requirements = request.requirements();
        assert_eq!(request.network(), NetworkRequirement::RestrictedEgress);
        assert_eq!(
            requirements.profile_id(),
            runner_contract::RESTRICTED_EGRESS_READ_ONLY_EXEC_PROFILE_ID
        );
        assert_eq!(
            requirements.syscall(),
            SyscallRequirement::ManagedConnectReadOnlyExecV1
        );
        assert!(requirements.uses_managed_connect());
        assert_eq!(
            request
                .managed_connect()
                .map(|policy| (policy.hostname(), policy.port())),
            Some(("api.example.com", 443))
        );
        assert!(requirements.has_supported_shape());
        assert!(!requirements.uses_isolated_loopback());
    }

    #[test]
    fn unsupported_network_categories_deny_before_backend_or_payload_launch() {
        let read_only =
            OfflineReadOnlyExecRequest::new(SandboxExecutable::Cargo, vec!["check".into()], ".")
                .unwrap()
                .requirements();
        let profiles = [
            (
                ValidatedExecutionRequirements::offline_cargo_test(),
                RunLimits::offline_cargo_test(),
                LandlockRequirement::Disabled,
            ),
            (
                read_only,
                READ_ONLY_EXEC_PROFILE_LIMITS.to_run_limits().unwrap(),
                LandlockRequirement::Required,
            ),
        ];
        let unsupported = [
            NetworkRequirement::IsolatedLoopback,
            NetworkRequirement::ScopedLan,
            NetworkRequirement::RestrictedEgress,
            NetworkRequirement::BroadEgress,
        ];

        for network in unsupported {
            for (profile, limits, landlock) in &profiles {
                let backend = TestBackend::new(
                    Some(SandboxBackend::Bubblewrap),
                    OFFLINE_CARGO_REQUIRED_CONTROLS
                        .iter()
                        .copied()
                        .chain([SandboxControl::LandlockFilesystemWrites])
                        .collect(),
                    TestBackendBehavior::LaunchPayload,
                );
                let request = request_with(requirements_with_network(profile, network), *limits)
                    .with_landlock_requirement(*landlock);

                let result = run_offline_cargo_with_backend(request, &backend);

                assert_eq!(result.outcome, SandboxOutcome::Denied, "{network:?}");
                assert_eq!(
                    result.diagnostic.as_deref(),
                    Some("execution requirements do not match a supported profile"),
                    "{network:?}"
                );
                assert_eq!(backend.setup_attempts.load(Ordering::SeqCst), 0);
                assert_eq!(backend.payload_launches.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[test]
    fn fixed_offline_profiles_keep_deny_all_and_containment_requirements() {
        let cargo = ValidatedExecutionRequirements::offline_cargo_test();
        let read_only =
            OfflineReadOnlyExecRequest::new(SandboxExecutable::Cargo, vec!["check".into()], ".")
                .unwrap()
                .requirements();

        assert_eq!(cargo.network(), NetworkRequirement::DenyAll);
        assert_eq!(cargo.syscall(), SyscallRequirement::OfflineCargoTestV1);
        assert!(cargo
            .resources()
            .iter()
            .all(|resource| { resource.access == PinnedResourceAccess::ReadOnly }));
        assert!(cargo.has_supported_shape());

        assert_eq!(read_only.network(), NetworkRequirement::DenyAll);
        assert_eq!(
            read_only.syscall(),
            SyscallRequirement::OfflineReadOnlyExecV1
        );
        assert!(read_only
            .resources()
            .iter()
            .all(|resource| { resource.access == PinnedResourceAccess::ReadOnly }));
        assert!(read_only.has_supported_shape());
    }

    #[test]
    fn rejects_unknown_execution_contract_versions_and_unsafe_fields() {
        let fixed = ValidatedExecutionRequirements::offline_cargo_test();
        assert_eq!(
            ValidatedExecutionRequirements::new(
                EXECUTION_REQUIREMENTS_VERSION + 1,
                "offline_cargo_test",
                fixed.executable(),
                fixed.arguments().to_vec(),
                fixed.working_directory(),
                fixed.resources().to_vec(),
                fixed.environment_names().to_vec(),
                fixed.profile_limits(),
                fixed.network(),
                fixed.syscall(),
                fixed.process_tree(),
            ),
            Err(ExecutionRequirementsError::UnsupportedVersion)
        );
        for cwd in ["/workspace", "../outside", "src/../tests", "a//b"] {
            assert_eq!(
                ValidatedExecutionRequirements::new(
                    fixed.version(),
                    fixed.profile_id(),
                    fixed.executable(),
                    fixed.arguments().to_vec(),
                    cwd,
                    fixed.resources().to_vec(),
                    fixed.environment_names().to_vec(),
                    fixed.profile_limits(),
                    fixed.network(),
                    fixed.syscall(),
                    fixed.process_tree(),
                ),
                Err(ExecutionRequirementsError::InvalidWorkingDirectory)
            );
        }
    }

    #[test]
    fn bounded_copy_requirements_are_distinct_and_cannot_launch_on_read_only_backend() {
        let requirements = ValidatedExecutionRequirements::offline_bounded_copy_exec_v1(
            SandboxExecutable::Rustc,
            vec!["--version".into()],
            "nested/dir",
        )
        .unwrap();
        assert_eq!(
            requirements.profile_id(),
            runner_contract::BOUNDED_COPY_EXEC_PROFILE_ID
        );
        assert_eq!(
            requirements.workspace(),
            WorkspaceRequirement::BoundedCopyV1
        );
        assert_eq!(requirements.network(), NetworkRequirement::DenyAll);
        assert_eq!(requirements.resources(), fixed_resource_requirements());
        assert!(!requirements.has_supported_shape());
        assert_eq!(
            ValidatedExecutionRequirements::offline_bounded_copy_exec_v1(
                SandboxExecutable::Rustc,
                vec!["--version".into()],
                "../outside",
            ),
            Err(ExecutionRequirementsError::InvalidWorkingDirectory)
        );
    }

    #[test]
    fn bounded_workspace_default_request_never_reaches_the_spawn_gate() {
        let requirements = ValidatedExecutionRequirements::offline_bounded_copy_exec_v1(
            SandboxExecutable::Cargo,
            vec!["check".into()],
            ".",
        )
        .unwrap();
        let limits = requirements.profile_limits().to_run_limits().unwrap();
        let request = request_with(requirements, limits)
            .with_landlock_requirement(LandlockRequirement::Required)
            .with_spawn_gate(Box::new(|_, _| {
                panic!("staged profile must remain disabled by default")
            }));
        let result = run_process(request);
        assert_eq!(result.outcome, SandboxOutcome::Denied);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("execution requirements do not match a supported profile")
        );
    }

    #[test]
    fn profile_ceilings_use_checked_unit_conversions_and_runner_bounds() {
        let ceiling = FIXED_CARGO_PROFILE_LIMITS;
        let converted = ceiling.to_run_limits().unwrap();
        assert_eq!(converted.wall_millis, 180_000);
        assert_eq!(converted.cpu_budget_usec, 120_000_000);
        assert!(RunLimits::new(1, 1, 1, 1, 1)
            .unwrap()
            .validate_against(ceiling)
            .is_ok());
        assert!(converted.validate_against(ceiling).is_ok());

        let over_wall = RunLimits {
            wall_millis: 180_001,
            ..converted
        };
        let over_cpu = RunLimits {
            cpu_budget_usec: 120_000_001,
            ..converted
        };
        let over_memory = RunLimits {
            memory_bytes: converted.memory_bytes + 1,
            ..converted
        };
        let over_output = RunLimits {
            output_bytes: converted.output_bytes + 1,
            ..converted
        };
        let over_processes = RunLimits {
            processes: converted.processes + 1,
            ..converted
        };
        for over in [
            over_wall,
            over_cpu,
            over_memory,
            over_output,
            over_processes,
        ] {
            assert!(over.validate_against(ceiling).is_err());
        }
        assert!(RunLimits {
            wall_millis: 0,
            ..converted
        }
        .validate_against(ceiling)
        .is_err());
        assert!(RunLimits {
            cpu_budget_usec: 0,
            ..converted
        }
        .validate_against(ceiling)
        .is_err());
        assert!(RunLimits {
            memory_bytes: 0,
            ..converted
        }
        .validate_against(ceiling)
        .is_err());
        assert!(RunLimits {
            output_bytes: 0,
            ..converted
        }
        .validate_against(ceiling)
        .is_err());
        assert!(RunLimits {
            processes: 0,
            ..converted
        }
        .validate_against(ceiling)
        .is_err());
        assert!(ProfileLimits {
            wall_secs: u64::MAX,
            ..ceiling
        }
        .to_run_limits()
        .is_err());
        assert!(ProfileLimits {
            cpu_ms: u64::MAX,
            ..ceiling
        }
        .to_run_limits()
        .is_err());
        assert!(ProfileLimits {
            wall_secs: 301,
            ..ceiling
        }
        .to_run_limits()
        .is_err());
        assert!(ProfileLimits {
            cpu_ms: 240_001,
            ..ceiling
        }
        .to_run_limits()
        .is_err());
        assert!(ProfileLimits {
            memory_bytes: MAX_MEMORY_BYTES + 1,
            ..ceiling
        }
        .to_run_limits()
        .is_err());
        assert!(ProfileLimits {
            output_bytes: MAX_OUTPUT_BYTES + 1,
            ..ceiling
        }
        .to_run_limits()
        .is_err());
        assert!(ProfileLimits {
            processes: MAX_PROCESSES + 1,
            ..ceiling
        }
        .to_run_limits()
        .is_err());
    }

    #[test]
    fn request_contract_mismatch_is_denied_before_platform_dispatch() {
        let request = request_with(
            requirements_with_profile_id("other_profile"),
            RunLimits::offline_cargo_test(),
        );
        let result = run_offline_cargo(request);
        assert_eq!(result.outcome, SandboxOutcome::Denied);
        assert!(result.stdout.is_empty());
        assert!(result.stderr.is_empty());
        assert_disabled_landlock_unavailable(&result);
    }

    #[cfg(unix)]
    #[test]
    fn captured_resource_type_mismatch_is_denied_before_platform_dispatch() {
        let root = std::env::temp_dir().join(format!(
            "rejentt-sandbox-invalid-resource-{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(root.join("workspace")).unwrap();
        fs::create_dir_all(root.join("toolchain")).unwrap();
        fs::create_dir_all(root.join("registry")).unwrap();
        fs::write(root.join("not-a-directory"), b"invalid resource").unwrap();
        let directories = DirectoryDescriptors::new(
            File::open(root.join("workspace")).unwrap(),
            File::open(root.join("not-a-directory")).unwrap(),
            File::open(root.join("registry")).unwrap(),
        );
        let request = SandboxRunRequest::new_with_requirements(
            Uuid::new_v4(),
            Some(directories),
            None,
            RunLimits::offline_cargo_test(),
            Arc::new(AtomicBool::new(false)),
            ValidatedExecutionRequirements::offline_cargo_test(),
        )
        .with_spawn_gate(Box::new(|command, spawn| {
            spawn(command).map_err(SpawnGateError::Spawn)
        }));
        let result = run_offline_cargo(request);
        assert_eq!(result.outcome, SandboxOutcome::Denied);
        assert!(result.stdout.is_empty());
        assert!(result.stderr.is_empty());
        assert_disabled_landlock_unavailable(&result);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lower_effective_limits_are_allowed_but_missing_handles_fail_closed() {
        let mut lower = RunLimits::offline_cargo_test();
        lower.wall_millis -= 1;
        lower.cpu_budget_usec -= 1;
        lower.output_bytes -= 1;
        let request = request_with(ValidatedExecutionRequirements::offline_cargo_test(), lower);
        let result = run_offline_cargo(request);
        assert_eq!(result.outcome, SandboxOutcome::SandboxUnavailable);
        assert!(result.stdout.is_empty());
        assert!(result.stderr.is_empty());
    }

    #[test]
    fn effective_limit_errors_are_denied_before_platform_dispatch() {
        let requirements = ValidatedExecutionRequirements::offline_cargo_test();
        let ceiling = RunLimits::offline_cargo_test();
        for limits in [
            RunLimits {
                wall_millis: 0,
                ..ceiling
            },
            RunLimits {
                wall_millis: 180_001,
                ..ceiling
            },
            RunLimits {
                cpu_budget_usec: 0,
                ..ceiling
            },
            RunLimits {
                cpu_budget_usec: 120_000_001,
                ..ceiling
            },
            RunLimits {
                memory_bytes: 0,
                ..ceiling
            },
            RunLimits {
                memory_bytes: MAX_MEMORY_BYTES + 1,
                ..ceiling
            },
            RunLimits {
                output_bytes: 0,
                ..ceiling
            },
            RunLimits {
                output_bytes: MAX_OUTPUT_BYTES + 1,
                ..ceiling
            },
            RunLimits {
                processes: 0,
                ..ceiling
            },
            RunLimits {
                processes: MAX_PROCESSES + 1,
                ..ceiling
            },
            RunLimits {
                wall_millis: u64::MAX,
                ..ceiling
            },
        ] {
            let result = run_offline_cargo(request_with(requirements.clone(), limits));
            assert_eq!(result.outcome, SandboxOutcome::Denied);
            assert!(result.stdout.is_empty());
            assert!(result.stderr.is_empty());
            assert_disabled_landlock_unavailable(&result);
        }
    }

    fn assert_disabled_landlock_unavailable(result: &SandboxRunResult) {
        let evidence = result
            .sandbox_evidence
            .as_ref()
            .expect("Landlock status is reported for every run");
        assert!(evidence.controls().iter().any(|record| {
            record.control == SandboxControl::LandlockFilesystemWrites
                && record.status == SandboxEvidenceStatus::Unavailable
        }));
    }
}
