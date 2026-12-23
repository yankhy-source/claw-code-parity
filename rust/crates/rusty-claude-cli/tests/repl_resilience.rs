//! The interactive REPL must survive recoverable errors: a failing slash command or a failed
//! turn prints the error and the REPL keeps reading input from the same session.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn repl_keeps_running_after_failing_slash_commands() {
    let workspace = Workspace::new("slash-errors");

    let output = workspace.run_repl(
        "http://127.0.0.1:9",
        "/resume no-such-session\n/session switch also-missing\n/version\n/exit\n",
    );

    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("error: session not found: no-such-session"),
        "stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("error: session not found: also-missing"),
        "stderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Claw Code\n  Version"),
        "the REPL should still run /version after the errors\nstdout:\n{stdout}"
    );
}

#[test]
fn repl_keeps_running_after_a_failed_turn() {
    let workspace = Workspace::new("turn-error");
    let base_url = spawn_rejecting_api();

    let output = workspace.run_repl(&base_url, "hello there\n/version\n/exit\n");

    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("rejected by the test server"),
        "the API error should be reported\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Claw Code\n  Version"),
        "the REPL should still run /version after the failed turn\nstdout:\n{stdout}"
    );
    // The model never answered, so the turn is dropped: a retried prompt is not sent twice.
    let saved = saved_sessions(&workspace);
    assert!(!saved.contains("hello there"), "{saved}");
}

#[test]
fn a_failed_turn_keeps_the_tool_calls_that_already_ran() {
    let workspace = Workspace::new("turn-error-after-tool");
    fs::write(
        workspace.path("project").join("notes.txt"),
        "kept-tool-output-marker\n",
    )
    .expect("notes should write");
    let base_url = spawn_tool_then_rejecting_api();

    let output = workspace.run_repl(&base_url, "read my notes\n/exit\n");

    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("rejected by the test server"),
        "the second request should fail\nstderr:\n{stderr}"
    );
    let saved = saved_sessions(&workspace);
    assert!(
        saved.contains("read my notes")
            && saved.matches("toolu_kept_read").count() >= 2
            && saved.contains("kept-tool-output-marker"),
        "the prompt, the tool use and its result should stay in the saved session\n{saved}"
    );
}

#[cfg(unix)]
#[test]
fn ctrl_c_cancels_the_running_turn_and_the_repl_continues() {
    let workspace = Workspace::new("ctrl-c");
    let (base_url, requests) = spawn_hanging_api();
    let mut child = workspace.spawn_repl(&base_url);
    let mut stdin = child.stdin.take().expect("stdin should be piped");
    stdin
        .write_all(b"hello there\n")
        .expect("prompt should write");

    requests
        .recv_timeout(Duration::from_secs(30))
        .expect("the turn should reach the API");
    // Let the turn's Ctrl-C monitor install its handler before the signal arrives.
    thread::sleep(Duration::from_millis(500));
    let interrupted_at = Instant::now();
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("kill should run");
    assert!(status.success());
    stdin
        .write_all(b"/version\n/exit\n")
        .expect("follow-up input should write");
    drop(stdin);
    let output = child.wait_with_output().expect("claw should finish");
    let elapsed = interrupted_at.elapsed();

    let (stdout, stderr) = output_text(&output);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "the turn should stop at once, took {elapsed:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.contains("Cancelling the turn"), "stderr:\n{stderr}");
    assert!(stdout.contains("Turn cancelled"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("Claw Code\n  Version"),
        "the REPL should keep running after the cancelled turn\nstdout:\n{stdout}"
    );
    let sessions = workspace.path("project").join(".claw").join("sessions");
    let kept_prompt = fs::read_dir(&sessions)
        .expect("sessions dir")
        .filter_map(Result::ok)
        .any(|entry| {
            fs::read_to_string(entry.path()).is_ok_and(|text| text.contains("hello there"))
        });
    assert!(
        kept_prompt,
        "the cancelled turn's prompt should stay in the session"
    );
}

/// Accepts requests and never answers them within the test (closes after 20 s), like a stalled
/// stream; every request that reaches it is reported on the returned channel.
fn spawn_hanging_api() -> (String, mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener should bind");
    let address = listener.local_addr().expect("listener address");
    let (requests_tx, requests_rx) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            let requests_tx = requests_tx.clone();
            thread::spawn(move || {
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let _ = requests_tx.send(());
                thread::sleep(Duration::from_secs(20));
            });
        }
    });
    (format!("http://{address}"), requests_rx)
}

/// Answers the first request with a `read_file` tool use and every later one with a
/// non-retryable 400, so the turn fails after its tool already ran.
fn spawn_tool_then_rejecting_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener should bind");
    let address = listener.local_addr().expect("listener address");
    thread::spawn(move || {
        for (index, stream) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream else {
                break;
            };
            read_http_request(&mut stream);
            let response = if index == 0 {
                let body = read_file_tool_use_sse("toolu_kept_read", &json!({"path": "notes.txt"}));
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                rejected_response()
            };
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{address}")
}

fn read_file_tool_use_sse(tool_id: &str, input: &serde_json::Value) -> String {
    use std::fmt::Write as _;

    let events = [
        (
            "message_start",
            json!({"type": "message_start", "message": {
                "id": "msg_kept", "type": "message", "role": "assistant", "content": [],
                "model": "claude-sonnet-4-6", "stop_reason": null, "stop_sequence": null,
                "usage": {"input_tokens": 12, "output_tokens": 0}
            }}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {
                "type": "tool_use", "id": tool_id, "name": "read_file", "input": {}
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
    ];
    let mut body = String::new();
    for (event, data) in events {
        write!(body, "event: {event}\ndata: {data}\n\n").expect("write to string");
    }
    body
}

/// Reads one request (headers and `content-length` body) so closing the socket does not reset
/// the connection under the client.
fn read_http_request(stream: &mut std::net::TcpStream) {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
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
            Ok(0) | Err(_) => return,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
}

fn rejected_response() -> String {
    let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"rejected by the test server"}}"#;
    format!(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Every saved session file of the workspace, concatenated.
fn saved_sessions(workspace: &Workspace) -> String {
    let sessions = workspace.path("project").join(".claw").join("sessions");
    fs::read_dir(&sessions)
        .expect("sessions dir")
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Answers every request with a non-retryable 400 so a turn fails at once.
fn spawn_rejecting_api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener should bind");
    let address = listener.local_addr().expect("listener address");
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            read_http_request(&mut stream);
            let _ = stream.write_all(rejected_response().as_bytes());
        }
    });
    format!("http://{address}")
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
            "claw-repl-resilience-{label}-{}-{nanos}-{counter}",
            std::process::id()
        ));
        for dir in ["project", "config-home", "home"] {
            fs::create_dir_all(root.join(dir)).expect("workspace dir should exist");
        }
        Self { root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn run_repl(&self, base_url: &str, stdin: &str) -> Output {
        let mut child = self.spawn_repl(base_url);
        child
            .stdin
            .take()
            .expect("stdin should be piped")
            .write_all(stdin.as_bytes())
            .expect("stdin should write");
        child.wait_with_output().expect("claw should finish")
    }

    fn spawn_repl(&self, base_url: &str) -> Child {
        spawn_claw_repl(
            &self.path("project"),
            &self.path("config-home"),
            &self.path("home"),
            base_url,
        )
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn spawn_claw_repl(project: &Path, config_home: &Path, home: &Path, base_url: &str) -> Child {
    Command::new(env!("CARGO_BIN_EXE_claw"))
        .current_dir(project)
        .env_clear()
        .env("ANTHROPIC_API_KEY", "test-repl-key")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("CLAW_CONFIG_HOME", config_home)
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env("PATH", "/usr/bin:/bin")
        .args(["--permission-mode", "read-only"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("claw should launch")
}

fn output_text(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}
