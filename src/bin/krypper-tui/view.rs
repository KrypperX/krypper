use crate::capture::EventStatus;
use crate::editor::{visible_line, visible_line_for_caret};
use krypper::frontend::FrontendTaskSnapshot;
use krypper::task_lifecycle::TaskState;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use std::collections::VecDeque;

mod reply_text;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use reply_text::live_reply_text;
pub(super) use reply_text::recorded_reply_text;

/// A local viewport over a bounded fixture reply, not a history store.
#[derive(Default)]
pub(super) struct ReplyViewport {
    reading_row: Option<u16>,
    last_top: u16,
    height: u16,
    recorded_layout: Option<RecordedLayout>,
}

#[derive(Clone, Copy, Default)]
struct RecordedLayout {
    width: u16,
    folded_diffs: bool,
}

impl ReplyViewport {
    pub(super) fn start_at_top() -> Self {
        Self {
            reading_row: Some(0),
            recorded_layout: Some(RecordedLayout::default()),
            ..Self::default()
        }
    }

    fn measure(&mut self, wrapped_rows: usize, height: u16) -> u16 {
        self.height = height;
        // The fixture adapter caps text at 1024 bytes. Saturate defensively to
        // the offset range of Paragraph, and never subtract in the u16 domain.
        self.last_top =
            u16::try_from(wrapped_rows.saturating_sub(usize::from(height))).unwrap_or(u16::MAX);
        self.top()
    }

    fn reflow_recorded(&mut self, text: &Text<'_>, width: u16, folded_diffs: bool) {
        let Some(layout) = self.recorded_layout.as_mut() else {
            return;
        };
        let previous = *layout;
        *layout = RecordedLayout {
            width,
            folded_diffs,
        };
        let Some(row) = self.reading_row.filter(|row| *row > 0) else {
            return;
        };
        if previous.width == 0 || previous.width == width || previous.folded_diffs != folded_diffs {
            return;
        }

        // The capture is bounded and immutable. Walk only as far as the
        // selected text line, and only on a width change. Use the renderer's
        // own wrapping rules so wide glyphs, styles and blank lines agree.
        let mut old = usize::from(row);
        let mut new = 0usize;
        for line in &text.lines {
            let paragraph = Paragraph::new(line.clone()).wrap(Wrap { trim: false });
            let old_rows = paragraph.line_count(previous.width);
            let new_rows = paragraph.line_count(width);
            if old < old_rows {
                new += old.min(new_rows.saturating_sub(1));
                self.reading_row = Some(u16::try_from(new).unwrap_or(u16::MAX));
                return;
            }
            old -= old_rows;
            new += new_rows;
        }
    }

    fn top(&self) -> u16 {
        self.reading_row
            .map_or(self.last_top, |row| row.min(self.last_top))
    }

    pub(super) fn jump_to_start(&mut self) -> bool {
        self.reading_row.replace(0) != Some(0)
    }

    pub(super) fn follow_tail(&mut self) -> bool {
        self.reading_row.take().is_some()
    }

    pub(super) fn line_up(&mut self) -> bool {
        self.scroll_up(1)
    }

    pub(super) fn line_down(&mut self) -> bool {
        self.scroll_down(1)
    }

    pub(super) fn page_up(&mut self) -> bool {
        self.scroll_up(self.height)
    }

    pub(super) fn page_down(&mut self) -> bool {
        self.scroll_down(self.height)
    }

    fn scroll_up(&mut self, rows: u16) -> bool {
        let top = self.top();
        if self.height == 0 || (top == 0 && self.reading_row.is_some()) {
            return false;
        }
        // Enter reading mode even before the first overflow.
        self.reading_row = Some(top.saturating_sub(rows));
        true
    }

    fn scroll_down(&mut self, rows: u16) -> bool {
        if self.height == 0 || self.reading_row.is_none() {
            return false;
        }
        let next = self.top().saturating_add(rows);
        self.reading_row = (next < self.last_top).then_some(next);
        true
    }
}

#[derive(Clone, Copy)]
pub(super) enum ComposerStatus {
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    Starting,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    LocalCancellationPending,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    LocalWorking {
        bright: bool,
    },
    Task(Option<TaskState>),
}

fn status_text(label: &str, lines: usize, width: u16) -> String {
    if lines > 1 {
        let draft = format!("draft ({lines} lines)");
        let detail = if label.is_empty() {
            draft
        } else {
            format!("{label} | {draft}")
        };
        if detail.len() <= usize::from(width) {
            return detail;
        }
    }
    label.to_owned()
}

#[derive(Clone, Copy)]
pub(super) enum ComposerMode {
    Preview,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    LocalRead,
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    LocalModel,
}

fn key_hints(mode: ComposerMode, running: bool, width: u16) -> &'static str {
    // Keep each hint group whole. While running, expose cancellation and exit
    // before optional navigation; otherwise show the current mode's submission.
    let choices: &[&str] = if running {
        &[
            "Ctrl+C: cancel | Esc: exit | PgUp/PgDn: reply | Ctrl+Home/End",
            "Ctrl+C: cancel | Esc: exit | PgUp/PgDn: reply",
            "Ctrl+C: cancel | Esc: exit",
            "^C | Esc",
        ]
    } else {
        match mode {
            ComposerMode::Preview => &[
                "Enter: run | Esc: exit | /help: menu | Ctrl+O: newline | PgUp/PgDn: reply | Ctrl+Home/End",
                "Enter: run | Esc: exit | /help: menu | Ctrl+O: newline | PgUp/PgDn: reply",
                "Enter: run | Esc: exit | /help: menu | Ctrl+O: newline",
                "Enter: run | Esc: exit | /help: menu",
                "Enter: run | Esc: exit | /help",
                "Enter: run | Esc: exit",
                "Enter | Esc",
            ],
            #[cfg(any(test, target_os = "linux", target_os = "macos"))]
            ComposerMode::LocalRead => &[
                "Enter: read | Esc: exit | /help: menu | PgUp/PgDn: reply | Ctrl+Home/End",
                "Enter: read | Esc: exit | /help: menu | PgUp/PgDn: reply",
                "Enter: read | Esc: exit | /help: menu",
                "Enter: read | Esc: exit | /help",
                "Enter: read | Esc: exit",
                "Enter | Esc",
            ],
            #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
            ComposerMode::LocalModel => &[
                "Enter: send | Ctrl+O: newline | Esc: exit | PgUp/PgDn: reply",
                "Enter: send | Ctrl+O: newline | Esc: exit",
                "Enter: send | Esc: exit",
                "Enter | Esc",
            ],
        }
    };
    choices
        .iter()
        .copied()
        .chain(["Esc", ""])
        .find(|hint| hint.len() <= usize::from(width))
        .unwrap_or_default()
}

fn content_area(area: Rect) -> Rect {
    // Keep the same inset across TUI screens. Small terminals keep every
    // available cell for the transcript, status or composer.
    if area.width >= 64 && area.height >= 16 {
        Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2)
    } else {
        area
    }
}

pub(super) fn render_events<'a>(
    frame: &mut Frame<'_>,
    title: &str,
    outcome: EventStatus,
    text: impl Into<Text<'a>>,
    reply: &mut ReplyViewport,
    folded_diffs: bool,
) {
    let area = content_area(frame.area());
    // Reserve the authoritative status first and a transcript row next.
    // The title and shortcuts can disappear on short terminals without
    // changing the meaning of the status or the actual keyboard controls.
    let [heading, status, body, keys] = Layout::vertical([
        Constraint::Length(u16::from(area.height >= 4)),
        Constraint::Length(u16::from(area.height >= 1)),
        Constraint::Min(u16::from(area.height >= 2)),
        Constraint::Length(u16::from(area.height >= 3)),
    ])
    .areas(area);
    frame.render_widget(
        Line::styled(title, Style::default().fg(Color::Cyan)),
        heading,
    );
    let label = outcome.label(status.width);
    let line = match outcome.usage_suffix(status.width) {
        Some(suffix) => Line::from(vec![Span::raw(label), Span::raw(suffix)]),
        None => Line::raw(label),
    };
    frame.render_widget(line, status);
    if !body.is_empty() {
        let text = text.into();
        reply.reflow_recorded(&text, body.width, folded_diffs);
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let offset = reply.measure(paragraph.line_count(body.width), body.height);
        frame.render_widget(paragraph.scroll((offset, 0)), body);
    } else {
        reply.measure(0, 0);
    }
    let newer_rows_below = reply.top() < reply.last_top;
    let hints = event_key_hints(keys.width, folded_diffs, newer_rows_below);
    frame.render_widget(Line::raw(hints), keys);
    // Keep a visible, valid cursor; no alternate hidden-cursor cleanup state.
    frame.set_cursor_position((
        area.right().saturating_sub(1),
        area.bottom().saturating_sub(1),
    ));
}

fn event_key_hints(width: u16, folded_diffs: bool, newer_rows_below: bool) -> &'static str {
    macro_rules! return_hints {
        ($action:literal) => {
            [
                concat!(
                    "Up/Down: row | PgUp/PgDn: page | End: latest | d: ",
                    $action,
                    " | Esc/Ctrl+C: exit"
                ),
                concat!("End: latest d:", $action, " Esc/^C"),
                concat!("End: latest d:", $action, " Esc"),
            ]
        };
    }
    if newer_rows_below {
        let hints = if folded_diffs {
            return_hints!("show")
        } else {
            return_hints!("hide")
        };
        if let Some(hint) = hints
            .into_iter()
            .find(|hint| hint.len() <= usize::from(width))
        {
            return hint;
        }
    }

    macro_rules! choices {
        ($action:literal) => {
            [
                concat!(
                    "Up/Down: row | PgUp/PgDn: page | Home/End: jump | d: ",
                    $action,
                    " | Esc/Ctrl+C: exit"
                ),
                concat!("Up/Down PgUp/Dn d:", $action, " Esc/^C"),
                concat!("PgUp/Dn Home/End d:", $action, " Esc"),
                concat!("PgUp/Dn d:", $action, " Esc/^C"),
                concat!("d:", $action, " Esc/^C"),
                "Esc",
                "",
            ]
        };
    }
    let hints = if folded_diffs {
        choices!("show")
    } else {
        choices!("hide")
    };
    hints
        .into_iter()
        .find(|hint| hint.len() <= usize::from(width))
        .unwrap_or_default()
}

// The current turn is separate. Retain at most seven preceding preview
// exchanges; their drafts and replies already have fixed byte limits.
const MAX_PREVIEW_HISTORY: usize = 7;

#[derive(Default)]
pub(super) struct PreviewHistory {
    turns: VecDeque<String>,
    omitted: bool,
}

impl PreviewHistory {
    pub(super) fn record(&mut self, prompt: &str, reply: &str, state: TaskState) {
        let outcome = match state {
            TaskState::Succeeded => "Succeeded",
            TaskState::Cancelled => "Cancelled",
            TaskState::Failed => "Failed",
            _ => return,
        };
        if self.turns.len() == MAX_PREVIEW_HISTORY {
            self.turns.pop_front();
            self.omitted = true;
        }
        let mut turn = format!("You: {prompt}\n");
        if !reply.is_empty() {
            turn.push_str(&format!("Krypper: {reply}\n"));
        }
        turn.push_str(&format!("[{outcome}]"));
        self.turns.push_back(turn);
    }

    pub(super) fn conversation<'a>(&'a self, prompt: &str, reply: &str) -> Text<'a> {
        if prompt.is_empty() {
            return Text::from(vec![
                Line::styled("Krypper preview", Style::default().fg(Color::Cyan)),
                Line::raw("Scripted replies. No model connected."),
                Line::raw("Commands: Ctrl+P or /help"),
            ]);
        }
        let mut conversation = Text::default();
        if self.omitted {
            conversation
                .lines
                .push(Line::raw("[Earlier turns omitted]"));
        }
        for turn in &self.turns {
            conversation.lines.extend(Text::from(turn.as_str()).lines);
            conversation.lines.push(Line::default());
        }
        conversation
            .lines
            .extend(Text::from(format!("You: {prompt}")).lines);
        if !reply.is_empty() {
            conversation
                .lines
                .extend(Text::from(format!("Krypper: {reply}")).lines);
        }
        conversation
    }
}

pub(super) fn render(
    frame: &mut Frame<'_>,
    input: &str,
    input_cursor: usize,
    conversation: Text<'_>,
    snapshot: Option<FrontendTaskSnapshot>,
    reply: &mut ReplyViewport,
) {
    render_state(
        frame,
        input,
        input_cursor,
        conversation,
        ComposerStatus::Task(snapshot.map(|view| view.state)),
        ComposerMode::Preview,
        reply,
    );
}

pub(super) fn render_state(
    frame: &mut Frame<'_>,
    input: &str,
    input_cursor: usize,
    conversation: Text<'_>,
    status_state: ComposerStatus,
    mode: ComposerMode,
    reply: &mut ReplyViewport,
) {
    let area = content_area(frame.area());
    let line_count = input.split('\n').count();
    let extra_rows = (line_count - 1)
        .min(2)
        .min(usize::from(area.height.saturating_sub(12))) as u16;
    let height = area.height;
    // Keep the composer and caret usable on a one-row terminal. Allocate the
    // real task state (or draft line count) next, then the transcript and hints.
    let input_height = u16::from(height > 0) + extra_rows;
    let (label, color, cancellable, pulse_color) = match status_state {
        #[cfg(any(test, target_os = "linux", target_os = "macos"))]
        ComposerStatus::Starting => ("starting", Color::Yellow, true, None),
        #[cfg(any(test, target_os = "linux", target_os = "macos"))]
        ComposerStatus::LocalCancellationPending => ("cancelling", Color::Yellow, true, None),
        #[cfg(any(test, target_os = "linux", target_os = "macos"))]
        ComposerStatus::LocalWorking { bright } => (
            "running",
            Color::Yellow,
            true,
            Some(if bright {
                Color::LightYellow
            } else {
                Color::Yellow
            }),
        ),
        ComposerStatus::Task(state) => {
            let color = match state {
                Some(TaskState::Running) => Color::Yellow,
                Some(TaskState::Succeeded) => Color::Green,
                Some(TaskState::Cancelled | TaskState::Failed) => Color::Red,
                _ => Color::Cyan,
            };
            (
                state.map_or("", TaskState::as_str),
                color,
                state == Some(TaskState::Running),
                None,
            )
        }
    };
    let status_height = u16::from(height >= 2 && (!label.is_empty() || line_count > 1));
    let keys_height = u16::from(height >= input_height + status_height + 2);
    let [body, status, input_area, keys] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(status_height),
        Constraint::Length(input_height),
        Constraint::Length(keys_height),
    ])
    .areas(area);
    let text = status_text(label, line_count, status.width);
    let keep_marker = text.len() + 2 <= usize::from(status.width);
    let mut status_line = Line::styled(text, Style::default().fg(color));
    if let Some(pulse_color) = pulse_color.filter(|_| keep_marker) {
        status_line
            .spans
            .push(Span::styled(" ●", Style::default().fg(pulse_color)));
    }
    frame.render_widget(status_line, status);
    if body.is_empty() {
        reply.measure(0, 0);
    } else {
        let paragraph = Paragraph::new(conversation).wrap(Wrap { trim: false });
        let offset = reply.measure(paragraph.line_count(body.width), body.height);
        frame.render_widget(paragraph.scroll((offset, 0)), body);
    }

    // Keep the active draft line and its grapheme-aligned caret in view.
    let mut caret = (area.x, area.y);
    if !input_area.is_empty() {
        let prefix = &input[..input_cursor];
        let active = prefix.bytes().filter(|&ch| ch == b'\n').count();
        let line_cursor = prefix.rsplit('\n').next().unwrap_or_default().len();
        let height = usize::from(input_area.height);
        let start = active.saturating_sub(height - 1);
        for (row, line) in input.split('\n').skip(start).take(height).enumerate() {
            let y = input_area.y + row as u16;
            let area = Rect::new(input_area.x, y, input_area.width, 1);
            let selected = start + row == active;
            let position = if selected { line_cursor } else { line.len() };
            let indent = if area.width >= 3 { 2 } else { 0 };
            let text_width = area.width - indent;
            let (content, col) = if selected {
                visible_line_for_caret(line, position, text_width)
            } else {
                visible_line(line, position, text_width)
            };
            let marker = match (indent, row) {
                (0, _) => "",
                (_, 0) => "› ",
                _ => "  ",
            };
            frame.render_widget(
                Line::from(vec![
                    Span::styled(marker, Style::default().fg(Color::Cyan)),
                    Span::raw(content),
                ]),
                area,
            );
            if selected {
                caret = (area.x + indent + col, y);
            }
        }
    }
    // A visible caret also avoids Ratatui's hidden-cursor Drop path on output errors.
    frame.set_cursor_position(caret);
    let hints = if !cancellable && crate::palette::help_discovery(input) {
        let choices = if input == crate::palette::HELP_COMMAND {
            [
                "/help | Enter: menu | Esc: exit",
                "/help | Enter: menu",
                "/help",
            ]
        } else {
            [
                "/help | Tab: complete | Esc: exit",
                "/help | Tab: complete",
                "/help",
            ]
        };
        choices
            .into_iter()
            .find(|label| label.len() <= usize::from(keys.width))
            .unwrap_or_else(|| key_hints(mode, cancellable, keys.width))
    } else {
        key_hints(mode, cancellable, keys.width)
    };
    frame.render_widget(Line::from(hints), keys);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::Run;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::Terminal;

    fn render(
        frame: &mut Frame<'_>,
        input: &str,
        cursor: usize,
        prompt: &str,
        transcript: &str,
        snapshot: Option<FrontendTaskSnapshot>,
        viewport: &mut ReplyViewport,
    ) {
        let empty = PreviewHistory::default();
        super::render(
            frame,
            input,
            cursor,
            empty.conversation(prompt, transcript),
            snapshot,
            viewport,
        );
    }

    #[test]
    fn preview_history_is_bounded_and_keeps_terminal_outcomes_in_order() {
        let mut history = PreviewHistory::default();
        history.record("not terminal", "", TaskState::Running);
        for n in 0..(MAX_PREVIEW_HISTORY + 1) {
            history.record(
                &format!("earlier {n}"),
                if n == 1 { "first retained reply" } else { "" },
                if n == 1 {
                    TaskState::Cancelled
                } else {
                    TaskState::Succeeded
                },
            );
        }
        let rendered = history.conversation("current", "latest reply");
        let lines: Vec<_> = rendered.lines.iter().map(|line| line.to_string()).collect();
        assert_eq!(history.turns.len(), MAX_PREVIEW_HISTORY);
        assert_eq!(
            &lines[..4],
            [
                "[Earlier turns omitted]",
                "You: earlier 1",
                "Krypper: first retained reply",
                "[Cancelled]",
            ]
        );
        assert!(!lines
            .iter()
            .any(|line| line == "You: earlier 0" || line == "You: not terminal"));
        assert_eq!(
            &lines[lines.len() - 2..],
            ["You: current", "Krypper: latest reply"]
        );
    }

    fn screen(width: u16, height: u16, input: &str, prompt: &str, transcript: &str) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    input,
                    input.len(),
                    prompt,
                    transcript,
                    None,
                    &mut ReplyViewport::default(),
                )
            })
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn diff_colors_reach_terminal_cells_and_status_does_not_inherit_them() {
        let mut terminal = Terminal::new(TestBackend::new(32, 9)).unwrap();
        terminal
            .draw(|frame| {
                render_events(
                    frame,
                    "Captured",
                    EventStatus::new("Recorded outcome: failed", "Failed"),
                    recorded_reply_text("~~~diff\n@@ -1 +1 @@\n-old\n+new\n~~~", &[], false),
                    &mut ReplyViewport::start_at_top(),
                    false,
                );
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        assert_eq!(buf[(0, 1)].fg, Color::Reset);
        assert_eq!(buf[(0, 4)].symbol(), "-");
        assert_eq!(buf[(0, 4)].fg, Color::Red);
        assert_eq!(buf[(0, 5)].symbol(), "+");
        assert_eq!(buf[(0, 5)].fg, Color::Green);
    }

    #[test]
    fn recorded_fence_styles_reach_terminal_cells_without_styling_the_outcome() {
        let mut terminal = Terminal::new(TestBackend::new(32, 9)).unwrap();
        terminal
            .draw(|frame| {
                render_events(
                    frame,
                    "Recorded",
                    EventStatus::new("Recorded outcome: succeeded", "Succeeded"),
                    recorded_reply_text("intro\n```text\nexample\n```\nafter", &[], false),
                    &mut ReplyViewport::start_at_top(),
                    false,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 1)].fg, Color::Reset);
        assert_eq!(buffer[(0, 2)].fg, Color::Reset);
        assert!(buffer[(0, 3)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(0, 4)].symbol(), "e");
        assert_eq!(buffer[(0, 4)].fg, Color::Cyan);
        assert!(buffer[(0, 5)].modifier.contains(Modifier::BOLD));
        assert_eq!(buffer[(0, 6)].fg, Color::Reset);
    }

    #[test]
    fn spacious_read_only_views_leave_the_same_inset_and_keep_the_outcome() {
        for (title, status) in [
            ("Captured events (read-only)", "Recorded outcome: succeeded"),
            ("Live events (read-only)", "Outcome: succeeded"),
        ] {
            let label = EventStatus::new(status, "Succeeded");
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let transcript = "x".repeat(160);
            terminal
                .draw(|frame| {
                    render_events(
                        frame,
                        title,
                        label,
                        transcript.as_str(),
                        &mut ReplyViewport::start_at_top(),
                        false,
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            for y in 0..24 {
                for x in 0..80 {
                    if x == 0 || x == 79 || y == 0 || y == 23 {
                        assert_eq!(buffer[(x, y)].symbol(), " ", "{title} ({x}, {y})");
                    }
                }
            }
            let row = |y| (1..79).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            assert_eq!(row(1).trim_end(), title);
            assert_eq!(row(2).trim_end(), status);
            assert_eq!(row(3).len(), 78);
            assert!(row(3).bytes().all(|b| b == b'x'));
            let cursor = terminal.get_cursor_position().unwrap();
            assert_eq!((cursor.x, cursor.y), (78, 22));
        }
    }

    #[test]
    fn spacious_preview_leaves_one_cell_on_all_four_edges() {
        for (width, height) in [(64, 16), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let reply = "x".repeat(usize::from(width) * 2);
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        "draft",
                        5,
                        "sample",
                        &reply,
                        None,
                        &mut ReplyViewport::start_at_top(),
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            for y in 0..height {
                for x in 0..width {
                    if x == 0 || x == width - 1 || y == 0 || y == height - 1 {
                        assert_eq!(buffer[(x, y)].symbol(), " ", "{width}x{height} ({x}, {y})");
                    }
                }
            }
            assert_eq!(buffer[(1, 1)].symbol(), "Y");
            assert!((2..height - 3).any(|y| buffer[(width - 2, y)].symbol() == "x"));
            assert_eq!(buffer[(1, height - 3)].symbol(), "›");
            let caret = terminal.get_cursor_position().unwrap();
            assert_eq!((caret.x, caret.y), (8, height - 3));
        }
    }

    #[test]
    fn compact_conversation_keeps_the_response_visible_after_a_long_prompt() {
        let prompt = "wide ".repeat(120);
        let screen = screen(64, 12, "", &prompt, "This scripted sample");
        assert!(!screen.contains("You: wide"));
        assert!(screen.contains("Krypper: This scripted sample"));
    }

    #[test]
    fn short_conversation_preserves_word_wrapped_prompt_rows() {
        let first = "a".repeat(32);
        let second = "b".repeat(32);
        let third = "c".repeat(32);
        let prompt = format!("{first} {second} {third}");
        let rendered = screen(64, 16, "", &prompt, "This scripted sample");
        assert!(rendered.contains(&first));
        assert!(rendered.contains(&second));
        assert!(rendered.contains(&third));
        assert!(rendered.contains("Krypper: This scripted sample"));
    }

    #[test]
    fn one_line_composer_tracks_the_end_after_a_multicolumn_edit() {
        let input = format!("{}e\u{301}界end", "a".repeat(120));
        let mut edited = input.clone();
        let before = screen(80, 12, &input, "", "");
        assert!(before.contains("e\u{301}界 end"));
        edited.pop();
        let after = screen(80, 12, &edited, "", "");
        assert!(after.contains("e\u{301}界 en"));
        assert!(!after.contains("界 end"));
    }

    #[test]
    fn multiline_editor_keeps_the_latest_line_visible_at_compact_height() {
        let compact = screen(64, 12, "old draft\nlatest draft", "", "");
        assert!(!compact.contains("old draft"));
        assert!(compact.contains("latest draft"));
        assert!(compact.contains("draft (2 lines)"));
        let tall = screen(80, 18, "old draft\nlatest draft", "", "");
        assert!(tall.contains("old draft"));
        assert!(tall.contains("latest draft"));
    }

    #[test]
    fn a_moved_cursor_keeps_an_earlier_draft_line_visible_in_compact_layout() {
        let draft = "earlier draft\nlatest draft";
        let mut terminal = Terminal::new(TestBackend::new(64, 12)).unwrap();
        terminal
            .draw(|frame| render(frame, draft, 0, "", "", None, &mut ReplyViewport::default()))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("earlier draft"));
        assert!(!text.contains("latest draft"));
    }

    #[test]
    fn submitted_prompt_preserves_line_breaks_without_hiding_the_reply() {
        let rendered = screen(
            64,
            16,
            "",
            "first line\nsecond line",
            "This scripted sample",
        );
        assert!(rendered.contains("You: first line"));
        assert!(rendered.contains("second line"));
        assert!(rendered.contains("Krypper: This scripted sample"));
    }

    #[test]
    fn transcript_fills_from_the_top_then_scrolls_above_the_fixed_composer() {
        let mut terminal = Terminal::new(TestBackend::new(32, 9)).unwrap();
        let mut reply = ReplyViewport::default();
        let draft = "keep typing";
        let mut draw = |prompt, text, reply: &mut ReplyViewport| {
            terminal
                .draw(|frame| render(frame, draft, draft.len(), prompt, text, None, reply))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks_exact(32)
                .map(|row| {
                    row.iter()
                        .map(|cell| cell.symbol())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        let startup = draw("", "", &mut reply);
        assert_eq!(startup[0], "Krypper preview");
        assert!(startup[6].is_empty());
        assert!(startup[7].contains(draft));

        let fit = draw(
            "short prompt",
            "one\ntwo\nthree\nfour\nfive\nsix",
            &mut reply,
        );
        assert_eq!(fit[0], "You: short prompt");
        assert_eq!(fit[1], "Krypper: one");
        assert_eq!(fit[6], "six");
        assert_eq!(fit[7], startup[7]);

        let overflow = "one\ntwo\nthree\nfour\nfive\nsix\nseven";
        let latest = draw("short prompt", overflow, &mut reply);
        assert_eq!(latest[0], "Krypper: one");
        assert_eq!(latest[6], "seven");
        assert_eq!(latest[7], startup[7]);
        assert!(reply.page_up());
        let paused = draw("short prompt", overflow, &mut reply);
        assert_eq!(paused, fit);
        let more = (8..=17)
            .map(|row| format!("row {row}"))
            .collect::<Vec<_>>()
            .join("\n");
        let extended = format!("{overflow}\n{more}");
        assert_eq!(draw("short prompt", &extended, &mut reply), paused);

        // Page Down advances one page without jumping ahead to the tail.
        assert!(reply.page_down());
        let next_page = draw("short prompt", &extended, &mut reply);
        assert_eq!(next_page[0], "seven");
        assert_eq!(next_page[6], "row 13");
        assert_eq!(next_page[7], startup[7]);
        let latest_text = format!("{extended}\nrow 18");
        assert_eq!(draw("short prompt", &latest_text, &mut reply), next_page);

        // Only reaching the bottom resumes following incoming text.
        assert!(reply.page_down());
        assert_eq!(draw("short prompt", &latest_text, &mut reply)[6], "row 18");
        let resumed = draw(
            "short prompt",
            &format!("{latest_text}\nrow 19"),
            &mut reply,
        );
        assert_eq!(resumed[6], "row 19");
        assert_eq!(resumed[7], startup[7]);
    }

    #[test]
    fn event_reply_wrap_preserves_representative_unicode_graphemes() {
        use ratatui::buffer::CellWidth;

        // Assert the renderer's cells, not physical glyph shaping or font coverage.
        let clusters = ["ก้", "ກ້", "မြ", "界", "日", "👩‍💻", "نُ", "שָ"];
        let message = clusters.concat().repeat(3);

        for width in [7, 12] {
            let mut terminal = Terminal::new(TestBackend::new(width, 12)).unwrap();
            terminal
                .draw(|frame| {
                    render_events(
                        frame,
                        "Events",
                        EventStatus::new("Activity", "Activity"),
                        message.as_str(),
                        &mut ReplyViewport::start_at_top(),
                        false,
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let rows = buffer.content().chunks_exact(usize::from(width));
            let mut painted = Vec::new();
            let mut occupied_rows = 0;
            for row in rows.skip(2).take(9) {
                let mut next_col = 0;
                for (col, cell) in row.iter().enumerate() {
                    let symbol = cell.symbol();
                    if symbol == " " {
                        continue;
                    }
                    // Each symbol must immediately follow the preceding symbol's
                    // full display width. Only continuation and trailing cells
                    // may be blank in this space-free fixture.
                    assert_eq!(col, next_col, "unexpected blank cell at width {width}");
                    next_col += usize::from(symbol.cell_width());
                    painted.push(symbol);
                }
                occupied_rows += usize::from(next_col > 0);
            }
            assert!(occupied_rows > 1, "must wrap at width {width}");
            assert_eq!(painted, clusters.repeat(3), "width {width}");
        }
    }

    #[test]
    fn event_viewport_can_jump_past_multiple_pages_and_resume_following() {
        let mut viewport = ReplyViewport::default();
        assert_eq!(viewport.measure(40, 6), 34);
        assert!(viewport.jump_to_start());
        assert_eq!(viewport.top(), 0);
        assert!(!viewport.jump_to_start());
        assert_eq!(viewport.measure(45, 6), 0);
        assert!(viewport.follow_tail());
        assert_eq!(viewport.top(), 39);
        assert_eq!(viewport.measure(48, 7), 41);
        assert!(!viewport.follow_tail());
    }

    #[test]
    fn event_viewport_follows_live_tail_without_moving_a_manual_reader() {
        let mut terminal = Terminal::new(TestBackend::new(32, 9)).unwrap();
        let first = "START\n1\n2\n3\n4\n5\nFIRST TAIL";
        let extended = format!("{first}\n8\n9\nLATEST TAIL");
        let mut draw = |text: &str, viewport: &mut ReplyViewport| {
            terminal
                .draw(|frame| {
                    render_events(
                        frame,
                        "Events",
                        EventStatus::new("Activity", "Activity"),
                        text,
                        viewport,
                        false,
                    )
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };

        let mut live = ReplyViewport::default();
        let mut recorded = ReplyViewport::start_at_top();
        let recorded_top = draw(first, &mut recorded);
        assert!(recorded_top.contains("START"));
        assert!(!recorded_top.contains("FIRST TAIL"));
        assert!(recorded_top.contains("End: latest d:hide Esc/^C"));
        let live_tail = draw(first, &mut live);
        assert!(live_tail.contains("FIRST TAIL"));
        assert!(!live_tail.contains("End: latest"));
        assert!(live.page_up());
        let reading = draw(first, &mut live);
        assert!(reading.contains("START"));
        assert!(reading.contains("End: latest d:hide Esc/^C"));
        assert_eq!(draw(&extended, &mut live), reading);
        while live.page_down() {}
        let latest = draw(&extended, &mut live);
        assert!(latest.contains("LATEST TAIL"));
        assert!(!latest.contains("End: latest"));
    }

    #[test]
    fn recorded_reflow_keeps_the_reading_line_but_does_not_pin_the_tail() {
        let text = Text::from("one twothree\n\nANCHOR\ntail");
        let mut recorded = ReplyViewport::start_at_top();
        recorded.reflow_recorded(&text, 16, false);
        assert_eq!(recorded.measure(4, 1), 0);
        assert!(recorded.line_down());
        assert!(recorded.line_down());

        recorded.reflow_recorded(&text, 8, false);
        assert_eq!(recorded.measure(5, 1), 3);
        recorded.reflow_recorded(&text, 16, false);
        assert_eq!(recorded.measure(4, 1), 2);

        assert!(recorded.follow_tail());
        recorded.reflow_recorded(&text, 8, false);
        assert_eq!(recorded.measure(5, 1), 4);

        let mut live = ReplyViewport::default();
        live.reflow_recorded(&text, 16, false);
        live.measure(4, 2);
        assert!(live.line_up());
        live.reflow_recorded(&text, 8, false);
        assert_eq!(live.measure(5, 2), 1);
    }

    #[test]
    fn page_up_pins_the_live_view_even_before_the_reply_overflows() {
        let mut viewport = ReplyViewport::default();
        assert_eq!(viewport.measure(3, 6), 0);
        assert!(viewport.page_up());
        assert!(!viewport.page_up());
        assert_eq!(viewport.measure(12, 6), 0);
        while viewport.page_down() {}
        assert_eq!(viewport.measure(15, 6), 9);
    }

    #[test]
    fn event_key_hints_fit_whole_labels_as_width_shrinks() {
        let wide = "Up/Down: row | PgUp/PgDn: page | Home/End: jump | d: hide | Esc/Ctrl+C: exit";
        let compact = "Up/Down PgUp/Dn d:hide Esc/^C";
        let no_interrupt = "PgUp/Dn Home/End d:hide Esc";
        let no_rows = "PgUp/Dn d:hide Esc/^C";
        let paging = "d:hide Esc/^C";
        for (width, expected) in [
            (80, wide),
            (32, compact),
            (compact.len() as u16, compact),
            (compact.len() as u16 - 1, no_interrupt),
            (no_interrupt.len() as u16 - 1, no_rows),
            (no_rows.len() as u16 - 1, paging),
            (paging.len() as u16 - 1, "Esc"),
            (3, "Esc"),
            (2, ""),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, 4)).unwrap();
            terminal
                .draw(|frame| {
                    render_events(
                        frame,
                        "Events",
                        EventStatus::new("Outcome: failed", "Failed"),
                        "Reply text",
                        &mut ReplyViewport::default(),
                        false,
                    );
                })
                .unwrap();
            let row: String = (0..width)
                .map(|col| terminal.backend().buffer()[(col, 3)].symbol())
                .collect();
            assert_eq!(row.trim_end(), expected, "width {width}");
        }
    }

    #[test]
    fn event_diff_hint_advertises_the_next_action_at_each_supported_width() {
        for newer_rows_below in [false, true] {
            for width in 0..=100 {
                let expanded = event_key_hints(width, false, newer_rows_below);
                let folded = event_key_hints(width, true, newer_rows_below);
                assert_eq!(folded, expanded.replace("hide", "show"), "width {width}");
                assert!(folded.len() <= usize::from(width), "width {width}");
            }
        }
        assert_eq!(
            event_key_hints(32, false, false),
            "Up/Down PgUp/Dn d:hide Esc/^C"
        );
        assert_eq!(
            event_key_hints(32, true, false),
            "Up/Down PgUp/Dn d:show Esc/^C"
        );
        assert_eq!(event_key_hints(32, true, true), "End: latest d:show Esc/^C");
        assert_eq!(event_key_hints(3, true, true), "Esc");
    }

    #[test]
    fn event_viewport_rows_pin_and_resume_the_live_tail() {
        let mut viewport = ReplyViewport::default();
        assert_eq!(viewport.measure(8, 3), 5);
        assert!(!viewport.line_down());
        assert!(viewport.line_up());
        assert_eq!(viewport.measure(9, 3), 4, "new rows must not move a reader");
        assert!(viewport.line_down());
        assert_eq!(viewport.top(), 5);
        assert!(viewport.line_down());
        assert_eq!(viewport.top(), 6);
        assert_eq!(viewport.measure(11, 3), 8, "follow again at the tail");

        assert!(viewport.jump_to_start());
        assert!(!viewport.line_up());
        assert!(viewport.line_down());
        assert_eq!(viewport.top(), 1);
    }

    #[test]
    fn event_status_is_unambiguous_on_narrow_terminals() {
        let rows = [
            (
                EventStatus::new("Outcome: succeeded", "Succeeded"),
                "Succeeded",
            ),
            (
                EventStatus::new("Recorded outcome: failed", "Failed"),
                "Failed",
            ),
            (
                EventStatus::new("Stream ended; outcome unknown", "Unknown"),
                "Unknown",
            ),
        ];
        for (status, compact) in rows {
            let mut terminal = Terminal::new(TestBackend::new(12, 6)).unwrap();
            terminal
                .draw(|frame| {
                    render_events(
                        frame,
                        "Events",
                        status,
                        "",
                        &mut ReplyViewport::default(),
                        false,
                    );
                })
                .unwrap();
            let row: String = (0..12)
                .map(|col| terminal.backend().buffer()[(col, 1)].symbol())
                .collect();
            assert_eq!(row.trim_end(), compact);
            assert_eq!(status.label(1), "");
        }
        assert_eq!(
            EventStatus::new("Outcome: succeeded", "Succeeded").label(32),
            "Outcome: succeeded"
        );
    }

    #[test]
    fn short_event_view_reserves_the_outcome_before_secondary_rows() {
        let cases: &[&[&str]] = &[
            &["Outcome: failed"],
            &["Outcome: failed", "Reply text"],
            &[
                "Outcome: failed",
                "Reply text",
                "Up/Down PgUp/Dn d:hide Esc/^C",
            ],
            &[
                "Live events",
                "Outcome: failed",
                "Reply text",
                "Up/Down PgUp/Dn d:hide Esc/^C",
            ],
        ];
        for (i, expected) in cases.iter().enumerate() {
            let height = i as u16 + 1;
            let mut terminal = Terminal::new(TestBackend::new(32, height)).unwrap();
            terminal
                .draw(|frame| {
                    render_events(
                        frame,
                        "Live events",
                        EventStatus::new("Outcome: failed", "Failed"),
                        "Reply text",
                        &mut ReplyViewport::default(),
                        false,
                    );
                })
                .unwrap();
            for (y, expected) in expected.iter().enumerate() {
                let row: String = (0..32)
                    .map(|x| terminal.backend().buffer()[(x, y as u16)].symbol())
                    .collect();
                assert_eq!(row.trim_end(), *expected, "height {height} row {y}");
            }
        }
    }

    #[test]
    fn resize_clamps_a_reading_row_without_resuming_follow() {
        let mut reply = ReplyViewport::default();
        assert_eq!(reply.measure(10, 3), 7);
        assert!(reply.page_up());
        assert_eq!(reply.top(), 4);
        assert_eq!(reply.measure(10, 9), 1);
        assert_eq!(reply.measure(15, 3), 4);
        assert_eq!(reply.measure(0, 0), 0);
        assert!(!reply.page_down());
        assert_eq!(reply.measure(15, 3), 4);
    }

    #[test]
    fn local_read_hints_match_the_displayed_task_state_and_width() {
        for (width, height, row, ready, running) in [
            (
                80,
                24,
                22,
                "Enter: read | Esc: exit | /help: menu | PgUp/PgDn: reply | Ctrl+Home/End",
                "Ctrl+C: cancel | Esc: exit | PgUp/PgDn: reply | Ctrl+Home/End",
            ),
            (
                32,
                9,
                8,
                "Enter: read | Esc: exit | /help",
                "Ctrl+C: cancel | Esc: exit",
            ),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for (state, expected) in [
                (ComposerStatus::Task(None), ready),
                (ComposerStatus::Starting, running),
                (ComposerStatus::LocalCancellationPending, running),
                (ComposerStatus::Task(Some(TaskState::Running)), running),
                (ComposerStatus::Task(Some(TaskState::Cancelled)), ready),
            ] {
                terminal
                    .draw(|frame| {
                        render_state(
                            frame,
                            "",
                            0,
                            Text::from("Local read"),
                            state,
                            ComposerMode::LocalRead,
                            &mut ReplyViewport::default(),
                        );
                    })
                    .unwrap();
                let width = usize::from(width);
                let line = terminal.backend().buffer().content()[row * width..(row + 1) * width]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert_eq!(line.trim(), expected);
                if matches!(state, ComposerStatus::LocalCancellationPending) {
                    let status_row = row - 2;
                    let status = terminal.backend().buffer().content()
                        [status_row * width..(status_row + 1) * width]
                        .iter()
                        .map(|cell| cell.symbol())
                        .collect::<String>();
                    assert_eq!(status.trim(), "cancelling");
                }
            }
        }
    }

    #[test]
    fn local_working_marker_changes_only_color_and_preserves_static_states() {
        for (width, height, row, inset) in [(80, 24, 20, 1), (32, 9, 6, 0), (7, 9, 6, 0)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for (status, label, marker) in [
                (ComposerStatus::Starting, "starting", None),
                (
                    ComposerStatus::LocalWorking { bright: true },
                    "running",
                    Some(Color::LightYellow),
                ),
                (
                    ComposerStatus::LocalWorking { bright: false },
                    "running",
                    Some(Color::Yellow),
                ),
                (
                    ComposerStatus::Task(Some(TaskState::Running)),
                    "running",
                    None,
                ),
                (
                    ComposerStatus::Task(Some(TaskState::Cancelled)),
                    "cancelled",
                    None,
                ),
            ] {
                terminal
                    .draw(|frame| {
                        render_state(
                            frame,
                            "",
                            0,
                            Text::from("Local read"),
                            status,
                            ComposerMode::LocalRead,
                            &mut ReplyViewport::default(),
                        );
                    })
                    .unwrap();
                let width = usize::from(width);
                let cells = &terminal.backend().buffer().content()[row * width..(row + 1) * width];
                let text: String = cells.iter().map(|cell| cell.symbol()).collect();
                // A tiny terminal can clip the text but never replaces it
                // with a decoration or moves the marker to another line.
                assert!(text.trim().starts_with(&label[..label.len().min(width)]));
                if let Some(color) = marker.filter(|_| width >= 9) {
                    assert_eq!(cells[inset + 8].symbol(), "●");
                    assert_eq!(cells[inset + 8].fg, color);
                } else {
                    assert!(!text.contains('●'));
                }
            }
        }
    }

    #[test]
    fn narrow_status_keeps_the_task_label_visible_as_space_shrinks() {
        let mut run = Run::start().unwrap();
        run.cancel().unwrap();
        for width in [64, 32, 20, 9] {
            let mut terminal = Terminal::new(TestBackend::new(width, 12)).unwrap();
            let snapshot = run.snapshot().unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        "",
                        0,
                        "",
                        "",
                        Some(snapshot),
                        &mut ReplyViewport::default(),
                    );
                })
                .unwrap();
            let width = usize::from(width);
            let row = terminal.backend().buffer().content()[9 * width..10 * width]
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert_eq!(row.trim(), "cancelled", "status row at width {width}");
        }
    }

    #[test]
    fn open_layout_keeps_preview_at_start_and_moves_status_to_the_composer() {
        let mut terminal = Terminal::new(TestBackend::new(32, 9)).unwrap();
        let run = Run::start().unwrap();
        let mut render_rows = |input, prompt, snapshot| {
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        input,
                        input.len(),
                        prompt,
                        "",
                        snapshot,
                        &mut ReplyViewport::default(),
                    );
                })
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(32)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let welcome = render_rows("", "", None);
        assert_eq!(welcome[0].trim(), "Krypper preview");
        assert!(welcome[1].contains("Scripted replies"));
        assert_eq!(welcome[7].trim(), "›");

        let working = render_rows("", "summarize", Some(run.snapshot().unwrap()));
        assert_eq!(working[0].trim(), "You: summarize");
        assert_eq!(working[6].trim(), "running");
        assert_eq!(working[7].trim(), "›");
        assert_eq!(working[8].trim(), "Ctrl+C: cancel | Esc: exit");
        assert!(working
            .iter()
            .all(|row| !row.contains('─') && !row.contains('│')));
        assert!(!working.iter().any(|row| row.contains("preview")));
    }

    #[test]
    fn full_unboxed_draft_distinguishes_caret_before_and_after_the_final_grapheme() {
        use ratatui::backend::Backend;

        for final_grapheme in ["Z", "界", "e\u{301}"] {
            let mut terminal = Terminal::new(TestBackend::new(32, 9)).unwrap();
            let mut draft = crate::editor::Editor::default();
            for ch in "a".repeat(29).chars().chain(final_grapheme.chars()) {
                assert!(draft.insert(ch));
            }
            let mut draw = |draft: &crate::editor::Editor| {
                terminal
                    .draw(|frame| {
                        render(
                            frame,
                            draft.text(),
                            draft.cursor(),
                            "",
                            "",
                            None,
                            &mut ReplyViewport::default(),
                        )
                    })
                    .unwrap();
                let pos = terminal.backend_mut().get_cursor_position().unwrap();
                let cell = terminal.backend().buffer().cell(pos).unwrap();
                (pos, cell.symbol().to_owned())
            };
            let (end, empty_cell) = draw(&draft);
            assert_eq!(empty_cell, " ", "caret after {final_grapheme:?}");
            assert!(draft.left());
            let (before, cell) = draw(&draft);
            assert_eq!(cell, final_grapheme);
            assert_eq!(end.y, before.y);
            assert!(
                before.x < end.x,
                "{final_grapheme:?}: {before:?} vs {end:?}"
            );
        }
    }

    #[test]
    fn short_preview_keeps_the_composer_and_caret_before_secondary_rows() {
        let run = Run::start().unwrap();
        let running = run.snapshot().unwrap();
        let cases: &[(&str, Option<FrontendTaskSnapshot>, &[&str], u16)] = &[
            ("draft", None, &["› draft"], 0),
            ("draft", None, &["Krypper preview", "› draft"], 1),
            ("first\ndraft", None, &["draft (2 lines)", "› draft"], 1),
            ("draft", Some(running), &["› draft"], 0),
            ("draft", Some(running), &["running", "› draft"], 1),
            (
                "draft",
                Some(running),
                &["You: sample", "running", "› draft"],
                2,
            ),
            (
                "draft",
                Some(running),
                &[
                    "You: sample",
                    "running",
                    "› draft",
                    "Ctrl+C: cancel | Esc: exit",
                ],
                2,
            ),
        ];
        for (input, snapshot, expected, caret_y) in cases {
            let mut terminal = Terminal::new(TestBackend::new(32, expected.len() as u16)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        input,
                        input.len(),
                        if snapshot.is_some() { "sample" } else { "" },
                        "",
                        *snapshot,
                        &mut ReplyViewport::start_at_top(),
                    )
                })
                .unwrap();
            for (y, expected) in expected.iter().enumerate() {
                let row: String = (0..32)
                    .map(|x| terminal.backend().buffer()[(x, y as u16)].symbol())
                    .collect();
                assert_eq!(row.trim_end(), *expected, "row {y} for {input:?}");
            }
            let caret = terminal.get_cursor_position().unwrap();
            assert_eq!((caret.x, caret.y), (7, *caret_y));
        }
    }

    #[test]
    fn key_hints_keep_complete_relevant_controls_on_small_terminals() {
        let mut run = Run::start().unwrap();
        let running = run.snapshot().unwrap();
        run.cancel().unwrap();
        let cancelled = run.snapshot().unwrap();
        let row = |width: u16, snapshot| {
            let mut terminal = Terminal::new(TestBackend::new(width, 9)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        "",
                        0,
                        "",
                        "",
                        snapshot,
                        &mut ReplyViewport::default(),
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let text: String = buffer.content()[8 * usize::from(width)..]
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            text.trim().to_owned()
        };
        assert_eq!(row(24, None), "Enter: run | Esc: exit");
        assert_eq!(row(32, None), "Enter: run | Esc: exit | /help");
        assert_eq!(row(32, Some(running)), "Ctrl+C: cancel | Esc: exit");
        assert_eq!(row(32, Some(cancelled)), "Enter: run | Esc: exit | /help");
        assert_eq!(row(8, Some(running)), "^C | Esc");
        assert_eq!(row(8, None), "Esc");
        assert_eq!(row(40, None), "Enter: run | Esc: exit | /help: menu");
        assert_eq!(row(40, Some(running)), "Ctrl+C: cancel | Esc: exit");
        assert!(row(78, None).contains("/help: menu"));
        let idle = row(100, None);
        assert!(idle.contains("Ctrl+O: newline") && idle.contains("PgUp/PgDn: reply"));
        assert!(idle.contains("/help: menu") && idle.contains("Ctrl+Home/End"));
        let active = row(100, Some(running));
        assert!(active.contains("PgUp/PgDn: reply") && !active.contains("Enter: run"));
    }

    #[test]
    fn rendered_status_and_partial_transcript_follow_the_adapter() {
        let mut terminal = Terminal::new(TestBackend::new(64, 12)).unwrap();
        let mut run = Run::start().unwrap();
        run.step().unwrap();
        run.cancel().unwrap();
        let snapshot = run.snapshot().unwrap();
        let transcript = run.text();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    "",
                    0,
                    "Unicode: สวัสดี",
                    &transcript,
                    Some(snapshot),
                    &mut ReplyViewport::default(),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("cancelled"));
        assert!(screen.contains("This scripted sample"));
        assert!(screen.contains("›"));
        assert!(!screen.contains("No model or tool was called."));
    }
}
