//! API request/response models for the daemon HTTP API.

use crate::api::ChatMessage;
use crate::config::agent::RootPermissionMode;
use crate::context::memory_session::SessionMessage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ── Health ───────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

// ── Config ───────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct ConfigResponse {
    pub model: String,
    pub api_base: String,
    pub max_tokens: usize,
    pub timeout: u64,
    pub streaming: bool,
    /// Model context window (tokens) — clients render context-usage bars
    /// against it (mirrors `settings.models.context_window` in the TUI).
    pub context_window: usize,
}

/// `PUT /api/v1/config` — partial update of transport-level settings. All
/// fields optional; only provided fields are written. Sensitive fields
/// (api_key/appkey) are intentionally absent — they are never accepted or
/// returned by this endpoint.
#[derive(Debug, Deserialize)]
pub struct UpdateConfigRequest {
    #[serde(default)]
    pub max_tokens: Option<usize>,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub streaming: Option<bool>,
    #[serde(default)]
    pub api_base: Option<String>,
}

// ── Chat ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct ChatStreamRequest {
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<usize>,
    #[serde(default)]
    pub plan_mode: Option<bool>,
    /// Parent session attribution for usage accounting.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Call purpose (`main`, `compaction`, `planner`, ...).
    #[serde(default)]
    pub purpose: Option<String>,
}

// ── Tools ────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub is_read_only: bool,
}

#[derive(Debug, Serialize)]
pub struct ListToolsResponse {
    pub tools: Vec<ToolInfo>,
}

#[derive(Debug, Deserialize)]
pub struct ExecuteToolRequest {
    pub tool_name: String,
    pub arguments: serde_json::Value,
    #[serde(default)]
    pub session_id: Option<String>,
    /// Trusted identifier of the originating root turn, propagated into
    /// `ToolContext::origin_turn_id` so identity-sensitive tools (e.g. `task`)
    /// can group root-direct children under one turn. Optional; model-supplied
    /// `_turn_id` arguments are never honored.
    #[serde(default)]
    pub turn_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ExecuteToolResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_required: Option<PermissionRequiredInfo>,
}

#[derive(Debug, Serialize)]
pub struct PermissionRequiredInfo {
    /// Canonical tool name used for AcceptEdits / mode auto-approve matching.
    /// Distinct from `session_rule`, which may be a path/command-scoped key.
    pub tool_name: String,
    pub reason: String,
    pub session_rule: String,
}

#[derive(Debug, Deserialize)]
pub struct ApproveToolRequest {
    pub session_rule: String,
}

/// `POST /api/v1/tools/approve-propose` body: the synthetic `propose:` rule
/// from a `permission_required` response plus the byte-identical arguments of
/// the gated call. `session_id` is recorded alongside the cache entry.
#[derive(Debug, Deserialize)]
pub struct ApproveProposeToolRequest {
    pub session_rule: String,
    #[serde(default)]
    pub session_id: Option<String>,
    pub arguments: serde_json::Value,
}

/// Pending subagent policy-Ask approval (structured).
#[derive(Debug, Serialize, Clone)]
pub struct PendingSubagentPermission {
    pub request_id: String,
    pub from: String,
    pub kind: String,
    pub tool: String,
    pub policy_reason: String,
    pub session_rule: String,
    pub human_summary: String,
    /// Root session id this approval belongs to: `from` for root-tool asks,
    /// reverse-resolved from `subagent_progress` for subagent asks (where
    /// `from` is the subagent agent id). `None` when it cannot be resolved.
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ListPendingPermissionsResponse {
    pub pending: Vec<PendingSubagentPermission>,
}

#[derive(Debug, Deserialize)]
pub struct ResolveSubagentPermissionRequest {
    pub request_id: String,
    pub approved: bool,
    /// When true and approved, also record `session_rule` for future matches.
    #[serde(default)]
    pub always: bool,
    /// Required when `always` is true (or recommended always for AlwaysAllow).
    #[serde(default)]
    pub session_rule: Option<String>,
}

// ── Permission Mode ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct SetPermissionModeRequest {
    /// Required unless `reset` clears the session override.
    #[serde(default)]
    pub mode: Option<RootPermissionMode>,
    /// Sandbox effective mode including Plan. When omitted, derived from `mode`.
    #[serde(default)]
    pub effective_mode: Option<crate::sandbox::EffectiveMode>,
    /// Session whose project root the mode applies to. Required — the
    /// server-side handler rejects requests without it (400, design §4).
    #[serde(default)]
    pub session_id: Option<String>,
    /// Clear only this session's override and return its resolved fallback.
    #[serde(default)]
    pub reset: bool,
}

#[derive(Debug, Deserialize)]
pub struct PermissionModeQuery {
    #[serde(default)]
    pub session_id: Option<String>,
}

// ── Model Switch ─────────────────────────────────────────────────────────────

/// `POST /api/v1/model/switch` — vendor-grouped selection, or a migrated
/// legacy `profile` key. With `session_id` the switch writes only that
/// session's `model_override` (never global settings); without it the global
/// `active_model` is set and persisted.
#[derive(Debug, Deserialize)]
pub struct SwitchModelRequest {
    /// Key in `models.providers`.
    #[serde(default)]
    pub provider: String,
    /// `ProviderModel::name` inside that group.
    #[serde(default)]
    pub model: String,
    /// Original legacy profile key, resolved only through `profile_key`.
    #[serde(default)]
    pub profile: Option<String>,
    /// Session whose model override to set. `None` = global switch.
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SwitchModelResponse {
    pub success: bool,
    /// Human-readable label (`display_name/model` flat form).
    pub label: String,
    /// The underlying model name now in `models.main` / the override.
    pub model_name: String,
    /// The vendor group key.
    pub provider: Option<String>,
}

/// `GET /api/v1/models` query — with `session_id`, `active` follows the
/// session-synthesized selection instead of the global `active_model`.
#[derive(Debug, Deserialize, Default)]
pub struct ListModelsQuery {
    #[serde(default)]
    pub session_id: Option<String>,
}

/// One selectable model inside a [`ProviderGroupInfo`].
#[derive(Debug, Serialize)]
pub struct ProviderModelInfo {
    /// Model name sent to the provider API.
    pub name: String,
    /// Declared tier (`"light"`/`"medium"`/`"heavy"`), if set.
    pub tier: Option<String>,
    /// Whether the entry is hand-configured in `settings.json` (dynamic
    /// catalog entries merge in as `configured: false`).
    pub configured: bool,
    /// Whether the (provider, model) pair is the effective selection.
    pub active: bool,
}

/// One vendor group in the v2 `GET /models` response.
#[derive(Debug, Serialize)]
pub struct ProviderGroupInfo {
    /// Key in `models.providers`.
    pub key: String,
    /// `display_name`, falling back to the key.
    pub display_name: String,
    /// Forced API protocol, if any.
    pub protocol: Option<String>,
    /// Models sorted by name.
    pub models: Vec<ProviderModelInfo>,
}

#[derive(Debug, Serialize)]
pub struct ListModelsResponse {
    pub providers: Vec<ProviderGroupInfo>,
    /// Whether the requested session has an explicit model override.
    pub is_override: bool,
}

/// `POST /api/v1/model/reset` — clear a session's model override so it falls
/// back to the global default.
#[derive(Debug, Deserialize)]
pub struct ResetSessionModelRequest {
    pub session_id: String,
}

// ── MCP ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct McpServerInfo {
    pub name: String,
    pub status: String,
    pub tools_count: usize,
    pub resources_count: usize,
}

#[derive(Debug, Serialize)]
pub struct ListMcpServersResponse {
    pub servers: Vec<McpServerInfo>,
}

#[derive(Debug, Deserialize)]
pub struct AddMcpServerRequest {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub auto_start: bool,
}

/// One per-server entry in the `POST /api/v1/mcp/reload` response. `action`
/// is the serde snake_case string form of `crate::mcp::ReloadAction`
/// (`"connect" | "reconnect" | "remove"`). `skipped` marks a deliberately
/// not-applied action (auto_start=false / filesystem builtin / codegraph
/// skip) — a successful no-op, not an error.
#[derive(Debug, Serialize)]
pub struct McpReloadAction {
    pub name: String,
    pub action: String,
    pub skipped: bool,
    pub error: Option<String>,
}

/// `POST /api/v1/mcp/reload` — structured summary of a manual hot reload.
#[derive(Debug, Serialize)]
pub struct ReloadMcpResponse {
    pub changed: bool,
    pub actions: Vec<McpReloadAction>,
}

// ── Tasks ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct TaskInfo {
    pub id: String,
    pub subject: String,
    pub description: String,
    pub status: String,
    pub priority: String,
    pub created_at: String,
    pub updated_at: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ListTasksResponse {
    pub tasks: Vec<TaskInfo>,
}

/// `GET /api/v1/tasks/progress` - ready vs blocked counts for agent nudges.
#[derive(Debug, Serialize)]
pub struct TaskProgressResponse {
    pub blocked: usize,
    pub ready: usize,
}

// ── Todos (s03 TodoWrite) ─────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct TodoItemResponse {
    pub content: String,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub active_form: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<crate::tasks::SubagentTodoMeta>,
}

#[derive(Debug, Serialize)]
pub struct GetTodosResponse {
    pub items: Vec<TodoItemResponse>,
    pub has_open_items: bool,
    pub display: String,
}

// ── Sessions ──────────────────────────────────────────────────────────────────

/// Worktree reference exposed in session responses (project → worktree → session).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRef {
    pub path: String,
    pub branch: String,
}

#[derive(Debug, Serialize)]
pub struct SessionInfoResponse {
    pub id: String,
    pub name: String,
    pub project_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub message_count: usize,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
}

#[derive(Debug, Serialize)]
pub struct SessionResponse {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
    /// Optimistic-concurrency version (see `Session.version`); bumped on
    /// every persisted write.
    pub version: u64,
    pub messages: Vec<SessionMessage>,
    /// Human-facing TUI transcript; empty for legacy sessions.
    #[serde(default)]
    pub ui_messages: Vec<crate::context::SessionUiMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
    /// Display-only session metadata (e.g. automation `origin` /
    /// `automation_name`) so clients can show where a session came from.
    /// Absent when the session carries no displayable metadata. Reserved
    /// daemon-owned keys (see [`is_reserved_session_metadata_key`]) are
    /// never echoed here — the worktree binding has its own typed field.
    /// Nothing here is authoritative for permissions: that is
    /// `permission_override`, which only the permission-mode endpoint writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, serde_json::Value>>,
}

/// Session metadata keys the daemon itself owns and reads as **authority**:
/// `worktree` is the persisted binding that `effective_session_root` (and
/// the permission policy rooted there) resolves as the session's execution
/// root, and `auto_compaction` is the persisted request view the run loop
/// replays. Both are written only by their owning internal paths —
/// `bind_worktree_internal` (which validates the project root) and the
/// compaction save — never by a session create, HTTP or in-process.
///
/// Splitting these out is what keeps a client's display metadata from
/// becoming a root authority: before this list existed, `POST /sessions`
/// copied `body.metadata` verbatim, so a client could bind its own session
/// to a directory outside the project and forge the model's request view.
pub const RESERVED_SESSION_METADATA_KEYS: &[&str] = &[
    "worktree",
    crate::context::memory_session::AUTO_COMPACTION_METADATA_KEY,
];

/// Whether `key` is a daemon-owned session metadata key (see
/// [`RESERVED_SESSION_METADATA_KEYS`]). Reserved keys are stripped from every
/// create path and never echoed to clients.
pub fn is_reserved_session_metadata_key(key: &str) -> bool {
    RESERVED_SESSION_METADATA_KEYS.contains(&key)
}

#[derive(Debug, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub name: Option<String>,
    /// Project root the session belongs to (must be the main project or a
    /// registered one). `None` = main project (legacy behavior).
    #[serde(default)]
    pub project_path: Option<String>,
    /// Display-only metadata stored on the session (`origin`,
    /// `automation_name`, ...). Trusted server internals use it to tag
    /// automation sessions; an ordinary client may also send it, but it is
    /// never read for authorization — a client-supplied `origin` grants
    /// nothing. Permission changes go through the permission-mode endpoint.
    ///
    /// Reserved daemon-owned keys (see [`RESERVED_SESSION_METADATA_KEYS`])
    /// are **stripped, not stored**: the worktree binding and the compaction
    /// view are never client-writable. They are ignored rather than rejected
    /// so a client that sends an unknown-but-harmless map still gets its
    /// session (the reserved keys simply have no effect).
    #[serde(default)]
    pub metadata: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateSessionRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub messages: Option<Vec<SessionMessage>>,
    /// When `Some`, replace the UI transcript track. `None` leaves existing data.
    #[serde(default)]
    pub ui_messages: Option<Vec<crate::context::SessionUiMessage>>,
    /// Optimistic concurrency guard: when `Some`, the write is rejected with
    /// 409 + current_version unless it matches the stored version. `None`
    /// keeps legacy last-write-wins behavior (risk borne by unupgraded
    /// clients — documented in design §5).
    #[serde(default)]
    pub expected_version: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct SearchSessionsQuery {
    pub q: String,
}

// ── Scoped agent views (strict subagent isolation) ───────────────────────────

use crate::agent::AgentLifecycleStatus;

/// Self projection in a scoped agent view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfAgentResponse {
    pub agent_id: String,
    pub status: AgentLifecycleStatus,
    #[serde(default)]
    pub label: String,
    /// Latest text snapshot from the subagent loop (displayed when messages are empty).
    #[serde(default)]
    pub text_snapshot: Option<String>,
    /// Cumulative tokens consumed by this agent.
    #[serde(default)]
    pub cumulative_tokens: u64,
    /// Unix epoch ms when this agent started (0 if unknown).
    #[serde(default)]
    pub started_at: i64,
    /// Elapsed wall-clock ms; live for running agents (recomputed by the daemon).
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Current round index, if reported by the subagent loop.
    #[serde(default)]
    pub round: Option<usize>,
    /// Maximum rounds configured for this agent.
    #[serde(default)]
    pub max_rounds: Option<usize>,
    /// Model messages captured by the progress callback during the subagent loop.
    #[serde(default)]
    pub messages: Vec<crate::api::ChatMessage>,
    /// 本轮已消费的用户消息 id（非累计）。Web 轮询兜底用；与 trace 事件同源。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
    /// Model routing actually used by this agent, when routing was reported.
    /// Omitted from the wire format when unknown (pre-routing sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<crate::progress::ModelRoutingInfo>,
}

/// Direct-child projection, including an opaque navigation capability the
/// trusted UI may use to descend one level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectChildResponse {
    pub agent_id: String,
    pub status: AgentLifecycleStatus,
    #[serde(default)]
    pub label: String,
    pub summary: Option<String>,
    pub navigation_capability: String,
    /// Latest text snapshot from the subagent loop (displayed when messages are empty).
    #[serde(default)]
    pub text_snapshot: Option<String>,
    /// Cumulative tokens consumed by this subagent.
    #[serde(default)]
    pub cumulative_tokens: u64,
    /// Unix epoch ms when this subagent started (0 if unknown).
    #[serde(default)]
    pub started_at: i64,
    /// Elapsed wall-clock ms; live for running subagents (recomputed by the daemon).
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Current round index, if reported by the subagent loop.
    #[serde(default)]
    pub round: Option<usize>,
    /// Maximum rounds configured for this subagent.
    #[serde(default)]
    pub max_rounds: Option<usize>,
    /// Model messages captured by the progress callback during the subagent
    /// loop. Carried for the TUI focus view; not intended for model consumption.
    #[serde(default)]
    pub messages: Vec<crate::api::ChatMessage>,
    /// 本轮已消费的用户消息 id（非累计）。Web 轮询兜底用；与 trace 事件同源。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
    /// Model routing actually used by this subagent, when routing was
    /// reported. Omitted from the wire format when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<crate::progress::ModelRoutingInfo>,
}

/// Local view: self plus direct children only. No parent ID, descendant
/// counts, or sibling/other-branch records.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalAgentViewResponse {
    pub self_view: SelfAgentResponse,
    pub children: Vec<DirectChildResponse>,
}

/// Recursive directory entry for the panel's whole-tree polling view:
/// hierarchy record plus cross-filled progress metrics. Deliberately carries
/// no messages or trace ids — it is a lightweight directory, not a focus view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDirectoryEntry {
    pub agent_id: String,
    pub status: AgentLifecycleStatus,
    #[serde(default)]
    pub label: String,
    /// Terminal summary text, if the agent wrote one.
    #[serde(default)]
    pub summary: Option<String>,
    /// Cumulative tokens consumed by this agent (0 until progress is reported).
    #[serde(default)]
    pub cumulative_tokens: u64,
    /// Unix epoch ms when this agent started (0 if unknown).
    #[serde(default)]
    pub started_at: i64,
    /// Elapsed wall-clock ms; live for running agents (recomputed by the daemon).
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Current round index, if reported by the subagent loop.
    #[serde(default)]
    pub round: Option<usize>,
    /// Maximum rounds configured for this agent.
    #[serde(default)]
    pub max_rounds: Option<usize>,
    /// Trusted hierarchy depth of this agent (root at zero).
    #[serde(default)]
    pub depth: usize,
    /// 本轮已消费的用户消息 id（非累计）。Web 轮询兜底用；与 trace 事件同源。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
    /// Model routing actually used by this agent, when routing was reported.
    /// Omitted from the wire format when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<crate::progress::ModelRoutingInfo>,
    /// Child entries, sorted by agent_id ascending.
    pub children: Vec<AgentDirectoryEntry>,
}

/// Response to `GET /api/v1/agents/directory`: the recursive agent tree for
/// one session, rooted at the session's root agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDirectoryResponse {
    pub session_id: String,
    pub root: AgentDirectoryEntry,
}

/// Response to `POST /api/v1/ui/viewers`: a bearer token returned once. The
/// daemon stores only the HMAC digest of the token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateViewerResponse {
    pub viewer_token: String,
}

// ── Unified subagent lifecycle: task-group delivery ───────────────────────

use crate::agent::ChildResult;

/// `POST /api/v1/agents/task-groups/claim` -- atomically claim one ready
/// root-direct task group for the persistent main agent.
#[derive(Debug, Deserialize)]
pub struct ClaimTaskGroupRequest {
    pub session_id: String,
    pub generation: u64,
}

/// `POST /api/v1/agents/task-groups/await` -- bounded wait + claim for one
/// ready root-direct task group (root finalize-join path).
#[derive(Debug, Deserialize)]
pub struct AwaitTaskGroupRequest {
    pub session_id: String,
    pub generation: u64,
    /// Bound for the whole wait, milliseconds. Default 30_000, capped at
    /// 120_000; values of zero take at most the one fast-path claim.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// One delivered task-group batch. Returned with `200 OK` when a ready group
/// is claimed, or absent (204 No Content) when nothing is ready.
#[derive(Debug, Serialize, Deserialize)]
pub struct TaskGroupDeliveryResponse {
    pub group_id: String,
    pub generation: u64,
    pub results: Vec<ChildResult>,
}

/// `POST /api/v1/agents/generation/reset` -- advance the session generation,
/// cancelling obsolete root-direct subtrees. Returns the new generation.
#[derive(Debug, Deserialize)]
pub struct ResetAgentGenerationRequest {
    pub session_id: String,
}

/// `POST /api/v1/agents/children/:capability/message` -- inject a user message
/// into a running direct child. The message lands in the child's mailbox and
/// is drained at its next round boundary.
#[derive(Debug, Deserialize, Serialize)]
pub struct SendChildMessageRequest {
    pub content: String,
}

/// `POST /api/v1/agents/children/:capability/message` response.
///
/// `Serialize` for the daemon's JSON response, `Deserialize` for test/clients
/// that read the response back (round-trip parity with the request DTO).
#[derive(Debug, Serialize, Deserialize)]
pub struct SendChildMessageResponse {
    pub queued: bool,
    /// 服务端分配的消息标识（uuid）；客户端以它作为待投递队列项的键，
    /// 用于后续 `DELETE …/message/:message_id` 或「已被消费」对账。
    /// `#[serde(default)]` 保持旧客户端（只读 `queued`）兼容。
    #[serde(default)]
    pub message_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ResetAgentGenerationResponse {
    pub generation: u64,
}

// ── Memory ops API (Tier 2 web-ops-console: ops-panel-api) ────────────────────
// Wraps the existing MemoryManager so the web frontend can inspect/prune the
// memory pools. MemoryOrigin is intentionally not Serialize on the model
// (src/context/entry.rs), so the ops DTOs carry a lowercase `origin` string.

/// `GET /api/v1/memory` query filters.
#[derive(Debug, Deserialize, Default)]
pub struct MemoryListQuery {
    pub scope: Option<String>, // "project" | "global" | "all" (default all)
    pub min_importance: Option<f32>,
    pub limit: Option<usize>,
    /// Project whose memory pool to query (`None` = main project).
    #[serde(default)]
    pub project: Option<String>,
}

/// Query for memory endpoints that only need the project selector.
#[derive(Debug, Deserialize)]
pub struct MemoryProjectQuery {
    /// Project whose memory pool to use (`None` = main project).
    #[serde(default)]
    pub project: Option<String>,
}

/// Query for `DELETE /api/v1/memory/:id`. Requires `origin` to select the
/// correct pool (project vs global); `project` further narrows the project
/// pool when `origin=project`.
#[derive(Debug, Deserialize)]
pub struct DeleteMemoryQuery {
    /// Which pool to delete from: "project" or "global".
    pub origin: String,
    #[serde(default)]
    pub project: Option<String>,
}

/// One memory item with its origin annotated (the model's MemoryOrigin is not
/// serialized, so we project to a string here). MemoryEntry fields are flattened
/// in so the client sees id/content/importance/etc. at the top level.
#[derive(Debug, Serialize)]
pub struct MemoryItemResponse {
    pub origin: String, // "project" | "global"
    #[serde(flatten)]
    pub entry: crate::context::MemoryEntry,
}

#[derive(Debug, Serialize)]
pub struct MemoryListResponse {
    pub items: Vec<MemoryItemResponse>,
    pub total: usize,
}

/// `GET /api/v1/memory/:id` — single item with origin. MemoryEntry already
/// serializes its own id/content/etc.; we just add `origin` alongside by
/// projecting to a Value rather than flatten (avoids field-name coupling).
#[derive(Debug, Serialize)]
pub struct MemoryDetailResponse {
    pub origin: String,
    #[serde(flatten)]
    pub entry: crate::context::MemoryEntry,
}

/// `POST /api/v1/memory/prune` request. `dry_run` defaults false.
#[derive(Debug, Deserialize, Default)]
pub struct PruneRequest {
    #[serde(default)]
    pub dry_run: bool,
}

/// `POST /api/v1/interactions/:id/resolve` — answer a pending ask_user_question.
#[derive(Debug, Deserialize)]
pub struct ResolveInteractionRequest {
    /// The user's answer: a JSON string (selected option values or free text).
    pub answer: String,
}
