mod hooks;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use hooks::{HookEvent, HookRunResult, HookRunner};

const EXTERNAL_MARKETPLACE: &str = "external";
const BUILTIN_MARKETPLACE: &str = "builtin";
const BUNDLED_MARKETPLACE: &str = "bundled";
const SETTINGS_FILE_NAME: &str = "settings.json";
const REGISTRY_FILE_NAME: &str = "installed.json";
const MANIFEST_FILE_NAME: &str = "plugin.json";
const MANIFEST_RELATIVE_PATH: &str = ".claude-plugin/plugin.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginKind {
    Builtin,
    Bundled,
    External,
}

impl Display for PluginKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Builtin => write!(f, "builtin"),
            Self::Bundled => write!(f, "bundled"),
            Self::External => write!(f, "external"),
        }
    }
}

impl PluginKind {
    #[must_use]
    fn marketplace(self) -> &'static str {
        match self {
            Self::Builtin => BUILTIN_MARKETPLACE,
            Self::Bundled => BUNDLED_MARKETPLACE,
            Self::External => EXTERNAL_MARKETPLACE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMetadata {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub kind: PluginKind,
    pub source: String,
    pub default_enabled: bool,
    pub root: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHooks {
    #[serde(rename = "PreToolUse", default)]
    pub pre_tool_use: Vec<String>,
    #[serde(rename = "PostToolUse", default)]
    pub post_tool_use: Vec<String>,
    #[serde(rename = "PostToolUseFailure", default)]
    pub post_tool_use_failure: Vec<String>,
}

impl PluginHooks {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pre_tool_use.is_empty()
            && self.post_tool_use.is_empty()
            && self.post_tool_use_failure.is_empty()
    }

    #[must_use]
    pub fn merged_with(&self, other: &Self) -> Self {
        let mut merged = self.clone();
        merged
            .pre_tool_use
            .extend(other.pre_tool_use.iter().cloned());
        merged
            .post_tool_use
            .extend(other.post_tool_use.iter().cloned());
        merged
            .post_tool_use_failure
            .extend(other.post_tool_use_failure.iter().cloned());
        merged
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLifecycle {
    #[serde(rename = "Init", default)]
    pub init: Vec<String>,
    #[serde(rename = "Shutdown", default)]
    pub shutdown: Vec<String>,
}

impl PluginLifecycle {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.init.is_empty() && self.shutdown.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    pub permissions: Vec<PluginPermission>,
    #[serde(rename = "defaultEnabled", default)]
    pub default_enabled: bool,
    #[serde(default)]
    pub hooks: PluginHooks,
    #[serde(default)]
    pub lifecycle: PluginLifecycle,
    #[serde(default)]
    pub tools: Vec<PluginToolManifest>,
    /// Metadata only; see [`PluginCommandManifest`].
    #[serde(default)]
    pub commands: Vec<PluginCommandManifest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginPermission {
    Read,
    Write,
    Execute,
}

impl PluginPermission {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Execute => "execute",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "execute" => Some(Self::Execute),
            _ => None,
        }
    }
}

impl AsRef<str> for PluginPermission {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginToolManifest {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub required_permission: PluginToolPermission,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginToolPermission {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl PluginToolPermission {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "read-only" => Some(Self::ReadOnly),
            "workspace-write" => Some(Self::WorkspaceWrite),
            "danger-full-access" => Some(Self::DangerFullAccess),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginToolDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

/// A `commands` entry of a plugin manifest.
///
/// Commands are parsed and validated for shape only (non-empty `name`,
/// `description` and `command`, unique names). They are **not** loaded: no slash
/// command is registered for them and `command` is never executed, so the file it
/// names is not required to exist. Use `hooks`, `lifecycle` or `tools` for plugin
/// behaviour that should run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCommandManifest {
    pub name: String,
    pub description: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RawPluginManifest {
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(rename = "defaultEnabled", default)]
    pub default_enabled: bool,
    #[serde(default)]
    pub hooks: PluginHooks,
    #[serde(default)]
    pub lifecycle: PluginLifecycle,
    #[serde(default)]
    pub tools: Vec<RawPluginToolManifest>,
    #[serde(default)]
    pub commands: Vec<PluginCommandManifest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RawPluginToolManifest {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(
        rename = "requiredPermission",
        default = "default_tool_permission_label"
    )]
    pub required_permission: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginTool {
    plugin_id: String,
    plugin_name: String,
    definition: PluginToolDefinition,
    command: String,
    args: Vec<String>,
    required_permission: PluginToolPermission,
    root: Option<PathBuf>,
}

impl PluginTool {
    #[must_use]
    pub fn new(
        plugin_id: impl Into<String>,
        plugin_name: impl Into<String>,
        definition: PluginToolDefinition,
        command: impl Into<String>,
        args: Vec<String>,
        required_permission: PluginToolPermission,
        root: Option<PathBuf>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            plugin_name: plugin_name.into(),
            definition,
            command: command.into(),
            args,
            required_permission,
            root,
        }
    }

    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    #[must_use]
    pub fn definition(&self) -> &PluginToolDefinition {
        &self.definition
    }

    #[must_use]
    pub fn required_permission(&self) -> &str {
        self.required_permission.as_str()
    }

    pub fn execute(&self, input: &Value) -> Result<String, PluginError> {
        let input_json = input.to_string();
        let mut process = Command::new(&self.command);
        process
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("CLAWD_PLUGIN_ID", &self.plugin_id)
            .env("CLAWD_PLUGIN_NAME", &self.plugin_name)
            .env("CLAWD_TOOL_NAME", &self.definition.name);
        // Same contract as the hook runner: a single oversized environment entry makes
        // spawn fail with E2BIG, so large inputs go to stdin only and are flagged. The
        // 32 KiB cap (not the ~128 KiB kernel limit) leaves room for the rest of the
        // environment; tools that read only the env var must read stdin above it.
        if input_json.len() <= hooks::MAX_HOOK_ENV_PAYLOAD_BYTES {
            process.env("CLAWD_TOOL_INPUT", &input_json);
        } else {
            process.env("CLAWD_TOOL_INPUT_OMITTED", "1");
        }
        if let Some(root) = &self.root {
            process
                .current_dir(root)
                .env("CLAWD_PLUGIN_ROOT", root.display().to_string());
        }

        let mut child = process.spawn()?;
        // Feed stdin on a helper thread while `wait_with_output` drains stdout/stderr:
        // writing synchronously deadlocks once both pipes fill up, and a tool that exits
        // without reading its input would turn the resulting broken pipe into a failure.
        if let Some(mut stdin) = child.stdin.take() {
            let payload = input_json.into_bytes();
            std::thread::spawn(move || {
                use std::io::Write as _;
                let _ = stdin.write_all(&payload);
            });
        }

        let output = child.wait_with_output()?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(PluginError::CommandFailed(format!(
                "plugin tool `{}` from `{}` failed for `{}`: {}",
                self.definition.name,
                self.plugin_id,
                self.command,
                if stderr.is_empty() {
                    format!("exit status {}", output.status)
                } else {
                    stderr
                }
            )))
        }
    }
}

fn default_tool_permission_label() -> String {
    "danger-full-access".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PluginInstallSource {
    LocalPath { path: PathBuf },
    GitUrl { url: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPluginRecord {
    #[serde(default = "default_plugin_kind")]
    pub kind: PluginKind,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub install_path: PathBuf,
    pub source: PluginInstallSource,
    pub installed_at_unix_ms: u128,
    pub updated_at_unix_ms: u128,
    /// Keys this version does not know about, kept so rewrites do not drop them.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPluginRegistry {
    #[serde(default)]
    pub plugins: BTreeMap<String, InstalledPluginRecord>,
    /// Keys this version does not know about, kept so rewrites do not drop them.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_plugin_kind() -> PluginKind {
    PluginKind::External
}

#[derive(Debug, Clone, PartialEq)]
pub struct BuiltinPlugin {
    metadata: PluginMetadata,
    hooks: PluginHooks,
    lifecycle: PluginLifecycle,
    tools: Vec<PluginTool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BundledPlugin {
    metadata: PluginMetadata,
    hooks: PluginHooks,
    lifecycle: PluginLifecycle,
    tools: Vec<PluginTool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExternalPlugin {
    metadata: PluginMetadata,
    hooks: PluginHooks,
    lifecycle: PluginLifecycle,
    tools: Vec<PluginTool>,
}

pub trait Plugin {
    fn metadata(&self) -> &PluginMetadata;
    fn hooks(&self) -> &PluginHooks;
    fn lifecycle(&self) -> &PluginLifecycle;
    fn tools(&self) -> &[PluginTool];
    fn validate(&self) -> Result<(), PluginError>;
    fn initialize(&self) -> Result<(), PluginError>;
    fn shutdown(&self) -> Result<(), PluginError>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum PluginDefinition {
    Builtin(BuiltinPlugin),
    Bundled(BundledPlugin),
    External(ExternalPlugin),
}

impl Plugin for BuiltinPlugin {
    fn metadata(&self) -> &PluginMetadata {
        &self.metadata
    }

    fn hooks(&self) -> &PluginHooks {
        &self.hooks
    }

    fn lifecycle(&self) -> &PluginLifecycle {
        &self.lifecycle
    }

    fn tools(&self) -> &[PluginTool] {
        &self.tools
    }

    fn validate(&self) -> Result<(), PluginError> {
        Ok(())
    }

    fn initialize(&self) -> Result<(), PluginError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        Ok(())
    }
}

impl Plugin for BundledPlugin {
    fn metadata(&self) -> &PluginMetadata {
        &self.metadata
    }

    fn hooks(&self) -> &PluginHooks {
        &self.hooks
    }

    fn lifecycle(&self) -> &PluginLifecycle {
        &self.lifecycle
    }

    fn tools(&self) -> &[PluginTool] {
        &self.tools
    }

    fn validate(&self) -> Result<(), PluginError> {
        validate_hook_paths(self.metadata.root.as_deref(), &self.hooks)?;
        validate_lifecycle_paths(self.metadata.root.as_deref(), &self.lifecycle)?;
        validate_tool_paths(self.metadata.root.as_deref(), &self.tools)
    }

    fn initialize(&self) -> Result<(), PluginError> {
        run_lifecycle_commands(
            self.metadata(),
            self.lifecycle(),
            "init",
            &self.lifecycle.init,
        )
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        run_lifecycle_commands(
            self.metadata(),
            self.lifecycle(),
            "shutdown",
            &self.lifecycle.shutdown,
        )
    }
}

impl Plugin for ExternalPlugin {
    fn metadata(&self) -> &PluginMetadata {
        &self.metadata
    }

    fn hooks(&self) -> &PluginHooks {
        &self.hooks
    }

    fn lifecycle(&self) -> &PluginLifecycle {
        &self.lifecycle
    }

    fn tools(&self) -> &[PluginTool] {
        &self.tools
    }

    fn validate(&self) -> Result<(), PluginError> {
        validate_hook_paths(self.metadata.root.as_deref(), &self.hooks)?;
        validate_lifecycle_paths(self.metadata.root.as_deref(), &self.lifecycle)?;
        validate_tool_paths(self.metadata.root.as_deref(), &self.tools)
    }

    fn initialize(&self) -> Result<(), PluginError> {
        run_lifecycle_commands(
            self.metadata(),
            self.lifecycle(),
            "init",
            &self.lifecycle.init,
        )
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        run_lifecycle_commands(
            self.metadata(),
            self.lifecycle(),
            "shutdown",
            &self.lifecycle.shutdown,
        )
    }
}

impl Plugin for PluginDefinition {
    fn metadata(&self) -> &PluginMetadata {
        match self {
            Self::Builtin(plugin) => plugin.metadata(),
            Self::Bundled(plugin) => plugin.metadata(),
            Self::External(plugin) => plugin.metadata(),
        }
    }

    fn hooks(&self) -> &PluginHooks {
        match self {
            Self::Builtin(plugin) => plugin.hooks(),
            Self::Bundled(plugin) => plugin.hooks(),
            Self::External(plugin) => plugin.hooks(),
        }
    }

    fn lifecycle(&self) -> &PluginLifecycle {
        match self {
            Self::Builtin(plugin) => plugin.lifecycle(),
            Self::Bundled(plugin) => plugin.lifecycle(),
            Self::External(plugin) => plugin.lifecycle(),
        }
    }

    fn tools(&self) -> &[PluginTool] {
        match self {
            Self::Builtin(plugin) => plugin.tools(),
            Self::Bundled(plugin) => plugin.tools(),
            Self::External(plugin) => plugin.tools(),
        }
    }

    fn validate(&self) -> Result<(), PluginError> {
        match self {
            Self::Builtin(plugin) => plugin.validate(),
            Self::Bundled(plugin) => plugin.validate(),
            Self::External(plugin) => plugin.validate(),
        }
    }

    fn initialize(&self) -> Result<(), PluginError> {
        match self {
            Self::Builtin(plugin) => plugin.initialize(),
            Self::Bundled(plugin) => plugin.initialize(),
            Self::External(plugin) => plugin.initialize(),
        }
    }

    fn shutdown(&self) -> Result<(), PluginError> {
        match self {
            Self::Builtin(plugin) => plugin.shutdown(),
            Self::Bundled(plugin) => plugin.shutdown(),
            Self::External(plugin) => plugin.shutdown(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegisteredPlugin {
    definition: PluginDefinition,
    enabled: bool,
}

impl RegisteredPlugin {
    #[must_use]
    pub fn new(definition: PluginDefinition, enabled: bool) -> Self {
        Self {
            definition,
            enabled,
        }
    }

    #[must_use]
    pub fn metadata(&self) -> &PluginMetadata {
        self.definition.metadata()
    }

    #[must_use]
    pub fn hooks(&self) -> &PluginHooks {
        self.definition.hooks()
    }

    #[must_use]
    pub fn tools(&self) -> &[PluginTool] {
        self.definition.tools()
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn validate(&self) -> Result<(), PluginError> {
        self.definition.validate()
    }

    pub fn initialize(&self) -> Result<(), PluginError> {
        self.definition.initialize()
    }

    pub fn shutdown(&self) -> Result<(), PluginError> {
        self.definition.shutdown()
    }

    #[must_use]
    pub fn summary(&self) -> PluginSummary {
        PluginSummary {
            metadata: self.metadata().clone(),
            enabled: self.enabled,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSummary {
    pub metadata: PluginMetadata,
    pub enabled: bool,
}

#[derive(Debug)]
pub struct PluginLoadFailure {
    pub plugin_root: PathBuf,
    pub kind: PluginKind,
    pub source: String,
    error: Box<PluginError>,
    plugin_id: Option<String>,
    default_enabled: bool,
    enabled_but_inactive: bool,
}

impl PluginLoadFailure {
    /// The plugin id and `defaultEnabled` are read leniently from the manifest at
    /// `plugin_root` (if its `name` can still be read), so a broken plugin can be
    /// named in reports and disabled by id.
    #[must_use]
    pub fn new(plugin_root: PathBuf, kind: PluginKind, source: String, error: PluginError) -> Self {
        let (plugin_id, default_enabled) = read_manifest_identity(&plugin_root)
            .map_or((None, false), |(name, default_enabled)| {
                (Some(plugin_id(&name, kind.marketplace())), default_enabled)
            });
        Self {
            plugin_root,
            kind,
            source,
            error: Box::new(error),
            plugin_id,
            default_enabled,
            enabled_but_inactive: false,
        }
    }

    /// Uses the id recorded at install time, which is known even when the manifest
    /// can no longer be read.
    fn with_plugin_id(mut self, plugin_id: &str) -> Self {
        self.plugin_id = Some(plugin_id.to_string());
        self
    }

    #[must_use]
    pub fn error(&self) -> &PluginError {
        self.error.as_ref()
    }

    /// The id of the plugin that failed to load, when it could be determined.
    #[must_use]
    pub fn plugin_id(&self) -> Option<&str> {
        self.plugin_id.as_deref()
    }

    /// Whether the settings enable this plugin and no healthy copy of it loaded, i.e.
    /// its hooks (including any `PreToolUse` guard), tools and lifecycle commands are
    /// missing from the session instead of merely unused.
    #[must_use]
    pub fn is_enabled_but_inactive(&self) -> bool {
        self.enabled_but_inactive
    }
}

/// Reads `name` and `defaultEnabled` from a manifest that may otherwise be invalid.
fn read_manifest_identity(root: &Path) -> Option<(String, bool)> {
    let contents = fs::read_to_string(plugin_manifest_path(root).ok()?).ok()?;
    let manifest = serde_json::from_str::<Value>(&contents).ok()?;
    let name = manifest.get("name")?.as_str()?;
    if name.trim().is_empty() {
        return None;
    }
    let default_enabled = manifest
        .get("defaultEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some((name.to_string(), default_enabled))
}

impl Display for PluginLoadFailure {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to load {} plugin from `{}` (source: {}): {}",
            self.kind,
            self.plugin_root.display(),
            self.source,
            self.error()
        )
    }
}

#[derive(Debug)]
pub struct PluginRegistryReport {
    registry: PluginRegistry,
    failures: Vec<PluginLoadFailure>,
    external_directory_ids: BTreeSet<String>,
}

impl PluginRegistryReport {
    #[must_use]
    pub fn new(registry: PluginRegistry, failures: Vec<PluginLoadFailure>) -> Self {
        Self {
            registry,
            failures,
            external_directory_ids: BTreeSet::new(),
        }
    }

    /// Whether the plugin was loaded in place from one of the configured
    /// `external_dirs`. Such plugins can be enabled or disabled, but the manager does
    /// not own their files, so they cannot be updated or uninstalled through it.
    #[must_use]
    pub fn is_external_directory_plugin(&self, plugin_id: &str) -> bool {
        self.external_directory_ids.contains(plugin_id)
    }

    #[must_use]
    pub fn registry(&self) -> &PluginRegistry {
        &self.registry
    }

    #[must_use]
    pub fn failures(&self) -> &[PluginLoadFailure] {
        &self.failures
    }

    #[must_use]
    pub fn has_failures(&self) -> bool {
        !self.failures.is_empty()
    }

    #[must_use]
    pub fn summaries(&self) -> Vec<PluginSummary> {
        self.registry.summaries()
    }

    pub fn into_registry(self) -> Result<PluginRegistry, PluginError> {
        if self.failures.is_empty() {
            Ok(self.registry)
        } else {
            Err(PluginError::LoadFailures(self.failures))
        }
    }

    /// Splits the report into the registry of plugins that loaded and the failures,
    /// for callers that keep working with the healthy plugins and report the rest.
    #[must_use]
    pub fn into_parts(self) -> (PluginRegistry, Vec<PluginLoadFailure>) {
        (self.registry, self.failures)
    }
}

#[derive(Debug, Default)]
struct PluginDiscovery {
    plugins: Vec<PluginDefinition>,
    failures: Vec<PluginLoadFailure>,
}

impl PluginDiscovery {
    fn push_plugin(&mut self, plugin: PluginDefinition) {
        self.plugins.push(plugin);
    }

    fn push_failure(&mut self, failure: PluginLoadFailure) {
        self.failures.push(failure);
    }

    fn extend(&mut self, other: Self) {
        self.plugins.extend(other.plugins);
        self.failures.extend(other.failures);
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PluginRegistry {
    plugins: Vec<RegisteredPlugin>,
}

impl PluginRegistry {
    #[must_use]
    pub fn new(mut plugins: Vec<RegisteredPlugin>) -> Self {
        plugins.sort_by(|left, right| left.metadata().id.cmp(&right.metadata().id));
        Self { plugins }
    }

    #[must_use]
    pub fn plugins(&self) -> &[RegisteredPlugin] {
        &self.plugins
    }

    #[must_use]
    pub fn get(&self, plugin_id: &str) -> Option<&RegisteredPlugin> {
        self.plugins
            .iter()
            .find(|plugin| plugin.metadata().id == plugin_id)
    }

    #[must_use]
    pub fn contains(&self, plugin_id: &str) -> bool {
        self.get(plugin_id).is_some()
    }

    #[must_use]
    pub fn summaries(&self) -> Vec<PluginSummary> {
        self.plugins.iter().map(RegisteredPlugin::summary).collect()
    }

    /// Hooks of all enabled plugins as shell command lines, ready for `sh -c`.
    ///
    /// Path entries from a manifest are resolved to absolute paths at load time; here
    /// they are quoted (so paths with spaces or quotes survive the shell) and scripts
    /// without the executable bit are run through `sh`.
    pub fn aggregated_hooks(&self) -> Result<PluginHooks, PluginError> {
        let hooks = self
            .plugins
            .iter()
            .filter(|plugin| plugin.is_enabled())
            .try_fold(PluginHooks::default(), |acc, plugin| {
                plugin.validate()?;
                Ok::<_, PluginError>(acc.merged_with(plugin.hooks()))
            })?;
        let to_command_lines = |entries: Vec<String>| -> Vec<String> {
            entries
                .iter()
                .map(|entry| hook_command_line(entry))
                .collect()
        };
        Ok(PluginHooks {
            pre_tool_use: to_command_lines(hooks.pre_tool_use),
            post_tool_use: to_command_lines(hooks.post_tool_use),
            post_tool_use_failure: to_command_lines(hooks.post_tool_use_failure),
        })
    }

    pub fn aggregated_tools(&self) -> Result<Vec<PluginTool>, PluginError> {
        let mut tools = Vec::new();
        let mut seen_names = BTreeMap::new();
        for plugin in self.plugins.iter().filter(|plugin| plugin.is_enabled()) {
            plugin.validate()?;
            for tool in plugin.tools() {
                if let Some(existing_plugin) =
                    seen_names.insert(tool.definition().name.clone(), tool.plugin_id().to_string())
                {
                    return Err(PluginError::InvalidManifest(format!(
                        "plugin tool `{}` is defined by both `{existing_plugin}` and `{}`",
                        tool.definition().name,
                        tool.plugin_id()
                    )));
                }
                tools.push(tool.clone());
            }
        }
        Ok(tools)
    }

    /// Runs the init lifecycle of every enabled plugin in id order. If one fails, the
    /// plugins that were already initialized are shut down again (in reverse order)
    /// before the error is returned, so a failed start never leaks running plugins.
    pub fn initialize(&self) -> Result<(), PluginError> {
        let mut initialized = Vec::new();
        for plugin in self.plugins.iter().filter(|plugin| plugin.is_enabled()) {
            if let Err(error) = plugin.validate().and_then(|()| plugin.initialize()) {
                let mut errors = vec![error];
                errors.extend(
                    initialized
                        .iter()
                        .rev()
                        .filter_map(|plugin: &&RegisteredPlugin| plugin.shutdown().err()),
                );
                return PluginError::aggregate(errors);
            }
            initialized.push(plugin);
        }
        Ok(())
    }

    /// Runs the shutdown lifecycle of every enabled plugin in reverse id order. A
    /// failing plugin does not stop the others; all failures are reported together.
    pub fn shutdown(&self) -> Result<(), PluginError> {
        PluginError::aggregate(
            self.plugins
                .iter()
                .rev()
                .filter(|plugin| plugin.is_enabled())
                .filter_map(|plugin| plugin.shutdown().err())
                .collect(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManagerConfig {
    pub config_home: PathBuf,
    pub enabled_plugins: BTreeMap<String, bool>,
    pub external_dirs: Vec<PathBuf>,
    pub install_root: Option<PathBuf>,
    pub registry_path: Option<PathBuf>,
    pub bundled_root: Option<PathBuf>,
    /// Settings files merged *before* the user settings file (e.g. the legacy
    /// `~/.claw.json`). They cannot override what enable/disable write, but when one
    /// defines `plugins.enabled` the merged config reads plugin states only from there.
    pub base_settings_paths: Vec<PathBuf>,
    /// Settings files merged *after* the user settings file, lowest precedence first
    /// (e.g. a project's `.claw.json`, `.claw/settings.json`, `.claw/settings.local.json`).
    /// A plugin state they pin overrides what enable/disable write to user settings.
    pub override_settings_paths: Vec<PathBuf>,
    /// Machine-local settings file that wins over every other scope. When a higher
    /// scope pins a different state, enable/disable write here so the change applies.
    pub local_settings_path: Option<PathBuf>,
}

impl PluginManagerConfig {
    #[must_use]
    pub fn new(config_home: impl Into<PathBuf>) -> Self {
        Self {
            config_home: config_home.into(),
            enabled_plugins: BTreeMap::new(),
            external_dirs: Vec::new(),
            install_root: None,
            registry_path: None,
            bundled_root: None,
            base_settings_paths: Vec::new(),
            override_settings_paths: Vec::new(),
            local_settings_path: None,
        }
    }
}

/// Where an enable/disable was persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStateChange {
    /// Settings file the new state was written to.
    pub settings_path: PathBuf,
    /// A higher-precedence settings file that still pins a different state, so the
    /// change does not take effect until that file is edited. Only set when no
    /// [`PluginManagerConfig::local_settings_path`] is available to override it.
    pub overridden_by: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginManager {
    config: PluginManagerConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    pub plugin_id: String,
    pub version: String,
    pub install_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOutcome {
    pub plugin_id: String,
    pub old_version: String,
    pub new_version: String,
    pub install_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginManifestValidationError {
    EmptyField {
        field: &'static str,
    },
    EmptyEntryField {
        kind: &'static str,
        field: &'static str,
        name: Option<String>,
    },
    InvalidPermission {
        permission: String,
    },
    DuplicatePermission {
        permission: String,
    },
    DuplicateEntry {
        kind: &'static str,
        name: String,
    },
    MissingPath {
        kind: &'static str,
        path: PathBuf,
    },
    PathIsDirectory {
        kind: &'static str,
        path: PathBuf,
    },
    InvalidToolInputSchema {
        tool_name: String,
    },
    InvalidToolRequiredPermission {
        tool_name: String,
        permission: String,
    },
}

impl Display for PluginManifestValidationError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyField { field } => {
                write!(f, "plugin manifest {field} cannot be empty")
            }
            Self::EmptyEntryField { kind, field, name } => match name {
                Some(name) if !name.is_empty() => {
                    write!(f, "plugin {kind} `{name}` {field} cannot be empty")
                }
                _ => write!(f, "plugin {kind} {field} cannot be empty"),
            },
            Self::InvalidPermission { permission } => {
                write!(
                    f,
                    "plugin manifest permission `{permission}` must be one of read, write, or execute"
                )
            }
            Self::DuplicatePermission { permission } => {
                write!(f, "plugin manifest permission `{permission}` is duplicated")
            }
            Self::DuplicateEntry { kind, name } => {
                write!(f, "plugin {kind} `{name}` is duplicated")
            }
            Self::MissingPath { kind, path } => {
                write!(f, "{kind} path `{}` does not exist", path.display())
            }
            Self::PathIsDirectory { kind, path } => {
                write!(f, "{kind} path `{}` must point to a file", path.display())
            }
            Self::InvalidToolInputSchema { tool_name } => {
                write!(
                    f,
                    "plugin tool `{tool_name}` inputSchema must be a JSON object"
                )
            }
            Self::InvalidToolRequiredPermission {
                tool_name,
                permission,
            } => write!(
                f,
                "plugin tool `{tool_name}` requiredPermission `{permission}` must be read-only, workspace-write, or danger-full-access"
            ),
        }
    }
}

#[derive(Debug)]
pub enum PluginError {
    Io(std::io::Error),
    Json(serde_json::Error),
    ManifestValidation(Vec<PluginManifestValidationError>),
    LoadFailures(Vec<PluginLoadFailure>),
    InvalidManifest(String),
    NotFound(String),
    CommandFailed(String),
    /// Several independent failures, e.g. more than one plugin failing its lifecycle.
    Multiple(Vec<PluginError>),
}

impl PluginError {
    fn aggregate(mut errors: Vec<Self>) -> Result<(), Self> {
        match errors.len() {
            0 => Ok(()),
            1 => Err(errors.remove(0)),
            _ => Err(Self::Multiple(errors)),
        }
    }
}

impl Display for PluginError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Json(error) => write!(f, "{error}"),
            Self::ManifestValidation(errors) => {
                for (index, error) in errors.iter().enumerate() {
                    if index > 0 {
                        write!(f, "; ")?;
                    }
                    write!(f, "{error}")?;
                }
                Ok(())
            }
            Self::LoadFailures(failures) => {
                for (index, failure) in failures.iter().enumerate() {
                    if index > 0 {
                        write!(f, "; ")?;
                    }
                    write!(f, "{failure}")?;
                }
                Ok(())
            }
            Self::Multiple(errors) => {
                for (index, error) in errors.iter().enumerate() {
                    if index > 0 {
                        write!(f, "; ")?;
                    }
                    write!(f, "{error}")?;
                }
                Ok(())
            }
            Self::InvalidManifest(message)
            | Self::NotFound(message)
            | Self::CommandFailed(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for PluginError {}

impl From<std::io::Error> for PluginError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for PluginError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl PluginManager {
    #[must_use]
    pub fn new(config: PluginManagerConfig) -> Self {
        Self { config }
    }

    #[must_use]
    pub fn bundled_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bundled")
    }

    #[must_use]
    pub fn install_root(&self) -> PathBuf {
        self.config
            .install_root
            .clone()
            .unwrap_or_else(|| self.config.config_home.join("plugins").join("installed"))
    }

    #[must_use]
    pub fn registry_path(&self) -> PathBuf {
        self.config.registry_path.clone().unwrap_or_else(|| {
            self.config
                .config_home
                .join("plugins")
                .join(REGISTRY_FILE_NAME)
        })
    }

    #[must_use]
    pub fn settings_path(&self) -> PathBuf {
        self.config.config_home.join(SETTINGS_FILE_NAME)
    }

    pub fn plugin_registry(&self) -> Result<PluginRegistry, PluginError> {
        self.plugin_registry_report()?.into_registry()
    }

    /// Discovers every plugin, collecting per-plugin load failures in the report
    /// instead of failing as a whole. Use [`PluginRegistryReport::into_registry`] for
    /// the strict behaviour or [`PluginRegistryReport::into_parts`] to degrade.
    pub fn plugin_registry_report(&self) -> Result<PluginRegistryReport, PluginError> {
        let mut discovery = PluginDiscovery::default();
        discovery.failures.extend(self.sync_bundled_plugins()?);
        discovery.plugins.extend(builtin_plugins());

        let installed = self.discover_installed_plugins_with_failures()?;
        discovery.extend(installed);

        let external =
            self.discover_external_directory_plugins_with_failures(&discovery.plugins)?;
        let external_directory_ids = external
            .plugins
            .iter()
            .map(|plugin| plugin.metadata().id.clone())
            .collect();
        discovery.extend(external);

        let mut report = self.build_registry_report(discovery);
        report.external_directory_ids = external_directory_ids;
        Ok(report)
    }

    pub fn list_plugins(&self) -> Result<Vec<PluginSummary>, PluginError> {
        Ok(self.plugin_registry()?.summaries())
    }

    pub fn list_installed_plugins(&self) -> Result<Vec<PluginSummary>, PluginError> {
        Ok(self.installed_plugin_registry()?.summaries())
    }

    pub fn discover_plugins(&self) -> Result<Vec<PluginDefinition>, PluginError> {
        Ok(self
            .plugin_registry()?
            .plugins
            .into_iter()
            .map(|plugin| plugin.definition)
            .collect())
    }

    pub fn aggregated_hooks(&self) -> Result<PluginHooks, PluginError> {
        self.plugin_registry()?.aggregated_hooks()
    }

    pub fn aggregated_tools(&self) -> Result<Vec<PluginTool>, PluginError> {
        self.plugin_registry()?.aggregated_tools()
    }

    pub fn validate_plugin_source(&self, source: &str) -> Result<PluginManifest, PluginError> {
        let path = resolve_local_source(source)?;
        load_plugin_from_directory(&path)
    }

    pub fn install(&mut self, source: &str) -> Result<InstallOutcome, PluginError> {
        let install_source = parse_install_source(source)?;
        let temp_root = self.install_root().join(".tmp");
        let staged_source = materialize_source(&install_source, &temp_root)?;
        let cleanup_source = matches!(install_source, PluginInstallSource::GitUrl { .. });
        let manifest = load_plugin_from_directory(&staged_source)?;

        let plugin_id = plugin_id(&manifest.name, EXTERNAL_MARKETPLACE);
        let install_path = self.install_root().join(sanitize_plugin_id(&plugin_id));
        if install_path.exists() {
            fs::remove_dir_all(&install_path)?;
        }
        copy_dir_all(&staged_source, &install_path)?;
        if cleanup_source {
            let _ = fs::remove_dir_all(&staged_source);
        }

        let now = unix_time_ms();
        let record = InstalledPluginRecord {
            kind: PluginKind::External,
            id: plugin_id.clone(),
            name: manifest.name,
            version: manifest.version.clone(),
            description: manifest.description,
            install_path: install_path.clone(),
            source: install_source,
            installed_at_unix_ms: now,
            updated_at_unix_ms: now,
            extra: Map::new(),
        };

        let mut registry = self.load_registry()?;
        registry.plugins.insert(plugin_id.clone(), record);
        self.store_registry(&registry)?;
        self.write_enabled_state(&plugin_id, Some(true))?;
        self.config.enabled_plugins.insert(plugin_id.clone(), true);

        Ok(InstallOutcome {
            plugin_id,
            version: manifest.version,
            install_path,
        })
    }

    pub fn enable(&mut self, plugin_id: &str) -> Result<PluginStateChange, PluginError> {
        self.set_enabled(plugin_id, true)
    }

    pub fn disable(&mut self, plugin_id: &str) -> Result<PluginStateChange, PluginError> {
        self.set_enabled(plugin_id, false)
    }

    /// Persists the plugin state in the scope that decides it: the user settings
    /// file, unless a higher-precedence file pins a different state, in which case
    /// the machine-local settings file (highest precedence) is written instead, or
    /// the override is reported if no local file is configured.
    fn set_enabled(
        &mut self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<PluginStateChange, PluginError> {
        self.ensure_known_plugin(plugin_id, enabled)?;
        let pinned_by = self
            .config
            .override_settings_paths
            .iter()
            .rev()
            .find_map(|path| {
                pinned_plugin_state(path, plugin_id).map(|state| (path.clone(), state))
            })
            .filter(|(_, state)| *state != enabled)
            .map(|(path, _)| path);
        let (settings_path, overridden_by) = match (pinned_by, &self.config.local_settings_path) {
            (Some(_), Some(local)) => (local.clone(), None),
            (pinned_by, _) => (self.settings_path(), pinned_by),
        };
        let key_path = self.enabled_state_key_path();
        update_settings_json(&settings_path, |root| {
            let states = match key_path {
                EnabledStateKey::EnabledPlugins => ensure_object(root, "enabledPlugins"),
                EnabledStateKey::PluginsEnabled => {
                    ensure_object(ensure_object(root, "plugins"), "enabled")
                }
            };
            states.insert(plugin_id.to_string(), Value::Bool(enabled));
        })?;
        self.config
            .enabled_plugins
            .insert(plugin_id.to_string(), enabled);
        Ok(PluginStateChange {
            settings_path,
            overridden_by,
        })
    }

    /// The merged config reads plugin states from `plugins.enabled` as soon as any
    /// scope defines it (ignoring `enabledPlugins` entirely), else from `enabledPlugins`.
    fn enabled_state_key_path(&self) -> EnabledStateKey {
        let uses_plugins_enabled = self
            .config
            .base_settings_paths
            .iter()
            .cloned()
            .chain(std::iter::once(self.settings_path()))
            .chain(self.config.override_settings_paths.iter().cloned())
            .any(|path| {
                read_settings_object(&path).is_some_and(|root| {
                    root.get("plugins")
                        .and_then(|plugins| plugins.get("enabled"))
                        .is_some_and(Value::is_object)
                })
            });
        if uses_plugins_enabled {
            EnabledStateKey::PluginsEnabled
        } else {
            EnabledStateKey::EnabledPlugins
        }
    }

    pub fn uninstall(&mut self, plugin_id: &str) -> Result<(), PluginError> {
        let mut registry = self.load_registry()?;
        let record = registry.plugins.remove(plugin_id).ok_or_else(|| {
            PluginError::NotFound(format!("plugin `{plugin_id}` is not installed"))
        })?;
        if record.kind == PluginKind::Bundled {
            registry.plugins.insert(plugin_id.to_string(), record);
            return Err(PluginError::CommandFailed(format!(
                "plugin `{plugin_id}` is bundled and managed automatically; disable it instead"
            )));
        }
        if record.install_path.exists() {
            fs::remove_dir_all(&record.install_path)?;
        }
        self.store_registry(&registry)?;
        self.write_enabled_state(plugin_id, None)?;
        self.config.enabled_plugins.remove(plugin_id);
        Ok(())
    }

    pub fn update(&mut self, plugin_id: &str) -> Result<UpdateOutcome, PluginError> {
        let mut registry = self.load_registry()?;
        let record = registry.plugins.get(plugin_id).cloned().ok_or_else(|| {
            PluginError::NotFound(format!("plugin `{plugin_id}` is not installed"))
        })?;

        let temp_root = self.install_root().join(".tmp");
        let staged_source = materialize_source(&record.source, &temp_root)?;
        let cleanup_source = matches!(record.source, PluginInstallSource::GitUrl { .. });
        let manifest = load_plugin_from_directory(&staged_source)?;

        if record.install_path.exists() {
            fs::remove_dir_all(&record.install_path)?;
        }
        copy_dir_all(&staged_source, &record.install_path)?;
        if cleanup_source {
            let _ = fs::remove_dir_all(&staged_source);
        }

        let updated_record = InstalledPluginRecord {
            version: manifest.version.clone(),
            description: manifest.description,
            updated_at_unix_ms: unix_time_ms(),
            ..record.clone()
        };
        registry
            .plugins
            .insert(plugin_id.to_string(), updated_record);
        self.store_registry(&registry)?;

        Ok(UpdateOutcome {
            plugin_id: plugin_id.to_string(),
            old_version: record.version,
            new_version: manifest.version,
            install_path: record.install_path,
        })
    }

    fn discover_installed_plugins_with_failures(&self) -> Result<PluginDiscovery, PluginError> {
        let mut registry = self.load_registry()?;
        let mut discovery = PluginDiscovery::default();
        let mut seen_ids = BTreeSet::<String>::new();
        let mut seen_paths = BTreeSet::<PathBuf>::new();
        let mut stale_registry_ids = Vec::new();

        for install_path in discover_plugin_dirs(&self.install_root())? {
            let matched_record = registry
                .plugins
                .values()
                .find(|record| record.install_path == install_path);
            let kind = matched_record.map_or(PluginKind::External, |record| record.kind);
            let source = matched_record.map_or_else(
                || install_path.display().to_string(),
                |record| describe_install_source(&record.source),
            );
            let recorded_id = matched_record.map(|record| record.id.clone());
            match load_plugin_definition(&install_path, kind, source.clone(), kind.marketplace()) {
                Ok(plugin) => {
                    if seen_ids.insert(plugin.metadata().id.clone()) {
                        seen_paths.insert(install_path);
                        discovery.push_plugin(plugin);
                    }
                }
                Err(error) => {
                    // Mark the path as seen so the registry pass below does not load
                    // (and report) the same broken plugin a second time.
                    seen_paths.insert(install_path.clone());
                    let failure = PluginLoadFailure::new(install_path, kind, source, error);
                    discovery.push_failure(match &recorded_id {
                        Some(plugin_id) => failure.with_plugin_id(plugin_id),
                        None => failure,
                    });
                }
            }
        }

        for record in registry.plugins.values() {
            if seen_paths.contains(&record.install_path) {
                continue;
            }
            if !record.install_path.exists() || plugin_manifest_path(&record.install_path).is_err()
            {
                stale_registry_ids.push(record.id.clone());
                continue;
            }
            let source = describe_install_source(&record.source);
            match load_plugin_definition(
                &record.install_path,
                record.kind,
                source.clone(),
                record.kind.marketplace(),
            ) {
                Ok(plugin) => {
                    if seen_ids.insert(plugin.metadata().id.clone()) {
                        seen_paths.insert(record.install_path.clone());
                        discovery.push_plugin(plugin);
                    }
                }
                Err(error) => {
                    discovery.push_failure(
                        PluginLoadFailure::new(
                            record.install_path.clone(),
                            record.kind,
                            source,
                            error,
                        )
                        .with_plugin_id(&record.id),
                    );
                }
            }
        }

        if !stale_registry_ids.is_empty() {
            for plugin_id in stale_registry_ids {
                registry.plugins.remove(&plugin_id);
            }
            self.store_registry(&registry)?;
        }

        Ok(discovery)
    }

    fn discover_external_directory_plugins_with_failures(
        &self,
        existing_plugins: &[PluginDefinition],
    ) -> Result<PluginDiscovery, PluginError> {
        let mut discovery = PluginDiscovery::default();

        for directory in &self.config.external_dirs {
            for root in discover_plugin_dirs(directory)? {
                let source = root.display().to_string();
                match load_plugin_definition(
                    &root,
                    PluginKind::External,
                    source.clone(),
                    EXTERNAL_MARKETPLACE,
                ) {
                    Ok(plugin) => {
                        if existing_plugins
                            .iter()
                            .chain(discovery.plugins.iter())
                            .all(|existing| existing.metadata().id != plugin.metadata().id)
                        {
                            discovery.push_plugin(plugin);
                        }
                    }
                    Err(error) => {
                        discovery.push_failure(PluginLoadFailure::new(
                            root,
                            PluginKind::External,
                            source,
                            error,
                        ));
                    }
                }
            }
        }

        Ok(discovery)
    }

    pub fn installed_plugin_registry_report(&self) -> Result<PluginRegistryReport, PluginError> {
        let mut discovery = PluginDiscovery::default();
        discovery.failures.extend(self.sync_bundled_plugins()?);
        discovery.extend(self.discover_installed_plugins_with_failures()?);
        Ok(self.build_registry_report(discovery))
    }

    /// Copies bundled plugins into the install root. A bundled source that fails to
    /// load is reported as a failure instead of aborting the sync; its previously
    /// synced copy (if any) is kept rather than pruned.
    fn sync_bundled_plugins(&self) -> Result<Vec<PluginLoadFailure>, PluginError> {
        let bundled_root = self
            .config
            .bundled_root
            .clone()
            .unwrap_or_else(Self::bundled_root);
        let bundled_plugins = discover_plugin_dirs(&bundled_root)?;
        let mut registry = self.load_registry()?;
        let mut changed = false;
        let install_root = self.install_root();
        let mut active_bundled_ids = BTreeSet::new();
        let mut failures = Vec::new();

        for source_root in bundled_plugins {
            let manifest = match load_plugin_from_directory(&source_root) {
                Ok(manifest) => manifest,
                Err(error) => {
                    // Keep (do not prune) the copy synced from this source earlier.
                    let broken_source = PluginInstallSource::LocalPath {
                        path: source_root.clone(),
                    };
                    active_bundled_ids.extend(
                        registry
                            .plugins
                            .values()
                            .filter(|record| {
                                record.kind == PluginKind::Bundled && record.source == broken_source
                            })
                            .map(|record| record.id.clone()),
                    );
                    failures.push(PluginLoadFailure::new(
                        source_root.clone(),
                        PluginKind::Bundled,
                        source_root.display().to_string(),
                        error,
                    ));
                    continue;
                }
            };
            let plugin_id = plugin_id(&manifest.name, BUNDLED_MARKETPLACE);
            active_bundled_ids.insert(plugin_id.clone());
            let install_path = install_root.join(sanitize_plugin_id(&plugin_id));
            let now = unix_time_ms();
            let existing_record = registry.plugins.get(&plugin_id);
            let installed_copy_is_valid =
                install_path.exists() && load_plugin_from_directory(&install_path).is_ok();
            let needs_sync = existing_record.is_none_or(|record| {
                record.kind != PluginKind::Bundled
                    || record.version != manifest.version
                    || record.name != manifest.name
                    || record.description != manifest.description
                    || record.install_path != install_path
                    || !record.install_path.exists()
                    || !installed_copy_is_valid
            });

            if !needs_sync {
                continue;
            }

            if install_path.exists() {
                fs::remove_dir_all(&install_path)?;
            }
            copy_dir_all(&source_root, &install_path)?;

            let installed_at_unix_ms =
                existing_record.map_or(now, |record| record.installed_at_unix_ms);
            registry.plugins.insert(
                plugin_id.clone(),
                InstalledPluginRecord {
                    kind: PluginKind::Bundled,
                    id: plugin_id,
                    name: manifest.name,
                    version: manifest.version,
                    description: manifest.description,
                    install_path,
                    source: PluginInstallSource::LocalPath { path: source_root },
                    installed_at_unix_ms,
                    updated_at_unix_ms: now,
                    extra: existing_record
                        .map(|record| record.extra.clone())
                        .unwrap_or_default(),
                },
            );
            changed = true;
        }

        let stale_bundled_ids = registry
            .plugins
            .iter()
            .filter_map(|(plugin_id, record)| {
                (record.kind == PluginKind::Bundled && !active_bundled_ids.contains(plugin_id))
                    .then_some(plugin_id.clone())
            })
            .collect::<Vec<_>>();

        for plugin_id in stale_bundled_ids {
            if let Some(record) = registry.plugins.remove(&plugin_id) {
                if record.install_path.exists() {
                    fs::remove_dir_all(&record.install_path)?;
                }
                changed = true;
            }
        }

        if changed {
            self.store_registry(&registry)?;
        }

        Ok(failures)
    }

    fn is_enabled(&self, metadata: &PluginMetadata) -> bool {
        self.config
            .enabled_plugins
            .get(&metadata.id)
            .copied()
            .unwrap_or(match metadata.kind {
                PluginKind::External => false,
                PluginKind::Builtin | PluginKind::Bundled => metadata.default_enabled,
            })
    }

    fn ensure_known_plugin(&self, plugin_id: &str, enabling: bool) -> Result<(), PluginError> {
        // Use the degraded report: a broken plugin elsewhere must not block toggling
        // a healthy one.
        let report = self.plugin_registry_report()?;
        if report.registry().contains(plugin_id) {
            return Ok(());
        }
        // A plugin that fails to load can still be disabled (silencing its load
        // warning), but enabling it would claim a state that cannot take effect.
        match report
            .failures()
            .iter()
            .find(|failure| failure.plugin_id() == Some(plugin_id))
        {
            Some(_) if !enabling => Ok(()),
            Some(failure) => Err(PluginError::CommandFailed(format!(
                "plugin `{plugin_id}` cannot be enabled because it fails to load: {}",
                failure.error()
            ))),
            None => Err(PluginError::NotFound(format!(
                "plugin `{plugin_id}` is not installed or discoverable"
            ))),
        }
    }

    fn load_registry(&self) -> Result<InstalledPluginRegistry, PluginError> {
        let path = self.registry_path();
        match fs::read_to_string(&path) {
            Ok(contents) if contents.trim().is_empty() => Ok(InstalledPluginRegistry::default()),
            Ok(contents) => Ok(serde_json::from_str(&contents)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(InstalledPluginRegistry::default())
            }
            Err(error) => Err(PluginError::Io(error)),
        }
    }

    fn store_registry(&self, registry: &InstalledPluginRegistry) -> Result<(), PluginError> {
        write_file_atomically(
            &self.registry_path(),
            serde_json::to_string_pretty(registry)?.as_bytes(),
        )
    }

    fn write_enabled_state(
        &self,
        plugin_id: &str,
        enabled: Option<bool>,
    ) -> Result<(), PluginError> {
        update_settings_json(&self.settings_path(), |root| {
            let enabled_plugins = ensure_object(root, "enabledPlugins");
            match enabled {
                Some(value) => {
                    enabled_plugins.insert(plugin_id.to_string(), Value::Bool(value));
                }
                None => {
                    enabled_plugins.remove(plugin_id);
                }
            }
        })
    }

    fn installed_plugin_registry(&self) -> Result<PluginRegistry, PluginError> {
        self.installed_plugin_registry_report()?.into_registry()
    }

    fn build_registry_report(&self, discovery: PluginDiscovery) -> PluginRegistryReport {
        let registry = PluginRegistry::new(
            discovery
                .plugins
                .into_iter()
                .map(|plugin| {
                    let enabled = self.is_enabled(plugin.metadata());
                    RegisteredPlugin::new(plugin, enabled)
                })
                .collect(),
        );
        let mut failures = discovery.failures;
        for failure in &mut failures {
            failure.enabled_but_inactive = failure.plugin_id.as_deref().is_some_and(|id| {
                !registry.contains(id)
                    && self
                        .config
                        .enabled_plugins
                        .get(id)
                        .copied()
                        .unwrap_or(match failure.kind {
                            PluginKind::External => false,
                            PluginKind::Builtin | PluginKind::Bundled => failure.default_enabled,
                        })
            });
        }
        PluginRegistryReport::new(registry, failures)
    }
}

#[must_use]
pub fn builtin_plugins() -> Vec<PluginDefinition> {
    vec![PluginDefinition::Builtin(BuiltinPlugin {
        metadata: PluginMetadata {
            id: plugin_id("example-builtin", BUILTIN_MARKETPLACE),
            name: "example-builtin".to_string(),
            version: "0.1.0".to_string(),
            description: "Example built-in plugin scaffold for the Rust plugin system".to_string(),
            kind: PluginKind::Builtin,
            source: BUILTIN_MARKETPLACE.to_string(),
            default_enabled: false,
            root: None,
        },
        hooks: PluginHooks::default(),
        lifecycle: PluginLifecycle::default(),
        tools: Vec::new(),
    })]
}

fn load_plugin_definition(
    root: &Path,
    kind: PluginKind,
    source: String,
    marketplace: &str,
) -> Result<PluginDefinition, PluginError> {
    let manifest = load_plugin_from_directory(root)?;
    let metadata = PluginMetadata {
        id: plugin_id(&manifest.name, marketplace),
        name: manifest.name,
        version: manifest.version,
        description: manifest.description,
        kind,
        source,
        default_enabled: manifest.default_enabled,
        root: Some(root.to_path_buf()),
    };
    let hooks = resolve_hooks(root, &manifest.hooks);
    let lifecycle = resolve_lifecycle(root, &manifest.lifecycle);
    let tools = resolve_tools(root, &metadata.id, &metadata.name, &manifest.tools);
    Ok(match kind {
        PluginKind::Builtin => PluginDefinition::Builtin(BuiltinPlugin {
            metadata,
            hooks,
            lifecycle,
            tools,
        }),
        PluginKind::Bundled => PluginDefinition::Bundled(BundledPlugin {
            metadata,
            hooks,
            lifecycle,
            tools,
        }),
        PluginKind::External => PluginDefinition::External(ExternalPlugin {
            metadata,
            hooks,
            lifecycle,
            tools,
        }),
    })
}

pub fn load_plugin_from_directory(root: &Path) -> Result<PluginManifest, PluginError> {
    load_manifest_from_directory(root)
}

fn load_manifest_from_directory(root: &Path) -> Result<PluginManifest, PluginError> {
    let manifest_path = plugin_manifest_path(root)?;
    load_manifest_from_path(root, &manifest_path)
}

fn load_manifest_from_path(
    root: &Path,
    manifest_path: &Path,
) -> Result<PluginManifest, PluginError> {
    let contents = fs::read_to_string(manifest_path).map_err(|error| {
        PluginError::NotFound(format!(
            "plugin manifest not found at {}: {error}",
            manifest_path.display()
        ))
    })?;
    let raw_manifest: RawPluginManifest = serde_json::from_str(&contents)?;
    build_plugin_manifest(root, raw_manifest)
}

fn plugin_manifest_path(root: &Path) -> Result<PathBuf, PluginError> {
    let direct_path = root.join(MANIFEST_FILE_NAME);
    if direct_path.exists() {
        return Ok(direct_path);
    }

    let packaged_path = root.join(MANIFEST_RELATIVE_PATH);
    if packaged_path.exists() {
        return Ok(packaged_path);
    }

    Err(PluginError::NotFound(format!(
        "plugin manifest not found at {} or {}",
        direct_path.display(),
        packaged_path.display()
    )))
}

fn build_plugin_manifest(
    root: &Path,
    raw: RawPluginManifest,
) -> Result<PluginManifest, PluginError> {
    let mut errors = Vec::new();

    validate_required_manifest_field("name", &raw.name, &mut errors);
    validate_required_manifest_field("version", &raw.version, &mut errors);
    validate_required_manifest_field("description", &raw.description, &mut errors);

    let permissions = build_manifest_permissions(&raw.permissions, &mut errors);
    validate_command_entries(root, raw.hooks.pre_tool_use.iter(), "hook", &mut errors);
    validate_command_entries(root, raw.hooks.post_tool_use.iter(), "hook", &mut errors);
    validate_command_entries(
        root,
        raw.hooks.post_tool_use_failure.iter(),
        "hook",
        &mut errors,
    );
    validate_command_entries(
        root,
        raw.lifecycle.init.iter(),
        "lifecycle command",
        &mut errors,
    );
    validate_command_entries(
        root,
        raw.lifecycle.shutdown.iter(),
        "lifecycle command",
        &mut errors,
    );
    let tools = build_manifest_tools(root, raw.tools, &mut errors);
    let commands = build_manifest_commands(raw.commands, &mut errors);

    if !errors.is_empty() {
        return Err(PluginError::ManifestValidation(errors));
    }

    Ok(PluginManifest {
        name: raw.name,
        version: raw.version,
        description: raw.description,
        permissions,
        default_enabled: raw.default_enabled,
        hooks: raw.hooks,
        lifecycle: raw.lifecycle,
        tools,
        commands,
    })
}

fn validate_required_manifest_field(
    field: &'static str,
    value: &str,
    errors: &mut Vec<PluginManifestValidationError>,
) {
    if value.trim().is_empty() {
        errors.push(PluginManifestValidationError::EmptyField { field });
    }
}

fn build_manifest_permissions(
    permissions: &[String],
    errors: &mut Vec<PluginManifestValidationError>,
) -> Vec<PluginPermission> {
    let mut seen = BTreeSet::new();
    let mut validated = Vec::new();

    for permission in permissions {
        let permission = permission.trim();
        if permission.is_empty() {
            errors.push(PluginManifestValidationError::EmptyEntryField {
                kind: "permission",
                field: "value",
                name: None,
            });
            continue;
        }
        if !seen.insert(permission.to_string()) {
            errors.push(PluginManifestValidationError::DuplicatePermission {
                permission: permission.to_string(),
            });
            continue;
        }
        match PluginPermission::parse(permission) {
            Some(permission) => validated.push(permission),
            None => errors.push(PluginManifestValidationError::InvalidPermission {
                permission: permission.to_string(),
            }),
        }
    }

    validated
}

fn build_manifest_tools(
    root: &Path,
    tools: Vec<RawPluginToolManifest>,
    errors: &mut Vec<PluginManifestValidationError>,
) -> Vec<PluginToolManifest> {
    let mut seen = BTreeSet::new();
    let mut validated = Vec::new();

    for tool in tools {
        let name = tool.name.trim().to_string();
        if name.is_empty() {
            errors.push(PluginManifestValidationError::EmptyEntryField {
                kind: "tool",
                field: "name",
                name: None,
            });
            continue;
        }
        if !seen.insert(name.clone()) {
            errors.push(PluginManifestValidationError::DuplicateEntry { kind: "tool", name });
            continue;
        }
        if tool.description.trim().is_empty() {
            errors.push(PluginManifestValidationError::EmptyEntryField {
                kind: "tool",
                field: "description",
                name: Some(name.clone()),
            });
        }
        if tool.command.trim().is_empty() {
            errors.push(PluginManifestValidationError::EmptyEntryField {
                kind: "tool",
                field: "command",
                name: Some(name.clone()),
            });
        } else {
            validate_command_entry(root, &tool.command, "tool", errors);
        }
        if !tool.input_schema.is_object() {
            errors.push(PluginManifestValidationError::InvalidToolInputSchema {
                tool_name: name.clone(),
            });
        }
        let Some(required_permission) =
            PluginToolPermission::parse(tool.required_permission.trim())
        else {
            errors.push(
                PluginManifestValidationError::InvalidToolRequiredPermission {
                    tool_name: name.clone(),
                    permission: tool.required_permission.trim().to_string(),
                },
            );
            continue;
        };

        validated.push(PluginToolManifest {
            name,
            description: tool.description,
            input_schema: tool.input_schema,
            command: tool.command,
            args: tool.args,
            required_permission,
        });
    }

    validated
}

fn build_manifest_commands(
    commands: Vec<PluginCommandManifest>,
    errors: &mut Vec<PluginManifestValidationError>,
) -> Vec<PluginCommandManifest> {
    let mut seen = BTreeSet::new();
    let mut validated = Vec::new();

    for command in commands {
        let name = command.name.trim().to_string();
        if name.is_empty() {
            errors.push(PluginManifestValidationError::EmptyEntryField {
                kind: "command",
                field: "name",
                name: None,
            });
            continue;
        }
        if !seen.insert(name.clone()) {
            errors.push(PluginManifestValidationError::DuplicateEntry {
                kind: "command",
                name,
            });
            continue;
        }
        if command.description.trim().is_empty() {
            errors.push(PluginManifestValidationError::EmptyEntryField {
                kind: "command",
                field: "description",
                name: Some(name.clone()),
            });
        }
        // Commands are metadata only (see `PluginCommandManifest`): their target is never
        // executed, so only its presence is checked, not that the file exists.
        if command.command.trim().is_empty() {
            errors.push(PluginManifestValidationError::EmptyEntryField {
                kind: "command",
                field: "command",
                name: Some(name.clone()),
            });
        }
        validated.push(command);
    }

    validated
}

fn validate_command_entries<'a>(
    root: &Path,
    entries: impl Iterator<Item = &'a String>,
    kind: &'static str,
    errors: &mut Vec<PluginManifestValidationError>,
) {
    for entry in entries {
        validate_command_entry(root, entry, kind, errors);
    }
}

fn validate_command_entry(
    root: &Path,
    entry: &str,
    kind: &'static str,
    errors: &mut Vec<PluginManifestValidationError>,
) {
    if entry.trim().is_empty() {
        errors.push(PluginManifestValidationError::EmptyEntryField {
            kind,
            field: "command",
            name: None,
        });
        return;
    }
    if is_literal_command(entry) {
        return;
    }

    let path = if Path::new(entry).is_absolute() {
        PathBuf::from(entry)
    } else {
        root.join(entry)
    };
    if !path.exists() {
        errors.push(PluginManifestValidationError::MissingPath { kind, path });
    } else if !path.is_file() {
        errors.push(PluginManifestValidationError::PathIsDirectory { kind, path });
    }
}

fn resolve_hooks(root: &Path, hooks: &PluginHooks) -> PluginHooks {
    PluginHooks {
        pre_tool_use: hooks
            .pre_tool_use
            .iter()
            .map(|entry| resolve_hook_entry(root, entry))
            .collect(),
        post_tool_use: hooks
            .post_tool_use
            .iter()
            .map(|entry| resolve_hook_entry(root, entry))
            .collect(),
        post_tool_use_failure: hooks
            .post_tool_use_failure
            .iter()
            .map(|entry| resolve_hook_entry(root, entry))
            .collect(),
    }
}

fn resolve_lifecycle(root: &Path, lifecycle: &PluginLifecycle) -> PluginLifecycle {
    PluginLifecycle {
        init: lifecycle
            .init
            .iter()
            .map(|entry| resolve_hook_entry(root, entry))
            .collect(),
        shutdown: lifecycle
            .shutdown
            .iter()
            .map(|entry| resolve_hook_entry(root, entry))
            .collect(),
    }
}

fn resolve_tools(
    root: &Path,
    plugin_id: &str,
    plugin_name: &str,
    tools: &[PluginToolManifest],
) -> Vec<PluginTool> {
    tools
        .iter()
        .map(|tool| {
            PluginTool::new(
                plugin_id,
                plugin_name,
                PluginToolDefinition {
                    name: tool.name.clone(),
                    description: Some(tool.description.clone()),
                    input_schema: tool.input_schema.clone(),
                },
                resolve_hook_entry(root, &tool.command),
                tool.args.clone(),
                tool.required_permission,
                Some(root.to_path_buf()),
            )
        })
        .collect()
}

fn validate_hook_paths(root: Option<&Path>, hooks: &PluginHooks) -> Result<(), PluginError> {
    let Some(root) = root else {
        return Ok(());
    };
    for entry in hooks
        .pre_tool_use
        .iter()
        .chain(hooks.post_tool_use.iter())
        .chain(hooks.post_tool_use_failure.iter())
    {
        validate_command_path(root, entry, "hook")?;
    }
    Ok(())
}

fn validate_lifecycle_paths(
    root: Option<&Path>,
    lifecycle: &PluginLifecycle,
) -> Result<(), PluginError> {
    let Some(root) = root else {
        return Ok(());
    };
    for entry in lifecycle.init.iter().chain(lifecycle.shutdown.iter()) {
        validate_command_path(root, entry, "lifecycle command")?;
    }
    Ok(())
}

fn validate_tool_paths(root: Option<&Path>, tools: &[PluginTool]) -> Result<(), PluginError> {
    let Some(root) = root else {
        return Ok(());
    };
    for tool in tools {
        validate_command_path(root, &tool.command, "tool")?;
    }
    Ok(())
}

fn validate_command_path(root: &Path, entry: &str, kind: &str) -> Result<(), PluginError> {
    if is_literal_command(entry) {
        return Ok(());
    }
    let path = if Path::new(entry).is_absolute() {
        PathBuf::from(entry)
    } else {
        root.join(entry)
    };
    if !path.exists() {
        return Err(PluginError::InvalidManifest(format!(
            "{kind} path `{}` does not exist",
            path.display()
        )));
    }
    if !path.is_file() {
        return Err(PluginError::InvalidManifest(format!(
            "{kind} path `{}` must point to a file",
            path.display()
        )));
    }
    Ok(())
}

fn resolve_hook_entry(root: &Path, entry: &str) -> String {
    if is_literal_command(entry) {
        entry.to_string()
    } else {
        root.join(entry).display().to_string()
    }
}

fn is_literal_command(entry: &str) -> bool {
    !entry.starts_with("./") && !entry.starts_with("../") && !Path::new(entry).is_absolute()
}

/// Turns a resolved hook entry into a shell command line. Literal commands are
/// already shell syntax; path entries become a quoted path (see [`path_command_line`]).
fn hook_command_line(entry: &str) -> String {
    if is_literal_command(entry) {
        entry.to_string()
    } else {
        path_command_line(Path::new(entry))
    }
}

/// Shell command line that runs the file at `path`: executables run directly (so any
/// shebang interpreter or binary works) and other files are handed to `sh`, so plain
/// scripts without the executable bit keep working. The path is always quoted.
pub(crate) fn path_command_line(path: &Path) -> String {
    let display = path.display().to_string();
    if cfg!(windows) {
        format!("\"{display}\"")
    } else if is_executable_file(path) {
        shell_quote(&display)
    } else {
        format!("sh {}", shell_quote(&display))
    }
}

/// POSIX single-quote escaping: `it's` becomes `'it'\''s'`.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(_path: &Path) -> bool {
    false
}

fn run_lifecycle_commands(
    metadata: &PluginMetadata,
    lifecycle: &PluginLifecycle,
    phase: &str,
    commands: &[String],
) -> Result<(), PluginError> {
    if lifecycle.is_empty() || commands.is_empty() {
        return Ok(());
    }

    for command in commands {
        let mut process = if cfg!(windows) {
            let mut process = Command::new("cmd");
            process.arg("/C").arg(command);
            process
        } else {
            // A path runs through the same quoted command line as hooks: executables
            // (python scripts, binaries, ...) are exec'd by the shell, which also runs
            // an executable file without a shebang as a shell script (ENOEXEC), and
            // other files are handed to `sh`.
            let path = Path::new(command);
            let command_line = if path.exists() {
                path_command_line(path)
            } else {
                command.clone()
            };
            let mut process = Command::new("sh");
            process.arg("-c").arg(command_line);
            process
        };
        if let Some(root) = &metadata.root {
            process.current_dir(root);
        }
        let output = process.output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(PluginError::CommandFailed(format!(
                "plugin `{}` {} failed for `{}`: {}",
                metadata.id,
                phase,
                command,
                if stderr.is_empty() {
                    format!("exit status {}", output.status)
                } else {
                    stderr
                }
            )));
        }
    }

    Ok(())
}

fn resolve_local_source(source: &str) -> Result<PathBuf, PluginError> {
    let path = PathBuf::from(source);
    if path.exists() {
        // Store an absolute path: the source is re-read by `update`, which may run
        // from a different working directory than the original install. Only the
        // parent is canonicalized, so a symlinked source (e.g. `plugin-current`) is
        // kept as named and `update` follows where the link points at that time.
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                Ok(fs::canonicalize(parent)?.join(name))
            }
            _ => Ok(fs::canonicalize(&path)?),
        }
    } else {
        Err(PluginError::NotFound(format!(
            "plugin source `{source}` was not found"
        )))
    }
}

fn parse_install_source(source: &str) -> Result<PluginInstallSource, PluginError> {
    if source.starts_with("http://")
        || source.starts_with("https://")
        || source.starts_with("git@")
        || Path::new(source)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("git"))
    {
        Ok(PluginInstallSource::GitUrl {
            url: source.to_string(),
        })
    } else {
        Ok(PluginInstallSource::LocalPath {
            path: resolve_local_source(source)?,
        })
    }
}

fn materialize_source(
    source: &PluginInstallSource,
    temp_root: &Path,
) -> Result<PathBuf, PluginError> {
    fs::create_dir_all(temp_root)?;
    match source {
        PluginInstallSource::LocalPath { path } => Ok(path.clone()),
        PluginInstallSource::GitUrl { url } => {
            let destination = temp_root.join(format!("plugin-{}", unix_time_ms()));
            let output = Command::new("git")
                .arg("clone")
                .arg("--depth")
                .arg("1")
                .arg(url)
                .arg(&destination)
                .output()?;
            if !output.status.success() {
                return Err(PluginError::CommandFailed(format!(
                    "git clone failed for `{url}`: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            Ok(destination)
        }
    }
}

fn discover_plugin_dirs(root: &Path) -> Result<Vec<PathBuf>, PluginError> {
    match fs::read_dir(root) {
        Ok(entries) => {
            let mut paths = Vec::new();
            for entry in entries {
                let path = entry?.path();
                if path.is_dir() && plugin_manifest_path(&path).is_ok() {
                    paths.push(path);
                }
            }
            paths.sort();
            Ok(paths)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(PluginError::Io(error)),
    }
}

fn plugin_id(name: &str, marketplace: &str) -> String {
    format!("{name}@{marketplace}")
}

fn sanitize_plugin_id(plugin_id: &str) -> String {
    plugin_id
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '@' | ':' => '-',
            other => other,
        })
        .collect()
}

fn describe_install_source(source: &PluginInstallSource) -> String {
    match source {
        PluginInstallSource::LocalPath { path } => path.display().to_string(),
        PluginInstallSource::GitUrl { url } => url.clone(),
    }
}

fn unix_time_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time should be after epoch")
        .as_millis()
}

fn copy_dir_all(source: &Path, destination: &Path) -> Result<(), PluginError> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn update_settings_json(
    path: &Path,
    mut update: impl FnMut(&mut Map<String, Value>),
) -> Result<(), PluginError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut root = match fs::read_to_string(path) {
        Ok(contents) if !contents.trim().is_empty() => serde_json::from_str::<Value>(&contents)?,
        Ok(_) => Value::Object(Map::new()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(error) => return Err(PluginError::Io(error)),
    };

    let object = root.as_object_mut().ok_or_else(|| {
        PluginError::InvalidManifest(format!(
            "settings file {} must contain a JSON object",
            path.display()
        ))
    })?;
    update(object);
    write_file_atomically(path, serde_json::to_string_pretty(&root)?.as_bytes())
}

/// Replaces `path` with `contents` atomically: the data goes to a uniquely named temp
/// file next to the target, which is then renamed over it, so readers never see a
/// truncated or half-written file and concurrent writers never share a temp file.
/// A symlinked target (e.g. managed dotfiles) is written through, not replaced, and the
/// existing file's permissions are kept.
fn write_file_atomically(path: &Path, contents: &[u8]) -> Result<(), PluginError> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let target = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    };
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = target.file_name().map_or_else(
        || "file".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let temp_path = parent.join(format!(
        ".{file_name}.{}.{}.{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos()),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));

    let result = (|| -> std::io::Result<()> {
        let mut file = create_atomic_temp_file(&target, &temp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temp_path, &target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    Ok(result?)
}

/// Creates the temp file for [`write_file_atomically`] with the target's permissions
/// already in place. Applying them only after writing would leave the contents (e.g.
/// API keys in `settings.json`) readable under the default 0644 for a moment, and an
/// fd opened in that window keeps its access. On Unix the file is created with the
/// target's mode (narrowed further by the umask), then set to exactly that mode.
fn create_atomic_temp_file(target: &Path, temp_path: &Path) -> std::io::Result<fs::File> {
    let target_permissions = fs::metadata(target)
        .ok()
        .map(|metadata| metadata.permissions());
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(permissions) = &target_permissions {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

        options.mode(permissions.mode() & 0o7777);
    }
    let file = options.open(temp_path)?;
    if let Some(permissions) = target_permissions {
        file.set_permissions(permissions)?;
    }
    Ok(file)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnabledStateKey {
    EnabledPlugins,
    PluginsEnabled,
}

fn read_settings_object(path: &Path) -> Option<Map<String, Value>> {
    let contents = fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Value>(&contents).ok()? {
        Value::Object(root) => Some(root),
        _ => None,
    }
}

/// The state a settings file pins for `plugin_id`, via `enabledPlugins` or
/// `plugins.enabled` (the latter wins when both are present, like the config loader).
fn pinned_plugin_state(path: &Path, plugin_id: &str) -> Option<bool> {
    let root = read_settings_object(path)?;
    let from_plugins_enabled = root
        .get("plugins")
        .and_then(|plugins| plugins.get("enabled"))
        .and_then(|enabled| enabled.get(plugin_id))
        .and_then(Value::as_bool);
    from_plugins_enabled.or_else(|| {
        root.get("enabledPlugins")
            .and_then(|enabled| enabled.get(plugin_id))
            .and_then(Value::as_bool)
    })
}

fn ensure_object<'a>(root: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    if !root.get(key).is_some_and(Value::is_object) {
        root.insert(key.to_string(), Value::Object(Map::new()));
    }
    root.get_mut(key)
        .and_then(Value::as_object_mut)
        .expect("object should exist")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time should be after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("plugins-{label}-{nanos}"))
    }

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(path, contents).expect("write file");
    }

    fn write_loader_plugin(root: &Path) {
        write_file(
            root.join("hooks").join("pre.sh").as_path(),
            "#!/bin/sh\nprintf 'pre'\n",
        );
        write_file(
            root.join("tools").join("echo-tool.sh").as_path(),
            "#!/bin/sh\ncat\n",
        );
        write_file(
            root.join("commands").join("sync.sh").as_path(),
            "#!/bin/sh\nprintf 'sync'\n",
        );
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "loader-demo",
  "version": "1.2.3",
  "description": "Manifest loader test plugin",
  "permissions": ["read", "write"],
  "hooks": {
    "PreToolUse": ["./hooks/pre.sh"]
  },
  "tools": [
    {
      "name": "echo_tool",
      "description": "Echoes JSON input",
      "inputSchema": {
        "type": "object"
      },
      "command": "./tools/echo-tool.sh",
      "requiredPermission": "workspace-write"
    }
  ],
  "commands": [
    {
      "name": "sync",
      "description": "Sync command",
      "command": "./commands/sync.sh"
    }
  ]
}"#,
        );
    }

    fn write_external_plugin(root: &Path, name: &str, version: &str) {
        write_file(
            root.join("hooks").join("pre.sh").as_path(),
            "#!/bin/sh\nprintf 'pre'\n",
        );
        write_file(
            root.join("hooks").join("post.sh").as_path(),
            "#!/bin/sh\nprintf 'post'\n",
        );
        write_file(
            root.join(MANIFEST_RELATIVE_PATH).as_path(),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"{version}\",\n  \"description\": \"test plugin\",\n  \"hooks\": {{\n    \"PreToolUse\": [\"./hooks/pre.sh\"],\n    \"PostToolUse\": [\"./hooks/post.sh\"]\n  }}\n}}"
            )
            .as_str(),
        );
    }

    fn write_broken_plugin(root: &Path, name: &str) {
        write_file(
            root.join(MANIFEST_RELATIVE_PATH).as_path(),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"1.0.0\",\n  \"description\": \"broken plugin\",\n  \"hooks\": {{\n    \"PreToolUse\": [\"./hooks/missing.sh\"]\n  }}\n}}"
            )
            .as_str(),
        );
    }

    fn write_directory_path_plugin(root: &Path, name: &str) {
        fs::create_dir_all(root.join("hooks").join("pre-dir")).expect("hook dir");
        fs::create_dir_all(root.join("tools").join("tool-dir")).expect("tool dir");
        fs::create_dir_all(root.join("commands").join("sync-dir")).expect("command dir");
        fs::create_dir_all(root.join("lifecycle").join("init-dir")).expect("lifecycle dir");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"1.0.0\",\n  \"description\": \"directory path plugin\",\n  \"hooks\": {{\n    \"PreToolUse\": [\"./hooks/pre-dir\"]\n  }},\n  \"lifecycle\": {{\n    \"Init\": [\"./lifecycle/init-dir\"]\n  }},\n  \"tools\": [\n    {{\n      \"name\": \"dir_tool\",\n      \"description\": \"Directory tool\",\n      \"inputSchema\": {{\"type\": \"object\"}},\n      \"command\": \"./tools/tool-dir\"\n    }}\n  ],\n  \"commands\": [\n    {{\n      \"name\": \"sync\",\n      \"description\": \"Directory command\",\n      \"command\": \"./commands/sync-dir\"\n    }}\n  ]\n}}"
            )
            .as_str(),
        );
    }

    fn write_broken_failure_hook_plugin(root: &Path, name: &str) {
        write_file(
            root.join(MANIFEST_RELATIVE_PATH).as_path(),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"1.0.0\",\n  \"description\": \"broken plugin\",\n  \"hooks\": {{\n    \"PostToolUseFailure\": [\"./hooks/missing-failure.sh\"]\n  }}\n}}"
            )
            .as_str(),
        );
    }

    fn write_lifecycle_plugin(root: &Path, name: &str, version: &str) -> PathBuf {
        let log_path = root.join("lifecycle.log");
        write_file(
            root.join("lifecycle").join("init.sh").as_path(),
            "#!/bin/sh\nprintf 'init\\n' >> lifecycle.log\n",
        );
        write_file(
            root.join("lifecycle").join("shutdown.sh").as_path(),
            "#!/bin/sh\nprintf 'shutdown\\n' >> lifecycle.log\n",
        );
        write_file(
            root.join(MANIFEST_RELATIVE_PATH).as_path(),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"{version}\",\n  \"description\": \"lifecycle plugin\",\n  \"lifecycle\": {{\n    \"Init\": [\"./lifecycle/init.sh\"],\n    \"Shutdown\": [\"./lifecycle/shutdown.sh\"]\n  }}\n}}"
            )
            .as_str(),
        );
        log_path
    }

    fn write_tool_plugin(root: &Path, name: &str, version: &str) {
        write_tool_plugin_with_name(root, name, version, "plugin_echo");
    }

    fn write_tool_plugin_with_name(root: &Path, name: &str, version: &str, tool_name: &str) {
        let script_path = root.join("tools").join("echo-json.sh");
        write_file(
            &script_path,
            "#!/bin/sh\nINPUT=$(cat)\nprintf '{\"plugin\":\"%s\",\"tool\":\"%s\",\"input\":%s}\\n' \"$CLAWD_PLUGIN_ID\" \"$CLAWD_TOOL_NAME\" \"$INPUT\"\n",
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut permissions = fs::metadata(&script_path).expect("metadata").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&script_path, permissions).expect("chmod");
        }
        write_file(
            root.join(MANIFEST_RELATIVE_PATH).as_path(),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"{version}\",\n  \"description\": \"tool plugin\",\n  \"tools\": [\n    {{\n      \"name\": \"{tool_name}\",\n      \"description\": \"Echo JSON input\",\n      \"inputSchema\": {{\"type\": \"object\", \"properties\": {{\"message\": {{\"type\": \"string\"}}}}, \"required\": [\"message\"], \"additionalProperties\": false}},\n      \"command\": \"./tools/echo-json.sh\",\n      \"requiredPermission\": \"workspace-write\"\n    }}\n  ]\n}}"
            )
            .as_str(),
        );
    }

    fn write_bundled_plugin(root: &Path, name: &str, version: &str, default_enabled: bool) {
        write_file(
            root.join(MANIFEST_RELATIVE_PATH).as_path(),
            format!(
                "{{\n  \"name\": \"{name}\",\n  \"version\": \"{version}\",\n  \"description\": \"bundled plugin\",\n  \"defaultEnabled\": {}\n}}",
                if default_enabled { "true" } else { "false" }
            )
            .as_str(),
        );
    }

    fn load_enabled_plugins(path: &Path) -> BTreeMap<String, bool> {
        let contents = fs::read_to_string(path).expect("settings should exist");
        let root: Value = serde_json::from_str(&contents).expect("settings json");
        root.get("enabledPlugins")
            .and_then(Value::as_object)
            .map(|enabled_plugins| {
                enabled_plugins
                    .iter()
                    .map(|(plugin_id, value)| {
                        (
                            plugin_id.clone(),
                            value.as_bool().expect("plugin state should be a bool"),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn load_plugin_from_directory_validates_required_fields() {
        let root = temp_dir("manifest-required");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{"name":"","version":"1.0.0","description":"desc"}"#,
        );

        let error = load_plugin_from_directory(&root).expect_err("empty name should fail");
        assert!(error.to_string().contains("name cannot be empty"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_reads_root_manifest_and_validates_entries() {
        let root = temp_dir("manifest-root");
        write_loader_plugin(&root);

        let manifest = load_plugin_from_directory(&root).expect("manifest should load");
        assert_eq!(manifest.name, "loader-demo");
        assert_eq!(manifest.version, "1.2.3");
        assert_eq!(
            manifest
                .permissions
                .iter()
                .map(|permission| permission.as_str())
                .collect::<Vec<_>>(),
            vec!["read", "write"]
        );
        assert_eq!(manifest.hooks.pre_tool_use, vec!["./hooks/pre.sh"]);
        assert_eq!(manifest.tools.len(), 1);
        assert_eq!(manifest.tools[0].name, "echo_tool");
        assert_eq!(
            manifest.tools[0].required_permission,
            PluginToolPermission::WorkspaceWrite
        );
        assert_eq!(manifest.commands.len(), 1);
        assert_eq!(manifest.commands[0].name, "sync");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_supports_packaged_manifest_path() {
        let root = temp_dir("manifest-packaged");
        write_external_plugin(&root, "packaged-demo", "1.0.0");

        let manifest = load_plugin_from_directory(&root).expect("packaged manifest should load");
        assert_eq!(manifest.name, "packaged-demo");
        assert!(manifest.tools.is_empty());
        assert!(manifest.commands.is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_defaults_optional_fields() {
        let root = temp_dir("manifest-defaults");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "minimal",
  "version": "0.1.0",
  "description": "Minimal manifest"
}"#,
        );

        let manifest = load_plugin_from_directory(&root).expect("minimal manifest should load");
        assert!(manifest.permissions.is_empty());
        assert!(manifest.hooks.is_empty());
        assert!(manifest.tools.is_empty());
        assert!(manifest.commands.is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_rejects_duplicate_permissions_and_commands() {
        let root = temp_dir("manifest-duplicates");
        write_file(
            root.join("commands").join("sync.sh").as_path(),
            "#!/bin/sh\nprintf 'sync'\n",
        );
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "duplicate-manifest",
  "version": "1.0.0",
  "description": "Duplicate validation",
  "permissions": ["read", "read"],
  "commands": [
    {"name": "sync", "description": "Sync one", "command": "./commands/sync.sh"},
    {"name": "sync", "description": "Sync two", "command": "./commands/sync.sh"}
  ]
}"#,
        );

        let error = load_plugin_from_directory(&root).expect_err("duplicates should fail");
        match error {
            PluginError::ManifestValidation(errors) => {
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::DuplicatePermission { permission }
                    if permission == "read"
                )));
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::DuplicateEntry { kind, name }
                    if *kind == "command" && name == "sync"
                )));
            }
            other => panic!("expected manifest validation errors, got {other}"),
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_rejects_missing_tool_or_command_paths() {
        let root = temp_dir("manifest-paths");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "missing-paths",
  "version": "1.0.0",
  "description": "Missing path validation",
  "tools": [
    {
      "name": "tool_one",
      "description": "Missing tool script",
      "inputSchema": {"type": "object"},
      "command": "./tools/missing.sh"
    }
  ]
}"#,
        );

        let error = load_plugin_from_directory(&root).expect_err("missing paths should fail");
        assert!(error.to_string().contains("does not exist"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_rejects_missing_lifecycle_paths() {
        // given
        let root = temp_dir("manifest-lifecycle-paths");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "missing-lifecycle-paths",
  "version": "1.0.0",
  "description": "Missing lifecycle path validation",
  "lifecycle": {
    "Init": ["./lifecycle/init.sh"],
    "Shutdown": ["./lifecycle/shutdown.sh"]
  }
}"#,
        );

        // when
        let error =
            load_plugin_from_directory(&root).expect_err("missing lifecycle paths should fail");

        // then
        match error {
            PluginError::ManifestValidation(errors) => {
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::MissingPath { kind, path }
                    if *kind == "lifecycle command"
                        && path.ends_with(Path::new("lifecycle/init.sh"))
                )));
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::MissingPath { kind, path }
                    if *kind == "lifecycle command"
                        && path.ends_with(Path::new("lifecycle/shutdown.sh"))
                )));
            }
            other => panic!("expected manifest validation errors, got {other}"),
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_rejects_directory_command_paths() {
        // given
        let root = temp_dir("manifest-directory-paths");
        write_directory_path_plugin(&root, "directory-paths");

        // when
        let error =
            load_plugin_from_directory(&root).expect_err("directory command paths should fail");

        // then
        match error {
            PluginError::ManifestValidation(errors) => {
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::PathIsDirectory { kind, path }
                    if *kind == "hook" && path.ends_with(Path::new("hooks/pre-dir"))
                )));
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::PathIsDirectory { kind, path }
                    if *kind == "lifecycle command"
                        && path.ends_with(Path::new("lifecycle/init-dir"))
                )));
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::PathIsDirectory { kind, path }
                    if *kind == "tool" && path.ends_with(Path::new("tools/tool-dir"))
                )));
                // Manifest `commands` are metadata only (never executed), so their
                // `command` path is not required to exist or to be a file.
                assert!(!errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::PathIsDirectory { kind, .. }
                        | PluginManifestValidationError::MissingPath { kind, .. }
                    if *kind == "command"
                )));
            }
            other => panic!("expected manifest validation errors, got {other}"),
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_does_not_require_files_for_metadata_only_commands() {
        // given
        let root = temp_dir("manifest-metadata-commands");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "metadata-commands",
  "version": "1.0.0",
  "description": "Commands are parsed but not loaded",
  "commands": [
    {"name": "sync", "description": "Sync command", "command": "./commands/missing.sh"},
    {"name": "review", "description": "Review prompt", "command": "commands/review.md"}
  ]
}"#,
        );

        // when
        let manifest = load_plugin_from_directory(&root);

        // then
        let manifest = manifest.expect("metadata-only commands should not require files");
        assert_eq!(
            manifest
                .commands
                .iter()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>(),
            vec!["sync", "review"]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_rejects_invalid_permissions() {
        let root = temp_dir("manifest-invalid-permissions");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "invalid-permissions",
  "version": "1.0.0",
  "description": "Invalid permission validation",
  "permissions": ["admin"]
}"#,
        );

        let error = load_plugin_from_directory(&root).expect_err("invalid permissions should fail");
        match error {
            PluginError::ManifestValidation(errors) => {
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::InvalidPermission { permission }
                    if permission == "admin"
                )));
            }
            other => panic!("expected manifest validation errors, got {other}"),
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_rejects_invalid_tool_required_permission() {
        let root = temp_dir("manifest-invalid-tool-permission");
        write_file(
            root.join("tools").join("echo.sh").as_path(),
            "#!/bin/sh\ncat\n",
        );
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "invalid-tool-permission",
  "version": "1.0.0",
  "description": "Invalid tool permission validation",
  "tools": [
    {
      "name": "echo_tool",
      "description": "Echo tool",
      "inputSchema": {"type": "object"},
      "command": "./tools/echo.sh",
      "requiredPermission": "admin"
    }
  ]
}"#,
        );

        let error =
            load_plugin_from_directory(&root).expect_err("invalid tool permission should fail");
        match error {
            PluginError::ManifestValidation(errors) => {
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::InvalidToolRequiredPermission {
                        tool_name,
                        permission
                    } if tool_name == "echo_tool" && permission == "admin"
                )));
            }
            other => panic!("expected manifest validation errors, got {other}"),
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn load_plugin_from_directory_accumulates_multiple_validation_errors() {
        let root = temp_dir("manifest-multi-error");
        write_file(
            root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "",
  "version": "1.0.0",
  "description": "",
  "permissions": ["admin"],
  "commands": [
    {"name": "", "description": "", "command": "./commands/missing.sh"}
  ]
}"#,
        );

        let error =
            load_plugin_from_directory(&root).expect_err("multiple manifest errors should fail");
        match error {
            PluginError::ManifestValidation(errors) => {
                assert!(errors.len() >= 4);
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::EmptyField { field } if *field == "name"
                )));
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::EmptyField { field }
                    if *field == "description"
                )));
                assert!(errors.iter().any(|error| matches!(
                    error,
                    PluginManifestValidationError::InvalidPermission { permission }
                    if permission == "admin"
                )));
            }
            other => panic!("expected manifest validation errors, got {other}"),
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn discovers_builtin_and_bundled_plugins() {
        let manager = PluginManager::new(PluginManagerConfig::new(temp_dir("discover")));
        let plugins = manager.list_plugins().expect("plugins should list");
        assert!(plugins
            .iter()
            .any(|plugin| plugin.metadata.kind == PluginKind::Builtin));
        assert!(plugins
            .iter()
            .any(|plugin| plugin.metadata.kind == PluginKind::Bundled));
    }

    #[test]
    fn installs_enables_updates_and_uninstalls_external_plugins() {
        let config_home = temp_dir("home");
        let source_root = temp_dir("source");
        write_external_plugin(&source_root, "demo", "1.0.0");

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        let install = manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");
        assert_eq!(install.plugin_id, "demo@external");
        assert!(manager
            .list_plugins()
            .expect("list plugins")
            .iter()
            .any(|plugin| plugin.metadata.id == "demo@external" && plugin.enabled));

        let hooks = manager.aggregated_hooks().expect("hooks should aggregate");
        assert_eq!(hooks.pre_tool_use.len(), 1);
        assert!(hooks.pre_tool_use[0].contains("pre.sh"));

        manager
            .disable("demo@external")
            .expect("disable should work");
        assert!(manager
            .aggregated_hooks()
            .expect("hooks after disable")
            .is_empty());
        manager.enable("demo@external").expect("enable should work");

        write_external_plugin(&source_root, "demo", "2.0.0");
        let update = manager.update("demo@external").expect("update should work");
        assert_eq!(update.old_version, "1.0.0");
        assert_eq!(update.new_version, "2.0.0");

        manager
            .uninstall("demo@external")
            .expect("uninstall should work");
        assert!(!manager
            .list_plugins()
            .expect("list plugins")
            .iter()
            .any(|plugin| plugin.metadata.id == "demo@external"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn auto_installs_bundled_plugins_into_the_registry() {
        let config_home = temp_dir("bundled-home");
        let bundled_root = temp_dir("bundled-root");
        write_bundled_plugin(&bundled_root.join("starter"), "starter", "0.1.0", false);

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        let manager = PluginManager::new(config);

        let installed = manager
            .list_installed_plugins()
            .expect("bundled plugins should auto-install");
        assert!(installed.iter().any(|plugin| {
            plugin.metadata.id == "starter@bundled"
                && plugin.metadata.kind == PluginKind::Bundled
                && !plugin.enabled
        }));

        let registry = manager.load_registry().expect("registry should exist");
        let record = registry
            .plugins
            .get("starter@bundled")
            .expect("bundled plugin should be recorded");
        assert_eq!(record.kind, PluginKind::Bundled);
        assert!(record.install_path.exists());

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[test]
    fn default_bundled_root_loads_repo_bundles_as_installed_plugins() {
        let config_home = temp_dir("default-bundled-home");
        let manager = PluginManager::new(PluginManagerConfig::new(&config_home));

        let installed = manager
            .list_installed_plugins()
            .expect("default bundled plugins should auto-install");
        assert!(installed
            .iter()
            .any(|plugin| plugin.metadata.id == "example-bundled@bundled"));
        assert!(installed
            .iter()
            .any(|plugin| plugin.metadata.id == "sample-hooks@bundled"));

        let _ = fs::remove_dir_all(config_home);
    }

    #[test]
    fn bundled_sync_prunes_removed_bundled_registry_entries() {
        let config_home = temp_dir("bundled-prune-home");
        let bundled_root = temp_dir("bundled-prune-root");
        let stale_install_path = config_home
            .join("plugins")
            .join("installed")
            .join("stale-bundled-external");
        write_bundled_plugin(&bundled_root.join("active"), "active", "0.1.0", false);
        write_file(
            stale_install_path.join(MANIFEST_RELATIVE_PATH).as_path(),
            r#"{
  "name": "stale",
  "version": "0.1.0",
  "description": "stale bundled plugin"
}"#,
        );

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        config.install_root = Some(config_home.join("plugins").join("installed"));
        let manager = PluginManager::new(config);

        let mut registry = InstalledPluginRegistry::default();
        registry.plugins.insert(
            "stale@bundled".to_string(),
            InstalledPluginRecord {
                kind: PluginKind::Bundled,
                id: "stale@bundled".to_string(),
                name: "stale".to_string(),
                version: "0.1.0".to_string(),
                description: "stale bundled plugin".to_string(),
                install_path: stale_install_path.clone(),
                source: PluginInstallSource::LocalPath {
                    path: bundled_root.join("stale"),
                },
                installed_at_unix_ms: 1,
                updated_at_unix_ms: 1,
                extra: Map::new(),
            },
        );
        manager.store_registry(&registry).expect("store registry");
        manager
            .write_enabled_state("stale@bundled", Some(true))
            .expect("seed bundled enabled state");

        let installed = manager
            .list_installed_plugins()
            .expect("bundled sync should succeed");
        assert!(installed
            .iter()
            .any(|plugin| plugin.metadata.id == "active@bundled"));
        assert!(!installed
            .iter()
            .any(|plugin| plugin.metadata.id == "stale@bundled"));

        let registry = manager.load_registry().expect("load registry");
        assert!(!registry.plugins.contains_key("stale@bundled"));
        assert!(!stale_install_path.exists());

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[test]
    fn installed_plugin_discovery_keeps_registry_entries_outside_install_root() {
        let config_home = temp_dir("registry-fallback-home");
        let bundled_root = temp_dir("registry-fallback-bundled");
        let install_root = config_home.join("plugins").join("installed");
        let external_install_path = temp_dir("registry-fallback-external");
        write_file(
            external_install_path.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "registry-fallback",
  "version": "1.0.0",
  "description": "Registry fallback plugin"
}"#,
        );

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        config.install_root = Some(install_root.clone());
        let manager = PluginManager::new(config);

        let mut registry = InstalledPluginRegistry::default();
        registry.plugins.insert(
            "registry-fallback@external".to_string(),
            InstalledPluginRecord {
                kind: PluginKind::External,
                id: "registry-fallback@external".to_string(),
                name: "registry-fallback".to_string(),
                version: "1.0.0".to_string(),
                description: "Registry fallback plugin".to_string(),
                install_path: external_install_path.clone(),
                source: PluginInstallSource::LocalPath {
                    path: external_install_path.clone(),
                },
                installed_at_unix_ms: 1,
                updated_at_unix_ms: 1,
                extra: Map::new(),
            },
        );
        manager.store_registry(&registry).expect("store registry");
        manager
            .write_enabled_state("stale-external@external", Some(true))
            .expect("seed stale external enabled state");

        let installed = manager
            .list_installed_plugins()
            .expect("registry fallback plugin should load");
        assert!(installed
            .iter()
            .any(|plugin| plugin.metadata.id == "registry-fallback@external"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
        let _ = fs::remove_dir_all(external_install_path);
    }

    #[test]
    fn installed_plugin_discovery_prunes_stale_registry_entries() {
        let config_home = temp_dir("registry-prune-home");
        let bundled_root = temp_dir("registry-prune-bundled");
        let install_root = config_home.join("plugins").join("installed");
        let missing_install_path = temp_dir("registry-prune-missing");

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        config.install_root = Some(install_root);
        let manager = PluginManager::new(config);

        let mut registry = InstalledPluginRegistry::default();
        registry.plugins.insert(
            "stale-external@external".to_string(),
            InstalledPluginRecord {
                kind: PluginKind::External,
                id: "stale-external@external".to_string(),
                name: "stale-external".to_string(),
                version: "1.0.0".to_string(),
                description: "stale external plugin".to_string(),
                install_path: missing_install_path.clone(),
                source: PluginInstallSource::LocalPath {
                    path: missing_install_path.clone(),
                },
                installed_at_unix_ms: 1,
                updated_at_unix_ms: 1,
                extra: Map::new(),
            },
        );
        manager.store_registry(&registry).expect("store registry");

        let installed = manager
            .list_installed_plugins()
            .expect("stale registry entries should be pruned");
        assert!(!installed
            .iter()
            .any(|plugin| plugin.metadata.id == "stale-external@external"));

        let registry = manager.load_registry().expect("load registry");
        assert!(!registry.plugins.contains_key("stale-external@external"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[test]
    fn persists_bundled_plugin_enable_state_across_reloads() {
        let config_home = temp_dir("bundled-state-home");
        let bundled_root = temp_dir("bundled-state-root");
        write_bundled_plugin(&bundled_root.join("starter"), "starter", "0.1.0", false);

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        let mut manager = PluginManager::new(config.clone());

        manager
            .enable("starter@bundled")
            .expect("enable bundled plugin should succeed");
        assert_eq!(
            load_enabled_plugins(&manager.settings_path()).get("starter@bundled"),
            Some(&true)
        );

        let mut reloaded_config = PluginManagerConfig::new(&config_home);
        reloaded_config.bundled_root = Some(bundled_root.clone());
        reloaded_config.enabled_plugins = load_enabled_plugins(&manager.settings_path());
        let reloaded_manager = PluginManager::new(reloaded_config);
        let reloaded = reloaded_manager
            .list_installed_plugins()
            .expect("bundled plugins should still be listed");
        assert!(reloaded
            .iter()
            .any(|plugin| { plugin.metadata.id == "starter@bundled" && plugin.enabled }));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[test]
    fn persists_bundled_plugin_disable_state_across_reloads() {
        let config_home = temp_dir("bundled-disabled-home");
        let bundled_root = temp_dir("bundled-disabled-root");
        write_bundled_plugin(&bundled_root.join("starter"), "starter", "0.1.0", true);

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        let mut manager = PluginManager::new(config);

        manager
            .disable("starter@bundled")
            .expect("disable bundled plugin should succeed");
        assert_eq!(
            load_enabled_plugins(&manager.settings_path()).get("starter@bundled"),
            Some(&false)
        );

        let mut reloaded_config = PluginManagerConfig::new(&config_home);
        reloaded_config.bundled_root = Some(bundled_root.clone());
        reloaded_config.enabled_plugins = load_enabled_plugins(&manager.settings_path());
        let reloaded_manager = PluginManager::new(reloaded_config);
        let reloaded = reloaded_manager
            .list_installed_plugins()
            .expect("bundled plugins should still be listed");
        assert!(reloaded
            .iter()
            .any(|plugin| { plugin.metadata.id == "starter@bundled" && !plugin.enabled }));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[cfg(unix)]
    #[test]
    fn install_records_canonical_absolute_path_for_relative_local_sources() {
        // given
        let config_home = temp_dir("relative-home");
        let source_root = temp_dir("relative-source");
        write_external_plugin(&source_root, "relative-demo", "1.0.0");
        // Reach the source through a relative path from the (unchanged) process cwd.
        let cwd = std::env::current_dir().expect("cwd");
        let mut relative_source = PathBuf::new();
        for _ in cwd.components().skip(1) {
            relative_source.push("..");
        }
        let relative_source =
            relative_source.join(source_root.strip_prefix("/").expect("absolute temp dir"));
        assert!(relative_source.is_relative());
        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));

        // when
        manager
            .install(relative_source.to_str().expect("utf8 path"))
            .expect("install from relative path should succeed");

        // then
        let registry = manager.load_registry().expect("registry should load");
        let record = registry
            .plugins
            .get("relative-demo@external")
            .expect("installed record");
        assert_eq!(
            record.source,
            PluginInstallSource::LocalPath {
                path: fs::canonicalize(&source_root).expect("canonical source"),
            }
        );

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[cfg(unix)]
    #[test]
    fn install_from_a_symlinked_source_keeps_the_link_so_update_follows_it() {
        // given: a "current" symlink pointing at the v1 checkout
        let config_home = temp_dir("symlinked-source-home");
        let sources = temp_dir("symlinked-source");
        write_external_plugin(&sources.join("v1"), "linked-demo", "1.0.0");
        write_external_plugin(&sources.join("v2"), "linked-demo", "2.0.0");
        let current = sources.join("current");
        std::os::unix::fs::symlink(sources.join("v1"), &current).expect("symlink");
        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        manager
            .install(current.to_str().expect("utf8 path"))
            .expect("install from symlink should succeed");

        // when: the link moves on to v2
        fs::remove_file(&current).expect("remove link");
        std::os::unix::fs::symlink(sources.join("v2"), &current).expect("retarget symlink");
        let update = manager
            .update("linked-demo@external")
            .expect("update should succeed");

        // then
        assert_eq!(update.new_version, "2.0.0");
        let registry = manager.load_registry().expect("registry should load");
        assert_eq!(
            registry.plugins["linked-demo@external"].source,
            PluginInstallSource::LocalPath {
                path: fs::canonicalize(&sources)
                    .expect("canonical sources")
                    .join("current"),
            }
        );

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(sources);
    }

    #[test]
    fn registry_rewrites_preserve_unknown_keys() {
        // given
        let config_home = temp_dir("registry-unknown-keys-home");
        let first_source = temp_dir("registry-unknown-keys-first");
        let second_source = temp_dir("registry-unknown-keys-second");
        write_external_plugin(&first_source, "first", "1.0.0");
        write_external_plugin(&second_source, "second", "1.0.0");
        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        manager
            .install(first_source.to_str().expect("utf8 path"))
            .expect("first install");
        let registry_path = manager.registry_path();
        let mut stored: Value =
            serde_json::from_str(&fs::read_to_string(&registry_path).expect("registry"))
                .expect("registry json");
        stored["schemaVersion"] = Value::from(2);
        stored["plugins"]["first@external"]["marketplaceUrl"] =
            Value::from("https://plugins.example/first");
        fs::write(&registry_path, stored.to_string()).expect("seed unknown keys");

        // when
        manager
            .install(second_source.to_str().expect("utf8 path"))
            .expect("second install rewrites the registry");

        // then
        let rewritten: Value =
            serde_json::from_str(&fs::read_to_string(&registry_path).expect("registry"))
                .expect("registry json");
        assert_eq!(rewritten["schemaVersion"], 2);
        assert_eq!(
            rewritten["plugins"]["first@external"]["marketplaceUrl"],
            "https://plugins.example/first"
        );
        assert!(rewritten["plugins"]["second@external"].is_object());

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(first_source);
        let _ = fs::remove_dir_all(second_source);
    }

    #[test]
    fn settings_updates_are_atomic_and_use_unique_temp_files() {
        // given
        let root = temp_dir("settings-atomic");
        let settings_path = root.join(SETTINGS_FILE_NAME);
        write_file(&settings_path, r#"{"model":"opus","custom":{"keep":true}}"#);
        let padding = "p".repeat(512 * 1024);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let settings_path = settings_path.clone();
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut torn_reads = 0_usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok(contents) = fs::read_to_string(&settings_path) {
                        if serde_json::from_str::<Value>(&contents).is_err() {
                            torn_reads += 1;
                        }
                    }
                }
                torn_reads
            })
        };

        // when
        let writers = (0..4)
            .map(|writer| {
                let settings_path = settings_path.clone();
                let padding = padding.clone();
                std::thread::spawn(move || {
                    (0..25)
                        .map(|round| {
                            update_settings_json(&settings_path, |root| {
                                root.insert("padding".to_string(), Value::from(padding.as_str()));
                                ensure_object(root, "enabledPlugins").insert(
                                    format!("writer-{writer}@external"),
                                    Value::Bool(round % 2 == 0),
                                );
                            })
                            .map_err(|error| error.to_string())
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        let results = writers
            .into_iter()
            .flat_map(|writer| writer.join().expect("writer thread"))
            .collect::<Vec<_>>();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let torn_reads = reader.join().expect("reader thread");

        // then
        assert!(
            results.iter().all(Result::is_ok),
            "concurrent writers must not clobber each other's temp file: {:?}",
            results.iter().find(|result| result.is_err())
        );
        assert_eq!(torn_reads, 0, "readers must never observe a partial file");
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).expect("settings"))
                .expect("settings json");
        assert_eq!(settings["model"], "opus");
        assert_eq!(settings["custom"]["keep"], true);
        let leftovers = fs::read_dir(&root)
            .expect("settings dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != SETTINGS_FILE_NAME)
            .collect::<Vec<_>>();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn settings_updates_write_through_symlinks_and_keep_permissions() {
        use std::os::unix::fs::PermissionsExt;

        // given
        let root = temp_dir("settings-symlink");
        let dotfiles = root.join("dotfiles");
        let real_settings = dotfiles.join("claw-settings.json");
        write_file(&real_settings, r#"{"model":"opus"}"#);
        fs::set_permissions(&real_settings, fs::Permissions::from_mode(0o600)).expect("chmod");
        let config_home = root.join("config");
        fs::create_dir_all(&config_home).expect("config home");
        let settings_path = config_home.join(SETTINGS_FILE_NAME);
        std::os::unix::fs::symlink(&real_settings, &settings_path).expect("symlink");

        // when
        update_settings_json(&settings_path, |root| {
            ensure_object(root, "enabledPlugins")
                .insert("demo@external".to_string(), Value::Bool(true));
        })
        .expect("update through symlink");

        // then
        assert!(fs::symlink_metadata(&settings_path)
            .expect("settings metadata")
            .file_type()
            .is_symlink());
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&real_settings).expect("settings"))
                .expect("settings json");
        assert_eq!(settings["model"], "opus");
        assert_eq!(settings["enabledPlugins"]["demo@external"], true);
        assert_eq!(
            fs::metadata(&real_settings)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_temp_files_are_never_more_readable_than_the_target() {
        use std::os::unix::fs::PermissionsExt;

        // given: a settings file locked down because it holds secrets
        let root = temp_dir("settings-temp-mode");
        let settings_path = root.join(SETTINGS_FILE_NAME);
        write_file(&settings_path, r#"{"env":{"API_KEY":"secret"}}"#);
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600)).expect("chmod");
        let temp_path = root.join(".settings.json.probe.tmp");
        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;

        // when: the temp file is created, before any contents are written into it
        let temp_file = create_atomic_temp_file(&settings_path, &temp_path).expect("temp file");

        // then: nobody else can open it (an fd opened now would see the later writes)
        assert_eq!(mode(&temp_path), 0o600);
        drop(temp_file);
        fs::remove_file(&temp_path).expect("remove probe");
        update_settings_json(&settings_path, |root| {
            ensure_object(root, "enabledPlugins")
                .insert("demo@external".to_string(), Value::Bool(true));
        })
        .expect("settings update");
        assert_eq!(mode(&settings_path), 0o600);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn validates_plugin_source_before_install() {
        let config_home = temp_dir("validate-home");
        let source_root = temp_dir("validate-source");
        write_external_plugin(&source_root, "validator", "1.0.0");
        let manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        let manifest = manager
            .validate_plugin_source(source_root.to_str().expect("utf8 path"))
            .expect("manifest should validate");
        assert_eq!(manifest.name, "validator");
        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn plugin_registry_tracks_enabled_state_and_lookup() {
        let config_home = temp_dir("registry-home");
        let source_root = temp_dir("registry-source");
        write_external_plugin(&source_root, "registry-demo", "1.0.0");

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");
        manager
            .disable("registry-demo@external")
            .expect("disable should succeed");

        let registry = manager.plugin_registry().expect("registry should build");
        let plugin = registry
            .get("registry-demo@external")
            .expect("installed plugin should be discoverable");
        assert_eq!(plugin.metadata().name, "registry-demo");
        assert!(!plugin.is_enabled());
        assert!(registry.contains("registry-demo@external"));
        assert!(!registry.contains("missing@external"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn plugin_registry_report_collects_load_failures_without_dropping_valid_plugins() {
        // given
        let config_home = temp_dir("report-home");
        let external_root = temp_dir("report-external");
        write_external_plugin(&external_root.join("valid"), "valid-report", "1.0.0");
        write_broken_plugin(&external_root.join("broken"), "broken-report");

        let mut config = PluginManagerConfig::new(&config_home);
        config.external_dirs = vec![external_root.clone()];
        let manager = PluginManager::new(config);

        // when
        let report = manager
            .plugin_registry_report()
            .expect("report should tolerate invalid external plugins");

        // then
        assert!(report.registry().contains("valid-report@external"));
        assert_eq!(report.failures().len(), 1);
        assert_eq!(report.failures()[0].kind, PluginKind::External);
        assert!(report.failures()[0]
            .plugin_root
            .ends_with(Path::new("broken")));
        assert!(report.failures()[0]
            .error()
            .to_string()
            .contains("does not exist"));

        let error = manager
            .plugin_registry()
            .expect_err("strict registry should surface load failures");
        match error {
            PluginError::LoadFailures(failures) => {
                assert_eq!(failures.len(), 1);
                assert!(failures[0].plugin_root.ends_with(Path::new("broken")));
            }
            other => panic!("expected load failures, got {other}"),
        }

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(external_root);
    }

    #[test]
    fn plugin_registry_report_marks_external_directory_plugins() {
        // given
        let config_home = temp_dir("external-marker-home");
        let external_root = temp_dir("external-marker-dir");
        let source_root = temp_dir("external-marker-source");
        write_external_plugin(&external_root.join("in-place"), "in-place", "1.0.0");
        write_external_plugin(&source_root, "installed", "1.0.0");
        let mut config = PluginManagerConfig::new(&config_home);
        config.external_dirs = vec![external_root.clone()];
        let mut manager = PluginManager::new(config);
        manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");

        // when
        let report = manager.plugin_registry_report().expect("report");

        // then
        assert!(report.is_external_directory_plugin("in-place@external"));
        assert!(!report.is_external_directory_plugin("installed@external"));
        assert!(report.registry().contains("installed@external"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(external_root);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn installed_plugin_registry_report_collects_load_failures_from_install_root() {
        // given
        let config_home = temp_dir("installed-report-home");
        let bundled_root = temp_dir("installed-report-bundled");
        let install_root = config_home.join("plugins").join("installed");
        write_external_plugin(&install_root.join("valid"), "installed-valid", "1.0.0");
        write_broken_plugin(&install_root.join("broken"), "installed-broken");

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        config.install_root = Some(install_root);
        let manager = PluginManager::new(config);

        // when
        let report = manager
            .installed_plugin_registry_report()
            .expect("installed report should tolerate invalid installed plugins");

        // then
        assert!(report.registry().contains("installed-valid@external"));
        assert_eq!(report.failures().len(), 1);
        assert!(report.failures()[0]
            .plugin_root
            .ends_with(Path::new("broken")));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[test]
    fn enable_and_disable_ignore_unrelated_broken_plugins() {
        // given
        let config_home = temp_dir("toggle-broken-home");
        let source_root = temp_dir("toggle-broken-source");
        write_external_plugin(&source_root, "healthy", "1.0.0");
        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");
        write_broken_plugin(
            &manager.install_root().join("broken-disabled"),
            "broken-disabled",
        );

        // when
        let disabled = manager.disable("healthy@external");
        let enabled = manager.enable("healthy@external");
        let report = manager
            .plugin_registry_report()
            .expect("report should build");

        // then
        assert!(disabled.is_ok(), "{disabled:?}");
        assert!(enabled.is_ok(), "{enabled:?}");
        assert!(report.registry().contains("healthy@external"));
        assert_eq!(report.failures().len(), 1);
        assert!(report.failures()[0]
            .plugin_root
            .ends_with(Path::new("broken-disabled")));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn broken_plugins_can_be_disabled_by_id_and_are_flagged_while_enabled() {
        // given: an enabled guard plugin whose hook file has gone missing, and a
        // broken plugin that is disabled anyway
        let config_home = temp_dir("broken-toggle-by-id-home");
        let external_dir = temp_dir("broken-toggle-by-id-external");
        write_broken_plugin(&external_dir.join("guard"), "guard");
        write_broken_plugin(&external_dir.join("idle"), "idle");
        let mut config = PluginManagerConfig::new(&config_home);
        config.external_dirs = vec![external_dir.clone()];
        config
            .enabled_plugins
            .insert("guard@external".to_string(), true);
        let mut manager = PluginManager::new(config);
        let is_inactive = |report: &PluginRegistryReport, plugin_id: &str| {
            report
                .failures()
                .iter()
                .find(|failure| failure.plugin_id() == Some(plugin_id))
                .unwrap_or_else(|| panic!("failure for {plugin_id}"))
                .is_enabled_but_inactive()
        };

        // when
        let before = manager.plugin_registry_report().expect("report");
        let enabled = manager.enable("idle@external");
        let disabled = manager.disable("guard@external");
        let after = manager.plugin_registry_report().expect("report");

        // then
        assert!(is_inactive(&before, "guard@external"));
        assert!(!is_inactive(&before, "idle@external"));
        assert!(
            matches!(&enabled, Err(PluginError::CommandFailed(message)) if message.contains("fails to load")),
            "{enabled:?}"
        );
        assert!(disabled.is_ok(), "{disabled:?}");
        assert_eq!(
            read_json(&manager.settings_path())["enabledPlugins"]["guard@external"],
            false
        );
        assert!(
            !is_inactive(&after, "guard@external"),
            "once disabled, the broken plugin is only reported"
        );

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(external_dir);
    }

    #[test]
    fn an_installed_plugin_that_breaks_is_reported_once_under_its_recorded_id() {
        // given: an installed (and therefore enabled) plugin whose hook file is deleted
        let config_home = temp_dir("installed-breaks-home");
        let source_root = temp_dir("installed-breaks-source");
        write_external_plugin(&source_root, "fragile", "1.0.0");
        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        let install = manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");
        fs::remove_file(install.install_path.join("hooks").join("pre.sh")).expect("break hook");

        // when
        let report = manager.plugin_registry_report().expect("report");

        // then
        let failures = report
            .failures()
            .iter()
            .filter(|failure| failure.plugin_root == install.install_path)
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].plugin_id(), Some("fragile@external"));
        assert!(failures[0].is_enabled_but_inactive());

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    fn scoped_manager(root: &Path, project_settings: &str, with_local: bool) -> PluginManager {
        let bundled_root = root.join("bundled");
        write_bundled_plugin(&bundled_root.join("starter"), "starter", "0.1.0", false);
        write_file(
            &root.join("project").join("settings.json"),
            project_settings,
        );
        let mut config = PluginManagerConfig::new(root.join("home"));
        config.bundled_root = Some(bundled_root);
        config.override_settings_paths = vec![
            root.join("project").join("settings.json"),
            root.join("project").join("settings.local.json"),
        ];
        config.local_settings_path =
            with_local.then(|| root.join("project").join("settings.local.json"));
        PluginManager::new(config)
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).expect("settings file")).expect("json")
    }

    #[test]
    fn plugin_toggles_write_the_local_scope_when_a_project_pin_would_win() {
        // given
        let root = temp_dir("scope-local");
        let mut manager = scoped_manager(
            &root,
            r#"{"enabledPlugins":{"starter@bundled":true}}"#,
            true,
        );

        // when
        let disabled = manager.disable("starter@bundled").expect("disable");
        let enabled = manager.enable("starter@bundled").expect("enable");

        // then
        let local = root.join("project").join("settings.local.json");
        assert_eq!(disabled.settings_path, local);
        assert_eq!(disabled.overridden_by, None);
        assert_eq!(
            enabled.settings_path, local,
            "the local entry now pins the state, so it keeps being the one to update"
        );
        assert_eq!(read_json(&local)["enabledPlugins"]["starter@bundled"], true);
        assert_eq!(
            read_json(&root.join("project").join("settings.json"))["enabledPlugins"]
                ["starter@bundled"],
            true
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plugin_toggles_report_an_override_when_no_local_scope_is_available() {
        // given
        let root = temp_dir("scope-report");
        let mut manager = scoped_manager(
            &root,
            r#"{"enabledPlugins":{"starter@bundled":true}}"#,
            false,
        );

        // when
        let disabled = manager.disable("starter@bundled").expect("disable");
        let enabled = manager.enable("starter@bundled").expect("enable");

        // then
        assert_eq!(disabled.settings_path, manager.settings_path());
        assert_eq!(
            disabled.overridden_by,
            Some(root.join("project").join("settings.json"))
        );
        assert_eq!(
            enabled.overridden_by, None,
            "the project pin agrees with enable, so nothing overrides it"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plugin_toggles_use_plugins_enabled_when_a_scope_defines_it() {
        // given
        let root = temp_dir("scope-plugins-enabled");
        let mut manager = scoped_manager(
            &root,
            r#"{"plugins":{"enabled":{"other@external":true}}}"#,
            true,
        );

        // when
        let enabled = manager.enable("starter@bundled").expect("enable");

        // then
        assert_eq!(enabled.settings_path, manager.settings_path());
        let user = read_json(&manager.settings_path());
        assert_eq!(user["plugins"]["enabled"]["starter@bundled"], true);
        assert!(user.get("enabledPlugins").is_none(), "{user}");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plugin_toggles_use_plugins_enabled_when_a_base_scope_defines_it() {
        // given: only the legacy user file (merged before settings.json) uses it
        let root = temp_dir("scope-base-plugins-enabled");
        let legacy = root.join("legacy.claw.json");
        write_file(
            &legacy,
            r#"{"plugins":{"enabled":{"other@external":true}}}"#,
        );
        let mut manager = scoped_manager(&root, "{}", true);
        manager.config.base_settings_paths = vec![legacy.clone()];

        // when
        let disabled = manager.disable("starter@bundled").expect("disable");

        // then
        assert_eq!(disabled.settings_path, manager.settings_path());
        let user = read_json(&manager.settings_path());
        assert_eq!(user["plugins"]["enabled"]["starter@bundled"], false);
        assert!(user.get("enabledPlugins").is_none(), "{user}");
        assert_eq!(
            fs::read_to_string(&legacy).expect("legacy"),
            r#"{"plugins":{"enabled":{"other@external":true}}}"#,
            "the lower-precedence file is only read"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn broken_bundled_plugin_sources_are_reported_instead_of_aborting() {
        // given
        let config_home = temp_dir("bundled-broken-home");
        let bundled_root = temp_dir("bundled-broken-root");
        write_bundled_plugin(&bundled_root.join("starter"), "starter", "0.1.0", false);
        write_bundled_plugin(&bundled_root.join("helper"), "helper", "0.1.0", false);
        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        let manager = PluginManager::new(config);
        manager
            .plugin_registry_report()
            .expect("initial bundled sync should succeed");
        // A later bundled release ships a broken copy of `helper`.
        write_broken_plugin(&bundled_root.join("helper"), "helper");

        // when
        let report = manager
            .plugin_registry_report()
            .expect("a broken bundled source must not abort discovery");
        let installed = manager
            .installed_plugin_registry_report()
            .expect("installed report should build");

        // then
        assert!(report.registry().contains("starter@bundled"));
        assert!(
            report.registry().contains("helper@bundled"),
            "the previously synced copy of helper keeps working"
        );
        assert!(report
            .failures()
            .iter()
            .any(|failure| failure.plugin_root == bundled_root.join("helper")));
        assert!(installed
            .failures()
            .iter()
            .any(|failure| failure.plugin_root == bundled_root.join("helper")));
        assert!(manager
            .load_registry()
            .expect("registry")
            .plugins
            .contains_key("helper@bundled"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[test]
    fn rejects_plugin_sources_with_missing_hook_paths() {
        // given
        let config_home = temp_dir("broken-home");
        let source_root = temp_dir("broken-source");
        write_broken_plugin(&source_root, "broken");

        let manager = PluginManager::new(PluginManagerConfig::new(&config_home));

        // when
        let error = manager
            .validate_plugin_source(source_root.to_str().expect("utf8 path"))
            .expect_err("missing hook file should fail validation");

        // then
        assert!(error.to_string().contains("does not exist"));

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        let install_error = manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect_err("install should reject invalid hook paths");
        assert!(install_error.to_string().contains("does not exist"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn rejects_plugin_sources_with_missing_failure_hook_paths() {
        // given
        let config_home = temp_dir("broken-failure-home");
        let source_root = temp_dir("broken-failure-source");
        write_broken_failure_hook_plugin(&source_root, "broken-failure");

        let manager = PluginManager::new(PluginManagerConfig::new(&config_home));

        // when
        let error = manager
            .validate_plugin_source(source_root.to_str().expect("utf8 path"))
            .expect_err("missing failure hook file should fail validation");

        // then
        assert!(error.to_string().contains("does not exist"));

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        let install_error = manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect_err("install should reject invalid failure hook paths");
        assert!(install_error.to_string().contains("does not exist"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[test]
    fn plugin_registry_runs_initialize_and_shutdown_for_enabled_plugins() {
        let config_home = temp_dir("lifecycle-home");
        let source_root = temp_dir("lifecycle-source");
        let _ = write_lifecycle_plugin(&source_root, "lifecycle-demo", "1.0.0");

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        let install = manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");
        let log_path = install.install_path.join("lifecycle.log");

        let registry = manager.plugin_registry().expect("registry should build");
        registry.initialize().expect("init should succeed");
        registry.shutdown().expect("shutdown should succeed");

        let log = fs::read_to_string(&log_path).expect("lifecycle log should exist");
        assert_eq!(log, "init\nshutdown\n");

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    fn lifecycle_registry(root: &Path, log: &Path, failing: &[(&str, &str)]) -> PluginRegistry {
        let plugins = ["alpha", "bravo", "charlie"]
            .into_iter()
            .map(|name| {
                let plugin_root = root.join(name);
                for phase in ["init", "shutdown"] {
                    let exit = if failing.contains(&(name, phase)) {
                        "exit 1"
                    } else {
                        "exit 0"
                    };
                    write_file(
                        &plugin_root.join("lifecycle").join(format!("{phase}.sh")),
                        &format!(
                            "#!/bin/sh\nprintf '{phase} {name}\\n' >> '{}'\n{exit}\n",
                            log.display()
                        ),
                    );
                }
                write_file(
                    &plugin_root.join(MANIFEST_FILE_NAME),
                    &format!(
                        r#"{{"name":"{name}","version":"1.0.0","description":"lifecycle order","lifecycle":{{"Init":["./lifecycle/init.sh"],"Shutdown":["./lifecycle/shutdown.sh"]}}}}"#
                    ),
                );
                let definition = load_plugin_definition(
                    &plugin_root,
                    PluginKind::External,
                    plugin_root.display().to_string(),
                    EXTERNAL_MARKETPLACE,
                )
                .expect("lifecycle plugin should load");
                RegisteredPlugin::new(definition, true)
            })
            .collect();
        PluginRegistry::new(plugins)
    }

    #[test]
    fn plugin_registry_shutdown_runs_every_plugin_and_aggregates_failures() {
        // given
        let root = temp_dir("lifecycle-shutdown-all");
        let log = root.join("lifecycle.log");
        let registry = lifecycle_registry(&root, &log, &[("bravo", "shutdown")]);

        // when
        let error = registry
            .shutdown()
            .expect_err("failing shutdown should be reported");

        // then
        assert!(error.to_string().contains("bravo@external"), "{error}");
        assert_eq!(
            fs::read_to_string(&log).expect("log"),
            "shutdown charlie\nshutdown bravo\nshutdown alpha\n"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn plugin_registry_initialize_failure_shuts_down_already_initialized_plugins() {
        // given
        let root = temp_dir("lifecycle-init-rollback");
        let log = root.join("lifecycle.log");
        let registry = lifecycle_registry(&root, &log, &[("bravo", "init")]);

        // when
        let error = registry
            .initialize()
            .expect_err("failing init should be reported");

        // then
        assert!(error.to_string().contains("bravo@external"), "{error}");
        assert_eq!(
            fs::read_to_string(&log).expect("log"),
            "init alpha\ninit bravo\nshutdown alpha\n",
            "alpha was initialized and must be shut down; charlie never started"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn aggregates_and_executes_plugin_tools() {
        let config_home = temp_dir("tool-home");
        let source_root = temp_dir("tool-source");
        write_tool_plugin(&source_root, "tool-demo", "1.0.0");

        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");

        let tools = manager.aggregated_tools().expect("tools should aggregate");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].definition().name, "plugin_echo");
        assert_eq!(tools[0].required_permission(), "workspace-write");

        let output = tools[0]
            .execute(&serde_json::json!({ "message": "hello" }))
            .expect("plugin tool should execute");
        let payload: Value = serde_json::from_str(&output).expect("valid json");
        assert_eq!(payload["plugin"], "tool-demo@external");
        assert_eq!(payload["tool"], "plugin_echo");
        assert_eq!(payload["input"]["message"], "hello");

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;

        write_file(path, contents);
        let mut permissions = fs::metadata(path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("chmod");
    }

    #[cfg(unix)]
    fn script_tool(root: &Path, name: &str, script: &str) -> PluginTool {
        let script_path = root.join("tools").join(format!("{name}.sh"));
        write_executable(&script_path, script);
        PluginTool::new(
            "io-demo@external",
            "io-demo",
            PluginToolDefinition {
                name: name.to_string(),
                description: None,
                input_schema: serde_json::json!({ "type": "object" }),
            },
            script_path.display().to_string(),
            Vec::new(),
            PluginToolPermission::WorkspaceWrite,
            Some(root.to_path_buf()),
        )
    }

    #[cfg(unix)]
    fn execute_with_deadline(tool: &PluginTool, input: &Value) -> Result<String, String> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let tool = tool.clone();
        let input = input.clone();
        std::thread::spawn(move || {
            let _ = sender.send(tool.execute(&input).map_err(|error| error.to_string()));
        });
        receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|_| Err("plugin tool did not finish (pipe deadlock)".to_string()))
    }

    #[cfg(unix)]
    #[test]
    fn plugin_tools_survive_large_inputs_and_tools_that_ignore_stdin() {
        // given
        let root = temp_dir("tool-io");
        let reader = script_tool(
            &root,
            "reader",
            "#!/bin/sh\nprintf '%s:%s' \"${CLAWD_TOOL_INPUT_OMITTED:-0}\" \"$(wc -c)\"\n",
        );
        let ignorer = script_tool(&root, "ignorer", "#!/bin/sh\nprintf 'ignored stdin'\n");
        let chatty = script_tool(
            &root,
            "chatty",
            "#!/bin/sh\nhead -c 262144 /dev/zero | tr '\\0' 'y'\ncat >/dev/null\n",
        );
        let small = serde_json::json!({ "content": "hello" });
        let medium = serde_json::json!({ "content": "m".repeat(100 * 1024) });
        let huge = serde_json::json!({ "content": "x".repeat(512 * 1024) });

        // when
        let small_output = execute_with_deadline(&reader, &small);
        let huge_output = execute_with_deadline(&reader, &huge);
        let ignored_output = execute_with_deadline(&ignorer, &medium);
        let chatty_output = execute_with_deadline(&chatty, &medium);

        // then
        assert_eq!(
            small_output,
            Ok(format!("0:{}", small.to_string().len())),
            "small inputs keep CLAWD_TOOL_INPUT and still arrive on stdin"
        );
        assert_eq!(
            huge_output,
            Ok(format!("1:{}", huge.to_string().len())),
            "inputs above the env cap are flagged and delivered on stdin only"
        );
        assert_eq!(ignored_output, Ok("ignored stdin".to_string()));
        assert_eq!(chatty_output.map(|output| output.len()), Ok(262_144));

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn aggregated_hooks_are_shell_safe_for_spaced_and_non_executable_paths() {
        // given
        let config_home = temp_dir("hook quoting home");
        let source_root = temp_dir("hook quoting source");
        write_file(
            &source_root.join("hooks").join("plain hook.sh"),
            "printf 'plain hook ran'\n",
        );
        write_executable(
            &source_root.join("hooks").join("it's python.py"),
            "#!/usr/bin/env python3\nimport sys\nsys.stdout.write('python hook ran')\n",
        );
        write_file(
            &source_root.join(MANIFEST_FILE_NAME),
            r#"{"name":"quoting","version":"1.0.0","description":"hook quoting","hooks":{"PreToolUse":["./hooks/plain hook.sh","./hooks/it's python.py"]}}"#,
        );
        let mut manager = PluginManager::new(PluginManagerConfig::new(&config_home));
        manager
            .install(source_root.to_str().expect("utf8 path"))
            .expect("install should succeed");

        // when
        let hooks = manager.aggregated_hooks().expect("hooks should aggregate");

        // then
        assert_eq!(hooks.pre_tool_use.len(), 2);
        for (command, expected) in hooks
            .pre_tool_use
            .iter()
            .zip(["plain hook ran", "python hook ran"])
        {
            // The runtime hook runner executes plugin hooks through `sh -c`.
            let output = Command::new("sh")
                .arg("-c")
                .arg(command)
                .output()
                .expect("sh should start");
            assert!(
                output.status.success(),
                "`{command}` failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        }

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(source_root);
    }

    #[cfg(unix)]
    #[test]
    fn lifecycle_path_commands_run_executables_directly_and_scripts_through_sh() {
        // given
        let root = temp_dir("lifecycle direct exec");
        write_executable(
            &root.join("lifecycle").join("init.py"),
            "#!/usr/bin/env python3\nwith open('lifecycle.log', 'a') as log:\n    log.write('init python\\n')\n",
        );
        // Executable but without a shebang: exec(2) refuses it (ENOEXEC); a shell
        // runs such a file as a shell script, as `sh <path>` did before.
        write_executable(
            &root.join("lifecycle").join("init no shebang.sh"),
            "printf 'init no shebang\\n' >> lifecycle.log\n",
        );
        write_file(
            &root.join("lifecycle").join("shutdown.sh"),
            "printf 'shutdown sh\\n' >> lifecycle.log\n",
        );
        write_file(
            &root.join(MANIFEST_FILE_NAME),
            r#"{"name":"direct","version":"1.0.0","description":"direct exec","lifecycle":{"Init":["./lifecycle/init.py","./lifecycle/init no shebang.sh"],"Shutdown":["./lifecycle/shutdown.sh"]}}"#,
        );
        let definition = load_plugin_definition(
            &root,
            PluginKind::External,
            root.display().to_string(),
            EXTERNAL_MARKETPLACE,
        )
        .expect("plugin should load");
        let registry = PluginRegistry::new(vec![RegisteredPlugin::new(definition, true)]);

        // when
        let init = registry.initialize();
        let shutdown = registry.shutdown();

        // then
        assert!(init.is_ok(), "{init:?}");
        assert!(shutdown.is_ok(), "{shutdown:?}");
        assert_eq!(
            fs::read_to_string(root.join("lifecycle.log")).expect("log"),
            "init python\ninit no shebang\nshutdown sh\n"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn list_installed_plugins_scans_install_root_without_registry_entries() {
        let config_home = temp_dir("installed-scan-home");
        let bundled_root = temp_dir("installed-scan-bundled");
        let install_root = config_home.join("plugins").join("installed");
        let installed_plugin_root = install_root.join("scan-demo");
        write_file(
            installed_plugin_root.join(MANIFEST_FILE_NAME).as_path(),
            r#"{
  "name": "scan-demo",
  "version": "1.0.0",
  "description": "Scanned from install root"
}"#,
        );

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        config.install_root = Some(install_root);
        let manager = PluginManager::new(config);

        let installed = manager
            .list_installed_plugins()
            .expect("installed plugins should scan directories");
        assert!(installed
            .iter()
            .any(|plugin| plugin.metadata.id == "scan-demo@external"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }

    #[test]
    fn list_installed_plugins_scans_packaged_manifests_in_install_root() {
        let config_home = temp_dir("installed-packaged-scan-home");
        let bundled_root = temp_dir("installed-packaged-scan-bundled");
        let install_root = config_home.join("plugins").join("installed");
        let installed_plugin_root = install_root.join("scan-packaged");
        write_file(
            installed_plugin_root.join(MANIFEST_RELATIVE_PATH).as_path(),
            r#"{
  "name": "scan-packaged",
  "version": "1.0.0",
  "description": "Packaged manifest in install root"
}"#,
        );

        let mut config = PluginManagerConfig::new(&config_home);
        config.bundled_root = Some(bundled_root.clone());
        config.install_root = Some(install_root);
        let manager = PluginManager::new(config);

        let installed = manager
            .list_installed_plugins()
            .expect("installed plugins should scan packaged manifests");
        assert!(installed
            .iter()
            .any(|plugin| plugin.metadata.id == "scan-packaged@external"));

        let _ = fs::remove_dir_all(config_home);
        let _ = fs::remove_dir_all(bundled_root);
    }
}
