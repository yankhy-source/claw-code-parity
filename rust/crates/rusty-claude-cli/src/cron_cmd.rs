//! `claw cron`: list the project's cron entries, approve them, and run the due ones.
//!
//! claw has no daemon. `claw cron run-due` is meant to be invoked periodically by the system
//! scheduler (cron, launchd, a systemd timer); each invocation runs every due, approved entry
//! once, as one non-interactive `claw -p` turn in the project directory.

use std::env;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use runtime::cron::{
    format_utc_timestamp, parse_utc_timestamp, CronApprovalStatus, CronDueOutcome, CronDueReport,
    CronEntry, CronJob, CronPermission, CronPermissionPolicy, CronRunStatus, CronStore,
    CronStoreError,
};
use runtime::{ConfigLoader, PermissionMode, UNATTENDED_ENV};
use serde_json::{json, Value};

use crate::{env_permission_mode, permission_mode_from_resolved, CliOutputFormat};

/// How long one cron turn may run before it is stopped, unless `--timeout` says otherwise.
pub(crate) const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_mins(30);
/// The longest `--timeout` accepted.
const MAX_TURN_TIMEOUT: Duration = Duration::from_hours(7 * 24);
/// How often a running turn is checked for having finished or run out of time.
const TURN_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long to keep reading a turn's output after it exited: a process it started in the
/// background may hold the pipe open.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);
/// How long a turn that ran out of time gets to cancel itself (Ctrl-C) before it is killed.
#[cfg_attr(not(unix), allow(dead_code))]
const CANCEL_GRACE: Duration = Duration::from_secs(5);

const CRON_USAGE: &str = "Usage:
  claw cron [list]
      List this project's cron entries (<repo>/.claw/crons.json) and whether they are approved
  claw cron approve <id>... | --all
      Approve entries to run on this machine; any later change to an entry's schedule, prompt
      or permission mode needs a new approval
  claw cron run-due [--dry-run] [--now TIME] [--timeout DURATION]
      Run every due, approved entry once, as one non-interactive turn each.
      --dry-run           Show what would run without running or changing anything
      --now TIME          With --dry-run: evaluate at TIME (YYYY-MM-DDTHH:MM[:SS]Z or Unix seconds)
      --timeout DURATION  Stop a turn that runs longer (seconds, or with s/m/h; default 30m,
                          at most 168h)

Schedules are evaluated in UTC. Drive `claw cron run-due` from system cron, launchd or a
systemd timer (see the README); claw has no background daemon.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CronCommand {
    Help,
    List,
    Approve {
        ids: Vec<String>,
        all: bool,
    },
    RunDue {
        dry_run: bool,
        now: Option<u64>,
        timeout: Duration,
    },
}

/// The global flags a `claw cron` invocation passes on to its turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CronOptions {
    pub(crate) output_format: CliOutputFormat,
    pub(crate) model: String,
    /// Set only by an explicit `--permission-mode` / `--dangerously-skip-permissions`.
    pub(crate) permission_mode: Option<PermissionMode>,
    /// `--allowedTools`, normalized; restricts the tools of every turn.
    pub(crate) allowed_tools: Option<Vec<String>>,
}

pub(crate) fn parse_cron_args(args: &[String]) -> Result<CronCommand, String> {
    let Some((first, rest)) = args.split_first() else {
        return Ok(CronCommand::List);
    };
    match first.as_str() {
        "help" | "--help" | "-h" => Ok(CronCommand::Help),
        "list" | "ls" => match rest.first() {
            None => Ok(CronCommand::List),
            Some(extra) => Err(format!(
                "unexpected argument for `claw cron list`: {extra}\n\n{CRON_USAGE}"
            )),
        },
        "approve" => parse_approve_args(rest),
        "run-due" => parse_run_due_args(rest),
        other => Err(format!("unknown cron subcommand: {other}\n\n{CRON_USAGE}")),
    }
}

fn parse_approve_args(args: &[String]) -> Result<CronCommand, String> {
    let mut ids = Vec::new();
    let mut all = false;
    for arg in args {
        match arg.as_str() {
            "--all" => all = true,
            "--help" | "-h" => return Ok(CronCommand::Help),
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown option for `claw cron approve`: {other}\n\n{CRON_USAGE}"
                ))
            }
            id => ids.push(id.to_string()),
        }
    }
    match (all, ids.is_empty()) {
        (false, true) => Err(format!(
            "`claw cron approve` needs the ids of the entries to approve, or --all\n\n{CRON_USAGE}"
        )),
        (true, false) => Err("`claw cron approve --all` takes no ids".to_string()),
        _ => Ok(CronCommand::Approve { ids, all }),
    }
}

fn parse_run_due_args(args: &[String]) -> Result<CronCommand, String> {
    let mut dry_run = false;
    let mut now = None;
    let mut timeout = DEFAULT_TURN_TIMEOUT;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--dry-run" | "-n" => dry_run = true,
            "--now" | "--timeout" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| format!("missing value for {arg}"))?;
                if arg == "--now" {
                    now = Some(parse_utc_timestamp(value)?);
                } else {
                    timeout = parse_timeout(value)?;
                }
                index += 1;
            }
            "--help" | "-h" => return Ok(CronCommand::Help),
            _ if arg.starts_with("--now=") => now = Some(parse_utc_timestamp(&arg[6..])?),
            _ if arg.starts_with("--timeout=") => timeout = parse_timeout(&arg[10..])?,
            other => {
                return Err(format!(
                    "unknown option for `claw cron run-due`: {other}\n\n{CRON_USAGE}"
                ))
            }
        }
        index += 1;
    }
    if now.is_some() && !dry_run {
        return Err(
            "--now is only accepted with --dry-run: real runs always use the current time"
                .to_string(),
        );
    }
    Ok(CronCommand::RunDue {
        dry_run,
        now,
        timeout,
    })
}

/// Seconds, or a number with an `s`, `m` or `h` suffix; must be positive and at most
/// [`MAX_TURN_TIMEOUT`].
fn parse_timeout(value: &str) -> Result<Duration, String> {
    let invalid = || {
        format!("invalid --timeout {value:?}: expected a positive number of seconds up to 7 days, or e.g. 90s, 30m, 2h")
    };
    let value = value.trim();
    let (digits, unit) = match value.char_indices().last() {
        Some((index, 's')) => (&value[..index], 1),
        Some((index, 'm')) => (&value[..index], 60),
        Some((index, 'h')) => (&value[..index], 3_600),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let seconds = digits
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(unit))
        .filter(|seconds| (1..=MAX_TURN_TIMEOUT.as_secs()).contains(seconds))
        .ok_or_else(invalid)?;
    Ok(Duration::from_secs(seconds))
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds.is_multiple_of(3_600) {
        format!("{}h", seconds / 3_600)
    } else if seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

pub(crate) fn run_cron_command(
    command: CronCommand,
    options: &CronOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    if command == CronCommand::Help {
        println!("{CRON_USAGE}");
        return Ok(());
    }
    let store = CronStore::discover(&env::current_dir()?)?;
    match command {
        CronCommand::Help => Ok(()),
        CronCommand::List => print_cron_list(&store, options.output_format),
        CronCommand::Approve { ids, all } => approve_entries(&store, &ids, all, options),
        CronCommand::RunDue {
            dry_run,
            now,
            timeout,
        } => {
            let policy = cron_permission_policy(store.project_root(), options.permission_mode)?;
            let now = now.unwrap_or_else(unix_now);
            let reports = if dry_run {
                store.plan_due(now, policy)?
            } else {
                let turn = CronTurn {
                    exe: env::current_exe()?,
                    project_root: store.project_root().to_path_buf(),
                    model: options.model.clone(),
                    allowed_tools: options.allowed_tools.clone(),
                    timeout,
                };
                let mut runner = |job: &CronJob, mode: PermissionMode| turn.run(job, mode);
                store.run_due(policy, &mut runner)?
            };
            let summary = RunDueSummary::from_reports(&reports);
            match options.output_format {
                CliOutputFormat::Text => {
                    println!("{}", render_run_due_text(&store, now, dry_run, &reports));
                }
                CliOutputFormat::Json => println!(
                    "{}",
                    terminal_json(&run_due_json(&store, now, dry_run, &reports, &summary))?
                ),
            }
            let failures = summary.failed + summary.invalid;
            if failures > 0 {
                return Err(format!(
                    "{failures} cron entr{} failed or could not be evaluated; see `claw cron list`",
                    if failures == 1 { "y" } else { "ies" }
                )
                .into());
            }
            Ok(())
        }
    }
}

/// The mode an interactive `claw` would start with in the project (an explicit
/// `--permission-mode`, `RUSTY_CLAUDE_PERMISSION_MODE`, the settings, or the full-access
/// fallback) caps every cron run; see [`CronPermissionPolicy`].
fn cron_permission_policy(
    project_root: &Path,
    explicit: Option<PermissionMode>,
) -> Result<CronPermissionPolicy, Box<dyn std::error::Error>> {
    let config = ConfigLoader::default_for(project_root).load()?;
    let default_mode = explicit
        .or_else(env_permission_mode)
        .or_else(|| config.permission_mode().map(permission_mode_from_resolved))
        .unwrap_or(PermissionMode::DangerFullAccess);
    Ok(CronPermissionPolicy {
        default_mode,
        allow_danger_full_access: config.cron_allows_danger_full_access(),
    })
}

fn approve_entries(
    store: &CronStore,
    ids: &[String],
    all: bool,
    options: &CronOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    let policy = cron_permission_policy(store.project_root(), options.permission_mode)?;
    let ids = if all {
        store
            .list()?
            .into_iter()
            .filter(|entry| entry.approval_status() != CronApprovalStatus::Approved)
            .map(|entry| entry.job.cron_id)
            .collect()
    } else {
        ids.to_vec()
    };
    let mut approved = Vec::new();
    let mut errors = Vec::new();
    for id in &ids {
        match store.approve(id) {
            Ok(entry) => approved.push(entry),
            // A store that does not load fails the whole command; other errors are per entry.
            Err(
                error @ (CronStoreError::Corrupt { .. }
                | CronStoreError::UnsupportedVersion { .. }
                | CronStoreError::Io { .. }),
            ) => return Err(error.into()),
            Err(error) => errors.push((id.clone(), error.to_string())),
        }
    }
    match options.output_format {
        CliOutputFormat::Text => {
            let mut lines = vec![format!("Cron approve     {}", store.path().display())];
            if approved.is_empty() && errors.is_empty() {
                lines.push("  Every entry is already approved.".to_string());
            }
            for entry in &approved {
                lines.push(format!(
                    "  {}  approved: {}  runs as {}",
                    entry.job.cron_id,
                    single_line(&entry.job.schedule),
                    policy.effective_mode(entry.job.permission_mode).as_str()
                ));
                lines.push(format!(
                    "    Prompt         {}",
                    single_line(&entry.job.prompt)
                ));
            }
            for (id, error) in &errors {
                lines.push(format!(
                    "  {}  not approved: {}",
                    single_line(id),
                    single_line(error)
                ));
            }
            lines.push(format!(
                "Approvals are kept in {}, for this checkout on this machine only.",
                store.state_path().display()
            ));
            println!("{}", lines.join("\n"));
        }
        CliOutputFormat::Json => println!(
            "{}",
            terminal_json(&json!({
                "kind": "cron_approve",
                "store": store.path().display().to_string(),
                "state": store.state_path().display().to_string(),
                "approved": approved.iter().map(|entry| json!({
                    "cron_id": entry.job.cron_id,
                    "schedule": entry.job.schedule,
                    "prompt": entry.job.prompt,
                    "permission_mode": permission_label(&entry.job),
                    "runs_as": policy.effective_mode(entry.job.permission_mode).as_str(),
                })).collect::<Vec<_>>(),
                "errors": errors.iter().map(|(id, error)| json!({
                    "cron_id": id,
                    "error": error,
                })).collect::<Vec<_>>(),
            }))?
        ),
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} cron entr{} could not be approved",
            errors.len(),
            if errors.len() == 1 { "y" } else { "ies" }
        )
        .into())
    }
}

/// How each due entry runs: through the same code path as `claw -p`, as a child `claw`
/// process in the project directory with stdin closed (so any permission prompt is denied)
/// and `CLAW_UNATTENDED` set (so what the workspace's own settings files grant is ignored
/// unless the user trusts the workspace), stopped once it runs longer than `timeout`.
struct CronTurn {
    exe: std::path::PathBuf,
    project_root: std::path::PathBuf,
    model: String,
    allowed_tools: Option<Vec<String>>,
    timeout: Duration,
}

impl CronTurn {
    /// The arguments of the child `claw`.
    fn args(&self, job: &CronJob, mode: PermissionMode) -> Vec<String> {
        let mut args = vec![
            "--model".to_string(),
            self.model.clone(),
            "--permission-mode".to_string(),
            mode.as_str().to_string(),
            "--output-format".to_string(),
            "json".to_string(),
        ];
        if let Some(tools) = &self.allowed_tools {
            args.push("--allowedTools".to_string());
            args.push(tools.join(","));
        }
        // Everything after `-p` is the prompt, so a prompt that looks like a flag stays a
        // prompt.
        args.push("-p".to_string());
        args.push(job.prompt.clone());
        args
    }

    fn run(&self, job: &CronJob, mode: PermissionMode) -> Result<String, String> {
        let mut child = Command::new(&self.exe)
            .current_dir(&self.project_root)
            .env(UNATTENDED_ENV, "1")
            .args(self.args(job, mode))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("could not start {}: {error}", self.exe.display()))?;
        let stdout = CapturedOutput::start(child.stdout.take());
        let stderr = CapturedOutput::start(child.stderr.take());
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .unwrap_or_else(|| Instant::now() + MAX_TURN_TIMEOUT);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() >= deadline => {
                    stop_turn(&mut child);
                    break None;
                }
                Ok(None) => thread::sleep(TURN_POLL_INTERVAL),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("could not wait for the turn: {error}"));
                }
            }
        };
        let (stdout, stderr) = (stdout.finish(), stderr.finish());
        let Some(status) = status else {
            return Err(format!(
                "timeout: the turn was stopped after {} (`claw cron run-due --timeout` sets the limit)",
                format_duration(self.timeout)
            ));
        };
        if status.success() {
            return Ok(turn_message(&stdout));
        }
        let reason = stderr
            .trim()
            .trim_end_matches("Run `claw --help` for usage.")
            .trim()
            .trim_start_matches("error:")
            .trim();
        Err(if reason.is_empty() {
            format!("the turn failed ({status})")
        } else {
            reason.to_string()
        })
    }
}

/// Stops a turn that ran out of time. Killing the child `claw` alone would leave the commands of
/// its running tools behind: every `bash`, `REPL` and `PowerShell` command leads a process group
/// of its own and would keep running, unsupervised. So on Unix the turn is first cancelled the
/// way Ctrl-C cancels it (SIGINT), which kills those process groups, and only killed if it has
/// not ended [`CANCEL_GRACE`] later.
fn stop_turn(child: &mut Child) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let interrupted = i32::try_from(child.id())
            .is_ok_and(|pid| kill(Pid::from_raw(pid), Signal::SIGINT).is_ok());
        if interrupted {
            let deadline = Instant::now() + CANCEL_GRACE;
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => thread::sleep(TURN_POLL_INTERVAL),
                    Err(_) => break,
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The final assistant message from the output of `claw --output-format json -p`. A denied
/// permission prompt prints its text first, and its `[y/N]: ` question has no line break, so
/// the JSON result can start in the middle of the last line.
fn turn_message(stdout: &str) -> String {
    stdout
        .lines()
        .rev()
        .find_map(|line| {
            line.match_indices('{')
                .find_map(|(start, _)| serde_json::from_str::<Value>(&line[start..]).ok())
        })
        .and_then(|value| value.get("message")?.as_str().map(str::to_string))
        .unwrap_or_else(|| stdout.trim().to_string())
}

/// Collects one pipe of a child process on a thread of its own, so that neither pipe can
/// fill up and block the child while the other is read.
struct CapturedOutput {
    buffer: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl CapturedOutput {
    fn start(pipe: Option<impl Read + Send + 'static>) -> Self {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done) = mpsc::channel();
        match pipe {
            Some(mut pipe) => {
                let buffer = Arc::clone(&buffer);
                thread::spawn(move || {
                    let mut chunk = [0_u8; 8_192];
                    while let Ok(read @ 1..) = pipe.read(&mut chunk) {
                        buffer
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .extend_from_slice(&chunk[..read]);
                    }
                    let _ = done_tx.send(());
                });
            }
            None => {
                let _ = done_tx.send(());
            }
        }
        Self { buffer, done }
    }

    /// What was read, once the pipe closed or [`OUTPUT_GRACE`] passed.
    fn finish(self) -> String {
        let _ = self.done.recv_timeout(OUTPUT_GRACE);
        let buffer = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&buffer).into_owned()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RunDueSummary {
    ran: usize,
    failed: usize,
    would_run: usize,
    not_due: usize,
    skipped: usize,
    unapproved: usize,
    disabled: usize,
    invalid: usize,
}

impl RunDueSummary {
    fn from_reports(reports: &[CronDueReport]) -> Self {
        let mut summary = Self::default();
        for report in reports {
            match &report.outcome {
                CronDueOutcome::Ran {
                    status: CronRunStatus::Ok,
                    ..
                } => summary.ran += 1,
                CronDueOutcome::Ran { .. } | CronDueOutcome::StoreError(_) => summary.failed += 1,
                CronDueOutcome::WouldRun { .. } => summary.would_run += 1,
                CronDueOutcome::NotDue { .. } => summary.not_due += 1,
                CronDueOutcome::Busy | CronDueOutcome::AlreadyHandled => summary.skipped += 1,
                CronDueOutcome::Unapproved { .. } => summary.unapproved += 1,
                CronDueOutcome::Disabled => summary.disabled += 1,
                CronDueOutcome::InvalidSchedule(_) => summary.invalid += 1,
            }
        }
        summary
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn permission_label(job: &CronJob) -> &'static str {
    job.permission_mode
        .map_or("default", CronPermission::as_str)
}

fn status_label(store: &CronStore, entry: &CronEntry) -> Option<&'static str> {
    entry.state.last_status.map(|status| {
        if status == CronRunStatus::Running && !store.is_running(&entry.job.cron_id) {
            "interrupted"
        } else {
            status.as_str()
        }
    })
}

fn approval_hint(entry: &CronEntry) -> String {
    let id = &entry.job.cron_id;
    match entry.approval_status() {
        CronApprovalStatus::Approved => entry
            .state
            .approval
            .as_ref()
            .map_or_else(String::new, |approval| {
                format!("approved {}", format_utc_timestamp(approval.approved_at))
            }),
        CronApprovalStatus::Unapproved => {
            format!("not approved on this machine: review it, then `claw cron approve {id}`")
        }
        CronApprovalStatus::Changed => {
            format!("changed since it was approved: review it, then `claw cron approve {id}`")
        }
    }
}

fn print_cron_list(
    store: &CronStore,
    output_format: CliOutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let entries = store.list()?;
    let now = unix_now();
    match output_format {
        CliOutputFormat::Json => {
            let rendered = entries
                .iter()
                .map(|entry| {
                    let (job, state) = (&entry.job, &entry.state);
                    json!({
                        "cron_id": job.cron_id,
                        "schedule": job.schedule,
                        "prompt": job.prompt,
                        "description": job.description,
                        "enabled": job.enabled,
                        "permission_mode": permission_label(job),
                        "created_at": job.created_at,
                        "approval": entry.approval_status().as_str(),
                        "approved_at": state.approval.as_ref().map(|approval| approval.approved_at),
                        "last_run": state.last_run,
                        "last_run_utc": state.last_run.map(format_utc_timestamp),
                        "last_status": status_label(store, entry),
                        "last_error": state.last_error,
                        "last_duration_ms": state.last_duration_ms,
                        "run_count": state.run_count,
                        "next_run_utc": entry.next_run_after(now).map(format_utc_timestamp),
                    })
                })
                .collect::<Vec<_>>();
            println!(
                "{}",
                terminal_json(&json!({
                    "kind": "cron_list",
                    "project": store.project_root().display().to_string(),
                    "store": store.path().display().to_string(),
                    "state": store.state_path().display().to_string(),
                    "count": rendered.len(),
                    "entries": rendered,
                }))?
            );
        }
        CliOutputFormat::Text => println!("{}", render_cron_list_text(store, &entries, now)),
    }
    Ok(())
}

fn render_cron_list_text(store: &CronStore, entries: &[CronEntry], now: u64) -> String {
    if entries.is_empty() {
        return format!(
            "No cron entries in {}.\nThe CronCreate tool adds them; `claw cron run-due` runs the due ones.",
            store.path().display()
        );
    }
    let mut lines = vec![format!("Cron entries     {}", store.path().display())];
    for entry in entries {
        let (job, state) = (&entry.job, &entry.state);
        lines.push(format!(
            "  {}  {}  {}  mode {}",
            job.cron_id,
            single_line(&job.schedule),
            if job.enabled { "enabled" } else { "disabled" },
            permission_label(job)
        ));
        lines.push(format!("    Prompt         {}", single_line(&job.prompt)));
        if let Some(description) = &job.description {
            lines.push(format!("    Description    {}", single_line(description)));
        }
        lines.push(format!("    Approval       {}", approval_hint(entry)));
        let last = match (state.last_run, status_label(store, entry)) {
            (Some(last_run), Some(status)) => format!(
                "{} {status} ({} run{})",
                format_utc_timestamp(last_run),
                state.run_count,
                if state.run_count == 1 { "" } else { "s" }
            ),
            (Some(last_run), None) => format_utc_timestamp(last_run),
            (None, _) => "never".to_string(),
        };
        lines.push(format!("    Last run       {last}"));
        if let Some(error) = &state.last_error {
            lines.push(format!("    Last error     {}", single_line(error)));
        }
        lines.push(format!(
            "    Next run       {}",
            entry
                .next_run_after(now)
                .map_or_else(|| "none".to_string(), format_utc_timestamp)
        ));
    }
    lines.push(
        "Schedules are evaluated in UTC; due, approved entries run when `claw cron run-due` is invoked."
            .to_string(),
    );
    lines.join("\n")
}

fn render_run_due_text(
    store: &CronStore,
    now: u64,
    dry_run: bool,
    reports: &[CronDueReport],
) -> String {
    let mut lines = vec![format!(
        "Cron run-due{}   {}   {}",
        if dry_run { " (dry run)" } else { "" },
        format_utc_timestamp(now),
        store.path().display()
    )];
    if reports.is_empty() {
        lines.push("  No cron entries.".to_string());
        return lines.join("\n");
    }
    for report in reports {
        let id = &report.entry.job.cron_id;
        let line = match &report.outcome {
            CronDueOutcome::Disabled => format!("  {id}  disabled"),
            CronDueOutcome::Unapproved { changed } => format!(
                "  {id}  skipped: {} (review it, then `claw cron approve {id}`)",
                if *changed {
                    "changed since it was approved"
                } else {
                    "not approved on this machine"
                }
            ),
            CronDueOutcome::InvalidSchedule(error) => {
                format!("  {id}  invalid: {}", single_line(error))
            }
            CronDueOutcome::NotDue { next, clock_skew } => format!(
                "  {id}  not due (next {}){}",
                next.map_or_else(|| "never".to_string(), format_utc_timestamp),
                if *clock_skew {
                    "; its last run or approval lies in the future, so it resumes from now"
                } else {
                    ""
                }
            ),
            CronDueOutcome::WouldRun {
                since,
                permission_mode,
            } => format!(
                "  {id}  would run as {} (due since {})",
                permission_mode.as_str(),
                format_utc_timestamp(*since)
            ),
            CronDueOutcome::Busy => {
                format!("  {id}  skipped: another `claw cron run-due` is running it")
            }
            CronDueOutcome::AlreadyHandled => {
                format!("  {id}  skipped: already handled by another `claw cron run-due`")
            }
            CronDueOutcome::StoreError(error) => {
                format!("  {id}  not run: {}", single_line(error))
            }
            CronDueOutcome::Ran {
                permission_mode,
                duration_ms,
                status,
                error,
                message,
                ..
            } => {
                let mut line = format!(
                    "  {id}  ran as {} in {:.1}s: {}",
                    permission_mode.as_str(),
                    Duration::from_millis(*duration_ms).as_secs_f64(),
                    status.as_str()
                );
                if let Some(error) = error {
                    line.push_str(" (");
                    line.push_str(&single_line(error));
                    line.push(')');
                }
                if let Some(message) = message.as_deref().filter(|text| !text.trim().is_empty()) {
                    for text in message.trim().lines() {
                        line.push_str("\n      ");
                        line.push_str(&escape_controls(text));
                    }
                }
                line
            }
        };
        lines.push(line);
    }
    let summary = RunDueSummary::from_reports(reports);
    lines.push(format!(
        "{} ran, {} failed, {} would run, {} not due, {} skipped, {} unapproved, {} disabled, {} invalid",
        summary.ran,
        summary.failed,
        summary.would_run,
        summary.not_due,
        summary.skipped,
        summary.unapproved,
        summary.disabled,
        summary.invalid
    ));
    lines.join("\n")
}

fn run_due_json(
    store: &CronStore,
    now: u64,
    dry_run: bool,
    reports: &[CronDueReport],
    summary: &RunDueSummary,
) -> Value {
    let entries = reports
        .iter()
        .map(|report| {
            let job = &report.entry.job;
            let mut entry = json!({
                "cron_id": job.cron_id,
                "schedule": job.schedule,
                "prompt": job.prompt,
            });
            let details = match &report.outcome {
                CronDueOutcome::Disabled => json!({ "action": "disabled" }),
                CronDueOutcome::Unapproved { changed } => {
                    json!({ "action": "unapproved", "changed": changed })
                }
                CronDueOutcome::InvalidSchedule(error) => {
                    json!({ "action": "invalid", "error": error })
                }
                CronDueOutcome::NotDue { next, clock_skew } => json!({
                    "action": "not_due",
                    "next_run_utc": next.map(format_utc_timestamp),
                    "clock_skew": clock_skew,
                }),
                CronDueOutcome::WouldRun {
                    since,
                    permission_mode,
                } => json!({
                    "action": "would_run",
                    "due_since_utc": format_utc_timestamp(*since),
                    "permission_mode": permission_mode.as_str(),
                }),
                CronDueOutcome::Busy => {
                    json!({ "action": "skipped", "reason": "running elsewhere" })
                }
                CronDueOutcome::AlreadyHandled => {
                    json!({ "action": "skipped", "reason": "already handled" })
                }
                CronDueOutcome::StoreError(error) => {
                    json!({ "action": "error", "error": error })
                }
                CronDueOutcome::Ran {
                    since,
                    permission_mode,
                    started_at,
                    duration_ms,
                    status,
                    error,
                    message,
                } => json!({
                    "action": "ran",
                    "due_since_utc": format_utc_timestamp(*since),
                    "permission_mode": permission_mode.as_str(),
                    "started_at_utc": format_utc_timestamp(*started_at),
                    "duration_ms": duration_ms,
                    "status": status.as_str(),
                    "error": error,
                    "message": message,
                }),
            };
            if let (Some(entry), Value::Object(details)) = (entry.as_object_mut(), details) {
                entry.extend(details);
            }
            entry
        })
        .collect::<Vec<_>>();
    json!({
        "kind": "cron_run_due",
        "dry_run": dry_run,
        "now": now,
        "now_utc": format_utc_timestamp(now),
        "project": store.project_root().display().to_string(),
        "store": store.path().display().to_string(),
        "state": store.state_path().display().to_string(),
        "entries": entries,
        "summary": {
            "ran": summary.ran,
            "failed": summary.failed,
            "would_run": summary.would_run,
            "not_due": summary.not_due,
            "skipped": summary.skipped,
            "unapproved": summary.unapproved,
            "disabled": summary.disabled,
            "invalid": summary.invalid,
        },
    })
}

/// Text from the cron files, which a repository can ship, on one line for the terminal: runs of
/// whitespace become one space and every other control or bidirectional formatting character
/// is escaped (see [`escape_controls`]).
fn single_line(text: &str) -> String {
    escape_controls(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// `text` with every control character but tab (ESC, BEL, DEL, C1 controls such as U+009B, ...)
/// and every bidirectional formatting character shown as `\u{..}`, so that no text read from
/// the cron files or a turn can move the cursor, erase or hide lines, reorder what is shown, or
/// fake the output around it (such as an entry's permission mode).
fn escape_controls(text: &str) -> String {
    use std::fmt::Write as _;
    text.chars()
        .fold(String::with_capacity(text.len()), |mut out, ch| {
            if (ch.is_control() && ch != '\t') || is_bidi_control(ch) {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(ch));
            } else {
                out.push(ch);
            }
            out
        })
}

fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Pretty JSON for the terminal: `serde_json` escapes the C0 controls in strings but writes DEL,
/// the C1 controls and the bidirectional formatting characters as they are, so those are
/// escaped too. They can only occur inside strings, where `\uXXXX` is valid JSON.
fn terminal_json(value: &Value) -> Result<String, serde_json::Error> {
    use std::fmt::Write as _;
    let rendered = serde_json::to_string_pretty(value)?;
    Ok(rendered
        .chars()
        .fold(String::with_capacity(rendered.len()), |mut out, ch| {
            if (ch.is_control() && ch != '\n') || is_bidi_control(ch) {
                let _ = write!(out, "\\u{:04x}", u32::from(ch));
            } else {
                out.push(ch);
            }
            out
        }))
}

#[cfg(test)]
mod tests {
    use super::{parse_cron_args, turn_message, CronCommand, CronTurn, DEFAULT_TURN_TIMEOUT};
    use runtime::cron::CronJob;
    use runtime::PermissionMode;
    use std::time::Duration;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn run_due(dry_run: bool, now: Option<u64>, timeout: Duration) -> CronCommand {
        CronCommand::RunDue {
            dry_run,
            now,
            timeout,
        }
    }

    #[test]
    fn parses_cron_subcommands() {
        assert_eq!(parse_cron_args(&[]), Ok(CronCommand::List));
        assert_eq!(parse_cron_args(&args(&["list"])), Ok(CronCommand::List));
        assert_eq!(parse_cron_args(&args(&["--help"])), Ok(CronCommand::Help));
        assert_eq!(
            parse_cron_args(&args(&["run-due"])),
            Ok(run_due(false, None, DEFAULT_TURN_TIMEOUT))
        );
        assert_eq!(DEFAULT_TURN_TIMEOUT.as_secs(), 1_800);
        assert_eq!(
            parse_cron_args(&args(&[
                "run-due",
                "--dry-run",
                "--now",
                "2026-03-29T10:00:00Z"
            ])),
            Ok(run_due(true, Some(1_774_778_400), DEFAULT_TURN_TIMEOUT))
        );
        assert_eq!(
            parse_cron_args(&args(&["run-due", "--now=86400", "--dry-run"])),
            Ok(run_due(true, Some(86_400), DEFAULT_TURN_TIMEOUT))
        );
        for (value, seconds) in [
            ("90", 90),
            ("90s", 90),
            ("30m", 1_800),
            ("2h", 7_200),
            ("168h", 604_800),
        ] {
            assert_eq!(
                parse_cron_args(&args(&["run-due", "--timeout", value])),
                Ok(run_due(false, None, Duration::from_secs(seconds))),
                "{value}"
            );
        }
        assert_eq!(
            parse_cron_args(&args(&["run-due", "--timeout=5"])),
            Ok(run_due(false, None, Duration::from_secs(5)))
        );
        assert_eq!(
            parse_cron_args(&args(&["approve", "cron_a", "cron_b"])),
            Ok(CronCommand::Approve {
                ids: vec!["cron_a".to_string(), "cron_b".to_string()],
                all: false
            })
        );
        assert_eq!(
            parse_cron_args(&args(&["approve", "--all"])),
            Ok(CronCommand::Approve {
                ids: Vec::new(),
                all: true
            })
        );
    }

    #[test]
    fn rejects_unknown_cron_arguments_and_injected_time_for_real_runs() {
        for (input, expected) in [
            (&["start"][..], "unknown cron subcommand: start"),
            (&["list", "extra"][..], "unexpected argument"),
            (&["run-due", "--force"][..], "unknown option"),
            (&["run-due", "--now"][..], "missing value for --now"),
            (&["run-due", "--timeout"][..], "missing value for --timeout"),
            (
                &["run-due", "--dry-run", "--now", "tomorrow"][..],
                "invalid time",
            ),
            (
                &["run-due", "--now", "2026-03-29T10:00:00Z"][..],
                "only accepted with --dry-run",
            ),
            (&["run-due", "--timeout", "0"][..], "invalid --timeout"),
            (&["run-due", "--timeout", "-5"][..], "invalid --timeout"),
            (&["run-due", "--timeout", "1d"][..], "invalid --timeout"),
            (&["run-due", "--timeout", "m"][..], "invalid --timeout"),
            (
                &["run-due", "--timeout", "9223372036854775807"][..],
                "invalid --timeout",
            ),
            (&["run-due", "--timeout", "169h"][..], "invalid --timeout"),
            (&["run-due", "--timeout", "604801"][..], "invalid --timeout"),
            (&["approve"][..], "needs the ids"),
            (&["approve", "--all", "cron_a"][..], "takes no ids"),
            (&["approve", "--force"][..], "unknown option"),
        ] {
            let error = parse_cron_args(&args(input)).expect_err(&input.join(" "));
            assert!(error.contains(expected), "{input:?}: {error}");
        }
    }

    #[test]
    fn turns_run_with_the_decided_mode_model_and_tools() {
        let turn = CronTurn {
            exe: "claw".into(),
            project_root: ".".into(),
            model: "claude-sonnet-4-6".to_string(),
            allowed_tools: None,
            timeout: DEFAULT_TURN_TIMEOUT,
        };
        let job: CronJob = serde_json::from_value(serde_json::json!({
            "cron_id": "a",
            "schedule": "@daily",
            "prompt": "--help me",
            "created_at": 0
        }))
        .expect("job");
        assert_eq!(
            turn.args(&job, PermissionMode::ReadOnly),
            args(&[
                "--model",
                "claude-sonnet-4-6",
                "--permission-mode",
                "read-only",
                "--output-format",
                "json",
                "-p",
                "--help me",
            ])
        );
        let restricted = CronTurn {
            allowed_tools: Some(vec!["glob_search".to_string(), "read_file".to_string()]),
            ..turn
        };
        let restricted_args = restricted.args(&job, PermissionMode::WorkspaceWrite);
        assert_eq!(restricted_args[3], "workspace-write");
        assert_eq!(
            restricted_args[6..8],
            args(&["--allowedTools", "glob_search,read_file"])
        );
    }

    #[test]
    fn the_turn_message_is_read_from_the_json_result_even_after_a_denied_prompt() {
        let result = r#"{"message":"bash completed: denied","iterations":2}"#;
        assert_eq!(
            turn_message(&format!("{result}\n")),
            "bash completed: denied"
        );
        assert_eq!(
            turn_message(&format!(
                "Permission approval required\n  Tool  bash\nApprove this tool call? [y/N]: {result}\n"
            )),
            "bash completed: denied"
        );
        assert_eq!(turn_message("plain text\n"), "plain text");
    }
}
