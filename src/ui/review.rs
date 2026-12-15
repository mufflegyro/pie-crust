//! The review pane: every file the agent touched and has not committed,
//! one diff at a time, a reviewed mark per file. Read-only — it never
//! stages, never edits; the only state it persists is the app's own.
//!
//! The data comes from [`crate::git`] off the UI thread (one refresh task,
//! one patch task, generation counters dropping superseded results); this
//! file is layout, paint and the handlers that wire them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gpui::{
    AnyView, ClickEvent, ClipboardItem, Context, Div, FontWeight, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, Render, ScrollHandle, Stateful, Styled, Task, Window, div,
    prelude::*, px, rgba,
};

use crate::ToggleReview;
use crate::git::{BranchInfo, EntryKind, GitError, PatchMode, ReviewData, StatusEntry};
use crate::storage::{ReviewScope, ReviewedMark};
use gpui_kit::assets::icon;
use gpui_kit::components::{shadow, spinner};
use gpui_kit::fuzzy::rank;
use gpui_kit::theme::Theme;
use gpui_kit::{diff, shell};

use super::AppView;
use super::palette::reveal;

/// The pane's width bounds and the tree's collapse width.
pub(super) const PANE_MIN: f32 = 320.;
/// The conversation column's floor: neither side pane's drag may squeeze
/// the transcript below the width that shows its full content column
/// (the 780 px column plus its padding).
pub(super) const TRANSCRIPT_MIN: f32 = 824.;
pub(super) const TREE_BREAK: f32 = 560.;
pub(super) const TREE_WIDTH: f32 = 300.;
/// The tree column's floor: the "Filter files…" box and the reviewed
/// counter live at its top, so below this the column cannot shrink
/// further without the filter being crushed.
pub(super) const TREE_MIN: f32 = 240.;
/// The tree's width when it floats over the diff: its full comfortable
/// width, not the column floor — a floating card has the whole pane
/// height to use, and the filter and file names inside it should read
/// at the same size as in column mode. Capped to the pane at render
/// time so it can never slide off the pane's edge.
pub(super) const TREE_FLOAT_WIDTH: f32 = 300.;
/// The narrowest diff strip that stays readable beside the tree column:
/// two 48px gutters plus a real text run. The tree pops out to its
/// float the moment side-by-side would starve the diff below this —
/// never after the diff has already become unviewable.
pub(super) const DIFF_MIN: f32 = 320.;
/// The narrowest pane that still shows tree and diff side by side: the
/// tree's floor plus the readable-diff strip. Below it the tree floats
/// over the diff (filter reachable, diff full-width beneath it).
pub(super) const SPLIT_MIN: f32 = TREE_MIN + DIFF_MIN;
/// The toolbar row's height, which the overlays anchor below.
const TOOLBAR_HEIGHT: f32 = 44.;
/// A plain-file preview reads at most this many bytes — the same cap a
/// patch carries (`crate::git::PATCH_CAP`), so neither surface can be
/// handed a whole-tree-sized buffer.
const PREVIEW_CAP: usize = 1 << 20;

/// One file opened without a diff: its text (or why it could not be read),
/// loaded off the UI thread like a patch. `display` is the repo-relative
/// path when the file sits under the repository root, else the absolute
/// path — what the header draws.
pub(crate) struct FilePreview {
    pub path: PathBuf,
    pub display: String,
    pub text: String,
    pub truncated: bool,
    pub binary: bool,
    pub error: Option<String>,
    /// The file is Markdown: the header's toggle may render it formatted.
    pub markdown: bool,
    /// Show the formatted rendering instead of the raw lines.
    pub rendered: bool,
    /// The parsed Markdown, computed once at load (off the UI thread) so
    /// toggling and repainting never re-parse a megabyte per frame.
    /// Empty for non-Markdown files.
    pub blocks: Vec<gpui_kit::markdown::Block>,
    /// The raw view's line table ([`gpui_kit::diff::plain_diff`]), also
    /// built once at load: the pane repaints every frame while anything
    /// animates, and re-parsing up to 1 MiB per frame is the cost the
    /// Markdown blocks already avoid. `None` for binary files.
    pub diff: Option<gpui_kit::diff::Diff>,
}

/// What a clicked file chip should open in this pane.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ChipTarget {
    /// The file is in the listing: open its diff, by repo-relative path.
    Diff(String),
    /// Just a file: open a plain preview at this absolute path.
    File(PathBuf),
    /// No entry and nothing readable there: open nothing.
    Missing,
}

/// Extensions the pane will open: source code, Markdown/docs, and the
/// text config/data formats an agent routinely mentions (`settings.json`,
/// a session `.jsonl`). Anything else — `.dmg`, images, archives, media,
/// binaries — is not the pane's business and keeps the old behaviour:
/// the system opens it (the DMG mounts, the image lands in Preview).
/// Matched case-insensitively; `file.tar.gz` reads as `gz`.
const CHIP_CODE_EXTENSIONS: &[&str] = &[
    // Markdown and plain-text docs.
    "md",
    "markdown",
    "mkd",
    "mdx",
    "txt",
    "rst",
    // Source code.
    "rs",
    "py",
    "js",
    "ts",
    "jsx",
    "tsx",
    "mjs",
    "cjs",
    "mts",
    "cts",
    "c",
    "h",
    "cc",
    "cpp",
    "cxx",
    "hpp",
    "hh",
    "java",
    "kt",
    "kts",
    "scala",
    "clj",
    "cljs",
    "hs",
    "lhs",
    "ml",
    "mli",
    "fs",
    "fsx",
    "go",
    "rb",
    "php",
    "pl",
    "pm",
    "r",
    "swift",
    "dart",
    "lua",
    "sh",
    "bash",
    "zsh",
    "fish",
    "ps1",
    "bat",
    "cmd",
    "ex",
    "exs",
    "erl",
    "hrl",
    "sql",
    "graphql",
    "gql",
    "proto",
    "groovy",
    "gradle",
    "tf",
    "vue",
    "svelte",
    "astro",
    "html",
    "htm",
    "xhtml",
    "css",
    "scss",
    "sass",
    "less",
    "styl",
    "xml",
    "xsl",
    // Text config / data.
    "json",
    "json5",
    "jsonc",
    "jsonl",
    "toml",
    "yaml",
    "yml",
    "ini",
    "cfg",
    "conf",
    "properties",
    "csv",
    "tsv",
];

/// Extensionless build/doc files that are code by any reading.
const CHIP_EXTENSIONLESS: &[&str] = &[
    "Makefile",
    "Dockerfile",
    "Jenkinsfile",
    "Gemfile",
    "Rakefile",
    "Procfile",
    "Brewfile",
    "LICENSE",
    "README",
    "CHANGELOG",
    "CMakeLists",
];

/// Whether a chip target may open in the pane at all. Pure and tested:
/// the guard the pane's open formats live or die by.
pub(super) fn chip_extension_allowed(path: &Path) -> bool {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) => {
            let ext = ext.to_ascii_lowercase();
            CHIP_CODE_EXTENSIONS.contains(&ext.as_str())
        }
        None => path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| CHIP_EXTENSIONLESS.contains(&name)),
    }
}

/// Classify a chip's absolute target against the listing on hand. A
/// listing match wins over the filesystem — a deleted file has an entry
/// but no file, and its diff is the thing to show. The relative form is
/// tried raw first, then canonicalized (the listing's root comes from
/// `git rev-parse`, already canonical; a `/tmp` chip may not be).
pub(super) fn classify_chip(target: &Path, data: Option<&ReviewData>) -> ChipTarget {
    if let Some(data) = data {
        let relative = target
            .strip_prefix(&data.root)
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
            .or_else(|| {
                target.canonicalize().ok().and_then(|canonical| {
                    canonical
                        .strip_prefix(&data.root)
                        .ok()
                        .map(|path| path.to_string_lossy().into_owned())
                })
            });
        if let Some(relative) = relative
            && let Some(entry) = data.entries.iter().find(|entry| {
                entry.path == relative || entry.original.as_deref() == Some(relative.as_str())
            })
        {
            return ChipTarget::Diff(entry.path.clone());
        }
    }
    if target.is_file() {
        ChipTarget::File(target.to_path_buf())
    } else {
        ChipTarget::Missing
    }
}

/// What pressing the review (layers) toggle does, given the pane's
/// current state. Only an open pane already in Review mode closes;
/// an open Browse pane *switches* to Review — the symmetric rule to
/// the folder toggle's, so the two glyphs move between modes instead
/// of either one acting as a plain on/off flip from the other mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReviewToggle {
    Close,
    OpenReview,
}

pub(super) fn review_toggle(open: bool, mode: PaneMode) -> ReviewToggle {
    if open && mode == PaneMode::Review {
        ReviewToggle::Close
    } else {
        ReviewToggle::OpenReview
    }
}

/// The file a Review↔Browse mode switch carries across: the previewed
/// file when one is up (Browse → Review keeps it pending; Review →
/// Browse reopens it as a preview instead of discarding it), else the
/// diffed selection's file when it still exists on disk (a deleted
/// file's diff has no preview twin — the switch lands on the tree).
fn file_switch_target(
    preview_path: Option<&Path>,
    selected_diff: Option<&str>,
    root: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = preview_path {
        return Some(path.to_path_buf());
    }
    let path = root?.join(selected_diff?);
    path.is_file().then_some(path)
}

/// The left-divider drag: the pane is docked to the card's right edge, so
/// its width is the pointer-to-edge distance — no start width to remember.
pub(crate) struct ReviewDrag;

/// Which of the pane's two jobs is on screen. Review is the shipped
/// diff surface; Browse is the same pane's layout with the diff
/// machinery stood down: an all-files tree beside the plain preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaneMode {
    Review,
    Browse,
}

/// One browse walk's result, ready to render: the tree over every project
/// path, the flat file list the filter ranks, the cap note, and how many
/// entries the walk had to leave out.
pub(crate) struct BrowseData {
    pub root: PathBuf,
    pub tree: Vec<BrowseNode>,
    pub files: Vec<String>,
    pub cap_hit: bool,
    pub skipped: usize,
}

/// A folder-tree node over all project paths: directories carry children,
/// files are leaves. Sorted directories first, then names — the review
/// tree's shape without its status entries.
pub(crate) struct BrowseNode {
    pub name: String,
    pub dir: bool,
    /// Project-relative path (`/`-joined); a file's open target.
    pub path: String,
    pub children: Vec<BrowseNode>,
}

/// Build the browse tree from a walk's dirs and files. Every ancestor of
/// a listed path exists as a dir in the walk, so insertion follows the
/// segments and directory nodes carry their joined prefix (the review
/// tree's collapse-key rule).
pub(super) fn build_browse_tree(walk: &crate::files::BrowseWalk) -> Vec<BrowseNode> {
    fn insert(nodes: &mut Vec<BrowseNode>, prefix: &str, segments: &[&str], dir_final: bool) {
        let name = segments[0];
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if segments.len() == 1 {
            if let Some(node) = nodes.iter_mut().find(|node| node.name == name) {
                node.dir = dir_final;
                node.path = path;
                return;
            }
            nodes.push(BrowseNode {
                name: name.to_string(),
                dir: dir_final,
                path,
                children: Vec::new(),
            });
            return;
        }
        if let Some(node) = nodes.iter_mut().find(|node| node.dir && node.name == name) {
            insert(&mut node.children, &path, &segments[1..], dir_final);
            return;
        }
        let mut node = BrowseNode {
            name: name.to_string(),
            dir: true,
            path: path.clone(),
            children: Vec::new(),
        };
        insert(&mut node.children, &path, &segments[1..], dir_final);
        nodes.push(node);
    }
    fn sort(nodes: &mut [BrowseNode]) {
        nodes.sort_by(|a, b| {
            b.dir
                .cmp(&a.dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        for node in nodes.iter_mut() {
            sort(&mut node.children);
        }
    }
    let mut roots: Vec<BrowseNode> = Vec::new();
    for dir in &walk.dirs {
        insert(&mut roots, "", &dir.split('/').collect::<Vec<_>>(), true);
    }
    for file in &walk.files {
        insert(&mut roots, "", &file.split('/').collect::<Vec<_>>(), false);
    }
    sort(&mut roots);
    roots
}

/// The pane's live state: the last listing, the selected file and its
/// patch, the two generation counters, and the in-memory UI state.
pub(crate) struct ReviewPane {
    /// The open project the pane's state belongs to. The render pass resets
    /// the pane the moment `current_project` diverges from this: a listing,
    /// selection, preview or browse walk names paths of the project it was
    /// read for, and carrying them across a switch showed the old project's
    /// file beside the new project's tree.
    pub project: Option<PathBuf>,
    pub data: Option<ReviewData>,
    pub error: Option<GitError>,
    pub loading: bool,
    /// The project the last refresh asked about: the render trigger
    /// re-fires only when this diverges from the open project, never
    /// every frame while the listing is still in flight.
    pub requested_project: Option<std::path::PathBuf>,
    pub selected: Option<String>,
    pub patch: Option<crate::git::Patch>,
    /// Why the selected file's patch could not be read, shown in the diff
    /// area instead of the misleading 'Select a file' prompt a selected
    /// file would otherwise get. Cleared when a new load starts.
    pub patch_error: Option<GitError>,
    pub patch_loading: bool,
    /// What the loaded patch is for: path, scope, and the file's revision.
    /// A change reloads; a match keeps the pane from refetching.
    pub patch_key: Option<(String, ReviewScope, u64, u64)>,
    pub generation: u32,
    pub patch_generation: u32,
    pub tree_hidden: bool,
    pub scope_menu_open: bool,
    pub options_menu_open: bool,
    pub collapsed: HashSet<String>,
    pub filter_query: String,
    pub refreshed: Option<String>,
    pub drag: Option<ReviewDrag>,
    pub diff_scroll: ScrollHandle,
    pub tree_scroll: ScrollHandle,
    pub task: Option<Task<()>>,
    pub patch_task: Option<Task<()>>,
    /// A chip click waiting for the refresh it triggered: classified
    /// against the fresh listing when `apply_review` lands.
    pub pending_chip: Option<PathBuf>,
    /// The plain-file preview on screen, when the pane is showing a file
    /// rather than a diff. While present (or loading), a refresh must not
    /// auto-select a diff over it.
    pub preview: Option<FilePreview>,
    pub preview_loading: bool,
    pub preview_generation: u32,
    pub preview_task: Option<Task<()>>,
    /// Review (diffs) or Browse (all files, preview only).
    pub mode: PaneMode,
    /// The browse walk on screen, its loading flag, generations and the
    /// project it was asked about (the render-trigger pattern the review
    /// refresh uses).
    pub browse: Option<BrowseData>,
    pub browse_loading: bool,
    pub browse_generation: u32,
    pub browse_requested_project: Option<PathBuf>,
    pub browse_task: Option<Task<()>>,
    pub browse_collapsed: HashSet<String>,
    pub browse_filter_query: String,
    pub browse_scroll: ScrollHandle,
}

impl ReviewPane {
    pub(super) fn new() -> Self {
        Self {
            project: None,
            data: None,
            error: None,
            loading: false,
            requested_project: None,
            selected: None,
            patch: None,
            patch_error: None,
            patch_loading: false,
            patch_key: None,
            generation: 0,
            patch_generation: 0,
            tree_hidden: false,
            scope_menu_open: false,
            options_menu_open: false,
            collapsed: HashSet::new(),
            filter_query: String::new(),
            refreshed: None,
            drag: None,
            diff_scroll: ScrollHandle::new(),
            tree_scroll: ScrollHandle::new(),
            task: None,
            patch_task: None,
            pending_chip: None,
            preview: None,
            preview_loading: false,
            preview_generation: 0,
            preview_task: None,
            mode: PaneMode::Review,
            browse: None,
            browse_loading: false,
            browse_generation: 0,
            browse_requested_project: None,
            browse_task: None,
            browse_collapsed: HashSet::new(),
            browse_filter_query: String::new(),
            browse_scroll: ScrollHandle::new(),
        }
    }
}

/// How the tree renders at the pane's width: its own column, gone by the
/// toolbar toggle, or floating over the diff. The float takes over the
/// moment side-by-side would starve the diff below [`DIFF_MIN`] — the
/// instant the column would start sliding off or the diff would go
/// unreadable, whichever comes first — so dragging the pane closed
/// never loses the filter (which lives at the tree's top) and never
/// leaves an unviewable diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TreeMode {
    Column,
    Overlay,
    Hidden,
}

pub(super) fn tree_mode(pane_px: f32, hidden: bool) -> TreeMode {
    if hidden {
        TreeMode::Hidden
    } else if pane_px >= SPLIT_MIN {
        TreeMode::Column
    } else {
        TreeMode::Overlay
    }
}

/// The tree's width in its current mode. Column: full at comfortable
/// pane widths, narrowing with the pane below them, floored at
/// [`TREE_MIN`] so the filter box at its top stays usable — and never
/// wider than the pane minus the diff's readable strip, so the column
/// can neither starve the diff nor slide off the pane's edge (the
/// column only exists while that strip fits; see [`tree_mode`]).
/// Overlay: the full float width, capped to the pane itself so the
/// card always sits wholly inside the pane's right edge.
pub(super) fn tree_width(pane_px: f32, mode: TreeMode) -> f32 {
    match mode {
        TreeMode::Column => {
            let preferred = if pane_px >= TREE_BREAK {
                TREE_WIDTH
            } else {
                (pane_px * 0.45).clamp(TREE_MIN, TREE_WIDTH)
            };
            let widest = (pane_px - DIFF_MIN).max(TREE_MIN);
            preferred.min(widest)
        }
        TreeMode::Overlay => TREE_FLOAT_WIDTH.min(pane_px),
        TreeMode::Hidden => 0.,
    }
}

/// The pane's width from a divider drag: the pointer to the card's right
/// edge, clamped. The pane is docked right, so this is exact — no start
/// width to remember.
/// The pane's width bounds: the transcript keeps its floor against both
/// the default and a drag — in a card too narrow for both, the pane gives
/// up width rather than squeezing the transcript.
pub(super) fn pane_bounds(card_inner: f32, sidebar_w: f32) -> (f32, f32) {
    let max = (card_inner - sidebar_w - 1. - TRANSCRIPT_MIN).max(0.);
    let min = PANE_MIN.min(max);
    (min, max)
}

/// Middle-truncate a path for a row or header: the head and the tail both
/// survive, because for a path the tail is the file and the head is where
/// it lives. The full path rides in the tooltip.
pub(super) fn middle_truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let head = keep.div_ceil(2);
    let tail = keep / 2;
    let chars: Vec<char> = text.chars().collect();
    format!(
        "{}…{}",
        chars.iter().take(head).collect::<String>(),
        chars[chars.len() - tail..].iter().collect::<String>()
    )
}

/// The scope menu's reading for one scope.
pub(super) fn scope_label(scope: ReviewScope) -> &'static str {
    match scope {
        ReviewScope::Uncommitted => "Uncommitted",
        ReviewScope::Unstaged => "Unstaged",
        ReviewScope::Staged => "Staged",
    }
}

/// One file's counts as the pane shows them: numbers, `Binary file`, or
/// `new` until its patch has been read.
pub(super) struct FileCounts {
    pub added: u64,
    pub removed: u64,
    pub binary: bool,
    pub fresh: bool,
}

pub(super) fn file_counts(
    data: &ReviewData,
    scope: ReviewScope,
    entry: &StatusEntry,
    patch: Option<&crate::git::Patch>,
) -> FileCounts {
    if entry.kind == EntryKind::Untracked {
        return match patch {
            Some(patch) if !patch.binary => FileCounts {
                added: patch.added,
                removed: patch.removed,
                binary: false,
                fresh: false,
            },
            _ => FileCounts {
                added: 0,
                removed: 0,
                binary: false,
                fresh: true,
            },
        };
    }
    // One read per scope — Uncommitted reads worktree-against-HEAD, the
    // same comparison the patch shows. Adding the staged and unstaged
    // halves would miscount a file that was staged then edited again.
    match data.counts_for(scope, &entry.path) {
        Some(counts) => FileCounts {
            added: counts.added,
            removed: counts.removed,
            binary: counts.binary,
            fresh: false,
        },
        None => FileCounts {
            added: 0,
            removed: 0,
            binary: false,
            fresh: false,
        },
    }
}

/// A folder-tree node over the changed paths: directories carry children,
/// files carry their entry index. Sorted directories first, then names.
pub(super) struct TreeNode {
    pub name: String,
    pub dir: bool,
    pub path: String,
    pub entry: Option<usize>,
    pub children: Vec<TreeNode>,
}

pub(super) fn build_tree(entries: &[StatusEntry]) -> Vec<TreeNode> {
    // `prefix` is the joined path of the segments already consumed above
    // this level, so a directory node carries its own full path
    // (`src/ui`, not the deepest child's `ui`). The render keys collapse
    // state and element ids by `node.path` alone, so the prefix is what
    // keeps `src/ui` and a top-level `ui` from sharing a collapse key.
    fn insert(nodes: &mut Vec<TreeNode>, prefix: &str, segments: &[&str], index: usize) {
        let name = segments[0];
        if segments.len() == 1 {
            nodes.push(TreeNode {
                name: name.to_string(),
                dir: false,
                path: String::new(),
                entry: Some(index),
                children: Vec::new(),
            });
            return;
        }
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if let Some(node) = nodes.iter_mut().find(|node| node.dir && node.name == name) {
            insert(&mut node.children, &path, &segments[1..], index);
            return;
        }
        let mut children = Vec::new();
        insert(&mut children, &path, &segments[1..], index);
        nodes.push(TreeNode {
            name: name.to_string(),
            dir: true,
            path,
            entry: None,
            children,
        });
    }
    let mut roots: Vec<TreeNode> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let segments: Vec<&str> = entry.path.split('/').collect();
        insert(&mut roots, "", &segments, index);
    }
    sort_tree(&mut roots);
    roots
}

fn sort_tree(nodes: &mut [TreeNode]) {
    nodes.sort_by(|a, b| {
        b.dir
            .cmp(&a.dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    for node in nodes.iter_mut() {
        sort_tree(&mut node.children);
    }
}

/// The local hour and minute for the refresh stamp (`refreshed 12:04`).
fn hh_mm() -> String {
    let seconds = (gpui_kit::format::now_ms() / 1000) as libc::time_t;
    let mut broken_down = unsafe { std::mem::zeroed::<libc::tm>() };
    // SAFETY: `localtime_r` writes into the provided `tm`, and both pointers
    // are valid for the call — the same pattern as `gpui_kit::format`.
    unsafe {
        libc::localtime_r(&seconds, &mut broken_down);
    }
    format!("{:02}:{:02}", broken_down.tm_hour, broken_down.tm_min)
}

/// Whether a path names Markdown — the only preview format with a
/// formatted rendering (the header toggle). Case-insensitive.
fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["md", "markdown", "mkd", "mdx"].contains(&ext.to_ascii_lowercase().as_str())
        })
}

/// Read a preview file's first [`PREVIEW_CAP`] bytes. Binary sniffing is a
/// NUL in the first 8 KiB (the file browser issue's rule); the cut lands
/// on a char boundary after the lossy conversion, as `git::patch` does, so
/// a multi-byte character straddling the cap truncates instead of
/// panicking. Markdown blocks and the raw line table are both built here,
/// off the UI thread, once — the UI thread never re-parses the text.
fn read_preview(path: &Path) -> Result<PreviewRead, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|error| error.to_string())?
        .take((PREVIEW_CAP + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    let binary = bytes[..bytes.len().min(8 << 10)].contains(&0);
    let truncated = bytes.len() > PREVIEW_CAP;
    let keep = bytes.len().min(PREVIEW_CAP);
    let mut text = String::from_utf8_lossy(&bytes[..keep]).into_owned();
    if text.len() > PREVIEW_CAP {
        let mut cut = PREVIEW_CAP;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    let blocks = if !binary && is_markdown_path(path) {
        gpui_kit::markdown::parse(&text)
    } else {
        Vec::new()
    };
    let diff = (!binary).then(|| gpui_kit::diff::plain_diff(&text));
    Ok(PreviewRead {
        text,
        truncated,
        binary,
        blocks,
        diff,
    })
}

/// One preview read's result, produced off the UI thread by
/// [`read_preview`].
struct PreviewRead {
    text: String,
    truncated: bool,
    binary: bool,
    blocks: Vec<gpui_kit::markdown::Block>,
    diff: Option<gpui_kit::diff::Diff>,
}

impl AppView {
    /// ⇧⌘R, the titlebar button and the palette all land here.
    pub(super) fn toggle_review_action(
        &mut self,
        _: &ToggleReview,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.current_project.is_some() {
            self.toggle_review(cx);
        }
    }

    pub(super) fn toggle_review(&mut self, cx: &mut Context<Self>) {
        match review_toggle(self.state.settings.review_open, self.review.mode) {
            ReviewToggle::Close => self.close_review(cx),
            ReviewToggle::OpenReview => {
                self.state.settings.review_open = true;
                self.state.save_settings();
                // The review toggle always means the diff surface — carrying
                // the previewed file with it: stashed as a pending chip, the
                // refresh resolves it to its diff when it has one, and keeps
                // (or restores) its preview in Browse mode when it does not.
                self.review.mode = PaneMode::Review;
                if let Some(preview) = self.review.preview.as_ref() {
                    self.review.pending_chip = Some(preview.path.clone());
                }
                self.refresh_review(cx);
                cx.notify();
            }
        }
    }

    /// The titlebar folder button: the pane in Browse mode — same layout,
    /// all-files tree, plain preview, no diff machinery. Pressing it while
    /// browsing closes the pane; pressing it over a review switches mode
    /// in place.
    pub(super) fn toggle_browse(&mut self, cx: &mut Context<Self>) {
        if self.state.settings.review_open && self.review.mode == PaneMode::Browse {
            self.close_review(cx);
            return;
        }
        // Carry the file across: a diff on screen becomes that same
        // file's preview; a preview already up simply changes mode.
        let target = file_switch_target(
            self.review
                .preview
                .as_ref()
                .map(|preview| preview.path.as_path()),
            self.review.selected.as_deref(),
            self.review.data.as_ref().map(|data| data.root.as_path()),
        );
        self.review.mode = PaneMode::Browse;
        self.open_review_pane();
        self.clear_diff_selection();
        self.review.pending_chip = None;
        self.clear_preview();
        if let Some(path) = target {
            self.load_preview(path, cx);
        }
        // Always re-walk on open: the listing is a snapshot, and unlike the
        // review refresh (which every toggle re-runs) a browse walk kept
        // from an earlier visit would miss files added since.
        self.refresh_browse(cx);
        cx.notify();
    }

    pub(super) fn toggle_browse_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.current_project.is_some() {
            self.toggle_browse(cx);
        }
    }

    /// One browse walk off the UI thread, generation-guarded like the
    /// review refresh. Stale results drop.
    pub(super) fn refresh_browse(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.state.current_project.clone() else {
            // Settle the markers so the render trigger's comparison stops:
            // leaving `browse_requested_project` at the old project made the
            // trigger re-defer a refresh on every frame with no project open.
            self.review.browse_generation += 1;
            self.review.browse_requested_project = None;
            self.review.browse_loading = false;
            self.review.browse = None;
            cx.notify();
            return;
        };
        self.review.browse_generation += 1;
        let generation = self.review.browse_generation;
        self.review.browse_loading = true;
        self.review.browse_requested_project = Some(project.clone());
        let root = project.clone();
        let task = cx.spawn(async move |this, cx| {
            let walk = cx
                .background_executor()
                .spawn(async move { crate::files::walk_project(&project) })
                .await;
            let _ = this.update(cx, |view, cx| view.apply_browse(generation, root, walk, cx));
        });
        self.review.browse_task = Some(task);
    }

    fn apply_browse(
        &mut self,
        generation: u32,
        root: PathBuf,
        walk: crate::files::BrowseWalk,
        cx: &mut Context<Self>,
    ) {
        if generation != self.review.browse_generation {
            return;
        }
        self.review.browse_loading = false;
        let files = walk.files.clone();
        let cap_hit = walk.cap_hit;
        let skipped = walk.skipped;
        self.review.browse = Some(BrowseData {
            root,
            tree: build_browse_tree(&walk),
            files,
            cap_hit,
            skipped,
        });
        cx.notify();
    }

    /// A browse-tree file was clicked: plain preview through the same
    /// loader a chip's File branch uses. Browsing is explicit navigation,
    /// so the chip extension guard does not apply here — binary files get
    /// the preview's Binary card, text of any kind previews.
    fn select_browse_file(&mut self, relative: String, cx: &mut Context<Self>) {
        let Some(browse) = self.review.browse.as_ref() else {
            return;
        };
        let path = browse.root.join(&relative);
        self.clear_diff_selection();
        self.load_preview(path, cx);
        cx.notify();
    }

    fn toggle_browse_collapsed(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.review.browse_collapsed.remove(&path) {
            self.review.browse_collapsed.insert(path);
        }
        cx.notify();
    }

    pub(super) fn close_review(&mut self, cx: &mut Context<Self>) {
        if !self.state.settings.review_open {
            return;
        }
        self.state.settings.review_open = false;
        self.state.save_settings();
        cx.notify();
    }

    /// Drops every piece of pane state read for the project that just
    /// closed: the listing, selection, patch, preview, browse walk and both
    /// filters — all of it names paths of the previous project, so carrying
    /// any of it into a new one showed the old project's file beside the new
    /// project's tree (or auto-selected a diff in the old one). The render
    /// triggers rebuild whichever mode is showing; the generation counters
    /// drop tasks still in flight for the old project. Called from a
    /// deferred effect, never inside the render pass, because it clears the
    /// filter entities too.
    pub(super) fn reset_review_for_project(&mut self, cx: &mut Context<Self>) {
        self.review.data = None;
        self.review.error = self
            .state
            .current_project
            .is_none()
            .then_some(GitError::NoProject);
        self.review.loading = false;
        self.review.requested_project = None;
        self.review.generation += 1;
        self.review.refreshed = None;
        self.review.selected = None;
        self.review.patch = None;
        self.review.patch_error = None;
        self.review.patch_key = None;
        self.review.patch_loading = false;
        self.review.patch_generation += 1;
        self.review.pending_chip = None;
        self.review.preview = None;
        self.review.preview_loading = false;
        self.review.preview_generation += 1;
        self.review.browse = None;
        self.review.browse_loading = false;
        self.review.browse_requested_project = None;
        self.review.browse_generation += 1;
        self.review.browse_collapsed.clear();
        self.review.browse_filter_query.clear();
        self.browse_filter.update(cx, |filter, cx| filter.clear(cx));
        self.review.collapsed.clear();
        self.review.filter_query.clear();
        self.review_filter.update(cx, |filter, cx| filter.clear(cx));
        self.review.scope_menu_open = false;
        self.review.options_menu_open = false;
        self.review
            .diff_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        self.review
            .tree_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        self.review
            .browse_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        cx.notify();
    }

    /// One refresh: the listing, both numstat halves and the HEAD's shape,
    /// off the UI thread. A newer refresh supersedes this one's result.
    pub(super) fn refresh_review(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.state.current_project.clone() else {
            // Settle the markers so the render trigger's comparison stops.
            self.review.generation += 1;
            self.review.requested_project = None;
            self.review.loading = false;
            self.review.error = Some(GitError::NoProject);
            self.review.data = None;
            self.review.selected = None;
            self.review.patch = None;
            self.review.patch_error = None;
            self.review.patch_key = None;
            cx.notify();
            return;
        };
        self.review.generation += 1;
        let generation = self.review.generation;
        self.review.loading = true;
        self.review.requested_project = Some(project.clone());
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let git = crate::git::Git::locate()?;
                    git.review_data(&project)
                })
                .await;
            let _ = this.update(cx, |view, cx| view.apply_review(generation, result, cx));
        });
        self.review.task = Some(task);
    }

    fn apply_review(
        &mut self,
        generation: u32,
        result: Result<ReviewData, GitError>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.review.generation {
            return;
        }
        self.review.loading = false;
        match result {
            Ok(data) => {
                // A mark belongs to a revision: status, size and mtime.
                // A file that moved on loses its mark on this refresh.
                let current: Vec<(String, char, u64, u64)> = data
                    .entries
                    .iter()
                    .map(|entry| {
                        (
                            entry.path.clone(),
                            entry.letter(),
                            entry.size,
                            entry.mtime_ms,
                        )
                    })
                    .collect();
                if self.state.settings.prune_reviewed(&data.project, &current) > 0 {
                    self.state.save_settings();
                }
                let scope = self.state.settings.review_scope;
                let scoped = data.scoped(scope);
                // A file preview on screen is the reader's current file:
                // a refresh must not auto-select a diff over it. The
                // preview is a snapshot — Refresh or a tree click moves
                // on from it, a turn-end refresh does not.
                let preview_active = self.review.preview.is_some() || self.review.preview_loading;
                let selected = if preview_active {
                    self.review.selected.clone()
                } else {
                    self.review
                        .selected
                        .as_ref()
                        .filter(|path| scoped.iter().any(|entry| entry.path == **path))
                        .cloned()
                        .or_else(|| scoped.first().map(|entry| entry.path.clone()))
                };
                // The selected entry's revision as of this refresh, taken
                // while `data` is still owned here: after the move below
                // it is read back through self.review.data.
                let selected_revision = selected.as_ref().and_then(|path| {
                    data.entries
                        .iter()
                        .find(|entry| &entry.path == path)
                        .map(|entry| (entry.size, entry.mtime_ms))
                });
                self.review.data = Some(data);
                self.review.error = None;
                self.review.refreshed = Some(hh_mm());
                // Reload when the file changed, not only when the
                // selection did: a turn-end refresh after the agent edited
                // the selected file must show the new diff, not the old
                // patch under fresh header counts. patch_key is the
                // revision the loaded patch was read against.
                let revision_changed = match (&selected, &self.review.patch_key) {
                    (Some(path), Some((key_path, key_scope, key_size, key_mtime))) => {
                        *key_path != *path
                            || *key_scope != scope
                            || selected_revision.is_some_and(|(size, mtime)| {
                                size != *key_size || mtime != *key_mtime
                            })
                    }
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                let changed = selected != self.review.selected;
                self.review.selected = selected;
                if changed || revision_changed {
                    self.load_patch(cx);
                }
                // A chip click that triggered this refresh lands now,
                // classified against the fresh listing: a file committed
                // meanwhile degrades from Diff to its plain preview.
                if let Some(target) = self.review.pending_chip.take() {
                    match classify_chip(&target, self.review.data.as_ref()) {
                        ChipTarget::Diff(relative) => self.apply_chip_diff(relative, cx),
                        ChipTarget::File(path) => {
                            // No diff: the file panel is Browse mode.
                            self.review.mode = PaneMode::Browse;
                            self.clear_diff_selection();
                            self.load_preview(path, cx);
                        }
                        ChipTarget::Missing => {}
                    }
                }
                cx.notify();
            }
            Err(error) => {
                self.review.data = None;
                self.review.error = Some(error);
                self.review.selected = None;
                self.review.patch = None;
                self.review.patch_error = None;
                self.review.patch_key = None;
                // No listing to classify against (not a repository, git
                // missing): a chip for a real file still previews; the
                // error card is only for the diff side of the pane.
                if let Some(target) = self.review.pending_chip.take()
                    && let ChipTarget::File(path) = classify_chip(&target, None)
                {
                    self.review.mode = PaneMode::Browse;
                    self.load_preview(path, cx);
                }
                cx.notify();
            }
        }
    }

    /// The selected file's patch, off the UI thread, keyed so a repeated
    /// selection does not refetch and a changed revision does.
    pub(super) fn load_patch(&mut self, cx: &mut Context<Self>) {
        let Some(data) = self.review.data.as_ref() else {
            return;
        };
        let Some(path) = self.review.selected.clone() else {
            self.review.patch = None;
            self.review.patch_error = None;
            self.review.patch_key = None;
            return;
        };
        let Some(entry) = data.entries.iter().find(|entry| entry.path == path) else {
            return;
        };
        let scope = self.state.settings.review_scope;
        let untracked = entry.kind == EntryKind::Untracked;
        let mode = if untracked {
            PatchMode::Untracked
        } else {
            match scope {
                ReviewScope::Unstaged => PatchMode::Unstaged,
                ReviewScope::Staged => PatchMode::Staged,
                ReviewScope::Uncommitted => PatchMode::AgainstHead,
            }
        };
        let no_commits = matches!(data.branch, BranchInfo::NoCommits);
        let root = data.root.clone();
        self.review.patch_key = Some((path.clone(), scope, entry.size, entry.mtime_ms));
        self.review.patch_error = None;
        self.review.patch_loading = true;
        // A fresh patch starts at the top: the shared diff_scroll would
        // otherwise carry the previous file's offset into this one.
        self.review
            .diff_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        self.review.patch_generation += 1;
        let generation = self.review.patch_generation;
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let git = crate::git::Git::locate()?;
                    git.patch(&root, &path, mode, no_commits)
                })
                .await;
            let _ = this.update(cx, |view, cx| view.apply_patch(generation, result, cx));
        });
        self.review.patch_task = Some(task);
    }

    fn apply_patch(
        &mut self,
        generation: u32,
        result: Result<crate::git::Patch, GitError>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.review.patch_generation {
            return;
        }
        self.review.patch_loading = false;
        // A failed read is shown, not dropped: with `patch` merely None
        // the pane said 'Select a file to read its diff' for a file that
        // was selected, and the git error that explained it was lost.
        match result {
            Ok(patch) => {
                self.review.patch = Some(patch);
                self.review.patch_error = None;
            }
            Err(error) => {
                self.review.patch = None;
                self.review.patch_error = Some(error);
            }
        }
        cx.notify();
    }

    /// The scope menu switches comparison over the listing already read —
    /// no second git call. Selection follows into the new scope.
    pub(super) fn set_review_scope(&mut self, scope: ReviewScope, cx: &mut Context<Self>) {
        self.review.scope_menu_open = false;
        if self.state.settings.review_scope == scope {
            cx.notify();
            return;
        }
        self.state.settings.review_scope = scope;
        self.state.save_settings();
        if let Some(data) = self.review.data.as_ref() {
            let scoped = data.scoped(scope);
            let selected = self
                .review
                .selected
                .as_ref()
                .filter(|path| scoped.iter().any(|entry| entry.path == **path))
                .cloned()
                .or_else(|| scoped.first().map(|entry| entry.path.clone()));
            self.review.selected = selected;
        }
        self.load_patch(cx);
        cx.notify();
    }

    fn select_review_file(&mut self, path: String, cx: &mut Context<Self>) {
        if self.review.selected.as_deref() == Some(path.as_str()) {
            return;
        }
        // A tree click is the way back from a file preview to a diff.
        self.clear_preview();
        self.review.selected = Some(path);
        self.load_patch(cx);
        cx.notify();
    }

    /// Drop the preview and any in-flight preview read.
    fn clear_preview(&mut self) {
        self.review.preview = None;
        self.review.preview_loading = false;
        self.review.preview_generation += 1;
    }

    /// Drop the diff selection and any in-flight patch read, so a stale
    /// patch cannot land over a preview.
    fn clear_diff_selection(&mut self) {
        self.review.selected = None;
        self.review.patch = None;
        self.review.patch_error = None;
        self.review.patch_key = None;
        self.review.patch_loading = false;
        self.review.patch_generation += 1;
    }

    /// A transcript file chip was clicked (drained from the transcript
    /// state's pending slot by `ui/mod.rs`): open this pane on the file —
    /// its diff when the listing has one, a plain preview otherwise. A
    /// target with neither opens nothing, and a pane already open stays.
    pub(super) fn open_chip_target(&mut self, target: &str, cx: &mut Context<Self>) {
        let path = PathBuf::from(target);
        // The guard, before anything else: only code/Markdown-class files
        // open in the pane. A `.dmg` or an image keeps the behaviour it
        // had before chips knew about this pane — the system opens it.
        if !chip_extension_allowed(&path) {
            crate::appkit::open_with_system(target);
            return;
        }
        let fresh = self.review.data.is_some()
            && self.review.requested_project.as_ref() == self.state.current_project.as_ref();
        if fresh {
            match classify_chip(&path, self.review.data.as_ref()) {
                ChipTarget::Missing => return,
                ChipTarget::Diff(relative) => {
                    self.open_review_pane();
                    self.apply_chip_diff(relative, cx);
                }
                ChipTarget::File(file) => {
                    // No diff: the file panel is Browse mode, whatever
                    // mode the pane was last in.
                    self.open_review_pane();
                    self.review.mode = PaneMode::Browse;
                    self.clear_diff_selection();
                    self.load_preview(file, cx);
                }
            }
        } else if self.state.current_project.is_some() {
            // No listing yet (or another project's): open the pane and let
            // the refresh it triggers classify against fresh data.
            self.open_review_pane();
            self.review.pending_chip = Some(path);
            self.refresh_review(cx);
        } else if let ChipTarget::File(file) = classify_chip(&path, None) {
            self.open_review_pane();
            self.review.mode = PaneMode::Browse;
            self.clear_diff_selection();
            self.load_preview(file, cx);
        }
        cx.notify();
    }

    /// Open the pane (persisted, like the toggle) without toggling it shut.
    fn open_review_pane(&mut self) {
        if !self.state.settings.review_open {
            self.state.settings.review_open = true;
            self.state.save_settings();
        }
    }

    /// Show one listing file's uncommitted diff, switching the scope to
    /// Uncommitted first when the persisted scope would hide the file
    /// from the tree. The patch loads through the normal path.
    fn apply_chip_diff(&mut self, relative: String, cx: &mut Context<Self>) {
        // A diff on screen means Review mode, whatever was up before.
        self.review.mode = PaneMode::Review;
        self.clear_preview();
        let scope = self.state.settings.review_scope;
        let in_scope = self.review.data.as_ref().is_some_and(|data| {
            data.scoped(scope)
                .iter()
                .any(|entry| entry.path == relative)
        });
        // Select the chip's file *before* switching scope: `set_review_scope`
        // keeps a selection that is still in the new scope, and the chip's
        // file always is (Uncommitted is unfiltered) — so the scope change,
        // save and single patch load all go through the toolbar's own path,
        // and the selection never lands on the scope's first entry instead.
        self.review.selected = Some(relative);
        if !in_scope && scope != ReviewScope::Uncommitted {
            self.set_review_scope(ReviewScope::Uncommitted, cx);
        } else {
            self.load_patch(cx);
        }
    }

    /// Load a plain file's preview off the UI thread, capped like a patch.
    fn load_preview(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let display = self
            .review
            .data
            .as_ref()
            .and_then(|data| path.strip_prefix(&data.root).ok())
            .map(|relative| relative.display().to_string())
            .unwrap_or_else(|| path.display().to_string());
        self.review.preview = None;
        self.review.preview_loading = true;
        self.review
            .diff_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        self.review.preview_generation += 1;
        let generation = self.review.preview_generation;
        let task = cx.spawn(async move |this, cx| {
            let read_path = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { read_preview(&read_path) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.apply_preview(generation, path, display, result, cx)
            });
        });
        self.review.preview_task = Some(task);
    }

    fn apply_preview(
        &mut self,
        generation: u32,
        path: PathBuf,
        display: String,
        result: Result<PreviewRead, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.review.preview_generation {
            return;
        }
        self.review.preview_loading = false;
        let markdown = is_markdown_path(&path);
        let (read, error) = match result {
            Ok(read) => (read, None),
            Err(message) => (
                PreviewRead {
                    text: String::new(),
                    truncated: false,
                    binary: false,
                    blocks: Vec::new(),
                    diff: None,
                },
                Some(message),
            ),
        };
        self.review.preview = Some(FilePreview {
            path,
            display,
            text: read.text,
            truncated: read.truncated,
            binary: read.binary,
            error,
            markdown,
            rendered: false,
            blocks: read.blocks,
            diff: read.diff,
        });
        cx.notify();
    }

    /// Ticks or unticks one file's mark, pinned to its current revision.
    pub(super) fn toggle_reviewed(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(data) = self.review.data.as_ref() else {
            return;
        };
        let Some(entry) = data.entries.iter().find(|entry| entry.path == path) else {
            return;
        };
        let mark = ReviewedMark {
            project: data.project.clone(),
            path: path.clone(),
            status: entry.letter().to_string(),
            size: entry.size,
            mtime_ms: entry.mtime_ms,
        };
        self.state.settings.toggle_reviewed(mark);
        self.state.save_settings();
        cx.notify();
    }

    fn toggle_collapsed(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.review.collapsed.remove(&path) {
            self.review.collapsed.insert(path);
        }
        cx.notify();
    }

    // -- the divider drag -------------------------------------------------

    fn begin_review_drag(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.review.drag = Some(ReviewDrag);
    }

    pub(super) fn drag_review(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.review.drag.is_none() {
            return;
        }
        let card_inner =
            f32::from(window.viewport_size().width) - shell::RAIL_WIDTH - shell::CARD_INSET - 2.;
        let sidebar = if self.sidebar_visible {
            self.state.sidebar_width()
        } else {
            0.
        };
        let (min, max) = pane_bounds(card_inner, sidebar);
        let width = (f32::from(window.viewport_size().width)
            - shell::CARD_INSET
            - f32::from(event.position.x))
        .clamp(min, max);
        self.state.settings.review_width = Some(width);
        cx.notify();
    }

    pub(super) fn toggle_review_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_review(cx);
    }

    // -- the pane ----------------------------------------------------------

    /// The pane's rendered width: maximized, it takes the conversation's
    /// whole area; otherwise the saved drag width or the 46% default,
    /// clamped so the transcript keeps its floor.
    pub(super) fn pane_width(&self, window: &Window) -> f32 {
        let card_inner =
            f32::from(window.viewport_size().width) - shell::RAIL_WIDTH - shell::CARD_INSET - 2.;
        let sidebar = if self.sidebar_visible {
            self.state.sidebar_width()
        } else {
            0.
        };
        if self.state.settings.review_maximized {
            return card_inner - sidebar - 1.;
        }
        let (min, max) = pane_bounds(card_inner, sidebar);
        self.state
            .settings
            .review_width
            .unwrap_or(0.46 * card_inner)
            .clamp(min, max)
    }

    pub(super) fn toggle_review_maximized(&mut self, cx: &mut Context<Self>) {
        self.state.settings.review_maximized = !self.state.settings.review_maximized;
        self.state.save_settings();
        cx.notify();
    }

    pub(super) fn review_pane(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let maximized = self.state.settings.review_maximized;
        let pane_px = self.pane_width(window);
        let mode = tree_mode(pane_px, self.review.tree_hidden);
        let tree_w = tree_width(pane_px, mode);

        // Maximized, the pane takes the conversation's whole area: no
        // fixed width, no divider to drag. Otherwise the pane is exactly
        // the width pane_width() clamped — the saved drag width or the
        // 46% default, both bounded so the transcript keeps its floor.
        // Rendering the raw saved value here would let a stale width from
        // a wider window squeeze the transcript at narrower ones.
        let mut pane: Div = if maximized {
            div().flex_1()
        } else {
            div().w(px(pane_px)).flex_shrink_0()
        };
        // The pane is the card's rightmost column: it owns the right
        // corners, the way the sidebar owns the left pair.
        pane = pane.rounded_tr(px(11.)).rounded_bl(px(11.));
        pane = pane
            .flex()
            .flex_row()
            .h_full()
            .min_w(px(0.))
            .bg(theme.background);
        if !maximized {
            pane = pane.child(
                div()
                    .id("review-divider")
                    .w(px(5.))
                    .flex_shrink_0()
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .hover(|style| style.bg(theme.row_highlight))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::begin_review_drag))
                    .child(div().w(px(1.)).h_full().bg(theme.border)),
            );
        }
        pane.child(
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(self.review_toolbar(theme, cx))
                .when(self.review.preview.is_some(), |column| {
                    column.child(self.review_file_header(theme, cx))
                })
                .when(
                    self.review.mode == PaneMode::Review
                        && self.review.preview.is_none()
                        && self.review.selected.is_some(),
                    |column| column.child(self.review_diff_header(theme, cx)),
                )
                .child(self.review_body(theme, mode, tree_w, cx)),
        )
    }

    /// Browse mode's toolbar: the same row minus everything diff-shaped —
    /// no scope menu, no totals. Folder name, then refresh, tree toggle,
    /// maximize and close (the pane furniture both modes share).
    fn browse_toolbar(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let folder = self
            .state
            .current_project
            .as_ref()
            .and_then(|project| project.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        div()
            .h(px(TOOLBAR_HEIGHT))
            .flex_shrink_0()
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(8.))
            .border_b_1()
            .border_color(theme.border)
            .child(icon("folder-02", 14., theme.text_muted))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(folder),
            )
            .child(div().flex_1())
            .child(pane_button(
                "browse-refresh",
                "refresh",
                theme,
                false,
                cx.listener(|view, _: &ClickEvent, _window, cx| view.refresh_browse(cx)),
            ))
            .child(pane_button(
                "review-tree",
                "file-01",
                theme,
                self.review.tree_hidden,
                cx.listener(|view, _: &ClickEvent, _window, cx| {
                    view.review.tree_hidden = !view.review.tree_hidden;
                    cx.notify();
                }),
            ))
            .child(pane_button(
                "review-maximize",
                "expand-01",
                theme,
                self.state.settings.review_maximized,
                cx.listener(|view, _: &ClickEvent, _window, cx| {
                    view.toggle_review_maximized(cx);
                }),
            ))
            .child(pane_button(
                "review-close",
                "view-off",
                theme,
                false,
                cx.listener(|view, _: &ClickEvent, _window, cx| view.close_review(cx)),
            ))
    }

    fn review_toolbar(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        if self.review.mode == PaneMode::Browse {
            return self.browse_toolbar(theme, cx);
        }
        let scope = self.state.settings.review_scope;
        let totals = self.review_totals(scope);
        div()
            .h(px(TOOLBAR_HEIGHT))
            .flex_shrink_0()
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(8.))
            .border_b_1()
            .border_color(theme.border)
            // The scope menu: what the comparison reads, with the branch
            // as a read-only detail line.
            .child(
                div()
                    .id("review-scope")
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.row_highlight))
                    .rounded(px(6.))
                    .px(px(6.))
                    .py(px(3.))
                    .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                        view.review.scope_menu_open = !view.review.scope_menu_open;
                        view.review.options_menu_open = false;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(scope_label(scope)),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(theme.text_placeholder)
                            .child("⌄"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.diff_add_text)
                            .child(format!("+{}", totals.0)),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.diff_del_text)
                            .child(format!("−{}", totals.1)),
                    ),
            )
            .child(div().flex_1())
            .when_some(self.review.refreshed.clone(), |row, stamp| {
                row.child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.text_placeholder)
                        .child(format!("refreshed {stamp}")),
                )
            })
            .child(pane_button(
                "review-refresh",
                "refresh",
                theme,
                false,
                cx.listener(|view, _: &ClickEvent, _window, cx| view.refresh_review(cx)),
            ))
            .child(pane_button(
                "review-options",
                "more-horizontal",
                theme,
                self.review.options_menu_open,
                cx.listener(|view, _: &ClickEvent, _window, cx| {
                    view.review.options_menu_open = !view.review.options_menu_open;
                    view.review.scope_menu_open = false;
                    cx.notify();
                }),
            ))
            .child(pane_button(
                "review-tree",
                "file-01",
                theme,
                self.review.tree_hidden,
                cx.listener(|view, _: &ClickEvent, _window, cx| {
                    view.review.tree_hidden = !view.review.tree_hidden;
                    cx.notify();
                }),
            ))
            .child(pane_button(
                "review-maximize",
                "expand-01",
                theme,
                self.state.settings.review_maximized,
                cx.listener(|view, _: &ClickEvent, _window, cx| {
                    view.toggle_review_maximized(cx);
                }),
            ))
            .child(pane_button(
                "review-close",
                "view-off",
                theme,
                false,
                cx.listener(|view, _: &ClickEvent, _window, cx| view.close_review(cx)),
            ))
    }

    /// The header totals: the scope's numstat sums, plus the selected
    /// untracked file's patch counts once it has been read.
    fn review_totals(&self, scope: ReviewScope) -> (u64, u64) {
        let Some(data) = self.review.data.as_ref() else {
            return (0, 0);
        };
        let (mut added, mut removed) = data.totals(scope);
        if let (Some(path), Some(patch)) = (&self.review.selected, self.review.patch.as_ref())
            && let Some(entry) = data.entries.iter().find(|entry| entry.path == *path)
            && entry.kind == EntryKind::Untracked
            && !patch.binary
        {
            added += patch.added;
            removed += patch.removed;
        }
        (added, removed)
    }

    fn review_diff_header(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let Some(data) = self.review.data.as_ref() else {
            return div();
        };
        let Some(path) = self.review.selected.clone() else {
            return div();
        };
        let scope = self.state.settings.review_scope;
        let Some(entry) = data.entries.iter().find(|entry| entry.path == path) else {
            return div();
        };
        let counts = file_counts(data, scope, entry, self.review.patch.as_ref());
        div()
            .h(px(34.))
            .flex_shrink_0()
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(8.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("review-path-header")
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .text_color(theme.text_muted)
                    .tooltip(path_tooltip(&path))
                    .child(middle_truncate(&path, 56)),
            )
            .child(self.counts_chip(theme, &counts))
            .child(pane_button(
                "review-copy-path",
                "copy-01",
                theme,
                false,
                cx.listener(move |_view, _: &ClickEvent, _window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                }),
            ))
    }

    fn counts_chip(&self, theme: &Theme, counts: &FileCounts) -> Div {
        if counts.binary {
            return div()
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child("Binary file");
        }
        if counts.fresh {
            return div()
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child("new");
        }
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.diff_add_text)
                    .child(format!("+{}", counts.added)),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.diff_del_text)
                    .child(format!("−{}", counts.removed)),
            )
    }

    fn review_body(
        &mut self,
        theme: &Theme,
        mode: TreeMode,
        tree_w: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let diff_area = self.review_diff_area(theme, cx);
        match mode {
            TreeMode::Column => div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h(px(0.))
                .child(diff_area)
                .child(
                    div()
                        .w(px(tree_w))
                        .flex_shrink_0()
                        .border_l_1()
                        .border_color(theme.border)
                        .child(self.pane_tree(theme, cx)),
                )
                .into_any_element(),
            // Too narrow for two columns: the tree (filter box included)
            // floats over the diff instead of crushing both into slivers.
            // It anchors to this body's right edge at tree_w — already
            // capped to the pane width by tree_width() — landing below
            // the toolbar, where the toggle that hides it lives. The
            // toolbar toggle still hides it outright.
            TreeMode::Overlay => div()
                .relative()
                .flex()
                .flex_row()
                .flex_1()
                .min_h(px(0.))
                .child(diff_area)
                .child(
                    div()
                        .id("review-tree-float")
                        .debug_selector(|| "review-tree-float".to_string())
                        .absolute()
                        .top(px(0.))
                        .right(px(0.))
                        .bottom(px(0.))
                        .w(px(tree_w))
                        .max_w_full()
                        .bg(theme.surface)
                        .border_l_1()
                        .border_color(theme.border)
                        .shadow(shadow(theme))
                        .child(self.pane_tree(theme, cx)),
                )
                .into_any_element(),
            TreeMode::Hidden => diff_area.into_any_element(),
        }
    }

    /// The preview's header: the path (no counts — there is no diff),
    /// copy-path, and the two ways back to the system's file handling
    /// that a chip click used to be.
    fn review_file_header(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let Some(preview) = self.review.preview.as_ref() else {
            return div();
        };
        let path = preview.path.clone();
        let display = preview.display.clone();
        let markdown = preview.markdown;
        let rendered = preview.rendered;
        let copy_path = path.clone();
        let reveal_path = path.clone();
        div()
            .h(px(34.))
            .flex_shrink_0()
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(8.))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("review-file-header")
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .text_color(theme.text_muted)
                    .tooltip(path_tooltip(&path.display().to_string()))
                    .child(middle_truncate(&display, 56)),
            )
            // Markdown only: the formatted/raw toggle. An eye — the
            // conventional "preview" glyph, unlike `layout-align-left`,
            // which reads as the raw side. `pane_button`'s active wash
            // shows which side is up.
            .when(markdown, |row| {
                row.child(pane_button(
                    "review-file-rendered",
                    "view",
                    theme,
                    rendered,
                    cx.listener(|view, _: &ClickEvent, _window, cx| {
                        view.toggle_preview_rendered(cx);
                    }),
                ))
            })
            .child(pane_button(
                "review-file-copy-path",
                "copy-01",
                theme,
                false,
                cx.listener(move |_view, _: &ClickEvent, _window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        copy_path.display().to_string(),
                    ));
                }),
            ))
            .child(pane_button(
                "review-file-reveal",
                "folder-open",
                theme,
                false,
                cx.listener(move |_view, _: &ClickEvent, _window, _cx| {
                    reveal(&reveal_path);
                }),
            ))
            .child(pane_button(
                "review-file-open",
                "arrow-up-right-01",
                theme,
                false,
                cx.listener(move |_view, _: &ClickEvent, _window, _cx| {
                    crate::appkit::open_with_system(&path.display().to_string());
                }),
            ))
    }

    /// The header's Markdown toggle: formatted rendering or raw lines.
    /// A no-op for a preview with no formatted side.
    fn toggle_preview_rendered(&mut self, cx: &mut Context<Self>) {
        if let Some(preview) = self.review.preview.as_mut()
            && preview.markdown
        {
            preview.rendered = !preview.rendered;
            // A fresh rendering starts at the top, like a fresh patch.
            self.review
                .diff_scroll
                .set_offset(gpui::point(px(0.), px(0.)));
        }
        cx.notify();
    }

    /// The pane's right-hand tree in whichever mode is up.
    fn pane_tree(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        if self.review.mode == PaneMode::Browse {
            self.browse_tree(theme, cx)
        } else {
            self.review_tree(theme, cx)
        }
    }

    /// Browse mode with no file chosen yet: its own quiet states, never
    /// the git error cards (browse has no git dependency).
    fn browse_empty_area(&mut self, theme: &Theme) -> Div {
        if self.review.browse_loading {
            return div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .justify_center()
                .child(spinner(theme));
        }
        match &self.review.browse {
            Some(browse) if browse.files.is_empty() && !browse.cap_hit => centered_card(
                theme,
                "No files in this project",
                "The walk found nothing to list.",
            ),
            Some(_) => centered_card(
                theme,
                "Select a file to preview",
                "Browse the project tree on the right.",
            ),
            None => centered_card(
                theme,
                "Not inside a project",
                "Open a project folder first.",
            ),
        }
    }

    fn review_diff_area(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        // A plain-file preview first: it is the reader's current file even
        // while the listing beside it is loading or errored.
        if self.review.preview_loading && self.review.preview.is_none() {
            return div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .justify_center()
                .child(spinner(theme));
        }
        if let Some(preview) = self.review.preview.as_ref() {
            if let Some(error) = &preview.error {
                return centered_card(theme, "Could not read this file", error);
            }
            if preview.binary {
                return centered_card(
                    theme,
                    "Binary file",
                    "Git will not decode it here; open it in your editor.",
                );
            }
            if preview.text.is_empty() && !preview.truncated {
                return centered_card(theme, "Empty file", &preview.display.clone());
            }
            let truncated_note = preview.truncated.then(|| {
                div()
                    .px(px(10.))
                    .py(px(4.))
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child("First 1 MiB of this file shown")
            });
            // Formatted Markdown: the same parser/renderer the transcript
            // answers use, with no selection state — `state: None` draws
            // plain text and leaves links inert, which is the right v1 for
            // a preview (clicking through is the raw side's job via the
            // header's Open button). Blocks were parsed once at load.
            if preview.rendered && preview.markdown {
                let scale = gpui_kit::markdown_view::TypeScale::answer();
                let keys = gpui_kit::markdown_view::SelectionKeys {
                    state: None,
                    row: 0,
                    next: std::cell::Cell::new(0),
                    selection: None,
                    block_texts: std::rc::Rc::new(std::cell::RefCell::new(
                        std::collections::HashMap::new(),
                    )),
                    focus: &self.transcript_focus,
                };
                let mut column = div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .gap(px(12.))
                    .text_size(scale.font_size)
                    .line_height(scale.line_height)
                    .text_color(theme.text);
                for block in &preview.blocks {
                    column = column.child(gpui_kit::markdown_view::block(
                        block, theme, theme.text, scale, &keys, cx,
                    ));
                }
                let rendered = div()
                    .id("review-file-scroll")
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .track_scroll(&self.review.diff_scroll)
                    .child(div().px(px(14.)).py(px(12.)).child(column));
                return div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .overflow_hidden()
                    .children(truncated_note)
                    .child(rendered);
            }
            let body = match preview.diff.as_ref() {
                // The line table was built at load; nothing is re-parsed or
                // cloned per frame.
                Some(diff) => {
                    diff::view_text(diff, theme, &self.review.diff_scroll).into_any_element()
                }
                None => div().into_any_element(),
            };
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .overflow_hidden()
                .children(truncated_note)
                .child(body);
        }
        if self.review.mode == PaneMode::Browse {
            return self.browse_empty_area(theme);
        }
        if self.review.error.is_some() || self.review.data.is_none() && !self.review.loading {
            return self.review_state_card(theme);
        }
        if self.review.loading && self.review.data.is_none() {
            return div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .justify_center()
                .child(spinner(theme));
        }
        let Some(patch) = self.review.patch.as_ref() else {
            if let Some(error) = &self.review.patch_error {
                return centered_card(theme, "Could not read this file's diff", &error.detail());
            }
            return div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_placeholder)
                        .child("Select a file to read its diff"),
                );
        };
        if patch.binary {
            return centered_card(
                theme,
                "Binary file",
                "Git will not decode it here; open it in your editor.",
            );
        }
        let parsed = diff::parse_unified(&patch.text);
        let truncated_note = patch.truncated.then(|| {
            div()
                .px(px(10.))
                .py(px(4.))
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child("First 1 MiB of this patch shown")
        });
        let diff_view = diff::view(&parsed, theme, &self.review.diff_scroll);
        // min_w(0) + overflow_hidden: without the hidden overflow this
        // wrapper is a flex item with Visible overflow, so GPUI gives it
        // a content-based automatic minimum size — a long diff line then
        // refuses to shrink, holds its unwrapped width, and pushes the
        // tree column clean off the pane's right edge (the files pane
        // "disappearing" mid-drag while the diff runs past the edge).
        // Hidden overflow makes the automatic minimum 0, so the wrapper
        // takes exactly the width the body row allots it and the tree
        // stays on screen. Verified with a headless layout probe.
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .overflow_hidden()
            .children(truncated_note)
            .child(diff_view)
    }

    fn review_state_card(&self, theme: &Theme) -> Div {
        if let Some(error) = &self.review.error {
            let (title, detail) = match error {
                GitError::NoProject => ("Not inside a project", error.detail()),
                GitError::NotARepository => (
                    "Not a git repository",
                    self.state
                        .current_project
                        .as_ref()
                        .map(|project| project.display().to_string())
                        .unwrap_or_default(),
                ),
                GitError::GitMissing(_) => ("git not found", error.detail()),
                other => ("Could not read the repository", other.detail()),
            };
            return centered_card(theme, title, &detail);
        }
        if self
            .review
            .data
            .as_ref()
            .is_some_and(|data| data.scoped(self.state.settings.review_scope).is_empty())
        {
            let data = self.review.data.as_ref().unwrap();
            let scope = self.state.settings.review_scope;
            let total = data.entries.len();
            // An empty scope is not an empty repository: say which reading
            // came up empty and point at the menu that switches it.
            let title = if total == 0 {
                "No uncommitted changes".to_string()
            } else {
                format!("No {} changes", scope_label(scope).to_lowercase())
            };
            let mut lines = vec![data.branch.label()];
            if total > 0 {
                lines.push(format!(
                    "{total} changed file{} in the repository — switch the scope menu to read them.",
                    if total == 1 { "" } else { "s" }
                ));
            }
            if let Some(subject) = &data.last_subject {
                lines.push(format!("Last commit: {subject}"));
            }
            return centered_card(theme, &title, &lines.join("\n"));
        }
        div()
            .flex_1()
            .min_w(px(0.))
            .flex()
            .items_center()
            .justify_center()
            .child(spinner(theme))
    }

    /// The pane's right column in Browse mode: the all-files tree. Same
    /// shell as the review tree (filter box, count line, cap note, scroll)
    /// minus everything diff-shaped: no status letters, no reviewed
    /// checkboxes — a file row is its name, a folder row its chevron.
    fn browse_tree(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let filter_box = div()
            .w_full()
            .rounded(px(8.))
            .bg(theme.sidebar)
            .border_1()
            .border_color(theme.border)
            .px(px(10.))
            .py(px(6.))
            .child(self.browse_filter.clone());
        let Some(browse) = self.review.browse.as_ref() else {
            // A walk is on its way, or there is no project to walk at all.
            // The latter must not sit on a spinner forever: with no project
            // open, no render trigger will ever fire to clear it.
            let body = if self.review.browse_loading || self.state.current_project.is_some() {
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(spinner(theme))
                    .into_any_element()
            } else {
                centered_card(
                    theme,
                    "Not inside a project",
                    "Open a project folder first.",
                )
                .into_any_element()
            };
            return div()
                .flex()
                .flex_col()
                .h_full()
                .min_h(px(0.))
                .p(px(10.))
                .gap(px(8.))
                .child(filter_box)
                .child(body);
        };
        let query = self.review.browse_filter_query.clone();
        let total = browse.files.len();
        let filtered: Vec<String> = if query.trim().is_empty() {
            browse.files.clone()
        } else {
            rank(&query, &browse.files, |path| path.clone())
                .into_iter()
                .cloned()
                .collect()
        };
        let cap_hit = browse.cap_hit;
        let cap_note = cap_hit.then(|| {
            div()
                .px(px(10.))
                .py(px(4.))
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child(format!(
                    "Showing the first {} entries",
                    crate::files::BROWSE_CAP
                ))
        });
        let skipped = browse.skipped;
        let skipped_note = (skipped > 0).then(|| {
            div()
                .px(px(10.))
                .py(px(4.))
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child(format!(
                    "{skipped} {} could not be listed",
                    if skipped == 1 { "entry" } else { "entries" }
                ))
        });
        div()
            .flex()
            .flex_col()
            .h_full()
            .min_h(px(0.))
            .p(px(10.))
            .gap(px(8.))
            .child(filter_box)
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_muted)
                    .child(format!(
                        "{total} {}",
                        if total == 1 { "file" } else { "files" }
                    )),
            )
            .children(cap_note)
            .children(skipped_note)
            .child(
                div()
                    .id("browse-tree-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .track_scroll(&self.review.browse_scroll)
                    .child(self.browse_rows(theme, &filtered, cx)),
            )
    }

    /// Browse rows: the folder tree over the walk, or the flat fuzzy
    /// matches while the filter has text (the review tree's split).
    fn browse_rows(
        &self,
        theme: &Theme,
        files: &[String],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if files.is_empty() {
            return div()
                .px(px(4.))
                .py(px(8.))
                .text_size(px(12.))
                .text_color(theme.text_placeholder)
                .child("No files found")
                .into_any_element();
        }
        if !self.review.browse_filter_query.trim().is_empty() {
            return div()
                .flex()
                .flex_col()
                .children(
                    files
                        .iter()
                        .map(|path| self.browse_file_row(theme, path, 0, cx)),
                )
                .into_any_element();
        }
        let tree = self.review.browse.as_ref().map(|browse| &browse.tree);
        match tree {
            Some(tree) => div()
                .flex()
                .flex_col()
                .children(self.browse_nodes(theme, tree, 0, cx))
                .into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn browse_nodes(
        &self,
        theme: &Theme,
        nodes: &[BrowseNode],
        depth: usize,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        nodes
            .iter()
            .map(|node| {
                if node.dir {
                    let collapsed = self.review.browse_collapsed.contains(&node.path);
                    let toggle = node.path.clone();
                    let header = div()
                        .id(gpui::SharedString::from(format!(
                            "browse-dir-{}",
                            node.path
                        )))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .pl(px(depth as f32 * 12.))
                        .py(px(3.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.row_highlight))
                        .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                            view.toggle_browse_collapsed(toggle.clone(), cx);
                        }))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.text_placeholder)
                                .child(if collapsed { "▸" } else { "▾" }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(node.name.clone()),
                        );
                    let mut column = div().flex().flex_col().w_full().child(header);
                    if !collapsed {
                        column = column.children(self.browse_nodes(
                            theme,
                            &node.children,
                            depth + 1,
                            cx,
                        ));
                    }
                    column.into_any_element()
                } else {
                    self.browse_file_row(theme, &node.path, depth, cx)
                        .into_any_element()
                }
            })
            .collect()
    }

    /// One file row: its name, indented to its folder. No letter, no
    /// checkbox, no counts — those are the review tree's diff vocabulary.
    fn browse_file_row(
        &self,
        theme: &Theme,
        path: &str,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.review.preview.as_ref().is_some_and(|preview| {
            self.review
                .browse
                .as_ref()
                .is_some_and(|browse| browse.root.join(path) == preview.path)
        });
        let name = path.rsplit('/').next().unwrap_or(path).to_string();
        let select = path.to_string();
        div()
            .id(gpui::SharedString::from(format!("browse-file-{path}")))
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(depth as f32 * 12. + 14.))
            .pr(px(8.))
            .py(px(3.))
            .cursor_pointer()
            .when(selected, |row| row.bg(theme.row_highlight))
            .hover(|style| style.bg(theme.row_highlight))
            .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                view.select_browse_file(select.clone(), cx);
            }))
            .child(
                div()
                    .id(gpui::SharedString::from(format!("browse-name-{path}")))
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .text_color(theme.text)
                    .truncate()
                    .tooltip(path_tooltip(path))
                    .child(middle_truncate(&name, 30)),
            )
    }

    fn review_tree(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let scope = self.state.settings.review_scope;
        // Owned copies: the tree's rows run `&mut self` handlers, and
        // references into `self.review.data` would conflict with them.
        let scoped: Vec<StatusEntry> = self
            .review
            .data
            .as_ref()
            .map(|data| data.scoped(scope).into_iter().cloned().collect())
            .unwrap_or_default();
        let project = self.review.data.as_ref().map(|data| data.project.clone());
        let reviewed = scoped
            .iter()
            .filter(|entry| {
                project
                    .as_ref()
                    .is_some_and(|project| self.state.settings.is_reviewed(project, &entry.path))
            })
            .count();
        let query = self.review.filter_query.clone();
        let total = scoped.len();
        let filtered: Vec<StatusEntry> = if query.trim().is_empty() {
            scoped
        } else {
            rank(&query, &scoped, |entry| entry.path.clone())
                .into_iter()
                .cloned()
                .collect()
        };
        let file_cap_note = self
            .review
            .data
            .as_ref()
            .is_some_and(|data| data.file_cap_hit)
            .then(|| {
                div()
                    .px(px(10.))
                    .py(px(4.))
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(format!("Showing the first {} files", crate::git::FILE_CAP))
            });

        div()
            .flex()
            .flex_col()
            .h_full()
            .min_h(px(0.))
            .p(px(10.))
            .gap(px(8.))
            .child(
                div()
                    .w_full()
                    .rounded(px(8.))
                    .bg(theme.sidebar)
                    .border_1()
                    .border_color(theme.border)
                    .px(px(10.))
                    .py(px(6.))
                    .child(self.review_filter.clone()),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_muted)
                    .child(format!("Reviewed {} of {}", reviewed, total)),
            )
            .children(file_cap_note)
            .child(
                div()
                    .id("review-tree-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .track_scroll(&self.review.tree_scroll)
                    .child(self.tree_rows(theme, &filtered, cx)),
            )
    }

    /// The tree's rows: a folder tree over the changed paths, or the flat
    /// fuzzy matches while the filter has text.
    fn tree_rows(
        &mut self,
        theme: &Theme,
        entries: &[StatusEntry],
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if entries.is_empty() {
            return div()
                .px(px(4.))
                .py(px(8.))
                .text_size(px(12.))
                .text_color(theme.text_placeholder)
                .child("No files in this scope")
                .into_any_element();
        }
        if !self.review.filter_query.trim().is_empty() {
            return div()
                .flex()
                .flex_col()
                .children(
                    entries
                        .iter()
                        .map(|entry| self.tree_file_row(theme, entry, 0, cx)),
                )
                .into_any_element();
        }
        let tree = build_tree(entries);
        div()
            .flex()
            .flex_col()
            .children(self.tree_nodes(theme, &tree, entries, 0, cx))
            .into_any_element()
    }

    fn tree_nodes(
        &mut self,
        theme: &Theme,
        nodes: &[TreeNode],
        entries: &[StatusEntry],
        depth: usize,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        nodes
            .iter()
            .map(|node| {
                if node.dir {
                    let collapsed = self.review.collapsed.contains(&node.path);
                    let toggle = node.path.clone();
                    let header = div()
                        .id(gpui::SharedString::from(format!("tree-dir-{}", node.path)))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .pl(px(depth as f32 * 12.))
                        .py(px(3.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.row_highlight))
                        .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                            view.toggle_collapsed(toggle.clone(), cx);
                        }))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(theme.text_placeholder)
                                .child(if collapsed { "▸" } else { "▾" }),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(node.name.clone()),
                        );
                    // The folder is a column: its header, then its children
                    // stacked below it, each indented one step deeper. As
                    // children of the header row they would sit beside it.
                    let mut column = div().flex().flex_col().w_full().child(header);
                    if !collapsed {
                        column = column.children(self.tree_nodes(
                            theme,
                            &node.children,
                            entries,
                            depth + 1,
                            cx,
                        ));
                    }
                    column.into_any_element()
                } else {
                    let index = node.entry.unwrap_or(0);
                    self.tree_file_row(theme, &entries[index], depth, cx)
                        .into_any_element()
                }
            })
            .collect()
    }

    fn tree_file_row(
        &mut self,
        theme: &Theme,
        entry: &StatusEntry,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let path = entry.path.clone();
        let reviewed = self
            .review
            .data
            .as_ref()
            .is_some_and(|data| self.state.settings.is_reviewed(&data.project, &entry.path));
        let toggle_path = path.clone();
        let name = entry
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&entry.path)
            .to_string();
        let letter = entry.letter();
        let staged_only = entry.staged() && !entry.unstaged();
        let select = path.clone();
        div()
            .id(gpui::SharedString::from(format!("tree-file-{}", path)))
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(depth as f32 * 12.))
            .pr(px(8.))
            .py(px(3.))
            .cursor_pointer()
            .when(
                self.review.selected.as_deref() == Some(path.as_str()),
                |row| row.bg(theme.row_highlight),
            )
            .hover(|style| style.bg(theme.row_highlight))
            .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                view.select_review_file(select.clone(), cx);
            }))
            .child(
                div()
                    .id(gpui::SharedString::from(format!("tree-name-{}", path)))
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .text_color(if reviewed {
                        theme.text_placeholder
                    } else {
                        theme.text
                    })
                    .truncate()
                    .tooltip(path_tooltip(&path))
                    .child(middle_truncate(&name, 30)),
            )
            .child(review_checkbox(theme, reviewed, cx, toggle_path))
            .child(
                div()
                    .w(px(10.))
                    .text_size(px(10.))
                    .text_color(if staged_only {
                        theme.text_placeholder
                    } else {
                        theme.text_muted
                    })
                    .child(letter.to_string()),
            )
    }

    // -- the popovers ------------------------------------------------------

    pub(super) fn scope_menu_overlay(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let scope = self.state.settings.review_scope;
        let branch = self
            .review
            .data
            .as_ref()
            .map(|data| data.branch.label())
            .unwrap_or_else(|| "—".to_string());
        // The pane is docked to the card's right edge, so its left edge is
        // the viewport minus the pane's width (minus the card's 1px frame):
        // the menu opens under the scope button, not across the window.
        let pane_x = f32::from(window.viewport_size().width) - self.pane_width(window) - 1.;
        let left = pane_x + 12.;
        let mut panel = shell::menu(theme, 220., "review-scope-menu")
            .absolute()
            .top(px(shell::TITLEBAR_HEIGHT
                + shell::CARD_INSET
                + TOOLBAR_HEIGHT
                + 4.))
            .left(px(left));
        for candidate in [
            ReviewScope::Uncommitted,
            ReviewScope::Unstaged,
            ReviewScope::Staged,
        ] {
            let chosen = candidate == scope;
            let pick = cx.listener(move |view, _: &ClickEvent, _window, cx| {
                view.set_review_scope(candidate, cx);
            });
            panel = panel.child(
                div()
                    .id(gpui::SharedString::from(format!(
                        "scope-{}",
                        scope_label(candidate)
                    )))
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.surface_hover))
                    .on_click(pick)
                    .child(div().text_size(px(13.)).child(scope_label(candidate)))
                    .when(chosen, |row| {
                        row.child(div().text_size(px(12.)).text_color(theme.accent).child("✓"))
                    }),
            );
        }
        panel = panel.child(
            div()
                .px(px(8.))
                .py(px(4.))
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child(branch),
        );
        shell::backdrop("review-scope-backdrop")
            .bg(rgba(0x00000002))
            .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                view.review.scope_menu_open = false;
                cx.notify();
            }))
            .child(panel)
            .into_any_element()
    }

    pub(super) fn options_menu_overlay(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let paths: Vec<String> = self
            .review
            .data
            .as_ref()
            .map(|data| {
                data.scoped(self.state.settings.review_scope)
                    .into_iter()
                    .map(|entry| entry.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        let selected = self.review.selected.clone();
        let root = self.review.data.as_ref().map(|data| data.root.clone());
        let copy = cx.listener(move |view, _: &ClickEvent, _window, cx| {
            view.review.options_menu_open = false;
            cx.write_to_clipboard(ClipboardItem::new_string(paths.join("\n")));
        });
        let reveal_path = selected.clone().zip(root.clone());
        let reveal = cx.listener(move |view, _: &ClickEvent, _window, _cx| {
            view.review.options_menu_open = false;
            if let Some((path, root)) = &reveal_path {
                reveal(&root.join(path));
            }
        });
        let open_path = selected.clone().zip(root);
        let open = cx.listener(move |view, _: &ClickEvent, _window, _cx| {
            view.review.options_menu_open = false;
            if let Some((path, root)) = &open_path {
                crate::appkit::open_with_system(&root.join(path).display().to_string());
            }
        });
        shell::backdrop("review-options-backdrop")
            .bg(rgba(0x00000002))
            .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                view.review.options_menu_open = false;
                cx.notify();
            }))
            .child(
                shell::menu(theme, 220., "review-options-menu")
                    .absolute()
                    .top(px(shell::TITLEBAR_HEIGHT
                        + shell::CARD_INSET
                        + TOOLBAR_HEIGHT
                        + 4.))
                    .right(px(shell::CARD_INSET + 8.))
                    .child(option_row(
                        theme,
                        "review-copy-paths",
                        "Copy paths",
                        "copy-01",
                        copy,
                    ))
                    .child(option_row(
                        theme,
                        "review-reveal",
                        "Reveal in Finder",
                        "folder-open",
                        reveal,
                    ))
                    .child(option_row(
                        theme,
                        "review-open",
                        "Open in default app",
                        "arrow-up-right-01",
                        open,
                    )),
            )
            .into_any_element()
    }
}

/// One row of the ⋯ menu: generic over the handler so each `cx.listener`
/// closure — a distinct type — fits the same slot.
fn option_row(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    glyph: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(9.))
        .h(px(30.))
        .px(px(8.))
        .rounded(px(6.))
        .cursor_pointer()
        .hover(|style| style.bg(theme.surface_hover))
        .on_click(on_click)
        .child(icon(glyph, 14., theme.text_muted))
        .child(div().text_size(px(13.)).child(label))
}

/// The tooltip's content: one path, drawn in the frame's theme. gpui 0.2.2
/// builds tooltips from entity views, so the path rides in a tiny view.
struct PathTip {
    path: String,
}

impl Render for PathTip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx
            .try_global::<gpui_kit::theme::CurrentTheme>()
            .map(|current| current.0.clone())
            .unwrap_or_else(gpui_kit::theme::light);
        div()
            .px(px(8.))
            .py(px(5.))
            .rounded(px(6.))
            .bg(theme.surface)
            .border_1()
            .border_color(theme.border)
            .text_size(px(11.))
            .text_color(theme.text)
            .child(self.path.clone())
    }
}

/// The tooltip builder for one path: the full path, never the truncated row.
fn path_tooltip(path: &str) -> impl Fn(&mut Window, &mut gpui::App) -> AnyView + 'static {
    let path = path.to_string();
    move |_, cx| {
        let tip_path = path.clone();
        AnyView::from(cx.new(move |_| PathTip { path: tip_path }))
    }
}

/// A small toolbar button bound to the view, mirroring `icon_button` but
/// taking a `cx.listener` handler.
fn pane_button(
    id: &'static str,
    name: &'static str,
    theme: &Theme,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.))
        .rounded(px(6.))
        .cursor_pointer()
        .when(active, |button| button.bg(theme.rail_selection))
        .hover(|style| style.bg(theme.row_highlight))
        .on_click(on_click)
        .child(icon(name, 14., theme.text_muted))
}

/// The reviewed checkbox: a hairline square that fills with the accent and
/// a tick when marked.
fn review_checkbox(
    theme: &Theme,
    checked: bool,
    cx: &mut Context<AppView>,
    path: String,
) -> Stateful<Div> {
    div()
        .id(gpui::SharedString::from(format!("review-check-{}", path)))
        .size(px(14.))
        .rounded(px(4.))
        .border_1()
        .border_color(theme.border)
        .cursor_pointer()
        .when(checked, |checked_box| {
            checked_box.bg(theme.accent).border_color(theme.accent)
        })
        .hover(|style| style.bg(theme.row_highlight))
        .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
            view.toggle_reviewed(path.clone(), cx);
        }))
        .when(checked, |checked_box| {
            checked_box.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size_full()
                    .text_size(px(9.))
                    .text_color(theme.background)
                    .child("✓"),
            )
        })
}

/// A centred card: the pane's empty and error states, never a blank pane.
fn centered_card(theme: &Theme, title: &str, detail: &str) -> Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .child(
            div()
                .text_size(px(15.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_muted)
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(theme.text_placeholder)
                .text_center()
                .child(detail.to_string()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_column_narrows_with_the_pane_and_floors_at_the_filter_minimum() {
        assert_eq!(tree_width(700., TreeMode::Column), TREE_WIDTH);
        // At TREE_BREAK the full 300px column would leave the diff only
        // 260px — below DIFF_MIN — so it stays capped until the pane can
        // afford both.
        assert_eq!(
            tree_width(TREE_BREAK, TreeMode::Column),
            TREE_BREAK - DIFF_MIN
        );
        // Below the break the column narrows with the pane, held at the
        // floor the filter box needs.
        assert_eq!(tree_width(500., TreeMode::Column), TREE_MIN);
        assert_eq!(tree_width(SPLIT_MIN, TreeMode::Column), TREE_MIN);
    }

    #[test]
    fn the_toggle_hides_the_tree_at_any_width() {
        assert_eq!(tree_mode(700., true), TreeMode::Hidden);
        assert_eq!(tree_mode(320., true), TreeMode::Hidden);
    }

    /// Regression: dragging the pane closed used to crush the tree (and
    /// its filter box) into the diff, then slide the float off the pane
    /// edge, while the side-by-side diff went unreadable first. The tree
    /// now pops out to its float the moment side-by-side would starve
    /// the diff — below SPLIT_MIN — at its full float width, capped to
    /// the pane so it always sits wholly on screen; widening past the
    /// split returns to side-by-side columns.
    #[test]
    fn dragging_closed_overlays_the_tree_instead_of_losing_the_filter() {
        for pane_px in [275., PANE_MIN, 400., SPLIT_MIN - 1.] {
            assert_eq!(
                tree_mode(pane_px, false),
                TreeMode::Overlay,
                "pane {pane_px}px overlays"
            );
            let float_w = tree_width(pane_px, TreeMode::Overlay);
            assert_eq!(
                float_w,
                TREE_FLOAT_WIDTH.min(pane_px),
                "pane {pane_px}px float is full-width, capped to the pane"
            );
            assert!(
                float_w <= pane_px,
                "pane {pane_px}px float never slides off the right edge"
            );
        }
        for pane_px in [SPLIT_MIN, 560., 620., 700.] {
            assert_eq!(
                tree_mode(pane_px, false),
                TreeMode::Column,
                "pane {pane_px}px is side by side"
            );
            let column_w = tree_width(pane_px, TreeMode::Column);
            assert!(
                column_w >= TREE_MIN,
                "pane {pane_px}px column never below the filter floor"
            );
            // The diff beside the column always keeps its readable strip:
            // the column exists only while that holds.
            assert!(
                pane_px - column_w >= DIFF_MIN,
                "pane {pane_px}px diff keeps {DIFF_MIN}px beside the tree"
            );
        }
        assert_eq!(tree_width(700., TreeMode::Hidden), 0.);
    }

    #[test]
    fn the_floor_holds_for_both_default_and_drag() {
        // A wide card: the pane grows until the transcript hits the floor.
        assert_eq!(pane_bounds(1340., 240.), (275., 275.));
        // No sidebar, huge card: the pane may grow past any usual maximum.
        assert_eq!(pane_bounds(2000., 0.), (PANE_MIN, 1175.));
        // Card too narrow for both: the pane yields down to nothing.
        assert_eq!(pane_bounds(700., 240.), (0., 0.));
    }

    #[test]
    fn middle_truncation_keeps_both_ends() {
        assert_eq!(middle_truncate("short.rs", 10), "short.rs");
        let truncated = middle_truncate("a/very/long/path/to/a/file.rs", 12);
        assert_eq!(truncated.chars().count(), 12);
        assert!(truncated.starts_with('a'));
        assert!(truncated.ends_with(".rs"));
        assert!(truncated.contains('…'));
    }

    #[test]
    fn the_folder_tree_groups_files_under_their_directories() {
        let entries: Vec<StatusEntry> = vec![
            StatusEntry {
                kind: EntryKind::Untracked,
                path: "docs/feasibility/a.rs".into(),
                original: None,
                x: '?',
                y: '?',
                size: 0,
                mtime_ms: 0,
            },
            StatusEntry {
                kind: EntryKind::Changed,
                path: "docs/other.rs".into(),
                original: None,
                x: 'M',
                y: '.',
                size: 0,
                mtime_ms: 0,
            },
            StatusEntry {
                kind: EntryKind::Changed,
                path: "root.rs".into(),
                original: None,
                x: '.',
                y: 'M',
                size: 0,
                mtime_ms: 0,
            },
        ];
        let tree = build_tree(&entries);
        assert_eq!(tree.len(), 2);
        assert!(tree[0].dir && tree[0].name == "docs");
        assert_eq!(tree[0].children.len(), 2);
        assert_eq!(tree[0].children[0].name, "feasibility");
        assert!(tree[0].children[0].children[0].entry.is_some());
        assert_eq!(tree[1].name, "root.rs");
        assert!(!tree[1].dir);
    }

    #[test]
    fn directory_paths_carry_their_prefix_so_collapse_keys_never_collide() {
        // Regression (audit, 2026-12-14): a directory node was keyed by
        // the joined path of its deepest child, so `src/ui`'s node
        // carried "ui" — the same collapse key as a top-level `ui`
        // folder — and the `src` node carried "src/ui".
        let entry = |path: &str| StatusEntry {
            kind: EntryKind::Untracked,
            path: path.into(),
            original: None,
            x: '?',
            y: '?',
            size: 0,
            mtime_ms: 0,
        };
        let tree = build_tree(&[
            entry("src/ui/review.rs"),
            entry("ui/app.rs"),
            entry("src/main.rs"),
        ]);
        let src = tree
            .iter()
            .find(|node| node.dir && node.name == "src")
            .expect("src dir");
        assert_eq!(src.path, "src");
        let src_ui = src
            .children
            .iter()
            .find(|node| node.dir && node.name == "ui")
            .expect("src/ui dir");
        assert_eq!(src_ui.path, "src/ui");
        let top_ui = tree
            .iter()
            .find(|node| node.dir && node.name == "ui")
            .expect("top ui dir");
        assert_eq!(
            top_ui.path, "ui",
            "distinct from src/ui: no shared collapse key"
        );
    }

    #[test]
    fn counts_come_from_the_half_the_scope_reads() {
        let data = ReviewData {
            root: "/repo".into(),
            project: "/repo".into(),
            branch: BranchInfo::Named("main".into()),
            entries: Vec::new(),
            unstaged_counts: [(
                "f.rs".to_string(),
                crate::git::NumStat {
                    added: 1,
                    removed: 2,
                    binary: false,
                },
            )]
            .into_iter()
            .collect(),
            staged_counts: [(
                "f.rs".to_string(),
                crate::git::NumStat {
                    added: 3,
                    removed: 0,
                    binary: false,
                },
            )]
            .into_iter()
            .collect(),
            // The HEAD comparison git itself reports (the file was staged
            // then edited again, so the halves do not add up to this).
            head_counts: [(
                "f.rs".to_string(),
                crate::git::NumStat {
                    added: 1,
                    removed: 2,
                    binary: false,
                },
            )]
            .into_iter()
            .collect(),
            file_cap_hit: false,
            last_subject: None,
        };
        let entry = StatusEntry {
            kind: EntryKind::Changed,
            path: "f.rs".into(),
            original: None,
            x: 'M',
            y: 'M',
            size: 0,
            mtime_ms: 0,
        };
        assert_eq!(
            (
                file_counts(&data, ReviewScope::Unstaged, &entry, None).added,
                0
            ),
            (1, 0)
        );
        assert_eq!(
            (
                file_counts(&data, ReviewScope::Staged, &entry, None).added,
                0
            ),
            (3, 0)
        );
        // Uncommitted reads its own HEAD comparison — never the halves
        // summed (that would report 4 added here, but the diff the pane
        // shows is the 1/2 of `git diff HEAD`).
        let uncommitted = file_counts(&data, ReviewScope::Uncommitted, &entry, None);
        assert_eq!((uncommitted.added, uncommitted.removed), (1, 2));
    }

    #[test]
    fn only_code_and_markdown_class_files_may_open_in_the_pane() {
        for allowed in [
            "src/app.rs",
            "README.md",
            "notes.MD",
            "docs/guide.markdown",
            "settings.json",
            "session.jsonl",
            "build.gradle",
            "Makefile",
            "Dockerfile",
            "src/main.ts",
            "playbook.yml",
            "query.sql",
        ] {
            assert!(
                chip_extension_allowed(Path::new(allowed)),
                "{allowed} opens in the pane"
            );
        }
        for blocked in [
            "dist/app.dmg",
            "Screen Shot.png",
            "photo.JPG",
            "anim.gif",
            "icon.webp",
            "drawing.svg",
            "archive.zip",
            "bundle.tar.gz",
            "manual.pdf",
            "movie.mp4",
            "tool.exe",
            ".env",
            "scripts/setup",
        ] {
            assert!(
                !chip_extension_allowed(Path::new(blocked)),
                "{blocked} stays with the system opener"
            );
        }
    }

    #[test]
    fn only_markdown_names_get_a_formatted_side() {
        for md in [
            "docs/a.md",
            "README.MD",
            "notes.markdown",
            "x.mkd",
            "doc.mdx",
        ] {
            assert!(is_markdown_path(Path::new(md)), "{md} is Markdown");
        }
        for raw in ["src/app.rs", "notes.txt", "settings.json", "Makefile"] {
            assert!(!is_markdown_path(Path::new(raw)), "{raw} stays raw");
        }
    }

    #[test]
    fn the_browse_tree_groups_every_path_once_dirs_first() {
        let walk = crate::files::BrowseWalk {
            dirs: vec!["src".into(), "src/ui".into(), "docs".into(), "empty".into()],
            files: vec![
                "src/main.rs".into(),
                "src/ui/view.rs".into(),
                "README.md".into(),
                "docs/guide.md".into(),
            ],
            cap_hit: false,
            skipped: 0,
        };
        let tree = build_browse_tree(&walk);
        fn count(nodes: &[BrowseNode]) -> usize {
            nodes.iter().map(|node| 1 + count(&node.children)).sum()
        }
        assert_eq!(
            count(&tree),
            walk.dirs.len() + walk.files.len(),
            "each walked path is exactly one node"
        );
        // Directories first at the root, then the file.
        assert!(tree[0].dir && tree[0].name == "docs");
        assert_eq!(tree.last().unwrap().name, "README.md");
        assert!(!tree.last().unwrap().dir);
        let src = tree.iter().find(|node| node.name == "src").unwrap();
        assert!(src.dir && src.path == "src");
        // src's children: the ui folder (dir, path prefixed), then main.rs.
        assert_eq!(src.children.len(), 2);
        assert!(src.children[0].dir && src.children[0].path == "src/ui");
        assert!(!src.children[1].dir && src.children[1].path == "src/main.rs");
        let empty = tree.iter().find(|node| node.name == "empty").unwrap();
        assert!(
            empty.dir && empty.children.is_empty(),
            "an empty dir still lists"
        );
    }

    #[test]
    fn a_mode_switch_carries_the_same_file_across() {
        let root =
            std::env::temp_dir().join(format!("pie-crust-switch-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("kept.rs"), "x\n").unwrap();
        let previewed = file_switch_target(
            Some(Path::new("/elsewhere/previewed.md")),
            Some("kept.rs"),
            Some(&root),
        );
        let from_diff = file_switch_target(None, Some("kept.rs"), Some(&root));
        let from_deleted = file_switch_target(None, Some("gone.rs"), Some(&root));
        let from_nothing = file_switch_target(None, None, Some(&root));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            previewed.as_deref(),
            Some(Path::new("/elsewhere/previewed.md")),
            "a preview on screen wins, unread"
        );
        assert_eq!(
            from_diff.as_deref(),
            Some(root.join("kept.rs").as_path()),
            "the diffed selection carries into Browse as its preview"
        );
        assert_eq!(
            from_deleted, None,
            "a deleted file's diff has no preview twin"
        );
        assert_eq!(from_nothing, None);
    }

    #[test]
    fn the_review_toggle_switches_modes_and_only_closes_from_review() {
        // The reported bug: browsing a diffed file's preview and pressing
        // the layers glyph closed the pane instead of showing its diff.
        assert_eq!(
            review_toggle(true, PaneMode::Browse),
            ReviewToggle::OpenReview,
            "open in Browse switches to Review, never closes"
        );
        assert_eq!(
            review_toggle(true, PaneMode::Review),
            ReviewToggle::Close,
            "open in Review is the glyph's own off switch"
        );
        assert_eq!(
            review_toggle(false, PaneMode::Review),
            ReviewToggle::OpenReview
        );
        assert_eq!(
            review_toggle(false, PaneMode::Browse),
            ReviewToggle::OpenReview,
            "closed opens Review whatever mode was remembered"
        );
    }

    fn chip_entry(path: &str, original: Option<&str>) -> StatusEntry {
        StatusEntry {
            kind: EntryKind::Changed,
            path: path.into(),
            original: original.map(str::to_string),
            x: '.',
            y: 'M',
            size: 0,
            mtime_ms: 0,
        }
    }

    fn chip_data(root: PathBuf, entries: Vec<StatusEntry>) -> ReviewData {
        ReviewData {
            root: root.clone(),
            project: root,
            branch: BranchInfo::Named("main".into()),
            entries,
            unstaged_counts: Default::default(),
            staged_counts: Default::default(),
            head_counts: Default::default(),
            file_cap_hit: false,
            last_subject: None,
        }
    }

    #[test]
    fn a_chip_classifies_by_the_listing_before_the_filesystem() {
        let root = std::env::temp_dir().join(format!("pie-crust-chip-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("clean.rs"), "fn main() {}\n").unwrap();
        let data = chip_data(
            root.clone(),
            vec![
                chip_entry("mod.rs", None),
                chip_entry("gone.rs", None),
                chip_entry("new.rs", Some("old.rs")),
            ],
        );
        let changed = classify_chip(&root.join("mod.rs"), Some(&data));
        let deleted = classify_chip(&root.join("gone.rs"), Some(&data));
        let renamed = classify_chip(&root.join("old.rs"), Some(&data));
        let clean = classify_chip(&root.join("clean.rs"), Some(&data));
        let missing = classify_chip(&root.join("nope.rs"), Some(&data));
        let outside_path = std::env::temp_dir().join("pie-crust-chip-outside.rs");
        std::fs::write(&outside_path, "x\n").unwrap();
        let outside = classify_chip(&outside_path, Some(&data));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(std::env::temp_dir().join("pie-crust-chip-outside.rs"));
        assert_eq!(changed, ChipTarget::Diff("mod.rs".into()));
        assert_eq!(
            deleted,
            ChipTarget::Diff("gone.rs".into()),
            "a deleted file's chip opens its diff, not its absent file"
        );
        assert_eq!(
            renamed,
            ChipTarget::Diff("new.rs".into()),
            "the old path opens under the new name"
        );
        assert_eq!(clean, ChipTarget::File(root.join("clean.rs")));
        assert_eq!(missing, ChipTarget::Missing);
        assert_eq!(
            outside,
            ChipTarget::File(std::env::temp_dir().join("pie-crust-chip-outside.rs"))
        );
    }

    #[test]
    fn an_untracked_file_reads_new_until_its_patch_is_read() {
        let data = ReviewData {
            root: "/repo".into(),
            project: "/repo".into(),
            branch: BranchInfo::Named("main".into()),
            entries: Vec::new(),
            unstaged_counts: Default::default(),
            staged_counts: Default::default(),
            head_counts: Default::default(),
            file_cap_hit: false,
            last_subject: None,
        };
        let entry = StatusEntry {
            kind: EntryKind::Untracked,
            path: "new.md".into(),
            original: None,
            x: '?',
            y: '?',
            size: 0,
            mtime_ms: 0,
        };
        assert!(file_counts(&data, ReviewScope::Uncommitted, &entry, None).fresh);
        let patch = crate::git::Patch {
            text: String::new(),
            truncated: false,
            binary: false,
            added: 7,
            removed: 0,
        };
        let counts = file_counts(&data, ReviewScope::Uncommitted, &entry, Some(&patch));
        assert!(!counts.fresh);
        assert_eq!(counts.added, 7);
    }

    #[test]
    fn a_chip_in_a_nested_project_matches_the_repo_relative_listing() {
        // Project `/repo/sub` inside repo `/repo`: the chip resolves against
        // the project folder, while the listing's entries are
        // repo-root-relative.
        let data = chip_data(
            PathBuf::from("/repo"),
            vec![chip_entry("sub/src/app.rs", None)],
        );
        assert_eq!(
            classify_chip(Path::new("/repo/sub/src/app.rs"), Some(&data)),
            ChipTarget::Diff("sub/src/app.rs".into())
        );
        assert_eq!(
            classify_chip(Path::new("/repo/other/src/app.rs"), Some(&data)),
            ChipTarget::Missing,
            "another subtree's path is not forced through the listing"
        );
    }

    /// A throwaway directory for the preview-read tests, unique per run.
    struct PreviewFixture(PathBuf);

    impl PreviewFixture {
        fn new(tag: &str) -> PreviewFixture {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "pie-crust-preview-test-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            PreviewFixture(dir)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for PreviewFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_preview_sniffs_nul_bytes_in_the_first_eight_kib_only() {
        let fixture = PreviewFixture::new("binary");
        let with_nul = fixture.write("blob.bin", b"abc\0def");
        let read = read_preview(&with_nul).unwrap();
        assert!(read.binary, "a NUL in the sniff window marks it binary");
        assert!(read.blocks.is_empty());
        assert!(read.diff.is_none(), "no line table is built for a binary");

        // A NUL past the 8 KiB window is text as far as the sniff goes.
        let mut late = vec![b'a'; 9000];
        late.push(0);
        let late_nul = fixture.write("late.txt", &late);
        let read = read_preview(&late_nul).unwrap();
        assert!(!read.binary);
        assert!(read.diff.is_some());
    }

    #[test]
    fn a_preview_stops_at_the_cap_on_a_char_boundary() {
        let fixture = PreviewFixture::new("cap");
        // A two-byte character straddles the cap: the kept bytes end in a
        // lone UTF-8 lead byte, which the lossy conversion turns into a
        // replacement character — the cut must walk back to the boundary
        // rather than panic or keep the replacement.
        let mut bytes = vec![b'a'; PREVIEW_CAP - 1];
        bytes.extend_from_slice("é".as_bytes());
        let path = fixture.write("long.txt", &bytes);
        let read = read_preview(&path).unwrap();
        assert!(read.truncated);
        assert_eq!(read.text.len(), PREVIEW_CAP - 1);
        assert!(read.text.bytes().all(|byte| byte == b'a'));
        assert!(!read.text.contains('\u{FFFD}'));

        // A small multibyte file is untouched.
        let small = fixture.write("small.txt", "héllo\n".as_bytes());
        let read = read_preview(&small).unwrap();
        assert!(!read.truncated);
        assert_eq!(read.text, "héllo\n");
    }

    #[test]
    fn markdown_blocks_only_for_markdown_names() {
        let fixture = PreviewFixture::new("markdown");
        let md = fixture.write("notes.md", b"# Title\n\nbody\n");
        let read = read_preview(&md).unwrap();
        assert!(
            matches!(
                read.blocks.first(),
                Some(gpui_kit::markdown::Block::Heading { level: 1, .. })
            ),
            "a Markdown file's blocks are parsed at load"
        );
        assert!(
            read.diff.is_some(),
            "the raw side's line table is built too"
        );
        assert_eq!(
            read.diff.as_ref().unwrap().hunks[0].lines.len(),
            3,
            "one line per source line"
        );

        let rs = fixture.write("main.rs", b"fn main() {}\n");
        let read = read_preview(&rs).unwrap();
        assert!(read.blocks.is_empty(), "a non-Markdown name has no blocks");
        assert!(read.diff.is_some());

        let empty = fixture.write("empty.md", b"");
        let read = read_preview(&empty).unwrap();
        assert!(read.text.is_empty());
        assert!(!read.truncated && !read.binary);
    }

    #[test]
    fn invalid_utf8_converts_lossily_without_becoming_binary() {
        let fixture = PreviewFixture::new("lossy");
        let path = fixture.write("odd.txt", &[b'a', 0xff, b'b']);
        let read = read_preview(&path).unwrap();
        assert!(!read.binary, "a lone 0xff is not a NUL");
        assert_eq!(read.text, "a\u{FFFD}b");
    }
}
