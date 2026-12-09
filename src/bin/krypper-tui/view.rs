use crate::capture::EventStatus;
use crate::editor::{visible_line, visible_line_for_caret};
use krypper::frontend::FrontendTaskSnapshot;
use krypper::task_lifecycle::TaskState;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use std::collections::VecDeque;
use std::ops::Range;

/// A local viewport over a bounded fixture reply, not a history store.
#[derive(Default)]
pub(super) struct ReplyViewport {
    reading_row: Option<u16>,
    last_top: u16,
    height: u16,
}

impl ReplyViewport {
    pub(super) fn start_at_top() -> Self {
        Self {
            reading_row: Some(0),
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

fn status_text(state: Option<TaskState>, lines: usize, width: u16) -> String {
    let state = state.map_or("", TaskState::as_str);
    if lines > 1 {
        let draft = format!("draft ({lines} lines)");
        let detail = if state.is_empty() {
            draft
        } else {
            format!("{state} | {draft}")
        };
        if detail.len() <= usize::from(width) {
            return detail;
        }
    }
    state.to_owned()
}

fn key_hints(running: bool, width: u16) -> &'static str {
    // Keep each hint group whole. While running, expose cancellation and exit
    // before optional navigation; otherwise expose submission and exit.
    let choices: &[&str] = if running {
        &[
            "Ctrl+C: cancel | Esc: exit | PgUp/PgDn: reply | Ctrl+Home/End",
            "Ctrl+C: cancel | Esc: exit | PgUp/PgDn: reply",
            "Ctrl+C: cancel | Esc: exit",
            "^C | Esc",
        ]
    } else {
        &[
            "Enter: run | Ctrl+O: newline | Esc: exit | PgUp/PgDn: reply | Ctrl+Home/End",
            "Enter: run | Ctrl+O: newline | Esc: exit | PgUp/PgDn: reply",
            "Enter: run | Esc: exit",
            "Enter | Esc",
        ]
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

/// Style only complete, simple fences in recorded reply text. Keep the
/// original lines unless the viewer explicitly folds a diff body.
pub(super) fn recorded_reply_text<'a>(
    text: &'a str,
    normalized_tabs: &[usize],
    fold_diffs: bool,
) -> Text<'a> {
    let mut presented = Text::raw(text);
    let mut folded = fold_diffs.then(Vec::new);
    emphasize_fences(
        &mut presented.lines,
        text,
        0,
        normalized_tabs,
        folded.as_mut(),
    );
    collapse_diff_bodies(&mut presented, folded);
    presented
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
pub(super) fn live_reply_text<'a>(
    text: &'a str,
    replies: &[Range<usize>],
    normalized_tabs: &[usize],
    finished: bool,
    fold_diffs: bool,
) -> Text<'a> {
    let mut presented = Text::raw(text);
    let mut offset = 0;
    let mut first_line = 0;
    let mut folded = fold_diffs.then(Vec::new);
    for range in replies {
        first_line += text[offset..range.start]
            .bytes()
            .filter(|&ch| ch == b'\n')
            .count();
        let reply = &text[range.clone()];
        let newlines = reply.bytes().filter(|&ch| ch == b'\n').count();
        // Withhold the last unfinished line while its text item can still
        // grow. A typed label or new item closes the previous text range.
        let complete = if !finished && range.end == text.len() && !reply.ends_with('\n') {
            reply.rsplit_once('\n').map_or("", |(complete, _)| complete)
        } else {
            reply
        };
        let previous = folded.as_ref().map_or(0, Vec::len);
        emphasize_fences(
            &mut presented.lines[first_line..],
            complete,
            range.start,
            normalized_tabs,
            folded.as_mut(),
        );
        if let Some(ranges) = &mut folded {
            for range in &mut ranges[previous..] {
                range.start += first_line;
                range.end += first_line;
            }
        }
        first_line += newlines;
        offset = range.end;
    }
    collapse_diff_bodies(&mut presented, folded);
    presented
}

fn collapse_diff_bodies(text: &mut Text<'_>, folded: Option<Vec<Range<usize>>>) {
    if let Some(ranges) = folded {
        // Apply back to front so the original line indexes stay valid.
        for range in ranges.into_iter().rev() {
            text.lines.splice(range, [Line::raw("[Diff hidden]")]);
        }
    }
}

fn emphasize_fences(
    lines: &mut [Line<'_>],
    text: &str,
    mut offset: usize,
    normalized_tabs: &[usize],
    mut folded: Option<&mut Vec<Range<usize>>>,
) {
    let mut opening: Option<(usize, u8, usize, bool)> = None;
    for (index, segment) in text.split_inclusive('\n').enumerate() {
        let line_start = offset;
        offset += segment.len();
        let line = segment.lines().next().unwrap_or_default();
        let Some((indent, kind, width, suffix)) = fence_prefix(line) else {
            continue;
        };
        if indent != 0 {
            let first_tab = normalized_tabs.partition_point(|&tab| tab < line_start);
            if normalized_tabs
                .get(first_tab)
                .is_some_and(|&tab| tab < line_start + indent)
            {
                continue;
            }
        }
        let suffix = suffix.trim_matches([' ', '\t']);
        if let Some((start, open_kind, open_width, is_diff)) = opening {
            if kind == open_kind && width >= open_width && suffix.is_empty() {
                let style = Style::default().add_modifier(Modifier::BOLD);
                lines[start].style = style;
                lines[index].style = style;
                let body = &mut lines[start + 1..index];
                if is_diff {
                    if let Some(ranges) = &mut folded {
                        if !body.is_empty() {
                            ranges.push(start + 1..index);
                        }
                    } else {
                        emphasize_diff_hunks(body);
                    }
                } else {
                    for code in body {
                        code.style = Style::default().fg(Color::Cyan);
                    }
                }
                opening = None;
            }
        } else if suffix
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'+' | b'-'))
        {
            // The optional suffix is a simple language label, not markup.
            opening = Some((index, kind, width, suffix.eq_ignore_ascii_case("diff")));
        }
    }
}

/// Color only the existing line prefixes of explicitly labeled diff
/// examples. This does not read, validate or apply a workspace patch.
fn emphasize_diff_hunks(lines: &mut [Line<'_>]) {
    for line in &mut *lines {
        line.style = Style::default().fg(Color::Cyan);
    }
    let mut index = 0;
    while index < lines.len() {
        let Some((old, new)) = diff_hunk_counts(diff_line_text(&lines[index])) else {
            index += 1;
            continue;
        };
        let body = &mut lines[index + 1..];
        let Some(end) = complete_diff_hunk(body, old, new) else {
            index += 1;
            continue;
        };
        for line in &mut body[..end] {
            let color = match diff_line_text(line).as_bytes().first() {
                Some(b'+') => Color::Green,
                Some(b'-') => Color::Red,
                _ => continue,
            };
            line.style = Style::default().fg(color);
        }
        index += end + 1;
    }
}

fn diff_line_text<'a>(line: &'a Line<'_>) -> &'a str {
    // These lines came directly from Text::raw, one span per line.
    line.spans.first().map_or("", |span| span.content.as_ref())
}

fn looks_like_diff_file_headers(lines: &[Line<'_>]) -> bool {
    matches!(lines, [old, new, ..]
        if diff_line_text(old).starts_with("--- ") && diff_line_text(new).starts_with("+++ "))
}

fn complete_diff_hunk(lines: &[Line<'_>], mut old: usize, mut new: usize) -> Option<usize> {
    let mut end = 0;
    while let Some(line) = lines.get(end) {
        let text = diff_line_text(line);
        if end > 0 && text == "\\ No newline at end of file" {
            end += 1;
            continue;
        }
        // A pair of plausible file headers is an ambiguous boundary, not
        // evidence of a change, even if a malformed hunk still expects rows.
        if looks_like_diff_file_headers(&lines[end..]) {
            break;
        }
        match text.as_bytes().first() {
            Some(b'+') if new > 0 => new -= 1,
            Some(b'-') if old > 0 => old -= 1,
            Some(b' ') if old > 0 && new > 0 => {
                old -= 1;
                new -= 1;
            }
            Some(b'+' | b'-' | b' ') => return None,
            _ => break,
        }
        end += 1;
    }
    (old == 0 && new == 0).then_some(end)
}

fn diff_hunk_counts(text: &str) -> Option<(usize, usize)> {
    let (ranges, _) = text.strip_prefix("@@ ")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(' ')?;
    let count = |range: &str| -> Option<usize> {
        let (start, count) = range.split_once(',').unwrap_or((range, "1"));
        if start.is_empty()
            || !start.bytes().all(|b| b.is_ascii_digit())
            || !count.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let start = start.parse::<usize>().ok()?;
        let count = count.parse::<usize>().ok()?;
        // Zero denotes an empty range, never the start of populated lines.
        (start != 0 || count == 0).then_some(count)
    };
    Some((
        count(old.strip_prefix('-')?)?,
        count(new.strip_prefix('+')?)?,
    ))
}

fn fence_prefix(line: &str) -> Option<(usize, u8, usize, &str)> {
    let indent = line
        .bytes()
        .take(4)
        .take_while(|&byte| byte == b' ')
        .count();
    if indent == 4 {
        return None;
    }
    let line = &line[indent..];
    let kind = *line.as_bytes().first()?;
    if !matches!(kind, b'`' | b'~') {
        return None;
    }
    let width = line.bytes().take_while(|&byte| byte == kind).count();
    // The counted prefix is ASCII, so width is a valid character boundary.
    (width >= 3).then(|| (indent, kind, width, &line[width..]))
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
    frame.render_widget(Line::raw(outcome.label(status.width)), status);
    if !body.is_empty() {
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
            ]);
        }
        let mut conversation = Text::default();
        if self.omitted {
            conversation
                .lines
                .push(Line::raw("[Earlier preview turns omitted]"));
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
    let area = content_area(frame.area());
    let line_count = input.split('\n').count();
    let extra_rows = (line_count - 1)
        .min(2)
        .min(usize::from(area.height.saturating_sub(12))) as u16;
    let state = snapshot.map(|view| view.state);
    let height = area.height;
    // Keep the composer and caret usable on a one-row terminal. Allocate the
    // real task state (or draft line count) next, then the transcript and hints.
    let input_height = u16::from(height > 0) + extra_rows;
    let status_height = u16::from(height >= 2 && (state.is_some() || line_count > 1));
    let keys_height = u16::from(height >= input_height + status_height + 2);
    let [body, status, input_area, keys] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(status_height),
        Constraint::Length(input_height),
        Constraint::Length(keys_height),
    ])
    .areas(area);
    let color = match state {
        Some(TaskState::Running) => Color::Yellow,
        Some(TaskState::Succeeded) => Color::Green,
        Some(TaskState::Cancelled | TaskState::Failed) => Color::Red,
        _ => Color::Cyan,
    };
    frame.render_widget(
        Line::styled(
            status_text(state, line_count, status.width),
            Style::default().fg(color),
        ),
        status,
    );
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
    frame.render_widget(
        Line::from(key_hints(state == Some(TaskState::Running), keys.width)),
        keys,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::Run;
    use ratatui::backend::TestBackend;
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
                "[Earlier preview turns omitted]",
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
    fn recorded_fences_preserve_text_and_style_only_complete_pairs() {
        let text = "Before\n```rust\n  สวัสดี\n```\nAfter\n    ```\n``````\n```unclosed\nplain";
        let raw = Text::raw(text);
        let styled = recorded_reply_text(text, &[], false);
        assert_eq!(
            styled
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            raw.lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        );
        assert!(styled.lines[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(styled.lines[2].style.fg, Some(Color::Cyan));
        assert!(styled.lines[3].style.add_modifier.contains(Modifier::BOLD));
        for index in [0, 4, 5, 6, 7, 8] {
            assert_eq!(styled.lines[index].style, Style::default(), "line {index}");
        }
        for width in [7, 12, 32, 80] {
            let wrap = Wrap { trim: false };
            assert_eq!(
                Paragraph::new(styled.clone()).wrap(wrap).line_count(width),
                Paragraph::new(raw.clone()).wrap(wrap).line_count(width),
            );
        }
    }

    #[test]
    fn recorded_fences_close_only_with_compatible_delimiters() {
        let text = "~~~~text\n  ```\n~~~\n~~~~bad\ninside\n~~~~~\nnormal\n````rs\n```\n~~~~~\n````\n~~unclosed";
        let styled = recorded_reply_text(text, &[], false);
        assert_eq!(
            styled
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            text.lines().collect::<Vec<_>>(),
        );
        for row in [0, 5, 7, 10] {
            assert!(styled.lines[row]
                .style
                .add_modifier
                .contains(Modifier::BOLD));
        }
        for row in [1, 2, 3, 4, 8, 9] {
            assert_eq!(styled.lines[row].style.fg, Some(Color::Cyan));
        }
        for row in [6, 11] {
            assert_eq!(styled.lines[row].style, Style::default());
        }
        let unclosed = recorded_reply_text("~~~~txt\ntext\n~~~\n`````\n~~~~label", &[], false);
        assert!(unclosed
            .lines
            .iter()
            .all(|line| line.style == Style::default()));
    }

    #[test]
    fn moderately_indented_fences_keep_indent_in_recorded_and_live_replies() {
        let text = "intro\n   ~~~~text\n      สวัสดี\n    ~~~~\n \t~~~~\n ~~~~~";
        let recorded = recorded_reply_text(text, &[], false);
        let raw = Text::raw(text);
        let range = 0..text.len();
        let live_pending = live_reply_text(text, std::slice::from_ref(&range), &[], false, false);
        let live_finished = live_reply_text(text, std::slice::from_ref(&range), &[], true, false);
        assert_eq!(live_pending, raw);
        assert_eq!(live_finished, recorded);
        assert_eq!(recorded.lines[0], raw.lines[0]);
        for (i, line) in recorded.lines.iter().enumerate() {
            assert_eq!(line.to_string(), raw.lines[i].to_string());
        }
        for row in [1, 5] {
            assert!(recorded.lines[row]
                .style
                .add_modifier
                .contains(Modifier::BOLD));
        }
        for row in [2, 3, 4] {
            assert_eq!(recorded.lines[row].style.fg, Some(Color::Cyan));
        }

        for text in [
            "    ~~~\ncode\n ~~~",
            "  ~~~\ncode\n    ~~~",
            "\t~~~\ncode\n ~~~",
        ] {
            assert_eq!(recorded_reply_text(text, &[], false), Text::raw(text));
        }
    }

    #[test]
    fn fold_only_completed_reply_diff_bodies_and_leave_other_lines_visible() {
        let text = "[File read]\n~~~diff\n@@ -1 +1 @@\n-old\n+new\n~~~\nafter\n~~~text\nordinary\n~~~\n~~~diff\nunfinished";
        let expected = "[File read]\n~~~diff\n[Diff hidden]\n~~~\nafter\n~~~text\nordinary\n~~~\n~~~diff\nunfinished";
        let first = text.find("~~~").unwrap();
        let second = text.find("~~~text").unwrap();
        let ranges = [first..second, second..text.len()];
        for folded in [
            recorded_reply_text(text, &[], true),
            live_reply_text(text, &ranges, &[], false, true),
        ] {
            assert_eq!(folded.lines.len(), expected.lines().count());
            for (line, expected) in folded.lines.iter().zip(expected.lines()) {
                assert_eq!(line.to_string(), expected);
            }
        }
        let expanded = live_reply_text(text, &ranges, &[], false, false);
        assert_eq!(expanded.lines[3].to_string(), "-old");
        assert_eq!(expanded.lines[4].to_string(), "+new");
        let unconfirmed = "~~~diff\n@@ -1 +1 @@\n-old\n+new\n~~~";
        let full = 0..unconfirmed.len();
        assert_eq!(
            live_reply_text(unconfirmed, std::slice::from_ref(&full), &[], false, true),
            Text::raw(unconfirmed)
        );
    }

    #[test]
    fn completed_diff_fences_color_hunks_without_rewriting_reply_text() {
        let text = "~~~diff\n--- a/notes\n+++ b/notes\n@@ -1,2 +1,2 @@\n-古い\n+ใหม่\n line\n--- a/two\n+++ b/two\n@@ -2 +2 @@\n---removed text\n+++added text\n~~~";
        let raw = Text::raw(text);
        let recorded = recorded_reply_text(text, &[], false);
        let range = 0..text.len();
        let live = |done| live_reply_text(text, std::slice::from_ref(&range), &[], done, false);
        assert_eq!(live(false), raw);
        assert_eq!(live(true), recorded);
        for (i, row) in recorded.lines.iter().enumerate() {
            assert_eq!(row.to_string(), raw.lines[i].to_string());
        }
        for (i, color) in [
            (1, Color::Cyan),
            (2, Color::Cyan),
            (4, Color::Red),
            (5, Color::Green),
            (6, Color::Cyan),
            (7, Color::Cyan),
            (8, Color::Cyan),
            (10, Color::Red),
            (11, Color::Green),
        ] {
            assert_eq!(recorded.lines[i].style.fg, Some(color), "row {i}");
        }
        let ordinary = recorded_reply_text("~~~text\n@@ -1 +1 @@\n-old\n+new\n~~~", &[], false);
        assert_eq!(ordinary.lines[2].style.fg, Some(Color::Cyan));
        assert_eq!(ordinary.lines[3].style.fg, Some(Color::Cyan));
    }

    #[test]
    fn diff_hunk_counts_prevent_coloring_headers_and_malformed_ranges() {
        let text = "~~~diff\n@@ -0,0 +1,2 @@\n+added\n\\ No newline at end of file\n+also added\n--- a/next\n+++ b/next\n@@ -1 +2, @@\n+not a hunk\n@@ -1 +0,0 @@ fn\n-removed\nneutral footer\n~~~";
        let styled = recorded_reply_text(text, &[], false);
        for row in [2, 4] {
            assert_eq!(styled.lines[row].style.fg, Some(Color::Green));
        }
        assert_eq!(styled.lines[10].style.fg, Some(Color::Red));
        for row in [3, 5, 6, 7, 8, 11] {
            assert_eq!(styled.lines[row].style.fg, Some(Color::Cyan));
        }
    }

    #[test]
    fn truncated_diff_hunks_stay_neutral_and_later_complete_hunks_recover() {
        let truncated = "~~~diff\n@@ -1,2 +1,2 @@\n-old\n+new\n~~~";
        let recorded = recorded_reply_text(truncated, &[], false);
        let range = 0..truncated.len();
        assert_eq!(
            live_reply_text(truncated, std::slice::from_ref(&range), &[], true, false),
            recorded
        );
        assert!(recorded.lines[2..4]
            .iter()
            .all(|line| line.style.fg == Some(Color::Cyan)));

        let next_file = "~~~diff\n@@ -1,2 +1,2 @@\n-old\n+new\n--- a/next\n+++ b/next\n@@ -1 +1 @@\n-other\n+replacement\n~~~";
        let styled = recorded_reply_text(next_file, &[], false);
        assert!(styled.lines[2..6]
            .iter()
            .all(|line| line.style.fg == Some(Color::Cyan)));
        assert_eq!(styled.lines[7].style.fg, Some(Color::Red));
        assert_eq!(styled.lines[8].style.fg, Some(Color::Green));

        let extra = recorded_reply_text(
            "~~~diff\n@@ -1 +1 @@\n-old\n+new\n+unexpected\n~~~",
            &[],
            false,
        );
        assert!(extra.lines[2..5]
            .iter()
            .all(|line| line.style.fg == Some(Color::Cyan)));
    }

    #[test]
    fn populated_diff_ranges_cannot_start_at_zero() {
        for header in ["@@ -0 +1 @@", "@@ -1 +0 @@", "@@ -0,1 +1,1 @@"] {
            assert_eq!(diff_hunk_counts(header), None);
            let input = format!("~~~diff\n{header}\n-old\n+new\n~~~");
            let styled = recorded_reply_text(&input, &[], false);
            assert_eq!(styled.lines[2].style.fg, Some(Color::Cyan));
            assert_eq!(styled.lines[3].style.fg, Some(Color::Cyan));
        }
        assert_eq!(diff_hunk_counts("@@ -0,0 +1 @@"), Some((0, 1)));
        assert_eq!(diff_hunk_counts("@@ -1 +0,0 @@"), Some((1, 0)));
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
    fn captured_tabs_never_become_fence_indentation_in_either_viewer() {
        use crate::capture::EventCapture;
        use krypper::streaming::{StreamEnvelope, StreamEvent};

        for (input, split, has_fence) in [
            ("前書き\n \t~~~\ncode\n ~~~", "前書き\n \t".len(), false),
            (
                "前書き\n   ~~~\ncode\n \t~~~",
                "前書き\n   ~~~\ncode\n ".len(),
                false,
            ),
            (
                "前書き\n   ~~~\nco\tde\n ~~~\t",
                "前書き\n   ~~~\nco\t".len(),
                true,
            ),
        ] {
            for live in [false, true] {
                let mut capture = if live {
                    EventCapture::live()
                } else {
                    EventCapture::default()
                };
                capture
                    .apply(StreamEnvelope {
                        version: 1,
                        sequence: 1,
                        event: StreamEvent::TextDelta {
                            item_id: "previous".into(),
                            text: "ก่อนหน้า\t".into(),
                        },
                    })
                    .unwrap();
                for (index, chunk) in [0..split, split..input.len()].into_iter().enumerate() {
                    capture
                        .apply(StreamEnvelope {
                            version: 1,
                            sequence: (index + 2) as u64,
                            event: StreamEvent::TextDelta {
                                item_id: "reply".into(),
                                text: input[chunk].into(),
                            },
                        })
                        .unwrap();
                }
                let displayed = format!("ก่อนหน้า \n{}", input.replace('\t', " "));
                assert_eq!(capture.text(), displayed);
                let styled = if live {
                    live_reply_text(
                        capture.text(),
                        capture.reply_ranges(),
                        capture.normalized_tab_offsets(),
                        true,
                        false,
                    )
                } else {
                    recorded_reply_text(capture.text(), capture.normalized_tab_offsets(), false)
                };
                assert_eq!(styled.lines[3].style.fg, has_fence.then_some(Color::Cyan));
                assert_eq!(styled.lines.len(), displayed.lines().count());
                for (line, expected) in styled.lines.iter().zip(displayed.lines()) {
                    assert_eq!(line.to_string(), expected);
                }
            }
        }
    }

    #[test]
    fn live_fence_styles_stay_within_one_typed_reply_and_wait_for_the_last_line() {
        use crate::capture::EventCapture;
        use krypper::streaming::{StreamEnvelope, StreamEvent};
        use krypper::task_lifecycle::TaskActivityKind;
        let task = uuid::Uuid::nil().to_string();
        let mut capture = EventCapture::live();
        let reply = |item_id: &str, text: &str| StreamEvent::TextDelta {
            item_id: item_id.into(),
            text: text.into(),
        };
        let events = [
            reply("a", "~~~txt\nกา\n~~"),
            reply("a", "~\n"),
            reply("b", "```txt\ninterrupted"),
            StreamEvent::TaskActivityRecorded {
                task_id: task.clone(),
                turn_id: task,
                activity_position: 1,
                kind: TaskActivityKind::FileRead,
                tool_call_id: None,
            },
            reply("c", "```\n"),
            reply("d", "```txt\nfinal\n```"),
        ];
        for (index, event) in events.into_iter().enumerate() {
            capture
                .apply(StreamEnvelope {
                    version: 1,
                    sequence: index as u64 + 1,
                    event,
                })
                .unwrap();
        }
        let text = capture.text();
        assert_eq!(capture.reply_ranges().len(), 4);
        assert_eq!(
            &text[capture.reply_ranges()[0].clone()],
            "~~~txt\nกา\n~~~\n"
        );
        let styled = live_reply_text(
            text,
            capture.reply_ranges(),
            capture.normalized_tab_offsets(),
            false,
            false,
        );
        assert_eq!(
            styled
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            text.lines().collect::<Vec<_>>(),
        );
        assert_eq!(styled.lines[1].style.fg, Some(Color::Cyan));
        for line in styled.lines.iter().skip(3) {
            assert_eq!(line.style, Style::default(), "{line:?}");
        }
        let finalized = live_reply_text(
            text,
            capture.reply_ranges(),
            capture.normalized_tab_offsets(),
            true,
            false,
        );
        let final_line = finalized
            .lines
            .iter()
            .find(|line| line.to_string() == "final")
            .unwrap();
        assert_eq!(final_line.style.fg, Some(Color::Cyan));
        let activity = finalized
            .lines
            .iter()
            .find(|line| line.to_string() == "[File read]")
            .unwrap();
        assert_eq!(activity.style, Style::default());
        assert!(capture.live_reply_finished(true));
        assert!(!capture.live_reply_finished(false));
        capture
            .apply(StreamEnvelope {
                version: 1,
                sequence: 7,
                event: reply("d", "\n"),
            })
            .unwrap();
        let styled = live_reply_text(
            capture.text(),
            capture.reply_ranges(),
            capture.normalized_tab_offsets(),
            false,
            false,
        );
        let final_line = styled
            .lines
            .iter()
            .find(|line| line.to_string() == "final")
            .unwrap();
        assert_eq!(final_line.style.fg, Some(Color::Cyan));
    }

    #[test]
    fn live_fence_final_line_settles_when_an_outcome_arrives() {
        use crate::capture::EventCapture;
        use krypper::streaming::{StreamEnvelope, StreamEvent, TaskInvocationOutcome};
        let mut capture = EventCapture::live();
        capture
            .apply(StreamEnvelope {
                version: 1,
                sequence: 1,
                event: StreamEvent::TextDelta {
                    item_id: "reply".into(),
                    text: "```txt\ncode\n```".into(),
                },
            })
            .unwrap();
        let render = |capture: &EventCapture| {
            live_reply_text(
                capture.text(),
                capture.reply_ranges(),
                capture.normalized_tab_offsets(),
                capture.live_reply_finished(false),
                false,
            )
            .lines[1]
                .style
                .fg
        };
        assert_eq!(render(&capture), None);
        let task = uuid::Uuid::nil().to_string();
        capture
            .apply(StreamEnvelope {
                version: 1,
                sequence: 2,
                event: StreamEvent::TaskOutcome {
                    task_id: task.clone(),
                    turn_id: task,
                    outcome: TaskInvocationOutcome::Failed,
                },
            })
            .unwrap();
        assert_eq!(render(&capture), Some(Color::Cyan));
        assert_eq!(capture.live_status(false).label(32), "Outcome: failed");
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
        assert_eq!(row(32, None), "Enter: run | Esc: exit");
        assert_eq!(row(32, Some(running)), "Ctrl+C: cancel | Esc: exit");
        assert_eq!(row(32, Some(cancelled)), "Enter: run | Esc: exit");
        assert_eq!(row(8, Some(running)), "^C | Esc");
        assert_eq!(row(8, None), "Esc");
        assert!(row(78, None).contains("Ctrl+Home/End"));
        let idle = row(100, None);
        assert!(idle.contains("Ctrl+O: newline") && idle.contains("PgUp/PgDn: reply"));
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
