//! Regression: the review pane's tree column must stay inside the pane
//! at every pane width. The diff column once held its unwrapped content
//! width (GPUI's content-based automatic minimum size under
//! `Overflow::Visible`) and pushed the tree clean off the pane's right
//! edge — the files pane vanished for most of a drag while the diff ran
//! past the edge. The diff-area wrapper now clips x-overflow
//! (`min_w(0)` + `overflow_hidden()`), making its automatic minimum 0.

use gpui::{Render, ScrollHandle, Styled, Window, div, prelude::*, px};
use gpui_kit::diff::{parse_unified, plain_diff, view as diff_view, view_text as diff_view_text};
use gpui_kit::theme::Theme;

struct Host {
    pane_w: f32,
    scroll: ScrollHandle,
    theme: Theme,
    text: String,
}

impl Render for Host {
    fn render(&mut self, _w: &mut Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let parsed = parse_unified(&self.text);
        // The production column-mode chain (review_body): diff area
        // (flex_1) beside a fixed-width tree column, in a fixed-width
        // pane. Tree width follows the same rule as tree_width() Column.
        let tree_w = if self.pane_w >= 560. {
            300.
        } else {
            (self.pane_w * 0.45).clamp(240., 300.)
        }
        .min((self.pane_w - 320.).max(240.));
        div().w(px(1600.)).h(px(500.)).flex().flex_row().child(
            div()
                .debug_selector(|| "pane".to_string())
                .w(px(self.pane_w))
                .flex_shrink_0()
                .flex()
                .flex_row()
                .h_full()
                .child(div().w(px(5.)).flex_shrink_0())
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .debug_selector(|| "body".to_string())
                                .flex()
                                .flex_row()
                                .flex_1()
                                .min_h(px(0.))
                                .child(
                                    // review_diff_area's wrapper: the
                                    // fix lives here.
                                    div()
                                        .debug_selector(|| "diffarea".to_string())
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .min_h(px(0.))
                                        .overflow_hidden()
                                        .child(diff_view(&parsed, &self.theme, &self.scroll)),
                                )
                                .child(
                                    div()
                                        .debug_selector(|| "treecol".to_string())
                                        .w(px(tree_w))
                                        .flex_shrink_0()
                                        .border_l_1()
                                        .child(
                                            div()
                                                .debug_selector(|| "treebox".to_string())
                                                .w_full()
                                                .child("Filter files…"),
                                        ),
                                ),
                        ),
                ),
        )
    }
}

fn sample() -> String {
    let mut s = String::from("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,4 @@ fn main()\n");
    for i in 0..10 {
        s.push_str(&format!(
            " context line {i} with some reasonably long text content here to wrap around please\n"
        ));
    }
    s.push_str(&format!("-removed {}\n", "y".repeat(120)));
    s.push_str(&format!("+added {}\n", "z".repeat(160)));
    s
}

#[gpui::test]
fn the_tree_column_stays_inside_the_pane_at_every_width(cx: &mut gpui::TestAppContext) {
    for pane_w in [900., 700., 620., 560.] {
        let (_h, cx2) = cx.add_window_view(move |_w, _cx| Host {
            pane_w,
            scroll: ScrollHandle::new(),
            theme: gpui_kit::theme::light(),
            text: sample(),
        });
        let pane = cx2.debug_bounds("pane").expect("pane bounds");
        let tree = cx2.debug_bounds("treecol").expect("tree bounds");
        let right = tree.origin.x + tree.size.width - pane.origin.x;
        assert!(
            right <= pane.size.width + px(1.),
            "pane {pane_w}px: tree right edge at {right:.0} is outside the pane {:?}",
            pane.size.width
        );
        // And the diff area actually received the remaining width.
        let diff = cx2.debug_bounds("diffarea").expect("diff bounds");
        assert!(
            diff.size.width > px(0.),
            "pane {pane_w}px: diff area collapsed to {:?}",
            diff.size
        );
    }
}

/// The plain-file preview (`view_text`) shares the diff's line cell and
/// wrap rules; it renders from the prebuilt `plain_diff` line table rather
/// than re-parsing the text per frame.
struct PreviewHost {
    pane_w: f32,
    scroll: ScrollHandle,
    theme: Theme,
    diff: gpui_kit::diff::Diff,
}

impl Render for PreviewHost {
    fn render(&mut self, _w: &mut Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div().w(px(1600.)).h(px(500.)).flex().flex_row().child(
            div()
                .debug_selector(|| "previewpane".to_string())
                .w(px(self.pane_w))
                .flex_shrink_0()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .h_full()
                .overflow_hidden()
                .child(diff_view_text(&self.diff, &self.theme, &self.scroll)),
        )
    }
}

#[gpui::test]
fn a_text_preview_renders_from_a_prebuilt_line_table_inside_the_pane(
    cx: &mut gpui::TestAppContext,
) {
    for pane_w in [300., 180.] {
        let (_h, cx2) = cx.add_window_view(move |_w, _cx| {
            let text = format!("fn main() {{\n\t{}\n}}", "a_long_identifier + ".repeat(40));
            PreviewHost {
                pane_w,
                scroll: ScrollHandle::new(),
                theme: gpui_kit::theme::light(),
                diff: plain_diff(&text),
            }
        });
        let pane = cx2.debug_bounds("previewpane").expect("pane bounds");
        assert!(pane.size.height > px(0.), "pane {pane_w}px rendered");
        assert!(
            pane.size.width <= px(pane_w + 1.),
            "pane {pane_w}px: preview overran the pane ({:?})",
            pane.size.width
        );
    }
}
