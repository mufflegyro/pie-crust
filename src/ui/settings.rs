//! The settings panel: a nav column of grouped pages beside the open page's
//! rows, inside the content card — not a new window. The rail's gear at the
//! bottom left, ⌘, and the palette's Settings… all land here.
//!
//! There is no Apply button: every change writes through the existing atomic
//! save in `storage` and repaints immediately.

use gpui::{
    ClickEvent, Context, Div, IntoElement, MouseButton, ParentElement, SharedString, Styled,
    Window, div, prelude::*, px, relative,
};

use crate::ShowSettings;
use crate::app::Picker;
use crate::command_code;
use crate::discovery;
use crate::storage::{SendKey, SettingsPage, ThemeMode};
use gpui_kit::assets::icon;
use gpui_kit::components::shadow;
use gpui_kit::shell;
use gpui_kit::theme::Theme;

use super::{AppView, palette};

impl AppView {
    /// ⌘, and the palette's Settings… toggle the screen.
    pub(super) fn show_settings(
        &mut self,
        _: &ShowSettings,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_open {
            self.close_settings(cx);
        } else {
            self.open_settings(cx);
        }
    }

    /// The rail's gear at the bottom left: the always-visible way in, with
    /// the same toggle as ⌘,.
    pub(super) fn settings_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_open {
            self.close_settings(cx);
        } else {
            self.open_settings(cx);
        }
    }

    /// The titlebar menu's entry.
    pub(super) fn menu_settings(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu_open = false;
        self.open_settings(cx);
    }

    pub(super) fn open_settings(&mut self, cx: &mut Context<Self>) {
        // One layer at a time: opening this closes the others.
        self.palette_open = false;
        self.menu_open = false;
        self.package_popover_open = false;
        self.dialog = None;
        self.state.close_picker();
        self.settings_open = true;
        self.probe_versions(cx);
        if self.state.settings.settings_page == SettingsPage::Extensions {
            self.load_extensions(false, cx);
        }
        cx.notify();
    }

    fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.settings_open = false;
        cx.notify();
    }

    pub(super) fn close_settings_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_settings(cx);
    }

    pub(super) fn close_settings_backdrop(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_settings(cx);
    }

    /// Probes `pi --version` and `cmd --version` once each, off the UI thread
    /// (the lookup itself can ask a login shell); the rows fill in when the
    /// answer lands.
    fn probe_versions(&mut self, cx: &mut Context<Self>) {
        if self.pi_version.is_none() {
            cx.spawn(async move |this, cx| {
                let version = cx
                    .background_executor()
                    .spawn(async move {
                        discovery::find_pi().and_then(|path| discovery::version_of(&path))
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.pi_version = Some(version);
                    cx.notify();
                });
            })
            .detach();
        }
        if self.cmd_version.is_none() {
            cx.spawn(async move |this, cx| {
                let version = cx
                    .background_executor()
                    .spawn(async move {
                        discovery::find_command_code().and_then(|path| discovery::version_of(&path))
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.cmd_version = Some(version);
                    cx.notify();
                });
            })
            .detach();
        }
        if self.nono_version.is_none() {
            cx.spawn(async move |this, cx| {
                let version = cx
                    .background_executor()
                    .spawn(async move {
                        discovery::find_nono().and_then(|path| discovery::version_of(&path))
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.nono_version = Some(version);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// The whole modal as a backdrop with one panel over the content card:
    /// the nav column of grouped pages, a hairline, and the open page.
    pub(super) fn settings_overlay(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        // A fixed panel: swapping pages must not resize the modal page by
        // page. 800×600 holds every page (the tallest, Extensions with its
        // 380 px list, measures ~555); the relative caps keep it inside the
        // 900×600 minimum window.
        let panel = div()
            .id("settings-panel")
            .flex()
            .w(px(800.))
            .h(px(600.))
            .max_w(relative(0.96))
            .max_h(relative(0.96))
            .rounded(px(12.))
            .bg(theme.surface)
            .border_1()
            .border_color(theme.border)
            .shadow(shadow(theme))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(self.settings_nav(theme, cx))
            .child(div().w(px(1.)).bg(theme.border))
            .child(self.settings_content(theme, cx));

        shell::backdrop("settings-backdrop")
            .bg(shell::backdrop_tint())
            .on_click(cx.listener(Self::close_settings_backdrop))
            .child(panel)
            .into_any_element()
    }

    /// The grouped page list — Personal, Integrations, Coding — with the
    /// open page highlighted. A page with no rows is not listed: Providers
    /// joins when the model manager lands.
    fn settings_nav(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        const GROUPS: [(&str, &[SettingsPage]); 3] = [
            ("PERSONAL", &[SettingsPage::General, SettingsPage::Composer]),
            (
                "INTEGRATIONS",
                &[SettingsPage::Harnesses, SettingsPage::Extensions],
            ),
            (
                "CODING",
                &[SettingsPage::Sessions, SettingsPage::Diagnostics],
            ),
        ];
        let current = self.state.settings.settings_page;
        let mut nav = div()
            .id("settings-nav")
            .w(px(196.))
            .flex()
            .flex_col()
            .px(px(12.))
            .py(px(16.));
        for (index, (group, pages)) in GROUPS.into_iter().enumerate() {
            nav = nav.child(
                div()
                    .mt(px(if index == 0 { 0. } else { 14. }))
                    .mb(px(4.))
                    .text_size(px(10.))
                    .text_color(theme.text_placeholder)
                    .child(group),
            );
            for &page in pages {
                nav = nav.child(nav_row(cx, theme, page, current));
            }
        }
        nav
    }

    /// The open page: its title pinned over its rows, and the close button.
    fn settings_content(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let page = self.state.settings.settings_page;
        let title = div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(30.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(page.title()),
            )
            .child(
                div()
                    .id("settings-close")
                    .px(px(6.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_size(px(15.))
                    .text_color(theme.text_muted)
                    .hover(|style| style.text_color(theme.text))
                    .on_click(cx.listener(Self::close_settings_clicked))
                    .child("\u{d7}"),
            );

        let rows = match page {
            SettingsPage::General => self.page_general(theme, cx),
            SettingsPage::Composer => self.page_composer(theme, cx),
            SettingsPage::Harnesses => self.page_harnesses(theme, cx),
            SettingsPage::Extensions => self.page_extensions(theme, cx),
            SettingsPage::Sessions => self.page_sessions(theme, cx),
            SettingsPage::Diagnostics => self.page_diagnostics(theme, cx),
        };

        div()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .px(px(22.))
            .py(px(18.))
            .child(title)
            // The fixed panel leaves rows their own scroller: a page taller
            // than the panel scrolls beneath the title instead of spilling
            // out of the rounded corner.
            .child(
                div()
                    .id("settings-page")
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .child(rows),
            )
    }

    /// General: how it looks, and where the workspace is.
    fn page_general(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mode = self.state.settings.theme_mode;
        let reduce_on = self
            .state
            .settings
            .reduce_motion
            .unwrap_or_else(gpui_kit::motion::system_reduce);

        let appearance = section(theme, "APPEARANCE")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Theme"))
                    .child(
                        div()
                            .flex()
                            .rounded(px(7.))
                            .border_1()
                            .border_color(theme.border)
                            .child(theme_segment(
                                cx,
                                theme,
                                ThemeMode::Light,
                                "Light",
                                mode == ThemeMode::Light,
                            ))
                            .child(theme_segment(
                                cx,
                                theme,
                                ThemeMode::Dark,
                                "Dark",
                                mode == ThemeMode::Dark,
                            ))
                            .child(theme_segment(
                                cx,
                                theme,
                                ThemeMode::System,
                                "System",
                                mode == ThemeMode::System,
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_placeholder)
                            .child("System follows macOS, live."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Reduce motion"))
                    .child(div().flex_1())
                    .child(switch(
                        cx,
                        theme,
                        "settings-reduce-motion",
                        reduce_on,
                        |view: &mut AppView, _: &ClickEvent, _window, cx| {
                            let current = view
                                .state
                                .settings
                                .reduce_motion
                                .unwrap_or_else(gpui_kit::motion::system_reduce);
                            let next = Some(!current);
                            view.state.settings.reduce_motion = next;
                            gpui_kit::motion::set_override(next);
                            view.state.save_settings();
                            cx.notify();
                        },
                    )),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child("Overrides the system setting for this app's animations only."),
            );

        let workspace = section(theme, "WORKSPACE").child(self.project_folder_row(theme, cx));

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(appearance)
            .child(workspace)
    }

    /// The open project's folder: what it is, and the two things one does
    /// with it — copy the path, reveal it. The folder picker stays on ⌘O;
    /// one visible control per action.
    fn project_folder_row(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let project = self.state.current_project.clone();
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .text_size(px(12.))
            .child(label_column(theme, "Project folder"))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(if project.is_some() {
                        theme.text_muted
                    } else {
                        theme.text_placeholder
                    })
                    .child(match project.as_ref() {
                        Some(path) => abbreviate(path),
                        None => "No project is selected.".to_string(),
                    }),
            );
        if let Some(path) = project {
            let copy_path = path.clone();
            row = row.child(small_button(
                cx,
                "settings-copy-project",
                "Copy",
                theme,
                move |_: &mut AppView, _: &ClickEvent, _window, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                        copy_path.display().to_string(),
                    ));
                },
            ));
            row = row.child(small_button(
                cx,
                "settings-reveal-project",
                "Reveal",
                theme,
                move |_: &mut AppView, _: &ClickEvent, _window, _cx| {
                    palette::reveal(&path);
                },
            ));
        }
        row
    }

    /// Composer: how a message is sent, and what a new chat starts with.
    fn page_composer(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let send_key = self.state.settings.send_key;
        let sending = section(theme, "SENDING")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Send key"))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(theme.border)
                            .child(choice_segment(
                                cx,
                                theme,
                                SharedString::from("send-key-return"),
                                "Return",
                                send_key == SendKey::Return,
                                |view: &mut AppView, _: &ClickEvent, _window, cx| {
                                    view.state.settings.send_key = SendKey::Return;
                                    view.state.save_settings();
                                    cx.notify();
                                },
                            ))
                            .child(choice_segment(
                                cx,
                                theme,
                                SharedString::from("send-key-command"),
                                "\u{2318}Return",
                                send_key == SendKey::CommandReturn,
                                |view: &mut AppView, _: &ClickEvent, _window, cx| {
                                    view.state.settings.send_key = SendKey::CommandReturn;
                                    view.state.save_settings();
                                    cx.notify();
                                },
                            )),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(send_key_detail(send_key)),
            );

        let levels = self.state.thinking_levels.clone();
        let chosen = self.state.settings.default_thinking.clone();
        let mut options = div().flex().flex_wrap().gap(px(6.)).child(choice_segment(
            cx,
            theme,
            SharedString::from("thinking-default"),
            "Default",
            chosen.is_none(),
            |view: &mut AppView, _: &ClickEvent, _window, cx| {
                view.state.settings.default_thinking = None;
                view.state.save_settings();
                cx.notify();
            },
        ));
        for level in &levels {
            let picked = chosen.as_deref() == Some(level.as_str());
            let level = level.clone();
            options = options.child(choice_segment(
                cx,
                theme,
                SharedString::from(format!("thinking-{level}")),
                level.clone(),
                picked,
                move |view: &mut AppView, _: &ClickEvent, _window, cx| {
                    view.state.settings.default_thinking = Some(level.clone());
                    view.state.save_settings();
                    cx.notify();
                },
            ));
        }

        let last = self.state.settings.last_model.clone();
        let mut model = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .text_size(px(12.))
            .child(label_column(theme, "Default model"))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(if last.is_some() {
                        theme.text
                    } else {
                        theme.text_placeholder
                    })
                    .child(
                        last.as_ref()
                            .map(model_label)
                            .unwrap_or_else(|| "the harness's own default".to_string()),
                    ),
            );
        if last.is_some() {
            model = model.child(small_button(
                cx,
                "settings-clear-model",
                "Clear",
                theme,
                |view: &mut AppView, _: &ClickEvent, _window, cx| {
                    view.state.settings.last_model = None;
                    view.state.save_settings();
                    cx.notify();
                },
            ));
        }
        model = model.child(small_button(
            cx,
            "settings-choose-model",
            "Choose\u{2026}",
            theme,
            |view: &mut AppView, _: &ClickEvent, window, cx| {
                // The picker writes the default itself — every choice
                // remembers the model — so settings steps aside and the
                // anchored popover has the composer to open against.
                view.close_settings(cx);
                view.open_picker(Picker::Models, window, cx);
            },
        ));

        let defaults = section(theme, "DEFAULTS FOR NEW SESSIONS")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Thinking level"))
                    .child(options.flex_1().min_w(px(0.))),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(if levels.is_empty() {
                        "No levels known for this model yet \u{2014} one chat fetches them."
                    } else {
                        "Applies when a chat starts with no level of its own."
                    }),
            )
            .child(model)
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child("Restored into every new chat; picking any model replaces it."),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(sending)
            .child(defaults)
    }

    /// Harnesses: the two runtimes we launch — pi and Command Code.
    fn page_harnesses(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let runtime = section(theme, "RUNTIME")
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Command Code adapter"))
                    .child(div().flex_1())
                    .child(switch(
                        cx,
                        theme,
                        "settings-adapter-switch",
                        self.state.command_code_enabled(),
                        |view: &mut AppView, _: &ClickEvent, _window, cx| {
                            view.toggle_command_code_adapter(cx);
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Command Code plan"))
                    .child(div().flex_1())
                    .child(plan_pills(
                        cx,
                        theme,
                        &self.state.settings.command_code_plan,
                    )),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(
                        "The picker offers only the models Command Code includes in this plan; \
                         models above it stay out of the list.",
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Command Code ZDR"))
                    .child(div().flex_1())
                    .child(switch(
                        cx,
                        theme,
                        "settings-zdr-switch",
                        self.state.settings.command_code_zdr,
                        |view: &mut AppView,
                         event: &ClickEvent,
                         window: &mut Window,
                         cx: &mut Context<AppView>| {
                            view.toggle_command_code_zdr(event, window, cx);
                        },
                    )),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(
                        "Zero data retention for Command Code (CMD_ZDR=1): requests run \
                         only on ZDR-capable upstreams, or fail. Extra-cost models meter \
                         at your plan's default usage.",
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "pi executable"))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .flex_1()
                            .rounded(px(7.))
                            .bg(theme.sidebar)
                            .border_1()
                            .border_color(theme.border)
                            .px(px(8.))
                            .py(px(5.))
                            .child(self.pi_executable.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Sandbox pi (nono)"))
                    .child(div().flex_1())
                    .child(switch(
                        cx,
                        theme,
                        "settings-nono-switch",
                        self.state.settings.nono_profile.is_some(),
                        |view: &mut AppView, _: &ClickEvent, _window, cx| {
                            view.toggle_nono_profile(cx);
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "nono profile"))
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.))
                            .flex_1()
                            .rounded(px(7.))
                            .bg(theme.sidebar)
                            .border_1()
                            .border_color(theme.border)
                            .px(px(8.))
                            .py(px(5.))
                            .child(self.nono_profile.clone()),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(
                        "Runs pi chats through \"nono run --profile <profile> --allow-cwd\"; \
                         nono's banner and summary are collected in diagnostics, keeping the                         transcript clean (Settings \u{2192} Diagnostics shows the active profile). Blank (or the \
                         switch off) is no sandbox; a profile with no nono binary refuses \
                         to start pi. pi --version and package commands stay unsandboxed, \
                         as do Command Code turns.",
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Login shell PATH"))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(theme.text_muted)
                            .child(login_path_note()),
                    ),
            );

        div().flex().flex_col().gap(px(16.)).child(runtime)
    }

    /// Loads the installed-package list from `pi list`, off the UI
    /// thread (pi is a Node process; the answer takes a moment). Once
    /// loaded it stays cached until Refresh — installing from the rail
    /// pop-up while Settings is closed is picked up on reopen only if
    /// the cached list is dropped, so Refresh is the honest path.
    pub(super) fn load_extensions(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.extensions_loading || (self.extensions.is_some() && !force) {
            return;
        }
        let Some(executable) = discovery::find_pi() else {
            self.extensions = Some(Vec::new());
            self.extensions_error = Some("pi was not found on this Mac.".to_string());
            cx.notify();
            return;
        };
        self.extensions_loading = true;
        self.extensions_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::packages::list(&executable) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.extensions_loading = false;
                match result {
                    Ok(packages) => view.extensions = Some(packages),
                    Err(error) => {
                        view.extensions_error = Some(error);
                        if view.extensions.is_none() {
                            view.extensions = Some(Vec::new());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A row's ×: `pi remove <spec>` off the UI thread. The row shows
    /// the run in flight; success drops it from the list, failure
    /// keeps it and shows pi's error tail on the page.
    fn remove_extension_clicked(
        spec: String,
    ) -> impl Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) {
        move |view, _: &ClickEvent, _window, cx| {
            let spec = spec.clone();
            if view.removing_spec.is_some() {
                return;
            }
            let Some(executable) = discovery::find_pi() else {
                view.extensions_error = Some("pi was not found on this Mac.".to_string());
                cx.notify();
                return;
            };
            view.removing_spec = Some(spec.clone());
            view.extensions_error = None;
            cx.notify();
            let removed = spec.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { crate::packages::remove(&executable, &spec) })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.removing_spec = None;
                    match result {
                        Ok(_) => {
                            if let Some(list) = &mut view.extensions {
                                list.retain(|package| package.spec != removed);
                            }
                        }
                        Err(error) => view.extensions_error = Some(error),
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Extensions: every package pi has installed globally, each with
    /// its remove ×. Removal runs `pi remove` (pi owns the settings
    /// write); a removed package stops loading in new chats.
    fn page_extensions(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mut list = div()
            .id("extensions-list")
            .flex()
            .flex_col()
            .gap(px(2.))
            .max_h(px(380.))
            .overflow_y_scroll()
            .track_scroll(&self.extensions_scroll);
        match &self.extensions {
            None => {
                list = list.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_muted)
                        .child("Loading installed packages…"),
                );
            }
            Some(packages) if packages.is_empty() => {
                list = list.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.text_muted)
                        .child("No packages installed. Add one from the rail's package button."),
                );
            }
            Some(packages) => {
                for (index, package) in packages.iter().enumerate() {
                    let removing = self.removing_spec.as_deref() == Some(package.spec.as_str());
                    let mut row = div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(6.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .hover(|style| style.bg(theme.row_highlight))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(12.))
                                .child(package.spec.clone()),
                        );
                    if package.filtered {
                        row = row.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(10.))
                                .text_color(theme.text_placeholder)
                                .child("filtered"),
                        );
                    }
                    row =
                        if removing {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .text_color(theme.text_muted)
                                    .child("Removing…"),
                            )
                        } else {
                            row.child(
                                div()
                                    .id(SharedString::from(format!("extension-remove-{index}")))
                                    .flex_shrink_0()
                                    .w(px(22.))
                                    .h(px(22.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.))
                                    .cursor_pointer()
                                    .text_size(px(14.))
                                    .text_color(theme.text_muted)
                                    .hover(|style| style.text_color(theme.error))
                                    .on_click(cx.listener(Self::remove_extension_clicked(
                                        package.spec.clone(),
                                    )))
                                    .child("\u{d7}"),
                            )
                        };
                    list = list.child(row);
                }
            }
        }

        let mut installed = section(theme, "INSTALLED PACKAGES")
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(
                        "Everything pi loads in new chats (global installs). Removing a package deletes its cached source; running chats keep what they loaded.",
                    ),
            )
            .child(list);
        if let Some(error) = &self.extensions_error {
            installed = installed.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme.error)
                    .child(error.clone()),
            );
        }
        installed = installed.child(
            div().flex().child(
                div()
                    .id("extensions-refresh")
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(theme.text_muted)
                    .hover(|style| style.bg(theme.surface_hover))
                    .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                        view.load_extensions(true, cx);
                    }))
                    .child(if self.extensions_loading {
                        "Refreshing…"
                    } else {
                        "Refresh"
                    }),
            ),
        );
        div().flex().flex_col().gap(px(16.)).child(installed)
    }

    /// Sessions: where they live, what is saved beside them, and what the
    /// sidebar keeps hidden.
    fn page_sessions(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let drafts = self.state.settings.drafts.len();
        let sessions = section(theme, "SESSIONS")
            .child(path_row(
                cx,
                theme,
                "Sessions",
                discovery::sessions_directory(),
                "Reveal",
                "settings-reveal-sessions",
                Self::reveal_sessions,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Drafts"))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(theme.text)
                            .child(format!("{drafts} saved")),
                    )
                    .child(small_button(
                        cx,
                        "settings-clear-drafts",
                        "Clear drafts",
                        theme,
                        Self::clear_drafts,
                    )),
            );
        let hidden_count = self.state.settings.hidden_sessions.len();
        let sidebar = section(theme, "SIDEBAR")
            .child(value_row(
                theme,
                "Hidden projects",
                hidden_projects_note(&self.state.settings.hidden_projects),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(12.))
                    .child(label_column(theme, "Hidden sessions"))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(if hidden_count == 0 {
                                theme.text_placeholder
                            } else {
                                theme.text
                            })
                            .child(if hidden_count == 0 {
                                "none".to_string()
                            } else {
                                format!("{hidden_count} hidden")
                            }),
                    )
                    .when(hidden_count > 0, |row| {
                        row.child(small_button(
                            cx,
                            "settings-forget-hidden",
                            "Forget Hidden Sessions",
                            theme,
                            Self::forget_hidden_sessions,
                        ))
                    }),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(sessions)
            .child(sidebar)
    }

    /// Diagnostics: what is installed, and where the app keeps its files.
    fn page_diagnostics(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let versions = section(theme, "VERSIONS")
            .child(value_row(theme, "Version", env!("CARGO_PKG_VERSION")))
            .child(value_row(theme, "GPUI", "0.2.2 (pinned)"))
            .child(value_row(theme, "pi", probe_text(&self.pi_version)))
            .child(value_row(
                theme,
                "Command Code",
                probe_text(&self.cmd_version),
            ))
            .child(value_row(theme, "nono", probe_text(&self.nono_version)))
            .child(value_row(
                theme,
                "nono profile",
                discovery::nono_profile().unwrap_or_else(|| "off (no sandbox)".to_string()),
            ));
        let storage = section(theme, "STORAGE").child(path_row(
            cx,
            theme,
            "App support",
            crate::storage::settings_path(),
            "Reveal",
            "settings-reveal-support",
            Self::reveal_support,
        ));

        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(versions)
            .child(storage)
    }

    pub(super) fn reveal_support(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        palette::reveal(&crate::storage::settings_path());
    }

    pub(super) fn reveal_sessions(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        palette::reveal(&discovery::sessions_directory());
    }

    pub(super) fn clear_drafts(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.settings.drafts.clear();
        self.state.save_settings();
        cx.notify();
    }

    /// Every hidden session comes back at once — the reference's only
    /// restore path, and the reason the row is a count, not a list.
    pub(super) fn forget_hidden_sessions(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.settings.forget_hidden_sessions();
        self.state.save_settings();
        self.refresh_sessions(cx);
        cx.notify();
    }

    /// The Command Code ZDR switch: sets `CMD_ZDR=1` on every `cmd` turn
    /// from here on. Zero data retention is Command Code's own mechanism;
    /// pi's requests are untouched.
    /// The nono sandbox switch: on seeds the stock Pi profile name, off
    /// clears it. The profile field beside it stays editable either way;
    /// clearing the field is the same as switching off.
    pub(super) fn toggle_nono_profile(&mut self, cx: &mut Context<Self>) {
        if self.state.settings.nono_profile.is_some() {
            self.state.settings.nono_profile = None;
            discovery::set_nono_profile(None);
            self.nono_profile
                .update(cx, |input, cx| input.set_text("", cx));
        } else {
            let profile = "nolabs-ai/pi".to_string();
            self.state.settings.nono_profile = Some(profile.clone());
            discovery::set_nono_profile(Some(profile.clone()));
            discovery::prewarm_nono();
            self.nono_profile
                .update(cx, |input, cx| input.set_text(profile, cx));
        }
        self.state.save_settings();
        cx.notify();
    }

    pub(super) fn toggle_command_code_zdr(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.settings.command_code_zdr = !self.state.settings.command_code_zdr;
        self.state.save_settings();
        cx.notify();
    }
}

/// One section: an uppercase caption over its rows.
fn section(theme: &Theme, title: &str) -> Div {
    div().flex().flex_col().gap(px(8.)).child(
        div()
            .text_size(px(10.))
            .text_color(theme.text_placeholder)
            .child(title.to_string()),
    )
}

/// The fixed-width label column every row shares.
fn label_column(theme: &Theme, label: &str) -> Div {
    div()
        .w(px(140.))
        .flex_shrink_0()
        .text_color(theme.text_muted)
        .child(label.to_string())
}

fn value_row(theme: &Theme, label: &str, value: impl Into<String>) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .text_size(px(12.))
        .child(label_column(theme, label))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_color(theme.text)
                .child(value.into()),
        )
}

/// A path with a Reveal button, the same one the palette uses.
fn path_row(
    cx: &mut Context<AppView>,
    theme: &Theme,
    label: &str,
    path: std::path::PathBuf,
    button: &'static str,
    id: &'static str,
    on_click: impl Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) + Clone + 'static,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .text_size(px(12.))
        .child(label_column(theme, label))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_color(theme.text_muted)
                .child(path.display().to_string()),
        )
        .child(small_button(cx, id, button, theme, on_click))
}

fn small_button(
    cx: &mut Context<AppView>,
    id: &'static str,
    label: &str,
    theme: &Theme,
    on_click: impl Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) + Clone + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px(px(10.))
        .py(px(4.))
        .rounded(px(7.))
        .border_1()
        .border_color(theme.border)
        .text_size(px(12.))
        .text_color(theme.text_muted)
        .cursor_pointer()
        .hover(|style| style.bg(theme.surface_hover).text_color(theme.text))
        .on_click(cx.listener(on_click))
        .child(label.to_string())
}

/// One of the three appearance choices; picking one applies and saves at once.
fn theme_segment(
    cx: &mut Context<AppView>,
    theme: &Theme,
    mode: ThemeMode,
    label: &'static str,
    selected: bool,
) -> gpui::Stateful<Div> {
    choice_segment(
        cx,
        theme,
        SharedString::from(format!("theme-{label}")),
        label,
        selected,
        move |view: &mut AppView, _: &ClickEvent, _window, cx| {
            view.state.settings.theme_mode = mode;
            view.state.save_settings();
            cx.notify();
        },
    )
}

/// One pill of a segmented choice: the selected one carries the rail
/// highlight, the others lift on hover. Labels come from the caller — the
/// levels and models they name are never hard-coded here.
fn choice_segment(
    cx: &mut Context<AppView>,
    theme: &Theme,
    id: SharedString,
    label: impl Into<String>,
    selected: bool,
    on_click: impl Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) + Clone + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .px(px(10.))
        .py(px(4.))
        .cursor_pointer()
        .when(!selected, |segment| {
            segment.hover(|style| style.bg(theme.surface_hover))
        })
        .when(selected, |segment| segment.bg(theme.rail_selection))
        .text_size(px(12.))
        .text_color(if selected {
            theme.text
        } else {
            theme.text_muted
        })
        .on_click(cx.listener(on_click))
        .child(label.into())
}

/// One pill per Command Code plan; picking one re-filters the model list and
/// saves at once.
fn plan_pills(cx: &mut Context<AppView>, theme: &Theme, current: &str) -> Div {
    let mut pills = div().flex().gap(px(6.));
    for (label, plan) in command_code::PLAN_CHOICES {
        let plan = plan.to_string();
        pills = pills.child(choice_segment(
            cx,
            theme,
            SharedString::from(format!("settings-cc-plan-{plan}")),
            *label,
            current == plan,
            move |view: &mut AppView, _: &ClickEvent, _window, cx| {
                view.state.set_command_code_plan(&plan);
                view.state.save_settings();
                cx.notify();
            },
        ));
    }
    pills
}

/// One nav row: the page's glyph and title, highlighted while it is open.
fn nav_row(
    cx: &mut Context<AppView>,
    theme: &Theme,
    page: SettingsPage,
    current: SettingsPage,
) -> gpui::Stateful<Div> {
    let selected = page == current;
    let color = if selected {
        theme.text
    } else {
        theme.text_muted
    };
    div()
        .id(SharedString::from(format!("settings-page-{}", page.key())))
        .flex()
        .items_center()
        .gap(px(8.))
        .px(px(8.))
        .py(px(6.))
        .rounded(px(7.))
        .text_size(px(13.))
        .text_color(color)
        .when(selected, |row| row.bg(theme.rail_selection))
        .when(!selected, |row| {
            row.hover(|style| style.bg(theme.row_highlight))
        })
        .cursor_pointer()
        .on_click(
            cx.listener(move |view: &mut AppView, _: &ClickEvent, _window, cx| {
                if view.state.settings.settings_page != page {
                    view.state.settings.settings_page = page;
                    view.state.save_settings();
                    cx.notify();
                }
                if page == SettingsPage::Extensions {
                    view.load_extensions(false, cx);
                }
            }),
        )
        .child(icon(page_icon(page), 13., color))
        .child(page.title().to_string())
}

/// The nav glyph per page, from the vendored set (the reference's choices,
/// where a glyph exists).
fn page_icon(page: SettingsPage) -> &'static str {
    match page {
        SettingsPage::General => "settings-02",
        SettingsPage::Composer => "edit-02",
        SettingsPage::Harnesses => "package",
        SettingsPage::Extensions => "layers",
        SettingsPage::Sessions => "message-01",
        SettingsPage::Diagnostics => "stethoscope",
    }
}

/// What the chosen Send key does, in the reference's words.
fn send_key_detail(key: SendKey) -> &'static str {
    match key {
        SendKey::Return => "Return sends, Shift-Return adds a line.",
        SendKey::CommandReturn => "Command-Return sends, Return adds a line.",
    }
}

/// How the Default model row reads: the display name, else provider/id.
fn model_label(choice: &crate::storage::ModelChoice) -> String {
    if choice.name.is_empty() {
        format!("{}/{}", choice.provider, choice.id)
    } else {
        choice.name.clone()
    }
}

/// A path with the home directory written as `~`.
fn abbreviate(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    if let Ok(home) = std::env::var("HOME")
        && let Some(rest) = text.strip_prefix(home.as_str())
        && !rest.is_empty()
    {
        return format!("~{rest}");
    }
    text
}

/// The Command Code adapter switch; the same setting the palette toggles.
/// A settings switch; the same shape for the adapter and ZDR rows.
fn switch(
    cx: &mut Context<AppView>,
    theme: &Theme,
    id: &'static str,
    on: bool,
    on_click: impl Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) + Clone + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .w(px(34.))
        .h(px(18.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(if on { theme.accent } else { theme.border })
        .cursor_pointer()
        .on_click(cx.listener(on_click))
        .child(
            div()
                .size(px(14.))
                .rounded_full()
                .bg(theme.background)
                .ml(px(if on { 16. } else { 2. })),
        )
}

/// What the Hidden projects row says: nothing, or the count and the newest
/// few folder names (the row truncates). Opening a folder with ⌘O and running
/// **Show project** brings one back.
fn hidden_projects_note(hidden: &[std::path::PathBuf]) -> String {
    if hidden.is_empty() {
        return "none".to_string();
    }
    let names: Vec<String> = hidden
        .iter()
        .rev()
        .take(4)
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    let more = hidden.len().saturating_sub(names.len());
    if more > 0 {
        format!("{} ({}, +{more} more)", hidden.len(), names.join(", "))
    } else {
        format!("{} ({})", hidden.len(), names.join(", "))
    }
}

/// What the Login shell PATH row says: found (and how wide), or why not.
fn login_path_note() -> String {
    match discovery::login_path() {
        Some(path) => format!(
            "found, {} entries — children inherit it",
            path.split(':').count()
        ),
        None => "not found — children use the inherited PATH".to_string(),
    }
}

/// A version probe before, during and after its answer.
fn probe_text(probe: &Option<Option<String>>) -> String {
    match probe {
        None => "checking…".to_string(),
        Some(None) => "not found".to_string(),
        Some(Some(version)) => version.clone(),
    }
}
