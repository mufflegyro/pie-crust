//! The window shell: the chrome band, the titlebar, the icon rail, the rounded
//! content card, the sidebar panel and the overlay/modal backdrop.
//!
//! These are layout and paint only. The app supplies the slots, actions and
//! state, so the same frame serves any GPUI app.

use gpui::{
    ClickEvent, Context, Div, ElementId, MouseButton, Pixels, Point, SharedString, Stateful,
    Styled, Window, div, prelude::*, px, rgba,
};

use crate::assets::icon;
use crate::components::shadow;
use crate::theme::Theme;

pub const RAIL_WIDTH: f32 = 52.;
pub const TITLEBAR_HEIGHT: f32 = 40.;
pub const CARD_INSET: f32 = 6.;
/// Where the titlebar buttons start, just past the traffic lights.
pub const TITLEBAR_BUTTONS_LEADING: f32 = 84.;
pub const TITLEBAR_BUTTON: f32 = 24.;

/// The window's outer band, behind the titlebar and the icon rail.
pub fn app_root(theme: &Theme) -> Div {
    div()
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme.chrome)
}

/// An empty titlebar row. Add the leading buttons, title and trailing controls.
pub fn titlebar(theme: &Theme) -> Div {
    div()
        .h(px(TITLEBAR_HEIGHT))
        .w_full()
        .flex()
        .items_center()
        .bg(theme.chrome)
}

/// The row under the titlebar: rail, then the card.
pub fn body() -> Div {
    div().flex().flex_row().flex_1().min_h(px(0.))
}

/// The icon rail on the window's leading edge.
pub fn rail() -> Div {
    div()
        .w(px(RAIL_WIDTH))
        .h_full()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(8.))
        .pt(px(2.))
        .pb(px(14.))
}

/// The 1px frame around the content card, drawn as a filled parent so the
/// sidebar and tables sit flush against the line.
pub fn card(theme: &Theme) -> Div {
    div()
        .flex_1()
        .min_h(px(0.))
        .rounded(px(12.))
        .bg(theme.border)
        .p(px(1.))
}

/// The rounded inner surface clipped to the card's corners.
pub fn card_inner() -> Div {
    div()
        .flex()
        .flex_row()
        .w_full()
        .h_full()
        .min_h(px(0.))
        .rounded(px(11.))
        .overflow_hidden()
}

/// The sessions sidebar: a tinted, left-rounded column of a fixed width.
pub fn sidebar(theme: &Theme, width: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .h_full()
        .w(px(width))
        .flex_shrink_0()
        .rounded_tl(px(11.))
        .rounded_bl(px(11.))
        .bg(theme.sidebar)
}

/// The conversation column beside the sidebar.
pub fn main(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(0.))
        .min_h(px(0.))
        .bg(theme.background)
}

/// A full-window backdrop under a modal. Add the tint and the click handler.
pub fn backdrop(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        // An overlay owns the mouse: hitboxes behind it — the transcript's
        // scroll container, the sidebar — must not take hover, clicks or
        // wheel events. Without this, scrolling the model picker also
        // scrolled the transcript behind it (gpui routes ScrollWheel to the
        // hitboxes under the cursor, front to back, unless one occludes).
        .occlude()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
}

/// The standard dim used behind modal panels.
pub fn backdrop_tint() -> gpui::Hsla {
    rgba(0x00000022).into()
}

/// A centred modal panel: surface, hairline, shadow, and clicks that do not
/// fall through to the backdrop.
pub fn modal(theme: &Theme, width: f32, id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(width))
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
}

/// A horizontal hairline for lists and menus.
pub fn divider(theme: &Theme) -> Div {
    div().h(px(1.)).w_full().bg(theme.border)
}

/// A menu panel anchored near the titlebar.
pub fn menu(theme: &Theme, width: f32, id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_col()
        .gap(px(1.))
        .p(px(6.))
        .w(px(width))
        .rounded(px(10.))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(shadow(theme))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
}

/// The id helper so callers can put a stable element id on a shell piece.
pub fn element_id(value: impl Into<SharedString>) -> gpui::ElementId {
    gpui::ElementId::from(value.into())
}

/// One entry of a right-click context menu.
#[derive(Clone)]
pub struct MenuItem {
    pub id: String,
    pub label: String,
    /// Right-aligned hint, usually a shortcut; none for most entries.
    pub hint: Option<String>,
    /// Red text — a destructive action.
    pub danger: bool,
    /// Draw a separator above this entry.
    pub separator_before: bool,
    /// Disabled entries render muted, carry their reason as the hint, and
    /// never run — the palette's validity rule, on a menu.
    pub enabled: bool,
    /// A glyph from the vendored icon set, drawn before the label.
    pub icon: Option<&'static str>,
}

impl MenuItem {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            hint: None,
            danger: false,
            separator_before: false,
            enabled: true,
            icon: None,
        }
    }

    /// Right-aligned hint text, e.g. a shortcut.
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Marks the entry destructive (red text).
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    /// Draws a separator above the entry.
    pub fn separated(mut self) -> Self {
        self.separator_before = true;
        self
    }

    /// Marks the entry disabled: muted, never run. Pair with a [`Self::hint`]
    /// saying why.
    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    /// Draws a glyph from the vendored icon set before the label.
    pub fn icon(mut self, name: &'static str) -> Self {
        self.icon = Some(name);
        self
    }
}

/// A right-click menu anchored at the pointer over a dismissing backdrop.
///
/// Selection lives with the host: it passes `selected`, moves it with the
/// keyboard, and runs the chosen id through `on_run`; `on_close` fires for a
/// click on the backdrop. Callers clamp `position` to their viewport.
pub fn context_menu<Host: 'static>(
    theme: &Theme,
    position: Point<Pixels>,
    items: &[MenuItem],
    selected: usize,
    cx: &mut Context<Host>,
    on_run: impl Fn(&mut Host, &str, &mut Window, &mut Context<Host>) + Clone + 'static,
    on_close: impl Fn(&mut Host, &ClickEvent, &mut Window, &mut Context<Host>) + Clone + 'static,
) -> Stateful<Div> {
    // One context menu at a time, so a single stable id is enough.
    const MENU_ID: &str = "context-menu";
    let mut panel = div()
        .id(MENU_ID)
        .absolute()
        .left(position.x)
        .top(position.y)
        .flex()
        .flex_col()
        .gap(px(1.))
        .py(px(4.))
        .px(px(4.))
        .w(px(210.))
        .rounded(px(10.))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(shadow(theme))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation());

    for (index, item) in items.iter().enumerate() {
        if item.separator_before {
            panel = panel.child(div().h(px(1.)).mx(px(6.)).my(px(3.)).bg(theme.border));
        }
        let run = on_run.clone();
        let item_id = item.id.clone();
        let label = item.label.clone();
        let hint = item.hint.clone();
        let danger = item.danger;
        let enabled = item.enabled;
        let item_icon = item.icon;
        panel = panel.child(
            div()
                .id(element_id(format!("{MENU_ID}-{item_id}")))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .h(px(26.))
                .px(px(8.))
                .rounded(px(6.))
                .text_size(px(13.))
                .text_color(if !enabled {
                    theme.text_placeholder
                } else if danger {
                    theme.error
                } else {
                    theme.text
                })
                .when(index == selected, |row| row.bg(theme.surface_hover))
                .when(enabled, |row| {
                    row.cursor_pointer()
                        .hover(|style| style.bg(theme.surface_hover))
                })
                .on_click(
                    cx.listener(move |host: &mut Host, _: &ClickEvent, window, cx| {
                        // A disabled entry never runs — and never closes the
                        // menu, so the reason in its hint stays readable.
                        if enabled {
                            run(host, &item_id, window, cx);
                        }
                    }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .when_some(item_icon, |left, name| {
                            left.child(icon(
                                name,
                                13.,
                                if enabled {
                                    theme.text
                                } else {
                                    theme.text_placeholder
                                },
                            ))
                        })
                        .child(label),
                )
                .when_some(hint, |row, hint| {
                    row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_placeholder)
                            .child(hint),
                    )
                }),
        );
    }

    backdrop(element_id(format!("{MENU_ID}-backdrop")))
        .on_click(cx.listener(on_close))
        .child(panel)
}

/// The content column shared by the transcript and the composer.
pub fn content_column() -> Div {
    div().flex_1().min_w(px(0.)).max_w(px(780.)).px(px(22.))
}
