//! GPUI rendering for the Markdown subset in [`crate::markdown`].
//!
//! Paragraphs, headings, inline styling, fenced code, lists, quotes and tables
//! are drawn with the app theme. Prose and code can be drag-selected through
//! the [`crate::selectable_text`] element; tables stay plain for now.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    AnyElement, Context, CursorStyle, Div, Entity, FontStyle, FontWeight, Hsla, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, SharedString, Styled, StyledText,
    TextRun, UnderlineStyle, div, font, prelude::*, px,
};

use crate::assets::icon;
use crate::markdown::{Block, Span};
use crate::selectable_text::{self, Geometry, SelectableText};
use crate::syntax::{CodeHighlight, HighlightRun};
use crate::theme::Theme;
use crate::transcript_view::{TextSelection, TranscriptState};

/// Where the selectable surfaces are in the transcript's key space, and what is
/// currently selected.
pub struct SelectionKeys<'a> {
    pub state: Option<&'a Entity<TranscriptState>>,
    pub row: usize,
    /// Block index within the row, assigned as this row's blocks are rendered.
    ///
    /// It must be row-scoped, not a counter shared by the whole transcript:
    /// rows far from the viewport are not built at all, so a transcript-wide
    /// counter would renumber every block below whatever got spacerized and a
    /// selection would stop matching as the reader scrolled.
    pub next: Cell<u64>,
    pub selection: Option<&'a TextSelection>,
    /// The shared block-text registry for this frame: every selectable
    /// block records its current text here as it renders, so the state can
    /// read ⌘C from what is on screen instead of a drag-time snapshot.
    pub block_texts:
        std::rc::Rc<std::cell::RefCell<std::collections::HashMap<(usize, u64), String>>>,
    pub focus: &'a gpui::FocusHandle,
}

impl SelectionKeys<'_> {
    fn key(&self) -> u64 {
        let key = self.next.get();
        self.next.set(key + 1);
        key
    }

    /// The range to paint at this key, derived from the selection's
    /// endpoints: full blocks between them paint whole, the end blocks
    /// paint their byte ranges. An endpoint block paints only while it
    /// still carries the text that endpoint was taken from (prefix check);
    /// a rewritten block retires its paint instead of showing stale text.
    fn selected_for(&self, key: u64, text: &str) -> Option<Range<usize>> {
        let selection = self.selection?;
        let this = (self.row, key);
        let is_anchor = (selection.anchor.row, selection.anchor.key) == this;
        let is_head = (selection.head.row, selection.head.key) == this;
        if is_anchor
            && !TextSelection::endpoint_matches(&selection.anchor, &selection.anchor_text, text)
        {
            return None;
        }
        if is_head && !TextSelection::endpoint_matches(&selection.head, &selection.head_text, text)
        {
            return None;
        }
        selection.range_in(self.row, key, text)
    }
}

/// The type a Markdown block is set in. Threaded explicitly because
/// [`SelectableText`] is a custom element outside GPUI's text-style stack:
/// a block inherits nothing, so the size and leading must be carried to it
/// or it renders at GPUI's 16 px default — which is how the transcript
/// ended up oversized and tightly packed.
#[derive(Clone, Copy)]
pub struct TypeScale {
    pub font_size: gpui::Pixels,
    pub line_height: gpui::Pixels,
    /// The heading size, a step above the body.
    pub heading_size: gpui::Pixels,
    /// A step below the body: tables, list markers, code.
    pub small_size: gpui::Pixels,
}

impl TypeScale {
    /// The transcript's answer scale: 14 px body on 23 px leading.
    pub const fn answer() -> Self {
        Self {
            font_size: px(14.),
            line_height: px(23.),
            heading_size: px(17.),
            small_size: px(13.),
        }
    }

    /// The smaller scale inside folded work (tool output, reasoning).
    pub const fn folded() -> Self {
        Self {
            font_size: px(13.),
            line_height: px(20.),
            heading_size: px(13.),
            small_size: px(12.),
        }
    }

    fn body(self) -> (gpui::Pixels, gpui::Pixels) {
        (self.font_size, self.line_height)
    }
    /// The small scale's own leading — tighter than the body's: code
    /// blocks and table cells at body leading look half-empty, and the
    /// fenced block's tinted ground makes the air read as bulk.
    fn small(self) -> (gpui::Pixels, gpui::Pixels) {
        (self.small_size, px(f32::from(self.small_size) * 1.45))
    }

    /// A heading's size by source level: H1 stands well clear of the
    /// body (22px at answer scale), H2 a clear step over the base (19),
    /// H3 one below the base (16), and H4–H6 settle just over body size
    /// (15). The folded scale clamps at its body size so a heading never
    /// shrinks under the prose it labels.
    fn heading_at(self, level: u8) -> gpui::Pixels {
        let body = f32::from(self.font_size);
        let base = f32::from(self.heading_size);
        let size = match level {
            1 => base + 5.,
            2 => base + 2.,
            3 => base - 1.,
            _ => base - 2.,
        };
        px(size.max(body))
    }
}

pub fn block<Host: 'static>(
    block: &Block,
    theme: &Theme,
    // The base text colour: the answer's `theme.text`, or a notice's tone —
    // the parser is shared, so quiet lines keep their colour inside it.
    color: Hsla,
    type_scale: TypeScale,
    keys: &SelectionKeys<'_>,
    cx: &mut Context<Host>,
) -> Div {
    match block {
        Block::Paragraph(spans) => {
            let mut row = div().w_full().flex().flex_col();
            if let Some(text) =
                rich_element(spans, theme, color, false, type_scale.body(), keys, cx)
            {
                row = row.child(text);
            }
            row
        }
        Block::Heading { level, spans } => {
            // A heading gets air above it, not the paragraph gap alone: it
            // is the boundary between sections, and running it into the
            // previous paragraph is what made the old transcript read as
            // one block of text. Air and size step down with the level:
            // an H1 announces a section, an H4 just labels a paragraph.
            let size = type_scale.heading_at(*level);
            let pt = match *level {
                1 => px(20.),
                2 => px(14.),
                _ => px(10.),
            };
            let mut row = div().w_full().flex().flex_col().pt(pt);
            if let Some(text) = rich_element(
                spans,
                theme,
                color,
                true,
                (size, px(f32::from(size) * 1.3)),
                keys,
                cx,
            ) {
                row = row.child(text);
            }
            row
        }
        Block::Code {
            lang,
            text,
            closed,
            highlight,
        } => code_block(lang, text, *closed, highlight, theme, type_scale, keys, cx),
        Block::List(items) => {
            let mut list = div().w_full().flex().flex_col().gap(px(8.));
            for item in items {
                let mut row = div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .pl(px(item.level as f32 * 18.));
                let ordered = item.marker.ends_with('.');
                row = row.child(
                    div()
                        .w(px(22.))
                        .flex_shrink_0()
                        .text_size(type_scale.small_size)
                        .line_height(type_scale.line_height)
                        .font_weight(if ordered {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(theme.text_muted)
                        .child(item.marker.clone()),
                );
                let mut content = div().flex_1().min_w(px(0.)).flex().flex_col();
                if let Some(text) = rich_element(
                    &item.spans,
                    theme,
                    color,
                    false,
                    type_scale.body(),
                    keys,
                    cx,
                ) {
                    content = content.child(text);
                }
                row = row.child(content);
                list = list.child(row);
            }
            list
        }
        Block::Table { headers, rows } => {
            table_view(headers, rows, theme, color, type_scale, keys, cx)
        }
        Block::Quote(paragraphs) => {
            let mut quote = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.))
                .rounded_r(px(8.))
                .border_l_3()
                .border_color(theme.accent.opacity(0.55))
                .bg(theme.accent.opacity(0.055))
                .py(px(10.))
                .pl(px(14.))
                .pr(px(12.));
            let quoted = color.opacity(0.86);
            for paragraph in paragraphs {
                if let Some(text) =
                    rich_element(paragraph, theme, quoted, false, type_scale.body(), keys, cx)
                {
                    quote = quote.child(text);
                }
            }
            quote
        }
        Block::Rule => div().w_full().h(px(1.)).bg(theme.border),
        Block::Files(paths) => files_chips(paths, keys.row, keys.state, theme, cx),
    }
}

/// The boxed file chips for [`Block::Files`]: one per mentioned path, in
/// mention order, opening via the host's link opener when there is one. Not
/// selectable — a chip's text is already in the message above it. Shared with
/// the notice rows, which keep their raw text but box the same paths.
///
/// Only the file name is drawn, never the whole path: a full path truncates
/// at the front of the name (`…/Screen Shot 2026-…png` reads as nothing),
/// and the file it names is the basename regardless. The full path stays the
/// click target.
/// The drawn form of a path: its file name alone, or the path itself when it
/// ends in a separator and has no name.
fn file_name_of(path: &str) -> String {
    // A stored image block's marker stands in for the file: there is no name
    // to recover, so the kind is drawn instead of a basename.
    if let Some(mime) = path.strip_prefix("image:") {
        return match mime {
            "image/jpeg" => "image.jpg".to_string(),
            "image/gif" => "image.gif".to_string(),
            "image/webp" => "image.webp".to_string(),
            "image/bmp" => "image.bmp".to_string(),
            "image/avif" => "image.avif".to_string(),
            "image/heic" => "image.heic".to_string(),
            "image/heif" => "image.heif".to_string(),
            _ => "image.png".to_string(),
        };
    }
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

pub(crate) fn files_chips<Host: 'static>(
    paths: &[String],
    row: usize,
    state: Option<&Entity<TranscriptState>>,
    theme: &Theme,
    cx: &mut Context<Host>,
) -> Div {
    files_chips_styled(
        paths,
        row,
        state,
        theme,
        theme.surface_hover,
        theme.text_muted,
        cx,
    )
}

/// As `files_chips`, for chips drawn inside the blue user bubble: the card's
/// own ground (white in light mode) instead of the hover surface, which reads
/// as a smudge on the bubble. The full-strength text colour keeps the name
/// legible on that ground in either palette.
pub(crate) fn files_chips_on_user_bubble<Host: 'static>(
    paths: &[String],
    row: usize,
    state: Option<&Entity<TranscriptState>>,
    theme: &Theme,
    cx: &mut Context<Host>,
) -> Div {
    files_chips_styled(paths, row, state, theme, theme.background, theme.text, cx)
}

fn files_chips_styled<Host: 'static>(
    paths: &[String],
    row: usize,
    state: Option<&Entity<TranscriptState>>,
    theme: &Theme,
    background: Hsla,
    foreground: Hsla,
    cx: &mut Context<Host>,
) -> Div {
    let mut chips = div().w_full().flex().flex_wrap().gap(px(6.)).pt(px(2.));
    for (index, path) in paths.iter().enumerate() {
        // A pixel maximum, not `max_w_full`: a percentage maximum inside a
        // wrapping row resolves against a width taffy does not have yet, and
        // with `min_w(0)` the chip collapses to nothing but its ellipsis —
        // the flex-width trap this kit hit before. The repo's own chips cap
        // the same way.
        let mut chip = div()
            .id(SharedString::from(format!("mention-{row}-{index}")))
            // `id` is element identity; the test harness looks chips up by
            // their debug selector, as the selectable text blocks do.
            .debug_selector(|| format!("mention-{row}-{index}"))
            .min_w(px(0.))
            .max_w(px(320.))
            .rounded(px(7.))
            .border_1()
            .border_color(theme.border)
            .bg(background)
            .px(px(8.))
            .py(px(3.))
            .font_family("Menlo")
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(foreground)
            .truncate()
            .child(file_name_of(path));
        // A stored image block carries no filename, so its marker is drawn but
        // never clickable — there is no file it could open.
        if let Some(state) = state.filter(|_| !path.starts_with("image:")) {
            let state = state.clone();
            let target = path.clone();
            chip = chip
                .cursor_pointer()
                .hover(move |style| style.text_color(theme.text))
                .on_click(cx.listener(move |_, _, _, cx| {
                    // Notify after recording: the host drains the pending
                    // file from its `cx.observe` on this state, which only
                    // fires on notify.
                    state.update(cx, |state, cx| {
                        state.open_link(&target);
                        cx.notify();
                    });
                }));
        }
        chips = chips.child(chip);
    }
    chips
}

/// A fenced or indented code block: a quiet card on [`Theme::code_block`],
/// with a slim header naming its language, size and a copy icon above the
/// body. The body stays its own selectable block so a drag starts in the
/// code without carrying the header along. Syntax colours arrive once the
/// fence has closed and the block's own cache has resolved them for the
/// current palette; an unclosed fence or unhighlightable language draws the
/// plain Menlo run.
#[allow(clippy::too_many_arguments)]
fn code_block<Host: 'static>(
    lang: &str,
    code: &str,
    closed: bool,
    highlight: &CodeHighlight,
    theme: &Theme,
    type_scale: TypeScale,
    keys: &SelectionKeys<'_>,
    cx: &mut Context<Host>,
) -> Div {
    let label = if lang.is_empty() { "code" } else { lang };
    let lines = code.lines().count();
    let line_label = match lines {
        0 => "empty".to_string(),
        1 => "1 line".to_string(),
        _ => format!("{lines} lines"),
    };
    // The header's copy control carries its own row-local key (never a
    // selectable block's): the flash is per card, not per row, so two code
    // blocks in one reply each answer their own click.
    let copy_key = keys.key();
    let row = keys.row;
    let copied = keys
        .state
        .is_some_and(|state| state.read(cx).code_copied(row, copy_key));
    let mut copy = div()
        .id(SharedString::from(format!("code-copy-{row}-{copy_key}")))
        .debug_selector(|| format!("code-copy-{row}-{copy_key}"))
        .flex()
        .items_center()
        .justify_center()
        .size(px(20.))
        .rounded(px(5.))
        .cursor_pointer()
        .hover(|style| style.bg(theme.surface_hover))
        .child(if copied {
            icon("checkmark-circle-01", 13., theme.accent).into_any_element()
        } else {
            icon("copy-01", 13., theme.text_placeholder).into_any_element()
        });
    if let Some(state) = keys.state {
        let state = state.clone();
        let text = code.to_string();
        copy = copy.on_click(
            cx.listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                state.update(cx, |state, cx| {
                    state.copy_code(row, copy_key, text.clone(), cx);
                });
            }),
        );
    } else {
        // No transcript state to flash in (a read-only preview): copy
        // straight to the clipboard.
        let text = code.to_string();
        copy = copy.on_click(
            cx.listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
            }),
        );
    }
    let header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .px(px(14.))
        .py(px(8.))
        .bg(theme.code_block)
        .border_b_1()
        .border_color(theme.border)
        .text_size(px(11.))
        .line_height(px(14.))
        .child(
            div()
                .font_family("Menlo")
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_muted)
                .child(label.to_string()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().text_color(theme.text_muted).child(line_label))
                .child(copy),
        );
    let highlighted = closed
        .then(|| highlight.get(theme, lang, code))
        .flatten()
        .filter(|runs| !runs.is_empty());
    let runs = match highlighted {
        Some(spans) => highlighted_runs(spans),
        None => vec![TextRun {
            len: code.len(),
            font: font("Menlo"),
            color: theme.text,
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
    };
    let body = div()
        .w_full()
        .px(px(16.))
        .py(px(12.))
        .child(selectable_or_plain(
            code.to_string(),
            runs,
            Vec::new(),
            true,
            type_scale.small(),
            keys,
            theme,
            cx,
        ));
    div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(12.))
        .overflow_hidden()
        .border_1()
        .border_color(theme.border)
        .bg(theme.code_block)
        .child(header)
        .child(body)
}

/// The cached highlight spans as GPUI runs: Menlo, with the theme's bold,
/// italic and underline flags carried across and its background ignored so
/// the card's own tint stays behind the code.
fn highlighted_runs(spans: &[HighlightRun]) -> Vec<TextRun> {
    spans
        .iter()
        .map(|span| {
            let mut face = font("Menlo");
            face.weight = if span.bold {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            };
            if span.italic {
                face.style = FontStyle::Italic;
            }
            TextRun {
                len: span.range.len(),
                font: face,
                color: span.color,
                background_color: None,
                underline: span.underline.then(|| UnderlineStyle {
                    thickness: px(1.),
                    color: Some(span.color),
                    wavy: false,
                }),
                strikethrough: None,
            }
        })
        .collect()
}

/// A single run of plain text (a prompt bubble, tool output) as one selectable
/// block. `code` picks Menlo.
#[allow(clippy::too_many_arguments)]
pub fn plain<Host: 'static>(
    text: String,
    code: bool,
    fill: bool,
    size: (gpui::Pixels, gpui::Pixels),
    color: Hsla,
    keys: &SelectionKeys<'_>,
    theme: &Theme,
    cx: &mut Context<Host>,
) -> AnyElement {
    let runs = vec![TextRun {
        len: text.len(),
        font: font(if code { "Menlo" } else { ".SystemUIFont" }),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }];
    selectable_or_plain(text, runs, Vec::new(), fill, size, keys, theme, cx)
}

/// Inline spans as one selectable block, or a plain element when the host did
/// not ask for selection.
fn rich_element<Host: 'static>(
    spans: &[Span],
    theme: &Theme,
    color: Hsla,
    bold: bool,
    size: (gpui::Pixels, gpui::Pixels),
    keys: &SelectionKeys<'_>,
    cx: &mut Context<Host>,
) -> Option<AnyElement> {
    let (text, runs, links) = rich_runs(spans, theme, color, bold)?;
    Some(selectable_or_plain(
        text, runs, links, true, size, keys, theme, cx,
    ))
}

#[allow(clippy::too_many_arguments)]
fn selectable_or_plain<Host: 'static>(
    text: String,
    runs: Vec<TextRun>,
    links: Vec<(Range<usize>, String)>,
    fill: bool,
    size: (gpui::Pixels, gpui::Pixels),
    keys: &SelectionKeys<'_>,
    theme: &Theme,
    cx: &mut Context<Host>,
) -> AnyElement {
    let Some(state) = keys.state else {
        // No selection to own: set the runs in a plain element whose own
        // text style carries the size instead.
        return div()
            .text_size(size.0)
            .line_height(size.1)
            .child(StyledText::new(SharedString::from(text)).with_runs(runs))
            .into_any_element();
    };
    let key = keys.key();
    // Record this block's current text: the registry is how ⌘C and the
    // copy button read exactly what is painted, frame by frame.
    keys.block_texts
        .borrow_mut()
        .insert((keys.row, key), text.clone());
    let selected = keys.selected_for(key, &text);
    selectable(
        text, runs, fill, size, selected, key, keys.row, state, keys.focus, links, theme, cx,
    )
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn selectable<Host: 'static>(
    text: String,
    runs: Vec<TextRun>,
    fill: bool,
    size: (gpui::Pixels, gpui::Pixels),
    selected: Option<Range<usize>>,
    key: u64,
    row: usize,
    state: &Entity<TranscriptState>,
    focus: &gpui::FocusHandle,
    links: Vec<(Range<usize>, String)>,
    theme: &Theme,
    cx: &mut Context<Host>,
) -> gpui::Stateful<Div> {
    let geometry = Rc::new(std::cell::RefCell::new(Geometry::default()));

    let down_geometry = geometry.clone();
    let down_state = state.clone();
    let down_text = text.clone();
    let down_focus = focus.clone();

    let move_geometry = geometry.clone();
    let move_state = state.clone();
    let move_text = text.clone();

    let up_state = state.clone();

    let up_out_state = state.clone();
    let right_geometry = geometry.clone();
    let right_state = state.clone();
    let right_text = text.clone();
    let right_focus = focus.clone();

    // Link click: the press and the release must land on the same character
    // inside a linked range, so a drag that happens to cross a link never
    // opens it. The selection handlers below still run; a click leaves an
    // empty selection behind, which is harmless.
    let down_offset = std::rc::Rc::new(std::cell::Cell::new(None::<usize>));
    let links = std::rc::Rc::new(links);
    let up_links = links.clone();
    let up_down_offset = down_offset.clone();
    let up_geometry = geometry.clone();

    let mut wrapper = div()
        .id(SharedString::from(format!("text-{key}")))
        .debug_selector(|| format!("text-{row}-{key}"))
        .flex()
        .flex_col()
        .cursor(CursorStyle::IBeam);
    if fill {
        wrapper = wrapper.w_full();
    }
    wrapper
        .child(SelectableText {
            text: SharedString::from(text),
            runs,
            selected,
            geometry: geometry.clone(),
            selection_color: theme.accent.opacity(0.22),
            fill,
            font_size: size.0,
            line_height: size.1,
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_host, event: &MouseDownEvent, window, cx| {
                let Some(offset) =
                    selectable_text::offset_for_position(&down_geometry, event.position)
                else {
                    return;
                };
                down_offset.set(Some(offset));
                window.focus(&down_focus);
                down_state.update(cx, |state, cx| {
                    state.begin_selection(row, key, offset, down_text.clone(), cx);
                });
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |_host, event: &MouseDownEvent, window, cx| {
                // The normal-text right-click: the menu opens here and
                // the word under the pointer becomes the selection (or
                // the click inside an existing selection keeps it).
                // Stop propagation so the scroll container's fallback
                // handler does not reopen the menu wordlessly.
                cx.stop_propagation();
                let Some(offset) =
                    selectable_text::offset_for_position(&right_geometry, event.position)
                else {
                    return;
                };
                window.focus(&right_focus);
                let viewport = window.viewport_size();
                let position = event.position;
                right_state.update(cx, |state, cx| {
                    state.open_context_menu(
                        row,
                        key,
                        offset,
                        right_text.clone(),
                        position,
                        viewport,
                        cx,
                    );
                });
            }),
        )
        .on_mouse_move(
            cx.listener(move |_host, event: &MouseMoveEvent, _window, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    return;
                }
                let Some(offset) =
                    selectable_text::offset_for_position(&move_geometry, event.position)
                else {
                    return;
                };
                move_state.update(cx, |state, cx| {
                    state.extend_selection(row, key, offset, &move_text, cx);
                });
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |_host, event: &MouseUpEvent, _window, cx| {
                // A click, not a drag: the press landed on a character and the
                // release on the same one. The dest is looked up against the
                // release offset, so the two must also fall in one range.
                if let (Some(down), Some(up)) = (
                    up_down_offset.get(),
                    selectable_text::offset_for_position(&up_geometry, event.position),
                ) && down == up
                    && let Some((_, destination)) =
                        up_links.iter().find(|(range, _)| range.contains(&up))
                {
                    let destination = destination.clone();
                    up_state.update(cx, |state, cx| {
                        state.open_link(&destination);
                        cx.notify();
                    });
                }
                up_state.update(cx, |state, cx| state.finish_selection(cx));
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |_host, _: &MouseUpEvent, _window, cx| {
                up_out_state.update(cx, |state, cx| state.finish_selection(cx));
            }),
        )
}

/// A clickable range of a text block and where it leads.
type LinkRange = (Range<usize>, String);

fn rich_runs(
    spans: &[Span],
    theme: &Theme,
    color: Hsla,
    bold: bool,
) -> Option<(String, Vec<TextRun>, Vec<LinkRange>)> {
    let mut text = String::new();
    let mut runs = Vec::new();
    let mut links = Vec::new();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&span.text);
        let range = start..text.len();
        if let Some(destination) = &span.link {
            links.push((range, destination.clone()));
        }
        let mut face = font(if span.code { "Menlo" } else { ".SystemUIFont" });
        face.weight = if bold || span.bold {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        };
        if span.italic {
            face.style = FontStyle::Italic;
        }
        runs.push(TextRun {
            len: text.len() - start,
            font: face,
            color: if span.link.is_some() {
                theme.link
            } else {
                color
            },
            // Inline code's ground: a run's background paints at the
            // line's full height (there is no per-run padding in GPUI),
            // so it can never be a tight pill — a soft wash (the same
            // tint as a highlighted row) with Menlo on top reads as code
            // without striping the prose.
            background_color: if span.code {
                Some(theme.row_highlight)
            } else {
                None
            },
            underline: span.link.as_ref().map(|_| UnderlineStyle {
                thickness: px(1.),
                color: Some(theme.link.opacity(0.55)),
                wavy: false,
            }),
            strikethrough: None,
        });
    }
    if text.is_empty() {
        None
    } else {
        Some((text, runs, links))
    }
}

fn table_view<Host: 'static>(
    headers: &[Vec<Span>],
    rows: &[Vec<Vec<Span>>],
    theme: &Theme,
    color: Hsla,
    type_scale: TypeScale,
    keys: &SelectionKeys<'_>,
    cx: &mut Context<Host>,
) -> Div {
    let columns = headers
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return div();
    }

    // No percentage widths inside the table: a table block can sit in a
    // block-level parent whose width taffy reports as indefinite, and then
    // every `w_full` under it falls back to content width, so the card and
    // its rows drift apart when the window is resized. Flex stretch gives
    // each level the parent's width instead.
    let mut surface = div()
        .rounded(px(10.))
        .overflow_hidden()
        .flex()
        .flex_col()
        .bg(theme.surface);
    surface = surface.child(
        table_row(
            headers, columns, true, true, theme, color, type_scale, keys, cx,
        )
        .bg(theme.sidebar),
    );
    for (index, row) in rows.iter().enumerate() {
        let last = index + 1 == rows.len();
        let fill = if index.is_multiple_of(2) {
            theme.surface
        } else {
            theme.sidebar
        };
        surface = surface.child(
            table_row(
                row, columns, false, !last, theme, color, type_scale, keys, cx,
            )
            .bg(fill),
        );
    }
    div()
        .w_full()
        .flex()
        .flex_col()
        .rounded(px(11.))
        .bg(theme.border)
        .p(px(1.))
        .child(surface)
}

#[allow(clippy::too_many_arguments)]
fn table_row<Host: 'static>(
    cells: &[Vec<Span>],
    columns: usize,
    header: bool,
    bottom_border: bool,
    theme: &Theme,
    color: Hsla,
    type_scale: TypeScale,
    keys: &SelectionKeys<'_>,
    cx: &mut Context<Host>,
) -> Div {
    let mut row = div().flex();
    if bottom_border {
        row = row.border_b_1().border_color(theme.border);
    }
    for index in 0..columns {
        row = row.child(table_cell(
            cells.get(index),
            header,
            theme,
            color,
            type_scale,
            keys,
            cx,
        ));
    }
    row
}

fn table_cell<Host: 'static>(
    spans: Option<&Vec<Span>>,
    header: bool,
    theme: &Theme,
    color: Hsla,
    type_scale: TypeScale,
    keys: &SelectionKeys<'_>,
    cx: &mut Context<Host>,
) -> Div {
    let mut cell = div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .px(px(10.))
        .py(px(7.))
        .text_color(theme.text);
    cell = if header {
        cell.text_size(type_scale.small_size)
            .font_weight(FontWeight::SEMIBOLD)
    } else {
        cell.text_size(type_scale.small_size)
            .line_height(type_scale.line_height)
    };
    if let Some(spans) = spans
        && let Some(element) =
            rich_element(spans, theme, color, header, type_scale.small(), keys, cx)
    {
        cell = cell.child(element);
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parse;
    use gpui::{Modifiers, MouseButton, Render, Window, point, px};

    #[test]
    fn heading_sizes_step_down_visibly_by_level() {
        let answer = TypeScale::answer();
        assert_eq!(f32::from(answer.heading_at(1)), 22.);
        assert_eq!(f32::from(answer.heading_at(2)), 19.);
        assert_eq!(f32::from(answer.heading_at(3)), 16.);
        assert_eq!(f32::from(answer.heading_at(6)), 15.);
        let folded = TypeScale::folded();
        assert_eq!(f32::from(folded.heading_at(1)), 18.);
        assert_eq!(f32::from(folded.heading_at(2)), 15.);
        assert_eq!(f32::from(folded.heading_at(3)), 13.);
        // Small text carries its own tighter leading (code blocks).
        assert_eq!(f32::from(answer.small().1), 13. * 1.45);
    }

    struct Host {
        state: Entity<TranscriptState>,
        focus: gpui::FocusHandle,
    }

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let selection = self.state.read(cx).selection().cloned();
            let keys = SelectionKeys {
                state: Some(&self.state),
                row: 0,
                next: Cell::new(0),
                selection: selection.as_ref(),
                block_texts: self.state.read(cx).block_texts(),
                focus: &self.focus,
            };
            let theme = crate::theme::light();
            let blocks = parse("hello world");
            div().w(px(400.)).p(px(20.)).child(block(
                &blocks[0],
                &theme,
                theme.text,
                TypeScale::answer(),
                &keys,
                cx,
            ))
        }
    }

    #[gpui::test]
    fn a_selection_only_paints_in_the_row_that_owns_it(cx: &mut gpui::TestAppContext) {
        let state = cx.new(|_| TranscriptState::default());
        let focus = cx.update(|cx| cx.focus_handle());
        let anchor = crate::transcript_view::SelectionPoint {
            row: 3,
            key: 1,
            offset: 0,
        };
        let head = crate::transcript_view::SelectionPoint {
            row: 3,
            key: 1,
            offset: 2,
        };
        let selection = TextSelection {
            anchor,
            head,
            anchor_text: "hi".to_string(),
            head_text: "hi".to_string(),
        };
        let registry = std::rc::Rc::new(std::cell::RefCell::new(Default::default()));

        let owner = SelectionKeys {
            state: Some(&state),
            row: 3,
            next: Cell::new(0),
            selection: Some(&selection),
            block_texts: registry.clone(),
            focus: &focus,
        };
        assert_eq!(owner.selected_for(1, "hi"), Some(0..2));

        // Keys are block indices within a row, so the same key exists in every
        // row. Painting must not depend on the key alone.
        let other = SelectionKeys {
            state: Some(&state),
            row: 7,
            next: Cell::new(0),
            selection: Some(&selection),
            block_texts: registry,
            focus: &focus,
        };
        assert_eq!(
            other.selected_for(1, "hi"),
            None,
            "another row's second block must not paint this selection"
        );
    }

    #[gpui::test]
    fn a_mouse_drag_selects_part_of_a_paragraph(cx: &mut gpui::TestAppContext) {
        let (host, cx) = cx.add_window_view(|_window, cx| {
            let state = cx.new(|_| TranscriptState::default());
            Host {
                state,
                focus: cx.focus_handle(),
            }
        });
        let state = host.read_with(cx, |host, _| host.state.clone());

        // The paragraph starts at (20, 20); the first line is about 20px tall.
        cx.simulate_mouse_down(
            point(px(24.), px(28.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(
            point(px(120.), px(28.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            point(px(120.), px(28.)),
            MouseButton::Left,
            Modifiers::default(),
        );

        let selected = state.read_with(cx, |state, _| state.selected_text());
        let selected = selected.expect("a drag inside a paragraph selects text");
        assert!(
            "hello world".starts_with(&selected) && selected.len() >= 2,
            "unexpected selection {selected:?}"
        );
    }

    /// Regression: the code card's copy icon puts the block's text on the
    /// clipboard (the fence markers and header excluded) and marks only that
    /// card as copied.
    #[gpui::test]
    fn the_code_header_copy_icon_copies_the_block(cx: &mut gpui::TestAppContext) {
        struct CodeHost {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
        }

        impl Render for CodeHost {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let keys = SelectionKeys {
                    state: Some(&self.state),
                    row: 0,
                    next: Cell::new(0),
                    selection: None,
                    block_texts: self.state.read(cx).block_texts(),
                    focus: &self.focus,
                };
                let theme = crate::theme::light();
                let blocks = parse("```ini\n[zram0]\nzram-size = min(ram, 8192)\n```");
                div().w(px(420.)).p(px(20.)).child(block(
                    &blocks[0],
                    &theme,
                    theme.text,
                    TypeScale::answer(),
                    &keys,
                    cx,
                ))
            }
        }

        let (host, cx) = cx.add_window_view(|_window, cx| CodeHost {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        cx.run_until_parked();

        // The copy control is the code block's own key (0), taken before the
        // body's selectable block.
        let button = cx
            .debug_bounds("code-copy-0-0")
            .expect("the code header draws its copy icon");
        let click = point(button.origin.x + px(10.), button.origin.y + px(10.));
        cx.simulate_mouse_down(click, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();

        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("[zram0]\nzram-size = min(ram, 8192)"),
            "the copy icon copies the fenced text, without the header or fences"
        );
        assert!(cx.update(|_window, cx| state.read(cx).code_copied(0, 0)));
    }

    struct SizedHost {
        state: Entity<TranscriptState>,
        focus: gpui::FocusHandle,
        scale: TypeScale,
    }

    impl Render for SizedHost {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let selection = self.state.read(cx).selection().cloned();
            let keys = SelectionKeys {
                state: Some(&self.state),
                row: 0,
                next: Cell::new(0),
                selection: selection.as_ref(),
                block_texts: self.state.read(cx).block_texts(),
                focus: &self.focus,
            };
            let theme = crate::theme::light();
            let blocks = parse("hello world");
            div().w(px(400.)).flex().flex_col().items_start().child(
                div()
                    .debug_selector(|| "sized".to_string())
                    .w(px(360.))
                    .child(block(&blocks[0], &theme, theme.text, self.scale, &keys, cx)),
            )
        }
    }

    /// Regression: the selectable element used to shape text at GPUI's
    /// window default (16 px), ignoring the size the column declared, so
    /// the transcript answered in the wrong type. A block's laid-out
    /// height is its line-height whenever the scale is carried to it.
    #[gpui::test]
    fn a_block_takes_the_size_it_is_given(cx: &mut gpui::TestAppContext) {
        let (_host, cx) = cx.add_window_view(|_window, cx| {
            let state = cx.new(|_| TranscriptState::default());
            SizedHost {
                state,
                focus: cx.focus_handle(),
                scale: TypeScale::answer(),
            }
        });
        let bounds = cx.debug_bounds("sized").expect("sized bounds");
        let scale = TypeScale::answer();
        assert_eq!(
            bounds.size.height, scale.line_height,
            "one line at the answer scale is exactly its line-height ({:?}), got {:?}",
            scale.line_height, bounds.size
        );
    }
}
