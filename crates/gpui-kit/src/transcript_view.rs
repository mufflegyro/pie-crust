//! The transcript any agent client draws: prompt bubbles, streamed Markdown,
//! folded work under an Activity card, tool output, notices, the answer footer,
//! text selection and the copy action.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, ClipboardItem, Context, Div, Entity, FontWeight,
    Hsla, IntoElement, ParentElement, ScrollHandle, SharedString, Styled, div, prelude::*, px,
};

use crate::assets::icon;
use crate::markdown::Block;
use crate::markdown_view;
use crate::theme::Theme;
use crate::transcript::{Row, Tone, ToolStatus, stream_output, tool_label};

/// How many of a live turn's newest steps stay open.
const ACTIVITY_WINDOW: usize = 5;
/// How long the copy button reports that it copied.
const COPIED_MS: u64 = 1500;
/// How many viewport heights of rows stay built above and below the viewport,
/// so scrolling finds them already laid out.
const OVERSCAN_SCREENS: f32 = 2.0;
/// How many *unmeasured* units one frame may build while measuring a fresh
/// transcript. Unmeasured units must build to be measured, but building every
/// one in a single frame makes that frame — and every buffer GPUI sizes from
/// a frame (its element arena, layout and line-layout caches, all of which
/// keep their largest-ever capacity for the process's lifetime) — as large as
/// the whole history. On a long session that one frame retains hundreds of
/// megabytes long after its elements are gone. The budget spreads the
/// measuring over successive frames (the view re-notifies itself while any
/// remain, nearest the reader first), so a frame's buffers stay
/// viewport-sized however much history is opened or revealed.
const UNMEASURED_BUILD_BUDGET: usize = 48;
/// The transcript column's top padding: unit tops are content coordinates
/// measured from the document top, padding included, so the padding is part
/// of every cumulative top the scroll anchor computes.
const COLUMN_TOP: f32 = 24.;

/// The byte range of the word at `offset`, for the right-click menu's
/// word selection. A word is a run of alphanumeric or `_` characters;
/// an offset just past a word's last letter (the shaped-text hit test
/// rounds to the nearer side) still lands in it. `None` on whitespace
/// or punctuation, where normal text selects nothing either.
fn word_range_at(text: &str, offset: usize) -> Option<Range<usize>> {
    let offset = offset.min(text.len());
    let offset = (0..=offset)
        .rev()
        .find(|candidate| text.is_char_boundary(*candidate))
        .unwrap_or(0);
    let is_word = |start: usize| -> bool {
        text[start..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
    };
    let mut start = offset;
    while start > 0 {
        let prev = text[..start]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        if !is_word(prev) {
            break;
        }
        start = prev;
    }
    let mut end = offset;
    while end < text.len() && is_word(end) {
        end = text[end..]
            .chars()
            .next()
            .map(|ch| end + ch.len_utf8())
            .unwrap_or(text.len());
    }
    (start < end).then_some(start..end)
}

/// Clamps a context-menu anchor into the viewport: the shell panel is
/// 210 px wide and up to about 104 px tall for the transcript menu's three
/// entries (Edit prompt, Copy, Select All, with a separator), with an 8 px
/// margin kept all round. Sized for the tallest variant so a row menu
/// opens near the bottom edge still fits on screen.
fn clamped_menu_position(
    position: gpui::Point<gpui::Pixels>,
    viewport: gpui::Size<gpui::Pixels>,
) -> gpui::Point<gpui::Pixels> {
    gpui::point(
        position
            .x
            .min((viewport.width - px(218.)).max(px(8.)))
            .max(px(8.)),
        position
            .y
            .min((viewport.height - px(114.)).max(px(8.)))
            .max(px(8.)),
    )
}

/// Whether `PI_MVP_TRACE=scroll` asked for the wheel→frame latency trace.
/// Checked once; silent and free when unset.
fn trace_scroll_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PI_MVP_TRACE").is_some_and(|value| value == "scroll"))
}

/// One endpoint of a selection: a block (identified by its row and its block
/// index within the row) and a byte offset into that block's current text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SelectionPoint {
    pub row: usize,
    pub key: u64,
    pub offset: usize,
}

/// A drag selection: two endpoints, so it may span blocks and rows, plus the
/// text each endpoint last saw. The prefix check that follows is the
/// selection's identity guard — an endpoint is valid only while the block
/// still starts with the text it was taken from, so a streaming rewrite
/// invalidates deliberately (highlight gone, ⌘C empty) instead of painting
/// or copying a stale snapshot.
#[derive(Clone, Debug)]
pub struct TextSelection {
    pub anchor: SelectionPoint,
    pub head: SelectionPoint,
    /// The block text each endpoint was taken from (`anchor`'s, `head`'s).
    pub anchor_text: String,
    pub head_text: String,
}

impl TextSelection {
    /// The ordered endpoint range, whichever way the drag went.
    pub fn ordered(&self) -> (SelectionPoint, SelectionPoint) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// Whether the block now holding `point` still carries the text that
    /// endpoint was taken from, as a prefix: appends (streaming growth)
    /// keep a selection valid; a rewrite of the taken text retires it.
    pub fn endpoint_matches(point: &SelectionPoint, taken: &str, current: &str) -> bool {
        current.starts_with(taken) && point.offset <= taken.len()
    }

    /// The range to paint inside one block, if this selection covers part
    /// of it: full blocks between the endpoints, byte ranges at the ends.
    /// `block_text` clamps the ends to the block's current length.
    pub fn range_in(&self, row: usize, key: u64, block_text: &str) -> Option<Range<usize>> {
        let (start, end) = self.ordered();
        let this = (row, key);
        if this < (start.row, start.key) || this > (end.row, end.key) {
            return None;
        }
        let lo = if this == (start.row, start.key) {
            start.offset.min(block_text.len())
        } else {
            0
        };
        let hi = if this == (end.row, end.key) {
            end.offset.min(block_text.len())
        } else {
            block_text.len()
        };
        if lo > hi {
            return None;
        }
        Some(lo..hi)
    }
}

/// The right-click menu opened over the transcript, anchored at the
/// pointer in window coordinates (the host draws it, like the sidebar's
/// menus). Selection lives here, not with the host: opening the menu is
/// what selects the word under the pointer, and running Copy reads the
/// same selection ⌘C does. `row` is the transcript row the right-click
/// landed on (a user prompt, for the host's row-level Edit prompt action);
/// `None` for right-clicks on unowned transcript space.
#[derive(Clone, Copy, Debug)]
pub struct TranscriptContextMenu {
    pub position: gpui::Point<gpui::Pixels>,
    pub row: Option<usize>,
}

/// Expansion, copy feedback and selection for a transcript. The host creates
/// one entity and passes it to [`view`]; it survives re-renders.
#[derive(Default)]
pub struct TranscriptState {
    expanded_tools: HashSet<String>,
    activity_open: HashMap<String, bool>,
    activity_earlier: HashSet<String>,
    expanded_thoughts: HashSet<String>,
    copied: HashMap<usize, u64>,
    /// The copied flash for fenced code blocks, keyed by `(row, block key)`
    /// so each card answers its own copy click rather than the whole row.
    code_copied: HashMap<(usize, u64), u64>,
    /// Generation of the transient "Copied" pill for a selection copy
    /// (⌘C or the right-click menu), which has no footer button to flash.
    selection_copied: Option<u64>,
    copied_generation: u64,
    context_menu: Option<TranscriptContextMenu>,
    selection: Option<TextSelection>,
    /// Whether a drag is in flight (the anchor is pinned, the head moves).
    dragging: bool,
    /// Every selectable block's current text, keyed by `(row, key)`, rebuilt
    /// each render so `selected_text` reads what is actually on screen.
    /// Shared through an `Rc` because the element tree is rebuilt every
    /// frame, like `virtual_rows`.
    block_texts: std::rc::Rc<std::cell::RefCell<HashMap<(usize, u64), String>>>,
    /// Set when the reader scrolls away from the newest activity; the host
    /// stops pulling the view back down until they return to the bottom.
    left_bottom: bool,
    /// The reader has deliberately left the bottom this session (a
    /// wheel gesture or a jump away). While set, a zero-scroll-range
    /// frame (bounds stale mid-reveal) must not silently re-follow:
    /// `note_zero_range_frame` is the only re-follow path and it
    /// refuses while this is set. Cleared when the reader returns to
    /// the end or the session changes (`clear`).
    left_intentionally: bool,
    /// Measured row heights, so rows far from the viewport can be swapped for
    /// empty space of exactly their height. Shared through an `Rc` because the
    /// element tree (and therefore any anchor inside it) is rebuilt every frame.
    virtual_rows: std::rc::Rc<std::cell::RefCell<VirtualRows>>,
    /// Markdown parses of hydrated rows, keyed by the row's content
    /// fingerprint: hydrate leaves `parsed` false, the view parses on
    /// first build and reuses the parse while the row is unchanged.
    /// Shared like `virtual_rows`. Streaming rows never enter it.
    /// Pruned against this frame's live row keys once clearly oversized
    /// (see `prune_parse_cache`), and cleared by [`Self::clear`] —
    /// without either, every reply ever displayed would accumulate for
    /// the app's lifetime.
    parsed_blocks: std::rc::Rc<std::cell::RefCell<HashMap<u64, Vec<Block>>>>,
    /// The layout the reader's scroll offset was last valid for, so a height
    /// change above the viewport can be scrolled away. Shared like
    /// `virtual_rows`.
    scroll_anchor: std::rc::Rc<std::cell::RefCell<Option<ScrollAnchorBaseline>>>,
    /// Each built turn's direct children (activity card, notices, answer),
    /// measured so a change inside the turn the reader is looking at can be
    /// scrolled away too. Keyed by the turn's first row; an entry is only
    /// trusted while its fingerprint and width match the unit it describes.
    turn_children: std::rc::Rc<std::cell::RefCell<HashMap<usize, TurnChildren>>>,
    /// Each built assistant row's direct children (Markdown blocks, footer),
    /// keyed by row index, for the same reason one level down.
    assistant_children: std::rc::Rc<std::cell::RefCell<HashMap<usize, AssistantChildren>>>,
    /// Wheel→frame stopwatch for the onset trace: stamped by the wheel handler,
    /// read by the next render. Only ever written when the trace is on.
    scroll_trace: std::rc::Rc<std::cell::Cell<Option<(std::time::Instant, f32)>>>,
    /// What a clicked link does. The host owns the act of opening — AppKit on
    /// macOS — so gpui-kit never links a process launcher of its own. `None`
    /// leaves links drawn but inert. URLs go here; local file paths do not
    /// (see `pending_open_file`).
    open_link: Option<LinkOpener>,
    /// A clicked local file (chip or file link), resolved against
    /// `link_base`, waiting for the host to drain it via
    /// [`Self::take_pending_open_file`]. Recording instead of opening keeps
    /// gpui-kit from deciding *where* a file opens: the host shows it in
    /// its own surface (the review pane) rather than the system default
    /// app. Shared through an `Rc` like the other frame state.
    pending_open_file: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    /// A user prompt row whose Edit action was requested (hover pencil or
    /// right-click menu), waiting for the host to drain it via
    /// [`Self::take_pending_edit_prompt`].
    pending_edit_prompt: std::rc::Rc<std::cell::RefCell<Option<usize>>>,
    /// The open chat's project folder, set by the host on session spawn.
    /// A relative chip (`dist/app.dmg`) names a file under it, so clicks
    /// join it there — the process cwd is the bundle's, not the project's.
    link_base: Option<std::path::PathBuf>,
}

/// What a clicked link does: the host opens it, gpui-kit never spawns a
/// process of its own.
type LinkOpener = std::sync::Arc<dyn Fn(&str) + 'static>;

/// Measured unit heights at a given content width.
///
/// A unit is one prompt bubble or one whole turn — the children the transcript
/// column is built from. Heights are keyed by a fingerprint of the unit's
/// content, not by index: rows are appended, removed and renumbered, and a
/// fingerprint keeps a height attached to what produced it. Two identical
/// units sharing one height is correct — same content at the same width.
#[derive(Default)]
pub(crate) struct VirtualRows {
    /// Content width the heights were measured at. A different width rewraps
    /// every row, so the whole cache goes.
    width: Option<f32>,
    heights: HashMap<u64, f32>,
    /// The host header's measured height (the older-history gate): it
    /// sits above the first unit, so predicted tops and build windows
    /// must start below it. `None` until a frame with a header lays out.
    header_height: Option<f32>,
}

impl VirtualRows {
    fn clear(&mut self) {
        self.width = None;
        self.heights.clear();
        self.header_height = None;
    }

    /// Records this frame's laid-out children, in unit order. When the
    /// column carries a host header, `children[0]` is the header and
    /// the units follow it — the header's height is kept separately
    /// and never recorded as a unit. Only units the frame actually built
    /// (`built`) are recorded: an unbuilt unit's child is a spacer whose
    /// placeholder height must never be recorded as its measurement, or
    /// the unit would count as measured and never build at all.
    fn record(
        &mut self,
        fingerprints: &[u64],
        children: &[gpui::Bounds<gpui::Pixels>],
        has_header: bool,
        built: &[bool],
    ) {
        let Some(width) = children
            .iter()
            .map(|bounds| f32::from(bounds.size.width))
            .reduce(f32::max)
        else {
            return;
        };
        if self.width.is_some_and(|known| (known - width).abs() > 0.5) {
            // A resize rewraps every row: these measurements are for the old
            // width and would misplace the spacers.
            self.heights.clear();
        }
        self.width = Some(width);
        let unit_children: &[gpui::Bounds<gpui::Pixels>] = if has_header {
            if let Some((header, rest)) = children.split_first() {
                self.header_height = Some(f32::from(header.size.height));
                rest
            } else {
                children
            }
        } else {
            children
        };
        for ((fingerprint, bounds), built) in
            fingerprints.iter().zip(unit_children).zip(built.iter())
        {
            if *built {
                self.heights
                    .insert(*fingerprint, f32::from(bounds.size.height));
            }
        }
        // A streaming reply changes its fingerprint on every flush, so heights
        // for text that no longer exists would pile up for the whole reply.
        // Anything not referenced by this frame is stale. Pruning only when the
        // map is clearly oversized keeps it off the steady-state path.
        if self.heights.len() > fingerprints.len() * 2 + 16 {
            let live: HashSet<u64> = fingerprints.iter().copied().collect();
            self.heights
                .retain(|fingerprint, _| live.contains(fingerprint));
        }
    }

    fn height(&self, fingerprint: u64) -> Option<f32> {
        self.heights.get(&fingerprint).copied()
    }
}

/// One built turn's direct children as last laid out: the activity card, the
/// notices and the answer. `tops` are measured from the first child's top, so
/// the anchor can tell how far the child under the reader's eye moved when a
/// sibling above it (the card, usually) grew or shrank.
#[derive(Clone, Default)]
pub(crate) struct TurnChildren {
    fingerprint: u64,
    width: f32,
    tops: Vec<f32>,
    heights: Vec<f32>,
    /// The assistant row behind each child, for children built from a row;
    /// `None` for the activity card.
    rows: Vec<Option<usize>>,
}

/// One built assistant row's direct children (Markdown blocks, then the
/// footer) as last laid out, tops measured from the first child's top.
#[derive(Clone, Default)]
pub(crate) struct AssistantChildren {
    fingerprint: u64,
    width: f32,
    tops: Vec<f32>,
    heights: Vec<f32>,
}

/// The layout the reader's offset was valid for: every unit's fingerprint in
/// order, and where the viewport's top line sat in it — which unit, which
/// child of that turn, and which block of that child's answer. A later frame
/// whose measured heights above that line differ compensates the offset by
/// the difference, so the text under the reader stays put.
#[derive(Clone)]
struct ScrollAnchorBaseline {
    fingerprints: Vec<u64>,
    /// The header height the predicted tops were computed with, so a
    /// delta against a baseline taken under a different header (gate
    /// appeared or vanished) is never applied.
    header_height: f32,
    anchor_unit: usize,
    anchor_top: f32,
    anchor_sub_idx: Option<usize>,
    anchor_sub_top: f32,
    anchor_sub_count: usize,
    anchor_block_idx: Option<usize>,
    /// The anchor block's top relative to the anchor unit's top, so the
    /// block-level delta replaces (never adds to) the sub-level one.
    anchor_block_top: f32,
}

/// Width and per-child tops/heights from one frame's laid-out children.
/// Bounds arrive in window coordinates (scroll offset already applied), so
/// only differences matter: tops are relative to the first child's top.
fn child_geometry(children: &[gpui::Bounds<gpui::Pixels>]) -> (f32, Vec<f32>, Vec<f32>) {
    let width = children
        .iter()
        .map(|bounds| f32::from(bounds.size.width))
        .reduce(f32::max)
        .unwrap_or(0.);
    let Some(first) = children.first() else {
        return (width, Vec::new(), Vec::new());
    };
    let base = f32::from(first.top());
    (
        width,
        children
            .iter()
            .map(|bounds| f32::from(bounds.top()) - base)
            .collect(),
        children
            .iter()
            .map(|bounds| f32::from(bounds.size.height))
            .collect(),
    )
}

/// The child whose span contains `offset` (measured from the first child's
/// top): the first child whose bottom lies below it.
fn containing_child(tops: &[f32], heights: &[f32], offset: f32) -> Option<usize> {
    tops.iter()
        .zip(heights)
        .position(|(top, height)| offset < top + height)
}

/// Whether a recorded child geometry was measured at the width the units are
/// currently measured at. A rewrap invalidates heights taken at another
/// width, exactly as it clears `VirtualRows`.
fn width_matches(current: Option<f32>, recorded: f32) -> bool {
    current.is_none_or(|width| (width - recorded).abs() <= 1.)
}

fn record_turn_children(
    map: &std::rc::Rc<std::cell::RefCell<HashMap<usize, TurnChildren>>>,
    start: usize,
    fingerprint: u64,
    child_rows: &[Option<usize>],
    children: &[gpui::Bounds<gpui::Pixels>],
) {
    if children.is_empty() {
        map.borrow_mut().remove(&start);
        return;
    }
    let (width, tops, heights) = child_geometry(children);
    let mut rows = child_rows.to_vec();
    rows.resize(children.len(), None);
    rows.truncate(children.len());
    map.borrow_mut().insert(
        start,
        TurnChildren {
            fingerprint,
            width,
            tops,
            heights,
            rows,
        },
    );
}

fn record_assistant_children(
    map: &std::rc::Rc<std::cell::RefCell<HashMap<usize, AssistantChildren>>>,
    row: usize,
    fingerprint: u64,
    children: &[gpui::Bounds<gpui::Pixels>],
) {
    if children.is_empty() {
        map.borrow_mut().remove(&row);
        return;
    }
    let (width, tops, heights) = child_geometry(children);
    map.borrow_mut().insert(
        row,
        AssistantChildren {
            fingerprint,
            width,
            tops,
            heights,
        },
    );
}

impl TranscriptState {
    /// Forget expansion and selection when the session changes.
    pub fn clear(&mut self) {
        self.expanded_tools.clear();
        self.activity_open.clear();
        self.activity_earlier.clear();
        self.expanded_thoughts.clear();
        self.copied.clear();
        self.code_copied.clear();
        self.selection_copied = None;
        self.context_menu = None;
        self.selection = None;
        self.dragging = false;
        self.block_texts.borrow_mut().clear();
        self.parsed_blocks.borrow_mut().clear();
        self.left_bottom = false;
        self.left_intentionally = false;
        self.virtual_rows.borrow_mut().clear();
        self.scroll_anchor.borrow_mut().take();
        self.turn_children.borrow_mut().clear();
        self.assistant_children.borrow_mut().clear();
        self.pending_open_file.borrow_mut().take();
        self.pending_edit_prompt.borrow_mut().take();
        self.link_base = None;
    }

    pub fn selection(&self) -> Option<&TextSelection> {
        self.selection.as_ref()
    }

    /// Sets what a clicked link does. Called once, by the host, at build time.
    /// It receives URLs; local files are recorded for
    /// [`Self::take_pending_open_file`] instead.
    pub fn on_open_link(&mut self, open: impl Fn(&str) + 'static) {
        self.open_link = Some(std::sync::Arc::new(open));
    }

    /// The local file the last chip/link click named, resolved against
    /// `link_base`, if the host has not drained it yet. Draining is the
    /// host's job (its `cx.observe` on this state, after the click handler
    /// notifies); a second click overwrites an undrained target.
    pub fn take_pending_open_file(&self) -> Option<String> {
        self.pending_open_file.borrow_mut().take()
    }

    /// The user prompt row whose Edit action was requested (the hover
    /// pencil or the right-click menu), if the host has not drained it yet.
    pub fn take_pending_edit_prompt(&self) -> Option<usize> {
        self.pending_edit_prompt.borrow_mut().take()
    }

    /// Records a hover-pencil click on user prompt `row` for the host's
    /// observer to drain; notifies so the observer runs.
    pub fn request_edit_prompt(&mut self, row: usize, cx: &mut Context<Self>) {
        *self.pending_edit_prompt.borrow_mut() = Some(row);
        cx.notify();
    }

    /// The folder relative file chips resolve against: the open chat's
    /// project. Set by the host when a session spawns; `clear` drops it.
    pub fn set_link_base(&mut self, base: Option<std::path::PathBuf>) {
        self.link_base = base;
    }

    /// A clicked link was confirmed (press and release in one range): URLs
    /// go to the host's opener; a local file is recorded for
    /// [`Self::take_pending_open_file`] so the host can show it in its own
    /// surface. The markers for stored image content (`image:…`) name no
    /// file, so they are not openable and are dropped here. A relative file
    /// path joins the session's project folder first; URLs and absolute
    /// paths pass through untouched.
    pub fn open_link(&self, target: &str) {
        if target.starts_with("image:") {
            return;
        }
        let path = std::path::Path::new(target);
        let is_url = target.contains("://");
        let resolved = match (&self.link_base, path.is_absolute()) {
            (Some(base), false) if !is_url => base.join(path).to_string_lossy().into_owned(),
            _ => target.to_string(),
        };
        if is_url {
            if let Some(open) = &self.open_link {
                open(&resolved);
            }
        } else {
            *self.pending_open_file.borrow_mut() = Some(resolved);
        }
    }

    /// The shared registry of this frame's block texts, handed to the
    /// render so every selectable block records itself as it is built.
    pub fn block_texts(&self) -> std::rc::Rc<std::cell::RefCell<HashMap<(usize, u64), String>>> {
        self.block_texts.clone()
    }

    /// The selected text, read from the blocks as they were last rendered —
    /// exactly what is highlighted, never a snapshot taken at drag time.
    /// `None` while a drag is in flight (no settled range yet), when the
    /// selection was deliberately invalidated by a rewrite under it, or
    /// when an endpoint's block is off screen and unregistered.
    pub fn selected_text(&self) -> Option<String> {
        if self.dragging {
            return None;
        }
        let selection = self.selection.as_ref()?;
        if selection.is_empty() {
            return None;
        }
        let blocks = self.block_texts.borrow();
        self.selection_text_in(&blocks)
    }

    /// The painted selection's text against a block registry: endpoint
    /// blocks must still carry the text they were taken from (prefix
    /// check), every block in between must be registered, and the ranges
    /// are clamped to what those blocks hold now.
    fn selection_text_in(&self, blocks: &HashMap<(usize, u64), String>) -> Option<String> {
        let selection = self.selection.as_ref()?;
        let (start, end) = selection.ordered();
        let anchor_text = blocks.get(&(selection.anchor.row, selection.anchor.key))?;
        let head_text = blocks.get(&(selection.head.row, selection.head.key))?;
        if !TextSelection::endpoint_matches(&selection.anchor, &selection.anchor_text, anchor_text)
            || !TextSelection::endpoint_matches(&selection.head, &selection.head_text, head_text)
        {
            return None;
        }
        let mut keys: Vec<(usize, u64)> = blocks.keys().copied().collect();
        keys.sort_unstable();
        let mut out = String::new();
        for key in keys
            .iter()
            .filter(|key| **key >= (start.row, start.key) && **key <= (end.row, end.key))
        {
            let text = &blocks[key];
            let range = selection.range_in(key.0, key.1, text)?;
            out.push_str(text.get(range)?);
            out.push('\n');
        }
        let trimmed = out.trim_end_matches('\n');
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// Whether the live selection still paints against this registry.
    /// Used by the render to retire a selection whose endpoint block was
    /// rewritten under it — visibly cleared, never silently stale.
    fn selection_valid(&self, blocks: &HashMap<(usize, u64), String>) -> bool {
        self.selection_text_in(blocks).is_some() || self.dragging
    }

    /// Rebuilds the block registry for a new frame and clips a selection
    /// to the range the new texts still support. Called at the top of
    /// `view`, where the state is borrowed mutably. While a drag is in
    /// flight nothing is retired: the head is still moving, and the guard
    /// re-checks at drop.
    pub(crate) fn refresh_blocks(&mut self, render: &HashMap<(usize, u64), String>) {
        *self.block_texts.borrow_mut() = render.clone();
        if !self.dragging && self.selection.is_some() {
            self.clip_selection_to(render);
        }
    }

    /// Keeps the live selection inside the blocks `render` still carries,
    /// clipping an endpoint that scrolled (or was rebuilt) out down to
    /// the nearest surviving block instead of retiring the whole
    /// selection. This is what makes Select All survive a scroll: its
    /// endpoints are the outermost built rows — the first to leave the
    /// render window — so retiring on a missing endpoint killed the
    /// selection on the first scroll. A selection whose endpoints were
    /// *rewritten* (the prefix check fails) or whose clipped range is
    /// empty is still retired deliberately, exactly as before.
    ///
    /// `render` is the same map `block_texts` now holds, passed because
    /// the caller already built it.
    fn clip_selection_to(&mut self, render: &HashMap<(usize, u64), String>) {
        let Some(selection) = self.selection.clone() else {
            return;
        };
        // In ordered space throughout: `start` is the earlier endpoint,
        // `end` the later, whichever of anchor/head each one is. A
        // backwards drag (anchor after head) folds the clipped endpoints
        // back into anchor/head at the end, so the range can never invert.
        let anchor_is_start = selection.anchor <= selection.head;
        let (start, end, start_text, end_text) = if anchor_is_start {
            (
                selection.anchor,
                selection.head,
                selection.anchor_text.clone(),
                selection.head_text.clone(),
            )
        } else {
            (
                selection.head,
                selection.anchor,
                selection.head_text.clone(),
                selection.anchor_text.clone(),
            )
        };
        // An endpoint stands only while its block is built now and still
        // carries the taken text as a prefix. A block that is built but
        // rewritten retires the selection outright — that is the
        // deliberate invalidation, not a scroll artifact.
        let stands =
            |point: &SelectionPoint, taken: &str, render: &HashMap<(usize, u64), String>| {
                render
                    .get(&(point.row, point.key))
                    .is_some_and(|text| TextSelection::endpoint_matches(point, taken, text))
            };
        let start_block = (start.row, start.key);
        let end_block = (end.row, end.key);
        if (render.contains_key(&start_block) && !stands(&start, &start_text, render))
            || (render.contains_key(&end_block) && !stands(&end, &end_text, render))
        {
            self.selection = None;
            return;
        }
        let start_stands = stands(&start, &start_text, render);
        let end_stands = stands(&end, &end_text, render);
        if start_stands && end_stands {
            // Both endpoints still stand; the middle blocks are the
            // registry's business (a dropped middle block reads as a
            // gap in ⌘C but does not retire the selection).
            return;
        }
        // Clip the missing end(s) to the nearest built block inside the
        // surviving range: the start end takes the first built block at
        // or after it, the end end the last at or before it. A surviving
        // opposite endpoint bounds the search only as the far end of the
        // range — never by its own block key alone.
        // The search runs over the original ordered range, so a surviving
        // start still clips a missing end down to the last built block
        // before it (and the first built block at-or-after a missing
        // start). A surviving start_block equal to `lo` is fine — the
        // first key found at-or-after it is itself.
        let lo = (start.row, start.key);
        let hi = (end.row, end.key);
        let mut keys: Vec<(usize, u64)> = render.keys().copied().collect();
        keys.sort_unstable();
        let first_key = keys.iter().copied().find(|key| *key >= lo && *key <= hi);
        let last_key = keys
            .iter()
            .copied()
            .rev()
            .find(|key| *key >= lo && *key <= hi);
        let (Some(first_key), Some(last_key)) = (first_key, last_key) else {
            self.selection = None;
            return;
        };
        // A clipped end takes its surviving block's whole text as the
        // taken text, so the prefix guard keeps comparing against that
        // block (and an append-only growth still keeps it valid).
        let new_start = if start_stands {
            start
        } else {
            SelectionPoint {
                row: first_key.0,
                key: first_key.1,
                offset: 0,
            }
        };
        let new_start_text = if start_stands {
            start_text
        } else {
            render[&first_key].clone()
        };
        let new_end = if end_stands {
            end
        } else {
            SelectionPoint {
                row: last_key.0,
                key: last_key.1,
                offset: render[&last_key].len(),
            }
        };
        let new_end_text = if end_stands {
            end_text
        } else {
            render[&last_key].clone()
        };
        if new_start >= new_end {
            self.selection = None;
            return;
        }
        // Fold back: the start end belongs to whichever of anchor/head
        // was the earlier endpoint when the drag began.
        self.selection = Some(if anchor_is_start {
            TextSelection {
                anchor: new_start,
                head: new_end,
                anchor_text: new_start_text,
                head_text: new_end_text,
            }
        } else {
            TextSelection {
                anchor: new_end,
                head: new_start,
                anchor_text: new_end_text,
                head_text: new_start_text,
            }
        });
    }

    /// The current text of one endpoint's block, from the registry.
    fn trace_now(&self, point: SelectionPoint) -> Option<String> {
        self.block_texts
            .borrow()
            .get(&(point.row, point.key))
            .cloned()
    }

    pub fn is_copied(&self, row: usize) -> bool {
        self.copied.contains_key(&row)
    }

    /// Whether the view should keep showing the newest activity.
    pub fn following(&self) -> bool {
        !self.left_bottom
    }

    pub fn set_following(&mut self, follow: bool, cx: &mut Context<Self>) {
        if self.left_bottom == follow {
            self.left_bottom = !follow;
            cx.notify();
        }
        // An explicit return to the end (wheel landing at the end,
        // Jump to latest, spawn) clears the deliberate-leave memory;
        // an explicit leave sets it — this is the reader's intent,
        // which zero-range frames must not override.
        self.left_intentionally = !follow;
    }

    /// The host reports a frame whose scroll range read as empty
    /// (`max_offset <= 1px`). With no range there is nowhere to be
    /// but the end, so an empty transcript re-follows — but if the
    /// reader deliberately left the bottom this session, a stale
    /// zero range mid-reveal must not cancel their swipe. The host
    /// calls this instead of flipping `following` itself.
    pub fn note_zero_range_frame(&mut self, zero_range: bool, cx: &mut Context<Self>) {
        if zero_range && !self.left_intentionally {
            self.set_following(true, cx);
        }
    }

    /// Copies the row's selected text when the selection lives in it,
    /// otherwise the whole reply, then shows a check on the button.
    pub fn copy(&mut self, row: usize, whole: String, cx: &mut Context<Self>) {
        let text = {
            let blocks = self.block_texts.borrow();
            self.selection_text_in(&blocks)
                .filter(|_| {
                    self.selection.as_ref().is_some_and(|selection| {
                        let (start, end) = selection.ordered();
                        row >= start.row && row <= end.row
                    })
                })
                .unwrap_or(whole)
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));

        let generation = {
            let generation = self.copied.entry(row).or_insert(0);
            *generation += 1;
            *generation
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let timer = cx
                .background_executor()
                .timer(Duration::from_millis(COPIED_MS));
            timer.await;
            let _ = this.update(cx, |state, cx| {
                if state.copied.get(&row) == Some(&generation) {
                    state.copied.remove(&row);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Whether the "Copied" pill for a selection copy is showing.
    pub fn selection_copied(&self) -> bool {
        self.selection_copied.is_some()
    }

    /// Copies one fenced code block's text to the clipboard and flashes that
    /// card's copy icon as a checkmark for `COPIED_MS`. The key is the
    /// block's row-local header key, so two code blocks in one reply flash
    /// independently.
    pub fn copy_code(&mut self, row: usize, key: u64, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let generation = {
            let generation = self.code_copied.entry((row, key)).or_insert(0);
            *generation += 1;
            *generation
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let timer = cx
                .background_executor()
                .timer(Duration::from_millis(COPIED_MS));
            timer.await;
            let _ = this.update(cx, |state, cx| {
                if state.code_copied.get(&(row, key)) == Some(&generation) {
                    state.code_copied.remove(&(row, key));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Whether a code block's copy icon is showing its copied checkmark.
    pub fn code_copied(&self, row: usize, key: u64) -> bool {
        self.code_copied.contains_key(&(row, key))
    }

    /// The open right-click menu, if any.
    pub fn context_menu(&self) -> Option<&TranscriptContextMenu> {
        self.context_menu.as_ref()
    }

    /// Whether Select All has anything to select: the blocks the last
    /// render built (the viewport plus overscan, not rows spacerized
    /// off screen — those have no text registered to paint or copy).
    pub fn can_select_all(&self) -> bool {
        !self.block_texts.borrow().is_empty()
    }

    /// Copies the current selection to the clipboard and flashes the
    /// "Copied" pill, so ⌘C and the right-click menu both answer visibly
    /// instead of copying in silence. Returns whether anything copied.
    pub fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selected_text() else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.context_menu = None;
        self.copied_generation += 1;
        let generation = self.copied_generation;
        self.selection_copied = Some(generation);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let timer = cx
                .background_executor()
                .timer(Duration::from_millis(COPIED_MS));
            timer.await;
            let _ = this.update(cx, |state, cx| {
                if state.selection_copied == Some(generation) {
                    state.selection_copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
        true
    }

    /// Opens the right-click menu over a text block, the way normal text
    /// does: a right-click inside the selection keeps it, a right-click
    /// elsewhere selects the word under the pointer (nothing, on
    /// whitespace, so Copy opens disabled). `viewport` clamps the menu
    /// on screen; the panel is the shell menu's 210 px wide, two entries.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_context_menu(
        &mut self,
        row: usize,
        key: u64,
        offset: usize,
        text: String,
        position: gpui::Point<gpui::Pixels>,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.block_texts
            .borrow_mut()
            .insert((row, key), text.clone());
        let inside_selection = self.selection.as_ref().is_some_and(|selection| {
            !selection.is_empty()
                && selection
                    .range_in(row, key, &text)
                    .is_some_and(|range| range.contains(&offset))
                && TextSelection::endpoint_matches(&selection.anchor, &selection.anchor_text, &text)
                && TextSelection::endpoint_matches(&selection.head, &selection.head_text, &text)
        });
        if inside_selection {
            self.dragging = false;
        } else if let Some(range) = word_range_at(&text, offset) {
            let anchor = SelectionPoint {
                row,
                key,
                offset: range.start,
            };
            let head = SelectionPoint {
                row,
                key,
                offset: range.end,
            };
            self.selection = Some(TextSelection {
                anchor,
                head,
                anchor_text: text.clone(),
                head_text: text,
            });
            self.dragging = false;
        } else {
            self.selection = None;
            self.dragging = false;
        }
        self.context_menu = Some(TranscriptContextMenu {
            position: clamped_menu_position(position, viewport),
            row: Some(row),
        });
        cx.notify();
    }

    /// Opens the right-click menu over transcript space that is not a
    /// text block (padding, a card header): the selection stands as it
    /// is, so Copy copies it if there is one.
    pub(crate) fn open_context_menu_here(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(TranscriptContextMenu {
            position: clamped_menu_position(position, viewport),
            row: None,
        });
        cx.notify();
    }

    /// Opens the right-click menu over a user prompt's bubble, off its text
    /// blocks (padding, chips): the selection stands and the menu carries
    /// the row, so the host can offer row-level actions like Edit prompt.
    pub(crate) fn open_row_context_menu(
        &mut self,
        row: usize,
        position: gpui::Point<gpui::Pixels>,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(TranscriptContextMenu {
            position: clamped_menu_position(position, viewport),
            row: Some(row),
        });
        cx.notify();
    }

    pub fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Runs a menu entry and closes the menu: `copy` copies the selection
    /// (with the pill), `select-all` selects every registered block,
    /// `edit-prompt` hands the menu's row to the host via
    /// [`Self::take_pending_edit_prompt`].
    pub fn finish_context_menu(&mut self, id: &str, cx: &mut Context<Self>) {
        let row = self.context_menu.take().and_then(|menu| menu.row);
        match id {
            "copy" => {
                self.copy_selection(cx);
            }
            "select-all" => self.select_all(cx),
            "edit-prompt" => {
                if let Some(row) = row {
                    *self.pending_edit_prompt.borrow_mut() = Some(row);
                }
                cx.notify();
            }
            _ => cx.notify(),
        }
    }

    /// Selects every block the last render registered, first byte to
    /// last. Blocks spacerized off screen are not registered, so this
    /// covers what is built around the viewport (see [`Self::can_select_all`]).
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let (first, last) = {
            let blocks = self.block_texts.borrow();
            let Some(first) = blocks.keys().min().copied() else {
                return;
            };
            let Some(last) = blocks.keys().max().copied() else {
                return;
            };
            (
                (first, blocks[&first].clone()),
                (last, blocks[&last].clone()),
            )
        };
        self.selection = Some(TextSelection {
            anchor: SelectionPoint {
                row: first.0.0,
                key: first.0.1,
                offset: 0,
            },
            head: SelectionPoint {
                row: last.0.0,
                key: last.0.1,
                offset: last.1.len(),
            },
            anchor_text: first.1,
            head_text: last.1,
        });
        self.dragging = false;
        cx.notify();
    }

    fn select_from(&mut self, row: usize, key: u64, offset: usize, text: String) {
        let point = SelectionPoint { row, key, offset };
        self.selection = Some(TextSelection {
            anchor: point,
            head: point,
            anchor_text: text.clone(),
            head_text: text.clone(),
        });
        self.dragging = true;
        self.block_texts.borrow_mut().insert((row, key), text);
    }

    /// Extends the drag into the block under the cursor. The block's own
    /// identity travels with the move — an offset from any other block is
    /// ignored — and the head's taken text refreshes from that block, so a
    /// cross-block drag paints and copies exactly what was dragged over.
    fn select_to(&mut self, row: usize, key: u64, offset: usize, text: &str) {
        let Some(selection) = self.selection.as_mut() else {
            return;
        };
        if !self.dragging {
            return;
        }
        let anchor = selection.anchor;
        selection.head = SelectionPoint { row, key, offset };
        selection.head_text = text.to_string();
        self.block_texts
            .borrow_mut()
            .insert((row, key), text.to_string());
        // The anchor's block may have scrolled the registry clean; refresh
        // its taken text from the registry when present so the guard keeps
        // comparing against what the block holds now.
        if let Some(current) = self.trace_now(anchor)
            && let Some(selection) = self.selection.as_mut()
        {
            selection.anchor_text = current;
        }
    }

    fn end_selection(&mut self) {
        self.dragging = false;
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.is_empty())
        {
            self.selection = None;
        } else if !self.selection_valid(&self.block_texts.borrow()) {
            // The drag ended on text a rewrite has already replaced:
            // retire it visibly instead of leaving a stale highlight.
            self.selection = None;
        }
    }

    pub(crate) fn begin_selection(
        &mut self,
        row: usize,
        key: u64,
        offset: usize,
        text: String,
        cx: &mut Context<Self>,
    ) {
        self.select_from(row, key, offset, text);
        cx.notify();
    }

    pub(crate) fn extend_selection(
        &mut self,
        row: usize,
        key: u64,
        offset: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        // A pointer move that lands on the same character changes nothing the
        // reader can see, and every notify rebuilds the whole transcript — at
        // the 250-message history cap that is most of a frame. A drag that is
        // holding still, or jittering within one glyph, must not repaint.
        let before = self.selection.as_ref().map(|selection| selection.head);
        self.select_to(row, key, offset, text);
        let after = self.selection.as_ref().map(|selection| selection.head);
        if after != before {
            cx.notify();
        }
    }

    pub(crate) fn finish_selection(&mut self, cx: &mut Context<Self>) {
        self.end_selection();
        cx.notify();
    }

    fn toggle_tool(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.expanded_tools.remove(&id) {
            self.expanded_tools.insert(id);
        }
        cx.notify();
    }

    fn set_activity_open(&mut self, key: String, open: bool, cx: &mut Context<Self>) {
        self.activity_open.insert(key, open);
        cx.notify();
    }

    fn show_activity_earlier(&mut self, key: String, cx: &mut Context<Self>) {
        self.activity_earlier.insert(key);
        cx.notify();
    }

    fn set_thought_open(&mut self, key: String, open: bool, cx: &mut Context<Self>) {
        if open {
            self.expanded_thoughts.insert(key);
        } else {
            self.expanded_thoughts.remove(&key);
        }
        cx.notify();
    }
}

/// What the render functions share: the state entity, the selection key
/// counter, the active selection and the host context.
struct Ctx<'s, 'a, 'b, Host: 'static> {
    state: &'s Entity<TranscriptState>,
    focus: gpui::FocusHandle,
    selection: Option<TextSelection>,
    /// The hydrated-row parse cache (see `TranscriptState::parsed_blocks`).
    parsed_blocks: std::rc::Rc<std::cell::RefCell<HashMap<u64, Vec<Block>>>>,
    /// This frame's block-text registry, shared so every selectable block
    /// records itself while it renders.
    block_texts: std::rc::Rc<std::cell::RefCell<HashMap<(usize, u64), String>>>,
    /// Measured turn/assistant children for the scroll anchor, shared so each
    /// built turn and answer records itself while it renders.
    turn_children: std::rc::Rc<std::cell::RefCell<HashMap<usize, TurnChildren>>>,
    assistant_children: std::rc::Rc<std::cell::RefCell<HashMap<usize, AssistantChildren>>>,
    /// The fingerprint of the unit currently being built, stamped into the
    /// child measurements it records.
    unit_fingerprint: u64,
    /// Whether stored user prompts may offer the hover pencil (the host
    /// turns this off while busy, on Command Code chats, and so on).
    prompt_rewind: bool,
    cx: &'b mut Context<'a, Host>,
}

impl<Host: 'static> Ctx<'_, '_, '_, Host> {
    fn copied(&self, row: usize) -> bool {
        self.state.read(self.cx).is_copied(row)
    }

    /// The blocks to draw for one assistant row. A row the host already
    /// parsed (`parsed`, which includes every streaming row) draws
    /// as-is. A hydrated row (`parsed` false) parses here, on first
    /// build, and the parse is cached by the row's content fingerprint
    /// — the same key the height cache uses — so scrolling reuses it
    /// and an edit (new fingerprint) re-parses. Pruned like the height
    /// cache: only when clearly oversized, against this frame's units
    /// (`prune_parse_cache`).
    fn row_blocks(&self, row: usize, text: &str, blocks: &[Block], parsed: bool) -> Vec<Block> {
        if parsed {
            return blocks.to_vec();
        }
        let key = row_fingerprint(row, text, blocks);
        let mut cache = self.parsed_blocks.borrow_mut();
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
        let parsed_blocks = crate::markdown::parse(text);
        cache.insert(key, parsed_blocks.clone());
        parsed_blocks
    }
}

/// The parse-cache keys this frame's rows reference: one
/// [`row_fingerprint`] per hydrated (`parsed: false`) assistant row.
/// The prune retains against these — the cache's own domain. (Unit
/// fingerprints hash the whole row plus expansion state and can never
/// equal a row-text hash; retaining against them wiped the cache.
/// Follow-up, 2026-12-15.)
fn live_parse_keys(rows: &[Row], _state: &TranscriptState) -> Vec<u64> {
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| match row {
            Row::Assistant {
                text,
                parsed: false,
                ..
            } => Some(row_fingerprint(index, text, &[])),
            _ => None,
        })
        .collect()
}

/// Drops parse-cache entries this frame no longer references, once the
/// cache is clearly oversized — the same discipline the height cache
/// applies (`VirtualRows::record`). The survivors are the hydrated
/// rows of the session currently on screen; a pruned row simply
/// re-parses on its next build. Called deferred from `view`, where the
/// state entity can be mutated.
pub(crate) fn prune_parse_cache(cache: &mut HashMap<u64, Vec<Block>>, live_keys: &[u64]) {
    if cache.len() > live_keys.len() * 2 + 16 {
        let live: HashSet<u64> = live_keys.iter().copied().collect();
        cache.retain(|key, _| live.contains(key));
    }
}

/// One assistant row's content fingerprint, for the parse cache: the
/// text alone decides the parse, so identical replies share an entry.
fn row_fingerprint(_row: usize, text: &str, _blocks: &[Block]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    1u8.hash(&mut hasher);
    text.hash(&mut hasher);
    hasher.finish()
}

#[allow(clippy::too_many_arguments)]
/// As [`view_with_prompt_rewind`], without the prompt-rewind affordance.
pub fn view<Host: 'static>(
    rows: &[Row],
    scroll: &ScrollHandle,
    state: &Entity<TranscriptState>,
    empty: Option<AnyElement>,
    header: Option<AnyElement>,
    focus: &gpui::FocusHandle,
    busy: bool,
    theme: &Theme,
    cx: &mut Context<Host>,
) -> impl IntoElement {
    view_with_prompt_rewind(
        rows, scroll, state, empty, header, focus, busy, false, theme, cx,
    )
}

/// The transcript view. `prompt_rewind` switches on the hover pencil on
/// stored user prompts (the host passes its own eligibility flag — pi chat,
/// idle, child alive; the view still checks each row is a persisted prompt
/// with text). The pencil records its row for the host to drain
/// ([`TranscriptState::take_pending_edit_prompt`]).
#[allow(clippy::too_many_arguments)]
pub fn view_with_prompt_rewind<Host: 'static>(
    rows: &[Row],
    scroll: &ScrollHandle,
    state: &Entity<TranscriptState>,
    empty: Option<AnyElement>,
    header: Option<AnyElement>,
    focus: &gpui::FocusHandle,
    busy: bool,
    prompt_rewind: bool,
    theme: &Theme,
    cx: &mut Context<Host>,
) -> impl IntoElement {
    let selection = state.read(cx).selection.clone();
    // The scroll handle applies this at prepaint, after this frame has laid
    // out, so a new row cannot be painted below the fold while following.
    //
    // `PI_MVP_TRACE=scroll` reports the wait between the reader's wheel and the
    // frame that first showed motion — the onset latency, which scrolling
    // smoothness does not measure.
    if trace_scroll_on() {
        let trace = state.read(cx).scroll_trace.clone();
        if let Some((at, before)) = trace.take() {
            let now = f32::from(scroll.offset().y);
            eprintln!(
                "[scroll] wheel->frame {:.1} ms  moved {:+.1} px  (offset {:?} -> {now:?}, max {:?})",
                at.elapsed().as_secs_f64() * 1000.,
                now - before,
                before,
                scroll.max_offset().height,
            );
        }
    }
    let following = state.read(cx).following();
    if following {
        scroll.scroll_to_bottom();
    }
    // The virtualization plan is computed before `cx` is borrowed by `ctx`.
    // Every unit is built until it has been measured once; after that, units
    // outside the viewport (plus overscan) become empty space of exactly their
    // measured height, so the layout — and the scroll maximum — is unchanged.
    let units = units(rows, busy);
    let (virtual_rows, fingerprints, flags, heights, measuring) = {
        let state_ref = state.read(cx);
        let fingerprints: Vec<u64> = units
            .iter()
            .map(|unit| fingerprint(*unit, rows, state_ref))
            .collect();
        let virtual_rows = state_ref.virtual_rows.clone();
        let heights: Vec<Option<f32>> = {
            let measured = virtual_rows.borrow();
            fingerprints
                .iter()
                .map(|print| measured.height(*print))
                .collect()
        };
        let header_height = virtual_rows.borrow().header_height.unwrap_or(0.);
        let mut offset_y = f32::from(scroll.offset().y);
        let viewport_height = f32::from(scroll.bounds().size.height);
        {
            let anchor = state_ref.scroll_anchor.clone();
            if following || units.is_empty() {
                // Pinning to the bottom (or an empty transcript) has no
                // reader position to preserve.
                anchor.borrow_mut().take();
            } else if viewport_height > 0. {
                // Scroll anchoring: when measured heights above the
                // viewport's top line changed since the baseline layout (a
                // resize rewrap, a card expanding above the reader, history
                // arriving above), shift the offset by the same delta so
                // the text under the reader stays put. While following,
                // pinning to the bottom is the correct answer instead.
                let virtual_width = virtual_rows.borrow().width;
                let turn_children = state_ref.turn_children.borrow();
                let assistant_children = state_ref.assistant_children.borrow();
                let mut anchor = anchor.borrow_mut();
                let viewport_top = -offset_y;
                let mut adopted = None;
                let mut delta = 0.;
                if let Some(baseline) = anchor.as_ref()
                    && let Some(moved) = anchor_delta(
                        baseline,
                        &units,
                        &fingerprints,
                        &heights,
                        &turn_children,
                        &assistant_children,
                        virtual_width,
                        header_height,
                    )
                    && let Some(next) = adopt_anchor_baseline(
                        &units,
                        &fingerprints,
                        &heights,
                        viewport_top + moved,
                        &turn_children,
                        &assistant_children,
                        virtual_width,
                        header_height,
                    )
                {
                    adopted = Some(next);
                    delta = moved;
                }
                if adopted.is_none() && anchor.is_none() {
                    adopted = adopt_anchor_baseline(
                        &units,
                        &fingerprints,
                        &heights,
                        viewport_top,
                        &turn_children,
                        &assistant_children,
                        virtual_width,
                        header_height,
                    );
                }
                if delta.abs() > 0.01 {
                    offset_y -= delta;
                    scroll.set_offset(gpui::point(px(0.), px(offset_y)));
                }
                if let Some(next) = adopted {
                    *anchor = Some(next);
                }
            }
        }
        let (flags, measuring) = {
            let measured = virtual_rows.borrow();
            build_flags(
                &units,
                rows,
                state_ref,
                &measured,
                offset_y,
                viewport_height,
            )
        };
        (virtual_rows, fingerprints, flags, heights, measuring)
    };

    // This frame's block registry: every selectable block records itself
    // here as it renders. At the end of the view it replaces last frame's
    // registry in the state, and a selection the new texts no longer
    // support is retired before the next frame can paint or copy it.
    let next_blocks: std::rc::Rc<std::cell::RefCell<HashMap<(usize, u64), String>>> =
        std::rc::Rc::new(std::cell::RefCell::new(HashMap::new()));

    let mut ctx = Ctx {
        state,
        focus: focus.clone(),
        selection,
        parsed_blocks: state.read(cx).parsed_blocks.clone(),
        block_texts: next_blocks.clone(),
        turn_children: state.read(cx).turn_children.clone(),
        assistant_children: state.read(cx).assistant_children.clone(),
        unit_fingerprint: 0,
        prompt_rewind,
        cx,
    };

    // Plain block, not a flex column: a flex column here lets the scroll
    // viewport's available height size the turns, and their content is then
    // clipped a few rows short of the scroll maximum.
    let mut column = div()
        .w_full()
        .max_w(px(780.))
        .px(px(22.))
        .pt(px(COLUMN_TOP))
        .pb(px(48.));

    if rows.is_empty() {
        if let Some(empty) = empty {
            column = column.child(empty);
        }
    } else {
        // The host's older-history gate (PiChamber's fold shape): sits
        // above the first unit, outside the virtualization plan, so a
        // reveal prepends units below it and the scroll anchor holds
        // the reader's place.
        let has_header = header.is_some();
        if let Some(header) = header {
            column = column.child(header);
        }
        // Each turn's final reply owns its stats line, the way PieCode's
        // response footer does. Every turn keeps the figures it was answered
        // with, not just the newest one.
        let stats_rows = turn_footer_rows(rows);

        for (index, unit) in units.iter().enumerate() {
            if !flags[index] {
                // Out of view: hold its place without building it.
                column = column.child(div().h(px(heights[index].unwrap_or(0.))));
                continue;
            }
            ctx.unit_fingerprint = fingerprints[index];
            column = column.child(match *unit {
                Unit::Prompt { row } => div().pb(px(14.)).child(row_view(
                    &mut ctx,
                    &rows[row],
                    row,
                    stats_rows.contains(&row),
                    theme,
                )),
                Unit::Turn { start, end, live } => div().pb(px(14.)).child(turn_view(
                    &mut ctx,
                    rows,
                    start..end,
                    live,
                    &stats_rows,
                    theme,
                )),
            });
        }

        // Record what actually laid out, so the next frame can spacerize
        // whatever is out of view. The header (when present) is the
        // column's first child and must not be recorded as a unit. Only
        // built units are recorded (see `VirtualRows::record`).
        let record_prints = fingerprints.clone();
        let record_built = flags.clone();
        column = column.on_children_prepainted(move |children, _window, _cx| {
            virtual_rows
                .borrow_mut()
                .record(&record_prints, &children, has_header, &record_built);
        });
    }

    // Swap this frame's block registry into the state and retire a
    // selection the new texts no longer support. Deferred: the state
    // entity cannot be mutated mid-render. The parse cache is pruned in
    // the same pass, against this frame's live parse keys (the cache's
    // own row-text domain, not the unit fingerprints).
    {
        let state_entity = state.clone();
        let rendered = next_blocks.borrow().clone();
        let live_keys = live_parse_keys(rows, state.read(cx));
        let host_id = cx.entity_id();
        cx.defer(move |cx| {
            state_entity.update(cx, |state, _cx| {
                state.refresh_blocks(&rendered);
                prune_parse_cache(&mut state.parsed_blocks.borrow_mut(), &live_keys);
            });
            // Measuring a fresh transcript takes several budgeted frames;
            // schedule the next one so it proceeds without waiting for input.
            if measuring {
                cx.notify(host_id);
            }
        });
    }

    // A plain block, not a flex column: a flex-column scroll container gives
    // its content a definite height, and the rows are then sized against a
    // stale column height. That hid the end of the newest reply below the
    // fold, more so the taller the window.
    let show_copied = state.read(cx).selection_copied();
    let scroll_view = div()
        .id("transcript")
        .flex_1()
        .w_full()
        .min_h(px(0.))
        .key_context("Transcript")
        .track_focus(focus)
        .overflow_y_scroll()
        .track_scroll(scroll)
        .on_mouse_down(gpui::MouseButton::Right, {
            let state = state.clone();
            move |event: &gpui::MouseDownEvent, window, cx| {
                // Right-clicks on a text block stop propagation and
                // open the menu there (word selection included); this
                // is the fallback for the rest of the transcript.
                let viewport = window.viewport_size();
                let position = event.position;
                state.update(cx, |state, cx| {
                    state.open_context_menu_here(position, viewport, cx)
                });
            }
        })
        .on_scroll_wheel({
            let scroll = scroll.clone();
            let state = state.clone();
            let trace = state.read(cx).scroll_trace.clone();
            move |event: &gpui::ScrollWheelEvent, window, cx| {
                // Stamp the wait: the next render reports how long the reader's
                // motion took to become a frame, and how far the offset moved.
                if trace_scroll_on() && trace.get().is_none() {
                    trace.set(Some((
                        std::time::Instant::now(),
                        f32::from(scroll.offset().y),
                    )));
                }
                // A gesture toward older rows is the reader taking the view.
                // Stop following *now*, in the handler: a record batch landing
                // in the same frame must not pin the transcript back to the
                // bottom and cancel the swipe before it is seen.
                let delta = event.delta.pixel_delta(window.line_height());
                if delta.y > px(0.) {
                    state.update(cx, |state, cx| state.set_following(false, cx));
                }
                // A downward step that lands at the end resumes following.
                // An upward step never does, whatever band the offset is in:
                // deciding from position alone pinned each small trackpad
                // step back to the bottom (the 24 px at-bottom band), so a
                // swipe made of many small deltas never accumulated and the
                // transcript felt unresponsive to scrolling.
                let scroll = scroll.clone();
                let state = state.clone();
                cx.defer(move |cx| {
                    if delta.y < px(0.) {
                        let max = scroll.max_offset().height;
                        let at_end = at_bottom(scroll.offset().y, max);
                        state.update(cx, |state, cx| state.set_following(at_end, cx));
                    }
                });
            }
        })
        .child(div().w_full().flex().justify_center().child(column));

    // The relative wrapper is only the pill's anchor: the scroll view
    // keeps its own plain-block sizing inside, never a flex column.
    let mut wrapped = div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .child(scroll_view);
    if show_copied {
        // Above the host's "Jump to latest" pill (bottom 12), so the two
        // never land on each other.
        wrapped = wrapped.child(
            div()
                .id("transcript-copied")
                .debug_selector(|| "transcript-copied".to_string())
                .absolute()
                .bottom(px(48.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(10.))
                        .py(px(5.))
                        .rounded_full()
                        .bg(theme.surface)
                        .border_1()
                        .border_color(theme.border)
                        .shadow(crate::components::shadow(theme))
                        .child(icon("checkmark-circle-01", 11., theme.accent))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.text)
                                .child("Copied"),
                        ),
                ),
        );
    }
    wrapped
}

/// The one definition of "at the bottom of the transcript": within the bottom
/// 24 px, or no scroll range at all. The wheel handler here and the host
/// view's follow/jump logic must agree on it, or the pill and the pinned
/// scroll disagree about where the newest row is.
pub fn at_bottom(offset_y: gpui::Pixels, max_y: gpui::Pixels) -> bool {
    max_y <= px(1.) || -offset_y >= max_y - px(24.)
}

/// Indices of the rows that close a turn: the last completed reply between two
/// user messages (or after the newest one). A turn still streaming gets its
/// footer once it finishes.
fn turn_footer_rows(rows: &[Row]) -> HashSet<usize> {
    let mut footer_rows = HashSet::new();
    let mut start = 0;
    for (index, row) in rows.iter().enumerate() {
        if matches!(row, Row::User { .. }) {
            if let Some(offset) = last_completed_reply(&rows[start..index]) {
                footer_rows.insert(start + offset);
            }
            start = index + 1;
        }
    }
    if let Some(offset) = last_completed_reply(&rows[start..]) {
        footer_rows.insert(start + offset);
    }
    footer_rows
}

fn last_completed_reply(rows: &[Row]) -> Option<usize> {
    rows.iter().rposition(|row| {
        matches!(
            row,
            Row::Assistant {
                streaming: false,
                text,
                ..
            } if !text.trim().is_empty()
        )
    })
}

/// One child of the transcript column: a prompt bubble, or one whole turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unit {
    Prompt {
        row: usize,
    },
    Turn {
        start: usize,
        end: usize,
        live: bool,
    },
}

/// Groups rows into the column's children, exactly as the reply loop does.
pub(crate) fn units(rows: &[Row], busy: bool) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut index = 0;
    while index < rows.len() {
        if matches!(rows[index], Row::User { .. }) {
            units.push(Unit::Prompt { row: index });
            index += 1;
            continue;
        }
        let end = rows[index..]
            .iter()
            .position(|row| matches!(row, Row::User { .. }))
            .map(|offset| index + offset)
            .unwrap_or(rows.len());
        units.push(Unit::Turn {
            start: index,
            end,
            live: busy && end == rows.len(),
        });
        index = end;
    }
    units
}

/// A stable id for what a unit renders: its kind, its content, and the
/// expansion state that changes its height. Heights are cached against this, so
/// anything that can change a unit's height must go into it.
fn fingerprint(unit: Unit, rows: &[Row], state: &TranscriptState) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match unit {
        Unit::Prompt { row } => {
            0u8.hash(&mut hasher);
            hash_row(&rows[row], &mut hasher);
        }
        Unit::Turn { start, end, live } => {
            1u8.hash(&mut hasher);
            live.hash(&mut hasher);
            for (index, row) in rows[start..end].iter().enumerate() {
                let index = start + index;
                hash_row(row, &mut hasher);
                // Folding: the card's open state and every expanded step
                // change the turn's height.
                state
                    .expanded_thoughts
                    .contains(&format!("thought-{index}"))
                    .hash(&mut hasher);
                if let Row::Tool { id, .. } = row {
                    state.expanded_tools.contains(id).hash(&mut hasher);
                }
            }
            let key = format!("activity-{start}");
            state.activity_open.get(&key).hash(&mut hasher);
            state.activity_earlier.contains(&key).hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn hash_row(row: &Row, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    match row {
        Row::User {
            text, attachments, ..
        } => {
            0u8.hash(hasher);
            text.hash(hasher);
            attachments.hash(hasher);
        }
        Row::Assistant {
            text,
            blocks,
            streaming,
            output_tokens,
            turn_ms,
            ..
        } => {
            1u8.hash(hasher);
            text.hash(hasher);
            // The block structure decides the layout; the spans do not need
            // hashing because `text` already covers the characters.
            blocks.len().hash(hasher);
            streaming.hash(hasher);
            output_tokens.hash(hasher);
            turn_ms.hash(hasher);
        }
        Row::Thinking { text } => {
            2u8.hash(hasher);
            text.hash(hasher);
        }
        Row::Tool {
            id,
            name,
            detail,
            status,
            output,
        } => {
            3u8.hash(hasher);
            id.hash(hasher);
            name.hash(hasher);
            detail.hash(hasher);
            status.hash(hasher);
            output.hash(hasher);
        }
        Row::Warmup { text } => {
            4u8.hash(hasher);
            text.hash(hasher);
        }
        Row::Notice { tone, text } => {
            5u8.hash(hasher);
            // The tone decides the layout (a callout card vs a quiet line),
            // so a retoned notice must re-measure like a rewritten one.
            tone.hash(hasher);
            text.hash(hasher);
        }
    }
}

/// Which units to build this frame, and whether measuring is still in
/// progress. A unit with no measured height must build to be measured, but
/// only [`UNMEASURED_BUILD_BUDGET`] of them build per frame (nearest the
/// reader first; the caller re-renders while the returned flag is set);
/// measured units build when they intersect the viewport plus
/// [`OVERSCAN_SCREENS`] either side.
pub(crate) fn build_flags(
    units: &[Unit],
    rows: &[Row],
    state: &TranscriptState,
    measured: &VirtualRows,
    offset_y: f32,
    viewport: f32,
) -> (Vec<bool>, bool) {
    let overscan = viewport.max(1.) * OVERSCAN_SCREENS;
    let top = -offset_y - overscan;
    let bottom = -offset_y + viewport + overscan;

    let mut flags = Vec::with_capacity(units.len());
    let mut unmeasured: Vec<usize> = Vec::new();
    // Units start below the header; content coordinates include it.
    let mut y = measured.header_height.unwrap_or(0.);
    // The unit whose predicted top sits nearest the viewport's top line:
    // the centre of the measuring budget when the reader is parked.
    let viewport_top = -offset_y;
    let mut anchor = 0usize;
    let mut anchor_distance = f32::INFINITY;
    for (index, unit) in units.iter().enumerate() {
        if (y - viewport_top).abs() < anchor_distance {
            anchor_distance = (y - viewport_top).abs();
            anchor = index;
        }
        match measured.height(fingerprint(*unit, rows, state)) {
            Some(height) => {
                let end = y + height;
                flags.push(end >= top && y <= bottom);
                y = end;
            }
            None => {
                // Unmeasured: it must build to be measured, and its height
                // counts as zero for this frame's arithmetic.
                flags.push(true);
                unmeasured.push(index);
            }
        }
    }
    if state.following() {
        anchor = units.len().saturating_sub(1);
    }
    let measuring = unmeasured.len() > UNMEASURED_BUILD_BUDGET;
    if measuring {
        // Build only the budget's worth nearest the reader this frame; the
        // rest stay unbuilt (zero-height spacers) until a later frame
        // measures them. Every built unit is measured by this frame's
        // prepaint, so successive frames make progress and terminate.
        unmeasured.sort_by_key(|&index| (index.abs_diff(anchor), index));
        for &index in &unmeasured[UNMEASURED_BUILD_BUDGET..] {
            flags[index] = false;
        }
    }
    (flags, measuring)
}

/// The content-coordinate top of unit `index` under predicted heights, or
/// `None` while any unit above it is unmeasured. Unmeasured heights are
/// exactly the frames where the true layout is not known yet, so the anchor
/// waits for a later frame rather than guessing.
fn predicted_top(predicted: &[Option<f32>], index: usize, header_height: f32) -> Option<f32> {
    let mut top = COLUMN_TOP + header_height;
    for height in &predicted[..index] {
        top += (*height)?;
    }
    Some(top)
}

/// How far the text under the reader's eye moved between the baseline layout
/// and the predicted one: the anchor unit's top delta, plus the delta of the
/// child (and, when the unit's content is unchanged, the block) that holds
/// the viewport's top line. `None` while any unit above the anchor is
/// unmeasured — the compensation then happens a frame later, once the
/// heights that moved are known.
#[allow(clippy::too_many_arguments)]
fn anchor_delta(
    baseline: &ScrollAnchorBaseline,
    units: &[Unit],
    fingerprints: &[u64],
    predicted: &[Option<f32>],
    turn_children: &HashMap<usize, TurnChildren>,
    assistant_children: &HashMap<usize, AssistantChildren>,
    virtual_width: Option<f32>,
    header_height: f32,
) -> Option<f32> {
    // A baseline taken under a different header height describes a
    // different layout; never compensate against it (the gate
    // appearing/vanishing is exactly such a change).
    if (baseline.header_height - header_height).abs() > 0.5 {
        return None;
    }
    // The anchor unit in the current layout: its fingerprint if the unit is
    // unchanged (history prepended above it shifts its index), else the unit
    // at the baseline index (its content changed, e.g. a card expanded).
    let candidate = fingerprints
        .iter()
        .position(|print| *print == baseline.fingerprints[baseline.anchor_unit])
        .or_else(|| (baseline.anchor_unit < units.len()).then_some(baseline.anchor_unit))?;
    let mut delta = predicted_top(predicted, candidate, header_height)? - baseline.anchor_top;

    let Unit::Turn { start, .. } = units[candidate] else {
        return Some(delta);
    };
    let Some(sub_idx) = baseline.anchor_sub_idx else {
        return Some(delta);
    };
    let Some(entry) = turn_children.get(&start) else {
        return Some(delta);
    };
    if entry.fingerprint != fingerprints[candidate]
        || !width_matches(virtual_width, entry.width)
        || entry.tops.len() != baseline.anchor_sub_count
    {
        return Some(delta);
    }
    let Some(current_sub_top) = entry.tops.get(sub_idx).copied() else {
        return Some(delta);
    };

    // Block level, only while the unit's content is unchanged (same
    // fingerprint): the structure is then the same, so the block index still
    // names the same block. Across a content change the child-level delta
    // above is the trustworthy one.
    if fingerprints[candidate] == baseline.fingerprints[baseline.anchor_unit]
        && let (Some(block_idx), Some(row)) = (
            baseline.anchor_block_idx,
            entry.rows.get(sub_idx).copied().flatten(),
        )
        && let Some(blocks) = assistant_children.get(&row)
        && blocks.fingerprint == fingerprints[candidate]
        && width_matches(virtual_width, blocks.width)
        && let Some(block_top) = blocks.tops.get(block_idx).copied()
    {
        delta += (current_sub_top + block_top) - baseline.anchor_block_top;
        return Some(delta);
    }

    delta += current_sub_top - baseline.anchor_sub_top;
    Some(delta)
}

/// Snapshots the predicted layout as the new baseline for a viewport whose
/// top line sits at `viewport_top` (content coordinates). `None` while the
/// layout down to the anchor unit is unmeasured.
#[allow(clippy::too_many_arguments)]
fn adopt_anchor_baseline(
    units: &[Unit],
    fingerprints: &[u64],
    predicted: &[Option<f32>],
    viewport_top: f32,
    turn_children: &HashMap<usize, TurnChildren>,
    assistant_children: &HashMap<usize, AssistantChildren>,
    virtual_width: Option<f32>,
    header_height: f32,
) -> Option<ScrollAnchorBaseline> {
    if units.is_empty() || units.len() != fingerprints.len() || units.len() != predicted.len() {
        return None;
    }
    let mut top = COLUMN_TOP + header_height;
    let mut anchor_unit = None;
    for (index, height) in predicted.iter().enumerate() {
        let height = (*height)?;
        if viewport_top < top + height {
            anchor_unit = Some(index);
            break;
        }
        top += height;
    }
    let anchor_unit = anchor_unit.unwrap_or_else(|| predicted.len() - 1);
    let anchor_top = predicted_top(predicted, anchor_unit, header_height)?;
    let intra = (viewport_top - anchor_top).max(0.);

    let mut anchor_sub_idx = None;
    let mut anchor_sub_top = 0.;
    let mut anchor_sub_count = 0;
    let mut anchor_block_idx = None;
    let mut anchor_block_top = 0.;
    if let Unit::Turn { start, .. } = units[anchor_unit]
        && let Some(entry) = turn_children.get(&start)
        && entry.fingerprint == fingerprints[anchor_unit]
        && width_matches(virtual_width, entry.width)
        && let Some(sub_idx) = containing_child(&entry.tops, &entry.heights, intra)
    {
        anchor_sub_idx = Some(sub_idx);
        anchor_sub_top = entry.tops[sub_idx];
        anchor_sub_count = entry.tops.len();
        if let Some(row) = entry.rows.get(sub_idx).copied().flatten()
            && let Some(blocks) = assistant_children.get(&row)
            && blocks.fingerprint == fingerprints[anchor_unit]
            && width_matches(virtual_width, blocks.width)
            && let Some(block_idx) =
                containing_child(&blocks.tops, &blocks.heights, intra - anchor_sub_top)
        {
            anchor_block_idx = Some(block_idx);
            anchor_block_top = anchor_sub_top + blocks.tops[block_idx];
        }
    }

    Some(ScrollAnchorBaseline {
        fingerprints: fingerprints.to_vec(),
        header_height,
        anchor_unit,
        anchor_top,
        anchor_sub_idx,
        anchor_sub_top,
        anchor_sub_count,
        anchor_block_idx,
        anchor_block_top,
    })
}

fn row_view<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    row: &Row,
    index: usize,
    show_stats: bool,
    theme: &Theme,
) -> AnyElement {
    match row {
        Row::User {
            text,
            attachments,
            persisted,
        } => {
            let state = ctx.state.clone();
            let selection = ctx.selection.clone();
            let keys = markdown_view::SelectionKeys {
                state: Some(&state),
                row: index,
                next: Cell::new(0),
                selection: selection.as_ref(),
                block_texts: ctx.block_texts.clone(),
                focus: &ctx.focus,
            };
            // Only attached files box below the bubble — images sent as
            // content and `@path` tokens of files picked in the composer. A
            // path the user typed in the prompt text stays plain text: it is
            // not an attachment, so it draws no chip.
            let mut paths: Vec<String> = attachments.clone();
            for path in crate::markdown::leading_attachment_paths(text) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            let shown = crate::markdown::without_leading_attachment_tokens(text);
            let mut bubble = div().flex().flex_col().gap(px(6.));
            if !shown.is_empty() {
                bubble = bubble.child(markdown_view::plain(
                    shown.to_string(),
                    false,
                    false,
                    (px(14.), px(22.)),
                    theme.user_bubble_text,
                    &keys,
                    theme,
                    ctx.cx,
                ));
            }
            if !paths.is_empty() {
                bubble = bubble.child(markdown_view::files_chips_on_user_bubble(
                    &paths,
                    index,
                    Some(ctx.state),
                    theme,
                    ctx.cx,
                ));
            }
            let row_focus = ctx.focus.clone();
            let row_state = ctx.state.clone();
            let bubble = div()
                .id(SharedString::from(format!("prompt-bubble-{index}")))
                .debug_selector(|| format!("prompt-bubble-{index}"))
                .max_w(px(520.))
                // The speech-bubble shape of the reference: ~10 px on three
                // corners, the bottom-right square (its corner inset profile
                // is 0 px against the others' ~9.6 px).
                .rounded(px(10.))
                .rounded_br(px(0.))
                .bg(theme.user_bubble)
                .px(px(12.))
                .py(px(9.))
                .text_size(px(14.))
                .line_height(px(22.))
                .child(bubble)
                // Right-click on the bubble's own space (padding, chips)
                // opens the row's menu there; right-clicks on its text
                // blocks stop propagation and open it at the word themselves.
                .on_mouse_down(
                    gpui::MouseButton::Right,
                    ctx.cx
                        .listener(move |_host, event: &gpui::MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            window.focus(&row_focus);
                            let viewport = window.viewport_size();
                            let position = event.position;
                            row_state.update(cx, |state, cx| {
                                state.open_row_context_menu(index, position, viewport, cx);
                            });
                        }),
                );
            // The trailing affordance: a quiet pencil revealed by hovering
            // the row. The slot keeps its width on every prompt so gaining
            // the pencil after pi stores the prompt never shifts the bubble.
            let group = SharedString::from(format!("prompt-row-{index}"));
            let editable = ctx.prompt_rewind && *persisted && !text.is_empty();
            let slot = if editable {
                let click_state = ctx.state.clone();
                let hover_group = group.clone();
                div()
                    .id(SharedString::from(format!("prompt-edit-{index}")))
                    .debug_selector(|| format!("prompt-edit-{index}"))
                    .size(px(24.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .opacity(0.)
                    .group_hover(hover_group, |style| style.opacity(1.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.row_highlight))
                    .on_click(
                        ctx.cx
                            .listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                                click_state.update(cx, |state, cx| {
                                    state.request_edit_prompt(index, cx);
                                });
                            }),
                    )
                    .child(icon("edit-02", 13., theme.text_muted))
                    .into_any_element()
            } else {
                div().size(px(24.)).flex_none().into_any_element()
            };
            div()
                .id(SharedString::from(format!("prompt-row-{index}")))
                .group(group)
                .flex()
                .justify_end()
                .items_center()
                .gap(px(4.))
                // The pencil slot leads the bubble rather than trailing it:
                // the bubble's right edge has to line up with the answer
                // column and the activity cards, which run to the column's
                // edge.
                .child(slot)
                .child(bubble)
                .into_any_element()
        }
        Row::Assistant {
            text,
            blocks,
            parsed,
            streaming,
            output_tokens,
            duration_ms,
            turn_ms,
            timestamp_ms,
        } => assistant_row(
            ctx,
            text,
            &ctx.row_blocks(index, text, blocks, *parsed),
            *streaming,
            *output_tokens,
            *duration_ms,
            *turn_ms,
            *timestamp_ms,
            index,
            show_stats,
            theme,
        ),
        Row::Thinking { text } => div()
            .w_full()
            .text_size(px(13.))
            .line_height(px(20.))
            .text_color(theme.text_muted)
            .child(text.clone())
            .into_any_element(),
        Row::Tool { .. } => tool_line(ctx, index, row, theme.surface, theme)
            .map(IntoElement::into_any_element)
            .unwrap_or_else(|| div().into_any_element()),
        Row::Warmup { text } => div()
            .flex()
            .items_center()
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(theme.text_muted)
            .child(warmup_label(text.clone()))
            .into_any_element(),
        Row::Notice { tone, text } => {
            // The text itself stays raw — a notice's line breaks must survive,
            // and the markdown renderer would fold them — but a reported file
            // path still boxes up below it, same as inside an answer.
            let mut content = div().flex().flex_col().gap(px(4.)).child(text.clone());
            if let Some(crate::markdown::Block::Files(paths)) = crate::markdown::parse(text).pop() {
                content = content.child(markdown_view::files_chips(
                    &paths,
                    index,
                    Some(ctx.state),
                    theme,
                    ctx.cx,
                ));
            }
            let tone_color = match tone {
                Tone::Info => None,
                Tone::Warning => Some(theme.warning),
                Tone::Error => Some(theme.error),
            };
            match tone_color {
                // A warning or error is a callout: a tone-tinted panel hung
                // off a solid left bar, the alert glyph leading the message,
                // and the words in the normal text colour — the tone rides
                // on the frame so the message itself stays readable.
                Some(color) => div()
                    .w_full()
                    .debug_selector(|| format!("notice-callout-{index}"))
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .rounded_r(px(8.))
                    .border_l_3()
                    .border_color(color)
                    .bg(color.opacity(0.08))
                    .py(px(10.))
                    .pl(px(12.))
                    .pr(px(14.))
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .text_color(theme.text)
                    .child(
                        div()
                            .flex_none()
                            .h(px(20.))
                            .flex()
                            .items_center()
                            .child(icon("alert-01", 15., color)),
                    )
                    .child(content.flex_1().min_w(px(0.)))
                    .into_any_element(),
                // Info notices stay quiet lines of muted text.
                None => div()
                    .w_full()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(theme.text_muted)
                    .child(content)
                    .into_any_element(),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn assistant_row<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    text: &str,
    blocks: &[Block],
    streaming: bool,
    output_tokens: Option<u64>,
    duration_ms: Option<u64>,
    turn_ms: Option<u64>,
    timestamp_ms: Option<i64>,
    index: usize,
    show_stats: bool,
    theme: &Theme,
) -> AnyElement {
    // The answer's type scale, carried explicitly into every block: the
    // selectable text element does not inherit this column's style (see
    // `markdown_view::TypeScale`), so declaring it here alone would still
    // render at the window default.
    let type_scale = markdown_view::TypeScale::answer();
    let mut column = div()
        .flex()
        .flex_col()
        .w_full()
        // Paragraph air between blocks — the reference transcript separates
        // paragraphs by a comfortable measure, not a line's fraction.
        .gap(px(12.))
        .text_size(type_scale.font_size)
        .line_height(type_scale.line_height)
        .text_color(theme.text);

    if !blocks.is_empty() {
        let state = ctx.state.clone();
        let selection = ctx.selection.clone();
        let keys = markdown_view::SelectionKeys {
            state: Some(&state),
            row: index,
            next: Cell::new(0),
            selection: selection.as_ref(),
            block_texts: ctx.block_texts.clone(),
            focus: &ctx.focus,
        };
        for block in blocks {
            column = column.child(markdown_view::block(
                block, theme, theme.text, type_scale, &keys, ctx.cx,
            ));
        }
    } else if !streaming && !text.is_empty() {
        column = column.child(text.to_string());
    }

    if !streaming && !text.trim().is_empty() {
        let speed = duration_ms
            .filter(|duration| *duration > 0)
            .and_then(|duration| {
                output_tokens
                    .filter(|tokens| *tokens > 0)
                    .map(|tokens| tokens as f64 / (duration as f64 / 1000.))
            });
        let mut footer = div().flex().items_center().gap(px(10.)).h(px(18.));
        if show_stats {
            if let Some(speed) = speed {
                footer = footer.child(meta_text(format!("{speed:.0} tok/s"), theme));
            }
            if let Some(tokens) = output_tokens.filter(|tokens| *tokens > 0) {
                footer = footer.child(meta_text(
                    format!("{} output", crate::format::tokens(tokens)),
                    theme,
                ));
            }
            if let Some(turn_ms) = turn_ms.filter(|turn| *turn > 0) {
                footer = footer.child(meta_text(
                    format!("took: {}", crate::format::duration(turn_ms)),
                    theme,
                ));
            }
        }
        footer = footer.child(copy_button(ctx, index, text.to_string(), theme));
        if show_stats && let Some(timestamp) = timestamp_ms {
            footer = footer.child(meta_text(crate::format::clock_time(timestamp), theme));
        }
        column = column.child(footer);
    }

    // Record the blocks as laid out, so the scroll anchor can tell how far
    // the block under the reader's eye moved when the answer rewrapped.
    let recorded = ctx.assistant_children.clone();
    let fingerprint = ctx.unit_fingerprint;
    column
        .on_children_prepainted(move |children, _window, _cx| {
            record_assistant_children(&recorded, index, fingerprint, &children);
        })
        .into_any_element()
}

fn meta_text(text: String, theme: &Theme) -> Div {
    div()
        .text_size(px(12.))
        .text_color(theme.text_placeholder)
        .child(text)
}

/// Attaches the measurement that lets the scroll anchor see inside this
/// turn: each direct child's top, plus which row each child was built from.
fn with_turn_children_recorded(
    column: Div,
    recorded: std::rc::Rc<std::cell::RefCell<HashMap<usize, TurnChildren>>>,
    start: usize,
    fingerprint: u64,
    child_rows: Vec<Option<usize>>,
) -> Div {
    column.on_children_prepainted(move |children, _window, _cx| {
        record_turn_children(&recorded, start, fingerprint, &child_rows, &children);
    })
}

/// Whether a row belongs to the turn's folded work: tool rows, and assistant
/// prose that is followed by another tool call before the turn's answer. That
/// prose is Command Code's running commentary; folding it keeps the transcript
/// to work plus answer.
/// A turn's work, folded. While the turn runs, the newest steps are open and
/// older ones hide behind a count; once it finishes the whole run collapses and
/// only the answer stays out.
fn turn_view<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    rows: &[Row],
    range: std::ops::Range<usize>,
    live: bool,
    stats_rows: &HashSet<usize>,
    theme: &Theme,
) -> Div {
    let turn = &rows[range.clone()];
    let has_tool = turn.iter().any(|row| matches!(row, Row::Tool { .. }));
    let mut column = div().flex().flex_col().w_full().gap(px(14.));
    // The row behind each child added below, in the order the children are
    // added: the scroll anchor's map from a child to its assistant row.
    let mut child_rows: Vec<Option<usize>> = Vec::new();

    if !has_tool {
        // Nothing to fold: an answer (reasoning stays out of the way) plus any
        // system rows that landed in this turn.
        for (offset, row) in turn.iter().enumerate() {
            let index = range.start + offset;
            if matches!(row, Row::Thinking { .. }) {
                continue;
            }
            child_rows.push(Some(index));
            column = column.child(row_view(
                ctx,
                row,
                index,
                stats_rows.contains(&index),
                theme,
            ));
        }
        return with_turn_children_recorded(
            column,
            ctx.turn_children.clone(),
            range.start,
            ctx.unit_fingerprint,
            child_rows,
        );
    }

    // The answer is the last reply nothing follows with a tool call.
    let answer = if live {
        None
    } else {
        answer_offset(turn).map(|offset| range.start + offset)
    };

    let entries: Vec<(usize, &Row)> = turn
        .iter()
        .enumerate()
        .map(|(offset, row)| (range.start + offset, row))
        .filter(|(index, row)| Some(*index) != answer && !matches!(row, Row::Notice { .. }))
        .collect();
    let notices: Vec<(usize, &Row)> = turn
        .iter()
        .enumerate()
        .map(|(offset, row)| (range.start + offset, row))
        .filter(|(_, row)| matches!(row, Row::Notice { .. }))
        .collect();

    if !entries.is_empty() {
        child_rows.push(None);
        column = column.child(activity_card(
            ctx,
            &format!("activity-{}", range.start),
            &entries,
            live,
            theme,
        ));
    }
    // Notices keep their side of the answer, so a "Cancelled" at the end of a
    // turn does not appear above the reply it followed.
    for (index, row) in notices
        .iter()
        .filter(|(index, _)| answer.is_none_or(|answer| *index < answer))
    {
        child_rows.push(Some(*index));
        column = column.child(row_view(
            ctx,
            row,
            *index,
            stats_rows.contains(index),
            theme,
        ));
    }
    if let Some(index) = answer {
        child_rows.push(Some(index));
        column = column.child(row_view(
            ctx,
            &rows[index],
            index,
            stats_rows.contains(&index),
            theme,
        ));
    }
    for (index, row) in notices
        .iter()
        .filter(|(index, _)| answer.is_some_and(|answer| *index > answer))
    {
        child_rows.push(Some(*index));
        column = column.child(row_view(
            ctx,
            row,
            *index,
            stats_rows.contains(index),
            theme,
        ));
    }
    with_turn_children_recorded(
        column,
        ctx.turn_children.clone(),
        range.start,
        ctx.unit_fingerprint,
        child_rows,
    )
}

fn activity_card<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    key: &str,
    entries: &[(usize, &Row)],
    live: bool,
    theme: &Theme,
) -> Div {
    let total = entries.len();
    let state = ctx.state.clone();
    let open = {
        let state = state.read(ctx.cx);
        state.activity_open.get(key).copied().unwrap_or(live)
    };

    let press = key.to_string();
    let press_state = state.clone();
    let mut header = div()
        .id(SharedString::from(format!("{key}-header")))
        .flex()
        .items_center()
        .gap(px(7.))
        .h(px(30.))
        .px(px(10.))
        .rounded(px(8.))
        .cursor_pointer()
        .hover(|style| style.bg(theme.surface_hover))
        .on_click(
            ctx.cx
                .listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                    press_state.update(cx, |state, cx| {
                        state.set_activity_open(press.clone(), !open, cx);
                    });
                }),
        )
        .child(icon("layers", 13., theme.text_muted))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child("Activity"),
        )
        .child(icon(
            if open {
                "arrow-down-01"
            } else {
                "arrow-right-01"
            },
            10.,
            theme.text_placeholder,
        ))
        .child(div().flex_1());
    if !open {
        header = header.child(
            div()
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child(format!("+{total} more")),
        );
    }

    let mut card = div()
        .w_full()
        .rounded(px(8.))
        .overflow_hidden()
        .bg(theme.sidebar)
        .flex()
        .flex_col()
        .child(header);

    if open {
        // The five-step window is the live default; opening the card yourself
        // (or asking for the earlier steps) shows the whole run.
        let show_all = {
            let state = state.read(ctx.cx);
            state.activity_open.get(key) == Some(&true) || state.activity_earlier.contains(key)
        };
        let hidden = hidden_steps(total, show_all);
        if hidden > 0 {
            let press = key.to_string();
            let state = state.clone();
            card = card.child(div().h(px(1.)).w_full().bg(theme.border)).child(
                div()
                    .id(SharedString::from(format!("{key}-earlier")))
                    .flex()
                    .items_center()
                    .h(px(24.))
                    .px(px(10.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.surface_hover))
                    .on_click(
                        ctx.cx
                            .listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                                state.update(cx, |state, cx| {
                                    state.show_activity_earlier(press.clone(), cx);
                                });
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_placeholder)
                            .child(format!("+{hidden} earlier")),
                    ),
            );
        }

        for (index, row) in &entries[hidden..] {
            card = card
                .child(div().h(px(1.)).w_full().bg(theme.border))
                .child(activity_entry(ctx, *index, row, theme));
        }
    }

    card
}

fn activity_entry<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    index: usize,
    row: &Row,
    theme: &Theme,
) -> Div {
    match row {
        Row::Thinking { text } => {
            let key = format!("thought-{index}");
            let state = ctx.state.clone();
            let open = state.read(ctx.cx).expanded_thoughts.contains(&key);
            let press = key.clone();
            let preview = one_line(text);
            let mut block = div().flex().flex_col().bg(theme.sidebar).child(
                div()
                    .id(SharedString::from(key))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .h(px(26.))
                    .px(px(10.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.surface_hover))
                    .on_click(
                        ctx.cx
                            .listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                                state.update(cx, |state, cx| {
                                    state.set_thought_open(press.clone(), !open, cx);
                                });
                            }),
                    )
                    .child(icon("bulb", 12., theme.text_muted))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.))
                            .text_color(theme.text_muted)
                            .child("Thinking"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(11.))
                            .text_color(theme.text_placeholder)
                            .child(preview),
                    )
                    .child(icon(
                        if open {
                            "arrow-down-01"
                        } else {
                            "arrow-right-01"
                        },
                        9.,
                        theme.text_placeholder,
                    )),
            );
            if open {
                block = block.child(thinking_body(text, &[], theme));
            }
            block
        }
        Row::Assistant {
            text,
            blocks,
            parsed,
            ..
        } => commentary_body(
            ctx,
            index,
            text,
            &ctx.row_blocks(index, text, blocks, *parsed),
            theme,
        ),
        Row::Tool { .. } => {
            tool_line(ctx, index, row, theme.sidebar, theme).unwrap_or_else(|| div())
        }
        _ => div(),
    }
}

/// Assistant prose between tool calls, shown in full inside the activity.
/// File mentions stay plain text here: the folded work is a progress log,
/// and the answer that follows boxes the same files where they matter.
fn commentary_body<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    row: usize,
    text: &str,
    blocks: &[Block],
    theme: &Theme,
) -> Div {
    let mut body = div()
        .w_full()
        .bg(theme.sidebar)
        .px(px(10.))
        .py(px(6.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .text_size(px(13.))
        .line_height(px(20.))
        .text_color(theme.text);
    if blocks.is_empty() {
        if !text.trim().is_empty() {
            body = body.child(text.to_string());
        }
    } else {
        let state = ctx.state.clone();
        let selection = ctx.selection.clone();
        let keys = markdown_view::SelectionKeys {
            state: Some(&state),
            row,
            next: Cell::new(0),
            selection: selection.as_ref(),
            block_texts: ctx.block_texts.clone(),
            focus: &ctx.focus,
        };
        for block in blocks
            .iter()
            .filter(|block| !matches!(block, Block::Files(_)))
        {
            body = body.child(markdown_view::block(
                block,
                theme,
                theme.text,
                markdown_view::TypeScale::folded(),
                &keys,
                ctx.cx,
            ));
        }
    }
    body
}

/// The last reply in a finished turn that no tool call follows.
fn answer_offset(turn: &[Row]) -> Option<usize> {
    turn.iter()
        .enumerate()
        .filter(|(offset, row)| {
            matches!(row, Row::Assistant { .. })
                && !turn[offset + 1..]
                    .iter()
                    .any(|row| matches!(row, Row::Tool { .. }))
        })
        .map(|(offset, _)| offset)
        .next_back()
}

/// How many of a turn's steps are hidden by the live window.
fn hidden_steps(total: usize, show_all: bool) -> usize {
    if show_all {
        0
    } else {
        total.saturating_sub(ACTIVITY_WINDOW)
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tool_line<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    index: usize,
    row: &Row,
    background: Hsla,
    theme: &Theme,
) -> Option<Div> {
    let Row::Tool {
        id,
        name,
        detail,
        status,
        output,
    } = row
    else {
        return None;
    };
    let expandable = !output.is_empty();
    let expanded = ctx.state.read(ctx.cx).expanded_tools.contains(id);
    let press_id = id.clone();
    let state = ctx.state.clone();
    let mut line = div()
        .id(SharedString::from(format!("tool-{id}")))
        .flex()
        .items_center()
        .gap(px(8.))
        .h(px(28.))
        .px(px(10.))
        .bg(background)
        .when(expandable, |line| {
            line.cursor_pointer()
                .hover(|style| style.bg(theme.surface_hover))
                .on_click(
                    ctx.cx
                        .listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                            state.update(cx, |state, cx| state.toggle_tool(press_id.clone(), cx));
                        }),
                )
        });
    line = line.child(tool_status(*status, theme));
    line = line.child(
        div()
            .flex_shrink_0()
            .text_size(px(13.))
            .text_color(if *status == ToolStatus::Failed {
                theme.error
            } else {
                theme.text
            })
            .child(tool_label(name).to_string()),
    );
    if !detail.is_empty() {
        line = line.child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_size(px(12.))
                .text_color(theme.text_muted)
                .child(detail.clone()),
        );
    } else {
        line = line.child(div().flex_1());
    }
    if expandable {
        line = line.child(icon(
            if expanded {
                "arrow-down-01"
            } else {
                "arrow-right-01"
            },
            11.,
            theme.text_placeholder,
        ));
    }
    if *status == ToolStatus::Failed {
        line = line.child(
            div()
                .flex_shrink_0()
                .rounded(px(4.))
                .bg(theme.error.opacity(0.10))
                .px(px(5.))
                .py(px(1.))
                .text_size(px(10.))
                .text_color(theme.error)
                .child("Failed"),
        );
    }

    let mut block = div().flex().flex_col().bg(background).child(line);
    if expanded && !output.is_empty() {
        block = block.child(
            div().bg(background).w_full().px(px(10.)).pb(px(8.)).child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .rounded(px(6.))
                    .bg(theme.surface_hover)
                    .p(px(8.))
                    .font_family("Menlo")
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .child({
                        let state = ctx.state.clone();
                        let selection = ctx.selection.clone();
                        let keys = markdown_view::SelectionKeys {
                            state: Some(&state),
                            row: index,
                            next: Cell::new(0),
                            selection: selection.as_ref(),
                            block_texts: ctx.block_texts.clone(),
                            focus: &ctx.focus,
                        };
                        // A running command shows its live tail (newest
                        // lines, ANSI stripped here so sequences split
                        // across deltas finish before they are removed);
                        // a finished one is already the head of its output.
                        let shown = if *status == ToolStatus::Running {
                            stream_output(output)
                        } else {
                            output.clone()
                        };
                        markdown_view::plain(
                            shown,
                            true,
                            true,
                            (px(12.), px(17.)),
                            theme.text_muted,
                            &keys,
                            theme,
                            ctx.cx,
                        )
                    }),
            ),
        );
    }
    Some(block)
}

/// A reasoning entry's full text, when the reader opens it.
fn thinking_body(text: &str, _blocks: &[Block], theme: &Theme) -> Div {
    let mut body = div()
        .w_full()
        .bg(theme.sidebar)
        .px(px(10.))
        .pb(px(8.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .text_size(px(13.))
        .line_height(px(20.))
        .text_color(theme.text);
    if !text.trim().is_empty() {
        body = body.child(text.to_string());
    }
    body
}

/// One activity row's status dot, in a fixed 12px slot so the label's
/// column never shifts as a step settles: grey when done, red when
/// failed, and — while running — a green dot breathing at the static
/// dots' own 5px size (the sidebar's pulsing-dot language, not the
/// braille spinner this replaced).
fn tool_status(status: ToolStatus, theme: &Theme) -> AnyElement {
    let indicator = match status {
        ToolStatus::Running => {
            crate::components::pulsing_dot_sized("tool-running", theme.diff_add_text, px(5.))
                .into_any_element()
        }
        ToolStatus::Done => div()
            .size(px(5.))
            .rounded_full()
            .bg(theme.text_placeholder)
            .into_any_element(),
        ToolStatus::Failed => div()
            .size(px(5.))
            .rounded_full()
            .bg(theme.error)
            .into_any_element(),
    };
    div()
        .w(px(12.))
        .h(px(12.))
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .child(indicator)
        .into_any_element()
}

/// The warmup line's text with its trailing ellipsis breathing: the
/// periods after the words pulse in and out (one, two, three, gone)
/// instead of a spinner glyph before the line. The stored text keeps
/// its `…`; the view draws the base words plus animated periods.
/// Reduce motion holds the full ellipsis still — the indicator stays,
/// the movement goes.
fn warmup_label(text: String) -> AnyElement {
    let base = text.trim_end_matches('…').trim_end_matches('.').to_string();
    if !crate::motion::allowed() {
        return div()
            .flex()
            .items_center()
            .child(base)
            .child(div().text_size(px(12.)).child("..."))
            .into_any_element();
    }
    // Each period pulses on its own phase, a quarter-cycle behind the
    // previous one: dim, lit, dim — a wave travelling along the dots.
    let period = |phase: f32| {
        let dot = div().text_size(px(12.)).child(".");
        dot.with_animation(
            "warmup-dot",
            Animation::new(Duration::from_millis(1200)).repeat(),
            move |dot, delta| {
                let t = (delta + phase).fract();
                let lit = if t < 0.5 { t * 2. } else { 2. - t * 2. };
                dot.opacity(0.25 + 0.75 * lit)
            },
        )
    };
    div()
        .flex()
        .items_center()
        .child(base)
        .child(period(0.))
        .child(period(0.25))
        .child(period(0.5))
        .into_any_element()
}

fn copy_button<Host: 'static>(
    ctx: &mut Ctx<'_, '_, '_, Host>,
    index: usize,
    text: String,
    theme: &Theme,
) -> AnyElement {
    let copied = ctx.copied(index);
    let state = ctx.state.clone();

    if copied {
        return div()
            .flex()
            .items_center()
            .gap(px(4.))
            .h(px(18.))
            .px(px(5.))
            .rounded(px(5.))
            .bg(theme.accent.opacity(0.10))
            .child(icon("checkmark-circle-01", 11., theme.accent))
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(theme.accent)
                    .child("Copied"),
            )
            .into_any_element();
    }

    div()
        .id(SharedString::from(format!("copy-{index}")))
        .flex()
        .items_center()
        .justify_center()
        .size(px(20.))
        .rounded(px(5.))
        .cursor_pointer()
        .text_color(theme.text_placeholder)
        .opacity(0.7)
        .hover(|style| style.bg(theme.surface_hover).opacity(1.0))
        .on_click(
            ctx.cx
                .listener(move |_host, _: &gpui::ClickEvent, _window, cx| {
                    state.update(cx, |state, cx| state.copy(index, text.clone(), cx));
                }),
        )
        .child(icon("copy-01", 12., theme.text_placeholder))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Row {
        Row::User {
            text: text.to_string(),
            attachments: Vec::new(),
            persisted: true,
        }
    }

    fn reply(text: &str, streaming: bool) -> Row {
        Row::Assistant {
            text: text.to_string(),
            blocks: Vec::new(),
            parsed: true,
            streaming,
            output_tokens: Some(10),
            duration_ms: Some(1000),
            turn_ms: None,
            timestamp_ms: Some(1_764_000_000_000),
        }
    }

    fn tool() -> Row {
        Row::Tool {
            id: "t".to_string(),
            name: "bash".to_string(),
            detail: String::new(),
            status: ToolStatus::Done,
            output: String::new(),
        }
    }

    #[gpui::test]
    fn text_blocks_wrap_at_the_transcript_width(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
            busy: bool,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .w(px(907.))
                    .h(px(900.))
                    .flex()
                    .child(div().w(px(200.)).h_full().flex_shrink_0())
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(view(
                                &self.rows,
                                &self.scroll,
                                &self.state,
                                None,
                                None,
                                &self.focus,
                                self.busy,
                                &crate::theme::light(),
                                cx,
                            )),
                    )
            }
        }

        fn rows() -> Vec<Row> {
            let answer = "## pie-crust — overview\n\nA macOS desktop client for the `pi` coding agent, written in Rust + GPUI (`=0.2.2`, Metal). It does **not** reimplement the agent: it launches `pi --mode rpc` as a child process and renders the conversation.\n\n**Entry point:** `src/main.rs` opens one window, binds keys (`⌘O` open, `⌘N` new), then hands off to `ui::AppView`.\n\n**Modules**\n- `src/app.rs` (1.7k) — central state: projects, the single live child, model pickers, drafts.\n- `src/ui/` — window and shell actions, the composer, the sidebar and the palette.\n";
            let tool = || Row::Tool {
                id: "call-1".to_string(),
                name: "read".to_string(),
                detail: "/tmp/file.rs".to_string(),
                status: ToolStatus::Done,
                output: String::new(),
            };
            vec![
                Row::User {
                    text: "code base overview".to_string(),
                    attachments: Vec::new(),
                    persisted: true,
                },
                tool(),
                Row::Thinking {
                    text: "Now I can write a comprehensive overview.".to_string(),
                },
                tool(),
                Row::Assistant {
                    text: answer.to_string(),
                    blocks: crate::markdown::parse(answer),
                    parsed: true,
                    streaming: false,
                    output_tokens: None,
                    duration_ms: None,
                    turn_ms: None,
                    timestamp_ms: None,
                },
            ]
        }

        // A finished turn lifts the answer out; a live one keeps it inside the
        // open Activity card. Both must wrap at the transcript width.
        for busy in [false, true] {
            let (_host, cx) = cx.add_window_view(|_window, cx| Host {
                state: cx.new(|_| TranscriptState::default()),
                focus: cx.focus_handle(),
                scroll: ScrollHandle::new(),
                rows: rows(),
                busy,
            });
            let mut widths = Vec::new();
            // Keys are block indices within the row, so the answer's blocks
            // start at zero.
            for key in 0..=10 {
                let selector: &'static str = Box::leak(format!("text-4-{key}").into_boxed_str());
                if let Some(bounds) = cx.debug_bounds(selector) {
                    widths.push(bounds.size.width);
                }
            }
            assert!(
                widths.len() >= 6,
                "every answer block is rendered (busy={busy}): {widths:?}"
            );
            assert!(
                widths.iter().all(|width| *width >= px(300.)),
                "no block may collapse to one glyph per line (busy={busy}): {widths:?}"
            );
        }
    }

    #[gpui::test]
    fn folded_commentary_draws_no_chips_but_the_answer_does(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                // Commentary between tool calls mentions the same files the
                // final answer does: inside the Activity card they stay
                // plain text, under the answer they box as chips.
                let commentary = "Reading `src/main.rs` and `src/app.rs` now.";
                let answer = "Built `dist/pie-crust-0.1.0.dmg` from `src/main.rs`.";
                let rows = vec![
                    Row::User {
                        text: "build it".to_string(),
                        attachments: Vec::new(),
                        persisted: true,
                    },
                    Row::Tool {
                        id: "call-1".to_string(),
                        name: "read".to_string(),
                        detail: "/tmp/file.rs".to_string(),
                        status: ToolStatus::Done,
                        output: String::new(),
                    },
                    Row::Assistant {
                        text: commentary.to_string(),
                        blocks: crate::markdown::parse(commentary),
                        parsed: true,
                        streaming: false,
                        output_tokens: None,
                        duration_ms: None,
                        turn_ms: None,
                        timestamp_ms: None,
                    },
                    Row::Tool {
                        id: "call-2".to_string(),
                        name: "bash".to_string(),
                        detail: "cargo build".to_string(),
                        status: ToolStatus::Done,
                        output: String::new(),
                    },
                    Row::Assistant {
                        text: answer.to_string(),
                        blocks: crate::markdown::parse(answer),
                        parsed: true,
                        streaming: false,
                        output_tokens: None,
                        duration_ms: None,
                        turn_ms: None,
                        timestamp_ms: None,
                    },
                ];
                div().w(px(700.)).h(px(400.)).flex().child(view(
                    &rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let (_host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        });
        // Row 2 is the commentary: none of its chips render.
        for index in 0..3 {
            let selector: &'static str = Box::leak(format!("mention-2-{index}").into_boxed_str());
            assert!(
                cx.debug_bounds(selector).is_none(),
                "no chip inside the Activity card: {selector}"
            );
        }
        // Row 4 is the answer: its chips render as before.
        for index in 0..2 {
            let selector: &'static str = Box::leak(format!("mention-4-{index}").into_boxed_str());
            assert!(
                cx.debug_bounds(selector).is_some(),
                "the answer keeps its chip: {selector}"
            );
        }
    }

    #[gpui::test]
    fn clicking_a_file_chip_records_its_resolved_target(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(1100.)).h(px(400.)).flex().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let text = "Built `dist/pie-crust-0.1.2.dmg`.";
        let rows = vec![Row::Assistant {
            text: text.to_string(),
            blocks: crate::markdown::parse(text),
            parsed: true,
            streaming: false,
            output_tokens: None,
            duration_ms: None,
            turn_ms: None,
            timestamp_ms: None,
        }];
        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        state.update(cx, |state, _| {
            state.set_link_base(Some(std::path::PathBuf::from("/proj")))
        });
        cx.run_until_parked();

        let bounds = cx
            .debug_bounds("mention-0-0")
            .expect("the answer renders the dmg as a file chip");
        let click = gpui::point(bounds.origin.x + px(8.), bounds.origin.y + px(9.));
        cx.simulate_mouse_down(click, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(click, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            state.update(cx, |state, _| state.take_pending_open_file()),
            Some("/proj/dist/pie-crust-0.1.2.dmg".to_string()),
            "the chip click resolves against the chat's project folder"
        );
    }

    #[gpui::test]
    fn an_attached_image_boxes_below_its_bubble(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(700.)).h(px(400.)).flex().child(view(
                    &[Row::User {
                        // A path typed in the prompt text is not an attachment,
                        // so it draws no chip; the attached image still does.
                        text: "what does /Users/x/Desktop/notes.md show?".to_string(),
                        attachments: vec![
                            "/Users/x/Desktop/Screenshot 2026-12-12 at 16.36.48.png".to_string(),
                        ],
                        persisted: true,
                    }],
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let (_host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        });
        let selector: &'static str = Box::leak("mention-0-0".to_string().into_boxed_str());
        let bounds = cx
            .debug_bounds(selector)
            .expect("the attached image boxes a chip under its bubble");
        assert!(
            bounds.size.width >= px(60.),
            "the chip keeps the file name's width instead of collapsing: {}",
            bounds.size.width
        );
        let typed: &'static str = Box::leak("mention-0-1".to_string().into_boxed_str());
        assert!(
            cx.debug_bounds(typed).is_none(),
            "a path typed in the prompt draws no chip"
        );
    }

    #[gpui::test]
    fn a_leading_attachment_token_still_boxes_its_file(cx: &mut gpui::TestAppContext) {
        // A hydrated prompt carries a file attachment as a leading `@path`
        // token and nothing in `attachments`; that file keeps its chip.
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(700.)).h(px(400.)).flex().child(view(
                    &[Row::User {
                        text: "@/tmp/notes.md what is this?".to_string(),
                        attachments: Vec::new(),
                        persisted: true,
                    }],
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let (_host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        });
        let selector: &'static str = Box::leak("mention-0-0".to_string().into_boxed_str());
        assert!(
            cx.debug_bounds(selector).is_some(),
            "the leading `@path` attachment token boxes its file"
        );
    }

    #[test]
    fn a_relative_chip_resolves_against_the_project_folder() {
        use std::cell::RefCell;
        use std::rc::Rc;
        let opened = Rc::new(RefCell::new(Vec::new()));
        let captured = opened.clone();
        let mut state = TranscriptState::default();
        state.on_open_link(move |target| captured.borrow_mut().push(target.to_string()));
        state.set_link_base(Some(std::path::PathBuf::from("/proj")));
        state.open_link("dist/app.dmg");
        assert_eq!(
            state.take_pending_open_file().as_deref(),
            Some("/proj/dist/app.dmg"),
            "a relative chip resolves against the project folder"
        );
        state.open_link("/tmp/one.jsonl");
        state.open_link("https://example.com/plan");
        assert_eq!(
            opened.borrow().as_slice(),
            ["https://example.com/plan"],
            "only the URL reaches the system opener; files are recorded"
        );
        assert_eq!(
            state.take_pending_open_file().as_deref(),
            Some("/tmp/one.jsonl")
        );
        assert_eq!(state.take_pending_open_file(), None, "draining clears");
        state.open_link("image:image/png");
        assert_eq!(
            state.take_pending_open_file(),
            None,
            "an image marker names no file and records nothing"
        );
    }

    fn text_bounds_at(cx: &mut gpui::VisualTestContext, row: usize, span: usize) -> usize {
        let mut found = 0;
        for key in 0..span {
            let selector: &'static str = Box::leak(format!("text-{row}-{key}").into_boxed_str());
            if cx.debug_bounds(selector).is_some() {
                found += 1;
            }
        }
        found
    }

    #[test]
    fn only_measured_units_outside_the_window_are_skipped() {
        let rows: Vec<Row> = (0..12)
            .map(|index| user(&format!("turn {index}")))
            .collect();
        let units = units(&rows, false);
        assert_eq!(units.len(), 12, "one unit per prompt");

        let state = TranscriptState::default();
        let mut measured = VirtualRows::default();
        // Nothing measured yet: every unit must be built so it can be
        // (12 units fit the per-frame measuring budget).
        let (flags, measuring) = build_flags(&units, &rows, &state, &measured, 0., 240.);
        assert!(!measuring, "a dozen units measure within one frame");
        assert!(
            flags.iter().all(|build| *build),
            "an unmeasured row is built"
        );

        // Measure them all as 100 px; viewport 240 px, overscan two screens.
        for unit in &units {
            measured
                .heights
                .insert(fingerprint(*unit, &rows, &state), 100.);
        }
        let (flags, _) = build_flags(&units, &rows, &state, &measured, 0., 240.);
        // Window is [0 - 480, 240 + 480] = [-480, 720].
        assert!(
            flags[0] && flags[7],
            "rows up to 720 px are built: {flags:?}"
        );
        assert!(!flags[8], "a row past the overscan is skipped: {flags:?}");

        // Scrolled to the end, the far rows are skipped and the last are built.
        let max = 1200. - 240.;
        let (flags, _) = build_flags(&units, &rows, &state, &measured, -max, 240.);
        assert!(
            !flags[0],
            "the first rows are skipped at the end: {flags:?}"
        );
        assert!(flags[11], "the newest row is built: {flags:?}");
    }

    #[test]
    fn a_row_whose_content_changes_is_not_skipped() {
        let rows = vec![user("turn 0"), user("turn 1")];
        let planned = units(&rows, false);
        let state = TranscriptState::default();
        let mut measured = VirtualRows::default();
        for unit in &planned {
            measured
                .heights
                .insert(fingerprint(*unit, &rows, &state), 100.);
        }
        let max = 200.0_f32 - 240.;
        let (flags, _) = build_flags(&planned, &rows, &state, &measured, max.min(0.0), 240.);
        assert!(flags.iter().any(|build| *build), "something is built");

        // The old height is keyed by the old content; new content has no height
        // and must therefore be built.
        let changed = vec![user("turn 0"), user("a different, longer turn")];
        let units_changed = super::units(&changed, false);
        let print = fingerprint(units_changed[1], &changed, &state);
        assert!(
            measured.height(print).is_none(),
            "changed content must not reuse the old measurement"
        );
    }

    #[gpui::test]
    fn rows_far_from_the_viewport_are_not_built(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(1100.)).h(px(240.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        // 40 turns, so the transcript is many screens tall.
        let mut rows = Vec::new();
        for index in 0..40 {
            rows.push(user(&format!("question {index}")));
            let body = format!("answer {index}: {}", "a reply that takes space. ".repeat(4));
            rows.push(Row::Assistant {
                text: body.clone(),
                blocks: crate::markdown::parse(&body),
                parsed: true,
                streaming: false,
                output_tokens: None,
                duration_ms: None,
                turn_ms: None,
                timestamp_ms: None,
            });
        }

        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });

        // `add_window_view` already drew the frame that builds every unit so
        // each can be measured. The next frame spacerizes whatever is far from
        // the viewport.
        cx.update(|_window, cx| cx.notify(host.entity_id()));
        cx.run_until_parked();
        let last = 79;
        assert!(
            text_bounds_at(cx, last, 20) > 0,
            "the row at the bottom stays built"
        );
        assert_eq!(
            text_bounds_at(cx, 0, 4),
            0,
            "the first row is far above the end and is not built"
        );

        // Geometry must not move between frames: the spacers hold the place of
        // what they replaced. A drifting maximum is the jump the reader sees.
        let mut maxima = Vec::new();
        for _ in 0..4 {
            cx.update(|_window, cx| cx.notify(host.entity_id()));
            cx.run_until_parked();
            maxima.push(host.read_with(cx, |host, _| host.scroll.max_offset().height));
        }
        assert!(
            maxima.iter().all(|max| *max == maxima[0]),
            "the scroll maximum must be identical every frame: {maxima:?}"
        );

        // Scrolling to the top builds the rows that came into view.
        let state = host.read_with(cx, |host, _| host.state.clone());
        let scroll = host.read_with(cx, |host, _| host.scroll.clone());
        state.update(cx, |state, cx| state.set_following(false, cx));
        scroll.set_offset(gpui::point(px(0.), px(0.)));
        cx.update(|_window, cx| cx.notify(host.entity_id()));
        cx.run_until_parked();
        assert!(
            text_bounds_at(cx, 0, 4) > 0,
            "a row scrolled back into view is built again"
        );
        let maxima_after = host.read_with(cx, |host, _| host.scroll.max_offset().height);
        assert_eq!(
            maxima_after, maxima[0],
            "scrolling does not change the content height"
        );
    }

    #[gpui::test]
    fn a_following_transcript_starts_at_the_end(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(1100.)).h(px(240.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let mut rows = Vec::new();
        for index in 0..20 {
            rows.push(Row::User {
                text: format!("question {index}"),
                attachments: Vec::new(),
                persisted: true,
            });
            let text = format!(
                "answer {index}: {}",
                "a long reply that takes space. ".repeat(4)
            );
            rows.push(Row::Assistant {
                text: text.clone(),
                blocks: crate::markdown::parse(&text),
                parsed: true,
                streaming: false,
                output_tokens: None,
                duration_ms: None,
                turn_ms: None,
                timestamp_ms: None,
            });
        }

        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        let (offset, max) = host.read_with(cx, |host, _| {
            (host.scroll.offset().y, host.scroll.max_offset().height)
        });
        assert!(max > px(0.), "the content overflows: {max:?}");
        assert_eq!(offset, -max, "the first frame is already at the newest row");

        // Being at the scroll maximum is not enough: the content height must
        // include the last answer. It used to be under-measured by the flex
        // wrapper, so the tail stayed clipped at the maximum.
        let last_row = 39;
        let mut found = 0;
        let mut bottom = px(0.);
        for key in 0..400 {
            let selector: &'static str =
                Box::leak(format!("text-{last_row}-{key}").into_boxed_str());
            if let Some(bounds) = cx.debug_bounds(selector) {
                found += 1;
                bottom = bottom.max(bounds.bottom());
            }
        }
        assert!(found > 0, "the last answer rendered selectable text");
        assert!(
            bottom <= px(240.),
            "the end of the last answer is inside the viewport, not clipped below it: {bottom:?}"
        );
    }

    #[gpui::test]
    fn expanding_a_card_above_the_reader_keeps_the_read_text_still(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(1100.)).h(px(240.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        fn answer(index: usize) -> Row {
            let text = format!("answer {index}: {}", "a reply that takes space. ".repeat(4));
            Row::Assistant {
                blocks: crate::markdown::parse(&text),
                parsed: true,
                text,
                streaming: false,
                output_tokens: None,
                duration_ms: None,
                turn_ms: None,
                timestamp_ms: None,
            }
        }

        // Turn 0 carries eight tool steps behind its Activity card so the
        // card has room to grow; every later turn is a prompt and an answer.
        let mut rows = vec![Row::User {
            text: "question 0".to_string(),
            attachments: Vec::new(),
            persisted: true,
        }];
        for id in 0..8 {
            rows.push(Row::Tool {
                id: format!("call-{id}"),
                name: "read".to_string(),
                detail: format!("/tmp/file-{id}.rs"),
                status: ToolStatus::Done,
                output: String::new(),
            });
        }
        rows.push(answer(0));
        for index in 1..16 {
            rows.push(Row::User {
                text: format!("question {index}"),
                attachments: Vec::new(),
                persisted: true,
            });
            rows.push(answer(index));
        }

        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        let scroll = host.read_with(cx, |host, _| host.scroll.clone());

        // Settle at the bottom first so every unit is measured, then park
        // the view in the middle of the transcript.
        for _ in 0..3 {
            cx.update(|_window, cx| cx.notify(host.entity_id()));
            cx.run_until_parked();
        }
        let max = scroll.max_offset().height;
        assert!(max > px(1000.), "the content overflows by screens: {max:?}");
        state.update(cx, |state, cx| state.set_following(false, cx));
        scroll.set_offset(gpui::point(px(0.), px(-f32::from(max) / 2.)));
        for _ in 0..3 {
            cx.update(|_window, cx| cx.notify(host.entity_id()));
            cx.run_until_parked();
        }
        // Turn 8's answer is row 25 (turn 0 occupies rows 0..10); it sits
        // near the parked middle, inside the built overscan.
        let selector: &'static str = "text-25-0";
        let before = cx
            .debug_bounds(selector)
            .expect("the anchor answer is built around the parked view");
        let offset_before = scroll.offset().y;

        // Expand the first turn's Activity card, far above the reader. The
        // growth above the viewport must be scrolled away so the text the
        // reader is looking at stays put.
        state.update(cx, |state, cx| {
            state.set_activity_open("activity-1".to_string(), true, cx);
        });
        for _ in 0..4 {
            cx.update(|_window, cx| cx.notify(host.entity_id()));
            cx.run_until_parked();
        }

        let after = cx
            .debug_bounds(selector)
            .expect("the anchor answer stays built around the parked view");
        assert!(
            after.top() >= before.top() - px(2.) && after.top() <= before.top() + px(2.),
            "expanding a card above the reader must not move the read text: {before:?} -> {after:?}"
        );
        assert!(
            scroll.offset().y < offset_before - px(20.),
            "the offset compensates by the growth above: {offset_before:?} -> {:?}",
            scroll.offset().y
        );
    }

    #[gpui::test]
    fn resizing_the_window_keeps_the_read_text_still(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
            width: gpui::Pixels,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .w(self.width)
                    .h(px(240.))
                    .flex()
                    .flex_col()
                    .child(view(
                        &self.rows,
                        &self.scroll,
                        &self.state,
                        None,
                        None,
                        &self.focus,
                        false,
                        &crate::theme::light(),
                        cx,
                    ))
            }
        }

        let mut rows = Vec::new();
        for index in 0..16 {
            rows.push(Row::User {
                text: format!("question {index}"),
                attachments: Vec::new(),
                persisted: true,
            });
            let text = format!(
                "answer {index}: {}\n\nsecond paragraph of answer {index}: {}\n\nthird paragraph closing answer {index}.",
                "a reply that takes space. ".repeat(12),
                "more words follow here. ".repeat(8)
            );
            rows.push(Row::Assistant {
                blocks: crate::markdown::parse(&text),
                parsed: true,
                text,
                streaming: false,
                output_tokens: None,
                duration_ms: None,
                turn_ms: None,
                timestamp_ms: None,
            });
        }

        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
            width: px(1100.),
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        let scroll = host.read_with(cx, |host, _| host.scroll.clone());

        for _ in 0..3 {
            cx.update(|_window, cx| cx.notify(host.entity_id()));
            cx.run_until_parked();
        }
        let max = scroll.max_offset().height;
        assert!(max > px(1000.), "the content overflows by screens: {max:?}");
        state.update(cx, |state, cx| state.set_following(false, cx));
        scroll.set_offset(gpui::point(px(0.), px(-f32::from(max) / 2.)));
        for _ in 0..3 {
            cx.update(|_window, cx| cx.notify(host.entity_id()));
            cx.run_until_parked();
        }

        // Find the block straddling the viewport's top edge: anchoring holds
        // the content at that line still (changes below the line, between
        // the line and a reader's eye lower down, still move what is below
        // them — that is the documented limit of top-line anchoring).
        let mut chosen: Option<(&'static str, gpui::Bounds<gpui::Pixels>)> = None;
        for row in 0..32 {
            for key in 0..3 {
                let selector: &'static str =
                    Box::leak(format!("text-{row}-{key}").into_boxed_str());
                if let Some(bounds) = cx.debug_bounds(selector)
                    && bounds.top() <= px(0.)
                    && bounds.bottom() > px(0.)
                {
                    chosen = Some((selector, bounds));
                    break;
                }
            }
            if chosen.is_some() {
                break;
            }
        }
        let (selector, before) = chosen.expect("a block straddles the top edge of the view");
        let offset_before = scroll.offset().y;

        // Narrow the window: every row rewraps taller, the settled heights
        // above the reader change, and the entries are re-measured over a
        // couple of frames. The read block must end where it started.
        host.update(cx, |host, cx| {
            host.width = px(620.);
            cx.notify();
        });
        for _ in 0..6 {
            cx.update(|_window, cx| cx.notify(host.entity_id()));
            cx.run_until_parked();
        }

        let after = cx
            .debug_bounds(selector)
            .expect("the read block stays built");
        let max_after = scroll.max_offset().height;
        assert!(
            max_after > max + px(50.),
            "the narrower width really rewraps taller: {max:?} -> {max_after:?}"
        );
        assert!(
            after.top() >= before.top() - px(2.) && after.top() <= before.top() + px(2.),
            "resizing must not move the read text: {before:?} -> {after:?}"
        );
        assert!(
            scroll.offset().y < offset_before - px(20.),
            "the offset compensates for the taller rewrap above: {offset_before:?} -> {:?}",
            scroll.offset().y
        );
    }

    #[gpui::test]
    fn scrolling_up_stops_pulling_the_transcript_down(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, ScrollDelta, TouchPhase, point};

        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(600.)).h(px(240.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    true,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        fn tool(id: usize) -> Row {
            Row::Tool {
                id: format!("call-{id}"),
                name: "read".to_string(),
                detail: format!("/tmp/file-{id}.rs"),
                status: ToolStatus::Done,
                output: String::new(),
            }
        }
        let mut rows = vec![Row::User {
            text: "keep going".to_string(),
            attachments: Vec::new(),
            persisted: true,
        }];
        for id in 0..20 {
            rows.push(tool(id));
        }
        rows.push(Row::Assistant {
            text:
                "## Still working\n\nThe newest activity should stay visible while the turn runs."
                    .to_string(),
            blocks: crate::markdown::parse(
                "## Still working\n\nThe newest activity should stay visible while the turn runs.",
            ),
            parsed: true,
            streaming: true,
            output_tokens: None,
            duration_ms: None,
            turn_ms: None,
            timestamp_ms: None,
        });

        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        assert!(
            cx.update(|_window, cx| state.read(cx).following()),
            "following by default"
        );

        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(200.), px(120.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(40.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });

        assert!(
            !cx.update(|_window, cx| state.read(cx).following()),
            "an upward wheel stops the auto-follow"
        );

        // Returning to the end resumes following, regardless of wheel sign.
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(200.), px(120.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-500.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });
        assert!(
            cx.update(|_window, cx| state.read(cx).following()),
            "scrolling back to the bottom follows again"
        );
    }

    #[gpui::test]
    fn small_upward_wheels_move_off_the_bottom(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, ScrollDelta, TouchPhase, point};

        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(600.)).h(px(240.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    true,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let mut rows = vec![Row::User {
            text: "keep going".to_string(),
            attachments: Vec::new(),
            persisted: true,
        }];
        for id in 0..20 {
            rows.push(Row::Tool {
                id: format!("call-{id}"),
                name: "read".to_string(),
                detail: format!("/tmp/file-{id}.rs"),
                status: ToolStatus::Done,
                output: String::new(),
            });
        }
        rows.push(Row::Assistant {
            text:
                "## Still working\n\nThe newest activity should stay visible while the turn runs."
                    .to_string(),
            blocks: crate::markdown::parse(
                "## Still working\n\nThe newest activity should stay visible while the turn runs.",
            ),
            parsed: true,
            streaming: true,
            output_tokens: None,
            duration_ms: None,
            turn_ms: None,
            timestamp_ms: None,
        });

        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        let scroll = host.read_with(cx, |host, _| host.scroll.clone());
        let max = scroll.max_offset().height;
        assert!(max > px(100.), "the content overflows: {max:?}");
        assert_eq!(scroll.offset().y, -max, "starts pinned at the bottom");

        // A trackpad sends many small deltas, not one big leap. Each one on
        // its own stays inside the 24 px at-bottom band, so a position-only
        // follow check pins the view straight back and the gesture never
        // accumulates: the transcript feels unresponsive to scrolling until
        // a swipe happens to exceed the band in a single event.
        for _ in 0..10 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: point(px(200.), px(120.)),
                delta: ScrollDelta::Pixels(point(px(0.), px(5.))),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            cx.run_until_parked();
        }

        let offset = scroll.offset().y;
        assert!(
            offset > -max + px(24.),
            "ten 5 px upward wheels move the view off the bottom: offset {offset:?}, max {max:?}"
        );
        assert!(
            !cx.update(|_window, cx| state.read(cx).following()),
            "scrolling up stops following, however small the steps"
        );
    }

    #[gpui::test]
    fn scrolling_up_after_a_prepend_keeps_moving_up(cx: &mut gpui::TestAppContext) {
        // Regression (user report, 2026-12-14): after revealing older
        // history the reader could not scroll up at all — the view
        // kept snapping back toward the bottom. The reveal prepends
        // units (and measures them over following frames while the
        // anchor compensates); scrolling up through that must stick.
        use gpui::{Modifiers, ScrollDelta, TouchPhase, point};

        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }
        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(600.)).h(px(240.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }
        fn batch(from: usize, count: usize) -> Vec<Row> {
            let mut rows = Vec::new();
            for index in from..from + count {
                rows.push(Row::User {
                    text: format!("prompt {index}"),
                    attachments: Vec::new(),
                    persisted: true,
                });
                rows.push(Row::Assistant {
                    text: format!("reply {index} with enough words to take a few lines of vertical space in the transcript column"),
                    blocks: crate::markdown::parse(&format!("reply {index} with enough words to take a few lines of vertical space in the transcript column")),
                    parsed: true,
                    streaming: false,
                    output_tokens: None,
                    duration_ms: None,
                    turn_ms: None,
                    timestamp_ms: None,
                });
            }
            rows
        }
        let older = batch(0, 15);
        let newer = batch(15, 15);
        let mut all = older.clone();
        all.extend(newer.clone());

        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows: newer,
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        let scroll = host.read_with(cx, |host, _| host.scroll.clone());
        cx.run_until_parked();
        let first_max = scroll.max_offset().height;
        assert!(
            first_max > px(100.),
            "initial window overflows: {first_max:?}"
        );

        // Reveal: prepend the older batch (the Load-older path swaps
        // the whole row set), then scroll up repeatedly. The offset
        // must keep decreasing (moving up) and stay off the bottom.
        host.update(cx, |host, cx| {
            host.rows = all;
            cx.notify();
        });
        cx.run_until_parked();
        let mut offsets = vec![scroll.offset().y];
        for _ in 0..8 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: point(px(200.), px(120.)),
                delta: ScrollDelta::Pixels(point(px(0.), px(40.))),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            cx.run_until_parked();
            offsets.push(scroll.offset().y);
        }
        // Offset is negative: scrolling toward older rows moves it
        // UP toward zero. Each upward wheel must increase it.
        let strictly_up = offsets.windows(2).all(|pair| pair[1] > pair[0]);
        assert!(
            strictly_up,
            "each upward wheel after a prepend moves up: {offsets:?}"
        );
        assert!(
            !cx.update(|_window, cx| state.read(cx).following()),
            "scrolling up after a reveal stops following"
        );
    }

    #[gpui::test]
    fn scrolling_up_survives_a_transient_zero_max_offset_flip(cx: &mut gpui::TestAppContext) {
        // Regression (user report, 2026-12-14, real-app sequence): the
        // host re-arms following whenever a frame reads
        // `max_offset <= 1px` ("no scroll range"). During a history
        // reveal the scroll bounds are stale for a frame and can read
        // ~0 while a swipe is in flight — the flip then pins the
        // view back to the bottom and the swipe is cancelled. The
        // kit-level guard: once the reader leaves the bottom, a
        // zero-range frame must not silently re-follow them.
        use gpui::{Modifiers, ScrollDelta, TouchPhase, point};

        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }
        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(600.)).h(px(240.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }
        fn batch(from: usize, count: usize) -> Vec<Row> {
            let mut rows = Vec::new();
            for index in from..from + count {
                rows.push(Row::User {
                    text: format!("prompt {index}"),
                    attachments: Vec::new(),
                    persisted: true,
                });
                rows.push(Row::Assistant {
                    text: format!("reply {index} with enough words to take a few lines of vertical space in the transcript column"),
                    blocks: crate::markdown::parse(&format!("reply {index} with enough words to take a few lines of vertical space in the transcript column")),
                    parsed: true,
                    streaming: false,
                    output_tokens: None,
                    duration_ms: None,
                    turn_ms: None,
                    timestamp_ms: None,
                });
            }
            rows
        }
        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows: batch(0, 30),
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        let scroll = host.read_with(cx, |host, _| host.scroll.clone());
        cx.run_until_parked();
        assert!(scroll.max_offset().height > px(100.));

        // Scroll up off the bottom...
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(200.), px(120.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(120.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });
        cx.run_until_parked();
        assert!(!cx.update(|_window, cx| state.read(cx).following()));
        let before = scroll.offset().y;

        // ...then the host's zero-range flip fires during a reveal
        // frame (bounds stale). The reader's intent must survive it:
        // following stays off, and the next wheel still moves up.
        state.update(cx, |state, cx| state.note_zero_range_frame(true, cx));
        cx.run_until_parked();
        assert!(
            !cx.update(|_window, cx| state.read(cx).following()),
            "a transient zero-range frame must not re-follow a reader who left the bottom"
        );
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(200.), px(120.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(40.))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });
        cx.run_until_parked();
        assert!(
            scroll.offset().y > before,
            "still scrolling up after the flip frame: {} -> {}",
            before,
            scroll.offset().y
        );
    }

    #[gpui::test]
    fn copying_a_reply_takes_the_selection_when_it_has_one(cx: &mut gpui::TestAppContext) {
        let state = cx.new(|_| TranscriptState::default());
        state.update(cx, |state, _| {
            state.select_from(3, 9, 0, "first draft".to_string());
            state.select_to(3, 9, 5, "first draft");
        });
        state.update(cx, |state, cx| {
            state.copy(3, "first draft, second pass".to_string(), cx);
        });
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("first")
        );
        assert!(cx.update(|cx| state.read(cx).is_copied(3)));

        // A copy from another row falls back to that row's whole text.
        state.update(cx, |state, cx| state.copy(4, "other reply".to_string(), cx));
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("other reply")
        );
        assert!(cx.update(|cx| state.read(cx).is_copied(4)));
    }

    #[gpui::test]
    fn right_clicking_rendered_text_opens_the_menu_and_copy_shows_the_pill(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(1100.)).h(px(400.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let text = "the quick fox jumps";
        let rows = vec![Row::Assistant {
            blocks: crate::markdown::parse(text),
            parsed: true,
            text: text.to_string(),
            streaming: false,
            output_tokens: None,
            duration_ms: None,
            turn_ms: None,
            timestamp_ms: None,
        }];
        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        // Park at the top: following starts pinned to the bottom, where
        // the only block may sit below the first line.
        state.update(cx, |state, cx| state.set_following(false, cx));
        host.read_with(cx, |host, _| {
            host.scroll.set_offset(gpui::point(px(0.), px(0.)))
        });
        cx.run_until_parked();

        let bounds = cx
            .debug_bounds("text-0-0")
            .expect("the reply's first block is rendered");
        let click = gpui::point(bounds.origin.x + px(42.), bounds.origin.y + px(4.));
        cx.simulate_mouse_down(click, gpui::MouseButton::Right, gpui::Modifiers::default());
        cx.run_until_parked();

        let (menu, selected) = host.read_with(cx, |host, cx| {
            let state = host.state.read(cx);
            (
                state.context_menu().map(|menu| menu.position),
                state.selected_text(),
            )
        });
        assert_eq!(menu, Some(click), "the menu anchors at the right-click");
        assert_eq!(selected.as_deref(), Some("quick"));

        state.update(cx, |state, cx| state.finish_context_menu("copy", cx));
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("quick")
        );
        assert!(
            cx.debug_bounds("transcript-copied").is_some(),
            "the Copied pill paints after a menu copy"
        );
    }

    #[gpui::test]
    fn the_hover_pencil_and_row_menu_offer_edit_only_on_stored_prompts(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
            prompt_rewind: bool,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .w(px(1100.))
                    .h(px(400.))
                    .flex()
                    .flex_col()
                    .child(view_with_prompt_rewind(
                        &self.rows,
                        &self.scroll,
                        &self.state,
                        None,
                        None,
                        &self.focus,
                        false,
                        self.prompt_rewind,
                        &crate::theme::light(),
                        cx,
                    ))
            }
        }

        let rows = vec![
            Row::User {
                text: "stored prompt".to_string(),
                attachments: Vec::new(),
                persisted: true,
            },
            Row::User {
                text: "optimistic".to_string(),
                attachments: Vec::new(),
                persisted: false,
            },
        ];
        let (host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
            prompt_rewind: true,
        });
        let state = host.read_with(cx, |host, _| host.state.clone());
        cx.run_until_parked();

        // The stored prompt carries the pencil; the optimistic row has no
        // action at all.
        let pencil = cx
            .debug_bounds("prompt-edit-0")
            .expect("a stored prompt carries the hover pencil");
        assert!(
            cx.debug_bounds("prompt-edit-1").is_none(),
            "the optimistic row of a just-sent prompt has no action"
        );
        let click = gpui::point(pencil.origin.x + px(12.), pencil.origin.y + px(12.));
        cx.simulate_mouse_down(click, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(click, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            state.update(cx, |state, _| state.take_pending_edit_prompt()),
            Some(0),
            "the pencil hands its row to the host"
        );

        // Right-clicking the bubble's own padding opens the row's menu with
        // the row attached (its text blocks carry the row themselves).
        let bubble = cx
            .debug_bounds("prompt-bubble-0")
            .expect("the stored prompt bubble is rendered");
        let right_click = gpui::point(
            bubble.origin.x + bubble.size.width - px(2.),
            bubble.origin.y + px(6.),
        );
        cx.simulate_mouse_down(
            right_click,
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        assert_eq!(
            host.read_with(cx, |host, cx| {
                host.state.read(cx).context_menu().and_then(|menu| menu.row)
            }),
            Some(0),
            "the row menu carries the right-clicked prompt"
        );
        state.update(cx, |state, cx| state.finish_context_menu("edit-prompt", cx));
        assert_eq!(
            state.update(cx, |state, _| state.take_pending_edit_prompt()),
            Some(0),
            "Edit prompt hands the row to the host"
        );
        assert!(host.read_with(cx, |host, cx| host.state.read(cx).context_menu().is_none()));

        // With the host's flag off (busy, Command Code), no pencil paints.
        let (_host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows: vec![Row::User {
                text: "stored prompt".to_string(),
                attachments: Vec::new(),
                persisted: true,
            }],
            prompt_rewind: false,
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("prompt-edit-0").is_none());
    }

    #[test]
    fn a_word_range_finds_the_word_at_an_offset() {
        assert_eq!(word_range_at("the quick fox", 5), Some(4..9));
        // Just past the last letter (the hit test rounds to the nearer
        // side of a glyph) still lands in the word.
        assert_eq!(word_range_at("the quick fox", 9), Some(4..9));
        assert_eq!(word_range_at("the quick fox", 3), Some(0..3));
        assert_eq!(word_range_at("the quick fox", 12), Some(10..13));
        // Whitespace and punctuation select nothing, and an offset past
        // the end clamps instead of panicking.
        assert_eq!(word_range_at("a  b", 2), None);
        assert_eq!(word_range_at("end.", 4), None);
        assert_eq!(word_range_at("end", 99), Some(0..3));
    }

    #[gpui::test]
    fn right_clicking_a_word_selects_it_and_copying_flashes_the_pill(
        cx: &mut gpui::TestAppContext,
    ) {
        let state = cx.new(|_| TranscriptState::default());
        // Right-click inside "quick" (byte 5), near the window corner so
        // the clamp is exercised too.
        state.update(cx, |state, cx| {
            state.open_context_menu(
                1,
                0,
                5,
                "the quick fox".to_string(),
                gpui::point(px(790.), px(590.)),
                gpui::size(px(800.), px(600.)),
                cx,
            );
        });
        let (selected, menu) = cx.update(|cx| {
            let state = state.read(cx);
            (
                state.selected_text(),
                state.context_menu().map(|menu| menu.position),
            )
        });
        assert_eq!(selected.as_deref(), Some("quick"));
        assert_eq!(
            menu,
            Some(gpui::point(px(800. - 218.), px(600. - 114.))),
            "the menu clamps inside the viewport (sized for the tallest row menu)"
        );

        // Running Copy closes the menu, writes the word, and shows the pill.
        state.update(cx, |state, cx| state.finish_context_menu("copy", cx));
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("quick")
        );
        assert!(cx.update(|cx| state.read(cx).selection_copied()));
        assert!(cx.update(|cx| state.read(cx).context_menu().is_none()));
    }

    #[gpui::test]
    fn right_clicking_inside_a_selection_keeps_it(cx: &mut gpui::TestAppContext) {
        let state = cx.new(|_| TranscriptState::default());
        state.update(cx, |state, _| {
            state.select_from(2, 0, 0, "alpha beta gamma".to_string());
            state.select_to(2, 0, 10, "alpha beta gamma");
            state.end_selection();
        });
        state.update(cx, |state, cx| {
            state.open_context_menu(
                2,
                0,
                7,
                "alpha beta gamma".to_string(),
                gpui::point(px(10.), px(10.)),
                gpui::size(px(800.), px(600.)),
                cx,
            );
        });
        assert_eq!(
            cx.update(|cx| state.read(cx).selected_text()).as_deref(),
            Some("alpha beta")
        );
        // Outside it, the word under the pointer takes over.
        state.update(cx, |state, cx| {
            state.open_context_menu(
                2,
                0,
                12,
                "alpha beta gamma".to_string(),
                gpui::point(px(10.), px(10.)),
                gpui::size(px(800.), px(600.)),
                cx,
            );
        });
        assert_eq!(
            cx.update(|cx| state.read(cx).selected_text()).as_deref(),
            Some("gamma")
        );
    }

    #[gpui::test]
    fn select_all_covers_every_registered_block(cx: &mut gpui::TestAppContext) {
        let state = cx.new(|_| TranscriptState::default());
        state.update(cx, |state, _| {
            state
                .block_texts
                .borrow_mut()
                .insert((0, 0), "first".to_string());
            state
                .block_texts
                .borrow_mut()
                .insert((0, 1), "second".to_string());
        });
        state.update(cx, |state, cx| state.select_all(cx));
        assert_eq!(
            cx.update(|cx| state.read(cx).selected_text()).as_deref(),
            Some("first\nsecond")
        );
    }

    #[test]
    fn a_drag_selects_text_within_one_block() {
        let mut state = TranscriptState::default();
        state.select_from(2, 7, 0, "hello world".to_string());
        state.select_to(2, 7, 5, "hello world");
        state.end_selection();
        assert_eq!(state.selected_text().as_deref(), Some("hello"));
        assert_eq!(
            state.selection().map(|selection| selection.anchor.row),
            Some(2)
        );

        // Dragging backwards keeps the range ordered.
        state.select_from(2, 7, 5, "hello world".to_string());
        state.select_to(2, 7, 2, "hello world");
        state.end_selection();
        assert_eq!(state.selected_text().as_deref(), Some("llo"));
        assert!(state.selection().is_some(), "a non-empty range survives");
    }

    #[test]
    fn a_drag_across_blocks_selects_everything_between() {
        let mut state = TranscriptState::default();
        // Block (4, 0) and block (4, 1) of the same reply, registered as
        // the render registers them.
        state
            .block_texts
            .borrow_mut()
            .insert((4, 0), "Paragraph one ends.".to_string());
        state
            .block_texts
            .borrow_mut()
            .insert((4, 1), "Paragraph two starts.".to_string());

        state.select_from(4, 0, 12, "Paragraph one ends.".to_string());
        state.select_to(4, 1, 9, "Paragraph two starts.");
        state.end_selection();

        let text = state
            .selected_text()
            .expect("a cross-block drag selects text");
        assert_eq!(text, "e ends.\nParagraph");
        // The highlight paints whole blocks between the endpoints.
        let selection = state.selection().expect("the selection");
        assert_eq!(
            selection.range_in(4, 0, "Paragraph one ends."),
            Some(12..19)
        );
        assert_eq!(
            selection.range_in(4, 1, "Paragraph two starts."),
            Some(0..9)
        );
        assert_eq!(selection.range_in(4, 2, "unrelated"), None);
    }

    #[test]
    fn a_selection_survives_a_rewrite_that_only_appends() {
        let mut state = TranscriptState::default();
        state.select_from(1, 0, 0, "hello".to_string());
        state.select_to(1, 0, 5, "hello");
        state.end_selection();

        // Streaming grows the block; the taken prefix still matches, so
        // the selection tracks the text instead of dying mid-drag.
        let mut grown = HashMap::new();
        grown.insert((1, 0), "hello, and more".to_string());
        state.refresh_blocks(&grown);
        assert_eq!(state.selected_text().as_deref(), Some("hello"));
    }

    #[test]
    fn a_rewrite_under_the_selection_retires_it_deliberately() {
        let mut state = TranscriptState::default();
        state.select_from(1, 0, 0, "hello world".to_string());
        state.select_to(1, 0, 5, "hello world");
        state.end_selection();
        assert!(state.selection().is_some());

        // The block is rewritten (not appended to): the prefix check fails,
        // the selection is cleared, and ⌘C copies nothing stale.
        let mut rewritten = HashMap::new();
        rewritten.insert((1, 0), "goodbye world".to_string());
        state.refresh_blocks(&rewritten);
        assert!(state.selection().is_none(), "retired visibly, not stale");
        assert_eq!(state.selected_text(), None);
    }

    #[test]
    fn select_all_survives_the_first_scroll() {
        // Regression (audit, 2026-12-14): Select All anchored on the
        // outermost built rows — the first blocks the render window
        // drops when the reader scrolls — so `refresh_blocks` retired
        // the selection on the first scroll and ⌘C copied nothing.
        // The selection now clips to the rows still built.
        let mut state = TranscriptState::default();
        for (row, text) in [(0usize, "alpha"), (1, "bravo"), (2, "charlie")] {
            state
                .block_texts
                .borrow_mut()
                .insert((row, 0), text.to_string());
        }
        // What select_all sets over those three blocks.
        state.selection = Some(TextSelection {
            anchor: SelectionPoint {
                row: 0,
                key: 0,
                offset: 0,
            },
            head: SelectionPoint {
                row: 2,
                key: 0,
                offset: "charlie".len(),
            },
            anchor_text: "alpha".to_string(),
            head_text: "charlie".to_string(),
        });

        // The reader scrolls down a screen: row 0 leaves the window.
        let mut scrolled = HashMap::new();
        scrolled.insert((1, 0), "bravo".to_string());
        scrolled.insert((2, 0), "charlie".to_string());
        state.refresh_blocks(&scrolled);
        assert_eq!(
            state.selected_text().as_deref(),
            Some("bravo\ncharlie"),
            "the selection clips to what is still built instead of dying"
        );

        // And scrolling back up: a fully off-screen selection retires.
        let mut elsewhere = HashMap::new();
        elsewhere.insert((9, 0), "unrelated".to_string());
        state.refresh_blocks(&elsewhere);
        assert!(state.selection().is_none(), "no overlap left: retired");
    }

    #[test]
    fn a_click_without_a_drag_clears_the_selection() {
        let mut state = TranscriptState::default();
        state.select_from(0, 1, 4, "some text".to_string());
        state.end_selection();
        assert!(state.selection().is_none());
        assert_eq!(state.selected_text(), None);
    }

    fn anchor_baseline(
        fingerprints: Vec<u64>,
        anchor_unit: usize,
        anchor_top: f32,
    ) -> ScrollAnchorBaseline {
        ScrollAnchorBaseline {
            fingerprints,
            header_height: 0.,
            anchor_unit,
            anchor_top,
            anchor_sub_idx: None,
            anchor_sub_top: 0.,
            anchor_sub_count: 0,
            anchor_block_idx: None,
            anchor_block_top: 0.,
        }
    }

    #[test]
    fn anchoring_scrolls_away_height_that_arrives_above_the_reader() {
        // History prepended above the anchor unit: its fingerprint is found
        // at its new index, and the delta is the new units' height.
        let baseline = anchor_baseline(vec![10, 11, 12], 1, COLUMN_TOP + 100.);
        let units = vec![
            Unit::Prompt { row: 0 },
            Unit::Prompt { row: 1 },
            Unit::Prompt { row: 2 },
        ];
        let delta = anchor_delta(
            &baseline,
            &units,
            &[99, 10, 11],
            &[Some(50.), Some(100.), Some(80.)],
            &HashMap::new(),
            &HashMap::new(),
            Some(700.),
            0.,
        );
        assert_eq!(delta, Some(50.));
    }

    #[test]
    fn anchoring_ignores_growth_below_the_reader() {
        // The anchor unit and everything under it changed height; the text
        // under the reader's eye did not move, so neither does the offset.
        let baseline = anchor_baseline(vec![10, 11, 12], 1, COLUMN_TOP + 100.);
        let units = vec![
            Unit::Prompt { row: 0 },
            Unit::Prompt { row: 1 },
            Unit::Prompt { row: 2 },
        ];
        let delta = anchor_delta(
            &baseline,
            &units,
            &[10, 11, 12],
            &[Some(100.), Some(80.), Some(999.)],
            &HashMap::new(),
            &HashMap::new(),
            Some(700.),
            0.,
        );
        assert_eq!(delta, Some(0.));
    }

    #[test]
    fn anchoring_waits_for_the_heights_above_to_be_measured() {
        // An unmeasured unit above the anchor means the new layout is not
        // known yet; compensating now would be guessing.
        let baseline = anchor_baseline(vec![10, 11], 1, COLUMN_TOP + 100.);
        let units = vec![Unit::Prompt { row: 0 }, Unit::Prompt { row: 1 }];
        let delta = anchor_delta(
            &baseline,
            &units,
            &[10, 11],
            &[None, Some(80.)],
            &HashMap::new(),
            &HashMap::new(),
            Some(700.),
            0.,
        );
        assert_eq!(delta, None);
    }

    #[test]
    fn anchoring_sees_a_card_expanding_inside_the_anchor_turn() {
        // The reader's eye is in the answer (child 1); the card above it
        // (child 0) grew, moving the answer's top by the growth.
        let mut baseline = anchor_baseline(vec![20], 0, COLUMN_TOP);
        baseline.anchor_sub_idx = Some(1);
        baseline.anchor_sub_top = 44.;
        baseline.anchor_sub_count = 2;
        let units = vec![Unit::Turn {
            start: 5,
            end: 9,
            live: false,
        }];
        let mut turn_children = HashMap::new();
        turn_children.insert(
            5,
            TurnChildren {
                fingerprint: 21,
                width: 700.,
                tops: vec![0., 376.],
                heights: vec![362., 100.],
                rows: vec![None, Some(8)],
            },
        );
        let delta = anchor_delta(
            &baseline,
            &units,
            &[21],
            &[Some(500.)],
            &turn_children,
            &HashMap::new(),
            Some(700.),
            0.,
        );
        assert_eq!(delta, Some(332.));
    }

    #[test]
    fn anchoring_sees_a_rewrap_above_the_read_block() {
        // Same content at a new width: the card rewrapped a little and the
        // answer's first block a little more; the read block's top relative
        // to the unit is the sum, replacing the child-level delta.
        let mut baseline = anchor_baseline(vec![20], 0, COLUMN_TOP);
        baseline.anchor_sub_idx = Some(1);
        baseline.anchor_sub_top = 44.;
        baseline.anchor_sub_count = 2;
        baseline.anchor_block_idx = Some(1);
        baseline.anchor_block_top = 44. + 32.;
        let units = vec![Unit::Turn {
            start: 5,
            end: 9,
            live: false,
        }];
        let mut turn_children = HashMap::new();
        turn_children.insert(
            5,
            TurnChildren {
                fingerprint: 20,
                width: 700.,
                tops: vec![0., 50.],
                heights: vec![36., 120.],
                rows: vec![None, Some(8)],
            },
        );
        let mut assistant_children = HashMap::new();
        assistant_children.insert(
            8,
            AssistantChildren {
                fingerprint: 20,
                width: 700.,
                tops: vec![0., 44.],
                heights: vec![34., 60.],
            },
        );
        let delta = anchor_delta(
            &baseline,
            &units,
            &[20],
            &[Some(200.)],
            &turn_children,
            &assistant_children,
            Some(700.),
            0.,
        );
        assert_eq!(delta, Some(18.));
    }

    #[test]
    fn anchoring_includes_the_header_height_in_predicted_tops() {
        // The gate header sits above the first unit: a baseline taken
        // under it anchors at COLUMN_TOP + header + preceding units.
        // History prepended below the header moves the anchor by
        // exactly the new units' height — no header double-count.
        let mut baseline = anchor_baseline(vec![10, 11, 12], 1, COLUMN_TOP + 40. + 100.);
        baseline.header_height = 40.;
        let units = vec![
            Unit::Prompt { row: 0 },
            Unit::Prompt { row: 1 },
            Unit::Prompt { row: 2 },
        ];
        let delta = anchor_delta(
            &baseline,
            &units,
            &[99, 10, 11],
            &[Some(50.), Some(100.), Some(80.)],
            &HashMap::new(),
            &HashMap::new(),
            Some(700.),
            40.,
        );
        assert_eq!(delta, Some(50.));
    }

    #[test]
    fn anchoring_refuses_a_baseline_from_a_different_header() {
        // The gate appeared or vanished between frames: the baseline
        // describes another layout, so no compensation is applied
        // (applying one was the shimmer: offset ping-ponging by the
        // header's height every frame).
        let mut baseline = anchor_baseline(vec![10, 11], 1, COLUMN_TOP + 100.);
        baseline.header_height = 40.;
        let units = vec![Unit::Prompt { row: 0 }, Unit::Prompt { row: 1 }];
        let delta = anchor_delta(
            &baseline,
            &units,
            &[10, 11],
            &[Some(100.), Some(80.)],
            &HashMap::new(),
            &HashMap::new(),
            Some(700.),
            0.,
        );
        assert_eq!(delta, None);
    }

    #[test]
    fn recording_skips_the_header_child() {
        // The column's first child is the gate, not a unit: recording
        // it under the first unit's fingerprint shifts every height
        // by one (the shimmer's other half).
        let mut rows = VirtualRows::default();
        let bounds = |top: f32, height: f32| gpui::Bounds {
            origin: gpui::point(gpui::px(0.), gpui::px(top)),
            size: gpui::size(gpui::px(700.), gpui::px(height)),
        };
        rows.record(
            &[10, 11],
            &[bounds(0., 42.), bounds(42., 100.), bounds(142., 80.)],
            true,
            &[true, true],
        );
        assert_eq!(rows.header_height, Some(42.));
        assert_eq!(rows.height(10), Some(100.));
        assert_eq!(rows.height(11), Some(80.));

        // Without a header, children are units from the first.
        let mut plain = VirtualRows::default();
        plain.record(&[10], &[bounds(0., 100.)], false, &[true]);
        assert_eq!(plain.height(10), Some(100.));
        assert_eq!(plain.header_height, None);
    }

    #[test]
    fn the_answer_is_the_last_reply_with_no_tool_after_it() {
        let turn = vec![
            reply("Looking.", false),
            tool(),
            reply("Updating.", false),
            tool(),
            reply("Done.", false),
        ];
        assert_eq!(answer_offset(&turn), Some(4));

        let turn = vec![reply("Looking.", false), tool()];
        assert_eq!(answer_offset(&turn), None, "work with no answer");
    }

    #[test]
    fn the_live_window_keeps_the_five_newest_steps() {
        assert_eq!(hidden_steps(8, false), 3);
        assert_eq!(hidden_steps(3, false), 0);
        assert_eq!(hidden_steps(8, true), 0);
    }

    #[test]
    fn every_turn_keeps_its_footer() {
        let rows = vec![
            user("one"),
            reply("first", false),
            user("two"),
            tool(),
            reply("second", false),
            reply("still going", true),
        ];
        let footers = turn_footer_rows(&rows);
        assert!(footers.contains(&1));
        assert!(footers.contains(&4));
        assert_eq!(footers.len(), 2);
    }

    #[test]
    fn a_streaming_turn_waits_for_its_footer() {
        let rows = vec![user("one"), reply("only", true)];
        assert!(turn_footer_rows(&rows).is_empty());
    }

    #[test]
    fn a_turn_gets_one_footer_on_its_last_reply() {
        let rows = vec![
            user("one"),
            reply("step", false),
            tool(),
            reply("final", false),
            tool(),
        ];
        let footers = turn_footer_rows(&rows);
        assert_eq!(footers.len(), 1);
        assert!(footers.contains(&3));
    }

    /// Follow-up (2026-12-15): the prune retained against *unit*
    /// fingerprints, but cache keys are *row-text* hashes — different
    /// domains — so crossing the threshold wiped the whole cache
    /// (bounded memory, but every live parse evicted and re-parsed).
    /// The retained set is now derived in the cache's own domain.
    #[gpui::test]
    fn the_parse_cache_prune_keeps_the_live_rows_parses(cx: &mut gpui::TestAppContext) {
        let rows = vec![
            Row::User {
                text: "prompt".to_string(),
                attachments: Vec::new(),
                persisted: true,
            },
            Row::Assistant {
                text: "live reply".to_string(),
                blocks: Vec::new(),
                parsed: false,
                streaming: false,
                output_tokens: None,
                duration_ms: None,
                turn_ms: None,
                timestamp_ms: None,
            },
            Row::Assistant {
                text: "stale reply".to_string(),
                blocks: Vec::new(),
                parsed: false,
                streaming: false,
                output_tokens: None,
                duration_ms: None,
                turn_ms: None,
                timestamp_ms: None,
            },
        ];
        let state = cx.new(|_| TranscriptState::default());
        let live = state.read_with(cx, |state, _| live_parse_keys(&rows, state));
        assert_eq!(live.len(), 2, "both assistant rows are live");
        // A cache full of stale entries plus the live ones.
        let mut cache: HashMap<u64, Vec<Block>> = HashMap::new();
        for key in 0..200u64 {
            cache.insert(key, Vec::new());
        }
        for key in &live {
            cache.insert(*key, Vec::new());
        }
        prune_parse_cache(&mut cache, &live);
        assert_eq!(cache.len(), live.len(), "only the live parses remain");
        for key in &live {
            assert!(cache.contains_key(key), "live parse retained");
        }
    }

    #[test]
    fn the_parse_cache_prunes_to_the_live_frame() {
        // Regression (audit, 2026-12-14): `parsed_blocks` was never
        // pruned and never cleared, so every hydrated reply ever
        // displayed accumulated for the app's lifetime. It now prunes
        // against the frame's fingerprints once clearly oversized.
        let mut cache: HashMap<u64, Vec<Block>> = HashMap::new();
        for key in 0..100u64 {
            cache.insert(key, Vec::new());
        }
        // A frame referencing two keys: everything else is stale.
        prune_parse_cache(&mut cache, &[7, 42]);
        assert_eq!(cache.len(), 2);
        assert!(cache.contains_key(&7) && cache.contains_key(&42));
        // A cache at or under the threshold (2*live + 16) is left alone
        // — pruning is off the steady-state path, like the height cache.
        let mut small: HashMap<u64, Vec<Block>> = HashMap::new();
        for key in 0..18u64 {
            small.insert(key, Vec::new());
        }
        prune_parse_cache(&mut small, &[7]);
        assert_eq!(small.len(), 18, "only clearly-oversized caches prune");
    }

    #[test]
    fn unmeasured_builds_are_budgeted_per_frame() {
        // Regression (memory, 2026-12-18): a fresh transcript built every
        // unmeasured unit in one frame, and GPUI's per-frame buffers (arena,
        // layout caches) keep the largest frame's capacity for the life of
        // the process — opening or revealing a long session retained
        // ~100x its text size (1.1 GB at 3000 turns / 12 MB). One frame now
        // builds at most the budget's worth of unmeasured units, nearest
        // the reader first, and reports that measuring is still in progress.
        let rows: Vec<Row> = (0..200)
            .map(|index| user(&format!("turn {index}")))
            .collect();
        let units = units(&rows, false);
        let measured = VirtualRows::default();

        // Following the newest reply: the budget builds from the end.
        let state = TranscriptState::default();
        assert!(state.following());
        let (flags, measuring) = build_flags(&units, &rows, &state, &measured, 0., 240.);
        assert!(
            measuring,
            "200 unmeasured units cannot measure in one frame"
        );
        assert_eq!(
            flags.iter().filter(|build| **build).count(),
            UNMEASURED_BUILD_BUDGET,
            "one frame builds only the budget's worth of unmeasured units"
        );
        assert!(flags[199], "the newest unit builds first");
        assert!(!flags[0], "the oldest unit waits for a later frame");

        // Parked at the top: the budget centres on the viewport instead.
        let parked = TranscriptState {
            left_bottom: true,
            ..Default::default()
        };
        let (flags, measuring) = build_flags(&units, &rows, &parked, &measured, 0., 240.);
        assert!(measuring);
        assert_eq!(
            flags.iter().filter(|build| **build).count(),
            UNMEASURED_BUILD_BUDGET
        );
        assert!(flags[0], "the unit at the viewport builds first");
        assert!(!flags[199], "the far end waits");
    }

    #[test]
    fn recording_skips_unbuilt_units() {
        // An unbuilt unit's child is a zero-height spacer; recording it
        // would mark the unit measured at 0 and it would never build.
        fn bnd(top: f32, height: f32) -> gpui::Bounds<gpui::Pixels> {
            gpui::bounds(
                gpui::point(px(0.), px(top)),
                gpui::size(px(100.), px(height)),
            )
        }
        let mut cache = VirtualRows::default();
        cache.record(
            &[10, 11],
            &[bnd(0., 100.), bnd(100., 0.)],
            false,
            &[true, false],
        );
        assert_eq!(cache.height(10), Some(100.), "a built unit is measured");
        assert_eq!(
            cache.height(11),
            None,
            "a spacer's placeholder height is not a measurement"
        );
    }

    #[gpui::test]
    fn warnings_and_errors_render_as_callouts(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(700.)).h(px(300.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let rows = vec![
            Row::User {
                text: "go".to_string(),
                attachments: Vec::new(),
                persisted: true,
            },
            Row::Notice {
                tone: Tone::Warning,
                text: "Retrying in 1.0s (attempt 1/3) — rate limited".to_string(),
            },
            Row::Notice {
                tone: Tone::Error,
                text: "prompt failed: boom".to_string(),
            },
            Row::Notice {
                tone: Tone::Info,
                text: "Cancelled".to_string(),
            },
        ];
        let (_host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("notice-callout-1").is_some(),
            "a warning notice draws the callout card"
        );
        assert!(
            cx.debug_bounds("notice-callout-2").is_some(),
            "an error notice draws the callout card"
        );
        assert!(
            cx.debug_bounds("notice-callout-3").is_none(),
            "an info notice stays a quiet line"
        );
    }

    /// Regression: the prompt bubble's right edge lines up with the answer
    /// column (and the activity cards), instead of being pushed in from the
    /// column edge by the hover pencil's slot.
    #[gpui::test]
    fn the_prompt_bubble_aligns_with_the_answer_column(cx: &mut gpui::TestAppContext) {
        struct Host {
            state: Entity<TranscriptState>,
            focus: gpui::FocusHandle,
            scroll: ScrollHandle,
            rows: Vec<Row>,
        }

        impl gpui::Render for Host {
            fn render(
                &mut self,
                _window: &mut gpui::Window,
                cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().w(px(1100.)).h(px(400.)).flex().flex_col().child(view(
                    &self.rows,
                    &self.scroll,
                    &self.state,
                    None,
                    None,
                    &self.focus,
                    false,
                    &crate::theme::light(),
                    cx,
                ))
            }
        }

        let answer = "the quick fox jumps";
        let rows = vec![
            Row::User {
                text: "memory preserving addons for macbook 12".to_string(),
                attachments: Vec::new(),
                persisted: true,
            },
            Row::Assistant {
                text: answer.to_string(),
                blocks: crate::markdown::parse(answer),
                parsed: true,
                streaming: false,
                output_tokens: None,
                duration_ms: None,
                turn_ms: None,
                timestamp_ms: None,
            },
        ];
        let (_host, cx) = cx.add_window_view(|_window, cx| Host {
            state: cx.new(|_| TranscriptState::default()),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            rows,
        });
        cx.run_until_parked();

        let bubble = cx
            .debug_bounds("prompt-bubble-0")
            .expect("the prompt bubble is rendered");
        let answer = cx
            .debug_bounds("text-1-0")
            .expect("the answer paragraph is rendered");
        assert_eq!(
            bubble.origin.x + bubble.size.width,
            answer.origin.x + answer.size.width,
            "the bubble's right edge lines up with the answer column"
        );
    }
}
