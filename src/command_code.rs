//! The Command Code backend: one `cmd -p` run per turn, translated into the
//! same records pi's RPC emits.
//!
//! Command Code is a separate agent runtime (`cmd`), not a model endpoint. It
//! keeps its own sessions under `~/.commandcode/projects`, and its headless
//! JSON stream already uses pi-shaped message blocks. Everything here exists to
//! make that stream indistinguishable from `pi --mode rpc` by the time it
//! reaches the transcript: same records, same tool names and arguments, same
//! usage fields, same end-of-turn signal.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Instant, SystemTime};

use futures::SinkExt as _;
use futures::channel::mpsc;
use serde_json::{Value, json};

use crate::protocol::ModelInfo;
use crate::rpc::RpcMessage;

/// The pi provider those models sit under.
pub const PROVIDER: &str = "command-code";
/// What `cmd --effort` accepts, in Command Code's order.
pub const EFFORTS: &[&str] = &["off", "low", "medium", "high", "xhigh", "max"];

pub fn is_command_code(model: &ModelInfo) -> bool {
    model.provider == PROVIDER
}

/// The id `cmd --model` wants. pi's ids for this provider are already the CLI
/// ids; a `command-code/` prefix is display-only and removed if present.
pub fn cli_model(id: &str) -> &str {
    id.strip_prefix("command-code/").unwrap_or(id)
}

/// The pi-shaped identity for a model id Command Code reported.
pub fn model_for(id: &str) -> ModelInfo {
    ModelInfo {
        provider: PROVIDER.to_string(),
        id: id.to_string(),
        name: id.to_string(),
    }
}

pub fn projects_root() -> PathBuf {
    crate::discovery::home_directory().join(".commandcode/projects")
}

pub fn is_session_path(path: &Path) -> bool {
    path.starts_with(projects_root())
}

/// Canonical tool name and arguments, in pi's vocabulary.
///
/// The transcript keys its rows on pi's names (`read` + `path`, `bash` +
/// `command`, `edit` + `edits`) and renders anything else as a generic card.
/// Without this a Command Code run would show a wall of `read_file` rows with
/// no target.
pub fn canonical_tool(name: &str, input: Option<&Value>) -> (String, Value) {
    let lowered = name.to_lowercase();
    let canonical = match lowered.as_str() {
        "read_file" | "read_taste_file" => "read",
        "write_file" | "write_taste_file" => "write",
        "edit_file" | "edit_taste_file" => "edit",
        "shell" | "shell_command" | "run_command" => "bash",
        "web_fetch" | "fetch" => "webfetch",
        "web_search" | "search_web" => "web_search",
        "todo_write" => "todo",
        "task_create" | "task_update" | "task_get" | "task_list" | "task_output" | "task_stop" => {
            "task"
        }
        other => other,
    };
    let mut fields = match input {
        Some(Value::Object(fields)) => fields.clone(),
        _ => serde_json::Map::new(),
    };

    match canonical {
        "read" | "write" | "edit" => {
            if !fields.contains_key("path")
                && let Some(path) = fields.remove("file_path")
            {
                fields.insert("path".to_string(), path);
            }
        }
        "bash" => {
            if !fields.contains_key("command")
                && let Some(command) = fields.remove("cmd")
            {
                fields.insert("command".to_string(), command);
            }
        }
        _ => {}
    }
    if canonical == "edit"
        && !fields.contains_key("edits")
        && let (Some(old), Some(new)) = (fields.remove("old_string"), fields.remove("new_string"))
    {
        fields.insert(
            "edits".to_string(),
            json!([{ "oldText": old, "newText": new }]),
        );
    }

    (canonical.to_string(), Value::Object(fields))
}

/// Tool results arrive as a string, blocks, or an object with `text`.
pub fn tool_text(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    if let Some(blocks) = value.as_array() {
        return blocks
            .iter()
            .filter_map(|block| {
                block.as_str().map(str::to_string).or_else(|| {
                    block["text"]
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| block["content"].as_str().map(str::to_string))
                })
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    value["text"].as_str().unwrap_or_default().to_string()
}

/// Output tokens, whichever name the record used.
fn output_tokens(usage: &Value) -> u64 {
    usage["outputTokens"]
        .as_u64()
        .or_else(|| usage["output"].as_u64())
        .unwrap_or(0)
}

// MARK: - Sessions

/// One Command Code chat, read from its transcript.
pub struct Session {
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub messages: Vec<Value>,
}

pub fn read_session(path: &Path) -> Option<Session> {
    let records = read_records(path);
    if !records
        .iter()
        .any(|record| record["type"].as_str() == Some("session"))
    {
        return None;
    }
    let mut model = None;
    let mut effort = None;
    for record in &records {
        match record["type"].as_str() {
            Some("message") if record["message"]["role"].as_str() == Some("assistant") => {
                if let Some(value) = record["model"].as_str().filter(|v| !v.is_empty()) {
                    model = Some(value.to_string());
                }
                if let Some(value) = record["effort"].as_str().filter(|v| !v.is_empty()) {
                    effort = Some(value.to_string());
                }
            }
            Some("model_change") => {
                if let Some(value) = record["model"].as_str().filter(|v| !v.is_empty()) {
                    model = Some(value.to_string());
                }
            }
            Some("effort_change") => {
                if let Some(value) = record["effort"].as_str().filter(|v| !v.is_empty()) {
                    effort = Some(value.to_string());
                }
            }
            _ => {}
        }
    }

    Some(Session {
        messages: messages_from_records(&records),
        title: title_for(path),
        model,
        effort,
    })
}

fn read_records(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

pub fn session_title(path: &Path) -> Option<String> {
    title_for(path)
}

/// The transcript for a session id, wherever Command Code filed it.
pub fn session_path(id: &str) -> Option<PathBuf> {
    let projects = std::fs::read_dir(projects_root()).ok()?;
    for project in projects.flatten() {
        let path = project.path().join(format!("{id}.jsonl"));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

fn title_for(path: &Path) -> Option<String> {
    let meta = path.with_extension("meta.json");
    let text = std::fs::read_to_string(meta).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value["title"]
        .as_str()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_string)
}

/// Command Code's transcript is pi-shaped already: `text` / `thinking` /
/// `tool_use` blocks, and tool output in a user message's `tool_result`
/// blocks. Only names and argument keys are translated, and tool results are
/// lifted out as the `toolResult` messages pi's hydration expects.
pub fn messages_from_records(records: &[Value]) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut tool_names: HashMap<String, String> = HashMap::new();

    for record in records {
        if record["type"].as_str() != Some("message") {
            continue;
        }
        let message = &record["message"];
        match message["role"].as_str() {
            Some("assistant") => {
                let mut blocks = Vec::new();
                for block in message["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                                blocks.push(json!({ "type": "text", "text": text }));
                            }
                        }
                        Some("thinking") => {
                            let text = block["thinking"]
                                .as_str()
                                .or_else(|| block["text"].as_str())
                                .unwrap_or_default();
                            if !text.is_empty() {
                                blocks.push(json!({ "type": "thinking", "thinking": text }));
                            }
                        }
                        Some("tool_use") => {
                            let id = block["id"].as_str().unwrap_or_default();
                            let (name, arguments) = canonical_tool(
                                block["name"].as_str().unwrap_or("tool"),
                                block.get("input"),
                            );
                            tool_names.insert(id.to_string(), name.clone());
                            let mut call = json!({
                                "type": "toolCall",
                                "id": id,
                                "name": name,
                            });
                            if let Some(object) = call.as_object_mut() {
                                object.insert("arguments".to_string(), arguments);
                            }
                            blocks.push(call);
                        }
                        _ => {}
                    }
                }
                if blocks.is_empty() {
                    continue;
                }
                let mut raw = json!({
                    "role": "assistant",
                    "content": blocks,
                });
                if let Some(usage) = record.get("usage") {
                    let mut fields = serde_json::Map::new();
                    fields.insert("output".to_string(), json!(output_tokens(usage)));
                    raw["usage"] = Value::Object(fields);
                }
                if let Some(timestamp) = record.get("timestamp") {
                    raw["timestamp"] = match timestamp {
                        Value::String(text) => match iso_to_ms(text) {
                            Some(ms) => json!(ms),
                            None => timestamp.clone(),
                        },
                        _ => timestamp.clone(),
                    };
                }
                messages.push(raw);
            }
            Some("user") => {
                // cmd nudges itself when a turn promises work and does none.
                // The record marks those (`meta.source`) and they are cmd's
                // own mechanic, not something the reader typed — keep them out
                // instead of attributing the wording to them.
                if message["meta"]["source"].as_str() == Some("followup") {
                    continue;
                }
                let mut text_blocks = Vec::new();
                for block in message["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                                text_blocks.push(json!({ "type": "text", "text": text }));
                            }
                        }
                        Some("tool_result") => {
                            let id = block["tool_use_id"].as_str().unwrap_or_default();
                            let output = tool_text(block.get("content"));
                            messages.push(json!({
                                "role": "toolResult",
                                "toolCallId": id,
                                "toolName": tool_names.get(id).cloned().unwrap_or_else(|| "tool".to_string()),
                                "isError": block["is_error"].as_bool().unwrap_or(false),
                                "content": [{ "type": "text", "text": output }],
                            }));
                        }
                        _ => {}
                    }
                }
                if !text_blocks.is_empty() {
                    let mut raw = json!({ "role": "user", "content": text_blocks });
                    if let Some(Value::String(timestamp)) = record.get("timestamp")
                        && let Some(ms) = iso_to_ms(timestamp)
                    {
                        raw["timestamp"] = json!(ms);
                    }
                    messages.push(raw);
                }
            }
            _ => {}
        }
    }
    messages
}

/// `2026-11-28T10:30:08.837Z` → milliseconds since the epoch. Command Code
/// stamps its entries as ISO strings; the transcript footer wants pi's number.
fn iso_to_ms(text: &str) -> Option<i64> {
    if text.len() < 20 {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: i64 = text.get(5..7)?.parse().ok()?;
    let day: i64 = text.get(8..10)?.parse().ok()?;
    let hour: i64 = text.get(11..13)?.parse().ok()?;
    let minute: i64 = text.get(14..16)?.parse().ok()?;
    let second: i64 = text.get(17..19)?.parse().ok()?;
    let millis: i64 = text
        .get(20..23)
        .and_then(|part| part.parse().ok())
        .unwrap_or(0);
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3_600 + minute * 60 + second) * 1_000 + millis)
}

/// Howard Hinnant's civil-date algorithm, which needs no timezone database.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

// MARK: - The cached catalog

/// Command Code's cached model catalog root. cmd files its caches under
/// version folders (`v1/`, …), so reading looks at the root and those folders.
fn catalog_root() -> PathBuf {
    crate::discovery::home_directory().join(".commandcode/cache/model-catalog")
}

/// The newest catalog file under a cache root: the root's own `*.json` files
/// and those in its version folders, so cmd's `v1/` layout is found too.
fn newest_catalog_file(root: &Path) -> Option<PathBuf> {
    fn collect(dir: &Path, into: &mut Vec<(SystemTime, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, into);
            } else if path.extension().is_some_and(|ext| ext == "json")
                && let Ok(modified) = entry.metadata().and_then(|meta| meta.modified())
            {
                into.push((modified, path));
            }
        }
    }
    let mut candidates = Vec::new();
    collect(root, &mut candidates);
    candidates
        .into_iter()
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, path)| path)
}

/// The catalog's model entries, from the newest cached file. `None` when no
/// readable catalog exists.
fn catalog_models(root: &Path) -> Option<Vec<Value>> {
    let text = std::fs::read_to_string(newest_catalog_file(root)?).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value["body"]["data"].as_array().cloned()
}

// MARK: - Reasoning efforts

/// The levels Command Code lists for a model, from its cached catalog.
/// `None` when the catalog is unreadable or the model is not in it.
pub fn efforts_for(model_id: &str) -> Option<Vec<String>> {
    let id = cli_model(model_id);
    let models = catalog_models(&catalog_root())?;
    for model in &models {
        if model["id"].as_str() == Some(id) {
            let levels = model["reasoningEfforts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|level| level.as_str().map(str::to_string))
                .collect::<Vec<_>>();
            return Some(levels);
        }
    }
    Some(Vec::new())
}

// MARK: - Plan coverage

/// Command Code's plan tiers in cmd's own order: a model is covered when its
/// catalog `minimumPlan` sits at or below the reader's plan here. This mirrors
/// the order cmd ranks model access by.
pub const PLAN_ORDER: &[&str] = &[
    "individual-go",
    "individual-go-v1",
    "individual-goat",
    "individual-pro",
    "individual-pro-v1",
    "individual-provider",
    "individual-max",
    "individual-ultra",
    "teams-pro",
];

/// The plan choices the settings screen offers, as (label, plan id).
pub const PLAN_CHOICES: &[(&str, &str)] = &[
    ("Go", "individual-go"),
    ("GOAT", "individual-goat"),
    ("Pro", "individual-pro"),
    ("Provider", "individual-provider"),
    ("Max", "individual-max"),
];

/// Where a plan sits in [`PLAN_ORDER`]; `None` for one cmd does not know.
pub fn plan_rank(plan: &str) -> Option<usize> {
    PLAN_ORDER.iter().position(|known| *known == plan)
}

/// The model ids a plan does not cover: every catalog model whose
/// `minimumPlan` outranks the plan. Ids are lowercased — cmd resolves model
/// ids case-insensitively. A model with no usable `minimumPlan` stays in, and
/// so does every id the catalog does not list; an unknown plan excludes
/// nothing.
fn excluded_ids(models: &[Value], plan: &str) -> HashSet<String> {
    let Some(reader_rank) = plan_rank(plan) else {
        return HashSet::new();
    };
    let mut excluded = HashSet::new();
    for model in models {
        let Some(id) = model["id"].as_str() else {
            continue;
        };
        let Some(minimum) = model["minimumPlan"].as_str() else {
            continue;
        };
        if plan_rank(minimum).is_some_and(|rank| rank > reader_rank) {
            excluded.insert(id.to_lowercase());
        }
    }
    excluded
}

/// pi's model list minus the Command Code models the plan does not cover.
/// Every other provider passes through untouched.
pub fn filter_by_plan(models: &[ModelInfo], plan: &str) -> Vec<ModelInfo> {
    let Some(excluded) = catalog_models(&catalog_root()).map(|models| excluded_ids(&models, plan))
    else {
        return models.to_vec();
    };
    retain_covered(models, &excluded)
}

fn retain_covered(models: &[ModelInfo], excluded: &HashSet<String>) -> Vec<ModelInfo> {
    models
        .iter()
        .filter(|model| {
            !is_command_code(model) || !excluded.contains(&cli_model(&model.id).to_lowercase())
        })
        .cloned()
        .collect()
}

pub fn cc_effort(level: Option<&str>, model: Option<&str>) -> Option<String> {
    let id = model?;
    // The picker's supported set, mirrored exactly: the catalog's efforts,
    // or every known effort when the catalog has none.
    let supported = match efforts_for(id) {
        Some(levels) if !levels.is_empty() => levels,
        _ => EFFORTS.iter().map(|level| level.to_string()).collect(),
    };
    Some(effort_for(level, &supported))
}

/// The level to pass for a known supported set: the chosen one when it is in
/// it, `off` otherwise. Passing no flag at all leaves cmd's own default,
/// which is reasoning-on for models like deepseek-v4.1-flash — and with
/// thinking on that model narrates the tool call it is about to make and
/// ends the turn without emitting it (the "keeps stopping mid-turn" report).
/// The interactive TUI runs these sessions with thinking off, which is why
/// the same query works there.
fn effort_for(level: Option<&str>, supported: &[String]) -> String {
    match level {
        Some(level) if supported.iter().any(|item| item == level) => level.to_string(),
        _ => "off".to_string(),
    }
}

// MARK: - One turn

/// pi-style record shapes produced by one Command Code turn.
///
/// The translator never emits anything the pi decoder does not already
/// understand, so streaming, tool rows, metrics and the settle state all run
/// through the same code as a pi turn.
pub struct Turn {
    round: Option<Round>,
    tools: HashMap<String, String>,
    session_id: Option<String>,
    settled: bool,
    error: Option<String>,
    /// Failure already reported this turn, so the result line and run_end
    /// cannot both raise a notice for the same stop.
    failure_reported: bool,
    /// Unknown event kinds already surfaced, one diagnostic per kind.
    reported_events: Vec<String>,
}

struct Round {
    text: String,
    started: Instant,
    output_tokens: u64,
}

impl Default for Turn {
    fn default() -> Self {
        Self::new()
    }
}

impl Turn {
    pub fn new() -> Self {
        Self {
            round: None,
            tools: HashMap::new(),
            session_id: None,
            settled: false,
            error: None,
            failure_reported: false,
            reported_events: Vec::new(),
        }
    }

    /// One stdout line's records, translated.
    pub fn handle(&mut self, record: &Value) -> Vec<Value> {
        match record["type"].as_str() {
            Some("event") => self.event(&record["event"]),
            Some("result") => {
                let mut out = Vec::new();
                if let Some(id) = record["sessionId"].as_str().filter(|id| !id.is_empty()) {
                    out.extend(self.adopt(id));
                }
                // The final result line carries the verdict. A failed run must
                // say so even when run_end already settled the turn — that is
                // exactly the silent mid-turn stop the user sees otherwise.
                if record["subtype"].as_str().unwrap_or("success") != "success" {
                    let message = result_failure_message(record);
                    self.report_failure(message, &mut out);
                    if !self.settled {
                        self.settled = true;
                        out.push(json!({ "type": "agent_settled", "aborted": false }));
                    }
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// One error notice under the turn, at most once per turn.
    fn report_failure(&mut self, message: String, out: &mut Vec<Value>) {
        if self.failure_reported {
            return;
        }
        self.failure_reported = true;
        out.push(failure_end(&message));
    }

    fn event(&mut self, event: &Value) -> Vec<Value> {
        match event["type"].as_str() {
            Some("run_start") => match event["sessionId"].as_str() {
                Some(id) if !id.is_empty() => self.adopt(id),
                _ => Vec::new(),
            },
            Some("message_start") => self.open_round(),
            Some("text_delta") => {
                let mut out = self.open_round();
                let delta = event["delta"].as_str().unwrap_or_default();
                if !delta.is_empty() {
                    if let Some(round) = self.round.as_mut() {
                        round.text.push_str(delta);
                    }
                    out.push(pi_text_delta(delta));
                }
                out
            }
            Some("thinking_start") => Vec::new(),
            Some("thinking_delta") => {
                let delta = event["delta"].as_str().unwrap_or_default();
                if delta.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({
                        "type": "message_update",
                        "assistantMessageEvent": { "type": "thinking_delta", "delta": delta },
                    })]
                }
            }
            Some("message_end") => self.close_round(event["content"].as_array()),
            Some("model_request_end") => {
                if let Some(usage) = event.get("usage")
                    && let Some(round) = self.round.as_mut()
                {
                    round.output_tokens = output_tokens(usage);
                }
                Vec::new()
            }
            Some("tool_queued") => {
                let mut out = self.close_open_round();
                let id = event["toolCallId"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("cc-tool-{}", self.tools.len()));
                let (name, arguments) = canonical_tool(
                    event["toolName"].as_str().unwrap_or("tool"),
                    event.get("input"),
                );
                self.tools.insert(id.clone(), name.clone());
                out.push(json!({
                    "type": "tool_execution_start",
                    "toolCallId": id,
                    "toolName": name,
                    "args": arguments,
                }));
                out
            }
            Some("tool_update") => {
                let id = event["toolCallId"].as_str().unwrap_or_default();
                let name = self.tools.get(id).cloned().unwrap_or_default();
                let partial = tool_text(event.get("partial"));
                if name == "bash" && !partial.is_empty() {
                    return vec![json!({
                        "type": "bash_execution_update",
                        "id": id,
                        "delta": partial,
                    })];
                }
                Vec::new()
            }
            Some("tool_completed") | Some("tool_errored") | Some("tool_denied") => {
                let failed = event["type"].as_str() != Some("tool_completed");
                let id = event["toolCallId"].as_str().unwrap_or_default();
                let name = self
                    .tools
                    .get(id)
                    .cloned()
                    .or_else(|| {
                        event["toolName"]
                            .as_str()
                            .map(|name| canonical_tool(name, None).0)
                    })
                    .unwrap_or_else(|| "tool".to_string());
                let output = if failed {
                    event["error"]
                        .as_str()
                        .or_else(|| event["reason"].as_str())
                        .or_else(|| event["message"].as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| tool_text(event.get("result")))
                } else {
                    tool_text(event.get("result"))
                };
                vec![json!({
                    "type": "tool_execution_end",
                    "toolCallId": id,
                    "toolName": name,
                    "result": { "content": [{ "type": "text", "text": output }] },
                    "isError": failed,
                })]
            }
            Some("server_tool_result") => {
                let mut out = self.close_open_round();
                let id = event["tool_use_id"].as_str().unwrap_or_default();
                let (name, arguments) =
                    canonical_tool(event["name"].as_str().unwrap_or("tool"), event.get("input"));
                out.push(json!({
                    "type": "tool_execution_start",
                    "toolCallId": id,
                    "toolName": name,
                    "args": arguments,
                }));
                out.push(json!({
                    "type": "tool_execution_end",
                    "toolCallId": id,
                    "toolName": name,
                    "result": { "content": [{ "type": "text",
                                              "text": tool_text(event.get("output")) }] },
                    "isError": false,
                }));
                out
            }
            Some("session_info") | Some("session_titled") => {
                let name = event["name"]
                    .as_str()
                    .or_else(|| event["title"].as_str())
                    .unwrap_or_default();
                if name.is_empty() {
                    return Vec::new();
                }
                vec![json!({ "type": "session_info_changed", "name": name })]
            }
            Some("run_error") => {
                self.error = Some(
                    event["error"]["message"]
                        .as_str()
                        .unwrap_or("Command Code reported a run error.")
                        .to_string(),
                );
                Vec::new()
            }
            Some("interrupted") => {
                self.error = Some("Command Code run interrupted.".to_string());
                Vec::new()
            }
            Some("run_end") => {
                self.settled = true;
                let mut out = self.close_open_round();
                // A run_error before run_end, or an end that is not a clean
                // end_turn, must not settle silently.
                let failure = self.error.take().or_else(|| {
                    let stop = event["result"]["stopReason"].as_str()?;
                    (stop != "end_turn")
                        .then(|| format!("Command Code stopped: run ended with {stop}."))
                });
                if let Some(message) = failure {
                    self.report_failure(message, &mut out);
                }
                out.push(json!({ "type": "agent_settled", "aborted": false }));
                out
            }
            other => {
                // Telemetry cmd emits for its own bookkeeping: recognized,
                // no UI meaning, and not worth a diagnostic.
                const KNOWN_TELEMETRY: [&str; 7] = [
                    "turn_start",
                    "turn_end",
                    "model_request_start",
                    "model_request_end",
                    "model_trace",
                    "thinking_end",
                    "tool_running",
                ];
                let kind = other.unwrap_or("<no type>").to_string();
                if KNOWN_TELEMETRY.contains(&kind.as_str()) {
                    return Vec::new();
                }
                // Everything else is surfaced once per turn, so a changed cmd
                // stream explains itself instead of vanishing.
                if self.reported_events.contains(&kind) {
                    return Vec::new();
                }
                self.reported_events.push(kind.clone());
                vec![json!({ "type": format!("command_code_event: {kind}") })]
            }
        }
    }

    /// The process is gone: report a failure that produced no `run_end`, then
    /// make sure the turn ends. `exit_code` names a nonzero exit when nothing
    /// more specific is known.
    pub fn finish(&mut self, stderr_tail: &str, exit_code: Option<i32>) -> Vec<Value> {
        if self.settled {
            return Vec::new();
        }
        self.settled = true;
        let mut out = self.close_open_round();
        let message = self
            .error
            .clone()
            .or_else(|| {
                let tail = stderr_tail.trim();
                (!tail.is_empty()).then(|| tail.lines().last().unwrap_or(tail).to_string())
            })
            .unwrap_or_else(|| match exit_code {
                Some(code) if code != 0 => {
                    format!("Command Code exited with code {code} before the turn finished.")
                }
                _ => "Command Code exited before the turn finished.".to_string(),
            });
        out.push(json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [],
                "stopReason": "error",
                "errorMessage": message,
            },
        }));
        out.push(json!({ "type": "agent_settled", "aborted": false }));
        out
    }

    /// The process was killed by the user or by a session switch.
    pub fn abort(&mut self) -> Vec<Value> {
        if self.settled {
            return Vec::new();
        }
        self.settled = true;
        let mut out = self.close_open_round();
        out.push(json!({ "type": "agent_settled", "aborted": true }));
        out
    }

    fn adopt(&mut self, id: &str) -> Vec<Value> {
        if self.session_id.as_deref() == Some(id) {
            return Vec::new();
        }
        self.session_id = Some(id.to_string());
        // An id pi can never have issued, so this does not clear pi's own
        // in-flight command.
        vec![json!({
            "id": "command-code-session",
            "type": "response",
            "command": "command_code_session",
            "success": true,
            "data": { "sessionId": id },
        })]
    }

    fn open_round(&mut self) -> Vec<Value> {
        if self.round.is_some() {
            return Vec::new();
        }
        self.round = Some(Round {
            text: String::new(),
            started: Instant::now(),
            output_tokens: 0,
        });
        vec![json!({
            "type": "message_start",
            "message": { "role": "assistant" },
        })]
    }

    fn close_round(&mut self, content: Option<&Vec<Value>>) -> Vec<Value> {
        let Some(round) = self.round.take() else {
            return Vec::new();
        };
        let text = content
            .into_iter()
            .flatten()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = if text.is_empty() { round.text } else { text };
        vec![json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": text }],
                "usage": { "output": round.output_tokens },
                "durationMs": round.started.elapsed().as_millis() as u64,
                "timestamp": gpui_kit::format::now_ms(),
            },
        })]
    }

    /// A tool call between rounds closes the streaming row, so the tool card
    /// lands under the text that introduced it.
    fn close_open_round(&mut self) -> Vec<Value> {
        self.close_round(None)
    }
}

fn pi_text_delta(delta: &str) -> Value {
    json!({
        "type": "message_update",
        "assistantMessageEvent": { "type": "text_delta", "delta": delta },
    })
}

/// An assistant message that failed — the shape the transcript renders as an
/// error notice under the turn.
fn failure_end(message: &str) -> Value {
    json!({
        "type": "message_end",
        "message": {
            "role": "assistant",
            "content": [],
            "stopReason": "error",
            "errorMessage": message,
        },
    })
}

/// What the final result line says about a failed run, best detail first.
fn result_failure_message(record: &Value) -> String {
    let subtype = record["subtype"].as_str().unwrap_or("error");
    let stop = record["stopReason"].as_str().unwrap_or("unknown");
    let detail = record["error"]["message"]
        .as_str()
        .map(str::to_string)
        .or_else(|| record["errorMessage"].as_str().map(str::to_string))
        .or_else(|| record["error"].as_str().map(str::to_string));
    match detail {
        Some(detail) => format!("Command Code stopped: {detail} ({subtype}, {stop})"),
        None => format!("Command Code stopped: {subtype} ({stop})"),
    }
}

// MARK: - Process

pub struct TurnRequest {
    pub executable: PathBuf,
    pub project: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Zero data retention for this turn (`CMD_ZDR=1`).
    pub zdr: bool,
    pub session: Option<String>,
    pub prompt: String,
}

/// The running `cmd` process for one turn.
pub struct TurnProcess {
    child: Arc<Mutex<Option<Child>>>,
    aborted: Arc<AtomicBool>,
}

impl TurnProcess {
    pub fn terminate(&self) {
        self.aborted.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for TurnProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Runs one turn. Records are sent into the session's existing stream, so the
/// transcript, busy state and metrics need no separate path.
pub fn spawn_turn(
    request: TurnRequest,
    records: mpsc::Sender<RpcMessage>,
) -> std::io::Result<TurnProcess> {
    let mut command = Command::new(&request.executable);
    command
        .arg("-p")
        .arg("--output-format")
        .arg("json")
        .arg("--yolo")
        .arg("--tools-all")
        .arg("--skip-onboarding")
        .arg("--no-auto-update")
        .current_dir(&request.project)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::discovery::inherit_login_path(&mut command);
    apply_zdr(&mut command, request.zdr);
    if let Some(session) = request.session.as_deref().filter(|s| !s.is_empty()) {
        command.arg("--session").arg(session);
    }
    if let Some(model) = request.model.as_deref().filter(|m| !m.is_empty()) {
        command.arg("--model").arg(cli_model(model));
    }
    if let Some(effort) = request.effort.as_deref().filter(|e| !e.is_empty()) {
        command.arg("--effort").arg(effort);
    }
    command.arg("--").arg(&request.prompt);

    let mut child = command.spawn()?;
    let stdout = child.stdout.take().ok_or_else(pipe_missing)?;
    let stderr = child.stderr.take().ok_or_else(pipe_missing)?;
    let child = Arc::new(Mutex::new(Some(child)));
    let aborted = Arc::new(AtomicBool::new(false));

    let stderr_tail = Arc::new(Mutex::new(String::new()));
    thread::spawn({
        let stderr_tail = stderr_tail.clone();
        move || collect_stderr(stderr, stderr_tail)
    });

    thread::spawn({
        let child = child.clone();
        let aborted = aborted.clone();
        move || {
            let mut records = records;
            let reader = BufReader::new(stdout);
            let mut turn = Turn::new();
            // Blocking send, like pi's reader (rpc::read_records): a full
            // channel slows this pump down instead of dropping records —
            // losing a delta, a tool end or the settle record would leave the
            // transcript wrong or the chat stuck busy. A send error means the
            // receiver is gone, so nothing more can be delivered.
            let mut push = |record: Value| {
                futures::executor::block_on(records.send(RpcMessage::Record(record))).is_ok()
            };
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                for record in turn.handle(&value) {
                    if !push(record) {
                        break;
                    }
                }
            }
            let tail = stderr_tail
                .lock()
                .map(|tail| tail.clone())
                .unwrap_or_default();
            // Reap first: the exit code decides what finish() reports when
            // neither a run_end nor stderr says why the turn ended.
            let exit_code =
                if let Some(mut child) = child.lock().ok().and_then(|mut slot| slot.take()) {
                    child.wait().ok().and_then(|status| status.code())
                } else {
                    None
                };
            let records_out = if aborted.load(Ordering::Relaxed) {
                turn.abort()
            } else {
                turn.finish(&tail, exit_code)
            };
            for record in records_out {
                let _ = push(record);
            }
        }
    });

    Ok(TurnProcess { child, aborted })
}

fn pipe_missing() -> std::io::Error {
    std::io::Error::other("pipe was not created")
}

/// The turn's ZDR flag: `CMD_ZDR=1` when the setting is on, explicitly
/// removed when it is off — the app's setting decides either way, not a
/// stray shell export (a Finder launch never sees the shell's value
/// anyway). Command Code only; this never touches pi's environment.
fn apply_zdr(command: &mut Command, zdr: bool) {
    if zdr {
        command.env("CMD_ZDR", "1");
    } else {
        command.env_remove("CMD_ZDR");
    }
}

fn collect_stderr(stderr: impl Read, shared: Arc<Mutex<String>>) {
    let mut reader = BufReader::new(stderr);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                lines.push(line.trim_end().to_string());
                if lines.len() > 40 {
                    lines.remove(0);
                }
                if let Ok(mut tail) = shared.lock() {
                    *tail = lines.join("\n");
                }
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Record, decode};

    fn record(value: Value) -> Record {
        decode(value)
    }

    #[test]
    fn tool_names_and_arguments_match_pis_vocabulary() {
        let (name, args) = canonical_tool(
            "read_file",
            Some(&json!({ "file_path": "/tmp/a.rs", "offset": 4 })),
        );
        assert_eq!(name, "read");
        assert_eq!(args["path"], "/tmp/a.rs");

        let (name, args) = canonical_tool(
            "edit_file",
            Some(&json!({
                "file_path": "/tmp/a.rs",
                "old_string": "one",
                "new_string": "two"
            })),
        );
        assert_eq!(name, "edit");
        assert_eq!(args["path"], "/tmp/a.rs");
        assert_eq!(args["edits"][0]["oldText"], "one");
        assert_eq!(args["edits"][0]["newText"], "two");

        let (name, args) = canonical_tool("shell_command", Some(&json!({ "command": "ls" })));
        assert_eq!(name, "bash");
        assert_eq!(args["command"], "ls");

        assert_eq!(canonical_tool("web_fetch", None).0, "webfetch");
        assert_eq!(canonical_tool("web_search", None).0, "web_search");
    }

    #[test]
    fn a_streamed_round_looks_like_a_pi_turn() {
        let mut turn = Turn::new();
        turn.handle(&json!({
            "type": "event",
            "event": { "type": "run_start", "sessionId": "abc" }
        }));
        assert!(matches!(
            record(
                turn.handle(&json!({
                    "type": "event",
                    "event": { "type": "message_start" }
                }))[0]
                    .clone()
            ),
            Record::AssistantStarted
        ));
        let delta = turn.handle(&json!({
            "type": "event",
            "event": { "type": "text_delta", "delta": "Hel" }
        }));
        assert_eq!(
            record(delta[0].clone()),
            Record::AssistantDelta("Hel".into())
        );

        // Usage is reported by the request, then the message closes.
        turn.handle(&json!({
            "type": "event",
            "event": { "type": "model_request_end", "usage": { "outputTokens": 42 } }
        }));
        let end = turn.handle(&json!({
            "type": "event",
            "event": {
                "type": "message_end",
                "content": [{ "type": "text", "text": "Hello" }]
            }
        }));
        let Record::AssistantEnded {
            text,
            output_tokens,
            duration_ms,
            timestamp_ms,
            cancelled,
            error,
        } = record(end[0].clone())
        else {
            panic!("expected a message_end");
        };
        assert_eq!(text, "Hello");
        assert_eq!(output_tokens, Some(42));
        assert!(duration_ms.is_some());
        assert!(timestamp_ms.is_some());
        assert!(!cancelled);
        assert!(error.is_none());
    }

    #[test]
    fn reasoning_streams_as_pi_thinking_deltas() {
        let mut turn = Turn::new();
        assert!(
            turn.handle(&json!({
                "type": "event",
                "event": { "type": "thinking_start" }
            }))
            .is_empty()
        );
        let out = turn.handle(&json!({
            "type": "event",
            "event": { "type": "thinking_delta", "delta": "hmm" }
        }));
        assert_eq!(
            record(out[0].clone()),
            Record::ThinkingDelta("hmm".to_string())
        );
    }

    #[test]
    fn tools_become_pi_tool_records_with_canonical_names() {
        let mut turn = Turn::new();
        let started = turn.handle(&json!({
            "type": "event",
            "event": {
                "type": "tool_queued",
                "toolCallId": "t1",
                "toolName": "read_file",
                "input": { "file_path": "/tmp/a.rs" }
            }
        }));
        let Record::ToolStarted { id, name, args } = record(started[0].clone()) else {
            panic!("expected a tool start");
        };
        assert_eq!(id, "t1");
        assert_eq!(name, "read");
        assert_eq!(args["path"], "/tmp/a.rs");

        let ended = turn.handle(&json!({
            "type": "event",
            "event": {
                "type": "tool_completed",
                "toolCallId": "t1",
                "toolName": "read_file",
                "result": [{ "type": "text", "text": "contents" }]
            }
        }));
        let Record::ToolEnded {
            id,
            name,
            output,
            is_error,
        } = record(ended[0].clone())
        else {
            panic!("expected a tool end");
        };
        assert_eq!(id, "t1");
        assert_eq!(name, "read");
        assert_eq!(output, "contents");
        assert!(!is_error);
    }

    #[test]
    fn a_turn_ends_with_pi_settle_and_an_error_is_reported() {
        let mut turn = Turn::new();
        let out = turn.handle(&json!({
            "type": "event",
            "event": { "type": "run_end" }
        }));
        assert_eq!(out.len(), 1);
        assert_eq!(record(out[0].clone()), Record::Settled { aborted: false });

        let mut turn = Turn::new();
        turn.handle(&json!({
            "type": "event",
            "event": { "type": "run_error", "error": { "message": "boom" } }
        }));
        let out = turn.finish("stderr tail", None);
        let records: Vec<Record> = out.into_iter().map(record).collect();
        assert!(matches!(
            &records[0],
            Record::AssistantEnded { error: Some(message), .. } if message == "boom"
        ));
        assert!(matches!(records[1], Record::Settled { .. }));
    }

    #[test]
    fn a_failed_result_line_is_reported_after_run_end() {
        let mut turn = Turn::new();
        let mut out = turn.handle(&json!({
            "type": "event",
            "event": { "type": "run_end", "result": { "stopReason": "end_turn" } }
        }));
        out.extend(turn.handle(&json!({
            "type": "result",
            "subtype": "error_during_execution",
            "stopReason": "error",
            "sessionId": "abc"
        })));
        let records: Vec<Record> = out.into_iter().map(record).collect();
        assert!(
            records.iter().any(|row| matches!(
                row,
                Record::AssistantEnded { error: Some(message), .. }
                    if message.contains("error_during_execution")
            )),
            "the result line's verdict must surface: {records:?}"
        );
        // Exactly one settle: run_end already settled, the failure only adds
        // the notice.
        assert_eq!(
            records
                .iter()
                .filter(|row| matches!(row, Record::Settled { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn a_run_error_before_run_end_survives_the_settle() {
        let mut turn = Turn::new();
        turn.handle(&json!({
            "type": "event",
            "event": { "type": "run_error", "error": { "message": "boom" } }
        }));
        let out = turn.handle(&json!({
            "type": "event",
            "event": { "type": "run_end", "result": { "stopReason": "end_turn" } }
        }));
        let records: Vec<Record> = out.into_iter().map(record).collect();
        assert!(
            records.iter().any(|row| matches!(
                row,
                Record::AssistantEnded { error: Some(message), .. } if message == "boom"
            )),
            "run_end must not swallow the earlier run_error: {records:?}"
        );
        assert_eq!(
            records
                .iter()
                .filter(|row| matches!(row, Record::Settled { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn an_end_that_is_not_end_turn_is_reported_once() {
        let mut turn = Turn::new();
        let out = turn.handle(&json!({
            "type": "event",
            "event": { "type": "run_end", "result": { "stopReason": "max_turns" } }
        }));
        // The result line repeats the verdict; the flag keeps one notice.
        turn.handle(&json!({
            "type": "result",
            "subtype": "error_max_turns",
            "stopReason": "max_turns"
        }));
        let records: Vec<Record> = out.into_iter().map(record).collect();
        assert!(
            records.iter().any(|row| matches!(
                row,
                Record::AssistantEnded { error: Some(message), .. } if message.contains("max_turns")
            )),
            "a cap-hit must not settle silently: {records:?}"
        );
        assert_eq!(
            records
                .iter()
                .filter(|row| matches!(row, Record::Settled { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn finish_names_a_nonzero_exit_code() {
        let mut turn = Turn::new();
        let out = turn.finish("", Some(8));
        let records: Vec<Record> = out.into_iter().map(record).collect();
        assert!(matches!(
            &records[0],
            Record::AssistantEnded { error: Some(message), .. } if message.contains("code 8")
        ));

        let mut turn = Turn::new();
        let out = turn.finish("", None);
        let records: Vec<Record> = out.into_iter().map(record).collect();
        assert!(matches!(
            &records[0],
            Record::AssistantEnded { error: Some(message), .. }
                if message == "Command Code exited before the turn finished."
        ));
    }

    #[test]
    fn each_unknown_event_kind_is_reported_once() {
        let mut turn = Turn::new();
        let first = turn.handle(&json!({
            "type": "event",
            "event": { "type": "some_future_event", "detail": "x" }
        }));
        let second = turn.handle(&json!({
            "type": "event",
            "event": { "type": "some_future_event", "detail": "y" }
        }));
        assert_eq!(first.len(), 1);
        assert!(second.is_empty(), "one diagnostic per kind per turn");
        assert!(matches!(record(first[0].clone()), Record::Unhandled(kind)
                if kind.contains("some_future_event")));
    }

    #[test]
    fn zdr_is_set_or_removed_on_the_turn_environment() {
        use std::ffi::OsStr;

        let mut on = Command::new("cmd");
        apply_zdr(&mut on, true);
        assert!(on.get_envs().any(|(key, value)| {
            key == OsStr::new("CMD_ZDR") && value == Some(OsStr::new("1"))
        }));

        // Off means explicitly removed, so a stray shell export cannot win
        // over the app's setting.
        let mut off = Command::new("cmd");
        apply_zdr(&mut off, false);
        assert!(
            off.get_envs()
                .any(|(key, value)| key == OsStr::new("CMD_ZDR") && value.is_none())
        );
    }

    #[test]
    fn effort_defaults_to_off_and_honours_a_supported_level() {
        // The pure decision, no catalog on disk: an unset or unusable level
        // pins thinking off, a supported level is passed through, and with no
        // model there is nothing to pin (cmd picks its own default).
        let supported = ["off", "low", "high"]
            .iter()
            .map(|level| level.to_string())
            .collect::<Vec<_>>();
        assert_eq!(effort_for(None, &supported), "off");
        assert_eq!(effort_for(Some("high"), &supported), "high");
        assert_eq!(effort_for(Some("nonsense"), &supported), "off");
        assert_eq!(effort_for(Some("low"), &[]), "off");
        assert_eq!(cc_effort(Some("high"), None), None);
        assert_eq!(cc_effort(None, None), None);
    }

    #[test]
    fn plan_ranks_follow_cmds_order() {
        assert_eq!(plan_rank("individual-go"), Some(0));
        assert!(plan_rank("individual-goat") < plan_rank("individual-pro"));
        assert!(plan_rank("individual-pro") < plan_rank("individual-provider"));
        assert!(plan_rank("individual-provider") < plan_rank("individual-max"));
        assert_eq!(plan_rank("individual-nonsense"), None);
    }

    #[test]
    fn a_plan_excludes_only_the_models_its_rank_cannot_reach() {
        let models = vec![
            json!({ "id": "go-model", "minimumPlan": "individual-go" }),
            json!({ "id": "goat-model", "minimumPlan": "individual-goat" }),
            json!({ "id": "pro-model", "minimumPlan": "individual-pro" }),
            json!({ "id": "provider-model", "minimumPlan": "individual-provider" }),
            json!({ "id": "max-model", "minimumPlan": "individual-max" }),
            json!({ "id": "MiXeD-CaSe", "minimumPlan": "individual-goat" }),
            json!({ "id": "no-plan" }),
            json!({ "id": "future-plan", "minimumPlan": "individual-future" }),
        ];

        let excluded = excluded_ids(&models, "individual-go");
        assert!(excluded.contains("goat-model"));
        assert!(excluded.contains("pro-model"));
        assert!(excluded.contains("provider-model"));
        assert!(excluded.contains("max-model"));
        // Ids are compared the way cmd resolves them: case-insensitively.
        assert!(excluded.contains("mixed-case"));
        assert!(!excluded.contains("go-model"));
        // A model the plan rule cannot judge stays in the list.
        assert!(!excluded.contains("no-plan"));
        assert!(!excluded.contains("future-plan"));

        // GOAT keeps the goat tier and still hides pro and above.
        let excluded = excluded_ids(&models, "individual-goat");
        assert!(!excluded.contains("go-model"));
        assert!(!excluded.contains("goat-model"));
        assert!(excluded.contains("pro-model"));

        // An unknown plan excludes nothing at all.
        assert!(excluded_ids(&models, "individual-nonsense").is_empty());
    }

    #[test]
    fn only_command_code_models_are_filtered_and_a_display_prefix_strips() {
        let excluded = HashSet::from(["claude-opus-5-5".to_string()]);
        let models = vec![
            ModelInfo {
                provider: PROVIDER.to_string(),
                id: "claude-opus-5-5".to_string(),
                name: "Claude Opus 5.5".to_string(),
            },
            ModelInfo {
                // The display-only prefix cmd does not want.
                provider: PROVIDER.to_string(),
                id: "command-code/claude-opus-5-5".to_string(),
                name: "Claude Opus 5.5".to_string(),
            },
            ModelInfo {
                provider: PROVIDER.to_string(),
                id: "deepseek/deepseek-v4.1-flash".to_string(),
                name: "DeepSeek V4.1 Flash".to_string(),
            },
            ModelInfo {
                provider: "opencode-go".to_string(),
                id: "claude-opus-5-5".to_string(),
                name: "Claude Opus 5.5".to_string(),
            },
        ];
        let kept = retain_covered(&models, &excluded);
        // Both spellings of the excluded model go; the covered Command Code
        // model and the other provider's one stay.
        assert_eq!(kept.len(), 2);
        assert!(
            kept.iter()
                .any(|model| model.id == "deepseek/deepseek-v4.1-flash")
        );
        assert!(kept.iter().any(|model| model.provider == "opencode-go"));
    }

    #[test]
    fn the_newest_catalog_file_is_found_under_version_folders() {
        let root =
            std::env::temp_dir().join(format!("pie-crust-cc-catalog-{}", std::process::id()));
        let versioned = root.join("v1");
        std::fs::create_dir_all(&versioned).expect("fixture dir");
        let older = versioned.join("catalog-old.json");
        let newer = versioned.join("catalog-new.json");
        std::fs::write(&older, "{}").expect("fixture");
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&newer, "{}").expect("fixture");
        assert_eq!(newest_catalog_file(&root), Some(newer));

        // A missing root has no catalog to read.
        assert_eq!(newest_catalog_file(&root.join("nowhere")), None);
        std::fs::remove_dir_all(&root).expect("fixture cleanup");
    }

    #[test]
    fn the_catalog_models_come_from_the_newest_file() {
        let root =
            std::env::temp_dir().join(format!("pie-crust-cc-catalog-data-{}", std::process::id()));
        std::fs::create_dir_all(root.join("v1")).expect("fixture dir");
        std::fs::write(
            root.join("v1/catalog.json"),
            json!({ "body": { "data": [{ "id": "a" }, { "id": "b" }] } }).to_string(),
        )
        .expect("fixture");
        let models = catalog_models(&root).expect("catalog");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "a");
        std::fs::remove_dir_all(&root).expect("fixture cleanup");
    }

    #[test]
    fn known_telemetry_events_are_silent() {
        let mut turn = Turn::new();
        for kind in [
            "turn_start",
            "turn_end",
            "model_request_start",
            "model_request_end",
            "model_trace",
            "thinking_end",
            "tool_running",
        ] {
            let out = turn.handle(&json!({ "type": "event", "event": { "type": kind } }));
            assert!(out.is_empty(), "{kind} is telemetry, not a diagnostic");
        }
    }

    #[test]
    fn command_code_iso_timestamps_become_pi_milliseconds() {
        assert_eq!(iso_to_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(
            iso_to_ms("2026-11-28T10:00:00.000Z"),
            Some(1_795_860_000_000)
        );
        assert_eq!(
            iso_to_ms("2026-11-28T10:30:08.837Z"),
            Some(1_795_861_808_837)
        );
        assert_eq!(iso_to_ms("not a time"), None);
    }

    #[test]
    fn sessions_read_back_as_pi_messages() {
        let root =
            std::env::temp_dir().join(format!("pie-crust-cc-session-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("fixture dir");
        let path = root.join("s1.jsonl");
        let lines = [
            json!({
                "type": "session",
                "id": "s1",
                "cwd": "/tmp/project",
                "timestamp": "2026-11-28T10:00:00.000Z"
            }),
            json!({
                "type": "message",
                "message": { "role": "user", "content": [{ "type": "text", "text": "hi" }] }
            }),
            json!({
                "type": "message",
                "model": "deepseek/deepseek-v4.1-flash",
                "usage": { "outputTokens": 7 },
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "checking" },
                        { "type": "tool_use", "id": "t1", "name": "read_file",
                          "input": { "file_path": "/tmp/a.rs" } }
                    ]
                }
            }),
            json!({
                "type": "message",
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "t1",
                          "content": [{ "type": "text", "text": "fn main() {}" }] }
                    ]
                }
            }),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&path, lines).expect("write fixture");
        std::fs::write(root.join("s1.meta.json"), r#"{"title":"Fixture chat"}"#)
            .expect("write meta");

        let session = read_session(&path).expect("session");
        assert_eq!(session.title.as_deref(), Some("Fixture chat"));
        assert_eq!(
            session.model.as_deref(),
            Some("deepseek/deepseek-v4.1-flash")
        );
        assert_eq!(session.messages.len(), 3);
        assert_eq!(session.messages[0]["role"], "user");
        assert_eq!(session.messages[1]["role"], "assistant");
        assert_eq!(session.messages[1]["usage"]["output"], 7);
        assert_eq!(session.messages[1]["content"][1]["name"], "read");
        assert_eq!(
            session.messages[1]["content"][1]["arguments"]["path"],
            "/tmp/a.rs"
        );
        assert_eq!(session.messages[2]["role"], "toolResult");
        assert_eq!(session.messages[2]["toolName"], "read");
        assert_eq!(session.messages[2]["content"][0]["text"], "fn main() {}");

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn cmd_followups_stay_out_of_the_transcript() {
        let records = [
            json!({
                "type": "message",
                "message": {
                    "role": "user",
                    "content": [{ "type": "text", "text": "package it" }]
                }
            }),
            json!({
                "type": "message",
                "message": {
                    "role": "user",
                    "meta": { "source": "followup" },
                    "content": [{ "type": "text",
                        "text": "You ended your turn right after saying you were about to do something." }]
                }
            }),
            json!({
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "done" }]
                }
            }),
        ];
        let messages = messages_from_records(&records);
        // The nudge is cmd's own mechanic, so it must not appear as a user row.
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["content"][0]["text"], "package it");
        assert_eq!(messages[1]["role"], "assistant");
    }

    #[test]
    fn the_pi_model_id_is_already_the_cli_model() {
        assert_eq!(
            cli_model("deepseek/deepseek-v4.1-flash"),
            "deepseek/deepseek-v4.1-flash"
        );
        assert_eq!(cli_model("command-code/claude-sonnet-5"), "claude-sonnet-5");
        assert!(is_command_code(&model_for("claude-sonnet-5")));
        assert!(!is_command_code(&ModelInfo {
            provider: "openrouter".into(),
            id: "x".into(),
            name: "x".into()
        }));
    }
}
