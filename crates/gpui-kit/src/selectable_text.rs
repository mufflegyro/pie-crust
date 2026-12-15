//! Read-only text with drag selection, painted with the same shaped lines the
//! text field uses.
//!
//! GPUI 0.2.2 has no selectable text element, so this one owns a small layout:
//! it shapes the runs, maps a pointer position to a byte offset, paints the
//! selection behind the lines and leaves the interaction to the wrapper in
//! `markdown_view`.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, Element, ElementId, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Point, SharedString, Style, TextAlign, TextRun, Window, fill,
    point, px, size,
};

use crate::text_input::TextLayout;

#[derive(Default)]
pub(crate) struct Geometry {
    pub(crate) layout: Option<TextLayout>,
    pub(crate) bounds: Option<Bounds<Pixels>>,
}

/// The selection rectangles for one range, in text-local coordinates.
pub(crate) fn selection_quads(
    layout: &TextLayout,
    range: &Range<usize>,
    bounds: Bounds<Pixels>,
    color: gpui::Hsla,
) -> Vec<gpui::PaintQuad> {
    if range.is_empty() {
        return Vec::new();
    }
    range_quads(
        layout.position_for_offset(range.start),
        layout.position_for_offset(range.end),
        bounds,
        layout.line_height,
        color,
    )
}

/// One rectangle per line box between a selection's start and end points.
/// Shared with the text input, which paints its selection the same way.
pub(crate) fn range_quads(
    start: gpui::Point<Pixels>,
    end: gpui::Point<Pixels>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    color: gpui::Hsla,
) -> Vec<gpui::PaintQuad> {
    let mut quads = Vec::new();
    let mut row_top = start.y;
    while row_top <= end.y {
        let left = if row_top == start.y { start.x } else { px(0.) };
        let right = if row_top == end.y {
            end.x
        } else {
            bounds.size.width
        };
        if right > left {
            quads.push(fill(
                Bounds::from_corners(
                    bounds.origin + point(left, row_top),
                    bounds.origin + point(right, row_top + line_height),
                ),
                color,
            ));
        }
        row_top += line_height;
    }
    quads
}

/// A run of styled text that can be selected.
pub(crate) struct SelectableText {
    pub(crate) text: SharedString,
    pub(crate) runs: Vec<TextRun>,
    pub(crate) selected: Option<Range<usize>>,
    pub(crate) geometry: Rc<RefCell<Geometry>>,
    pub(crate) selection_color: gpui::Hsla,
    /// Fill the parent's width (prose) instead of hugging the text (a bubble).
    pub(crate) fill: bool,
    /// The type this block is set in. Carried on the element, not read from
    /// the window: a `SelectableText` is a leaf laid out by a custom
    /// `request_layout`, outside the styled-element text-style stack, so
    /// `window.text_style()` would hand it GPUI's 16 px default whatever
    /// the surrounding column declared — the transcript answered in the
    /// wrong size on the wrong leading because of exactly that.
    pub(crate) font_size: gpui::Pixels,
    pub(crate) line_height: gpui::Pixels,
}

impl IntoElement for SelectableText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text = self.text.clone();
        let runs = self.runs.clone();
        let font_size = self.font_size;
        let line_height = self.line_height;
        let fill = self.fill;
        let style = Style::default();
        // Shapes once at a wrap width and reports the used height and the
        // natural width of the text at that width.
        let shape = move |width: Option<Pixels>, window: &mut Window| -> (Pixels, Pixels) {
            let lines = window
                .text_system()
                .shape_text(text.clone(), font_size, &runs, width, None)
                .unwrap_or_default();
            let height = lines
                .iter()
                .map(|line| line.size(line_height).height)
                .fold(px(0.), |total, height| total + height)
                .max(line_height);
            let natural = lines
                .iter()
                .map(|line| line.width())
                .fold(px(0.), |widest, width| widest.max(width));
            (height, natural)
        };
        let layout_id =
            window.request_measured_layout(style, move |known, available, window, _| {
                let available_width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let (mut height, natural) = shape(available_width, window);
                // Whole pixels: a fractional max-content width (128.1) would
                // otherwise be laid out at 128, wrapping a word and painting
                // past the box that was measured for one line.
                let width = match available_width {
                    Some(limit) if fill => limit.floor(),
                    Some(limit) => natural.min(limit).ceil(),
                    None => natural.ceil(),
                };
                // Measure the height at the width that will actually be used.
                if available_width.is_none_or(|limit| width > limit) {
                    height = shape(Some(width), window).0;
                }
                size(width, height)
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let font_size = self.font_size;
        let line_height = self.line_height;
        let Ok(lines) = window.text_system().shape_text(
            self.text.clone(),
            font_size,
            &self.runs,
            Some(bounds.size.width),
            None,
        ) else {
            return;
        };
        let layout = TextLayout::new(lines.into_vec(), line_height);
        let mut geometry = self.geometry.borrow_mut();
        geometry.layout = Some(layout);
        geometry.bounds = Some(bounds);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let geometry = self.geometry.borrow();
        let Some(layout) = geometry.layout.as_ref() else {
            return;
        };
        if let Some(range) = self.selected.as_ref() {
            for quad in selection_quads(layout, range, bounds, self.selection_color) {
                window.paint_quad(quad);
            }
        }
        for (line, top) in layout.lines.iter().zip(&layout.line_tops) {
            let origin = bounds.origin + point(px(0.), *top);
            if let Err(error) = line.paint(
                origin,
                layout.line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            ) {
                eprintln!("gpui-kit: failed to paint text: {error}");
            }
        }
    }
}

/// Pointer position → byte offset in the shaped text.
pub(crate) fn offset_for_position(
    geometry: &Rc<RefCell<Geometry>>,
    position: Point<Pixels>,
) -> Option<usize> {
    let geometry = geometry.borrow();
    let bounds = geometry.bounds?;
    let layout = geometry.layout.as_ref()?;
    Some(layout.offset_for_position(position - bounds.origin))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Hsla, Render, TextRun, Window, div, font, prelude::*};

    struct Host {
        bubble: Rc<RefCell<Geometry>>,
        prose: Rc<RefCell<Geometry>>,
    }

    fn run(len: usize) -> TextRun {
        TextRun {
            len,
            font: font(".SystemUIFont"),
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }
    }

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(400.))
                .flex()
                .flex_col()
                .items_start()
                .child(
                    div()
                        .debug_selector(|| "bubble".to_string())
                        .child(SelectableText {
                            text: "code base overview".into(),
                            runs: vec![run(18)],
                            selected: None,
                            geometry: self.bubble.clone(),
                            selection_color: Hsla::default(),
                            fill: false,
                            font_size: px(14.),
                            line_height: px(22.),
                        }),
                )
                .child(div().w_full().debug_selector(|| "prose".to_string()).child(
                    SelectableText {
                        text: "hi".into(),
                        runs: vec![run(2)],
                        selected: None,
                        geometry: self.prose.clone(),
                        selection_color: Hsla::default(),
                        fill: true,
                        font_size: px(14.),
                        line_height: px(22.),
                    },
                ))
        }
    }

    #[gpui::test]
    fn a_bubble_hugs_its_text_and_prose_fills_the_width(cx: &mut gpui::TestAppContext) {
        let (_host, cx) = cx.add_window_view(|_window, _cx| Host {
            bubble: Rc::new(RefCell::new(Geometry::default())),
            prose: Rc::new(RefCell::new(Geometry::default())),
        });
        let bubble = cx.debug_bounds("bubble").expect("bubble bounds");
        assert!(
            bubble.size.width > px(100.),
            "the bubble hugs the whole line: {:?}",
            bubble.size.width
        );
        assert!(bubble.size.width < px(200.), "{:?}", bubble.size.width);
        assert_eq!(
            bubble.size.width.ceil(),
            bubble.size.width,
            "the measured width is whole pixels, so the painted wrap width matches"
        );
        assert!(
            bubble.size.height < px(40.),
            "the text stays on one line: {:?}",
            bubble.size.height
        );
        let prose = cx.debug_bounds("prose").expect("prose bounds");
        assert_eq!(prose.size.width, px(400.));
    }
}
