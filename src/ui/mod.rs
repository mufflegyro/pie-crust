//! The window: Pie's titlebar and icon rail around one rounded content card
//! that holds the sessions sidebar, the conversation, and the composer.

mod composer;
mod extension_prompt;
mod package_popover;
mod palette;
mod review;
mod settings;
mod sidebar;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{
    Bounds, ClickEvent, Context, Div, Entity, Focusable, FontWeight, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathPromptOptions, Render, ScrollHandle,
    SharedString, Subscription, Task, Window, WindowBounds, div, prelude::*, px, rgba,
};

use crate::app::{AppState, ChildId, Picker, RewindAvailability};
use crate::appkit;
use crate::command_code;
use crate::discovery;
use crate::protocol::ExtensionRequestKind;
use crate::rpc::RpcMessage;
use crate::sessions::{self, preview_messages};
use crate::storage::{SendKey, Settings, ThemeMode, WindowFrame};
use crate::transcript::Transcript;
use crate::{
    CloseActiveTab, CopySelection, FocusComposer, Interrupt, NewChat, OpenFolder, OpenPalette,
    Steer, Stop, Submit,
};
use gpui_kit::assets::icon;
use gpui_kit::components::{
    icon_button, icon_glyph, menu_row, picker_row, pulsing_dot, rail_button, shadow,
};
use gpui_kit::text_input::TextInput;
use gpui_kit::theme::{self, Theme};

use gpui_kit::shell::{
    self, CARD_INSET, RAIL_WIDTH, TITLEBAR_BUTTON, TITLEBAR_BUTTONS_LEADING, TITLEBAR_HEIGHT,
};

/// The palette's last filtered item list: when it was built, the query it was
/// built for, and the items themselves.
type PaletteCache = Option<(Instant, String, std::rc::Rc<Vec<crate::palette::Item>>)>;

/// The project row's right-click menu: which folder, at which pointer
/// position, and which entry is selected.
struct ProjectMenu {
    path: PathBuf,
    position: gpui::Point<gpui::Pixels>,
    selected: usize,
}

/// The session row's right-click / hover-⋯ menu: which file (and its
/// group's folder), which runtime serves it, where it opened, and which
/// entry is selected.
struct SessionMenu {
    file: PathBuf,
    cwd: PathBuf,
    backend: sessions::Backend,
    position: gpui::Point<gpui::Pixels>,
    selected: usize,
}

struct SidebarDrag {
    start_x: f32,
    start_width: f32,
}

/// A short-lived pill at the bottom of the sidebar for UI actions (pinning,
/// hiding, exporting) that have no place in a chat's transcript.
pub(super) struct SidebarNotice {
    pub(super) text: String,
    /// A newer notice supersedes this one, and its timer must not clear the
    /// newer message when it fires.
    pub(super) generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DialogKind {
    Rename,
    CompactInstructions,
}

/// The small prompt sheet shared by rename and compact-with-instructions.
pub(super) struct Dialog {
    pub kind: DialogKind,
    pub input: Entity<TextInput>,
}

/// An interactive extension question the window is showing (`ui.select`,
/// `ui.confirm`, `ui.input`). Pi is parked on the request id until exactly
/// one answer goes back, so the view holds at most one of these at a time
/// and answers it on every dismissal path — there is no close without a
/// reply.
pub(super) struct ExtensionPrompt {
    pub id: String,
    pub kind: ExtensionRequestKind,
    /// The kind's input field, for `input` prompts.
    pub input: Option<Entity<TextInput>>,
    /// Highlighted option, for `select` prompts.
    pub selection: usize,
    pub scroll: ScrollHandle,
}

pub struct AppView {
    pub(super) state: AppState,
    pub(super) composer: Entity<composer::Composer>,
    /// The model picker's type filter.
    pub(super) model_filter: Entity<TextInput>,
    /// Last text seen in the model filter, to reset the selected row only on
    /// actual query changes.
    pub(super) picker_query: String,
    /// Row highlighted by the arrow keys in the open picker.
    pub(super) picker_selection: usize,
    pub(super) picker_scroll: ScrollHandle,
    pub(super) scroll: ScrollHandle,
    /// The running stdout pump. Replacing it cancels the old one.
    save_task: Option<Task<()>>,
    drag: Option<SidebarDrag>,
    pub(super) sidebar_visible: bool,
    /// Projects whose session list is open.
    pub(super) expanded_projects: HashSet<PathBuf>,
    /// Whether projects without activity in the last two days are shown.
    pub(super) show_old_projects: bool,
    pub(super) menu_open: bool,
    /// The sidebar header's Grouping submenu: the customize popover is
    /// open, and its `Grouping ›` submenu is showing.
    pub(super) grouping_menu_open: bool,
    pub(super) grouping_submenu_open: bool,
    /// Sidebar sections (folders and recency buckets) expanded past
    /// their five-row preview, keyed by folder path or bucket label.
    pub(super) expanded_sections: HashSet<String>,
    pub(super) show_jump: bool,
    /// The command palette, its filter, and the highlighted row.
    pub(super) palette_open: bool,
    pub(super) palette_filter: Entity<TextInput>,
    pub(super) palette_query: String,
    pub(super) palette_selection: usize,
    pub(super) palette_scroll: ScrollHandle,
    /// The composer's project chip and its switcher popover: whether it is
    /// open, the highlighted row, the filter field, and its scroll.
    pub(super) project_picker_open: bool,
    project_picker_selection: usize,
    project_filter: Entity<TextInput>,
    project_picker_scroll: ScrollHandle,
    /// The session tab strip scrolls horizontally when tabs overflow.
    tabs_scroll: ScrollHandle,
    /// The review pane beside the conversation: its listing, selection,
    /// background tasks and in-memory UI state.
    pub(super) review: review::ReviewPane,
    /// The tree's filter field, an entity so it edits like every other field.
    pub(super) review_filter: Entity<TextInput>,
    _review_filter: Subscription,
    /// The browse tree's filter field (the pane's second mode has its own:
    /// the two trees filter independently and neither query is persisted).
    pub(super) browse_filter: Entity<TextInput>,
    _browse_filter: Subscription,
    /// The busy state of the last frame, so the turn-end transition is
    /// visible to render and can refresh the review pane.
    was_busy: bool,
    _project_filter: Subscription,
    /// The last filtered item list: sessions, pins and relative times move
    /// behind the palette's back, so it is keyed by query and short-lived.
    palette_items_cache: std::cell::RefCell<PaletteCache>,
    pub(super) dialog: Option<Dialog>,
    /// The extension question currently on screen, if any. While one is up,
    /// the composer and every other modal stand down — pi is waiting on
    /// this answer, so it owns the keyboard until it is given.
    pub(super) extension_prompt: Option<ExtensionPrompt>,
    /// A model the user picked that belongs to the other runtime; the chat
    /// is created on confirmation instead of silently dropping context.
    pub(super) pending_backend: Option<crate::protocol::ModelInfo>,
    /// Whether the composer has any non-blank text; updated on edits so the
    /// send button can change without repainting the whole transcript for
    /// every keystroke.
    pub(super) composer_has_text: bool,
    /// Files attached to the prompt being composed: absolute paths pi receives
    /// as `@path` tokens in the message. Per chat — a switch starts a new
    /// prompt, so nothing carries over.
    pub(super) attachments: Vec<std::path::PathBuf>,
    /// The busy state the composer's placeholder was last set for.
    composer_busy: bool,
    /// A finished turn the reader has not seen: a red dot on the titlebar
    /// bell, and — for turns that finished while the app was away — a count
    /// on the dock badge.
    pub(super) unread_turn: bool,
    /// Turns finished while the app was not frontmost, not yet swept.
    dock_count: u32,
    /// True while the watcher below waits for the badge and the dot to clear.
    watching_completions: bool,
    /// The settings screen, and its one-shot version probes: None until the
    /// screen first asks, the inner None meaning "not found".
    pub(super) settings_open: bool,
    /// The project row's right-click menu, while it is open.
    project_menu: Option<ProjectMenu>,
    /// The session row's menu, opened by right-click or the hover ⋯.
    session_menu: Option<SessionMenu>,
    /// The rail package pop-up: whether it is open, which source kind
    /// it treats input as, the field and its mirrored text, and the
    /// install run in flight (its error, if pi refused, stays shown).
    pub(super) package_popover_open: bool,
    pub(super) package_kind: crate::packages::SourceKind,
    pub(super) package_source: Entity<TextInput>,
    pub(super) package_query: String,
    pub(super) package_installing: bool,
    /// pi could not be found when the pop-up opened: the pop-up says so
    /// and Install stays disabled until pi turns up.
    pub(super) package_pi_missing: bool,
    pub(super) package_error: Option<String>,
    _package_source: Subscription,
    /// The sidebar's transient notice pill, if one is showing.
    pub(super) sidebar_notice: Option<SidebarNotice>,
    sidebar_notice_generation: u64,
    /// The running-turn cap's stop chooser: which of the already-running
    /// turns to stop before a fourth may start.
    cap_chooser_open: bool,
    pi_version: Option<Option<String>>,
    cmd_version: Option<Option<String>>,
    nono_version: Option<Option<String>>,
    /// The Extensions settings page's list, from `pi list`: None until
    /// first loaded (the page loads lazily, like the version probes).
    pub(super) extensions: Option<Vec<crate::packages::InstalledPackage>>,
    pub(super) extensions_loading: bool,
    pub(super) extensions_error: Option<String>,
    /// The spec whose `pi remove` is in flight, if any.
    pub(super) removing_spec: Option<String>,
    pub(super) extensions_scroll: ScrollHandle,
    /// The pi override field, an entity so it edits like every other field.
    pub(super) pi_executable: Entity<TextInput>,
    _pi_executable: Subscription,
    /// The nono profile field: blank is no sandbox, a profile name wraps
    /// pi chats (see `storage::normalize_nono_profile` for what counts).
    pub(super) nono_profile: Entity<TextInput>,
    _nono_profile: Subscription,
    /// Expansion, copy feedback and text selection for the transcript.
    pub(super) transcript_state: Entity<gpui_kit::transcript_view::TranscriptState>,
    /// Focus target for a text drag in the transcript, so ⌘C copies the
    /// selection instead of reaching the composer.
    pub(super) transcript_focus: gpui::FocusHandle,
    /// The window this view renders in: focusing the composer from the async
    /// follow loop (a fork's draft lands there with no window in hand).
    window_handle: gpui::AnyWindowHandle,
    stream_task: Option<Task<()>>,
    /// Re-scrolls after the next layout, so a large new row does not leave the
    /// view a card short of the bottom.
    bottom_settle: Option<Task<()>>,
    /// The composer card's last painted bounds, used to anchor the model
    /// picker to it rather than the middle of the window.
    pub(super) composer_card: std::rc::Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    /// The composer chips' last painted bounds: each picker opens above the
    /// chip that triggered it, flush with the composer card's top edge.
    pub(super) project_chip_bounds: std::rc::Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    pub(super) model_chip_bounds: std::rc::Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    pub(super) thinking_chip_bounds: std::rc::Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    /// The sidebar customize button's last painted bounds, so the
    /// Grouping popover can anchor under it (and flip its submenu).
    pub(super) grouping_button: std::rc::Rc<std::cell::Cell<Option<Bounds<gpui::Pixels>>>>,
    _input: Subscription,
    _model_filter: Subscription,
    _palette_filter: Subscription,
    _transcript_state: Subscription,
    _bounds: Option<Subscription>,
    /// Repaints when macOS changes appearance, so `System` mode follows it.
    _appearance: Subscription,
    /// Greys the traffic lights and dims the titlebar while inactive.
    _activation: Subscription,
    _quit: Subscription,
}

/// One grey disc standing in for a hidden traffic-light button while the
/// window is inactive: 14px, at the button's `left`, 11px from the top.
fn traffic_disc(left: f32, theme: &Theme) -> Div {
    div()
        .absolute()
        .left(px(left))
        .top(px(11.))
        .size(px(14.))
        .rounded_full()
        .bg(theme.inactive_button)
}

impl AppView {
    pub fn new(settings: Settings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(composer::Composer::new);
        let model_filter = cx.new(|cx| TextInput::single_line("Filter models…", cx));
        let model_filter_subscription = cx.observe(&model_filter, |view, _, cx| {
            let query = view.model_filter.read(cx).text().to_string();
            if query != view.picker_query {
                view.picker_query = query;
                view.picker_selection = 0;
                view.picker_scroll.scroll_to_item(0);
            }
            cx.notify();
        });
        // The project chip's switcher has its own filter; typing in it
        // restarts the selection at the top row.
        let project_filter = cx.new(|cx| TextInput::single_line("Search projects", cx));
        let project_filter_subscription = cx.observe(&project_filter, |view, _, cx| {
            view.project_picker_selection = 0;
            cx.notify();
        });
        // The settings screen's pi override: edited like any other field,
        // applied through discovery on every change.
        let pi_executable = cx.new(|cx| {
            let mut input = TextInput::single_line("Path to pi (optional)", cx);
            input.set_text(settings.pi_executable.clone().unwrap_or_default(), cx);
            input
        });
        let pi_executable_subscription = cx.observe(&pi_executable, |view, _, cx| {
            let text = view.pi_executable.read(cx).text().to_string();
            let trimmed = text.trim().to_string();
            let value = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
            if view.state.settings.pi_executable != value {
                discovery::set_pi_override(value.as_deref().map(PathBuf::from));
                view.state.settings.pi_executable = value;
                view.state.save_settings();
            }
        });
        // The nono profile field rides the same live-override path: every
        // edit is normalized to one argv token, applied to discovery, and
        // saved — the next chat spawn picks it up without a relaunch.
        let nono_profile = cx.new(|cx| {
            let mut input = TextInput::single_line("nolabs-ai/pi (blank = off)", cx);
            input.set_text(settings.nono_profile.clone().unwrap_or_default(), cx);
            input
        });
        let nono_profile_subscription = cx.observe(&nono_profile, |view, _, cx| {
            let text = view.nono_profile.read(cx).text().to_string();
            let value = crate::storage::normalize_nono_profile(&text);
            if view.state.settings.nono_profile != value {
                discovery::set_nono_profile(value.clone());
                if value.is_some() {
                    discovery::prewarm_nono();
                }
                view.state.settings.nono_profile = value;
                view.state.save_settings();
            }
        });
        let transcript_state = cx.new(|_| {
            let mut state = gpui_kit::transcript_view::TranscriptState::default();
            // A clicked URL opens with the system (the browser). A clicked
            // local file never reaches this closure: gpui-kit records it on
            // the state and the subscription below opens it in the review
            // pane. Done here because gpui-kit stays AppKit-free — same
            // split as the dock badge.
            state.on_open_link(|target| {
                appkit::open_with_system(target);
            });
            state
        });
        let transcript_focus = cx.focus_handle();
        let transcript_state_subscription = cx.observe(&transcript_state, |view, _state, cx| {
            // A clicked file chip recorded its target on the transcript
            // state: the review pane opens it (diff or plain preview)
            // instead of the system default app. URLs never land here —
            // the opener above handled them at click time.
            if let Some(target) = view.transcript_state.read(cx).take_pending_open_file() {
                view.open_chip_target(&target, cx);
            }
            // The hover pencil or the right-click menu recorded a user prompt
            // row: the host starts the rewind (or says why it cannot).
            if let Some(row) = view.transcript_state.read(cx).take_pending_edit_prompt() {
                view.edit_prompt_row(row, cx);
            }
            cx.notify();
        });
        // The rail package pop-up's source field: typing mirrors into
        // `package_query`, which the spec preview reads each frame.
        let package_source = cx.new(|cx| TextInput::single_line("pi-foo or owner/repo…", cx));
        let package_source_subscription = cx.observe(&package_source, |view, _, cx| {
            let query = view.package_source.read(cx).text().to_string();
            if query != view.package_query {
                view.package_query = query;
                view.package_error = None;
                cx.notify();
            }
        });
        let palette_filter =
            cx.new(|cx| TextInput::single_line("Search commands and chats...", cx));
        let palette_subscription = cx.observe(&palette_filter, |view, _, cx| {
            let query = view.palette_filter.read(cx).text().to_string();
            if query != view.palette_query {
                view.palette_query = query;
                view.palette_selection = 0;
                view.palette_scroll.scroll_to_item(0);
            }
            cx.notify();
        });
        // The review tree's filter: typing restarts nothing but the rows.
        let review_filter = cx.new(|cx| TextInput::single_line("Filter files…", cx));
        let review_filter_subscription = cx.observe(&review_filter, |view, _, cx| {
            let query = view.review_filter.read(cx).text().to_string();
            if query != view.review.filter_query {
                view.review.filter_query = query;
                cx.notify();
            }
        });
        // The browse tree's filter, its own field and query.
        let browse_filter = cx.new(|cx| TextInput::single_line("Filter files…", cx));
        let browse_filter_subscription = cx.observe(&browse_filter, |view, _, cx| {
            let query = view.browse_filter.read(cx).text().to_string();
            if query != view.review.browse_filter_query {
                view.review.browse_filter_query = query;
                cx.notify();
            }
        });
        let input = composer.read(cx).input().clone();
        let input_subscription = cx.observe(&input, |view, _input, cx| {
            let text = view.composer.read(cx).text(cx);
            view.state.set_draft(&text);
            view.schedule_save(cx);
            // The `/` command menu follows the typed token.
            view.sync_slash_picker(cx);
            // Repaint only when the send button's enabled state can change,
            // not for every character typed in a long transcript.
            let has_text = !text.trim().is_empty();
            if has_text != view.composer_has_text {
                view.composer_has_text = has_text;
                cx.notify();
            }
        });

        let quit_subscription = cx.on_app_quit(move |view, _cx| {
            view.state.save_settings();
            // Every child — visible or hidden — goes through its own quit
            // lifecycle; pipes closing with the app is the fallback, not the
            // plan.
            view.state.shutdown_all_children();
            async {}
        });

        // Window activation drives the inactive chrome: the traffic lights
        // hide and grey discs take their place (see
        // `appkit::set_traffic_lights_visible`), and the titlebar buttons
        // dim to match, as in a native inactive window.
        let activation_subscription = cx.observe_window_activation(window, |_view, window, cx| {
            appkit::set_traffic_lights_visible(window.is_window_active());
            cx.notify();
        });

        // `System` theme mode follows macOS appearance changes live: the
        // callback repaints, and the next render re-resolves the palette.
        let appearance_subscription = window.observe_window_appearance({
            let view = cx.weak_entity();
            move |_window, cx| {
                let _ = view.update(cx, |_, cx| cx.notify());
            }
        });

        let mut state = AppState::new(settings, discovery::sessions_directory());
        state.load_cached_models();
        let mut view = Self {
            state,
            composer,
            model_filter,
            picker_query: String::new(),
            picker_selection: 0,
            picker_scroll: ScrollHandle::new(),
            scroll: ScrollHandle::new(),
            save_task: None,
            drag: None,
            sidebar_visible: true,
            expanded_projects: HashSet::new(),
            show_old_projects: false,
            menu_open: false,
            grouping_menu_open: false,
            grouping_submenu_open: false,
            expanded_sections: HashSet::new(),
            show_jump: false,
            palette_open: false,
            palette_filter,
            palette_query: String::new(),
            palette_selection: 0,
            palette_scroll: ScrollHandle::new(),
            project_picker_open: false,
            project_picker_selection: 0,
            project_filter,
            project_picker_scroll: ScrollHandle::new(),
            tabs_scroll: ScrollHandle::new(),
            review: review::ReviewPane::new(),
            review_filter,
            _review_filter: review_filter_subscription,
            browse_filter,
            _browse_filter: browse_filter_subscription,
            was_busy: false,
            _project_filter: project_filter_subscription,
            palette_items_cache: std::cell::RefCell::new(None),
            dialog: None,
            extension_prompt: None,
            pending_backend: None,
            composer_has_text: false,
            attachments: Vec::new(),
            composer_busy: false,
            unread_turn: false,
            dock_count: 0,
            watching_completions: false,
            settings_open: false,
            package_popover_open: false,
            package_kind: crate::packages::SourceKind::Npm,
            package_source,
            package_query: String::new(),
            package_installing: false,
            package_pi_missing: false,
            package_error: None,
            _package_source: package_source_subscription,
            project_menu: None,
            session_menu: None,
            sidebar_notice: None,
            sidebar_notice_generation: 0,
            cap_chooser_open: false,
            pi_version: None,
            cmd_version: None,
            nono_version: None,
            extensions: None,
            extensions_loading: false,
            extensions_error: None,
            removing_spec: None,
            extensions_scroll: ScrollHandle::new(),
            pi_executable,
            _pi_executable: pi_executable_subscription,
            nono_profile,
            _nono_profile: nono_profile_subscription,
            transcript_state,
            transcript_focus,
            window_handle: window.window_handle(),
            stream_task: None,
            bottom_settle: None,
            composer_card: std::rc::Rc::new(std::cell::Cell::new(None)),
            project_chip_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            model_chip_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            thinking_chip_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            grouping_button: std::rc::Rc::new(std::cell::Cell::new(None)),
            _input: input_subscription,
            _model_filter: model_filter_subscription,
            _palette_filter: palette_subscription,
            _transcript_state: transcript_state_subscription,
            _bounds: None,
            _appearance: appearance_subscription,
            _activation: activation_subscription,
            _quit: quit_subscription,
        };

        view.remember_bounds(window);
        view._bounds = Some(cx.observe_window_bounds(window, |view, window, cx| {
            view.remember_bounds(window);
            view.schedule_save(cx);
            if view.transcript_state.read(cx).following() {
                view.settle_bottom(cx);
            }
        }));
        view.refresh_sessions(cx);
        view
    }

    fn remember_bounds(&mut self, window: &Window) {
        if let WindowBounds::Windowed(bounds) = window.window_bounds() {
            self.state.settings.window = Some(WindowFrame {
                x: bounds.origin.x.into(),
                y: bounds.origin.y.into(),
                width: bounds.size.width.into(),
                height: bounds.size.height.into(),
            });
        }
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(Duration::from_millis(400));
        self.save_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |view, _cx| view.state.save_settings());
        }));
    }

    /// Scans pi's session directory off the UI thread and replaces the sidebar.
    fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        let index = self.state.index();
        let scanned = index.clone();
        cx.spawn(async move |this, cx| {
            let groups = cx
                .background_executor()
                .spawn(async move { scanned.scan() })
                .await;
            let _ = this.update(cx, |view, cx| {
                // The adapter toggle swaps the index while a scan of the old
                // one can still be in flight; its groups would resurrect
                // chats the new index does not have. Drop them and rescan.
                if !std::sync::Arc::ptr_eq(&index, &view.state.index()) {
                    view.refresh_sessions(cx);
                    return;
                }
                // Apply the sidebar's hidden-project and hidden-session
                // rules where the groups land; the rules live in sessions.rs
                // so they stay testable without a window.
                let hidden_projects = view.state.settings.hidden_projects.clone();
                let hidden_sessions = view.state.settings.hidden_sessions.clone();
                view.state.groups =
                    sessions::without_hidden(groups, &hidden_projects, &hidden_sessions);
                view.state.sessions_loaded = true;
                view.state.ensure_current_project_group();
                // pi creates a new chat's file when it accepts the first
                // prompt — after the scan this refresh was armed for. Keep
                // the scan armed until that row lands; the turn's own events
                // re-trigger it, and `busy` bounds it.
                view.state.adopt_live_command_code_file();
                view.state.keep_live_session_row_armed();
                cx.notify();
            });
        })
        .detach();
    }

    /// Hides or shows a project and rebuilds the sidebar — the one path the
    /// palette's Show project and the row's context menu share.
    fn apply_project_hidden(&mut self, project: &Path, hidden: bool, cx: &mut Context<Self>) {
        self.state.set_project_hidden(project, hidden);
        self.state.save_settings();
        self.refresh_sessions(cx);
        cx.notify();
    }

    /// Chat spawning and switching never touch folder expansion — a
    /// project stays collapsed until its row is clicked, no matter what
    /// opens in it (user decisions 2026-12-05, 2026-12-08: `⌘N`/`+` no
    /// longer pop the folder open either).
    fn follow(&mut self, mut receiver: mpsc::Receiver<RpcMessage>, cx: &mut Context<Self>) {
        // Relative file chips (`dist/app.dmg`) resolve against this chat's
        // project folder, not the bundle's cwd.
        let link_base = self.state.current_project.clone();
        self.transcript_state.update(cx, |state, _| {
            state.clear();
            state.set_link_base(link_base);
        });
        // Every spawn opens (or reactivates) a tab for its chat.
        self.state.touch_tab(self.state.session_file.clone());
        if let Some(index) = self.state.active_tab_index() {
            self.tabs_scroll.scroll_to_item(index);
        }
        let id = self.state.child_id;
        // The generation this child had at spawn: it moves with the chat
        // between visible and hidden, and a stop or a reap changes it.
        let generation = self.state.generation_of(id);
        let task = cx.spawn(async move |this, cx| {
            while let Some(first) = receiver.next().await {
                // The child this loop belongs to decides whether its records
                // still land somewhere: visible, a hidden slot, or nowhere.
                let current = this
                    .update(cx, |view, _| view.state.generation_of(id) == generation)
                    .unwrap_or(false);
                if !current {
                    return;
                }
                let mut batch = vec![first];
                while batch.len() < 64 {
                    match receiver.try_recv() {
                        Ok(message) => batch.push(message),
                        Err(_) => break,
                    }
                }
                let updated = this.update(cx, |view, cx| {
                    if view.state.generation_of(id) != generation {
                        return;
                    }
                    let following = view.transcript_state.read(cx).following();
                    let revision = view.state.transcript_revision();
                    let running_before = view.state.running_snapshot();
                    let mut visible = false;
                    for message in batch {
                        visible |= view.state.route(id, message);
                    }
                    // A hidden turn starting or settling changes no
                    // visible row, so nothing else in this pass repaints
                    // — but the sidebar and tab dots must follow it.
                    let running_changed = view.state.running_snapshot() != running_before;
                    // Only output that reached the rows may move the scroll. An
                    // extension reporting its status is a record, but it is not
                    // content: pinning on those held the transcript at the bottom
                    // while the quota extension started up, so the reader could not
                    // scroll away until it finished.
                    let grew = view.state.transcript_revision() != revision;
                    // A session being actively viewed — the open chat
                    // with the window frontmost — keeps its read
                    // watermark current on every event, so a completion
                    // there never dots its row (pi-gui's
                    // `markSessionViewedIfActivelyViewed`).
                    if id == view.state.child_id
                        && cx.active_window().is_some()
                        && let Some(file) = view.state.session_file.clone()
                    {
                        view.state.mark_viewed(&file);
                    }
                    if view.state.take_completion_delta() {
                        view.note_completion(id != view.state.child_id, cx);
                    }
                    if view.state.has_stream_buffer() {
                        view.schedule_stream_flush(cx);
                    }
                    if view.state.take_sessions_dirty() {
                        view.refresh_sessions(cx);
                    }
                    // A successful fork installed its returned prompt as the
                    // new session's draft: reset the transcript's per-chat
                    // view state (expansion, selection, height cache), reload
                    // the composer, and focus it for editing.
                    if view.state.take_draft_reloaded() {
                        let link_base = view.state.current_project.clone();
                        view.transcript_state.update(cx, |state, cx| {
                            state.clear();
                            state.set_link_base(link_base);
                            state.set_following(true, cx);
                        });
                        view.load_draft(cx);
                        view.scroll.scroll_to_bottom();
                        view.show_jump = false;
                        view.focus_composer_soon(cx);
                    }
                    if let Some(models) = view.state.take_models_cache_dirty() {
                        cx.background_executor()
                            .spawn(async move {
                                crate::storage::save_models(&models);
                            })
                            .detach();
                    }
                    if grew {
                        // Pinning follows the reader's intent, not the load
                        // state: forcing the bottom while history loads
                        // fought a swipe taken during the load (and while
                        // extensions were still starting) and made the
                        // transcript feel unresponsive. Entering a chat
                        // already pins via `following`; a gesture away from
                        // the bottom during the load must stick.
                        if following {
                            view.transcript_state
                                .update(cx, |state, cx| state.set_following(true, cx));
                            view.scroll.scroll_to_bottom();
                            view.settle_bottom(cx);
                            view.show_jump = false;
                        } else {
                            view.show_jump = true;
                        }
                    }
                    view.sync_busy_hint(cx);
                    if visible || running_changed {
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
        });
        // Detached: dropping a gpui Task cancels it, and a hidden turn's
        // loop must outlive every switch away from its chat. Each loop ends
        // on its own — its child's generation changes, or its channel closes.
        task.detach();
    }

    fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.composer.read(cx).focus_handle(cx);
        window.focus(&handle);
    }

    /// Focuses the composer from a context without the window (the async
    /// follow loop, after a fork installed its returned prompt as the draft):
    /// deferred through the window handle so it runs between frames.
    fn focus_composer_soon(&mut self, cx: &mut Context<Self>) {
        let view = cx.weak_entity();
        let handle = self.window_handle;
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                let _ = view.update(cx, |view, cx| view.focus_composer(window, cx));
            });
        });
    }

    /// The host's answer to the transcript's Edit action (hover pencil or
    /// context menu): starts the rewind or reports why it cannot.
    fn edit_prompt_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if let Err(message) = self.state.begin_rewind(row) {
            self.state.report(message);
        }
        cx.notify();
    }

    /// The older-history gate at the transcript's top (option C, in
    /// PiChamber's fold shape): shown while the hydrated window is
    /// capped. **Load older history** reveals one more batch from the
    /// session file; **Load all history** the whole file. The scroll
    /// anchor in the view holds the reader's place when the reveal
    /// prepends above them.
    fn older_history_gate(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.state.can_reveal_older() {
            return None;
        }
        let shown = self.state.transcript.history_shown();
        let total = self.state.transcript.history_total();
        let remaining = total.map(|t| t.saturating_sub(shown));
        let older_label = "Load older history".to_string();
        let more_than_batch = remaining.is_some_and(|n| n > crate::transcript::HISTORY_MESSAGES);
        Some(
            div()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .py(px(10.))
                .child(
                    div()
                        .id("load-older-history")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(12.))
                        .py(px(5.))
                        .rounded_full()
                        .bg(theme.surface)
                        .border_1()
                        .border_color(theme.border)
                        .shadow(shadow(theme))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.surface_hover))
                        .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                            view.load_older_history(false, cx);
                        }))
                        .child(icon("clock-01", 13., theme.text_muted))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.text)
                                .child(older_label),
                        ),
                )
                .when(more_than_batch, |row| {
                    row.child(
                        div()
                            .id("load-all-history")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded_full()
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.row_highlight))
                            .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                                view.load_older_history(true, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme.text_muted)
                                    .child("Load all history"),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    /// Reveals one more batch (or all) of older history for the open
    /// chat, read from its session file off the UI thread. The read is
    /// guarded by the file identity it started for: a switch mid-read
    /// drops the result instead of painting another chat's past here.
    fn load_older_history(&mut self, all: bool, cx: &mut Context<Self>) {
        if !self.state.can_reveal_older() {
            return;
        }
        let Some(file) = self.state.session_file.clone() else {
            return;
        };
        let window = self.state.reveal_window(all);
        let path = file.clone();
        cx.spawn(async move |this, cx| {
            let messages = cx
                .background_executor()
                .spawn(async move {
                    if command_code::is_session_path(&path) {
                        command_code::read_session(&path)
                            .map(|session| session.messages)
                            .unwrap_or_default()
                    } else {
                        sessions::messages_before(&path, window)
                    }
                })
                .await;
            if messages.is_empty() {
                return;
            }
            let _ = this.update(cx, |view, cx| {
                if view.state.session_file.as_ref() == Some(&file) && view.state.can_reveal_older()
                {
                    view.state.reveal_older(messages);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Shows the session's own file while pi starts; get_messages replaces it
    /// with the authoritative history a moment later.
    fn preview_session(&mut self, file: PathBuf, cx: &mut Context<Self>) {
        let path = file.clone();
        if command_code::is_session_path(&path) {
            cx.spawn(async move |this, cx| {
                let session = cx
                    .background_executor()
                    .spawn(async move { command_code::read_session(&path) })
                    .await;
                let Some(session) = session else {
                    let _ = this.update(cx, |view, cx| {
                        if view.state.loading_history
                            && view.state.session_file.as_ref() == Some(&file)
                        {
                            view.state.loading_history = false;
                            view.state.report("Could not read this Command Code chat.");
                            cx.notify();
                        }
                    });
                    return;
                };
                let _ = this.update(cx, |view, cx| {
                    if view.state.loading_history && view.state.session_file.as_ref() == Some(&file)
                    {
                        let labels = view.state.settings.attachment_labels_for(&file);
                        view.state.transcript =
                            Transcript::hydrate_with_image_labels(&session.messages, &labels);
                        view.state.loading_history = false;
                        if let Some(title) = session.title.clone() {
                            view.state.session_name = Some(title);
                        }
                        if let Some(model) = session.model.as_deref() {
                            view.state.adopt_model(command_code::model_for(
                                command_code::cli_model(model),
                            ));
                            view.state.refresh_command_code_thinking_levels();
                        }
                        if let Some(effort) = session.effort.clone()
                            && view.state.thinking_levels.contains(&effort)
                        {
                            view.state.current_thinking = Some(effort);
                        }
                        view.scroll.scroll_to_bottom();
                        view.show_jump = false;
                        cx.notify();
                    }
                });
            })
            .detach();
            return;
        }
        cx.spawn(async move |this, cx| {
            let (messages, total) = cx
                .background_executor()
                .spawn(async move {
                    let messages = preview_messages(&path, sessions::PREVIEW_MESSAGES);
                    // A capped preview knows only that more exists; the
                    // gate needs the file's true count (option C).
                    let total = (messages.len() >= sessions::PREVIEW_MESSAGES)
                        .then(|| sessions::message_count(&path));
                    (messages, total)
                })
                .await;
            if messages.is_empty() {
                return;
            }
            let _ = this.update(cx, |view, cx| {
                if view.state.loading_history && view.state.session_file.as_ref() == Some(&file) {
                    let labels = view.state.settings.attachment_labels_for(&file);
                    view.state.transcript =
                        Transcript::hydrate_with_image_labels(&messages, &labels);
                    if let Some(total) = total {
                        view.state.transcript.note_history_total(total);
                    }
                    // Remember this paint so the get_messages answer
                    // can be recognised as already-on-screen (A).
                    view.state.note_preview(&messages);
                    // The preview is a full window either way (complete
                    // history, or the newest 250 with the true total
                    // noted for the reveal gate): loading ends here, so
                    // a get_messages answer that arrives late, stale,
                    // or never cannot leave the row's pulsing dot (and
                    // a held prompt) stuck forever — and the reveal
                    // gate, which requires loading finished, can show.
                    // The authoritative answer still replaces the
                    // transcript when it disagrees (see preview_matches).
                    view.state.finish_loading();
                    if let Some(text) = view.state.pending_prompt().map(str::to_string) {
                        view.state.transcript.push_user(text);
                    }
                    view.scroll.scroll_to_bottom();
                    view.show_jump = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Flushes buffered assistant text about 22 times a second, so the
    /// transcript reads as word-sized updates rather than one character per
    /// frame.
    fn schedule_stream_flush(&mut self, cx: &mut Context<Self>) {
        if self.stream_task.is_some() {
            return;
        }
        let timer = cx.background_executor().timer(Duration::from_millis(45));
        self.stream_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |view, cx| {
                view.stream_task = None;
                if view.state.flush_stream() {
                    if view.transcript_state.read(cx).following() {
                        view.transcript_state
                            .update(cx, |state, cx| state.set_following(true, cx));
                        view.scroll.scroll_to_bottom();
                        view.settle_bottom(cx);
                        view.show_jump = false;
                    } else {
                        view.show_jump = true;
                    }
                    cx.notify();
                }
            });
        }));
    }

    /// Keeps the composer's placeholder in step with the running turn: while
    /// pi works, Return queues a follow-up and ⌘Return steers.
    fn sync_busy_hint(&mut self, cx: &mut Context<Self>) {
        if self.composer_busy == self.state.busy {
            return;
        }
        self.composer_busy = self.state.busy;
        let text = if self.state.busy {
            "Queue a follow-up, or ⌘↵ to steer pi..."
        } else {
            "Do anything"
        };
        self.composer
            .update(cx, |composer, cx| composer.set_placeholder(text, cx));
    }

    fn is_at_bottom(&self) -> bool {
        at_bottom(self.scroll.offset().y, self.scroll.max_offset().height)
    }

    fn jump_to_latest(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.transcript_state
            .update(cx, |state, cx| state.set_following(true, cx));
        self.scroll.scroll_to_bottom();
        self.settle_bottom(cx);
        self.show_jump = false;
        cx.notify();
    }

    /// A turn finished. When the reply is already in view with the app in
    /// front it is read on arrival; otherwise the bell dot goes up, and a
    /// turn that finished while the app was away also counts on the dock
    /// badge (PiCode's nudge, not inbox).
    fn note_completion(&mut self, from_hidden: bool, cx: &mut Context<Self>) {
        let frontmost = cx.active_window().is_some();
        // A hidden turn's reply is never where the reader is, however the
        // window looks; a visible one is a nudge only when it was missed.
        if !from_hidden && frontmost && self.is_at_bottom() {
            return;
        }
        self.unread_turn = true;
        if from_hidden || !frontmost {
            self.dock_count += 1;
            crate::dock::set_badge(self.dock_count);
        }
        self.start_completion_watcher(cx);
        cx.notify();
    }

    /// The app coming back and the reply scrolling into view are events no
    /// callback delivers, so while the badge or the dot is pending they are
    /// swept on a short timer. Stops itself once both are clear.
    fn start_completion_watcher(&mut self, cx: &mut Context<Self>) {
        if self.watching_completions {
            return;
        }
        self.watching_completions = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(400))
                    .await;
                let frontmost = cx
                    .update(|cx| cx.active_window().is_some())
                    .unwrap_or(false);
                let clear = this
                    .update(cx, |view, cx| view.sweep_completion(frontmost, cx))
                    .unwrap_or(true);
                if clear {
                    break;
                }
            }
            let _ = this.update(cx, |view, _| view.watching_completions = false);
        })
        .detach();
    }

    /// Clears what the frontmost app and the visible reply have already
    /// earned. Returns true when nothing is pending and the watcher can go.
    fn sweep_completion(&mut self, frontmost: bool, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        if frontmost {
            if self.dock_count > 0 {
                self.dock_count = 0;
                crate::dock::set_badge(0);
                changed = true;
            }
            if self.unread_turn && self.is_at_bottom() {
                self.unread_turn = false;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
        self.dock_count == 0 && !self.unread_turn
    }

    /// The bell's dot means "newest reply, not yet read": clicking it jumps
    /// there, which is what clears it.
    fn bell_clicked(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.unread_turn {
            self.unread_turn = false;
            cx.notify();
        }
        self.jump_to_latest(event, window, cx);
    }

    /// The scroll handle knows the content height only after the frame that
    /// laid it out, so a large new row needs one more pass to reach the end.
    fn settle_bottom(&mut self, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(Duration::from_millis(20));
        self.bottom_settle = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |view, cx| {
                if view.transcript_state.read(cx).following() {
                    view.scroll.scroll_to_bottom();
                    view.show_jump = false;
                    cx.notify();
                }
            });
        }));
    }

    /// Puts the live session's draft into the composer.
    fn load_draft(&mut self, cx: &mut Context<Self>) {
        let text = self.state.draft_text().to_string();
        self.composer
            .update(cx, |composer, cx| composer.set_text(&text, cx));
    }

    /// The running-turn cap: three turns are already going — pick one to
    /// stop before the fourth starts. The composer still holds the prompt,
    /// so the send that hit the cap runs again once a slot is free.
    fn cap_overlay(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let running = self.state.hidden_turns();
        let mut panel = shell::modal(theme, 440., "cap-panel")
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child("Three turns are already running"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(theme.text_muted)
                    .child(
                        "Pick one to stop. What it has already written stays in its session file.",
                    ),
            );

        for (index, (id, label, detail)) in running.into_iter().enumerate() {
            panel = panel.child(
                picker_row(
                    format!("cap-turn-{index}"),
                    label,
                    detail,
                    false,
                    false,
                    theme,
                )
                .on_click(cx.listener(
                    move |view: &mut Self, _: &ClickEvent, window, cx| {
                        view.cap_choose_stop(id, window, cx);
                    },
                )),
            );
        }

        panel = panel.child(
            div().flex().justify_end().pt(px(6.)).child(
                div()
                    .id("cap-cancel")
                    .px(px(12.))
                    .py(px(5.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(theme.border)
                    .text_size(px(12.))
                    .text_color(theme.text_muted)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.surface_hover).text_color(theme.text))
                    .on_click(cx.listener(|view: &mut Self, _: &ClickEvent, _window, cx| {
                        view.cap_cancel(cx);
                    }))
                    .child("Cancel"),
            ),
        );

        shell::backdrop("cap-backdrop")
            .bg(shell::backdrop_tint())
            .on_click(cx.listener(|view: &mut Self, _: &ClickEvent, _window, cx| {
                view.cap_cancel(cx);
            }))
            .child(panel)
    }

    /// The chooser's answer: stop that running turn, then run the send that
    /// hit the cap — the composer never gave up the text.
    fn cap_choose_stop(&mut self, id: ChildId, window: &mut Window, cx: &mut Context<Self>) {
        self.cap_chooser_open = false;
        if self.state.stop_hidden_turn(id) {
            self.submit_content(window, cx);
        }
        cx.notify();
    }

    /// Esc and the backdrop: keep every running turn, keep the prompt.
    fn cap_cancel(&mut self, cx: &mut Context<Self>) {
        self.cap_chooser_open = false;
        cx.notify();
    }

    fn modal_open(&self) -> bool {
        self.state.picker != Picker::None
            || self.cap_chooser_open
            || self.menu_open
            || self.palette_open
            || self.dialog.is_some()
            || self.extension_prompt.is_some()
            || self.pending_backend.is_some()
            || self.settings_open
            || self.project_menu.is_some()
            || self.session_menu.is_some()
            || self.grouping_menu_open
            || self.package_popover_open
            || self.project_picker_open
            || self.review.scope_menu_open
            || self.review.options_menu_open
    }

    fn open_folder(&mut self, _: &OpenFolder, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_open() {
            return;
        }
        self.pick_folder(window, false, cx);
    }

    fn new_chat(&mut self, _: &NewChat, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_open() {
            return;
        }
        self.begin_new_chat(window, cx);
    }

    fn focus_composer_action(
        &mut self,
        _: &FocusComposer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal_open() {
            return;
        }
        self.focus_composer(window, cx);
    }

    fn stop(&mut self, _: &Stop, _window: &mut Window, cx: &mut Context<Self>) {
        self.stop_now(cx);
    }

    fn stop_now(&mut self, cx: &mut Context<Self>) {
        if self.modal_open() || !self.state.busy {
            return;
        }
        if let Err(error) = self.state.abort() {
            self.state.report(error);
        }
        cx.notify();
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        // The Send key says which chord sends. In Command-Return mode plain
        // Return adds a line instead — unless something above the composer
        // would consume Return first (palette, dialog, menu, picker, a held
        // prompt); those branches belong to submit_content and run exactly
        // as they do in Return mode.
        if self.state.settings.send_key == SendKey::CommandReturn
            && !self.state.has_pending_prompt()
            && !self.modal_open()
        {
            self.composer
                .update(cx, |composer, cx| composer.insert_newline(cx));
            return;
        }
        self.submit_content(window, cx);
    }

    /// ⌘C with no text field focused copies the transcript's selection.
    fn copy_selection_action(
        &mut self,
        _: &CopySelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.text_field_focused(window, cx) {
            return;
        }
        // Through the state, not a bare clipboard write: the copy flashes
        // the transcript's "Copied" pill (and closes the right-click
        // menu if it is open), so ⌘C answers as visibly as the menu does.
        self.transcript_state
            .update(cx, |state, cx| state.copy_selection(cx));
    }

    /// The transcript's right-click menu over its dismissing backdrop,
    /// anchored at the pointer. Copy stays disabled until a selection
    /// paints — the word under a right-click counts, since opening the
    /// menu is what selected it. A right-click on a stored user prompt
    /// puts **Edit prompt** above the copy entries — enabled when pi can
    /// rewind, muted with its reason when it cannot, and absent for rows
    /// that are not stored prompts (the optimistic row of a just-sent
    /// prompt included).
    fn transcript_context_menu_overlay(
        &self,
        menu: &gpui_kit::transcript_view::TranscriptContextMenu,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let mut items = Vec::new();
        if let Some(row) = menu.row {
            match self.state.rewind_availability(row) {
                RewindAvailability::Unavailable => {}
                RewindAvailability::Ready => {
                    items.push(shell::MenuItem::new("edit-prompt", "Edit prompt").icon("edit-02"))
                }
                RewindAvailability::Disabled(hint) => items.push(
                    shell::MenuItem::new("edit-prompt", "Edit prompt")
                        .icon("edit-02")
                        .disabled()
                        .hint(hint),
                ),
            }
        }
        let edit_present = !items.is_empty();
        let state = self.transcript_state.read(cx);
        let copy = shell::MenuItem::new("copy", "Copy")
            .icon("copy-01")
            .hint("⌘C");
        let copy = if state.selected_text().is_some() {
            copy
        } else {
            copy.disabled().hint("No selection")
        };
        let copy = if edit_present { copy.separated() } else { copy };
        let select_all = shell::MenuItem::new("select-all", "Select All");
        let select_all = if state.can_select_all() {
            select_all
        } else {
            select_all.disabled()
        };
        items.push(copy);
        items.push(select_all);
        shell::context_menu(
            theme,
            menu.position,
            &items,
            0,
            cx,
            |view: &mut AppView, id: &str, _window, cx| {
                view.transcript_state
                    .update(cx, |state, cx| state.finish_context_menu(id, cx));
            },
            |view: &mut AppView, _: &ClickEvent, _window, cx| {
                view.transcript_state
                    .update(cx, |state, cx| state.close_context_menu(cx));
            },
        )
    }

    fn text_field_focused(&self, window: &Window, cx: &gpui::App) -> bool {
        let Some(focused) = window.focused(cx) else {
            return false;
        };
        let handles = [
            self.composer.read(cx).focus_handle(cx),
            self.palette_filter.read(cx).focus_handle(cx),
            self.model_filter.read(cx).focus_handle(cx),
            self.package_source.read(cx).focus_handle(cx),
        ];
        handles.iter().any(|handle| handle == &focused)
            || self
                .dialog
                .as_ref()
                .is_some_and(|dialog| dialog.input.read(cx).focus_handle(cx) == focused)
    }

    fn open_palette_action(
        &mut self,
        _: &OpenPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette_open {
            self.close_palette(window, cx);
            return;
        }
        if self.dialog.is_some() {
            return;
        }
        self.open_palette(window, cx);
    }

    /// ⌘Return steers the running turn: pi interrupts the current response
    /// and takes this message instead. When the Send key is Command-Return
    /// this chord sends instead — the same path Return takes in the other
    /// mode (queue a follow-up while pi works, send when idle).
    fn steer_action(&mut self, _: &Steer, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_some() || self.palette_open || self.menu_open {
            return;
        }
        if self.state.settings.send_key == SendKey::CommandReturn {
            self.submit_content(window, cx);
            return;
        }
        if !self.state.busy {
            self.submit_content(window, cx);
            return;
        }
        self.steer_now(cx);
    }

    /// ⌥⌘Enter: the interrupt half of the pair, reachable in both Send key
    /// modes — in Command-Return mode it is the one steer chord left, since
    /// ⌘Return sends there. Idle, it does nothing: sending is the other
    /// chord's job.
    fn interrupt_action(&mut self, _: &Interrupt, _window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.is_some() || self.palette_open || self.menu_open || !self.state.busy {
            return;
        }
        self.steer_now(cx);
    }

    /// The steer itself: the composer's text replaces the running response.
    fn steer_now(&mut self, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text(cx).trim().to_string();
        if text.is_empty() {
            return;
        }
        match self.state.steer(&text) {
            Ok(()) => {
                self.composer.update(cx, |composer, cx| composer.clear(cx));
            }
            Err(error) => self.state.report(error),
        }
        self.sync_busy_hint(cx);
        cx.notify();
    }

    fn submit_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // An extension question owns Return while it is up: it is the
        // modal pi is waiting on, ahead of the rename/compact dialog.
        if self.extension_prompt.is_some() {
            self.confirm_extension_prompt(window, cx);
            return;
        }
        if self.dialog.is_some() {
            self.commit_dialog(window, cx);
            return;
        }
        if self.palette_open {
            self.run_palette_selection(window, cx);
            return;
        }
        if self.project_menu.is_some() {
            // Focus sits on the composer so Return reaches this branch.
            self.run_selected_project_menu_item(window, cx);
            return;
        }
        if self.session_menu.is_some() {
            // Same route for the session row's menu.
            self.run_selected_session_menu_item(window, cx);
            return;
        }
        if self.project_picker_open {
            // Focus sits in the filter field so Return reaches this branch.
            self.run_project_picker_selection(window, cx);
            return;
        }
        if self.state.picker != Picker::None {
            match self.state.picker {
                Picker::Models => {
                    let models = self.filtered_models(cx);
                    if !models.is_empty() {
                        let index = self.picker_selection.min(models.len() - 1);
                        let model = models[index].clone();
                        self.request_model(model, window, cx);
                    }
                }
                Picker::Thinking => {
                    let levels = self.filtered_thinking(cx);
                    if !levels.is_empty() {
                        let index = self.picker_selection.min(levels.len() - 1);
                        let level = levels[index].clone();
                        self.state.choose_thinking(&level);
                        self.state.save_settings();
                        self.focus_composer(window, cx);
                        cx.notify();
                    }
                }
                Picker::Commands => {
                    // Return in the menu inserts, never sends: the typed
                    // command goes back into the composer, and the user's
                    // own Return runs it (pi intercepts `/` prompts).
                    let commands = self.filtered_commands(cx);
                    let index = self.picker_selection.min(commands.len().saturating_sub(1));
                    if let Some(command) = commands.get(index) {
                        let name = command.name.clone();
                        self.composer
                            .update(cx, |composer, cx| composer.insert_command(&name, cx));
                    }
                    self.state.close_picker();
                    self.focus_composer(window, cx);
                }
                Picker::None => {}
            }
            return;
        }

        if self.state.busy {
            // While pi works, Return queues a follow-up; ⌘Return steers,
            // which interrupts the current response.
            let text = self.composer.read(cx).text(cx).trim().to_string();
            if text.is_empty() {
                return;
            }
            match self.state.follow_up(&text) {
                Ok(()) => {
                    self.composer.update(cx, |composer, cx| composer.clear(cx));
                }
                Err(error) => self.state.report(error),
            }
            self.sync_busy_hint(cx);
            cx.notify();
            return;
        }
        if self.state.has_pending_prompt() || self.modal_open() {
            return;
        }
        let text = self.composer.read(cx).text(cx);
        let text = text.trim().to_string();
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }

        // The running-turn cap: three turns are already going, so a fourth
        // asks which one to stop instead of silently killing it. Nothing was
        // sent or cleared — the chooser runs this again after a stop.
        if self.state.at_running_turn_cap() {
            self.cap_chooser_open = true;
            cx.notify();
            return;
        }
        if !self.state.has_live_session() {
            if self.state.current_project.is_none() {
                self.state.report("Open a folder first (⌘O).");
                cx.notify();
                return;
            }
            // Starting the chat must not discard the model just picked: a
            // Command Code model has to survive to bind on this prompt.
            let model = self.state.current_model.clone();
            match self.state.start_new_chat() {
                Ok(receiver) => {
                    self.follow(receiver, cx);
                    if let Some(model) = model
                        && !self.state.current_model.as_ref().is_some_and(|current| {
                            current.provider == model.provider && current.id == model.id
                        })
                    {
                        self.state.choose_model(model);
                    }
                    self.load_draft(cx);
                }
                Err(error) => {
                    self.state.report(error);
                    cx.notify();
                    return;
                }
            }
        }

        let images = prompt_images(&self.attachments.clone(), &mut self.state);
        let labels: Vec<String> = self
            .attachments
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        match self.state.send_prompt_labeled(
            &prompt_with_attachments(&text, &self.attachments),
            &images,
            labels,
        ) {
            Ok(()) => {
                self.composer.update(cx, |composer, cx| composer.clear(cx));
                // The attachments rode this prompt; the next one starts bare.
                self.attachments.clear();
                self.transcript_state
                    .update(cx, |state, cx| state.set_following(true, cx));
                self.scroll.scroll_to_bottom();
                self.settle_bottom(cx);
                self.show_jump = false;
            }
            Err(error) => self.state.report(error),
        }
        self.sync_busy_hint(cx);
        self.state.save_settings();
        cx.notify();
    }

    fn send_or_stop(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.busy {
            self.stop_now(cx);
        } else {
            self.submit_content(window, cx);
        }
    }

    /// The composer's `+`: attach files pi should receive with the next
    /// prompt. They travel as `@path` tokens in the message text, which is how
    /// pi's own CLI takes them — no protocol change, and Command Code needs no
    /// translation because it reads the same string.
    fn pick_attachments(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.can_attach(cx) {
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("Attach files to the next prompt".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match picked.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => Vec::new(),
                Ok(Err(error)) => {
                    let message = format!("The file picker failed: {error}");
                    let _ = this.update_in(cx, |view, _window, cx| {
                        view.state.report(message);
                        cx.notify();
                    });
                    return;
                }
                Err(error) => {
                    let message = format!("The file picker closed unexpectedly: {error}");
                    let _ = this.update_in(cx, |view, _window, cx| {
                        view.state.report(message);
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |view, _window, cx| {
                view.attach_files(paths, cx);
            });
        })
        .detach();
    }

    /// Whether a chat can carry attachments at all. Command Code's turn is
    /// `cmd -p`, where a path is not a token it understands.
    fn can_attach(&mut self, cx: &mut Context<Self>) -> bool {
        if self.state.backend == sessions::Backend::CommandCode {
            self.state
                .report("Attachments are pi-only; a Command Code chat has none.");
            cx.notify();
            return false;
        }
        true
    }

    /// Adds dropped or picked files to the prompt being composed, keeping the
    /// order they arrived in and dropping repeats.
    fn attach_files(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() || !self.can_attach(cx) {
            return;
        }
        for path in paths {
            if !self.attachments.contains(&path) {
                self.attachments.push(path);
            }
        }
        cx.notify();
    }

    /// Drops one attachment (the chip's ×).
    fn detach(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.attachments.len() {
            self.attachments.remove(index);
        }
        cx.notify();
    }

    fn pick_folder(&mut self, window: &Window, new_chat: bool, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open a project folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let path = match picked.await {
                Ok(Ok(Some(mut paths))) => paths.pop(),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => {
                    let message = format!("The folder picker failed: {error}");
                    let _ = this.update_in(cx, |view, _window, cx| {
                        view.state.report(message);
                        cx.notify();
                    });
                    None
                }
                Err(error) => {
                    let message = format!("The folder picker closed unexpectedly: {error}");
                    let _ = this.update_in(cx, |view, _window, cx| {
                        view.state.report(message);
                        cx.notify();
                    });
                    None
                }
            };
            if let Some(path) = path {
                let _ = this.update_in(cx, |view, window, cx| {
                    view.enter_project(path, new_chat, window, cx)
                });
            }
        })
        .detach();
    }

    fn begin_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.current_project.is_none() {
            self.pick_folder(window, true, cx);
            return;
        }
        // A running turn survives into its slot; an idle child dies here,
        // exactly as it did before turns could be suspended.
        self.before_switch();
        self.start_new_chat_now(window, cx);
    }

    fn start_new_chat_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.start_new_chat() {
            Ok(receiver) => {
                self.follow(receiver, cx);
                self.load_draft(cx);
                self.focus_composer(window, cx);
                self.scroll.scroll_to_bottom();
                self.show_jump = false;
                if let Some(file) = self.state.session_file.clone() {
                    self.preview_session(file, cx);
                }
                self.state.save_settings();
            }
            Err(error) => self.state.report(error),
        }
        cx.notify();
    }

    fn enter_project(
        &mut self,
        path: PathBuf,
        new_chat: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // enter_project prepares internally; the outgoing chat's tab keeps
        // its file before that takes it.
        self.state.backfill_active_tab();
        match self.state.enter_project(&path, new_chat) {
            Ok(Some(receiver)) => {
                self.follow(receiver, cx);
                self.load_draft(cx);
                self.focus_composer(window, cx);
                self.scroll.scroll_to_bottom();
                self.show_jump = false;
            }
            Ok(None) => self.load_draft(cx),
            Err(error) => self.state.report(error),
        }
        self.state.save_settings();
        cx.notify();
    }

    fn select_session(
        &mut self,
        cwd: PathBuf,
        file: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Opening a session reads it: its watermark rises past its
        // latest activity and any failed mark clears — before every
        // early return below, so rows, palette jumps and tabs all read
        // alike (pi-gui's `markSessionViewed` + `clearSessionError`).
        self.state.mark_viewed(&file);
        self.state.clear_failed(&file);
        if self.state.selected_session.as_ref() == Some(&file) && self.state.has_live_session() {
            self.focus_composer(window, cx);
            return;
        }
        // Keep a running turn alive across the switch, and prefer the
        // hidden turn that already owns this file over a second child on
        // the same session.
        self.before_switch();
        if let Some(id) = self.state.hidden_id_for_file(&file)
            && self.state.resume_hidden(id)
        {
            // The child and its follow task never stopped; only the fields
            // came back — no second follow, no re-spawn.
            self.state.touch_tab(Some(file.clone()));
            self.resume_view(window, cx);
            return;
        }
        match self.state.start_session(&cwd, Some(&file)) {
            Ok(receiver) => {
                self.follow(receiver, cx);
                self.load_draft(cx);
                self.focus_composer(window, cx);
                self.scroll.scroll_to_bottom();
                self.show_jump = false;
                if let Some(file) = self.state.session_file.clone() {
                    self.preview_session(file, cx);
                }
                self.state.save_settings();
            }
            Err(error) => self.state.report(error),
        }
        cx.notify();
    }

    /// Routes a picked model to the open chat, or offers a new chat when the
    /// model belongs to the other runtime.
    pub(super) fn request_model(
        &mut self,
        model: crate::protocol::ModelInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.picks_other_runtime(&model) {
            self.pending_backend = Some(model);
            cx.notify();
            return;
        }
        self.state.choose_model(model);
        self.state.save_settings();
        self.focus_composer(window, cx);
        cx.notify();
    }

    fn cancel_backend_switch(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_backend = None;
        cx.notify();
    }

    fn confirm_backend_switch(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.pending_backend.take() else {
            return;
        };
        // The chat this one replaces keeps its file on its tab.
        self.state.backfill_active_tab();
        match self.state.start_chat_with_model(model) {
            Ok(receiver) => {
                self.follow(receiver, cx);
                self.load_draft(cx);
                self.focus_composer(window, cx);
                self.scroll.scroll_to_bottom();
                self.show_jump = false;
                self.state.save_settings();
            }
            Err(error) => self.state.report(error),
        }
        cx.notify();
    }

    fn backend_switch_overlay(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(model) = self.pending_backend.as_ref() else {
            return div().into_any_element();
        };
        let (title, body) = if command_code::is_command_code(model) {
            (
                "Start a Command Code chat?",
                format!(
                    "Command Code keeps its own session, so this opens a new chat with {}. This chat stays in the sidebar.",
                    model.label()
                ),
            )
        } else {
            (
                "Start a pi chat?",
                format!(
                    "pi keeps its own session, so this opens a new chat with {}. This chat stays in the sidebar.",
                    model.label()
                ),
            )
        };

        let (cancel, confirm) = dialog_buttons(
            cx,
            theme,
            "backend",
            "Start chat",
            ConfirmTone::Primary,
            Self::cancel_backend_switch,
            Self::confirm_backend_switch,
        );

        let panel = shell::modal(theme, 430., "backend-panel")
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(theme.text_muted)
                    .child(body),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(cancel)
                    .child(confirm),
            );

        shell::backdrop("backend-backdrop")
            .bg(shell::backdrop_tint())
            .on_click(cx.listener(Self::cancel_backend_switch))
            .child(panel)
            .into_any_element()
    }

    fn begin_sidebar_drag(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.drag = Some(SidebarDrag {
            start_x: event.position.x.into(),
            start_width: self.state.sidebar_width(),
        });
    }

    fn drag_sidebar(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.review.drag.is_some() {
            self.drag_review(event, window, cx);
            return;
        }
        let Some(drag) = &self.drag else {
            return;
        };
        let width = drag.start_width + (f32::from(event.position.x) - drag.start_x);
        // The transcript keeps its floor against the sidebar's grow: the
        // open pane's width comes off the card first.
        let card_inner =
            f32::from(window.viewport_size().width) - shell::RAIL_WIDTH - shell::CARD_INSET - 2.;
        let pane_w = if self.state.settings.review_open && !self.state.settings.review_maximized {
            self.pane_width(window)
        } else {
            0.
        };
        let max = (card_inner - 1. - review::TRANSCRIPT_MIN - pane_w).max(crate::app::SIDEBAR_MIN);
        self.state
            .set_sidebar_width(width.clamp(crate::app::SIDEBAR_MIN, max));
        cx.notify();
    }

    fn end_sidebar_drag(&mut self, _: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.drag.take().is_some() {
            self.schedule_save(cx);
        }
        if self.review.drag.take().is_some() {
            self.state.save_settings();
        }
    }

    fn toggle_sidebar_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_visible = !self.sidebar_visible;
        cx.notify();
    }

    fn open_menu_clicked(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = true;
        cx.notify();
    }

    fn close_menu_clicked(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        cx.notify();
    }

    fn menu_new_chat(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.begin_new_chat(window, cx);
    }

    fn menu_open_folder(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.pick_folder(window, false, cx);
    }

    fn menu_refresh(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.refresh_sessions(cx);
        cx.notify();
    }

    fn menu_quit(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    fn toggle_command_code_adapter(&mut self, cx: &mut Context<Self>) {
        let enabled = !self.state.command_code_enabled();
        self.state.set_command_code_adapter(enabled);
        self.state.save_settings();
        self.refresh_sessions(cx);
        self.sidebar_notice(
            if enabled {
                "Command Code adapter on."
            } else {
                "Command Code adapter off; its chats are hidden until it is back on."
            },
            cx,
        );
        cx.notify();
    }

    fn menu_toggle_command_code(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu_open = false;
        self.toggle_command_code_adapter(cx);
    }

    fn menu_palette(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.open_palette(window, cx);
    }

    fn menu_rename(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.open_dialog(DialogKind::Rename, window, cx);
    }

    fn menu_toggle_pin(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        if let Some(file) = self.state.session_file.clone() {
            let pinned = self.state.toggle_pin(&file);
            self.state.save_settings();
            self.refresh_sessions(cx);
            self.sidebar_notice(
                if pinned {
                    "Pinned this chat."
                } else {
                    "Unpinned this chat."
                },
                cx,
            );
        }
        cx.notify();
    }

    fn menu_compact(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        if let Err(error) = self.state.compact(None) {
            self.state.report(error);
        }
        cx.notify();
    }

    fn menu_copy_last(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        if let Some(text) = self.state.last_assistant_text() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string()));
        }
        cx.notify();
    }

    fn menu_reveal_project(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu_open = false;
        if let Some(project) = self.state.current_project.clone() {
            palette::reveal(&project);
        }
        cx.notify();
    }

    fn rail_home(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_composer(window, cx);
    }

    /// The rail's clock searches history, the way PiCode's does.
    fn rail_refresh(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.open_palette(window, cx);
    }

    /// The chat about to lose the visible slot keeps its file on its tab,
    /// then the switch runs — suspend a running turn, kill an idle child.
    fn before_switch(&mut self) {
        self.state.backfill_active_tab();
        self.state.prepare_to_switch();
        // Attachments belong to the prompt being composed, so a switch that
        // starts a new prompt drops them.
        self.attachments.clear();
    }

    /// The view half of resuming a hidden turn — draft, focus, scroll,
    /// preview — shared by the sidebar switch and a tab click. It never
    /// expands the project folder: switching to an existing chat leaves a
    /// collapsed folder collapsed (user decision 2026-12-05).
    fn resume_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_draft(cx);
        self.focus_composer(window, cx);
        // The resumed chat's project folder is the relative chips' base;
        // spawn (`follow`) sets it too, but a tab return never re-spawns.
        let link_base = self.state.current_project.clone();
        self.transcript_state.update(cx, |state, cx| {
            state.set_link_base(link_base);
            state.set_following(true, cx)
        });
        self.scroll.scroll_to_bottom();
        self.show_jump = false;
        if let Some(file) = self.state.session_file.clone() {
            self.preview_session(file, cx);
        }
        self.state.save_settings();
        cx.notify();
    }

    /// The session tab strip: every chat opened this run, the visible one
    /// highlighted, `+` for a new one. The `+` is always there — with no
    /// tabs yet it is the other way to start a chat (user request
    /// 2026-12-08); the row stays the flexible slot either way.
    fn session_tabs(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let active = self.state.active_tab_index();
        let mut row = div()
            .id("session-tabs")
            .flex()
            .items_center()
            .gap(px(6.))
            .ml(px(5.))
            .mr(px(6.))
            .h(px(40.))
            .flex_1()
            .min_w(px(0.))
            .overflow_x_scroll()
            .track_scroll(&self.tabs_scroll);

        for (index, tab) in self.state.open_tabs.iter().enumerate() {
            // A fileless chat that is neither visible nor suspended is gone
            // (pruned at the next switch); it must not show as a tab.
            if tab.file.is_none()
                && Some(index) != active
                && !self.state.is_turn_suspended(tab.child)
            {
                continue;
            }
            let is_active = Some(index) == active;
            let running = self.state.tab_is_running(tab.child);
            let meta = self.tab_meta(tab);
            let title = match meta {
                Some(meta) => meta.title(),
                // No scan row yet: a pi birth-timestamp stem is no more a
                // title here than it is in the sidebar.
                None => tab
                    .file
                    .as_ref()
                    .and_then(|file| file.file_stem())
                    .map(|stem| {
                        let stem = stem.to_string_lossy().into_owned();
                        if sessions::is_pi_timestamp_stem(&stem) {
                            "Untitled chat".to_string()
                        } else {
                            stem
                        }
                    })
                    .unwrap_or_else(|| "New chat".to_string()),
            };
            let glyph = meta
                .filter(|meta| meta.backend == sessions::Backend::CommandCode)
                .map(|_| "terminal");

            let chip = div()
                .id(SharedString::from(format!("session-tab-{index}")))
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(8.))
                .max_w(px(220.))
                .cursor_pointer()
                .group("session-tab")
                // The active tab wears the sidebar row's selection
                // language: the raised surface with a hairline border
                // (every chip carries the transparent border, so
                // selection never shifts the strip).
                .border_1()
                .border_color(if is_active {
                    theme.border
                } else {
                    gpui::transparent_black()
                })
                .when(is_active, |chip| chip.bg(theme.surface))
                .when(!is_active, |chip| {
                    chip.hover(|style| style.bg(theme.row_highlight).border_color(theme.border))
                })
                .on_click(
                    cx.listener(move |view: &mut AppView, _: &ClickEvent, window, cx| {
                        view.activate_tab(index, window, cx);
                    }),
                )
                .when_some(glyph, |chip, glyph| {
                    chip.child(icon(glyph, 12., theme.text_muted))
                })
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(13.))
                        .text_color(theme.text)
                        .child(title),
                )
                .when(running, |chip| {
                    chip.child(pulsing_dot("session-tab-running", theme.accent))
                })
                // The × shows on the active chip and lifts in on hover of
                // any chip — the row ⋯'s group trick.
                .child(
                    div()
                        .id(SharedString::from(format!("session-tab-close-{index}")))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(16.))
                        .rounded(px(4.))
                        .opacity(if is_active { 1. } else { 0. })
                        .group_hover("session-tab", |style| style.opacity(1.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.border))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(
                                move |view: &mut AppView, _: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    view.close_tab_at(index, window, cx);
                                },
                            ),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.text_muted)
                                .child("×"),
                        ),
                );
            row = row.child(chip);
        }

        row.child(
            div()
                .id("session-tab-new")
                .flex()
                .items_center()
                .justify_center()
                .size(px(24.))
                .rounded(px(7.))
                .cursor_pointer()
                .hover(|style| style.bg(theme.row_highlight))
                .on_click(
                    cx.listener(|view: &mut AppView, _: &ClickEvent, window, cx| {
                        view.begin_new_chat(window, cx);
                    }),
                )
                .child(icon("add-01", 14., theme.text_muted)),
        )
    }

    /// The sidebar's metadata for a tab's file — title and runtime live in
    /// the scan, not in the tab.
    fn tab_meta(&self, tab: &crate::app::SessionTab) -> Option<&sessions::SessionMeta> {
        let file = tab.file.as_ref()?;
        self.state
            .groups
            .iter()
            .flat_map(|group| group.sessions.iter())
            .find(|session| &session.file == file)
    }

    /// Clicking a tab: the visible chat just focuses; a file-backed chat
    /// goes through `select_session` (which resumes a suspended turn rather
    /// than spawning a second child); a suspended fileless chat resumes
    /// directly.
    fn activate_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.state.open_tabs.get(index) else {
            return;
        };
        let child = tab.child;
        let file = tab.file.clone();
        self.activate_child(child, file, window, cx);
    }

    fn activate_child(
        &mut self,
        child: ChildId,
        file: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if child == self.state.child_id {
            // Already the visible chat: only bring the composer up.
            self.focus_composer(window, cx);
            return;
        }
        if let Some(file) = file
            && let Some(cwd) = self.state.session_cwd(&file)
        {
            self.select_session(cwd, file, window, cx);
            return;
        }
        // Fileless (its prompt never landed): resume it if it is still
        // working off screen; a dead one was pruned from the strip. The
        // outgoing chat suspends first — like every other switch, and like
        // select_session above — so a running turn survives the field
        // overwrite instead of being orphaned and killed under it.
        self.before_switch();
        if self.state.resume_hidden(child) {
            self.resume_view(window, cx);
        }
    }

    /// The strip's `×`: remove the tab; when it was the visible chat the
    /// neighbour takes over, browsers' rule.
    fn close_tab_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(child) = self.state.close_tab(index) else {
            // An inactive tab — or the last one: the chat lives on, untabbed.
            cx.notify();
            return;
        };
        self.activate_handover(child, window, cx);
    }

    /// ⌘W: the strip `×` for the current tab — close the visible chat's
    /// tab and let its neighbour take over. An overlay on top keeps the
    /// tab underneath untouched, as with ⌘N.
    fn close_active_tab(
        &mut self,
        _: &CloseActiveTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal_open() {
            return;
        }
        let Some(child) = self.state.close_active_tab() else {
            // No tab for the visible chat — or the last one just lost its
            // tab and the chat lives on, untabbed.
            cx.notify();
            return;
        };
        self.activate_handover(child, window, cx);
    }

    /// After a close handed the visible chat to `child`, switch to it:
    /// its file (if it has one) routes through the usual suspend/resume
    /// path, so a running turn in the outgoing chat survives off screen.
    fn activate_handover(&mut self, child: ChildId, window: &mut Window, cx: &mut Context<Self>) {
        let file = self
            .state
            .open_tabs
            .iter()
            .find(|tab| tab.child == child)
            .and_then(|tab| tab.file.clone());
        self.activate_child(child, file, window, cx);
    }

    fn titlebar(&self, theme: &Theme, window_active: bool, cx: &mut Context<Self>) -> Div {
        // Inactive windows dim their titlebar buttons to the placeholder
        // grey, beside the greying traffic lights — the native look.
        let button_color = if window_active {
            theme.text_muted
        } else {
            theme.text_placeholder
        };
        let buttons_end = TITLEBAR_BUTTONS_LEADING + 3. * TITLEBAR_BUTTON + 2. * 2.;
        // The void carries the rule onto the content-card seam: the strip
        // anchors to the side panel's edge, as it always has (report
        // 2026-12-04: halving this pulled the tabs off the seam). The
        // rule→chip offset is what got halved instead — 24px → 12px —
        // the padding that doesn't move the anchor.
        let (gap, rule) = if self.sidebar_visible {
            (
                (RAIL_WIDTH + self.state.sidebar_width() - buttons_end).max(0.),
                true,
            )
        } else {
            (12., false)
        };

        shell::titlebar(theme)
            .relative()
            // While inactive the native traffic lights are hidden and grey
            // discs stand in: 14px buttons at the `traffic_light_position`
            // from `main.rs` (12, 11), on AppKit's standard 23px spacing.
            .when(!window_active, |row| {
                row.child(traffic_disc(12., theme))
                    .child(traffic_disc(35., theme))
                    .child(traffic_disc(58., theme))
            })
            .child(div().w(px(TITLEBAR_BUTTONS_LEADING)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(icon_button(
                        "titlebar-sidebar",
                        "layout-align-left",
                        15.,
                        button_color,
                        theme.row_highlight,
                        cx.listener(Self::toggle_sidebar_clicked),
                    ))
                    .child(icon_glyph(
                        "arrow-left-01",
                        13.,
                        theme.text_placeholder,
                        24.,
                    ))
                    .child(icon_glyph(
                        "arrow-right-01",
                        13.,
                        theme.text_placeholder,
                        24.,
                    )),
            )
            .child(div().w(px(gap)))
            .when(rule, |row| {
                row.child(div().w(px(1.)).h(px(20.)).bg(theme.border).mr(px(6.)))
            })
            // The session tabs own this line: the project title is gone
            // (the switcher already anchors the project; the tab titles
            // anchor the sessions).
            .child(self.session_tabs(theme, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(icon_button(
                        "titlebar-menu",
                        "more-horizontal",
                        15.,
                        button_color,
                        theme.row_highlight,
                        cx.listener(Self::open_menu_clicked),
                    ))
                    // The bell carries the unread dot while a finished reply
                    // is out of view; clicking it jumps to that reply.
                    .child(
                        div()
                            .id("titlebar-notifications")
                            .relative()
                            .size(px(24.))
                            .cursor_pointer()
                            .on_click(cx.listener(Self::bell_clicked))
                            .child(icon_glyph(
                                "notification-01",
                                14.,
                                theme.text_placeholder,
                                24.,
                            ))
                            .when(self.unread_turn, |bell| {
                                bell.child(
                                    div()
                                        .absolute()
                                        .top(px(3.))
                                        .right(px(3.))
                                        .size(px(6.))
                                        .rounded_full()
                                        .bg(theme.error),
                                )
                            }),
                    )
                    // The review and browse toggles sit beside the bell,
                    // while a project is open: same pane, two modes —
                    // diffs (layers) or the whole folder tree (folder).
                    .when(self.state.current_project.is_some(), |row| {
                        row.child(
                            div()
                                .id("titlebar-review")
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(24.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .when(
                                    self.state.settings.review_open
                                        && self.review.mode == review::PaneMode::Review,
                                    |button| button.bg(theme.rail_selection),
                                )
                                .hover(|style| style.bg(theme.row_highlight))
                                .on_click(cx.listener(Self::toggle_review_clicked))
                                .child(icon("layers", 14., theme.text_placeholder)),
                        )
                        .child(
                            div()
                                .id("titlebar-browse")
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(24.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .when(
                                    self.state.settings.review_open
                                        && self.review.mode == review::PaneMode::Browse,
                                    |button| button.bg(theme.rail_selection),
                                )
                                .hover(|style| style.bg(theme.row_highlight))
                                .on_click(cx.listener(Self::toggle_browse_clicked))
                                .child(icon("folder-02", 14., theme.text_placeholder)),
                        )
                    }),
            )
            .child(div().w(px(10.)))
    }

    fn rail(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        shell::rail()
            .child(rail_button(
                "rail-home",
                "home-07",
                // The reference's rule: while settings is open no rail
                // destination reads as selected — the gear is what is on.
                !self.settings_open,
                theme,
                cx.listener(Self::rail_home),
            ))
            .child(rail_button(
                "rail-refresh",
                "clock-01",
                false,
                theme,
                cx.listener(Self::rail_refresh),
            ))
            .child(rail_button(
                "rail-package",
                "package",
                self.package_popover_open,
                theme,
                cx.listener(Self::rail_package_clicked),
            ))
            .child(rail_button(
                "rail-more",
                "more-horizontal",
                false,
                theme,
                cx.listener(Self::open_menu_clicked),
            ))
            .child(div().flex_1())
            .child(rail_button(
                "rail-settings",
                "settings-02",
                self.settings_open,
                theme,
                cx.listener(Self::settings_clicked),
            ))
    }

    fn menu_overlay(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let live =
            self.state.has_live_session() && self.state.backend == crate::sessions::Backend::Pi;
        let session = self.state.session_file.is_some();
        let pinned = self
            .state
            .session_file
            .as_deref()
            .is_some_and(|file| self.state.is_pinned(file));
        let separator = || shell::divider(theme).my(px(4.));

        let mut panel = shell::menu(theme, 260., "app-menu")
            .absolute()
            .top(px(TITLEBAR_HEIGHT + 6.))
            .right(px(CARD_INSET + 8.))
            .child(menu_row(
                "menu-palette",
                "search-01",
                "Command palette…",
                theme,
                cx.listener(Self::menu_palette),
            ))
            .child(menu_row(
                "menu-new-chat",
                "add-01",
                "New chat",
                theme,
                cx.listener(Self::menu_new_chat),
            ))
            .child(menu_row(
                "menu-open-folder",
                "folder-02",
                "Open folder…",
                theme,
                cx.listener(Self::menu_open_folder),
            ))
            .child(menu_row(
                "menu-refresh",
                "refresh",
                "Refresh sessions",
                theme,
                cx.listener(Self::menu_refresh),
            ));

        if live {
            panel = panel
                .child(separator())
                .child(menu_row(
                    "menu-rename",
                    "edit-02",
                    "Rename session…",
                    theme,
                    cx.listener(Self::menu_rename),
                ))
                .child(menu_row(
                    "menu-compact",
                    "shrink",
                    "Compact context",
                    theme,
                    cx.listener(Self::menu_compact),
                ));
        }
        if session {
            panel = panel.child(menu_row(
                "menu-pin",
                "bookmark-01",
                if pinned {
                    "Unpin session"
                } else {
                    "Pin session"
                },
                theme,
                cx.listener(Self::menu_toggle_pin),
            ));
        }
        if self.state.last_assistant_text().is_some() {
            panel = panel.child(menu_row(
                "menu-copy-last",
                "copy-01",
                "Copy last response",
                theme,
                cx.listener(Self::menu_copy_last),
            ));
        }
        if self.state.current_project.is_some() {
            panel = panel.child(menu_row(
                "menu-reveal",
                "folder-open",
                "Reveal project in Finder",
                theme,
                cx.listener(Self::menu_reveal_project),
            ));
        }

        panel = panel
            .child(separator())
            .child(menu_row(
                "menu-command-code",
                "terminal",
                if self.state.command_code_enabled() {
                    "Disable Command Code adapter"
                } else {
                    "Enable Command Code adapter"
                },
                theme,
                cx.listener(Self::menu_toggle_command_code),
            ))
            .child(menu_row(
                "menu-settings",
                "settings-02",
                "Settings…",
                theme,
                cx.listener(Self::menu_settings),
            ))
            .child(menu_row(
                "menu-quit",
                "arrow-up-right-01",
                "Quit",
                theme,
                cx.listener(Self::menu_quit),
            ));

        shell::backdrop("menu-backdrop")
            .bg(rgba(0x00000002))
            .on_click(cx.listener(Self::close_menu_clicked))
            .child(panel)
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme_for(self.state.settings.theme_mode, window.appearance());
        // Hand the frame's theme to leaf paint code that has no owner in the
        // call chain (the text input reads it from `cx`); every other surface
        // receives `theme` as a parameter below.
        if cx
            .try_global::<theme::CurrentTheme>()
            .map(|current| current.0 != theme)
            .unwrap_or(true)
        {
            cx.set_global(theme::CurrentTheme(theme.clone()));
        }
        let now = SystemTime::now();
        // A project switch invalidates every path the pane holds: the
        // listing, selection, patch, preview and browse walk all name the
        // previous project. Reset off the render pass (it clears the filter
        // fields), then let the triggers below rebuild whichever mode is
        // showing; without this a preview or selection carried across a
        // switch showed the old project's file beside the new project's
        // tree (and stale state could be carried even with the pane
        // closed).
        let project = self.state.current_project.clone();
        if self.review.project != project {
            self.review.project = project;
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = view.update(cx, |view, cx| view.reset_review_for_project(cx));
            });
        }
        // The review pane refreshes in Review mode on a project switch and
        // at the turn-end transition — the same place the transcript settles
        // a finished turn. The switch check reads the requested project,
        // not the listing: a refresh in flight must not be re-triggered
        // (and cancelled) every frame while the answer is still on its
        // way. Browse mode stands the diff machinery down: a turn ending or
        // a switch there must not spend a git read on a listing nobody
        // sees (opening Review refreshes through `toggle_review` itself).
        let busy = self.state.busy;
        let review_refresh = self.state.settings.review_open
            && self.review.mode == review::PaneMode::Review
            && if self.state.current_project.is_some() {
                (self.was_busy && !busy)
                    || self.review.requested_project.as_ref() != self.state.current_project.as_ref()
            } else {
                // No project open: one refresh settles the "not inside a
                // project" card instead of leaving the area on a spinner.
                self.review.error.is_none()
            };
        if review_refresh {
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = view.update(cx, |view, cx| view.refresh_review(cx));
            });
        }
        // Browse walks on a project switch only (a turn ending changes no
        // paths worth re-walking for; the Refresh button re-walks).
        let browse_refresh = self.state.settings.review_open
            && self.review.mode == review::PaneMode::Browse
            && self.state.current_project.is_some()
            && self.review.browse_requested_project.as_ref() != self.state.current_project.as_ref();
        if browse_refresh {
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                let _ = view.update(cx, |view, cx| view.refresh_browse(cx));
            });
        }
        self.was_busy = busy;
        // The jump affordance follows the reader's intent. Only a view with
        // no scroll range at all counts as following from position alone:
        // flipping on mere proximity to the end re-armed the bottom pin
        // after every small upward step, so small trackpad deltas never
        // accumulated into a scroll away.
        let mut following = self.transcript_state.read(cx).following();
        if !following && self.scroll.max_offset().height <= px(1.) {
            // A zero-range frame (stale bounds mid-reveal can read as
            // one) re-follows only if the reader never deliberately
            // left the bottom — the kit owns that decision now, so a
            // reveal frame cannot cancel a swipe (user report
            // 2026-12-14: could not scroll up after loading history).
            let state = self.transcript_state.clone();
            cx.defer(move |cx| {
                state.update(cx, |state, cx| state.note_zero_range_frame(true, cx));
            });
            following = true;
        }
        self.show_jump = !following;

        // An extension question pi is parked on takes the window before
        // anything else renders its modal: present it (or the next one
        // after an answer) so the turn never waits on a frame nobody sent.
        self.present_next_extension_request(window, cx);

        // The conversation column rounds the corners it owns: the right
        // pair only while it is the card's rightmost column — the review
        // pane takes them when it opens, so no curve shows at the seam.
        let review_open = self.state.settings.review_open;
        let main = shell::main(&theme)
            .when(self.sidebar_visible && !review_open, |main| {
                main.rounded_tr(px(11.)).rounded_br(px(11.))
            })
            .when(!self.sidebar_visible && !review_open, |main| {
                main.rounded(px(11.))
            })
            .when(!self.sidebar_visible && review_open, |main| {
                main.rounded_tl(px(11.)).rounded_bl(px(11.))
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .child({
                        let empty = self.state.transcript.is_empty().then(|| {
                            empty_state(
                                self.state.current_project.as_deref(),
                                self.state.has_live_session(),
                                self.state.loading_history,
                                &theme,
                            )
                            .into_any_element()
                        });
                        let header = self.older_history_gate(&theme, cx);
                        gpui_kit::transcript_view::view_with_prompt_rewind(
                            self.state.transcript.rows(),
                            &self.scroll,
                            &self.transcript_state,
                            empty,
                            header,
                            &self.transcript_focus,
                            self.state.busy,
                            self.state.prompt_rewind_allowed(),
                            &theme,
                            cx,
                        )
                    })
                    .when(self.show_jump, |area| {
                        area.child(
                            div()
                                .absolute()
                                .bottom(px(12.))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .id("jump-latest")
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .px(px(10.))
                                        .py(px(5.))
                                        .rounded_full()
                                        .bg(theme.surface)
                                        .border_1()
                                        .border_color(theme.border)
                                        .shadow(shadow(&theme))
                                        .cursor_pointer()
                                        .hover(|style| style.bg(theme.surface_hover))
                                        .on_click(cx.listener(Self::jump_to_latest))
                                        .child(icon("arrow-down-01", 11., theme.text_muted))
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .text_color(theme.text)
                                                .child("Jump to latest"),
                                        ),
                                ),
                        )
                    }),
            )
            .child(self.composer_panel(&theme, cx));

        // A 1px border-coloured frame with a rounded inner card. Drawing the
        // border this way keeps the sidebar/table fills right up against the
        // line instead of leaving the card's background in the seam.
        let card = shell::card(&theme).child(
            shell::card_inner()
                .when(self.sidebar_visible, |row| {
                    row.child(self.sidebar(&theme, now, cx))
                        .child(div().w(px(1.)).h_full().flex_shrink_0().bg(theme.border))
                })
                .when(!self.state.settings.review_maximized, |row| row.child(main))
                .when(self.state.settings.review_open, |row| {
                    row.child(self.review_pane(&theme, window, cx))
                })
                .when(self.sidebar_visible, |row| {
                    row.child(
                        div()
                            .id("sidebar-divider")
                            .absolute()
                            .top_0()
                            .left(px((self.state.sidebar_width() - 2.).max(0.)))
                            .w(px(5.))
                            .h_full()
                            .cursor(gpui::CursorStyle::ResizeLeftRight)
                            .hover(|style| style.bg(theme.row_highlight))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::begin_sidebar_drag),
                            ),
                    )
                }),
        );

        let body = shell::body().child(self.rail(&theme, cx)).child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .pr(px(CARD_INSET))
                .pb(px(CARD_INSET))
                .child(card),
        );

        let mut root = shell::app_root(&theme)
            .font_family(".SystemUIFont")
            .text_color(theme.text)
            .on_action(cx.listener(Self::open_folder))
            .on_action(cx.listener(Self::new_chat))
            .on_action(cx.listener(Self::close_active_tab))
            .on_action(cx.listener(Self::focus_composer_action))
            .on_action(cx.listener(Self::stop))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::open_palette_action))
            .on_action(cx.listener(Self::show_settings))
            .on_action(cx.listener(Self::copy_selection_action))
            .on_action(cx.listener(Self::show_models_picker))
            .on_action(cx.listener(Self::steer_action))
            .on_action(cx.listener(Self::interrupt_action))
            .on_action(cx.listener(Self::close_picker_action))
            .on_action(cx.listener(Self::toggle_review_action))
            .on_action(cx.listener(Self::picker_up))
            .on_action(cx.listener(Self::picker_down))
            .on_mouse_move(cx.listener(Self::drag_sidebar))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::end_sidebar_drag))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::end_sidebar_drag))
            .child(self.titlebar(&theme, window.is_window_active(), cx))
            .child(body);

        if self.cap_chooser_open {
            root = root.child(self.cap_overlay(&theme, cx));
        }
        if self.state.picker != Picker::None {
            root = root.child(self.picker_overlay(
                &theme,
                self.composer_card.get(),
                window.viewport_size(),
                cx,
            ));
        }
        if self.project_picker_open {
            root = root.child(self.project_picker_overlay(
                &theme,
                self.composer_card.get(),
                window.viewport_size(),
                cx,
            ));
        }
        if self.menu_open {
            root = root.child(self.menu_overlay(&theme, cx));
        }
        if self.review.scope_menu_open {
            root = root.child(self.scope_menu_overlay(&theme, window, cx));
        }
        if self.review.options_menu_open {
            root = root.child(self.options_menu_overlay(&theme, cx));
        }
        if self.palette_open {
            root = root.child(self.palette_overlay(&theme, cx));
        }
        if self.pending_backend.is_some() {
            root = root.child(self.backend_switch_overlay(&theme, cx));
        }
        if self.dialog.is_some() {
            root = root.child(self.dialog_overlay(&theme, cx));
        }
        if self.extension_prompt.is_some() {
            root = root.child(self.extension_prompt_overlay(&theme, cx));
        }
        if self.settings_open {
            root = root.child(self.settings_overlay(&theme, cx));
        }
        if let Some(menu) = &self.project_menu {
            root = root.child(self.project_context_menu_overlay(menu, &theme, cx));
        }
        if let Some(menu) = &self.session_menu {
            root = root.child(self.session_context_menu_overlay(menu, &theme, cx));
        }
        if self.grouping_menu_open {
            root = root.child(self.grouping_menu_overlay(&theme, window, cx));
        }
        if self.package_popover_open {
            root = root.child(self.package_popover_overlay(&theme, cx));
        }
        if let Some(menu) = self.transcript_state.read(cx).context_menu().copied() {
            root = root.child(self.transcript_context_menu_overlay(&menu, &theme, cx));
        }
        root
    }
}

fn empty_state(project: Option<&Path>, has_session: bool, loading: bool, theme: &Theme) -> Div {
    let (title, hint) = if loading {
        ("Loading conversation…", "Reading it back from pi")
    } else {
        match (project, has_session) {
            (None, _) => (
                "Open a folder to start",
                "⌘O picks a project · pi runs in that folder",
            ),
            (Some(_), false) => (
                "Pick a chat or start a new one",
                "A prompt starts a session · ⌘N starts an empty one",
            ),
            (Some(_), true) => ("Do anything", "Type a prompt below and press Return"),
        }
    };
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.))
        .pt(px(120.))
        .child(
            div()
                .text_size(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_muted)
                .child(title),
        )
        .child(
            div()
                .text_size(px(13.))
                .text_color(theme.text_placeholder)
                .child(hint),
        )
}

/// Whether a scroll area sits at its end. GPUI reports the offset as a
/// negative distance from the top, so a small near-bottom band counts too.
/// The palette for this frame: the chosen mode resolved against the window's
/// appearance. `System` therefore follows a live macOS switch — the
/// appearance subscription in `AppView::new` repaints and this re-resolves.
fn theme_for(mode: ThemeMode, appearance: gpui::WindowAppearance) -> Theme {
    use gpui::WindowAppearance;
    match mode {
        ThemeMode::Light => theme::light(),
        ThemeMode::Dark => theme::dark(),
        ThemeMode::System => match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => theme::dark(),
            WindowAppearance::Light | WindowAppearance::VibrantLight => theme::light(),
        },
    }
}

fn at_bottom(offset_y: gpui::Pixels, max_y: gpui::Pixels) -> bool {
    // One rule, owned by the kit: the wheel handler inside the transcript view
    // decides following from the same arithmetic.
    gpui_kit::transcript_view::at_bottom(offset_y, max_y)
}

/// The prompt text with every attachment as an `@path` token, leading the
/// message as pi's own CLI places them (`pi @file.png "question"`). Over the
/// paths rather than the view, so it is testable without one.
fn prompt_with_attachments(text: &str, attachments: &[std::path::PathBuf]) -> String {
    // Only non-image files travel as `@path` tokens; images go as image content
    // and are never named in the text (see `prompt_images`).
    let tokens: Vec<String> = attachments
        .iter()
        .filter(|path| !is_image_path(path))
        .map(|path| format!("@{}", path.display()))
        .collect();
    if tokens.is_empty() {
        return text.to_string();
    }
    let text = text.trim();
    if text.is_empty() {
        return tokens.join(" ");
    }
    format!("{} {}", tokens.join(" "), text)
}

/// Whether a file is one pi can take as image content, by its extension.
fn is_image_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif" | "heic" | "heif"
            )
        })
}

/// Largest attachment read into a prompt, in bytes. The read runs
/// synchronously inside the submit handler, and the bytes are then
/// base64-encoded (+⅓) and serialized into the RPC line, so an uncapped
/// multi-gigabyte "image" would freeze the window and can abort the
/// process on allocation failure. 25 MiB is far past any screenshot or
/// photo pi is usefully fed (pi normalizes the bytes before the model
/// sees them); anything larger is reported and skipped, never sent.
const MAX_ATTACHMENT_BYTES: u64 = 25 << 20;

/// The prompt's image attachments, read as bytes with their mime types.
///
/// pi takes image content natively over RPC (`images: [{type, data, mimeType}]`)
/// and carries it in the stored message, which is how a screenshot is actually
/// seen rather than named. Unreadable or oversized files are skipped with
/// the failure reported on the transcript, never silently. Refs:
/// [`is_oversized_attachment`] is the size gate both call sites share.
fn prompt_images(
    attachments: &[std::path::PathBuf],
    state: &mut crate::app::AppState,
) -> Vec<crate::protocol::PromptImage> {
    let mut images = Vec::new();
    for path in attachments.iter().filter(|path| is_image_path(path)) {
        if let Some(size) = oversized_attachment_size(path) {
            state.report(format!(
                "{} is too large to attach ({:.1} MiB; the limit is {} MiB) — skipped.",
                path.display(),
                size as f64 / (1024.0 * 1024.0),
                MAX_ATTACHMENT_BYTES / (1 << 20)
            ));
            continue;
        }
        match std::fs::read(path) {
            Ok(data) => images.push(crate::protocol::PromptImage {
                data,
                mime_type: mime_type_of(path).to_string(),
                label: path.display().to_string(),
            }),
            Err(error) => state.report(format!("Could not read {}: {error}", path.display())),
        }
    }
    images
}

/// The file's size when it is an image attachment past
/// [`MAX_ATTACHMENT_BYTES`], else `None` (small, unreadable, or not an
/// image — the read itself reports those). Metadata only: no bytes are
/// read to decide, so the gate costs a stat, not the file.
fn oversized_attachment_size(path: &std::path::Path) -> Option<u64> {
    if !is_image_path(path) {
        return None;
    }
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_ATTACHMENT_BYTES => Some(meta.len()),
        _ => None,
    }
}

/// The wire mime type for an image path; pi rejects what it cannot read, so an
/// unrecognized extension is reported as its file kind rather than guessed.
fn mime_type_of(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("avif") => "image/avif",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        _ => "image/png",
    }
}

/// The wrap-around selection shared by the composer's pickers and the command
/// palette: down moves toward the end, up toward the start, both wrap, and a
/// selection past the end (a filter shrank the list) snaps back in. Callers
/// return early on an empty list.
fn wrap_selection(current: usize, delta: i32, count: usize) -> usize {
    let current = current.min(count - 1) as i32;
    (current + delta).rem_euclid(count as i32) as usize
}

/// The accent behind a confirm button: the ordinary primary action, or the
/// The accent behind a confirm button.
#[derive(Clone, Copy)]
pub(super) enum ConfirmTone {
    Primary,
}

impl ConfirmTone {
    fn colors(self, theme: &Theme) -> (gpui::Hsla, gpui::Hsla) {
        match self {
            ConfirmTone::Primary => (theme.accent, theme.background),
        }
    }
}

/// The Cancel/Confirm pair shared by the rename dialog, the backend-switch
/// prompt and the stop-and-switch confirm: one shape, three id prefixes, two
/// handlers, and a primary or danger confirm.
pub(super) fn dialog_buttons<Cancel, Confirm>(
    cx: &mut Context<AppView>,
    theme: &Theme,
    id_prefix: &str,
    confirm_label: &str,
    tone: ConfirmTone,
    on_cancel: Cancel,
    on_confirm: Confirm,
) -> (gpui::Stateful<Div>, gpui::Stateful<Div>)
where
    Cancel: Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) + Clone + 'static,
    Confirm: Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) + Clone + 'static,
{
    let (confirm_bg, confirm_fg) = tone.colors(theme);
    let cancel = div()
        .id(gpui::SharedString::from(format!("{id_prefix}-cancel")))
        .px(px(12.))
        .py(px(6.))
        .rounded(px(7.))
        .border_1()
        .border_color(theme.border)
        .text_size(px(12.))
        .text_color(theme.text_muted)
        .cursor_pointer()
        .hover(|style| style.bg(theme.surface_hover).text_color(theme.text))
        .on_click(cx.listener(on_cancel))
        .child("Cancel");

    let confirm = div()
        .id(gpui::SharedString::from(format!("{id_prefix}-confirm")))
        .px(px(12.))
        .py(px(6.))
        .rounded(px(7.))
        .bg(confirm_bg)
        .text_size(px(12.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(confirm_fg)
        .cursor_pointer()
        .hover(|style| style.opacity(0.85))
        .on_click(cx.listener(on_confirm))
        .child(confirm_label.to_string());

    (cancel, confirm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_attachments_travel_as_content_not_tokens() {
        let paths = vec![
            std::path::PathBuf::from("/tmp/Screen Shot.png"),
            std::path::PathBuf::from("/tmp/notes.md"),
        ];
        // The image is not named in the text; the plain file is a token.
        assert_eq!(
            prompt_with_attachments("what is this?", &paths),
            "@/tmp/notes.md what is this?"
        );
        assert!(is_image_path(&paths[0]));
        assert!(!is_image_path(&paths[1]));
        assert_eq!(
            mime_type_of(std::path::Path::new("/tmp/a.JPG")),
            "image/jpeg"
        );
        // An image alone leaves the text it was typed as.
        assert_eq!(prompt_with_attachments("look", &[paths[0].clone()]), "look");
    }

    #[test]
    fn non_image_attachments_lead_the_message_as_at_tokens() {
        let paths = vec![
            std::path::PathBuf::from("/tmp/one.md"),
            std::path::PathBuf::from("/tmp/two.txt"),
        ];
        assert_eq!(
            prompt_with_attachments("what colour?", &paths),
            "@/tmp/one.md @/tmp/two.txt what colour?"
        );
        // Nothing typed: the tokens alone are the prompt.
        assert_eq!(
            prompt_with_attachments("  ", &paths),
            "@/tmp/one.md @/tmp/two.txt"
        );
        // Nothing attached: the text passes through untouched.
        assert_eq!(prompt_with_attachments(" just text ", &[]), " just text ");
    }

    #[test]
    fn the_bottom_is_the_negative_max_offset() {
        assert!(at_bottom(px(0.), px(0.)));
        assert!(at_bottom(px(-1718.), px(1718.)));
    }

    #[test]
    fn theme_mode_resolves_against_the_window_appearance() {
        use gpui::WindowAppearance;
        // Light and Dark are fixed regardless of the system.
        assert_eq!(
            theme_for(ThemeMode::Light, WindowAppearance::Dark),
            theme::light()
        );
        assert_eq!(
            theme_for(ThemeMode::Dark, WindowAppearance::Light),
            theme::dark()
        );
        // System follows the window, vibrant variants included.
        assert_eq!(
            theme_for(ThemeMode::System, WindowAppearance::Dark),
            theme::dark()
        );
        assert_eq!(
            theme_for(ThemeMode::System, WindowAppearance::VibrantDark),
            theme::dark()
        );
        assert_eq!(
            theme_for(ThemeMode::System, WindowAppearance::Light),
            theme::light()
        );
        assert_eq!(
            theme_for(ThemeMode::System, WindowAppearance::VibrantLight),
            theme::light()
        );
    }

    /// The attachment size gate: an oversized image is refused by
    /// metadata alone, before any bytes are read on the UI thread.
    /// (Regression: audit, 2026-12-14.)
    #[test]
    fn an_oversized_image_is_refused_by_its_metadata() {
        let root = std::env::temp_dir().join(format!(
            "pie-crust-oversized-{}-{}",
            std::process::id(),
            "gate"
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture dir");
        let big = root.join("huge.png");
        let small = root.join("tiny.png");
        // Sparse, so the fixture costs no real bytes.
        let f = std::fs::File::create(&big).expect("big fixture");
        f.set_len(MAX_ATTACHMENT_BYTES + 1).expect("sparse len");
        drop(f);
        std::fs::write(&small, b"tiny").expect("small fixture");
        assert_eq!(
            oversized_attachment_size(&big),
            Some(MAX_ATTACHMENT_BYTES + 1)
        );
        assert_eq!(oversized_attachment_size(&small), None);
        // A non-image past the cap is not this gate's business.
        let doc = root.join("huge.bin");
        let f = std::fs::File::create(&doc).expect("bin fixture");
        f.set_len(MAX_ATTACHMENT_BYTES + 1).expect("sparse len");
        drop(f);
        assert_eq!(oversized_attachment_size(&doc), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_near_bottom_offset_counts_but_scrolling_up_does_not() {
        assert!(at_bottom(px(-1000.), px(1000.)));
        assert!(at_bottom(px(-980.), px(1000.)));
        assert!(!at_bottom(px(-900.), px(1000.)));
    }
}
