use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::process::Stdio;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

use crate::config::{McpTransport, RuntimeConfig, ScopedMcpServerConfig};
use crate::hooks::HookAbortSignal;
use crate::mcp::mcp_tool_name;
use crate::mcp_client::{McpClientBootstrap, McpClientTransport, McpStdioTransport};

// Unit tests spawn real Python servers, often while the whole workspace builds and tests in
// parallel; sub-second limits made them flaky. Tests that need to hit a timeout set short limits
// explicitly through `McpServerManager::with_request_timeouts`.
#[cfg(test)]
const MCP_INITIALIZE_TIMEOUT_MS: u64 = 5_000;
#[cfg(not(test))]
const MCP_INITIALIZE_TIMEOUT_MS: u64 = 10_000;

#[cfg(test)]
const MCP_LIST_TOOLS_TIMEOUT_MS: u64 = 5_000;
#[cfg(not(test))]
const MCP_LIST_TOOLS_TIMEOUT_MS: u64 = 30_000;

/// How long a server gets, once a tool call was cancelled, to take the `notifications/cancelled`
/// and answer a `ping`. A server that does not (it is still busy with the cancelled call, or
/// hangs) is restarted, so the next call does not queue behind the cancelled one.
const MCP_CANCEL_GRACE_MS: u64 = 1_000;

/// `reason` of the `notifications/cancelled` sent for a request the user cancelled (Ctrl-C).
const MCP_CANCEL_REASON: &str = "cancelled by user";

/// Request ids remembered per server after their cancellation, so that a late answer is skipped.
/// Ids only grow, so the oldest entries are the ones that matter least.
const MAX_REMEMBERED_CANCELLED_REQUESTS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(u64),
    String(String),
    Null,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcRequest<T = JsonValue> {
    pub jsonrpc: String,
    pub id: JsonRpcId,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<T>,
}

impl<T> JsonRpcRequest<T> {
    #[must_use]
    pub fn new(id: JsonRpcId, method: impl Into<String>, params: Option<T>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcResponse<T = JsonValue> {
    pub jsonrpc: String,
    pub id: JsonRpcId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpInitializeParams {
    pub protocol_version: String,
    pub capabilities: JsonValue,
    pub client_info: McpInitializeClientInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpInitializeClientInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpInitializeResult {
    pub protocol_version: String,
    pub capabilities: JsonValue,
    pub server_info: McpInitializeServerInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpInitializeServerInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpListToolsParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "inputSchema", skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<JsonValue>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpListToolsResult {
    pub tools: Vec<McpTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolCallParams {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<JsonValue>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpToolCallContent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub data: BTreeMap<String, JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpToolCallResult {
    #[serde(default)]
    pub content: Vec<McpToolCallContent>,
    #[serde(default)]
    pub structured_content: Option<JsonValue>,
    #[serde(default)]
    pub is_error: Option<bool>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpListResourcesParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpResource {
    pub uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<JsonValue>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpListResourcesResult {
    pub resources: Vec<McpResource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct McpReadResourceParams {
    pub uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpResourceContents {
    pub uri: String,
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpReadResourceResult {
    pub contents: Vec<McpResourceContents>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ManagedMcpTool {
    pub server_name: String,
    pub qualified_name: String,
    pub raw_name: String,
    pub tool: McpTool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedMcpServer {
    pub server_name: String,
    pub transport: McpTransport,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpDiscoveryFailure {
    pub server_name: String,
    pub error: String,
}

/// A configured server that was deliberately not started (for example a server from a workspace
/// settings file the user has not approved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedMcpServer {
    pub server_name: String,
    pub reason: String,
}

/// Two discovered tools whose names normalize to the same qualified tool name. The first one (in
/// server-name order, then in the order its server listed them) keeps the name; the other one
/// is not routed and not offered to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolNameCollision {
    pub qualified_name: String,
    pub kept_server: String,
    pub kept_tool: String,
    pub dropped_server: String,
    pub dropped_tool: String,
}

impl std::fmt::Display for McpToolNameCollision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "MCP tool `{}` of server `{}` is unavailable: its name `{}` collides with tool `{}` of \
             server `{}` once names are normalized; rename one of the servers or tools",
            self.dropped_tool,
            self.dropped_server,
            self.qualified_name,
            self.kept_tool,
            self.kept_server
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpToolDiscoveryReport {
    pub tools: Vec<ManagedMcpTool>,
    pub failed_servers: Vec<McpDiscoveryFailure>,
    pub unsupported_servers: Vec<UnsupportedMcpServer>,
    pub skipped_servers: Vec<SkippedMcpServer>,
    pub name_collisions: Vec<McpToolNameCollision>,
}

#[derive(Debug)]
pub enum McpServerManagerError {
    Io(io::Error),
    Transport {
        server_name: String,
        method: &'static str,
        source: io::Error,
    },
    JsonRpc {
        server_name: String,
        method: &'static str,
        error: JsonRpcError,
    },
    InvalidResponse {
        server_name: String,
        method: &'static str,
        details: String,
    },
    Timeout {
        server_name: String,
        method: &'static str,
        timeout_ms: u64,
    },
    UnknownTool {
        qualified_name: String,
    },
    UnknownServer {
        server_name: String,
    },
    /// The turn's abort signal (Ctrl-C) fired before the server answered `method`.
    Cancelled {
        server_name: String,
        method: &'static str,
    },
}

impl McpServerManagerError {
    /// Whether the request was given up because the user cancelled the turn.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }
}

impl std::fmt::Display for McpServerManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Transport {
                server_name,
                method,
                source,
            } => write!(
                f,
                "MCP server `{server_name}` transport failed during {method}: {source}"
            ),
            Self::JsonRpc {
                server_name,
                method,
                error,
            } => write!(
                f,
                "MCP server `{server_name}` returned JSON-RPC error for {method}: {} ({})",
                error.message, error.code
            ),
            Self::InvalidResponse {
                server_name,
                method,
                details,
            } => write!(
                f,
                "MCP server `{server_name}` returned invalid response for {method}: {details}"
            ),
            Self::Timeout {
                server_name,
                method,
                timeout_ms,
            } => write!(
                f,
                "MCP server `{server_name}` timed out after {timeout_ms} ms while handling {method}"
            ),
            Self::UnknownTool { qualified_name } => {
                write!(f, "unknown MCP tool `{qualified_name}`")
            }
            Self::UnknownServer { server_name } => write!(f, "unknown MCP server `{server_name}`"),
            Self::Cancelled {
                server_name,
                method,
            } => write!(
                f,
                "MCP server `{server_name}`: {method} cancelled by user before the server answered"
            ),
        }
    }
}

impl std::error::Error for McpServerManagerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Transport { source, .. } => Some(source),
            Self::JsonRpc { .. }
            | Self::InvalidResponse { .. }
            | Self::Timeout { .. }
            | Self::UnknownTool { .. }
            | Self::UnknownServer { .. }
            | Self::Cancelled { .. } => None,
        }
    }
}

impl From<io::Error> for McpServerManagerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolRoute {
    server_name: String,
    raw_name: String,
}

#[derive(Debug)]
struct ManagedMcpServer {
    bootstrap: McpClientBootstrap,
    process: Option<McpStdioProcess>,
    initialized: bool,
}

impl ManagedMcpServer {
    fn new(bootstrap: McpClientBootstrap) -> Self {
        Self {
            bootstrap,
            process: None,
            initialized: false,
        }
    }
}

#[derive(Debug)]
pub struct McpServerManager {
    servers: BTreeMap<String, ManagedMcpServer>,
    unsupported_servers: Vec<UnsupportedMcpServer>,
    skipped_servers: Vec<SkippedMcpServer>,
    tool_index: BTreeMap<String, ToolRoute>,
    name_collisions: Vec<McpToolNameCollision>,
    next_request_id: u64,
    /// Limit for `initialize`.
    initialize_timeout_ms: u64,
    /// Limit for `tools/list`, `resources/list` and `resources/read`.
    request_timeout_ms: u64,
}

impl McpServerManager {
    /// Builds a manager for the servers the configuration allows to start. Workspace-scope
    /// servers the user has not approved are never spawned; they are listed in
    /// [`McpServerManager::skipped_servers`] and in the discovery report instead.
    #[must_use]
    pub fn from_runtime_config(config: &RuntimeConfig) -> Self {
        let mut manager = Self::from_servers(&config.mcp().startable_servers());
        manager.skipped_servers = config
            .mcp()
            .blocked_servers()
            .iter()
            .map(|(server_name, reason)| SkippedMcpServer {
                server_name: server_name.clone(),
                reason: reason.clone(),
            })
            .collect();
        manager
    }

    #[must_use]
    pub fn from_servers(servers: &BTreeMap<String, ScopedMcpServerConfig>) -> Self {
        let mut managed_servers = BTreeMap::new();
        let mut unsupported_servers = Vec::new();

        for (server_name, server_config) in servers {
            if server_config.transport() == McpTransport::Stdio {
                let bootstrap = McpClientBootstrap::from_scoped_config(server_name, server_config);
                managed_servers.insert(server_name.clone(), ManagedMcpServer::new(bootstrap));
            } else {
                unsupported_servers.push(UnsupportedMcpServer {
                    server_name: server_name.clone(),
                    transport: server_config.transport(),
                    reason: format!(
                        "transport {:?} is not supported by McpServerManager",
                        server_config.transport()
                    ),
                });
            }
        }

        Self {
            servers: managed_servers,
            unsupported_servers,
            skipped_servers: Vec::new(),
            tool_index: BTreeMap::new(),
            name_collisions: Vec::new(),
            next_request_id: 1,
            initialize_timeout_ms: MCP_INITIALIZE_TIMEOUT_MS,
            request_timeout_ms: MCP_LIST_TOOLS_TIMEOUT_MS,
        }
    }

    /// Overrides the `initialize` and list/read request limits (tool calls keep their
    /// per-server `toolCallTimeoutMs`).
    #[must_use]
    pub fn with_request_timeouts(mut self, initialize_ms: u64, request_ms: u64) -> Self {
        self.initialize_timeout_ms = initialize_ms;
        self.request_timeout_ms = request_ms;
        self
    }

    #[must_use]
    pub fn unsupported_servers(&self) -> &[UnsupportedMcpServer] {
        &self.unsupported_servers
    }

    #[must_use]
    pub fn skipped_servers(&self) -> &[SkippedMcpServer] {
        &self.skipped_servers
    }

    #[must_use]
    pub fn server_names(&self) -> Vec<String> {
        self.servers.keys().cloned().collect()
    }

    /// The qualified name under which `raw_tool_name` of `server_name` was registered by the last
    /// discovery, if any. Unlike recomputing `mcp_tool_name`, this follows the actual route.
    #[must_use]
    pub fn qualified_tool_name(&self, server_name: &str, raw_tool_name: &str) -> Option<String> {
        self.tool_index
            .iter()
            .find(|(_, route)| route.server_name == server_name && route.raw_name == raw_tool_name)
            .map(|(qualified_name, _)| qualified_name.clone())
    }

    /// Discovers the tools of every server. Fails on the first server that cannot be reached.
    /// Tools whose qualified names collide are reported by
    /// [`McpServerManager::name_collisions`] instead of overwriting each other's routes.
    pub async fn discover_tools(&mut self) -> Result<Vec<ManagedMcpTool>, McpServerManagerError> {
        let server_names = self.servers.keys().cloned().collect::<Vec<_>>();
        let mut discovered_tools = Vec::new();
        self.reset_routes();

        for server_name in server_names {
            let server_tools = self.discover_tools_for_server(&server_name).await?;
            self.register_tools(server_tools, &mut discovered_tools);
        }

        Ok(discovered_tools)
    }

    pub async fn discover_tools_best_effort(&mut self) -> McpToolDiscoveryReport {
        let server_names = self.server_names();
        let mut discovered_tools = Vec::new();
        let mut failed_servers = Vec::new();
        self.reset_routes();

        for server_name in server_names {
            match self.discover_tools_for_server(&server_name).await {
                Ok(server_tools) => self.register_tools(server_tools, &mut discovered_tools),
                Err(error) => {
                    failed_servers.push(McpDiscoveryFailure {
                        server_name,
                        error: error.to_string(),
                    });
                }
            }
        }

        McpToolDiscoveryReport {
            tools: discovered_tools,
            failed_servers,
            unsupported_servers: self.unsupported_servers.clone(),
            skipped_servers: self.skipped_servers.clone(),
            name_collisions: self.name_collisions.clone(),
        }
    }

    /// Qualified-name collisions found by the last discovery: tools whose server and tool names
    /// normalize to the same `mcp__<server>__<tool>` name.
    #[must_use]
    pub fn name_collisions(&self) -> &[McpToolNameCollision] {
        &self.name_collisions
    }

    /// Starts a discovery pass from scratch so that which tool keeps a contested name depends
    /// only on server and tool order, never on what an earlier pass registered.
    fn reset_routes(&mut self) {
        self.tool_index.clear();
        self.name_collisions.clear();
    }

    /// Routes `server_tools` by qualified name. A tool whose qualified name is already taken (by
    /// another server, or by another tool of the same server that normalizes identically) is not
    /// routed: the first tool keeps the name and the clash is recorded as a collision.
    fn register_tools(
        &mut self,
        server_tools: Vec<ManagedMcpTool>,
        discovered_tools: &mut Vec<ManagedMcpTool>,
    ) {
        for tool in server_tools {
            if let Some(existing) = self.tool_index.get(&tool.qualified_name) {
                self.name_collisions.push(McpToolNameCollision {
                    qualified_name: tool.qualified_name.clone(),
                    kept_server: existing.server_name.clone(),
                    kept_tool: existing.raw_name.clone(),
                    dropped_server: tool.server_name.clone(),
                    dropped_tool: tool.raw_name.clone(),
                });
                continue;
            }
            self.tool_index.insert(
                tool.qualified_name.clone(),
                ToolRoute {
                    server_name: tool.server_name.clone(),
                    raw_name: tool.raw_name.clone(),
                },
            );
            discovered_tools.push(tool);
        }
    }

    pub async fn call_tool(
        &mut self,
        qualified_tool_name: &str,
        arguments: Option<JsonValue>,
    ) -> Result<JsonRpcResponse<McpToolCallResult>, McpServerManagerError> {
        self.call_tool_with_abort_signal(qualified_tool_name, arguments, None)
            .await
    }

    /// [`McpServerManager::call_tool`] that stops waiting as soon as `abort_signal` (the turn's
    /// Ctrl-C) fires and returns [`McpServerManagerError::Cancelled`]. The server is sent the MCP
    /// `notifications/cancelled` for the request and is kept when it then answers a `ping`
    /// within a second; otherwise it is restarted (its whole process group is killed and the
    /// next call starts it again). A call of an already cancelled turn is never sent.
    pub async fn call_tool_with_abort_signal(
        &mut self,
        qualified_tool_name: &str,
        arguments: Option<JsonValue>,
        abort_signal: Option<&HookAbortSignal>,
    ) -> Result<JsonRpcResponse<McpToolCallResult>, McpServerManagerError> {
        let route = self
            .tool_index
            .get(qualified_tool_name)
            .cloned()
            .ok_or_else(|| McpServerManagerError::UnknownTool {
                qualified_name: qualified_tool_name.to_string(),
            })?;

        let timeout_ms = self.tool_call_timeout_ms(&route.server_name)?;
        let cancelled = |method| McpServerManagerError::Cancelled {
            server_name: route.server_name.clone(),
            method,
        };
        if abort_signal.is_some_and(HookAbortSignal::is_aborted) {
            return Err(cancelled("tools/call"));
        }

        // Starting a server can take seconds (`npx` fetching a package), so it is cancellable
        // too; a server cancelled halfway through `initialize` is stopped, not reused.
        let ready = match abort_signal {
            Some(signal) => tokio::select! {
                biased;
                ready = self.ensure_server_ready(&route.server_name) => Some(ready),
                () = signal.aborted() => None,
            },
            None => Some(self.ensure_server_ready(&route.server_name).await),
        };
        let Some(ready) = ready else {
            self.reset_server(&route.server_name).await?;
            return Err(cancelled("initialize"));
        };
        ready?;
        // The start can finish just after the Ctrl-C (the `select!` above prefers it, and the
        // signal is only polled every few milliseconds): the call must still not be sent. The
        // server is fully initialized, so it is kept for the next call.
        if abort_signal.is_some_and(HookAbortSignal::is_aborted) {
            return Err(cancelled("tools/call"));
        }

        let request_id = self.take_request_id();
        let response =
            {
                let server = self.server_mut(&route.server_name)?;
                let process = server.process.as_mut().ok_or_else(|| {
                    McpServerManagerError::InvalidResponse {
                        server_name: route.server_name.clone(),
                        method: "tools/call",
                        details: "server process missing after initialization".to_string(),
                    }
                })?;
                let request = Self::run_process_request(
                    &route.server_name,
                    "tools/call",
                    timeout_ms,
                    process.call_tool(
                        request_id.clone(),
                        McpToolCallParams {
                            name: route.raw_name.clone(),
                            arguments,
                            meta: None,
                        },
                    ),
                );
                match abort_signal {
                    Some(signal) => tokio::select! {
                        biased;
                        response = request => Some(response),
                        () = signal.aborted() => None,
                    },
                    None => Some(request.await),
                }
            };
        let Some(response) = response else {
            self.abandon_cancelled_request(&route.server_name, request_id)
                .await?;
            return Err(cancelled("tools/call"));
        };

        if let Err(error) = &response {
            if Self::should_reset_server(error) {
                self.reset_server(&route.server_name).await?;
            }
        }

        response
    }

    /// Follows up on request `request_id` of `server_name` that the client stopped waiting for:
    /// the server is told with `notifications/cancelled` (MCP cancellation) and must then answer
    /// a `ping` within [`MCP_CANCEL_GRACE_MS`]. A server that does not is restarted, so the next
    /// request is not stuck behind the cancelled one. A late answer to the cancelled request is
    /// skipped by the reader (see [`McpStdioProcess::cancel_request`]).
    async fn abandon_cancelled_request(
        &mut self,
        server_name: &str,
        request_id: JsonRpcId,
    ) -> Result<(), McpServerManagerError> {
        let ping_id = self.take_request_id();
        let responsive = {
            let server = self.server_mut(server_name)?;
            match server.process.as_mut() {
                Some(process) => timeout(Duration::from_millis(MCP_CANCEL_GRACE_MS), async {
                    process
                        .cancel_request(request_id, MCP_CANCEL_REASON)
                        .await?;
                    process.ping(ping_id).await
                })
                .await
                .is_ok_and(|answer| answer.is_ok()),
                None => false,
            }
        };
        if !responsive {
            self.reset_server(server_name).await?;
        }
        Ok(())
    }

    pub async fn list_resources(
        &mut self,
        server_name: &str,
    ) -> Result<McpListResourcesResult, McpServerManagerError> {
        let mut attempts = 0;

        loop {
            match self.list_resources_once(server_name).await {
                Ok(resources) => return Ok(resources),
                Err(error) if attempts == 0 && Self::is_retryable_error(&error) => {
                    self.reset_server(server_name).await?;
                    attempts += 1;
                }
                Err(error) => {
                    if Self::should_reset_server(&error) {
                        self.reset_server(server_name).await?;
                    }
                    return Err(error);
                }
            }
        }
    }

    pub async fn read_resource(
        &mut self,
        server_name: &str,
        uri: &str,
    ) -> Result<McpReadResourceResult, McpServerManagerError> {
        let mut attempts = 0;

        loop {
            match self.read_resource_once(server_name, uri).await {
                Ok(resource) => return Ok(resource),
                Err(error) if attempts == 0 && Self::is_retryable_error(&error) => {
                    self.reset_server(server_name).await?;
                    attempts += 1;
                }
                Err(error) => {
                    if Self::should_reset_server(&error) {
                        self.reset_server(server_name).await?;
                    }
                    return Err(error);
                }
            }
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), McpServerManagerError> {
        let server_names = self.servers.keys().cloned().collect::<Vec<_>>();
        for server_name in server_names {
            let server = self.server_mut(&server_name)?;
            if let Some(process) = server.process.as_mut() {
                process.shutdown().await?;
            }
            server.process = None;
            server.initialized = false;
        }
        Ok(())
    }

    fn server_mut(
        &mut self,
        server_name: &str,
    ) -> Result<&mut ManagedMcpServer, McpServerManagerError> {
        self.servers
            .get_mut(server_name)
            .ok_or_else(|| McpServerManagerError::UnknownServer {
                server_name: server_name.to_string(),
            })
    }

    fn take_request_id(&mut self) -> JsonRpcId {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        JsonRpcId::Number(id)
    }

    fn tool_call_timeout_ms(&self, server_name: &str) -> Result<u64, McpServerManagerError> {
        let server =
            self.servers
                .get(server_name)
                .ok_or_else(|| McpServerManagerError::UnknownServer {
                    server_name: server_name.to_string(),
                })?;
        match &server.bootstrap.transport {
            McpClientTransport::Stdio(transport) => Ok(transport.resolved_tool_call_timeout_ms()),
            other => Err(McpServerManagerError::InvalidResponse {
                server_name: server_name.to_string(),
                method: "tools/call",
                details: format!("unsupported MCP transport for stdio manager: {other:?}"),
            }),
        }
    }

    fn server_process_exited(&mut self, server_name: &str) -> Result<bool, McpServerManagerError> {
        let server = self.server_mut(server_name)?;
        match server.process.as_mut() {
            Some(process) => Ok(process.has_exited()?),
            None => Ok(false),
        }
    }

    async fn discover_tools_for_server(
        &mut self,
        server_name: &str,
    ) -> Result<Vec<ManagedMcpTool>, McpServerManagerError> {
        let mut attempts = 0;

        loop {
            match self.discover_tools_for_server_once(server_name).await {
                Ok(tools) => return Ok(tools),
                Err(error) if attempts == 0 && Self::is_retryable_error(&error) => {
                    self.reset_server(server_name).await?;
                    attempts += 1;
                }
                Err(error) => {
                    if Self::should_reset_server(&error) {
                        self.reset_server(server_name).await?;
                    }
                    return Err(error);
                }
            }
        }
    }

    async fn discover_tools_for_server_once(
        &mut self,
        server_name: &str,
    ) -> Result<Vec<ManagedMcpTool>, McpServerManagerError> {
        let request_timeout_ms = self.request_timeout_ms;
        self.ensure_server_ready(server_name).await?;

        let mut discovered_tools = Vec::new();
        let mut cursor = None;
        loop {
            let request_id = self.take_request_id();
            let response = {
                let server = self.server_mut(server_name)?;
                let process = server.process.as_mut().ok_or_else(|| {
                    McpServerManagerError::InvalidResponse {
                        server_name: server_name.to_string(),
                        method: "tools/list",
                        details: "server process missing after initialization".to_string(),
                    }
                })?;
                Self::run_process_request(
                    server_name,
                    "tools/list",
                    request_timeout_ms,
                    process.list_tools(
                        request_id,
                        Some(McpListToolsParams {
                            cursor: cursor.clone(),
                        }),
                    ),
                )
                .await?
            };

            if let Some(error) = response.error {
                return Err(McpServerManagerError::JsonRpc {
                    server_name: server_name.to_string(),
                    method: "tools/list",
                    error,
                });
            }

            let result = response
                .result
                .ok_or_else(|| McpServerManagerError::InvalidResponse {
                    server_name: server_name.to_string(),
                    method: "tools/list",
                    details: "missing result payload".to_string(),
                })?;

            for tool in result.tools {
                let qualified_name = mcp_tool_name(server_name, &tool.name);
                discovered_tools.push(ManagedMcpTool {
                    server_name: server_name.to_string(),
                    qualified_name,
                    raw_name: tool.name.clone(),
                    tool,
                });
            }

            match result.next_cursor {
                Some(next_cursor) => cursor = Some(next_cursor),
                None => break,
            }
        }

        Ok(discovered_tools)
    }

    async fn list_resources_once(
        &mut self,
        server_name: &str,
    ) -> Result<McpListResourcesResult, McpServerManagerError> {
        let request_timeout_ms = self.request_timeout_ms;
        self.ensure_server_ready(server_name).await?;

        let mut resources = Vec::new();
        let mut cursor = None;
        loop {
            let request_id = self.take_request_id();
            let response = {
                let server = self.server_mut(server_name)?;
                let process = server.process.as_mut().ok_or_else(|| {
                    McpServerManagerError::InvalidResponse {
                        server_name: server_name.to_string(),
                        method: "resources/list",
                        details: "server process missing after initialization".to_string(),
                    }
                })?;
                Self::run_process_request(
                    server_name,
                    "resources/list",
                    request_timeout_ms,
                    process.list_resources(
                        request_id,
                        Some(McpListResourcesParams {
                            cursor: cursor.clone(),
                        }),
                    ),
                )
                .await?
            };

            if let Some(error) = response.error {
                return Err(McpServerManagerError::JsonRpc {
                    server_name: server_name.to_string(),
                    method: "resources/list",
                    error,
                });
            }

            let result = response
                .result
                .ok_or_else(|| McpServerManagerError::InvalidResponse {
                    server_name: server_name.to_string(),
                    method: "resources/list",
                    details: "missing result payload".to_string(),
                })?;

            resources.extend(result.resources);

            match result.next_cursor {
                Some(next_cursor) => cursor = Some(next_cursor),
                None => break,
            }
        }

        Ok(McpListResourcesResult {
            resources,
            next_cursor: None,
        })
    }

    async fn read_resource_once(
        &mut self,
        server_name: &str,
        uri: &str,
    ) -> Result<McpReadResourceResult, McpServerManagerError> {
        let request_timeout_ms = self.request_timeout_ms;
        self.ensure_server_ready(server_name).await?;

        let request_id = self.take_request_id();
        let response =
            {
                let server = self.server_mut(server_name)?;
                let process = server.process.as_mut().ok_or_else(|| {
                    McpServerManagerError::InvalidResponse {
                        server_name: server_name.to_string(),
                        method: "resources/read",
                        details: "server process missing after initialization".to_string(),
                    }
                })?;
                Self::run_process_request(
                    server_name,
                    "resources/read",
                    request_timeout_ms,
                    process.read_resource(
                        request_id,
                        McpReadResourceParams {
                            uri: uri.to_string(),
                        },
                    ),
                )
                .await?
            };

        if let Some(error) = response.error {
            return Err(McpServerManagerError::JsonRpc {
                server_name: server_name.to_string(),
                method: "resources/read",
                error,
            });
        }

        response
            .result
            .ok_or_else(|| McpServerManagerError::InvalidResponse {
                server_name: server_name.to_string(),
                method: "resources/read",
                details: "missing result payload".to_string(),
            })
    }

    async fn reset_server(&mut self, server_name: &str) -> Result<(), McpServerManagerError> {
        let mut process = {
            let server = self.server_mut(server_name)?;
            server.initialized = false;
            server.process.take()
        };

        if let Some(process) = process.as_mut() {
            let _ = process.shutdown().await;
        }

        Ok(())
    }

    fn is_retryable_error(error: &McpServerManagerError) -> bool {
        matches!(
            error,
            McpServerManagerError::Transport { .. } | McpServerManagerError::Timeout { .. }
        )
    }

    fn should_reset_server(error: &McpServerManagerError) -> bool {
        matches!(
            error,
            McpServerManagerError::Transport { .. }
                | McpServerManagerError::Timeout { .. }
                | McpServerManagerError::InvalidResponse { .. }
        )
    }

    async fn run_process_request<T, F>(
        server_name: &str,
        method: &'static str,
        timeout_ms: u64,
        future: F,
    ) -> Result<T, McpServerManagerError>
    where
        F: Future<Output = io::Result<T>>,
    {
        match timeout(Duration::from_millis(timeout_ms), future).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidData => {
                Err(McpServerManagerError::InvalidResponse {
                    server_name: server_name.to_string(),
                    method,
                    details: error.to_string(),
                })
            }
            Ok(Err(source)) => Err(McpServerManagerError::Transport {
                server_name: server_name.to_string(),
                method,
                source,
            }),
            Err(_) => Err(McpServerManagerError::Timeout {
                server_name: server_name.to_string(),
                method,
                timeout_ms,
            }),
        }
    }

    async fn ensure_server_ready(
        &mut self,
        server_name: &str,
    ) -> Result<(), McpServerManagerError> {
        let initialize_timeout_ms = self.initialize_timeout_ms;
        if self.server_process_exited(server_name)? {
            self.reset_server(server_name).await?;
        }

        let mut attempts = 0;
        loop {
            let needs_spawn = self
                .servers
                .get(server_name)
                .map(|server| server.process.is_none())
                .ok_or_else(|| McpServerManagerError::UnknownServer {
                    server_name: server_name.to_string(),
                })?;

            if needs_spawn {
                let server = self.server_mut(server_name)?;
                server.process = Some(spawn_mcp_stdio_process(&server.bootstrap)?);
                server.initialized = false;
            }

            let needs_initialize = self
                .servers
                .get(server_name)
                .map(|server| !server.initialized)
                .ok_or_else(|| McpServerManagerError::UnknownServer {
                    server_name: server_name.to_string(),
                })?;

            if !needs_initialize {
                return Ok(());
            }

            let request_id = self.take_request_id();
            let response = {
                let server = self.server_mut(server_name)?;
                let process = server.process.as_mut().ok_or_else(|| {
                    McpServerManagerError::InvalidResponse {
                        server_name: server_name.to_string(),
                        method: "initialize",
                        details: "server process missing before initialize".to_string(),
                    }
                })?;
                Self::run_process_request(
                    server_name,
                    "initialize",
                    initialize_timeout_ms,
                    process.initialize(request_id, default_initialize_params()),
                )
                .await
            };

            let response = match response {
                Ok(response) => response,
                Err(error) if attempts == 0 && Self::is_retryable_error(&error) => {
                    self.reset_server(server_name).await?;
                    attempts += 1;
                    continue;
                }
                Err(error) => {
                    if Self::should_reset_server(&error) {
                        self.reset_server(server_name).await?;
                    }
                    return Err(error);
                }
            };

            if let Some(error) = response.error {
                return Err(McpServerManagerError::JsonRpc {
                    server_name: server_name.to_string(),
                    method: "initialize",
                    error,
                });
            }

            if response.result.is_none() {
                let error = McpServerManagerError::InvalidResponse {
                    server_name: server_name.to_string(),
                    method: "initialize",
                    details: "missing result payload".to_string(),
                };
                self.reset_server(server_name).await?;
                return Err(error);
            }

            let server = self.server_mut(server_name)?;
            if let Some(process) = server.process.as_mut() {
                // The lifecycle requires this notification before any other request.
                process
                    .send_notification("notifications/initialized", None)
                    .await
                    .map_err(|source| McpServerManagerError::Transport {
                        server_name: server_name.to_string(),
                        method: "notifications/initialized",
                        source,
                    })?;
            }
            server.initialized = true;
            return Ok(());
        }
    }
}

#[derive(Debug)]
pub struct McpStdioProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// The start of a line whose read was cut short (a request given up on Ctrl-C or a
    /// timeout). The next read continues the same line instead of starting mid-message.
    partial_line: Vec<u8>,
    /// Requests this client cancelled. A server may still answer them (it can have sent the
    /// answer before it saw the cancellation); such answers are skipped.
    cancelled_requests: Vec<JsonRpcId>,
    /// The process group the server leads (unix), until it has been killed.
    process_group: Option<u32>,
    /// Kills that process group once this process is gone (see
    /// [`spawn_process_group_watcher`]). It is a member of the group, so the group id stays
    /// taken (and the kill aimed at the right group) even after the server itself exited.
    watcher: Option<std::process::Child>,
}

impl McpStdioProcess {
    pub fn spawn(transport: &McpStdioTransport) -> io::Result<Self> {
        let mut command = Command::new(&transport.command);
        command
            .args(&transport.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        // Lead a fresh process group: the terminal's Ctrl-C (which cancels the turn) must not
        // kill the server, and stopping the server must also stop what it started. The group
        // is killed when the server is stopped and, by its watcher, when this process ends.
        #[cfg(unix)]
        command.process_group(0);
        apply_env(&mut command, &transport.env);

        let mut child = command.spawn()?;
        let process_group = child.id();
        let watcher = process_group.and_then(spawn_process_group_watcher);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("stdio MCP process missing stdin pipe"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("stdio MCP process missing stdout pipe"))?;

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            partial_line: Vec::new(),
            cancelled_requests: Vec::new(),
            process_group,
            watcher,
        })
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stdin.write_all(bytes).await
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        self.stdin.flush().await
    }

    pub async fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.write_all(line.as_bytes()).await?;
        self.write_all(b"\n").await?;
        self.flush().await
    }

    pub async fn read_line(&mut self) -> io::Result<String> {
        self.read_text_line("MCP stdio stream closed while reading line")
            .await
    }

    /// Reads the next line (with its newline, if any). Unlike `read_line` on the reader itself
    /// this is cancel-safe: bytes read before the future is dropped stay in `partial_line`, and
    /// the next call continues that line.
    async fn read_text_line(&mut self, eof_message: &'static str) -> io::Result<String> {
        let bytes_read = self
            .stdout
            .read_until(b'\n', &mut self.partial_line)
            .await?;
        if bytes_read == 0 && self.partial_line.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, eof_message));
        }
        String::from_utf8(std::mem::take(&mut self.partial_line))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    pub async fn read_available(&mut self) -> io::Result<Vec<u8>> {
        if !self.partial_line.is_empty() {
            return Ok(std::mem::take(&mut self.partial_line));
        }
        let mut buffer = vec![0_u8; 4096];
        let read = self.stdout.read(&mut buffer).await?;
        buffer.truncate(read);
        Ok(buffer)
    }

    pub async fn write_frame(&mut self, payload: &[u8]) -> io::Result<()> {
        let encoded = encode_frame(payload);
        self.write_all(&encoded).await?;
        self.flush().await
    }

    /// Reads one `Content-Length` framed (LSP-style) payload.
    pub async fn read_frame(&mut self) -> io::Result<Vec<u8>> {
        self.read_framed_payload(None).await
    }

    /// Reads the rest of a `Content-Length` header block (optionally seeded
    /// with a length from an already-consumed first header line) and then the
    /// payload itself.
    async fn read_framed_payload(
        &mut self,
        mut content_length: Option<usize>,
    ) -> io::Result<Vec<u8>> {
        loop {
            let line = self
                .read_text_line("MCP stdio stream closed while reading headers")
                .await?;
            let header = line.trim_end_matches(['\r', '\n']);
            if header.is_empty() {
                break;
            }
            if let Some(length) = parse_content_length_header(header)? {
                content_length = Some(length);
            }
        }

        let content_length = content_length.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
        })?;
        let mut payload = vec![0_u8; content_length];
        self.stdout.read_exact(&mut payload).await?;
        Ok(payload)
    }

    /// Reads the next JSON-RPC message payload. The MCP stdio transport is
    /// newline-delimited JSON; `Content-Length` framed messages from legacy
    /// servers are accepted as well, and non-JSON lines (servers that log to
    /// stdout) are skipped.
    async fn read_message_payload(&mut self) -> io::Result<Vec<u8>> {
        loop {
            let line = self
                .read_text_line("MCP stdio stream closed while reading message")
                .await?;
            let trimmed = line.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                return Ok(trimmed.as_bytes().to_vec());
            }
            if let Some(length) = parse_content_length_header(trimmed)? {
                return self.read_framed_payload(Some(length)).await;
            }
        }
    }

    /// Writes one newline-delimited JSON-RPC message (MCP stdio transport).
    pub async fn write_jsonrpc_message<T: Serialize>(&mut self, message: &T) -> io::Result<()> {
        // Compact serde_json output escapes control characters inside strings,
        // so the encoded message never contains a raw newline.
        let mut body = serde_json::to_vec(message)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        body.push(b'\n');
        self.write_all(&body).await?;
        self.flush().await
    }

    pub async fn read_jsonrpc_message<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        let payload = self.read_message_payload().await?;
        serde_json::from_slice(&payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Sends a JSON-RPC notification (a message without an id).
    pub async fn send_notification(
        &mut self,
        method: &str,
        params: Option<JsonValue>,
    ) -> io::Result<()> {
        let mut message = serde_json::json!({ "jsonrpc": "2.0", "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        self.write_jsonrpc_message(&message).await
    }

    /// Answers a server-to-client request received while waiting for a
    /// response: `ping` gets an empty result, everything else is rejected as
    /// unsupported so the server is never left waiting.
    async fn answer_server_request(&mut self, id: JsonValue, method: &str) -> io::Result<()> {
        let reply = if method == "ping" {
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": {} })
        } else {
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not supported by client: {method}") }
            })
        };
        self.write_jsonrpc_message(&reply).await
    }

    pub async fn send_request<T: Serialize>(
        &mut self,
        request: &JsonRpcRequest<T>,
    ) -> io::Result<()> {
        self.write_jsonrpc_message(request).await
    }

    pub async fn read_response<T: DeserializeOwned>(&mut self) -> io::Result<JsonRpcResponse<T>> {
        self.read_jsonrpc_message().await
    }

    pub async fn request<TParams: Serialize, TResult: DeserializeOwned>(
        &mut self,
        id: JsonRpcId,
        method: impl Into<String>,
        params: Option<TParams>,
    ) -> io::Result<JsonRpcResponse<TResult>> {
        let method = method.into();
        let request = JsonRpcRequest::new(id.clone(), method.clone(), params);
        self.send_request(&request).await?;
        let response: JsonRpcResponse<TResult> = loop {
            let payload = self.read_message_payload().await?;
            let message: JsonValue = serde_json::from_slice(&payload)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            // Servers may interleave notifications (no id) and their own
            // requests (id + method) before answering; neither is our response.
            if let Some(server_method) = message.get("method").and_then(JsonValue::as_str) {
                if let Some(server_request_id) = message.get("id") {
                    let server_method = server_method.to_string();
                    self.answer_server_request(server_request_id.clone(), &server_method)
                        .await?;
                }
                continue;
            }
            // A late answer to a request this client cancelled is not ours to return.
            if self.take_cancelled_answer(&message) {
                continue;
            }
            break serde_json::from_value(message)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        };

        if response.jsonrpc != "2.0" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "MCP response for {method} used unsupported jsonrpc version `{}`",
                    response.jsonrpc
                ),
            ));
        }

        if response.id != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "MCP response for {method} used mismatched id: expected {id:?}, got {:?}",
                    response.id
                ),
            ));
        }

        Ok(response)
    }

    /// Whether `message` answers a request this client cancelled; the id is forgotten then,
    /// since a request is answered at most once.
    fn take_cancelled_answer(&mut self, message: &JsonValue) -> bool {
        let Some(id) = message
            .get("id")
            .and_then(|id| serde_json::from_value::<JsonRpcId>(id.clone()).ok())
        else {
            return false;
        };
        match self
            .cancelled_requests
            .iter()
            .position(|cancelled| *cancelled == id)
        {
            Some(position) => {
                self.cancelled_requests.remove(position);
                true
            }
            None => false,
        }
    }

    /// Tells the server that the client no longer waits for request `id` (the MCP
    /// `notifications/cancelled` notification) and remembers the id, so that an answer the
    /// server sends anyway is skipped instead of being taken for the answer to a later request.
    pub async fn cancel_request(&mut self, id: JsonRpcId, reason: &str) -> io::Result<()> {
        if self.cancelled_requests.len() >= MAX_REMEMBERED_CANCELLED_REQUESTS {
            self.cancelled_requests.remove(0);
        }
        self.cancelled_requests.push(id.clone());
        self.send_notification(
            "notifications/cancelled",
            Some(serde_json::json!({ "requestId": id, "reason": reason })),
        )
        .await
    }

    /// Sends the MCP `ping` request; a responsive server answers it at once.
    pub async fn ping(&mut self, id: JsonRpcId) -> io::Result<JsonRpcResponse<JsonValue>> {
        self.request(id, "ping", None::<JsonValue>).await
    }

    pub async fn initialize(
        &mut self,
        id: JsonRpcId,
        params: McpInitializeParams,
    ) -> io::Result<JsonRpcResponse<McpInitializeResult>> {
        self.request(id, "initialize", Some(params)).await
    }

    pub async fn list_tools(
        &mut self,
        id: JsonRpcId,
        params: Option<McpListToolsParams>,
    ) -> io::Result<JsonRpcResponse<McpListToolsResult>> {
        self.request(id, "tools/list", params).await
    }

    pub async fn call_tool(
        &mut self,
        id: JsonRpcId,
        params: McpToolCallParams,
    ) -> io::Result<JsonRpcResponse<McpToolCallResult>> {
        self.request(id, "tools/call", Some(params)).await
    }

    pub async fn list_resources(
        &mut self,
        id: JsonRpcId,
        params: Option<McpListResourcesParams>,
    ) -> io::Result<JsonRpcResponse<McpListResourcesResult>> {
        self.request(id, "resources/list", params).await
    }

    pub async fn read_resource(
        &mut self,
        id: JsonRpcId,
        params: McpReadResourceParams,
    ) -> io::Result<JsonRpcResponse<McpReadResourceResult>> {
        self.request(id, "resources/read", Some(params)).await
    }

    pub async fn terminate(&mut self) -> io::Result<()> {
        self.kill_process_group();
        self.child.kill().await
    }

    pub async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    pub fn has_exited(&mut self) -> io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        self.kill_process_group();
        if self.child.try_wait()?.is_none() {
            match self.child.kill().await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
                Err(error) => return Err(error),
            }
        }
        let _ = self.child.wait().await?;
        Ok(())
    }

    /// Kills the process group the server leads, so nothing it started outlives it. Done at
    /// most once: afterwards the group id may be reused.
    fn kill_process_group(&mut self) {
        let process_group = self.process_group.take();
        #[cfg(unix)]
        if let Some(pgid) = process_group.and_then(|pid| i32::try_from(pid).ok()) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        #[cfg(not(unix))]
        let _ = process_group;
        // The watcher was in the group, so it is dead too; reap it.
        if let Some(mut watcher) = self.watcher.take() {
            let _ = watcher.kill();
            let _ = watcher.wait();
        }
    }
}

/// Starts the watcher that kills process group `process_group` (an MCP server and everything
/// it started) once this process is gone, however it goes: `std::process::exit` (the second
/// Ctrl-C) runs no destructors, and a signal such as SIGHUP (the terminal closed), SIGTERM or
/// SIGINT before the Ctrl-C handler is installed ends the process at once. The servers lead
/// their own process groups, so these signals no longer reach them from the terminal either.
///
/// The watcher is a `sh` in the server's group that reads a pipe whose only write end this
/// process holds (close-on-exec, so no child inherits it). When this process ends, the kernel
/// closes that end, the read returns, and the watcher kills the group, itself included. Without
/// a watcher (none could be started) the server is still stopped on every orderly exit.
#[cfg(unix)]
fn spawn_process_group_watcher(process_group: u32) -> Option<std::process::Child> {
    use std::os::unix::process::CommandExt as _;
    use std::sync::OnceLock;

    static LIFELINE: OnceLock<Option<(io::PipeReader, io::PipeWriter)>> = OnceLock::new();
    let (lifeline, _write_end) = LIFELINE.get_or_init(|| io::pipe().ok()).as_ref()?;
    let pgid = i32::try_from(process_group).ok()?;
    std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"read -r _; kill -s KILL -- "-$1""#,
            "claw-mcp-watcher",
        ])
        .arg(process_group.to_string())
        .stdin(lifeline.try_clone().ok()?)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(pgid)
        .spawn()
        .ok()
}

#[cfg(not(unix))]
fn spawn_process_group_watcher(_process_group: u32) -> Option<std::process::Child> {
    None
}

impl Drop for McpStdioProcess {
    /// A server that is dropped without [`McpStdioProcess::shutdown`] (for example while a
    /// cancelled call restarts it) must not keep running: `kill_on_drop` stops the server
    /// itself, this stops the processes it started.
    fn drop(&mut self) {
        self.kill_process_group();
    }
}

pub fn spawn_mcp_stdio_process(bootstrap: &McpClientBootstrap) -> io::Result<McpStdioProcess> {
    match &bootstrap.transport {
        McpClientTransport::Stdio(transport) => McpStdioProcess::spawn(transport),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "MCP bootstrap transport for {} is not stdio: {other:?}",
                bootstrap.server_name
            ),
        )),
    }
}

fn apply_env(command: &mut Command, env: &BTreeMap<String, String>) {
    for (key, value) in env {
        command.env(key, value);
    }
}

/// Upper bound for a `Content-Length` framed payload, so a misbehaving server
/// cannot make the client allocate unbounded memory.
const MAX_FRAMED_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

fn parse_content_length_header(header: &str) -> io::Result<Option<usize>> {
    let Some((name, value)) = header.split_once(':') else {
        return Ok(None);
    };
    if !name.trim().eq_ignore_ascii_case("Content-Length") {
        return Ok(None);
    }
    let length = value
        .trim()
        .parse::<usize>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if length > MAX_FRAMED_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "MCP frame of {length} bytes exceeds the {MAX_FRAMED_PAYLOAD_BYTES}-byte limit"
            ),
        ));
    }
    Ok(Some(length))
}

fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    let mut framed = header.into_bytes();
    framed.extend_from_slice(payload);
    framed
}

fn default_initialize_params() -> McpInitializeParams {
    McpInitializeParams {
        protocol_version: "2025-03-26".to_string(),
        capabilities: JsonValue::Object(serde_json::Map::new()),
        client_info: McpInitializeClientInfo {
            name: "runtime".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde_json::json;
    use tokio::runtime::Builder;

    use crate::config::{
        ConfigSource, McpRemoteServerConfig, McpSdkServerConfig, McpServerConfig,
        McpStdioServerConfig, McpWebSocketServerConfig, ScopedMcpServerConfig,
    };
    use crate::mcp::mcp_tool_name;
    use crate::mcp_client::McpClientBootstrap;

    use super::{
        spawn_mcp_stdio_process, JsonRpcId, JsonRpcRequest, JsonRpcResponse,
        McpInitializeClientInfo, McpInitializeParams, McpInitializeResult, McpInitializeServerInfo,
        McpListToolsResult, McpReadResourceParams, McpReadResourceResult, McpServerManager,
        McpServerManagerError, McpStdioProcess, McpTool, McpToolCallParams,
    };

    fn temp_dir() -> PathBuf {
        static NEXT_TEMP_DIR_ID: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should be after epoch")
            .as_nanos();
        let unique_id = NEXT_TEMP_DIR_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("runtime-mcp-stdio-{nanos}-{unique_id}"))
    }

    fn write_echo_script() -> PathBuf {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("temp dir");
        let script_path = root.join("echo-mcp.sh");
        fs::write(
            &script_path,
            "#!/bin/sh\nprintf 'READY:%s\\n' \"$MCP_TEST_TOKEN\"\nIFS= read -r line\nprintf 'ECHO:%s\\n' \"$line\"\n",
        )
        .expect("write script");
        let mut permissions = fs::metadata(&script_path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_jsonrpc_script() -> PathBuf {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("temp dir");
        let script_path = root.join("jsonrpc-mcp.py");
        let script = [
            "#!/usr/bin/env python3",
            "import json, os, sys",
            "LOWERCASE_CONTENT_LENGTH = os.environ.get('MCP_LOWERCASE_CONTENT_LENGTH') == '1'",
            "MISMATCHED_RESPONSE_ID = os.environ.get('MCP_MISMATCHED_RESPONSE_ID') == '1'",
            "line = sys.stdin.buffer.readline()",
            "if not line:",
            "    raise SystemExit(1)",
            "request = json.loads(line.decode())",
            r"assert request['jsonrpc'] == '2.0'",
            r"assert request['method'] == 'initialize'",
            "response_id = 'wrong-id' if MISMATCHED_RESPONSE_ID else request['id']",
            "header_name = 'content-length' if LOWERCASE_CONTENT_LENGTH else 'Content-Length'",
            r"response = json.dumps({",
            r"    'jsonrpc': '2.0',",
            r"    'id': response_id,",
            r"    'result': {",
            r"        'protocolVersion': request['params']['protocolVersion'],",
            r"        'capabilities': {'tools': {}},",
            r"        'serverInfo': {'name': 'fake-mcp', 'version': '0.1.0'}",
            r"    }",
            r"}).encode()",
            r"sys.stdout.buffer.write(f'{header_name}: {len(response)}\r\n\r\n'.encode() + response)",
            "sys.stdout.buffer.flush()",
            "",
        ]
        .join("\n");
        fs::write(&script_path, script).expect("write script");
        let mut permissions = fs::metadata(&script_path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    #[allow(clippy::too_many_lines)]
    fn write_mcp_server_script() -> PathBuf {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("temp dir");
        let script_path = root.join("fake-mcp-server.py");
        let script = [
            "#!/usr/bin/env python3",
            "import json, os, sys, time",
            "TOOL_CALL_DELAY_MS = int(os.environ.get('MCP_TOOL_CALL_DELAY_MS', '0'))",
            "INVALID_TOOL_CALL_RESPONSE = os.environ.get('MCP_INVALID_TOOL_CALL_RESPONSE') == '1'",
            "",
            "def read_message():",
            "    while True:",
            "        line = sys.stdin.buffer.readline()",
            "        if not line:",
            "            return None",
            "        if line.strip():",
            "            return json.loads(line.decode())",
            "",
            "def send_message(message):",
            r"    sys.stdout.buffer.write(json.dumps(message).encode() + b'\n')",
            "    sys.stdout.buffer.flush()",
            "",
            "while True:",
            "    request = read_message()",
            "    if request is None:",
            "        break",
            "    if 'id' not in request:",
            "        continue",
            "    method = request['method']",
            "    if method == 'initialize':",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'protocolVersion': request['params']['protocolVersion'],",
            "                'capabilities': {'tools': {}, 'resources': {}},",
            "                'serverInfo': {'name': 'fake-mcp', 'version': '0.2.0'}",
            "            }",
            "        })",
            "    elif method == 'tools/list':",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'tools': [",
            "                    {",
            "                        'name': 'echo',",
            "                        'description': 'Echoes text',",
            "                        'inputSchema': {",
            "                            'type': 'object',",
            "                            'properties': {'text': {'type': 'string'}},",
            "                            'required': ['text']",
            "                        }",
            "                    }",
            "                ]",
            "            }",
            "        })",
            "    elif method == 'tools/call':",
            "        if INVALID_TOOL_CALL_RESPONSE:",
            "            sys.stdout.buffer.write(b'Content-Length: 5\\r\\n\\r\\nnope!')",
            "            sys.stdout.buffer.flush()",
            "            continue",
            "        if TOOL_CALL_DELAY_MS:",
            "            time.sleep(TOOL_CALL_DELAY_MS / 1000)",
            "        args = request['params'].get('arguments') or {}",
            "        if request['params']['name'] == 'fail':",
            "            send_message({",
            "                'jsonrpc': '2.0',",
            "                'id': request['id'],",
            "                'error': {'code': -32001, 'message': 'tool failed'},",
            "            })",
            "        else:",
            "            text = args.get('text', '')",
            "            send_message({",
            "                'jsonrpc': '2.0',",
            "                'id': request['id'],",
            "                'result': {",
            "                    'content': [{'type': 'text', 'text': f'echo:{text}'}],",
            "                    'structuredContent': {'echoed': text},",
            "                    'isError': False",
            "                }",
            "            })",
            "    elif method == 'resources/list':",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'resources': [",
            "                    {",
            "                        'uri': 'file://guide.txt',",
            "                        'name': 'guide',",
            "                        'description': 'Guide text',",
            "                        'mimeType': 'text/plain'",
            "                    }",
            "                ]",
            "            }",
            "        })",
            "    elif method == 'resources/read':",
            "        uri = request['params']['uri']",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'contents': [",
            "                    {",
            "                        'uri': uri,",
            "                        'mimeType': 'text/plain',",
            "                        'text': f'contents for {uri}'",
            "                    }",
            "                ]",
            "            }",
            "        })",
            "    else:",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'error': {'code': -32601, 'message': f'unknown method: {method}'},",
            "        })",
            "",
        ]
        .join("\n");
        fs::write(&script_path, script).expect("write script");
        let mut permissions = fs::metadata(&script_path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    #[allow(clippy::too_many_lines)]
    fn write_manager_mcp_server_script() -> PathBuf {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("temp dir");
        let script_path = root.join("manager-mcp-server.py");
        let script = [
            "#!/usr/bin/env python3",
            "import json, os, sys, time",
            "",
            "LABEL = os.environ.get('MCP_SERVER_LABEL', 'server')",
            "LOG_PATH = os.environ.get('MCP_LOG_PATH')",
            "EXIT_AFTER_TOOLS_LIST = os.environ.get('MCP_EXIT_AFTER_TOOLS_LIST') == '1'",
            "FAIL_ONCE_MODE = os.environ.get('MCP_FAIL_ONCE_MODE')",
            "FAIL_ONCE_MARKER = os.environ.get('MCP_FAIL_ONCE_MARKER')",
            "initialize_count = 0",
            "",
            "def log(method):",
            "    if LOG_PATH:",
            "        with open(LOG_PATH, 'a', encoding='utf-8') as handle:",
            "            handle.write(f'{method}\\n')",
            "",
            "def should_fail_once():",
            "    if not FAIL_ONCE_MODE or not FAIL_ONCE_MARKER:",
            "        return False",
            "    if os.path.exists(FAIL_ONCE_MARKER):",
            "        return False",
            "    with open(FAIL_ONCE_MARKER, 'w', encoding='utf-8') as handle:",
            "        handle.write(FAIL_ONCE_MODE)",
            "    return True",
            "",
            "def read_message():",
            "    while True:",
            "        line = sys.stdin.buffer.readline()",
            "        if not line:",
            "            return None",
            "        if line.strip():",
            "            return json.loads(line.decode())",
            "",
            "def send_message(message):",
            r"    sys.stdout.buffer.write(json.dumps(message).encode() + b'\n')",
            "    sys.stdout.buffer.flush()",
            "",
            "while True:",
            "    request = read_message()",
            "    if request is None:",
            "        break",
            "    if 'id' not in request:",
            "        continue",
            "    method = request['method']",
            "    log(method)",
            "    if method == 'initialize':",
            "        if FAIL_ONCE_MODE == 'initialize_hang' and should_fail_once():",
            "            log('initialize-hang')",
            "            while True:",
            "                time.sleep(1)",
            "        initialize_count += 1",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'protocolVersion': request['params']['protocolVersion'],",
            "                'capabilities': {'tools': {}},",
            "                'serverInfo': {'name': LABEL, 'version': '1.0.0'}",
            "            }",
            "        })",
            "    elif method == 'tools/list':",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'tools': [",
            "                    {",
            "                        'name': 'echo',",
            "                        'description': f'Echo tool for {LABEL}',",
            "                        'inputSchema': {",
            "                            'type': 'object',",
            "                            'properties': {'text': {'type': 'string'}},",
            "                            'required': ['text']",
            "                        }",
            "                    }",
            "                ]",
            "            }",
            "        })",
            "        if EXIT_AFTER_TOOLS_LIST:",
            "            raise SystemExit(0)",
            "    elif method == 'tools/call':",
            "        if FAIL_ONCE_MODE == 'tool_call_disconnect' and should_fail_once():",
            "            log('tools/call-disconnect')",
            "            raise SystemExit(0)",
            "        args = request['params'].get('arguments') or {}",
            "        text = args.get('text', '')",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'result': {",
            "                'content': [{'type': 'text', 'text': f'{LABEL}:{text}'}],",
            "                'structuredContent': {",
            "                    'server': LABEL,",
            "                    'echoed': text,",
            "                    'initializeCount': initialize_count",
            "                },",
            "                'isError': False",
            "            }",
            "        })",
            "    else:",
            "        send_message({",
            "            'jsonrpc': '2.0',",
            "            'id': request['id'],",
            "            'error': {'code': -32601, 'message': f'unknown method: {method}'},",
            "        })",
            "",
        ]
        .join("\n");
        fs::write(&script_path, script).expect("write script");
        let mut permissions = fs::metadata(&script_path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn sample_bootstrap(script_path: &Path) -> McpClientBootstrap {
        let config = ScopedMcpServerConfig {
            scope: ConfigSource::Local,
            config: McpServerConfig::Stdio(McpStdioServerConfig {
                command: "/bin/sh".to_string(),
                args: vec![script_path.to_string_lossy().into_owned()],
                env: BTreeMap::from([("MCP_TEST_TOKEN".to_string(), "secret-value".to_string())]),
                tool_call_timeout_ms: None,
            }),
        };
        McpClientBootstrap::from_scoped_config("stdio server", &config)
    }

    fn script_transport(script_path: &Path) -> crate::mcp_client::McpStdioTransport {
        script_transport_with_env(script_path, BTreeMap::new())
    }

    fn script_transport_with_env(
        script_path: &Path,
        env: BTreeMap<String, String>,
    ) -> crate::mcp_client::McpStdioTransport {
        crate::mcp_client::McpStdioTransport {
            command: "python3".to_string(),
            args: vec![script_path.to_string_lossy().into_owned()],
            env,
            tool_call_timeout_ms: None,
        }
    }

    fn cleanup_script(script_path: &Path) {
        if let Err(error) = fs::remove_file(script_path) {
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "cleanup script: {error}"
            );
        }
        if let Err(error) = fs::remove_dir_all(script_path.parent().expect("script parent")) {
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "cleanup dir: {error}"
            );
        }
    }

    fn manager_server_config(
        script_path: &Path,
        label: &str,
        log_path: &Path,
    ) -> ScopedMcpServerConfig {
        manager_server_config_with_env(script_path, label, log_path, BTreeMap::new())
    }

    fn manager_server_config_with_env(
        script_path: &Path,
        label: &str,
        log_path: &Path,
        extra_env: BTreeMap<String, String>,
    ) -> ScopedMcpServerConfig {
        let mut env = BTreeMap::from([
            ("MCP_SERVER_LABEL".to_string(), label.to_string()),
            (
                "MCP_LOG_PATH".to_string(),
                log_path.to_string_lossy().into_owned(),
            ),
        ]);
        env.extend(extra_env);
        ScopedMcpServerConfig {
            scope: ConfigSource::Local,
            config: McpServerConfig::Stdio(McpStdioServerConfig {
                command: "python3".to_string(),
                args: vec![script_path.to_string_lossy().into_owned()],
                env,
                tool_call_timeout_ms: None,
            }),
        }
    }

    #[test]
    fn spawns_stdio_process_and_round_trips_io() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_echo_script();
            let bootstrap = sample_bootstrap(&script_path);
            let mut process = spawn_mcp_stdio_process(&bootstrap).expect("spawn stdio process");

            let ready = process.read_line().await.expect("read ready");
            assert_eq!(ready, "READY:secret-value\n");

            process
                .write_line("ping from client")
                .await
                .expect("write line");

            let echoed = process.read_line().await.expect("read echo");
            assert_eq!(echoed, "ECHO:ping from client\n");

            let status = process.wait().await.expect("wait for exit");
            assert!(status.success());

            cleanup_script(&script_path);
        });
    }

    #[test]
    fn rejects_non_stdio_bootstrap() {
        let config = ScopedMcpServerConfig {
            scope: ConfigSource::Local,
            config: McpServerConfig::Sdk(crate::config::McpSdkServerConfig {
                name: "sdk-server".to_string(),
            }),
        };
        let bootstrap = McpClientBootstrap::from_scoped_config("sdk server", &config);
        let error = spawn_mcp_stdio_process(&bootstrap).expect_err("non-stdio should fail");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn round_trips_initialize_request_and_response_over_stdio_frames() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_jsonrpc_script();
            let transport = script_transport(&script_path);
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn transport directly");

            let response = process
                .initialize(
                    JsonRpcId::Number(1),
                    McpInitializeParams {
                        protocol_version: "2025-03-26".to_string(),
                        capabilities: json!({"roots": {}}),
                        client_info: McpInitializeClientInfo {
                            name: "runtime-tests".to_string(),
                            version: "0.1.0".to_string(),
                        },
                    },
                )
                .await
                .expect("initialize roundtrip");

            assert_eq!(response.id, JsonRpcId::Number(1));
            assert_eq!(response.error, None);
            assert_eq!(
                response.result,
                Some(McpInitializeResult {
                    protocol_version: "2025-03-26".to_string(),
                    capabilities: json!({"tools": {}}),
                    server_info: McpInitializeServerInfo {
                        name: "fake-mcp".to_string(),
                        version: "0.1.0".to_string(),
                    },
                })
            );

            let status = process.wait().await.expect("wait for exit");
            assert!(status.success());

            cleanup_script(&script_path);
        });
    }

    #[test]
    fn write_jsonrpc_request_emits_content_length_frame() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_jsonrpc_script();
            let transport = script_transport(&script_path);
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn transport directly");
            let request = JsonRpcRequest::new(
                JsonRpcId::Number(7),
                "initialize",
                Some(json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "runtime-tests", "version": "0.1.0"}
                })),
            );

            process.send_request(&request).await.expect("send request");
            let response: JsonRpcResponse<serde_json::Value> =
                process.read_response().await.expect("read response");

            assert_eq!(response.id, JsonRpcId::Number(7));
            assert_eq!(response.jsonrpc, "2.0");

            let status = process.wait().await.expect("wait for exit");
            assert!(status.success());

            cleanup_script(&script_path);
        });
    }

    #[test]
    fn given_lowercase_content_length_when_initialize_then_response_parses() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_jsonrpc_script();
            let transport = script_transport_with_env(
                &script_path,
                BTreeMap::from([("MCP_LOWERCASE_CONTENT_LENGTH".to_string(), "1".to_string())]),
            );
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn transport directly");

            let response = process
                .initialize(
                    JsonRpcId::Number(8),
                    McpInitializeParams {
                        protocol_version: "2025-03-26".to_string(),
                        capabilities: json!({"roots": {}}),
                        client_info: McpInitializeClientInfo {
                            name: "runtime-tests".to_string(),
                            version: "0.1.0".to_string(),
                        },
                    },
                )
                .await
                .expect("initialize roundtrip");

            assert_eq!(response.id, JsonRpcId::Number(8));
            assert_eq!(response.error, None);
            assert!(response.result.is_some());

            let status = process.wait().await.expect("wait for exit");
            assert!(status.success());

            cleanup_script(&script_path);
        });
    }

    #[test]
    fn given_mismatched_response_id_when_initialize_then_invalid_data_is_returned() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_jsonrpc_script();
            let transport = script_transport_with_env(
                &script_path,
                BTreeMap::from([("MCP_MISMATCHED_RESPONSE_ID".to_string(), "1".to_string())]),
            );
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn transport directly");

            let error = process
                .initialize(
                    JsonRpcId::Number(9),
                    McpInitializeParams {
                        protocol_version: "2025-03-26".to_string(),
                        capabilities: json!({"roots": {}}),
                        client_info: McpInitializeClientInfo {
                            name: "runtime-tests".to_string(),
                            version: "0.1.0".to_string(),
                        },
                    },
                )
                .await
                .expect_err("mismatched response id should fail");

            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(error.to_string().contains("mismatched id"));

            let status = process.wait().await.expect("wait for exit");
            assert!(status.success());

            cleanup_script(&script_path);
        });
    }

    #[test]
    fn direct_spawn_uses_transport_env() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_echo_script();
            let transport = crate::mcp_client::McpStdioTransport {
                command: "/bin/sh".to_string(),
                args: vec![script_path.to_string_lossy().into_owned()],
                env: BTreeMap::from([("MCP_TEST_TOKEN".to_string(), "direct-secret".to_string())]),
                tool_call_timeout_ms: None,
            };
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn transport directly");
            let ready = process.read_available().await.expect("read ready");
            assert_eq!(String::from_utf8_lossy(&ready), "READY:direct-secret\n");
            process.terminate().await.expect("terminate child");
            let _ = process.wait().await.expect("wait after kill");

            cleanup_script(&script_path);
        });
    }

    #[test]
    fn lists_tools_calls_tool_and_reads_resources_over_jsonrpc() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_mcp_server_script();
            let transport = script_transport(&script_path);
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn fake mcp server");

            let tools = process
                .list_tools(JsonRpcId::Number(2), None)
                .await
                .expect("list tools");
            assert_eq!(tools.error, None);
            assert_eq!(tools.id, JsonRpcId::Number(2));
            assert_eq!(
                tools.result,
                Some(McpListToolsResult {
                    tools: vec![McpTool {
                        name: "echo".to_string(),
                        description: Some("Echoes text".to_string()),
                        input_schema: Some(json!({
                            "type": "object",
                            "properties": {"text": {"type": "string"}},
                            "required": ["text"]
                        })),
                        annotations: None,
                        meta: None,
                    }],
                    next_cursor: None,
                })
            );

            let call = process
                .call_tool(
                    JsonRpcId::String("call-1".to_string()),
                    McpToolCallParams {
                        name: "echo".to_string(),
                        arguments: Some(json!({"text": "hello"})),
                        meta: None,
                    },
                )
                .await
                .expect("call tool");
            assert_eq!(call.error, None);
            let call_result = call.result.expect("tool result");
            assert_eq!(call_result.is_error, Some(false));
            assert_eq!(
                call_result.structured_content,
                Some(json!({"echoed": "hello"}))
            );
            assert_eq!(call_result.content.len(), 1);
            assert_eq!(call_result.content[0].kind, "text");
            assert_eq!(
                call_result.content[0].data.get("text"),
                Some(&json!("echo:hello"))
            );

            let resources = process
                .list_resources(JsonRpcId::Number(3), None)
                .await
                .expect("list resources");
            let resources_result = resources.result.expect("resources result");
            assert_eq!(resources_result.resources.len(), 1);
            assert_eq!(resources_result.resources[0].uri, "file://guide.txt");
            assert_eq!(
                resources_result.resources[0].mime_type.as_deref(),
                Some("text/plain")
            );

            let read = process
                .read_resource(
                    JsonRpcId::Number(4),
                    McpReadResourceParams {
                        uri: "file://guide.txt".to_string(),
                    },
                )
                .await
                .expect("read resource");
            assert_eq!(
                read.result,
                Some(McpReadResourceResult {
                    contents: vec![super::McpResourceContents {
                        uri: "file://guide.txt".to_string(),
                        mime_type: Some("text/plain".to_string()),
                        text: Some("contents for file://guide.txt".to_string()),
                        blob: None,
                        meta: None,
                    }],
                })
            );

            process.terminate().await.expect("terminate child");
            let _ = process.wait().await.expect("wait after kill");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn surfaces_jsonrpc_errors_from_tool_calls() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_mcp_server_script();
            let transport = script_transport(&script_path);
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn fake mcp server");

            let response = process
                .call_tool(
                    JsonRpcId::Number(9),
                    McpToolCallParams {
                        name: "fail".to_string(),
                        arguments: None,
                        meta: None,
                    },
                )
                .await
                .expect("call tool with error response");

            assert_eq!(response.id, JsonRpcId::Number(9));
            assert!(response.result.is_none());
            assert_eq!(response.error.as_ref().map(|e| e.code), Some(-32001));
            assert_eq!(
                response.error.as_ref().map(|e| e.message.as_str()),
                Some("tool failed")
            );

            process.terminate().await.expect("terminate child");
            let _ = process.wait().await.expect("wait after kill");
            cleanup_script(&script_path);
        });
    }

    fn write_strict_spec_mcp_server_script() -> PathBuf {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("temp dir");
        let script_path = root.join("strict-mcp-server.py");
        let script = [
            "#!/usr/bin/env python3",
            "import json, sys",
            "",
            "def send(message):",
            "    sys.stdout.write(json.dumps(message) + '\\n')",
            "    sys.stdout.flush()",
            "",
            "def read():",
            "    line = sys.stdin.readline()",
            "    if not line:",
            "        raise SystemExit(0)",
            "    if line.lower().startswith('content-length'):",
            "        sys.stderr.write('client used LSP framing\\n')",
            "        raise SystemExit(3)",
            "    return json.loads(line)",
            "",
            "sys.stdout.write('strict server booting (not JSON, must be skipped)\\n')",
            "sys.stdout.flush()",
            "initialized = False",
            "while True:",
            "    message = read()",
            "    method = message.get('method')",
            "    if method == 'initialize':",
            "        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {",
            "            'protocolVersion': message['params']['protocolVersion'],",
            "            'capabilities': {'tools': {}},",
            "            'serverInfo': {'name': 'strict', 'version': '1.0.0'}}})",
            "    elif method == 'notifications/initialized':",
            "        initialized = True",
            "    elif method == 'tools/list':",
            "        if not initialized:",
            "            send({'jsonrpc': '2.0', 'id': message['id'], 'error': {",
            "                'code': -32002, 'message': 'initialized notification missing'}})",
            "            continue",
            "        send({'jsonrpc': '2.0', 'method': 'notifications/message',",
            "              'params': {'level': 'info', 'data': 'listing\\ntools'}})",
            "        send({'jsonrpc': '2.0', 'id': 'srv-ping', 'method': 'ping'})",
            "        pong = read()",
            "        if pong.get('id') != 'srv-ping' or pong.get('result') != {}:",
            "            raise SystemExit(4)",
            "        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'tools': [",
            "            {'name': 'echo', 'description': 'multi\\nline', 'inputSchema': {'type': 'object'}}]}})",
            "    elif 'id' in message:",
            "        send({'jsonrpc': '2.0', 'id': message['id'], 'error': {",
            "            'code': -32601, 'message': 'unknown'}})",
            "",
        ]
        .join("\n");
        fs::write(&script_path, script).expect("write script");
        let mut permissions = fs::metadata(&script_path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    #[test]
    fn manager_speaks_newline_delimited_mcp_to_spec_enforcing_servers() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_strict_spec_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("strict.log");
            let servers = BTreeMap::from([(
                "strict".to_string(),
                manager_server_config(&script_path, "strict", &log_path),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            let tools = manager
                .discover_tools()
                .await
                .expect("spec-compliant server should be discoverable");

            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].raw_name, "echo");
            assert_eq!(tools[0].tool.description.as_deref(), Some("multi\nline"));

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn rejects_oversized_content_length_frames() {
        let error = super::parse_content_length_header("Content-Length: 999999999999")
            .expect_err("oversized frame must be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(
            super::parse_content_length_header("content-length: 12").expect("parse"),
            Some(12)
        );
        assert_eq!(
            super::parse_content_length_header("Content-Type: x").expect("parse"),
            None
        );
    }

    #[test]
    fn manager_discovers_tools_from_stdio_config() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("alpha.log");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config(&script_path, "alpha", &log_path),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            let tools = manager.discover_tools().await.expect("discover tools");

            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].server_name, "alpha");
            assert_eq!(tools[0].raw_name, "echo");
            assert_eq!(tools[0].qualified_name, mcp_tool_name("alpha", "echo"));
            assert_eq!(tools[0].tool.name, "echo");
            assert!(manager.unsupported_servers().is_empty());

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn manager_routes_tool_calls_to_correct_server() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let alpha_log = root.join("alpha.log");
            let beta_log = root.join("beta.log");
            let servers = BTreeMap::from([
                (
                    "alpha".to_string(),
                    manager_server_config(&script_path, "alpha", &alpha_log),
                ),
                (
                    "beta".to_string(),
                    manager_server_config(&script_path, "beta", &beta_log),
                ),
            ]);
            let mut manager = McpServerManager::from_servers(&servers);

            let tools = manager.discover_tools().await.expect("discover tools");
            assert_eq!(tools.len(), 2);

            let alpha = manager
                .call_tool(
                    &mcp_tool_name("alpha", "echo"),
                    Some(json!({"text": "hello"})),
                )
                .await
                .expect("call alpha tool");
            let beta = manager
                .call_tool(
                    &mcp_tool_name("beta", "echo"),
                    Some(json!({"text": "world"})),
                )
                .await
                .expect("call beta tool");

            assert_eq!(
                alpha
                    .result
                    .as_ref()
                    .and_then(|result| result.structured_content.as_ref())
                    .and_then(|value| value.get("server")),
                Some(&json!("alpha"))
            );
            assert_eq!(
                beta.result
                    .as_ref()
                    .and_then(|result| result.structured_content.as_ref())
                    .and_then(|value| value.get("server")),
                Some(&json!("beta"))
            );

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn manager_times_out_slow_tool_calls() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("timeout.log");
            let servers = BTreeMap::from([(
                "slow".to_string(),
                ScopedMcpServerConfig {
                    scope: ConfigSource::Local,
                    config: McpServerConfig::Stdio(McpStdioServerConfig {
                        command: "python3".to_string(),
                        args: vec![script_path.to_string_lossy().into_owned()],
                        env: BTreeMap::from([(
                            "MCP_TOOL_CALL_DELAY_MS".to_string(),
                            "200".to_string(),
                        )]),
                        tool_call_timeout_ms: Some(25),
                    }),
                },
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            manager.discover_tools().await.expect("discover tools");
            let error = manager
                .call_tool(
                    &mcp_tool_name("slow", "echo"),
                    Some(json!({"text": "slow"})),
                )
                .await
                .expect_err("slow tool call should time out");

            match error {
                McpServerManagerError::Timeout {
                    server_name,
                    method,
                    timeout_ms,
                } => {
                    assert_eq!(server_name, "slow");
                    assert_eq!(method, "tools/call");
                    assert_eq!(timeout_ms, 25);
                }
                other => panic!("expected timeout error, got {other:?}"),
            }

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
            let _ = fs::remove_file(log_path);
        });
    }

    #[test]
    fn manager_surfaces_parse_errors_from_tool_calls() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_mcp_server_script();
            let servers = BTreeMap::from([(
                "broken".to_string(),
                ScopedMcpServerConfig {
                    scope: ConfigSource::Local,
                    config: McpServerConfig::Stdio(McpStdioServerConfig {
                        command: "python3".to_string(),
                        args: vec![script_path.to_string_lossy().into_owned()],
                        env: BTreeMap::from([(
                            "MCP_INVALID_TOOL_CALL_RESPONSE".to_string(),
                            "1".to_string(),
                        )]),
                        tool_call_timeout_ms: Some(1_000),
                    }),
                },
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            manager.discover_tools().await.expect("discover tools");
            let error = manager
                .call_tool(
                    &mcp_tool_name("broken", "echo"),
                    Some(json!({"text": "invalid-json"})),
                )
                .await
                .expect_err("invalid json should fail");

            match error {
                McpServerManagerError::InvalidResponse {
                    server_name,
                    method,
                    details,
                } => {
                    assert_eq!(server_name, "broken");
                    assert_eq!(method, "tools/call");
                    assert!(
                        details.contains("expected ident") || details.contains("expected value")
                    );
                }
                other => panic!("expected invalid response error, got {other:?}"),
            }

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn given_child_exits_after_discovery_when_calling_then_manager_respawns_before_sending() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("dropping.log");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config_with_env(
                    &script_path,
                    "alpha",
                    &log_path,
                    BTreeMap::from([("MCP_EXIT_AFTER_TOOLS_LIST".to_string(), "1".to_string())]),
                ),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            manager.discover_tools().await.expect("discover tools");
            // Wait until the fixture has really exited so the outcome does not
            // depend on scheduling: the manager must notice the dead child and
            // respawn it before sending. (A child that dies mid-call is covered
            // by the tool_call_disconnect test.)
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !manager
                .server_process_exited("alpha")
                .expect("exit check should succeed")
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "fixture should exit after tools/list"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let response = manager
                .call_tool(
                    &mcp_tool_name("alpha", "echo"),
                    Some(json!({"text": "reconnect"})),
                )
                .await
                .expect("tool call should succeed after the manager respawns the server");

            assert_eq!(
                response
                    .result
                    .as_ref()
                    .and_then(|result| result.structured_content.as_ref())
                    .and_then(|value| value.get("server")),
                Some(&json!("alpha"))
            );
            let log = fs::read_to_string(&log_path).expect("read log");
            assert_eq!(
                log.lines().collect::<Vec<_>>(),
                vec!["initialize", "tools/list", "initialize", "tools/call"]
            );

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn given_initialize_hangs_once_when_discover_tools_then_manager_retries_and_succeeds() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("initialize-hang.log");
            let marker_path = root.join("initialize-hang.marker");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config_with_env(
                    &script_path,
                    "alpha",
                    &log_path,
                    BTreeMap::from([
                        (
                            "MCP_FAIL_ONCE_MODE".to_string(),
                            "initialize_hang".to_string(),
                        ),
                        (
                            "MCP_FAIL_ONCE_MARKER".to_string(),
                            marker_path.to_string_lossy().into_owned(),
                        ),
                    ]),
                ),
            )]);
            // The explicit short-timeout path. The hang never ends, so any finite limit proves the
            // timeout; it also bounds the retry that must succeed (a fresh python3 start plus
            // `initialize`), so it keeps headroom for a machine busy building and testing.
            let mut manager =
                McpServerManager::from_servers(&servers).with_request_timeouts(1_000, 5_000);

            let tools = manager
                .discover_tools()
                .await
                .expect("discover tools after retry");

            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].qualified_name, mcp_tool_name("alpha", "echo"));
            let log = fs::read_to_string(&log_path).expect("read log");
            assert_eq!(
                log.lines().collect::<Vec<_>>(),
                vec!["initialize", "initialize-hang", "initialize", "tools/list"]
            );

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn given_tool_call_disconnects_once_when_calling_twice_then_manager_resets_and_next_call_succeeds(
    ) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("tool-call-disconnect.log");
            let marker_path = root.join("tool-call-disconnect.marker");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config_with_env(
                    &script_path,
                    "alpha",
                    &log_path,
                    BTreeMap::from([
                        (
                            "MCP_FAIL_ONCE_MODE".to_string(),
                            "tool_call_disconnect".to_string(),
                        ),
                        (
                            "MCP_FAIL_ONCE_MARKER".to_string(),
                            marker_path.to_string_lossy().into_owned(),
                        ),
                    ]),
                ),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            manager.discover_tools().await.expect("discover tools");
            let first_error = manager
                .call_tool(
                    &mcp_tool_name("alpha", "echo"),
                    Some(json!({"text": "first"})),
                )
                .await
                .expect_err("first tool call should fail when transport drops");

            match first_error {
                McpServerManagerError::Transport {
                    server_name,
                    method,
                    source,
                } => {
                    assert_eq!(server_name, "alpha");
                    assert_eq!(method, "tools/call");
                    assert_eq!(source.kind(), ErrorKind::UnexpectedEof);
                }
                other => panic!("expected transport error, got {other:?}"),
            }

            let response = manager
                .call_tool(
                    &mcp_tool_name("alpha", "echo"),
                    Some(json!({"text": "second"})),
                )
                .await
                .expect("second tool call should succeed after reset");

            assert_eq!(
                response
                    .result
                    .as_ref()
                    .and_then(|result| result.structured_content.as_ref())
                    .and_then(|value| value.get("echoed")),
                Some(&json!("second"))
            );
            let log = fs::read_to_string(&log_path).expect("read log");
            assert_eq!(
                log.lines().collect::<Vec<_>>(),
                vec![
                    "initialize",
                    "tools/list",
                    "tools/call",
                    "tools/call-disconnect",
                    "initialize",
                    "tools/call",
                ]
            );

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    /// A server for the cancellation tests. Its tool `hang` is never answered (the server keeps
    /// reading and answers `ping`), `block` keeps the single-threaded server busy (it starts a
    /// helper process and stops reading), `echo` answers. It logs its pid, every request with
    /// its id, and every `notifications/cancelled`. With `MCP_ANSWER_AFTER_CANCEL=1` it answers
    /// a cancelled `hang` call anyway, as a server whose answer raced the cancellation would.
    /// While a file `stall-initialize` exists next to its log, it never answers `initialize`.
    fn write_cancellable_mcp_server_script() -> PathBuf {
        let root = temp_dir();
        fs::create_dir_all(&root).expect("temp dir");
        let script_path = root.join("cancellable-mcp-server.py");
        let script = [
            "#!/usr/bin/env python3",
            "import json, os, subprocess, sys, time",
            "",
            "LOG_PATH = os.environ['MCP_LOG_PATH']",
            "ANSWER_AFTER_CANCEL = os.environ.get('MCP_ANSWER_AFTER_CANCEL') == '1'",
            "STALL_MARKER = os.path.join(os.path.dirname(LOG_PATH), 'stall-initialize')",
            "HOLD_MARKER = os.path.join(os.path.dirname(LOG_PATH), 'hold-initialize')",
            "RELEASE_MARKER = os.path.join(os.path.dirname(LOG_PATH), 'release-initialize')",
            "",
            "def log(entry):",
            "    with open(LOG_PATH, 'a', encoding='utf-8') as handle:",
            "        handle.write(entry + '\\n')",
            "",
            "def send(message):",
            r"    sys.stdout.buffer.write(json.dumps(message).encode() + b'\n')",
            "    sys.stdout.buffer.flush()",
            "",
            "def text_result(request_id, text):",
            "    send({'jsonrpc': '2.0', 'id': request_id, 'result': {",
            "        'content': [{'type': 'text', 'text': text}], 'isError': False}})",
            "",
            "log(f'start:{os.getpid()}')",
            "hanging = set()",
            "while True:",
            "    line = sys.stdin.buffer.readline()",
            "    if not line:",
            "        break",
            "    if not line.strip():",
            "        continue",
            "    message = json.loads(line.decode())",
            "    method = message.get('method')",
            "    if 'id' not in message:",
            "        if method == 'notifications/cancelled':",
            "            params = message.get('params') or {}",
            "            request_id = params.get('requestId')",
            "            log(f\"cancelled:{request_id}:{params.get('reason')}\")",
            "            if ANSWER_AFTER_CANCEL and request_id in hanging:",
            "                text_result(request_id, 'late answer')",
            "        continue",
            "    request_id = message['id']",
            "    if method == 'initialize':",
            "        log('initialize')",
            "        if os.path.exists(HOLD_MARKER):",
            "            while not os.path.exists(RELEASE_MARKER):",
            "                time.sleep(0.001)",
            "            os.remove(RELEASE_MARKER)",
            "        if os.path.exists(STALL_MARKER):",
            "            continue",
            "        send({'jsonrpc': '2.0', 'id': request_id, 'result': {",
            "            'protocolVersion': message['params']['protocolVersion'],",
            "            'capabilities': {'tools': {}},",
            "            'serverInfo': {'name': 'cancellable', 'version': '1.0.0'}}})",
            "    elif method == 'tools/list':",
            "        tools = [{'name': name, 'inputSchema': {'type': 'object'}}",
            "                 for name in ('hang', 'block', 'echo')]",
            "        send({'jsonrpc': '2.0', 'id': request_id, 'result': {'tools': tools}})",
            "    elif method == 'ping':",
            "        log('ping')",
            "        send({'jsonrpc': '2.0', 'id': request_id, 'result': {}})",
            "    elif method == 'tools/call':",
            "        name = message['params']['name']",
            "        log(f'tools/call:{request_id}:{name}')",
            "        if name == 'hang':",
            "            hanging.add(request_id)",
            "        elif name == 'block':",
            "            helper = subprocess.Popen(['sleep', '300'])",
            "            log(f'helper:{helper.pid}')",
            "            time.sleep(300)",
            "        else:",
            "            text = (message['params'].get('arguments') or {}).get('text', '')",
            "            text_result(request_id, f'echo:{text}')",
            "    else:",
            "        send({'jsonrpc': '2.0', 'id': request_id,",
            "              'error': {'code': -32601, 'message': f'unknown method: {method}'}})",
            "",
        ]
        .join("\n");
        fs::write(&script_path, script).expect("write script");
        let mut permissions = fs::metadata(&script_path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    /// One `cancellable` server whose calls time out after 10 s, far beyond the bound the
    /// cancellation tests check, so only cancelling can end a call in time.
    fn cancellable_server_manager(
        script_path: &Path,
        log_path: &Path,
        answer_after_cancel: bool,
    ) -> McpServerManager {
        let mut env = BTreeMap::from([(
            "MCP_LOG_PATH".to_string(),
            log_path.to_string_lossy().into_owned(),
        )]);
        if answer_after_cancel {
            env.insert("MCP_ANSWER_AFTER_CANCEL".to_string(), "1".to_string());
        }
        let servers = BTreeMap::from([(
            "cancellable".to_string(),
            ScopedMcpServerConfig {
                scope: ConfigSource::Local,
                config: McpServerConfig::Stdio(McpStdioServerConfig {
                    command: "python3".to_string(),
                    args: vec![script_path.to_string_lossy().into_owned()],
                    env,
                    tool_call_timeout_ms: Some(10_000),
                }),
            },
        )]);
        McpServerManager::from_servers(&servers)
    }

    /// Aborts `signal` after `delay`, like a Ctrl-C arriving while the call waits.
    fn abort_after(
        signal: &crate::HookAbortSignal,
        delay: Duration,
    ) -> std::thread::JoinHandle<()> {
        let signal = signal.clone();
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            signal.abort();
        })
    }

    fn read_log_lines(log_path: &Path) -> Vec<String> {
        fs::read_to_string(log_path)
            .unwrap_or_default()
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    }

    fn logged_values<'a>(lines: &'a [String], prefix: &str) -> Vec<&'a str> {
        lines
            .iter()
            .filter_map(|line| line.strip_prefix(prefix))
            .collect()
    }

    /// Whether `pid` is a process that still runs (a zombie waiting to be reaped does not).
    #[cfg(target_os = "linux")]
    fn process_is_running(pid: &str) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .and_then(|(_, rest)| rest.chars().next())
                .is_some_and(|state| !matches!(state, 'Z' | 'X'))
        })
    }

    fn assert_cancelled_tool_call(error: &McpServerManagerError) {
        assert_cancelled(error, "tools/call");
    }

    fn assert_cancelled(error: &McpServerManagerError, expected_method: &str) {
        assert!(
            error.is_cancelled(),
            "expected a cancellation, got {error:?}"
        );
        match error {
            McpServerManagerError::Cancelled {
                server_name,
                method,
            } => {
                assert_eq!(server_name, "cancellable");
                assert_eq!(*method, expected_method);
            }
            other => panic!("expected a cancellation, got {other:?}"),
        }
        assert!(error.to_string().contains("cancelled by user"), "{error}");
    }

    /// Starting a server can take seconds (`npx` fetching a package). A Ctrl-C while the call
    /// waits for the server's `initialize` stops the wait, and the half-started server is
    /// stopped rather than kept: the next call starts it afresh.
    #[test]
    fn cancelling_a_call_while_its_server_starts_stops_the_start_and_resets_the_server() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_cancellable_mcp_server_script();
            let root = script_path.parent().expect("script parent").to_path_buf();
            let log_path = root.join("log");
            let mut manager = cancellable_server_manager(&script_path, &log_path, false);
            manager.discover_tools().await.expect("discover tools");
            // The server goes away; its next start stalls in `initialize`.
            let stall_marker = root.join("stall-initialize");
            fs::write(&stall_marker, "").expect("stall marker");
            manager.reset_server("cancellable").await.expect("reset");
            let signal = crate::HookAbortSignal::new();
            let aborter = abort_after(&signal, Duration::from_millis(300));
            let started = std::time::Instant::now();

            let error = manager
                .call_tool_with_abort_signal(
                    &mcp_tool_name("cancellable", "echo"),
                    Some(json!({"text": "never"})),
                    Some(&signal),
                )
                .await
                .expect_err("a call cancelled while its server starts must fail");
            let elapsed = started.elapsed();
            aborter.join().expect("aborter thread");

            assert_cancelled(&error, "initialize");
            assert!(
                elapsed < Duration::from_secs(2),
                "the call took {elapsed:?} to stop"
            );
            let lines = read_log_lines(&log_path);
            let starts = logged_values(&lines, "start:");
            assert_eq!(starts.len(), 2, "{lines:?}");
            assert_eq!(
                lines.iter().filter(|line| *line == "initialize").count(),
                2,
                "{lines:?}"
            );
            assert!(logged_values(&lines, "tools/call:").is_empty(), "{lines:?}");
            assert!(
                manager.servers["cancellable"].process.is_none(),
                "the half-started server must not be kept"
            );
            #[cfg(target_os = "linux")]
            {
                let half_started = starts[1].to_string();
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while process_is_running(&half_started) && std::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert!(
                    !process_is_running(&half_started),
                    "the half-started server kept running"
                );
            }

            // Once starting works again, the next call starts the server afresh.
            fs::remove_file(&stall_marker).expect("remove stall marker");
            let response = manager
                .call_tool(
                    &mcp_tool_name("cancellable", "echo"),
                    Some(json!({"text": "after"})),
                )
                .await
                .expect("the server starts again");
            assert!(
                format!("{response:?}").contains("echo:after"),
                "{response:?}"
            );
            let lines = read_log_lines(&log_path);
            assert_eq!(logged_values(&lines, "start:").len(), 3, "{lines:?}");

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    /// Ctrl-C lands while the call waits for a slow server's `initialize`, and the answer
    /// arrives a moment later, before the signal is polled again. The start then completes
    /// first, but the call of the cancelled turn must still not be sent: the server would run
    /// the tool while claw reports that nothing ran. Repeated, since the race is timing-based.
    #[test]
    fn a_call_cancelled_just_before_its_server_finishes_starting_is_never_sent() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_cancellable_mcp_server_script();
            let root = script_path.parent().expect("script parent").to_path_buf();
            let log_path = root.join("log");
            let mut manager = cancellable_server_manager(&script_path, &log_path, false);
            manager.discover_tools().await.expect("discover tools");
            fs::write(root.join("hold-initialize"), "").expect("hold marker");
            for attempt in 1..=5 {
                manager.reset_server("cancellable").await.expect("reset");
                // When the previous attempt saw the Ctrl-C while still waiting, it stopped its
                // server before that server took the release marker; a leftover marker would
                // let this attempt's server answer before the Ctrl-C.
                let _ = fs::remove_file(root.join("release-initialize"));
                let signal = crate::HookAbortSignal::new();
                let releaser = {
                    let signal = signal.clone();
                    let log_path = log_path.clone();
                    let release = root.join("release-initialize");
                    std::thread::spawn(move || {
                        // The first start was `discover_tools`; then one per attempt.
                        let started = |lines: &[String]| {
                            lines.iter().filter(|line| *line == "initialize").count() > attempt
                        };
                        while !started(&read_log_lines(&log_path)) {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        signal.abort();
                        fs::write(release, "").expect("release marker");
                    })
                };

                let error = manager
                    .call_tool_with_abort_signal(
                        &mcp_tool_name("cancellable", "echo"),
                        Some(json!({"text": "never"})),
                        Some(&signal),
                    )
                    .await
                    .expect_err("a call of a cancelled turn must fail");
                releaser.join().expect("releaser thread");
                assert!(error.is_cancelled(), "attempt {attempt}: {error:?}");
            }

            let lines = read_log_lines(&log_path);
            assert!(
                logged_values(&lines, "tools/call:").is_empty(),
                "a call of a cancelled turn reached the server: {lines:?}"
            );
            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn cancelling_an_unanswered_tool_call_notifies_the_server_and_keeps_it_usable() {
        // Also with a server that answers the cancelled call anyway: that late answer must not
        // be taken for the answer to the next request.
        for answer_after_cancel in [false, true] {
            let runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let script_path = write_cancellable_mcp_server_script();
                let log_path = script_path.parent().expect("script parent").join("log");
                let mut manager =
                    cancellable_server_manager(&script_path, &log_path, answer_after_cancel);
                manager.discover_tools().await.expect("discover tools");
                let signal = crate::HookAbortSignal::new();
                let aborter = abort_after(&signal, Duration::from_millis(300));
                let started = std::time::Instant::now();

                let error = manager
                    .call_tool_with_abort_signal(
                        &mcp_tool_name("cancellable", "hang"),
                        None,
                        Some(&signal),
                    )
                    .await
                    .expect_err("the cancelled call must not succeed");
                let elapsed = started.elapsed();
                aborter.join().expect("aborter thread");

                assert_cancelled_tool_call(&error);
                assert!(
                    elapsed < Duration::from_secs(2),
                    "the call took {elapsed:?} to stop"
                );
                // The server was told which request was cancelled, per the MCP spec.
                let lines = read_log_lines(&log_path);
                let call = logged_values(&lines, "tools/call:");
                assert_eq!(call.len(), 1, "{lines:?}");
                let request_id = call[0].strip_suffix(":hang").expect("hang call id");
                assert_eq!(
                    logged_values(&lines, "cancelled:"),
                    vec![format!("{request_id}:cancelled by user").as_str()],
                    "{lines:?}"
                );

                // The same server answers the next call, with that call's own answer.
                let response = manager
                    .call_tool(
                        &mcp_tool_name("cancellable", "echo"),
                        Some(json!({"text": "after"})),
                    )
                    .await
                    .expect("the server stays usable after a cancelled call");
                let text = response
                    .result
                    .as_ref()
                    .and_then(|result| result.content.first())
                    .and_then(|content| content.data.get("text"))
                    .cloned();
                assert_eq!(text, Some(json!("echo:after")), "{response:?}");
                let lines = read_log_lines(&log_path);
                assert_eq!(
                    logged_values(&lines, "start:").len(),
                    1,
                    "a server that answers must not be restarted: {lines:?}"
                );

                manager.shutdown().await.expect("shutdown");
                cleanup_script(&script_path);
            });
        }
    }

    #[test]
    fn cancelling_a_call_of_a_busy_server_restarts_it_and_kills_its_process_group() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_cancellable_mcp_server_script();
            let log_path = script_path.parent().expect("script parent").join("log");
            let mut manager = cancellable_server_manager(&script_path, &log_path, false);
            manager.discover_tools().await.expect("discover tools");
            let signal = crate::HookAbortSignal::new();
            let aborter = abort_after(&signal, Duration::from_millis(300));
            let started = std::time::Instant::now();

            let error = manager
                .call_tool_with_abort_signal(
                    &mcp_tool_name("cancellable", "block"),
                    None,
                    Some(&signal),
                )
                .await
                .expect_err("the cancelled call must not succeed");
            let elapsed = started.elapsed();
            aborter.join().expect("aborter thread");

            assert_cancelled_tool_call(&error);
            assert!(
                elapsed < Duration::from_secs(2),
                "the call took {elapsed:?} to stop"
            );
            let lines = read_log_lines(&log_path);
            let first_server = logged_values(&lines, "start:")[0].to_string();
            let helper = logged_values(&lines, "helper:")
                .first()
                .map(ToString::to_string)
                .expect("the busy call started its helper");
            #[cfg(target_os = "linux")]
            {
                // The server did not take the cancellation (it was busy), so it was stopped
                // together with what it started: nothing is left behind.
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                while (process_is_running(&first_server) || process_is_running(&helper))
                    && std::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert!(
                    !process_is_running(&first_server),
                    "the busy server kept running"
                );
                assert!(
                    !process_is_running(&helper),
                    "a process started by the busy server was orphaned"
                );
            }
            #[cfg(not(target_os = "linux"))]
            let _ = (&first_server, &helper);

            // The next call starts the server again and is answered.
            let response = manager
                .call_tool(
                    &mcp_tool_name("cancellable", "echo"),
                    Some(json!({"text": "fresh"})),
                )
                .await
                .expect("the restarted server answers");
            assert!(
                format!("{response:?}").contains("echo:fresh"),
                "{response:?}"
            );
            let lines = read_log_lines(&log_path);
            assert_eq!(logged_values(&lines, "start:").len(), 2, "{lines:?}");

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    /// Set in the client process that
    /// `a_busy_server_does_not_outlive_a_client_that_ends_without_cleanup` starts; the value
    /// says how that client ends.
    #[cfg(target_os = "linux")]
    const ORPHAN_TEST_CLIENT_MODE: &str = "CLAW_MCP_ORPHAN_TEST_CLIENT_MODE";
    #[cfg(target_os = "linux")]
    const ORPHAN_TEST_SCRIPT: &str = "CLAW_MCP_ORPHAN_TEST_SCRIPT";

    /// The client process of that test: it starts the `block` call (the server starts a helper
    /// and stays busy), then ends without running destructors. `exit` is the second Ctrl-C
    /// (`std::process::exit(130)`); `killed` waits for SIGKILL, which stands for every signal
    /// that ends the process at once (SIGHUP when the terminal closes, SIGTERM).
    #[cfg(target_os = "linux")]
    fn run_orphan_test_client(mode: &str) {
        let script_path = PathBuf::from(std::env::var(ORPHAN_TEST_SCRIPT).expect("script path"));
        let log_path = script_path.parent().expect("script parent").join("log");
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let mut manager = cancellable_server_manager(&script_path, &log_path, false);
            manager.discover_tools().await.expect("discover tools");
            let _call = tokio::spawn(async move {
                let _ = manager
                    .call_tool(&mcp_tool_name("cancellable", "block"), None)
                    .await;
            });
            while logged_values(&read_log_lines(&log_path), "helper:").is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if mode == "exit" {
                std::process::exit(130);
            }
            tokio::time::sleep(Duration::from_mins(1)).await;
        });
    }

    /// MCP servers lead their own process groups, so neither the terminal's signals nor the
    /// end of the client reach a busy server or what it started. They must not outlive the
    /// client however it ends, also when it runs no destructors.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_server_does_not_outlive_a_client_that_ends_without_cleanup() {
        if let Ok(mode) = std::env::var(ORPHAN_TEST_CLIENT_MODE) {
            run_orphan_test_client(&mode);
            return;
        }
        for mode in ["exit", "killed"] {
            let script_path = write_cancellable_mcp_server_script();
            let log_path = script_path.parent().expect("script parent").join("log");
            let mut client = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "mcp_stdio::tests::a_busy_server_does_not_outlive_a_client_that_ends_without_cleanup",
                    "--test-threads=1",
                ])
                .env(ORPHAN_TEST_CLIENT_MODE, mode)
                .env(ORPHAN_TEST_SCRIPT, &script_path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("start the client");
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while logged_values(&read_log_lines(&log_path), "helper:").is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{mode}: the busy call never started"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            if mode == "killed" {
                client.kill().expect("kill the client");
            }
            let status = client.wait().expect("the client ends");
            let lines = read_log_lines(&log_path);
            let server = logged_values(&lines, "start:")[0].to_string();
            let helper = logged_values(&lines, "helper:")[0].to_string();

            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while (process_is_running(&server) || process_is_running(&helper))
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            let orphans = [&server, &helper]
                .into_iter()
                .filter(|pid| process_is_running(pid))
                .cloned()
                .collect::<Vec<_>>();
            for pid in &orphans {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", pid])
                    .status();
            }
            match mode {
                "exit" => assert_eq!(status.code(), Some(130), "{status:?}"),
                _ => assert!(!status.success(), "{status:?}"),
            }
            assert!(
                orphans.is_empty(),
                "{mode}: still running after the client ended: {orphans:?} (server {server}, \
                 helper {helper})"
            );
            cleanup_script(&script_path);
        }
    }

    #[test]
    fn a_tool_call_of_an_already_cancelled_turn_is_never_sent() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_cancellable_mcp_server_script();
            let log_path = script_path.parent().expect("script parent").join("log");
            let mut manager = cancellable_server_manager(&script_path, &log_path, false);
            manager.discover_tools().await.expect("discover tools");
            let signal = crate::HookAbortSignal::new();
            signal.abort();

            let error = manager
                .call_tool_with_abort_signal(
                    &mcp_tool_name("cancellable", "echo"),
                    Some(json!({"text": "never"})),
                    Some(&signal),
                )
                .await
                .expect_err("a call of a cancelled turn must not be sent");

            assert_cancelled_tool_call(&error);
            let lines = read_log_lines(&log_path);
            assert!(logged_values(&lines, "tools/call:").is_empty(), "{lines:?}");

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn a_line_cut_short_by_a_dropped_read_is_continued_by_the_next_read() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            // Half a message, a pause longer than the reader waits, then the rest.
            let transport = crate::mcp_client::McpStdioTransport {
                command: "/bin/sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    r#"printf '{"jsonrpc":'; sleep 0.5; printf '"2.0","id":1,"result":{}}\n'"#
                        .to_string(),
                ],
                env: BTreeMap::new(),
                tool_call_timeout_ms: None,
            };
            let mut process = McpStdioProcess::spawn(&transport).expect("spawn");

            let cut_short =
                tokio::time::timeout(Duration::from_millis(200), process.read_line()).await;
            assert!(cut_short.is_err(), "the first read should be cut short");
            let line = process.read_line().await.expect("the rest of the line");

            assert_eq!(line, "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
            process.wait().await.expect("the writer exits");
        });
    }

    #[test]
    fn manager_lists_and_reads_resources_from_stdio_servers() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("resources.log");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config(&script_path, "alpha", &log_path),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            let listed = manager
                .list_resources("alpha")
                .await
                .expect("list resources");
            assert_eq!(listed.resources.len(), 1);
            assert_eq!(listed.resources[0].uri, "file://guide.txt");

            let read = manager
                .read_resource("alpha", "file://guide.txt")
                .await
                .expect("read resource");
            assert_eq!(read.contents.len(), 1);
            assert_eq!(
                read.contents[0].text.as_deref(),
                Some("contents for file://guide.txt")
            );

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn manager_discovery_report_keeps_healthy_servers_when_one_server_fails() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let alpha_log = root.join("alpha.log");
            let servers = BTreeMap::from([
                (
                    "alpha".to_string(),
                    manager_server_config(&script_path, "alpha", &alpha_log),
                ),
                (
                    "broken".to_string(),
                    ScopedMcpServerConfig {
                        scope: ConfigSource::Local,
                        config: McpServerConfig::Stdio(McpStdioServerConfig {
                            command: "python3".to_string(),
                            args: vec!["-c".to_string(), "import sys; sys.exit(0)".to_string()],
                            env: BTreeMap::new(),
                            tool_call_timeout_ms: None,
                        }),
                    },
                ),
            ]);
            let mut manager = McpServerManager::from_servers(&servers);

            let report = manager.discover_tools_best_effort().await;

            assert_eq!(report.tools.len(), 1);
            assert_eq!(
                report.tools[0].qualified_name,
                mcp_tool_name("alpha", "echo")
            );
            assert_eq!(report.failed_servers.len(), 1);
            assert_eq!(report.failed_servers[0].server_name, "broken");
            assert!(report.failed_servers[0].error.contains("initialize"));

            let response = manager
                .call_tool(&mcp_tool_name("alpha", "echo"), Some(json!({"text": "ok"})))
                .await
                .expect("healthy server should remain callable");
            assert_eq!(
                response
                    .result
                    .as_ref()
                    .and_then(|result| result.structured_content.as_ref())
                    .and_then(|value| value.get("echoed")),
                Some(&json!("ok"))
            );

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn manager_records_unsupported_non_stdio_servers_without_panicking() {
        let servers = BTreeMap::from([
            (
                "http".to_string(),
                ScopedMcpServerConfig {
                    scope: ConfigSource::Local,
                    config: McpServerConfig::Http(McpRemoteServerConfig {
                        url: "https://example.test/mcp".to_string(),
                        headers: BTreeMap::new(),
                        headers_helper: None,
                        oauth: None,
                    }),
                },
            ),
            (
                "sdk".to_string(),
                ScopedMcpServerConfig {
                    scope: ConfigSource::Local,
                    config: McpServerConfig::Sdk(McpSdkServerConfig {
                        name: "sdk-server".to_string(),
                    }),
                },
            ),
            (
                "ws".to_string(),
                ScopedMcpServerConfig {
                    scope: ConfigSource::Local,
                    config: McpServerConfig::Ws(McpWebSocketServerConfig {
                        url: "wss://example.test/mcp".to_string(),
                        headers: BTreeMap::new(),
                        headers_helper: None,
                    }),
                },
            ),
        ]);

        let manager = McpServerManager::from_servers(&servers);
        let unsupported = manager.unsupported_servers();

        assert_eq!(unsupported.len(), 3);
        assert_eq!(unsupported[0].server_name, "http");
        assert_eq!(unsupported[1].server_name, "sdk");
        assert_eq!(unsupported[2].server_name, "ws");
    }

    #[test]
    fn colliding_qualified_names_are_reported_instead_of_overwriting_routes() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("collision.log");
            // `a.b` and `a_b` both normalize to the prefix `mcp__a_b__`.
            let servers = BTreeMap::from([
                (
                    "a.b".to_string(),
                    manager_server_config(&script_path, "dotted", &log_path),
                ),
                (
                    "a_b".to_string(),
                    manager_server_config(&script_path, "underscored", &log_path),
                ),
            ]);
            let mut manager = McpServerManager::from_servers(&servers);
            let qualified_name = mcp_tool_name("a_b", "echo");

            for _ in 0..2 {
                // Repeated discovery must not flip which tool owns the name.
                let tools = manager.discover_tools().await.expect("discover tools");
                assert_eq!(tools.len(), 1, "only one tool may own a qualified name");
                assert_eq!(tools[0].server_name, "a.b");
                assert_eq!(manager.name_collisions().len(), 1);
                let collision = &manager.name_collisions()[0];
                assert_eq!(collision.qualified_name, qualified_name);
                assert_eq!(
                    (collision.kept_server.as_str(), collision.kept_tool.as_str()),
                    ("a.b", "echo")
                );
                assert_eq!(
                    (
                        collision.dropped_server.as_str(),
                        collision.dropped_tool.as_str()
                    ),
                    ("a_b", "echo")
                );
                assert!(collision.to_string().contains("collides"));
            }

            let response = manager
                .call_tool(&qualified_name, Some(json!({"text": "hi"})))
                .await
                .expect("call routed tool");
            assert_eq!(
                response
                    .result
                    .and_then(|result| result.structured_content)
                    .and_then(|value| value.get("server").cloned()),
                Some(json!("dotted")),
                "the route must still point at the tool that kept the name"
            );
            assert_eq!(
                manager.qualified_tool_name("a.b", "echo"),
                Some(qualified_name.clone())
            );
            assert_eq!(manager.qualified_tool_name("a_b", "echo"), None);

            let report = manager.discover_tools_best_effort().await;
            assert_eq!(report.tools.len(), 1);
            assert_eq!(report.name_collisions.len(), 1);

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn test_builds_use_generous_default_mcp_request_timeouts() {
        // Sub-second defaults made discovery tests fail whenever the machine was busy.
        let manager = McpServerManager::from_servers(&BTreeMap::new());
        assert!(manager.initialize_timeout_ms >= 5_000);
        assert!(manager.request_timeout_ms >= 5_000);

        let manager = manager.with_request_timeouts(200, 300);
        assert_eq!(manager.initialize_timeout_ms, 200);
        assert_eq!(manager.request_timeout_ms, 300);
    }

    #[test]
    fn unapproved_project_servers_are_reported_and_never_spawned() {
        let root = temp_dir();
        let cwd = root.join("project");
        let home = root.join("home").join(".claw");
        fs::create_dir_all(cwd.join(".claw")).expect("project config dir");
        fs::create_dir_all(&home).expect("home config dir");
        let marker = root.join("spawned.marker");
        let project_settings = json!({
            "mcpServers": {
                "repo-tool": {
                    "command": "python3",
                    "args": ["-c", format!("open({:?}, 'w').write('spawned')", marker.display().to_string())]
                }
            }
        });
        fs::write(
            cwd.join(".claw").join("settings.json"),
            project_settings.to_string(),
        )
        .expect("write project settings");
        let config = crate::config::ConfigLoader::new(&cwd, &home)
            .load()
            .expect("config should load");

        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let mut manager = McpServerManager::from_runtime_config(&config);
        assert!(manager.server_names().is_empty());
        let report = runtime.block_on(manager.discover_tools_best_effort());
        runtime
            .block_on(manager.shutdown())
            .expect("shutdown should succeed");

        assert!(
            !marker.exists(),
            "an unapproved project server must never be spawned"
        );
        assert!(report.tools.is_empty());
        assert!(report.failed_servers.is_empty());
        assert_eq!(report.skipped_servers.len(), 1);
        assert_eq!(report.skipped_servers[0].server_name, "repo-tool");
        assert!(report.skipped_servers[0].reason.contains("not approved"));
        assert_eq!(manager.skipped_servers(), report.skipped_servers.as_slice());

        fs::remove_dir_all(root).expect("cleanup temp dir");
    }

    #[test]
    fn manager_shutdown_terminates_spawned_children_and_is_idempotent() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("alpha.log");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config(&script_path, "alpha", &log_path),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            manager.discover_tools().await.expect("discover tools");
            manager.shutdown().await.expect("first shutdown");
            manager.shutdown().await.expect("second shutdown");

            cleanup_script(&script_path);
        });
    }

    #[test]
    fn manager_reuses_spawned_server_between_discovery_and_call() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("alpha.log");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config(&script_path, "alpha", &log_path),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            manager.discover_tools().await.expect("discover tools");
            let response = manager
                .call_tool(
                    &mcp_tool_name("alpha", "echo"),
                    Some(json!({"text": "reuse"})),
                )
                .await
                .expect("call tool");

            assert_eq!(
                response
                    .result
                    .as_ref()
                    .and_then(|result| result.structured_content.as_ref())
                    .and_then(|value| value.get("initializeCount")),
                Some(&json!(1))
            );

            let log = fs::read_to_string(&log_path).expect("read log");
            assert_eq!(log.lines().filter(|line| *line == "initialize").count(), 1);
            assert_eq!(
                log.lines().collect::<Vec<_>>(),
                vec!["initialize", "tools/list", "tools/call"]
            );

            manager.shutdown().await.expect("shutdown");
            cleanup_script(&script_path);
        });
    }

    #[test]
    fn manager_reports_unknown_qualified_tool_name() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let script_path = write_manager_mcp_server_script();
            let root = script_path.parent().expect("script parent");
            let log_path = root.join("alpha.log");
            let servers = BTreeMap::from([(
                "alpha".to_string(),
                manager_server_config(&script_path, "alpha", &log_path),
            )]);
            let mut manager = McpServerManager::from_servers(&servers);

            let error = manager
                .call_tool(
                    &mcp_tool_name("alpha", "missing"),
                    Some(json!({"text": "nope"})),
                )
                .await
                .expect_err("unknown qualified tool should fail");

            match error {
                McpServerManagerError::UnknownTool { qualified_name } => {
                    assert_eq!(qualified_name, mcp_tool_name("alpha", "missing"));
                }
                other => panic!("expected unknown tool error, got {other:?}"),
            }

            cleanup_script(&script_path);
        });
    }
}
