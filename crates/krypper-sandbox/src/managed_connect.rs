//! Strict destination contract and HTTP CONNECT parsing for the optional managed route.
//!
//! The public request is deliberately narrower than the eventual network policy vocabulary: it
//! binds one canonical DNS name and one TCP port. This module does not create grants or launch a
//! broker; callers must use the existing Tools authorization boundary before selecting it.

use std::net::IpAddr;
#[cfg(target_os = "linux")]
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::NonZeroU16;

/// One exact DNS name and TCP port permitted by a managed CONNECT request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedConnectPolicy {
    hostname: String,
    port: NonZeroU16,
}

/// Why an exact managed CONNECT policy is invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagedConnectPolicyError {
    InvalidHostname,
    InvalidPort,
}

impl ManagedConnectPolicy {
    /// Canonicalize a DNS hostname to lowercase ASCII and bind it to a nonzero TCP port.
    ///
    /// This rejects IP literals and ambiguous or non-ASCII host spellings. IDNA conversion must
    /// be explicit at the caller boundary; the sandbox never guesses how a Unicode name maps to
    /// DNS.
    pub fn new(hostname: &str, port: u16) -> Result<Self, ManagedConnectPolicyError> {
        let hostname = canonical_dns_name(hostname)?;
        let port = NonZeroU16::new(port).ok_or(ManagedConnectPolicyError::InvalidPort)?;
        Ok(Self { hostname, port })
    }

    /// Canonical lowercase DNS name.
    pub fn hostname(&self) -> &str {
        &self.hostname
    }

    /// Exact authorized TCP port.
    pub fn port(&self) -> u16 {
        self.port.get()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn permits(&self, hostname: &str, port: u16) -> bool {
        canonical_dns_name(hostname).is_ok_and(|name| name == self.hostname) && port == self.port()
    }
}

/// A parsed CONNECT request with a canonical DNS target.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ConnectRequest {
    pub(crate) hostname: String,
    pub(crate) port: u16,
}

#[cfg(target_os = "linux")]
pub(crate) const MAX_CONNECT_HEADER_BYTES: usize = 8 * 1024;
#[cfg(target_os = "linux")]
pub(crate) const MAX_CONNECT_HEADERS: usize = 32;
#[cfg(target_os = "linux")]
const MAX_RESOLVED_ADDRESSES: usize = 8;

pub(crate) fn canonical_dns_name(value: &str) -> Result<String, ManagedConnectPolicyError> {
    if value.is_empty()
        || value.len() > 254
        || !value.is_ascii()
        || value.bytes().any(|byte| {
            byte.is_ascii_whitespace()
                || matches!(
                    byte,
                    b'/' | b'\\' | b'@' | b'[' | b']' | b':' | b'%' | b'?' | b'#'
                )
        })
    {
        return Err(ManagedConnectPolicyError::InvalidHostname);
    }

    let without_root_dot = value.strip_suffix('.').unwrap_or(value);
    if without_root_dot.is_empty() || without_root_dot.len() > 253 {
        return Err(ManagedConnectPolicyError::InvalidHostname);
    }
    let lowered = without_root_dot.to_ascii_lowercase();
    if lowered.parse::<IpAddr>().is_ok()
        || lowered
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        || !lowered.contains('.')
    {
        return Err(ManagedConnectPolicyError::InvalidHostname);
    }
    let valid = lowered.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    if !valid {
        return Err(ManagedConnectPolicyError::InvalidHostname);
    }
    Ok(lowered)
}

#[cfg(target_os = "linux")]
fn absolute_dns_name(hostname: &str) -> String {
    // A trailing root label prevents libc resolver search domains from changing the meaning of
    // an exact user-approved name after a direct lookup misses.
    format!("{hostname}.")
}

#[cfg(target_os = "linux")]
pub(crate) fn parse_connect_request(bytes: &[u8]) -> Result<ConnectRequest, ()> {
    if bytes.is_empty() || bytes.len() > MAX_CONNECT_HEADER_BYTES || !bytes.ends_with(b"\r\n\r\n") {
        return Err(());
    }
    let mut headers = [httparse::EMPTY_HEADER; MAX_CONNECT_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    let consumed = match request.parse(bytes).map_err(|_| ())? {
        httparse::Status::Complete(consumed) => consumed,
        httparse::Status::Partial => return Err(()),
    };
    if consumed != bytes.len() || request.method != Some("CONNECT") || request.version != Some(1) {
        return Err(());
    }
    let target = request.path.ok_or(())?;
    let (hostname, port) = parse_authority(target)?;
    let mut host_header = None;
    for header in request.headers.iter() {
        if header.name.eq_ignore_ascii_case("host") {
            if host_header.is_some() {
                return Err(());
            }
            host_header = Some(header.value);
        } else if header.name.eq_ignore_ascii_case("content-length")
            || header.name.eq_ignore_ascii_case("transfer-encoding")
            || header.name.eq_ignore_ascii_case("proxy-authorization")
        {
            return Err(());
        }
        if request
            .headers
            .iter()
            .filter(|candidate| candidate.name.eq_ignore_ascii_case(header.name))
            .count()
            != 1
        {
            return Err(());
        }
    }
    let host_header = std::str::from_utf8(host_header.ok_or(())?).map_err(|_| ())?;
    let (header_host, header_port) = parse_authority(host_header)?;
    if header_host != hostname || header_port != port {
        return Err(());
    }
    Ok(ConnectRequest { hostname, port })
}

#[cfg(target_os = "linux")]
fn parse_authority(value: &str) -> Result<(String, u16), ()> {
    let (hostname, port) = value.rsplit_once(':').ok_or(())?;
    if hostname.contains(':')
        || port.is_empty()
        || (port.len() > 1 && port.starts_with('0'))
        || !port.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(());
    }
    let port = port.parse::<u16>().map_err(|_| ())?;
    if port == 0 {
        return Err(());
    }
    let hostname = canonical_dns_name(hostname).map_err(|_| ())?;
    Ok((hostname, port))
}

/// Reject addresses that are not suitable for default public Internet egress.
///
/// This is intentionally conservative. Explicit private/local exceptions require a distinct
/// host-owned policy and are not implied by a hostname allow rule.
#[cfg(target_os = "linux")]
pub(crate) fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

#[cfg(target_os = "linux")]
fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let octets = address.octets();
    let (a, b, c, d) = (octets[0], octets[1], octets[2], octets[3]);
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        // Azure reserves this globally routed address for host platform services.
        || address == Ipv4Addr::new(168, 63, 129, 16)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && (b == 0 || b == 168))
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224
        || (a == 255 && b == 255 && c == 255 && d == 255))
}

#[cfg(target_os = "linux")]
fn is_public_ipv6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    let is_documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    let is_unique_local = segments[0] & 0xfe00 == 0xfc00;
    let is_link_local = segments[0] & 0xffc0 == 0xfe80;
    let mapped = address.to_ipv4_mapped();
    let is_protocol_assignment = segments[0] == 0x2001 && (segments[1] & 0xfe00) == 0;
    let is_6to4 = segments[0] == 0x2002;
    let is_documentation_3fff = segments[0] == 0x3fff && (segments[1] & 0xfff0) == 0;
    !address.is_unspecified()
        && !address.is_loopback()
        && !is_documentation
        && !is_protocol_assignment
        && !is_6to4
        && !is_documentation_3fff
        && !is_unique_local
        && !is_link_local
        && !address.is_multicast()
        && mapped.is_none_or(is_public_ipv4)
        && segments[0] & 0xe000 == 0x2000
}

/// Run the fixed host-side CONNECT broker. This entry point is used only by its pinned helper
/// executable and consumes one listener descriptor from stdin through SCM_RIGHTS.
#[doc(hidden)]
#[cfg(target_os = "linux")]
pub fn run_broker_from_stdin(hostname: &str, port: u16) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    const BROKER_READY_TIMEOUT: Duration = Duration::from_secs(10);
    close_broker_executable_descriptor()?;
    let policy = ManagedConnectPolicy::new(hostname, port).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid managed CONNECT target",
        )
    })?;
    // Resolve the host-approved name once before filesystem confinement. The resulting socket
    // addresses are pinned for every request, so CONNECT clients cannot trigger later DNS reads
    // or rebind the destination after setup.
    let addresses = resolve_authorized_addresses(&SystemConnector, &policy)?;
    close_nonstandard_descriptors()?;
    crate::seccomp::install_managed_connect_broker_filter()?;
    let seccomp_applied = true;
    let landlock_abi = match crate::landlock::apply_broker_no_filesystem_access_policy()? {
        crate::LandlockSetupStatus::Applied { abi } => abi,
        crate::LandlockSetupStatus::Unavailable { abi } => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!(
                    "managed network broker requires filesystem access confinement (ABI {abi:?})"
                ),
            ));
        }
    };
    // SAFETY: the broker is launched with exactly one connected UnixStream at stdin. Ownership of
    // descriptor 0 transfers to this value for the duration of the broker process.
    let mut handoff = unsafe { UnixStream::from_raw_fd(0) };
    handoff.set_read_timeout(Some(BROKER_READY_TIMEOUT))?;
    handoff.set_write_timeout(Some(BROKER_READY_TIMEOUT))?;
    let listener = receive_listener(&handoff)?;
    let local = listener.local_addr()?;
    if local.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) || local.port() == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "managed listener is not bound to an ephemeral loopback port",
        ));
    }
    let ready = crate::runner_protocol::BrokerReady {
        landlock_abi,
        filesystem_confined: true,
        seccomp_applied,
        proxy_port: local.port(),
    };
    handoff.write_all(&crate::runner_protocol::encode_broker_ready(ready))?;
    drop(handoff);
    serve_connect(listener, policy, addresses)
}

#[cfg(target_os = "linux")]
fn close_broker_executable_descriptor() -> std::io::Result<()> {
    let descriptor = crate::runner_contract::MANAGED_CONNECT_BROKER_EXEC_FD;
    // SAFETY: this fixed descriptor is retained only to exec the pinned broker image. The image
    // is already running, so closing it removes the broker's only inherited regular-file handle.
    if unsafe { libc::close(descriptor) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn close_nonstandard_descriptors() -> std::io::Result<()> {
    // The broker keeps only its control stream on stdin and /dev/null on stdout/stderr. Close
    // resolver sockets/files and any other inherited descriptors before applying Landlock.
    // SAFETY: close_range receives a fixed inclusive range of nonstandard descriptors and no
    // pointer arguments; descriptor 0 is the control socket used for listener handoff.
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn hand_listener_to_broker(
    handoff_fd: std::os::fd::RawFd,
    listener: &std::net::TcpListener,
) -> std::io::Result<crate::runner_protocol::BrokerReady> {
    use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    use std::io::{IoSlice, Read};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd, FromRawFd};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    const HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);
    // SAFETY: the fixed runner owns descriptor `handoff_fd` and transfers it to this stream.
    let mut handoff = unsafe { UnixStream::from_raw_fd(handoff_fd) };
    handoff.set_read_timeout(Some(HANDOFF_TIMEOUT))?;
    handoff.set_write_timeout(Some(HANDOFF_TIMEOUT))?;
    let marker = *b"L";
    let iov = [IoSlice::new(&marker)];
    let listener_fds = [listener.as_fd()];
    let mut send_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut send_space);
    if !control.push(SendAncillaryMessage::ScmRights(&listener_fds)) {
        return Err(std::io::Error::other(
            "managed listener descriptor frame overflow",
        ));
    }
    let sent =
        sendmsg(&handoff, &iov, &mut control, SendFlags::empty()).map_err(std::io::Error::from)?;
    if sent != marker.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "managed listener handoff was incomplete",
        ));
    }
    let mut frame = [0u8; crate::runner_protocol::BROKER_READY_FRAME_LEN];
    handoff.read_exact(&mut frame)?;
    let ready = crate::runner_protocol::decode_broker_ready(&frame)?;
    let mut trailing = [0u8; 1];
    if handoff.read(&mut trailing)? != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed network broker returned trailing readiness data",
        ));
    }
    if ready.proxy_port != listener.local_addr()?.port() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed network broker readiness port does not match the listener",
        ));
    }
    Ok(ready)
}

#[cfg(target_os = "linux")]
fn receive_listener(
    handoff: &std::os::unix::net::UnixStream,
) -> std::io::Result<std::net::TcpListener> {
    use rustix::net::{recvmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags};
    use std::io::IoSliceMut;
    use std::mem::MaybeUninit;
    use std::os::fd::FromRawFd;
    use std::os::fd::IntoRawFd;

    let mut marker = [0u8; 1];
    let mut iov = [IoSliceMut::new(&mut marker)];
    let mut recv_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut recv_space);
    let message = recvmsg(handoff, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC)
        .map_err(std::io::Error::from)?;
    let mut descriptors = Vec::with_capacity(1);
    let mut unexpected_ancillary = false;
    for ancillary in control.drain() {
        match ancillary {
            RecvAncillaryMessage::ScmRights(received) => descriptors.extend(received),
            _ => unexpected_ancillary = true,
        }
    }
    if message.bytes != 1
        || marker != *b"L"
        || message.flags.contains(ReturnFlags::CTRUNC)
        || message.flags.contains(ReturnFlags::TRUNC)
        || unexpected_ancillary
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed listener handoff frame is malformed",
        ));
    }
    if descriptors.len() != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "managed listener handoff must contain exactly one descriptor",
        ));
    }
    let descriptor = descriptors.pop().expect("one descriptor was checked");
    // SAFETY: the descriptor came from exactly one SCM_RIGHTS message and is validated as the
    // only transferred descriptor; TcpListener takes unique ownership and verifies its type via
    // local_addr before the broker signals readiness.
    let listener = unsafe { std::net::TcpListener::from_raw_fd(descriptor.into_raw_fd()) };
    Ok(listener)
}

#[cfg(target_os = "linux")]
fn serve_connect(
    listener: std::net::TcpListener,
    policy: ManagedConnectPolicy,
    addresses: Vec<std::net::SocketAddr>,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread;

    const WORKERS: usize = 4;
    const MAX_ACCEPTED: usize = 64;
    let bytes = Arc::new(AtomicUsize::new(0));
    let addresses = Arc::new(addresses);
    let (sender, receiver) = mpsc::sync_channel::<std::net::TcpStream>(WORKERS);
    let receiver = Arc::new(Mutex::new(receiver));
    let mut workers = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let receiver = Arc::clone(&receiver);
        let policy = policy.clone();
        let addresses = Arc::clone(&addresses);
        let bytes = Arc::clone(&bytes);
        workers.push(thread::spawn(move || loop {
            let received = {
                let receiver = receiver.lock().expect("broker queue lock");
                receiver.recv()
            };
            let stream = match received {
                Ok(stream) => stream,
                Err(_) => break,
            };
            handle_connect(stream, &policy, &addresses, &bytes);
        }));
    }

    let mut accepted = 0usize;
    for incoming in listener.incoming() {
        let mut stream = incoming?;
        accepted += 1;
        if accepted > MAX_ACCEPTED {
            let _ = stream.write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            break;
        }
        if !stream
            .peer_addr()
            .is_ok_and(|address| address.ip().is_loopback())
        {
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            continue;
        }
        if sender.try_send(stream).is_err() {
            // The stream is dropped on saturation; no unbounded queue or per-connection process
            // is created. A rejected connection never reaches DNS or the host network.
        }
    }
    drop(sender);
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn handle_connect(
    client: std::net::TcpStream,
    policy: &ManagedConnectPolicy,
    addresses: &[std::net::SocketAddr],
    bytes: &std::sync::atomic::AtomicUsize,
) {
    handle_connect_with(client, policy, addresses, bytes, &SystemConnector);
}

#[cfg(target_os = "linux")]
trait ConnectBackend {
    fn resolve(&self, hostname: &str, port: u16) -> std::io::Result<Vec<std::net::SocketAddr>>;

    fn connect(
        &self,
        addresses: &[std::net::SocketAddr],
        timeout: std::time::Duration,
    ) -> std::io::Result<std::net::TcpStream>;
}

#[cfg(target_os = "linux")]
struct SystemConnector;

#[cfg(target_os = "linux")]
impl ConnectBackend for SystemConnector {
    fn resolve(&self, hostname: &str, port: u16) -> std::io::Result<Vec<std::net::SocketAddr>> {
        use std::net::ToSocketAddrs;

        let absolute_hostname = absolute_dns_name(hostname);
        Ok((absolute_hostname.as_str(), port)
            .to_socket_addrs()?
            .take(MAX_RESOLVED_ADDRESSES + 1)
            .collect::<Vec<_>>())
    }

    fn connect(
        &self,
        addresses: &[std::net::SocketAddr],
        timeout: std::time::Duration,
    ) -> std::io::Result<std::net::TcpStream> {
        use std::net::TcpStream;
        use std::time::Instant;

        let deadline = Instant::now() + timeout;
        let mut last_error = None;
        for address in addresses {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match TcpStream::connect_timeout(address, remaining) {
                Ok(stream) => return Ok(stream),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "managed network connect deadline expired",
            )
        }))
    }
}

#[cfg(target_os = "linux")]
fn resolve_authorized_addresses(
    backend: &impl ConnectBackend,
    policy: &ManagedConnectPolicy,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
    use std::io::{Error, ErrorKind};

    let addresses = backend.resolve(policy.hostname(), policy.port())?;
    if addresses.is_empty()
        || addresses.len() > MAX_RESOLVED_ADDRESSES
        || addresses
            .iter()
            .any(|address| address.port() != policy.port() || !is_public_address(address.ip()))
    {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "managed DNS answers are empty, excessive or outside the authorized destination policy",
        ));
    }
    Ok(addresses)
}

#[cfg(target_os = "linux")]
fn handle_connect_with(
    mut client: std::net::TcpStream,
    policy: &ManagedConnectPolicy,
    addresses: &[std::net::SocketAddr],
    bytes: &std::sync::atomic::AtomicUsize,
    backend: &impl ConnectBackend,
) {
    use std::io::Write;
    use std::time::Duration;

    const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
    const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
    const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

    let _ = client.set_read_timeout(Some(HEADER_TIMEOUT));
    let _ = client.set_write_timeout(Some(HEADER_TIMEOUT));
    let request = match read_connect_request(&mut client) {
        Ok(request) => request,
        Err(()) => {
            let _ = client.write_all(
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        }
    };
    if !policy.permits(&request.hostname, request.port) {
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
        return;
    }
    let upstream = match backend.connect(addresses, CONNECT_TIMEOUT) {
        Ok(upstream) => upstream,
        Err(_) => {
            let _ = client.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        }
    };
    let _ = upstream.set_nodelay(true);
    let _ = client.set_nodelay(true);
    let _ = client.set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = client.set_write_timeout(Some(IDLE_TIMEOUT));
    let _ = upstream.set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = upstream.set_write_timeout(Some(IDLE_TIMEOUT));
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .is_err()
    {
        return;
    }
    let client_reader = match client.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let upstream_reader = match upstream.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    };
    std::thread::scope(|scope| {
        let outbound_bytes = bytes;
        let outbound = scope.spawn(|| relay_direction(client_reader, upstream, outbound_bytes));
        let inbound = relay_direction(upstream_reader, client, bytes);
        let _ = outbound.join();
        let _ = inbound;
    });
}

#[cfg(target_os = "linux")]
fn read_connect_request(stream: &mut std::net::TcpStream) -> Result<ConnectRequest, ()> {
    use std::io::Read;
    let mut bytes = Vec::with_capacity(MAX_CONNECT_HEADER_BYTES.min(1024));
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let end = end + 4;
            if end != bytes.len() {
                return Err(());
            }
            return parse_connect_request(&bytes);
        }
        if bytes.len() >= MAX_CONNECT_HEADER_BYTES {
            return Err(());
        }
        let remaining = MAX_CONNECT_HEADER_BYTES - bytes.len();
        let read_capacity = remaining.min(chunk.len());
        let count = stream.read(&mut chunk[..read_capacity]).map_err(|_| ())?;
        if count == 0 {
            return Err(());
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
}

#[cfg(target_os = "linux")]
fn relay_direction(
    mut source: std::net::TcpStream,
    mut destination: std::net::TcpStream,
    total_bytes: &std::sync::atomic::AtomicUsize,
) -> std::io::Result<()> {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    const MAX_RELAY_BYTES: usize = 32 * 1024 * 1024;
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            let _ = destination.shutdown(Shutdown::Write);
            return Ok(());
        }
        if !reserve_relay_bytes(total_bytes, count, MAX_RELAY_BYTES) {
            return Err(std::io::Error::other("managed network byte limit exceeded"));
        }
        destination.write_all(&buffer[..count])?;
    }
}

#[cfg(target_os = "linux")]
fn reserve_relay_bytes(
    total_bytes: &std::sync::atomic::AtomicUsize,
    count: usize,
    maximum: usize,
) -> bool {
    use std::sync::atomic::Ordering;
    let mut current = total_bytes.load(Ordering::SeqCst);
    loop {
        let Some(next) = current.checked_add(count).filter(|next| *next <= maximum) else {
            return false;
        };
        match total_bytes.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{
        absolute_dns_name, hand_listener_to_broker, handle_connect_with, is_public_address,
        parse_connect_request, receive_listener, reserve_relay_bytes, resolve_authorized_addresses,
        ConnectBackend, ManagedConnectPolicy, ManagedConnectPolicyError,
    };
    use crate::runner_protocol::{encode_broker_ready, BrokerReady};
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Clone)]
    struct TestConnector {
        answers: Vec<SocketAddr>,
        connect_expected: Vec<SocketAddr>,
        upstream: SocketAddr,
        resolve_calls: Arc<AtomicUsize>,
        connect_calls: Arc<AtomicUsize>,
    }

    impl ConnectBackend for TestConnector {
        fn resolve(&self, _hostname: &str, _port: u16) -> std::io::Result<Vec<SocketAddr>> {
            self.resolve_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.answers.clone())
        }

        fn connect(
            &self,
            addresses: &[SocketAddr],
            _timeout: Duration,
        ) -> std::io::Result<TcpStream> {
            self.connect_calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(addresses, self.connect_expected);
            TcpStream::connect(self.upstream)
        }
    }

    fn read_response_head(stream: &mut TcpStream) -> Vec<u8> {
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            response.push(byte[0]);
            assert!(response.len() <= 8 * 1024);
        }
        response
    }

    #[test]
    fn exact_connect_policy_canonicalizes_dns_and_requires_port() {
        let policy = ManagedConnectPolicy::new("Api.Example.COM.", 443).unwrap();
        assert_eq!(policy.hostname(), "api.example.com");
        assert_eq!(policy.port(), 443);
        assert!(policy.permits("API.example.com", 443));
        assert!(!policy.permits("api.example.com", 80));
        assert!(!policy.permits("other.example.com", 443));
        assert_eq!(
            ManagedConnectPolicy::new("example.com", 0).unwrap_err(),
            ManagedConnectPolicyError::InvalidPort
        );
    }

    #[test]
    fn resolver_receives_the_exact_name_without_search_domain_expansion() {
        assert_eq!(absolute_dns_name("api.example.com"), "api.example.com.");
    }

    #[test]
    fn exact_connect_policy_rejects_ambiguous_hosts() {
        for hostname in [
            "",
            "localhost",
            "0x7f000001",
            "127.0.0.1",
            "0177.0.0.1",
            "2130706433",
            "[::1]",
            "user@example.com",
            "example.com:443",
            "example.com/path",
            "exa_mple.com",
            "-example.com",
            "example-.com",
            "éxample.com",
            "a..example.com",
        ] {
            assert_eq!(
                ManagedConnectPolicy::new(hostname, 443).unwrap_err(),
                ManagedConnectPolicyError::InvalidHostname,
                "accepted {hostname:?}"
            );
        }
    }

    #[test]
    fn connect_parser_accepts_only_one_matching_http11_connect_authority() {
        let request = parse_connect_request(
            b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: API.example.com.:443\r\nUser-Agent: test\r\n\r\n",
        )
        .unwrap();
        assert_eq!(request.hostname, "api.example.com");
        assert_eq!(request.port, 443);
    }

    #[test]
    fn connect_parser_rejects_tunnel_widening_and_ambiguous_requests() {
        for request in [
            &b"GET http://api.example.com/ HTTP/1.1\r\nHost: api.example.com\r\n\r\n"[..],
            b"CONNECT api.example.com HTTP/1.1\r\nHost: api.example.com\r\n\r\n",
            b"CONNECT api.example.com:0443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\n",
            b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\nHost: api.example.com:443\r\n\r\n",
            b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: other.example.com:443\r\n\r\n",
            b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\nContent-Length: 0\r\n\r\n",
            b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\nProxy-Authorization: Basic abc\r\n\r\n",
            b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\nextra",
        ] {
            assert!(parse_connect_request(request).is_err(), "accepted {request:?}");
        }
    }

    #[test]
    fn public_address_classifier_denies_special_ranges_and_allows_global_samples() {
        for address in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "10.0.0.1".parse().unwrap(),
            "100.64.0.1".parse().unwrap(),
            "169.254.1.1".parse().unwrap(),
            "172.16.0.1".parse().unwrap(),
            "168.63.129.16".parse().unwrap(),
            "::ffff:168.63.129.16".parse().unwrap(),
            "192.0.2.1".parse().unwrap(),
            "192.168.1.1".parse().unwrap(),
            "198.18.0.1".parse().unwrap(),
            "198.51.100.1".parse().unwrap(),
            "203.0.113.1".parse().unwrap(),
            "224.0.0.1".parse().unwrap(),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            "::".parse().unwrap(),
            "fc00::1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "2001:db8::1".parse().unwrap(),
            "ff02::1".parse().unwrap(),
        ] {
            assert!(!is_public_address(address), "accepted {address}");
        }
        for address in [
            "1.1.1.1".parse().unwrap(),
            "8.8.8.8".parse().unwrap(),
            "2606:4700:4700::1111".parse().unwrap(),
        ] {
            assert!(is_public_address(address), "rejected {address}");
        }
    }

    #[test]
    fn broker_handoff_transfers_listener_and_validates_readiness_evidence() {
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (runner, mut broker) = UnixStream::pair().unwrap();
        let receiver = std::thread::spawn(move || {
            let listener = receive_listener(&broker).unwrap();
            assert_eq!(listener.local_addr().unwrap().port(), port);
            broker
                .write_all(&encode_broker_ready(BrokerReady {
                    landlock_abi: 3,
                    filesystem_confined: true,
                    seccomp_applied: true,
                    proxy_port: port,
                }))
                .unwrap();
            listener
        });

        let ready = hand_listener_to_broker(runner.into_raw_fd(), &listener).unwrap();
        assert_eq!(ready.landlock_abi, 3);
        assert!(ready.filesystem_confined);
        assert!(ready.seccomp_applied);
        assert_eq!(ready.proxy_port, port);
        let transferred = receiver.join().unwrap();
        assert_eq!(
            transferred.local_addr().unwrap().ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn broker_handoff_fails_closed_on_malformed_or_missing_readiness() {
        use std::net::Shutdown;
        use std::os::fd::IntoRawFd;
        use std::os::unix::net::UnixStream;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        for response in [
            Some(b"bad-frame".to_vec()),
            Some(
                encode_broker_ready(BrokerReady {
                    landlock_abi: 3,
                    filesystem_confined: false,
                    seccomp_applied: true,
                    proxy_port: listener.local_addr().unwrap().port(),
                })
                .to_vec(),
            ),
            Some(
                encode_broker_ready(BrokerReady {
                    landlock_abi: 3,
                    filesystem_confined: true,
                    seccomp_applied: true,
                    proxy_port: listener.local_addr().unwrap().port().wrapping_add(1).max(1),
                })
                .to_vec(),
            ),
            Some({
                let mut response = encode_broker_ready(BrokerReady {
                    landlock_abi: 3,
                    filesystem_confined: true,
                    seccomp_applied: true,
                    proxy_port: listener.local_addr().unwrap().port(),
                })
                .to_vec();
                response.push(0);
                response
            }),
            None,
        ] {
            let (runner, mut broker) = UnixStream::pair().unwrap();
            let receiver = std::thread::spawn(move || {
                let _listener = receive_listener(&broker).unwrap();
                if let Some(response) = response {
                    broker.write_all(&response).unwrap();
                }
                broker.shutdown(Shutdown::Write).unwrap();
            });
            assert!(hand_listener_to_broker(runner.into_raw_fd(), &listener).is_err());
            receiver.join().unwrap();
        }
    }

    #[test]
    fn broker_pins_only_public_addresses_and_rejects_wrong_host_before_dial() {
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mixed_answers = TestConnector {
            answers: vec![
                "93.184.216.34:443".parse().unwrap(),
                "127.0.0.1:443".parse().unwrap(),
            ],
            connect_expected: vec![
                "93.184.216.34:443".parse().unwrap(),
                "127.0.0.1:443".parse().unwrap(),
            ],
            upstream: upstream.local_addr().unwrap(),
            resolve_calls: Arc::new(AtomicUsize::new(0)),
            connect_calls: Arc::new(AtomicUsize::new(0)),
        };
        let policy = ManagedConnectPolicy::new("api.example.com", 443).unwrap();
        assert!(resolve_authorized_addresses(&mixed_answers, &policy).is_err());
        assert_eq!(mixed_answers.resolve_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mixed_answers.connect_calls.load(Ordering::SeqCst), 0);

        let wrong_port = TestConnector {
            answers: vec!["93.184.216.34:8443".parse().unwrap()],
            connect_expected: vec!["93.184.216.34:8443".parse().unwrap()],
            upstream: upstream.local_addr().unwrap(),
            resolve_calls: Arc::new(AtomicUsize::new(0)),
            connect_calls: Arc::new(AtomicUsize::new(0)),
        };
        assert!(resolve_authorized_addresses(&wrong_port, &policy).is_err());

        let too_many = TestConnector {
            answers: vec!["93.184.216.34:443".parse().unwrap(); 9],
            connect_expected: vec!["93.184.216.34:443".parse().unwrap(); 9],
            upstream: upstream.local_addr().unwrap(),
            resolve_calls: Arc::new(AtomicUsize::new(0)),
            connect_calls: Arc::new(AtomicUsize::new(0)),
        };
        assert!(resolve_authorized_addresses(&too_many, &policy).is_err());

        let connector = TestConnector {
            answers: vec!["93.184.216.34:443".parse().unwrap()],
            connect_expected: vec!["93.184.216.34:443".parse().unwrap()],
            upstream: upstream.local_addr().unwrap(),
            resolve_calls: Arc::new(AtomicUsize::new(0)),
            connect_calls: Arc::new(AtomicUsize::new(0)),
        };
        let pinned_addresses = resolve_authorized_addresses(&connector, &policy).unwrap();
        let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(proxy.local_addr().unwrap()).unwrap();
        let (server, _) = proxy.accept().unwrap();
        let handler = std::thread::spawn({
            let connector = connector.clone();
            let policy = policy.clone();
            let pinned_addresses = pinned_addresses.clone();
            move || {
                handle_connect_with(
                    server,
                    &policy,
                    &pinned_addresses,
                    &AtomicUsize::new(0),
                    &connector,
                )
            }
        });
        let mut client = client;
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        client
            .write_all(
                b"CONNECT other.example.com:443 HTTP/1.1\r\nHost: other.example.com:443\r\n\r\n",
            )
            .unwrap();
        assert!(read_response_head(&mut client).starts_with(b"HTTP/1.1 403"));
        handler.join().unwrap();
        assert_eq!(connector.resolve_calls.load(Ordering::SeqCst), 1);
        assert_eq!(connector.connect_calls.load(Ordering::SeqCst), 0);

        let mut client = TcpStream::connect(proxy.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (server, _) = proxy.accept().unwrap();
        let handler = std::thread::spawn({
            let connector = connector.clone();
            let policy = policy.clone();
            let pinned_addresses = pinned_addresses.clone();
            move || {
                handle_connect_with(
                    server,
                    &policy,
                    &pinned_addresses,
                    &AtomicUsize::new(0),
                    &connector,
                )
            }
        });
        client
            .write_all(
                b"CONNECT api.example.com:8443 HTTP/1.1\r\nHost: api.example.com:8443\r\n\r\n",
            )
            .unwrap();
        assert!(read_response_head(&mut client).starts_with(b"HTTP/1.1 403"));
        handler.join().unwrap();
        assert_eq!(connector.resolve_calls.load(Ordering::SeqCst), 1);
        assert_eq!(connector.connect_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn broker_relays_a_pinned_connect_and_enforces_a_combined_byte_budget() {
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let upstream_address = upstream.local_addr().unwrap();
        let upstream_thread = std::thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            let mut request = [0; 4];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"ping");
            stream.write_all(b"pong").unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
        });
        let public_target: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let connector = TestConnector {
            answers: vec![public_target],
            connect_expected: vec![public_target],
            upstream: upstream_address,
            resolve_calls: Arc::new(AtomicUsize::new(0)),
            connect_calls: Arc::new(AtomicUsize::new(0)),
        };
        let policy = ManagedConnectPolicy::new("api.example.com", 443).unwrap();
        let pinned_addresses = resolve_authorized_addresses(&connector, &policy).unwrap();
        // A later DNS change does not alter the socket addresses that this broker will dial.
        let mut connector = connector;
        connector.answers = vec!["1.1.1.1:443".parse().unwrap()];
        let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(proxy.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (server, _) = proxy.accept().unwrap();
        let handler = std::thread::spawn({
            let connector = connector.clone();
            let policy = policy.clone();
            let pinned_addresses = pinned_addresses.clone();
            move || {
                handle_connect_with(
                    server,
                    &policy,
                    &pinned_addresses,
                    &AtomicUsize::new(0),
                    &connector,
                )
            }
        });
        client
            .write_all(b"CONNECT api.example.com:443 HTTP/1.1\r\nHost: api.example.com:443\r\n\r\n")
            .unwrap();
        let response = read_response_head(&mut client);
        assert!(response.starts_with(b"HTTP/1.1 200"));
        client.write_all(b"ping").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut body = [0; 4];
        client.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"pong");
        drop(client);
        handler.join().unwrap();
        upstream_thread.join().unwrap();
        assert_eq!(connector.resolve_calls.load(Ordering::SeqCst), 1);
        assert_eq!(connector.connect_calls.load(Ordering::SeqCst), 1);

        let budget = AtomicUsize::new(0);
        assert!(reserve_relay_bytes(&budget, 6, 10));
        assert!(reserve_relay_bytes(&budget, 4, 10));
        assert!(!reserve_relay_bytes(&budget, 1, 10));
        assert!(!reserve_relay_bytes(
            &AtomicUsize::new(usize::MAX),
            1,
            usize::MAX
        ));
    }
}
