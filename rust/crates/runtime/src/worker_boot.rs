//! In-memory worker-boot state machine and control registry.
//!
//! This provides a foundational control plane for reliable worker startup:
//! trust-gate detection, ready-for-prompt handshakes, and prompt-misdelivery
//! detection/recovery all live above raw terminal transport.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Automatic replays of a misdelivered prompt before the worker is marked
/// failed. The first delivery does not count as a replay.
const MAX_PROMPT_REPLAYS: u32 = 2;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Spawning,
    TrustRequired,
    ReadyForPrompt,
    PromptAccepted,
    Running,
    Blocked,
    Finished,
    Failed,
}

impl std::fmt::Display for WorkerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawning => write!(f, "spawning"),
            Self::TrustRequired => write!(f, "trust_required"),
            Self::ReadyForPrompt => write!(f, "ready_for_prompt"),
            Self::PromptAccepted => write!(f, "prompt_accepted"),
            Self::Running => write!(f, "running"),
            Self::Blocked => write!(f, "blocked"),
            Self::Finished => write!(f, "finished"),
            Self::Failed => write!(f, "failed"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerFailureKind {
    TrustGate,
    PromptDelivery,
    Protocol,
    Provider,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerFailure {
    pub kind: WorkerFailureKind,
    pub message: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerEventKind {
    Spawning,
    TrustRequired,
    TrustResolved,
    ReadyForPrompt,
    PromptAccepted,
    PromptMisdelivery,
    PromptReplayArmed,
    Running,
    Restarted,
    Finished,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerEvent {
    pub seq: u64,
    pub kind: WorkerEventKind,
    pub status: WorkerStatus,
    pub detail: Option<String>,
    pub timestamp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Worker {
    pub worker_id: String,
    pub cwd: String,
    pub status: WorkerStatus,
    pub trust_auto_resolve: bool,
    pub trust_gate_cleared: bool,
    pub auto_recover_prompt_misdelivery: bool,
    pub prompt_delivery_attempts: u32,
    pub last_prompt: Option<String>,
    pub replay_prompt: Option<String>,
    pub last_error: Option<WorkerFailure>,
    pub created_at: u64,
    pub updated_at: u64,
    pub events: Vec<WorkerEvent>,
}

#[derive(Debug, Clone, Default)]
pub struct WorkerRegistry {
    inner: Arc<Mutex<WorkerRegistryInner>>,
}

#[derive(Debug, Default)]
struct WorkerRegistryInner {
    workers: HashMap<String, Worker>,
    /// Last terminal snapshot seen per worker, used to tell new output from
    /// text that was already on screen.
    screens: HashMap<String, String>,
    counter: u64,
}

impl WorkerRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn create(
        &self,
        cwd: &str,
        trusted_roots: &[String],
        auto_recover_prompt_misdelivery: bool,
    ) -> Worker {
        let mut inner = self.inner.lock().expect("worker registry lock poisoned");
        inner.counter += 1;
        let ts = now_secs();
        let worker_id = format!("worker_{:08x}_{}", ts, inner.counter);
        let trust_auto_resolve = trusted_roots
            .iter()
            .any(|root| path_matches_allowlist(cwd, root));
        let mut worker = Worker {
            worker_id: worker_id.clone(),
            cwd: cwd.to_owned(),
            status: WorkerStatus::Spawning,
            trust_auto_resolve,
            trust_gate_cleared: false,
            auto_recover_prompt_misdelivery,
            prompt_delivery_attempts: 0,
            last_prompt: None,
            replay_prompt: None,
            last_error: None,
            created_at: ts,
            updated_at: ts,
            events: Vec::new(),
        };
        push_event(
            &mut worker,
            WorkerEventKind::Spawning,
            WorkerStatus::Spawning,
            Some("worker created".to_string()),
        );
        inner.workers.insert(worker_id, worker.clone());
        worker
    }

    #[must_use]
    pub fn get(&self, worker_id: &str) -> Option<Worker> {
        let inner = self.inner.lock().expect("worker registry lock poisoned");
        inner.workers.get(worker_id).cloned()
    }

    pub fn observe(&self, worker_id: &str, screen_text: &str) -> Result<Worker, String> {
        let mut guard = self.inner.lock().expect("worker registry lock poisoned");
        let inner = &mut *guard;
        let worker = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| format!("worker not found: {worker_id}"))?;
        let previous_screen = inner
            .screens
            .insert(worker_id.to_owned(), screen_text.to_owned());

        // Terminal and operator-gated states only change through explicit
        // control calls (restart, resolve_trust, observe_completion), never
        // because some text showed up on screen.
        if matches!(
            worker.status,
            WorkerStatus::Finished
                | WorkerStatus::Failed
                | WorkerStatus::Blocked
                | WorkerStatus::TrustRequired
        ) {
            return Ok(worker.clone());
        }

        let lowered = screen_text.to_ascii_lowercase();
        let screen_lines = screen_text.lines().collect::<Vec<_>>();
        let first_new_line = first_new_line_index(previous_screen.as_deref(), &screen_lines);

        // Trust prompts only matter while the worker is still booting.
        if worker.status == WorkerStatus::Spawning
            && !worker.trust_gate_cleared
            && detect_trust_prompt(&lowered)
        {
            worker.status = WorkerStatus::TrustRequired;
            worker.last_error = Some(WorkerFailure {
                kind: WorkerFailureKind::TrustGate,
                message: "worker boot blocked on trust prompt".to_string(),
                created_at: now_secs(),
            });
            push_event(
                worker,
                WorkerEventKind::TrustRequired,
                WorkerStatus::TrustRequired,
                Some("trust prompt detected".to_string()),
            );

            if worker.trust_auto_resolve {
                worker.trust_gate_cleared = true;
                worker.last_error = None;
                worker.status = WorkerStatus::Spawning;
                push_event(
                    worker,
                    WorkerEventKind::TrustResolved,
                    WorkerStatus::Spawning,
                    Some("allowlisted repo auto-resolved trust prompt".to_string()),
                );
            } else {
                return Ok(worker.clone());
            }
        }

        // Misdelivery and the running handshake only apply to a prompt that
        // was just sent, and only to output that appeared since the last
        // observation.
        if worker.status == WorkerStatus::PromptAccepted {
            if let Some(prompt) = worker.last_prompt.clone() {
                let lowered_lines = screen_lines
                    .iter()
                    .map(|line| line.to_ascii_lowercase())
                    .collect::<Vec<_>>();
                if detect_prompt_misdelivery(&lowered_lines, first_new_line, &prompt) {
                    record_prompt_misdelivery(worker, prompt);
                    return Ok(worker.clone());
                }
                let echo = PromptEcho::new(&prompt);
                if lowered_lines[first_new_line..]
                    .iter()
                    .any(|line| is_running_cue_line(line, &echo))
                {
                    worker.status = WorkerStatus::Running;
                    worker.last_error = None;
                    push_event(
                        worker,
                        WorkerEventKind::Running,
                        WorkerStatus::Running,
                        Some("worker accepted prompt and started running".to_string()),
                    );
                }
            }
            return Ok(worker.clone());
        }

        if worker.status == WorkerStatus::Spawning && detect_ready_for_prompt(screen_text, &lowered)
        {
            worker.status = WorkerStatus::ReadyForPrompt;
            if matches!(
                worker.last_error.as_ref().map(|failure| failure.kind),
                Some(WorkerFailureKind::TrustGate)
            ) {
                worker.last_error = None;
            }
            push_event(
                worker,
                WorkerEventKind::ReadyForPrompt,
                WorkerStatus::ReadyForPrompt,
                Some("worker is ready for prompt delivery".to_string()),
            );
        }

        Ok(worker.clone())
    }

    pub fn resolve_trust(&self, worker_id: &str) -> Result<Worker, String> {
        let mut inner = self.inner.lock().expect("worker registry lock poisoned");
        let worker = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| format!("worker not found: {worker_id}"))?;

        if worker.status != WorkerStatus::TrustRequired {
            return Err(format!(
                "worker {worker_id} is not waiting on trust; current status: {}",
                worker.status
            ));
        }

        worker.trust_gate_cleared = true;
        worker.last_error = None;
        worker.status = WorkerStatus::Spawning;
        push_event(
            worker,
            WorkerEventKind::TrustResolved,
            WorkerStatus::Spawning,
            Some("trust prompt resolved manually".to_string()),
        );
        Ok(worker.clone())
    }

    pub fn send_prompt(&self, worker_id: &str, prompt: Option<&str>) -> Result<Worker, String> {
        let mut inner = self.inner.lock().expect("worker registry lock poisoned");
        let worker = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| format!("worker not found: {worker_id}"))?;

        if worker.status != WorkerStatus::ReadyForPrompt {
            return Err(format!(
                "worker {worker_id} is not ready for prompt delivery; current status: {}",
                worker.status
            ));
        }

        let next_prompt = prompt
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| worker.replay_prompt.clone())
            .ok_or_else(|| format!("worker {worker_id} has no prompt to send or replay"))?;

        worker.prompt_delivery_attempts += 1;
        worker.last_prompt = Some(next_prompt.clone());
        worker.replay_prompt = None;
        worker.last_error = None;
        worker.status = WorkerStatus::PromptAccepted;
        push_event(
            worker,
            WorkerEventKind::PromptAccepted,
            WorkerStatus::PromptAccepted,
            Some(format!(
                "prompt accepted for delivery: {}",
                prompt_preview(&next_prompt)
            )),
        );
        Ok(worker.clone())
    }

    pub fn await_ready(&self, worker_id: &str) -> Result<WorkerReadySnapshot, String> {
        let worker = self
            .get(worker_id)
            .ok_or_else(|| format!("worker not found: {worker_id}"))?;

        Ok(WorkerReadySnapshot {
            worker_id: worker.worker_id.clone(),
            status: worker.status,
            ready: worker.status == WorkerStatus::ReadyForPrompt,
            blocked: matches!(
                worker.status,
                WorkerStatus::TrustRequired | WorkerStatus::Blocked
            ),
            replay_prompt_ready: worker.replay_prompt.is_some(),
            last_error: worker.last_error.clone(),
        })
    }

    pub fn restart(&self, worker_id: &str) -> Result<Worker, String> {
        let mut guard = self.inner.lock().expect("worker registry lock poisoned");
        let inner = &mut *guard;
        let worker = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| format!("worker not found: {worker_id}"))?;
        // A restarted worker draws a fresh screen; nothing on it is stale.
        inner.screens.remove(worker_id);
        worker.status = WorkerStatus::Spawning;
        worker.trust_gate_cleared = false;
        worker.last_prompt = None;
        worker.replay_prompt = None;
        worker.last_error = None;
        worker.prompt_delivery_attempts = 0;
        push_event(
            worker,
            WorkerEventKind::Restarted,
            WorkerStatus::Spawning,
            Some("worker restarted".to_string()),
        );
        Ok(worker.clone())
    }

    pub fn terminate(&self, worker_id: &str) -> Result<Worker, String> {
        let mut inner = self.inner.lock().expect("worker registry lock poisoned");
        let worker = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| format!("worker not found: {worker_id}"))?;
        worker.status = WorkerStatus::Finished;
        push_event(
            worker,
            WorkerEventKind::Finished,
            WorkerStatus::Finished,
            Some("worker terminated by control plane".to_string()),
        );
        Ok(worker.clone())
    }

    /// Classify session completion and transition worker to appropriate terminal state.
    /// Detects degraded completions (finish="unknown" with zero tokens) as provider failures.
    ///
    /// Only a worker with a prompt in flight (`PromptAccepted` or `Running`)
    /// can complete; anything else is rejected, so a finished or failed
    /// worker cannot be relabelled and a booting one cannot be ended here.
    pub fn observe_completion(
        &self,
        worker_id: &str,
        finish_reason: &str,
        tokens_output: u64,
    ) -> Result<Worker, String> {
        let mut inner = self.inner.lock().expect("worker registry lock poisoned");
        let worker = inner
            .workers
            .get_mut(worker_id)
            .ok_or_else(|| format!("worker not found: {worker_id}"))?;

        if !matches!(
            worker.status,
            WorkerStatus::PromptAccepted | WorkerStatus::Running
        ) {
            return Err(format!(
                "worker {worker_id} has no prompt in flight to complete; current status: {}",
                worker.status
            ));
        }

        // Detect degraded completion: finish=unknown with zero output is provider failure
        let is_provider_failure =
            (finish_reason == "unknown" && tokens_output == 0) || finish_reason == "error";

        if is_provider_failure {
            let message = if finish_reason == "unknown" && tokens_output == 0 {
                "session completed with finish='unknown' and zero output — provider degraded or context exhausted".to_string()
            } else {
                format!("session failed with finish='{finish_reason}' — provider error")
            };

            worker.last_error = Some(WorkerFailure {
                kind: WorkerFailureKind::Provider,
                message,
                created_at: now_secs(),
            });
            worker.status = WorkerStatus::Failed;
            push_event(
                worker,
                WorkerEventKind::Failed,
                WorkerStatus::Failed,
                Some("provider failure classified".to_string()),
            );
        } else {
            // Normal completion
            worker.status = WorkerStatus::Finished;
            worker.last_error = None;
            push_event(
                worker,
                WorkerEventKind::Finished,
                WorkerStatus::Finished,
                Some(format!(
                    "session completed: finish='{finish_reason}', tokens={tokens_output}"
                )),
            );
        }

        Ok(worker.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerReadySnapshot {
    pub worker_id: String,
    pub status: WorkerStatus,
    pub ready: bool,
    pub blocked: bool,
    pub replay_prompt_ready: bool,
    pub last_error: Option<WorkerFailure>,
}

/// Record a shell misdelivery: re-arm the prompt for replay while the replay
/// budget lasts, then fail the worker instead of looping forever.
fn record_prompt_misdelivery(worker: &mut Worker, prompt: String) {
    let detail = prompt_preview(&prompt);
    worker.last_error = Some(WorkerFailure {
        kind: WorkerFailureKind::PromptDelivery,
        message: format!("worker prompt landed in shell instead of coding agent: {detail}"),
        created_at: now_secs(),
    });
    push_event(
        worker,
        WorkerEventKind::PromptMisdelivery,
        WorkerStatus::Blocked,
        Some("shell misdelivery detected".to_string()),
    );
    if !worker.auto_recover_prompt_misdelivery {
        worker.status = WorkerStatus::Blocked;
        return;
    }
    if worker.prompt_delivery_attempts > MAX_PROMPT_REPLAYS {
        let attempts = worker.prompt_delivery_attempts;
        worker.status = WorkerStatus::Failed;
        worker.last_error = Some(WorkerFailure {
            kind: WorkerFailureKind::PromptDelivery,
            message: format!(
                "worker prompt landed in shell instead of coding agent after {attempts} delivery attempts; replay limit reached: {detail}"
            ),
            created_at: now_secs(),
        });
        push_event(
            worker,
            WorkerEventKind::Failed,
            WorkerStatus::Failed,
            Some(format!(
                "prompt replay limit of {MAX_PROMPT_REPLAYS} reached after shell misdelivery"
            )),
        );
        return;
    }
    worker.replay_prompt = Some(prompt);
    worker.status = WorkerStatus::ReadyForPrompt;
    push_event(
        worker,
        WorkerEventKind::PromptReplayArmed,
        WorkerStatus::ReadyForPrompt,
        Some("prompt replay armed after shell misdelivery".to_string()),
    );
}

/// Index of the first line of `current` that was not already on the previous
/// screen. Output that was appended (or scrolled up) keeps its old lines at
/// the top. The previous screen's last line may also have been redrawn in
/// place (the line the cursor sits on, such as a shell prompt being typed
/// into), so a match that leaves that line out counts too; it is then new.
/// Anything else counts as a fresh screen.
fn first_new_line_index(previous: Option<&str>, current: &[&str]) -> usize {
    let Some(previous) = previous else {
        return 0;
    };
    let previous = previous.lines().collect::<Vec<_>>();
    let overlap = |previous: &[&str]| {
        let longest = previous.len().min(current.len());
        (1..=longest)
            .rev()
            .find(|&overlap| previous[previous.len() - overlap..] == current[..overlap])
    };
    overlap(&previous)
        .or_else(|| {
            previous
                .split_last()
                .and_then(|(_, kept_lines)| overlap(kept_lines))
        })
        .unwrap_or(0)
}

fn push_event(
    worker: &mut Worker,
    kind: WorkerEventKind,
    status: WorkerStatus,
    detail: Option<String>,
) {
    let timestamp = now_secs();
    let seq = worker.events.len() as u64 + 1;
    worker.updated_at = timestamp;
    worker.events.push(WorkerEvent {
        seq,
        kind,
        status,
        detail,
        timestamp,
    });
}

fn path_matches_allowlist(cwd: &str, trusted_root: &str) -> bool {
    let cwd = normalize_path(cwd);
    let trusted_root = normalize_path(trusted_root);
    cwd == trusted_root || cwd.starts_with(&trusted_root)
}

fn normalize_path(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| Path::new(path).to_path_buf())
}

fn detect_trust_prompt(lowered: &str) -> bool {
    [
        "do you trust the files in this folder",
        "trust the files in this folder",
        "trust this folder",
        "allow and continue",
        "yes, proceed",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
}

fn detect_ready_for_prompt(screen_text: &str, lowered: &str) -> bool {
    if [
        "ready for input",
        "ready for your input",
        "ready for prompt",
        "send a message",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
    {
        return true;
    }

    let Some(last_non_empty) = screen_text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
    else {
        return false;
    };
    let trimmed = last_non_empty.trim();
    if is_shell_prompt(trimmed) {
        return false;
    }

    trimmed == ">"
        || trimmed == "›"
        || trimmed == "❯"
        || trimmed.starts_with("> ")
        || trimmed.starts_with("› ")
        || trimmed.starts_with("❯ ")
        || trimmed.contains("│ >")
        || trimmed.contains("│ ›")
        || trimmed.contains("│ ❯")
}

fn detect_running_cue(lowered: &str) -> bool {
    [
        "thinking",
        "working",
        "running tests",
        "inspecting",
        "analyzing",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
}

fn is_shell_prompt(trimmed: &str) -> bool {
    trimmed.ends_with('$')
        || trimmed.ends_with('%')
        || trimmed.ends_with('#')
        || trimmed.starts_with('$')
        || trimmed.starts_with('%')
        || trimmed.starts_with('#')
}

/// The text a terminal shows when it echoes a sent prompt back, lowercased.
struct PromptEcho {
    /// The prompt's first non-empty line: what a shell runs, and fails on,
    /// first.
    first_line: String,
    /// Every non-empty prompt line, to recognise echoed prompt text.
    lines: Vec<String>,
}

impl PromptEcho {
    fn new(prompt: &str) -> Self {
        let lines = prompt
            .lines()
            .map(|line| line.trim().to_ascii_lowercase())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        Self {
            first_line: lines.first().cloned().unwrap_or_default(),
            lines,
        }
    }

    /// Whether a lowercased screen line echoes the start of the prompt.
    fn starts_on(&self, lowered_line: &str) -> bool {
        !self.first_line.is_empty() && lowered_line.contains(&self.first_line)
    }

    /// Whether a lowercased screen line echoes any line of the prompt.
    fn is_part_of(&self, lowered_line: &str) -> bool {
        self.lines.iter().any(|line| lowered_line.contains(line))
    }
}

/// Agent activity on a lowercased screen line. The prompt's own echo and
/// shell errors (which quote the failed words back) never count, or a
/// prompt such as "Keep working on it" would look like a running agent.
fn is_running_cue_line(lowered_line: &str, echo: &PromptEcho) -> bool {
    detect_running_cue(lowered_line)
        && !echo.is_part_of(lowered_line)
        && !is_shell_error_line(lowered_line)
}

/// A misdelivered prompt shows up as a shell error printed directly after
/// the shell echoed the prompt back (blank lines aside). Only errors that are
/// new since the last observation count, each judged against its own echo,
/// and any agent activity after that echo rules it out: a coding agent that
/// echoes the prompt and then reports a failed tool call was not misdelivered.
fn detect_prompt_misdelivery(
    lowered_lines: &[String],
    first_new_line: usize,
    prompt: &str,
) -> bool {
    let echo = PromptEcho::new(prompt);
    (first_new_line..lowered_lines.len()).any(|error_index| {
        if !is_shell_error_line(&lowered_lines[error_index]) {
            return false;
        }
        let Some(echo_index) = (0..error_index)
            .rev()
            .find(|&index| !lowered_lines[index].trim().is_empty())
        else {
            return false;
        };
        echo.starts_on(&lowered_lines[echo_index])
            && !lowered_lines[echo_index + 1..]
                .iter()
                .any(|line| is_running_cue_line(line, &echo))
    })
}

fn is_shell_error_line(lowered_line: &str) -> bool {
    [
        "command not found",
        "syntax error near unexpected token",
        "parse error near",
        "no such file or directory",
        "unknown command",
    ]
    .iter()
    .any(|needle| lowered_line.contains(needle))
}

fn prompt_preview(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.chars().count() <= 48 {
        return trimmed.to_string();
    }
    let preview = trimmed.chars().take(48).collect::<String>();
    format!("{}…", preview.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlisted_trust_prompt_auto_resolves_then_reaches_ready_state() {
        let registry = WorkerRegistry::new();
        let worker = registry.create(
            "/tmp/worktrees/repo-a",
            &["/tmp/worktrees".to_string()],
            true,
        );

        let after_trust = registry
            .observe(
                &worker.worker_id,
                "Do you trust the files in this folder?\n1. Yes, proceed\n2. No",
            )
            .expect("trust observe should succeed");
        assert_eq!(after_trust.status, WorkerStatus::Spawning);
        assert!(after_trust.trust_gate_cleared);
        assert!(after_trust
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::TrustRequired));
        assert!(after_trust
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::TrustResolved));

        let ready = registry
            .observe(&worker.worker_id, "Ready for your input\n>")
            .expect("ready observe should succeed");
        assert_eq!(ready.status, WorkerStatus::ReadyForPrompt);
        assert!(ready.last_error.is_none());
    }

    #[test]
    fn trust_prompt_blocks_non_allowlisted_worker_until_resolved() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-b", &[], true);

        let blocked = registry
            .observe(
                &worker.worker_id,
                "Do you trust the files in this folder?\n1. Yes, proceed\n2. No",
            )
            .expect("trust observe should succeed");
        assert_eq!(blocked.status, WorkerStatus::TrustRequired);
        assert_eq!(
            blocked.last_error.expect("trust error should exist").kind,
            WorkerFailureKind::TrustGate
        );

        let send_before_resolve = registry.send_prompt(&worker.worker_id, Some("ship it"));
        assert!(send_before_resolve
            .expect_err("prompt delivery should be gated")
            .contains("not ready for prompt delivery"));

        let resolved = registry
            .resolve_trust(&worker.worker_id)
            .expect("manual trust resolution should succeed");
        assert_eq!(resolved.status, WorkerStatus::Spawning);
        assert!(resolved.trust_gate_cleared);
    }

    #[test]
    fn ready_detection_ignores_plain_shell_prompts() {
        assert!(!detect_ready_for_prompt("bellman@host %", "bellman@host %"));
        assert!(!detect_ready_for_prompt("/tmp/repo $", "/tmp/repo $"));
        assert!(detect_ready_for_prompt("│ >", "│ >"));
    }

    #[test]
    fn prompt_misdelivery_is_detected_and_replay_can_be_rearmed() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-c", &[], true);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");

        let accepted = registry
            .send_prompt(&worker.worker_id, Some("Implement worker handshake"))
            .expect("prompt send should succeed");
        assert_eq!(accepted.status, WorkerStatus::PromptAccepted);
        assert_eq!(accepted.prompt_delivery_attempts, 1);

        let recovered = registry
            .observe(
                &worker.worker_id,
                "% Implement worker handshake\nzsh: command not found: Implement",
            )
            .expect("misdelivery observe should succeed");
        assert_eq!(recovered.status, WorkerStatus::ReadyForPrompt);
        assert_eq!(
            recovered
                .last_error
                .expect("misdelivery error should exist")
                .kind,
            WorkerFailureKind::PromptDelivery
        );
        assert_eq!(
            recovered.replay_prompt.as_deref(),
            Some("Implement worker handshake")
        );
        assert!(recovered
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::PromptMisdelivery));
        assert!(recovered
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::PromptReplayArmed));

        let replayed = registry
            .send_prompt(&worker.worker_id, None)
            .expect("replay send should succeed");
        assert_eq!(replayed.status, WorkerStatus::PromptAccepted);
        assert!(replayed.replay_prompt.is_none());
        assert_eq!(replayed.prompt_delivery_attempts, 2);
    }

    #[test]
    fn await_ready_surfaces_blocked_or_ready_worker_state() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-d", &[], false);

        let initial = registry
            .await_ready(&worker.worker_id)
            .expect("await should succeed");
        assert!(!initial.ready);
        assert!(!initial.blocked);

        registry
            .observe(
                &worker.worker_id,
                "Do you trust the files in this folder?\n1. Yes, proceed\n2. No",
            )
            .expect("trust observe should succeed");
        let blocked = registry
            .await_ready(&worker.worker_id)
            .expect("await should succeed");
        assert!(!blocked.ready);
        assert!(blocked.blocked);

        registry
            .resolve_trust(&worker.worker_id)
            .expect("manual trust resolution should succeed");
        registry
            .observe(&worker.worker_id, "Ready for your input\n>")
            .expect("ready observe should succeed");
        let ready = registry
            .await_ready(&worker.worker_id)
            .expect("await should succeed");
        assert!(ready.ready);
        assert!(!ready.blocked);
        assert!(ready.last_error.is_none());
    }

    #[test]
    fn restart_and_terminate_reset_or_finish_worker() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-e", &[], true);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");
        registry
            .send_prompt(&worker.worker_id, Some("Run tests"))
            .expect("prompt send should succeed");

        let restarted = registry
            .restart(&worker.worker_id)
            .expect("restart should succeed");
        assert_eq!(restarted.status, WorkerStatus::Spawning);
        assert_eq!(restarted.prompt_delivery_attempts, 0);
        assert!(restarted.last_prompt.is_none());

        let finished = registry
            .terminate(&worker.worker_id)
            .expect("terminate should succeed");
        assert_eq!(finished.status, WorkerStatus::Finished);
        assert!(finished
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::Finished));
    }

    #[test]
    fn observe_completion_classifies_provider_failure_on_unknown_finish_zero_tokens() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-f", &[], true);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");
        registry
            .send_prompt(&worker.worker_id, Some("Run tests"))
            .expect("prompt send should succeed");

        // Simulate degraded completion: finish="unknown", zero output
        let failed = registry
            .observe_completion(&worker.worker_id, "unknown", 0)
            .expect("completion observe should succeed");

        assert_eq!(failed.status, WorkerStatus::Failed);
        let error = failed.last_error.expect("provider error should exist");
        assert_eq!(error.kind, WorkerFailureKind::Provider);
        assert!(error.message.contains("provider degraded"));
        assert!(failed
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::Failed));
    }

    #[test]
    fn observe_completion_accepts_normal_finish_with_tokens() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-g", &[], true);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");
        registry
            .send_prompt(&worker.worker_id, Some("Run tests"))
            .expect("prompt send should succeed");

        // Normal completion with output
        let finished = registry
            .observe_completion(&worker.worker_id, "stop", 150)
            .expect("completion observe should succeed");

        assert_eq!(finished.status, WorkerStatus::Finished);
        assert!(finished.last_error.is_none());
        assert!(finished
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::Finished));
    }

    #[test]
    fn observe_completion_only_applies_to_a_worker_running_a_prompt() {
        let registry = WorkerRegistry::new();

        let spawning = registry.create("/tmp/repo-u", &[], true);
        assert!(registry
            .observe_completion(&spawning.worker_id, "stop", 5)
            .expect_err("a booting worker has nothing to complete")
            .contains("current status: spawning"));
        let ready = registry
            .observe(&spawning.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");
        assert_eq!(ready.status, WorkerStatus::ReadyForPrompt);
        assert!(registry
            .observe_completion(&spawning.worker_id, "stop", 5)
            .is_err());
        assert_eq!(
            registry.get(&spawning.worker_id).expect("worker").status,
            WorkerStatus::ReadyForPrompt
        );

        // A classified failure cannot be relabelled as a clean finish.
        let failed = ready_worker_with_prompt(&registry, "/tmp/repo-v", "Run tests");
        registry
            .observe_completion(&failed.worker_id, "error", 0)
            .expect("completion of a sent prompt should succeed");
        assert!(registry
            .observe_completion(&failed.worker_id, "stop", 5)
            .is_err());
        let still_failed = registry.get(&failed.worker_id).expect("worker");
        assert_eq!(still_failed.status, WorkerStatus::Failed);
        assert_eq!(
            still_failed.last_error.expect("provider error kept").kind,
            WorkerFailureKind::Provider
        );

        let finished = ready_worker_with_prompt(&registry, "/tmp/repo-w", "Run tests");
        registry
            .terminate(&finished.worker_id)
            .expect("terminate should succeed");
        assert!(registry
            .observe_completion(&finished.worker_id, "error", 0)
            .is_err());
        assert_eq!(
            registry.get(&finished.worker_id).expect("worker").status,
            WorkerStatus::Finished
        );

        let running = ready_worker_with_prompt(&registry, "/tmp/repo-x", "Run tests");
        registry
            .observe(&running.worker_id, "> Run tests\nThinking…")
            .expect("observe should succeed");
        let done = registry
            .observe_completion(&running.worker_id, "stop", 12)
            .expect("a running worker can complete");
        assert_eq!(done.status, WorkerStatus::Finished);
    }

    fn ready_worker_with_prompt(registry: &WorkerRegistry, cwd: &str, prompt: &str) -> Worker {
        let worker = registry.create(cwd, &[], true);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");
        registry
            .send_prompt(&worker.worker_id, Some(prompt))
            .expect("prompt send should succeed")
    }

    #[test]
    fn observe_does_not_resurrect_terminal_or_gated_workers() {
        let registry = WorkerRegistry::new();
        let ready_screen = "Ready for your input\n>";

        let finished = ready_worker_with_prompt(&registry, "/tmp/repo-h", "Run tests");
        registry
            .terminate(&finished.worker_id)
            .expect("terminate should succeed");
        let after = registry
            .observe(&finished.worker_id, ready_screen)
            .expect("observe should succeed");
        assert_eq!(after.status, WorkerStatus::Finished);

        let failed = ready_worker_with_prompt(&registry, "/tmp/repo-i", "Run tests");
        registry
            .observe_completion(&failed.worker_id, "unknown", 0)
            .expect("completion should succeed");
        let after = registry
            .observe(&failed.worker_id, ready_screen)
            .expect("observe should succeed");
        assert_eq!(after.status, WorkerStatus::Failed);
        assert_eq!(
            after.last_error.expect("provider failure kept").kind,
            WorkerFailureKind::Provider
        );

        let blocked = registry.create("/tmp/repo-j", &[], false);
        registry
            .observe(&blocked.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");
        registry
            .send_prompt(&blocked.worker_id, Some("Fix the build"))
            .expect("prompt send should succeed");
        let misdelivered = registry
            .observe(
                &blocked.worker_id,
                "$ Fix the build\nbash: Fix: command not found",
            )
            .expect("misdelivery observe should succeed");
        assert_eq!(misdelivered.status, WorkerStatus::Blocked);
        let after = registry
            .observe(&blocked.worker_id, ready_screen)
            .expect("observe should succeed");
        assert_eq!(after.status, WorkerStatus::Blocked);

        let accepted = ready_worker_with_prompt(&registry, "/tmp/repo-k", "Ship it");
        let after = registry
            .observe(&accepted.worker_id, "> Ship it\n>")
            .expect("observe should succeed");
        assert_eq!(after.status, WorkerStatus::PromptAccepted);
        assert!(registry
            .send_prompt(&accepted.worker_id, Some("second prompt"))
            .is_err());

        let gated = registry.create("/tmp/repo-l", &[], true);
        registry
            .observe(
                &gated.worker_id,
                "Do you trust the files in this folder?\n1. Yes, proceed\n2. No",
            )
            .expect("trust observe should succeed");
        let after = registry
            .observe(&gated.worker_id, ready_screen)
            .expect("observe should succeed");
        assert_eq!(after.status, WorkerStatus::TrustRequired);
        assert_eq!(
            after.last_error.expect("trust error kept").kind,
            WorkerFailureKind::TrustGate
        );
    }

    #[test]
    fn running_requires_a_delivered_prompt() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-m", &[], true);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");

        let idle = registry
            .observe(&worker.worker_id, "Thinking about nothing\n>")
            .expect("observe should succeed");
        assert_eq!(idle.status, WorkerStatus::ReadyForPrompt);
        assert!(idle.last_prompt.is_none());

        registry
            .send_prompt(&worker.worker_id, Some("Refactor the parser"))
            .expect("prompt send should succeed");
        let running = registry
            .observe(&worker.worker_id, "> Refactor the parser\nThinking…")
            .expect("observe should succeed");
        assert_eq!(running.status, WorkerStatus::Running);
    }

    #[test]
    fn misdelivery_is_not_detected_in_normal_running_output() {
        let registry = WorkerRegistry::new();
        let worker = ready_worker_with_prompt(&registry, "/tmp/repo-n", "cat the config file");
        registry
            .observe(&worker.worker_id, "> cat the config file\nWorking…")
            .expect("observe should succeed");

        let still_running = registry
            .observe(
                &worker.worker_id,
                "> cat the config file\nWorking…\nRead config.toml: No such file or directory",
            )
            .expect("observe should succeed");
        assert_eq!(still_running.status, WorkerStatus::Running);
        assert!(still_running.last_error.is_none());
        assert!(!still_running
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::PromptMisdelivery));
    }

    #[test]
    fn misdelivery_ignores_stale_screen_and_stops_replaying_at_the_limit() {
        let registry = WorkerRegistry::new();
        let prompt = "Implement worker handshake";
        let worker = ready_worker_with_prompt(&registry, "/tmp/repo-o", prompt);
        let misdelivered = "% Implement worker handshake\nzsh: command not found: Implement";

        let first = registry
            .observe(&worker.worker_id, misdelivered)
            .expect("observe should succeed");
        assert_eq!(first.status, WorkerStatus::ReadyForPrompt);

        let replay = registry
            .send_prompt(&worker.worker_id, None)
            .expect("first replay should succeed");
        assert_eq!(replay.prompt_delivery_attempts, 2);
        // The old error is still on screen; it must not count again.
        let stale = registry
            .observe(&worker.worker_id, misdelivered)
            .expect("observe should succeed");
        assert_eq!(stale.status, WorkerStatus::PromptAccepted);

        let twice = format!("{misdelivered}\n{misdelivered}");
        let second = registry
            .observe(&worker.worker_id, &twice)
            .expect("observe should succeed");
        assert_eq!(second.status, WorkerStatus::ReadyForPrompt);
        assert_eq!(second.replay_prompt.as_deref(), Some(prompt));

        registry
            .send_prompt(&worker.worker_id, None)
            .expect("second replay should succeed");
        let thrice = format!("{twice}\n{misdelivered}");
        let exhausted = registry
            .observe(&worker.worker_id, &thrice)
            .expect("observe should succeed");
        assert_eq!(exhausted.status, WorkerStatus::Failed);
        assert_eq!(exhausted.prompt_delivery_attempts, 3);
        assert!(exhausted.replay_prompt.is_none());
        let error = exhausted.last_error.expect("delivery error should exist");
        assert_eq!(error.kind, WorkerFailureKind::PromptDelivery);
        assert!(error.message.contains("replay limit"));
        assert!(registry.send_prompt(&worker.worker_id, None).is_err());
    }

    #[test]
    fn agent_tool_errors_in_the_first_burst_are_not_misdelivery() {
        let registry = WorkerRegistry::new();
        let worker = ready_worker_with_prompt(&registry, "/tmp/repo-q", "cat the config file");

        // The first poll lands after the agent already started and hit a
        // failing tool call.
        let observed = registry
            .observe(
                &worker.worker_id,
                "> cat the config file\nThinking…\nRead config.toml: No such file or directory",
            )
            .expect("observe should succeed");
        assert_eq!(observed.status, WorkerStatus::Running);
        assert!(observed.replay_prompt.is_none());
        assert!(observed.last_error.is_none());
        assert!(!observed
            .events
            .iter()
            .any(|event| event.kind == WorkerEventKind::PromptMisdelivery));

        // A running cue printed after the error rules it out as well.
        let other = ready_worker_with_prompt(&registry, "/tmp/repo-q2", "cat the config file");
        let observed = registry
            .observe(
                &other.worker_id,
                "> cat the config file\nRead config.toml: No such file or directory\nThinking…",
            )
            .expect("observe should succeed");
        assert_eq!(observed.status, WorkerStatus::Running);
        assert!(observed.replay_prompt.is_none());
    }

    #[test]
    fn the_echoed_prompt_is_not_a_running_cue() {
        let registry = WorkerRegistry::new();
        let worker =
            ready_worker_with_prompt(&registry, "/tmp/repo-r", "Keep working on the parser");

        let echoed = registry
            .observe(&worker.worker_id, "$ Keep working on the parser")
            .expect("observe should succeed");
        assert_eq!(echoed.status, WorkerStatus::PromptAccepted);

        let misdelivered = registry
            .observe(
                &worker.worker_id,
                "$ Keep working on the parser\nbash: Keep: command not found",
            )
            .expect("observe should succeed");
        assert_eq!(misdelivered.status, WorkerStatus::ReadyForPrompt);
        assert_eq!(
            misdelivered.replay_prompt.as_deref(),
            Some("Keep working on the parser")
        );
    }

    #[test]
    fn misdelivery_is_found_below_an_unrelated_shell_error() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-s", &[], false);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");
        registry
            .send_prompt(&worker.worker_id, Some("Fix the build"))
            .expect("prompt send should succeed");

        let blocked = registry
            .observe(
                &worker.worker_id,
                "bash: nvm: command not found\n$ Fix the build\nbash: Fix: command not found",
            )
            .expect("observe should succeed");
        assert_eq!(blocked.status, WorkerStatus::Blocked);
        assert_eq!(
            blocked.last_error.expect("delivery error").kind,
            WorkerFailureKind::PromptDelivery
        );
    }

    #[test]
    fn a_redrawn_prompt_line_does_not_make_old_errors_new() {
        let registry = WorkerRegistry::new();
        let prompt = "Implement worker handshake";
        let worker = ready_worker_with_prompt(&registry, "/tmp/repo-t", prompt);
        let first_screen = "% Implement worker handshake\nzsh: command not found: Implement\n%";
        let first = registry
            .observe(&worker.worker_id, first_screen)
            .expect("observe should succeed");
        assert_eq!(first.status, WorkerStatus::ReadyForPrompt);
        registry
            .send_prompt(&worker.worker_id, None)
            .expect("replay should succeed");

        // The shell redraws its last line with the replayed text; the old
        // error above it must not count as a second misdelivery.
        let redrawn = registry
            .observe(
                &worker.worker_id,
                "% Implement worker handshake\nzsh: command not found: Implement\n% Implement worker handshake",
            )
            .expect("observe should succeed");
        assert_eq!(redrawn.status, WorkerStatus::PromptAccepted);
        assert_eq!(
            redrawn
                .events
                .iter()
                .filter(|event| event.kind == WorkerEventKind::PromptMisdelivery)
                .count(),
            1
        );

        // A fresh error below the redrawn line still counts.
        let again = registry
            .observe(
                &worker.worker_id,
                "% Implement worker handshake\nzsh: command not found: Implement\n% Implement worker handshake\nzsh: command not found: Implement",
            )
            .expect("observe should succeed");
        assert_eq!(again.status, WorkerStatus::ReadyForPrompt);
        assert_eq!(again.replay_prompt.as_deref(), Some(prompt));
    }

    #[test]
    fn trust_detection_is_disarmed_once_the_worker_is_past_boot() {
        let registry = WorkerRegistry::new();
        let worker = registry.create("/tmp/repo-p", &[], true);
        registry
            .observe(&worker.worker_id, "Ready for input\n>")
            .expect("ready observe should succeed");

        let ready = registry
            .observe(&worker.worker_id, "Docs: trust this folder only if…\n>")
            .expect("observe should succeed");
        assert_eq!(ready.status, WorkerStatus::ReadyForPrompt);

        registry
            .send_prompt(&worker.worker_id, Some("Update the hooks"))
            .expect("prompt send should succeed");
        registry
            .observe(&worker.worker_id, "> Update the hooks\nThinking…")
            .expect("observe should succeed");
        let running = registry
            .observe(
                &worker.worker_id,
                "> Update the hooks\nThinking…\nAllow and continue? (y/n)",
            )
            .expect("observe should succeed");
        assert_eq!(running.status, WorkerStatus::Running);
        assert!(running.last_error.is_none());
    }
}
