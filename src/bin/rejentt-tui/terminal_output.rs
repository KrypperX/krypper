use std::io::{self, Write};

#[cfg(unix)]
pub(super) struct TerminalOutput(std::fs::File);

#[cfg(unix)]
impl Write for TerminalOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        retry_terminal_write(|| self.0.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(unix)]
fn retry_terminal_write<T>(mut write: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    use std::time::{Duration, Instant};
    const BUDGET: Duration = Duration::from_millis(200);
    const RETRY_DELAY: Duration = Duration::from_millis(5);

    // A healthy PTY can briefly hit its high-water mark between reads.
    // Keep the descriptor nonblocking and give a stalled write a finite budget.
    let start = Instant::now();
    loop {
        match write() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let remaining = BUDGET.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(RETRY_DELAY.min(remaining));
            }
            result => return result,
        }
    }
}
#[cfg(not(unix))]
pub(super) type TerminalOutput = io::Stdout;

pub(super) fn open() -> io::Result<(TerminalOutput, TerminalOutput)> {
    #[cfg(unix)]
    {
        let display = nonblocking_tty(&io::stdout())?;
        let cleanup = display.try_clone()?;
        Ok((TerminalOutput(display), TerminalOutput(cleanup)))
    }
    #[cfg(not(unix))]
    Ok((io::stdout(), io::stdout()))
}

pub(super) fn report_error(error: &io::Error) {
    #[cfg(unix)]
    {
        use std::io::IsTerminal;
        let stderr = io::stderr();
        if stderr.is_terminal() {
            // Diagnostics must not block on the same stalled terminal.
            if let Ok(mut writer) = nonblocking_tty(&stderr) {
                let _ = writeln!(writer, "Error: {error}");
            }
            return;
        }
    }

    let message = format!("Error: {error}");
    write_bounded(move || {
        let _ = writeln!(io::stderr().lock(), "{message}");
    });
}

fn write_bounded(write: impl FnOnce() + Send + 'static) {
    // A redirected writer may block forever. Give it a short grace period
    // without changing inherited descriptor flags or joining on timeout.
    // This path runs only when main is about to return a failure status.
    let (done, result) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .spawn(move || {
            write();
            let _ = done.send(());
        })
        .is_ok()
    {
        let _ = result.recv_timeout(std::time::Duration::from_millis(200));
    }
}

#[cfg(unix)]
fn nonblocking_tty(fd: &impl std::os::fd::AsFd) -> io::Result<std::fs::File> {
    use std::ffi::OsStr;
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let original = File::from(fd.as_fd().try_clone_to_owned()?);
    let original = original.metadata()?;
    let mut name = [0_u8; 1024];
    // SAFETY: libc receives a live descriptor and a writable buffer of exactly
    // the provided size; it returns an error if the path cannot fit.
    let result =
        unsafe { libc::ttyname_r(fd.as_fd().as_raw_fd(), name.as_mut_ptr().cast(), name.len()) };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result));
    }
    let len = name.iter().position(|&byte| byte == 0).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "unterminated terminal device path",
        )
    })?;
    // Open a new file description rather than setting O_NONBLOCK on an
    // inherited descriptor, which could also change the launching shell.
    let terminal = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(OsStr::from_bytes(&name[..len]))?;
    let opened = terminal.metadata()?;
    if (opened.dev(), opened.ino(), opened.rdev())
        != (original.dev(), original.ino(), original.rdev())
    {
        return Err(io::Error::other("terminal output device changed"));
    }
    Ok(terminal)
}

#[cfg(test)]
mod tests {
    use super::write_bounded;
    use std::sync::mpsc::{self, TryRecvError};
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn short_backpressure_does_not_abort_the_write() {
        use std::io;
        let mut attempts = 0;
        let written = super::retry_terminal_write(|| {
            attempts += 1;
            if attempts == 1 {
                Err(io::ErrorKind::WouldBlock.into())
            } else {
                Ok(3)
            }
        });
        assert_eq!(written.unwrap(), 3);
        assert_eq!(attempts, 2);
    }

    #[cfg(unix)]
    #[test]
    fn persistent_backpressure_still_returns_an_error() {
        use std::io;
        let error = super::retry_terminal_write::<()>(|| Err(io::ErrorKind::WouldBlock.into()))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn a_stalled_diagnostic_writer_does_not_prevent_returning_failure() {
        let watchdog = Duration::from_secs(5);
        let (started, start) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (finished, finish) = mpsc::channel();
        write_bounded(move || {
            let _ = started.send(());
            let _ = blocked.recv_timeout(watchdog);
            let _ = finished.send(());
        });
        start.recv_timeout(watchdog).unwrap();
        assert_eq!(finish.try_recv(), Err(TryRecvError::Empty));
        release.send(()).unwrap();
        finish.recv_timeout(watchdog).unwrap();
    }
}
