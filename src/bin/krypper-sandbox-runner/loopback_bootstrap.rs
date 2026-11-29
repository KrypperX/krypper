//! Trusted one-shot namespace setup used only by the fixed isolated-loopback profile.

use std::ffi::CStr;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

const MARKER: &str = "--krypper-isolated-loopback-bootstrap-v1";
const BWRAP: &str = "/usr/bin/bwrap";
const IFNAMSIZ: usize = 16;
const IFREQ_DATA_SIZE: usize = 24;
const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

pub(super) fn is_bootstrap_invocation(arguments: &[String]) -> bool {
    arguments.get(1).is_some_and(|argument| argument == MARKER)
}

pub(super) fn run(arguments: &[String]) -> i32 {
    run_with(arguments, prepare_loopback_namespace, |bwrap_arguments| {
        let error = Command::new(BWRAP).args(bwrap_arguments).exec();
        Err(error)
    })
}

fn run_with(
    arguments: &[String],
    prepare: impl FnOnce() -> io::Result<()>,
    exec: impl FnOnce(&[String]) -> io::Result<()>,
) -> i32 {
    let result = (|| {
        let bwrap_arguments = parse_arguments(arguments)?;
        prepare()?;
        exec(bwrap_arguments)
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("isolated-loopback bootstrap failed before payload: {error}");
            125
        }
    }
}

fn parse_arguments(arguments: &[String]) -> io::Result<&[String]> {
    if arguments.len() < 5
        || arguments[1] != MARKER
        || arguments[2] != "--"
        || arguments[3] != BWRAP
        || arguments.len() > 1024
        || arguments.iter().any(|argument| {
            argument.is_empty() || argument.len() > 4096 || argument.chars().any(char::is_control)
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixed bootstrap arguments are invalid",
        ));
    }
    Ok(&arguments[4..])
}

fn prepare_loopback_namespace() -> io::Result<()> {
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    if uid == 0 || gid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "isolated-loopback bootstrap requires a non-root host identity",
        ));
    }
    let parent_netns = step(
        "read parent network namespace",
        std::fs::read_link("/proc/self/ns/net"),
    )?;
    // Create both namespaces in one operation. Network configuration is performed only after
    // this new user namespace owns the new network namespace.
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) } != 0 {
        return step(
            "unshare user and network namespaces",
            Err(io::Error::last_os_error()),
        );
    }
    let current_netns = step(
        "read new network namespace",
        std::fs::read_link("/proc/self/ns/net"),
    )?;
    if current_netns == parent_netns {
        return Err(io::Error::other("network namespace did not change"));
    }
    step(
        "write setgroups",
        std::fs::write("/proc/self/setgroups", b"deny"),
    )?;
    step(
        "write uid_map",
        std::fs::write("/proc/self/uid_map", format!("0 {uid} 1\n")),
    )?;
    step(
        "write gid_map",
        std::fs::write("/proc/self/gid_map", format!("0 {gid} 1\n")),
    )?;

    if unsafe { libc::getuid() } != 0 || unsafe { libc::getgid() } != 0 {
        return Err(io::Error::other("namespace identity mapping is incomplete"));
    }
    step("enable IPv6 on loopback", enable_namespace_ipv6())?;
    step("bring loopback up", bring_loopback_up())?;
    step("verify loopback interfaces", verify_loopback_only())?;
    step("verify no default route", verify_no_default_route())?;

    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return step("set no_new_privs", Err(io::Error::last_os_error()));
    }
    step("clear capability sets", clear_capability_sets())?;
    step("verify security state", verify_security_state())?;
    Ok(())
}

/// Name the failing setup step. The error kind is preserved and setup still fails closed.
fn step<T>(name: &str, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))
}

fn enable_namespace_ipv6() -> io::Result<()> {
    // This proc path is network-namespace scoped. Failure is closed because IPv6 loopback is
    // part of the profile contract and must not be silently omitted.
    std::fs::write("/proc/sys/net/ipv6/conf/lo/disable_ipv6", b"0")
}

#[repr(C)]
struct IfReq {
    name: [libc::c_char; IFNAMSIZ],
    data: [u8; IFREQ_DATA_SIZE],
}

fn bring_loopback_up() -> io::Result<()> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let _fd = Fd(fd);
    let mut request = IfReq {
        name: [0; IFNAMSIZ],
        data: [0; IFREQ_DATA_SIZE],
    };
    request.name[0] = b'l' as libc::c_char;
    request.name[1] = b'o' as libc::c_char;
    if unsafe { libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut request) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = u16::from_ne_bytes([request.data[0], request.data[1]]);
    if flags & (libc::IFF_UP as u16) == 0 {
        request.data[..2].copy_from_slice(&(flags | libc::IFF_UP as u16).to_ne_bytes());
        if unsafe { libc::ioctl(fd, libc::SIOCSIFFLAGS, &request) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn verify_loopback_only() -> io::Result<()> {
    let mut interfaces = std::mem::MaybeUninit::<*mut libc::ifaddrs>::uninit();
    // SAFETY: the pointer addresses writable storage for the list head.
    if unsafe { libc::getifaddrs(interfaces.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful getifaddrs call has written the list head.
    let interfaces = unsafe { interfaces.assume_init() };
    let _interfaces = IfAddrs(interfaces);
    let mut found_v4 = false;
    let mut found_v6 = false;
    let mut found_loopback = false;
    let mut cursor = interfaces;
    // SAFETY: each node is either null or part of the getifaddrs list, which `_interfaces` keeps
    // allocated until after this loop.
    while let Some(item) = unsafe { cursor.as_ref() } {
        if item.ifa_name.is_null() {
            return Err(io::Error::other("interface has no name"));
        }
        let name = unsafe { CStr::from_ptr(item.ifa_name) }.to_bytes();
        if name != b"lo" || item.ifa_flags & libc::IFF_LOOPBACK as u32 == 0 {
            return Err(io::Error::other("non-loopback interface exists"));
        }
        if item.ifa_flags & libc::IFF_UP as u32 != 0 {
            found_loopback = true;
        }
        if item.ifa_addr.is_null() {
            cursor = item.ifa_next;
            continue;
        }
        match unsafe { (*item.ifa_addr).sa_family as libc::c_int } {
            libc::AF_INET => {
                let address = unsafe { &*(item.ifa_addr.cast::<libc::sockaddr_in>()) };
                if address.sin_addr.s_addr.to_ne_bytes() != [127, 0, 0, 1] {
                    return Err(io::Error::other("unexpected IPv4 address on loopback"));
                }
                found_v4 = true;
            }
            libc::AF_INET6 => {
                let address = unsafe { &*(item.ifa_addr.cast::<libc::sockaddr_in6>()) };
                if address.sin6_addr.s6_addr != [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1] {
                    return Err(io::Error::other("unexpected IPv6 address on loopback"));
                }
                found_v6 = true;
            }
            _ => {}
        }
        cursor = item.ifa_next;
    }
    if !found_loopback || !found_v4 || !found_v6 {
        return Err(io::Error::other(
            "loopback must be up with IPv4 and IPv6 addresses",
        ));
    }
    Ok(())
}

fn verify_no_default_route() -> io::Result<()> {
    let ipv4 = std::fs::read_to_string("/proc/net/route")?;
    if ipv4.lines().skip(1).any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|destination| destination == "00000000")
    }) {
        return Err(io::Error::other(
            "IPv4 default route exists in loopback namespace",
        ));
    }
    let ipv6 = std::fs::read_to_string("/proc/net/ipv6_route")?;
    if ipv6.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|prefix_length| prefix_length == "00")
    }) {
        return Err(io::Error::other(
            "IPv6 default route exists in loopback namespace",
        ));
    }
    Ok(())
}

#[repr(C)]
struct CapabilityHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Default)]
struct CapabilityData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

fn clear_capability_sets() -> io::Result<()> {
    let header = CapabilityHeader {
        version: CAPABILITY_VERSION_3,
        pid: 0,
    };
    let data = [CapabilityData::default(), CapabilityData::default()];
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn verify_security_state() -> io::Result<()> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    verify_security_status(&status)
}

fn verify_security_status(status: &str) -> io::Result<()> {
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}:")))
            .map(str::trim)
            .ok_or_else(|| io::Error::other(format!("{name} is missing from process status")))
    };
    if field("NoNewPrivs")? != "1"
        || !field("CapEff")?.bytes().all(|byte| byte == b'0')
        || !field("CapPrm")?.bytes().all(|byte| byte == b'0')
        || !field("CapInh")?.bytes().all(|byte| byte == b'0')
    {
        return Err(io::Error::other(
            "NNP or effective, permitted, or inheritable capability state failed verification",
        ));
    }
    Ok(())
}

struct Fd(libc::c_int);

impl Drop for Fd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

struct IfAddrs(*mut libc::ifaddrs);

impl Drop for IfAddrs {
    fn drop(&mut self) {
        unsafe { libc::freeifaddrs(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_bootstrap_invocation, parse_arguments, run_with, verify_security_status, BWRAP, MARKER,
    };
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn invocation() -> Vec<String> {
        ["/proc/self/fd/206", MARKER, "--", BWRAP, "--unshare-user"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn accepts_only_the_fixed_bootstrap_prefix() {
        let arguments = invocation();
        assert!(is_bootstrap_invocation(&arguments));
        assert_eq!(parse_arguments(&arguments).unwrap(), ["--unshare-user"]);

        let mut invalid = arguments;
        invalid[3] = "/bin/sh".to_owned();
        assert_eq!(
            parse_arguments(&invalid).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn setup_failure_returns_before_exec_can_start_bwrap_or_payload() {
        let executed = AtomicBool::new(false);
        let status = run_with(
            &invocation(),
            || {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected setup failure",
                ))
            },
            |_| {
                executed.store(true, Ordering::SeqCst);
                Ok(())
            },
        );

        assert_eq!(status, 125);
        assert!(!executed.load(Ordering::SeqCst));
    }

    #[test]
    fn security_state_requires_nnp_and_empty_effective_permitted_and_inheritable_caps() {
        let clean = "NoNewPrivs:\t1\nCapEff:\t0000000000000000\nCapPrm:\t0000000000000000\nCapInh:\t0000000000000000\n";
        assert!(verify_security_status(clean).is_ok());

        let inheritable = clean.replace("CapInh:\t0000000000000000", "CapInh:\t0000000000000001");
        assert!(verify_security_status(&inheritable).is_err());

        let no_nnp = clean.replace("NoNewPrivs:\t1", "NoNewPrivs:\t0");
        assert!(verify_security_status(&no_nnp).is_err());
    }
}
