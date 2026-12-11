use std::ffi::OsStr;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn exchange(
    binary: impl AsRef<OsStr>,
    args: &[&str],
    input: &[u8],
    close_stdin: bool,
) -> Vec<u8> {
    let mut child = Command::new(binary)
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch feature-gated probe");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).unwrap();
    let stdin = if close_stdin {
        drop(stdin);
        None
    } else {
        Some(stdin)
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("one-shot App Server did not exit within its test deadline");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(stdin);
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    assert!(result.stderr.is_empty());
    result.stdout
}
