//! Native Unix regression for cleanup during a Rust unwind. Not linked into the CLI.

use super::*;
use std::fs::File;
use std::io::{Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "KRYPPER_TUI_TEST_UNWIND_CHILD";
const PANIC: &str = "synthetic terminal unwind";

fn terminal_mode(fd: RawFd) -> libc::termios {
    let mut mode = MaybeUninit::uninit();
    // SAFETY: fd is an open terminal and mode points at writable termios storage.
    assert_eq!(unsafe { libc::tcgetattr(fd, mode.as_mut_ptr()) }, 0);
    // SAFETY: the successful tcgetattr call initialized mode.
    unsafe { mode.assume_init() }
}

fn unwind_on_slave() {
    let (mut display, cleanup) = terminal_output::open().unwrap();
    let mut guard = TerminalGuard::enable_raw_mode(cleanup).unwrap();
    assert_eq!(
        terminal_mode(io::stdin().as_raw_fd()).c_lflag & libc::ICANON,
        0
    );
    execute!(display, EnterAlternateScreen).unwrap();
    guard.paste_mode = true;
    execute!(display, EnableBracketedPaste).unwrap();

    let caught = std::panic::catch_unwind(move || {
        run_terminal_session::<()>(
            || Ok(()),
            || std::panic::panic_any(PANIC),
            || guard.finish(),
        )
    });
    let payload = caught.expect_err("fixture must unwind while the terminal guard is active");
    assert_eq!(payload.downcast_ref::<&str>().copied(), Some(PANIC));
}

#[test]
fn native_terminal_guard_restores_after_unwind() {
    if std::env::var_os(CHILD).is_some() {
        unwind_on_slave();
        return;
    }

    let (mut master_fd, mut slave_fd) = (-1, -1);
    // SAFETY: the pointers refer to writable fd slots; null optional arguments
    // request the native default terminal mode and size, and no device name.
    let result = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "openpty: {}", io::Error::last_os_error());
    // SAFETY: successful openpty returns two distinct owned descriptors.
    let (mut master, slave) =
        unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: both descriptors are owned by this test and still open.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    let original = terminal_mode(slave.as_raw_fd());
    assert_ne!(original.c_lflag & libc::ICANON, 0);

    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "terminal_panic_tests::native_terminal_guard_restores_after_unwind",
        ])
        .env(CHILD, "1")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: the post-fork closure only calls setsid and captures its OS error.
    // It detaches from the test runner's terminal so Crossterm uses this slave.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("terminal unwind fixture timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    #[cfg(target_os = "macos")]
    {
        // XNU sets the transient PENDIN bit when restoring canonical mode.
        // FIONREAD runs its pending-input check; it does not read caller input
        // or set terminal modes. This fixture's private input queue is empty.
        let before_probe = terminal_mode(slave.as_raw_fd());
        assert_eq!(
            (before_probe.c_lflag ^ original.c_lflag) & !libc::PENDIN,
            0,
            "unexpected local flag difference before the queue probe",
        );
        let mut available: libc::c_int = -1;
        // SAFETY: slave owns a live PTY and FIONREAD writes a single int.
        let result = unsafe { libc::ioctl(slave.as_raw_fd(), libc::FIONREAD, &raw mut available) };
        assert_eq!(result, 0, "FIONREAD: {}", io::Error::last_os_error());
        assert_eq!(available, 0, "the fixture must not have queued input");
    }
    let restored = terminal_mode(slave.as_raw_fd());

    // Keep the slave open until the cleanup bytes have been captured: closing
    // the last slave can flush the output queue before the master reads it.

    // SAFETY: master owns a live descriptor; only this test uses its flags.
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    let mut output = Vec::new();
    if let Err(error) = master.read_to_end(&mut output) {
        // With the slave still open, WouldBlock marks the end of queued output.
        assert_eq!(
            error.kind(),
            io::ErrorKind::WouldBlock,
            "PTY drain: {error}"
        );
    }
    drop(slave);
    assert!(
        status.success(),
        "fixture failed: {}",
        String::from_utf8_lossy(&output)
    );
    assert_eq!(restored.c_iflag, original.c_iflag);
    assert_eq!(restored.c_oflag, original.c_oflag);
    assert_eq!(restored.c_cflag, original.c_cflag);
    assert_eq!(restored.c_lflag, original.c_lflag);
    assert_eq!(restored.c_cc, original.c_cc);
    let speeds = |mode: &libc::termios| {
        // SAFETY: both functions only read the initialized terminal settings.
        unsafe { (libc::cfgetispeed(mode), libc::cfgetospeed(mode)) }
    };
    assert_eq!(speeds(&restored), speeds(&original));
    #[cfg(target_os = "linux")]
    assert_eq!(restored.c_line, original.c_line);

    let mut remaining = output.as_slice();
    for marker in [
        b"\x1b[?1049h".as_slice(),
        b"\x1b[?2004h",
        b"\x1b[?2004l",
        b"\x1b[?1049l",
        b"\x1b[?25h",
    ] {
        let pos = remaining
            .windows(marker.len())
            .position(|window| window == marker)
            .unwrap_or_else(|| {
                panic!(
                    "missing {:?} in {}",
                    marker,
                    String::from_utf8_lossy(&output)
                )
            });
        remaining = &remaining[pos + marker.len()..];
    }
}

const CHILD_ACTIVE_ESCAPE: &str = "KRYPPER_TUI_TEST_ACTIVE_ESCAPE_CHILD";

/// Keep the real terminal exit result; an error or non-success code fails.
fn active_escape_child() -> ! {
    match run_interactive(None) {
        Ok(code) if code == ExitCode::SUCCESS => std::process::exit(0),
        _ => std::process::exit(1),
    }
}

/// The ordinary preview is already smoke-tested at rest. This fixture presses
/// Escape after a submitted preview task visibly reaches Running, before the
/// scripted task can settle, and checks native terminal restoration.
#[test]
fn native_escape_while_preview_is_running_restores_terminal() {
    if std::env::var_os(CHILD_ACTIVE_ESCAPE).is_some() {
        active_escape_child();
    }

    let (mut master_fd, mut slave_fd) = (-1, -1);
    // SAFETY: the pointers refer to writable fd slots; null optional arguments
    // request the native default terminal mode and size, and no device name.
    let result = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(result, 0, "openpty: {}", io::Error::last_os_error());
    // SAFETY: successful openpty returns two distinct owned descriptors.
    let (mut master, slave) =
        unsafe { (File::from_raw_fd(master_fd), File::from_raw_fd(slave_fd)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: both descriptors are owned by this test and still open.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    let size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the slave is a live PTY and size points to an initialized winsize.
    assert_eq!(unsafe { libc::ioctl(slave_fd, libc::TIOCSWINSZ, &size) }, 0);
    let original = terminal_mode(slave.as_raw_fd());
    assert_ne!(original.c_lflag & libc::ICANON, 0);

    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--quiet",
            "--exact",
            "terminal_panic_tests::native_escape_while_preview_is_running_restores_terminal",
        ])
        .env(CHILD_ACTIVE_ESCAPE, "1")
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()));
    // SAFETY: the post-fork closure only calls setsid and captures its OS error.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);

    let mut output = Vec::new();
    let deliver = (|| -> io::Result<()> {
        wait_preview_marker(&mut master, &mut output, b"preview")?;
        master.write_all(b"active escape\r")?;
        wait_preview_marker(&mut master, &mut output, b"running")?;
        master.write_all(b"\x1b")
    })();
    if let Err(error) = deliver {
        let _ = child.kill();
        let _ = child.wait();
        panic!("could not send Escape to an active preview: {error}");
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("live TUI did not exit after Escape");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "the TUI must exit successfully on Escape");

    // Keep the slave open until the cleanup bytes have been captured: closing
    // the last slave can flush the output queue before the master reads it.
    // SAFETY: master owns a live descriptor; only this test uses its flags.
    assert_eq!(
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
        0,
        "master must be drainable without blocking"
    );
    if let Err(error) = master.read_to_end(&mut output) {
        // With the slave still open, WouldBlock marks the end of queued output.
        assert_eq!(
            error.kind(),
            io::ErrorKind::WouldBlock,
            "PTY drain: {error}"
        );
    }
    assert!(
        !output
            .windows(b"succeeded".len())
            .any(|part| part == b"succeeded"),
        "Escape arrived after the task had already settled"
    );
    #[cfg(target_os = "macos")]
    {
        let before_probe = terminal_mode(slave.as_raw_fd());
        assert_eq!((before_probe.c_lflag ^ original.c_lflag) & !libc::PENDIN, 0);
        let mut available: libc::c_int = -1;
        // SAFETY: the slave is open and FIONREAD writes one int without reading input.
        let result = unsafe { libc::ioctl(slave.as_raw_fd(), libc::FIONREAD, &raw mut available) };
        assert_eq!(result, 0, "FIONREAD: {}", io::Error::last_os_error());
        assert_eq!(available, 0, "the fixture must not have queued input");
    }
    let restored = terminal_mode(slave.as_raw_fd());
    drop(slave);

    assert_eq!(restored.c_iflag, original.c_iflag);
    assert_eq!(restored.c_oflag, original.c_oflag);
    assert_eq!(restored.c_cflag, original.c_cflag);
    assert_eq!(restored.c_lflag, original.c_lflag);
    assert_eq!(restored.c_cc, original.c_cc);
    let speeds = |mode: &libc::termios| {
        // SAFETY: both functions only read the initialized terminal settings.
        unsafe { (libc::cfgetispeed(mode), libc::cfgetospeed(mode)) }
    };
    assert_eq!(speeds(&restored), speeds(&original));
    #[cfg(target_os = "linux")]
    assert_eq!(restored.c_line, original.c_line);

    let mut remaining = output.as_slice();
    for marker in [
        b"\x1b[?1049h".as_slice(),
        b"\x1b[?2004h",
        b"\x1b[?2004l",
        b"\x1b[?1049l",
        b"\x1b[?25h",
    ] {
        let pos = remaining
            .windows(marker.len())
            .position(|window| window == marker)
            .unwrap_or_else(|| {
                panic!(
                    "missing {:?} in {}",
                    marker,
                    String::from_utf8_lossy(&output)
                )
            });
        remaining = &remaining[pos + marker.len()..];
    }
}

fn wait_preview_marker(master: &mut File, output: &mut Vec<u8>, marker: &[u8]) -> io::Result<()> {
    let start = output.len();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut chunk = [0; 4096];
    while Instant::now() < deadline && output.len() < 64 * 1024 {
        let mut fd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd points to one pollfd for a live descriptor.
        if unsafe { libc::poll(&mut fd, 1, 50) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if fd.revents & libc::POLLIN == 0 {
            continue;
        }
        let received = master.read(&mut chunk)?;
        if received == 0 {
            break;
        }
        output.extend_from_slice(&chunk[..received]);
        if output[start..]
            .windows(marker.len())
            .any(|part| part == marker)
        {
            return Ok(());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "preview marker missing: {:?}",
            String::from_utf8_lossy(marker)
        ),
    ))
}
