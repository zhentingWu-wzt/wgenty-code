//! Daemon-side agent run loop — session event layer and root tool port.
//!
//! Task 1 scope: the `SessionEvent` envelope, a broadcast hub, and a
//! `DaemonEventSink` that maps runtime events onto the hub so HTTP/SSE
//! handlers (later tasks) can fan them out to web clients.
//!
//! Task 3 scope: [`RootToolPort`], the fully-owned [`ToolPort`] the daemon's
//! root run loop executes tools through (policy → session rules → indefinite
//! bridge escalation → guardian → registry).
//!
//! Task 4 scope: the [`RunRegistry`] (one active run per session) and the
//! `POST /sessions/:id/run` / `POST /sessions/:id/cancel` endpoints that spawn
//! and cancel server-side agent turns.
//!
//! Task 5 scope: the `GET /sessions/:id/events` SSE endpoint (live fan-out
//! from the hub, filtered by session id) and the mid-run persistence bridge
//! that turns [`RuntimeEvent::SaveSession`] into a spawned history save.

use crate::agent::runtime::{EventSink, RuntimeEvent};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// A single event in a daemon-run session, envelope for SSE fan-out.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEvent {
    /// Monotonically increasing sequence number within one session (across
    /// runs), starting at 1 — clients dedup/order by seq on reconnect.
    pub seq: u64,
    pub session_id: String,
    pub run_id: String,
    pub kind: SessionEventKind,
    /// Kind-specific payload (see [`DaemonEventSink::emit`] mapping).
    pub data: serde_json::Value,
}

/// The subset of runtime events worth broadcasting to clients (v1).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionEventKind {
    ContentDelta,
    ReasoningDelta,
    ToolStart,
    ToolResult,
    TurnDone,
    TurnError,
    /// A model/stream failure that the runtime may still retry or recover
    /// from. Unlike TurnError, this never ends client-side turn observation.
    StreamError,
    /// Real-time context occupancy: prompt tokens of the most recent LLM call,
    /// pushed after every API response (and after auto-compaction) so web
    /// clients can render the context bar live during a turn.
    UsageUpdate,
    Save,
    PermissionRequired,
    AskUser,
    SyncLost,
    /// Turn context snapshot for inspector panels: system prompt layers,
    /// recalled memories, new messages, hook reminder, and token usage.
    /// Emitted once per run, after the loop exits and before the final save.
    TurnContext,
    /// Daemon-truth turn phase (v2 of the status contract): published at the
    /// transitions thin clients cannot derive from the other events —
    /// `thinking` (run start / prompt assembly / post-compaction),
    /// `connecting` (LLM stream open or retry, carries `attempt` and
    /// `max_retries`), `preparing_tools`, `compacting`. Clients that derive
    /// phases locally keep their derivation as the fallback (older daemons
    /// never send this); when present it is authoritative.
    PhaseChanged,
    /// Queued-message steering state change: `POST .../queue/:message_id/send`
    /// moved a pending message into the active run's injection buffer, an
    /// injected message was consumed by a round, or an unconsumed message was
    /// restored to the FIFO when the run ended. Payload: `{snapshot}` — the
    /// session's current pending queue (incl. `status` per message), so
    /// clients reconcile their queue view in one event instead of polling.
    QueueUpdate,
    /// `! <command>` bang shell output (daemon-owned persistent shell).
    /// Published **outside** any agent run (`run_id` is empty) via
    /// [`publish_session_event`]. Payload: `{generation, command, chunk,
    /// exit_code, cancelled, cwd_reset}`; `command` is repeated on every
    /// event so a client that missed the first one can still build its
    /// block; `exit_code` is non-null only on the terminal event.
    ShellOutput,
}

/// Broadcast channel over which one daemon run publishes [`SessionEvent`]s.
/// Subscribers use `subscribe()`; lagging receivers see `RecvError::Lagged`.
pub type SessionEventHub = tokio::sync::broadcast::Sender<SessionEvent>;

/// Per-session fixed-capacity replay buffer. Lives only for the daemon
/// process lifetime — after a restart it is empty and `after=` resumes
/// answer `SyncLost` (correctness never depends on the buffer; clients
/// fall back to `GET /sessions/:id`). Capacity comes from
/// `daemon.event_buffer_capacity` (default 1024, aligned with TRACE_HUB).
///
/// The type is `pub` so integration tests can drive `after=` replay through
/// the real HTTP/SSE stack; mutation stays crate-internal (`push` is called
/// only by the dual-write publishers).
pub struct SessionEventBuffer {
    events: VecDeque<SessionEvent>,
    capacity: usize,
}

impl SessionEventBuffer {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            // Cap only the upfront allocation (a huge configured capacity
            // must not pre-allocate megabytes); the stored capacity stays
            // authoritative. Floor at 1: with 0, `push` would never evict
            // and the ring would grow unbounded.
            events: VecDeque::with_capacity(capacity.clamp(1, 4096)),
            capacity: capacity.max(1),
        }
    }

    /// Push an event; evicts the oldest when full. Must be called at the same
    /// point the event is published to the hub so buffer and broadcast agree.
    pub(crate) fn push(&mut self, ev: SessionEvent) {
        if self.events.len() == self.capacity {
            self.events.pop_front();
        }
        self.events.push_back(ev);
    }

    // Read-side accessors: consumed by Task 3's `after=` replay path
    // (`plan_catch_up`) and by tests.
    pub(crate) fn oldest_seq(&self) -> Option<u64> {
        self.events.front().map(|e| e.seq)
    }

    pub(crate) fn latest_seq(&self) -> Option<u64> {
        self.events.back().map(|e| e.seq)
    }

    pub(crate) fn events_after(&self, after: u64) -> impl Iterator<Item = &SessionEvent> {
        self.events.iter().filter(move |e| e.seq > after)
    }
}

/// [`EventSink`] that translates runtime events into [`SessionEvent`]s and
/// broadcasts them on a per-run hub. Connection noise (Connecting,
/// PreparingTools, CompactionStarted, …) is intentionally dropped in v1.
///
/// `next_seq` is the session's shared counter (from
/// [`DaemonState::session_seq_counter`]), not per-sink: seq must stay
/// monotonic across runs of one session for client dedup/resume.
pub struct DaemonEventSink {
    session_id: String,
    run_id: String,
    hub: SessionEventHub,
    next_seq: Arc<AtomicU64>,
    /// Per-session replay buffer (from [`DaemonState::session_buffer`]):
    /// every published event is dual-written here so `after=` resume
    /// (Task 3) can replay what a reconnecting client missed.
    buffer: Arc<std::sync::RwLock<SessionEventBuffer>>,
    /// Set once the terminal TurnDone is published, so the loop's duplicate
    /// StreamDone at turn completion doesn't produce a second TurnDone.
    turn_done_published: AtomicBool,
    /// Mid-run persistence bridge (Task 5); `None` until the run task wires
    /// the live history handle in via [`DaemonEventSink::set_save_bridge`].
    save_bridge: Option<SaveBridge>,
    /// Per-project todo bridge; `None` until the run task wires it in via
    /// [`DaemonEventSink::set_todo_bridge`]. When set, `PlanUpdate` events
    /// update the session's project todo state and broadcast globally.
    todo_bridge: Option<TodoBridge>,
}

/// Handles the todo-update side of [`RuntimeEvent::PlanUpdate`]: the owning
/// project's todo state. `emit` is sync, so the update is always spawned.
struct TodoBridge {
    state: Arc<DaemonState>,
}

/// Handles the persistence side of [`RuntimeEvent::SaveSession`]: the owning
/// project's session store plus the live history handle. `emit` is sync, so
/// the save itself is always spawned, never run inline.
///
/// `save_gen` / `save_lock` implement the stale-overwrite guard: every save
/// (mid-run or turn-end) claims a generation and re-checks it under the write
/// lock, so a task holding an older snapshot can never overwrite a newer one.
struct SaveBridge {
    /// The session store that owns this session (multi-project routing);
    /// captured at run start so an unregistered-project mid-run still saves.
    sessions: MemorySessionManager,
    history: Arc<tokio::sync::Mutex<Vec<ChatMessage>>>,
    compaction_state: Arc<std::sync::Mutex<Option<crate::agent::runtime::CompactionState>>>,
    save_gen: Arc<AtomicU64>,
    save_lock: Arc<tokio::sync::Mutex<()>>,
}

impl DaemonEventSink {
    pub fn new(
        session_id: String,
        run_id: String,
        hub: SessionEventHub,
        next_seq: Arc<AtomicU64>,
        buffer: Arc<std::sync::RwLock<SessionEventBuffer>>,
    ) -> Self {
        Self {
            session_id,
            run_id,
            hub,
            next_seq,
            buffer,
            turn_done_published: AtomicBool::new(false),
            save_bridge: None,
            todo_bridge: None,
        }
    }

    /// Attach the mid-run persistence bridge: subsequent `SaveSession` events
    /// spawn a history snapshot save in addition to broadcasting `Save`.
    /// `save_gen` / `save_lock` are shared with the run task so the turn-end
    /// final save participates in the same generation sequence.
    fn set_save_bridge(
        &mut self,
        sessions: MemorySessionManager,
        history: Arc<tokio::sync::Mutex<Vec<ChatMessage>>>,
        compaction_state: Arc<std::sync::Mutex<Option<crate::agent::runtime::CompactionState>>>,
        save_gen: Arc<AtomicU64>,
        save_lock: Arc<tokio::sync::Mutex<()>>,
    ) {
        self.save_bridge = Some(SaveBridge {
            sessions,
            history,
            compaction_state,
            save_gen,
            save_lock,
        });
    }

    /// Attach the per-project todo bridge: subsequent `PlanUpdate` events
    /// spawn a todo state update + global broadcast routed to the session's
    /// project, so multi-project sessions never cross-contaminate.
    fn set_todo_bridge(&mut self, state: Arc<DaemonState>) {
        self.todo_bridge = Some(TodoBridge { state });
    }

    /// Publish the terminal failure for a run whose execution has already
    /// ended. In-flight StreamErrors remain non-terminal notices.
    fn publish_turn_error(&self, message: impl Into<String>) {
        self.publish_turn_error_with_reason(message, None);
    }

    fn publish_turn_error_with_reason(&self, message: impl Into<String>, reason: Option<&str>) {
        self.publish(
            SessionEventKind::TurnError,
            terminal_error_data(&message.into(), reason),
        );
    }

    fn publish(&self, kind: SessionEventKind, data: serde_json::Value) {
        let event = SessionEvent {
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
            session_id: self.session_id.clone(),
            run_id: self.run_id.clone(),
            kind,
            data,
        };
        // No subscribers is normal (e.g. run without an attached SSE client);
        // broadcast::Sender::send only errors in that case, so ignore it.
        let _ = self.hub.send(event.clone());
        // Dual-write into the replay buffer at the same point, so buffer and
        // broadcast never disagree on which seqs exist (Task 3 replays from
        // here on `after=` resume). std RwLock: single push, never held
        // across `.await`.
        self.buffer
            .write()
            .expect("session buffer lock poisoned")
            .push(event);
    }
}

/// Publish a run-independent [`SessionEvent`] for `session_id`: allocates the
/// next seq from the shared per-session counter, broadcasts on the global
/// hub, and dual-writes into the per-session replay buffer — the same
/// contract as [`DaemonEventSink::publish`], minus the run context
/// (`run_id` is empty). Synchronous: the two locks taken (buffer write,
/// broadcast send) are never held across an `.await`. Used by the bang
/// shell manager (see `daemon::shell`). Returns the published event.
pub(crate) fn publish_session_event(
    state: &crate::daemon::state::DaemonState,
    session_id: &str,
    kind: SessionEventKind,
    data: serde_json::Value,
) -> SessionEvent {
    let seq = state
        .session_seq_counter(session_id)
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let event = SessionEvent {
        seq,
        session_id: session_id.to_string(),
        run_id: String::new(),
        kind,
        data,
    };
    // No subscribers is normal (no client attached); broadcast::Sender::send
    // only errors in that case, so ignore it.
    let _ = state.session_event_hub.send(event.clone());
    state
        .session_buffer(session_id)
        .write()
        .expect("session buffer lock poisoned")
        .push(event.clone());
    event
}

/// Terminal `TurnError` payload. `reason` is present ONLY on the
/// cancellation path (`Some("cancelled")`), so `data.reason == "cancelled"`
/// is a machine-readable marker watchers key on — never the message text.
/// `stop_reason` mirrors the Stop-hook vocabulary (`stop_hook_context`) so the
/// event and the hook agree on how the turn ended. Ordinary failures carry
/// `message` alone: no `reason`, no `stop_reason`.
fn terminal_error_data(message: &str, reason: Option<&str>) -> serde_json::Value {
    let mut data = serde_json::json!({ "message": message });
    if let Some(reason) = reason {
        data["reason"] = serde_json::json!(reason);
        data["stop_reason"] = serde_json::json!(reason);
    }
    data
}

impl EventSink for DaemonEventSink {
    fn emit(&self, event: RuntimeEvent) {
        match event {
            RuntimeEvent::ContentDelta(text) => {
                self.publish(
                    SessionEventKind::ContentDelta,
                    serde_json::json!({ "text": text }),
                );
            }
            RuntimeEvent::ReasoningDelta(text) => {
                self.publish(
                    SessionEventKind::ReasoningDelta,
                    serde_json::json!({ "text": text }),
                );
            }
            RuntimeEvent::ToolStart { name, args } => {
                self.publish(
                    SessionEventKind::ToolStart,
                    serde_json::json!({ "name": name, "args": args }),
                );
            }
            RuntimeEvent::ToolResult {
                name,
                args,
                content,
                metadata,
            } => {
                self.publish(
                    SessionEventKind::ToolResult,
                    serde_json::json!({ "name": name, "args": args, "content": content, "metadata": metadata }),
                );
            }
            RuntimeEvent::StreamDone { finish_reason } => {
                // StreamDone fires at the end of EVERY LLM round (stream.rs forwards the
                // provider's finish_reason inline). A round that ends in tool calls is a
                // round boundary, not turn end: publish TurnDone{tool_calls} so web/desktop
                // clients can split per-round bubbles (their SSE loop treats tool_calls as
                // a boundary, not turn completion). This does NOT consume
                // `turn_done_published` - the terminal round still publishes its TurnDone
                // exactly once. Anthropic `tool_use` is normalized to "tool_calls" in
                // src/api, so this holds across providers.
                tracing::info!(finish_reason = %finish_reason, "StreamDone received");
                if finish_reason == "tool_calls" {
                    tracing::info!("round-boundary: publishing TurnDone(tool_calls)");
                    self.publish(
                        SessionEventKind::TurnDone,
                        serde_json::json!({ "finish_reason": finish_reason }),
                    );
                    return;
                }
                // An empty finish_reason may still be retried, or carry tool
                // calls that the runtime is about to execute. Report the
                // truncation without ending observation; a genuinely empty
                // final response returns from run_agent_loop with an error,
                // which run_session_turn publishes as TurnError.
                if finish_reason.is_empty() {
                    tracing::warn!(
                        "StreamDone with empty finish_reason; publishing retryable StreamError"
                    );
                    self.publish(
                        SessionEventKind::StreamError,
                        serde_json::json!({
                            "message": "Stream ended without a finish reason — the provider likely truncated the response. Please retry.",
                            "terminal": false,
                        }),
                    );
                    return;
                }
                // The loop re-emits StreamDone at turn completion (loop_.rs), so a
                // terminal reason is seen twice; publish TurnDone exactly once per run.
                if self.turn_done_published.swap(true, Ordering::Relaxed) {
                    return;
                }
                tracing::info!(finish_reason = %finish_reason, "turn end: publishing TurnDone");
                self.publish(
                    SessionEventKind::TurnDone,
                    serde_json::json!({ "finish_reason": finish_reason }),
                );
            }
            RuntimeEvent::StreamError(message) => {
                self.publish(
                    SessionEventKind::StreamError,
                    serde_json::json!({ "message": message, "terminal": false }),
                );
            }
            RuntimeEvent::UsageUpdate {
                prompt_tokens,
                cached_tokens,
                session_totals,
            } => {
                self.publish(
                    SessionEventKind::UsageUpdate,
                    serde_json::json!({
                        "prompt_tokens": prompt_tokens,
                        "cached_tokens": cached_tokens,
                        "session_totals": session_totals.map(|t| serde_json::json!({
                            "prompt_tokens": t.prompt_tokens,
                            "cached_tokens": t.cached_tokens,
                            "cache_write_tokens": t.cache_write_tokens,
                        })),
                        "session_usage": serde_json::to_value(
                            crate::usage::session_usage_totals(&self.session_id)
                        ).unwrap_or(serde_json::Value::Null),
                    }),
                );
            }
            RuntimeEvent::SaveSession => {
                self.publish(SessionEventKind::Save, serde_json::json!({}));
                // Mid-run persistence bridge (Task 5): snapshot the live
                // history and persist it in a spawned task — `emit` is sync
                // and must never block the run loop on disk I/O. The
                // generation is claimed here (event order) so a stale task
                // self-skips when a newer save was claimed meanwhile.
                if let Some(bridge) = &self.save_bridge {
                    let gen = claim_save_generation(&bridge.save_gen);
                    let sessions = bridge.sessions.clone();
                    let history = Arc::clone(&bridge.history);
                    let compaction_state = Arc::clone(&bridge.compaction_state);
                    let save_gen = Arc::clone(&bridge.save_gen);
                    let save_lock = Arc::clone(&bridge.save_lock);
                    let session_id = self.session_id.clone();
                    tokio::spawn(async move {
                        let snapshot = history.lock().await.clone();
                        let state = compaction_state
                            .lock()
                            .expect("compaction state lock poisoned")
                            .clone();
                        guarded_save(
                            &sessions,
                            &session_id,
                            &snapshot,
                            state.as_ref(),
                            gen,
                            &save_gen,
                            &save_lock,
                        )
                        .await;
                    });
                }
            }
            RuntimeEvent::PlanUpdate(args) => {
                if let Some(bridge) = &self.todo_bridge {
                    let items = parse_plan_update(&args);
                    let state = Arc::clone(&bridge.state);
                    let session_id = self.session_id.clone();
                    tokio::spawn(async move {
                        state.apply_todos_update(&session_id, items).await;
                    });
                }
            }
            // Daemon-truth turn phases thin clients cannot derive (v2 status
            // contract, SessionEventKind::PhaseChanged): LLM connect/retry,
            // tool prep, compaction start/end.
            RuntimeEvent::Connecting {
                attempt,
                max_retries,
            } => {
                self.publish(
                    SessionEventKind::PhaseChanged,
                    serde_json::json!({
                        "phase": "connecting",
                        "attempt": attempt,
                        "max_retries": max_retries,
                    }),
                );
            }
            RuntimeEvent::PreparingTools => {
                self.publish(
                    SessionEventKind::PhaseChanged,
                    serde_json::json!({ "phase": "preparing_tools" }),
                );
            }
            RuntimeEvent::CompactionStarted => {
                self.publish(
                    SessionEventKind::PhaseChanged,
                    serde_json::json!({ "phase": "compacting" }),
                );
            }
            RuntimeEvent::ContextCompacted {
                summary_chars,
                compressed_len,
            } => {
                // Compaction finished; the loop resumes with the next LLM
                // round. Publishing "thinking" un-sticks a client that
                // entered its compacting state; the compacted payload lets
                // observers surface an inline "context compacted" notice
                // (auto-compaction has no HTTP response to piggyback on).
                self.publish(
                    SessionEventKind::PhaseChanged,
                    serde_json::json!({
                        "phase": "thinking",
                        "compacted": true,
                        "summary_chars": summary_chars,
                        "compressed_len": compressed_len,
                    }),
                );
            }
            // v1: background-task noise and UI-only signals are not broadcast.
            _ => {}
        }
    }
}

// ── RootToolPort (Task 3) ────────────────────────────────────────────────────

use crate::agent::runtime::ports::{InteractionPort, ToolPort, ToolRequest, ToolResponse};
#[cfg(test)]
use crate::agent::SessionId;
use crate::agent::{AgentExecutionContext, ToolContext, ToolInvocationId};
use crate::api::ToolDefinition;
use crate::daemon::state::{DaemonState, MESSAGE_QUEUE_MAX_DEPTH};
use crate::permissions::policy::{PolicyDecision, ToolPermissionPolicy};
use crate::runtime::hooks::HookManager;
use crate::teams::permission_bridge::{PermissionBridge, StructuredApproval};
use crate::tools::executor::validate_tool_call_shared;
use crate::tools::{Tool, ToolRegistry};
use async_trait::async_trait;
use std::collections::HashSet;
use std::path::PathBuf;
use tokio::sync::RwLock;
use uuid::Uuid;

/// Outcome for a policy `Ask` before touching the permission bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskDecision {
    /// Approved session rule or auto-approving root mode: run without asking.
    Execute,
    /// Escalate to the shared permission bridge and wait indefinitely.
    Escalate,
}

/// Run `f` inside `tokio::task::block_in_place` when a multi-threaded runtime
/// is driving this future; call it directly otherwise. `block_in_place`
/// panics on `current_thread` runtimes (e.g. plain `#[tokio::test]`), and a
/// plain call is safe there because the blocking work is short-lived disk I/O.
fn block_if_multi_threaded<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle)
            if matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            ) =>
        {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// Pure Ask-branch decision (mirrors the `/tools/execute` handler ordering).
fn decide_ask(rule_approved: bool, mode_auto: bool) -> AskDecision {
    if rule_approved || mode_auto {
        AskDecision::Execute
    } else {
        AskDecision::Escalate
    }
}

/// Fully-owned [`ToolPort`] for the daemon's root run loop.
///
/// Pipeline (modeled on `GuardingToolPort` + the headless `RegistryToolPort`):
/// policy validation → shared session rules → root-mode auto-approve →
/// indefinite [`PermissionBridge`] escalation → guardian pre-check →
/// registry execution. Unlike `GuardingToolPort` everything here is owned
/// (`Arc<ToolRegistry>`, owned root [`AgentExecutionContext`]) so the port
/// outlives the stack frame that built it.
///
/// The shared `session_rules` handle comes from `DaemonState::tool_executor`,
/// so a rule approved here ("AlwaysAllow") is also visible to `/tools/execute`
/// and subagent ports, and vice versa.
pub struct RootToolPort {
    registry: Arc<ToolRegistry>,
    policy: ToolPermissionPolicy,
    session_rules: Arc<RwLock<HashSet<String>>>,
    bridge: Arc<PermissionBridge>,
    interaction_bridge: Arc<crate::daemon::interaction_bridge::InteractionBridge>,
    permission_modes: crate::permissions::PermissionModeStore,
    agent: AgentExecutionContext,
    /// The session's effective working root (bound worktree > project root >
    /// main working_dir). Injected into every [`ToolContext`] so relative
    /// tool paths resolve there, and used as the permission-policy root so
    /// validation and execution never diverge.
    root: PathBuf,
    /// Per-project checkpoint store (snapshots live under the project the
    /// session belongs to, not the daemon's main project; materializes lazily
    /// on the first file capture).
    checkpoint_store: Arc<crate::tools::CheckpointStore>,
    /// Per-project task routing: `task_management` calls are intercepted and
    /// delegated to the session's project task manager instead of the
    /// registry's global default, mirroring `MemoryRouter` for tasks.
    task_router: Arc<crate::tasks::TaskRouter>,
    session_id: String,
    /// Session event hub: pushes PermissionRequired/AskUser events to SSE
    /// clients so they can prompt without polling pending-permissions.
    hub: SessionEventHub,
    run_id: String,
    next_seq: Arc<AtomicU64>,
    /// Per-session replay buffer (from [`DaemonState::session_buffer`]);
    /// `publish_event` dual-writes into it, same contract as
    /// [`DaemonEventSink::publish`].
    buffer: Arc<std::sync::RwLock<SessionEventBuffer>>,
    /// Late-bound state handle for session-scoped permission resolution
    /// (`DaemonState::effective_permission`: session override > project
    /// store > default). Weak so the port never keeps the daemon alive;
    /// `None` on the test constructor, which falls back to the project store.
    state: Option<std::sync::Weak<DaemonState>>,
    /// Propose-mode approvals shared with the daemon (design D2/D6): the
    /// same `Arc<ProposeApprovalCache>` DaemonState holds, threaded through
    /// like `session_rules` so identical retries skip the bridge.
    propose_cache: Arc<crate::permissions::ProposeApprovalCache>,
    /// Test-only executor override (e.g. carrying a hook manager). Production
    /// execution borrows `DaemonState::tool_executor` via `state` instead.
    #[cfg(test)]
    test_executor: Option<Arc<crate::tools::executor::ToolExecutor>>,
    /// Test-only: overrides `session_permission_entry()` so tests can drive a
    /// specific mode without a `DaemonState` handle.
    #[cfg(test)]
    test_permission_entry: Option<crate::permissions::PermissionModeEntry>,
}

impl RootToolPort {
    /// Build the port for a server-side root run. `root` is the session's
    /// effective working root (see [`DaemonState::effective_session_root`]):
    /// tool path resolution, the permission-policy boundary, and checkpoint
    /// storage all follow it.
    pub fn new(
        state: &Arc<DaemonState>,
        session_id: &str,
        run_id: &str,
        root: PathBuf,
        agent: AgentExecutionContext,
    ) -> Self {
        let checkpoint_store = state.checkpoints_for_project(&root).1;
        Self {
            registry: Arc::clone(&state.tool_registry),
            policy: ToolPermissionPolicy::new(root.clone()),
            session_rules: state.tool_executor.session_rules_handle(),
            bridge: Arc::clone(&state.permission_bridge),
            interaction_bridge: Arc::clone(&state.interaction_bridge),
            agent,
            permission_modes: state.permission_modes.clone(),
            root,
            checkpoint_store,
            task_router: Arc::clone(&state.task_router),
            session_id: session_id.to_string(),
            hub: state.session_event_hub.clone(),
            run_id: run_id.to_string(),
            next_seq: state.session_seq_counter(session_id),
            buffer: state.session_buffer(session_id),
            state: Some(Arc::downgrade(state)),
            propose_cache: Arc::clone(&state.propose_cache),
            #[cfg(test)]
            test_executor: None,
            #[cfg(test)]
            test_permission_entry: None,
        }
    }

    /// Resolve the session's effective permission entry through the session
    /// chain (session override > project store > default). Falls back to the
    /// project-level store when the state handle is gone (test constructor),
    /// preserving pre-session-scoped behavior there.
    async fn session_permission_entry(&self) -> crate::permissions::PermissionModeEntry {
        // Test-only pin: when set, the injected entry wins over the whole
        // chain (production never sets this).
        #[cfg(test)]
        if let Some(entry) = self.test_permission_entry.clone() {
            return entry;
        }
        if let Some(state) = self.state.as_ref().and_then(std::sync::Weak::upgrade) {
            return state.effective_permission(&self.session_id).await;
        }
        self.permission_modes.get(&self.root)
    }

    /// Test-only constructor: a full in-memory `DaemonState` is too heavy, so
    /// tests inject the registry / rules / bridge directly. The policy is
    /// rooted at `workdir` (falls back to the current directory).
    #[cfg(test)]
    fn new_for_test(
        registry: Arc<ToolRegistry>,
        session_rules: Arc<RwLock<HashSet<String>>>,
        bridge: Arc<PermissionBridge>,
        workdir: Option<PathBuf>,
    ) -> Self {
        let policy_root = workdir
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        Self {
            checkpoint_store: registry.checkpoint_store.clone(),
            registry,
            policy: ToolPermissionPolicy::new(policy_root.clone()),
            session_rules,
            bridge,
            interaction_bridge: Arc::new(
                crate::daemon::interaction_bridge::InteractionBridge::new(),
            ),
            permission_modes: crate::permissions::PermissionModeStore::new(),
            agent: AgentExecutionContext::root(SessionId::new("test")),
            root: policy_root.clone(),
            task_router: Arc::new(crate::tasks::TaskRouter::new(
                Arc::new(crate::tasks::TaskManagementTool::new()),
                policy_root,
            )),
            session_id: "test".to_string(),
            hub: tokio::sync::broadcast::channel(16).0,
            run_id: "test".to_string(),
            next_seq: Arc::new(AtomicU64::new(1)),
            buffer: Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16))),
            state: None,
            propose_cache: Arc::new(crate::permissions::ProposeApprovalCache::new()),
            #[cfg(test)]
            test_executor: None,
            #[cfg(test)]
            test_permission_entry: None,
        }
    }

    /// Test-only builder: inject an executor (e.g. one carrying a hook
    /// manager) so `execute` routes through `ToolExecutor` instead of the
    /// direct registry path. Production code never sets this.
    #[cfg(test)]
    fn with_executor_for_test(mut self, exec: Arc<crate::tools::executor::ToolExecutor>) -> Self {
        self.test_executor = Some(exec);
        self
    }

    /// Test-only builder: share a `ProposeApprovalCache` (e.g. the one a
    /// `DaemonState` would hold) so tests can drive the idempotent retry
    /// path. Production passes the cache through `new`.
    #[cfg(test)]
    fn with_propose_cache(mut self, cache: Arc<crate::permissions::ProposeApprovalCache>) -> Self {
        self.propose_cache = cache;
        self
    }

    /// Test-only builder: pin the session permission entry so tests can drive
    /// a specific mode without a `DaemonState` handle (the fallback chain
    /// would otherwise consult the project store rooted at cwd).
    #[cfg(test)]
    fn with_test_permission_entry(
        mut self,
        entry: crate::permissions::PermissionModeEntry,
    ) -> Self {
        self.test_permission_entry = Some(entry);
        self
    }

    fn fail(code: &str, message: impl Into<String>) -> ToolResponse {
        let message = message.into();
        ToolResponse {
            content: serde_json::json!({
                "success": false,
                "error": { "message": message, "code": code }
            })
            .to_string(),
            success: false,
            metadata: None,
        }
    }

    /// Record a pre-execution refusal in the tool-metrics ledger.
    fn record_denial(&self, tool_name: &str, reason: &str) {
        // Denials are attributed to the session's effective root, matching
        // what executed calls record via `ToolContext.workdir`.
        let root = self.root.to_string_lossy().to_string();
        crate::tool_metrics::record_denial(
            tool_name,
            self.session_id.as_str(),
            Some(self.agent.agent_id.as_str()),
            reason,
            0,
            Some(root.as_str()),
        );
    }

    /// Publish a SessionEvent to the hub (permission/ask notifications).
    fn publish_event(&self, kind: SessionEventKind, data: serde_json::Value) {
        let event = SessionEvent {
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
            session_id: self.session_id.clone(),
            run_id: self.run_id.clone(),
            kind,
            data,
        };
        let _ = self.hub.send(event.clone());
        // Dual-write into the replay buffer, same contract as
        // `DaemonEventSink::publish` (buffer and broadcast must agree).
        self.buffer
            .write()
            .expect("session buffer lock poisoned")
            .push(event);
    }

    /// Resolve a policy `Ask`: approved rule / auto-approving mode short-
    /// circuit; otherwise escalate to the bridge and wait indefinitely (the
    /// human decides when to answer). On approval the session rule is
    /// persisted into the shared rule set. `permission` is the caller's
    /// session-scoped permission snapshot (session override > project store),
    /// so auto-approval honors the session's mode, not just the project's.
    /// `args` are the tool arguments of the asking call: Propose asks key
    /// their cache entry off them (design D2).
    async fn resolve_ask(
        &self,
        permission: &crate::permissions::PermissionModeEntry,
        perm: &crate::permissions::policy::PermissionRequest,
        args: &serde_json::Value,
    ) -> Result<(), ToolResponse> {
        let propose_scope = crate::permissions::ProposeScope::new(&self.session_id, &self.root);
        let rule_approved = self.session_rules.read().await.contains(&perm.session_rule);
        let propose_mode = permission.effective_mode == crate::sandbox::EffectiveMode::Propose;
        let propose_ask = crate::permissions::is_propose_rule(&perm.session_rule);
        // Propose (design D2): a cached (identical-call) approval answers the
        // ask without the bridge, at the same short-circuit position as
        // `rule_approved` — the rest of the execution path (guardian / hooks
        // / checkpoint) is untouched. Mode-gated, not rule-gated: the gate
        // downgrades ForceAsk to Bypass on a cache hit, so the ask reaching
        // here is the ordinary policy Ask (e.g. `path:` for a write); the
        // cache answers it, never the bridge.
        let propose_cached = propose_mode
            && self
                .propose_cache
                .contains(&crate::permissions::propose_cache_key_scoped(
                    &propose_scope,
                    &perm.tool_name,
                    args,
                ));
        // Propose auto-approves nothing (`auto_approves(Propose) == false`),
        // so `mode_auto` is gated to non-Propose asks for clarity.
        let mode_auto = !propose_ask && permission.root_mode.auto_approves(&perm.tool_name);
        if decide_ask(rule_approved || propose_cached, mode_auto) == AskDecision::Execute {
            return Ok(());
        }

        let mut approval = StructuredApproval::policy_ask(
            Uuid::new_v4().to_string(),
            self.session_id.clone(),
            perm.tool_name.clone(),
            perm.reason.clone(),
            perm.session_rule.clone(),
        );
        // The root port's `from` IS the session id; stating it explicitly
        // keeps attribution uniform with subagent asks (`from` = agent id,
        // `root_session_id` = owning session) for every consumer.
        approval.root_session_id = Some(self.session_id.clone());
        // Prefer path-shaped session rules as paths for structured consumers.
        if let Some(path) = perm.session_rule.strip_prefix("path:") {
            approval.paths = vec![path.to_string()];
        } else if let Some(cmd) = perm.session_rule.strip_prefix("command:") {
            approval.command = Some(cmd.to_string());
        }
        // Propose rules (`propose:{tool}:{digest}`) carry no argument text, and
        // other modes may have filled nothing: fill command/paths from the
        // actual tool arguments so IM cards and the Needs you inbox show what
        // is being approved instead of a blind "needs approval".
        approval.describe_args(&perm.tool_name, args);
        approval.human_summary = crate::teams::permission_bridge::summarize_approval(&approval);

        // Propose (design D2/D6): remember which cache key this pending ask
        // corresponds to, so the resolve handler (Task 5) can learn the key
        // from the request id without widening the HTTP payload. Registered
        // BEFORE the event is published so no client can resolve between
        // publish and registration.
        let request_id = approval.request_id.clone();
        if propose_ask {
            self.propose_cache.register_request(
                request_id.clone(),
                crate::permissions::propose_cache_key_scoped(&propose_scope, &perm.tool_name, args),
            );
        }
        // Drop guard: forgets the mapping on deny AND on a cancelled (dropped)
        // run-loop future; disarmed on approval below so the resolve handler
        // still takes the key. Inert for non-Propose asks.
        let mut propose_guard = self.propose_cache.guard_request(&request_id, propose_ask);

        // Push the permission request to SSE clients so they can prompt
        // without polling GET /pending-permissions.
        self.publish_event(
            SessionEventKind::PermissionRequired,
            serde_json::json!({
                "request_id": &approval.request_id,
                "tool": &perm.tool_name,
                "reason": &perm.reason,
                "rule": &perm.session_rule,
            }),
        );

        // Fire the Notification hook (CC-compatible `permission_prompt`)
        // asynchronously so permission prompts reaching web/TUI clients also
        // reach hook subscribers without blocking the indefinite waiter.
        if let Some(state) = self.state.as_ref().and_then(std::sync::Weak::upgrade) {
            let mut nctx = HookManager::notification_context(None, Some(&self.session_id));
            nctx.working_directory = self.root.to_string_lossy().to_string();
            nctx.tool_name = Some(perm.tool_name.clone());
            nctx.variables
                .insert("permission".to_string(), perm.reason.clone());
            nctx.variables
                .insert("subtype".to_string(), "permission_prompt".to_string());
            let hm = Arc::clone(&state.hook_manager);
            tokio::spawn(async move {
                hm.fire(
                    &crate::runtime::hooks::HookEvent::Notification,
                    &nctx,
                    None,
                    Some("permission_prompt"),
                )
                .await;
            });
        }

        if !self.bridge.request_indefinite(approval).await {
            // Propose (design D2): the drop guard forgets the request-id →
            // cache-key mapping on deny (and on cancel), so a later answer can
            // never re-learn an approval. The bridge's `WaiterGuard` only
            // removes the bridge's own pending entry, not this side table.
            self.record_denial(&perm.tool_name, "permission_denied");
            return Err(Self::fail(
                "permission_denied",
                format!(
                    "Permission denied for `{}`: {}",
                    perm.tool_name, perm.reason
                ),
            ));
        }

        // Approved: the resolve handler takes ownership of the Propose
        // request-id → cache-key mapping to learn the key, so the guard must
        // not forget it here. Persist the rule so future calls (and
        // /tools/execute, which shares this rule set) skip the prompt. Propose
        // approvals are never rules (design D2/D3 backstop) — the resolve
        // handler is the primary cut; this guards a future client resolving
        // through a different path.
        propose_guard.disarm();
        if !propose_ask {
            self.session_rules
                .write()
                .await
                .insert(perm.session_rule.clone());
        }
        Ok(())
    }

    /// Guardian pre-check, copied from the headless `RegistryToolPort`:
    /// critical-risk shell commands are blocked before execution.
    fn guardian_block(&self, req: &ToolRequest) -> Option<ToolResponse> {
        let cmd = crate::runtime::guardian::shell_text_for_tool(&req.name, &req.arguments)?;
        let risk = crate::runtime::guardian::classify_risk(cmd);
        if risk >= crate::runtime::guardian::RiskLevel::Critical {
            self.record_denial(&req.name, "guardian_blocked");
            let content = format!(
                r#"{{"success":false,"error":"GUARDIAN BLOCK: critical-risk command rejected. {}"}}"#,
                cmd
            );
            return Some(ToolResponse {
                content,
                success: false,
                metadata: None,
            });
        }
        None
    }
}

#[async_trait]
impl ToolPort for RootToolPort {
    async fn execute(&self, req: ToolRequest) -> ToolResponse {
        // Session-scoped permission snapshot for this tool call (session
        // override > project store > default): both the auto-approval
        // decision and the ToolContext effective mode come from the SAME
        // resolution so a mid-call mode switch cannot half-apply.
        let permission = self.session_permission_entry().await;
        // 1. Propose gate (design D1): evaluated BEFORE policy so session
        //    rules / project rules / auto_approves never short-circuit it.
        //    Mode is checked first, so non-Propose sessions are untouched.
        let gate = {
            let propose_scope = crate::permissions::ProposeScope::new(&self.session_id, &self.root);
            let tool = self.registry.get(&req.name);
            let cache_hit =
                self.propose_cache
                    .contains(&crate::permissions::propose_cache_key_scoped(
                        &propose_scope,
                        &req.name,
                        &req.arguments,
                    ));
            crate::permissions::propose_gate(
                permission.effective_mode,
                tool.as_deref(),
                &req.arguments,
                cache_hit,
            )
        };
        let decision = if gate == crate::permissions::ProposeDecision::ForceAsk {
            // ForceAsk skips policy entirely and raises the synthetic
            // `propose:` ask (never `tool:<name>`), so the resolve handler
            // and clients can recognise it (design D1/D2).
            Ok(PolicyDecision::Ask(
                crate::permissions::propose_permission_request(
                    &crate::permissions::ProposeScope::new(&self.session_id, &self.root),
                    &req.name,
                    &req.arguments,
                ),
            ))
        } else {
            let rules = self.session_rules.read().await;
            validate_tool_call_shared(
                &self.registry,
                &self.policy,
                &rules,
                &req.name,
                &req.arguments,
            )
        };
        match decision {
            Ok(PolicyDecision::Allow) => {}
            Ok(PolicyDecision::Ask(perm)) => {
                // 2. Ask → shared rules / session mode / indefinite bridge.
                if let Err(resp) = self.resolve_ask(&permission, &perm, &req.arguments).await {
                    return resp;
                }
            }
            Err(e) => {
                self.record_denial(&req.name, e.code.as_deref().unwrap_or("policy_error"));
                return Self::fail(e.code.as_deref().unwrap_or("policy_error"), e.message);
            }
        }

        // 3. Guardian pre-check for shell tools.
        if let Some(resp) = self.guardian_block(&req) {
            return resp;
        }

        // 3b. Per-project task routing: delegate `task_management` to the
        // session's project task manager instead of the registry's global
        // default, so multi-project sessions never cross-contaminate.
        if req.name == "task_management" {
            let task_mgr = self.task_router.for_project(&self.root).await;
            match task_mgr.execute(req.arguments.clone()).await {
                Ok(output) => {
                    return ToolResponse {
                        content: output.content,
                        success: true,
                        metadata: None,
                    }
                }
                Err(e) => {
                    return Self::fail(e.code.as_deref().unwrap_or("task_error"), e.message);
                }
            }
        }

        // 4. Tool execution with the session's effective root as workdir.
        //
        // Execution order (REQ-HEA-005): policy → guardian → task_management
        // routing → PreToolUse hooks → registry execution → PostToolUse hooks.
        // Guardian runs BEFORE PreToolUse so critical-risk commands are
        // rejected without paying hook overhead.
        //
        // Intentional divergence: the `task_management` branch above returns
        // early and never fires Pre/PostToolUse hooks — task_management is
        // delegated to the session's project task manager, not the registry,
        // so there is no hook seam to fire.
        //
        // Routing: when a `ToolExecutor` is available (production: borrowed
        // from `DaemonState` via the weak `state` handle; tests: injected via
        // `with_executor_for_test`) the call goes through
        // `ToolExecutor::execute_with_hooks_raw` so PreToolUse can block and
        // PostToolUse observes the call. When `state` is `None` (the test
        // constructor without an injected executor) we fall back to the
        // direct registry call, preserving pre-hook behavior.
        let inv_id = req
            .invocation_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let effective_mode = permission.effective_mode;
        let tool_context = ToolContext {
            agent: &self.agent,
            invocation_id: ToolInvocationId::new(inv_id.clone()),
            origin_turn_id: req.turn_id.as_deref(),
            workdir: Some(self.root.as_path()),
            effective_mode,
            checkpoint: Some(self.checkpoint_store.as_ref()),
        };
        // Hold the upgraded `Arc<DaemonState>` for the whole match so the
        // borrow of its `tool_executor` stays valid across the await.
        let upgraded_state = self.state.as_ref().and_then(std::sync::Weak::upgrade);
        #[cfg(test)]
        let exec_ref = self
            .test_executor
            .as_ref()
            .map(Arc::as_ref)
            .or(upgraded_state.as_ref().map(|s| &s.tool_executor));
        #[cfg(not(test))]
        let exec_ref = upgraded_state.as_ref().map(|s| &s.tool_executor);
        let exec_result = match exec_ref {
            Some(exec) => {
                exec.execute_with_hooks_raw(
                    &tool_context,
                    &inv_id,
                    &req.name,
                    req.arguments.clone(),
                )
                .await
            }
            None => {
                self.registry
                    .execute_with_context(&tool_context, &req.name, req.arguments)
                    .await
            }
        };
        match exec_result {
            Ok(output) => ToolResponse {
                content: output.content,
                success: true,
                metadata: Some(serde_json::to_value(output.metadata).unwrap_or_default()),
            },
            Err(e) => Self::fail(
                // `Self::fail` does NOT add an `Error:` prefix (it embeds the
                // message verbatim in the JSON payload), so the prefix is
                // added here to match the pre-change bare-string content
                // (`format!("Error: {}", e.message)`).
                e.code.as_deref().unwrap_or("tool_error"),
                format!("Error: {}", e.message),
            ),
        }
    }

    fn definitions(&self) -> Vec<ToolDefinition> {
        self.registry
            .list()
            .into_iter()
            .map(|t| ToolDefinition::new(t.name(), t.description(), t.input_schema()))
            .collect()
    }
}

#[async_trait]
impl InteractionPort for RootToolPort {
    /// Route `ask_user_question` through the InteractionBridge: mint a payload
    /// from the tool args, block until a frontend resolves it, return the
    /// answer string. The loop dispatches here (not ToolPort::execute) for
    /// interaction-class tools (loop_.rs dispatch_ask).
    async fn ask_user_question(&self, args: &serde_json::Value) -> String {
        let payload =
            crate::daemon::interaction_bridge::QuestionPayload::from_args(args, &self.session_id);
        self.publish_event(
            SessionEventKind::AskUser,
            serde_json::json!({
                "request_id": &payload.request_id,
                "question": &payload.question,
                "options": &payload.options,
                "multi_select": payload.multi_select,
            }),
        );
        // Fire the Notification hook (CC-compatible `idle_prompt`)
        // asynchronously so the question also reaches hook subscribers
        // without blocking the interaction waiter.
        if let Some(state) = self.state.as_ref().and_then(std::sync::Weak::upgrade) {
            let mut nctx = HookManager::notification_context(None, Some(&self.session_id));
            nctx.working_directory = self.root.to_string_lossy().to_string();
            nctx.tool_input = Some(serde_json::Value::String(payload.question.clone()));
            nctx.variables
                .insert("subtype".to_string(), "idle_prompt".to_string());
            let hm = Arc::clone(&state.hook_manager);
            tokio::spawn(async move {
                hm.fire(
                    &crate::runtime::hooks::HookEvent::Notification,
                    &nctx,
                    None,
                    Some("idle_prompt"),
                )
                .await;
            });
        }
        self.interaction_bridge.request(payload).await
    }
}

// ── Run registry + run/cancel endpoints (Task 4) ─────────────────────────────

use crate::agent::runtime::{
    assemble_post_compaction_history, estimate_prompt_tokens, run_agent_loop, split_for_compaction,
    ApiCompactor, ApiLlmPort, CompactionState, Compactor, LoopHooks, LoopTurnState,
    MutexHistoryStore, RunLoopArgs, RuntimeConfig, RuntimeError, StreamStyle,
    COMPACTION_STATE_VERSION,
};
use crate::api::{ApiClient, ChatMessage};
use crate::context::memory_session::SessionMessage;
use crate::context::MemorySessionManager;
use crate::prompts::PromptContext;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::sse::{Event, KeepAlive, Sse},
    response::IntoResponse,
    Json,
};
use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Instant;
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;

/// One active server-side run for a session (v1: at most one per session).
pub struct SessionRun {
    pub run_id: String,
    pub cancel: CancellationToken,
    pub started_at: std::time::Instant,
}

/// Per-session claim registry enforcing one active run per session.
///
/// std RwLock: critical sections are single HashMap ops, never held across
/// `.await` (same rationale as `SessionWorkdirs` in state.rs).
#[derive(Clone, Default)]
pub struct RunRegistry {
    inner: Arc<std::sync::RwLock<HashMap<String, SessionRun>>>,
}

impl RunRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim the session for `run`. Err(409) when a run is already active.
    pub fn claim(&self, session_id: &str, run: SessionRun) -> Result<(), (StatusCode, String)> {
        let mut runs = self.inner.write().expect("session_runs lock poisoned");
        if runs.contains_key(session_id) {
            return Err((
                StatusCode::CONFLICT,
                format!("session {session_id} already has an active run"),
            ));
        }
        runs.insert(session_id.to_string(), run);
        Ok(())
    }

    /// Release the claim — only when the caller still owns it (run_id match),
    /// so a stale task can never release a newer run's claim.
    pub fn finish(&self, session_id: &str, run_id: &str) {
        let mut runs = self.inner.write().expect("session_runs lock poisoned");
        if runs.get(session_id).is_some_and(|r| r.run_id == run_id) {
            if let Some(run) = runs.remove(session_id) {
                tracing::debug!(
                    session_id,
                    run_id,
                    elapsed_ms = run.started_at.elapsed().as_millis(),
                    "session run finished"
                );
            }
        }
    }

    /// Atomically replace the finishing owner's claim with a continuation.
    /// A stale completion can never replace a newer run.
    fn handoff(
        &self,
        session_id: &str,
        finished_run_id: &str,
        next: SessionRun,
    ) -> Result<(), SessionRun> {
        let mut runs = self.inner.write().expect("session_runs lock poisoned");
        if runs
            .get(session_id)
            .is_some_and(|run| run.run_id == finished_run_id)
        {
            runs.insert(session_id.to_string(), next);
            Ok(())
        } else {
            Err(next)
        }
    }

    /// Signal cancellation. The claim itself is released or handed off by the
    /// scheduler after the run task's final save, so that save always wins
    /// over a new run. Returns false when no run is active.
    pub fn cancel(&self, session_id: &str) -> bool {
        let runs = self.inner.read().expect("session_runs lock poisoned");
        match runs.get(session_id) {
            Some(run) => {
                run.cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// Whether a run currently holds the session's claim.
    pub fn is_active(&self, session_id: &str) -> bool {
        self.inner
            .read()
            .expect("session_runs lock poisoned")
            .contains_key(session_id)
    }

    /// The active run's id, if any (GET /sessions/:id/run exposes it so
    /// clients can reconcile after a `sync_lost` event-window eviction).
    pub fn active_run_id(&self, session_id: &str) -> Option<String> {
        self.inner
            .read()
            .expect("session_runs lock poisoned")
            .get(session_id)
            .map(|run| run.run_id.clone())
    }
}

/// Serialized inputs to the daemon-owned continuation scheduler.
#[derive(Debug)]
pub(crate) enum BackgroundSchedulerEvent {
    ResultReady {
        session_id: String,
    },
    RunFinished {
        session_id: String,
        run_id: String,
        final_save_succeeded: bool,
    },
    /// A task group transitioned to all-results-recorded (pinged by the
    /// coordinator). Hints only — readiness is re-verified by claiming.
    TaskGroupReady {
        session_id: String,
    },
}

impl BackgroundSchedulerEvent {
    fn session_id(&self) -> &str {
        match self {
            Self::ResultReady { session_id }
            | Self::RunFinished { session_id, .. }
            | Self::TaskGroupReady { session_id } => session_id,
        }
    }
}

struct BackgroundContinuation {
    session_id: String,
    run_id: String,
    cancel: CancellationToken,
    message: String,
    plan_mode: bool,
}

/// Completes the session's run claim on drop. With a live scheduler it queues
/// `RunFinished` together with the final-persistence outcome; only a successful
/// save permits an atomic handoff to pending background results. Without a
/// scheduler it releases directly through [`RunRegistry::finish`]. Every exit
/// path — normal return, error, cancel, and panic/unwind — therefore avoids
/// leaking the claim, and the run-id ownership check prevents a stale guard
/// from releasing or replacing a newer run.
struct RunClaimGuard {
    registry: RunRegistry,
    session_id: String,
    run_id: String,
    completion_tx: Option<mpsc::UnboundedSender<BackgroundSchedulerEvent>>,
    final_save_succeeded: bool,
}

impl Drop for RunClaimGuard {
    fn drop(&mut self) {
        if self.completion_tx.as_ref().is_some_and(|tx| {
            tx.send(BackgroundSchedulerEvent::RunFinished {
                session_id: self.session_id.clone(),
                run_id: self.run_id.clone(),
                final_save_succeeded: self.final_save_succeeded,
            })
            .is_ok()
        }) {
            return;
        }
        self.registry.finish(&self.session_id, &self.run_id);
    }
}

async fn run_under_claim<F>(mut claim: RunClaimGuard, turn: F)
where
    F: std::future::Future<Output = bool>,
{
    claim.final_save_succeeded = turn.await;
}

/// Round-boundary inbox injecting "send now" (steered) queued messages into
/// the ACTIVE run. Wired into `run_session_turn`'s `LoopHooks.inbox`; drains
/// the session's steer buffer and wraps each message as a user-role
/// `ChatMessage` the model sees as the user steering the current turn.
///
/// Robustness: any message left in the buffer when the turn ends is restored
/// to the FIFO head by `run_session_turn`'s exit path — a message can be
/// steered while a run is merely claimed-but-starting and still never lost.
struct SteerInbox {
    state: Arc<DaemonState>,
    session_id: String,
}

#[async_trait::async_trait]
impl crate::agent::runtime::ports::InboxPort for SteerInbox {
    async fn drain(&self) -> Vec<crate::api::ChatMessage> {
        let steered = match self.state.take_steered_messages(&self.session_id).await {
            messages if messages.is_empty() => return Vec::new(),
            messages => messages,
        };
        let mut injected = Vec::with_capacity(steered.len());
        for message in &steered {
            tracing::info!(
                session_id = %self.session_id,
                message_id = %message.message_id,
                "steered queued message injected into active run"
            );
            injected.push(crate::api::ChatMessage::user(
                crate::agent::runtime::wrap_steered_user_message(&message.message),
            ));
        }
        injected
    }
}

fn structured_background_continuation(
    results: &[crate::tools::execution::background::BackgroundResult],
) -> String {
    serde_json::json!({
        "type": "background_task_results",
        "results": results,
    })
    .to_string()
}

/// User message carrying a claimed task-group delivery into a synthesis turn.
/// Mirrors the TUI's `process_continuation` format so the model sees the same
/// contract regardless of which client (or the daemon) initiated the turn.
fn structured_task_group_continuation(results: &[crate::agent::ChildResult]) -> String {
    let batch = serde_json::to_string(results)
        .unwrap_or_else(|e| format!("{{\"serialize_error\":\"{e}\"}}"));
    format!(
        "<child-results>\n{batch}\n</child-results>\n\n\
         A background subagent group completed. Synthesize these results into your current \
         work and continue; do not repeat the subagent's steps.\n\n\
         Continue from the delivered subagent results."
    )
}

/// Try to turn one ready root task group into a daemon-owned synthesis run.
/// This is the server-side counterpart of the TUI's `poll_ready_task_groups`:
/// without it, a completed subagent group strands in the coordinator whenever
/// no polling client (TUI) is attached — e.g. web sessions.
///
/// Returns `None` (leaving the group ready for a later attempt) when the
/// session is busy, blocked by a failed-save barrier, or has no ready group.
async fn prepare_task_group_continuation(
    state: &Arc<DaemonState>,
    session_id: &str,
) -> Option<BackgroundContinuation> {
    // Same durability barrier as background-result continuations: a failed
    // final save must be retried by an explicit run before any synthesized
    // history is layered on top.
    if state.background_continuation_is_blocked(session_id).await {
        return None;
    }
    state.resolve_session(session_id).await.as_ref()?;

    // Serialize with user-driven runs: if a turn is active the group stays
    // ready and is re-attempted from the `RunFinished` re-check.
    let run_id = Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    let next_run = SessionRun {
        run_id: run_id.clone(),
        cancel: cancel.clone(),
        started_at: Instant::now(),
    };
    if state.session_runs.claim(session_id, next_run).is_err() {
        return None;
    }

    let root = match state.root_context(session_id).await {
        Ok(root) => root,
        Err(error) => {
            tracing::warn!(%session_id, %error, "task-group continuation: no root context");
            state.session_runs.finish(session_id, &run_id);
            return None;
        }
    };
    let generation = state.coordinator.current_generation(&root.session_id).await;
    let delivery = match state
        .coordinator
        .claim_ready_root_group(&root, generation)
        .await
    {
        Ok(delivery) => delivery,
        Err(error) => {
            tracing::warn!(%session_id, %error, "task-group continuation: claim failed");
            state.session_runs.finish(session_id, &run_id);
            return None;
        }
    };
    let Some(delivery) = delivery else {
        state.session_runs.finish(session_id, &run_id);
        return None;
    };

    // Mirror the client-driven claim endpoint's broadcast so listening UIs
    // refresh their subagent panels regardless of who claimed.
    let project = state.effective_session_root(session_id).await;
    state.broadcast_global(
        crate::daemon::global_events::GlobalEventKind::TaskGroupResult,
        serde_json::json!({
            "task_group_id": delivery.group_id.as_str(),
            "session_id": session_id,
            "generation": delivery.generation,
            "project": project,
            "result_count": delivery.results.len(),
            "statuses": delivery.results.iter().map(|r| r.status).collect::<Vec<_>>(),
        }),
    );

    tracing::info!(
        %session_id,
        group_id = %delivery.group_id.as_str(),
        results = delivery.results.len(),
        "daemon claimed ready task group; spawning synthesis continuation"
    );
    Some(BackgroundContinuation {
        session_id: session_id.to_string(),
        run_id,
        cancel,
        message: structured_task_group_continuation(&delivery.results),
        plan_mode: false,
    })
}

/// Prepare one scheduler event. Results move to a recoverable claim here and
/// are acknowledged only after `run_session_turn` persists its start message.
/// `RunFinished` is emitted after the turn returns, so normal handoff still
/// occurs only after final save; an unacknowledged claim is requeued first.
async fn prepare_background_continuation(
    state: &Arc<DaemonState>,
    event: BackgroundSchedulerEvent,
) -> Option<BackgroundContinuation> {
    let (session_id, finished_run) = match event {
        BackgroundSchedulerEvent::ResultReady { session_id } => (session_id, None),
        BackgroundSchedulerEvent::RunFinished {
            session_id,
            run_id,
            final_save_succeeded,
        } => (session_id, Some((run_id, final_save_succeeded))),
        // The scheduler loop routes this variant to
        // `prepare_task_group_continuation` instead; handled here only for
        // exhaustiveness.
        BackgroundSchedulerEvent::TaskGroupReady { session_id } => (session_id, None),
    };

    // A run that exited before acknowledging its start-save never consumed
    // the claim. Put that batch back ahead of newer pending results before
    // deciding whether to hand off the registry claim.
    if let Some((run_id, _)) = finished_run.as_ref() {
        state
            .requeue_background_result_claim(&session_id, run_id.as_str())
            .await;
    }

    // A failed final save is not a successful completion seam. Release only
    // the matching failed owner, leave all pending/requeued results intact,
    // and block result-ready events until an explicit retry establishes newly
    // durable history. A successful completion clears that retry barrier.
    if let Some((run_id, false)) = finished_run.as_ref() {
        state.block_background_continuation(&session_id).await;
        state.session_runs.finish(&session_id, run_id);
        return None;
    }
    if finished_run.is_some() {
        state.allow_background_continuation(&session_id).await;
    } else if state.background_continuation_is_blocked(&session_id).await {
        return None;
    }
    let finished_run_id = finished_run.map(|(run_id, _)| run_id);

    // A forged/stale session id is retained for legacy recovery but cannot
    // acquire a run claim or consume model history.
    if state.resolve_session(&session_id).await.is_none() {
        if let Some(run_id) = finished_run_id {
            state.session_runs.finish(&session_id, &run_id);
        }
        return None;
    }

    if !state.has_pending_background_results(&session_id).await {
        if let Some(run_id) = finished_run_id {
            state.session_runs.finish(&session_id, &run_id);
        }
        return None;
    }

    let run_id = Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    let next_run = SessionRun {
        run_id: run_id.clone(),
        cancel: cancel.clone(),
        started_at: Instant::now(),
    };
    let claimed = match finished_run_id {
        Some(finished_run_id) => state
            .session_runs
            .handoff(&session_id, &finished_run_id, next_run)
            .is_ok(),
        None => state.session_runs.claim(&session_id, next_run).is_ok(),
    };
    if !claimed {
        return None;
    }

    let results = state
        .claim_background_results_for_session(&session_id, &run_id)
        .await;
    if results.is_empty() {
        state.session_runs.finish(&session_id, &run_id);
        return None;
    }
    Some(BackgroundContinuation {
        session_id,
        run_id,
        cancel,
        message: structured_background_continuation(&results),
        plan_mode: false,
    })
}

/// Start the session's next queued user message (submitted while the run slot
/// was busy) as a daemon-owned turn. Last priority: only reached when a
/// finished run leaves no pending background results and no ready task group,
/// so old-turn continuations always settle before a queued new turn starts.
///
/// The failed-save barrier applies equally here — queued messages must not
/// layer new history on top of an unpersisted run; an explicit run (which
/// re-persists) clears the barrier.
async fn prepare_message_continuation(
    state: &Arc<DaemonState>,
    session_id: &str,
) -> Option<BackgroundContinuation> {
    if state.background_continuation_is_blocked(session_id).await {
        return None;
    }
    state.resolve_session(session_id).await.as_ref()?;
    // Peek the head's pre-minted run id BEFORE claiming the run slot: the
    // slot must be claimed under the same id POST /run already returned to
    // the submitting client, so its event subscription lines up.
    let run_id = state.queued_head_run_id(session_id).await?;
    let cancel = CancellationToken::new();
    let next_run = SessionRun {
        run_id: run_id.clone(),
        cancel: cancel.clone(),
        started_at: Instant::now(),
    };
    // Plain claim: every earlier path that returned None either finished the
    // previous owner's registry claim or never owned it. A lost race simply
    // fails here and the queue waits for the next RunFinished.
    state.session_runs.claim(session_id, next_run).ok()?;

    let queued = match state.claim_queued_message(session_id, &run_id).await {
        Some(queued) => queued,
        None => {
            state.session_runs.finish(session_id, &run_id);
            return None;
        }
    };
    let remaining = state.message_queue_depth(session_id).await;
    tracing::debug!(
        session_id,
        run_id = %run_id,
        message_id = %queued.message_id,
        remaining,
        "scheduler starting queued user message"
    );
    Some(BackgroundContinuation {
        session_id: session_id.to_string(),
        run_id,
        cancel,
        message: queued.message,
        plan_mode: queued.plan_mode,
    })
}

fn spawn_claimed_session_turn(
    state: Arc<DaemonState>,
    session_id: String,
    run_id: String,
    message: String,
    plan_mode: bool,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let claim = RunClaimGuard {
            registry: state.session_runs.clone(),
            session_id: session_id.clone(),
            run_id: run_id.clone(),
            completion_tx: state.background_scheduler_sender(),
            final_save_succeeded: false,
        };
        run_under_claim(
            claim,
            run_session_turn(&state, &session_id, &run_id, message, plan_mode, cancel),
        )
        .await;
    });
}

pub(crate) fn spawn_background_continuation_scheduler(
    state: std::sync::Weak<DaemonState>,
    mut events: mpsc::UnboundedReceiver<BackgroundSchedulerEvent>,
) {
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let Some(state) = state.upgrade() else {
                break;
            };
            let session_id = event.session_id().to_string();
            let continuation = match event {
                BackgroundSchedulerEvent::TaskGroupReady { .. } => {
                    // An idle session may also hold queued user messages:
                    // drain them whenever the group was not ready (or the
                    // claim was lost to a user run).
                    match prepare_task_group_continuation(&state, &session_id).await {
                        Some(continuation) => Some(continuation),
                        None => prepare_message_continuation(&state, &session_id).await,
                    }
                }
                event => match prepare_background_continuation(&state, event).await {
                    Some(continuation) => Some(continuation),
                    // No background-result continuation happened (nothing
                    // pending, blocked, or the claim moved on). The session may
                    // be idle now with a ready task group waiting — e.g. the
                    // group completed while this run was still active. Last,
                    // drain any user message queued while the run was active.
                    None => match prepare_task_group_continuation(&state, &session_id).await {
                        Some(continuation) => Some(continuation),
                        None => prepare_message_continuation(&state, &session_id).await,
                    },
                },
            };
            if let Some(continuation) = continuation {
                spawn_claimed_session_turn(
                    state,
                    continuation.session_id,
                    continuation.run_id,
                    continuation.message,
                    continuation.plan_mode,
                    continuation.cancel,
                );
            }
        }
    });
}

#[derive(Debug, Deserialize)]
pub struct RunRequest {
    pub message: String,
    /// Forward the frontend's Plan mode so the server-side loop omits tool
    /// definitions and runs the planner (mirrors `RuntimeConfig::plan_mode`).
    /// Absent (e.g. the web client has no plan toggle) defaults to `false`.
    #[serde(default)]
    pub plan_mode: bool,
    /// When a run is already active: `true` (default) parks the message in
    /// the session's FIFO queue — the scheduler starts it after the current
    /// run settles (pending background results and ready task groups first).
    /// `false` preserves the legacy immediate-409 contract.
    #[serde(default = "queue_default_true")]
    pub queue: bool,
}

const fn queue_default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct RunResponse {
    /// Always set — minted at POST time. A queued turn keeps this exact id
    /// when the scheduler starts it, so clients can subscribe and filter on
    /// it right away. (Historically an empty string was returned for queued
    /// turns; clients were expected to adopt the id from the first event.)
    pub run_id: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
    /// 1-based queue position, present only when queued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<usize>,
    /// Queue message id, present only when queued: the handle for
    /// `POST .../queue/:message_id/send` ("send now" steering) and
    /// `DELETE .../queue/:message_id` (retract).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Present only on subagent-retry responses: `true` when the retry
    /// carried the failed attempt's conversation context (progress summary),
    /// `false` when it degraded to a clean re-dispatch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resumed: Option<bool>,
}

/// Builds the user-turn message injected into the session when the user hits
/// "retry" on a failed subagent in the UI. The parent agent owns all child
/// spawning (coordinator contract), so retry is mediated: the message carries
/// the original task prompt verbatim and asks the parent to re-dispatch it via
/// the `task` tool. Extracted as a pure function for unit testing.
fn build_subagent_retry_message(
    transcript: &crate::transcript::SubagentTranscript,
    progress_summary: Option<&str>,
) -> String {
    let label = transcript.label.trim();
    let prompt = transcript.user_prompt.trim();
    let has_summary = progress_summary
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let context_block = if has_summary {
        format!(
            "\n\n<previous-attempt>\nThe failed attempt's conversation history was \
             compressed into the progress summary below. Pass this summary to the \
             new subagent as part of its task prompt so it resumes from this \
             progress instead of starting over:\n\n{}\n</previous-attempt>",
            progress_summary.unwrap_or_default().trim()
        )
    } else {
        String::new()
    };
    let resume_directive = if has_summary {
        "Re-dispatch the same task now via the task tool, using the same subagent \
         type and parameters as the original dispatch, and include the \
         <previous-attempt> summary in the new subagent's prompt so it continues \
         from where the failed attempt left off instead of redoing completed work."
    } else {
        "Re-dispatch the same task now via the task tool, using the same \
         subagent type and parameters as the original dispatch."
    };
    format!(
        "The user pressed \"Retry\" in the subagent panel for a delegated subagent \
         (\"{label}\") that failed. {resume_directive} \
         Original task prompt, verbatim:\n\n<prompt>\n{prompt}\n</prompt>{context_block}\n\n\
         If the task is no longer applicable, reply briefly instead of re-dispatching."
    )
}

/// Compresses a failed subagent's full conversation history into a structured
/// progress summary for context-carrying retry. Pure function over
/// `ChatMessage`s so the compression policy is unit-testable without a live
/// subagent.
///
/// Design: the summary preserves what the next attempt actually needs to avoid
/// redoing work — the sequence of tool calls (with key params), the
/// subagent's own reasoning/conclusion text, and tool outcome verdicts —
/// while dropping bulky verbatim tool-result bodies (file contents etc.),
/// which the new subagent can re-fetch from disk if still needed. Per-item
/// budgets keep the summary bounded for long histories.
fn summarize_subagent_messages(
    messages: &[crate::api::types::ChatMessage],
    max_items: usize,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut tool_index = 0usize;
    for msg in messages {
        match msg.role.as_str() {
            "assistant" => {
                // Assistant reasoning text (the subagent's own conclusions).
                if let Some(content) = msg.content.as_deref().map(str::trim) {
                    if !content.is_empty() {
                        lines.push(format!("- thought: {}", truncate_chars(content, 400)));
                    }
                }
                // Tool calls the subagent issued.
                if let Some(calls) = msg.tool_calls.as_ref() {
                    for call in calls {
                        tool_index += 1;
                        let args_summary =
                            summarize_tool_args(&call.function.name, &call.function.arguments);
                        lines.push(format!(
                            "- tool #{}: {}({})",
                            tool_index, call.function.name, args_summary
                        ));
                    }
                }
            }
            "tool" => {
                // Tool outcome: keep a short excerpt, drop the bulky body.
                let body = msg.content.as_deref().unwrap_or("").trim();
                if !body.is_empty() {
                    lines.push(format!("  result: {}", truncate_chars(body, 200)));
                }
            }
            _ => {}
        }
        if lines.len() >= max_items {
            lines.truncate(max_items);
            lines.push("… (history truncated)".to_string());
            break;
        }
    }
    if lines.is_empty() {
        return "(no recorded progress)".to_string();
    }
    lines.join("\n")
}

/// One-line argument digest for a tool call in the summary (e.g. key paths or
/// command names), keeping the line scannable.
fn summarize_tool_args(tool_name: &str, arguments_json: &str) -> String {
    let parsed: Option<serde_json::Value> = serde_json::from_str(arguments_json).ok();
    let Some(v) = parsed else {
        return truncate_chars(arguments_json.trim(), 120);
    };
    let keys: &[&str] = match tool_name {
        "file_read" | "file_write" | "file_edit" | "apply_patch" => &["path", "workdir"],
        "grep" | "search" => &["pattern", "path"],
        "run_shell_command" | "start_shell_session" | "background" => &["command"],
        "codegraph_explore" | "codegraph_node" => &["query", "symbol"],
        "task" => &["description"],
        _ => &[
            "path",
            "pattern",
            "command",
            "query",
            "symbol",
            "description",
        ],
    };
    let parts: Vec<String> = keys
        .iter()
        .filter_map(|k| v.get(*k).and_then(|val| val.as_str()))
        .map(|s| truncate_chars(s, 100))
        .collect();
    if parts.is_empty() {
        return "(no key args)".to_string();
    }
    parts.join(", ")
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max).collect();
    format!("{}…", truncated.trim_end())
}

/// POST /api/v1/sessions/:id/subagents/:node_id/retry — re-dispatch a failed
/// subagent. Parent-mediated: the endpoint validates the transcript is a
/// retryable failure, then injects a retry instruction as a session turn using
/// the same claim-or-queue machinery as `POST /sessions/:id/run`. The parent
/// agent re-invokes the `task` tool itself; the daemon never spawns children
/// behind its back. 404 unknown session/transcript, 409 non-failed status,
/// 202 with `RunResponse` on success (`queued: true` when a run is active).
pub(crate) async fn post_subagent_retry(
    State(state): State<Arc<DaemonState>>,
    Path((id, node_id)): Path<(String, String)>,
) -> Result<(StatusCode, Json<RunResponse>), (StatusCode, String)> {
    if state.resolve_session(&id).await.is_none() {
        return Err((StatusCode::NOT_FOUND, format!("no such session: {id}")));
    }
    let Some(store) = state.transcript_store.as_ref() else {
        return Err((
            StatusCode::NOT_FOUND,
            "subagent transcripts are not available".to_string(),
        ));
    };
    let transcript = store.get_by_id(&node_id).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("transcript store error: {e}"),
        )
    })?;
    let Some(transcript) = transcript else {
        return Err((
            StatusCode::NOT_FOUND,
            format!("no subagent transcript for node {node_id}"),
        ));
    };
    if transcript.status != crate::transcript::TranscriptStatus::Failed {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "subagent {node_id} is {} — only failed subagents can be retried",
                transcript.status
            ),
        ));
    }

    // Context-carrying retry: pull the failed subagent's full conversation
    // from the in-memory progress store (the observer captured it up to the
    // failing round) and compress it into a progress summary. When the store
    // has no messages (daemon restarted, or the failure was so early nothing
    // was emitted), the summary is absent and retry degrades to a clean
    // re-dispatch with just the original prompt.
    let progress_summary = {
        let store = state.subagent_progress.read().await;
        store
            .get(id.as_str())
            .and_then(|nodes| nodes.get(node_id.as_str()))
            .filter(|p| !p.messages.is_empty())
            .map(|p| summarize_subagent_messages(&p.messages, 120))
    };
    let resumed = progress_summary.is_some();
    tracing::info!(
        session_id = %id,
        node_id = %node_id,
        resumed,
        summary_chars = progress_summary.as_ref().map(|s| s.len()).unwrap_or(0),
        "subagent retry: context-carrying resume"
    );

    let message = build_subagent_retry_message(&transcript, progress_summary.as_deref());
    let run_id = Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    let run = SessionRun {
        run_id: run_id.clone(),
        cancel: cancel.clone(),
        started_at: Instant::now(),
    };
    if state.session_runs.claim(&id, run).is_err() {
        let queued = state
            .enqueue_message(&id, message, false)
            .await
            .map_err(|_| {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("session {id} message queue full (max {MESSAGE_QUEUE_MAX_DEPTH})"),
                )
            })?;
        let depth = state.message_queue_depth(&id).await;
        tracing::debug!(
            session_id = %id,
            node_id = %node_id,
            message_id = %queued.message_id,
            run_id = %queued.run_id,
            depth,
            "subagent retry queued behind active run"
        );
        return Ok((
            StatusCode::ACCEPTED,
            Json(RunResponse {
                run_id: queued.run_id,
                session_id: id,
                queued: true,
                queue_position: Some(depth),
                message_id: Some(queued.message_id),
                resumed: Some(resumed),
            }),
        ));
    }

    spawn_claimed_session_turn(
        Arc::clone(&state),
        id.clone(),
        run_id.clone(),
        message,
        false,
        cancel,
    );

    Ok((
        StatusCode::ACCEPTED,
        Json(RunResponse {
            run_id,
            session_id: id,
            queued: false,
            queue_position: None,
            message_id: None,
            resumed: Some(resumed),
        }),
    ))
}

/// POST /api/v1/sessions/:id/run — spawn a server-side agent turn.
///
/// 400 empty message / 404 unknown session. On success 202: either the turn
/// starts immediately (`queued: false`), or — when a run is already active
/// and `queue != false` — the message joins the session FIFO (`queued: true`,
/// `queue_position` set). In both cases `run_id` identifies the turn and is
/// carried by every SessionEvent of that run. 409 only when `queue=false`
/// collides with an active run; 429 when the queue is at
/// `MESSAGE_QUEUE_MAX_DEPTH`.
///
/// Axum extractor wrapper: HTTP callers never reserve an id, so it passes
/// `None` and a UUID is minted inside [`post_run_with_run_id`].
pub(crate) async fn post_run(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<RunRequest>,
) -> Result<(StatusCode, Json<RunResponse>), (StatusCode, String)> {
    post_run_with_run_id(state, id, body, None).await
}

/// [`post_run`] without the extractors, plus a caller-reserved run id.
///
/// `run_id = Some(id)` makes `id` the turn's identity on BOTH paths — the
/// immediate claim and the busy-queue entry (which the scheduler later
/// starts under the same id, never re-minting one) — so a caller that
/// subscribes to events on `id` before dispatch (the automation runner's
/// watcher) observes the whole turn. `None` mints a UUID, exactly as the
/// HTTP wrapper always did. Validation and workflow slash-command routing
/// run in the original order before any id is involved.
pub(crate) async fn post_run_with_run_id(
    state: Arc<DaemonState>,
    id: String,
    body: RunRequest,
    run_id: Option<String>,
) -> Result<(StatusCode, Json<RunResponse>), (StatusCode, String)> {
    if body.message.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "message must not be empty".to_string(),
        ));
    }
    if state.resolve_session(&id).await.is_none() {
        return Err((StatusCode::NOT_FOUND, format!("no such session: {id}")));
    }

    // Workflow slash-command routing (mirrors the TUI input layer): a
    // `/comet …` message becomes an explicit workflow-invocation prompt so
    // the agent deterministically `load_skill`s it, instead of guessing from
    // raw text. Unknown/built-in slash input passes through untouched (the
    // model sees the literal message, same as before).
    let message = if body.message.trim_start().starts_with('/') {
        let router = block_if_multi_threaded(|| state.workflow_router());
        match router.route(body.message.trim_start()) {
            crate::runtime::command::RouteResult::Workflow {
                name,
                command,
                args,
            } => crate::runtime::command::workflow_invocation_prompt(
                &name,
                &command,
                &args,
                body.message.trim_start(),
            ),
            _ => body.message.clone(),
        }
    } else {
        body.message.clone()
    };

    let run_id = run_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    let cancel = CancellationToken::new();
    let run = SessionRun {
        run_id: run_id.clone(),
        cancel: cancel.clone(),
        started_at: Instant::now(),
    };
    if state.session_runs.claim(&id, run).is_err() {
        if !body.queue {
            return Err((
                StatusCode::CONFLICT,
                format!("session {id} already has an active run"),
            ));
        }
        let queued = state
            .enqueue_message_with_run_id(&id, message, body.plan_mode, Some(run_id))
            .await
            .map_err(|_| {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("session {id} message queue full (max {MESSAGE_QUEUE_MAX_DEPTH})"),
                )
            })?;
        let depth = state.message_queue_depth(&id).await;
        tracing::debug!(
            session_id = %id,
            message_id = %queued.message_id,
            run_id = %queued.run_id,
            depth,
            "run busy; user message queued"
        );
        return Ok((
            StatusCode::ACCEPTED,
            Json(RunResponse {
                // Pre-minted id: the scheduler reuses it verbatim, so the
                // client can subscribe/filter on it NOW instead of adopting
                // the id from the first event.
                run_id: queued.run_id,
                session_id: id,
                queued: true,
                queue_position: Some(depth),
                message_id: Some(queued.message_id),
                resumed: None,
            }),
        ));
    }

    spawn_claimed_session_turn(
        Arc::clone(&state),
        id.clone(),
        run_id.clone(),
        message,
        body.plan_mode,
        cancel,
    );

    Ok((
        StatusCode::ACCEPTED,
        Json(RunResponse {
            run_id,
            session_id: id,
            queued: false,
            queue_position: None,
            message_id: None,
            resumed: None,
        }),
    ))
}

/// POST /api/v1/sessions/:id/cancel — cancel the session's active run.
/// 204 when a run was signalled, 404 when no run is active.
pub(crate) async fn post_cancel(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> StatusCode {
    if state.session_runs.cancel(&id) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

/// POST /api/v1/sessions/:id/compact — user-initiated context compaction.
///
/// Runs the same summarization pass as auto-compaction (transcript archive +
/// LLM summary, `UsagePurpose::Compaction`) without generating a model
/// response, then persists the compacted request-view state (summary +
/// boundary + micro-compaction frontier) in session metadata while keeping
/// the full raw history intact — the same contract as automatic compaction.
/// Subsequent runs seed from the compacted view, so the web client's context
/// window actually shrinks without losing the stored transcript.
///
/// Shares the run-claim registry with `POST /run`: 409 when a turn is active
/// (a compaction racing a live turn would corrupt mid-round history writes).
/// Progress publishes on the session's normal SSE stream with a dedicated
/// run id (`phase_changed: compacting` … `turn_done`), so attached observers
/// follow along without a new event kind. Synchronous (202-style): the LLM
/// summarization runs inside the request; 200 returns `compacted` +
/// `summary_chars` + the shrunk `context_tokens` estimate, 500 carries an
/// `error` field with history kept intact.
pub(crate) async fn post_compact(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    if state.resolve_session(&id).await.is_none() {
        return Err((StatusCode::NOT_FOUND, format!("no such session: {id}")));
    }

    let run_id = Uuid::new_v4().to_string();
    let cancel = CancellationToken::new();
    let run = SessionRun {
        run_id: run_id.clone(),
        cancel: cancel.clone(),
        started_at: Instant::now(),
    };
    // Unlike /run there is no queue: compacting while a turn runs would race
    // mid-round history writes, so a busy session is a hard 409.
    state.session_runs.claim(&id, run)?;

    let outcome = run_compaction_turn(&state, &id, &run_id, cancel).await;
    state.session_runs.finish(&id, &run_id);

    let (compacted, summary_chars, compressed_len, context_tokens, reason, error) = match outcome {
        Ok(o) => (
            o.compacted,
            o.summary_chars,
            o.compressed_len,
            o.context_tokens,
            o.reason,
            None,
        ),
        Err(message) => (false, 0, 0, None, Some("history_io_failed"), Some(message)),
    };
    let mut body = serde_json::json!({
        "run_id": run_id,
        "session_id": id,
        "compacted": compacted,
        "summary_chars": summary_chars,
        "context_tokens": context_tokens,
        // Absent on success; explains a `compacted: false` outcome
        // (empty_history / no_summarizable_prefix / summary_failed /
        // history_io_failed).
        "reason": reason,
    });
    if compacted {
        // Messages the summary replaced — the web inline notice shows it.
        body["compressed_len"] = serde_json::json!(compressed_len);
    }
    let status = match error {
        Some(message) => {
            if let serde_json::Value::Object(ref mut map) = body {
                map.insert("error".to_string(), serde_json::json!(message));
            }
            StatusCode::INTERNAL_SERVER_ERROR
        }
        None => StatusCode::OK,
    };
    Ok((status, Json(body)).into_response())
}

/// Whether [`run_compaction_turn`] persisted a compacted request-view state,
/// the size of the summary it produced (`0` when compaction was a no-op), and
/// the estimated context occupancy of the compacted view. `reason` explains a
/// `compacted: false` outcome so clients can tell "nothing to compact" apart
/// from "the summarizer failed" (both are HTTP 200).
struct CompactionOutcome {
    compacted: bool,
    summary_chars: usize,
    /// Number of raw messages the summary replaced (= the new boundary).
    /// Meaningful only when `compacted` is true.
    compressed_len: usize,
    /// Estimated context occupancy of the compacted request view. `None` when
    /// nothing was compacted; the web client uses it to refresh its context
    /// bar without waiting for a live `usage_update` on the ws channel.
    context_tokens: Option<usize>,
    /// Why compaction did not happen (`None` on success). `empty_history` /
    /// `no_summarizable_prefix` are benign no-ops; `summary_failed` means the
    /// summarizer produced no usable summary (history kept intact).
    reason: Option<&'static str>,
}

/// Daemon-side ceiling on one manual compaction's summarizer call.
///
/// Without it the run claim taken by [`post_compact`] is released only when
/// the LLM summary future returns; a slow provider plus the summarizer's own
/// retry can pin the session for minutes with no way out but a daemon
/// restart. Kept below the web client's `/compact` watchdog (300s) so this
/// structured `reason: "timeout"` reaches the client first.
///
/// Relationship to `transport.timeout` (the non-streaming reqwest total
/// deadline, default 120s): when it is below this ceiling, reqwest times
/// out first and `summarize_once` retries once, but the retry still cannot
/// outlive this deadline; when it is above, this deadline fires directly.
/// Either way the turn ends here within 240s.
const COMPACTION_TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(240);

/// Body of the compaction-only turn spawned by [`post_compact`]. Publishes
/// compacting/terminal events on the session's event stream and persists the
/// compacted history on success. `Err` only means the history could not be
/// read or saved — the stored session stays intact either way. Cancel and
/// [`COMPACTION_TURN_TIMEOUT`] both end the turn as `Ok(reason)` with the
/// history untouched, so the caller always releases the claim.
async fn run_compaction_turn(
    state: &Arc<DaemonState>,
    session_id: &str,
    run_id: &str,
    cancel: CancellationToken,
) -> Result<CompactionOutcome, String> {
    let Some((sessions, session)) = state.resolve_session(session_id).await else {
        return Err(format!(
            "session vanished before compaction start: {session_id}"
        ));
    };
    let mut history: Vec<ChatMessage> =
        match serde_json::to_value(&session.messages).and_then(serde_json::from_value) {
            Ok(h) => h,
            Err(e) => return Err(format!("history conversion failed: {e}")),
        };
    // Sanitize before taking indices so the saved raw history and the
    // compaction boundary agree (save_session_history drops view state when
    // sanitization shifts indices).
    crate::api::types::sanitize_tool_call_pairing(&mut history);
    if history.is_empty() {
        return Ok(CompactionOutcome {
            compacted: false,
            summary_chars: 0,
            compressed_len: 0,
            context_tokens: None,
            reason: Some("empty_history"),
        });
    }
    // Nothing precedes the last assistant message => there is no summarized
    // prefix to replace (a zero boundary cannot carry a summary state).
    if split_for_compaction(&history).0.is_empty() {
        return Ok(CompactionOutcome {
            compacted: false,
            summary_chars: 0,
            compressed_len: 0,
            context_tokens: None,
            reason: Some("no_summarizable_prefix"),
        });
    }

    let sink = DaemonEventSink::new(
        session_id.to_string(),
        run_id.to_string(),
        state.session_event_hub.clone(),
        state.session_seq_counter(session_id),
        state.session_buffer(session_id),
    );
    sink.publish(
        SessionEventKind::PhaseChanged,
        serde_json::json!({ "phase": "compacting" }),
    );

    // Session-resolved settings + LLM port (same wiring as run_session_turn)
    // so the summary uses the session's model and records usage as Compaction.
    let settings = state
        .resolve_session_model(session_id)
        .await
        .map_err(|e| e.to_string())?;
    let root = state.effective_session_root(session_id).await;
    // Assemble the same system-prompt layers a real run prepends, so the
    // post-compaction context-token estimate matches the next request.
    let system_messages = {
        let mut prompt_ctx = PromptContext::default()
            .with_cwd(root.to_string_lossy().to_string())
            .with_sandbox("workspace-write")
            .with_approval("on-request")
            .with_codegraph_state(crate::mcp::codegraph::probe_install_state_for(
                &root, &settings,
            ));
        let skill_loader = block_if_multi_threaded(|| state.skill_loader.current());
        let mut inventory: Vec<crate::prompts::SkillEntry> = Vec::new();
        for name in skill_loader.skill_names() {
            if !crate::knowledge::should_expose_skill_by_default(&name) {
                continue;
            }
            if let Some(skill) = skill_loader.load_skill(&name) {
                inventory.push(crate::prompts::SkillEntry {
                    name,
                    description: skill.description.clone(),
                });
            }
        }
        if !inventory.is_empty() {
            prompt_ctx = prompt_ctx.with_skills(inventory);
        }
        crate::prompts::assemble_instructions(&settings, &prompt_ctx).system_messages
    };
    let usage_ctx = crate::usage::UsageContext::main(session_id.to_string())
        .with_project_path(root.to_string_lossy().to_string())
        .with_purpose(crate::usage::UsagePurpose::Compaction);
    let client = ApiClient::with_clients(
        settings,
        state.http_client.clone(),
        state.http_client_stream.clone(),
    )
    .with_usage_context(usage_ctx);
    let llm = ApiLlmPort::new(client);
    let memory_manager = state.memory_router.for_project(&root).await;
    let compactor = ApiCompactor::new(Arc::new(llm), Some(memory_manager));

    // The shared loop stores in a MutexHistoryStore; compaction only reads it.
    let store = MutexHistoryStore::new(Arc::new(tokio::sync::Mutex::new(history.clone())));
    let compact_future = compactor.compact(&store);
    tokio::pin!(compact_future);
    let cancelled = cancel.cancelled();
    tokio::pin!(cancelled);
    let deadline = tokio::time::sleep(COMPACTION_TURN_TIMEOUT);
    tokio::pin!(deadline);
    // Three-way abort: user cancel (POST /cancel), daemon-side deadline, or
    // the summarizer's own outcome. Every branch releases the run claim via
    // the caller, so none may leave the session pinned in "compacting".
    let outcome: Result<Option<String>, &'static str> = tokio::select! {
        biased;
        _ = &mut cancelled => Err("cancelled"),
        _ = &mut deadline => Err("timeout"),
        result = &mut compact_future => Ok(result),
    };
    let summary = match outcome {
        Ok(summary) => summary,
        Err(reason) => {
            // History stays intact on cancel/timeout; un-stick phase observers
            // and report through the normal event stream with a reason the
            // client can act on (retry / press Stop) instead of pinning
            // "compacting".
            tracing::warn!(
                session_id = %session_id,
                run_id = %run_id,
                reason,
                "manual compaction aborted; releasing run claim with history intact"
            );
            sink.publish(
                SessionEventKind::PhaseChanged,
                serde_json::json!({ "phase": "thinking" }),
            );
            sink.publish(
                SessionEventKind::TurnError,
                serde_json::json!({
                    "message": format!("compaction {reason}; history kept intact"),
                    "reason": reason,
                }),
            );
            return Ok(CompactionOutcome {
                compacted: false,
                summary_chars: 0,
                compressed_len: 0,
                context_tokens: None,
                reason: Some(reason),
            });
        }
    };
    let Some(summary) = summary.filter(|s| !s.trim().is_empty()) else {
        // History stays intact on failure/cancel; un-stick phase observers and
        // report through the normal event stream.
        sink.publish(
            SessionEventKind::PhaseChanged,
            serde_json::json!({ "phase": "thinking" }),
        );
        sink.publish(
            SessionEventKind::TurnError,
            serde_json::json!({ "message": "compaction failed; history kept intact" }),
        );
        return Ok(CompactionOutcome {
            compacted: false,
            summary_chars: 0,
            compressed_len: 0,
            context_tokens: None,
            reason: Some("summary_failed"),
        });
    };

    // Persist the compacted view state alongside the ORIGINAL raw history
    // (same contract as automatic compaction): the summary, boundary and
    // micro-compaction frontier live in session metadata, and the raw message
    // list is preserved untouched. Rewriting messages here lost the summary
    // (its `system` carrier was filtered out by the old code) and made the
    // whole transcript vanish from the web UI.
    let (prefix, _) = split_for_compaction(&history);
    let boundary = prefix.len();
    let carried_frontier = crate::context::memory_session::auto_compaction_state(&session)
        .map(|s| s.micro_compact_frontier)
        .unwrap_or(0);
    let micro_compact_frontier = carried_frontier.max(boundary).min(history.len());
    let view_state = CompactionState {
        version: COMPACTION_STATE_VERSION,
        summary: summary.clone(),
        boundary,
        micro_compact_frontier,
    };
    if !save_session_history(&sessions, session_id, &history, Some(&view_state)).await {
        return Err("compacted history save failed".to_string());
    }
    // Match the auto-compaction path's occupancy estimate so the web status
    // bar reflects the shrunken request view right away.
    let tail_msgs = crate::agent::runtime::compaction::build_request_tail(
        &history,
        boundary,
        micro_compact_frontier,
    );
    let view = assemble_post_compaction_history(&system_messages, &summary, &tail_msgs);
    let context_tokens = estimate_prompt_tokens(&view);
    sink.emit(RuntimeEvent::UsageUpdate {
        prompt_tokens: context_tokens,
        cached_tokens: None,
        session_totals: None,
    });
    sink.publish(
        SessionEventKind::PhaseChanged,
        serde_json::json!({
            "phase": "thinking",
            "compacted": true,
            "summary_chars": summary.chars().count(),
        }),
    );
    sink.publish(
        SessionEventKind::TurnDone,
        serde_json::json!({
            "finish_reason": "stop",
            "compacted": true,
            "summary_chars": summary.chars().count(),
            "compressed_len": boundary,
        }),
    );
    Ok(CompactionOutcome {
        compacted: true,
        summary_chars: summary.chars().count(),
        compressed_len: boundary,
        context_tokens: Some(context_tokens),
        reason: None,
    })
}

/// GET /api/v1/sessions/:id/run — active-run reconciliation snapshot.
///
/// After a `sync_lost` (event buffer evicted the client's replay window, or
/// the daemon restarted) a mid-turn subscriber can no longer trust the event
/// stream to deliver its terminal `turn_done`: this endpoint answers whether
/// the awaited run is still the active one (`run_id`), another run took
/// over, or the session went idle (`run_id: null`, plus how many user
/// messages still wait in the FIFO). 404 when the session is unknown.
#[derive(Debug, Serialize)]
pub struct RunStatusResponse {
    /// Active run's id; null when the session's run slot is idle.
    pub run_id: Option<String>,
    /// Messages still waiting in the session's FIFO (not yet started).
    pub queued: usize,
}

pub(crate) async fn get_run_status(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<RunStatusResponse>, StatusCode> {
    if state.resolve_session(&id).await.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    let run_id = state.session_runs.active_run_id(&id);
    let queued = state.message_queue_depth(&id).await;
    Ok(Json(RunStatusResponse { run_id, queued }))
}

#[derive(Debug, Serialize)]
pub struct QueueResponse {
    pub session_id: String,
    pub messages: Vec<crate::daemon::state::QueuedMessage>,
}

/// GET /api/v1/sessions/:id/queue — list the session's queued user messages
/// (pending only; the claimed head is already being persisted by its run).
pub(crate) async fn get_queue(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Json<QueueResponse> {
    Json(QueueResponse {
        session_id: id.clone(),
        messages: state.queued_messages_snapshot(&id).await,
    })
}

/// DELETE /api/v1/sessions/:id/queue — drop every still-pending message.
/// 404 unknown session; 200 with the dropped count otherwise.
pub(crate) async fn delete_queue(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if state.resolve_session(&id).await.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }
    let dropped = state.clear_queued_messages(&id).await;
    Ok(Json(serde_json::json!({ "dropped": dropped })))
}

/// DELETE /api/v1/sessions/:id/queue/:message_id — retract one queued
/// message. 404 unknown session or already-started/gone message.
/// POST /api/v1/sessions/:id/queue/:message_id/send — "send now" (steer):
/// move the still-pending message into the ACTIVE run's injection buffer;
/// the next round boundary injects it as a user message. 409 when the
/// message is steering/claimed/unknown, or when the session has no active
/// run to steer into (queue semantics then still apply — the message stays
/// pending for the scheduler).
pub(crate) async fn delete_queued_message(
    State(state): State<Arc<DaemonState>>,
    Path((id, message_id)): Path<(String, String)>,
) -> StatusCode {
    if state.resolve_session(&id).await.is_none() {
        return StatusCode::NOT_FOUND;
    }
    if state.remove_queued_message(&id, &message_id).await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

/// POST /api/v1/sessions/:id/queue/:message_id/send — steer ("send now") a
/// still-pending queued message into the session's ACTIVE run. The run's
/// round-boundary inbox injects it as a user message at the next round;
/// if the run ends first, the message is restored to the FIFO head.
///
/// 202 `{snapshot}` on success; 409 (`{error, snapshot}`) when the session
/// has no active run, or the message is unknown/claimed/already steering.
/// A steered Plan-mode message keeps `plan_mode` on the queue entry — it
/// simply runs as a normal steered message when injected (a Plan turn cannot
/// start mid-run), and would have run as Plan mode had it waited.
pub(crate) async fn post_steer_queued_message(
    State(state): State<Arc<DaemonState>>,
    Path((id, message_id)): Path<(String, String)>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    if state.resolve_session(&id).await.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("no such session: {id}") })),
        ));
    }
    // Only steer into a genuinely active run. When the slot is idle the queue
    // is about to be drained by the scheduler anyway; steering would strand
    // the message in a buffer nobody drains.
    if state.session_runs.active_run_id(&id).is_none() {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "session has no active run to steer into; message stays queued",
                "snapshot": state.queued_messages_snapshot(&id).await,
            })),
        ));
    }
    match state.steer_queued_message(&id, &message_id).await {
        Some(_steered) => {
            tracing::info!(
                session_id = %id,
                message_id = %message_id,
                "queued message steered into active run"
            );
            Ok((
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "message_id": message_id,
                    "snapshot": state.queued_messages_snapshot(&id).await,
                })),
            ))
        }
        None => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "message not found, already started, or already steering",
                "snapshot": state.queued_messages_snapshot(&id).await,
            })),
        )),
    }
}

/// Query parameters for `GET /sessions/:id/events`.
#[derive(Debug, Deserialize)]
pub struct SessionEventsQuery {
    pub after: Option<u64>,
}

/// Replay/attach decision for `after=` subscriptions (design §2.2).
#[derive(Debug)]
pub(crate) enum CatchUp {
    /// No `after` — live-only (existing default).
    LiveOnly,
    /// `after >= latest` — nothing missed, attach live directly.
    UpToDate,
    /// Buffer covers `after + 1` — replay these, then attach live (dedup by seq).
    Replay(Vec<SessionEvent>),
    /// `after + 1 < oldest` (or buffer empty) — send SyncLost with latest seq.
    SyncLost { latest_seq: u64 },
}

pub(crate) fn plan_catch_up(after: Option<u64>, buf: &SessionEventBuffer) -> CatchUp {
    let Some(after) = after else {
        return CatchUp::LiveOnly;
    };
    match (buf.oldest_seq(), buf.latest_seq()) {
        (_, Some(latest)) if after >= latest => CatchUp::UpToDate,
        (Some(oldest), Some(_)) if after + 1 >= oldest => {
            CatchUp::Replay(buf.events_after(after).cloned().collect())
        }
        // Buffer empty (daemon restarted) or requested seq evicted.
        _ => CatchUp::SyncLost {
            latest_seq: buf.latest_seq().unwrap_or(0),
        },
    }
}

/// Build the out-of-band `sync_lost` event for one connection (design §2.3).
/// `seq: 0` and empty `run_id` mark it as control-plane, not run output.
pub(crate) fn sync_lost_event(session_id: &str, reason: &str, latest_seq: u64) -> SessionEvent {
    SessionEvent {
        seq: 0,
        session_id: session_id.to_string(),
        run_id: String::new(),
        kind: SessionEventKind::SyncLost,
        data: serde_json::json!({ "reason": reason, "latest_seq": latest_seq }),
    }
}

/// A live session-event subscription opened by [`subscribe_session_events`]:
/// the `after=` replay/attach decision, the initial dedup seam, and the live
/// broadcast receiver.
///
/// Seam invariant: the receiver is subscribed to the hub *before* the caller
/// replays [`CatchUp::Replay`] events, so no seam event can be lost; the
/// caller dedups by dropping live events with `seq <= seam_seq`.
pub(crate) struct SessionEventSubscription {
    /// Replay/attach decision for the `after` cursor (design §2.2).
    pub catch_up: CatchUp,
    /// First live seq to forward — everything `<= seam_seq` was already
    /// replayed or is skipped by the cursor.
    pub seam_seq: u64,
    /// Live receiver for the session hub.
    pub live: tokio::sync::broadcast::Receiver<SessionEvent>,
}

/// Subscribe a caller to a session's event stream with an optional `after`
/// cursor. Mirrors the `GET /sessions/:id/events` replay/attach semantics
/// (design §2.2): compute [`CatchUp`], subscribe to the hub BEFORE the replay
/// snapshot is consumed, and derive the initial `seam_seq`.
pub(crate) fn subscribe_session_events(
    after: Option<u64>,
    buffer: &Arc<std::sync::RwLock<SessionEventBuffer>>,
    hub: &SessionEventHub,
) -> SessionEventSubscription {
    let catch_up = {
        let buf = buffer.read().expect("session buffer lock poisoned");
        plan_catch_up(after, &buf)
    };
    // Subscribe BEFORE replaying so seam events can't be lost; dedup below.
    let live = hub.subscribe();
    let seam_seq = match &catch_up {
        CatchUp::Replay(evs) => evs.last().map(|e| e.seq).unwrap_or(0),
        CatchUp::SyncLost { latest_seq } => *latest_seq,
        CatchUp::LiveOnly | CatchUp::UpToDate => after.unwrap_or(0),
    };
    SessionEventSubscription {
        catch_up,
        seam_seq,
        live,
    }
}

/// Handle a `Lagged` error on a live session-event subscription (design §2.3):
/// jump the seam to the latest buffered seq and build the out-of-band
/// `sync_lost` event (`reason: "lagged"`) for that one subscriber. Other
/// subscribers are unaffected. Shared by the SSE handler and the upcoming
/// WebSocket endpoint.
pub(crate) fn plan_lagged_resync(
    session_id: &str,
    seam_seq: &mut u64,
    buffer: &Arc<std::sync::RwLock<SessionEventBuffer>>,
) -> SessionEvent {
    let latest = buffer
        .read()
        .expect("session buffer lock poisoned")
        .latest_seq()
        .unwrap_or(*seam_seq);
    let ev = sync_lost_event(session_id, "lagged", latest);
    *seam_seq = latest; // skip everything up to latest; client resyncs
    ev
}

/// GET /api/v1/sessions/:id/events — SSE stream of the session's events.
///
/// Without `after`: live-only (default, unchanged). With `after=<seq>`:
/// replay buffered events with `seq > after` in order, then attach live;
/// live events with `seq <= ` the last replayed seq are dropped (dedup at
/// the seam). If `after` fell out of the buffer window the client receives a
/// `sync_lost` event (`{ reason, latest_seq }`) — recovery contract: do a
/// full `GET /sessions/:id`, realign on the latest turn state, then
/// re-subscribe (without `after`, or with the newest seq). If a live
/// subscriber falls behind the broadcast window (`Lagged`), that connection
/// alone receives a `sync_lost` event (`reason: "lagged"`) and the stream
/// stays open; other subscribers are unaffected. 404 for unknown
/// session. Keep-alive comment every 15s.
pub(crate) async fn get_session_events(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Query(query): Query<SessionEventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    if state.resolve_session(&id).await.is_none() {
        return Err((StatusCode::NOT_FOUND, format!("no such session: {id}")));
    }

    let buffer = state.session_buffer(&id);
    let SessionEventSubscription {
        catch_up,
        mut seam_seq,
        mut live,
    } = subscribe_session_events(query.after, &buffer, &state.session_event_hub);

    let (tx, rx) = mpsc::unbounded_channel::<Result<Event, Infallible>>();

    // Replay the catch-up decision into the SSE channel. The hub was already
    // subscribed by `subscribe_session_events`, so seam events can't be lost.
    match &catch_up {
        CatchUp::Replay(evs) => {
            for ev in evs {
                let data = serde_json::to_string(ev).unwrap_or_default();
                if tx.send(Ok(Event::default().data(data))).is_err() {
                    return Ok(
                        Sse::new(UnboundedReceiverStream::new(rx)).keep_alive(KeepAlive::default())
                    );
                }
            }
        }
        CatchUp::SyncLost { latest_seq } => {
            let ev = sync_lost_event(&id, "evicted", *latest_seq);
            let data = serde_json::to_string(&ev).unwrap_or_default();
            let _ = tx.send(Ok(Event::default().data(data)));
            // Keep the stream open; the client decides to resubscribe (§2.3).
        }
        CatchUp::LiveOnly | CatchUp::UpToDate => {}
    }

    tokio::spawn(async move {
        loop {
            match live.recv().await {
                Ok(ev) => {
                    if ev.session_id != id || ev.seq <= seam_seq {
                        continue; // other session, or already replayed
                    }
                    seam_seq = ev.seq;
                    let data = serde_json::to_string(&ev).unwrap_or_default();
                    if tx.send(Ok(Event::default().data(data))).is_err() {
                        return; // client disconnected
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        target: "wgenty::daemon",
                        lagged = n,
                        "session events SSE subscriber lagged; sending sync_lost to this subscriber"
                    );
                    let ev = plan_lagged_resync(&id, &mut seam_seq, &buffer);
                    let data = serde_json::to_string(&ev).unwrap_or_default();
                    if tx.send(Ok(Event::default().data(data))).is_err() {
                        return;
                    }
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    Ok(Sse::new(UnboundedReceiverStream::new(rx)).keep_alive(KeepAlive::default()))
}

/// Parse `update_plan` tool args (`{ "plan": [{ "step": "...", "status": "..." }] }`)
/// into [`TodoItem`]s. Malformed items are silently skipped (the TUI applies
/// the same lenient parsing in `plan_panel.rs`).
fn parse_plan_update(args: &serde_json::Value) -> Vec<crate::tasks::TodoItem> {
    args.get("plan")
        .and_then(|p| p.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let content = item.get("step")?.as_str()?.to_string();
                    let status = item.get("status")?.as_str()?.to_string();
                    Some(crate::tasks::TodoItem {
                        content,
                        status,
                        active_form: String::new(),
                        subagent: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Claim the next save generation for a run. Monotonic per run; claimed at
/// event/save time so generation order matches the order snapshots logically
/// supersede each other.
fn claim_save_generation(save_gen: &AtomicU64) -> u64 {
    save_gen.fetch_add(1, Ordering::SeqCst) + 1
}

/// Persist `snapshot` unless a newer save was claimed after `gen`. The
/// re-check happens under the per-run write lock, closing the check-then-write
/// race: the write that lands last always belongs to the latest claimed
/// generation, so a stale mid-run snapshot can never overwrite a newer save
/// (in particular the turn-end final save).
async fn guarded_save(
    sessions: &MemorySessionManager,
    session_id: &str,
    snapshot: &[ChatMessage],
    compaction_state: Option<&crate::agent::runtime::CompactionState>,
    gen: u64,
    save_gen: &AtomicU64,
    save_lock: &tokio::sync::Mutex<()>,
) -> bool {
    let _write = save_lock.lock().await;
    if save_gen.load(Ordering::SeqCst) != gen {
        // A newer snapshot was claimed meanwhile; its save carries newer
        // state — writing ours would be a stale overwrite.
        return false;
    }
    save_session_history(sessions, session_id, snapshot, compaction_state).await
}

/// Persist `history` as the session's full message list. Runs at turn start
/// and end, and mid-run whenever the loop emits `SaveSession` (via the sink's
/// save bridge): the start save makes the user message durable even if the
/// run dies, the mid-run saves checkpoint compaction/tool-round progress, and
/// the final save records the completed conversation. Tool-call pairing is
/// sanitized so a cancelled/failed run never leaves a dangling assistant
/// `tool_calls` without its `tool` results. Returns whether persistence
/// completed; errors are logged for callers to handle at their lifecycle seam.
async fn save_session_history(
    sessions: &MemorySessionManager,
    session_id: &str,
    history: &[ChatMessage],
    compaction_state: Option<&crate::agent::runtime::CompactionState>,
) -> bool {
    let mut history = history.to_vec();
    let before_sanitize_len = history.len();
    crate::api::types::sanitize_tool_call_pairing(&mut history);
    let indices_shifted = history.len() != before_sanitize_len;
    // ChatMessage -> SessionMessage via serde round-trip (the same conversion
    // update_session relies on from the TUI's PUT body).
    let messages: Vec<SessionMessage> = match serde_json::to_value(&history)
        .and_then(serde_json::from_value)
    {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, session_id, "run: history conversion failed, save skipped");
            return false;
        }
    };
    // Atomic in-lock record update: run saves serialize with the permission
    // POST's targeted override writes (mid-turn mode switches are allowed),
    // so neither writer can drop the other's fields. Version bump +
    // updated_at refresh are part of the update contract (run saves keep
    // participating in the same version sequence as PUT overwrites).
    // `sanitize_tool_call_pairing` can insert synthetic tool results. When it
    // changes the message count, indices saved against the pre-sanitized
    // history no longer identify the same prefix, so drop the view state
    // rather than restore it onto shifted messages.
    let compaction_state = if indices_shifted {
        None
    } else {
        compaction_state.cloned()
    };
    match sessions
        .update_session_record(session_id, move |session| {
            session.messages = messages;
            crate::context::memory_session::set_auto_compaction_metadata(
                session,
                compaction_state.as_ref(),
            );
            // Fully materialised write — clear any lazy index marker (mirrors update_session).
            session.lazy_message_count = None;
        })
        .await
    {
        Ok(Some(_)) => true,
        Ok(None) => {
            tracing::warn!(session_id, "run: session vanished before save");
            false
        }
        Err(e) => {
            tracing::warn!(error = %e, session_id, "run: session save failed");
            false
        }
    }
}

/// Derive a session title from the first user message: collapse whitespace,
/// cap at 48 chars, ellipsis when truncated. `None` when the seed has no
/// user message (or it is empty) — the session keeps its previous name.
///
/// A workflow slash command (`/comet …`) is rewritten by `post_run` into an
/// internal `<slash_command_invocation>` prompt before it is appended to the
/// seed history. Auto-titling from that prompt verbatim would name the session
/// "<slash_command_invocation> Command: /comet …", so such messages are
/// unwrapped: the title comes from the embedded `Raw input:` line (falling
/// back to `Command:` when the line is missing).
fn title_from_first_user_message(seed: &[ChatMessage]) -> Option<String> {
    let first = seed.iter().find(|m| m.role == "user")?;
    let content = first.content.as_deref()?;
    let source = if content
        .trim_start()
        .starts_with("<slash_command_invocation>")
    {
        slash_invocation_raw_input(content).unwrap_or_else(|| content.to_string())
    } else {
        content.to_string()
    };
    let collapsed = source.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    const MAX_TITLE_CHARS: usize = 48;
    if collapsed.chars().count() > MAX_TITLE_CHARS {
        Some(format!(
            "{}…",
            collapsed.chars().take(MAX_TITLE_CHARS).collect::<String>()
        ))
    } else {
        Some(collapsed)
    }
}

/// Extract the user-facing input embedded in a `workflow_invocation_prompt`
/// (see `crate::runtime::command`): the text after the `Raw input:` line.
/// Prefers the `Raw input:` line; when absent falls back to the `Command:`
/// line including its leading `/`. Returns `None` when neither line exists.
fn slash_invocation_raw_input(content: &str) -> Option<String> {
    let raw_input = content
        .lines()
        .find_map(|line| line.strip_prefix("Raw input: "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(raw) = raw_input {
        return Some(raw.to_string());
    }
    content
        .lines()
        .find_map(|line| line.strip_prefix("Command: "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// First sentence (or first 100 chars) of the user input — the checkpoint
/// manifest's display summary. Mirrors the TUI's `first_sentence`.
fn first_sentence(input: &str) -> String {
    let trimmed = input.trim();
    for (i, ch) in trimmed.char_indices() {
        if matches!(ch, '.' | '!' | '?') {
            let after = &trimmed[i + ch.len_utf8()..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                return trimmed[..i + ch.len_utf8()].to_string();
            }
        }
        if ch == '\n' {
            return trimmed[..i].trim_end().to_string();
        }
    }
    let capped: String = trimmed.chars().take(100).collect();
    if capped.chars().count() < trimmed.chars().count() {
        format!("{capped}…")
    } else {
        capped
    }
}

/// Body of one spawned run: seed history from the persisted session, run the
/// shared agent loop against the run's cancel token, then persist the final
/// history. Terminal events (TurnDone/TurnError) flow through the sink.
async fn run_session_turn(
    state: &Arc<DaemonState>,
    session_id: &str,
    run_id: &str,
    message: String,
    plan_mode: bool,
    cancel: CancellationToken,
) -> bool {
    let mut sink = DaemonEventSink::new(
        session_id.to_string(),
        run_id.to_string(),
        state.session_event_hub.clone(),
        state.session_seq_counter(session_id),
        state.session_buffer(session_id),
    );

    // Daemon-truth initial phase: the run is assembling the prompt (memory
    // recall + hooks) before the first LLM connect — exactly the window thin
    // clients used to guess "thinking" for. Observers attaching mid-run get
    // the same anchor via buffer replay.
    sink.publish(
        SessionEventKind::PhaseChanged,
        serde_json::json!({ "phase": "thinking" }),
    );

    // 1. Resolve the owning session store + persisted session (multi-project
    // routing), seed history from it (SessionMessage -> ChatMessage serde
    // round-trip), and append the new user message. The manager is captured
    // for every later save so an unregistered-project mid-run still persists.
    let Some((sessions, session)) = state.resolve_session(session_id).await else {
        sink.publish_turn_error(format!("session vanished before run start: {session_id}"));
        return false;
    };
    let mut seed: Vec<ChatMessage> =
        match serde_json::to_value(&session.messages).and_then(serde_json::from_value) {
            Ok(h) => h,
            Err(e) => {
                sink.publish_turn_error(format!("history conversion failed: {e}"));
                return false;
            }
        };
    let carried_compaction = crate::context::memory_session::auto_compaction_state(&session);
    // 1b. Late Needs you answers (change `needs-you-core`): every resolved
    // answer for this session the agent has not seen yet is injected as
    // user input BEFORE the new message, oldest first. Delivery is stamped
    // only after the start save succeeds (step 2), mirroring the queue
    // claim ack — a failed save leaves the answer deliverable next time.
    let undelivered = state.needs_you_store.undelivered_for_session(session_id);
    let undelivered_ids: Vec<String> = undelivered.iter().map(|e| e.id.clone()).collect();
    let undelivered_injected = undelivered.len();
    for entry in &undelivered {
        let answer = entry
            .resolution
            .as_ref()
            .and_then(|r| r.get("answer"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let prompt = entry
            .payload
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or(&entry.summary);
        seed.push(ChatMessage::user(format!(
            "[needs-you answer] You asked earlier: {prompt}\nThe user answered: {answer}\n\
             This is the user's decision on that pending question — continue accordingly."
        )));
    }
    if undelivered_injected > 0 {
        tracing::info!(
            session_id,
            count = undelivered_injected,
            "injected undelivered Needs you answers into turn input"
        );
    }
    seed.push(ChatMessage::user(&message));
    let seed_len_before_run = seed.len(); // for TurnContext new_messages slice

    // 2. Start save: the user message is durable even if the run dies. A
    // background batch and any queued-message claim remain claimed (and
    // snapshot-visible) until this succeeds; failure requeues them for a
    // later continuation attempt.
    if !save_session_history(&sessions, session_id, &seed, carried_compaction.as_ref()).await {
        state
            .requeue_background_result_claim(session_id, run_id)
            .await;
        state.requeue_message_claim(session_id, run_id).await;
        sink.publish_turn_error("run start history save failed");
        return false;
    }
    state.ack_background_result_claim(session_id, run_id).await;
    state.ack_message_claim(session_id, run_id).await;
    // Start save succeeded: the injected answers are now durable history.
    if !undelivered_ids.is_empty() {
        state.needs_you_store.mark_delivered(&undelivered_ids);
    }

    // 2b. Auto-title unnamed sessions from the first user message. Sessions
    // created without an explicit name default `name` to the session id (a
    // UUID) — the web rail and the TUI resume list would otherwise show raw
    // UUIDs. Explicitly named sessions (`name != id`) are never touched.
    if session.name == session_id {
        if let Some(title) = title_from_first_user_message(&seed) {
            let result = sessions
                .update_session_record(session_id, |session| {
                    if session.name == session_id {
                        session.name = title;
                    }
                })
                .await;
            if let Err(e) = result {
                tracing::warn!(error = %e, session = session_id, "auto-title save failed");
            }
        }
    }

    // 3. Session-resolved settings + LLM port (same wiring as chat_stream).
    let settings = match state.resolve_session_model(session_id).await {
        Ok(settings) => settings,
        Err(error) => {
            sink.publish_turn_error(error.to_string());
            return false;
        }
    };
    // 4. Root tool port bound to the session's effective root (bound worktree
    // > the session's project > main working_dir). Tool path resolution, the
    // permission-policy boundary, and checkpoint storage all follow it.
    let root = state.effective_session_root(session_id).await;
    let main_usage_ctx = crate::usage::UsageContext::main(session_id.to_string())
        .with_project_path(root.to_string_lossy().to_string());
    let client = ApiClient::with_clients(
        settings.clone(),
        state.http_client.clone(),
        state.http_client_stream.clone(),
    )
    .with_usage_context(main_usage_ctx.clone());
    let llm = ApiLlmPort::new(client);
    let memory_manager = state.memory_router.for_project(&root).await;
    let compactor = ApiCompactor::new(Arc::new(llm.clone()), Some(memory_manager));
    let tools = {
        let agent = match state.root_context(session_id).await {
            Ok(ctx) => ctx,
            Err(e) => {
                sink.publish_turn_error(format!("root context: {e}"));
                return false;
            }
        };
        RootToolPort::new(state, session_id, run_id, root.clone(), agent)
    };

    // 5. System prompt — same PromptContext chain as the headless runtime,
    // with cwd = the session's effective root. Retain `layers` for the
    // TurnContext inspector event (previously discarded).
    let cwd = root.clone();
    let mut prompt_ctx = PromptContext::default()
        .with_cwd(cwd.to_string_lossy().to_string())
        .with_sandbox("workspace-write")
        .with_approval("on-request")
        .with_codegraph_state(crate::mcp::codegraph::probe_install_state_for(
            &cwd, &settings,
        ));

    // 5a-0. Skill inventory: same exposure filter as the TUI's startup
    // discovery (SkillLoader + external registry, should_expose_skill_by_
    // default). The daemon's shared handle refreshes on TTL, so each new
    // turn sees newly installed skills without a daemon restart.
    {
        let skill_loader = block_if_multi_threaded(|| state.skill_loader.current());
        let mut inventory: Vec<crate::prompts::SkillEntry> = Vec::new();
        for name in skill_loader.skill_names() {
            if !crate::knowledge::should_expose_skill_by_default(&name) {
                continue;
            }
            if let Some(skill) = skill_loader.load_skill(&name) {
                inventory.push(crate::prompts::SkillEntry {
                    name,
                    description: skill.description.clone(),
                });
            }
        }
        if !inventory.is_empty() {
            prompt_ctx = prompt_ctx.with_skills(inventory);
        }
    }

    // 5a. Per-turn memory recall (mirrors TUI turn.rs:229). Daemon previously
    // skipped this — a functional gap. Now recalls cross-session memories and
    // injects them into the prompt context + retains metadata for inspector.
    let recalled = crate::context::inject::MemoryContextInjector::recall(
        &message,
        &state.memory_manager,
        settings.storage.memory.recall_top_n,
        settings.storage.memory.recall_min_effective_importance as f64,
        None,
    )
    .await;
    if !recalled.text.is_empty() {
        prompt_ctx.memories = recalled
            .text
            .lines()
            .filter(|l| l.starts_with("- ["))
            .map(|l| l.to_string())
            .collect();
    }

    // 5b. Hook reminder: fire UserPromptSubmit hooks, collect injection
    // fragments, build a <system-reminder> block (mirrors TUI agent/mod.rs
    // 280-326). Tool PreToolUse/PostToolUse hooks are fired by
    // `RootToolPort::execute` through `ToolExecutor::execute_with_hooks_raw`.
    // `run_session_turn::fire_stop` fires Stop after the final save;
    // `resolve_ask` and `ask_user_question` fire the permission_prompt and
    // idle_prompt Notification subtypes respectively.
    let hook_ctx = crate::runtime::hooks::types::HookContext {
        event: "UserPromptSubmit".to_string(),
        tool_name: None,
        tool_input: Some(serde_json::Value::String(message.clone())),
        tool_result: None,
        session_id: Some(session_id.to_string()),
        working_directory: cwd.to_string_lossy().to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        comet_phase: None,
        workflow_state: None,
        variables: Default::default(),
    };
    let outcomes = match tokio::time::timeout(
        std::time::Duration::from_secs(crate::runtime::hooks::FIRE_TIMEOUT_SECS),
        state.hook_manager.fire(
            &crate::runtime::hooks::HookEvent::UserPromptSubmit,
            &hook_ctx,
            None,
            None,
        ),
    )
    .await
    {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!(
                "UserPromptSubmit hook timed out ({}s), skipping",
                crate::runtime::hooks::FIRE_TIMEOUT_SECS
            );
            Vec::new()
        }
    };
    let injections = crate::runtime::hooks::collect_injections(&outcomes);
    let reminder = crate::prompts::build_user_turn_reminder(&prompt_ctx, &injections);

    // Prepend reminder to the user message in seed history (same as TUI).
    if let Some(ref r) = reminder {
        if let Some(user_msg) = seed.iter_mut().rev().find(|m| m.role == "user") {
            let original = user_msg.content.take().unwrap_or_default();
            user_msg.content = Some(format!("{}\n\n{}", r.to_model, original));
        }
    }

    let assembled = crate::prompts::assemble_instructions(&settings, &prompt_ctx);
    let system_messages = assembled.system_messages;
    let prompt_layers = assembled.layers; // retained for TurnContext

    // 6. Per-run loop config/state; a fresh turn id per run.
    let turn_id = Uuid::new_v4().to_string();
    let config = RuntimeConfig {
        max_rounds: settings.agent.effective_max_rounds(),
        plan_mode,
        subagent_timeout_secs: settings.agent.subagent.timeout_secs,
        context_window: crate::config::resolve_context_window(
            &settings.models.main,
            settings.models.context_window,
        ),
        max_tokens: settings.models.transport.max_tokens,
        session_id: session_id.to_string(),
        turn_id: Some(turn_id.clone()),
        agent_generation: 0,
        stream_max_retries: settings.agent.stream_max_retries,
        stream_idle_timeout_secs: settings.agent.effective_stream_idle_timeout_secs(),
        usage_recorder: Some(Arc::new(crate::usage::UsageRecorder::from_settings(
            &settings,
            main_usage_ctx.clone(),
        ))),
    };
    // Open the per-turn checkpoint snapshot and record a human-readable
    // summary (first sentence of the user input) so checkpoint listings —
    // web panel and TUI /undo — can show what each turn was about instead
    // of a bare UUID. Capture itself stays lazy (first mutating file tool
    // creates the blob store), but beginning the turn eagerly gives
    // `note_user_summary` a manifest to write into; a pure-chat turn then
    // leaves an empty manifest, which list() already tolerates and prune
    // ignores via its empty-manifest semantics.
    {
        let checkpoint_store = state.checkpoints_for_project(&root).1;
        if let Err(e) = checkpoint_store.begin_turn(&turn_id) {
            tracing::warn!(error = %e, turn = %turn_id, "checkpoint begin_turn failed");
        }
        checkpoint_store.note_user_summary(&turn_id, &first_sentence(&message));
    }
    let store = MutexHistoryStore::new(Arc::new(Mutex::new(seed)));
    let history_handle = store.handle();
    let compaction_state_snapshot: Arc<
        std::sync::Mutex<Option<crate::agent::runtime::CompactionState>>,
    > = Arc::new(std::sync::Mutex::new(carried_compaction.clone()));
    let update_compaction_state = {
        let snapshot = Arc::clone(&compaction_state_snapshot);
        move |state: Option<crate::agent::runtime::CompactionState>| {
            *snapshot.lock().expect("compaction state lock poisoned") = state;
        }
    };
    // Mid-run persistence bridge (Task 5): from here on, every SaveSession
    // event the loop emits also triggers a spawned snapshot save. The save
    // generation counter + write lock are shared with the sink bridge so the
    // turn-end final save participates in the same sequence (a stale in-flight
    // snapshot save can never overwrite a newer one).
    let save_gen = Arc::new(AtomicU64::new(0));
    let save_lock = Arc::new(Mutex::new(()));
    sink.set_save_bridge(
        sessions.clone(),
        Arc::clone(&history_handle),
        Arc::clone(&compaction_state_snapshot),
        Arc::clone(&save_gen),
        Arc::clone(&save_lock),
    );
    // Per-project todo bridge: `PlanUpdate` events route to the session's
    // project todo state via `TodoRouter`, mirroring the save bridge pattern.
    sink.set_todo_bridge(Arc::clone(state));
    let history_len = history_handle.lock().await.len();
    let mut turn_state = LoopTurnState::default();
    let restored_compaction = compaction_state_snapshot
        .lock()
        .expect("compaction state lock poisoned")
        .clone();
    let _ = turn_state.restore_compaction_state(restored_compaction.as_ref(), history_len);
    let token_counter = crate::api::token_counter::TokenCounter::new();
    // "Send now" inbox: drains steered queued messages at each round boundary.
    let steer_inbox = SteerInbox {
        state: state.clone(),
        session_id: session_id.to_string(),
    };

    // 7. Run the shared loop against the cancel token (subagent pattern):
    // cancellation drops the loop future; the final save below still runs.
    let loop_future = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &sink,
        history: &store,
        config: &config,
        state: &mut turn_state,
        stream_style: StreamStyle::default(),
        hooks: LoopHooks {
            compactor: Some(&compactor),
            compaction_state: Some(&update_compaction_state),
            interaction: Some(&tools),
            token_counter: Some(&token_counter),
            // "Send now": drain steered queued messages into this turn's
            // rounds. Restores at turn end guarantee nothing is lost.
            inbox: Some(&steer_inbox),
            ..LoopHooks::default()
        },
        system_messages: &system_messages,
    });
    tokio::pin!(loop_future);
    let cancelled = cancel.cancelled();
    tokio::pin!(cancelled);
    let mut stop_reason = "stop";
    let mut error_summary: Option<String> = None;
    tokio::select! {
        biased;
        _ = &mut cancelled => {
            sink.publish_turn_error_with_reason("run cancelled", Some("cancelled"));
            stop_reason = "cancelled";
        }
        result = &mut loop_future => {
            if let Err(e) = result {
                sink.publish_turn_error(format!("run failed: {e}"));
                match &e {
                    RuntimeError::MaxRoundsExceeded { .. } => {
                        stop_reason = "aborted";
                    }
                    _ => {
                        stop_reason = "error";
                        let summary: String = e.to_string().chars().take(500).collect();
                        error_summary = Some(summary);
                    }
                }
            }
        }
    }

    // 8. Final save: the full (sanitized) history replaces the session messages.
    // Claims the newest generation, so any still-in-flight mid-run save
    // self-skips instead of overwriting this final state with a stale snapshot.
    let final_history = history_handle.lock().await.clone();
    let final_compaction_state = compaction_state_snapshot
        .lock()
        .expect("compaction state lock poisoned")
        .clone();
    let gen = claim_save_generation(&save_gen);
    let final_save_succeeded = guarded_save(
        &sessions,
        session_id,
        &final_history,
        final_compaction_state.as_ref(),
        gen,
        &save_gen,
        &save_lock,
    )
    .await;
    if !final_save_succeeded {
        sink.publish_turn_error("run final history save failed; retry the turn");
    }

    // 8z. Stop hook: exactly one fire per turn that entered the loop, after
    // the final save and before the steer restore. `stop_reason` /
    // `error_summary` were recorded by the `select!` above; pre-loop failure
    // paths returned earlier and never reach this point.
    let stop_ctx = crate::daemon::run_hook_helpers::stop_hook_context(
        session_id,
        &cwd.to_string_lossy(),
        stop_reason,
        error_summary.as_deref(),
    );
    crate::daemon::run_hook_helpers::fire_stop(&state.hook_manager, stop_ctx).await;

    // 8a. Steering reconcile: any "send now" message this turn never consumed
    // goes back to the FIFO head (pending again). Runs AFTER the final save
    // either way — injected history is durable, and a failed save still hands
    // the message back rather than dropping it. One QueueUpdate tells queue
    // clients exactly what happened.
    let restored = state.restore_steered_messages(session_id).await;
    if !restored.is_empty() {
        tracing::info!(
            session_id = %session_id,
            count = restored.len(),
            "steered messages not consumed by the run; restored to queue head"
        );
    }
    sink.publish(
        SessionEventKind::QueueUpdate,
        serde_json::json!({
            "restored": restored.iter().map(|m| serde_json::json!({
                "message_id": m.message_id,
                "message": m.message,
            })).collect::<Vec<_>>(),
            "snapshot": state.queued_messages_snapshot(session_id).await,
        }),
    );

    // 9. TurnContext: broadcast inspector data (layers, recalled memories,
    // new messages, reminder, token usage). Emitted once per run after the
    // loop exits and the final save completes (clients keep their session
    // subscription briefly open past TurnDone to receive it).
    let new_messages: Vec<_> = final_history
        .iter()
        .skip(seed_len_before_run)
        .map(|m| {
            serde_json::json!({
                "role": m.role,
                "content": m.content.as_deref().unwrap_or("").chars().take(500).collect::<String>(),
            })
        })
        .collect();
    let layers_json: Vec<_> = prompt_layers
        .iter()
        .map(|l| {
            serde_json::json!({
                "label": l.label,
                "source": format!("{:?}", l.source),
                "char_count": l.char_count,
            })
        })
        .collect();
    let memories_json: Vec<_> = recalled
        .memories
        .iter()
        .map(|m| {
            serde_json::json!({
                "importance": m.importance,
                "memory_type": m.memory_type,
                "content_preview": m.content_preview,
            })
        })
        .collect();
    let usage_json = build_turn_usage_json(session_id, &token_counter);
    sink.publish(
        SessionEventKind::TurnContext,
        serde_json::json!({
            "layers": layers_json,
            "recalled_memories": memories_json,
            "new_messages": new_messages,
            "reminder": reminder.as_ref().map(|r| serde_json::json!({
                "to_model": r.to_model,
                "to_transcript": r.to_transcript,
            })),
            "usage": usage_json,
        }),
    );
    final_save_succeeded
}

/// Build the turn-context `usage` payload, including the current session's
/// ledger aggregate (`session_usage`). No records -> zero aggregate; unknown
/// pricing -> `cost_usd: null`.
fn build_turn_usage_json(
    session_id: &str,
    token_counter: &crate::api::token_counter::TokenCounter,
) -> serde_json::Value {
    serde_json::json!({
        "prompt_tokens": token_counter.turn_input_tokens(),
        "completion_tokens": token_counter.turn_output_tokens(),
        "total_tokens": token_counter.used_tokens(),
        // Context-window occupancy at the last API call — the same measure
        // the TUI context bar renders (drops after auto-compaction). Unlike
        // prompt_tokens (a per-turn sum over rounds) this is not additive.
        "context_tokens": token_counter.last_prompt_tokens(),
        // Provider prompt-cache hit of the last call; null when the gateway
        // doesn't report it (web shows "—").
        "cached_tokens": token_counter.last_cached_tokens(),
        // Session-lifetime cache economy (Σ over calls that reported usage).
        "session_cache_totals": {
            "prompt_tokens": token_counter.total_prompt_tokens(),
            "cached_tokens": token_counter.total_cached_tokens(),
            "cache_write_tokens": token_counter.total_cache_write_tokens(),
        },
        "session_usage": serde_json::to_value(
            crate::usage::session_usage_totals(session_id)
        ).unwrap_or(serde_json::Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::runtime::ports::ToolPort;
    use crate::agent::runtime::{EventSink, RuntimeEvent};
    use crate::daemon::state::QueuedStatus;
    use crate::runtime::hooks::{HookAction, HookDefinition, HookEvent, HookManager};
    use crate::teams::permission_bridge::PermissionBridge;
    use crate::tools::ToolRegistry;
    use std::collections::HashSet;
    use std::time::Duration;
    use tokio::sync::RwLock;

    // ── Task 3: Stop / Notification hooks on daemon turn paths ───────────

    /// Process-global recorder file for daemon hook tests. Hook definitions
    /// use a `Command` action that appends one JSON line per fire, so the
    /// real `HookManager::fire` path (matcher, subtype filter, timeout)
    /// executes and `HookManager` stays `Send + Sync`.
    fn recorder_dir() -> std::path::PathBuf {
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!(
                "wgenty-daemon-hook-recorder-{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            dir
        })
        .clone()
    }

    /// Per-test recorder file so concurrently running hook tests never read
    /// each other's events.
    fn recorder_path(test_name: &str) -> std::path::PathBuf {
        recorder_dir().join(format!("{test_name}.jsonl"))
    }

    fn recorder_command(test_name: &str) -> String {
        // Record one `key=value` token per variable; `expand_hook_variables`
        // shell-quotes each expanded value, and the reader splits tokens and
        // strips the single-quote escaping. Absent variables stay as the
        // literal `%key%` token, which the reader treats as absent.
        format!(
            "echo event=%event% subtype=%subtype% stop_reason=%stop_reason% >> {}",
            recorder_path(test_name).display()
        )
    }

    fn recording_hook_manager(test_name: &str, subtype: &str) -> Arc<HookManager> {
        let command = recorder_command(test_name);
        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![
            HookDefinition {
                event: HookEvent::Stop,
                matcher: None,
                when_state: None,
                actions: vec![HookAction::Command {
                    command: command.clone(),
                    timeout_secs: 5,
                }],
            },
            HookDefinition {
                event: HookEvent::Notification,
                matcher: Some(subtype.to_string()),
                when_state: None,
                actions: vec![HookAction::Command {
                    command,
                    timeout_secs: 5,
                }],
            },
        ]);
        Arc::new(hm)
    }

    /// Poll the recorder files until at least `count` Notification records are
    /// present AND the stdin-side JSON for them is completely written (or the
    /// deadline passes, returning whatever exists so the caller's assertion
    /// reports the real count).
    ///
    /// The Notification hook is fired from a detached `tokio::spawn` and runs
    /// an external shell command (`echo … >> FILE; cat >> FILE.stdin`), so
    /// (a) the record line can land some time after the synchronous
    /// `PermissionRequired` / `AskUser` event the tests wait on first, and
    /// (b) the stdin JSON is appended AFTER the record line — a reader that
    /// stops at the first condition can observe a truncated JSON object.
    /// Both raced and failed intermittently under `cargo test --all`.
    async fn wait_for_notification_events(
        test_name: &str,
        count: usize,
    ) -> Vec<NotificationRecord> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let events = recorded_notification_events(test_name);
            let notifications = events.iter().filter(|e| e.0 == "Notification").count();
            let stdin_complete =
                recorded_notification_working_directories(test_name).len() >= count;
            if (notifications >= count && stdin_complete) || std::time::Instant::now() >= deadline {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Swap `DaemonState::hook_manager` (test-only field access; these daemon
    /// tests hold the only strong `Arc` at this point).
    fn install_recording_hook(
        state: &mut Arc<DaemonState>,
        test_name: &str,
        subtype: &str,
    ) -> Arc<HookManager> {
        let hm = recording_hook_manager(test_name, subtype);
        Arc::get_mut(state)
            .expect("state Arc must be unique to install recording hook")
            .hook_manager = Arc::clone(&hm);
        hm
    }

    fn recorded_events(test_name: &str) -> Vec<(String, Option<String>, Option<String>)> {
        let path = recorder_path(test_name);
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        // Each line is `event=.. subtype=.. stop_reason=..`; expanded values
        // arrive shell-quoted ('..'), absent variables stay as `%key%`.
        fn unquote(raw: &str) -> Option<String> {
            if raw.starts_with('%') && raw.ends_with('%') {
                return None;
            }
            // Values arrive shell-quoted ('..') when expanded via
            // `shell_escape`; pass through as-is otherwise.
            match raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                Some(inner) => Some(inner.replace("'\\''", "'")),
                None => Some(raw.to_string()),
            }
        }
        content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| {
                let mut event = None;
                let mut subtype = None;
                let mut stop_reason = None;
                for token in l.split_whitespace() {
                    let Some((key, value)) = token.split_once('=') else {
                        continue;
                    };
                    match key {
                        "event" => event = unquote(value),
                        "subtype" => subtype = unquote(value),
                        "stop_reason" => stop_reason = unquote(value),
                        _ => {}
                    }
                }
                Some((event?, subtype, stop_reason))
            })
            .collect()
    }

    fn clear_recorded_events(test_name: &str) {
        let _ = std::fs::remove_file(recorder_path(test_name));
    }

    /// Recorder command variant that additionally captures `error_summary`
    /// (only present on the Stop context for `stop_reason == "error"`).
    fn error_recorder_command(test_name: &str) -> String {
        format!(
            "echo event=%event% subtype=%subtype% stop_reason=%stop_reason% error_summary=%error_summary% >> {}",
            recorder_path(test_name).display()
        )
    }

    /// Recording hook manager whose Stop hook also records `error_summary`.
    fn error_recording_hook_manager(test_name: &str) -> Arc<HookManager> {
        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![HookDefinition {
            event: HookEvent::Stop,
            matcher: None,
            when_state: None,
            actions: vec![HookAction::Command {
                command: error_recorder_command(test_name),
                timeout_secs: 5,
            }],
        }]);
        Arc::new(hm)
    }

    /// Read recorded error events, returning (event, stop_reason,
    /// error_summary) triples.
    fn recorded_error_events(test_name: &str) -> Vec<(String, Option<String>, Option<String>)> {
        let path = recorder_path(test_name);
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        fn unquote(raw: &str) -> Option<String> {
            if raw.starts_with('%') && raw.ends_with('%') {
                return None;
            }
            match raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                Some(inner) => Some(inner.replace("'\\''", "'")),
                None => Some(raw.to_string()),
            }
        }
        content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| {
                let mut event = None;
                let mut stop_reason = None;
                let mut error_summary = None;
                for token in l.split_whitespace() {
                    let Some((key, value)) = token.split_once('=') else {
                        continue;
                    };
                    match key {
                        "event" => event = unquote(value),
                        "stop_reason" => stop_reason = unquote(value),
                        "error_summary" => error_summary = unquote(value),
                        _ => {}
                    }
                }
                Some((event?, stop_reason, error_summary))
            })
            .collect()
    }

    /// One SSE `data:` line for a streaming chunk carrying a tool_call delta.
    fn tool_call_sse_line(index: usize, id: &str, name: &str, args_fragment: &str) -> String {
        format!(
            "data: {{\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":{},\"id\":\"{}\",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":\"{}\"}}}}]}},\"finish_reason\":null}}]}}\n\n",
            index, id, name, args_fragment
        )
    }

    /// One SSE `data:` line terminating the stream with the given finish
    /// reason and an empty delta.
    fn finish_sse_line(finish_reason: &str) -> String {
        format!(
            "data: {{\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{}\"}}]}}\n\n",
            finish_reason
        )
    }

    /// One server-side turn against a local mock upstream, with the
    /// recording hook manager installed. Returns whether `run_session_turn`
    /// reported success.
    async fn web_run_turn_with_recording_hooks(
        cancel: CancellationToken,
    ) -> (bool, Arc<DaemonState>, tempfile::TempDir) {
        use axum::routing::post;
        use axum::Router;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        #[derive(Default)]
        struct MockUpstream {
            main_calls: AtomicUsize,
        }

        async fn chat_handler(
            axum::extract::State(upstream): axum::extract::State<Arc<MockUpstream>>,
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            let stream = body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !stream {
                upstream.main_calls.fetch_add(1, AtomicOrdering::SeqCst);
                return axum::Json(serde_json::json!({
                    "id": "resp-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "test-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "done"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
                }))
                .into_response();
            }
            upstream.main_calls.fetch_add(1, AtomicOrdering::SeqCst);
            let sse = concat!(
                "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            ([("content-type", "text/event-stream")], sse.to_string()).into_response()
        }

        let upstream = Arc::new(MockUpstream::default());
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_handler))
            .with_state(Arc::clone(&upstream));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = Arc::new(DaemonState::new(app).await);
        install_recording_hook(&mut state, "normal_turn", "permission_prompt");
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id("hook-sess", None)
                    .with_project(temp.path().to_path_buf()),
            )
            .await
            .unwrap();

        let ok = run_session_turn(
            &state,
            "hook-sess",
            "run-hook-1",
            "hello".to_string(),
            false,
            cancel,
        )
        .await;
        (ok, state, temp)
    }

    fn stop_reason_of(entry: &(String, Option<String>, Option<String>)) -> Option<&str> {
        entry.2.as_deref()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_hook_fires_once_with_reason_stop_on_normal_turn() {
        clear_recorded_events("normal_turn");
        let (ok, state, _temp) = web_run_turn_with_recording_hooks(CancellationToken::new()).await;
        assert!(ok, "ordinary web run must succeed");
        let stops: Vec<_> = recorded_events("normal_turn")
            .into_iter()
            .filter(|e| e.0 == "Stop")
            .collect();
        assert_eq!(stops.len(), 1, "exactly one Stop hook per completed turn");
        assert_eq!(
            stop_reason_of(&stops[0]),
            Some("stop"),
            "normal completion must report stop_reason=stop"
        );
        let buffer = state.session_buffer("hook-sess");
        let turn_errors: Vec<u64> = buffer
            .read()
            .expect("buffer lock")
            .events_after(0)
            .filter(|e| e.kind == SessionEventKind::TurnError)
            .map(|e| e.seq)
            .collect();
        assert!(turn_errors.is_empty(), "normal turn publishes no TurnError");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_hook_fires_with_reason_cancelled_on_cancel() {
        clear_recorded_events("cancel_turn");

        // Upstream that holds every streaming response open until the test
        // drops the connection (test abort), so the run is guaranteed to be
        // in flight when we cancel.
        async fn hanging_chat_handler(
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            let stream = body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !stream {
                // Non-stream (compaction) — not expected mid-turn; give a
                // benign response so nothing panics if it happens.
                return axum::Json(serde_json::json!({
                    "id": "resp-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "test-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "{}"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
                .into_response();
            }
            // Stream: emit one chunk, then hang forever. Keep the sender alive
            // in the response stream (via a leaked channel) so the client
            // never sees EOF — the run parks on `byte_stream.next()` and the
            // cancel token wins the `select!`.
            let chunk = "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"think\"},\"finish_reason\":null}]}\n\n";
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<
                Result<axum::body::Bytes, std::convert::Infallible>,
            >();
            let _ = tx.send(Ok(axum::body::Bytes::from_static(chunk.as_bytes())));
            // Leak `tx` so the channel never closes: the client sees one
            // chunk then an idle stream (no [DONE], no EOF) forever.
            std::mem::forget(tx);
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from_stream(
                    tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
                ))
                .expect("hanging sse response")
        }

        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(hanging_chat_handler),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        // Keep the stream wait bounded but long enough for the cancel.
        settings.agent.stream_idle_timeout_secs = 30;
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = Arc::new(DaemonState::new(app).await);
        install_recording_hook(&mut state, "cancel_turn", "permission_prompt");
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id("hook-cancel", None)
                    .with_project(temp.path().to_path_buf()),
            )
            .await
            .unwrap();

        let cancel = CancellationToken::new();
        let cancel_for_turn = cancel.clone();
        let state_for_turn = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            run_session_turn(
                &state_for_turn,
                "hook-cancel",
                "run-cancel",
                "hello".to_string(),
                false,
                cancel_for_turn,
            )
            .await
        });
        // Wait until the run is inside the loop AND has not yet published a
        // terminal `TurnDone` — only then is the loop guaranteed to still be
        // in flight when we cancel.
        let buffer = state.session_buffer("hook-cancel");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (saw_delta, saw_turn_done) = {
                let buf = buffer.read().expect("buffer lock");
                let mut saw_delta = false;
                let mut saw_turn_done = false;
                for e in buf.events_after(0) {
                    match e.kind {
                        SessionEventKind::ContentDelta => saw_delta = true,
                        SessionEventKind::TurnDone => saw_turn_done = true,
                        _ => {}
                    }
                }
                (saw_delta, saw_turn_done)
            };
            if saw_delta && !saw_turn_done {
                break;
            }
            if tokio::time::Instant::now() > deadline {
                panic!("run never reached a cancellable in-flight state");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let _ok = handle.await.expect("turn task completes");
        // `run_session_turn` returns `final_save_succeeded` (not the select
        // result), so a cancelled run may still return true here; the
        // observable contract is the Stop hook's stop_reason.
        let stops: Vec<_> = recorded_events("cancel_turn")
            .into_iter()
            .filter(|e| e.0 == "Stop")
            .collect();
        assert_eq!(stops.len(), 1, "exactly one Stop hook per turn exit");
        assert_eq!(
            stop_reason_of(&stops[0]),
            Some("cancelled"),
            "cancellation must report stop_reason=cancelled"
        );
    }

    async fn hook_test_state() -> (Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        (Arc::new(DaemonState::new(app).await), temp)
    }

    /// Test-only tool that the permission policy cannot classify (fails
    /// closed to one Ask per session, recorded under `tool:<name>`), letting
    /// the mock upstream drive multi-round runs with tool calls.
    struct AlwaysAskRoundProbeTool;

    #[async_trait]
    impl Tool for AlwaysAskRoundProbeTool {
        fn name(&self) -> &str {
            "hook_round_probe"
        }
        fn description(&self) -> &str {
            "test-only tool that drives multi-round daemon runs"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            Ok(crate::tools::ToolOutput::text("ok"))
        }
    }

    /// A daemon turn against a local mock upstream that answers every main
    /// round with a `hook_round_probe` tool call and every non-stream
    /// (compaction) request with an empty completion, with
    /// `agent.max_rounds = 1`. The run must hit
    /// `RuntimeError::MaxRoundsExceeded` on the second round and fire the
    /// Stop hook exactly once with `stop_reason == "aborted"`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_hook_fires_with_reason_aborted_on_max_rounds_exceeded() {
        let test_name = "max_rounds_turn";
        clear_recorded_events(test_name);

        async fn tool_call_chat_handler(
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            let stream = body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !stream {
                // Non-stream (compaction): benign empty completion.
                return axum::Json(serde_json::json!({
                    "id": "resp-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "test-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": ""},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
                .into_response();
            }
            let sse = format!(
                "{}{}{}",
                tool_call_sse_line(0, "call-1", "hook_round_probe", "{}"),
                finish_sse_line("tool_calls"),
                "data: [DONE]\n\n"
            );
            ([("content-type", "text/event-stream")], sse).into_response()
        }

        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(tool_call_chat_handler),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        settings.agent.max_rounds = Some(1);
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = DaemonState::new(app).await;
        // Register the probe tool on the daemon's own registry (which already
        // carries the exec-session wiring, including the static root-cause
        // route that `root_context` consults) and re-point the executor at
        // it so the mock tool call resolves.
        let registry = Arc::clone(&state.tool_registry);
        registry.register(Box::new(AlwaysAskRoundProbeTool));
        let rules = state.tool_executor.session_rules_handle();
        let policy = state.tool_executor.policy().clone();
        state.tool_executor =
            crate::tools::executor::ToolExecutor::new(Arc::clone(&registry), policy)
                .with_shared_session_rules(rules);
        let mut state = Arc::new(state);
        let hm = error_recording_hook_manager(test_name);
        Arc::get_mut(&mut state)
            .expect("state Arc must be unique to install recording hook")
            .hook_manager = Arc::clone(&hm);
        // Auto-approve the probe tool's policy Ask (session-scoped Yolo
        // override) so the run reaches the second round without a human in
        // the loop.
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id("hook-max-rounds", None)
                    .with_project(temp.path().to_path_buf())
                    .with_permission_override(crate::permissions::PermissionModeEntry {
                        root_mode: crate::config::RootPermissionMode::Yolo,
                        effective_mode: crate::sandbox::EffectiveMode::Yolo,
                    }),
            )
            .await
            .unwrap();

        let ok = run_session_turn(
            &state,
            "hook-max-rounds",
            "run-max-rounds",
            "hello".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        // `run_session_turn` returns final_save_succeeded (not the loop
        // result), so the abort surfaces as the terminal turn_error event,
        // not the return value.
        let _ = ok;
        let buffer = state.session_buffer("hook-max-rounds");
        let turn_errors: Vec<u64> = buffer
            .read()
            .expect("buffer lock")
            .events_after(0)
            .filter(|e| e.kind == SessionEventKind::TurnError)
            .map(|e| e.seq)
            .collect();
        assert_eq!(
            turn_errors.len(),
            1,
            "a max-rounds abort must surface exactly one terminal turn_error"
        );
        let stops: Vec<_> = recorded_error_events(test_name)
            .into_iter()
            .filter(|e| e.0 == "Stop")
            .collect();
        assert_eq!(stops.len(), 1, "exactly one Stop hook per turn exit");
        assert_eq!(
            stops[0].1.as_deref(),
            Some("aborted"),
            "MaxRoundsExceeded must report stop_reason=aborted"
        );
        assert!(stops[0].2.is_none(), "aborted carries no error_summary");
    }

    /// A daemon turn against a mock upstream that emits a provider error
    /// payload mid-stream (`stream_max_retries = 0`), so the loop fails with
    /// a stream RuntimeError. The Stop hook must fire exactly once with
    /// `stop_reason == "error"`, a present `error_summary` of at most 500
    /// characters, and the session `turn_error` event must precede the Stop
    /// hook fire (TurnError seq < TurnDone seq).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_hook_fires_with_reason_error_and_summary_on_provider_failure() {
        let test_name = "provider_error_turn";
        clear_recorded_events(test_name);

        async fn failing_chat_handler(
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            let stream = body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !stream {
                return axum::Json(serde_json::json!({
                    "id": "resp-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "test-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": ""},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
                .into_response();
            }
            let sse = concat!(
                "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
                "data: {\"error\":{\"message\":\"unexpected EOF\",\"type\":\"server_error\",\"code\":\"internal_server_error\"}}\n\n",
                "data: [DONE]\n\n",
            );
            ([("content-type", "text/event-stream")], sse.to_string()).into_response()
        }

        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(failing_chat_handler),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        settings.agent.stream_max_retries = 0;
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = Arc::new(DaemonState::new(app).await);
        let hm = error_recording_hook_manager(test_name);
        Arc::get_mut(&mut state)
            .expect("state Arc must be unique to install recording hook")
            .hook_manager = Arc::clone(&hm);
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id("hook-provider-error", None)
                    .with_project(temp.path().to_path_buf()),
            )
            .await
            .unwrap();

        let ok = run_session_turn(
            &state,
            "hook-provider-error",
            "run-provider-error",
            "hello".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        // `run_session_turn` returns final_save_succeeded (not the loop
        // result); the failure is observable via the terminal turn_error
        // event and the Stop hook variables below.
        let _ = ok;

        // 1. Stop hook: exactly once, reason=error, summary present and ≤500.
        let stops: Vec<_> = recorded_error_events(test_name)
            .into_iter()
            .filter(|e| e.0 == "Stop")
            .collect();
        assert_eq!(stops.len(), 1, "exactly one Stop hook per turn exit");
        assert_eq!(
            stops[0].1.as_deref(),
            Some("error"),
            "a runtime error must report stop_reason=error"
        );
        let summary = stops[0]
            .2
            .as_deref()
            .expect("error stop must carry error_summary");
        assert!(!summary.is_empty(), "error_summary must not be empty");
        assert!(
            summary.chars().count() <= 500,
            "error_summary must be truncated to at most 500 chars, got {}",
            summary.chars().count()
        );

        // 2. Ordering: the session turn_error event precedes the Stop hook
        // fire. The daemon sink publishes TurnError inside the `select!`
        // before `run_session_turn` awaits fire_stop; a FAILED run publishes
        // no terminal TurnDone, so the last post-loop event (TurnContext,
        // published only after fire_stop returns) is the Stop hook's upper
        // bound — TurnError.seq < TurnContext.seq proves the turn_error event
        // reached subscribers before the Stop hook fired.
        let buffer = state.session_buffer("hook-provider-error");
        let (turn_error_seqs, turn_context_seqs): (Vec<u64>, Vec<u64>) = {
            let buf = buffer.read().expect("buffer lock");
            let mut turn_error_seqs = Vec::new();
            let mut turn_context_seqs = Vec::new();
            for e in buf.events_after(0) {
                match e.kind {
                    SessionEventKind::TurnError => turn_error_seqs.push(e.seq),
                    SessionEventKind::TurnContext => turn_context_seqs.push(e.seq),
                    _ => {}
                }
            }
            (turn_error_seqs, turn_context_seqs)
        };
        assert_eq!(
            turn_error_seqs.len(),
            1,
            "exactly one terminal turn_error per failed run"
        );
        assert!(
            !turn_context_seqs.is_empty(),
            "a failed run still publishes TurnContext after the Stop hook"
        );
        assert!(
            turn_error_seqs[0] < turn_context_seqs[0],
            "turn_error (seq {}) must precede TurnContext (seq {}), which is \
             published only after fire_stop returns — so the turn_error event \
             reached subscribers before the Stop hook fired",
            turn_error_seqs[0],
            turn_context_seqs[0]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_hook_absent_when_run_never_starts() {
        clear_recorded_events("ghost_turn");
        let (mut state, _temp) = hook_test_state().await;
        install_recording_hook(&mut state, "ghost_turn", "permission_prompt");
        // No persisted session for "ghost-sess": run_session_turn fails at
        // step 1 (session vanished) and returns before entering the loop.
        let ok = run_session_turn(
            &state,
            "ghost-sess",
            "run-ghost",
            "hello".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        assert!(!ok, "run without a persisted session must fail");
        assert!(
            recorded_events("ghost_turn").iter().all(|e| e.0 != "Stop"),
            "pre-loop failure paths must not fire Stop hooks"
        );
    }

    // ── Notification hooks (Task 3.3) ─────────────────────────────────────

    /// Recording hook defs for `resolve_ask` / `ask_user_question` tests:
    /// Notification with the given subtype matcher writes to the test's
    /// recorder file.
    fn notification_recording_manager(test_name: &str, subtype: &str) -> Arc<HookManager> {
        let command = recorder_command_for(test_name);
        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![HookDefinition {
            event: HookEvent::Notification,
            matcher: Some(subtype.to_string()),
            when_state: None,
            actions: vec![HookAction::Command {
                command,
                timeout_secs: 5,
            }],
        }]);
        Arc::new(hm)
    }

    fn recorder_command_for(test_name: &str) -> String {
        format!(
            "echo event=%event% subtype=%subtype% tool_name=%tool% stop_reason=%stop_reason% question=%input% permission=%permission% >> {}; cat >> {}.stdin",
            recorder_path(test_name).display(),
            recorder_path(test_name).display()
        )
    }

    /// (event, subtype, tool_name, question, permission) for one recorded
    /// Notification fire.
    type NotificationRecord = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    /// Read recorded events, returning (event, subtype, tool_name, question,
    /// permission) tuples.
    fn recorded_notification_events(test_name: &str) -> Vec<NotificationRecord> {
        let path = recorder_path(test_name);
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        fn unquote(raw: &str) -> Option<String> {
            if raw.starts_with('%') && raw.ends_with('%') {
                return None;
            }
            match raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                Some(inner) => Some(inner.replace("'\\''", "'")),
                None => Some(raw.to_string()),
            }
        }
        content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| {
                let mut event = None;
                let mut subtype = None;
                let mut tool_name = None;
                let mut question = None;
                let mut permission = None;
                for token in l.split_whitespace() {
                    let Some((key, value)) = token.split_once('=') else {
                        continue;
                    };
                    match key {
                        "event" => event = unquote(value),
                        "subtype" => subtype = unquote(value),
                        "tool_name" => tool_name = unquote(value),
                        "question" => question = unquote(value),
                        "permission" => permission = unquote(value),
                        _ => {}
                    }
                }
                Some((event?, subtype, tool_name, question, permission))
            })
            .collect()
    }

    fn clear_notification_events(test_name: &str) {
        let path = recorder_path(test_name);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.stdin", path.display()));
    }

    fn recorded_notification_working_directories(test_name: &str) -> Vec<String> {
        let path = format!("{}.stdin", recorder_path(test_name).display());
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        content
            .split("}{")
            .map(|chunk| {
                let object = match (chunk.starts_with('{'), chunk.ends_with('}')) {
                    (true, true) => chunk.to_string(),
                    (true, false) => format!("{chunk}}}"),
                    (false, true) => format!("{{{chunk}"),
                    (false, false) => format!("{{{chunk}}}"),
                };
                let parsed = serde_json::from_str::<serde_json::Value>(&object).ok();
                // A partially-flushed trailing chunk parses as None;
                // `wait_for_notification_events` treats a short result as
                // "not yet complete" and polls again instead of panicking.
                parsed.and_then(|v| v["working_directory"].as_str().map(str::to_string))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flatten()
            .collect()
    }

    /// A state-callback tool that the permission policy cannot classify,
    /// forcing a `PolicyDecision::Ask` escalation through `resolve_ask`.
    struct UnclassifiedHookProbeTool;

    #[async_trait]
    impl Tool for UnclassifiedHookProbeTool {
        fn name(&self) -> &str {
            "hook_unclassified_probe"
        }
        fn description(&self) -> &str {
            "test-only tool that triggers a policy Ask"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            Ok(crate::tools::ToolOutput::text("ok"))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resolve_ask_fires_permission_prompt_notification_before_waiter() {
        let test_name = "resolve_ask_notification";
        clear_notification_events(test_name);

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = DaemonState::new(app).await;
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        registry.register(Box::new(UnclassifiedHookProbeTool));
        state.tool_registry = Arc::clone(&registry);
        let rules = state.tool_executor.session_rules_handle();
        let policy = state.tool_executor.policy().clone();
        let hm = notification_recording_manager(test_name, "permission_prompt");
        state.hook_manager = Arc::clone(&hm);
        state.tool_executor =
            crate::tools::executor::ToolExecutor::new(Arc::clone(&registry), policy)
                .with_shared_session_rules(rules)
                .with_hooks(hm);
        let state = Arc::new(state);

        let root = temp.path().to_path_buf();
        let port = RootToolPort::new(
            &state,
            "hook-notify-sess",
            "run-1",
            root.clone(),
            AgentExecutionContext::root(SessionId::new("hook-notify-sess")),
        );

        // Spawn the execute call (it will block in resolve_ask → indefinite).
        let port = Arc::new(port);
        let port_clone = Arc::clone(&port);
        let exec_handle = tokio::spawn(async move {
            port_clone
                .execute(ToolRequest {
                    name: "hook_unclassified_probe".into(),
                    arguments: serde_json::json!({}),
                    session_id: "hook-notify-sess".into(),
                    turn_id: None,
                    invocation_id: Some("inv-1".into()),
                    parallel: false,
                })
                .await
        });

        // Wait for the PermissionRequired event via the session replay buffer
        // (the hub subscriber would miss events published before subscribe).
        let buffer = state.session_buffer("hook-notify-sess");
        let mut request_id = None;
        for _ in 0..100 {
            let found = {
                let buf = buffer.read().expect("buffer lock");
                let id = buf
                    .events_after(0)
                    .find(|e| e.kind == SessionEventKind::PermissionRequired)
                    .map(|event| {
                        event.data["request_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string()
                    });
                id
            };
            if let Some(id) = found {
                request_id = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let request_id =
            request_id.expect("PermissionRequired event must be published before waiter resolves");

        // The recording hook must have fired BEFORE we resolve the waiter.
        let events = wait_for_notification_events(test_name, 1).await;
        let notif: Vec<_> = events.iter().filter(|e| e.0 == "Notification").collect();
        assert_eq!(
            notif.len(),
            1,
            "exactly one permission_prompt Notification must fire before waiter resolves"
        );
        assert_eq!(
            notif[0].1.as_deref(),
            Some("permission_prompt"),
            "subtype must be permission_prompt"
        );
        assert_eq!(
            notif[0].2.as_deref(),
            Some("hook_unclassified_probe"),
            "tool_name must carry the tool that triggered the ask"
        );
        assert!(
            notif[0].4.is_some(),
            "permission variable must carry the policy reason"
        );
        assert_eq!(
            recorded_notification_working_directories(test_name),
            vec![root.to_string_lossy().to_string()],
            "permission_prompt must run in the session effective root"
        );

        // Resolve the waiter so the execute call completes.
        state.permission_bridge.resolve(&request_id, true).await;
        let resp = exec_handle.await.expect("execute task completes");
        assert!(resp.success, "approved execution must succeed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ask_user_question_fires_idle_prompt_notification_before_waiter() {
        let test_name = "ask_user_question_notification";
        clear_notification_events(test_name);

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = DaemonState::new(app).await;
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        registry.register(Box::new(UnclassifiedHookProbeTool));
        state.tool_registry = Arc::clone(&registry);
        let rules = state.tool_executor.session_rules_handle();
        let policy = state.tool_executor.policy().clone();
        let hm = notification_recording_manager(test_name, "idle_prompt");
        state.hook_manager = Arc::clone(&hm);
        state.tool_executor =
            crate::tools::executor::ToolExecutor::new(Arc::clone(&registry), policy)
                .with_shared_session_rules(rules)
                .with_hooks(hm);
        let state = Arc::new(state);

        let root = temp.path().to_path_buf();
        let port = RootToolPort::new(
            &state,
            "hook-ask-sess",
            "run-1",
            root.clone(),
            AgentExecutionContext::root(SessionId::new("hook-ask-sess")),
        );

        let args = serde_json::json!({
            "question": "Which option?",
            "options": [{"label": "A", "description": "option A"}],
            "multiSelect": false,
        });

        // Spawn the ask (blocks until the interaction bridge resolves).
        let ask_handle = tokio::spawn({
            let port = Arc::new(port);
            async move { port.ask_user_question(&args).await }
        });

        // Wait for the AskUser event via the session replay buffer.
        let buffer = state.session_buffer("hook-ask-sess");
        let mut request_id = None;
        for _ in 0..100 {
            let found = {
                let buf = buffer.read().expect("buffer lock");
                let id = buf
                    .events_after(0)
                    .find(|e| e.kind == SessionEventKind::AskUser)
                    .map(|event| {
                        event.data["request_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string()
                    });
                id
            };
            if let Some(id) = found {
                request_id = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let request_id =
            request_id.expect("AskUser event must be published before the waiter resolves");

        // The recording hook must have fired BEFORE we resolve the waiter.
        let events = wait_for_notification_events(test_name, 1).await;
        let notif: Vec<_> = events.iter().filter(|e| e.0 == "Notification").collect();
        assert_eq!(
            notif.len(),
            1,
            "exactly one idle_prompt Notification must fire before waiter resolves"
        );
        assert_eq!(
            notif[0].1.as_deref(),
            Some("idle_prompt"),
            "subtype must be idle_prompt"
        );
        assert_eq!(
            recorded_notification_working_directories(test_name),
            vec![root.to_string_lossy().to_string()],
            "idle_prompt must run in the session effective root"
        );

        // Resolve the interaction so ask_user_question returns.
        state
            .interaction_bridge
            .resolve(&request_id, "A".to_string())
            .await;
        let answer = ask_handle.await.expect("ask task completes");
        assert_eq!(
            answer, "A",
            "ask_user_question must return the resolved answer"
        );
    }

    fn ev(seq: u64) -> SessionEvent {
        SessionEvent {
            seq,
            session_id: "s".into(),
            run_id: "r".into(),
            kind: SessionEventKind::Save,
            data: serde_json::json!({}),
        }
    }

    #[test]
    fn catch_up_matrix() {
        let mut buf = SessionEventBuffer::new(4);
        for seq in 3..=6 {
            buf.push(ev(seq));
        }
        assert!(matches!(plan_catch_up(None, &buf), CatchUp::LiveOnly));
        assert!(matches!(plan_catch_up(Some(6), &buf), CatchUp::UpToDate));
        match plan_catch_up(Some(4), &buf) {
            CatchUp::Replay(evs) => {
                assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5, 6])
            }
            other => panic!("expected Replay, got {other:?}"),
        }
        assert!(matches!(
            plan_catch_up(Some(1), &buf),
            CatchUp::SyncLost { latest_seq: 6 }
        ));
        let empty = SessionEventBuffer::new(4);
        assert!(matches!(
            plan_catch_up(Some(9), &empty),
            CatchUp::SyncLost { latest_seq: 0 }
        ));
    }

    /// The extracted subscription primitive must compute the same `after=`
    /// catch-up decision and seam as the SSE handler (design §2.2), and
    /// subscribe to the hub before the caller replays (seam invariant).
    #[test]
    fn subscribe_session_events_plans_catch_up_and_seam() {
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(4)));
        {
            let mut buf = buffer.write().expect("buffer lock poisoned");
            for seq in 3..=6 {
                buf.push(ev(seq));
            }
        }
        let (hub, _keep) = tokio::sync::broadcast::channel(8);

        // No cursor → live-only, seam starts at 0.
        let sub = subscribe_session_events(None, &buffer, &hub);
        assert!(matches!(&sub.catch_up, CatchUp::LiveOnly));
        assert_eq!(sub.seam_seq, 0);

        // Buffer covers after+1 → replay [5,6], seam = last replayed seq.
        let sub = subscribe_session_events(Some(4), &buffer, &hub);
        match &sub.catch_up {
            CatchUp::Replay(evs) => {
                assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5, 6])
            }
            other => panic!("expected Replay, got {other:?}"),
        }
        assert_eq!(sub.seam_seq, 6);

        // Cursor fell out of the buffer → SyncLost, seam = latest buffered seq.
        let sub = subscribe_session_events(Some(1), &buffer, &hub);
        assert!(matches!(&sub.catch_up, CatchUp::SyncLost { latest_seq: 6 }));
        assert_eq!(sub.seam_seq, 6);

        // Cursor already at/after latest → nothing missed, seam = cursor.
        let sub = subscribe_session_events(Some(6), &buffer, &hub);
        assert!(matches!(&sub.catch_up, CatchUp::UpToDate));
        assert_eq!(sub.seam_seq, 6);
    }

    /// The lagged-resync helper advances the seam past the latest buffered
    /// seq and returns the `sync_lost` event — the behavior both the SSE
    /// handler and the upcoming WebSocket endpoint need (design §2.3).
    #[test]
    fn lagged_resync_advances_seam_and_builds_sync_lost() {
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(4)));
        {
            let mut buf = buffer.write().expect("buffer lock poisoned");
            for seq in 1..=10 {
                buf.push(ev(seq));
            }
        }
        let mut seam = 8;
        let sync = plan_lagged_resync("s", &mut seam, &buffer);
        assert_eq!(sync.kind, SessionEventKind::SyncLost);
        assert_eq!(sync.data["reason"], "lagged");
        assert_eq!(sync.data["latest_seq"], 10);
        assert_eq!(seam, 10);
    }

    /// Cursor resume (`after=3`): replay covers `seq > after` only, then the
    /// live tail continues from `seam_seq` with no duplicate and no gap.
    #[test]
    fn subscribe_cursor_replay_seams_into_live_without_gap_or_dup() {
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(8)));
        {
            let mut buf = buffer.write().expect("buffer lock poisoned");
            for seq in 3..=6 {
                buf.push(ev(seq));
            }
        }
        let (hub, _keep) = tokio::sync::broadcast::channel(16);

        let mut sub = subscribe_session_events(Some(3), &buffer, &hub);
        let replayed: Vec<u64> = match &sub.catch_up {
            CatchUp::Replay(events) => events.iter().map(|e| e.seq).collect(),
            other => panic!("expected Replay after cursor resume, got {other:?}"),
        };
        assert_eq!(replayed, vec![4, 5, 6]);
        assert_eq!(sub.seam_seq, 6);

        // Live publishes after subscription. A duplicate of the seam event
        // must be filtered out; events after the seam must flow through.
        hub.send(ev(6)).expect("hub send");
        hub.send(ev(7)).expect("hub send");
        hub.send(ev(8)).expect("hub send");

        let mut live = Vec::new();
        while let Ok(event) = sub.live.try_recv() {
            if event.seq > sub.seam_seq {
                live.push(event.seq);
            }
        }
        assert_eq!(live, vec![7, 8]);

        // Seam invariant: replay ∪ live is exactly 4..=8 — contiguous,
        // nothing duplicated, nothing dropped.
        let mut combined = replayed;
        combined.extend(live);
        assert_eq!(combined, vec![4, 5, 6, 7, 8]);
    }

    /// Cursor slipped out of the replay window → `SyncLost{latest_seq}` with
    /// the seam advanced to `latest_seq`; an empty buffer (fresh daemon)
    /// reports `latest_seq: 0`.
    #[test]
    fn subscribe_sync_lost_on_stale_cursor_and_empty_buffer() {
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(4)));
        {
            let mut buf = buffer.write().expect("buffer lock poisoned");
            for seq in 3..=6 {
                buf.push(ev(seq));
            }
        }
        let (hub, _keep) = tokio::sync::broadcast::channel(16);

        // `after = 1`: 1 + 1 < oldest_seq(3) → the cursor is gone.
        let sub = subscribe_session_events(Some(1), &buffer, &hub);
        assert!(matches!(sub.catch_up, CatchUp::SyncLost { latest_seq: 6 }));
        assert_eq!(sub.seam_seq, 6);

        // Empty buffer → nothing to resume from.
        let empty = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(4)));
        let sub = subscribe_session_events(Some(9), &empty, &hub);
        assert!(matches!(sub.catch_up, CatchUp::SyncLost { latest_seq: 0 }));
        assert_eq!(sub.seam_seq, 0);
    }

    /// Two subscribers on the same hub see the identical live sequence and
    /// draining one never consumes the other's events.
    #[test]
    fn multiple_subscribers_receive_identical_independent_sequence() {
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(8)));
        let (hub, _keep) = tokio::sync::broadcast::channel(16);

        let mut sub_a = subscribe_session_events(None, &buffer, &hub);
        let mut sub_b = subscribe_session_events(None, &buffer, &hub);
        assert!(matches!(sub_a.catch_up, CatchUp::LiveOnly));
        assert!(matches!(sub_b.catch_up, CatchUp::LiveOnly));

        for seq in 1..=5 {
            hub.send(ev(seq)).expect("hub send");
        }

        let mut a_seqs = Vec::new();
        while let Ok(event) = sub_a.live.try_recv() {
            a_seqs.push(event.seq);
        }
        let mut b_seqs = Vec::new();
        while let Ok(event) = sub_b.live.try_recv() {
            b_seqs.push(event.seq);
        }

        assert_eq!(a_seqs, vec![1, 2, 3, 4, 5]);
        assert_eq!(b_seqs, vec![1, 2, 3, 4, 5]);
    }

    /// On an empty buffer `plan_lagged_resync` has no newer cursor to jump to,
    /// so it keeps the current seam and reports that as `latest_seq`.
    #[test]
    fn lagged_resync_on_empty_buffer_keeps_seam() {
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(4)));
        let mut seam = 7;
        let sync = plan_lagged_resync("s", &mut seam, &buffer);
        assert_eq!(sync.kind, SessionEventKind::SyncLost);
        assert_eq!(sync.data["reason"], "lagged");
        assert_eq!(sync.data["latest_seq"], 7);
        assert_eq!(seam, 7);
    }

    #[test]
    fn buffer_evicts_oldest_when_full() {
        let mut buf = SessionEventBuffer::new(3);
        for seq in 1..=5 {
            buf.push(ev(seq));
        }
        assert_eq!(buf.oldest_seq(), Some(3));
        assert_eq!(buf.latest_seq(), Some(5));
        let after: Vec<u64> = buf.events_after(3).map(|e| e.seq).collect();
        assert_eq!(after, vec![4, 5]);
    }

    #[test]
    fn buffer_empty_bounds() {
        let buf = SessionEventBuffer::new(3);
        assert_eq!(buf.oldest_seq(), None);
        assert_eq!(buf.latest_seq(), None);
        assert_eq!(buf.events_after(0).count(), 0);
    }

    #[tokio::test]
    async fn lagged_subscriber_receives_sync_lost() {
        // 小容量 hub + 不消费的 receiver，制造 Lagged。
        let (hub, _keep) = tokio::sync::broadcast::channel(2);
        let mut slow = hub.subscribe();
        for seq in 1..=10u64 {
            let _ = hub.send(ev(seq));
        }
        // 模拟 get_session_events 的 Lagged 分支逻辑：
        let n = match slow.recv().await {
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => n,
            other => panic!("expected Lagged, got {other:?}"),
        };
        assert!(n > 0);
        let sync = sync_lost_event("s", "lagged", ev(10).seq);
        assert_eq!(sync.kind, SessionEventKind::SyncLost);
        assert_eq!(sync.data["reason"], "lagged");
        assert_eq!(sync.data["latest_seq"], 10);
    }

    /// Read one SSE `data:` frame from a response body stream and parse the
    /// [`SessionEvent`] it carries.
    async fn next_sse_event<E>(
        body: &mut (impl Stream<Item = Result<axum::body::Bytes, E>> + Unpin),
    ) -> SessionEvent {
        use futures::StreamExt as _;
        let frame = tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("SSE frame within timeout")
            .expect("stream still open")
            .ok()
            .expect("frame bytes ok");
        let text = String::from_utf8(frame.to_vec()).expect("utf8 frame");
        let line = text.lines().next().expect("non-empty SSE frame");
        let json = line.trim_start_matches("data:").trim_start();
        serde_json::from_str(json).expect("SessionEvent JSON")
    }

    /// Handler-level: a live subscriber that falls behind (broadcast `Lagged`)
    /// receives an out-of-band `sync_lost` on ITS connection only, and the
    /// stream stays open for subsequent live events (design §2.3).
    #[tokio::test]
    async fn sse_handler_sends_sync_lost_to_lagged_subscriber() {
        use axum::response::IntoResponse;

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = DaemonState::new(app).await;
        // Tiny hub so a paused subscriber lags after a few publishes.
        state.session_event_hub = tokio::sync::broadcast::channel(2).0;
        let state = Arc::new(state);

        let sid = "s".to_string();
        state
            .session_manager
            .save(&crate::context::memory_session::Session::with_id(
                sid.clone(),
                None,
            ))
            .await
            .expect("save session");

        let sse = get_session_events(
            State(state.clone()),
            Path(sid.clone()),
            Query(SessionEventsQuery { after: None }),
        )
        .await
        .expect("handler must accept the subscription");
        let mut body = sse.into_response().into_body().into_data_stream();

        // Publish more events than the hub holds before the handler's spawned
        // task gets scheduled (current-thread runtime, no await in between),
        // so its receiver is guaranteed to lag.
        let sink = DaemonEventSink::new(
            sid.clone(),
            "r".into(),
            state.session_event_hub.clone(),
            state.session_seq_counter(&sid),
            state.session_buffer(&sid),
        );
        for _ in 0..10 {
            sink.publish(SessionEventKind::Save, serde_json::json!({}));
        }

        // First frame must be the out-of-band sync_lost for THIS connection.
        let lost = next_sse_event(&mut body).await;
        assert_eq!(lost.kind, SessionEventKind::SyncLost);
        assert_eq!(lost.seq, 0, "sync_lost is control-plane, not run output");
        assert_eq!(lost.session_id, "s");
        assert_eq!(lost.data["reason"], "lagged");
        assert_eq!(lost.data["latest_seq"], 10);

        // The stream stays open: the next live event (past the new seam) is
        // still delivered on the same connection.
        sink.publish(SessionEventKind::Save, serde_json::json!({}));
        let live = next_sse_event(&mut body).await;
        assert_eq!(live.kind, SessionEventKind::Save);
        assert_eq!(live.seq, 11);
    }

    #[tokio::test]
    async fn publish_writes_to_hub_and_buffer() {
        let (hub, mut rx) = tokio::sync::broadcast::channel(16);
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(8)));
        let sink = DaemonEventSink::new(
            "s1".into(),
            "r1".into(),
            hub,
            Arc::new(AtomicU64::new(1)),
            buffer.clone(),
        );
        sink.publish(SessionEventKind::Save, serde_json::json!({}));
        let got = rx.recv().await.expect("hub event");
        assert_eq!(got.seq, 1);
        let buf = buffer.read().expect("buffer lock poisoned");
        assert_eq!(buf.latest_seq(), Some(1));
    }

    #[test]
    fn maps_runtime_events_to_session_events() {
        let (hub, mut rx) = tokio::sync::broadcast::channel(16);
        let sink = DaemonEventSink::new(
            "s1".into(),
            "r1".into(),
            hub,
            Arc::new(AtomicU64::new(1)),
            Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16))),
        );
        sink.emit(RuntimeEvent::ContentDelta("hi".into()));
        sink.emit(RuntimeEvent::ReasoningDelta("think".into()));
        sink.emit(RuntimeEvent::ToolStart {
            name: "file_read".into(),
            args: serde_json::json!({"path":"a"}),
        });
        sink.emit(RuntimeEvent::SaveSession);
        let e1 = rx.try_recv().unwrap();
        assert_eq!(e1.kind, SessionEventKind::ContentDelta);
        assert_eq!(e1.data["text"], "hi");
        assert_eq!(e1.seq, 1);
        let e2 = rx.try_recv().unwrap();
        assert_eq!(e2.kind, SessionEventKind::ReasoningDelta);
        let e3 = rx.try_recv().unwrap();
        assert_eq!(e3.kind, SessionEventKind::ToolStart);
        assert_eq!(e3.data["name"], "file_read");
        let e4 = rx.try_recv().unwrap();
        assert_eq!(e4.kind, SessionEventKind::Save);
        // seq 单调递增
        assert_eq!(e4.seq, 4);
    }

    #[test]
    fn unmapped_variants_are_skipped() {
        // v2 status contract: Connecting/PreparingTools/CompactionStarted now
        // broadcast PhaseChanged (daemon-truth phases); truly unmapped noise
        // (BackgroundTaskResult) still produces nothing. StreamError is a
        // non-terminal StreamError notice; only run_session_turn publishes
        // TurnError once the whole run fails.
        let (hub, mut rx) = tokio::sync::broadcast::channel(16);
        let sink = DaemonEventSink::new(
            "s1".into(),
            "r1".into(),
            hub,
            Arc::new(AtomicU64::new(1)),
            Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16))),
        );
        sink.emit(RuntimeEvent::Connecting {
            attempt: 1,
            max_retries: 2,
        });
        sink.emit(RuntimeEvent::StreamDone {
            finish_reason: "stop".into(),
        });
        sink.emit(RuntimeEvent::StreamError("boom".into()));
        assert!(rx
            .try_recv()
            .is_ok_and(|e| e.kind == SessionEventKind::PhaseChanged));
        assert!(rx
            .try_recv()
            .is_ok_and(|e| e.kind == SessionEventKind::TurnDone));
        assert!(rx
            .try_recv()
            .is_ok_and(|e| e.kind == SessionEventKind::StreamError));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn recoverable_stream_error_does_not_publish_terminal_turn_error() {
        let (hub, mut rx) = tokio::sync::broadcast::channel(16);
        let sink = DaemonEventSink::new(
            "s1".into(),
            "r1".into(),
            hub,
            Arc::new(AtomicU64::new(1)),
            Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16))),
        );

        sink.emit(RuntimeEvent::StreamError(
            "Stream error, retrying... (connection reset)".into(),
        ));
        sink.emit(RuntimeEvent::Connecting {
            attempt: 2,
            max_retries: 3,
        });
        sink.emit(RuntimeEvent::StreamDone {
            finish_reason: "stop".into(),
        });

        assert!(rx
            .try_recv()
            .is_ok_and(|e| e.kind == SessionEventKind::StreamError));
        assert!(rx
            .try_recv()
            .is_ok_and(|e| e.kind == SessionEventKind::PhaseChanged));
        assert!(rx
            .try_recv()
            .is_ok_and(|e| e.kind == SessionEventKind::TurnDone));
    }

    #[test]
    fn empty_finish_reason_does_not_end_a_retryable_turn() {
        // A stream that dies mid-generation reaches StreamDone with an empty
        // finish_reason (loop emits the terminal event even when the provider
        // never sent one). stream_with_retry may retry it, so it must not end
        // the turn before the retry budget has actually been exhausted.
        let (hub, mut rx) = tokio::sync::broadcast::channel(16);
        let sink = DaemonEventSink::new(
            "s1".into(),
            "r1".into(),
            hub,
            Arc::new(AtomicU64::new(1)),
            Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16))),
        );
        sink.emit(RuntimeEvent::StreamDone {
            finish_reason: String::new(),
        });
        assert!(rx.try_recv().is_ok_and(|e| {
            e.kind == SessionEventKind::StreamError && e.data["terminal"] == false
        }));
    }

    #[test]
    fn tool_calls_round_end_publishes_boundary_then_terminal() {
        // StreamDone with finish_reason "tool_calls" ends an LLM ROUND, not the
        // turn - it now publishes TurnDone{tool_calls} as a round-boundary
        // signal so web/desktop clients can split per-round bubbles (their SSE
        // loop treats tool_calls as a boundary, not turn completion). The
        // terminal StreamDone (non-tool_calls) is still published exactly once
        // via `turn_done_published` (the loop re-emits it at turn completion).
        let (hub, mut rx) = tokio::sync::broadcast::channel(16);
        let sink = DaemonEventSink::new(
            "s1".into(),
            "r1".into(),
            hub,
            Arc::new(AtomicU64::new(1)),
            Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16))),
        );
        sink.emit(RuntimeEvent::StreamDone {
            finish_reason: "tool_calls".into(),
        });
        sink.emit(RuntimeEvent::ToolStart {
            name: "file_write".into(),
            args: serde_json::json!({}),
        });
        sink.emit(RuntimeEvent::StreamDone {
            finish_reason: "stop".into(),
        });
        // The loop re-emits StreamDone at turn completion — TurnDone must be
        // published exactly once.
        sink.emit(RuntimeEvent::StreamDone {
            finish_reason: "stop".into(),
        });
        // Round-boundary TurnDone{tool_calls} fires before ToolStart.
        assert!(rx.try_recv().is_ok_and(|e| {
            e.kind == SessionEventKind::TurnDone
                && e.data.get("finish_reason").and_then(|v| v.as_str()) == Some("tool_calls")
        }));
        assert!(rx
            .try_recv()
            .is_ok_and(|e| e.kind == SessionEventKind::ToolStart));
        // Terminal TurnDone{stop} exactly once.
        assert!(rx.try_recv().is_ok_and(|e| {
            e.kind == SessionEventKind::TurnDone
                && e.data.get("finish_reason").and_then(|v| v.as_str()) == Some("stop")
        }));
        assert!(rx.try_recv().is_err(), "no second terminal TurnDone");
    }

    #[test]
    fn seq_is_monotonic_per_session_across_runs() {
        // Two sinks sharing one session counter (two runs of the same
        // session): interleaved events keep a strictly increasing seq, so
        // clients can dedup/order by seq alone on reconnect. A different
        // session's counter starts at 1 independently.
        let (hub, mut rx) = tokio::sync::broadcast::channel(16);
        let counter = Arc::new(AtomicU64::new(1)); // DaemonState::session_seq_counter
                                                   // Runs of one session share the session's replay buffer (production
                                                   // gets it from DaemonState::session_buffer); other sessions get their
                                                   // own, mirroring the per-session counter.
        let s1_buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16)));
        let sink_run1 = DaemonEventSink::new(
            "s1".into(),
            "r1".into(),
            hub.clone(),
            Arc::clone(&counter),
            Arc::clone(&s1_buffer),
        );
        let sink_run2 = DaemonEventSink::new(
            "s1".into(),
            "r2".into(),
            hub.clone(),
            Arc::clone(&counter),
            Arc::clone(&s1_buffer),
        );
        let other_session = DaemonEventSink::new(
            "s2".into(),
            "r3".into(),
            hub,
            Arc::new(AtomicU64::new(1)),
            Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(16))),
        );

        sink_run1.emit(RuntimeEvent::ContentDelta("a".into()));
        sink_run2.emit(RuntimeEvent::ContentDelta("b".into()));
        sink_run1.emit(RuntimeEvent::ContentDelta("c".into()));
        other_session.emit(RuntimeEvent::ContentDelta("x".into()));

        let events: Vec<SessionEvent> = (0..4).filter_map(|_| rx.try_recv().ok()).collect();
        let s1_seqs: Vec<u64> = events
            .iter()
            .filter(|e| e.session_id == "s1")
            .map(|e| e.seq)
            .collect();
        assert_eq!(s1_seqs, vec![1, 2, 3], "seq must be per-session monotonic");
        let s2_seqs: Vec<u64> = events
            .iter()
            .filter(|e| e.session_id == "s2")
            .map(|e| e.seq)
            .collect();
        assert_eq!(s2_seqs, vec![1], "other sessions count independently");
    }

    // ── RootToolPort ───────────────────────────────────────────────────────

    #[test]
    fn run_request_plan_mode_defaults_false_and_reads_true() {
        // Absent plan_mode (e.g. the web client, which has no plan toggle)
        // defaults to false via #[serde(default)].
        let no_field: RunRequest =
            serde_json::from_str(r#"{"message":"hi"}"#).expect("deserialize");
        assert_eq!(no_field.message, "hi");
        assert!(!no_field.plan_mode);
        // The TUI forwards plan_mode = true when in Plan mode.
        let with_field: RunRequest =
            serde_json::from_str(r#"{"message":"hi","plan_mode":true}"#).expect("deserialize");
        assert!(with_field.plan_mode);
    }

    #[test]
    fn run_request_queue_defaults_true_and_reads_false() {
        // Absent queue field defaults to true: a busy session parks the
        // message instead of answering 409.
        let no_field: RunRequest =
            serde_json::from_str(r#"{"message":"hi"}"#).expect("deserialize");
        assert!(no_field.queue);
        // An explicit false preserves the legacy immediate-409 contract.
        let legacy: RunRequest =
            serde_json::from_str(r#"{"message":"hi","queue":false}"#).expect("deserialize");
        assert!(!legacy.queue);
    }

    fn write_req(path: &str) -> ToolRequest {
        ToolRequest {
            name: "file_write".into(),
            arguments: serde_json::json!({"path": path, "content": "x"}),
            session_id: "test".into(),
            turn_id: None,
            invocation_id: Some("i1".into()),
            parallel: false,
        }
    }

    #[test]
    fn decide_ask_short_circuits_on_rule_or_mode() {
        assert_eq!(decide_ask(true, false), AskDecision::Execute);
        assert_eq!(decide_ask(true, true), AskDecision::Execute);
        assert_eq!(decide_ask(false, true), AskDecision::Execute);
        assert_eq!(decide_ask(false, false), AskDecision::Escalate);
    }

    #[tokio::test]
    async fn root_execution_uses_each_sessions_permission_for_approval_and_mode() {
        struct PermissionProbeTool {
            modes: Arc<std::sync::Mutex<Vec<crate::sandbox::EffectiveMode>>>,
        }

        #[async_trait]
        impl Tool for PermissionProbeTool {
            fn name(&self) -> &str {
                "permission_probe"
            }

            fn description(&self) -> &str {
                "captures the effective execution mode"
            }

            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }

            async fn execute(
                &self,
                _input: serde_json::Value,
            ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
                Ok(crate::tools::ToolOutput::text("ok"))
            }

            async fn execute_with_context(
                &self,
                context: &ToolContext<'_>,
                _input: serde_json::Value,
            ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
                self.modes.lock().unwrap().push(context.effective_mode);
                Ok(crate::tools::ToolOutput::text("ok"))
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut state = DaemonState::new(app).await;
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let modes = Arc::new(std::sync::Mutex::new(Vec::new()));
        registry.register(Box::new(PermissionProbeTool {
            modes: modes.clone(),
        }));
        // Step 4 routes through `state.tool_executor` (it owns Pre/PostToolUse
        // hooks), so keep its registry in sync with the swapped-in probe
        // registry — otherwise the executor still points at the registry
        // snapshot from `DaemonState::new` and the probe tool is not found.
        // The port consults `session_rules`/`policy` for its own checks, so
        // rebuild the executor around the same shared handles.
        let probe_registry = registry;
        let probe_rules = state.tool_executor.session_rules_handle();
        let probe_policy = state.tool_executor.policy().clone();
        state.tool_registry = probe_registry;
        state.tool_executor = crate::tools::executor::ToolExecutor::new(
            Arc::clone(&state.tool_registry),
            probe_policy,
        )
        .with_shared_session_rules(probe_rules);
        let root = state.effective_session_root("session-a").await;
        state.permission_modes.set(
            root.clone(),
            crate::config::RootPermissionMode::Yolo,
            crate::sandbox::EffectiveMode::Yolo,
        );
        for (id, root_mode, effective_mode) in [
            (
                "session-a",
                crate::config::RootPermissionMode::Yolo,
                crate::sandbox::EffectiveMode::Yolo,
            ),
            (
                "session-b",
                crate::config::RootPermissionMode::Normal,
                crate::sandbox::EffectiveMode::Normal,
            ),
        ] {
            state
                .session_manager
                .save(
                    &crate::context::memory_session::Session::with_id(id, None)
                        .with_permission_override(crate::permissions::PermissionModeEntry {
                            root_mode,
                            effective_mode,
                        }),
                )
                .await
                .expect("save session");
        }
        let state = Arc::new(state);
        let request = |session_id: &str| ToolRequest {
            name: "permission_probe".into(),
            arguments: serde_json::json!({}),
            session_id: session_id.into(),
            turn_id: None,
            invocation_id: Some(format!("inv-{session_id}")),
            parallel: false,
        };
        let port_a = RootToolPort::new(
            &state,
            "session-a",
            "run-a",
            root.clone(),
            AgentExecutionContext::root(SessionId::new("session-a")),
        );
        let response =
            tokio::time::timeout(Duration::from_secs(1), port_a.execute(request("session-a")))
                .await
                .expect("yolo session must auto-approve without a bridge request");
        assert!(
            response.success,
            "session-a execution: {}",
            response.content
        );

        let port_b = Arc::new(RootToolPort::new(
            &state,
            "session-b",
            "run-b",
            root,
            AgentExecutionContext::root(SessionId::new("session-b")),
        ));
        let executing = {
            let port = port_b.clone();
            tokio::spawn(async move { port.execute(request("session-b")).await })
        };
        let mut request_id = None;
        for _ in 0..100 {
            if let Some(pending) = state.permission_bridge.pending().await.first() {
                request_id = Some(pending.request_id.clone());
                break;
            }
            if executing.is_finished() {
                panic!("normal session inherited the project's yolo auto-approval");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let request_id = request_id.expect("normal session must request approval");
        assert!(matches!(
            state.permission_bridge.resolve(&request_id, true).await,
            crate::teams::PermissionResolveOutcome::Resolved
        ));
        let response = executing.await.expect("session-b execution join");
        assert!(
            response.success,
            "session-b execution: {}",
            response.content
        );
        assert_eq!(
            *modes.lock().unwrap(),
            vec![
                crate::sandbox::EffectiveMode::Yolo,
                crate::sandbox::EffectiveMode::Normal,
            ]
        );
    }

    #[test]
    fn title_from_first_user_message_basic() {
        let seed = vec![
            ChatMessage::assistant("earlier"),
            ChatMessage::user("  fix the   login bug  "),
        ];
        assert_eq!(
            title_from_first_user_message(&seed).as_deref(),
            Some("fix the login bug")
        );
    }

    #[test]
    fn title_from_first_user_message_truncates() {
        let long = "x".repeat(60);
        let title = title_from_first_user_message(&[ChatMessage::user(long)]).unwrap();
        assert_eq!(title.chars().count(), 49); // 48 chars + ellipsis
        assert!(title.ends_with('…'));
    }

    #[test]
    fn title_from_first_user_message_none_cases() {
        assert_eq!(title_from_first_user_message(&[]), None);
        assert_eq!(
            title_from_first_user_message(&[ChatMessage::assistant("hi")]),
            None
        );
        assert_eq!(
            title_from_first_user_message(&[ChatMessage::user("   ")]),
            None
        );
    }

    #[test]
    fn title_from_first_user_message_unwraps_slash_invocation() {
        // Mirrors workflow_invocation_prompt output for `/comet fix routing`.
        let invocation = "<slash_command_invocation>\n\
Command: /comet\n\
Workflow: comet\n\
Arguments: fix routing\n\
Raw input: /comet fix routing\n\n\
This is an explicit slash command. Before any other response or action, use \
`load_skill` to load `/comet`, then follow that skill's instructions with \
the arguments above.\n\
</slash_command_invocation>";
        assert_eq!(
            title_from_first_user_message(&[ChatMessage::user(invocation)]).as_deref(),
            Some("/comet fix routing")
        );
    }

    #[test]
    fn title_from_first_user_message_slash_invocation_falls_back_to_command() {
        let invocation = "<slash_command_invocation>\n\
Command: /comet-build\n\
Workflow: comet\n\n\
body text\n\
</slash_command_invocation>";
        assert_eq!(
            title_from_first_user_message(&[ChatMessage::user(invocation)]).as_deref(),
            Some("/comet-build")
        );
    }

    #[test]
    fn title_from_first_user_message_slash_invocation_raw_input_truncates() {
        let long_args = "y".repeat(80);
        let invocation = format!(
            "<slash_command_invocation>\nCommand: /comet\nWorkflow: comet\nRaw input: /comet {long_args}\n</slash_command_invocation>"
        );
        let title = title_from_first_user_message(&[ChatMessage::user(invocation)]).unwrap();
        assert_eq!(title.chars().count(), 49); // 48 chars + ellipsis
        assert!(title.ends_with('…'));
    }

    #[tokio::test]
    async fn executes_in_bound_workdir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let rules = Arc::new(RwLock::new(HashSet::new()));
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        // Writes always Ask (see validate_write_paths); pre-approve the path
        // rule so this test exercises the workdir binding, not the approval
        // flow — otherwise execute() parks on the bridge forever.
        let rule_key = format!(
            "path:{}",
            temp.path()
                .canonicalize()
                .expect("canonical tempdir")
                .join("a.txt")
                .display()
        );
        rules.write().await.insert(rule_key);
        let port =
            RootToolPort::new_for_test(registry, rules, bridge, Some(temp.path().to_path_buf()));
        // Since 975e46ab the policy layer answers `Ask` for every file_write
        // (auto-approve is decided downstream by the root permission mode).
        // This test verifies workdir binding, not the approval flow, so give
        // the root an auto-approving mode — otherwise `resolve_ask` waits on
        // the bridge forever under the default Normal mode.
        port.permission_modes.set(
            temp.path().to_path_buf(),
            crate::config::RootPermissionMode::AcceptEdits,
            crate::sandbox::EffectiveMode::AcceptEdits,
        );

        // file_write with a relative path is inside the workspace (policy
        // Allow) and must land under the session-bound workdir.
        let resp = port.execute(write_req("a.txt")).await;
        assert!(resp.success, "write should succeed: {}", resp.content);
        let written = std::fs::read_to_string(temp.path().join("a.txt")).expect("a.txt exists");
        assert_eq!(written, "x");
    }

    #[tokio::test]
    async fn root_tool_port_pre_tool_use_blocks() {
        // RED: a deny PreToolUse hook on `file_write` must surface through
        // `RootToolPort::execute` as `success:false` with code `hook_blocked`,
        // and the file must NOT be written. Pre-change, step 4 called
        // `registry.execute_with_context` directly so hooks never fired and
        // the write went through (success=true).
        use crate::runtime::hooks::{HookAction, HookDefinition, HookEvent, HookManager};
        use crate::tools::executor::ToolExecutor;

        let temp = tempfile::tempdir().expect("tempdir");
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let rules = Arc::new(RwLock::new(HashSet::new()));
        let rule_key = format!(
            "path:{}",
            temp.path()
                .canonicalize()
                .expect("canonical tempdir")
                .join("hook.txt")
                .display()
        );
        rules.write().await.insert(rule_key);
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));

        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("file_write".to_string()),
            when_state: None,
            actions: vec![HookAction::Command {
                command: "exit 2".to_string(),
                timeout_secs: 5,
            }],
        }]);
        let executor = Arc::new(
            ToolExecutor::new(
                Arc::clone(&registry),
                ToolPermissionPolicy::new(temp.path().to_path_buf()),
            )
            .with_hooks(Arc::new(hm))
            .with_shared_session_rules(Arc::clone(&rules)),
        );

        let port =
            RootToolPort::new_for_test(registry, rules, bridge, Some(temp.path().to_path_buf()))
                .with_executor_for_test(executor);
        port.permission_modes.set(
            temp.path().to_path_buf(),
            crate::config::RootPermissionMode::AcceptEdits,
            crate::sandbox::EffectiveMode::AcceptEdits,
        );

        let resp = port.execute(write_req("hook.txt")).await;
        assert!(
            !resp.success,
            "deny PreToolUse hook must block the write: {}",
            resp.content
        );
        assert!(
            resp.content.contains("hook_blocked"),
            "expected code hook_blocked in content, got: {}",
            resp.content
        );
        assert!(
            !temp.path().join("hook.txt").exists(),
            "hooked write must not touch the filesystem"
        );
    }

    #[tokio::test]
    async fn root_tool_port_no_hooks_behaves_like_direct_registry() {
        // With no hooks registered, routing through ToolExecutor must be
        // indistinguishable from the pre-change direct registry call: same
        // content, success, and metadata shape.
        use crate::tools::executor::ToolExecutor;

        let temp = tempfile::tempdir().expect("tempdir");
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let rules = Arc::new(RwLock::new(HashSet::new()));
        let rule_key = format!(
            "path:{}",
            temp.path()
                .canonicalize()
                .expect("canonical tempdir")
                .join("plain.txt")
                .display()
        );
        rules.write().await.insert(rule_key);
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));

        let executor = Arc::new(
            ToolExecutor::new(
                Arc::clone(&registry),
                ToolPermissionPolicy::new(temp.path().to_path_buf()),
            )
            .with_shared_session_rules(Arc::clone(&rules)),
        );

        let port =
            RootToolPort::new_for_test(registry, rules, bridge, Some(temp.path().to_path_buf()))
                .with_executor_for_test(executor);
        port.permission_modes.set(
            temp.path().to_path_buf(),
            crate::config::RootPermissionMode::AcceptEdits,
            crate::sandbox::EffectiveMode::AcceptEdits,
        );

        let resp = port.execute(write_req("plain.txt")).await;
        assert!(
            resp.success,
            "unhooked write should succeed: {}",
            resp.content
        );
        let metadata = resp
            .metadata
            .expect("metadata present (same as pre-change)");
        assert_eq!(
            metadata.get("new_content").and_then(|c| c.as_str()),
            Some("x"),
            "metadata must be preserved verbatim from the registry output"
        );
        assert!(
            metadata.get("old_content").is_some(),
            "file_write metadata carries old_content"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("plain.txt")).expect("plain.txt written"),
            "x"
        );
    }

    #[tokio::test]
    async fn ask_suspends_until_bridge_resolve() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        // Absolute path outside the workspace → policy Ask.
        let outside = temp.path().join("outside.txt");

        let registry = Arc::new(ToolRegistry::with_project_root(&workspace, 5));
        let rules = Arc::new(RwLock::new(HashSet::new()));
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let port = Arc::new(RootToolPort::new_for_test(
            registry,
            Arc::clone(&rules),
            Arc::clone(&bridge),
            Some(workspace),
        ));

        let outside_str = outside.to_str().expect("utf8 path").to_string();
        let executing = {
            let port = Arc::clone(&port);
            tokio::spawn(async move { port.execute(write_req(&outside_str)).await })
        };

        // The execute call must suspend on a pending bridge approval.
        let mut request_id = None;
        for _ in 0..100 {
            let pending = bridge.pending().await;
            if let Some(p) = pending.first() {
                assert_eq!(p.tool, "file_write");
                assert!(p.session_rule.starts_with("path:"));
                request_id = Some(p.request_id.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let request_id = request_id.expect("approval request never appeared");
        assert!(
            !executing.is_finished(),
            "execute must stay suspended while the approval is pending"
        );
        assert!(!outside.exists(), "no side effect before approval");

        assert!(matches!(
            bridge.resolve(&request_id, true).await,
            crate::teams::PermissionResolveOutcome::Resolved
        ));
        let resp = executing.await.expect("execute join");
        assert!(resp.success, "approved write should run: {}", resp.content);
        assert_eq!(
            std::fs::read_to_string(&outside).expect("outside.txt written"),
            "x"
        );

        // The approved rule is persisted into the shared session rules so
        // /tools/execute and later server runs stay coherent.
        let approved_rules = rules.read().await;
        assert!(
            approved_rules.iter().any(|r| r.starts_with("path:")),
            "approved rule must be recorded: {approved_rules:?}"
        );
    }

    // ── RunRegistry ──────────────────────────────────────────────────────

    fn test_run(run_id: &str) -> SessionRun {
        SessionRun {
            run_id: run_id.to_string(),
            cancel: CancellationToken::new(),
            started_at: Instant::now(),
        }
    }

    fn background_result(
        task_id: &str,
        session_id: &str,
    ) -> crate::tools::execution::background::BackgroundResult {
        crate::tools::execution::background::BackgroundResult {
            task_id: task_id.to_string(),
            session_id: Some(session_id.to_string()),
            agent_id: None,
            name: None,
            result_type: "command".to_string(),
            command: format!("run {task_id}"),
            stdout: format!("output {task_id}"),
            stderr: String::new(),
            exit_code: Some(0),
            success: true,
            duration_ms: None,
            sandbox_bypassed: false,
            permission_mode: None,
            sandbox_level: None,
        }
    }

    fn background_result_for_agent(
        task_id: &str,
        session_id: &str,
        agent_id: &str,
    ) -> crate::tools::execution::background::BackgroundResult {
        let mut result = background_result(task_id, session_id);
        result.agent_id = Some(agent_id.to_string());
        result
    }

    /// subagent 的 background 结果不得触发主 session 的 continuation。
    #[tokio::test]
    async fn subagent_owned_result_never_starts_root_continuation() {
        let state = continuation_test_state().await;
        assert!(
            state
                .record_background_result(background_result_for_agent(
                    "bg_a",
                    "session-a",
                    "child-1"
                ))
                .await
        );

        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await;
        assert!(
            continuation.is_none(),
            "subagent 的 background 结果不得唤醒 root continuation"
        );
        assert!(state
            .background_results_snapshot_for_session("session-a")
            .await
            .is_empty());
        // 结果仍在，且归属的唯一 subagent 可以认领。
        assert_eq!(
            state
                .claim_agent_background_results("session-a", "child-1")
                .await
                .len(),
            1
        );
    }

    /// root 与 subagent 结果共存时，continuation 只消费 root 结果。
    #[tokio::test]
    async fn root_and_subagent_results_route_independently() {
        let state = continuation_test_state().await;
        state
            .record_background_result(background_result("bg_root", "session-a"))
            .await;
        state
            .record_background_result(background_result_for_agent(
                "bg_child",
                "session-a",
                "child-1",
            ))
            .await;

        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await
        .expect("root 结果应产生 continuation");

        let payload: serde_json::Value =
            serde_json::from_str(&continuation.message).expect("structured continuation JSON");
        let ids: Vec<&str> = payload["results"]
            .as_array()
            .expect("results array")
            .iter()
            .filter_map(|r| r["task_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["bg_root"]);
    }

    async fn continuation_test_state() -> Arc<DaemonState> {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.keep();
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = root.clone();
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: root.join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);
        state
            .session_manager
            .save(&crate::context::memory_session::Session::with_id(
                "session-a".to_string(),
                None,
            ))
            .await
            .expect("save test session");
        state
    }

    /// PhaseChanged publish contract (v2 status): Connecting / PreparingTools
    /// / CompactionStarted / ContextCompacted map onto `phase_changed`
    /// SessionEvents carrying the same phase vocabulary the TUI AgentPhase
    /// and the web statusPhase render.
    #[test]
    fn event_sink_publishes_phase_changed_for_underivable_phases() {
        use crate::agent::runtime::events::RuntimeEvent;
        use crate::agent::runtime::ports::EventSink;

        let hub = tokio::sync::broadcast::channel(64).0;
        let next_seq = Arc::new(AtomicU64::new(1));
        let buffer = Arc::new(std::sync::RwLock::new(SessionEventBuffer::new(64)));
        let sink = DaemonEventSink::new("s".into(), "r".into(), hub, next_seq, Arc::clone(&buffer));

        sink.emit(RuntimeEvent::Connecting {
            attempt: 2,
            max_retries: 3,
        });
        sink.emit(RuntimeEvent::PreparingTools);
        sink.emit(RuntimeEvent::CompactionStarted);
        sink.emit(RuntimeEvent::ContextCompacted {
            summary_chars: 10,
            compressed_len: 5,
        });

        let phase_events: Vec<SessionEvent> = {
            let buf = buffer.read().unwrap();
            buf.events_after(0)
                .filter(|e| e.kind == SessionEventKind::PhaseChanged)
                .cloned()
                .collect()
        };
        let phases: Vec<(String, u64, u64)> = phase_events
            .iter()
            .map(|e| {
                (
                    e.data
                        .get("phase")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    e.data.get("attempt").and_then(|v| v.as_u64()).unwrap_or(0),
                    e.data
                        .get("max_retries")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0),
                )
            })
            .collect();
        assert_eq!(
            phases,
            vec![
                ("connecting".to_string(), 2, 3),
                ("preparing_tools".to_string(), 0, 0),
                ("compacting".to_string(), 0, 0),
                ("thinking".to_string(), 0, 0),
            ]
        );
    }

    /// Drive a session-a root task group to readiness: one child, finished.
    async fn make_ready_root_group(state: &Arc<DaemonState>) {
        let root = state.root_context("session-a").await.expect("root context");
        let group = state
            .coordinator
            .current_or_create_root_group(&root, "turn-1")
            .await
            .expect("root group");
        let child = state
            .coordinator
            .reserve_child_in_group(&root, crate::agent::SpawnChildRequest::new("work"), group)
            .await
            .expect("child reservation");
        state
            .coordinator
            .finish_child(
                &child.context,
                crate::agent::ChildTerminal::completed("subagent done"),
            )
            .await
            .expect("finish child");
    }

    #[tokio::test]
    async fn ready_task_group_yields_synthesis_continuation() {
        let state = continuation_test_state().await;
        make_ready_root_group(&state).await;

        let continuation = prepare_task_group_continuation(&state, "session-a")
            .await
            .expect("ready root group should produce a continuation");
        assert!(continuation.message.contains("<child-results>"));
        assert!(continuation.message.contains("subagent done"));
        // The continuation owns the session run.
        assert!(state.session_runs.is_active("session-a"));

        // The group was claimed exactly once: after the continuation's run
        // releases, a second attempt finds nothing ready and must release the
        // run claim it took while checking.
        state.session_runs.finish("session-a", &continuation.run_id);
        assert!(prepare_task_group_continuation(&state, "session-a")
            .await
            .is_none());
        assert!(!state.session_runs.is_active("session-a"));
    }

    #[tokio::test]
    async fn task_group_continuation_waits_for_an_idle_session() {
        let state = continuation_test_state().await;
        make_ready_root_group(&state).await;

        // A user-driven run owns the session: the group stays ready, no
        // continuation is prepared.
        state
            .session_runs
            .claim("session-a", test_run("user-run"))
            .expect("claim user run");
        assert!(prepare_task_group_continuation(&state, "session-a")
            .await
            .is_none());

        // Once the run finishes, the ready group is delivered.
        state.session_runs.finish("session-a", "user-run");
        let continuation = prepare_task_group_continuation(&state, "session-a")
            .await
            .expect("idle session with a ready group should continue");
        assert!(continuation.message.contains("subagent done"));
    }

    #[tokio::test]
    async fn task_group_continuation_respects_the_failed_save_barrier() {
        let state = continuation_test_state().await;
        make_ready_root_group(&state).await;
        state.block_background_continuation("session-a").await;
        assert!(prepare_task_group_continuation(&state, "session-a")
            .await
            .is_none());
        assert!(!state.session_runs.is_active("session-a"));
    }

    // ── Queued user messages ─────────────────────────────────────────────

    #[tokio::test]
    async fn queued_message_waits_for_an_idle_session() {
        let state = continuation_test_state().await;
        let queued = state
            .enqueue_message("session-a", "follow-up".to_string(), true)
            .await
            .expect("enqueue");

        // A user-driven run owns the session: the queued message stays put.
        state
            .session_runs
            .claim("session-a", test_run("user-run"))
            .expect("claim user run");
        assert!(prepare_message_continuation(&state, "session-a")
            .await
            .is_none());
        assert_eq!(state.message_queue_depth("session-a").await, 1);

        // Once the run finishes, the queued message starts as the next run
        // with its plan_mode preserved.
        state.session_runs.finish("session-a", "user-run");
        let continuation = prepare_message_continuation(&state, "session-a")
            .await
            .expect("idle session with a queued message should continue");
        assert_eq!(continuation.message, "follow-up");
        assert!(continuation.plan_mode);
        // The scheduler must claim the run slot under the id POST /run
        // already handed the client (pre-minted at enqueue time), so the
        // client's subscription filter lines up with the started turn.
        assert_eq!(continuation.run_id, queued.run_id);
        assert_eq!(
            state.session_runs.active_run_id("session-a").as_deref(),
            Some(continuation.run_id.as_str())
        );
        // The head is claimed (not dropped) until the run's start save acks.
        assert_eq!(state.message_queue_depth("session-a").await, 0);
    }

    #[tokio::test]
    async fn message_continuation_respects_the_failed_save_barrier() {
        let state = continuation_test_state().await;
        state
            .enqueue_message("session-a", "follow-up".to_string(), false)
            .await
            .expect("enqueue");
        state.block_background_continuation("session-a").await;
        assert!(prepare_message_continuation(&state, "session-a")
            .await
            .is_none());
        assert!(!state.session_runs.is_active("session-a"));
        assert_eq!(state.message_queue_depth("session-a").await, 1);
    }

    #[tokio::test]
    async fn message_continuation_claim_requeues_on_failed_start_save() {
        let state = continuation_test_state().await;
        state
            .enqueue_message("session-a", "follow-up".to_string(), false)
            .await
            .expect("enqueue");
        let continuation = prepare_message_continuation(&state, "session-a")
            .await
            .expect("continuation");

        // Simulate a failed start save: the claim returns to the queue head
        // and the run slot is free for the next attempt.
        assert!(
            state
                .requeue_message_claim("session-a", &continuation.run_id)
                .await
        );
        state.session_runs.finish("session-a", &continuation.run_id);
        assert_eq!(state.message_queue_depth("session-a").await, 1);

        let retry = prepare_message_continuation(&state, "session-a")
            .await
            .expect("requeued message continues again");
        assert_eq!(retry.message, "follow-up");

        // A stale run id must not ack or requeue another run's claim.
        assert!(!state.ack_message_claim("session-a", "stale-run").await);
        assert!(!state.requeue_message_claim("session-a", "stale-run").await);

        // After the start save succeeds the claim is acked for good.
        assert!(state.ack_message_claim("session-a", &retry.run_id).await);
        assert_eq!(state.message_queue_depth("session-a").await, 0);
    }

    #[tokio::test]
    async fn queued_messages_are_fifo_and_retractable() {
        let state = continuation_test_state().await;
        let first = state
            .enqueue_message("session-a", "one".to_string(), false)
            .await
            .expect("enqueue one");
        state
            .enqueue_message("session-a", "two".to_string(), false)
            .await
            .expect("enqueue two");

        let snapshot = state.queued_messages_snapshot("session-a").await;
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].message, "one");
        assert_eq!(snapshot[1].message, "two");

        assert!(
            state
                .remove_queued_message("session-a", &first.message_id)
                .await
        );
        assert!(
            !state
                .remove_queued_message("session-a", &first.message_id)
                .await
        );
        let snapshot = state.queued_messages_snapshot("session-a").await;
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].message, "two");

        assert_eq!(state.clear_queued_messages("session-a").await, 1);
        assert!(state.queued_head_run_id("session-a").await.is_none());
    }

    #[tokio::test]
    async fn message_queue_enforces_max_depth() {
        let state = continuation_test_state().await;
        for i in 0..MESSAGE_QUEUE_MAX_DEPTH {
            state
                .enqueue_message("session-a", format!("msg {i}"), false)
                .await
                .expect("within capacity");
        }
        assert!(state
            .enqueue_message("session-a", "overflow".to_string(), false)
            .await
            .is_err());
        // A different session is unaffected.
        assert!(state
            .enqueue_message("session-b", "ok".to_string(), false)
            .await
            .is_ok());
    }

    // ── POST /run: reserved run identity (automations scheduler) ────────

    /// Persist a bare session (no project) so POST /run resolves it.
    async fn save_test_session(state: &Arc<DaemonState>, id: &str) {
        state
            .session_manager
            .save(&crate::context::memory_session::Session::with_id(id, None))
            .await
            .expect("save test session");
    }

    /// Poll the session replay buffer until `pred` holds over its events;
    /// panics after 10s so a run that never reaches the expected state fails
    /// loudly instead of hanging the suite.
    async fn wait_for_buffer_events(
        state: &Arc<DaemonState>,
        session_id: &str,
        pred: impl Fn(&[SessionEvent]) -> bool,
    ) -> Vec<SessionEvent> {
        let buffer = state.session_buffer(session_id);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let events: Vec<SessionEvent> = buffer
                .read()
                .expect("buffer lock")
                .events_after(0)
                .cloned()
                .collect();
            if pred(&events) {
                return events;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for session events"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A busy session (claim held by `test_run("busy")`) with `session_id`
    /// persisted — the precondition of every queued-path test. The temp
    /// root is kept for the process lifetime (same as
    /// `continuation_test_state`) so the on-disk session store outlives the
    /// helper.
    async fn busy_session_state(session_id: &str) -> Arc<DaemonState> {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.keep();
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = root.clone();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(root.clone());
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: root.join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);
        save_test_session(&state, session_id).await;
        state
            .session_runs
            .claim(session_id, test_run("busy"))
            .expect("claim the busy run");
        state
    }

    /// A caller that reserved its own run id (the automation runner mints it
    /// before dispatch so its watcher can filter on it) must get that exact
    /// id back for a queued turn — and the scheduler must start the turn
    /// under the same id rather than minting a new one.
    #[tokio::test]
    async fn queued_post_run_preserves_supplied_run_id() {
        let state = busy_session_state("s-auto").await;
        let (status, Json(resp)) = post_run_with_run_id(
            Arc::clone(&state),
            "s-auto".into(),
            RunRequest {
                message: "hello".into(),
                plan_mode: false,
                queue: true,
            },
            Some("daemon-auto-run".into()),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(resp.run_id, "daemon-auto-run");
        assert!(resp.queued);
        assert_eq!(resp.queue_position, Some(1));
        assert!(resp.message_id.is_some());
        assert_eq!(
            state.queued_head_run_id("s-auto").await.as_deref(),
            Some("daemon-auto-run")
        );

        // The scheduler claims the run slot under the reserved id — the id
        // is never re-minted between enqueue and start.
        state.session_runs.finish("s-auto", "busy");
        let continuation = prepare_message_continuation(&state, "s-auto")
            .await
            .expect("queued message continues once the slot frees");
        assert_eq!(continuation.run_id, "daemon-auto-run");
        assert_eq!(continuation.message, "hello");
        assert_eq!(
            state.session_runs.active_run_id("s-auto").as_deref(),
            Some("daemon-auto-run")
        );
    }

    /// Scripted local chat upstream for daemon-turn tests. `Hangs` holds every
    /// streaming response open forever (the cancel token wins the `select!`);
    /// `Fails` streams one content delta then a provider `error` chunk, so the
    /// loop ends in `run failed: …`. Non-stream (compaction) requests get a
    /// benign completion.
    #[derive(Clone, Copy)]
    enum ScriptedUpstream {
        Hangs,
        Fails,
    }

    /// Daemon state whose main model points at a local scripted upstream, with
    /// `session_id` persisted under the temp project, so a spawned turn
    /// terminates (or hangs) deterministically without touching the network.
    async fn scripted_upstream_state(
        session_id: &str,
        upstream: ScriptedUpstream,
    ) -> (Arc<DaemonState>, tempfile::TempDir) {
        use axum::response::IntoResponse;

        async fn chat_handler(
            axum::extract::State(upstream): axum::extract::State<ScriptedUpstream>,
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            let stream = body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !stream {
                return axum::Json(serde_json::json!({
                    "id": "resp-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "test-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "{}"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
                .into_response();
            }
            match upstream {
                ScriptedUpstream::Hangs => {
                    let chunk = "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"think\"},\"finish_reason\":null}]}\n\n";
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<
                        Result<axum::body::Bytes, std::convert::Infallible>,
                    >();
                    let _ = tx.send(Ok(axum::body::Bytes::from_static(chunk.as_bytes())));
                    // Leak `tx`: the client sees one chunk then an idle
                    // stream (no [DONE], no EOF) forever, so the run parks
                    // and the cancel token wins.
                    std::mem::forget(tx);
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from_stream(
                            tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
                        ))
                        .expect("hanging sse response")
                }
                ScriptedUpstream::Fails => {
                    let sse = concat!(
                        "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"error\":{\"message\":\"unexpected EOF\",\"type\":\"server_error\",\"code\":\"internal_server_error\"}}\n\n",
                        "data: [DONE]\n\n",
                    );
                    ([("content-type", "text/event-stream")], sse.to_string()).into_response()
                }
            }
        }

        let app = axum::Router::new()
            .route("/v1/chat/completions", axum::routing::post(chat_handler))
            .with_state(upstream);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        settings.agent.stream_max_retries = 0;
        // Keep the stream wait bounded but long enough for a cancel.
        settings.agent.stream_idle_timeout_secs = 30;
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id(session_id, None)
                    .with_project(temp.path().to_path_buf()),
            )
            .await
            .expect("save test session");
        (state, temp)
    }

    /// On an idle session the reserved id is both the response's `run_id` and
    /// the `run_id` every SessionEvent of the started turn carries, so a
    /// watcher subscribed on that id sees the whole turn.
    #[tokio::test]
    async fn immediate_post_run_uses_supplied_run_id_for_response_and_events() {
        let (state, _temp) = scripted_upstream_state("s-auto", ScriptedUpstream::Fails).await;
        let (status, Json(resp)) = post_run_with_run_id(
            Arc::clone(&state),
            "s-auto".into(),
            RunRequest {
                message: "hello".into(),
                plan_mode: false,
                queue: true,
            },
            Some("daemon-auto-run".into()),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(resp.run_id, "daemon-auto-run");
        assert!(!resp.queued);
        assert_eq!(resp.queue_position, None);
        assert_eq!(resp.message_id, None);
        assert_eq!(
            state.session_runs.active_run_id("s-auto").as_deref(),
            Some("daemon-auto-run")
        );

        let events = wait_for_buffer_events(&state, "s-auto", |events| {
            events.iter().any(|e| e.kind == SessionEventKind::TurnError)
        })
        .await;
        assert!(!events.is_empty());
        assert!(
            events.iter().all(|e| e.run_id == "daemon-auto-run"),
            "every event of the started turn must carry the reserved run id, got {:?}",
            events
                .iter()
                .map(|e| (e.seq, e.run_id.clone()))
                .collect::<Vec<_>>()
        );
    }

    /// The HTTP wrapper supplies no id: a queued turn still gets a freshly
    /// minted UUID (queue defaults to true — the serde default is covered by
    /// `run_request_queue_defaults_true_and_reads_false`).
    #[tokio::test]
    async fn post_run_without_supplied_id_mints_a_fresh_uuid_for_queued_turn() {
        let state = busy_session_state("s-plain").await;
        let (status, Json(resp)) = post_run(
            State(Arc::clone(&state)),
            Path("s-plain".into()),
            Json(RunRequest {
                message: "hello".into(),
                plan_mode: false,
                queue: true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(resp.queued, "busy session parks the message");
        assert_ne!(resp.run_id, "busy");
        assert!(
            Uuid::parse_str(&resp.run_id).is_ok(),
            "wrapper mints a UUID run id, got {:?}",
            resp.run_id
        );
        assert_eq!(resp.queue_position, Some(1));
        assert!(resp.message_id.is_some());
        assert_eq!(
            state.queued_head_run_id("s-plain").await.as_deref(),
            Some(resp.run_id.as_str())
        );
    }

    /// `queue=false` on a busy session keeps the legacy 409 — with a supplied
    /// id nothing is enqueued under it and the active claim is untouched.
    #[tokio::test]
    async fn post_run_queue_false_on_busy_session_keeps_409() {
        let state = busy_session_state("s-auto").await;
        let err = post_run_with_run_id(
            Arc::clone(&state),
            "s-auto".into(),
            RunRequest {
                message: "hello".into(),
                plan_mode: false,
                queue: false,
            },
            Some("daemon-auto-run".into()),
        )
        .await
        .expect_err("queue=false on a busy session must 409");
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert_eq!(err.1, "session s-auto already has an active run");
        assert!(state.queued_head_run_id("s-auto").await.is_none());
        assert_eq!(
            state.session_runs.active_run_id("s-auto").as_deref(),
            Some("busy")
        );
    }

    /// A full queue keeps 429 with the supplied id reserved for nothing.
    #[tokio::test]
    async fn post_run_full_queue_keeps_429() {
        let state = busy_session_state("s-auto").await;
        for i in 0..MESSAGE_QUEUE_MAX_DEPTH {
            state
                .enqueue_message("s-auto", format!("msg {i}"), false)
                .await
                .expect("within capacity");
        }
        let err = post_run_with_run_id(
            Arc::clone(&state),
            "s-auto".into(),
            RunRequest {
                message: "overflow".into(),
                plan_mode: false,
                queue: true,
            },
            Some("daemon-auto-run".into()),
        )
        .await
        .expect_err("full queue must 429");
        assert_eq!(err.0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            err.1,
            format!("session s-auto message queue full (max {MESSAGE_QUEUE_MAX_DEPTH})")
        );
        assert_eq!(
            state.message_queue_depth("s-auto").await,
            MESSAGE_QUEUE_MAX_DEPTH
        );
        assert_ne!(
            state.queued_head_run_id("s-auto").await.as_deref(),
            Some("daemon-auto-run")
        );
    }

    // ── POST /run: cancellation terminal state (automations scheduler) ──

    /// The automation watcher distinguishes "cancelled" from "failed" by a
    /// machine-readable `data.reason`, never by message text.
    #[test]
    fn cancellation_error_carries_machine_reason() {
        let data = terminal_error_data("run cancelled", Some("cancelled"));
        assert_eq!(data["reason"], "cancelled");
        assert_eq!(data["message"], "run cancelled");
        // `stop_reason` mirrors the Stop-hook vocabulary so the event and the
        // hook agree on how the turn ended.
        assert_eq!(data["stop_reason"], "cancelled");
        let ordinary = terminal_error_data("run failed: provider", None);
        assert!(ordinary.get("reason").is_none());
        assert!(ordinary.get("stop_reason").is_none());
        assert_eq!(
            ordinary,
            serde_json::json!({ "message": "run failed: provider" })
        );
    }

    /// Drive a real turn against the hanging upstream, cancel it mid-loop,
    /// and return the session's events (so callers can assert the terminal
    /// TurnError). Shared by the cancelled / provider-failure tests below.
    async fn run_until_cancelled_then_collect(session_id: &'static str) -> Vec<SessionEvent> {
        let (state, _temp) = scripted_upstream_state(session_id, ScriptedUpstream::Hangs).await;
        let cancel = CancellationToken::new();
        let cancel_for_turn = cancel.clone();
        let state_for_turn = Arc::clone(&state);
        let handle = tokio::spawn(async move {
            run_session_turn(
                &state_for_turn,
                session_id,
                "run-cancel",
                "hello".to_string(),
                false,
                cancel_for_turn,
            )
            .await
        });
        // Wait until the run is inside the loop AND has not yet published a
        // terminal TurnDone — only then is the loop guaranteed to still be
        // in flight when we cancel.
        wait_for_buffer_events(&state, session_id, |events| {
            let saw_delta = events
                .iter()
                .any(|e| e.kind == SessionEventKind::ContentDelta);
            let saw_turn_done = events.iter().any(|e| e.kind == SessionEventKind::TurnDone);
            saw_delta && !saw_turn_done
        })
        .await;
        cancel.cancel();
        let _ = handle.await.expect("turn task completes");
        wait_for_buffer_events(&state, session_id, |events| {
            events.iter().any(|e| e.kind == SessionEventKind::TurnError)
        })
        .await
    }

    /// A cancelled run publishes exactly one terminal TurnError carrying
    /// `reason: "cancelled"` (and `stop_reason: "cancelled"`) on the
    /// cancelled run's id — the marker the automation watcher keys on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_turn_publishes_turn_error_with_cancel_reason() {
        let events = run_until_cancelled_then_collect("s-cancel").await;
        let turn_errors: Vec<&SessionEvent> = events
            .iter()
            .filter(|e| e.kind == SessionEventKind::TurnError)
            .collect();
        assert_eq!(turn_errors.len(), 1, "exactly one terminal turn_error");
        let error = turn_errors[0];
        assert_eq!(error.run_id, "run-cancel");
        assert_eq!(error.data["message"], "run cancelled");
        assert_eq!(error.data["reason"], "cancelled");
        assert_eq!(error.data["stop_reason"], "cancelled");
        // The wire kind is unchanged — no new variant was introduced.
        assert_eq!(
            serde_json::to_value(SessionEventKind::TurnError).unwrap(),
            serde_json::json!("turn_error")
        );
    }

    /// A provider failure is NOT a cancellation: its TurnError carries the
    /// `run failed: …` message and no `reason` / `stop_reason` field.
    #[tokio::test]
    async fn provider_failed_turn_publishes_turn_error_without_cancel_reason() {
        let (state, _temp) = scripted_upstream_state("s-fail", ScriptedUpstream::Fails).await;
        run_session_turn(
            &state,
            "s-fail",
            "run-fail",
            "hello".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        let events = wait_for_buffer_events(&state, "s-fail", |events| {
            events.iter().any(|e| e.kind == SessionEventKind::TurnError)
        })
        .await;
        let turn_errors: Vec<&SessionEvent> = events
            .iter()
            .filter(|e| e.kind == SessionEventKind::TurnError)
            .collect();
        assert_eq!(turn_errors.len(), 1, "exactly one terminal turn_error");
        let error = turn_errors[0];
        let message = error.data["message"].as_str().expect("message is a string");
        assert!(
            message.starts_with("run failed:"),
            "provider failure keeps the run failed message, got {message:?}"
        );
        assert!(error.data.get("reason").is_none(), "not a cancellation");
        assert!(error.data.get("stop_reason").is_none());
    }

    // ── POST /sessions/:id/compact (user-initiated compaction) ───────────

    #[tokio::test]
    async fn compact_turn_on_empty_session_is_a_no_op() {
        let state = continuation_test_state().await;

        let outcome =
            run_compaction_turn(&state, "session-a", "compact-run", CancellationToken::new())
                .await
                .expect("empty session compaction is not an error");
        assert!(!outcome.compacted, "nothing to summarize");
        assert_eq!(outcome.summary_chars, 0);
        // The run slot was released by the caller contract; assert the helper
        // left nothing behind so a follow-up run can claim immediately.
        assert!(!state.session_runs.is_active("session-a"));
    }

    #[tokio::test]
    async fn compact_endpoint_rejects_a_busy_session() {
        // Direct registry-level check of the /compact busy contract: the
        // handler 409s (claim error) instead of queueing like /run.
        let state = continuation_test_state().await;
        state
            .session_runs
            .claim("session-a", test_run("user-run"))
            .expect("claim user run");
        assert!(state
            .session_runs
            .claim("session-a", test_run("compact-run"))
            .is_err());
        assert_eq!(
            state.session_runs.active_run_id("session-a").as_deref(),
            Some("user-run"),
            "the compact claim attempt must not displace the active run"
        );
    }

    #[tokio::test]
    async fn compact_keeps_raw_history_persists_view_state_and_refreshes_usage() {
        use axum::extract::State as AxumState;
        use axum::routing::post;
        use axum::Router;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        #[derive(Default)]
        struct MockUpstream {
            compaction_calls: AtomicUsize,
        }

        async fn chat_handler(
            AxumState(upstream): AxumState<Arc<MockUpstream>>,
            axum::Json(_body): axum::Json<serde_json::Value>,
        ) -> axum::Json<serde_json::Value> {
            upstream
                .compaction_calls
                .fetch_add(1, AtomicOrdering::SeqCst);
            axum::Json(serde_json::json!({
                "id": "resp-1",
                "object": "chat.completion",
                "created": 0,
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": r#"{"summary":"compacted session summary","memories":[]}"#
                    },
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
            }))
        }

        let upstream = Arc::new(MockUpstream::default());
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_handler))
            .with_state(Arc::clone(&upstream));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        let settings_for_estimate = settings.clone();
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);

        let seed = vec![
            ChatMessage::user(format!("old question {}", "x".repeat(4_000))),
            ChatMessage::assistant(format!("old answer {}", "y".repeat(4_000))),
            ChatMessage::user("recent question"),
        ];
        let session = crate::context::memory_session::Session::with_id("compact-web", None)
            .with_project(temp.path().to_path_buf());
        state.session_manager.save(&session).await.unwrap();
        let seed_messages: Vec<crate::context::memory_session::SessionMessage> =
            serde_json::to_value(&seed)
                .and_then(serde_json::from_value)
                .expect("seed conversion");
        state
            .session_manager
            .update_session_record("compact-web", |s| {
                s.messages = seed_messages.clone();
            })
            .await
            .unwrap();

        let outcome = run_compaction_turn(
            &state,
            "compact-web",
            "compact-run",
            CancellationToken::new(),
        )
        .await
        .expect("compaction turn should succeed");
        assert!(outcome.compacted);
        // Reconstruct the pre-compaction request view (same system prompt
        // layers the daemon assembles) and prove the reported occupancy
        // actually shrank instead of echoing the old full-history size.
        let mut prompt_ctx = crate::prompts::PromptContext::default()
            .with_cwd(temp.path().to_string_lossy().to_string())
            .with_sandbox("workspace-write")
            .with_approval("on-request")
            .with_codegraph_state(crate::mcp::codegraph::probe_install_state_for(
                temp.path(),
                &settings_for_estimate,
            ));
        {
            let skill_loader = state.skill_loader.current();
            let mut inventory: Vec<crate::prompts::SkillEntry> = Vec::new();
            for name in skill_loader.skill_names() {
                if !crate::knowledge::should_expose_skill_by_default(&name) {
                    continue;
                }
                if let Some(skill) = skill_loader.load_skill(&name) {
                    inventory.push(crate::prompts::SkillEntry {
                        name,
                        description: skill.description.clone(),
                    });
                }
            }
            if !inventory.is_empty() {
                prompt_ctx = prompt_ctx.with_skills(inventory);
            }
        }
        let mut uncompacted_view =
            crate::prompts::assemble_instructions(&settings_for_estimate, &prompt_ctx)
                .system_messages;
        uncompacted_view.extend(seed.clone());
        let uncompacted_estimate = crate::agent::runtime::estimate_prompt_tokens(&uncompacted_view);
        let compacted_tokens = outcome
            .context_tokens
            .expect("compacted outcome reports context occupancy");
        assert!(
            compacted_tokens < uncompacted_estimate,
            "compacted occupation estimate must reflect the summary-sized view: \
             compacted={compacted_tokens}, uncompacted={uncompacted_estimate}"
        );

        let persisted = state
            .session_manager
            .load("compact-web")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            persisted.messages.len(),
            3,
            "raw history must stay complete after manual /compact"
        );
        assert_eq!(
            persisted.messages[0].content,
            seed[0].content.clone().unwrap()
        );
        let view_state = crate::context::memory_session::auto_compaction_state(&persisted)
            .expect("compaction view state persists with the session");
        assert_eq!(view_state.summary, "compacted session summary");
        // split_for_compaction keeps the last assistant message + everything
        // after it as the in-flight tail; the user turn before it is the
        // summarized prefix.
        assert_eq!(view_state.boundary, 1);
        assert!(view_state.micro_compact_frontier >= view_state.boundary);
        assert_eq!(upstream.compaction_calls.load(AtomicOrdering::SeqCst), 1);
    }

    /// Shared fixture: a daemon whose summarizer upstream never answers, with
    /// a non-empty session so `run_compaction_turn` reaches the LLM call.
    /// The `TempDir` is returned so the caller keeps the session store alive
    /// for the test's duration (dropping it deletes the on-disk session).
    async fn stuck_compaction_fixture(
        session_id: &'static str,
    ) -> (
        Arc<DaemonState>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
    ) {
        use axum::extract::State as AxumState;
        use axum::routing::post;
        use axum::Router;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        async fn hang(
            AxumState(hits): AxumState<Arc<AtomicUsize>>,
        ) -> axum::Json<serde_json::Value> {
            hits.fetch_add(1, AtomicOrdering::SeqCst);
            // Never resolve: the summarizer request parks here until the
            // compaction turn is aborted (cancel / deadline).
            std::future::pending::<()>().await;
            unreachable!("pending never resolves")
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/v1/chat/completions", post(hang))
            .with_state(Arc::clone(&hits));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);

        let seed = vec![
            ChatMessage::user(format!("old question {}", "x".repeat(4_000))),
            ChatMessage::assistant(format!("old answer {}", "y".repeat(4_000))),
            ChatMessage::user("recent question"),
        ];
        let session = crate::context::memory_session::Session::with_id(session_id, None)
            .with_project(temp.path().to_path_buf());
        state.session_manager.save(&session).await.unwrap();
        let seed_messages: Vec<crate::context::memory_session::SessionMessage> =
            serde_json::to_value(&seed)
                .and_then(serde_json::from_value)
                .expect("seed conversion");
        state
            .session_manager
            .update_session_record(session_id, |s| {
                s.messages = seed_messages;
            })
            .await
            .unwrap();
        (state, server, temp)
    }

    /// Regression for the stuck-claim bug: a user pressing Stop
    /// (`POST /sessions/:id/cancel`) while a manual compaction is waiting on
    /// the summarizer must end the turn AND release the run claim, so the
    /// session accepts a new run right away. Cancel and the daemon-side
    /// deadline share one abort branch in `run_compaction_turn`; only the
    /// `reason` literal differs, so this test pins the shared path.
    #[tokio::test]
    async fn cancel_releases_a_stuck_compaction_claim() {
        use axum::extract::State as AxumState;
        use axum::http::StatusCode;

        let (state, _server, _tempdir) = stuck_compaction_fixture("compact-stuck").await;
        assert!(!state.session_runs.is_active("compact-stuck"));

        let handler_state = Arc::clone(&state);
        let compact = tokio::spawn(async move {
            post_compact(
                AxumState(handler_state),
                axum::extract::Path("compact-stuck".to_string()),
            )
            .await
        });

        // Wait until the handler has claimed the session and is parked on the
        // never-answering upstream (bounded so a regression fails fast).
        let claimed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !state.session_runs.is_active("compact-stuck") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(claimed.is_ok(), "post_compact must claim the session");
        assert!(!compact.is_finished(), "compaction must still be in flight");

        // Stop: exactly what `stopSessionTurn` → `POST /sessions/:id/cancel` does.
        assert_eq!(
            post_cancel(
                AxumState(Arc::clone(&state)),
                axum::extract::Path("compact-stuck".to_string())
            )
            .await,
            StatusCode::NO_CONTENT
        );

        let response = tokio::time::timeout(std::time::Duration::from_secs(5), compact)
            .await
            .expect("cancelled compaction must return promptly")
            .expect("post_compact task must not panic")
            .expect("handler returns Ok");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            !state.session_runs.is_active("compact-stuck"),
            "the run claim must be released so a new run can start"
        );
        // History is untouched: the raw seed is still there and no view state
        // was persisted.
        let (_, session) = state.resolve_session("compact-stuck").await.unwrap();
        assert_eq!(session.messages.len(), 3);
        assert!(crate::context::memory_session::auto_compaction_state(&session).is_none());
    }

    /// The daemon-side deadline must fire without any client action. The
    /// production constant is 240s (too slow for a unit test and `tokio`'s
    /// `test-util` clock is not enabled), so this pins the deadline branch's
    /// contract through the same abort path: cancel after the claim and assert
    /// the structured `reason` reaches the response body. The timeout literal
    /// itself is exercised by the manual acceptance in tasks.md 3.1.
    #[tokio::test]
    async fn aborted_compaction_reports_a_structured_reason() {
        use axum::extract::State as AxumState;

        let (state, _server, _tempdir) = stuck_compaction_fixture("compact-reason").await;
        let handler_state = Arc::clone(&state);
        let compact = tokio::spawn(async move {
            post_compact(
                AxumState(handler_state),
                axum::extract::Path("compact-reason".to_string()),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !state.session_runs.is_active("compact-reason") {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("post_compact must claim the session");
        state.session_runs.cancel("compact-reason");

        let response = tokio::time::timeout(std::time::Duration::from_secs(5), compact)
            .await
            .expect("cancelled compaction must return promptly")
            .expect("post_compact task must not panic")
            .expect("handler returns Ok");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
            .await
            .expect("read compact response body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["compacted"], false);
        assert_eq!(body["reason"], "cancelled");
        assert!(!state.session_runs.is_active("compact-reason"));
    }

    // ── Steered ("send now") queued messages ──────────────────────────────

    #[tokio::test]
    async fn steer_moves_pending_to_steering_and_restores_to_head() {
        let state = continuation_test_state().await;
        state
            .enqueue_message("session-a", "one".to_string(), false)
            .await
            .expect("enqueue one");
        let second = state
            .enqueue_message("session-a", "two".to_string(), false)
            .await
            .expect("enqueue two");

        // Steer the second (non-head) message: it leaves the FIFO.
        let steered = state
            .steer_queued_message("session-a", &second.message_id)
            .await
            .expect("steer");
        assert_eq!(steered.message, "two");
        let snapshot = state.queued_messages_snapshot("session-a").await;
        assert_eq!(snapshot.len(), 2, "steered entries stay snapshot-visible");
        assert_eq!(snapshot[0].message, "one");
        assert_eq!(snapshot[0].status, QueuedStatus::Pending);
        assert_eq!(snapshot[1].message, "two");
        assert_eq!(snapshot[1].status, QueuedStatus::Steering);
        // The scheduler still sees only the FIFO head ("one") as startable.
        assert_eq!(
            state
                .queued_head_run_id("session-a")
                .await
                .as_deref()
                .map(|_| ()),
            Some(())
        );
        let head = state.queued_messages_snapshot("session-a").await;
        assert_eq!(head[0].message, "one");

        // Double-steer is rejected (the message is already steering).
        assert!(state
            .steer_queued_message("session-a", &second.message_id)
            .await
            .is_none());

        // A run ends without consuming it: restored to the FIFO HEAD (ahead
        // of "one", which was never steered).
        let restored = state.restore_steered_messages("session-a").await;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].message, "two");
        let snapshot = state.queued_messages_snapshot("session-a").await;
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].message, "two", "restored to head");
        assert_eq!(snapshot[0].status, QueuedStatus::Pending);
        assert_eq!(snapshot[1].message, "one");

        // The next run start claims the restored head, not "one".
        let continuation = prepare_message_continuation(&state, "session-a")
            .await
            .expect("continuation after restore");
        assert_eq!(continuation.message, "two");
    }

    #[tokio::test]
    async fn take_steered_drains_for_injection_exactly_once() {
        let state = continuation_test_state().await;
        let first = state
            .enqueue_message("session-a", "urgent-a".to_string(), false)
            .await
            .expect("enqueue a");
        let second = state
            .enqueue_message("session-a", "urgent-b".to_string(), false)
            .await
            .expect("enqueue b");
        state
            .steer_queued_message("session-a", &first.message_id)
            .await
            .expect("steer a");
        state
            .steer_queued_message("session-a", &second.message_id)
            .await
            .expect("steer b");

        // The active run's inbox drains everything parked, in arrival order.
        let drained = state.take_steered_messages("session-a").await;
        assert_eq!(
            drained
                .iter()
                .map(|m| m.message.as_str())
                .collect::<Vec<_>>(),
            vec!["urgent-a", "urgent-b"]
        );
        // A second drain (next round) finds nothing — no double injection.
        assert!(state.take_steered_messages("session-a").await.is_empty());
        // Consumed messages are gone for good: restore finds nothing.
        assert!(state.restore_steered_messages("session-a").await.is_empty());
        assert_eq!(state.message_queue_depth("session-a").await, 0);
    }

    #[tokio::test]
    async fn steer_rejects_unknown_and_preserves_clear_semantics() {
        let state = continuation_test_state().await;
        assert!(state
            .steer_queued_message("session-a", "no-such-id")
            .await
            .is_none());
        let queued = state
            .enqueue_message("session-a", "later".to_string(), false)
            .await
            .expect("enqueue");
        // A steered message cannot be retracted (it is not pending); clearing
        // the queue DOES drop it — "drop everything" wins, matching the
        // user's intent to empty the queue.
        state
            .steer_queued_message("session-a", &queued.message_id)
            .await
            .expect("steer");
        assert!(
            !state
                .remove_queued_message("session-a", &queued.message_id)
                .await
        );
        assert_eq!(state.clear_queued_messages("session-a").await, 1);
        assert!(state.take_steered_messages("session-a").await.is_empty());
    }

    #[test]
    fn claim_rejects_second_run() {
        let registry = RunRegistry::new();
        assert!(registry.claim("s1", test_run("r1")).is_ok());
        let (status, _) = registry.claim("s1", test_run("r2")).unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        // A different session is unaffected.
        assert!(registry.claim("s2", test_run("r3")).is_ok());
    }

    #[test]
    fn finish_releases_claim() {
        let registry = RunRegistry::new();
        registry.claim("s1", test_run("r1")).unwrap();
        // A stale run_id must not release the current owner's claim.
        registry.finish("s1", "other");
        assert!(registry.is_active("s1"));
        registry.finish("s1", "r1");
        assert!(!registry.is_active("s1"));
        assert!(registry.claim("s1", test_run("r2")).is_ok());
    }

    #[test]
    fn cancel_signals_token_and_reports_activity() {
        let registry = RunRegistry::new();
        assert!(!registry.cancel("nobody"));
        let run = test_run("r1");
        let token = run.cancel.clone();
        registry.claim("s1", run).unwrap();
        assert!(registry.cancel("s1"));
        assert!(token.is_cancelled());
        // The claim itself stays until the run task calls finish (final save
        // must complete before a new run can start).
        assert!(registry.is_active("s1"));
    }

    #[tokio::test]
    async fn idle_result_claims_batch_without_removing_it_before_ack() {
        let state = continuation_test_state().await;
        state
            .record_background_result(background_result("bg_1", "session-a"))
            .await;
        state
            .record_background_result(background_result("bg_2", "session-a"))
            .await;

        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await
        .expect("idle session should claim a continuation");

        assert!(state.session_runs.is_active("session-a"));
        assert_eq!(
            state
                .background_results_snapshot_for_session("session-a")
                .await
                .len(),
            2,
            "claimed results remain recoverable until the start save is acknowledged"
        );
        let payload: serde_json::Value =
            serde_json::from_str(&continuation.message).expect("structured continuation JSON");
        assert_eq!(payload["type"], "background_task_results");
        assert_eq!(payload["results"][0]["task_id"], "bg_1");
        assert_eq!(payload["results"][1]["task_id"], "bg_2");

        assert!(
            state
                .ack_background_result_claim("session-a", &continuation.run_id)
                .await
        );
        assert!(state
            .background_results_snapshot_for_session("session-a")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn acknowledged_task_id_rejects_late_duplicate_without_sse() {
        let state = continuation_test_state().await;
        let mut events = state.global_event_hub.subscribe();
        let result = background_result("bg_1", "session-a");
        assert!(state.record_background_result(result.clone()).await);
        events.recv().await.expect("first result SSE");
        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await
        .expect("claim continuation");
        assert!(
            state
                .ack_background_result_claim("session-a", &continuation.run_id)
                .await
        );

        assert!(!state.record_background_result(result).await);
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(state
            .background_results_snapshot_for_session("session-a")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn unacknowledged_claim_requeues_without_handoff_after_startup_crash() {
        let state = continuation_test_state().await;
        state
            .record_background_result(background_result("bg_1", "session-a"))
            .await;
        let first = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await
        .expect("first continuation claim");

        let retry = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::RunFinished {
                session_id: "session-a".to_string(),
                run_id: first.run_id.clone(),
                final_save_succeeded: false,
            },
        )
        .await;

        assert!(retry.is_none(), "failed run must not hand off as success");
        assert!(!state.session_runs.is_active("session-a"));
        assert_eq!(
            state
                .background_results_snapshot_for_session("session-a")
                .await
                .len(),
            1,
            "failed run's unacknowledged claim remains recoverable"
        );
    }

    #[tokio::test]
    async fn busy_result_waits_until_run_finished_before_handoff() {
        let state = continuation_test_state().await;
        state
            .session_runs
            .claim("session-a", test_run("foreground"))
            .expect("foreground claim");
        state
            .record_background_result(background_result("bg_1", "session-a"))
            .await;

        let while_busy = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await;
        assert!(
            while_busy.is_none(),
            "busy session must leave inbox pending"
        );
        assert_eq!(
            state
                .background_results_snapshot_for_session("session-a")
                .await
                .len(),
            1
        );

        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::RunFinished {
                session_id: "session-a".to_string(),
                run_id: "foreground".to_string(),
                final_save_succeeded: true,
            },
        )
        .await
        .expect("finishing owner should hand off to pending continuation");
        assert_ne!(continuation.run_id, "foreground");
        assert_eq!(
            state.session_runs.active_run_id("session-a").as_deref(),
            Some(continuation.run_id.as_str())
        );
    }

    #[tokio::test]
    async fn failed_final_save_releases_without_handoff_and_preserves_pending_results() {
        let state = continuation_test_state().await;
        state
            .session_runs
            .claim("session-a", test_run("foreground"))
            .expect("foreground claim");
        state
            .record_background_result(background_result("bg_1", "session-a"))
            .await;

        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::RunFinished {
                session_id: "session-a".to_string(),
                run_id: "foreground".to_string(),
                final_save_succeeded: false,
            },
        )
        .await;

        assert!(
            continuation.is_none(),
            "failed final persistence must not hand off to a continuation"
        );
        assert!(!state.session_runs.is_active("session-a"));
        assert_eq!(
            state
                .background_results_snapshot_for_session("session-a")
                .await
                .iter()
                .map(|result| result.task_id.as_str())
                .collect::<Vec<_>>(),
            vec!["bg_1"]
        );

        state
            .record_background_result(background_result("bg_2", "session-a"))
            .await;
        let while_blocked = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::ResultReady {
                session_id: "session-a".to_string(),
            },
        )
        .await;
        assert!(
            while_blocked.is_none(),
            "new result-ready events must not bypass a failed-save retry barrier"
        );

        state
            .session_runs
            .claim("session-a", test_run("foreground-retry"))
            .expect("explicit user retry can claim the released session");
        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::RunFinished {
                session_id: "session-a".to_string(),
                run_id: "foreground-retry".to_string(),
                final_save_succeeded: true,
            },
        )
        .await
        .expect("successful retry clears the barrier and hands off pending results");
        let payload: serde_json::Value =
            serde_json::from_str(&continuation.message).expect("continuation JSON");
        assert_eq!(payload["results"][0]["task_id"], "bg_1");
        assert_eq!(payload["results"][1]["task_id"], "bg_2");
    }

    #[tokio::test]
    async fn cancelled_run_hands_off_with_a_fresh_cancellation_token() {
        let state = continuation_test_state().await;
        let foreground = test_run("foreground");
        let foreground_cancel = foreground.cancel.clone();
        state
            .session_runs
            .claim("session-a", foreground)
            .expect("foreground claim");
        state
            .record_background_result(background_result("bg_1", "session-a"))
            .await;

        assert!(state.session_runs.cancel("session-a"));
        assert!(foreground_cancel.is_cancelled());
        let continuation = prepare_background_continuation(
            &state,
            BackgroundSchedulerEvent::RunFinished {
                session_id: "session-a".to_string(),
                run_id: "foreground".to_string(),
                final_save_succeeded: true,
            },
        )
        .await
        .expect("cancelled run should schedule retained results after completion");

        assert!(!continuation.cancel.is_cancelled());
        assert_eq!(
            state.session_runs.active_run_id("session-a").as_deref(),
            Some(continuation.run_id.as_str())
        );
    }

    #[tokio::test]
    async fn failed_guarded_save_is_propagated_to_run_finished() {
        let registry = RunRegistry::new();
        registry
            .claim("session-a", test_run("foreground"))
            .expect("foreground claim");
        let (completion_tx, mut completion_rx) = mpsc::unbounded_channel();
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let save_gen = AtomicU64::new(1);
        let save_lock = tokio::sync::Mutex::new(());
        let guard = RunClaimGuard {
            registry,
            session_id: "session-a".to_string(),
            run_id: "foreground".to_string(),
            completion_tx: Some(completion_tx),
            final_save_succeeded: false,
        };

        run_under_claim(
            guard,
            guarded_save(
                &sessions,
                "missing-session",
                &[ChatMessage::user("durable")],
                None,
                1,
                &save_gen,
                &save_lock,
            ),
        )
        .await;

        let event = completion_rx.recv().await.expect("run-finished event");
        assert!(matches!(
            event,
            BackgroundSchedulerEvent::RunFinished {
                run_id,
                final_save_succeeded: false,
                ..
            } if run_id == "foreground"
        ));
    }

    #[tokio::test]
    async fn guarded_save_reports_missing_session_as_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let save_gen = AtomicU64::new(1);
        let save_lock = tokio::sync::Mutex::new(());

        let saved = guarded_save(
            &sessions,
            "missing-session",
            &[ChatMessage::user("durable")],
            None,
            1,
            &save_gen,
            &save_lock,
        )
        .await;

        assert!(!saved);
    }

    #[tokio::test]
    async fn panic_releases_claim_via_drop_guard() {
        let registry = RunRegistry::new();
        registry.claim("s1", test_run("r1")).unwrap();

        // Simulate a run task that panics mid-turn (e.g. a poisoned-lock
        // expect in the turn body).
        let guard_registry = registry.clone();
        let handle = tokio::spawn(async move {
            let _claim = RunClaimGuard {
                registry: guard_registry,
                session_id: "s1".to_string(),
                run_id: "r1".to_string(),
                completion_tx: None,
                final_save_succeeded: false,
            };
            panic!("simulated turn panic");
        });
        let err = handle.await.expect_err("task must panic");
        assert!(err.is_panic());

        // The guard released the claim during unwinding: no 409 leak.
        assert!(!registry.is_active("s1"));
        assert!(registry.claim("s1", test_run("r2")).is_ok());
    }

    // ── Persistence bridge (Task 5) ───────────────────────────────────────

    #[tokio::test]
    async fn save_session_history_preserves_tool_call_pairing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let session = sessions.create(Some("pairing")).await.expect("create");

        // History shaped like a completed tool round: assistant tool_calls
        // followed by the matching tool result.
        let tool_call = crate::api::ToolCall {
            id: "call_1".into(),
            r#type: "function".into(),
            function: crate::api::ToolCallFunction {
                name: "file_write".into(),
                arguments: r#"{"path":"a.txt","content":"x"}"#.into(),
            },
        };
        let history = vec![
            ChatMessage::user("write a.txt"),
            ChatMessage::assistant_with_tools(vec![tool_call]),
            ChatMessage::tool("call_1", r#"{"success":true}"#),
            ChatMessage::assistant("done"),
        ];
        save_session_history(&sessions, &session.id, &history, None).await;

        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert_eq!(persisted.messages.len(), 4);
        let calls = persisted.messages[1]
            .tool_calls
            .as_ref()
            .expect("assistant tool_calls persisted");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "file_write");
        assert_eq!(persisted.messages[2].role, "tool");
        assert_eq!(
            persisted.messages[2].tool_call_id.as_deref(),
            Some("call_1")
        );

        // Reload from disk through a fresh manager: the pairing must survive
        // the JSON round-trip, not just the in-memory index.
        let reloaded = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let disk = reloaded
            .load(&session.id)
            .await
            .expect("load")
            .expect("session file on disk");
        assert_eq!(
            disk.messages[1]
                .tool_calls
                .as_ref()
                .expect("tool_calls on disk")[0]
                .id,
            "call_1"
        );
        assert_eq!(disk.messages[2].tool_call_id.as_deref(), Some("call_1"));
    }

    #[tokio::test]
    async fn save_session_history_repairs_dangling_tool_calls() {
        // A cancelled run can snapshot a history whose assistant tool_calls
        // have no results yet; the save must inject interrupted results so
        // the restored history stays API-compliant.
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let session = sessions.create(Some("repair")).await.expect("create");

        let history = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant_with_tools(vec![crate::api::ToolCall {
                id: "call_orphan".into(),
                r#type: "function".into(),
                function: crate::api::ToolCallFunction {
                    name: "file_read".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                },
            }]),
        ];
        save_session_history(&sessions, &session.id, &history, None).await;

        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert_eq!(persisted.messages.len(), 3, "synthetic tool result added");
        assert_eq!(persisted.messages[2].role, "tool");
        assert_eq!(
            persisted.messages[2].tool_call_id.as_deref(),
            Some("call_orphan")
        );
    }

    #[tokio::test]
    async fn guarded_save_skips_stale_snapshot() {
        // Regression: a spawned save holding an older snapshot must never
        // overwrite a newer save (e.g. the turn-end final save). Two
        // generations are claimed stale-then-new; the stale task reaches the
        // write first and must self-skip, leaving the newer snapshot to win.
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let session = sessions.create(Some("gen")).await.expect("create");
        let save_gen = Arc::new(AtomicU64::new(0));
        let save_lock = Arc::new(Mutex::new(()));

        let stale_gen = claim_save_generation(&save_gen);
        let new_gen = claim_save_generation(&save_gen);

        // Stale writer arrives first: self-skips because a newer generation
        // was claimed meanwhile.
        guarded_save(
            &sessions,
            &session.id,
            &[ChatMessage::user("stale")],
            None,
            stale_gen,
            &save_gen,
            &save_lock,
        )
        .await;
        assert!(
            sessions
                .get(&session.id)
                .await
                .expect("session")
                .messages
                .is_empty(),
            "stale snapshot must not be persisted"
        );

        // The newer snapshot is still the latest claim: it persists.
        guarded_save(
            &sessions,
            &session.id,
            &[ChatMessage::user("new")],
            None,
            new_gen,
            &save_gen,
            &save_lock,
        )
        .await;
        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert_eq!(persisted.messages.len(), 1);
        assert_eq!(persisted.messages[0].content, "new");

        // A late stale retry (older snapshot finishing after the newer write,
        // the interleaving from the review finding) still cannot overwrite.
        guarded_save(
            &sessions,
            &session.id,
            &[ChatMessage::user("stale")],
            None,
            stale_gen,
            &save_gen,
            &save_lock,
        )
        .await;
        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert_eq!(persisted.messages.len(), 1);
        assert_eq!(persisted.messages[0].content, "new");
    }

    #[tokio::test]
    async fn save_session_history_persists_validated_compaction_state_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let session = sessions
            .create(Some("compaction-state"))
            .await
            .expect("create");
        let history = vec![
            ChatMessage::user("first"),
            ChatMessage::assistant("a"),
            ChatMessage::user("second"),
        ];
        let state = crate::agent::runtime::CompactionState {
            version: crate::agent::runtime::COMPACTION_STATE_VERSION,
            summary: "summary of first".to_string(),
            boundary: 1,
            micro_compact_frontier: 1,
        };

        assert!(save_session_history(&sessions, &session.id, &history, Some(&state)).await);
        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert_eq!(persisted.messages.len(), 3);
        assert_eq!(
            crate::context::memory_session::auto_compaction_state(&persisted),
            Some(state.clone()),
            "history and compaction metadata must land together"
        );
        assert!(
            persisted
                .messages
                .iter()
                .all(|m| !m.content.contains("<previous_conversation_summary>")),
            "raw history must not be rewritten by automatic compaction"
        );

        // A later save without compaction clears stale metadata in the same
        // record update and preserves the full message list.
        assert!(save_session_history(&sessions, &session.id, &history, None).await);
        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert!(crate::context::memory_session::auto_compaction_state(&persisted).is_none());
        assert_eq!(persisted.messages.len(), 3);
    }

    #[tokio::test]
    async fn guarded_save_keeps_new_compaction_state_when_stale_save_arrives() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let session = sessions
            .create(Some("compaction-gen"))
            .await
            .expect("create");
        let save_gen = Arc::new(AtomicU64::new(0));
        let save_lock = Arc::new(Mutex::new(()));
        let stale_gen = claim_save_generation(&save_gen);
        let new_gen = claim_save_generation(&save_gen);
        let old_state = crate::agent::runtime::CompactionState {
            version: crate::agent::runtime::COMPACTION_STATE_VERSION,
            summary: "old".to_string(),
            boundary: 1,
            micro_compact_frontier: 1,
        };
        let new_state = crate::agent::runtime::CompactionState {
            version: crate::agent::runtime::COMPACTION_STATE_VERSION,
            summary: "new".to_string(),
            boundary: 1,
            micro_compact_frontier: 1,
        };

        let history = vec![
            ChatMessage::user("new-first"),
            ChatMessage::assistant("new-tail"),
        ];
        assert!(
            guarded_save(
                &sessions,
                &session.id,
                &history,
                Some(&new_state),
                new_gen,
                &save_gen,
                &save_lock,
            )
            .await
        );
        assert!(
            !guarded_save(
                &sessions,
                &session.id,
                &[ChatMessage::user("stale")],
                Some(&old_state),
                stale_gen,
                &save_gen,
                &save_lock,
            )
            .await
        );
        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert_eq!(persisted.messages.len(), 2);
        assert_eq!(persisted.messages[0].content, "new-first");
        assert_eq!(
            crate::context::memory_session::auto_compaction_state(&persisted),
            Some(new_state)
        );
    }

    #[tokio::test]
    async fn save_drops_compaction_state_when_sanitize_shifts_indices() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sessions = MemorySessionManager::with_project_root(temp.path().to_path_buf());
        let session = sessions
            .create(Some("sanitize-shift"))
            .await
            .expect("create");
        let stale_state = crate::agent::runtime::CompactionState {
            version: crate::agent::runtime::COMPACTION_STATE_VERSION,
            summary: "before sanitize added a tool result".to_string(),
            boundary: 1,
            micro_compact_frontier: 1,
        };

        // Dangling assistant tool_calls: sanitize inserts a synthetic tool
        // result after the assistant, shifting every later index.
        let history = vec![
            ChatMessage::user("first"),
            ChatMessage::assistant_with_tools(vec![crate::api::ToolCall {
                id: "orphan".into(),
                r#type: "function".into(),
                function: crate::api::ToolCallFunction {
                    name: "file_read".into(),
                    arguments: r#"{"path":"a.txt"}"#.into(),
                },
            }]),
            ChatMessage::user("tail"),
        ];

        assert!(save_session_history(&sessions, &session.id, &history, Some(&stale_state)).await);
        let persisted = sessions.get(&session.id).await.expect("session persists");
        assert_eq!(persisted.messages.len(), 4, "sanitize inserted a result");
        assert!(
            crate::context::memory_session::auto_compaction_state(&persisted).is_none(),
            "shifted indices must not be restored onto sanitized history"
        );
    }

    #[tokio::test]
    async fn ordinary_run_auto_compacts_and_restores_view_across_turns() {
        use axum::extract::State as AxumState;
        use axum::routing::post;
        use axum::Router;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        #[derive(Default)]
        struct MockUpstream {
            compaction_calls: AtomicUsize,
            main_calls: AtomicUsize,
            last_main_request: std::sync::Mutex<Option<serde_json::Value>>,
        }

        async fn chat_handler(
            AxumState(upstream): AxumState<Arc<MockUpstream>>,
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            let stream = body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_compaction = body
                .get("messages")
                .and_then(|m| m.as_array())
                .map(|arr| {
                    arr.iter().any(|m| {
                        m.get("content")
                            .and_then(|c| c.as_str())
                            .is_some_and(|c| c.contains("conversation summary assistant"))
                    })
                })
                .unwrap_or(false);
            if is_compaction || !stream {
                if is_compaction {
                    upstream
                        .compaction_calls
                        .fetch_add(1, AtomicOrdering::SeqCst);
                }
                let content = if is_compaction {
                    r#"{"summary":"compacted web history","memories":[]}"#.to_string()
                } else {
                    upstream.main_calls.fetch_add(1, AtomicOrdering::SeqCst);
                    "done".to_string()
                };
                return axum::Json(serde_json::json!({
                    "id": "resp-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "test-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": content},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
                }))
                .into_response();
            }
            upstream.main_calls.fetch_add(1, AtomicOrdering::SeqCst);
            *upstream.last_main_request.lock().unwrap() = Some(body);
            let sse = concat!(
                "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            ([("content-type", "text/event-stream")], sse.to_string()).into_response()
        }

        let upstream = Arc::new(MockUpstream::default());
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_handler))
            .with_state(Arc::clone(&upstream));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        // Large enough for the assembled system prompt + tool definitions,
        // while the seeded history clearly exceeds the compaction threshold.
        // After summarization the view is small enough that the next run
        // should reuse it without re-compacting.
        settings.models.main.context_window = Some(200_000);
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);

        let mut seed_messages = Vec::new();
        for i in 0..100 {
            seed_messages.push(crate::context::memory_session::SessionMessage {
                role: "user".to_string(),
                content: format!("long history message {i} {}", "x".repeat(12_000)),
                tool_call_id: None,
                tool_calls: None,
                timestamp: chrono::Utc::now(),
                metadata: std::collections::HashMap::new(),
            });
        }
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id("web-long", None)
                    .with_project(temp.path().to_path_buf()),
            )
            .await
            .unwrap();
        state
            .session_manager
            .update_session_record("web-long", |s| {
                s.messages = seed_messages.clone();
            })
            .await
            .unwrap();

        let first_ok = run_session_turn(
            &state,
            "web-long",
            "run-1",
            "first web message".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        assert!(first_ok, "first ordinary web run must succeed");
        assert!(
            upstream.compaction_calls.load(AtomicOrdering::SeqCst) >= 1,
            "ordinary web run must invoke the summary compactor"
        );
        let first_main = upstream
            .last_main_request
            .lock()
            .unwrap()
            .clone()
            .expect("first main request captured");
        assert!(
            first_main["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("<previous_conversation_summary>"))),
            "request after auto-compaction must include the summary block"
        );
        let persisted = state
            .session_manager
            .load("web-long")
            .await
            .unwrap()
            .unwrap();
        let compaction = crate::context::memory_session::auto_compaction_state(&persisted)
            .expect("compaction view state persists with the session");
        assert!(compaction.boundary > 0);
        assert_eq!(compaction.summary, "compacted web history");
        assert!(
            persisted
                .messages
                .iter()
                .any(|m| m.content.starts_with("long history message 0")),
            "raw history remains intact after automatic compaction"
        );
        let count_after_first = upstream.compaction_calls.load(AtomicOrdering::SeqCst);

        let second_ok = run_session_turn(
            &state,
            "web-long",
            "run-2",
            "second web message".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        assert!(second_ok, "second ordinary web run must succeed");
        assert_eq!(
            upstream.compaction_calls.load(AtomicOrdering::SeqCst),
            count_after_first,
            "restored compacted view should avoid unnecessary re-compaction"
        );
        let second_main = upstream
            .last_main_request
            .lock()
            .unwrap()
            .clone()
            .expect("second main request captured");
        assert!(
            second_main["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("<previous_conversation_summary>"))),
            "next turn must reuse the summary view"
        );
        let persisted = state
            .session_manager
            .load("web-long")
            .await
            .unwrap()
            .unwrap();
        assert!(
            persisted
                .messages
                .iter()
                .any(|m| m.content.starts_with("long history message 0")),
            "raw history remains intact across turns"
        );
    }

    // ── Subagent retry endpoint ──────────────────────────────────────────

    fn retry_test_transcript(
        id: &str,
        session_id: &str,
        status: crate::transcript::TranscriptStatus,
    ) -> crate::transcript::SubagentTranscript {
        crate::transcript::SubagentTranscript {
            id: id.to_string(),
            session_id: session_id.to_string(),
            parent_id: None,
            label: "task: analyze the auth flow".to_string(),
            status,
            system_prompt: Some("You are an explorer.".to_string()),
            user_prompt: "Find all uses of refresh_token".to_string(),
            started_at: 1_000,
            finished_at: Some(2_000),
            total_tokens: 500,
            max_rounds: None,
            actual_rounds: 2,
            token_budget_k: None,
            error_message: Some("rate limited".to_string()),
            summary: None,
            failure_diagnostics: None,
            project_path: None,
            node_type: None,
            events: vec![],
        }
    }

    #[test]
    fn retry_message_carries_original_prompt_verbatim() {
        let transcript = retry_test_transcript(
            "n1",
            "session-a",
            crate::transcript::TranscriptStatus::Failed,
        );
        let message = build_subagent_retry_message(&transcript, None);
        assert!(
            message.contains("Find all uses of refresh_token"),
            "original prompt must be embedded verbatim"
        );
        assert!(
            message.contains("task tool"),
            "retry must be parent-mediated via the task tool"
        );
        // Trimmed labels never leak surrounding whitespace into the message.
        assert!(!message.contains("  "));
    }

    #[test]
    fn retry_message_with_summary_directs_context_carrying_resume() {
        let transcript = retry_test_transcript(
            "n2",
            "session-a",
            crate::transcript::TranscriptStatus::Failed,
        );
        let message = build_subagent_retry_message(
            &transcript,
            Some("- thought: located auth module\n- tool #1: grep(refresh_token, src/auth)"),
        );
        assert!(
            message.contains("<previous-attempt>"),
            "summary must be embedded in a previous-attempt block"
        );
        assert!(
            message.contains("located auth module"),
            "summary content must survive verbatim"
        );
        assert!(
            message.contains("instead of redoing completed work"),
            "the resume directive must tell the parent to carry the context"
        );
    }

    #[test]
    fn summarize_messages_keeps_thoughts_tools_and_verdicts() {
        use crate::api::types::{ChatMessage, ToolCall, ToolCallFunction};
        let messages = vec![
            ChatMessage::user("do the task"),
            ChatMessage {
                role: "assistant".into(),
                content: Some("Found the auth module.".into()),
                reasoning_content: None,
                tool_calls: Some(vec![ToolCall {
                    id: "c1".into(),
                    r#type: "function".into(),
                    function: ToolCallFunction {
                        name: "grep".into(),
                        arguments: r#"{"pattern":"refresh_token","path":"src/auth"}"#.into(),
                    },
                }]),
                tool_call_id: None,
            },
            ChatMessage::tool("c1", r#"{"matches": 12, "files": ["src/auth/mod.rs"]}"#),
            ChatMessage {
                role: "assistant".into(),
                content: Some("The refresh token is rotated in src/auth/mod.rs.".into()),
                reasoning_content: None,
                tool_calls: None,
                tool_call_id: None,
            },
        ];
        let summary = summarize_subagent_messages(&messages, 120);
        assert!(summary.contains("thought: Found the auth module."));
        assert!(summary.contains("tool #1: grep(refresh_token, src/auth)"));
        assert!(summary.contains("result:"));
        assert!(summary.contains("refresh token is rotated"));
    }

    #[test]
    fn summarize_messages_truncates_long_histories_and_bodies() {
        use crate::api::types::ChatMessage;
        // Long body in a tool result gets truncated to a bounded excerpt.
        let long_body = "x".repeat(5_000);
        let messages = vec![ChatMessage::tool("c1", &long_body)];
        let summary = summarize_subagent_messages(&messages, 120);
        assert!(summary.len() < 1_000, "bulky bodies must be dropped");

        // Histories beyond max_items collapse to a truncation marker.
        let many: Vec<ChatMessage> = (0..200)
            .map(|i| ChatMessage::assistant(format!("note {i}")))
            .collect();
        let summary = summarize_subagent_messages(&many, 50);
        assert!(summary.contains("(history truncated)"));
    }

    #[test]
    fn summarize_messages_empty_history_reports_no_progress() {
        let summary = summarize_subagent_messages(&[], 120);
        assert_eq!(summary, "(no recorded progress)");
    }

    #[tokio::test]
    async fn subagent_retry_rejects_unknown_session_and_node() {
        let state = continuation_test_state().await;

        let err = post_subagent_retry(
            State(Arc::clone(&state)),
            Path(("missing-session".to_string(), "node-1".to_string())),
        )
        .await
        .expect_err("unknown session must 404");
        assert_eq!(err.0, StatusCode::NOT_FOUND);

        let err = post_subagent_retry(
            State(Arc::clone(&state)),
            Path(("session-a".to_string(), "node-1".to_string())),
        )
        .await
        .expect_err("missing transcript must 404");
        assert_eq!(err.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn subagent_retry_rejects_non_failed_transcript_and_starts_turn_when_idle() {
        let state = continuation_test_state().await;
        let store = crate::transcript::SubagentTranscriptStore::open(std::path::Path::new(
            &state.app_state.settings.storage.transcript.db_path,
        ))
        .expect("open transcript store");
        store
            .save(
                &retry_test_transcript(
                    "node-ok",
                    "session-a",
                    crate::transcript::TranscriptStatus::Completed,
                ),
                None,
            )
            .expect("save completed transcript");

        let err = post_subagent_retry(
            State(Arc::clone(&state)),
            Path(("session-a".to_string(), "node-ok".to_string())),
        )
        .await
        .expect_err("completed transcript must 409");
        assert_eq!(err.0, StatusCode::CONFLICT);

        store
            .save(
                &retry_test_transcript(
                    "node-failed",
                    "session-a",
                    crate::transcript::TranscriptStatus::Failed,
                ),
                None,
            )
            .expect("save failed transcript");

        let (status, Json(response)) = post_subagent_retry(
            State(Arc::clone(&state)),
            Path(("session-a".to_string(), "node-failed".to_string())),
        )
        .await
        .expect("retry must be accepted");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(response.session_id, "session-a");
        assert!(!response.queued, "idle session starts the turn immediately");
        assert!(state.session_runs.is_active("session-a"));
        state.session_runs.finish("session-a", &response.run_id);
    }

    #[tokio::test]
    async fn subagent_retry_uses_progress_store_messages_when_available() {
        let state = continuation_test_state().await;
        let store = crate::transcript::SubagentTranscriptStore::open(std::path::Path::new(
            &state.app_state.settings.storage.transcript.db_path,
        ))
        .expect("open transcript store");
        store
            .save(
                &retry_test_transcript(
                    "node-with-history",
                    "session-a",
                    crate::transcript::TranscriptStatus::Failed,
                ),
                None,
            )
            .expect("save failed transcript");

        // Seed the in-memory progress store with the failed attempt's full
        // conversation, as the observer would have captured it.
        {
            use crate::progress::{SubagentProgress, SubagentStatus};
            let mut progress = state.subagent_progress.write().await;
            progress.entry("session-a".to_string()).or_default().insert(
                "node-with-history".to_string(),
                SubagentProgress {
                    node_id: "node-with-history".to_string(),
                    parent_id: None,
                    label: "task: analyze the auth flow".to_string(),
                    status: SubagentStatus::Failed,
                    round: Some(3),
                    max_rounds: Some(100),
                    current_tool: None,
                    current_params: None,
                    action_log: Vec::new(),
                    text_snapshot: None,
                    started_at: 1_000,
                    elapsed_ms: 5_000,
                    metadata: None,
                    progress_delta: None,
                    token_budget_k: None,
                    cumulative_tokens: 1_200,
                    error_details: None,
                    events: Vec::new(),
                    messages: vec![
                        crate::api::types::ChatMessage::user("find refresh token uses"),
                        crate::api::types::ChatMessage::assistant("Found src/auth/mod.rs."),
                    ],
                    consumed_message_ids: Vec::new(),
                    text_delta: None,
                    reasoning_delta: None,
                    llm_phase: None,
                    model_routing: None,
                },
            );
        }

        let (status, Json(response)) = post_subagent_retry(
            State(Arc::clone(&state)),
            Path(("session-a".to_string(), "node-with-history".to_string())),
        )
        .await
        .expect("retry must be accepted");
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(!response.queued);

        // The injected retry turn (queued message or spawned run input)
        // carries the previous-attempt summary. The turn was spawned, so the
        // observable contract is: the run started and the store was consulted
        // (the summary path is covered by the pure-function tests; here we
        // verify the endpoint accepts a store-backed retry without error).
        assert!(state.session_runs.is_active("session-a"));
        state.session_runs.finish("session-a", &response.run_id);
    }

    #[test]
    fn turn_context_usage_includes_session_ledger_summary_and_isolates_sessions() {
        use crate::usage::{
            query_summary, GroupBy, UsageContext, UsageEventRecord, UsageFilter, UsageLedger,
        };

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("usage.db");
        let ledger = UsageLedger::open(&path).unwrap();
        let record = |session: &str, cost: Option<f64>, tokens: u64| UsageEventRecord {
            occurred_at_ms: 1000,
            session_id: session.to_string(),
            purpose: "main".to_string(),
            agent: None,
            provider: "openai".to_string(),
            model: "gpt-4o".to_string(),
            input_tokens: tokens,
            uncached_input_tokens: tokens,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 1,
            total_tokens: tokens + 1,
            cost_usd: cost,
            pricing_source: if cost.is_some() { "builtin" } else { "unknown" }.to_string(),
            project_path: None,
        };
        ledger.record(record("session-a", Some(0.25), 100));
        ledger.record(record("session-b", None, 50));
        ledger.flush();

        let previous = crate::usage::global_usage_ledger();
        crate::usage::set_global_usage_ledger(Some(ledger));
        let counter = crate::api::token_counter::TokenCounter::new();
        let a = build_turn_usage_json("session-a", &counter);
        let b = build_turn_usage_json("session-b", &counter);
        let empty = build_turn_usage_json("session-empty", &counter);
        crate::usage::set_global_usage_ledger(previous);

        assert_eq!(a["session_usage"]["calls"], 1);
        assert_eq!(a["session_usage"]["total_tokens"], 101);
        assert!((a["session_usage"]["cost_usd"].as_f64().unwrap() - 0.25).abs() < 1e-9);
        // Unknown cost stays null, never $0.
        assert_eq!(b["session_usage"]["calls"], 1);
        assert!(b["session_usage"]["cost_usd"].is_null());
        assert_eq!(b["session_usage"]["unknown_cost_calls"], 1);
        // No ledger records for this session -> zero aggregate with known $0.
        assert_eq!(empty["session_usage"]["calls"], 0);
        assert_eq!(empty["session_usage"]["cost_usd"], serde_json::json!(0.0));
        // Cross-check with shared query layer.
        let a_summary = query_summary(
            &path,
            &UsageFilter {
                session_id: Some("session-a".into()),
                ..Default::default()
            },
            GroupBy::None,
        )
        .unwrap();
        assert_eq!(a_summary.totals.total_tokens, 101);
        // Unused import guard for context helper API surface.
        let _ = UsageContext::main("x");
    }

    // ── Task 3: RootToolPort Propose gate (change `unattended-permission-profile`) ──

    /// Shared setup for the Propose-gate tests (maps the brief's
    /// `make_state_with_write_tool` / `clone_port` / `wait_for_pending`
    /// placeholders onto the existing `new_for_test` test pattern from
    /// `executes_in_bound_workdir` / `ask_suspends_until_bridge_resolve`):
    /// registry with the real filesystem tools, fresh rules/bridge, port in
    /// Propose mode with a fresh approval cache.
    async fn propose_gate_setup(
        temp: &tempfile::TempDir,
        entry: crate::permissions::PermissionModeEntry,
    ) -> (
        Arc<RootToolPort>,
        Arc<PermissionBridge>,
        Arc<RwLock<HashSet<String>>>,
        Arc<crate::permissions::ProposeApprovalCache>,
    ) {
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let rules = Arc::new(RwLock::new(HashSet::new()));
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        let port = Arc::new(
            RootToolPort::new_for_test(
                registry,
                Arc::clone(&rules),
                Arc::clone(&bridge),
                Some(temp.path().to_path_buf()),
            )
            .with_propose_cache(Arc::clone(&cache))
            .with_test_permission_entry(entry),
        );
        (port, bridge, rules, cache)
    }

    fn propose_entry() -> crate::permissions::PermissionModeEntry {
        crate::permissions::PermissionModeEntry {
            root_mode: crate::config::RootPermissionMode::Propose,
            effective_mode: crate::sandbox::EffectiveMode::Propose,
        }
    }

    fn normal_entry() -> crate::permissions::PermissionModeEntry {
        crate::permissions::PermissionModeEntry {
            root_mode: crate::config::RootPermissionMode::Normal,
            effective_mode: crate::sandbox::EffectiveMode::Normal,
        }
    }

    fn propose_req(path: &str) -> ToolRequest {
        ToolRequest {
            name: "file_write".into(),
            arguments: serde_json::json!({"path": path, "content": "x"}),
            session_id: "test".into(),
            turn_id: None,
            invocation_id: None,
            parallel: false,
        }
    }

    /// Poll until the bridge holds at least one pending approval; returns the
    /// full pending list (the brief's `wait_for_pending` placeholder).
    async fn wait_for_pending(
        bridge: &Arc<PermissionBridge>,
    ) -> Vec<crate::teams::permission_bridge::StructuredApproval> {
        for _ in 0..200 {
            let pending = bridge.pending().await;
            if !pending.is_empty() {
                return pending;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("approval request never appeared on the bridge");
    }

    #[tokio::test]
    async fn propose_shell_approval_carries_the_command_for_display() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (port, bridge, _rules, _cache) = propose_gate_setup(&temp, propose_entry()).await;
        let executing = {
            let port = Arc::clone(&port);
            tokio::spawn(async move {
                port.execute(ToolRequest {
                    name: "run_shell_command".into(),
                    arguments: serde_json::json!({"command": "touch note.txt"}),
                    session_id: "test".into(),
                    turn_id: None,
                    invocation_id: None,
                    parallel: false,
                })
                .await
            })
        };

        let pending = wait_for_pending(&bridge).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].command.as_deref(),
            Some("touch note.txt"),
            "Propose shell approval must carry the command text for the card/inbox"
        );
        assert!(
            pending[0].human_summary.contains("touch note.txt"),
            "human summary should show the command: {}",
            pending[0].human_summary
        );
        assert!(
            pending[0].policy_reason.contains("touch note.txt"),
            "propose reason should carry the argument digest: {}",
            pending[0].policy_reason
        );
        bridge.resolve(&pending[0].request_id, false).await;
        let _ = executing.await;
    }

    #[tokio::test]
    async fn propose_root_port_forces_ask_for_write_despite_session_rule() {
        // T-Gate: a session rule that would Allow the write in Normal mode
        // (`path:<canonical target>` — the exact rule `resolve_ask` inserts on
        // approval) must NOT short-circuit Propose: the gate runs before
        // policy and raises a `propose:` ask on the bridge.
        let temp = tempfile::tempdir().expect("tempdir");
        let (port, bridge, rules, _cache) = propose_gate_setup(&temp, propose_entry()).await;
        let rule_key = format!(
            "path:{}",
            temp.path()
                .canonicalize()
                .expect("canonical tempdir")
                .join("propose-root.txt")
                .display()
        );
        rules.write().await.insert(rule_key);

        let executing = {
            let port = Arc::clone(&port);
            tokio::spawn(async move { port.execute(propose_req("propose-root.txt")).await })
        };

        let pending = wait_for_pending(&bridge).await;
        assert_eq!(pending.len(), 1);
        assert!(
            pending[0].session_rule.starts_with("propose:file_write:"),
            "{}",
            pending[0].session_rule
        );
        bridge.resolve(&pending[0].request_id, true).await;
        let resp = executing.await.expect("waiter join");
        assert!(resp.success, "{resp:?}");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("propose-root.txt")).expect("written"),
            "x"
        );
        // The approval must not have leaked into session_rules (D2/D3).
        assert!(
            !rules.read().await.iter().any(|r| r.starts_with("propose:")),
            "propose approvals must never become rules"
        );
    }

    #[tokio::test]
    async fn propose_root_port_read_only_tool_runs_without_ask() {
        // Read-only tools bypass the gate and execute without any bridge ask.
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("Cargo.toml"), "seed").expect("seed file");
        let (port, bridge, _rules, _cache) = propose_gate_setup(&temp, propose_entry()).await;

        let resp = port
            .execute(ToolRequest {
                name: "file_read".into(),
                arguments: serde_json::json!({"path": "Cargo.toml"}),
                session_id: "test".into(),
                turn_id: None,
                invocation_id: None,
                parallel: false,
            })
            .await;
        assert!(bridge.pending().await.is_empty());
        assert!(resp.success, "{resp:?}");
    }

    #[tokio::test]
    async fn propose_root_port_grep_runs_without_ask() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("search.txt"), "needle\n").expect("seed file");
        let (port, bridge, _rules, _cache) = propose_gate_setup(&temp, propose_entry()).await;

        let resp = port
            .execute(ToolRequest {
                name: "grep".into(),
                arguments: serde_json::json!({"path": ".", "pattern": "needle"}),
                session_id: "test".into(),
                turn_id: None,
                invocation_id: None,
                parallel: false,
            })
            .await;

        assert!(bridge.pending().await.is_empty(), "grep must not ask");
        assert!(resp.success, "{resp:?}");
        assert!(resp.content.contains("search.txt:1: needle"), "{resp:?}");
    }

    #[tokio::test]
    async fn propose_root_port_read_only_shell_command_runs_without_ask() {
        // P2a: a provably read-only shell inspection bypasses the blanket
        // Propose gate for `run_shell_command`; mutating commands keep asking.
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("seed.txt"), "hello\n").expect("seed file");
        let (port, bridge, _rules, _cache) = propose_gate_setup(&temp, propose_entry()).await;

        let resp = port
            .execute(ToolRequest {
                name: "run_shell_command".into(),
                arguments: serde_json::json!({"command": "ls"}),
                session_id: "test".into(),
                turn_id: None,
                invocation_id: None,
                parallel: false,
            })
            .await;
        assert!(bridge.pending().await.is_empty(), "ls must not ask");
        assert!(resp.success, "{resp:?}");
        assert!(resp.content.contains("seed.txt"), "{resp:?}");
    }

    #[tokio::test]
    async fn propose_root_port_mutating_shell_command_still_asks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (port, bridge, _rules, _cache) = propose_gate_setup(&temp, propose_entry()).await;
        let executing = {
            let port = Arc::clone(&port);
            tokio::spawn(async move {
                port.execute(ToolRequest {
                    name: "run_shell_command".into(),
                    arguments: serde_json::json!({"command": "touch blocked.txt"}),
                    session_id: "test".into(),
                    turn_id: None,
                    invocation_id: None,
                    parallel: false,
                })
                .await
            })
        };

        let pending = wait_for_pending(&bridge).await;
        assert_eq!(pending.len(), 1);
        assert!(
            pending[0]
                .session_rule
                .starts_with("propose:run_shell_command:"),
            "{}",
            pending[0].session_rule
        );
        bridge.resolve(&pending[0].request_id, false).await;
        let _ = executing.await;
    }

    #[tokio::test]
    async fn propose_bridge_ask_creates_needs_you_permission_entry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(crate::daemon::needs_you::NeedsYouStore::new(
            temp.path().join("needs-you.json"),
        ));
        let bridge =
            Arc::new(PermissionBridge::new(Duration::from_secs(5)).with_sink(store.clone()));
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let rules = Arc::new(RwLock::new(HashSet::new()));
        let port = Arc::new(
            RootToolPort::new_for_test(
                registry,
                rules,
                Arc::clone(&bridge),
                Some(temp.path().to_path_buf()),
            )
            .with_test_permission_entry(propose_entry()),
        );

        let executing = {
            let port = Arc::clone(&port);
            tokio::spawn(async move { port.execute(propose_req("needs-you-propose.txt")).await })
        };
        let pending = wait_for_pending(&bridge).await;
        assert!(pending[0].session_rule.starts_with("propose:file_write:"));

        let entry = store
            .get_pending(&pending[0].request_id)
            .expect("Propose ask must be persisted in the Needs You inbox");
        assert_eq!(
            entry.kind,
            crate::teams::needs_you_sink::NeedsYouKind::Permission
        );
        assert_eq!(entry.session_id, "test");

        bridge.resolve(&pending[0].request_id, true).await;
        assert!(executing.await.expect("waiter join").success);
    }

    #[tokio::test]
    async fn normal_root_port_still_honours_session_rule_regression() {
        // Non-Propose sessions must be byte-for-byte unchanged: the very rule
        // that satisfies `resolve_ask`'s `rule_approved` short-circuit keeps
        // answering the policy Ask without touching the bridge.
        let temp = tempfile::tempdir().expect("tempdir");
        let (port, bridge, rules, _cache) = propose_gate_setup(&temp, normal_entry()).await;
        let rule_key = format!(
            "path:{}",
            temp.path()
                .canonicalize()
                .expect("canonical tempdir")
                .join("normal-root.txt")
                .display()
        );
        rules.write().await.insert(rule_key);

        let resp = port.execute(propose_req("normal-root.txt")).await;
        assert!(
            bridge.pending().await.is_empty(),
            "Normal must not ask when the rule is approved"
        );
        assert!(resp.success, "{resp:?}");
    }

    #[tokio::test]
    async fn propose_identical_retry_after_approval_does_not_ask_again() {
        // T-Idem (design D2): approving an ask caches the exact call; an
        // identical retry executes without a new ask, different arguments
        // ask again, and the approval never becomes a session rule.
        let temp = tempfile::tempdir().expect("tempdir");
        let (port, bridge, rules, cache) = propose_gate_setup(&temp, propose_entry()).await;
        let args = serde_json::json!({"path": "propose-idem.txt", "content": "same"});
        let key = crate::permissions::propose_cache_key_scoped(
            &crate::permissions::ProposeScope::new("test", temp.path()),
            "file_write",
            &args,
        );
        let request = |arguments: serde_json::Value| ToolRequest {
            name: "file_write".into(),
            arguments,
            session_id: "test".into(),
            turn_id: None,
            invocation_id: None,
            parallel: false,
        };

        // Simulate the resolve handler's approve path (Task 5 wires it
        // end-to-end): the port registered request_id → key on the ask, the
        // handler takes the key and inserts it into the cache.
        let executing = {
            let port = Arc::clone(&port);
            let arguments = args.clone();
            tokio::spawn(async move { port.execute(request(arguments)).await })
        };
        let pending = wait_for_pending(&bridge).await;
        assert_eq!(pending.len(), 1);
        assert_eq!(
            cache.take_request(&pending[0].request_id).as_deref(),
            Some(key.as_str()),
            "the ask must have registered its cache key"
        );
        cache.insert(key.clone(), "test".into());
        bridge.resolve(&pending[0].request_id, true).await;
        let resp = executing.await.expect("waiter join");
        assert!(resp.success, "{resp:?}");

        // Identical retry: no new bridge ask, executed from the cache.
        let resp = port.execute(request(args.clone())).await;
        assert!(
            bridge.pending().await.is_empty(),
            "identical retry must not ask again"
        );
        assert!(resp.success, "{resp:?}");
        assert!(
            !rules.read().await.iter().any(|r| r.starts_with("propose:")),
            "propose approval must not become a rule"
        );
        assert!(
            !rules.read().await.contains("tool:file_write"),
            "session rules must stay untouched by propose approvals"
        );

        // Different args: a new key, so it asks again (and the deny path
        // forgets the pending request registration).
        let changed_args = serde_json::json!({"path": "propose-idem.txt", "content": "CHANGED"});
        let changed_key = crate::permissions::propose_cache_key_scoped(
            &crate::permissions::ProposeScope::new("test", temp.path()),
            "file_write",
            &changed_args,
        );
        assert_ne!(changed_key, key, "changed args must be a new key");
        let changed = ToolRequest {
            arguments: changed_args,
            ..request(serde_json::Value::Null)
        };
        let executing2 = {
            let port = Arc::clone(&port);
            tokio::spawn(async move { port.execute(changed).await })
        };
        let pending2 = wait_for_pending(&bridge).await;
        assert_eq!(pending2.len(), 1);
        bridge.resolve(&pending2[0].request_id, false).await;
        let denied = executing2.await.expect("waiter join");
        assert!(!denied.success, "{denied:?}");
        assert!(
            cache.take_request(&pending2[0].request_id).is_none(),
            "the deny path must have taken (forgotten) the registration"
        );
        // The denied call must not have overwritten the file.
        assert_eq!(
            std::fs::read_to_string(temp.path().join("propose-idem.txt"))
                .expect("the first (approved) write persists"),
            "same",
            "denied (changed-args) write must not have executed"
        );
    }

    #[tokio::test]
    async fn propose_root_cancel_mid_wait_cleans_pending_request() {
        // Regression (Task 4 fix round 1): cancelling the root execute future
        // mid-wait must forget the request-id → cache-key mapping. The bridge
        // `WaiterGuard` only removes the bridge entry, so `resolve_ask` needs
        // its own drop guard for the Propose side table. (The indefinite
        // waiter never times out, so cancel is the leak's only other path
        // besides deny.)
        let temp = tempfile::tempdir().expect("tempdir");
        let (port, bridge, _rules, cache) = propose_gate_setup(&temp, propose_entry()).await;

        let executing = {
            let port = Arc::clone(&port);
            tokio::spawn(async move { port.execute(propose_req("propose-cancel.txt")).await })
        };

        let pending = wait_for_pending(&bridge).await;
        assert_eq!(pending.len(), 1);
        assert!(
            pending[0].session_rule.starts_with("propose:file_write:"),
            "{}",
            pending[0].session_rule
        );
        let request_id = pending[0].request_id.clone();
        assert!(!executing.is_finished(), "ask must still be pending");

        executing.abort();
        assert!(executing.await.expect_err("aborted").is_cancelled());
        tokio::task::yield_now().await;

        assert!(
            bridge.pending().await.is_empty(),
            "bridge WaiterGuard removes the pending ask on cancel"
        );
        assert_eq!(
            cache.take_request(&request_id),
            None,
            "cancel must forget the Propose pending-request mapping"
        );
        assert!(
            !temp.path().join("propose-cancel.txt").exists(),
            "a cancelled ask must never execute"
        );
    }
}

#[cfg(test)]
mod publish_session_event_tests {
    use super::*;
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;

    async fn test_state() -> (std::sync::Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let app = AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        (std::sync::Arc::new(DaemonState::new(app).await), temp)
    }

    /// run 外事件与 run 内事件共用同一 seq 空间：先发布两条 run 外事件，
    /// 再用一个 DaemonEventSink 发布一条 run 内事件，三条 seq 必须严格单调。
    #[tokio::test]
    async fn publish_session_event_shares_seq_with_runs_and_is_monotonic() {
        let (state, _temp) = test_state().await;
        let sid = "sess-shell-1";

        let a = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 1 }),
        );
        let b = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 2 }),
        );
        assert_eq!(a.run_id, "");
        assert_eq!(b.run_id, "");
        assert!(
            b.seq > a.seq,
            "seq must be monotonic: {} > {}",
            b.seq,
            a.seq
        );

        let mut rx = state.session_event_hub.subscribe();
        let c = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 3 }),
        );
        let got = rx.try_recv().expect("hub subscriber receives the event");
        assert_eq!(got.seq, c.seq);
        assert_eq!(got.kind, SessionEventKind::ShellOutput);
        assert_eq!(got.data["generation"], 3);
    }

    /// `after=N` 重放包含 run 外事件：buffer 里能看到全部三条，seq 连续。
    #[tokio::test]
    async fn publish_session_event_is_replayable_after_n() {
        let (state, _temp) = test_state().await;
        let sid = "sess-shell-2";
        let first = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 1 }),
        );
        publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 2 }),
        );
        publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 3 }),
        );

        let buffer = state.session_buffer(sid);
        let binding = buffer.read().expect("buffer lock");
        let events: Vec<&SessionEvent> = binding
            .events_after(first.seq)
            .filter(|e| e.session_id == sid && e.kind == SessionEventKind::ShellOutput)
            .collect();
        assert_eq!(
            events.len(),
            2,
            "after=first.seq replays the two later events"
        );
        assert_eq!(events[0].data["generation"], 2);
        assert_eq!(events[1].data["generation"], 3);
        drop(binding);
    }

    // ── needs-you-core: late answers injected into the next turn ───────────

    /// Minimal streaming upstream that records the `messages` array of every
    /// chat request so a test can assert on what the model was shown.
    #[derive(Default)]
    struct RecordingUpstream {
        bodies: std::sync::Mutex<Vec<serde_json::Value>>,
    }

    async fn recording_chat_handler(
        axum::extract::State(upstream): axum::extract::State<Arc<RecordingUpstream>>,
        axum::Json(body): axum::Json<serde_json::Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        upstream.bodies.lock().unwrap().push(body);
        let sse = concat!(
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        ([("content-type", "text/event-stream")], sse.to_string()).into_response()
    }

    /// Spin up a daemon state whose main model points at a recording upstream.
    async fn state_with_recording_upstream(
        upstream: Arc<RecordingUpstream>,
        temp: &tempfile::TempDir,
    ) -> Arc<DaemonState> {
        let app = axum::Router::new()
            .route(
                "/v1/chat/completions",
                axum::routing::post(recording_chat_handler),
            )
            .with_state(upstream);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        Arc::new(DaemonState::new(app).await)
    }

    fn user_texts(body: &serde_json::Value) -> Vec<String> {
        body["messages"]
            .as_array()
            .map(|msgs| {
                msgs.iter()
                    .filter(|m| m["role"] == "user")
                    .filter_map(|m| m["content"].as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_needs_you_answer_is_injected_before_the_new_message_and_marked_delivered() {
        use crate::teams::needs_you_sink::{NeedsYouEntry, NeedsYouKind, NeedsYouStatus};
        let temp = tempfile::tempdir().expect("tempdir");
        let upstream = Arc::new(RecordingUpstream::default());
        let state = state_with_recording_upstream(Arc::clone(&upstream), &temp).await;
        let session_id = "needs-you-inject";
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id(session_id, None)
                    .with_project(temp.path().to_path_buf()),
            )
            .await
            .unwrap();

        // A resolved-but-undelivered answer, as the resolve handler leaves it
        // after a daemon restart (no live waiter).
        let entry = NeedsYouEntry {
            id: "late-1".into(),
            kind: NeedsYouKind::Question,
            session_id: session_id.into(),
            project: String::new(),
            summary: "Which colour?".into(),
            payload: serde_json::json!({ "question": "Which colour?" }),
            status: NeedsYouStatus::Pending,
            created_at: chrono::Utc::now(),
            resolved_at: None,
            resolution: None,
            delivered_at: None,
        };
        state.needs_you_store.upsert_pending(entry);
        assert!(state.needs_you_store.mark_resolved(
            "late-1",
            serde_json::json!({ "answer": "blue", "late": true })
        ));
        assert_eq!(
            state
                .needs_you_store
                .undelivered_for_session(session_id)
                .len(),
            1
        );

        // Turn 1: the answer must reach the model BEFORE the new user message.
        let ok = run_session_turn(
            &state,
            session_id,
            "run-inject-1",
            "continue".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        assert!(ok, "turn must succeed");
        {
            let bodies = upstream.bodies.lock().unwrap();
            let last = bodies.last().expect("upstream received a request");
            let users = user_texts(last);
            let answer_idx = users
                .iter()
                .position(|t| t.contains("[needs-you answer]") && t.contains("blue"))
                .expect("late answer present in model input");
            let new_idx = users
                .iter()
                .position(|t| t == "continue")
                .expect("new user message present");
            assert!(
                answer_idx < new_idx,
                "answer must precede the new message: {users:?}"
            );
        }
        // Delivery stamped after the start save; nothing left to inject.
        assert!(state
            .needs_you_store
            .get("late-1")
            .unwrap()
            .delivered_at
            .is_some());
        assert!(state
            .needs_you_store
            .undelivered_for_session(session_id)
            .is_empty());

        // Turn 2: no re-injection.
        let ok = run_session_turn(
            &state,
            session_id,
            "run-inject-2",
            "and now?".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        assert!(ok);
        let bodies = upstream.bodies.lock().unwrap();
        let last = bodies.last().unwrap();
        assert_eq!(
            user_texts(last)
                .iter()
                .filter(|t| t.contains("[needs-you answer]"))
                .count(),
            1,
            "exactly one copy of the answer in history (from turn 1), none re-injected"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_answers_for_other_sessions_are_not_injected() {
        use crate::teams::needs_you_sink::{NeedsYouEntry, NeedsYouKind, NeedsYouStatus};
        let temp = tempfile::tempdir().expect("tempdir");
        let upstream = Arc::new(RecordingUpstream::default());
        let state = state_with_recording_upstream(Arc::clone(&upstream), &temp).await;
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id("sess-mine", None)
                    .with_project(temp.path().to_path_buf()),
            )
            .await
            .unwrap();
        let other = NeedsYouEntry {
            id: "other-1".into(),
            kind: NeedsYouKind::Question,
            session_id: "sess-other".into(),
            project: String::new(),
            summary: "q".into(),
            payload: serde_json::json!({ "question": "q" }),
            status: NeedsYouStatus::Pending,
            created_at: chrono::Utc::now(),
            resolved_at: None,
            resolution: None,
            delivered_at: None,
        };
        state.needs_you_store.upsert_pending(other);
        assert!(state
            .needs_you_store
            .mark_resolved("other-1", serde_json::json!({ "answer": "x" })));

        let ok = run_session_turn(
            &state,
            "sess-mine",
            "run-mine",
            "hello".to_string(),
            false,
            CancellationToken::new(),
        )
        .await;
        assert!(ok);
        let bodies = upstream.bodies.lock().unwrap();
        assert!(
            user_texts(bodies.last().unwrap())
                .iter()
                .all(|t| !t.contains("[needs-you answer]")),
            "another session's answer must not leak into this one"
        );
        assert!(state
            .needs_you_store
            .get("other-1")
            .unwrap()
            .delivered_at
            .is_none());
    }
}
