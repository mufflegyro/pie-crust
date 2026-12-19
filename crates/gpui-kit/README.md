# gpui-kit

Reusable pieces for small macOS apps built on GPUI, extracted from
Pie Crust. The host owns its state and actions; the kit owns the frame,
the widgets and the palette.

## Modules

| Module | What it gives you |
| --- | --- |
| `theme` | The light palette (`Theme`, `theme::light()`), following PiCode's tokens. |
| `assets` | Hugeicons SVGs, an embeddable `AssetSource`, and `icon(name, size, color)`. |
| `text_input` | Multi-line and single-line editor: IME, selection, clipboard, undo, macOS keys. |
| `fuzzy` | Case-insensitive scoring and `rank`, best match first. |
| `format` | Token counts, clock times, relative times. |
| `markdown` | Pulldown-cmark subset → `Block`/`Span` (paragraphs, headings, code with fence language, lists, quotes, tables). |
| `markdown_view` | GPUI rendering for those blocks, with drag selection and highlighted code cards. |
| `syntax` | Syntect + two-face highlighting for fenced code: alias map, lazy load, per-block cache, size caps. |
| `selectable_text` | A read-only text element that shapes runs and paints a selection. |
| `transcript` | The row model any agent client shares: prompts, replies, thinking, tools, notices, tones. |
| `transcript_view` | Renders rows as turns: activity folding, streaming, stats, selection and copy. |
| `components` | Icon button, glyph, menu row, rail button, picker row, spinner, shadow. |
| `shell` | Chrome band, titlebar, rail, card frame, sidebar/main, backdrop, modal, menu, constants. |
| `palette` | `Item`, `Section`, fuzzy `filter`, and the command-palette overlay. |

## Wiring an app

```toml
[dependencies]
gpui = "=0.2.2"
gpui-kit = { path = "../pie-crust/crates/gpui-kit" }
```

```rust
use gpui_kit::{assets, text_input, theme, shell};

Application::new()
    .with_assets(assets::Assets)
    .run(|cx| {
        text_input::bind_keys(cx);
        // bind your own actions; text fields use text_input::KEY_CONTEXT
    });
```

The window frame is a few pieces:

```rust
let theme = theme::light();
let root = shell::app_root(&theme)
    .font_family(".SystemUIFont")
    .text_color(theme.text)
    .child(
        shell::titlebar(&theme)
            .child(div().w(px(shell::TITLEBAR_BUTTONS_LEADING)))
            .child(title)
            .child(div().flex_1())
            .child(menu_button),
    )
    .child(
        shell::body()
            .child(shell::rail().child(home_button).child(div().flex_1()))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.))
                    .pr(px(shell::CARD_INSET))
                    .pb(px(shell::CARD_INSET))
                    .child(
                        shell::card(&theme).child(
                            shell::card_inner()
                                .child(shell::sidebar(&theme, 260.).child(sidebar))
                                .child(
                                    shell::main(&theme)
                                        .child(content)
                                        .child(composer),
                                ),
                        ),
                    ),
            ),
    );
```

`shell::modal(&theme, 400., "my-panel")` and `shell::backdrop("my-backdrop")`
give the standard dialog, and `shell::menu(&theme, 260., "my-menu")` the
titlebar menu panel.

## Command palette

Keep four things in the host: a `TextInput` entity, the query string, the
selected index, and a `ScrollHandle`.

```rust
// Items carry a namespaced id; the host turns it back into an action.
let items = vec![gpui_kit::palette::Item {
    id: "cmd:new-chat".into(),
    title: "New chat".into(),
    detail: String::new(),
    icon: "add-01",
    section: gpui_kit::palette::Section::Commands,
    keywords: "start fresh".into(),
}];

let matches = gpui_kit::palette::filter(&items, &query);
let overlay = gpui_kit::palette::overlay(
    &theme,
    gpui_kit::palette::Palette {
        input: filter_input.clone(),
        query: &query,
        items: matches,
        selection,
        scroll: &scroll,
    },
    cx,
    |host, id, window, cx| host.run_item(id, window, cx),
    |host, _, window, cx| host.close_palette(window, cx),
);
```

Open it on ⇧⌘P, move with Up/Down (`scroll_to_item` on the handle), run with
Return, close with Escape. The overlay draws the search field, section
headings, highlight, empty state and the key hint.

## Transcript

The transcript is data plus one entity the host owns:

```rust
let state = cx.new(|_| gpui_kit::transcript_view::TranscriptState::default());
let focus = cx.focus_handle(); // ⌘C target once a drag starts
```

Pass both to the view each frame, along with the rows, the scroll handle, the
busy flag and an optional empty-state element:

```rust
gpui_kit::transcript_view::view(
    rows,
    &scroll,
    &state,
    empty,          // Option<AnyElement>, drawn when rows are empty
    &focus,
    busy,
    &theme,
    cx,
)
```

The view groups rows into turns, folds reasoning and tool work into one
Activity card (five newest steps while live, `+N more` once finished), lifts
the final answer out, and draws per-turn stats. Re-create the entity when the
session changes (`TranscriptState::clear`) so expansion and selection do not
leak across chats.

Prose and code blocks are drag-selectable. A drag focuses `focus`, so ⌘C can
copy the selection when the host binds it; otherwise the composer keeps focus
and ⌘C stays with the text field. Each reply's copy button copies the
selection when it lives in that reply, the whole reply otherwise, and shows a
check for 1.5 s. A host that wants ⌘C itself reads
`state.read(cx).selected_text()`.

### Layout invariants

The transcript lives inside `overflow_y_scroll`. Two rules keep the scroll
maximum honest:

- **The scroll content and the content column are plain blocks.** Never make
  either a flex column: a flex column is sized against the viewport's available
  height, its rows shrink to fit, and the reported content height comes up
  short. The view then sits at its scroll maximum while the newest reply is
  still clipped below. Space the turns with margins, not a flex `gap`.
- **Center with a flex row, not auto margins.** The wrapper may be
  `flex().justify_center()`, but do not center a `w_full().max_w(780.)` column
  with `mx_auto()`: its percentage-width children then resolve against the
  wrapper, so prose stops wrapping at the column and runs past the window when
  it is resized.

`a_following_transcript_starts_at_the_end` guards both: it uses an 1100 px host
(wider than the 780 px column) and asserts the **last answer's text is inside
the viewport at the scroll end**, not merely that the offset equals the
maximum. A short scroll maximum still satisfies the offset check.

## Notes

- GPUI is pinned to `=0.2.2`; the app that consumes this enables
  `runtime_shaders`.
- Icons are vendored individually in `assets/icons` and listed in
  `src/assets.rs`, so a bundle only carries the glyphs it uses.
- The palette caps rendered matches at `palette::MAX_ITEMS` (50).
- Hugeicons are MIT; the text field started from GPUI's `input` example and
  pi-gpui (MIT).
