//! Scratch frame-cost probe for the transcript view. Kept `#[ignore]` so the
//! normal suite is unaffected; run it explicitly:
//!
//! ```text
//! cargo test -p gpui-kit --test render_cost -- --ignored --nocapture
//! ```
//!
//! It measures the cost of one full re-render of the transcript at several row
//! counts. That frame cost bounds responsiveness: every scroll tick and every
//! drag frame rebuilds the whole view, so the number here is the ceiling on how
//! smooth either can feel.

use std::time::Instant;

use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, ScrollHandle, Styled, div, prelude::*, px,
};
use gpui_kit::theme;
use gpui_kit::transcript::{Row, ToolStatus};
use gpui_kit::transcript_view::{self, TranscriptState};

struct Host {
    state: Entity<TranscriptState>,
    focus: gpui::FocusHandle,
    scroll: ScrollHandle,
    rows: Vec<Row>,
    renders: std::rc::Rc<std::cell::Cell<usize>>,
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

/// `turns` prompts, each with a tool row and a markdown reply — the shape a
/// real session has.
fn rows(turns: usize) -> Vec<Row> {
    let mut rows = Vec::with_capacity(turns * 3);
    for index in 0..turns {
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
        let body = format!(
            "## Answer {index}\n\n{}\n\n- first point {}\n- second point {}\n\n```rust\nfn f() {{}}\n```\n",
            "A paragraph of prose that wraps at the transcript width. ".repeat(3),
            index,
            index
        );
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

fn measure(cx: &mut gpui::TestAppContext, turns: usize) -> (f64, f64) {
    let renders = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = renders.clone();
    let (host, cx) = cx.add_window_view(move |_window, cx| Host {
        state: cx.new(|_| TranscriptState::default()),
        focus: cx.focus_handle(),
        scroll: ScrollHandle::new(),
        rows: rows(turns),
        renders: counter,
    });

    // Warm up: first frames include shaping that later frames hit in cache.
    for _ in 0..3 {
        cx.update(|_window, cx| cx.notify(host.entity_id()));
        cx.run_until_parked();
    }

    const FRAMES: usize = 12;
    let mut samples = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let started = Instant::now();
        cx.update(|_window, cx| cx.notify(host.entity_id()));
        cx.run_until_parked();
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = samples[samples.len() / 2];
    let worst = *samples.last().unwrap();
    (median, worst)
}

/// Long replies, the way a real chat reads: every row holds ~2 KB of text.
/// Fingerprinting that text is per-frame work that scales with history, not
/// with the visible window, so it shows up here and not in the short-row probe.
fn long_rows(turns: usize) -> Vec<Row> {
    let mut rows = Vec::with_capacity(turns * 3);
    for index in 0..turns {
        rows.push(Row::User {
            text: format!("question {index}: {}", "word ".repeat(60)),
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
        let body = format!(
            "## Answer {index}\n\n{}\n",
            "A paragraph of prose that wraps at the transcript width. ".repeat(36)
        );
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

fn measure_with(
    cx: &mut gpui::TestAppContext,
    turns: usize,
    build: fn(usize) -> Vec<Row>,
) -> (f64, f64) {
    let renders = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = renders.clone();
    let (host, cx) = cx.add_window_view(move |_window, cx| Host {
        state: cx.new(|_| TranscriptState::default()),
        focus: cx.focus_handle(),
        scroll: ScrollHandle::new(),
        rows: build(turns),
        renders: counter,
    });
    for _ in 0..3 {
        cx.update(|_window, cx| cx.notify(host.entity_id()));
        cx.run_until_parked();
    }
    const FRAMES: usize = 12;
    let mut samples = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let started = Instant::now();
        cx.update(|_window, cx| cx.notify(host.entity_id()));
        cx.run_until_parked();
        samples.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (samples[samples.len() / 2], *samples.last().unwrap())
}

#[gpui::test]
#[ignore = "frame-cost probe; run explicitly with --ignored --nocapture"]
fn transcript_frame_cost_by_row_count(cx: &mut gpui::TestAppContext) {
    for turns in [4, 16, 40, 84] {
        let rows = turns * 3;
        let (median, worst) = measure(cx, turns);
        println!("short rows={rows:>3}  median={median:6.2} ms  worst={worst:6.2} ms");
        let (median, worst) = measure_with(cx, turns, long_rows);
        println!("long  rows={rows:>3}  median={median:6.2} ms  worst={worst:6.2} ms");
    }
}

/// How many renders a burst of real pointer moves during a drag causes.
/// Decides whether guarding the notify (skip when the range did not change) is
/// worth anything: if gpui already coalesces to one render per frame, it is not.
#[gpui::test]
#[ignore = "frame-cost probe; run explicitly with --ignored --nocapture"]
fn drag_extension_render_amplification(cx: &mut gpui::TestAppContext) {
    use gpui::{Modifiers, MouseButton, point};

    let renders = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = renders.clone();
    let (host, cx) = cx.add_window_view(move |_window, cx| Host {
        state: cx.new(|_| TranscriptState::default()),
        focus: cx.focus_handle(),
        scroll: ScrollHandle::new(),
        rows: rows(84),
        renders: counter,
    });

    // Scroll to the top and stop following, so the first prompt bubble is
    // actually inside the viewport and can receive the pointer.
    let state = host.read_with(cx, |host, _| host.state.clone());
    let scroll = host.read_with(cx, |host, _| host.scroll.clone());
    state.update(cx, |state, cx| state.set_following(false, cx));
    cx.update(|_window, cx| cx.notify(host.entity_id()));
    scroll.set_offset(point(px(0.), px(0.)));
    cx.update(|_window, cx| cx.notify(host.entity_id()));
    cx.run_until_parked();

    // The first prompt bubble's selectable block.
    let bounds = cx
        .debug_bounds("text-0-0")
        .expect("the first block is rendered");
    let origin = bounds.origin;
    let width = bounds.size.width;
    let height = bounds.size.height;

    cx.run_until_parked();
    let before = renders.get();

    // Press inside the block, then drag across it.
    cx.simulate_mouse_down(
        point(origin.x + px(4.), origin.y + height / 2.),
        MouseButton::Left,
        Modifiers::default(),
    );
    let after_down = renders.get();
    for step in 1..=40 {
        let x = origin.x + width * (step as f32 / 41.);
        cx.simulate_mouse_move(
            point(x, origin.y + height / 2.),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
    }
    let after_moves = renders.get();
    cx.run_until_parked();
    let after_draw = renders.get();

    let selected = host.read_with(cx, |host, cx| host.state.read(cx).selected_text());
    println!(
        "drag: press -> {} render(s); 40 moves -> {} render(s) immediately, {} total after one draw; selection={:?}",
        after_down - before,
        after_moves - after_down,
        after_draw - before,
        selected
    );
}
