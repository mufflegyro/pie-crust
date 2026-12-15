//! The command palette (⇧⌘P) and the small prompt sheet it shares with the
//! menu.

use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, Focusable, MouseButton, Styled, Window, div,
    prelude::*, px,
};

use crate::palette;
use gpui_kit::shell;
use gpui_kit::text_input::TextInput;
use gpui_kit::theme::Theme;

use super::{AppView, Dialog, DialogKind, shadow};

impl AppView {
    /// Every item the palette can show right now, unfiltered.
    fn palette_items(&self) -> Vec<palette::Item> {
        palette::items(&self.state, SystemTime::now())
    }

    /// The items matching the current query, best first. Built once per
    /// query, not once per frame: a render between keystrokes reuses the last
    /// list instead of rebuilding and re-ranking every command, session and
    /// project again, and the short TTL lets the list catch up with sessions
    /// and pins that change while the palette stays open.
    pub(super) fn filtered_palette_items(&self) -> std::rc::Rc<Vec<palette::Item>> {
        const TTL: std::time::Duration = std::time::Duration::from_millis(750);
        let mut cache = self.palette_items_cache.borrow_mut();
        if let Some((built, query, items)) = cache.as_ref()
            && *query == self.palette_query
            && built.elapsed() < TTL
        {
            return items.clone();
        }
        let all = self.palette_items();
        let ranked: Vec<palette::Item> = palette::filter(all.as_slice(), &self.palette_query)
            .into_iter()
            .cloned()
            .collect();
        let items = std::rc::Rc::new(ranked);
        *cache = Some((Instant::now(), self.palette_query.clone(), items.clone()));
        items
    }

    pub(super) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu_open = false;
        self.package_popover_open = false;
        self.state.close_picker();
        self.dialog = None;
        // A fresh session list: whatever the last open cached is gone.
        self.palette_items_cache.borrow_mut().take();
        self.palette_open = true;
        self.palette_query.clear();
        self.palette_selection = 0;
        self.palette_scroll.scroll_to_item(0);
        self.palette_filter.update(cx, |input, cx| input.clear(cx));
        let handle = self.palette_filter.read(cx).focus_handle(cx);
        window.focus(&handle);
        cx.notify();
    }

    pub(super) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.palette_open {
            return;
        }
        self.palette_open = false;
        self.palette_query.clear();
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn palette_move(&mut self, delta: i32, cx: &mut Context<Self>) {
        let count = self.filtered_palette_items().len();
        if count == 0 {
            return;
        }
        let next = super::wrap_selection(self.palette_selection, delta, count);
        self.palette_selection = next;
        self.palette_scroll.scroll_to_item(next);
        cx.notify();
    }

    pub(super) fn run_palette_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.filtered_palette_items();
        let index = self.palette_selection.min(items.len().saturating_sub(1));
        let Some(item) = items.get(index) else {
            return;
        };
        let id = item.id.clone();
        self.palette_open = false;
        self.palette_query.clear();
        self.run_palette_id(&id, window, cx);
        cx.notify();
    }

    /// Turns an item id back into an action. Ids are namespaced by the palette
    /// model: `cmd:`, `session:` and `project:`.
    pub(super) fn run_palette_id(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.palette_query.clear();
        if let Some(rest) = id.strip_prefix("cmd:") {
            if let Some(command) = palette::Command::from_id(rest) {
                self.run_command(command, window, cx);
            }
        } else if let Some(rest) = id.strip_prefix("session:") {
            let file = PathBuf::from(rest);
            if let Some(cwd) = self.state.session_cwd(&file) {
                self.select_session(cwd, file, window, cx);
            }
        } else if let Some(rest) = id.strip_prefix("project:") {
            self.enter_project(PathBuf::from(rest), false, window, cx);
        }
        if self.dialog.is_none() {
            self.focus_composer(window, cx);
        }
    }

    fn run_command(
        &mut self,
        command: palette::Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            palette::Command::NewChat => self.begin_new_chat(window, cx),
            palette::Command::OpenFolder => self.pick_folder(window, false, cx),
            palette::Command::RefreshSessions => self.refresh_sessions(cx),
            palette::Command::RenameSession => {
                self.open_dialog(DialogKind::Rename, window, cx);
            }
            palette::Command::TogglePin => {
                if let Some(file) = self.state.session_file.clone() {
                    let pinned = self.state.toggle_pin(&file);
                    self.state.save_settings();
                    self.refresh_sessions(cx);
                    let message = if pinned {
                        "Pinned this chat."
                    } else {
                        "Unpinned this chat."
                    };
                    self.sidebar_notice(message, cx);
                }
            }
            palette::Command::Compact => {
                if let Err(error) = self.state.compact(None) {
                    self.state.report(error);
                }
            }
            palette::Command::CompactWithInstructions => {
                self.open_dialog(DialogKind::CompactInstructions, window, cx);
            }
            palette::Command::CopyLastResponse => {
                if let Some(text) = self.state.last_assistant_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                }
            }
            palette::Command::RevealProject => {
                if let Some(project) = self.state.current_project.clone() {
                    reveal(&project);
                }
            }
            palette::Command::RevealSession => {
                if let Some(file) = self.state.session_file.clone() {
                    reveal(&file);
                }
            }
            palette::Command::ExportSession => self.export_session(cx),
            palette::Command::ToggleSidebar => {
                self.sidebar_visible = !self.sidebar_visible;
            }
            palette::Command::ToggleCommandCodeAdapter => {
                self.toggle_command_code_adapter(cx);
            }
            palette::Command::ShowProject => {
                if let Some(project) = self.state.current_project.clone() {
                    self.apply_project_hidden(&project, false, cx);
                }
            }
            palette::Command::ToggleReview => self.toggle_review(cx),
            palette::Command::Settings => {
                self.open_settings(cx);
            }
            palette::Command::Quit => cx.quit(),
        }
    }

    pub(super) fn open_dialog(
        &mut self,
        kind: DialogKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette_open = false;
        self.menu_open = false;
        self.state.close_picker();
        let (placeholder, initial) = match kind {
            DialogKind::Rename => (
                "Session name",
                self.state.session_name.clone().unwrap_or_default(),
            ),
            DialogKind::CompactInstructions => ("What should the summary keep?", String::new()),
        };
        let input = cx.new(move |cx| {
            let mut input = TextInput::single_line(placeholder, cx);
            if !initial.is_empty() {
                input.set_text(initial, cx);
            }
            input
        });
        let handle = input.read(cx).focus_handle(cx);
        self.dialog = Some(Dialog { kind, input });
        window.focus(&handle);
        cx.notify();
    }

    pub(super) fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.focus_composer(window, cx);
            cx.notify();
        }
    }

    /// Applies the dialog's text: a session name, or compaction instructions.
    pub(super) fn commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        let text = dialog.input.read(cx).text().to_string();
        let result = match dialog.kind {
            DialogKind::Rename => self.state.set_session_name(&text),
            DialogKind::CompactInstructions => self.state.compact(Some(&text)),
        };
        if let Err(error) = result {
            self.state.report(error);
        }
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn palette_overlay(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let items = self.filtered_palette_items();
        gpui_kit::palette::overlay(
            theme,
            gpui_kit::palette::Palette {
                input: self.palette_filter.clone(),
                query: &self.palette_query,
                items: items.iter().collect(),
                selection: self.palette_selection,
                scroll: &self.palette_scroll,
            },
            cx,
            |view, id, window, cx| view.run_palette_id(id, window, cx),
            |view, _, window, cx| view.close_palette(window, cx),
        )
    }

    pub(super) fn dialog_overlay(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(dialog) = self.dialog.as_ref() else {
            return div().into_any_element();
        };
        let (title, hint, action) = match dialog.kind {
            DialogKind::Rename => (
                "Rename session",
                "pi keeps the name in its own session file.",
                "Rename",
            ),
            DialogKind::CompactInstructions => (
                "Compact with instructions",
                "Tell pi what the summary has to keep.",
                "Compact",
            ),
        };

        let (cancel, confirm) = super::dialog_buttons(
            cx,
            theme,
            "dialog",
            action,
            super::ConfirmTone::Primary,
            |view: &mut AppView, _: &ClickEvent, window, cx| view.close_dialog(window, cx),
            |view: &mut AppView, _: &ClickEvent, window, cx| view.commit_dialog(window, cx),
        );

        let panel = div()
            .id("dialog-panel")
            .w(px(440.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .p(px(18.))
            .rounded(px(12.))
            .bg(theme.surface)
            .border_1()
            .border_color(theme.border)
            .shadow(shadow(theme))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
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
                    .child(hint),
            )
            .child(
                div()
                    .w_full()
                    .rounded(px(8.))
                    .bg(theme.sidebar)
                    .border_1()
                    .border_color(theme.border)
                    .px(px(10.))
                    .py(px(7.))
                    .child(dialog.input.clone()),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(cancel)
                    .child(confirm),
            );

        shell::backdrop("dialog-backdrop")
            .bg(shell::backdrop_tint())
            .on_click(
                cx.listener(|view: &mut AppView, _: &ClickEvent, window, cx| {
                    view.close_dialog(window, cx)
                }),
            )
            .child(panel)
            .into_any_element()
    }

    /// Exports the open session as Markdown to Downloads: the whole history,
    /// a file that is never overwritten, and a notice naming what was
    /// written. A live pi chat reads through get_messages — its file may
    /// still be catching up — and everything else reads the file directly.
    /// The read, the render and the write all run off the UI thread.
    pub(super) fn export_session(&mut self, cx: &mut Context<Self>) {
        let Some(file) = self.state.session_file.clone() else {
            return;
        };
        let name = self.state.session_name.clone();
        let fallback = file
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "session".to_string());
        let live_pi =
            self.state.backend == crate::sessions::Backend::Pi && self.state.has_live_session();

        if live_pi {
            let receiver = self.state.begin_export_capture();
            cx.spawn(async move |this, cx| {
                let received = cx
                    .background_executor()
                    .spawn(async move {
                        receiver
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .ok()
                    })
                    .await;
                let messages = match received {
                    Some(messages) if !messages.is_empty() => messages,
                    // Timed out or empty: the file holds the same messages
                    // the preview reads, so fall back to it.
                    _ => crate::sessions::all_messages(&file),
                };
                let written = cx
                    .background_executor()
                    .spawn(async move {
                        crate::export::export_messages(name.as_deref(), &fallback, &messages)
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.state.cancel_export_capture();
                    view.finish_export(written, cx);
                });
            })
            .detach();
        } else {
            cx.spawn(async move |this, cx| {
                let written = cx
                    .background_executor()
                    .spawn(async move {
                        let messages = crate::sessions::all_messages(&file);
                        crate::export::export_messages(name.as_deref(), &fallback, &messages)
                    })
                    .await;
                let _ = this.update(cx, |view, cx| view.finish_export(written, cx));
            })
            .detach();
        }
    }

    /// Reports a finished export: the path in a notice, revealed in Finder,
    /// or the failure.
    fn finish_export(&mut self, written: std::io::Result<PathBuf>, cx: &mut Context<Self>) {
        match written {
            Ok(path) => {
                self.sidebar_notice(format!("Exported to {}", path.display()), cx);
                reveal(&path);
            }
            Err(error) => self.state.report(format!("Could not export: {error}")),
        }
        cx.notify();
    }
}

/// Shows a path in Finder; the app never opens or edits it.
pub(super) fn reveal(path: &Path) {
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
}
