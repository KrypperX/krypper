//! Regression for actual Win32 keyboard input records read by Crossterm.

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    windows::run()
}

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
mod windows {
    use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    use std::{
        ffi::c_void,
        io,
        time::{Duration, Instant},
    };

    const VK_CONTROL: u16 = 0x11;
    const VK_MENU: u16 = 0x12;
    const VK_F2: u16 = 0x71;
    const VK_NUMPAD1: u16 = 0x61;
    const VK_PACKET: u16 = 0xe7;
    const LEFT_CTRL: u32 = 0x08;
    const RIGHT_ALT: u32 = 0x01;
    const LEFT_ALT: u32 = 0x02;
    const NUM_LOCK: u32 = 0x20;
    const ENHANCED: u32 = 0x0100;
    const STD_INPUT_HANDLE: u32 = -10_i32 as u32;
    const COOKED_INPUT: u32 = 0x1 | 0x2 | 0x4; // processed, line, echo

    // KEY_EVENT_RECORD is the 16-byte payload of INPUT_RECORD.
    #[repr(C)]
    struct Record {
        tag: u16,
        padding: u16,
        down: i32,
        repeat: u16,
        vk: u16,
        scan: u16,
        character: u16,
        state: u32,
    }

    const _: () = assert!(size_of::<Record>() == 20);

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
        fn WriteConsoleInputW(
            handle: *mut c_void,
            records: *const Record,
            count: u32,
            written: *mut u32,
        ) -> i32;
    }

    fn record(vk: u16, character: u16, down: bool, state: u32) -> Record {
        Record {
            tag: 1,
            padding: 0,
            down: i32::from(down),
            repeat: 1,
            vk,
            scan: 0,
            character,
            state,
        }
    }

    fn queue(records: &[Record]) -> io::Result<()> {
        let mut written = 0;
        // SAFETY: the records match INPUT_RECORD, all fields are initialized,
        // and both pointers remain valid for this call.
        let ok = unsafe {
            WriteConsoleInputW(
                GetStdHandle(STD_INPUT_HANDLE),
                records.as_ptr(),
                records.len() as u32,
                &mut written,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        assert_eq!(written as usize, records.len());
        Ok(())
    }

    fn check(records: &[Record], expected: &[KeyEvent]) -> io::Result<()> {
        if !records.is_empty() {
            queue(records)?;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !event::poll(remaining)? {
                return Err(io::Error::other(format!(
                    "missing keyboard sentinel; got {got:?}"
                )));
            }
            if let Event::Key(key) = event::read()? {
                // Verify the exact list up to an explicit sentinel rather than
                // treating a short sleep as proof that no duplicate arrived.
                if key.code == KeyCode::F(2) && key.kind == KeyEventKind::Press {
                    break;
                }
                got.push(key);
            }
        }
        assert_eq!(got, expected);
        Ok(())
    }

    fn fixture() -> io::Result<()> {
        use KeyEventKind::{Press, Release};
        let plain = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let k = |ch, mods, kind| KeyEvent::new_with_kind(KeyCode::Char(ch), mods, kind);

        check(
            &[
                record(VK_MENU, 0, false, 0),
                record(VK_PACKET, 'ก' as u16, true, 0),
                record(VK_PACKET, 'ก' as u16, false, 0),
                record(VK_MENU, '้' as u16, false, 0),
                record(VK_MENU, '~' as u16, false, NUM_LOCK),
                // U+1F642: ordinary UTF-16 packet versus Alt completion.
                record(VK_PACKET, 0xd83d, true, 0),
                record(VK_PACKET, 0xde42, true, 0),
                record(VK_PACKET, 0xd83d, false, 0),
                record(VK_PACKET, 0xde42, false, 0),
                record(VK_MENU, 0xd83d, false, 0),
                record(VK_MENU, 0xde42, false, 0),
                // Alt-only numpad composition suppresses the digit.
                record(VK_NUMPAD1, '1' as u16, true, LEFT_ALT | NUM_LOCK),
                // Without a modifier history, preserve Ctrl+Alt even for
                // the same printable character used in the paired AltGr case.
                record(0x43, 'c' as u16, true, LEFT_CTRL | RIGHT_ALT),
                record(0x51, '@' as u16, true, LEFT_CTRL | RIGHT_ALT),
                record(VK_MENU, 0, false, 0),
                // Windows' paired modifier records for an AltGr press.
                record(VK_CONTROL, 0, true, LEFT_CTRL),
                record(VK_MENU, 0, true, LEFT_CTRL | RIGHT_ALT | ENHANCED),
                record(0x51, '@' as u16, true, LEFT_CTRL | RIGHT_ALT),
                record(0x51, '@' as u16, false, LEFT_CTRL | RIGHT_ALT),
                // Same virtual key, but real AltGr text is still plain.
                record(0x43, 'ç' as u16, true, LEFT_CTRL | RIGHT_ALT),
                record(
                    VK_NUMPAD1,
                    '1' as u16,
                    true,
                    LEFT_CTRL | RIGHT_ALT | NUM_LOCK,
                ),
                record(
                    VK_NUMPAD1,
                    '1' as u16,
                    false,
                    LEFT_CTRL | RIGHT_ALT | NUM_LOCK,
                ),
                record(VK_MENU, 0, false, 0),
                // The same letter with actual shortcut modifiers keeps them.
                record(0x43, 'c' as u16, true, LEFT_CTRL),
                record(0x43, 'c' as u16, false, LEFT_CTRL),
                record(0x43, 'c' as u16, true, LEFT_CTRL | LEFT_ALT),
                record(0x4f, 'o' as u16, true, LEFT_CTRL),
                record(0x41, 'a' as u16, true, 0),
                record(0x41, 'a' as u16, false, 0),
                record(VK_F2, 0, true, 0),
            ],
            &[
                k('ก', plain, Press),
                k('ก', plain, Release),
                k('้', plain, Press),
                k('~', plain, Press),
                k('🙂', plain, Press),
                k('🙂', plain, Press),
                k('c', ctrl | alt, Press),
                k('@', ctrl | alt, Press),
                k('@', plain, Press),
                k('@', plain, Release),
                k('ç', plain, Press),
                k('1', plain, Press),
                k('1', plain, Release),
                k('c', ctrl, Press),
                k('c', ctrl, Release),
                k('c', ctrl | alt, Press),
                k('o', ctrl, Press),
                k('a', plain, Press),
                k('a', plain, Release),
            ],
        )?;

        // Queue the full pair, then force WindowsEventSource's first
        // zero-timeout poll to stop after the invisible left Ctrl record.
        // The old dequeue-time comparison loses AltGr across this sleep.
        queue(&[
            record(VK_CONTROL, 0, true, LEFT_CTRL),
            record(VK_MENU, 0, true, LEFT_CTRL | RIGHT_ALT | ENHANCED),
            record(0x51, '@' as u16, true, LEFT_CTRL | RIGHT_ALT),
            record(VK_MENU, 0, false, 0),
            record(VK_F2, 0, true, 0),
        ])?;
        assert!(!event::poll(Duration::ZERO)?);
        std::thread::sleep(Duration::from_millis(100));
        check(&[], &[k('@', plain, Press)])?;

        // An adjacent deliberate pair is byte-for-byte indistinguishable
        // from the AltGr prefix. Preserve the printable cancellation chord,
        // including across a poll boundary, without dropping other AltGr text.
        queue(&[
            record(VK_CONTROL, 0, true, LEFT_CTRL),
            record(VK_MENU, 0, true, LEFT_CTRL | RIGHT_ALT | ENHANCED),
            record(0x43, 'c' as u16, true, LEFT_CTRL | RIGHT_ALT),
            record(0x43, 'c' as u16, false, LEFT_CTRL | RIGHT_ALT),
            record(0x43, 'ç' as u16, true, LEFT_CTRL | RIGHT_ALT),
            record(VK_MENU, 0, false, 0),
            record(VK_F2, 0, true, 0),
        ])?;
        assert!(!event::poll(Duration::ZERO)?);
        std::thread::sleep(Duration::from_millis(100));
        check(
            &[],
            &[
                k('c', ctrl | alt, Press),
                k('c', ctrl | alt, Release),
                k('ç', plain, Press),
            ],
        )?;

        // A modifier observed alone, followed by the other in a later
        // batch, remains a deliberate chord regardless of elapsed time.
        for (first, second, held) in [
            (
                record(VK_CONTROL, 0, true, LEFT_CTRL),
                record(VK_MENU, 0, true, LEFT_CTRL | RIGHT_ALT | ENHANCED),
                LEFT_CTRL,
            ),
            (
                record(VK_MENU, 0, true, RIGHT_ALT | ENHANCED),
                record(VK_CONTROL, 0, true, LEFT_CTRL | RIGHT_ALT),
                RIGHT_ALT,
            ),
        ] {
            check(&[first, record(VK_F2, 0, true, held)], &[])?;
            check(
                &[
                    second,
                    record(0x43, 'c' as u16, true, LEFT_CTRL | RIGHT_ALT),
                    record(0x51, '@' as u16, true, LEFT_CTRL | RIGHT_ALT),
                    record(VK_MENU, 0, false, 0),
                    record(VK_F2, 0, true, 0),
                ],
                &[k('c', ctrl | alt, Press), k('@', ctrl | alt, Press)],
            )?;
        }
        Ok(())
    }

    struct RestoreInput {
        handle: *mut c_void,
        original: u32,
    }

    impl RestoreInput {
        fn set(&self, mode: u32) -> io::Result<()> {
            // SAFETY: the process's console handle remains live for the probe.
            if unsafe { SetConsoleMode(self.handle, mode) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for RestoreInput {
        fn drop(&mut self) {
            let _ = self.set(self.original);
        }
    }

    pub fn run() -> io::Result<()> {
        let mut original = 0;
        // SAFETY: only the parent-provided CONIN$ handle and a valid output
        // pointer are used; GetConsoleMode fails for a non-console handle.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if unsafe { GetConsoleMode(handle, &mut original) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mode = RestoreInput { handle, original };
        mode.set(original & !COOKED_INPUT)?;
        fixture()?;
        // Restoring exact flags matters: disable_raw_mode() alone can turn
        // echo back on even when it was originally off in the parent console.
        mode.set(original)?;
        println!("Windows keyboard records verified");
        Ok(())
    }
}
