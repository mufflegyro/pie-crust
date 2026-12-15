//! A command palette: fuzzily filtered items in labelled sections, with
//! keyboard selection owned by the host.
//!
//! The host builds [`Item`]s, filters them with [`filter`], keeps the query,
//! selection and scroll handle, and supplies two callbacks: run an item, close
//! the palette. Everything else — the sheet, the search field, the section
//! headings, the highlight and the footer hint — lives here.

use gpui::{
    AnyElement, ClickEvent, Context, Entity, MouseButton, ScrollHandle, SharedString, Styled,
    Window, div, prelude::*, px, rgba,
};

use crate::assets::icon;
use crate::fuzzy;
use crate::shell::{self, TITLEBAR_HEIGHT};
use crate::text_input::TextInput;
use crate::theme::Theme;

/// Cap on the rendered matches, so a long session list cannot make every
/// keystroke lay out hundreds of rows.
pub const MAX_ITEMS: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Commands,
    Sessions,
    Projects,
}

#[derive(Clone, Debug)]
pub struct Item {
    /// What the host receives back when the item is run.
    pub id: String,
    pub title: String,
    pub detail: String,
    pub icon: &'static str,
    pub section: Section,
    /// Extra searchable words; never shown.
    pub keywords: String,
}

/// Narrows the list with the fuzzy matcher. An empty query keeps the order.
pub fn filter<'a>(items: &'a [Item], query: &str) -> Vec<&'a Item> {
    fuzzy::rank(query, items, |item| {
        format!("{} {} {}", item.title, item.detail, item.keywords)
    })
    .into_iter()
    .take(MAX_ITEMS)
    .collect()
}

/// The bits of palette state the host owns.
pub struct Palette<'a> {
    pub input: Entity<TextInput>,
    pub query: &'a str,
    pub items: Vec<&'a Item>,
    pub selection: usize,
    pub scroll: &'a ScrollHandle,
}

/// The whole palette: a dimmed backdrop, the sheet, the filter, the matches and
/// the key hint. `on_run` receives the item's id; `on_close` fires on Escape's
/// click equivalent and on the backdrop.
pub fn overlay<Host: 'static>(
    theme: &Theme,
    palette: Palette<'_>,
    cx: &mut Context<Host>,
    on_run: impl Fn(&mut Host, &str, &mut Window, &mut Context<Host>) + Clone + 'static,
    on_close: impl Fn(&mut Host, &ClickEvent, &mut Window, &mut Context<Host>) + Clone + 'static,
) -> AnyElement {
    let selection = palette.selection.min(palette.items.len().saturating_sub(1));
    let searching = !palette.query.trim().is_empty();

    let mut list = div()
        .id("palette-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .max_h(px(340.))
        .overflow_y_scroll()
        .track_scroll(palette.scroll)
        .p(px(6.));

    if palette.items.is_empty() {
        list = list.child(
            div()
                .p(px(12.))
                .text_size(px(12.))
                .text_color(theme.text_muted)
                .child(format!("Nothing matches “{}”.", palette.query.trim())),
        );
    }

    let mut section = None;
    for (index, item) in palette.items.iter().enumerate() {
        if !searching && section != Some(item.section) {
            section = Some(item.section);
            list = list.child(section_label(item.section, theme));
        }
        let id = item.id.clone();
        let run = on_run.clone();
        list = list.child(
            palette_row(item, index == selection, theme).on_click(cx.listener(
                move |host: &mut Host, _: &ClickEvent, window, cx| {
                    run(host, &id, window, cx);
                },
            )),
        );
    }

    let panel = div()
        .id("palette-panel")
        .w(px(640.))
        .flex()
        .flex_col()
        .rounded(px(14.))
        .bg(theme.surface)
        .border_1()
        .border_color(theme.border)
        .shadow(crate::components::shadow(theme))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.))
                .h(px(46.))
                .px(px(12.))
                .border_b_1()
                .border_color(theme.border)
                .child(icon("search-01", 14., theme.text_placeholder))
                .child(div().flex_1().min_w(px(0.)).child(palette.input)),
        )
        .child(list)
        .child(
            div()
                .h(px(30.))
                .px(px(12.))
                .flex()
                .items_center()
                .text_size(px(11.))
                .text_color(theme.text_placeholder)
                .child("↑↓ to move · ↵ to run · esc to close"),
        );

    let close = on_close;
    shell::backdrop("palette-backdrop")
        .items_start()
        .bg(rgba(0x00000011))
        .pt(px(TITLEBAR_HEIGHT + 34.))
        .on_click(
            cx.listener(move |host: &mut Host, event: &ClickEvent, window, cx| {
                close(host, event, window, cx);
            }),
        )
        .child(panel)
        .into_any_element()
}

fn section_label(section: Section, theme: &Theme) -> gpui::Div {
    let label = match section {
        Section::Commands => "Commands",
        Section::Sessions => "Chats",
        Section::Projects => "Projects",
    };
    div()
        .px(px(10.))
        .pt(px(8.))
        .pb(px(4.))
        .text_size(px(10.))
        .text_color(theme.text_placeholder)
        .child(label)
}

fn palette_row(item: &Item, selected: bool, theme: &Theme) -> gpui::Stateful<gpui::Div> {
    let detail = item.detail.clone();
    div()
        .id(SharedString::from(format!("palette-{}", item.id)))
        .flex()
        .items_center()
        .gap(px(10.))
        .h(px(34.))
        .px(px(10.))
        .rounded(px(7.))
        .cursor_pointer()
        .when(selected, |row| row.bg(theme.surface_hover))
        .hover(|style| style.bg(theme.surface_hover))
        .child(icon(item.icon, 14., theme.text_muted))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .text_size(px(13.))
                .text_color(theme.text)
                .child(item.title.clone()),
        )
        .when(!detail.is_empty(), |row| {
            row.child(
                div()
                    .max_w(px(300.))
                    .truncate()
                    .text_size(px(11.))
                    .text_color(theme.text_placeholder)
                    .child(detail),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, title: &str, keywords: &str) -> Item {
        Item {
            id: id.to_string(),
            title: title.to_string(),
            detail: String::new(),
            icon: "folder-02",
            section: Section::Commands,
            keywords: keywords.to_string(),
        }
    }

    #[test]
    fn an_empty_query_keeps_the_order_and_caps_the_list() {
        let items: Vec<Item> = (0..(MAX_ITEMS + 10))
            .map(|index| item(&format!("id{index}"), &format!("Task {index}"), ""))
            .collect();
        let filtered = filter(&items, "");
        assert_eq!(filtered.len(), MAX_ITEMS);
        assert_eq!(filtered[0].id, "id0");
    }

    #[test]
    fn the_query_searches_titles_and_hidden_keywords() {
        let rename = item("rename", "Rename session", "title change");
        let quit = item("quit", "Quit", "exit");
        let items = vec![rename, quit];
        let filtered = filter(&items, "chang");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "rename");
        let nothing: &[Item] = &[];
        assert!(filter(nothing, "anything").is_empty());
    }
}
