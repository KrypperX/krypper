use std::time::Duration;

use crossterm_winapi::{Console, Handle, InputRecord};
use winapi::um::wincon::{PeekConsoleInputW, INPUT_RECORD, KEY_EVENT};

use crate::event::{
    sys::windows::{parse::MouseButtonsPressed, poll::WinApiPoll},
    Event,
};

#[cfg(feature = "event-stream")]
use crate::event::sys::Waker;
use crate::event::{
    source::EventSource,
    sys::windows::parse::{handle_key_event, handle_mouse_event, is_altgr_right_alt, KeyboardState},
    timeout::PollTimeout,
    InternalEvent,
};

pub(crate) struct WindowsEventSource {
    console: Console,
    input_handle: Handle,
    poll: WinApiPoll,
    keyboard: KeyboardState,
    mouse_buttons_pressed: MouseButtonsPressed,
}

impl WindowsEventSource {
    pub(crate) fn new() -> std::io::Result<WindowsEventSource> {
        let input_handle = Handle::current_in_handle()?;
        let console = Console::from(input_handle.clone());
        Ok(WindowsEventSource {
            console,
            input_handle,

            #[cfg(not(feature = "event-stream"))]
            poll: WinApiPoll::new(),
            #[cfg(feature = "event-stream")]
            poll: WinApiPoll::new()?,

            keyboard: KeyboardState::default(),
            mouse_buttons_pressed: MouseButtonsPressed::default(),
        })
    }

    fn right_alt_is_next(&self) -> bool {
        // Peek at one native record only when a fresh left Ctrl press could
        // be AltGr. This uses the same handle, consumes nothing, and does
        // not rely on the time between subsequent poll calls.
        let mut record = INPUT_RECORD::default();
        let mut count = 0;
        // SAFETY: the input handle remains owned here; both outputs are
        // initialized and valid for the lifetime of this one-record call.
        let ok = unsafe { PeekConsoleInputW(*self.input_handle, &mut record, 1, &mut count) };
        if ok == 0 || count != 1 || record.EventType != KEY_EVENT {
            return false;
        }
        matches!(InputRecord::from(record), InputRecord::KeyEvent(key) if is_altgr_right_alt(&key))
    }
}

impl EventSource for WindowsEventSource {
    fn try_read(&mut self, timeout: Option<Duration>) -> std::io::Result<Option<InternalEvent>> {
        let poll_timeout = PollTimeout::new(timeout);

        loop {
            if let Some(event_ready) = self.poll.poll(poll_timeout.leftover())? {
                let number = self.console.number_of_console_input_events()?;
                if event_ready && number != 0 {
                    let record = self.console.read_single_input_event()?;
                    if !matches!(record, InputRecord::KeyEvent(_)) {
                        self.keyboard.interrupt_pair();
                    }
                    let event = match record {
                        InputRecord::KeyEvent(record) => {
                            let queued_right_alt =
                                self.keyboard.may_begin_altgr(&record) && self.right_alt_is_next();
                            handle_key_event(record, &mut self.keyboard, queued_right_alt)
                        }
                        InputRecord::MouseEvent(record) => {
                            let mouse_event =
                                handle_mouse_event(record, &self.mouse_buttons_pressed);
                            self.mouse_buttons_pressed = MouseButtonsPressed {
                                left: record.button_state.left_button(),
                                right: record.button_state.right_button(),
                                middle: record.button_state.middle_button(),
                            };

                            mouse_event
                        }
                        InputRecord::WindowBufferSizeEvent(record) => {
                            // windows starts counting at 0, unix at 1, add one to replicate unix behaviour.
                            Some(Event::Resize(
                                (record.size.x as i32 + 1) as u16,
                                (record.size.y as i32 + 1) as u16,
                            ))
                        }
                        InputRecord::FocusEvent(record) => {
                            let event = if record.set_focus {
                                Event::FocusGained
                            } else {
                                self.keyboard = KeyboardState::default();
                                Event::FocusLost
                            };
                            Some(event)
                        }
                        _ => None,
                    };

                    if let Some(event) = event {
                        return Ok(Some(InternalEvent::Event(event)));
                    }
                }
            }

            if poll_timeout.elapsed() {
                return Ok(None);
            }
        }
    }

    #[cfg(feature = "event-stream")]
    fn waker(&self) -> Waker {
        self.poll.waker()
    }
}
