//! The composer's prompt history: what was sent, and where the arrows are.
//!
//! In-memory only — nothing here is written to disk or to pi's store. The
//! composer's Up/Down arrows walk it when the caret sits on the first or
//! last row, exactly like a shell's line editor.

/// Bounded, deduplicated list of sent prompts with a browsing cursor.
#[derive(Default)]
pub struct PromptHistory {
    entries: Vec<String>,
    /// While browsing: which entry is showing. `None` means not browsing.
    cursor: Option<usize>,
    /// The composer text as it was when browsing started; restored when the
    /// arrows walk forward past the newest entry.
    draft: String,
}

impl PromptHistory {
    /// Oldest entries fall off the front.
    const LIMIT: usize = 50;

    /// Remembers a submitted prompt. Blank submissions are dropped, and a
    /// duplicate moves to the newest slot instead of appearing twice.
    pub fn record(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if let Some(position) = self.entries.iter().position(|entry| entry == text) {
            self.entries.remove(position);
        }
        self.entries.push(text.to_string());
        if self.entries.len() > Self::LIMIT {
            self.entries.remove(0);
        }
        // Sending ends any browsing session; the next Up captures the draft
        // afresh.
        self.cursor = None;
    }

    /// The previous prompt, walking back from the newest. `draft` is the
    /// composer's current text, captured the first time back is pressed.
    /// `None` at the oldest end or with an empty history.
    pub fn back(&mut self, draft: &str) -> Option<&str> {
        if self.entries.is_empty() {
            return None;
        }
        let index = match self.cursor {
            None => {
                self.draft = draft.to_string();
                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(index) => index - 1,
        };
        self.cursor = Some(index);
        Some(&self.entries[index])
    }

    /// The next prompt; past the newest, the saved draft — which may be the
    /// empty string, clearing the composer. `None` when not browsing.
    pub fn forward(&mut self) -> Option<&str> {
        match self.cursor {
            None => None,
            Some(index) if index + 1 < self.entries.len() => {
                self.cursor = Some(index + 1);
                Some(&self.entries[index + 1])
            }
            Some(_) => {
                self.cursor = None;
                Some(&self.draft)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blanks_and_duplicates_are_filtered() {
        let mut history = PromptHistory::default();
        history.record("");
        history.record("   ");
        assert!(history.entries.is_empty());

        history.record("first");
        history.record("second");
        history.record("first"); // again: moves to the newest slot
        assert_eq!(history.entries, vec!["second", "first"]);
    }

    #[test]
    fn the_oldest_entries_fall_off_the_front() {
        let mut history = PromptHistory::default();
        for index in 0..(PromptHistory::LIMIT + 10) {
            history.record(&format!("prompt {index}"));
        }
        assert_eq!(history.entries.len(), PromptHistory::LIMIT);
        assert_eq!(history.entries.last().unwrap(), "prompt 59");
        assert_eq!(history.entries.first().unwrap(), "prompt 10");
    }

    #[test]
    fn up_walks_back_and_down_restores_the_draft() {
        let mut history = PromptHistory::default();
        history.record("one");
        history.record("two");

        // First up captures the draft, then walks to the newest entry.
        assert_eq!(history.back("draft in progress"), Some("two"));
        assert_eq!(history.back("ignored once browsing"), Some("one"));
        // Oldest end: stays put.
        assert_eq!(history.back("ignored"), None);

        // Forward walks back toward the draft, then restores it and stops
        // browsing.
        assert_eq!(history.forward(), Some("two"));
        assert_eq!(history.forward(), Some("draft in progress"));
        assert_eq!(history.forward(), None);
        // Not browsing anymore: forward does nothing, back restarts.
        assert_eq!(history.forward(), None);
        assert_eq!(history.back("new draft"), Some("two"));
    }

    #[test]
    fn an_empty_history_swallows_both_arrows() {
        let mut history = PromptHistory::default();
        assert_eq!(history.back("draft"), None);
        assert_eq!(history.forward(), None);
        // An empty draft is still a valid thing to restore.
        history.record("only");
        assert_eq!(history.back(""), Some("only"));
        assert_eq!(history.forward(), Some(""));
    }

    #[test]
    fn sending_while_browsing_restarts_the_cursor() {
        let mut history = PromptHistory::default();
        history.record("one");
        history.record("two");
        assert_eq!(history.back("draft"), Some("two"));
        history.record("three");
        // Browsing restarted: the next back starts from the newest again,
        // with the (then current) text as the draft.
        assert_eq!(history.back("edited text"), Some("three"));
        assert_eq!(history.forward(), Some("edited text"));
    }
}
