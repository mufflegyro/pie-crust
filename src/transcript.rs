//! Transcript rows: user prompts, completed assistant Markdown, tool activity,
//! and quiet system notices.
//!
//! History opens on the newest 250 messages and reveals older ones on
//! demand (PiChamber's fold, adapted: pi has no paged endpoint, so the
//! older window is re-read from the session file). Markdown is parsed
//! when a message completes and, while it streams, per flush —
//! throttled once the reply is long enough for a full re-parse per
//! flush to add up; hydrated rows parse lazily on first render.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::protocol::Record;
use crate::sessions::{message_text, message_text_blocks};
use gpui_kit::markdown;

pub use gpui_kit::transcript::{Row, Tone, ToolStatus, is_bash, tool_detail, visible_output};

/// History kept when a session is reopened; older messages reveal in
/// batches of this many (PiChamber's fold shape, this app's scale).
pub const HISTORY_MESSAGES: usize = 250;

/// Replies up to this size re-parse on every stream flush (~45 ms), which is
/// imperceptible; longer ones re-parse at most this often while streaming.
const STREAM_PARSE_INLINE: usize = 16 * 1024;
const STREAM_PARSE_INTERVAL: Duration = Duration::from_millis(120);

/// A running command's raw output is kept to its newest lines and bytes: the
/// live view only shows the newest twenty, and `ToolEnded` replaces the whole
/// value with the event's own output.
const STREAM_OUTPUT_LINES: usize = 400;
const STREAM_OUTPUT_BYTES: usize = 64 * 1024;

/// Rows in stream order, plus the row that streamed deltas currently extend.
#[derive(Default)]
pub struct Transcript {
    rows: Vec<Row>,
    /// How many stored messages this transcript's rows were hydrated
    /// from, and how many the file holds in total when known. The
    /// older-history gate shows while `shown < total`.
    history_shown: usize,
    /// The row index where stored history ends and live rows begin,
    /// recorded at hydrate time. NOT `history_shown`: messages and rows
    /// diverge both ways (thinking/tool rows make rows > messages;
    /// toolResult messages add none), and slicing rows by the message
    /// count carried stored rows into the live tail or lost it
    /// entirely (follow-up, 2026-12-15).
    stored_rows: usize,
    history_total: Option<usize>,
    streaming: Option<usize>,
    /// When the streaming assistant row last re-parsed its Markdown.
    last_parse: Option<Instant>,
    /// When the running turn was dispatched, for the footer's `took:` figure.
    /// Stamped onto the closing reply at settle, then cleared.
    turn_started: Option<Instant>,
    /// Bumped whenever the rows change. The host pins the scroll only when this
    /// moved: a record that adds nothing (an extension's status line, a queue
    /// update) must not drag the reader back to the bottom.
    revision: u64,
}

/// Whether a record changes the transcript's rows, and so whether the view
/// still needs to follow the newest one.
///
/// The pins that keep a live turn visible are driven by this rather than by "did
/// any record arrive". An extension's status line arrives constantly while the
/// extension starts up, and pinning on those meant a burst of status updates
/// could hold the transcript at the bottom against the reader's scroll.
fn affects_rows(record: &Record) -> bool {
    matches!(
        record,
        Record::AssistantStarted
            | Record::AssistantDelta(_)
            | Record::ThinkingDelta(_)
            | Record::AssistantEnded { .. }
            | Record::ToolStarted { .. }
            | Record::ToolEnded { .. }
            | Record::BashDelta { .. }
            | Record::AutoRetryStarted { .. }
            | Record::AutoRetryEnded { .. }
            | Record::CompactionStarted
            | Record::CompactionEnded { .. }
            | Record::Settled { .. }
            | Record::UserMessage { .. }
            | Record::Notice { .. }
    )
}

impl Transcript {
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Stored messages currently hydrated into rows.
    pub fn history_shown(&self) -> usize {
        self.history_shown
    }

    /// Stored messages in the full history, when the loader counted
    /// them (the file tail can lie: a capped preview knows only that
    /// more exists, reported as `shown + 1`).
    pub fn history_total(&self) -> Option<usize> {
        self.history_total
    }

    /// Whether older messages exist beyond the hydrated window.
    pub fn has_older_history(&self) -> bool {
        self.history_total
            .is_some_and(|total| total > self.history_shown)
    }

    /// Records the full-history count beside the hydrated window.
    /// A count at or below the window clears the gate.
    pub fn note_history_total(&mut self, total: usize) {
        self.history_total = Some(total);
    }

    /// Replaces the rows with a wider hydration of the same history
    /// (the older-history reveal): the window grows, the gate follows.
    /// Streaming state does not survive a reveal — it is only offered
    /// while a turn is idle.
    pub fn reveal_history(&mut self, mut fresh: Transcript) {
        fresh.revision = self.revision.wrapping_add(1);
        *self = fresh;
    }

    /// The live turn's rows in `self` that a fresh hydration of the
    /// stored history cannot know about: the optimistic user row, the
    /// warmup line, notices, and any streamed or tool rows past the
    /// last stored row. Returned in order, for [`Self::carry_live_tail`].
    /// Empty when no turn is live (nothing past the stored history).
    /// The boundary is `stored_rows`, recorded in rows at hydrate time.
    pub fn live_tail(&self) -> Vec<Row> {
        if self.stored_rows >= self.rows.len() || !self.turn_live() {
            return Vec::new();
        }
        self.rows[self.stored_rows..].to_vec()
    }

    /// Whether a turn is live in this transcript: the turn clock is
    /// armed, or a streaming row is open. The gate whose absence let a
    /// late `get_messages` answer discard a running turn's rows.
    pub fn turn_live(&self) -> bool {
        self.turn_started.is_some() || self.streaming.is_some()
    }

    /// The running turn's clock, stamped by `begin_turn` at dispatch.
    pub fn turn_started(&self) -> Option<Instant> {
        self.turn_started
    }

    /// Appends the previous transcript's live tail (see
    /// [`Self::live_tail`]) after a fresh hydration has replaced the
    /// rows, restoring the turn clock and the streaming row index.
    /// The tail's own rows keep their identity — pi's echo of the
    /// optimistic prompt still recognises the carried user row, so no
    /// duplicate bubble lands when the echo arrives. When the fresh
    /// history already ends with the same user row (the prompt reached
    /// the stored file before the answer), the duplicate is dropped and
    /// only the rows after it carry over.
    pub fn carry_live_tail(&mut self, previous: &Transcript) {
        let tail = previous.live_tail();
        if tail.is_empty() {
            return;
        }
        let skip = match (&tail[0], self.rows.last()) {
            (Row::User { text, .. }, Some(Row::User { text: last, .. })) if text == last => 1,
            _ => 0,
        };
        let carried_from = self.rows.len();
        self.rows.extend(tail.iter().skip(skip).cloned());
        self.turn_started = previous.turn_started();
        if let Some(streaming) = previous.streaming {
            // The tail began at `stored_rows` in the old rows; the
            // streaming row's offset into the tail shifts by the number
            // of rows actually carried (a skipped duplicate counts 0).
            let offset = streaming
                .saturating_sub(previous.stored_rows)
                .saturating_sub(skip);
            self.streaming = Some(carried_from + offset);
        }
        // The fresh hydration's own stored boundary stands; the carried
        // rows are live, past it, exactly as they were in `previous`.
        debug_assert!(self.stored_rows <= carried_from);
        self.revision = previous.revision.wrapping_add(1);
    }

    /// Changes only when the transcript's content changes.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Whether the chat has had a user or assistant turn. Notices and tool
    /// rows alone mean it is still a new chat: the adapter may take it over.
    pub fn has_conversation(&self) -> bool {
        self.rows
            .iter()
            .any(|row| matches!(row, Row::User { .. } | Row::Assistant { .. }))
    }

    pub fn push_user(&mut self, text: impl Into<String>) {
        self.push_user_with_attachments(text, Vec::new());
    }

    /// As `push_user`, carrying the files that rode this prompt so they box
    /// under the bubble even when the text never names them. The row is an
    /// optimistic prompt (not yet stored by pi) until its echo marks it.
    pub fn push_user_with_attachments(
        &mut self,
        text: impl Into<String>,
        attachments: Vec<String>,
    ) {
        self.rows.push(Row::User {
            text: text.into(),
            attachments,
            persisted: false,
        });
    }

    /// A prompt pi has already stored: a hydrated row, or a steered / queued
    /// message pi echoed into the conversation.
    fn push_stored_user(&mut self, text: impl Into<String>, attachments: Vec<String>) {
        self.rows.push(Row::User {
            text: text.into(),
            attachments,
            persisted: true,
        });
    }

    /// Arms the whole-turn clock the `took:` footer reads. Called when a
    /// prompt is dispatched (both backends); cleared at settle.
    pub fn begin_turn(&mut self) {
        self.turn_started = Some(Instant::now());
    }

    /// Stamps the elapsed whole-turn time onto the newest completed reply —
    /// the row the footer stats attach to — and clears the clock.
    fn stamp_turn_time(&mut self) {
        let Some(started) = self.turn_started.take() else {
            return;
        };
        let elapsed = started.elapsed().as_millis() as u64;
        if let Some(row) = self.rows.iter_mut().rev().find(|row| {
            matches!(row, Row::Assistant { text, streaming: false, .. } if !text.trim().is_empty())
        }) && let Row::Assistant { turn_ms, .. } = row
        {
            *turn_ms = Some(elapsed);
        }
    }

    pub fn notice(&mut self, tone: Tone, text: impl Into<String>) {
        self.rows.push(Row::Notice {
            tone,
            text: text.into(),
        });
    }

    /// Adds the quiet "starting up" line for a just-sent prompt, replacing
    /// any previous one so a retried prompt cannot stack lines.
    pub fn push_warmup(&mut self, text: impl Into<String>) {
        self.clear_warmup();
        self.rows.push(Row::Warmup { text: text.into() });
    }

    /// Removes the warmup line wherever it stands. One line per sent prompt,
    /// gone the moment the turn shows output, fails, or settles.
    pub fn clear_warmup(&mut self) {
        self.rows.retain(|row| !matches!(row, Row::Warmup { .. }));
    }

    /// The most recent user prompt, looking past a trailing warmup line.
    /// pi echoes the prompt back after it is sent; the warmup line sits
    /// between the echo and the original, so the echo check has to look
    /// through it or it would push the prompt a second time.
    pub fn last_user_text(&self) -> Option<&str> {
        let mut rows = self.rows.iter().rev();
        let newest = rows.next()?;
        let candidate = match newest {
            Row::Warmup { .. } => rows.next()?,
            other => other,
        };
        match candidate {
            Row::User { text, .. } => Some(text),
            _ => None,
        }
    }

    /// Applies the renderable part of a record. Command responses stay with the
    /// caller because they also drive the idle/busy state.
    pub fn apply(&mut self, record: Record) {
        // Anything that reaches the rows is content; the caller pins the scroll
        // off this, so it must be incremented for exactly those records.
        if affects_rows(&record) {
            self.revision = self.revision.wrapping_add(1);
        }
        // The warmup line is replaced only by output the view actually
        // renders: the first text token, a tool row (which also brings the
        // activity card), the turn's end or its failure. Reasoning does NOT
        // clear it — turn_view hides reasoning on a tool-less turn, so
        // clearing there would leave a gap with nothing on screen. Responses
        // and queue chatter are not output either.
        if matches!(
            record,
            Record::AssistantDelta(_)
                | Record::ToolStarted { .. }
                | Record::AssistantEnded { .. }
                | Record::Settled { .. }
                | Record::Notice { .. }
        ) {
            self.clear_warmup();
        }
        match record {
            Record::AssistantStarted => {
                // The row is created by the first text delta, so reasoning that
                // arrives first stays above the answer.
                self.finish_streaming();
            }
            Record::AssistantDelta(delta) => {
                let index = self.streaming.unwrap_or_else(|| self.begin_assistant_row());
                self.streaming = Some(index);
                if let Some(Row::Assistant { text, blocks, .. }) = self.rows.get_mut(index) {
                    text.push_str(&delta);
                    // Re-parsing the whole message on every flush (~45 ms) is
                    // quadratic in reply length: keep small replies immediate
                    // and throttle the rest, since the block structure of a
                    // long reply cannot usefully change faster than this.
                    let due = text.len() <= STREAM_PARSE_INLINE
                        || self
                            .last_parse
                            .is_none_or(|at| at.elapsed() >= STREAM_PARSE_INTERVAL);
                    if due {
                        *blocks = markdown::parse(text);
                        if text.len() > STREAM_PARSE_INLINE {
                            self.last_parse = Some(Instant::now());
                        }
                    }
                }
            }
            Record::AssistantEnded {
                text,
                cancelled,
                error,
                output_tokens,
                duration_ms,
                timestamp_ms,
            } => {
                if let Some(index) = self.streaming.take() {
                    if text.trim().is_empty() {
                        self.rows.remove(index);
                    } else if let Some(Row::Assistant {
                        text: row_text,
                        blocks,
                        parsed,
                        streaming,
                        output_tokens: row_output,
                        duration_ms: row_duration,
                        turn_ms: _,
                        timestamp_ms: row_timestamp,
                    }) = self.rows.get_mut(index)
                    {
                        *row_text = text.clone();
                        *blocks = markdown::parse(&text);
                        *parsed = true;
                        *streaming = false;
                        *row_output = output_tokens;
                        *row_duration = duration_ms;
                        *row_timestamp = timestamp_ms;
                    }
                } else if !text.trim().is_empty() {
                    self.rows.push(Row::Assistant {
                        text: text.clone(),
                        blocks: markdown::parse(&text),
                        parsed: true,
                        streaming: false,
                        output_tokens,
                        duration_ms,
                        turn_ms: None,
                        timestamp_ms,
                    });
                }
                if cancelled {
                    self.notice(Tone::Info, "Cancelled");
                }
                if let Some(error) = error {
                    self.notice(Tone::Error, error);
                }
            }
            Record::ThinkingDelta(delta) => {
                if !matches!(self.rows.last(), Some(Row::Thinking { .. })) {
                    self.finish_streaming();
                    self.rows.push(Row::Thinking {
                        text: String::new(),
                    });
                }
                if let Some(Row::Thinking { text }) = self.rows.last_mut() {
                    text.push_str(&delta);
                }
            }
            Record::ToolStarted { id, name, args } => {
                let detail = tool_detail(&args);
                if let Some(Row::Tool {
                    name: row_name,
                    detail: row_detail,
                    status,
                    ..
                }) = self.tool_mut(&id)
                {
                    *row_name = name;
                    if !detail.is_empty() {
                        *row_detail = detail;
                    }
                    *status = ToolStatus::Running;
                } else {
                    self.rows.push(Row::Tool {
                        id,
                        name,
                        detail,
                        status: ToolStatus::Running,
                        output: String::new(),
                    });
                }
            }
            Record::ToolEnded {
                id,
                name,
                output,
                is_error,
            } => {
                // The end event may omit the tool name: fall back to what the
                // running row already knows, so a bash row keeps its name —
                // and, with it, the output it has been streaming.
                let name = if name.is_empty() {
                    self.tool_mut(&id)
                        .and_then(|row| match row {
                            Row::Tool { name: row_name, .. } if !row_name.is_empty() => {
                                Some(row_name.clone())
                            }
                            _ => None,
                        })
                        .unwrap_or_default()
                } else {
                    name
                };
                let computed = if is_bash(&name) {
                    visible_output(&output)
                } else {
                    String::new()
                };
                // A bash end event with nothing in it keeps what streamed.
                let keep_streamed = is_bash(&name) && computed.is_empty();
                if let Some(Row::Tool {
                    name: row_name,
                    status,
                    output: row_output,
                    ..
                }) = self.tool_mut(&id)
                {
                    if !name.is_empty() {
                        *row_name = name;
                    }
                    *status = if is_error {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Done
                    };
                    if !keep_streamed {
                        *row_output = computed;
                    }
                } else {
                    self.rows.push(Row::Tool {
                        id,
                        name,
                        detail: String::new(),
                        status: if is_error {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Done
                        },
                        output: computed,
                    });
                }
            }
            Record::BashDelta {
                id: Some(id),
                delta,
            } => {
                if let Some(Row::Tool { output, .. }) = self.tool_mut(&id) {
                    // Raw on purpose: stripping happens at display time, so an
                    // escape split across two deltas cannot leak half a
                    // sequence. The tail keeps a chatty command bounded.
                    output.push_str(&delta);
                    bound_stream_output(output);
                }
            }
            Record::AutoRetryStarted {
                attempt,
                max_attempts,
                delay_ms,
                message,
            } => {
                let delay = if delay_ms >= 1000 {
                    format!("{:.1}s", delay_ms as f32 / 1000.)
                } else {
                    format!("{delay_ms}ms")
                };
                self.notice(
                    Tone::Warning,
                    format!("Retrying in {delay} (attempt {attempt}/{max_attempts}) — {message}"),
                );
            }
            Record::AutoRetryEnded {
                success,
                attempt,
                final_error,
            } => {
                if success {
                    self.notice(Tone::Info, format!("Retry succeeded (attempt {attempt})."));
                } else {
                    self.notice(
                        Tone::Error,
                        format!(
                            "Retry failed: {}",
                            final_error.unwrap_or_else(|| "unknown error".to_string())
                        ),
                    );
                }
            }
            Record::CompactionStarted => {
                self.notice(Tone::Info, "Compacting conversation…");
            }
            Record::CompactionEnded { aborted, error } => {
                if aborted {
                    self.notice(Tone::Info, "Compaction cancelled.");
                } else if let Some(error) = error {
                    self.notice(Tone::Error, format!("Compaction failed: {error}"));
                } else {
                    self.notice(Tone::Info, "Conversation compacted.");
                }
            }
            Record::Settled { aborted } => {
                self.finish_streaming();
                self.stamp_turn_time();
                if aborted {
                    let already = self.rows.last().is_some_and(|row| {
                        matches!(row, Row::Notice { tone: Tone::Info, text } if text == "Cancelled")
                    });
                    if !already {
                        self.notice(Tone::Info, "Cancelled");
                    }
                }
            }
            // A prompt is echoed optimistically when it is sent; only a message
            // that is not already the last row (a steer or a queued follow-up)
            // adds one here. Either way pi has stored it: the row becomes a
            // stored prompt (and so a rewind target).
            Record::UserMessage { text } => {
                let echoed = self
                    .last_user_text()
                    .is_some_and(|last| last.trim() == text.trim());
                if echoed {
                    if let Some(Row::User { persisted, .. }) = self
                        .rows
                        .iter_mut()
                        .rev()
                        .find(|row| matches!(row, Row::User { .. }))
                    {
                        *persisted = true;
                    }
                } else if !text.trim().is_empty() {
                    // A steer lands between two assistant messages: close the
                    // streaming row so later deltas cannot append above it.
                    self.finish_streaming();
                    self.push_stored_user(text, Vec::new());
                }
            }
            Record::Notice { tone, text } => {
                // pi speaking to the reader: a slash command's result, an
                // extension's report. Rendered as-is, no stream to finish —
                // commands run with no agent turn behind them.
                if !text.trim().is_empty() {
                    self.notice(tone, text);
                }
            }
            Record::QueueUpdate { .. }
            | Record::SessionNameChanged { .. }
            | Record::ExtensionStatus { .. } => {}
            // Answered by the app layer (see `AppState::answer_extension_request`);
            // the question itself draws no transcript row.
            Record::ExtensionRequest { .. } => {}
            Record::BashDelta { id: None, .. }
            | Record::Response { .. }
            | Record::Unhandled(_)
            | Record::Ignored => {}
        }
    }

    /// The newest completed reply, for "Copy last response".
    pub fn last_assistant_text(&self) -> Option<&str> {
        self.rows.iter().rev().find_map(|row| match row {
            Row::Assistant {
                text,
                streaming: false,
                ..
            } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
    }

    /// Rebuilds rows from pi's `get_messages`, keeping the newest messages.
    /// The app's call sites all carry image labels now, so this base form
    /// lives for the tests only.
    #[cfg(test)]
    pub fn hydrate(messages: &[Value]) -> Self {
        Self::hydrate_with_limit(messages, HISTORY_MESSAGES)
    }

    /// Hydrates rows from stored messages, keeping at most `limit` of the
    /// newest. When the window bites, the transcript remembers the full
    /// count so the view can offer **Load older history** instead of a
    /// dead-end notice. The export path passes `usize::MAX`: a file
    /// export wants the whole history, not the view's window.
    pub fn hydrate_with_limit(messages: &[Value], limit: usize) -> Self {
        Self::hydrate_impl(messages, limit, &[])
    }

    /// As [`hydrate`](Self::hydrate), but image blocks take their file names
    /// from the app's remembered sends (`(sent_ms, paths)` per prompt): pi
    /// stores no name, so without them a reopened chat's image chips draw
    /// the generic marker kind and open nothing. Each record matches the
    /// stored message stamped nearest its send time, once.
    pub fn hydrate_with_image_labels(messages: &[Value], labels: &[(u64, Vec<String>)]) -> Self {
        Self::hydrate_impl(messages, HISTORY_MESSAGES, labels)
    }

    /// As [`hydrate_with_image_labels`](Self::hydrate_with_image_labels)
    /// at an explicit window — the older-history reveal hydrates at
    /// the window it read, not the standard cap.
    pub fn hydrate_window_with_image_labels(
        messages: &[Value],
        limit: usize,
        labels: &[(u64, Vec<String>)],
    ) -> Self {
        Self::hydrate_impl(messages, limit, labels)
    }

    fn hydrate_impl(messages: &[Value], limit: usize, image_labels: &[(u64, Vec<String>)]) -> Self {
        // Records still unclaimed, in send order; a claimed record is taken
        // out so a second look-alike message cannot reuse its names.
        let mut unclaimed: Vec<&(u64, Vec<String>)> = image_labels.iter().collect();
        let mut transcript = Self::default();
        let start = messages.len().saturating_sub(limit);
        transcript.history_shown = messages.len() - start;
        transcript.history_total = Some(messages.len());
        // Set after the loop, once the stored rows exist (below).

        let mut tool_rows: HashMap<String, usize> = HashMap::new();
        // The newest user message's timestamp starts the turn clock; the
        // closing reply's timestamp ends it, so the whole-turn figure
        // survives a resume even though the file stores no elapsed time.
        let mut turn_started: Option<i64> = None;
        for message in &messages[start..] {
            match message["role"].as_str() {
                Some("user") => {
                    // Text blocks only: an image block becomes its attachment
                    // marker below, so the `[image]` placeholder would draw the
                    // attachment twice — once as text, once as the chip.
                    let text = message_text_blocks(&message["content"]);
                    // Image content is stored without a filename, so each block
                    // becomes a marker the chip draws as its kind — unless a
                    // remembered send from this session names it: the record
                    // stamped nearest this message's own timestamp (within
                    // five minutes) hands its paths to the blocks in order.
                    let mut attachments: Vec<String> = message["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|block| block["type"] == "image")
                        .map(|block| {
                            format!(
                                "image:{}",
                                block["mimeType"].as_str().unwrap_or("image/png")
                            )
                        })
                        .collect();
                    if !attachments.is_empty()
                        && let Some(stamped) = message["timestamp"]
                            .as_i64()
                            .or_else(|| message["timestamp"].as_u64().map(|ms| ms as i64))
                    {
                        let nearest = unclaimed
                            .iter()
                            .enumerate()
                            .filter_map(|(index, (sent_ms, _))| {
                                let gap = (*sent_ms as i64).abs_diff(stamped);
                                (gap <= 300_000).then_some((gap, index))
                            })
                            .min()
                            .map(|(_, index)| index);
                        if let Some(index) = nearest {
                            let (_, named) = unclaimed.remove(index);
                            for (attachment, path) in attachments.iter_mut().zip(named.iter()) {
                                *attachment = path.clone();
                            }
                        }
                    }
                    if !text.trim().is_empty() || !attachments.is_empty() {
                        transcript.push_stored_user(text, attachments);
                        turn_started = message["timestamp"]
                            .as_i64()
                            .or_else(|| message["timestamp"].as_u64().map(|ms| ms as i64));
                    }
                }
                Some("assistant") => {
                    let thinking = assistant_message_thinking(message);
                    if !thinking.trim().is_empty() {
                        transcript.rows.push(Row::Thinking { text: thinking });
                    }
                    let text = assistant_message_text(message);
                    let mut calls = Vec::new();
                    for block in message["content"].as_array().into_iter().flatten() {
                        if block["type"].as_str() == Some("toolCall")
                            && let Some(id) = block["id"].as_str()
                        {
                            calls.push((
                                id.to_string(),
                                block["name"].as_str().unwrap_or("tool").to_string(),
                                block.get("arguments").cloned().unwrap_or(Value::Null),
                            ));
                        }
                    }
                    if !text.trim().is_empty() {
                        let ts = message["timestamp"]
                            .as_i64()
                            .or_else(|| message["timestamp"].as_u64().map(|ms| ms as i64));
                        let turn_ms = match (turn_started, ts) {
                            (Some(start), Some(end)) if end > start => Some((end - start) as u64),
                            _ => None,
                        };
                        transcript.rows.push(Row::Assistant {
                            // Lazy (option B): the view parses on first
                            // build; hydrate must stay near-free so a
                            // long session opens from the file preview.
                            blocks: Vec::new(),
                            parsed: false,
                            text,
                            streaming: false,
                            output_tokens: message["usage"]["output"].as_u64(),
                            turn_ms,
                            duration_ms: message["durationMs"]
                                .as_u64()
                                .or_else(|| message["durationMs"].as_f64().map(|ms| ms as u64)),
                            timestamp_ms: ts,
                        });
                    }
                    for (id, name, args) in calls {
                        let index = transcript.rows.len();
                        transcript.rows.push(Row::Tool {
                            id: id.clone(),
                            detail: tool_detail(&args),
                            name,
                            status: ToolStatus::Done,
                            output: String::new(),
                        });
                        tool_rows.insert(id, index);
                    }
                }
                Some("toolResult") => {
                    let Some(id) = message["toolCallId"].as_str() else {
                        continue;
                    };
                    let Some(&index) = tool_rows.get(id) else {
                        continue;
                    };
                    let is_error = message["isError"].as_bool().unwrap_or(false);
                    let name = message["toolName"].as_str().unwrap_or_default();
                    let bash = is_bash(name)
                        || matches!(&transcript.rows[index], Row::Tool { name, .. } if is_bash(name));
                    let output = if bash {
                        visible_output(&message_text(&message["content"]))
                    } else {
                        String::new()
                    };
                    if let Some(Row::Tool {
                        status,
                        output: row_output,
                        ..
                    }) = transcript.rows.get_mut(index)
                    {
                        *status = if is_error {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Done
                        };
                        if !output.is_empty() {
                            *row_output = output;
                        }
                    }
                }
                Some("bashExecution") => {
                    let cancelled = message["cancelled"].as_bool().unwrap_or(false);
                    transcript.rows.push(Row::Tool {
                        id: format!("bash-{}", transcript.rows.len()),
                        detail: message["command"].as_str().unwrap_or_default().to_string(),
                        name: "bash".to_string(),
                        status: if cancelled {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Done
                        },
                        output: visible_output(message["output"].as_str().unwrap_or_default()),
                    });
                }
                Some("compactionSummary") => {
                    transcript.notice(Tone::Info, "Conversation compacted.");
                }
                Some("branchSummary") => {
                    transcript.notice(Tone::Info, "A side branch was summarized.");
                }
                // Tool results, injections and unknown roles have no M2 row yet.
                _ => {}
            }
        }
        transcript.stored_rows = transcript.rows.len();
        transcript
    }

    fn begin_assistant_row(&mut self) -> usize {
        self.last_parse = None;
        self.rows.push(Row::Assistant {
            text: String::new(),
            blocks: Vec::new(),
            parsed: true,
            streaming: true,
            output_tokens: None,
            duration_ms: None,
            turn_ms: None,
            timestamp_ms: None,
        });
        self.rows.len() - 1
    }

    fn finish_streaming(&mut self) {
        let Some(index) = self.streaming.take() else {
            return;
        };
        let empty = match self.rows.get_mut(index) {
            Some(Row::Assistant {
                text,
                blocks,
                parsed,
                streaming,
                ..
            }) => {
                *streaming = false;
                *blocks = markdown::parse(text);
                *parsed = true;
                text.trim().is_empty()
            }
            _ => false,
        };
        if empty {
            self.rows.remove(index);
        }
    }

    fn tool_mut(&mut self, id: &str) -> Option<&mut Row> {
        self.rows
            .iter_mut()
            .rev()
            .find(|row| matches!(row, Row::Tool { id: row_id, .. } if row_id == id))
    }
}

/// Keeps a running command's raw output to its newest lines and bytes. The
/// live view shows the newest twenty, and `ToolEnded` replaces the value with
/// the event's own output, so nothing visible is lost by dropping the front.
fn bound_stream_output(output: &mut String) {
    if output.len() > STREAM_OUTPUT_BYTES {
        let mut start = output.len() - STREAM_OUTPUT_BYTES;
        while !output.is_char_boundary(start) {
            start += 1;
        }
        output.replace_range(..start, "");
    }
    let lines = output
        .as_bytes()
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1;
    let drop = lines.saturating_sub(STREAM_OUTPUT_LINES);
    if drop == 0 {
        return;
    }
    // Drop the first `drop` lines, each through its trailing newline.
    let mut end = 0;
    let mut dropped = 0;
    while dropped < drop {
        match output[end..].find('\n') {
            Some(offset) => {
                end += offset + 1;
                dropped += 1;
            }
            None => return,
        }
    }
    output.replace_range(..end, "");
}

/// Text blocks of a stored assistant message, without thinking or tool calls.
fn assistant_message_thinking(message: &Value) -> String {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"].as_str() == Some("thinking"))
        .filter_map(|block| {
            block["thinking"]
                .as_str()
                .or_else(|| block["text"].as_str())
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn assistant_message_text(message: &Value) -> String {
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

/// The human name of a tool call in the transcript.
#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::markdown::Block;
    use gpui_kit::transcript::{strip_ansi, tool_label};

    #[test]
    fn a_status_update_is_not_transcript_content() {
        let mut transcript = Transcript::default();
        let before = transcript.revision();

        // The quota extension reports its status constantly while it starts up.
        transcript.apply(Record::ExtensionStatus {
            key: "quota".to_string(),
            text: Some("42% left".to_string()),
        });
        transcript.apply(Record::QueueUpdate {
            steering: Vec::new(),
            follow_up: Vec::new(),
        });
        transcript.apply(Record::SessionNameChanged {
            name: "renamed".to_string(),
        });
        assert_eq!(
            transcript.revision(),
            before,
            "records that add no rows must not pin the scroll"
        );
        assert!(transcript.rows().is_empty(), "and they add no rows");

        // Real output is content, and the host pins on it.
        transcript.apply(Record::AssistantDelta("hello".to_string()));
        assert_ne!(transcript.revision(), before, "output is content");
    }

    fn assistant_text(transcript: &Transcript, index: usize) -> (&str, bool) {
        match &transcript.rows()[index] {
            Row::Assistant {
                text, streaming, ..
            } => (text, *streaming),
            other => panic!("expected an assistant row, got {other:?}"),
        }
    }

    #[test]
    fn streamed_deltas_fill_one_row_and_finish_as_markdown() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantDelta("## Hel".to_string()));
        transcript.apply(Record::AssistantDelta("lo".to_string()));
        transcript.apply(Record::AssistantEnded {
            text: "## Hello".to_string(),
            cancelled: false,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        assert_eq!(transcript.rows().len(), 1);
        assert_eq!(assistant_text(&transcript, 0), ("## Hello", false));
        assert!(matches!(
            &transcript.rows()[0],
            Row::Assistant { blocks, .. } if matches!(blocks.as_slice(), [Block::Heading { .. }])
        ));
    }

    #[test]
    fn markdown_is_available_while_still_streaming() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantDelta("## Hel".to_string()));
        assert!(matches!(
            &transcript.rows()[0],
            Row::Assistant { blocks, streaming: true, .. }
                if matches!(blocks.as_slice(), [Block::Heading { .. }])
        ));
    }

    #[test]
    fn the_completed_message_replaces_partial_deltas() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantDelta("Helo".to_string()));
        transcript.apply(Record::AssistantEnded {
            text: "Hello".to_string(),
            cancelled: false,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        assert_eq!(assistant_text(&transcript, 0), ("Hello", false));
    }

    #[test]
    fn an_empty_streamed_message_disappears() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantEnded {
            text: String::new(),
            cancelled: false,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        assert!(transcript.is_empty());
    }

    #[test]
    fn settling_stamps_the_whole_turn_time_on_the_closing_reply() {
        let mut transcript = Transcript::default();
        transcript.push_user("hello");
        transcript.begin_turn();
        transcript.apply(Record::AssistantEnded {
            text: "done".to_string(),
            cancelled: false,
            error: None,
            output_tokens: Some(42),
            duration_ms: Some(10),
            timestamp_ms: None,
        });
        transcript.apply(Record::Settled { aborted: false });
        let stamped = match &transcript.rows()[1] {
            Row::Assistant { turn_ms, .. } => *turn_ms,
            other => panic!("expected the closing reply, got {other:?}"),
        };
        assert!(
            stamped.is_some_and(|ms| ms < 5_000),
            "the stamp is the turn's elapsed time, got {stamped:?}"
        );
        // The clock is spent: a second settle (child exit) must not restamp.
        transcript.apply(Record::Settled { aborted: false });
        let again = match &transcript.rows()[1] {
            Row::Assistant { turn_ms, .. } => *turn_ms,
            other => panic!("expected the closing reply, got {other:?}"),
        };
        assert_eq!(again, stamped);
    }

    #[test]
    fn cancelling_adds_one_quiet_line() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantEnded {
            text: "half".to_string(),
            cancelled: true,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        transcript.apply(Record::Settled { aborted: true });
        assert_eq!(transcript.rows().len(), 2);
        assert_eq!(
            transcript.rows()[1],
            Row::Notice {
                tone: Tone::Info,
                text: "Cancelled".to_string()
            }
        );
    }

    #[test]
    fn the_warmup_line_lives_until_the_turn_produces_something() {
        let mut transcript = Transcript::default();
        transcript.push_user("hello");
        transcript.push_warmup("GLM is starting up…");
        assert!(
            matches!(&transcript.rows()[1], Row::Warmup { text } if text == "GLM is starting up…"),
            "one line per sent prompt"
        );

        // Responses and queue chatter are not output: the line stays.
        transcript.apply(Record::QueueUpdate {
            steering: Vec::new(),
            follow_up: Vec::new(),
        });
        transcript.apply(Record::Ignored);
        assert!(matches!(&transcript.rows()[1], Row::Warmup { .. }));

        // The message beginning is not output either: the line holds the gap
        // between the prompt and the first streamed byte.
        transcript.apply(Record::AssistantStarted);
        assert!(
            matches!(&transcript.rows()[1], Row::Warmup { .. }),
            "AssistantStarted must not clear the warmup line: {:?}",
            transcript.rows()
        );

        // The first streamed token replaces it.
        transcript.apply(Record::AssistantDelta("Hi".to_string()));
        assert!(
            !transcript
                .rows()
                .iter()
                .any(|row| matches!(row, Row::Warmup { .. }))
        );
        assert_eq!(transcript.rows().len(), 2);
    }

    #[test]
    fn a_command_notice_replaces_the_warmup_line() {
        let mut transcript = Transcript::default();
        transcript.push_user("/hypa");
        transcript.push_warmup("GLM is starting up…");
        transcript.apply(Record::Notice {
            tone: Tone::Info,
            text: "Mode: additive".to_string(),
        });
        assert!(
            !transcript
                .rows()
                .iter()
                .any(|row| matches!(row, Row::Warmup { .. })),
            "the command's output ends the waiting line"
        );
        assert!(
            transcript
                .rows()
                .iter()
                .any(|row| matches!(row, Row::Notice { text, .. } if text == "Mode: additive")),
            "the command's output is rendered"
        );

        // An empty notify draws nothing.
        transcript.apply(Record::Notice {
            tone: Tone::Info,
            text: "   ".to_string(),
        });
        assert_eq!(
            transcript
                .rows()
                .iter()
                .filter(|row| matches!(row, Row::Notice { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn thinking_alone_does_not_clear_the_warmup_line() {
        let mut transcript = Transcript::default();
        transcript.push_user("hi");
        transcript.push_warmup("GLM is starting up…");

        // turn_view skips reasoning on a tool-less turn, so thinking is not
        // something the user sees replace the line.
        transcript.apply(Record::ThinkingDelta("let me think".to_string()));
        assert!(matches!(&transcript.rows()[1], Row::Warmup { .. }));

        // A bash delta with no tool row behind it renders nothing either.
        transcript.apply(Record::BashDelta {
            id: Some("ghost".to_string()),
            delta: "x".to_string(),
        });
        assert!(matches!(&transcript.rows()[1], Row::Warmup { .. }));

        // The answer replaces it, in the same record that draws the answer.
        transcript.apply(Record::AssistantDelta("Hello".to_string()));
        assert!(
            !transcript
                .rows()
                .iter()
                .any(|row| matches!(row, Row::Warmup { .. })),
            "{:?}",
            transcript.rows()
        );
    }

    #[test]
    fn the_prompt_echo_does_not_duplicate_around_the_warmup_line() {
        let mut transcript = Transcript::default();
        transcript.push_user("hello there");
        transcript.push_warmup("GLM is starting up…");

        // pi echoes the prompt a moment later; with the warmup line in
        // between, the echo must still recognise the prompt it mirrors.
        transcript.apply(Record::UserMessage {
            text: "hello there".to_string(),
        });
        assert_eq!(
            transcript.rows().len(),
            2,
            "the prompt was duplicated: {:?}",
            transcript.rows()
        );
        assert!(matches!(&transcript.rows()[0], Row::User { text, .. } if text == "hello there"));
        assert!(matches!(&transcript.rows()[1], Row::Warmup { .. }));

        // A different message (a steer) still earns its own row.
        transcript.apply(Record::UserMessage {
            text: "actually, stop".to_string(),
        });
        assert_eq!(transcript.rows().len(), 3);
    }

    #[test]
    fn an_optimistic_prompt_becomes_stored_when_pi_echoes_it() {
        let mut transcript = Transcript::hydrate(&[serde_json::json!({
            "role": "user",
            "content": "stored"
        })]);
        assert!(
            matches!(
                &transcript.rows()[0],
                Row::User {
                    persisted: true,
                    ..
                }
            ),
            "a hydrated prompt is stored"
        );

        transcript.push_user("sent now");
        assert!(
            matches!(
                transcript.rows().last(),
                Some(Row::User {
                    persisted: false,
                    ..
                })
            ),
            "the optimistic row is not stored yet"
        );
        transcript.apply(Record::UserMessage {
            text: "sent now".to_string(),
        });
        assert_eq!(transcript.rows().len(), 2, "the echo does not duplicate");
        assert!(
            matches!(
                transcript.rows().last(),
                Some(Row::User {
                    persisted: true,
                    ..
                })
            ),
            "pi's echo marks the prompt stored"
        );

        // A steer pi echoed without an optimistic row is stored on arrival.
        transcript.apply(Record::UserMessage {
            text: "steered in".to_string(),
        });
        assert!(
            matches!(
                transcript.rows().last(),
                Some(Row::User { text, persisted: true, .. }) if text == "steered in"
            ),
            "a steered prompt arrives stored"
        );
    }

    #[test]
    fn a_failed_turn_replaces_the_warmup_line_with_its_error() {
        let mut transcript = Transcript::default();
        transcript.push_user("hello");
        transcript.push_warmup("GLM is starting up…");

        transcript.apply(Record::AssistantEnded {
            text: String::new(),
            cancelled: false,
            error: Some("boom".to_string()),
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });

        assert!(
            !transcript
                .rows()
                .iter()
                .any(|row| matches!(row, Row::Warmup { .. }))
        );
        assert!(
            matches!(
                transcript.rows().last(),
                Some(Row::Notice { text, .. }) if text == "boom"
            ),
            "the error takes the warmup line's place: {:?}",
            transcript.rows().last()
        );
    }

    #[test]
    fn tools_track_their_status_and_bash_output() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::ToolStarted {
            id: "c1".to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({ "command": "ls -la" }),
        });
        let Row::Tool { status, detail, .. } = &transcript.rows()[0] else {
            panic!("expected a tool row");
        };
        assert_eq!(*status, ToolStatus::Running);
        assert_eq!(detail, "ls -la");

        transcript.apply(Record::ToolEnded {
            id: "c1".to_string(),
            name: "bash".to_string(),
            output: "\u{1b}[31mone\u{1b}[0m\ntwo".to_string(),
            is_error: false,
        });
        let Row::Tool { status, output, .. } = &transcript.rows()[0] else {
            panic!("expected a tool row");
        };
        assert_eq!(*status, ToolStatus::Done);
        assert_eq!(output, "one\ntwo");
    }

    #[test]
    fn an_end_event_without_a_tool_name_keeps_the_bash_row() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::ToolStarted {
            id: "c1".to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({ "command": "yes" }),
        });
        transcript.apply(Record::BashDelta {
            id: Some("c1".to_string()),
            delta: "streamed\n".to_string(),
        });
        transcript.apply(Record::ToolEnded {
            id: "c1".to_string(),
            name: String::new(),
            output: String::new(),
            is_error: false,
        });
        let Row::Tool {
            name,
            status,
            output,
            ..
        } = &transcript.rows()[0]
        else {
            panic!("expected a tool row");
        };
        // The name falls back to the running row, and with it the bash
        // classification — so the streamed output is not wiped away.
        assert_eq!(name, "bash");
        assert_eq!(*status, ToolStatus::Done);
        assert_eq!(output, "streamed\n");
    }

    #[test]
    fn a_running_command_keeps_showing_new_output() {
        use gpui_kit::transcript::stream_output;

        let mut transcript = Transcript::default();
        transcript.apply(Record::ToolStarted {
            id: "c1".to_string(),
            name: "bash".to_string(),
            args: serde_json::json!({ "command": "seq 1 100" }),
        });
        for line in 1..=30 {
            transcript.apply(Record::BashDelta {
                id: Some("c1".to_string()),
                delta: format!("line{line}\n"),
            });
        }
        let Row::Tool { output, .. } = &transcript.rows()[0] else {
            panic!("expected a tool row");
        };
        // The live view keeps the newest lines instead of freezing on the
        // first twenty once the cap is reached.
        let live = stream_output(output);
        assert!(live.contains("line30"), "newest line missing from {live:?}");
        assert!(!live.contains("line1\n"));

        // An escape split across two deltas is only stripped once complete.
        transcript.apply(Record::BashDelta {
            id: Some("c1".to_string()),
            delta: "\u{1b}[3".to_string(),
        });
        transcript.apply(Record::BashDelta {
            id: Some("c1".to_string()),
            delta: "2mred\u{1b}[0m".to_string(),
        });
        let Row::Tool { output, .. } = &transcript.rows()[0] else {
            panic!("expected a tool row");
        };
        let live = stream_output(output);
        assert!(live.ends_with("red"), "split escape leaked: {live:?}");
        assert!(!live.contains('['));
    }

    #[test]
    fn a_long_reply_reparses_on_a_throttle_and_settles_when_it_ends() {
        let body = "x".repeat(STREAM_PARSE_INLINE + 1);
        let mut transcript = Transcript::default();
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantDelta(body.clone()));

        // Within the throttle window the block structure lags behind the text.
        transcript.apply(Record::AssistantDelta("\n## Hi".to_string()));
        let Row::Assistant { text, blocks, .. } = &transcript.rows()[0] else {
            panic!("expected an assistant row");
        };
        assert!(text.ends_with("## Hi"));
        assert!(
            blocks
                .iter()
                .all(|block| !matches!(block, Block::Heading { .. })),
            "the heading should not have been parsed inside the throttle window"
        );

        // Completion always re-parses, so nothing visible is ever left stale.
        transcript.apply(Record::AssistantEnded {
            text: format!("{body}\n## Hi"),
            cancelled: false,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        let Row::Assistant { blocks, .. } = &transcript.rows()[0] else {
            panic!("expected an assistant row");
        };
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, Block::Heading { .. })),
            "the final parse must include the heading"
        );
    }

    #[test]
    fn hydration_keeps_completion_metrics() {
        let messages = vec![serde_json::json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "done" }],
            "usage": { "output": 1200 },
            "durationMs": 15500,
            "timestamp": 1764000000000_i64
        })];
        let transcript = Transcript::hydrate(&messages);
        let Row::Assistant {
            output_tokens,
            duration_ms,
            timestamp_ms,
            ..
        } = &transcript.rows()[0]
        else {
            panic!("expected an assistant row");
        };
        assert_eq!(*output_tokens, Some(1200));
        assert_eq!(*duration_ms, Some(15500));
        assert_eq!(*timestamp_ms, Some(1764000000000));
    }

    #[test]
    fn resuming_the_chat_keeps_the_whole_turn_time() {
        // Live turn: prompt sent, the reply settles a minute later — the
        // stamp lands on the closing reply (its own test covers that).
        let mut live = Transcript::default();
        live.push_user("hello");
        live.begin_turn();
        live.apply(Record::AssistantEnded {
            text: "done".to_string(),
            cancelled: false,
            error: None,
            output_tokens: Some(42),
            duration_ms: Some(10),
            timestamp_ms: Some(1_764_000_060_000),
        });
        live.apply(Record::Settled { aborted: false });
        assert!(
            matches!(
                &live.rows()[1],
                Row::Assistant {
                    turn_ms: Some(_),
                    ..
                }
            ),
            "the live turn must stamp — this test's baseline"
        );

        // Resume: selecting the chat replaces the transcript with rows
        // hydrated from the session file. The file records both timestamps,
        // so the figure is derivable — it must not vanish.
        let messages = vec![
            serde_json::json!({
                "role": "user",
                "content": "hello",
                "timestamp": 1_764_000_000_000_i64
            }),
            serde_json::json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": "done" }],
                "usage": { "output": 42 },
                "durationMs": 10,
                "timestamp": 1_764_000_060_000_i64
            }),
        ];
        let resumed = Transcript::hydrate(&messages);
        let Row::Assistant { turn_ms, .. } = &resumed.rows()[1] else {
            panic!("expected the resumed reply");
        };
        assert_eq!(
            *turn_ms,
            Some(60_000),
            "resuming the chat must not lose the took: figure"
        );
    }

    #[test]
    fn a_hydrated_image_rides_the_chip_only_not_the_bubble_text() {
        // The stored message carries the image twice over: as an image block
        // (no filename) and as the text around it. The row must show the
        // attachment once — the chip — not also an `[image]` line of text.
        let messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "what does this show?" },
                { "type": "image", "mimeType": "image/png" },
            ],
        })];
        let hydrated = Transcript::hydrate(&messages);
        let Row::User {
            text,
            attachments,
            persisted,
        } = &hydrated.rows()[0]
        else {
            panic!("expected the user row");
        };
        assert_eq!(text, "what does this show?");
        assert_eq!(attachments, &["image:image/png".to_string()]);
        assert!(persisted, "a hydrated prompt is stored");
    }

    #[test]
    fn a_hydrated_image_recovers_its_remembered_name() {
        // The send was remembered with the real file name; the stored
        // message carries only the nameless block and its timestamp.
        let messages = vec![serde_json::json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "what is this?" },
                { "type": "image", "mimeType": "image/png" },
            ],
            "timestamp": 1_764_000_000_500_i64,
        })];
        let labels = vec![(
            1_764_000_000_000_u64,
            vec!["/Users/x/Desktop/Screenshot.png".to_string()],
        )];
        let hydrated = Transcript::hydrate_with_image_labels(&messages, &labels);
        let Row::User { attachments, .. } = &hydrated.rows()[0] else {
            panic!("expected the user row");
        };
        assert_eq!(
            attachments,
            &["/Users/x/Desktop/Screenshot.png".to_string()]
        );
        // A record from a different hour names nothing: the marker stands.
        let stale = vec![(1_764_000_000_000_u64 - 3_600_000, labels[0].1.clone())];
        let hydrated = Transcript::hydrate_with_image_labels(&messages, &stale);
        let Row::User { attachments, .. } = &hydrated.rows()[0] else {
            panic!("expected the user row");
        };
        assert_eq!(attachments, &["image:image/png".to_string()]);
    }

    #[test]
    fn hydrate_with_limit_keeps_everything_when_asked() {
        let messages: Vec<Value> = (0..300)
            .map(|index| serde_json::json!({ "role": "user", "content": format!("m{index}") }))
            .collect();

        // The export path asks for the whole history…
        let full = Transcript::hydrate_with_limit(&messages, usize::MAX);
        assert_eq!(full.rows().len(), 300);
        assert!(
            !full
                .rows()
                .iter()
                .any(|row| matches!(row, Row::Notice { .. })),
            "no truncation notice when nothing was cut"
        );

        // …while the view keeps its 250-message window and remembers
        // the full count, so its gate can offer the older window.
        let capped = Transcript::hydrate(&messages);
        assert_eq!(
            capped
                .rows()
                .iter()
                .filter(|row| matches!(row, Row::User { .. }))
                .count(),
            250
        );
        assert!(!capped.has_older_history() || capped.history_shown() == 250);
        assert_eq!(capped.history_total(), Some(300));
        assert!(capped.has_older_history());
    }

    #[test]
    fn hydration_keeps_the_last_250_messages() {
        let messages: Vec<Value> = (0..300)
            .map(|index| serde_json::json!({ "role": "user", "content": format!("message {index}") }))
            .collect();
        let transcript = Transcript::hydrate(&messages);
        assert_eq!(transcript.rows().len(), 250);
        assert_eq!(transcript.history_shown(), 250);
        assert_eq!(transcript.history_total(), Some(300));
        assert!(transcript.has_older_history());
        assert_eq!(
            transcript.rows()[0],
            Row::User {
                text: "message 50".to_string(),
                attachments: Vec::new(),
                persisted: true,
            }
        );
    }

    #[test]
    fn revealing_older_history_grows_the_window_and_preserves_the_tail() {
        let messages: Vec<Value> = (0..300)
            .map(|index| serde_json::json!({ "role": "user", "content": format!("message {index}") }))
            .collect();
        let mut transcript = Transcript::hydrate(&messages);
        assert!(transcript.has_older_history());
        let before = transcript.revision();

        // Reveal everything: the tail is the same rows, the head grows,
        // and the gate closes.
        transcript.reveal_history(Transcript::hydrate_with_limit(&messages, usize::MAX));
        assert_eq!(transcript.rows().len(), 300);
        assert_eq!(transcript.history_shown(), 300);
        assert!(!transcript.has_older_history());
        assert_ne!(transcript.revision(), before);
        assert_eq!(
            transcript.rows().last(),
            Some(&Row::User {
                text: "message 299".to_string(),
                attachments: Vec::new(),
                persisted: true,
            })
        );
    }

    #[test]
    fn hydration_leaves_assistant_rows_unparsed_for_the_view() {
        let messages = vec![serde_json::json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": "## Reply" }]
        })];
        let transcript = Transcript::hydrate(&messages);
        let Row::Assistant {
            text,
            blocks,
            parsed,
            streaming,
            ..
        } = &transcript.rows()[0]
        else {
            panic!("expected an assistant row");
        };
        assert_eq!(text, "## Reply");
        assert!(blocks.is_empty(), "hydrate must not parse (option B)");
        assert!(!parsed, "the view parses on first build");
        assert!(!streaming);

        // The view's parse of the same text yields the heading block.
        let parsed_blocks = markdown::parse(text);
        assert!(matches!(parsed_blocks.as_slice(), [Block::Heading { .. }]));
    }

    #[test]
    fn hydration_pairs_tool_calls_with_results() {
        let messages = vec![
            serde_json::json!({ "role": "user", "content": "run it" }),
            serde_json::json!({
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "Running." },
                    { "type": "toolCall", "id": "c1", "name": "bash", "arguments": { "command": "echo hi" } }
                ]
            }),
            serde_json::json!({
                "role": "toolResult",
                "toolCallId": "c1",
                "toolName": "bash",
                "content": [{ "type": "text", "text": "hi" }],
                "isError": false
            }),
        ];
        let transcript = Transcript::hydrate(&messages);
        assert_eq!(transcript.rows().len(), 3);
        assert!(matches!(
            &transcript.rows()[2],
            Row::Tool { status: ToolStatus::Done, output, .. } if output == "hi"
        ));
    }

    #[test]
    fn a_live_tail_survives_a_rehydrate() {
        // Regression (audit, 2026-12-14): a prompt dispatched at preview
        // time, then a capped-preview get_messages answer rehydrating
        // the transcript, discarded the optimistic user row, warmup
        // line and turn clock. The live tail carries across the swap.
        let mut live = Transcript::hydrate(&[
            serde_json::json!({ "role": "user", "content": "old prompt", "timestamp": 1 }),
            serde_json::json!({ "role": "assistant", "content": "old reply", "timestamp": 2 }),
        ]);
        live.push_user("hello");
        live.begin_turn();
        live.push_warmup("Starting up\u{2026}");
        assert!(!live.live_tail().is_empty(), "the turn is live");

        let mut fresh = Transcript::hydrate(&[
            serde_json::json!({ "role": "user", "content": "old prompt", "timestamp": 1 }),
            serde_json::json!({ "role": "assistant", "content": "old reply", "timestamp": 2 }),
        ]);
        fresh.carry_live_tail(&live);
        let texts: Vec<&str> = fresh
            .rows()
            .iter()
            .map(|row| match row {
                Row::User { text, .. } => text.as_str(),
                Row::Assistant { text, .. } => text.as_str(),
                Row::Warmup { text } => text.as_str(),
                _ => "",
            })
            .collect();
        assert!(
            texts.contains(&"hello"),
            "the optimistic row carried: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("Starting")),
            "the warmup carried"
        );
        assert!(fresh.turn_started().is_some(), "the turn clock carried");
        assert_eq!(fresh.last_user_text(), Some("hello"));
    }

    #[test]
    fn the_live_tail_dedupes_a_prompt_pi_already_stored() {
        // The prompt reached the stored file before get_messages
        // answered: the fresh hydration already ends with it, so the
        // carried duplicate is dropped and only later rows follow.
        let mut live = Transcript::hydrate(&[
            serde_json::json!({ "role": "user", "content": "old", "timestamp": 1 }),
        ]);
        live.push_user("hello");
        live.begin_turn();

        let mut fresh = Transcript::hydrate(&[
            serde_json::json!({ "role": "user", "content": "old", "timestamp": 1 }),
            serde_json::json!({ "role": "user", "content": "hello", "timestamp": 3 }),
        ]);
        fresh.carry_live_tail(&live);
        let hellos = fresh
            .rows()
            .iter()
            .filter(|row| matches!(row, Row::User { text, .. } if text == "hello"))
            .count();
        assert_eq!(hellos, 1, "no duplicate bubble");
        assert!(fresh.turn_started().is_some());
    }

    /// Follow-up (2026-12-15): `history_shown` counts stored messages,
    /// not rows. A stored turn with thinking + a tool call hydrates to
    /// more rows than messages, and slicing rows by the message count
    /// carried stored rows into the tail (duplicating them); a history
    /// with toolResult messages hydrates to fewer rows than messages,
    /// and the guard returned an empty tail (the original loss). The
    /// boundary is now recorded in rows at hydrate time.
    #[test]
    fn a_live_tail_survives_histories_where_messages_and_rows_diverge() {
        // Rows > messages: thinking + toolCall + toolResult.
        let stored = vec![
            serde_json::json!({ "role": "user", "content": "old prompt", "timestamp": 1 }),
            serde_json::json!({
                "role": "assistant", "timestamp": 2,
                "content": [
                    { "type": "thinking", "thinking": "pondering" },
                    { "type": "text", "text": "old reply" },
                    { "type": "toolCall", "id": "c1", "name": "read", "arguments": { "path": "/tmp/a" } }
                ]
            }),
            serde_json::json!({ "role": "toolResult", "toolCallId": "c1", "toolName": "read", "content": "hi", "timestamp": 3 }),
        ];
        let mut live = Transcript::hydrate(&stored);
        let stored_rows = live.rows().len();
        assert!(stored_rows > 3, "thinking+reply+tool rows: {stored_rows}");
        live.push_user("hello");
        live.begin_turn();
        live.push_warmup("Starting up\u{2026}");

        let mut fresh = Transcript::hydrate(&stored);
        fresh.carry_live_tail(&live);
        assert_eq!(
            fresh.rows().len(),
            stored_rows + 2,
            "only the live rows carried"
        );
        let replies = fresh
            .rows()
            .iter()
            .filter(|row| matches!(row, Row::Assistant { text, .. } if text == "old reply"))
            .count();
        assert_eq!(replies, 1, "no duplicated stored reply");
        assert_eq!(fresh.last_user_text(), Some("hello"));
        assert!(fresh.turn_started().is_some());

        // Rows < messages: every message after the first is a toolResult
        // (no row of its own), so the message count overstates the rows.
        let with_results: Vec<Value> = std::iter::once(
            serde_json::json!({ "role": "user", "content": "old", "timestamp": 1 }),
        )
        .chain((0..5).map(|index| {
            serde_json::json!({
                "role": "toolResult", "toolCallId": format!("c{index}"),
                "toolName": "read", "content": "x", "timestamp": 2
            })
        }))
        .collect();
        let mut live = Transcript::hydrate(&with_results);
        assert_eq!(live.rows().len(), 1, "toolResults add no rows");
        live.push_user("hello");
        live.begin_turn();
        live.push_warmup("Starting up\u{2026}");
        let mut fresh = Transcript::hydrate(&with_results);
        fresh.carry_live_tail(&live);
        assert_eq!(
            fresh.rows().len(),
            3,
            "user + warmup carried: {:?}",
            fresh.rows()
        );
        assert_eq!(fresh.last_user_text(), Some("hello"));
        assert!(fresh.turn_started().is_some());
    }

    #[test]
    fn notices_and_tool_rows_are_not_conversation() {
        let mut transcript = Transcript::default();
        transcript.notice(Tone::Error, "boom");
        transcript.apply(Record::ToolStarted {
            id: "t1".to_string(),
            name: "read".to_string(),
            args: serde_json::json!({ "path": "/tmp/a" }),
        });
        assert!(!transcript.has_conversation());

        transcript.push_user("hello");
        assert!(transcript.has_conversation());
    }

    #[test]
    fn reasoning_streams_above_the_answer() {
        let mut transcript = Transcript::default();
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::ThinkingDelta("looking".to_string()));
        transcript.apply(Record::ThinkingDelta(" around".to_string()));
        transcript.apply(Record::AssistantDelta("The answer.".to_string()));
        transcript.apply(Record::AssistantEnded {
            text: "The answer.".to_string(),
            cancelled: false,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        assert_eq!(transcript.rows().len(), 2);
        assert_eq!(
            transcript.rows()[0],
            Row::Thinking {
                text: "looking around".to_string()
            }
        );
        assert!(matches!(
            &transcript.rows()[1],
            Row::Assistant { text, .. } if text == "The answer."
        ));
    }

    #[test]
    fn hydration_keeps_reasoning_above_the_reply() {
        let messages = vec![serde_json::json!({
            "role": "assistant",
            "content": [
                { "type": "thinking", "thinking": "hmm" },
                { "type": "text", "text": "done" }
            ]
        })];
        let transcript = Transcript::hydrate(&messages);
        assert_eq!(transcript.rows().len(), 2);
        assert_eq!(
            transcript.rows()[0],
            Row::Thinking {
                text: "hmm".to_string()
            }
        );
        assert!(matches!(
            &transcript.rows()[1],
            Row::Assistant { text, .. } if text == "done"
        ));
    }

    #[test]
    fn an_echo_of_the_optimistic_prompt_does_not_duplicate_it() {
        let mut transcript = Transcript::default();
        transcript.push_user("ship it");
        transcript.apply(Record::UserMessage {
            text: "ship it".to_string(),
        });
        assert_eq!(transcript.rows().len(), 1, "the sent row is the echo");

        // A steered message has no optimistic row: pi's echo adds it.
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantDelta("working".to_string()));
        transcript.apply(Record::UserMessage {
            text: "also update the docs".to_string(),
        });
        assert!(matches!(
            transcript.rows().last(),
            Some(Row::User { text, .. }) if text == "also update the docs"
        ));
    }

    #[test]
    fn the_last_completed_reply_is_the_newest_finished_one() {
        let mut transcript = Transcript::default();
        transcript.push_user("one");
        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantDelta("first answer".to_string()));
        transcript.apply(Record::AssistantEnded {
            text: "first answer".to_string(),
            cancelled: false,
            error: None,
            output_tokens: None,
            duration_ms: None,
            timestamp_ms: None,
        });
        assert_eq!(transcript.last_assistant_text(), Some("first answer"));

        transcript.apply(Record::AssistantStarted);
        transcript.apply(Record::AssistantDelta("still going".to_string()));
        assert_eq!(
            transcript.last_assistant_text(),
            Some("first answer"),
            "a streaming row is not a completed reply"
        );
    }

    #[test]
    fn ansi_is_removed_and_output_is_capped() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        let long = (0..25)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let output = visible_output(&long);
        assert_eq!(output.lines().count(), 21);
        assert!(output.ends_with('…'));
        assert!(!output.contains("line 20"));
    }

    #[test]
    fn tool_labels_and_details_are_short() {
        assert_eq!(tool_label("bash"), "Run command");
        assert_eq!(tool_label("read"), "Read file");
        assert_eq!(tool_label("edit"), "Edited file");
        assert_eq!(tool_label("mystery"), "mystery");
        assert_eq!(
            tool_detail(&serde_json::json!({ "command": "ls -la\nsecond" })),
            "ls -la"
        );
    }
}
