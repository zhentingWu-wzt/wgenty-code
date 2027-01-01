/**
 * DaemonClient — HTTP thin client for the wgenty-code daemon.
 *
 * Mirrors `src/tui/client.rs` (`DaemonClient`) method-for-method for the MVP
 * surface. All requests go through the Vite dev proxy (`/api/*`), which injects
 * the bearer token server-side (see vite.config.ts) — so this code never
 * touches the secret.
 *
 * Why `fetch` + `response.body` for streaming instead of `EventSource`:
 * EventSource cannot send a POST body or custom headers, but the chat endpoint
 * needs both (POST + the proxied auth header). `fetch` with a streamed
 * `response.body` reader is the correct tool.
 */
import type {
  AddMcpServerRequest,
  AgentDirectoryResponse,
  Automation,
  AutomationInput,
  AutomationListResponse,
  AutomationPatch,
  RunRecord,
  CheckpointInfo,
  CheckpointDiff,
  ConfigResponse,
  ConnectorAuditResponse,
  ConnectorListResponse,
  ConnectorStatus,
  CreateSessionRequest,
  CreateViewerResponse,
  ExecuteToolRequest,
  ExecuteToolResponse,
  FileContent,
  FileVersion,
  FsEntries,
  GetTodosResponse,
  HealthResponse,
  ProvidersResponse,
  QuestionPayload,
  ResetSessionModelResponse,
  ListPendingPermissionsResponse,
  ListTasksResponse,
  LocalAgentViewResponse,
  McpServerInfo,
  McpReloadResponse,
  MemoryListQuery,
  MemoryListResponse,
  MemoryItem,
  MemoryStatus,
  PruneResult,
  ProjectInfo,
  QueuedMessage,
  CompactResponse,
  RunResponse,
  SessionRunStatus,
  SessionInfo,
  SessionResponse,
  ShellRunResponse,
  SkillInfoDto,
  ReloadSkillsResponse,
  SendChildMessageResponse,
  SwitchModelRequest,
  SwitchModelResponse,
  TaskProgressResponse,
  TraceEvent,
  UndoTurnResult,
  WorkGraphResponse,
  WorktreeBinding,
  WorktreeInfo,
  DirListing,
  PermissionMode,
  PermissionModeResponse,
  FileDiff,
  GitFileStatus,
  ChangeArtifactsResponse,
  UsageSummary,
  UsageSummaryQuery,
  ToolMetricsSummary,
  ToolMetricsSummaryQuery,
} from "./types";

/** Error thrown when the daemon returns a non-2xx response. */
export class DaemonError extends Error {
  constructor(
    message: string,
    readonly status: number,
  ) {
    super(message);
    this.name = "DaemonError";
  }
}

async function jsonOrThrow<T>(res: Response): Promise<T> {
  if (!res.ok) {
    // Daemon returns plain text for some errors (e.g. 401 "unauthorized: ...").
    const body = await res.text();
    throw new DaemonError(body || `${res.status} ${res.statusText}`, res.status);
  }
  // 204 No Content carries no JSON body. 201 may (POST /projects returns the
  // created ProjectInfo) or may not (POST /worktrees) — parse what is there.
  if (res.status === 204) return undefined as T;
  if (res.status === 201) {
    const text = await res.text();
    return (text ? JSON.parse(text) : undefined) as T;
  }
  return (await res.json()) as T;
}

/** Human-readable byte size ("12 B", "1.4 MB"). Exported for the file
 *  preview panel header / oversize fallbacks. */
export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n;
  let i = -1;
  do {
    v /= 1024;
    i++;
  } while (v >= 1024 && i < units.length - 1);
  const rounded = v >= 100 ? Math.round(v) : Math.round(v * 10) / 10;
  return `${rounded} ${units[i]}`;
}

/** Direct daemon connection info served by the vite dev middleware. */
export interface DaemonDirectInfo {
  base: string;
  token: string;
}

/**
 * Long-lived SSE streams go DIRECTLY to the daemon origin instead of through
 * the page's origin: browsers cap HTTP/1.1 at ~6 connections per origin, and
 * every permanent stream held through the vite proxy (HMR websocket,
 * heartbeat, trace SSE, per-turn session SSE) consumes one — two app tabs
 * alone exceed the budget and every later fetch (send, stop, health) queues
 * forever, wedging the page. Direct streams get their own per-origin budget
 * on 127.0.0.1:<port>. Resolved fresh per call so a daemon restart (new
 * token/port) is picked up on reconnect.
 *
 * Resolution chain: vite dev exposes `/__daemon-info` (direct 127.0.0.1:<port>
 * origin); when the daemon hosts the bundle itself there is no vite middleware,
 * so the same-origin `GET /auth/bootstrap` endpoint supplies the token and the
 * base is `location.origin + /api/v1`. Returns null when neither is available
 * (old daemon, desktop shell, bootstrap failure) → callers fall back to the
 * same-origin proxy.
 *
 * Also used by the WebSocket push channel (wsChannel) to derive the direct
 * `ws://` URL (token rides the `?token=` query — browser WebSocket APIs
 * cannot set headers).
 */
export async function resolveDaemonDirect(): Promise<DaemonDirectInfo | null> {
  try {
    const res = await fetch("/__daemon-info");
    if (res.ok) {
      const info = (await res.json()) as { port?: number; token?: string };
      if (typeof info.port === "number" && info.token) {
        return { base: `http://127.0.0.1:${info.port}/api/v1`, token: info.token };
      }
    }
  } catch {
    /* fall through */
  }
  // __daemon-info 不可用（hosted 模式无 vite 中间件）。dev 下不尝试：vite dev server
  // 会对未知路径回退返回 index.html（appType: "spa"），徒增一次无效往返。
  if (import.meta.env.DEV) return null;
  try {
    const res = await fetch("/auth/bootstrap");
    if (!res.ok) return null; // 旧 daemon：404 → null → 现行为
    const info = (await res.json()) as { token?: string };
    if (!info.token) return null;
    // 绝对地址保证 wsChannel 的 ws:// 推导成立（设计 §3）
    return { base: location.origin + "/api/v1", token: info.token };
  } catch {
    return null; // 客户端 bootstrap 失败 → 回退现行为（错误处理表）
  }
}

export class DaemonClient {
  /**
   * Construct a client. `base` defaults to `/api/v1` (the Vite proxy prefix),
   * which works in dev. For production deployments, point `base` at the real
   * daemon origin.
   */
  constructor(private readonly base = "/api/v1") {}

  /** token 可用（dev 的 __daemon-info 或 hosted 的 bootstrap）时统一注入
   *  Authorization 头。dev 下 vite 代理本身会注入同值 token，重复无害。 */
  private async authedFetch(url: string, init?: RequestInit): Promise<Response> {
    const direct = await resolveDaemonDirect();
    if (!direct) return fetch(url, init);
    const headers = new Headers(init?.headers);
    headers.set("Authorization", `Bearer ${direct.token}`);
    return fetch(url, { ...init, headers });
  }

  // ── Trusted UI viewer (scoped-agent endpoints) ─────────────────────────────

  /** Cached viewer bearer token (`POST /ui/viewers`). Scoped-agent endpoints
   *  require it in the `x-wgenty-viewer-token` header. Created lazily on first
   *  use; concurrent callers share a single in-flight request. */
  private viewerToken: string | null = null;
  private viewerPromise: Promise<string> | null = null;

  async ensureViewer(): Promise<string> {
    if (this.viewerToken) return this.viewerToken;
    if (!this.viewerPromise) {
      this.viewerPromise = (async () => {
        const res = await this.authedFetch(`${this.base}/ui/viewers`, { method: "POST" });
        const r = await jsonOrThrow<CreateViewerResponse>(res);
        this.viewerToken = r.viewer_token;
        return r.viewer_token;
      })();
      // Clear the in-flight promise on settle so a failure can be retried;
      // viewerToken (set only on success) survives for subsequent calls.
      // The `.catch` only handles the promise *derived* from `.finally` —
      // the original's rejection stays with its caller; without it, a failed
      // viewer bootstrap (daemon unreachable) surfaces as an unhandled
      // rejection (e.g. it fails the vitest run).
      this.viewerPromise
        .finally(() => {
          this.viewerPromise = null;
        })
        .catch(() => {});
    }
    return this.viewerPromise;
  }

  /** Scoped-agent request with stale-viewer recovery (mirrors the TUI's
   *  `send_scoped_request`): a 401/404 on a viewer-authed call almost always
   *  means the daemon restarted with a fresh viewer registry, invalidating the
   *  cached token. Re-create the viewer once and retry; a genuine not-found
   *  simply comes back as the same status on the retry. Without this, the
   *  subagents panel polls 404 forever after any daemon restart. */
  private async scopedFetch(url: string, init?: RequestInit): Promise<Response> {
    const attempt = async (): Promise<Response> => {
      const headers = new Headers(init?.headers);
      headers.set("x-wgenty-viewer-token", await this.ensureViewer());
      return this.authedFetch(url, { ...init, headers });
    };
    const first = await attempt();
    if (first.status !== 401 && first.status !== 404) return first;
    this.viewerToken = null; // force ensureViewer() to mint a fresh token
    return attempt();
  }

  // ── Health / config ────────────────────────────────────────────────────────

  async health(): Promise<HealthResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/health`));
  }

  async getConfig(): Promise<ConfigResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/config`));
  }

  /** GET /api/v1/usage/summary — aggregated token/cost ledger query. */
  async getUsageSummary(query: UsageSummaryQuery = {}): Promise<UsageSummary> {
    const params = new URLSearchParams();
    if (query.group_by) params.set("group_by", query.group_by);
    if (query.session_id) params.set("session_id", query.session_id);
    if (query.provider) params.set("provider", query.provider);
    if (query.model) params.set("model", query.model);
    if (query.since) params.set("since", query.since);
    if (query.until) params.set("until", query.until);
    const qs = params.toString();
    return jsonOrThrow(await this.authedFetch(`${this.base}/usage/summary${qs ? `?${qs}` : ""}`));
  }

  /** GET /api/v1/tool-metrics/summary — tool-call outcome/latency aggregates. */
  async getToolMetricsSummary(query: ToolMetricsSummaryQuery = {}): Promise<ToolMetricsSummary> {
    const params = new URLSearchParams();
    if (query.session_id) params.set("session_id", query.session_id);
    if (query.tool) params.set("tool", query.tool);
    if (query.source) params.set("source", query.source);
    if (query.since) params.set("since", query.since);
    if (query.until) params.set("until", query.until);
    if (query.failures_only) params.set("failures_only", "true");
    if (query.top) params.set("top", String(query.top));
    const qs = params.toString();
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/tool-metrics/summary${qs ? `?${qs}` : ""}`),
    );
  }

  /**
   * PUT /config — partial update of transport settings (max_tokens, timeout,
   * streaming, api_base). Only provided fields are written. Sensitive fields
   * (api_key) are never accepted or returned.
   */
  async updateConfig(
    patch: Partial<Pick<ConfigResponse, "max_tokens" | "timeout" | "streaming" | "api_base">>,
  ): Promise<ConfigResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/config`, {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(patch),
      }),
    );
  }

  /**
   * `session_id` is required daemon-side (server-side paths reject a missing
   * one with 400). Callers pass the active session's daemon id, falling back
   * to the local id — the daemon resolves unknown ids to the main working
   * root, matching the pre-change `"default"` fallback.
   */
  async getPermissionMode(sessionId: string): Promise<PermissionModeResponse> {
    return jsonOrThrow(
      await this.authedFetch(
        `${this.base}/permission-mode?session_id=${encodeURIComponent(sessionId)}`,
      ),
    );
  }

  async setPermissionMode(
    sessionId: string,
    mode: PermissionMode,
  ): Promise<PermissionModeResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/permission-mode`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ mode, session_id: sessionId }),
      }),
    );
  }

  async resetSessionMode(sessionId: string): Promise<PermissionModeResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/permission-mode`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ session_id: sessionId, reset: true }),
      }),
    );
  }

  // ── Automations ─────────────────────────────────────────────────────────────

  private automationUrl(id: string, suffix = ""): string {
    return `${this.base}/automations/${encodeURIComponent(id)}${suffix}`;
  }

  async listAutomations(): Promise<AutomationListResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/automations`));
  }

  async getAutomation(id: string): Promise<Automation> {
    return jsonOrThrow(await this.authedFetch(this.automationUrl(id)));
  }

  async createAutomation(input: AutomationInput): Promise<Automation> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/automations`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(input),
      }),
    );
  }

  async patchAutomation(id: string, patch: AutomationPatch): Promise<Automation> {
    return jsonOrThrow(
      await this.authedFetch(this.automationUrl(id), {
        method: "PATCH",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(patch),
      }),
    );
  }

  async deleteAutomation(id: string): Promise<void> {
    return jsonOrThrow(
      await this.authedFetch(this.automationUrl(id), {
        method: "DELETE",
      }),
    );
  }

  async runAutomation(id: string): Promise<RunRecord> {
    return jsonOrThrow(await this.authedFetch(this.automationUrl(id, "/run"), { method: "POST" }));
  }

  async pauseAutomation(id: string): Promise<Automation> {
    return jsonOrThrow(
      await this.authedFetch(this.automationUrl(id, "/pause"), { method: "POST" }),
    );
  }

  async resumeAutomation(id: string): Promise<Automation> {
    return jsonOrThrow(
      await this.authedFetch(this.automationUrl(id, "/resume"), { method: "POST" }),
    );
  }

  async listAutomationRuns(id: string, limit?: number): Promise<RunRecord[]> {
    const query = limit === undefined ? "" : `?limit=${encodeURIComponent(String(limit))}`;
    return jsonOrThrow(await this.authedFetch(this.automationUrl(id, `/runs${query}`)));
  }

  async rerunAutomationRun(runId: string): Promise<RunRecord> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/automations/runs/${encodeURIComponent(runId)}/rerun`, {
        method: "POST",
      }),
    );
  }

  // ── Connectors ─────────────────────────────────────────────────────────────

  private connectorUrl(platform: string, suffix = ""): string {
    return `${this.base}/connectors/${encodeURIComponent(platform)}${suffix}`;
  }

  /** GET /api/v1/connectors — every known platform, disabled ones included. */
  async listConnectors(): Promise<ConnectorListResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/connectors`));
  }

  /** GET /api/v1/connectors/:platform — desired + live state (404 unknown). */
  async getConnector(platform: string): Promise<ConnectorStatus> {
    return jsonOrThrow(await this.authedFetch(this.connectorUrl(platform)));
  }

  /** PUT /api/v1/connectors/:platform — persist the `enabled` flag. The body is
   *  the boolean verbatim: the daemon whitelists platforms, so the browser
   *  never coerces or infers the flag. */
  async putConnector(platform: string, enabled: boolean): Promise<ConnectorStatus> {
    return jsonOrThrow(
      await this.authedFetch(this.connectorUrl(platform), {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ enabled }),
      }),
    );
  }

  /** GET /api/v1/connectors/:platform/audit — the last `limit` inbound records
   *  in the `inbox.jsonl` window, returned **oldest → newest**. The daemon
   *  applies its own default when `limit` is omitted. */
  async getConnectorAudit(platform: string, limit?: number): Promise<ConnectorAuditResponse> {
    const query = limit === undefined ? "" : `?limit=${encodeURIComponent(String(limit))}`;
    return jsonOrThrow(await this.authedFetch(this.connectorUrl(platform, `/audit${query}`)));
  }

  // ── Tools ──────────────────────────────────────────────────────────────────

  async executeTool(req: ExecuteToolRequest): Promise<ExecuteToolResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/tools/execute`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(req),
      }),
    );
  }

  async approveTool(sessionRule: string): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/tools/approve`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ session_rule: sessionRule }),
      }),
    );
  }

  async unapproveTool(sessionRule: string): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/tools/unapprove`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ session_rule: sessionRule }),
      }),
    );
  }

  /** Resolve a subagent async permission (from the trace SSE push channel).
   *  `sessionRule` lets "always allow" persist the standing rule server-side. */
  async resolveSubagentPermission(
    requestId: string,
    approved: boolean,
    always = false,
    sessionRule?: string,
  ): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/tools/resolve-permission`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          request_id: requestId,
          approved,
          always,
          ...(sessionRule ? { session_rule: sessionRule } : {}),
        }),
      }),
    );
  }

  /** GET /tools/pending-permissions — policy-Ask waiters still blocked
   *  server-side. Used to re-surface prompts after a page refresh or a
   *  trace-stream reconnect (pending state otherwise lives only in memory). */
  async listPendingPermissions(): Promise<ListPendingPermissionsResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/tools/pending-permissions`));
  }

  /** GET /interactions/pending — ask_user_question prompts still blocking a
   *  server-side loop. Reconnect-recovery counterpart of
   *  listPendingPermissions: `question_pending` is push-only (not persisted),
   *  so a page refresh loses the prompt unless it is re-fetched here. */
  async listPendingInteractions(): Promise<{ pending: QuestionPayload[] }> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/interactions/pending`));
  }

  // ── Models ─────────────────────────────────────────────────────────────────

  async listModels(sessionId?: string): Promise<ProvidersResponse> {
    const query = sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : "";
    return jsonOrThrow(await this.authedFetch(`${this.base}/models${query}`));
  }

  async switchModel(req: SwitchModelRequest): Promise<SwitchModelResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/model/switch`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          provider: req.provider,
          model: req.model,
          ...(req.sessionId ? { session_id: req.sessionId } : {}),
        }),
      }),
    );
  }

  async resetSessionModel(sessionId: string): Promise<ResetSessionModelResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/model/reset`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ session_id: sessionId }),
      }),
    );
  }

  // ── Sessions ───────────────────────────────────────────────────────────────

  async listSessions(): Promise<SessionInfo[]> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/sessions`));
  }

  /**
   * Search saved sessions by keyword (matches session name and message content).
   * Daemon-side: GET /sessions/search?q=<query>. Returns sessions across all
   * registered project roots.
   */
  async searchSessions(query: string): Promise<SessionInfo[]> {
    const q = query.trim();
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/search?q=${encodeURIComponent(q)}`),
    );
  }

  async createSession(req: CreateSessionRequest = {}): Promise<SessionResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(req),
      }),
    );
  }

  async loadSession(id: string): Promise<SessionResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(id)}`));
  }

  async deleteSession(id: string): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(id)}`, {
        method: "DELETE",
      }),
    );
  }

  // ── Todos / Tasks ──────────────────────────────────────────────────────────

  async getTodos(sessionId?: string): Promise<GetTodosResponse> {
    const url = sessionId
      ? `${this.base}/todos?session_id=${encodeURIComponent(sessionId)}`
      : `${this.base}/todos`;
    return jsonOrThrow(await this.authedFetch(url));
  }

  async listTasks(sessionId?: string): Promise<ListTasksResponse> {
    const url = sessionId
      ? `${this.base}/tasks?session_id=${encodeURIComponent(sessionId)}`
      : `${this.base}/tasks`;
    return jsonOrThrow(await this.authedFetch(url));
  }

  async taskProgress(): Promise<TaskProgressResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/tasks/progress`));
  }

  /** GET /workgraph - read-only Work-Graph snapshots for every runtime the
   *  daemon owns (selected plan, node chain, decomposition units, audit tail).
   *  Consumed by the WorkGraphPanel's 2s poller. */
  async getWorkGraph(): Promise<WorkGraphResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/workgraph`));
  }

  // ── Memory (Tier 2 ops-panel-api) ──────────────────────────────────────────

  async memoryStatus(): Promise<MemoryStatus> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/memory/status`));
  }

  async listMemory(query: MemoryListQuery = {}): Promise<MemoryListResponse> {
    const params = new URLSearchParams();
    if (query.scope) params.set("scope", query.scope);
    if (query.min_importance !== undefined)
      params.set("min_importance", String(query.min_importance));
    if (query.limit !== undefined) params.set("limit", String(query.limit));
    const qs = params.toString();
    return jsonOrThrow(await this.authedFetch(`${this.base}/memory${qs ? `?${qs}` : ""}`));
  }

  async getMemory(id: string): Promise<MemoryItem> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/memory/${encodeURIComponent(id)}`));
  }

  /**
   * DELETE /memory/:id — delete a single memory. Requires `origin` to select
   * the pool ("project" or "global").
   */
  async deleteMemory(id: string, origin: "project" | "global"): Promise<void> {
    const res = await this.authedFetch(
      `${this.base}/memory/${encodeURIComponent(id)}?origin=${origin}`,
      {
        method: "DELETE",
      },
    );
    if (!res.ok) {
      const body = await res.text();
      throw new DaemonError(body || `${res.status} ${res.statusText}`, res.status);
    }
  }

  async pruneMemory(dryRun = false): Promise<PruneResult> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/memory/prune`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ dry_run: dryRun }),
      }),
    );
  }

  // ── Trace SSE (subagent progress + permission events) ──────────────────────

  /** Fetch a streaming endpoint: direct to the daemon origin when the dev
   *  middleware offers connection info, else through the same-origin proxy.
   *  A 15s watchdog covers ONLY the connect/headers phase — once headers
   *  arrive it is disarmed and the body streams until it ends or the
   *  caller's signal aborts (a body-phase timeout would kill every SSE
   *  stream 15s in).
   *
   *  A watchdog timeout means the browser QUEUED the request behind a full
   *  per-origin budget (~6 HTTP/1.1 connections: trace + global-events +
   *  per-run session streams + duplicate app tabs), not that the daemon is
   *  down. Queued connects succeed as soon as any holder finishes, so one
   *  retry absorbs transient contention instead of surfacing a hard error. */
  private async fetchStream(path: string, signal?: AbortSignal): Promise<Response> {
    const maxAttempts = 2;
    for (let attempt = 1; ; attempt++) {
      const ctl = new AbortController();
      const onUserAbort = () => ctl.abort(signal!.reason);
      if (signal) {
        if (signal.aborted) ctl.abort(signal.reason);
        // Deliberately not removed after connect: the same controller also
        // governs body streaming, so the Stop button keeps working mid-stream.
        else signal.addEventListener("abort", onUserAbort, { once: true });
      }
      const watchdog = setTimeout(
        () => ctl.abort(new DOMException("stream connect timed out", "TimeoutError")),
        15_000,
      );
      try {
        const direct = await resolveDaemonDirect();
        if (direct) {
          try {
            return await fetch(`${direct.base}${path}`, {
              headers: { authorization: `Bearer ${direct.token}` },
              signal: ctl.signal,
            });
          } catch (err) {
            // Only fall back on a network-level failure (Chrome's TypeError
            // "Failed to fetch" — e.g. CORS / Private Network Access blocking
            // the cross-origin hop to 127.0.0.1). User stop and the connect
            // watchdog surface as aborts and must propagate, not be retried
            // through the proxy.
            if (ctl.signal.aborted || !(err instanceof TypeError)) throw err;
            console.warn(
              "[client] direct daemon stream blocked, falling back to same-origin proxy:",
              err,
            );
          }
        }
        return await fetch(`${this.base}${path}`, { signal: ctl.signal });
      } catch (err) {
        // Watchdog-fired (not user-aborted) connect timeout → retry once;
        // a slot usually frees as soon as a concurrent run/stream ends.
        const connectTimeout =
          err instanceof DOMException && err.name === "TimeoutError" && !signal?.aborted;
        if (!connectTimeout || attempt >= maxAttempts) throw err;
        console.warn(
          `[client] ${path}: SSE connect queued >15s ` +
            "(per-origin connection budget exhausted by concurrent streams/tabs?); retrying…",
        );
        // Drop this attempt's user-abort listener so retries don't stack
        // listeners on the caller's signal.
        signal?.removeEventListener("abort", onUserAbort);
      } finally {
        clearTimeout(watchdog);
      }
    }
  }

  /**
   * Open the trace SSE stream (`GET /subagents/trace/stream`, global live).
   * Returns the raw byte stream; the caller parses newline-delimited JSON
   * TraceEvents.
   *
   * This is the push channel for subagent permission prompts (design D2.1):
   * instead of polling /tools/pending-permissions, the frontend subscribes
   * here and dispatches on `event.kind`. Cold-start recovery of terminal
   * results uses the one-shot `traceReplay` below, not a second stream —
   * every permanent SSE connection counts against the browser's per-origin
   * connection budget.
   */
  async traceStream(
    sessionId?: string,
    since?: number,
    /** Aborts the underlying fetch. ESSENTIAL on hook cleanup: without it the
     *  keepalive-only stream never ends and the connection leaks from the
     *  browser's per-origin budget. */
    signal?: AbortSignal,
  ): Promise<{ body: ReadableStream<Uint8Array> }> {
    const params = new URLSearchParams();
    if (sessionId) params.set("session_id", sessionId);
    if (since !== undefined) params.set("since", String(since));
    const query = params.toString();
    const res = await this.fetchStream(
      `/subagents/trace/stream${query ? `?${query}` : ""}`,
      signal,
    );
    if (!res.ok || !res.body) {
      const text = await res.text().catch(() => "");
      throw new DaemonError(text || `${res.status} ${res.statusText}`, res.status);
    }
    return { body: res.body };
  }

  /** One-shot replay of a session's persisted trace headers (JSON, non-SSE).
   *  Replaces the old session-scoped trace stream for cold-start recovery. */
  async traceReplay(sessionId: string, since?: number): Promise<TraceEvent[]> {
    const params = new URLSearchParams({ session_id: sessionId });
    if (since !== undefined) params.set("since", String(since));
    return jsonOrThrow(await this.authedFetch(`${this.base}/subagents/trace/replay?${params}`));
  }

  // ── Scoped agent views (subagent local view + transcript + cancel) ─────────

  /** `GET /agents/self?session_id=<id>` -- root local view (self + direct
   *  children, each with a fresh navigation capability). */
  async getAgentSelf(sessionId: string): Promise<LocalAgentViewResponse> {
    return jsonOrThrow(
      await this.scopedFetch(
        `${this.base}/agents/self?session_id=${encodeURIComponent(sessionId)}`,
      ),
    );
  }

  /** `GET /agents/directory?session_id=<id>` -- full recursive subagent tree
   *  for the session (root agent plus nested children, with depth). */
  async getAgentDirectory(sessionId: string): Promise<AgentDirectoryResponse> {
    return jsonOrThrow(
      await this.scopedFetch(
        `${this.base}/agents/directory?session_id=${encodeURIComponent(sessionId)}`,
      ),
    );
  }

  /** `GET /agents/children/:capability?session_id=<id>` -- navigate one level
   *  into the child bound by `capability`; returns that child's local view. */
  async navigateAgentView(sessionId: string, capability: string): Promise<LocalAgentViewResponse> {
    return jsonOrThrow(
      await this.scopedFetch(
        `${this.base}/agents/children/${encodeURIComponent(capability)}?session_id=${encodeURIComponent(sessionId)}`,
      ),
    );
  }

  /** `GET /agents/children/:capability/transcript?session_id=<id>` -- read the
   *  transcript of the direct child bound by `capability`. */
  async getChildTranscript(
    sessionId: string,
    capability: string,
  ): Promise<{ transcript: unknown }> {
    return jsonOrThrow(
      await this.scopedFetch(
        `${this.base}/agents/children/${encodeURIComponent(capability)}/transcript?session_id=${encodeURIComponent(sessionId)}`,
      ),
    );
  }

  /** `POST /agents/children/:capability/cancel?session_id=<id>` -- cancel the
   *  direct child bound by `capability`. Returns true on 204. */
  async cancelChild(sessionId: string, capability: string): Promise<void> {
    const res = await this.scopedFetch(
      `${this.base}/agents/children/${encodeURIComponent(capability)}/cancel?session_id=${encodeURIComponent(sessionId)}`,
      { method: "POST" },
    );
    if (!res.ok) {
      throw new DaemonError(
        (await res.text().catch(() => "")) || `${res.status} ${res.statusText}`,
        res.status,
      );
    }
  }

  /** `POST /agents/children/:capability/message?session_id=<id>` -- inject a
   *  user message into a running child. The message is drained at its next
   *  round boundary. 409 when the child is already terminal. */
  async sendChildMessage(
    sessionId: string,
    capability: string,
    content: string,
  ): Promise<SendChildMessageResponse> {
    return jsonOrThrow(
      await this.scopedFetch(
        `${this.base}/agents/children/${encodeURIComponent(capability)}/message?session_id=${encodeURIComponent(sessionId)}`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ content }),
        },
      ),
    );
  }

  /** 删除一条尚未被消费的子代理消息。`not_found` = 已被消费（与 404 同义）。 */
  async removeChildMessage(
    sessionId: string,
    capability: string,
    messageId: string,
  ): Promise<"removed" | "not_found"> {
    const res = await this.scopedFetch(
      `${this.base}/agents/children/${encodeURIComponent(capability)}/message/${encodeURIComponent(messageId)}?session_id=${encodeURIComponent(sessionId)}`,
      { method: "DELETE" },
    );
    if (res.status === 404) return "not_found";
    if (!res.ok) {
      throw new DaemonError(
        (await res.text().catch(() => "")) || `${res.status} ${res.statusText}`,
        res.status,
      );
    }
    return "removed";
  }

  /** `POST /sessions/:id/subagents/:nodeId/retry` — re-dispatch a failed
   *  subagent. The daemon injects a retry turn into the session; the parent
   *  agent re-invokes the task tool itself. 202 either starts the turn now
   *  (`queued: false`) or parks it behind the active run (`queued: true`). */
  async retrySubagent(
    sessionId: string,
    nodeId: string,
    signal?: AbortSignal,
  ): Promise<{
    run_id: string;
    queued: boolean;
    queue_position?: number;
    resumed?: boolean;
  }> {
    return jsonOrThrow(
      await this.authedFetch(
        `${this.base}/sessions/${encodeURIComponent(sessionId)}/subagents/${encodeURIComponent(nodeId)}/retry`,
        { method: "POST", signal },
      ),
    );
  }

  // ── Command center: projects / worktrees / skills / checkpoints ────────────

  async listProjects(): Promise<ProjectInfo[]> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/projects`));
  }

  async addProject(path: string): Promise<ProjectInfo> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/projects`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ path }),
      }),
    );
  }

  /** Unregister a project (registry only — files on disk are untouched). */
  async removeProject(path: string): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/projects?path=${encodeURIComponent(path)}`, {
        method: "DELETE",
      }),
    );
  }

  /** List sub-directories of a path for the web directory picker.
   *  Omit `path` to list the user home directory. Read-only, daemon-side. */
  async listDirs(path?: string): Promise<DirListing> {
    const qs = path ? `?path=${encodeURIComponent(path)}` : "";
    return jsonOrThrow(await this.authedFetch(`${this.base}/fs/dirs${qs}`));
  }

  // ── Workspace file preview (read-only, path-bounded) ──────────────────────

  /** `GET /changes/artifacts?session_id=<id>` — Comet change artifact
   *  groups (active + archived) within the workspace boundary. Empty groups
   *  array when the project has no comet dirs. */
  async listChangeArtifacts(): Promise<ChangeArtifactsResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/changes/artifacts`));
  }

  /** `GET /fs/entries?path=<dir>` — mixed listing (dirs first, then files,
   *  case-insensitive) for the workspace file tree. The path must resolve
   *  inside a registered project/worktree root; the daemon 403s otherwise. */
  async listEntries(path: string): Promise<FsEntries> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/fs/entries?path=${encodeURIComponent(path)}`),
    );
  }

  /** `GET /fs/git-status?path=<root>` — changed files (added/modified/deleted,
   *  incl. untracked) under a registered workspace root. Non-git roots return
   *  an empty list; failures degrade to no colors in the file tree. */
  /** `GET /fs/git-diff?path=<file>` — full inline diff vs HEAD (staged +
   *  unstaged) with line numbers; untracked files diff against /dev/null. */
  async gitDiff(path: string): Promise<FileDiff> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/fs/git-diff?path=${encodeURIComponent(path)}`),
    );
  }

  async gitStatus(path: string): Promise<GitFileStatus[]> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/fs/git-status?path=${encodeURIComponent(path)}`),
    );
  }

  /** `GET /fs/file?path=<file>` — file content for the preview panel.
   *  Branches on the response Content-Type (design D3):
   *  - `application/json` → text (`{lines, version}`) or the non-whitelisted
   *    binary marker (`{is_binary, version}` → "binary-unsupported");
   *  - anything else → raw bytes as a Blob with the header's mime. */
  async fetchFile(path: string): Promise<FileContent> {
    const res = await this.authedFetch(`${this.base}/fs/file?path=${encodeURIComponent(path)}`);
    if (!res.ok) {
      const body = await res.text().catch(() => "");
      if (res.status === 413) {
        // Oversize (design D6): the body carries {size, limit} — surface the
        // real numbers readably instead of a bare status line.
        let msg: string | null = null;
        try {
          const info = JSON.parse(body) as { size?: unknown; limit?: unknown };
          if (typeof info.size === "number" && typeof info.limit === "number") {
            msg = `file too large to preview: ${formatBytes(info.size)} exceeds the ${formatBytes(info.limit)} limit`;
          }
        } catch {
          // Non-JSON body — fall through to the raw text below.
        }
        throw new DaemonError(msg || body || `${res.status} ${res.statusText}`, res.status);
      }
      throw new DaemonError(body || `${res.status} ${res.statusText}`, res.status);
    }
    const mime = res.headers.get("content-type") ?? "";
    if (mime.startsWith("application/json")) {
      const data = (await res.json()) as {
        lines?: string[];
        is_binary?: boolean;
        version: FileVersion;
      };
      if (Array.isArray(data.lines)) {
        return { kind: "text", lines: data.lines, version: data.version };
      }
      if (data.is_binary) {
        return { kind: "binary-unsupported", version: data.version };
      }
      // Contract violation (daemon newer/older than web) — fail loudly.
      throw new DaemonError("unexpected /fs/file response shape", res.status);
    }
    const blob = await res.blob();
    return { kind: "blob", mime: mime || blob.type || "application/octet-stream", blob };
  }

  async listWorktrees(project?: string): Promise<WorktreeInfo[]> {
    const qs = project ? `?project=${encodeURIComponent(project)}` : "";
    return jsonOrThrow(await this.authedFetch(`${this.base}/worktrees${qs}`));
  }

  async createWorktree(req: { path: string; branch: string; project?: string }): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/worktrees`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(req),
      }),
    );
  }

  async deleteWorktree(path: string, project?: string): Promise<void> {
    const params = new URLSearchParams({ path });
    if (project) params.set("project", project);
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/worktrees?${params.toString()}`, { method: "DELETE" }),
    );
  }

  async listSkills(): Promise<SkillInfoDto[]> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/skills`));
  }

  /** POST /skills/reload — force a daemon-side rescan of skill directories. */
  async reloadSkills(): Promise<ReloadSkillsResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/skills/reload`, { method: "POST" }));
  }

  // ── MCP servers ────────────────────────────────────────────────────────────

  async listMcpServers(): Promise<McpServerInfo[]> {
    const res = await jsonOrThrow<{ servers: McpServerInfo[] }>(
      await this.authedFetch(`${this.base}/mcp/servers`),
    );
    return res.servers;
  }

  /** POST /mcp/reload — trigger MCP hot reload from the live settings handle. */
  async reloadMcp(): Promise<McpReloadResponse> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/mcp/reload`, { method: "POST" }));
  }

  async addMcpServer(req: AddMcpServerRequest): Promise<void> {
    const res = await this.authedFetch(`${this.base}/mcp/servers`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(req),
    });
    if (!res.ok) throw new DaemonError(await res.text(), res.status);
  }

  async removeMcpServer(name: string): Promise<void> {
    const res = await this.authedFetch(`${this.base}/mcp/servers/${encodeURIComponent(name)}`, {
      method: "DELETE",
    });
    if (!res.ok) throw new DaemonError(await res.text(), res.status);
  }

  async startMcpServer(name: string): Promise<void> {
    const res = await this.authedFetch(
      `${this.base}/mcp/servers/${encodeURIComponent(name)}/start`,
      {
        method: "POST",
      },
    );
    if (!res.ok) throw new DaemonError(await res.text(), res.status);
  }

  async stopMcpServer(name: string): Promise<void> {
    const res = await this.authedFetch(
      `${this.base}/mcp/servers/${encodeURIComponent(name)}/stop`,
      {
        method: "POST",
      },
    );
    if (!res.ok) throw new DaemonError(await res.text(), res.status);
  }

  async listCheckpoints(): Promise<CheckpointInfo[]> {
    return jsonOrThrow(await this.authedFetch(`${this.base}/checkpoints`));
  }

  async checkpointDiff(turnId: string): Promise<CheckpointDiff> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/checkpoints/${encodeURIComponent(turnId)}/diff`),
    );
  }

  async undoTurns(turnIds: string[]): Promise<UndoTurnResult> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/tools/undo-turn`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ turn_ids: turnIds }),
      }),
    );
  }

  // ── Worktree binding / archive (project v1) ────────────────────────────────

  async bindWorktree(
    sessionId: string,
    req: WorktreeBinding,
  ): Promise<{ session_id: string; worktree: WorktreeBinding }> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/worktree`, {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(req),
      }),
    );
  }

  async unbindWorktree(sessionId: string): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/worktree`, {
        method: "DELETE",
      }),
    );
  }

  async setSessionArchived(sessionId: string, archived: boolean): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/archive`, {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ archived }),
      }),
    );
  }

  // ── Server-side run (web as observer) ──────────────────────────────────────

  /** POST /sessions/:id/run — daemon spawns the turn; returns immediately.
   *  A 15s watchdog merges with the caller's signal: a request starved by
   *  the per-origin connection budget must surface as an error, not hang. */
  async runSession(sessionId: string, message: string, signal?: AbortSignal): Promise<RunResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/run`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ message }),
        signal: signal
          ? AbortSignal.any([signal, AbortSignal.timeout(15_000)])
          : AbortSignal.timeout(15_000),
      }),
    );
  }

  /** POST /sessions/:id/cancel — cancel an active run. */
  async cancelRun(sessionId: string): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/cancel`, {
        method: "POST",
      }),
    );
  }

  /** POST /sessions/:id/shell — run one `!` command on the daemon (persistent
   *  shell; output streams back as `shell_output` session events). */
  async postShellCommand(sessionId: string, command: string): Promise<ShellRunResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/shell`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ command }),
      }),
    );
  }

  /** POST /sessions/:id/shell/cancel — interrupt one bang command (newest
   *  when `generation` is omitted). Idempotent. */
  async postShellCancel(sessionId: string, generation?: number): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(
        `${this.base}/sessions/${encodeURIComponent(sessionId)}/shell/cancel`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ generation: generation ?? null }),
        },
      ),
    );
  }

  /** POST /background/tasks/:taskId/cancel — stop one running background
   *  command (the tasks panel's stop button). `cancelled: false` means the
   *  task already finished or is unknown; callers treat that as a no-op. */
  async cancelBackgroundTask(taskId: string): Promise<{ cancelled: boolean }> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/background/tasks/${encodeURIComponent(taskId)}/cancel`, {
        method: "POST",
      }),
    );
  }

  /** POST /sessions/:id/compact — user-initiated context compaction (the
   *  web twin of the TUI's /compact). Synchronous: the daemon summarizes the
   *  conversation with the session's model, persists the summary as the
   *  request-view compaction state (the raw history is kept intact), and
   *  answers once done with the shrunk context-token estimate. `compacted`
   *  is false when there was nothing to compact (or the summary failed) —
   *  check `reason` to tell the two apart. History stays intact either way.
   *  409 while a turn is active. A 300s watchdog bounds the wait: a summarizer
   *  that never answers must surface as an error, not pin "compacting". Long
   *  sessions (hundreds of messages) legitimately take minutes to summarize —
   *  the daemon retries the summarizer once on transient errors — so the
   *  previous 90s budget aborted requests the daemon was still processing. */
  async compactSession(sessionId: string): Promise<CompactResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/compact`, {
        method: "POST",
        signal: AbortSignal.timeout(300_000),
      }),
    );
  }

  /** GET /sessions/:id/run — active-run reconciliation (post-sync_lost). */
  async getRunStatus(sessionId: string): Promise<SessionRunStatus> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/run`),
    );
  }

  /** GET /sessions/:id/queue — the session's queued messages (pending and
   *  steering). Local-only convenience; the authoritative queue state arrives
   *  via queue_update session events. */
  async getQueue(sessionId: string): Promise<QueuedMessage[]> {
    const body = await jsonOrThrow<{ messages?: QueuedMessage[] }>(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/queue`),
    );
    return body.messages ?? [];
  }

  /** POST /sessions/:id/queue/:messageId/send — steer ("send now") a still-
   *  pending queued message into the ACTIVE run: injected as a user message
   *  at the next round boundary. Rejects (409) when no run is active or the
   *  message is already steering/claimed. */
  async steerQueuedMessage(sessionId: string, messageId: string): Promise<QueuedMessage[]> {
    const body = await jsonOrThrow<{ snapshot?: QueuedMessage[] }>(
      await this.authedFetch(
        `${this.base}/sessions/${encodeURIComponent(sessionId)}/queue/${encodeURIComponent(messageId)}/send`,
        { method: "POST" },
      ),
    );
    return body.snapshot ?? [];
  }

  /** GET /sessions/:id/events — SSE stream of SessionEvent from a server-side
   *  run. Without `after` the stream is live-only; with `after` the daemon
   *  replays buffered events with `seq > after` first (or sends sync_lost).
   *  `signal` aborts the underlying fetch (Stop button / connect watchdog).
   *  Long-lived: opened directly against the daemon origin when possible
   *  (see resolveDaemonDirect) so it doesn't consume the page origin's
   *  connection budget. */
  async sessionEvents(
    sessionId: string,
    after?: number,
    signal?: AbortSignal,
  ): Promise<{ body: ReadableStream<Uint8Array> }> {
    const query = after !== undefined ? `?after=${after}` : "";
    const res = await this.fetchStream(
      `/sessions/${encodeURIComponent(sessionId)}/events${query}`,
      signal,
    );
    if (!res.ok || !res.body) {
      const text = await res.text().catch(() => "");
      throw new DaemonError(text || `${res.status} ${res.statusText}`, res.status);
    }
    return { body: res.body };
  }

  /** GET /events — daemon-wide global SSE stream (todos changes, background
   *  results, task-group results, ...). Live-only and low-frequency; clients
   *  realign via the plain GET endpoints after any gap. Long-lived: opened
   *  directly against the daemon origin like sessionEvents. */
  async globalEvents(signal?: AbortSignal): Promise<{ body: ReadableStream<Uint8Array> }> {
    const res = await this.fetchStream(`/events`, signal);
    if (!res.ok || !res.body) {
      const text = await res.text().catch(() => "");
      throw new DaemonError(text || `${res.status} ${res.statusText}`, res.status);
    }
    return { body: res.body };
  }

  /** POST /interactions/:id/resolve — answer a pending ask_user_question. */
  async resolveInteraction(requestId: string, answer: string): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/interactions/${encodeURIComponent(requestId)}/resolve`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ answer }),
      }),
    );
  }
}
