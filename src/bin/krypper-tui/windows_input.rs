//! Preserve the attached Windows console's input mode, not just raw-mode bits.
use std::io;
use std::os::windows::io::{AsRawHandle, RawHandle};

#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "GetConsoleMode"]
    fn get_console_mode(handle: RawHandle, mode: *mut u32) -> i32;
    #[link_name = "SetConsoleMode"]
    fn set_console_mode(handle: RawHandle, mode: u32) -> i32;
}

pub(super) struct InputMode {
    handle: RawHandle,
    saved: u32,
}

impl InputMode {
    pub(super) fn capture() -> io::Result<Self> {
        let handle = io::stdin().as_raw_handle();
        let mut saved = 0;
        // SAFETY: This borrows the process standard input handle, which this
        // standalone binary never closes or replaces. 'saved' is writable.
        if unsafe { get_console_mode(handle, &mut saved) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle, saved })
    }

    pub(super) fn restore(&self) -> io::Result<()> {
        // SAFETY: The borrowed console handle is unchanged by this binary;
        // the input flags came from GetConsoleMode on this exact handle.
        if unsafe { set_console_mode(self.handle, self.saved) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
