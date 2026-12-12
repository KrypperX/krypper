//! The Linux sandbox command: host executable lookup and the contained child command.

use crate::runner_contract::{
    BOUNDED_COPY_SOURCE_MOUNT, REGISTRY_MOUNT, RESOURCE_FD_MOUNTS, RUNNER_MOUNT, RUNNER_MOUNT_FD,
    TOOLCHAIN_MOUNT, WORKSPACE_CWD_MOUNT_FD, WORKSPACE_MOUNT,
};
use crate::runner_handshake::RunnerHandshakePipes;
use crate::runner_protocol::{ACK_FD, STATUS_FD};
use crate::{
    DirectoryDescriptors, PinnedResourceAccess, SandboxControl, SandboxIsolationEvidence,
    SandboxRunnerPin, ValidatedExecutionRequirements, WorkspaceRequirement,
};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

const SECCOMP_FD: RawFd = 203;
const NETWORK_HANDOFF_FD: RawFd = crate::runner_protocol::NETWORK_HANDOFF_FD;
const FIRST_PINNED_FD: RawFd = 211;
const MAX_BPF_INSTRUCTIONS: usize = 4096;
const BPF_INSTRUCTION_BYTES: usize = 8;
const MFD_CLOEXEC: libc::c_uint = 0x0001;
const MFD_ALLOW_SEALING: libc::c_uint = 0x0002;

pub(super) struct SandboxLaunch<'a> {
    pub(super) group: &'a Path,
    pub(super) cpu_budget_usec: u64,
    pub(super) filter: &'a [u8],
    pub(super) runner: Option<&'a SandboxRunnerPin>,
    pub(super) handshake: Option<&'a RunnerHandshakePipes>,
    pub(super) network_handoff: Option<&'a std::os::unix::net::UnixStream>,
}

// Reap on every error path too. A stuck kernel wait is never allowed to block the caller.

pub(super) fn sandbox(
    directories: &DirectoryDescriptors,
    requirements: &ValidatedExecutionRequirements,
    launch: SandboxLaunch<'_>,
    evidence: &mut SandboxIsolationEvidence,
) -> io::Result<Command> {
    let SandboxLaunch {
        group,
        cpu_budget_usec,
        filter,
        runner,
        handshake,
        network_handoff,
    } = launch;
    let bounded_copy = requirements.workspace() == WorkspaceRequirement::BoundedCopyV1;
    // The setup probe shares this builder and intentionally has no runner handshake.
    if bounded_copy && (runner.is_none() || network_handoff.is_some()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bounded workspace requires the pinned offline runner and no network handoff",
        ));
    }
    if handshake.is_some() && runner.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runner handshake requires the fixed sibling executable",
        ));
    }
    if handshake.is_some() && requirements.uses_managed_connect() != network_handoff.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "managed CONNECT runner requires exactly one broker handoff channel",
        ));
    }
    if network_handoff.is_some() && !requirements.uses_managed_connect() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "network handoff channel is outside the managed CONNECT profile",
        ));
    }
    let filter_file = sealed_filter_fd(filter)?;
    let inherited_cpu_limit = current_cpu_rlimit()?;
    let cpu_limit = cpu_rlimit(cpu_budget_usec, inherited_cpu_limit)?;
    let pinned_filter = duplicate_fd_at_or_above(filter_file.as_raw_fd(), FIRST_PINNED_FD)?;
    drop(filter_file);
    let roots = requirements
        .resources()
        .iter()
        .map(|resource| {
            if resource.access != PinnedResourceAccess::ReadOnly {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "sandbox resource access is unsupported",
                ));
            }
            directories
                .for_resource(resource.id)
                .try_clone()
                .map(Into::into)
        })
        .collect::<io::Result<Vec<OwnedFd>>>()?;
    if roots.len() != RESOURCE_FD_MOUNTS.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "sandbox resource roles do not match the fixed profile",
        ));
    }
    // Keep sources above destinations so dup2 cannot overwrite a later source descriptor.
    let mut pinned = Vec::new();
    for fd in roots {
        pinned.push(duplicate_fd_at_or_above(fd.as_raw_fd(), FIRST_PINNED_FD)?);
    }
    let roots = pinned;
    let pinned_runner = runner
        .map(|runner| duplicate_fd_at_or_above(runner.executable().as_raw_fd(), FIRST_PINNED_FD))
        .transpose()?;
    let pinned_workspace_cwd = directories
        .workspace_cwd()
        .map(|directory| duplicate_fd_at_or_above(directory.as_raw_fd(), FIRST_PINNED_FD))
        .transpose()?;
    let needs_pinned_workspace_cwd =
        crate::runner_contract::is_read_only_exec_profile_id(requirements.profile_id())
            && requirements.working_directory() != ".";
    if needs_pinned_workspace_cwd != pinned_workspace_cwd.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pinned workspace cwd does not match the selected profile",
        ));
    }
    let pinned_status_writer = handshake
        .map(|pipes| duplicate_fd_at_or_above(pipes.status_writer()?.as_raw_fd(), FIRST_PINNED_FD))
        .transpose()?;
    let pinned_ack_reader = handshake
        .map(|pipes| {
            duplicate_fd_at_or_above(pipes.acknowledgement_reader()?.as_raw_fd(), FIRST_PINNED_FD)
        })
        .transpose()?;
    let pinned_network_handoff = network_handoff
        .map(|stream| duplicate_fd_at_or_above(stream.as_raw_fd(), FIRST_PINNED_FD))
        .transpose()?;
    let attach = OpenOptions::new()
        .write(true)
        .open(group.join("cgroup.procs"))?;
    let isolated_loopback = requirements.uses_isolated_loopback();
    let mut command = crate::host::host_command("/usr/bin/bwrap");
    evidence.request(SandboxControl::SandboxRuntime);
    command.stderr(Stdio::piped());
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::UserNamespace,
        &["--unshare-user"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::PidNamespace,
        &["--unshare-pid"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::NetworkNamespace,
        &["--unshare-net"],
    );
    if isolated_loopback {
        evidence.request(SandboxControl::IsolatedLoopbackNetwork);
    }
    if requirements.uses_managed_connect() {
        evidence.request(SandboxControl::ManagedConnectProxy);
        evidence.request(SandboxControl::ManagedBrokerSeccompFilter);
        evidence.request(SandboxControl::ManagedBrokerNoFilesystemAccess);
    }
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::IpcNamespace,
        &["--unshare-ipc"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::UtsNamespace,
        &["--unshare-uts"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::CgroupNamespace,
        &["--unshare-cgroup"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::UserNamespace,
        &["--disable-userns", "--assert-userns-disabled"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::ProcessLifecycle,
        &["--die-with-parent", "--new-session"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::SeccompFilter,
        &["--seccomp", "203"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::CapabilityDrop,
        &["--cap-drop", "ALL"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::ReadOnlySystemMounts,
        &[
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--ro-bind",
            "/lib",
            "/lib",
            "--ro-bind",
            "/lib64",
            "/lib64",
        ],
    );
    if bounded_copy {
        evidence.request(SandboxControl::BoundedWorkspaceSnapshot);
        push_read_only_fd_mount(
            &mut command,
            evidence,
            SandboxControl::ReadOnlyWorkspace,
            BOUNDED_COPY_SOURCE_MOUNT,
        );
        push_control_args(
            &mut command,
            evidence,
            SandboxControl::TemporaryFilesystems,
            &[
                "--size",
                &crate::WORKSPACE_TMPFS_BYTES.to_string(),
                "--tmpfs",
                WORKSPACE_MOUNT.1,
            ],
        );
    } else {
        push_read_only_fd_mount(
            &mut command,
            evidence,
            SandboxControl::ReadOnlyWorkspace,
            WORKSPACE_MOUNT,
        );
    }
    push_read_only_fd_mount(
        &mut command,
        evidence,
        SandboxControl::ReadOnlyToolchain,
        TOOLCHAIN_MOUNT,
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::TemporaryFilesystems,
        &["--size", "16777216", "--tmpfs", "/cargo"],
    );
    push_read_only_fd_mount(
        &mut command,
        evidence,
        SandboxControl::ReadOnlyRegistry,
        REGISTRY_MOUNT,
    );
    if pinned_workspace_cwd.is_some() {
        let cwd_path = crate::runner_contract::workspace_cwd_path(requirements.working_directory())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid workspace working directory",
                )
            })?;
        push_read_only_fd_mount_at(
            &mut command,
            evidence,
            SandboxControl::ReadOnlyWorkspace,
            WORKSPACE_CWD_MOUNT_FD,
            &cwd_path,
        );
    }
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::ProcMount,
        &["--proc", "/proc", "--remount-ro", "/proc"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::DeviceMount,
        &["--dev", "/dev"],
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::TemporaryFilesystems,
        &["--size", "1073741824", "--tmpfs", "/tmp"],
    );
    command.args([
        "--dir",
        crate::runner_contract::OFFLINE_CARGO_HOME,
        "--dir",
        crate::runner_contract::OFFLINE_CARGO_TARGET_DIR,
        "--dir",
        crate::runner_contract::OFFLINE_CARGO_TMPDIR,
    ]);
    let working_directory = if bounded_copy
        || crate::runner_contract::is_read_only_exec_profile_id(requirements.profile_id())
    {
        crate::runner_contract::workspace_cwd_path(requirements.working_directory()).ok_or_else(
            || {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid workspace working directory",
                )
            },
        )?
    } else if requirements.working_directory() == "." {
        WORKSPACE_MOUNT.1.to_owned()
    } else {
        format!(
            "{}/{}/",
            WORKSPACE_MOUNT.1,
            requirements.working_directory()
        )
    };
    command.args([
        "--symlink",
        REGISTRY_MOUNT.1,
        crate::runner_contract::OFFLINE_CARGO_REGISTRY,
        "--chdir",
        if bounded_copy {
            WORKSPACE_MOUNT.1
        } else {
            working_directory.trim_end_matches('/')
        },
    ]);
    if pinned_runner.is_some() {
        push_read_only_fd_mount(
            &mut command,
            evidence,
            SandboxControl::LandlockFilesystemWrites,
            RUNNER_MOUNT,
        );
    }
    let mut environment_args = vec!["--clearenv"];
    for (name, value) in crate::OFFLINE_CARGO_TEST_ENVIRONMENT {
        if *name != "PWD" {
            environment_args.extend(["--setenv", name, value]);
        }
    }
    // Bubblewrap enters the empty tmpfs. Only the trusted runner enters the nested copy and
    // sets the payload PWD after it can pin that directory.
    let pwd = if bounded_copy {
        WORKSPACE_MOUNT.1
    } else {
        working_directory.trim_end_matches('/')
    };
    environment_args.extend(["--setenv", "PWD", pwd]);
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::ClearedEnvironment,
        &environment_args,
    );
    push_control_args(
        &mut command,
        evidence,
        SandboxControl::ReadOnlyRoot,
        &["--remount-ro", "/"],
    );
    // Pinned directory descriptors remove validation-to-mount pathname races; cgroup
    // attachment precedes sandbox exec. Sources stay at or above 211; fixed child descriptors
    // 200-208 are populated only after close_range marks ambient descriptors close-on-exec.
    //
    // SAFETY: the closure runs between fork and exec, where only async-signal-safe calls are
    // allowed. It calls only `getpid`, `write`, `syscall(SYS_close_range)`, `dup2`,
    // `setrlimit` and `prctl`, all of which are async-signal-safe. It formats the pid into a
    // stack buffer, performs no heap allocation, takes no locks, and builds errors with
    // `io::Error::last_os_error`, which only reads `errno`. The descriptors it uses
    // (`attach`, `roots`, the compiled filter, and optional runner/handshake descriptors) are
    // moved into the closure and stay open until exec.
    #[cfg(target_os = "linux")]
    unsafe {
        command.pre_exec(move || {
            let pid = libc::getpid();
            let mut digits = [0u8; 20];
            let mut n = pid as u32;
            let mut i = digits.len();
            loop {
                i -= 1;
                digits[i] = b'0' + (n % 10) as u8;
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            if libc::write(
                attach.as_raw_fd(),
                digits[i..].as_ptr().cast(),
                digits.len() - i,
            ) != (digits.len() - i) as isize
            {
                return Err(io::Error::last_os_error());
            }
            // Do not leak any ambient non-CLOEXEC descriptor into the sandbox helper.
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            for (fd, (target, _)) in roots.iter().zip(RESOURCE_FD_MOUNTS) {
                if libc::dup2(fd.as_raw_fd(), target) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(workspace_cwd) = &pinned_workspace_cwd {
                if libc::dup2(workspace_cwd.as_raw_fd(), WORKSPACE_CWD_MOUNT_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if libc::dup2(pinned_filter.as_raw_fd(), SECCOMP_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(runner) = &pinned_runner {
                if libc::dup2(runner.as_raw_fd(), RUNNER_MOUNT_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(status_writer) = &pinned_status_writer {
                if libc::dup2(status_writer.as_raw_fd(), STATUS_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(ack_reader) = &pinned_ack_reader {
                if libc::dup2(ack_reader.as_raw_fd(), ACK_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(network_handoff) = &pinned_network_handoff {
                if libc::dup2(network_handoff.as_raw_fd(), NETWORK_HANDOFF_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            for (resource, value) in [
                (libc::RLIMIT_NOFILE, 256),
                (libc::RLIMIT_FSIZE, 64 * 1024 * 1024),
                (libc::RLIMIT_CORE, 0),
            ] {
                let limit = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                if libc::setrlimit(resource, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if libc::setrlimit(libc::RLIMIT_CPU, &cpu_limit) != 0 {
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

fn current_cpu_rlimit() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_CPU, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(limit)
}

fn cpu_rlimit(cpu_budget_usec: u64, inherited: libc::rlimit) -> io::Result<libc::rlimit> {
    let soft_seconds = cpu_budget_usec.div_ceil(1_000_000);
    let requested_soft = libc::rlim_t::try_from(soft_seconds).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "effective CPU budget exceeds the platform rlimit range",
        )
    })?;
    // Let the cgroup's aggregate CPU budget remain authoritative and give its supervisor time
    // to stop the process after SIGXCPU instead of imposing a lower per-process hard limit.
    let requested_hard = requested_soft.checked_add(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "effective CPU budget leaves no room for rlimit grace",
        )
    })?;
    // Never raise either inherited limit. A host hard limit below our target is already enforced
    // on the child; clamp to it so setup succeeds without weakening the host's CPU policy.
    let hard = requested_hard.min(inherited.rlim_max);
    let soft = requested_soft.min(inherited.rlim_cur).min(hard);
    Ok(libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    })
}

fn push_control_args(
    command: &mut Command,
    evidence: &mut SandboxIsolationEvidence,
    control: SandboxControl,
    arguments: &[&str],
) {
    command.args(arguments);
    evidence.request(control);
}

fn push_read_only_fd_mount(
    command: &mut Command,
    evidence: &mut SandboxIsolationEvidence,
    control: SandboxControl,
    (fd, path): (i32, &str),
) {
    let fd = fd.to_string();
    push_control_args(command, evidence, control, &["--ro-bind-fd", &fd, path]);
}

fn push_read_only_fd_mount_at(
    command: &mut Command,
    evidence: &mut SandboxIsolationEvidence,
    control: SandboxControl,
    fd: i32,
    path: &str,
) {
    let fd = fd.to_string();
    push_control_args(command, evidence, control, &["--ro-bind-fd", &fd, path]);
}

fn sealed_filter_fd(filter: &[u8]) -> io::Result<OwnedFd> {
    if filter.is_empty()
        || !filter.len().is_multiple_of(BPF_INSTRUCTION_BYTES)
        || filter.len() / BPF_INSTRUCTION_BYTES > MAX_BPF_INSTRUCTIONS
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compiled syscall filter has an invalid byte length",
        ));
    }

    let name = b"rejentt-offline-cargo-seccomp\0";
    // SAFETY: `name` is NUL-terminated and lives through the syscall; the flags are fixed Linux
    // memfd flags and no pointer arguments are retained by the kernel.
    let raw_fd = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            name.as_ptr().cast::<libc::c_char>(),
            MFD_CLOEXEC | MFD_ALLOW_SEALING,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a nonnegative memfd descriptor was returned above and is not owned elsewhere.
    let mut file = unsafe { std::fs::File::from_raw_fd(raw_fd as RawFd) };
    file.write_all(filter)?;
    if unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_SET) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let seals = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file.into())
}

fn duplicate_fd_at_or_above(fd: RawFd, minimum: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `fd` remains owned by its caller for this operation; `F_DUPFD_CLOEXEC` only reads
    // the descriptor and returns a fresh descriptor at or above the fixed minimum.
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, minimum) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `duplicate` was checked to be nonnegative and is a fresh descriptor that nothing
    // else owns; the returned `OwnedFd` takes sole ownership.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

#[cfg(test)]
mod tests {
    use super::{
        cpu_rlimit, duplicate_fd_at_or_above, sandbox, sealed_filter_fd, SandboxLaunch,
        FIRST_PINNED_FD, REGISTRY_MOUNT, RUNNER_MOUNT_FD, SECCOMP_FD, TOOLCHAIN_MOUNT,
        WORKSPACE_MOUNT,
    };
    use crate::{
        DirectoryDescriptors, OfflineReadOnlyExecRequest, SandboxBackend, SandboxControl,
        SandboxEvidenceStatus, SandboxExecutable, SandboxIsolationEvidence, SandboxRunnerPin,
        ValidatedExecutionRequirements,
    };
    use std::fs::{self, File};
    use std::os::fd::AsRawFd;
    use uuid::Uuid;

    #[test]
    fn filter_descriptor_is_sealed_pinned_and_ready_to_read() {
        let filter = sealed_filter_fd(&[0x06, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let current = unsafe { libc::lseek(filter.as_raw_fd(), 0, libc::SEEK_CUR) };
        assert_eq!(
            current, 0,
            "Bubblewrap must read the filter from its first byte"
        );
        let seals = unsafe { libc::fcntl(filter.as_raw_fd(), libc::F_GET_SEALS) };
        let expected =
            libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
        assert_eq!(seals & expected, expected);
        let pinned = duplicate_fd_at_or_above(filter.as_raw_fd(), FIRST_PINNED_FD).unwrap();
        assert!(pinned.as_raw_fd() >= FIRST_PINNED_FD);
    }

    #[test]
    fn malformed_filter_bytes_fail_without_building_a_sandbox_command() {
        assert!(sealed_filter_fd(&[]).is_err());
        assert!(sealed_filter_fd(&[0; 7]).is_err());
    }

    #[test]
    fn invalid_filter_source_descriptor_returns_an_error() {
        let error = duplicate_fd_at_or_above(-1, FIRST_PINNED_FD).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    fn per_process_cpu_limit_tracks_the_effective_budget_with_one_second_grace() {
        for (budget_usec, expected_soft, expected_hard) in
            [(120_000_000, 120, 121), (60_000_000, 60, 61)]
        {
            let inherited = libc::rlimit {
                rlim_cur: libc::RLIM_INFINITY,
                rlim_max: libc::RLIM_INFINITY,
            };
            let limit = cpu_rlimit(budget_usec, inherited).unwrap();
            assert_eq!(limit.rlim_cur, expected_soft);
            assert_eq!(limit.rlim_max, expected_hard);
        }
    }

    #[test]
    fn per_process_cpu_limit_respects_stricter_inherited_limits() {
        let inherited = libc::rlimit {
            rlim_cur: 30,
            rlim_max: 60,
        };
        let limit = cpu_rlimit(120_000_000, inherited).unwrap();

        assert_eq!(limit.rlim_cur, 30);
        assert_eq!(limit.rlim_max, 60);
    }

    #[test]
    fn hard_cap_below_target_is_preserved_without_rejecting_launch_limits() {
        let inherited = libc::rlimit {
            rlim_cur: 60,
            rlim_max: 60,
        };
        let limit = cpu_rlimit(120_000_000, inherited).unwrap();

        assert_eq!(limit.rlim_cur, 60);
        assert_eq!(limit.rlim_max, 60);
    }

    #[test]
    fn bubblewrap_receives_the_filter_on_its_fixed_descriptor() {
        let root = std::env::temp_dir().join(format!("rejentt-sandbox-command-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join("workspace")).unwrap();
        fs::create_dir_all(root.join("toolchain")).unwrap();
        fs::create_dir_all(root.join("registry")).unwrap();
        let group = root.join("cgroup");
        fs::create_dir(&group).unwrap();
        fs::write(group.join("cgroup.procs"), b"").unwrap();
        let directories = DirectoryDescriptors::new(
            File::open(root.join("workspace")).unwrap(),
            File::open(root.join("toolchain")).unwrap(),
            File::open(root.join("registry")).unwrap(),
        );
        let filter = [0x06, 0, 0, 0, 0, 0, 0, 0];
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        let command = sandbox(
            &directories,
            &ValidatedExecutionRequirements::offline_cargo_test(),
            SandboxLaunch {
                group: &group,
                cpu_budget_usec: crate::RunLimits::offline_cargo_test().cpu_budget_usec,
                filter: &filter,
                runner: None,
                handshake: None,
                network_handoff: None,
            },
            &mut evidence,
        )
        .unwrap();
        assert_eq!(command.get_program().to_string_lossy(), "/usr/bin/bwrap");
        let args = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let seccomp = args
            .iter()
            .position(|argument| argument == "--seccomp")
            .unwrap();
        assert_eq!(args.get(seccomp + 1).map(String::as_str), Some("203"));
        assert_eq!(SECCOMP_FD, 203);
        assert_eq!(RUNNER_MOUNT_FD, 206);
        assert_eq!(FIRST_PINNED_FD, 211);
        assert!(evidence.controls().iter().any(|record| {
            record.control == SandboxControl::SandboxRuntime
                && record.status == SandboxEvidenceStatus::Requested
        }));
        for (control, argument) in [
            (SandboxControl::UserNamespace, "--unshare-user"),
            (SandboxControl::PidNamespace, "--unshare-pid"),
            (SandboxControl::NetworkNamespace, "--unshare-net"),
            (SandboxControl::IpcNamespace, "--unshare-ipc"),
            (SandboxControl::UtsNamespace, "--unshare-uts"),
            (SandboxControl::CgroupNamespace, "--unshare-cgroup"),
            (SandboxControl::SeccompFilter, "--seccomp"),
            (SandboxControl::CapabilityDrop, "--cap-drop"),
            (SandboxControl::ReadOnlySystemMounts, "/usr"),
            (SandboxControl::ReadOnlyWorkspace, WORKSPACE_MOUNT.1),
            (SandboxControl::ReadOnlyToolchain, TOOLCHAIN_MOUNT.1),
            (SandboxControl::ReadOnlyRegistry, REGISTRY_MOUNT.1),
            (SandboxControl::TemporaryFilesystems, "--tmpfs"),
            (SandboxControl::DeviceMount, "--dev"),
            (SandboxControl::ProcMount, "--proc"),
            (SandboxControl::ReadOnlyRoot, "/"),
            (SandboxControl::ClearedEnvironment, "--clearenv"),
            (SandboxControl::ProcessLifecycle, "--die-with-parent"),
        ] {
            assert!(args.iter().any(|value| value == argument));
            assert!(evidence.controls().iter().any(|record| {
                record.control == control && record.status == SandboxEvidenceStatus::Requested
            }));
        }
        assert!(!evidence
            .controls()
            .iter()
            .any(|record| record.status == SandboxEvidenceStatus::Observed));
        assert_eq!(evidence.controls().len(), 19);
        drop(command);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bounded_copy_mounts_pinned_lower_and_capped_tmpfs_before_runner() {
        let root = std::env::temp_dir().join(format!("rejentt-bounded-command-{}", Uuid::new_v4()));
        for dir in ["workspace", "toolchain", "registry", "cgroup"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let group = root.join("cgroup");
        fs::write(group.join("cgroup.procs"), b"").unwrap();
        let directories = DirectoryDescriptors::new(
            File::open(root.join("workspace")).unwrap(),
            File::open(root.join("toolchain")).unwrap(),
            File::open(root.join("registry")).unwrap(),
        );
        let runner =
            SandboxRunnerPin::from_open_file(File::open(std::env::current_exe().unwrap()).unwrap())
                .unwrap();
        let handshake = crate::runner_handshake::RunnerHandshakePipes::new().unwrap();
        let requirements = ValidatedExecutionRequirements::offline_bounded_copy_exec_v1(
            SandboxExecutable::Cargo,
            vec!["check".into()],
            "nested/project",
        )
        .unwrap();
        let launch = |runner, handshake| SandboxLaunch {
            group: &group,
            cpu_budget_usec: requirements.profile_limits().cpu_ms * 1_000,
            filter: &[0x06, 0, 0, 0, 0, 0, 0, 0],
            runner,
            handshake,
            network_handoff: None,
        };
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        assert!(sandbox(
            &directories,
            &requirements,
            launch(None, None),
            &mut evidence
        )
        .is_err());
        let probe = sandbox(
            &directories,
            &requirements,
            launch(Some(&runner), None),
            &mut evidence,
        )
        .expect("the setup probe uses the pinned runner without launching it");
        assert_eq!(probe.get_program(), "/usr/bin/bwrap");
        drop(probe);
        let mut command = sandbox(
            &directories,
            &requirements,
            launch(Some(&runner), Some(&handshake)),
            &mut evidence,
        )
        .unwrap();
        command.args(
            crate::linux::landlock_runner_command_args(
                crate::LandlockRequirement::Required,
                &requirements,
                None,
            )
            .unwrap(),
        );
        let args = command
            .get_args()
            .map(|v| v.to_str().unwrap())
            .collect::<Vec<_>>();
        let find = |sequence: &[&str]| {
            args.windows(sequence.len())
                .position(|part| part == sequence)
                .unwrap()
        };
        let lower = find(&[
            "--ro-bind-fd",
            "200",
            crate::runner_contract::BOUNDED_COPY_SOURCE_MOUNT.1,
        ]);
        let tmpfs = find(&["--size", "268435456", "--tmpfs", "/workspace"]);
        let chdir = find(&["--chdir", "/workspace"]);
        let pwd = find(&["--setenv", "PWD", "/workspace"]);
        let runner_pos = find(&[
            "--",
            crate::runner_contract::RUNNER_MOUNT_PATH,
            "--rejentt-landlock-runner-v1",
        ]);
        let profile = find(&[
            "--required",
            "--profile",
            crate::runner_contract::BOUNDED_COPY_EXEC_PROFILE_ID,
            "--cwd",
            "nested/project",
            "--",
            "/toolchain/bin/cargo",
            "check",
        ]);
        assert!(
            lower < tmpfs
                && tmpfs < chdir
                && chdir < pwd
                && pwd < runner_pos
                && runner_pos < profile
        );
        assert!(!args.contains(&"--overlay-src"));
        assert!(!args.contains(&"--bind"));
        assert!(!args.contains(&"--bind-fd"));
        assert!(!args
            .windows(3)
            .any(|part| part[0] == "--ro-bind-fd" && part[2].starts_with("/workspace")));
        drop(command);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn isolated_loopback_command_keeps_controls_and_network_unshare() {
        let root = std::env::temp_dir().join(format!(
            "rejentt-isolated-loopback-command-{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(root.join("workspace")).unwrap();
        fs::create_dir_all(root.join("toolchain")).unwrap();
        fs::create_dir_all(root.join("registry")).unwrap();
        let group = root.join("cgroup");
        fs::create_dir(&group).unwrap();
        fs::write(group.join("cgroup.procs"), b"").unwrap();
        let directories = DirectoryDescriptors::new(
            File::open(root.join("workspace")).unwrap(),
            File::open(root.join("toolchain")).unwrap(),
            File::open(root.join("registry")).unwrap(),
        );
        let runner =
            SandboxRunnerPin::from_open_file(File::open(std::env::current_exe().unwrap()).unwrap())
                .unwrap();
        let requirements = OfflineReadOnlyExecRequest::new_isolated_loopback(
            SandboxExecutable::Cargo,
            vec!["check".to_owned()],
            ".",
        )
        .unwrap()
        .requirements();
        let mut evidence = SandboxIsolationEvidence::new(Some(SandboxBackend::Bubblewrap));
        let command = sandbox(
            &directories,
            &requirements,
            SandboxLaunch {
                group: &group,
                cpu_budget_usec: requirements.profile_limits().cpu_ms * 1_000,
                filter: &[0x06, 0, 0, 0, 0, 0, 0, 0],
                runner: Some(&runner),
                handshake: None,
                network_handoff: None,
            },
            &mut evidence,
        )
        .unwrap();

        assert_eq!(command.get_program(), "/usr/bin/bwrap");
        let args = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let bwrap = &args;
        assert_eq!(
            bwrap
                .iter()
                .filter(|argument| *argument == "--unshare-net")
                .count(),
            1
        );
        assert!(bwrap.contains(&"--unshare-user".to_owned()));
        assert!(bwrap.contains(&"--unshare-pid".to_owned()));
        assert!(bwrap.contains(&"--unshare-net".to_owned()));
        for required in [
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup",
            "--disable-userns",
            "--assert-userns-disabled",
            "--seccomp",
            "--cap-drop",
            "--ro-bind-fd",
            "--clearenv",
        ] {
            assert!(
                bwrap.iter().any(|argument| argument == required),
                "{required}"
            );
        }
        assert!(evidence.controls().iter().any(|record| {
            record.control == SandboxControl::NetworkNamespace
                && record.status == SandboxEvidenceStatus::Requested
        }));
        assert!(evidence.controls().iter().any(|record| {
            record.control == SandboxControl::IsolatedLoopbackNetwork
                && record.status == SandboxEvidenceStatus::Requested
        }));
        assert!(!evidence.controls().iter().any(|record| {
            record.control == SandboxControl::IsolatedLoopbackNetwork
                && record.status == SandboxEvidenceStatus::Applied
        }));
        drop(command);
        fs::remove_dir_all(root).unwrap();
    }
}
