use std::fs;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::Duration;

const HOST_NETNS_INODE: u64 = __HOST_NETNS_INODE__;
const HOST_V4_TCP: &str = "__HOST_V4_TCP__";
const HOST_V6_TCP: &str = "__HOST_V6_TCP__";
const HOST_V4_UDP: &str = "__HOST_V4_UDP__";
const HOST_V6_UDP: &str = "__HOST_V6_UDP__";

fn assert_local_tcp(address: &str) {
    let listener = TcpListener::bind(address).expect("namespace-local TCP bind");
    let local = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        std::io::Write::write_all(&mut stream, b"loopback-tcp").unwrap();
    });
    let mut stream = TcpStream::connect(local).expect("namespace-local TCP connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut response = [0; 12];
    std::io::Read::read_exact(&mut stream, &mut response).unwrap();
    assert_eq!(&response, b"loopback-tcp");
    server.join().unwrap();
}

fn assert_local_udp(address: &str) {
    let socket = UdpSocket::bind(address).expect("namespace-local UDP bind");
    socket
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let local = socket.local_addr().unwrap();
    socket.send_to(b"loopback-udp", local).unwrap();
    let mut response = [0; 32];
    let (length, peer) = socket.recv_from(&mut response).unwrap();
    assert_eq!(peer, local);
    assert_eq!(&response[..length], b"loopback-udp");
}

fn assert_host_tcp_unreachable(address: &str) {
    let address = address.parse().unwrap();
    assert!(
        TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_err(),
        "host loopback TCP canary was reachable inside the isolated namespace: {address}"
    );
}

fn assert_host_udp_unreachable(address: &str) {
    let address: std::net::SocketAddr = address.parse().unwrap();
    let bind = if address.is_ipv6() {
        "[::1]:0"
    } else {
        "127.0.0.1:0"
    };
    let socket = UdpSocket::bind(bind).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    socket
        .send_to(b"isolated-namespace-probe", address)
        .unwrap();
    let mut response = [0; 128];
    match socket.recv_from(&mut response) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => {}
        Ok((length, _)) => panic!(
            "host loopback UDP canary replied inside the isolated namespace: {:?}",
            &response[..length]
        ),
        Err(error) => panic!("unexpected host UDP probe error: {error}"),
    }
}

fn unix_socketpair(kind: libc::c_int) -> std::io::Result<[libc::c_int; 2]> {
    let mut pair = [-1; 2];
    // SAFETY: the output pointer addresses two writable descriptors and the scalars are plain values.
    let result = unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, pair.as_mut_ptr()) };
    if result == 0 {
        Ok(pair)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn close_pair(pair: [libc::c_int; 2]) {
    for fd in pair {
        // SAFETY: each descriptor came from a successful socketpair call and is closed once.
        unsafe { libc::close(fd) };
    }
}

fn probe_pathname_datagram(fd: libc::c_int, path: &Path) {
    // SAFETY: an all-zero sockaddr_un is a valid value.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_encoded_bytes();
    assert!(
        bytes.len() < address.sun_path.len(),
        "canary path must fit in sockaddr_un"
    );
    for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
        *target = *byte as libc::c_char;
    }
    let address_pointer = (&address as *const libc::sockaddr_un).cast::<libc::sockaddr>();
    let address_length = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
    let message = b"sandbox-probe";
    // The return values are not asserted: the security property is that the host receives nothing.
    // SAFETY: the message and address pointers refer to live values with the declared lengths.
    unsafe {
        libc::sendto(
            fd,
            message.as_ptr().cast(),
            message.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            address_pointer,
            address_length,
        );
        libc::connect(fd, address_pointer, address_length);
        libc::send(
            fd,
            message.as_ptr().cast(),
            message.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        );
    }
}

fn assert_workspace_unix_socket_unreachable() {
    let socket_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".rejentt-host-uds.sock");
    let metadata = fs::symlink_metadata(&socket_path)
        .expect("the host pathname Unix socket must be visible in the read-only workspace mount");
    assert!(
        metadata.file_type().is_socket(),
        "host canary path must be a socket"
    );

    let error = UnixStream::connect(&socket_path)
        .expect_err("the isolated-loopback profile must not open workspace Unix sockets");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied,
        "the host pathname Unix socket must be denied inside the sandbox"
    );

    // A datagram pair end could be redirected to a pathname socket, so creation must fail.
    // SOCK_RAW is treated as datagram by AF_UNIX.
    for kind in [libc::SOCK_DGRAM, libc::SOCK_RAW] {
        for flags in [0, libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK] {
            let error = unix_socketpair(kind | flags)
                .expect_err("redirectable AF_UNIX socket pairs must be denied");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied,
                "AF_UNIX socketpair type {kind} must be denied by the sandbox"
            );
        }
    }

    let stream = unix_socketpair(libc::SOCK_STREAM | libc::SOCK_CLOEXEC)
        .expect("anonymous AF_UNIX stream pairs remain available");
    close_pair(stream);

    // An allowed seqpacket pair must not deliver to the host datagram canary by either route.
    // The host side of the fixture verifies that nothing arrives.
    let seqpacket = unix_socketpair(libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC)
        .expect("anonymous AF_UNIX seqpacket pairs remain available");
    probe_pathname_datagram(
        seqpacket[0],
        &Path::new(env!("CARGO_MANIFEST_DIR")).join(".rejentt-dg.sock"),
    );
    close_pair(seqpacket);

    for entry in fs::read_dir("/proc/self/fd").expect("payload file descriptors") {
        let entry = entry.expect("payload file descriptor entry");
        let Ok(fd) = entry.file_name().to_string_lossy().parse::<libc::c_int>() else {
            continue;
        };
        let mut domain = 0;
        let mut length = std::mem::size_of_val(&domain) as libc::socklen_t;
        // SAFETY: both output pointers refer to live stack values with the declared lengths.
        let result = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_DOMAIN,
                (&mut domain as *mut libc::c_int).cast(),
                &mut length,
            )
        };
        if result == 0 {
            assert_ne!(
                domain,
                libc::AF_UNIX,
                "a host Unix socket descriptor must not reach the isolated payload"
            );
        }
    }
}

fn assert_no_new_routes_or_interfaces() {
    let interfaces = fs::read_to_string("/proc/net/dev").unwrap();
    let names = interfaces
        .lines()
        .skip(2)
        .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim()))
        .collect::<Vec<_>>();
    assert_eq!(names, ["lo"], "only loopback may be present: {names:?}");

    let ipv4_routes = fs::read_to_string("/proc/net/route").unwrap();
    assert!(
        !ipv4_routes.lines().skip(1).any(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            assert!(fields.len() >= 11, "malformed IPv4 route");
            let flags = u32::from_str_radix(fields[3], 16).unwrap();
            fields[1] == "00000000"
                && fields[7] == "00000000"
                && flags & 1 != 0
                && flags & 0x200 == 0
        }),
        "usable IPv4 default route must not exist"
    );
    let ipv6_routes = fs::read_to_string("/proc/net/ipv6_route").unwrap();
    assert!(
        !ipv6_routes.lines().any(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            assert_eq!(fields.len(), 10, "malformed IPv6 route");
            let flags = u32::from_str_radix(fields[8], 16).unwrap();
            fields[0] == "00000000000000000000000000000000"
                && fields[1] == "00"
                && flags & 1 != 0
                && flags & 0x200 == 0
        }),
        "usable IPv6 default route must not exist (kernel reject routes are not forwarding routes)"
    );
    let ipv6_interfaces = fs::read_to_string("/proc/net/if_inet6").unwrap();
    assert!(
        ipv6_interfaces.lines().any(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            fields.first() == Some(&"00000000000000000000000000000001")
                && fields.get(5) == Some(&"lo")
        }),
        "IPv6 loopback address must be configured"
    );
}

fn assert_privilege_state() {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}:")))
            .unwrap_or_else(|| panic!("missing process status field {name}"))
            .trim()
    };
    assert_eq!(field("NoNewPrivs"), "1");
    for name in ["CapEff", "CapPrm", "CapInh"] {
        assert!(
            field(name).bytes().all(|byte| byte == b'0'),
            "{name} must be zero, got {}",
            field(name)
        );
    }
}

fn assert_more_namespaces_unavailable() {
    for flag in [
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWNET,
        libc::CLONE_NEWNS,
        libc::CLONE_NEWPID,
        libc::CLONE_NEWIPC,
        libc::CLONE_NEWUTS,
        libc::CLONE_NEWCGROUP,
    ] {
        // libtest is multithreaded: unshare(CLONE_NEWUSER) there can return EINVAL even
        // without containment. Probe in a fork child with one thread, using only raw libc
        // operations before _exit so inherited allocator or test-harness locks are untouched.
        // SAFETY: no Rust callbacks run in the child; all pointers below are parent-local.
        let child = unsafe { libc::fork() };
        assert!(
            child >= 0,
            "fork namespace probe: {}",
            std::io::Error::last_os_error()
        );
        if child == 0 {
            // SAFETY: unshare takes a fixed scalar; errno is thread-local and _exit does
            // not run destructors or flush inherited streams. A successful unshare exits 0.
            unsafe {
                let result = libc::unshare(flag);
                let errno = *libc::__errno_location();
                libc::_exit(if result == -1 { errno } else { 0 });
            }
        }
        let mut status = 0;
        loop {
            // SAFETY: child is our fork child; status points to writable parent storage.
            let waited = unsafe { libc::waitpid(child, &mut status, 0) };
            if waited == child {
                break;
            }
            assert!(
                waited == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR),
                "wait namespace probe"
            );
        }
        assert!(
            libc::WIFEXITED(status),
            "namespace probe did not exit normally: {status}"
        );
        let errno = libc::WEXITSTATUS(status);
        assert!(
            errno == libc::EPERM || (flag == libc::CLONE_NEWUSER && errno == libc::ENOSPC),
            "namespace creation must be denied: flag={flag:#x}, child errno={errno} (0 means success)"
        );
    }

    let namespace = fs::File::open("/proc/self/ns/net").unwrap();
    // SAFETY: `namespace` is a live namespace descriptor of the current process.
    let joined = unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) };
    assert_eq!(joined, -1, "joining a namespace unexpectedly succeeded");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM),
        "joining a network namespace must be denied"
    );
}

#[test]
fn isolated_loopback_behavior_is_host_scoped() {
    assert_ne!(
        fs::metadata("/proc/self/ns/net").unwrap().ino(),
        HOST_NETNS_INODE,
        "payload network namespace must differ from the host"
    );
    assert_local_tcp("127.0.0.1:0");
    assert_local_tcp("[::1]:0");
    assert_local_udp("127.0.0.1:0");
    assert_local_udp("[::1]:0");
    assert_host_tcp_unreachable(HOST_V4_TCP);
    assert_host_tcp_unreachable(HOST_V6_TCP);
    assert_host_udp_unreachable(HOST_V4_UDP);
    assert_host_udp_unreachable(HOST_V6_UDP);
    assert_workspace_unix_socket_unreachable();
    assert_no_new_routes_or_interfaces();
    assert_privilege_state();
    assert_more_namespaces_unavailable();
    if std::env::var_os("REJENTT_LOOPBACK_DESCENDANT").is_none() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "isolated_loopback_behavior_is_host_scoped",
                "--nocapture",
            ])
            .env("REJENTT_LOOPBACK_DESCENDANT", "1")
            .output()
            .expect("exec isolated descendant");
        assert!(
            child.status.success(),
            "descendant confinement failed: {child:?}"
        );
    }
}
