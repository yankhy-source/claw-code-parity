//! Opt-in session telemetry end to end: a real `claw prompt` turn against a local scripted API,
//! with secrets in the prompt, a tool's input and output, the answer and the environment. The
//! telemetry file must hold the session's metadata and none of them.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const PROMPT_SECRET: &str = "PROMPT-SECRET-sk-ant-api03-from-the-prompt";
const SECRET_FILE_NAME: &str = "notes-FILENAME-SECRET.txt";
const FILE_CONTENT_SECRET: &str = "FILE-CONTENT-SECRET-AKIAIOSFODNN7EXAMPLE";
const ANSWER_SECRET: &str = "ANSWER-SECRET-correct-horse-battery-staple";
const API_KEY_SECRET: &str = "sk-ant-ENV-API-KEY-SECRET";
const ENV_VALUE_SECRET: &str = "ENV-VALUE-SECRET-ghp_abcdefghijklmnop";

#[test]
fn a_turn_with_telemetry_on_records_metadata_and_no_secrets() {
    let workspace = Workspace::new("secrets");
    let api = ScriptedApi::spawn();

    let output = workspace.run_prompt(&api.base_url, &[("CLAW_TELEMETRY", "1")]);

    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains(ANSWER_SECRET), "stdout:\n{stdout}");
    // The secrets really went through the turn: the tool read the file and its content was
    // sent back to the model.
    let requests = api.requests();
    assert!(requests[0].contains(PROMPT_SECRET));
    assert!(
        requests[1].contains(FILE_CONTENT_SECRET),
        "the tool result should reach the API"
    );

    let files = workspace.telemetry_files();
    assert_eq!(files.len(), 1, "one file per session: {files:?}");
    let text = fs::read_to_string(&files[0]).expect("telemetry file");
    for secret in [
        PROMPT_SECRET,
        SECRET_FILE_NAME,
        FILE_CONTENT_SECRET,
        ANSWER_SECRET,
        API_KEY_SECRET,
        ENV_VALUE_SECRET,
        "FILENAME-SECRET",
        "AKIA",
        "sk-ant",
        "ghp_",
    ] {
        assert!(!text.contains(secret), "{secret} reached the file:\n{text}");
    }
    let workspace_path = workspace.path("project").display().to_string();
    assert!(
        !text.contains(&workspace_path),
        "paths stay out of the file:\n{text}"
    );

    let records = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON line"))
        .collect::<Vec<_>>();
    let names = records
        .iter()
        .map(|record| record["name"].as_str().expect("name"))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "session_started",
            "turn_started",
            "assistant_iteration_completed",
            "tool_execution_started",
            "tool_execution_finished",
            "assistant_iteration_completed",
            "turn_completed",
            "session_ended",
        ],
        "{text}"
    );
    let session_id = records[0]["session_id"].as_str().expect("session id");
    assert_eq!(
        files[0].file_name().and_then(|name| name.to_str()),
        Some(format!("{session_id}.jsonl").as_str())
    );
    assert!(records
        .iter()
        .all(|record| record["session_id"] == session_id && record["type"] == "session_trace"));
    assert_eq!(records[0]["attributes"]["model"], "claude-sonnet-4-6");
    let tool = &records[4]["attributes"];
    assert_eq!(tool["tool_name"], "read_file");
    assert_eq!(tool["outcome"], "success");
    assert!(tool["duration_ms"].is_u64());
    let turn = &records[6]["attributes"];
    assert_eq!(turn["iterations"], 2);
    assert_eq!(turn["input_tokens"], 12 + 30);
    assert_eq!(turn["output_tokens"], 4 + 7);
    assert!(turn["duration_ms"].is_u64());
    assert_eq!(records[7]["attributes"]["turns"], 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&files[0]), 0o600);
        assert_eq!(mode(&workspace.telemetry_dir()), 0o700);
    }
}

#[test]
fn telemetry_is_off_by_default() {
    let workspace = Workspace::new("default-off");
    let api = ScriptedApi::spawn();

    let output = workspace.run_prompt(&api.base_url, &[]);
    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !workspace.telemetry_dir().exists(),
        "nothing is written unless telemetry was turned on"
    );

    let status = workspace.run_claw(&["telemetry", "status"], &[]);
    let (stdout, _) = output_text(&status);
    assert!(status.status.success());
    assert!(stdout.contains("Status           disabled"), "{stdout}");
    assert!(
        stdout.contains("Reason           off by default (opt-in)"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "Directory        {}",
            workspace.telemetry_dir().display()
        )),
        "{stdout}"
    );
}

#[test]
fn user_settings_turn_telemetry_on_and_the_kill_switch_beats_them() {
    let workspace = Workspace::new("settings");
    let settings = workspace.path("config-home").join("settings.json");
    fs::write(&settings, r#"{"telemetry": {"enabled": true}}"#).expect("user settings");

    let status = workspace.run_claw(&["telemetry"], &[]);
    let (stdout, _) = output_text(&status);
    assert!(stdout.contains("Status           enabled"), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "Reason           telemetry.enabled = true in {}",
            settings.display()
        )),
        "{stdout}"
    );

    let api = ScriptedApi::spawn();
    let output = workspace.run_prompt(&api.base_url, &[]);
    assert!(output.status.success(), "{:?}", output_text(&output));
    assert_eq!(workspace.telemetry_files().len(), 1);

    let disabled = Workspace::new("kill-switch");
    fs::write(
        disabled.path("config-home").join("settings.json"),
        r#"{"telemetry": {"enabled": true}}"#,
    )
    .expect("user settings");
    let kill_switch = [("CLAW_TELEMETRY", "1"), ("CLAW_DISABLE_TELEMETRY", "1")];
    let output = disabled.run_prompt(&api.base_url, &kill_switch);
    assert!(output.status.success(), "{:?}", output_text(&output));
    assert!(!disabled.telemetry_dir().exists());
    let status = disabled.run_claw(&["/telemetry"], &kill_switch);
    let (stdout, _) = output_text(&status);
    assert!(stdout.contains("Status           disabled"), "{stdout}");
    assert!(
        stdout.contains("CLAW_DISABLE_TELEMETRY is set (always wins)"),
        "{stdout}"
    );
}

#[test]
fn project_settings_cannot_turn_telemetry_on() {
    let workspace = Workspace::new("project-settings");
    let project_settings = workspace.path("project").join(".claw.json");
    fs::write(&project_settings, r#"{"telemetry": {"enabled": true}}"#).expect("project settings");
    let api = ScriptedApi::spawn();

    let output = workspace.run_prompt(&api.base_url, &[]);
    assert!(output.status.success(), "{:?}", output_text(&output));
    assert!(!workspace.telemetry_dir().exists());

    let status = workspace.run_claw(&["telemetry"], &[]);
    let (stdout, _) = output_text(&status);
    assert!(stdout.contains("Status           disabled"), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "Ignored          {} turns it on; only user or local settings can",
            project_settings.display()
        )),
        "{stdout}"
    );
}

#[test]
fn an_unwritable_telemetry_directory_never_fails_the_turn() {
    let workspace = Workspace::new("unwritable");
    // A file where the telemetry directory should be: no telemetry file can be created.
    fs::write(workspace.telemetry_dir(), "not a directory").expect("blocking file");
    let api = ScriptedApi::spawn();

    let output = workspace.run_prompt(&api.base_url, &[("CLAW_TELEMETRY", "1")]);

    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains(ANSWER_SECRET), "stdout:\n{stdout}");
    assert_eq!(
        stderr.matches("telemetry: could not write").count(),
        1,
        "exactly one warning, then silence\nstderr:\n{stderr}"
    );
}

/// Answers the first request with a `read_file` tool use of the secret file and every later one
/// with a text answer holding [`ANSWER_SECRET`]. Keeps every request body.
struct ScriptedApi {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl ScriptedApi {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener should bind");
        let address = listener.local_addr().expect("listener address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let body = read_http_request(&mut stream);
                let index = {
                    let mut recorded = recorded.lock().expect("requests lock");
                    recorded.push(body);
                    recorded.len() - 1
                };
                let sse = if index == 0 {
                    tool_use_sse(
                        "toolu_secret_read",
                        "read_file",
                        &json!({"path": SECRET_FILE_NAME}),
                    )
                } else {
                    text_sse(&format!("The notes say {ANSWER_SECRET}"))
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests lock").clone()
    }
}

fn sse(events: &[(&str, Value)]) -> String {
    use std::fmt::Write as _;
    let mut body = String::new();
    for (event, data) in events {
        write!(body, "event: {event}\ndata: {data}\n\n").expect("write to string");
    }
    body
}

fn message_start(input_tokens: u32) -> (&'static str, Value) {
    (
        "message_start",
        json!({"type": "message_start", "message": {
            "id": "msg_telemetry", "type": "message", "role": "assistant", "content": [],
            "model": "claude-sonnet-4-6", "stop_reason": null, "stop_sequence": null,
            "usage": {"input_tokens": input_tokens, "output_tokens": 0}
        }}),
    )
}

fn tool_use_sse(tool_id: &str, name: &str, input: &Value) -> String {
    sse(&[
        message_start(12),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {
                "type": "tool_use", "id": tool_id, "name": name, "input": {}
            }}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {
                "type": "input_json_delta", "partial_json": input.to_string()
            }}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta",
                "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                "usage": {"input_tokens": 12, "output_tokens": 4}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ])
}

fn text_sse(text: &str) -> String {
    sse(&[
        message_start(30),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {
                "type": "text", "text": ""
            }}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {
                "type": "text_delta", "text": text
            }}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                "usage": {"input_tokens": 30, "output_tokens": 7}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ])
}

/// Reads one request (headers and `content-length` body) and returns its body.
fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return String::new(),
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    };
    let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
    let body_len = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while request.len() < header_end + body_len {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    String::from_utf8_lossy(&request[header_end..]).into_owned()
}

struct Workspace {
    root: PathBuf,
}

impl Workspace {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock should be after epoch")
            .as_nanos();
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "claw-session-telemetry-{label}-{}-{nanos}-{counter}",
            std::process::id()
        ));
        for dir in ["project", "config-home", "home"] {
            fs::create_dir_all(root.join(dir)).expect("workspace dir should exist");
        }
        fs::write(
            root.join("project").join(SECRET_FILE_NAME),
            format!("{FILE_CONTENT_SECRET}\n"),
        )
        .expect("secret notes should write");
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn telemetry_dir(&self) -> PathBuf {
        self.path("config-home").join("telemetry")
    }

    fn telemetry_files(&self) -> Vec<PathBuf> {
        let mut files = fs::read_dir(self.telemetry_dir())
            .expect("telemetry dir should exist")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    fn run_prompt(&self, base_url: &str, env: &[(&str, &str)]) -> Output {
        let prompt = format!("{PROMPT_SECRET} please read {SECRET_FILE_NAME}");
        self.command(env)
            .env("ANTHROPIC_BASE_URL", base_url)
            .args([
                "--model",
                "sonnet",
                "--permission-mode",
                "read-only",
                "prompt",
                &prompt,
            ])
            .output()
            .expect("claw should run")
    }

    fn run_claw(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(env)
            .args(args)
            .output()
            .expect("claw should run")
    }

    fn command(&self, env: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_claw"));
        command
            .current_dir(self.path("project"))
            .env_clear()
            .env("ANTHROPIC_API_KEY", API_KEY_SECRET)
            .env("MY_PRIVATE_TOKEN", ENV_VALUE_SECRET)
            .env("CLAW_CONFIG_HOME", self.path("config-home"))
            .env("HOME", self.path("home"))
            .env("NO_COLOR", "1")
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null());
        for (key, value) in env {
            command.env(key, value);
        }
        command
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn output_text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}
