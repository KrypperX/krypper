//! Modal, local-only commands for the interactive terminal.

use crate::editor::{visible_line_for_caret, Editor};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

pub(super) const HELP_COMMAND: &str = "/help";

pub(super) fn help_discovery(draft: &str) -> bool {
    !draft.is_empty() && HELP_COMMAND.starts_with(draft)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Command {
    FirstReply,
    LatestReply,
    PageUp,
    PageDown,
}

impl Command {
    const ALL: [Self; 4] = [
        Self::FirstReply,
        Self::LatestReply,
        Self::PageUp,
        Self::PageDown,
    ];

    fn entry(self) -> (&'static str, &'static str) {
        match self {
            Self::FirstReply => ("First reply", "Ctrl+Home"),
            Self::LatestReply => ("Latest reply", "Ctrl+End"),
            Self::PageUp => ("Page up", "PgUp"),
            Self::PageDown => ("Page down", "PgDn"),
        }
    }

    fn match_rank(self, query: &str) -> Option<u8> {
        let (name, shortcut) = self.entry();
        let name = name.to_ascii_lowercase();
        let alias = match self {
            Self::FirstReply => Some("oldest reply"),
            Self::LatestReply => Some("newest reply"),
            Self::PageUp | Self::PageDown => None,
        };
        if name.starts_with(query) {
            Some(0)
        } else if alias.is_some_and(|alias| alias.starts_with(query)) {
            Some(1)
        } else if name.contains(query)
            || alias.is_some_and(|alias| alias.contains(query))
            || shortcut.to_ascii_lowercase().contains(query)
        {
            Some(2)
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(super) struct Palette {
    search: Editor,
    selected: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Effect {
    Stay,
    Close,
    Select(Command),
}

impl Palette {
    pub(super) fn entries_fit(width: u16, height: u16) -> bool {
        // The menu must have room for the query and at least one complete
        // command label. Do not activate a clipped or invisible selection.
        width >= 16 && height >= 2
    }

    fn matches(&self) -> Vec<Command> {
        let query = self.search.text().trim().to_ascii_lowercase();
        let mut ranked = Command::ALL.map(|command| (command.match_rank(&query), command));
        ranked.sort_by_key(|&(rank, _)| rank.unwrap_or(u8::MAX));
        ranked
            .into_iter()
            .filter_map(|(rank, command)| rank.map(|_| command))
            .collect()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn paste(&mut self, text: &str) {
        if !text.chars().any(char::is_control) && self.search.paste(text) {
            self.selected = 0;
        }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Effect {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return Effect::Stay;
        }
        if key.modifiers == KeyModifiers::CONTROL
            && matches!(key.code, KeyCode::Char('c' | 'C' | 'p' | 'P'))
            && key.kind == KeyEventKind::Press
        {
            return Effect::Close;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Effect::Stay;
        }
        let changed = match key.code {
            KeyCode::Esc if key.kind == KeyEventKind::Press => return Effect::Close,
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                return self
                    .matches()
                    .get(self.selected)
                    .copied()
                    .map_or(Effect::Stay, Effect::Select)
            }
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
                false
            }
            KeyCode::Down => {
                let last = self.matches().len().saturating_sub(1);
                self.selected = (self.selected + 1).min(last);
                false
            }
            KeyCode::Left => {
                self.search.left();
                false
            }
            KeyCode::Right => {
                self.search.right();
                false
            }
            KeyCode::Home => {
                self.search.home();
                false
            }
            KeyCode::End => {
                self.search.end();
                false
            }
            KeyCode::Backspace => self.search.backspace(),
            KeyCode::Delete => self.search.delete(),
            KeyCode::Char(ch) if !ch.is_control() => self.search.insert(ch),
            _ => false,
        };
        if changed {
            self.selected = 0;
        }
        Effect::Stay
    }

    pub(super) fn render(&self, frame: &mut Frame<'_>) {
        let frame_area = frame.area();
        let width = frame_area.width.min(44);
        let height = frame_area.height.min(6);
        if width == 0 || height == 0 {
            return;
        }
        let area = Rect::new(
            frame_area.x + (frame_area.width - width) / 2,
            frame_area.y + (frame_area.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, area);
        if !Self::entries_fit(width, height) {
            frame.render_widget(Paragraph::new("Esc: close"), area);
            frame.set_cursor_position((area.x, area.y));
            return;
        }
        let inner = if width >= 8 && height >= 4 {
            let block = Block::default().title(" Commands ").borders(Borders::ALL);
            let inner = block.inner(area);
            frame.render_widget(block, area);
            inner
        } else {
            area
        };
        let prefix = if inner.width >= 4 { "> " } else { "" };
        let search_width = inner.width - prefix.len() as u16;
        let (query, col) =
            visible_line_for_caret(self.search.text(), self.search.cursor(), search_width);
        frame.render_widget(
            Paragraph::new(format!("{prefix}{query}")),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        let found = self.matches();
        let available = usize::from(inner.height.saturating_sub(1));
        if available > 0 && found.is_empty() {
            let label = "No matching commands";
            let label = if usize::from(inner.width) >= label.len() {
                label
            } else {
                "No matches"
            };
            frame.render_widget(
                Paragraph::new(label),
                Rect::new(inner.x, inner.y + 1, inner.width, 1),
            );
        }
        let first = self.selected.saturating_sub(available.saturating_sub(1));
        for (i, command) in found.iter().enumerate().skip(first).take(available) {
            let (name, shortcut) = command.entry();
            let marker = if i == self.selected { "> " } else { "  " };
            let remaining = usize::from(inner.width).saturating_sub(marker.len() + name.len());
            let row = if remaining > shortcut.len() {
                format!("{marker}{name}{shortcut:>remaining$}")
            } else {
                format!("{marker}{name}")
            };
            let style = if i == self.selected {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            frame.render_widget(
                Paragraph::new(row).style(style),
                Rect::new(inner.x, inner.y + 1 + (i - first) as u16, inner.width, 1),
            );
        }
        frame.set_cursor_position((
            inner.x + (prefix.len() as u16 + col).min(inner.width - 1),
            inner.y,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn slash_discovery_only_matches_an_exact_prefix_of_the_implemented_command() {
        for draft in ["/", "/h", "/hel", HELP_COMMAND] {
            assert!(help_discovery(draft));
        }
        for draft in [
            "",
            " /",
            "/home",
            "/help note",
            "a/help",
            "./help",
            "/Help",
            "/h\n",
        ] {
            assert!(!help_discovery(draft), "{draft:?}");
        }
    }

    #[test]
    fn menu_selection_needs_a_visible_command_row_and_label() {
        assert!(!Palette::entries_fit(80, 1));
        assert!(!Palette::entries_fit(15, 5));
        assert!(Palette::entries_fit(16, 2));
    }

    #[test]
    fn empty_results_status_fits_at_the_visible_palette_minimum() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut palette = Palette::default();
        palette.key(key(KeyCode::Char('z')));
        assert_eq!(palette.key(key(KeyCode::Enter)), Effect::Stay);

        for (width, height, row, label) in [
            (16, 2, 1, "No matches"),
            (16, 4, 2, "No matches"),
            (22, 4, 2, "No matching commands"),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| palette.render(frame)).unwrap();
            let row = (0..width)
                .map(|column| terminal.backend().buffer()[(column, row)].symbol())
                .collect::<String>();
            assert!(row.contains(label), "{row:?} does not contain {label:?}");
        }
    }

    #[test]
    fn navigation_aliases_filter_to_existing_actions_without_adding_commands() {
        for (query, expected) in [
            (" OLD ", Command::FirstReply),
            ("nEw", Command::LatestReply),
            ("Ctrl+Home", Command::FirstReply),
            ("CTRL+END", Command::LatestReply),
        ] {
            let mut palette = Palette::default();
            for ch in query.chars() {
                palette.key(key(KeyCode::Char(ch)));
            }
            assert_eq!(palette.matches(), vec![expected], "{query}");
            assert_eq!(palette.key(key(KeyCode::Enter)), Effect::Select(expected));
        }
    }

    #[test]
    fn page_commands_can_be_selected_by_name_or_actual_key_hint() {
        for (query, command) in [
            ("page u", Command::PageUp),
            ("page d", Command::PageDown),
            ("pgup", Command::PageUp),
            ("pgdn", Command::PageDown),
        ] {
            let mut palette = Palette::default();
            for ch in query.chars() {
                palette.key(key(KeyCode::Char(ch)));
            }
            assert_eq!(palette.matches(), vec![command]);
            assert_eq!(palette.key(key(KeyCode::Enter)), Effect::Select(command));
        }
    }

    #[test]
    fn matching_and_activation_only_select_real_viewport_actions() {
        let mut palette = Palette::default();
        assert_eq!(palette.key(key(KeyCode::Down)), Effect::Stay);
        assert_eq!(
            palette.key(key(KeyCode::Enter)),
            Effect::Select(Command::LatestReply)
        );
        assert_eq!(palette.key(key(KeyCode::Char('f'))), Effect::Stay);
        assert_eq!(
            palette.key(key(KeyCode::Enter)),
            Effect::Select(Command::FirstReply)
        );
        palette.key(key(KeyCode::Char('ไ')));
        assert_eq!(palette.key(key(KeyCode::Enter)), Effect::Stay);
        palette.key(key(KeyCode::Backspace));
        assert_eq!(
            palette.key(key(KeyCode::Enter)),
            Effect::Select(Command::FirstReply)
        );
        assert_eq!(palette.key(key(KeyCode::Esc)), Effect::Close);
    }
}
