use ratatui::text::Text;
use ratatui::widgets::{Paragraph, Wrap};

/// A local viewport over a bounded fixture reply, not a history store.
#[derive(Default)]
pub(crate) struct ReplyViewport {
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
    pub(crate) fn start_at_top() -> Self {
        Self {
            reading_row: Some(0),
            recorded_layout: Some(RecordedLayout::default()),
            ..Self::default()
        }
    }

    pub(super) fn measure(&mut self, wrapped_rows: usize, height: u16) -> u16 {
        self.height = height;
        // The fixture adapter caps text at 1024 bytes. Saturate defensively to
        // the offset range of Paragraph, and never subtract in the u16 domain.
        self.last_top =
            u16::try_from(wrapped_rows.saturating_sub(usize::from(height))).unwrap_or(u16::MAX);
        self.top()
    }

    pub(super) fn reflow_recorded(&mut self, text: &Text<'_>, width: u16, folded_diffs: bool) {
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

    pub(super) fn top(&self) -> u16 {
        self.reading_row
            .map_or(self.last_top, |row| row.min(self.last_top))
    }

    pub(super) fn has_newer_rows_below(&self) -> bool {
        self.top() < self.last_top
    }

    pub(crate) fn jump_to_start(&mut self) -> bool {
        self.reading_row.replace(0) != Some(0)
    }

    pub(crate) fn follow_tail(&mut self) -> bool {
        self.reading_row.take().is_some()
    }

    pub(crate) fn line_up(&mut self) -> bool {
        self.scroll_up(1)
    }

    pub(crate) fn line_down(&mut self) -> bool {
        self.scroll_down(1)
    }

    pub(crate) fn page_up(&mut self) -> bool {
        self.scroll_up(self.height)
    }

    pub(crate) fn page_down(&mut self) -> bool {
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
