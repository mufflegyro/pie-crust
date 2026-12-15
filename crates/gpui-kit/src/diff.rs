//! The review pane's diff view: a pure parser over `git diff` text and the
//! rendering the pane draws.
//!
//! `parse_unified` is a pure function — file header lines are discarded,
//! hunks keep their `@@` heading, and every line is classified. The view
//! renders it the way the reference does: Menlo, wrapped at the pane
//! width, four-space tab expansion, leading whitespace preserved, old and
//! new line numbers in a muted gutter, and the added and deleted runs
//! tinted as contiguous blocks. No `+`/`-` glyphs: the tint carries the
//! meaning. No syntax colouring — `add-syntax-highlighting` owns that.

use gpui::{Div, Hsla, IntoElement, ScrollHandle, Styled, div, prelude::*, px};

use crate::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Add,
    Delete,
    /// `\ No newline at end of file` — git's own note, drawn muted.
    Meta,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
    /// The old gutter's number: blank on additions, as `git diff` lays them out.
    pub old: Option<u32>,
    pub new: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    /// The `@@ -a,b +c,d @@` header with its section heading.
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diff {
    pub hunks: Vec<Hunk>,
}

/// The added and removed line counts, for the header totals.
pub fn counts(diff: &Diff) -> (u64, u64) {
    let mut added = 0;
    let mut removed = 0;
    for hunk in &diff.hunks {
        for line in &hunk.lines {
            match line.kind {
                DiffLineKind::Add => added += 1,
                DiffLineKind::Delete => removed += 1,
                _ => {}
            }
        }
    }
    (added, removed)
}

/// Parse `git diff` text: hunk headers with their counters, lines
/// classified, `\ No newline` kept as meta, CRLF stripped. Everything
/// before the first `@@` and between hunks (the file headers) is
/// discarded; a hunk closes at the next `diff --git`.
pub fn parse_unified(text: &str) -> Diff {
    let mut diff = Diff::default();
    let mut hunk: Option<Hunk> = None;
    let mut old_no: u32 = 0;
    let mut new_no: u32 = 0;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(header) = line.strip_prefix("@@") {
            if let Some(opened) = hunk.take() {
                diff.hunks.push(opened);
            }
            // `@@ -a,b +c,d @@ heading` — the raw header line rides along.
            let (ranges, _heading) = header.split_once("@@").unwrap_or((header, ""));
            let mut ranges = ranges.split(' ').filter(|part| !part.is_empty());
            if let Some(old) = ranges.next() {
                old_no = parse_side(old).0.saturating_sub(1);
            }
            if let Some(new) = ranges.next() {
                new_no = parse_side(new).0.saturating_sub(1);
            }
            hunk = Some(Hunk {
                header: line.to_string(),
                lines: Vec::new(),
            });
            continue;
        }
        let Some(open) = hunk.as_mut() else {
            // File headers (`diff --git`, `index`, `---`, `+++`, mode lines)
            // are discarded: the pane reads the hunks, not the plumbing.
            continue;
        };
        if line.starts_with("diff --git") {
            diff.hunks.push(hunk.take().unwrap());
            continue;
        }
        let (kind, text) = match line.bytes().next() {
            Some(b'+') => (DiffLineKind::Add, &line[1..]),
            Some(b'-') => (DiffLineKind::Delete, &line[1..]),
            Some(b'\\') => (DiffLineKind::Meta, line),
            Some(b' ') => (DiffLineKind::Context, &line[1..]),
            // git's lines all carry a prefix; an empty string is the split
            // artifact of the final newline, never a content line.
            None => continue,
            _ => {
                diff.hunks.push(hunk.take().unwrap());
                continue;
            }
        };
        let (old, new) = match kind {
            DiffLineKind::Add => {
                new_no += 1;
                (None, Some(new_no))
            }
            DiffLineKind::Delete => {
                old_no += 1;
                (Some(old_no), None)
            }
            // `\ No newline at end of file` annotates the line above it; it
            // is not a line in either file, so neither counter advances
            // and it draws with blank gutters. Counting it here shifted
            // every following number (and showed numbers on the note).
            DiffLineKind::Meta => (None, None),
            DiffLineKind::Context => {
                old_no += 1;
                new_no += 1;
                (Some(old_no), Some(new_no))
            }
        };
        open.lines.push(DiffLine {
            kind,
            text: text.to_string(),
            old,
            new,
        });
    }
    if let Some(open) = hunk {
        diff.hunks.push(open);
    }
    diff
}

/// A plain file as a [`Diff`] of context lines only: one hunk, no header,
/// line numbers in the old gutter (the only gutter [`view_text`] draws).
/// The review pane's file preview renders through this so a file with no
/// diff still gets the diff view's wrapping, gutters and scroll.
pub fn plain_diff(text: &str) -> Diff {
    let lines: Vec<DiffLine> = text
        .lines()
        .enumerate()
        .map(|(index, line)| DiffLine {
            kind: DiffLineKind::Context,
            text: line.to_string(),
            old: Some((index + 1) as u32),
            new: None,
        })
        .collect();
    Diff {
        hunks: vec![Hunk {
            header: String::new(),
            lines,
        }],
    }
}

/// `-12,4` → (12, 4); a bare `-12` means one line.
fn parse_side(side: &str) -> (u32, u32) {
    let side = side.trim_start_matches(['-', '+']);
    match side.split_once(',') {
        Some((start, count)) => (start.parse().unwrap_or(0), count.parse().unwrap_or(1)),
        None => (side.parse().unwrap_or(0), 1),
    }
}

/// The diff, rendered: one scroll column of hunk headers and lines. The
/// gutter carries both old and new numbers; the tint carries add and
/// delete. Wrapped lines keep their tint and their gutter.
pub fn view(diff: &Diff, theme: &Theme, scroll: &ScrollHandle) -> impl IntoElement {
    let mut column = div().flex().flex_col().w_full();
    for hunk in &diff.hunks {
        column = column.child(
            div()
                .px(px(10.))
                .py(px(3.))
                .text_size(px(11.))
                .text_color(theme.diff_hunk)
                .child(hunk.header.clone()),
        );
        for line in &hunk.lines {
            column = column.child(diff_line(theme, line));
        }
    }
    div()
        .id("review-diff-scroll")
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .font_family("Menlo")
        .child(column)
}

/// A plain file, rendered: the diff view's column with one gutter column
/// (a file has no second side to number). No hunk header — the lines are
/// the whole file. Division of labour with the caller: [`plain_diff`] is
/// built once at load, off the UI thread, so a repaint never re-parses
/// the text (the same reason Markdown blocks are parsed at load). Tab
/// expansion and wrapping match [`view`]; the scroll element carries the
/// preview's own id so it can never collide with the diff's.
pub fn view_text(diff: &Diff, theme: &Theme, scroll: &ScrollHandle) -> impl IntoElement {
    let mut column = div().flex().flex_col().w_full();
    for hunk in &diff.hunks {
        for line in &hunk.lines {
            column = column.child(text_line(theme, line));
        }
    }
    div()
        .id("review-file-scroll")
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .font_family("Menlo")
        .child(column)
}

/// One preview line: the diff line layout minus the second gutter.
fn text_line(theme: &Theme, line: &DiffLine) -> Div {
    div()
        .flex()
        .flex_row()
        .w_full()
        .bg(theme.background)
        .child(gutter(theme, line.old))
        .child(text_cell(&line.text, theme.text))
}

fn diff_line(theme: &Theme, line: &DiffLine) -> Div {
    let (bg, text_color) = match line.kind {
        DiffLineKind::Add => (theme.diff_add_bg, theme.text),
        DiffLineKind::Delete => (theme.diff_del_bg, theme.text),
        DiffLineKind::Meta => (theme.background, theme.text_placeholder),
        DiffLineKind::Context => (theme.background, theme.text),
    };
    div()
        .flex()
        .flex_row()
        .w_full()
        .bg(bg)
        .child(gutter(theme, line.old))
        .child(gutter(theme, line.new))
        .child(text_cell(&line.text, text_color))
}

/// The source text a line cell draws: four-space tab expansion; leading
/// whitespace rides through as-is (cosmic-text keeps the spaces), so the
/// wrap happens at the pane's width and the line keeps its tint and its
/// gutter. A blank line keeps a space so it still has a row height.
fn line_text(raw: &str) -> String {
    let expanded = raw.replace('\t', "    ");
    if expanded.is_empty() {
        " ".to_string()
    } else {
        expanded
    }
}

/// One line's text cell, beside whatever gutters the caller drew — the one
/// piece [`text_line`] and [`diff_line`] share, so wrapping and leading
/// cannot drift apart between the diff view and the file preview.
fn text_cell(raw: &str, color: Hsla) -> Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .px(px(10.))
        .py(px(1.))
        .text_size(px(11.5))
        .line_height(px(16.))
        .text_color(color)
        .child(line_text(raw))
}

/// One gutter number column: right-aligned, muted, blank when the side
/// has no line here. Wide and nowrap: a three-digit number must never
/// wrap mid-digit.
fn gutter(theme: &Theme, number: Option<u32>) -> Div {
    div()
        .w(px(48.))
        .flex_shrink_0()
        .px(px(6.))
        .py(px(1.))
        .whitespace_nowrap()
        .font_family("Menlo")
        .text_size(px(10.5))
        .line_height(px(16.))
        .text_color(theme.text_placeholder)
        .text_align(gpui::TextAlign::Right)
        .child(number.map(|number| number.to_string()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "diff --git a/f.txt b/f.txt\nindex 1234567..89abcde 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,4 +1,5 @@ fn main()\n ctx line\n-removed line\n+added line\n+another\n ctx end\n\\ No newline at end of file\n";

    #[test]
    fn hunks_carry_their_heading_and_classified_lines() {
        let diff = parse_unified(SAMPLE);
        assert_eq!(diff.hunks.len(), 1);
        let hunk = &diff.hunks[0];
        assert!(
            hunk.header.contains("fn main()"),
            "the section heading rides along"
        );
        let kinds: Vec<DiffLineKind> = hunk.lines.iter().map(|line| line.kind).collect();
        assert_eq!(
            kinds,
            vec![
                DiffLineKind::Context,
                DiffLineKind::Delete,
                DiffLineKind::Add,
                DiffLineKind::Add,
                DiffLineKind::Context,
                DiffLineKind::Meta,
            ]
        );
        assert_eq!(counts(&diff), (2, 1));
    }

    #[test]
    fn gutters_number_both_sides_and_blank_the_missing_one() {
        let diff = parse_unified(SAMPLE);
        let lines = &diff.hunks[0].lines;
        // Context: both numbers. Delete: old only. Add: new only.
        assert_eq!((lines[0].old, lines[0].new), (Some(1), Some(1)));
        assert_eq!((lines[1].old, lines[1].new), (Some(2), None));
        assert_eq!((lines[2].old, lines[2].new), (None, Some(2)));
        assert_eq!((lines[3].old, lines[3].new), (None, Some(3)));
        assert_eq!((lines[4].old, lines[4].new), (Some(3), Some(4)));
    }

    #[test]
    fn a_no_newline_note_advances_no_gutter() {
        // git emits the note mid-hunk whenever a last line without a
        // trailing newline is replaced: the note annotates the line
        // above, is not a line in either file, and draws blank. Counting
        // it shifted every number after it.
        let text = "@@ -7,4 +7,5 @@\n l7\n l8\n l9\n-l10\n\\ No newline at end of file\n+l10\n+FINAL\n\\ No newline at end of file\n";
        let diff = parse_unified(text);
        let lines = &diff.hunks[0].lines;
        assert_eq!((lines[3].old, lines[3].new), (Some(10), None));
        assert_eq!(
            (lines[4].old, lines[4].new),
            (None, None),
            "the note itself carries no numbers"
        );
        assert_eq!((lines[5].old, lines[5].new), (None, Some(10)));
        assert_eq!((lines[6].old, lines[6].new), (None, Some(11)));
        assert_eq!((lines[7].old, lines[7].new), (None, None));
    }

    #[test]
    fn crlf_and_an_empty_diff_parse_cleanly() {
        let diff = parse_unified("@@ -1 +1 @@\r\n-a\r\n+b\r\n");
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(diff.hunks[0].lines[0].text, "a");
        assert_eq!(diff.hunks[0].lines[1].text, "b");
        assert_eq!(parse_unified("").hunks.len(), 0);
        assert_eq!(
            parse_unified("diff --git a/x b/x\nindex 1..2 100644\n")
                .hunks
                .len(),
            0
        );
    }

    #[test]
    fn a_line_expands_tabs_and_keeps_blank_lines_visible() {
        assert_eq!(line_text("\tx\ty"), "    x    y");
        assert_eq!(line_text(""), " ", "a blank line still gets a row");
        assert_eq!(
            line_text("  indented"),
            "  indented",
            "leading spaces ride through as-is"
        );
    }

    #[test]
    fn a_plain_file_numbers_every_line_once_and_counts_no_changes() {
        let diff = plain_diff("one\ntwo\n\nfour");
        assert_eq!(diff.hunks.len(), 1);
        let numbers: Vec<Option<u32>> = diff.hunks[0].lines.iter().map(|line| line.old).collect();
        assert_eq!(
            numbers,
            [Some(1), Some(2), Some(3), Some(4)],
            "one gutter, numbered from 1, blank line included"
        );
        assert!(diff.hunks[0].lines.iter().all(|line| line.new.is_none()));
        assert_eq!(counts(&diff), (0, 0));
        assert_eq!(plain_diff("").hunks[0].lines.len(), 0);
        assert_eq!(
            plain_diff("a\n").hunks[0].lines.len(),
            1,
            "a trailing newline terminates the last line, no phantom line"
        );
    }

    #[test]
    fn several_hunks_and_a_bare_count_line_parse() {
        let diff = parse_unified("@@ -10 +10 @@\n-a\n@@ -20,2 +20,2 @@\n x\n-b\n+c\n");
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(diff.hunks[1].lines.len(), 3);
        assert_eq!(counts(&diff), (1, 2));
    }
}
