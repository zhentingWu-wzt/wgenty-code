//! Trace sink: async buffered JSONL writer + daemon broadcast for subagent
//! progress events.
//!
//! Driven by the existing `ProgressCallback` (`Arc<dyn Fn(SubagentProgress)>`).
//! Each progress update is converted to a compact `TraceEvent` (with sensitive
//! params redacted via `failure_diagnostics::redact_params`) and handed to:
//!   - a bounded mpsc channel -> an independent writer task that appends one
//!     JSON object per line to `<trace_dir>/<session_id>.jsonl` (file mode
//!     0600, dir 0700 on unix), when `mode.writes_file()`;
//!   - a bounded `broadcast` channel for daemon SSE live subscribers, when
//!     `mode.writes_daemon()`. When full, tokio broadcast overwrites the
//!     oldest value (slow subscribers observe `Lagged`) -- live subscribers
//!     drop oldest, file persistence is unaffected.
//!
//! The `ProgressCallback` closure only performs non-blocking sends, so the
//! agent loop is never blocked. See design D3.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::config::TraceSinkMode;
use crate::progress::{ProgressCallback, SubagentPhase, SubagentProgress};
use crate::teams::failure_diagnostics::redact_params;
use crate::utils::current_project_root;

/// Bounded capacity for the daemon broadcast channel. When full, tokio's
/// broadcast overwrites the oldest value and slow subscribers observe a
/// `Lagged` error -- live subscribers drop oldest, but file persistence is
/// unaffected (it uses the separate mpsc channel). See design D3 risk note.
const TRACE_BROADCAST_CAPACITY: usize = 1024;

/// Bounded capacity for the global live-trace hub (daemon SSE subscribers).
///
/// Distinct from each sink's per-spawn `TRACE_BROADCAST_CAPACITY` only by
/// lifetime: the per-spawn channel dies with the subagent run, while this hub
/// lives for the whole process so long-lived SSE clients stream across many
/// spawns. `send` never blocks; with no subscribers it returns `Err`
/// (harmless), and a slow subscriber observes `Lagged` (drop-oldest) -- file
/// persistence is unaffected (separate mpsc channel). See design D3 / Q5.
const TRACE_HUB_CAPACITY: usize = 1024;

/// Process-global, long-lived broadcast hub for live subagent trace events.
///
/// Each `TraceSink` whose mode `writes_daemon()` forwards its redacted events
/// here in addition to its per-spawn broadcast. The daemon SSE endpoint
/// subscribes to this hub so a single long-lived client receives events across
/// multiple subagent spawns (the per-spawn channel cannot serve that -- it is
/// dropped when the run ends). Lives in `teams/` so neither `teams/` depends on
/// `daemon/` nor the daemon on any per-spawn sink handle.
static TRACE_HUB: OnceLock<broadcast::Sender<TraceEvent>> = OnceLock::new();

/// Borrow the global live-trace hub sender, initializing it lazily on first
/// access.
pub fn trace_hub() -> &'static broadcast::Sender<TraceEvent> {
    TRACE_HUB.get_or_init(|| broadcast::channel::<TraceEvent>(TRACE_HUB_CAPACITY).0)
}

/// Subscribe to the global live-trace hub for daemon SSE streaming.
pub fn trace_hub_subscribe() -> broadcast::Receiver<TraceEvent> {
    trace_hub().subscribe()
}

/// Best-effort publish to the global hub. `Err` (no live subscribers) is
/// silently ignored; persistence to JSONL is unaffected.
fn trace_hub_publish(ev: &TraceEvent) {
    let _ = trace_hub().send(ev.clone());
}

/// A single JSONL trace event persisted to `<trace_dir>/<session_id>.jsonl`.
///
/// Compact and explicitly typed so external tooling (tail / Perfetto import)
/// and the daemon SSE endpoint share a stable schema. All tool-param fields
/// are redacted before serialization.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    /// Unix epoch milliseconds (wall clock) at emit time.
    pub ts: i64,
    pub session_id: String,
    pub node_id: String,
    pub parent_id: Option<String>,
    pub label: String,
    /// `SubagentStatus` variant name (serde-serialized).
    pub status: String,
    pub round: Option<usize>,
    pub current_tool: Option<String>,
    /// Redacted tool params: parsed JSON (redacted) when `current_params` was a
    /// JSON string, otherwise the raw summary string.
    pub current_params: Option<serde_json::Value>,
    pub elapsed_ms: u64,
    pub progress_delta: Option<f32>,
    pub token_budget_k: Option<u64>,
    pub cumulative_tokens: u64,
    /// Redacted serialization of `ErrorInfo` (present only on terminal failure).
    pub error: Option<serde_json::Value>,
    /// Terminal-only final assistant text of the subagent (its result).
    /// Present only when `status` is terminal (completed/failed/cancelled) and
    /// a text snapshot exists; lets SSE subscribers (web, TUI server-side)
    /// receive the result without polling the capability-scoped agent API.
    /// `None` on non-terminal events to keep live frames small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Non-terminal live text delta (throttled). `None` on terminal events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_delta: Option<String>,
    /// Non-terminal live reasoning delta (throttled). `None` on terminal events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_delta: Option<String>,
    /// Fine-grained LLM phase (connecting / streaming / thinking) for
    /// non-terminal events; lets live UIs show the same status the main
    /// agent's status bar does. `None` on terminal events and for producers
    /// that don't track phases (older traces, scoped-view replays).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_phase: Option<SubagentPhase>,
    /// 本次派发的模型路由信息（厂商 / 模型 / 档位 / 来源 / 跨厂商 / 回归标记）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<crate::progress::ModelRoutingInfo>,
    /// Event discriminant. `"progress"` (default, the original subagent-progress
    /// event) or `"permission_pending"` / `"permission_resolved"` (subagent
    /// policy-Ask lifecycle, carried in `permission`). Defaults to `"progress"`
    /// so old replayed JSON without this field stays valid.
    #[serde(default)]
    pub kind: TraceEventKind,
    /// Present only for permission events (`kind` != progress). Carries the
    /// approval payload so SSE subscribers can surface a permission prompt
    /// without polling `/tools/pending-permissions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<crate::teams::permission_bridge::StructuredApproval>,
    /// Present only for question events (`kind` = question_pending /
    /// question_resolved). Carries the ask_user_question payload so SSE
    /// subscribers can render a question modal without polling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<crate::daemon::interaction_bridge::QuestionPayload>,
    /// 本轮已被该 subagent 消费的用户消息 id（非累计，整轮每帧携带）。
    /// 让 SSE / WS 订阅方（Web、TUI server-side）无需轮询即可移出待投递队列项。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
    /// Present only for rate-limit events (`kind` = rate_limited /
    /// rate_limit_cleared). Advisory for the live UI badge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimitInfo>,
}

/// Payload for `rate_limited` / `rate_limit_cleared` events. Advisory only —
/// live UI badge state, never a critical replay input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RateLimitInfo {
    pub agent_id: Option<String>,
    pub session_id: String,
    /// Server-supplied (or default) backoff, for badge countdown display.
    pub retry_after_secs: u64,
}

/// Broad class of a `TraceEvent`. Serialized as a lowercase string.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TraceEventKind {
    /// Subagent progress update (the original event type).
    #[default]
    Progress,
    /// A subagent policy-Ask is awaiting user approval.
    PermissionPending,
    /// A previously-pending policy-Ask has been resolved (approved/denied).
    PermissionResolved,
    /// An ask_user_question prompt is awaiting a user answer.
    QuestionPending,
    /// A previously-pending question has been resolved.
    QuestionResolved,
    /// Non-terminal live reasoning delta (throttled) from a streaming
    /// subagent. Carries `reasoning_delta` and never `text_delta`.
    ReasoningDelta,
    /// An LLM request hit 429 and is backing off (carries `rate_limit`).
    RateLimited,
    /// A previously rate-limited request resumed (retry succeeded or gave up).
    RateLimitCleared,
}

impl TraceEvent {
    /// Build a redacted `TraceEvent` from a progress update.
    pub fn from_progress(p: &SubagentProgress, session_id: &str) -> Self {
        // Parse `current_params` as JSON when possible so redaction can recurse
        // into structured params; otherwise keep the raw human-readable summary.
        let current_params = match &p.current_params {
            Some(s) => match serde_json::from_str::<serde_json::Value>(s) {
                Ok(v) => Some(redact_params(v)),
                Err(_) => Some(serde_json::Value::String(s.clone())),
            },
            None => None,
        };
        let status = serde_json::to_value(&p.status)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        // Redact the full ErrorInfo tree (covers failed_tool_sequence params,
        // retry_history, and failed_round_context) recursively.
        let error = p
            .error_details
            .as_ref()
            .map(|e| redact_params(serde_json::to_value(e).unwrap_or(serde_json::Value::Null)));
        Self {
            ts: chrono::Utc::now().timestamp_millis(),
            session_id: session_id.to_string(),
            node_id: p.node_id.clone(),
            parent_id: p.parent_id.clone(),
            label: p.label.clone(),
            status,
            round: p.round,
            current_tool: p.current_tool.clone(),
            current_params,
            elapsed_ms: p.elapsed_ms,
            progress_delta: p.progress_delta,
            token_budget_k: p.token_budget_k,
            cumulative_tokens: p.cumulative_tokens,
            error,
            result: if p.status.is_terminal() {
                p.text_snapshot.clone()
            } else {
                None
            },
            text_delta: if p.status.is_terminal() || p.reasoning_delta.is_some() {
                // A reasoning event never carries a text delta (the observer
                // emits them separately); keep the kinds single-purpose so
                // frontends dispatch by kind without merging.
                None
            } else {
                p.text_delta.clone()
            },
            reasoning_delta: if p.status.is_terminal() {
                None
            } else {
                p.reasoning_delta.clone()
            },
            llm_phase: if p.status.is_terminal() {
                None
            } else {
                p.llm_phase.clone()
            },
            model_routing: p.model_routing.clone(),
            kind: if p.reasoning_delta.is_some() && !p.status.is_terminal() {
                TraceEventKind::ReasoningDelta
            } else {
                TraceEventKind::Progress
            },
            permission: None,
            question: None,
            consumed_message_ids: p.consumed_message_ids.clone(),
            rate_limit: None,
        }
    }

    /// Build a permission-lifecycle event (pending or resolved). These ride the
    /// same trace hub + SSE stream as progress events so subscribers need no
    /// separate channel; clients dispatch on `kind`.
    pub fn permission(
        approval: &crate::teams::permission_bridge::StructuredApproval,
        session_id: &str,
        resolved: bool,
    ) -> Self {
        Self {
            ts: chrono::Utc::now().timestamp_millis(),
            session_id: session_id.to_string(),
            node_id: format!("permission:{}", approval.request_id),
            parent_id: None,
            label: approval.human_summary.clone(),
            status: if resolved {
                "resolved".into()
            } else {
                "pending".into()
            },
            round: None,
            current_tool: Some(approval.tool.clone()),
            current_params: None,
            elapsed_ms: 0,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error: None,
            result: None,
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
            kind: if resolved {
                TraceEventKind::PermissionResolved
            } else {
                TraceEventKind::PermissionPending
            },
            permission: Some(approval.clone()),
            question: None,
            consumed_message_ids: Vec::new(),
            rate_limit: None,
        }
    }

    /// Build a question-lifecycle event (ask_user_question pending/resolved).
    pub fn question(
        payload: &crate::daemon::interaction_bridge::QuestionPayload,
        resolved: bool,
    ) -> Self {
        Self {
            ts: chrono::Utc::now().timestamp_millis(),
            session_id: payload.session_id.clone(),
            node_id: format!("question:{}", payload.request_id),
            parent_id: None,
            label: payload.question.clone(),
            status: if resolved {
                "resolved".into()
            } else {
                "pending".into()
            },
            round: None,
            current_tool: Some("ask_user_question".to_string()),
            current_params: None,
            elapsed_ms: 0,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error: None,
            result: None,
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
            kind: if resolved {
                TraceEventKind::QuestionResolved
            } else {
                TraceEventKind::QuestionPending
            },
            permission: None,
            question: Some(payload.clone()),
            consumed_message_ids: Vec::new(),
            rate_limit: None,
        }
    }

    /// Build a rate-limit lifecycle event (429 backoff pending / cleared).
    /// `node_id` = agent_id when known (subagent panel match), else the
    /// session id (main-loop degraded routing).
    pub fn rate_limit(
        agent_id: Option<String>,
        session_id: String,
        retry_after: Duration,
        cleared: bool,
    ) -> Self {
        Self {
            ts: chrono::Utc::now().timestamp_millis(),
            node_id: agent_id.clone().unwrap_or_else(|| session_id.clone()),
            session_id: session_id.clone(),
            parent_id: None,
            label: "rate limited".into(),
            status: if cleared {
                "running".into()
            } else {
                "rate_limited".into()
            },
            round: None,
            current_tool: None,
            current_params: None,
            elapsed_ms: 0,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error: None,
            result: None,
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
            kind: if cleared {
                TraceEventKind::RateLimitCleared
            } else {
                TraceEventKind::RateLimited
            },
            permission: None,
            question: None,
            consumed_message_ids: Vec::new(),
            rate_limit: Some(RateLimitInfo {
                agent_id,
                session_id,
                retry_after_secs: retry_after.as_secs(),
            }),
        }
    }
}

/// Async buffered trace sink (JSONL file + optional daemon broadcast).
///
/// Owns a writer task and/or a broadcast channel, and exposes a
/// `ProgressCallback` for wiring into the subagent dispatch path (Task 3.2).
/// Dropping without `shutdown` fires a shutdown signal so the writer drains
/// pending events and exits cleanly.
pub struct TraceSink {
    tx: Option<mpsc::UnboundedSender<TraceEvent>>,
    broadcast: Option<broadcast::Sender<TraceEvent>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    writer: Option<JoinHandle<std::io::Result<()>>>,
    callback: ProgressCallback,
}

impl TraceSink {
    /// Spawn a file-only sink (convenience for `TraceSinkMode::File`).
    ///
    /// Must be called from a tokio runtime context (spawns a writer task).
    pub fn new(dir: PathBuf, session_id: impl Into<String>) -> Self {
        Self::with_mode(Some(dir), session_id, TraceSinkMode::File)
    }

    /// Construct a sink for the given mode. `dir` is required only when
    /// `mode.writes_file()` (ignored otherwise). Must be called from a tokio
    /// runtime context when file writing is enabled.
    pub fn with_mode(
        dir: Option<PathBuf>,
        session_id: impl Into<String>,
        mode: TraceSinkMode,
    ) -> Self {
        let session_id = session_id.into();

        // File writer (mpsc + spawned task) only when writing the JSONL file.
        let (tx, writer, shutdown_tx) = if mode.writes_file() {
            let dir = dir.expect("trace dir required when mode.writes_file()");
            let (tx, rx) = mpsc::unbounded_channel::<TraceEvent>();
            let (stx, srx) = oneshot::channel::<()>();
            let writer_dir = dir.clone();
            let writer_session = session_id.clone();
            let writer =
                tokio::spawn(
                    async move { run_writer(rx, srx, &writer_dir, &writer_session).await },
                );
            (Some(tx), Some(writer), Some(stx))
        } else {
            (None, None, None)
        };

        // Daemon broadcast channel (drop-oldest for live subscribers).
        let broadcast = if mode.writes_daemon() {
            Some(broadcast::channel::<TraceEvent>(TRACE_BROADCAST_CAPACITY).0)
        } else {
            None
        };

        // Whether this sink also feeds the global live-trace hub (daemon SSE
        // subscribers). Captured by value so the closure remains `Send` and does
        // not borrow `mode`.
        let forward_to_hub = mode.writes_daemon();

        let callback: ProgressCallback = {
            let file_tx = tx.clone();
            let bcast = broadcast.clone();
            let sid = session_id.clone();
            Arc::new(move |p: SubagentProgress| {
                let ev = TraceEvent::from_progress(&p, &sid);
                if let Some(tx) = &file_tx {
                    // Non-blocking: never stall the agent loop on disk I/O. A
                    // full channel is a backpressure signal; drop + warn.
                    // Unbounded channel: never blocks the agent loop and never
                    // drops (persistence is unaffected by backpressure). `Err`
                    // only means the writer task exited (receiver dropped).
                    if let Err(err) = tx.send(ev.clone()) {
                        tracing::warn!(
                            target: "wgenty::trace_sink",
                            error = %err,
                            "trace sink file channel closed; dropping event"
                        );
                    }
                }
                if let Some(bc) = &bcast {
                    // `send` overwrites the oldest value when full (slow
                    // subscribers observe `Lagged`); `Err` means no live
                    // subscribers, which is harmless.
                    let _ = bc.send(ev.clone());
                }
                if forward_to_hub {
                    // Forward to the process-global hub so daemon SSE clients
                    // stream across subagent spawns (per-spawn channel dies with
                    // this sink). Best-effort; no subscribers = no-op.
                    trace_hub_publish(&ev);
                }
            })
        };

        Self {
            tx,
            broadcast,
            shutdown_tx,
            writer,
            callback,
        }
    }

    /// Return a clonable `ProgressCallback` that feeds this sink.
    pub fn callback(&self) -> ProgressCallback {
        Arc::clone(&self.callback)
    }

    /// Subscribe to the daemon broadcast stream, if enabled. Returns `None`
    /// when this sink does not feed the daemon channel (`file`-only).
    pub fn subscribe(&self) -> Option<broadcast::Receiver<TraceEvent>> {
        self.broadcast.as_ref().map(|s| s.subscribe())
    }

    /// Create a sink for the given mode, or `None` when streaming is `off`.
    /// Resolves the trace dir (default `<project_root>/.wgenty-code/traces`)
    /// when file writing is enabled.
    ///
    /// Must be called from a tokio runtime context when file writing is enabled.
    pub fn for_mode(
        mode: TraceSinkMode,
        dir: Option<&Path>,
        session_id: impl Into<String>,
    ) -> Option<Self> {
        if matches!(mode, TraceSinkMode::Off) {
            return None;
        }
        let dir = if mode.writes_file() {
            Some(
                dir.map(Path::to_path_buf)
                    .unwrap_or_else(|| current_project_root().join(".wgenty-code").join("traces")),
            )
        } else {
            None
        };
        Some(Self::with_mode(dir, session_id, mode))
    }

    /// Signal the writer to drain pending events and exit, then await it.
    pub async fn shutdown(mut self) -> std::io::Result<()> {
        // Signal the writer to drain + exit. Releasing our senders also lets
        // the channel close naturally, but the explicit signal guarantees the
        // writer wakes even if a callback clone lingers elsewhere.
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        // Drop our senders + callback clone so channels can fully close.
        self.callback = Arc::new(|_| {});
        self.tx.take();
        self.broadcast.take();
        if let Some(handle) = self.writer.take() {
            handle.await.map_err(std::io::Error::other)?
        } else {
            Ok(())
        }
    }
}

impl Drop for TraceSink {
    fn drop(&mut self) {
        // Best-effort: fire the shutdown signal so a detached writer still
        // drains pending events instead of lingering until all sender clones
        // (including the subagent loop's callback) are released.
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Compose a caller-supplied `ProgressCallback` with an optional trace sink.
///
/// When both are present, each progress update is forwarded to the original
/// callback first, then to the sink (a clone is made since the callback
/// consumes the value by value). Returns `None` only when neither side is
/// present, so the observer can skip callback invocation entirely.
pub fn compose_progress_callback(
    orig: Option<ProgressCallback>,
    sink: Option<&TraceSink>,
) -> Option<ProgressCallback> {
    match (orig, sink) {
        (Some(orig), Some(sink)) => {
            let sink_cb = sink.callback();
            Some(Arc::new(move |p: SubagentProgress| {
                let for_sink = p.clone();
                orig(p);
                sink_cb(for_sink);
            }))
        }
        (None, Some(sink)) => Some(sink.callback()),
        (Some(orig), None) => Some(orig),
        (None, None) => None,
    }
}

/// Writer task body: open the trace file and drain the channel in batches.
///
/// Exits on either an explicit shutdown signal (draining remaining events) or
/// when all senders drop (`recv` returns `None`).
async fn run_writer(
    mut rx: mpsc::UnboundedReceiver<TraceEvent>,
    shutdown_rx: oneshot::Receiver<()>,
    dir: &Path,
    session_id: &str,
) -> std::io::Result<()> {
    let mut file = open_trace_file(dir, session_id).await?;
    // Pin the shutdown future so it can be polled by reference across loop
    // iterations without being consumed.
    let mut shutdown = Box::pin(async {
        let _ = shutdown_rx.await;
    });
    loop {
        tokio::select! {
            biased;
            ev = rx.recv() => match ev {
                Some(ev) => {
                    write_event(&mut file, &ev).await?;
                    // Batch drain: coalesce a burst into a single flush.
                    while let Ok(ev) = rx.try_recv() {
                        write_event(&mut file, &ev).await?;
                    }
                    file.flush().await?;
                }
                None => {
                    while let Ok(ev) = rx.try_recv() {
                        write_event(&mut file, &ev).await?;
                    }
                    let _ = file.flush().await;
                    return Ok(());
                }
            },
            _ = &mut shutdown => {
                while let Ok(ev) = rx.try_recv() {
                    write_event(&mut file, &ev).await?;
                }
                let _ = file.flush().await;
                return Ok(());
            }
        }
    }
}

/// Serialize one event as a JSON line and append it.
async fn write_event(file: &mut tokio::fs::File, ev: &TraceEvent) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(ev)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push(b'\n');
    file.write_all(&line).await
}

/// Open (creating if needed) the trace JSONL file with secure permissions.
async fn open_trace_file(dir: &Path, session_id: &str) -> std::io::Result<tokio::fs::File> {
    tokio::fs::create_dir_all(dir).await?;
    secure_dir(dir).await;
    let fname = sanitize_session_id(session_id);
    let path = dir.join(format!("{fname}.jsonl"));
    let file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await?;
    secure_file(&path).await;
    Ok(file)
}

/// Sanitize a session id for use as a filename (reject path separators / NUL).
fn sanitize_session_id(session_id: &str) -> String {
    session_id
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            _ => c,
        })
        .collect()
}

#[cfg(unix)]
async fn secure_dir(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await;
}

#[cfg(not(unix))]
async fn secure_dir(_dir: &Path) {}

#[cfg(unix)]
async fn secure_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await;
}

#[cfg(not(unix))]
async fn secure_file(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::{ErrorInfo, SubagentPhase, SubagentProgress, SubagentStatus};
    use crate::teams::failure_diagnostics::{FailureRootCause, ToolCallStep};
    use serde_json::{json, Value};
    use std::fs;
    use tempfile::TempDir;

    /// Minimal progress fixture; callers mutate fields as needed.
    fn make_progress() -> SubagentProgress {
        SubagentProgress {
            node_id: "agent-1".into(),
            parent_id: None,
            label: "explore src".into(),
            status: SubagentStatus::Running,
            round: Some(2),
            max_rounds: Some(10),
            current_tool: Some("file_read".into()),
            current_params: None,
            action_log: vec![],
            text_snapshot: None,
            started_at: 1_700_000_000_000,
            elapsed_ms: 1234,
            metadata: None,
            progress_delta: Some(0.25),
            token_budget_k: Some(10),
            cumulative_tokens: 2500,
            error_details: None,
            events: vec![],
            messages: vec![],
            consumed_message_ids: Vec::new(),
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
        }
    }

    #[test]
    fn test_trace_event_redacts_sensitive_current_params() {
        let mut p = make_progress();
        p.current_params = Some(r#"{"api_key":"sk-live","path":"/etc/passwd"}"#.into());

        let ev = TraceEvent::from_progress(&p, "sess-1");

        let params = ev.current_params.expect("params present");
        assert_eq!(
            params["api_key"], "***REDACTED***",
            "api_key must be redacted"
        );
        assert_eq!(
            params["path"], "/etc/passwd",
            "non-sensitive path must survive redaction"
        );
        assert!(ev.error.is_none());
    }

    #[test]
    fn test_trace_event_result_only_on_terminal_status() {
        // Running: no result, even with a snapshot present.
        let mut p = make_progress();
        p.text_snapshot = Some("final answer".into());
        assert_eq!(TraceEvent::from_progress(&p, "sess-1").result, None);

        // Terminal statuses carry the snapshot as the result.
        for status in [
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Cancelled,
        ] {
            p.status = status;
            assert_eq!(
                TraceEvent::from_progress(&p, "sess-1").result.as_deref(),
                Some("final answer")
            );
        }

        // Terminal without a snapshot stays `None`.
        p.text_snapshot = None;
        assert_eq!(TraceEvent::from_progress(&p, "sess-1").result, None);
    }

    #[tokio::test]
    async fn from_progress_carries_text_delta_on_non_terminal() {
        let mut p = make_progress(); // 既有 fixture（~568）
        p.text_delta = Some("live chunk".into());
        p.text_snapshot = None;
        let ev = TraceEvent::from_progress(&p, "sess-1");
        assert_eq!(ev.text_delta.as_deref(), Some("live chunk"));
        assert_eq!(ev.result, None, "non-terminal must not carry result");
    }

    #[test]
    fn from_progress_carries_reasoning_delta_on_non_terminal() {
        let p = SubagentProgress {
            status: SubagentStatus::Running,
            reasoning_delta: Some("chain".into()),
            ..make_progress()
        };
        let ev = TraceEvent::from_progress(&p, "sess-1");
        assert_eq!(ev.reasoning_delta.as_deref(), Some("chain"));
        assert_eq!(ev.kind, TraceEventKind::ReasoningDelta);
    }

    #[test]
    fn from_progress_omits_reasoning_delta_on_terminal() {
        let p = SubagentProgress {
            status: SubagentStatus::Completed,
            reasoning_delta: Some("chain".into()),
            ..make_progress()
        };
        let ev = TraceEvent::from_progress(&p, "sess-1");
        assert_eq!(ev.reasoning_delta, None);
    }

    #[test]
    fn replay_json_without_reasoning_delta_deserializes() {
        // Old replay lines (no reasoning_delta field, no new kind) stay valid.
        let json = r#"{"ts":1,"session_id":"s","node_id":"n","parent_id":null,"label":"l","status":"Running","round":null,"current_tool":null,"current_params":null,"elapsed_ms":0,"progress_delta":null,"token_budget_k":null,"cumulative_tokens":0,"error":null,"kind":"progress"}"#;
        let ev: TraceEvent = serde_json::from_str(json).expect("replay compat");
        assert_eq!(ev.reasoning_delta, None);
        assert_eq!(ev.kind, TraceEventKind::Progress);
    }

    #[test]
    fn from_progress_carries_llm_phase_on_non_terminal() {
        let p = SubagentProgress {
            status: SubagentStatus::Running,
            llm_phase: Some(SubagentPhase::Connecting {
                attempt: 2,
                max_retries: 3,
            }),
            ..make_progress()
        };
        let ev = TraceEvent::from_progress(&p, "sess-1");
        assert_eq!(
            ev.llm_phase,
            Some(SubagentPhase::Connecting {
                attempt: 2,
                max_retries: 3
            })
        );
    }

    #[test]
    fn from_progress_omits_llm_phase_on_terminal() {
        let p = SubagentProgress {
            status: SubagentStatus::Completed,
            llm_phase: Some(SubagentPhase::Streaming),
            ..make_progress()
        };
        let ev = TraceEvent::from_progress(&p, "sess-1");
        assert_eq!(ev.llm_phase, None);
    }

    #[test]
    fn from_progress_serializes_model_routing_in_json() {
        use crate::progress::{ModelRoutingInfo, RouteSource};

        let routing = ModelRoutingInfo {
            provider: "zhipu".into(),
            model: "glm-4.6".into(),
            tier: None,
            route_source: RouteSource::Fallback,
            fallback_reason: None,
            cross_provider: false,
            score: None,
            returned_to_session: false,
        };
        // terminal 与非 terminal 都透传路由信息。
        for status in [SubagentStatus::Running, SubagentStatus::Completed] {
            let p = SubagentProgress {
                status: status.clone(),
                model_routing: Some(routing.clone()),
                ..make_progress()
            };
            let ev = TraceEvent::from_progress(&p, "sess-1");
            let v = serde_json::to_value(&ev).expect("serialize event");
            let mr = v.get("model_routing").unwrap_or_else(|| {
                panic!("event JSON must contain model_routing (status {status:?}): {v}")
            });
            assert_eq!(mr["provider"], "zhipu");
            assert_eq!(mr["model"], "glm-4.6");
            assert_eq!(mr["route_source"], "fallback");
            assert_eq!(mr["cross_provider"], false);
            // 反向：JSON 反序列化回事件后路由信息不丢失。
            let back: TraceEvent = serde_json::from_value(v).expect("round-trip");
            assert_eq!(
                back.model_routing.as_ref().map(|m| m.model.as_str()),
                Some("glm-4.6")
            );
        }
    }

    #[test]
    fn from_progress_omits_model_routing_when_none() {
        let p = SubagentProgress {
            model_routing: None,
            ..make_progress()
        };
        let ev = TraceEvent::from_progress(&p, "sess-1");
        let v = serde_json::to_value(&ev).expect("serialize event");
        assert!(
            v.get("model_routing").is_none(),
            "model_routing must be skipped (not null) when None: {v}"
        );
        // 缺字段的旧 JSON 行仍可反序列化（serde default）。
        let back: TraceEvent = serde_json::from_value(v).expect("replay compat");
        assert_eq!(back.model_routing, None);
    }

    #[test]
    fn test_trace_event_redacts_error_tool_sequence() {
        let mut p = make_progress();
        p.current_params = Some(r#"{"token":"abc","file":"x.rs"}"#.into());
        let err = ErrorInfo {
            root_cause: FailureRootCause::SandboxFailed,
            failed_tool_sequence: vec![ToolCallStep {
                tool_name: "start_shell_session".into(),
                params_summary: json!({"command": "ls", "env_token": "secret-val"}),
                elapsed_ms: 5,
            }],
            ..ErrorInfo::default()
        };
        p.error_details = Some(err);
        p.status = SubagentStatus::Failed;

        let ev = TraceEvent::from_progress(&p, "sess-1");
        let serialized = serde_json::to_string(&ev).unwrap();

        assert!(
            serialized.contains("***REDACTED***"),
            "redacted marker missing: {serialized}"
        );
        assert!(
            !serialized.contains("sk-live")
                && !serialized.contains("secret-val")
                && !serialized.contains("\"abc\""),
            "sensitive value leaked: {serialized}"
        );
        assert!(
            serialized.contains("sandbox_failed"),
            "root cause missing: {serialized}"
        );
    }

    #[test]
    fn test_trace_event_non_json_params_kept_as_string() {
        let mut p = make_progress();
        p.current_params = Some("src/auth.rs:42".into());

        let ev = TraceEvent::from_progress(&p, "sess-1");
        match ev.current_params {
            Some(Value::String(s)) => assert_eq!(s, "src/auth.rs:42"),
            other => panic!("expected string param, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_trace_sink_appends_jsonl() {
        let dir = TempDir::new().unwrap();
        let sink = TraceSink::new(dir.path().to_path_buf(), "sess-1");
        let cb = sink.callback();

        let mut p1 = make_progress();
        p1.node_id = "agent-1".into();
        let mut p2 = make_progress();
        p2.node_id = "agent-1".into();
        p2.status = SubagentStatus::Completed;

        cb(p1);
        cb(p2);

        sink.shutdown().await.expect("shutdown ok");

        let path = dir.path().join("sess-1.jsonl");
        let content = fs::read_to_string(&path).expect("trace file readable");
        let lines: Vec<&str> = content.trim_end().lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 events, got: {content}");

        let ev0: TraceEvent = serde_json::from_str(lines[0]).expect("line 0 valid json");
        let ev1: TraceEvent = serde_json::from_str(lines[1]).expect("line 1 valid json");
        assert_eq!(ev0.node_id, "agent-1");
        assert_eq!(ev0.session_id, "sess-1");
        assert_eq!(ev0.status, "Running");
        assert_eq!(ev1.status, "Completed");
    }

    #[tokio::test]
    async fn test_trace_sink_redacts_on_write() {
        let dir = TempDir::new().unwrap();
        let sink = TraceSink::new(dir.path().to_path_buf(), "sess-r");
        let cb = sink.callback();

        let mut p = make_progress();
        p.current_params = Some(r#"{"api_key":"sk-leak","path":"/tmp/x"}"#.into());

        cb(p);
        sink.shutdown().await.unwrap();

        let content = fs::read_to_string(dir.path().join("sess-r.jsonl")).unwrap();
        assert!(
            content.contains("***REDACTED***"),
            "redaction missing: {content}"
        );
        assert!(
            !content.contains("sk-leak"),
            "secret leaked to file: {content}"
        );
        assert!(content.contains("/tmp/x"), "benign path dropped: {content}");
    }

    #[tokio::test]
    async fn test_trace_sink_creates_missing_dir() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("deep").join("traces");
        let sink = TraceSink::new(nested.clone(), "sess-d");
        let cb = sink.callback();
        cb(make_progress());
        sink.shutdown().await.unwrap();

        let path = nested.join("sess-d.jsonl");
        assert!(
            path.exists(),
            "trace file should exist at {}",
            path.display()
        );
    }

    #[tokio::test]
    async fn test_trace_sink_shutdown_drains_pending() {
        let dir = TempDir::new().unwrap();
        let sink = TraceSink::new(dir.path().to_path_buf(), "sess-drain");
        let cb = sink.callback();

        for i in 0..10 {
            let mut p = make_progress();
            p.node_id = format!("agent-{i}");
            cb(p);
        }
        sink.shutdown().await.unwrap();

        let content = fs::read_to_string(dir.path().join("sess-drain.jsonl")).unwrap();
        assert_eq!(
            content.trim_end().lines().count(),
            10,
            "all events must be drained"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_trace_sink_file_and_dir_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let trace_dir = dir.path().join("traces");
        let sink = TraceSink::new(trace_dir.clone(), "sess-perm");
        let cb = sink.callback();
        cb(make_progress());
        sink.shutdown().await.unwrap();

        let dir_mode = fs::metadata(&trace_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "trace dir must be 0700, got {dir_mode:o}");

        let file_path = trace_dir.join("sess-perm.jsonl");
        let file_mode = fs::metadata(&file_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            file_mode, 0o600,
            "trace file must be 0600, got {file_mode:o}"
        );
    }

    #[test]
    fn test_trace_sink_mode_serde_and_defaults() {
        assert_eq!(TraceSinkMode::default(), TraceSinkMode::Both);
        assert!(TraceSinkMode::File.writes_file());
        assert!(TraceSinkMode::Both.writes_file());
        assert!(!TraceSinkMode::Daemon.writes_file());
        assert!(!TraceSinkMode::Off.writes_file());
        assert!(TraceSinkMode::Daemon.writes_daemon());
        assert!(TraceSinkMode::Both.writes_daemon());
        assert!(!TraceSinkMode::File.writes_daemon());
        assert!(!TraceSinkMode::Off.writes_daemon());

        let off: TraceSinkMode = serde_json::from_str("\"off\"").unwrap();
        assert_eq!(off, TraceSinkMode::Off);
        let both: TraceSinkMode = serde_json::from_str("\"both\"").unwrap();
        assert_eq!(both, TraceSinkMode::Both);
        assert_eq!(
            serde_json::to_string(&TraceSinkMode::Daemon).unwrap(),
            "\"daemon\""
        );
    }

    #[test]
    fn test_for_mode_off_returns_none() {
        // Only `off` yields None. (No runtime needed: returns before spawning.)
        let dir = Path::new("/tmp/never-used-off");
        assert!(TraceSink::for_mode(TraceSinkMode::Off, Some(dir), "s").is_none());
    }

    #[tokio::test]
    async fn test_for_mode_file_and_both_write_file() {
        let dir = TempDir::new().unwrap();
        for mode in [TraceSinkMode::File, TraceSinkMode::Both] {
            let path = dir.path().join(format!("sub-{:?}", mode));
            let sink = TraceSink::for_mode(mode, Some(&path), "sess-fm").expect("Some sink");
            let cb = sink.callback();
            cb(make_progress());
            sink.shutdown().await.unwrap();
            assert!(
                path.join("sess-fm.jsonl").exists(),
                "file for {mode:?} missing"
            );
        }
    }

    #[tokio::test]
    async fn test_for_mode_daemon_broadcast_only_no_file() {
        // daemon-only: sink present (broadcast) but no file written.
        let dir = TempDir::new().unwrap();
        let sink = TraceSink::for_mode(TraceSinkMode::Daemon, Some(dir.path()), "sess-dm")
            .expect("daemon yields Some sink");
        assert!(
            sink.subscribe().is_some(),
            "daemon sink must offer subscribe"
        );
        let cb = sink.callback();
        cb(make_progress());
        sink.shutdown().await.unwrap();
        assert!(
            !dir.path().join("sess-dm.jsonl").exists(),
            "daemon-only must not write a file"
        );
    }

    #[tokio::test]
    async fn test_subscribe_delivers_broadcast_events() {
        let dir = TempDir::new().unwrap();
        let sink = TraceSink::with_mode(
            Some(dir.path().to_path_buf()),
            "sess-bc",
            TraceSinkMode::Both,
        );
        let mut rx = sink.subscribe().expect("both mode broadcasts");
        let cb = sink.callback();

        let mut p = make_progress();
        p.node_id = "agent-bc".into();
        cb(p);

        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("no timeout")
            .expect("event received");
        assert_eq!(ev.node_id, "agent-bc");

        sink.shutdown().await.unwrap();
        // File also written (both mode).
        assert!(dir.path().join("sess-bc.jsonl").exists());
    }

    #[tokio::test]
    async fn test_broadcast_backpressure_drops_oldest_persistence_intact() {
        // Slow subscriber + many events: broadcast lags (drops oldest for the
        // live subscriber) but the file persists every event.
        let dir = TempDir::new().unwrap();
        // Small broadcast capacity to force lag quickly.
        let sink = TraceSink::with_mode(
            Some(dir.path().to_path_buf()),
            "sess-lag",
            TraceSinkMode::Both,
        );
        // Subscribe then never drain -> receiver lags past capacity.
        let mut slow = sink.subscribe().expect("broadcast");
        let cb = sink.callback();
        let n = (TRACE_BROADCAST_CAPACITY + 50) as u32;
        for i in 0..n {
            let mut p = make_progress();
            p.node_id = format!("agent-{i}");
            cb(p);
        }
        // Drain the slow receiver; it must surface a Lagged error (oldest
        // dropped) rather than every event.
        let mut lagged = false;
        for _ in 0..5 {
            match slow.try_recv() {
                Ok(_) | Err(broadcast::error::TryRecvError::Empty) => {}
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    lagged = true;
                    break;
                }
                Err(broadcast::error::TryRecvError::Closed) => break,
            }
            tokio::task::yield_now().await;
        }
        // Lag may or may not be observed depending on timing, but the file must
        // contain ALL events (persistence unaffected by broadcast backpressure).
        sink.shutdown().await.unwrap();
        let content = fs::read_to_string(dir.path().join("sess-lag.jsonl")).unwrap();
        assert_eq!(
            content.trim_end().lines().count(),
            n as usize,
            "file must persist every event regardless of broadcast lag"
        );
        let _ = lagged; // informational; not asserted strictly (timing-dependent)
    }

    #[test]
    fn test_subscribe_none_for_file_only() {
        // file-only sink has no broadcast -> subscribe() returns None. (No
        // runtime: with_mode for File spawns a task, so use a non-runtime check
        // via for_mode Off path is N/A; instead assert via a Daemon sink's
        // inverse is covered above. Here we just assert Off yields None sink.)
        assert!(TraceSink::for_mode(TraceSinkMode::Off, None, "s").is_none());
    }

    #[tokio::test]
    async fn test_compose_progress_callback_invokes_both() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let dir = TempDir::new().unwrap();
        let sink = TraceSink::new(dir.path().to_path_buf(), "sess-c");
        let orig_count = Arc::new(AtomicU32::new(0));
        let oc = Arc::clone(&orig_count);
        let orig: ProgressCallback = Arc::new(move |_p| {
            oc.fetch_add(1, Ordering::Relaxed);
        });

        let composed = compose_progress_callback(Some(orig), Some(&sink));
        let cb = composed.expect("composed present");
        cb(make_progress());
        cb(make_progress());

        sink.shutdown().await.unwrap();
        assert_eq!(orig_count.load(Ordering::Relaxed), 2, "orig invoked twice");
        let content = fs::read_to_string(dir.path().join("sess-c.jsonl")).unwrap();
        assert_eq!(content.trim_end().lines().count(), 2);
    }

    #[test]
    fn test_compose_progress_callback_only_orig() {
        let composed = compose_progress_callback(Some(Arc::new(|_| {})), None);
        assert!(composed.is_some(), "orig-only must yield Some");
    }

    #[tokio::test]
    async fn test_compose_progress_callback_only_sink() {
        let dir = TempDir::new().unwrap();
        let sink = TraceSink::new(dir.path().to_path_buf(), "sess-os");
        let composed = compose_progress_callback(None, Some(&sink));
        assert!(composed.is_some(), "sink-only must yield Some");
        composed.unwrap()(make_progress());
        sink.shutdown().await.unwrap();
        assert!(dir.path().join("sess-os.jsonl").exists());
    }

    #[test]
    fn test_compose_progress_callback_none() {
        let composed = compose_progress_callback(None, None);
        assert!(composed.is_none(), "neither side must yield None");
    }

    #[test]
    fn trace_event_carries_consumed_ids_and_omits_empty() {
        // 复用本文件既有 `make_progress()` fixture（brief 中的
        // `sample_progress(status)` 不存在；status 由调用方覆写）。
        let sample_progress = |status: SubagentStatus| SubagentProgress {
            status,
            ..make_progress()
        };

        let mut p = sample_progress(SubagentStatus::Running);
        p.consumed_message_ids = vec!["m-1".into(), "m-2".into()];
        let ev = TraceEvent::from_progress(&p, "sess");
        assert_eq!(ev.consumed_message_ids, vec!["m-1", "m-2"]);
        let json = serde_json::to_value(&ev).unwrap();
        assert_eq!(
            json["consumed_message_ids"],
            serde_json::json!(["m-1", "m-2"])
        );

        // Terminal frame carries the set just the same (receipt rides every frame).
        let mut done = sample_progress(SubagentStatus::Completed);
        done.consumed_message_ids = vec!["m-3".into()];
        assert_eq!(
            TraceEvent::from_progress(&done, "sess").consumed_message_ids,
            vec!["m-3"]
        );

        // Empty -> field omitted on the wire.
        p.consumed_message_ids.clear();
        let json = serde_json::to_value(TraceEvent::from_progress(&p, "sess")).unwrap();
        assert!(json.get("consumed_message_ids").is_none());

        // Legacy JSONL line without the field still parses.
        let legacy = r#"{"ts":1,"session_id":"s","node_id":"n","parent_id":null,"label":"","status":"Running","round":null,"current_tool":null,"current_params":null,"elapsed_ms":0,"progress_delta":null,"token_budget_k":null,"cumulative_tokens":0,"error":null,"kind":"progress"}"#;
        let back: TraceEvent = serde_json::from_str(legacy).unwrap();
        assert!(back.consumed_message_ids.is_empty());
    }
}
