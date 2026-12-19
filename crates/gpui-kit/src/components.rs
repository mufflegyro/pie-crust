//! Small reusable widgets: icon buttons, menu rows, the rail, the picker row,
//! shadows and the sidebar spinner.

use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, BoxShadow, ClickEvent, Div, ElementId, Hsla, IntoElement, Pixels,
    Styled, Window, div, point, prelude::*, px,
};

use crate::assets::icon;
use crate::theme::Theme;

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn icon_button(
    id: impl Into<ElementId>,
    name: &str,
    icon_size: f32,
    color: Hsla,
    hover_bg: Hsla,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.))
        .rounded(px(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .on_click(on_click)
        .child(icon(name, icon_size, color))
}

pub fn icon_glyph(name: &str, icon_size: f32, color: Hsla, button: f32) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(button))
        .child(icon(name, icon_size, color))
}

pub fn menu_row(
    id: impl Into<ElementId>,
    name: &'static str,
    label: impl Into<gpui::SharedString>,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(9.))
        .h(px(30.))
        .px(px(8.))
        .rounded(px(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(theme.surface_hover))
        .on_click(on_click)
        .child(icon(name, 14., theme.text_muted))
        .child(div().text_size(px(13.)).text_color(theme.text).child(label))
}

pub fn rail_button(
    id: &'static str,
    name: &'static str,
    selected: bool,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(36.))
        .rounded(px(9.))
        .cursor_pointer()
        .when(selected, |button| button.bg(theme.rail_selection))
        .hover(move |style| style.bg(theme.rail_selection.opacity(0.55)))
        .on_click(on_click)
        .child(icon(
            name,
            17.,
            if selected {
                theme.text
            } else {
                theme.text_muted
            },
        ))
}

pub fn shadow(theme: &Theme) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: theme.shadow,
        offset: point(px(0.), px(4.)),
        blur_radius: px(10.),
        spread_radius: px(0.),
    }]
}

/// One animated braille spinner, shared by every surface that shows one. Only
/// the animation id and the metrics differ; the frames live here once. A
/// `frame_size` gives the spinner a fixed square so the row around it keeps
/// its height while it spins.
pub fn braille_spinner(
    id: &'static str,
    text_size: Pixels,
    frame_size: Option<Pixels>,
    theme: &Theme,
) -> impl IntoElement {
    let element = div().text_size(text_size).text_color(theme.accent);
    let element = match frame_size {
        Some(size) => element.size(size),
        None => element,
    };
    // Reduce motion: the first frame reads as a static glyph instead of
    // cycling — the indicator stays, the movement goes.
    if !crate::motion::allowed() {
        return element.child(SPINNER_FRAMES[0]).into_any_element();
    }
    element
        .with_animation(
            id,
            Animation::new(Duration::from_millis(720)).repeat(),
            |element, delta| {
                let index =
                    ((delta * SPINNER_FRAMES.len() as f32) as usize).min(SPINNER_FRAMES.len() - 1);
                element.child(SPINNER_FRAMES[index])
            },
        )
        .into_any_element()
}

pub fn spinner(theme: &Theme) -> impl IntoElement {
    braille_spinner("sidebar-spinner", px(10.), None, theme)
}

/// A dot that breathes: opacity oscillates between 35% and full on a
/// 1.4 s cycle. The running/loading indicator in the sidebar's and the
/// tab strip's dot language — same element as the failed/unseen dots,
/// one step alive. Reduce motion holds it at full opacity (the
/// indicator stays, the movement goes — the spinner's rule).
pub fn pulsing_dot(id: &'static str, color: Hsla) -> impl IntoElement {
    pulsing_dot_sized(id, color, px(8.))
}

/// [`pulsing_dot`] at a chosen size, for surfaces whose static dots are
/// smaller (the activity card's 5px status dots).
pub fn pulsing_dot_sized(id: &'static str, color: Hsla, size: Pixels) -> impl IntoElement {
    // `flex_none`: a dot must never be squeezed by its neighbours (the
    // tab chip's truncating title once clipped it to a sliver).
    let dot = div().size(size).flex_none().rounded_full().bg(color);
    if !crate::motion::allowed() {
        return dot.into_any_element();
    }
    dot.with_animation(
        id,
        Animation::new(Duration::from_millis(1400)).repeat(),
        |dot, delta| {
            // Triangle wave: fade down, then back up, once per cycle.
            let phase = if delta < 0.5 {
                delta * 2.
            } else {
                2. - delta * 2.
            };
            dot.opacity(0.35 + 0.65 * phase)
        },
    )
    .into_any_element()
}
/// One row of a picker list: a dot marking the current choice, the label at
/// body size, and a muted detail trailing it. The selection (arrow keys or
/// hover) is the row's fill; the current row is the accent dot — no accent
/// bar down the edge, which read as a second list marker beside the dot.
pub fn picker_row(
    id: String,
    label: String,
    detail: String,
    current: bool,
    selected: bool,
    theme: &Theme,
) -> gpui::Stateful<Div> {
    div()
        .id(gpui::SharedString::from(id))
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .pl(px(8.))
        .pr(px(10.))
        .py(px(6.))
        .rounded(px(7.))
        // 20 px leading locks every row at 32 px, the reference's rhythm.
        .line_height(px(20.))
        .cursor_pointer()
        .when(current, |row| row.bg(theme.row_highlight))
        .when(selected, |row| row.bg(theme.surface_hover))
        .hover(|style| style.bg(theme.surface_hover))
        .child(
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap(px(8.))
                .min_w(px(0.))
                .child(
                    div()
                        .flex_shrink_0()
                        .size(px(5.))
                        .rounded_full()
                        .bg(if current {
                            theme.accent
                        } else {
                            theme.text_placeholder.opacity(0.6)
                        }),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(13.))
                        .text_color(theme.text)
                        .child(label),
                ),
        )
        .child(
            div()
                .max_w(px(190.))
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .truncate()
                .child(detail),
        )
}
