//! One `pi --mode rpc` child and its JSONL transport.
//!
//! Stdout is protocol only, split strictly on LF with an optional preceding CR.
//! Stderr is diagnostics only: it never affects the stream, and the last lines
//! are handed over when the child exits.

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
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
    /// A handle on this child's record stream, so another backend serving the
    /// same chat can emit records the app already knows how to render.
    records: mpsc::Sender<RpcMessage>,
}

impl PiProcess {
    pub(crate) fn spawn(
        mut command: Command,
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
            move || {
                collect_stderr(stderr, stderr_tail);
                let _ = stderr_done.send(());
            }
        });
        thread::spawn(move || read_records(stdout, sender, stderr_tail, stderr_finished));

        Ok((
            Self {
                commands: Some(commands),
                child: Some(child),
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
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Closes stdin, gives pi a moment to exit, then kills it.
    pub fn shutdown(&mut self) {
        self.commands.take();
        if let Some(child) = self.child.take() {
            reap_gracefully(child);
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
                thread::spawn(move || reap_gracefully(child));
            }
        }
    }
}

/// Waits up to `SHUTDOWN_GRACE` for the child to exit, then kills it.
fn reap_gracefully(mut child: Child) {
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

    let _ = child.kill();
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
) -> std::io::Result<(PiProcess, mpsc::Receiver<RpcMessage>)> {
    let mut command = Command::new(executable);
    command
        .arg("--mode")
        .arg("rpc")
        .arg(if trusted { "--approve" } else { "--no-approve" })
        .current_dir(project)
        .env("TERM", "dumb")
        .env("NO_COLOR", "1");
    crate::discovery::inherit_login_path(&mut command);
    if let Some(session) = session {
        command.arg("--session").arg(session);
    }
    PiProcess::spawn(command)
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

/// Keeps the last stderr lines available for an exit report.
fn collect_stderr(stderr: impl Read, shared: Arc<Mutex<String>>) {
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
