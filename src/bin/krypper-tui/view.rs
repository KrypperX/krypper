use krypper::frontend::FrontendTaskSnapshot;
use krypper::task_lifecycle::TaskState;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::Frame;

pub(super) fn render(
    frame: &mut Frame<'_>,
    input: &str,
    prompt: &str,
    transcript: &str,
    snapshot: Option<FrontendTaskSnapshot>,
) {
    let [status, conversation, composer, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(3),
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
    let prompt_line = Line::from(if prompt.is_empty() {
        "Start a scripted chat from the composer.".to_owned()
    } else {
        format!("You: {prompt}")
    });
    let wrap = Wrap { trim: false };
    let prompt = Paragraph::new(prompt_line).wrap(wrap);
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

    let composer_block = Block::bordered().title(" Composer ");
    let input_area = composer_block.inner(composer);
    frame.render_widget(composer_block, composer);
    let input_line = Line::raw(input);
    let input_width = input_line.width();
    // Right alignment on overflow uses Ratatui's grapheme-aware left clipping.
    let input_line = if input_width > usize::from(input_area.width) {
        input_line.right_aligned()
    } else {
        input_line
    };
    frame.render_widget(input_line, input_area);
    // Keep a visible caret so shutdown never needs Ratatui's hidden-cursor
    // Drop path, which may try to log to blocking stderr after a write error.
    let caret = if input_area.is_empty() {
        (frame.area().x, frame.area().y)
    } else {
        // A full line parks the caret on the right border, past the last glyph.
        let offset = input_width.min(usize::from(input_area.width)) as u16;
        (input_area.x + offset, input_area.y)
    };
    frame.set_cursor_position(caret);
    frame.render_widget(
        Line::from(" Enter: run fixture | Ctrl+C: cancel | Esc: exit"),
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
            .draw(|frame| render(frame, input, prompt, transcript, None))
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
    fn rendered_status_and_partial_transcript_follow_the_adapter() {
        let mut terminal = Terminal::new(TestBackend::new(64, 12)).unwrap();
        let mut run = Run::start().unwrap();
        run.step().unwrap();
        run.cancel().unwrap();
        let snapshot = run.snapshot().unwrap();
        let transcript = run.text();
        terminal
            .draw(|frame| render(frame, "", "Unicode: สวัสดี", &transcript, Some(snapshot)))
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
