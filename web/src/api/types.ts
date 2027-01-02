/**
 * TypeScript types mirroring the wgenty-code daemon API.
 *
 * Source of truth:
 *   - src/daemon/models.rs        (request/response structs)
 *   - src/api/types.rs            (ChatMessage, ToolCall, StreamChunk, Delta)
 *   - src/tui/client.rs           (client-side view structs)
 *
 * Field names match the Rust serde names 1:1 so they can be fed straight to
 * fetch() / JSON.parse without renaming. Optional Rust fields (Option<T> with
 * serde default / skip_if_none) become `undefined`-able TS fields.
 */

// ── Comet change artifacts ──────────────────────────────────────────────────

/** Mirrors the daemon change-artifacts listing
 *  (src/daemon/change_artifacts.rs). */
export type ChangeArtifactKind =
  "proposal" | "design" | "tasks" | "specs" | "plan" | "report" | "handoff" | "other";

export interface ChangeArtifactEntry {
  /** Workspace-relative path (consumable by the /fs/file preview). */
  path: string;
  kind: ChangeArtifactKind;
}

export interface ChangeArtifactsGroup {
  change: string;
  active: boolean;
  artifacts: ChangeArtifactEntry[];
}

export interface ChangeArtifactsResponse {
  groups: ChangeArtifactsGroup[];
}

// ── Chat / messages ──────────────────────────────────────────────────────────

/** Mirrors `crate::api::ChatMessage` (src/api/types.rs:58). */
export interface ChatMessage {
  role: string;
  content?: string;
  reasoning_content?: string;
  tool_calls?: ToolCall[];
  tool_call_id?: string;
}

/** Mirrors `crate::api::ToolCall` — note `arguments` is a JSON **string**. */
export interface ToolCall {
  id: string;
  /** serde field is `r#type`; serialized JSON key is `type`. */
  type: string;
  function: ToolCallFunction;
}

export interface ToolCallFunction {
  name: string;
  /** JSON-encoded argument string (as OpenAI tool-calling specifies). */
  arguments: string;
}

// ── SSE stream shapes (OpenAI-compatible chat.completion.chunk) ──────────────

/** Mirrors `crate::api::StreamChunk`. Each `data:` line in the chat stream. */
export interface StreamChunk {
  id: string;
  object: string;
  created: number;
  model: string;
  choices: StreamChoice[];
  usage?: Usage;
}

export interface Usage {
  prompt_tokens?: number;
  completion_tokens?: number;
  total_tokens?: number;
}

export interface StreamChoice {
  index: number;
  delta: Delta;
  finish_reason?: string;
}

export interface Delta {
  role?: string;
  content?: string;
  reasoning_content?: string;
  tool_calls?: StreamToolCall[];
}

/** A single tool-call delta fragment (may carry only `index` + `arguments`). */
export interface StreamToolCall {
  index: number;
  id?: string;
  function?: { name?: string; arguments?: string };
}

// ── Health / config ──────────────────────────────────────────────────────────

export interface HealthResponse {
  status: string;
  version: string;
}

export interface ConfigResponse {
  model: string;
  api_base: string;
  max_tokens: number;
  timeout: number;
  streaming: boolean;
  /** Model context window (tokens) — the denominator of the StatusBar
   *  context-usage bar. */
  context_window: number;
}

// ── MCP servers ──────────────────────────────────────────────────────────────

export interface McpServerInfo {
  name: string;
  status: string;
  tools_count: number;
  resources_count: number;
}

/** One per-server outcome from POST /mcp/reload. `action` is one of
 *  "connect" | "reconnect" | "remove"; `error` is null unless that server
 *  failed to apply; `skipped` is true for a deliberately not-applied action
 *  (auto_start=false entry, codegraph skip, filesystem builtin) — a no-op,
 *  not an error. Optional so older daemons (no field) still decode. */
export interface McpReloadAction {
  name: string;
  action: string;
  skipped?: boolean;
  error: string | null;
}

export interface McpReloadResponse {
  changed: boolean;
  actions: McpReloadAction[];
}

export interface AddMcpServerRequest {
  name: string;
  command: string;
  args?: string[];
  env?: Record<string, string>;
  auto_start?: boolean;
}

// ── Permission mode ──────────────────────────────────────────────────────────

/** Mirrors `RootPermissionMode` (src/config/agent.rs:110). serde rename_all = snake_case. */
export type PermissionMode = "normal" | "accept_edits" | "yolo" | "propose";

/** Propose asks carry a synthetic `propose:<tool>:<digest>` rule; "always" is never honored for them. */
export function isProposeRule(rule: string | undefined | null): boolean {
  return !!rule && rule.startsWith("propose:");
}

/** Response from GET/POST /api/v1/permission-mode. */
export interface PermissionModeResponse {
  mode: PermissionMode;
  effective_mode: string;
  is_override: boolean;
  success?: boolean;
  session_id?: string;
  reset?: boolean;
}

// ── Todos / Tasks ────────────────────────────────────────────────────────────

/** Mirrors `TodoItemResponse` (src/daemon/models.rs:231). */
export interface TodoItem {
  content: string;
  status: string; // "pending" | "in_progress" | "completed"
  active_form?: string;
}

/** Mirrors `GetTodosResponse`. */
export interface GetTodosResponse {
  items: TodoItem[];
  has_open_items: boolean;
  display: string;
}

/** Mirrors `TaskInfo` (src/daemon/models.rs:205). */
export interface TaskInfo {
  id: string;
  subject: string;
  description: string;
  status: string; // "pending" | "in_progress" | "completed" | "deleted"
  priority: string; // "low" | "medium" | "high" | "critical"
  created_at: string;
  updated_at: string;
  tags: string[];
}

export interface ListTasksResponse {
  tasks: TaskInfo[];
}

export interface TaskProgressResponse {
  blocked: number;
  ready: number;
}

// ── Memory (Tier 2 ops-panel-api) ────────────────────────────────────────────

/** A single memory entry. Fields mirror MemoryEntry (src/context/entry.rs);
 *  flattened with `origin` in the list/detail responses. Modeled loosely. */
export interface MemoryEntry {
  id: string;
  memory_type: string;
  content: string;
  importance: number;
  timestamp: string;
  tags: string[];
  recall_count?: number;
  hit_count?: number;
  retrieval_mode?: string;
}

export interface MemoryItem extends MemoryEntry {
  origin: "project" | "global";
}

export interface MemoryListQuery {
  scope?: "project" | "global" | "all";
  min_importance?: number;
  limit?: number;
}

export interface MemoryListResponse {
  items: MemoryItem[];
  total: number;
}

export interface MemoryStatus {
  total_memories: number;
  session_count: number;
  conversation_count: number;
  knowledge_count: number;
  last_consolidation?: string;
  storage_size_bytes: number;
  project_count: number;
  global_count: number;
}

export interface PruneResult {
  before: number;
  after: number;
  removed: number;
  project_before: number;
  project_after: number;
  global_before: number;
  global_after: number;
}

// ── Trace SSE (subagent progress + permission events) ────────────────────────

/** Mirrors `StructuredApproval` (src/teams/permission_bridge.rs). Carried in
 *  TraceEvent.permission for permission_pending / permission_resolved events. */
export interface StructuredApproval {
  request_id: string;
  from: string;
  /** Owning root session id when known (subagent asks); `from` is the child
   *  agent id then. Root-tool asks leave it unset and use `from` as session. */
  root_session_id?: string | null;
  kind: string;
  tool: string;
  policy_reason: string;
  session_rule: string;
  paths?: string[];
  command?: string;
  risk?: string;
  human_summary: string;
}

/** Mirrors `TraceEvent` (src/teams/trace_sink.rs). `kind` discriminates:
 *  progress (subagent update) vs permission_pending / permission_resolved. */
export interface TraceEvent {
  ts: number;
  session_id: string;
  node_id: string;
  parent_id?: string | null;
  label: string;
  status: string;
  round?: number | null;
  current_tool?: string | null;
  current_params?: unknown;
  elapsed_ms: number;
  progress_delta?: number | null;
  token_budget_k?: number | null;
  cumulative_tokens: number;
  error?: unknown;
  /** Terminal-only final result text of the subagent (present on the last
   *  progress event once status is completed/failed/cancelled). */
  result?: string | null;
  /** Non-terminal live text delta (throttled streaming chunk). */
  text_delta?: string | null;
  /** Non-terminal live reasoning (thinking) delta. */
  reasoning_delta?: string | null;
  kind?:
    | "progress"
    | "permission_pending"
    | "permission_resolved"
    | "question_pending"
    | "question_resolved"
    | "rate_limited"
    | "rate_limit_cleared";
  permission?: StructuredApproval;
  question?: QuestionPayload;
  /** Present only for rate-limit events (`kind` = rate_limited /
   *  rate_limit_cleared). */
  rate_limit?: RateLimitInfo | null;
  /** 本轮已消费的用户消息 id（非累计）。Rust 侧 `skip_serializing_if` 为空时不出现，故可选。 */
  consumed_message_ids?: string[];
  /** Model routing decision for the subagent that emitted this progress
   *  event (Task 5.1). */
  model_routing?: ModelRoutingInfo | null;
}

/** Mirrors `RateLimitInfo` (src/teams/trace_sink.rs). Advisory badge payload. */
export interface RateLimitInfo {
  agent_id?: string | null;
  session_id: string;
  retry_after_secs: number;
}

// ── Model routing (mirrors crate::progress::ModelRoutingInfo) ───────

/** Mirrors `ModelTier` — serde rename_all = lowercase. */
export type ModelTier = "light" | "medium" | "heavy";
/** Mirrors `RouteSource` — serde rename_all = snake_case. */
export type RouteSource = "explicit" | "type_default" | "scored" | "classified" | "fallback";
/** Mirrors `FallbackReason` — serde rename_all = snake_case;
 *  `TierUnavailable(ModelTier)` 是带参数的 enum variant，serde 默认外部标签
 *  形态为 `{"tier_unavailable":"heavy"}`。 */
export type FallbackReason =
  | "routing_disabled"
  | "no_tier_models"
  | "borderline"
  | "classifier_failed"
  | "cross_provider_return"
  | { tier_unavailable: ModelTier };

/** Mirrors `ModelRoutingInfo`. */
export interface ModelRoutingInfo {
  provider: string;
  model: string;
  tier: ModelTier | null;
  route_source: RouteSource;
  fallback_reason: FallbackReason | null;
  cross_provider: boolean;
  score: number | null;
  returned_to_session: boolean;
}

// ── Scoped agent views (subagent local view + transcript) ───────────────────

/** Mirrors `AgentLifecycleStatus` (serde variant names). Kept as a loose string
 *  union so unknown future variants still render without a type error. */
export type AgentLifecycleStatus =
  | "idle"
  | "running"
  | "thinking"
  | "awaiting_approval"
  | "awaiting_input"
  | "completed"
  | "done"
  | "failed"
  | "cancelled"
  | (string & {});

/** Self projection in a scoped agent view. Mirrors `SelfAgentResponse`. */
export interface SelfAgentResponse {
  agent_id: string;
  status: AgentLifecycleStatus;
  label: string;
  text_snapshot?: string | null;
  cumulative_tokens: number;
  started_at: number;
  elapsed_ms: number;
  round?: number | null;
  max_rounds?: number | null;
  /** Model messages captured by the progress callback. */
  messages: ChatMessage[];
  /** 本轮已消费的用户消息 id（非累计）。用于把待投递队列项移出。 */
  consumed_message_ids?: string[];
  /** Model routing decision recorded for this agent. */
  model_routing?: ModelRoutingInfo | null;
}

/** Direct-child projection with an opaque navigation capability. Mirrors
 *  `DirectChildResponse`. */
export interface DirectChildResponse {
  agent_id: string;
  status: AgentLifecycleStatus;
  label: string;
  summary?: string | null;
  navigation_capability: string;
  text_snapshot?: string | null;
  cumulative_tokens: number;
  started_at: number;
  elapsed_ms: number;
  round?: number | null;
  max_rounds?: number | null;
  messages: ChatMessage[];
  /** 本轮已消费的用户消息 id（非累计）。用于把待投递队列项移出。 */
  consumed_message_ids?: string[];
  /** Model routing decision recorded for this child agent. */
  model_routing?: ModelRoutingInfo | null;
}

/** `POST /agents/children/:cap/message` 的响应。Mirrors `SendChildMessageResponse`.
 *  `message_id` is `Option<String>` on the Rust side (serialized as `null`
 *  when absent); the 200 path always populates it today, but callers must
 *  guard — treat a missing id as a failed send. */
export interface SendChildMessageResponse {
  queued: boolean;
  message_id: string | null;
  /** Model routing decision recorded for this child agent. */
  model_routing?: ModelRoutingInfo | null;
}

/** Local view: self plus direct children only. Mirrors
 *  `LocalAgentViewResponse`. */
export interface LocalAgentViewResponse {
  self_view: SelfAgentResponse;
  children: DirectChildResponse[];
}

/** One node of the recursive subagent tree. Mirrors `AgentDirectoryEntry`
 *  (src/daemon/models.rs). */
export interface AgentDirectoryEntry {
  agent_id: string;
  status: AgentLifecycleStatus;
  label: string;
  summary: string | null;
  cumulative_tokens: number;
  started_at: number;
  elapsed_ms: number;
  round: number | null;
  max_rounds: number | null;
  /** 本轮已消费的用户消息 id（非累计）。用于把待投递队列项移出。 */
  consumed_message_ids?: string[];
  depth: number;
  children: AgentDirectoryEntry[];
  /** Model routing decision recorded for this agent. */
  model_routing?: ModelRoutingInfo | null;
}

/** Full subagent tree for a session. Mirrors `AgentDirectoryResponse`
 *  (src/daemon/models.rs). */
export interface AgentDirectoryResponse {
  session_id: string;
  root: AgentDirectoryEntry;
}

/** `POST /api/v1/ui/viewers` response. */
export interface CreateViewerResponse {
  viewer_token: string;
}

// ── ask_user_question (server-side interaction) ──────────────────────────────

export interface QuestionOption {
  label: string;
  description: string;
  preview?: string;
}

/** Mirrors QuestionPayload (src/daemon/interaction_bridge.rs). Pushed via the
 *  trace SSE when the server-side loop blocks on ask_user_question. */
export interface QuestionPayload {
  request_id: string;
  session_id: string;
  question: string;
  options: QuestionOption[];
  multi_select: boolean;
}

// ── Tools ────────────────────────────────────────────────────────────────────

export interface ToolInfo {
  name: string;
  description: string;
  input_schema: Record<string, unknown>;
  is_read_only: boolean;
}

export interface ListToolsResponse {
  tools: ToolInfo[];
}

/** `POST /api/v1/tools/execute` request. Mirrors `ExecuteToolRequest`. */
export interface ExecuteToolRequest {
  tool_name: string;
  arguments: Record<string, unknown>;
  session_id?: string;
  turn_id?: string;
}

/** `POST /api/v1/tools/execute` response. Mirrors `ExecuteToolResponse`. */
export interface ExecuteToolResponse {
  success: boolean;
  output_type?: string;
  content?: string;
  error?: string;
  metadata?: Record<string, unknown>;
  permission_required?: PermissionRequiredInfo;
}

export interface PermissionRequiredInfo {
  tool_name: string;
  reason: string;
  session_rule: string;
}

// ── Permissions ──────────────────────────────────────────────────────────────

/** Subagent async permission queue (second-phase; not in MVP but typed for later). */
export interface PendingSubagentPermission {
  request_id: string;
  from: string;
  kind: string;
  tool: string;
  policy_reason: string;
  session_rule: string;
  human_summary: string;
  /** Owning root session id (server-resolved; `from` is the child agent id
   *  for subagent asks). Absent/null when the daemon could not attribute it. */
  session_id?: string | null;
}

/** User's decision for a `permission_required` prompt. */
export type PermissionDecision = "allowOnce" | "alwaysAllow" | "deny";

// ── Models ───────────────────────────────────────────────────────────────────

export interface ProviderModelInfo {
  name: string;
  tier?: "light" | "medium" | "heavy" | null;
  configured: boolean;
  active: boolean;
}

export interface ProviderGroupInfo {
  key: string;
  display_name: string;
  protocol: string | null;
  models: ProviderModelInfo[];
}

export interface ProvidersResponse {
  providers: ProviderGroupInfo[];
  is_override: boolean;
}

/** Client input; DaemonClient maps `sessionId` to the wire's `session_id`. */
export interface SwitchModelRequest {
  provider: string;
  model: string;
  sessionId?: string;
}

export interface SwitchModelResponse {
  success: boolean;
  label: string;
  model_name: string;
  provider?: string;
}

export interface ResetSessionModelResponse {
  success: boolean;
  session_id: string;
}

// ── Automations ─────────────────────────────────────────────────────────────

/** Mirrors the Rust `When` internally-tagged enum. Cron expressions have five
 * fields and `tz` is an IANA timezone; the daemon remains the validator. */
export type AutomationWhen = { kind: "cron"; expr: string; tz: string } | { kind: "now" };

/** Mirrors the Rust `Target` internally-tagged enum. */
export type AutomationTarget =
  | { kind: "repo"; project: string; worktree: boolean }
  | { kind: "workspace"; path: string }
  | { kind: "session"; id: string };

export type AutomationSessionPolicy = "fresh" | "reuse";
export type AutomationReportTo = "session" | "needs_you" | "both";
export type AutomationPermissionMode = "normal" | "propose" | "yolo";

export interface AutomationPrecheck {
  cmd: string;
  timeout_secs: number;
}

export interface Automation {
  id: string;
  name: string;
  when: AutomationWhen;
  prompt: string;
  target: AutomationTarget;
  session_policy: AutomationSessionPolicy;
  report_to: AutomationReportTo;
  permission_mode: AutomationPermissionMode;
  enabled: boolean;
  precheck: AutomationPrecheck | null;
  missed_run_grace_minutes: number;
  last_run_at: string | null;
  created_at: string;
  updated_at: string;
  created_by: string;
  last_session_id: string | null;
}

export interface AutomationListResponse {
  automations: Automation[];
}

/** Live + desired state of one IM connector (mirrors `ConnectorStatus` in
 *  `src/daemon/connectors/mod.rs` — field names are snake_case on the wire). */
export interface ConnectorStatus {
  platform: string;
  enabled: boolean;
  connected: boolean;
  last_event_at: string | null;
  reconnects: number;
  last_error: string | null;
}

/** Response of GET /api/v1/connectors. */
export interface ConnectorListResponse {
  connectors: ConnectorStatus[];
}

/** One audited inbound platform event (mirrors `InboundRecord`). Carries a
 *  digest of the message text, never the raw text. */
export interface ConnectorAuditRecord {
  received_at: string;
  user: string;
  chat: string;
  thread?: string | null;
  session_id?: string | null;
  status:
    | "accepted"
    | "rejected_allowlist"
    | "rejected_disabled"
    | "command"
    | "ignored_no_mention"
    | "ignored_unsupported";
  text_digest: string;
}

/** Response of GET /api/v1/connectors/:platform/audit. `records` holds the last
 *  N inbound events, ordered **oldest → newest** (append order). */
export interface ConnectorAuditResponse {
  platform: string;
  records: ConnectorAuditRecord[];
}

/** POST /automations request. Omitted optional fields retain daemon defaults. */
export interface AutomationInput {
  name: string;
  when: AutomationWhen;
  prompt: string;
  target: AutomationTarget;
  enabled?: boolean;
  session_policy?: AutomationSessionPolicy;
  report_to?: AutomationReportTo;
  permission_mode?: AutomationPermissionMode;
  precheck?: AutomationPrecheck | null;
  missed_run_grace_minutes?: number;
  allow_yolo?: boolean;
}

/** PATCH /automations/:id request. `precheck: null` explicitly clears it. */
export type AutomationPatch = Partial<AutomationInput>;

export type RunStatus = "running" | "succeeded" | "failed" | "skipped_precheck" | "cancelled";
export type RunFlag = "worktree_fallback" | "missed_catchup" | "manual" | "rerun";

/** Automation run log record. `run_id` identifies this daemon run; it is not
 * the automation definition id (`automation_id`) or a session id. */
export interface RunRecord {
  run_id: string;
  automation_id: string;
  scheduled_for: string;
  started_at: string;
  finished_at: string | null;
  status: RunStatus;
  session_id: string | null;
  worktree_path: string | null;
  flags: RunFlag[];
  note: string | null;
}

// ── Sessions ─────────────────────────────────────────────────────────────────

/** A session's worktree binding (project → worktree → session, N:1). */
export interface WorktreeBinding {
  path: string;
  branch: string;
}

export interface SessionInfo {
  id: string;
  name: string;
  /** Owning project's canonical path; null = main project (historical sessions). */
  project_path?: string | null;
  created_at: string;
  updated_at: string;
  message_count: number;
  summary?: string;
  /** "Active" | "Paused" | "Archived" | "Error" — archived sessions are
   *  hidden from default list views (client-side filtering). */
  status: string;
  /** Bound worktree; absent/null = main checkout. */
  worktree?: WorktreeBinding | null;
}

export interface SessionMessage {
  role: string;
  content?: string;
  tool_calls?: ToolCall[];
  tool_call_id?: string;
}

export interface SessionResponse {
  id: string;
  name: string;
  created_at: string;
  updated_at: string;
  messages: SessionMessage[];
  ui_messages: unknown[];
  /** Optional daemon-owned provenance (including automation source details). */
  metadata?: Record<string, unknown>;
}

export interface CreateSessionRequest {
  name?: string;
  /** Registered project to create the session in; omitted = main project. */
  project_path?: string;
}

// ── Agent loop result (client-side, not from daemon) ─────────────────────────

/** A full tool call reassembled from SSE fragments by `StreamProcessor`. */
export interface AssembledToolCall {
  id: string;
  type: string;
  function: { name: string; arguments: string };
}

// ── Command center (projects / worktrees / skills / checkpoints) ─────────────

/** Mirrors the daemon's project registry entry (GET /api/v1/projects). The
 *  main project (daemon working dir) is always first. */
export interface ProjectInfo {
  /** Canonical absolute path — the registry key. */
  path: string;
  name: string;
  is_main: boolean;
  /** The synthetic "No Project" scratch workspace (welcome-screen sessions).
   *  Never removable, never git-backed — hide remove/worktree actions. */
  is_no_project: boolean;
  /** Non-git projects reject the worktree endpoints (400), so the UI must
   *  skip worktree calls and git-only actions for them. */
  is_git_repo: boolean;
  added_at: string;
}

export interface WorktreeInfo {
  path: string;
  head: string;
  branch: string | null;
  is_main: boolean;
}

export interface SkillInfoDto {
  name: string;
  description: string;
  source_path: string;
}

export interface ReloadSkillsResponse {
  reloaded: boolean;
  count: number;
  skills: SkillInfoDto[];
}

export interface CheckpointInfo {
  turn_id: string;
  created_at: number;
  file_count: number;
  /** First sentence of the user input that started the turn (optional). */
  user_summary?: string | null;
  files?: CheckpointFileEntry[];
}

export interface CheckpointFileEntry {
  path: string;
  state: "saved" | "tombstone" | "skipped";
}

export interface CheckpointDiffEntry {
  path: string;
  state: "saved" | "tombstone" | "skipped";
  /** Unified diff body (blob → current file); empty when not renderable. */
  diff: string;
  added: number;
  removed: number;
  /** Tombstone + file exists now: undo will delete this file. */
  will_delete: boolean;
  /** Binary/oversize at capture time — undo leaves it alone. */
  skipped: boolean;
}

export interface CheckpointDiff {
  turn_id: string;
  files: CheckpointDiffEntry[];
}

export interface UndoTurnResult {
  restored: number;
  skipped: number;
  failed: number;
  rewound_turns: string[];
}

// ── Server-side run (web as observer) ────────────────────────────────────────

export type SessionEventKind =
  | "content_delta"
  | "reasoning_delta"
  | "tool_start"
  | "tool_result"
  | "turn_done"
  /** Terminal turn failure. `data.message` is the human-facing text. A
   *  cancelled turn (user Stop / automation abort) ADDITIONALLY carries the
   *  optional machine-readable `reason` and a mirrored `stop_reason` — both
   *  "cancelled"; ordinary failures and older daemons omit both keys, so key
   *  on `data.reason`, never on the message text. Purely additive on the
   *  wire; `data` stays Record<string, unknown>. */
  | "turn_error"
  /** Non-terminal model/stream error; the daemon may retry or fall back. */
  | "stream_error"
  /** Live context occupancy: `data.prompt_tokens` after each LLM call. */
  | "usage_update"
  | "save"
  | "turn_context"
  /** Control plane (seq 0, empty run_id): the replay window no longer covers
   *  the client's cursor; realign to data.latest_seq and keep reading. */
  | "sync_lost"
  /** Root tool Ask / ask_user_question notifications (web consumes the same
   *  prompts via the trace stream; tolerated here for forward-compat). */
  | "permission_required"
  | "ask_user"
  /** Daemon-truth turn phase (thinking / connecting / preparing_tools /
   *  compacting). Authoritative when present; local derivation stays as the
   *  fallback for older daemons that never send it. */
  | "phase_changed"
  /** Queued-message steering state change: a message was steered ("send
   *  now") into the active run, consumed by a round, or restored to the
   *  FIFO when the run ended. `data.snapshot` carries the fresh queue. */
  | "queue_update"
  /** Daemon-owned `!` bang shell stream (run-independent, empty run_id).
   *  Keyed by data.generation; the terminal event carries exit_code and/or
   *  cancelled plus an optional cwd_reset. */
  | "shell_output";

/** `shell_output` event payload (src/daemon/shell.rs). The daemon publishes an
 *  empty-chunk receipt as the FIRST event of a run (no echo text — the `command`
 *  field itself is the display source) and repeats `command` on every event so
 *  a late subscriber can still build the block.
 *
 *  `seq` is envelope pass-through, NOT a daemon payload field: the Rust
 *  payload has no seq — the value comes from the enclosing `SessionEvent.seq`
 *  and is copied in by the WS consumer (`useShellOutput`) so the store can
 *  dedup replays by sequence instead of by chunk text. */
export interface ShellOutputData {
  generation: number;
  command: string;
  chunk: string;
  /** Set on the terminal event only; null while streaming. */
  exit_code: number | null;
  /** True on the terminal event when the command was interrupted (^C). */
  cancelled?: boolean;
  /** Set on the terminal event when the daemon reset the persistent shell's
   *  cwd back to the project root (e.g. after a `cd` in a finished command). */
  cwd_reset: string | null;
  /** 信封透传，非 daemon 载荷：the enclosing `SessionEvent.seq`, copied in by
   *  the WS consumer. Optional so pre-passthrough callers stay type-valid;
   *  treated as 0 when absent — never deduped on block creation, but deduped
   *  as stale on updates (0 <= lastSeq), which fails safe: prefer dropping a
   *  chunk over double-applying a replay. */
  seq?: number;
}

/** POST /sessions/:id/shell response. */
export interface ShellRunResponse {
  generation: number;
}

/** Mirrors SessionEvent (src/daemon/run_loop.rs:26). Server-side run broadcasts
 * these on GET /sessions/:id/events (SSE). data shape varies by kind. */
export interface SessionEvent {
  seq: number;
  session_id: string;
  run_id: string;
  kind: SessionEventKind;
  data: Record<string, unknown>;
}

/** Mirrors GlobalEvent (src/daemon/global_events.rs) — one event on the
 * daemon-wide global bus, delivered via SSE (`GET /events`) or the WebSocket
 * push channel (`global` envelopes). `seq` is monotonic per daemon boot. */
export interface GlobalEvent {
  seq: number;
  kind: string;
  data: Record<string, unknown>;
}

/** Response to POST /sessions/:id/run. `run_id` is ALWAYS set — a queued
 *  turn keeps the same id when the scheduler starts it, so the observer can
 *  filter on it immediately. Legacy daemons answered `run_id: ""` +
 *  `queued: true`; `runSessionTurn` falls back to run-id adoption for those. */
export interface RunResponse {
  run_id: string;
  session_id: string;
  queued?: boolean;
  queue_position?: number;
  /** Queue message id, present only when queued — the handle for
   *  "send now" steering (POST /queue/:id/send) and retraction. */
  message_id?: string;
}

/** Response to POST /sessions/:id/compact — user-initiated context
 *  compaction (web twin of the TUI's /compact). `compacted` is false when
 *  there was nothing to summarize (empty session or the summary call
 *  failed); the stored history is intact either way. */
export interface CompactResponse {
  run_id: string;
  session_id: string;
  compacted: boolean;
  summary_chars: number;
  /** Estimated context occupancy of the compacted request view (absent/null
   *  when compaction was a no-op). Refreshes the StatusBar context bar. */
  context_tokens?: number | null;
  /** Present only on a 500: history could not be read/saved. */
  error?: string;
  /** Why compaction did not happen (absent on success). `empty_history` /
   *  `no_summarizable_prefix` are benign no-ops; `summary_failed` means the
   *  summarizer produced no usable summary; `history_io_failed` accompanies
   *  the `error` field on a 500; `cancelled` / `timeout` mean the turn was
   *  aborted (Stop / daemon-side 240s deadline) with history intact. Older
   *  daemons omit the field. */
  reason?:
    | "empty_history"
    | "no_summarizable_prefix"
    | "summary_failed"
    | "history_io_failed"
    | "cancelled"
    | "timeout"
    | null;
  /** Raw messages the summary replaced (only when `compacted` is true). */
  compressed_len?: number;
}

/** Response to GET /sessions/:id/run — active-run reconciliation snapshot
 *  (consumed after a `sync_lost` to decide whether the awaited turn is still
 *  live). `run_id` null = session idle; `queued` counts FIFO messages that
 *  have not started yet. */
export interface SessionRunStatus {
  run_id: string | null;
  queued: number;
}

/** Mirrors QueuedMessage (src/daemon/state.rs) — one entry of the session's
 *  queue (messages submitted while the run slot was busy). `status`:
 *  `pending` = FIFO waiting; `steering` = steered ("send now") into the
 *  active run, injected at its next round boundary. */
export interface QueuedMessage {
  message_id: string;
  message: string;
  plan_mode: boolean;
  run_id: string;
  status: "pending" | "steering" | "claimed";
}

/** Mirrors PendingSubagentPermission (src/daemon/models.rs) — one blocked
 *  policy-Ask waiter, from GET /tools/pending-permissions. */
export interface PendingSubagentPermission {
  request_id: string;
  from: string;
  kind: string;
  tool: string;
  policy_reason: string;
  session_rule: string;
  human_summary: string;
  /** Owning root session id (server-resolved; `from` is the child agent id
   *  for subagent asks). Absent/null when the daemon could not attribute it. */
  session_id?: string | null;
}

export interface ListPendingPermissionsResponse {
  pending: PendingSubagentPermission[];
}

// ── Filesystem browsing (web directory picker) ──────────────────────────────

/** Mirrors DirEntry (src/daemon/fs.rs). */
export interface DirEntry {
  name: string;
  path: string;
  /** Dot-directory (.git, .config …) — frontend de-emphasizes via opacity. */
  is_hidden: boolean;
}

/** Mirrors DirListing (src/daemon/fs.rs). Response to GET /api/v1/fs/dirs. */
export interface DirListing {
  /** Canonicalized absolute path of the listed directory. */
  current: string;
  /** Parent directory, or null at a filesystem root. */
  parent: string | null;
  /** Sorted child directories (hidden ones interleaved). */
  entries: DirEntry[];
}

// ── Workspace file preview (read-only, path-bounded) ────────────────────────

/** One entry of a workspace directory listing. Mirrors FsEntry
 *  (src/daemon/workspace_files.rs). Symlinks are skipped server-side. */
export interface FsEntry {
  name: string;
  is_dir: boolean;
  /** Bytes; 0 for directories or when metadata is unavailable. */
  size: number;
}

/** Mirrors FsEntries. Response to GET /api/v1/fs/entries?path=<dir>.
 *  Directories sort first, names case-insensitive. `truncated` marks the
 *  2000-entry cap — render a "list truncated" hint, don't fetch more. */
export interface FsEntries {
  current: string;
  entries: FsEntry[];
  truncated: boolean;
}

/** Weak version stamp (design D4): mtime+size is enough for the future
 *  optimistic-concurrency check and costs nothing to compute. Both fs
 *  endpoints return it. */
export interface FileVersion {
  mtime_ms: number;
  size: number;
}

/** Client-side union over the two wire shapes of GET /api/v1/fs/file:
 *  JSON `{lines, version}` (UTF-8 text) or `{is_binary, version}`
 *  (non-whitelisted binary — unsupported), and raw bytes (whitelisted
 *  image/PDF mime) wrapped as a Blob with its Content-Type mime. */
export type FileContent =
  | { kind: "text"; lines: string[]; version: FileVersion }
  | { kind: "binary-unsupported"; version: FileVersion }
  | { kind: "blob"; mime: string; blob: Blob };

/** Simplified git change kind (serde snake_case). Mirrors GitChangeKind
 *  (src/daemon/workspace_files.rs): A/? → added, D → deleted, rest → modified. */
export type GitChangeKind = "added" | "modified" | "deleted";

/** One changed file under a workspace root; `path` is relative to that root.
 *  Mirrors GitFileStatus. Response item of GET /api/v1/fs/git-status. */
export interface GitFileStatus {
  path: string;
  status: GitChangeKind;
}

/** One inline-diff row kind. Mirrors DiffLineKind
 *  (src/daemon/workspace_files.rs). */
export type DiffLineKind = "context" | "add" | "delete";

/** One row of a file's full inline diff vs HEAD. The daemon diffs with a
 *  huge context so unchanged lines appear too — `lines` is the complete
 *  new-file content with deleted lines interleaved. Mirrors DiffLine. */
export interface DiffLine {
  kind: DiffLineKind;
  old_no?: number;
  new_no?: number;
  text: string;
}

/** Response of GET /api/v1/fs/git-diff?path=<file>. Mirrors FileDiff. */
export interface FileDiff {
  status: GitChangeKind;
  truncated: boolean;
  lines: DiffLine[];
}

// ── Usage statistics ────────────────────────────────────────────────────────

/** Mirrors `crate::usage::UsageAggregate`. `cost_usd` is null when any call in
 *  the set has unknown pricing (never coerced to 0). */
export interface UsageAggregate {
  calls: number;
  input_tokens: number;
  uncached_input_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
  total_tokens: number;
  cost_usd: number | null;
  unknown_cost_calls: number;
}

export interface UsageGroup {
  key: string;
  aggregate: UsageAggregate;
}

export interface UsageSummary {
  totals: UsageAggregate;
  groups: UsageGroup[];
}

export type UsageGroupBy = "none" | "provider" | "model" | "session";

export interface UsageSummaryQuery {
  group_by?: UsageGroupBy;
  session_id?: string;
  provider?: string;
  model?: string;
  since?: string;
  until?: string;
}

/** Tool-call monitoring: per-invocation outcome / latency aggregates. */

export type ToolCallOutcome = "success" | "failed" | "denied";

export type FailureCategory =
  | "invalid_input"
  | "not_found"
  | "content_mismatch"
  | "permission_denied"
  | "sandbox"
  | "non_zero_exit"
  | "timeout"
  | "io_error"
  | "external_error"
  | "tool_unavailable"
  | "internal";

export interface ToolCallGroup {
  tool_name: string;
  tool_source: string;
  calls: number;
  successes: number;
  failures: number;
  denials: number;
  /** Commands that ran and exited non-zero; excluded from `success_rate`. */
  command_failures: number;
  /** successes / calls; null when calls === 0. */
  success_rate: number | null;
  avg_duration_ms: number;
  p50_duration_ms: number;
  p95_duration_ms: number;
  max_duration_ms: number;
  output_bytes: number;
  /** Top command heads `[head, count]` for command-class tools. */
  command_heads: [string, number][];
}

export interface FailureBucket {
  category: FailureCategory;
  error_code: string | null;
  tool_name: string | null;
  count: number;
}

export interface ToolCallTotals {
  calls: number;
  successes: number;
  failures: number;
  denials: number;
  /** Commands that ran and exited non-zero; excluded from `success_rate`. */
  command_failures: number;
  success_rate: number | null;
  avg_duration_ms: number;
  p50_duration_ms: number;
  p95_duration_ms: number;
  max_duration_ms: number;
  output_bytes: number;
}

export interface TimeoutEntry {
  tool_name: string;
  duration_ms: number;
}

export interface TimeoutStats {
  count: number;
  /** Slowest timeouts first. */
  top: TimeoutEntry[];
}

export interface OversizedStats {
  count: number;
  /** `[tool_name, count]`, most frequent first. */
  by_tool: [string, number][];
}

export interface ToolMetricsSummary {
  totals: ToolCallTotals;
  tools: ToolCallGroup[];
  failure_reasons: FailureBucket[];
  timeouts: TimeoutStats;
  oversized_outputs: OversizedStats;
}

export interface ToolMetricsSummaryQuery {
  session_id?: string;
  tool?: string;
  source?: string;
  since?: string;
  until?: string;
  failures_only?: boolean;
  top?: number;
}

// ── Work-Graph visualization (GET /api/v1/workgraph) ─────────────────────────
//
// Mirrors src/org_graph/snapshot.rs. NodeType serializes PascalCase; audit
// kinds/routes/phases serialize snake_case (serde rename_all).

export interface WorkGraphPlanNodeDto {
  id: string;
  role: string;
}

export interface WorkGraphPlanEdgeDto {
  from: string;
  to: string;
}

export interface WorkGraphPlanDto {
  template_id: string;
  nodes: WorkGraphPlanNodeDto[];
  edges: WorkGraphPlanEdgeDto[];
  /** Anchor phases this plan routes through ("compile_anchor" | "test_anchor" | "verify_gate"). */
  phases: string[];
  revision: number;
}

export interface WorkGraphNodeChainDto {
  id: string;
  goal: string;
  /** "pending" | "running" | "verifying" | "verified" | "failed" */
  status: string;
  retry_count: number;
  start_turn_id: string;
  created_at: string;
}

export interface WorkGraphUnitDto {
  unit_id: string;
  goal: string;
  plan: WorkGraphPlanDto;
  outcome: { passed: boolean; attempts_used: number; summary: string } | null;
}

export interface WorkGraphAuditEventDto {
  node_id: string;
  attempt: number;
  kind: "profile_resolved" | "anchor_completed" | "route_selected" | "adapted" | "decomposed";
  anchor: "compile" | "test" | "verify" | null;
  route: string | null;
  /** Verification profile label ("rust" | "python" | …), snake_case. */
  profile: string | null;
  commands: { command: string; exit_code: number | null; stderr: string }[];
  adapted: {
    reason: Record<string, { consecutive_failures?: number }> | null;
    revision_from: number;
    revision_to: number;
  } | null;
  parent_node_id: string | null;
  timestamp: string;
}

export interface WorkGraphAuditSummaryDto {
  profiles_resolved: number;
  anchors_completed: number;
  compile_failures: number;
  test_failures: number;
  verify_failures: number;
  root_cause_routes: number;
  implement_routes: number;
  completed_routes: number;
  escalated_routes: number;
  plan_adaptations: number;
  decompositions: number;
}

/** One session's read-only Work-Graph snapshot (mirrors SessionGraphSnapshot). */
export interface WorkGraphSessionSnapshot {
  session_id: string;
  graph_depth: number;
  plan: WorkGraphPlanDto | null;
  nodes: WorkGraphNodeChainDto[];
  units: WorkGraphUnitDto[];
  audit_summary: WorkGraphAuditSummaryDto;
  recent_events: WorkGraphAuditEventDto[];
}

/** Response of GET /api/v1/workgraph. */
export interface WorkGraphResponse {
  sessions: WorkGraphSessionSnapshot[];
}
