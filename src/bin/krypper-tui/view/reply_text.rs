//! Presentation of headings, fenced code, and diff examples for read-only viewers.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Text};
use std::ops::Range;

/// Style simple headings and complete fences in recorded reply text. Keep
/// the original lines unless the viewer explicitly folds a diff body.
pub(crate) fn recorded_reply_text<'a>(
    text: &'a str,
    normalized_tabs: &[usize],
    fold_diffs: bool,
) -> Text<'a> {
    let mut presented = Text::raw(text);
    let mut folded = fold_diffs.then(Vec::new);
    emphasize_reply_lines(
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
pub(crate) fn live_reply_text<'a>(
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
        emphasize_reply_lines(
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

#[derive(Clone, Copy)]
enum FencePresentation {
    Code,
    Diff,
    Literal,
}

fn emphasize_reply_lines(
    lines: &mut [Line<'_>],
    text: &str,
    mut offset: usize,
    normalized_tabs: &[usize],
    mut folded: Option<&mut Vec<Range<usize>>>,
) {
    let mut opening: Option<(usize, u8, usize, FencePresentation)> = None;
    for (index, segment) in text.split_inclusive('\n').enumerate() {
        let line_start = offset;
        offset += segment.len();
        let line = segment.lines().next().unwrap_or_default();
        let Some((indent, kind, width, suffix)) = fence_prefix(line) else {
            if opening.is_none() && simple_heading(line) {
                lines[index].style = Style::default().add_modifier(Modifier::BOLD);
            }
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
        if let Some((start, open_kind, open_width, presentation)) = opening {
            if kind != open_kind || width < open_width || !suffix.is_empty() {
                continue;
            }
            opening = None;
            // One boundary tracker handles literal and styled blocks. A
            // closing or interior fence cannot open a second block.
            if matches!(presentation, FencePresentation::Literal) {
                continue;
            }
            let style = Style::default().add_modifier(Modifier::BOLD);
            lines[start].style = style;
            lines[index].style = style;
            let body = &mut lines[start + 1..index];
            if matches!(presentation, FencePresentation::Diff) {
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
        } else if kind == b'~' || !suffix.contains('`') {
            let presentation = if suffix.eq_ignore_ascii_case("diff") {
                FencePresentation::Diff
            } else if suffix
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'+' | b'-'))
            {
                FencePresentation::Code
            } else {
                FencePresentation::Literal
            };
            opening = Some((index, kind, width, presentation));
        }
    }
}

/// The deliberately small subset uses a left-aligned opening marker and
/// a space. The source markers, whitespace, and heading text are not edited.
fn simple_heading(line: &str) -> bool {
    let width = line.bytes().take_while(|byte| *byte == b'#').count();
    (1..=6).contains(&width)
        && line[width..]
            .strip_prefix(' ')
            .is_some_and(|title| !title.trim().is_empty())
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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::widgets::{Paragraph, Wrap};

    #[test]
    fn recorded_headings_keep_markers_and_never_style_fenced_source_as_a_heading() {
        let input = "# Overview\n## ข้อความ\n#tag\n ## Indented\n####### Long\n# \n```rust\n# source\n```\n~~~text other-info\n# literal\n~~~\n###### Done";
        let styled = recorded_reply_text(input, &[], false);
        for (i, source) in input.lines().enumerate() {
            assert_eq!(diff_line_text(&styled.lines[i]), source);
        }
        for index in [0, 1, 12] {
            assert!(styled.lines[index]
                .style
                .add_modifier
                .contains(Modifier::BOLD));
        }
        for index in [2, 3, 4, 5, 7, 10] {
            assert!(!styled.lines[index]
                .style
                .add_modifier
                .contains(Modifier::BOLD));
        }
        assert_eq!(styled.lines[7].style.fg, Some(Color::Cyan));
        assert_eq!(styled.lines[10].style, Style::default());
    }

    #[test]
    fn rich_literal_fence_does_not_steal_a_later_heading_or_code_block() {
        for body in ["# literal", "```rust\n# literal\n```"] {
            let input = format!("~~~text other-info\n{body}\n~~~\n# Overview\n~~~rust\ncode\n~~~");
            let range = 0..input.len();
            let overview = input.lines().position(|line| line == "# Overview").unwrap();
            let literal = input.lines().position(|line| line == "# literal").unwrap();
            for styled in [
                recorded_reply_text(&input, &[], false),
                live_reply_text(&input, std::slice::from_ref(&range), &[], true, false),
            ] {
                assert_eq!(styled.lines[literal].style, Style::default());
                assert!(
                    styled.lines[overview]
                        .style
                        .add_modifier
                        .contains(Modifier::BOLD),
                    "heading after literal fence must stay bold"
                );
                assert_eq!(styled.lines[overview].style.fg, None);
                assert_eq!(styled.lines[overview + 2].style.fg, Some(Color::Cyan));
            }
        }
    }

    #[test]
    fn live_waits_for_a_complete_heading_line_and_never_styles_activity() {
        let input = "## First\n[File read]\n# Last";
        let replies = [0..8, 21..input.len()];
        let open = live_reply_text(input, &replies, &[], false, false);
        let closed = live_reply_text(input, &replies, &[], true, false);
        assert!(open.lines[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(open.lines[1].style, Style::default());
        assert_eq!(open.lines[2].style, Style::default());
        assert!(closed.lines[2].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(diff_line_text(&closed.lines[2]), "# Last");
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
}
