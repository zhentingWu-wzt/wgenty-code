/**
 * Runs one agent turn for a session as a SERVER-SIDE observer (Change 2 of the
 * server-side agent-loop design). The daemon owns the loop (LLM calls + tool
 * execution + persistence); we POST /run, then subscribe to the session's
 * event stream on the shared WebSocket push channel and mirror SessionEvents
 * into the session store for rendering.
 *
 * Replaces the old client-side runAgentLoop driver. Closing the browser no
 * longer kills the turn — the daemon keeps running; reconnect on return.
 *
 * This is THE send entry point — App and any future session UI call
 * `runSessionTurn` and nothing else. Module-level (not a component closure):
 * it only touches the session's store and the passed-in client.
 */
import type { DaemonClient } from "../api/client";
import { DaemonError } from "../api/client";
import { wsChannel } from "../api/wsChannel";
import { sessionMessagesToDisplay } from "./sessionLoad";
import { sessionTitleFromMessage, useSessionManager } from "../state/sessionManager";
import type { SessionStore, RuntimeNotice } from "../state/sessionStore";
import type {
  SessionEvent,
  SessionEventKind,
  SessionRunStatus,
  ShellOutputData,
  ShellRunResponse,
} from "../api/types";
import type { SessionCacheTotals } from "../state/sessionStore";
import type { ToolExecution } from "./types";

/** Shape of `turn_context.usage` we consume for badge sync (subset). */
interface TurnContextUsageLike {
  cached_tokens?: number | null;
  session_cache_totals?: SessionCacheTotals;
}

/** Pending tool invocation (started but not yet resulted). */
interface PendingTool {
  name: string;
  args: Record<string, unknown>;
  /** Store message id of the running placeholder (pushed at tool_start). */
  msgId?: string;
}

/** Mutable per-turn render state shared with handleEvent. */
interface RenderCtx {
  /** id of the current assistant bubble (null until the first text arrives). */
  assistantId: string | null;
  /** Current LLM round number (1-based). */
  round: number;
  /** Set when a turn_done(finish_reason=tool_calls) ends an LLM round; the
   *  next text then opens a new bubble with the incremented round. */
  boundary: boolean;
  pendingTools: PendingTool[];
}

/** How a ws-backed turn observation ended. */
type TurnOutcome = "finished" | "aborted" | "idle" | "stalled";

/** Only daemon-declared terminal events end a turn; stream_error is retryable.
 *
 * Exported for unit tests only — NOT a public product API: product code
 * reaches this through runSessionTurn/observeDaemonRun, which pass it to
 * awaitTurnOverWs as the `isTerminal` seam. */
export function isTerminalEvent(ev: SessionEvent): boolean {
  const roundBoundary = ev.kind === "turn_done" && ev.data.finish_reason === "tool_calls";
  return (ev.kind === "turn_done" || ev.kind === "turn_error") && !roundBoundary;
}

/** Pure render intent for a terminal `turn_error` event — no store, no
 *  session manager, no side effects, so unit tests can assert the mapping
 *  directly; `handleEvent` applies this intent to the session store.
 *
 *  - `message`: `data.message` (fallback "turn failed") — human-facing text.
 *  - `reason`: the daemon's machine-readable end marker (`data.reason`,
 *    mirrored as `stop_reason`) — "cancelled" when the turn was cancelled
 *    (user Stop / automation abort); null for ordinary failures and on
 *    older daemons that omit the field. Watchers key on this field, never
 *    on the message text. Purely additive on the wire.
 *  - `terminal`: always true — a turn_error ends the turn for the observer
 *    regardless of reason (isTerminalEvent agrees). */
export interface TurnErrorIntent {
  message: string;
  reason: string | null;
  terminal: true;
}

/** Map a `turn_error` SessionEvent to its pure render intent (see
 *  [`TurnErrorIntent`]). Exported for unit tests only — NOT a public
 *  product API; `handleEvent` delegates here. */
export function mapSessionEvent(ev: SessionEvent): TurnErrorIntent {
  const message = String(ev.data.message ?? "turn failed");
  const rawReason = ev.data.reason;
  const reason = typeof rawReason === "string" ? rawReason : null;
  return { message, reason, terminal: true };
}

/** After the terminal event, keep the subscription open this long waiting for
 * the daemon's turn_context (published AFTER turn_done, once the final save
 * completes — typically single-digit ms on local disk). Unsubscribing on
 * turn_done races the unsubscribe ahead of the turn_context and permanently
 * loses the turn-end snapshot; if the save still exceeds this window the live
 * usage_update values (identical measure) simply stay on screen. */
const TURN_CONTEXT_GRACE_MS = 500;

/** sync_lost reconciliation probe cadence. The first tick lands here after a
 * sync_lost (post-realign events would disarm the probe before it fires). */
const SYNC_LOST_RECONCILE_MS = 5_000;

/**
 * Observe one session's turn over the shared ws push channel and await its
 * end. The channel owns connection/reconnect and replays from its cursor on
 * reattach (sync_lost realign included), so this is a thin shell: filter to
 * the run, mirror events, resolve on the terminal event.
 *
 * Exported for unit tests (the subscribe/status/fetchRunState seams let the
 * state machine run without the singleton channel or a live daemon).
 *
 * - `acquireRunId` (runSessionTurn): events arriving before the POST /run
 *   response carries the run id are buffered and replayed once it is known —
 *   a fast turn must not finish invisibly in that gap. Resolving `null`
 *   (legacy daemon queued the message with an empty run_id) switches to
 *   adoption mode: no run filter, settle on the first terminal.
 * - Without it (observeDaemonRun): the run id is learned from the first event.
 * - `idleTimeoutMs`: resolve "idle" if not a single event arrived in time
 *   (observer attach gap — the run already finished; its history loads the
 *   normal way).
 * - `stallTimeoutMs`: surface "stalled" when the channel cannot hold ANY
 *   connection for this long mid-turn (daemon down) instead of hanging the
 *   UI in "running" forever — the ws successor of the SSE eventless-drop
 *   guard. A connected-but-quiet turn is NOT a stall (slow LLM is normal).
 * - `fetchRunState`: after a sync_lost (terminal may have fired inside the
 *   lost window) poll the run-state endpoint; settle "finished" once the
 *   awaited run is no longer active while the stream stays quiet.
 */
export function awaitTurnOverWs(opts: {
  daemonSessionId: string;
  abort: AbortSignal;
  onEvent: (ev: SessionEvent) => void;
  isTerminal: (ev: SessionEvent) => boolean;
  /** POST /run. Resolves `null` when a legacy daemon queued the message
   *  (empty `run_id`) — the run id is then adopted from the first event
   *  instead of filtering everything out. */
  acquireRunId?: () => Promise<string | null>;
  idleTimeoutMs?: number;
  stallTimeoutMs?: number;
  /** GET /sessions/:id/run — reconciliation probe armed after a sync_lost
   *  (the terminal event may have fired inside the lost window). */
  fetchRunState?: () => Promise<SessionRunStatus | null>;
  /** Test seams; default to the singleton ws channel. */
  subscribe?: (sessionId: string, handler: (ev: SessionEvent) => void) => { unsubscribe(): void };
  channelStatus?: () => string;
}): Promise<TurnOutcome> {
  const { daemonSessionId, abort, onEvent, isTerminal } = opts;
  return new Promise<TurnOutcome>((resolve, reject) => {
    let settled = false;
    let runId: string | null = null;
    let runIdKnown = false;
    let received = 0;
    const buffer: SessionEvent[] = [];

    const settle = (outcome: TurnOutcome) => {
      if (settled) return;
      settled = true;
      cleanup();
      resolve(outcome);
    };
    const fail = (err: unknown) => {
      if (settled) return;
      settled = true;
      cleanup();
      reject(err);
    };

    let terminalSeen = false;
    let graceTimer: ReturnType<typeof setTimeout> | null = null;
    const finishGrace = () => {
      if (graceTimer !== null) clearTimeout(graceTimer);
      graceTimer = null;
      settle("finished");
    };

    // ── sync_lost reconciliation ──────────────────────────────────────────
    // sync_lost means the daemon's replay window no longer covers our cursor
    // (buffer eviction / restart): the awaited terminal event may already
    // have fired inside the lost window and will never arrive. While the
    // stream stays quiet, poll the run-state endpoint; once the awaited run
    // is no longer active (idle, or replaced by another run) settle
    // "finished" instead of hanging on "running" forever. Any live event
    // disarms the probe — normal terminal handling resumes.
    let reconcileTimer: ReturnType<typeof setInterval> | null = null;
    const armReconcile = () => {
      if (reconcileTimer !== null || !opts.fetchRunState) return;
      reconcileTimer = setInterval(() => {
        void (async () => {
          if (settled) return;
          let st: SessionRunStatus | null = null;
          try {
            st = await opts.fetchRunState!();
          } catch {
            return; // probe failed: keep waiting (stall watchdog still guards)
          }
          if (st === null) return;
          // Adoption mode (runId null): anything still active or queued
          // keeps the wait alive. Run-scoped mode: only OUR run does.
          const keepWaiting =
            runId !== null ? st.run_id === runId : st.run_id !== null || st.queued > 0;
          if (!keepWaiting) settle("finished");
        })();
      }, SYNC_LOST_RECONCILE_MS);
    };
    const disarmReconcile = () => {
      if (reconcileTimer !== null) {
        clearInterval(reconcileTimer);
        reconcileTimer = null;
      }
    };

    const process = (ev: SessionEvent): void => {
      if (settled) return; // post-terminal buffered events are not consumed
      if (ev.kind === "sync_lost") {
        armReconcile(); // the channel realigns its cursor on its own
        return;
      }
      disarmReconcile();
      if (!runIdKnown) {
        if (opts.acquireRunId) {
          buffer.push(ev); // pre-runId events: replayed once the id is known
          return;
        }
        runId = ev.run_id; // observer / queued-legacy mode: adopt the first run
        runIdKnown = true;
      }
      if (runId !== null && ev.run_id !== runId) return; // stale: an earlier run's events
      // The daemon publishes turn_context after turn_done/turn_error (final
      // save first), so a terminal event opens a short grace window: consume
      // ONLY that snapshot, then settle early. Any other trailing event is
      // dropped exactly like the pre-grace behavior.
      if (terminalSeen) {
        if (ev.kind === "turn_context") {
          received += 1;
          onEvent(ev);
          finishGrace();
        }
        return;
      }
      received += 1;
      onEvent(ev);
      if (isTerminal(ev)) {
        terminalSeen = true;
        graceTimer = setTimeout(finishGrace, TURN_CONTEXT_GRACE_MS);
      }
    };

    const subscribe =
      opts.subscribe ??
      ((sid: string, handler: (ev: SessionEvent) => void) =>
        wsChannel.subscribeSession(sid, handler));
    const sub = subscribe(daemonSessionId, process);

    const onAbort = () => settle(received === 0 && opts.idleTimeoutMs ? "idle" : "aborted");
    abort.addEventListener("abort", onAbort, { once: true });

    // Idle guard, upgraded: a quiet stretch is NOT proof that the run is over.
    // A long LLM round (or a run blocked on a question) emits no events for
    // minutes, so an observer that settles "idle" on silence alone would
    // detach mid-run and the session would stop updating (the refresh
    // reattach bug). When a reconcile probe is available, silence first
    // triggers ONE probe: an actually-idle session settles "idle", a still
    // active one keeps waiting under the reconcile cadence until the terminal
    // event arrives or the probe sees the slot go quiet. Without a probe the
    // old behavior stands (settle "idle" on first silence).
    const handleIdleTimeout = async (): Promise<void> => {
      if (received > 0 || settled || !opts.fetchRunState) {
        if (received === 0 && !settled) settle("idle");
        return;
      }
      let st: SessionRunStatus | null = null;
      try {
        st = await opts.fetchRunState();
      } catch {
        settle("idle"); // probe failed: don't hold a phantom "running"
        return;
      }
      if (settled) return;
      if (!st || (st.run_id === null && st.queued === 0)) {
        settle("idle");
        return;
      }
      armReconcile(); // keep waiting; the probe settles when the run ends
    };

    const idleTimer =
      opts.idleTimeoutMs !== undefined
        ? setTimeout(() => {
            void handleIdleTimeout();
          }, opts.idleTimeoutMs)
        : null;

    // Stall watchdog: accumulate time with the channel NOT open. A turn can
    // legitimately run quiet for minutes while connected; only a sustained
    // inability to hold any connection is a transport failure.
    const channelStatus = opts.channelStatus ?? (() => wsChannel.status());
    let closedMs = 0;
    const stallProbe =
      opts.stallTimeoutMs !== undefined
        ? setInterval(() => {
            closedMs = channelStatus() === "open" ? 0 : closedMs + 5_000;
            if (closedMs >= opts.stallTimeoutMs!) settle("stalled");
          }, 5_000)
        : null;

    function cleanup(): void {
      sub.unsubscribe();
      abort.removeEventListener("abort", onAbort);
      if (idleTimer !== null) clearTimeout(idleTimer);
      if (graceTimer !== null) clearTimeout(graceTimer);
      if (stallProbe !== null) clearInterval(stallProbe);
      disarmReconcile();
    }

    if (opts.acquireRunId) {
      const acquire = opts.acquireRunId;
      void (async () => {
        try {
          // `null` = legacy queued response (empty run_id): adoption mode.
          runId = await acquire();
          runIdKnown = true;
          for (const ev of buffer.splice(0)) process(ev);
        } catch (err) {
          fail(err);
        }
      })();
    }
  });
}

/**
  * Resolve the DAEMON-side session id for a local tab, creating the daemon
  * session (and binding it to the tab) when the tab is not bound yet.
  *
  * Every daemon endpoint (`POST /run`, `POST /shell`, `POST /shell/cancel`,
  * the WS session stream) is keyed by the daemon id, never by the local tab
  * id (`web-*`). A fresh tab from WelcomeView / NewSessionModal has
  * `daemonId: null`, and a tab that has already run a turn has a daemon id
  * that differs from its tab id — so callers that pass the tab id either 404
  * or address a session whose events nobody subscribes to.
  *
  * Placeholder names ("Session N") are not sent: an unnamed daemon session
  * gets auto-titled from its first user message instead of keeping a
  * placeholder (or UUID) forever.
  *
  * Rejects when the local session is unknown or the daemon cannot create the
  * session, so the caller can surface an actionable notice.
  */
export async function ensureDaemonSessionId(
  client: DaemonClient,
  sessionId: string,
): Promise<string> {
  const m = useSessionManager.getState();
  const entry = m.entries[sessionId];
  if (!entry) throw new Error(`unknown local session: ${sessionId}`);
  if (entry.daemonId) return entry.daemonId;
  const created = await client.createSession({
    name: entry.named ? entry.name : undefined,
  });
  // Re-read: another caller may have bound the tab while the POST was in
  // flight; never overwrite a freshly bound id with a stale one.
  const current = useSessionManager.getState().entries[sessionId];
  if (current?.daemonId && current.daemonId !== created.id) {
    return current.daemonId;
  }
  useSessionManager.getState().setDaemonId(sessionId, created.id);
  return created.id;
}

export async function runSessionTurn(
  client: DaemonClient,
  sessionId: string,
  text: string,
): Promise<void> {
  const m = useSessionManager.getState();
  const entry = m.entries[sessionId];
  if (!entry) return;
  const store = entry.store;

  // 1. Ensure we have a daemon-side session id (POST /run needs one).
  let daemonId: string;
  try {
    daemonId = await ensureDaemonSessionId(client, sessionId);
  } catch (e) {
    store.getState().setError({
      message: e instanceof Error ? e.message : String(e),
      kind: "transport",
    });
    m.setStatus(sessionId, "error");
    return;
  }

  // 2. Optimistic local render of the user message + running state.
  store.getState().pushUserMessage(text);
  // First user turn of this session? The daemon auto-titles unnamed sessions
  // from this message; the local tab mirrors it after a clean finish.
  const isFirstUserTurn = store.getState().messages.length === 1;
  store.getState().setError(null);
  store.getState().setRunning(true);
  // TUI-aligned phase: a turn starts in "thinking" (the daemon is assembling
  // the prompt / awaiting the first model chunk) — see AgentPhase::Thinking.
  store.getState().setAgentPhase({ phase: "thinking" });
  store.getState().setTurnStartedAt(Date.now());
  m.setStatus(sessionId, "running");
  m.setPreview(sessionId, "");

  // AbortController lets the Stop button cancel the SSE reader; the actual
  // turn cancellation is POST /cancel (see stopSessionTurn below).
  const abort = new AbortController();
  store.getState().registerAbort(abort);

  // Render state for this turn.
  const ctx: RenderCtx = {
    assistantId: null,
    round: 1,
    boundary: false,
    pendingTools: [],
  };

  // Track how this turn ended so the finally block knows whether to drain the
  // queued-input FIFO. Only a clean finish auto-sends the next message — an
  // error or explicit Stop leaves the queue intact for the user to retry.
  let outcome: "ok" | "stopped" | "error" = "ok";

  try {
    // 3. Subscribe BEFORE starting the run. The ws session subscription is
    //    live-only until events flow, so subscribing after POST /run can miss
    //    the whole turn — a fast turn finishes in the gap, and the awaiter
    //    would then wait forever for a turn_done that already fired (the
    //    "sent a message, nothing happens" race). Events predating the POST
    //    response are buffered until the run id is known.
    // 4. Await the turn's end over the shared channel: the channel replays
    //    from its cursor when the connection drops mid-turn (the daemon's
    //    per-session buffer covers the gap), and the stall watchdog turns a
    //    sustained daemon outage into a transport error instead of an
    //    eternal "running" spinner.
    const outcomeWs = await awaitTurnOverWs({
      daemonSessionId: daemonId,
      abort: abort.signal,
      onEvent: (ev) => handleEvent(ev, store, sessionId, ctx),
      isTerminal: isTerminalEvent,
      acquireRunId: async () => {
        const resp = await client.runSession(daemonId, text, abort.signal);
        // Legacy daemon queued the message (empty run_id): adopt the id from
        // the first event rather than filtering every event out (the
        // pre-fix "sent a message, nothing happens" freeze). Current daemons
        // always return the pre-minted id, queued or not.
        return resp.run_id || null;
      },
      fetchRunState: () => client.getRunStatus(daemonId),
      stallTimeoutMs: 60_000,
    });
    if (outcomeWs === "stalled") {
      throw new Error("session event channel disconnected (daemon unreachable)");
    }
  } catch (err) {
    const isAbort =
      abort.signal.aborted ||
      (err instanceof DOMException && err.name === "AbortError") ||
      (err instanceof Error && err.message === "aborted");
    if (isAbort) {
      outcome = "stopped";
      // User hit stop — the reader/fetch was cancelled; the daemon turn may
      // still be running server-side. Status set by stopSessionTurn.
    } else {
      const msg = err instanceof Error ? err.message : String(err);
      outcome = "error";
      store.getState().setError({
        message: msg,
        kind: "transport",
        retry: () => runSessionTurn(client, sessionId, text),
      });
      m.setStatus(sessionId, "error");
    }
  } finally {
    store.getState().registerAbort(null);
    if (ctx.assistantId) store.getState().finalizeAssistant(ctx.assistantId);
    store.getState().setRunning(false);
    store.getState().setAgentPhase(null);
    store.getState().setTurnStartedAt(null);
    if (m.entries[sessionId]?.store.getState().lastError === null) {
      m.setStatus(sessionId, "idle");
    }
    // Drain the next queued message only on a clean finish — not on error or
    // explicit stop. Mirrors the TUI's pending_inputs / start_next_turn.
    if (outcome === "ok") {
      const cur = m.entries[sessionId];
      if (isFirstUserTurn && cur && !cur.named) {
        m.renameSession(sessionId, sessionTitleFromMessage(text));
      }
      const next = store.getState().shiftPendingInput();
      if (next) void runSessionTurn(client, sessionId, next);
    }
  }
}

/** Cancel an active server-side turn (Stop button). */
export async function stopSessionTurn(client: DaemonClient, sessionId: string): Promise<void> {
  const m = useSessionManager.getState();
  const entry = m.entries[sessionId];
  if (!entry?.daemonId) return;

  // Abort the SSE reader locally (so the fetch loop unwinds).
  entry.store.getState().stopRunning();

  // Tell the daemon to cancel the run.
  try {
    await client.cancelRun(entry.daemonId);
  } catch {
    // Best-effort; the daemon may have already finished.
  }
  m.setStatus(sessionId, "idle");
}

/**
 * Run one `!` command for a local tab, addressed by the DAEMON session id.
 *
 * `useShellOutput` subscribes to `entry.daemonId` (and subscribes to nothing
 * while it is null), so posting to the local tab id would run the command on
 * a session whose `shell_output` events reach no subscriber — the user sees
 * no block at all. Resolves the daemon id first (creating the daemon session
 * when the tab is still unbound), then posts.
 *
 * Rejects when the daemon session cannot be created; the caller turns that
 * into an actionable composer notice.
 */
export async function postShellToDaemon(
  client: DaemonClient,
  sessionId: string,
  command: string,
): Promise<ShellRunResponse> {
  const daemonId = await ensureDaemonSessionId(client, sessionId);
  return client.postShellCommand(daemonId, command);
}

/**
 * Cancel every running `!` command of a local tab, addressed by the DAEMON
 * session id (see `postShellToDaemon`). Best-effort: an unbound tab has no
 * daemon shell state to cancel, and cancel is idempotent on the daemon.
 */
export async function stopSessionShellCommands(
  client: DaemonClient,
  sessionId: string,
): Promise<void> {
  const entry = useSessionManager.getState().entries[sessionId];
  if (!entry) return;
  const running = Object.values(entry.store.getState().shellBlocks).filter((b) => b.running);
  if (running.length === 0) return;
  let daemonId: string;
  try {
    daemonId = await ensureDaemonSessionId(client, sessionId);
  } catch {
    return;
  }
  // Best-effort: a network error on cancel must not surface as an unhandled
  // rejection from the fire-and-forget caller (`void stopSessionShellCommands`
  // in App.tsx). The daemon's cancel is idempotent and the shell dies with the
  // session anyway, so a failed cancel is safe to swallow.
  await Promise.all(
    running.map((b) => client.postShellCancel(daemonId, b.generation).catch(() => {})),
  );
}

/**
 * User-initiated context compaction (the web twin of the TUI's /compact).
 *
 * The daemon summarizes the conversation with the session's model, persists
 * the compacted request view state (summary + boundary + micro-compaction
 * frontier) while keeping the raw history, and answers once done
 * (synchronous POST /compact). While it runs the session shows the same
 * "compacting" phase a mid-turn auto-compaction uses (phase_changed events
 * ride the session's normal ws stream); after it finishes the local message
 * list is reloaded from the daemon (authoritative) and the context bar is
 * refreshed from the response's estimate.
 */
export async function compactSessionTurn(client: DaemonClient, sessionId: string): Promise<void> {
  const m = useSessionManager.getState();
  const entry = m.entries[sessionId];
  if (!entry) return;
  const store = entry.store;
  const daemonId = entry.daemonId;
  if (!daemonId) {
    store.getState().setError({
      message: "Start a conversation before compacting context.",
      kind: "upstream",
    });
    return;
  }
  if (store.getState().isRunning) {
    // Persistent inline feedback: the daemon would answer 409 anyway, so
    // explain why the command did nothing instead of silently returning.
    store.getState().setError({
      message: "A turn is running — stop it before compacting.",
      kind: "upstream",
    });
    return;
  }

  // Subscribe BEFORE POST /compact (same race-avoidance order as
  // runSessionTurn). The daemon publishes phase_changed(compacting) →
  // usage_update → phase_changed(thinking, compacted:true) → turn_done on the
  // session stream: the live phase and context bar follow those events while
  // the synchronous POST is still pending. The streamed compacted:true
  // notice is suppressed during the reload below (replaceMessages would wipe
  // it); one authoritative notice is appended from the POST response instead.
  const ctx: RenderCtx = {
    assistantId: null,
    round: 1,
    boundary: false,
    pendingTools: [],
  };
  let runId: string | null = null;
  let adoptedRunId: string | null = null;
  let reloading = false;
  const sub = wsChannel.subscribeSession(daemonId, (ev) => {
    if (ev.kind === "sync_lost") return;
    if (runId === null) {
      // Adopt the run id from the first event so phase/usage updates stay
      // live while the synchronous POST is still in flight. (The session was
      // idle before we subscribed, so every event here belongs to this run.)
      if (adoptedRunId === null && ev.run_id) adoptedRunId = ev.run_id;
      if (adoptedRunId && ev.run_id !== adoptedRunId) return;
    } else if (ev.run_id !== runId) {
      return;
    }
    // The authoritative reload below wipes the timeline and appends ONE
    // notice from the POST response; apply the phase transition here but
    // suppress the streamed notice card so it is never duplicated.
    if (ev.kind === "phase_changed" && ev.data.phase === "thinking" && ev.data.compacted === true) {
      store.getState().setError(null);
      store.getState().setAgentPhase({ phase: "thinking" });
      return;
    }
    if (reloading) return; // authoritative reload below owns the final state
    handleEvent(ev, store, sessionId, ctx);
  });

  store.getState().setError(null);
  store.getState().setRunning(true);
  store.getState().setAgentPhase({ phase: "compacting" });
  store.getState().setTurnStartedAt(Date.now());
  m.setStatus(sessionId, "running");

  try {
    const resp = await client.compactSession(daemonId);
    runId = resp.run_id || adoptedRunId || null;
    reloading = true;

    // Reload the session history from the daemon (authoritative). The raw
    // transcript stays intact; the compacted request view lives in metadata.
    const full = await client.loadSession(daemonId);
    store.getState().replaceMessages(sessionMessagesToDisplay(full.messages ?? []));

    if (resp.compacted) {
      if (typeof resp.context_tokens === "number") {
        store.getState().setContextTokens(resp.context_tokens);
      }
      pushCompactionNotice(store, resp.summary_chars, resp.compressed_len);
    } else if (resp.reason === "summary_failed" || resp.reason === "cancelled" || resp.reason === "timeout") {
      // The daemon ended the turn with history intact: the summarizer
      // produced nothing, the user pressed Stop, or the daemon-side deadline
      // fired. None of these are "nothing to compact" — say so.
      store.getState().setError({
        message:
          resp.reason === "cancelled"
            ? "Compact cancelled — history kept intact."
            : resp.reason === "timeout"
              ? "Compact timed out on the daemon — history kept intact. Retry, or compact a shorter session."
              : "Compact failed — the summarizer produced no summary.",
        kind: "upstream",
      });
      useSessionManager.getState().setStatus(sessionId, "error");
    } else {
      // Benign no-op: surface it inline so the timeline owns the feedback.
      pushSessionNotice(store, "无需压缩", "当前会话没有可压缩的历史。");
    }
  } catch (e) {
    // `AbortSignal.timeout()` rejects with a DOMException named
    // "TimeoutError" (browser and Node agree). DOMException is NOT an
    // `instanceof Error`, so duck-type on `name` rather than the prototype.
    // Unlike a transport failure, the daemon is still summarizing at that
    // point and holds the run claim until its own 240s deadline or a Stop —
    // tell the user what to do instead of a bare "signal timed out".
    const isTimeout = typeof e === "object" && e !== null && "name" in e && e.name === "TimeoutError";
    const msg = e instanceof Error ? e.message : String(e);
    store.getState().setError(
      isTimeout
        ? {
            message:
              "Compact timed out — the daemon may still be summarizing. Wait a moment and retry, or press Stop to release the session.",
            kind: "upstream",
          }
        : { message: `compact failed: ${msg}`, kind: "transport" },
    );
    useSessionManager.getState().setStatus(sessionId, "error");
  } finally {
    sub.unsubscribe();
    store.getState().setRunning(false);
    store.getState().setAgentPhase(null);
    store.getState().setTurnStartedAt(null);
    // Fresh manager state (setStatus above re-rendered entries); the same
    // guard as runSessionTurn: a hard error keeps the error status visible.
    const cur = useSessionManager.getState().entries[sessionId];
    if (cur && cur.store.getState().lastError === null) {
      useSessionManager.getState().setStatus(sessionId, "idle");
    }
  }
}

/** Display-only runtime notice appended to the live timeline. Nothing is
 *  written to the daemon history — this is client feedback, so the session's
 *  own timeline (not a vanishing toast) carries it. */
let noticeSeq = 0;
export function pushSessionNotice(
  store: SessionStore,
  title: string,
  body: string,
  kind: RuntimeNotice["kind"] = "continuation",
): void {
  store.getState().pushLoadedMessage({
    id: `runtime-notice-${Date.now()}-${++noticeSeq}`,
    role: "user",
    content: "",
    runtimeNotice: { kind, title, body },
  });
}

/** Inline "context compacted" notice appended to the live timeline after a
 *  successful compaction (user-initiated or mid-turn auto). Mirrors the
 *  replayed `parseRuntimeNotice` "continuation" card so both paths read the
 *  same. Display-only: nothing is written to the daemon history. */
function pushCompactionNotice(
  store: SessionStore,
  summaryChars: number,
  compressedLen?: number,
): void {
  const parts = [`Summary ~${summaryChars} chars`];
  if (typeof compressedLen === "number") parts.push(`${compressedLen} messages summarized`);
  pushSessionNotice(store, "上下文已压缩", parts.join(" · "));
}

/**
 * "Send now" (steer) the queued message at `index` into the ACTIVE run.
 *
 * Local pending inputs are NOT yet on the daemon (they are sent only when
 * the current turn finishes cleanly), so steering is a two-step handoff:
 *
 * 1. `POST /run` with the text — the daemon is busy, so it answers
 *    `queued: true` + `message_id` (the message lands in its FIFO).
 * 2. `POST /queue/:message_id/send` — the daemon moves it from the FIFO
 *    into the run's injection buffer; the next round boundary injects it
 *    as a user message into the RUNNING turn.
 *
 * The message is removed from the local list only after both steps succeed.
 * A 409 on step 2 (turn just finished) leaves it queued daemon-side — the
 * local entry is restored so the UI stays truthful, and the daemon
 * scheduler will run it as a normal next turn anyway.
 */
export async function steerQueuedInput(
  client: DaemonClient,
  sessionId: string,
  index: number,
): Promise<void> {
  const m = useSessionManager.getState();
  const entry = m.entries[sessionId];
  if (!entry) return;
  const store = entry.store;
  const daemonId = entry.daemonId;
  if (!daemonId) return;

  // 0. Take it out of the local list optimistically (restored on failure).
  const text = store.getState().takePendingInput(index)?.trim();
  if (!text) return;
  // Render immediately: the steered message shows in the transcript now —
  // the daemon injects it into the running turn's next round.
  store.getState().pushUserMessage(text);

  try {
    // 1. Enqueue daemon-side (busy run → message_id).
    const resp = await client.runSession(daemonId, text);
    if (!resp.queued || !resp.message_id) {
      // No active run daemon-side: it started as a normal turn. Render state
      // was already pushed; the event channel (if attached) renders the rest.
      return;
    }
    // 2. Steer it into the active run.
    try {
      await client.steerQueuedMessage(daemonId, resp.message_id);
    } catch (e) {
      // 409: the run ended between the two calls. The message is safely
      // queued daemon-side and the scheduler will start it as its own turn;
      // nothing to restore locally — the FIFO drain skip is correct because
      // the daemon now owns delivery.
      const status = e instanceof DaemonError ? e.status : 0;
      if (status !== 409) throw e;
    }
  } catch (e) {
    // The handoff failed before daemon-side delivery: put the text back at
    // its queue position so nothing is lost, and surface the error.
    const msg = e instanceof Error ? e.message : String(e);
    store.getState().setError({ message: `send-now failed: ${msg}`, kind: "transport" });
    store.getState().insertPendingInput(index, text);
  }
}

/** Local session ids with an observer already attached (dedup). */
const observingRuns = new Set<string>();

/** Apply one `shell_output` session event to the owning session's store.
 *  Thin wrapper so the live subscription (`useShellOutput`) and tests share
 *  one entry point. */
export function applyShellOutput(store: SessionStore, data: ShellOutputData): void {
  store.getState().applyShellOutput(data);
}

/**
 * Attach to a DAEMON-INITIATED run (e.g. the task-group synthesis continuation
 * the daemon's scheduler spawns when subagents finish) and mirror its events
 * into the store — web otherwise only renders runs it started itself, so
 * server-side continuations were invisible until a manual refresh.
 *
 * `daemonSessionId` is the daemon-side session id carried by the global
 * `task_group_result` event. No-op when the session is unknown here, already
 * has a locally-driven turn (that path renders its own events), or already
 * has an observer attached.
 */
export async function observeDaemonRun(
  client: DaemonClient,
  daemonSessionId: string,
): Promise<void> {
  const m = useSessionManager.getState();
  const entry = Object.values(m.entries).find((e) => e.daemonId === daemonSessionId);
  if (!entry) return;
  const sessionId = entry.id;
  const store = entry.store;
  if (store.getState().isRunning || observingRuns.has(sessionId)) return;
  observingRuns.add(sessionId);

  store.getState().setError(null);
  store.getState().setRunning(true);
  store.getState().setAgentPhase({ phase: "thinking" });
  store.getState().setTurnStartedAt(Date.now());
  m.setStatus(sessionId, "running");
  const abort = new AbortController();
  store.getState().registerAbort(abort);

  const ctx: RenderCtx = {
    assistantId: null,
    round: 1,
    boundary: false,
    pendingTools: [],
  };

  try {
    // Idle guard: the daemon broadcasts task_group_result right before it
    // spawns the continuation, so events should arrive almost immediately.
    // If none do (the run finished in the attach gap, or the broadcast was
    // for another client's claim), resolve "idle" — don't hold "running"
    // forever; the turn is persisted and shows up via the normal history
    // load. The run id is adopted from the first event seen.
    await awaitTurnOverWs({
      daemonSessionId,
      abort: abort.signal,
      onEvent: (ev) => handleEvent(ev, store, sessionId, ctx),
      isTerminal: isTerminalEvent,
      idleTimeoutMs: 20_000,
      stallTimeoutMs: 60_000,
      // Reconcile a sync_lost that swallows the continuation's terminal
      // event: adoption mode keeps waiting while any run is active or any
      // message is queued, settles once the session goes idle.
      fetchRunState: () => client.getRunStatus(daemonSessionId),
    });
  } catch {
    // Transport failure while acquiring the run: exit quietly. An observed
    // run is daemon-owned — its lifecycle doesn't depend on us.
  } finally {
    observingRuns.delete(sessionId);
    store.getState().registerAbort(null);
    if (ctx.assistantId) store.getState().finalizeAssistant(ctx.assistantId);
    store.getState().setRunning(false);
    store.getState().setAgentPhase(null);
    store.getState().setTurnStartedAt(null);
    const mgr = useSessionManager.getState();
    if (mgr.entries[sessionId]?.store.getState().lastError === null) {
      mgr.setStatus(sessionId, "idle");
    }
    // A message queued while the observed run held "running" drains now.
    const next = store.getState().shiftPendingInput();
    if (next) void runSessionTurn(client, sessionId, next);
  }
}

/**
 * Ensure a text target bubble exists, splitting LLM rounds: after a
 * turn_done(tool_calls) boundary, the first text of the next round closes the
 * previous bubble and opens a new one with round+1.
 */
function openBubbleForText(ctx: RenderCtx, store: SessionStore): void {
  if (ctx.boundary) {
    ctx.boundary = false;
    ctx.round += 1;
    if (ctx.assistantId) store.getState().finalizeAssistant(ctx.assistantId);
    ctx.assistantId = store.getState().beginAssistantRound(ctx.round);
  } else if (!ctx.assistantId) {
    ctx.assistantId = store.getState().beginAssistantRound(ctx.round);
  }
}

/** Map a SessionEvent to store mutations (the rendering contract).
 *
 * Besides per-event rendering, each event advances the TUI-aligned
 * `agentPhase` (mirrors src/tui/components/status.rs transitions):
 * delta → streaming; turn_done(tool_calls) → preparing_tools;
 * tool_start → executing{name}; tool_result → thinking (next round);
 * turn_error → error. */
/** Extract the task_id from the `background` tool's JSON result
 *  (`{"success":true,"task_id":"bg_1","message":…}`). Returns null for a
 *  non-JSON or failed-start payload (nothing to track then). */
function parseBackgroundTaskId(content: string): string | null {
  try {
    const parsed = JSON.parse(content) as { task_id?: unknown; success?: unknown };
    return typeof parsed.task_id === "string" && parsed.task_id.length > 0 ? parsed.task_id : null;
  } catch {
    return null;
  }
}

function handleEvent(
  ev: SessionEvent,
  store: SessionStore,
  sessionId: string,
  ctx: RenderCtx,
): void {
  const s = store.getState();
  switch (ev.kind as SessionEventKind) {
    case "content_delta": {
      const text = String(ev.data.text ?? "");
      s.setAgentPhase({ phase: "streaming" });
      openBubbleForText(ctx, store);
      s.appendAssistant(ctx.assistantId!, { type: "contentDelta", text });
      useSessionManager.getState().setPreview(sessionId, text);
      break;
    }
    case "stream_error": {
      const message = String(ev.data.message ?? "stream error");
      s.setError({ message, kind: "upstream" });
      break;
    }
    case "reasoning_delta": {
      const text = String(ev.data.text ?? "");
      s.setAgentPhase({ phase: "streaming" });
      openBubbleForText(ctx, store);
      s.appendAssistant(ctx.assistantId!, { type: "reasoningDelta", text });
      break;
    }
    case "tool_start": {
      const name = String(ev.data.name ?? "unknown");
      const args = (ev.data.args as Record<string, unknown>) ?? {};
      s.setAgentPhase({ phase: "executing", toolName: name });
      // The placeholder appears at its stream position so the user sees the
      // call start (running card) before the result arrives.
      const msgId = store.getState().pushToolStart(name, args);
      ctx.pendingTools.push({ name, args, msgId });
      break;
    }
    case "tool_result": {
      const name = String(ev.data.name ?? "unknown");
      const args = (ev.data.args as Record<string, unknown>) ?? {};
      const content = String(ev.data.content ?? "");
      const metadata = ev.data.metadata as Record<string, unknown> | undefined;
      // Tools finished: the next LLM round starts (Thinking, per TUI).
      s.setAgentPhase({ phase: "thinking" });
      const pending = ctx.pendingTools.shift();
      const exec: ToolExecution = {
        call: {
          id: `server-${ev.seq}`,
          type: "function",
          function: {
            name: pending?.name ?? name,
            arguments: JSON.stringify(pending?.args ?? args),
          },
        },
        response: {
          success: !content.toLowerCase().startsWith("error"),
          content,
          metadata,
        },
      };
      if (pending?.msgId) store.getState().completeTool(pending.msgId, exec);
      // The `background` tool answers with the daemon's task_id; bind the
      // `starting` placeholder opened at tool_start so the task card and
      // panel can track the command until its completion receipt lands.
      const pendingName = pending?.name ?? name;
      if (pendingName === "background") {
        const taskId = parseBackgroundTaskId(content);
        if (taskId) {
          const toolArgs = (pending?.args ?? args) as Record<string, unknown>;
          store.getState().bindBackgroundTask(taskId, {
            command: String(toolArgs.command ?? ""),
            name: typeof toolArgs.name === "string" ? toolArgs.name : null,
            msgId: pending?.msgId,
          });
        } else if (pending?.msgId) {
          // Spawn rejected / errored: no task was ever created daemon-side.
          store.getState().dropBackgroundTaskPlaceholder(pending.msgId);
        }
      }
      break;
    }
    case "turn_done": {
      const finishReason = String(ev.data.finish_reason ?? "");
      // finish_reason tool_calls only ends one LLM round — the following
      // tool_start/tool_result belong to the just-ended round, and the next
      // content_delta opens a new round bubble.
      if (finishReason === "tool_calls") {
        ctx.boundary = true;
        // Tools are about to execute (TUI PreparingTools).
        s.setAgentPhase({ phase: "preparing_tools" });
      } else if (finishReason === "length" || finishReason === "max_tokens") {
        // The provider hit the token budget and the daemon's auto-continue
        // retries (bounded) could not complete the answer either. Surface it
        // inline in the session timeline instead of a vanishing toast.
        pushSessionNotice(
          store,
          "响应已截断",
          "达到 max_tokens 上限，自动续写重试后仍未完成。请重发请求，或调高 max_tokens。",
        );
      }
      break; // finalization handled by the finally block
    }
    case "turn_error": {
      // Pure mapping (mapSessionEvent) keeps the reason surface testable;
      // the terminal behavior is identical for cancelled and ordinary
      // errors — only the message reaches the store.
      const intent = mapSessionEvent(ev);
      s.setError({ message: intent.message, kind: "upstream" });
      s.setAgentPhase({ phase: "error" });
      useSessionManager.getState().setStatus(sessionId, "error");
      break;
    }
    case "turn_context": {
      // Inspector data for the completed turn — store for InspectorPanel.
      s.setTurnContext(ev.data as unknown as import("../state/sessionStore").TurnContextData);
      // Sync the live cache-hit badge with the authoritative turn-end usage.
      const turnUsage = (ev.data as { usage?: TurnContextUsageLike }).usage;
      const turnCached = turnUsage?.cached_tokens;
      s.setCachedTokens(typeof turnCached === "number" ? turnCached : null);
      const totals = turnUsage?.session_cache_totals;
      if (totals && typeof totals.prompt_tokens === "number") {
        s.setSessionCacheTotals({
          prompt_tokens: totals.prompt_tokens,
          cached_tokens: totals.cached_tokens,
          cache_write_tokens: totals.cache_write_tokens,
        });
      }
      break;
    }
    case "usage_update": {
      // Live context-occupancy feed (prompt tokens of the last LLM call) +
      // the same call's prompt-cache hit for the StatusBar badge.
      const promptTokens = Number(ev.data.prompt_tokens);
      if (Number.isFinite(promptTokens) && promptTokens >= 0) {
        s.setContextTokens(promptTokens);
      }
      const cached = ev.data.cached_tokens;
      s.setCachedTokens(typeof cached === "number" ? cached : null);
      const totals = ev.data.session_totals as
        import("../state/sessionStore").SessionCacheTotals | undefined;
      if (totals && typeof totals.prompt_tokens === "number") {
        s.setSessionCacheTotals({
          prompt_tokens: totals.prompt_tokens,
          cached_tokens: totals.cached_tokens,
          cache_write_tokens: totals.cache_write_tokens,
        });
      }
      // Newer daemons include the session ledger aggregate in each usage event
      // so the session view refreshes mid-turn without waiting for turn end.
      const sessionUsage = ev.data.session_usage as
        import("../api/types").UsageAggregate | null | undefined;
      if (sessionUsage && typeof (sessionUsage as { calls?: unknown }).calls === "number") {
        s.setSessionUsage(sessionUsage);
      }
      break;
    }
    case "save":
      break; // daemon persisted; nothing to do client-side
    case "shell_output":
      // Bang shell blocks are owned by the always-on `useShellOutput`
      // subscription (they must render while no turn is running). Doing it
      // here as well would double-apply during a turn; the hook is the single
      // consumer and `applyShellOutput` is replay-idempotent anyway.
      break;
    case "queue_update": {
      // Queue steering reconcile (send-now): daemon-side truth about the
      // session queue. Web's local pendingInputs is the source of truth for
      // messages not yet handed to the daemon (the FIFO drain owns those),
      // so this event intentionally does NOT rewrite pendingInputs — the
      // steer runner already removed the steered entry, and the daemon
      // snapshot here is for queue panels / debugging. No action needed.
      break;
    }
    case "phase_changed": {
      // Daemon-truth phase (v2 status contract): authoritative when present.
      // The local derivation above stays as the fallback for older daemons
      // that never send this event; values it can already derive
      // (preparing_tools) simply agree.
      const phase = String(ev.data.phase ?? "");
      if (
        phase === "thinking" ||
        phase === "connecting" ||
        phase === "preparing_tools" ||
        phase === "compacting"
      ) {
        const attempt = Number(ev.data.attempt);
        const maxRetries = Number(ev.data.max_retries);
        s.setError(null);
        s.setAgentPhase({
          phase,
          ...(phase === "connecting" && Number.isFinite(attempt)
            ? {
                attempt,
                maxRetries: Number.isFinite(maxRetries) ? maxRetries : undefined,
              }
            : {}),
        });
      }
      // A successful compaction (mid-turn auto, or the daemon-driven /compact
      // turn) always rides phase_changed back to "thinking" with
      // `compacted: true` — surface one inline notice card (display-only,
      // nothing is written to the daemon history). Older daemons omit the
      // field and simply show no card.
      if (phase === "thinking" && ev.data.compacted === true) {
        const summaryChars = Number(ev.data.summary_chars);
        const compressedLen = Number(ev.data.compressed_len);
        pushCompactionNotice(
          store,
          Number.isFinite(summaryChars) ? summaryChars : 0,
          Number.isFinite(compressedLen) ? compressedLen : undefined,
        );
      }
      break;
    }
  }
}
