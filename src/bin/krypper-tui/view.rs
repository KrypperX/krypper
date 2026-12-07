use crate::editor::visible_line;
use krypper::frontend::FrontendTaskSnapshot;
use krypper::task_lifecycle::TaskState;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Text};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::Frame;

pub(super) fn render(
    frame: &mut Frame<'_>,
    input: &str,
    input_cursor: usize,
    prompt: &str,
    transcript: &str,
    snapshot: Option<FrontendTaskSnapshot>,
) {
    let line_count = input.split('\n').count();
    let extra_rows = (line_count - 1)
        .min(2)
        .min(usize::from(frame.area().height.saturating_sub(12))) as u16;
    let [status, conversation, composer, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(3 + extra_rows),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    let state = snapshot.map(|view| view.state);
    let label = state.map_or("idle", TaskState::as_str);
    let color = match state {
        Some(TaskState::Running) => Color::Yellow,
        Some(TaskState::Succeeded) => Color::Green,
        Some(TaskState::Cancelled | TaskState::Failed) => Color::Red,
        _ => Color::Cyan,
    };
    frame.render_widget(
        Line::styled(
            format!(" Krypper  |  offline fixture  |  {label}"),
            Style::default().fg(color),
        ),
        status,
    );
    let conversation_block = Block::bordered().title(" Conversation ");
    let body = conversation_block.inner(conversation);
    frame.render_widget(conversation_block, conversation);
    let prompt_text = Text::from(if prompt.is_empty() {
        "Start a scripted chat from the composer.".to_owned()
    } else {
        format!("You: {prompt}")
    });
    let wrap = Wrap { trim: false };
    let prompt = Paragraph::new(prompt_text).wrap(wrap);
    if transcript.is_empty() {
        frame.render_widget(prompt, body);
    } else if !body.is_empty() {
        // Measure the same word-wrapped paragraph we draw, then reserve response space.
        let prompt_rows = prompt
            .line_count(body.width)
            .min(usize::from(body.height / 2)) as u16;
        let [prompt_area, response_area] =
            Layout::vertical([Constraint::Length(prompt_rows), Constraint::Min(1)]).areas(body);
        frame.render_widget(prompt, prompt_area);
        frame.render_widget(
            Paragraph::new(format!("Krypper: {transcript}")).wrap(wrap),
            response_area,
        );
    }

    let composer_title = if line_count == 1 {
        " Composer ".to_owned()
    } else {
        format!(" Composer ({line_count} lines) ")
    };
    let composer_block = Block::bordered().title(composer_title);
    let input_area = composer_block.inner(composer);
    frame.render_widget(composer_block, composer);
    // Keep the active draft line and its grapheme-aligned caret in view.
    let mut caret = (frame.area().x, frame.area().y);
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
            let (content, col) = visible_line(line, position, area.width);
            frame.render_widget(Line::raw(content), area);
            // A cursor after the last visible cell sits on the right border.
            if selected {
                caret = (area.x + col, y);
            }
        }
    }
    // A visible caret also avoids Ratatui's hidden-cursor Drop path on output errors.
    frame.set_cursor_position(caret);
    frame.render_widget(
        Line::from(" Enter: run | Ctrl+O: newline | Ctrl+C: cancel | Esc: exit"),
        keys,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::Run;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn screen(width: u16, height: u16, input: &str, prompt: &str, transcript: &str) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, input, input.len(), prompt, transcript, None))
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
    fn compact_conversation_keeps_the_response_visible_after_a_long_prompt() {
        let prompt = "wide ".repeat(50);
        let screen = screen(64, 12, "", &prompt, "This offline example");
        assert!(screen.contains("You: wide"));
        assert!(screen.contains("Krypper: This offline example"));
    }

    #[test]
    fn prompt_height_counts_word_wrapped_rows_before_capping() {
        let first = "a".repeat(32);
        let second = "b".repeat(32);
        let third = "c".repeat(32);
        let prompt = format!("{first} {second} {third}");
        let rendered = screen(64, 16, "", &prompt, "This offline example");
        assert!(rendered.contains(&first));
        assert!(rendered.contains(&second));
        assert!(rendered.contains(&third));
        assert!(rendered.contains("Krypper: This offline example"));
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
        assert!(compact.contains("Composer (2 lines)"));
        let tall = screen(80, 18, "old draft\nlatest draft", "", "");
        assert!(tall.contains("old draft"));
        assert!(tall.contains("latest draft"));
    }

    #[test]
    fn a_moved_cursor_keeps_an_earlier_draft_line_visible_in_compact_layout() {
        let draft = "earlier draft\nlatest draft";
        let mut terminal = Terminal::new(TestBackend::new(64, 12)).unwrap();
        terminal
            .draw(|frame| render(frame, draft, 0, "", "", None))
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
            "This offline example",
        );
        assert!(rendered.contains("You: first line"));
        assert!(rendered.contains("second line"));
        assert!(rendered.contains("Krypper: This offline example"));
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
            .draw(|frame| render(frame, "", 0, "Unicode: สวัสดี", &transcript, Some(snapshot)))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let screen = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(screen.contains("offline fixture  |  cancelled"));
        assert!(screen.contains("This offline example"));
        assert!(screen.contains("Composer"));
        assert!(!screen.contains("No model or tool was called."));
    }
}
