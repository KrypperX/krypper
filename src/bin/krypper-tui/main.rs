//! Explicit, offline TUI integration spike; the regular CLI is unchanged.

mod adapter;
mod view;

use adapter::Run;
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use std::io::{self, IsTerminal, Stdout};
use std::time::{Duration, Instant};

const STEP: Duration = Duration::from_millis(300);
const INPUT_LIMIT: usize = 256;

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|arg| arg != "--take-terminal") || args.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "run krypper-tui --take-terminal in a standalone terminal you control",
        ));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "krypper-tui requires an interactive terminal",
        ));
    }
    // The caller explicitly grants exclusive use of an ordinary terminal screen.
    // Terminal handles alone cannot tell us whether a launcher owns its display.
    let guard = TerminalGuard::enable_raw_mode()?;
    run_terminal_session(
        || execute!(io::stdout(), EnterAlternateScreen),
        || {
            let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
            interact(&mut terminal)
        },
        || guard.finish(),
    )
}

fn run_terminal_session(
    enter_screen: impl FnOnce() -> io::Result<()>,
    interact: impl FnOnce() -> io::Result<()>,
    restore: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let run = enter_screen().and_then(|()| interact());
    session_result(run, restore())
}

struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn enable_raw_mode() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self { active: true })
    }

    fn finish(mut self) -> io::Result<()> {
        let restoration = restore_terminal();
        self.active = false;
        restoration
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Partial setup and unwinding still get best-effort restoration.
        if self.active {
            let _ = restore_terminal();
        }
    }
}

fn restore_terminal() -> io::Result<()> {
    restore_steps(
        || execute!(io::stdout(), LeaveAlternateScreen),
        || execute!(io::stdout(), Show),
        terminal::disable_raw_mode,
    )
}

fn restore_steps(
    leave_screen: impl FnOnce() -> io::Result<()>,
    show_cursor: impl FnOnce() -> io::Result<()>,
    disable_raw: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    // Do not short-circuit: stdout may fail while the input mode can still be restored.
    let screen = leave_screen();
    let cursor = show_cursor();
    let raw_mode = disable_raw();
    screen.and(cursor).and(raw_mode)
}

fn session_result(run: io::Result<()>, restoration: io::Result<()>) -> io::Result<()> {
    match (run, restoration) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(restoration)) => Err(io::Error::new(
            restoration.kind(),
            format!("failed to restore terminal: {restoration}"),
        )),
        (Err(error), Err(restoration)) => Err(io::Error::new(
            error.kind(),
            format!("{error}; additionally failed to restore terminal: {restoration}"),
        )),
    }
}

fn interact(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> io::Result<()> {
    let mut input = String::new();
    let mut prompt = String::new();
    let mut run: Option<Run> = None;
    let mut next_step = None;
    let mut redraw = true;

    loop {
        if next_step.is_some_and(|deadline| Instant::now() >= deadline) {
            if let Some(active) = run.as_mut() {
                active.step()?;
                next_step = active.running()?.then(|| Instant::now() + STEP);
            }
            redraw = true;
        }

        if redraw {
            let snapshot = run.as_ref().map(Run::snapshot).transpose()?;
            let transcript = run.as_ref().map(Run::text);
            terminal.draw(|frame| {
                view::render(
                    frame,
                    &input,
                    &prompt,
                    transcript.as_deref().unwrap_or(""),
                    snapshot,
                )
            })?;
            redraw = false;
        }

        let ready = match next_step {
            Some(deadline) => event::poll(deadline.saturating_duration_since(Instant::now()))?,
            None => true, // Block for input while idle rather than polling.
        };
        if !ready {
            continue;
        }
        match event::read()? {
            Event::Resize(..) => redraw = true,
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                match key.code {
                    KeyCode::Esc if key.kind == KeyEventKind::Press => {
                        if let Some(active) = run.as_mut() {
                            active.cancel()?;
                        }
                        return Ok(());
                    }
                    KeyCode::Char('c')
                        if key.modifiers.contains(KeyModifiers::CONTROL)
                            && key.kind == KeyEventKind::Press =>
                    {
                        if let Some(active) = run.as_mut() {
                            active.cancel()?;
                        }
                        next_step = None;
                        redraw = true;
                    }
                    KeyCode::Enter
                        if key.kind == KeyEventKind::Press
                            && next_step.is_none()
                            && !input.trim().is_empty() =>
                    {
                        prompt = std::mem::take(&mut input);
                        run = Some(Run::start()?);
                        next_step = Some(Instant::now() + STEP);
                        redraw = true;
                    }
                    KeyCode::Char(ch)
                        if next_step.is_none()
                            && !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                            && !ch.is_control()
                            && input.len() + ch.len_utf8() <= INPUT_LIMIT =>
                    {
                        input.push(ch);
                        redraw = true;
                    }
                    KeyCode::Backspace if next_step.is_none() => {
                        input.pop();
                        redraw = true;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn terminal_restoration_tries_all_steps_and_reports_failure_after_normal_exit() {
        for failed in 0..3 {
            let steps = Cell::new(0);
            let step = |step_number| {
                assert_eq!(steps.get(), step_number);
                steps.set(step_number + 1);
                if step_number == failed {
                    Err(io::Error::other("fixture cleanup failure"))
                } else {
                    Ok(())
                }
            };
            let result = restore_steps(|| step(0), || step(1), || step(2));
            assert_eq!(steps.get(), 3);
            let error = session_result(Ok(()), result).unwrap_err();
            assert!(error.to_string().contains("failed to restore terminal"));
            assert!(error.to_string().contains("fixture cleanup failure"));
        }
    }

    #[test]
    fn terminal_setup_failure_is_reported_with_failed_rollback() {
        let error = run_terminal_session(
            || {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "enter screen failed",
                ))
            },
            || panic!("interaction must not start after failed setup"),
            || Err(io::Error::other("raw mode rollback failed")),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains("enter screen failed"));
        assert!(error.to_string().contains("raw mode rollback failed"));
    }

    #[test]
    fn terminal_restoration_failure_does_not_hide_an_interaction_error() {
        let result = session_result(
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "fixture interaction failure",
            )),
            Err(io::Error::other("fixture cleanup failure")),
        );
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains("fixture interaction failure"));
        assert!(error.to_string().contains("fixture cleanup failure"));
    }
}
