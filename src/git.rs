//! The review pane's data layer: read-only git through the `git` binary.
//!
//! No git library — `std::process::Command` against a resolved binary, one
//! executable and no shell, the rule SCOPE.md §6 already sets for `pi` and
//! `cmd`. Every call carries `GIT_OPTIONAL_LOCKS=0`, so even `git status`
//! never refreshes (and rewrites) `.git/index`; nothing in this module
//! writes to the repository at all. The parsers are pure functions over
//! git's own output and are unit-tested without a window; the fixture
//! repos in the tests are built with `git` in a temp directory, never
//! checked in.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::storage::ReviewScope;

/// A listing beyond this many bytes is reported, never silently cut.
pub const LISTING_CAP: usize = 8 << 20;
/// One file's patch beyond this many bytes is cut, with a note the pane shows.
pub const PATCH_CAP: usize = 1 << 20;
/// Beyond this many changed files, the list is cut and a note is pinned.
pub const FILE_CAP: usize = 2_000;
/// How much of a failed command's stderr is kept for the error message;
/// the rest is drained and dropped so a chatty child cannot block on a
/// full pipe (nor grow memory past the cap).
const STDERR_CAP: usize = 64 << 10;
/// Cap for the one-line reads (repository root, branch, last subject):
/// past it the read is treated as failed rather than trusted half-cut.
const SMALL_OUTPUT_CAP: usize = 4 << 10;

/// The typed failures the pane maps to copy: a missing project, a folder
/// that is not a repository, a `git` that is not on the machine, an output
/// past a cap, and a command that failed for any other reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitError {
    NoProject,
    NotARepository,
    GitMissing(String),
    TooLarge(String),
    Failed(String),
}

impl GitError {
    /// Where `git` was looked for, for the `git not found` card.
    pub fn detail(&self) -> String {
        match self {
            GitError::NoProject => "Open a project folder first.".to_string(),
            GitError::NotARepository => "This folder is not inside a git repository.".to_string(),
            GitError::GitMissing(searched) => {
                format!("git was not found. Looked in: {searched}")
            }
            GitError::TooLarge(reason) => format!("Output too large: {reason}"),
            GitError::Failed(reason) => reason.clone(),
        }
    }
}

/// One changed path's entry kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Changed,
    Renamed,
    Unmerged,
    Untracked,
}

/// A changed path with its staged (`x`) and unstaged (`y`) state letters,
/// plus the file's size and mtime at refresh — the pair a reviewed mark
/// is pinned to, so a mark dies when the file moves on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    pub kind: EntryKind,
    pub path: String,
    /// A rename's original path: the NUL field after the path in v2.
    pub original: Option<String>,
    pub x: char,
    pub y: char,
    pub size: u64,
    pub mtime_ms: u64,
}

impl StatusEntry {
    /// The pane's single status letter: `M` `A` `D` `R` `C` `U` `!` `T`.
    pub fn letter(&self) -> char {
        letter(self.kind, self.x, self.y)
    }

    /// Whether the staged half is set (the letter draws muted when only X).
    pub fn staged(&self) -> bool {
        self.x != '.' && self.x != '?'
    }

    /// Whether the file carries an unstaged change. Untracked counts: it
    /// has nothing staged.
    pub fn unstaged(&self) -> bool {
        self.y != '.'
    }

    pub fn in_scope(&self, scope: ReviewScope) -> bool {
        match scope {
            ReviewScope::Uncommitted => true,
            ReviewScope::Unstaged => self.unstaged(),
            ReviewScope::Staged => self.staged(),
        }
    }
}

/// The status letter for one entry. The worktree half wins when both are
/// set — the file as it stands is what the reviewer reads.
pub fn letter(kind: EntryKind, x: char, y: char) -> char {
    match kind {
        EntryKind::Untracked => 'U',
        EntryKind::Unmerged => '!',
        EntryKind::Renamed => 'R',
        EntryKind::Changed => {
            if y != '.' {
                y
            } else if x != '.' {
                x
            } else {
                'M'
            }
        }
    }
}

/// Per-file added/removed counts. `binary` files report `-` in both columns
/// and are never decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumStat {
    pub added: u64,
    pub removed: u64,
    pub binary: bool,
}

/// The HEAD's shape: a branch name, a detached commit, or no commits yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BranchInfo {
    Named(String),
    Detached,
    NoCommits,
}

impl BranchInfo {
    /// The read-only detail line under the scope menu.
    pub fn label(&self) -> String {
        match self {
            BranchInfo::Named(name) => name.clone(),
            BranchInfo::Detached => "detached".to_string(),
            BranchInfo::NoCommits => "no commits yet".to_string(),
        }
    }
}

/// One refresh's whole read: the listing, the three numstat reads (the
/// two halves plus worktree-against-HEAD), the HEAD's shape, and the last
/// commit's subject for the empty card.
#[derive(Clone, Debug)]
pub struct ReviewData {
    pub root: PathBuf,
    pub project: PathBuf,
    pub branch: BranchInfo,
    pub entries: Vec<StatusEntry>,
    pub unstaged_counts: BTreeMap<String, NumStat>,
    pub staged_counts: BTreeMap<String, NumStat>,
    /// Worktree against HEAD: the Uncommitted scope's own comparison.
    /// Summing the two halves instead miscounts any file that was staged
    /// and then edited again — a line added, staged, then rewritten is
    /// not two additions.
    pub head_counts: BTreeMap<String, NumStat>,
    /// The file cap was hit: the pane pins a note at the top of the list.
    pub file_cap_hit: bool,
    pub last_subject: Option<String>,
}

impl ReviewData {
    pub fn scoped(&self, scope: ReviewScope) -> Vec<&StatusEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.in_scope(scope))
            .collect()
    }

    /// The numstat half a scope reads: staged for Staged, worktree-against-
    /// HEAD for Uncommitted, worktree-against-index for Unstaged.
    pub fn counts_for(&self, scope: ReviewScope, path: &str) -> Option<&NumStat> {
        match scope {
            ReviewScope::Staged => self.staged_counts.get(path),
            ReviewScope::Uncommitted => self.head_counts.get(path),
            ReviewScope::Unstaged => self.unstaged_counts.get(path),
        }
    }

    /// The scope's added/removed totals. Untracked files have no numstat
    /// entry: their counts ride in from the patch when the file is opened,
    /// and the pane adds those on top.
    pub fn totals(&self, scope: ReviewScope) -> (u64, u64) {
        let mut added = 0;
        let mut removed = 0;
        for entry in self.entries.iter().filter(|entry| entry.in_scope(scope)) {
            if let Some(counts) = self.counts_for(scope, &entry.path) {
                added += counts.added;
                removed += counts.removed;
            }
        }
        (added, removed)
    }
}

/// One `git` call's output, stdout already held to the caller's cap.
struct CappedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    /// Stdout ran past the cap; `stdout` holds its first `cap` bytes.
    stdout_truncated: bool,
    stderr: Vec<u8>,
}

/// Reads at most `cap` bytes from `reader`, draining (and dropping) the
/// rest so the writer never blocks on a full pipe. The returned flag
/// says whether anything past the cap was dropped — including a stream
/// that ends exactly one byte past it.
fn read_capped<R: Read>(reader: &mut R, cap: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            break;
        }
        if !truncated {
            let room = cap.saturating_add(1).saturating_sub(buf.len());
            if read > room {
                buf.extend_from_slice(&chunk[..room]);
                truncated = true;
            } else {
                buf.extend_from_slice(&chunk[..read]);
            }
        }
    }
    if buf.len() > cap {
        buf.truncate(cap);
        truncated = true;
    }
    Ok((buf, truncated))
}

/// The resolved `git` binary: from `PATH`, then the usual macOS locations.
pub struct Git {
    binary: PathBuf,
}

impl Git {
    pub fn locate() -> Result<Git, GitError> {
        let mut searched: Vec<String> = Vec::new();
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join("git");
                if candidate.is_file() {
                    return Ok(Git { binary: candidate });
                }
                searched.push(candidate.display().to_string());
            }
        }
        for candidate in [
            "/usr/bin/git",
            "/usr/local/bin/git",
            "/opt/homebrew/bin/git",
        ] {
            if Path::new(candidate).is_file() {
                return Ok(Git {
                    binary: PathBuf::from(candidate),
                });
            }
            searched.push(candidate.to_string());
        }
        Err(GitError::GitMissing(searched.join(", ")))
    }

    /// One read-only call, stdout held to `cap` bytes. `-C root` anchors
    /// it at the repository, the literal pathspecs keep a path from being
    /// read as a pattern, and the environment guarantees no index rewrite
    /// and no credential prompt. Output past the cap is drained and
    /// dropped (`stdout_truncated` says so) rather than buffered: the
    /// caller sees the first `cap` bytes and the child never blocks on a
    /// full pipe. Buffering the whole stream first, as `Command::output`
    /// does, is what let a huge untracked diff allocate the whole file
    /// before [`PATCH_CAP`] truncated it.
    fn run_capped(&self, root: &Path, args: &[&str], cap: usize) -> Result<CappedOutput, GitError> {
        let mut command = Command::new(&self.binary);
        command
            .arg("-C")
            .arg(root)
            .arg("--no-pager")
            .args(["--literal-pathspecs"])
            .args(["-c", "core.quotepath=false"])
            .args(["-c", "color.ui=false"])
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| GitError::Failed(format!("git failed to run: {error}")))?;
        // Stderr drains on its own thread (capped): a child writing both
        // streams at once would otherwise block on a full stderr pipe
        // while this thread blocks reading stdout.
        let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
        let stderr_thread = std::thread::spawn(move || {
            read_capped(&mut stderr_pipe, STDERR_CAP).map(|(bytes, _)| bytes)
        });
        let mut stdout_pipe = child.stdout.take().expect("stdout is piped");
        let stdout = read_capped(&mut stdout_pipe, cap);
        if stdout.is_err() {
            // Do not wait on a child blocked writing to the pipe we just
            // abandoned; kill it so `wait` below cannot hang.
            let _ = child.kill();
        }
        let status = child.wait();
        let stderr = stderr_thread
            .join()
            .unwrap_or_else(|_| Ok(Vec::new()))
            .unwrap_or_default();
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                return Err(GitError::Failed(format!("git failed to run: {error}")));
            }
        };
        let (stdout, stdout_truncated) = stdout
            .map_err(|error| GitError::Failed(format!("git failed to read git output: {error}")))?;
        Ok(CappedOutput {
            status,
            stdout,
            stdout_truncated,
            stderr,
        })
    }

    /// A listing command: capped at [`LISTING_CAP`], past which the caller
    /// is told, not shown a silent half.
    fn listing(&self, root: &Path, args: &[&str]) -> Result<String, GitError> {
        let output = self.run_capped(root, args, LISTING_CAP)?;
        if !output.status.success() {
            return Err(GitError::Failed(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        if output.stdout_truncated {
            return Err(GitError::TooLarge(format!(
                "the listing exceeded {} MiB",
                LISTING_CAP / (1 << 20)
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// The repository root containing `project`, or `NotARepository`.
    pub fn repo_root(&self, project: &Path) -> Result<PathBuf, GitError> {
        let output = self
            .run_capped(project, &["rev-parse", "--show-toplevel"], SMALL_OUTPUT_CAP)
            .map_err(|_| GitError::NotARepository)?;
        if !output.status.success() || output.stdout_truncated {
            return Err(GitError::NotARepository);
        }
        let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if root.is_empty() {
            return Err(GitError::NotARepository);
        }
        Ok(PathBuf::from(root))
    }

    /// HEAD's shape: no commits, detached, or a branch name.
    pub fn branch(&self, root: &Path) -> BranchInfo {
        let verified = self.run_capped(root, &["rev-parse", "--verify", "HEAD"], SMALL_OUTPUT_CAP);
        if !matches!(&verified, Ok(output) if output.status.success()) {
            return BranchInfo::NoCommits;
        }
        let named = self.run_capped(
            root,
            &["rev-parse", "--abbrev-ref", "HEAD"],
            SMALL_OUTPUT_CAP,
        );
        match named {
            Ok(output) if output.status.success() => {
                let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if name == "HEAD" {
                    BranchInfo::Detached
                } else {
                    BranchInfo::Named(name)
                }
            }
            // Unreachable in practice: `--verify HEAD` just succeeded.
            _ => BranchInfo::Detached,
        }
    }

    /// The last commit's subject, for the empty-state card.
    pub fn last_subject(&self, root: &Path) -> Option<String> {
        let output = self
            .run_capped(root, &["log", "-1", "--format=%s"], SMALL_OUTPUT_CAP)
            .ok()?;
        if !output.status.success() || output.stdout_truncated {
            return None;
        }
        let subject = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!subject.is_empty()).then_some(subject)
    }

    /// The working tree's changed paths, porcelain v2 with NUL separation.
    pub fn status(
        &self,
        root: &Path,
        pathspec: Option<&str>,
    ) -> Result<Vec<StatusEntry>, GitError> {
        let mut args = vec![
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--renames",
        ];
        if let Some(pathspec) = pathspec {
            args.push("--");
            args.push(pathspec);
        }
        let text = self.listing(root, &args)?;
        Ok(parse_porcelain_v2(&text))
    }

    /// One diff half's per-file counts. `-` in both columns is binary.
    /// `against_head` reads the worktree against HEAD with no `--cached`:
    /// the Uncommitted scope's own comparison, which the patch reads too.
    pub fn numstat(
        &self,
        root: &Path,
        pathspec: Option<&str>,
        cached: bool,
        against_head: bool,
    ) -> Result<BTreeMap<String, NumStat>, GitError> {
        let mut args = vec!["diff", "--numstat", "-z"];
        if against_head {
            args.push("HEAD");
        } else if cached {
            args.push("--cached");
        }
        if let Some(pathspec) = pathspec {
            args.push("--");
            args.push(pathspec);
        }
        let text = self.listing(root, &args)?;
        Ok(parse_numstat(&text))
    }

    /// One file's patch. An untracked file has no diff against the index:
    /// `--no-index` against `/dev/null` is the read, and its exit code 1
    /// means "differs" — success here.
    pub fn patch(
        &self,
        root: &Path,
        path: &str,
        mode: PatchMode,
        no_commits: bool,
    ) -> Result<Patch, GitError> {
        let absolute = root.join(path);
        let mut args: Vec<String> = vec![
            "diff".into(),
            "--no-color".into(),
            "--no-ext-diff".into(),
            "--unified=3".into(),
        ];
        let ok_codes: &[i32] = match mode {
            PatchMode::Untracked => {
                args.push("--no-index".into());
                args.push("--".into());
                args.push("/dev/null".into());
                args.push(absolute.display().to_string());
                &[0, 1]
            }
            PatchMode::Unstaged => {
                args.push("--".into());
                args.push(path.into());
                &[0]
            }
            PatchMode::Staged => {
                args.push("--cached".into());
                args.push("--".into());
                args.push(path.into());
                &[0]
            }
            PatchMode::AgainstHead => {
                // The unborn HEAD has nothing to compare against; the staged
                // half is the honest uncommitted view there.
                if no_commits {
                    args.push("--cached".into());
                } else {
                    args.push("HEAD".into());
                }
                args.push("--".into());
                args.push(path.into());
                &[0]
            }
        };
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        // The cap is enforced while reading: a huge untracked file's diff
        // is drained and dropped past it, never buffered whole. The lossy
        // conversion below then cuts at a byte cap, so a multi-byte
        // character straddling it becomes one replacement char at the
        // end instead of a panic.
        let output = self.run_capped(root, &arg_refs, PATCH_CAP)?;
        if !ok_codes.contains(&output.status.code().unwrap_or(-1)) {
            return Err(GitError::Failed(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        // The byte cap can land mid-character (and lossy conversion can
        // expand the straddling byte), so cut at the boundary just below
        // the cap — the invariant the pane and the test rely on.
        if text.len() > PATCH_CAP {
            let mut cut = PATCH_CAP;
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
        }
        let truncated = output.stdout_truncated;
        let binary = text.contains("Binary files") || text.contains("GIT binary patch");
        let (added, removed) = if binary {
            (0, 0)
        } else {
            let diff = gpui_kit::diff::parse_unified(&text);
            gpui_kit::diff::counts(&diff)
        };
        Ok(Patch {
            text,
            truncated,
            binary,
            added,
            removed,
        })
    }

    /// One refresh: the root, HEAD's shape, the listing with its per-file
    /// metadata, the three numstat reads, and the last subject.
    pub fn review_data(&self, project: &Path) -> Result<ReviewData, GitError> {
        let root = self.repo_root(project)?;
        // git reports the root canonicalized (macOS temp dirs are symlinks),
        // so the project is canonicalized before stripping: the pathspec is
        // the project's path relative to the root, or nothing when they are
        // the same folder.
        let canonical = project
            .canonicalize()
            .unwrap_or_else(|_| project.to_path_buf());
        let relative = canonical.strip_prefix(&root).ok();
        let pathspec = match relative {
            Some(relative) if !relative.as_os_str().is_empty() => {
                Some(relative.display().to_string())
            }
            _ => None,
        };
        let branch = self.branch(&root);
        let mut entries = self.status(&root, pathspec.as_deref())?;
        let mut file_cap_hit = false;
        if entries.len() > FILE_CAP {
            entries.truncate(FILE_CAP);
            file_cap_hit = true;
        }
        for entry in &mut entries {
            // The mark's pin: size and mtime of the file as it stands now.
            // A missing file (deleted) carries zeros; the mark dies with it.
            match std::fs::metadata(root.join(&entry.path)) {
                Ok(meta) => {
                    entry.size = meta.len();
                    entry.mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|age| age.as_millis() as u64)
                        .unwrap_or_default();
                }
                Err(_) => {
                    entry.size = 0;
                    entry.mtime_ms = 0;
                }
            }
        }
        let unstaged_counts = self.numstat(&root, pathspec.as_deref(), false, false)?;
        let staged_counts = self.numstat(&root, pathspec.as_deref(), true, false)?;
        // An unborn HEAD has nothing to diff against: the staged half is
        // the honest uncommitted reading there (the same fallback the
        // patch makes), so no extra read is spent.
        let head_counts = if matches!(branch, BranchInfo::NoCommits) {
            staged_counts.clone()
        } else {
            self.numstat(&root, pathspec.as_deref(), false, true)?
        };
        let last_subject = self.last_subject(&root);
        Ok(ReviewData {
            root,
            project: project.to_path_buf(),
            branch,
            entries,
            unstaged_counts,
            staged_counts,
            head_counts,
            file_cap_hit,
            last_subject,
        })
    }
}

/// Which comparison one file's diff reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchMode {
    /// The worktree against the index.
    Unstaged,
    /// The index against HEAD.
    Staged,
    /// The worktree against HEAD — the whole uncommitted change.
    AgainstHead,
    /// An untracked file: nothing to compare against but empty.
    Untracked,
}

/// One file's patch text with what the pane shows beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub text: String,
    /// The patch ran past [`PATCH_CAP`]; the pane shows a truncation note.
    pub truncated: bool,
    /// Git refused to decode it; the pane shows `Binary file`.
    pub binary: bool,
    pub added: u64,
    pub removed: u64,
}

/// Porcelain v2, NUL-separated: each record is NUL-terminated, and a
/// rename's original path is the field after the NUL that ends its new
/// path — a chunk that is not a record kind. `#` headers are dropped.
/// Fixed field counts make paths with spaces survive: the path is
/// everything after the kind's fixed columns, not the last token.
pub fn parse_porcelain_v2(text: &str) -> Vec<StatusEntry> {
    let mut entries: Vec<StatusEntry> = Vec::new();
    for chunk in text.split('\0') {
        if chunk.is_empty() || chunk.starts_with('#') {
            continue;
        }
        let mut chars = chunk.chars();
        let kind = chars.next().unwrap_or(' ');
        if !matches!(kind, '1' | '2' | 'u' | '?') {
            // A rename's original path: the field after the new path's
            // terminator, so it belongs to the record just parsed.
            if let Some(last) = entries.last_mut() {
                last.original = Some(chunk.to_string());
            }
            continue;
        }
        let tokens: Vec<&str> = chunk.split(' ').collect();
        let entry = match kind {
            '1' => (tokens.len() >= 9).then(|| StatusEntry {
                kind: EntryKind::Changed,
                path: tokens[8..].join(" ").to_string(),
                original: None,
                x: tokens[1].chars().next().unwrap_or('.'),
                y: tokens[1].chars().nth(1).unwrap_or('.'),
                size: 0,
                mtime_ms: 0,
            }),
            '2' => (tokens.len() >= 10).then(|| StatusEntry {
                kind: EntryKind::Renamed,
                path: tokens[9..].join(" ").to_string(),
                original: None,
                x: tokens[1].chars().next().unwrap_or('.'),
                y: tokens[1].chars().nth(1).unwrap_or('.'),
                size: 0,
                mtime_ms: 0,
            }),
            'u' => (tokens.len() >= 10).then(|| StatusEntry {
                kind: EntryKind::Unmerged,
                path: tokens[9..].join(" ").to_string(),
                original: None,
                x: tokens[1].chars().next().unwrap_or('.'),
                y: tokens[1].chars().nth(1).unwrap_or('.'),
                size: 0,
                mtime_ms: 0,
            }),
            '?' => (tokens.len() >= 2).then(|| StatusEntry {
                kind: EntryKind::Untracked,
                path: tokens[1..].join(" ").to_string(),
                original: None,
                x: '?',
                y: '?',
                size: 0,
                mtime_ms: 0,
            }),
            _ => None,
        };
        if let Some(entry) = entry {
            if entry.path.is_empty() {
                continue;
            }
            entries.push(entry);
        }
    }
    entries
}

/// `--numstat -z`: NUL-terminated records of `added\tremoved\tpath`. Both
/// counts `-` is a binary file. A rename record's path field is empty and
/// the next two NUL fields are the old and new paths, in that order
/// (`added\tremoved\t\0old\0new\0`, verified against git's own output);
/// the counts belong to the new path, which is the one the status entry
/// already carries.
pub fn parse_numstat(text: &str) -> BTreeMap<String, NumStat> {
    let mut counts = BTreeMap::new();
    let mut fields = text.split('\0').peekable();
    while let Some(record) = fields.next() {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.split('\t');
        let added_field = parts.next().unwrap_or("-");
        let removed_field = parts.next().unwrap_or("-");
        let binary = added_field == "-" && removed_field == "-";
        let added = parse_count(added_field).unwrap_or(0);
        let removed = parse_count(removed_field).unwrap_or(0);
        let declared = parts.next().unwrap_or("");
        let path = if declared.is_empty() {
            // A rename: consume the old and new path fields that follow,
            // and key under the new one. A truncated tail (no fields)
            // simply yields no entry.
            let _old = fields.next();
            match fields.next() {
                Some(new_path) if !new_path.is_empty() => new_path.to_string(),
                _ => continue,
            }
        } else {
            declared.to_string()
        };
        counts.insert(
            path,
            NumStat {
                added,
                removed,
                binary,
            },
        );
    }
    counts
}

fn parse_count(field: &str) -> Option<u64> {
    if field == "-" {
        None
    } else {
        field.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixture repository in a temp directory, removed on drop. Built
    /// with `git` itself — never checked in.
    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Repo {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "pie-crust-git-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Repo(dir)
        }

        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .args(args)
                .current_dir(&self.0)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).into_owned()
        }

        fn write(&self, path: &str, text: &str) {
            std::fs::write(self.0.join(path), text).unwrap();
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git() -> Git {
        Git::locate().expect("git is on this machine")
    }

    #[test]
    fn porcelain_v2_parses_all_four_kinds() {
        // Hand-built, NUL-separated: a changed entry, a rename whose
        // original rides in the next chunk, an unmerged entry, an untracked
        // file, and a `#` header.
        let text = concat!(
            "# branch.oid 6c1d5e\u{0}",
            "1 .M N... 100644 100644 100644 5+ 6+ src/app.rs\u{0}",
            "2 R. N 100644 100644 100644 a1 a2 R75 new.txt\u{0}old.txt\u{0}",
            "u DD N 100644 100644 100644 b1 b2 b3 conflict.rs\u{0}",
            "? notes.md\u{0}",
        );
        let entries = parse_porcelain_v2(text);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].kind, EntryKind::Changed);
        assert_eq!(entries[0].path, "src/app.rs");
        assert_eq!((entries[0].x, entries[0].y), ('.', 'M'));
        assert_eq!(entries[0].letter(), 'M');
        assert_eq!(entries[1].kind, EntryKind::Renamed);
        assert_eq!(entries[1].path, "new.txt");
        assert_eq!(entries[1].original.as_deref(), Some("old.txt"));
        assert_eq!(entries[1].letter(), 'R');
        assert_eq!(entries[2].kind, EntryKind::Unmerged);
        assert_eq!(entries[2].letter(), '!');
        assert_eq!(entries[3].kind, EntryKind::Untracked);
        assert_eq!(entries[3].path, "notes.md");
        assert_eq!(entries[3].letter(), 'U');
    }

    #[test]
    fn paths_with_spaces_and_non_ascii_survive() {
        let text = "1 .M N... 100644 100644 100644 1+ 2+ my notes/çä.txt\u{0}? 新 文件.md\u{0}";
        let entries = parse_porcelain_v2(text);
        assert_eq!(entries[0].path, "my notes/çä.txt");
        assert_eq!(entries[1].path, "新 文件.md");
    }

    #[test]
    fn letters_map_from_the_xy_pair() {
        assert_eq!(letter(EntryKind::Changed, '.', 'M'), 'M');
        assert_eq!(letter(EntryKind::Changed, 'M', '.'), 'M');
        assert_eq!(letter(EntryKind::Changed, 'A', '.'), 'A');
        assert_eq!(letter(EntryKind::Changed, 'D', 'D'), 'D');
        assert_eq!(letter(EntryKind::Changed, 'A', 'D'), 'D');
        assert_eq!(letter(EntryKind::Changed, 'T', '.'), 'T');
        assert_eq!(letter(EntryKind::Changed, 'C', '.'), 'C');
        assert_eq!(letter(EntryKind::Renamed, 'R', '.'), 'R');
        assert_eq!(letter(EntryKind::Unmerged, 'U', 'U'), '!');
        assert_eq!(letter(EntryKind::Untracked, '?', '?'), 'U');
    }

    #[test]
    fn numstat_parses_a_rename_record_under_the_new_path() {
        // `git diff --cached --numstat -z` for a staged rename with an
        // edit, byte for byte: the record's path field is empty and the
        // old/new paths follow as separate NUL fields.
        let text = "1\t0\t\u{0}old.txt\u{0}new.txt\u{0}3\t1\tplain.rs\u{0}";
        let counts = parse_numstat(text);
        assert_eq!(
            counts["new.txt"],
            NumStat {
                added: 1,
                removed: 0,
                binary: false
            }
        );
        assert!(!counts.contains_key("old.txt"));
        assert_eq!(counts["plain.rs"].added, 3);
    }

    #[test]
    fn numstat_parses_counts_dash_and_spaces() {
        let text = "3\t1\tsrc/app.rs\u{0}-\t-\tassets/logo.png\u{0}2\t2\tnew name.txt\u{0}";
        let counts = parse_numstat(text);
        assert_eq!(
            counts["src/app.rs"],
            NumStat {
                added: 3,
                removed: 1,
                binary: false
            }
        );
        assert_eq!(
            counts["assets/logo.png"],
            NumStat {
                added: 0,
                removed: 0,
                binary: true
            }
        );
        assert_eq!(
            counts["new name.txt"],
            NumStat {
                added: 2,
                removed: 2,
                binary: false
            }
        );
    }

    #[test]
    fn scopes_narrow_by_the_staged_and_unstaged_halves() {
        let data = ReviewData {
            root: PathBuf::from("/repo"),
            project: PathBuf::from("/repo"),
            branch: BranchInfo::Named("main".into()),
            entries: vec![
                StatusEntry {
                    kind: EntryKind::Changed,
                    path: "both.rs".into(),
                    original: None,
                    x: 'M',
                    y: 'M',
                    size: 1,
                    mtime_ms: 1,
                },
                StatusEntry {
                    kind: EntryKind::Changed,
                    path: "unstaged.rs".into(),
                    original: None,
                    x: '.',
                    y: 'M',
                    size: 1,
                    mtime_ms: 1,
                },
                StatusEntry {
                    kind: EntryKind::Changed,
                    path: "staged.rs".into(),
                    original: None,
                    x: 'A',
                    y: '.',
                    size: 1,
                    mtime_ms: 1,
                },
                StatusEntry {
                    kind: EntryKind::Untracked,
                    path: "new.md".into(),
                    original: None,
                    x: '?',
                    y: '?',
                    size: 1,
                    mtime_ms: 1,
                },
            ],
            unstaged_counts: BTreeMap::from([
                (
                    "both.rs".to_string(),
                    NumStat {
                        added: 1,
                        removed: 0,
                        binary: false,
                    },
                ),
                (
                    "unstaged.rs".to_string(),
                    NumStat {
                        added: 2,
                        removed: 1,
                        binary: false,
                    },
                ),
            ]),
            staged_counts: BTreeMap::from([
                (
                    "both.rs".to_string(),
                    NumStat {
                        added: 3,
                        removed: 0,
                        binary: false,
                    },
                ),
                (
                    "staged.rs".to_string(),
                    NumStat {
                        added: 4,
                        removed: 0,
                        binary: false,
                    },
                ),
            ]),
            // Worktree-against-HEAD, as git would report it: both.rs's
            // staged-then-edited change is one net change, not 1+3.
            head_counts: BTreeMap::from([
                (
                    "both.rs".to_string(),
                    NumStat {
                        added: 2,
                        removed: 1,
                        binary: false,
                    },
                ),
                (
                    "unstaged.rs".to_string(),
                    NumStat {
                        added: 2,
                        removed: 1,
                        binary: false,
                    },
                ),
                (
                    "staged.rs".to_string(),
                    NumStat {
                        added: 4,
                        removed: 0,
                        binary: false,
                    },
                ),
            ]),
            file_cap_hit: false,
            last_subject: None,
        };
        assert_eq!(data.scoped(ReviewScope::Uncommitted).len(), 4);
        assert_eq!(data.scoped(ReviewScope::Unstaged).len(), 3);
        assert_eq!(data.scoped(ReviewScope::Staged).len(), 2);
        assert_eq!(data.totals(ReviewScope::Unstaged), (3, 1));
        assert_eq!(data.totals(ReviewScope::Staged), (7, 0));
        // Uncommitted reads its own HEAD comparison, never the sum of the
        // halves: 2+2+4 added, 1+1 removed.
        assert_eq!(data.totals(ReviewScope::Uncommitted), (8, 2));
    }

    #[test]
    fn a_fixture_repo_reports_changed_untracked_and_deleted() {
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.write("keep.txt", "same\n");
        repo.write("gone.txt", "bye\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "one"]);
        repo.write("keep.txt", "same\nmore\n");
        std::fs::remove_file(repo.0.join("gone.txt")).unwrap();
        repo.write("fresh.md", "# new\n");

        let data = git().review_data(&repo.0).unwrap();
        assert_eq!(data.branch, BranchInfo::Named("main".into()));
        let letters: BTreeMap<&str, char> = data
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.letter()))
            .collect();
        assert_eq!(letters["keep.txt"], 'M');
        assert_eq!(letters["gone.txt"], 'D');
        assert_eq!(letters["fresh.md"], 'U');
        assert_eq!(data.unstaged_counts["keep.txt"].added, 1);
        assert_eq!(data.last_subject.as_deref(), Some("one"));
    }

    #[test]
    fn listing_status_leaves_the_index_untouched() {
        // The read-only guarantee, checked by mtime: without
        // GIT_OPTIONAL_LOCKS=0 a status refresh rewrites `.git/index`.
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.write("a.txt", "a\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "one"]);
        let index = repo.0.join(".git/index");
        let before = std::fs::metadata(&index).unwrap().modified().unwrap();
        let data = git().review_data(&repo.0).unwrap();
        assert!(!data.entries.is_empty() || data.entries.is_empty());
        let after = std::fs::metadata(&index).unwrap().modified().unwrap();
        assert_eq!(before, after, "the index must not be rewritten by a read");
    }

    #[test]
    fn a_repository_with_no_commits_is_reported() {
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.write("staged.txt", "new\n");
        repo.git(&["add", "."]);
        let data = git().review_data(&repo.0).unwrap();
        assert_eq!(data.branch, BranchInfo::NoCommits);
        assert_eq!(data.entries[0].letter(), 'A');
        assert_eq!(data.staged_counts["staged.txt"].added, 1);
        assert_eq!(data.last_subject, None);
    }

    #[test]
    fn a_nested_project_reads_only_its_own_changes() {
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.write("root.txt", "root\n");
        std::fs::create_dir_all(repo.0.join("pkg")).unwrap();
        repo.write("pkg/inner.txt", "inner\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "one"]);
        repo.write("root.txt", "root changed\n");
        repo.write("pkg/inner.txt", "inner changed\n");
        let data = git().review_data(&repo.0.join("pkg")).unwrap();
        // The listing is filtered to the project's subtree; the paths are
        // the repository's own, which is what every command here reads.
        assert_eq!(data.entries.len(), 1);
        assert_eq!(data.entries[0].path, "pkg/inner.txt");
    }

    #[test]
    fn an_untracked_file_reads_its_whole_patch() {
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.write("seed.txt", "seed\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "one"]);
        repo.write("new.txt", "one\nTwo\nThree\n");
        let git = git();
        let root = git.repo_root(&repo.0).unwrap();
        let patch = git
            .patch(&root, "new.txt", PatchMode::Untracked, false)
            .unwrap();
        assert!(!patch.binary);
        assert_eq!((patch.added, patch.removed), (3, 0));
    }

    #[test]
    fn a_staged_then_edited_file_counts_against_head_once() {
        // The Uncommitted totals must match `git diff HEAD`, which is the
        // patch the scope shows — not the staged and unstaged halves
        // added together (a line staged, then rewritten, is not two
        // additions; a staged deletion is not an addition).
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.write("f.txt", "a\nb\nc\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "one"]);
        repo.write("f.txt", "a\n");
        repo.git(&["add", "f.txt"]);
        repo.write("f.txt", "a\nA2\n");

        let data = git().review_data(&repo.0).unwrap();
        // HEAD read: 1 added, 2 removed. The summed halves would say
        // 3 added, 0 removed.
        assert_eq!(data.totals(ReviewScope::Uncommitted), (1, 2));
        assert_eq!(data.head_counts["f.txt"].added, 1);
        assert_eq!(data.head_counts["f.txt"].removed, 2);
    }

    #[test]
    fn a_staged_rename_with_an_edit_counts_under_its_new_path() {
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        let body: String = (1..=20).map(|n| format!("{n}\n")).collect();
        repo.write("old.txt", &body);
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "one"]);
        repo.git(&["mv", "old.txt", "new.txt"]);
        repo.write("new.txt", &format!("{body}EXTRA\n"));
        repo.git(&["add", "new.txt"]);

        let data = git().review_data(&repo.0).unwrap();
        let counts = data.staged_counts.get("new.txt").expect("rename counts");
        assert_eq!((counts.added, counts.removed), (1, 0));
        assert_eq!(data.totals(ReviewScope::Staged), (1, 0));
    }

    #[test]
    fn a_patch_past_the_cap_cuts_at_a_char_boundary() {
        // A large file whose 1 MiB cut lands inside a multi-byte
        // character must truncate (flagged), never panic the task.
        let repo = Repo::new();
        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.write("seed.txt", "seed\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "one"]);
        // ~1.1 MiB of two-byte characters: every other byte offset is
        // mid-character, so the cap straddles one with certainty.
        let big = "é".repeat((PATCH_CAP / 2) + 10_000);
        repo.write("big.txt", &big);

        let git = git();
        let root = git.repo_root(&repo.0).unwrap();
        let patch = git
            .patch(&root, "big.txt", PatchMode::Untracked, false)
            .unwrap();
        assert!(patch.truncated);
        assert!(patch.text.is_char_boundary(patch.text.len()));
        assert!(
            patch.text.len() <= PATCH_CAP,
            "len {} past the cap",
            patch.text.len()
        );
        // The header survives the cut: the pane shows the start of the
        // patch, not a hole.
        assert!(patch.text.starts_with("diff --git"));
    }

    #[test]
    fn read_capped_keeps_only_the_cap_and_reports_the_cut() {
        // Under the cap: everything, no flag.
        let (bytes, truncated) = read_capped(&mut std::io::Cursor::new(b"abc"), 8).unwrap();
        assert_eq!(bytes, b"abc");
        assert!(!truncated);
        // Exactly at the cap: everything, no flag.
        let (bytes, truncated) = read_capped(&mut std::io::Cursor::new(b"abcd"), 4).unwrap();
        assert_eq!(bytes, b"abcd");
        assert!(!truncated, "an exactly-full stream is not truncated");
        // One byte past: the cap is kept and the cut is reported (the
        // boundary the old char-length check could not see).
        let (bytes, truncated) = read_capped(&mut std::io::Cursor::new(b"abcde"), 4).unwrap();
        assert_eq!(bytes, b"abcd");
        assert!(truncated);
        // Far past: storage stays bounded however long the stream runs.
        let huge = vec![b'x'; 1_000_000];
        let (bytes, truncated) = read_capped(&mut std::io::Cursor::new(huge), 1024).unwrap();
        assert_eq!(bytes.len(), 1024);
        assert!(truncated);
    }
}
