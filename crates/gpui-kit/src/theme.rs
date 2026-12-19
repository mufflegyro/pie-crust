//! The app's palettes: `light()`, `dark()`, and the frame's `CurrentTheme`.
//!
//! The light appearance keeps macOS's own window backgrounds: white for the
//! conversation, a faint grey for the window chrome and the sidebar, and a
//! near-black for the composer's prominent action. Hairlines carry the card
//! instead of shadows, except under the composer.

use gpui::{Hsla, rgb, rgba};

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// The conversation pane and the card itself.
    pub background: Hsla,
    /// The window band behind the traffic lights, the icon rail, and the frame.
    pub chrome: Hsla,
    /// The sessions sidebar's tint.
    pub sidebar: Hsla,
    /// The composer box and popovers.
    pub surface: Hsla,
    /// Fenced code blocks: the card's ground, header strip included.
    /// White in light mode so the card reads as a hairline-outlined sheet
    /// on the pane instead of a grey slab; dark mode lifts it a step like
    /// the other raised surfaces.
    pub code_block: Hsla,
    pub surface_hover: Hsla,
    /// The selected session row.
    pub row_highlight: Hsla,
    /// The selected icon in the rail.
    pub rail_selection: Hsla,
    pub border: Hsla,
    /// Floating pickers and popovers, which sit over undimmed content: a
    /// step clearer than the hairline `border` so the panel's edge reads on
    /// the white pane without a backdrop tint behind it.
    pub popover_border: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_placeholder: Hsla,
    /// The grey disc painted where a traffic light sits while the window
    /// is inactive (the native buttons hide; see the app's appkit module).
    pub inactive_button: Hsla,
    /// Cursor, selection, and primary actions.
    pub accent: Hsla,
    /// Inline links in Markdown prose, held to body-text contrast.
    pub link: Hsla,
    pub user_bubble: Hsla,
    pub user_bubble_text: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
    pub composer_stroke: Hsla,
    pub shadow: Hsla,
    /// The review pane's diff: added and deleted row tints, their text for
    /// the totals, and the muted hunk headers.
    pub diff_add_bg: Hsla,
    pub diff_add_text: Hsla,
    pub diff_del_bg: Hsla,
    pub diff_del_text: Hsla,
    pub diff_hunk: Hsla,
}

pub fn light() -> Theme {
    Theme {
        background: rgb(0xffffff).into(),
        chrome: rgb(0xf2f2f2).into(),
        sidebar: rgb(0xf7f7f7).into(),
        surface: rgb(0xffffff).into(),
        code_block: rgb(0xffffff).into(),
        surface_hover: rgb(0xefefef).into(),
        row_highlight: rgba(0x0000000e).into(),
        rail_selection: rgb(0xe5e5e5).into(),
        border: rgb(0xe6e6e6).into(),
        popover_border: rgba(0x0000002e).into(),
        text: rgb(0x1d1d1f).into(),
        text_muted: rgba(0x00000080).into(),
        text_placeholder: rgba(0x00000047).into(),
        inactive_button: rgb(0xd2d2d2).into(),
        accent: rgb(0x0a7aff).into(),
        link: rgb(0x0066cc).into(),
        user_bubble: rgb(0xe7f3ff).into(),
        user_bubble_text: rgb(0x1d1d1f).into(),
        warning: rgb(0xb26b00).into(),
        error: rgb(0xd70015).into(),
        composer_stroke: rgba(0x0000001a).into(),
        shadow: rgba(0x00000012).into(),
        diff_add_bg: rgb(0xdafbee).into(),
        diff_add_text: rgb(0x1a7f37).into(),
        diff_del_bg: rgb(0xffebe9).into(),
        diff_del_text: rgb(0xcf2222).into(),
        diff_hunk: rgba(0x00000066).into(),
    }
}

/// The dark appearance, following macOS dark surfaces: not-inverted greys
/// (the chrome band lifts slightly instead of sinking), a card a step above
/// the window, and the system's dark-mode accent. The four text colors are
/// contrast-checked against their backgrounds by `scripts/contrast.py`.
pub fn dark() -> Theme {
    Theme {
        background: rgb(0x1c1c1e).into(),
        chrome: rgb(0x232325).into(),
        sidebar: rgb(0x252527).into(),
        surface: rgb(0x28282a).into(),
        code_block: rgb(0x28282a).into(),
        surface_hover: rgb(0x323234).into(),
        row_highlight: rgba(0xffffff14).into(),
        rail_selection: rgb(0x3a3a3c).into(),
        border: rgb(0x3a3a3c).into(),
        popover_border: rgba(0xffffff2e).into(),
        text: rgb(0xf5f5f7).into(),
        text_muted: rgba(0xffffff99).into(),
        text_placeholder: rgba(0xffffff73).into(),
        inactive_button: rgb(0x636367).into(),
        accent: rgb(0x0a84ff).into(),
        link: rgb(0x4da3ff).into(),
        user_bubble: rgb(0x17324d).into(),
        user_bubble_text: rgb(0xf5f5f7).into(),
        warning: rgb(0xffa51f).into(),
        error: rgb(0xff453a).into(),
        composer_stroke: rgba(0xffffff29).into(),
        shadow: rgba(0x00000080).into(),
        diff_add_bg: rgb(0x16281e).into(),
        diff_add_text: rgb(0x3fb950).into(),
        diff_del_bg: rgb(0x2c1618).into(),
        diff_del_text: rgb(0xf85149).into(),
        diff_hunk: rgba(0xffffff73).into(),
    }
}

/// The theme the app root resolved for the current frame.
///
/// Most surfaces receive their `&Theme` as a parameter, handed down from the
/// root's `render`. This global exists only for leaf paint code that has no
/// owner in the call chain — the text input shapes and paints itself from
/// `cx` alone — so it reads the root's resolution here instead of reaching
/// for a module-level constant. The root sets it once per frame, and only
/// when the resolved theme actually changes.
#[derive(Clone)]
pub struct CurrentTheme(pub Theme);

impl gpui::Global for CurrentTheme {}
