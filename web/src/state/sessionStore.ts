/**
 * Session store — the bridge between the agent loop and the UI, one instance
 * per chat session.
 *
 * Holds display-oriented message state (streaming-aware), run status, the
 * connection probe result, and a pending-permission slot that
 * `PermissionModal` resolves.
 *
 * The server-side observer (`agent/sessionRunner.ts`) never touches React; it
 * drives this store directly (no App.tsx callback wiring). This keeps the
 * runner testable in isolation and the React layer free of control-flow logic.
 *
 * Created via `createSessionStore()` so each session gets fully isolated
 * state; components subscribe through `sessionContext.tsx`.
 */
import { create } from "zustand";
import type {
  PermissionDecision,
  PermissionRequiredInfo,
  QuestionPayload,
  ShellOutputData,
  StructuredApproval,
  UsageAggregate,
} from "../api/types";
import type { StreamEvent } from "../api/sseParser";
import type { ToolExecution } from "../agent/types";

/** One displayable chat message (richer than the wire `ChatMessage`). */
export interface DisplayMessage {
  id: string;
  role: "user" | "assistant" | "tool";
  /** Rendered text content (streamed for assistant turns). */
  content: string;
  /** Optional reasoning/extraction trace shown above content. */
  reasoning?: string;
  /** Tool-role entries: the invoked tool + args while running. */
  toolName?: string;
  toolArgs?: Record<string, unknown>;
  /** Tool-role entries: final execution result once tool_result arrives. */
  toolExec?: ToolExecution;
  /** For tool messages: id of the tool call this is a result of. */
  toolCallId?: string;
  /** User-role daemon receipt: a delivered background-task result batch
   * (replay path). Rendered as a collapsed receipt card instead of raw
   * JSON text. */
  backgroundReceipt?: BackgroundTaskReceipt;
  /** User-role runtime-injected guidance (replay path): `<system-reminder>`,
   * `<steered-user-message>`, `<child-results>`… — the model-facing control
   * messages the runtime seeds between rounds. TUI keeps these out of its UI
   * track entirely; web folds them into a collapsed notice card. */
  runtimeNotice?: RuntimeNotice;
  /** Whether this assistant message is still streaming. */
  streaming?: boolean;
  /** Round index within the current turn (assistant messages only). */
  round?: number;
  /** Anchor for a daemon-owned `!` shell block (role "tool"): the block's
   *  live state lives in `shellBlocks[generation]`; the card reads it from
   *  the store so streaming updates do not rewrite the message list. */
  shell?: { generation: number };
}

/**
 * Parsed payload of the daemon-injected user message
 * `{"type":"background_task_results","results":[...]}` (see
 * `structured_background_continuation` in src/daemon/run_loop.rs). During
 * streaming this receipt is invisible (the daemon never emits an event for
 * the injected user turn); on reload the saved history replays it — parse
 * and render it as a receipt card instead of the raw JSON.
 */
export interface BackgroundTaskReceipt {
  /** Unique per-message (never deduped across different messages). */
  messageId: string;
  results: BackgroundTaskResultEntry[];
}

/** One completed background task, mirrored from Rust `BackgroundResult`
 * (src/tools/execution/background.rs). Fields optional-tolerant: older
 * sessions may predate a field. */
export interface BackgroundTaskResultEntry {
  task_id: string;
  /** Caller-supplied human-readable label (display only). Absent when the
   *  model gave none — the UI derives a fallback from `command`. */
  name?: string | null;
  command: string;
  exit_code?: number | null;
  success?: boolean;
  stdout?: string;
  stderr?: string;
  /** Wall-clock run time reported by the daemon (ms). Absent on receipts
   *  persisted before the field existed; the UI falls back to an estimate. */
  duration_ms?: number | null;
  /** Set when the daemon reports the command ran outside the OS sandbox. */
  sandbox_bypassed?: boolean;
}

/** One `!` bang shell command block (daemon-owned persistent shell),
 *  mirrored from `shell_output` session events. Keyed by generation.
 *  Rendering contract (aligned with the TUI, Task 6): the `$ cmd` header comes
 *  from `command`; `[exit code N]` renders only for non-zero exits; a zero
 *  exit with no output shows `(no output)`; `^C` for cancelled; the terminal
 *  `cwd_reset` note mirrors the daemon's cwd-restore hint. */
export interface ShellBlock {
  generation: number;
  /** Timeline anchor message id (DisplayMessage with `shell: { generation }`). */
  msgId: string;
  command: string;
  content: string;
  exitCode: number | null;
  cancelled: boolean;
  cwdReset: string | null;
  running: boolean;
  /** Highest SessionEvent seq applied to this block. Out-of-order or replayed
   *  events (`seq <= lastSeq`) are no-ops; equal-text consecutive chunks stay
   *  because the seq advanced. Initialized from the creating event, bumped on
   *  every applied event while `running`. */
  lastSeq: number;
}

/** Lifecycle state of one tracked background command. `running` entries are
 *  created from the `background` tool's `tool_start`; the daemon's completion
 *  receipt (a `background_task_results` user message) flips them to
 *  `completed`. On reload the receipt alone yields a completed entry.
 *  `cancelled` is set locally by the tasks panel's stop button — the daemon
 *  delivers no result for a cancelled task. */
export interface BackgroundTask {
  /** Daemon task id (`bg_N`). Empty (`""`) for a start placeholder whose
   *  tool_result has not yet arrived; bound by `bindBackgroundTask`. */
  task_id: string;
  /** Caller-supplied label (from the `background` tool's `name` arg).
   *  Render via `taskLabel()` — never read this directly for display. */
  name?: string | null;
  command: string;
  status: "starting" | "running" | "completed" | "cancelled";
  /** Wall-clock start (ms epoch); running entries tick the elapsed from here. */
  startedAt: number;
  /** Daemon-reported run time (ms) — set on completion when available. */
  durationMs?: number | null;
  exit_code?: number | null;
  success?: boolean;
  stdout?: string;
  stderr?: string;
  sandbox_bypassed?: boolean;
  /** Display message id of the tool card in the chat timeline (running
   *  placeholder → completed card), so the panel can scroll to it. */
  msgId?: string;
  /** Display message id of the receipt message (completion), if replayed. */
  receiptMsgId?: string;
}

/** Classification of a runtime-injected user message (see
 * `parseRuntimeNotice` in sessionLoad.ts for the producers' exact formats). */
export interface RuntimeNotice {
  /** Short label for the collapsed summary line. */
  kind: "guidance" | "steered" | "child-results" | "continuation";
  /** Human-facing one-line description shown on the collapsed row. */
  title: string;
  /** The injected body (kept for expand). */
  body: string;
}

export type ConnectionStatus = "unknown" | "connected" | "disconnected";

/** Inspector turn-context data — broadcast by daemon after each turn. */
export interface TurnContextLayer {
  label: string;
  source: string;
  char_count: number;
}
export interface TurnContextMemory {
  importance: number;
  memory_type: string;
  content_preview: string;
}
export interface TurnContextMessage {
  role: string;
  content: string;
}
export interface TurnContextUsage {
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  /** Context-window occupancy at the last API call (newer daemons; the
   *  TUI context bar renders the same measure). */
  context_tokens?: number;
  /** Provider prompt-cache hit of the last call (newer daemons; null when
   *  the gateway doesn't report cache hits). */
  cached_tokens?: number | null;
  /** Session-lifetime cache economy (newer daemons; Σ over calls that
   *  reported usage, recomputed server-side). */
  session_cache_totals?: SessionCacheTotals;
  /** Current session's ledger aggregate from the daemon (newer daemons). */
  session_usage?: UsageAggregate | null;
}
/** Session-lifetime cache-economy totals. Denominator is the OpenAI-inclusive
 *  prompt_tokens sum, so `cached / prompt` is the weighted hit rate. */
export interface SessionCacheTotals {
  prompt_tokens: number;
  cached_tokens: number;
  cache_write_tokens: number;
}
export interface TurnContextData {
  layers: TurnContextLayer[];
  recalled_memories: TurnContextMemory[];
  new_messages: TurnContextMessage[];
  reminder: { to_model: string; to_transcript: string | null } | null;
  usage: TurnContextUsage;
}

/**
 * Structured turn error (design D7.3). `kind` distinguishes transport failures
 * (daemon down / network) — which a retry can fix — from upstream LLM errors
 * (rejected prompt, rate limit) which it can't. Only transport errors carry a
 * `retry` callback.
 */
export interface TurnError {
  message: string;
  kind: "transport" | "upstream";
  retry?: () => void;
}

interface PendingPermission {
  info: PermissionRequiredInfo;
  resolve: (decision: PermissionDecision) => void;
}

/** Fine-grained turn phase — the subset of the TUI's AgentPhase
 *  (src/state/agent_phase.rs) the status bar renders. `connecting` and
 *  `compacting` only ever arrive via daemon `phase_changed` events (older
 *  daemons never send them); the rest are derived from the event stream by
 *  sessionRunner. The StatusBar renders the same labels as
 *  src/tui/components/status.rs so both frontends read identically. */
export type AgentPhase =
  | "thinking"
  | "connecting"
  | "streaming"
  | "preparing_tools"
  | "executing"
  | "compacting"
  | "error";

export interface AgentPhaseInfo {
  phase: AgentPhase;
  /** Tool name when phase === "executing". */
  toolName?: string;
  /** Retry position when phase === "connecting" (daemon truth only). */
  attempt?: number;
  maxRetries?: number;
}

let nextId = 1;
const genId = (): string => `m${nextId++}`;

export interface SessionState {
  messages: DisplayMessage[];
  isRunning: boolean;
  /** Error from the most recent turn (shown inline, cleared on next send). */
  lastError: TurnError | null;
  connection: ConnectionStatus;
  modelName: string | null;
  pendingPermission: PendingPermission | null;
  /** Subagent async permission (pushed via trace SSE). Null when none pending. */
  pendingSubagent: StructuredApproval | null;
  /** ask_user_question prompt (pushed via trace SSE). Null when none pending. */
  pendingQuestion: QuestionPayload | null;
  /** Turn context from the most recent turn (inspector data: layers, memories,
   * messages, reminder, token usage). Null before the first turn completes. */
  turnContext: TurnContextData | null;
  /** Real-time context-window occupancy (prompt tokens of the last LLM call),
   * updated live by `usage_update` events mid-turn and by the turn-end
   * `turn_context` snapshot. Null until the first update arrives. */
  contextTokens: number | null;
  /** Provider prompt-cache hit of the last LLM call (tokens); null when the
   *  gateway doesn't report it. Drives the StatusBar cache badge. */
  cachedTokens: number | null;
  /** Session-lifetime cache-economy totals (Σ over calls that reported
   *  usage). Null until the first usage report arrives. Drives the StatusBar
   *  weighted hit-rate badge; recomputed server-side, so it survives compaction. */
  sessionCacheTotals: SessionCacheTotals | null;
  /** Current session's cumulative ledger summary (tokens + known cost).
   *  Null until a turn_context/usage_update from a newer daemon reports it. */
  sessionUsage: UsageAggregate | null;
  /** Fine-grained turn phase (TUI-aligned), derived from SessionEvents by
   *  sessionRunner. Null when no turn is active. */
  agentPhase: AgentPhaseInfo | null;
  /** Wall-clock ms when the current turn started (StatusBar elapsed timer). */
  turnStartedAt: number | null;
  /** Background commands tracked for this session (running + completed),
   *  keyed by task_id. Drives the terminal-style task cards and the
   *  background tasks panel. */
  backgroundTasks: BackgroundTask[];

  /** Live `!` shell blocks keyed by String(generation). Fed by the always-on
   *  `useShellOutput` subscription; the timeline holds only anchor messages
   *  (`DisplayMessage.shell`), the cards read live state from here. */
  shellBlocks: Record<string, ShellBlock>;

  /** FIFO queue of messages waiting to run after the current turn completes.
   *  Mirrors the TUI's `pending_inputs`: while a turn runs, new sends are
   *  queued here and drained by `runSessionTurn` on clean completion. */
  pendingInputs: string[];

  // ── Actions ──────────────────────────────────────────────────────────────
  setConnection: (s: ConnectionStatus) => void;
  setModelName: (n: string | null) => void;
  /** Push a pre-built display message (used when loading a session's history). */
  pushLoadedMessage: (m: DisplayMessage) => void;
  /** Swap the whole display list for `messages` (post-compaction reload:
   *  the daemon rewrote the stored history, merging would lie about context). */
  replaceMessages: (messages: DisplayMessage[]) => void;
  pushUserMessage: (text: string) => void;
  /** Remove the most recent user message (roll back an optimistic send). */
  popUserMessage: () => void;
  /** Start a new assistant message that will be streamed into. */
  beginAssistantRound: (round: number) => string;
  /** Append streamed content/reasoning to the assistant message with `id`. */
  appendAssistant: (id: string, ev: StreamEvent) => void;
  /** Insert a running tool placeholder at its stream position. */
  pushToolStart: (name: string, args: Record<string, unknown>) => string;
  /** Fill a tool placeholder with its execution result. */
  completeTool: (id: string, exec: ToolExecution) => void;
  finalizeAssistant: (id: string) => void;
  setError: (err: TurnError | null) => void;
  setRunning: (b: boolean) => void;
  setTurnContext: (data: TurnContextData) => void;
  /** Live context-occupancy setter (usage_update events). */
  setContextTokens: (n: number) => void;
  /** Live cache-hit setter (usage_update events + turn_context sync). */
  setCachedTokens: (n: number | null) => void;
  /** Session-lifetime cache totals setter (usage_update + turn_context). */
  setSessionCacheTotals: (t: SessionCacheTotals | null) => void;
  /** Current session ledger summary setter (usage_update + turn_context). */
  setSessionUsage: (u: UsageAggregate | null) => void;
  /** Turn phase setter (sessionRunner derives from SessionEvents). */
  setAgentPhase: (p: AgentPhaseInfo | null) => void;
  /** Turn start timestamp setter (paired with agentPhase). */
  setTurnStartedAt: (t: number | null) => void;
  /** Register a running background task (from the `background` tool's
   *  tool_start). No-op when the task_id is already tracked. */
  startBackgroundTask: (task: Omit<BackgroundTask, "status">) => void;
  /** Bind the most recent `starting` placeholder to the daemon's task_id
   *  (parsed from the `background` tool's tool_result). Falls back to
   *  appending a fresh running entry when no placeholder exists. */
  bindBackgroundTask: (
    taskId: string,
    info: { command: string; name?: string | null; msgId?: string },
  ) => void;
  /** Remove a `starting` placeholder whose tool_result carried no task_id
   *  (the spawn was rejected / errored) — otherwise it lingers as a phantom
   *  "running" row in the tasks panel. No-op once the id is bound. */
  dropBackgroundTaskPlaceholder: (msgId: string) => void;
  /** Mark a background task completed with the daemon's result payload.
   *  Unknown task_ids are appended as completed (receipt without a seen
   *  start — e.g. a task started by another client or before reload). */
  completeBackgroundTask: (result: BackgroundTaskResultEntry, receiptMsgId?: string) => void;
  /** Mark a running background task as cancelled by the user (the tasks
   *  panel's stop button). The daemon delivers no result for a cancelled
   *  task, so this local flip is the only completion signal. No-op for
   *  unknown / already-completed ids. */
  cancelBackgroundTaskLocally: (taskId: string) => void;
  /** Rebind a task's chat-timeline message id (the card re-renders through
   *  this store, so the panel can scroll to the latest card). */
  linkBackgroundTaskMessage: (taskId: string, msgId: string) => void;
  /** Apply one `shell_output` event: build / append / finish the block.
   *  Idempotent — replayed events (same generation, same chunk+terminal pair)
   *  and late events after completion are no-ops. */
  applyShellOutput: (data: ShellOutputData) => void;
  /** Drop every `!` shell block (session reset / switch cleanup). */
  clearShellBlocks: () => void;
  /** Append a message to the per-session queue (sent while a turn runs). */
  enqueueInput: (text: string) => void;
  /** Pop the next queued message (FIFO). Returns undefined when empty. */
  shiftPendingInput: () => string | undefined;
  /** Take (remove and return) the queued message at `index` — used by the
   *  "send now" steer action, which hands the text to the daemon's steer
   *  endpoint instead of waiting for the FIFO drain. */
  takePendingInput: (index: number) => string | undefined;
  /** Insert a queued message at `index` (bounded) — restores a taken entry
   *  when the steer handoff failed before daemon-side delivery. */
  insertPendingInput: (index: number, text: string) => void;
  /** Discard all queued messages. */
  clearPendingInputs: () => void;
  /** Replace the queued message at `index` with `text`. */
  editPendingInput: (index: number, text: string) => void;
  /** Remove the queued message at `index`. */
  removePendingInput: (index: number) => void;
  /** Surface a permission prompt; returns a promise the modal resolves. */
  requestPermission: (info: PermissionRequiredInfo) => Promise<PermissionDecision>;
  resolvePermission: (decision: PermissionDecision) => void;
  /** Push a subagent permission prompt (from trace SSE). */
  pushSubagentPermission: (approval: StructuredApproval) => void;
  /** Dismiss the current subagent prompt (after the hook has resolved it). */
  clearSubagentPermission: () => void;
  /** Push an ask_user_question prompt (from trace SSE). */
  pushQuestion: (q: QuestionPayload) => void;
  /** Dismiss the current question prompt. */
  clearQuestion: () => void;
  /** App registers the current turn's AbortController so Stop can abort it. */
  registerAbort: (controller: AbortController | null) => void;
  /** Abort the running turn (no-op if nothing running). */
  stopRunning: () => void;
  clear: () => void;
}

export function createSessionStore() {
  // Per-instance holder for the running turn's AbortController (was module-
  // level in the singleton era — must be per-session now). Kept out of React
  // state on purpose: it's a mutable imperative handle, not render data, and
  // storing it in state would cause needless re-renders.
  let currentAbort: AbortController | null = null;
  // ── Streamed-delta batching (design D3) ─────────────────────────────────
  // `appendAssistant` fires once per provider chunk (often dozens per second
  // during a reasoning-heavy turn). Committing each one immediately re-renders
  // the whole message list per token batch — with ReactMarkdown + shiki in the
  // path that is O(total_content) work per event and froze the UI on long
  // streams. Instead, deltas accumulate here and are committed in one `set`
  // per animation frame. Any other message mutation flushes synchronously
  // first so stream order is preserved; `clear` discards the buffer.
  let pendingDeltas = new Map<string, { content: string; reasoning: string }>();
  let flushHandle: number | null = null;

  return create<SessionState>((set, get) => {
    const flushDeltas = (): void => {
      if (pendingDeltas.size === 0) return;
      const deltas = pendingDeltas;
      pendingDeltas = new Map();
      set((s) => ({
        messages: s.messages.map((m) => {
          const d = deltas.get(m.id);
          // Unknown ids (message removed meanwhile) drop their deltas silently.
          if (!d) return m;
          return {
            ...m,
            content: m.content + d.content,
            reasoning: d.reasoning ? (m.reasoning ?? "") + d.reasoning : m.reasoning,
          };
        }),
      }));
    };

    const scheduleFlush = (): void => {
      if (flushHandle !== null) return;
      if (typeof requestAnimationFrame === "function") {
        flushHandle = requestAnimationFrame(() => {
          flushHandle = null;
          flushDeltas();
        });
      } else {
        // Environments without rAF (non-DOM tests) — a short timeout keeps the
        // same batching semantics deterministically.
        flushHandle = setTimeout(() => {
          flushHandle = null;
          flushDeltas();
        }, 32) as unknown as number;
      }
    };

    return {
      messages: [],
      isRunning: false,
      lastError: null,
      connection: "unknown",
      modelName: null,
      pendingPermission: null,
      pendingSubagent: null,
      pendingQuestion: null,
      turnContext: null,
      contextTokens: null,
      cachedTokens: null,
      sessionCacheTotals: null,
      sessionUsage: null,
      agentPhase: null,
      turnStartedAt: null,
      backgroundTasks: [],
      shellBlocks: {},

      pendingInputs: [],
      setConnection: (s) => set({ connection: s }),
      setModelName: (n) => set({ modelName: n }),

      pushUserMessage: (text) => {
        flushDeltas();
        set((s) => ({ messages: [...s.messages, { id: genId(), role: "user", content: text }] }));
      },

      popUserMessage: () => {
        flushDeltas();
        set((s) => {
          const msgs = [...s.messages];
          for (let i = msgs.length - 1; i >= 0; i--) {
            if (msgs[i].role === "user") {
              msgs.splice(i, 1);
              break;
            }
          }
          return { messages: msgs };
        });
      },

      pushLoadedMessage: (m) => {
        flushDeltas();
        set((s) => {
          if (!m.backgroundReceipt) return { messages: [...s.messages, m] };
          // A receipt IS the completion record: every task it lists is done.
          // Tasks tracked live keep their observed start/card link and gain
          // the result fields; unknown ones are appended as completed.
          const receiptId = m.backgroundReceipt.messageId;
          let tasks = s.backgroundTasks;
          for (const r of m.backgroundReceipt.results) {
            tasks = applyCompletion(tasks, r, receiptId);
          }
          return { messages: [...s.messages, m], backgroundTasks: tasks };
        });
      },

      replaceMessages: (messages) => {
        flushDeltas();
        // Post-compaction reload: the list is replaced wholesale, so rebuild
        // the task list from the receipts it contains (drop stale entries —
        // the daemon rewrote history, anything not in it is gone).
        set({ messages, backgroundTasks: tasksFromReceipts(messages) });
      },

      beginAssistantRound: (round) => {
        flushDeltas();
        const id = genId();
        set((s) => ({
          messages: [...s.messages, { id, role: "assistant", content: "", round, streaming: true }],
        }));
        return id;
      },

      appendAssistant: (id, ev) => {
        if (ev.type !== "contentDelta" && ev.type !== "reasoningDelta") return;
        const cur = pendingDeltas.get(id) ?? { content: "", reasoning: "" };
        if (ev.type === "contentDelta") cur.content += ev.text;
        else cur.reasoning += ev.text;
        pendingDeltas.set(id, cur);
        scheduleFlush();
      },

      pushToolStart: (name, args) => {
        flushDeltas();
        const id = genId();
        set((s) => ({
          messages: [
            ...s.messages,
            { id, role: "tool", content: "", streaming: true, toolName: name, toolArgs: args },
          ],
        }));
        // The `background` tool returns a task_id immediately while the
        // command keeps running daemon-side. Open a `starting` placeholder
        // now (bound to the real id by the tool_result) so the card can show
        // a live timer from the very first moment and the tasks panel lists
        // the task before its id is even known.
        if (name === "background") {
          const command = typeof args.command === "string" ? args.command : "";
          const taskName = typeof args.name === "string" ? args.name : null;
          set((s) => ({
            backgroundTasks: [
              ...s.backgroundTasks,
              {
                task_id: "",
                name: taskName,
                command,
                status: "starting",
                startedAt: Date.now(),
                msgId: id,
              },
            ],
          }));
        }
        return id;
      },

      completeTool: (id, exec) => {
        flushDeltas();
        set((s) => ({
          messages: s.messages.map((m) =>
            m.id === id ? { ...m, streaming: false, toolExec: exec } : m,
          ),
        }));
      },

      finalizeAssistant: (id) => {
        // Synchronous flush so the finalized bubble (and turn-end assertions)
        // sees the complete text immediately — the scheduled rAF may still be
        // pending (its later firing no-ops on the empty buffer).
        flushDeltas();
        set((s) => ({
          messages: s.messages.map((m) => (m.id === id ? { ...m, streaming: false } : m)),
        }));
      },

      setError: (msg) => set({ lastError: msg }),
      setTurnContext: (data) =>
        set((s) => {
          // The turn-end snapshot is authoritative for the same measure the
          // live usage_update events carry, but a replayed/older turn_context
          // must not roll cumulative usage backwards.
          const incoming = data.usage.session_usage;
          const sessionUsage =
            incoming && s.sessionUsage && incoming.calls < s.sessionUsage.calls
              ? s.sessionUsage
              : (incoming ?? s.sessionUsage);
          return {
            turnContext: data,
            contextTokens: data.usage.context_tokens ?? s.contextTokens,
            cachedTokens: data.usage.cached_tokens ?? null,
            sessionCacheTotals: data.usage.session_cache_totals ?? s.sessionCacheTotals,
            sessionUsage,
          };
        }),
      setContextTokens: (n) => set({ contextTokens: n }),
      setCachedTokens: (n) => set({ cachedTokens: n }),
      setSessionCacheTotals: (t) => set({ sessionCacheTotals: t }),
      setSessionUsage: (u) =>
        set((s) => {
          // Live updates and restore/refresh fetches race; a slower earlier
          // snapshot must not roll the cumulative totals backwards.
          if (u && s.sessionUsage && u.calls < s.sessionUsage.calls) {
            return { sessionUsage: s.sessionUsage };
          }
          return { sessionUsage: u };
        }),
      setAgentPhase: (p) => {
        // Delta handlers re-set "streaming" on every chunk; skip identical
        // values so phase subscribers don't re-render per token batch.
        if (p) {
          const cur = get().agentPhase;
          if (
            cur &&
            cur.phase === p.phase &&
            cur.toolName === p.toolName &&
            cur.attempt === p.attempt &&
            cur.maxRetries === p.maxRetries
          ) {
            return;
          }
        }
        set({ agentPhase: p });
      },
      setTurnStartedAt: (t) => set({ turnStartedAt: t }),
      setRunning: (b) => set({ isRunning: b }),

      startBackgroundTask: (task) =>
        set((s) => {
          if (s.backgroundTasks.some((t) => t.task_id === task.task_id)) return {};
          return { backgroundTasks: [...s.backgroundTasks, { ...task, status: "running" }] };
        }),

      bindBackgroundTask: (taskId, info) =>
        set((s) => {
          // Idempotent: a replayed tool_result must not duplicate the task.
          if (s.backgroundTasks.some((t) => t.task_id === taskId)) return {};
          const idx = s.backgroundTasks.findIndex((t) => t.status === "starting");
          const next = [...s.backgroundTasks];
          // A blank name is "no name" so `taskLabel` derives from the command.
          const name = info.name?.trim() ? info.name : null;
          if (idx >= 0) {
            next[idx] = {
              ...next[idx],
              task_id: taskId,
              // tool_start already captured the name from the same args; only
              // fill it in if missing (older daemons may not echo it).
              name: next[idx].name ?? name,
              command: info.command || next[idx].command,
              status: "running",
              msgId: info.msgId ?? next[idx].msgId,
            };
          } else {
            next.push({
              task_id: taskId,
              name,
              command: info.command,
              status: "running",
              startedAt: Date.now(),
              msgId: info.msgId,
            });
          }
          return { backgroundTasks: next };
        }),

      dropBackgroundTaskPlaceholder: (msgId) =>
        set((s) => ({
          backgroundTasks: s.backgroundTasks.filter(
            (t) => !(t.status === "starting" && t.msgId === msgId),
          ),
        })),

      completeBackgroundTask: (result, receiptMsgId) =>
        set((s) => ({
          backgroundTasks: applyCompletion(s.backgroundTasks, result, receiptMsgId),
        })),

      cancelBackgroundTaskLocally: (taskId) =>
        set((s) => ({
          backgroundTasks: s.backgroundTasks.map((t) =>
            isBackgroundTaskLive(t) && t.task_id === taskId
              ? {
                  ...t,
                  status: "cancelled",
                  // Freeze the elapsed counter at the observed wall-clock.
                  durationMs: Math.max(0, Date.now() - t.startedAt),
                }
              : t,
          ),
        })),

      linkBackgroundTaskMessage: (taskId, msgId) =>
        set((s) => ({
          backgroundTasks: s.backgroundTasks.map((t) =>
            t.task_id === taskId ? { ...t, msgId } : t,
          ),
        })),

      applyShellOutput: (data) => {
        // 先同步落掉未提交的流式增量，保证锚点插在当前流式位置之后。必须像
        // 兄弟 action（pushUserMessage 等）一样在 set(...) **之前**调用：
        // zustand 先完整求值 updater，再以其返回值对旧快照做浅合并——嵌套在
        // updater 内部的 flush 刚写入的文本会被外层返回的旧 s.messages 整体
        // 回滚。缓冲为空时 flushDeltas 本身是 no-op。
        flushDeltas();
        set((s) => {
          const key = String(data.generation);
          const terminal = data.exit_code !== null || data.cancelled === true;
          const seq = data.seq ?? 0;
          const existing = s.shellBlocks[key];
          if (existing) {
            if (!existing.running) return {}; // block finished: ignore late events
            // 幂等：同一事件被 WS 重放或乱序到达（seq 不大于已应用值）时
            // 不重复追加——文本相同但 seq 递增的合法连续 chunk 不受影响。
            if (seq <= existing.lastSeq) return {};
            const next: ShellBlock = {
              ...existing,
              content: existing.content + data.chunk,
              exitCode: data.exit_code,
              cancelled: data.cancelled === true,
              cwdReset: data.cwd_reset ?? null,
              running: !terminal,
              lastSeq: seq,
            };
            return { shellBlocks: { ...s.shellBlocks, [key]: next } };
          }
          // F1 契约：daemon 首事件是空 chunk 回执（无回显文本），`command`
          // 字段随每个事件携带——建块只依赖事件里的 command，不依赖首 chunk。
          const msgId = `shell-${key}-${Date.now()}`;
          const block: ShellBlock = {
            generation: data.generation,
            msgId,
            command: data.command,
            content: data.chunk,
            exitCode: data.exit_code,
            cancelled: data.cancelled === true,
            cwdReset: data.cwd_reset ?? null,
            running: !terminal,
            lastSeq: seq,
          };
          const anchor: DisplayMessage = {
            id: msgId,
            role: "tool",
            content: "",
            shell: { generation: data.generation },
          };
          return {
            messages: [...s.messages, anchor],
            shellBlocks: { ...s.shellBlocks, [key]: block },
          };
        });
      },
      clearShellBlocks: () => set({ shellBlocks: {} }),

      enqueueInput: (text) => set((s) => ({ pendingInputs: [...s.pendingInputs, text] })),
      shiftPendingInput: () => {
        const list = [...get().pendingInputs];
        let i = 0;
        while (i < list.length && list[i].trim() === "") i += 1;
        if (i >= list.length) {
          if (list.length > 0) set({ pendingInputs: [] });
          return undefined;
        }
        const [next] = list.splice(i, 1);
        set({ pendingInputs: list });
        return next;
      },
      takePendingInput: (index) => {
        const list = [...get().pendingInputs];
        if (index < 0 || index >= list.length) return undefined;
        const [taken] = list.splice(index, 1);
        set({ pendingInputs: list });
        return taken;
      },
      insertPendingInput: (index, text) => {
        const list = [...get().pendingInputs];
        list.splice(Math.max(0, Math.min(index, list.length)), 0, text);
        set({ pendingInputs: list });
      },
      clearPendingInputs: () => set({ pendingInputs: [] }),
      editPendingInput: (index, text) =>
        set((s) => {
          if (index < 0 || index >= s.pendingInputs.length) return {};
          const next = [...s.pendingInputs];
          next[index] = text;
          return { pendingInputs: next };
        }),
      removePendingInput: (index) =>
        set((s) => ({ pendingInputs: s.pendingInputs.filter((_, i) => i !== index) })),

      requestPermission: (info) =>
        new Promise<PermissionDecision>((resolve) => {
          set({ pendingPermission: { info, resolve } });
        }),

      resolvePermission: (decision) => {
        const pending = get().pendingPermission;
        if (pending) {
          pending.resolve(decision);
          set({ pendingPermission: null });
        }
      },

      pushSubagentPermission: (approval) => {
        // Don't overwrite a prompt the user is actively looking at; the trace hook
        // resolves the current one before the next pending event arrives in
        // practice (the bridge blocks the subagent until resolved).
        if (!get().pendingSubagent) set({ pendingSubagent: approval });
      },

      clearSubagentPermission: () => set({ pendingSubagent: null }),

      pushQuestion: (q) => {
        if (!get().pendingQuestion) set({ pendingQuestion: q });
      },
      clearQuestion: () => set({ pendingQuestion: null }),

      registerAbort: (controller) => {
        currentAbort = controller;
      },

      stopRunning: () => {
        if (currentAbort) {
          currentAbort.abort();
          currentAbort = null;
        }
        // Clear running immediately: the abort unwinds the loop's fetches
        // asynchronously (or may not reach a wedged fetch at all), and the
        // composer gates sends on isRunning — leaving it set makes the Stop
        // button look dead and queues every later message forever. The loop's
        // finally writes the same value again; the double write is idempotent.
        set({ isRunning: false, agentPhase: null, turnStartedAt: null });
      },

      clear: () => {
        // Drop uncommitted deltas entirely — a cleared session must not receive
        // text from the turn it just left behind.
        if (flushHandle !== null) {
          if (typeof requestAnimationFrame === "function") cancelAnimationFrame(flushHandle);
          else clearTimeout(flushHandle as unknown as ReturnType<typeof setTimeout>);
        }
        flushHandle = null;
        pendingDeltas = new Map();
        set({
          messages: [],
          lastError: null,
          pendingPermission: null,
          pendingSubagent: null,
          pendingQuestion: null,
          isRunning: false,
          pendingInputs: [],
          agentPhase: null,
          turnStartedAt: null,
          sessionUsage: null,
          backgroundTasks: [],
          shellBlocks: {},
        });
      },
    };
  });
}

export type SessionStore = ReturnType<typeof createSessionStore>;

/**
 * Rebuild completed background tasks from receipt messages (replay path:
 * history load / post-compaction reload). The daemon persists each
 * completion batch as a `background_task_results` user message, which
 * sessionLoad already parses into `backgroundReceipt` — this turns those
 * into store entries so the tasks panel and cards survive a reload.
 * Duplicate task_ids (re-delivered batches, already deduped by sessionLoad)
 * are collapsed to the first occurrence.
 */
export function tasksFromReceipts(messages: DisplayMessage[]): BackgroundTask[] {
  const out: BackgroundTask[] = [];
  for (const m of messages) {
    if (!m.backgroundReceipt) continue;
    for (const r of m.backgroundReceipt.results) {
      // First occurrence wins for a repeated task id (re-delivered batch).
      if (out.some((t) => t.task_id === r.task_id)) continue;
      out.push(applyCompletion([], r, m.backgroundReceipt.messageId)[0]);
    }
  }
  return out;
}

/** A task still counts as "live" (ticking elapsed, spinner, listed under
 *  Running) while starting or running. `completed` and user-`cancelled`
 *  are both terminal — the single predicate every consumer uses so a new
 *  terminal state cannot be mis-filed as running. */
export function isBackgroundTaskLive(t: BackgroundTask): boolean {
  return t.status === "starting" || t.status === "running";
}

/** Longest derived label before we give up and truncate with an ellipsis. */
const LABEL_MAX_CHARS = 28;

/**
 * Human-readable label for a background task, for one-glance recognition
 * in the tasks panel and chat card.
 *
 * Priority: the model-supplied `name` → a label derived from the command →
 * the task id. Derivation keeps the first "meaningful" verb and its object
 * (`cargo test`, `npm run build`, `python -m pytest`, `sleep 30`) while
 * skipping shell noise: env assignments, `cd x &&`, wrapper commands
 * (`sh -c`, `timeout 60`, `nohup`), and anything after a pipe/redirect/`;`
 * — so `FOO=1 cd app && npm test 2>&1 | tee log` reads as `npm test`.
 */
export function taskLabel(task: Pick<BackgroundTask, "name" | "command" | "task_id">): string {
  const named = task.name?.trim();
  if (named) return truncateLabel(named);
  const derived = deriveCommandLabel(task.command);
  if (derived) return derived;
  return task.task_id || "background";
}

/** Wrappers that add nothing to a label: skip them and what they wrap. */
const WRAPPER_COMMANDS = new Set(["sh", "bash", "zsh", "nohup", "env", "exec", "sudo", "time"]);
/** Flags consumed by wrapper commands that take a value (`timeout 60 cmd`,
 *  `bash -c "cmd"`, `env FOO=1 cmd`). */
const WRAPPER_VALUE_FLAGS = new Set(["-c", "--command"]);
/** Flags that are pure noise in a label (`npm test -- --watch`, `ls -la`). */
const NOISE_FLAGS_PREFIXES = ["--", "-"];

function truncateLabel(s: string): string {
  // `Array.from` so we count code points, not UTF-16 units (CJK labels).
  const chars = Array.from(s);
  return chars.length > LABEL_MAX_CHARS ? `${chars.slice(0, LABEL_MAX_CHARS).join("")}…` : s;
}

function deriveCommandLabel(command: string): string {
  const trimmed = command.trim();
  if (!trimmed) return "";
  // Strip fd redirections first so `2>&1` does not leak its `2` into the
  // label as a bogus object token (`npm test 2>&1 | tee` → `npm test`).
  const noFdRedirect = trimmed.replace(/\d*>&\d*/g, " ");
  // Split into segments on `&&`, `||`, `;`, pipes and redirects. We label by
  // the first segment that does real work — `cd app && npm test` is about
  // `npm test`, the `cd` is just setup.
  const segments = noFdRedirect.split(/\s*(?:&&|\|\||;|\||>|<)\s*/);
  for (const raw of segments) {
    const head = raw.trim();
    if (!head) continue;
    const label = labelSingleCommand(head);
    if (label) return label;
  }
  return "";
}

/** Label one `&&`-free command, or "" when it is pure setup (`cd x`,
 *  `export FOO=1`, a wrapper wrapping nothing). */
function labelSingleCommand(head: string): string {
  // Tokenize on whitespace; quotes are not fully parsed (labels are display
  // only, a stray quote char is harmless) but we do drop quote characters.
  const tokens = head.match(/(?:[^\s"']+|"[^"]*"|'[^']*')+/g) ?? [];
  let i = 0;

  // Skip leading env assignments: `FOO=1 BAR=x cmd …`.
  while (i < tokens.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[i])) i++;
  if (i >= tokens.length) return "";
  // `export FOO=1` / `cd app` are setup, not the task.
  const first = basename(tokens[i]);
  if (first === "export") return "";
  if (first === "cd") return "";

  // Skip wrapper commands and their value-taking flags.
  while (i < tokens.length) {
    const base = basename(tokens[i]);
    if (!WRAPPER_COMMANDS.has(base)) break;
    i++;
    // `timeout 60 cmd`: drop the numeric duration; `bash -c "cmd"`: the next
    // token is the flag handled below.
    while (i < tokens.length && !tokens[i].startsWith("-") && !/[a-zA-Z]/.test(tokens[i])) i++;
    if (i < tokens.length && WRAPPER_VALUE_FLAGS.has(tokens[i])) {
      i++;
      // The value after -c is the real command — recurse into it.
      const inner = tokens[i]?.replace(/^["']|["']$/g, "") ?? "";
      return deriveCommandLabel(inner);
    }
    continue;
  }
  if (i >= tokens.length) return "";

  const verb = basename(tokens[i]);
  i++;
  const parts = [verb];

  // Keep subcommands / package scripts / module names, drop flags and files:
  //   cargo test --release      → cargo test
  //   npm run build -- --watch  → npm run build
  //   python -m pytest tests/   → python -m pytest
  //   docker compose up -d      → docker compose up
  while (i < tokens.length) {
    const tok = tokens[i];
    if (tok === "-m") {
      // `python -m pytest`: keep the module, then stop. Checked before the
      // generic flag skip because `-m` is the one flag that names the task.
      parts.push("-m");
      const mod = tokens[i + 1];
      if (mod && !mod.startsWith("-")) parts.push(mod);
      break;
    }
    if (NOISE_FLAGS_PREFIXES.some((p) => tok.startsWith(p))) break;
    // A path / assignment is the object, not the verb — stop.
    if (tok.includes("/") || tok.includes("=")) break;
    // Subcommand / script / file words (cargo test, npm run build, python
    // server.py). Bare `&` and other shell punctuation fall through here.
    if (!/^[A-Za-z0-9_.]/.test(tok)) break;
    parts.push(tok);
    // `npm run build` / `docker compose up` → verb + up to 2 words is enough.
    if (parts.length >= 3) break;
    i++;
  }

  const label = parts.join(" ");
  return label ? truncateLabel(label) : "";
}

function basename(token: string): string {
  const slash = token.lastIndexOf("/");
  return slash >= 0 ? token.slice(slash + 1) : token;
}

/**
 * Fold one completion result into the task list. A task already tracked
 * (by id) is updated in place — keeping its observed start time and card
 * link — while an unknown id is appended as completed with its start
 * backdated by the reported duration. Pure; used by the live completion
 * event, receipt replay on history load, and the post-compaction rebuild.
 */
function applyCompletion(
  tasks: BackgroundTask[],
  r: BackgroundTaskResultEntry,
  receiptMsgId?: string,
): BackgroundTask[] {
  const duration = typeof r.duration_ms === "number" ? r.duration_ms : null;
  const idx = tasks.findIndex((t) => t.task_id === r.task_id);
  const existing = idx >= 0 ? tasks[idx] : undefined;
  // The receipt's name is authoritative (it is what the daemon persisted);
  // fall back to what we saw at tool_start for older receipts without it.
  const name = r.name?.trim() ? r.name : (existing?.name ?? null);
  const completed: BackgroundTask = {
    task_id: r.task_id,
    name,
    command: r.command,
    status: "completed",
    // Keep the observed start when known; otherwise backdate by the
    // reported duration so "started at" stays truthful.
    startedAt: existing ? existing.startedAt : Date.now() - (duration ?? 0),
    durationMs: duration,
    exit_code: r.exit_code ?? null,
    success: r.success,
    stdout: r.stdout,
    stderr: r.stderr,
    sandbox_bypassed: r.sandbox_bypassed,
    ...(existing?.msgId ? { msgId: existing.msgId } : {}),
    ...(existing?.receiptMsgId || receiptMsgId
      ? { receiptMsgId: existing?.receiptMsgId ?? receiptMsgId }
      : {}),
  };
  if (!existing) return [...tasks, completed];
  const next = [...tasks];
  next[idx] = completed;
  return next;
}
