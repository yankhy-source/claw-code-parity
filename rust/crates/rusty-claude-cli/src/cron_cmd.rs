//! `claw cron`: list the project's cron entries and run the due ones.
//!
//! claw has no daemon. `claw cron run-due` is meant to be invoked periodically by the system
//! scheduler (cron, launchd, a systemd timer); each invocation runs every due entry once, as one
//! non-interactive `claw -p` turn in the project directory.

use std::env;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use runtime::cron::{
    format_utc_timestamp, parse_utc_timestamp, CronDueOutcome, CronDueReport, CronJob,
    CronPermission, CronPermissionPolicy, CronRunStatus, CronStore,
};
use runtime::{ConfigLoader, PermissionMode};
use serde_json::{json, Value};

use crate::{env_permission_mode, permission_mode_from_resolved, CliOutputFormat};

const CRON_USAGE: &str = "Usage:
  claw cron [list]
      List this project's cron entries (<repo>/.claw/crons.json)
  claw cron run-due [--dry-run] [--now TIME]
      Run every due entry once, as one non-interactive turn each.
      --dry-run   Show what would run without running or changing anything
      --now TIME  With --dry-run: evaluate at TIME (YYYY-MM-DDTHH:MM[:SS]Z or Unix seconds)

Schedules are evaluated in UTC. Drive `claw cron run-due` from system cron, launchd or a
systemd timer (see the README); claw has no background daemon.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CronCommand {
    Help,
    List,
    RunDue { dry_run: bool, now: Option<u64> },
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
        "run-due" => parse_run_due_args(rest),
        other => Err(format!("unknown cron subcommand: {other}\n\n{CRON_USAGE}")),
    }
}

fn parse_run_due_args(args: &[String]) -> Result<CronCommand, String> {
    let mut dry_run = false;
    let mut now = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--dry-run" | "-n" => dry_run = true,
            "--now" => {
                let value = args
                    .get(index + 1)
                    .ok_or_else(|| "missing value for --now".to_string())?;
                now = Some(parse_utc_timestamp(value)?);
                index += 1;
            }
            "--help" | "-h" => return Ok(CronCommand::Help),
            _ if arg.starts_with("--now=") => now = Some(parse_utc_timestamp(&arg[6..])?),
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
    Ok(CronCommand::RunDue { dry_run, now })
}

pub(crate) fn run_cron_command(
    command: CronCommand,
    output_format: CliOutputFormat,
    model: &str,
    explicit_permission_mode: Option<PermissionMode>,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = CronStore::discover(&env::current_dir()?);
    match command {
        CronCommand::Help => {
            println!("{CRON_USAGE}");
            Ok(())
        }
        CronCommand::List => print_cron_list(&store, output_format),
        CronCommand::RunDue { dry_run, now } => {
            let policy = cron_permission_policy(store.project_root(), explicit_permission_mode)?;
            let now = now.unwrap_or_else(unix_now);
            let reports = if dry_run {
                store.plan_due(now, policy)?
            } else {
                let exe = env::current_exe()?;
                let project_root = store.project_root().to_path_buf();
                let mut runner = |job: &CronJob, mode: PermissionMode| {
                    run_cron_turn(&exe, &project_root, model, job, mode)
                };
                store.run_due(policy, &mut runner)?
            };
            let summary = RunDueSummary::from_reports(&reports);
            match output_format {
                CliOutputFormat::Text => {
                    println!("{}", render_run_due_text(&store, now, dry_run, &reports));
                }
                CliOutputFormat::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&run_due_json(
                        &store, now, dry_run, &reports, &summary
                    ))?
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

/// Runs one entry through the same code path as `claw -p`: a child `claw` process in the
/// project directory, with stdin closed so that any permission prompt is denied.
fn run_cron_turn(
    exe: &Path,
    project_root: &Path,
    model: &str,
    job: &CronJob,
    mode: PermissionMode,
) -> Result<String, String> {
    let output = Command::new(exe)
        .current_dir(project_root)
        .args([
            "--model",
            model,
            "--permission-mode",
            mode.as_str(),
            "--output-format",
            "json",
            // Everything after `-p` is the prompt, so a prompt that looks like a flag stays a
            // prompt.
            "-p",
            &job.prompt,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not start {}: {error}", exe.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        // A denied permission prompt prints its text before the JSON result line.
        let message = stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<Value>(line).ok())
            .and_then(|value| value.get("message")?.as_str().map(str::to_string))
            .unwrap_or_else(|| stdout.trim().to_string());
        return Ok(message);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = stderr
        .trim()
        .trim_end_matches("Run `claw --help` for usage.")
        .trim()
        .trim_start_matches("error:")
        .trim();
    Err(if reason.is_empty() {
        format!("the turn failed ({})", output.status)
    } else {
        reason.to_string()
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RunDueSummary {
    ran: usize,
    failed: usize,
    would_run: usize,
    not_due: usize,
    skipped: usize,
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
                CronDueOutcome::Ran { .. } => summary.failed += 1,
                CronDueOutcome::WouldRun { .. } => summary.would_run += 1,
                CronDueOutcome::NotDue { .. } => summary.not_due += 1,
                CronDueOutcome::Busy | CronDueOutcome::AlreadyHandled => summary.skipped += 1,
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

fn permission_label(entry: &CronJob) -> &'static str {
    entry
        .permission_mode
        .map_or("default", CronPermission::as_str)
}

fn status_label(store: &CronStore, entry: &CronJob) -> Option<&'static str> {
    entry.last_status.map(|status| {
        if status == CronRunStatus::Running && !store.is_running(&entry.cron_id) {
            "interrupted"
        } else {
            status.as_str()
        }
    })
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
                    json!({
                        "cron_id": entry.cron_id,
                        "schedule": entry.schedule,
                        "prompt": entry.prompt,
                        "description": entry.description,
                        "enabled": entry.enabled,
                        "permission_mode": permission_label(entry),
                        "created_at": entry.created_at,
                        "last_run": entry.last_run,
                        "last_run_utc": entry.last_run.map(format_utc_timestamp),
                        "last_status": status_label(store, entry),
                        "last_error": entry.last_error,
                        "last_duration_ms": entry.last_duration_ms,
                        "run_count": entry.run_count,
                        "next_run_utc": entry.next_run_after(now).map(format_utc_timestamp),
                    })
                })
                .collect::<Vec<_>>();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "kind": "cron_list",
                    "project": store.project_root().display().to_string(),
                    "store": store.path().display().to_string(),
                    "count": rendered.len(),
                    "entries": rendered,
                }))?
            );
        }
        CliOutputFormat::Text => println!("{}", render_cron_list_text(store, &entries, now)),
    }
    Ok(())
}

fn render_cron_list_text(store: &CronStore, entries: &[CronJob], now: u64) -> String {
    if entries.is_empty() {
        return format!(
            "No cron entries in {}.\nThe CronCreate tool adds them; `claw cron run-due` runs the due ones.",
            store.path().display()
        );
    }
    let mut lines = vec![format!("Cron entries     {}", store.path().display())];
    for entry in entries {
        lines.push(format!(
            "  {}  {}  {}  mode {}",
            entry.cron_id,
            entry.schedule,
            if entry.enabled { "enabled" } else { "disabled" },
            permission_label(entry)
        ));
        lines.push(format!("    Prompt         {}", single_line(&entry.prompt)));
        if let Some(description) = &entry.description {
            lines.push(format!("    Description    {}", single_line(description)));
        }
        let last = match (entry.last_run, status_label(store, entry)) {
            (Some(last_run), Some(status)) => format!(
                "{} {status} ({} run{})",
                format_utc_timestamp(last_run),
                entry.run_count,
                if entry.run_count == 1 { "" } else { "s" }
            ),
            (Some(last_run), None) => format_utc_timestamp(last_run),
            (None, _) => "never".to_string(),
        };
        lines.push(format!("    Last run       {last}"));
        if let Some(error) = &entry.last_error {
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
        "Schedules are evaluated in UTC; due entries run when `claw cron run-due` is invoked."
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
        let id = &report.job.cron_id;
        let line = match &report.outcome {
            CronDueOutcome::Disabled => format!("  {id}  disabled"),
            CronDueOutcome::InvalidSchedule(error) => format!("  {id}  invalid: {error}"),
            CronDueOutcome::NotDue { next, clock_skew } => format!(
                "  {id}  not due (next {}){}",
                next.map_or_else(|| "never".to_string(), format_utc_timestamp),
                if *clock_skew {
                    "; its last run lies in the future, so it resumes from now"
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
                        line.push_str(text);
                    }
                }
                line
            }
        };
        lines.push(line);
    }
    let summary = RunDueSummary::from_reports(reports);
    lines.push(format!(
        "{} ran, {} failed, {} would run, {} not due, {} skipped, {} disabled, {} invalid",
        summary.ran,
        summary.failed,
        summary.would_run,
        summary.not_due,
        summary.skipped,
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
            let job = &report.job;
            let mut entry = json!({
                "cron_id": job.cron_id,
                "schedule": job.schedule,
                "prompt": job.prompt,
            });
            let details = match &report.outcome {
                CronDueOutcome::Disabled => json!({ "action": "disabled" }),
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
        "entries": entries,
        "summary": {
            "ran": summary.ran,
            "failed": summary.failed,
            "would_run": summary.would_run,
            "not_due": summary.not_due,
            "skipped": summary.skipped,
            "disabled": summary.disabled,
            "invalid": summary.invalid,
        },
    })
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::{parse_cron_args, CronCommand};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn parses_cron_subcommands() {
        assert_eq!(parse_cron_args(&[]), Ok(CronCommand::List));
        assert_eq!(parse_cron_args(&args(&["list"])), Ok(CronCommand::List));
        assert_eq!(parse_cron_args(&args(&["--help"])), Ok(CronCommand::Help));
        assert_eq!(
            parse_cron_args(&args(&["run-due"])),
            Ok(CronCommand::RunDue {
                dry_run: false,
                now: None
            })
        );
        assert_eq!(
            parse_cron_args(&args(&[
                "run-due",
                "--dry-run",
                "--now",
                "2026-03-29T10:00:00Z"
            ])),
            Ok(CronCommand::RunDue {
                dry_run: true,
                now: Some(1_774_778_400)
            })
        );
        assert_eq!(
            parse_cron_args(&args(&["run-due", "--now=86400", "--dry-run"])),
            Ok(CronCommand::RunDue {
                dry_run: true,
                now: Some(86_400)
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
            (
                &["run-due", "--dry-run", "--now", "tomorrow"][..],
                "invalid time",
            ),
            (
                &["run-due", "--now", "2026-03-29T10:00:00Z"][..],
                "only accepted with --dry-run",
            ),
        ] {
            let error = parse_cron_args(&args(input)).expect_err(&input.join(" "));
            assert!(error.contains(expected), "{input:?}: {error}");
        }
    }
}
