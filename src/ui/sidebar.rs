//! Sidebar: the window's Pi header, New chat, and pi's projects with their
//! recent sessions.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use gpui::{
    ClickEvent, Context, Div, MouseButton, MouseDownEvent, SharedString, Styled, Window, div,
    prelude::*, px,
};

use crate::sessions::{
    Backend, HISTORY_PREVIEW_LIMIT, ProjectGroup, RowIndicator, SessionMeta, has_unseen_update,
    history_preview, recent_activity, relative_time, row_indicator, time_sections,
};
use crate::storage::SidebarGrouping;
use gpui_kit::assets::icon;
use gpui_kit::components::{pulsing_dot, shadow};
use gpui_kit::shell;
use gpui_kit::theme::Theme;

use super::{
    AppView, DialogKind, ProjectMenu, SessionMenu, SidebarNotice, icon_button, icon_glyph, palette,
};

/// How long a sidebar notice pill stays up before clearing itself.
const NOTICE_MS: u64 = 3500;

/// The two grouping modes in submenu order (pi-gui lists Time first).
const GROUPING_MODES: [(SidebarGrouping, &str); 2] = [
    (SidebarGrouping::Time, "Time"),
    (SidebarGrouping::Workspace, "Workspace"),
];

/// Where the Grouping submenu (about 150 px wide) sits relative to its
/// parent row: right when it fits, flipped left otherwise.
fn submenu_left(parent_right: f32, parent_left: f32, viewport_width: f32) -> f32 {
    const WIDTH: f32 = 150.;
    let right = parent_right + 6.;
    if right + WIDTH <= viewport_width - 8. {
        right
    } else {
        (parent_left - 6. - WIDTH).max(8.)
    }
}

/// The trailing time slot (`now`/`2h`/`11mo`) and the collapsed-project
/// counts share one fixed width, so the right edge forms a single column
/// instead of zig-zagging with each label's length.
const TIME_COLUMN: f32 = 28.;

/// Breathing room before each project block, so the eye can tell where one
/// project's sessions end and the next project's begin — within a project
/// the rows stay tight (pi-gui's 2 px session-list gap, 8 px section top).
const PROJECT_GAP: f32 = 8.;

/// The folder's right-click entries. The last one flips between hiding the
/// folder and bringing it back — never both, never neither — so an action can
/// never be listed dead.
pub(super) fn project_menu_items(hidden: bool) -> Vec<shell::MenuItem> {
    vec![
        shell::MenuItem::new("new-chat", "New chat here").icon("add-01"),
        shell::MenuItem::new("refresh", "Refresh").icon("refresh"),
        shell::MenuItem::new("reveal", "Reveal in Finder").icon("folder-02"),
        if hidden {
            shell::MenuItem::new("show", "Show project")
                .icon("folder-open")
                .separated()
        } else {
            shell::MenuItem::new("hide", "Hide project")
                .icon("view-off")
                .separated()
        },
    ]
}

/// Plain facts about a session row, so the item list is testable without a
/// window.
struct SessionMenuFacts {
    backend: Backend,
    /// The row is the open chat.
    is_open: bool,
    /// A turn is running.
    busy: bool,
    pinned: bool,
    /// The file exists on disk right now.
    file_exists: bool,
}

/// The session row's menu, grouped the way the reference groups it: open,
/// rename and pin run together, then the file actions behind one rule.
/// (`Delete Session…` waits for `add-session-delete-and-export.md`.)
fn session_menu_items(facts: &SessionMenuFacts) -> Vec<shell::MenuItem> {
    let open = shell::MenuItem::new(
        "open",
        if facts.is_open {
            "Keep Working"
        } else {
            "Open"
        },
    )
    .icon("arrow-right-01");

    // pi renames the chat its child has bound — never mid-turn, and never a
    // Command Code title, which lives in the .meta.json we do not write.
    let rename = {
        let item = shell::MenuItem::new("rename", "Rename…").icon("edit-02");
        if facts.backend == Backend::Pi && !facts.busy {
            item
        } else if facts.backend != Backend::Pi {
            item.disabled().hint("Command Code file")
        } else {
            item.disabled().hint("Stop the turn first")
        }
    };

    let pin =
        shell::MenuItem::new("pin", if facts.pinned { "Unpin" } else { "Pin" }).icon("bookmark-01");

    let copy = {
        let item = shell::MenuItem::new("copy-path", "Copy Session Path").icon("copy-01");
        if facts.file_exists {
            item
        } else {
            item.disabled()
        }
    };
    let reveal = {
        let item = shell::MenuItem::new("reveal", "Reveal Session File").icon("file-01");
        if facts.file_exists {
            item
        } else {
            item.disabled()
        }
    };

    // Hiding the open chat is allowed: the handler hands over to a
    // neighbour first (see `replacement_after_hiding`), so its row never
    // vanishes from under the user without a chat taking its place.
    let hide = shell::MenuItem::new("hide", "Hide from Sidebar").icon("view-off");

    vec![open, rename, pin, copy.separated(), reveal, hide]
}

/// The session that takes over when `target` is hidden out from under the
/// user: the nearest visible session above it in display order, else the
/// nearest visible one below — the neighbour rule `close_tab` applies to
/// the tab strip, over the sidebar's list. Hidden rows are skipped, and
/// `None` comes back when nothing visible remains on either side.
fn replacement_after_hiding(
    ordered: &[(PathBuf, PathBuf)],
    target: &Path,
    is_hidden: &dyn Fn(&Path) -> bool,
) -> Option<(PathBuf, PathBuf)> {
    let position = ordered.iter().position(|(_, file)| file == target)?;
    ordered[..position]
        .iter()
        .rev()
        .chain(ordered[position + 1..].iter())
        .find(|(_, file)| !is_hidden(file))
        .cloned()
}

impl AppView {
    /// Shows a short-lived pill at the bottom of the sidebar for a UI action
    /// that has nothing to do with the conversation (pinning, hiding,
    /// exporting). With the sidebar hidden there is no pane to show it in, so
    /// it falls back to the transcript's quiet notice row.
    pub(super) fn sidebar_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let text = text.into();
        if !self.sidebar_visible {
            self.state.notice(text);
            cx.notify();
            return;
        }
        self.sidebar_notice_generation += 1;
        let generation = self.sidebar_notice_generation;
        self.sidebar_notice = Some(SidebarNotice { text, generation });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let timer = cx
                .background_executor()
                .timer(Duration::from_millis(NOTICE_MS));
            timer.await;
            let _ = this.update(cx, |view, cx| {
                if view
                    .sidebar_notice
                    .as_ref()
                    .is_some_and(|notice| notice.generation == generation)
                {
                    view.sidebar_notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The transient pill floating over the bottom of the session list.
    fn sidebar_notice_pill(&self, notice: &SidebarNotice, theme: &Theme) -> gpui::Stateful<Div> {
        div()
            .id("sidebar-notice")
            .debug_selector(|| "sidebar-notice".to_string())
            .absolute()
            .bottom(px(12.))
            .left(px(8.))
            .right(px(8.))
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .py(px(6.))
            .rounded(px(8.))
            .bg(theme.surface)
            .border_1()
            .border_color(theme.border)
            .shadow(shadow(theme))
            .child(icon("checkmark-circle-01", 11., theme.accent))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(12.))
                    .text_color(theme.text)
                    .child(notice.text.clone()),
            )
    }

    /// Sets the sidebar grouping, closing the popover behind it.
    pub(super) fn set_sidebar_grouping(
        &mut self,
        grouping: SidebarGrouping,
        cx: &mut Context<Self>,
    ) {
        self.grouping_menu_open = false;
        self.grouping_submenu_open = false;
        if self.state.settings.sidebar_grouping != grouping {
            self.state.settings.sidebar_grouping = grouping;
            self.state.save_settings();
        }
        cx.notify();
    }

    /// Toggles one sidebar section's five-row preview.
    pub(super) fn toggle_section(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.expanded_sections.remove(&key) {
            self.expanded_sections.insert(key);
        }
        cx.notify();
    }

    /// The no-sessions / scanning state, shared by both groupings.
    fn empty_sessions(&self, theme: &Theme, list: Div) -> Div {
        let (title, hint) = if self.state.sessions_loaded {
            ("No pi sessions yet", Some("Open a folder to start one."))
        } else {
            ("Scanning pi sessions…", None)
        };
        let mut list = list.child(
            div()
                .pt(px(8.))
                .px(px(6.))
                .text_size(px(13.))
                .text_color(theme.text_muted)
                .child(title),
        );
        if let Some(hint) = hint {
            list = list.child(
                div()
                    .px(px(6.))
                    .text_size(px(12.))
                    .text_color(theme.text_placeholder)
                    .child(hint),
            );
        }
        list
    }

    /// The sidebar's session list in the chosen grouping: folder blocks
    /// (Workspace, with the two-day filter) or the flat Time sections.
    fn grouped_sessions(&self, theme: &Theme, now: SystemTime, cx: &mut Context<Self>) -> Div {
        match self.state.settings.sidebar_grouping {
            SidebarGrouping::Workspace => self.workspace_sessions(theme, now, cx),
            SidebarGrouping::Time => self.time_sessions(theme, now, cx),
        }
    }

    /// Workspace grouping: one block per project folder.
    fn workspace_sessions(&self, theme: &Theme, now: SystemTime, cx: &mut Context<Self>) -> Div {
        let mut projects = div().flex().flex_col().gap(px(2.)).px(px(8.));

        if self.state.groups.is_empty() {
            return self.empty_sessions(theme, projects);
        }

        let mut hidden_projects = 0;
        for group in &self.state.groups {
            let recent = group
                .sessions
                .first()
                .is_none_or(|session| recent_activity(session.updated, now))
                // A pinned chat keeps its project visible, however quiet.
                || group
                    .sessions
                    .iter()
                    .any(|session| self.state.is_pinned(&session.file));
            let current = self.state.current_project.as_deref() == Some(group.path.as_path());
            if !recent && !self.show_old_projects && !current {
                hidden_projects += 1;
                continue;
            }

            // One block per project: the header, its sessions and its
            // “Show N more…” travel together behind the gap above.
            let mut block = div().flex().flex_col().gap(px(2.)).pt(px(PROJECT_GAP));
            block = block.child(self.project_row(group, theme, cx));
            if !self.expanded_projects.contains(&group.path) {
                projects = projects.child(block);
                continue;
            }

            let key = format!("workspace:{}", group.path.display());
            let expanded = self.expanded_sections.contains(&key);
            let selected_file = self.state.selected_session.clone();
            // Pinned sessions come first; the order inside each group stays
            // pi's most-recent-activity order. The visible rows are the
            // five-row preview (pi-gui's `threadHistoryPreview`), with
            // the open session always injected beyond the fold.
            let mut ordered: Vec<SessionMeta> = group.sessions.clone();
            ordered.sort_by_key(|session| !self.state.is_pinned(&session.file));
            let sessions = history_preview(
                &ordered,
                expanded,
                selected_file
                    .as_ref()
                    .and_then(|file| ordered.iter().find(|session| &session.file == file)),
                &|a: &SessionMeta, b: &SessionMeta| a.file == b.file,
            );

            if ordered.is_empty() && current {
                block = block.child(
                    div()
                        .pl(px(34.))
                        .py(px(4.))
                        .text_size(px(12.))
                        .text_color(theme.text_placeholder)
                        .child("No sessions yet"),
                );
            }

            for session in &sessions {
                block = block.child(self.session_row(
                    group.path.clone(),
                    session,
                    None,
                    theme,
                    now,
                    cx,
                ));
            }

            if ordered.len() > HISTORY_PREVIEW_LIMIT {
                let toggle_key = key.clone();
                block = block.child(
                    div()
                        .id(SharedString::from(format!(
                            "show-more-{}",
                            group.path.display()
                        )))
                        .flex()
                        .items_center()
                        .h(px(28.))
                        .pl(px(34.))
                        .pr(px(8.))
                        .rounded(px(8.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.row_highlight))
                        .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                            view.toggle_section(toggle_key.clone(), cx);
                        }))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.text_muted)
                                .child(if expanded { "Show less" } else { "Show more" }),
                        ),
                );
            }
            projects = projects.child(block);
        }

        if hidden_projects > 0 {
            let label = if hidden_projects == 1 {
                "Show 1 older project…".to_string()
            } else {
                format!("Show {hidden_projects} older projects…")
            };
            projects = projects.child(
                div()
                    .id("show-older-projects")
                    .flex()
                    .items_center()
                    .h(px(28.))
                    .mt(px(6.))
                    .pl(px(10.))
                    .pr(px(8.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.row_highlight))
                    .on_click(cx.listener(Self::show_older_projects))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .child(label),
                    ),
            );
        }

        projects
    }

    /// Time grouping: a Pinned section (when any pinned session is
    /// visible), then the recency buckets. Hidden projects are already
    /// filtered at scan time; the two-day filter does not apply here.
    fn time_sessions(&self, theme: &Theme, now: SystemTime, cx: &mut Context<Self>) -> Div {
        let mut list = div().flex().flex_col().gap(px(2.)).px(px(8.));
        if self.state.groups.is_empty() {
            return self.empty_sessions(theme, list);
        }
        let pinned = |file: &std::path::Path| self.state.is_pinned(file);
        let sections = time_sections(&self.state.groups, &pinned, now);
        let selected_file = self.state.selected_session.clone();
        let names: std::collections::HashMap<PathBuf, String> = self
            .state
            .groups
            .iter()
            .map(|group| (group.path.clone(), group.name.clone()))
            .collect();
        for section in &sections {
            let key = format!("bucket:{}", section.label);
            let expanded = self.expanded_sections.contains(&key);
            let selected = selected_file.as_ref().and_then(|file| {
                section
                    .sessions
                    .iter()
                    .find(|(_, session)| &session.file == file)
            });
            let visible = history_preview(&section.sessions, expanded, selected, &|a: &(
                PathBuf,
                SessionMeta,
            ),
                                                                                   b: &(
                PathBuf,
                SessionMeta,
            )| {
                a.1.file == b.1.file
            });
            let mut block = div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .pt(px(PROJECT_GAP))
                .child(
                    // pi-gui's recency head: 24 px tall, 11 px semibold
                    // muted-subtle, 4 px side padding.
                    div()
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .px(px(4.))
                        .text_size(px(11.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_placeholder)
                        .child(section.label.clone()),
                );
            for (cwd, session) in &visible {
                let context = names
                    .get(cwd)
                    .cloned()
                    .unwrap_or_else(|| session.cwd.display().to_string());
                block = block.child(self.session_row(
                    cwd.clone(),
                    session,
                    Some(context),
                    theme,
                    now,
                    cx,
                ));
            }
            if section.sessions.len() > HISTORY_PREVIEW_LIMIT {
                let toggle_key = key.clone();
                block = block.child(
                    div()
                        .id(SharedString::from(format!("show-more-{}", section.label)))
                        .flex()
                        .items_center()
                        .h(px(28.))
                        .pl(px(10.))
                        .pr(px(8.))
                        .rounded(px(8.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.row_highlight))
                        .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                            view.toggle_section(toggle_key.clone(), cx);
                        }))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.text_muted)
                                .child(if expanded { "Show less" } else { "Show more" }),
                        ),
                );
            }
            list = list.child(block);
        }
        list
    }

    pub(super) fn sidebar(&self, theme: &Theme, now: SystemTime, cx: &mut Context<Self>) -> Div {
        let projects = self.grouped_sessions(theme, now, cx);
        let grouping_bounds = self.grouping_button.clone();
        let grouping_open = self.grouping_menu_open;
        let mut sidebar = shell::sidebar(theme, self.state.sidebar_width())
            .relative()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(44.))
                    .px(px(14.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(15.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child("Pie Crust"),
                            )
                            .child(icon("arrow-down-01", 11., theme.text_muted)),
                    )
                    .child(icon_button(
                        "sidebar-search",
                        "search-01",
                        14.,
                        theme.text_muted,
                        theme.row_highlight,
                        cx.listener(|view, _: &ClickEvent, window, cx| {
                            view.open_palette(window, cx);
                        }),
                    )),
            )
            .child(
                div()
                    .id("sidebar-new-chat")
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(34.))
                    .mx(px(8.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.row_highlight))
                    .on_click(cx.listener(Self::sidebar_new_chat))
                    .child(icon("add-01", 15., theme.text_muted))
                    .child(
                        div()
                            .text_size(px(14.))
                            .text_color(theme.text)
                            .child("New chat"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(30.))
                    .mt(px(10.))
                    .px(px(14.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme.text_muted)
                                    .child("Threads"),
                            )
                            .child(icon("arrow-down-01", 10., theme.text_placeholder)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                // The customize button (pi-gui's sliders):
                                // opens the Grouping popover. Its painted
                                // bounds anchor that popover next frame.
                                div()
                                    .on_children_prepainted(move |children, _, _| {
                                        if let Some(bounds) = children.first() {
                                            grouping_bounds.set(Some(*bounds));
                                        }
                                    })
                                    .child(icon_button(
                                        "sidebar-customize",
                                        "settings-filter",
                                        14.,
                                        theme.text_muted,
                                        theme.row_highlight,
                                        cx.listener(move |view, _: &ClickEvent, _window, cx| {
                                            view.grouping_menu_open = !grouping_open;
                                            view.grouping_submenu_open = false;
                                            cx.notify();
                                        }),
                                    )),
                            )
                            .child(icon_button(
                                "sidebar-open-folder",
                                "folder-02",
                                13.,
                                theme.text_muted,
                                theme.row_highlight,
                                cx.listener(|view, _: &ClickEvent, window, cx| {
                                    view.pick_folder(window, false, cx);
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .pb(px(8.))
                    .child(projects),
            );
        if let Some(notice) = &self.sidebar_notice {
            sidebar = sidebar.child(self.sidebar_notice_pill(notice, theme));
        }
        sidebar
    }

    fn project_row(
        &self,
        group: &ProjectGroup,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let path = group.path.clone();
        let new_path = group.path.clone();
        let menu_path = group.path.clone();
        let dot_path = group.path.clone();
        let open = self.expanded_projects.contains(&group.path);
        div()
            .id(SharedString::from(format!(
                "project-{}",
                group.path.display()
            )))
            // The hover ⋯ reveals itself from this group, never on its own.
            .group("project-row")
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(30.))
            .px(px(6.))
            .rounded(px(8.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.row_highlight))
            .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                view.toggle_project(path.clone(), cx);
            }))
            // Right-click opens the folder's own menu: hide, reveal, start a
            // chat here — where the mouse already is.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                    view.open_project_context_menu(event, menu_path.clone(), window, cx);
                }),
            )
            .child(icon("folder-02", 13., theme.text_muted))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(14.))
                    .text_color(theme.text.opacity(0.94))
                    .child(group.name.clone()),
            )
            .when(!open && !group.sessions.is_empty(), |row| {
                row.child(
                    div()
                        .w(px(TIME_COLUMN))
                        .flex_none()
                        .text_align(gpui::TextAlign::Right)
                        .whitespace_nowrap()
                        .text_size(px(10.))
                        .text_color(theme.text_placeholder)
                        .child(group.sessions.len().to_string()),
                )
            })
            .child(icon(
                if open {
                    "arrow-down-01"
                } else {
                    "arrow-right-01"
                },
                10.,
                theme.text_placeholder,
            ))
            // The folder's own `+`: a new chat here, revealed on hover
            // like the `⋯`; its click must not toggle the group.
            .child(
                div()
                    .id(SharedString::from(format!(
                        "project-new-{}",
                        group.path.display()
                    )))
                    .flex()
                    .items_center()
                    .px(px(3.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .opacity(0.)
                    .group_hover("project-row", |style| style.opacity(1.))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, _event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            // The new thread lands in this folder, so open
                            // it to keep the row in view (pi-gui's rule).
                            if !view.expanded_projects.contains(&new_path) {
                                view.expanded_projects.insert(new_path.clone());
                            }
                            view.enter_project(new_path.clone(), true, window, cx);
                        }),
                    )
                    .child(icon_glyph("add-01", 12., theme.text_muted, 16.)),
            )
            // The same trailing ⋯ the session rows get; it opens the
            // folder's menu, so its own click must not toggle the group.
            .child(
                div()
                    .id(SharedString::from(format!(
                        "project-menu-{}",
                        group.path.display()
                    )))
                    .flex()
                    .items_center()
                    .px(px(3.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .opacity(0.)
                    .group_hover("project-row", |style| style.opacity(1.))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            view.open_project_context_menu(event, dot_path.clone(), window, cx);
                        }),
                    )
                    .child(icon_glyph("more-horizontal", 12., theme.text_muted, 16.)),
            )
    }

    fn session_row(
        &self,
        cwd: PathBuf,
        session: &SessionMeta,
        context: Option<String>,
        theme: &Theme,
        now: SystemTime,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let selected = self.state.selected_session.as_ref() == Some(&session.file);
        // Any session mid-turn pulses, selected or not: the visible chat
        // reads its own busy flag, a suspended one reads its hidden slot
        // (by file, through `session_is_running`). Loading history is
        // still the selected chat's alone — only it can be loading.
        let working = self.state.session_is_running(&session.file);
        let loading = selected && self.state.loading_history;
        // The one leading status slot, pi-gui's precedence: a running
        // turn (or history still loading) pulses the accent dot, then
        // the failed (red) dot, then the unseen (accent) dot. Activity
        // is the file's own mtime against the session's read watermark.
        let activity_ms = session
            .updated
            .duration_since(std::time::UNIX_EPOCH)
            .map(|age| age.as_millis() as u64)
            .unwrap_or_default();
        let unseen = has_unseen_update(
            working,
            activity_ms,
            self.state.last_viewed_ms(&session.file),
        );
        let indicator = row_indicator(
            working || loading,
            self.state.is_failed(&session.file),
            unseen,
        );
        let menu_file = session.file.clone();
        let menu_cwd = cwd.clone();
        let menu_backend = session.backend;
        let dot_file = session.file.clone();
        let dot_cwd = cwd.clone();
        let file = session.file.clone();
        let time = relative_time(session.updated, now);
        let two_line = context.is_some();

        div()
            .id(SharedString::from(format!(
                "session-{}",
                session.file.display()
            )))
            // The hover ⋯ reveals itself from this group, never on its own.
            .group("session-row")
            .flex()
            .items_center()
            .gap(px(2.))
            .py(px(6.))
            .pl(px(if two_line { 8. } else { 34. }))
            .pr(px(8.))
            .rounded(px(8.))
            .cursor_pointer()
            // pi-gui's active row: a raised surface card with a hairline
            // border — every row carries the transparent border so
            // selection never shifts the layout. Hover is the flat
            // overlay, with the border deepening to match.
            .border_1()
            .border_color(if selected {
                theme.border
            } else {
                gpui::transparent_black()
            })
            .when(selected, |row| row.bg(theme.surface))
            .hover(|style| style.bg(theme.row_highlight).border_color(theme.border))
            .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                view.select_session(cwd.clone(), file.clone(), window, cx);
            }))
            // Right-click opens the row's own menu where the mouse is.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                    view.open_session_context_menu(
                        event,
                        menu_file.clone(),
                        menu_cwd.clone(),
                        menu_backend,
                        window,
                        cx,
                    );
                }),
            )
            // The one leading status slot: the pulsing accent dot
            // while a turn runs or history loads, the failed (red)
            // dot, or the unseen dot — always the same 12 px, so
            // titles never shift when a dot appears. The right slot
            // keeps the relative time either way.
            .child(
                div()
                    .w(px(12.))
                    .h(px(12.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(indicator == RowIndicator::Running, |slot| {
                        slot.child(pulsing_dot("session-row-running", theme.accent))
                    })
                    .when(indicator == RowIndicator::Failed, |slot| {
                        slot.child(div().size(px(8.)).rounded_full().bg(theme.error))
                    })
                    .when(indicator == RowIndicator::Unseen, |slot| {
                        slot.child(div().size(px(8.)).rounded_full().bg(theme.accent))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(14.))
                            .text_color(theme.text.opacity(if selected { 1.0 } else { 0.94 }))
                            .child(session.title()),
                    )
                    .when_some(context, |body, context| {
                        body.child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme.text_muted)
                                .child(context),
                        )
                    }),
            )
            .when(session.backend == Backend::CommandCode, |row| {
                row.child(icon_glyph("terminal", 11., theme.text_muted, 14.))
            })
            .when(self.state.is_pinned(&session.file), |row| {
                row.child(icon_glyph("bookmark-01", 11., theme.text_placeholder, 14.))
            })
            // Fixed width and right-aligned: `now`, `1h` and `13d` end on
            // the same edge, and the title always keeps the same room.
            .child(
                div()
                    .w(px(TIME_COLUMN))
                    .flex_none()
                    .text_align(gpui::TextAlign::Right)
                    .whitespace_nowrap()
                    .text_size(px(10.))
                    .text_color(theme.text_placeholder)
                    .child(time),
            )
            // The trailing ⋯: hidden until the row is hovered, revealed by
            // the row's own group, and never a click on the row itself.
            .child(
                div()
                    .id(SharedString::from(format!(
                        "session-menu-{}",
                        session.file.display()
                    )))
                    .flex()
                    .items_center()
                    .px(px(3.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .opacity(0.)
                    .group_hover("session-row", |style| style.opacity(1.))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            view.open_session_context_menu(
                                event,
                                dot_file.clone(),
                                dot_cwd.clone(),
                                menu_backend,
                                window,
                                cx,
                            );
                        }),
                    )
                    .child(icon_glyph("more-horizontal", 12., theme.text_muted, 16.)),
            )
    }

    /// The header's Grouping popover: a parent menu with one
    /// `Grouping ›` row, and its submenu (Time / Workspace, `✓` on the
    /// active mode) beside it — pi-gui's `ThreadGroupingControl`, over
    /// the backdrop that closes it on any outside click.
    pub(super) fn grouping_menu_overlay(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let bounds = self.grouping_button.get();
        let viewport = window.viewport_size();
        // Before the button has painted, anchor under the header's
        // right edge roughly where it lives.
        let (button_left, button_bottom, button_right) = match bounds {
            Some(bounds) => (
                f32::from(bounds.origin.x),
                f32::from(bounds.origin.y + bounds.size.height),
                f32::from(bounds.origin.x + bounds.size.width),
            ),
            None => (
                f32::from(viewport.width) - 90.,
                96.,
                f32::from(viewport.width) - 66.,
            ),
        };
        let _ = button_left;
        let menu_left = px((button_right - 150.).max(8.));
        let menu_top = px(button_bottom + 6.);
        let submenu_open = self.grouping_submenu_open;
        let active = self.state.settings.sidebar_grouping;

        let mut parent = shell::menu(theme, 150., "sidebar-grouping-menu")
            .absolute()
            .top(menu_top)
            .left(menu_left);
        parent = parent.child(
            div()
                .id("sidebar-grouping-parent")
                .flex()
                .items_center()
                .justify_between()
                .h(px(28.))
                .px(px(8.))
                .rounded(px(6.))
                .cursor_pointer()
                .when(submenu_open, |row| row.bg(theme.surface_hover))
                .hover(|style| style.bg(theme.surface_hover))
                // gpui 0.2.2 has no mouse-enter; moving over the row or
                // clicking it opens the submenu.
                .on_mouse_move(cx.listener(|view, _, _window, cx| {
                    if !view.grouping_submenu_open {
                        view.grouping_submenu_open = true;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                    view.grouping_submenu_open = true;
                    cx.notify();
                }))
                .child(div().text_size(px(13.)).child("Grouping"))
                .child(icon("arrow-right-01", 11., theme.text_muted)),
        );

        let mut root = shell::backdrop("sidebar-grouping-backdrop")
            .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                view.grouping_menu_open = false;
                view.grouping_submenu_open = false;
                cx.notify();
            }))
            .child(parent);

        if submenu_open {
            let sub_left = submenu_left(
                f32::from(menu_left) + 150.,
                f32::from(menu_left),
                f32::from(viewport.width),
            );
            let mut submenu = shell::menu(theme, 150., "sidebar-grouping-submenu")
                .absolute()
                .top(menu_top - px(6.))
                .left(px(sub_left));
            for (mode, label) in GROUPING_MODES {
                let chosen = mode == active;
                submenu = submenu.child(
                    div()
                        .id(SharedString::from(format!(
                            "sidebar-grouping-{}",
                            label.to_lowercase()
                        )))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.surface_hover))
                        .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                            view.set_sidebar_grouping(mode, cx);
                        }))
                        // The fixed 16 px check slot: `✓` only on the
                        // active mode, labels aligned either way.
                        .child(
                            div()
                                .w(px(16.))
                                .h(px(16.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(chosen, |slot| {
                                    slot.child(
                                        div().text_size(px(12.)).text_color(theme.text).child("✓"),
                                    )
                                }),
                        )
                        .child(div().text_size(px(13.)).child(label)),
                );
            }
            root = root.child(submenu);
        }
        root.into_any_element()
    }

    fn sidebar_new_chat(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.begin_new_chat(window, cx);
    }

    pub(super) fn toggle_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.expanded_projects.remove(&path) {
            self.expanded_projects.insert(path);
        }
        cx.notify();
    }

    /// The folder's right-click menu, anchored at the pointer and clamped
    /// so it can never hang off the window.
    pub(super) fn open_project_context_menu(
        &mut self,
        event: &MouseDownEvent,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One context menu at a time — both draw under the same id.
        self.session_menu = None;
        let viewport = window.viewport_size();
        // The panel is 210 wide and about 140 tall for its four entries.
        let position = gpui::point(
            event.position.x.min(viewport.width - px(220.)).max(px(8.)),
            event.position.y.min(viewport.height - px(150.)).max(px(8.)),
        );
        self.project_menu = Some(ProjectMenu {
            path,
            position,
            selected: 0,
        });
        // Focus the composer so Return, the arrows and Esc route through the
        // chains that drive the menu, and give it the arrows outright so the
        // caret cannot swallow them.
        self.focus_composer(window, cx);
        self.composer.update(cx, |composer, cx| {
            composer.set_vertical_passthrough(true, cx)
        });
        cx.notify();
    }

    /// The menu itself, over the backdrop that closes it on any click.
    pub(super) fn project_context_menu_overlay(
        &self,
        menu: &ProjectMenu,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let hidden = self.state.settings.is_project_hidden(&menu.path);
        let items = project_menu_items(hidden);
        shell::context_menu(
            theme,
            menu.position,
            &items,
            menu.selected,
            cx,
            |view: &mut AppView, id: &str, window, cx| view.finish_project_menu(id, window, cx),
            |view: &mut AppView, _: &ClickEvent, _window, cx| view.close_project_context_menu(cx),
        )
    }

    /// Return in the composer runs the highlighted entry.
    pub(super) fn run_selected_project_menu_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.project_menu.as_ref() else {
            return;
        };
        let hidden = self.state.settings.is_project_hidden(&menu.path);
        let id = project_menu_items(hidden)
            .get(menu.selected)
            .map(|item| item.id.clone());
        let Some(id) = id else {
            self.close_project_context_menu(cx);
            return;
        };
        self.finish_project_menu(&id, window, cx);
    }

    /// Runs a chosen entry (click or Return) and closes the menu.
    fn finish_project_menu(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.project_menu.take() else {
            return;
        };
        self.composer.update(cx, |composer, cx| {
            composer.set_vertical_passthrough(false, cx)
        });
        match id {
            "new-chat" => self.enter_project(menu.path, true, window, cx),
            "refresh" => self.refresh_sessions(cx),
            "reveal" => palette::reveal(&menu.path),
            "hide" => self.apply_project_hidden(&menu.path, true, cx),
            "show" => self.apply_project_hidden(&menu.path, false, cx),
            _ => {}
        }
        cx.notify();
    }

    /// Backdrop click and Esc: drop the menu and give the arrows back to the
    /// composer.
    fn close_project_context_menu(&mut self, cx: &mut Context<Self>) {
        self.project_menu = None;
        self.composer.update(cx, |composer, cx| {
            composer.set_vertical_passthrough(false, cx)
        });
        cx.notify();
    }

    /// Right-click or the hover ⋯ on a session row: the row's own menu,
    /// where the mouse already is.
    fn open_session_context_menu(
        &mut self,
        event: &MouseDownEvent,
        file: PathBuf,
        cwd: PathBuf,
        backend: Backend,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One context menu at a time — both draw under the same id.
        self.project_menu = None;
        let viewport = window.viewport_size();
        // The panel is 210 wide and about 180 tall for its six entries.
        let position = gpui::point(
            event.position.x.min(viewport.width - px(220.)).max(px(8.)),
            event.position.y.min(viewport.height - px(190.)).max(px(8.)),
        );
        self.session_menu = Some(SessionMenu {
            file,
            cwd,
            backend,
            position,
            selected: 0,
        });
        // Focus the composer so Return, the arrows and Esc route through the
        // chains that drive the menu, and give it the arrows outright so the
        // caret cannot swallow them.
        self.focus_composer(window, cx);
        self.composer.update(cx, |composer, cx| {
            composer.set_vertical_passthrough(true, cx)
        });
        cx.notify();
    }

    /// The menu itself, over the backdrop that closes it on any click.
    pub(super) fn session_context_menu_overlay(
        &self,
        menu: &SessionMenu,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let items = self.session_menu_items_for(menu);
        shell::context_menu(
            theme,
            menu.position,
            &items,
            menu.selected,
            cx,
            |view: &mut AppView, id: &str, window, cx| view.finish_session_menu(id, window, cx),
            |view: &mut AppView, _: &ClickEvent, _window, cx| view.close_session_context_menu(cx),
        )
    }

    /// Every visible session in sidebar display order — `(project, file)`
    /// pairs, pinned first within each grouping exactly as the rows
    /// render. The list the hide hand-over picks its neighbour from:
    /// collapsed folders and the preview fold still contribute their
    /// sessions, so the replacement is the nearest *visible* (not
    /// hidden) session, even when its row is not on screen.
    fn ordered_visible_sessions(&self) -> Vec<(PathBuf, PathBuf)> {
        match self.state.settings.sidebar_grouping {
            SidebarGrouping::Workspace => self
                .state
                .groups
                .iter()
                .flat_map(|group| {
                    let mut sessions = group.sessions.clone();
                    sessions.sort_by_key(|session| !self.state.is_pinned(&session.file));
                    sessions
                        .into_iter()
                        .map(move |session| (group.path.clone(), session.file))
                })
                .collect(),
            SidebarGrouping::Time => time_sections(
                &self.state.groups,
                &|file| self.state.is_pinned(file),
                SystemTime::now(),
            )
            .into_iter()
            .flat_map(|section| {
                section
                    .sessions
                    .into_iter()
                    .map(|(cwd, session)| (cwd, session.file))
            })
            .collect(),
        }
    }

    /// The open menu's entries from the live state — the same facts the
    /// pure builder needs, gathered here.
    pub(super) fn session_menu_items_for(&self, menu: &SessionMenu) -> Vec<shell::MenuItem> {
        session_menu_items(&SessionMenuFacts {
            backend: menu.backend,
            is_open: self.state.session_file.as_ref() == Some(&menu.file),
            busy: self.state.busy,
            pinned: self.state.is_pinned(&menu.file),
            file_exists: menu.file.exists(),
        })
    }

    /// Return in the composer runs the highlighted entry.
    pub(super) fn run_selected_session_menu_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.session_menu.as_ref().and_then(|menu| {
            self.session_menu_items_for(menu)
                .get(menu.selected)
                .map(|item| item.id.clone())
        });
        let Some(id) = id else {
            self.close_session_context_menu(cx);
            return;
        };
        self.finish_session_menu(&id, window, cx);
    }

    /// Runs a chosen entry (click or Return) and closes the menu. A disabled
    /// entry never runs and never closes — its hint says why.
    fn finish_session_menu(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let enabled = self.session_menu.as_ref().is_some_and(|menu| {
            self.session_menu_items_for(menu)
                .iter()
                .any(|item| item.id == id && item.enabled)
        });
        if !enabled {
            return;
        }
        let Some(menu) = self.session_menu.take() else {
            return;
        };
        self.composer.update(cx, |composer, cx| {
            composer.set_vertical_passthrough(false, cx)
        });
        match id {
            "open" => self.select_session(menu.cwd, menu.file, window, cx),
            "rename" => self.rename_session_row(menu, window, cx),
            "pin" => {
                let pinned = self.state.toggle_pin(&menu.file);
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
            "copy-path" => cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                menu.file.display().to_string(),
            )),
            "reveal" => palette::reveal(&menu.file),
            "hide" => {
                // Hiding the open chat hands over before its row drops:
                // the nearest visible neighbour takes over (a cross-
                // project one switches project with it, as a row click
                // would), else a fresh chat in its project — never a
                // hidden chat left on screen. Switching away suspends a
                // running turn into its slot, exactly as a row click
                // does, so hiding a busy chat loses no work.
                let was_open = self.state.session_file.as_ref() == Some(&menu.file);
                let replacement = was_open.then(|| {
                    replacement_after_hiding(
                        &self.ordered_visible_sessions(),
                        &menu.file,
                        &|file| self.state.settings.is_session_hidden(file),
                    )
                });
                self.state.settings.hide_session(&menu.file);
                self.state.save_settings();
                self.refresh_sessions(cx);
                match replacement.flatten() {
                    Some((cwd, file)) => self.select_session(cwd, file, window, cx),
                    None if was_open => self.enter_project(menu.cwd.clone(), true, window, cx),
                    None => {}
                }
                // Its tab closes with its row (after the hand-over, so
                // the switch has backfilled the tab's file): the title
                // lookup reads the filtered groups, and a lingering tab
                // would rename itself "Untitled chat".
                self.state.close_tab_for_file(&menu.file);
                self.sidebar_notice(
                    "Hidden from the sidebar — Settings → Sessions brings it back.",
                    cx,
                );
            }
            _ => {}
        }
        cx.notify();
    }

    /// pi renames the chat its child has bound: another row opens first and
    /// only then asks; the open row asks directly. A failed open has already
    /// reported why, and the dialog never targets a different chat.
    fn rename_session_row(
        &mut self,
        menu: SessionMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.session_file.as_ref() == Some(&menu.file) {
            self.open_dialog(DialogKind::Rename, window, cx);
            return;
        }
        self.select_session(menu.cwd, menu.file.clone(), window, cx);
        if self.state.session_file.as_ref() == Some(&menu.file) {
            self.open_dialog(DialogKind::Rename, window, cx);
        }
    }

    /// Backdrop click and Esc: drop the menu and give the arrows back to the
    /// composer.
    fn close_session_context_menu(&mut self, cx: &mut Context<Self>) {
        self.session_menu = None;
        self.composer.update(cx, |composer, cx| {
            composer.set_vertical_passthrough(false, cx)
        });
        cx.notify();
    }

    fn show_older_projects(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_old_projects = true;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(items: &[shell::MenuItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    #[test]
    fn the_project_menu_offers_hide_or_show_but_neither_both() {
        let visible = project_menu_items(false);
        assert_eq!(ids(&visible), ["new-chat", "refresh", "reveal", "hide"]);
        assert!(visible[3].separator_before, "the action is separated");
        // Hiding changes no file, so it is not marked destructive.
        assert!(!visible[3].danger);

        let hidden = project_menu_items(true);
        assert_eq!(ids(&hidden), ["new-chat", "refresh", "reveal", "show"]);
        assert_eq!(hidden[3].label, "Show project");
    }

    fn session_facts(
        is_open: bool,
        busy: bool,
        backend: Backend,
        file_exists: bool,
    ) -> SessionMenuFacts {
        SessionMenuFacts {
            backend,
            is_open,
            busy,
            pinned: false,
            file_exists,
        }
    }

    #[test]
    fn the_open_chat_reads_keep_working_and_the_rest_open() {
        let open = session_menu_items(&session_facts(true, false, Backend::Pi, true));
        assert_eq!(open[0].id, "open");
        assert_eq!(open[0].label, "Keep Working");

        let other = session_menu_items(&session_facts(false, false, Backend::Pi, true));
        assert_eq!(other[0].label, "Open");
    }

    #[test]
    fn rename_waits_for_the_turn_and_never_renames_a_command_code_file() {
        let idle = session_menu_items(&session_facts(false, false, Backend::Pi, true));
        let rename = idle.iter().find(|item| item.id == "rename").unwrap();
        assert!(rename.enabled);

        let busy = session_menu_items(&session_facts(false, true, Backend::Pi, true));
        let rename = busy.iter().find(|item| item.id == "rename").unwrap();
        assert!(!rename.enabled);
        assert_eq!(rename.hint.as_deref(), Some("Stop the turn first"));

        let cc = session_menu_items(&session_facts(false, false, Backend::CommandCode, true));
        let rename = cc.iter().find(|item| item.id == "rename").unwrap();
        assert!(!rename.enabled);
        assert_eq!(rename.hint.as_deref(), Some("Command Code file"));
    }

    #[test]
    fn hide_is_offered_on_the_open_chat_and_dead_paths_gate_copy_and_reveal() {
        // The open chat can be hidden: the handler hands over to a
        // neighbour before the row drops (see the replacement tests).
        let open = session_menu_items(&session_facts(true, false, Backend::Pi, true));
        let hide = open.iter().find(|item| item.id == "hide").unwrap();
        assert!(hide.enabled);
        assert_eq!(hide.hint, None);

        let missing = session_menu_items(&session_facts(false, false, Backend::Pi, false));
        for id in ["copy-path", "reveal"] {
            let item = missing.iter().find(|item| item.id == id).unwrap();
            assert!(!item.enabled, "{id} gates on the file existing");
        }
    }

    #[test]
    fn hiding_the_open_chat_hands_over_to_the_nearest_visible_neighbour() {
        let ordered = |files: &[&str]| {
            files
                .iter()
                .map(|file| (PathBuf::from("/tmp/project"), PathBuf::from(file)))
                .collect::<Vec<_>>()
        };
        let nothing_hidden = |_: &Path| false;

        // The session above takes over.
        let list = ordered(&["/tmp/a.jsonl", "/tmp/b.jsonl", "/tmp/c.jsonl"]);
        assert_eq!(
            replacement_after_hiding(&list, Path::new("/tmp/b.jsonl"), &nothing_hidden),
            Some((PathBuf::from("/tmp/project"), PathBuf::from("/tmp/a.jsonl")))
        );

        // At the top of the list there is no session above: the next one
        // below takes over.
        assert_eq!(
            replacement_after_hiding(&list, Path::new("/tmp/a.jsonl"), &nothing_hidden),
            Some((PathBuf::from("/tmp/project"), PathBuf::from("/tmp/b.jsonl")))
        );

        // Hidden neighbours are skipped — above first, then below.
        let above_hidden = |file: &Path| file == Path::new("/tmp/b.jsonl");
        assert_eq!(
            replacement_after_hiding(&list, Path::new("/tmp/c.jsonl"), &above_hidden),
            Some((PathBuf::from("/tmp/project"), PathBuf::from("/tmp/a.jsonl")))
        );
        let both_above_hidden =
            |file: &Path| file == Path::new("/tmp/a.jsonl") || file == Path::new("/tmp/b.jsonl");
        let list = ordered(&[
            "/tmp/a.jsonl",
            "/tmp/b.jsonl",
            "/tmp/c.jsonl",
            "/tmp/d.jsonl",
        ]);
        assert_eq!(
            replacement_after_hiding(&list, Path::new("/tmp/c.jsonl"), &both_above_hidden),
            Some((PathBuf::from("/tmp/project"), PathBuf::from("/tmp/d.jsonl")))
        );
    }

    #[test]
    fn hiding_the_only_visible_chat_has_no_replacement() {
        let ordered = vec![(PathBuf::from("/tmp/project"), PathBuf::from("/tmp/a.jsonl"))];
        let nothing_hidden = |_: &Path| false;
        assert_eq!(
            replacement_after_hiding(&ordered, Path::new("/tmp/a.jsonl"), &nothing_hidden),
            None
        );
        // A target the list does not carry has no neighbours either.
        assert_eq!(
            replacement_after_hiding(&ordered, Path::new("/tmp/elsewhere.jsonl"), &nothing_hidden),
            None
        );
    }

    #[test]
    fn the_grouping_matches_the_reference() {
        let items = session_menu_items(&session_facts(false, false, Backend::Pi, true));
        assert_eq!(
            ids(&items),
            ["open", "rename", "pin", "copy-path", "reveal", "hide"]
        );
        // Open, rename and pin run together; the file actions sit behind one
        // rule — the reference's grouping, not an extra rule.
        assert!(!items[0].separator_before);
        assert!(!items[1].separator_before);
        assert!(!items[2].separator_before);
        assert!(items[3].separator_before);
        assert!(!items[4].separator_before);
        assert!(!items[5].separator_before);

        let mut pinned = session_facts(false, false, Backend::Pi, true);
        pinned.pinned = true;
        assert_eq!(session_menu_items(&pinned)[2].label, "Unpin");
    }
}
