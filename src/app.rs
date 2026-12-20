//! Application state: projects from disk, the one live pi child, model and
//! thinking choices, drafts, and the prompt loop.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::channel::mpsc;
use serde_json::Value;

use crate::command_code;
use crate::discovery;
use crate::history::PromptHistory;
use crate::protocol::{
    self, CommandInfo, ExtensionAnswer, ExtensionRequestKind, ModelInfo, Record,
};
use crate::rpc::{self, PiProcess, RpcMessage};
use crate::sessions::{Backend, ProjectGroup, SessionIndex};
use crate::storage::{self, Settings};
use crate::transcript::{Row, Tone, Transcript};

const DIAGNOSTICS_LIMIT: usize = 200;
pub(crate) const SIDEBAR_MIN: f32 = 220.0;
const SIDEBAR_MAX: f32 = 380.0;
const SIDEBAR_DEFAULT: f32 = 268.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// No pi child is running.
    Idle,
    /// A pi child is running for the open project.
    Ready,
    /// The child exited; open a session or start a chat to get a new one.
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Picker {
    None,
    Models,
    Thinking,
    /// The `/` command menu: pi's own `get_commands` list. The composer keeps
    /// focus — the menu filters on the token typed into it.
    Commands,
}

/// A spawn's stable identity. Records route by it — not by which slot the
/// chat is shown in: a running turn moves between the visible fields and the
/// hidden map when the reader switches away and back, and its follow task
/// keeps the id it captured at spawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChildId(u64);

/// One row of the session tab strip: the child that chat had while it was
/// visible, and its file once it has one. The active tab is the chat whose
/// child id matches the visible state — no separate index to drift.
#[derive(Clone, Debug)]
pub struct SessionTab {
    pub child: ChildId,
    pub file: Option<PathBuf>,
}

/// Concurrent running turns before the app asks which one to stop instead
/// of silently killing it. Children, not messages: a queued follow-up runs
/// on the child that already holds it, so only a dispatch adds one.
const MAX_RUNNING_TURNS: usize = 3;

/// The floor between two persisted viewed marks. The view marks the open
/// session on every streamed batch, and each mark is a full settings
/// rewrite, so without a floor an active turn hammers the disk dozens of
/// times a second. A mark inside the window still lands in memory
/// immediately (the dot clears at once); only the write waits.
const VIEWED_SAVE_INTERVAL_MS: u64 = 2_000;

/// A running turn whose chat is not on screen: every live-chat field the
/// visible state holds, moved aside intact so the child keeps working. The
/// struct literal in `suspend_running_turn` is what keeps the move complete —
/// a field added to AppState and forgotten here fails to compile.
struct HiddenTurn {
    process: Option<PiProcess>,
    cc_child: Option<command_code::TurnProcess>,
    transcript: Transcript,
    busy: bool,
    generation: u64,
    in_flight: Option<String>,
    queue: VecDeque<Value>,
    stream_buffer: String,
    stream_started: Option<std::time::Instant>,
    aborting: bool,
    loading_history: bool,
    /// pi is compacting this chat's context (`compaction_start` without its
    /// end yet): a rewind is refused while it runs.
    compacting: bool,
    pending_prompt: Option<(String, Vec<String>)>,
    queue_steering: Vec<String>,
    queue_follow_up: Vec<String>,
    session_file: Option<PathBuf>,
    session_name: Option<String>,
    backend: Backend,
    cc_session_id: Option<String>,
    cc_turn_started: Option<std::time::SystemTime>,
    /// Interactive extension requests seen while hidden. They are answered
    /// the moment they arrive — nothing renders for a hidden chat — so this
    /// is drained by `resume_hidden` rather than carried for display.
    extension_requests: VecDeque<(String, ExtensionRequestKind)>,
}
/// Whether `PI_MVP_TRACE=records` asked for the record-arrival trace — the
/// slow-settle investigation's stopwatch (see fix-slow-turn-settle.md).
/// Checked once; silent and free when unset.
fn trace_records_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PI_MVP_TRACE").is_some_and(|value| value == "records"))
}

/// One trace line: epoch milliseconds — the same clock the session file
/// stamps, so the two correlate — the routing decision, the child, and what
/// happened. Nothing is formatted unless the trace is on.
fn trace_line(route: &str, child: ChildId, kind: &str, detail: &str) {
    if !trace_records_on() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    eprintln!("[{now}] route={route} child={child:?} {kind} {detail}");
}

/// What one record contributes to the trace: its kind and the fields that
/// decide a turn (`message_end`, `agent_settled`, prompt dispositions).
/// Streamed deltas return `None` — they are the flood.
fn trace_kind(message: &RpcMessage) -> Option<(String, String)> {
    match message {
        RpcMessage::Record(value) => {
            let name = value["type"].as_str().unwrap_or("<no type>");
            if matches!(
                name,
                "message_update" | "bash_execution_update" | "tool_execution_update"
            ) {
                return None;
            }
            let detail = match name {
                "response" => format!(
                    "command={} success={} disposition={}",
                    value["command"].as_str().unwrap_or("?"),
                    value["success"].as_bool().unwrap_or(false),
                    value["data"]["disposition"].as_str().unwrap_or("-"),
                ),
                "message_end" => format!(
                    "role={} stop={}",
                    value["message"]["role"].as_str().unwrap_or("?"),
                    value["message"]["stopReason"].as_str().unwrap_or("?"),
                ),
                "extension_ui_request" => {
                    format!("method={}", value["method"].as_str().unwrap_or("?"))
                }
                _ => String::new(),
            };
            Some((name.to_string(), detail))
        }
        RpcMessage::Malformed(line) => Some((
            "malformed".to_string(),
            line.chars().take(60).collect::<String>(),
        )),
        RpcMessage::Stderr(line) => Some((
            "stderr".to_string(),
            line.chars().take(60).collect::<String>(),
        )),
        RpcMessage::Exited { .. } => Some(("exited".to_string(), String::new())),
    }
}

fn trace_record(route: &str, child: ChildId, message: &RpcMessage) {
    if !trace_records_on() {
        return;
    }
    if let Some((kind, detail)) = trace_kind(message) {
        trace_line(route, child, &kind, &detail);
    }
}

/// Where an "Edit prompt" rewind is in its two-request conversation with pi.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RewindState {
    /// `get_fork_messages` is in flight for the clicked prompt: how many
    /// newer text-bearing prompts the transcript had below it, its text
    /// (to corroborate the positional match), and whether it carried
    /// attachments (pi's fork returns text only).
    Resolving {
        offset_from_newest: usize,
        expected_text: String,
        attachments: bool,
    },
    /// `fork {entryId}` is in flight.
    Forking { attachments: bool },
}

/// Whether a transcript row can be rewound: `Unavailable` rows carry no
/// row-level action at all (not a stored user prompt); `Disabled` rows show
/// the action muted with `hint` as its reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewindAvailability {
    Unavailable,
    Disabled(&'static str),
    Ready,
}

/// One entry of pi's `get_fork_messages` answer: a user message pi can fork
/// before, with its stored text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ForkMessage {
    entry_id: String,
    text: String,
}

/// Reads pi's `get_fork_messages` data into entries, dropping malformed rows.
fn fork_messages(data: &Value) -> Vec<ForkMessage> {
    data["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| {
            Some(ForkMessage {
                entry_id: message["entryId"].as_str()?.to_string(),
                text: message["text"].as_str()?.to_string(),
            })
        })
        .collect()
}

/// Picks the fork entry for a clicked prompt. `offset_from_newest` is how
/// many newer text-bearing prompts the transcript had below it; pi lists
/// only text-bearing user entries in session order, so the same offset from
/// the tail names the candidate. Its text must corroborate the match; when
/// it does not (an extension or context edit can drop an entry from the
/// list), the closest text match wins, still biased to position. Text alone
/// never chooses among duplicates — position does.
fn pick_fork_entry<'a>(
    messages: &'a [ForkMessage],
    offset_from_newest: usize,
    expected_text: &str,
) -> Option<&'a ForkMessage> {
    let index = messages.len().checked_sub(offset_from_newest + 1)?;
    let expected = expected_text.trim();
    if messages[index].text.trim() == expected {
        return Some(&messages[index]);
    }
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.text.trim() == expected)
        .min_by_key(|(candidate, _)| candidate.abs_diff(index))
        .map(|(_, message)| message)
}

pub struct AppState {
    pub settings: Settings,
    /// Which agent runtime serves the open chat.
    pub backend: Backend,
    pub groups: Vec<ProjectGroup>,
    pub sessions_loaded: bool,
    pub current_project: Option<PathBuf>,
    pub selected_session: Option<PathBuf>,
    pub status: Status,
    pub transcript: Transcript,
    pub busy: bool,
    pub loading_history: bool,
    /// pi is compacting this chat's context: a rewind is refused until it
    /// ends (a busy chat — streaming, compacting or aborting — cannot rewind).
    pub compacting: bool,
    /// What the file preview painted for this open (message count and
    /// last message's timestamp), so the `get_messages` answer can be
    /// recognised as already-on-screen and skipped (option A). `None`
    /// until a preview lands; cleared on every switch/suspend.
    pub preview_tail: Option<(usize, Option<i64>)>,
    pub models: Vec<ModelInfo>,
    /// The list from the last run, so the picker is usable while pi starts.
    models_cache: Vec<ModelInfo>,
    /// The cache changed and should be written when the UI next pumps.
    models_cache_dirty: bool,
    pub current_model: Option<ModelInfo>,
    pub thinking_levels: Vec<String>,
    /// pi's `get_commands` answer — extension commands, prompt templates and
    /// skills. The composer's `/` menu lists these; never hard-coded here.
    pub commands: Vec<CommandInfo>,
    pub current_thinking: Option<String>,
    /// Each session's own thinking level, remembered across switches.
    /// In-memory only: a relaunch starts again from the last-used level.
    thinking_by_session: HashMap<PathBuf, String>,
    pub picker: Picker,
    /// Steering and follow-up texts pi reports as still waiting.
    pub queue_steering: Vec<String>,
    pub queue_follow_up: Vec<String>,
    /// The status lines pi's extensions report (`ctx.ui.setStatus`), keyed by
    /// the extension — the quota gauge the composer draws above its card.
    extension_statuses: HashMap<String, String>,
    /// Interactive extension requests waiting for the window to show them
    /// (`ui.select`/`ui.confirm`/`ui.input`): pi is parked on each until it
    /// is answered, so these are never older than the next frame — the view
    /// drains them ("presents" one) and answers through
    /// [`Self::answer_extension_request`], exactly once.
    pub pending_extension_requests: VecDeque<(String, ExtensionRequestKind)>,
    /// Command Code's session id for the open chat.
    pub cc_session_id: Option<String>,
    pub session_file: Option<PathBuf>,
    pub session_name: Option<String>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// Turns that have finished, not counting cancelled ones. The view reads
    /// the delta to raise the bell dot and the dock badge.
    pub turn_completions: u64,
    index: Arc<SessionIndex>,
    diagnostics: VecDeque<String>,
    process: Option<PiProcess>,
    next_request: u64,
    in_flight: Option<String>,
    /// Set while an export waits for its get_messages response: the request
    /// id it is paired with, and where the messages go. The response is
    /// forwarded there instead of hydrating the transcript — hydrating
    /// mid-turn would drop the warmup line and the echo guard.
    export_capture: Option<(String, std::sync::mpsc::Sender<Vec<Value>>)>,
    queue: VecDeque<Value>,
    sessions_dirty: bool,
    draft_text: String,
    /// The child the visible fields belong to; records route by it.
    pub child_id: ChildId,
    /// Monotonic source of child ids. `ChildId(0)` means "no child".
    next_child_id: u64,
    /// Running turns whose chat is not on screen, keyed by their child.
    hidden: HashMap<ChildId, HiddenTurn>,
    /// Sessions opened as tabs, in the order they were first opened.
    pub open_tabs: Vec<SessionTab>,
    /// Completions already raised as a nudge — one consumer across every
    /// follow task, so a hidden turn's finish cannot double-count.
    noted_completions: u64,
    /// Epoch ms of the last persisted viewed mark; `mark_viewed` defers
    /// the write past [`VIEWED_SAVE_INTERVAL_MS`] (see there).
    viewed_saved_ms: u64,
    aborting: bool,
    /// A prompt accepted while history was still loading; sent once
    /// get_messages has restored the transcript.
    pending_prompt: Option<(String, Vec<String>)>,
    /// An "Edit prompt" rewind in flight (see [`Self::begin_rewind`]): the
    /// plan while `get_fork_messages` resolves, or the fork wait itself.
    rewind: Option<RewindState>,
    /// The text pi's `fork` returned; installed as the new session file's
    /// draft when `get_state` reports that file (see `apply_state`).
    rewind_draft: Option<String>,
    /// A quiet notice (attachments were not carried over) shown once the
    /// fork's `get_messages` hydration has replaced the transcript — the
    /// hydration would wipe an earlier notice row.
    rewind_notice: Option<String>,
    /// The view's cue to reload the composer from `draft_text` and focus it.
    draft_reloaded: bool,
    /// Sent prompts, for the composer's Up/Down recall. In-memory only.
    pub prompt_history: PromptHistory,
    /// When the current Command Code turn was dispatched: only a session
    /// file written after it can belong to this turn.
    cc_turn_started: Option<std::time::SystemTime>,
    /// Assistant text waiting for the next coarse UI flush.
    stream_buffer: String,
    /// When the current assistant message started, for a local tok/s fallback.
    stream_started: Option<std::time::Instant>,
    /// The `cmd -p` turn in flight, if any.
    cc_child: Option<command_code::TurnProcess>,
    /// A remembered model was sent to pi for a new chat.
    restoring_model: bool,
    /// pi's session directory, kept so the index can be rebuilt when the
    /// Command Code adapter is toggled.
    sessions_dir: PathBuf,
    /// Bumped whenever a child is stopped or replaced. A reader task only
    /// applies messages while its generation is current, so the child the app
    /// just killed cannot report an exit into the next session.
    session_generation: u64,
}

impl AppState {
    /// Seeds the picker with the catalog pi reported last time. A fresh
    /// response replaces it as soon as the child is ready.
    pub fn load_cached_models(&mut self) {
        let models: Vec<ModelInfo> = storage::load_models().into_iter().map(info_of).collect();
        self.models_cache = models;
        self.refresh_visible_models();
    }

    /// The list the picker shows: what pi reported, minus the Command Code
    /// models the configured plan does not cover.
    fn refresh_visible_models(&mut self) {
        self.models =
            command_code::filter_by_plan(&self.models_cache, &self.settings.command_code_plan);
    }

    /// The status line pi's footer would draw: every extension status keyed
    /// in order, cleaned for painting, joined on one line.
    ///
    /// The nono extension's own report (\"nono sandbox\", sent only inside a
    /// nono sandbox) is normalised to `Nono: On`; when the extension reports
    /// nothing the line carries `Nono: Off` instead, so a pi chat always
    /// shows the sandbox state at a glance.
    ///
    /// Pi chats only: a Command Code chat still runs a pi child for its
    /// model catalog, and that child's extensions (the OpenCode quota
    /// slice among them) report statuses that have nothing to do with
    /// Command Code usage. Command Code's plan/credit usage has no
    /// headless readout — it lives at `/usage` in `cmd` and
    /// commandcode.ai/usage — so there is no Command Code line to draw
    /// in its place yet.
    pub fn status_line(&self) -> Option<String> {
        if self.backend != Backend::Pi || self.command_code_model_pending() {
            return None;
        }
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut nono_reported = false;
        for (key, text) in &self.extension_statuses {
            if key.eq_ignore_ascii_case("nono") {
                nono_reported = true;
                entries.push((key.clone(), "Nono: On".to_string()));
            } else {
                let text = clean_status_text(text);
                if !text.is_empty() {
                    entries.push((key.clone(), text));
                }
            }
        }
        if !nono_reported {
            entries.push(("nono".to_string(), "Nono: Off".to_string()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let parts: Vec<&str> = entries.iter().map(|(_, text)| text.as_str()).collect();
        Some(parts.join(" "))
    }

    pub fn new(settings: Settings, sessions_dir: PathBuf) -> Self {
        let command_code = settings.command_code_adapter;
        let mut state = Self {
            settings,
            backend: Backend::Pi,
            groups: Vec::new(),
            sessions_loaded: false,
            current_project: None,
            selected_session: None,
            status: Status::Idle,
            transcript: Transcript::default(),
            busy: false,
            loading_history: false,
            compacting: false,
            preview_tail: None,
            models: Vec::new(),
            models_cache: Vec::new(),
            models_cache_dirty: false,
            current_model: None,
            thinking_levels: Vec::new(),
            commands: Vec::new(),
            current_thinking: None,
            thinking_by_session: HashMap::new(),
            picker: Picker::None,
            queue_steering: Vec::new(),
            queue_follow_up: Vec::new(),
            extension_statuses: HashMap::new(),
            pending_extension_requests: VecDeque::new(),
            cc_session_id: None,
            session_file: None,
            session_name: None,
            context_tokens: None,
            context_window: None,
            turn_completions: 0,
            index: Arc::new(
                SessionIndex::new(sessions_dir.clone()).with_command_code(command_code),
            ),
            diagnostics: VecDeque::new(),
            process: None,
            next_request: 0,
            in_flight: None,
            export_capture: None,
            queue: VecDeque::new(),
            sessions_dirty: false,
            draft_text: String::new(),
            child_id: ChildId(0),
            next_child_id: 0,
            hidden: HashMap::new(),
            open_tabs: Vec::new(),
            noted_completions: 0,
            viewed_saved_ms: 0,
            aborting: false,
            pending_prompt: None,
            rewind: None,
            rewind_draft: None,
            rewind_notice: None,
            draft_reloaded: false,
            prompt_history: PromptHistory::default(),
            cc_turn_started: None,
            stream_buffer: String::new(),
            stream_started: None,
            cc_child: None,
            restoring_model: false,
            sessions_dir,
            session_generation: 0,
        };
        if let Some(project) = state
            .settings
            .last_project
            .clone()
            .filter(|path| path.is_dir())
        {
            state.current_project = Some(canonical(&project));
        }
        state
    }

    pub fn index(&self) -> Arc<SessionIndex> {
        self.index.clone()
    }

    pub fn take_sessions_dirty(&mut self) -> bool {
        std::mem::take(&mut self.sessions_dirty)
    }

    /// The model cache changed; hands it over once for a background write.
    pub fn take_models_cache_dirty(&mut self) -> Option<Vec<storage::ModelChoice>> {
        if !std::mem::take(&mut self.models_cache_dirty) {
            return None;
        }
        Some(self.models_cache.iter().map(choice_of).collect())
    }

    pub fn sidebar_width(&self) -> f32 {
        self.settings
            .sidebar_width
            .unwrap_or(SIDEBAR_DEFAULT)
            .clamp(SIDEBAR_MIN, SIDEBAR_MAX)
    }

    pub fn set_sidebar_width(&mut self, width: f32) {
        self.settings.sidebar_width = Some(width.clamp(SIDEBAR_MIN, SIDEBAR_MAX));
    }

    pub fn draft_text(&self) -> &str {
        &self.draft_text
    }

    pub fn set_draft(&mut self, text: &str) {
        self.draft_text = text.to_string();
        if let Some(file) = self.session_file.clone() {
            self.settings.set_draft(&file, text);
        }
    }

    pub fn has_live_session(&self) -> bool {
        self.process.is_some()
    }

    /// Whether a prompt row can be rewound right now. The menu reads this
    /// per row: `Unavailable` hides the action, `Disabled` shows it muted
    /// with its reason as the hint.
    pub fn rewind_availability(&self, row: usize) -> RewindAvailability {
        let Some(Row::User {
            text, persisted, ..
        }) = self.transcript.rows().get(row)
        else {
            return RewindAvailability::Unavailable;
        };
        if !*persisted {
            // The optimistic row for a prompt pi has not stored yet.
            return RewindAvailability::Unavailable;
        }
        if text.is_empty() {
            return RewindAvailability::Disabled("This prompt has no text to edit");
        }
        if self.backend != Backend::Pi {
            return RewindAvailability::Disabled("Command Code sessions cannot rewind");
        }
        if self.busy || self.aborting || self.compacting {
            return RewindAvailability::Disabled("Stop the turn first");
        }
        if self.process.is_none() {
            return RewindAvailability::Disabled("pi is not running");
        }
        if self.loading_history {
            return RewindAvailability::Disabled("Wait for the chat to finish loading");
        }
        if self.rewind.is_some() {
            return RewindAvailability::Disabled("Rewinding…");
        }
        RewindAvailability::Ready
    }

    /// Whether the view should offer the hover pencil on stored prompts at
    /// all (per-row eligibility still checks `Row::User.persisted` and text).
    pub fn prompt_rewind_allowed(&self) -> bool {
        self.backend == Backend::Pi
            && !self.busy
            && !self.aborting
            && !self.compacting
            && !self.loading_history
            && self.process.is_some()
            && self.rewind.is_none()
    }

    /// Starts an "Edit prompt" rewind at `row`: validates eligibility,
    /// records the clicked prompt's distance from the newest text-bearing
    /// prompt and asks pi for its forkable user entries. The rewind then
    /// proceeds through `handle_response` (get_fork_messages -> fork).
    pub fn begin_rewind(&mut self, row: usize) -> Result<(), String> {
        match self.rewind_availability(row) {
            RewindAvailability::Ready => {}
            RewindAvailability::Disabled(hint) => return Err(hint.to_string()),
            RewindAvailability::Unavailable => {
                return Err("This prompt cannot be edited.".to_string());
            }
        }
        let (offset_from_newest, expected_text, attachments) = {
            let Some(Row::User {
                text, attachments, ..
            }) = self.transcript.rows().get(row)
            else {
                return Err("This prompt cannot be edited.".to_string());
            };
            let offset = self
                .transcript
                .rows()
                .iter()
                .skip(row + 1)
                .filter(|candidate| {
                    matches!(
                        candidate,
                        Row::User { text, persisted: true, .. } if !text.is_empty()
                    )
                })
                .count();
            (offset, text.clone(), !attachments.is_empty())
        };
        self.rewind = Some(RewindState::Resolving {
            offset_from_newest,
            expected_text,
            attachments,
        });
        self.enqueue(protocol::get_fork_messages);
        Ok(())
    }

    /// Applies pi's `get_fork_messages` answer: resolves the clicked prompt
    /// to its entry id and sends `fork {entryId}`.
    fn apply_fork_messages(&mut self, data: &Value) {
        let Some(RewindState::Resolving {
            offset_from_newest,
            expected_text,
            attachments,
        }) = self.rewind.take()
        else {
            return;
        };
        let messages = fork_messages(data);
        match pick_fork_entry(&messages, offset_from_newest, &expected_text) {
            Some(entry) => {
                let entry_id = entry.entry_id.clone();
                self.rewind = Some(RewindState::Forking { attachments });
                self.enqueue(|id| protocol::fork(id, &entry_id));
            }
            None => {
                self.transcript.notice(
                    Tone::Error,
                    "Could not find that prompt to rewind — reopen the chat and try again.",
                );
            }
        }
    }

    /// Applies pi's `fork` answer. A cancelled fork changes nothing; a
    /// successful one adopts the new session on the same child: the state
    /// and history requests that follow point the chat, its tab and its
    /// draft at the forked file.
    fn apply_fork(&mut self, data: &Value) {
        let Some(RewindState::Forking { attachments }) = self.rewind.take() else {
            return;
        };
        if data["cancelled"].as_bool().unwrap_or(false) {
            self.transcript
                .notice(Tone::Info, "Fork cancelled by an extension");
            return;
        }
        let text = data["text"].as_str().unwrap_or_default().to_string();
        // The fork is a new session on the same child: drop what described
        // the old file — preview identity, the pending queue strip, the
        // extension statuses, the old name — before the new file's own
        // state and history land.
        self.preview_tail = None;
        self.queue_steering.clear();
        self.queue_follow_up.clear();
        self.extension_statuses.clear();
        self.session_name = None;
        self.pending_prompt = None;
        self.context_tokens = None;
        self.context_window = None;
        self.rewind_draft = Some(text);
        if attachments {
            self.rewind_notice = Some(
                "Attachments on that prompt were not carried over — re-attach them to the edited prompt."
                    .to_string(),
            );
        }
        self.enqueue(protocol::get_state);
        self.enqueue(protocol::get_messages);
        self.enqueue(protocol::get_session_stats);
    }

    /// Whether the view should reload the composer from `draft_text` now (a
    /// fork installed its returned prompt there) and focus it.
    pub fn take_draft_reloaded(&mut self) -> bool {
        std::mem::take(&mut self.draft_reloaded)
    }

    /// Whether the model picker can be opened right now: a live chat (whose
    /// runtime reports the catalog) or a cached catalog from `models.json` —
    /// so a model can be chosen before any chat exists, and the first
    /// prompt starts the session with it.
    pub fn can_pick_model(&self) -> bool {
        self.status == Status::Ready || !self.models.is_empty()
    }

    pub fn aborting(&self) -> bool {
        self.aborting
    }

    /// Keeps the open project visible in the sidebar even before it has any
    /// sessions on disk.
    pub fn ensure_current_project_group(&mut self) {
        let Some(project) = self.current_project.clone() else {
            return;
        };
        // A hidden project stays out of the sidebar, whatever it gains.
        if self.settings.is_project_hidden(&project) {
            return;
        }
        if self.groups.iter().any(|group| group.path == project) {
            return;
        }
        let name = project
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| project.display().to_string());
        self.groups.insert(
            0,
            ProjectGroup {
                path: project,
                name,
                sessions: Vec::new(),
            },
        );
    }

    /// Stops any child, clears the conversation, and makes `path` the project
    /// that "New chat" targets.
    pub fn enter_project(
        &mut self,
        path: &Path,
        new_chat: bool,
    ) -> Result<Option<mpsc::Receiver<RpcMessage>>, String> {
        let project = canonical(path);
        // Keeps the outgoing chat's memory, suspends its turn if one is
        // running, and kills an idle child — the same head every switch has.
        self.prepare_to_switch();
        self.current_project = Some(project.clone());
        self.selected_session = None;
        self.session_file = None;
        self.session_name = None;
        self.status = Status::Idle;
        self.transcript = Transcript::default();
        self.loading_history = false;
        self.preview_tail = None;
        self.busy = false;
        self.aborting = false;
        // Session-scoped state must not survive the switch: the context gauge,
        // the stream timer and the extension statuses belong to the chat that
        // was showing.
        self.stream_started = None;
        self.context_tokens = None;
        self.context_window = None;
        self.extension_statuses.clear();
        self.draft_text.clear();
        self.refresh_visible_models();
        self.restoring_model = false;
        // The chat stopped with the folder switch, but the chip must keep
        // showing what the next chat would use — the last model — not reset
        // to nothing.
        self.restore_last_model();
        self.resolve_thinking_for_current_model();
        self.picker = Picker::None;
        self.pending_prompt = None;
        self.settings.last_project = Some(project);
        self.sessions_dirty = true;
        self.ensure_current_project_group();
        if new_chat {
            self.start_new_chat().map(Some)
        } else {
            Ok(None)
        }
    }

    pub fn start_new_chat(&mut self) -> Result<mpsc::Receiver<RpcMessage>, String> {
        let cwd = self
            .current_project
            .clone()
            .ok_or_else(|| "Open a folder first (⌘O).".to_string())?;
        self.start_session(&cwd, None)
    }

    /// Kills the current child and starts `pi --mode rpc` in `cwd`, resuming
    /// `file` when given.
    pub fn start_session(
        &mut self,
        cwd: &Path,
        file: Option<&Path>,
    ) -> Result<mpsc::Receiver<RpcMessage>, String> {
        let project = canonical(cwd);
        self.save_pending_prompt();
        self.stash_thinking();
        self.stop_session();

        self.transcript = Transcript::default();
        self.diagnostics.clear();
        self.current_project = Some(project.clone());
        self.selected_session = None;
        self.session_file = None;
        self.session_name = None;
        self.status = Status::Idle;
        self.busy = false;
        self.aborting = false;
        self.stream_started = None;
        self.loading_history = false;
        self.preview_tail = None;
        self.refresh_visible_models();
        self.current_model = None;
        self.restoring_model = false;
        self.thinking_levels.clear();
        // A fresh child reports its own extension statuses; the previous
        // chat's line must not linger over it.
        self.extension_statuses.clear();
        self.context_tokens = None;
        self.context_window = None;
        self.picker = Picker::None;
        self.pending_prompt = None;
        self.sessions_dirty = true;
        self.draft_text = file
            .and_then(|file| self.settings.draft_for(file).map(str::to_string))
            .unwrap_or_default();

        let executable = discovery::find_pi().ok_or_else(|| {
            "pi was not found. Install pi, or set PI_EXECUTABLE to its path.".to_string()
        })?;
        // A Command Code chat is served by `cmd`; pi is only started for its
        // model catalog, so it gets no `--session` and keeps no history.
        let command_code_session = file.is_some_and(command_code::is_session_path);
        let pi_session = if command_code_session { None } else { file };
        let trusted = discovery::trust_decision(&project).unwrap_or(false);
        // The nono profile comes from the live setting override, so a
        // Settings change applies to the next chat without a relaunch. A
        // Command Code chat's catalog pi is wrapped too; cmd turns are not.
        let nono_profile = discovery::nono_profile();
        let (process, receiver) = rpc::spawn_pi(
            &executable,
            &project,
            pi_session,
            trusted,
            nono_profile.as_deref(),
        )
        .map_err(|error| format!("Could not start pi: {error}"))?;

        self.session_generation = self.session_generation.wrapping_add(1);
        // Records from this spawn route here until the next switch or spawn.
        self.child_id = self.fresh_child_id();
        self.process = Some(process);
        self.status = Status::Ready;
        self.backend = if command_code_session {
            Backend::CommandCode
        } else {
            Backend::Pi
        };
        self.cc_session_id = command_code_session
            .then(|| {
                file.and_then(|file| {
                    file.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                })
            })
            .flatten();
        self.selected_session = file.map(Path::to_path_buf);
        self.session_file = file.map(Path::to_path_buf);
        self.restore_thinking();
        self.loading_history = file.is_some();
        // The session file knows which model it was using; show that at once
        // instead of leaving the chip blank until pi reports state. A Command
        // Code provider is deliberately left to pi: seeding it could make the
        // first prompt bind this pi chat to `cmd`.
        if let Some(model) = file
            .filter(|_| !command_code_session)
            .and_then(|file| self.session_model(file))
            && !command_code::is_command_code(&model)
        {
            self.current_model = Some(model);
        }
        // The gauge has no equivalent head start from pi: its figure only
        // exists in the answer, and that answer sits behind the whole request
        // queue. The last reading remembered for this file draws instead.
        self.seed_remembered_usage();
        if file.is_none() {
            self.restore_last_model();
        }
        // No session memory to restore? Start from the level last chosen for
        // this model — then the settings default — instead of pi's default,
        // resolving against the model's remembered levels on the way; and,
        // because the level is now set, the enqueue block below sends it to
        // the fresh child.
        self.resolve_thinking_for_current_model();
        self.settings.last_project = Some(project);
        self.ensure_current_project_group();

        // pi runs in both modes — for Command Code only to supply the
        // catalog — so its command list loads either way.
        self.enqueue(protocol::get_commands);
        if command_code_session {
            // The view reads the chat from Command Code's own transcript; pi
            // only supplies the model list.
            self.enqueue(protocol::get_available_models);
        } else {
            if file.is_some() {
                self.enqueue(protocol::get_messages);
            }
            self.enqueue(protocol::get_state);
            // The gauge belongs to the session being looked at, not to the next
            // turn: ask for it here too, or opening a past session shows no
            // readout until the first prompt settles.
            self.enqueue(protocol::get_session_stats);
            self.enqueue(protocol::get_available_models);
            self.enqueue(protocol::get_available_thinking_levels);
            // A level chosen before this chat existed — or restored for it —
            // never reached a child: send it after get_state has reported
            // pi's own default, so the order is report, then set.
            if let Some(level) = self.current_thinking.clone() {
                self.enqueue(move |id| protocol::set_thinking_level(id, &level));
            }
        }
        Ok(receiver)
    }

    /// Sends one prompt. The transcript echoes it immediately; pi's events
    /// then fill in the assistant row.
    #[allow(dead_code)]
    pub fn send_prompt(&mut self, text: &str) -> Result<(), String> {
        self.send_prompt_with(text, &[])
    }

    /// Sends a prompt with image content attached. Images reach the model as
    /// image blocks rather than as named paths, which is the only way pi shows
    /// them to one — a text-only prompt can name a file but never carry it.
    pub fn send_prompt_with(
        &mut self,
        text: &str,
        images: &[crate::protocol::PromptImage],
    ) -> Result<(), String> {
        self.send_prompt_labeled(text, images, Vec::new())
    }

    /// As `send_prompt_with`, also carrying the attached files' names onto the
    /// echoed row so they box under it.
    pub fn send_prompt_labeled(
        &mut self,
        text: &str,
        images: &[crate::protocol::PromptImage],
        attachments: Vec<String>,
    ) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Type a prompt first.".to_string());
        }
        if self.busy {
            return Err("pi is still working on the last prompt.".to_string());
        }
        if self.rewind.is_some() {
            return Err("Finishing the rewind — send again in a moment.".to_string());
        }
        if self.pending_prompt.is_some() {
            return Err("Still holding your last prompt while the chat loads.".to_string());
        }
        if self.loading_history {
            // Command Code chats hydrate from their own file with no later
            // request to flush a queued prompt, so wait instead of losing it.
            if self.backend == Backend::CommandCode {
                return Err("The chat is still loading.".to_string());
            }
            // The transcript is still being restored; keep the prompt and
            // send it when get_messages lands. The row is visible immediately.
            self.pending_prompt = Some((text.to_string(), attachments.clone()));
            self.transcript
                .push_user_with_attachments(text, attachments);
            return Ok(());
        }
        if self.process.is_none() {
            return Err("Start a new chat first (⌘N).".to_string());
        }
        if self.should_bind_command_code() {
            self.bind_command_code();
        } else if self.command_code_conflict() {
            return Err(
                "Command Code models run in a new chat (⌘N). This chat keeps its own runtime."
                    .to_string(),
            );
        }
        let sent = match self.backend {
            Backend::Pi => self.dispatch_prompt_labeled(text, images, attachments),
            Backend::CommandCode => self.dispatch_command_code(text),
        };
        if sent.is_ok() {
            self.prompt_history.record(text);
        }
        sent
    }

    pub fn has_pending_prompt(&self) -> bool {
        self.pending_prompt.is_some()
    }

    pub fn has_stream_buffer(&self) -> bool {
        !self.stream_buffer.is_empty()
    }

    /// Changes only when the visible transcript's rows change, so the host can
    /// tell "new output arrived" from "a record came by".
    pub fn transcript_revision(&self) -> u64 {
        self.transcript.revision()
    }

    /// Applies buffered assistant text. Returns true when anything was added.
    pub fn flush_stream(&mut self) -> bool {
        if self.stream_buffer.is_empty() {
            return false;
        }
        let text = std::mem::take(&mut self.stream_buffer);
        self.transcript.apply(Record::AssistantDelta(text));
        true
    }

    pub fn pending_prompt(&self) -> Option<&str> {
        self.pending_prompt.as_ref().map(|(text, _)| text.as_str())
    }

    /// The quiet line that says a just-sent prompt is in flight: the model's
    /// name when known, until the turn produces output (or fails) and the
    /// transcript removes it.
    fn push_warmup(&mut self) {
        let text = match self.current_model.as_ref() {
            Some(model) => format!("{} is starting up…", model.label()),
            None => "Starting up…".to_string(),
        };
        self.transcript.push_warmup(text);
    }

    fn dispatch_prompt(
        &mut self,
        text: &str,
        images: &[crate::protocol::PromptImage],
    ) -> Result<(), String> {
        self.dispatch_prompt_labeled(text, images, Vec::new())
    }

    fn dispatch_prompt_labeled(
        &mut self,
        text: &str,
        images: &[crate::protocol::PromptImage],
        attachments: Vec<String>,
    ) -> Result<(), String> {
        if self.process.is_none() {
            return Err("pi is not running.".to_string());
        }
        let message = text.to_string();
        let images = images.to_vec();
        // pi stores image content without its file name, so remember the
        // names against this session and the send time: hydrate matches
        // them back onto the stored blocks when the chat reopens. A chat
        // whose session file pi has not allocated yet keeps the generic
        // marker — there is nothing to key the record on.
        if !images.is_empty()
            && let Some(file) = self.session_file.clone()
        {
            let sent_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|age| age.as_millis() as u64)
                .unwrap_or_default();
            self.settings.record_attachment_labels(
                &file,
                sent_ms,
                images.iter().map(|image| image.label.clone()).collect(),
            );
            self.save_settings();
        }
        self.enqueue(move |id| protocol::prompt_with_images(id, &message, &images));
        trace_line(
            "send",
            self.child_id,
            "prompt",
            &format!("chars={}", text.len()),
        );
        // pi creates a new chat's session file when it accepts the prompt;
        // arm a scan so the row lands now instead of at the next settle.
        self.sessions_dirty = true;
        // The pending path already echoed this prompt; hydration replaced the
        // transcript on success, but a failed hydration did not — do not
        // echo it twice.
        let echoed = self
            .transcript
            .last_user_text()
            .is_some_and(|last| last.trim() == text.trim());
        if !echoed {
            self.transcript
                .push_user_with_attachments(text, attachments);
        }
        self.transcript.begin_turn();
        self.push_warmup();
        self.busy = true;
        self.aborting = false;
        Ok(())
    }

    /// Stops the running turn; the session stays open.
    pub fn abort(&mut self) -> Result<(), String> {
        if self.process.is_none() {
            return Err("pi is not running.".to_string());
        }
        if !self.busy || self.aborting {
            return Ok(());
        }
        if self.backend == Backend::CommandCode {
            if let Some(child) = self.cc_child.take() {
                child.terminate();
            }
            self.aborting = true;
            return Ok(());
        }
        self.enqueue(protocol::abort);
        self.aborting = true;
        Ok(())
    }

    /// Flips the open chat to Command Code. Only the first prompt does this,
    /// so pi's session history is never silently abandoned.
    fn bind_command_code(&mut self) {
        self.backend = Backend::CommandCode;
        // The pi child's extension gauges belong to the pi chat this was;
        // Command Code usage is not read off them.
        self.extension_statuses.clear();
        self.session_file = None;
        self.selected_session = None;
        self.session_name = None;
        self.cc_session_id = None;
        self.loading_history = false;
        self.preview_tail = None;
        self.queue_steering.clear();
        self.queue_follow_up.clear();
        self.context_tokens = None;
        self.context_window = None;
        if let Some(model) = self.current_model.clone() {
            self.thinking_levels = cc_thinking_levels(&model);
            if self
                .current_thinking
                .as_ref()
                .is_some_and(|level| !self.thinking_levels.contains(level))
            {
                self.current_thinking = None;
            }
        }
    }

    fn dispatch_command_code(&mut self, text: &str) -> Result<(), String> {
        let records = self
            .process
            .as_ref()
            .map(|process| process.records())
            .ok_or_else(|| "Start a new chat first (⌘N).".to_string())?;
        let executable = discovery::find_command_code().ok_or_else(|| {
            "Command Code was not found. Install `cmd`, or set CMD_EXECUTABLE.".to_string()
        })?;
        let project = self
            .current_project
            .clone()
            .ok_or_else(|| "Open a folder first (⌘O).".to_string())?;
        let model = self.current_model.as_ref().map(|model| model.id.clone());
        // No chosen level means thinking off, never cmd's reasoning-on
        // default — see command_code::cc_effort.
        let effort = command_code::cc_effort(self.current_thinking.as_deref(), model.as_deref());
        let request = command_code::TurnRequest {
            executable,
            project,
            model,
            effort,
            zdr: self.settings.command_code_zdr,
            session: self.cc_session_id.clone(),
            prompt: text.to_string(),
        };
        self.cc_turn_started = Some(std::time::SystemTime::now());
        let child = command_code::spawn_turn(request, records)
            .map_err(|error| format!("Could not start Command Code: {error}"))?;
        self.cc_child = Some(child);
        // The session file appears as the turn starts; arm a scan for it.
        self.sessions_dirty = true;
        self.transcript.push_user(text);
        self.transcript.begin_turn();
        self.push_warmup();
        self.busy = true;
        self.aborting = false;
        self.queue_steering.clear();
        self.queue_follow_up.clear();
        Ok(())
    }

    pub fn command_code_enabled(&self) -> bool {
        self.settings.command_code_adapter
    }

    /// Turns the Command Code adapter on or off and rebuilds the session index
    /// so its chats appear or disappear with it.
    pub fn set_command_code_adapter(&mut self, enabled: bool) {
        if self.settings.command_code_adapter == enabled {
            return;
        }
        self.settings.command_code_adapter = enabled;
        self.index =
            Arc::new(SessionIndex::new(self.sessions_dir.clone()).with_command_code(enabled));
        self.sessions_dirty = true;
    }

    /// The plan whose models the picker offers; switching it re-filters the
    /// catalog pi reported. The settings screen's plan pills call this.
    pub fn set_command_code_plan(&mut self, plan: &str) {
        if self.settings.command_code_plan == plan {
            return;
        }
        self.settings.command_code_plan = plan.to_string();
        self.refresh_visible_models();
    }

    /// Recomputes the reasoning levels after the chat's model is known.
    pub fn refresh_command_code_thinking_levels(&mut self) {
        if let Some(model) = self.current_model.clone() {
            self.thinking_levels = cc_thinking_levels(&model);
            if self
                .current_thinking
                .as_ref()
                .is_some_and(|level| !self.thinking_levels.contains(level))
            {
                self.current_thinking = None;
            }
        }
    }

    pub fn has_chat_content(&self) -> bool {
        self.transcript.has_conversation()
    }

    /// A picked model that belongs to the other runtime than the open chat.
    ///
    /// With the adapter off a Command Code model is not another runtime: pi
    /// serves it from its own `command-code` provider, so picking one is a
    /// plain model change and never an offer to start a Command Code chat.
    pub fn picks_other_runtime(&self, model: &ModelInfo) -> bool {
        match self.backend {
            Backend::Pi => {
                self.settings.command_code_adapter
                    && command_code::is_command_code(model)
                    && self.has_chat_content()
            }
            Backend::CommandCode => !command_code::is_command_code(model),
        }
    }

    /// Adopts the model an existing chat was using.
    pub fn adopt_model(&mut self, model: ModelInfo) {
        if command_code::is_command_code(&model) && self.settings.command_code_adapter {
            self.thinking_levels = cc_thinking_levels(&model);
        }
        self.remember_model(&model);
        self.current_model = Some(model);
    }

    /// A fresh chat whose model the user already chose.
    pub fn start_chat_with_model(
        &mut self,
        model: ModelInfo,
    ) -> Result<mpsc::Receiver<RpcMessage>, String> {
        let receiver = self.start_new_chat()?;
        if self
            .current_model
            .as_ref()
            .is_some_and(|current| current.provider == model.provider && current.id == model.id)
        {
            return Ok(receiver);
        }
        if command_code::is_command_code(&model) {
            self.remember_model(&model);
            self.current_model = Some(model.clone());
            self.thinking_levels = cc_thinking_levels(&model);
            self.current_thinking = None;
        } else {
            self.choose_model(model);
        }
        Ok(receiver)
    }

    /// Sends a message into the running turn. pi takes it as soon as the
    /// current tool finishes, so the transcript row appears when pi echoes it.
    pub fn steer(&mut self, text: &str) -> Result<(), String> {
        if self.backend == Backend::CommandCode {
            return Err(
                "Steering isn't available in a Command Code chat: one turn is one process."
                    .to_string(),
            );
        }
        self.queue_message(text, protocol::steer)
    }

    /// Queues a message for after the running turn finishes.
    pub fn follow_up(&mut self, text: &str) -> Result<(), String> {
        if self.backend == Backend::CommandCode {
            return Err(
                "Command Code runs one turn at a time; send this when the turn ends.".to_string(),
            );
        }
        self.queue_message(text, protocol::follow_up)
    }

    fn queue_message(&mut self, text: &str, build: fn(&str, &str) -> Value) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Type a prompt first.".to_string());
        }
        if self.process.is_none() {
            return Err("pi is not running.".to_string());
        }
        if self.loading_history {
            return Err("The conversation is still loading.".to_string());
        }
        let message = text.to_string();
        self.enqueue(move |id| build(id, &message));
        Ok(())
    }

    /// Drops everything pi has queued for the current turn.
    pub fn clear_queue(&mut self) -> Result<(), String> {
        if self.backend == Backend::CommandCode {
            return Err("Command Code chats don't queue messages through pi.".to_string());
        }
        if self.process.is_none() {
            return Err("pi is not running.".to_string());
        }
        self.enqueue(protocol::clear_queue);
        Ok(())
    }

    /// Names the live session through pi, which owns the session file.
    pub fn set_session_name(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("Type a name first.".to_string());
        }
        if self.process.is_none() {
            return Err("Open a chat before renaming it.".to_string());
        }
        let name = name.to_string();
        self.session_name = Some(name.clone());
        self.enqueue(move |id| protocol::set_session_name(id, &name));
        self.sessions_dirty = true;
        Ok(())
    }

    /// Asks pi to summarize the conversation, optionally with instructions.
    pub fn compact(&mut self, instructions: Option<&str>) -> Result<(), String> {
        if self.process.is_none() {
            return Err("Open a chat before compacting it.".to_string());
        }
        let instructions = instructions
            .map(str::trim)
            .filter(|instructions| !instructions.is_empty())
            .map(str::to_string);
        self.enqueue(move |id| protocol::compact(id, instructions.as_deref()));
        Ok(())
    }

    /// The project a session belongs to, for palette jumps.
    pub fn session_cwd(&self, file: &Path) -> Option<PathBuf> {
        self.groups
            .iter()
            .find(|group| group.sessions.iter().any(|session| session.file == file))
            .map(|group| group.path.clone())
            .or_else(|| self.current_project.clone())
    }

    pub fn last_assistant_text(&self) -> Option<&str> {
        self.transcript.last_assistant_text()
    }

    pub fn is_pinned(&self, file: &Path) -> bool {
        self.settings.is_pinned(file)
    }

    /// The read watermark of one session, as epoch milliseconds.
    pub fn last_viewed_ms(&self, file: &Path) -> Option<u64> {
        self.settings.last_viewed_ms(file)
    }

    /// Whether one session's last turn errored (its row carries the red
    /// dot until it is opened or a later turn completes).
    pub fn is_failed(&self, file: &Path) -> bool {
        self.settings.is_failed(file)
    }

    /// Records what a file preview just painted (option A): the message
    /// count and the last message's timestamp. The `get_messages`
    /// answer is later compared against it.
    pub fn note_preview(&mut self, messages: &[Value]) {
        self.preview_tail = Some(message_tail(messages));
    }

    /// Whether a `get_messages` answer is the history the preview
    /// already painted — same count, same last-message stamp. Only a
    /// complete preview can match: a capped one (250 kept of more)
    /// must still be replaced by the authoritative window logic.
    pub fn preview_matches(&self, messages: &[Value]) -> bool {
        use crate::sessions::PREVIEW_MESSAGES;
        match self.preview_tail {
            Some((count, stamp)) if count < PREVIEW_MESSAGES => {
                count == messages.len() && stamp == message_tail(messages).1
            }
            _ => false,
        }
    }

    /// Whether older history can still be revealed for the open chat:
    /// the gate is showing, a session file is bound, and no turn is
    /// running (a reveal replaces the rows; a live turn owns them).
    pub fn can_reveal_older(&self) -> bool {
        !self.busy
            && !self.loading_history
            && self.transcript.has_older_history()
            && self.session_file.is_some()
    }

    /// The window size one reveal asks for: one more batch, or the
    /// whole history when `all`.
    pub fn reveal_window(&self, all: bool) -> usize {
        if all {
            usize::MAX
        } else {
            self.transcript
                .history_shown()
                .saturating_add(crate::transcript::HISTORY_MESSAGES)
        }
    }

    /// Applies a revealed older window read from the open session's
    /// file (option C): re-hydrate at the wider window and swap the
    /// rows in. The reveal is file-derived, so a file that changed
    /// under us (a compaction landed) simply re-windows — the tail
    /// guard in the view has already checked the file still belongs
    /// to the open chat.
    pub fn reveal_older(&mut self, messages: Vec<Value>) {
        let labels = self
            .session_file
            .as_ref()
            .map(|file| self.settings.attachment_labels_for(file))
            .unwrap_or_default();
        // The full count rides along so the gate closes exactly when
        // the window reaches the end — and stays honest when the
        // backward read stopped at a compaction.
        let total = self
            .transcript
            .history_total()
            .filter(|total| *total >= messages.len())
            .unwrap_or(messages.len());
        // Hydrate at exactly the read window (`messages` already is
        // that window): the standard 250 cap would silently re-cap a
        // 500-message reveal back to 250.
        let window = messages.len();
        let mut fresh = Transcript::hydrate_window_with_image_labels(&messages, window, &labels);
        fresh.note_history_total(total);
        self.transcript.reveal_history(fresh);
    }

    /// Records one session's read watermark at its latest activity (or
    /// now, when that is later — a future-dated message in the file must
    /// not resurrect the dot it was just read past). The view calls this
    /// on selection and on every event of an actively viewed session,
    /// mirroring pi-gui's `markSessionViewed`.
    pub fn mark_viewed(&mut self, file: &Path) {
        let activity_ms = self
            .groups
            .iter()
            .flat_map(|group| group.sessions.iter())
            .find(|session| session.file == file)
            .map(|session| session.updated);
        let activity_ms = activity_ms
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_millis() as u64);
        let now_ms = Self::now_ms();
        let viewed_ms = activity_ms.map_or(now_ms, |activity| activity.max(now_ms));
        self.mark_viewed_at_stamp(file, viewed_ms);
    }

    /// [`Self::mark_viewed`] with the stamp already resolved: lands the
    /// mark in memory and persists it at most once per
    /// [`VIEWED_SAVE_INTERVAL_MS`]. The mark is in memory immediately (the
    /// dot clears now); only the write waits. A streamed turn arrives in
    /// batches tens of times a second, and the stamp is the wall clock,
    /// so an unthrottled call rewrote the whole settings file on nearly
    /// every batch. The next explicit save (any other settings change)
    /// carries the mark along; a quit inside the window loses at most the
    /// last couple of seconds of it, and the dot simply comes back —
    /// nothing else rides on this write.
    fn mark_viewed_at_stamp(&mut self, file: &Path, viewed_ms: u64) {
        if !self.settings.mark_viewed_at(file, viewed_ms) {
            return;
        }
        if viewed_ms >= self.viewed_saved_ms.saturating_add(VIEWED_SAVE_INTERVAL_MS) {
            self.viewed_saved_ms = viewed_ms;
            self.save_settings();
        }
    }

    /// Epoch milliseconds now, the clock both viewed marks read.
    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|age| age.as_millis() as u64)
            .unwrap_or_default()
    }

    /// Records one session's last turn as failed (its red dot).
    fn mark_failed(&mut self, file: &Path) {
        self.settings.mark_failed(file);
        self.save_settings();
    }

    /// Clears one session's failed mark. Returns whether one was cleared.
    pub fn clear_failed(&mut self, file: &Path) -> bool {
        if self.settings.clear_failed(file) {
            self.save_settings();
            true
        } else {
            false
        }
    }

    /// Whether the open project is kept out of the sidebar.
    pub fn current_project_hidden(&self) -> bool {
        self.current_project
            .as_ref()
            .is_some_and(|project| self.settings.is_project_hidden(project))
    }

    /// Hides or shows a project folder in the sidebar. Touches no file: the
    /// sessions stay where they are, the group is simply not built until the
    /// project is unhidden.
    pub fn set_project_hidden(&mut self, project: &Path, hidden: bool) {
        if hidden {
            self.settings.hide_project(project);
        } else {
            self.settings.unhide_project(project);
        }
        self.sessions_dirty = true;
    }

    /// Pins or unpins a session in the sidebar; the app owns this, not pi.
    pub fn toggle_pin(&mut self, file: &Path) -> bool {
        let pinned = self.settings.toggle_pin(file);
        self.sessions_dirty = true;
        pinned
    }

    pub fn open_picker(&mut self, picker: Picker) {
        self.picker = picker;
    }

    pub fn close_picker(&mut self) {
        self.picker = Picker::None;
    }

    pub fn choose_model(&mut self, model: ModelInfo) {
        self.restoring_model = false;
        self.remember_model(&model);
        self.current_model = Some(model.clone());
        self.picker = Picker::None;
        // The model's levels (catalog or remembered), a chosen level the
        // model does not offer dropped, and the model's remembered level
        // back when nothing is chosen.
        self.resolve_thinking_for_current_model();
        if self.backend == Backend::CommandCode {
            return;
        }
        let provider = model.provider.clone();
        let id = model.id.clone();
        self.enqueue(move |request| protocol::set_model(request, &provider, &id));
    }

    /// Marks the model favourite or un-favourite for the picker's list, and
    /// returns the new state.
    pub fn toggle_favourite(&mut self, model: &ModelInfo) -> bool {
        self.settings
            .toggle_favourite(&model.provider, &model.id, &model.name)
    }

    pub fn choose_thinking(&mut self, level: &str) {
        self.current_thinking = Some(level.to_string());
        // Recorded against this session so switching away and back restores
        // it; a session without a file keeps only the last-used level.
        if let Some(file) = self.session_file.clone() {
            self.thinking_by_session.insert(file, level.to_string());
        }
        // And against the model, persisted: a fresh chat or a relaunch
        // starts from the last level chosen for it, not pi's default.
        if let Some(model) = self.current_model.as_ref() {
            self.settings
                .remember_chosen_thinking(&model.provider, &model.id, level);
        }
        self.picker = Picker::None;
        if self.backend == Backend::CommandCode {
            return;
        }
        let level = level.to_string();
        self.enqueue(move |request| protocol::set_thinking_level(request, &level));
    }

    /// Remembers the active thinking level against the session being left.
    /// Called before `session_file` is cleared on a switch.
    fn stash_thinking(&mut self) {
        if let Some(level) = self.current_thinking.clone()
            && let Some(file) = self.session_file.clone()
        {
            self.thinking_by_session.insert(file, level);
        }
    }

    /// Falls back to the level last chosen for the active model when the
    /// chat has no memory of its own — a fresh app, or a brand-new session.
    /// The per-session restore above wins whenever it has an entry; below
    /// the model's own level sits the settings default, for a model nothing
    /// was ever chosen for. The global default is checked against the
    /// model's levels whenever those are known, so a stale value cannot
    /// outrank what the model actually offers.
    fn restore_model_thinking(&mut self) {
        if self.current_thinking.is_some() {
            return;
        }
        let from_model = self.current_model.as_ref().and_then(|model| {
            self.settings
                .chosen_thinking_for(&model.provider, &model.id)
        });
        let level = from_model.or_else(|| {
            let global = self.settings.default_thinking.clone()?;
            if !self.thinking_levels.is_empty() && !self.thinking_levels.contains(&global) {
                return None;
            }
            Some(global)
        });
        if let Some(level) = level {
            self.current_thinking = Some(level);
        }
    }

    /// Resolves the active model's thinking state: the levels it offers —
    /// the Command Code catalog, or pi's last remembered answer — a chosen
    /// level the model does not offer dropped, and, when nothing is chosen,
    /// the level last chosen for the model.
    fn resolve_thinking_for_current_model(&mut self) {
        let Some(model) = self.current_model.clone() else {
            self.thinking_levels.clear();
            return;
        };
        if command_code::is_command_code(&model) && self.settings.command_code_adapter {
            // The catalog knows the levels with no runtime at all — so the
            // picker works before the first chat exists. Only while `cmd`
            // serves the model; with the adapter off pi does, and its own
            // levels apply.
            self.thinking_levels = cc_thinking_levels(&model);
        } else {
            // pi reports its levels per live runtime; the last answer is
            // remembered so the picker also works before a chat starts.
            self.thinking_levels = storage::thinking_levels_for(&model.provider, &model.id);
        }
        if self
            .current_thinking
            .as_ref()
            .is_some_and(|level| !self.thinking_levels.contains(level))
        {
            self.current_thinking = None;
        }
        self.restore_model_thinking();
    }

    /// Restores the incoming session's own level. A session without one keeps
    /// the level it inherited — a new session inherits the last-used level —
    /// and pi's own `get_state` still wins afterwards when
    /// it reports one.
    fn restore_thinking(&mut self) {
        if let Some(file) = self.session_file.clone()
            && let Some(level) = self.thinking_by_session.get(&file)
        {
            self.current_thinking = Some(level.clone());
        }
    }

    fn fresh_child_id(&mut self) -> ChildId {
        self.next_child_id += 1;
        ChildId(self.next_child_id)
    }

    /// The common head of every switch: keep the outgoing chat's memory,
    /// move a running turn aside so it survives, and kill an idle child —
    /// exactly as every switch did before turns could be suspended.
    pub fn prepare_to_switch(&mut self) {
        self.save_pending_prompt();
        self.stash_thinking();
        self.suspend_running_turn();
        if self.process.is_some() || self.cc_child.is_some() {
            self.stop_session();
        }
    }

    /// Moves the running chat into the hidden map. A switch then starts from
    /// clean visible fields without touching this child.
    fn suspend_running_turn(&mut self) {
        if !self.busy {
            return;
        }
        let id = self.child_id;
        let slot = HiddenTurn {
            process: self.process.take(),
            cc_child: self.cc_child.take(),
            transcript: std::mem::take(&mut self.transcript),
            busy: self.busy,
            generation: self.session_generation,
            in_flight: self.in_flight.take(),
            queue: std::mem::take(&mut self.queue),
            stream_buffer: std::mem::take(&mut self.stream_buffer),
            stream_started: self.stream_started.take(),
            aborting: std::mem::take(&mut self.aborting),
            loading_history: self.loading_history,
            compacting: self.compacting,
            pending_prompt: self.pending_prompt.take(),
            queue_steering: std::mem::take(&mut self.queue_steering),
            queue_follow_up: std::mem::take(&mut self.queue_follow_up),
            session_file: self.session_file.take(),
            session_name: self.session_name.take(),
            backend: self.backend,
            cc_session_id: self.cc_session_id.take(),
            cc_turn_started: self.cc_turn_started.take(),
            extension_requests: std::mem::take(&mut self.pending_extension_requests),
        };
        // The visible fields belong to no child until the next spawn: a
        // fresh id ensures the old child's records route to the slot, not
        // here.
        self.child_id = self.fresh_child_id();
        self.busy = false;
        self.loading_history = false;
        self.compacting = false;
        self.preview_tail = None;
        self.aborting = false;
        self.restoring_model = false;
        // An export waiting on this chat's get_messages would mispair a
        // later one; it fails cleanly instead.
        self.export_capture = None;
        self.rewind = None;
        self.rewind_draft = None;
        self.rewind_notice = None;
        self.draft_reloaded = false;
        self.hidden.insert(id, slot);
    }

    /// Puts a hidden turn back into the visible fields. Its child keeps
    /// running, and its follow task — which never stopped — starts routing
    /// here again because the ids match once more.
    pub fn resume_hidden(&mut self, id: ChildId) -> bool {
        let Some(slot) = self.hidden.remove(&id) else {
            return false;
        };
        self.child_id = id;
        self.process = slot.process;
        self.cc_child = slot.cc_child;
        self.transcript = slot.transcript;
        self.busy = slot.busy;
        self.session_generation = slot.generation;
        self.in_flight = slot.in_flight;
        self.queue = slot.queue;
        self.stream_buffer = slot.stream_buffer;
        self.stream_started = slot.stream_started;
        self.aborting = slot.aborting;
        self.loading_history = slot.loading_history;
        self.compacting = slot.compacting;
        self.pending_prompt = slot.pending_prompt;
        self.queue_steering = slot.queue_steering;
        self.queue_follow_up = slot.queue_follow_up;
        self.session_file = slot.session_file;
        self.session_name = slot.session_name;
        self.backend = slot.backend;
        self.cc_session_id = slot.cc_session_id;
        self.cc_turn_started = slot.cc_turn_started;
        // Requests that arrived while this chat was visible but were never
        // presented ride back with it; hidden arrivals were declined on
        // the spot (see `apply_hidden`), so pi is never left waiting.
        self.pending_extension_requests
            .extend(slot.extension_requests);
        // Chat-scoped view state follows the chat back.
        self.status = Status::Ready;
        self.diagnostics.clear();
        // The hidden turn's own statuses were never tracked; the line waits
        // for the child's next report instead of showing another chat's.
        self.extension_statuses.clear();
        self.context_tokens = None;
        self.context_window = None;
        if let Some(file) = self.session_file.clone() {
            self.selected_session = Some(file.clone());
            self.draft_text = self
                .settings
                .draft_for(&file)
                .map(str::to_string)
                .unwrap_or_default();
        }
        self.seed_remembered_usage();
        self.restore_thinking();
        // Whatever a fresh start would have asked for; the turn's own events
        // continue on the follow task that is already running.
        self.enqueue(protocol::get_state);
        self.enqueue(protocol::get_session_stats);
        if self.loading_history {
            self.enqueue(protocol::get_messages);
        }
        true
    }

    /// The hidden turn serving this session file, if any: switching back
    /// resumes it instead of spawning a second child on the same file.
    pub fn hidden_id_for_file(&self, file: &Path) -> Option<ChildId> {
        self.hidden
            .iter()
            .find(|(_, slot)| slot.session_file.as_deref() == Some(file))
            .map(|(id, _)| *id)
    }

    /// Records the visible chat as a tab: reactivates the tab for this
    /// file (or this child), pushes a new one otherwise, and prunes tabs
    /// whose chat no longer exists — a fileless chat switched away from
    /// while idle is gone, and its tab must not linger. A hidden session
    /// never holds a tab (its title lookup reads the filtered groups),
    /// so opening one — a stale palette row, say — closes any tab it
    /// had instead of recording a new one; the chat itself still opens.
    pub fn touch_tab(&mut self, file: Option<PathBuf>) {
        if let Some(file) = file.as_deref()
            && self.settings.is_session_hidden(file)
        {
            self.close_tab_for_file(file);
            return;
        }
        let child = self.child_id;
        self.open_tabs.retain(|tab| {
            tab.file.is_some() || tab.child == child || self.hidden.contains_key(&tab.child)
        });
        if let Some(tab) = self.open_tabs.iter_mut().find(|tab| tab.child == child) {
            if tab.file.is_none() {
                tab.file = file;
            }
            return;
        }
        if let Some(file) = &file
            && let Some(tab) = self
                .open_tabs
                .iter_mut()
                .find(|tab| tab.file.as_ref() == Some(file))
        {
            tab.child = child;
            return;
        }
        self.open_tabs.push(SessionTab { child, file });
    }

    /// Whether a tab is the visible chat: by file once the chat has one —
    /// which keeps the highlight through a `⌘.` stop, where the child is
    /// gone but the chat is not — else by the child it spawned with.
    pub fn tab_is_active(&self, tab: &SessionTab) -> bool {
        if let Some(file) = &tab.file {
            return self.session_file.as_ref() == Some(file);
        }
        tab.child == self.child_id
    }

    /// The visible chat's tab learns its file before the chat is torn
    /// down — but only a file pi has actually written. State reports the
    /// planned path as soon as the session is created, before the first
    /// prompt: an idle chat switched away before prompting never creates
    /// that file, and a tab keyed to it would show pi's raw timestamp
    /// stem forever and never prune (reported 2026-12-04).
    pub fn backfill_active_tab(&mut self) {
        let Some(index) = self.active_tab_index() else {
            return;
        };
        if self.open_tabs[index].file.is_none()
            && let Some(file) = self.session_file.clone()
            && file.is_file()
        {
            self.open_tabs[index].file = Some(file);
        }
    }

    /// The visible chat's tab, if it has one.
    pub fn active_tab_index(&self) -> Option<usize> {
        self.open_tabs
            .iter()
            .position(|tab| self.tab_is_active(tab))
    }

    /// Whether the turn a tab names is running — visible or suspended.
    pub fn tab_is_running(&self, child: ChildId) -> bool {
        (child == self.child_id && self.busy)
            || self.hidden.get(&child).is_some_and(|slot| slot.busy)
    }

    /// A snapshot of every running turn's key — child id for tabs,
    /// file for sidebar rows — in a sorted, comparable form. The view
    /// takes one per batch and asks whether it moved: a hidden turn's
    /// records never repaint the visible chat (`route` returns false),
    /// so this is the signal that starts and stops the dots while
    /// working off screen (user report, 2026-12-14).
    pub fn running_snapshot(&self) -> Vec<(u64, Option<PathBuf>)> {
        let mut running: Vec<(u64, Option<PathBuf>)> = Vec::new();
        if self.busy {
            running.push((self.child_id.0, self.session_file.clone()));
        }
        for (child, slot) in &self.hidden {
            if slot.busy {
                running.push((child.0, slot.session_file.clone()));
            }
        }
        running.sort();
        running.dedup();
        running
    }

    /// Whether the session at `file` is mid-turn — the visible chat, or a
    /// suspended one. The sidebar's running dot reads this per row: a
    /// session working off screen pulses exactly like the selected one
    /// (user report, 2026-12-14: only the selected session pulsed).
    pub fn session_is_running(&self, file: &Path) -> bool {
        (self.session_file.as_deref() == Some(file) && self.busy)
            || self
                .hidden
                .values()
                .any(|slot| slot.busy && slot.session_file.as_deref() == Some(file))
    }

    /// Whether a tab's chat is suspended (still working off screen).
    pub fn is_turn_suspended(&self, child: ChildId) -> bool {
        self.hidden.contains_key(&child)
    }

    /// Closes the tab at `index`. Returns the child to activate instead
    /// when it was the visible chat — the neighbour taking its place, else
    /// the last tab (the browser rule); `None` when an inactive tab closed
    /// or the last visible tab simply lost its tab (the chat lives on).
    pub fn close_tab(&mut self, index: usize) -> Option<ChildId> {
        let tab = self.open_tabs.get(index)?;
        let was_active = self.tab_is_active(tab);
        self.open_tabs.remove(index);
        if !was_active {
            return None;
        }
        self.open_tabs
            .get(index)
            .or_else(|| self.open_tabs.last())
            .map(|tab| tab.child)
    }

    /// Closes the visible chat's tab — what ⌘W asks for. Same hand-over
    /// as [`Self::close_tab`] on the active index; `None` (and no tab
    /// touched) when the visible chat has no tab.
    pub fn close_active_tab(&mut self) -> Option<ChildId> {
        let index = self.active_tab_index()?;
        self.close_tab(index)
    }

    /// Closes the tab for `file`, if one is open — what hiding a session
    /// asks for: its row drops from the filtered groups the tab titles
    /// read, so a lingering tab would rename itself "Untitled chat".
    /// The tab is matched the three ways a chat can hold one: by its
    /// recorded file, by the suspended slot serving that file, or as
    /// the visible fileless chat. Strip entry only, as `close_tab`: a
    /// suspended turn keeps running off screen, and the visible chat
    /// (when the hand-over already switched away) is never disturbed.
    /// Returns whether a tab was closed.
    pub fn close_tab_for_file(&mut self, file: &Path) -> bool {
        let suspended_child = self.hidden_id_for_file(file);
        let visible_child = (self.session_file.as_deref() == Some(file)).then_some(self.child_id);
        let before = self.open_tabs.len();
        self.open_tabs.retain(|tab| {
            tab.file.as_deref() != Some(file)
                && Some(tab.child) != suspended_child
                && !(tab.file.is_none() && Some(tab.child) == visible_child)
        });
        self.open_tabs.len() != before
    }

    /// The generation of the child `id` names: the visible chat's, or the
    /// hidden slot's — both move with the chat, so a switched-away child
    /// keeps the generation its reader captured. `None` means no such child
    /// (reaped or replaced): its late records must not land anywhere.
    pub fn generation_of(&self, id: ChildId) -> Option<u64> {
        if id == self.child_id {
            return Some(self.session_generation);
        }
        self.hidden.get(&id).map(|slot| slot.generation)
    }

    /// Applies one record from the child `id` belongs to. The visible
    /// child's records run the normal path; a hidden turn's stream into its
    /// slot, and a child that no longer exists is dropped.
    pub fn route(&mut self, id: ChildId, message: RpcMessage) -> bool {
        let label = if id == self.child_id {
            "visible"
        } else if self.hidden.contains_key(&id) {
            "hidden"
        } else {
            // No slot, no child: its records land nowhere — which is
            // exactly what the slow-settle trace must be able to see.
            "stale"
        };
        trace_record(label, id, &message);
        if id == self.child_id {
            return self.handle_rpc(message);
        }
        match message {
            RpcMessage::Record(value) => {
                self.apply_hidden(id, protocol::decode(value));
                // A hidden stream never repaints the visible chat.
                false
            }
            RpcMessage::Malformed(_) => false,
            // A hidden chat's sandboxed stderr (nono's banner) has no
            // visible home; dropping it matches Malformed above.
            RpcMessage::Stderr(_) => false,
            RpcMessage::Exited { .. } => {
                // The child is gone either way; its turn cannot continue.
                self.finish_hidden_turn(id, false);
                false
            }
        }
    }

    /// A hidden turn's records: they stream into its own transcript, and the
    /// two ways a hidden turn can end — a settled agent, or a prompt that
    /// pi answered `handled` (a slash command: no agent turn follows) —
    /// reap it. Other responses are id-paired and their data dropped: it
    /// describes the hidden chat and is re-issued on resume.
    fn apply_hidden(&mut self, id: ChildId, record: Record) {
        let mut finish: Option<bool> = None;
        let mut failed_file: Option<PathBuf> = None;
        let mut cleared_file: Option<PathBuf> = None;
        {
            let Some(slot) = self.hidden.get_mut(&id) else {
                return;
            };
            match record {
                Record::Response {
                    id: response_id,
                    command,
                    success,
                    error,
                    data,
                } => {
                    if slot.in_flight.as_deref() == response_id.as_deref() {
                        slot.in_flight = None;
                    }
                    if command == "prompt" {
                        let handled = success
                            && data.as_ref().is_some_and(|data| {
                                data["disposition"].as_str() == Some("handled")
                            });
                        if handled {
                            slot.busy = false;
                            slot.transcript.clear_warmup();
                            finish = Some(false);
                        } else if !success {
                            slot.busy = false;
                            let detail = error.as_deref().unwrap_or("no detail from pi");
                            slot.transcript
                                .notice(Tone::Error, format!("prompt failed: {detail}"));
                            slot.transcript.clear_warmup();
                            finish = Some(false);
                        }
                    }
                }
                ended @ Record::AssistantEnded { .. } => {
                    // The hidden turn's outcome marks its session's row
                    // just as the visible path does; the mark itself is
                    // applied after the slot borrow ends.
                    let Record::AssistantEnded {
                        cancelled, error, ..
                    } = &ended
                    else {
                        unreachable!("the binding only matches AssistantEnded")
                    };
                    if let Some(file) = slot.session_file.clone() {
                        if error.is_some() {
                            failed_file = Some(file);
                        } else if !*cancelled {
                            cleared_file = Some(file);
                        }
                    }
                    slot.transcript.apply(ended);
                }
                Record::Settled { aborted } => {
                    slot.transcript.apply(Record::Settled { aborted });
                    slot.busy = false;
                    slot.aborting = false;
                    slot.compacting = false;
                    slot.stream_started = None;
                    finish = Some(!aborted);
                }
                Record::SessionNameChanged { name } => {
                    // The transcript drops this record; without it the slot's
                    // name (the stop chooser's label, and what resume
                    // restores) stays whatever it was at suspend time.
                    slot.session_name = Some(name);
                }
                Record::ExtensionRequest { id, kind } => {
                    // Nothing renders for a hidden chat, and pi is parked
                    // on this id: decline it now, on the child's own wire.
                    // The send bypasses the queue like every other answer.
                    if let Some(process) = slot.process.as_ref() {
                        let _ = process.send(protocol::extension_ui_response(&id, kind.decline()));
                    }
                    if let Some(notice) = kind.decline_notice() {
                        slot.transcript.notice(Tone::Info, notice);
                    }
                }
                Record::CompactionStarted => {
                    slot.compacting = true;
                    slot.transcript.apply(Record::CompactionStarted);
                }
                Record::CompactionEnded { aborted, error } => {
                    slot.compacting = false;
                    slot.transcript
                        .apply(Record::CompactionEnded { aborted, error });
                }
                other => {
                    slot.transcript.apply(other);
                }
            }
        }
        if let Some(file) = failed_file {
            self.mark_failed(&file);
        }
        if let Some(file) = cleared_file {
            self.clear_failed(&file);
        }
        if let Some(count_completion) = finish {
            self.finish_hidden_turn(id, count_completion);
        }
    }

    /// A hidden turn is over: reap both its children through the normal
    /// lifecycle and drop the slot — the session file holds the conversation
    /// now, so returning later starts from it.
    fn finish_hidden_turn(&mut self, id: ChildId, count_completion: bool) {
        let Some(slot) = self.hidden.remove(&id) else {
            return;
        };
        if let Some(mut process) = slot.process {
            process.terminate();
        }
        if let Some(child) = slot.cc_child {
            child.terminate();
        }
        if count_completion {
            // The reply exists nowhere on screen: the nudge always applies.
            self.turn_completions += 1;
        }
        self.sessions_dirty = true;
    }

    /// Running turns: hidden slots that are actually working, plus the
    /// visible one. An aborting slot is on its way out and stops counting.
    fn running_turns(&self) -> usize {
        self.hidden.values().filter(|slot| !slot.aborting).count() + usize::from(self.busy)
    }

    pub fn at_running_turn_cap(&self) -> bool {
        self.running_turns() >= MAX_RUNNING_TURNS
    }

    /// The running turns for the chooser: id, a label that reads as a chat,
    /// and the file it is writing to. Sorted, so the modal is deterministic;
    /// aborting slots are already leaving and are not offered.
    pub fn hidden_turns(&self) -> Vec<(ChildId, String, String)> {
        let mut turns: Vec<(ChildId, String, String)> = self
            .hidden
            .iter()
            .filter(|(_, slot)| !slot.aborting)
            .map(|(id, slot)| {
                let label = slot
                    .session_name
                    .clone()
                    .or_else(|| {
                        slot.session_file.as_ref().and_then(|file| {
                            file.file_stem()
                                .map(|stem| stem.to_string_lossy().into_owned())
                        })
                    })
                    .unwrap_or_else(|| "New chat".to_string());
                let detail = slot
                    .session_file
                    .as_ref()
                    .map(|file| {
                        file.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .unwrap_or_else(|| "not saved yet".to_string());
                (*id, label, detail)
            })
            .collect();
        turns.sort_by(|a, b| a.1.cmp(&b.1));
        turns
    }

    /// The cap chooser's answer: stop that running turn. pi is asked to
    /// abort first — it writes what it has, and the aborted settle reaps the
    /// slot through the normal path, exactly like ⌘. for the visible chat.
    /// A child that cannot answer is stopped hard: no response will come.
    pub fn stop_hidden_turn(&mut self, id: ChildId) -> bool {
        let abort_sent = match self.hidden.get_mut(&id) {
            Some(slot) => {
                if slot.aborting {
                    return true;
                }
                self.next_request += 1;
                let abort_id = format!("ui-{}", self.next_request);
                let sent = slot
                    .process
                    .as_ref()
                    .is_some_and(|process| process.send(protocol::abort(&abort_id)).is_ok());
                if sent {
                    slot.aborting = true;
                }
                sent
            }
            None => return false,
        };
        if !abort_sent {
            self.finish_hidden_turn(id, false);
        }
        true
    }

    /// Completions not yet raised as a nudge. One consumer across every
    /// follow task — per-task snapshots would count a hidden turn's finish
    /// once in each loop.
    pub fn take_completion_delta(&mut self) -> bool {
        if self.turn_completions > self.noted_completions {
            self.noted_completions = self.turn_completions;
            true
        } else {
            false
        }
    }

    /// Quit runs every child through its own lifecycle — visible or hidden.
    pub fn shutdown_all_children(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.shutdown();
        }
        if let Some(child) = self.cc_child.take() {
            child.terminate();
        }
        for (_, mut slot) in self.hidden.drain() {
            if let Some(mut process) = slot.process.take() {
                process.shutdown();
            }
            if let Some(child) = slot.cc_child.take() {
                child.terminate();
            }
        }
    }

    /// Applies one message from the child. Returns true when the UI should
    /// repaint; streamed text is buffered and flushed on its own cadence.
    pub fn handle_rpc(&mut self, message: RpcMessage) -> bool {
        match message {
            RpcMessage::Record(value) => {
                let mut record = protocol::decode(value);
                if matches!(&record, Record::AssistantStarted) {
                    self.stream_started = Some(std::time::Instant::now());
                }
                if let Record::AssistantEnded {
                    cancelled,
                    error,
                    duration_ms,
                    timestamp_ms,
                    ..
                } = &mut record
                {
                    // The row's failed mark follows the turn's outcome:
                    // an errored message fails it, a clean one clears
                    // an earlier failure (pi-gui's runFailed/runCompleted
                    // pair). A cancelled turn is the reader's own stop.
                    if let Some(file) = self.session_file.clone() {
                        if error.is_some() {
                            self.mark_failed(&file);
                        } else if !*cancelled {
                            self.clear_failed(&file);
                        }
                    }
                    if duration_ms.is_none() {
                        *duration_ms = self
                            .stream_started
                            .take()
                            .map(|start| start.elapsed().as_millis() as u64);
                    }
                    if timestamp_ms.is_none() {
                        *timestamp_ms = Some(gpui_kit::format::now_ms());
                    }
                }
                if matches!(&record, Record::Settled { .. }) {
                    self.stream_started = None;
                }
                if let Record::AssistantDelta(delta) = record {
                    self.stream_buffer.push_str(&delta);
                    return false;
                }
                // Interactive extension requests never hang: editor and
                // unknown methods are answered at once here, and the three
                // renderable kinds enter the pending queue the view drains
                // into a prompt. Nothing reaches the transcript as a row.
                if let Record::ExtensionRequest { id, kind } = &record {
                    self.answer_extension_request(id, kind);
                    return true;
                }
                self.flush_stream();
                match &record {
                    Record::Unhandled(kind) => {
                        self.push_diagnostic(format!("unknown record: {kind}"));
                    }
                    Record::Response {
                        id,
                        command,
                        success,
                        error,
                        data,
                    } => {
                        let matches = match (id.as_deref(), self.in_flight.as_deref()) {
                            (Some(id), Some(current)) => id == current,
                            (Some(_), None) => false,
                            (None, _) => true,
                        };
                        if matches {
                            self.in_flight = None;
                        } else if id.is_some() && self.in_flight.is_some() {
                            // A response for a *different* command: either it
                            // was answered earlier or its request was
                            // abandoned (session switched, child exited).
                            // Applying it would flip busy or hydrate the
                            // transcript under the turn now running.
                            // But a dropped get_messages must still end
                            // loading: no later answer will, and the
                            // sidebar dot would pulse forever with a
                            // typed prompt stranded behind it.
                            if command == "get_messages" {
                                self.finish_loading();
                            }
                            return true;
                        }
                        // An export's get_messages goes to its waiter, not
                        // the transcript. The id pairing keeps a hydration
                        // response that happens to be in flight from being
                        // mistaken for it.
                        if command == "get_messages"
                            && self.export_capture.as_ref().is_some_and(|(expected, _)| {
                                Some(expected.as_str()) == id.as_deref()
                            })
                            && let Some((_, sender)) = self.export_capture.take()
                        {
                            let messages = data
                                .as_ref()
                                .and_then(|value| value["messages"].as_array())
                                .cloned()
                                .unwrap_or_default();
                            let _ = sender.send(messages);
                            self.pump_queue();
                            return true;
                        }
                        self.handle_response(command, *success, error.as_deref(), data.as_ref());
                        self.pump_queue();
                        return true;
                    }
                    _ => {}
                }
                if let Record::Settled { aborted } = &record {
                    self.busy = false;
                    self.aborting = false;
                    self.compacting = false;
                    // Backstop: a settled turn proves history is here,
                    // whatever path loading was meant to end on.
                    self.finish_loading();
                    // A finished turn is what the bell dot and the dock
                    // badge count; a cancelled one was the user's own
                    // action and needs no nudge.
                    if !*aborted {
                        self.turn_completions += 1;
                    }
                    self.sessions_dirty = true;
                    if self.process.is_some() && self.backend == Backend::Pi {
                        self.enqueue(protocol::get_session_stats);
                    }
                    if self.backend == Backend::CommandCode {
                        self.settle_command_code_session();
                    }
                }
                // A compaction rewrites the context, so the gauge has to
                // follow it.
                if matches!(&record, Record::CompactionEnded { aborted: false, .. })
                    && self.process.is_some()
                {
                    self.enqueue(protocol::get_session_stats);
                }
                match &record {
                    Record::QueueUpdate {
                        steering,
                        follow_up,
                    } => {
                        self.queue_steering = steering.clone();
                        self.queue_follow_up = follow_up.clone();
                    }
                    Record::CompactionStarted => self.compacting = true,
                    Record::CompactionEnded { .. } => self.compacting = false,
                    Record::SessionNameChanged { name } => {
                        self.session_name = Some(name.clone());
                        self.sessions_dirty = true;
                    }
                    Record::ExtensionStatus { key, text } => {
                        // A status pi's extension reports — the quota gauge
                        // above the composer; a null text clears the key.
                        // Pi chats only: in a Command Code chat the pi child
                        // runs for its catalog alone, and its extensions'
                        // gauges (OpenCode slices and the like) are not
                        // Command Code usage. A new chat pointed at a
                        // Command Code model is pending that backend until
                        // its first prompt binds it, so it counts too.
                        if self.backend != Backend::Pi || self.command_code_model_pending() {
                            return true;
                        }
                        match text {
                            Some(text) => {
                                self.extension_statuses.insert(key.clone(), text.clone());
                            }
                            None => {
                                self.extension_statuses.remove(key);
                            }
                        }
                    }
                    _ => {}
                }
                self.transcript.apply(record);
                true
            }
            RpcMessage::Malformed(line) => {
                self.push_diagnostic(format!("malformed record: {line}"));
                true
            }
            RpcMessage::Stderr(line) => {
                // Sandboxed chats forward the child's stderr live — this
                // is where nono's banner, capabilities and exit summary
                // land. Collected as diagnostics like every other stderr
                // detail: the transcript stays clean, and the one line a
                // reader needs (the exit reason) still surfaces on exit.
                self.push_diagnostic(line);
                true
            }
            RpcMessage::Exited { stderr_tail } => {
                self.flush_stream();
                self.transcript.apply(Record::Settled { aborted: false });
                // Reap off this thread: a child lingering past its stdout
                // must not stall the UI for the shutdown grace period.
                if let Some(process) = self.process.take() {
                    process.release();
                }
                if let Some(child) = self.cc_child.take() {
                    child.terminate();
                }
                self.cc_session_id = None;
                self.backend = Backend::Pi;
                self.in_flight = None;
                self.restoring_model = false;
                self.rewind = None;
                self.rewind_draft = None;
                self.rewind_notice = None;
                self.draft_reloaded = false;
                self.queue.clear();
                self.queue_steering.clear();
                self.queue_follow_up.clear();
                self.extension_statuses.clear();
                self.busy = false;
                self.aborting = false;
                self.loading_history = false;
                self.compacting = false;
                self.save_pending_prompt();
                self.status = Status::Stopped;
                self.sessions_dirty = true;
                let reason = stderr_tail
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
                    .map(str::trim);
                self.transcript.notice(
                    Tone::Error,
                    match reason {
                        Some(line) => format!("pi exited: {line}"),
                        None => "pi exited. Open the session again to restart it.".to_string(),
                    },
                );
                if !stderr_tail.trim().is_empty() {
                    self.push_diagnostic(format!("pi stderr: {stderr_tail}"));
                }
                true
            }
        }
    }

    /// Reports a local failure (no pi, the folder picker, a rejected action).
    pub fn report(&mut self, text: impl Into<String>) {
        self.transcript.notice(Tone::Error, text);
    }

    /// A quiet one-line acknowledgement.
    pub fn notice(&mut self, text: impl Into<String>) {
        self.transcript.notice(Tone::Info, text);
    }

    pub fn save_settings(&self) {
        storage::save(&self.settings);
    }

    fn handle_response(
        &mut self,
        command: &str,
        success: bool,
        error: Option<&str>,
        data: Option<&Value>,
    ) {
        if !success {
            if command == "set_model" && self.restoring_model {
                self.restoring_model = false;
                self.enqueue(protocol::get_state);
                return;
            }
            let detail = error.unwrap_or("no detail from pi");
            self.transcript
                .notice(Tone::Error, format!("{command} failed: {detail}"));
            match command {
                "prompt" => {
                    self.busy = false;
                    // The failure replaces the warmup line, not least.
                    self.transcript.clear_warmup();
                }
                "abort" => self.aborting = false,
                // Every get_messages outcome must release a queued prompt;
                // otherwise the composer stays blocked behind it.
                "get_messages" => {
                    self.finish_loading();
                    self.rewind_notice = None;
                }
                // A failed rewind changes nothing; the error notice above
                // says why, and the next attempt starts clean.
                "get_fork_messages" => {
                    self.rewind = None;
                }
                "fork" => {
                    self.rewind = None;
                    self.rewind_notice = None;
                }
                // The local rename was optimistic; ask pi for the truth.
                "set_session_name" => {
                    self.enqueue(protocol::get_state);
                }
                "set_model" => {
                    self.enqueue(protocol::get_state);
                }
                "set_thinking_level" => {
                    // pi rejected the level: show what pi will actually use.
                    self.current_thinking = None;
                    self.enqueue(protocol::get_state);
                }
                _ => {}
            }
            return;
        }
        let Some(data) = data else {
            if command == "get_messages" {
                self.finish_loading();
                self.rewind_notice = None;
            }
            if command == "get_fork_messages" {
                self.rewind = None;
            }
            if command == "fork" {
                self.rewind = None;
                self.rewind_notice = None;
            }
            return;
        };

        match command {
            "get_state" => self.apply_state(data),
            "get_messages" => {
                // A prompt typed while history loaded dispatches at
                // preview time (finish_loading releases it); this answer
                // may land after that, carrying a live turn the fresh
                // hydration must not discard. Keep the tail — optimistic
                // user row, warmup, streamed rows — across the swap, with
                // its turn clock, instead of losing the `took:` footer
                // and flashing the bubble out until pi's echo re-adds it.
                // (The tail rows are AppState-local; the fresh hydration
                // is rebuilt from pi's stored messages regardless.)
                // Capture AFTER the flush below: a prompt held behind
                // the load dispatches inside `finish_loading`, and its
                // rows are exactly what the tail must preserve.
                self.finish_loading();
                let live_tail = self.transcript.live_tail();
                let turn_started = self.transcript.turn_started();
                if let Some(messages) = data["messages"].as_array() {
                    // Option A: when the file preview already painted
                    // this exact history, keep its transcript — the
                    // answer is the same rows, and re-hydrating them
                    // (and, pre-B, re-parsing them) was the second
                    // freeze on opening a long session. A capped
                    // preview never matches (see `preview_matches`).
                    if !self.preview_matches(messages) {
                        let labels = self
                            .session_file
                            .as_ref()
                            .map(|file| self.settings.attachment_labels_for(file))
                            .unwrap_or_default();
                        if live_tail.is_empty() {
                            self.transcript =
                                Transcript::hydrate_with_image_labels(messages, &labels);
                        } else {
                            let mut fresh =
                                Transcript::hydrate_with_image_labels(messages, &labels);
                            fresh.carry_live_tail(&self.transcript);
                            self.transcript = fresh;
                        }
                    } else if !live_tail.is_empty() {
                        // The preview matched, so this transcript (with
                        // its live tail) stays — but the turn clock was
                        // stamped on the preview-hydrated rows, not lost:
                        // nothing to restore, the tail is already here.
                        let _ = turn_started;
                    }
                }
                // A fork's dropped-attachments notice waits for the
                // hydration, which would otherwise wipe the row it rode.
                if let Some(notice) = self.rewind_notice.take() {
                    self.transcript.notice(Tone::Info, notice);
                }
            }
            "get_available_models" => {
                let models: Vec<ModelInfo> = data["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(ModelInfo::from_value)
                    .collect();
                if models != self.models_cache {
                    self.models_cache = models;
                    self.models_cache_dirty = true;
                }
                // The cache keeps pi's full list; the picker shows only the
                // Command Code models the configured plan covers.
                self.refresh_visible_models();
            }
            "command_code_session" => {
                if let Some(id) = data["sessionId"].as_str().filter(|id| !id.is_empty()) {
                    self.adopt_command_code_session(id);
                }
            }
            "get_session_stats" => {
                let usage = &data["contextUsage"];
                self.context_tokens = usage["tokens"].as_u64();
                self.context_window = usage["contextWindow"].as_u64();
                // Remembered per session file, so reopening it seeds the gauge
                // while pi boots and works back through the request queue. The
                // settings file is written only when the reading changes, so an
                // unchanged turn costs no write.
                if let (Some(file), Some(tokens), Some(window)) = (
                    self.session_file.clone(),
                    self.context_tokens,
                    self.context_window,
                ) && self.settings.usage_for(&file) != Some((tokens, window))
                {
                    self.settings.note_usage(&file, tokens, window);
                    self.save_settings();
                }
            }
            "get_available_thinking_levels" => {
                if !self.command_code_model_pending() {
                    self.thinking_levels = data["levels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|level| level.as_str().map(str::to_string))
                        .collect();
                    // Remembered per model: the picker needs it before the
                    // next chat starts, and models.json has no level list.
                    if !self.thinking_levels.is_empty()
                        && let Some(model) = self.current_model.as_ref()
                    {
                        storage::remember_thinking_levels(
                            &model.provider,
                            &model.id,
                            &self.thinking_levels,
                        );
                    }
                }
            }
            "get_commands" => {
                // pi's own list replaces ours; a failure keeps the last good
                // answer so a flaky spawn does not blank the menu.
                self.commands = data["commands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(CommandInfo::from_value)
                    .collect();
            }
            "set_model" => {
                self.restoring_model = false;
                if let Some(model) = ModelInfo::from_value(data)
                    && !self.command_code_model_pending()
                {
                    self.current_model = Some(model);
                }
                // The new model decides which thinking levels exist, and the
                // context gauge follows its window.
                self.enqueue(protocol::get_available_thinking_levels);
                self.enqueue(protocol::get_state);
                self.enqueue(protocol::get_session_stats);
            }
            "set_thinking_level" => {
                self.enqueue(protocol::get_state);
            }
            "prompt" => {
                let handled = data["disposition"].as_str() == Some("handled");
                if handled {
                    // A slash command ran pi-side: no agent turn follows, so
                    // no agent event will ever clear the turn — the response
                    // itself does, and the warmup line goes with it.
                    self.busy = false;
                    self.transcript.clear_warmup();
                    self.sessions_dirty = true;
                }
                // A new chat may not have reported its file until the first
                // prompt was accepted; that file keys the draft and spinner.
                if handled || self.session_file.is_none() {
                    self.enqueue(protocol::get_state);
                }
            }
            "get_fork_messages" => self.apply_fork_messages(data),
            "fork" => self.apply_fork(data),
            _ => {}
        }
    }

    /// A Command Code model is selected and the chat is still new, so the
    /// first prompt moves it to `cmd`. Neither pi's session file nor an
    /// earlier notice count as history.
    fn should_bind_command_code(&self) -> bool {
        self.backend == Backend::Pi
            && self.settings.command_code_adapter
            && self
                .current_model
                .as_ref()
                .is_some_and(command_code::is_command_code)
            && !self.transcript.has_conversation()
    }

    /// A Command Code model is selected in a chat that already has pi turns.
    fn command_code_conflict(&self) -> bool {
        self.backend == Backend::Pi
            && self.settings.command_code_adapter
            && self
                .current_model
                .as_ref()
                .is_some_and(command_code::is_command_code)
            && self.transcript.has_conversation()
    }

    /// A Command Code model the user picked before the chat bound to `cmd`.
    /// pi's own state must not overwrite it: the next prompt moves the chat to
    /// Command Code, so pi's model and reasoning levels are irrelevant.
    fn command_code_model_pending(&self) -> bool {
        self.settings.command_code_adapter
            && self
                .current_model
                .as_ref()
                .is_some_and(command_code::is_command_code)
    }

    fn apply_state(&mut self, data: &Value) {
        if self.backend == Backend::CommandCode {
            return;
        }
        let pending = self.command_code_model_pending();
        if let Some(model) = ModelInfo::from_value(&data["model"])
            && !pending
        {
            self.remember_model(&model);
            self.current_model = Some(model);
        }
        if let Some(level) = data["thinkingLevel"].as_str()
            && !pending
            && self.current_thinking.is_none()
        {
            // Only when nothing was chosen or restored: pi's report is its
            // own default, and it must not clobber a level the user picked
            // (or one restored per session) back to medium.
            self.current_thinking = Some(level.to_string());
        }
        if let Some(name) = data.get("sessionName").and_then(Value::as_str) {
            self.session_name = Some(name.to_string());
        }
        if data["isStreaming"].as_bool() == Some(true) {
            self.busy = true;
        }
        let Some(file) = data["sessionFile"].as_str() else {
            return;
        };
        let file = PathBuf::from(file);
        let first_file = self.session_file.is_none();
        if self.session_file.as_ref() != Some(&file) {
            // A fork keeps the same child and chat but moves to a new session
            // file: the chat's tab follows it rather than staying keyed to
            // the file the chat left behind (which would lose its active
            // highlight and title).
            if let Some(previous) = self.session_file.as_ref() {
                for tab in &mut self.open_tabs {
                    if tab.file.as_ref() == Some(previous) {
                        tab.file = Some(file.clone());
                    }
                }
            }
            self.session_file = Some(file.clone());
            self.selected_session = Some(file.clone());
            self.sessions_dirty = true;
        }
        if first_file {
            // A new chat just became a real session file: move the in-memory
            // draft under that key.
            self.settings.set_draft(&file, &self.draft_text);
        }
        // A fork's returned prompt text becomes the new file's draft
        // (replacing whatever it had), and the view reloads the composer
        // from `draft_text` and focuses it on the next follow batch.
        if let Some(text) = self.rewind_draft.take() {
            self.draft_text = text.clone();
            self.settings.set_draft(&file, &text);
            self.draft_reloaded = true;
        }
        // The visible chat's tab learns the file the moment pi has written
        // it — state also reports the planned path before the first prompt,
        // which backfill correctly refuses. Never resurrects a tab the
        // user closed: with no tab for this child there is nothing to fill.
        self.backfill_active_tab();
    }

    /// Whether the sidebar is still missing the live chat's own row: a turn
    /// is running, the session file is known, and no group carries it yet.
    /// The view re-arms `sessions_dirty` on this, so a new chat's row lands
    /// as soon as pi creates the file — not only at the next settle.
    /// Never armed for a hidden project: that row is hidden by design.
    pub fn live_session_row_missing(&self) -> bool {
        if !self.busy || self.current_project_hidden() {
            return false;
        }
        match self.session_file.as_ref() {
            Some(file) => {
                // A hidden session's row is absent by design: arming the
                // scan for it would spin for the whole turn — palette-
                // jumping to a hidden chat while busy is the way to hit
                // this.
                if self.settings.is_session_hidden(file) {
                    return false;
                }
                !self
                    .groups
                    .iter()
                    .any(|group| group.sessions.iter().any(|session| &session.file == file))
            }
            // A Command Code chat learns its file only from the turn's
            // result line — but the file itself exists from prompt accept.
            // Keep the scan armed so the row lands the moment it does.
            None => true,
        }
    }

    /// Adopts the session file a running Command Code turn has already
    /// written. cmd reveals the session id only in its result line, which
    /// arrives at the end of the turn — too late for the row's highlight,
    /// spinner, drafts and next turn's `--session`. The scan finds the file
    /// instead: written during this turn (time-gated, so a concurrent
    /// `cmd` elsewhere is never mistaken for ours) and the newest CC row.
    pub fn adopt_live_command_code_file(&mut self) {
        if !self.busy || self.backend != Backend::CommandCode || self.session_file.is_some() {
            return;
        }
        let Some(started) = self.cc_turn_started else {
            return;
        };
        let candidate = self
            .groups
            .iter()
            .flat_map(|group| group.sessions.iter())
            .filter(|session| session.backend == Backend::CommandCode && session.updated >= started)
            .max_by_key(|session| session.updated)
            .map(|session| session.file.clone());
        let Some(path) = candidate else {
            return;
        };
        // The file is named <id>.jsonl — the same id session_path() builds
        // from, so the next turn resumes it.
        if let Some(id) = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
        {
            self.cc_session_id = Some(id);
        }
        self.attach_command_code_file(path);
    }

    /// Re-arms `sessions_dirty` while that row is missing, so the scan
    /// retries on the turn's next event — a new chat's row lands as soon as
    /// pi creates the file, not only at the next settle. Bounded by `busy`.
    pub fn keep_live_session_row_armed(&mut self) {
        if self.live_session_row_missing() {
            self.sessions_dirty = true;
        }
    }

    /// Sorts one interactive extension request: the kinds the window can
    /// render (`select`/`confirm`/`input`) wait in
    /// `pending_extension_requests` for the view to present them, and
    /// everything else — the editor (v1), unknown methods, and any request
    /// whose chat has no live child to show it on — is answered with its
    /// safe default on the spot. Either way pi gets exactly one response
    /// per id; an unanswered id would park the turn forever.
    fn answer_extension_request(&mut self, id: &str, kind: &ExtensionRequestKind) {
        let renderable = matches!(
            kind,
            ExtensionRequestKind::Select { .. }
                | ExtensionRequestKind::Confirm { .. }
                | ExtensionRequestKind::Input { .. }
        );
        if renderable && self.process.is_some() {
            self.pending_extension_requests
                .push_back((id.to_string(), kind.clone()));
            return;
        }
        self.send_extension_answer(id, kind.decline());
        if let Some(notice) = kind.decline_notice() {
            self.transcript.notice(Tone::Info, notice);
        }
    }

    /// Sends one `extension_ui_response` for a request id, bypassing the
    /// command queue: the response is not a command pi answers, so it must
    /// not wait behind `in_flight`. Returns whether pi accepted it — a
    /// failed send means the child is gone and the request died with it.
    pub fn send_extension_answer(&mut self, id: &str, answer: ExtensionAnswer) -> bool {
        match self.process.as_ref() {
            Some(process) => process
                .send(protocol::extension_ui_response(id, answer))
                .is_ok(),
            None => false,
        }
    }

    /// Queues a command; only one request is outstanding at a time.
    /// Queues one command, returning the id its response will carry.
    fn enqueue(&mut self, build: impl FnOnce(&str) -> Value) -> String {
        self.next_request += 1;
        let id = format!("ui-{}", self.next_request);
        self.queue.push_back(build(&id));
        self.pump_queue();
        id
    }

    /// Enqueues get_messages for an export: the response is forwarded to the
    /// returned receiver instead of touching the transcript, and the id it
    /// is paired with keeps a hydration response in flight from being
    /// mistaken for it.
    pub fn begin_export_capture(&mut self) -> std::sync::mpsc::Receiver<Vec<Value>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let id = self.enqueue(protocol::get_messages);
        self.export_capture = Some((id, sender));
        receiver
    }

    /// Gives up on a capture whose response never arrived — the caller fell
    /// back to reading the file, and the next get_messages must hydrate
    /// normally again.
    pub fn cancel_export_capture(&mut self) {
        self.export_capture = None;
    }

    fn pump_queue(&mut self) {
        if self.in_flight.is_some() {
            return;
        }
        let Some(command) = self.queue.pop_front() else {
            return;
        };
        let id = command["id"].as_str().unwrap_or_default().to_string();
        let sent = match self.process.as_ref() {
            Some(process) => process.send(command),
            None => {
                self.queue.clear();
                return;
            }
        };
        match sent {
            Ok(()) => self.in_flight = Some(id),
            Err(error) => {
                // stdin is gone; the exit follows shortly. Report once and
                // drop the rest of the queue instead of failing every
                // queued command into the transcript, one notice each.
                self.queue.clear();
                self.transcript
                    .notice(Tone::Error, format!("Could not send to pi: {error}"));
            }
        }
    }

    /// Keeps a prompt that never reached pi as the session's draft, so
    /// switching away or losing the child does not discard it.
    fn save_pending_prompt(&mut self) {
        if let Some((text, _)) = self.pending_prompt.take()
            && let Some(file) = self.session_file.clone()
        {
            self.settings.set_draft(&file, &text);
        }
    }

    /// Ends history loading for the open chat and releases any prompt
    /// held behind it. The one exit every load path converges on —
    /// preview-complete, get_messages (any outcome, including a
    /// stale-dropped one), and settle backstops all call this, so
    /// `loading_history` can never wedge true (which pulsed the
    /// sidebar dot forever and stranded a typed prompt).
    pub fn finish_loading(&mut self) {
        self.loading_history = false;
        self.flush_pending_prompt();
    }

    /// Releases a prompt held while the history loaded: sends it, and when it
    /// cannot reach pi, keeps it as the draft instead of dropping it. Every
    /// `get_messages` outcome calls this, so a failed or empty hydration can
    /// never leave `pending_prompt` set and the composer blocked behind it.
    fn flush_pending_prompt(&mut self) {
        let Some((text, _)) = self.pending_prompt.take() else {
            return;
        };
        if let Err(error) = self.dispatch_prompt(&text, &[]) {
            if let Some(file) = self.session_file.clone() {
                self.settings.set_draft(&file, &text);
            }
            self.transcript.notice(Tone::Error, error);
        }
    }

    fn stop_session(&mut self) {
        self.session_generation = self.session_generation.wrapping_add(1);
        if let Some(child) = self.cc_child.take() {
            child.terminate();
        }
        self.cc_session_id = None;
        self.backend = Backend::Pi;
        if let Some(mut process) = self.process.take() {
            process.terminate();
        }
        self.stream_buffer.clear();
        self.in_flight = None;
        self.queue.clear();
        self.queue_steering.clear();
        self.queue_follow_up.clear();
        // The child these requests were parked on is gone with the session;
        // leaving them queued would present another chat's question.
        self.pending_extension_requests.clear();
        self.busy = false;
        self.aborting = false;
        self.compacting = false;
        // A rewind in flight dies with the child; the next attempt starts
        // clean instead of leaving a stale hint behind.
        self.rewind = None;
        self.rewind_draft = None;
        self.rewind_notice = None;
        self.draft_reloaded = false;
    }

    /// Command Code reported (or we found) the chat's transcript after a turn:
    /// adopt its file so the sidebar, drafts and title follow the real chat.
    fn adopt_command_code_session(&mut self, id: &str) {
        self.cc_session_id = Some(id.to_string());
        self.sessions_dirty = true;
        if let Some(path) = command_code::session_path(id) {
            self.attach_command_code_file(path);
        }
    }

    fn attach_command_code_file(&mut self, path: PathBuf) {
        if self.session_file.as_ref() == Some(&path) {
            return;
        }
        let fresh = self.session_file.is_none();
        self.session_file = Some(path.clone());
        self.selected_session = Some(path.clone());
        if fresh && !self.draft_text.trim().is_empty() {
            self.settings.set_draft(&path, &self.draft_text);
        }
        if let Some(title) = command_code::session_title(&path) {
            self.session_name = Some(title);
        }
    }

    fn settle_command_code_session(&mut self) {
        if self.session_file.is_none()
            && let Some(id) = self.cc_session_id.clone()
            && let Some(path) = command_code::session_path(&id)
        {
            self.attach_command_code_file(path);
        } else if let Some(path) = self.session_file.clone()
            && let Some(title) = command_code::session_title(&path)
        {
            self.session_name = Some(title);
        }
    }

    /// A session's own model from its transcript, resolved against the
    /// catalog so the chip can show the name rather than the id.
    /// Draws the last remembered context reading for the session now showing,
    /// so the gauge is not blank while pi boots and answers the queue behind
    /// the history. Command Code has no such reading, so it draws nothing.
    fn seed_remembered_usage(&mut self) {
        if self.backend != Backend::Pi {
            return;
        }
        let Some(file) = self.session_file.clone() else {
            return;
        };
        if let Some((tokens, context_window)) = self.settings.usage_for(&file) {
            self.context_tokens = Some(tokens);
            self.context_window = Some(context_window);
        }
    }

    fn session_model(&self, file: &Path) -> Option<ModelInfo> {
        let model = self
            .groups
            .iter()
            .flat_map(|group| group.sessions.iter())
            .find(|session| session.file == file)?
            .model
            .as_ref()?;
        let found = match model.provider.as_deref() {
            Some(provider) => self
                .models
                .iter()
                .find(|candidate| candidate.provider == provider && candidate.id == model.id),
            None => self
                .models
                .iter()
                .find(|candidate| candidate.id == model.id),
        };
        Some(found.cloned().unwrap_or_else(|| ModelInfo {
            provider: model.provider.clone().unwrap_or_default(),
            id: model.id.clone(),
            name: model.id.clone(),
        }))
    }

    fn remember_model(&mut self, model: &ModelInfo) {
        let choice = choice_of(model);
        if self.settings.last_model.as_ref() != Some(&choice) {
            self.settings.last_model = Some(choice);
        }
    }

    /// A new chat opens with the model the reader has been using instead of
    /// pi's configured default. Command Code models stay a local selection
    /// until the first prompt binds the chat to `cmd`.
    fn restore_last_model(&mut self) {
        let Some(choice) = self.settings.last_model.clone() else {
            return;
        };
        let model = ModelInfo {
            provider: choice.provider,
            id: choice.id,
            name: choice.name,
        };
        // A Command Code model is served by `cmd` only while the adapter is
        // on; with it off, pi serves the model itself and restores it like
        // any other.
        if command_code::is_command_code(&model) && self.settings.command_code_adapter {
            self.current_model = Some(model.clone());
            self.thinking_levels = cc_thinking_levels(&model);
            self.current_thinking = None;
            return;
        }
        self.current_model = Some(model.clone());
        self.restoring_model = true;
        self.enqueue(move |id| protocol::set_model(id, &model.provider, &model.id));
    }

    fn push_diagnostic(&mut self, text: impl Into<String>) {
        let flat = text.into().split_whitespace().collect::<Vec<_>>().join(" ");
        let mut entry = flat;
        if let Some((index, _)) = entry.char_indices().nth(240) {
            entry.truncate(index);
            entry.push('…');
        }
        self.diagnostics.push_back(entry);
        while self.diagnostics.len() > DIAGNOSTICS_LIMIT {
            self.diagnostics.pop_front();
        }
    }
}

/// The reasoning levels Command Code lists for a model; its full set when the
/// catalog says nothing, so the picker is never empty.
fn choice_of(model: &ModelInfo) -> storage::ModelChoice {
    storage::ModelChoice {
        provider: model.provider.clone(),
        id: model.id.clone(),
        name: model.name.clone(),
    }
}

fn info_of(choice: storage::ModelChoice) -> ModelInfo {
    ModelInfo {
        provider: choice.provider,
        id: choice.id,
        name: choice.name,
    }
}

fn cc_thinking_levels(model: &ModelInfo) -> Vec<String> {
    let levels = command_code::efforts_for(&model.id).unwrap_or_default();
    if levels.is_empty() {
        command_code::EFFORTS
            .iter()
            .map(|level| level.to_string())
            .collect()
    } else {
        levels
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// One extension status cleaned for painting: ANSI colour codes dropped, and
/// line breaks, tabs and runs of spaces collapsed — the way pi's footer
/// sanitises a status before joining it into its line.
fn clean_status_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut plain = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        if ch == '\u{1b}' {
            // A CSI sequence runs to a final byte in `@`..=`~`; any other
            // escape skips the byte after ESC.
            if chars.get(i) == Some(&'[') {
                i += 1;
                while i < chars.len() && !('\u{40}'..='\u{7e}').contains(&chars[i]) {
                    i += 1;
                }
                // The final byte ends the sequence — skip it too.
                i += 1;
            } else {
                i += 1;
            }
        } else if matches!(ch, '\r' | '\n' | '\t') {
            plain.push(' ');
        } else {
            plain.push(ch);
        }
    }
    let mut out = String::with_capacity(plain.len());
    let mut pending_space = false;
    for ch in plain.chars() {
        if ch == ' ' {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    out
}

/// A message list's identity for the preview skip (option A): how many
/// messages it holds, and the last one's timestamp when it carries one.
fn message_tail(messages: &[Value]) -> (usize, Option<i64>) {
    let stamp = messages.last().and_then(|message| {
        message["timestamp"]
            .as_i64()
            .or_else(|| message["timestamp"].as_u64().map(|ms| ms as i64))
    });
    (messages.len(), stamp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stopping_a_child_invalidates_messages_from_it() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);

        let before = state.generation_of(state.child_id);
        state
            .enter_project(Path::new("/tmp/pie-crust-generation"), false)
            .expect("enter project");
        assert_ne!(
            state.generation_of(state.child_id),
            before,
            "the killed child's exit can no longer touch the new state"
        );
    }

    /// Every field that moves, moved and brought back: a suspend that loses
    /// one field leaks the old chat into the new one.
    #[test]
    fn suspend_and_resume_move_the_whole_chat() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.transcript.push_user("hidden prompt");
        state.in_flight = Some("ui-7".to_string());
        state.queue.push_back(json!({"id": "queued"}));
        state.stream_buffer = "partial answer".to_string();
        state.stream_started = Some(std::time::Instant::now());
        state.aborting = true;
        state.loading_history = true;
        state.pending_prompt = Some(("held while loading".to_string(), Vec::new()));
        state.queue_steering = vec!["steer me".to_string()];
        state.queue_follow_up = vec!["later".to_string()];
        state.session_file = Some(PathBuf::from("/tmp/round-trip.jsonl"));
        state.session_name = Some("Round trip".to_string());
        state.backend = Backend::CommandCode;
        state.cc_session_id = Some("cc-42".to_string());
        state.cc_turn_started = Some(std::time::SystemTime::now());
        let generation = state.session_generation;
        let child = state.child_id;

        state.prepare_to_switch();

        let id = *state.hidden.keys().next().expect("the turn is hidden");
        assert!(!state.busy, "the visible chat is idle again");
        assert!(
            state.transcript.rows().is_empty(),
            "the visible transcript starts fresh"
        );
        assert!(state.session_file.is_none());
        assert_ne!(
            state.child_id, child,
            "the old child's records must not route into the new visible chat"
        );
        // The held prompt became that session's draft — kept, not lost.
        assert_eq!(
            state
                .settings
                .draft_for(Path::new("/tmp/round-trip.jsonl"))
                .map(|draft| draft.to_string()),
            Some("held while loading".to_string())
        );

        assert!(state.resume_hidden(id), "the slot comes back");
        assert!(state.hidden.is_empty());
        assert!(state.busy);
        assert_eq!(state.child_id, child, "the reader's id matches again");
        assert_eq!(state.session_generation, generation);
        assert_eq!(state.transcript.last_user_text(), Some("hidden prompt"));
        assert_eq!(state.in_flight.as_deref(), Some("ui-7"));
        assert_eq!(state.stream_buffer, "partial answer");
        assert!(state.stream_started.is_some());
        assert!(state.aborting);
        assert!(state.loading_history);
        assert_eq!(state.queue_steering, vec!["steer me".to_string()]);
        assert_eq!(state.queue_follow_up, vec!["later".to_string()]);
        assert_eq!(
            state.session_file,
            Some(PathBuf::from("/tmp/round-trip.jsonl"))
        );
        assert_eq!(state.session_name.as_deref(), Some("Round trip"));
        assert_eq!(state.backend, Backend::CommandCode);
        assert_eq!(state.cc_session_id.as_deref(), Some("cc-42"));
        assert!(state.cc_turn_started.is_some());
        assert_eq!(
            state.draft_text, "held while loading",
            "the draft returns with the chat"
        );
        // The queued item survived, and resume re-issues state, stats and —
        // because this chat was still loading — hydration behind it (pump
        // waits: the restored in_flight still owns the wire).
        assert_eq!(
            state.queue.len(),
            4,
            "one queued item plus get_state, get_session_stats and get_messages"
        );
        assert!(!state.resume_hidden(id), "a slot is resumed once");
    }

    /// The seam itself: records follow the child, not the slot it is shown in.
    #[test]
    fn records_route_by_child_not_by_slot() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.transcript.push_user("visible prompt");
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the turn is hidden");

        let notify = |message: &'static str| {
            RpcMessage::Record(json!({
                "type": "extension_ui_request",
                "method": "notify",
                "notifyType": "info",
                "message": message,
            }))
        };

        // The hidden child's stream lands in its slot and never repaints
        // the visible chat.
        let painted = state.route(id, notify("from the hidden turn"));
        assert!(!painted);
        assert!(state.transcript.rows().is_empty());
        let slot = state.hidden.get(&id).expect("the slot");
        assert!(
            slot.transcript.rows().iter().any(
                |row| matches!(row, crate::transcript::Row::Notice { text, .. } if text == "from the hidden turn")
            ),
            "the hidden turn keeps its own transcript"
        );

        // Back on screen, the same child's records run the normal path.
        assert!(state.resume_hidden(id));
        state.route(state.child_id, notify("now visible"));
        assert!(
            state.transcript.rows().iter().any(
                |row| matches!(row, crate::transcript::Row::Notice { text, .. } if text == "now visible")
            ),
            "the visible chat renders its own child's records"
        );
    }

    /// The reap policy: a hidden turn that settles loses its slot and its
    /// child — no idle children linger behind the sidebar.
    #[test]
    fn a_hidden_turn_that_settles_is_reaped_and_counted() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, mut receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        state.busy = true;

        state.prepare_to_switch();
        assert_eq!(state.hidden.len(), 1, "the running turn is suspended");
        let id = *state.hidden.keys().next().expect("the slot");

        state.route(
            id,
            RpcMessage::Record(json!({"type": "agent_settled", "aborted": false})),
        );
        assert!(state.hidden.is_empty(), "the slot is dropped");
        assert_eq!(
            state.turn_completions, 1,
            "a hidden reply counts toward the bell and the badge"
        );

        // The child is gone: its stream ends instead of lingering.
        await_disconnected(&mut receiver, "the reaped child never exited");
    }

    /// A slash command answered `handled` ends the hidden turn too — no
    /// agent event will ever come to end it for us.
    #[test]
    fn a_handled_prompt_ends_a_hidden_turn_without_an_agent() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.transcript.push_user("/hypa");
        state.transcript.push_warmup("starting...");
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the slot");

        state.route(
            id,
            RpcMessage::Record(json!({
                "type": "response",
                "id": "ui-1",
                "command": "prompt",
                "success": true,
                "data": {"disposition": "handled"}
            })),
        );
        assert!(state.hidden.is_empty(), "the command's turn ends");
        assert_eq!(
            state.turn_completions, 0,
            "a command is not a completed turn — nothing to nudge about"
        );

        // A failed prompt ends it the same way, also without a nudge.
        state.busy = true;
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the slot");
        state.route(
            id,
            RpcMessage::Record(json!({
                "type": "response",
                "id": "ui-2",
                "command": "prompt",
                "success": false,
                "error": "boom"
            })),
        );
        assert!(state.hidden.is_empty());
        assert_eq!(state.turn_completions, 0);
    }

    /// Quit runs every child through its lifecycle — the AC that pgrep is
    /// empty afterwards rests on this.
    #[test]
    fn quit_reaps_visible_and_hidden_children() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let spawn = || {
            let mut command = std::process::Command::new("/bin/sh");
            command.arg(fixture);
            crate::rpc::PiProcess::spawn(command).expect("start fake pi")
        };

        let (hidden_process, mut hidden_receiver) = spawn();
        state.process = Some(hidden_process);
        state.busy = true;
        state.prepare_to_switch();
        assert_eq!(state.hidden.len(), 1);

        let (visible_process, mut visible_receiver) = spawn();
        state.process = Some(visible_process);

        state.shutdown_all_children();
        assert!(state.process.is_none());
        assert!(state.hidden.is_empty());

        await_disconnected(&mut visible_receiver, "the visible child never exited");
        await_disconnected(&mut hidden_receiver, "the hidden child never exited");
    }

    /// One consumer for the completion nudge: per-task snapshots would count
    /// a hidden turn's finish once in every follow loop.
    #[test]
    fn the_completion_delta_is_raised_once() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        assert!(!state.take_completion_delta());
        state.turn_completions += 1;
        assert!(state.take_completion_delta());
        assert!(!state.take_completion_delta(), "already raised");
        state.turn_completions += 1;
        assert!(state.take_completion_delta());
    }

    /// A slot as the chooser sees one: a running turn with whatever
    /// identity it has managed to learn.
    fn hidden_slot(name: Option<&str>, file: Option<&str>, aborting: bool) -> HiddenTurn {
        HiddenTurn {
            process: None,
            cc_child: None,
            transcript: Transcript::default(),
            busy: true,
            generation: 0,
            in_flight: None,
            queue: VecDeque::new(),
            stream_buffer: String::new(),
            stream_started: None,
            aborting,
            loading_history: false,
            compacting: false,
            pending_prompt: None,
            queue_steering: Vec::new(),
            queue_follow_up: Vec::new(),
            session_file: file.map(PathBuf::from),
            session_name: name.map(str::to_string),
            backend: Backend::Pi,
            cc_session_id: None,
            cc_turn_started: None,
            extension_requests: VecDeque::new(),
        }
    }

    #[test]
    fn the_running_turn_cap_counts_only_live_turns() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        assert!(!state.at_running_turn_cap(), "an idle app is under the cap");

        // Three suspended turns fill it.
        for _ in 0..3 {
            state.busy = true;
            state.prepare_to_switch();
        }
        assert_eq!(state.running_turns(), 3);
        assert!(state.at_running_turn_cap());

        // An aborting turn is on its way out and stops counting — that is
        // what lets the chooser's answer proceed with the original send.
        let id = *state.hidden.keys().next().expect("a slot");
        state.hidden.get_mut(&id).expect("slot").aborting = true;
        assert!(!state.at_running_turn_cap());

        // The visible turn counts too.
        state.busy = true;
        assert!(state.at_running_turn_cap());
    }

    /// A hidden turn that fails marks its session's row red; opening
    /// the session clears it. Driven by a real fake-pi turn (the reader
    /// loop is not involved — records are routed by hand, as the reap
    /// test above does).
    #[test]
    fn a_hidden_turn_that_errors_marks_its_row_failed() {
        let file = PathBuf::from("/tmp/pie-crust-hidden-fail.jsonl");
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/fake-pi-fail.sh"
        );
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        state.session_file = Some(file.clone());
        state.busy = true;
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the slot");

        state.route(
            id,
            RpcMessage::Record(json!({
                "type": "message_end",
                "message": { "role": "assistant", "content": [], "stopReason": "error", "errorMessage": "529 overloaded" }
            })),
        );
        state.route(
            id,
            RpcMessage::Record(json!({"type": "agent_settled", "aborted": false})),
        );
        assert!(
            state.hidden.is_empty(),
            "the failed turn settled and reaped"
        );
        assert!(
            state.is_failed(&file),
            "the red dot mark lands on the session"
        );

        // Opening the session clears it (the select_session funnel).
        assert!(state.clear_failed(&file));
        assert!(!state.is_failed(&file));
    }

    /// A hidden turn that finishes cleanly leaves its session unseen:
    /// the watermark sits behind the file's activity until the session
    /// is read, and reading it (mark_viewed) clears the dot.
    #[test]
    fn a_hidden_turn_that_finishes_leaves_its_session_unseen() {
        use crate::sessions::{SessionMeta, has_unseen_update};
        let file = PathBuf::from("/tmp/pie-crust-hidden-done.jsonl");
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        state.session_file = Some(file.clone());
        state.busy = true;
        // The session was opened once, long ago: its watermark is old.
        assert!(state.settings.mark_viewed_at(&file, 1_000));
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the slot");

        state.route(
            id,
            RpcMessage::Record(json!({
                "type": "message_end",
                "message": { "role": "assistant", "content": [{"type": "text", "text": "done"}], "stopReason": "stop" }
            })),
        );
        state.route(
            id,
            RpcMessage::Record(json!({"type": "agent_settled", "aborted": false})),
        );
        assert!(state.hidden.is_empty());
        assert!(!state.is_failed(&file), "a clean turn never marks failed");
        // The file's activity (now) is newer than the old watermark: the
        // unseen derivation dots the row.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_millis() as u64;
        assert!(has_unseen_update(
            false,
            now_ms,
            state.last_viewed_ms(&file)
        ));

        // Reading the session raises the watermark past its activity;
        // the dot clears (the row's derivation, against the same file
        // mtime the scan will report).
        state.groups = vec![crate::sessions::ProjectGroup {
            path: PathBuf::from("/tmp"),
            name: "tmp".to_string(),
            sessions: vec![SessionMeta {
                file: file.clone(),
                id: "hidden-done".to_string(),
                cwd: PathBuf::from("/tmp"),
                name: None,
                first_message: None,
                updated: std::time::SystemTime::now(),
                backend: Backend::Pi,
                model: None,
            }],
        }];
        state.mark_viewed(&file);
        let viewed = state.last_viewed_ms(&file).expect("watermark");
        assert!(!has_unseen_update(false, now_ms, Some(viewed)));
    }

    #[test]
    fn the_cap_chooser_stops_the_chosen_turn() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        state.busy = true;
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the slot");

        // pi is asked to abort first: it writes what it has, and the
        // aborted settle reaps the slot through the normal path — no nudge,
        // like a visible ⌘.
        assert!(state.stop_hidden_turn(id));
        let slot = state.hidden.get(&id).expect("abort is in flight");
        assert!(
            slot.aborting,
            "abort, not kill — the partial answer is kept"
        );
        assert!(
            !state.at_running_turn_cap(),
            "an aborting turn frees the cap"
        );

        state.route(
            id,
            RpcMessage::Record(json!({"type": "agent_settled", "aborted": true})),
        );
        assert!(state.hidden.is_empty(), "the settle reaps it");
        assert_eq!(
            state.turn_completions, 0,
            "a stopped turn is not a completion"
        );

        // A child that cannot answer is stopped hard — no response will
        // ever come to reap it otherwise.
        state.busy = true;
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the slot");
        assert!(state.stop_hidden_turn(id));
        assert!(
            state.hidden.is_empty(),
            "unanswerable children are not kept"
        );
        assert!(!state.stop_hidden_turn(id), "a missing slot stops nothing");
    }

    #[test]
    fn hidden_turns_are_labelled_for_the_chooser() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.hidden.insert(
            ChildId(1),
            hidden_slot(Some("Named chat"), Some("/tmp/named.jsonl"), false),
        );
        state.hidden.insert(
            ChildId(2),
            hidden_slot(None, Some("/tmp/zz-stem.jsonl"), false),
        );
        state
            .hidden
            .insert(ChildId(3), hidden_slot(None, None, false));
        // A dying turn is not offered, whatever it is called.
        state
            .hidden
            .insert(ChildId(4), hidden_slot(Some("Aborting"), None, true));

        let turns = state.hidden_turns();
        assert_eq!(
            turns
                .iter()
                .map(|(_, label, _)| label.as_str())
                .collect::<Vec<_>>(),
            vec!["Named chat", "New chat", "zz-stem"],
            "sorted by label, aborting excluded"
        );
        assert_eq!(turns[0].2, "named.jsonl", "the file says which chat");
        assert_eq!(turns[1].2, "not saved yet");
    }

    /// The trace must name what decides a turn and stay quiet about the
    /// flood — the whole point is reading one occurrence off stderr.
    #[test]
    fn the_record_trace_names_turn_lifecycle_and_skips_deltas() {
        // Streamed deltas contribute nothing.
        assert!(trace_kind(&RpcMessage::Record(json!({"type": "message_update"}))).is_none());
        assert!(
            trace_kind(&RpcMessage::Record(
                json!({"type": "bash_execution_update"})
            ))
            .is_none()
        );

        // The deciding records carry their fields.
        let (kind, detail) = trace_kind(&RpcMessage::Record(json!({
            "type": "response",
            "command": "prompt",
            "success": true,
            "data": {"disposition": "handled"}
        })))
        .expect("a response is traced");
        assert_eq!(kind, "response");
        assert!(detail.contains("command=prompt"), "{detail}");
        assert!(detail.contains("disposition=handled"), "{detail}");

        let (kind, detail) = trace_kind(&RpcMessage::Record(json!({
            "type": "message_end",
            "message": {"role": "assistant", "stopReason": "stop"}
        })))
        .expect("message_end is traced");
        assert_eq!(kind, "message_end");
        assert!(detail.contains("role=assistant"), "{detail}");
        assert!(detail.contains("stop=stop"), "{detail}");

        assert_eq!(
            trace_kind(&RpcMessage::Record(json!({"type": "agent_settled"})))
                .expect("settled is traced")
                .0,
            "agent_settled"
        );
        assert_eq!(
            trace_kind(&RpcMessage::Exited {
                stderr_tail: String::new()
            })
            .expect("exits are traced")
            .0,
            "exited"
        );
    }

    #[test]
    fn tabs_reactivate_backfill_and_prune() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));

        // A fresh chat: no file yet, and re-touching the same child never
        // duplicates its tab.
        state.child_id = ChildId(1);
        state.touch_tab(None);
        state.touch_tab(None);
        assert_eq!(state.open_tabs.len(), 1);
        assert!(state.open_tabs[0].file.is_none());
        assert_eq!(state.active_tab_index(), Some(0));

        // The file arrives: the same tab learns it.
        let file = Some(PathBuf::from("/tmp/tab-a.jsonl"));
        state.touch_tab(file.clone());
        assert_eq!(state.open_tabs.len(), 1);
        assert_eq!(state.open_tabs[0].file, file);

        // Opening the same session again reactivates the one tab.
        state.child_id = ChildId(2);
        state.touch_tab(file.clone());
        assert_eq!(state.open_tabs.len(), 1);
        assert_eq!(state.open_tabs[0].child, ChildId(2));

        // A second chat (no file of its own) opens a second tab.
        state.session_file = None;
        state.child_id = ChildId(3);
        state.touch_tab(None);
        assert_eq!(state.open_tabs.len(), 2);

        // The old fileless chat was switched away from while idle: gone,
        // and pruned at the next touch instead of lingering as a tab.
        state.child_id = ChildId(4);
        state.touch_tab(None);
        assert!(
            !state.open_tabs.iter().any(|tab| tab.child == ChildId(3)),
            "a dead fileless chat is pruned"
        );

        // A suspended fileless chat still exists off screen — kept.
        state.child_id = ChildId(5);
        state.touch_tab(None);
        state
            .hidden
            .insert(ChildId(5), hidden_slot(None, None, false));
        state.child_id = ChildId(6);
        state.touch_tab(None);
        assert!(
            state.open_tabs.iter().any(|tab| tab.child == ChildId(5)),
            "a suspended chat keeps its tab"
        );
    }

    #[test]
    fn a_tab_only_adopts_a_session_file_pi_actually_wrote() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.child_id = ChildId(1);
        state.touch_tab(None);
        assert_eq!(state.open_tabs.len(), 1);

        // pi reports the planned path the moment the session is created —
        // before the first prompt flushes anything to disk. A chat switched
        // away in that window never writes the file, and a tab keyed to it
        // would show pi's raw timestamp stem forever (the reported bug).
        let planned = PathBuf::from("/nonexistent/planned-session.jsonl");
        state.session_file = Some(planned.clone());
        state.backfill_active_tab();
        assert!(
            state.open_tabs[0].file.is_none(),
            "a path pi never wrote must not become a tab"
        );

        // Once the file exists on disk the same backfill adopts it.
        let dir =
            std::env::temp_dir().join(format!("pie-crust-tab-backfill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let real = dir.join("written-session.jsonl");
        std::fs::write(&real, "").expect("session file");
        state.session_file = Some(real.clone());
        state.backfill_active_tab();
        assert_eq!(state.open_tabs[0].file, Some(real.clone()));

        // State carrying the same fact reaches the tab the same way —
        // apply_state backfills after adopting the file. A second chat
        // needs its own file: one file names one tab by design.
        let real2 = dir.join("written-session-2.jsonl");
        std::fs::write(&real2, "").expect("second session file");
        state.child_id = ChildId(2);
        state.session_file = None;
        state.touch_tab(None);
        assert!(state.open_tabs[1].file.is_none());
        state.apply_state(&serde_json::json!({ "sessionFile": real2.to_string_lossy() }));
        assert_eq!(state.open_tabs[1].file, Some(real2.clone()));

        // And a state report of a planned path leaves the tab fileless, so
        // the next switch prunes it instead of showing a timestamp.
        state.child_id = ChildId(3);
        state.session_file = None;
        state.touch_tab(None);
        state.apply_state(&serde_json::json!({
            "sessionFile": "/nonexistent/never-written.jsonl"
        }));
        assert!(state.open_tabs[2].file.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (user report, 2026-12-14): with two sessions working,
    /// only the selected one's sidebar row pulsed — the sidebar derived
    /// `working` from the visible fields alone. A session mid-turn must
    /// read as running by file, visible or suspended; and its tab must
    /// read running through the real suspend path, not just a hand-built
    /// slot.
    #[test]
    fn a_suspended_turn_reads_as_running_by_file_and_by_tab() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let file_a = PathBuf::from("/tmp/session-a.jsonl");
        let file_b = PathBuf::from("/tmp/session-b.jsonl");
        // Session A is visible and mid-turn; its tab is keyed to it.
        state.child_id = ChildId(1);
        state.session_file = Some(file_a.clone());
        state.busy = true;
        state.touch_tab(Some(file_a.clone()));
        let tab_a = state.open_tabs[0].clone();
        // Switch away: A suspends into the hidden map, still working.
        state.prepare_to_switch();
        assert!(state.is_turn_suspended(tab_a.child), "A suspended");
        // Session B becomes visible, mid-turn, with its own tab.
        state.child_id = ChildId(2);
        state.session_file = Some(file_b.clone());
        state.busy = true;
        state.touch_tab(Some(file_b.clone()));
        let tab_b = state
            .open_tabs
            .iter()
            .find(|tab| tab.file.as_deref() == Some(file_b.as_path()))
            .expect("B's tab")
            .clone();
        // Both surfaces, both sessions.
        assert!(state.tab_is_running(tab_a.child), "hidden tab pulses");
        assert!(state.tab_is_running(tab_b.child), "visible tab pulses");
        assert!(
            state.session_is_running(&file_a),
            "hidden session pulses in the sidebar"
        );
        assert!(
            state.session_is_running(&file_b),
            "visible session pulses in the sidebar"
        );
        assert_eq!(
            state.running_snapshot().len(),
            2,
            "both turns in the snapshot"
        );
        // A settles off screen: its pulse stops, B's continues — and the
        // snapshot moves, which is what repaints the dots (a hidden
        // stream never notifies on its own).
        let before = state.running_snapshot();
        state.route(
            tab_a.child,
            RpcMessage::Record(serde_json::json!({ "type": "agent_settled", "aborted": false })),
        );
        assert!(!state.session_is_running(&file_a), "settled: no pulse");
        assert!(state.session_is_running(&file_b), "B still working");
        assert_ne!(
            state.running_snapshot(),
            before,
            "the settle moves the snapshot"
        );
        // Streaming records in a hidden turn do not move it: no extra
        // repaints while a turn is simply working.
        let steady = state.running_snapshot();
        state.route(
            tab_b.child,
            RpcMessage::Record(
                serde_json::json!({ "type": "message_update", "note": "still working" }),
            ),
        );
        assert_eq!(state.running_snapshot(), steady);
    }

    #[test]
    fn tab_running_state_reads_visible_and_hidden_turns() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.child_id = ChildId(1);
        assert!(!state.tab_is_running(ChildId(1)));

        state.busy = true;
        assert!(state.tab_is_running(ChildId(1)), "the visible turn");
        state.busy = false;
        assert!(!state.tab_is_running(ChildId(1)));

        state
            .hidden
            .insert(ChildId(2), hidden_slot(None, None, false));
        assert!(state.tab_is_running(ChildId(2)), "a hidden turn spins too");
        assert!(state.is_turn_suspended(ChildId(2)));
        state.hidden.get_mut(&ChildId(2)).expect("slot").busy = false;
        assert!(!state.tab_is_running(ChildId(2)));
        assert!(!state.is_turn_suspended(ChildId(1)));
    }

    #[test]
    fn closing_a_tab_hands_over_to_the_neighbour() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let file = |n: u64| Some(PathBuf::from(format!("/tmp/tab-{n}.jsonl")));
        for child in 1..=3 {
            state.child_id = ChildId(child);
            state.session_file = file(child);
            state.touch_tab(file(child));
        }
        assert_eq!(state.open_tabs.len(), 3);

        // Closing an inactive tab changes nothing else: no hand-over.
        state.session_file = file(3);
        assert_eq!(state.close_tab(0), None);
        assert_eq!(state.open_tabs.len(), 2); // [{2}, {3}]

        // Closing the active tab hands over to the neighbour that moved
        // into its place — the browser rule.
        state.session_file = file(2); // active is now index 0
        let handover = state.close_tab(0).expect("the active tab hands over");
        assert_eq!(handover, ChildId(3));
        assert_eq!(state.open_tabs.len(), 1);

        // The last tab closes into nothing: the chat lives on, simply
        // untabbed — active or not.
        state.session_file = file(3);
        assert_eq!(state.close_tab(0), None);
        assert!(state.open_tabs.is_empty());
    }

    #[test]
    fn closing_the_active_tab_picks_the_visible_chat() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let file = |n: u64| Some(PathBuf::from(format!("/tmp/tab-{n}.jsonl")));
        for child in 1..=3 {
            state.child_id = ChildId(child);
            state.session_file = file(child);
            state.touch_tab(file(child));
        }

        // ⌘W closes the visible chat's tab — here the middle one — and
        // hands over to the neighbour that slides into its place.
        state.session_file = file(2);
        assert_eq!(state.close_active_tab(), Some(ChildId(3)));
        assert_eq!(
            state
                .open_tabs
                .iter()
                .map(|tab| tab.child)
                .collect::<Vec<_>>(),
            [ChildId(1), ChildId(3)]
        );

        // With no tab for the visible chat, ⌘W touches nothing.
        state.session_file = Some(PathBuf::from("/tmp/elsewhere.jsonl"));
        assert_eq!(state.close_active_tab(), None);
        assert_eq!(state.open_tabs.len(), 2);
    }

    #[test]
    fn closing_a_hidden_sessions_tab_removes_only_its_tab() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let file = |n: u64| PathBuf::from(format!("/tmp/tab-{n}.jsonl"));
        for child in 1..=3 {
            state.child_id = ChildId(child);
            state.session_file = Some(file(child));
            state.touch_tab(Some(file(child)));
        }
        state.session_file = Some(file(3));

        // Hiding the middle session closes its (inactive) tab and no
        // other — the row and the tab go together, so no "Untitled
        // chat" tab is left reading the filtered groups.
        assert!(state.close_tab_for_file(&file(2)));
        assert_eq!(
            state
                .open_tabs
                .iter()
                .map(|tab| tab.child)
                .collect::<Vec<_>>(),
            [ChildId(1), ChildId(3)]
        );

        // Already closed, or never open: nothing to close.
        assert!(!state.close_tab_for_file(&file(2)));
        assert!(!state.close_tab_for_file(&file(9)));
        assert_eq!(state.open_tabs.len(), 2);
    }

    #[test]
    fn closing_a_hidden_sessions_tab_finds_fileless_chats_too() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let file = PathBuf::from("/tmp/tab-9.jsonl");

        // A suspended turn whose tab never learned its file: the slot
        // serving the file names the tab.
        state.hidden.insert(
            ChildId(9),
            hidden_slot(None, Some("/tmp/tab-9.jsonl"), false),
        );
        state.open_tabs.push(SessionTab {
            child: ChildId(9),
            file: None,
        });
        assert!(state.close_tab_for_file(&file));
        assert!(state.open_tabs.is_empty());
        assert!(
            state.hidden.contains_key(&ChildId(9)),
            "closing the tab is strip-only: the turn keeps running"
        );

        // The visible fileless chat: its tab is the serving child.
        state.child_id = ChildId(5);
        state.session_file = Some(file.clone());
        state.open_tabs.push(SessionTab {
            child: ChildId(5),
            file: None,
        });
        assert!(state.close_tab_for_file(&file));
        assert!(state.open_tabs.is_empty());
    }

    #[test]
    fn a_hidden_session_never_opens_a_tab() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let file = PathBuf::from("/tmp/tab-hidden.jsonl");
        state.child_id = ChildId(1);
        state.session_file = Some(file.clone());
        state.touch_tab(Some(file.clone()));
        assert_eq!(state.open_tabs.len(), 1);

        // Hidden, then opened again (a stale palette row): the tab it
        // had closes and no new one is recorded.
        state.settings.hide_session(&file);
        state.touch_tab(Some(file.clone()));
        assert!(state.open_tabs.is_empty());

        // Forgotten again, the next open tabs it as usual.
        state.settings.forget_hidden_sessions();
        state.touch_tab(Some(file));
        assert_eq!(state.open_tabs.len(), 1);
    }

    /// Regression for the fileless tab resume path: clicking a suspended
    /// fileless tab — or the neighbour taking over a closed active tab —
    /// must suspend the outgoing chat before the resume. The sequence
    /// below is exactly what `activate_child`'s fileless branch runs
    /// (before_switch = backfill + prepare_to_switch, then resume). Without
    /// the suspend the outgoing busy chat is orphaned: no slot exists for
    /// it, its records route as stale, and its process is dropped and
    /// killed mid-turn.
    #[test]
    fn resuming_a_fileless_tab_suspends_the_outgoing_turn() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));

        // Chat A: visible and mid-turn, then switched away before pi wrote
        // its file — hidden, fileless, and its tab is kept.
        let a = state.child_id;
        state.busy = true;
        state.touch_tab(None);
        state.prepare_to_switch();
        assert!(state.is_turn_suspended(a), "A waits off screen");

        // Chat B: now visible, fileless and mid-turn — the outgoing chat of
        // the switch under test. Both tabs render: A suspended, B active.
        let b = state.child_id;
        state.touch_tab(None);
        state.busy = true;
        state.transcript.push_user("B's in-flight prompt");
        assert_eq!(state.open_tabs.len(), 2);

        // The user clicks A's fileless tab.
        state.backfill_active_tab();
        state.prepare_to_switch();
        assert!(state.resume_hidden(a), "A resumes");

        // A is back on screen, mid-turn; its slot is consumed.
        assert_eq!(state.child_id, a);
        assert!(state.busy);
        assert!(!state.hidden.contains_key(&a));

        // The outgoing chat B is suspended, not orphaned: its running turn
        // survives in its slot and keeps spinning on its tab.
        assert!(
            state.is_turn_suspended(b),
            "the outgoing turn is suspended, not killed"
        );
        assert!(state.tab_is_running(b), "B's turn still spins on its tab");
        let slot = state.hidden.get(&b).expect("B's slot");
        assert!(slot.busy);
        assert_eq!(
            slot.transcript.last_user_text(),
            Some("B's in-flight prompt"),
            "B's transcript went into its slot, not nowhere"
        );

        // Both tabs live: A active by child, B suspended by slot.
        assert_eq!(state.open_tabs.len(), 2);
        assert!(state.open_tabs.iter().any(|tab| tab.child == a));
        assert!(state.open_tabs.iter().any(|tab| tab.child == b));
    }

    /// The never-hang invariant, end to end over a real child: fake pi
    /// asks a `ui.confirm` and waits for the `extension_ui_response`. The
    /// visible chat queues it for the window (nothing is sent yet — the
    /// prompt owns the answer), and once the chat is hidden the same
    /// request is answered at once with the decline, which is what lets
    /// the fake pi settle instead of parking forever.
    #[test]
    fn an_interactive_request_is_answered_instead_of_hanging_the_turn() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi-ask.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, mut receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        state.busy = true;

        // The request arrives: queued for the window, nothing on the wire
        // yet — the fake pi is still waiting for its answer.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut queued = false;
        while !queued {
            assert!(
                std::time::Instant::now() < deadline,
                "the extension request never arrived"
            );
            match receiver.try_recv() {
                Ok(RpcMessage::Record(value)) => {
                    state.route(state.child_id, RpcMessage::Record(value));
                    queued = !state.pending_extension_requests.is_empty();
                }
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                Err(mpsc::TryRecvError::Closed) => panic!("the child exited before asking"),
            }
        }
        assert_eq!(
            state.pending_extension_requests.len(),
            1,
            "the request waits for the window to present it"
        );

        // Switch away: the turn goes hidden, and the parked request must
        // be answered on the hidden child's own wire right now — the
        // decline, since nothing renders for a hidden chat.
        state.prepare_to_switch();
        let id = *state.hidden.keys().next().expect("the slot");
        assert!(
            state.pending_extension_requests.is_empty(),
            "the visible queue moved into the slot"
        );
        // The slot declines on arrival of a fresh request; this child's
        // request was queued while visible, so presenting is impossible
        // hidden — the decline goes out through the same answer path.
        let slot = state.hidden.get_mut(&id).expect("the slot");
        let (request_id, kind) = slot
            .extension_requests
            .pop_front()
            .expect("the queued request rides into the slot");
        let sent = slot
            .process
            .as_ref()
            .expect("the child")
            .send(protocol::extension_ui_response(&request_id, kind.decline()))
            .is_ok();
        assert!(sent, "the decline reached the child");

        // The fake pi echoes the answer as a notice and settles: the turn
        // ends because the request was answered, not left pending.
        let mut answered: Option<String> = None;
        let mut settled = false;
        while !(answered.is_some() && settled) {
            assert!(
                std::time::Instant::now() < deadline + std::time::Duration::from_secs(2),
                "the turn never finished: answered={answered:?} settled={settled}"
            );
            match receiver.try_recv() {
                Ok(RpcMessage::Record(value)) => {
                    let record = protocol::decode(value.clone());
                    if let Record::Notice { text, .. } = record
                        && text.starts_with("answered:")
                    {
                        answered = Some(text);
                    }
                    if value["type"] == "agent_settled" {
                        settled = true;
                    }
                    state.route(id, RpcMessage::Record(value));
                }
                Ok(_) => {}
                Err(mpsc::TryRecvError::Empty) => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                Err(mpsc::TryRecvError::Closed) => break,
            }
        }
        let answered = answered.expect("the child saw the answer");
        assert!(
            answered.contains("confirmed:false") || answered.contains("confirmed: false"),
            "the decline is a confirm refusal: {answered}"
        );
        assert!(settled, "the turn settled once pi was answered");
    }

    /// Waits until a reaped child's stream ends — stdout closing is the
    /// observable half of "the process is gone".
    fn await_disconnected(receiver: &mut mpsc::Receiver<RpcMessage>, what: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match receiver.try_recv() {
                Err(mpsc::TryRecvError::Closed) => return,
                _ => {
                    assert!(std::time::Instant::now() < deadline, "{what}");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    #[test]
    fn sessions_and_drafts_do_not_leak_between_projects() {
        let settings = Settings::default();
        let state = AppState::new(settings, PathBuf::from("/nonexistent/sessions"));
        assert_eq!(state.sidebar_width(), 268.0);
        assert!(state.current_project.is_none());
    }

    fn model_choice(provider: &str, id: &str, name: &str) -> crate::storage::ModelChoice {
        crate::storage::ModelChoice {
            provider: provider.to_string(),
            id: id.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn choosing_a_model_remembers_it_for_the_next_chat() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.choose_model(ModelInfo {
            provider: "opencode-go".to_string(),
            id: "kimi-k2".to_string(),
            name: "Kimi K2".to_string(),
        });
        assert_eq!(
            state.settings.last_model,
            Some(model_choice("opencode-go", "kimi-k2", "Kimi K2"))
        );

        state.choose_model(command_code::model_for("deepseek/deepseek-v4.1-flash"));
        assert_eq!(
            state.settings.last_model,
            Some(model_choice(
                "command-code",
                "deepseek/deepseek-v4.1-flash",
                "deepseek/deepseek-v4.1-flash"
            ))
        );
    }

    #[test]
    fn a_new_chat_restores_the_last_pi_model_instead_of_glm() {
        let settings = Settings {
            last_model: Some(model_choice("opencode-go", "kimi-k2", "Kimi K2")),
            ..Settings::default()
        };
        let mut state = AppState::new(settings, PathBuf::from("/nonexistent/sessions"));
        state.current_model = Some(ModelInfo {
            provider: "opencode-go".to_string(),
            id: "glm-5.3-flash".to_string(),
            name: "GLM-5.3-Flash".to_string(),
        });

        state.restore_last_model();
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("kimi-k2")
        );
        assert!(state.restoring_model, "the set_model round trip is pending");
    }

    #[test]
    fn a_new_chat_restores_a_command_code_model_and_only_cmd_serves_it() {
        let settings = Settings {
            last_model: Some(model_choice(
                "command-code",
                "deepseek/deepseek-v4.1-flash",
                "deepseek/deepseek-v4.1-flash",
            )),
            command_code_adapter: true,
            ..Settings::default()
        };
        let mut state = AppState::new(settings, PathBuf::from("/nonexistent/sessions"));
        state.restore_last_model();
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("deepseek/deepseek-v4.1-flash")
        );
        assert!(!state.restoring_model, "Command Code never goes to pi");

        // With the adapter off the same model is an ordinary pi provider, so
        // it is restored through pi — not dropped as a dead end.
        let settings = Settings {
            last_model: Some(model_choice(
                "command-code",
                "deepseek/deepseek-v4.1-flash",
                "deepseek/deepseek-v4.1-flash",
            )),
            command_code_adapter: false,
            ..Settings::default()
        };
        let mut state = AppState::new(settings, PathBuf::from("/nonexistent/sessions"));
        state.restore_last_model();
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("deepseek/deepseek-v4.1-flash")
        );
        assert!(state.restoring_model, "pi is asked to serve it");
    }

    #[test]
    fn a_command_code_model_is_another_runtime_only_with_the_adapter() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let cc = command_code::model_for("deepseek/deepseek-v4.1-flash");

        // A new pi chat takes the model inline: nothing to ask about.
        assert!(!state.picks_other_runtime(&cc));

        // Once the chat has turns, a Command Code model needs its own chat —
        // pi's own session cannot carry `cmd` turns.
        state.transcript.push_user("hello");
        assert!(state.picks_other_runtime(&cc));

        // With the adapter off, pi serves the model from its own
        // `command-code` provider: a plain model change, no chat switch.
        state.set_command_code_adapter(false);
        assert!(!state.picks_other_runtime(&cc));

        // A pi model picked inside a Command Code chat still needs a new
        // chat, and a Command Code model there is a same-runtime pick.
        state.set_command_code_adapter(true);
        state.backend = Backend::CommandCode;
        assert!(state.picks_other_runtime(&ModelInfo {
            provider: "opencode-go".to_string(),
            id: "kimi-k2".to_string(),
            name: "Kimi K2".to_string(),
        }));
        assert!(!state.picks_other_runtime(&cc));
    }

    #[test]
    fn the_model_pi_reports_becomes_the_last_used_one() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.apply_state(&serde_json::json!({
            "model": { "provider": "opencode-go", "id": "kimi-k2", "name": "Kimi K2" }
        }));
        assert_eq!(
            state.settings.last_model,
            Some(model_choice("opencode-go", "kimi-k2", "Kimi K2"))
        );

        // A Command Code model waiting to bind is local, not pi's.
        state.current_model = Some(command_code::model_for("deepseek/deepseek-v4.1-flash"));
        state.apply_state(&serde_json::json!({
            "model": { "provider": "opencode-go", "id": "glm-5.3-flash", "name": "GLM-5.3-Flash" }
        }));
        assert_eq!(
            state.settings.last_model,
            Some(model_choice("opencode-go", "kimi-k2", "Kimi K2")),
            "pi's default does not record over a pending Command Code model"
        );
    }

    #[test]
    fn a_reopened_session_shows_its_own_model_before_pi_answers() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.models = vec![ModelInfo {
            provider: "opencode-go".to_string(),
            id: "kimi-k2".to_string(),
            name: "Kimi K2".to_string(),
        }];
        let file = PathBuf::from("/tmp/reopened.jsonl");
        state.groups = vec![ProjectGroup {
            path: PathBuf::from("/tmp/project"),
            name: "project".to_string(),
            sessions: vec![crate::sessions::SessionMeta {
                file: file.clone(),
                id: "reopened".to_string(),
                cwd: PathBuf::from("/tmp/project"),
                name: None,
                first_message: None,
                updated: std::time::SystemTime::now(),
                backend: Backend::Pi,
                model: Some(crate::sessions::SessionModel {
                    provider: Some("opencode-go".to_string()),
                    id: "kimi-k2".to_string(),
                }),
            }],
        }];

        let model = state.session_model(&file).expect("the session's model");
        assert_eq!(model.name, "Kimi K2");

        // A model the catalog no longer lists still renders something sane.
        state.models.clear();
        let model = state.session_model(&file).expect("the session's model");
        assert_eq!(model.name, "kimi-k2");
        assert_eq!(model.provider, "opencode-go");

        // Another session, or no model recorded, shows nothing until pi answers.
        assert!(state.session_model(Path::new("/tmp/other.jsonl")).is_none());

        // A Command Code provider is not seeded: the session-model shortcut
        // must never decide which runtime serves a pi chat.
        state.groups[0].sessions[0].model = Some(crate::sessions::SessionModel {
            provider: Some("command-code".to_string()),
            id: "deepseek/deepseek-v4.1-flash".to_string(),
        });
        let seeded = state.session_model(&file).expect("still resolvable");
        assert!(command_code::is_command_code(&seeded));
    }

    #[test]
    fn the_model_list_is_cached_and_survives_a_new_chat() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.handle_response(
            "get_available_models",
            true,
            None,
            Some(&serde_json::json!({ "models": [
                { "provider": "opencode-go", "id": "kimi-k2", "name": "Kimi K2" },
                { "provider": "opencode-go", "id": "glm-5.3-flash", "name": "GLM-5.3-Flash" }
            ]})),
        );
        assert_eq!(state.models.len(), 2);
        let cached = state.take_models_cache_dirty().expect("the cache is dirty");
        assert_eq!(cached.len(), 2);
        assert!(state.take_models_cache_dirty().is_none(), "taken once");

        // The same list again does not rewrite the cache file.
        state.handle_response(
            "get_available_models",
            true,
            None,
            Some(&serde_json::json!({ "models": [
                { "provider": "opencode-go", "id": "kimi-k2", "name": "Kimi K2" },
                { "provider": "opencode-go", "id": "glm-5.3-flash", "name": "GLM-5.3-Flash" }
            ]})),
        );
        assert!(state.take_models_cache_dirty().is_none());

        // Starting another chat shows the cached list before pi answers.
        state
            .enter_project(Path::new("/tmp/pie-crust-cache-test"), false)
            .expect("enter project");
        assert_eq!(state.models.len(), 2);
        assert_eq!(state.models[0].id, "kimi-k2");
    }

    #[test]
    fn pis_state_does_not_steal_a_pending_command_code_model() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.current_model = Some(command_code::model_for("deepseek/deepseek-v4.1-flash"));
        state.current_thinking = Some("low".to_string());

        // A fresh pi child reports its own default model and level; the chat is
        // about to bind to Command Code, so neither may win.
        state.apply_state(&serde_json::json!({
            "model": { "provider": "opencode-go", "id": "glm-5.3-flash", "name": "GLM-5.3-Flash" },
            "thinkingLevel": "medium"
        }));
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("deepseek/deepseek-v4.1-flash")
        );
        assert_eq!(state.current_thinking.as_deref(), Some("low"));

        // With the adapter off, pi's model is the truth again.
        state.set_command_code_adapter(false);
        state.apply_state(&serde_json::json!({
            "model": { "provider": "opencode-go", "id": "glm-5.3-flash", "name": "GLM-5.3-Flash" }
        }));
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("glm-5.3-flash")
        );
    }

    #[test]
    fn a_command_code_model_binds_until_the_chat_has_a_turn() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.current_model = Some(command_code::model_for("deepseek/deepseek-v4.1-flash"));
        // A fresh pi child can report a session file, and a failed attempt can
        // leave a notice; neither is conversation history.
        state.session_file = Some(PathBuf::from("/tmp/pi-session.jsonl"));
        state
            .transcript
            .notice(crate::transcript::Tone::Error, "earlier failure");
        assert!(state.should_bind_command_code());
        assert!(!state.command_code_conflict());

        state.transcript.push_user("hello");
        assert!(!state.should_bind_command_code());
        assert!(state.command_code_conflict());
    }

    #[test]
    fn sidebar_width_is_clamped() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.set_sidebar_width(10.0);
        assert_eq!(state.sidebar_width(), 220.0);
        state.set_sidebar_width(999.0);
        assert_eq!(state.sidebar_width(), 380.0);
    }

    #[test]
    fn drafts_are_kept_while_no_session_file_exists() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.set_draft("typed before the file exists");
        assert_eq!(state.draft_text(), "typed before the file exists");
        assert!(state.settings.drafts.is_empty());

        state.apply_state(&serde_json::json!({
            "sessionFile": "/tmp/session.jsonl",
            "isStreaming": false
        }));
        assert_eq!(
            state.settings.draft_for(Path::new("/tmp/session.jsonl")),
            Some("typed before the file exists")
        );
    }

    #[test]
    fn deltas_are_buffered_until_a_flush() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let started = RpcMessage::Record(serde_json::json!({
            "type": "message_start",
            "message": { "role": "assistant", "content": [] }
        }));
        assert!(state.handle_rpc(started));
        for delta in ["Hel", "lo"] {
            let message = RpcMessage::Record(serde_json::json!({
                "type": "message_update",
                "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": delta }
            }));
            assert!(!state.handle_rpc(message));
        }
        assert!(state.has_stream_buffer());
        assert!(state.flush_stream());
        assert!(!state.has_stream_buffer());
        assert_eq!(state.transcript.rows().len(), 1);
        assert!(matches!(
            &state.transcript.rows()[0],
            crate::transcript::Row::Assistant { text, .. } if text == "Hello"
        ));
    }

    #[test]
    fn a_prompt_typed_while_loading_is_kept_for_hydration() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.loading_history = true;
        assert!(state.send_prompt("queued while loading").is_ok());
        assert!(state.has_pending_prompt());
        assert!(!state.busy);
        assert_eq!(state.transcript.rows().len(), 1);
        assert!(matches!(
            &state.transcript.rows()[0],
            crate::transcript::Row::User { text, .. } if text == "queued while loading"
        ));
    }

    #[test]
    fn a_get_messages_response_fills_the_transcript() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.loading_history = true;
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_messages",
            "success": true,
            "data": { "messages": [
                { "role": "user", "content": "Earlier question" },
                { "role": "assistant", "content": [{ "type": "text", "text": "Earlier answer" }] }
            ] }
        })));

        assert!(!state.loading_history);
        assert_eq!(state.transcript.rows().len(), 2);
    }

    /// Option C at the state layer: a capped transcript reports older
    /// history, one reveal grows the window by a batch with the tail
    /// intact, and a busy turn refuses the reveal entirely.
    #[test]
    fn revealing_older_history_grows_the_window_from_the_capped_one() {
        let messages: Vec<Value> = (0..600)
            .map(|index| {
                serde_json::json!({ "role": "user", "content": format!("message {index}"), "timestamp": index as i64 })
            })
            .collect();
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.session_file = Some(PathBuf::from("/tmp/big-session.jsonl"));
        state.transcript = Transcript::hydrate_with_image_labels(&messages[350..], &[]);
        // The preview path notes the file's true count when capped.
        state.transcript.note_history_total(messages.len());
        assert_eq!(state.transcript.history_shown(), 250);
        assert!(state.can_reveal_older());
        assert_eq!(state.reveal_window(false), 500);
        assert_eq!(state.reveal_window(true), usize::MAX);

        state.reveal_older(messages[100..].to_vec());
        assert_eq!(state.transcript.history_shown(), 500);
        assert!(state.transcript.has_older_history());
        assert_eq!(state.transcript.rows().len(), 500);
        assert!(matches!(
            state.transcript.rows().first(),
            Some(crate::transcript::Row::User { text, .. }) if text == "message 100"
        ));
        assert!(matches!(
            state.transcript.rows().last(),
            Some(crate::transcript::Row::User { text, .. }) if text == "message 599"
        ));

        // A running turn owns the rows: no reveal mid-turn.
        state.busy = true;
        assert!(!state.can_reveal_older());
        state.busy = false;

        // Revealing the rest closes the gate.
        state.reveal_older(messages.clone());
        assert_eq!(state.transcript.history_shown(), 600);
        assert!(!state.transcript.has_older_history());
        assert!(!state.can_reveal_older());
    }

    /// Regression: a get_messages answer dropped as stale (its id no
    /// longer matches in_flight) used to return before clearing
    /// loading_history — the sidebar dot pulsed forever and a prompt
    /// typed during load stayed stranded in pending_prompt. The drop
    /// must now finish loading and release the held prompt.
    #[test]
    fn a_stale_get_messages_still_finishes_loading_and_releases_the_prompt() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.session_file = Some(PathBuf::from("/tmp/pi-session.jsonl"));
        state.loading_history = true;
        state.in_flight = Some("ui-99".to_string());
        state.pending_prompt = Some(("typed while loading".to_string(), Vec::new()));

        // The hydration answer arrives under an older id: stale-dropped.
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_messages",
            "success": true,
            "data": { "messages": [] }
        })));

        assert!(
            !state.loading_history,
            "loading must not wedge on a stale drop"
        );
        assert!(
            !state.has_pending_prompt(),
            "the held prompt must be released"
        );
    }

    /// Regression (user report, 2026-12-14): a capped preview (250 of
    /// 385) painted but left loading_history set awaiting
    /// get_messages; the reveal gate requires loading finished, so
    /// no gate showed — and when the answer was dropped, the sidebar
    /// dot pulsed forever. The preview paint now finishes loading
    /// unconditionally; this pins the state contract behind it: a
    /// capped transcript with loading cleared can reveal.
    #[test]
    fn a_capped_preview_with_loading_finished_can_reveal_older() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.session_file = Some(PathBuf::from("/tmp/big-session.jsonl"));
        let messages: Vec<Value> = (0..385)
            .map(|index| serde_json::json!({ "role": "user", "content": format!("m{index}"), "timestamp": index as i64 }))
            .collect();
        // Exactly what the capped preview paints: newest 250, total noted.
        state.transcript = Transcript::hydrate_with_image_labels(&messages[135..], &[]);
        state.transcript.note_history_total(385);
        state.finish_loading();
        assert!(!state.loading_history);
        assert!(state.can_reveal_older(), "the gate must be able to show");
        assert_eq!(state.reveal_window(false), 500);
    }

    /// Regression (audit, 2026-12-14): a prompt typed while a capped
    /// preview was painting dispatches at preview time, and the late
    /// get_messages answer must not discard the live turn it started —
    /// the optimistic row, warmup and turn clock all carry across the
    /// rehydrate.
    #[test]
    fn a_prompt_dispatched_at_preview_time_survives_the_late_answer() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.session_file = Some(PathBuf::from("/tmp/big-session.jsonl"));
        state.loading_history = true;
        // A live child, so the held prompt can actually dispatch.
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        assert!(state.send_prompt("hello").is_ok());
        assert!(state.has_pending_prompt());
        // The capped preview (250 of 385) paints and finishes loading,
        // dispatching the held prompt.
        let preview: Vec<Value> = (135..385)
            .map(|index| serde_json::json!({ "role": "user", "content": format!("m{index}"), "timestamp": index as i64 }))
            .collect();
        state.transcript = Transcript::hydrate_with_image_labels(&preview, &[]);
        state.transcript.note_history_total(385);
        state.note_preview(&preview);
        state.finish_loading();
        assert!(state.busy, "the held prompt dispatched at preview time");
        // The authoritative answer lands: capped preview never matches,
        // so it rehydrates — and must carry the live turn across.
        let all: Vec<Value> = (0..385)
            .map(|index| serde_json::json!({ "role": "user", "content": format!("m{index}"), "timestamp": index as i64 }))
            .collect();
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_messages",
            "success": true,
            "data": { "messages": all }
        })));
        assert!(state.busy, "the turn is still running");
        assert_eq!(
            state.transcript.last_user_text().map(str::trim),
            Some("hello"),
            "the optimistic row survived the rehydrate"
        );
        assert!(
            state.transcript.turn_started().is_some(),
            "the turn clock survived"
        );
    }

    /// Regression: a settle with loading still set (every response
    /// path missed) clears it — a finished turn proves history here.
    #[test]
    fn a_settle_clears_a_wedged_loading_history() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.loading_history = true;
        state.busy = true;
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "type": "agent_settled", "aborted": false
        })));
        assert!(!state.loading_history);
        assert!(!state.busy);
    }

    /// Option A: when the file preview already painted this history,
    /// the authoritative answer is recognised and the painted
    /// transcript (and its scroll) survives untouched.
    #[test]
    fn a_get_messages_answer_matching_the_preview_is_not_rehydrated() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.loading_history = true;
        // The preview painted two messages; a warmup line stands after
        // them (a prompt is in flight). Re-hydrating would drop both.
        let previewed = vec![
            serde_json::json!({ "role": "user", "content": "Earlier question", "timestamp": 1000 }),
            serde_json::json!({ "role": "assistant", "content": [{ "type": "text", "text": "Earlier answer" }], "timestamp": 2000 }),
        ];
        state.transcript = Transcript::hydrate_with_image_labels(&previewed, &[]);
        state.transcript.push_warmup("GLM is starting up…");
        state.note_preview(&previewed);
        assert!(state.preview_matches(&previewed));

        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_messages",
            "success": true,
            "data": { "messages": [
                { "role": "user", "content": "Earlier question", "timestamp": 1000 },
                { "role": "assistant", "content": [{ "type": "text", "text": "Earlier answer" }], "timestamp": 2000 }
            ] }
        })));

        assert!(!state.loading_history);
        assert_eq!(
            state.transcript.rows().len(),
            3,
            "the preview's rows plus its warmup line survive"
        );
        assert!(matches!(
            state.transcript.rows().last(),
            Some(crate::transcript::Row::Warmup { .. })
        ));
    }

    /// Option A, the guard rails: a different tail stamp, a different
    /// count, or a capped preview never match — the authoritative
    /// answer always wins then.
    #[test]
    fn the_preview_skip_never_matches_a_changed_or_capped_history() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let previewed = vec![serde_json::json!({
            "role": "assistant", "content": [{ "type": "text", "text": "a" }], "timestamp": 1000
        })];
        state.note_preview(&previewed);
        // pi compacted or appended since the preview: stamp differs.
        let moved = vec![serde_json::json!({
            "role": "assistant", "content": [{ "type": "text", "text": "a" }], "timestamp": 2000
        })];
        assert!(!state.preview_matches(&moved), "a moved tail re-hydrates");
        // One more message arrived: count differs.
        let longer = vec![
            serde_json::json!({ "role": "assistant", "content": [{ "type": "text", "text": "a" }], "timestamp": 1000 }),
            serde_json::json!({ "role": "assistant", "content": [{ "type": "text", "text": "b" }], "timestamp": 3000 }),
        ];
        assert!(
            !state.preview_matches(&longer),
            "a longer history re-hydrates"
        );
        // Exactly at the cap the preview may be truncated: never trust it.
        let capped: Vec<Value> = (0..crate::sessions::PREVIEW_MESSAGES)
            .map(|index| serde_json::json!({ "role": "user", "content": format!("m{index}"), "timestamp": index as i64 }))
            .collect();
        state.note_preview(&capped);
        assert!(
            !state.preview_matches(&capped),
            "a capped preview never matches"
        );
    }

    #[test]
    fn a_failed_get_messages_releases_a_queued_prompt() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.session_file = Some(PathBuf::from("/tmp/pi-session.jsonl"));
        state.loading_history = true;
        assert!(state.send_prompt("typed while loading").is_ok());
        assert!(state.has_pending_prompt());

        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_messages",
            "success": false,
            "error": "session unreadable"
        })));

        // The prompt is released, never left holding the composer hostage.
        assert!(!state.loading_history);
        assert!(!state.has_pending_prompt());
        // With no child to take it, it survives as the session's draft.
        assert_eq!(
            state.settings.draft_for(Path::new("/tmp/pi-session.jsonl")),
            Some("typed while loading")
        );
    }

    #[test]
    fn an_empty_get_messages_response_releases_a_queued_prompt() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.session_file = Some(PathBuf::from("/tmp/pi-session.jsonl"));
        state.loading_history = true;
        assert!(state.send_prompt("typed while loading").is_ok());

        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_messages",
            "success": true,
            "data": {}
        })));

        assert!(!state.loading_history);
        assert!(!state.has_pending_prompt());
        assert_eq!(
            state.settings.draft_for(Path::new("/tmp/pi-session.jsonl")),
            Some("typed while loading")
        );
    }

    #[test]
    fn an_exited_child_stops_the_chat_and_names_the_reason() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.aborting = true;
        state.loading_history = true;
        state.in_flight = Some("ui-9".to_string());

        state.handle_rpc(RpcMessage::Exited {
            stderr_tail: "TypeError: exploded\n".to_string(),
        });

        assert!(matches!(state.status, Status::Stopped));
        assert!(!state.busy);
        assert!(!state.aborting);
        assert!(!state.loading_history);
        assert!(state.in_flight.is_none());
        assert!(state.process.is_none());
        let last = state.transcript.rows().last();
        assert!(
            matches!(
                last,
                Some(crate::transcript::Row::Notice { text, .. })
                    if text.contains("pi exited: TypeError: exploded")
            ),
            "unexpected last row: {last:?}"
        );
    }

    #[test]
    fn a_stale_response_does_not_touch_a_live_turn() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.in_flight = Some("ui-7".to_string());
        state.busy = true;

        // A response for a different command: applying it would flip `busy`
        // under the turn that is actually running.
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-3",
            "type": "response",
            "command": "prompt",
            "success": false,
            "error": "too late"
        })));
        assert!(state.busy, "the stale failure must not clear `busy`");
        assert_eq!(state.in_flight.as_deref(), Some("ui-7"));

        // The response that matches the command in flight completes it.
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-7",
            "type": "response",
            "command": "prompt",
            "success": true,
            "data": { "disposition": "accepted" }
        })));
        assert!(state.in_flight.is_none());
    }

    #[test]
    fn thinking_levels_are_remembered_per_session() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let a = PathBuf::from("/tmp/session-a.jsonl");
        let b = PathBuf::from("/tmp/session-b.jsonl");

        // A picks a level; it is recorded against A.
        state.session_file = Some(a.clone());
        state.choose_thinking("high");
        assert_eq!(state.current_thinking.as_deref(), Some("high"));

        // Switching out of A and into B: B has no level of its own yet, so it
        // inherits the last-used one rather than falling back to nothing.
        state.stash_thinking();
        state.session_file = Some(b.clone());
        state.restore_thinking();
        assert_eq!(
            state.current_thinking.as_deref(),
            Some("high"),
            "a new session inherits the last-used level"
        );

        // B gets its own level; switching back restores each session's own.
        state.choose_thinking("low");
        state.stash_thinking();
        state.session_file = Some(a.clone());
        state.restore_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("high"));
        state.session_file = Some(b);
        state.restore_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("low"));

        // A level chosen before any session file exists is not stashed, and
        // an incoming session with no memory simply keeps what is active.
        state.session_file = None;
        state.current_thinking = Some("medium".to_string());
        state.stash_thinking();
        state.session_file = Some(PathBuf::from("/tmp/session-c.jsonl"));
        state.restore_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("medium"));
    }

    #[test]
    fn thinking_level_and_model_responses_are_applied() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.restoring_model = true;

        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_available_thinking_levels",
            "success": true,
            "data": { "levels": ["low", "medium", "high"] }
        })));
        assert_eq!(state.thinking_levels, ["low", "medium", "high"]);

        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-2",
            "type": "response",
            "command": "set_model",
            "success": true,
            "data": { "provider": "opencode-go", "id": "glm-5.3-flash", "name": "GLM" }
        })));
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("glm-5.3-flash")
        );
        assert!(!state.restoring_model);

        // A set_model payload without a usable model keeps the current one.
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-3",
            "type": "response",
            "command": "set_model",
            "success": true,
            "data": {}
        })));
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("glm-5.3-flash")
        );
    }

    #[test]
    fn finished_turns_are_counted_for_the_badge() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "type": "agent_settled",
            "aborted": false
        })));
        assert_eq!(state.turn_completions, 1);
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "type": "agent_settled",
            "aborted": true
        })));
        assert_eq!(
            state.turn_completions, 1,
            "a cancelled turn is the user's own action, not a completion"
        );
    }

    #[test]
    fn switching_folders_keeps_the_model_the_next_chat_would_use() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));

        // A Command Code chat was in use; switching folders must not blank
        // the chip — the next chat uses the same model.
        let cc = command_code::model_for("deepseek/deepseek-v4.1-flash");
        state.current_model = Some(cc.clone());
        state.settings.last_model = Some(crate::storage::ModelChoice {
            provider: cc.provider.clone(),
            id: cc.id.clone(),
            name: cc.name.clone(),
        });
        state
            .enter_project(Path::new("/tmp"), false)
            .expect("switch folders");
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("deepseek/deepseek-v4.1-flash"),
            "the model the next chat would use must survive a folder switch"
        );

        // Same for a pi model, and with no remembered model at all.
        state.settings.last_model = Some(crate::storage::ModelChoice {
            provider: "opencode-go".to_string(),
            id: "glm-x".to_string(),
            name: "GLM X".to_string(),
        });
        state.current_model = None;
        state
            .enter_project(Path::new("/var"), false)
            .expect("switch folders");
        assert_eq!(
            state.current_model.as_ref().map(|model| model.id.as_str()),
            Some("glm-x")
        );
    }

    #[test]
    fn resolving_thinking_for_the_model_restores_and_validates() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.current_model = Some(ModelInfo {
            provider: "test".to_string(),
            id: "model-x".to_string(),
            name: "Model X".to_string(),
        });

        // Nothing chosen: the model's remembered level applies.
        state
            .settings
            .remember_chosen_thinking("test", "model-x", "low");
        state.current_thinking = None;
        state.resolve_thinking_for_current_model();
        assert_eq!(state.current_thinking.as_deref(), Some("low"));

        // A level the model does not offer is dropped, then the remembered
        // one applies.
        state.current_thinking = Some("not-a-level".to_string());
        state.resolve_thinking_for_current_model();
        assert_eq!(state.current_thinking.as_deref(), Some("low"));

        // No model: nothing to resolve against.
        state.current_model = None;
        state.resolve_thinking_for_current_model();
        assert!(state.thinking_levels.is_empty());
    }

    #[test]
    fn a_handled_slash_command_ends_the_turn_without_an_agent() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.transcript.push_user("/hypa");
        state.transcript.push_warmup("GLM is starting up…");

        // pi answers a slash command with `handled`: no agent turn follows,
        // so no agent event will ever clear the turn — the response must.
        state.handle_response(
            "prompt",
            true,
            None,
            Some(&serde_json::json!({ "disposition": "handled" })),
        );
        assert!(!state.busy);
        assert!(
            !state
                .transcript
                .rows()
                .iter()
                .any(|row| matches!(row, crate::transcript::Row::Warmup { .. })),
            "the warmup line must not outlive the command"
        );

        // A normal prompt's preflight (`started`) leaves the turn running.
        state.busy = true;
        state.transcript.push_warmup("GLM is starting up…");
        state.handle_response(
            "prompt",
            true,
            None,
            Some(&serde_json::json!({ "disposition": "started" })),
        );
        assert!(state.busy);
        assert!(
            state
                .transcript
                .rows()
                .iter()
                .any(|row| matches!(row, crate::transcript::Row::Warmup { .. })),
            "a real turn keeps waiting for its output"
        );
    }

    #[test]
    fn get_commands_populates_the_menu_from_pi() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.handle_response(
            "get_commands",
            true,
            None,
            Some(&serde_json::json!({
                "commands": [
                    {"name": "hypa", "description": "Show diagnostics", "source": "extension"},
                    {"name": "skill:research", "description": "Research a topic", "source": "skill"},
                    {"name": "", "description": "skipped: no name", "source": "extension"}
                ]
            })),
        );
        assert_eq!(state.commands.len(), 2);
        assert_eq!(state.commands[0].name, "hypa");
        assert_eq!(state.commands[0].source, "extension");
        assert_eq!(state.commands[1].name, "skill:research");

        // A failed fetch keeps the last good list rather than blanking it.
        state.handle_response("get_commands", false, Some("spawn failed"), None);
        assert_eq!(state.commands.len(), 2);
    }

    #[test]
    fn the_settings_default_thinking_level_fills_the_gap() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.current_model = Some(ModelInfo {
            provider: "test".to_string(),
            id: "model-x".to_string(),
            name: "Model X".to_string(),
        });
        state.settings.default_thinking = Some("low".to_string());

        // Nothing chosen for this model: the settings default applies.
        state.current_thinking = None;
        state.restore_model_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("low"));

        // The model's own remembered choice outranks it.
        state
            .settings
            .remember_chosen_thinking("test", "model-x", "high");
        state.current_thinking = None;
        state.restore_model_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("high"));

        // Known levels that do not include the default: skipped, never
        // forced onto a model that does not offer it.
        state.settings.chosen_thinking.clear();
        state.thinking_levels = vec!["off".to_string(), "medium".to_string()];
        state.current_thinking = None;
        state.restore_model_thinking();
        assert_eq!(state.current_thinking, None);

        // Levels not fetched yet: applied as-is — the honest-unavailable
        // rule in reverse, and pi's own default still wins later when
        // nothing at all was ever chosen.
        state.thinking_levels.clear();
        state.current_thinking = None;
        state.restore_model_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("low"));

        // An explicit level in place is never overwritten.
        state.current_thinking = Some("medium".to_string());
        state.restore_model_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("medium"));
    }

    #[test]
    fn a_model_remembers_the_last_chosen_thinking_level() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let model = ModelInfo {
            provider: "opencode-go".to_string(),
            id: "glm-x".to_string(),
            name: "GLM X".to_string(),
        };
        state.current_model = Some(model);

        // Choosing a level is remembered against the model…
        state.choose_thinking("low");
        assert_eq!(
            state.settings.chosen_thinking_for("opencode-go", "glm-x"),
            Some("low".to_string())
        );

        // …so a chat with no memory of its own starts from it.
        state.current_thinking = None;
        state.restore_model_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("low"));

        // An explicit level already in place is never overwritten.
        state.current_thinking = Some("high".to_string());
        state.restore_model_thinking();
        assert_eq!(state.current_thinking.as_deref(), Some("high"));

        // Without a model there is nothing to remember for.
        state.current_model = None;
        state.current_thinking = None;
        state.restore_model_thinking();
        assert_eq!(state.current_thinking, None);
    }

    #[test]
    fn pi_reported_level_never_clobbers_an_explicit_choice() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));

        // Nothing chosen: pi's own default is adopted — it is what the next
        // turn will use.
        state.apply_state(&serde_json::json!({ "thinkingLevel": "medium" }));
        assert_eq!(state.current_thinking.as_deref(), Some("medium"));

        // A chosen (or restored) level wins over the report.
        state.current_thinking = Some("high".to_string());
        state.apply_state(&serde_json::json!({ "thinkingLevel": "medium" }));
        assert_eq!(state.current_thinking.as_deref(), Some("high"));
    }

    #[test]
    fn the_model_picker_needs_a_runtime_or_a_cached_catalog() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.status = Status::Idle;
        state.models = Vec::new();
        assert!(
            !state.can_pick_model(),
            "no runtime and no catalog: nothing to pick from"
        );

        // The cached models.json alone is enough to pick before any chat.
        state.models = vec![ModelInfo {
            provider: "opencode-go".to_string(),
            id: "kimi-k2".to_string(),
            name: "Kimi K2".to_string(),
        }];
        assert!(state.can_pick_model());

        // So is a live chat, even before its catalog arrives.
        state.models = Vec::new();
        state.status = Status::Ready;
        assert!(state.can_pick_model());
    }

    #[test]
    fn the_visible_model_list_hides_only_what_the_plan_cannot_reach() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.models_cache = vec![
            ModelInfo {
                provider: "command-code".to_string(),
                id: "never-catalogued".to_string(),
                name: "never-catalogued".to_string(),
            },
            ModelInfo {
                provider: "opencode-go".to_string(),
                id: "kimi-k2".to_string(),
                name: "Kimi K2".to_string(),
            },
        ];

        // A Command Code model the catalog does not list cannot be judged, so
        // it stays; another provider's model is never touched.
        state.settings.command_code_plan = "individual-go".to_string();
        state.refresh_visible_models();
        let visible: Vec<&str> = state.models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(visible, vec!["never-catalogued", "kimi-k2"]);

        // An unknown plan excludes nothing at all.
        state.settings.command_code_plan = "individual-nonsense".to_string();
        state.refresh_visible_models();
        assert_eq!(state.models, state.models_cache);

        // Switching plans re-filters the cached list.
        state.set_command_code_plan("individual-go");
        assert_eq!(state.settings.command_code_plan, "individual-go");
        assert_eq!(state.models, state.models_cache);
    }

    #[test]
    fn the_status_line_mirrors_pis_footer() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));

        // No extension reports a status: the line is just the sandbox state.
        assert_eq!(state.status_line(), Some("Nono: Off".to_string()));

        // Statuses arrive keyed — pi's footer keys them in order on one line,
        // and the DeepSeek-style colour codes are dropped for painting.
        state.handle_rpc(RpcMessage::Record(json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": "ollama-usage",
            "statusText": "Usage 🦙 Monthly 10% 20d"
        })));
        state.handle_rpc(RpcMessage::Record(json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": "tps",
            "statusText": "\u{1b}[32mTPS: 12\u{1b}[0m"
        })));
        assert_eq!(
            state.status_line(),
            Some("Nono: Off Usage 🦙 Monthly 10% 20d TPS: 12".to_string())
        );

        // A null text clears one key and leaves the others alone.
        state.handle_rpc(RpcMessage::Record(json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": "ollama-usage",
            "statusText": null
        })));
        assert_eq!(state.status_line(), Some("Nono: Off TPS: 12".to_string()));
    }

    #[test]
    fn the_nono_extension_status_reads_as_nono_on_or_off() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));

        // The extension reports only inside a sandbox, as \"nono sandbox\";
        // painting shows the normalised label instead of that wording.
        state.handle_rpc(RpcMessage::Record(json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": "nono",
            "statusText": "nono sandbox"
        })));
        assert_eq!(state.status_line(), Some("Nono: On".to_string()));

        // Clearing the key (a chat no longer reporting it) falls back to Off.
        state.handle_rpc(RpcMessage::Record(json!({
            "type": "extension_ui_request",
            "method": "setStatus",
            "statusKey": "nono",
            "statusText": null
        })));
        assert_eq!(state.status_line(), Some("Nono: Off".to_string()));
    }

    #[test]
    fn pi_extension_statuses_never_paint_a_command_code_chat() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let report = |state: &mut AppState, key: &str, text: &str| {
            state.handle_rpc(RpcMessage::Record(json!({
                "type": "extension_ui_request",
                "method": "setStatus",
                "statusKey": key,
                "statusText": text
            })));
        };

        // A pi chat shows its extensions' line.
        report(&mut state, "ollama-usage", "Usage 🦙 Monthly 10% 20d");
        assert_eq!(
            state.status_line(),
            Some("Nono: Off Usage 🦙 Monthly 10% 20d".to_string())
        );

        // Binding the chat to Command Code clears the pi line, and the pi
        // child that still runs for the catalog cannot repaint it: its
        // OpenCode slice is not Command Code usage.
        state.bind_command_code();
        assert_eq!(state.backend, Backend::CommandCode);
        assert_eq!(state.status_line(), None);
        report(&mut state, "opencode-go", "[OC] 5h 42%");
        assert_eq!(state.status_line(), None);

        // Back on pi the slice was dropped, not stored for later: only the
        // sandbox state remains.
        state.backend = Backend::Pi;
        assert_eq!(state.status_line(), Some("Nono: Off".to_string()));

        // A new chat pointed at a Command Code model is pending that backend
        // until its first prompt binds it — the slice stays out there too.
        state.current_model = Some(command_code::model_for("deepseek/deepseek-v4.1-flash"));
        report(&mut state, "opencode-go", "[OC] 5h 42%");
        assert_eq!(state.status_line(), None);
        state.current_model = Some(ModelInfo {
            provider: "ollama".to_string(),
            id: "llama3".to_string(),
            name: "Llama 3".to_string(),
        });
        assert_eq!(
            state.status_line(),
            Some("Nono: Off".to_string()),
            "the pending-era report was dropped"
        );

        // Pi reports still land once the chat is pi's again.
        report(&mut state, "ollama-usage", "Usage 🦙 Monthly 10% 20d");
        assert_eq!(
            state.status_line(),
            Some("Nono: Off Usage 🦙 Monthly 10% 20d".to_string())
        );

        // Switching folders starts no chat, so nothing may carry over.
        state
            .enter_project(Path::new("/tmp"), false)
            .expect("enter project");
        assert_eq!(state.status_line(), Some("Nono: Off".to_string()));
        assert!(state.extension_statuses.is_empty());
    }

    #[test]
    fn status_text_is_cleaned_for_painting() {
        // Colour codes drop; line breaks and tabs become spaces; runs of
        // spaces collapse; the ends trim.
        assert_eq!(clean_status_text("\u{1b}[32m$9.99\u{1b}[0m"), "$9.99");
        assert_eq!(clean_status_text("a\r\nb\tc"), "a b c");
        assert_eq!(clean_status_text("  many   spaces  "), "many spaces");
        assert_eq!(clean_status_text("trailing \u{1b}"), "trailing");
        assert_eq!(clean_status_text(""), "");
    }

    #[test]
    fn dispatching_a_prompt_arms_a_session_scan() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        state.sessions_dirty = false;

        state.dispatch_prompt("hello there", &[]).expect("dispatch");

        assert!(
            state.sessions_dirty,
            "pi creates the file on prompt accept; the scan must be armed for it"
        );
    }

    #[test]
    fn the_live_session_row_rule_arms_only_while_the_row_is_unseen() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.current_project = Some(PathBuf::from("/tmp"));
        state.session_file = Some(PathBuf::from("/tmp/new.jsonl"));

        // No groups yet: the sidebar cannot show it.
        assert!(state.live_session_row_missing());

        // Once a scan carries the row, it is not missing.
        state.groups.push(ProjectGroup {
            path: PathBuf::from("/tmp"),
            name: "tmp".to_string(),
            sessions: vec![crate::sessions::SessionMeta {
                file: PathBuf::from("/tmp/new.jsonl"),
                id: "new".to_string(),
                cwd: PathBuf::from("/tmp"),
                name: None,
                first_message: None,
                updated: std::time::SystemTime::now(),
                backend: crate::sessions::Backend::Pi,
                model: None,
            }],
        });
        assert!(!state.live_session_row_missing());

        // Idle: no turn is waiting on a row, so the rule is not armed.
        state.busy = false;
        assert!(!state.live_session_row_missing());

        // A hidden project has no row by design, so it is never armed.
        state.busy = true;
        state.settings.hide_project(Path::new("/tmp"));
        assert!(!state.live_session_row_missing());
    }

    #[test]
    fn a_hidden_live_session_is_never_missing_its_row() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.session_file = Some(PathBuf::from("/tmp/hidden.jsonl"));

        // Hidden by design: no row will appear, so the scan must not spin
        // for the whole turn.
        state.settings.hide_session(Path::new("/tmp/hidden.jsonl"));
        assert!(!state.live_session_row_missing());

        // Shown again and still outside the groups: armed as usual.
        state.settings.hidden_sessions.clear();
        assert!(state.live_session_row_missing());
    }

    #[test]
    fn a_running_command_code_turn_adopts_its_session_file_early() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.backend = Backend::CommandCode;
        state.current_project = Some(PathBuf::from("/tmp"));
        let started = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        state.cc_turn_started = Some(started);

        let row = |file: &str, backend: Backend, updated: std::time::SystemTime| ProjectGroup {
            path: PathBuf::from("/tmp"),
            name: "tmp".to_string(),
            sessions: vec![crate::sessions::SessionMeta {
                file: PathBuf::from(file),
                id: file.trim_end_matches(".jsonl").to_string(),
                cwd: PathBuf::from("/tmp"),
                name: None,
                first_message: None,
                updated,
                backend,
                model: None,
            }],
        };
        let before_turn = started - std::time::Duration::from_secs(60);
        // An old CC chat, a pi row written during our turn, and our own file.
        state.groups = vec![
            row("/tmp/old.jsonl", Backend::CommandCode, before_turn),
            row("/tmp/pi.jsonl", Backend::Pi, started),
        ];
        state
            .groups
            .push(row("/tmp/ours.jsonl", Backend::CommandCode, started));

        state.adopt_live_command_code_file();
        assert_eq!(
            state.session_file.as_deref(),
            Some(Path::new("/tmp/ours.jsonl")),
            "only a CC row written during this turn may be adopted"
        );
        assert_eq!(state.cc_session_id.as_deref(), Some("ours"));

        // Already attached: adoption never hijacks a known session.
        state.session_file = Some(PathBuf::from("/tmp/known.jsonl"));
        state.adopt_live_command_code_file();
        assert_eq!(
            state.session_file.as_deref(),
            Some(Path::new("/tmp/known.jsonl"))
        );

        // Idle or on another backend there is nothing to adopt.
        state.session_file = None;
        state.busy = false;
        state.adopt_live_command_code_file();
        assert!(state.session_file.is_none());
    }

    #[test]
    fn an_export_captures_get_messages_without_hydrating() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
        state.transcript.push_user("already here");

        let receiver = state.begin_export_capture();
        let id = state.in_flight.clone().expect("the request went out");
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": id,
            "type": "response",
            "command": "get_messages",
            "success": true,
            "data": { "messages": [ { "role": "user", "content": "from the export" } ] }
        })));

        let messages = receiver.try_recv().expect("the messages were forwarded");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        // The transcript was NOT hydrated: exporting mid-turn must not drop
        // the warmup line or the echo guard.
        assert_eq!(
            state.transcript.rows().len(),
            1,
            "{:?}",
            state.transcript.rows()
        );
        assert!(state.in_flight.is_none());
        assert!(state.export_capture.is_none());

        state.cancel_export_capture();
        assert!(state.export_capture.is_none());
    }

    #[test]
    fn a_command_code_chat_refuses_pi_turn_commands() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.backend = Backend::CommandCode;

        // In Command Code mode pi only serves the model list; steering, the
        // queue and its clear are pi-turn commands and must not go to it.
        let steer = state
            .steer("laterally")
            .expect_err("steering must be refused");
        assert!(steer.contains("Steering"), "{steer}");
        assert!(state.follow_up("queued").is_err());
        assert!(state.clear_queue().is_err());
        assert!(state.queue.is_empty(), "nothing may reach the queue");
    }

    #[test]
    fn entering_a_project_resets_the_session_scoped_state() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.context_tokens = Some(12_345);
        state.context_window = Some(200_000);
        state.stream_started = Some(std::time::Instant::now());
        state.busy = true;

        state
            .enter_project(Path::new("/tmp"), false)
            .expect("enter the project");

        // The gauge and the stream timer belong to the chat that was showing;
        // nothing of it may linger on the empty project view.
        assert_eq!(state.context_tokens, None);
        assert_eq!(state.context_window, None);
        assert_eq!(state.stream_started, None);
        assert!(!state.busy);
        assert!(!state.has_pending_prompt());
    }

    #[test]
    fn a_reopened_session_seeds_the_gauge_from_its_last_reading() {
        let mut settings = Settings::default();
        settings.note_usage(Path::new("/tmp/session.jsonl"), 94_800, 1_000_000);
        let mut state = AppState::new(settings, PathBuf::from("/nonexistent/sessions"));
        state.backend = Backend::Pi;
        state.session_file = Some(PathBuf::from("/tmp/session.jsonl"));
        state.context_tokens = None;
        state.context_window = None;

        state.seed_remembered_usage();

        assert_eq!(state.context_tokens, Some(94_800));
        assert_eq!(state.context_window, Some(1_000_000));
    }

    #[test]
    fn a_command_code_chat_draws_no_gauge_even_with_a_reading() {
        let mut settings = Settings::default();
        settings.note_usage(Path::new("/tmp/session.jsonl"), 94_800, 1_000_000);
        let mut state = AppState::new(settings, PathBuf::from("/nonexistent/sessions"));
        state.backend = Backend::CommandCode;
        state.session_file = Some(PathBuf::from("/tmp/session.jsonl"));

        state.seed_remembered_usage();

        assert_eq!(state.context_tokens, None);
        assert_eq!(state.context_window, None);
    }

    #[test]
    fn session_stats_fill_the_context_gauge() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "get_session_stats",
            "success": true,
            "data": {
                "contextUsage": { "tokens": 94800, "contextWindow": 1000000, "percent": 9.5 }
            }
        })));
        assert_eq!(state.context_tokens, Some(94_800));
        assert_eq!(state.context_window, Some(1_000_000));
    }

    /// The viewed-mark write is throttled: a mark always lands in memory
    /// at once, but persisting it waits out the interval, so a streamed
    /// turn's per-batch marks cannot rewrite settings.json every batch.
    /// (The audit's write-amplification finding.)
    #[test]
    fn viewed_marks_persist_at_most_once_per_interval() {
        const INTERVAL: u64 = VIEWED_SAVE_INTERVAL_MS;
        let file = PathBuf::from("/tmp/pie-crust-throttled-viewed.jsonl");
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.groups = vec![crate::sessions::ProjectGroup {
            path: PathBuf::from("/tmp"),
            name: "tmp".to_string(),
            sessions: vec![crate::sessions::SessionMeta {
                file: file.clone(),
                id: "throttled".to_string(),
                cwd: PathBuf::from("/tmp"),
                name: None,
                first_message: None,
                updated: std::time::SystemTime::now(),
                backend: Backend::Pi,
                model: None,
            }],
        }];
        // First mark: lands in memory and persists (the floor is epoch 0).
        state.mark_viewed(&file);
        let first = state.last_viewed_ms(&file).expect("watermark");
        assert_eq!(state.viewed_saved_ms, first);
        // A mark a millisecond later: in memory, but the write is deferred
        // — the saved stamp does not move.
        state.mark_viewed_at_stamp(&file, first + 1);
        assert_eq!(state.viewed_saved_ms, first, "inside the window: no write");
        assert_eq!(state.last_viewed_ms(&file), Some(first + 1));
        // The same mark stamped past the window persists again.
        state.mark_viewed_at_stamp(&file, first + INTERVAL);
        assert_eq!(state.viewed_saved_ms, first + INTERVAL);
        assert_eq!(state.last_viewed_ms(&file), Some(first + INTERVAL));
        // A stale mark changes nothing, persisted or not.
        state.mark_viewed_at_stamp(&file, first);
        assert_eq!(state.viewed_saved_ms, first + INTERVAL);
        assert_eq!(state.last_viewed_ms(&file), Some(first + INTERVAL));
    }

    #[test]
    fn a_rejected_prompt_ends_the_busy_state() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        state.busy = true;
        state.handle_rpc(RpcMessage::Record(serde_json::json!({
            "id": "ui-1",
            "type": "response",
            "command": "prompt",
            "success": false,
            "error": "no model"
        })));
        assert!(!state.busy);
        assert_eq!(state.transcript.rows().len(), 1);
    }

    fn fake_pi(state: &mut AppState) {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);
        let (process, _receiver) = crate::rpc::PiProcess::spawn(command).expect("start fake pi");
        state.process = Some(process);
    }

    fn rewind_test_messages() -> Vec<Value> {
        vec![
            json!({ "role": "user", "content": "first prompt" }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }),
            json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "edit me" },
                    { "type": "image", "mimeType": "image/png" },
                ]
            }),
        ]
    }

    #[test]
    fn pick_fork_entry_matches_by_position_and_corroborates_text() {
        let messages = vec![
            ForkMessage {
                entry_id: "e1".into(),
                text: "first".into(),
            },
            ForkMessage {
                entry_id: "e2".into(),
                text: "repeat".into(),
            },
            ForkMessage {
                entry_id: "e3".into(),
                text: "repeat".into(),
            },
            ForkMessage {
                entry_id: "e4".into(),
                text: "last".into(),
            },
        ];
        assert_eq!(
            pick_fork_entry(&messages, 0, "last").unwrap().entry_id,
            "e4"
        );
        // Duplicate prompts resolve by position, not by text.
        assert_eq!(
            pick_fork_entry(&messages, 1, "repeat").unwrap().entry_id,
            "e3"
        );
        assert_eq!(
            pick_fork_entry(&messages, 2, "repeat").unwrap().entry_id,
            "e2"
        );
        assert_eq!(pick_fork_entry(&messages, 9, "first"), None);
        // A dropped entry leaves the position off; the matching text wins.
        let dropped = vec![
            ForkMessage {
                entry_id: "e1".into(),
                text: "first".into(),
            },
            ForkMessage {
                entry_id: "e2".into(),
                text: "second".into(),
            },
        ];
        assert_eq!(
            pick_fork_entry(&dropped, 1, "first").unwrap().entry_id,
            "e1"
        );
    }

    #[test]
    fn rewind_availability_checks_backend_state_and_stored_prompts() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        fake_pi(&mut state);
        let messages = vec![
            json!({ "role": "user", "content": "first" }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "ok" }] }),
            json!({ "role": "user", "content": [ { "type": "image", "mimeType": "image/png" } ] }),
            json!({ "role": "user", "content": "last" }),
        ];
        state.transcript = Transcript::hydrate(&messages);
        state.transcript.push_user("optimistic");
        // Rows: 0 user first, 1 assistant, 2 image-only prompt, 3 user last,
        // 4 the optimistic prompt pi has not stored yet.
        assert_eq!(state.rewind_availability(0), RewindAvailability::Ready);
        assert_eq!(state.rewind_availability(3), RewindAvailability::Ready);
        assert_eq!(
            state.rewind_availability(4),
            RewindAvailability::Unavailable,
            "the optimistic row of a just-sent prompt has no action"
        );
        assert_eq!(
            state.rewind_availability(2),
            RewindAvailability::Disabled("This prompt has no text to edit")
        );
        assert_eq!(
            state.rewind_availability(1),
            RewindAvailability::Unavailable,
            "an assistant row is not a prompt"
        );

        state.busy = true;
        assert_eq!(
            state.rewind_availability(0),
            RewindAvailability::Disabled("Stop the turn first")
        );
        state.busy = false;

        state.backend = Backend::CommandCode;
        assert_eq!(
            state.rewind_availability(0),
            RewindAvailability::Disabled("Command Code sessions cannot rewind")
        );
        state.backend = Backend::Pi;

        state.compacting = true;
        assert_eq!(
            state.rewind_availability(0),
            RewindAvailability::Disabled("Stop the turn first")
        );
        state.compacting = false;

        state.loading_history = true;
        assert_eq!(
            state.rewind_availability(0),
            RewindAvailability::Disabled("Wait for the chat to finish loading")
        );
        state.loading_history = false;

        state.process = None;
        assert_eq!(
            state.rewind_availability(0),
            RewindAvailability::Disabled("pi is not running")
        );
    }

    #[test]
    fn a_fork_adopts_the_new_session_file_its_tab_and_draft() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        fake_pi(&mut state);
        state.transcript = Transcript::hydrate(&rewind_test_messages());
        let old_file = PathBuf::from("/tmp/pie-crust-fork-old.jsonl");
        state.session_file = Some(old_file.clone());
        state.selected_session = Some(old_file.clone());
        state.touch_tab(Some(old_file.clone()));
        state.session_name = Some("Old name".to_string());
        state.context_tokens = Some(123);
        state.context_window = Some(456);
        state.queue_steering = vec!["steer".to_string()];
        state.queue_follow_up = vec!["later".to_string()];

        // Row 2 is the stored prompt "edit me" with an image attachment; no
        // newer text-bearing prompt follows it.
        state.begin_rewind(2).expect("the rewind starts");
        assert_eq!(
            state.rewind,
            Some(RewindState::Resolving {
                offset_from_newest: 0,
                expected_text: "edit me".to_string(),
                attachments: true,
            })
        );
        assert!(
            state
                .send_prompt_with("typed during the rewind", &[])
                .is_err(),
            "sending is blocked while the rewind resolves"
        );

        let id = state.in_flight.clone().expect("get_fork_messages was sent");
        state.handle_rpc(RpcMessage::Record(json!({
            "id": id,
            "type": "response",
            "command": "get_fork_messages",
            "success": true,
            "data": { "messages": [
                { "entryId": "e1", "text": "first prompt" },
                { "entryId": "e2", "text": "edit me" },
            ] }
        })));
        assert_eq!(
            state.rewind,
            Some(RewindState::Forking { attachments: true })
        );

        let fork_id = state.in_flight.clone().expect("fork was sent");
        state.handle_rpc(RpcMessage::Record(json!({
            "id": fork_id,
            "type": "response",
            "command": "fork",
            "success": true,
            "data": { "text": "edit me", "cancelled": false }
        })));
        assert!(state.rewind.is_none());
        assert!(state.preview_tail.is_none());
        assert!(state.queue_steering.is_empty() && state.queue_follow_up.is_empty());
        assert!(state.session_name.is_none());
        assert!(state.context_tokens.is_none() && state.context_window.is_none());
        assert_eq!(state.rewind_draft.as_deref(), Some("edit me"));
        let state_id = state.in_flight.clone().expect("get_state was sent");
        assert_eq!(state.queue.len(), 2, "get_messages and stats wait");

        let new_file = PathBuf::from("/tmp/pie-crust-fork-new.jsonl");
        state.handle_rpc(RpcMessage::Record(json!({
            "id": state_id,
            "type": "response",
            "command": "get_state",
            "success": true,
            "data": {
                "sessionFile": new_file.display().to_string(),
                "sessionName": null,
                "isStreaming": false,
            }
        })));
        assert_eq!(state.session_file, Some(new_file.clone()));
        assert_eq!(state.selected_session, Some(new_file.clone()));
        assert!(
            state
                .open_tabs
                .iter()
                .any(|tab| tab.file.as_ref() == Some(&new_file)),
            "the chat's tab follows it to the fork"
        );
        assert_eq!(state.draft_text, "edit me");
        assert_eq!(
            state.settings.draft_for(&new_file).map(str::to_string),
            Some("edit me".to_string())
        );
        assert!(state.take_draft_reloaded());
        assert!(!state.take_draft_reloaded());

        let messages_id = state.in_flight.clone().expect("get_messages was sent");
        state.handle_rpc(RpcMessage::Record(json!({
            "id": messages_id,
            "type": "response",
            "command": "get_messages",
            "success": true,
            "data": { "messages": [
                { "role": "user", "content": "first prompt" },
                { "role": "assistant", "content": [{ "type": "text", "text": "ok" }] },
            ] }
        })));
        assert_eq!(
            state.transcript.rows().len(),
            3,
            "the rewind history is two rows plus the attachments notice"
        );
        assert!(
            state.transcript.rows().iter().any(|row| matches!(
                row,
                Row::Notice { text, .. } if text.contains("Attachments")
            )),
            "the attachments notice survives the hydration"
        );
        assert!(state.rewind_notice.is_none());
        assert!(state.in_flight.is_some(), "get_session_stats went out");
    }

    #[test]
    fn a_cancelled_fork_changes_nothing() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        fake_pi(&mut state);
        state.transcript = Transcript::hydrate(&[json!({ "role": "user", "content": "one" })]);
        let old_file = PathBuf::from("/tmp/pie-crust-fork-cancelled.jsonl");
        state.session_file = Some(old_file.clone());
        state.begin_rewind(0).expect("rewind starts");
        let id = state.in_flight.clone().expect("get_fork_messages sent");
        state.handle_rpc(RpcMessage::Record(json!({
            "id": id,
            "type": "response",
            "command": "get_fork_messages",
            "success": true,
            "data": { "messages": [{ "entryId": "e1", "text": "one" }] }
        })));
        let fork_id = state.in_flight.clone().expect("fork sent");
        state.handle_rpc(RpcMessage::Record(json!({
            "id": fork_id,
            "type": "response",
            "command": "fork",
            "success": true,
            "data": { "text": "one", "cancelled": true }
        })));
        assert!(state.rewind.is_none());
        assert_eq!(state.session_file, Some(old_file));
        assert!(state.in_flight.is_none(), "no follow-up requests went out");
        assert!(state.transcript.rows().iter().any(|row| matches!(
            row,
            Row::Notice { text, .. } if text == "Fork cancelled by an extension"
        )));
        assert_eq!(state.transcript.rows().len(), 2, "the prompt row stays");
    }

    #[test]
    fn a_failed_rewind_clears_its_state_and_reports() {
        let mut state = AppState::new(Settings::default(), PathBuf::from("/nonexistent/sessions"));
        for (command, rewind) in [
            (
                "get_fork_messages",
                RewindState::Resolving {
                    offset_from_newest: 0,
                    expected_text: "one".to_string(),
                    attachments: false,
                },
            ),
            ("fork", RewindState::Forking { attachments: false }),
        ] {
            state.rewind = Some(rewind);
            state.handle_response(command, false, Some("boom"), None);
            assert!(
                state.rewind.is_none(),
                "{command} failure clears the rewind"
            );
            assert!(state.transcript.rows().iter().any(|row| matches!(
                row,
                Row::Notice { tone: Tone::Error, text } if text.contains("failed")
            )));
        }
    }
}
