//! Read-only verification of the isolated network created by stock Bubblewrap.
use std::os::unix::fs::MetadataExt;
use std::{ffi::CStr, io};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Namespace(pub u64, pub u64);

pub(super) fn parse_namespace(value: &str) -> Option<Namespace> {
    let (dev, ino) = value.split_once(':')?;
    let parse = |part: &str| {
        let value = part.parse::<u64>().ok()?;
        (value != 0 && value.to_string() == part).then_some(value)
    };
    Some(Namespace(parse(dev)?, parse(ino)?))
}

pub(super) fn verify(parent: Namespace) -> io::Result<()> {
    let current = std::fs::metadata("/proc/self/ns/net")?;
    verify_namespace(parent, Namespace(current.dev(), current.ino()))?;
    if unsafe { libc::getuid() } == 0
        || unsafe { libc::getgid() } == 0
        || unsafe { libc::geteuid() } == 0
        || unsafe { libc::getegid() } == 0
    {
        return Err(io::Error::other(
            "isolated-loopback requires a non-root identity",
        ));
    }
    verify_loopback_only()?;
    verify_no_default_route()?;
    verify_security_state()
}

fn verify_namespace(parent: Namespace, current: Namespace) -> io::Result<()> {
    if parent == current {
        return Err(io::Error::other("network namespace did not change"));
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
        verify_interface(name, item.ifa_flags)?;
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
    verify_addresses(found_loopback, found_v4, found_v6)
}

fn verify_interface(name: &[u8], flags: u32) -> io::Result<()> {
    if name != b"lo" || flags & libc::IFF_LOOPBACK as u32 == 0 || flags & libc::IFF_UP as u32 == 0 {
        return Err(io::Error::other(
            "only an up loopback interface is permitted",
        ));
    }
    Ok(())
}

fn verify_addresses(found_loopback: bool, found_v4: bool, found_v6: bool) -> io::Result<()> {
    if !found_loopback || !found_v4 || !found_v6 {
        return Err(io::Error::other(
            "loopback must be up with IPv4 and IPv6 addresses",
        ));
    }
    Ok(())
}

fn verify_no_default_route() -> io::Result<()> {
    verify_routes(
        &std::fs::read_to_string("/proc/net/route")?,
        &std::fs::read_to_string("/proc/net/ipv6_route")?,
    )
}

fn verify_routes(ipv4: &str, ipv6: &str) -> io::Result<()> {
    for line in ipv4.lines().skip(1) {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 11 {
            return Err(io::Error::other("malformed IPv4 route"));
        }
        let flags = u32::from_str_radix(fields[3], 16).map_err(io::Error::other)?;
        if fields[1] == "00000000"
            && fields[7] == "00000000"
            && flags & 1 != 0
            && flags & 0x200 == 0
        {
            return Err(io::Error::other("usable IPv4 default route exists"));
        }
    }
    for line in ipv6.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() != 10 {
            return Err(io::Error::other("malformed IPv6 route"));
        }
        let flags = u32::from_str_radix(fields[8], 16).map_err(io::Error::other)?;
        // Linux installs a null ::/0 route with RTF_REJECT on lo. It cannot forward traffic.
        if fields[0] == "00000000000000000000000000000000"
            && fields[1] == "00"
            && flags & 1 != 0
            && flags & 0x200 == 0
        {
            return Err(io::Error::other("usable IPv6 default route exists"));
        }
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
    if field("Seccomp")? != "2"
        || field("NoNewPrivs")? != "1"
        || !zero_capability(field("CapEff")?)
        || !zero_capability(field("CapPrm")?)
        || !zero_capability(field("CapInh")?)
    {
        return Err(io::Error::other(
            "NNP or effective, permitted, or inheritable capability state failed verification",
        ));
    }
    Ok(())
}

struct IfAddrs(*mut libc::ifaddrs);

impl Drop for IfAddrs {
    fn drop(&mut self) {
        unsafe { libc::freeifaddrs(self.0) };
    }
}

fn zero_capability(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|byte| byte == b'0')
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn namespace_is_strict_and_must_differ() {
        assert_eq!(parse_namespace("4:5"), Some(Namespace(4, 5)));
        for value in ["", "4", "0:5", "4:0", "04:5", "4:5:6", "+4:5"] {
            assert!(parse_namespace(value).is_none());
        }
        assert!(verify_namespace(Namespace(4, 5), Namespace(4, 5)).is_err());
        assert!(verify_namespace(Namespace(4, 5), Namespace(4, 6)).is_ok());
    }
    #[test]
    fn both_loopback_addresses_and_up_are_required() {
        assert!(verify_addresses(true, true, true).is_ok());
        for state in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            assert!(verify_addresses(state.0, state.1, state.2).is_err());
        }
    }
    #[test]
    fn additional_or_down_interfaces_are_rejected() {
        let flags = (libc::IFF_UP | libc::IFF_LOOPBACK) as u32;
        assert!(verify_interface(b"lo", flags).is_ok());
        assert!(verify_interface(b"eth0", flags).is_err());
        assert!(verify_interface(b"lo", libc::IFF_LOOPBACK as u32).is_err());
        assert!(verify_interface(b"lo", libc::IFF_UP as u32).is_err());
    }
    #[test]
    fn routes_reject_usable_defaults_and_allow_kernel_null_route() {
        let null = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo";
        assert!(verify_routes("header", null).is_ok());
        assert!(verify_routes("header", &null.replace("00200200", "00000001")).is_err());
        assert!(
            verify_routes("header\nlo 00000000 00000000 0001 0 0 0 00000000 0 0 0", "").is_err()
        );
        assert!(verify_routes("header", "malformed").is_err());
    }
    #[test]
    fn security_state_is_fail_closed() {
        let clean = "Seccomp: 2\nNoNewPrivs: 1\nCapEff: 0000000000000000\nCapPrm: 0000000000000000\nCapInh: 0000000000000000\n";
        assert!(verify_security_status(clean).is_ok());
        for field in ["CapEff", "CapPrm", "CapInh"] {
            assert!(verify_security_status(&clean.replace(
                &format!("{field}: 0000000000000000"),
                &format!("{field}: 0000000000000001")
            ))
            .is_err());
        }
        assert!(verify_security_status(&clean.replace("NoNewPrivs: 1", "NoNewPrivs: 0")).is_err());
        assert!(verify_security_status(&clean.replace("Seccomp: 2", "Seccomp: 0")).is_err());
        assert!(!zero_capability(""));
    }
}
