//! Opt-in local session telemetry: decides whether it is on, records each session to
//! `<config home>/telemetry/<session-id>.jsonl` and renders `/telemetry`.
//!
//! What reaches the file is decided by [`telemetry::FileTelemetrySink`], which writes only an
//! allowlist of metadata fields; this module only says when to record and for which session.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use runtime::{ConfigLoader, TelemetryConfig};
use serde_json::{Map, Value};
use telemetry::{
    sanitize_session_id, FileSinkLimits, FileTelemetrySink, SessionTracer, TelemetryWarning,
};

/// `1`/`true`/`yes`/`on` turns telemetry on, `0`/`false`/`no`/`off` turns it off, whatever the
/// settings say; other values are ignored.
pub(crate) const TELEMETRY_ENV: &str = "CLAW_TELEMETRY";
/// Any value but `0`/`false`/`no`/`off` (or empty) turns telemetry off, whatever else says.
pub(crate) const DISABLE_TELEMETRY_ENV: &str = "CLAW_DISABLE_TELEMETRY";
const TELEMETRY_DIR: &str = "telemetry";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TelemetryDecision {
    pub(crate) enabled: bool,
    /// Why, for `/telemetry`.
    pub(crate) reason: String,
    /// Workspace settings files that tried to turn telemetry on (see [`TelemetryConfig`]).
    pub(crate) ignored_workspace_enables: Vec<PathBuf>,
}

/// Off by default; the user settings can turn it on; `CLAW_TELEMETRY` overrides the settings and
/// `CLAW_DISABLE_TELEMETRY` overrides everything. `settings` is the loaded telemetry settings, or
/// the error that kept them from loading: then telemetry stays off unless the environment says
/// otherwise, and the reason says why.
pub(crate) fn decide(
    settings: Result<&TelemetryConfig, &str>,
    telemetry_env: Option<&str>,
    disable_env: Option<&str>,
) -> TelemetryDecision {
    let decision = |enabled: bool, reason: String| TelemetryDecision {
        enabled,
        reason,
        ignored_workspace_enables: settings
            .map(|settings| settings.ignored_workspace_enables().to_vec())
            .unwrap_or_default(),
    };
    if disable_env
        .is_some_and(|value| !value.trim().is_empty() && parse_switch(value) != Some(false))
    {
        return decision(
            false,
            format!("{DISABLE_TELEMETRY_ENV} is set (always wins)"),
        );
    }
    match telemetry_env.and_then(parse_switch) {
        Some(true) => return decision(true, format!("{TELEMETRY_ENV} turns it on")),
        Some(false) => return decision(false, format!("{TELEMETRY_ENV} turns it off")),
        None => {}
    }
    let settings = match settings {
        Ok(settings) => settings,
        Err(error) => {
            return decision(
                false,
                format!("the settings failed to load, so it stays off: {error}"),
            )
        }
    };
    match (settings.enabled(), settings.source()) {
        (Some(enabled), Some(source)) => decision(
            enabled,
            format!("telemetry.enabled = {enabled} in {}", source.display()),
        ),
        _ => decision(false, "off by default (opt-in)".to_string()),
    }
}

/// [`decide`] with the process environment.
pub(crate) fn decide_from_env(settings: Result<&TelemetryConfig, &str>) -> TelemetryDecision {
    let read = |name: &str| env::var_os(name).map(|value| value.to_string_lossy().into_owned());
    decide(
        settings,
        read(TELEMETRY_ENV).as_deref(),
        read(DISABLE_TELEMETRY_ENV).as_deref(),
    )
}

fn parse_switch(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(crate) fn telemetry_dir(config_home: &Path) -> PathBuf {
    config_home.join(TELEMETRY_DIR)
}

pub(crate) fn session_telemetry_path(config_home: &Path, session_id: &str) -> PathBuf {
    telemetry_dir(config_home).join(format!("{}.jsonl", sanitize_session_id(session_id)))
}

struct ActiveSession {
    session_id: String,
    tracer: SessionTracer,
    sink: Arc<FileTelemetrySink>,
    started: Instant,
    turns: u64,
}

/// The telemetry of one CLI process. At most one session is recorded at a time; switching to
/// another session ends the previous one (`session_ended`), and so does dropping this.
pub(crate) struct SessionTelemetry {
    decision: TelemetryDecision,
    config_home: PathBuf,
    limits: FileSinkLimits,
    warning: TelemetryWarning,
    active: Option<ActiveSession>,
}

impl SessionTelemetry {
    pub(crate) fn new(
        decision: TelemetryDecision,
        config_home: PathBuf,
        limits: FileSinkLimits,
        warning: TelemetryWarning,
    ) -> Self {
        Self {
            decision,
            config_home,
            limits,
            warning,
            active: None,
        }
    }

    /// Decides from the settings of the current directory and the environment.
    pub(crate) fn from_environment() -> Self {
        let loader = current_loader();
        Self::new(
            current_decision(&loader),
            loader.config_home().to_path_buf(),
            FileSinkLimits::default(),
            Arc::new(|message: &str| eprintln!("warning: {message}")),
        )
    }

    /// Re-reads the settings and the environment, so edits apply from the next turn on, like
    /// other settings. Turning telemetry off ends the session being recorded.
    pub(crate) fn refresh_from_environment(&mut self) {
        let loader = current_loader();
        self.config_home = loader.config_home().to_path_buf();
        self.set_decision(current_decision(&loader));
    }

    pub(crate) fn set_decision(&mut self, decision: TelemetryDecision) {
        if !decision.enabled {
            self.end_session();
        }
        self.decision = decision;
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.decision.enabled
    }

    /// Starts recording `session_id`, ending the session recorded before. Does nothing when
    /// telemetry is off or `session_id` is already being recorded.
    ///
    /// Each recording appends to the session's file and starts with `session_started`; its
    /// `sequence` numbers start at 0. A session recorded again later (resumed, or telemetry
    /// turned off and on) therefore holds several recordings, each numbered from 0, in file
    /// order.
    pub(crate) fn start_session(&mut self, session_id: &str, model: &str, message_count: usize) {
        if !self.decision.enabled {
            return;
        }
        let session_id = sanitize_session_id(session_id);
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.session_id == session_id)
        {
            return;
        }
        self.end_session();
        let sink = Arc::new(FileTelemetrySink::with_options(
            session_telemetry_path(&self.config_home, &session_id),
            self.limits,
            Arc::clone(&self.warning),
        ));
        let tracer = SessionTracer::new(session_id.clone(), sink.clone());
        let mut attributes = Map::new();
        attributes.insert("model".to_string(), Value::from(model));
        attributes.insert(
            "cli_version".to_string(),
            Value::from(env!("CARGO_PKG_VERSION")),
        );
        attributes.insert(
            "message_count".to_string(),
            Value::from(u64::try_from(message_count).unwrap_or(u64::MAX)),
        );
        tracer.record("session_started", attributes);
        self.active = Some(ActiveSession {
            session_id,
            tracer,
            sink,
            started: Instant::now(),
            turns: 0,
        });
    }

    /// The tracer for the next turn of `session_id`, or `None` while telemetry is off.
    pub(crate) fn tracer_for_turn(
        &mut self,
        session_id: &str,
        model: &str,
        message_count: usize,
    ) -> Option<SessionTracer> {
        self.start_session(session_id, model, message_count);
        let active = self.active.as_mut()?;
        active.turns += 1;
        Some(active.tracer.clone())
    }

    /// A `/compact` that removed `removed_message_count` messages.
    pub(crate) fn record_manual_compaction(&self, removed_message_count: usize) {
        let Some(active) = &self.active else {
            return;
        };
        let mut attributes = Map::new();
        attributes.insert("trigger".to_string(), Value::from("manual"));
        attributes.insert(
            "removed_message_count".to_string(),
            Value::from(u64::try_from(removed_message_count).unwrap_or(u64::MAX)),
        );
        active.tracer.record("session_compacted", attributes);
    }

    /// Records `session_ended` for the session being recorded, if any. Its file is complete once
    /// the last runtime that still holds its tracer is dropped too.
    pub(crate) fn end_session(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        let mut attributes = Map::new();
        attributes.insert(
            "duration_ms".to_string(),
            Value::from(u64::try_from(active.started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        );
        attributes.insert("turns".to_string(), Value::from(active.turns));
        active.tracer.record("session_ended", attributes);
    }

    #[cfg(test)]
    pub(crate) fn flush(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.sink.flush(std::time::Duration::from_secs(5)))
    }

    /// The `/telemetry` report; `session_id` is the session it is shown for, if any.
    pub(crate) fn render_report(&self, session_id: Option<&str>) -> String {
        let directory = telemetry_dir(&self.config_home);
        let settings_file = self.config_home.join("settings.json");
        let mut lines = vec![
            "Telemetry".to_string(),
            format!(
                "  Status           {}",
                if self.decision.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            format!("  Reason           {}", self.decision.reason),
            format!("  Directory        {}", directory.display()),
        ];
        match session_id {
            Some(session_id) => {
                let path = session_telemetry_path(&self.config_home, session_id);
                let state = match fs::metadata(&path) {
                    Ok(metadata) => format!("{} bytes", metadata.len()),
                    Err(_) => "not written".to_string(),
                };
                lines.push(format!("  Session file     {} ({state})", path.display()));
            }
            None => lines.push(format!(
                "  Session file     {}/<session-id>.jsonl (one file per session)",
                directory.display()
            )),
        }
        lines.push(format!(
            "  Rotation         at {} bytes, keeps {} older files (<file>.1 is the newest)",
            self.limits.max_file_bytes, self.limits.max_rotated_files
        ));
        if let Some(dropped) = self
            .active
            .as_ref()
            .map(|active| active.sink.dropped_events())
            .filter(|dropped| *dropped > 0)
        {
            lines.push(format!(
                "  Dropped events   {dropped} (the writer fell behind)"
            ));
        }
        for ignored in &self.decision.ignored_workspace_enables {
            lines.push(format!(
                "  Ignored          {} turns it on; only your user settings can",
                ignored.display()
            ));
        }
        lines.push(
            "  Records          session start/end, turn timings, tool names with durations and outcomes, token usage, compactions, error kinds"
                .to_string(),
        );
        lines.push(
            "  Never records    prompts, assistant text, tool inputs or outputs, file contents, error messages, secrets, environment values"
                .to_string(),
        );
        lines.push(format!(
            "  Enable           \"telemetry\": {{\"enabled\": true}} in {}, or {TELEMETRY_ENV}=1",
            settings_file.display()
        ));
        lines.push(format!(
            "  Disable          {DISABLE_TELEMETRY_ENV}=1 always turns it off"
        ));
        lines.join("\n")
    }
}

impl Drop for SessionTelemetry {
    fn drop(&mut self) {
        self.end_session();
    }
}

fn current_loader() -> ConfigLoader {
    ConfigLoader::default_for(env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Settings that fail to load keep telemetry off (unless the environment turns it on) and the
/// report shows the error; the turn reports it too. A config home that is not private keeps it
/// off whatever turns it on (see [`keep_off_without_private_config_home`]).
fn current_decision(loader: &ConfigLoader) -> TelemetryDecision {
    let decision = match loader.load() {
        Ok(config) => decide_from_env(Ok(config.telemetry())),
        Err(error) => decide_from_env(Err(&error.to_string())),
    };
    let workspace = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    keep_off_without_private_config_home(
        decision,
        runtime::config_home_problem(loader.config_home(), &workspace),
    )
}

/// The telemetry files go to the config home, so telemetry stays off when it is relative or
/// inside the workspace (`problem`, from [`runtime::config_home_problem`]): a repository could
/// then decide where they are written, and the files would land in the working tree.
pub(crate) fn keep_off_without_private_config_home(
    decision: TelemetryDecision,
    problem: Option<String>,
) -> TelemetryDecision {
    match problem {
        Some(problem) if decision.enabled => TelemetryDecision {
            enabled: false,
            reason: format!("{}, but it stays off: {problem}", decision.reason),
            ..decision
        },
        _ => decision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn temp_home(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "claw-session-telemetry-{label}-{}-{nanos}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn enabled() -> TelemetryDecision {
        TelemetryDecision {
            enabled: true,
            reason: "test".to_string(),
            ignored_workspace_enables: Vec::new(),
        }
    }

    fn disabled() -> TelemetryDecision {
        TelemetryDecision {
            enabled: false,
            reason: "off by default (opt-in)".to_string(),
            ignored_workspace_enables: Vec::new(),
        }
    }

    fn telemetry(decision: TelemetryDecision, home: &Path) -> SessionTelemetry {
        SessionTelemetry::new(
            decision,
            home.to_path_buf(),
            FileSinkLimits::default(),
            Arc::new(|message: &str| panic!("unexpected telemetry warning: {message}")),
        )
    }

    fn records(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON line"))
            .collect()
    }

    fn names(records: &[Value]) -> Vec<&str> {
        records
            .iter()
            .map(|record| record["name"].as_str().expect("name"))
            .collect()
    }

    fn settings_with(home: &Path, file: &str, contents: &str) -> TelemetryConfig {
        let cwd = home.join("project");
        fs::create_dir_all(cwd.join(".claw")).expect("project dir");
        let config_home = home.join("config");
        fs::create_dir_all(&config_home).expect("config home");
        let path = match file {
            "user" => config_home.join("settings.json"),
            "project" => cwd.join(".claw.json"),
            "local" => cwd.join(".claw").join("settings.local.json"),
            other => panic!("unknown settings file {other}"),
        };
        fs::write(&path, contents).expect("settings");
        let loaded = ConfigLoader::new(&cwd, &config_home)
            .load()
            .expect("settings load")
            .telemetry()
            .clone();
        fs::remove_file(path).expect("remove settings");
        loaded
    }

    #[test]
    fn telemetry_is_opt_in_and_the_disable_switch_always_wins() {
        let none = TelemetryConfig::default();
        let home = temp_home("decide");
        let on = settings_with(&home, "user", r#"{"telemetry": {"enabled": true}}"#);
        let off = settings_with(&home, "user", r#"{"telemetry": {"enabled": false}}"#);
        let project_on = settings_with(&home, "project", r#"{"telemetry": {"enabled": true}}"#);
        let local_on = settings_with(&home, "local", r#"{"telemetry": {"enabled": true}}"#);
        let _ = fs::remove_dir_all(&home);

        assert!(!decide(Ok(&none), None, None).enabled);
        assert_eq!(
            decide(Ok(&none), None, None).reason,
            "off by default (opt-in)"
        );
        assert!(decide(Ok(&on), None, None).enabled);
        assert!(decide(Ok(&on), None, None).reason.contains("settings.json"));
        assert!(!decide(Ok(&off), None, None).enabled);
        // CLAW_TELEMETRY overrides the settings both ways; unknown values are ignored.
        assert!(decide(Ok(&none), Some("1"), None).enabled);
        assert!(decide(Ok(&off), Some("true"), None).enabled);
        assert!(!decide(Ok(&on), Some("0"), None).enabled);
        assert!(decide(Ok(&on), Some("maybe"), None).enabled);
        assert!(!decide(Ok(&none), Some("maybe"), None).enabled);
        // CLAW_DISABLE_TELEMETRY beats everything, unless it is explicitly false or empty.
        for value in ["1", "true", "anything"] {
            let decision = decide(Ok(&on), Some("1"), Some(value));
            assert!(!decision.enabled, "{value}");
            assert!(decision.reason.contains(DISABLE_TELEMETRY_ENV));
        }
        assert!(decide(Ok(&on), None, Some("0")).enabled);
        assert!(decide(Ok(&on), None, Some("")).enabled);
        // No workspace file can opt the user in, the local one included, and the report says so.
        for workspace_on in [&project_on, &local_on] {
            let decision = decide(Ok(workspace_on), None, None);
            assert!(!decision.enabled);
            assert_eq!(decision.reason, "off by default (opt-in)");
            assert_eq!(decision.ignored_workspace_enables.len(), 1);
        }
        // Settings that fail to load keep it off, and the reason carries the error.
        let broken = decide(
            Err("settings.json: sandbox: expected an object"),
            None,
            None,
        );
        assert!(!broken.enabled);
        assert_eq!(
            broken.reason,
            "the settings failed to load, so it stays off: settings.json: sandbox: expected an object"
        );
        assert!(decide(Err("broken"), Some("1"), None).enabled);
        assert!(!decide(Err("broken"), Some("1"), Some("1")).enabled);
    }

    #[test]
    fn disabled_telemetry_writes_nothing() {
        let home = temp_home("disabled");
        let mut telemetry = telemetry(disabled(), &home);

        telemetry.start_session("session-off", "claude-sonnet-4-6", 0);
        assert!(telemetry
            .tracer_for_turn("session-off", "claude-sonnet-4-6", 0)
            .is_none());
        telemetry.record_manual_compaction(3);
        drop(telemetry);

        assert!(!telemetry_dir(&home).exists());
    }

    #[test]
    fn records_session_start_turns_compactions_and_end_in_the_session_file() {
        let home = temp_home("session");
        let mut telemetry = telemetry(enabled(), &home);

        telemetry.start_session("session-a", "claude-sonnet-4-6", 4);
        let tracer = telemetry
            .tracer_for_turn("session-a", "claude-sonnet-4-6", 4)
            .expect("telemetry is on");
        tracer.record("turn_started", Map::new());
        telemetry.record_manual_compaction(3);
        drop(tracer);
        drop(telemetry);

        let path = session_telemetry_path(&home, "session-a");
        assert_eq!(path, home.join("telemetry").join("session-a.jsonl"));
        let records = records(&path);
        assert_eq!(
            names(&records),
            [
                "session_started",
                "turn_started",
                "session_compacted",
                "session_ended"
            ]
        );
        assert_eq!(records[0]["attributes"]["model"], "claude-sonnet-4-6");
        assert_eq!(
            records[0]["attributes"]["cli_version"],
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(records[0]["attributes"]["message_count"], 4);
        assert_eq!(records[2]["attributes"]["trigger"], "manual");
        assert_eq!(records[2]["attributes"]["removed_message_count"], 3);
        assert_eq!(records[3]["attributes"]["turns"], 1);
        assert!(records[3]["attributes"]["duration_ms"].is_u64());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn switching_sessions_ends_the_previous_one() {
        let home = temp_home("switch");
        let mut telemetry = telemetry(enabled(), &home);

        telemetry.start_session("session-old", "model", 0);
        // Asking again for the same session keeps it (no second start).
        telemetry.start_session("session-old", "model", 0);
        let _ = telemetry.tracer_for_turn("session-new", "model", 2);
        assert!(telemetry.flush());

        let old = records(&session_telemetry_path(&home, "session-old"));
        assert_eq!(names(&old), ["session_started", "session_ended"]);
        assert_eq!(old[1]["attributes"]["turns"], 0);
        let new = records(&session_telemetry_path(&home, "session-new"));
        assert_eq!(names(&new), ["session_started"]);
        drop(telemetry);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn turning_telemetry_off_ends_the_recorded_session() {
        let home = temp_home("turn-off");
        let mut telemetry = telemetry(enabled(), &home);
        telemetry.start_session("session-x", "model", 0);

        telemetry.set_decision(disabled());
        assert!(!telemetry.is_enabled());
        assert!(telemetry.tracer_for_turn("session-x", "model", 0).is_none());
        drop(telemetry);

        let records = records(&session_telemetry_path(&home, "session-x"));
        assert_eq!(names(&records), ["session_started", "session_ended"]);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn session_ids_cannot_escape_the_telemetry_directory() {
        let home = temp_home("escape");
        assert_eq!(
            session_telemetry_path(&home, "../../.ssh/authorized_keys"),
            home.join("telemetry")
                .join("_._.._.ssh_authorized_keys.jsonl")
        );
    }

    #[test]
    fn report_shows_status_reason_and_file() {
        let home = temp_home("report");
        let mut telemetry = telemetry(enabled(), &home);
        telemetry.start_session("session-r", "model", 0);
        assert!(telemetry.flush());

        let report = telemetry.render_report(Some("session-r"));
        assert!(report.starts_with("Telemetry\n  Status           enabled"));
        assert!(report.contains("  Reason           test"));
        assert!(report.contains(&format!(
            "  Directory        {}",
            home.join("telemetry").display()
        )));
        assert!(report.contains(&format!(
            "  Session file     {} (",
            home.join("telemetry").join("session-r.jsonl").display()
        )));
        assert!(report.contains(" bytes)"), "{report}");
        assert!(report.contains("Never records    prompts"));
        assert!(report.contains("CLAW_DISABLE_TELEMETRY=1 always turns it off"));
        drop(telemetry);

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let mut off = SessionTelemetry::new(
            TelemetryDecision {
                ignored_workspace_enables: vec![PathBuf::from("/repo/.claw/settings.local.json")],
                ..disabled()
            },
            home.clone(),
            FileSinkLimits::default(),
            Arc::new(move |message: &str| {
                warnings.lock().expect("lock").push(message.to_string());
            }),
        );
        off.start_session("session-q", "model", 0);
        let report = off.render_report(None);
        assert!(report.contains("  Status           disabled"));
        assert!(report.contains("  Reason           off by default (opt-in)"));
        assert!(report.contains("/<session-id>.jsonl (one file per session)"));
        assert!(report.contains(
            "  Ignored          /repo/.claw/settings.local.json turns it on; only your user settings can"
        ));
        assert!(report.contains("\"telemetry\": {\"enabled\": true}"));
        let _ = fs::remove_dir_all(&home);
    }
}
