//! Bounded local draft editing. It does not own task or session state.

use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::Span;

const INPUT_LIMIT: usize = 256;

#[derive(Default)]
pub(super) struct Editor {
    text: String,
    cursor: usize,
}

impl Editor {
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn cursor(&self) -> usize {
        self.cursor
    }

    pub(super) fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub(super) fn insert(&mut self, ch: char) -> bool {
        if self.text.len() + ch.len_utf8() > INPUT_LIMIT {
            return false;
        }
        self.text.insert(self.cursor, ch);
        self.snap_forward(self.cursor + ch.len_utf8());
        true
    }

    pub(super) fn left(&mut self) -> bool {
        let Some(target) = self.previous_boundary() else {
            return false;
        };
        self.move_to(target)
    }

    pub(super) fn right(&mut self) -> bool {
        let Some(target) = self.next_boundary() else {
            return false;
        };
        self.move_to(target)
    }

    pub(super) fn home(&mut self) -> bool {
        let offset = self.text[..self.cursor].rfind('\n').map_or(0, |n| n + 1);
        self.move_to(offset)
    }

    pub(super) fn end(&mut self) -> bool {
        let offset = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |n| self.cursor + n);
        self.move_to(offset)
    }

    pub(super) fn backspace(&mut self) -> bool {
        let Some(target) = self.previous_boundary() else {
            return false;
        };
        self.text.replace_range(target..self.cursor, "");
        self.snap_forward(target);
        true
    }

    pub(super) fn delete(&mut self) -> bool {
        let Some(target) = self.next_boundary() else {
            return false;
        };
        self.text.replace_range(self.cursor..target, "");
        self.snap_forward(self.cursor);
        true
    }

    fn previous_boundary(&self) -> Option<usize> {
        boundaries(&self.text)
            .into_iter()
            .take_while(|&offset| offset < self.cursor)
            .last()
    }

    fn next_boundary(&self) -> Option<usize> {
        boundaries(&self.text)
            .into_iter()
            .find(|&offset| offset > self.cursor)
    }

    fn move_to(&mut self, offset: usize) -> bool {
        let moved = self.cursor != offset;
        self.cursor = offset;
        moved
    }

    fn snap_forward(&mut self, offset: usize) {
        // A combining input or deleting a separator can join two graphemes.
        self.cursor = boundaries(&self.text)
            .into_iter()
            .find(|&boundary| boundary >= offset)
            .unwrap_or(self.text.len());
    }
}

fn boundaries(text: &str) -> Vec<usize> {
    // Use the same Unicode cluster segmentation as the TUI renderer. Ratatui
    // skips line breaks, so account for each logical separator independently.
    let mut result = vec![0];
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        for cluster in Span::raw(content).styled_graphemes(Style::default()) {
            offset += cluster.symbol.len();
            result.push(offset);
        }
        if line.ends_with('\n') {
            offset += 1;
            result.push(offset);
        }
    }
    result
}

pub(super) fn visible_line(line: &str, cursor: usize, width: u16) -> (&str, u16) {
    let mut start = 0;
    let prefix = Span::raw(&line[..cursor]);
    // Match the renderer cell-by-cell, including halfwidth sound marks.
    let mut col: usize = prefix
        .styled_graphemes(Style::default())
        .map(|cluster| usize::from(cluster.symbol.cell_width()))
        .sum();
    let width = usize::from(width);
    for cluster in prefix.styled_graphemes(Style::default()) {
        if col <= width {
            break;
        }
        start += cluster.symbol.len();
        col = col.saturating_sub(usize::from(cluster.symbol.cell_width()));
    }
    (&line[start..], col.min(width) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(text: &str) -> Editor {
        let mut input = Editor::default();
        for ch in text.chars() {
            assert!(input.insert(ch));
        }
        input
    }

    #[test]
    fn edit_in_the_middle_and_cross_line_boundaries() {
        let mut input = draft("one\ntwo");
        assert!(input.home());
        assert_eq!(input.cursor(), 4);
        assert!(input.left());
        assert_eq!(input.cursor(), 3);
        assert!(input.insert('!'));
        assert!(input.right());
        assert!(input.delete());
        assert_eq!(input.text(), "one!\nwo");
        assert!(input.end());
        assert_eq!(input.take(), "one!\nwo");
        assert_eq!(input.cursor(), 0);
    }

    #[test]
    fn movement_and_removal_do_not_split_complex_graphemes() {
        let mut input = draft("e\u{301}👩‍💻界");
        assert!(input.left());
        assert_eq!(input.cursor(), "e\u{301}👩‍💻".len());
        assert!(input.backspace());
        assert_eq!(input.text(), "e\u{301}界");
        assert!(input.left());
        assert_eq!(input.cursor(), 0);
        assert!(input.delete());
        assert_eq!(input.text(), "界");
    }

    #[test]
    fn newline_and_insertions_share_the_original_byte_limit() {
        let mut input = draft(&"界".repeat(85));
        assert!(!input.insert('界'));
        assert!(input.insert('\n'));
        assert_eq!(input.text().len(), INPUT_LIMIT);
        assert!(!input.insert('\n'));
        assert!(input.backspace());
        assert!(input.insert('x'));
    }

    #[test]
    fn caret_matches_renderer_width_for_halfwidth_katakana_cluster() {
        let mut input = draft("ｶﾞx");
        assert!(input.left());
        assert_eq!(input.cursor(), "ｶﾞ".len());
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::text::Line;
        use ratatui::widgets::Widget;
        let area = Rect::new(0, 0, 12, 1);
        let mut buf = Buffer::empty(area);
        Line::raw(input.text()).render(area, &mut buf);
        let x_col = buf
            .content()
            .iter()
            .position(|cell| cell.symbol() == "x")
            .unwrap() as u16;
        assert_eq!(x_col, "ｶﾞ".cell_width());
        assert_eq!(
            visible_line(input.text(), input.cursor(), 12),
            ("ｶﾞx", x_col)
        );
        assert_eq!(
            visible_line(input.text(), input.cursor(), x_col - 1),
            ("x", 0)
        );
    }

    #[test]
    fn viewport_follows_the_cursor_without_cutting_a_cluster() {
        let text = "start界e\u{301}END";
        assert_eq!(visible_line(text, 0, 8), (text, 0));
        let (slice, col) = visible_line(text, text.len(), 6);
        assert_eq!(slice, "界e\u{301}END");
        assert_eq!(col, 6);
    }
}
