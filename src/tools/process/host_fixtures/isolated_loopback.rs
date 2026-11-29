//! Real-host evidence for the direct-argv isolated-loopback profile.

use super::{gate, policy, RealHost};
use crate::task_lifecycle::{TaskSession, TaskState, TurnState};
use crate::test_support::TempDir;
use crate::tools::process::{OfflineReadOnlyExecRequest, ProcessOutcome, SandboxExecutable};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const LIBC_LOCK: &str = "version = 4\n\n[[package]]\nname = \"c3_fixture\"\nversion = \"0.1.0\"\ndependencies = [\n \"libc\",\n]\n\n[[package]]\nname = \"libc\"\nversion = \"0.2.191\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"65cd87c9a6d60536580b316ad985726104730a5151c99845f2490428ef91240a\"\n";

struct TcpCanary {
    address: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    response: &'static [u8],
}

impl TcpCanary {
    fn start(listener: TcpListener, response: &'static [u8]) -> Self {
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            while !worker_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.write_all(response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("host TCP canary accept failed: {error}"),
                }
            }
        });
        Self {
            address,
            stop,
            thread: Some(thread),
            response,
        }
    }

    fn prove_host_reachable(&self) {
        let address = self.address.parse().unwrap();
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .expect("host loopback TCP canary must be reachable outside the sandbox");
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut response = vec![0; self.response.len()];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(response, self.response);
    }
}

impl Drop for TcpCanary {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("host TCP canary exits");
        }
    }
}

struct UdpCanary {
    address: String,
    socket: UdpSocket,
    response: &'static [u8],
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl UdpCanary {
    fn bind(address: impl std::net::ToSocketAddrs, response: &'static [u8]) -> Self {
        Self {
            socket: UdpSocket::bind(address).unwrap(),
            address: String::new(),
            response,
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    fn start(mut self) -> Self {
        self.address = self.socket.local_addr().unwrap().to_string();
        self.socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let socket = self.socket.try_clone().unwrap();
        let response = self.response;
        let stop = Arc::clone(&self.stop);
        self.thread = Some(thread::spawn(move || {
            let mut buffer = [0; 128];
            while !stop.load(Ordering::SeqCst) {
                match socket.recv_from(&mut buffer) {
                    Ok((_, peer)) => {
                        socket.send_to(response, peer).unwrap();
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => panic!("host UDP canary receive failed: {error}"),
                }
            }
        }));
        self
    }

    fn prove_host_reachable(&self) {
        let socket = UdpSocket::bind(if self.address.starts_with('[') {
            "[::1]:0"
        } else {
            "127.0.0.1:0"
        })
        .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        socket.send_to(b"host-probe", &self.address).unwrap();
        let mut response = [0; 64];
        let (length, _) = socket.recv_from(&mut response).unwrap();
        assert_eq!(&response[..length], self.response);
    }
}

impl Drop for UdpCanary {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake a thread blocked in recv_from so fixture teardown is bounded and complete.
        let _ = self
            .socket
            .send_to(b"fixture-stop", self.socket.local_addr().unwrap());
        if let Some(thread) = self.thread.take() {
            thread.join().expect("host UDP canary exits");
        }
    }
}

struct UnixCanary {
    path: std::path::PathBuf,
    _listener: UnixListener,
}

impl UnixCanary {
    fn bind(path: std::path::PathBuf) -> Self {
        let listener = UnixListener::bind(&path).expect("host pathname Unix socket canary");
        Self {
            path,
            _listener: listener,
        }
    }

    fn prove_host_reachable(&self) {
        UnixStream::connect(&self.path)
            .expect("workspace pathname Unix socket canary must be reachable on the host");
    }
}

struct UnixDatagramCanary {
    path: std::path::PathBuf,
    socket: UnixDatagram,
}

impl UnixDatagramCanary {
    fn bind(path: std::path::PathBuf) -> Self {
        let socket = UnixDatagram::bind(&path).expect("host pathname Unix datagram canary");
        socket.set_nonblocking(true).unwrap();
        Self { path, socket }
    }

    /// Both host routes must deliver, so a later silence is meaningful.
    fn prove_host_reachable(&self) {
        let unbound = UnixDatagram::unbound().unwrap();
        unbound
            .send_to(b"host-sendto", &self.path)
            .expect("host sendto reaches the datagram canary");
        self.expect_message(b"host-sendto");
        let (connected, _peer) = UnixDatagram::pair().unwrap();
        connected
            .connect(&self.path)
            .expect("host datagram pair end can be redirected to the canary");
        connected.send(b"host-connect").unwrap();
        self.expect_message(b"host-connect");
    }

    fn expect_message(&self, expected: &[u8]) {
        let mut buffer = [0; 64];
        let length = self
            .socket
            .recv(&mut buffer)
            .expect("datagram canary message");
        assert_eq!(&buffer[..length], expected);
    }

    fn assert_silent(&self) {
        let mut buffer = [0; 64];
        let error = self
            .socket
            .recv(&mut buffer)
            .expect_err("the sandboxed payload must not reach the datagram canary");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    }
}

fn fixture_workspace(source: &str) -> TempDir {
    let path = TempDir::with_prefix("krypper-real-isolated-loopback-");
    fs::create_dir_all(path.join("src")).unwrap();
    fs::create_dir_all(path.join("tests")).unwrap();
    fs::write(
        path.join("Cargo.toml"),
        "[package]\nname = \"c3_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nlibc = \"=0.2.191\"\n",
    )
    .unwrap();
    fs::write(path.join("Cargo.lock"), LIBC_LOCK).unwrap();
    fs::write(path.join("src/lib.rs"), "").unwrap();
    fs::write(path.join("tests/loopback.rs"), source).unwrap();
    fs::write(
        path.join("tests/identity.rs"),
        r#"#[test]
fn payload_identity() {
    // SAFETY: these calls take no pointers and inspect this process's identity.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    assert_ne!(uid, 0);
    assert_ne!(gid, 0);
    println!("KRYPPER_PAYLOAD_ID={uid}:{gid}");
}
"#,
    )
    .unwrap();
    path
}

fn run_request(
    path: &Path,
    host: &RealHost,
    request: &OfflineReadOnlyExecRequest,
) -> crate::ProcessResult {
    let mut session = TaskSession::new_in_workspace(path).expect("bind fixture workspace");
    let task_id = session.create_task("isolated loopback host fixture").id();
    let task = session.get_task_mut(task_id).unwrap();
    task.transition(TaskState::Running).unwrap();
    let turn_id = task.create_turn().unwrap();
    task.transition_turn(turn_id, TurnState::Running).unwrap();
    session
        .authorize_offline_read_only_exec_once(
            task_id,
            policy(host),
            request.clone(),
            Duration::from_secs(60),
        )
        .expect("install exact one-shot loopback approval");
    session
        .run_offline_read_only_exec(task_id, turn_id, request)
        .expect("dispatch approved direct argv request")
}

fn payload_identity(output: &str) -> (u32, u32) {
    let value = output
        .lines()
        .find_map(|line| {
            line.split_once("KRYPPER_PAYLOAD_ID=")
                .map(|(_, value)| value)
        })
        .expect("payload identity evidence");
    let (uid, gid) = value.trim().split_once(':').expect("UID:GID");
    (uid.parse().unwrap(), gid.parse().unwrap())
}

#[test]
#[ignore = "opt-in real-sandbox evidence: set KRYPPER_REAL_SANDBOX=1 on a provisioned Linux host"]
fn real_isolated_loopback_is_namespace_local_and_has_no_external_route() {
    let Some(host) = gate("real_isolated_loopback_is_namespace_local_and_has_no_external_route")
    else {
        return;
    };
    let host_netns_inode = fs::metadata("/proc/self/ns/net").unwrap().ino();

    let v4_tcp = TcpCanary::start(
        TcpListener::bind("127.0.0.1:0").expect("host IPv4 loopback listener"),
        b"host-v4-tcp",
    );
    let v6_tcp = TcpCanary::start(
        TcpListener::bind("[::1]:0").expect("host IPv6 loopback listener"),
        b"host-v6-tcp",
    );
    v4_tcp.prove_host_reachable();
    v6_tcp.prove_host_reachable();

    let v4_udp = UdpCanary::bind("127.0.0.1:0", b"host-v4-udp").start();
    let v6_udp = UdpCanary::bind("[::1]:0", b"host-v6-udp").start();
    v4_udp.prove_host_reachable();
    v6_udp.prove_host_reachable();

    let source = include_str!("isolated_loopback_payload.rs")
        .replace("__HOST_NETNS_INODE__", &host_netns_inode.to_string())
        .replace("__HOST_V4_TCP__", &v4_tcp.address)
        .replace("__HOST_V6_TCP__", &v6_tcp.address)
        .replace("__HOST_V4_UDP__", &v4_udp.address)
        .replace("__HOST_V6_UDP__", &v6_udp.address);
    let path = fixture_workspace(&source);
    let unix_canary = UnixCanary::bind(path.path().join(".krypper-host-uds.sock"));
    unix_canary.prove_host_reachable();
    let datagram_canary = UnixDatagramCanary::bind(path.path().join(".krypper-dg.sock"));
    datagram_canary.prove_host_reachable();
    let offline_request = OfflineReadOnlyExecRequest::new(
        SandboxExecutable::Cargo,
        [
            "test",
            "--offline",
            "--locked",
            "--test",
            "identity",
            "--",
            "--nocapture",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        ".",
    )
    .unwrap();
    let offline = run_request(path.path(), &host, &offline_request);
    assert_eq!(offline.outcome, ProcessOutcome::Exited(0), "{offline:?}");
    assert!(
        offline.cleanup_confirmed && !offline.recovery_hold,
        "{offline:?}"
    );
    let offline_identity = payload_identity(&offline.stdout);
    // SAFETY: these calls take no pointers and inspect the invoking host identity.
    assert_eq!(offline_identity, unsafe {
        (libc::getuid(), libc::getgid())
    });

    let request = OfflineReadOnlyExecRequest::new_isolated_loopback(
        SandboxExecutable::Cargo,
        vec![
            "test".into(),
            "--offline".into(),
            "--locked".into(),
            "--all-targets".into(),
            "--".into(),
            "--nocapture".into(),
        ],
        ".",
    )
    .expect("fixed loopback request shape");

    let result = run_request(path.path(), &host, &request);
    assert_eq!(
        result.profile,
        crate::ProcessExecutionProfile::IsolatedLoopbackReadOnlyExecV1
    );
    assert_eq!(result.outcome, ProcessOutcome::Exited(0), "{result:?}");
    assert!(result.cleanup_confirmed, "{result:?}");
    assert!(!result.recovery_hold, "{result:?}");
    let isolated_identity = payload_identity(&result.stdout);
    assert_eq!(isolated_identity, offline_identity);
    eprintln!("payload UID/GID: isolated={isolated_identity:?}, offline={offline_identity:?}");
    eprintln!("isolated loopback payload result: {}", result.stdout);
    datagram_canary.assert_silent();
    datagram_canary.prove_host_reachable();
    unix_canary.prove_host_reachable();
    v4_tcp.prove_host_reachable();
    v6_tcp.prove_host_reachable();
    v4_udp.prove_host_reachable();
    v6_udp.prove_host_reachable();
}
