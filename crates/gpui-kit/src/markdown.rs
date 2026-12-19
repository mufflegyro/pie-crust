//! The Markdown subset the transcript draws.
//!
//! Paragraphs, headings, bold, italic, inline code, fenced code, lists and
//! blockquotes; tables stay plain text, and images become `[image]`. Links
//! keep their destination and draw clickable. Bare filesystem paths in plain
//! prose are collected while parsing and appended as a trailing [`Block::Files`]
//! — the pi-harness convention: mentioned files box up at the end of the
//! message instead of decorating the prose. Parsing runs when a message
//! completes and, while it streams, on the host's flush cadence (throttled for
//! long replies) — never per frame.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::syntax::CodeHighlight;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    /// Where this span leads: a markdown link's destination, or a filesystem
    /// path recognized in plain prose. `None` draws unlinked text.
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListItem {
    /// Nesting level, zero for the outermost list.
    pub level: usize,
    /// The bullet or number drawn before the text.
    pub marker: String,
    pub spans: Vec<Span>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Paragraph(Vec<Span>),
    /// A heading: `level` is the source `#` count (1–6), kept so the view
    /// can size H1 above H3 instead of setting every heading alike.
    Heading {
        level: u8,
        spans: Vec<Span>,
    },
    /// A fenced or indented code block. `lang` is the lowercased first word
    /// of the fence info string, empty for indented blocks and bare fences.
    /// `closed` is false for a fence still streaming without its closing line,
    /// so the view keeps it plain until the fence completes. `highlight`
    /// caches the resolved syntax runs with the block (see `crate::syntax`).
    Code {
        lang: String,
        text: String,
        closed: bool,
        highlight: CodeHighlight,
    },
    List(Vec<ListItem>),
    Quote(Vec<Vec<Span>>),
    Table {
        headers: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
    },
    Rule,
    /// Filesystem paths mentioned in the prose, in order of first mention,
    /// deduped — the boxed chips the view draws at the end of the message.
    Files(Vec<String>),
}

pub fn parse(source: &str) -> Vec<Block> {
    let mut builder = Builder::default();
    for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
        builder.event(event, source, range);
    }
    builder.finish()
}

/// Whether a fenced code block's raw source (opening fence through the end
/// of its item) actually carried a closing fence line. During streaming an
/// unterminated fence is still a code block to pulldown-cmark, but the view
/// must leave it plain until the closing fence arrives.
fn fence_is_closed(raw: &str) -> bool {
    let mut lines = raw.lines();
    let Some(open) = lines.next() else {
        return false;
    };
    let open = open.trim_start();
    let Some(fence) = open.chars().next().filter(|c| matches!(c, '`' | '~')) else {
        return false;
    };
    let open_len = open.chars().take_while(|&c| c == fence).count();
    if open_len < 3 {
        return false;
    }
    // A closing fence is a separate line. `lines()` drops a trailing
    // newline, so a block with only the opening line has no last line.
    let Some(close) = lines.next_back() else {
        return false;
    };
    let close = close.trim_start();
    let close_len = close.chars().take_while(|&c| c == fence).count();
    close_len >= open_len && close[close_len..].trim().is_empty()
}

#[derive(Default)]
struct Builder {
    blocks: Vec<Block>,
    /// Inline content of the current top-level paragraph or heading.
    spans: Vec<Span>,
    /// Filesystem paths seen in prose, in document order (with repeats).
    mentioned: Vec<String>,
    /// The destination of the link currently open, if any. Link text is kept
    /// as written; only prose-path detection is skipped inside a link.
    in_link: Option<String>,
    bold: usize,
    italic: usize,
    in_image: bool,
    code_block: Option<String>,
    code_lang: String,
    code_fenced: bool,
    lists: Vec<ListState>,
    /// Items of the list currently being built, in document order.
    items: Vec<ListItem>,
    /// Indices into `items` for the items still open (nested lists).
    open_items: Vec<usize>,
    quote: Option<Vec<Vec<Span>>>,
    table: Option<TableState>,
}

#[derive(Default)]
struct TableState {
    headers: Vec<Vec<Span>>,
    rows: Vec<Vec<Vec<Span>>>,
    row: Vec<Vec<Span>>,
    cell: Option<Vec<Span>>,
}

struct ListState {
    ordered: bool,
    next: u64,
}

/// Splits prose into whitespace-topped pieces, so a path (which holds no
/// whitespace) is never cut through the middle.
fn prose_pieces(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find(char::is_whitespace) {
        let (piece, remainder) = rest.split_at(index);
        if !piece.is_empty() {
            pieces.push(piece);
        }
        // Whitespace itself stays in the text stream to keep spacing honest.
        let skipped = remainder.trim_start();
        let spaces = remainder.len() - skipped.len();
        pieces.push(&remainder[..spaces]);
        rest = &remainder[spaces..];
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces
}

/// Whether a path's last segment names a file rather than a folder: a
/// stem and an extension with a letter in it, so `app.rs` qualifies but
/// `target/debug`, `src` and a version-like `1.2` do not. Shared by the
/// absolute and relative branches — directories printed in absolute
/// form (`/Users/x/project/src`) boxed as chips for just as long as
/// relative ones would have without this gate (user report, 2026-12-14).
fn last_segment_is_a_file(path: &str) -> bool {
    let Some(last) = path.rsplit('/').next() else {
        return false;
    };
    let Some((stem, extension)) = last.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && !extension.is_empty()
        && extension.chars().all(|c| c.is_ascii_alphanumeric())
        && extension.chars().any(|c| c.is_ascii_alphabetic())
}

/// A piece of prose names a filesystem path when it holds no whitespace and
/// is either absolute, or relative with a directory and a filename carrying
/// an extension (`src/app.rs`, `dist/app-0.1.0.dmg`): the forms a reply
/// actually mentions. Either way the last segment must name a file
/// ([`last_segment_is_a_file`]) — a directory printed in a turn never
/// boxes, absolute or relative. The extension and separator requirements
/// keep dates (`12/12/2026`), fractions and MIME types (`image/png`) from
/// boxing, and a colon rejects URLs outright. The drawn text is
/// untouched; trailing punctuation is dropped from the destination,
/// since a sentence-ending period is not part of a file.
fn bare_path_destination(piece: &str) -> Option<&str> {
    // A sent attachment comes back as an `@path` token in the prompt's own
    // text, so the token's marker is stripped before the path check; the
    // chip's destination is the file, not the token.
    let path = piece.strip_prefix('@').unwrap_or(piece);
    if path.contains(char::is_whitespace) {
        return None;
    }
    let trimmed = path.trim_end_matches(['.', ',', ';', ':', ')']);
    // A chip names a file, not a separator: a piece that is nothing but
    // slashes (a directory written as `/`, or a relative one like `dist/`)
    // has no name to draw, so it is not a file mention. A trailing slash
    // likewise names a folder however it is written (`/tmp/session/`).
    if trimmed.trim_matches('/').is_empty() || trimmed.ends_with('/') {
        return None;
    }
    if trimmed.starts_with('/') {
        return last_segment_is_a_file(trimmed).then_some(trimmed);
    }
    if trimmed.contains(':')
        || !trimmed.contains('/')
        || !trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '.' || c == '_')
        || trimmed.split('/').any(|segment| segment.is_empty())
    {
        return None;
    }
    last_segment_is_a_file(trimmed).then_some(trimmed)
}

/// Splits off the leading `@`-prefixed attachment tokens: the `@/path` pieces
/// pi received with the message (what the composer's attachments become).
/// Only the run at the very start counts — a path typed anywhere else in the
/// prompt is prose and stays text. Returns the paths and the remaining text.
fn leading_attachment_tokens(text: &str) -> (Vec<&str>, &str) {
    let mut paths = Vec::new();
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        let Some(end) = trimmed.find(char::is_whitespace) else {
            if trimmed.starts_with('@')
                && let Some(destination) = bare_path_destination(trimmed)
            {
                paths.push(destination);
                return (paths, "");
            }
            return (paths, rest);
        };
        let (piece, remainder) = trimmed.split_at(end);
        if !piece.starts_with('@') {
            return (paths, rest);
        }
        let Some(destination) = bare_path_destination(piece) else {
            return (paths, rest);
        };
        paths.push(destination);
        rest = remainder;
    }
}

/// The prompt text with its leading attachment tokens removed: `@/path` pieces
/// pi received with the message. Those files box up as chips, so printing the
/// tokens again would show every attachment twice in its own bubble. Only the
/// token run at the start is stripped — an `@path` a user typed mid-sentence
/// stays in the text.
pub fn without_leading_attachment_tokens(text: &str) -> &str {
    leading_attachment_tokens(text).1
}

/// The paths of the leading `@path` attachment tokens — the files a user
/// prompt boxes as chips. Attached files only: a path the user typed in the
/// prompt text boxes nothing.
pub fn leading_attachment_paths(text: &str) -> Vec<String> {
    leading_attachment_tokens(text)
        .0
        .into_iter()
        .map(str::to_string)
        .collect()
}

impl Builder {
    fn event(&mut self, event: Event<'_>, source: &str, range: Range<usize>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag, source, range),
            Event::Text(text) => {
                if self.in_image {
                    return;
                }
                if let Some(code) = self.code_block.as_mut() {
                    code.push_str(&text);
                } else {
                    self.push_text(&text);
                }
            }
            Event::Code(text) => {
                // Inline code is how a path is usually written out to be
                // copied, so it mentions files exactly like prose does.
                for piece in prose_pieces(&text) {
                    if let Some(destination) = bare_path_destination(piece) {
                        self.mentioned.push(destination.to_string());
                    }
                }
                self.push_span(Span {
                    text: text.to_string(),
                    bold: self.bold > 0,
                    italic: self.italic > 0,
                    code: true,
                    link: None,
                })
            }
            Event::SoftBreak => self.push_text(" "),
            Event::HardBreak => self.push_text("\n"),
            Event::Rule => self.blocks.push(Block::Rule),
            Event::TaskListMarker(done) => {
                self.push_text(if done { "[x] " } else { "[ ] " });
            }
            Event::Html(_) | Event::InlineHtml(_) | Event::FootnoteReference(_) => {}
            Event::InlineMath(text) | Event::DisplayMath(text) => self.push_text(&text),
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.table.is_some() {
                    return;
                }
                if let Some(item) = self.open_items.last().copied()
                    && !self.items[item].spans.is_empty()
                    && !self.items[item]
                        .spans
                        .last()
                        .is_some_and(|span| span.text.ends_with('\n'))
                {
                    self.items[item].spans.push(Span::plain("\n"));
                }
            }
            Tag::Heading { .. } => {}
            Tag::CodeBlock(kind) => {
                self.code_block = Some(String::new());
                let (lang, fenced) = match kind {
                    CodeBlockKind::Fenced(info) => (
                        info.split_whitespace()
                            .next()
                            .unwrap_or("")
                            .to_ascii_lowercase(),
                        true,
                    ),
                    CodeBlockKind::Indented => (String::new(), false),
                };
                self.code_lang = lang;
                self.code_fenced = fenced;
            }
            Tag::List(start) => {
                self.lists.push(ListState {
                    ordered: start.is_some(),
                    next: start.unwrap_or(1),
                });
            }
            Tag::Item => {
                let level = self.lists.len().saturating_sub(1);
                let marker = match self.lists.last_mut() {
                    Some(list) if list.ordered => {
                        let number = list.next;
                        list.next += 1;
                        format!("{number}.")
                    }
                    _ => "•".to_string(),
                };
                self.items.push(ListItem {
                    level,
                    marker,
                    spans: Vec::new(),
                });
                self.open_items.push(self.items.len() - 1);
            }
            Tag::BlockQuote(_) => {
                self.quote = Some(Vec::new());
            }
            Tag::Table(_) => {
                self.table = Some(TableState::default());
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.cell = Some(Vec::new());
                }
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Image { .. } => {
                self.in_image = true;
                self.push_text("[image]");
            }
            // Links keep their text and lose their destination, per the spec.
            Tag::Link { dest_url, .. } => {
                self.in_link = Some(dest_url.to_string());
            }
            Tag::Strikethrough => {}
            Tag::Superscript | Tag::Subscript => {}
            Tag::FootnoteDefinition(_) => {}
            Tag::HtmlBlock => {}
            Tag::MetadataBlock(_) => {}
            Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {}
        }
    }

    fn end(&mut self, tag: TagEnd, source: &str, range: Range<usize>) {
        match tag {
            TagEnd::Paragraph => {
                if self.table.is_some() {
                    return;
                }
                if self.open_items.is_empty() {
                    if let Some(quote) = self.quote.as_mut() {
                        if !self.spans.is_empty() {
                            quote.push(std::mem::take(&mut self.spans));
                        }
                    } else {
                        self.flush_paragraph();
                    }
                }
            }
            TagEnd::Heading(level) => {
                if !self.spans.is_empty() {
                    self.blocks.push(Block::Heading {
                        level: match level {
                            pulldown_cmark::HeadingLevel::H1 => 1,
                            pulldown_cmark::HeadingLevel::H2 => 2,
                            pulldown_cmark::HeadingLevel::H3 => 3,
                            pulldown_cmark::HeadingLevel::H4 => 4,
                            pulldown_cmark::HeadingLevel::H5 => 5,
                            pulldown_cmark::HeadingLevel::H6 => 6,
                        },
                        spans: std::mem::take(&mut self.spans),
                    });
                }
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code_block.take() {
                    let code = code.trim_end_matches('\n').to_string();
                    // A path written out to be copied — the DMG line, a config
                    // path — is a mentioned file too, so it boxes alongside the
                    // ones in prose. The block itself is untouched.
                    for line in code.lines() {
                        for piece in prose_pieces(line.trim()) {
                            if let Some(destination) = bare_path_destination(piece) {
                                self.mentioned.push(destination.to_string());
                            }
                        }
                    }
                    let closed = !self.code_fenced || fence_is_closed(&source[range]);
                    self.blocks.push(Block::Code {
                        lang: std::mem::take(&mut self.code_lang),
                        text: code,
                        closed,
                        highlight: CodeHighlight::default(),
                    });
                }
            }
            TagEnd::List(_) => {
                self.lists.pop();
                if self.lists.is_empty() && !self.items.is_empty() {
                    self.blocks
                        .push(Block::List(std::mem::take(&mut self.items)));
                }
            }
            TagEnd::Item => {
                self.open_items.pop();
            }
            TagEnd::BlockQuote(_) => {
                if let Some(paragraphs) = self.quote.take()
                    && !paragraphs.is_empty()
                {
                    self.blocks.push(Block::Quote(paragraphs));
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.headers = std::mem::take(&mut table.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    table.rows.push(std::mem::take(&mut table.row));
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut()
                    && let Some(cell) = table.cell.take()
                {
                    table.row.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.blocks.push(Block::Table {
                        headers: table.headers,
                        rows: table.rows,
                    });
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Image => self.in_image = false,
            TagEnd::Link => {
                self.in_link = None;
            }
            TagEnd::Strikethrough => {}
            TagEnd::Superscript | TagEnd::Subscript => {}
            TagEnd::FootnoteDefinition => {}
            TagEnd::HtmlBlock => {}
            TagEnd::MetadataBlock(_) => {}
            TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // A real link keeps the author's text and destination as given; it
        // stays an inline, clickable run.
        if let Some(destination) = self.in_link.clone() {
            self.push_span(Span {
                text: text.to_string(),
                bold: self.bold > 0,
                italic: self.italic > 0,
                code: false,
                link: Some(destination),
            });
            return;
        }
        if self.bold == 0 && self.italic == 0 && !text.contains('/') {
            self.push_span(Span {
                text: text.to_string(),
                bold: false,
                italic: false,
                code: false,
                link: None,
            });
            return;
        }
        // Prose stays undecorated; a bare path here is recorded for the
        // trailing Files block instead of dressed up mid-sentence.
        for piece in prose_pieces(text) {
            if let Some(destination) = bare_path_destination(piece) {
                self.mentioned.push(destination.to_string());
            }
            self.push_span(Span {
                text: piece.to_string(),
                bold: self.bold > 0,
                italic: self.italic > 0,
                code: false,
                link: None,
            });
        }
    }

    fn push_span(&mut self, span: Span) {
        if span.text.is_empty() {
            return;
        }
        if let Some(table) = self.table.as_mut()
            && let Some(cell) = table.cell.as_mut()
        {
            push_merged(cell, span);
            return;
        }
        let buffer = if let Some(index) = self.open_items.last().copied() {
            &mut self.items[index].spans
        } else {
            &mut self.spans
        };
        push_merged(buffer, span);
    }

    fn flush_paragraph(&mut self) {
        if !self.spans.is_empty() {
            self.blocks
                .push(Block::Paragraph(std::mem::take(&mut self.spans)));
        }
    }

    fn finish(mut self) -> Vec<Block> {
        self.flush_paragraph();
        if self.lists.is_empty() && !self.items.is_empty() {
            self.blocks.push(Block::List(self.items));
        }
        if !self.mentioned.is_empty() {
            let mut seen = std::collections::HashSet::new();
            let paths = self
                .mentioned
                .into_iter()
                .filter(|path| seen.insert(path.clone()))
                .collect();
            self.blocks.push(Block::Files(paths));
        }
        self.blocks
    }
}

impl Span {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            bold: false,
            italic: false,
            code: false,
            link: None,
        }
    }
}

fn push_merged(buffer: &mut Vec<Span>, span: Span) {
    if let Some(last) = buffer.last_mut()
        && last.bold == span.bold
        && last.italic == span.italic
        && last.code == span.code
        && last.link == span.link
    {
        last.text.push_str(&span.text);
    } else {
        buffer.push(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(spans: &[Span]) -> String {
        spans.iter().map(|span| span.text.as_str()).collect()
    }

    #[test]
    fn a_link_keeps_its_destination() {
        let blocks = parse("Read [the plan](https://example.com/plan) now.");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(text_of(spans), "Read the plan now.");
        assert!(spans.iter().any(
            |span| span.link.as_deref() == Some("https://example.com/plan")
                && span.text == "the plan"
        ));
    }

    #[test]
    fn an_attachment_token_boxes_its_file_without_the_marker() {
        // What a sent attachment looks like in the echoed prompt: `@path`.
        let blocks = parse("@/tmp/one.png what colour?");
        assert_eq!(
            blocks.last(),
            Some(&Block::Files(vec!["/tmp/one.png".to_string()]))
        );
        // A bare @-word that is not a path is left alone.
        let blocks = parse("ping @someone");
        assert!(
            blocks.iter().all(|block| !matches!(block, Block::Files(_))),
            "a mention is not a file"
        );
    }

    #[test]
    fn leading_attachment_tokens_are_stripped_from_the_bubble_text() {
        assert_eq!(
            without_leading_attachment_tokens("@/tmp/one.png @/tmp/two.md what colour?"),
            " what colour?"
        );
        // Attachments alone leave nothing to print beside their chips.
        assert_eq!(without_leading_attachment_tokens("@/tmp/one.png"), "");
        // A path typed mid-message is not an attachment token.
        assert_eq!(
            without_leading_attachment_tokens("see /tmp/one.png please"),
            "see /tmp/one.png please"
        );
        // A leading mention that is not a file is not stripped either.
        assert_eq!(
            without_leading_attachment_tokens("@someone look"),
            "@someone look"
        );
        // A leading path typed without the attachment marker is text, not a
        // token — it stays in the bubble and draws no chip.
        assert_eq!(
            without_leading_attachment_tokens("/tmp/one.png what colour?"),
            "/tmp/one.png what colour?"
        );
    }

    #[test]
    fn only_leading_attachment_tokens_name_chip_files() {
        assert_eq!(
            leading_attachment_paths("@/tmp/one.png @/tmp/two.md what colour?"),
            vec!["/tmp/one.png".to_string(), "/tmp/two.md".to_string()]
        );
        // A token alone is the whole prompt.
        assert_eq!(
            leading_attachment_paths("@/tmp/one.png"),
            vec!["/tmp/one.png".to_string()]
        );
        // Paths typed in the prompt text are prose, not attachments.
        assert!(leading_attachment_paths("see /tmp/one.png please").is_empty());
        assert!(leading_attachment_paths("check src/app.rs").is_empty());
        // A path typed after the prose, even with an `@`, is not leading.
        assert!(leading_attachment_paths("look at @/tmp/one.png").is_empty());
    }

    #[test]
    fn a_bare_separator_is_not_a_file() {
        // A directory written as a lone slash — `dist/` in prose, or handled
        // prose `/` in a list — has no name, so it boxes nothing instead of a
        // chip that draws nothing but itself.
        let blocks = parse("See `/` and `dist/` for details.");
        assert!(
            blocks.iter().all(|block| !matches!(block, Block::Files(_))),
            "a separator names no file: {blocks:?}"
        );
    }

    #[test]
    fn an_inline_code_path_boxes_like_prose() {
        // How a path is normally written out to be copied: in backticks. Prose
        // detection never sees inline code unless it asks, so it records too.
        let blocks = parse("Quit and install `/Users/x/dist/pie-crust-0.1.0.dmg` instead.");
        assert_eq!(
            blocks.last(),
            Some(&Block::Files(vec![
                "/Users/x/dist/pie-crust-0.1.0.dmg".to_string()
            ]))
        );
        // The code span stays code — the chip is the only addition.
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(
            spans
                .iter()
                .any(|span| span.code && span.text.contains(".dmg"))
        );
    }

    #[test]
    fn bare_file_paths_box_up_at_the_end_instead_of_decorating_prose() {
        let blocks = parse(
            "Built: /Users/x/Src/dist/pie-crust-0.1.0.dmg, signature ok.\n\nSee /tmp/one.jsonl and /tmp/one.jsonl again.",
        );
        // Nothing in the prose carries a link; the paths box up instead.
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(
            text_of(spans),
            "Built: /Users/x/Src/dist/pie-crust-0.1.0.dmg, signature ok."
        );
        assert!(spans.iter().all(|span| span.link.is_none()));
        // Files land after every block, deduped and punctuation-trimmed, in
        // order of first mention.
        assert_eq!(
            blocks.last(),
            Some(&Block::Files(vec!(
                "/Users/x/Src/dist/pie-crust-0.1.0.dmg".to_string(),
                "/tmp/one.jsonl".to_string(),
            )))
        );
    }

    #[test]
    fn a_relative_directory_stays_plain_text_and_nothing_boxes() {
        // `target/debug` names a folder, not a file: no extension, no chip.
        let blocks = parse("See target/debug binary.");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(spans.iter().all(|span| span.link.is_none()));
        assert_eq!(blocks.len(), 1, "no files block without a file name");
    }

    #[test]
    fn a_relative_file_path_boxes_like_an_absolute_one() {
        // The forms replies actually use: a source file in backticks and a
        // built artifact in prose. Both box, in mention order.
        let blocks = parse(
            "Fixed `src/sessions.rs` and `src/transcript.rs`; built dist/pie-crust-0.1.0.dmg.",
        );
        assert_eq!(
            blocks.last(),
            Some(&Block::Files(vec![
                "src/sessions.rs".to_string(),
                "src/transcript.rs".to_string(),
                "dist/pie-crust-0.1.0.dmg".to_string(),
            ]))
        );
    }

    #[test]
    fn absolute_directories_do_not_box_but_absolute_files_do() {
        // Regression (user report, 2026-12-14): printed directory paths
        // boxed as file chips at the bottom of a completed turn. The
        // relative branch already required an extension; the absolute
        // branch accepted anything starting with `/`.
        let blocks = parse(
            "Read /Users/x/Src/pie-crust/src and /usr/local/bin, then fixed /Users/x/Src/pie-crust/src/app.rs.",
        );
        assert_eq!(
            blocks.last(),
            Some(&Block::Files(vec![
                "/Users/x/Src/pie-crust/src/app.rs".to_string(),
            ])),
            "only the file boxes: {blocks:?}"
        );
        // A trailing slash names a folder however it is written.
        let blocks = parse("Look in /tmp/pie-crust/ for the log.");
        assert!(
            blocks.iter().all(|block| !matches!(block, Block::Files(_))),
            "no chip for a directory: {blocks:?}"
        );
        // A bare absolute file still boxes.
        let blocks = parse("See /tmp/session.jsonl for details.");
        assert_eq!(
            blocks.last(),
            Some(&Block::Files(vec!["/tmp/session.jsonl".to_string()]))
        );
    }

    #[test]
    fn dates_fractions_and_urls_are_not_relative_files() {
        let blocks = parse("On 12/12/2026, and/or a 1/2 chance; see https://example.com/plan.md.");
        assert!(
            blocks.iter().all(|block| !matches!(block, Block::Files(_))),
            "no file was mentioned: {blocks:?}"
        );
    }

    #[test]
    fn inline_emphasis_and_code() {
        let blocks = parse("A **bold** and *italic* and `code` line.");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(text_of(spans), "A bold and italic and code line.");
        assert!(spans.iter().any(|span| span.bold && span.text == "bold"));
        assert!(
            spans
                .iter()
                .any(|span| span.italic && span.text == "italic")
        );
        assert!(spans.iter().any(|span| span.code && span.text == "code"));
    }

    #[test]
    fn headings_and_fenced_code() {
        let blocks = parse("# Title\n\n```rust\nfn main() {}\n```\n");
        assert_eq!(
            blocks[0],
            Block::Heading {
                level: 1,
                spans: vec![Span::plain("Title")]
            }
        );
        assert_eq!(
            blocks[1],
            Block::Code {
                lang: "rust".to_string(),
                text: "fn main() {}".to_string(),
                closed: true,
                highlight: CodeHighlight::default(),
            }
        );
        let blocks = parse("### Deep\n");
        assert_eq!(
            blocks[0],
            Block::Heading {
                level: 3,
                spans: vec![Span::plain("Deep")]
            },
            "the source level survives for the view's sizing"
        );
    }

    #[test]
    fn lists_keep_order_and_nesting() {
        let blocks = parse("- one\n- two\n  1. nested\n");
        let Block::List(items) = &blocks[0] else {
            panic!("expected a list");
        };
        assert_eq!(items[0].marker, "•");
        assert_eq!(items[0].level, 0);
        assert_eq!(text_of(&items[0].spans), "one");
        assert_eq!(items[1].marker, "•");
        assert_eq!(items[2].marker, "1.");
        assert_eq!(items[2].level, 1);
        assert_eq!(text_of(&items[2].spans), "nested");
    }

    #[test]
    fn blockquotes_become_paragraphs() {
        let blocks = parse("> quoted **text**\n> second line\n");
        let Block::Quote(paragraphs) = &blocks[0] else {
            panic!("expected a quote");
        };
        assert_eq!(text_of(&paragraphs[0]), "quoted text second line");
    }

    #[test]
    fn links_lose_the_destination_and_images_are_marked() {
        let blocks = parse("See [the docs](https://example.com) ![shot](x.png).");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(text_of(spans), "See the docs [image].");
    }

    #[test]
    fn tables_keep_headers_cells_and_inline_markup() {
        let blocks = parse("| Context | PP tok/s |\n|---|---|\n| 1k | **622** |\n| 4k | 639 |\n");
        let Block::Table { headers, rows } = &blocks[0] else {
            panic!("expected a table, got {blocks:?}");
        };
        assert_eq!(headers.len(), 2);
        assert_eq!(text_of(&headers[0]), "Context");
        assert_eq!(text_of(&headers[1]), "PP tok/s");
        assert_eq!(rows.len(), 2);
        assert_eq!(text_of(&rows[0][0]), "1k");
        assert!(
            rows[0][1]
                .iter()
                .any(|span| span.bold && span.text == "622")
        );
        assert_eq!(text_of(&rows[1][1]), "639");
    }

    #[test]
    fn an_unclosed_fence_still_renders_as_code() {
        let blocks = parse("```\nnever closed");
        assert_eq!(
            blocks,
            vec![Block::Code {
                lang: String::new(),
                text: "never closed".to_string(),
                closed: false,
                highlight: CodeHighlight::default(),
            }]
        );
    }

    #[test]
    fn a_fence_is_closed_only_after_its_closing_line_arrives() {
        let open = parse("```rust\nfn main() {}");
        let Block::Code { closed, .. } = &open[0] else {
            panic!("expected code, got {open:?}");
        };
        assert!(!closed, "an unclosed streaming fence stays plain");

        let closed = parse("```rust\nfn main() {}\n```");
        let Block::Code {
            closed: is_closed, ..
        } = &closed[0]
        else {
            panic!("expected code");
        };
        assert!(is_closed, "the closing fence completes the block");

        // Tilde fences and indented blocks complete too; a fence inside a
        // still-open trailing block stays open.
        let tilde = parse("~~~sh\necho hi\n~~~\n");
        let Block::Code { closed, .. } = &tilde[0] else {
            panic!("expected code");
        };
        assert!(closed);
        let indented = parse("    indented\n");
        let Block::Code { closed, .. } = &indented[0] else {
            panic!("expected code");
        };
        assert!(closed);
    }

    #[test]
    fn a_fence_language_is_its_first_lowercased_info_word() {
        let blocks = parse("```Rust title=main\nfn main() {}\n```");
        let Block::Code { lang, .. } = &blocks[0] else {
            panic!("expected code, got {blocks:?}");
        };
        assert_eq!(lang, "rust");
        // Indented and bare fences carry no language.
        let blocks = parse("    indented\n");
        let Block::Code { lang, .. } = &blocks[0] else {
            panic!("expected code, got {blocks:?}");
        };
        assert!(lang.is_empty());
    }

    #[test]
    fn a_ragged_table_does_not_panic() {
        // Short row, over-long row, and no closing pipe: all still a table.
        let blocks =
            parse("| a | b | c |\n|---|---|---|\n| 1 | 2 |\n| 1 | 2 | 3 | 4\n| 5 | 6 | 7 |\n");
        let Block::Table { headers, rows } = &blocks[0] else {
            panic!("expected a table, got {blocks:?}");
        };
        assert_eq!(headers.len(), 3);
        assert!(!rows.is_empty());
    }
}
