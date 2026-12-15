//! The pi RPC records the MVP understands.
//!
//! The wire format is one JSON object per line in both directions. This module
//! speaks the eight commands in the RPC surface, renders streamed assistant
//! text, and uses
//! `get_messages` to restore a resumed conversation. Unknown record types are
//! reported for diagnostics rather than ending the session.

use serde_json::{Value, json};

use gpui_kit::transcript::Tone;

/// Builds a `prompt` command.
/// One image to ride a prompt, as pi's RPC layer reads `images`: base64 bytes
/// and a mime type. pi normalizes the bytes — resizing included — before the
/// request, so what is sent here is the file verbatim.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptImage {
    pub data: Vec<u8>,
    pub mime_type: String,
    /// The file the image came from. pi stores no name, so this rides the
    /// transcript row only — it never reaches the wire.
    pub label: String,
}

/// A prompt with no image content. `prompt_with_images` is the general entry;
/// this is the form every non-attachment send uses.
#[allow(dead_code)]
pub fn prompt(id: &str, message: &str) -> Value {
    prompt_with_images(id, message, &[])
}

pub fn prompt_with_images(id: &str, message: &str, images: &[PromptImage]) -> Value {
    let mut command = base(id, "prompt");
    command["message"] = Value::String(message.to_string());
    if !images.is_empty() {
        command["images"] = Value::Array(
            images
                .iter()
                .map(|image| {
                    json!({
                        "type": "image",
                        "data": base64_of(&image.data),
                        "mimeType": image.mime_type,
                    })
                })
                .collect(),
        );
    }
    command
}

/// Standard base64, written out rather than pulled into a crate for one call:
/// the alphabet is short and the padding rules shorter still.
fn base64_of(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.len();
        let triple = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        out.push(if n > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if n > 2 {
            ALPHABET[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

pub fn get_state(id: &str) -> Value {
    base(id, "get_state")
}

pub fn get_messages(id: &str) -> Value {
    base(id, "get_messages")
}

pub fn get_available_models(id: &str) -> Value {
    base(id, "get_available_models")
}

pub fn get_available_thinking_levels(id: &str) -> Value {
    base(id, "get_available_thinking_levels")
}

/// Asks pi for its command list: extension commands, prompt templates and
/// skills — what the composer's `/` menu runs.
pub fn get_commands(id: &str) -> Value {
    base(id, "get_commands")
}

/// Token usage and context-window figures for the composer.
pub fn get_session_stats(id: &str) -> Value {
    base(id, "get_session_stats")
}

pub fn set_model(id: &str, provider: &str, model_id: &str) -> Value {
    let mut command = base(id, "set_model");
    command["provider"] = Value::String(provider.to_string());
    command["modelId"] = Value::String(model_id.to_string());
    command
}

pub fn set_thinking_level(id: &str, level: &str) -> Value {
    let mut command = base(id, "set_thinking_level");
    command["level"] = Value::String(level.to_string());
    command
}

pub fn abort(id: &str) -> Value {
    base(id, "abort")
}

/// Renames the live session. pi writes the name into its own session file; the
/// app never touches it.
pub fn set_session_name(id: &str, name: &str) -> Value {
    let mut command = base(id, "set_session_name");
    command["name"] = Value::String(name.to_string());
    command
}

/// Summarizes the conversation. `custom instructions` steer the summary.
pub fn compact(id: &str, custom_instructions: Option<&str>) -> Value {
    let mut command = base(id, "compact");
    if let Some(instructions) = custom_instructions {
        command["customInstructions"] = Value::String(instructions.to_string());
    }
    command
}

/// Injects a message into the running turn, so pi takes it as soon as the
/// current tool finishes.
pub fn steer(id: &str, message: &str) -> Value {
    let mut command = base(id, "steer");
    command["message"] = Value::String(message.to_string());
    command
}

/// Queues a message for after the running turn.
pub fn follow_up(id: &str, message: &str) -> Value {
    let mut command = base(id, "follow_up");
    command["message"] = Value::String(message.to_string());
    command
}

/// Drops everything pi has queued for the turn.
pub fn clear_queue(id: &str) -> Value {
    base(id, "clear_queue")
}

/// Lists the user messages pi can fork before: `{entryId, text}` each.
pub fn get_fork_messages(id: &str) -> Value {
    base(id, "get_fork_messages")
}

/// Forks the live session before the user entry `entry_id` into a new
/// session file. pi answers `{text, cancelled}` and keeps the same child on
/// the fork; the original file is left untouched.
pub fn fork(id: &str, entry_id: &str) -> Value {
    let mut command = base(id, "fork");
    command["entryId"] = Value::String(entry_id.to_string());
    command
}

fn base(id: &str, kind: &str) -> Value {
    json!({ "id": id, "type": kind })
}

/// A model as pi reports it in `get_state`, `set_model` and the model list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    pub provider: String,
    pub id: String,
    pub name: String,
}

impl ModelInfo {
    pub fn from_value(value: &Value) -> Option<Self> {
        let provider = value["provider"].as_str()?;
        let id = value["id"].as_str()?;
        let name = value["name"].as_str().unwrap_or(id);
        Some(Self {
            provider: provider.to_string(),
            id: id.to_string(),
            name: name.to_string(),
        })
    }

    /// What the composer chip shows; the full pair stays available for the list.
    pub fn label(&self) -> String {
        if self.name.is_empty() {
            self.id.clone()
        } else {
            self.name.clone()
        }
    }
}

/// One entry from pi's `get_commands`: an extension command, a prompt
/// template, or a skill — everything the composer's `/` menu offers. The
/// list comes from the runtime, never from this app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandInfo {
    pub name: String,
    pub description: String,
    /// `extension`, `prompt`, or `skill` as pi reports it.
    pub source: String,
}

impl CommandInfo {
    pub fn from_value(value: &Value) -> Option<Self> {
        let name = value["name"].as_str()?;
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name: name.to_string(),
            description: value["description"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            source: value["source"].as_str().unwrap_or_default().to_string(),
        })
    }
}

/// One parsed stdout record, reduced to what the transcript and controls need.
#[derive(Clone, Debug, PartialEq)]
pub enum Record {
    /// A command response. `success: false` carries pi's error text.
    Response {
        id: Option<String>,
        command: String,
        success: bool,
        error: Option<String>,
        data: Option<Value>,
    },
    /// An assistant message began; later deltas belong to it.
    AssistantStarted,
    /// A streamed piece of assistant text.
    AssistantDelta(String),
    /// A streamed piece of the model's reasoning, kept out of the answer.
    ThinkingDelta(String),
    /// The authoritative final assistant message.
    AssistantEnded {
        text: String,
        cancelled: bool,
        error: Option<String>,
        output_tokens: Option<u64>,
        duration_ms: Option<u64>,
        timestamp_ms: Option<i64>,
    },
    ToolStarted {
        id: String,
        name: String,
        args: Value,
    },
    ToolEnded {
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    /// Output for a direct `bash` command, keyed by the command id.
    BashDelta {
        id: Option<String>,
        delta: String,
    },
    AutoRetryStarted {
        attempt: u64,
        max_attempts: u64,
        delay_ms: u64,
        message: String,
    },
    AutoRetryEnded {
        success: bool,
        attempt: u64,
        final_error: Option<String>,
    },
    CompactionStarted,
    CompactionEnded {
        aborted: bool,
        error: Option<String>,
    },
    /// Pi has no automatic follow-up work left; the turn is over.
    Settled {
        aborted: bool,
    },
    /// A user message pi accepted: an echo of a prompt, or a steered or queued
    /// message that just reached the conversation.
    UserMessage {
        text: String,
    },
    /// Steering and follow-up texts still waiting for their turn.
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    /// pi's session name changed outside this app.
    SessionNameChanged {
        name: String,
    },
    /// A command's (or extension's) human-visible output — the way a slash
    /// command reports its result.
    Notice {
        tone: Tone,
        text: String,
    },
    /// An extension's status line, as `ctx.ui.setStatus` carries it: keyed by
    /// the extension, and cleared when pi sends a null text.
    ExtensionStatus {
        key: String,
        text: Option<String>,
    },
    /// An interactive extension request (`ui.select`/`ui.confirm`/`ui.input`/
    /// `ui.editor`): pi is parked on the pending promise until exactly one
    /// `extension_ui_response` answers its id, so the app must never leave
    /// one unanswered — an unanswered request hangs the turn forever.
    ExtensionRequest {
        id: String,
        kind: ExtensionRequestKind,
    },
    /// A record type this version does not know.
    Unhandled(String),
    /// A known event outside the rendered subset.
    Ignored,
}

/// The questions an extension can ask through pi (`ctx.ui.select` and kin).
/// Each one parks pi on a pending promise until the matching
/// `extension_ui_response` arrives; see [`extension_ui_response`].
#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionRequestKind {
    Select {
        title: String,
        options: Vec<String>,
    },
    Confirm {
        title: String,
        message: String,
    },
    Input {
        title: String,
        placeholder: String,
    },
    /// The multi-line editor. v1 never renders it — it is answered
    /// `{cancelled: true}` immediately, with a notice naming the title.
    Editor {
        title: String,
    },
    /// Any other id-carrying method pi may add (`setWidget`, `setEditorText`,
    /// …): answered with the safe default at decode time, like the editor.
    Other {
        method: String,
        title: String,
    },
}

impl ExtensionRequestKind {
    /// The safe answer a request gets when nothing renders it — the reply
    /// that keeps the never-hang invariant without a user ever seeing it.
    pub fn decline(&self) -> ExtensionAnswer {
        match self {
            ExtensionRequestKind::Confirm { .. } => ExtensionAnswer::Declined,
            _ => ExtensionAnswer::Cancelled,
        }
    }

    /// What `editor`'s immediate cancellation says in the transcript.
    pub fn decline_notice(&self) -> Option<String> {
        match self {
            ExtensionRequestKind::Editor { title } if !title.is_empty() => Some(format!(
                "“{title}”: an inline editor is not available here."
            )),
            ExtensionRequestKind::Editor { .. } => {
                Some("An inline editor opened; it cannot be shown here.".to_string())
            }
            ExtensionRequestKind::Other { method, .. } => Some(format!(
                "An extension asked for “{method}”, which this window cannot show; it was dismissed."
            )),
            _ => None,
        }
    }
}

/// One answer to an interactive extension request, in pi's wire shapes:
/// `select`/`input`/`editor` take `{value}` or `{cancelled: true}`, and
/// `confirm` takes `{confirmed}` (a `{cancelled}` parses to `false` there).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionAnswer {
    Value(String),
    Confirmed(bool),
    Declined,
    Cancelled,
}

/// Builds the `extension_ui_response` for one request id. This is the only
/// way a pending request is answered, so every path ends here exactly once.
pub fn extension_ui_response(id: &str, answer: ExtensionAnswer) -> Value {
    let mut response = json!({ "id": id, "type": "extension_ui_response" });
    match answer {
        ExtensionAnswer::Value(value) => response["value"] = Value::String(value),
        ExtensionAnswer::Confirmed(confirmed) => response["confirmed"] = Value::Bool(confirmed),
        ExtensionAnswer::Declined => response["confirmed"] = Value::Bool(false),
        ExtensionAnswer::Cancelled => response["cancelled"] = Value::Bool(true),
    }
    response
}

/// Session events documented for pi 1.6.1. Anything else is unknown.
const KNOWN_EVENTS: &[&str] = &[
    "agent_start",
    "agent_end",
    "agent_settled",
    "turn_start",
    "turn_end",
    "message_start",
    "message_update",
    "message_end",
    "tool_execution_start",
    "tool_execution_update",
    "tool_execution_end",
    "bash_execution_update",
    "compaction_start",
    "compaction_end",
    "auto_retry_start",
    "auto_retry_end",
    "extension_ui_request",
    "ui_prompt_start",
    "ui_prompt_end",
    "extension_error",
    "queue_update",
    "entry_appended",
    "session_info_changed",
    "thinking_level_changed",
    "summarization_retry_scheduled",
    "summarization_retry_attempt_start",
    "summarization_retry_finished",
];

pub fn decode(value: Value) -> Record {
    let kind = value["type"].as_str().unwrap_or("<no type>").to_string();
    match kind.as_str() {
        "response" => Record::Response {
            id: value["id"].as_str().map(str::to_string),
            command: value["command"].as_str().unwrap_or_default().to_string(),
            success: value["success"].as_bool().unwrap_or(false),
            error: value["error"].as_str().map(str::to_string),
            data: {
                let mut value = value;
                value
                    .as_object_mut()
                    .and_then(|object| object.remove("data"))
            },
        },
        "message_start" => {
            if value["message"]["role"].as_str() == Some("assistant") {
                Record::AssistantStarted
            } else {
                Record::Ignored
            }
        }
        "message_update" => {
            let event = &value["assistantMessageEvent"];
            match event["type"].as_str() {
                Some("text_delta") => {
                    Record::AssistantDelta(event["delta"].as_str().unwrap_or_default().to_string())
                }
                Some("thinking_delta") => {
                    Record::ThinkingDelta(event["delta"].as_str().unwrap_or_default().to_string())
                }
                _ => Record::Ignored,
            }
        }
        "message_end" => {
            let message = &value["message"];
            match message["role"].as_str() {
                Some("assistant") => {
                    let cancelled = message["stopReason"].as_str() == Some("aborted");
                    Record::AssistantEnded {
                        text: assistant_text(message),
                        cancelled,
                        error: if cancelled { None } else { stop_error(message) },
                        output_tokens: message["usage"]["output"].as_u64(),
                        duration_ms: message["durationMs"]
                            .as_u64()
                            .or_else(|| message["durationMs"].as_f64().map(|ms| ms as u64)),
                        timestamp_ms: message["timestamp"]
                            .as_i64()
                            .or_else(|| message["timestamp"].as_u64().map(|ms| ms as i64)),
                    }
                }
                Some("user") => Record::UserMessage {
                    text: message_text(message),
                },
                _ => Record::Ignored,
            }
        }
        "tool_execution_start" => Record::ToolStarted {
            id: value["toolCallId"].as_str().unwrap_or_default().to_string(),
            name: value["toolName"].as_str().unwrap_or_default().to_string(),
            args: value.get("args").cloned().unwrap_or(Value::Null),
        },
        "tool_execution_end" => Record::ToolEnded {
            id: value["toolCallId"].as_str().unwrap_or_default().to_string(),
            name: value["toolName"].as_str().unwrap_or_default().to_string(),
            output: result_text(&value["result"]),
            is_error: value["isError"].as_bool().unwrap_or(false),
        },
        "bash_execution_update" => Record::BashDelta {
            id: value["id"].as_str().map(str::to_string),
            delta: value["delta"].as_str().unwrap_or_default().to_string(),
        },
        "auto_retry_start" => Record::AutoRetryStarted {
            attempt: value["attempt"].as_u64().unwrap_or(0),
            max_attempts: value["maxAttempts"].as_u64().unwrap_or(0),
            delay_ms: value["delayMs"].as_u64().unwrap_or(0),
            message: value["errorMessage"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        },
        "auto_retry_end" => Record::AutoRetryEnded {
            success: value["success"].as_bool().unwrap_or(false),
            attempt: value["attempt"].as_u64().unwrap_or(0),
            final_error: value["finalError"].as_str().map(str::to_string),
        },
        "compaction_start" => Record::CompactionStarted,
        "compaction_end" => Record::CompactionEnded {
            aborted: value["aborted"].as_bool().unwrap_or(false),
            error: value["errorMessage"].as_str().map(str::to_string),
        },
        "queue_update" => Record::QueueUpdate {
            steering: string_list(&value["steering"]),
            follow_up: string_list(&value["followUp"]),
        },
        "session_info_changed" => {
            let name = value["name"]
                .as_str()
                .or_else(|| value["info"]["name"].as_str());
            match name {
                Some(name) => Record::SessionNameChanged {
                    name: name.to_string(),
                },
                None => Record::Ignored,
            }
        }
        "agent_settled" => Record::Settled {
            aborted: value["aborted"].as_bool().unwrap_or(false),
        },
        // A `notify` is pi speaking to the reader — a slash command's result,
        // an extension's report. `setStatus` carries an extension's status line
        // (pi's footer gauge, which the app draws above the composer). The four
        // interactive methods park pi on a pending promise: they decode as
        // `ExtensionRequest` so the app can answer them — an unanswered one
        // hangs the turn. Everything else is TUI chrome this app does not
        // draw. A request with no id promises nothing: pi is not waiting on
        // it, so it stays Ignored.
        "extension_ui_request" => match value["method"].as_str() {
            Some("notify") => Record::Notice {
                tone: match value["notifyType"].as_str() {
                    Some("error") => Tone::Error,
                    Some("warn" | "warning") => Tone::Warning,
                    _ => Tone::Info,
                },
                text: value["message"].as_str().unwrap_or_default().to_string(),
            },
            Some("setStatus") => match value["statusKey"].as_str() {
                Some(key) => Record::ExtensionStatus {
                    key: key.to_string(),
                    text: value["statusText"].as_str().map(str::to_string),
                },
                None => Record::Ignored,
            },
            Some(method) => match value["id"].as_str() {
                Some(id) => {
                    let title = value["title"].as_str().unwrap_or_default().to_string();
                    let kind = match method {
                        "select" | "ui.select" => ExtensionRequestKind::Select {
                            title,
                            options: string_list(&value["options"]),
                        },
                        "confirm" | "ui.confirm" => ExtensionRequestKind::Confirm {
                            title,
                            message: value["message"].as_str().unwrap_or_default().to_string(),
                        },
                        "input" | "ui.input" => ExtensionRequestKind::Input {
                            title,
                            placeholder: value["placeholder"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string(),
                        },
                        "editor" | "ui.editor" => ExtensionRequestKind::Editor { title },
                        _ => ExtensionRequestKind::Other {
                            method: method.to_string(),
                            title,
                        },
                    };
                    Record::ExtensionRequest {
                        id: id.to_string(),
                        kind,
                    }
                }
                None => Record::Ignored,
            },
            None => Record::Ignored,
        },
        _ if KNOWN_EVENTS.contains(&kind.as_str()) => Record::Ignored,
        _ => Record::Unhandled(kind.to_string()),
    }
}

/// Text of a tool result payload (string or content blocks).
fn result_text(result: &Value) -> String {
    if let Some(text) = result.as_str() {
        return text.to_string();
    }
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Text blocks of a completed assistant message, joined in order.
fn assistant_text(message: &Value) -> String {
    if let Some(text) = message["content"].as_str() {
        return text.to_string();
    }
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"].as_str() == Some("text"))
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Text blocks of a user message; a plain string is the common shape.
fn message_text(message: &Value) -> String {
    if let Some(text) = message["content"].as_str() {
        return text.to_string();
    }
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A JSON array of strings, ignoring anything else.
fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_string))
        .collect()
}

/// The reason a completed assistant turn failed, if it did.
fn stop_error(message: &Value) -> Option<String> {
    match message["stopReason"].as_str() {
        Some("error") => Some(
            message["errorMessage"]
                .as_str()
                .unwrap_or("Provider error")
                .to_string(),
        ),
        Some("aborted") => Some("Response interrupted.".to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_eight_commands_with_ids() {
        assert_eq!(get_state("ui-1")["type"], "get_state");
        assert_eq!(get_messages("ui-2")["id"], "ui-2");
        assert_eq!(
            prompt("ui-3", "hello")["message"],
            Value::String("hello".into())
        );
        assert_eq!(set_model("ui-4", "openai", "gpt")["modelId"], "gpt");
        assert_eq!(set_thinking_level("ui-5", "high")["level"], "high");
        assert_eq!(abort("ui-6")["type"], "abort");
        assert_eq!(get_session_stats("ui-11")["type"], "get_session_stats");
        // A prompt with no images names none on the wire.
        assert!(prompt("ui-12", "hi").get("images").is_none());
        assert_eq!(get_available_models("ui-7")["type"], "get_available_models");
        assert_eq!(
            get_available_thinking_levels("ui-8")["type"],
            "get_available_thinking_levels"
        );
        assert!(set_model("ui-9", "p", "m").is_object());
        assert_eq!(set_model("ui-9", "p", "m")["provider"], "p");
        assert_eq!(get_messages("ui-10")["id"], "ui-10");
    }

    #[test]
    fn builds_the_session_and_queue_commands() {
        assert_eq!(set_session_name("ui-1", "Docs")["type"], "set_session_name");
        assert_eq!(
            set_session_name("ui-1", "Docs")["name"],
            Value::String("Docs".into())
        );

        assert_eq!(compact("ui-2", None)["type"], "compact");
        assert!(compact("ui-2", None).get("customInstructions").is_none());
        assert_eq!(
            compact("ui-2", Some("keep the API notes"))["customInstructions"],
            Value::String("keep the API notes".into())
        );

        assert_eq!(steer("ui-3", "stop")["type"], "steer");
        assert_eq!(
            steer("ui-3", "stop")["message"],
            Value::String("stop".into())
        );
        assert_eq!(follow_up("ui-4", "then test")["type"], "follow_up");
        assert_eq!(clear_queue("ui-5")["type"], "clear_queue");
    }

    #[test]
    fn builds_the_fork_commands_and_decodes_their_cancelled_shape() {
        assert_eq!(get_fork_messages("ui-1")["type"], "get_fork_messages");
        assert_eq!(get_fork_messages("ui-1")["id"], "ui-1");
        assert_eq!(fork("ui-2", "entry-7")["type"], "fork");
        assert_eq!(fork("ui-2", "entry-7")["entryId"], "entry-7");

        let decoded = decode(json!({
            "id": "ui-1", "type": "response", "command": "get_fork_messages",
            "success": true,
            "data": { "messages": [ { "entryId": "e1", "text": "first" } ] }
        }));
        match decoded {
            Record::Response {
                command,
                success: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(command, "get_fork_messages");
                assert_eq!(data["messages"][0]["entryId"], "e1");
                assert_eq!(data["messages"][0]["text"], "first");
            }
            other => panic!("expected a get_fork_messages response, got {other:?}"),
        }

        let decoded = decode(json!({
            "id": "ui-2", "type": "response", "command": "fork",
            "success": true,
            "data": { "text": "first prompt", "cancelled": false }
        }));
        match decoded {
            Record::Response {
                command,
                success: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(command, "fork");
                assert_eq!(data["text"], "first prompt");
                assert_eq!(data["cancelled"], false);
            }
            other => panic!("expected a fork response, got {other:?}"),
        }

        // An extension's `session_before_fork` cancel decodes as cancelled.
        let decoded = decode(json!({
            "id": "ui-3", "type": "response", "command": "fork",
            "success": true,
            "data": { "text": "ignored", "cancelled": true }
        }));
        match decoded {
            Record::Response {
                data: Some(data), ..
            } => assert_eq!(data["cancelled"], true),
            other => panic!("expected a cancelled fork response, got {other:?}"),
        }
    }

    #[test]
    fn decodes_the_session_name_from_either_shape() {
        assert!(matches!(
            decode(serde_json::json!({"type": "session_info_changed", "name": "Flat"})),
            Record::SessionNameChanged { name } if name == "Flat"
        ));
        // pi has also reported it nested under `info`.
        assert!(matches!(
            decode(serde_json::json!({
                "type": "session_info_changed", "info": {"name": "Nested"}
            })),
            Record::SessionNameChanged { name } if name == "Nested"
        ));
        assert!(matches!(
            decode(serde_json::json!({"type": "session_info_changed"})),
            Record::Ignored
        ));
    }

    #[test]
    fn decodes_queue_and_user_echoes() {
        let value = json!({
            "type": "queue_update",
            "steering": ["use pnpm"],
            "followUp": ["and rerun the tests", "then summarize"]
        });
        assert_eq!(
            decode(value),
            Record::QueueUpdate {
                steering: vec!["use pnpm".to_string()],
                follow_up: vec![
                    "and rerun the tests".to_string(),
                    "then summarize".to_string()
                ],
            }
        );

        let value = json!({
            "type": "message_end",
            "message": { "role": "user", "content": "steer this in" }
        });
        assert_eq!(
            decode(value),
            Record::UserMessage {
                text: "steer this in".to_string()
            }
        );

        let value = json!({
            "type": "session_info_changed",
            "name": "Renamed chat"
        });
        assert_eq!(
            decode(value),
            Record::SessionNameChanged {
                name: "Renamed chat".to_string()
            }
        );
    }

    #[test]
    fn decodes_streamed_text_deltas() {
        let value = json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": "Hello" }
        });
        assert_eq!(decode(value), Record::AssistantDelta("Hello".to_string()));
    }

    #[test]
    fn decodes_streamed_reasoning() {
        let value = json!({
            "type": "message_update",
            "assistantMessageEvent": { "type": "thinking_delta", "delta": "hmm" }
        });
        assert_eq!(decode(value), Record::ThinkingDelta("hmm".to_string()));
    }

    #[test]
    fn decodes_a_failed_command_response() {
        let value = json!({
            "id": "ui-1",
            "type": "response",
            "command": "prompt",
            "success": false,
            "error": "Model not found"
        });
        assert_eq!(
            decode(value),
            Record::Response {
                id: Some("ui-1".to_string()),
                command: "prompt".to_string(),
                success: false,
                error: Some("Model not found".to_string()),
                data: None,
            }
        );
    }

    #[test]
    fn decodes_response_data() {
        let value = json!({
            "id": "ui-2",
            "type": "response",
            "command": "get_state",
            "success": true,
            "data": { "sessionFile": "/tmp/s.jsonl", "model": { "provider": "p", "id": "m", "name": "M" } }
        });
        let Record::Response {
            success,
            data: Some(data),
            ..
        } = decode(value)
        else {
            panic!("expected a response with data");
        };
        assert!(success);
        assert_eq!(data["sessionFile"], "/tmp/s.jsonl");
        assert_eq!(
            ModelInfo::from_value(&data["model"]),
            Some(ModelInfo {
                provider: "p".to_string(),
                id: "m".to_string(),
                name: "M".to_string(),
            })
        );
    }

    #[test]
    fn a_notify_is_pi_speaking_to_the_reader() {
        // A slash command's result arrives as a notify: rendered, with tone.
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request",
                "method": "notify",
                "notifyType": "info",
                "message": "Mode: additive"
            })),
            Record::Notice {
                tone: Tone::Info,
                text: "Mode: additive".to_string(),
            }
        );
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request",
                "method": "notify",
                "notifyType": "warning",
                "message": "careful"
            })),
            Record::Notice {
                tone: Tone::Warning,
                text: "careful".to_string(),
            }
        );
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request",
                "method": "notify",
                "notifyType": "error",
                "message": "boom"
            })),
            Record::Notice {
                tone: Tone::Error,
                text: "boom".to_string(),
            }
        );

        // setStatus carries the extension status line pi's footer draws; a
        // null text clears the key, and a missing key is not a status.
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request",
                "method": "setStatus",
                "statusKey": "ollama-usage",
                "statusText": "Usage 🦙 Monthly 10% 20d"
            })),
            Record::ExtensionStatus {
                key: "ollama-usage".to_string(),
                text: Some("Usage 🦙 Monthly 10% 20d".to_string()),
            }
        );
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request",
                "method": "setStatus",
                "statusKey": "ollama-usage",
                "statusText": null
            })),
            Record::ExtensionStatus {
                key: "ollama-usage".to_string(),
                text: None,
            }
        );
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request",
                "method": "setStatus",
                "statusText": "orphan"
            })),
            Record::Ignored
        );
        // Extension state entries stay out of the transcript as well.
        assert_eq!(
            decode(json!({"type": "entry_appended", "entry": {"type": "custom"}})),
            Record::Ignored
        );
    }

    #[test]
    fn interactive_extension_requests_decode_with_their_payloads() {
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request", "id": "r1", "method": "select",
                "title": "Pick a model", "options": ["gpt", "claude"]
            })),
            Record::ExtensionRequest {
                id: "r1".to_string(),
                kind: ExtensionRequestKind::Select {
                    title: "Pick a model".to_string(),
                    options: vec!["gpt".to_string(), "claude".to_string()],
                },
            }
        );
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request", "id": "r2", "method": "confirm",
                "title": "Delete?", "message": "This cannot be undone."
            })),
            Record::ExtensionRequest {
                id: "r2".to_string(),
                kind: ExtensionRequestKind::Confirm {
                    title: "Delete?".to_string(),
                    message: "This cannot be undone.".to_string(),
                },
            }
        );
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request", "id": "r3", "method": "input",
                "title": "Name", "placeholder": "e.g. docs"
            })),
            Record::ExtensionRequest {
                id: "r3".to_string(),
                kind: ExtensionRequestKind::Input {
                    title: "Name".to_string(),
                    placeholder: "e.g. docs".to_string(),
                },
            }
        );
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request", "id": "r4", "method": "editor",
                "title": "Edit notes", "prefill": "draft"
            })),
            Record::ExtensionRequest {
                id: "r4".to_string(),
                kind: ExtensionRequestKind::Editor {
                    title: "Edit notes".to_string(),
                },
            }
        );
        // The `ui.`-prefixed spellings decode the same way.
        assert!(matches!(
            decode(json!({
                "type": "extension_ui_request", "id": "r5", "method": "ui.confirm",
                "title": "Sure?", "message": "Really?"
            })),
            Record::ExtensionRequest {
                kind: ExtensionRequestKind::Confirm { .. },
                ..
            }
        ));
        // An unknown id-carrying method still decodes — it must be answered,
        // never dropped — and carries its method for the decline notice.
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request", "id": "r6", "method": "setWidget",
                "title": "Widget"
            })),
            Record::ExtensionRequest {
                id: "r6".to_string(),
                kind: ExtensionRequestKind::Other {
                    method: "setWidget".to_string(),
                    title: "Widget".to_string(),
                },
            }
        );
        // Fire-and-forget chrome (no id) promises pi nothing: still Ignored.
        assert_eq!(
            decode(json!({
                "type": "extension_ui_request", "method": "setWidget", "title": "Widget"
            })),
            Record::Ignored
        );
        assert_eq!(
            decode(json!({ "type": "extension_ui_request", "method": "select", "options": [] })),
            Record::Ignored
        );
    }

    #[test]
    fn extension_responses_match_pis_parsers() {
        let value = extension_ui_response("r1", ExtensionAnswer::Value("gpt".to_string()));
        assert_eq!(value["type"], "extension_ui_response");
        assert_eq!(value["id"], "r1");
        assert_eq!(value["value"], "gpt");

        let confirmed = extension_ui_response("r2", ExtensionAnswer::Confirmed(true));
        assert_eq!(confirmed["confirmed"], true);
        assert!(confirmed.get("value").is_none() && confirmed.get("cancelled").is_none());

        // Declining a confirm is `{confirmed: false}`; cancelling the rest
        // is `{cancelled: true}`. Shapes pi's parsers accept verbatim.
        let declined = extension_ui_response("r3", ExtensionAnswer::Declined);
        assert_eq!(declined["confirmed"], false);
        let cancelled = extension_ui_response("r4", ExtensionAnswer::Cancelled);
        assert_eq!(cancelled["cancelled"], true);
        assert!(cancelled.get("value").is_none());
    }

    #[test]
    fn every_request_kind_has_a_safe_decline() {
        // The never-hang invariant's other half: whatever cannot be rendered
        // is answered at once with a default pi's parser accepts.
        assert_eq!(
            ExtensionRequestKind::Select {
                title: String::new(),
                options: vec![],
            }
            .decline(),
            ExtensionAnswer::Cancelled
        );
        assert_eq!(
            ExtensionRequestKind::Confirm {
                title: String::new(),
                message: String::new(),
            }
            .decline(),
            ExtensionAnswer::Declined
        );
        assert_eq!(
            ExtensionRequestKind::Input {
                title: String::new(),
                placeholder: String::new(),
            }
            .decline(),
            ExtensionAnswer::Cancelled
        );
        assert_eq!(
            ExtensionRequestKind::Editor {
                title: "Notes".to_string(),
            }
            .decline(),
            ExtensionAnswer::Cancelled
        );
        assert_eq!(
            ExtensionRequestKind::Other {
                method: "setWidget".to_string(),
                title: String::new(),
            }
            .decline(),
            ExtensionAnswer::Cancelled
        );
        // Only editor / unknown kinds announce themselves; a rendered
        // select/confirm/input never needs its decline notice.
        assert!(
            ExtensionRequestKind::Editor {
                title: "Notes".to_string()
            }
            .decline_notice()
            .is_some()
        );
        assert!(
            ExtensionRequestKind::Select {
                title: String::new(),
                options: vec![],
            }
            .decline_notice()
            .is_none()
        );
    }

    #[test]
    fn ui_prompt_brackets_are_known_not_unknown() {
        // A dialog request is bracketed by these; they must never surface as
        // "unknown record" diagnostics beside the prompt itself.
        assert_eq!(
            decode(json!({ "type": "ui_prompt_start" })),
            Record::Ignored
        );
        assert_eq!(decode(json!({ "type": "ui_prompt_end" })), Record::Ignored);
    }

    #[test]
    fn decodes_the_final_assistant_message() {
        let value = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "first" },
                    { "type": "toolCall", "id": "c1", "name": "bash", "arguments": {} },
                    { "type": "text", "text": "second" }
                ],
                "stopReason": "stop"
            }
        });
        assert_eq!(
            decode(value),
            Record::AssistantEnded {
                text: "first\n\nsecond".to_string(),
                cancelled: false,
                error: None,
                output_tokens: None,
                duration_ms: None,
                timestamp_ms: None,
            }
        );
    }

    #[test]
    fn an_aborted_turn_is_marked_cancelled() {
        let value = json!({
            "type": "message_end",
            "message": { "role": "assistant", "content": [], "stopReason": "aborted" }
        });
        assert_eq!(
            decode(value),
            Record::AssistantEnded {
                text: String::new(),
                cancelled: true,
                error: None,
                output_tokens: None,
                duration_ms: None,
                timestamp_ms: None,
            }
        );
    }

    #[test]
    fn decodes_completion_metrics() {
        let record = decode(json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": "done" }],
                "stopReason": "stop",
                "usage": { "output": 1200 },
                "durationMs": 15500,
                "timestamp": 1764000000000_i64
            }
        }));
        let Record::AssistantEnded {
            output_tokens,
            duration_ms,
            timestamp_ms,
            ..
        } = record
        else {
            panic!("expected a completed assistant message");
        };
        assert_eq!(output_tokens, Some(1200));
        assert_eq!(duration_ms, Some(15500));
        assert_eq!(timestamp_ms, Some(1764000000000));
    }

    #[test]
    fn user_messages_are_not_assistant_rows() {
        let value = json!({
            "type": "message_start",
            "message": { "role": "user", "content": "hello" }
        });
        assert_eq!(decode(value), Record::Ignored);
    }

    #[test]
    fn known_events_are_silently_ignored() {
        assert_eq!(decode(json!({ "type": "turn_start" })), Record::Ignored);
        assert_eq!(decode(json!({ "type": "entry_appended" })), Record::Ignored);
    }

    #[test]
    fn decodes_tool_activity() {
        assert_eq!(
            decode(json!({
                "type": "tool_execution_start",
                "toolCallId": "c1",
                "toolName": "bash",
                "args": { "command": "ls" }
            })),
            Record::ToolStarted {
                id: "c1".to_string(),
                name: "bash".to_string(),
                args: json!({ "command": "ls" }),
            }
        );
        assert_eq!(
            decode(json!({
                "type": "tool_execution_end",
                "toolCallId": "c1",
                "toolName": "bash",
                "result": { "content": [{ "type": "text", "text": "file" }] },
                "isError": true
            })),
            Record::ToolEnded {
                id: "c1".to_string(),
                name: "bash".to_string(),
                output: "file".to_string(),
                is_error: true,
            }
        );
    }

    #[test]
    fn decodes_retry_compaction_and_settled() {
        assert_eq!(
            decode(json!({
                "type": "auto_retry_start", "attempt": 1, "maxAttempts": 3,
                "delayMs": 2000, "errorMessage": "529 overloaded"
            })),
            Record::AutoRetryStarted {
                attempt: 1,
                max_attempts: 3,
                delay_ms: 2000,
                message: "529 overloaded".to_string(),
            }
        );
        assert_eq!(
            decode(
                json!({ "type": "auto_retry_end", "success": false, "attempt": 2, "finalError": "gone" })
            ),
            Record::AutoRetryEnded {
                success: false,
                attempt: 2,
                final_error: Some("gone".to_string()),
            }
        );
        assert_eq!(
            decode(json!({ "type": "compaction_end", "aborted": true })),
            Record::CompactionEnded {
                aborted: true,
                error: None,
            }
        );
        assert_eq!(
            decode(json!({ "type": "agent_settled", "aborted": true })),
            Record::Settled { aborted: true }
        );
    }

    #[test]
    fn unknown_records_are_reported() {
        assert_eq!(
            decode(json!({ "type": "some_future_event" })),
            Record::Unhandled("some_future_event".to_string())
        );
        assert_eq!(
            decode(json!({ "message": "no type" })),
            Record::Unhandled("<no type>".to_string())
        );
    }

    #[test]
    fn prompt_images_wire_as_base64_content() {
        let images = vec![PromptImage {
            data: b"\x89PNG\r\n\x1a\n".to_vec(),
            mime_type: "image/png".to_string(),
            label: "/tmp/one.png".to_string(),
        }];
        let command = prompt_with_images("ui-13", "look", &images);
        assert_eq!(command["message"], "look");
        let sent = &command["images"][0];
        assert_eq!(sent["type"], "image");
        assert_eq!(sent["mimeType"], "image/png");
        assert_eq!(sent["data"], "iVBORw0KGgo=");
    }
}
