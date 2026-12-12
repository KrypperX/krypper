//! Filesystem confinement for fixed offline runners and the managed-network broker.
//!
//! The offline Cargo runner uses a write allowlist inside Bubblewrap. The host-side network broker
//! uses an empty allowlist after resolving its authorized destination, denying path-based reads,
//! execution and writes before it accepts sandbox traffic.

use crate::runner_protocol::{MAX_LANDLOCK_ABI, MIN_LANDLOCK_ABI};
use crate::LandlockSetupStatus;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

const LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const LANDLOCK_ADD_RULE: libc::c_long = 445;
const LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
const CREATE_RULESET_VERSION: libc::c_uint = 1;
const RULE_PATH_BENEATH: libc::c_uint = 1;

const ACCESS_FS_EXECUTE: u64 = 1 << 0;
const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const ACCESS_FS_READ_FILE: u64 = 1 << 2;
const ACCESS_FS_READ_DIR: u64 = 1 << 3;
const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
const ACCESS_FS_REFER: u64 = 1 << 13;
const ACCESS_FS_TRUNCATE: u64 = 1 << 14;
const ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;
const NULL_DEVICE_WRITE_ACCESS: u64 = ACCESS_FS_WRITE_FILE;

const WRITE_ACCESS_ABI_1: u64 = ACCESS_FS_WRITE_FILE
    | ACCESS_FS_REMOVE_DIR
    | ACCESS_FS_REMOVE_FILE
    | ACCESS_FS_MAKE_CHAR
    | ACCESS_FS_MAKE_DIR
    | ACCESS_FS_MAKE_REG
    | ACCESS_FS_MAKE_SOCK
    | ACCESS_FS_MAKE_FIFO
    | ACCESS_FS_MAKE_BLOCK
    | ACCESS_FS_MAKE_SYM;

const READ_EXECUTE_ACCESS_ABI_1: u64 = ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// Query and apply the fixed write allowlist. Only a genuinely unavailable or too-old/unknown
/// ABI returns `Unavailable`; any setup error after a compatible ABI was found is fatal.
pub(crate) fn apply_fixed_write_policy() -> io::Result<LandlockSetupStatus> {
    let abi = match query_abi() {
        Ok(abi) => abi,
        Err(error) if abi_unavailable(&error) => {
            return Ok(LandlockSetupStatus::Unavailable { abi: None });
        }
        Err(error) => return Err(error),
    };

    if !(MIN_LANDLOCK_ABI..=MAX_LANDLOCK_ABI).contains(&abi) {
        return Ok(LandlockSetupStatus::Unavailable { abi: Some(abi) });
    }

    // ABI 5 adds device ioctls, which can mutate state outside ordinary file writes. Keep that
    // permission restricted to the same scratch roots. ABI 9+ rights for pathname socket
    // resolution and network/capability/namespace controls are outside this filesystem-write
    // policy; Bubblewrap's fixed network and namespace controls remain authoritative there.
    let mut handled_access_fs = WRITE_ACCESS_ABI_1 | ACCESS_FS_REFER;
    if abi >= 3 {
        handled_access_fs |= ACCESS_FS_TRUNCATE;
    }
    if abi >= 5 {
        handled_access_fs |= ACCESS_FS_IOCTL_DEV;
    }
    let ruleset = create_filesystem_ruleset(handled_access_fs)?;

    for scratch in [
        crate::runner_contract::OFFLINE_CARGO_HOME,
        crate::runner_contract::OFFLINE_CARGO_TARGET_DIR,
        crate::runner_contract::OFFLINE_CARGO_TMPDIR,
    ] {
        add_directory_rule(ruleset.as_raw_fd(), scratch, handled_access_fs)?;
    }
    // Subprocesses commonly request Stdio::null() for stdout/stderr. Bubblewrap supplies a
    // private /dev tree, so allow only file writes to its null device; this rule never grants the
    // device-ioctl right, which Landlock can enforce starting with ABI 5.
    add_null_device_write_rule(ruleset.as_raw_fd())?;

    restrict_filesystem(&ruleset)?;
    Ok(LandlockSetupStatus::Applied { abi })
}

/// Deny path-based filesystem reads, execution and writes to the host-side network broker.
///
/// DNS resolution and dynamic loading must finish before this policy is applied. The broker must
/// also close its pinned executable descriptor first because Landlock does not revoke access to
/// files that were opened before restriction. With no path rules, all handled filesystem rights
/// are denied; a compatible ABI is required by the managed route.
pub(crate) fn apply_broker_no_filesystem_access_policy() -> io::Result<LandlockSetupStatus> {
    let abi = match query_abi() {
        Ok(abi) => abi,
        Err(error) if abi_unavailable(&error) => {
            return Ok(LandlockSetupStatus::Unavailable { abi: None });
        }
        Err(error) => return Err(error),
    };
    if abi < MIN_LANDLOCK_ABI {
        return Ok(LandlockSetupStatus::Unavailable { abi: Some(abi) });
    }

    let ruleset = create_filesystem_ruleset(broker_handled_access(abi))?;
    restrict_filesystem(&ruleset)?;
    Ok(LandlockSetupStatus::Applied { abi })
}

/// Confine payload path-based data access after the temporary workspace copy. The lower
/// mount and shared mount ancestors are deliberately absent. Landlock does not revoke open
/// descriptors, so the runner must close the lower handles before entering this policy.
pub(crate) fn apply_bounded_workspace_policy() -> io::Result<LandlockSetupStatus> {
    use crate::runner_contract::{
        OFFLINE_CARGO_HOME, OFFLINE_CARGO_TARGET_DIR, OFFLINE_CARGO_TMPDIR, REGISTRY_MOUNT,
        TOOLCHAIN_MOUNT, WORKSPACE_MOUNT,
    };
    apply_bounded_workspace_allowlist(
        &["/usr", "/lib", "/lib64", TOOLCHAIN_MOUNT.1],
        &[REGISTRY_MOUNT.1, "/dev"],
        &[
            WORKSPACE_MOUNT.1,
            OFFLINE_CARGO_HOME,
            OFFLINE_CARGO_TARGET_DIR,
            OFFLINE_CARGO_TMPDIR,
        ],
        true,
    )
}

fn apply_bounded_workspace_allowlist(
    read_execute: &[&str],
    read_only: &[&str],
    writable: &[&str],
    allow_private_null: bool,
) -> io::Result<LandlockSetupStatus> {
    let abi = match query_abi() {
        Ok(abi) => abi,
        Err(error) if abi_unavailable(&error) => {
            return Ok(LandlockSetupStatus::Unavailable { abi: None });
        }
        Err(error) => return Err(error),
    };
    if !(MIN_LANDLOCK_ABI..=MAX_LANDLOCK_ABI).contains(&abi) {
        return Ok(LandlockSetupStatus::Unavailable { abi: Some(abi) });
    }
    let handled_access_fs = broker_handled_access(abi);
    let ruleset = create_filesystem_ruleset(handled_access_fs)?;
    for path in read_execute {
        add_directory_rule(ruleset.as_raw_fd(), path, READ_EXECUTE_ACCESS_ABI_1)?;
    }
    for path in read_only {
        add_directory_rule(
            ruleset.as_raw_fd(),
            path,
            ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR,
        )?;
    }
    for path in writable {
        add_directory_rule(ruleset.as_raw_fd(), path, handled_access_fs)?;
    }
    if allow_private_null {
        add_null_device_write_rule(ruleset.as_raw_fd())?;
    }
    restrict_filesystem(&ruleset)?;
    Ok(LandlockSetupStatus::Applied { abi })
}

fn create_filesystem_ruleset(handled_access_fs: u64) -> io::Result<std::fs::File> {
    let ruleset_attr = RulesetAttr { handled_access_fs };
    // SAFETY: `ruleset_attr` has the UAPI's C layout and remains valid for this call; its exact
    // size and the fixed zero flags select the handled-filesystem-rights ruleset operation.
    let ruleset_fd = unsafe {
        libc::syscall(
            LANDLOCK_CREATE_RULESET,
            std::ptr::addr_of!(ruleset_attr).cast::<libc::c_void>(),
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if ruleset_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful syscall returned a fresh owned descriptor, transferred to File.
    Ok(unsafe { std::fs::File::from_raw_fd(ruleset_fd as RawFd) })
}

fn restrict_filesystem(ruleset: &std::fs::File) -> io::Result<()> {
    // SAFETY: `ruleset` owns a live Landlock ruleset descriptor and the fixed zero flags are valid.
    let result = unsafe { libc::syscall(LANDLOCK_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn broker_handled_access(abi: i32) -> u64 {
    let mut handled_access_fs = READ_EXECUTE_ACCESS_ABI_1 | WRITE_ACCESS_ABI_1;
    if abi >= 2 {
        handled_access_fs |= ACCESS_FS_REFER;
    }
    if abi >= 3 {
        handled_access_fs |= ACCESS_FS_TRUNCATE;
    }
    if abi >= 5 {
        handled_access_fs |= ACCESS_FS_IOCTL_DEV;
    }
    handled_access_fs
}

fn query_abi() -> io::Result<i32> {
    // SAFETY: the version-query form requires a null attribute pointer and zero size; both are
    // passed with the fixed version flag and the kernel does not dereference the null pointer.
    let result = unsafe {
        libc::syscall(
            LANDLOCK_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        i32::try_from(result).map_err(|_| io::Error::other("Landlock ABI value overflow"))
    }
}

fn add_directory_rule(ruleset_fd: RawFd, path: &str, access: u64) -> io::Result<()> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)?;
    add_path_beneath_rule(ruleset_fd, directory.as_raw_fd(), access)
}

fn add_null_device_write_rule(ruleset_fd: RawFd) -> io::Result<()> {
    let device = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open("/dev/null")?;
    add_path_beneath_rule(ruleset_fd, device.as_raw_fd(), NULL_DEVICE_WRITE_ACCESS)
}

fn add_path_beneath_rule(ruleset_fd: RawFd, parent_fd: RawFd, access: u64) -> io::Result<()> {
    let rule = PathBeneathAttr {
        allowed_access: access,
        parent_fd,
    };
    // SAFETY: `rule` has the UAPI's packed 12-byte layout and is live for the call; the caller
    // keeps the referenced path descriptor open, while the ruleset descriptor is borrowed.
    let result = unsafe {
        libc::syscall(
            LANDLOCK_ADD_RULE,
            ruleset_fd,
            RULE_PATH_BENEATH,
            std::ptr::addr_of!(rule).cast::<libc::c_void>(),
            0u32,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn abi_unavailable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EINVAL)
    )
}

#[cfg(test)]
mod tests {
    use super::{
        abi_unavailable, apply_broker_no_filesystem_access_policy, broker_handled_access,
        PathBeneathAttr, ACCESS_FS_EXECUTE, ACCESS_FS_IOCTL_DEV, ACCESS_FS_READ_DIR,
        ACCESS_FS_READ_FILE, ACCESS_FS_REFER, ACCESS_FS_TRUNCATE, ACCESS_FS_WRITE_FILE,
        NULL_DEVICE_WRITE_ACCESS, READ_EXECUTE_ACCESS_ABI_1, WRITE_ACCESS_ABI_1,
    };
    use std::fs::OpenOptions;
    use std::io;

    #[test]
    fn write_policy_covers_file_creation_removal_reparenting_and_truncation() {
        assert_eq!(std::mem::size_of::<PathBeneathAttr>(), 12);
        assert_eq!(std::mem::align_of::<PathBeneathAttr>(), 1);
        assert_ne!(WRITE_ACCESS_ABI_1 & (1 << 1), 0);
        assert_ne!(WRITE_ACCESS_ABI_1 & (1 << 4), 0);
        assert_ne!(WRITE_ACCESS_ABI_1 & (1 << 5), 0);
        assert_ne!(WRITE_ACCESS_ABI_1 & (1 << 12), 0);
        assert_ne!(super::ACCESS_FS_REFER, 0);
        assert_ne!(super::ACCESS_FS_TRUNCATE, 0);
        assert_ne!(super::ACCESS_FS_IOCTL_DEV, 0);
    }

    #[test]
    fn null_device_exception_allows_file_writes_without_device_ioctls() {
        assert_eq!(NULL_DEVICE_WRITE_ACCESS, ACCESS_FS_WRITE_FILE);
        assert_eq!(NULL_DEVICE_WRITE_ACCESS & ACCESS_FS_IOCTL_DEV, 0);
    }

    #[test]
    fn broker_policy_handles_read_execution_and_write_rights() {
        assert_eq!(
            READ_EXECUTE_ACCESS_ABI_1,
            ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR
        );
        assert_eq!(
            broker_handled_access(1),
            READ_EXECUTE_ACCESS_ABI_1 | WRITE_ACCESS_ABI_1
        );
        assert_eq!(broker_handled_access(2) & ACCESS_FS_REFER, ACCESS_FS_REFER);
        assert_eq!(
            broker_handled_access(3) & ACCESS_FS_TRUNCATE,
            ACCESS_FS_TRUNCATE
        );
        assert_eq!(
            broker_handled_access(5) & ACCESS_FS_IOCTL_DEV,
            ACCESS_FS_IOCTL_DEV
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broker_filesystem_policy_denies_host_file_reads_and_directory_listing() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;
        use std::thread;
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock precedes Unix epoch")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "rejentt-broker-landlock-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&directory).expect("create broker policy fixture directory");
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .expect("restrict broker policy fixture directory");
        let canary = directory.join("host-only-canary");
        fs::write(&canary, b"host file read must be denied")
            .expect("write broker policy fixture canary");

        // Landlock restricts only the calling thread here. A pre-existing helper owns cleanup so
        // the test can remove its fixture after the restricted thread proves the denial.
        let cleanup_directory = directory.clone();
        let cleanup_canary = canary.clone();
        let (release_cleanup, wait_cleanup) = mpsc::channel();
        let cleanup = thread::spawn(move || {
            if wait_cleanup.recv().is_ok() {
                fs::remove_file(cleanup_canary).expect("remove broker policy canary");
                fs::remove_dir(cleanup_directory).expect("remove broker policy fixture directory");
            }
        });

        let no_new_privs = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        let result = if no_new_privs == 0 {
            match apply_broker_no_filesystem_access_policy() {
                Ok(crate::LandlockSetupStatus::Applied { .. }) => {
                    let file_read_denied =
                        OpenOptions::new()
                            .read(true)
                            .open(&canary)
                            .is_err_and(|error| {
                                matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
                            });
                    let directory_listing_denied = fs::read_dir(&directory).is_err_and(|error| {
                        matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
                    });
                    let file_write_denied = OpenOptions::new()
                        .write(true)
                        .open(&canary)
                        .is_err_and(|error| {
                            matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
                        });
                    Ok(Some((
                        file_read_denied,
                        directory_listing_denied,
                        file_write_denied,
                    )))
                }
                Ok(crate::LandlockSetupStatus::Unavailable { .. }) => Ok(None),
                Err(error) => Err(error),
            }
        } else {
            Err(io::Error::last_os_error())
        };
        let _ = release_cleanup.send(());
        cleanup
            .join()
            .expect("broker policy fixture cleanup thread");

        let Some((file_read_denied, directory_listing_denied, file_write_denied)) =
            result.expect("apply broker filesystem policy")
        else {
            eprintln!("skipped broker filesystem denial probes: Landlock unavailable");
            return;
        };
        assert!(
            file_read_denied,
            "Landlock must deny opening a host file for reading"
        );
        assert!(
            directory_listing_denied,
            "Landlock must deny listing host directories"
        );
        assert!(
            file_write_denied,
            "Landlock must deny opening a host file for writing"
        );
    }

    #[test]
    fn bounded_workspace_rules_allow_copy_writes_without_opening_source_data() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rejentt-bounded-landlock-{}-{unique}",
            std::process::id()
        ));
        let (source, copy, read_only) = (root.join("lower"), root.join("copy"), root.join("read"));
        for dir in [&source, &copy, &read_only] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("canary"), b"original").unwrap();
        }
        let cleanup_root = root.clone();
        let result = std::thread::spawn(move || -> io::Result<Option<()>> {
            // SAFETY: restrict only this disposable worker; the parent owns fixture cleanup.
            if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let state = super::apply_bounded_workspace_allowlist(
                &[],
                &[read_only.to_str().unwrap()],
                &[copy.to_str().unwrap()],
                false,
            )?;
            if !matches!(state, crate::LandlockSetupStatus::Applied { .. }) {
                return Ok(None);
            }
            let denied = |error: io::Error| {
                assert!(matches!(
                    error.raw_os_error(),
                    Some(libc::EACCES | libc::EPERM)
                ));
            };
            assert_eq!(fs::read(read_only.join("canary"))?, b"original");
            denied(fs::write(read_only.join("canary"), b"denied").unwrap_err());
            denied(fs::read(source.join("canary")).unwrap_err());
            denied(fs::read_dir(&source).unwrap_err());
            denied(fs::write(source.join("canary"), b"denied").unwrap_err());
            fs::write(copy.join("canary"), b"copy changed")?;
            assert_eq!(fs::read(copy.join("canary"))?, b"copy changed");
            Ok(Some(()))
        })
        .join();
        let unchanged = fs::read(cleanup_root.join("lower/canary"));
        fs::remove_dir_all(cleanup_root).unwrap();
        if result.unwrap().unwrap().is_none() {
            eprintln!("skipped bounded workspace data checks: Landlock unavailable");
        }
        assert_eq!(unchanged.unwrap(), b"original");
    }

    #[test]
    fn only_kernel_unavailable_probe_errors_are_optional() {
        assert!(abi_unavailable(&io::Error::from_raw_os_error(libc::ENOSYS)));
        assert!(abi_unavailable(&io::Error::from_raw_os_error(
            libc::EOPNOTSUPP
        )));
        assert!(abi_unavailable(&io::Error::from_raw_os_error(libc::EINVAL)));
        assert!(!abi_unavailable(&io::Error::from_raw_os_error(libc::EPERM)));
    }
}
