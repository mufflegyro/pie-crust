//! Typed triggers in the composer.
//!
//! The `/` command menu opens on the token typed at the very start of the
//! field. Detection is a pure function of the text, the caret and the IME
//! state, so it is testable without a window.

use std::ops::Range;

/// The command token being typed: `/` at byte 0, the caret still inside the
/// first token (a space or newline ends it), and no IME composition in
/// flight. Returns the token's byte range — what the menu's selection
/// replaces when a command is chosen.
pub fn slash_token(text: &str, caret: usize, composing: bool) -> Option<Range<usize>> {
    if composing || !text.starts_with('/') {
        return None;
    }
    let mut caret = caret.min(text.len());
    while caret > 0 && !text.is_char_boundary(caret) {
        caret -= 1;
    }
    // The caret must sit after the slash: a bare `|/` with nothing typed
    // yet is not a query, and neither is a caret at the very start.
    if caret < 1 {
        return None;
    }
    let token_end = text.find(char::is_whitespace).unwrap_or(text.len());
    if caret > token_end {
        return None;
    }
    Some(0..token_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slash_token_opens_only_at_the_start_of_the_field() {
        // The trigger itself: `/` and a partial token.
        assert_eq!(slash_token("/", 1, false), Some(0..1));
        assert_eq!(slash_token("/ra", 3, false), Some(0..3));
        assert_eq!(slash_token("/ra", 1, false), Some(0..3));

        // Not at the start, or mid-word.
        assert_eq!(slash_token("hello", 5, false), None);
        assert_eq!(slash_token("a/ra", 3, false), None);
        assert_eq!(slash_token("", 0, false), None);

        // A space ends the token — and with it the menu.
        assert_eq!(slash_token("/ra x", 3, false), Some(0..3));
        assert_eq!(slash_token("/ra x", 5, false), None);

        // A newline ends it too, wherever the caret is after it.
        assert_eq!(slash_token("/ra\nx", 5, false), None);

        // An IME composition never opens the menu, whatever it contains.
        assert_eq!(slash_token("/ra", 3, true), None);

        // A caret before the slash is not a query either.
        assert_eq!(slash_token("/ra", 0, false), None);
    }

    #[test]
    fn the_token_range_never_splits_a_character() {
        // The caret lands inside a multi-byte character; the range clamps
        // to the boundary instead of panicking on the slice.
        let text = "/caf\u{e9}";
        let caret = text.len(); // after `é`
        assert_eq!(slash_token(text, caret, false), Some(0..text.len()));
        assert_eq!(
            slash_token(text, text.len() - 1, false),
            Some(0..text.len())
        );
    }
}
