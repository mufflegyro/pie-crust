//! Interactive extension questions (`ui.select`/`ui.confirm`/`ui.input`).
//!
//! Pi parks on the pending request until exactly one
//! `extension_ui_response` answers its id — an unanswered request hangs the
//! turn, so this module's one rule is that every dismissal path answers.
//! The view presents one question at a time from `AppState`'s pending queue;
//! kinds the window cannot render never reach here (they are declined in
//! `AppState`), and `editor` is declined there too.
//!
//! The shapes reuse what the window already has: the rename dialog's sheet
//! for `input`, the backend-switch confirm's buttons for `confirm`, and the
//! pickers' rows for `select`.

use gpui::{
    AnyElement, ClickEvent, Context, Focusable, ScrollHandle, Styled, Window, div, prelude::*, px,
};
use gpui_kit::components::picker_row;
use gpui_kit::shell;
use gpui_kit::text_input::TextInput;
use gpui_kit::theme::Theme;

use crate::protocol::{ExtensionAnswer, ExtensionRequestKind};

use super::{AppView, ConfirmTone, ExtensionPrompt, dialog_buttons, shadow};

impl AppView {
    /// Presents the next queued extension question, if none is on screen.
    /// Render calls this where its other modals are decided — a question
    /// takes precedence over all of them, so it is checked first there.
    pub(super) fn present_next_extension_request(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.extension_prompt.is_some() {
            return;
        }
        let Some((id, kind)) = self.state.pending_extension_requests.pop_front() else {
            return;
        };
        // A shell in the way (palette, settings, a picker) stands down: the
        // question owns the window until pi gets its answer.
        self.palette_open = false;
        self.menu_open = false;
        self.cap_chooser_open = false;
        self.state.close_picker();
        self.project_picker_open = false;
        self.settings_open = false;
        self.pending_backend = None;
        let input = match &kind {
            ExtensionRequestKind::Input { placeholder, .. } => {
                let placeholder = placeholder.clone();
                Some(cx.new(move |cx| TextInput::single_line(placeholder, cx)))
            }
            _ => None,
        };
        if let Some(input) = &input {
            let handle = input.read(cx).focus_handle(cx);
            window.focus(&handle);
        }
        self.extension_prompt = Some(ExtensionPrompt {
            id,
            kind,
            input,
            selection: 0,
            scroll: ScrollHandle::new(),
        });
        cx.notify();
    }

    /// Answers the on-screen question with the reader's choice and clears
    /// it. The one way a prompt leaves the screen — Esc, a click, Return:
    /// every path funnels here, so pi is answered exactly once. Callers
    /// present the next queued question right after (needs `window`).
    fn answer_extension_prompt(&mut self, answer: ExtensionAnswer) {
        let Some(prompt) = self.extension_prompt.take() else {
            return;
        };
        self.state.send_extension_answer(&prompt.id, answer);
    }

    pub(super) fn dismiss_extension_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.extension_prompt.as_ref() else {
            return;
        };
        let answer = prompt.kind.decline();
        self.answer_extension_prompt(answer);
        self.present_next_extension_request(window, cx);
    }

    pub(super) fn confirm_extension_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.extension_prompt.as_ref() else {
            return;
        };
        let answer = match &prompt.kind {
            ExtensionRequestKind::Input { .. } => ExtensionAnswer::Value(
                prompt
                    .input
                    .as_ref()
                    .map(|input| input.read(cx).text().to_string())
                    .unwrap_or_default(),
            ),
            ExtensionRequestKind::Confirm { .. } => ExtensionAnswer::Confirmed(true),
            ExtensionRequestKind::Select { options, .. } => {
                let index = prompt.selection.min(options.len().saturating_sub(1));
                ExtensionAnswer::Value(options.get(index).cloned().unwrap_or_default())
            }
            other => other.decline(),
        };
        self.answer_extension_prompt(answer);
        self.present_next_extension_request(window, cx);
    }

    /// Arrow keys over a `select` prompt's options; false when no select
    /// prompt is up (the pickers keep their claim then).
    pub(super) fn extension_select_move(&mut self, delta: i32, cx: &mut Context<Self>) -> bool {
        let Some(prompt) = self.extension_prompt.as_mut() else {
            return false;
        };
        let ExtensionRequestKind::Select { options, .. } = &prompt.kind else {
            return false;
        };
        if options.is_empty() {
            return true;
        }
        let next = super::wrap_selection(prompt.selection, delta, options.len());
        prompt.selection = next;
        prompt.scroll.scroll_to_item(next);
        cx.notify();
        true
    }

    fn extension_confirm_clicked(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_extension_prompt(window, cx);
    }

    fn extension_dismiss_clicked(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_extension_prompt(window, cx);
    }

    fn extension_option_clicked(
        &mut self,
        option: String,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.answer_extension_prompt(ExtensionAnswer::Value(option));
        self.present_next_extension_request(window, cx);
    }

    pub(super) fn extension_prompt_overlay(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(prompt) = self.extension_prompt.as_ref() else {
            return div().into_any_element();
        };
        let panel = match &prompt.kind {
            ExtensionRequestKind::Input { title, .. } => {
                let input = prompt.input.clone().unwrap_or_else(|| {
                    // Unreachable: presentation always builds the field.
                    cx.new(|cx| TextInput::single_line("…", cx))
                });
                let (cancel, confirm) = dialog_buttons(
                    cx,
                    theme,
                    "extension-input",
                    "Send",
                    ConfirmTone::Primary,
                    Self::extension_dismiss_clicked,
                    Self::extension_confirm_clicked,
                );
                div()
                    .id("extension-input-panel")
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
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(if title.is_empty() {
                                "Enter a value".to_string()
                            } else {
                                title.clone()
                            }),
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
                            .child(input),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(cancel)
                            .child(confirm),
                    )
            }
            ExtensionRequestKind::Confirm { title, message } => {
                let (cancel, confirm) = dialog_buttons(
                    cx,
                    theme,
                    "extension-confirm",
                    "Yes",
                    ConfirmTone::Primary,
                    Self::extension_dismiss_clicked,
                    Self::extension_confirm_clicked,
                );
                let mut panel = div()
                    .id("extension-confirm-panel")
                    .w(px(430.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(18.))
                    .rounded(px(12.))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .shadow(shadow(theme))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(if title.is_empty() {
                                "Are you sure?".to_string()
                            } else {
                                title.clone()
                            }),
                    );
                if !message.is_empty() {
                    panel = panel.child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(theme.text_muted)
                            .child(message.clone()),
                    );
                }
                panel.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(cancel)
                        .child(confirm),
                )
            }
            ExtensionRequestKind::Select { title, options } => {
                let selection = prompt.selection.min(options.len().saturating_sub(1));
                let mut list = div()
                    .id("extension-select-list")
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .track_scroll(&prompt.scroll);
                if options.is_empty() {
                    list = list.child(
                        div()
                            .p(px(10.))
                            .text_size(px(12.))
                            .text_color(theme.text_muted)
                            .child("No options."),
                    );
                }
                for (index, option) in options.iter().enumerate() {
                    let option = option.clone();
                    list = list.child(
                        picker_row(
                            format!("extension-select-{index}"),
                            option.clone(),
                            String::new(),
                            false,
                            index == selection,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |view, event, window, cx| {
                                view.extension_option_clicked(option.clone(), event, window, cx)
                            },
                        )),
                    );
                }
                let mut panel = div()
                    .id("extension-select-panel")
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
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(if title.is_empty() {
                                "Choose one".to_string()
                            } else {
                                title.clone()
                            }),
                    )
                    .child(list);
                if options.is_empty() {
                    let (cancel, _confirm) = dialog_buttons(
                        cx,
                        theme,
                        "extension-select-empty",
                        "Cancel",
                        ConfirmTone::Primary,
                        Self::extension_dismiss_clicked,
                        Self::extension_dismiss_clicked,
                    );
                    panel = panel.child(div().flex().justify_end().child(cancel));
                }
                panel
            }
            // Editor and unknown methods are declined in AppState and never
            // presented; if one somehow arrives, dismissing is the answer.
            ExtensionRequestKind::Editor { title } => {
                let (cancel, _confirm) = dialog_buttons(
                    cx,
                    theme,
                    "extension-other",
                    "Dismiss",
                    ConfirmTone::Primary,
                    Self::extension_dismiss_clicked,
                    Self::extension_dismiss_clicked,
                );
                div()
                    .id("extension-other-panel")
                    .w(px(430.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(18.))
                    .rounded(px(12.))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .shadow(shadow(theme))
                    .child(title.clone())
                    .child(div().flex().justify_end().child(cancel))
            }
            ExtensionRequestKind::Other { title, .. } => {
                let (cancel, _confirm) = dialog_buttons(
                    cx,
                    theme,
                    "extension-other",
                    "Dismiss",
                    ConfirmTone::Primary,
                    Self::extension_dismiss_clicked,
                    Self::extension_dismiss_clicked,
                );
                div()
                    .id("extension-other-panel")
                    .w(px(430.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .p(px(18.))
                    .rounded(px(12.))
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .shadow(shadow(theme))
                    .child(title.clone())
                    .child(div().flex().justify_end().child(cancel))
            }
        };

        shell::backdrop("extension-backdrop")
            .bg(shell::backdrop_tint())
            .on_click(cx.listener(Self::extension_dismiss_clicked))
            .child(panel)
            .into_any_element()
    }
}
