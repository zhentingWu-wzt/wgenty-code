//! DaemonState -- shared state for the HTTP API server.

use crate::config::RootPermissionMode;
use crate::context::memory_session::SessionManager as MemorySessionManager;
use crate::knowledge::loader::SkillLoaderHandle;
use crate::permissions::PermissionModeStore;
use crate::permissions::ToolPermissionPolicy;
use crate::runtime::hooks::HookManager;
use crate::state::AppState;
use crate::tasks::{TaskManagementTool, TodoState};
use crate::teams::mailbox::TeamManager;
use crate::teams::permission_bridge::PermissionBridge;
use crate::tools::execution::background::{BackgroundManager, BackgroundResult, BackgroundTool};
use crate::tools::meta::team_message::TeamMessageTool;
use crate::tools::{CheckpointManager, CheckpointStore, ToolExecutor, ToolRegistry};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

/// Idle timeout (seconds): the daemon initiates a graceful shutdown when no
/// thin client is connected AND no authenticated API request has arrived for
/// this long. Counts from daemon start, so a daemon that never serves any
/// client also exits instead of lingering forever.
pub const THIN_CLIENT_IDLE_TIMEOUT_SECS: u64 = 300;

/// Grace window for a client-bound daemon (spawned with `--spawned-by`):
/// once the LAST client (WS push or heartbeat SSE) disconnects, the daemon
/// exits after this window. Short enough to follow its owner down promptly,
/// long enough to absorb page refreshes and reconnect jitter.
pub const CLIENT_BOUND_GRACE_SECS: u64 = 30;

/// Tracks active thin-client connections and the last API activity time;
/// signals the daemon to exit when it has been idle for
/// [`THIN_CLIENT_IDLE_TIMEOUT_SECS`].
pub struct ActiveClientTracker {
    count: AtomicUsize,
    /// Unix epoch milliseconds of the last observed activity (client
    /// connect/disconnect or any authenticated API request). Seeded with the
    /// tracker's creation time so the idle window starts at daemon boot.
    last_activity_ms: AtomicU64,
    zero_notify: tokio::sync::Notify,
    shutting_down: AtomicUsize,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl ActiveClientTracker {
    pub fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            last_activity_ms: AtomicU64::new(now_ms()),
            zero_notify: tokio::sync::Notify::new(),
            shutting_down: AtomicUsize::new(0),
        }
    }

    /// Record activity: any authenticated request or client connect/disconnect
    /// pushes the idle shutdown deadline out.
    pub fn touch(&self) {
        self.last_activity_ms.store(now_ms(), Ordering::Release);
    }

    /// Duration since the last observed activity.
    pub fn idle_for(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            now_ms().saturating_sub(self.last_activity_ms.load(Ordering::Acquire)),
        )
    }

    pub fn register_client(&self) -> bool {
        if self.shutting_down.load(Ordering::Acquire) != 0 {
            return false;
        }
        self.touch();
        self.count.fetch_add(1, Ordering::Release);
        true
    }

    pub fn unregister_client(&self) {
        self.touch();
        let prev = self.count.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            self.zero_notify.notify_one();
        }
    }

    pub fn client_count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    /// Resolves when the client count drops to zero or shutdown is initiated.
    /// Lets the idle-shutdown monitor re-check promptly instead of waiting
    /// out its current sleep.
    pub async fn clients_changed(&self) {
        self.zero_notify.notified().await;
    }

    pub fn initiate_shutdown(&self) {
        self.shutting_down.store(1, Ordering::Release);
        self.zero_notify.notify_one();
    }
}

impl Default for ActiveClientTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum retained background results per session.
///
/// Retention accepts eviction at extreme volume. Task IDs remain deduplicated
/// within their originating session.
pub const BACKGROUND_RESULTS_CAPACITY: usize = 256;

/// Maximum live entries for one session during recovery. A normal pending
/// queue and one claimed batch are each capped at
/// [`BACKGROUND_RESULTS_CAPACITY`]; requeue may temporarily combine them.
pub const BACKGROUND_RESULTS_MAX_LIVE_PER_SESSION: usize = BACKGROUND_RESULTS_CAPACITY * 2;

/// Number of recently acknowledged task IDs retained independently for each
/// session. Once a session's oldest tombstone is evicted, an exceptionally old
/// duplicate for that session may be accepted again; traffic from other
/// sessions cannot shorten its replay window.
pub const BACKGROUND_RESULT_TOMBSTONE_CAPACITY: usize = 1024;

/// 已退出 subagent 的有界墓碑窗口。subagent 丢弃结果之后仍可能有结果在
/// 途（hook 投递是异步的）；命中的结果被直接丢弃，不会留下永久驻留的分区。
pub const BACKGROUND_AGENT_TOMBSTONE_CAPACITY: usize = 256;

struct BackgroundResultClaim {
    run_id: String,
    task_ids: Vec<String>,
}

#[derive(Default)]
struct SessionBackgroundResults {
    by_task_id: HashMap<String, BackgroundResult>,
    /// All live results, pending and claimed, in completion order.
    task_order: VecDeque<String>,
    /// Ordinary results eligible for the next continuation claim. A claimed
    /// batch is removed from this queue but remains in
    /// `by_task_id` / `task_order`.
    pending_order: VecDeque<String>,
    /// An unacknowledged batch restored after a failed run. Claims always take
    /// this queue before ordinary pending entries, and capacity eviction never
    /// removes it.
    recovery_order: VecDeque<String>,
    /// At most one continuation can own a batch because `RunRegistry` permits
    /// only one active run per session.
    claim: Option<BackgroundResultClaim>,
    consumed: HashSet<String>,
    consumed_order: VecDeque<String>,
}

/// Daemon-owned background-result lifecycle, keyed by session and task ID.
///
/// Entries move from `pending_order` to one claimed batch without leaving the
/// live maps, so snapshots can recover them until the continuation's start
/// message is persisted. A successful ack removes the live entries and records
/// bounded composite-key tombstones; an unacknowledged run requeues its claim.
#[derive(Default)]
struct BackgroundResultInbox {
    by_session: HashMap<String, SessionBackgroundResults>,
    arrival_order: VecDeque<(String, String)>,
    /// subagent 归属的结果，按 `(session_id, agent_id)` 分区、分区内按到达顺序。
    /// root 的 `claim_for_session` / `has_pending_for_session` /
    /// `snapshot_for_session` / `snapshot_all` 从不读取这个 map：agent 结果
    /// 不进入任何 UI 可查询的快照。
    agent_partitions: HashMap<(String, String), Vec<BackgroundResult>>,
    /// 已经丢过结果的 agent（已退出）：迟到结果直接丢弃。
    discarded_agents: HashSet<String>,
    discarded_agent_order: VecDeque<String>,
    /// Sessions whose last run failed final persistence. Automatic
    /// continuations remain blocked until a later explicit run reports a
    /// successful final save.
    continuation_blocked: HashSet<String>,
}

impl BackgroundResultInbox {
    /// Returns `true` only when a new, owned task result was retained.
    fn enqueue(&mut self, result: BackgroundResult) -> bool {
        let Some(session_id) = result
            .session_id
            .as_deref()
            .filter(|session_id| !session_id.is_empty())
            .map(str::to_owned)
        else {
            return false;
        };
        let agent_id = result
            .agent_id
            .clone()
            .filter(|agent_id| !agent_id.is_empty());
        if let Some(agent_id) = agent_id {
            return self.enqueue_agent_background_result(session_id, agent_id, result);
        }
        let task_id = result.task_id.clone();
        let session = self.by_session.entry(session_id.clone()).or_default();
        if session.consumed.contains(&task_id) || session.by_task_id.contains_key(&task_id) {
            return false;
        }

        if session.pending_order.len() >= BACKGROUND_RESULTS_CAPACITY {
            if let Some(evicted_task_id) = session.pending_order.pop_front() {
                session.by_task_id.remove(&evicted_task_id);
                session
                    .task_order
                    .retain(|retained_task_id| retained_task_id != &evicted_task_id);
                self.arrival_order
                    .retain(|(retained_session_id, retained_task_id)| {
                        retained_session_id != &session_id || retained_task_id != &evicted_task_id
                    });
            }
        }

        session.task_order.push_back(task_id.clone());
        session.pending_order.push_back(task_id.clone());
        session.by_task_id.insert(task_id.clone(), result);
        self.arrival_order.push_back((session_id, task_id));
        true
    }

    /// 保留一条 subagent 归属的结果到它自己的 `(session_id, agent_id)` 分区。
    ///
    /// 返回 `true` 仅表示这是一条新保留的结果。已退出 agent 的迟到结果、
    /// 以及重复 task_id 都返回 `false`（不广播）。
    fn enqueue_agent_background_result(
        &mut self,
        session_id: String,
        agent_id: String,
        result: BackgroundResult,
    ) -> bool {
        if self.discarded_agents.contains(&agent_id) {
            return false;
        }
        let task_id = result.task_id.clone();
        let partition = self
            .agent_partitions
            .entry((session_id, agent_id))
            .or_default();
        if partition.iter().any(|retained| retained.task_id == task_id) {
            return false;
        }
        if partition.len() >= BACKGROUND_RESULTS_CAPACITY {
            partition.remove(0);
        }
        partition.push(result);
        true
    }

    /// 认领并移除 `(session_id, agent_id)` 名下的全部待处理结果（最早优先）。
    fn claim_agent_background_results(
        &mut self,
        session_id: &str,
        agent_id: &str,
    ) -> Vec<BackgroundResult> {
        self.agent_partitions
            .remove(&(session_id.to_string(), agent_id.to_string()))
            .unwrap_or_default()
    }

    /// 丢弃 subagent 未消费的结果，并把该 agent 标记为已退出（迟到结果被丢弃）。
    /// 返回被丢弃的结果条数。
    fn discard_agent_background_results(&mut self, session_id: &str, agent_id: &str) -> usize {
        let dropped = self
            .agent_partitions
            .remove(&(session_id.to_string(), agent_id.to_string()))
            .map_or(0, |results| results.len());
        if self.discarded_agents.insert(agent_id.to_string()) {
            self.discarded_agent_order.push_back(agent_id.to_string());
            while self.discarded_agent_order.len() > BACKGROUND_AGENT_TOMBSTONE_CAPACITY {
                if let Some(expired) = self.discarded_agent_order.pop_front() {
                    self.discarded_agents.remove(&expired);
                }
            }
        }
        dropped
    }

    fn snapshot_for_session(&self, session_id: &str) -> Vec<BackgroundResult> {
        let Some(session) = self.by_session.get(session_id) else {
            return Vec::new();
        };
        session
            .task_order
            .iter()
            .filter_map(|task_id| session.by_task_id.get(task_id).cloned())
            .collect()
    }

    /// 全局快照只暴露 root 结果：agent 结果不出现在任何 UI 可查询的快照里。
    fn snapshot_all(&self) -> Vec<BackgroundResult> {
        self.arrival_order
            .iter()
            .filter_map(|(session_id, task_id)| {
                self.by_session
                    .get(session_id)
                    .and_then(|session| session.by_task_id.get(task_id))
                    .cloned()
            })
            .collect()
    }

    fn has_pending_for_session(&self, session_id: &str) -> bool {
        self.by_session.get(session_id).is_some_and(|session| {
            !session.recovery_order.is_empty() || !session.pending_order.is_empty()
        })
    }

    fn continuation_is_blocked(&self, session_id: &str) -> bool {
        self.continuation_blocked.contains(session_id)
    }

    fn block_continuation(&mut self, session_id: &str) {
        self.continuation_blocked.insert(session_id.to_string());
    }

    fn allow_continuation(&mut self, session_id: &str) {
        self.continuation_blocked.remove(session_id);
    }

    fn claim_for_session(&mut self, session_id: &str, run_id: &str) -> Vec<BackgroundResult> {
        let Some(session) = self.by_session.get_mut(session_id) else {
            return Vec::new();
        };
        if session.claim.is_some()
            || (session.recovery_order.is_empty() && session.pending_order.is_empty())
        {
            return Vec::new();
        }
        let recovery_len = session
            .recovery_order
            .len()
            .min(BACKGROUND_RESULTS_CAPACITY);
        let mut task_ids: Vec<String> = session.recovery_order.drain(..recovery_len).collect();
        let remaining = BACKGROUND_RESULTS_CAPACITY - task_ids.len();
        task_ids.extend(
            session
                .pending_order
                .drain(..session.pending_order.len().min(remaining)),
        );
        let results = task_ids
            .iter()
            .filter_map(|task_id| session.by_task_id.get(task_id).cloned())
            .collect();
        session.claim = Some(BackgroundResultClaim {
            run_id: run_id.to_string(),
            task_ids,
        });
        results
    }

    fn ack_claim(&mut self, session_id: &str, run_id: &str) -> bool {
        let task_ids = {
            let Some(session) = self.by_session.get_mut(session_id) else {
                return false;
            };
            let Some(claim) = session.claim.take() else {
                return false;
            };
            if claim.run_id != run_id {
                session.claim = Some(claim);
                return false;
            }
            for task_id in &claim.task_ids {
                session.by_task_id.remove(task_id);
                session
                    .task_order
                    .retain(|retained_task_id| retained_task_id != task_id);
            }
            for task_id in &claim.task_ids {
                if session.consumed.insert(task_id.clone()) {
                    session.consumed_order.push_back(task_id.clone());
                }
            }
            while session.consumed_order.len() > BACKGROUND_RESULT_TOMBSTONE_CAPACITY {
                if let Some(expired) = session.consumed_order.pop_front() {
                    session.consumed.remove(&expired);
                }
            }
            claim.task_ids
        };

        self.arrival_order
            .retain(|(retained_session_id, retained_task_id)| {
                retained_session_id != session_id || !task_ids.contains(retained_task_id)
            });
        true
    }

    fn requeue_claim(&mut self, session_id: &str, run_id: &str) -> bool {
        let Some(session) = self.by_session.get_mut(session_id) else {
            return false;
        };
        let Some(claim) = session.claim.take() else {
            return false;
        };
        if claim.run_id != run_id {
            session.claim = Some(claim);
            return false;
        }
        let mut recovery = VecDeque::from(claim.task_ids);
        recovery.append(&mut session.recovery_order);
        session.recovery_order = recovery;
        true
    }
}

/// Maximum queued user messages per session. `POST /sessions/:id/run` answers
/// `429` beyond this depth so a runaway client cannot balloon memory; the
/// queue itself is intentionally short (typing ahead a few turns).
pub const MESSAGE_QUEUE_MAX_DEPTH: usize = 8;

/// One user message parked while the session's single run slot is busy.
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct QueuedMessage {
    pub message_id: String,
    pub message: String,
    /// Preserved from the submitting request so a queued Plan-mode turn still
    /// runs as Plan mode when the scheduler finally starts it.
    pub plan_mode: bool,
    /// Run id pre-minted at POST /run time so the response can return it
    /// immediately: the client subscribes and filters on this id while the
    /// turn waits in the queue, and the scheduler reuses it verbatim when it
    /// starts the turn. (Previously the response answered `run_id: ""` and
    /// clients were expected to adopt the id from the first event — a
    /// contract the web observer never implemented, freezing its status on
    /// "running" forever.)
    pub run_id: String,
    /// Queue-entry state for clients. `pending` = FIFO waiting for the run
    /// slot; `steering` = marked "send now" and parked for injection into the
    /// ACTIVE run's next round (`steer`); `claimed` entries never appear in
    /// snapshots (already being persisted as a new run's start message).
    /// `QueuedStatus` itself defaults to `Pending` via `#[serde(default)]`
    /// semantics (unit variants implement `Default` through the derive on
    /// `QueuedStatus`), keeping older payloads loadable.
    #[serde(default)]
    pub status: QueuedStatus,
}

/// Lifecycle state of a [`QueuedMessage`] as seen by queue clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedStatus {
    /// FIFO position retained; the scheduler starts it after the active run.
    #[default]
    Pending,
    /// Injected into the active run's next round (`POST .../queue/:mid/send`).
    Steering,
    /// Claimed by a run; the start save is in flight (never in snapshots).
    Claimed,
}

#[derive(Default)]
struct SessionMessageQueue {
    /// FIFO of not-yet-started messages.
    pending: VecDeque<QueuedMessage>,
    /// The single head claimed by the active continuation run. At most one
    /// because `RunRegistry` permits one run per session. Retained (not
    /// removed) until the run's start save succeeds, so a crashed start can
    /// requeue it — mirrors `BackgroundResultClaim`.
    claim: Option<(String, QueuedMessage)>,
    /// Messages marked "send now" via `steer`: parked for injection into the
    /// active run's next LLM round by the run's steer inbox. Order of arrival
    /// is preserved (they are injected together in one note). At turn end
    /// (final save succeeded or not) anything not yet consumed is restored to
    /// the FIFO head by `restore_steered` — the message is never lost, and a
    /// turn that ends early still delivers it as its own full turn.
    steered: VecDeque<QueuedMessage>,
}

/// Per-session FIFO of user messages submitted while a run was active.
///
/// Lifecycle mirrors [`BackgroundResultInbox`]: a claimed head stays visible
/// until the continuation run persists its start save (`ack_claim`); a failed
/// start requeues it ahead of the rest (`requeue_claim`). Unlike background
/// results there is no dedup/tombstone layer — messages are unique by id.
#[derive(Default)]
struct MessageInbox {
    by_session: HashMap<String, SessionMessageQueue>,
}

/// Error returned by [`MessageInbox::enqueue`] when the session's queue is at
/// [`MESSAGE_QUEUE_MAX_DEPTH`].
#[derive(Debug)]
pub struct MessageQueueFull;

impl MessageInbox {
    /// Park `message` behind the active run. `run_id` is the id the
    /// submitting POST /run already returned to its client (automation
    /// callers reserve it up front so their watcher can filter on it);
    /// `None` mints a fresh UUID. The scheduler starts the turn under this
    /// exact id — see [`MessageInbox::head_run_id`].
    fn enqueue(
        &mut self,
        session_id: &str,
        message: String,
        plan_mode: bool,
        run_id: Option<String>,
    ) -> Result<QueuedMessage, MessageQueueFull> {
        let session = self.by_session.entry(session_id.to_string()).or_default();
        if session.pending.len() >= MESSAGE_QUEUE_MAX_DEPTH {
            return Err(MessageQueueFull);
        }
        let queued = QueuedMessage {
            message_id: uuid::Uuid::new_v4().to_string(),
            message,
            plan_mode,
            run_id: run_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            status: QueuedStatus::Pending,
        };
        session.pending.push_back(queued.clone());
        Ok(queued)
    }

    fn snapshot_for_session(&self, session_id: &str) -> Vec<QueuedMessage> {
        let Some(session) = self.by_session.get(session_id) else {
            return Vec::new();
        };
        // Pending first (FIFO order), then steering entries — both remain
        // client-visible so a steered message can be tracked until the run
        // consumes or restores it. Claimed heads are excluded (already being
        // persisted as a run's start message).
        session
            .pending
            .iter()
            .chain(session.steered.iter())
            .cloned()
            .collect()
    }

    fn depth(&self, session_id: &str) -> usize {
        self.by_session
            .get(session_id)
            .map_or(0, |session| session.pending.len())
    }

    /// Peek the run id of the queue head WITHOUT claiming it, so the
    /// scheduler can claim the run slot under the same id the enqueueing
    /// POST /run already handed the client.
    fn head_run_id(&self, session_id: &str) -> Option<String> {
        self.by_session
            .get(session_id)?
            .pending
            .front()
            .map(|queued| queued.run_id.clone())
    }

    /// Move the head message into an exclusive claim by `run_id`.
    fn claim_head(&mut self, session_id: &str, run_id: &str) -> Option<QueuedMessage> {
        let session = self.by_session.get_mut(session_id)?;
        if session.claim.is_some() {
            return None;
        }
        let head = session.pending.pop_front()?;
        session.claim = Some((run_id.to_string(), head.clone()));
        Some(head)
    }

    /// Drop the claim after the run's start save succeeded. The message is
    /// now durable session history.
    fn ack_claim(&mut self, session_id: &str, run_id: &str) -> bool {
        let Some(session) = self.by_session.get_mut(session_id) else {
            return false;
        };
        match session.claim.take() {
            Some((claim_run_id, _)) if claim_run_id == run_id => true,
            other => {
                session.claim = other;
                false
            }
        }
    }

    /// Restore a failed run's claim to the queue head.
    fn requeue_claim(&mut self, session_id: &str, run_id: &str) -> bool {
        let Some(session) = self.by_session.get_mut(session_id) else {
            return false;
        };
        match session.claim.take() {
            Some((claim_run_id, message)) if claim_run_id == run_id => {
                session.pending.push_front(message);
                true
            }
            other => {
                session.claim = other;
                false
            }
        }
    }

    /// Remove one still-pending message (user retracting a queued turn).
    /// Claimed heads cannot be removed — their run may already be saving.
    fn remove(&mut self, session_id: &str, message_id: &str) -> bool {
        let Some(session) = self.by_session.get_mut(session_id) else {
            return false;
        };
        let before = session.pending.len();
        session.pending.retain(|m| m.message_id != message_id);
        before != session.pending.len()
    }

    /// Drop every queued message for the session (pending + steered). Returns
    /// how many. "Drop everything" wins over a mid-injection steer: the user
    /// asked for an empty queue.
    fn clear(&mut self, session_id: &str) -> usize {
        self.by_session
            .get_mut(session_id)
            .map(|session| {
                let n = session.pending.len() + session.steered.len();
                session.pending.clear();
                session.steered.clear();
                n
            })
            .unwrap_or(0)
    }

    /// Mark a still-pending message "send now": it moves from the FIFO into a
    /// steered buffer that the active run's round-boundary inbox drains and
    /// injects into the conversation as a user message. The message stays
    /// queued (snapshot-visible, `status: "steering"`) until the run actually
    /// consumes it, so a client can keep tracking it; if the run ends first,
    /// [`MessageInbox::restore_steered`] puts it back at the FIFO head.
    ///
    /// Returns the moved message, or `None` when the id is unknown, already
    /// claimed, or already steered.
    fn steer(&mut self, session_id: &str, message_id: &str) -> Option<QueuedMessage> {
        let session = self.by_session.get_mut(session_id)?;
        let position = session
            .pending
            .iter()
            .position(|m| m.message_id == message_id)?;
        // Claimed heads are never in `pending`; a second steer of the same
        // message finds nothing in `pending` (it lives in `steered`) and the
        // guard below is belt-and-braces against re-entry.
        let mut message = session.pending.remove(position)?;
        if session.steered.iter().any(|m| m.message_id == message_id) {
            session.pending.insert(position, message);
            return None;
        }
        message.status = QueuedStatus::Steering;
        session.steered.push_back(message.clone());
        Some(message)
    }

    /// Take all steered messages for the round-boundary inbox to inject.
    /// Empties the buffer (consumed by the active run); called only from the
    /// inbox drain, which the loop runs at most once per round.
    fn take_steered(&mut self, session_id: &str) -> Vec<QueuedMessage> {
        self.by_session
            .get_mut(session_id)
            .map(|session| session.steered.drain(..).collect())
            .unwrap_or_default()
    }

    /// Move every still-steered message back to the FIFO head, in arrival
    /// order, and mark them `pending` again. Called when the active run ends
    /// (after its final save) — steered-but-unconsumed messages must not be
    /// lost; they simply run as their own full turns next. Restoring to the
    /// head (not the tail) keeps "send now" ahead of never-steered messages.
    fn restore_steered(&mut self, session_id: &str) -> Vec<QueuedMessage> {
        let Some(session) = self.by_session.get_mut(session_id) else {
            return Vec::new();
        };
        let mut restored = Vec::new();
        while let Some(mut message) = session.steered.pop_front() {
            message.status = QueuedStatus::Pending;
            session.pending.push_front(message.clone());
            restored.push(message);
        }
        restored
    }
}

/// Per-session permission rules.
struct SessionRules {
    approved: HashSet<String>,
}

/// A project's checkpoint handle pair (manager + store), cached per project
/// root in [`DaemonState::project_checkpoints`].
type ProjectCheckpointHandles = (Arc<CheckpointManager>, Arc<CheckpointStore>);

/// MCP startup-ready 门闸：`AtomicBool` 就绪标志 + `Notify` 唤醒器。
///
/// 为什么不用裸 `Arc<Notify>`：`notify_waiters()` 只唤醒已注册的等待者且
/// 不存储 permit，"就绪先于等待"的交错会让等待者永久阻塞（前手实现正是
/// 因此挂起）。组合方案中 `wait_ready()` 先原子读标志——已就绪立即返回；
/// 未就绪才 await `Notify`，且 `mark_ready` 保证"先置标志、再唤醒"，被
/// 唤醒的等待者循环复查标志兜底，任意交错顺序下均能推进。
pub(crate) struct StartupGate {
    ready: std::sync::atomic::AtomicBool,
    waker: tokio::sync::Notify,
}

impl StartupGate {
    fn new() -> Self {
        Self {
            ready: std::sync::atomic::AtomicBool::new(false),
            waker: tokio::sync::Notify::new(),
        }
    }

    /// 置就绪并唤醒所有当前/后续等待者。多次调用幂等。
    fn mark_ready(&self) {
        self.ready.store(true, std::sync::atomic::Ordering::SeqCst);
        // 先置标志再唤醒：保证任何看到标志未置位的等待者在进入 await
        // 前后都能被这次（或下一次）notify_waiters 覆盖——即使本调用
        // 发生在等待者注册之前，标志位也会让它的循环复查直接通过。
        self.waker.notify_waiters();
    }

    /// 等待就绪；已就绪时立即返回（O(1)，不进异步等待）。
    pub(crate) async fn wait_ready(&self) {
        // I1 fix：**先构造 `notified()` future 再查标志**。`notified()` 在构造
        // 时捕获 notify 计数；若先查标志（false）再构造，另一核上的
        // `mark_ready`（store + notify_waiters，不存 permit）可能完整发生在
        // 这两步之间——此后等待者才注册并永久睡眠，循环复查也救不了"从未
        // 被唤醒"。构造先于标志检查则不存在该窗口：查到 false 时 store 必
        // 在其后，notify 计数必增，已构造的 future 立即完成。
        loop {
            let fut = self.waker.notified();
            if self.is_ready() {
                return;
            }
            fut.await;
        }
    }

    fn is_ready(&self) -> bool {
        self.ready.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRules {
    fn new() -> Self {
        Self {
            approved: HashSet::new(),
        }
    }
}

/// Shared state for all daemon HTTP handlers.
pub struct DaemonState {
    pub app_state: AppState,
    /// Live, runtime-mutable settings handle. Seeded from `app_state.settings`
    /// at startup, then updated in place by the `/model` switch endpoint.
    /// Per-request handlers (e.g. `chat_stream`) read a fresh clone from here
    /// so a model switch takes effect on the next turn without a daemon
    /// restart. The startup-only derived resources below (tool registry,
    /// checkpoint store, etc.) keep reading the frozen `app_state.settings`
    /// snapshot since they don't depend on the active model identity.
    pub settings_handle: crate::config::watcher::SettingsHandle,
    /// Shared pooled HTTP clients for LLM API calls. Built once at startup
    /// from `app_state.settings` so the reqwest keep-alive pool + TLS session
    /// cache are reused across every per-request `ApiClient` - avoids a fresh
    /// TCP + TLS handshake on each chat turn. Model identity (name/base_url/
    /// api_key/provider) is resolved per request from [`Self::settings_handle`],
    /// so only the connect/read timeouts baked in here are fixed for the
    /// daemon lifetime.
    pub http_client: Arc<reqwest::Client>,
    pub http_client_stream: Arc<reqwest::Client>,
    /// Lazy merged model catalogs shared by listing, switching, and session
    /// override resolution.
    pub catalog: crate::daemon::catalog::ModelCatalogService,
    pub tool_registry: Arc<ToolRegistry>,
    pub tool_executor: ToolExecutor,
    pub checkpoint_manager: Arc<CheckpointManager>,
    pub checkpoint_store: Arc<CheckpointStore>,
    /// Per-session static Work-Graph runtimes shared by daemon tool calls.
    pub work_graph_runtime_store: Arc<crate::exec_session::ExecutionSessionRuntimeStore>,
    pub task_manager: Arc<TaskManagementTool>,
    pub todo_state: Arc<RwLock<TodoState>>,
    pub task_router: Arc<crate::tasks::TaskRouter>,
    pub todo_router: Arc<crate::tasks::TodoRouter>,
    pub skill_loader: Arc<SkillLoaderHandle>,
    pub background_manager: Arc<BackgroundManager>,
    /// Session-scoped, task-ID-deduplicated background result inbox. Fed by
    /// the tool-layer manager hook and retained before any SSE notification.
    background_result_inbox: Arc<RwLock<BackgroundResultInbox>>,
    /// Session-scoped FIFO of user messages submitted while the single run
    /// slot was busy. Drained by the continuation scheduler after a run
    /// finishes (and after pending background results / ready task groups).
    message_inbox: Arc<RwLock<MessageInbox>>,
    /// Scheduler mailbox. Result-ready and run-finished notifications share
    /// one consumer so their relative ordering cannot strand a busy session's
    /// pending inbox entries.
    background_scheduler_tx:
        tokio::sync::mpsc::UnboundedSender<crate::daemon::run_loop::BackgroundSchedulerEvent>,
    background_scheduler_rx: std::sync::Mutex<
        Option<
            tokio::sync::mpsc::UnboundedReceiver<crate::daemon::run_loop::BackgroundSchedulerEvent>,
        >,
    >,
    background_scheduler_started: std::sync::atomic::AtomicBool,
    pub team_manager: Option<Arc<TeamManager>>,
    pub session_manager: MemorySessionManager,
    /// Shared MemoryManager backing the `memory_add` tool and AutoDream (D1).
    pub memory_manager: Arc<crate::context::MemoryManager>,
    /// Hook manager for lifecycle events (PreToolUse/PostToolUse/UserPromptSubmit).
    /// Used by run_session_turn to fire UserPromptSubmit hooks and collect
    /// injection fragments for the prompt reminder + inspector TurnContext.
    pub hook_manager: Arc<HookManager>,
    /// Long-lived external MCP sessions and their status.
    pub mcp_manager: Arc<crate::mcp::McpManager>,
    sessions: Arc<RwLock<std::collections::HashMap<String, SessionRules>>>,
    /// Subagent progress store, scoped by session_id → node_id.
    pub subagent_progress:
        Arc<RwLock<HashMap<String, HashMap<String, crate::progress::SubagentProgress>>>>,
    /// Last poll timestamp per session, used for TTL-based eviction.
    pub subagent_poll_times: Arc<RwLock<HashMap<String, Instant>>>,
    /// Exclusive owner of agent spawning, concurrency, and lifecycle. Scoped
    /// agent APIs read through it; identity is never taken from request JSON.
    pub coordinator: Arc<crate::agent::AgentCoordinator>,
    /// Viewer-bound capability service for trusted UI navigation.
    pub capability_service: Arc<crate::agent::capability::CapabilityService>,
    /// Viewer bearer-token digests: HMAC-SHA256(daemon_viewer_secret, token)
    /// -> ViewerId. The raw token is never stored.
    viewer_tokens: Arc<RwLock<HashMap<String, crate::agent::capability::ViewerId>>>,
    /// Root execution context per session, created via `ensure_root`.
    root_contexts: Arc<RwLock<HashMap<String, crate::agent::AgentExecutionContext>>>,
    /// Shared `Mailbox` instances, keyed by inbox path. The daemon-side
    /// child-messaging handlers (`send_child_message` / `remove_child_message`)
    /// MUST take their `Mailbox` from here: `Mailbox`'s lock is per-instance,
    /// so two ad-hoc `Mailbox::new(path)` instances on the same inbox path
    /// would race on the tmp-file rewrite and lose messages. See
    /// [`Self::shared_mailbox`].
    ///
    /// Out of scope by design: the subagent loop's own `MailboxInbox` (which
    /// constructs its own `Mailbox` per agent). That pre-existing cross-instance
    /// race is NOT addressed here; this map only serializes daemon-side
    /// send/remove against each other.
    mailboxes: tokio::sync::Mutex<HashMap<PathBuf, Arc<crate::teams::mailbox::Mailbox>>>,
    /// Session → bound worktree path (project v1: project → worktree → session,
    /// N:1). Sessions without an entry run in the main working_dir.
    pub session_workdirs: SessionWorkdirs,
    /// Multi-project registry. The daemon `working_dir` is the implicit main
    /// project; registered projects are arbitrary directories (git optional)
    /// persisted at `~/.wgenty-code/projects.json`.
    pub projects: crate::daemon::projects::ProjectRegistry,
    /// Per-project memory routing (`memory_add` tool, memory HTTP handlers,
    /// AutoDream fan-out). `memory_manager` above remains the main project's
    /// manager.
    pub memory_router: Arc<crate::daemon::memory_router::MemoryRouter>,
    /// Per-project session managers (lazy). The main project's manager is
    /// `session_manager`; each registered project gets one cached instance.
    /// tokio RwLock: get-or-create runs `load_index` (async I/O).
    project_session_managers: Arc<RwLock<HashMap<PathBuf, MemorySessionManager>>>,
    /// Per-project checkpoint handles (lazy). The main project uses the tool
    /// registry's `checkpoint_manager`/`checkpoint_store`; each registered
    /// project gets a store under `<project>/.wgenty-code/checkpoints/`.
    /// std RwLock: construction is pure path joins (no I/O), never held
    /// across `.await`.
    project_checkpoints: Arc<std::sync::RwLock<HashMap<PathBuf, ProjectCheckpointHandles>>>,
    /// Secret used to digest viewer bearer tokens.
    daemon_viewer_secret: [u8; 32],
    /// Shared subagent policy-Ask bridge (TUI/daemon drains pending approvals).
    pub permission_bridge: Arc<PermissionBridge>,
    /// Shared ask_user_question bridge (server-side loop blocks until a client
    /// resolves the prompt via POST /interactions/:id/resolve).
    pub interaction_bridge: Arc<crate::daemon::interaction_bridge::InteractionBridge>,
    /// Persistent Needs you inbox (change `needs-you-core`): every pending
    /// question / approval, survives restarts, readable via GET /needs-you.
    pub needs_you_store: Arc<crate::daemon::needs_you::NeedsYouStore>,
    /// Process-local approvals for Propose asks (change
    /// `unattended-permission-profile`). Shared by root + subagent ports
    /// like `tool_executor.session_rules`; never persisted, cleared on
    /// restart (design D2/D6).
    pub propose_cache: Arc<crate::permissions::ProposeApprovalCache>,
    /// Per-project permission modes (root + effective). Each project (by
    /// canonical working dir) owns an independent entry; defaults to Normal.
    pub permission_modes: PermissionModeStore,
    /// Shared sandbox effective mode lock (includes Plan). Read by
    /// `root_context` when building the trusted `ToolContext`.
    pub effective_mode: Arc<std::sync::RwLock<crate::sandbox::EffectiveMode>>,
    /// Shared read connection to the global subagent transcript store, used by
    /// the SSE trace endpoint for cold-start replay. `None` when the store
    /// failed to open at startup (SSE then streams live-only). See design D5.
    pub transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    /// Broadcast hub for daemon-run session events (`SessionEvent` envelope).
    /// One hub per daemon; events carry session_id/run_id for filtering.
    pub session_event_hub: crate::daemon::run_loop::SessionEventHub,
    /// Daemon-owned `! <command>` bang shell state (per-session cwd /
    /// generation / running procs). Owns its own sandboxed
    /// `CommandSessionManager`; holds no back-reference to `self`.
    pub shell: Arc<crate::daemon::shell::SessionShellManager>,
    /// Current bearer token as seen by in-handler auth (the WebSocket push
    /// endpoint authenticates from a query param because browser WebSocket
    /// APIs cannot set headers; design §3.1). Empty until `set_api_token`
    /// runs at startup — the ws handler rejects ALL credentials while empty
    /// so the uninitialized window cannot be bypassed with an empty token.
    /// RwLock so a future in-process rotation can close live ws connections
    /// with code 4001 (pump tick guard).
    api_token: std::sync::RwLock<String>,
    /// Port the HTTP listener actually bound to (design §2). Set once after
    /// `TcpListener::bind` succeeds in `run()`; read by the bootstrap
    /// endpoint's same-origin predicate to build the allowed host:port set
    /// (`127.0.0.1:<port>` / `localhost:<port>`). `None` until set — the
    /// bootstrap endpoint fail-closes while unset. Same RwLock shape as
    /// `api_token` for consistency.
    /// `(port, lan_exposed)` of the bound listener (`None` until
    /// [`DaemonState::set_bind`]). `lan_exposed` marks a non-loopback bind
    /// (`--host 0.0.0.0`), which widens the web-UI bootstrap same-origin
    /// allowlist to private-IP hosts.
    bind: std::sync::RwLock<Option<(u16, bool)>>,

    /// Lazily-built slash-command router for workflow invocations
    /// (`/comet …`) on the server-side run path. Populated on the first
    /// `/`-prefixed run request; disk discovery runs once.
    workflow_router: std::sync::OnceLock<std::sync::Arc<crate::runtime::command::CommandRouter>>,
    /// Broadcast hub for daemon-wide (cross-project) global events
    /// (`GlobalEvent` envelope). Independent from `session_event_hub` so
    /// high-frequency session deltas can't starve global events (design §3.1).
    pub global_event_hub: crate::daemon::global_events::GlobalEventHub,
    /// Global event sequence counter, monotonic across the daemon process
    /// (starts at 1 on each start; not resumable after a restart). Kept
    /// separate from `session_seq_counters` — global events live in their own
    /// seq space.
    pub global_seq_counter: Arc<AtomicU64>,
    /// One active server-side run per session (claim registry). Enforces the
    /// 409 on `POST /sessions/:id/run` and the update_session run lock.
    pub session_runs: crate::daemon::run_loop::RunRegistry,
    /// Persisted automation definitions (`<config>/automations.json`). Shared
    /// so every read-modify-write goes through one in-process lock; tests may
    /// point it at a tempdir-backed store.
    pub automation_store: Arc<crate::daemon::automations::store::AutomationStore>,
    /// Append-only automation run history (`<config>/automations/runs.jsonl`).
    /// Readers take the latest line per `run_id`, so a run's `running` row is
    /// superseded by its terminal row without rewriting the file.
    pub automation_runs: Arc<crate::daemon::automations::store::RunLog>,
    /// IM connector runtime manager. Constructed here but **never spawned**:
    /// `bind_state` + `reconcile` are called by the production startup point
    /// (`start_connectors`); tests that build a `DaemonState` stay inert.
    pub connectors: Arc<crate::daemon::connectors::ConnectorManager>,
    /// Process-local claim for the single active production scheduler loop.
    automation_scheduler_started: Arc<AtomicBool>,
    /// Per-session event sequence counters. `SessionEvent.seq` must be
    /// monotonic per session across runs (client reconnect dedup/resume
    /// contract), so the counter outlives any single run's `DaemonEventSink`.
    /// std RwLock: critical sections are single HashMap ops, never held across
    /// `.await` (same rationale as `SessionWorkdirs`).
    session_seq_counters: Arc<std::sync::RwLock<HashMap<String, Arc<AtomicU64>>>>,
    /// Per-session replay buffers (fixed-capacity ring, see
    /// `run_loop::SessionEventBuffer`). Lazily created alongside the seq
    /// counter; std RwLock for the same single-HashMap-op rationale.
    session_buffers: Arc<
        std::sync::RwLock<
            HashMap<String, Arc<std::sync::RwLock<crate::daemon::run_loop::SessionEventBuffer>>>,
        >,
    >,
    /// Serializes `PUT /sessions/:id` (load → `expected_version` check →
    /// save) so concurrent writers can't interleave the check-and-set: two
    /// racing PUTs with the same `expected_version` must yield exactly one
    /// success and one 409, never two "successful" writes at the same
    /// version. A single global lock is enough — session saves are small,
    /// infrequent disk writes on a loopback daemon.
    pub session_update_lock: Arc<tokio::sync::Mutex<()>>,
    /// Tracks connected thin clients and triggers graceful shutdown
    /// when the last client disconnects.
    pub active_clients: Arc<ActiveClientTracker>,
    /// Signalled by `POST /api/v1/shutdown` (`wgenty-code daemon stop`) to
    /// request a graceful shutdown; the server's shutdown future listens on
    /// this alongside Ctrl-C and the thin-client idle timeout.
    pub shutdown_notify: Arc<tokio::sync::Notify>,
    /// 串行化所有 MCP 热重载入口（watcher 派发、HTTP /mcp/reload）。
    pub mcp_reload_mutex: Arc<tokio::sync::Mutex<()>>,
    /// 启动后台 MCP 连接完成的信号（startup-ready gate）。
    ///
    /// 防的是 Task 4 审查发现的启动竞态：`connect_configured_tools` 完成
    /// 时会无条件覆写 `last_effective_configs` 快照；若启动后台连接任务
    /// 与 reload 并发执行，reload 已推进的快照会被覆写、server 也会被
    /// 重复 spawn。`spawn_mcp_startup_connect`（生产启动点在 Arc 构造后
    /// 调用）spawn 的后台连接任务在 `connect_configured_tools` 完成后调
    /// 用 `mark_ready()`；`reload_mcp` 拿互斥锁后、调用
    /// `mcp_manager.reload` 前等待它。
    ///
    /// 时序安全性（为什么不是裸 `Arc<Notify>`）：`Notify::notify_waiters()`
    /// 只唤醒**当前已注册**的等待者、不存储 permit。若连接完成发生在
    /// `notified().await` 之前（就绪先于等待），裸 Notify 的等待者会永久
    /// 阻塞。因此门闸 = `AtomicBool` 就绪标志 + `Notify` 唤醒器的组合：
    /// `wait_ready()` 先原子读标志（覆写/重排可见性由 SeqCst 保证），
    /// 已就绪立即返回；未就绪才 `notified().await`，且 `notified()` 的
    /// 构造先于标志检查（I1 fix——消除"store+notify 完整落入查标志与注
    /// 册之间"的丢失唤醒窗口），闭环覆盖所有交错顺序。
    pub(crate) mcp_startup_ready: Arc<StartupGate>,
    task_session_state: Arc<std::sync::RwLock<Option<std::sync::Weak<DaemonState>>>>,
}

impl DaemonState {
    /// Shared management boundary for REST and trusted in-process callers.
    pub fn automation_service(
        self: &Arc<Self>,
    ) -> crate::daemon::automations::handlers::AutomationService {
        crate::daemon::automations::handlers::AutomationService::new(self.clone())
    }

    /// Record the startup-generated bearer token for in-handler auth
    /// (WebSocket query-token path). Called once after `generate_api_token`.
    pub fn set_api_token(&self, token: String) {
        *self.api_token.write().expect("api token lock poisoned") = token;
    }

    /// Current bearer token (empty until [`DaemonState::set_api_token`]).
    pub fn current_api_token(&self) -> String {
        self.api_token
            .read()
            .expect("api token lock poisoned")
            .clone()
    }

    /// Record `(port, lan_exposed)` of the listener. Called once after
    /// `TcpListener::bind` succeeds in `run()` (near `set_api_token`).
    pub fn set_bind(&self, port: u16, lan_exposed: bool) {
        *self.bind.write().expect("bind lock poisoned") = Some((port, lan_exposed));
    }

    /// `(port, lan_exposed)` the listener bound to (`None` until
    /// [`DaemonState::set_bind`]).
    pub fn current_bind(&self) -> Option<(u16, bool)> {
        *self.bind.read().expect("bind lock poisoned")
    }

    /// The workflow slash-command router (`/comet …`), built on first use
    /// from the project root's workflow.yaml / external skill registry —
    /// the same discovery the TUI performs at startup. Only the comet
    /// workflow is registered; built-ins stay client-side (web/TUI intercept
    /// them before the message reaches the daemon).
    ///
    /// Performs synchronous disk I/O on the first call — wrap in
    /// `tokio::task::block_in_place` from async handlers.
    pub fn workflow_router(&self) -> std::sync::Arc<crate::runtime::command::CommandRouter> {
        self.workflow_router
            .get_or_init(|| {
                let root = self.app_state.settings.storage.working_dir.clone();
                let mut router = crate::runtime::command::CommandRouter::new(Vec::new());
                let entries = crate::runtime::command::discover_workflow_entry_commands(&root);
                if !entries.is_empty() {
                    router.register_workflow("comet", &entries);
                }
                std::sync::Arc::new(router)
            })
            .clone()
    }

    /// Shared per-inbox-path `Mailbox` (get-or-insert). `Mailbox` only
    /// serializes operations on the SAME instance, so the daemon's
    /// send/remove handlers must funnel through this single instance per
    /// inbox path — otherwise two concurrent DELETEs (or a DELETE racing a
    /// POST) would each rewrite the inbox from their own `Mailbox` and
    /// lose each other's writes.
    ///
    /// The returned `Arc<Mailbox>` is cached for the daemon's lifetime;
    /// inbox files are per-agent and never re-pointed, so eviction is
    /// unnecessary.
    pub async fn shared_mailbox(&self, path: PathBuf) -> Arc<crate::teams::mailbox::Mailbox> {
        let mut map = self.mailboxes.lock().await;
        map.entry(path.clone())
            .or_insert_with(|| Arc::new(crate::teams::mailbox::Mailbox::new(path.clone())))
            .clone()
    }

    /// Rescan the skill directories now and swap the shared snapshot.
    /// Called by `POST /api/v1/skills/reload` (TUI `/skills`, web refresh
    /// button). Synchronous disk I/O — wrap in `block_in_place` from async
    /// handlers. Returns the fresh snapshot and its skill count.
    pub fn reload_skills(&self) -> (std::sync::Arc<crate::knowledge::loader::SkillLoader>, usize) {
        self.skill_loader.reload()
    }

    pub async fn new(app_state: AppState) -> Self {
        let task_manager = Arc::new(TaskManagementTool::new());
        let todo_state = Arc::new(RwLock::new(TodoState::default()));
        let policy = ToolPermissionPolicy::from_settings(&app_state.settings);

        // Initialize background manager (shares OS sandbox with shell tools)
        let bg_sandbox = Arc::new(crate::sandbox::SandboxManager::new());
        let bg_manager = Arc::new(
            BackgroundManager::new()
                .with_sandbox(bg_sandbox)
                .with_rtk(app_state.settings.integrations.rtk.clone())
                .with_rtk_recall(app_state.settings.storage.working_dir.clone()),
        );

        // Session inbox + global event bus handles. The tool-layer manager
        // hook diverts completed results here instead of its internal drain
        // queue, which remains the CLI path. Only owned, newly inserted
        // results are published.
        let background_result_inbox = Arc::new(RwLock::new(BackgroundResultInbox::default()));
        let global_event_hub = crate::daemon::global_events::new_global_event_hub();
        let global_seq_counter = Arc::new(AtomicU64::new(1));
        let (background_scheduler_tx, background_scheduler_rx) =
            tokio::sync::mpsc::unbounded_channel();
        {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BackgroundResult>();
            bg_manager.set_result_hook(move |result| {
                // The receiver lives for the daemon's lifetime; a failed send
                // means the state is shutting down and the result is safe to drop.
                let _ = tx.send(result);
            });
            let inbox = background_result_inbox.clone();
            let hub = global_event_hub.clone();
            let seq = global_seq_counter.clone();
            let scheduler = background_scheduler_tx.clone();
            tokio::spawn(async move {
                // Single consumer: completion order is preserved in the inbox.
                while let Some(result) = rx.recv().await {
                    let session_id = result.session_id.clone();
                    // 只有 root 结果才唤醒 continuation 调度；subagent 结果由该
                    // subagent 自己的 loop 认领，不得触发主 agent 的 turn。
                    if retain_and_broadcast_background_result(&inbox, &hub, &seq, result).await
                        == Some(ResultRoute::Root)
                    {
                        if let Some(session_id) = session_id {
                            let _ = scheduler.send(
                                crate::daemon::run_loop::BackgroundSchedulerEvent::ResultReady {
                                    session_id,
                                },
                            );
                        }
                    }
                }
            });
        }

        // daemon → subagent loop 的 background 结果来源（`TaskTool` 持有并透传）。
        let agent_background_results: Arc<dyn crate::teams::AgentBackgroundResults> =
            Arc::new(DaemonAgentBackgroundResults {
                inbox: background_result_inbox.clone(),
                background_manager: bg_manager.clone(),
            });

        // Load team manager if .team/config.json exists
        let team_manager = {
            let root = &app_state.settings.storage.working_dir;
            TeamManager::load(root).map(Arc::new)
        };
        crate::utils::startup_timing::mark("daemon state: team manager loaded");

        // Initialize skill loader (needed before registry so TaskTool can use it).
        let skill_loader = {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
            // Same canonical roots as SkillRootResolver (project-wgenty >>
            // project-claude >> user-wgenty >> user-claude, read-only compat).
            // load_from_dirs appends "skills" to each base dir, so pass the
            // parent of each skills_root. Unlike the old startup-only scan,
            // the handle can rescan on demand (TTL + explicit reload) so
            // newly installed skills appear without a daemon restart.
            let base_dirs = crate::knowledge::SkillRootResolver::roots_with(
                &home,
                &app_state.settings.storage.working_dir,
            )
            .iter()
            .map(|r| {
                r.skills_root
                    .parent()
                    .unwrap_or(&r.skills_root)
                    .to_path_buf()
            })
            .collect::<Vec<_>>();
            Arc::new(SkillLoaderHandle::load_from_dirs(&base_dirs))
        };
        crate::utils::startup_timing::mark("daemon state: skill loader ready");

        let progress_store: Arc<
            RwLock<HashMap<String, HashMap<String, crate::progress::SubagentProgress>>>,
        > = Arc::new(RwLock::new(HashMap::new()));

        let mcp_manager = Arc::new(crate::mcp::McpManager::new());
        // MCP startup-ready 门闸在 `new()` 内创建一次：`Self.mcp_startup_ready`
        // 字段直接持有该实例（C1 fix——绝不二次构造）；后台连接任务
        // `spawn_mcp_startup_connect` 经 `Arc::clone` 拿到同一实例，连接完成
        // 后由任务闭包置就绪。
        let startup_ready_gate = Arc::new(StartupGate::new());

        // Single shared coordinator owning all agent spawning, concurrency,
        // and lifecycle for this daemon. Derived from trusted subagent
        // settings; identity is never taken from model JSON. Constructed
        // outside the registry's Arc::new_cyclic so DaemonState can hold it.
        let registry = Arc::new(crate::org_graph::NodeRegistry::builtin(
            &app_state.settings.agent.subagent,
        ));
        let coordinator = Arc::new(
            crate::agent::AgentCoordinator::new(
                app_state.settings.agent.subagent.max_concurrent,
                app_state.settings.agent.subagent.max_depth,
            )
            .with_node_registry(registry),
        );

        // Restart recovery: non-terminal scopes from a previous daemon run
        // cannot be resumed (their task handles and cancellation tokens died
        // with the old process), so sweep them to `Cancelled` before any
        // route can observe them. The store is per-boot in-memory today, so
        // this normally reports zero; it is kept as the wired safety net the
        // strict-isolation design (Task 15/16) specified for "constructor
        // done, routes not yet accepting requests".
        match coordinator.recover_non_terminal_scopes().await {
            Ok(report) if report.cancelled_scopes > 0 => tracing::info!(
                cancelled_scopes = report.cancelled_scopes,
                "recovered non-terminal agent scopes after daemon restart"
            ),
            Ok(_) => {}
            Err(error) => tracing::warn!(
                error = %error,
                "failed to recover non-terminal agent scopes after daemon restart"
            ),
        }

        // Viewer-bound capability service + viewer-token secret. The secret is
        // random per daemon start; viewer tokens do not survive restart.
        let daemon_viewer_secret = {
            use rand::RngCore;
            let mut bytes = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut bytes);
            bytes
        };
        let capability_service = Arc::new(crate::agent::capability::CapabilityService::new(
            daemon_viewer_secret,
        ));

        // Reserved built-in tool names (extracted from the real registry after
        // construction below) so MCP external tools can avoid name collisions.
        // The MCP connection itself is deferred to a background task so it never
        // blocks the first rendered frame.

        let approval_timeout = app_state.settings.agent.subagent.approval_timeout_secs;
        // Needs you inbox (change `needs-you-core`): persisted under the
        // injected config dir so tests never touch the real ~/.wgenty-code.
        // A load failure only costs the restored backlog; startup continues.
        let needs_you_store = Arc::new(crate::daemon::needs_you::NeedsYouStore::new(
            app_state
                .paths
                .config_dir
                .join(crate::daemon::needs_you::NEEDS_YOU_FILE),
        ));
        needs_you_store.with_event_bus(crate::daemon::needs_you::NeedsYouEventBus::new(
            global_event_hub.clone(),
            global_seq_counter.clone(),
        ));
        if let Err(e) = needs_you_store.load() {
            tracing::warn!(error = %e, "Failed to load Needs you inbox; starting empty");
        }
        let needs_you_sink: crate::teams::needs_you_sink::SharedNeedsYouSink =
            needs_you_store.clone();
        let permission_bridge = Arc::new(
            PermissionBridge::with_timeout_secs(approval_timeout).with_sink(needs_you_sink.clone()),
        );
        let interaction_bridge = Arc::new(
            crate::daemon::interaction_bridge::InteractionBridge::new().with_sink(needs_you_sink),
        );
        let shared_session_rules = Arc::new(RwLock::new(HashSet::<String>::new()));
        // Process-local Propose approvals (change `unattended-permission-
        // profile`, design D2): hoisted into a binding so the root port, the
        // resolve handler and TaskTool/subagent wiring (Task 4/5) all share
        // the ONE instance, the same pattern as `shared_session_rules`.
        let propose_cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        let root_mode = Arc::new(std::sync::RwLock::new(RootPermissionMode::Normal));
        let effective_mode = Arc::new(std::sync::RwLock::new(
            crate::sandbox::EffectiveMode::Normal,
        ));
        // TaskTool is built inside Arc::new_cyclic, before the per-session
        // Work-Graph store exists. Keep a late-bound handle so it can bind a
        // RootCause child before the child future is spawned.
        let root_cause_runtime_handle = crate::exec_session::root_cause_runtime_handle();
        let permission_modes = {
            // Persist per-project modes to the user config dir so they survive
            // daemon restarts (previously memory-only: every restart silently
            // reset to Normal, surfacing as "mode didn't stick" in the web UI).
            // Path comes from the injected AppPaths (Task 2: hermetic isolation)
            // so tests can point it at a tempdir via AppState::with_paths.
            let store = crate::permissions::PermissionModeStore::with_persist_path(
                app_state
                    .paths
                    .config_dir
                    .join(crate::permissions::mode_store::PERSIST_FILE),
            );
            store.load_persisted();
            store
        };

        // Live settings handle seeded from the startup snapshot. Created early
        // so TaskTool / RlmDelegateTool / RunScriptTool below can share it:
        // per-request handlers and subagent spawns read a fresh clone from here
        // so `/model` switches and config-file watcher reloads take effect on
        // the next turn without a daemon restart.
        let settings_handle: crate::config::watcher::SettingsHandle =
            Arc::new(std::sync::RwLock::new(app_state.settings.clone()));

        // ── Shared MemoryManager (D1): backs memory_add tool + AutoDream ──
        // Global memory dir comes from the injected AppPaths (Task 2: hermetic
        // isolation) instead of utils::global_memory_dir(), which reads WGENTY_HOME.
        let memory_manager = Arc::new(crate::context::MemoryManager::with_settings_and_global(
            &app_state.settings,
            app_state.settings.storage.working_dir.clone(),
            app_state.paths.config_dir.join("memory"),
        ));
        // Hydrate the main project's memory pool from disk before serving any
        // request. Without this the pool starts empty: /api/v1/memory lists
        // nothing, recall injects nothing, and a consolidation would wipe the
        // on-disk pool via reconcile(). Failures are logged inside load() and
        // must not block startup.
        if let Err(e) = memory_manager.load().await {
            tracing::warn!(error = %e, "Failed to load memories at daemon startup");
        }

        // Multi-project registry + per-project memory routing. Created before
        // the tool registry so `memory_add` can route by invocation workdir.
        // Persist path comes from the injected AppPaths (Task 2: hermetic
        // isolation). `enable_no_project()` preserves load_default's
        // production behavior: the No Project scratch workspace is always
        // exposed; plain `load` alone would omit it.
        let projects = crate::daemon::projects::ProjectRegistry::load(
            app_state.settings.storage.working_dir.clone(),
            app_state.paths.config_dir.join("projects.json"),
        );
        let projects = {
            // No Project scratch root must live under the INJECTED config
            // dir (not the real home): enable_no_project() derives it from
            // utils::config_dir(), which would best-effort-create the real
            // ~/.wgenty-code/no-project/ on every test construction.
            projects.enable_no_project_at(app_state.paths.config_dir.join("no-project"));
            projects
        };
        let memory_router = Arc::new(crate::daemon::memory_router::MemoryRouter::new(
            app_state.settings.clone(),
            projects.clone(),
            memory_manager.clone(),
        ));

        // Per-project task/todo routing (mirrors MemoryRouter). The main
        // project reuses the instances built above; registered projects get
        // lazy-initialized instances on first access.
        let task_router = Arc::new(crate::tasks::TaskRouter::new(
            task_manager.clone(),
            app_state.settings.storage.working_dir.clone(),
        ));
        let todo_router = Arc::new(crate::tasks::TodoRouter::new(
            todo_state.clone(),
            app_state.settings.storage.working_dir.clone(),
        ));

        // Shared read connection to the global transcript db for the SSE trace
        // endpoint's cold-start replay (Task 3.4). `None` on failure -> the SSE
        // stream degrades to live-only. Built at the body level (not inside the
        // Arc::new_cyclic closure) so DaemonState can hold it directly.
        let sse_transcript_store = {
            let db_path = std::path::PathBuf::from(&app_state.settings.storage.transcript.db_path);
            match crate::transcript::SubagentTranscriptStore::open(&db_path) {
                Ok(store) => Some(std::sync::Arc::new(store)),
                Err(e) => {
                    tracing::warn!(
                        "Failed to open SSE transcript store at {}: {}. \
                         Trace SSE will stream live-only.",
                        db_path.display(),
                        e
                    );
                    None
                }
            }
        };

        let task_session_state: Arc<std::sync::RwLock<Option<std::sync::Weak<DaemonState>>>> =
            Arc::new(std::sync::RwLock::new(None));
        let session_settings_resolver = {
            let task_session_state = task_session_state.clone();
            let settings_handle = settings_handle.clone();
            Arc::new(move |session_id: &str| {
                let state = task_session_state
                    .read()
                    .expect("task session state lock poisoned")
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade);
                let global = settings_handle
                    .read()
                    .expect("settings lock poisoned")
                    .clone();
                let Some(state) = state else {
                    return Ok(global);
                };
                match tokio::runtime::Handle::try_current() {
                    Ok(handle)
                        if matches!(
                            handle.runtime_flavor(),
                            tokio::runtime::RuntimeFlavor::MultiThread
                        ) =>
                    {
                        tokio::task::block_in_place(|| {
                            handle.block_on(state.resolve_session_model(session_id))
                        })
                    }
                    _ => {
                        let fallback = Ok(global.clone());
                        let session_id = session_id.to_string();
                        std::thread::spawn(move || {
                            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                            else {
                                return Ok(global);
                            };
                            runtime.block_on(state.resolve_session_model(&session_id))
                        })
                        .join()
                        .unwrap_or(fallback)
                    }
                }
            })
                as Arc<dyn Fn(&str) -> anyhow::Result<crate::config::Settings> + Send + Sync>
        };
        // Session-scoped permission resolution for subagent snapshots: bridges
        // async `DaemonState::effective_permission` (session override >
        // project store > default) into TaskTool's sync permission-context
        // build, with the same runtime bridging as the settings resolver.
        // Falls back to the main project's store entry when the state handle
        // is not bound yet (early spawns before router construction).
        let session_permission_resolver = {
            let task_session_state = task_session_state.clone();
            let permission_modes = permission_modes.clone();
            let main_root = app_state.settings.storage.working_dir.clone();
            Arc::new(move |session_id: &str| {
                let fallback = permission_modes.get(&main_root);
                let Some(state) = task_session_state
                    .read()
                    .expect("task session state lock poisoned")
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                else {
                    return fallback;
                };
                match tokio::runtime::Handle::try_current() {
                    Ok(handle)
                        if matches!(
                            handle.runtime_flavor(),
                            tokio::runtime::RuntimeFlavor::MultiThread
                        ) =>
                    {
                        tokio::task::block_in_place(|| {
                            handle.block_on(state.effective_permission(session_id))
                        })
                    }
                    _ => {
                        let inner_fallback = fallback.clone();
                        let session_id = session_id.to_string();
                        std::thread::spawn(move || {
                            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                            else {
                                return inner_fallback;
                            };
                            runtime.block_on(state.effective_permission(&session_id))
                        })
                        .join()
                        .unwrap_or(fallback)
                    }
                }
            })
                as Arc<dyn Fn(&str) -> crate::permissions::PermissionModeEntry + Send + Sync>
        };

        // Use Arc::new_cyclic so the TaskTool holds a valid Weak<ToolRegistry>
        // that points to the *final* Arc allocation — not a temporary one that
        // gets dropped (which would leave a dangling weak reference).
        let tool_registry = Arc::new_cyclic(|weak_reg| {
            let registry = ToolRegistry::with_project_root(
                app_state.settings.storage.working_dir.clone(),
                app_state.settings.agent.checkpoint.keep_n,
            )
            .with_settings(&app_state.settings);
            registry.register(Box::new(BackgroundTool::new(bg_manager.clone())));

            // Team messaging (s09): always available; writes peer mailboxes directly.
            registry.register(Box::new(TeamMessageTool::new()));
            registry.register(Box::new(
                crate::tools::meta::request_approval::RequestApprovalTool::new(),
            ));

            // D1: memory_add tool (routes to the invocation's project pool)
            registry.register(Box::new(crate::tools::meta::MemoryAddTool::with_resolver(
                memory_manager.clone(),
                memory_router.clone(),
            )));

            // Always register load_skill: the handle rescans on demand, so
            // even a daemon started with an empty skills dir serves skills
            // installed later (empty-name listing degrades gracefully).
            registry.register(Box::new(
                crate::tools::meta::load_skill::LoadSkillTool::new(skill_loader.clone()),
            ));

            // TaskTool gets a Weak<ToolRegistry> that is valid for the lifetime
            // of this Arc (created by Arc::new_cyclic).
            // Initialize optional transcript store for subagent persistence.
            let transcript_store = {
                let db_path =
                    std::path::PathBuf::from(&app_state.settings.storage.transcript.db_path);
                match crate::transcript::SubagentTranscriptStore::open(&db_path) {
                    Ok(store) => Some(std::sync::Arc::new(store)),
                    Err(e) => {
                        tracing::warn!(
                            "Failed to open transcript store at {}: {}. Running without persistence.",
                            db_path.display(),
                            e
                        );
                        None
                    }
                }
            };
            let task_tool = crate::tools::meta::task::TaskTool::new(
                settings_handle.clone(),
                weak_reg.clone(),
                coordinator.clone(),
                progress_store.clone(),
                transcript_store.clone(),
            )
            .with_session_settings_resolver(session_settings_resolver.clone())
            .with_session_permission_resolver(session_permission_resolver.clone())
            .with_permission_bridge(permission_bridge.clone())
            .with_session_rules(shared_session_rules.clone())
            .with_propose_cache(Arc::clone(&propose_cache))
            .with_root_mode(root_mode.clone())
            .with_effective_mode(effective_mode.clone())
            .with_root_cause_runtime(root_cause_runtime_handle.clone())
            .with_permission_modes(permission_modes.clone())
            .with_agent_background_results(agent_background_results.clone());
            registry.register(Box::new(task_tool));

            // Register subagent trace tool (read-only visualization for subagent transcripts)
            let trace_tool = crate::tools::meta::subagent_trace::SubagentTraceTool::new(
                transcript_store.clone(),
                coordinator.clone(),
            );
            registry.register(Box::new(trace_tool));

            if app_state.settings.agent.rlm.enabled && app_state.settings.agent.rlm.delegate_tool {
                let rlm_tool = crate::tools::meta::rlm::RlmDelegateTool::new(
                    settings_handle.clone(),
                    weak_reg.clone(),
                    coordinator.clone(),
                    progress_store.clone(),
                    transcript_store.clone(),
                )
                .with_session_settings_resolver(session_settings_resolver.clone())
                .with_session_permission_resolver(session_permission_resolver.clone())
                .with_permission_bridge(permission_bridge.clone())
                .with_session_rules(shared_session_rules.clone())
                .with_propose_cache(Arc::clone(&propose_cache))
                .with_permission_modes(permission_modes.clone());
                registry.register(Box::new(rlm_tool));
            }

            #[cfg(feature = "scripting")]
            {
                let run_script_tool = crate::tools::meta::run_script::RunScriptTool::new(
                    settings_handle.clone(),
                    weak_reg.clone(),
                    coordinator.clone(),
                    transcript_store.clone(),
                )
                .with_session_permission_resolver(session_permission_resolver.clone())
                .with_permission_bridge(permission_bridge.clone())
                .with_session_rules(shared_session_rules.clone())
                .with_propose_cache(Arc::clone(&propose_cache))
                .with_permission_modes(permission_modes.clone());
                registry.register(Box::new(run_script_tool));
            }

            // Wire external skill registry into the skill tool so the model can
            // invoke external skills via the `skill` tool (fixes C1).
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
            let project_root = app_state.settings.storage.working_dir.clone();
            let external_registry_roots =
                crate::knowledge::SkillRootResolver::roots_with(&home, &project_root);
            if let Ok(external_registry) =
                crate::knowledge::ExternalSkillRegistry::discover(external_registry_roots)
            {
                if !external_registry.list().is_empty() {
                    registry.wire_skill_registry(std::sync::Arc::new(external_registry));
                }
            }

            registry
        });
        crate::utils::startup_timing::mark("daemon state: tool registry built");
        let checkpoint_manager = tool_registry.checkpoint_manager.clone();
        let checkpoint_store = tool_registry.checkpoint_store.clone();
        let work_graph_runtime_store =
            Arc::new(crate::exec_session::ExecutionSessionRuntimeStore::new(
                app_state.settings.storage.working_dir.clone(),
                checkpoint_store.clone(),
                app_state.settings.agent.exec_session.auto_retry_max,
            ));
        *root_cause_runtime_handle
            .write()
            .expect("lock poisoned: root-cause runtime handle") =
            Some(work_graph_runtime_store.clone());
        tool_registry.register_exec_session_tools(work_graph_runtime_store.clone());
        tool_registry.enable_static_root_cause_route(work_graph_runtime_store.clone());
        tool_registry
            .register_specialist_report_tool(work_graph_runtime_store.clone(), coordinator.clone());

        // ── D1: AutoDream startup check (fire-and-forget) ────────────────
        // Replaces the old TUI app-side AutoDream spawn (removed in Task 4).
        // Runs once per registered project so each project's pool is
        // consolidated independently.
        {
            let router = Arc::clone(&memory_router);
            tokio::spawn(async move {
                for mgr in router.all().await {
                    let autodream = crate::services::AutoDreamService::new(None, Some(mgr));
                    match autodream.check_and_run().await {
                        Ok(true) => tracing::info!("AutoDream: consolidation triggered"),
                        Ok(false) => tracing::debug!("AutoDream: gate not met, skipped"),
                        Err(e) => tracing::warn!(error = %e, "AutoDream check_and_run failed"),
                    }
                }
            });
        }

        // ── Background MCP tool connection (non-blocking) ────────────────
        // The spawn itself lives in `spawn_mcp_startup_connect` (extracted so
        // tests can drive the exact production wiring without manual gate
        // opening); the two production entrypoints (daemon::run and
        // tui::spawn_embedded_daemon) call it right after wrapping the state
        // in Arc. `new()` itself does NOT spawn — test-constructed states
        // stay inert (hermetic: no background subprocess attempts).
        // The agent registry must be bound before any connect attempt
        // (startup or reload) so remote tools land in the live registry.
        mcp_manager
            .set_agent_registry(Arc::clone(&tool_registry))
            .await;
        // Initialize HookManager from settings hooks configuration
        let hooks_config = app_state
            .settings
            .integrations
            .hooks
            .as_ref()
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let hook_manager = Arc::new(HookManager::from_settings(&hooks_config));
        // Project-local sessions: `<working_dir>/.wgenty-code/sessions/`
        // (falls back to ~/.wgenty-code/sessions if the project dir is unwritable).
        // Do not use SessionManager::new() here — that always writes to the global
        // home directory and diverges from WGENTY.md / historical project sessions.
        let session_manager =
            MemorySessionManager::with_project_root(app_state.settings.storage.working_dir.clone());
        // Guardian from user settings (`integrations.guardian`); previously a
        // Guardian::default() made the enable/auto-deny switches ineffective.
        let guardian = crate::runtime::guardian::Guardian::new(
            crate::runtime::guardian::GuardianConfig::from(
                &app_state.settings.integrations.guardian,
            ),
        );
        let tool_executor = ToolExecutor::new(tool_registry.clone(), policy)
            .with_hooks(hook_manager.clone())
            .with_guardian(guardian)
            .with_shared_session_rules(shared_session_rules);

        // Shared pooled HTTP clients for LLM API calls. Built once so every
        // per-request `ApiClient` reuses the keep-alive pool + TLS session
        // cache instead of re-handshaking TLS on every chat turn.
        let (http_client, http_client_stream) =
            crate::api::ApiClient::build_clients(&app_state.settings);

        // Attach a tier-2 LLM for ambiguous-relation review (P2-B). Uses the
        // shared pooled clients so review calls reuse the keep-alive pool.
        // Model identity comes from the startup snapshot; `/model` switches do
        // not retroactively re-bind the reviewer, which is acceptable since
        // review is low-frequency and model-quality-insensitive (one-word
        // verdict). If construction fails, review degrades to the legacy
        // merge+tag path — never blocks daemon startup.
        {
            let api_client = crate::api::ApiClient::with_clients(
                app_state.settings.clone(),
                http_client.clone(),
                http_client_stream.clone(),
            )
            .with_usage_context(
                crate::usage::UsageContext::unattributed()
                    .with_purpose(crate::usage::UsagePurpose::Memory),
            );
            let llm: Arc<dyn crate::agent::runtime::LlmPort> =
                Arc::new(crate::agent::runtime::ApiLlmPort::new(api_client));
            let review = Arc::new(crate::agent::runtime::adapters::MemoryReviewAdapter::new(
                llm,
            ));
            memory_router.set_review_llm(Some(review)).await;
        }

        // Settings watcher 的启动已移至 `DaemonState::start_settings_watcher`：
        // watcher 回调需要 `Arc<DaemonState>`（Weak 升级）来派发 reload，
        // 而 `new()` 返回裸 Self，无法在构造内拿到稳定的 Arc。两个生产
        // 启动点（daemon::run、tui::spawn_embedded_daemon）在 Arc 构造后
        // 调用；测试构造的 DaemonState 不启动 watcher，保持 hermetic。

        // Automation definitions + run history live under the injected config
        // dir, resolved before `app_state` is moved into the struct below.
        let automation_store = Arc::new(crate::daemon::automations::store::AutomationStore::new(
            app_state.paths.config_dir.join("automations.json"),
        ));
        let automation_runs = Arc::new(crate::daemon::automations::store::RunLog::new(
            app_state
                .paths
                .config_dir
                .join("automations")
                .join("runs.jsonl"),
        ));
        // Connector manager: constructed only — no spawn here, so test-built
        // states stay inert. Production startup (`start_connectors`) binds the
        // state and reconciles the desired platforms; the builder is the real
        // one (`connectors::build_context`), which returns `None` for platforms
        // this build/config cannot serve.
        let connectors = crate::daemon::connectors::ConnectorManager::new(Box::new(
            crate::daemon::connectors::build_context,
        ));

        Self {
            app_state,
            settings_handle,
            tool_executor,
            tool_registry,
            checkpoint_manager,
            checkpoint_store,
            work_graph_runtime_store,
            task_manager,
            todo_state,
            task_router,
            todo_router,
            skill_loader,
            background_manager: bg_manager,
            background_result_inbox,
            message_inbox: Arc::new(RwLock::new(MessageInbox::default())),
            background_scheduler_tx,
            background_scheduler_rx: std::sync::Mutex::new(Some(background_scheduler_rx)),
            background_scheduler_started: std::sync::atomic::AtomicBool::new(false),
            team_manager,
            session_manager,
            memory_manager,
            hook_manager,
            mcp_manager,
            sessions: Arc::new(RwLock::new(std::collections::HashMap::new())),
            subagent_progress: progress_store,
            subagent_poll_times: Arc::new(RwLock::new(HashMap::new())),
            coordinator,
            capability_service,
            viewer_tokens: Arc::new(RwLock::new(HashMap::new())),
            root_contexts: Arc::new(RwLock::new(HashMap::new())),
            mailboxes: tokio::sync::Mutex::new(HashMap::new()),
            session_workdirs: Arc::new(std::sync::RwLock::new(HashMap::new())),
            projects,
            memory_router,
            project_session_managers: Arc::new(RwLock::new(HashMap::new())),
            project_checkpoints: Arc::new(std::sync::RwLock::new(HashMap::new())),
            daemon_viewer_secret,
            permission_bridge,
            interaction_bridge,
            needs_you_store,
            propose_cache,
            permission_modes,
            effective_mode,
            transcript_store: sse_transcript_store,
            session_event_hub: tokio::sync::broadcast::channel(1024).0,
            global_event_hub,
            global_seq_counter,
            session_runs: crate::daemon::run_loop::RunRegistry::new(),
            automation_store,
            automation_runs,
            connectors,
            automation_scheduler_started: Arc::new(AtomicBool::new(false)),
            session_seq_counters: Arc::new(std::sync::RwLock::new(HashMap::new())),
            session_buffers: Arc::new(std::sync::RwLock::new(HashMap::new())),
            shell: Arc::new(crate::daemon::shell::SessionShellManager::new()),
            session_update_lock: Arc::new(tokio::sync::Mutex::new(())),
            api_token: std::sync::RwLock::new(String::new()),
            bind: std::sync::RwLock::new(None),
            workflow_router: std::sync::OnceLock::new(),
            active_clients: Arc::new(ActiveClientTracker::new()),
            shutdown_notify: Arc::new(tokio::sync::Notify::new()),
            mcp_reload_mutex: Arc::new(tokio::sync::Mutex::new(())),
            // C1 fix：字段必须指向 new() 顶部创建并被后台任务闭包持有的**同一
            // 实例**（`startup_ready_gate`），不能重新构造。见上方 spawn 处注释。
            mcp_startup_ready: startup_ready_gate,
            catalog: crate::daemon::catalog::ModelCatalogService::new(http_client.as_ref().clone()),
            http_client,
            http_client_stream,
            task_session_state,
        }
    }

    /// Publish one global event. No subscribers is normal; ignore the error.
    pub fn broadcast_global(
        &self,
        kind: crate::daemon::global_events::GlobalEventKind,
        data: serde_json::Value,
    ) {
        let event = crate::daemon::global_events::GlobalEvent {
            seq: self
                .global_seq_counter
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            kind,
            data,
        };
        let _ = self.global_event_hub.send(event);
    }

    /// MCP 热重载唯一执行入口（watcher 派发与未来的 HTTP /mcp/reload 都
    /// 走这里）。拿互斥锁后用 settings_handle 当前值执行 diff；配置未变时
    /// `McpManager::reload` 返回 changed:false（空跑去重）。有实际变更时
    /// 广播 ConfigChanged，面板/会话工具集随之刷新。
    ///
    /// 等待 `mcp_startup_ready`：防止启动后台连接任务（其完成时无条件覆
    /// 写 `last_effective_configs`）与 reload 并发竞争快照推进。已就绪时
    /// 立即通过，不进异步等待——测试/CLI 场景（连接早已完成或从未发起）
    /// 不会阻塞。
    pub async fn reload_mcp(self: &Arc<Self>) -> anyhow::Result<crate::mcp::ReloadSummary> {
        let _guard = self.mcp_reload_mutex.lock().await;
        // 就绪标志先于等待者置位时这里立即返回（AtomicBool 语义），
        // 不会出现裸 Notify 的"错过唤醒、永久阻塞"。
        self.mcp_startup_ready.wait_ready().await;
        let settings = self
            .settings_handle
            .read()
            .expect("lock poisoned: settings")
            .clone();
        let summary = self.mcp_manager.reload(&settings).await;
        if summary.changed {
            self.broadcast_global(
                crate::daemon::global_events::GlobalEventKind::ConfigChanged,
                serde_json::json!({ "reason": "mcp_reload" }),
            );
        }
        Ok(summary)
    }

    /// Spawn the startup MCP connection task. Called exactly once by each
    /// production entrypoint (daemon::run, tui::spawn_embedded_daemon) right
    /// after wrapping `DaemonState` in `Arc`; `new()` deliberately does NOT
    /// spawn so test-constructed states stay inert (hermetic). Regression
    /// coverage: `mcp_startup_ready_gate_opens_after_background_connect`
    /// drives this method without any manual gate opening.
    ///
    /// Connects to configured MCP servers in the background so the daemon
    /// starts (and the TUI renders its first frame) without waiting for
    /// subprocess spawns + initialize/tools/list handshakes. External tools
    /// are registered into the live agent registry via
    /// register_external_pre_exposed (writing tool_sources) once each server
    /// handshake completes, so hot-reload cleanup can remove them per server
    /// later. If the user submits a prompt before MCP tools are ready, the
    /// request proceeds with built-in tools only - the model never sees MCP
    /// tools until they are registered.
    ///
    /// On completion (success or per-server failure) the task opens the
    /// startup-ready gate: the closure marks **`self.mcp_startup_ready`**
    /// directly, so the gate instance held by the field and the one the
    /// background task opens are the same object by construction (C1 fix).
    pub(crate) fn spawn_mcp_startup_connect(self: &Arc<Self>) {
        let mcp_manager = Arc::clone(&self.mcp_manager);
        let settings = self.app_state.settings.clone();
        // C1 fix：闭包持有的门闸直接 `Arc::clone` 自 `self.mcp_startup_ready`
        // 字段——两种持有方同源由构造保证（绝不能 new 一个新实例）。
        let startup_ready = Arc::clone(&self.mcp_startup_ready);
        tokio::spawn(async move {
            let count = mcp_manager.connect_configured_tools(&settings).await;
            // 连接完成（含末尾的快照写入）后打开门闸，此后 reload 不再与
            // 启动连接任务竞争 last_effective_configs 覆写。
            startup_ready.mark_ready();
            crate::utils::startup_timing::mark("daemon state: mcp tools connected (background)");
            crate::utils::startup_timing::mark("daemon state: mcp tools registered");
            tracing::info!(
                registered = count,
                "background MCP tool connection complete"
            );
        });
    }

    /// 显式置 MCP startup-ready。测试构造的 `DaemonState` 不走真实启动
    /// 流程（`new()` 不再 spawn 后台连接任务），需要时由测试 helper 调用
    /// 本方法立即开门，否则 `reload_mcp` 会等待真实连接完成。幂等：生产
    /// 路径中后台任务闭包已调用过时此调用无效果。
    pub fn mark_mcp_startup_ready(&self) {
        self.mcp_startup_ready.mark_ready();
    }

    /// 在持有 Arc<DaemonState> 的启动入口调用一次。watcher 的 baseline 取
    /// 当前 effective-config 指纹；首个变化事件若只是 baseline 尚未对应的
    /// 真实变化，只更新指纹，不重复连接。真实配置变化经 tokio::spawn 进入
    /// reload_mcp。
    pub fn start_settings_watcher(self: &Arc<Self>) {
        // C2 fix：watcher 回调运行在 `start_watching` 的裸 std::thread 上
        // （无 tokio runtime 上下文），直接 `tokio::spawn` 必然 panic
        // "there is no reactor running"，且 panic 被 watcher 丢弃的
        // JoinHandle 静默吞掉——watcher 线程死亡，热重载与既有 settings
        // 监听一并失效。这里在调用线程（两个生产启动点 daemon::run /
        // tui::spawn_embedded_daemon 均在 async 上下文）捕获 runtime
        // Handle，回调内改用 `handle.spawn`。参照 run_script.rs:112、
        // state.rs resolve_session_model 的先捕获再传递模式。
        let runtime_handle = tokio::runtime::Handle::current();
        let initial = self
            .settings_handle
            .read()
            .expect("lock poisoned: settings")
            .clone();
        // 基线是**上一份 Settings 快照**而不是单一指纹：MCP 与 connector
        // 两套指纹各自独立比较（`settings_change_decision`），任何一边变化都
        // 必须派发，绝不互相吞并。
        let last_settings_for_callback = std::sync::Arc::new(std::sync::Mutex::new(initial));
        let weak_state = std::sync::Arc::downgrade(self);
        let settings_handle = self.settings_handle.clone();

        crate::config::watcher::start_watching(settings_handle, move |new_settings| {
            tracing::info!(
                active_profile = ?new_settings.models.active_profile,
                main_model = %new_settings.models.main.name,
                "settings.json reloaded via file watcher"
            );

            let decision = {
                let mut last = last_settings_for_callback
                    .lock()
                    .expect("lock poisoned: settings snapshot");
                let decision = crate::daemon::state::settings_change_decision(&last, &new_settings);
                // 只在确实要派发时更新快照，避免"两个指纹都变但只更新一个"
                // 的漏派发（快照必须与已派发的状态一致）。
                if decision.reload_mcp || decision.reconcile_connectors {
                    *last = new_settings.clone();
                }
                decision
            };
            if !decision.reload_mcp && !decision.reconcile_connectors {
                return;
            }

            let Some(state) = weak_state.upgrade() else {
                return;
            };
            // on_change 位于 watcher 专用线程：这里只做内存比较和 spawn，
            // 连接、shutdown、registry 清理全部在 tokio 任务中执行。
            if decision.reload_mcp {
                let state = state.clone();
                runtime_handle.spawn(async move {
                    if let Err(error) = state.reload_mcp().await {
                        tracing::warn!(error = %error, "MCP hot reload failed");
                    }
                });
            }
            if decision.reconcile_connectors {
                runtime_handle.spawn(async move {
                    state.reconcile_connectors().await;
                });
            }
        });
    }

    /// 连接器配置指纹：`integrations.connectors.feishu` 的规范化 JSON。
    ///
    /// 规范化规则（避免无意义的重连）：字段顺序固定、`allow_users` /
    /// `allow_chats` / `admin_users` 排序、`display_names` 走有序 map、
    /// `permission_mode: None` 归一为 `propose`（两者运行时语义相同）。
    /// `api_base` 参与指纹——改了它必须重连。
    pub(crate) fn connector_config_fingerprint(settings: &crate::config::Settings) -> String {
        connector_config_fingerprint_of(&settings.integrations.connectors.feishu)
    }

    /// 幂等启动：绑定 state 后按当前 settings 的 connector 配置 reconcile。
    ///
    /// 只在两个生产启动点调用（`daemon::run`、`tui::spawn_embedded_daemon`）；
    /// 测试构造的 `DaemonState` 不调用（`new()` 只构造 manager，不 spawn）。
    pub fn start_connectors(self: &Arc<Self>) {
        self.connectors.bind_state(self);
        let state = self.clone();
        // 启动点可能在裸线程/非 async 上下文里被调用：有 runtime 就 spawn
        // （不阻塞进程启动），否则就地 warn。
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    state.reconcile_connectors().await;
                });
            }
            Err(_) => {
                tracing::warn!(
                    "start_connectors called outside a tokio runtime; connectors not reconciled"
                );
            }
        }
    }

    /// 幂等热启停：读 `settings_handle` 的 connectors 配置 → `reconcile`。
    pub async fn reconcile_connectors(self: &Arc<Self>) {
        let settings = self
            .settings_handle
            .read()
            .expect("lock poisoned: settings")
            .clone();
        let specs = self.connector_specs(&settings);
        self.connectors.reconcile(specs).await;
    }

    /// 每个平台一条 spec，**无条件包含**（即使 `enabled=false`）：`status()`
    /// 依赖它报出未启用的平台。凭证解析失败只 warn 并留下 `factory = None`
    /// （spec：凭证缺失不致命），由 `reconcile` 跳过启动。
    fn connector_specs(
        &self,
        settings: &crate::config::Settings,
    ) -> Vec<crate::daemon::connectors::ConnectorSpec> {
        let cfg = &settings.integrations.connectors.feishu;
        let factory = if cfg.enabled {
            feishu_connector_factory(cfg)
        } else {
            None
        };
        // `specs` 无条件包含 feishu（即使 `enabled=false`）：`status()` 依赖它
        // 报出未启用的平台。
        vec![crate::daemon::connectors::ConnectorSpec {
            platform: "feishu".to_string(),
            enabled: cfg.enabled,
            fingerprint: connector_config_fingerprint_of(cfg),
            factory,
        }]
    }

    /// Retain-then-broadcast: the result MUST be queryable before any client
    /// sees the event, so offline-then-online clients can still fetch it.
    pub async fn record_background_result(&self, result: BackgroundResult) -> bool {
        let session_id = result.session_id.clone();
        let route = retain_and_broadcast_background_result(
            &self.background_result_inbox,
            &self.global_event_hub,
            &self.global_seq_counter,
            result,
        )
        .await;
        // 只有 root 结果才唤醒 continuation 调度：subagent 结果由该 subagent
        // 自己的 loop 认领，不能触发主 agent 的 turn。
        if route == Some(ResultRoute::Root) {
            if let Some(session_id) = session_id {
                let _ = self.background_scheduler_tx.send(
                    crate::daemon::run_loop::BackgroundSchedulerEvent::ResultReady { session_id },
                );
            }
        }
        route.is_some()
    }

    /// Snapshot of all unacknowledged owned results (oldest first), including
    /// both pending and claimed entries. Reading never changes lifecycle.
    pub async fn background_results_snapshot(&self) -> Vec<BackgroundResult> {
        self.background_result_inbox.read().await.snapshot_all()
    }

    /// Snapshot unacknowledged results for exactly one session (oldest first).
    pub async fn background_results_snapshot_for_session(
        &self,
        session_id: &str,
    ) -> Vec<BackgroundResult> {
        self.background_result_inbox
            .read()
            .await
            .snapshot_for_session(session_id)
    }

    pub(crate) async fn claim_background_results_for_session(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> Vec<BackgroundResult> {
        self.background_result_inbox
            .write()
            .await
            .claim_for_session(session_id, run_id)
    }

    /// 认领某个 subagent 名下已完成的 background 结果（认领即移除）。
    // subagent loop 的消费者是 [`DaemonAgentBackgroundResults`]（直接持有 inbox，
    // 因为构造期 `DaemonState` 尚未成形）；此处保留 `DaemonState` 侧的转发 seam，
    // 仅测试代码间接使用，故仍需 `allow(dead_code)`。
    #[allow(dead_code)]
    pub(crate) async fn claim_agent_background_results(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> Vec<BackgroundResult> {
        self.background_result_inbox
            .write()
            .await
            .claim_agent_background_results(session_id, agent_id)
    }

    /// 丢弃某个 subagent 未消费的结果，并阻断其迟到结果（退出清理用）。
    // subagent loop 的退出清理走 [`DaemonAgentBackgroundResults`]（直接持有
    // inbox）；此处保留 `DaemonState` 侧的转发 seam，当前无调用方。
    #[allow(dead_code)]
    pub(crate) async fn discard_agent_background_results(
        &self,
        session_id: &str,
        agent_id: &str,
    ) -> usize {
        self.background_result_inbox
            .write()
            .await
            .discard_agent_background_results(session_id, agent_id)
    }

    pub(crate) async fn ack_background_result_claim(&self, session_id: &str, run_id: &str) -> bool {
        self.background_result_inbox
            .write()
            .await
            .ack_claim(session_id, run_id)
    }

    pub(crate) async fn requeue_background_result_claim(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> bool {
        self.background_result_inbox
            .write()
            .await
            .requeue_claim(session_id, run_id)
    }

    pub(crate) async fn has_pending_background_results(&self, session_id: &str) -> bool {
        self.background_result_inbox
            .read()
            .await
            .has_pending_for_session(session_id)
    }

    // ── Queued user messages (run-slot busy → FIFO, drained by scheduler) ──

    /// Queue a message under a freshly minted run id (the plain HTTP path).
    pub(crate) async fn enqueue_message(
        &self,
        session_id: &str,
        message: String,
        plan_mode: bool,
    ) -> Result<QueuedMessage, MessageQueueFull> {
        self.enqueue_message_with_run_id(session_id, message, plan_mode, None)
            .await
    }

    /// Queue a message under `run_id` — the id the submitting POST /run
    /// already returned to its client (`None` mints a UUID). The scheduler
    /// pairs this with [`Self::queued_head_run_id`] / [`Self::claim_queued_message`]
    /// so the started turn keeps the id the client subscribed on.
    pub(crate) async fn enqueue_message_with_run_id(
        &self,
        session_id: &str,
        message: String,
        plan_mode: bool,
        run_id: Option<String>,
    ) -> Result<QueuedMessage, MessageQueueFull> {
        self.message_inbox
            .write()
            .await
            .enqueue(session_id, message, plan_mode, run_id)
    }

    pub async fn queued_messages_snapshot(&self, session_id: &str) -> Vec<QueuedMessage> {
        self.message_inbox
            .read()
            .await
            .snapshot_for_session(session_id)
    }

    pub(crate) async fn message_queue_depth(&self, session_id: &str) -> usize {
        self.message_inbox.read().await.depth(session_id)
    }

    /// Run id the scheduler will use when it starts the queue head, if any.
    /// The scheduler pairs this with [`Self::claim_queued_message`] so the
    /// started turn keeps the id POST /run already returned to the client.
    pub(crate) async fn queued_head_run_id(&self, session_id: &str) -> Option<String> {
        self.message_inbox.read().await.head_run_id(session_id)
    }

    pub(crate) async fn claim_queued_message(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> Option<QueuedMessage> {
        self.message_inbox
            .write()
            .await
            .claim_head(session_id, run_id)
    }

    pub(crate) async fn ack_message_claim(&self, session_id: &str, run_id: &str) -> bool {
        self.message_inbox
            .write()
            .await
            .ack_claim(session_id, run_id)
    }

    pub(crate) async fn requeue_message_claim(&self, session_id: &str, run_id: &str) -> bool {
        self.message_inbox
            .write()
            .await
            .requeue_claim(session_id, run_id)
    }

    pub(crate) async fn remove_queued_message(&self, session_id: &str, message_id: &str) -> bool {
        self.message_inbox
            .write()
            .await
            .remove(session_id, message_id)
    }

    pub(crate) async fn clear_queued_messages(&self, session_id: &str) -> usize {
        self.message_inbox.write().await.clear(session_id)
    }

    /// Move a still-pending queued message into the steer buffer for
    /// injection into the ACTIVE run's next LLM round. Returns the message
    /// (with `status: "steering"`) on success; `None` when unknown/claimed/
    /// already steered. Only meaningful while the session's run slot is held
    /// by an active run — the steer inbox is only wired inside
    /// `run_session_turn`.
    pub(crate) async fn steer_queued_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Option<QueuedMessage> {
        self.message_inbox
            .write()
            .await
            .steer(session_id, message_id)
    }

    /// Drain steered messages for injection (called by the active run's
    /// round-boundary inbox). Empties the buffer.
    pub(crate) async fn take_steered_messages(&self, session_id: &str) -> Vec<QueuedMessage> {
        self.message_inbox.write().await.take_steered(session_id)
    }

    /// Restore unconsumed steered messages to the FIFO head when the active
    /// run ends. Called from `run_session_turn`'s exit path AFTER the final
    /// save (so the injected history is durable) — nothing is ever lost.
    pub(crate) async fn restore_steered_messages(&self, session_id: &str) -> Vec<QueuedMessage> {
        self.message_inbox.write().await.restore_steered(session_id)
    }

    pub(crate) async fn background_continuation_is_blocked(&self, session_id: &str) -> bool {
        self.background_result_inbox
            .read()
            .await
            .continuation_is_blocked(session_id)
    }

    pub(crate) async fn block_background_continuation(&self, session_id: &str) {
        self.background_result_inbox
            .write()
            .await
            .block_continuation(session_id);
    }

    pub(crate) async fn allow_background_continuation(&self, session_id: &str) {
        self.background_result_inbox
            .write()
            .await
            .allow_continuation(session_id);
    }

    /// Start at most one active automation loop after the daemon state has its
    /// final stores. Definition/history failures are contained by each tick;
    /// an exited or cancelled loop releases its claim for a later restart.
    pub fn start_automation_scheduler(self: &Arc<Self>) {
        // Both AutomationService and AutomationManageTool keep only Weak state
        // handles (plus shared stores), so registry ownership cannot form a
        // state -> registry -> tool -> service -> state cycle. Register this
        // daemon-only tool at the post-Arc startup/router seam, not in
        // ToolRegistry::with_project_root. The scheduler's Arc belongs solely
        // to its spawned loop and is dropped when that loop exits.
        self.tool_registry.register(Box::new(
            crate::tools::meta::automation_manage::AutomationManageTool::new(
                self.automation_service(),
                Arc::downgrade(self),
            ),
        ));
        let _task = crate::daemon::automations::scheduler::spawn_scheduler(self.clone());
    }

    /// Shared by both public scheduler entry points so neither can bypass the
    /// process-local single-loop guarantee. The returned guard releases the
    /// claim only when the spawned loop future exits or unwinds.
    pub(crate) fn claim_automation_scheduler_start(
        &self,
    ) -> Option<crate::daemon::automations::scheduler::AutomationSchedulerActiveGuard> {
        if self
            .automation_scheduler_started
            .swap(true, Ordering::AcqRel)
        {
            return None;
        }
        Some(
            crate::daemon::automations::scheduler::AutomationSchedulerActiveGuard {
                active: self.automation_scheduler_started.clone(),
            },
        )
    }

    /// Start the daemon-owned continuation scheduler once `DaemonState` is in
    /// an `Arc`. Router construction is the common production/test lifecycle
    /// seam where that ownership is available.
    pub fn start_background_continuation_scheduler(self: &Arc<Self>) {
        *self
            .task_session_state
            .write()
            .expect("task session state lock poisoned") = Some(Arc::downgrade(self));
        let receiver = self
            .background_scheduler_rx
            .lock()
            .expect("background scheduler receiver lock poisoned")
            .take();
        let Some(receiver) = receiver else {
            return;
        };
        self.background_scheduler_started
            .store(true, std::sync::atomic::Ordering::Release);
        crate::daemon::run_loop::spawn_background_continuation_scheduler(
            Arc::downgrade(self),
            receiver,
        );

        // Forward coordinator task-group readiness pings into the scheduler so
        // completed subagent groups are delivered to the root agent
        // server-side, without relying on a polling client.
        let mut ready_rx = self.coordinator.subscribe_ready_groups();
        let tx = self.background_scheduler_tx.clone();
        tokio::spawn(async move {
            loop {
                match ready_rx.recv().await {
                    Ok(session_id) => {
                        let _ = tx.send(
                            crate::daemon::run_loop::BackgroundSchedulerEvent::TaskGroupReady {
                                session_id: session_id.as_str().to_string(),
                            },
                        );
                    }
                    // Pings are idempotent hints; a lagged receiver just
                    // re-checks readiness on the next one.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    pub(crate) fn background_scheduler_sender(
        &self,
    ) -> Option<tokio::sync::mpsc::UnboundedSender<crate::daemon::run_loop::BackgroundSchedulerEvent>>
    {
        self.background_scheduler_started
            .load(std::sync::atomic::Ordering::Acquire)
            .then(|| self.background_scheduler_tx.clone())
    }

    /// Single write-path for the shared todo list: update state, then
    /// broadcast a full-snapshot TodosChanged (snapshots are small; YAGNI:
    /// no incremental diff). Routes to the session's project todo state so
    /// multi-project sessions never cross-contaminate. `project_path` is
    /// included in the broadcast so clients can filter.
    pub async fn apply_todos_update(&self, session_id: &str, items: Vec<crate::tasks::TodoItem>) {
        let root = self.effective_session_root(session_id).await;
        let todo_state = self.todo_router.for_project(&root).await;
        {
            let mut todos = todo_state.write().await;
            todos.items = items;
        }
        let snapshot = {
            let todos = todo_state.read().await;
            serde_json::json!({
                "project": root,
                "items": todos.items,
                "has_open_items": todos.has_open_items(),
            })
        };
        self.broadcast_global(
            crate::daemon::global_events::GlobalEventKind::TodosChanged,
            snapshot,
        );
    }

    /// Task manager for the session's project (get-or-create via router).
    /// HTTP handlers and the run loop use this so tasks are isolated per
    /// project, mirroring `session_manager_for_project` / `checkpoints_for_project`.
    pub async fn task_manager_for_session(
        &self,
        session_id: &str,
    ) -> Arc<crate::tasks::TaskManagementTool> {
        let root = self.effective_session_root(session_id).await;
        self.task_router.for_project(&root).await
    }

    /// Todo state for the session's project (get-or-create via router).
    pub async fn todo_state_for_session(
        &self,
        session_id: &str,
    ) -> Arc<RwLock<crate::tasks::TodoState>> {
        let root = self.effective_session_root(session_id).await;
        self.todo_router.for_project(&root).await
    }

    /// Returns the trusted root execution context for `session_id`, creating
    /// it via `ensure_root` on first use. Never accepts agent ID, parent ID, or
    /// depth from request JSON.
    pub async fn root_context(
        &self,
        session_id: &str,
    ) -> anyhow::Result<crate::agent::AgentExecutionContext> {
        let context = {
            let roots = self.root_contexts.read().await;
            if let Some(ctx) = roots.get(session_id) {
                ctx.clone()
            } else {
                drop(roots);
                let ctx = self
                    .coordinator
                    .ensure_root(crate::agent::SessionId::new(session_id))
                    .await
                    .map_err(|e| anyhow::anyhow!("ensure_root failed: {e}"))?;
                // First touch of this session since daemon start: replay the
                // session's persisted terminal subagent history (transcript
                // store -> in-memory agent store) so the web tree/detail views
                // survive daemon restarts. Best-effort; failures degrade to a
                // live-only tree and are logged by the restore path.
                crate::daemon::restore::restore_session_subagents(
                    self.transcript_store.as_ref(),
                    &self.coordinator,
                    &self.subagent_progress,
                    session_id,
                    &ctx.agent_id,
                )
                .await;
                let mut roots = self.root_contexts.write().await;
                roots.insert(session_id.to_string(), ctx.clone());
                ctx
            }
        };
        // Recovery launches a root-level `task` through the normal dispatcher,
        // which requires the trusted turn id to create/reuse the root task
        // group. Read it back from the persisted coordinator state (never
        // from model JSON); sessions without an active turn skip recovery.
        let recovered_turn_id = self
            .work_graph_runtime_store
            .current_turn_id(&context.session_id)
            .map_err(|error| anyhow::anyhow!("recover root-cause specialist: {error:#}"))?;
        let tool_context = crate::agent::ToolContext {
            agent: &context,
            invocation_id: crate::agent::ToolInvocationId::new(uuid::Uuid::new_v4().to_string()),
            origin_turn_id: recovered_turn_id.as_deref(),
            workdir: Some(&self.app_state.settings.storage.working_dir),
            effective_mode: *self.effective_mode.read().expect("effective mode lock"),
            checkpoint: Some(self.checkpoint_store.as_ref()),
        };
        if let Some(child_id) = self
            .tool_registry
            .dispatch_recovered_root_cause(&tool_context)
            .await
            .map_err(|error| anyhow::anyhow!("recover root-cause specialist: {}", error.message))?
        {
            tracing::info!(
                session_id,
                child_id,
                "redispatched recovered root-cause specialist"
            );
        }
        Ok(context)
    }

    /// Creates a trusted UI viewer: generates a 256-bit bearer token, stores
    /// only its HMAC digest mapped to a fresh ViewerId, and returns the raw
    /// token once.
    pub async fn create_viewer(&self) -> String {
        use rand::RngCore;
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        let token = hex_string(&bytes);
        let digest = self.digest_viewer_token(&token);
        let viewer_id = crate::agent::capability::ViewerId::new(token.clone());
        let mut tokens = self.viewer_tokens.write().await;
        tokens.insert(digest, viewer_id);
        token
    }

    /// Resolves a viewer bearer token to its ViewerId. Returns None for
    /// missing/unknown tokens; callers surface one stable unauthorized
    /// response regardless of cause.
    pub async fn resolve_viewer(&self, token: &str) -> Option<crate::agent::capability::ViewerId> {
        let digest = self.digest_viewer_token(token);
        let tokens = self.viewer_tokens.read().await;
        tokens.get(&digest).cloned()
    }

    /// Computes the HMAC-SHA256 digest of a viewer token under the daemon
    /// viewer secret. Used as the lookup key; the raw token is never stored.
    fn digest_viewer_token(&self, token: &str) -> String {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;
        let mut mac = HmacSha256::new_from_slice(&self.daemon_viewer_secret)
            .expect("HMAC accepts any key size");
        mac.update(token.as_bytes());
        let bytes = mac.finalize().into_bytes();
        hex_string(bytes.as_slice())
    }

    /// Check if a session rule is approved for a given session.
    pub async fn is_rule_approved(&self, session_id: &str, rule: &str) -> bool {
        let sessions = self.sessions.read().await;
        sessions
            .get(session_id)
            .map(|s| s.approved.contains(rule))
            .unwrap_or(false)
    }

    /// Approve a session rule.
    pub async fn approve_rule(&self, session_id: &str, rule: String) {
        let mut sessions = self.sessions.write().await;
        sessions
            .entry(session_id.to_string())
            .or_insert_with(SessionRules::new)
            .approved
            .insert(rule);
    }

    /// Remove a previously approved session rule.
    pub async fn unapprove_rule(&self, session_id: &str, rule: &str) {
        let mut sessions = self.sessions.write().await;
        if let Some(s) = sessions.get_mut(session_id) {
            s.approved.remove(rule);
        }
    }

    /// Record a poll time for the given session.
    pub async fn touch_subagent_session(&self, session_id: &str) {
        let mut poll_times = self.subagent_poll_times.write().await;
        poll_times.insert(session_id.to_string(), Instant::now());
    }

    /// Remove subagent progress entries for sessions that haven't been polled
    /// within `ttl` duration.
    pub async fn cleanup_stale_subagent_sessions(&self, ttl: std::time::Duration) {
        let now = Instant::now();
        let mut poll_times = self.subagent_poll_times.write().await;
        let mut progress = self.subagent_progress.write().await;

        // Collect stale session IDs
        let stale: Vec<String> = poll_times
            .iter()
            .filter(|(_, last)| now.duration_since(**last) > ttl)
            .map(|(sid, _)| sid.clone())
            .collect();

        for sid in &stale {
            poll_times.remove(sid);
            progress.remove(sid);
            self.propose_cache.retain_session(sid);
        }

        if !stale.is_empty() {
            tracing::debug!(
                "Cleaned up {} stale subagent session(s) (TTL={:?})",
                stale.len(),
                ttl
            );
        }
    }
}

/// 一条新保留结果的路由归属。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultRoute {
    /// root 结果（`agent_id == None`）：可以唤醒该 session 的 continuation 调度。
    Root,
    /// subagent 结果：只能被该 subagent 的 loop 认领，绝不唤醒 root continuation。
    Agent,
}

/// daemon 侧的 [`AgentBackgroundResults`](crate::teams::AgentBackgroundResults)
/// 实现：认领/丢弃 daemon inbox 的 agent 分区，并终止该 agent 的后台任务。
///
/// 直接持有 inbox 与 `BackgroundManager`（而不是 `DaemonState`），这样在
/// `DaemonState::new` 构造工具注册表时（`DaemonState` 尚未成形）即可注入。
pub(crate) struct DaemonAgentBackgroundResults {
    inbox: Arc<RwLock<BackgroundResultInbox>>,
    background_manager: Arc<BackgroundManager>,
}

#[async_trait::async_trait]
impl crate::teams::AgentBackgroundResults for DaemonAgentBackgroundResults {
    async fn claim(&self, session_id: &str, agent_id: &str) -> Vec<BackgroundResult> {
        self.inbox
            .write()
            .await
            .claim_agent_background_results(session_id, agent_id)
    }

    async fn cancel_tasks(&self, agent_id: &str) {
        self.background_manager.cancel_agent_tasks(agent_id);
    }

    async fn discard(&self, session_id: &str, agent_id: &str) {
        self.inbox
            .write()
            .await
            .discard_agent_background_results(session_id, agent_id);
    }
}

/// Enqueue-then-broadcast core shared by [`DaemonState::record_background_result`]
/// and the tool-layer manager hook installed in [`DaemonState::new`] (which
/// runs before the `DaemonState` itself exists). Enqueue MUST complete before
/// broadcast; unowned and duplicate results produce no notification.
///
/// 返回 `Some(route)` 时表示这是一条新保留的结果：`Root` 才会唤醒 root session 的
/// continuation 调度并广播全局事件，`Agent` 只能被该 subagent 自己的 loop 认领。
async fn retain_and_broadcast_background_result(
    inbox: &RwLock<BackgroundResultInbox>,
    hub: &crate::daemon::global_events::GlobalEventHub,
    seq_counter: &AtomicU64,
    result: BackgroundResult,
) -> Option<ResultRoute> {
    // 路由判定必须与 `BackgroundResultInbox::enqueue` 的分区判定一致：空 agent_id
    // 视为未填写归属（root）。否则会出现「计入 root 分区却永不唤醒 root
    // continuation」的结果。
    let route = if result
        .agent_id
        .as_deref()
        .is_some_and(|agent_id| !agent_id.is_empty())
    {
        ResultRoute::Agent
    } else {
        ResultRoute::Root
    };
    if !inbox.write().await.enqueue(result.clone()) {
        return None;
    }
    // 只有 root 结果才广播：全局 `background_result` 事件与 `/api/v1/background/results`
    // 快照的消费端（web continuation observer、TUI 通知、session 任务面板）都只按
    // session_id 过滤，subagent 结果发给它们会让 root session 被误当成有 continuation。
    // agent 结果只留在 agent 分区里，由该 subagent 自己的 loop 认领。
    if route == ResultRoute::Root {
        let event = crate::daemon::global_events::GlobalEvent {
            seq: seq_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            kind: crate::daemon::global_events::GlobalEventKind::BackgroundResult,
            data: serde_json::json!({ "result": result }),
        };
        // No subscribers is normal; ignore the error (same as broadcast_global).
        let _ = hub.send(event);
    }
    Some(route)
}

/// Encodes bytes as a lowercase hex string.
fn hex_string(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

#[cfg(test)]
mod background_inbox_lifecycle_tests {
    use super::*;

    fn result_for_session(task_id: &str, session_id: &str) -> BackgroundResult {
        BackgroundResult {
            task_id: task_id.to_string(),
            session_id: Some(session_id.to_string()),
            agent_id: None,
            name: None,
            result_type: "command".to_string(),
            command: "true".to_string(),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: Some(0),
            success: true,
            duration_ms: None,
            sandbox_bypassed: false,
            permission_mode: None,
            sandbox_level: None,
        }
    }

    fn result(task_id: &str) -> BackgroundResult {
        result_for_session(task_id, "session-a")
    }

    #[test]
    fn another_sessions_traffic_cannot_evict_consumed_tombstones() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result("anchor")));
        assert_eq!(inbox.claim_for_session("session-a", "run-a").len(), 1);
        assert!(inbox.ack_claim("session-a", "run-a"));

        for index in 0..=BACKGROUND_RESULT_TOMBSTONE_CAPACITY {
            let task_id = format!("foreign_{index}");
            assert!(inbox.enqueue(result_for_session(&task_id, "session-b")));
            assert_eq!(
                inbox
                    .claim_for_session("session-b", &format!("run-b-{index}"))
                    .len(),
                1
            );
            assert!(inbox.ack_claim("session-b", &format!("run-b-{index}")));
        }

        assert!(
            !inbox.enqueue(result("anchor")),
            "another session must not evict session-a's exact-once memory"
        );
    }

    #[test]
    fn enqueue_after_requeue_preserves_the_recovery_batch() {
        let mut inbox = BackgroundResultInbox::default();
        for index in 0..BACKGROUND_RESULTS_CAPACITY {
            assert!(inbox.enqueue(result(&format!("recovery_{index}"))));
        }
        assert_eq!(
            inbox.claim_for_session("session-a", "failed-run").len(),
            BACKGROUND_RESULTS_CAPACITY
        );
        for index in 0..BACKGROUND_RESULTS_CAPACITY {
            assert!(inbox.enqueue(result(&format!("newer_{index}"))));
        }
        assert!(inbox.requeue_claim("session-a", "failed-run"));

        assert!(inbox.enqueue(result("newest")));
        let retained = inbox.snapshot_for_session("session-a");
        assert!(
            retained.iter().any(|result| result.task_id == "recovery_0"),
            "new traffic must never evict the oldest requeued recovery result"
        );
        assert!(retained.iter().any(|result| result.task_id == "newest"));
        assert!(retained.len() <= BACKGROUND_RESULTS_MAX_LIVE_PER_SESSION);
    }

    #[test]
    fn consumed_tombstones_evict_oldest_at_the_per_session_capacity() {
        let mut inbox = BackgroundResultInbox::default();
        for index in 0..=BACKGROUND_RESULT_TOMBSTONE_CAPACITY {
            let task_id = format!("bg_{index}");
            assert!(inbox.enqueue(result(&task_id)));
            let claimed = inbox.claim_for_session("session-a", &format!("run_{index}"));
            assert_eq!(claimed.len(), 1);
            assert_eq!(claimed[0].task_id, task_id);
            assert!(inbox.ack_claim("session-a", &format!("run_{index}")));
        }

        assert!(
            inbox.enqueue(result("bg_0")),
            "oldest tombstone is evicted at the bounded replay window"
        );
        assert!(
            !inbox.enqueue(result(&format!(
                "bg_{}",
                BACKGROUND_RESULT_TOMBSTONE_CAPACITY
            ))),
            "newest consumed task remains deduplicated"
        );
    }

    #[test]
    fn repeated_requeue_keeps_live_session_results_bounded() {
        let mut inbox = BackgroundResultInbox::default();
        for index in 0..BACKGROUND_RESULTS_CAPACITY {
            assert!(inbox.enqueue(result(&format!("initial_{index}"))));
        }
        assert_eq!(
            inbox.claim_for_session("session-a", "run_0").len(),
            BACKGROUND_RESULTS_CAPACITY
        );
        for index in 0..BACKGROUND_RESULTS_CAPACITY {
            assert!(inbox.enqueue(result(&format!("during_0_{index}"))));
        }
        assert!(inbox.requeue_claim("session-a", "run_0"));

        for cycle in 1..=3 {
            assert_eq!(
                inbox
                    .claim_for_session("session-a", &format!("run_{cycle}"))
                    .len(),
                BACKGROUND_RESULTS_CAPACITY,
                "one claim never exceeds the configured batch capacity"
            );
            for index in 0..BACKGROUND_RESULTS_CAPACITY {
                assert!(inbox.enqueue(result(&format!("during_{cycle}_{index}"))));
            }
            assert!(inbox.requeue_claim("session-a", &format!("run_{cycle}")));
            assert!(
                inbox.snapshot_for_session("session-a").len()
                    <= BACKGROUND_RESULTS_MAX_LIVE_PER_SESSION,
                "repeated startup crashes keep live memory bounded"
            );
        }
    }

    #[test]
    fn consumed_tombstone_is_scoped_by_session_and_task_id() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result("shared")));
        assert_eq!(inbox.claim_for_session("session-a", "run-a").len(), 1);
        assert!(inbox.ack_claim("session-a", "run-a"));

        let mut foreign = result("shared");
        foreign.session_id = Some("session-b".to_string());
        assert!(inbox.enqueue(foreign));
        assert!(!inbox.enqueue(result("shared")));
    }

    fn result_for_agent(task_id: &str, session_id: &str, agent_id: &str) -> BackgroundResult {
        let mut result = result_for_session(task_id, session_id);
        result.agent_id = Some(agent_id.to_string());
        result
    }

    /// subagent 的结果不得出现在 root 的待处理队列/快照里，也不得被 root 认领。
    #[test]
    fn agent_owned_result_is_invisible_to_root_claims() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_agent("bg_a", "session-a", "child-1")));

        assert!(
            !inbox.has_pending_for_session("session-a"),
            "agent 结果不得让 root continuation 就绪"
        );
        assert!(inbox.claim_for_session("session-a", "run-a").is_empty());
        assert!(inbox.snapshot_for_session("session-a").is_empty());

        // 只有归属的 (session, agent) 能认领，且认领即移除。
        let claimed = inbox.claim_agent_background_results("session-a", "child-1");
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].task_id, "bg_a");
        assert!(inbox
            .claim_agent_background_results("session-a", "child-1")
            .is_empty());
    }

    /// 分区按 (session_id, agent_id) 精确匹配：兄弟 agent 与跨 session 同名 agent 都拿不到。
    #[test]
    fn agent_partitions_are_isolated_by_session_and_agent() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_agent("bg_a1", "session-a", "child-1")));
        assert!(inbox.enqueue(result_for_agent("bg_b1", "session-a", "child-2")));
        assert!(inbox.enqueue(result_for_agent("bg_a2", "session-b", "child-1")));

        let first = inbox.claim_agent_background_results("session-a", "child-1");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].task_id, "bg_a1");
        // 兄弟 agent 的分区不受影响。
        assert_eq!(
            inbox.claim_agent_background_results("session-a", "child-2")[0].task_id,
            "bg_b1"
        );
        // 另一个 session 的同名 agent 分区仍在。
        assert_eq!(
            inbox.claim_agent_background_results("session-b", "child-1")[0].task_id,
            "bg_a2"
        );
    }

    /// 丢弃未消费结果，并把该 agent 记为已退出：迟到的结果一律不入队。
    #[test]
    fn discard_agent_partition_drops_unconsumed_and_late_results() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_agent("bg_a", "session-a", "child-1")));
        assert!(inbox.enqueue(result_for_agent("bg_b", "session-a", "child-1")));

        assert_eq!(
            inbox.discard_agent_background_results("session-a", "child-1"),
            2
        );
        assert!(inbox
            .claim_agent_background_results("session-a", "child-1")
            .is_empty());

        // 退出后到达的结果被丢弃（墓碑关闭 exit race，避免分区永久驻留）。
        assert!(!inbox.enqueue(result_for_agent("bg_late", "session-a", "child-1")));
        // 其他 agent 不受影响。
        assert!(inbox.enqueue(result_for_agent("bg_other", "session-a", "child-2")));
    }

    /// 全局快照（UI 的 GET /background/results）只暴露 root 结果；
    /// agent 结果不出现在任何 UI 可查询的快照中。
    #[test]
    fn snapshot_all_excludes_agent_results() {
        let mut inbox = BackgroundResultInbox::default();
        assert!(inbox.enqueue(result_for_session("bg_root", "session-a")));
        assert!(inbox.enqueue(result_for_agent("bg_child", "session-a", "child-1")));

        let all: Vec<String> = inbox
            .snapshot_all()
            .into_iter()
            .map(|r| r.task_id)
            .collect();
        assert_eq!(all, vec!["bg_root".to_string()]);
    }

    /// 路由判定：root 结果可唤醒 session continuation，agent 结果不可。
    #[tokio::test]
    async fn retain_reports_route_by_agent_ownership() {
        let inbox = RwLock::new(BackgroundResultInbox::default());
        let hub = crate::daemon::global_events::new_global_event_hub();
        let seq = AtomicU64::new(1);

        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_session("bg_root", "session-a"),
            )
            .await,
            Some(ResultRoute::Root)
        );
        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_agent("bg_child", "session-a", "child-1"),
            )
            .await,
            Some(ResultRoute::Agent)
        );
    }

    /// 空 agent_id 等同于「未填写归属」：与 inbox 的分区判定保持一致（归 root）。
    #[tokio::test]
    async fn blank_agent_id_is_routed_as_root() {
        let inbox = RwLock::new(BackgroundResultInbox::default());
        let hub = crate::daemon::global_events::new_global_event_hub();
        let seq = AtomicU64::new(1);

        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_agent("bg_blank", "session-a", ""),
            )
            .await,
            Some(ResultRoute::Root),
            "空 agent_id 与 inbox 的 root 分区判定必须一致，否则 root 永远不会被唤醒",
        );
    }

    /// agent 结果不广播全局事件；root 结果必须广播（防止两边都不发的假绿）。
    #[tokio::test]
    async fn agent_result_is_not_broadcast_to_global_hub() {
        let inbox = RwLock::new(BackgroundResultInbox::default());
        let hub = crate::daemon::global_events::new_global_event_hub();
        let mut rx = hub.subscribe();
        let seq = AtomicU64::new(1);

        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_agent("bg_child", "session-a", "child-1"),
            )
            .await,
            Some(ResultRoute::Agent)
        );
        assert!(
            rx.try_recv().is_err(),
            "subagent 结果不得广播到全局事件流（UI 消费端只按 session_id 过滤）"
        );

        assert_eq!(
            retain_and_broadcast_background_result(
                &inbox,
                &hub,
                &seq,
                result_for_session("bg_root", "session-a"),
            )
            .await,
            Some(ResultRoute::Root)
        );
        assert!(
            rx.try_recv().is_ok(),
            "root 结果必须广播（UI continuation observer 依赖它）"
        );
    }

    /// 全局约束：带 `agent_id` 的结果不得向 continuation scheduler 发送
    /// `BackgroundSchedulerEvent::ResultReady`；root 结果必须发送。
    #[tokio::test]
    async fn agent_result_does_not_send_result_ready_to_background_scheduler() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        let state = DaemonState::new(AppState::new(settings)).await;
        // 不启动 continuation scheduler，把 receiver 从 state 里取走独占观测发送点。
        let mut scheduler_rx = state
            .background_scheduler_rx
            .lock()
            .expect("background_scheduler_rx lock")
            .take()
            .expect("scheduler 启动前 receiver 必须仍留在 state 里");

        assert!(
            state
                .record_background_result(result_for_agent("bg_child", "session-a", "child-1"))
                .await,
            "subagent 结果仍必须被保留（只是不唤醒 root continuation）"
        );
        assert!(
            scheduler_rx.try_recv().is_err(),
            "subagent 结果不得发送 ResultReady（否则 root session 会被误唤醒）"
        );

        assert!(
            state
                .record_background_result(result_for_session("bg_root", "session-a"))
                .await
        );
        match scheduler_rx.try_recv() {
            Ok(crate::daemon::run_loop::BackgroundSchedulerEvent::ResultReady { session_id }) => {
                assert_eq!(session_id, "session-a");
            }
            other => panic!("root 结果必须发送 ResultReady，实际: {other:?}"),
        }
    }

    /// daemon 注入实现：按 (session, agent) 认领/丢弃，且 root 快照看不到。
    #[tokio::test]
    #[serial_test::serial]
    async fn daemon_agent_background_results_claim_is_scoped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.keep();
        let state = DaemonState::new(AppState::new(settings)).await;
        let source = DaemonAgentBackgroundResults {
            inbox: state.background_result_inbox.clone(),
            background_manager: state.background_manager.clone(),
        };

        state
            .record_background_result(result_for_agent("bg_child", "session-a", "child-1"))
            .await;

        use crate::teams::AgentBackgroundResults as _;
        let claimed = source.claim("session-a", "child-1").await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].task_id, "bg_child");
        assert!(source.claim("session-a", "child-2").await.is_empty());
        assert!(state
            .background_results_snapshot_for_session("session-a")
            .await
            .is_empty());
    }
}

// ── Session → worktree binding (project v1) ──────────────────────────────────

/// Shared map type for session → bound worktree path. std RwLock: critical
/// sections are a single HashMap op, never held across .await.
pub type SessionWorkdirs = Arc<std::sync::RwLock<HashMap<String, PathBuf>>>;

/// Bind `session_id` to a worktree path (multiple sessions may share one path).
pub(crate) fn bind_in(map: &SessionWorkdirs, session_id: &str, path: PathBuf) {
    map.write()
        .expect("session_workdirs lock poisoned")
        .insert(session_id.to_string(), path);
}

/// Remove a session's binding (the on-disk worktree is untouched).
pub(crate) fn unbind_in(map: &SessionWorkdirs, session_id: &str) {
    map.write()
        .expect("session_workdirs lock poisoned")
        .remove(session_id);
}

/// The session's bound worktree, or None (= main working_dir, current behavior).
pub(crate) fn workdir_of(map: &SessionWorkdirs, session_id: &str) -> Option<PathBuf> {
    map.read()
        .expect("session_workdirs lock poisoned")
        .get(session_id)
        .cloned()
}

/// All sessions bound to `path` (reverse lookup, e.g. before worktree removal).
pub(crate) fn sessions_of(map: &SessionWorkdirs, path: &std::path::Path) -> Vec<String> {
    map.read()
        .expect("session_workdirs lock poisoned")
        .iter()
        .filter(|(_, p)| p.as_path() == path)
        .map(|(sid, _)| sid.clone())
        .collect()
}

impl DaemonState {
    /// Bind `session_id` to a worktree path.
    pub fn bind_session_worktree(&self, session_id: &str, path: PathBuf) {
        bind_in(&self.session_workdirs, session_id, path);
    }

    /// Remove a session's binding (session falls back to the main working_dir).
    pub fn unbind_session_worktree(&self, session_id: &str) {
        unbind_in(&self.session_workdirs, session_id);
    }

    /// The session's bound worktree, or None (= main working_dir).
    pub fn session_workdir(&self, session_id: &str) -> Option<PathBuf> {
        workdir_of(&self.session_workdirs, session_id)
    }

    /// All sessions bound to `path` (used before removing a worktree).
    pub fn worktree_sessions(&self, path: &std::path::Path) -> Vec<String> {
        sessions_of(&self.session_workdirs, path)
    }

    /// Clear every session's worktree binding pointing at `path` (in-memory map
    /// and persisted `metadata["worktree"]`). Used when the worktree directory
    /// is removed (e.g. `DELETE /worktrees` or an agent running
    /// `git worktree remove`): bound sessions return to their project root.
    pub async fn unbind_sessions_for_worktree(&self, path: &std::path::Path) {
        let mut managers = vec![self.session_manager.clone()];
        for root in self.projects.registered_roots() {
            managers.push(self.session_manager_for_project(&root).await);
        }
        for mgr in managers {
            if let Ok(sessions) = mgr.list().await {
                for info in sessions {
                    let Some(wt) = info.worktree else { continue };
                    if Path::new(&wt.path) == path {
                        let _ = mgr.set_metadata(&info.id, "worktree", None).await;
                        self.unbind_session_worktree(&info.id);
                    }
                }
            }
        }
    }

    /// Drop worktree bindings whose directory no longer exists on disk (e.g.
    /// removed out-of-band by the agent via `git worktree remove` or a shell
    /// command). Mutates the caller's session list in place so the response
    /// reflects the cleared binding, and persists the unbind so the heal is
    /// one-time.
    pub async fn prune_missing_worktrees(
        &self,
        mgr: &MemorySessionManager,
        sessions: &mut [crate::context::memory_session::SessionInfo],
    ) {
        for s in sessions.iter_mut() {
            let Some(wt) = s.worktree.clone() else {
                continue;
            };
            if !Path::new(&wt.path).exists() {
                let _ = mgr.set_metadata(&s.id, "worktree", None).await;
                self.unbind_session_worktree(&s.id);
                s.worktree = None;
            }
        }
    }

    /// The session's event sequence counter (get-or-create, starts at 1).
    ///
    /// Shared by every `DaemonEventSink` the session spawns, so `SessionEvent`
    /// `.seq` keeps increasing across runs of one session and clients can
    /// dedup/order by seq alone.
    pub fn session_seq_counter(&self, session_id: &str) -> Arc<AtomicU64> {
        {
            let counters = self
                .session_seq_counters
                .read()
                .expect("session_seq_counters lock poisoned");
            if let Some(counter) = counters.get(session_id) {
                return Arc::clone(counter);
            }
        }
        Arc::clone(
            self.session_seq_counters
                .write()
                .expect("session_seq_counters lock poisoned")
                .entry(session_id.to_string())
                .or_insert_with(|| Arc::new(AtomicU64::new(1))),
        )
    }

    /// Lazily-created per-session replay buffer, mirroring `session_seq_counter`.
    /// Publish call sites (`DaemonEventSink`, `RootToolPort`) dual-write into
    /// it. `pub` so integration tests can build a sink over the real buffer
    /// and exercise `after=` replay end-to-end.
    pub fn session_buffer(
        &self,
        session_id: &str,
    ) -> Arc<std::sync::RwLock<crate::daemon::run_loop::SessionEventBuffer>> {
        let capacity = self.event_buffer_capacity();
        let mut map = self
            .session_buffers
            .write()
            .expect("session_buffers lock poisoned");
        map.entry(session_id.to_string())
            .or_insert_with(|| {
                Arc::new(std::sync::RwLock::new(
                    crate::daemon::run_loop::SessionEventBuffer::new(capacity),
                ))
            })
            .clone()
    }

    pub fn event_buffer_capacity(&self) -> usize {
        self.app_state.settings.daemon.event_buffer_capacity
    }

    // ── Multi-project routing ────────────────────────────────────────────────

    /// Session manager for a project root (get-or-create; runs `load_index`
    /// on first creation so historical sessions are visible). The main
    /// project returns the primary `session_manager`.
    pub async fn session_manager_for_project(&self, root: &Path) -> MemorySessionManager {
        if *root == self.projects.main_root() {
            return self.session_manager.clone();
        }
        {
            let map = self.project_session_managers.read().await;
            if let Some(mgr) = map.get(root) {
                return mgr.clone();
            }
        }
        let mgr = MemorySessionManager::with_project_root(root.to_path_buf());
        if let Err(e) = mgr.load_index().await {
            tracing::warn!(error = %e, root = %root.display(), "project session load_index failed");
        }
        let mut map = self.project_session_managers.write().await;
        // Double-check: a concurrent creator may have won the race; its
        // instance is equally valid and already warmed.
        map.entry(root.to_path_buf()).or_insert(mgr).clone()
    }

    /// The project root a session belongs to: its `project_path`, or the main
    /// project when unset (legacy sessions).
    pub fn session_project_root(
        &self,
        session: &crate::context::memory_session::Session,
    ) -> PathBuf {
        session
            .project_path
            .clone()
            .unwrap_or_else(|| self.projects.main_root())
    }

    /// Find a session across all project managers. Returns the owning manager
    /// together with the session; callers capture the manager so subsequent
    /// saves keep landing in the same store even if the project is
    /// unregistered mid-run.
    pub async fn resolve_session(
        &self,
        session_id: &str,
    ) -> Option<(
        MemorySessionManager,
        crate::context::memory_session::Session,
    )> {
        if let Ok(Some(s)) = self.session_manager.load(session_id).await {
            return Some((self.session_manager.clone(), s));
        }
        for root in self.projects.registered_roots() {
            let mgr = self.session_manager_for_project(&root).await;
            if let Ok(Some(s)) = mgr.load(session_id).await {
                return Some((mgr, s));
            }
        }
        None
    }

    /// Resolve session permission override, then project mode, then the default.
    pub async fn effective_permission(
        &self,
        session_id: &str,
    ) -> crate::permissions::PermissionModeEntry {
        if let Some((_, session)) = self.resolve_session(session_id).await {
            if let Some(permission) = session.permission_override {
                return permission;
            }
        }
        let root = self.effective_session_root(session_id).await;
        self.permission_modes.get(&root)
    }

    /// Resolve the session's model selection without mutating global settings.
    pub async fn resolve_session_model(
        &self,
        session_id: &str,
    ) -> anyhow::Result<crate::config::Settings> {
        let mut global = {
            self.settings_handle
                .read()
                .expect("settings lock poisoned")
                .clone()
        };
        global.models.session_model = Some(global.models.main.clone());
        let Some((_, session)) = self.resolve_session(session_id).await else {
            return Ok(global);
        };
        let Some(model_override) = session.model_override else {
            return Ok(global);
        };
        let Some(endpoint) = self
            .catalog
            .resolve_endpoint(&global, &model_override.provider, &model_override.model)
            .await
        else {
            tracing::warn!(
                session_id,
                provider = %model_override.provider,
                model = %model_override.model,
                "session model override is unavailable"
            );
            anyhow::bail!(
                "session model override '{}/{}' is unavailable; refresh the model catalog or select it again",
                model_override.provider,
                model_override.model
            );
        };

        let mut resolved = global;
        resolved.models.main = endpoint;
        resolved
            .models
            .providers
            .retain(|provider, _| *provider == model_override.provider);
        resolved.models.active_model = Some(model_override);
        resolved.models.session_model = Some(resolved.models.main.clone());
        Ok(resolved)
    }

    /// The session's effective working root: bound worktree > the session's
    /// project root > the main working_dir. This is the single source of
    /// truth for tool path resolution AND permission-policy rooting — the two
    /// must never diverge (a relative path is validated against the policy
    /// root and executed against the workdir).
    pub async fn effective_session_root(&self, session_id: &str) -> PathBuf {
        if let Some(wd) = self.session_workdir(session_id) {
            return wd;
        }
        if let Some((_mgr, session)) = self.resolve_session(session_id).await {
            if let Some(p) = session.project_path {
                return p;
            }
        }
        self.projects.main_root()
    }

    /// Checkpoint handles for a project root (get-or-create). The main
    /// project returns the tool registry's handles so existing snapshots and
    /// the `checkpoint`/`undo` tools keep working unchanged.
    pub fn checkpoints_for_project(&self, root: &Path) -> ProjectCheckpointHandles {
        if *root == self.projects.main_root() {
            return (
                Arc::clone(&self.checkpoint_manager),
                Arc::clone(&self.checkpoint_store),
            );
        }
        if let Some(pair) = self
            .project_checkpoints
            .read()
            .expect("project_checkpoints lock poisoned")
            .get(root)
        {
            return pair.clone();
        }
        let keep_n = self.app_state.settings.agent.checkpoint.keep_n;
        let store = Arc::new(CheckpointStore::with_keep_n(root.to_path_buf(), keep_n));
        let manager = Arc::new(CheckpointManager::new(store.clone()));
        self.project_checkpoints
            .write()
            .expect("project_checkpoints lock poisoned")
            .entry(root.to_path_buf())
            .or_insert((manager, store))
            .clone()
    }
}

/// 构造飞书 connector 的 factory（`None` = 本构建/本配置无法启动它）。
///
/// 凭证解析失败只 warn 并返回 `None`：spec 明确要求凭证缺失不致命，daemon
/// 必须继续正常服务，`status()` 仍报 `enabled=true, connected=false`。
fn feishu_connector_factory(
    cfg: &crate::config::services::FeishuConnectorConfig,
) -> Option<crate::daemon::connectors::ConnectorFactory> {
    #[cfg(not(feature = "connector-feishu"))]
    {
        let _ = cfg;
        tracing::warn!("feishu connector enabled but this build lacks feature `connector-feishu`");
        None
    }
    #[cfg(feature = "connector-feishu")]
    {
        use crate::daemon::connectors::feishu::endpoint::resolve_ref;
        let app_id = cfg.app_id_ref.as_deref().and_then(|r| resolve_ref(r).ok());
        let app_secret = cfg
            .app_secret_ref
            .as_deref()
            .and_then(|r| resolve_ref(r).ok());
        let (Some(app_id), Some(app_secret)) = (app_id, app_secret) else {
            tracing::warn!("feishu connector: app_id_ref/app_secret_ref unresolved; not starting");
            return None;
        };
        let api_base = cfg.api_base.clone();
        Some(Arc::new(
            move |ctx: Arc<crate::daemon::connectors::context::ConnectorContext>| {
                crate::daemon::connectors::feishu::FeishuConnector::new(
                    ctx.runtime.clone(),
                    app_id.clone(),
                    app_secret.clone(),
                    api_base.clone(),
                ) as Arc<dyn crate::daemon::connectors::ImConnector>
            },
        ))
    }
}

/// 规范化 JSON 指纹：字段顺序固定、列表排序、map 走有序映射。
fn connector_config_fingerprint_of(cfg: &crate::config::services::FeishuConnectorConfig) -> String {
    let mut allow_users = cfg.allow_users.clone();
    allow_users.sort();
    let mut allow_chats = cfg.allow_chats.clone();
    allow_chats.sort();
    let mut admin_users = cfg.admin_users.clone();
    admin_users.sort();
    let display_names: std::collections::BTreeMap<&str, &str> = cfg
        .display_names
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    // `None` 与显式 `propose` 运行时语义一致 → 归一，避免无意义重连。
    let permission_mode = cfg
        .permission_mode
        .unwrap_or(crate::config::agent::RootPermissionMode::Propose);
    let normalized = serde_json::json!({
        "enabled": cfg.enabled,
        "app_id_ref": cfg.app_id_ref,
        "app_secret_ref": cfg.app_secret_ref,
        "allow_users": allow_users,
        "allow_chats": allow_chats,
        "admin_users": admin_users,
        "display_names": display_names,
        "permission_mode": permission_mode,
        "api_base": cfg.api_base,
    });
    serde_json::to_string(&normalized).unwrap_or_default()
}

/// 一次 settings 热重载要派发哪些动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SettingsChangeDecision {
    pub(crate) reload_mcp: bool,
    pub(crate) reconcile_connectors: bool,
}

/// 两个指纹各自独立比较：任一变化都要派发，绝不互相吞并。
pub(crate) fn settings_change_decision(
    previous: &crate::config::Settings,
    next: &crate::config::Settings,
) -> SettingsChangeDecision {
    SettingsChangeDecision {
        reload_mcp: crate::mcp::mcp_config_fingerprint(previous)
            != crate::mcp::mcp_config_fingerprint(next),
        reconcile_connectors: DaemonState::connector_config_fingerprint(previous)
            != DaemonState::connector_config_fingerprint(next),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_workdirs_bind_query_unbind() {
        let map: SessionWorkdirs = Arc::new(std::sync::RwLock::new(HashMap::new()));
        bind_in(&map, "s1", PathBuf::from("/repo/.worktrees/a"));
        bind_in(&map, "s2", PathBuf::from("/repo/.worktrees/a"));
        bind_in(&map, "s3", PathBuf::from("/repo/.worktrees/b"));

        assert_eq!(
            workdir_of(&map, "s1").unwrap(),
            PathBuf::from("/repo/.worktrees/a")
        );
        assert!(workdir_of(&map, "nobody").is_none());

        let mut sessions = sessions_of(&map, std::path::Path::new("/repo/.worktrees/a"));
        sessions.sort();
        assert_eq!(sessions, vec!["s1".to_string(), "s2".to_string()]);

        unbind_in(&map, "s1");
        assert!(workdir_of(&map, "s1").is_none());
        assert_eq!(
            sessions_of(&map, std::path::Path::new("/repo/.worktrees/a")),
            vec!["s2".to_string()]
        );
    }

    fn session_model_settings(root: &Path) -> crate::config::Settings {
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = root.to_path_buf();
        settings.models.main.name = "global-model".to_string();
        settings.models.main.base_url = Some("https://global.example".to_string());
        settings.models.providers.insert(
            "zhipu".to_string(),
            crate::config::models::ProviderGroup {
                display_name: None,
                base_url: "https://open.bigmodel.cn/api/paas/v4".to_string(),
                api_key: Some("group-key".to_string()),
                protocol: Some("openai".to_string()),
                models: vec![crate::config::models::ProviderModel {
                    name: "glm-5.3-flash".to_string(),
                    profile_key: None,
                    tier: None,
                    api_key: Some("model-key".to_string()),
                    base_url: None,
                    context_window: Some(128_000),
                    temperature: Some(0.2),
                }],
            },
        );
        settings
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn resolve_session_model_applies_override_without_global_write() {
        let temp = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let settings = session_model_settings(temp.path());
        let previous_home = std::env::var_os("WGENTY_HOME");
        std::env::set_var("WGENTY_HOME", fake_home.path());
        let run = async {
            let state = DaemonState::new(AppState::new(settings)).await;
            let model_override = crate::config::models::ActiveModelRef {
                provider: "zhipu".to_string(),
                model: "glm-5.3-flash".to_string(),
            };
            let session = crate::context::memory_session::Session::with_id("override", None)
                .with_model_override(model_override.clone());
            state.session_manager.save(&session).await.unwrap();

            let resolved = state
                .resolve_session_model("override")
                .await
                .expect("configured override resolves");
            assert_eq!(resolved.models.main.name, "glm-5.3-flash");
            assert_eq!(
                resolved.models.main.base_url.as_deref(),
                Some("https://open.bigmodel.cn/api/paas/v4")
            );
            assert_eq!(resolved.models.main.api_key.as_deref(), Some("model-key"));
            assert_eq!(resolved.models.active_model, Some(model_override));

            {
                let global = state.settings_handle.read().expect("settings lock");
                assert_eq!(global.models.main.name, "global-model");
                assert!(global.models.active_model.is_none());
            }

            let plain = crate::context::memory_session::Session::with_id("plain", None);
            state.session_manager.save(&plain).await.unwrap();
            let resolved = state
                .resolve_session_model("plain")
                .await
                .expect("session without override uses global settings");
            assert_eq!(resolved.models.main.name, "global-model");
            assert_eq!(
                resolved.models.main.base_url.as_deref(),
                Some("https://global.example")
            );
            assert!(resolved.models.active_model.is_none());
        }
        .await;
        match previous_home {
            Some(value) => std::env::set_var("WGENTY_HOME", value),
            None => std::env::remove_var("WGENTY_HOME"),
        }
        run
    }

    #[tokio::test]
    async fn spawned_tier_model_stays_inside_session_override_provider() {
        let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
        async fn mock_chat(
            axum::extract::State(tx): axum::extract::State<
                tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
            >,
            axum::Json(request): axum::Json<serde_json::Value>,
        ) -> (
            [(axum::http::header::HeaderName, &'static str); 1],
            &'static str,
        ) {
            let _ = tx.send(request);
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "data: {\"id\":\"mock\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":null}]}\n\n\
                 data: {\"id\":\"mock\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                 data: [DONE]\n\n",
            )
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local model mock");
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new()
                    .route("/v1/chat/completions", axum::routing::post(mock_chat))
                    .with_state(request_tx),
            )
            .await
            .unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let mut settings = session_model_settings(temp.path());
        let base_url = format!("http://{address}/v1");
        let provider_model = |name: &str, tier| crate::config::models::ProviderModel {
            name: name.to_string(),
            profile_key: None,
            tier,
            api_key: Some("test-key".to_string()),
            base_url: None,
            context_window: None,
            temperature: None,
        };
        for (provider, models) in [
            (
                "a-provider",
                vec![provider_model(
                    "cross-provider-light",
                    Some(crate::config::models::ModelTier::Light),
                )],
            ),
            (
                "z-provider",
                vec![
                    provider_model("session-main", None),
                    provider_model(
                        "session-light",
                        Some(crate::config::models::ModelTier::Light),
                    ),
                ],
            ),
        ] {
            settings.models.providers.insert(
                provider.to_string(),
                crate::config::models::ProviderGroup {
                    display_name: None,
                    base_url: base_url.clone(),
                    api_key: Some("test-key".to_string()),
                    protocol: Some("openai".to_string()),
                    models,
                },
            );
        }
        settings.models.routing.llm_fallback = false;
        let state = Arc::new(DaemonState::new(AppState::new(settings)).await);
        state.start_background_continuation_scheduler();
        state
            .session_manager
            .save(
                &crate::context::memory_session::Session::with_id("tier-session", None)
                    .with_model_override(crate::config::models::ActiveModelRef {
                        provider: "z-provider".to_string(),
                        model: "session-main".to_string(),
                    }),
            )
            .await
            .unwrap();
        let root = state.root_context("tier-session").await.unwrap();
        let context = crate::agent::ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("tier-scope-test"),
            origin_turn_id: Some("tier-scope-turn"),
            workdir: Some(temp.path()),
            effective_mode: crate::sandbox::EffectiveMode::Yolo,
            checkpoint: None,
        };

        let output = state
            .tool_registry
            .execute_with_context(
                &context,
                "task",
                serde_json::json!({
                    "description": "verify provider scope",
                    "prompt": "return a short response",
                    "use_small_model": true
                }),
            )
            .await
            .expect("spawn real child");
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
            .await
            .expect("child reaches local model mock")
            .expect("model request");
        assert_eq!(request["model"], "session-light");

        if let Some(child_id) = output.metadata.get("child_id").and_then(|id| id.as_str()) {
            let _ = state
                .coordinator
                .cancel_subtree(&root, crate::agent::AgentId::new(child_id.to_string()))
                .await;
        }
        root.cancellation.cancel();
        server.abort();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn resolve_session_model_sets_session_model_on_all_paths() {
        let temp = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("WGENTY_HOME");
        std::env::set_var("WGENTY_HOME", fake_home.path());
        let run = async {
            let state = DaemonState::new(AppState::new(session_model_settings(temp.path()))).await;
            let missing = state.resolve_session_model("missing").await.unwrap();
            assert_eq!(
                missing
                    .models
                    .session_model
                    .as_ref()
                    .map(|endpoint| endpoint.name.as_str()),
                Some("global-model")
            );

            let plain = crate::context::memory_session::Session::with_id("plain-all-paths", None);
            state.session_manager.save(&plain).await.unwrap();
            let plain = state
                .resolve_session_model("plain-all-paths")
                .await
                .unwrap();
            assert_eq!(
                plain
                    .models
                    .session_model
                    .as_ref()
                    .map(|endpoint| endpoint.name.as_str()),
                Some("global-model")
            );

            let model_override = crate::config::models::ActiveModelRef {
                provider: "zhipu".to_string(),
                model: "glm-5.3-flash".to_string(),
            };
            let session =
                crate::context::memory_session::Session::with_id("override-all-paths", None)
                    .with_model_override(model_override);
            state.session_manager.save(&session).await.unwrap();
            let resolved = state
                .resolve_session_model("override-all-paths")
                .await
                .unwrap();
            assert_eq!(
                resolved
                    .models
                    .session_model
                    .as_ref()
                    .map(|endpoint| endpoint.name.as_str()),
                Some("glm-5.3-flash")
            );
            assert_eq!(resolved.models.main.name, "glm-5.3-flash");

            let global = state.settings_handle.read().unwrap();
            assert!(global.models.session_model.is_none());
            assert_eq!(global.models.main.name, "global-model");
        }
        .await;
        match previous_home {
            Some(value) => std::env::set_var("WGENTY_HOME", value),
            None => std::env::remove_var("WGENTY_HOME"),
        }
        run
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn resolve_session_model_fails_closed_for_unknown_override() {
        let server = crate::daemon::catalog::test_support::MockCatalogServer::start(500, &[]).await;
        let temp = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let mut settings = session_model_settings(temp.path());
        settings.models.providers.get_mut("zhipu").unwrap().base_url = server.base_url.clone();
        let previous_home = std::env::var_os("WGENTY_HOME");
        std::env::set_var("WGENTY_HOME", fake_home.path());
        let run = async {
            let state = DaemonState::new(AppState::new(settings)).await;
            let session = crate::context::memory_session::Session::with_id("invalid", None)
                .with_model_override(crate::config::models::ActiveModelRef {
                    provider: "zhipu".to_string(),
                    model: "missing-model".to_string(),
                });
            state.session_manager.save(&session).await.unwrap();

            let error = state
                .resolve_session_model("invalid")
                .await
                .expect_err("unavailable override must not fall back to global settings");
            let message = error.to_string();
            assert!(message.contains("zhipu/missing-model"), "{message}");
        }
        .await;
        match previous_home {
            Some(value) => std::env::set_var("WGENTY_HOME", value),
            None => std::env::remove_var("WGENTY_HOME"),
        }
        run
    }

    #[test]
    fn connector_fingerprint_ignores_irrelevant_settings_and_detects_enable_flip() {
        let a = crate::config::Settings::default();
        let b = a.clone();
        assert_eq!(
            DaemonState::connector_config_fingerprint(&a),
            DaemonState::connector_config_fingerprint(&b)
        );

        let mut enabled = a.clone();
        enabled.integrations.connectors.feishu.enabled = true;
        assert_ne!(
            DaemonState::connector_config_fingerprint(&a),
            DaemonState::connector_config_fingerprint(&enabled)
        );

        let mut other = a.clone();
        other.integrations.connectors.feishu.allow_users = vec!["ou_alice".into()];
        assert_ne!(
            DaemonState::connector_config_fingerprint(&a),
            DaemonState::connector_config_fingerprint(&other)
        );

        // 与 connector 无关的改动不改指纹
        let mut unrelated = a.clone();
        unrelated.models.main.name = "other-model".into();
        assert_eq!(
            DaemonState::connector_config_fingerprint(&a),
            DaemonState::connector_config_fingerprint(&unrelated)
        );
    }

    #[test]
    fn settings_change_decision_dispatches_on_connector_change_even_when_mcp_fingerprint_is_unchanged(
    ) {
        // 直接测双指纹判定函数，不依赖文件系统 watcher 线程
        let base = crate::config::Settings::default();
        let mut next = base.clone();
        next.integrations.connectors.feishu.enabled = true;
        let decision = crate::daemon::state::settings_change_decision(&base, &next);
        assert!(!decision.reload_mcp, "MCP config unchanged");
        assert!(
            decision.reconcile_connectors,
            "connector config changed → must dispatch"
        );

        // MCP 改动也照旧派发
        let mut mcp = base.clone();
        mcp.integrations
            .mcp_servers
            .push(crate::config::McpConfig::codegraph_for_project(
                std::path::Path::new("/tmp/other-project"),
            ));
        let decision = crate::daemon::state::settings_change_decision(&base, &mcp);
        assert!(decision.reload_mcp);
        assert!(!decision.reconcile_connectors);

        // 都不变 → 什么都不做
        let decision = crate::daemon::state::settings_change_decision(&base, &base);
        assert!(!decision.reload_mcp && !decision.reconcile_connectors);
    }

    #[test]
    fn settings_change_decision_dispatches_both_when_both_fingerprints_change() {
        let base = crate::config::Settings::default();
        let mut both = base.clone();
        both.integrations.connectors.feishu.enabled = true;
        both.integrations
            .mcp_servers
            .push(crate::config::McpConfig::codegraph_for_project(
                std::path::Path::new("/tmp/other-project"),
            ));
        let decision = crate::daemon::state::settings_change_decision(&base, &both);
        assert!(decision.reload_mcp, "MCP changed → must dispatch");
        assert!(
            decision.reconcile_connectors,
            "connector changed → must dispatch too (neither fingerprint may swallow the other)"
        );
    }

    #[test]
    fn connector_fingerprint_normalizes_none_permission_mode_to_propose() {
        let mut implicit = crate::config::Settings::default();
        implicit.integrations.connectors.feishu.enabled = true;
        implicit.integrations.connectors.feishu.permission_mode = None;

        let mut explicit = implicit.clone();
        explicit.integrations.connectors.feishu.permission_mode =
            Some(crate::config::agent::RootPermissionMode::Propose);

        assert_eq!(
            DaemonState::connector_config_fingerprint(&implicit),
            DaemonState::connector_config_fingerprint(&explicit),
            "`permission_mode: None` and an explicit `propose` are the same at runtime → \
             no spurious reconnect"
        );

        let mut yolo = implicit.clone();
        yolo.integrations.connectors.feishu.permission_mode =
            Some(crate::config::agent::RootPermissionMode::Yolo);
        assert_ne!(
            DaemonState::connector_config_fingerprint(&implicit),
            DaemonState::connector_config_fingerprint(&yolo)
        );
    }

    #[test]
    fn connector_fingerprint_ignores_allowlist_and_display_name_order() {
        let mut a = crate::config::Settings::default();
        {
            let feishu = &mut a.integrations.connectors.feishu;
            feishu.allow_users = vec!["ou_a".into(), "ou_b".into()];
            feishu.allow_chats = vec!["oc_1".into(), "oc_2".into()];
            feishu.display_names.insert("ou_a".into(), "Alice".into());
            feishu.display_names.insert("ou_b".into(), "Bob".into());
        }
        let mut b = a.clone();
        b.integrations.connectors.feishu.allow_users.reverse();
        b.integrations.connectors.feishu.allow_chats.reverse();
        assert_eq!(
            DaemonState::connector_config_fingerprint(&a),
            DaemonState::connector_config_fingerprint(&b)
        );

        // api_base 改了**必须**重连（不排除在指纹外）。
        b.integrations.connectors.feishu.api_base = Some("https://open.larksuite.com".into());
        assert_ne!(
            DaemonState::connector_config_fingerprint(&a),
            DaemonState::connector_config_fingerprint(&b)
        );
    }

    /// 改动 `admin_users` 必须让指纹变化（→ settings watcher 触发
    /// `reconcile_connectors` 热重启 → 新 `IdentityMap` 生效）；仅顺序变化
    /// 不重连（与 `allow_users` 同样的规范化规则）。
    #[test]
    fn connector_fingerprint_detects_admin_users_change_and_is_order_stable() {
        let mut base = crate::config::Settings::default();
        base.integrations.connectors.feishu.admin_users = vec!["ou_a".into(), "ou_b".into()];

        let mut reversed = base.clone();
        reversed
            .integrations
            .connectors
            .feishu
            .admin_users
            .reverse();
        assert_eq!(
            DaemonState::connector_config_fingerprint(&base),
            DaemonState::connector_config_fingerprint(&reversed),
            "admin_users 排序后参与指纹 → 仅顺序变化不得触发重连"
        );

        let mut extended = base.clone();
        extended.integrations.connectors.feishu.admin_users =
            vec!["ou_a".into(), "ou_b".into(), "ou_c".into()];
        assert_ne!(
            DaemonState::connector_config_fingerprint(&base),
            DaemonState::connector_config_fingerprint(&extended),
            "admin_users 变化必须让指纹变化（否则改名单不会热重启）"
        );

        let mut emptied = base.clone();
        emptied.integrations.connectors.feishu.admin_users.clear();
        assert_ne!(
            DaemonState::connector_config_fingerprint(&base),
            DaemonState::connector_config_fingerprint(&emptied),
            "清空 admin_users 同样是名单变化"
        );
    }

    async fn connector_test_state(
        temp: &tempfile::TempDir,
        configure: impl FnOnce(&mut crate::config::Settings),
    ) -> Arc<DaemonState> {
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        configure(&mut settings);
        let app = crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        Arc::new(DaemonState::new(app).await)
    }

    #[tokio::test]
    async fn start_connectors_with_default_settings_reports_disabled_feishu_and_starts_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let state = connector_test_state(&temp, |_| {}).await;
        state.start_connectors();
        state.start_connectors(); // idempotent
        tokio::task::yield_now().await;
        assert!(!state.connectors.is_running("feishu").await);
        let status = state.connectors.status().await;
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].platform, "feishu");
        assert!(!status[0].enabled);
        assert!(!status[0].connected);
        assert!(status[0].last_error.is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn enabled_feishu_without_resolvable_credentials_warns_and_never_starts() {
        let temp = tempfile::tempdir().unwrap();
        let state = connector_test_state(&temp, |settings| {
            let feishu = &mut settings.integrations.connectors.feishu;
            feishu.enabled = true;
            feishu.app_id_ref = Some("env:WGENTY_TEST_MISSING_APP_ID".into());
            feishu.app_secret_ref = Some("env:WGENTY_TEST_MISSING_SECRET".into());
        })
        .await;
        state.start_connectors();
        tokio::task::yield_now().await;
        assert!(!state.connectors.is_running("feishu").await);
        let status = state.connectors.status_of("feishu").await.expect("status");
        assert!(status.enabled);
        assert!(!status.connected);
        assert!(status.last_error.is_none());
    }

    #[tokio::test]
    async fn reconcile_connectors_follows_the_live_settings_handle() {
        let temp = tempfile::tempdir().unwrap();
        let state = connector_test_state(&temp, |_| {}).await;
        state.start_connectors();
        tokio::task::yield_now().await;
        assert!(!state.connectors.status_of("feishu").await.unwrap().enabled);

        // 热重载：settings_handle 里把 enabled 翻成 true（凭证缺失 → 不启动，
        // 但 status 必须反映新的 desired 状态）。
        {
            let mut settings = state.settings_handle.read().unwrap().clone();
            settings.integrations.connectors.feishu.enabled = true;
            *state.settings_handle.write().unwrap() = settings;
        }
        state.reconcile_connectors().await;
        state.reconcile_connectors().await; // idempotent
        let status = state.connectors.status_of("feishu").await.expect("status");
        assert!(status.enabled);
        assert!(!state.connectors.is_running("feishu").await);

        // 翻回 false → desired 立即反映，仍无任务。
        {
            let mut settings = state.settings_handle.read().unwrap().clone();
            settings.integrations.connectors.feishu.enabled = false;
            *state.settings_handle.write().unwrap() = settings;
        }
        state.reconcile_connectors().await;
        assert!(!state.connectors.status_of("feishu").await.unwrap().enabled);
        state.connectors.shutdown_all().await;
    }

    #[cfg(feature = "connector-feishu")]
    #[tokio::test]
    #[serial_test::serial]
    async fn connector_specs_resolve_credentials_into_a_factory_only_when_enabled() {
        let temp = tempfile::tempdir().unwrap();
        // 未启用：spec 仍存在（status 需要），但没有 factory。
        let disabled = connector_test_state(&temp, |_| {}).await;
        let settings = disabled.settings_handle.read().unwrap().clone();
        let specs = disabled.connector_specs(&settings);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].platform, "feishu");
        assert!(!specs[0].enabled);
        assert!(specs[0].factory.is_none());

        // 启用 + 凭证可解析：factory 就绪。
        std::env::set_var("WGENTY_TEST_FEISHU_APP_ID", "cli_test_app");
        std::env::set_var("WGENTY_TEST_FEISHU_APP_SECRET", "cli_test_secret");
        let enabled = connector_test_state(&temp, |settings| {
            let feishu = &mut settings.integrations.connectors.feishu;
            feishu.enabled = true;
            feishu.app_id_ref = Some("env:WGENTY_TEST_FEISHU_APP_ID".into());
            feishu.app_secret_ref = Some("env:WGENTY_TEST_FEISHU_APP_SECRET".into());
        })
        .await;
        let settings = enabled.settings_handle.read().unwrap().clone();
        let specs = enabled.connector_specs(&settings);
        assert!(specs[0].enabled);
        assert!(
            specs[0].factory.is_some(),
            "resolvable refs must yield a factory"
        );
        std::env::remove_var("WGENTY_TEST_FEISHU_APP_ID");
        std::env::remove_var("WGENTY_TEST_FEISHU_APP_SECRET");
    }

    #[tokio::test]
    async fn build_context_only_knows_known_platforms_and_maps_settings() {
        let temp = tempfile::tempdir().unwrap();
        let state = connector_test_state(&temp, |settings| {
            let feishu = &mut settings.integrations.connectors.feishu;
            feishu.allow_users = vec!["ou_alice".into()];
            feishu.allow_chats = vec!["oc_team".into()];
            feishu
                .display_names
                .insert("ou_alice".into(), "Alice".into());
            feishu.permission_mode = Some(crate::config::agent::RootPermissionMode::Propose);
        })
        .await;
        assert!(
            crate::daemon::connectors::build_context("unknown", &state).is_none(),
            "unknown platforms must not get a context"
        );
        let ctx = crate::daemon::connectors::build_context("feishu", &state).expect("feishu ctx");
        assert_eq!(ctx.platform, "feishu");
        assert_eq!(
            ctx.permission_mode,
            Some(crate::config::agent::RootPermissionMode::Propose)
        );
        assert_eq!(ctx.identity.display_name("ou_alice"), "Alice");
        // The runtime state handed to the connector is the one status() reads.
        ctx.runtime.mark_connected();
        assert!(ctx
            .runtime
            .connected
            .load(std::sync::atomic::Ordering::SeqCst));
        assert!(crate::daemon::connectors::build_context("feishu", &state).is_some());
    }

    /// 回归（config 热生效）：`ConnectorSpec.fingerprint` 必须随 live settings
    /// 变化——改 `allow_users` 后重新 `connector_specs()` 得到的指纹必须不同，
    /// 否则 `reconcile` 无从判断"该重启运行中的 connector"，改白名单不生效。
    #[tokio::test]
    async fn feishu_spec_fingerprint_changes_when_allow_users_changes() {
        let temp = tempfile::tempdir().unwrap();
        let state = connector_test_state(&temp, |settings| {
            let feishu = &mut settings.integrations.connectors.feishu;
            feishu.enabled = true;
            feishu.allow_users = vec!["ou_alice".into()];
        })
        .await;
        let before = state.connector_specs(&state.settings_handle.read().unwrap().clone());

        // 热改 live settings（= settings.json 被外部编辑器改动 → watcher 写入
        // settings_handle → reconcile）——这里是同一个 settings_handle。
        {
            let mut settings = state.settings_handle.read().unwrap().clone();
            settings.integrations.connectors.feishu.allow_users = vec!["ou_bob".into()];
            *state.settings_handle.write().unwrap() = settings;
        }
        let after = state.connector_specs(&state.settings_handle.read().unwrap().clone());

        assert_eq!(before.len(), 1);
        assert_eq!(after.len(), 1);
        assert_eq!(before[0].platform, "feishu");
        assert!(
            !before[0].fingerprint.is_empty(),
            "feishu spec must carry a non-empty fingerprint"
        );
        assert_ne!(
            before[0].fingerprint, after[0].fingerprint,
            "changing allow_users in live settings must change the spec fingerprint"
        );

        // 指纹本身不敏感于列表顺序（allow_users 排序后参与指纹）。
        let before_sorted = state.connector_specs(&{
            let mut s = state.settings_handle.read().unwrap().clone();
            s.integrations.connectors.feishu.allow_users = vec!["ou_bob".into(), "ou_carol".into()];
            s
        });
        let before_reordered = state.connector_specs(&{
            let mut s = state.settings_handle.read().unwrap().clone();
            s.integrations.connectors.feishu.allow_users = vec!["ou_carol".into(), "ou_bob".into()];
            s
        });
        assert_eq!(
            before_sorted[0].fingerprint, before_reordered[0].fingerprint,
            "the fingerprint must be stable under allow_users reordering"
        );
    }
}
