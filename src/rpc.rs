//! One `pi --mode rpc` child and its JSONL transport.
//!
//! Stdout is protocol only, split strictly on LF with an optional preceding CR.
//! Stderr is diagnostics only: it never affects the stream, and the last lines
//! are handed over when the child exits.

use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};

#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use futures::SinkExt as _;
use futures::channel::mpsc;
use serde_json::Value;

/// How many stderr lines are kept for an exit report.
const STDERR_LINES: usize = 40;
/// How long pi gets to exit after its stdin closes before it is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// How long the exit report waits for the stderr collector to finish.
const EXIT_STDERR_GRACE: Duration = Duration::from_millis(500);

/// A message from the child, in arrival order.
pub enum RpcMessage {
    /// One parsed JSONL record.
    Record(Value),
    /// A line that was not valid JSON; reported, never fatal.
    Malformed(String),
    /// One stderr line from the child, forwarded live. Only sandboxed
    /// chats opt in: nono's banner and summaries ride stderr, and the app
    /// collects them as diagnostics (the transcript stays clean).
    /// Unscreened pi stderr keeps the buffered-tail-only behaviour (see
    /// `Exited`).
    Stderr(String),
    /// stdout closed, which means the child is gone.
    Exited { stderr_tail: String },
}

/// The most bytes a single record may occupy before the stream is cut at the
/// next line break. A child that never emits a newline must not grow this
/// buffer without bound.
const MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;

/// Splits an arbitrary byte stream into JSONL records.
///
/// Records end at LF only. A trailing CR is stripped, empty lines are skipped,
/// and multi-byte UTF-8 may be split across any two pushes because records are
/// reassembled as bytes before they are parsed.
#[derive(Default)]
pub struct JsonlDecoder {
    pending: Vec<u8>,
    /// Bytes of `pending` already checked for a newline, so a long partial
    /// record is not rescanned from offset zero on every read.
    examined: usize,
    /// Set after a record blew the size cap: bytes are discarded up to and
    /// including the next line break before normal splitting resumes.
    skipping: bool,
}

impl JsonlDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        if self.skipping {
            return self.skip(bytes);
        }
        self.pending.extend_from_slice(bytes);
        let records = self.drain_lines();
        if self.pending.len() > MAX_PENDING_BYTES {
            self.pending.clear();
            self.examined = 0;
            self.skipping = true;
        }
        records
    }

    /// Drains the complete lines now in `pending`, scanning only past what
    /// earlier pushes already examined.
    fn drain_lines(&mut self) -> Vec<Vec<u8>> {
        let mut records = Vec::new();
        while let Some(offset) = self.pending[self.examined..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let end = self.examined + offset;
            let mut line: Vec<u8> = self.pending.drain(..=end).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if !line.is_empty() {
                records.push(line);
            }
            self.examined = 0;
        }
        self.examined = self.pending.len();
        records
    }

    /// Discards bytes up to and including the next line break; whatever
    /// follows belongs to a fresh record.
    fn skip(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        match bytes.iter().position(|byte| *byte == b'\n') {
            None => Vec::new(),
            Some(end) => {
                self.skipping = false;
                let rest = bytes.split_at(end + 1).1;
                self.push(rest)
            }
        }
    }
}

/// The child process and the stdin writer feeding it.
pub struct PiProcess {
    commands: Option<std_mpsc::Sender<String>>,
    child: Option<Child>,
    /// Kill the child's whole process group instead of only the direct
    /// child. Set for sandboxed chats, whose direct child is nono's
    /// supervisor: killing only it would orphan the sandboxed pi.
    group_kill: bool,
    /// A handle on this child's record stream, so another backend serving the
    /// same chat can emit records the app already knows how to render.
    records: mpsc::Sender<RpcMessage>,
}

impl PiProcess {
    #[cfg(test)]
    pub(crate) fn spawn(command: Command) -> std::io::Result<(Self, mpsc::Receiver<RpcMessage>)> {
        Self::spawn_inner(command, false, false)
    }

    /// Spawns like the plain test-only `spawn`, but termination can kill
    /// the child's whole process group (see the `group_kill` field), and
    /// stderr lines can be forwarded live (sandboxed chats: nono's
    /// banner/summary rides stderr and is collected as diagnostics).
    pub(crate) fn spawn_grouped(
        command: Command,
        group_kill: bool,
        stderr_diagnostics: bool,
    ) -> std::io::Result<(Self, mpsc::Receiver<RpcMessage>)> {
        Self::spawn_inner(command, group_kill, stderr_diagnostics)
    }

    fn spawn_inner(
        mut command: Command,
        group_kill: bool,
        stderr_diagnostics: bool,
    ) -> std::io::Result<(Self, mpsc::Receiver<RpcMessage>)> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin = child.stdin.take().ok_or_else(missing_pipe)?;
        let stdout = child.stdout.take().ok_or_else(missing_pipe)?;
        let stderr = child.stderr.take().ok_or_else(missing_pipe)?;

        let (commands, command_receiver) = std_mpsc::channel::<String>();
        thread::spawn(move || write_commands(stdin, command_receiver));

        let stderr_tail = Arc::new(Mutex::new(String::new()));

        let (sender, receiver) = mpsc::channel(1024);
        let records = sender.clone();
        // The collector signals when it is finished, so the exit report can
        // wait for the child's last stderr lines instead of racing them.
        let (stderr_done, stderr_finished) = std_mpsc::channel::<()>();
        thread::spawn({
            let stderr_tail = stderr_tail.clone();
            let diagnostics = stderr_diagnostics.then(|| sender.clone());
            move || {
                collect_stderr(stderr, stderr_tail, diagnostics);
                let _ = stderr_done.send(());
            }
        });
        thread::spawn(move || read_records(stdout, sender, stderr_tail, stderr_finished));

        Ok((
            Self {
                commands: Some(commands),
                child: Some(child),
                group_kill,
                records,
            },
            receiver,
        ))
    }

    /// A sender into this child's record stream.
    pub fn records(&self) -> mpsc::Sender<RpcMessage> {
        self.records.clone()
    }

    /// One command, encoded as a single line. U+2028/U+2029 are valid inside
    /// JSON strings but are record separators for some line readers, so they
    /// are escaped out.
    pub fn command_line(command: &Value) -> String {
        let mut line = command.to_string();
        if line.contains(['\u{2028}', '\u{2029}']) {
            line = line
                .replace('\u{2028}', "\\u2028")
                .replace('\u{2029}', "\\u2029");
        }
        line
    }

    /// Queues one JSON record for pi.
    pub fn send(&self, command: Value) -> Result<(), String> {
        let line = Self::command_line(&command);
        self.commands
            .as_ref()
            .ok_or_else(|| "pi has stopped".to_string())?
            .send(line)
            .map_err(|_| "pi does not accept input".to_string())
    }

    /// Kills the child immediately. Used when the user switches sessions: the
    /// old process has nothing to flush, and waiting for an orderly exit made
    /// every switch feel half a second slower.
    pub fn terminate(&mut self) {
        self.commands.take();
        if let Some(mut child) = self.child.take() {
            kill_child(&mut child, self.group_kill);
            let _ = child.wait();
        }
    }

    /// Closes stdin, gives pi a moment to exit, then kills it.
    pub fn shutdown(&mut self) {
        self.commands.take();
        if let Some(child) = self.child.take() {
            reap_gracefully(child, self.group_kill);
        }
    }

    /// Reaps a child that has just closed stdout (its `Exited` record was
    /// handled on the caller's thread, usually the UI's). When the child is
    /// already gone — the normal case — this returns immediately; a child
    /// that lingers past its stdout is waited for on a background thread, so a
    /// slow exit can never freeze the caller for the full grace period.
    pub fn release(mut self) {
        self.commands.take();
        let Some(mut child) = self.child.take() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(_)) => {}
            _ => {
                let group_kill = self.group_kill;
                thread::spawn(move || reap_gracefully(child, group_kill));
            }
        }
    }
}

/// Kills the child — its whole process group when `group_kill` is set,
/// falling back to the direct child when the group is already gone.
fn kill_child(child: &mut Child, group_kill: bool) {
    let grouped = group_kill && crate::discovery::signal_process_group(child.id(), libc::SIGKILL);
    if !grouped {
        let _ = child.kill();
    }
}

/// Waits up to `SHUTDOWN_GRACE` for the child to exit, then kills it.
fn reap_gracefully(mut child: Child, group_kill: bool) {
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(_) => break,
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    kill_child(&mut child, group_kill);
    let _ = child.wait();
}

impl Drop for PiProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn missing_pipe() -> std::io::Error {
    std::io::Error::other("pipe was not created")
}

/// Launch `pi --mode rpc` in `project`, resuming `session` when given.
///
/// `trusted` is pi's saved decision for the folder: `true` passes `--approve`,
/// and an unknown folder passes `--no-approve`, matching pi's own fallback for
/// non-interactive modes.
pub fn spawn_pi(
    executable: &Path,
    project: &Path,
    session: Option<&Path>,
    trusted: bool,
    nono_profile: Option<&str>,
) -> std::io::Result<(PiProcess, mpsc::Receiver<RpcMessage>)> {
    // Fail closed: a set profile whose nono cannot be found refuses the
    // chat instead of quietly running pi outside the sandbox.
    let nono = match nono_profile {
        Some(_) => Some(crate::discovery::find_nono().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "a nono profile is set but the nono executable was not found; \
                 install nono or clear the profile in Settings",
            )
        })?),
        None => None,
    };
    let mut args: Vec<OsString> = vec![
        "--mode".into(),
        "rpc".into(),
        if trusted { "--approve" } else { "--no-approve" }.into(),
    ];
    if let Some(session) = session {
        args.push("--session".into());
        args.push(session.as_os_str().to_os_string());
    }
    let mut command =
        crate::discovery::pi_command(executable, nono.as_deref(), nono_profile, &args);
    command
        .current_dir(project)
        .env("TERM", "dumb")
        .env("NO_COLOR", "1");
    crate::discovery::inherit_login_path(&mut command);
    if nono_profile.is_some() {
        // Own process group, so terminate/shutdown reach the sandboxed pi
        // through its nono supervisor instead of orphaning it.
        #[cfg(unix)]
        command.process_group(0);
    }
    // Grouped kills and live stderr diagnostics come together: both exist
    // because the direct child is nono's supervisor, not pi itself.
    PiProcess::spawn_grouped(command, nono_profile.is_some(), nono_profile.is_some())
}

fn write_commands(mut stdin: ChildStdin, commands: std_mpsc::Receiver<String>) {
    for line in commands {
        let written = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush());
        if let Err(error) = written {
            eprintln!("pie-crust: writing to pi failed: {error}");
            return;
        }
    }
}

/// Keeps the last stderr lines available for an exit report and, when
/// `diagnostics` is given (sandboxed chats), forwards each non-empty line
/// live so nono's banner/summary reaches the app's diagnostics. A dropped
/// receiver (session switch) only stops the forwarding, never the
/// buffering the exit report still needs.
fn collect_stderr(
    stderr: impl Read,
    shared: Arc<Mutex<String>>,
    mut diagnostics: Option<mpsc::Sender<RpcMessage>>,
) {
    let mut reader = std::io::BufReader::new(stderr);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                lines.push(line.trim_end().to_string());
                if lines.len() > STDERR_LINES {
                    lines.remove(0);
                }
                if let Ok(mut tail) = shared.lock() {
                    *tail = lines.join("\n");
                }
                if let Some(sender) = diagnostics.as_mut()
                    && !lines.is_empty()
                {
                    let _ = futures::executor::block_on(sender.send(RpcMessage::Stderr(
                        lines.last().cloned().unwrap_or_default(),
                    )));
                }
            }
            Err(_) => break,
        }
    }
}

fn read_records(
    mut stdout: impl Read,
    mut sender: mpsc::Sender<RpcMessage>,
    stderr: Arc<Mutex<String>>,
    stderr_finished: std_mpsc::Receiver<()>,
) {
    let mut decoder = JsonlDecoder::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                for line in decoder.push(&buffer[..count]) {
                    let message = match serde_json::from_slice::<Value>(&line) {
                        Ok(value) => RpcMessage::Record(value),
                        Err(error) => RpcMessage::Malformed(format!(
                            "{error}: {}",
                            String::from_utf8_lossy(&line)
                        )),
                    };
                    if futures::executor::block_on(sender.send(message)).is_err() {
                        return;
                    }
                }
            }
            Err(error) => {
                eprintln!("pie-crust: reading pi output failed: {error}");
                break;
            }
        }
    }

    // stdout closes before stderr more often than not, and the useful reason
    // for an exit usually arrives on stderr just before the child dies: wait
    // briefly for the collector instead of racing it for the tail.
    let _ = stderr_finished.recv_timeout(EXIT_STDERR_GRACE);
    let stderr_tail = stderr.lock().map(|text| text.clone()).unwrap_or_default();
    futures::executor::block_on(sender.send(RpcMessage::Exited { stderr_tail })).ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oversized_record_is_cut_at_the_next_line() {
        let mut decoder = JsonlDecoder::new();
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..(MAX_PENDING_BYTES / chunk.len() + 1) {
            assert!(decoder.push(chunk.as_slice()).is_empty());
        }
        // The over-long line is dropped through its next break; the record
        // after it reads normally, and nothing grew past the cap.
        assert_eq!(
            decoder.push(b"tail\n{\"ok\":1}\n"),
            vec![b"{\"ok\":1}".to_vec()]
        );
        assert!(decoder.pending.is_empty());
    }

    #[test]
    fn terminate_kills_the_child_without_sitting_out_the_grace() {
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut process, _receiver) = PiProcess::spawn(command).expect("spawn the sleeper");
        let started = Instant::now();
        process.terminate();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "terminate is the session-switch path and must not wait out the shutdown grace"
        );
    }

    #[test]
    fn terminate_kills_a_sandboxed_children_whole_process_group() {
        // Regression: with a nono profile set, the direct child is the
        // supervisor and pi (plus its tools) are descendants. terminate()
        // must reach the grandchild, not orphan it holding the session.
        // No thread-id suffix: parentheses in the path would be shell
        // syntax errors in the redirection below.
        let root =
            std::env::temp_dir().join(format!("pie-crust-group-kill-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create fixture");
        let pid_file = root.join("grandchild.pid");
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                &format!("sleep 30 & echo $! > {}; wait", pid_file.display()),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);
        let (mut process, _receiver) =
            PiProcess::spawn_grouped(command, true, false).expect("spawn the supervisor");

        let grandchild: i32 = {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = text.trim().parse::<i32>()
                {
                    break pid;
                }
                assert!(
                    Instant::now() < deadline,
                    "the grandchild never reported its pid"
                );
                thread::sleep(Duration::from_millis(25));
            }
        };
        let alive = |pid: i32| {
            // SAFETY: signal 0 only probes existence; no memory is touched.
            unsafe { libc::kill(pid, 0) == 0 }
        };
        assert!(alive(grandchild), "grandchild should be running");

        process.terminate();

        let deadline = Instant::now() + Duration::from_secs(2);
        while alive(grandchild) {
            assert!(
                Instant::now() < deadline,
                "terminate orphaned the grandchild (pid {grandchild})"
            );
            thread::sleep(Duration::from_millis(25));
        }
        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[cfg(unix)]
    #[test]
    fn a_sandboxed_spawn_runs_pi_through_the_resolved_nono() {
        use futures::StreamExt as _;
        use std::os::unix::fs::PermissionsExt as _;

        // Composed path: profile set -> NONO_EXECUTABLE resolves -> the
        // argv is `nono --silent run --profile … -- <pi> --mode rpc …` ->
        // pi's JSONL still reaches the receiver. The stand-in nono records
        // its argv and execs whatever follows `--`, like the real one.
        let root =
            std::env::temp_dir().join(format!("pie-crust-sandbox-spawn-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create fixture");
        let argv_file = root.join("nono-argv.txt");
        let fake_nono = root.join("fake-nono");
        std::fs::write(
            &fake_nono,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\nprintf '%s\\n' 'fake banner' >&2; exec \"$@\"\n",
                argv_file.display()
            ),
        )
        .expect("write fake nono");
        std::fs::set_permissions(&fake_nono, std::fs::Permissions::from_mode(0o755))
            .expect("make fake nono executable");
        let fake_pi = root.join("fake-pi");
        std::fs::write(
            &fake_pi,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"ready\"}'\nwhile IFS= read -r line; do printf '%s\\n' '{\"type\":\"echo\"}'; done\n",
        )
        .expect("write fake pi");
        std::fs::set_permissions(&fake_pi, std::fs::Permissions::from_mode(0o755))
            .expect("make fake pi executable");

        // SAFETY: no other test reads NONO_EXECUTABLE (unsandboxed spawns
        // never resolve it), and the value is removed before returning.
        unsafe { std::env::set_var("NONO_EXECUTABLE", &fake_nono) };
        let spawned = spawn_pi(&fake_pi, &root, None, false, Some("nolabs-ai/pi"));
        let (process, mut receiver) = match spawned {
            Ok(pair) => pair,
            Err(error) => {
                unsafe { std::env::remove_var("NONO_EXECUTABLE") };
                panic!("spawn through fake nono: {error}");
            }
        };
        process
            .send(serde_json::json!({ "type": "prompt", "message": "hi" }))
            .expect("write a prompt");
        drop(process);
        unsafe { std::env::remove_var("NONO_EXECUTABLE") };

        let mut saw_echo = false;
        let mut saw_banner = false;
        while let Some(message) = futures::executor::block_on(receiver.next()) {
            match message {
                RpcMessage::Record(value)
                    if value.get("type").and_then(|t| t.as_str()) == Some("echo") =>
                {
                    saw_echo = true;
                }
                // The wrapper's stderr (where the real nono puts its
                // banner) is forwarded live for sandboxed chats.
                RpcMessage::Stderr(line) if line == "fake banner" => {
                    saw_banner = true;
                }
                RpcMessage::Exited { .. } => break,
                _ => {}
            }
        }
        assert!(saw_echo, "pi's reply should arrive through the wrapper");
        assert!(
            saw_banner,
            "the wrapper's stderr banner should be forwarded"
        );

        let argv = std::fs::read_to_string(&argv_file).expect("fake nono recorded its argv");
        let expected = ["run", "--profile", "nolabs-ai/pi", "--allow-cwd", "--"];
        let lines: Vec<&str> = argv.lines().collect();
        assert_eq!(&lines[..expected.len()], expected);
        let fake_pi_arg = fake_pi.display().to_string();
        assert_eq!(lines[expected.len()], fake_pi_arg.as_str());
        assert_eq!(
            &lines[expected.len() + 1..],
            ["--mode", "rpc", "--no-approve"]
        );
        std::fs::remove_dir_all(&root).expect("remove fixture");
    }

    #[test]
    fn a_command_stays_one_line_even_with_line_separators_in_it() {
        let line = PiProcess::command_line(&serde_json::json!({
            "type": "prompt",
            "message": "first\u{2028}second\u{2029}third"
        }));
        assert!(
            !line.contains('\u{2028}'),
            "U+2028 must be escaped: {line:?}"
        );
        assert!(
            !line.contains('\u{2029}'),
            "U+2029 must be escaped: {line:?}"
        );
        assert!(
            line.contains("\\u2028") && line.contains("\\u2029"),
            "{line:?}"
        );
        // The record is still valid JSON and round-trips the text.
        let value: serde_json::Value = serde_json::from_str(&line).expect("one valid line");
        assert_eq!(value["message"], "first\u{2028}second\u{2029}third");
    }

    #[test]
    fn splits_records_on_lf_and_accepts_crlf() {
        let mut decoder = JsonlDecoder::new();
        assert_eq!(
            decoder.push(b"{\"a\":1}\r\n{\"b\":2}\n"),
            vec![b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]
        );
    }

    #[test]
    fn waits_for_a_partial_line() {
        let mut decoder = JsonlDecoder::new();
        assert!(decoder.push(b"{\"text\":\"par").is_empty());
        assert!(decoder.push(b"tial\"").is_empty());
        assert_eq!(
            decoder.push(b"}\n"),
            vec![b"{\"text\":\"partial\"}".to_vec()]
        );
    }

    #[test]
    fn reassembles_utf8_split_across_reads() {
        let record = "{\"text\":\"grüße\"}\n".as_bytes();
        let split = record
            .iter()
            .position(|byte| *byte >= 0x80)
            .expect("the record contains multi-byte text")
            + 1;

        let mut decoder = JsonlDecoder::new();
        assert!(decoder.push(&record[..split]).is_empty());
        let lines = decoder.push(&record[split..]);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&lines[0]).expect("valid JSON")["text"],
            "grüße"
        );
    }

    #[test]
    fn unicode_line_separators_are_not_record_boundaries() {
        let record = "{\"text\":\"a\u{2028}b\u{2029}c\"}\n";
        let mut decoder = JsonlDecoder::new();
        let lines = decoder.push(record.as_bytes());
        assert_eq!(lines.len(), 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&lines[0]).expect("valid JSON")["text"],
            "a\u{2028}b\u{2029}c"
        );
    }

    #[test]
    fn skips_empty_lines() {
        let mut decoder = JsonlDecoder::new();
        assert_eq!(
            decoder.push(b"\n\r\n{\"a\":1}\n\n"),
            vec![b"{\"a\":1}".to_vec()]
        );
    }

    #[test]
    fn a_canned_pi_reply_reaches_the_transcript() {
        use crate::protocol;
        use crate::transcript::Transcript;
        use futures::StreamExt as _;

        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-pi.sh");
        let mut command = std::process::Command::new("/bin/sh");
        command.arg(fixture);

        let (process, mut receiver) = PiProcess::spawn(command).expect("start fake pi");
        process
            .send(serde_json::json!({ "type": "prompt", "message": "hello" }))
            .expect("write a prompt");
        // Closing stdin ends the script; Drop waits for it to exit.
        drop(process);

        let mut transcript = Transcript::default();
        let mut malformed = 0;
        let mut exited = false;
        while let Some(message) = futures::executor::block_on(receiver.next()) {
            match message {
                RpcMessage::Record(value) => transcript.apply(protocol::decode(value)),
                RpcMessage::Malformed(_) => malformed += 1,
                RpcMessage::Stderr(_) => {}
                RpcMessage::Exited { .. } => {
                    exited = true;
                    break;
                }
            }
        }

        assert!(exited, "the child's exit should be reported");
        assert_eq!(malformed, 1, "one bad line is reported and skipped");
        assert_eq!(transcript.rows().len(), 4);
        match &transcript.rows()[0] {
            crate::transcript::Row::Assistant {
                text, streaming, ..
            } => {
                assert_eq!(text, "Hello from fake pi");
                assert!(!streaming);
            }
            other => panic!("expected the streamed assistant row, got {other:?}"),
        }
        match &transcript.rows()[1] {
            crate::transcript::Row::Tool {
                name,
                status,
                output,
                ..
            } => {
                assert_eq!(name, "bash");
                assert_eq!(*status, crate::transcript::ToolStatus::Done);
                assert_eq!(output, "hi");
            }
            other => panic!("expected a tool row, got {other:?}"),
        }
        assert!(matches!(
            &transcript.rows()[2],
            crate::transcript::Row::Notice {
                tone: crate::transcript::Tone::Warning,
                ..
            }
        ));
        assert!(matches!(
            &transcript.rows()[3],
            crate::transcript::Row::Notice {
                tone: crate::transcript::Tone::Info,
                ..
            }
        ));
    }
}
