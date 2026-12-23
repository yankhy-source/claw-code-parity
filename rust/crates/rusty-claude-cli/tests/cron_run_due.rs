//! End-to-end tests of `claw cron`: a clean environment, a temporary repository with a
//! `.claw/crons.json` fixture, and (for real runs) a local mock Anthropic service. No test
//! reaches a real network service.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mock_anthropic_service::{MockAnthropicService, SCENARIO_PREFIX};
use serde_json::{json, Value};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 2026-03-29T10:00:00Z, a Sunday (and the day Europe switches to summer time).
const NOW: u64 = 1_774_778_400;
const NOW_UTC: &str = "2026-03-29T10:00:00Z";

struct Workspace {
    root: PathBuf,
    project: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
}

impl Workspace {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "claw-cron-cli-{label}-{}-{nanos}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let project = root.join("project");
        let home = root.join("home");
        let config_home = home.join(".claw");
        fs::create_dir_all(project.join(".git")).expect("project repo");
        fs::create_dir_all(project.join("src")).expect("project src");
        fs::create_dir_all(&config_home).expect("config home");
        Self {
            root,
            project,
            home,
            config_home,
        }
    }

    fn store_path(&self) -> PathBuf {
        self.project.join(".claw").join("crons.json")
    }

    fn write_store(&self, entries: &[Value]) {
        fs::create_dir_all(self.project.join(".claw")).expect("claw dir");
        fs::write(
            self.store_path(),
            serde_json::to_string_pretty(&json!({ "version": 1, "entries": entries }))
                .expect("fixture json"),
        )
        .expect("write fixture");
    }

    fn read_store(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.store_path()).expect("read store"))
            .expect("store json")
    }

    fn claw(&self, cwd: &Path, base_url: Option<&str>, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_claw"));
        command
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &self.home)
            .env("CLAW_CONFIG_HOME", &self.config_home)
            .env("NO_COLOR", "1")
            .env("PATH", "/usr/bin:/bin")
            .args(args);
        if let Some(base_url) = base_url {
            command
                .env("ANTHROPIC_API_KEY", "test-cron-key")
                .env("ANTHROPIC_BASE_URL", base_url);
        }
        command.output().expect("claw should launch")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn entry(id: &str, schedule: &str, prompt: &str, created_at: u64, last_run: Option<u64>) -> Value {
    json!({
        "cron_id": id,
        "schedule": schedule,
        "prompt": prompt,
        "description": null,
        "enabled": true,
        "permission_mode": null,
        "created_at": created_at,
        "updated_at": created_at,
        "last_run": last_run,
        "last_status": last_run.map(|_| "ok"),
        "last_error": null,
        "last_duration_ms": null,
        "run_count": u64::from(last_run.is_some()),
    })
}

fn stdout_json(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|error| {
        panic!(
            "stdout should be JSON ({error})\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "claw failed ({})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn report_entry<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| entry["cron_id"] == id)
        .unwrap_or_else(|| panic!("{id} missing from {report}"))
}

fn dry_run_fixture() -> Vec<Value> {
    let mut entries = vec![
        // Last ran 07:00; the 08:00, 09:00 and 10:00 slots were missed: one catch-up run.
        entry(
            "hourly",
            "@hourly",
            "hourly status",
            1_772_323_200,
            Some(NOW - 3 * 3_600 + 5),
        ),
        // Weekdays only: last ran Friday 09:00, next is Monday.
        entry(
            "weekday",
            "0 9 * * 1-5",
            "weekday digest",
            1_772_323_200,
            Some(NOW - 2 * 86_400 - 3_600 + 3),
        ),
        // Created at 09:45 today, never ran: its first slot is tomorrow 09:30.
        entry("fresh", "30 9 * * *", "fresh entry", NOW - 15 * 60, None),
        // The 1st of the month OR a Sunday: today 06:00 counts.
        entry(
            "sunday",
            "0 6 1 * sun",
            "sunday report",
            NOW - 22 * 3_600,
            None,
        ),
        entry("off", "* * * * *", "disabled entry", 0, None),
        // last_run an hour in the future (the clock went back).
        entry("skewed", "* * * * *", "skewed clock", 0, Some(NOW + 3_600)),
        entry("readonly", "@daily", "read-only entry", 0, None),
        entry("broken", "61 * * * *", "hand-edited schedule", 0, None),
    ];
    entries[3]["permission_mode"] = json!("danger-full-access");
    entries[4]["enabled"] = json!(false);
    entries[6]["permission_mode"] = json!("read-only");
    entries
}

#[test]
fn dry_run_with_an_injected_time_reports_due_entries_without_running_anything() {
    let workspace = Workspace::new("dry-run");
    workspace.write_store(&dry_run_fixture());
    let before = fs::read(workspace.store_path()).expect("read fixture");

    // Run from a subdirectory: the store is found at the repository root.
    let output = workspace.claw(
        &workspace.project.join("src"),
        None,
        &[
            "--output-format",
            "json",
            "cron",
            "run-due",
            "--dry-run",
            "--now",
            NOW_UTC,
        ],
    );
    // The hand-edited invalid schedule makes the invocation fail after the report.
    assert!(!output.status.success(), "an invalid entry is a failure");
    assert!(String::from_utf8_lossy(&output.stderr).contains("1 cron entry failed"));
    let report = stdout_json(&output);

    assert_eq!(report["kind"], "cron_run_due");
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["now_utc"], NOW_UTC);
    assert_eq!(
        report["store"],
        workspace.store_path().display().to_string()
    );

    let hourly = report_entry(&report, "hourly");
    assert_eq!(hourly["action"], "would_run");
    assert_eq!(hourly["due_since_utc"], "2026-03-29T08:00:00Z");
    // Nothing configured: claw would start in danger-full-access, cron stops at workspace-write.
    assert_eq!(hourly["permission_mode"], "workspace-write");

    let weekday = report_entry(&report, "weekday");
    assert_eq!(weekday["action"], "not_due");
    assert_eq!(weekday["next_run_utc"], "2026-03-30T09:00:00Z");

    let fresh = report_entry(&report, "fresh");
    assert_eq!(fresh["action"], "not_due");
    assert_eq!(fresh["next_run_utc"], "2026-03-30T09:30:00Z");

    let sunday = report_entry(&report, "sunday");
    assert_eq!(sunday["action"], "would_run");
    assert_eq!(sunday["due_since_utc"], "2026-03-29T06:00:00Z");
    assert_eq!(
        sunday["permission_mode"], "workspace-write",
        "full access needs cron.allowDangerFullAccess in the user settings"
    );

    assert_eq!(report_entry(&report, "off")["action"], "disabled");
    let skewed = report_entry(&report, "skewed");
    assert_eq!(skewed["action"], "not_due");
    assert_eq!(skewed["clock_skew"], true);
    assert_eq!(
        report_entry(&report, "readonly")["permission_mode"],
        "read-only"
    );
    let broken = report_entry(&report, "broken");
    assert_eq!(broken["action"], "invalid");
    assert!(broken["error"]
        .as_str()
        .expect("error")
        .contains("invalid cron expression"));

    assert_eq!(
        report["summary"],
        json!({"ran": 0, "failed": 0, "would_run": 3, "not_due": 3, "skipped": 0, "disabled": 1, "invalid": 1})
    );
    assert_eq!(
        fs::read(workspace.store_path()).expect("read store"),
        before,
        "a dry run changes nothing"
    );
    assert!(!workspace.project.join(".claw").join("cron-locks").exists());
    assert!(!workspace.project.join(".claw").join("sessions").exists());
}

#[test]
fn dry_run_respects_the_configured_default_and_the_user_full_access_opt_in() {
    let workspace = Workspace::new("dry-run-modes");
    let mut entries = dry_run_fixture();
    entries.truncate(4);
    workspace.write_store(&entries);
    let run = |args: &[&str]| {
        let mut full = vec!["--output-format", "json"];
        full.extend_from_slice(args);
        full.extend_from_slice(&["cron", "run-due", "--dry-run", "--now", NOW_UTC]);
        let output = workspace.claw(&workspace.project, None, &full);
        assert_success(&output);
        stdout_json(&output)
    };

    fs::write(
        workspace.config_home.join("settings.json"),
        r#"{"cron": {"allowDangerFullAccess": true}}"#,
    )
    .expect("user settings");
    let allowed = run(&[]);
    assert_eq!(
        report_entry(&allowed, "sunday")["permission_mode"],
        "danger-full-access"
    );
    assert_eq!(
        report_entry(&allowed, "hourly")["permission_mode"],
        "workspace-write",
        "only entries created with full access get it"
    );

    // An explicit flag (or the project default) caps every entry.
    let capped = run(&["--permission-mode", "read-only"]);
    assert_eq!(
        report_entry(&capped, "sunday")["permission_mode"],
        "read-only"
    );
    assert_eq!(
        report_entry(&capped, "hourly")["permission_mode"],
        "read-only"
    );

    fs::write(
        workspace.project.join(".claw.json"),
        r#"{"permissions": {"defaultMode": "read-only"}}"#,
    )
    .expect("project settings");
    let project_default = run(&[]);
    assert_eq!(
        report_entry(&project_default, "sunday")["permission_mode"],
        "read-only"
    );
}

#[test]
fn text_dry_run_and_list_describe_each_entry() {
    let workspace = Workspace::new("text");
    let mut entries = dry_run_fixture();
    entries.truncate(3);
    workspace.write_store(&entries);

    let output = workspace.claw(
        &workspace.project,
        None,
        &["cron", "run-due", "--dry-run", "--now", NOW_UTC],
    );
    assert_success(&output);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("Cron run-due (dry run)   2026-03-29T10:00:00Z"),
        "{text}"
    );
    assert!(
        text.contains("hourly  would run as workspace-write (due since 2026-03-29T08:00:00Z)"),
        "{text}"
    );
    assert!(
        text.contains("weekday  not due (next 2026-03-30T09:00:00Z)"),
        "{text}"
    );
    assert!(
        text.contains("0 ran, 0 failed, 1 would run, 2 not due"),
        "{text}"
    );

    let output = workspace.claw(&workspace.project, None, &["cron", "list"]);
    assert_success(&output);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("hourly  @hourly  enabled  mode default"),
        "{text}"
    );
    assert!(text.contains("Prompt         weekday digest"), "{text}");
    assert!(text.contains("Last run       never"), "{text}");
    assert!(text.contains("evaluated in UTC"), "{text}");

    let output = workspace.claw(
        &workspace.project,
        None,
        &["--output-format", "json", "cron", "list"],
    );
    assert_success(&output);
    let listed = stdout_json(&output);
    assert_eq!(listed["kind"], "cron_list");
    assert_eq!(listed["count"], 3);
    assert_eq!(listed["entries"][0]["cron_id"], "hourly");
    assert_eq!(listed["entries"][0]["last_status"], "ok");
}

#[test]
fn worktrees_share_the_main_checkouts_cron_store() {
    let workspace = Workspace::new("worktree");
    let mut entries = dry_run_fixture();
    entries.truncate(1);
    workspace.write_store(&entries);
    let git_dir = workspace
        .project
        .join(".git")
        .join("worktrees")
        .join("feature");
    fs::create_dir_all(&git_dir).expect("worktree git dir");
    let worktree = workspace.root.join("feature");
    fs::create_dir_all(&worktree).expect("worktree");
    fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .expect("worktree .git file");

    let output = workspace.claw(
        &worktree,
        None,
        &["--output-format", "json", "cron", "list"],
    );
    assert_success(&output);
    let listed = stdout_json(&output);
    assert_eq!(
        listed["store"],
        workspace.store_path().display().to_string()
    );
    assert_eq!(listed["count"], 1);
}

#[test]
fn run_due_runs_each_due_entry_once_as_a_prompt_turn_and_records_the_result() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let server = runtime
        .block_on(MockAnthropicService::spawn())
        .expect("mock service");
    let base_url = server.base_url();
    let workspace = Workspace::new("run");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_secs();
    workspace.write_store(&[
        entry(
            "due",
            "@yearly",
            &format!("{SCENARIO_PREFIX}streaming_text"),
            0,
            None,
        ),
        // February 29 at midnight, created just now: not due for years.
        entry("later", "0 0 29 2 *", "not yet", now, None),
    ]);

    let output = workspace.claw(
        &workspace.project.join("src"),
        Some(&base_url),
        &[
            "--model",
            "sonnet",
            "--output-format",
            "json",
            "cron",
            "run-due",
        ],
    );
    assert_success(&output);
    let report = stdout_json(&output);
    let due = report_entry(&report, "due");
    assert_eq!(due["action"], "ran", "{report}");
    assert_eq!(due["status"], "ok", "{report}");
    assert_eq!(due["permission_mode"], "workspace-write");
    assert!(
        due["message"]
            .as_str()
            .expect("message")
            .contains("Mock streaming"),
        "{report}"
    );
    assert_eq!(report_entry(&report, "later")["action"], "not_due");

    let stored = workspace.read_store();
    let due = &stored["entries"][0];
    assert_eq!(due["cron_id"], "due");
    assert_eq!(due["last_status"], "ok");
    assert_eq!(due["last_error"], Value::Null);
    assert_eq!(due["run_count"], 1);
    let last_run = due["last_run"].as_u64().expect("last_run recorded");
    assert!(
        last_run >= now && last_run <= now + 600,
        "{last_run} vs {now}"
    );
    assert!(due["last_duration_ms"].is_u64());
    assert_eq!(stored["entries"][1]["last_run"], Value::Null);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(workspace.store_path())
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // The turn ran in the project directory and saved its session there.
    let sessions = workspace.project.join(".claw").join("sessions");
    assert!(
        fs::read_dir(&sessions).is_ok_and(|mut entries| entries.next().is_some()),
        "a session should be saved under {}",
        sessions.display()
    );
    let requests = runtime.block_on(server.captured_requests());
    assert_eq!(requests.len(), 1);

    // Right away again: nothing is due, nothing is sent.
    let output = workspace.claw(
        &workspace.project,
        Some(&base_url),
        &[
            "--model",
            "sonnet",
            "--output-format",
            "json",
            "cron",
            "run-due",
        ],
    );
    assert_success(&output);
    assert_eq!(
        report_entry(&stdout_json(&output), "due")["action"],
        "not_due"
    );
    assert_eq!(runtime.block_on(server.captured_requests()).len(), 1);
    assert_eq!(workspace.read_store()["entries"][0]["run_count"], 1);
}

/// Reads one request (headers and a `content-length` body), so that closing the socket does
/// not reset the connection before the client has read the answer.
fn read_request(stream: &mut std::net::TcpStream) {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4_096];
    loop {
        let Ok(read) = stream.read(&mut chunk) else {
            return;
        };
        if read == 0 {
            return;
        }
        request.extend_from_slice(&chunk[..read]);
        let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
        let body_len = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if request.len() >= header_end + 4 + body_len {
            return;
        }
    }
}

/// Answers every request with HTTP 400, like an API that rejects the request.
fn spawn_rejecting_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            read_request(&mut stream);
            let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"cron test rejection"}}"#;
            let _ = write!(
                stream,
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}")
}

#[test]
fn failed_turns_record_the_error_and_fail_the_invocation() {
    let base_url = spawn_rejecting_server();
    let workspace = Workspace::new("failure");
    workspace.write_store(&[entry("due", "@yearly", "will be rejected", 0, None)]);

    let output = workspace.claw(
        &workspace.project,
        Some(&base_url),
        &["--output-format", "json", "cron", "run-due"],
    );
    assert!(
        !output.status.success(),
        "a failed entry fails the invocation"
    );
    let report = stdout_json(&output);
    let due = report_entry(&report, "due");
    assert_eq!(due["action"], "ran");
    assert_eq!(due["status"], "error");
    let error = due["error"].as_str().expect("error");
    assert!(error.contains("cron test rejection"), "{error}");
    assert!(!error.contains("claw --help"), "{error}");

    let stored = &workspace.read_store()["entries"][0];
    assert_eq!(stored["last_status"], "error");
    assert!(stored["last_error"]
        .as_str()
        .expect("last_error")
        .contains("cron test rejection"));
    assert_eq!(stored["run_count"], 1);
    assert!(stored["last_run"].is_u64());
}

#[test]
fn entries_locked_by_another_run_due_are_skipped() {
    let workspace = Workspace::new("locked");
    workspace.write_store(&[entry("due", "@yearly", "locked entry", 0, None)]);
    let lock_dir = workspace.project.join(".claw").join("cron-locks");
    fs::create_dir_all(&lock_dir).expect("lock dir");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_dir.join("due.lock"))
        .expect("lock file");
    lock.try_lock().expect("take the entry's run lock");

    // No API is reachable: if the entry ran anyway, it would fail.
    let output = workspace.claw(
        &workspace.project,
        Some("http://127.0.0.1:9"),
        &["--output-format", "json", "cron", "run-due"],
    );
    assert_success(&output);
    let due = report_entry(&stdout_json(&output), "due").clone();
    assert_eq!(due["action"], "skipped");
    assert_eq!(due["reason"], "running elsewhere");
    assert_eq!(
        workspace.read_store()["entries"][0]["last_run"],
        Value::Null
    );

    let output = workspace.claw(&workspace.project, None, &["cron", "list"]);
    assert_success(&output);
    drop(lock);
}

#[test]
fn a_corrupt_store_is_reported_and_left_alone() {
    let workspace = Workspace::new("corrupt");
    fs::create_dir_all(workspace.project.join(".claw")).expect("claw dir");
    fs::write(workspace.store_path(), "{\"version\": 1, \"entries\": [").expect("corrupt");

    for args in [&["cron", "list"][..], &["cron", "run-due"][..]] {
        let output = workspace.claw(&workspace.project, None, args);
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("is corrupt"), "{stderr}");
        assert!(
            stderr.contains(&workspace.store_path().display().to_string()),
            "{stderr}"
        );
    }
    assert_eq!(
        fs::read_to_string(workspace.store_path()).expect("read"),
        "{\"version\": 1, \"entries\": ["
    );
}
