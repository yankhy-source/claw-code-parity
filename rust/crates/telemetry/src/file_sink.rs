//! The opt-in local session telemetry file: one JSONL file per session, written by a background
//! thread and limited to an allowlist of metadata fields.
//!
//! What reaches the disk is limited here, at the last step, and not only by the code that
//! records events: a [`SessionTracer`](crate::SessionTracer) may carry any attribute, but this
//! sink writes nothing except the events and attributes listed in [`RECORDED_EVENTS`], and
//! numbers and booleans for all of them but a few label attributes (model, tool name, outcome,
//! ...). Free text such as prompts, tool inputs and outputs or error messages therefore has no
//! attribute to reach the file through. A label attribute is only kept when its text has the
//! shape of a label, but that is a shape check, not a secret filter: a path or a token can have
//! that shape. Keeping those out of the label attributes is up to the code that records events,
//! which only puts fixed values and names claw knows into them (an unknown tool name the model
//! made up is recorded as `unknown`).
//!
//! Writing never blocks or fails the caller: events go through a bounded queue (events beyond
//! its capacity are dropped and counted), and I/O errors are reported once through the warning
//! callback and otherwise ignored.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::{SessionTraceRecord, TelemetryEvent, TelemetrySink};

/// Size at which the active file is rotated.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Rotated files kept next to the active one (`<file>.1` is the newest).
pub const DEFAULT_MAX_ROTATED_FILES: usize = 2;
/// Events waiting for the writer thread; beyond this, new events are dropped.
const QUEUE_CAPACITY: usize = 1024;
/// How long dropping the sink waits for the writer thread to write the queued events.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_LABEL_CHARS: usize = 128;
const MAX_SESSION_ID_CHARS: usize = 128;
/// Written in place of a label attribute whose text does not look like a label.
pub const INVALID_LABEL: &str = "invalid";

/// The events the file records, each with the only attributes it may carry.
pub const RECORDED_EVENTS: &[(&str, &[&str])] = &[
    (
        "session_started",
        &["model", "cli_version", "message_count"],
    ),
    ("session_ended", &["duration_ms", "turns"]),
    ("turn_started", &[]),
    (
        "assistant_iteration_completed",
        &[
            "iteration",
            "duration_ms",
            "assistant_blocks",
            "pending_tool_use_count",
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ],
    ),
    ("tool_execution_started", &["iteration", "tool_name"]),
    (
        "tool_execution_finished",
        &[
            "iteration",
            "tool_name",
            "outcome",
            "is_error",
            "duration_ms",
        ],
    ),
    (
        "turn_completed",
        &[
            "iterations",
            "duration_ms",
            "assistant_messages",
            "tool_results",
            "prompt_cache_events",
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ],
    ),
    (
        "turn_failed",
        &["iteration", "duration_ms", "error_kind", "cancelled"],
    ),
    (
        "session_compacted",
        &["trigger", "removed_message_count", "context_input_tokens"],
    ),
];

/// The recorded attributes that hold text. Every other recorded attribute must be a number or a
/// boolean, or it is dropped.
const LABEL_ATTRIBUTES: &[&str] = &[
    "model",
    "cli_version",
    "tool_name",
    "outcome",
    "error_kind",
    "trigger",
];

/// Called with a description of the first I/O error of a sink; later errors are not reported.
pub type TelemetryWarning = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSinkLimits {
    /// The active file is rotated before a line would take it past this size.
    pub max_file_bytes: u64,
    /// Rotated files kept (`<file>.1` .. `<file>.N`); older ones are deleted.
    pub max_rotated_files: usize,
}

impl Default for FileSinkLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_rotated_files: DEFAULT_MAX_ROTATED_FILES,
        }
    }
}

enum WriterMessage {
    Line(String),
    Flush(mpsc::Sender<()>),
}

/// A privacy-filtered, size-capped JSONL telemetry file (mode 0600 on Unix).
pub struct FileTelemetrySink {
    path: PathBuf,
    limits: FileSinkLimits,
    queue: Option<SyncSender<WriterMessage>>,
    /// Disconnects once the writer thread has written everything and stopped.
    writer_done: Mutex<Option<Receiver<()>>>,
    dropped_events: AtomicU64,
}

impl std::fmt::Debug for FileTelemetrySink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileTelemetrySink")
            .field("path", &self.path)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl FileTelemetrySink {
    /// A sink with the default limits that reports its first I/O error on stderr.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_options(path, FileSinkLimits::default(), stderr_warning())
    }

    /// Creating the sink never fails: the file is created by the writer thread when the first
    /// event arrives, and a failure to do so goes to `warning` like any other I/O error.
    #[must_use]
    pub fn with_options(
        path: impl Into<PathBuf>,
        limits: FileSinkLimits,
        warning: TelemetryWarning,
    ) -> Self {
        let path = path.into();
        let (queue_tx, queue_rx) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut writer = RotatingWriter::new(path.clone(), limits);
        let spawn_warning = Arc::clone(&warning);
        let spawned = thread::Builder::new()
            .name("claw-telemetry".to_string())
            .spawn(move || {
                // Held until the queue is closed and drained; dropping it signals the end.
                let _done = done_tx;
                let mut warned = false;
                for message in queue_rx {
                    match message {
                        WriterMessage::Line(line) => {
                            if let Err(error) = writer.append(&line) {
                                if !warned {
                                    warned = true;
                                    warning(&format!(
                                        "telemetry: could not write {}: {error} (further telemetry errors are not reported)",
                                        writer.path.display()
                                    ));
                                }
                            }
                        }
                        WriterMessage::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        let (queue, writer_done) = match spawned {
            Ok(_) => (Some(queue_tx), Some(done_rx)),
            Err(error) => {
                spawn_warning(&format!(
                    "telemetry: could not start the writer for {}: {error}",
                    path.display()
                ));
                (None, None)
            }
        };
        Self {
            path,
            limits,
            queue,
            writer_done: Mutex::new(writer_done),
            dropped_events: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn limits(&self) -> FileSinkLimits {
        self.limits
    }

    /// `<file>.<index>`: where the `index`-th newest rotated file lives.
    #[must_use]
    pub fn rotated_path(&self, index: usize) -> PathBuf {
        rotated_path(&self.path, index)
    }

    /// Events dropped because the writer thread fell behind.
    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    /// Waits until every event recorded so far was handled by the writer thread. Returns
    /// `false` when that did not happen within `timeout`.
    #[must_use]
    pub fn flush(&self, timeout: Duration) -> bool {
        let Some(queue) = &self.queue else {
            return false;
        };
        let deadline = Instant::now() + timeout;
        let (ack_tx, ack_rx) = mpsc::channel();
        let mut message = WriterMessage::Flush(ack_tx);
        loop {
            match queue.try_send(message) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    message = returned;
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        ack_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }
}

impl TelemetrySink for FileTelemetrySink {
    fn record(&self, event: TelemetryEvent) {
        let Some(queue) = &self.queue else {
            return;
        };
        let Some(line) = redacted_line(&event) else {
            return;
        };
        if queue.try_send(WriterMessage::Line(line)).is_err() {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for FileTelemetrySink {
    fn drop(&mut self) {
        // Closing the queue lets the writer thread drain it and stop; wait for that, but never
        // longer than CLOSE_TIMEOUT (a stalled file system must not hang the CLI on exit).
        drop(self.queue.take());
        let writer_done = self
            .writer_done
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(writer_done) = writer_done {
            let _ = writer_done.recv_timeout(CLOSE_TIMEOUT);
        }
    }
}

fn stderr_warning() -> TelemetryWarning {
    Arc::new(|message: &str| eprintln!("warning: {message}"))
}

/// The JSON line the file records for `event`, or `None` when the file does not record it.
#[must_use]
pub fn redacted_line(event: &TelemetryEvent) -> Option<String> {
    let TelemetryEvent::SessionTrace(record) = event else {
        return None;
    };
    let (_, allowed) = RECORDED_EVENTS
        .iter()
        .find(|(name, _)| *name == record.name)?;
    let attributes = record
        .attributes
        .iter()
        .filter(|(key, _)| allowed.contains(&key.as_str()))
        .filter_map(|(key, value)| Some((key.clone(), redacted_value(key, value)?)))
        .collect::<Map<String, Value>>();
    let redacted = TelemetryEvent::SessionTrace(SessionTraceRecord {
        session_id: sanitize_session_id(&record.session_id),
        sequence: record.sequence,
        name: record.name.clone(),
        timestamp_ms: record.timestamp_ms,
        attributes,
    });
    serde_json::to_string(&redacted).ok()
}

fn redacted_value(key: &str, value: &Value) -> Option<Value> {
    match value {
        Value::Bool(_) | Value::Number(_) => Some(value.clone()),
        Value::String(text) if LABEL_ATTRIBUTES.contains(&key) => {
            Some(Value::String(if is_label(text) {
                text.clone()
            } else {
                INVALID_LABEL.to_string()
            }))
        }
        _ => None,
    }
}

/// Model ids, tool names and enum-like values: short, without spaces or other free text.
fn is_label(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_LABEL_CHARS
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':' | '/' | '@'))
}

/// A session id that is safe as a file name: characters other than ASCII letters, digits, `-`,
/// `_` and `.` become `_`, a leading `.` too, and it is cut to 128 characters.
#[must_use]
pub fn sanitize_session_id(session_id: &str) -> String {
    let sanitized = session_id
        .chars()
        .take(MAX_SESSION_ID_CHARS)
        .enumerate()
        .map(|(index, ch)| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || (ch == '.' && index > 0) {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "unknown-session".to_string()
    } else {
        sanitized
    }
}

fn rotated_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

struct RotatingWriter {
    path: PathBuf,
    limits: FileSinkLimits,
    file: Option<File>,
    size: u64,
    /// The file ends in a partial line (a failed write, or a process killed mid-write): the
    /// next record starts with a line break so that it stays a line of its own.
    needs_line_break: bool,
}

impl RotatingWriter {
    fn new(path: PathBuf, limits: FileSinkLimits) -> Self {
        Self {
            path,
            limits,
            file: None,
            size: 0,
            needs_line_break: false,
        }
    }

    fn append(&mut self, line: &str) -> io::Result<()> {
        let length = u64::try_from(line.len() + 1).unwrap_or(u64::MAX);
        if self.file.is_none() {
            self.open()?;
        }
        if self.size > 0 && self.size.saturating_add(length) > self.limits.max_file_bytes {
            self.rotate()?;
            self.open()?;
        }
        let mut bytes = Vec::with_capacity(line.len() + 2);
        if self.needs_line_break {
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        let Some(file) = self.file.as_mut() else {
            return Err(io::Error::other("telemetry file is not open"));
        };
        match file.write_all(&bytes) {
            Ok(()) => {
                let written = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                self.size = self.size.saturating_add(written);
                self.needs_line_break = false;
                Ok(())
            }
            Err(error) => {
                // Part of the line may be in the file: reopen on the next event, which checks
                // how the file ends and, after a partial line, starts on a new one.
                self.file = None;
                Err(error)
            }
        }
    }

    fn open(&mut self) -> io::Result<()> {
        if let Some(parent) = self.path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        let mut file = open_private_append(&self.path)?;
        self.size = file.metadata()?.len();
        self.needs_line_break = self.size > 0 && !ends_with_line_break(&mut file)?;
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        self.size = 0;
        let keep = self.limits.max_rotated_files;
        if keep == 0 {
            return remove_if_exists(&self.path);
        }
        remove_if_exists(&rotated_path(&self.path, keep))?;
        for index in (1..keep).rev() {
            let from = rotated_path(&self.path, index);
            if from.exists() {
                fs::rename(&from, rotated_path(&self.path, index + 1))?;
            }
        }
        fs::rename(&self.path, rotated_path(&self.path, 1))
    }
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn ends_with_line_break(file: &mut File) -> io::Result<bool> {
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0_u8; 1];
    file.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

/// Creates `dir` (mode 0700 on Unix) and makes sure it is a private directory of the current
/// user before anything is written into it. On Unix an existing `dir` that is a symbolic link,
/// or that another user owns, is refused (a repository could ship such a link into a config
/// home inside it, and claw must never write through it or change the target's mode); one that
/// others can read is tightened to 0700.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let metadata = fs::symlink_metadata(dir)?;
    if metadata.file_type().is_symlink() {
        return Err(io::Error::other(format!(
            "{} is a symbolic link; telemetry is only written to a real directory",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure_owned_by_current_user(dir, metadata.uid())?;
        // A directory created before (or by something else) may be listable by others, who
        // would see the session ids and file sizes.
        if metadata.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_owned_by_current_user(path: &Path, owner: u32) -> io::Result<()> {
    let current = nix::unistd::geteuid().as_raw();
    if owner == current {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{} belongs to another user (uid {owner}); telemetry is only written to files of the current user",
            path.display()
        )))
    }
}

/// Opened for reading too, to see how an existing file ends; writes always go to its end. On
/// Unix the file is opened without following a symbolic link, and an existing file must be a
/// regular file of the current user; one that others can read is tightened to 0600.
fn open_private_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(nix::libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure_owned_by_current_user(path, metadata.uid())?;
        // A file created before (or by something else) may be readable by others.
        if metadata.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalyticsEvent, SessionTracer};
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "telemetry-file-sink-{label}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn collecting_warning() -> (TelemetryWarning, Arc<Mutex<Vec<String>>>) {
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&warnings);
        let warning: TelemetryWarning = Arc::new(move |message: &str| {
            sink.lock()
                .expect("warnings lock")
                .push(message.to_string());
        });
        (warning, warnings)
    }

    fn attributes(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect()
    }

    fn lines(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .expect("telemetry file should exist")
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is JSON"))
            .collect()
    }

    #[test]
    fn writes_only_allowlisted_events_and_attributes() {
        let dir = temp_dir("allowlist");
        let path = dir.join("session-1.jsonl");
        let sink = Arc::new(FileTelemetrySink::new(&path));
        let tracer = SessionTracer::new("session-1", sink.clone());

        tracer.record(
            "tool_execution_finished",
            attributes(&[
                ("tool_name", Value::from("read_file")),
                ("outcome", Value::from("success")),
                ("is_error", Value::Bool(false)),
                ("duration_ms", Value::from(12)),
                ("input", Value::from("{\"path\":\"/home/me/.ssh/id_rsa\"}")),
                ("output", Value::from("-----BEGIN OPENSSH PRIVATE KEY-----")),
            ]),
        );
        tracer.record(
            "turn_started",
            attributes(&[("user_input", Value::from("my password is hunter2"))]),
        );
        tracer.record(
            "turn_failed",
            attributes(&[
                ("error_kind", Value::from("api_request")),
                ("error", Value::from("401: invalid x-api-key sk-ant-secret")),
                ("cancelled", Value::Bool(false)),
            ]),
        );
        tracer.record("not_an_event", attributes(&[("x", Value::from(1))]));
        tracer.record_http_request_failed(1, "POST", "/v1/messages", "boom", false, Map::new());
        tracer.record_analytics(AnalyticsEvent::new("cli", "prompt_sent"));
        assert!(sink.flush(Duration::from_secs(5)));

        let lines = lines(&path);
        let names = lines
            .iter()
            .map(|line| line["name"].as_str().expect("name").to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["tool_execution_finished", "turn_started", "turn_failed"]
        );
        assert_eq!(
            lines[0]["attributes"],
            serde_json::json!({
                "tool_name": "read_file",
                "outcome": "success",
                "is_error": false,
                "duration_ms": 12
            })
        );
        // Empty attribute maps are left out of the line.
        assert!(lines[1].get("attributes").is_none(), "{}", lines[1]);
        assert_eq!(
            lines[2]["attributes"],
            serde_json::json!({"error_kind": "api_request", "cancelled": false})
        );
        let text = fs::read_to_string(&path).expect("file");
        for secret in ["id_rsa", "PRIVATE KEY", "hunter2", "sk-ant-secret", "boom"] {
            assert!(!text.contains(secret), "{secret} leaked:\n{text}");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn label_attributes_must_look_like_labels() {
        let record = |tool_name: &str| {
            TelemetryEvent::SessionTrace(SessionTraceRecord {
                session_id: "../../etc/passwd".to_string(),
                sequence: 0,
                name: "tool_execution_started".to_string(),
                timestamp_ms: 1,
                attributes: attributes(&[
                    ("tool_name", Value::from(tool_name)),
                    ("iteration", Value::from("not a number")),
                ]),
            })
        };

        let valid: Value =
            serde_json::from_str(&redacted_line(&record("mcp__github__create_issue")).unwrap())
                .unwrap();
        let invalid: Value =
            serde_json::from_str(&redacted_line(&record("cat ~/.aws/credentials")).unwrap())
                .unwrap();

        assert_eq!(
            valid["attributes"]["tool_name"],
            "mcp__github__create_issue"
        );
        assert_eq!(invalid["attributes"]["tool_name"], INVALID_LABEL);
        // `iteration` must be a number; text there is dropped, not written.
        assert!(valid["attributes"].get("iteration").is_none());
        assert_eq!(valid["session_id"], "_._.._etc_passwd");
    }

    #[test]
    fn session_ids_become_safe_file_names() {
        assert_eq!(sanitize_session_id("session-17-2"), "session-17-2");
        assert_eq!(sanitize_session_id("../x"), "_._x");
        assert_eq!(sanitize_session_id(".hidden"), "_hidden");
        assert_eq!(sanitize_session_id("a/b\\c d"), "a_b_c_d");
        assert_eq!(sanitize_session_id(""), "unknown-session");
        assert_eq!(sanitize_session_id(&"x".repeat(500)).len(), 128);
    }

    #[cfg(unix)]
    #[test]
    fn file_and_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("mode").join("telemetry");
        let path = dir.join("session-mode.jsonl");
        let sink = Arc::new(FileTelemetrySink::new(&path));
        SessionTracer::new("session-mode", sink.clone()).record("turn_started", Map::new());
        assert!(sink.flush(Duration::from_secs(5)));

        let file_mode = fs::metadata(&path).expect("file").permissions().mode() & 0o777;
        let dir_mode = fs::metadata(&dir).expect("dir").permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        assert_eq!(dir_mode, 0o700);
        let _ = fs::remove_dir_all(dir.parent().expect("parent"));
    }

    #[cfg(unix)]
    #[test]
    fn tightens_an_existing_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("tighten");
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("session-old.jsonl");
        fs::write(&path, "").expect("old file");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");

        let sink = Arc::new(FileTelemetrySink::new(&path));
        SessionTracer::new("session-old", sink.clone()).record("turn_started", Map::new());
        assert!(sink.flush(Duration::from_secs(5)));

        let mode = fs::metadata(&path).expect("file").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn tightens_an_existing_group_or_world_readable_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("tighten-dir");
        let dir = root.join("telemetry");
        fs::create_dir_all(&dir).expect("dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod");
        let path = dir.join("session-dir.jsonl");

        let sink = Arc::new(FileTelemetrySink::new(&path));
        SessionTracer::new("session-dir", sink.clone()).record("turn_started", Map::new());
        assert!(sink.flush(Duration::from_secs(5)));

        let mode = fs::metadata(&dir).expect("dir").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let _ = fs::remove_dir_all(root);
    }

    /// A repository can ship `.claw/telemetry` as a link to any directory; when the config home
    /// lies in it, nothing may be written there and the target's mode must stay as it is.
    #[cfg(unix)]
    #[test]
    fn never_writes_through_or_changes_a_symlinked_directory_or_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("symlink");
        let victim = root.join("victim");
        fs::create_dir_all(&victim).expect("victim dir");
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o755)).expect("chmod");
        let victim_file = victim.join("notes.txt");
        fs::write(&victim_file, "keep\n").expect("victim file");
        fs::set_permissions(&victim_file, fs::Permissions::from_mode(0o644)).expect("chmod");

        // The telemetry directory itself is a link.
        let linked_dir = root.join("home-a").join("telemetry");
        fs::create_dir_all(linked_dir.parent().expect("parent")).expect("home");
        std::os::unix::fs::symlink(&victim, &linked_dir).expect("dir link");
        // A session file is a link (in a real directory).
        let real_dir = root.join("home-b").join("telemetry");
        fs::create_dir_all(&real_dir).expect("real dir");
        let linked_file = real_dir.join("session-link.jsonl");
        std::os::unix::fs::symlink(&victim_file, &linked_file).expect("file link");

        for (path, label) in [
            (linked_dir.join("session-link.jsonl"), "directory link"),
            (linked_file.clone(), "file link"),
        ] {
            let (warning, warnings) = collecting_warning();
            let sink = Arc::new(FileTelemetrySink::with_options(
                &path,
                FileSinkLimits::default(),
                warning,
            ));
            SessionTracer::new("session-link", sink.clone()).record("turn_started", Map::new());
            assert!(sink.flush(Duration::from_secs(5)));
            let warnings = warnings.lock().expect("warnings").clone();
            assert_eq!(warnings.len(), 1, "{label}: {warnings:?}");
        }

        let mode = |path: &Path| fs::metadata(path).expect("victim").permissions().mode() & 0o777;
        assert_eq!(mode(&victim), 0o755, "the linked directory keeps its mode");
        assert_eq!(mode(&victim_file), 0o644, "the linked file keeps its mode");
        assert_eq!(
            fs::read_to_string(&victim_file).expect("victim file"),
            "keep\n"
        );
        let entries = fs::read_dir(&victim).expect("victim dir").count();
        assert_eq!(entries, 1, "nothing was written into the linked directory");
        let _ = fs::remove_dir_all(root);
    }

    /// A line cut short (a write error, or the process killed mid-write) must not swallow the
    /// next record: it starts on a line of its own.
    #[test]
    fn a_partial_last_line_does_not_merge_with_the_next_record() {
        let dir = temp_dir("partial");
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("session-partial.jsonl");
        fs::write(&path, "{\"type\":\"session_trace\",\"sess").expect("partial line");

        let sink = Arc::new(FileTelemetrySink::new(&path));
        let tracer = SessionTracer::new("session-partial", sink.clone());
        tracer.record("turn_started", Map::new());
        tracer.record("turn_started", Map::new());
        assert!(sink.flush(Duration::from_secs(5)));

        let text = fs::read_to_string(&path).expect("file");
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[0], "{\"type\":\"session_trace\",\"sess");
        for line in &lines[1..] {
            let record: Value = serde_json::from_str(line).expect("a whole record per line");
            assert_eq!(record["name"], "turn_started");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rotates_at_the_size_cap_and_keeps_a_bounded_number_of_files() {
        let dir = temp_dir("rotate");
        let path = dir.join("session-rotate.jsonl");
        let limits = FileSinkLimits {
            max_file_bytes: 400,
            max_rotated_files: 2,
        };
        let (warning, warnings) = collecting_warning();
        let sink = Arc::new(FileTelemetrySink::with_options(&path, limits, warning));
        let tracer = SessionTracer::new("session-rotate", sink.clone());

        for iteration in 0..60 {
            tracer.record(
                "tool_execution_started",
                attributes(&[
                    ("iteration", Value::from(iteration)),
                    ("tool_name", Value::from("read_file")),
                ]),
            );
        }
        assert!(sink.flush(Duration::from_secs(5)));

        for file in [path.clone(), sink.rotated_path(1), sink.rotated_path(2)] {
            let size = fs::metadata(&file).expect("file exists").len();
            assert!(
                size <= limits.max_file_bytes,
                "{} is {size} bytes",
                file.display()
            );
            assert!(size > 0);
        }
        assert!(!sink.rotated_path(3).exists());
        // The newest events are in the active file, the next older ones in `.1`.
        let newest = lines(&path);
        let older = lines(&sink.rotated_path(1));
        assert_eq!(
            newest.last().expect("events")["attributes"]["iteration"],
            59
        );
        assert!(
            older.last().expect("events")["sequence"].as_u64()
                < newest.first().expect("events")["sequence"].as_u64()
        );
        assert!(warnings.lock().expect("warnings").is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn io_errors_warn_once_and_never_reach_the_caller() {
        let dir = temp_dir("io-error");
        // A directory where the file should be: every write fails.
        let path = dir.join("session-blocked.jsonl");
        fs::create_dir_all(&path).expect("blocking dir");
        let (warning, warnings) = collecting_warning();
        let sink = Arc::new(FileTelemetrySink::with_options(
            &path,
            FileSinkLimits::default(),
            warning,
        ));
        let tracer = SessionTracer::new("session-blocked", sink.clone());

        for _ in 0..5 {
            tracer.record("turn_started", Map::new());
        }
        assert!(sink.flush(Duration::from_secs(5)));

        let warnings = warnings.lock().expect("warnings");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("telemetry: could not write"),
            "{warnings:?}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn recording_does_not_wait_for_a_stalled_writer() {
        let dir = temp_dir("stalled");
        let path = dir.join("session-stalled.jsonl");
        fs::create_dir_all(&path).expect("blocking dir");
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        // The first (failing) write calls the warning, which stalls the writer thread until
        // the test releases it.
        let warning: TelemetryWarning = Arc::new(move |_message: &str| {
            let _ = release_rx
                .lock()
                .expect("release lock")
                .recv_timeout(Duration::from_secs(30));
        });
        let sink = Arc::new(FileTelemetrySink::with_options(
            &path,
            FileSinkLimits::default(),
            warning,
        ));
        let tracer = SessionTracer::new("session-stalled", sink.clone());

        let started = Instant::now();
        for _ in 0..(QUEUE_CAPACITY * 3) {
            tracer.record("turn_started", Map::new());
        }
        let elapsed = started.elapsed();
        release_tx.send(()).expect("release the writer");

        assert!(
            elapsed < Duration::from_secs(5),
            "recording took {elapsed:?}"
        );
        assert!(sink.dropped_events() > 0);
        assert!(sink.flush(Duration::from_secs(5)));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dropping_the_sink_writes_the_queued_events() {
        let dir = temp_dir("drop");
        let path = dir.join("session-drop.jsonl");
        let sink = Arc::new(FileTelemetrySink::new(&path));
        let tracer = SessionTracer::new("session-drop", sink.clone());
        for _ in 0..100 {
            tracer.record("turn_started", Map::new());
        }
        drop(tracer);
        drop(sink);

        assert_eq!(lines(&path).len(), 100);
        let _ = fs::remove_dir_all(dir);
    }
}
