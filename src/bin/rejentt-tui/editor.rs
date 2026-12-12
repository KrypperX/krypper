//! Bounded local draft editing. It does not own task or session state.

use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::Span;

const INPUT_LIMIT: usize = 256;

#[derive(Default)]
pub(super) struct Editor {
    text: String,
    cursor: usize,
    preferred_col: Option<usize>,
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
        self.preferred_col = None;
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

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(super) fn paste(&mut self, pasted: &str) -> bool {
        let remaining = INPUT_LIMIT - self.text.len();
        let mut normalized = String::new();
        let mut chars = pasted.chars().peekable();
        while let Some(ch) = chars.next() {
            let ch = match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    '\n'
                }
                '\t' => ' ',
                '\n' => '\n',
                ch if ch.is_control() => return false,
                ch => ch,
            };
            if normalized.len() + ch.len_utf8() > remaining {
                return false;
            }
            normalized.push(ch);
        }
        if normalized.is_empty() {
            return false;
        }
        self.text.insert_str(self.cursor, &normalized);
        self.snap_forward(self.cursor + normalized.len());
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
        self.move_to(self.line_start(self.cursor))
    }

    pub(super) fn end(&mut self) -> bool {
        self.move_to(self.line_end(self.cursor))
    }

    pub(super) fn up(&mut self) -> bool {
        let start = self.line_start(self.cursor);
        let Some(previous_end) = start.checked_sub(1) else {
            return false;
        };
        self.move_vertical(start, self.line_start(previous_end), previous_end)
    }

    pub(super) fn down(&mut self) -> bool {
        let end = self.line_end(self.cursor);
        if end == self.text.len() {
            return false;
        }
        let next_start = end + 1;
        self.move_vertical(
            self.line_start(self.cursor),
            next_start,
            self.line_end(next_start),
        )
    }

    fn line_start(&self, offset: usize) -> usize {
        self.text[..offset].rfind('\n').map_or(0, |n| n + 1)
    }

    fn line_end(&self, offset: usize) -> usize {
        self.text[offset..]
            .find('\n')
            .map_or(self.text.len(), |n| offset + n)
    }

    fn move_vertical(
        &mut self,
        current_start: usize,
        target_start: usize,
        target_end: usize,
    ) -> bool {
        let goal = self
            .preferred_col
            .unwrap_or_else(|| line_cell_width(&self.text[current_start..self.cursor]));
        let mut col = 0;
        let mut offset = target_start;
        let line = &self.text[target_start..target_end];
        for cluster in Span::raw(line).styled_graphemes(Style::default()) {
            let next_col = col + usize::from(cluster.symbol.cell_width());
            if next_col > goal {
                break;
            }
            col = next_col;
            offset += cluster.symbol.len();
        }
        // Short lines clamp the caret but do not replace the user's column.
        self.preferred_col = Some(goal);
        self.cursor = offset;
        true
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
        self.preferred_col = None;
        let moved = self.cursor != offset;
        self.cursor = offset;
        moved
    }

    fn snap_forward(&mut self, offset: usize) {
        self.preferred_col = None;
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

fn line_cell_width(text: &str) -> usize {
    Span::raw(text)
        .styled_graphemes(Style::default())
        .map(|cluster| usize::from(cluster.symbol.cell_width()))
        .sum()
}

/// Keep the insertion point and, when it fits, its next grapheme visible.
pub(super) fn visible_line_for_caret(line: &str, cursor: usize, width: u16) -> (&str, u16) {
    // Reserve a real cell for the end caret rather than drawing it over text.
    // Give the grapheme under a mid-line caret space as well. This keeps the
    // same window when pressing Left from the end of an exactly full line.
    let caret_limit = width.saturating_sub(1);
    let next_width = Span::raw(&line[cursor..])
        .styled_graphemes(Style::default())
        .next()
        .map_or(0, |grapheme| grapheme.symbol.cell_width());
    let lookahead = if next_width <= caret_limit {
        next_width
    } else {
        0
    };
    visible_line(line, cursor, caret_limit - lookahead)
}

pub(super) fn visible_line(line: &str, cursor: usize, width: u16) -> (&str, u16) {
    let mut start = 0;
    let prefix = Span::raw(&line[..cursor]);
    // Match the renderer cell-by-cell, including halfwidth sound marks.
    let mut col = line_cell_width(&line[..cursor]);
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
    fn mixed_arabic_and_hebrew_marks_remain_whole_when_editing_logically() {
        let mut input = draft("LنُשָR");
        assert!(input.left());
        assert!(input.backspace());
        assert_eq!(input.text(), "LنُR");
        assert_eq!(input.cursor(), "Lنُ".len());
        assert!(input.backspace());
        assert_eq!(input.text(), "LR");
        assert_eq!(input.cursor(), 1);
    }

    #[test]
    fn paste_inserts_multiline_unicode_at_the_caret_without_submitting() {
        let mut editor = Editor::default();
        assert!(editor.paste("ab"));
        assert!(editor.left());
        assert!(editor.paste("ก้\r\n界\t!\r"));
        assert_eq!(editor.text(), "aก้\n界 !\nb");
        assert_eq!(&editor.text()[editor.cursor()..], "b");
        assert!(editor.paste("👩‍💻"));
        assert_eq!(&editor.text()[editor.cursor()..], "b");
    }

    #[test]
    fn paste_rejects_oversized_or_control_input_without_changing_the_draft() {
        let mut editor = Editor::default();
        assert!(editor.paste(&"a".repeat(INPUT_LIMIT - '界'.len_utf8())));
        assert!(editor.paste("界"));
        assert_eq!(editor.text().len(), INPUT_LIMIT);
        assert!(editor.left());
        let previous = editor.text().to_owned();
        let cursor = editor.cursor();
        assert!(!editor.paste("z"));
        assert_eq!(editor.text(), previous);
        assert_eq!(editor.cursor(), cursor);
        assert_eq!(editor.take(), previous);
        assert!(editor.paste("draft"));
        assert!(!editor.paste("word\u{7}"));
        assert!(!editor.paste(""));
        assert_eq!(editor.text(), "draft");
        assert_eq!(editor.cursor(), 5);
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
    fn vertical_motion_keeps_a_renderer_column_across_short_and_empty_lines() {
        let mut input = draft("abcdef\n\n界\nｶﾞxabc");
        assert!(input.home());
        assert!(input.right());
        let start_of_last = "abcdef\n\n界\n".len();
        assert_eq!(input.cursor(), start_of_last + "ｶﾞ".len());
        let goal = "ｶﾞ".cell_width();
        assert!(input.up());
        assert_eq!(input.cursor(), "abcdef\n\n界".len());
        assert!(input.up());
        assert_eq!(input.cursor(), "abcdef\n".len());
        assert!(input.up());
        assert_eq!(input.cursor(), usize::from(goal));
        assert!(!input.up());
        assert!(input.down());
        assert!(input.down());
        assert!(input.down());
        assert_eq!(input.cursor(), start_of_last + "ｶﾞ".len());
        assert!(!input.down());
    }

    #[test]
    fn horizontal_editing_resets_the_goal_and_vertical_never_splits_a_cluster() {
        let mut input = draft("界e\u{301}\nabcdef");
        assert!(input.home());
        assert!(input.right());
        assert!(input.up());
        assert_eq!(input.cursor(), 0);
        assert!(input.right());
        assert_eq!(input.cursor(), "界".len());
        assert!(input.down());
        assert_eq!(input.cursor(), "界e\u{301}\n".len() + 2);
        assert!(input.up());
        assert!(input.insert('X'));
        assert!(input.down());
        assert_eq!(input.cursor(), "界Xe\u{301}\n".len() + 3);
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
