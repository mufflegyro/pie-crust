//! The rail package button's pop-up: install a pi package (an extension
//! bundle) from an npm spec or a GitHub repo, by asking pi itself
//! (`pi install`). Global installs only — see
//! `meta/issues/add-rail-package-popover.md`.

use gpui::{ClickEvent, Context, Div, Focusable, IntoElement, Window, div, prelude::*, px};

use gpui_kit::shell;
use gpui_kit::theme::Theme;

use super::AppView;
use crate::discovery;
use crate::packages::{self, SourceKind};

impl AppView {
    /// The rail `package` button: toggle the pop-up beside the rail.
    /// Opening it takes the overlay slot (one at a time, like the
    /// palette) and focuses the source field.
    pub(super) fn rail_package_clicked(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu_open = false;
        self.grouping_menu_open = false;
        self.grouping_submenu_open = false;
        self.package_popover_open = !self.package_popover_open;
        if self.package_popover_open {
            self.package_pi_missing = discovery::find_pi().is_none();
            let handle = self.package_source.read(cx).focus_handle(cx);
            window.focus(&handle);
        }
        cx.notify();
    }

    fn close_package_popover(&mut self, cx: &mut Context<Self>) {
        self.package_popover_open = false;
        cx.notify();
    }

    fn package_kind_clicked(
        kind: SourceKind,
    ) -> impl Fn(&mut AppView, &ClickEvent, &mut Window, &mut Context<AppView>) {
        move |view, _: &ClickEvent, _window, cx| {
            view.package_kind = kind;
            view.package_error = None;
            cx.notify();
        }
    }

    /// Install clicked: resolve pi, then run `pi install <spec>` off
    /// the UI thread (it hits the network and npm). Closing the pop-up
    /// does not cancel it; the result lands as a notice either way.
    fn package_install_clicked(
        &mut self,
        _: &ClickEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.package_installing {
            return;
        }
        let spec = match packages::normalize(self.package_kind, &self.package_query) {
            Ok(spec) => spec,
            Err(error) => {
                self.package_error = Some(error);
                cx.notify();
                return;
            }
        };
        let Some(executable) = discovery::find_pi() else {
            self.package_pi_missing = true;
            self.package_error = Some("pi was not found on this Mac.".to_string());
            cx.notify();
            return;
        };
        self.package_installing = true;
        self.package_error = None;
        cx.notify();
        let spec_for_notice = spec.clone();
        cx.spawn(async move |this, cx| {
            let exe = executable.clone();
            let result = cx
                .background_executor()
                .spawn(async move { packages::install(&exe, &spec) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.package_installing = false;
                match result {
                    Ok(_) => {
                        view.package_popover_open = false;
                        view.package_source.update(cx, |input, cx| input.clear(cx));
                        view.package_query.clear();
                        view.sidebar_notice(
                            format!("Installed {spec_for_notice} — applies to new chats"),
                            cx,
                        );
                    }
                    Err(error) => {
                        view.package_error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The pop-up itself: beside the rail, under the titlebar, over a
    /// backdrop that closes it on any outside click.
    pub(super) fn package_popover_overlay(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let spec = packages::normalize(self.package_kind, &self.package_query);
        let installing = self.package_installing;
        let pi_missing = self.package_pi_missing;
        let can_install = spec.is_ok() && !installing && !pi_missing;

        let kind_chip = |kind: SourceKind, label: &'static str, selected: bool| {
            div()
                .id(if kind == SourceKind::Npm {
                    "package-kind-npm"
                } else {
                    "package-kind-github"
                })
                .px(px(8.))
                .py(px(3.))
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(if selected {
                    theme.text
                } else {
                    theme.text_muted
                })
                .when(selected, |chip| chip.bg(theme.row_highlight))
                .hover(|style| style.bg(theme.surface_hover))
                .on_click(cx.listener(Self::package_kind_clicked(kind)))
                .child(label)
        };

        let status: Div = if pi_missing {
            div()
                .text_size(px(11.))
                .text_color(theme.error)
                .child("pi was not found on this Mac.")
        } else if let Some(error) = &self.package_error {
            div()
                .text_size(px(11.))
                .text_color(theme.error)
                .child(error.clone())
        } else {
            match &spec {
                Ok(spec) => div()
                    .text_size(px(11.))
                    .text_color(theme.text_muted)
                    .child(format!("pi install {spec}")),
                Err(error) => {
                    if self.package_query.trim().is_empty() {
                        let hint = match self.package_kind {
                            SourceKind::Npm => "e.g. pi-foo, @scope/pi-foo, or a full npm:… spec",
                            SourceKind::GitHub => "e.g. owner/repo, or a full git:… spec",
                        };
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_placeholder)
                            .child(hint)
                    } else {
                        div()
                            .text_size(px(11.))
                            .text_color(theme.error)
                            .child(error.clone())
                    }
                }
            }
        };

        let mut panel =
            shell::menu(theme, 320., "rail-package-popover")
                .absolute()
                .left(px(shell::RAIL_WIDTH + 8.))
                .top(px(shell::TITLEBAR_HEIGHT + 84.))
                .gap(px(8.))
                .p(px(12.))
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("Add pi extension"),
                )
                .child(div().text_size(px(11.)).text_color(theme.text_muted).child(
                    "Installs a package pi will load — code from npm or GitHub runs inside pi.",
                ))
                .child(
                    div()
                        .flex()
                        .gap(px(4.))
                        .child(kind_chip(
                            SourceKind::Npm,
                            "npm package",
                            self.package_kind == SourceKind::Npm,
                        ))
                        .child(kind_chip(
                            SourceKind::GitHub,
                            "GitHub repo",
                            self.package_kind == SourceKind::GitHub,
                        )),
                )
                .child(self.package_source.clone())
                .child(status);
        panel = panel.child(
            div().flex().justify_end().child(
                div()
                    .id("package-install")
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .text_size(px(12.))
                    .text_color(theme.background)
                    .bg(theme.accent)
                    .when(!can_install, |button| button.opacity(0.4))
                    .when(can_install, |button| {
                        button
                            .cursor_pointer()
                            .hover(|style| style.opacity(0.85))
                            .on_click(cx.listener(Self::package_install_clicked))
                    })
                    .child(if installing {
                        "Installing…"
                    } else {
                        "Install"
                    }),
            ),
        );

        shell::backdrop("rail-package-backdrop")
            .on_click(cx.listener(|view, _: &ClickEvent, _window, cx| {
                view.close_package_popover(cx);
            }))
            .child(panel)
            .into_any_element()
    }
}
