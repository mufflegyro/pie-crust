//! Exporting a session as Markdown: rendered rows, a safe file name, and a
//! destination that never overwrites.
//!
//! Pure except for the filesystem, so the whole export runs on the
//! background executor. The session file itself is never touched — export
//! writes a new file beside nothing the runtimes own.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::discovery::home_directory;
use crate::sessions::message_text;
use crate::transcript::{Row, ToolStatus, Transcript};
use gpui_kit::transcript::strip_ansi;

/// Longest exported file name (before the `.md`), so a chatty title cannot
/// exceed the filesystem's limit.
const NAME_CHARS: usize = 80;

/// Turns a session title into a file name: letters and digits kept, every
/// run of anything else collapsed to one dash, never empty.
pub fn sanitize_title(title: &str) -> String {
    let mut cleaned = String::new();
    let mut last_was_separator = true;
    for character in title.chars().take(NAME_CHARS * 2) {
        if character.is_alphanumeric() {
            cleaned.push(character);
            last_was_separator = false;
        } else if !last_was_separator {
            cleaned.push('-');
            last_was_separator = true;
        }
    }
    let cleaned: String = cleaned.chars().take(NAME_CHARS).collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "session".to_string()
    } else {
        cleaned
    }
}

/// [`export_path_in`] against the user's Downloads folder — see
/// [`export_messages`] for the full flow.
pub fn export_path_in(dir: &Path, title: &str) -> PathBuf {
    let base = sanitize_title(title);
    let mut path = dir.join(format!("{base}.md"));
    let mut suffix = 2;
    while path.exists() {
        path = dir.join(format!("{base}-{suffix}.md"));
        suffix += 1;
    }
    path
}

/// Renders the messages, picks a never-overwritten path and writes the file.
/// `session_name` wins as the heading; otherwise the first prompt, otherwise
/// the caller's fallback (the file stem).
pub fn export_messages(
    session_name: Option<&str>,
    fallback: &str,
    messages: &[Value],
) -> io::Result<PathBuf> {
    export_messages_in(
        &home_directory().join("Downloads"),
        session_name,
        fallback,
        messages,
    )
}

/// [`export_messages`] against an explicit directory — the testable core.
pub fn export_messages_in(
    dir: &Path,
    session_name: Option<&str>,
    fallback: &str,
    messages: &[Value],
) -> io::Result<PathBuf> {
    let title = session_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| first_prompt(messages))
        .unwrap_or_else(|| fallback.to_string());
    let transcript = Transcript::hydrate_with_limit(messages, usize::MAX);
    let markdown = to_markdown(&title, &transcript);
    let path = export_path_in(dir, &title);
    std::fs::write(&path, markdown)?;
    Ok(path)
}

/// The first user prompt, one line and bounded — the heading fallback.
fn first_prompt(messages: &[Value]) -> Option<String> {
    messages
        .iter()
        .find(|message| message["role"].as_str() == Some("user"))
        .map(|message| message_text(&message["content"]))
        .map(|text| {
            text.lines()
                .next()
                .unwrap_or_default()
                .trim()
                .chars()
                .take(60)
                .collect::<String>()
        })
        .filter(|text| !text.is_empty())
}

/// The transcript as Markdown: a title, then the rows in order.
pub fn to_markdown(title: &str, transcript: &Transcript) -> String {
    let mut out = String::new();
    out.push_str("# ");
    out.push_str(title.trim());
    out.push_str("\n\n");
    for row in transcript.rows() {
        match row {
            Row::User { text, .. } => {
                out.push_str("## User\n\n");
                out.push_str(text.trim());
                out.push_str("\n\n");
            }
            Row::Assistant { text, .. } => {
                if !text.trim().is_empty() {
                    out.push_str("## Assistant\n\n");
                    out.push_str(text.trim());
                    out.push_str("\n\n");
                }
            }
            Row::Thinking { text } => blockquote(text, &mut out),
            Row::Tool {
                name,
                detail,
                status,
                output,
                ..
            } => {
                let label = gpui_kit::transcript::tool_label(name);
                out.push_str("- ");
                out.push_str(label);
                if !detail.is_empty() {
                    out.push_str(": ");
                    out.push_str(detail);
                }
                if *status == ToolStatus::Failed {
                    out.push_str(" — failed");
                }
                out.push('\n');
                if !output.is_empty() {
                    out.push('\n');
                    out.push_str(&fenced(&strip_ansi(output)));
                    out.push('\n');
                }
                out.push('\n');
            }
            Row::Notice { text, .. } => blockquote(text, &mut out),
            // The warmup line is a transient UI state, not conversation.
            Row::Warmup { .. } => {}
        }
    }
    out.trim_end().to_string()
}

/// Quoted lines, so notices and reasoning read as asides.
fn blockquote(text: &str, out: &mut String) {
    for line in text.lines() {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
}

/// A fenced block whose fence is longer than any fence inside the output.
fn fenced(output: &str) -> String {
    let fence = if output.contains("```") {
        "````"
    } else {
        "```"
    };
    format!("{fence}\n{output}\n{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::protocol::Record;

    #[test]
    fn sanitize_title_makes_a_safe_file_name() {
        assert_eq!(sanitize_title("AI news summary"), "AI-news-summary");
        assert_eq!(sanitize_title("  ///  "), "session");
        assert_eq!(sanitize_title("a/b\\c:d*e?"), "a-b-c-d-e");
        assert!(sanitize_title(&"x".repeat(500)).chars().count() <= NAME_CHARS);
        assert_eq!(sanitize_title("  "), "session");
    }

    #[test]
    fn export_paths_never_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "pie-crust-export-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("create fixture");

        let first = export_path_in(&dir, "Chat");
        assert_eq!(first.file_name().unwrap(), "Chat.md");
        std::fs::write(&first, "one").expect("write");

        let second = export_path_in(&dir, "Chat");
        assert_eq!(second.file_name().unwrap(), "Chat-2.md");
        std::fs::write(&second, "two").expect("write");

        let third = export_path_in(&dir, "Chat");
        assert_eq!(third.file_name().unwrap(), "Chat-3.md");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "one");

        std::fs::remove_dir_all(&dir).expect("remove fixture");
    }

    fn message(role: &str, text: &str) -> Value {
        serde_json::json!({ "role": role, "content": [{ "type": "text", "text": text }] })
    }

    #[test]
    fn rows_render_to_markdown() {
        let mut transcript = Transcript::default();
        transcript.push_user("hello world");
        transcript.apply(Record::AssistantEnded {
            text: "Hi **there**".to_string(),
            cancelled: false,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        transcript.apply(Record::ToolStarted {
            id: "c1".to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({ "command": "ls" }),
        });
        transcript.apply(Record::ToolEnded {
            id: "c1".to_string(),
            name: "bash".to_string(),
            output: "line1\nline2".to_string(),
            is_error: false,
        });
        transcript.notice(crate::transcript::Tone::Info, "Compacted.");
        transcript.push_warmup("still starting");

        let markdown = to_markdown("My chat", &transcript);
        assert_eq!(
            markdown,
            "# My chat\n\n\
             ## User\n\nhello world\n\n\
             ## Assistant\n\nHi **there**\n\n\
             - Run command: ls\n\n```\nline1\nline2\n```\n\n\
             > Compacted."
        );
        // The warmup line is transient UI, never exported.
        assert!(!markdown.contains("still starting"));
    }

    #[test]
    fn export_uses_the_name_the_prompt_or_the_fallback() {
        let dir =
            std::env::temp_dir().join(format!("pie-crust-export-title-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create fixture");
        let messages = vec![message("user", "Summarize the news\nsecond line")];

        let named =
            export_messages_in(&dir, Some("Pinned name"), "stem", &messages).expect("export");
        assert_eq!(named.file_name().unwrap(), "Pinned-name.md");

        let prompted = export_messages_in(&dir, None, "stem", &messages).expect("export");
        assert_eq!(
            prompted.file_name().unwrap(),
            "Summarize-the-news.md",
            "the first prompt, one line, becomes the heading"
        );

        let empty = export_messages_in(&dir, None, "stem", &[]).expect("export");
        assert_eq!(empty.file_name().unwrap(), "stem.md");

        let content = std::fs::read_to_string(&prompted).expect("read export");
        assert!(content.starts_with("# Summarize the news"));
        assert!(content.contains("## User"));

        std::fs::remove_dir_all(&dir).expect("remove fixture");
    }
}
