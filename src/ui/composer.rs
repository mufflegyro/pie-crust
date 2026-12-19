//! The message field, its pickers, and the Send/Stop control.

use std::collections::HashMap;

use gpui::{
    App, ClickEvent, Context, Div, Entity, FocusHandle, Focusable, Hsla, IntoElement, MouseButton,
    Render, SharedString, Window, div, prelude::*, px,
};

use crate::app::Picker;
use crate::discovery;
use crate::protocol::{CommandInfo, ModelInfo};
use crate::sessions::{Backend, ProjectGroup};
use crate::storage::{self, ModelChoice};
use gpui_kit::assets::icon;
use gpui_kit::components::picker_row;
use gpui_kit::format;
use gpui_kit::fuzzy;
use gpui_kit::text_input::TextInput;
use gpui_kit::theme::Theme;

use super::{AppView, icon_glyph, shadow};

/// One segment of the context line, sized by its share of the track. Two
/// segments with these grow weights split the track in exact proportion. The
/// weights only mean anything inside a flex row: gpui's default `display` is
/// Block, where a child stretches to the track's width and grow is ignored —
/// which painted the whole line. A fractional width cannot be stated either;
/// gpui's widths are pixels or rems.
fn meter_segment(grow: f32, color: Option<Hsla>) -> Div {
    let mut segment = div().h_full();
    segment.style().flex_grow = Some(grow);
    match color {
        Some(color) => segment.rounded_full().bg(color),
        None => segment,
    }
}

pub struct Composer {
    input: Entity<TextInput>,
}

impl Composer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            input: cx.new(|cx| {
                let mut input = TextInput::new("Do anything", cx);
                // Up/Down on the first/last row belong to prompt-history
                // recall rather than the caret.
                input.set_boundary_passthrough(true);
                input
            }),
        }
    }

    pub(super) fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    /// The current text, untrimmed.
    pub(super) fn text(&self, cx: &App) -> String {
        self.input.read(cx).submit_text()
    }

    /// Whether the composer's own field holds focus — history arrows apply
    /// only there, never in a picker, dialog or settings input.
    pub(super) fn input_is_focused(&self, window: &Window, cx: &App) -> bool {
        window
            .focused(cx)
            .is_some_and(|handle| handle == self.input.read(cx).focus_handle(cx))
    }

    pub(super) fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = text.to_string();
        self.input
            .update(cx, move |input, cx| input.set_text(text, cx));
    }

    /// Puts the chosen command into the field: the typed `/` token becomes
    /// `/name ` with the caret after it, so the next Return sends it and pi
    /// runs it.
    pub(super) fn insert_command(&mut self, name: &str, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();
        if !text.starts_with('/') {
            return;
        }
        let token_end = text.find(char::is_whitespace).unwrap_or(text.len());
        let replacement = format!("/{name} ");
        self.input.update(cx, |input, cx| {
            input.replace_range(0..token_end, &replacement, cx);
        });
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.clear(cx));
    }

    /// The newline half of the Send key swap: Return adds a line when the
    /// settings say Command-Return sends.
    pub(super) fn insert_newline(&mut self, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.insert_newline(cx));
    }

    pub(super) fn set_placeholder(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = text.to_string();
        self.input
            .update(cx, move |input, cx| input.set_placeholder(text, cx));
    }

    /// While a right-click menu owns the arrows, Up/Down leave the caret
    /// entirely and reach the menu, wherever the caret happens to be.
    pub(super) fn set_vertical_passthrough(&mut self, passthrough: bool, cx: &mut Context<Self>) {
        self.input.update(cx, move |input, _| {
            input.set_vertical_passthrough(passthrough)
        });
    }
}

impl Focusable for Composer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl Render for Composer {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // The composer card owns the fill, stroke, and shadow; the input is its
        // first row, the controls are the second.
        div().w_full().child(self.input.clone())
    }
}

impl AppView {
    pub(super) fn composer_panel(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let busy = self.state.busy;
        let aborting = self.state.aborting();
        let has_project = self.state.current_project.is_some();
        let has_text = self.composer_has_text;
        // Attachments alone are a sendable prompt: pi takes `@path` files with
        // no message of their own.
        let can_send = has_project
            && (has_text || !self.attachments.is_empty())
            && !self.state.has_pending_prompt();
        let model_label = self
            .state
            .current_model
            .as_ref()
            .map(|model| model.label())
            .unwrap_or_else(|| "Model".to_string());
        let thinking_label = self
            .state
            .current_thinking
            .clone()
            .unwrap_or_else(|| "Thinking".to_string());

        let controls = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .min_w(px(0.))
            .px(px(10.))
            .pb(px(10.))
            // The `+` opens the file picker: attachments ride the next prompt
            // as `@path` tokens.
            .child(
                div()
                    .id("attach-files")
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.7))
                    .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                        view.pick_attachments(window, cx);
                    }))
                    .child(icon_glyph("add-01", 16., theme.text_placeholder, 24.)),
            )
            .when(has_project, |row| row.child(self.project_chip(theme, cx)))
            .when_some(self.context_meter(theme), |row, (label, color, used)| {
                row.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(div().text_size(px(12.)).text_color(color).child(label))
                        // The line under the count: it wears `w_full`, so it is
                        // exactly as wide as the text above it — the column's
                        // width comes from that text. The track must be a flex
                        // row for the two segments to split it; the filled one
                        // wears the label's own colour, so the bar turns amber
                        // and red exactly when the text does.
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .w_full()
                                .h(px(2.))
                                .rounded_full()
                                .bg(theme.border)
                                .child(meter_segment(used, Some(color)))
                                .child(meter_segment(1. - used, None)),
                        ),
                )
            })
            .child(div().flex_1())
            .child(self.picker_text(
                "model-chip",
                &model_label,
                Picker::Models,
                self.state.can_pick_model(),
                theme.text,
                theme,
                cx,
            ))
            .child(self.picker_text(
                "thinking-chip",
                &thinking_label,
                Picker::Thinking,
                // The levels are model data — from the runtime's last answer
                // or the Command Code catalog — not something a live chat
                // alone provides.
                !self.state.thinking_levels.is_empty(),
                theme.text_muted,
                theme,
                cx,
            ))
            .child(icon_glyph("mic-01", 15., theme.text_placeholder, 24.))
            .child(send_button(busy, aborting, can_send, theme, cx));

        let card = div()
            .w_full()
            .min_w(px(0.))
            .rounded(px(22.))
            .bg(theme.surface)
            .border_1()
            .border_color(theme.composer_stroke)
            .shadow(shadow(theme))
            .flex()
            .flex_col()
            // Dragging files onto the card attaches them, the same as the `+`
            // picker: gpui turns the platform drop into a drag whose value is
            // the dropped paths.
            .on_drop::<gpui::ExternalPaths>(cx.listener(
                |view, paths: &gpui::ExternalPaths, _, cx| {
                    view.attach_files(paths.paths().to_vec(), cx);
                },
            ))
            .child(self.composer.clone())
            .child(controls);

        // `flex_1` + `min_w(0)`, not `w_full`: a percentage width here depends
        // on the content below, and one long model name used to collapse the
        // composer card to zero width, wrapping its text one glyph per line.
        div()
            .w_full()
            .min_w(px(0.))
            .flex_shrink_0()
            .flex()
            .justify_center()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .max_w(px(780.))
                    .px(px(22.))
                    .pt(px(8.))
                    .pb(px(16.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(!self.attachments.is_empty(), |panel| {
                        panel.child(self.attachment_strip(theme, cx))
                    })
                    .when_some(self.queue_strip(theme, cx), |panel, strip| {
                        panel.child(strip)
                    })
                    // The status line pi's footer draws: the extensions'
                    // statuses — the quota gauge for the active model's
                    // platform among them — keyed in order on one muted line.
                    .when_some(self.state.status_line(), |column, line| {
                        column.child(
                            div()
                                .px(px(2.))
                                .text_size(px(11.))
                                .text_color(theme.text_muted)
                                .child(line),
                        )
                    })
                    .child({
                        // The picker is anchored to these bounds, so keep the
                        // composer card's painted rect from the last frame.
                        let card_bounds = self.composer_card.clone();
                        div()
                            .w_full()
                            .on_children_prepainted(move |children, _, _| {
                                if let Some(bounds) = children.first() {
                                    card_bounds.set(Some(*bounds));
                                }
                            })
                            .child(card)
                    }),
            )
    }

    /// Models matching the picker's filter, best first; the original order is
    /// kept for an empty query. Favourites rise to the top.
    pub(super) fn filtered_models<'a>(&'a self, cx: &App) -> Vec<&'a ModelInfo> {
        let query = self.model_filter.read(cx).text();
        let ranked = fuzzy::rank(&query, &self.state.models, |model| {
            format!("{} {} {}", model.name, model.id, model.provider)
        });
        favourites_first(ranked, &self.state.settings.favourite_models)
    }

    /// Thinking levels matching the same filter field, in rank order.
    pub(super) fn filtered_thinking<'a>(&'a self, cx: &App) -> Vec<&'a String> {
        let query = self.model_filter.read(cx).text();
        fuzzy::rank(&query, &self.state.thinking_levels, |level| {
            level.to_string()
        })
    }

    /// The token typed after the leading `/` — the command menu's query.
    /// The composer keeps focus while the menu is open, so the query is read
    /// from the composer itself; there is no filter field.
    fn slash_query(&self, cx: &App) -> String {
        self.composer
            .read(cx)
            .text(cx)
            .strip_prefix('/')
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string()
    }

    /// Commands matching the typed token, in rank order.
    pub(super) fn filtered_commands<'a>(&'a self, cx: &App) -> Vec<&'a CommandInfo> {
        let query = self.slash_query(cx);
        fuzzy::rank(&query, &self.state.commands, |command| command.name.clone())
    }

    /// Opens or closes the `/` command menu as the composer's first token
    /// changes. The composer keeps focus — the menu reads the typed token
    /// itself, so Return, Escape and the arrows keep their usual routes.
    pub(super) fn sync_slash_picker(&mut self, cx: &mut Context<Self>) {
        // A surface with its own input field owns the typing right now.
        if self.palette_open || self.dialog.is_some() || self.project_picker_open {
            return;
        }
        let text = self.composer.read(cx).text(cx);
        let (caret, composing) = {
            let input = self.composer.read(cx).input().read(cx);
            (input.cursor(), input.is_composing())
        };
        let token = if self.state.backend == Backend::Pi && !self.state.commands.is_empty() {
            crate::triggers::slash_token(&text, caret, composing)
        } else {
            None
        };
        match (token, self.state.picker) {
            (Some(_), Picker::None) => {
                self.state.open_picker(Picker::Commands);
                self.picker_selection = 0;
                self.picker_scroll.scroll_to_item(0);
                cx.notify();
            }
            (None, Picker::Commands) => {
                self.state.close_picker();
                cx.notify();
            }
            _ => {}
        }
    }

    pub(super) fn open_picker(
        &mut self,
        picker: Picker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.open_picker(picker);
        // Both pickers keep one keyboard route: the single-line filter holds
        // focus, so Return submits, Escape closes, and Up/Down — which a
        // multi-line composer would swallow for its own cursor — reach the
        // selection.
        let placeholder = match picker {
            Picker::Models => "Filter models…",
            Picker::Thinking => "Filter levels…",
            // The command menu keeps focus in the composer — its query is
            // the typed token — so it never comes through here.
            Picker::Commands | Picker::None => "",
        };
        self.model_filter.update(cx, |input, cx| {
            input.set_placeholder(placeholder, cx);
            input.clear(cx);
        });
        self.picker_query.clear();
        let handle = self.model_filter.read(cx).focus_handle(cx);
        window.focus(&handle);
        self.picker_selection = self.initial_picker_selection(cx);
        self.picker_scroll.scroll_to_item(self.picker_selection);
        cx.notify();
    }

    fn initial_picker_selection(&self, cx: &App) -> usize {
        match self.state.picker {
            Picker::Models => {
                let current = self.state.current_model.as_ref();
                self.filtered_models(cx)
                    .iter()
                    .position(|model| {
                        current.is_some_and(|current| {
                            current.provider == model.provider && current.id == model.id
                        })
                    })
                    .unwrap_or(0)
            }
            Picker::Thinking => self
                .filtered_thinking(cx)
                .iter()
                .position(|level| Some(level.as_str()) == self.state.current_thinking.as_deref())
                .unwrap_or(0),
            // The command menu filters live as the token is typed; the top
            // row is the safest first pick.
            Picker::Commands | Picker::None => 0,
        }
    }

    fn picker_item_count(&self, cx: &App) -> usize {
        match self.state.picker {
            Picker::Models => self.filtered_models(cx).len(),
            Picker::Thinking => self.filtered_thinking(cx).len(),
            Picker::Commands => self.filtered_commands(cx).len(),
            Picker::None => 0,
        }
    }

    fn picker_move(&mut self, delta: i32, cx: &mut Context<Self>) {
        if self.palette_open {
            self.palette_move(delta, cx);
            return;
        }
        if self.state.picker == Picker::None {
            return;
        }
        let count = self.picker_item_count(cx);
        if count == 0 {
            return;
        }
        let next = super::wrap_selection(self.picker_selection, delta, count);
        self.picker_selection = next;
        self.picker_scroll.scroll_to_item(next);
        cx.notify();
    }

    pub(super) fn picker_up(
        &mut self,
        _: &gpui_kit::text_input::Up,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A select prompt owns the arrows while it is up.
        if self.extension_select_move(-1, cx) {
            return;
        }
        // The right-click menus own the arrows while they are open.
        if self.project_menu_move(-1, cx) {
            return;
        }
        if self.session_menu_move(-1, cx) {
            return;
        }
        // …and so does the project switcher.
        if self.project_picker_move(-1, cx) {
            return;
        }
        // No overlay is using the arrows and the composer's field has focus:
        // walk back through the sent prompts instead of moving the caret.
        if !self.modal_open()
            && self.composer.read(cx).input_is_focused(window, cx)
            && self.history_back(cx)
        {
            return;
        }
        self.picker_move(-1, cx);
    }

    pub(super) fn picker_down(
        &mut self,
        _: &gpui_kit::text_input::Down,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.extension_select_move(1, cx) {
            return;
        }
        if self.project_menu_move(1, cx) {
            return;
        }
        if self.session_menu_move(1, cx) {
            return;
        }
        if self.project_picker_move(1, cx) {
            return;
        }
        if !self.modal_open()
            && self.composer.read(cx).input_is_focused(window, cx)
            && self.history_forward(cx)
        {
            return;
        }
        self.picker_move(1, cx);
    }

    /// Moves the right-click menu's selection; false when no menu is open.
    fn project_menu_move(&mut self, delta: i32, cx: &mut Context<Self>) -> bool {
        let Some(menu) = self.project_menu.as_mut() else {
            return false;
        };
        let hidden = self.state.settings.is_project_hidden(&menu.path);
        let count = super::sidebar::project_menu_items(hidden).len();
        menu.selected = super::wrap_selection(menu.selected, delta, count);
        cx.notify();
        true
    }

    /// Moves the session row menu's selection; false when no menu is open.
    fn session_menu_move(&mut self, delta: i32, cx: &mut Context<Self>) -> bool {
        let Some(menu) = self.session_menu.as_ref() else {
            return false;
        };
        let count = self.session_menu_items_for(menu).len();
        let Some(menu) = self.session_menu.as_mut() else {
            return false;
        };
        menu.selected = super::wrap_selection(menu.selected, delta, count);
        cx.notify();
        true
    }

    /// Shows the previous sent prompt; false when there is nothing to show.
    fn history_back(&mut self, cx: &mut Context<Self>) -> bool {
        let draft = self.composer.read(cx).text(cx);
        let Some(text) = self.state.prompt_history.back(&draft).map(str::to_string) else {
            return false;
        };
        self.composer
            .update(cx, |composer, cx| composer.set_text(&text, cx));
        true
    }

    /// Shows the next prompt, or the preserved draft past the newest one.
    fn history_forward(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.state.prompt_history.forward().map(str::to_string) else {
            return false;
        };
        self.composer
            .update(cx, |composer, cx| composer.set_text(&text, cx));
        true
    }

    pub(super) fn close_picker_action(
        &mut self,
        _: &crate::ClosePicker,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An extension question is topmost of all: pi is parked on it,
        // so Esc answers it (cancelled / declined) instead of closing
        // anything beneath it.
        if self.extension_prompt.is_some() {
            self.dismiss_extension_prompt(window, cx);
            return;
        }
        // The cap chooser is modal-topmost: Esc cancels it first.
        if self.cap_chooser_open {
            self.cap_chooser_open = false;
            cx.notify();
            return;
        }
        if self.project_menu.is_some() {
            self.project_menu = None;
            self.composer.update(cx, |composer, cx| {
                composer.set_vertical_passthrough(false, cx)
            });
            cx.notify();
        } else if self.session_menu.is_some() {
            self.session_menu = None;
            self.composer.update(cx, |composer, cx| {
                composer.set_vertical_passthrough(false, cx)
            });
            cx.notify();
        } else if self.grouping_menu_open {
            self.grouping_menu_open = false;
            self.grouping_submenu_open = false;
            cx.notify();
        } else if self.package_popover_open {
            self.package_popover_open = false;
            cx.notify();
        } else if self.pending_backend.is_some() {
            self.pending_backend = None;
            cx.notify();
        } else if self.dialog.is_some() {
            self.close_dialog(window, cx);
        } else if self.palette_open {
            self.close_palette(window, cx);
        } else if self.menu_open {
            self.menu_open = false;
            cx.notify();
        } else if self.state.picker != Picker::None {
            self.close_picker(window, cx);
        } else if self.project_picker_open {
            self.close_project_picker(window, cx);
        } else if self.settings_open {
            self.settings_open = false;
            cx.notify();
        } else if self.review.scope_menu_open {
            self.review.scope_menu_open = false;
            cx.notify();
        } else if self.review.options_menu_open {
            self.review.options_menu_open = false;
            cx.notify();
        } else if self.state.settings.review_maximized {
            // Esc un-maximizes first: the pane returns to its column
            // before a second Esc closes it.
            self.state.settings.review_maximized = false;
            self.state.save_settings();
            cx.notify();
        } else if self.state.settings.review_open {
            // The pane closes last: the picker and the extension prompt
            // have had their turn, and no modal's key is stolen.
            self.close_review(cx);
        }
    }

    /// ⇧⌘M opens the model picker from anywhere that is not another modal.
    /// Pressing it again (or Escape) closes it.
    pub(super) fn show_models_picker(
        &mut self,
        _: &crate::ShowModels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.picker == Picker::Models {
            self.close_picker(window, cx);
            return;
        }
        if self.state.picker == Picker::Thinking {
            self.state.close_picker();
        } else if self.modal_open() || self.state.current_project.is_none() {
            return;
        }
        self.open_picker(Picker::Models, window, cx);
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.close_picker();
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Messages pi is holding for the running turn, shown above the composer.
    /// The attached files, one chip each: the file's name, its folder kept
    /// muted so a same-named file elsewhere is still tellable, and an ×.
    /// The files riding the next prompt, above the card: one row that
    /// scrolls sideways, never wraps. A wrapping row in this column was
    /// measured at a stale width and its height went stale with it — the
    /// third chip pushed the card past the window's bottom edge — while a
    /// single row keeps the composer's height fixed however many files
    /// pile up. (A vertical wheel scrolls it: gpui maps the wheel to the
    /// only scrollable axis.)
    fn attachment_strip(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let mut strip = div()
            .id("attachment-strip")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_row()
            .gap(px(6.))
            .pb(px(2.))
            .overflow_x_scroll();
        for (index, path) in self.attachments.iter().enumerate() {
            // Only the name is drawn: it is the part that identifies the file,
            // and a full path truncates the name itself into illegibility.
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let mut chip = div()
                .id(SharedString::from(format!("attach-{index}")))
                .flex_none()
                .max_w(px(320.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(7.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.surface_hover)
                .px(px(8.))
                .py(px(3.))
                .text_size(px(12.))
                .child(div().min_w(px(0.)).truncate().child(name));
            let remove = index;
            chip = chip.child(
                div()
                    .id(SharedString::from(format!("detach-{index}")))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(theme.text_placeholder)
                    .hover(|style| style.text_color(theme.error))
                    .on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.detach(remove, cx);
                    }))
                    .child("×"),
            );
            strip = strip.child(chip);
        }
        strip
    }

    fn queue_strip(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<Div> {
        if self.state.queue_steering.is_empty() && self.state.queue_follow_up.is_empty() {
            return None;
        }
        let mut strip = div().flex().flex_col().gap(px(3.)).px(px(4.)).pb(px(2.));
        for text in &self.state.queue_steering {
            strip = strip.child(queue_line("arrow-up-01", "Steering", text, theme));
        }
        for text in &self.state.queue_follow_up {
            strip = strip.child(queue_line("clock-01", "Follow-up", text, theme));
        }
        Some(
            strip.child(
                div().flex().justify_end().child(
                    div()
                        .id("queue-clear")
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(theme.text_placeholder)
                        .hover(|style| style.text_color(theme.text))
                        .on_click(cx.listener(Self::clear_queue_clicked))
                        .child("Clear queue"),
                ),
            ),
        )
    }

    fn clear_queue_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.state.clear_queue() {
            self.state.report(error);
        }
        cx.notify();
    }

    /// The context readout: the count as text, its colour, and the fraction of
    /// the window used (clamped to 1.0, since a count can overshoot its own
    /// window). `None` until pi answers `get_session_stats`, the only writer of
    /// these fields — a Command Code chat never has one, so the readout is
    /// pi-only. That is not the plan/credit usage `src/app.rs` declines to draw;
    /// this is the context gauge.
    fn context_meter(&self, theme: &Theme) -> Option<(String, Hsla, f32)> {
        let tokens = self.state.context_tokens?;
        let window = self.state.context_window?;
        if window == 0 {
            return None;
        }
        let used = tokens as f64 / window as f64;
        let color = if used > 0.85 {
            theme.error
        } else if used > 0.60 {
            theme.warning
        } else {
            theme.text_placeholder
        };
        Some((
            format!("{} / {}", format::tokens(tokens), format::tokens(window)),
            color,
            used.clamp(0., 1.) as f32,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn picker_text(
        &self,
        id: &'static str,
        label: &str,
        picker: Picker,
        enabled: bool,
        color: Hsla,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let row = div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(4.))
            .min_w(px(0.))
            // Keep a long model name from crowding out the other chips.
            .max_w(px(220.))
            .py(px(2.))
            .rounded(px(5.))
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(13.))
                    .text_color(if enabled {
                        color
                    } else {
                        theme.text_placeholder
                    })
                    .child(label.to_string()),
            )
            .child(icon(
                "arrow-down-01",
                9.,
                if enabled {
                    color
                } else {
                    theme.text_placeholder
                },
            ));
        let row = if enabled {
            row.cursor_pointer()
                .hover(|style| style.opacity(0.7))
                .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                    view.open_picker(picker, window, cx);
                }))
        } else {
            row
        };
        // The chip's painted bounds anchor its picker the next frame.
        let bounds = match picker {
            Picker::Models => self.model_chip_bounds.clone(),
            Picker::Thinking => self.thinking_chip_bounds.clone(),
            _ => self.composer_card.clone(),
        };
        div()
            .on_children_prepainted(move |children, _, _| {
                if let Some(found) = children.first() {
                    bounds.set(Some(*found));
                }
            })
            .child(row)
            .into_any_element()
    }

    pub(super) fn picker_overlay(
        &self,
        theme: &Theme,
        anchor: Option<gpui::Bounds<gpui::Pixels>>,
        window: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let picker = self.state.picker;
        let title = match picker {
            Picker::Models => "Model",
            Picker::Thinking => "Thinking level",
            Picker::Commands => "Command",
            Picker::None => "",
        };

        let mut list = div()
            .id("picker-list")
            .flex()
            .flex_col()
            .gap(px(1.))
            .max_h(px(if picker == Picker::Models { 330. } else { 380. }))
            .overflow_y_scroll()
            .track_scroll(&self.picker_scroll)
            .p(px(6.));

        match picker {
            Picker::Models => {
                if self.state.models.is_empty() {
                    list = list.child(
                        div()
                            .p(px(10.))
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .child("Loading models…"),
                    );
                }
                let models = self.filtered_models(cx);
                if models.is_empty() && !self.state.models.is_empty() {
                    list = list.child(
                        div()
                            .p(px(10.))
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .child(format!(
                                "No models match “{}”.",
                                self.model_filter.read(cx).text()
                            )),
                    );
                }
                let selection = self.picker_selection.min(models.len().saturating_sub(1));
                for (index, model) in models.into_iter().enumerate() {
                    let current = self.state.current_model.as_ref().is_some_and(|current| {
                        current.provider == model.provider && current.id == model.id
                    });
                    let favourite = self.state.settings.is_favourite(&model.provider, &model.id);
                    let star_model = model.clone();
                    // The mark toggles the favourite without also selecting the
                    // model: the click stops here, never reaching the row.
                    let star = div()
                        .id(SharedString::from(format!(
                            "favourite-{}-{}",
                            model.provider, model.id
                        )))
                        .flex_shrink_0()
                        .px(px(4.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.surface_hover))
                        .child(icon(
                            "bookmark-01",
                            12.,
                            if favourite {
                                theme.accent
                            } else {
                                theme.text_placeholder
                            },
                        ))
                        .on_click(cx.listener(move |view, _: &ClickEvent, _window, cx| {
                            view.state.toggle_favourite(&star_model);
                            view.state.save_settings();
                            cx.stop_propagation();
                            cx.notify();
                        }));
                    let model = model.clone();
                    list = list.child(
                        picker_row(
                            format!("model-{}-{}", model.provider, model.id),
                            model.label(),
                            format!("{}/{}", model.provider, model.id),
                            current,
                            index == selection,
                            theme,
                        )
                        .child(star)
                        .on_click(cx.listener(
                            move |view, _: &ClickEvent, window, cx| {
                                view.request_model(model.clone(), window, cx);
                            },
                        )),
                    );
                }
            }
            Picker::Thinking => {
                if self.state.thinking_levels.is_empty() {
                    list = list.child(
                        div()
                            .p(px(10.))
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .child("Loading levels…"),
                    );
                }
                let levels = self.filtered_thinking(cx);
                if levels.is_empty() && !self.state.thinking_levels.is_empty() {
                    list = list.child(
                        div()
                            .p(px(10.))
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .child(format!(
                                "No levels match “{}”.",
                                self.model_filter.read(cx).text()
                            )),
                    );
                }
                let selection = self.picker_selection.min(levels.len().saturating_sub(1));
                for (index, level) in levels.into_iter().enumerate() {
                    let current = self.state.current_thinking.as_deref() == Some(level.as_str());
                    let level = level.clone();
                    list = list.child(
                        picker_row(
                            format!("level-{level}"),
                            level.clone(),
                            String::new(),
                            current,
                            index == selection,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |view, _: &ClickEvent, window, cx| {
                                view.state.choose_thinking(&level);
                                view.state.save_settings();
                                view.focus_composer(window, cx);
                                cx.notify();
                            },
                        )),
                    );
                }
            }
            Picker::Commands => {
                let commands = self.filtered_commands(cx);
                if commands.is_empty() {
                    let query = self.slash_query(cx);
                    let hint = if self.state.commands.is_empty() {
                        "No commands yet — open a chat first.".to_string()
                    } else if query.is_empty() {
                        "No commands.".to_string()
                    } else {
                        format!("No commands match \u{201c}{query}\u{201d}.")
                    };
                    list = list.child(
                        div()
                            .p(px(10.))
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .child(hint),
                    );
                }
                let selection = self.picker_selection.min(commands.len().saturating_sub(1));
                for (index, command) in commands.into_iter().enumerate() {
                    let name = command.name.clone();
                    list = list.child(
                        picker_row(
                            format!("command-{name}"),
                            format!("/{name}"),
                            command.description.clone(),
                            false,
                            index == selection,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |view, _: &ClickEvent, window, cx| {
                                view.composer
                                    .update(cx, |composer, cx| composer.insert_command(&name, cx));
                                view.state.close_picker();
                                view.focus_composer(window, cx);
                                cx.notify();
                            },
                        )),
                    );
                }
            }
            Picker::None => {}
        }

        let panel = div()
            .id("picker-panel")
            .w(px(460.))
            .max_h(px(480.))
            .flex()
            .flex_col()
            .rounded(px(12.))
            .bg(theme.surface)
            .border_1()
            .border_color(theme.popover_border)
            .shadow(shadow(theme))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(40.))
                    .px(px(14.))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .id("picker-close")
                            .px(px(6.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_size(px(15.))
                            .text_color(theme.text_muted)
                            .hover(|style| style.text_color(theme.text))
                            .on_click(cx.listener(Self::close_picker_clicked))
                            .child("×"),
                    ),
            )
            // The filter field is shared by the model and level pickers: it
            // is what holds focus while they are open, giving
            // Return/Escape/Up/Down a route even though the composer itself
            // is multi-line. The command menu keeps focus in the composer —
            // its query is the typed token — so it shows no filter.
            .when(picker != Picker::Commands, |panel| {
                panel.child(
                    div().w_full().px(px(8.)).pt(px(9.)).pb(px(3.)).child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .rounded(px(7.))
                            .bg(theme.sidebar)
                            .border_1()
                            .border_color(theme.popover_border)
                            .child(self.model_filter.clone()),
                    ),
                )
            })
            .child(list);

        // A popover resting just above the composer card, flush with the
        // chip that opened it: the model and thinking chips sit at the
        // card's right, so the panel's right edge rides their right edge.
        // The slash menu is typed in the composer, not clicked, and keeps
        // the card's right edge.
        let trigger = match self.state.picker {
            Picker::Models => self.model_chip_bounds.get(),
            Picker::Thinking => self.thinking_chip_bounds.get(),
            _ => None,
        };
        let panel = if let Some(card) = anchor {
            let bottom = (window.height - card.top() + px(8.)).max(px(0.));
            let max_h = (card.top() - px(16.)).clamp(px(220.), px(480.));
            let width = px(460.);
            let anchor_right = trigger.map_or_else(|| card.right(), |chip| chip.right());
            let left = (anchor_right - width)
                .min(window.width - width - px(8.))
                .max(px(8.));
            panel.absolute().left(left).bottom(bottom).max_h(max_h)
        } else {
            panel
        };

        // No backdrop tint: the window behind a picker stays as the reader
        // left it — the panel's own border carries the edge.
        gpui_kit::shell::backdrop("picker-backdrop")
            .on_click(cx.listener(Self::close_picker_clicked))
            .child(panel)
    }

    fn close_picker_clicked(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_picker(window, cx);
    }

    /// The working-folder pill in the controls row, sized to its name.
    /// Clicking it opens the project switcher: the sidebar's folders,
    /// filterable, plus New project.
    fn project_chip(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let name = self
            .state
            .current_project
            .as_ref()
            .map(|path| discovery::project_name(path))
            .unwrap_or_default();
        let chip = div()
            .id("project-chip")
            .max_w(px(260.))
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(9.))
            .py(px(5.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .cursor_pointer()
            .hover(|style| style.bg(theme.surface_hover))
            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                view.toggle_project_picker(window, cx);
            }))
            .child(icon("folder-02", 12., theme.text_muted))
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(12.))
                    .text_color(theme.text)
                    .child(name),
            )
            .child(icon("arrow-down-01", 9., theme.text_placeholder));
        // The chip's painted bounds anchor the switcher above it.
        let bounds = self.project_chip_bounds.clone();
        div()
            .on_children_prepainted(move |children, _, _| {
                if let Some(found) = children.first() {
                    bounds.set(Some(*found));
                }
            })
            .child(chip)
    }

    /// Opens (or closes) the switcher, taking the overlay slot the way the
    /// palette does: one overlay at a time, the filter field focused.
    fn toggle_project_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.project_picker_open {
            self.close_project_picker(window, cx);
            return;
        }
        self.state.close_picker();
        self.dialog = None;
        self.menu_open = false;
        self.palette_open = false;
        self.settings_open = false;
        self.project_menu = None;
        self.session_menu = None;
        self.project_picker_open = true;
        self.project_picker_selection = 0;
        self.project_filter.update(cx, |input, cx| input.clear(cx));
        self.project_picker_scroll.scroll_to_item(0);
        let handle = self.project_filter.read(cx).focus_handle(cx);
        window.focus(&handle);
        cx.notify();
    }

    fn close_project_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.project_picker_open = false;
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// The folders the switcher lists: the sidebar's own groups, fuzzy
    /// matched on name and path, so hidden projects are already excluded.
    pub(super) fn filtered_projects<'a>(&'a self, cx: &App) -> Vec<&'a ProjectGroup> {
        let query = self.project_filter.read(cx).text();
        fuzzy::rank(&query, &self.state.groups, |group| {
            format!("{} {}", group.name, group.path.display())
        })
    }

    /// Moves the switcher's selection; false when it is not open.
    fn project_picker_move(&mut self, delta: i32, cx: &mut Context<Self>) -> bool {
        if !self.project_picker_open {
            return false;
        }
        // The rows are the folders, plus the always-present New project.
        let count = self.filtered_projects(cx).len() + 1;
        let next = super::wrap_selection(self.project_picker_selection, delta, count);
        self.project_picker_selection = next;
        self.project_picker_scroll.scroll_to_item(next);
        cx.notify();
        true
    }

    /// Return in the filter field: switch to the highlighted folder, or open
    /// the folder picker for New project.
    pub(super) fn run_project_picker_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.project_picker_selection;
        self.run_project_picker_index(index, window, cx);
    }

    /// Runs one row by position — the keyboard path and the clicked row share
    /// it, so the index always means the same filtered list.
    fn run_project_picker_index(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = {
            let projects = self.filtered_projects(cx);
            projects.get(index).map(|group| group.path.clone())
        };
        self.close_project_picker(window, cx);
        match path {
            Some(path) => self.enter_project(path, false, window, cx),
            None => self.pick_folder(window, false, cx),
        }
    }

    /// The switcher itself: the filter field, the folders, and New project —
    /// anchored above the chip.
    pub(super) fn project_picker_overlay(
        &self,
        theme: &Theme,
        anchor: Option<gpui::Bounds<gpui::Pixels>>,
        window: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let query = self.project_filter.read(cx).text();
        let projects = self.filtered_projects(cx);
        let selection = self.project_picker_selection;

        let mut list = div()
            .id("project-picker-list")
            .flex()
            .flex_col()
            .gap(px(1.))
            .max_h(px(340.))
            .overflow_y_scroll()
            .track_scroll(&self.project_picker_scroll)
            .p(px(6.));

        if projects.is_empty() && !query.trim().is_empty() {
            list = list.child(
                div()
                    .p(px(10.))
                    .text_size(px(12.))
                    .text_color(theme.text_muted)
                    .child(format!("No projects match “{}”.", query.trim())),
            );
        }

        for (index, group) in projects.iter().enumerate() {
            let current = self.state.current_project.as_ref() == Some(&group.path);
            list = list.child(
                picker_row(
                    format!("project-{}", group.path.display()),
                    group.name.clone(),
                    if group.sessions.is_empty() {
                        String::new()
                    } else {
                        group.sessions.len().to_string()
                    },
                    current,
                    index == selection,
                    theme,
                )
                .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                    view.run_project_picker_index(index, window, cx);
                })),
            );
        }

        // New project is always the last row, with a separator above it.
        let new_index = projects.len();
        if !projects.is_empty() {
            list = list.child(div().h(px(1.)).mx(px(8.)).my(px(3.)).bg(theme.border));
        }
        list = list.child(
            div()
                .id("project-picker-new")
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(32.))
                .px(px(8.))
                .rounded(px(7.))
                .text_size(px(13.))
                .text_color(theme.text)
                .when(new_index == selection, |row| row.bg(theme.surface_hover))
                .cursor_pointer()
                .hover(|style| style.bg(theme.surface_hover))
                .on_click(cx.listener(move |view, _: &ClickEvent, window, cx| {
                    view.run_project_picker_index(new_index, window, cx);
                }))
                .child(icon("add-01", 13., theme.text_muted))
                .child(div().child("New project")),
        );

        let panel = div()
            .id("project-picker-panel")
            .w(px(320.))
            .flex()
            .flex_col()
            .rounded(px(12.))
            .bg(theme.surface)
            .border_1()
            .border_color(theme.popover_border)
            .shadow(shadow(theme))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .h(px(40.))
                    .px(px(14.))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("Projects"),
                    )
                    .child(
                        div()
                            .id("project-picker-close")
                            .px(px(6.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_size(px(15.))
                            .text_color(theme.text_muted)
                            .hover(|style| style.text_color(theme.text))
                            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                                view.close_project_picker(window, cx);
                            }))
                            .child("×"),
                    ),
            )
            .child(
                div().w_full().px(px(8.)).pt(px(9.)).pb(px(3.)).child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .rounded(px(7.))
                        .border_1()
                        .border_color(theme.popover_border)
                        .bg(theme.sidebar)
                        .child(div().pl(px(8.)).flex().items_center().child(icon(
                            "search-01",
                            13.,
                            theme.text_placeholder,
                        )))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(self.project_filter.clone()),
                        ),
                ),
            )
            .child(list);

        let panel = if let Some(card) = anchor {
            // Just above the composer card, flush with the folder chip that
            // opened it (and clamped to the window).
            let width = px(320.);
            let chip_left = self
                .project_chip_bounds
                .get()
                .map_or(card.left() + px(10.), |chip| chip.left());
            let left = chip_left.min(window.width - width - px(8.)).max(px(8.));
            let bottom = (window.height - card.top() + px(8.)).max(px(0.));
            let max_h = (card.top() - px(16.)).clamp(px(220.), px(440.));
            panel.absolute().left(left).bottom(bottom).max_h(max_h)
        } else {
            panel.absolute().left(px(24.)).bottom(px(140.))
        };

        // No backdrop tint: the picker floats over the undimmed chat.
        gpui_kit::shell::backdrop("project-picker-backdrop")
            .on_click(cx.listener(|view, _: &ClickEvent, window, cx| {
                view.close_project_picker(window, cx);
            }))
            .child(panel)
    }
}

/// The stop button's red: the diff's deletion red, verbatim, so the
/// two stay the same colour in both palettes.
fn stop_background(theme: &Theme) -> Hsla {
    theme.diff_del_text
}

fn send_button(
    busy: bool,
    aborting: bool,
    can_send: bool,
    theme: &Theme,
    cx: &mut Context<AppView>,
) -> gpui::Stateful<Div> {
    let enabled = busy || can_send;
    let stop_bg = stop_background(theme);
    div()
        .id("send-stop")
        .flex()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded_full()
        .opacity(if aborting { 0.6 } else { 1.0 })
        .bg(if busy {
            stop_bg
        } else if enabled {
            theme.accent
        } else {
            theme.accent.opacity(0.4)
        })
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(|style| style.opacity(0.85))
                .on_click(cx.listener(AppView::send_or_stop))
        })
        .child(icon(
            if busy { "stop" } else { "arrow-up-01" },
            if busy { 10. } else { 13. },
            theme.background,
        ))
}

/// One queued message: what kind it is, then the text on one line.
fn queue_line(kind_icon: &'static str, kind: &'static str, text: &str, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(7.))
        .min_w(px(0.))
        .child(icon(kind_icon, 11., theme.text_muted))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(11.))
                .text_color(theme.text_muted)
                .child(kind),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_size(px(12.))
                .text_color(theme.text)
                .child(text.to_string()),
        )
}

/// Favourites first, each group keeping its incoming order.
fn favourites_first<'a>(
    models: Vec<&'a ModelInfo>,
    favourites: &HashMap<String, ModelChoice>,
) -> Vec<&'a ModelInfo> {
    if favourites.is_empty() {
        return models;
    }
    let (top, rest): (Vec<&'a ModelInfo>, Vec<&'a ModelInfo>) =
        models.into_iter().partition(|model| {
            favourites.contains_key(&storage::model_key(&model.provider, &model.id))
        });
    let mut ordered = top;
    ordered.extend(rest);
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str) -> ModelInfo {
        ModelInfo {
            provider: provider.to_string(),
            id: id.to_string(),
            name: id.to_string(),
        }
    }

    fn favourite(provider: &'static str, id: &'static str) -> ModelChoice {
        ModelChoice {
            provider: provider.to_string(),
            id: id.to_string(),
            name: id.to_string(),
        }
    }

    #[test]
    fn favourites_rise_to_the_top_and_each_group_keeps_its_order() {
        let a = model("opencode-go", "a");
        let b = model("command-code", "b");
        let c = model("splash", "c");
        let d = model("ink", "d");
        let all = vec![&a, &b, &c, &d];

        // No favourites: the order is untouched.
        let ordered = favourites_first(all.clone(), &HashMap::new());
        assert_eq!(ordered, vec![&a, &b, &c, &d]);

        let mut favourites = HashMap::new();
        favourites.insert(storage::model_key("splash", "c"), favourite("splash", "c"));
        favourites.insert(storage::model_key("ink", "d"), favourite("ink", "d"));

        // c and d rise to the front, each group keeping its incoming order.
        let ordered = favourites_first(all, &favourites);
        assert_eq!(ordered, vec![&c, &d, &a, &b]);
    }

    #[test]
    fn stop_background_is_the_diff_deletion_red_in_both_palettes() {
        let light = gpui_kit::theme::light();
        assert_eq!(stop_background(&light), light.diff_del_text);
        let dark = gpui_kit::theme::dark();
        assert_eq!(stop_background(&dark), dark.diff_del_text);
    }
}
