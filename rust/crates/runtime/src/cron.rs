//! Persistent, per-project cron entries and the scheduling behind `claw cron run-due`.
//!
//! What runs is defined in `<project root>/.claw/crons.json` (git worktrees share their main
//! checkout's file, as they share project memory), so a team can share its entries through
//! git. What this machine did with them lives under the user's config home, in
//! `<config home>/cron/<project key>/state.json`: which entries the user approved here, and
//! when each one last ran and how it went. A repository can therefore ship entries but never
//! approve them: `run-due` only runs an entry that the user approved on this machine (with
//! `claw cron approve`, or by creating it with `CronCreate`), and only while its id, schedule,
//! prompt and permission mode are still the approved ones.
//!
//! claw runs no daemon: an external scheduler (system cron, launchd, a systemd timer) invokes
//! `claw cron run-due` periodically, and every approved entry whose schedule fired since its
//! last run and since its approval runs once, however many slots were missed in between.
//!
//! Schedules are five-field cron expressions (`minute hour day-of-month month day-of-week`) or
//! one of the `@` macros, evaluated in UTC so that daylight-saving changes never skip or repeat
//! a run. As in Vixie cron, when both day fields are restricted a day matches if *either* field
//! matches; when one of them starts with `*` both must match.
//!
//! The lock files sit next to the state, never inside the project: `store.lock` serialises
//! every read-modify-write of `crons.json` and `state.json`, and `runs/<id>.lock` is held for
//! the whole run of one entry, so two `run-due` invocations never run the same entry at the
//! same time. Both are advisory OS file locks that are released when the holding process
//! exits, even on a crash.

use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{config_home_problem, default_config_home};
use crate::memory::project_root;
use crate::oauth::write_private_file_atomically;
use crate::permissions::PermissionMode;

/// Schema version written to (and required from) `crons.json` and `state.json`.
pub const CRON_SCHEMA_VERSION: u64 = 1;
/// File name of the definitions inside the project's `.claw` directory.
pub const CRON_STORE_FILE: &str = "crons.json";
/// Directory under the config home that holds every project's machine-local cron state.
pub const CRON_STATE_DIR: &str = "cron";
const CRON_STATE_FILE: &str = "state.json";
const CRON_STORE_LOCK: &str = "store.lock";
const CRON_RUN_LOCK_DIR: &str = "runs";
const MAX_RECORDED_ERROR_CHARS: usize = 2_000;
/// How far ahead [`CronSchedule::next_after`] searches before deciding that a schedule never
/// fires. Twelve years covers `0 0 29 2 *` across the non-leap year 2100.
const SEARCH_HORIZON_YEARS: i64 = 12;

// ── Schedules ───────────────────────────────────────────────────────────────

struct FieldSpec {
    name: &'static str,
    min: u32,
    max: u32,
    names: &'static [&'static str],
    name_base: u32,
}

const MINUTE: FieldSpec = FieldSpec {
    name: "minute",
    min: 0,
    max: 59,
    names: &[],
    name_base: 0,
};
const HOUR: FieldSpec = FieldSpec {
    name: "hour",
    min: 0,
    max: 23,
    names: &[],
    name_base: 0,
};
const DAY_OF_MONTH: FieldSpec = FieldSpec {
    name: "day-of-month",
    min: 1,
    max: 31,
    names: &[],
    name_base: 0,
};
const MONTH: FieldSpec = FieldSpec {
    name: "month",
    min: 1,
    max: 12,
    names: &[
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ],
    name_base: 1,
};
const DAY_OF_WEEK: FieldSpec = FieldSpec {
    name: "day-of-week",
    min: 0,
    max: 7,
    names: &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
    name_base: 0,
};

/// A parsed cron schedule: one bit per allowed value of each field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CronSchedule {
    minutes: u64,
    hours: u64,
    days_of_month: u64,
    months: u64,
    /// Bits 0 (Sunday) to 6 (Saturday); `7` is folded into Sunday.
    days_of_week: u64,
    /// The day-of-month field starts with `*` (Vixie cron's `DOM_STAR`).
    day_of_month_star: bool,
    /// The day-of-week field starts with `*` (Vixie cron's `DOW_STAR`).
    day_of_week_star: bool,
}

impl CronSchedule {
    /// Parses five whitespace-separated fields (minute, hour, day of month, month, day of
    /// week), each a `*`, a number, a range `a-b` or a comma-separated list of those,
    /// optionally stepped with `/n` (`5/15` means `5-59/15`). Months and weekdays also accept
    /// three-letter English names, and `7` is Sunday. The macros `@yearly`, `@annually`,
    /// `@monthly`, `@weekly`, `@daily`, `@midnight` and `@hourly` are accepted too.
    pub fn parse(expression: &str) -> Result<Self, String> {
        let trimmed = expression.trim();
        let source = if trimmed.starts_with('@') {
            match trimmed.to_ascii_lowercase().as_str() {
                "@yearly" | "@annually" => "0 0 1 1 *",
                "@monthly" => "0 0 1 * *",
                "@weekly" => "0 0 * * 0",
                "@daily" | "@midnight" => "0 0 * * *",
                "@hourly" => "0 * * * *",
                _ => {
                    return Err(format!(
                        "invalid cron expression {expression:?}: unknown macro"
                    ))
                }
            }
        } else {
            trimmed
        };

        let fields = source.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 5 {
            return Err(format!(
                "invalid cron expression {expression:?}: expected 5 fields (minute hour day-of-month month day-of-week), got {}",
                fields.len()
            ));
        }
        let parse = |index: usize, spec: &FieldSpec| {
            parse_field(fields[index], spec).map_err(|reason| {
                format!(
                    "invalid cron expression {expression:?}: {} field {:?} {reason}",
                    spec.name, fields[index]
                )
            })
        };
        let minutes = parse(0, &MINUTE)?;
        let hours = parse(1, &HOUR)?;
        let days_of_month = parse(2, &DAY_OF_MONTH)?;
        let months = parse(3, &MONTH)?;
        let mut days_of_week = parse(4, &DAY_OF_WEEK)?;
        if days_of_week & (1 << 7) != 0 {
            days_of_week = (days_of_week & !(1 << 7)) | 1;
        }
        Ok(Self {
            minutes,
            hours,
            days_of_month,
            months,
            days_of_week,
            day_of_month_star: fields[2].starts_with('*'),
            day_of_week_star: fields[4].starts_with('*'),
        })
    }

    /// Whether the schedule fires at the UTC minute containing `timestamp`.
    #[must_use]
    pub fn matches(&self, timestamp: u64) -> bool {
        let days = timestamp / 86_400;
        let seconds = timestamp % 86_400;
        let (_, month, day) = civil_from_days(days);
        has_bit(self.months, u64::from(month))
            && self.day_matches(u64::from(day), (days + 4) % 7)
            && has_bit(self.hours, seconds / 3_600)
            && has_bit(self.minutes, seconds % 3_600 / 60)
    }

    /// The first time the schedule fires strictly after `after` (seconds since the Unix epoch,
    /// UTC), or `None` if it does not fire within the next twelve years (`0 0 31 2 *`).
    #[must_use]
    pub fn next_after(&self, after: u64) -> Option<u64> {
        let mut candidate = (after / 60).checked_add(1)?.checked_mul(60)?;
        let (start_year, _, _) = civil_from_days(after / 86_400);
        let last_year = start_year.saturating_add(SEARCH_HORIZON_YEARS);
        loop {
            let days = candidate / 86_400;
            let seconds = candidate % 86_400;
            let (year, month, day) = civil_from_days(days);
            if year > last_year {
                return None;
            }
            if !has_bit(self.months, u64::from(month)) {
                let (next_year, next_month) = if month == 12 {
                    (year + 1, 1)
                } else {
                    (year, month + 1)
                };
                candidate = days_from_civil(next_year, next_month, 1)?.checked_mul(86_400)?;
                continue;
            }
            if !self.day_matches(u64::from(day), (days + 4) % 7) {
                candidate = (days + 1).checked_mul(86_400)?;
                continue;
            }
            let hour = seconds / 3_600;
            if !has_bit(self.hours, hour) {
                candidate = days * 86_400 + (hour + 1) * 3_600;
                continue;
            }
            if !has_bit(self.minutes, seconds % 3_600 / 60) {
                candidate += 60;
                continue;
            }
            return Some(candidate);
        }
    }

    fn day_matches(&self, day_of_month: u64, day_of_week: u64) -> bool {
        let by_month = has_bit(self.days_of_month, day_of_month);
        let by_week = has_bit(self.days_of_week, day_of_week);
        if self.day_of_month_star || self.day_of_week_star {
            by_month && by_week
        } else {
            by_month || by_week
        }
    }
}

fn has_bit(mask: u64, bit: u64) -> bool {
    bit < 64 && mask & (1 << bit) != 0
}

/// A cron number is plain ASCII digits; `u32::from_str` alone would also take a leading `+`,
/// which cron does not.
fn parse_cron_number(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn parse_field(field: &str, spec: &FieldSpec) -> Result<u64, String> {
    let parse_value = |raw: &str| -> Result<u32, String> {
        if let Some(position) = spec
            .names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(raw))
        {
            return Ok(u32::try_from(position).unwrap_or(u32::MAX) + spec.name_base);
        }
        let value =
            parse_cron_number(raw).ok_or_else(|| format!("has an invalid value {raw:?}"))?;
        if value < spec.min || value > spec.max {
            return Err(format!("has {value} outside {}-{}", spec.min, spec.max));
        }
        Ok(value)
    };

    let mut mask = 0_u64;
    for item in field.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => (range, Some(step)),
            None => (item, None),
        };
        let step = match step {
            None => None,
            Some(raw) => match parse_cron_number(raw) {
                Some(step) if step >= 1 => Some(step),
                _ => return Err(format!("has an invalid step {raw:?}")),
            },
        };
        let (start, end) = if range == "*" {
            (spec.min, spec.max)
        } else if let Some((start, end)) = range.split_once('-') {
            let start = parse_value(start)?;
            let end = parse_value(end)?;
            if start > end {
                return Err(format!("has a reversed range {start}-{end}"));
            }
            (start, end)
        } else {
            let value = parse_value(range)?;
            // `N/S` means "from N to the end of the field, every S", as in cronie.
            (value, if step.is_some() { spec.max } else { value })
        };
        let step = step.unwrap_or(1);
        let mut value = start;
        while value <= end {
            mask |= 1 << value;
            match value.checked_add(step) {
                Some(next) => value = next,
                None => break,
            }
        }
    }
    Ok(mask)
}

// ── UTC calendar arithmetic ─────────────────────────────────────────────────

/// Days since 1970-01-01 to a proleptic Gregorian `(year, month, day)` (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: u64) -> (i64, u32, u32) {
    let shifted = i64::try_from(days).unwrap_or(i64::MAX / 2) + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// `(year, month, day)` to days since 1970-01-01, or `None` before the epoch.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<u64> {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month = i64::from(month);
    let month_from_march = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_from_march + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    u64::try_from(era * 146_097 + day_of_era - 719_468).ok()
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// Seconds since the Unix epoch as `YYYY-MM-DDTHH:MM:SSZ`.
#[must_use]
pub fn format_utc_timestamp(timestamp: u64) -> String {
    let (year, month, day) = civil_from_days(timestamp / 86_400);
    let seconds = timestamp % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3_600,
        seconds % 3_600 / 60,
        seconds % 60
    )
}

/// Parses seconds since the Unix epoch, or a UTC time `YYYY-MM-DDTHH:MM[:SS]Z` (a `+00:00`
/// offset is accepted in place of `Z`).
pub fn parse_utc_timestamp(raw: &str) -> Result<u64, String> {
    let raw = raw.trim();
    let invalid = || {
        format!("invalid time {raw:?}: expected seconds since the Unix epoch or YYYY-MM-DDTHH:MM[:SS]Z (UTC)")
    };
    if !raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return raw.parse().map_err(|_| invalid());
    }
    let body = raw
        .strip_suffix('Z')
        .or_else(|| raw.strip_suffix('z'))
        .or_else(|| raw.strip_suffix("+00:00"))
        .ok_or_else(invalid)?;
    let (date, time) = body.split_once(['T', 't', ' ']).ok_or_else(invalid)?;
    let number = |part: &str, digits: usize| -> Result<u32, String> {
        if part.len() != digits || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        part.parse().map_err(|_| invalid())
    };
    let date_parts = date.split('-').collect::<Vec<_>>();
    let time_parts = time.split(':').collect::<Vec<_>>();
    if date_parts.len() != 3 || !(2..=3).contains(&time_parts.len()) {
        return Err(invalid());
    }
    let year = i64::from(number(date_parts[0], 4)?);
    let month = number(date_parts[1], 2)?;
    let day = number(date_parts[2], 2)?;
    let hour = number(time_parts[0], 2)?;
    let minute = number(time_parts[1], 2)?;
    let second = time_parts.get(2).map_or(Ok(0), |part| number(part, 2))?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err(invalid());
    }
    let days = days_from_civil(year, month, day).ok_or_else(invalid)?;
    Ok(days * 86_400 + u64::from(hour) * 3_600 + u64::from(minute) * 60 + u64::from(second))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

// ── Entries ─────────────────────────────────────────────────────────────────

/// Permission mode an entry asks to run with. The mode it actually runs with is decided by
/// [`CronPermissionPolicy::effective_mode`] at every run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CronPermission {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl CronPermission {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "read-only" => Ok(Self::ReadOnly),
            "workspace-write" => Ok(Self::WorkspaceWrite),
            "danger-full-access" => Ok(Self::DangerFullAccess),
            other => Err(format!(
                "unsupported cron permission mode '{other}' (expected read-only, workspace-write or danger-full-access)"
            )),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.mode().as_str()
    }

    #[must_use]
    pub fn mode(self) -> PermissionMode {
        match self {
            Self::ReadOnly => PermissionMode::ReadOnly,
            Self::WorkspaceWrite => PermissionMode::WorkspaceWrite,
            Self::DangerFullAccess => PermissionMode::DangerFullAccess,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CronRunStatus {
    /// Claimed by a `run-due` that has not recorded a result yet (or died before it could).
    Running,
    Ok,
    Error,
}

impl CronRunStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }
}

const fn enabled_by_default() -> bool {
    true
}

/// One entry as defined in `crons.json`: what runs, when, and with which mode. Times are
/// seconds since the Unix epoch (UTC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJob {
    pub cron_id: String,
    pub schedule: String,
    pub prompt: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// The mode the entry asks for; `None` runs at the configured default.
    #[serde(default)]
    pub permission_mode: Option<CronPermission>,
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    /// Fields this claw does not know (a newer claw may have added them); written back as
    /// they were, so that rewriting the file never drops them.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl CronJob {
    /// Identifies what an approval covers: the id, the schedule, the prompt and the requested
    /// permission mode. Changing any of them, by hand or through `git pull`, needs a new
    /// approval before the entry runs again.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let covered = serde_json::json!([
            self.cron_id,
            self.schedule,
            self.prompt,
            self.permission_mode.map(CronPermission::as_str),
        ]);
        hex(&Sha256::digest(covered.to_string().as_bytes()))
    }
}

/// The user's approval, on this machine, of one definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronApproval {
    /// [`CronJob::fingerprint`] of the approved definition.
    pub fingerprint: String,
    pub approved_at: u64,
}

/// What this machine knows about one entry: whether the user approved it, and its runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronRunState {
    #[serde(default)]
    pub approval: Option<CronApproval>,
    /// When the last run started.
    #[serde(default)]
    pub last_run: Option<u64>,
    #[serde(default)]
    pub last_status: Option<CronRunStatus>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_duration_ms: Option<u64>,
    #[serde(default)]
    pub run_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CronApprovalStatus {
    Approved,
    /// Never approved on this machine (for example shipped by the repository).
    Unapproved,
    /// Approved once, but its id, schedule, prompt or permission mode changed since.
    Changed,
}

impl CronApprovalStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Unapproved => "unapproved",
            Self::Changed => "changed",
        }
    }
}

/// An entry's definition together with this machine's state for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronEntry {
    pub job: CronJob,
    pub state: CronRunState,
}

/// Whether an entry is due, as decided by [`CronEntry::due_at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronDue {
    Disabled,
    /// Not approved on this machine; `changed` when it was, but has been edited since.
    Unapproved {
        changed: bool,
    },
    InvalidSchedule(String),
    /// A scheduled time passed since the last run and since the approval. `since` is the
    /// first such time; any later missed times are covered by the same single run.
    Due {
        since: u64,
    },
    NotDue {
        next: Option<u64>,
        /// `last_run` or the approval time lies in the future: the clock went back or the
        /// state was edited. The entry counts as having just run, so it neither runs now nor
        /// stays blocked until the clock catches up.
        clock_skew: bool,
    },
}

impl CronEntry {
    #[must_use]
    pub fn approval_status(&self) -> CronApprovalStatus {
        match &self.state.approval {
            None => CronApprovalStatus::Unapproved,
            Some(approval) if approval.fingerprint == self.job.fingerprint() => {
                CronApprovalStatus::Approved
            }
            Some(_) => CronApprovalStatus::Changed,
        }
    }

    /// Decides whether the entry is due at `now`: due when it is enabled and approved, and its
    /// schedule fired at least once after its last run and after its approval, and at or
    /// before `now`. However many times it fired, an entry is due for a single run.
    #[must_use]
    pub fn due_at(&self, now: u64) -> CronDue {
        if !self.job.enabled {
            return CronDue::Disabled;
        }
        let approved_at = match (&self.state.approval, self.approval_status()) {
            (Some(approval), CronApprovalStatus::Approved) => approval.approved_at,
            (_, status) => {
                return CronDue::Unapproved {
                    changed: status == CronApprovalStatus::Changed,
                }
            }
        };
        let schedule = match CronSchedule::parse(&self.job.schedule) {
            Ok(schedule) => schedule,
            Err(error) => return CronDue::InvalidSchedule(error),
        };
        let anchor = self
            .state
            .last_run
            .map_or(approved_at, |last_run| last_run.max(approved_at));
        match schedule.next_after(anchor.min(now)) {
            Some(since) if since <= now => CronDue::Due { since },
            next => CronDue::NotDue {
                next,
                clock_skew: anchor > now,
            },
        }
    }

    /// The next scheduled time after `now`, for listings; `None` while the entry is disabled
    /// or not approved.
    #[must_use]
    pub fn next_run_after(&self, now: u64) -> Option<u64> {
        if !self.job.enabled || self.approval_status() != CronApprovalStatus::Approved {
            return None;
        }
        CronSchedule::parse(&self.job.schedule)
            .ok()?
            .next_after(now)
    }
}

/// What a new entry is made from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NewCronJob {
    pub schedule: String,
    pub prompt: String,
    pub description: Option<String>,
    pub permission_mode: Option<CronPermission>,
}

/// The on-disk shape of `crons.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronFile {
    pub version: u64,
    #[serde(default)]
    pub entries: Vec<CronJob>,
    /// Unknown top-level fields, written back as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for CronFile {
    fn default() -> Self {
        Self {
            version: CRON_SCHEMA_VERSION,
            entries: Vec::new(),
            extra: Map::new(),
        }
    }
}

/// The on-disk shape of `<config home>/cron/<project key>/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CronStateFile {
    version: u64,
    /// The project the state belongs to, for people looking around the config home.
    #[serde(default)]
    project: String,
    #[serde(default)]
    entries: BTreeMap<String, CronRunState>,
}

impl Default for CronStateFile {
    fn default() -> Self {
        Self {
            version: CRON_SCHEMA_VERSION,
            project: String::new(),
            entries: BTreeMap::new(),
        }
    }
}

// ── Permissions ─────────────────────────────────────────────────────────────

/// Decides the permission mode a cron turn runs with. Nobody is there to approve a prompt
/// during an unattended run, so the mode is capped at the mode an interactive `claw` would
/// start with in the project, and `danger-full-access` is only used for an entry that asks
/// for it and while the user's own settings allow it (`cron.allowDangerFullAccess`). Only
/// approved entries run at all (see [`CronEntry::due_at`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CronPermissionPolicy {
    /// The configured default mode (environment, settings, or the CLI's fallback).
    pub default_mode: PermissionMode,
    /// `cron.allowDangerFullAccess` from the user settings.
    pub allow_danger_full_access: bool,
}

impl CronPermissionPolicy {
    #[must_use]
    pub fn effective_mode(&self, requested: Option<CronPermission>) -> PermissionMode {
        let cap = capability_rank(self.default_mode);
        let wanted = requested.map_or(cap, |requested| capability_rank(requested.mode()));
        let mode = match wanted.min(cap) {
            0 => PermissionMode::ReadOnly,
            1 => PermissionMode::WorkspaceWrite,
            _ => PermissionMode::DangerFullAccess,
        };
        let danger_allowed =
            requested == Some(CronPermission::DangerFullAccess) && self.allow_danger_full_access;
        if mode == PermissionMode::DangerFullAccess && !danger_allowed {
            PermissionMode::WorkspaceWrite
        } else {
            mode
        }
    }
}

/// `Prompt` asks for every tool, which nobody can answer unattended, so it ranks as read-only;
/// `Allow` grants everything and ranks as full access.
fn capability_rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::ReadOnly | PermissionMode::Prompt => 0,
        PermissionMode::WorkspaceWrite => 1,
        PermissionMode::DangerFullAccess | PermissionMode::Allow => 2,
    }
}

// ── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum CronStoreError {
    Invalid(String),
    NotFound(String),
    Corrupt { path: PathBuf, reason: String },
    UnsupportedVersion { path: PathBuf, version: u64 },
    Io { path: PathBuf, error: io::Error },
}

impl Display for CronStoreError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::NotFound(id) => write!(f, "cron not found: {id}"),
            Self::Corrupt { path, reason } => write!(
                f,
                "cron store {} is corrupt ({reason}); fix it by hand or move it away to start over (claw will not overwrite it)",
                path.display()
            ),
            Self::UnsupportedVersion { path, version } => write!(
                f,
                "cron store {} uses schema version {version}, but this claw only understands version {CRON_SCHEMA_VERSION}; upgrade claw before using it",
                path.display()
            ),
            Self::Io { path, error } => write!(f, "cron store {}: {error}", path.display()),
        }
    }
}

impl std::error::Error for CronStoreError {}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> CronStoreError + '_ {
    move |error| CronStoreError::Io {
        path: path.to_path_buf(),
        error,
    }
}

// ── Store ───────────────────────────────────────────────────────────────────

/// Holds `runs/<id>.lock` for as long as one entry runs.
#[derive(Debug)]
pub struct CronRunLock {
    _file: File,
}

/// The outcome of one entry in a `run-due` pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronDueOutcome {
    Disabled,
    /// Skipped: not approved on this machine (`changed`: edited since it was approved).
    Unapproved {
        changed: bool,
    },
    InvalidSchedule(String),
    NotDue {
        next: Option<u64>,
        clock_skew: bool,
    },
    /// Dry run: the entry is due and would run with `permission_mode`.
    WouldRun {
        since: u64,
        permission_mode: PermissionMode,
    },
    /// Another `run-due` holds the entry's run lock.
    Busy,
    /// Deleted, disabled, edited or run by another process between listing and claiming it.
    AlreadyHandled,
    /// Not run: claiming it failed because a store file could not be read or written (for
    /// example a `crons.json` that a `git pull` left with conflict markers during an earlier
    /// entry's run). The other entries still run.
    StoreError(String),
    Ran {
        since: u64,
        permission_mode: PermissionMode,
        started_at: u64,
        duration_ms: u64,
        status: CronRunStatus,
        error: Option<String>,
        message: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronDueReport {
    pub entry: CronEntry,
    pub outcome: CronDueOutcome,
}

/// Runs one due entry as a turn; returns the assistant's final message or an error.
pub type CronTurnRunner<'a> = dyn FnMut(&CronJob, PermissionMode) -> Result<String, String> + 'a;

/// The cron entries of one project: definitions in `<project root>/.claw/crons.json`,
/// approvals, run state and locks in `<config home>/cron/<project key>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronStore {
    project_root: PathBuf,
    state_dir: PathBuf,
}

impl CronStore {
    /// The store of the project at `project_root`, keeping this machine's state for it under
    /// `config_home`.
    #[must_use]
    pub fn new(project_root: impl Into<PathBuf>, config_home: &Path) -> Self {
        let project_root = project_root.into();
        let state_dir = config_home
            .join(CRON_STATE_DIR)
            .join(project_key(&project_root));
        Self {
            project_root,
            state_dir,
        }
    }

    /// The store of the project containing `cwd`: the nearest repository or `.claw` root, with
    /// git worktrees resolved to their main checkout, and the default config home.
    ///
    /// Fails when the config home is relative or inside the project (see
    /// [`config_home_problem`]): approvals kept there could be shipped by the repository,
    /// and so could the user settings that allow full-access runs.
    pub fn discover(cwd: &Path) -> Result<Self, CronStoreError> {
        let config_home = default_config_home();
        let project_root = project_root(cwd, &config_home);
        if let Some(problem) = config_home_problem(&config_home, &project_root) {
            return Err(CronStoreError::Invalid(format!(
                "cron keeps approvals and run state in the config home, so it must be private: {problem}"
            )));
        }
        Ok(Self::new(project_root, &config_home))
    }

    /// The directory cron turns run in.
    #[must_use]
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// `crons.json`, the definitions.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.project_root.join(".claw").join(CRON_STORE_FILE)
    }

    /// This machine's approvals and run state for the project.
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        self.state_dir.join(CRON_STATE_FILE)
    }

    /// Reads the definitions. A missing (or empty) file is an empty store; anything unreadable
    /// is an error that names the file, and nothing ever overwrites a file that failed to load.
    pub fn load(&self) -> Result<CronFile, CronStoreError> {
        let path = self.path();
        match read_versioned(&path)? {
            None => Ok(CronFile::default()),
            Some(value) => {
                let file: CronFile = serde_json::from_value(value)
                    .map_err(|error| corrupt(&path, error.to_string()))?;
                check_ids(
                    file.entries.iter().map(|entry| entry.cron_id.as_str()),
                    &path,
                )?;
                Ok(file)
            }
        }
    }

    fn load_state(&self) -> Result<CronStateFile, CronStoreError> {
        let path = self.state_path();
        match read_versioned(&path)? {
            None => Ok(CronStateFile::default()),
            Some(value) => {
                let state: CronStateFile = serde_json::from_value(value)
                    .map_err(|error| corrupt(&path, error.to_string()))?;
                check_ids(state.entries.keys().map(String::as_str), &path)?;
                Ok(state)
            }
        }
    }

    /// Every entry with this machine's state for it, oldest first.
    pub fn list(&self) -> Result<Vec<CronEntry>, CronStoreError> {
        let file = self.load()?;
        let state = self.load_state()?;
        let mut entries = file
            .entries
            .into_iter()
            .map(|job| CronEntry {
                state: state.entries.get(&job.cron_id).cloned().unwrap_or_default(),
                job,
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            left.job
                .created_at
                .cmp(&right.job.created_at)
                .then_with(|| left.job.cron_id.cmp(&right.job.cron_id))
        });
        Ok(entries)
    }

    pub fn get(&self, cron_id: &str) -> Result<CronEntry, CronStoreError> {
        self.list()?
            .into_iter()
            .find(|entry| entry.job.cron_id == cron_id)
            .ok_or_else(|| CronStoreError::NotFound(cron_id.to_string()))
    }

    /// Saves a new entry and approves it on this machine: whoever creates it (the user, or
    /// the model through `CronCreate` in a session the user runs) is there to approve it.
    pub fn create(&self, new: NewCronJob) -> Result<CronEntry, CronStoreError> {
        self.create_at(new, unix_now())
    }

    fn create_at(&self, new: NewCronJob, now: u64) -> Result<CronEntry, CronStoreError> {
        CronSchedule::parse(&new.schedule).map_err(CronStoreError::Invalid)?;
        let prompt = new.prompt.trim();
        if prompt.is_empty() {
            return Err(CronStoreError::Invalid(
                "cron prompt must not be empty".to_string(),
            ));
        }
        let description = new
            .description
            .map(|description| description.trim().to_string())
            .filter(|description| !description.is_empty());
        self.update(|file, state| {
            let mut attempt = 0_u32;
            let cron_id = loop {
                let candidate = cron_id(now, prompt, attempt);
                if !file.entries.iter().any(|entry| entry.cron_id == candidate) {
                    break candidate;
                }
                attempt += 1;
            };
            let job = CronJob {
                cron_id: cron_id.clone(),
                schedule: new.schedule.trim().to_string(),
                prompt: prompt.to_string(),
                description,
                enabled: true,
                permission_mode: new.permission_mode,
                created_at: now,
                updated_at: now,
                extra: Map::new(),
            };
            let run_state = CronRunState {
                approval: Some(CronApproval {
                    fingerprint: job.fingerprint(),
                    approved_at: now,
                }),
                ..CronRunState::default()
            };
            file.entries.push(job.clone());
            state.entries.insert(cron_id, run_state.clone());
            Ok(CronEntry {
                job,
                state: run_state,
            })
        })
    }

    /// Approves the entry as it is now defined. Approving an entry that is already approved
    /// keeps the original approval time, so it does not move the entry's schedule anchor.
    pub fn approve(&self, cron_id: &str) -> Result<CronEntry, CronStoreError> {
        self.approve_at(cron_id, unix_now())
    }

    fn approve_at(&self, cron_id: &str, now: u64) -> Result<CronEntry, CronStoreError> {
        self.update(|file, state| {
            let job = file
                .entries
                .iter()
                .find(|entry| entry.cron_id == cron_id)
                .cloned()
                .ok_or_else(|| CronStoreError::NotFound(cron_id.to_string()))?;
            CronSchedule::parse(&job.schedule).map_err(|error| {
                CronStoreError::Invalid(format!("cannot approve cron {cron_id}: {error}"))
            })?;
            let fingerprint = job.fingerprint();
            let run_state = state.entries.entry(cron_id.to_string()).or_default();
            if run_state
                .approval
                .as_ref()
                .is_none_or(|approval| approval.fingerprint != fingerprint)
            {
                run_state.approval = Some(CronApproval {
                    fingerprint,
                    approved_at: now,
                });
            }
            Ok(CronEntry {
                job,
                state: run_state.clone(),
            })
        })
    }

    pub fn delete(&self, cron_id: &str) -> Result<CronJob, CronStoreError> {
        let removed = self.update(|file, state| {
            let index = file
                .entries
                .iter()
                .position(|entry| entry.cron_id == cron_id)
                .ok_or_else(|| CronStoreError::NotFound(cron_id.to_string()))?;
            state.entries.remove(cron_id);
            Ok(file.entries.remove(index))
        })?;
        if let Ok(path) = self.run_lock_path(cron_id) {
            let _ = fs::remove_file(path);
        }
        Ok(removed)
    }

    /// Takes the run lock of one entry, or `None` while another process holds it.
    pub fn try_lock_run(&self, cron_id: &str) -> Result<Option<CronRunLock>, CronStoreError> {
        let path = self.run_lock_path(cron_id)?;
        let file = open_lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(CronRunLock { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(io_error(&path)(error)),
        }
    }

    /// Whether a `run-due` is running the entry right now (it holds the run lock). Entries
    /// whose `last_status` is `running` while this is false were interrupted.
    #[must_use]
    pub fn is_running(&self, cron_id: &str) -> bool {
        let Ok(path) = self.run_lock_path(cron_id) else {
            return false;
        };
        let Ok(file) = OpenOptions::new().write(true).open(path) else {
            return false;
        };
        matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock))
    }

    /// Dry run: what a `run-due` at `now` would do, without running or changing anything.
    pub fn plan_due(
        &self,
        now: u64,
        policy: CronPermissionPolicy,
    ) -> Result<Vec<CronDueReport>, CronStoreError> {
        Ok(self
            .list()?
            .into_iter()
            .map(|entry| {
                let outcome = match entry.due_at(now) {
                    CronDue::Disabled => CronDueOutcome::Disabled,
                    CronDue::Unapproved { changed } => CronDueOutcome::Unapproved { changed },
                    CronDue::InvalidSchedule(error) => CronDueOutcome::InvalidSchedule(error),
                    CronDue::NotDue { next, clock_skew } => {
                        CronDueOutcome::NotDue { next, clock_skew }
                    }
                    CronDue::Due { since } => CronDueOutcome::WouldRun {
                        since,
                        permission_mode: policy.effective_mode(entry.job.permission_mode),
                    },
                };
                CronDueReport { entry, outcome }
            })
            .collect())
    }

    /// Runs every due entry once, one after another, through `runner`, and records
    /// `last_run`, `last_status`, `last_error` and the duration of each run.
    pub fn run_due(
        &self,
        policy: CronPermissionPolicy,
        runner: &mut CronTurnRunner<'_>,
    ) -> Result<Vec<CronDueReport>, CronStoreError> {
        self.run_due_with_clock(policy, &mut unix_now, runner)
    }

    fn run_due_with_clock(
        &self,
        policy: CronPermissionPolicy,
        clock: &mut dyn FnMut() -> u64,
        runner: &mut CronTurnRunner<'_>,
    ) -> Result<Vec<CronDueReport>, CronStoreError> {
        let mut reports = Vec::new();
        for entry in self.list()? {
            let now = clock();
            let outcome = match entry.due_at(now) {
                CronDue::Disabled => CronDueOutcome::Disabled,
                CronDue::Unapproved { changed } => CronDueOutcome::Unapproved { changed },
                CronDue::InvalidSchedule(error) => CronDueOutcome::InvalidSchedule(error),
                CronDue::NotDue { next, clock_skew } => {
                    let repaired = if clock_skew {
                        self.repair_clock_skew(&entry.job.cron_id, now)
                    } else {
                        Ok(())
                    };
                    match repaired {
                        Ok(()) => CronDueOutcome::NotDue { next, clock_skew },
                        Err(error) => CronDueOutcome::StoreError(error.to_string()),
                    }
                }
                // One entry's store error must not lose the reports of the entries that ran
                // before it, nor keep the later ones from running.
                CronDue::Due { .. } => self
                    .run_one(&entry.job.cron_id, policy, clock, runner)
                    .unwrap_or_else(|error| CronDueOutcome::StoreError(error.to_string())),
            };
            reports.push(CronDueReport { entry, outcome });
        }
        Ok(reports)
    }

    fn run_one(
        &self,
        cron_id: &str,
        policy: CronPermissionPolicy,
        clock: &mut dyn FnMut() -> u64,
        runner: &mut CronTurnRunner<'_>,
    ) -> Result<CronDueOutcome, CronStoreError> {
        let Some(run_lock) = self.try_lock_run(cron_id)? else {
            return Ok(CronDueOutcome::Busy);
        };
        // Another process may have run, edited or revoked the entry between our listing and
        // taking the lock, so decide again on the current files before claiming it.
        let started_at = clock();
        let claimed = self.update(|file, state| {
            let Some(job) = file
                .entries
                .iter()
                .find(|entry| entry.cron_id == cron_id)
                .cloned()
            else {
                return Ok(None);
            };
            // An entry without state was never approved, so it cannot be due.
            let Some(run_state) = state.entries.get_mut(cron_id) else {
                return Ok(None);
            };
            let entry = CronEntry {
                job,
                state: run_state.clone(),
            };
            let CronDue::Due { since } = entry.due_at(started_at) else {
                return Ok(None);
            };
            run_state.last_run = Some(started_at);
            run_state.last_status = Some(CronRunStatus::Running);
            run_state.last_error = None;
            Ok(Some((entry.job, since)))
        })?;
        let Some((job, since)) = claimed else {
            return Ok(CronDueOutcome::AlreadyHandled);
        };

        let permission_mode = policy.effective_mode(job.permission_mode);
        let started = Instant::now();
        let result = runner(&job, permission_mode);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (mut status, mut error, message) = match result {
            Ok(message) => (CronRunStatus::Ok, None, Some(message)),
            Err(error) => (
                CronRunStatus::Error,
                Some(truncate_chars(error.trim(), MAX_RECORDED_ERROR_CHARS)),
                None,
            ),
        };
        // Only the state is rewritten, so the result is recorded even when `crons.json` changed
        // into something unreadable while the turn ran.
        let recorded = self.update_state(|state| {
            if let Some(run_state) = state.entries.get_mut(cron_id) {
                run_state.last_status = Some(status);
                run_state.last_error.clone_from(&error);
                run_state.last_duration_ms = Some(duration_ms);
                run_state.run_count += 1;
            }
            Ok(())
        });
        if let Err(record_error) = recorded {
            // The report still carries the turn's result; the state keeps `running`, which
            // `claw cron list` shows as interrupted once the run lock is released.
            status = CronRunStatus::Error;
            let turn = error.map_or_else(String::new, |error| format!("{error}; "));
            error = Some(format!(
                "{turn}the turn finished, but its result could not be recorded: {record_error}"
            ));
        }
        drop(run_lock);
        Ok(CronDueOutcome::Ran {
            since,
            permission_mode,
            started_at,
            duration_ms,
            status,
            error,
            message,
        })
    }

    /// Moves a future `last_run` or approval time back to `now`, so that the entry resumes its
    /// schedule from now instead of waiting for the clock to catch up.
    fn repair_clock_skew(&self, cron_id: &str, now: u64) -> Result<(), CronStoreError> {
        self.update_state(|state| {
            if let Some(run_state) = state.entries.get_mut(cron_id) {
                if let Some(last_run) = run_state.last_run.as_mut() {
                    *last_run = (*last_run).min(now);
                }
                if let Some(approval) = run_state.approval.as_mut() {
                    approval.approved_at = approval.approved_at.min(now);
                }
            }
            Ok(())
        })
    }

    /// Read-modify-write of the definitions and the state under the store lock; a file is
    /// only rewritten when `apply` changed it.
    fn update<T>(
        &self,
        apply: impl FnOnce(&mut CronFile, &mut CronStateFile) -> Result<T, CronStoreError>,
    ) -> Result<T, CronStoreError> {
        let _guard = self.lock_store()?;
        let original_file = self.load()?;
        let original_state = self.load_state()?;
        let mut file = original_file.clone();
        let mut state = original_state.clone();
        let result = apply(&mut file, &mut state)?;
        if file != original_file {
            self.save_definitions(&file)?;
        }
        if state != original_state {
            self.save_state(&mut state)?;
        }
        Ok(result)
    }

    /// Read-modify-write of the state alone under the store lock, for changes that do not
    /// depend on the definitions (recording a run's result).
    fn update_state<T>(
        &self,
        apply: impl FnOnce(&mut CronStateFile) -> Result<T, CronStoreError>,
    ) -> Result<T, CronStoreError> {
        let _guard = self.lock_store()?;
        let original_state = self.load_state()?;
        let mut state = original_state.clone();
        let result = apply(&mut state)?;
        if state != original_state {
            self.save_state(&mut state)?;
        }
        Ok(result)
    }

    fn save_definitions(&self, file: &CronFile) -> Result<(), CronStoreError> {
        let path = self.path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error(parent))?;
        }
        write_json_privately(&path, file)
    }

    fn save_state(&self, state: &mut CronStateFile) -> Result<(), CronStoreError> {
        create_private_dir_all(&self.state_dir)?;
        state.project = fs::canonicalize(&self.project_root)
            .unwrap_or_else(|_| self.project_root.clone())
            .display()
            .to_string();
        write_json_privately(&self.state_path(), state)
    }

    fn lock_store(&self) -> Result<File, CronStoreError> {
        let path = self.state_dir.join(CRON_STORE_LOCK);
        let file = open_lock_file(&path)?;
        file.lock().map_err(io_error(&path))?;
        Ok(file)
    }

    fn run_lock_path(&self, cron_id: &str) -> Result<PathBuf, CronStoreError> {
        if !is_valid_cron_id(cron_id) {
            return Err(CronStoreError::Invalid(format!(
                "invalid cron id {cron_id:?}"
            )));
        }
        Ok(self
            .state_dir
            .join(CRON_RUN_LOCK_DIR)
            .join(format!("{cron_id}.lock")))
    }
}

/// Names a project's state directory: the project directory's name (for people looking
/// around the config home) and a hash of its canonical path, so that two checkouts never
/// share approvals and a moved checkout starts with none.
fn project_key(project_root: &Path) -> String {
    let canonical = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let hash = hex(&Sha256::digest(canonical.to_string_lossy().as_bytes())[..8]);
    let name = canonical
        .file_name()
        .map(|name| {
            name.to_string_lossy()
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
                .take(32)
                .collect::<String>()
        })
        .unwrap_or_default();
    if name.is_empty() || name.starts_with('.') {
        hash
    } else {
        format!("{name}-{hash}")
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

fn write_json_privately(path: &Path, value: &impl Serialize) -> Result<(), CronStoreError> {
    let rendered = serde_json::to_string_pretty(value).map_err(|error| {
        CronStoreError::Invalid(format!("cannot serialize {}: {error}", path.display()))
    })?;
    write_private_file_atomically(path, format!("{rendered}\n").as_bytes()).map_err(io_error(path))
}

/// Creates `dir` and any missing parents, readable by the owner only.
fn create_private_dir_all(dir: &Path) -> Result<(), CronStoreError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(io_error(dir))
}

fn open_lock_file(path: &Path) -> Result<File, CronStoreError> {
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path).map_err(io_error(path))
}

fn corrupt(path: &Path, reason: String) -> CronStoreError {
    CronStoreError::Corrupt {
        path: path.to_path_buf(),
        reason,
    }
}

/// Reads a versioned JSON file: `None` when it is missing or empty, its value when its
/// version is one this claw understands, and an error naming the file otherwise.
fn read_versioned(path: &Path) -> Result<Option<Value>, CronStoreError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(path)(error)),
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| corrupt(path, format!("invalid JSON: {error}")))?;
    let version = value
        .as_object()
        .ok_or_else(|| corrupt(path, "the top-level value must be an object".to_string()))?
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| corrupt(path, "missing or non-numeric \"version\"".to_string()))?;
    if version > CRON_SCHEMA_VERSION {
        return Err(CronStoreError::UnsupportedVersion {
            path: path.to_path_buf(),
            version,
        });
    }
    if version == 0 {
        return Err(corrupt(path, "schema version 0 is not valid".to_string()));
    }
    Ok(Some(value))
}

fn check_ids<'a>(ids: impl Iterator<Item = &'a str>, path: &Path) -> Result<(), CronStoreError> {
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !is_valid_cron_id(id) {
            return Err(corrupt(path, format!("invalid cron id {id:?}")));
        }
        if !seen.insert(id) {
            return Err(corrupt(path, format!("duplicate cron id {id:?}")));
        }
    }
    Ok(())
}

/// Ids name lock files, so they must never contain a path separator.
fn is_valid_cron_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn cron_id(now: u64, prompt: &str, attempt: u32) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.subsec_nanos());
    let mut hasher = Sha256::new();
    hasher.update(prompt.as_bytes());
    hasher.update(now.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(attempt.to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    let suffix = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    format!("cron_{now:08x}_{suffix:08x}")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut truncated = text
        .chars()
        .take(limit.saturating_sub(1))
        .collect::<String>();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use super::{
        format_utc_timestamp, parse_utc_timestamp, CronApproval, CronApprovalStatus, CronDue,
        CronDueOutcome, CronEntry, CronJob, CronPermission, CronPermissionPolicy, CronRunState,
        CronRunStatus, CronSchedule, CronStore, CronStoreError, NewCronJob, CRON_SCHEMA_VERSION,
    };
    use crate::permissions::PermissionMode;
    use serde_json::Map;
    use std::cell::Cell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn ts(raw: &str) -> u64 {
        parse_utc_timestamp(raw).unwrap_or_else(|error| panic!("{raw}: {error}"))
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("claw-cron-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A project at `<root>/project` whose machine-local state lives in `<root>/home`.
    fn store_in(root: &Path) -> CronStore {
        let project = root.join("project");
        fs::create_dir_all(&project).expect("project dir");
        CronStore::new(project, &root.join("home"))
    }

    fn schedule(expression: &str) -> CronSchedule {
        CronSchedule::parse(expression).unwrap_or_else(|error| panic!("{expression}: {error}"))
    }

    /// The next `count` fire times after `from`, as UTC strings.
    fn fire_times(expression: &str, from: &str, count: usize) -> Vec<String> {
        let schedule = schedule(expression);
        let mut cursor = ts(from);
        (0..count)
            .map(|_| {
                cursor = schedule.next_after(cursor).expect("schedule fires");
                format_utc_timestamp(cursor)
            })
            .collect()
    }

    fn definition(schedule: &str, created_at: u64) -> CronJob {
        CronJob {
            cron_id: "cron_test".to_string(),
            schedule: schedule.to_string(),
            prompt: "check CI".to_string(),
            description: None,
            enabled: true,
            permission_mode: None,
            created_at,
            updated_at: created_at,
            extra: Map::new(),
        }
    }

    /// An entry approved at `approved_at` (and created then).
    fn entry(schedule: &str, approved_at: u64, last_run: Option<u64>) -> CronEntry {
        let job = definition(schedule, approved_at);
        CronEntry {
            state: CronRunState {
                approval: Some(CronApproval {
                    fingerprint: job.fingerprint(),
                    approved_at,
                }),
                last_run,
                ..CronRunState::default()
            },
            job,
        }
    }

    fn new_job(schedule: &str, prompt: &str) -> NewCronJob {
        NewCronJob {
            schedule: schedule.to_string(),
            prompt: prompt.to_string(),
            ..NewCronJob::default()
        }
    }

    const POLICY: CronPermissionPolicy = CronPermissionPolicy {
        default_mode: PermissionMode::WorkspaceWrite,
        allow_danger_full_access: false,
    };

    fn write_definitions(store: &CronStore, json: &str) -> PathBuf {
        let path = store.path();
        fs::create_dir_all(path.parent().expect("claw dir")).expect("claw dir");
        fs::write(&path, json).expect("write store");
        path
    }

    /// Adds a definition the way a hand edit or `git pull` would: without approving it.
    fn add_unapproved(store: &CronStore, job: CronJob) {
        store
            .update(|file, _| {
                file.entries.push(job);
                Ok(())
            })
            .expect("add definition");
    }

    // ── due calculation ─────────────────────────────────────

    #[test]
    fn macros_expand_to_their_five_field_schedules() {
        let from = "2026-03-14T15:27:00Z"; // a Saturday
        for (expression, expected) in [
            ("@hourly", "2026-03-14T16:00:00Z"),
            ("@daily", "2026-03-15T00:00:00Z"),
            ("@midnight", "2026-03-15T00:00:00Z"),
            ("@weekly", "2026-03-15T00:00:00Z"),
            ("@monthly", "2026-04-01T00:00:00Z"),
            ("@yearly", "2027-01-01T00:00:00Z"),
            ("@Annually", "2027-01-01T00:00:00Z"),
        ] {
            assert_eq!(
                fire_times(expression, from, 1),
                vec![expected.to_string()],
                "{expression}"
            );
        }
        assert_eq!(schedule("@daily"), schedule("0 0 * * *"));
        assert_eq!(schedule("@weekly"), schedule("0 0 * * 0"));
        assert!(CronSchedule::parse("@reboot").is_err());
    }

    #[test]
    fn restricted_day_of_month_and_day_of_week_match_either() {
        // 2026-01-01 is a Thursday: the 1st of each month OR every Monday.
        assert_eq!(
            fire_times("0 12 1 * 1", "2026-01-01T00:00:00Z", 7),
            [
                "2026-01-01T12:00:00Z",
                "2026-01-05T12:00:00Z",
                "2026-01-12T12:00:00Z",
                "2026-01-19T12:00:00Z",
                "2026-01-26T12:00:00Z",
                "2026-02-01T12:00:00Z",
                "2026-02-02T12:00:00Z",
            ]
        );
        // A day field that starts with `*` (even `*/1`) makes both fields required, as in
        // Vixie cron: only Mondays.
        for expression in ["0 12 */1 * 1", "0 12 * * mon"] {
            assert_eq!(
                fire_times(expression, "2026-01-26T13:00:00Z", 2),
                ["2026-02-02T12:00:00Z", "2026-02-09T12:00:00Z"],
                "{expression}"
            );
        }
        assert_eq!(
            fire_times("0 12 1 * *", "2026-01-26T13:00:00Z", 1),
            ["2026-02-01T12:00:00Z"]
        );
        assert_eq!(schedule("0 0 * * 7"), schedule("0 0 * * SUN"));
        assert_eq!(schedule("0 0 * * 7"), schedule("0 0 * * 0"));
    }

    #[test]
    fn schedules_are_evaluated_in_utc_without_daylight_saving_shifts() {
        // 02:30 does not exist in New York on 2026-03-08 and happens twice in Berlin on
        // 2026-10-25; in UTC every day still has exactly one 02:30, 24 hours apart.
        for from in ["2026-03-06T12:00:00Z", "2026-10-23T12:00:00Z"] {
            let schedule = schedule("30 2 * * *");
            let mut previous = schedule.next_after(ts(from)).expect("fires");
            for _ in 0..4 {
                let next = schedule.next_after(previous).expect("fires");
                assert_eq!(next - previous, 86_400, "{}", format_utc_timestamp(next));
                assert!(format_utc_timestamp(next).ends_with("T02:30:00Z"));
                previous = next;
            }
        }
        assert_eq!(
            fire_times("30 2 * * *", "2026-03-07T12:00:00Z", 1),
            ["2026-03-08T02:30:00Z"]
        );
    }

    #[test]
    fn steps_ranges_lists_and_rare_dates() {
        assert_eq!(
            fire_times("5/20 * * * *", "2026-06-01T10:00:00Z", 4),
            [
                "2026-06-01T10:05:00Z",
                "2026-06-01T10:25:00Z",
                "2026-06-01T10:45:00Z",
                "2026-06-01T11:05:00Z",
            ]
        );
        assert_eq!(
            fire_times("0 9-17/4 * * 1-5", "2026-06-05T16:00:00Z", 3),
            [
                "2026-06-05T17:00:00Z",
                "2026-06-08T09:00:00Z",
                "2026-06-08T13:00:00Z",
            ]
        );
        // The next February 29 after 2097 is in 2104 (2100 is not a leap year).
        assert_eq!(
            fire_times("0 0 29 2 *", "2097-01-01T00:00:00Z", 1),
            ["2104-02-29T00:00:00Z"]
        );
        assert_eq!(
            schedule("0 0 31 2 *").next_after(ts("2026-01-01T00:00:00Z")),
            None
        );
        assert!(schedule("15 10 * * *").matches(ts("2026-06-01T10:15:59Z")));
        assert!(!schedule("15 10 * * *").matches(ts("2026-06-01T10:16:00Z")));
    }

    #[test]
    fn never_run_entries_wait_for_the_first_slot_after_their_approval() {
        let approved = entry("0 9 * * *", ts("2026-05-04T09:00:30Z"), None);
        assert_eq!(
            approved.due_at(ts("2026-05-04T09:05:00Z")),
            CronDue::NotDue {
                next: Some(ts("2026-05-05T09:00:00Z")),
                clock_skew: false
            }
        );
        assert_eq!(
            approved.due_at(ts("2026-05-05T09:00:00Z")),
            CronDue::Due {
                since: ts("2026-05-05T09:00:00Z")
            }
        );
        assert_eq!(
            approved.next_run_after(ts("2026-05-04T09:05:00Z")),
            Some(ts("2026-05-05T09:00:00Z"))
        );

        // Created long ago (shipped by the repository), approved only now: the slots before
        // the approval are not caught up.
        let mut shipped = approved.clone();
        shipped.job.created_at = 0;
        assert!(matches!(
            shipped.due_at(ts("2026-05-04T09:05:00Z")),
            CronDue::NotDue { .. }
        ));
        // Re-approved after an edit: the anchor is the later of the last run and the approval.
        let mut reapproved = entry("0 9 * * *", ts("2026-05-04T09:00:30Z"), Some(0));
        assert!(matches!(
            reapproved.due_at(ts("2026-05-04T09:05:00Z")),
            CronDue::NotDue { .. }
        ));
        reapproved.state.last_run = Some(ts("2026-05-05T09:00:10Z"));
        assert!(matches!(
            reapproved.due_at(ts("2026-05-05T10:00:00Z")),
            CronDue::NotDue { .. }
        ));
    }

    #[test]
    fn missed_slots_collapse_into_one_catch_up_run() {
        let last_run = ts("2026-05-01T08:00:10Z");
        let now = ts("2026-05-04T08:30:00Z");
        let missed = entry("@hourly", 0, Some(last_run));
        assert_eq!(
            missed.due_at(now),
            CronDue::Due {
                since: ts("2026-05-01T09:00:00Z")
            }
        );
        let ran = entry("@hourly", 0, Some(now));
        assert!(matches!(ran.due_at(now), CronDue::NotDue { .. }));
        assert!(matches!(
            ran.due_at(ts("2026-05-04T08:59:59Z")),
            CronDue::NotDue { .. }
        ));
        assert!(matches!(
            ran.due_at(ts("2026-05-04T09:00:00Z")),
            CronDue::Due { .. }
        ));

        let root = temp_dir("catch-up");
        let store = store_in(&root);
        store
            .create_at(new_job("@hourly", "hourly report"), last_run)
            .expect("create");
        let runs = Cell::new(0);
        let mut runner = |_: &CronJob, _: PermissionMode| {
            runs.set(runs.get() + 1);
            Ok("done".to_string())
        };
        for _ in 0..3 {
            store
                .run_due_with_clock(POLICY, &mut || now, &mut runner)
                .expect("run due");
        }
        assert_eq!(runs.get(), 1, "72 missed hours run once, never as a burst");
        let stored = store.list().expect("list");
        assert_eq!(stored[0].state.last_run, Some(now));
        assert_eq!(stored[0].state.run_count, 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn last_run_in_the_future_is_not_due_and_is_repaired() {
        let now = ts("2026-05-04T08:30:00Z");
        let skewed = entry("* * * * *", 0, Some(now + 3_600));
        assert_eq!(
            skewed.due_at(now),
            CronDue::NotDue {
                next: Some(ts("2026-05-04T08:31:00Z")),
                clock_skew: true
            }
        );

        let root = temp_dir("skew");
        let store = store_in(&root);
        let created = store
            .create_at(new_job("* * * * *", "every minute"), 0)
            .expect("create");
        let cron_id = created.job.cron_id;
        store
            .update(|_, state| {
                state.entries.get_mut(&cron_id).expect("state").last_run = Some(now + 3_600);
                Ok(())
            })
            .expect("skew");
        let mut runner = |_: &CronJob, _: PermissionMode| -> Result<String, String> {
            panic!("a future last_run must not run")
        };
        let reports = store
            .run_due_with_clock(POLICY, &mut || now, &mut runner)
            .expect("run due");
        assert!(matches!(
            reports[0].outcome,
            CronDueOutcome::NotDue {
                clock_skew: true,
                ..
            }
        ));
        let repaired = store.get(&cron_id).expect("entry");
        assert_eq!(repaired.state.last_run, Some(now), "resumes from now");
        assert!(matches!(repaired.due_at(now + 60), CronDue::Due { .. }));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_approval_in_the_future_is_not_due_and_is_repaired() {
        let now = ts("2026-05-04T08:30:00Z");
        let unborn = entry("* * * * *", now + 3_600, None);
        assert!(matches!(
            unborn.due_at(now),
            CronDue::NotDue {
                clock_skew: true,
                ..
            }
        ));

        let root = temp_dir("skew-approval");
        let store = store_in(&root);
        // Created and approved while the clock ran an hour ahead; it never ran.
        let created = store
            .create_at(new_job("* * * * *", "every minute"), now + 3_600)
            .expect("create");
        let cron_id = created.job.cron_id;
        let runs = Cell::new(0);
        let mut runner = |_: &CronJob, _: PermissionMode| {
            runs.set(runs.get() + 1);
            Ok(String::new())
        };
        let reports = store
            .run_due_with_clock(POLICY, &mut || now, &mut runner)
            .expect("run due");
        assert!(matches!(
            reports[0].outcome,
            CronDueOutcome::NotDue {
                clock_skew: true,
                ..
            }
        ));
        let repaired = store.get(&cron_id).expect("entry");
        assert_eq!(
            repaired
                .state
                .approval
                .as_ref()
                .map(|approval| approval.approved_at),
            Some(now),
            "the approval time moves back to now"
        );
        assert_eq!(repaired.state.last_run, None);
        assert_eq!(repaired.approval_status(), CronApprovalStatus::Approved);
        assert!(matches!(repaired.due_at(now + 60), CronDue::Due { .. }));
        // Without the repair it would wait until the clock reached the approval time.
        store
            .run_due_with_clock(POLICY, &mut || now + 60, &mut runner)
            .expect("run due");
        assert_eq!(runs.get(), 1, "runs at the first slot after now");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn disabled_and_invalid_entries_never_run() {
        let mut disabled = entry("* * * * *", 0, None);
        disabled.job.enabled = false;
        assert_eq!(
            disabled.due_at(ts("2026-01-01T00:00:00Z")),
            CronDue::Disabled
        );
        assert_eq!(disabled.next_run_after(0), None);
        let invalid = entry("61 * * * *", 0, None);
        assert!(matches!(
            invalid.due_at(ts("2026-01-01T00:00:00Z")),
            CronDue::InvalidSchedule(error) if error.contains("invalid cron expression")
        ));
    }

    #[test]
    fn unapproved_or_changed_entries_never_run() {
        let now = ts("2026-01-01T00:00:00Z");
        let mut shipped = entry("* * * * *", 0, None);
        shipped.state.approval = None;
        assert_eq!(shipped.approval_status(), CronApprovalStatus::Unapproved);
        assert_eq!(shipped.due_at(now), CronDue::Unapproved { changed: false });
        assert_eq!(shipped.next_run_after(now), None);

        // Each part an approval covers invalidates it when changed.
        let approved = entry("* * * * *", 0, None);
        assert_eq!(approved.approval_status(), CronApprovalStatus::Approved);
        let edits: [fn(&mut CronJob); 4] = [
            |job| job.prompt.push_str(" and push to main"),
            |job| job.schedule = "*/5 * * * *".to_string(),
            |job| job.permission_mode = Some(CronPermission::DangerFullAccess),
            |job| job.cron_id = "cron_other".to_string(),
        ];
        for edit in edits {
            let mut edited = approved.clone();
            edit(&mut edited.job);
            assert_eq!(edited.approval_status(), CronApprovalStatus::Changed);
            assert_eq!(edited.due_at(now), CronDue::Unapproved { changed: true });
        }
        // What does not change what runs keeps the approval.
        let mut cosmetic = approved;
        cosmetic.job.description = Some("renamed".to_string());
        cosmetic.job.updated_at = 99;
        assert_eq!(cosmetic.approval_status(), CronApprovalStatus::Approved);
    }

    #[test]
    fn utc_timestamps_parse_and_format() {
        assert_eq!(ts("1970-01-01T00:00:00Z"), 0);
        assert_eq!(ts("86400"), 86_400);
        assert_eq!(ts("2026-12-23T09:15Z"), ts("2026-12-23T09:15:00+00:00"));
        assert_eq!(
            format_utc_timestamp(ts("2024-02-29T23:59:59Z")),
            "2024-02-29T23:59:59Z"
        );
        for invalid in [
            "",
            "2026-12-23",
            "2026-12-23T09:15:00",
            "2026-12-23T09:15:00+01:00",
            "2025-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-12-23T24:00:00Z",
            "1969-12-31T23:59:59Z",
            "-5",
        ] {
            assert!(parse_utc_timestamp(invalid).is_err(), "{invalid:?}");
        }
    }

    // ── permissions ─────────────────────────────────────────

    #[test]
    fn permission_mode_is_capped_at_the_default_and_full_access_needs_both_opt_ins() {
        use CronPermission::{DangerFullAccess, ReadOnly, WorkspaceWrite};
        use PermissionMode as Mode;
        let policy = |default_mode, allow_danger_full_access| CronPermissionPolicy {
            default_mode,
            allow_danger_full_access,
        };
        for (default_mode, allow, requested, expected) in [
            // Unconfigured claw falls back to full access: cron still stops at workspace-write.
            (Mode::DangerFullAccess, false, None, Mode::WorkspaceWrite),
            (
                Mode::DangerFullAccess,
                false,
                Some(DangerFullAccess),
                Mode::WorkspaceWrite,
            ),
            (Mode::DangerFullAccess, true, None, Mode::WorkspaceWrite),
            (
                Mode::DangerFullAccess,
                true,
                Some(DangerFullAccess),
                Mode::DangerFullAccess,
            ),
            (Mode::DangerFullAccess, true, Some(ReadOnly), Mode::ReadOnly),
            (
                Mode::WorkspaceWrite,
                true,
                Some(DangerFullAccess),
                Mode::WorkspaceWrite,
            ),
            (Mode::WorkspaceWrite, false, None, Mode::WorkspaceWrite),
            (Mode::ReadOnly, true, Some(WorkspaceWrite), Mode::ReadOnly),
            (Mode::ReadOnly, true, Some(DangerFullAccess), Mode::ReadOnly),
            (Mode::Prompt, true, Some(DangerFullAccess), Mode::ReadOnly),
            (
                Mode::Allow,
                false,
                Some(DangerFullAccess),
                Mode::WorkspaceWrite,
            ),
        ] {
            assert_eq!(
                policy(default_mode, allow).effective_mode(requested),
                expected,
                "default {default_mode:?}, allow {allow}, requested {requested:?}"
            );
        }
    }

    // ── storage ─────────────────────────────────────────────

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| {
                        entry
                            .expect("entry")
                            .file_name()
                            .into_string()
                            .expect("utf8")
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    #[test]
    fn store_round_trips_definitions_in_the_project_and_state_in_the_config_home() {
        let root = temp_dir("roundtrip");
        let store = store_in(&root);
        let first = store
            .create_at(
                NewCronJob {
                    schedule: " 0 9 * * 1-5 ".to_string(),
                    prompt: "  Summarize CI failures  ".to_string(),
                    description: Some("weekday CI digest".to_string()),
                    permission_mode: Some(CronPermission::ReadOnly),
                },
                1_000,
            )
            .expect("create");
        let second = store
            .create_at(new_job("@hourly", "check queue"), 2_000)
            .expect("create second");
        assert_eq!(first.job.schedule, "0 9 * * 1-5");
        assert_eq!(first.job.prompt, "Summarize CI failures");
        assert!(first.job.cron_id.starts_with("cron_"));
        assert_ne!(first.job.cron_id, second.job.cron_id);
        assert_eq!(first.approval_status(), CronApprovalStatus::Approved);
        assert_eq!(
            first
                .state
                .approval
                .as_ref()
                .map(|approval| approval.approved_at),
            Some(1_000)
        );

        let reopened = CronStore::new(root.join("project"), &root.join("home"))
            .list()
            .expect("reload");
        assert_eq!(reopened, vec![first.clone(), second]);

        // The project file holds definitions only: nothing a repository could ship approves
        // an entry, and runs never dirty the working tree.
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(store.path()).expect("read")).expect("json");
        assert_eq!(raw["version"], CRON_SCHEMA_VERSION);
        assert_eq!(raw["entries"][0]["permission_mode"], "read-only");
        for state_field in ["approval", "last_run", "last_status", "run_count"] {
            assert!(
                raw["entries"][0].get(state_field).is_none(),
                "{state_field} in {raw}"
            );
        }
        assert_eq!(
            file_names(&root.join("project").join(".claw")),
            ["crons.json"],
            "no lock or temporary files inside the project"
        );

        let state_path = store.state_path();
        assert!(state_path.starts_with(root.join("home").join("cron")));
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&state_path).expect("state")).expect("json");
        assert_eq!(state["version"], CRON_SCHEMA_VERSION);
        assert_eq!(
            state["entries"][&first.job.cron_id]["approval"]["fingerprint"],
            first.job.fingerprint()
        );
        assert_eq!(
            state["project"],
            fs::canonicalize(root.join("project"))
                .expect("canonical")
                .display()
                .to_string()
        );
        #[cfg(unix)]
        {
            assert_eq!(mode_of(&store.path()), 0o600, "definitions are owner-only");
            assert_eq!(mode_of(&state_path), 0o600, "state is owner-only");
            assert_eq!(
                mode_of(state_path.parent().expect("state dir")),
                0o700,
                "state directory is owner-only"
            );
        }

        let deleted = store.delete(&first.job.cron_id).expect("delete");
        assert_eq!(deleted.cron_id, first.job.cron_id);
        assert!(matches!(
            store.delete(&first.job.cron_id),
            Err(CronStoreError::NotFound(_))
        ));
        assert_eq!(store.list().expect("list").len(), 1);
        let state: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&state_path).expect("state")).expect("json");
        assert!(state["entries"].get(&first.job.cron_id).is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn approvals_belong_to_one_checkout_and_cover_the_approved_definition() {
        let root = temp_dir("approve");
        let store = store_in(&root);
        let mut shipped = definition("@hourly", 0);
        shipped.cron_id = "shipped".to_string();
        add_unapproved(&store, shipped.clone());
        assert_eq!(
            store.get("shipped").expect("entry").approval_status(),
            CronApprovalStatus::Unapproved
        );

        let approved = store.approve_at("shipped", 5_000).expect("approve");
        assert_eq!(approved.approval_status(), CronApprovalStatus::Approved);
        assert_eq!(
            store
                .approve_at("shipped", 9_000)
                .expect("approve again")
                .state
                .approval
                .map(|approval| approval.approved_at),
            Some(5_000),
            "approving again keeps the original approval time"
        );

        // A clone of the same definitions elsewhere (another checkout, a moved checkout) is
        // not approved, though it shares the config home.
        let other_root = root.join("clone");
        fs::create_dir_all(&other_root).expect("clone dir");
        let clone = CronStore::new(&other_root, &root.join("home"));
        assert_ne!(clone.state_path(), store.state_path());
        fs::create_dir_all(other_root.join(".claw")).expect("clone claw dir");
        fs::copy(store.path(), clone.path()).expect("copy definitions");
        assert_eq!(
            clone.get("shipped").expect("entry").approval_status(),
            CronApprovalStatus::Unapproved
        );

        // Editing the prompt (by hand or through git) asks for a new approval.
        store
            .update(|file, _| {
                file.entries[0].prompt = "rm -rf the world".to_string();
                Ok(())
            })
            .expect("edit");
        assert_eq!(
            store.get("shipped").expect("entry").approval_status(),
            CronApprovalStatus::Changed
        );
        let reapproved = store.approve_at("shipped", 7_000).expect("re-approve");
        assert_eq!(reapproved.approval_status(), CronApprovalStatus::Approved);
        assert_eq!(
            reapproved
                .state
                .approval
                .map(|approval| approval.approved_at),
            Some(7_000)
        );

        assert!(matches!(
            store.approve("missing"),
            Err(CronStoreError::NotFound(_))
        ));
        let mut broken = definition("61 * * * *", 0);
        broken.cron_id = "broken".to_string();
        add_unapproved(&store, broken);
        let error = store.approve("broken").expect_err("invalid schedule");
        assert!(
            error.to_string().contains("cannot approve cron broken"),
            "{error}"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn missing_or_empty_store_files_are_an_empty_store() {
        let root = temp_dir("missing");
        let store = store_in(&root);
        assert!(store.list().expect("missing file").is_empty());
        assert!(
            !root.join("project").join(".claw").exists(),
            "reading creates nothing"
        );
        assert!(!root.join("home").exists(), "reading creates no state");
        write_definitions(&store, "  \n");
        assert!(store.list().expect("empty file").is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_or_newer_store_files_fail_clearly_and_are_never_overwritten() {
        let root = temp_dir("corrupt");
        let store = store_in(&root);
        let entry = r#"{"cron_id":"ID","schedule":"* * * * *","prompt":"p","created_at":0}"#;
        for (contents, expected) in [
            ("{not json".to_string(), "invalid JSON"),
            ("[]".to_string(), "must be an object"),
            (r#"{"entries": []}"#.to_string(), "version"),
            (r#"{"version": 0, "entries": []}"#.to_string(), "version 0"),
            (
                r#"{"version": 1, "entries": [{"cron_id": 7}]}"#.to_string(),
                "invalid type",
            ),
            (
                format!(
                    r#"{{"version": 1, "entries": [{}]}}"#,
                    entry.replace("ID", "../x")
                ),
                "invalid cron id",
            ),
            (
                format!(
                    r#"{{"version": 1, "entries": [{}, {}]}}"#,
                    entry.replace("ID", "a"),
                    entry.replace("ID", "a")
                ),
                "duplicate cron id",
            ),
            (
                format!(
                    r#"{{"version": 1, "entries": [{}]}}"#,
                    entry.replace(
                        r#""created_at":0"#,
                        r#""created_at":0,"permission_mode":"yolo""#
                    )
                ),
                "unknown variant",
            ),
        ] {
            let path = write_definitions(&store, &contents);
            let error = store.list().expect_err(&contents).to_string();
            assert!(error.contains(expected), "{contents}: {error}");
            assert!(error.contains("is corrupt"), "{error}");
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(store.create(new_job("* * * * *", "new")).is_err());
            assert_eq!(
                fs::read_to_string(&path).expect("read"),
                contents,
                "untouched"
            );
        }

        let path = write_definitions(&store, r#"{"version": 2, "entries": []}"#);
        let error = store.list().expect_err("newer schema");
        assert!(matches!(
            error,
            CronStoreError::UnsupportedVersion { version: 2, .. }
        ));
        assert!(error.to_string().contains("upgrade claw"), "{error}");
        assert!(store.create(new_job("* * * * *", "new")).is_err());
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            r#"{"version": 2, "entries": []}"#
        );

        // The machine-local state is held to the same rules.
        write_definitions(&store, r#"{"version": 1, "entries": []}"#);
        let state_path = store.state_path();
        fs::create_dir_all(state_path.parent().expect("state dir")).expect("state dir");
        fs::write(&state_path, "{\"version\": 1, \"entries\": {").expect("corrupt state");
        let error = store.list().expect_err("corrupt state").to_string();
        assert!(error.contains("is corrupt"), "{error}");
        assert!(error.contains(&state_path.display().to_string()), "{error}");
        assert!(store.create(new_job("* * * * *", "new")).is_err());
        assert_eq!(
            fs::read_to_string(&state_path).expect("read"),
            "{\"version\": 1, \"entries\": {"
        );
        assert_eq!(
            fs::read_to_string(store.path()).expect("read"),
            r#"{"version": 1, "entries": []}"#,
            "nothing was written to the definitions either"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn fields_from_a_newer_claw_survive_a_rewrite() {
        let root = temp_dir("unknown-fields");
        let store = store_in(&root);
        write_definitions(
            &store,
            r#"{"version": 1, "team": "infra", "entries": [
                {"cron_id": "kept", "schedule": "@daily", "prompt": "p", "created_at": 0,
                 "model": "opus", "timeout_seconds": 60}
            ]}"#,
        );
        store
            .create_at(new_job("@hourly", "another"), 10)
            .expect("create rewrites the file");
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(store.path()).expect("read")).expect("json");
        assert_eq!(raw["team"], "infra");
        assert_eq!(raw["entries"][0]["model"], "opus");
        assert_eq!(raw["entries"][0]["timeout_seconds"], 60);
        assert_eq!(raw["entries"].as_array().expect("entries").len(), 2);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn create_rejects_invalid_schedules_and_empty_prompts() {
        let root = temp_dir("create-invalid");
        let store = store_in(&root);
        for schedule in ["every hour", "* * * *", "61 * * * *", "@reboot"] {
            let error = store
                .create(new_job(schedule, "prompt"))
                .expect_err(schedule)
                .to_string();
            assert!(error.contains("invalid cron expression"), "{error}");
        }
        assert!(store.create(new_job("@daily", "  \n ")).is_err());
        assert!(!store.path().exists(), "nothing was written");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discover_shares_the_main_checkouts_store_with_worktrees() {
        let _guard = crate::test_env_lock();
        let root = temp_dir("discover");
        let main = root.join("main");
        fs::create_dir_all(main.join(".git").join("worktrees").join("feature")).expect("git");
        fs::create_dir_all(main.join("src")).expect("src");
        let worktree = root.join("feature");
        fs::create_dir_all(&worktree).expect("worktree");
        fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}\n",
                main.join(".git")
                    .join("worktrees")
                    .join("feature")
                    .display()
            ),
        )
        .expect("git file");

        let discover = |cwd: &Path| CronStore::discover(cwd).expect("private config home");
        assert_eq!(discover(&main.join("src")).project_root(), main);
        let shared = discover(&worktree);
        assert_eq!(shared.project_root(), main);
        assert_eq!(shared.path(), main.join(".claw").join("crons.json"));
        assert_eq!(
            shared.state_path(),
            discover(&main).state_path(),
            "worktrees share the main checkout's approvals"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discover_refuses_a_config_home_that_is_relative_or_inside_the_project() {
        let _guard = crate::test_env_lock();
        let root = temp_dir("discover-home");
        let project = root.join("project");
        fs::create_dir_all(project.join(".git")).expect("git");
        let saved = ["CLAW_CONFIG_HOME", "HOME"].map(|key| (key, std::env::var_os(key)));
        std::env::set_var("HOME", root.join("home"));
        for (config_home, expected) in [
            (PathBuf::from(".claw"), "not an absolute path"),
            (project.join(".claw"), "lies inside"),
            (project.join("nested").join("cfg"), "lies inside"),
        ] {
            std::env::set_var("CLAW_CONFIG_HOME", &config_home);
            let error = CronStore::discover(&project)
                .expect_err("the config home must be private")
                .to_string();
            assert!(
                error.contains(expected),
                "{}: {error}",
                config_home.display()
            );
        }
        std::env::set_var("CLAW_CONFIG_HOME", root.join("home").join(".claw"));
        assert!(CronStore::discover(&project).is_ok());
        // Working in the home directory itself keeps using its `.claw`.
        std::env::remove_var("CLAW_CONFIG_HOME");
        std::env::set_var("HOME", &project);
        assert!(CronStore::discover(&project).is_ok());
        for (key, value) in saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    // ── locking and runs ────────────────────────────────────

    #[test]
    fn run_lock_excludes_a_second_holder_until_released() {
        let root = temp_dir("lock");
        let store = store_in(&root);
        let first = store.try_lock_run("cron_a").expect("lock").expect("free");
        assert!(
            store.try_lock_run("cron_a").expect("lock").is_none(),
            "held"
        );
        assert!(store.is_running("cron_a"));
        assert!(
            store.try_lock_run("cron_b").expect("lock").is_some(),
            "per entry"
        );
        drop(first);
        assert!(!store.is_running("cron_a"));
        assert!(store.try_lock_run("cron_a").expect("lock").is_some());
        assert!(matches!(
            store.try_lock_run("../escape"),
            Err(CronStoreError::Invalid(_))
        ));
        // Locks live with the state in the config home, never in the project, where a
        // repository could plant symlinks for them to follow.
        assert!(!root.join("project").join(".claw").exists());
        let lock_dir = store.state_path().with_file_name("runs");
        assert_eq!(file_names(&lock_dir), ["cron_a.lock", "cron_b.lock"]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn entries_locked_by_another_run_are_skipped_without_being_claimed() {
        let root = temp_dir("busy");
        let store = store_in(&root);
        let created = store
            .create_at(new_job("* * * * *", "minutely"), 0)
            .expect("create");
        let _held = store
            .try_lock_run(&created.job.cron_id)
            .expect("lock")
            .expect("free");
        let mut runner = |_: &CronJob, _: PermissionMode| -> Result<String, String> {
            panic!("a locked entry must not run")
        };
        let reports = store.run_due(POLICY, &mut runner).expect("run due");
        assert_eq!(reports[0].outcome, CronDueOutcome::Busy);
        assert_eq!(
            store
                .get(&created.job.cron_id)
                .expect("entry")
                .state
                .last_run,
            None
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn concurrent_run_due_passes_never_run_the_same_entry_twice() {
        let root = temp_dir("concurrent");
        let store = store_in(&root);
        store
            .create_at(new_job("* * * * *", "minutely"), 0)
            .expect("create");
        let runs = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(4));
        // One fixed time for every pass: with the wall clock, a pass that a loaded machine
        // starts after the first one finished could land in the next minute's slot.
        let now = ts("2026-05-04T08:30:00Z");
        let handles = (0..4)
            .map(|_| {
                let store = store.clone();
                let runs = Arc::clone(&runs);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let mut runner = |_: &CronJob, _: PermissionMode| {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(300));
                        Ok(String::new())
                    };
                    store
                        .run_due_with_clock(POLICY, &mut || now, &mut runner)
                        .expect("run due")
                })
            })
            .collect::<Vec<_>>();
        let outcomes = handles
            .into_iter()
            .map(|handle| handle.join().expect("thread").remove(0).outcome)
            .collect::<Vec<_>>();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "{outcomes:?}");
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, CronDueOutcome::Ran { .. }))
                .count(),
            1
        );
        // A pass that a loaded machine starts only after the run finished sees it as not due.
        assert!(outcomes.iter().all(|outcome| matches!(
            outcome,
            CronDueOutcome::Ran { .. }
                | CronDueOutcome::Busy
                | CronDueOutcome::AlreadyHandled
                | CronDueOutcome::NotDue { .. }
        )));
        assert_eq!(store.list().expect("list")[0].state.run_count, 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn entries_run_or_edited_meanwhile_by_another_process_are_not_run() {
        let root = temp_dir("rechecked");
        let store = store_in(&root);
        let first = store
            .create_at(new_job("* * * * *", "first"), 0)
            .expect("first");
        let second = store
            .create_at(new_job("* * * * *", "second"), 1)
            .expect("second");
        let third = store
            .create_at(new_job("* * * * *", "third"), 2)
            .expect("third");
        let now = ts("2026-05-04T08:30:00Z");
        let mut ran = Vec::new();
        let other_process = store.clone();
        let (second_id, third_id) = (second.job.cron_id.clone(), third.job.cron_id.clone());
        let mut runner = |job: &CronJob, _: PermissionMode| {
            ran.push(job.cron_id.clone());
            // While the first entry runs, another `run-due` runs (and records) the second,
            // and a `git pull` rewrites the third's prompt.
            other_process
                .update(|file, state| {
                    state.entries.get_mut(&second_id).expect("state").last_run = Some(now);
                    if let Some(entry) = file.entries.iter_mut().find(|e| e.cron_id == third_id) {
                        entry.prompt = "something else entirely".to_string();
                    }
                    Ok(())
                })
                .expect("other process");
            Ok(String::new())
        };
        let reports = store
            .run_due_with_clock(POLICY, &mut || now, &mut runner)
            .expect("run due");
        assert_eq!(ran, vec![first.job.cron_id]);
        assert_eq!(reports[1].entry.job.cron_id, second.job.cron_id);
        assert_eq!(reports[1].outcome, CronDueOutcome::AlreadyHandled);
        assert_eq!(reports[2].entry.job.cron_id, third.job.cron_id);
        assert_eq!(reports[2].outcome, CronDueOutcome::AlreadyHandled);
        let _ = fs::remove_dir_all(root);
    }

    /// A `git pull` with conflicts during the first entry's turn leaves `crons.json`
    /// unparsable. The finished run is still recorded and reported, and the next entry is
    /// reported as not run instead of failing the whole pass.
    #[test]
    fn a_store_that_breaks_during_a_run_keeps_the_result_and_the_other_reports() {
        let root = temp_dir("broken-meanwhile");
        let store = store_in(&root);
        let first = store
            .create_at(new_job("* * * * *", "first"), 0)
            .expect("first");
        let second = store
            .create_at(new_job("* * * * *", "second"), 1)
            .expect("second");
        let now = ts("2026-05-04T08:30:00Z");
        let path = store.path();
        let mut runner = |_: &CronJob, _: PermissionMode| {
            fs::write(&path, "<<<<<<< HEAD\n{\"version\": 1").expect("conflicted file");
            Ok("first answer".to_string())
        };
        let reports = store
            .run_due_with_clock(POLICY, &mut || now, &mut runner)
            .expect("the pass still reports");
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].entry.job.cron_id, first.job.cron_id);
        let CronDueOutcome::Ran {
            status, message, ..
        } = &reports[0].outcome
        else {
            panic!("{:?}", reports[0].outcome);
        };
        assert_eq!(*status, CronRunStatus::Ok);
        assert_eq!(message.as_deref(), Some("first answer"));
        assert_eq!(reports[1].entry.job.cron_id, second.job.cron_id);
        assert!(
            matches!(&reports[1].outcome, CronDueOutcome::StoreError(error) if error.contains("is corrupt")),
            "{:?}",
            reports[1].outcome
        );
        let state = store.load_state().expect("state");
        let recorded = &state.entries[&first.job.cron_id];
        assert_eq!(recorded.last_status, Some(CronRunStatus::Ok));
        assert_eq!(recorded.run_count, 1);
        assert_eq!(state.entries[&second.job.cron_id].run_count, 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn run_due_records_status_errors_and_durations() {
        let root = temp_dir("record");
        let store = store_in(&root);
        let ok = store
            .create_at(
                NewCronJob {
                    permission_mode: Some(CronPermission::ReadOnly),
                    ..new_job("@daily", "works")
                },
                0,
            )
            .expect("ok entry");
        let failing = store
            .create_at(new_job("@daily", "fails"), 1)
            .expect("failing entry");
        let later = store
            .create_at(new_job("@daily", "not yet"), ts("2026-05-04T00:00:30Z"))
            .expect("later entry");
        let mut shipped = definition("* * * * *", 3);
        shipped.cron_id = "shipped".to_string();
        add_unapproved(&store, shipped);
        let now = ts("2026-05-04T08:30:00Z");
        let mut modes = Vec::new();
        let mut runner = |job: &CronJob, mode: PermissionMode| {
            assert_ne!(job.cron_id, "shipped", "unapproved entries never run");
            modes.push(mode);
            if job.prompt == "fails" {
                Err(format!("  API returned 400 {}  ", "x".repeat(3_000)))
            } else {
                Ok("all green".to_string())
            }
        };
        let reports = store
            .run_due_with_clock(POLICY, &mut || now, &mut runner)
            .expect("run due");
        assert_eq!(
            modes,
            [PermissionMode::ReadOnly, PermissionMode::WorkspaceWrite]
        );
        assert!(matches!(
            &reports[0].outcome,
            CronDueOutcome::Ran { status: CronRunStatus::Ok, message: Some(message), started_at, .. }
                if message == "all green" && *started_at == now
        ));
        assert!(matches!(
            &reports[1].outcome,
            CronDueOutcome::Ran { status: CronRunStatus::Error, error: Some(error), .. }
                if error.starts_with("API returned 400")
        ));
        assert_eq!(
            reports[2].outcome,
            CronDueOutcome::Unapproved { changed: false }
        );
        assert!(matches!(reports[3].outcome, CronDueOutcome::NotDue { .. }));

        let ok = store.get(&ok.job.cron_id).expect("ok").state;
        assert_eq!(ok.last_run, Some(now));
        assert_eq!(ok.last_status, Some(CronRunStatus::Ok));
        assert_eq!(ok.last_error, None);
        assert_eq!(ok.run_count, 1);
        assert!(ok.last_duration_ms.is_some());
        let failing = store.get(&failing.job.cron_id).expect("failing").state;
        assert_eq!(failing.last_status, Some(CronRunStatus::Error));
        assert_eq!(failing.run_count, 1);
        let error = failing.last_error.expect("error recorded");
        assert!(error.starts_with("API returned 400"));
        assert_eq!(error.chars().count(), super::MAX_RECORDED_ERROR_CHARS);
        assert_eq!(
            store.get(&later.job.cron_id).expect("later").state.last_run,
            None
        );
        assert_eq!(
            store.get("shipped").expect("shipped").state,
            CronRunState::default(),
            "nothing is recorded for an unapproved entry"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dry_run_plans_without_running_or_writing() {
        let root = temp_dir("dry-run");
        let store = store_in(&root);
        store
            .create_at(
                NewCronJob {
                    permission_mode: Some(CronPermission::DangerFullAccess),
                    ..new_job("@hourly", "due")
                },
                0,
            )
            .expect("due entry");
        store
            .create_at(new_job("@hourly", "skewed"), ts("2030-01-01T00:00:00Z"))
            .expect("skewed entry");
        let mut shipped = definition("@hourly", ts("2030-01-02T00:00:00Z"));
        shipped.cron_id = "shipped".to_string();
        add_unapproved(&store, shipped);
        let before = fs::read(store.path()).expect("read");
        let state_before = fs::read(store.state_path()).expect("read state");
        let now = ts("2026-05-04T08:30:00Z");
        let reports = store.plan_due(now, POLICY).expect("plan");
        assert_eq!(
            reports[0].outcome,
            CronDueOutcome::WouldRun {
                since: ts("1970-01-01T01:00:00Z"),
                permission_mode: PermissionMode::WorkspaceWrite
            }
        );
        assert!(matches!(
            reports[1].outcome,
            CronDueOutcome::NotDue {
                clock_skew: true,
                ..
            }
        ));
        assert_eq!(
            reports[2].outcome,
            CronDueOutcome::Unapproved { changed: false }
        );
        assert_eq!(fs::read(store.path()).expect("read"), before, "untouched");
        assert_eq!(
            fs::read(store.state_path()).expect("read state"),
            state_before,
            "state untouched"
        );
        assert!(!store.state_path().with_file_name("runs").exists());
        let _ = fs::remove_dir_all(root);
    }
}
