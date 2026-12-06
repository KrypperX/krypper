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
    if std::env::args_os().len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "krypper-tui is an offline fixture; it takes no arguments",
        ));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "krypper-tui requires an interactive terminal",
        ));
    }
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    interact(&mut terminal)
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Attempt each operation even if one fails, including after a draw
        // error or a panic unwinding through the event loop.
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        let _ = execute!(io::stdout(), Show);
        let _ = terminal::disable_raw_mode();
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
