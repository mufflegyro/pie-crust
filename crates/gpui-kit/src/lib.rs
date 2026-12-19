//! Reusable pieces for small macOS apps built on GPUI.
//!
//! The modules here are deliberately app-agnostic: a theme and icon set, the
//! text field, fuzzy matching, display formatters, the Markdown renderer, the
//! window shell and the command palette. `pie-crust` is the first consumer.

pub mod assets;
pub mod components;
pub mod diff;
pub mod format;
pub mod fuzzy;
pub mod markdown;
pub mod markdown_view;
pub mod motion;
pub mod palette;
pub mod selectable_text;
pub mod shell;
pub mod syntax;
pub mod text_input;
pub mod theme;
pub mod transcript;
pub mod transcript_view;
