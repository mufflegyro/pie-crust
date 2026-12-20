//! App-owned settings and drafts.
//!
//! Nothing here is written under pi's directories: the app only remembers its
//! own layout, the last project, and one draft per session file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};

/// Drafts beyond this many are dropped, oldest use first.
const DRAFT_LIMIT: usize = 50;

/// Remembered context readings beyond this many are dropped, oldest read first.
const USAGE_LIMIT: usize = 50;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowFrame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub file: PathBuf,
    pub text: String,
    /// Milliseconds since the Unix epoch; later means more recently used.
    pub used_ms: u64,
}

/// A session's last context reading, remembered so reopening it can draw the
/// gauge at once instead of waiting for pi to answer. pi's figure corrects it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageReading {
    pub file: PathBuf,
    pub tokens: u64,
    pub context_window: u64,
    /// Milliseconds since the Unix epoch; later means more recently read.
    pub read_ms: u64,
}

/// The file names an image prompt carried, remembered app-side because pi
/// stores image content without one: on reopen the chip would otherwise
/// fall back to a generic `image.png` marker. Matched back to a stored
/// message by the send time, which pi stamps onto the message it accepts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttachmentLabel {
    pub file: PathBuf,
    /// Milliseconds since the Unix epoch, when the prompt was dispatched.
    pub sent_ms: u64,
    /// One path per image, in send order.
    pub paths: Vec<String>,
}

/// Remembered image labels beyond this many sends are dropped, oldest first.
const ATTACHMENT_LABEL_LIMIT: usize = 300;

/// The model the app should preselect in a fresh chat.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: String,
    pub id: String,
    pub name: String,
}

/// Which palette the app paints with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeMode {
    Light,
    Dark,
    /// Follow the macOS appearance, switching live with it.
    #[default]
    System,
}

/// An unknown serialized mode falls back to `System` instead of failing the
/// load: a newer build's value must not make this one forget every setting.
fn theme_mode_or_system<'de, D: Deserializer<'de>>(d: D) -> Result<ThemeMode, D::Error> {
    let raw = String::deserialize(d)?;
    Ok(match raw.as_str() {
        "Light" => ThemeMode::Light,
        "Dark" => ThemeMode::Dark,
        _ => ThemeMode::System,
    })
}

/// Which key sends a message from the composer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SendKey {
    /// Return sends; Shift-Return adds a line.
    #[default]
    Return,
    /// Command-Return sends; Return adds a line.
    CommandReturn,
}

/// How the sidebar groups sessions: by project folder, or flat by recency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SidebarGrouping {
    #[default]
    Workspace,
    Time,
}

/// An unknown serialized grouping falls back to Workspace, the way an
/// unknown theme falls back to System.
fn sidebar_grouping_or_workspace<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<SidebarGrouping, D::Error> {
    let raw = String::deserialize(d)?;
    Ok(match raw.as_str() {
        "Time" => SidebarGrouping::Time,
        _ => SidebarGrouping::Workspace,
    })
}

/// One session's read watermark: the latest activity the reader has seen
/// in it. A session whose file activity is newer than its watermark
/// carries the sidebar's unseen dot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewedMark {
    pub file: PathBuf,
    /// Milliseconds since the Unix epoch.
    pub viewed_ms: u64,
}

/// The read-watermark list keeps only its most recent entries.
pub const LAST_VIEWED_LIMIT: usize = 200;

/// The failed-session list keeps only its most recent entries.
pub const FAILED_SESSIONS_LIMIT: usize = 100;

/// An unknown serialized send key falls back to Return, the way an unknown
/// theme falls back to System: a newer build's value must not make this one
/// forget how to send.
fn send_key_or_return<'de, D: Deserializer<'de>>(d: D) -> Result<SendKey, D::Error> {
    let raw = String::deserialize(d)?;
    Ok(match raw.as_str() {
        "CommandReturn" => SendKey::CommandReturn,
        _ => SendKey::Return,
    })
}

/// Which page of the settings panel is open; restored the next time it opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SettingsPage {
    #[default]
    General,
    Composer,
    Harnesses,
    Extensions,
    Sessions,
    Diagnostics,
}

impl SettingsPage {
    /// The nav row's stable id.
    pub fn key(self) -> &'static str {
        match self {
            SettingsPage::General => "general",
            SettingsPage::Composer => "composer",
            SettingsPage::Harnesses => "harnesses",
            SettingsPage::Extensions => "extensions",
            SettingsPage::Sessions => "sessions",
            SettingsPage::Diagnostics => "diagnostics",
        }
    }

    /// The page title — also what the reader sees as the panel's heading.
    pub fn title(self) -> &'static str {
        match self {
            SettingsPage::General => "General",
            SettingsPage::Composer => "Composer",
            SettingsPage::Harnesses => "Harnesses",
            SettingsPage::Extensions => "Extensions",
            SettingsPage::Sessions => "Sessions",
            SettingsPage::Diagnostics => "Diagnostics",
        }
    }
}

/// An unknown serialized page falls back to General for the same reason as
/// the theme above.
fn settings_page_or_general<'de, D: Deserializer<'de>>(d: D) -> Result<SettingsPage, D::Error> {
    let raw = String::deserialize(d)?;
    Ok(match raw.as_str() {
        "Composer" => SettingsPage::Composer,
        "Harnesses" => SettingsPage::Harnesses,
        "Extensions" => SettingsPage::Extensions,
        "Sessions" => SettingsPage::Sessions,
        "Diagnostics" => SettingsPage::Diagnostics,
        _ => SettingsPage::General,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub last_project: Option<PathBuf>,
    pub window: Option<WindowFrame>,
    pub sidebar_width: Option<f32>,
    pub drafts: Vec<Draft>,
    /// Each session's last context reading, so the gauge is not blank while a
    /// reopened session waits for pi. Bounded to the most recent
    /// [`USAGE_LIMIT`] readings.
    pub usage: Vec<UsageReading>,
    /// Image attachment names per session, so a reopened chat's chips draw
    /// the real file name instead of pi's nameless marker. Bounded to the
    /// most recent [`ATTACHMENT_LABEL_LIMIT`] sends.
    pub attachment_labels: Vec<AttachmentLabel>,
    /// Sessions pinned to the top of their project. This is app state, not
    /// pi's: no session file is touched.
    pub pinned: Vec<PathBuf>,
    /// Run command-code models through Command Code's own agent (`cmd`)
    /// instead of pi's provider endpoint.
    pub command_code_adapter: bool,
    /// The model most recently in use, restored into every new chat so it
    /// does not fall back to pi's configured default.
    pub last_model: Option<ModelChoice>,
    /// Light, Dark, or following the system appearance.
    #[serde(default, deserialize_with = "theme_mode_or_system")]
    pub theme_mode: ThemeMode,
    /// Where to find `pi`: the settings screen's equivalent of
    /// PI_EXECUTABLE. An explicitly set PI_EXECUTABLE still wins.
    pub pi_executable: Option<String>,
    /// Run pi chats inside a nono sandbox under this profile (for example
    /// `nolabs-ai/pi`): `None` is off, and a chat refuses to start when a
    /// profile is set but no `nono` executable is found, rather than
    /// silently running pi unsandboxed. Only pi's long-lived RPC chats are
    /// wrapped — `pi --version` and package commands run directly, and
    /// Command Code turns are never sandboxed by this setting.
    #[serde(default)]
    pub nono_profile: Option<String>,
    /// Zero data retention for Command Code: sets `CMD_ZDR=1` on each `cmd`
    /// turn. Command Code only — pi's requests are not affected.
    pub command_code_zdr: bool,
    /// The Command Code plan whose models the picker offers. Command Code's
    /// catalog tags every model with a minimum plan, and the picker hides the
    /// ones above this plan. Go is the entry tier and the default.
    pub command_code_plan: String,
    /// Project folders kept out of the sidebar. A property of the folder
    /// path only — no session file is touched. Bounded to the most recent
    /// [`HIDDEN_PROJECTS_LIMIT`] paths.
    pub hidden_projects: Vec<PathBuf>,
    /// Session rows kept out of the sidebar. A property of the file path
    /// only — no session file is touched. Bounded to the most recent
    /// [`HIDDEN_SESSIONS_LIMIT`] paths.
    pub hidden_sessions: Vec<PathBuf>,
    /// The thinking level last chosen for each model, keyed `provider/id`.
    /// The per-session memory is in-memory; this is the model-level default
    /// a fresh chat or a relaunch falls back to, so a model does not revert
    /// to pi's own default just because the app restarted.
    pub chosen_thinking: HashMap<String, String>,
    /// Models marked as favourites in the model picker, keyed `provider/id`.
    /// Favourited models rise to the top of the picker's list.
    pub favourite_models: HashMap<String, ModelChoice>,
    /// The settings page last open, so the next ⌘, lands where the reader
    /// left off.
    #[serde(default, deserialize_with = "settings_page_or_general")]
    pub settings_page: SettingsPage,
    /// Reduce motion: `None` follows macOS (read once at startup), `Some`
    /// forces the app's animations on or off regardless of the system.
    pub reduce_motion: Option<bool>,
    /// Which key sends a message from the composer.
    #[serde(default, deserialize_with = "send_key_or_return")]
    pub send_key: SendKey,
    /// The thinking level a new chat starts from when neither its session
    /// nor its model has one of its own. Checked against the model's levels
    /// whenever those are known.
    pub default_thinking: Option<String>,
    /// The review pane's width in pixels; `None` is the 46% default.
    pub review_width: Option<f32>,
    /// The comparison the review pane's scope menu reads.
    pub review_scope: ReviewScope,
    /// Whether the review pane is open; persisted so a relaunch keeps it.
    pub review_open: bool,
    /// Whether the review pane is maximized over the conversation column.
    pub review_maximized: bool,
    /// Files the reader has marked reviewed, keyed by project and path and
    /// pinned to the file's status, size and mtime. Bounded to the most
    /// recent [`REVIEWED_LIMIT`] marks.
    pub reviewed: Vec<ReviewedMark>,
    /// How the sidebar groups its sessions: by project folder, or flat
    /// by recency with a pinned section on top.
    #[serde(default, deserialize_with = "sidebar_grouping_or_workspace")]
    pub sidebar_grouping: SidebarGrouping,
    /// Each session's read watermark, so a turn that finished unseen
    /// dots its row until the session is opened. Bounded to the most
    /// recent [`LAST_VIEWED_LIMIT`] marks.
    pub last_viewed: Vec<ViewedMark>,
    /// Sessions whose last turn errored. Cleared when the session is
    /// opened or a later turn completes. Bounded to the most recent
    /// [`FAILED_SESSIONS_LIMIT`] paths.
    pub failed_sessions: Vec<PathBuf>,
}

/// The review pane's comparison scope: everything uncommitted, the unstaged
/// half, or the staged half.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewScope {
    #[default]
    Uncommitted,
    Unstaged,
    Staged,
}

/// One file's reviewed mark, pinned to the revision it was read against:
/// status letter, size and mtime. When the file moves on, the mark dies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedMark {
    pub project: PathBuf,
    pub path: String,
    pub status: String,
    pub size: u64,
    pub mtime_ms: u64,
}

/// The hidden-project list keeps only its most recent entries.
pub const HIDDEN_PROJECTS_LIMIT: usize = 50;

/// The hidden-session list keeps only its most recent entries.
pub const HIDDEN_SESSIONS_LIMIT: usize = 100;

/// The reviewed-mark list keeps only its most recent entries.
pub const REVIEWED_LIMIT: usize = 500;

/// Whether a mark still belongs to the file as it stands: the same status,
/// size and mtime. Any drift clears it on the next refresh.
pub fn mark_is_current(mark: &ReviewedMark, status: char, size: u64, mtime_ms: u64) -> bool {
    mark.status
        .as_str()
        .chars()
        .next()
        .is_some_and(|stored| stored == status)
        && mark.size == size
        && mark.mtime_ms == mtime_ms
}

/// A nono profile name as one argv token: trimmed, with no whitespace or
/// control characters, and never starting with `-` (which nono would read
/// as its own flag rather than the profile value). Anything else — above
/// all, the empty string — normalizes to `None`, meaning no sandbox.
pub fn normalize_nono_profile(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.starts_with('-')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_string())
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            last_project: None,
            window: None,
            sidebar_width: None,
            drafts: Vec::new(),
            usage: Vec::new(),
            attachment_labels: Vec::new(),
            pinned: Vec::new(),
            command_code_adapter: true,
            last_model: None,
            theme_mode: ThemeMode::System,
            pi_executable: None,
            nono_profile: None,
            command_code_zdr: false,
            command_code_plan: "individual-go".to_string(),
            hidden_projects: Vec::new(),
            hidden_sessions: Vec::new(),
            chosen_thinking: HashMap::new(),
            favourite_models: HashMap::new(),
            settings_page: SettingsPage::General,
            reduce_motion: None,
            send_key: SendKey::Return,
            default_thinking: None,
            review_width: None,
            review_scope: ReviewScope::Uncommitted,
            review_open: false,
            review_maximized: false,
            reviewed: Vec::new(),
            sidebar_grouping: SidebarGrouping::Workspace,
            last_viewed: Vec::new(),
            failed_sessions: Vec::new(),
        }
    }
}

impl Settings {
    pub fn is_pinned(&self, file: &Path) -> bool {
        self.pinned.iter().any(|pinned| pinned == file)
    }

    /// The read watermark for one session, if it was ever opened.
    pub fn last_viewed_ms(&self, file: &Path) -> Option<u64> {
        self.last_viewed
            .iter()
            .find(|mark| mark.file == file)
            .map(|mark| mark.viewed_ms)
    }

    /// Raises one session's read watermark; a stale (smaller) mark never
    /// lowers it. The list keeps at most [`LAST_VIEWED_LIMIT`] marks,
    /// newest last. Returns whether the mark changed.
    pub fn mark_viewed_at(&mut self, file: &Path, viewed_ms: u64) -> bool {
        if self
            .last_viewed_ms(file)
            .is_some_and(|current| current >= viewed_ms)
        {
            return false;
        }
        self.last_viewed.retain(|mark| mark.file != file);
        self.last_viewed.push(ViewedMark {
            file: file.to_path_buf(),
            viewed_ms,
        });
        while self.last_viewed.len() > LAST_VIEWED_LIMIT {
            self.last_viewed.remove(0);
        }
        true
    }

    /// Whether one session's last turn errored.
    pub fn is_failed(&self, file: &Path) -> bool {
        self.failed_sessions.iter().any(|failed| failed == file)
    }

    /// Records a session's last turn as failed. Re-failing moves it to
    /// the newest slot; the list keeps at most [`FAILED_SESSIONS_LIMIT`]
    /// paths.
    pub fn mark_failed(&mut self, file: &Path) {
        self.failed_sessions.retain(|failed| failed != file);
        self.failed_sessions.push(file.to_path_buf());
        while self.failed_sessions.len() > FAILED_SESSIONS_LIMIT {
            self.failed_sessions.remove(0);
        }
    }

    /// Clears one session's failed mark (opened, or a later turn
    /// completed). Returns whether one was present.
    pub fn clear_failed(&mut self, file: &Path) -> bool {
        let before = self.failed_sessions.len();
        self.failed_sessions.retain(|failed| failed != file);
        self.failed_sessions.len() != before
    }

    /// Whether one file of one project carries a reviewed mark.
    pub fn is_reviewed(&self, project: &Path, path: &str) -> bool {
        self.reviewed
            .iter()
            .any(|mark| mark.project == project && mark.path == path)
    }

    /// Ticks or unticks one file's mark, pinned to its current revision.
    /// Returns the new state; the list keeps at most [`REVIEWED_LIMIT`]
    /// marks, newest last.
    pub fn toggle_reviewed(&mut self, mark: ReviewedMark) -> bool {
        if self.is_reviewed(&mark.project, &mark.path) {
            self.reviewed
                .retain(|kept| !(kept.project == mark.project && kept.path == mark.path));
            false
        } else {
            self.reviewed
                .retain(|kept| !(kept.project == mark.project && kept.path == mark.path));
            self.reviewed.push(mark);
            while self.reviewed.len() > REVIEWED_LIMIT {
                self.reviewed.remove(0);
            }
            true
        }
    }

    /// Drops the marks of one project whose file has moved on: status,
    /// size or mtime no longer match. Returns how many were dropped.
    pub fn prune_reviewed(
        &mut self,
        project: &Path,
        current: &[(String, char, u64, u64)],
    ) -> usize {
        let before = self.reviewed.len();
        self.reviewed.retain(|mark| {
            mark.project != project
                || current.iter().any(|(path, status, size, mtime_ms)| {
                    mark.path == *path && mark_is_current(mark, *status, *size, *mtime_ms)
                })
        });
        before - self.reviewed.len()
    }

    /// Pins or unpins a session; returns the new state.
    pub fn toggle_pin(&mut self, file: &Path) -> bool {
        if self.is_pinned(file) {
            self.pinned.retain(|pinned| pinned != file);
            false
        } else {
            self.pinned.push(file.to_path_buf());
            true
        }
    }

    /// Whether a project folder is kept out of the sidebar.
    pub fn is_project_hidden(&self, project: &Path) -> bool {
        self.hidden_projects.iter().any(|hidden| hidden == project)
    }

    /// Hides a project folder from the sidebar. Touches no file — only this
    /// list. Re-hiding moves the folder to the newest slot, and the list
    /// keeps at most [`HIDDEN_PROJECTS_LIMIT`] entries.
    pub fn hide_project(&mut self, project: &Path) {
        self.hidden_projects.retain(|hidden| hidden != project);
        self.hidden_projects.push(project.to_path_buf());
        while self.hidden_projects.len() > HIDDEN_PROJECTS_LIMIT {
            self.hidden_projects.remove(0);
        }
    }

    /// Brings a hidden project folder back to the sidebar.
    pub fn unhide_project(&mut self, project: &Path) {
        self.hidden_projects.retain(|hidden| hidden != project);
    }

    /// Keeps a session row out of the sidebar. Re-hiding moves it to the
    /// newest slot; the list keeps at most [`HIDDEN_SESSIONS_LIMIT`] paths.
    pub fn hide_session(&mut self, file: &Path) {
        self.hidden_sessions.retain(|hidden| hidden != file);
        self.hidden_sessions.push(file.to_path_buf());
        while self.hidden_sessions.len() > HIDDEN_SESSIONS_LIMIT {
            self.hidden_sessions.remove(0);
        }
    }

    pub fn is_session_hidden(&self, file: &Path) -> bool {
        self.hidden_sessions.iter().any(|hidden| hidden == file)
    }

    /// Brings every hidden session back — the settings page's
    /// **Forget Hidden Sessions**, the reference's only restore path.
    pub fn forget_hidden_sessions(&mut self) {
        self.hidden_sessions.clear();
    }

    /// The level last chosen for this model, if any — the default a chat
    /// with no memory of its own starts from.
    pub fn chosen_thinking_for(&self, provider: &str, id: &str) -> Option<String> {
        self.chosen_thinking.get(&model_key(provider, id)).cloned()
    }

    /// Remembers the level chosen for a model.
    pub fn remember_chosen_thinking(&mut self, provider: &str, id: &str, level: &str) {
        self.chosen_thinking
            .insert(model_key(provider, id), level.to_string());
    }

    /// Whether the model picker shows this model at the top as a favourite.
    pub fn is_favourite(&self, provider: &str, id: &str) -> bool {
        self.favourite_models.contains_key(&model_key(provider, id))
    }

    /// Marks the model favourite or un-favourite; returns the new state.
    pub fn toggle_favourite(&mut self, provider: &str, id: &str, name: &str) -> bool {
        let key = model_key(provider, id);
        if self.favourite_models.remove(&key).is_some() {
            false
        } else {
            self.favourite_models.insert(
                key,
                ModelChoice {
                    provider: provider.to_string(),
                    id: id.to_string(),
                    name: name.to_string(),
                },
            );
            true
        }
    }

    pub fn draft_for(&self, file: &Path) -> Option<&str> {
        self.drafts
            .iter()
            .find(|draft| draft.file == file)
            .map(|draft| draft.text.as_str())
    }

    /// Stores a session draft, or removes it when the text is blank.
    pub fn set_draft(&mut self, file: &Path, text: &str) {
        self.set_draft_at(file, text, now_ms());
    }

    fn set_draft_at(&mut self, file: &Path, text: &str, used_ms: u64) {
        self.drafts.retain(|draft| draft.file != file);
        if !text.trim().is_empty() {
            self.drafts.push(Draft {
                file: file.to_path_buf(),
                text: text.to_string(),
                used_ms,
            });
        }
        self.prune_drafts();
    }

    /// Remembers the image names one dispatched prompt carried, keyed to
    /// its session file and send time so hydrate can hand each stored
    /// image block its real name back.
    pub fn record_attachment_labels(&mut self, file: &Path, sent_ms: u64, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        self.attachment_labels.push(AttachmentLabel {
            file: file.to_path_buf(),
            sent_ms,
            paths,
        });
        if self.attachment_labels.len() > ATTACHMENT_LABEL_LIMIT {
            self.attachment_labels
                .sort_by_key(|label| std::cmp::Reverse(label.sent_ms));
            self.attachment_labels.truncate(ATTACHMENT_LABEL_LIMIT);
        }
    }

    /// The remembered image names for one session, oldest send first.
    pub fn attachment_labels_for(&self, file: &Path) -> Vec<(u64, Vec<String>)> {
        let mut labels: Vec<&AttachmentLabel> = self
            .attachment_labels
            .iter()
            .filter(|label| label.file == file)
            .collect();
        labels.sort_by_key(|label| label.sent_ms);
        labels
            .into_iter()
            .map(|label| (label.sent_ms, label.paths.clone()))
            .collect()
    }

    fn prune_drafts(&mut self) {
        if self.drafts.len() <= DRAFT_LIMIT {
            return;
        }
        self.drafts
            .sort_by_key(|draft| std::cmp::Reverse(draft.used_ms));
        self.drafts.truncate(DRAFT_LIMIT);
    }

    /// The last context reading remembered for a session, if any.
    pub fn usage_for(&self, file: &Path) -> Option<(u64, u64)> {
        self.usage
            .iter()
            .find(|entry| entry.file == file)
            .map(|entry| (entry.tokens, entry.context_window))
    }

    /// Remembers a session's context reading.
    pub fn note_usage(&mut self, file: &Path, tokens: u64, context_window: u64) {
        self.note_usage_at(file, tokens, context_window, now_ms());
    }

    fn note_usage_at(&mut self, file: &Path, tokens: u64, context_window: u64, read_ms: u64) {
        self.usage.retain(|entry| entry.file != file);
        self.usage.push(UsageReading {
            file: file.to_path_buf(),
            tokens,
            context_window,
            read_ms,
        });
        if self.usage.len() <= USAGE_LIMIT {
            return;
        }
        self.usage
            .sort_by_key(|entry| std::cmp::Reverse(entry.read_ms));
        self.usage.truncate(USAGE_LIMIT);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

pub fn settings_path() -> PathBuf {
    app_dir().join("settings.json")
}

/// The model catalog pi reported last time. Reading it makes the picker
/// useful before a fresh `pi` finishes starting.
pub fn models_path() -> PathBuf {
    app_dir().join("models.json")
}

/// The thinking levels pi reported last, keyed by "provider/id". The model
/// catalog has no level list, and the picker needs one before any chat
/// exists — so the answer to `get_available_thinking_levels` is remembered
/// here instead.
pub fn thinking_levels_path() -> PathBuf {
    app_dir().join("thinking-levels.json")
}

/// The remembered thinking levels for one model; empty when never fetched.
pub fn thinking_levels_for(provider: &str, id: &str) -> Vec<String> {
    levels_for(&thinking_levels_path(), provider, id)
}

/// Remembers the levels pi reported for a model.
pub fn remember_thinking_levels(provider: &str, id: &str, levels: &[String]) {
    remember_levels_in(&thinking_levels_path(), provider, id, levels);
}

fn levels_for(path: &Path, provider: &str, id: &str) -> Vec<String> {
    let mut all = load_levels_from(path);
    all.remove(&model_key(provider, id)).unwrap_or_default()
}

/// The `provider/id` key a model is remembered under — the thinking levels
/// and the favourites share it.
pub fn model_key(provider: &str, id: &str) -> String {
    format!("{provider}/{id}")
}

fn load_levels_from(path: &Path) -> HashMap<String, Vec<String>> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn remember_levels_in(path: &Path, provider: &str, id: &str, levels: &[String]) {
    let mut all = load_levels_from(path);
    all.insert(model_key(provider, id), levels.to_vec());
    let Ok(text) = serde_json::to_string(&all) else {
        return;
    };
    write_atomic(path, &text);
}

fn app_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    migrate_legacy_dir(&home);
    home.join("Library/Application Support/Pie Crust")
}

/// The app shipped as `rust-pi-mvp` before the rename. On first launch the old
/// support directory is moved to the new one so settings, favourites, pins and
/// drafts carry over. A no-op once the new directory exists; a failed move
/// leaves the old directory in place.
fn migrate_legacy_dir(home: &Path) {
    let support = home.join("Library/Application Support");
    let current = support.join("Pie Crust");
    let legacy = support.join("rust-pi-mvp");
    if !current.exists() && legacy.is_dir() {
        let _ = std::fs::rename(&legacy, &current);
    }
}

pub fn load() -> Settings {
    load_from(&settings_path())
}

/// The cached catalog, empty when there is none or it is unreadable.
pub fn load_models() -> Vec<ModelChoice> {
    load_models_from(&models_path())
}

pub fn save_models(models: &[ModelChoice]) {
    save_models_to(&models_path(), models);
}

pub fn save(settings: &Settings) {
    save_to(&settings_path(), settings);
}

fn load_from(path: &Path) -> Settings {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Settings::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn load_models_from(path: &Path) -> Vec<ModelChoice> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_models_to(path: &Path, models: &[ModelChoice]) {
    let Ok(text) = serde_json::to_string(models) else {
        return;
    };
    write_atomic(path, &text);
}

/// Writes through a temporary file so an interrupted save cannot truncate the
/// previous settings.
fn save_to(path: &Path, settings: &Settings) {
    let Ok(text) = serde_json::to_string_pretty(settings) else {
        return;
    };
    write_atomic(path, &text);
}

fn write_atomic(path: &Path, text: &str) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let temporary = path.with_extension("json.tmp");
    if std::fs::write(&temporary, text).is_err() {
        return;
    }
    if std::fs::rename(&temporary, path).is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("pie-crust-storage-{}-{name}", std::process::id()))
    }

    #[test]
    fn the_legacy_support_dir_moves_once_and_never_clobbers() {
        let home = fixture("legacy-home");
        let support = home.join("Library/Application Support");
        let legacy = support.join("rust-pi-mvp");
        let current = support.join("Pie Crust");
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&legacy).expect("create legacy dir");
        std::fs::write(legacy.join("settings.json"), "{}").expect("write legacy settings");

        migrate_legacy_dir(&home);
        assert!(
            current.join("settings.json").is_file(),
            "settings carried over"
        );
        assert!(!legacy.exists(), "the old directory is gone");

        // A second launch with both directories present leaves the old one alone.
        std::fs::create_dir_all(&legacy).expect("recreate legacy dir");
        migrate_legacy_dir(&home);
        assert!(legacy.is_dir(), "an existing new dir is never overwritten");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_sidebar_grouping_round_trips_and_falls_back() {
        let root = fixture("grouping");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let mut settings = Settings::default();
        assert_eq!(settings.sidebar_grouping, SidebarGrouping::Workspace);
        settings.sidebar_grouping = SidebarGrouping::Time;
        save_to(&path, &settings);
        assert_eq!(
            load_from(&path).sidebar_grouping,
            SidebarGrouping::Time,
            "the chosen grouping survives a relaunch"
        );

        // A newer build's unknown value must not lose every setting.
        let raw = std::fs::read_to_string(&path).expect("settings written");
        let raw = raw.replace("\"Time\"", "\"FromTheFuture\"");
        std::fs::write(&path, raw).expect("rewrite settings");
        assert_eq!(
            load_from(&path).sidebar_grouping,
            SidebarGrouping::Workspace,
            "an unknown grouping degrades to Workspace"
        );
    }

    #[test]
    fn read_watermarks_only_move_forward_and_stay_bounded() {
        let mut settings = Settings::default();
        let file = Path::new("/tmp/watched.jsonl");
        assert!(settings.mark_viewed_at(file, 100), "first mark lands");
        assert!(
            !settings.mark_viewed_at(file, 50),
            "a stale mark never lowers it"
        );
        assert_eq!(settings.last_viewed_ms(file), Some(100));
        assert!(settings.mark_viewed_at(file, 200));
        assert_eq!(settings.last_viewed_ms(file), Some(200));

        for step in 0..LAST_VIEWED_LIMIT {
            let file = PathBuf::from(format!("/tmp/viewed-{step}.jsonl"));
            settings.mark_viewed_at(&file, step as u64 + 1);
        }
        assert_eq!(settings.last_viewed.len(), LAST_VIEWED_LIMIT);
    }

    #[test]
    fn failed_marks_round_trip_and_clear() {
        let root = fixture("failed-marks");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let mut settings = Settings::default();
        settings.mark_failed(Path::new("/tmp/broken.jsonl"));
        settings.mark_failed(Path::new("/tmp/broken.jsonl"));
        assert_eq!(settings.failed_sessions.len(), 1, "re-failing dedupes");
        save_to(&path, &settings);

        let mut loaded = load_from(&path);
        assert!(loaded.is_failed(Path::new("/tmp/broken.jsonl")));
        assert!(loaded.clear_failed(Path::new("/tmp/broken.jsonl")));
        assert!(!loaded.is_failed(Path::new("/tmp/broken.jsonl")));
        assert!(!loaded.clear_failed(Path::new("/tmp/broken.jsonl")));
    }

    #[test]
    fn a_remembered_usage_reading_survives_the_round_trip() {
        let root = fixture("usage");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let mut settings = Settings::default();
        settings.note_usage(Path::new("/tmp/one.jsonl"), 94_800, 1_000_000);
        settings.note_usage(Path::new("/tmp/two.jsonl"), 1_200, 200_000);
        save_to(&path, &settings);

        let loaded = load_from(&path);
        assert_eq!(
            loaded.usage_for(Path::new("/tmp/one.jsonl")),
            Some((94_800, 1_000_000))
        );
        assert_eq!(
            loaded.usage_for(Path::new("/tmp/two.jsonl")),
            Some((1_200, 200_000))
        );
        assert_eq!(loaded.usage_for(Path::new("/tmp/other.jsonl")), None);
    }

    #[test]
    fn the_usage_list_keeps_its_most_recent_readings() {
        let mut settings = Settings::default();
        for step in 0..=USAGE_LIMIT {
            let file = PathBuf::from(format!("/tmp/s{step}.jsonl"));
            settings.note_usage_at(&file, step as u64, 1_000_000, step as u64);
        }
        assert_eq!(settings.usage.len(), USAGE_LIMIT);
        // The oldest reading is the one dropped, not the newest.
        assert_eq!(settings.usage_for(Path::new("/tmp/s0.jsonl")), None);
        assert_eq!(
            settings.usage_for(Path::new(&format!("/tmp/s{USAGE_LIMIT}.jsonl"))),
            Some((USAGE_LIMIT as u64, 1_000_000))
        );
    }

    #[test]
    fn settings_round_trip_through_json() {
        let root = fixture("round-trip");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let mut settings = Settings {
            last_project: Some(PathBuf::from("/tmp/project")),
            window: Some(WindowFrame {
                x: 10.0,
                y: 20.0,
                width: 1100.0,
                height: 760.0,
            }),
            sidebar_width: Some(280.0),
            pi_executable: Some("/opt/homebrew/bin/pi".to_string()),
            nono_profile: Some("nolabs-ai/pi".to_string()),
            command_code_zdr: true,
            chosen_thinking: HashMap::from([("opencode-go/glm-x".to_string(), "low".to_string())]),
            ..Settings::default()
        };
        settings.set_draft(Path::new("/tmp/session.jsonl"), "half-written prompt");
        save_to(&path, &settings);

        let loaded = load_from(&path);
        assert_eq!(loaded.last_project, settings.last_project);
        assert_eq!(loaded.window, settings.window);
        assert_eq!(loaded.sidebar_width, Some(280.0));
        assert_eq!(loaded.pi_executable, settings.pi_executable);
        assert_eq!(loaded.nono_profile, settings.nono_profile);
        assert!(loaded.command_code_zdr);
        assert_eq!(
            loaded.chosen_thinking_for("opencode-go", "glm-x"),
            Some("low".to_string())
        );
        assert_eq!(
            loaded.draft_for(Path::new("/tmp/session.jsonl")),
            Some("half-written prompt")
        );

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn nono_profile_names_normalize_to_one_argv_token() {
        assert_eq!(normalize_nono_profile(""), None);
        assert_eq!(normalize_nono_profile("   "), None);
        assert_eq!(
            normalize_nono_profile("  nolabs-ai/pi  "),
            Some("nolabs-ai/pi".to_string())
        );
        assert_eq!(
            normalize_nono_profile("pi-local"),
            Some("pi-local".to_string())
        );
        // Whitespace would split the profile into extra arguments, and a
        // leading dash would be read as nono's own flag: both are off.
        assert_eq!(normalize_nono_profile("nolabs-ai/pi --rollback"), None);
        assert_eq!(normalize_nono_profile("--profile"), None);
    }

    #[test]
    fn theme_mode_round_trips_and_unknown_falls_back_to_system() {
        let root = fixture("theme-mode");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let settings = Settings {
            theme_mode: ThemeMode::Dark,
            sidebar_width: Some(300.0),
            ..Settings::default()
        };
        save_to(&path, &settings);
        let loaded = load_from(&path);
        assert_eq!(loaded.theme_mode, ThemeMode::Dark);
        assert_eq!(loaded.sidebar_width, Some(300.0));

        // A newer build's value loads as System instead of failing the file
        // and forgetting every other setting.
        std::fs::write(&path, r#"{"theme_mode":"Sepia"}"#).expect("write");
        let loaded = load_from(&path);
        assert_eq!(loaded.theme_mode, ThemeMode::System);

        // An old file without the field keeps its values and gains the
        // default: System on a light Mac changes nothing.
        std::fs::write(&path, r#"{"sidebar_width":280.0}"#).expect("write");
        let loaded = load_from(&path);
        assert_eq!(loaded.theme_mode, ThemeMode::System);
        assert_eq!(loaded.sidebar_width, Some(280.0));
        assert!(loaded.command_code_adapter);

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn an_old_settings_file_gains_the_default_plan() {
        let root = fixture("default-plan");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        // A settings file written before the plan field existed keeps its
        // values and gains the entry tier as the default.
        std::fs::write(&path, r#"{"command_code_zdr":true}"#).expect("write");
        let loaded = load_from(&path);
        assert_eq!(loaded.command_code_plan, "individual-go");
        assert!(loaded.command_code_zdr);

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn favourites_round_trip_and_toggle() {
        let root = fixture("favourites");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let mut settings = Settings::default();
        assert!(!settings.is_favourite("command-code", "claude-sonnet-5-5"));

        // Toggling on marks it; the stored choice keeps the display name.
        assert!(settings.toggle_favourite("command-code", "claude-sonnet-5-5", "Sonnet 5.5"));
        assert!(settings.is_favourite("command-code", "claude-sonnet-5-5"));
        assert_eq!(
            settings
                .favourite_models
                .get("command-code/claude-sonnet-5-5"),
            Some(&ModelChoice {
                provider: "command-code".to_string(),
                id: "claude-sonnet-5-5".to_string(),
                name: "Sonnet 5.5".to_string(),
            })
        );

        save_to(&path, &settings);
        let mut loaded = load_from(&path);
        assert!(loaded.is_favourite("command-code", "claude-sonnet-5-5"));

        // Toggling again clears it, and another model is unaffected.
        assert!(!loaded.toggle_favourite("command-code", "claude-sonnet-5-5", "Sonnet 5.5"));
        assert!(!loaded.is_favourite("command-code", "claude-sonnet-5-5"));
        assert!(loaded.favourite_models.is_empty());

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn hidden_sessions_round_trip_and_stay_bounded() {
        let root = fixture("hidden-sessions");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let mut settings = Settings::default();
        settings.hide_session(Path::new("/tmp/one.jsonl"));
        settings.hide_session(Path::new("/tmp/two.jsonl"));
        settings.hide_session(Path::new("/tmp/one.jsonl")); // re-hiding moves it to the newest slot
        assert_eq!(
            settings.hidden_sessions,
            vec![
                PathBuf::from("/tmp/two.jsonl"),
                PathBuf::from("/tmp/one.jsonl")
            ]
        );
        assert!(settings.is_session_hidden(Path::new("/tmp/two.jsonl")));
        assert!(settings.is_session_hidden(Path::new("/tmp/one.jsonl")));

        save_to(&path, &settings);
        let loaded = load_from(&path);
        assert_eq!(loaded.hidden_sessions, settings.hidden_sessions);

        // Bounded: the oldest entries fall off, the newest stay.
        let mut settings = Settings::default();
        for index in 0..(HIDDEN_SESSIONS_LIMIT + 5) {
            settings.hide_session(&PathBuf::from(format!("/tmp/session-{index}.jsonl")));
        }
        assert_eq!(settings.hidden_sessions.len(), HIDDEN_SESSIONS_LIMIT);
        assert!(!settings.is_session_hidden(Path::new("/tmp/session-0.jsonl")));
        assert!(settings.is_session_hidden(&PathBuf::from(format!(
            "/tmp/session-{}.jsonl",
            HIDDEN_SESSIONS_LIMIT + 4
        ))));

        // Forget restores them all at once.
        settings.forget_hidden_sessions();
        assert!(settings.hidden_sessions.is_empty());

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn settings_panel_state_round_trips_and_unknown_values_fall_back() {
        let root = fixture("settings-panel");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let settings = Settings {
            settings_page: SettingsPage::Diagnostics,
            reduce_motion: Some(true),
            send_key: SendKey::CommandReturn,
            default_thinking: Some("high".to_string()),
            ..Settings::default()
        };
        save_to(&path, &settings);
        let loaded = load_from(&path);
        assert_eq!(loaded.settings_page, SettingsPage::Diagnostics);
        assert_eq!(loaded.reduce_motion, Some(true));
        assert_eq!(loaded.send_key, SendKey::CommandReturn);
        assert_eq!(loaded.default_thinking.as_deref(), Some("high"));

        // Unknown values from a newer build load as the safe defaults
        // instead of failing the file, and every page has a stable key and
        // title for the nav.
        std::fs::write(
            &path,
            r#"{"settings_page":"Widgets","send_key":"gesture","default_thinking":"max"}"#,
        )
        .expect("write");
        let loaded = load_from(&path);
        assert_eq!(loaded.settings_page, SettingsPage::General);
        assert_eq!(loaded.send_key, SendKey::Return);
        assert_eq!(loaded.default_thinking.as_deref(), Some("max"));

        for page in [
            SettingsPage::General,
            SettingsPage::Composer,
            SettingsPage::Harnesses,
            SettingsPage::Sessions,
            SettingsPage::Diagnostics,
        ] {
            assert!(!page.key().is_empty());
            assert!(!page.title().is_empty());
        }

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn hidden_projects_round_trip_and_stay_bounded() {
        let root = fixture("hidden-projects");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let mut settings = Settings::default();
        settings.hide_project(Path::new("/tmp/alpha"));
        settings.hide_project(Path::new("/tmp/beta"));
        settings.hide_project(Path::new("/tmp/alpha")); // re-hiding moves it to the newest slot
        assert_eq!(
            settings.hidden_projects,
            vec![PathBuf::from("/tmp/beta"), PathBuf::from("/tmp/alpha")]
        );
        settings.unhide_project(Path::new("/tmp/beta"));
        assert!(!settings.is_project_hidden(Path::new("/tmp/beta")));
        assert!(settings.is_project_hidden(Path::new("/tmp/alpha")));

        save_to(&path, &settings);
        let loaded = load_from(&path);
        assert_eq!(loaded.hidden_projects, settings.hidden_projects);

        // Bounded: the oldest entries fall off, the newest stay.
        let mut settings = Settings::default();
        for index in 0..(HIDDEN_PROJECTS_LIMIT + 5) {
            settings.hide_project(&PathBuf::from(format!("/tmp/project-{index}")));
        }
        assert_eq!(settings.hidden_projects.len(), HIDDEN_PROJECTS_LIMIT);
        assert!(!settings.is_project_hidden(Path::new("/tmp/project-0")));
        assert!(settings.is_project_hidden(Path::new(&format!(
            "/tmp/project-{}",
            HIDDEN_PROJECTS_LIMIT + 4
        ))));

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn remembered_thinking_levels_round_trip() {
        let root = fixture("thinking-levels");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("thinking-levels.json");

        // Never fetched: nothing to show.
        assert!(levels_for(&path, "opencode-go", "glm-x").is_empty());

        remember_levels_in(
            &path,
            "opencode-go",
            "glm-x",
            &["off".to_string(), "low".to_string()],
        );
        remember_levels_in(&path, "openrouter", "kimi", &["high".to_string()]);
        assert_eq!(
            levels_for(&path, "opencode-go", "glm-x"),
            vec!["off".to_string(), "low".to_string()]
        );
        assert_eq!(
            levels_for(&path, "openrouter", "kimi"),
            vec!["high".to_string()]
        );
        // Another model has no entry, and re-remembering replaces.
        assert!(levels_for(&path, "nope", "none").is_empty());
        remember_levels_in(&path, "opencode-go", "glm-x", &["medium".to_string()]);
        assert_eq!(
            levels_for(&path, "opencode-go", "glm-x"),
            vec!["medium".to_string()]
        );

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn attachment_labels_are_kept_per_session_and_pruned() {
        let mut settings = Settings::default();
        let file = Path::new("/tmp/session-a.jsonl");
        settings.record_attachment_labels(file, 100, vec!["/tmp/one.png".to_string()]);
        settings.record_attachment_labels(
            Path::new("/tmp/session-b.jsonl"),
            200,
            vec!["/tmp/two.png".to_string()],
        );
        assert_eq!(
            settings.attachment_labels_for(file),
            vec![(100, vec!["/tmp/one.png".to_string()])]
        );
        // An empty send records nothing.
        settings.record_attachment_labels(file, 300, Vec::new());
        assert_eq!(settings.attachment_labels_for(file).len(), 1);
        for index in 0..400 {
            settings.record_attachment_labels(
                file,
                1_000 + index,
                vec![format!("/tmp/{index}.png")],
            );
        }
        assert_eq!(
            settings.attachment_labels.len(),
            ATTACHMENT_LABEL_LIMIT,
            "the oldest sends fall off"
        );
    }

    fn mark(project: &str, path: &str, status: char, size: u64, mtime_ms: u64) -> ReviewedMark {
        ReviewedMark {
            project: PathBuf::from(project),
            path: path.to_string(),
            status: status.to_string(),
            size,
            mtime_ms,
        }
    }

    #[test]
    fn reviewed_marks_are_bounded_and_keyed_by_project_and_path() {
        let mut settings = Settings::default();
        assert!(settings.toggle_reviewed(mark("/p", "a.rs", 'M', 10, 100)));
        assert!(!settings.toggle_reviewed(mark("/p", "a.rs", 'M', 10, 100)));
        assert!(!settings.is_reviewed(Path::new("/p"), "a.rs"));
        assert!(settings.toggle_reviewed(mark("/p", "a.rs", 'M', 10, 100)));
        assert!(settings.is_reviewed(Path::new("/p"), "a.rs"));
        // The same path under another project is a different mark.
        assert!(!settings.is_reviewed(Path::new("/q"), "a.rs"));
        for index in 0..600 {
            settings.toggle_reviewed(mark("/p", &format!("f{index}.rs"), 'M', 1, 1));
        }
        assert_eq!(settings.reviewed.len(), REVIEWED_LIMIT);
        assert!(settings.reviewed.iter().any(|m| m.path == "f599.rs"));
    }

    #[test]
    fn a_moved_file_loses_its_mark_and_an_untouched_one_keeps_it() {
        let mut settings = Settings::default();
        settings.toggle_reviewed(mark("/p", "same.rs", 'M', 10, 100));
        settings.toggle_reviewed(mark("/p", "moved.rs", 'M', 10, 100));
        settings.toggle_reviewed(mark("/p", "retyped.rs", 'M', 10, 100));
        settings.toggle_reviewed(mark("/q", "other.rs", 'M', 10, 100));
        let current = vec![
            ("same.rs".to_string(), 'M', 10, 100),
            ("moved.rs".to_string(), 'M', 12, 200),
            ("retyped.rs".to_string(), 'U', 10, 100),
        ];
        let dropped = settings.prune_reviewed(Path::new("/p"), &current);
        assert_eq!(dropped, 2);
        assert!(settings.is_reviewed(Path::new("/p"), "same.rs"));
        assert!(!settings.is_reviewed(Path::new("/p"), "moved.rs"));
        assert!(!settings.is_reviewed(Path::new("/p"), "retyped.rs"));
        // Another project's marks are untouched by this project's refresh.
        assert!(settings.is_reviewed(Path::new("/q"), "other.rs"));
    }

    #[test]
    fn drafts_are_pruned_to_the_most_recent_fifty() {
        let mut settings = Settings::default();
        for index in 0..60 {
            let file = PathBuf::from(format!("/tmp/session-{index}.jsonl"));
            settings.set_draft_at(&file, "draft", index as u64);
        }
        assert_eq!(settings.drafts.len(), DRAFT_LIMIT);
        assert!(
            settings
                .draft_for(Path::new("/tmp/session-0.jsonl"))
                .is_none(),
            "the oldest drafts are dropped"
        );
        assert!(
            settings
                .draft_for(Path::new("/tmp/session-59.jsonl"))
                .is_some(),
            "the newest drafts survive"
        );
    }

    #[test]
    fn a_blank_draft_removes_the_previous_one() {
        let mut settings = Settings::default();
        let file = Path::new("/tmp/session.jsonl");
        settings.set_draft(file, "text");
        settings.set_draft(file, "   ");
        assert!(settings.draft_for(file).is_none());
    }

    #[test]
    fn the_command_code_adapter_is_on_by_default_and_remembers_off() {
        assert!(Settings::default().command_code_adapter);

        let root = fixture("command-code");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");
        let settings = Settings {
            command_code_adapter: false,
            ..Settings::default()
        };
        save_to(&path, &settings);
        assert!(!load_from(&path).command_code_adapter);
        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn the_last_model_survives_a_round_trip_and_old_settings_load() {
        let root = fixture("last-model");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");

        let settings = Settings {
            last_model: Some(ModelChoice {
                provider: "opencode-go".to_string(),
                id: "kimi-k2".to_string(),
                name: "Kimi K2".to_string(),
            }),
            ..Settings::default()
        };
        save_to(&path, &settings);
        assert_eq!(load_from(&path).last_model, settings.last_model);

        // A settings file written before this field existed has no key.
        std::fs::write(
            &path,
            r#"{"last_project":"/tmp/project","command_code_adapter":true}"#,
        )
        .expect("write old settings");
        assert!(load_from(&path).last_model.is_none());

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn the_model_catalog_round_trips_through_its_own_file() {
        let root = fixture("models");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("models.json");

        let models = vec![
            ModelChoice {
                provider: "opencode-go".to_string(),
                id: "kimi-k2".to_string(),
                name: "Kimi K2".to_string(),
            },
            ModelChoice {
                provider: "command-code".to_string(),
                id: "deepseek/deepseek-v4.1-flash".to_string(),
                name: "deepseek/deepseek-v4.1-flash".to_string(),
            },
        ];
        save_models_to(&path, &models);
        assert_eq!(load_models_from(&path), models);

        // A truncated or foreign file simply means "no cache".
        std::fs::write(&path, "not json").expect("write garbage");
        assert!(load_models_from(&path).is_empty());

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn pins_toggle_and_survive_a_round_trip() {
        let root = fixture("pins");
        std::fs::create_dir_all(&root).expect("create fixture");
        let path = root.join("settings.json");
        let file = PathBuf::from("/tmp/pinned.jsonl");

        let mut settings = Settings::default();
        assert!(settings.toggle_pin(&file), "first toggle pins");
        assert!(settings.is_pinned(&file));
        save_to(&path, &settings);
        assert!(load_from(&path).is_pinned(&file), "pins persist");

        assert!(!settings.toggle_pin(&file), "second toggle unpins");
        assert!(!settings.is_pinned(&file));

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }
}
