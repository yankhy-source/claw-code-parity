//! `/bughunter`, `/ultraplan`, `/commit`, `/pr` and `/issue` expand to a prompt template and run
//! as a turn through the model, instead of printing a static description of what they would do.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mock_anthropic_service::{MockAnthropicService, SCENARIO_PREFIX};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn workflow_slash_commands_run_their_prompt_through_the_model() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime should build");
    let server = runtime
        .block_on(MockAnthropicService::spawn())
        .expect("mock service should start");
    let root = unique_temp_dir("workflow-commands");
    for dir in ["project", "config-home", "home"] {
        fs::create_dir_all(root.join(dir)).expect("workspace dir should exist");
    }
    let scenario = format!("{SCENARIO_PREFIX}streaming_text");
    // /commit takes no arguments; its prompt carries `git status`, so an untracked file named
    // after the scenario routes it to the mock's scenario.
    let project = root.join("project");
    let git_init = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project)
        .status()
        .expect("git should run");
    assert!(git_init.success());
    fs::write(project.join(&scenario), "change\n").expect("untracked change");
    let stdin = format!(
        "/bughunter {scenario}\n/ultraplan {scenario}\n/pr {scenario}\n/issue {scenario}\n\
/commit\n/exit\n"
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_claw"))
        .current_dir(root.join("project"))
        .env_clear()
        .env("ANTHROPIC_API_KEY", "test-workflow-key")
        .env("ANTHROPIC_BASE_URL", server.base_url())
        .env("CLAW_CONFIG_HOME", root.join("config-home"))
        .env("HOME", root.join("home"))
        .env("NO_COLOR", "1")
        .env("PATH", "/usr/bin:/bin")
        .args(["--permission-mode", "read-only"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("claw should launch");
    child
        .stdin
        .take()
        .expect("stdin should be piped")
        .write_all(stdin.as_bytes())
        .expect("stdin should write");
    let output = child.wait_with_output().expect("claw should finish");
    let requests = runtime.block_on(server.captured_requests());
    let _ = fs::remove_dir_all(&root);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for command in ["/bughunter", "/ultraplan", "/commit", "/pr", "/issue"] {
        let marker = format!("You are running the {command} command");
        assert!(
            requests
                .iter()
                .any(|request| request.raw_body.contains(&marker)),
            "{command} should send its prompt template to the model; {} requests captured",
            requests.len()
        );
    }
    assert_eq!(
        stdout
            .matches("Mock streaming says hello from the parity harness.")
            .count(),
        5,
        "every command should stream the model's answer\nstdout:\n{stdout}"
    );
}

#[test]
fn inspection_commands_cannot_change_files_even_in_danger_full_access() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime should build");
    let server = runtime
        .block_on(MockAnthropicService::spawn())
        .expect("mock service should start");
    // The mock answers this scenario with a write_file tool use for generated/output.txt.
    let scenario = format!("{SCENARIO_PREFIX}write_file_allowed");

    for command in ["/bughunter", "/ultraplan"] {
        let root = unique_temp_dir("inspection-read-only");
        for dir in ["project", "config-home", "home"] {
            fs::create_dir_all(root.join(dir)).expect("workspace dir should exist");
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_claw"))
            .current_dir(root.join("project"))
            .env_clear()
            .env("ANTHROPIC_API_KEY", "test-workflow-key")
            .env("ANTHROPIC_BASE_URL", server.base_url())
            .env("CLAW_CONFIG_HOME", root.join("config-home"))
            .env("HOME", root.join("home"))
            .env("NO_COLOR", "1")
            .env("PATH", "/usr/bin:/bin")
            .args(["--permission-mode", "danger-full-access"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("claw should launch");
        child
            .stdin
            .take()
            .expect("stdin should be piped")
            .write_all(format!("{command} {scenario}\n/exit\n").as_bytes())
            .expect("stdin should write");
        let output = child.wait_with_output().expect("claw should finish");
        let written = root
            .join("project")
            .join("generated")
            .join("output.txt")
            .exists();
        let _ = fs::remove_dir_all(&root);

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{command}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            !written,
            "{command} let the model write a file\nstdout:\n{stdout}"
        );
    }
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_nanos();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "claw-{label}-{}-{nanos}-{counter}",
        std::process::id()
    ))
}
