//! The transcript's row model and the tool-output formatting shared by the
//! activity view. Hydration from a harness's messages stays with the host.

use serde_json::Value;

use crate::markdown::Block;

/// Lines of a bash result shown in the transcript.
const TOOL_OUTPUT_LINES: usize = 20;
const DETAIL_CHARS: usize = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    User {
        text: String,
        /// Files that rode this prompt. Paths for attachments the composer
        /// knows by name; `image:<mime>` markers for image content pi stored
        /// without a filename, which clicks do nothing with.
        attachments: Vec<String>,
        /// Whether pi has accepted and stored this prompt: hydrated rows
        /// and prompts pi echoed carry `true`; the optimistic row pushed at
        /// dispatch carries `false` until the echo marks it. Only stored
        /// prompts can be rewound (forked before).
        persisted: bool,
    },
    Assistant {
        text: String,
        /// Parsed Markdown. Empty while the message is still streaming,
        /// and empty for a hydrated row the view has not built yet
        /// (`parsed` false): the view parses on first build and caches
        /// by fingerprint, so opening a long session does not parse
        /// hundreds of replies nobody is looking at.
        blocks: Vec<Block>,
        /// Whether `blocks` holds this text's parse. Streaming rows
        /// re-parse on the host's throttle and stay `true` throughout;
        /// a hydrated row flips to `true` when the view builds it.
        parsed: bool,
        streaming: bool,
        /// Completion figures, when pi reported them.
        output_tokens: Option<u64>,
        /// This message's own generation time, for tok/s.
        duration_ms: Option<u64>,
        /// The whole turn's wall-clock time (prompt sent to settle), stamped
        /// on the closing reply only: at settle for a live turn, derived from
        /// the message timestamps (prompt → reply) when hydrating a session
        /// file, which records no elapsed figure itself.
        turn_ms: Option<u64>,
        timestamp_ms: Option<i64>,
    },
    /// The model's reasoning, shown folded inside the turn's activity.
    Thinking {
        text: String,
    },
    /// A prompt has been sent but nothing has streamed back yet: the quiet
    /// line that says the model is starting up. Removed by the first output
    /// record, by the turn's error, or by the settle.
    Warmup {
        text: String,
    },
    Tool {
        id: String,
        name: String,
        detail: String,
        status: ToolStatus,
        output: String,
    },
    Notice {
        tone: Tone,
        text: String,
    },
}

pub fn tool_label(name: &str) -> &str {
    match name {
        "" => "Tool",
        "bash" | "shell" | "terminal" => "Run command",
        "read" | "read_file" => "Read file",
        "edit" | "write" | "apply_patch" => "Edited file",
        "grep" | "search" => "Searched",
        "find" | "glob" => "Found files",
        "ls" => "Listed files",
        "web_search" => "Searched web",
        "fetch" | "webfetch" => "Fetched page",
        "task" => "Ran task",
        _ => name,
    }
}

/// The short target of a tool call: the first argument that names one.
pub fn tool_detail(args: &Value) -> String {
    const PREFERRED: [&str; 7] = [
        "command",
        "path",
        "file_path",
        "pattern",
        "query",
        "url",
        "task",
    ];
    let detail = PREFERRED
        .iter()
        .find_map(|key| args[*key].as_str())
        .map(|value| value.lines().next().unwrap_or_default().to_string())
        .unwrap_or_default();
    truncate(&detail, DETAIL_CHARS)
}

pub fn is_bash(name: &str) -> bool {
    matches!(name, "bash" | "shell" | "terminal")
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut shortened: String = text.chars().take(limit).collect();
    shortened.push('…');
    shortened
}

/// Removes ANSI control sequences from terminal output.
pub fn strip_ansi(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            output.push(character);
            continue;
        }
        match chars.next() {
            // CSI: parameter bytes until a final byte in @..~
            Some('[') => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            // OSC: until BEL or the ST sequence ESC \
            Some(']') => {
                let mut previous = '\0';
                for next in chars.by_ref() {
                    if next == '\u{7}' || (previous == '\u{1b}' && next == '\\') {
                        break;
                    }
                    previous = next;
                }
            }
            Some(_) | None => {}
        }
    }
    output
}

/// Bash output as the transcript shows it: no ANSI, no CRs, at most 20 lines.
pub fn visible_output(text: &str) -> String {
    let stripped = strip_ansi(text).replace('\r', "");
    let trimmed = stripped.trim_end();
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() > TOOL_OUTPUT_LINES {
        format!("{}\n…", lines[..TOOL_OUTPUT_LINES].join("\n"))
    } else {
        lines.join("\n")
    }
}

/// The live view of a *running* command: the same cleanup as
/// [`visible_output`], but keeping the **newest** lines, so a chatty command
/// keeps moving while it runs instead of freezing on its first twenty.
///
/// Applied at display time over the row's raw text, so an escape sequence
/// split across two deltas is stripped once its remainder arrives rather than
/// leaking half a sequence into the row.
pub fn stream_output(text: &str) -> String {
    let stripped = strip_ansi(text).replace('\r', "");
    let trimmed = stripped.trim_end();
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() > TOOL_OUTPUT_LINES {
        format!("…\n{}", lines[lines.len() - TOOL_OUTPUT_LINES..].join("\n"))
    } else {
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stripping_covers_csi_and_osc_sequences() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}text"), "text");
        assert_eq!(strip_ansi("\u{1b}]8;;http://x\u{1b}\\link"), "link");
        // An ESC consumes the byte that starts its sequence, and an
        // unterminated CSI leaves no garbage behind.
        assert_eq!(strip_ansi("a\u{1b}b"), "a");
        assert_eq!(strip_ansi("a\u{1b}[3"), "a");
    }

    #[test]
    fn a_sequence_split_across_deltas_strips_once_it_completes() {
        // The raw halves only ever meet in the row's accumulated text, which
        // is what stream_output is given at display time.
        let mut raw = String::new();
        raw.push_str("\u{1b}[3");
        assert_eq!(stream_output(&raw), "");
        raw.push_str("2mhi");
        assert_eq!(stream_output(&raw), "hi");
    }

    #[test]
    fn a_live_view_keeps_the_newest_lines() {
        let output = (1..=30)
            .map(|line| format!("line{line}"))
            .collect::<Vec<_>>();
        let live = stream_output(&output.join("\n"));
        assert!(live.starts_with('…'));
        assert!(live.contains("line30"), "the newest line must stay visible");
        assert!(!live.contains("line1\n"), "the oldest lines are dropped");
        // The completed view keeps the first twenty instead.
        let done = visible_output(&output.join("\n"));
        assert!(done.starts_with("line1\n"));
        assert!(done.contains("line20"));
        assert!(!done.contains("line30"));
    }

    #[test]
    fn a_bounded_live_view_has_no_carriage_returns() {
        assert_eq!(stream_output("a\r\nb"), "a\nb");
    }
}
