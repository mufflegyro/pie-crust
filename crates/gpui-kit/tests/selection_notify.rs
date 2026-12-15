//! A drag must not re-render the transcript for pointer moves that do not
//! change what is selected.
//!
//! Every render rebuilds the whole transcript, and at the 250-message history
//! cap that costs ~12 ms — about three quarters of a 60 Hz frame. A drag whose
//! pointer moves within one character changes nothing visible, so it must not
//! dirty the view.

use std::rc::Rc;

use gpui::{
    Context, Entity, IntoElement, Modifiers, MouseButton, ParentElement, Render, ScrollHandle,
    Styled, div, point, prelude::*, px,
};
use gpui_kit::theme;
use gpui_kit::transcript::{Row, ToolStatus};
use gpui_kit::transcript_view::{self, TranscriptState};

struct Host {
    state: Entity<TranscriptState>,
    focus: gpui::FocusHandle,
    scroll: ScrollHandle,
    rows: Vec<Row>,
    renders: Rc<std::cell::Cell<usize>>,
}

impl Render for Host {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders.set(self.renders.get() + 1);
        div()
            .w(px(1100.))
            .h(px(700.))
            .flex()
            .flex_col()
            .child(transcript_view::view(
                &self.rows,
                &self.scroll,
                &self.state,
                None,
                None,
                &self.focus,
                false,
                &theme::light(),
                cx,
            ))
    }
}

fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for index in 0..8 {
        rows.push(Row::User {
            text: format!("question {index}: {}", "word ".repeat(14)),
            attachments: Vec::new(),
            persisted: true,
        });
        rows.push(Row::Tool {
            id: format!("call-{index}"),
            name: "read".to_string(),
            detail: format!("/tmp/file-{index}.rs"),
            status: ToolStatus::Done,
            output: String::new(),
        });
        let body = format!("## Answer {index}\n\n{}\n", "Prose that wraps. ".repeat(12));
        rows.push(Row::Assistant {
            text: body.clone(),
            blocks: gpui_kit::markdown::parse(&body),
            parsed: true,
            streaming: false,
            output_tokens: Some(120),
            duration_ms: Some(2400),
            turn_ms: None,
            timestamp_ms: Some(1_764_000_000_000),
        });
    }
    rows
}

#[gpui::test]
fn a_drag_within_one_character_does_not_re_render(cx: &mut gpui::TestAppContext) {
    let renders = Rc::new(std::cell::Cell::new(0));
    let counter = renders.clone();
    let (host, cx) = cx.add_window_view(move |_window, cx| Host {
        state: cx.new(|_| TranscriptState::default()),
        focus: cx.focus_handle(),
        scroll: ScrollHandle::new(),
        rows: rows(),
        renders: counter,
    });

    // Park at the top and stop following, so the first bubble is in view.
    let state = host.read_with(cx, |host, _| host.state.clone());
    let scroll = host.read_with(cx, |host, _| host.scroll.clone());
    state.update(cx, |state, cx| state.set_following(false, cx));
    cx.update(|_window, cx| cx.notify(host.entity_id()));
    scroll.set_offset(point(px(0.), px(0.)));
    cx.update(|_window, cx| cx.notify(host.entity_id()));
    cx.run_until_parked();

    let bounds = cx
        .debug_bounds("text-0-0")
        .expect("the first prompt bubble is rendered");
    let origin = bounds.origin;
    let middle = origin.y + bounds.size.height / 2.;

    let before = renders.get();
    cx.simulate_mouse_down(
        point(origin.x + px(4.), middle),
        MouseButton::Left,
        Modifiers::default(),
    );
    // Twenty moves, all landing on the same character: nothing the reader can
    // see changes, so the view must not be rebuilt for each one.
    for _ in 0..20 {
        cx.simulate_mouse_move(
            point(origin.x + px(6.), middle),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
    }
    cx.run_until_parked();

    let renders_during_drag = renders.get() - before;
    assert!(
        renders_during_drag <= 2,
        "a drag that selects nothing new must not rebuild the transcript per \
         pointer move: {renders_during_drag} renders for 20 moves"
    );

    // A move that does change the selection must still repaint.
    let before = renders.get();
    cx.simulate_mouse_move(
        point(origin.x + bounds.size.width / 2., middle),
        Some(MouseButton::Left),
        Modifiers::default(),
    );
    cx.run_until_parked();
    assert!(
        renders.get() > before,
        "a move that extends the selection still repaints"
    );
    // Mid-drag there is no settled text yet; the live endpoints are the
    // selection. Ending the drag (mouse up) settles it for ⌘C.
    let live_head = host.read_with(cx, |host, cx| {
        host.state
            .read(cx)
            .selection()
            .map(|selection| selection.head)
    });
    assert!(
        live_head.is_some(),
        "the drag left a live selection to paint"
    );
    cx.simulate_mouse_up(
        point(origin.x + bounds.size.width / 2., middle),
        MouseButton::Left,
        Modifiers::default(),
    );
    cx.run_until_parked();
    let selected = host.read_with(cx, |host, cx| host.state.read(cx).selected_text());
    assert!(
        selected.is_some_and(|text| !text.is_empty()),
        "the settled drag left text for ⌘C"
    );
}
