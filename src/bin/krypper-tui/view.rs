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
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(if prompt.is_empty() {
                "Start a scripted chat from the composer.".into()
            } else {
                format!("You: {prompt}")
            }),
            Line::from(if transcript.is_empty() {
                String::new()
            } else {
                format!("Krypper: {transcript}")
            }),
        ])
        .block(Block::bordered().title(" Conversation "))
        .wrap(Wrap { trim: false }),
        conversation,
    );
    frame.render_widget(
        Paragraph::new(input)
            .block(Block::bordered().title(" Composer "))
            .wrap(Wrap { trim: false }),
        composer,
    );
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
