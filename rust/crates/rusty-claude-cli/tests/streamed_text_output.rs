//! Text-mode turns draw a spinner, stream the rendered answer and then print the spinner's
//! final status. Replaying stdout the way a terminal draws it must leave the answer visible.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mock_anthropic_service::{MockAnthropicService, SCENARIO_PREFIX};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[test]
fn streamed_answer_is_still_on_screen_after_the_turn_finishes() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime should build");
    let server = runtime
        .block_on(MockAnthropicService::spawn())
        .expect("mock service should start");
    let root = unique_temp_dir("streamed-text");
    for dir in ["project", "config-home", "home"] {
        fs::create_dir_all(root.join(dir)).expect("workspace dir should exist");
    }

    let output = Command::new(env!("CARGO_BIN_EXE_claw"))
        .current_dir(root.join("project"))
        .env_clear()
        .env("ANTHROPIC_API_KEY", "test-streamed-text-key")
        .env("ANTHROPIC_BASE_URL", server.base_url())
        .env("CLAW_CONFIG_HOME", root.join("config-home"))
        .env("HOME", root.join("home"))
        .env("NO_COLOR", "1")
        .env("PATH", "/usr/bin:/bin")
        .args(["--permission-mode", "read-only"])
        .arg(format!("{SCENARIO_PREFIX}streaming_text"))
        .output()
        .expect("claw should launch");
    let _ = fs::remove_dir_all(&root);

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = screen(&output.stdout);
    let answer = lines
        .iter()
        .position(|line| line == "Mock streaming says hello from the parity harness.")
        .unwrap_or_else(|| panic!("answer should stay visible, screen: {lines:#?}"));
    let done = lines
        .iter()
        .position(|line| line.ends_with("Done"))
        .unwrap_or_else(|| panic!("turn should report completion, screen: {lines:#?}"));
    assert!(answer < done, "screen: {lines:#?}");
    assert!(
        !lines.iter().any(|line| line.contains("Thinking")),
        "the spinner label should be cleared, screen: {lines:#?}"
    );
}

/// Replays terminal output the way a terminal draws it (`\r`, `\n`, cursor save/restore,
/// move-to-column, clear-line) and returns the visible lines; colours are dropped.
fn screen(output: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(output);
    let mut lines: Vec<Vec<char>> = vec![Vec::new()];
    let (mut row, mut col) = (0_usize, 0_usize);
    let mut saved = (0_usize, 0_usize);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => {
                row += 1;
                col = 0;
            }
            '\r' => col = 0,
            '\u{1b}' => match chars.next() {
                Some('7') => saved = (row, col),
                Some('8') => (row, col) = saved,
                Some('[') => {
                    let mut params = String::new();
                    let mut command = None;
                    for next in chars.by_ref() {
                        if next.is_ascii_alphabetic() {
                            command = Some(next);
                            break;
                        }
                        params.push(next);
                    }
                    match command {
                        Some('G') => col = params.parse::<usize>().unwrap_or(1) - 1,
                        Some('K') if params == "2" => {
                            if let Some(line) = lines.get_mut(row) {
                                line.clear();
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            },
            _ => {
                while lines.len() <= row {
                    lines.push(Vec::new());
                }
                let line = &mut lines[row];
                while line.len() < col {
                    line.push(' ');
                }
                if col < line.len() {
                    line[col] = ch;
                } else {
                    line.push(ch);
                }
                col += 1;
            }
        }
    }
    lines
        .into_iter()
        .map(|line| line.into_iter().collect::<String>().trim_end().to_string())
        .collect()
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
