use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use telemetry::SessionTracer;

use crate::compact::{
    compact_session, estimate_session_tokens, CompactionConfig, CompactionResult,
};
use crate::config::RuntimeFeatureConfig;
use crate::hooks::{
    with_tool_abort_signal, HookAbortSignal, HookProgressReporter, HookRunResult, HookRunner,
};
use crate::permissions::{
    PermissionContext, PermissionOutcome, PermissionPolicy, PermissionPrompter,
};
use crate::session::{ContentBlock, ConversationMessage, MessageRole, Session, SessionError};
use crate::usage::{TokenUsage, UsageTracker};

const DEFAULT_AUTO_COMPACTION_INPUT_TOKENS_THRESHOLD: u32 = 100_000;
const AUTO_COMPACTION_THRESHOLD_ENV_VAR: &str = "CLAUDE_CODE_AUTO_COMPACT_INPUT_TOKENS";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiRequest {
    pub system_prompt: Vec<String>,
    pub messages: Vec<ConversationMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantEvent {
    TextDelta(String),
    ToolUse {
        id: String,
        name: String,
        input: String,
    },
    Usage(TokenUsage),
    PromptCache(PromptCacheEvent),
    MessageStop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptCacheEvent {
    pub unexpected: bool,
    pub reason: String,
    pub previous_cache_read_input_tokens: u32,
    pub current_cache_read_input_tokens: u32,
    pub token_drop: u32,
}

pub trait ApiClient {
    fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError>;
}

pub trait ToolExecutor {
    fn execute(&mut self, tool_name: &str, input: &str) -> Result<String, ToolError>;

    /// Whether `tool_name` names a tool this executor has. The name in a tool use comes from the
    /// model and can be anything (a path, a token), so the session trace records it only when
    /// this is `true` and writes [`UNKNOWN_TOOL_NAME`] otherwise. The default knows no tool.
    fn is_known_tool(&self, _tool_name: &str) -> bool {
        false
    }
}

/// Recorded in the session trace in place of a tool name the executor does not know.
pub const UNKNOWN_TOOL_NAME: &str = "unknown";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    message: String,
}

impl ToolError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl Display for ToolError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ToolError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeError {
    message: String,
    cancelled: bool,
}

impl RuntimeError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
        }
    }

    /// The turn was stopped through its abort signal (Ctrl-C), not by a failure.
    #[must_use]
    pub fn cancelled() -> Self {
        Self {
            message: TURN_CANCELLED_MESSAGE.to_string(),
            cancelled: true,
        }
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

const TURN_CANCELLED_MESSAGE: &str = "turn cancelled by user";
const TOOL_CANCELLED_MESSAGE: &str = "tool call cancelled by user before it ran";
const TOOL_NOT_RUN_MESSAGE: &str = "tool call not run: the turn failed before it";

impl Display for RuntimeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RuntimeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnSummary {
    pub assistant_messages: Vec<ConversationMessage>,
    pub tool_results: Vec<ConversationMessage>,
    pub prompt_cache_events: Vec<PromptCacheEvent>,
    pub iterations: usize,
    pub usage: TokenUsage,
    pub auto_compaction: Option<AutoCompactionEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoCompactionEvent {
    pub removed_message_count: usize,
}

pub struct ConversationRuntime<C, T> {
    session: Session,
    api_client: C,
    tool_executor: T,
    permission_policy: PermissionPolicy,
    system_prompt: Vec<String>,
    max_iterations: usize,
    usage_tracker: UsageTracker,
    hook_runner: HookRunner,
    auto_compaction_input_tokens_threshold: u32,
    /// `usage_tracker.turns()` when the runtime was built or last auto-compacted; only usage
    /// recorded after that describes the context that is about to be sent.
    auto_compaction_usage_mark: u32,
    hook_abort_signal: HookAbortSignal,
    hook_progress_reporter: Option<Box<dyn HookProgressReporter>>,
    session_tracer: Option<SessionTracer>,
}

impl<C, T> ConversationRuntime<C, T>
where
    C: ApiClient,
    T: ToolExecutor,
{
    #[must_use]
    pub fn new(
        session: Session,
        api_client: C,
        tool_executor: T,
        permission_policy: PermissionPolicy,
        system_prompt: Vec<String>,
    ) -> Self {
        Self::new_with_features(
            session,
            api_client,
            tool_executor,
            permission_policy,
            system_prompt,
            &RuntimeFeatureConfig::default(),
        )
    }

    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn new_with_features(
        session: Session,
        api_client: C,
        tool_executor: T,
        permission_policy: PermissionPolicy,
        system_prompt: Vec<String>,
        feature_config: &RuntimeFeatureConfig,
    ) -> Self {
        let usage_tracker = UsageTracker::from_session(&session);
        let auto_compaction_usage_mark = usage_tracker.turns();
        Self {
            session,
            api_client,
            tool_executor,
            permission_policy,
            system_prompt,
            max_iterations: usize::MAX,
            usage_tracker,
            hook_runner: HookRunner::from_feature_config(feature_config),
            auto_compaction_input_tokens_threshold: auto_compaction_threshold_from_env(),
            auto_compaction_usage_mark,
            hook_abort_signal: HookAbortSignal::default(),
            hook_progress_reporter: None,
            session_tracer: None,
        }
    }

    #[must_use]
    pub fn with_max_iterations(mut self, max_iterations: usize) -> Self {
        self.max_iterations = max_iterations;
        self
    }

    #[must_use]
    pub fn with_auto_compaction_input_tokens_threshold(mut self, threshold: u32) -> Self {
        self.auto_compaction_input_tokens_threshold = threshold;
        self
    }

    #[must_use]
    pub fn with_hook_abort_signal(mut self, hook_abort_signal: HookAbortSignal) -> Self {
        self.hook_abort_signal = hook_abort_signal;
        self
    }

    #[must_use]
    pub fn with_hook_progress_reporter(
        mut self,
        hook_progress_reporter: Box<dyn HookProgressReporter>,
    ) -> Self {
        self.hook_progress_reporter = Some(hook_progress_reporter);
        self
    }

    #[must_use]
    pub fn with_session_tracer(mut self, session_tracer: SessionTracer) -> Self {
        self.session_tracer = Some(session_tracer);
        self
    }

    fn run_pre_tool_use_hook(&mut self, tool_name: &str, input: &str) -> HookRunResult {
        if let Some(reporter) = self.hook_progress_reporter.as_mut() {
            self.hook_runner.run_pre_tool_use_with_context(
                tool_name,
                input,
                Some(&self.hook_abort_signal),
                Some(reporter.as_mut()),
            )
        } else {
            self.hook_runner.run_pre_tool_use_with_context(
                tool_name,
                input,
                Some(&self.hook_abort_signal),
                None,
            )
        }
    }

    fn run_post_tool_use_hook(
        &mut self,
        tool_name: &str,
        input: &str,
        output: &str,
        is_error: bool,
    ) -> HookRunResult {
        if let Some(reporter) = self.hook_progress_reporter.as_mut() {
            self.hook_runner.run_post_tool_use_with_context(
                tool_name,
                input,
                output,
                is_error,
                Some(&self.hook_abort_signal),
                Some(reporter.as_mut()),
            )
        } else {
            self.hook_runner.run_post_tool_use_with_context(
                tool_name,
                input,
                output,
                is_error,
                Some(&self.hook_abort_signal),
                None,
            )
        }
    }

    fn run_post_tool_use_failure_hook(
        &mut self,
        tool_name: &str,
        input: &str,
        output: &str,
    ) -> HookRunResult {
        if let Some(reporter) = self.hook_progress_reporter.as_mut() {
            self.hook_runner.run_post_tool_use_failure_with_context(
                tool_name,
                input,
                output,
                Some(&self.hook_abort_signal),
                Some(reporter.as_mut()),
            )
        } else {
            self.hook_runner.run_post_tool_use_failure_with_context(
                tool_name,
                input,
                output,
                Some(&self.hook_abort_signal),
                None,
            )
        }
    }

    #[allow(clippy::too_many_lines)]
    pub fn run_turn(
        &mut self,
        user_input: impl Into<String>,
        mut prompter: Option<&mut dyn PermissionPrompter>,
    ) -> Result<TurnSummary, RuntimeError> {
        let user_input = user_input.into();
        let turn_started = Instant::now();
        self.record_turn_started();
        if let Err(error) = self.session.push_user_text(user_input) {
            let error = RuntimeError::new(error.to_string());
            self.record_turn_failed(0, "session_write", &error, turn_started);
            return Err(error);
        }

        let mut assistant_messages = Vec::new();
        let mut tool_results = Vec::new();
        let mut prompt_cache_events = Vec::new();
        let mut iterations = 0;
        let mut auto_compaction = None;
        let mut turn_usage = TokenUsage::default();

        loop {
            iterations += 1;
            // Cancelled between requests (or while the tools of the last response ran): the
            // session is consistent, every tool use already has its result.
            if self.hook_abort_signal.is_aborted() {
                let error = RuntimeError::cancelled();
                self.record_turn_failed(iterations, "cancelled", &error, turn_started);
                return Err(error);
            }
            if iterations > self.max_iterations {
                let error = RuntimeError::new(
                    "conversation loop exceeded the maximum number of iterations",
                );
                self.record_turn_failed(iterations, "max_iterations", &error, turn_started);
                return Err(error);
            }

            // A long tool loop can outgrow the context window before the turn ends.
            auto_compaction = merge_auto_compaction(auto_compaction, self.maybe_auto_compact());
            let request = ApiRequest {
                system_prompt: self.system_prompt.clone(),
                messages: self.session.messages.clone(),
            };
            let request_started = Instant::now();
            let events = match self.api_client.stream(request) {
                Ok(events) => events,
                Err(error) => {
                    let error_kind = if error.is_cancelled() {
                        "cancelled"
                    } else {
                        "api_request"
                    };
                    self.record_turn_failed(iterations, error_kind, &error, turn_started);
                    return Err(error);
                }
            };
            let (assistant_message, usage, turn_prompt_cache_events) =
                match build_assistant_message(events) {
                    Ok(result) => result,
                    Err(error) => {
                        self.record_turn_failed(
                            iterations,
                            "invalid_response",
                            &error,
                            turn_started,
                        );
                        return Err(error);
                    }
                };
            let request_duration = request_started.elapsed();
            if let Some(usage) = usage {
                self.usage_tracker.record(usage);
                turn_usage = turn_usage.saturating_add(usage);
            }
            prompt_cache_events.extend(turn_prompt_cache_events);
            let pending_tool_uses = assistant_message
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, name, input } => {
                        Some((id.clone(), name.clone(), input.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            self.record_assistant_iteration(
                iterations,
                &assistant_message,
                pending_tool_uses.len(),
                usage,
                request_duration,
            );

            if let Err(error) = self.session.push_message(assistant_message.clone()) {
                let error = RuntimeError::new(error.to_string());
                self.record_turn_failed(iterations, "session_write", &error, turn_started);
                return Err(error);
            }
            assistant_messages.push(assistant_message);

            if pending_tool_uses.is_empty() {
                break;
            }

            for (tool_use_id, tool_name, input) in pending_tool_uses {
                if self.hook_abort_signal.is_aborted() {
                    // Answer the remaining tool uses so the saved session stays valid.
                    let result_message = ConversationMessage::tool_result(
                        tool_use_id,
                        tool_name,
                        TOOL_CANCELLED_MESSAGE.to_string(),
                        true,
                    );
                    if let Err(error) = self.session.push_message(result_message.clone()) {
                        return Err(self.fail_tool_loop(
                            iterations,
                            result_message,
                            &error,
                            turn_started,
                        ));
                    }
                    self.record_tool_finished(iterations, &result_message, "cancelled", None);
                    tool_results.push(result_message);
                    continue;
                }
                let pre_hook_result = self.run_pre_tool_use_hook(&tool_name, &input);
                let effective_input = pre_hook_result
                    .updated_input()
                    .map_or_else(|| input.clone(), ToOwned::to_owned);
                let permission_context = PermissionContext::new(
                    pre_hook_result.permission_override(),
                    pre_hook_result.permission_reason().map(ToOwned::to_owned),
                );

                let permission_outcome = if pre_hook_result.is_cancelled() {
                    PermissionOutcome::Deny {
                        reason: format_hook_message(
                            &pre_hook_result,
                            &format!("PreToolUse hook cancelled tool `{tool_name}`"),
                        ),
                    }
                } else if pre_hook_result.is_failed() {
                    PermissionOutcome::Deny {
                        reason: format_hook_message(
                            &pre_hook_result,
                            &format!("PreToolUse hook failed for tool `{tool_name}`"),
                        ),
                    }
                } else if pre_hook_result.is_denied() {
                    PermissionOutcome::Deny {
                        reason: format_hook_message(
                            &pre_hook_result,
                            &format!("PreToolUse hook denied tool `{tool_name}`"),
                        ),
                    }
                } else if let Some(prompt) = prompter.as_mut() {
                    self.permission_policy.authorize_with_context(
                        &tool_name,
                        &effective_input,
                        &permission_context,
                        Some(*prompt),
                    )
                } else {
                    self.permission_policy.authorize_with_context(
                        &tool_name,
                        &effective_input,
                        &permission_context,
                        None,
                    )
                };

                let (result_message, outcome, tool_duration) = match permission_outcome {
                    // Ctrl-C while the hook or the permission prompt waited: a later "yes" must
                    // not start the tool.
                    PermissionOutcome::Allow if self.hook_abort_signal.is_aborted() => (
                        ConversationMessage::tool_result(
                            tool_use_id,
                            tool_name,
                            TOOL_CANCELLED_MESSAGE.to_string(),
                            true,
                        ),
                        "cancelled",
                        None,
                    ),
                    PermissionOutcome::Allow => {
                        self.record_tool_started(iterations, &tool_name);
                        let tool_started = Instant::now();
                        let tool_executor = &mut self.tool_executor;
                        let (mut output, mut is_error) =
                            match with_tool_abort_signal(&self.hook_abort_signal, || {
                                tool_executor.execute(&tool_name, &effective_input)
                            }) {
                                Ok(output) => (output, false),
                                Err(error) => (error.to_string(), true),
                            };
                        let tool_duration = tool_started.elapsed();
                        // A tool that Ctrl-C cut off returns an error; it was cancelled, not
                        // failing.
                        let cut_off = is_error && self.hook_abort_signal.is_aborted();
                        output = merge_hook_feedback(pre_hook_result.messages(), output, false);

                        let post_hook_result = if is_error {
                            self.run_post_tool_use_failure_hook(
                                &tool_name,
                                &effective_input,
                                &output,
                            )
                        } else {
                            self.run_post_tool_use_hook(
                                &tool_name,
                                &effective_input,
                                &output,
                                false,
                            )
                        };
                        if post_hook_result.is_denied()
                            || post_hook_result.is_failed()
                            || post_hook_result.is_cancelled()
                        {
                            is_error = true;
                        }
                        output = merge_hook_feedback(
                            post_hook_result.messages(),
                            output,
                            post_hook_result.is_denied()
                                || post_hook_result.is_failed()
                                || post_hook_result.is_cancelled(),
                        );

                        (
                            ConversationMessage::tool_result(
                                tool_use_id,
                                tool_name,
                                output,
                                is_error,
                            ),
                            if cut_off {
                                "cancelled"
                            } else if is_error {
                                "error"
                            } else {
                                "success"
                            },
                            Some(tool_duration),
                        )
                    }
                    PermissionOutcome::Deny { reason } => (
                        ConversationMessage::tool_result(
                            tool_use_id,
                            tool_name,
                            merge_hook_feedback(pre_hook_result.messages(), reason, true),
                            true,
                        ),
                        "denied",
                        None,
                    ),
                };
                if let Err(error) = self.session.push_message(result_message.clone()) {
                    return Err(self.fail_tool_loop(
                        iterations,
                        result_message,
                        &error,
                        turn_started,
                    ));
                }
                self.record_tool_finished(iterations, &result_message, outcome, tool_duration);
                tool_results.push(result_message);
            }
        }

        let auto_compaction = merge_auto_compaction(auto_compaction, self.maybe_auto_compact());

        let summary = TurnSummary {
            assistant_messages,
            tool_results,
            prompt_cache_events,
            iterations,
            usage: self.usage_tracker.cumulative_usage(),
            auto_compaction,
        };
        self.record_turn_completed(&summary, turn_usage, turn_started.elapsed());

        Ok(summary)
    }

    /// The session file could not take a tool result. The tool already ran (or was cancelled),
    /// so its result stays in memory, together with an error result for every tool use still
    /// waiting: a caller that keeps this session, and saves it later, can continue from it
    /// instead of sending tool uses without results.
    fn fail_tool_loop(
        &mut self,
        iterations: usize,
        result_message: ConversationMessage,
        error: &SessionError,
        turn_started: Instant,
    ) -> RuntimeError {
        self.session.messages.push(result_message);
        answer_unanswered_tool_uses(&mut self.session.messages, TOOL_NOT_RUN_MESSAGE);
        let error = RuntimeError::new(error.to_string());
        self.record_turn_failed(iterations, "session_write", &error, turn_started);
        error
    }

    #[must_use]
    pub fn compact(&self, config: CompactionConfig) -> CompactionResult {
        compact_session(&self.session, config)
    }

    #[must_use]
    pub fn estimated_tokens(&self) -> usize {
        estimate_session_tokens(&self.session)
    }

    #[must_use]
    pub fn usage(&self) -> &UsageTracker {
        &self.usage_tracker
    }

    #[must_use]
    pub fn session(&self) -> &Session {
        &self.session
    }

    #[must_use]
    pub fn fork_session(&self, branch_name: Option<String>) -> Session {
        self.session.fork(branch_name)
    }

    #[must_use]
    pub fn into_session(self) -> Session {
        self.session
    }

    fn maybe_auto_compact(&mut self) -> Option<AutoCompactionEvent> {
        // Every request resends the whole conversation, so the latest request's prompt size is
        // the current context size; the sum over all requests grows quadratically instead.
        let context_input_tokens = self
            .usage_tracker
            .current_turn_usage()
            .context_input_tokens();
        if self.usage_tracker.turns() == self.auto_compaction_usage_mark
            || context_input_tokens < self.auto_compaction_input_tokens_threshold
        {
            return None;
        }

        let result = compact_session(
            &self.session,
            CompactionConfig {
                max_estimated_tokens: 0,
                ..CompactionConfig::default()
            },
        );

        if result.removed_message_count == 0 {
            return None;
        }

        self.session = result.compacted_session;
        self.auto_compaction_usage_mark = self.usage_tracker.turns();
        self.record_auto_compaction(result.removed_message_count, context_input_tokens);
        Some(AutoCompactionEvent {
            removed_message_count: result.removed_message_count,
        })
    }

    // The session trace carries metadata only: never the prompt, the assistant's text, tool
    // inputs or outputs, or error messages, which can all hold file contents or secrets. Errors
    // are recorded as a fixed `error_kind` label instead.

    fn record_turn_started(&self) {
        let Some(session_tracer) = &self.session_tracer else {
            return;
        };
        session_tracer.record("turn_started", Map::new());
    }

    fn record_assistant_iteration(
        &self,
        iteration: usize,
        assistant_message: &ConversationMessage,
        pending_tool_use_count: usize,
        usage: Option<TokenUsage>,
        request_duration: Duration,
    ) {
        let Some(session_tracer) = &self.session_tracer else {
            return;
        };

        let mut attributes = Map::new();
        attributes.insert("iteration".to_string(), Value::from(iteration as u64));
        attributes.insert(
            "duration_ms".to_string(),
            duration_ms_value(request_duration),
        );
        attributes.insert(
            "assistant_blocks".to_string(),
            Value::from(assistant_message.blocks.len() as u64),
        );
        attributes.insert(
            "pending_tool_use_count".to_string(),
            Value::from(pending_tool_use_count as u64),
        );
        if let Some(usage) = usage {
            insert_token_usage(&mut attributes, usage);
        }
        session_tracer.record("assistant_iteration_completed", attributes);
    }

    /// The name the trace records for `tool_name`: itself for a tool the executor has,
    /// [`UNKNOWN_TOOL_NAME`] for a name the model made up.
    fn traced_tool_name(&self, tool_name: &str) -> Value {
        Value::from(if self.tool_executor.is_known_tool(tool_name) {
            tool_name
        } else {
            UNKNOWN_TOOL_NAME
        })
    }

    fn record_tool_started(&self, iteration: usize, tool_name: &str) {
        let Some(session_tracer) = &self.session_tracer else {
            return;
        };

        let mut attributes = Map::new();
        attributes.insert("iteration".to_string(), Value::from(iteration as u64));
        attributes.insert("tool_name".to_string(), self.traced_tool_name(tool_name));
        session_tracer.record("tool_execution_started", attributes);
    }

    /// `outcome` is `success`, `error`, `denied` or `cancelled`; `duration` is the tool call's
    /// own run time (hooks excluded) and only set when the tool ran.
    fn record_tool_finished(
        &self,
        iteration: usize,
        result_message: &ConversationMessage,
        outcome: &'static str,
        duration: Option<Duration>,
    ) {
        let Some(session_tracer) = &self.session_tracer else {
            return;
        };

        let Some(ContentBlock::ToolResult {
            tool_name,
            is_error,
            ..
        }) = result_message.blocks.first()
        else {
            return;
        };

        let mut attributes = Map::new();
        attributes.insert("iteration".to_string(), Value::from(iteration as u64));
        attributes.insert("tool_name".to_string(), self.traced_tool_name(tool_name));
        attributes.insert("outcome".to_string(), Value::from(outcome));
        attributes.insert("is_error".to_string(), Value::Bool(*is_error));
        if let Some(duration) = duration {
            attributes.insert("duration_ms".to_string(), duration_ms_value(duration));
        }
        session_tracer.record("tool_execution_finished", attributes);
    }

    fn record_turn_completed(
        &self,
        summary: &TurnSummary,
        turn_usage: TokenUsage,
        duration: Duration,
    ) {
        let Some(session_tracer) = &self.session_tracer else {
            return;
        };

        let mut attributes = Map::new();
        attributes.insert(
            "iterations".to_string(),
            Value::from(summary.iterations as u64),
        );
        attributes.insert("duration_ms".to_string(), duration_ms_value(duration));
        attributes.insert(
            "assistant_messages".to_string(),
            Value::from(summary.assistant_messages.len() as u64),
        );
        attributes.insert(
            "tool_results".to_string(),
            Value::from(summary.tool_results.len() as u64),
        );
        attributes.insert(
            "prompt_cache_events".to_string(),
            Value::from(summary.prompt_cache_events.len() as u64),
        );
        insert_token_usage(&mut attributes, turn_usage);
        session_tracer.record("turn_completed", attributes);
    }

    /// `error_kind` is one of `cancelled`, `max_iterations`, `api_request`, `invalid_response`
    /// or `session_write`; the error's message is not recorded.
    fn record_turn_failed(
        &self,
        iteration: usize,
        error_kind: &'static str,
        error: &RuntimeError,
        turn_started: Instant,
    ) {
        let Some(session_tracer) = &self.session_tracer else {
            return;
        };

        let mut attributes = Map::new();
        attributes.insert("iteration".to_string(), Value::from(iteration as u64));
        attributes.insert(
            "duration_ms".to_string(),
            duration_ms_value(turn_started.elapsed()),
        );
        attributes.insert("error_kind".to_string(), Value::from(error_kind));
        attributes.insert("cancelled".to_string(), Value::Bool(error.is_cancelled()));
        session_tracer.record("turn_failed", attributes);
    }

    fn record_auto_compaction(&self, removed_message_count: usize, context_input_tokens: u32) {
        let Some(session_tracer) = &self.session_tracer else {
            return;
        };

        let mut attributes = Map::new();
        attributes.insert("trigger".to_string(), Value::from("auto"));
        attributes.insert(
            "removed_message_count".to_string(),
            Value::from(removed_message_count as u64),
        );
        attributes.insert(
            "context_input_tokens".to_string(),
            Value::from(context_input_tokens),
        );
        session_tracer.record("session_compacted", attributes);
    }
}

fn duration_ms_value(duration: Duration) -> Value {
    Value::from(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

fn insert_token_usage(attributes: &mut Map<String, Value>, usage: TokenUsage) {
    attributes.insert("input_tokens".to_string(), Value::from(usage.input_tokens));
    attributes.insert(
        "output_tokens".to_string(),
        Value::from(usage.output_tokens),
    );
    attributes.insert(
        "cache_creation_input_tokens".to_string(),
        Value::from(usage.cache_creation_input_tokens),
    );
    attributes.insert(
        "cache_read_input_tokens".to_string(),
        Value::from(usage.cache_read_input_tokens),
    );
}

fn merge_auto_compaction(
    earlier: Option<AutoCompactionEvent>,
    later: Option<AutoCompactionEvent>,
) -> Option<AutoCompactionEvent> {
    match (earlier, later) {
        (Some(earlier), Some(later)) => Some(AutoCompactionEvent {
            removed_message_count: earlier.removed_message_count + later.removed_message_count,
        }),
        (earlier, later) => earlier.or(later),
    }
}

#[must_use]
pub fn auto_compaction_threshold_from_env() -> u32 {
    parse_auto_compaction_threshold(
        std::env::var(AUTO_COMPACTION_THRESHOLD_ENV_VAR)
            .ok()
            .as_deref(),
    )
}

#[must_use]
fn parse_auto_compaction_threshold(value: Option<&str>) -> u32 {
    value
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|threshold| *threshold > 0)
        .unwrap_or(DEFAULT_AUTO_COMPACTION_INPUT_TOKENS_THRESHOLD)
}

fn build_assistant_message(
    events: Vec<AssistantEvent>,
) -> Result<
    (
        ConversationMessage,
        Option<TokenUsage>,
        Vec<PromptCacheEvent>,
    ),
    RuntimeError,
> {
    let mut text = String::new();
    let mut blocks = Vec::new();
    let mut prompt_cache_events = Vec::new();
    let mut finished = false;
    let mut usage = None;

    for event in events {
        match event {
            AssistantEvent::TextDelta(delta) => text.push_str(&delta),
            AssistantEvent::ToolUse { id, name, input } => {
                flush_text_block(&mut text, &mut blocks);
                blocks.push(ContentBlock::ToolUse { id, name, input });
            }
            AssistantEvent::Usage(value) => usage = Some(value),
            AssistantEvent::PromptCache(event) => prompt_cache_events.push(event),
            AssistantEvent::MessageStop => {
                finished = true;
            }
        }
    }

    flush_text_block(&mut text, &mut blocks);

    if !finished {
        return Err(RuntimeError::new(
            "assistant stream ended without a message stop event",
        ));
    }
    if blocks.is_empty() {
        return Err(RuntimeError::new("assistant stream produced no content"));
    }

    Ok((
        ConversationMessage::assistant_with_usage(blocks, usage),
        usage,
        prompt_cache_events,
    ))
}

fn flush_text_block(text: &mut String, blocks: &mut Vec<ContentBlock>) {
    if !text.is_empty() {
        blocks.push(ContentBlock::Text {
            text: std::mem::take(text),
        });
    }
}

/// Appends an error result for each tool use of the last assistant message that has none yet.
fn answer_unanswered_tool_uses(messages: &mut Vec<ConversationMessage>, output: &str) {
    let Some(assistant_index) = messages
        .iter()
        .rposition(|message| message.role == MessageRole::Assistant)
    else {
        return;
    };
    let answered = messages[assistant_index + 1..]
        .iter()
        .flat_map(|message| &message.blocks)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let unanswered = messages[assistant_index]
        .blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, .. } if !answered.contains(id.as_str()) => Some(
                ConversationMessage::tool_result(id.clone(), name.clone(), output, true),
            ),
            _ => None,
        })
        .collect::<Vec<_>>();
    messages.extend(unanswered);
}

fn format_hook_message(result: &HookRunResult, fallback: &str) -> String {
    if result.messages().is_empty() {
        fallback.to_string()
    } else {
        result.messages().join("\n")
    }
}

fn merge_hook_feedback(messages: &[String], output: String, is_error: bool) -> String {
    if messages.is_empty() {
        return output;
    }

    let mut sections = Vec::new();
    if !output.trim().is_empty() {
        sections.push(output);
    }
    let label = if is_error {
        "Hook feedback (error)"
    } else {
        "Hook feedback"
    };
    sections.push(format!("{label}:\n{}", messages.join("\n")));
    sections.join("\n\n")
}

type ToolHandler = Box<dyn FnMut(&str) -> Result<String, ToolError>>;

#[derive(Default)]
pub struct StaticToolExecutor {
    handlers: BTreeMap<String, ToolHandler>,
}

impl StaticToolExecutor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn register(
        mut self,
        tool_name: impl Into<String>,
        handler: impl FnMut(&str) -> Result<String, ToolError> + 'static,
    ) -> Self {
        self.handlers.insert(tool_name.into(), Box::new(handler));
        self
    }
}

impl ToolExecutor for StaticToolExecutor {
    fn execute(&mut self, tool_name: &str, input: &str) -> Result<String, ToolError> {
        self.handlers
            .get_mut(tool_name)
            .ok_or_else(|| ToolError::new(format!("unknown tool: {tool_name}")))?(input)
    }

    fn is_known_tool(&self, tool_name: &str) -> bool {
        self.handlers.contains_key(tool_name)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_assistant_message, parse_auto_compaction_threshold, ApiClient, ApiRequest,
        AssistantEvent, AutoCompactionEvent, ConversationRuntime, PromptCacheEvent, RuntimeError,
        StaticToolExecutor, ToolExecutor, DEFAULT_AUTO_COMPACTION_INPUT_TOKENS_THRESHOLD,
    };
    use crate::compact::CompactionConfig;
    use crate::config::{RuntimeFeatureConfig, RuntimeHookConfig};
    use crate::permissions::{
        PermissionMode, PermissionPolicy, PermissionPromptDecision, PermissionPrompter,
        PermissionRequest,
    };
    use crate::prompt::{ProjectContext, SystemPromptBuilder};
    use crate::session::{ContentBlock, MessageRole, Session};
    use crate::usage::TokenUsage;
    use crate::ToolError;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};
    use telemetry::{
        FileSinkLimits, FileTelemetrySink, MemoryTelemetrySink, SessionTraceRecord, SessionTracer,
        TelemetryEvent,
    };

    struct ScriptedApiClient {
        call_count: usize,
    }

    impl ApiClient for ScriptedApiClient {
        fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
            self.call_count += 1;
            match self.call_count {
                1 => {
                    assert!(request
                        .messages
                        .iter()
                        .any(|message| message.role == MessageRole::User));
                    Ok(vec![
                        AssistantEvent::TextDelta("Let me calculate that.".to_string()),
                        AssistantEvent::ToolUse {
                            id: "tool-1".to_string(),
                            name: "add".to_string(),
                            input: "2,2".to_string(),
                        },
                        AssistantEvent::Usage(TokenUsage {
                            input_tokens: 20,
                            output_tokens: 6,
                            cache_creation_input_tokens: 1,
                            cache_read_input_tokens: 2,
                        }),
                        AssistantEvent::MessageStop,
                    ])
                }
                2 => {
                    let last_message = request
                        .messages
                        .last()
                        .expect("tool result should be present");
                    assert_eq!(last_message.role, MessageRole::Tool);
                    Ok(vec![
                        AssistantEvent::TextDelta("The answer is 4.".to_string()),
                        AssistantEvent::Usage(TokenUsage {
                            input_tokens: 24,
                            output_tokens: 4,
                            cache_creation_input_tokens: 1,
                            cache_read_input_tokens: 3,
                        }),
                        AssistantEvent::PromptCache(PromptCacheEvent {
                            unexpected: true,
                            reason:
                                "cache read tokens dropped while prompt fingerprint remained stable"
                                    .to_string(),
                            previous_cache_read_input_tokens: 6_000,
                            current_cache_read_input_tokens: 1_000,
                            token_drop: 5_000,
                        }),
                        AssistantEvent::MessageStop,
                    ])
                }
                _ => unreachable!("extra API call"),
            }
        }
    }

    struct PromptAllowOnce;

    impl PermissionPrompter for PromptAllowOnce {
        fn decide(&mut self, request: &PermissionRequest) -> PermissionPromptDecision {
            assert_eq!(request.tool_name, "add");
            PermissionPromptDecision::Allow
        }
    }

    #[test]
    fn runs_user_to_tool_to_result_loop_end_to_end_and_tracks_usage() {
        let api_client = ScriptedApiClient { call_count: 0 };
        let tool_executor = StaticToolExecutor::new().register("add", |input| {
            let total = input
                .split(',')
                .map(|part| part.parse::<i32>().expect("input must be valid integer"))
                .sum::<i32>();
            Ok(total.to_string())
        });
        let permission_policy = PermissionPolicy::new(PermissionMode::WorkspaceWrite);
        let system_prompt = SystemPromptBuilder::new()
            .with_project_context(ProjectContext {
                cwd: PathBuf::from("/tmp/project"),
                current_date: "2026-03-31".to_string(),
                git_status: None,
                git_diff: None,
                instruction_files: Vec::new(),
            })
            .with_os("linux", "6.8")
            .build();
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            api_client,
            tool_executor,
            permission_policy,
            system_prompt,
        );

        let summary = runtime
            .run_turn("what is 2 + 2?", Some(&mut PromptAllowOnce))
            .expect("conversation loop should succeed");

        assert_eq!(summary.iterations, 2);
        assert_eq!(summary.assistant_messages.len(), 2);
        assert_eq!(summary.tool_results.len(), 1);
        assert_eq!(summary.prompt_cache_events.len(), 1);
        assert_eq!(runtime.session().messages.len(), 4);
        assert_eq!(summary.usage.output_tokens, 10);
        assert_eq!(summary.auto_compaction, None);
        assert!(matches!(
            runtime.session().messages[1].blocks[1],
            ContentBlock::ToolUse { .. }
        ));
        assert!(matches!(
            runtime.session().messages[2].blocks[0],
            ContentBlock::ToolResult {
                is_error: false,
                ..
            }
        ));
    }

    #[test]
    fn abort_signal_cancels_the_turn_and_answers_the_remaining_tool_uses() {
        struct TwoToolsOnce {
            calls: usize,
        }
        impl ApiClient for TwoToolsOnce {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                self.calls += 1;
                assert_eq!(
                    self.calls, 1,
                    "a cancelled turn must not send another request"
                );
                Ok(vec![
                    AssistantEvent::ToolUse {
                        id: "tool-1".to_string(),
                        name: "add".to_string(),
                        input: "2,2".to_string(),
                    },
                    AssistantEvent::ToolUse {
                        id: "tool-2".to_string(),
                        name: "add".to_string(),
                        input: "3,3".to_string(),
                    },
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let executed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executed_in_tool = Arc::clone(&executed);
        // Ctrl-C arrives while the first tool runs; the tool sees the turn's signal.
        let tool_executor = StaticToolExecutor::new().register("add", move |_input| {
            executed_in_tool.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::current_tool_abort_signal()
                .expect("tools run with the turn's abort signal")
                .abort();
            Ok("4".to_string())
        });
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            TwoToolsOnce { calls: 0 },
            tool_executor,
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        );

        let error = runtime
            .run_turn("add twice", Some(&mut PromptAllowOnce))
            .expect_err("the turn should be cancelled");

        assert!(error.is_cancelled(), "{error}");
        assert_eq!(executed.load(std::sync::atomic::Ordering::SeqCst), 1);
        let messages = &runtime.session().messages;
        assert_eq!(messages.len(), 4, "{messages:#?}");
        assert!(matches!(
            &messages[2].blocks[0],
            ContentBlock::ToolResult { is_error: false, output, .. } if output == "4"
        ));
        assert!(matches!(
            &messages[3].blocks[0],
            ContentBlock::ToolResult { is_error: true, tool_use_id, output, .. }
                if tool_use_id == "tool-2" && output.contains("cancelled")
        ));
        assert!(!RuntimeError::new("boom").is_cancelled());
    }

    #[test]
    fn ctrl_c_during_the_permission_prompt_keeps_an_approved_tool_from_running() {
        struct OneToolOnce;
        impl ApiClient for OneToolOnce {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                assert_eq!(request.messages.len(), 1, "a cancelled turn must stop");
                Ok(vec![
                    AssistantEvent::ToolUse {
                        id: "tool-1".to_string(),
                        name: "add".to_string(),
                        input: "2,2".to_string(),
                    },
                    AssistantEvent::MessageStop,
                ])
            }
        }
        /// Ctrl-C arrives while the prompt waits for input; the user then answers "y".
        struct InterruptedThenApproved(crate::HookAbortSignal);
        impl PermissionPrompter for InterruptedThenApproved {
            fn decide(&mut self, _request: &PermissionRequest) -> PermissionPromptDecision {
                self.0.abort();
                PermissionPromptDecision::Allow
            }
        }

        let executed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executed_in_tool = Arc::clone(&executed);
        let tool_executor = StaticToolExecutor::new().register("add", move |_input| {
            executed_in_tool.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("4".to_string())
        });
        let signal = crate::HookAbortSignal::new();
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            OneToolOnce,
            tool_executor,
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        )
        .with_hook_abort_signal(signal.clone());

        let error = runtime
            .run_turn("add", Some(&mut InterruptedThenApproved(signal)))
            .expect_err("the turn should be cancelled");

        assert!(error.is_cancelled(), "{error}");
        assert_eq!(executed.load(std::sync::atomic::Ordering::SeqCst), 0);
        let messages = &runtime.session().messages;
        assert_eq!(messages.len(), 3, "{messages:#?}");
        assert!(matches!(
            &messages[2].blocks[0],
            ContentBlock::ToolResult { is_error: true, tool_use_id, output, .. }
                if tool_use_id == "tool-1" && output.contains("cancelled")
        ));
    }

    #[test]
    fn a_session_write_failure_in_the_tool_loop_keeps_the_session_valid() {
        struct TwoToolsOnce;
        impl ApiClient for TwoToolsOnce {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                assert_eq!(request.messages.len(), 1, "the turn must not continue");
                Ok(vec![
                    AssistantEvent::ToolUse {
                        id: "tool-1".to_string(),
                        name: "add".to_string(),
                        input: "2,2".to_string(),
                    },
                    AssistantEvent::ToolUse {
                        id: "tool-2".to_string(),
                        name: "add".to_string(),
                        input: "3,3".to_string(),
                    },
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let root = temp_session_path("tool-loop-write-failure");
        fs::create_dir_all(&root).expect("temp dir");
        let session_path = root.join("session.jsonl");
        let executed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executed_in_tool = Arc::clone(&executed);
        let broken_path = session_path.clone();
        // The first tool breaks the session file (a directory now sits at its path), so its
        // result cannot be appended.
        let tool_executor = StaticToolExecutor::new().register("add", move |_input| {
            executed_in_tool.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            fs::remove_file(&broken_path).expect("session file exists");
            fs::create_dir_all(broken_path.join("blocker")).expect("blocking dir");
            Ok("4".to_string())
        });
        let mut runtime = ConversationRuntime::new(
            Session::new().with_persistence_path(session_path),
            TwoToolsOnce,
            tool_executor,
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        );

        let error = runtime
            .run_turn("add twice", Some(&mut PromptAllowOnce))
            .expect_err("the session write should fail the turn");
        let _ = fs::remove_dir_all(&root);

        assert!(!error.is_cancelled(), "{error}");
        assert_eq!(executed.load(std::sync::atomic::Ordering::SeqCst), 1);
        let messages = &runtime.session().messages;
        assert_eq!(messages.len(), 4, "{messages:#?}");
        assert!(matches!(
            &messages[2].blocks[0],
            ContentBlock::ToolResult { is_error: false, tool_use_id, output, .. }
                if tool_use_id == "tool-1" && output == "4"
        ));
        assert!(matches!(
            &messages[3].blocks[0],
            ContentBlock::ToolResult { is_error: true, tool_use_id, output, .. }
                if tool_use_id == "tool-2" && output.contains("not run")
        ));
    }

    fn trace_records(sink: &MemoryTelemetrySink) -> Vec<SessionTraceRecord> {
        sink.events()
            .into_iter()
            .filter_map(|event| match event {
                TelemetryEvent::SessionTrace(trace) => Some(trace),
                _ => None,
            })
            .collect()
    }

    fn trace_named<'a>(records: &'a [SessionTraceRecord], name: &str) -> &'a SessionTraceRecord {
        records
            .iter()
            .find(|record| record.name == name)
            .unwrap_or_else(|| panic!("no {name} record in {records:#?}"))
    }

    #[test]
    fn records_runtime_session_trace_events() {
        let sink = Arc::new(MemoryTelemetrySink::default());
        let tracer = SessionTracer::new("session-runtime", sink.clone());
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            ScriptedApiClient { call_count: 0 },
            StaticToolExecutor::new().register("add", |_input| Ok("4".to_string())),
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        )
        .with_session_tracer(tracer);

        runtime
            .run_turn("what is 2 + 2?", Some(&mut PromptAllowOnce))
            .expect("conversation loop should succeed");

        let records = trace_records(&sink);
        let trace_names = records
            .iter()
            .map(|trace| trace.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            trace_names,
            [
                "turn_started",
                "assistant_iteration_completed",
                "tool_execution_started",
                "tool_execution_finished",
                "assistant_iteration_completed",
                "turn_completed",
            ]
        );
    }

    #[test]
    fn session_trace_records_timings_tool_outcomes_and_token_usage() {
        let sink = Arc::new(MemoryTelemetrySink::default());
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            ScriptedApiClient { call_count: 0 },
            StaticToolExecutor::new().register("add", |_input| Ok("4".to_string())),
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        )
        .with_session_tracer(SessionTracer::new("session-fields", sink.clone()));

        runtime
            .run_turn("what is 2 + 2?", Some(&mut PromptAllowOnce))
            .expect("conversation loop should succeed");

        let records = trace_records(&sink);
        // The prompt is not part of the trace.
        assert!(trace_named(&records, "turn_started").attributes.is_empty());

        let first_request = trace_named(&records, "assistant_iteration_completed");
        assert_eq!(first_request.attributes["iteration"], 1);
        assert_eq!(first_request.attributes["input_tokens"], 20);
        assert_eq!(first_request.attributes["output_tokens"], 6);
        assert_eq!(first_request.attributes["cache_creation_input_tokens"], 1);
        assert_eq!(first_request.attributes["cache_read_input_tokens"], 2);
        assert!(first_request.attributes["duration_ms"].is_u64());

        let tool = trace_named(&records, "tool_execution_finished");
        assert_eq!(tool.attributes["tool_name"], "add");
        assert_eq!(tool.attributes["outcome"], "success");
        assert_eq!(tool.attributes["is_error"], false);
        assert!(tool.attributes["duration_ms"].is_u64());

        let turn = trace_named(&records, "turn_completed");
        assert_eq!(turn.attributes["iterations"], 2);
        assert!(turn.attributes["duration_ms"].is_u64());
        // This turn's usage: the sum of its two requests.
        assert_eq!(turn.attributes["input_tokens"], 44);
        assert_eq!(turn.attributes["output_tokens"], 10);
        assert_eq!(turn.attributes["cache_creation_input_tokens"], 2);
        assert_eq!(turn.attributes["cache_read_input_tokens"], 5);
    }

    /// A tool that Ctrl-C cuts off mid-run returns an error; the trace must say `cancelled`
    /// (with the time it ran), not `error`, so a user cancel is not counted as a failing tool.
    #[test]
    fn session_trace_records_a_tool_cut_off_by_ctrl_c_as_cancelled() {
        for cut_off in [true, false] {
            let sink = Arc::new(MemoryTelemetrySink::default());
            let tool_executor = StaticToolExecutor::new().register("add", move |_input| {
                if cut_off {
                    crate::current_tool_abort_signal()
                        .expect("tools run with the turn's abort signal")
                        .abort();
                    Err(ToolError::new(
                        "Command interrupted: the turn was cancelled",
                    ))
                } else {
                    Err(ToolError::new("add failed"))
                }
            });
            let mut runtime = ConversationRuntime::new(
                Session::new(),
                ScriptedApiClient { call_count: 0 },
                tool_executor,
                PermissionPolicy::new(PermissionMode::WorkspaceWrite),
                vec!["system".to_string()],
            )
            .with_session_tracer(SessionTracer::new("session-cut-off", sink.clone()));

            let _ = runtime.run_turn("what is 2 + 2?", Some(&mut PromptAllowOnce));

            let records = trace_records(&sink);
            let tool = trace_named(&records, "tool_execution_finished");
            assert_eq!(
                tool.attributes["outcome"],
                if cut_off { "cancelled" } else { "error" },
                "cut off: {cut_off}"
            );
            assert_eq!(tool.attributes["is_error"], true);
            assert!(tool.attributes["duration_ms"].is_u64(), "the tool ran");
        }
    }

    #[test]
    fn session_trace_records_denied_tools_and_failure_kinds_without_messages() {
        struct RejectPrompter;
        impl PermissionPrompter for RejectPrompter {
            fn decide(&mut self, _request: &PermissionRequest) -> PermissionPromptDecision {
                PermissionPromptDecision::Deny {
                    reason: "not now".to_string(),
                }
            }
        }
        /// Asks for a tool, then fails the follow-up request.
        struct ToolThenFailure {
            calls: usize,
        }
        impl ApiClient for ToolThenFailure {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                self.calls += 1;
                if self.calls == 1 {
                    return Ok(vec![
                        AssistantEvent::ToolUse {
                            id: "tool-1".to_string(),
                            name: "blocked".to_string(),
                            input: "{}".to_string(),
                        },
                        AssistantEvent::MessageStop,
                    ]);
                }
                Err(RuntimeError::new(
                    "api returned 401: invalid x-api-key sk-ant-leaked-key",
                ))
            }
        }

        let sink = Arc::new(MemoryTelemetrySink::default());
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            ToolThenFailure { calls: 0 },
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        )
        .with_session_tracer(SessionTracer::new("session-failure", sink.clone()));

        runtime
            .run_turn("use the tool", Some(&mut RejectPrompter))
            .expect_err("the second request fails");

        let records = trace_records(&sink);
        let tool = trace_named(&records, "tool_execution_finished");
        assert_eq!(tool.attributes["outcome"], "denied");
        assert_eq!(tool.attributes["is_error"], true);
        assert!(tool.attributes.get("duration_ms").is_none());
        let failed = trace_named(&records, "turn_failed");
        assert_eq!(failed.attributes["error_kind"], "api_request");
        assert_eq!(failed.attributes["cancelled"], false);
        assert_eq!(failed.attributes["iteration"], 2);
        assert!(failed.attributes.get("error").is_none());
        assert!(!format!("{records:?}").contains("sk-ant-leaked-key"));
    }

    #[test]
    fn session_trace_records_auto_compaction() {
        struct LargeContextApi;
        impl ApiClient for LargeContextApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Ok(vec![
                    AssistantEvent::TextDelta("done".to_string()),
                    AssistantEvent::Usage(input_usage(120_000)),
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let sink = Arc::new(MemoryTelemetrySink::default());
        let mut runtime = ConversationRuntime::new(
            seeded_session(),
            LargeContextApi,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        )
        .with_auto_compaction_input_tokens_threshold(100_000)
        .with_session_tracer(SessionTracer::new("session-compact", sink.clone()));

        runtime
            .run_turn("trigger", None)
            .expect("turn should succeed");

        let records = trace_records(&sink);
        let compacted = trace_named(&records, "session_compacted");
        assert_eq!(compacted.attributes["trigger"], "auto");
        assert_eq!(compacted.attributes["removed_message_count"], 2);
        assert_eq!(compacted.attributes["context_input_tokens"], 120_000);
    }

    /// Secrets in the prompt, a tool's input and output, the assistant's text and an error
    /// message go through two real turns; none of them may reach the telemetry file.
    #[test]
    fn telemetry_file_never_receives_prompt_tool_or_error_text() {
        const SECRETS: &[&str] = &[
            "PROMPT-SECRET-sk-ant-api03-prompt",
            "TOOL-INPUT-SECRET-/home/me/.ssh/id_ed25519",
            "TOOL-OUTPUT-SECRET-AKIAIOSFODNN7EXAMPLE",
            "ASSISTANT-SECRET-hunter2",
            "ERROR-SECRET-sk-ant-api03-error",
        ];
        struct SecretApi {
            calls: usize,
        }
        impl ApiClient for SecretApi {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                self.calls += 1;
                match self.calls {
                    1 => Ok(vec![
                        AssistantEvent::TextDelta(format!("Reading {}", SECRETS[3])),
                        AssistantEvent::ToolUse {
                            id: "tool-1".to_string(),
                            name: "read_secret".to_string(),
                            input: format!("{{\"path\":\"{}\"}}", SECRETS[1]),
                        },
                        AssistantEvent::Usage(input_usage(10)),
                        AssistantEvent::MessageStop,
                    ]),
                    2 => {
                        assert_eq!(
                            request.messages.last().map(|m| m.role),
                            Some(MessageRole::Tool)
                        );
                        Ok(vec![
                            AssistantEvent::TextDelta(format!("It says {}", SECRETS[2])),
                            AssistantEvent::Usage(input_usage(20)),
                            AssistantEvent::MessageStop,
                        ])
                    }
                    _ => Err(RuntimeError::new(format!("request failed: {}", SECRETS[4]))),
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "runtime-telemetry-redaction-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let path = dir.join("session-redaction.jsonl");
        let sink = Arc::new(FileTelemetrySink::new(&path));
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            SecretApi { calls: 0 },
            StaticToolExecutor::new().register("read_secret", |_input| {
                Ok(format!("contents: {}", SECRETS[2]))
            }),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        )
        .with_session_tracer(SessionTracer::new("session-redaction", sink.clone()));

        runtime
            .run_turn(format!("my key is {}", SECRETS[0]), None)
            .expect("first turn succeeds");
        runtime
            .run_turn(format!("again {}", SECRETS[0]), None)
            .expect_err("second turn fails");
        drop(runtime);
        assert!(sink.flush(std::time::Duration::from_secs(5)));

        let text = fs::read_to_string(&path).expect("telemetry file should be written");
        let _ = fs::remove_dir_all(&dir);
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} reached the file:\n{text}");
        }
        for fragment in ["hunter2", "AKIA", "id_ed25519", "sk-ant", "my key is"] {
            assert!(
                !text.contains(fragment),
                "{fragment} reached the file:\n{text}"
            );
        }
        // The metadata itself is there.
        for expected in [
            "\"name\":\"turn_started\"",
            "\"name\":\"tool_execution_finished\"",
            "\"tool_name\":\"read_secret\"",
            "\"name\":\"turn_completed\"",
            "\"input_tokens\":30",
            "\"name\":\"turn_failed\"",
            "\"error_kind\":\"api_request\"",
        ] {
            assert!(text.contains(expected), "missing {expected}:\n{text}");
        }
    }

    /// The tool names in a response come from the model, which may make one up (or be led to,
    /// by a prompt injection): only names of tools the executor has reach the trace.
    #[test]
    fn made_up_tool_names_are_traced_as_unknown() {
        const MADE_UP: &[&str] = &[
            "ghp_abcdefghijklmnop0123456789",
            "AKIAIOSFODNN7EXAMPLE",
            "/home/alice/acme/secret.txt",
        ];
        struct MadeUpToolsApi {
            calls: usize,
        }
        impl ApiClient for MadeUpToolsApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                self.calls += 1;
                if self.calls > 1 {
                    return Ok(vec![
                        AssistantEvent::TextDelta("done".to_string()),
                        AssistantEvent::MessageStop,
                    ]);
                }
                let mut events = MADE_UP
                    .iter()
                    .chain(std::iter::once(&"add"))
                    .enumerate()
                    .map(|(index, name)| AssistantEvent::ToolUse {
                        id: format!("tool-{index}"),
                        name: (*name).to_string(),
                        input: "{}".to_string(),
                    })
                    .collect::<Vec<_>>();
                events.push(AssistantEvent::MessageStop);
                Ok(events)
            }
        }

        for mode in [PermissionMode::DangerFullAccess, PermissionMode::ReadOnly] {
            let sink = Arc::new(MemoryTelemetrySink::default());
            let mut runtime = ConversationRuntime::new(
                Session::new(),
                MadeUpToolsApi { calls: 0 },
                StaticToolExecutor::new().register("add", |_input| Ok("4".to_string())),
                PermissionPolicy::new(mode).with_tool_requirement("add", PermissionMode::ReadOnly),
                vec!["system".to_string()],
            )
            .with_session_tracer(SessionTracer::new("session-made-up", sink.clone()));

            runtime
                .run_turn("hi", None)
                .expect("the turn should finish");

            let records = trace_records(&sink);
            let traced = |event: &str| {
                records
                    .iter()
                    .filter(|record| record.name == event)
                    .map(|record| record.attributes["tool_name"].as_str().expect("name"))
                    .collect::<Vec<_>>()
            };
            // Allowed, the made-up tools run (and fail as unknown); denied, they do not start.
            let started = match mode {
                PermissionMode::ReadOnly => vec!["add"],
                _ => vec!["unknown", "unknown", "unknown", "add"],
            };
            assert_eq!(traced("tool_execution_started"), started, "{mode:?}");
            assert_eq!(
                traced("tool_execution_finished"),
                ["unknown", "unknown", "unknown", "add"],
                "{mode:?}"
            );
            let trace = format!("{records:?}");
            for name in MADE_UP {
                assert!(!trace.contains(name), "{name} reached the trace: {trace}");
            }
        }
    }

    #[test]
    fn telemetry_write_failures_never_fail_the_turn() {
        let dir = std::env::temp_dir().join(format!(
            "runtime-telemetry-blocked-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        // A directory where the telemetry file should be: every write fails.
        let path = dir.join("session-blocked.jsonl");
        fs::create_dir_all(&path).expect("blocking dir");
        let warnings = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let collected = warnings.clone();
        let sink = Arc::new(FileTelemetrySink::with_options(
            &path,
            FileSinkLimits::default(),
            Arc::new(move |message: &str| {
                collected
                    .lock()
                    .expect("warnings")
                    .push(message.to_string());
            }),
        ));
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            ScriptedApiClient { call_count: 0 },
            StaticToolExecutor::new().register("add", |_input| Ok("4".to_string())),
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        )
        .with_session_tracer(SessionTracer::new("session-blocked", sink.clone()));

        let summary = runtime
            .run_turn("what is 2 + 2?", Some(&mut PromptAllowOnce))
            .expect("a broken telemetry file must not fail the turn");
        assert!(sink.flush(std::time::Duration::from_secs(5)));
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(summary.iterations, 2);
        let warnings = warnings.lock().expect("warnings");
        assert_eq!(warnings.len(), 1, "one warning, then silence: {warnings:?}");
    }

    #[test]
    fn records_denied_tool_results_when_prompt_rejects() {
        struct RejectPrompter;
        impl PermissionPrompter for RejectPrompter {
            fn decide(&mut self, _request: &PermissionRequest) -> PermissionPromptDecision {
                PermissionPromptDecision::Deny {
                    reason: "not now".to_string(),
                }
            }
        }

        struct SingleCallApiClient;
        impl ApiClient for SingleCallApiClient {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                if request
                    .messages
                    .iter()
                    .any(|message| message.role == MessageRole::Tool)
                {
                    return Ok(vec![
                        AssistantEvent::TextDelta("I could not use the tool.".to_string()),
                        AssistantEvent::MessageStop,
                    ]);
                }
                Ok(vec![
                    AssistantEvent::ToolUse {
                        id: "tool-1".to_string(),
                        name: "blocked".to_string(),
                        input: "secret".to_string(),
                    },
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let mut runtime = ConversationRuntime::new(
            Session::new(),
            SingleCallApiClient,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::WorkspaceWrite),
            vec!["system".to_string()],
        );

        let summary = runtime
            .run_turn("use the tool", Some(&mut RejectPrompter))
            .expect("conversation should continue after denied tool");

        assert_eq!(summary.tool_results.len(), 1);
        assert!(matches!(
            &summary.tool_results[0].blocks[0],
            ContentBlock::ToolResult { is_error: true, output, .. } if output == "not now"
        ));
    }

    #[test]
    fn denies_tool_use_when_pre_tool_hook_blocks() {
        struct SingleCallApiClient;
        impl ApiClient for SingleCallApiClient {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                if request
                    .messages
                    .iter()
                    .any(|message| message.role == MessageRole::Tool)
                {
                    return Ok(vec![
                        AssistantEvent::TextDelta("blocked".to_string()),
                        AssistantEvent::MessageStop,
                    ]);
                }
                Ok(vec![
                    AssistantEvent::ToolUse {
                        id: "tool-1".to_string(),
                        name: "blocked".to_string(),
                        input: r#"{"path":"secret.txt"}"#.to_string(),
                    },
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let mut runtime = ConversationRuntime::new_with_features(
            Session::new(),
            SingleCallApiClient,
            StaticToolExecutor::new().register("blocked", |_input| {
                panic!("tool should not execute when hook denies")
            }),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
            &RuntimeFeatureConfig::default().with_hooks(RuntimeHookConfig::new(
                vec![shell_snippet("printf 'blocked by hook'; exit 2")],
                Vec::new(),
                Vec::new(),
            )),
        );

        let summary = runtime
            .run_turn("use the tool", None)
            .expect("conversation should continue after hook denial");

        assert_eq!(summary.tool_results.len(), 1);
        let ContentBlock::ToolResult {
            is_error, output, ..
        } = &summary.tool_results[0].blocks[0]
        else {
            panic!("expected tool result block");
        };
        assert!(
            *is_error,
            "hook denial should produce an error result: {output}"
        );
        assert!(
            output.contains("denied tool") || output.contains("blocked by hook"),
            "unexpected hook denial output: {output:?}"
        );
    }

    #[test]
    fn denies_tool_use_when_pre_tool_hook_fails() {
        struct SingleCallApiClient;
        impl ApiClient for SingleCallApiClient {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                if request
                    .messages
                    .iter()
                    .any(|message| message.role == MessageRole::Tool)
                {
                    return Ok(vec![
                        AssistantEvent::TextDelta("failed".to_string()),
                        AssistantEvent::MessageStop,
                    ]);
                }
                Ok(vec![
                    AssistantEvent::ToolUse {
                        id: "tool-1".to_string(),
                        name: "blocked".to_string(),
                        input: r#"{"path":"secret.txt"}"#.to_string(),
                    },
                    AssistantEvent::MessageStop,
                ])
            }
        }

        // given
        let mut runtime = ConversationRuntime::new_with_features(
            Session::new(),
            SingleCallApiClient,
            StaticToolExecutor::new().register("blocked", |_input| {
                panic!("tool should not execute when hook fails")
            }),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
            &RuntimeFeatureConfig::default().with_hooks(RuntimeHookConfig::new(
                vec![shell_snippet("printf 'broken hook'; exit 1")],
                Vec::new(),
                Vec::new(),
            )),
        );

        // when
        let summary = runtime
            .run_turn("use the tool", None)
            .expect("conversation should continue after hook failure");

        // then
        assert_eq!(summary.tool_results.len(), 1);
        let ContentBlock::ToolResult {
            is_error, output, ..
        } = &summary.tool_results[0].blocks[0]
        else {
            panic!("expected tool result block");
        };
        assert!(
            *is_error,
            "hook failure should produce an error result: {output}"
        );
        assert!(
            output.contains("exited with status 1") || output.contains("broken hook"),
            "unexpected hook failure output: {output:?}"
        );
    }

    #[test]
    fn appends_post_tool_hook_feedback_to_tool_result() {
        struct TwoCallApiClient {
            calls: usize,
        }

        impl ApiClient for TwoCallApiClient {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                self.calls += 1;
                match self.calls {
                    1 => Ok(vec![
                        AssistantEvent::ToolUse {
                            id: "tool-1".to_string(),
                            name: "add".to_string(),
                            input: r#"{"lhs":2,"rhs":2}"#.to_string(),
                        },
                        AssistantEvent::MessageStop,
                    ]),
                    2 => {
                        assert!(request
                            .messages
                            .iter()
                            .any(|message| message.role == MessageRole::Tool));
                        Ok(vec![
                            AssistantEvent::TextDelta("done".to_string()),
                            AssistantEvent::MessageStop,
                        ])
                    }
                    _ => unreachable!("extra API call"),
                }
            }
        }

        let mut runtime = ConversationRuntime::new_with_features(
            Session::new(),
            TwoCallApiClient { calls: 0 },
            StaticToolExecutor::new().register("add", |_input| Ok("4".to_string())),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
            &RuntimeFeatureConfig::default().with_hooks(RuntimeHookConfig::new(
                vec![shell_snippet("printf 'pre hook ran'")],
                vec![shell_snippet("printf 'post hook ran'")],
                Vec::new(),
            )),
        );

        let summary = runtime
            .run_turn("use add", None)
            .expect("tool loop succeeds");

        assert_eq!(summary.tool_results.len(), 1);
        let ContentBlock::ToolResult {
            is_error, output, ..
        } = &summary.tool_results[0].blocks[0]
        else {
            panic!("expected tool result block");
        };
        assert!(
            !*is_error,
            "post hook should preserve non-error result: {output:?}"
        );
        assert!(
            output.contains('4'),
            "tool output missing value: {output:?}"
        );
        assert!(
            output.contains("pre hook ran"),
            "tool output missing pre hook feedback: {output:?}"
        );
        assert!(
            output.contains("post hook ran"),
            "tool output missing post hook feedback: {output:?}"
        );
    }

    #[test]
    fn appends_post_tool_use_failure_hook_feedback_to_tool_result() {
        struct TwoCallApiClient {
            calls: usize,
        }

        impl ApiClient for TwoCallApiClient {
            fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
                self.calls += 1;
                match self.calls {
                    1 => Ok(vec![
                        AssistantEvent::ToolUse {
                            id: "tool-1".to_string(),
                            name: "fail".to_string(),
                            input: r#"{"path":"README.md"}"#.to_string(),
                        },
                        AssistantEvent::MessageStop,
                    ]),
                    2 => {
                        assert!(request
                            .messages
                            .iter()
                            .any(|message| message.role == MessageRole::Tool));
                        Ok(vec![
                            AssistantEvent::TextDelta("done".to_string()),
                            AssistantEvent::MessageStop,
                        ])
                    }
                    _ => unreachable!("extra API call"),
                }
            }
        }

        // given
        let mut runtime = ConversationRuntime::new_with_features(
            Session::new(),
            TwoCallApiClient { calls: 0 },
            StaticToolExecutor::new()
                .register("fail", |_input| Err(ToolError::new("tool exploded"))),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
            &RuntimeFeatureConfig::default().with_hooks(RuntimeHookConfig::new(
                Vec::new(),
                vec![shell_snippet("printf 'post hook should not run'")],
                vec![shell_snippet("printf 'failure hook ran'")],
            )),
        );

        // when
        let summary = runtime
            .run_turn("use fail", None)
            .expect("tool loop succeeds");

        // then
        assert_eq!(summary.tool_results.len(), 1);
        let ContentBlock::ToolResult {
            is_error, output, ..
        } = &summary.tool_results[0].blocks[0]
        else {
            panic!("expected tool result block");
        };
        assert!(
            *is_error,
            "failure hook path should preserve error result: {output:?}"
        );
        assert!(
            output.contains("tool exploded"),
            "tool output missing failure reason: {output:?}"
        );
        assert!(
            output.contains("failure hook ran"),
            "tool output missing failure hook feedback: {output:?}"
        );
        assert!(
            !output.contains("post hook should not run"),
            "normal post hook should not run on tool failure: {output:?}"
        );
    }

    #[test]
    fn reconstructs_usage_tracker_from_restored_session() {
        struct SimpleApi;
        impl ApiClient for SimpleApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Ok(vec![
                    AssistantEvent::TextDelta("done".to_string()),
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let mut session = Session::new();
        session
            .messages
            .push(crate::session::ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "earlier".to_string(),
                }],
                Some(TokenUsage {
                    input_tokens: 11,
                    output_tokens: 7,
                    cache_creation_input_tokens: 2,
                    cache_read_input_tokens: 1,
                }),
            ));

        let runtime = ConversationRuntime::new(
            session,
            SimpleApi,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        );

        assert_eq!(runtime.usage().turns(), 1);
        assert_eq!(runtime.usage().cumulative_usage().total_tokens(), 21);
    }

    #[test]
    fn compacts_session_after_turns() {
        struct SimpleApi;
        impl ApiClient for SimpleApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Ok(vec![
                    AssistantEvent::TextDelta("done".to_string()),
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let mut runtime = ConversationRuntime::new(
            Session::new(),
            SimpleApi,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        );
        runtime.run_turn("a", None).expect("turn a");
        runtime.run_turn("b", None).expect("turn b");
        runtime.run_turn("c", None).expect("turn c");

        let result = runtime.compact(CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        });
        assert!(result.summary.contains("Conversation summary"));
        assert_eq!(
            result.compacted_session.messages[0].role,
            MessageRole::System
        );
        assert_eq!(
            result.compacted_session.session_id,
            runtime.session().session_id
        );
        assert!(result.compacted_session.compaction.is_some());
    }

    #[test]
    fn persists_conversation_turn_messages_to_jsonl_session() {
        struct SimpleApi;
        impl ApiClient for SimpleApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Ok(vec![
                    AssistantEvent::TextDelta("done".to_string()),
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let path = temp_session_path("persisted-turn");
        let session = Session::new().with_persistence_path(path.clone());
        let mut runtime = ConversationRuntime::new(
            session,
            SimpleApi,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        );

        runtime
            .run_turn("persist this turn", None)
            .expect("turn should succeed");

        let restored = Session::load_from_path(&path).expect("persisted session should reload");
        fs::remove_file(&path).expect("temp session file should be removable");

        assert_eq!(restored.messages.len(), 2);
        assert_eq!(restored.messages[0].role, MessageRole::User);
        assert_eq!(restored.messages[1].role, MessageRole::Assistant);
        assert_eq!(restored.session_id, runtime.session().session_id);
    }

    #[test]
    fn forks_runtime_session_without_mutating_original() {
        let mut session = Session::new();
        session
            .push_user_text("branch me")
            .expect("message should append");

        let runtime = ConversationRuntime::new(
            session.clone(),
            ScriptedApiClient { call_count: 0 },
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        );

        let forked = runtime.fork_session(Some("alt-path".to_string()));

        assert_eq!(forked.messages, session.messages);
        assert_ne!(forked.session_id, session.session_id);
        assert_eq!(
            forked
                .fork
                .as_ref()
                .map(|fork| (fork.parent_session_id.as_str(), fork.branch_name.as_deref())),
            Some((session.session_id.as_str(), Some("alt-path")))
        );
        assert!(runtime.session().fork.is_none());
    }

    fn temp_session_path(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("runtime-conversation-{label}-{nanos}.json"))
    }

    #[cfg(windows)]
    fn shell_snippet(script: &str) -> String {
        script.replace('\'', "\"")
    }

    #[cfg(not(windows))]
    fn shell_snippet(script: &str) -> String {
        script.to_string()
    }

    #[test]
    fn auto_compacts_when_latest_request_context_crosses_threshold() {
        struct SimpleApi;
        impl ApiClient for SimpleApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Ok(vec![
                    AssistantEvent::TextDelta("done".to_string()),
                    AssistantEvent::Usage(TokenUsage {
                        input_tokens: 120_000,
                        output_tokens: 4,
                        cache_creation_input_tokens: 0,
                        cache_read_input_tokens: 0,
                    }),
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let mut session = Session::new();
        session.messages = vec![
            crate::session::ConversationMessage::user_text("one"),
            crate::session::ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two".to_string(),
            }]),
            crate::session::ConversationMessage::user_text("three"),
            crate::session::ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "four".to_string(),
            }]),
        ];

        let mut runtime = ConversationRuntime::new(
            session,
            SimpleApi,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        )
        .with_auto_compaction_input_tokens_threshold(100_000);

        let summary = runtime
            .run_turn("trigger", None)
            .expect("turn should succeed");

        assert_eq!(
            summary.auto_compaction,
            Some(AutoCompactionEvent {
                removed_message_count: 2,
            })
        );
        assert_eq!(runtime.session().messages[0].role, MessageRole::System);
    }

    /// Every call but the last asks for one `noop` tool; call `n` reports `usages[n]`.
    struct ToolLoopApi {
        usages: Vec<Option<TokenUsage>>,
        requests: std::rc::Rc<std::cell::RefCell<Vec<ApiRequest>>>,
    }

    impl ApiClient for ToolLoopApi {
        fn stream(&mut self, request: ApiRequest) -> Result<Vec<AssistantEvent>, RuntimeError> {
            let call = {
                let mut requests = self.requests.borrow_mut();
                requests.push(request);
                requests.len() - 1
            };
            let mut events = if call + 1 < self.usages.len() {
                vec![AssistantEvent::ToolUse {
                    id: format!("tool-{call}"),
                    name: "noop".to_string(),
                    input: "{}".to_string(),
                }]
            } else {
                vec![AssistantEvent::TextDelta("done".to_string())]
            };
            if let Some(usage) = self.usages[call] {
                events.push(AssistantEvent::Usage(usage));
            }
            events.push(AssistantEvent::MessageStop);
            Ok(events)
        }
    }

    fn input_usage(input_tokens: u32) -> TokenUsage {
        TokenUsage {
            input_tokens,
            output_tokens: 10,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
        }
    }

    fn seeded_session() -> Session {
        let mut session = Session::new();
        session.messages = vec![
            crate::session::ConversationMessage::user_text("one"),
            crate::session::ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two".to_string(),
            }]),
            crate::session::ConversationMessage::user_text("three"),
            crate::session::ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "four".to_string(),
            }]),
        ];
        session
    }

    fn tool_loop_runtime(
        session: Session,
        usages: Vec<Option<TokenUsage>>,
    ) -> (
        ConversationRuntime<ToolLoopApi, StaticToolExecutor>,
        std::rc::Rc<std::cell::RefCell<Vec<ApiRequest>>>,
    ) {
        let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let runtime = ConversationRuntime::new(
            session,
            ToolLoopApi {
                usages,
                requests: requests.clone(),
            },
            StaticToolExecutor::new().register("noop", |_| Ok("ok".to_string())),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        )
        .with_auto_compaction_input_tokens_threshold(100_000);
        (runtime, requests)
    }

    #[test]
    fn does_not_auto_compact_when_only_the_sum_of_small_requests_crosses_threshold() {
        // Each request resends the whole (40k token) context; four of them add up to 160k,
        // but the context itself never gets near the 100k threshold.
        let (mut runtime, requests) =
            tool_loop_runtime(seeded_session(), vec![Some(input_usage(40_000)); 4]);

        let summary = runtime
            .run_turn("run some tools", None)
            .expect("turn should succeed");

        assert_eq!(requests.borrow().len(), 4);
        assert_eq!(summary.auto_compaction, None);
        assert_eq!(runtime.session().messages[0].role, MessageRole::User);
        assert_eq!(runtime.session().messages.len(), 4 + 1 + 7);
    }

    #[test]
    fn auto_compacts_mid_turn_before_the_next_request_overflows() {
        let (mut runtime, requests) = tool_loop_runtime(
            seeded_session(),
            vec![Some(input_usage(120_000)), Some(input_usage(10_000))],
        );

        let summary = runtime
            .run_turn("run a tool", None)
            .expect("turn should succeed");

        let requests = requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].messages[0].role,
            MessageRole::System,
            "the request after the oversized one should already be compacted"
        );
        assert!(matches!(
            requests[1].messages[1].blocks.as_slice(),
            [ContentBlock::Text { text }] if text == "four"
        ));
        assert_eq!(
            summary.auto_compaction,
            Some(AutoCompactionEvent {
                removed_message_count: 3,
            })
        );
    }

    #[test]
    fn counts_cache_tokens_toward_auto_compaction_context_size() {
        let (mut runtime, _requests) = tool_loop_runtime(
            seeded_session(),
            vec![Some(TokenUsage {
                input_tokens: 2_000,
                output_tokens: 10,
                cache_creation_input_tokens: 8_000,
                cache_read_input_tokens: 95_000,
            })],
        );

        let summary = runtime
            .run_turn("trigger", None)
            .expect("turn should succeed");

        assert_eq!(
            summary.auto_compaction,
            Some(AutoCompactionEvent {
                removed_message_count: 2,
            })
        );
    }

    #[test]
    fn ignores_stale_restored_usage_when_the_provider_reports_none() {
        // A restored (for example already compacted) session still carries the usage of an
        // old oversized request; it says nothing about the context sent in this turn.
        let mut session = seeded_session();
        session.messages[1].usage = Some(input_usage(150_000));
        let (mut runtime, _requests) = tool_loop_runtime(session, vec![None]);

        let summary = runtime
            .run_turn("trigger", None)
            .expect("turn should succeed");

        assert_eq!(summary.auto_compaction, None);
        assert_eq!(runtime.session().messages.len(), 6);
    }

    #[test]
    fn skips_auto_compaction_below_threshold() {
        struct SimpleApi;
        impl ApiClient for SimpleApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Ok(vec![
                    AssistantEvent::TextDelta("done".to_string()),
                    AssistantEvent::Usage(TokenUsage {
                        input_tokens: 99_999,
                        output_tokens: 4,
                        cache_creation_input_tokens: 0,
                        cache_read_input_tokens: 0,
                    }),
                    AssistantEvent::MessageStop,
                ])
            }
        }

        let mut runtime = ConversationRuntime::new(
            Session::new(),
            SimpleApi,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        )
        .with_auto_compaction_input_tokens_threshold(100_000);

        let summary = runtime
            .run_turn("trigger", None)
            .expect("turn should succeed");
        assert_eq!(summary.auto_compaction, None);
        assert_eq!(runtime.session().messages.len(), 2);
    }

    #[test]
    fn auto_compaction_threshold_defaults_and_parses_values() {
        assert_eq!(
            parse_auto_compaction_threshold(None),
            DEFAULT_AUTO_COMPACTION_INPUT_TOKENS_THRESHOLD
        );
        assert_eq!(parse_auto_compaction_threshold(Some("4321")), 4321);
        assert_eq!(
            parse_auto_compaction_threshold(Some("0")),
            DEFAULT_AUTO_COMPACTION_INPUT_TOKENS_THRESHOLD
        );
        assert_eq!(
            parse_auto_compaction_threshold(Some("not-a-number")),
            DEFAULT_AUTO_COMPACTION_INPUT_TOKENS_THRESHOLD
        );
    }

    #[test]
    fn build_assistant_message_requires_message_stop_event() {
        // given
        let events = vec![AssistantEvent::TextDelta("hello".to_string())];

        // when
        let error = build_assistant_message(events)
            .expect_err("assistant messages should require a stop event");

        // then
        assert!(error
            .to_string()
            .contains("assistant stream ended without a message stop event"));
    }

    #[test]
    fn build_assistant_message_requires_content() {
        // given
        let events = vec![AssistantEvent::MessageStop];

        // when
        let error =
            build_assistant_message(events).expect_err("assistant messages should require content");

        // then
        assert!(error
            .to_string()
            .contains("assistant stream produced no content"));
    }

    #[test]
    fn static_tool_executor_rejects_unknown_tools() {
        // given
        let mut executor = StaticToolExecutor::new();

        // when
        let error = executor
            .execute("missing", "{}")
            .expect_err("unregistered tools should fail");

        // then
        assert_eq!(error.to_string(), "unknown tool: missing");
    }

    #[test]
    fn run_turn_errors_when_max_iterations_is_exceeded() {
        struct LoopingApi;

        impl ApiClient for LoopingApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Ok(vec![
                    AssistantEvent::ToolUse {
                        id: "tool-1".to_string(),
                        name: "echo".to_string(),
                        input: "payload".to_string(),
                    },
                    AssistantEvent::MessageStop,
                ])
            }
        }

        // given
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            LoopingApi,
            StaticToolExecutor::new().register("echo", |input| Ok(input.to_string())),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        )
        .with_max_iterations(1);

        // when
        let error = runtime
            .run_turn("loop", None)
            .expect_err("conversation loop should stop after the configured limit");

        // then
        assert!(error
            .to_string()
            .contains("conversation loop exceeded the maximum number of iterations"));
    }

    #[test]
    fn run_turn_propagates_api_errors() {
        struct FailingApi;

        impl ApiClient for FailingApi {
            fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<Vec<AssistantEvent>, RuntimeError> {
                Err(RuntimeError::new("upstream failed"))
            }
        }

        // given
        let mut runtime = ConversationRuntime::new(
            Session::new(),
            FailingApi,
            StaticToolExecutor::new(),
            PermissionPolicy::new(PermissionMode::DangerFullAccess),
            vec!["system".to_string()],
        );

        // when
        let error = runtime
            .run_turn("hello", None)
            .expect_err("API failures should propagate");

        // then
        assert_eq!(error.to_string(), "upstream failed");
    }
}
