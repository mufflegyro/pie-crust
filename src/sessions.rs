//! Read-only scan of pi's session directory.
//!
//! Pi owns the files; the sidebar only needs a header line, the newest
//! `session_info` name, the first user prompt, and the file's activity time.
//! Reads are bounded to a head and tail slice, and unchanged files are served
//! from a cache keyed by modification time and size.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::Value;

use crate::command_code;

const HEAD_BYTES: u64 = 128 * 1024;
const TAIL_BYTES: u64 = 64 * 1024;
/// How far into a file the head scan will go looking for the first user
/// prompt. pi writes a long system line before it (tens of KB), and a first
/// prompt carrying images is a line of megabytes, so the head bound alone
/// is not where the first prompt ends. The scan stops at the first prompt
/// once found; this is only the ceiling for files that never have one.
const FIRST_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;
const TITLE_CHARS: usize = 52;

/// Which agent runtime serves a chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    #[default]
    Pi,
    CommandCode,
}

/// The model a session was last using, as its own transcript records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionModel {
    pub provider: Option<String>,
    pub id: String,
}

#[derive(Clone, Debug)]
pub struct SessionMeta {
    pub file: PathBuf,
    /// Header id, else the file stem.
    pub id: String,
    /// Canonical project directory from the header, with the directory name as
    /// a lossy fallback when the header is unreadable.
    pub cwd: PathBuf,
    /// pi's own session name, from the newest `session_info` entry.
    pub name: Option<String>,
    pub first_message: Option<String>,
    pub updated: SystemTime,
    pub backend: Backend,
    /// Last model change or assistant message, so a reopened chat can show
    /// its model before `pi` starts.
    pub model: Option<SessionModel>,
}

impl SessionMeta {
    /// pi's name, else the first prompt, else the file stem.
    pub fn title(&self) -> String {
        if let Some(name) = self.name.as_deref().filter(|name| !name.trim().is_empty()) {
            return one_line(name, TITLE_CHARS);
        }
        if let Some(message) = self
            .first_message
            .as_deref()
            .filter(|message| !message.trim().is_empty())
        {
            return one_line(message, TITLE_CHARS);
        }
        let stem = self
            .file
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.id.clone());
        // pi names a fresh session file by its birth timestamp; that stem is
        // not a title anyone chose, and in a narrow sidebar it reads as
        // noise jammed against the time column.
        if is_pi_timestamp_stem(&stem) {
            "Untitled chat".to_string()
        } else {
            stem
        }
    }
}

/// Whether a file stem is pi's `YYYY-MM-DDTHH-MM-SS…` birth timestamp.
pub(crate) fn is_pi_timestamp_stem(stem: &str) -> bool {
    let bytes = stem.as_bytes();
    let digit = |index: usize| bytes.get(index).is_some_and(|byte| byte.is_ascii_digit());
    digit(0)
        && digit(1)
        && digit(2)
        && digit(3)
        && bytes.get(4) == Some(&b'-')
        && digit(5)
        && digit(6)
        && bytes.get(7) == Some(&b'-')
        && digit(8)
        && digit(9)
        && bytes.get(10) == Some(&b'T')
        && digit(11)
        && digit(12)
        && bytes.get(13) == Some(&b'-')
        && digit(14)
        && digit(15)
        && bytes.get(16) == Some(&b'-')
        && digit(17)
        && digit(18)
        && (bytes.len() == 19 || bytes.get(19) == Some(&b'-') || bytes.get(19) == Some(&b'_'))
}

/// One project directory and its sessions, newest activity first.
#[derive(Clone, Debug)]
pub struct ProjectGroup {
    pub path: PathBuf,
    pub name: String,
    pub sessions: Vec<SessionMeta>,
}

#[derive(Clone)]
struct Cached {
    modified: SystemTime,
    size: u64,
    meta: SessionMeta,
}

/// Scans `sessions_dir`, reusing metadata for files that have not changed.
pub struct SessionIndex {
    sessions_dir: PathBuf,
    /// Command Code's projects directory, when its chats are listed.
    command_code: Option<PathBuf>,
    cache: Mutex<HashMap<PathBuf, Cached>>,
}

impl SessionIndex {
    pub fn new(sessions_dir: PathBuf) -> Self {
        Self {
            sessions_dir,
            command_code: None,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Lists Command Code's chats beside pi's when the adapter is enabled.
    pub fn with_command_code(mut self, enabled: bool) -> Self {
        self.command_code = enabled.then(command_code::projects_root);
        self
    }

    /// For tests: scan Command Code chats from a fixture directory.
    #[cfg(test)]
    pub fn with_command_code_root(mut self, root: PathBuf) -> Self {
        self.command_code = Some(root);
        self
    }

    pub fn scan(&self) -> Vec<ProjectGroup> {
        let mut metas = Vec::new();
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        for file in self.files() {
            let Ok(metadata) = std::fs::metadata(&file) else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            let size = metadata.len();

            if let Some(cached) = cache.get(&file)
                && cached.modified == modified
                && cached.size == size
            {
                metas.push(cached.meta.clone());
                continue;
            }

            if let Some(meta) = self.parse(&file, modified, size) {
                cache.insert(
                    file.clone(),
                    Cached {
                        modified,
                        size,
                        meta: meta.clone(),
                    },
                );
                metas.push(meta);
            }
        }

        let live: std::collections::HashSet<&PathBuf> =
            metas.iter().map(|meta| &meta.file).collect();
        cache.retain(|file, _| live.contains(file));

        group(metas)
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut files = self.session_files();
        if let Some(root) = self.command_code.as_deref() {
            files.extend(command_code_files(root));
        }
        files
    }

    fn parse(&self, file: &Path, modified: SystemTime, size: u64) -> Option<SessionMeta> {
        let mut meta = parse_file(file, modified, size)?;
        if self
            .command_code
            .as_deref()
            .is_some_and(|root| file.starts_with(root))
        {
            meta.backend = Backend::CommandCode;
            // Command Code keeps the chat title beside the transcript.
            if let Some(title) = command_code::session_title(file) {
                meta.name = Some(title);
            }
        }
        Some(meta)
    }

    fn session_files(&self) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() {
                if is_session_file(&path) {
                    files.push(path);
                }
                continue;
            }
            if !kind.is_dir() {
                continue;
            }
            let Ok(children) = std::fs::read_dir(&path) else {
                continue;
            };
            for child in children.flatten() {
                let child_path = child.path();
                if child_path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
                {
                    files.push(child_path);
                }
            }
        }
        files
    }
}

/// `<home>/.commandcode/projects/<slug>/<id>.jsonl`, minus checkpoints.
fn command_code_files(root: &Path) -> Vec<PathBuf> {
    let Ok(projects) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for project in projects.flatten() {
        let Ok(kind) = project.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.to_string_lossy().contains(".checkpoints") {
                continue;
            }
            if is_session_file(&path) {
                files.push(path);
            }
        }
    }
    files
}

fn is_session_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
}

fn parse_file(file: &Path, modified: SystemTime, size: u64) -> Option<SessionMeta> {
    let mut reader = BufReader::new(std::fs::File::open(file).ok()?);
    let mut parsed = Parsed::default();

    // The head is read in complete lines: a fixed byte cut slices through
    // the first user line whenever it straddles the bound (pi's long system
    // line puts even a modest prompt near it, and image prompts blow past
    // it), and a sliced line parses as nothing — the chat then reads as
    // untitled until something else supplies a title. Lines are consumed
    // until the head bound is passed *and* the first prompt is in hand.
    let mut line = Vec::new();
    let mut read_bytes: u64 = 0;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(count) => read_bytes += count as u64,
        }
        parsed.ingest(&line, true);
        if (read_bytes > HEAD_BYTES && parsed.first_message.is_some())
            || read_bytes > FIRST_MESSAGE_BYTES
        {
            break;
        }
    }

    if size > HEAD_BYTES {
        let start = size.saturating_sub(TAIL_BYTES);
        if reader.seek(SeekFrom::Start(start)).is_ok() {
            // The tail only ever updates the name and model: its first user
            // line is a later prompt, not the first one, and adopting it as
            // the fallback title renames the chat to whatever came up last.
            let mut tail_line = Vec::new();
            loop {
                tail_line.clear();
                match reader.read_until(b'\n', &mut tail_line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                parsed.ingest(&tail_line, false);
            }
        }
    }

    let cwd = parsed.cwd.or_else(|| {
        file.parent()
            .and_then(Path::file_name)
            .and_then(|name| decode_directory_name(&name.to_string_lossy()))
    })?;

    let id = parsed.id.unwrap_or_else(|| {
        file.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    });

    Some(SessionMeta {
        file: file.to_path_buf(),
        id,
        cwd,
        name: parsed.name,
        first_message: parsed.first_message,
        updated: modified,
        backend: Backend::Pi,
        model: parsed.model,
    })
}

#[derive(Default)]
struct Parsed {
    id: Option<String>,
    cwd: Option<PathBuf>,
    name: Option<String>,
    first_message: Option<String>,
    model: Option<SessionModel>,
}

impl Parsed {
    /// `first_message` only counts from the head (`allow_first`): the tail
    /// slice starts mid-conversation, so a user line found there is a later
    /// prompt wearing the first one's place.
    fn ingest(&mut self, line: &[u8], allow_first: bool) {
        if line.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        match value["type"].as_str() {
            Some("session") => {
                if self.id.is_none() {
                    self.id = value["id"].as_str().map(str::to_string);
                    self.cwd = value["cwd"].as_str().map(PathBuf::from);
                }
            }
            Some("session_info") => {
                // A null name means pi cleared it; an absent field says nothing.
                if value.get("name").is_some() {
                    self.name = value["name"].as_str().map(str::to_string);
                }
            }
            Some("model_change") => {
                if let Some(id) = value["modelId"].as_str().filter(|id| !id.is_empty()) {
                    self.model = Some(SessionModel {
                        provider: value["provider"].as_str().map(str::to_string),
                        id: id.to_string(),
                    });
                }
            }
            Some("message") if value["message"]["role"].as_str() == Some("assistant") => {
                if let Some(id) = value["model"].as_str().filter(|id| !id.is_empty()) {
                    // An assistant message names the id but not the provider;
                    // keep the provider from a matching model change.
                    let provider = self
                        .model
                        .as_ref()
                        .filter(|model| model.id == id)
                        .and_then(|model| model.provider.clone());
                    self.model = Some(SessionModel {
                        provider,
                        id: id.to_string(),
                    });
                }
            }
            Some("message")
                if allow_first
                    && self.first_message.is_none()
                    && value["message"]["role"].as_str() == Some("user") =>
            {
                let text = message_text(&value["message"]["content"]);
                if !text.trim().is_empty() {
                    self.first_message = Some(text);
                }
            }
            _ => {}
        }
    }
}

/// Text of a user message, with images noted as `[image]`.
pub fn message_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| match block["type"].as_str() {
            Some("text") => block["text"].as_str().map(str::to_string),
            Some("image") => Some("[image]".to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Text blocks only, without the `[image]` placeholder [`message_text`] adds:
/// a hydrated row carries each image as an attachment marker the chip draws,
/// so the placeholder would print the attachment twice in its own bubble.
pub fn message_text_blocks(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| match block["type"].as_str() {
            Some("text") => block["text"].as_str().map(str::to_string),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `--Users-name-project--` → `/Users/name/project`. Lossy for paths that
/// contain hyphens, so it is only a fallback for unreadable headers.
fn decode_directory_name(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.strip_prefix("--")?.strip_suffix("--")?;
    if trimmed.is_empty() {
        return Some(PathBuf::from("/"));
    }
    Some(PathBuf::from(format!("/{}", trimmed.replace('-', "/"))))
}

/// Drops the groups whose folder is hidden. The rule lives here — not in the
/// sidebar — so it stays testable without a window, and because hiding is a
/// property of the folder path, a hidden project that gains sessions stays
/// hidden until it is unhidden.
/// Drops hidden project groups and hidden session rows. A group whose rows
/// are all hidden stays: the folder is still a project — hiding its sessions
/// is not hiding its folder.
pub fn without_hidden(
    groups: Vec<ProjectGroup>,
    hidden_projects: &[PathBuf],
    hidden_sessions: &[PathBuf],
) -> Vec<ProjectGroup> {
    if hidden_projects.is_empty() && hidden_sessions.is_empty() {
        return groups;
    }
    groups
        .into_iter()
        .filter(|group| !hidden_projects.contains(&group.path))
        .map(|mut group| {
            if !hidden_sessions.is_empty() {
                group
                    .sessions
                    .retain(|session| !hidden_sessions.contains(&session.file));
            }
            group
        })
        .collect()
}

fn group(metas: Vec<SessionMeta>) -> Vec<ProjectGroup> {
    let mut by_path: HashMap<PathBuf, Vec<SessionMeta>> = HashMap::new();
    for meta in metas {
        let canonical = std::fs::canonicalize(&meta.cwd).unwrap_or_else(|_| meta.cwd.clone());
        by_path.entry(canonical).or_default().push(meta);
    }

    let mut groups: Vec<ProjectGroup> = by_path
        .into_iter()
        .map(|(path, mut sessions)| {
            sessions.sort_by_key(|session| std::cmp::Reverse(session.updated));
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            ProjectGroup {
                path,
                name,
                sessions,
            }
        })
        .collect();

    groups.sort_by(|left, right| {
        let left_time = left.sessions.first().map(|session| session.updated);
        let right_time = right.sessions.first().map(|session| session.updated);
        right_time.cmp(&left_time)
    });
    groups
}

/// How many rows a sidebar section shows before "Show more" (pi-gui's
/// `THREAD_HISTORY_PREVIEW_LIMIT`).
pub const HISTORY_PREVIEW_LIMIT: usize = 5;

/// One recency bucket of the sidebar's Time grouping, in display order
/// (pi-gui's `RECENCY_BUCKET_ORDER` after its Pinned section).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecencyBucket {
    Today,
    Last7Days,
    Last30Days,
    Older,
}

impl RecencyBucket {
    pub const ORDER: [RecencyBucket; 4] = [
        RecencyBucket::Today,
        RecencyBucket::Last7Days,
        RecencyBucket::Last30Days,
        RecencyBucket::Older,
    ];

    /// The section heading.
    pub fn label(self) -> &'static str {
        match self {
            RecencyBucket::Today => "Today",
            RecencyBucket::Last7Days => "Last 7 Days",
            RecencyBucket::Last30Days => "Last 30 Days",
            RecencyBucket::Older => "Older",
        }
    }
}

/// The local calendar day (year, month, day) a time falls on.
fn local_day(time: SystemTime) -> (i32, i32, i32) {
    let seconds = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|age| age.as_secs() as i64)
        .unwrap_or(0);
    let mut broken_down = unsafe { std::mem::zeroed::<libc::tm>() };
    // SAFETY: `localtime_r` writes into the provided `tm`, and both
    // pointers are valid for the call (the `clock_time` precedent in
    // gpui-kit's format module).
    unsafe {
        libc::localtime_r(&seconds, &mut broken_down);
    }
    (
        broken_down.tm_year + 1900,
        broken_down.tm_mon + 1,
        broken_down.tm_mday,
    )
}

/// Whole days between two local calendar days (`to` minus `from`):
/// 0 on the same day, 1 the next. Computed by stepping day numbers
/// through the civil calendar so month lengths and DST cannot skew it.
fn days_between(from: (i32, i32, i32), to: (i32, i32, i32)) -> i64 {
    fn day_number((year, month, day): (i32, i32, i32)) -> i64 {
        // Howard Hinnant's days-from-civil.
        let year = if month <= 2 { year - 1 } else { year } as i64;
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let yoe = year - era * 400;
        let mp = (month + 9) % 12;
        let doy = (153 * mp as i64 + 2) / 5 + day as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    day_number(to) - day_number(from)
}

/// The recency bucket of one timestamp against `now`, pi-gui's
/// `recencyBucketer`: today from local midnight, then the last 7 and 30
/// midnights. A future timestamp is Today (clock skew reads as now);
/// a time before the epoch has no local day and lands in Older.
fn bucket_of(updated: SystemTime, now: SystemTime) -> RecencyBucket {
    if updated > now {
        return RecencyBucket::Today;
    }
    let age_days = days_between(local_day(updated), local_day(now));
    match age_days {
        ..=0 => RecencyBucket::Today,
        1..=7 => RecencyBucket::Last7Days,
        8..=30 => RecencyBucket::Last30Days,
        _ => RecencyBucket::Older,
    }
}

/// pi-gui's `compareByRecency`: newest activity first, title as the
/// tiebreak.
fn compare_recency(left: &SessionMeta, right: &SessionMeta) -> std::cmp::Ordering {
    right
        .updated
        .cmp(&left.updated)
        .then_with(|| left.title().cmp(&right.title()))
}

/// One section of the sidebar's Time grouping: its heading and its
/// sessions in display order (newest first).
#[derive(Clone, Debug)]
pub struct TimeSection {
    pub label: String,
    pub sessions: Vec<(PathBuf, SessionMeta)>,
}

/// Builds the Time grouping from the scanned groups, pi-gui's
/// `buildThreadSidebarModel` recency half: pinned sessions (visible
/// ones only) head the list and never reappear below; everything else
/// falls into its recency bucket. Each session carries its project
/// folder path so the row can select it and show its folder's name.
pub fn time_sections(
    groups: &[ProjectGroup],
    is_pinned: &dyn Fn(&Path) -> bool,
    now: SystemTime,
) -> Vec<TimeSection> {
    let mut pinned: Vec<(PathBuf, SessionMeta)> = Vec::new();
    let mut by_bucket: HashMap<RecencyBucket, Vec<(PathBuf, SessionMeta)>> = HashMap::new();
    for group in groups {
        for session in &group.sessions {
            let entry = (group.path.clone(), session.clone());
            if is_pinned(&session.file) {
                pinned.push(entry);
            } else {
                by_bucket
                    .entry(bucket_of(session.updated, now))
                    .or_default()
                    .push(entry);
            }
        }
    }
    let sort = |entries: &mut Vec<(PathBuf, SessionMeta)>| {
        entries.sort_by(|left, right| compare_recency(&left.1, &right.1));
    };
    let mut sections = Vec::new();
    if !pinned.is_empty() {
        sort(&mut pinned);
        sections.push(TimeSection {
            label: "Pinned".to_string(),
            sessions: pinned,
        });
    }
    for bucket in RecencyBucket::ORDER {
        if let Some(mut entries) = by_bucket.remove(&bucket) {
            sort(&mut entries);
            sections.push(TimeSection {
                label: bucket.label().to_string(),
                sessions: entries,
            });
        }
    }
    sections
}

/// pi-gui's `threadHistoryPreview`: the first [`HISTORY_PREVIEW_LIMIT`]
/// rows unless expanded. `selected` is always visible — the open chat
/// must never hide beyond the fold.
pub fn history_preview<T: Clone>(
    entries: &[T],
    expanded: bool,
    selected: Option<&T>,
    same: &dyn Fn(&T, &T) -> bool,
) -> Vec<T> {
    if expanded || entries.len() <= HISTORY_PREVIEW_LIMIT {
        return entries.to_vec();
    }
    let mut visible: Vec<T> = entries[..HISTORY_PREVIEW_LIMIT].to_vec();
    if let Some(selected) = selected
        && entries.iter().any(|entry| same(entry, selected))
        && !visible.iter().any(|entry| same(entry, selected))
    {
        visible.push(selected.clone());
    }
    visible
}

/// pi-gui's `hasUnseenSessionUpdate`: a session is unseen when it was
/// viewed before, is not running, and has activity newer than its read
/// watermark. `activity_ms`/`viewed_ms` are epoch milliseconds.
pub fn has_unseen_update(running: bool, activity_ms: u64, viewed_ms: Option<u64>) -> bool {
    if running {
        return false;
    }
    viewed_ms.is_some_and(|viewed| activity_ms > viewed)
}

/// pi-gui's `sessionIndicatorVariant` precedence for one row:
/// running beats failed beats unseen. The caller supplies the raw facts
/// so the rule stays testable without a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowIndicator {
    Running,
    Failed,
    Unseen,
    None,
}

pub fn row_indicator(running: bool, failed: bool, unseen: bool) -> RowIndicator {
    if running {
        RowIndicator::Running
    } else if failed {
        RowIndicator::Failed
    } else if unseen {
        RowIndicator::Unseen
    } else {
        RowIndicator::None
    }
}

/// Whether a session's activity is recent enough to show by default.
pub fn recent_activity(updated: SystemTime, now: SystemTime) -> bool {
    now.duration_since(updated)
        .map(|age| age <= std::time::Duration::from_secs(2 * 86_400))
        .unwrap_or(true)
}

/// The first non-empty line, shortened to `limit` characters.
pub fn one_line(text: &str, limit: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut shortened = String::new();
    for (count, character) in line.chars().enumerate() {
        if count == limit {
            shortened.push('…');
            break;
        }
        shortened.push(character);
    }
    shortened
}

/// Compact "time since" for a sidebar row.
pub fn relative_time(updated: SystemTime, now: SystemTime) -> String {
    let seconds = now
        .duration_since(updated)
        .map(|age| age.as_secs())
        .unwrap_or(0);
    match seconds {
        0..=44 => "now".to_string(),
        45..=3599 => format!("{}m", seconds / 60),
        3600..=86_399 => format!("{}h", seconds / 3600),
        86_400..=604_799 => format!("{}d", seconds / 86_400),
        604_800..=2_591_999 => format!("{}w", seconds / 604_800),
        2_592_000..=31_535_999 => format!("{}mo", seconds / 2_592_000),
        _ => format!("{}y", seconds / 31_536_000),
    }
}

/// How many of the newest messages are read for an instant transcript preview.
pub const PREVIEW_MESSAGES: usize = 250;

/// Reads the newest messages straight from a session file so a resumed session
/// can show its conversation while `pi` is still starting. The authoritative
/// `get_messages` response replaces this preview a moment later.
///
/// The read walks backwards in chunks until `limit` messages are
/// found — NOT a fixed byte tail. A fixed 4 MiB tail starves sessions
/// whose lines are huge (image payloads ~2 MiB each: the tail held
/// 18 of 385 messages, and the older-history gate, told the slice
/// was the whole history, never appeared). Chunked reads scale with
/// messages asked for, whatever their size.
pub fn preview_messages(file: &Path, limit: usize) -> Vec<Value> {
    messages_before(file, limit)
}

/// Every message in the session file — the export path, which wants the whole
/// history rather than the preview's bounded tail.
pub fn all_messages(file: &Path) -> Vec<Value> {
    let Ok(bytes) = std::fs::read(file) else {
        return Vec::new();
    };
    parse_session_lines(&bytes, usize::MAX)
}

/// How many messages the file holds after its newest compaction (a
/// compaction starts the context over, exactly as the readers treat
/// it). The older-history gate needs the true total when the preview
/// tail was capped; counting is a single streaming pass that retains
/// nothing but the counter.
pub fn message_count(file: &Path) -> usize {
    let Ok(handle) = std::fs::File::open(file) else {
        return 0;
    };
    let mut count = 0usize;
    for line in BufReader::new(handle).lines() {
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match value["type"].as_str() {
            Some("compaction") => count = 0,
            Some("message") if value.get("message").is_some() => count += 1,
            _ => {}
        }
    }
    count
}

/// The newest `limit` messages, read backwards in chunks until that
/// many are found (the older-history reveal; the preview uses it
/// too). The work scales with what is asked for: a 250-message read
/// of a 10 MB file stops once 250 are found; revealing everything
/// reads the whole file exactly once. A compaction still starts the
/// context over — if one is found, the read stops there with only
/// what followed it.
pub fn messages_before(file: &Path, limit: usize) -> Vec<Value> {
    const CHUNK: u64 = 256 * 1024;
    let Ok(metadata) = std::fs::metadata(file) else {
        return Vec::new();
    };
    let size = metadata.len();
    let Ok(mut reader) = std::fs::File::open(file) else {
        return Vec::new();
    };
    let mut collected: Vec<Value> = Vec::new();
    let mut end = size;
    let mut compacted = false;
    // The partial line at a chunk's head, carried into the next chunk
    // back where its first bytes wait: fragments stitch whole there.
    let mut carry: Vec<u8> = Vec::new();
    while end > 0 && collected.len() < limit {
        let start = end.saturating_sub(CHUNK);
        if reader.seek(std::io::SeekFrom::Start(start)).is_err() {
            break;
        }
        let mut bytes = vec![0u8; (end - start) as usize];
        if reader.read_exact(&mut bytes).is_err() {
            break;
        }
        if !carry.is_empty() {
            let mut joined = Vec::with_capacity(bytes.len() + carry.len());
            joined.extend_from_slice(&bytes);
            joined.extend_from_slice(&carry);
            bytes = joined;
            carry.clear();
        }
        let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
        if start > 0 && !lines.is_empty() {
            carry = lines.remove(0).to_vec();
        }
        let mut chunk_messages: Vec<Value> = Vec::new();
        for line in lines.iter().rev() {
            if line.trim_ascii().is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            match value["type"].as_str() {
                Some("compaction") => {
                    compacted = true;
                    break;
                }
                Some("message") => {
                    if let Some(message) = value.get("message") {
                        chunk_messages.push(message.clone());
                    }
                }
                _ => {}
            }
            if collected.len() + chunk_messages.len() >= limit {
                break;
            }
        }
        chunk_messages.reverse();
        collected = [chunk_messages, collected].concat();
        if compacted || start == 0 {
            break;
        }
        end = start;
    }
    if collected.len() > limit {
        collected.drain(..collected.len() - limit);
    }
    collected
}

/// The message records of a session file's lines, oldest first: a compaction
/// starts the context over, so it drops what came before, exactly as the
/// preview and the export both need it.
fn parse_session_lines(bytes: &[u8], limit: usize) -> Vec<Value> {
    let mut messages: Vec<Value> = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match value["type"].as_str() {
            Some("compaction") => {
                // The context after a compaction starts here; older messages
                // would be summarized away by pi anyway.
                messages.clear();
            }
            Some("message") => {
                if let Some(message) = value.get("message") {
                    messages.push(message.clone());
                }
            }
            _ => {}
        }
    }

    if messages.len() > limit {
        messages.drain(..messages.len() - limit);
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn project_group(name: &str) -> ProjectGroup {
        ProjectGroup {
            path: PathBuf::from(format!("/tmp/{name}")),
            name: name.to_string(),
            sessions: Vec::new(),
        }
    }

    fn meta(title: &str, age: Duration, now: SystemTime) -> SessionMeta {
        SessionMeta {
            file: PathBuf::from(format!("/tmp/{title}.jsonl")),
            id: title.to_string(),
            cwd: PathBuf::from("/tmp"),
            name: Some(title.to_string()),
            first_message: None,
            updated: now - age,
            backend: Backend::Pi,
            model: None,
        }
    }

    #[test]
    fn buckets_follow_local_midnights_not_rolling_windows() {
        let now = SystemTime::now();
        assert_eq!(bucket_of(now, now), RecencyBucket::Today);
        // Seven local days ago is still Last 7 Days; eight is Last 30.
        // (Subtracting whole days in seconds keeps the local time of
        // day, so the local-day age is exact.)
        assert_eq!(
            bucket_of(now - Duration::from_secs(7 * 86_400), now),
            RecencyBucket::Last7Days
        );
        assert_eq!(
            bucket_of(now - Duration::from_secs(8 * 86_400), now),
            RecencyBucket::Last30Days
        );
        assert_eq!(
            bucket_of(now - Duration::from_secs(30 * 86_400), now),
            RecencyBucket::Last30Days
        );
        assert_eq!(
            bucket_of(now - Duration::from_secs(31 * 86_400), now),
            RecencyBucket::Older
        );
        assert_eq!(
            bucket_of(now + Duration::from_secs(3600), now),
            RecencyBucket::Today,
            "clock skew ahead reads as today"
        );
        // The civil day count agrees across month and year boundaries.
        assert_eq!(days_between((2026, 12, 14), (2026, 12, 21)), 7);
        assert_eq!(days_between((2026, 1, 31), (2026, 2, 1)), 1);
        assert_eq!(days_between((2026, 12, 31), (2027, 1, 1)), 1);
        assert_eq!(days_between((2026, 12, 14), (2026, 12, 14)), 0);
    }

    #[test]
    fn time_sections_pin_first_then_bucket_newest_first() {
        let now = SystemTime::now();
        let pinned_file = PathBuf::from("/tmp/pinned.jsonl");
        let mut group = project_group("alpha");
        group.sessions = vec![
            meta("old", Duration::from_secs(40 * 86_400), now),
            meta("new", Duration::from_secs(60), now),
            meta("mid", Duration::from_secs(7 * 86_400), now),
        ];
        let mut pinned_meta = meta("pinned", Duration::from_secs(90 * 86_400), now);
        pinned_meta.file = pinned_file.clone();
        group.sessions.push(pinned_meta);
        let mut other = project_group("beta");
        other.sessions = vec![meta("beta-new", Duration::from_secs(30), now)];

        let sections = time_sections(&[group, other], &|file| file == pinned_file.as_path(), now);
        let labels: Vec<&str> = sections.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["Pinned", "Today", "Last 7 Days", "Older"]);
        // Pinned never reappears in its recency bucket.
        assert_eq!(sections[0].sessions.len(), 1);
        assert!(
            sections[1..]
                .iter()
                .all(|s| s.sessions.iter().all(|(_, m)| m.file != pinned_file))
        );
        // Today is global-recency across folders, beta-new (30 s) first.
        let today: Vec<&str> = sections[1]
            .sessions
            .iter()
            .map(|(_, m)| m.id.as_str())
            .collect();
        assert_eq!(today, ["beta-new", "new"]);
        // The folder path travels with each entry.
        assert_eq!(
            sections[1].sessions[0].0,
            PathBuf::from("/tmp/beta"),
            "group.path, canonical or not, is the entry's folder"
        );
    }

    #[test]
    fn previews_cap_at_five_and_always_show_the_selected() {
        let entries: Vec<u32> = (0..8).collect();
        let same = |a: &u32, b: &u32| a == b;
        assert_eq!(
            history_preview(&entries, false, None, &same),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(
            history_preview(&entries, true, None, &same),
            [0, 1, 2, 3, 4, 5, 6, 7]
        );
        assert_eq!(
            history_preview(&entries, false, Some(&6), &same),
            [0, 1, 2, 3, 4, 6],
            "the open chat is injected beyond the fold"
        );
        assert_eq!(
            history_preview(&entries, false, Some(&2), &same),
            [0, 1, 2, 3, 4],
            "an already-visible selection is not duplicated"
        );
    }

    #[test]
    fn unseen_needs_a_watermark_activity_and_idle() {
        assert!(
            !has_unseen_update(true, 200, Some(100)),
            "running suppresses"
        );
        assert!(
            !has_unseen_update(false, 200, None),
            "never viewed, never unseen"
        );
        assert!(
            !has_unseen_update(false, 100, Some(100)),
            "read through activity"
        );
        assert!(has_unseen_update(false, 200, Some(100)));
        assert_eq!(row_indicator(true, true, true), RowIndicator::Running);
        assert_eq!(row_indicator(false, true, true), RowIndicator::Failed);
        assert_eq!(row_indicator(false, false, true), RowIndicator::Unseen);
        assert_eq!(row_indicator(false, false, false), RowIndicator::None);
    }

    #[test]
    fn hidden_project_groups_are_dropped_and_the_rest_keep_order() {
        let groups = vec![
            project_group("keep"),
            project_group("hide-me"),
            project_group("also-keep"),
        ];
        let hidden = vec![PathBuf::from("/tmp/hide-me")];
        let shown = without_hidden(groups, &hidden, &[]);
        assert_eq!(
            shown
                .iter()
                .map(|group| group.name.as_str())
                .collect::<Vec<_>>(),
            vec!["keep", "also-keep"]
        );

        // Nothing hidden: the list passes through untouched.
        let groups = vec![project_group("a"), project_group("b")];
        assert_eq!(without_hidden(groups, &[], &[]).len(), 2);

        // A folder gaining sessions does not come back while hidden: the
        // filter applies to whatever the scan produced, every time.
        let mut fresh = project_group("hide-me");
        fresh.sessions = Vec::new();
        assert!(without_hidden(vec![fresh], &hidden, &[]).is_empty());
    }

    #[test]
    fn hidden_session_rows_drop_but_the_group_stays() {
        let meta = |file: &str| SessionMeta {
            file: PathBuf::from(file),
            id: file.trim_end_matches(".jsonl").to_string(),
            cwd: PathBuf::from("/tmp/keep"),
            name: None,
            first_message: None,
            updated: std::time::SystemTime::now(),
            backend: Backend::Pi,
            model: None,
        };
        let mut group = project_group("keep");
        group.sessions = vec![meta("/tmp/keep/a.jsonl"), meta("/tmp/keep/b.jsonl")];

        let shown = without_hidden(vec![group], &[], &[PathBuf::from("/tmp/keep/a.jsonl")]);
        assert_eq!(shown.len(), 1, "the folder is still a project");
        let files: Vec<_> = shown[0]
            .sessions
            .iter()
            .map(|row| row.file.clone())
            .collect();
        assert_eq!(files, vec![PathBuf::from("/tmp/keep/b.jsonl")]);
    }

    fn write_session(root: &Path, directory: &str, name: &str, body: &str) -> PathBuf {
        let dir = root.join(directory);
        std::fs::create_dir_all(&dir).expect("create session directory");
        let file = dir.join(name);
        std::fs::write(&file, body).expect("write session fixture");
        file
    }

    #[test]
    fn all_messages_reads_the_whole_file_and_honours_compaction() {
        let root = std::env::temp_dir().join(format!(
            "pie-crust-all-messages-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let one = r#"{"type":"message","message":{"role":"user","content":"before"}}"#;
        let junk = "not json at all";
        let two = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"reply"}]}}"#;
        let compaction = r#"{"type":"compaction"}"#;
        let three = r#"{"type":"message","message":{"role":"user","content":"after"}}"#;
        let file = write_session(
            &root,
            "--all--",
            "s.jsonl",
            &format!("{one}\n{junk}\n{two}\n{compaction}\n{three}\n"),
        );

        let messages = all_messages(&file);
        // Junk lines are skipped, and a compaction starts the context over —
        // the same rule the preview applies, over the whole file.
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"].as_str(), Some("user"));
        assert_eq!(messages[0]["content"].as_str(), Some("after"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn message_count_and_backward_reads_match_the_forward_read() {
        let root = std::env::temp_dir().join(format!(
            "pie-crust-backward-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        // 600 messages: the backward reader must chunk (256 KiB chunks
        // hold ~1,400 small lines here, so force several chunks by
        // padding each line) and still agree with the forward read.
        let pad = "x".repeat(1200);
        let mut lines = Vec::new();
        for index in 0..600 {
            lines.push(format!(
                "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"m{index} {pad}\"}}}}"
            ));
        }
        let file = write_session(
            &root,
            "--back--",
            "s.jsonl",
            &format!("{}\n", lines.join("\n")),
        );

        assert_eq!(message_count(&file), 600);
        let tail = messages_before(&file, 250);
        assert_eq!(tail.len(), 250);
        assert!(
            tail[0]["content"]
                .as_str()
                .expect("content")
                .starts_with("m350 ")
        );
        assert!(
            tail[249]["content"]
                .as_str()
                .expect("content")
                .starts_with("m599 ")
        );
        let all = messages_before(&file, usize::MAX);
        assert_eq!(all.len(), 600);
        assert_eq!(all, all_messages(&file));

        // A compaction bounds the backward read like the forward one.
        let compacted = format!(
            "{}\n{{\"type\":\"compaction\"}}\n{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"after\"}}}}\n",
            lines[..10].join("\n")
        );
        let file2 = write_session(&root, "--back2--", "c.jsonl", &compacted);
        assert_eq!(message_count(&file2), 1);
        let after = messages_before(&file2, 250);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["content"].as_str(), Some("after"));

        let _ = std::fs::remove_dir_all(&root);
    }

    fn set_modified(file: &Path, age: Duration) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(file)
            .expect("open fixture");
        file.set_modified(SystemTime::now() - age)
            .expect("set fixture time");
    }

    #[test]
    fn groups_sessions_by_project_and_names_them_like_pi() {
        let root = std::env::temp_dir().join(format!("pie-crust-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create fixture root");
        let alpha = root.join("alpha");
        let beta = root.join("beta");
        std::fs::create_dir_all(&alpha).expect("create alpha");
        std::fs::create_dir_all(&beta).expect("create beta");

        let named = serde_json::json!({
            "type": "session", "version": 3, "id": "alpha-id",
            "timestamp": "2026-11-27T10:00:00.000Z", "cwd": alpha.display().to_string()
        });
        let user = serde_json::json!({
            "type": "message", "id": "m1", "parentId": null,
            "timestamp": "2026-11-27T10:00:01.000Z",
            "message": { "role": "user", "content": "First alpha prompt", "timestamp": 1 }
        });
        let rename = serde_json::json!({
            "type": "session_info", "id": "m2", "parentId": "m1",
            "timestamp": "2026-11-27T10:00:02.000Z", "name": "Alpha work"
        });
        let alpha_file = write_session(
            &root,
            "--alpha--",
            "2026-11-27T10-00-00-000Z_alpha.jsonl",
            &format!("{named}\n{user}\n{rename}\n"),
        );

        let beta_header = serde_json::json!({
            "type": "session", "version": 3, "id": "beta-id",
            "timestamp": "2026-11-27T11:00:00.000Z", "cwd": beta.display().to_string()
        });
        let beta_user = serde_json::json!({
            "type": "message", "id": "b1", "parentId": null,
            "timestamp": "2026-11-27T11:00:01.000Z",
            "message": {
                "role": "user",
                "content": [
                    { "type": "text", "text": "Second beta prompt" },
                    { "type": "image", "data": "…", "mimeType": "image/png" }
                ],
                "timestamp": 2
            }
        });
        let beta_file = write_session(
            &root,
            "--beta--",
            "2026-11-27T11-00-00-000Z_beta.jsonl",
            &format!("{beta_header}\n{beta_user}\n"),
        );

        let broken_dir = "--Users-someone-hyphenated-project--";
        let broken_user = serde_json::json!({
            "type": "message", "id": "c1", "parentId": null,
            "timestamp": "2026-11-27T12:00:01.000Z",
            "message": { "role": "user", "content": "Broken header prompt", "timestamp": 3 }
        });
        let broken_file = write_session(
            &root,
            broken_dir,
            "2026-11-27T12-00-00-000Z_broken.jsonl",
            &format!("this first line is not JSON\n{broken_user}\n"),
        );

        set_modified(&alpha_file, Duration::from_secs(3600));
        set_modified(&beta_file, Duration::from_secs(10));
        set_modified(&broken_file, Duration::from_secs(600));

        let alpha_canonical = std::fs::canonicalize(&alpha).expect("canonical alpha");
        let index = SessionIndex::new(root.clone());
        let groups = index.scan();

        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].name, "beta", "newest activity sorts first");
        assert_eq!(
            groups[0].sessions[0].title(),
            "Second beta prompt",
            "the first user prompt is the fallback title"
        );

        let alpha_group = groups
            .iter()
            .find(|group| group.path == alpha_canonical)
            .expect("alpha group");
        assert_eq!(alpha_group.sessions[0].title(), "Alpha work");
        assert_eq!(alpha_group.sessions[0].id, "alpha-id");

        let broken_group = groups
            .iter()
            .find(|group| group.path == Path::new("/Users/someone/hyphenated/project"))
            .expect("decoded directory name group");
        assert_eq!(
            broken_group.sessions[0].title(),
            "Broken header prompt",
            "an unreadable header still finds the first prompt"
        );
        assert_eq!(
            broken_group.sessions[0].first_message.as_deref(),
            Some("Broken header prompt")
        );

        // A second scan reads from the mtime/size cache and stays stable.
        let again = index.scan();
        assert_eq!(again.len(), 3);

        std::fs::remove_dir_all(&root).expect("remove fixture root");
    }

    #[test]
    fn activity_older_than_two_days_is_not_recent() {
        let now = SystemTime::now();
        assert!(recent_activity(now, now));
        assert!(recent_activity(
            now - std::time::Duration::from_secs(86_400),
            now
        ));
        assert!(!recent_activity(
            now - std::time::Duration::from_secs(3 * 86_400),
            now
        ));
    }

    #[test]
    fn relative_time_is_compact() {
        let now = SystemTime::now();
        assert_eq!(relative_time(now, now), "now");
        assert_eq!(relative_time(now - Duration::from_secs(120), now), "2m");
        assert_eq!(relative_time(now - Duration::from_secs(7200), now), "2h");
        assert_eq!(relative_time(now - Duration::from_secs(172_800), now), "2d");
        assert_eq!(
            relative_time(now - Duration::from_secs(1_209_600), now),
            "2w"
        );
    }

    #[test]
    fn preview_reads_the_newest_messages_after_compaction() {
        let root = std::env::temp_dir().join(format!("pie-crust-preview-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create fixture");
        let file = root.join("session.jsonl");

        let mut lines = Vec::new();
        lines.push(
            serde_json::json!({
                "type": "session", "version": 3, "id": "s", "cwd": "/tmp"
            })
            .to_string(),
        );
        lines.push(
            serde_json::json!({
                "type": "message",
                "message": { "role": "user", "content": "summarized away" }
            })
            .to_string(),
        );
        lines
            .push(serde_json::json!({ "type": "compaction", "firstKeptEntryId": "x" }).to_string());
        for index in 0..300 {
            lines.push(
                serde_json::json!({
                    "type": "message",
                    "message": { "role": "user", "content": format!("message {index}") }
                })
                .to_string(),
            );
        }
        std::fs::write(&file, lines.join("\n")).expect("write fixture");

        let messages = preview_messages(&file, PREVIEW_MESSAGES);
        assert_eq!(messages.len(), PREVIEW_MESSAGES);
        assert_eq!(messages[0]["content"], "message 50");
        assert_eq!(messages[249]["content"], "message 299");

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn the_preview_fills_its_window_despite_huge_lines() {
        // Regression (user report, 2026-12-14): a 385-message session
        // whose lines carry ~2 MiB image payloads. The old fixed
        // 4 MiB tail held only 18 messages, so the preview painted
        // 18, stamped them as the whole history, and the
        // Load-older gate never appeared. The chunked read must
        // return a full 250-message window.
        let root = std::env::temp_dir().join(format!(
            "pie-crust-preview-huge-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let pad = "x".repeat(700_000);
        let mut lines = Vec::new();
        for index in 0..385 {
            lines.push(format!(
                "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"m{index} {pad}\"}}}}"
            ));
        }
        let file = write_session(
            &root,
            "--huge--",
            "s.jsonl",
            &format!("{}\n", lines.join("\n")),
        );
        assert_eq!(message_count(&file), 385);

        let preview = preview_messages(&file, PREVIEW_MESSAGES);
        assert_eq!(preview.len(), PREVIEW_MESSAGES, "the window fills");
        assert!(
            preview[0]["content"]
                .as_str()
                .expect("content")
                .starts_with("m135 ")
        );
        assert!(
            preview[249]["content"]
                .as_str()
                .expect("content")
                .starts_with("m384 ")
        );
        // And the gate's total honestly exceeds the window.
        assert_eq!(message_count(&file), 385);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn command_code_chats_list_beside_pi_chats() {
        let root = std::env::temp_dir().join(format!("pie-crust-scan-cc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pi_sessions = root.join("pi/sessions");
        let cc_root = root.join("commandcode/projects/users-fixture-project");
        std::fs::create_dir_all(&pi_sessions).expect("pi dir");
        std::fs::create_dir_all(&cc_root).expect("cc dir");
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("project dir");

        let cc_file = cc_root.join("abc.jsonl");
        let lines = [
            serde_json::json!({
                "type": "session", "id": "abc", "cwd": project.display().to_string()
            }),
            serde_json::json!({
                "type": "message",
                "message": { "role": "user", "content": [{ "type": "text", "text": "cc chat" }] }
            }),
        ]
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(&cc_file, lines).expect("cc transcript");
        std::fs::write(
            cc_root.join("abc.meta.json"),
            r#"{"title":"Command Code chat"}"#,
        )
        .expect("cc meta");
        // Checkpoints share the extension and must not become chats.
        std::fs::write(cc_root.join("abc.checkpoints.jsonl"), "").expect("checkpoints");

        let index = SessionIndex::new(pi_sessions)
            .with_command_code_root(root.join("commandcode/projects"));
        let groups = index.scan();
        let group = groups
            .iter()
            .find(|group| group.path == std::fs::canonicalize(&project).unwrap())
            .expect("project group");
        assert_eq!(group.sessions.len(), 1);
        assert_eq!(group.sessions[0].backend, Backend::CommandCode);
        assert_eq!(group.sessions[0].title(), "Command Code chat");

        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn a_session_remembers_the_model_it_last_used() {
        let root = std::env::temp_dir().join(format!("pie-crust-model-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create fixture root");
        let model_change = serde_json::json!({
            "type": "model_change", "id": "m1", "parentId": null,
            "timestamp": "2026-11-27T10:00:01.000Z",
            "provider": "opencode-go", "modelId": "kimi-k2"
        });
        let assistant = serde_json::json!({
            "type": "message", "id": "m2", "parentId": "m1",
            "timestamp": "2026-11-27T10:00:02.000Z",
            "model": "kimi-k2",
            "message": { "role": "assistant", "content": "hi", "timestamp": 1 }
        });
        let file = write_session(
            &root,
            "--model--",
            "2026-11-27T10-00-00-000Z_model.jsonl",
            &format!(
                "{model_change}
{assistant}
"
            ),
        );

        let groups = SessionIndex::new(root.clone()).scan();
        let meta = &groups[0].sessions[0];
        assert_eq!(
            meta.model,
            Some(SessionModel {
                provider: Some("opencode-go".to_string()),
                id: "kimi-k2".to_string(),
            }),
            "the assistant's id keeps the provider from the model change"
        );
        assert_eq!(meta.file, file);

        std::fs::remove_dir_all(&root).expect("remove fixture root");
    }

    #[test]
    fn title_falls_back_to_the_file_stem() {
        let meta = SessionMeta {
            file: PathBuf::from("/tmp/2026-11-27T12-00-00-000Z_broken.jsonl"),
            id: "broken-id".to_string(),
            cwd: PathBuf::from("/"),
            name: None,
            first_message: None,
            updated: SystemTime::now(),
            backend: Backend::Pi,
            model: None,
        };
        // pi's birth-timestamp stem is not a title: it reads as noise in
        // the sidebar (see a_timestamp_stem_reads_as_untitled_chat).
        assert_eq!(meta.title(), "Untitled chat");

        let mut meta = meta;
        meta.file = PathBuf::from("/tmp/broken.jsonl");
        assert_eq!(meta.title(), "broken");
    }

    #[test]
    fn a_timestamp_stem_reads_as_untitled_chat() {
        // The stem in the screenshot: an unnamed chat whose file was never
        // given a title, so the sidebar showed the birth timestamp itself.
        let mut meta = SessionMeta {
            file: PathBuf::from("/tmp/2026-12-12T16-45-46-863Z_01a2b3.jsonl"),
            id: "x".to_string(),
            cwd: PathBuf::from("/"),
            name: None,
            first_message: None,
            updated: SystemTime::now(),
            backend: Backend::Pi,
            model: None,
        };
        assert_eq!(meta.title(), "Untitled chat");

        // A real title still wins over the stem.
        meta.name = Some("Scoped feature".to_string());
        assert_eq!(meta.title(), "Scoped feature");

        // Only the leading stamp is pi's; a dated note keeps its stem.
        meta.name = None;
        meta.file = PathBuf::from("/tmp/2026-release-notes.jsonl");
        assert_eq!(meta.title(), "2026-release-notes");
        meta.file = PathBuf::from("/tmp/notes-2026-12-12T16-45.jsonl");
        assert_eq!(meta.title(), "notes-2026-12-12T16-45");
    }

    #[test]
    fn a_first_prompt_straddling_the_head_bound_still_titles_the_chat() {
        // pi's system line eats most of the head slice and a first prompt
        // with images is a line of megabytes: the user line starts inside
        // the head but ends far past it, its session_info follows past it,
        // and the tail holds only later prompts. A byte-sliced head dropped
        // the first prompt (untitled), the growing file pushed the name
        // into the head/tail gap (untitled again on switch-back), and the
        // tail supplied a later prompt as the title at settle.
        let root =
            std::env::temp_dir().join(format!("pie-crust-head-straddle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        let header = serde_json::json!({
            "type": "session", "id": "s", "cwd": "/tmp"
        })
        .to_string();
        let system = serde_json::json!({
            "type": "message",
            "message": { "role": "system", "content": "s".repeat(120_000) }
        })
        .to_string();
        let first_text = format!(
            "Initial prompt about migrating the parsers{}",
            "x".repeat(60_000)
        );
        let first_user = serde_json::json!({
            "type": "message",
            "message": { "role": "user", "content": first_text }
        })
        .to_string();
        let named = serde_json::json!({
            "type": "session_info", "name": "Initial name"
        })
        .to_string();
        let filler = serde_json::json!({
            "type": "message",
            "message": { "role": "assistant", "content": "y".repeat(4_000) }
        })
        .to_string();
        let later_user = serde_json::json!({
            "type": "message",
            "message": { "role": "user", "content": "Later follow-up about something else" }
        })
        .to_string();
        let mut body = format!("{header}\n{system}\n{first_user}\n{named}\n");
        for _ in 0..60 {
            body.push_str(&filler);
            body.push('\n');
        }
        body.push_str(&later_user);
        body.push('\n');
        let file = write_session(&root, "--tmp--", "big.jsonl", &body);
        let size = std::fs::metadata(&file).expect("metadata").len();
        assert!(
            size > HEAD_BYTES + TAIL_BYTES,
            "fixture spans head, gap and tail"
        );

        let meta = parse_file(&file, SystemTime::now(), size).expect("parsed");
        assert_eq!(
            meta.first_message
                .as_deref()
                .map(|text| &text[..text.find('x').unwrap_or(text.len())]),
            Some("Initial prompt about migrating the parsers"),
            "the first prompt is found whole, past the head bound"
        );
        assert_eq!(
            meta.title(),
            "Initial prompt about migrating the parsersxxxxxxxxxx…",
            "title is the initial prompt — not untitled, not the later follow-up"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
