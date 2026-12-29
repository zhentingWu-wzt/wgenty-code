//! Subagent Loop — isolated agent loop for subagent execution.
//!
//! Control flow is [`crate::agent::runtime::run_agent_loop`]. This module
//! provides subagent-specific ports (guarding tools, progress observer,
//! non-root synthesis barrier) and exposes [`run_subagent_loop_with_permissions`]
//! for `task` / RLM / run_script callers.

use crate::agent::runtime::{
    run_agent_loop, ApiCompactor, ApiLlmPort, EventSink, HistoryStore, InboxPort, LlmPort,
    LoopHooks, LoopTurnState, MutexHistoryStore, RoundObserver, RunLoopArgs, RuntimeConfig,
    RuntimeError, RuntimeEvent, StreamStyle, SynthesisPort,
};
use crate::agent::{
    AgentCoordinator, AgentExecutionContext, AgentId, ChildResult, ChildTerminalStatus,
    CoordinatorError, JoinPolicy,
};
use crate::api::{ApiClient, ChatMessage};
use crate::config::resolve_context_window;
use crate::progress::{
    ErrorInfo, ErrorType, ProgressCallback, SubagentEvent, SubagentEventType, SubagentMetadata,
    SubagentProgress, SubagentStatus,
};
use crate::teams::agent_background_results::AgentBackgroundResults;
use crate::teams::approval_registry;
use crate::teams::failure_diagnostics::{
    redact_params, truncate_char_safe, FailedRoundContext, FailureRootCause, RetryAttempt,
    RetryOutcome, SubagentProgressSnapshot, ToolCallStep,
};
use crate::teams::guarding_tool_port::{
    format_permission_summary, GuardingToolPort, SubagentPermissionContext, SubagentPermissionSeed,
};
use crate::teams::mailbox::{Mailbox, TeamMessage};
use crate::teams::subagent_health::{FailureMode, FailureSignals};
use crate::teams::trace_sink::{compose_progress_callback, TraceSink};
use crate::tools::execution::background::BackgroundManager;
use crate::tools::meta::task::transcript::{new_transcript_id, save_minimal_transcript};
use crate::tools::ToolRegistry;
use crate::utils::stuck_detector::StuckDetector;
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Maximum length of a tool parameter summary string.
const MAX_PARAMS_SUMMARY_LEN: usize = 80;

/// Bounds for the failed-subagent progress snapshot delivered to the parent:
/// step count, artifact count, and per-entry length. Keeps `<child-results>`
/// payloads bounded regardless of how long the failed run ran.
pub const MAX_SNAPSHOT_STEPS: usize = 20;
pub const MAX_SNAPSHOT_ARTIFACTS: usize = 20;
pub const MAX_SNAPSHOT_ENTRY_LEN: usize = 120;

/// Extract a human-readable summary of the most meaningful tool parameters.
fn extract_params_summary(tool_name: &str, args: &serde_json::Value) -> String {
    let obj = match args.as_object() {
        Some(o) => o,
        None => return String::new(),
    };

    let keys: Vec<&str> = match tool_name {
        "file_read" | "read_file" | "file_write" | "write_file" => {
            vec!["file_path"]
        }
        "grep" | "search" => {
            if obj.contains_key("path") {
                vec!["pattern", "path"]
            } else {
                vec!["pattern"]
            }
        }
        "glob" | "file_glob" => {
            vec!["pattern"]
        }
        "run_shell_command" | "start_shell_session" | "shell" => {
            vec!["command"]
        }
        "web_fetch" | "web_search" => {
            vec!["url", "query"]
        }
        "task" | "delegate" => {
            vec!["description"]
        }
        "edit" | "file_edit" | "write" => {
            vec!["file_path"]
        }
        _ => obj.keys().map(|s| s.as_str()).take(2).collect(),
    };

    let parts: Vec<String> = keys
        .iter()
        .filter_map(|&k| {
            obj.get(k).map(|v| {
                let s = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if s.len() > MAX_PARAMS_SUMMARY_LEN {
                    let end = s.floor_char_boundary(MAX_PARAMS_SUMMARY_LEN);
                    format!("{}…", &s[..end])
                } else {
                    s
                }
            })
        })
        .collect();

    parts.join(", ")
}

/// Structured error returned by [`run_subagent_loop_with_permissions`] when a subagent fails.
#[derive(Debug, Clone)]
pub struct SubagentError {
    pub message: String,
    pub error_type: ErrorType,
    pub partial_result: Option<String>,
    /// Progress snapshot (completed steps + artifacts) captured from the
    /// observer's action log at the failure site; delivered to the parent with
    /// the failure diagnostic. `None` when the run failed before any tool call.
    pub progress: Option<SubagentProgressSnapshot>,
}

impl SubagentError {
    pub fn full_message(&self) -> String {
        match &self.partial_result {
            Some(partial) if !partial.trim().is_empty() => {
                format!(
                    "{}\n\n--- Partial results (before failure) ---\n{}",
                    self.message, partial
                )
            }
            _ => self.message.clone(),
        }
    }

    pub fn code(&self) -> &'static str {
        match &self.error_type {
            ErrorType::BudgetExceeded { .. } => "budget_exceeded",
            ErrorType::Timeout => "subagent_timeout",
            ErrorType::Stuck { .. } => "subagent_stuck",
            ErrorType::ToolError { .. } => "subagent_tool_error",
            ErrorType::ParseError { .. } => "subagent_parse_error",
            ErrorType::Cancelled => "subagent_cancelled",
            ErrorType::ModelUnavailable => "subagent_model_unavailable",
            ErrorType::Unknown => "subagent_error",
        }
    }
}

/// Classify a free-form `RuntimeError::Stream` message into an `ErrorType`.
///
/// Model-unavailable signatures (API HTTP errors, connection failures) map to
/// [`ErrorType::ModelUnavailable`] so the fallback layer can detect them.
/// "stuck"/"Stuck" stays [`ErrorType::Stuck`]. Everything else stays
/// [`ErrorType::Unknown`].
pub fn classify_stream_error(msg: &str) -> ErrorType {
    if msg.contains("stuck") || msg.contains("Stuck") {
        return ErrorType::Stuck {
            reason: msg.to_string(),
        };
    }
    if is_model_unavailable_message(msg) {
        return ErrorType::ModelUnavailable;
    }
    ErrorType::Unknown
}

/// Heuristic: does this stream failure message indicate the model endpoint was
/// unavailable? Matches "API error", "api error", "connection", "HTTP <status>",
/// or a `(NNN)` status-code parenthetical.
fn is_model_unavailable_message(msg: &str) -> bool {
    use std::sync::OnceLock;
    static HTTP_STATUS: OnceLock<regex::Regex> = OnceLock::new();
    static STATUS_PAREN: OnceLock<regex::Regex> = OnceLock::new();
    let http_status = HTTP_STATUS.get_or_init(|| {
        // word-boundary "HTTP" followed by optional whitespace and 3 digits
        regex::Regex::new(r"(?i)\bHTTP\b\s*\d{3}").expect("valid regex")
    });
    let status_paren =
        STATUS_PAREN.get_or_init(|| regex::Regex::new(r"\(\d{3}\)").expect("valid regex"));
    let lower = msg.to_lowercase();
    lower.contains("api error")
        || lower.contains("connection")
        || http_status.is_match(msg)
        || status_paren.is_match(msg)
}

impl std::fmt::Display for SubagentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.full_message())
    }
}

impl From<String> for SubagentError {
    fn from(msg: String) -> Self {
        SubagentError {
            message: msg,
            error_type: ErrorType::Unknown,
            partial_result: None,
            progress: None,
        }
    }
}

/// Extract a structured progress snapshot (completed steps + written/edited
/// artifacts) from the failed run's action log, for delivery to the parent
/// agent with the failure diagnostic. Steps are ordered, redacted (already so
/// in `params_summary`), and bounded; artifacts are heuristically extracted
/// from write-class tool summaries (`file_write`/`file_edit`/`apply_patch`
/// carry the path as their primary summary key).
pub fn build_progress_snapshot(action_log: &[SubagentEvent]) -> SubagentProgressSnapshot {
    let mut completed_steps = Vec::new();
    let mut artifacts = Vec::new();
    let mut pending: Option<(String, String)> = None;
    for event in action_log {
        match &event.event_type {
            SubagentEventType::Action {
                tool_name,
                params_summary,
            } => {
                pending = Some((tool_name.clone(), params_summary.clone()));
            }
            SubagentEventType::ToolResult { success, .. } => {
                if let Some((tool_name, params_summary)) = pending.take() {
                    if *success {
                        if completed_steps.len() < MAX_SNAPSHOT_STEPS {
                            let entry = format!("{tool_name}: {params_summary}");
                            let entry: String =
                                entry.chars().take(MAX_SNAPSHOT_ENTRY_LEN).collect();
                            completed_steps.push(entry);
                        }
                        if let Some(path) = artifact_path_from_summary(&tool_name, &params_summary)
                        {
                            if artifacts.len() < MAX_SNAPSHOT_ARTIFACTS
                                && !artifacts.contains(&path)
                            {
                                artifacts.push(path);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    SubagentProgressSnapshot {
        completed_steps,
        artifacts,
    }
}

/// Heuristic artifact-path extraction: write-class tools whose primary summary
/// key is the target path (`file_path` for file_write/file_edit, `path` for
/// apply_patch per `extract_params_summary`). Best-effort by design; may miss
/// or over-capture, which is acceptable for a recovery aid.
fn artifact_path_from_summary(tool_name: &str, params_summary: &str) -> Option<String> {
    let key = match tool_name {
        "file_write" | "write_file" | "file_edit" | "edit" => "file_path",
        "apply_patch" => "path",
        _ => return None,
    };
    let prefix = format!("{key}=");
    params_summary
        .strip_prefix(&prefix)
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
}

/// Classify a machine-readable error code into its canonical string form.
///
/// The loop's failure sites emit these exact `SubagentError::code()` tokens;
/// matching here (instead of re-running string heuristics on free text) keeps
/// parent-facing categories stable across `FailureMode::classify` changes.
pub fn failure_category_from_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "subagent_timeout" => "timeout",
        "budget_exceeded" => "token_budget",
        "subagent_stuck" => "stuck",
        "subagent_tool_error" => "tool_error",
        "subagent_parse_error" => "parse_error",
        "subagent_cancelled" => "cancelled",
        "subagent_model_unavailable" => "model_unavailable",
        "max_rounds_exceeded" => "max_rounds",
        "subagent_error" => "unknown",
        _ => return None,
    })
}

/// Structured failure diagnostics assembled at the capture site.
pub struct FailureDiagnostics {
    pub root_cause: FailureRootCause,
    pub failed_tool_sequence: Vec<ToolCallStep>,
    pub failed_round_context: Option<FailedRoundContext>,
    pub retry_history: Vec<RetryAttempt>,
}

/// Derive structured [`FailureSignals`] from capture-site data. Guardian
/// rejections come from the most recent `permission_denied` action-log event
/// (structured signal); sandbox/panic are best-effort matches on the error
/// message (the observer has no richer signal for those); user-cancellation
/// comes from the terminal status.
fn extract_failure_signals(
    error_msg: &str,
    status: SubagentStatus,
    action_log: &[SubagentEvent],
) -> FailureSignals {
    let mut signals = FailureSignals {
        user_cancelled: matches!(
            status,
            SubagentStatus::Cancelled | SubagentStatus::Cancelling
        ),
        ..Default::default()
    };
    for event in action_log.iter().rev() {
        if let SubagentEventType::Permission { kind, detail } = &event.event_type {
            if kind.contains("denied") || kind.contains("rejected") {
                signals.guardian_rejected_reason = Some(detail.clone());
                break;
            }
        }
    }
    let lower = error_msg.to_lowercase();
    signals.sandbox_failed = lower.contains("sandbox");
    signals.tool_panic = lower.contains("panic");
    signals
}

/// Build the failed-round tool-call sequence: the `Action` events after the
/// last `Thought` (the failing round), each paired with its `ToolResult` to
/// derive `elapsed_ms`. A trailing `Action` with no result emits with 0ms.
/// Parameter summaries are wrapped as JSON string values and run through
/// [`redact_params`] (no-op on string values, but keeps the contract for
/// future structured params).
fn build_failed_tool_sequence(action_log: &[SubagentEvent]) -> Vec<ToolCallStep> {
    let start = action_log
        .iter()
        .rposition(|e| matches!(e.event_type, SubagentEventType::Thought { .. }))
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut steps = Vec::new();
    let mut pending: Option<(String, String, u64)> = None;
    for event in &action_log[start..] {
        match &event.event_type {
            SubagentEventType::Action {
                tool_name,
                params_summary,
            } => {
                if let Some((name, summary, _)) = pending.take() {
                    steps.push(ToolCallStep {
                        tool_name: name,
                        params_summary: redact_params(serde_json::Value::String(summary)),
                        elapsed_ms: 0,
                    });
                }
                pending = Some((tool_name.clone(), params_summary.clone(), event.elapsed_ms));
            }
            SubagentEventType::ToolResult { .. } => {
                if let Some((name, summary, start_elapsed)) = pending.take() {
                    steps.push(ToolCallStep {
                        tool_name: name,
                        params_summary: redact_params(serde_json::Value::String(summary)),
                        elapsed_ms: event.elapsed_ms.saturating_sub(start_elapsed),
                    });
                }
            }
            _ => {}
        }
    }
    if let Some((name, summary, _)) = pending {
        steps.push(ToolCallStep {
            tool_name: name,
            params_summary: redact_params(serde_json::Value::String(summary)),
            elapsed_ms: 0,
        });
    }
    steps
}

/// Build the failed-round context: the last `Thought` text (falling back to
/// `text_snapshot`) as `assistant_text`, and the last `ToolResult` summary as
/// `final_tool_output`. Both are char-boundary truncated to `context_char_limit`.
/// Returns `None` when neither assistant text nor a tool output is available.
fn build_failed_round_context(
    action_log: &[SubagentEvent],
    text_snapshot: Option<&str>,
    context_char_limit: usize,
) -> Option<FailedRoundContext> {
    let assistant_text = action_log
        .iter()
        .rev()
        .find_map(|e| match &e.event_type {
            SubagentEventType::Thought { text } => Some(text.as_str()),
            _ => None,
        })
        .or(text_snapshot);
    let final_tool_output = action_log.iter().rev().find_map(|e| match &e.event_type {
        SubagentEventType::ToolResult { summary, .. } => Some(summary.as_str()),
        _ => None,
    });
    let (text, output) = match (assistant_text, final_tool_output) {
        (Some(t), Some(o)) => (t, o),
        (Some(t), None) => (t, ""),
        (None, Some(o)) => ("", o),
        (None, None) => return None,
    };
    Some(FailedRoundContext {
        assistant_text: truncate_char_safe(text, context_char_limit),
        final_tool_output: truncate_char_safe(output, context_char_limit),
    })
}

/// A retry-attempt signal captured from the execution path. The subagent loop
/// has no in-loop subagent-level retry today (the only re-attempt is the
/// parent-level `attempt_model_fallback` model re-dispatch, which spawns a
/// separate child run rather than retrying within one `ErrorInfo`). When a
/// subagent-level retry path is added, emit one `RetrySignal` per attempt and
/// [`build_retry_history`] will record it.
#[derive(Debug, Clone)]
pub struct RetrySignal {
    pub error: String,
    pub root_cause: FailureRootCause,
    pub strategy: String,
    pub outcome: RetryOutcome,
}

/// Build the retry-history from captured retry signals. Empty when no retries
/// occurred (the common single-attempt case); one [`RetryAttempt`] per retry
/// signal otherwise.
fn build_retry_history(signals: &[RetrySignal]) -> Vec<RetryAttempt> {
    signals
        .iter()
        .map(|s| RetryAttempt {
            error: s.error.clone(),
            root_cause: s.root_cause.clone(),
            strategy: s.strategy.clone(),
            outcome: s.outcome,
        })
        .collect()
}

/// Assemble the full failure-diagnostics triple at the capture site. Pure
/// (no locks) so it is unit-testable; the observer passes its cloned
/// `action_log` and `text_snapshot`.
pub fn build_failure_diagnostics(
    error_msg: &str,
    status: SubagentStatus,
    action_log: &[SubagentEvent],
    text_snapshot: Option<&str>,
    context_char_limit: usize,
) -> FailureDiagnostics {
    let signals = extract_failure_signals(error_msg, status, action_log);
    let mode = FailureMode::classify_with_signals(error_msg, &signals);
    let root_cause = mode.to_root_cause(signals.guardian_rejected_reason.as_deref());
    let failed_tool_sequence = build_failed_tool_sequence(action_log);
    let failed_round_context =
        build_failed_round_context(action_log, text_snapshot, context_char_limit);
    FailureDiagnostics {
        root_cause,
        failed_tool_sequence,
        failed_round_context,
        // No in-loop subagent retry today -> empty history. When a retry path
        // is added, pass captured RetrySignals here instead of `&[]`.
        retry_history: build_retry_history(&[]),
    }
}

/// Format a child-result batch in the canonical `<child-results>` contract
/// shared by the TUI continuation turn, the daemon synthesis continuation, and
/// the root finalize-join SynthesisPort.
pub fn format_child_result_batch(results: &[ChildResult]) -> String {
    let body = serde_json::to_string(results).unwrap_or_else(|error| {
        format!(
            r#"{{"error":"serialize_child_results","message":{}}}"#,
            serde_json::json!(error.to_string())
        )
    });
    format!("<child-results>\n{body}\n</child-results>")
}

/// Throttle window for live subagent text deltas: flush when either the
/// accumulated char count or the time since last flush crosses the
/// threshold. Keeps trace-hub broadcast frames small and bounded.
const DELTA_FLUSH_INTERVAL_MS: u64 = 250;
const DELTA_FLUSH_CHARS: usize = 200;

#[derive(Debug)]
struct DeltaThrottle {
    buffer: String,
    last_flush: std::time::Instant,
}

impl DeltaThrottle {
    fn new() -> Self {
        Self {
            buffer: String::new(),
            last_flush: std::time::Instant::now(),
        }
    }

    /// Accumulate a delta; returns the aggregated text when a threshold fires.
    fn push(&mut self, delta: &str) -> Option<String> {
        self.buffer.push_str(delta);
        let chars_full = self.buffer.chars().count() >= DELTA_FLUSH_CHARS;
        let elapsed =
            self.last_flush.elapsed() >= std::time::Duration::from_millis(DELTA_FLUSH_INTERVAL_MS);
        if chars_full || elapsed {
            self.take_buffer()
        } else {
            None
        }
    }

    /// Force-drain remaining buffered text (round boundary / terminal).
    fn flush(&mut self) -> Option<String> {
        self.take_buffer()
    }

    fn take_buffer(&mut self) -> Option<String> {
        self.last_flush = std::time::Instant::now();
        if self.buffer.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.buffer))
        }
    }
}

// ── Ports ───────────────────────────────────────────────────────────────────

struct NullEventSink {
    /// Live-delta forwarding target (`Some` only when subagent streaming is
    /// enabled). `None` = legacy non-streaming behavior: drop everything.
    observer: Option<Weak<dyn RoundObserver>>,
    throttle: Mutex<DeltaThrottle>,
    /// Separate throttle for reasoning deltas: reasoning and text buffers
    /// must never mix (design constraint 3).
    reasoning_throttle: Mutex<DeltaThrottle>,
}

impl NullEventSink {
    fn streaming(observer: Arc<dyn RoundObserver>) -> Self {
        Self {
            observer: Some(Arc::downgrade(&observer)),
            throttle: Mutex::new(DeltaThrottle::new()),
            reasoning_throttle: Mutex::new(DeltaThrottle::new()),
        }
    }

    /// Flush any pending buffered delta (round boundary / terminal).
    ///
    /// Reserved terminal hook: per the Task 4 round-boundary tradeoff, the
    /// sink holds no back-reference to the observer, so residual buffered text
    /// is drained by the next round's first delta or the terminal
    /// `text_snapshot`. Kept as the explicit flush point for a future
    /// terminal wiring without changing the whitelist semantics.
    #[allow(dead_code)]
    fn flush_pending(&self) {
        if let Some(text) = self
            .throttle
            .lock()
            .expect("lock poisoned: delta throttle")
            .flush()
        {
            self.forward(&text);
        }
    }

    fn forward(&self, text: &str) {
        if let Some(obs) = self.observer.as_ref().and_then(|w| w.upgrade()) {
            obs.on_text_delta(text);
        }
    }

    fn forward_reasoning(&self, text: &str) {
        if let Some(obs) = self.observer.as_ref().and_then(|w| w.upgrade()) {
            obs.on_reasoning_delta(text);
        }
    }

    fn forward_phase(&self, phase: &crate::progress::SubagentPhase) {
        if let Some(obs) = self.observer.as_ref().and_then(|w| w.upgrade()) {
            obs.on_phase(phase);
        }
    }
}

impl EventSink for NullEventSink {
    fn emit(&self, event: RuntimeEvent) {
        // Whitelist: content/reasoning deltas -> throttled live forwarding on
        // separate buffers; LLM phase transitions -> observer; stream errors
        // -> warn log. Everything else (StreamDone, UsageUpdate, ...) is
        // dropped: forwarding StreamDone would mis-trigger the host's TurnDone.
        match event {
            RuntimeEvent::StreamError(msg) => {
                tracing::warn!(error = %msg, "Subagent stream/runtime error");
            }
            RuntimeEvent::Connecting {
                attempt,
                max_retries,
            } => {
                self.forward_phase(&crate::progress::SubagentPhase::Connecting {
                    attempt,
                    max_retries,
                });
            }
            RuntimeEvent::ContentDelta(delta) => {
                self.forward_phase(&crate::progress::SubagentPhase::Streaming);
                if let Some(text) = self
                    .throttle
                    .lock()
                    .expect("lock poisoned: delta throttle")
                    .push(&delta)
                {
                    self.forward(&text);
                }
            }
            RuntimeEvent::ReasoningDelta(delta) => {
                self.forward_phase(&crate::progress::SubagentPhase::Streaming);
                if let Some(text) = self
                    .reasoning_throttle
                    .lock()
                    .expect("lock poisoned: reasoning throttle")
                    .push(&delta)
                {
                    self.forward_reasoning(&text);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
impl NullEventSink {
    /// Test-only: forward via a shared collector instead of an Arc observer.
    /// The sink holds only a `Weak`, so the shim's strong Arc is deliberately
    /// leaked here to keep it alive for the whole test (bounded, test-only).
    fn for_test(collector: Arc<Mutex<Vec<String>>>) -> Self {
        let observer: Arc<dyn RoundObserver> = Arc::new(TestObserver(collector));
        let sink = Self::streaming(Arc::clone(&observer));
        std::mem::forget(observer);
        sink
    }

    /// Test-only: same as `for_test` but collects text and reasoning deltas
    /// into two separate collectors (both leaked, same lifecycle contract).
    fn for_test_split(texts: Arc<Mutex<Vec<String>>>, reasonings: Arc<Mutex<Vec<String>>>) -> Self {
        let observer: Arc<dyn RoundObserver> = Arc::new(SplitTestObserver { texts, reasonings });
        let sink = Self::streaming(Arc::clone(&observer));
        std::mem::forget(observer);
        sink
    }
}

/// Pick the subagent [`StreamStyle`] from the `agent.subagent.streaming`
/// config at the [`run_subagent_loop_with_permissions`] assembly point.
///
/// `subagent()` itself keeps `prefer_non_stream = true` (historical
/// non-streaming constructor), so the flip happens here and only here:
/// `streaming_enabled = true` must take the stream branch
/// (`prefer_non_stream: false`) so live `ContentDelta` events flow through
/// the [`NullEventSink`] throttle to the observer; `false` keeps
/// whole-round non-stream requests and the sink drops everything.
fn assembly_stream_style(streaming_enabled: bool) -> StreamStyle {
    if streaming_enabled {
        // Streaming on: take the stream branch (live ContentDelta ->
        // NullEventSink throttle -> observer). `subagent()` itself keeps
        // prefer_non_stream=true for non-fallback callers, so flip here.
        StreamStyle {
            prefer_non_stream: false,
            ..StreamStyle::subagent()
        }
    } else {
        // Streaming off: whole-round requests, observer drops everything.
        StreamStyle {
            prefer_non_stream: true,
            ..StreamStyle::subagent()
        }
    }
}

/// Test-only RoundObserver shim capturing forwarded text deltas. Uses
/// `Arc<Mutex<_>>` (not the brief's `Rc<RefCell<_>>`) because
/// `Arc<dyn RoundObserver>` requires `Send + Sync` (the trait is
/// `Send + Sync`), which `Rc` does not satisfy. Whitelist assertions are
/// unchanged from the brief.
#[cfg(test)]
struct TestObserver(Arc<Mutex<Vec<String>>>);

#[cfg(test)]
impl RoundObserver for TestObserver {
    fn on_text_delta(&self, text: &str) {
        self.0
            .lock()
            .expect("lock poisoned: test delta collector")
            .push(text.to_string());
    }

    // Required trait methods are no-ops: this shim only observes text deltas
    // for the whitelist assertions.
    fn on_round_start(&self, _round: usize, _messages: &[ChatMessage]) {}
    fn on_tool_start(&self, _round: usize, _tool_name: &str, _messages: &[ChatMessage]) {}
    fn on_completed(&self, _round: usize, _messages: &[ChatMessage]) {}
    fn on_failed(&self, _round: usize, _error: &str, _messages: &[ChatMessage]) {}
}

/// Test-only RoundObserver shim collecting LLM phase transitions.
#[cfg(test)]
struct PhaseTestObserver(Arc<Mutex<Vec<crate::progress::SubagentPhase>>>);

#[cfg(test)]
impl RoundObserver for PhaseTestObserver {
    fn on_phase(&self, phase: &crate::progress::SubagentPhase) {
        self.0
            .lock()
            .expect("lock poisoned: phase collector")
            .push(phase.clone());
    }
    fn on_round_start(&self, _round: usize, _messages: &[ChatMessage]) {}
    fn on_tool_start(&self, _round: usize, _tool_name: &str, _messages: &[ChatMessage]) {}
    fn on_completed(&self, _round: usize, _messages: &[ChatMessage]) {}
    fn on_failed(&self, _round: usize, _error: &str, _messages: &[ChatMessage]) {}
}

/// Test-only RoundObserver shim collecting text and reasoning deltas into
/// separate collectors (asserts the two buffers never mix).
#[cfg(test)]
struct SplitTestObserver {
    texts: Arc<Mutex<Vec<String>>>,
    reasonings: Arc<Mutex<Vec<String>>>,
}

#[cfg(test)]
impl RoundObserver for SplitTestObserver {
    fn on_text_delta(&self, text: &str) {
        self.texts
            .lock()
            .expect("lock poisoned: split text collector")
            .push(text.to_string());
    }

    fn on_reasoning_delta(&self, text: &str) {
        self.reasonings
            .lock()
            .expect("lock poisoned: split reasoning collector")
            .push(text.to_string());
    }

    // Required trait methods are no-ops: this shim only observes deltas.
    fn on_round_start(&self, _round: usize, _messages: &[ChatMessage]) {}
    fn on_tool_start(&self, _round: usize, _tool_name: &str, _messages: &[ChatMessage]) {}
    fn on_completed(&self, _round: usize, _messages: &[ChatMessage]) {}
    fn on_failed(&self, _round: usize, _error: &str, _messages: &[ChatMessage]) {}
}

struct SubagentSynthesis {
    coordinator: Arc<AgentCoordinator>,
    context: AgentExecutionContext,
    synthesized: Mutex<HashSet<String>>,
    is_non_root: bool,
    /// Interception point 2: fallback configuration for model-unavailable
    /// runtime failures. `settings` selects the fallback model;
    /// `transcript_store` recovers the failed child's original `user_prompt`;
    /// `tool_registry` rebuilds the allowed tool set for the re-dispatch.
    settings: Arc<crate::config::Settings>,
    transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    tool_registry: Arc<ToolRegistry>,
    /// interception-2 跨厂商回归成功后，把更新后的路由信息写回原 child 的
    /// progress（由 task spawn 路径注入；delegate / 其他路径为 None）。
    progress_patcher: Option<crate::progress::ProgressPatcher>,
    /// Permission state inherited by a model-fallback re-dispatch. Keeping a
    /// snapshot avoids rebuilding a Normal/no-bridge child after the original
    /// subagent fails with `subagent_model_unavailable`.
    permission_seed: Option<SubagentPermissionSeed>,
}

#[async_trait]
impl SynthesisPort for SubagentSynthesis {
    async fn on_candidate_final(&self, _candidate: &str) -> Result<Option<String>, RuntimeError> {
        if !self.is_non_root {
            // Root (main agent) when this port is wired into the root loop: await
            // in-flight subagents and synthesize their results before finalizing.
            // Note: the TUI and headless root loops do NOT wire this port — the
            // daemon runs the turn, so the TUI uses RootSynthesisPort over the
            // `task-groups/await` endpoint instead (same finalize-join contract,
            // bounded wait + atomic claim). This in-process path serves nested
            // subagent loops whose parent is itself a subagent (ghost-fallback
            // guard below) and any future root runtime that owns its
            // coordinator directly.
            return self.synthesize_root_children().await;
        }

        let child_results = self
            .coordinator
            .collect_children_for_synthesis(&self.context)
            .await
            .map_err(|e: CoordinatorError| {
                RuntimeError::Stream(format!("subagent lifecycle coordination failed: {e}"))
            })?;

        // Interception point 2: runtime model-unavailable fallback. For each
        // failed child with `subagent_model_unavailable`, attempt to re-dispatch
        // with a configured fallback model. Replaces the ChildResult in-place on
        // success; leaves it untouched on failure (degrades to parent model).
        let child_results = self.apply_runtime_fallback(child_results).await;

        let fresh: Vec<ChildResult> = {
            let synthesized = self.synthesized.lock().expect("lock poisoned: synthesized");
            child_results
                .iter()
                .filter(|r| !synthesized.contains(r.child_id.as_str()))
                .cloned()
                .collect()
        };

        if !fresh.is_empty() {
            {
                let mut synthesized = self.synthesized.lock().expect("lock poisoned: synthesized");
                for r in &fresh {
                    synthesized.insert(r.child_id.as_str().to_string());
                }
            }
            return Ok(Some(format_child_result_batch(&fresh)));
        }

        self.coordinator
            .begin_finalizing(&self.context)
            .await
            .map_err(|e: CoordinatorError| {
                RuntimeError::Stream(format!("subagent lifecycle coordination failed: {e}"))
            })?;
        Ok(None)
    }
}

impl SubagentSynthesis {
    /// Root-specific synthesis: await all live direct children (so in-flight
    /// subagents complete before the main agent finalizes), claim the ready
    /// root-direct task group for this turn, and return any
    /// not-yet-synthesized results.
    ///
    /// Mirrors the non-root `collect_children_for_synthesis` flow but uses
    /// `claim_ready_root_group` instead of the owner-group transition path,
    /// because the persistent root has no terminal state to transition through.
    ///
    /// Blocking the main agent's final answer until spawned subagents finish
    /// is the desired behavior: the main agent delegated work and should
    /// incorporate it before delivering. Subagents carry their own timeouts,
    /// so this cannot hang indefinitely.
    async fn synthesize_root_children(&self) -> Result<Option<String>, RuntimeError> {
        // Guard: only a true root (parent_id=None AND depth==0) may claim the
        // root-direct task group. A ghost fallback context (parent_id=None but
        // depth>0) is NOT a real root -- claiming would return NotVisible and
        // silently abort the subagent. Short-circuit to Ok(None) instead so the
        // ghost leaf completes naturally without synthesis.
        //
        // This fixes the regression where ghost fallback subagents spawned by
        // `prepare_structural_fallback` (parent_id=None, depth=caller.depth>0)
        // entered this path because `is_non_root = parent_id.is_some()` was
        // false, but `is_root = parent_id.is_none() && depth==0` was also false.
        if self.context.parent_id.is_none() && self.context.depth > 0 {
            tracing::warn!(
                agent_id = %self.context.agent_id,
                depth = self.context.depth,
                "synthesize_root_children: ghost fallback context (parent_id=None, \
                 depth>0) is not a real root; skipping root synthesis to avoid \
                 NotVisible error"
            );
            return Ok(None);
        }

        // Join all live direct children. Awaits each child's terminal state
        // (natural completion, external `finish_child`, or subagent timeout).
        let joined = self
            .coordinator
            .join_children(&self.context, JoinPolicy::BestEffort)
            .await
            .map_err(|e: CoordinatorError| {
                RuntimeError::Stream(format!("root subagent join failed: {e}"))
            })?;

        // Claim the ready root-direct task group for the current generation.
        // The group's recorded results carry richer, subagent-provided
        // summaries than the terminal-derived join results, so prefer them
        // when a delivery is available; fall back to `joined` otherwise
        // (e.g. a child whose group was already claimed in a prior round, or
        // a record_result that has not landed yet despite the terminal).
        let generation = self
            .coordinator
            .current_generation(&self.context.session_id)
            .await;
        let delivery = self
            .coordinator
            .claim_ready_root_group(&self.context, generation)
            .await
            .map_err(|e: CoordinatorError| {
                RuntimeError::Stream(format!("root subagent claim failed: {e}"))
            })?;

        let results = match delivery {
            Some(d) if !d.results.is_empty() => d.results,
            _ => joined,
        };

        let fresh: Vec<ChildResult> = {
            let synthesized = self.synthesized.lock().expect("lock poisoned: synthesized");
            results
                .iter()
                .filter(|r| !synthesized.contains(r.child_id.as_str()))
                .cloned()
                .collect()
        };

        if !fresh.is_empty() {
            {
                let mut synthesized = self.synthesized.lock().expect("lock poisoned: synthesized");
                for r in &fresh {
                    synthesized.insert(r.child_id.as_str().to_string());
                }
            }
            return Ok(Some(format_child_result_batch(&fresh)));
        }

        Ok(None)
    }
}

impl SubagentSynthesis {
    /// Interception point 2: for each failed child whose `error_code` is
    /// `subagent_model_unavailable`, attempt to re-dispatch it with a fallback
    /// model. On success the `ChildResult` is replaced with a `Completed` result;
    /// on failure (no fallback model, no transcript prompt, fallback execution
    /// error, or single-shot already used) the original failed result is kept so
    /// the parent model decides. Root callers skip fallback (Comet isolation).
    async fn apply_runtime_fallback(&self, results: Vec<ChildResult>) -> Vec<ChildResult> {
        use crate::agent::fallback::{
            fallback_eligible_from_child_result, is_root_caller, FallbackKind,
        };

        if is_root_caller(&self.context) {
            return results;
        }

        let mut out = Vec::with_capacity(results.len());
        for r in results {
            let eligible = fallback_eligible_from_child_result(&r);
            if eligible != Some(FallbackKind::ModelUnavailable) {
                out.push(r);
                continue;
            }

            let child_id_str = r.child_id.as_str().to_string();
            if self.coordinator.fallback_already_used(&child_id_str).await {
                tracing::warn!(
                    fallback = "interception2",
                    child_id = %child_id_str,
                    "Fallback already used; skipping (single-shot)"
                );
                out.push(r);
                continue;
            }

            // Mark fallback used BEFORE the attempt (mirrors interception 1).
            // `on_candidate_final` runs every synthesis round, so marking only
            // on success would let a failed fallback re-attempt every round --
            // violating the single-shot, non-recursive constraint.
            self.coordinator.mark_fallback_used(&child_id_str).await;

            let attempt = match r.model_routing.as_ref() {
                Some(info) if info.cross_provider => self.attempt_return_to_session(&r).await,
                _ => self.attempt_model_fallback(&r).await,
            };
            match attempt {
                Ok(new_result) => out.push(new_result),
                Err(reason) => {
                    tracing::warn!(
                        fallback = "interception2",
                        child_id = %child_id_str,
                        reason = %reason,
                        "Model fallback failed; degrading to parent model"
                    );
                    out.push(r);
                }
            }
        }
        out
    }

    /// Re-dispatch a failed child with a fallback model. Returns a replacement
    /// `ChildResult` on success, or an error reason string on failure.
    async fn attempt_model_fallback(&self, failed: &ChildResult) -> Result<ChildResult, String> {
        // 1. Select fallback model (first entry != failed child's model).
        let failed_model = &self.settings.models.main.name;
        let fallback_model = self
            .settings
            .select_fallback_model(failed_model)
            .ok_or_else(|| "no fallback model configured".to_string())?;

        tracing::info!(
            fallback = "interception2",
            child_id = %failed.child_id.as_str(),
            failed_model = %failed_model,
            fallback_model = %fallback_model,
            "Re-dispatching child with fallback model"
        );

        let fallback_settings = Arc::new(self.settings.fallback_model_settings(fallback_model));
        self.redispatch_child(failed, fallback_settings, None, "model fallback")
            .await
    }

    async fn attempt_return_to_session(&self, failed: &ChildResult) -> Result<ChildResult, String> {
        let info = failed
            .model_routing
            .as_ref()
            .ok_or_else(|| "no routing info".to_string())?;
        let target = self
            .settings
            .models
            .session_model
            .clone()
            .unwrap_or_else(|| self.settings.models.main.clone());
        let target_provider = self
            .settings
            .models
            .session_provider()
            .unwrap_or("legacy")
            .to_string();
        tracing::info!(
            fallback = "interception2",
            kind = "cross_provider_return",
            child_id = %failed.child_id,
            failed_model = %info.model,
            return_model = %target.name,
            "Cross-provider child failed; re-dispatching on session model"
        );
        let mut settings = (*self.settings).clone();
        settings.models.main = target.clone();
        let updated = crate::progress::ModelRoutingInfo {
            provider: target_provider,
            model: target.name,
            tier: None,
            route_source: info.route_source,
            fallback_reason: Some(crate::progress::FallbackReason::CrossProviderReturn),
            cross_provider: false,
            score: info.score,
            returned_to_session: true,
        };
        let result = self
            .redispatch_child(
                failed,
                Arc::new(settings),
                Some(updated.clone()),
                "session return",
            )
            .await?;
        if let Some(patch) = &self.progress_patcher {
            patch(failed.child_id.as_str(), &updated);
        }
        Ok(result)
    }

    async fn redispatch_child(
        &self,
        failed: &ChildResult,
        redispatch_settings: Arc<crate::config::Settings>,
        routing: Option<crate::progress::ModelRoutingInfo>,
        description: &str,
    ) -> Result<ChildResult, String> {
        // 2. Recover the original prompt from the transcript store.
        let transcript_store = self
            .transcript_store
            .as_ref()
            .ok_or_else(|| "no transcript store available".to_string())?;
        let transcript = transcript_store
            .get_by_id(failed.child_id.as_str())
            .map_err(|e| format!("transcript read failed: {e}"))?
            .ok_or_else(|| "transcript not found for child".to_string())?;

        let user_prompt = transcript.user_prompt.clone();
        let system_prompt = transcript.system_prompt.clone().unwrap_or_default();

        // 3. Build the re-dispatch client from the selected target endpoint.
        let usage_ctx = crate::usage::UsageContext::main(self.context.session_id.as_str())
            .for_subagent(Some(failed.child_id.as_str()), Some("subagent"));
        let api_client = ApiClient::new((*redispatch_settings).clone())
            .with_usage_context(usage_ctx)
            .with_requester(
                Some(failed.child_id.as_str().to_string()),
                self.context.session_id.as_str().to_string(),
            );

        // 4. Allowed tools: leaf set only (no nested spawn from a ghost agent).
        let tool_registry = Arc::clone(&self.tool_registry);
        let allowed_tools: Vec<String> = tool_registry
            .list()
            .iter()
            .map(|t| t.name().to_string())
            .filter(|name| name != "task" && name != "delegate")
            .collect();

        // 5. Synthesize a leaf context. parent_id=None so SubagentSynthesis
        // skips collect_children_for_synthesis (ghost is not in scopes;
        // non-root would hit NotVisible via active_owner_status).
        let child_context = AgentExecutionContext {
            agent_id: AgentId::new(uuid::Uuid::new_v4().to_string()),
            parent_id: None,
            session_id: self.context.session_id.clone(),
            depth: self.context.depth,
            cancellation: self.context.cancellation.child_token(),
        };

        let timeout_secs = self.settings.agent.subagent.timeout_secs;
        // Restore the ORIGINAL session root for the fallback child, not the
        // daemon's global working dir: the Propose cache key is scoped to
        // (root_session_id, session_root), so drifting back to the global
        // root could reuse another project's approval (verify CRITICAL 2).
        let workdir: Option<std::path::PathBuf> = Some(match self.permission_seed.as_ref() {
            Some(seed) => {
                SubagentPermissionContext::seed_or_workdir(seed, &self.settings.storage.working_dir)
            }
            None => self.settings.storage.working_dir.clone(),
        });
        let permission = match self.permission_seed.clone() {
            Some(seed) => SubagentPermissionContext::headless_with_seed(
                SubagentPermissionContext::seed_or_workdir(
                    &seed,
                    &self.settings.storage.working_dir,
                ),
                child_context.agent_id.as_str(),
                seed,
            ),
            None => SubagentPermissionContext::headless(
                self.settings.storage.working_dir.clone(),
                child_context.agent_id.as_str(),
            ),
        };

        // 6. Re-dispatch with the fallback model.
        let started_at = chrono::Utc::now().timestamp_millis();
        let result = run_subagent_loop_with_permissions(
            &api_client,
            Arc::clone(&tool_registry),
            &child_context,
            Arc::clone(&self.coordinator),
            &system_prompt,
            &user_prompt,
            &allowed_tools,
            self.settings.subagent_effective_max_rounds(),
            timeout_secs,
            None,
            None,
            workdir.clone(),
            permission,
            redispatch_settings.clone(),
            self.transcript_store.clone(),
            None,            // interception-2 ghost has no root turn id
            None,            // ghost 有自己的 agent_id，不继承父 agent 的 background 结果归属
            routing.clone(), // model_routing
            None,            // progress_patcher
        )
        .await;

        // Best-effort transcript save for the model-fallback re-dispatch.
        if let Some(ref store) = self.transcript_store {
            let retention = if self.settings.storage.transcript.max_age_days > 0 {
                Some(self.settings.storage.transcript.max_age_days)
            } else {
                None
            };
            let description = format!("{description} for {}", child_context.agent_id.as_str());
            save_minimal_transcript(
                store,
                &new_transcript_id(),
                self.context.session_id.as_str(),
                &description,
                Some(system_prompt.clone()),
                user_prompt.clone(),
                started_at,
                self.settings.subagent_effective_max_rounds(),
                &result,
                self.settings.agent.subagent.trace.context_char_limit,
                retention,
                workdir.as_ref().map(|p| p.to_string_lossy().to_string()),
                // The re-dispatch is the same logical run: recover its trusted
                // node type from the failed child's persisted transcript.
                transcript.node_type.clone(),
            );
        }

        match result {
            Ok(summary) => {
                // The fallback reply is a final answer delivered to the parent
                // through `<child-results>`, so it must follow the same tiered
                // semantics as every other terminal summary.
                let description = format!("{description} for {}", child_context.agent_id.as_str());
                let mailbox =
                    crate::teams::subagent_mailbox::SubagentResultMailbox::default_location();
                let tiered = mailbox.tiered_summary(
                    "model_fallback",
                    &description,
                    child_context.session_id.as_str(),
                    &summary,
                );
                Ok(ChildResult {
                    child_id: failed.child_id.clone(),
                    status: ChildTerminalStatus::Completed,
                    summary: tiered,
                    error_code: None,
                    partial_result: None,
                    failure: None,
                    model_routing: routing,
                })
            }
            Err(e) => Err(format!("fallback execution failed: {}", e.full_message())),
        }
    }
}

struct SubagentObserver {
    on_progress: Option<ProgressCallback>,
    trace_id: u64,
    max_rounds: usize,
    start: Instant,
    started_at_ms: i64,
    token_budget_k: Option<u64>,
    context_char_limit: usize,
    action_log: Mutex<Vec<SubagentEvent>>,
    text_snapshot: Mutex<Option<String>>,
    current_params: Mutex<Option<String>>,
    cumulative_tokens: Mutex<usize>,
    /// Latest fine-grained LLM phase (connecting / streaming / thinking),
    /// surfaced in `SubagentProgress.llm_phase` so the TUI shows the same
    /// status the main agent's status bar does. `None` until the first
    /// phase signal arrives (non-streaming runs, or pre-round Pending).
    llm_phase: Mutex<Option<crate::progress::SubagentPhase>>,
    /// 本次派发的路由信息，每次构造 `SubagentProgress` 时透传。若为 `None`
    /// 且首次回调前 progress store 中已有 `Some`，则首次回调会把它覆盖成
    /// `None`——所以 task/pipeline 路径必须在 spawn 时传入 `Some`。
    model_routing: Option<crate::progress::ModelRoutingInfo>,
    /// Latest round number observed via `on_round_start` / `on_tool_start`.
    /// Used to populate `round` in terminal emits (timeout / runtime error)
    /// so `actual_rounds` is not always 0 in the persisted transcript.
    current_round: AtomicUsize,
    /// Full conversation history snapshot for UI rendering. Updated on every
    /// round/tool/completion callback; `on_text_delta` keeps the last value so
    /// live deltas never clobber the transcript with an empty list.
    messages: Mutex<Vec<ChatMessage>>,
    /// Shared with GuardingToolPort — drained into action_log on emit.
    permission_events: Arc<Mutex<Vec<(String, String)>>>,
    /// 本轮消费的用户消息 id（消费回执）。与 `MailboxInbox` 共享：drain 写
    /// （clear + push），`emit` 每帧只读 clone，整轮携带，绝不清空。
    /// std Mutex，锁内不 await。
    consumed_user_ids: Arc<Mutex<Vec<String>>>,
}

impl SubagentObserver {
    fn store_messages(&self, messages: &[ChatMessage]) {
        *self.messages.lock().expect("lock poisoned: messages") = messages.to_vec();
    }

    fn cached_messages(&self) -> Vec<ChatMessage> {
        self.messages
            .lock()
            .expect("lock poisoned: messages")
            .clone()
    }

    fn drain_permission_events_into_log(&self) {
        let pending = {
            let mut log = self
                .permission_events
                .lock()
                .expect("lock poisoned: permission_events");
            std::mem::take(&mut *log)
        };
        if pending.is_empty() {
            return;
        }
        let mut action_log = self.action_log.lock().expect("lock poisoned: action_log");
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        for (kind, detail) in pending {
            action_log.push(SubagentEvent {
                event_type: SubagentEventType::Permission { kind, detail },
                elapsed_ms,
            });
        }
    }

    fn emit(
        &self,
        status: SubagentStatus,
        round: Option<usize>,
        current_tool: Option<String>,
        error_msg: Option<String>,
        text_delta: Option<String>,
        reasoning_delta: Option<String>,
    ) {
        // Fold any permission lifecycle events into the action log first.
        self.drain_permission_events_into_log();

        let Some(ref cb) = self.on_progress else {
            return;
        };
        let elapsed = self.start.elapsed();
        let is_terminal = matches!(
            status,
            SubagentStatus::Completed | SubagentStatus::Failed | SubagentStatus::Cancelled
        );
        let snapshot = self
            .text_snapshot
            .lock()
            .expect("lock poisoned: text_snapshot")
            .clone();
        let metadata = if is_terminal || error_msg.is_some() {
            Some(SubagentMetadata {
                token_count: Some(
                    *self
                        .cumulative_tokens
                        .lock()
                        .expect("lock poisoned: cumulative_tokens"),
                ),
                error: error_msg.clone(),
                depends_on: vec![],
            })
        } else {
            None
        };
        let action_log_snapshot = self
            .action_log
            .lock()
            .expect("lock poisoned: action_log")
            .clone();
        let error_details = error_msg.as_ref().map(|msg| {
            let diag = build_failure_diagnostics(
                msg,
                status.clone(),
                &action_log_snapshot,
                snapshot.as_deref(),
                self.context_char_limit,
            );
            ErrorInfo {
                error_type: ErrorType::Unknown,
                message: msg.clone(),
                last_tool: current_tool.clone(),
                last_params: self
                    .current_params
                    .lock()
                    .expect("lock poisoned: current_params")
                    .clone(),
                round: round.unwrap_or(0) as u32,
                retryable: true,
                root_cause: diag.root_cause,
                failed_tool_sequence: diag.failed_tool_sequence,
                failed_round_context: diag.failed_round_context,
                retry_history: diag.retry_history,
            }
        });
        cb(SubagentProgress {
            node_id: self.trace_id.to_string(),
            parent_id: None,
            label: String::new(),
            status,
            round,
            max_rounds: Some(self.max_rounds),
            current_tool,
            current_params: self
                .current_params
                .lock()
                .expect("lock poisoned: current_params")
                .clone(),
            action_log: action_log_snapshot.clone(),
            // Always carry the snapshot (terminal included): the terminal
            // event doubles as the result delivery to progress consumers and
            // the trace bus. Non-terminal TraceEvents still omit it (mapped
            // to `result` only when terminal).
            text_snapshot: snapshot,
            started_at: self.started_at_ms,
            elapsed_ms: elapsed.as_millis() as u64,
            metadata,
            progress_delta: None,
            token_budget_k: self.token_budget_k,
            cumulative_tokens: *self
                .cumulative_tokens
                .lock()
                .expect("lock poisoned: cumulative_tokens") as u64,
            error_details,
            events: action_log_snapshot,
            messages: self.cached_messages(),
            consumed_message_ids: self
                .consumed_user_ids
                .lock()
                .expect("lock poisoned: consumed_user_ids")
                .clone(),
            text_delta,
            reasoning_delta,
            llm_phase: self
                .llm_phase
                .lock()
                .expect("lock poisoned: llm_phase")
                .clone(),
            model_routing: self.model_routing.clone(),
        });
    }
}

impl RoundObserver for SubagentObserver {
    fn on_round_start(&self, round: usize, messages: &[ChatMessage]) {
        self.current_round.store(round, Ordering::Relaxed);
        self.store_messages(messages);
        // A new round means the model is being asked again: reset the fine
        // phase to Thinking until the stream reports Connecting / deltas.
        // Non-streaming rounds never get those follow-up events, so Thinking
        // is also the correct resting state for them.
        *self.llm_phase.lock().expect("lock poisoned: llm_phase") =
            Some(crate::progress::SubagentPhase::Thinking);
        // Capture latest assistant text as snapshot when available.
        if let Some(last_asst) = messages.iter().rev().find(|m| m.role == "assistant") {
            if let Some(content) = last_asst.content.as_deref().map(str::trim) {
                if !content.is_empty() {
                    *self
                        .text_snapshot
                        .lock()
                        .expect("lock poisoned: text_snapshot") = Some(content.to_string());
                    self.action_log
                        .lock()
                        .expect("lock poisoned: action_log")
                        .push(SubagentEvent {
                            event_type: SubagentEventType::Thought {
                                text: content.to_string(),
                            },
                            elapsed_ms: self.start.elapsed().as_millis() as u64,
                        });
                }
            }
        }
        self.emit(SubagentStatus::Running, Some(round), None, None, None, None);
    }

    fn on_usage(&self, total_tokens: usize) {
        *self
            .cumulative_tokens
            .lock()
            .expect("lock poisoned: cumulative_tokens") += total_tokens;
    }

    fn on_tool_start(&self, round: usize, tool_name: &str, messages: &[ChatMessage]) {
        self.current_round.store(round, Ordering::Relaxed);
        self.store_messages(messages);
        // Best-effort params from last assistant tool_calls if present.
        let params = messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.tool_calls.as_ref())
            .and_then(|tcs| tcs.iter().find(|tc| tc.function.name == tool_name))
            .and_then(|tc| {
                serde_json::from_str::<serde_json::Value>(&tc.function.arguments)
                    .ok()
                    .map(|args| extract_params_summary(tool_name, &args))
            })
            .unwrap_or_default();
        *self
            .current_params
            .lock()
            .expect("lock poisoned: current_params") = Some(params.clone());
        self.action_log
            .lock()
            .expect("lock poisoned: action_log")
            .push(SubagentEvent {
                event_type: SubagentEventType::Action {
                    tool_name: tool_name.to_string(),
                    params_summary: params,
                },
                elapsed_ms: self.start.elapsed().as_millis() as u64,
            });
        self.emit(
            SubagentStatus::Running,
            Some(round),
            Some(tool_name.to_string()),
            None,
            None,
            None,
        );
    }

    fn on_completed(&self, round: usize, messages: &[ChatMessage]) {
        self.store_messages(messages);
        let summary = messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.content.clone())
            .unwrap_or_default();
        // Keep the terminal snapshot current: the final assistant message IS
        // the subagent's result. `emit` forwards it so REST views and the
        // trace bus (`TraceEvent::result`) carry the finished result.
        if !summary.is_empty() {
            *self
                .text_snapshot
                .lock()
                .expect("lock poisoned: text_snapshot") = Some(summary.clone());
        }
        self.action_log
            .lock()
            .expect("lock poisoned: action_log")
            .push(SubagentEvent {
                event_type: SubagentEventType::Completion {
                    status: "completed".to_string(),
                    summary: Some(summary),
                },
                elapsed_ms: self.start.elapsed().as_millis() as u64,
            });
        self.emit(
            SubagentStatus::Completed,
            Some(round),
            None,
            None,
            None,
            None,
        );
    }

    fn on_failed(&self, round: usize, error: &str, messages: &[ChatMessage]) {
        self.store_messages(messages);
        self.action_log
            .lock()
            .expect("lock poisoned: action_log")
            .push(SubagentEvent {
                event_type: SubagentEventType::Error {
                    message: error.to_string(),
                    error_type: ErrorType::Unknown,
                },
                elapsed_ms: self.start.elapsed().as_millis() as u64,
            });
        self.emit(
            SubagentStatus::Failed,
            Some(round),
            None,
            Some(error.to_string()),
            None,
            None,
        );
    }

    fn on_text_delta(&self, text: &str) {
        // Keep the cached full-history messages: a live delta must never
        // replace the transcript with an empty list.
        *self.llm_phase.lock().expect("lock poisoned: llm_phase") =
            Some(crate::progress::SubagentPhase::Streaming);
        self.emit(
            SubagentStatus::Running,
            Some(self.current_round.load(Ordering::Relaxed)),
            None,
            None,
            Some(text.to_string()),
            None,
        );
    }

    fn on_phase(&self, phase: &crate::progress::SubagentPhase) {
        *self.llm_phase.lock().expect("lock poisoned: llm_phase") = Some(phase.clone());
        // Re-emit a cheap progress update so the new phase reaches the trace
        // bus / TUI immediately instead of waiting for the next delta.
        self.emit(
            SubagentStatus::Running,
            Some(self.current_round.load(Ordering::Relaxed)),
            None,
            None,
            None,
            None,
        );
    }

    fn on_reasoning_delta(&self, text: &str) {
        // Same shape as on_text_delta, but the delta rides the separate
        // reasoning_delta field so frontends dispatch by event kind.
        *self.llm_phase.lock().expect("lock poisoned: llm_phase") =
            Some(crate::progress::SubagentPhase::Streaming);
        self.emit(
            SubagentStatus::Running,
            Some(self.current_round.load(Ordering::Relaxed)),
            None,
            None,
            None,
            Some(text.to_string()),
        );
    }
}

// ── Public entry point ──────────────────────────────────────────────────────

// ── Inbox (s09 mailbox drain) ────────────────────────────────────────────────

/// [`InboxPort`] backed by this subagent's JSONL mailbox.
///
/// Path: `.team/inbox/{agent_id}.jsonl` under the current working directory
/// (matches `TeamManager`'s project_root convention). Each round, pending
/// peer messages are drained and folded into a single `<team-inbox>` system
/// message. An empty inbox returns `None` (no history pollution).
///
/// s10 protocol handling:
/// - `ShutdownRequest` -> cancels the subagent's `CancellationToken` (cooperative
///   shutdown; the outer `run_subagent_loop` select observes it next).
/// - `ApprovalResponse` -> delivered to the matching pending `request_approval`
///   waiter via a oneshot, so the requesting tool unblocks.
struct MailboxInbox {
    mailbox: Mailbox,
    name: String,
    cancellation: tokio_util::sync::CancellationToken,
    /// request_id -> pending approval waiter. Shared so the `request_approval`
    /// tool can register a waiter and this drain can resolve it.
    pending_approvals: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,
    /// 本轮消费的用户消息 id。与 `SubagentObserver` 共享：drain 写（clear + push），
    /// observer 每帧只读 clone。std Mutex，锁内不 await。
    consumed_user_ids: Arc<Mutex<Vec<String>>>,
}

impl MailboxInbox {
    /// Open (or create) the inbox for `agent_id`. Best-effort: if the path
    /// cannot be resolved, returns None and the subagent runs without an inbox.
    fn for_agent(
        agent_id: &str,
        cancellation: tokio_util::sync::CancellationToken,
        pending_approvals: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,
        consumed_user_ids: Arc<Mutex<Vec<String>>>,
    ) -> Option<Self> {
        let path = crate::teams::mailbox::agent_inbox_path(agent_id)?;
        Some(Self {
            mailbox: Mailbox::new(path),
            name: agent_id.to_string(),
            cancellation,
            pending_approvals,
            consumed_user_ids,
        })
    }
}

#[cfg(test)]
impl MailboxInbox {
    /// 仅测试用：在显式路径上打开 mailbox，避免触碰进程 cwd 下的 `.team/inbox`。
    fn for_test(path: std::path::PathBuf) -> Self {
        Self {
            mailbox: Mailbox::new(path),
            name: "test".to_string(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
            consumed_user_ids: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl InboxPort for MailboxInbox {
    async fn drain(&self) -> Vec<crate::api::ChatMessage> {
        // 新一轮开始：上一轮的消费回执作废（整轮携带、下一轮覆盖）。
        // 先清再读：即便 receive_all 失败，也不会继续携带陈旧 id。
        self.consumed_user_ids
            .lock()
            .expect("lock poisoned: consumed_user_ids")
            .clear();
        let messages = match self.mailbox.receive_all().await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, agent = %self.name, "mailbox drain failed");
                return Vec::new();
            }
        };
        if messages.is_empty() {
            return Vec::new();
        }

        let mut body: Vec<String> = Vec::new();
        let mut user_messages: Vec<String> = Vec::new();
        let mut got_shutdown = false;
        for m in &messages {
            match m {
                TeamMessage::Message {
                    id, from, content, ..
                } => {
                    if from == "user" {
                        // A human message from the UI: deliver as a user-role
                        // turn so OpenAI-compatible providers reliably surface
                        // it mid-conversation (system notes can be ignored).
                        user_messages.push(content.clone());
                        if let Some(id) = id {
                            // 消费回执：只记录带 id 的用户消息（旧记录无回执）。
                            self.consumed_user_ids
                                .lock()
                                .expect("lock poisoned: consumed_user_ids")
                                .push(id.clone());
                        }
                    } else {
                        body.push(format!("[from {from}] {content}"));
                    }
                }
                TeamMessage::Broadcast { from, content, .. } => {
                    body.push(format!("[broadcast from {from}] {content}"));
                }
                TeamMessage::ShutdownRequest { from, request_id } => {
                    body.push(format!(
                        "[shutdown request from {from} id={request_id}] - shutting down"
                    ));
                    got_shutdown = true;
                }
                TeamMessage::ShutdownResponse {
                    from,
                    request_id,
                    approve,
                } => {
                    body.push(format!(
                        "[shutdown response from {from} id={request_id} approve={approve}]"
                    ));
                }
                TeamMessage::ApprovalRequest {
                    from,
                    request_id,
                    kind,
                    payload,
                    tool,
                    policy_reason,
                    session_rule,
                    ..
                } => {
                    let structured = match (
                        tool.as_deref(),
                        policy_reason.as_deref(),
                        session_rule.as_deref(),
                    ) {
                        (Some(t), Some(reason), Some(rule)) => {
                            format!(" tool={t} reason={reason} rule={rule}")
                        }
                        _ => String::new(),
                    };
                    body.push(format!(
                        "[approval request from {from} id={request_id} kind={kind}{structured}] {payload}"
                    ));
                }
                TeamMessage::ApprovalResponse {
                    from,
                    request_id,
                    approve,
                    ..
                } => {
                    // Deliver to the waiting request_approval tool, if any.
                    if let Some(tx) = self
                        .pending_approvals
                        .lock()
                        .expect("lock poisoned: pending_approvals")
                        .remove(request_id)
                    {
                        let _ = tx.send(*approve);
                    }
                    body.push(format!(
                        "[approval response from {from} id={request_id} approve={approve}]"
                    ));
                }
            }
        }

        // Cooperative shutdown: cancel the subagent. The outer select in
        // run_subagent_loop observes the cancellation and returns Cancelled.
        if got_shutdown {
            self.cancellation.cancel();
        }

        let mut out: Vec<crate::api::ChatMessage> = Vec::new();
        for content in user_messages {
            out.push(crate::api::ChatMessage::user(
                crate::agent::runtime::wrap_steered_user_message(&content),
            ));
        }
        if !body.is_empty() {
            let note = format!(
                "<team-inbox>
You received {} message(s) from teammates:
{}
</team-inbox>",
                body.len(),
                body.join(
                    "
"
                )
            );
            out.push(crate::api::ChatMessage::system(note));
        }
        out
    }
}

/// subagent loop 的组合 inbox：先 drain 同级 mailbox，再认领该 agent 自己的
/// background 结果（`BackgroundManager::format_notification` 格式化）。
///
/// 与 root 侧的 background continuation 注入同构（`user` 角色消息），但严格
/// 限定在 `(session_id, agent_id)` 分区内，兄弟 agent 与 root 都看不到。
struct SubagentInbox {
    mailbox: Option<MailboxInbox>,
    background: Option<Arc<dyn AgentBackgroundResults>>,
    session_id: String,
    agent_id: String,
}

#[async_trait]
impl InboxPort for SubagentInbox {
    async fn drain(&self) -> Vec<crate::api::ChatMessage> {
        let mut out = match &self.mailbox {
            Some(mailbox) => mailbox.drain().await,
            None => Vec::new(),
        };
        if let Some(source) = &self.background {
            let results = source.claim(&self.session_id, &self.agent_id).await;
            if let Some(note) = BackgroundManager::format_notification(&results) {
                out.push(crate::api::ChatMessage::user(note));
            }
        }
        out
    }
}

/// subagent 退出（正常结束 / 取消 / 超时 / 失败）时清理它的 background 足迹：
/// 终止仍在运行的后台任务，再丢弃未消费结果（先取消再丢弃，避免取消前
/// 落地的新结果被留下）。未注入来源时为空操作。
async fn cleanup_agent_background(
    source: Option<Arc<dyn AgentBackgroundResults>>,
    session_id: &str,
    agent_id: &str,
) {
    let Some(source) = source else {
        return;
    };
    source.cancel_tasks(agent_id).await;
    source.discard(session_id, agent_id).await;
}

/// Build a trace sink from settings, or `None` when trace streaming is off
/// (or daemon-only, which has no file sink in Task 3.2). The sink writes to
/// `<trace_dir>/<session_id>.jsonl`, aggregating all subagents in the session.
fn build_trace_sink(settings: &crate::config::Settings, session_id: &str) -> Option<TraceSink> {
    let trace = &settings.agent.subagent.trace;
    TraceSink::for_mode(trace.sink, trace.dir.as_deref(), session_id)
}

fn subagent_runtime_config(
    settings: &crate::config::Settings,
    max_rounds: usize,
    timeout_secs: u64,
    session_id: &str,
    turn_id: Option<String>,
) -> RuntimeConfig {
    RuntimeConfig {
        max_rounds,
        plan_mode: false,
        subagent_timeout_secs: timeout_secs,
        context_window: resolve_context_window(
            &settings.models.main,
            settings.models.context_window,
        ),
        max_tokens: settings.models.transport.max_tokens,
        session_id: session_id.to_string(),
        turn_id,
        agent_generation: 0,
        stream_max_retries: settings.agent.stream_max_retries,
        stream_idle_timeout_secs: settings.agent.effective_stream_idle_timeout_secs(),
        usage_recorder: None,
    }
}

fn subagent_compactor(llm: Arc<dyn LlmPort>) -> ApiCompactor {
    ApiCompactor::new(llm, None)
}

/// Run a subagent with an isolated agent loop via the shared runtime, with an
/// explicit permission context (shared session_rules / optional approval
/// bridge / guardian).
///
/// `origin_turn_id`, when set, folds subagent file edits into the parent
/// turn's checkpoint snapshot (no independent subagent checkpoint).
///
/// `SubagentError` (144 B: message + error_type + partial_result + progress
/// snapshot) is consumed by `task` / `rlm::pipeline` / `transcript` via field
/// access (`e.partial_result.as_ref()`, `e.progress.clone()`); boxing the two
/// optional payloads would ripple through those call sites for zero runtime
/// gain on the error path. Allow the lint at this single production boundary.
#[allow(clippy::too_many_arguments, clippy::result_large_err)]
pub async fn run_subagent_loop_with_permissions(
    api_client: &ApiClient,
    tool_registry: Arc<ToolRegistry>,
    context: &AgentExecutionContext,
    coordinator: Arc<AgentCoordinator>,
    system_prompt: &str,
    user_prompt: &str,
    allowed_tools: &[String],
    max_rounds: usize,
    timeout_secs: u64,
    on_progress: Option<ProgressCallback>,
    token_budget_k: Option<u64>,
    workdir: Option<std::path::PathBuf>,
    permission: SubagentPermissionContext,
    settings: Arc<crate::config::Settings>,
    transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    origin_turn_id: Option<String>,
    background_result_source: Option<Arc<dyn crate::teams::AgentBackgroundResults>>,
    model_routing: Option<crate::progress::ModelRoutingInfo>,
    progress_patcher: Option<crate::progress::ProgressPatcher>,
) -> Result<String, SubagentError> {
    let timeout_duration = Duration::from_secs(timeout_secs);
    static SUBAGENT_COUNTER: AtomicU64 = AtomicU64::new(0);
    let trace_id = SUBAGENT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let denial_log = Arc::clone(&permission.denial_log);
    let event_log = Arc::clone(&permission.event_log);
    let permission_seed = Some(permission.permission_seed());

    tracing::info!(
        prompt_len = user_prompt.len(),
        tool_count = allowed_tools.len(),
        max_rounds = max_rounds,
        timeout_secs = timeout_secs,
        trace_id = trace_id,
        "Subagent: starting agent loop (shared runtime, guarding tools)"
    );

    let start = Instant::now();
    let started_at_ms = chrono::Utc::now().timestamp_millis();

    let system_messages = vec![ChatMessage::system(system_prompt)];
    let seed = vec![ChatMessage::user(user_prompt)];
    let history = MutexHistoryStore::new(Arc::new(tokio::sync::Mutex::new(seed)));

    // Every LLM call made by this subagent (streaming or not) must carry the
    // parent session and subagent purpose. Caller contexts may already be a
    // subagent (task-spawned, with the concrete agent type) or a different
    // purpose such as `rlm`; normalise both.
    let base_usage_ctx = api_client
        .usage_context()
        .cloned()
        .unwrap_or_else(|| crate::usage::UsageContext::main(context.session_id.as_str()));
    let subagent_usage_ctx = base_usage_ctx.for_subagent(
        Some(context.agent_id.as_str()),
        base_usage_ctx.agent.as_deref().or(Some("subagent")),
    );
    let llm_client = api_client
        .clone()
        .with_usage_context(subagent_usage_ctx.clone())
        .with_requester(
            Some(context.agent_id.as_str().to_string()),
            context.session_id.as_str().to_string(),
        );
    let llm = ApiLlmPort::new(llm_client);
    let allowed: HashSet<String> = allowed_tools.iter().cloned().collect();
    // Prefer the explicit root turn id; fall back to a fresh id only so the
    // shared loop still stamps ToolRequest.turn_id. Capture itself keys off
    // GuardingToolPort.origin_turn_id (root), not the loop's own id.
    let loop_turn_id = origin_turn_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let tools = GuardingToolPort::new(&tool_registry, context, allowed, workdir, permission)
        .with_origin_turn_id(origin_turn_id);
    // Note: `events` is built AFTER the observer below (Task 4) — the sink
    // needs an `Arc` clone of the observer to hold as a `Weak` forward target.

    let is_non_root = context.parent_id.is_some();

    // s04/s09: optional trace sink (subagent.trace.sink). Built before
    // `settings` is moved into the synthesis port. The sink's callback is
    // composed with the caller's `on_progress` so trace emission is
    // transparent to the loop; file/dir permissions and redaction are handled
    // inside TraceSink, and the writer task never blocks the agent loop.
    let trace_sink = build_trace_sink(&settings, context.session_id.as_str());
    let on_progress = compose_progress_callback(on_progress, trace_sink.as_ref());
    let context_char_limit = settings.agent.subagent.trace.context_char_limit;

    let synthesis = SubagentSynthesis {
        coordinator,
        context: context.clone(),
        synthesized: Mutex::new(HashSet::new()),
        is_non_root,
        settings: Arc::clone(&settings),
        transcript_store,
        tool_registry: Arc::clone(&tool_registry),
        progress_patcher,
        permission_seed,
    };

    // 消费回执缓冲：MailboxInbox::drain 写、SubagentObserver::emit 读。
    let consumed_user_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let observer = SubagentObserver {
        on_progress: on_progress.clone(),
        trace_id,
        max_rounds,
        start,
        started_at_ms,
        token_budget_k,
        context_char_limit,
        action_log: Mutex::new(Vec::new()),
        text_snapshot: Mutex::new(None),
        current_params: Mutex::new(None),
        cumulative_tokens: Mutex::new(0),
        llm_phase: Mutex::new(None),
        model_routing,
        current_round: AtomicUsize::new(0),
        messages: Mutex::new(history.get().await),
        permission_events: event_log,
        consumed_user_ids: Arc::clone(&consumed_user_ids),
    };
    // Task 4: observer moves into an `Arc` so it can be shared by BOTH wiring
    // points: (a) `LoopHooks.observer` (plain `&dyn RoundObserver` deref of
    // the Arc, unchanged semantics) and (b) `NullEventSink::streaming`'s
    // `Weak<dyn RoundObserver>` live-delta forward target. The sink holds only
    // a Weak so the Arc stays caller-owned and no reference cycle can form
    // (sink → observer is one-directional; there is no events→observer
    // back-reference by design — residual buffer flushes at the next round's
    // first delta or the terminal snapshot).
    let observer = Arc::new(observer);
    let streaming_enabled = settings.agent.subagent.streaming;
    let events = if streaming_enabled {
        NullEventSink::streaming(Arc::clone(&observer) as Arc<dyn RoundObserver>)
    } else {
        // Streaming off = legacy behavior: drop every runtime event.
        NullEventSink {
            observer: None,
            throttle: Mutex::new(DeltaThrottle::new()),
            reasoning_throttle: Mutex::new(DeltaThrottle::new()),
        }
    };

    // Initial Running emit.
    observer.emit(SubagentStatus::Running, Some(0), None, None, None, None);

    let mut config = subagent_runtime_config(
        &settings,
        max_rounds,
        timeout_secs,
        context.session_id.as_str(),
        Some(loop_turn_id),
    );
    config.usage_recorder = Some(Arc::new(crate::usage::UsageRecorder::from_settings(
        api_client.settings(),
        subagent_usage_ctx.clone(),
    )));
    let compactor_context = subagent_usage_ctx
        .clone()
        .with_purpose(crate::usage::UsagePurpose::Compaction);
    let compactor_client = api_client
        .clone()
        .with_usage_context(compactor_context)
        .with_requester(
            Some(context.agent_id.as_str().to_string()),
            context.session_id.as_str().to_string(),
        );
    let compactor = subagent_compactor(Arc::new(ApiLlmPort::new(compactor_client)));

    // s09/s10: open this subagent's team mailbox (best-effort). The shared
    // pending-approvals map is also held by the `request_approval` tool so
    // ApprovalResponse messages drain-observed here resolve its waiter.
    let pending_approvals: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>> =
        approval_registry::register_agent(context.agent_id.as_str());
    let mailbox = MailboxInbox::for_agent(
        context.agent_id.as_str(),
        context.cancellation.clone(),
        pending_approvals.clone(),
        consumed_user_ids.clone(),
    );
    let inbox = SubagentInbox {
        mailbox,
        background: background_result_source.clone(),
        session_id: context.session_id.as_str().to_string(),
        agent_id: context.agent_id.as_str().to_string(),
    };
    let mut state = LoopTurnState::default();
    let mut stuck = StuckDetector::new();

    let loop_future = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &config,
        state: &mut state,
        // Task 4: `assembly_stream_style` picks the branch from the
        // `agent.subagent.streaming` config at this assembly point.
        stream_style: assembly_stream_style(streaming_enabled),
        hooks: LoopHooks {
            compactor: Some(&compactor),
            compaction_state: None,
            interaction: None,
            planner: None,
            stuck_detector: Some(&mut stuck),
            token_counter: None,
            synthesis: Some(&synthesis),
            observer: Some(observer.as_ref()),
            task_progress: None,
            inbox: Some(&inbox as &dyn InboxPort),
            session: None,
        },
        system_messages: &system_messages,
    });

    let timeout_future = tokio::time::timeout(timeout_duration, loop_future);
    tokio::pin!(timeout_future);
    let cancelled = context.cancellation.cancelled();
    tokio::pin!(cancelled);

    let result = tokio::select! {
        biased;
        _ = &mut cancelled => {
            observer.action_log.lock().expect("lock poisoned: action_log").push(SubagentEvent {
                event_type: SubagentEventType::Error {
                    message: "Subagent cancelled by parent scope".to_string(),
                    error_type: ErrorType::Cancelled,
                },
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
            let msgs = history.get().await;
            observer.store_messages(&msgs);
            observer.emit(
                SubagentStatus::Cancelled,
                None,
                None,
                Some("Subagent cancelled by parent scope".to_string()),
                None,
                None,
            );
            tracing::info!(
                trace_id = trace_id,
                elapsed_secs = start.elapsed().as_secs(),
                "Subagent: cancelled by parent scope"
            );
            Err(SubagentError {
                message: "Subagent cancelled by parent scope".to_string(),
                error_type: ErrorType::Cancelled,
                partial_result: observer.text_snapshot.lock().expect("lock poisoned: text_snapshot").clone(),
                progress: {
                    let log = observer.action_log.lock().expect("lock poisoned: action_log").clone();
                    Some(build_progress_snapshot(&log))
                },
            })
        }
        result = &mut timeout_future => match result {
            Ok(Ok(text)) => {
                tracing::info!(
                    trace_id = trace_id,
                    elapsed_secs = start.elapsed().as_secs(),
                    "Subagent: completed successfully"
                );
                let reasons = denial_log
                    .lock()
                    .expect("lock poisoned: denial_log")
                    .clone();
                let suffix = format_permission_summary(&reasons);
                if suffix.is_empty() {
                    Ok(text)
                } else if text.trim().is_empty() {
                    Ok(suffix)
                } else {
                    Ok(format!("{text}\n\n{suffix}"))
                }
            }
            Ok(Err(e)) => {
                let (error_type, message) = match &e {
                    RuntimeError::MaxRoundsExceeded { .. } => (
                        ErrorType::Stuck {
                            reason: "exceeded maximum rounds".to_string(),
                        },
                        e.to_string(),
                    ),
                    RuntimeError::StreamTimeout(_) => (ErrorType::Timeout, e.to_string()),
                    RuntimeError::Stream(msg) => (classify_stream_error(msg), msg.clone()),
                    other => (ErrorType::Unknown, other.to_string()),
                };
                // Emit terminal Failed so diagnostics (root_cause,
                // failed_tool_sequence, failed_round_context) are captured.
                // Without this, only the cleanup callback fires and clobbers
                // the progress store with Default diagnostics.
                observer
                    .action_log
                    .lock()
                    .expect("lock poisoned: action_log")
                    .push(SubagentEvent {
                        event_type: SubagentEventType::Error {
                            message: message.clone(),
                            error_type: error_type.clone(),
                        },
                        elapsed_ms: start.elapsed().as_millis() as u64,
                    });
                let round = observer.current_round.load(Ordering::Relaxed);
                let msgs = history.get().await;
                observer.store_messages(&msgs);
                observer.emit(
                    SubagentStatus::Failed,
                    Some(round),
                    None,
                    Some(message.clone()),
                    None,
                    None,
                );
                let snapshot = {
                    let log = observer
                        .action_log
                        .lock()
                        .expect("lock poisoned: action_log")
                        .clone();
                    build_progress_snapshot(&log)
                };
                Err(SubagentError {
                    message: message.clone(),
                    error_type,
                    partial_result: observer.text_snapshot.lock().expect("lock poisoned: text_snapshot").clone(),
                    progress: Some(snapshot),
                })
            }
            Err(_elapsed) => {
                observer.action_log.lock().expect("lock poisoned: action_log").push(SubagentEvent {
                    event_type: SubagentEventType::Error {
                        message: format!("Timed out after {} seconds", timeout_duration.as_secs()),
                        error_type: ErrorType::Timeout,
                    },
                    elapsed_ms: start.elapsed().as_millis() as u64,
                });
                let msgs = history.get().await;
                observer.store_messages(&msgs);
                let round = observer.current_round.load(Ordering::Relaxed);
                observer.emit(
                    SubagentStatus::Failed,
                    Some(round),
                    None,
                    Some(format!(
                        "Timed out after {} seconds",
                        timeout_duration.as_secs()
                    )),
                    None,
                    None,
                );
                tracing::error!(
                    trace_id = trace_id,
                    timeout_secs = timeout_duration.as_secs(),
                    elapsed_secs = start.elapsed().as_secs(),
                    "Subagent: timed out"
                );
                Err(SubagentError {
                    message: format!(
                        "Subagent timed out after {} seconds",
                        timeout_duration.as_secs()
                    ),
                    error_type: ErrorType::Timeout,
                    partial_result: observer.text_snapshot.lock().expect("lock poisoned: text_snapshot").clone(),
                    progress: {
                        let log = observer
                            .action_log
                            .lock()
                            .expect("lock poisoned: action_log")
                            .clone();
                        Some(build_progress_snapshot(&log))
                    },
                })
            }
        },
    };

    // subagent 终止（正常/取消/超时/失败）：清理它的 background 足迹，
    // 未消费结果一律丢弃，绝不泄漏到父 session 的后续 turn。
    cleanup_agent_background(
        background_result_source,
        context.session_id.as_str(),
        context.agent_id.as_str(),
    )
    .await;

    if let Some(sink) = trace_sink {
        if let Err(e) = sink.shutdown().await {
            tracing::warn!(target: "wgenty::trace_sink", error = %e, "trace sink shutdown failed");
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::runtime::{ChatCompletion, Compactor, LlmPort};
    use crate::agent::SessionId;
    use crate::api::ToolDefinition;
    use bytes::Bytes;
    use futures::stream::BoxStream;

    use crate::teams::failure_diagnostics::FailureRootCause;
    use crate::teams::failure_diagnostics::RetryOutcome;
    use crate::tools::execution::background::BackgroundResult;

    /// Test-scoped `WGENTY_HOME` override with panic-safe restoration. Keeps
    /// `Settings::load()` (reached via `configured_max_concurrent_llm_requests`)
    /// away from the developer's real `~/.wgenty-code/settings.json`: a live
    /// config still carrying legacy `models.profiles` gets migrated and
    /// rewritten on load, which would both mutate developer state and trip
    /// the hermetic-test-isolation guard in `config::Settings::save`.
    struct WgentyHomeGuard;
    impl WgentyHomeGuard {
        fn set(path: &std::path::Path) -> Self {
            std::env::set_var("WGENTY_HOME", path);
            Self
        }
    }
    impl Drop for WgentyHomeGuard {
        fn drop(&mut self) {
            std::env::remove_var("WGENTY_HOME");
        }
    }

    struct RedispatchFixture {
        synthesis: SubagentSynthesis,
        requests: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
        server: tokio::task::JoinHandle<()>,
        _temp: tempfile::TempDir,
    }

    async fn redispatch_fixture(
        session_model: Option<&str>,
        fallback_models: &[&str],
        unavailable_models: &[&str],
        propose_tool: Option<(&'static str, serde_json::Value)>,
    ) -> RedispatchFixture {
        let unavailable_models: Arc<HashSet<String>> = Arc::new(
            unavailable_models
                .iter()
                .map(|model| (*model).to_string())
                .collect(),
        );
        let (request_tx, requests) = tokio::sync::mpsc::unbounded_channel();
        async fn mock_chat(
            axum::extract::State((tx, unavailable)): axum::extract::State<(
                tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
                Arc<HashSet<String>>,
            )>,
            axum::Json(request): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            let model = request["model"].as_str().unwrap_or_default().to_string();
            let _ = tx.send(request);
            if unavailable.contains(&model) {
                return axum::response::Response::builder()
                    .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                    .body(axum::body::Body::from("model unavailable"))
                    .unwrap();
            }
            axum::response::Response::builder()
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(axum::body::Body::from(
                    "data: {\"id\":\"mock\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":null}]}\n\n\
                     data: {\"id\":\"mock\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                     data: [DONE]\n\n",
                ))
                .unwrap()
        }
        async fn propose_tool_chat(
            axum::extract::State((tx, tool_name, arguments, call)): axum::extract::State<(
                tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
                &'static str,
                serde_json::Value,
                Arc<std::sync::atomic::AtomicUsize>,
            )>,
            axum::Json(request): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            let _ = tx.send(request);
            let call = call.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let delta = if call == 0 {
                serde_json::json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0, "id": "fallback-permission-call", "type": "function",
                        "function": {"name": tool_name, "arguments": arguments.to_string()}
                    }]
                })
            } else {
                serde_json::json!({"role": "assistant", "content": "done"})
            };
            let finish = if call == 0 { "tool_calls" } else { "stop" };
            axum::response::Response::builder()
                .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
                .body(axum::body::Body::from(format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({
                        "id": "mock", "object": "chat.completion.chunk", "created": 0,
                        "model": "mock", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
                    }),
                    serde_json::json!({
                        "id": "mock", "object": "chat.completion.chunk", "created": 0,
                        "model": "mock", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]
                    })
                )))
                .unwrap()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_propose_tool = propose_tool.clone();
        let server = tokio::spawn(async move {
            let app = match server_propose_tool {
                Some((tool_name, arguments)) => axum::Router::new()
                    .route(
                        "/v1/chat/completions",
                        axum::routing::post(propose_tool_chat),
                    )
                    .with_state((
                        request_tx,
                        tool_name,
                        arguments,
                        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    )),
                None => axum::Router::new()
                    .route("/v1/chat/completions", axum::routing::post(mock_chat))
                    .with_state((request_tx, unavailable_models)),
            };
            axum::serve(listener, app).await.unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 2));
        if let Some(("memory_add", _)) = propose_tool {
            let memory = crate::context::MemoryManager::with_settings_and_global(
                &crate::config::Settings::default(),
                temp.path().to_path_buf(),
                temp.path().join("global-memory"),
            );
            registry.register(Box::new(crate::tools::meta::MemoryAddTool::new(Arc::new(
                memory,
            ))));
        }
        let transcript_store = Arc::new(
            crate::transcript::SubagentTranscriptStore::open(&temp.path().join("trace.db"))
                .unwrap(),
        );
        transcript_store
            .save(
                &crate::transcript::SubagentTranscript {
                    id: "failed-child".to_string(),
                    session_id: "redispatch-session".to_string(),
                    parent_id: None,
                    label: "failed child".to_string(),
                    status: crate::transcript::TranscriptStatus::Failed,
                    system_prompt: Some("system".to_string()),
                    user_prompt: "recover this prompt".to_string(),
                    started_at: 1,
                    finished_at: Some(2),
                    total_tokens: 0,
                    max_rounds: Some(1),
                    actual_rounds: 1,
                    token_budget_k: None,
                    error_message: Some("model unavailable".to_string()),
                    summary: None,
                    failure_diagnostics: None,
                    project_path: None,
                    node_type: None,
                    events: vec![],
                },
                None,
            )
            .unwrap();
        let mut settings = crate::config::Settings::default();
        let base_url = format!("http://{address}/v1");
        settings.models.main.name = "kimi-heavy".to_string();
        settings.models.main.base_url = Some(base_url.clone());
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.active_model = Some(crate::config::models::ActiveModelRef {
            provider: "zhipu".to_string(),
            model: "zhipu-main".to_string(),
        });
        settings.models.session_model = session_model.map(|model| {
            let mut endpoint = settings.models.main.clone();
            endpoint.name = model.to_string();
            endpoint
        });
        settings.agent.subagent.fallback_models = fallback_models
            .iter()
            .map(|model| (*model).to_string())
            .collect();
        settings.agent.subagent.timeout_secs = 5;
        settings.storage.working_dir = temp.path().to_path_buf();
        let root = AgentExecutionContext::root(SessionId::new("redispatch-session"));
        let context = root.child(AgentId::new("parent-child"));
        RedispatchFixture {
            synthesis: SubagentSynthesis {
                coordinator: Arc::new(AgentCoordinator::new(5, 2)),
                context: context.clone(),
                synthesized: Mutex::new(HashSet::new()),
                is_non_root: true,
                settings: Arc::new(settings),
                transcript_store: Some(transcript_store),
                tool_registry: registry,
                progress_patcher: None,
                permission_seed: None,
            },
            requests,
            server,
            _temp: temp,
        }
    }

    fn failed_cross_provider_child(cross_provider: bool) -> ChildResult {
        ChildResult {
            child_id: AgentId::new("failed-child"),
            status: ChildTerminalStatus::Failed,
            summary: "model unavailable".to_string(),
            error_code: Some("subagent_model_unavailable".to_string()),
            partial_result: None,
            failure: None,
            model_routing: Some(crate::progress::ModelRoutingInfo {
                provider: "kimi".to_string(),
                model: "kimi-heavy".to_string(),
                tier: Some(crate::config::models::ModelTier::Heavy),
                route_source: crate::progress::RouteSource::Explicit,
                fallback_reason: None,
                cross_provider,
                score: Some(0.9),
                returned_to_session: false,
            }),
        }
    }

    async fn assert_fallback_child_asks(tool_name: &'static str) {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("fallback-propose.txt");
        let arguments = if tool_name == "file_write" {
            serde_json::json!({"path": target.to_string_lossy(), "content": "no"})
        } else {
            serde_json::json!({"content": "no", "scope": "project"})
        };
        let mut fixture = redispatch_fixture(
            Some("session-model"),
            &[],
            &[],
            Some((tool_name, arguments)),
        )
        .await;
        let bridge = Arc::new(crate::teams::permission_bridge::PermissionBridge::new(
            Duration::from_secs(5),
        ));
        let cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        fixture.synthesis.permission_seed = Some(SubagentPermissionSeed {
            root_session_id: Some("session-model".into()),
            session_root: None,
            root_mode: crate::config::RootPermissionMode::Propose,
            effective_mode: crate::sandbox::EffectiveMode::Propose,
            bridge: Some(Arc::clone(&bridge)),
            session_rules: None,
            propose_cache: Some(Arc::clone(&cache)),
        });

        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_by_waiter = Arc::clone(&observed);
        let bridge_for_waiter = Arc::clone(&bridge);
        let waiter = tokio::spawn(async move {
            for _ in 0..400 {
                if let Some(ask) = bridge_for_waiter.pending().await.into_iter().find(|ask| {
                    ask.tool == tool_name
                        && ask
                            .session_rule
                            .starts_with(&format!("propose:{tool_name}:"))
                }) {
                    observed_by_waiter.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = bridge_for_waiter.resolve(&ask.request_id, false).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let result = fixture
            .synthesis
            .apply_runtime_fallback(vec![failed_cross_provider_child(true)])
            .await;
        waiter.await.expect("permission waiter");
        assert!(
            observed.load(std::sync::atomic::Ordering::SeqCst),
            "model-fallback child must inherit Propose: {result:?}"
        );
        assert!(!target.exists());
        fixture.server.abort();
    }

    #[tokio::test]
    async fn propose_model_fallback_file_write_publishes_bridge_pending() {
        assert_fallback_child_asks("file_write").await;
    }

    #[tokio::test]
    async fn propose_model_fallback_memory_add_publishes_bridge_pending() {
        assert_fallback_child_asks("memory_add").await;
    }

    #[tokio::test]
    async fn return_success_patches_original_child_progress() {
        let mut fixture = redispatch_fixture(Some("zhipu-m2"), &[], &[], None).await;
        let patched = Arc::new(Mutex::new(Vec::new()));
        let captured = patched.clone();
        fixture.synthesis.progress_patcher = Some(Arc::new(move |child_id, info| {
            captured
                .lock()
                .unwrap()
                .push((child_id.to_string(), info.clone()));
        }));
        let results = fixture
            .synthesis
            .apply_runtime_fallback(vec![failed_cross_provider_child(true)])
            .await;
        assert_eq!(results[0].status, ChildTerminalStatus::Completed);
        let patched = patched.lock().unwrap();
        assert_eq!(patched.len(), 1);
        assert_eq!(patched[0].0, "failed-child");
        assert!(patched[0].1.returned_to_session);
        assert!(!patched[0].1.cross_provider);
        fixture.server.abort();
    }

    #[tokio::test]
    async fn patcher_skips_missing_node() {
        let store = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let patcher = crate::tools::meta::task::TaskTool::make_progress_patcher(
            store.clone(),
            "missing-session".to_string(),
            "missing-node".to_string(),
        );
        patcher(
            "missing-node",
            &crate::progress::ModelRoutingInfo {
                provider: "zhipu".to_string(),
                model: "zhipu-m2".to_string(),
                tier: None,
                route_source: crate::progress::RouteSource::Explicit,
                fallback_reason: Some(crate::progress::FallbackReason::CrossProviderReturn),
                cross_provider: false,
                score: None,
                returned_to_session: true,
            },
        );
        tokio::task::yield_now().await;
        assert!(store.read().await.is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn task_patcher_updates_routing_without_reviving_terminal_status() {
        let home = tempfile::tempdir().expect("tempdir");
        let _wgenty_home = WgentyHomeGuard::set(home.path());
        let mut fixture = redispatch_fixture(Some("zhipu-m2"), &[], &[], None).await;
        let progress_store: Arc<
            tokio::sync::RwLock<HashMap<String, HashMap<String, SubagentProgress>>>,
        > = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        progress_store
            .write()
            .await
            .entry("redispatch-session".to_string())
            .or_default()
            .insert(
                "failed-child".to_string(),
                SubagentProgress {
                    consumed_message_ids: vec![],
                    node_id: "failed-child".to_string(),
                    parent_id: None,
                    label: "failed child".to_string(),
                    status: SubagentStatus::Failed,
                    round: None,
                    max_rounds: None,
                    current_tool: None,
                    current_params: None,
                    action_log: Vec::new(),
                    text_snapshot: None,
                    started_at: 1,
                    elapsed_ms: 1,
                    metadata: None,
                    progress_delta: None,
                    token_budget_k: None,
                    cumulative_tokens: 0,
                    error_details: None,
                    events: Vec::new(),
                    messages: Vec::new(),
                    text_delta: None,
                    reasoning_delta: None,
                    llm_phase: None,
                    model_routing: None,
                },
            );
        fixture.synthesis.progress_patcher =
            Some(crate::tools::meta::task::TaskTool::make_progress_patcher(
                progress_store.clone(),
                "redispatch-session".to_string(),
                "failed-child".to_string(),
            ));
        let results = fixture
            .synthesis
            .apply_runtime_fallback(vec![failed_cross_provider_child(true)])
            .await;
        assert_eq!(results[0].status, ChildTerminalStatus::Completed);
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let store = progress_store.read().await;
            let progress = &store["redispatch-session"]["failed-child"];
            if let Some(routing) = &progress.model_routing {
                assert!(routing.returned_to_session);
                assert_eq!(progress.status, SubagentStatus::Failed);
                break;
            }
            drop(store);
            assert!(Instant::now() < deadline);
            tokio::task::yield_now().await;
        }
        fixture.server.abort();
    }

    #[tokio::test]
    async fn cross_provider_failure_returns_to_session_model() {
        let mut fixture =
            redispatch_fixture(Some("zhipu-m2"), &["fallback-model"], &[], None).await;
        let results = fixture
            .synthesis
            .apply_runtime_fallback(vec![failed_cross_provider_child(true)])
            .await;
        let request = tokio::time::timeout(Duration::from_secs(5), fixture.requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request["model"], "zhipu-m2");
        let routing = results[0].model_routing.as_ref().unwrap();
        assert_eq!(results[0].status, ChildTerminalStatus::Completed);
        assert_eq!(routing.model, "zhipu-m2");
        assert_eq!(routing.provider, "zhipu");
        assert!(routing.returned_to_session);
        assert!(!routing.cross_provider);
        assert_eq!(routing.tier, None);
        assert_eq!(routing.route_source, crate::progress::RouteSource::Explicit);
        assert_eq!(routing.score, Some(0.9));
        assert_eq!(
            routing.fallback_reason,
            Some(crate::progress::FallbackReason::CrossProviderReturn)
        );
        assert!(fixture.requests.try_recv().is_err());
        fixture.server.abort();
    }

    #[tokio::test]
    async fn return_failure_keeps_original_failure() {
        let mut fixture =
            redispatch_fixture(Some("zhipu-m2"), &["fallback-model"], &["zhipu-m2"], None).await;
        let original = failed_cross_provider_child(true);
        let results = fixture
            .synthesis
            .apply_runtime_fallback(vec![original.clone()])
            .await;
        assert_eq!(results[0].child_id, original.child_id);
        assert_eq!(results[0].status, ChildTerminalStatus::Failed);
        assert_eq!(results[0].error_code, original.error_code);
        assert_eq!(results[0].model_routing, original.model_routing);
        let mut models = vec![fixture.requests.recv().await.unwrap()["model"]
            .as_str()
            .unwrap()
            .to_string()];
        while let Ok(request) = fixture.requests.try_recv() {
            models.push(request["model"].as_str().unwrap().to_string());
        }
        assert!(models.iter().all(|model| model == "zhipu-m2"));
        assert!(!models.iter().any(|model| model == "fallback-model"));
        let second = fixture
            .synthesis
            .apply_runtime_fallback(vec![original])
            .await;
        assert_eq!(second[0].status, ChildTerminalStatus::Failed);
        assert!(fixture.requests.try_recv().is_err());
        fixture.server.abort();
    }

    #[tokio::test]
    async fn same_provider_failure_uses_fallback_chain() {
        let mut fixture =
            redispatch_fixture(Some("zhipu-m2"), &["fallback-model"], &[], None).await;
        let results = fixture
            .synthesis
            .apply_runtime_fallback(vec![failed_cross_provider_child(false)])
            .await;
        assert_eq!(results[0].status, ChildTerminalStatus::Completed);
        assert_eq!(
            fixture.requests.recv().await.unwrap()["model"],
            "fallback-model"
        );
        assert!(results[0].model_routing.is_none());
        fixture.server.abort();
    }

    #[tokio::test]
    async fn no_routing_info_uses_fallback_chain() {
        let mut fixture =
            redispatch_fixture(Some("zhipu-m2"), &["fallback-model"], &[], None).await;
        let mut failed = failed_cross_provider_child(true);
        failed.model_routing = None;
        let results = fixture.synthesis.apply_runtime_fallback(vec![failed]).await;
        assert_eq!(results[0].status, ChildTerminalStatus::Completed);
        assert!(results[0].model_routing.is_none());
        assert_eq!(
            fixture.requests.recv().await.unwrap()["model"],
            "fallback-model"
        );
        fixture.server.abort();
    }

    #[tokio::test]
    async fn nested_return_targets_root_session_model() {
        let mut fixture = redispatch_fixture(Some("root-zhipu-model"), &[], &[], None).await;
        let nested_context = fixture
            .synthesis
            .context
            .child(AgentId::new("nested-parent"));
        let nested = SubagentSynthesis {
            coordinator: fixture.synthesis.coordinator.clone(),
            context: nested_context,
            synthesized: Mutex::new(HashSet::new()),
            is_non_root: true,
            settings: fixture.synthesis.settings.clone(),
            transcript_store: fixture.synthesis.transcript_store.clone(),
            tool_registry: fixture.synthesis.tool_registry.clone(),
            progress_patcher: None,
            permission_seed: fixture.synthesis.permission_seed.clone(),
        };
        let results = nested
            .apply_runtime_fallback(vec![failed_cross_provider_child(true)])
            .await;
        assert_eq!(results[0].status, ChildTerminalStatus::Completed);
        assert_eq!(
            fixture.requests.recv().await.unwrap()["model"],
            "root-zhipu-model"
        );
        fixture.server.abort();
    }

    #[tokio::test]
    async fn return_falls_back_to_main_when_session_model_none() {
        let mut fixture = redispatch_fixture(None, &["fallback-model"], &[], None).await;
        let results = fixture
            .synthesis
            .apply_runtime_fallback(vec![failed_cross_provider_child(true)])
            .await;
        assert_eq!(results[0].status, ChildTerminalStatus::Completed);
        assert_eq!(
            fixture.requests.recv().await.unwrap()["model"],
            "kimi-heavy"
        );
        assert!(
            results[0]
                .model_routing
                .as_ref()
                .unwrap()
                .returned_to_session
        );
        fixture.server.abort();
    }

    #[test]
    fn failed_child_results_carry_failure_diagnostic_in_batch() {
        let failed = ChildResult {
            child_id: crate::agent::AgentId::new("child-a"),
            status: ChildTerminalStatus::Failed,
            summary: "run failed".to_string(),
            error_code: Some("subagent_timeout".to_string()),
            partial_result: None,
            failure: Some(crate::teams::subagent_health::ChildFailureDiagnostic {
                category: "timeout".to_string(),
                reason: "Timeout: run exceeded the per-subagent timeout".to_string(),
                suggestion: "Increase agent.subagent.timeout_secs".to_string(),
                progress: None,
            }),
            model_routing: None,
        };
        let completed = crate::agent::coordinator::AgentCoordinator::sanitize_child_result(
            crate::agent::AgentId::new("child-b"),
            ChildTerminalStatus::Completed,
            "done",
            None,
            None,
        );
        let batch = format_child_result_batch(&[failed, completed]);
        assert!(batch.contains("<child-results>"));
        assert!(batch.contains("\"failure\""));
        assert!(batch.contains("\"category\":\"timeout\""));
        assert!(batch.contains("\"suggestion\""));
        // Completed results omit the failure field entirely.
        assert!(batch.contains("\"child-b\""));
    }

    #[test]
    fn progress_snapshot_lists_steps_and_artifacts_in_order() {
        let log = vec![
            event_action("file_read", "file_path=src/main.rs"),
            event_tool_result("file_read", true),
            event_action("file_write", "file_path=src/out.rs"),
            event_tool_result("file_write", true),
            event_action("grep", "pattern=foo"),
            event_tool_result("grep", true),
            event_action("file_edit", "file_path=src/out.rs"),
            // The failing call: no ToolResult yet, so it must not appear.
            event_action("apply_patch", "path=src/patch.rs"),
        ];
        let snapshot = build_progress_snapshot(&log);
        assert_eq!(snapshot.completed_steps.len(), 3);
        assert_eq!(
            snapshot.completed_steps[0],
            "file_read: file_path=src/main.rs"
        );
        assert!(snapshot
            .completed_steps
            .iter()
            .all(|s| !s.contains("apply_patch")));
        assert_eq!(snapshot.artifacts, vec!["src/out.rs".to_string()]);
    }

    #[test]
    fn progress_snapshot_is_bounded_and_deduplicated() {
        let mut log = Vec::new();
        for _i in 0..40 {
            log.push(event_action("file_write", "file_path=src/loop.rs"));
            log.push(event_tool_result("file_write", true));
        }
        let snapshot = build_progress_snapshot(&log);
        assert!(snapshot.completed_steps.len() <= MAX_SNAPSHOT_STEPS);
        assert!(snapshot.artifacts.len() <= MAX_SNAPSHOT_ARTIFACTS);
        assert_eq!(
            snapshot.artifacts.len(),
            1,
            "duplicate artifacts deduplicated"
        );
        assert!(snapshot
            .completed_steps
            .iter()
            .all(|s| s.chars().count() <= MAX_SNAPSHOT_ENTRY_LEN));
    }

    #[test]
    fn progress_snapshot_ignores_failed_tool_results_and_is_empty_without_tools() {
        let log = vec![
            event_action("file_write", "file_path=src/x.rs"),
            event_tool_result("file_write", false),
        ];
        assert!(build_progress_snapshot(&log).artifacts.is_empty());
        assert!(build_progress_snapshot(&[]).completed_steps.is_empty());
    }

    #[test]
    fn failure_category_from_code_maps_all_loop_codes() {
        assert_eq!(
            failure_category_from_code("subagent_timeout"),
            Some("timeout")
        );
        assert_eq!(
            failure_category_from_code("budget_exceeded"),
            Some("token_budget")
        );
        assert_eq!(failure_category_from_code("subagent_stuck"), Some("stuck"));
        assert_eq!(
            failure_category_from_code("subagent_error"),
            Some("unknown")
        );
        assert_eq!(failure_category_from_code("not_a_code"), None);
    }

    #[test]
    fn delta_throttle_flushes_on_char_threshold() {
        let mut t = DeltaThrottle::new();
        assert!(t.push(&"a".repeat(150)).is_none());
        let flushed = t.push(&"b".repeat(51));
        assert_eq!(flushed.map(|s| s.len()), Some(201));
        assert!(t.flush().is_none(), "buffer cleared after threshold flush");
    }

    #[test]
    fn delta_throttle_flushes_on_time_threshold() {
        let mut t = DeltaThrottle::new();
        t.last_flush -= std::time::Duration::from_millis(300);
        let flushed = t.push("hello");
        assert_eq!(flushed.as_deref(), Some("hello"));
    }

    #[test]
    fn delta_throttle_under_thresholds_buffers() {
        let mut t = DeltaThrottle::new();
        assert!(t.push("abc").is_none());
        assert!(t.flush().as_deref() == Some("abc"));
        assert!(t.flush().is_none());
    }

    #[test]
    fn delta_throttle_empty_flush_is_none() {
        let mut t = DeltaThrottle::new();
        assert!(t.flush().is_none());
    }

    #[test]
    fn null_event_sink_whitelist_content_delta_and_stream_error_only() {
        // StreamDone must NOT be forwarded (would mis-trigger TurnDone);
        // UsageUpdate must NOT be forwarded. ReasoningDelta is whitelisted
        // but routes to a separate buffer (covered by the split test below),
        // so the text collector stays empty here.
        let forwarded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = NullEventSink::for_test(forwarded.clone());
        sink.emit(RuntimeEvent::StreamDone {
            finish_reason: "stop".into(),
        });
        sink.emit(RuntimeEvent::ReasoningDelta("thinking".into()));
        sink.emit(RuntimeEvent::UsageUpdate {
            prompt_tokens: 1,
            cached_tokens: None,
            session_totals: None,
        });
        assert!(
            forwarded
                .lock()
                .expect("lock poisoned: test delta collector")
                .is_empty(),
            "non-whitelisted events must be dropped; ReasoningDelta must not mix into the text buffer"
        );
        // Force time threshold so the delta flushes.
        sink.emit(RuntimeEvent::ContentDelta("hello ".into()));
        std::thread::sleep(std::time::Duration::from_millis(260));
        sink.emit(RuntimeEvent::ContentDelta("world".into()));
        assert_eq!(
            forwarded
                .lock()
                .expect("lock poisoned: test delta collector")
                .join(""),
            "hello world"
        );
    }

    #[test]
    fn null_event_sink_forwards_reasoning_delta_on_separate_buffer() {
        // ReasoningDelta is now whitelisted (design decision 2): it must reach
        // on_reasoning_delta, NOT on_text_delta, and must not mix into the
        // text buffer.
        let texts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let reasonings = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = NullEventSink::for_test_split(texts.clone(), reasonings.clone());
        sink.emit(RuntimeEvent::ReasoningDelta("think-1 ".into()));
        std::thread::sleep(std::time::Duration::from_millis(260));
        sink.emit(RuntimeEvent::ReasoningDelta("think-2".into()));
        sink.emit(RuntimeEvent::ContentDelta("body".into()));
        std::thread::sleep(std::time::Duration::from_millis(260));
        sink.emit(RuntimeEvent::ContentDelta(" more".into()));
        assert_eq!(
            reasonings.lock().expect("poisoned").join(""),
            "think-1 think-2"
        );
        assert_eq!(texts.lock().expect("poisoned").join(""), "body more");
    }

    #[test]
    fn null_event_sink_forwards_connecting_and_streaming_phases() {
        use crate::progress::SubagentPhase;
        let phases = std::sync::Arc::new(std::sync::Mutex::new(Vec::<SubagentPhase>::new()));
        let observer: Arc<dyn RoundObserver> = Arc::new(PhaseTestObserver(phases.clone()));
        let sink = NullEventSink::streaming(Arc::clone(&observer));
        // Keep the observer alive for the whole test: the sink holds a Weak.
        std::mem::forget(observer);
        sink.emit(RuntimeEvent::Connecting {
            attempt: 1,
            max_retries: 3,
        });
        sink.emit(RuntimeEvent::ContentDelta("x".into()));
        sink.emit(RuntimeEvent::ReasoningDelta("y".into()));
        let got = phases.lock().expect("poisoned");
        assert_eq!(
            got.as_slice(),
            &[
                SubagentPhase::Connecting {
                    attempt: 1,
                    max_retries: 3
                },
                SubagentPhase::Streaming,
                SubagentPhase::Streaming,
            ],
            "Connecting and deltas must reach on_phase as Connecting/Streaming"
        );
    }

    #[test]
    fn subagent_runtime_inherits_stream_resilience_settings() {
        let mut settings = crate::config::Settings::default();
        settings.agent.stream_max_retries = 7;
        settings.agent.stream_idle_timeout_secs = 180;

        let config = subagent_runtime_config(&settings, 42, 10_800, "session", None);

        assert_eq!(config.max_rounds, 42);
        assert_eq!(config.stream_max_retries, 7);
        assert_eq!(config.stream_idle_timeout_secs, 180);
    }

    #[test]
    fn assembly_streaming_config_flips_prefer_non_stream() {
        // Non-tautological: the two configurations must produce opposite
        // `prefer_non_stream` values, and streaming=true must NOT inherit the
        // `subagent()` constructor's non-stream default — otherwise the
        // whole ContentDelta -> NullEventSink -> observer delta channel is
        // dead code.
        let on = assembly_stream_style(true);
        let off = assembly_stream_style(false);
        assert!(
            !on.prefer_non_stream,
            "streaming=true must take the stream branch (prefer_non_stream=false)"
        );
        assert!(
            off.prefer_non_stream,
            "streaming=false must keep whole-round non-stream requests"
        );
        // Everything else stays identical to the `subagent()` constructor
        // (tool defs in request, max tokens passed, sequential tools).
        assert_eq!(
            on.use_tool_definitions,
            StreamStyle::subagent().use_tool_definitions
        );
        assert_eq!(
            on.allow_parallel_tasks,
            StreamStyle::subagent().allow_parallel_tasks
        );
        assert_eq!(on.pass_max_tokens, StreamStyle::subagent().pass_max_tokens);
        assert_eq!(on.pass_plan_mode, StreamStyle::subagent().pass_plan_mode);
        assert_eq!(
            off.use_tool_definitions,
            StreamStyle::subagent().use_tool_definitions
        );
        assert_eq!(
            off.allow_parallel_tasks,
            StreamStyle::subagent().allow_parallel_tasks
        );
    }

    struct SummaryLlm;

    #[async_trait]
    impl LlmPort for SummaryLlm {
        async fn open_chat_stream(
            &self,
            _messages: Vec<ChatMessage>,
            _tools: Option<Vec<ToolDefinition>>,
            _max_tokens: Option<usize>,
            _plan_mode: Option<bool>,
        ) -> Result<BoxStream<'static, Result<Bytes, RuntimeError>>, RuntimeError> {
            unreachable!("compaction uses a non-streaming completion")
        }

        async fn chat_completion(
            &self,
            _messages: Vec<ChatMessage>,
            _tools: Option<Vec<ToolDefinition>>,
        ) -> Result<ChatCompletion, RuntimeError> {
            Ok(ChatCompletion {
                message: ChatMessage::assistant(
                    r#"{"summary":"Preserved planning context","memories":[]}"#,
                ),
                finish_reason: "stop".into(),
                usage: None,
                usage_recorded: false,
            })
        }
    }

    #[tokio::test]
    async fn subagent_compactor_summarizes_without_rewriting_history() {
        let compactor = subagent_compactor(Arc::new(SummaryLlm));
        let history = MutexHistoryStore::new(Arc::new(tokio::sync::Mutex::new(vec![
            ChatMessage::user("Write the implementation plan"),
            ChatMessage::assistant("I found the affected modules"),
        ])));

        let summary = compactor.compact(&history).await;

        assert_eq!(summary.as_deref(), Some("Preserved planning context"));
        assert_eq!(history.get().await.len(), 2);
    }

    fn ev(event_type: SubagentEventType, elapsed_ms: u64) -> SubagentEvent {
        SubagentEvent {
            event_type,
            elapsed_ms,
        }
    }

    fn event_action(tool: &str, params: &str) -> SubagentEvent {
        ev(
            SubagentEventType::Action {
                tool_name: tool.to_string(),
                params_summary: params.to_string(),
            },
            0,
        )
    }

    fn event_tool_result(tool: &str, success: bool) -> SubagentEvent {
        ev(
            SubagentEventType::ToolResult {
                tool_name: tool.to_string(),
                success,
                summary: String::new(),
            },
            0,
        )
    }

    #[test]
    fn extract_signals_user_cancelled_from_status() {
        assert!(extract_failure_signals("err", SubagentStatus::Cancelled, &[]).user_cancelled);
        assert!(extract_failure_signals("err", SubagentStatus::Cancelling, &[]).user_cancelled);
        assert!(!extract_failure_signals("err", SubagentStatus::Failed, &[]).user_cancelled);
    }

    #[test]
    fn extract_signals_guardian_rejected_from_permission_event() {
        let log = vec![ev(
            SubagentEventType::Permission {
                kind: "permission_denied".into(),
                detail: "rm -rf blocked".into(),
            },
            100,
        )];
        let signals = extract_failure_signals("tool failed", SubagentStatus::Failed, &log);
        assert_eq!(
            signals.guardian_rejected_reason.as_deref(),
            Some("rm -rf blocked")
        );
    }

    #[test]
    fn extract_signals_guardian_rejected_picks_most_recent() {
        let log = vec![
            ev(
                SubagentEventType::Permission {
                    kind: "permission_denied".into(),
                    detail: "first".into(),
                },
                10,
            ),
            ev(
                SubagentEventType::Permission {
                    kind: "permission_denied".into(),
                    detail: "second".into(),
                },
                20,
            ),
        ];
        let signals = extract_failure_signals("err", SubagentStatus::Failed, &log);
        assert_eq!(signals.guardian_rejected_reason.as_deref(), Some("second"));
    }

    #[test]
    fn extract_signals_sandbox_and_panic_from_msg() {
        assert!(
            extract_failure_signals("sandbox execution denied", SubagentStatus::Failed, &[])
                .sandbox_failed
        );
        assert!(
            extract_failure_signals("tool panicked: unwind", SubagentStatus::Failed, &[])
                .tool_panic
        );
        let neutral = extract_failure_signals("plain error", SubagentStatus::Failed, &[]);
        assert!(!neutral.sandbox_failed && !neutral.tool_panic);
    }

    #[test]
    fn failed_tool_sequence_takes_last_round_actions() {
        let log = vec![
            ev(
                SubagentEventType::Thought {
                    text: "round1".into(),
                },
                0,
            ),
            ev(
                SubagentEventType::Action {
                    tool_name: "grep".into(),
                    params_summary: "pattern=foo".into(),
                },
                10,
            ),
            ev(
                SubagentEventType::ToolResult {
                    tool_name: "grep".into(),
                    success: true,
                    summary: "3 matches".into(),
                },
                20,
            ),
            ev(
                SubagentEventType::Thought {
                    text: "round2".into(),
                },
                30,
            ),
            ev(
                SubagentEventType::Action {
                    tool_name: "file_write".into(),
                    params_summary: "path=/x".into(),
                },
                40,
            ),
            ev(
                SubagentEventType::ToolResult {
                    tool_name: "file_write".into(),
                    success: false,
                    summary: "EACCES".into(),
                },
                50,
            ),
        ];
        let seq = build_failed_tool_sequence(&log);
        assert_eq!(seq.len(), 1, "only the last round's action: {seq:?}");
        assert_eq!(seq[0].tool_name, "file_write");
        assert_eq!(seq[0].elapsed_ms, 10, "delta to ToolResult (50-40)");
        assert_eq!(
            seq[0].params_summary,
            serde_json::Value::String("path=/x".into())
        );
    }

    #[test]
    fn failed_tool_sequence_action_without_result_emits_zero_elapsed() {
        let log = vec![
            ev(SubagentEventType::Thought { text: "r".into() }, 0),
            ev(
                SubagentEventType::Action {
                    tool_name: "grep".into(),
                    params_summary: "p".into(),
                },
                10,
            ),
        ];
        let seq = build_failed_tool_sequence(&log);
        assert_eq!(seq.len(), 1);
        assert_eq!(seq[0].elapsed_ms, 0);
    }

    #[test]
    fn failed_tool_sequence_no_thought_takes_all_actions() {
        let log = vec![
            ev(
                SubagentEventType::Action {
                    tool_name: "grep".into(),
                    params_summary: "p".into(),
                },
                5,
            ),
            ev(
                SubagentEventType::ToolResult {
                    tool_name: "grep".into(),
                    success: true,
                    summary: "ok".into(),
                },
                15,
            ),
        ];
        let seq = build_failed_tool_sequence(&log);
        assert_eq!(seq.len(), 1);
        assert_eq!(seq[0].elapsed_ms, 10);
    }

    #[test]
    fn failed_tool_sequence_wraps_params_as_json_string() {
        let log = vec![
            ev(
                SubagentEventType::Action {
                    tool_name: "x".into(),
                    params_summary: "token=secret".into(),
                },
                0,
            ),
            ev(
                SubagentEventType::ToolResult {
                    tool_name: "x".into(),
                    success: true,
                    summary: "ok".into(),
                },
                1,
            ),
        ];
        let seq = build_failed_tool_sequence(&log);
        assert_eq!(
            seq[0].params_summary,
            serde_json::Value::String("token=secret".into())
        );
    }

    #[test]
    fn failed_round_context_uses_last_thought_and_tool_output() {
        let log = vec![
            ev(
                SubagentEventType::Thought {
                    text: "analyzing".into(),
                },
                0,
            ),
            ev(
                SubagentEventType::Action {
                    tool_name: "grep".into(),
                    params_summary: "p".into(),
                },
                10,
            ),
            ev(
                SubagentEventType::ToolResult {
                    tool_name: "grep".into(),
                    success: false,
                    summary: "error output".into(),
                },
                20,
            ),
        ];
        let ctx = build_failed_round_context(&log, None, 2000).expect("context present");
        assert_eq!(ctx.assistant_text, "analyzing");
        assert_eq!(ctx.final_tool_output, "error output");
    }

    #[test]
    fn failed_round_context_truncates_to_char_limit() {
        let long = "a".repeat(500);
        let log = vec![ev(SubagentEventType::Thought { text: long }, 0)];
        let ctx = build_failed_round_context(&log, None, 100).expect("context present");
        assert!(ctx.assistant_text.chars().count() <= 100);
        assert!(ctx.final_tool_output.is_empty());
    }

    #[test]
    fn failed_round_context_none_when_no_data() {
        assert!(build_failed_round_context(&[], None, 2000).is_none());
    }

    #[test]
    fn failed_round_context_falls_back_to_snapshot() {
        let log = vec![ev(
            SubagentEventType::Action {
                tool_name: "x".into(),
                params_summary: "p".into(),
            },
            0,
        )];
        let ctx =
            build_failed_round_context(&log, Some("snapshot text"), 2000).expect("context present");
        assert_eq!(ctx.assistant_text, "snapshot text");
    }

    #[test]
    fn build_diagnostics_cancelled_yields_user_cancelled_root_cause() {
        let diag = build_failure_diagnostics(
            "cancelled by user",
            SubagentStatus::Cancelled,
            &[],
            None,
            2000,
        );
        assert_eq!(diag.root_cause, FailureRootCause::UserCancelled);
    }

    #[test]
    fn build_diagnostics_guardian_rejection() {
        let log = vec![ev(
            SubagentEventType::Permission {
                kind: "permission_denied".into(),
                detail: "dangerous cmd".into(),
            },
            0,
        )];
        let diag =
            build_failure_diagnostics("tool failed", SubagentStatus::Failed, &log, None, 2000);
        assert_eq!(
            diag.root_cause,
            FailureRootCause::GuardianRejected {
                reason: "dangerous cmd".into()
            }
        );
    }

    #[test]
    fn build_diagnostics_sandbox_failure() {
        let diag = build_failure_diagnostics(
            "sandbox execution failed",
            SubagentStatus::Failed,
            &[],
            None,
            2000,
        );
        assert_eq!(diag.root_cause, FailureRootCause::SandboxFailed);
    }

    #[test]
    fn build_diagnostics_tool_panic() {
        let diag =
            build_failure_diagnostics("tool panicked", SubagentStatus::Failed, &[], None, 2000);
        assert_eq!(diag.root_cause, FailureRootCause::ToolPanic);
    }

    #[test]
    fn build_diagnostics_timeout_via_string_fallback() {
        let diag = build_failure_diagnostics(
            "subagent timed out after 600s",
            SubagentStatus::Failed,
            &[],
            None,
            2000,
        );
        assert_eq!(diag.root_cause, FailureRootCause::Timeout);
    }

    #[test]
    fn build_retry_history_empty_when_no_signals() {
        assert!(build_retry_history(&[]).is_empty());
    }

    #[test]
    fn build_retry_history_records_each_attempt() {
        let signals = vec![
            RetrySignal {
                error: "e1".into(),
                root_cause: FailureRootCause::ApiError,
                strategy: "model_fallback".into(),
                outcome: RetryOutcome::Failed,
            },
            RetrySignal {
                error: "e2".into(),
                root_cause: FailureRootCause::ApiError,
                strategy: "model_fallback".into(),
                outcome: RetryOutcome::Failed,
            },
            RetrySignal {
                error: String::new(),
                root_cause: FailureRootCause::Unknown,
                strategy: "model_fallback".into(),
                outcome: RetryOutcome::Succeeded,
            },
        ];
        let history = build_retry_history(&signals);
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].error, "e1");
        assert_eq!(history[0].outcome, RetryOutcome::Failed);
        assert_eq!(history[2].outcome, RetryOutcome::Succeeded);
        assert_eq!(history[2].root_cause, FailureRootCause::Unknown);
    }

    #[test]
    fn build_diagnostics_single_attempt_has_empty_retry_history() {
        // The subagent loop has no in-loop subagent-level retry today (the only
        // re-attempt is the parent-level `attempt_model_fallback` model
        // re-dispatch, which spawns a separate child run). A single-attempt
        // failure therefore yields an empty retry_history.
        let diag = build_failure_diagnostics("err", SubagentStatus::Failed, &[], None, 2000);
        assert!(
            diag.retry_history.is_empty(),
            "no in-loop retry -> empty retry_history"
        );
    }

    #[test]
    fn extract_params_summary_truncates_multibyte_at_char_boundary() {
        let description = format!("{}构suffix", "a".repeat(79));
        let args = serde_json::json!({ "description": description });
        let summary = extract_params_summary("task", &args);

        assert!(
            summary.ends_with('…'),
            "truncated summary should end with ellipsis, got: {summary:?}"
        );
        assert!(!summary.contains('构'));
        assert!(
            !summary.contains('\u{FFFD}'),
            "no replacement char from a split codepoint"
        );
    }

    #[test]
    fn extract_params_summary_preserves_short_multibyte_value() {
        let args = serde_json::json!({ "description": "短任务" });
        let summary = extract_params_summary("task", &args);
        assert_eq!(summary, "短任务");
    }

    #[test]
    fn model_unavailable_maps_to_subagent_model_unavailable_code() {
        let err = SubagentError {
            message: "API error (503): service unavailable".to_string(),
            error_type: ErrorType::ModelUnavailable,
            partial_result: None,
            progress: None,
        };
        assert_eq!(err.code(), "subagent_model_unavailable");
    }

    #[test]
    fn classify_stream_error_api_error_is_model_unavailable() {
        assert_eq!(
            classify_stream_error("API error (503): service unavailable"),
            ErrorType::ModelUnavailable
        );
    }

    #[test]
    fn classify_stream_error_connection_is_model_unavailable() {
        assert_eq!(
            classify_stream_error("connection refused by host"),
            ErrorType::ModelUnavailable
        );
    }

    #[test]
    fn classify_stream_error_http_status_is_model_unavailable() {
        assert_eq!(
            classify_stream_error("request failed: HTTP 500 internal server error"),
            ErrorType::ModelUnavailable
        );
    }

    #[test]
    fn classify_stream_error_stuck_remains_stuck() {
        assert_eq!(
            classify_stream_error("subagent stuck in loop"),
            ErrorType::Stuck {
                reason: "subagent stuck in loop".to_string(),
            }
        );
    }

    #[test]
    fn classify_stream_error_other_remains_unknown() {
        assert_eq!(
            classify_stream_error("some unexpected stream error"),
            ErrorType::Unknown
        );
    }

    // ── Ghost guard tests for synthesize_root_children ──────────────────────
    //
    // Regression tests for P0#3: a ghost fallback context (parent_id=None but
    // depth>0) must NOT trigger NotVisible in synthesize_root_children. It
    // should short-circuit to Ok(None). A real root (parent_id=None, depth==0)
    // must still proceed through the normal join/claim path.

    fn make_synthesis(context: AgentExecutionContext) -> SubagentSynthesis {
        let coordinator = Arc::new(AgentCoordinator::new(5, 1));
        let is_non_root = context.parent_id.is_some();
        SubagentSynthesis {
            coordinator,
            context,
            synthesized: Mutex::new(HashSet::new()),
            is_non_root,
            settings: Arc::new(crate::config::Settings::default()),
            transcript_store: None,
            tool_registry: Arc::new(ToolRegistry::new()),
            progress_patcher: None,
            permission_seed: None,
        }
    }

    fn make_ghost_context(depth: usize) -> AgentExecutionContext {
        // Mirrors prepare_structural_fallback (fallback.rs:112-118):
        // parent_id=None, depth=caller.depth (>0 for a non-root caller).
        AgentExecutionContext {
            agent_id: AgentId::new(uuid::Uuid::new_v4().to_string()),
            parent_id: None,
            session_id: SessionId::new("test-ghost-session"),
            depth,
            cancellation: tokio_util::sync::CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn ghost_context_synthesize_returns_ok_none_not_not_visible() {
        // A ghost fallback context (parent_id=None, depth>0) must short-circuit
        // to Ok(None) instead of triggering NotVisible in claim_ready_root_group.
        let ghost = make_ghost_context(1);
        let synthesis = make_synthesis(ghost);

        let result = synthesis.on_candidate_final("test").await;

        assert!(
            result.is_ok(),
            "ghost context must not error (NotVisible regression); got: {:?}",
            result.err()
        );
        assert_eq!(
            result.unwrap(),
            None,
            "ghost context with no children should return Ok(None)"
        );
    }

    #[tokio::test]
    async fn real_root_synthesize_does_not_short_circuit() {
        // A real root (parent_id=None, depth==0) must NOT short-circuit. With no
        // live children, join_children returns empty and claim returns None,
        // yielding Ok(None) -- but via the normal path, not the ghost guard.
        let root = AgentExecutionContext::root(SessionId::new("test-root-session"));
        let synthesis = make_synthesis(root);

        let result = synthesis.on_candidate_final("test").await;

        // Real root with no children: join returns empty, claim returns None,
        // fresh is empty -> Ok(None). The key assertion is no error.
        assert!(
            result.is_ok(),
            "real root with no children must not error; got: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn ghost_context_at_depth_2_also_short_circuits() {
        // Deeper ghost (depth=2, e.g. nested fallback) must also short-circuit.
        let ghost = make_ghost_context(2);
        let synthesis = make_synthesis(ghost);

        let result = synthesis.on_candidate_final("test").await;

        assert!(
            result.is_ok(),
            "ghost at depth 2 must not error; got: {:?}",
            result.err()
        );
    }

    /// 记录型 `AgentBackgroundResults` 替身：固定结果表 + 调用顺序日志。
    #[derive(Default)]
    struct RecordingBackgroundResults {
        results: Mutex<HashMap<(String, String), Vec<BackgroundResult>>>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl crate::teams::AgentBackgroundResults for RecordingBackgroundResults {
        async fn claim(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult> {
            self.calls
                .lock()
                .expect("calls lock")
                .push(format!("claim:{session_id}:{agent_id}"));
            self.results
                .lock()
                .expect("results lock")
                .get(&(session_id.to_string(), agent_id.to_string()))
                .cloned()
                .unwrap_or_default()
        }

        async fn cancel_tasks(&self, agent_id: &str) {
            self.calls
                .lock()
                .expect("calls lock")
                .push(format!("cancel:{agent_id}"));
        }

        async fn discard(&self, session_id: &str, agent_id: &str) {
            self.calls
                .lock()
                .expect("calls lock")
                .push(format!("discard:{session_id}:{agent_id}"));
        }
    }

    fn bg_result(task_id: &str, agent_id: Option<&str>) -> BackgroundResult {
        BackgroundResult {
            task_id: task_id.to_string(),
            session_id: Some("session-a".to_string()),
            agent_id: agent_id.map(str::to_string),
            name: None,
            result_type: "command".to_string(),
            command: "sleep 1".to_string(),
            stdout: format!("output of {task_id}"),
            stderr: String::new(),
            exit_code: Some(0),
            success: true,
            duration_ms: None,
            sandbox_bypassed: false,
            permission_mode: None,
            sandbox_level: None,
        }
    }

    /// subagent 的 inbox 只注入自己的 background 结果，兄弟 agent 拿不到。
    #[tokio::test]
    async fn subagent_inbox_injects_only_its_own_background_results() {
        let source = Arc::new(RecordingBackgroundResults::default());
        source.results.lock().expect("results lock").insert(
            ("session-a".to_string(), "child-1".to_string()),
            vec![bg_result("bg_1", Some("child-1"))],
        );

        let own = SubagentInbox {
            mailbox: None,
            background: Some(source.clone()),
            session_id: "session-a".to_string(),
            agent_id: "child-1".to_string(),
        };
        let messages = own.drain().await;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "user");
        let body = messages[0]
            .content
            .clone()
            .expect("background note content");
        assert!(body.contains("bg_1"), "note must name the task: {body}");

        let sibling = SubagentInbox {
            mailbox: None,
            background: Some(source.clone()),
            session_id: "session-a".to_string(),
            agent_id: "child-2".to_string(),
        };
        assert!(
            sibling.drain().await.is_empty(),
            "同 session 的兄弟 agent 不得看到 child-1 的结果"
        );
        assert_eq!(
            source.calls.lock().expect("calls lock").as_slice(),
            &[
                "claim:session-a:child-1".to_string(),
                "claim:session-a:child-2".to_string()
            ]
        );
    }

    /// 没有 mailbox 也没有结果时不注入任何消息（不污染 history）。
    #[tokio::test]
    async fn subagent_inbox_is_silent_without_mailbox_and_results() {
        let source = Arc::new(RecordingBackgroundResults::default());
        let inbox = SubagentInbox {
            mailbox: None,
            background: Some(source),
            session_id: "session-a".to_string(),
            agent_id: "child-1".to_string(),
        };
        assert!(inbox.drain().await.is_empty());
    }

    /// mailbox 消息先注入，background 结果随后（顺序稳定且都来自组合 inbox）。
    #[tokio::test]
    async fn subagent_inbox_returns_mailbox_messages_before_background_results() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("child-1.jsonl");
        Mailbox::new(path.clone())
            .send(&TeamMessage::Message {
                id: None,
                from: "peer".to_string(),
                to: "child-1".to_string(),
                content: "ping".to_string(),
                timestamp: chrono::Utc::now().to_rfc3339(),
            })
            .await
            .expect("seed mailbox");

        let source = Arc::new(RecordingBackgroundResults::default());
        source.results.lock().expect("results lock").insert(
            ("session-a".to_string(), "child-1".to_string()),
            vec![bg_result("bg_7", Some("child-1"))],
        );

        let inbox = SubagentInbox {
            mailbox: Some(MailboxInbox::for_test(path)),
            background: Some(source),
            session_id: "session-a".to_string(),
            agent_id: "child-1".to_string(),
        };
        let messages = inbox.drain().await;
        assert_eq!(messages.len(), 2);
        assert!(messages[0]
            .content
            .as_deref()
            .expect("mailbox note")
            .contains("team-inbox"));
        assert!(messages[1]
            .content
            .as_deref()
            .expect("bg note")
            .contains("bg_7"));
    }

    /// 退出清理：先取消该 agent 的运行中任务，再丢弃未消费结果（顺序敏感）。
    #[tokio::test]
    async fn exit_cleanup_cancels_then_discards_agent_background_state() {
        let source = Arc::new(RecordingBackgroundResults::default());
        cleanup_agent_background(
            Some(source.clone() as Arc<dyn crate::teams::AgentBackgroundResults>),
            "session-a",
            "child-1",
        )
        .await;
        assert_eq!(
            source.calls.lock().expect("calls lock").as_slice(),
            &[
                "cancel:child-1".to_string(),
                "discard:session-a:child-1".to_string()
            ]
        );
    }

    /// 未注入来源（headless / 测试）时清理是空操作，不得 panic 或改名任何参数。
    #[tokio::test]
    async fn exit_cleanup_is_a_noop_without_injected_source() {
        cleanup_agent_background(None, "session-a", "child-1").await;
    }

    #[test]
    fn observer_text_delta_preserves_cached_messages() {
        use std::sync::Arc;
        let captured: Arc<Mutex<Vec<SubagentProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = Arc::clone(&captured);
        let observer = SubagentObserver {
            on_progress: Some(Arc::new(move |p: SubagentProgress| {
                captured_cb.lock().expect("lock poisoned: captured").push(p);
            })),
            trace_id: 1,
            max_rounds: 10,
            start: Instant::now(),
            started_at_ms: 0,
            token_budget_k: None,
            context_char_limit: 1000,
            action_log: Mutex::new(Vec::new()),
            text_snapshot: Mutex::new(None),
            current_params: Mutex::new(None),
            cumulative_tokens: Mutex::new(0),
            llm_phase: Mutex::new(None),
            model_routing: None,
            current_round: AtomicUsize::new(0),
            messages: Mutex::new(Vec::new()),
            permission_events: Arc::new(Mutex::new(Vec::new())),
            consumed_user_ids: Arc::new(Mutex::new(Vec::new())),
        };
        observer.on_round_start(1, &[ChatMessage::user("hi")]);
        observer.on_text_delta("streaming...");
        let events = captured.lock().expect("lock poisoned: captured");
        let last = events.last().expect("at least one progress event");
        assert_eq!(
            last.messages.len(),
            1,
            "text delta must not clear the cached transcript"
        );
        assert_eq!(last.messages[0].role, "user");
        assert_eq!(last.messages[0].content.as_deref(), Some("hi"));
    }

    #[tokio::test]
    async fn mailbox_inbox_delivers_user_message_as_user_role() {
        use crate::teams::mailbox::{Mailbox, TeamMessage};
        let dir =
            std::env::temp_dir().join(format!("wgenty_mailbox_test_{}", uuid::Uuid::new_v4()));
        let path = dir.join("agent-1.jsonl");
        let mailbox = Mailbox::new(path);
        mailbox
            .send(&TeamMessage::Message {
                id: None,
                from: "user".to_string(),
                to: "agent-1".to_string(),
                content: "please also check the tests".to_string(),
                timestamp: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .expect("write mailbox");
        let inbox = MailboxInbox {
            mailbox,
            name: "agent-1".to_string(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
            consumed_user_ids: Arc::new(Mutex::new(Vec::new())),
        };
        let drained = inbox.drain().await;
        assert_eq!(drained.len(), 1, "one user message -> one injected message");
        assert_eq!(drained[0].role, "user");
        assert!(drained[0]
            .content
            .as_deref()
            .unwrap_or_default()
            .contains("please also check the tests"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 构造一个与 observer 共享同一 consumed_user_ids 缓冲的 inbox。
    fn inbox_with_shared_buffer(
        path: std::path::PathBuf,
        consumed: &Arc<Mutex<Vec<String>>>,
    ) -> MailboxInbox {
        MailboxInbox {
            mailbox: Mailbox::new(path),
            name: "agent-1".to_string(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            pending_approvals: Arc::new(Mutex::new(HashMap::new())),
            consumed_user_ids: Arc::clone(consumed),
        }
    }

    #[tokio::test]
    async fn drain_records_consumed_user_ids_and_overwrites_next_round() {
        use crate::teams::mailbox::{Mailbox, TeamMessage};
        let dir =
            std::env::temp_dir().join(format!("wgenty_consumed_test_{}", uuid::Uuid::new_v4()));
        let path = dir.join("agent-1.jsonl");
        let mailbox = Mailbox::new(path.clone());
        let user = |id: Option<&str>, content: &str| TeamMessage::Message {
            id: id.map(str::to_string),
            from: "user".to_string(),
            to: "agent-1".to_string(),
            content: content.to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        };
        // 第 1 轮：两条带 id 的用户消息 + 一条无 id 的旧记录 + 一条 agent 间消息。
        mailbox.send(&user(Some("m-1"), "one")).await.unwrap();
        mailbox.send(&user(Some("m-2"), "two")).await.unwrap();
        mailbox.send(&user(None, "legacy")).await.unwrap();
        mailbox
            .send(&TeamMessage::Message {
                id: Some("m-agent".to_string()),
                from: "peer".to_string(),
                to: "agent-1".to_string(),
                content: "not user".to_string(),
                timestamp: "t".to_string(),
            })
            .await
            .unwrap();

        let consumed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let inbox = inbox_with_shared_buffer(path.clone(), &consumed);
        let drained = inbox.drain().await;
        assert_eq!(drained.len(), 4);
        assert_eq!(
            *consumed.lock().unwrap(),
            vec!["m-1".to_string(), "m-2".to_string()],
            "only from==user && id.is_some(), in file order"
        );

        // 第 2 轮：只消费一条新的；集合被覆盖而不是累加。
        mailbox.send(&user(Some("m-3"), "three")).await.unwrap();
        inbox.drain().await;
        assert_eq!(
            *consumed.lock().unwrap(),
            vec!["m-3".to_string()],
            "next drain overwrites the previous round's set"
        );

        // 第 3 轮：没有消息 → 集合清空（上一轮回执不再携带）。
        inbox.drain().await;
        assert!(consumed.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn observer_emit_carries_consumed_ids_on_every_frame() {
        let consumed: Arc<Mutex<Vec<String>>> =
            Arc::new(Mutex::new(vec!["m-1".into(), "m-2".into()]));
        let captured: Arc<Mutex<Vec<SubagentProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = Arc::clone(&captured);
        let observer = SubagentObserver {
            on_progress: Some(Arc::new(move |p: SubagentProgress| {
                captured_cb.lock().expect("lock poisoned: captured").push(p);
            })),
            trace_id: 1,
            max_rounds: 3,
            start: Instant::now(),
            started_at_ms: 0,
            token_budget_k: None,
            context_char_limit: 1000,
            action_log: Mutex::new(Vec::new()),
            text_snapshot: Mutex::new(None),
            current_params: Mutex::new(None),
            cumulative_tokens: Mutex::new(0),
            llm_phase: Mutex::new(None),
            current_round: AtomicUsize::new(0),
            messages: Mutex::new(Vec::new()),
            permission_events: Arc::new(Mutex::new(Vec::new())),
            model_routing: None,
            consumed_user_ids: Arc::clone(&consumed),
        };
        // 同一轮内连发三帧（running → tool → terminal）。
        observer.emit(SubagentStatus::Running, Some(1), None, None, None, None);
        observer.emit(
            SubagentStatus::Running,
            Some(1),
            Some("file_read".into()),
            None,
            None,
            None,
        );
        observer.emit(SubagentStatus::Completed, Some(1), None, None, None, None);
        {
            let frames = captured.lock().unwrap();
            assert_eq!(frames.len(), 3);
            for f in frames.iter() {
                assert_eq!(
                    f.consumed_message_ids,
                    vec!["m-1", "m-2"],
                    "every frame carries the set"
                );
            }
        }
        // 缓冲必须没被 emit 清空（整轮携带；清空只发生在下一次 drain）。
        assert_eq!(*consumed.lock().unwrap(), vec!["m-1", "m-2"]);
    }
}
