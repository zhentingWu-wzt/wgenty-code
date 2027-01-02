import { useEffect } from "react";
import type { DaemonClient } from "../api/client";
import { wsChannel } from "../api/wsChannel";
import type { TraceEvent } from "../api/types";
import { useSessionManager } from "../state/sessionManager";
import { useSubagentTraceStore } from "../state/subagentTraceStore";
import { useRateLimitStore } from "../state/rateLimitStore";
import { useUnmatchedPromptStore } from "../state/unmatchedPromptStore";

/**
 * Subscribe to the daemon's trace stream and surface subagent permission
 * prompts as they arrive (design D2.1: push, not poll).
 *
 * ONE global live subscription on the shared WebSocket push channel (no
 * session filter): live progress + permission / question prompts for EVERY
 * session. Cold-start recovery uses one-shot REST instead of a second
 * session-scoped stream:
 * - `GET /tools/pending-permissions` re-surfaces still-blocked prompts after
 *   any (re)connect (pending state otherwise lives only in page memory);
 * - `GET /subagents/trace/replay?session_id=…` replays the active session's
 *   persisted transcript headers (terminal TraceEvent.result) on session
 *   switch and reconnect.
 * The connection itself (connect/backoff/resubscribe) is owned by the
 * wsChannel singleton — this hook only registers handlers, so it adds zero
 * transport connections to the browser's per-origin budget.
 *
 * On `permission_pending` we push the approval into the session store the
 * event's `session_id` points to (falling back to the active session — daemon
 * session ids don't always match local session ids); the PermissionModal
 * renders it and, on user choice, calls `client.resolveSubagentPermission`.
 * `permission_resolved` events clear a prompt answered elsewhere.
 *
 * RECONNECT: the channel owns the backoff loop; on every (re)open it fires
 * onReconnected, where we re-run both recovery paths. Without this, a daemon
 * restart would permanently and silently kill the subagent permission-push
 * channel — the agent would appear to hang while waiting for a prompt that
 * never surfaces.
 */
export function usePermissionTrace(client: DaemonClient | null): void {
  // Session switches re-run the one-shot replay effect below — they must NOT
  // re-register the permanent subscription (handlers are session-agnostic).
  const activeId = useSessionManager((s) => s.activeId);

  // Route a trace event (or a recovered pending permission) to the session
  // store it belongs to: direct local-id hit (bound sessions), then a
  // reverse lookup by daemonId (unbound local sessions get their daemonId
  // only after the first turn).
  //
  // Deliberately NO fallback to the active session: a prompt for another
  // session (another browser tab, a connector/IM session, a subagent run)
  // must not appear on whatever conversation happens to be open — clicking
  // Approve would act on the wrong session. Unmatched prompts are recorded
  // in `useUnmatchedPromptStore` so the status bar shows a badge and opening
  // the right session replays its trace.
  const routeTarget = (sessionId: string) => {
    const m = useSessionManager.getState();
    return (
      m.entries[sessionId] ?? Object.values(m.entries).find((e) => e.daemonId === sessionId)
    );
  };

  // Session a prompt belongs to. Trace events now carry the root session in
  // `session_id`; the pending-permissions snapshot additionally exposes
  // `session_id` because `from` is the child agent id for subagent asks.
  const promptSessionId = (approval: { from: string; session_id?: string | null }) =>
    approval.session_id ?? approval.from;

  // Re-surface still-blocked prompts after a (re)connect or when a session is
  // opened: pending state lives only in memory, so a page refresh, reconnect
  // gap, or opening a session whose prompt arrived while it was not loaded
  // would otherwise leave the daemon's bridges waiting with no modal to answer.
  // Prompts whose session is not loaded are kept in `useUnmatchedPromptStore`
  // (badge) — and are promoted to the session store the moment that session
  // opens, because this runs again on every session switch.
  const recoverPendingPrompts = async () => {
    const m = useSessionManager.getState();
    try {
      const { pending } = await client!.listPendingPermissions();
      const unmatched = useUnmatchedPromptStore.getState();
      for (const p of pending) {
        const sessionId = promptSessionId(p);
        const target = routeTarget(sessionId);
        if (!target) {
          unmatched.push({
            kind: "permission",
            sessionId,
            requestId: p.request_id,
            approval: p,
          });
          continue;
        }
        unmatched.resolve(sessionId, p.request_id);
        target.store.getState().pushSubagentPermission(p);
        m.setStatus(target.id, "awaiting_approval");
      }
    } catch {
      // Best-effort; the next reconnect retries.
    }
    try {
      const { pending } = await client!.listPendingInteractions();
      const unmatched = useUnmatchedPromptStore.getState();
      for (const q of pending) {
        const target = routeTarget(q.session_id);
        if (!target) {
          unmatched.push({
            kind: "question",
            sessionId: q.session_id,
            requestId: q.request_id,
            question: q,
          });
          continue;
        }
        unmatched.resolve(q.session_id, q.request_id);
        // Don't clobber a prompt already surfaced by a live race with the
        // trace stream (pushQuestion dedupes by request_id).
        target.store.getState().pushQuestion(q);
        m.setStatus(target.id, "awaiting_approval");
      }
    } catch {
      // Best-effort; the next reconnect retries.
    }
  };

  const handleEvent = (ev: TraceEvent) => {
    // `progress` events update the subagent trace tree (consumed by
    // SubagentTreePanel). All other kinds are permission/question routing.
    if (!ev.kind || ev.kind === "progress") {
      useSubagentTraceStore.getState().upsertFromEvent(ev);
    }

    // Rate-limit events route by node_id alone — they need no session-store
    // target, so handle them before the target lookup can early-return.
    if (ev.kind === "rate_limited" || ev.kind === "rate_limit_cleared") {
      useRateLimitStore.getState().applyEvent(ev);
      return;
    }

    const target = routeTarget(ev.session_id);
    const unmatched = useUnmatchedPromptStore.getState();
    if (ev.kind === "permission_resolved") {
      if (ev.permission?.request_id) {
        unmatched.resolve(ev.session_id, ev.permission.request_id);
      }
    } else if (ev.kind === "question_resolved") {
      if (ev.question?.request_id) {
        unmatched.resolve(ev.session_id, ev.question.request_id);
      }
    }
    if (!target) {
      // No loaded session owns this event — keep the prompt visible (badge)
      // instead of dropping it or misrouting it to the active session.
      if (ev.kind === "permission_pending" && ev.permission) {
        unmatched.push({
          kind: "permission",
          sessionId: ev.session_id,
          requestId: ev.permission.request_id,
          approval: ev.permission,
        });
      } else if (ev.kind === "question_pending" && ev.question) {
        unmatched.push({
          kind: "question",
          sessionId: ev.session_id,
          requestId: ev.question.request_id,
          question: ev.question,
        });
      }
      return;
    }
    const m = useSessionManager.getState();
    if (ev.kind === "permission_pending" && ev.permission) {
      unmatched.resolve(ev.session_id, ev.permission.request_id);
      target.store.getState().pushSubagentPermission(ev.permission);
      m.setStatus(target.id, "awaiting_approval");
    } else if (ev.kind === "permission_resolved") {
      // Resolved elsewhere (timeout, or another client) — dismiss.
      target.store.getState().clearSubagentPermission();
      // Back to running only if nothing else is still awaiting a decision
      // (a root-tool prompt from the local loop may still be open).
      if (target.status === "awaiting_approval" && !target.store.getState().pendingPermission) {
        m.setStatus(target.id, target.store.getState().isRunning ? "running" : "idle");
      }
    } else if (ev.kind === "question_pending" && ev.question) {
      unmatched.resolve(ev.session_id, ev.question.request_id);
      target.store.getState().pushQuestion(ev.question);
      m.setStatus(target.id, "awaiting_approval");
    } else if (ev.kind === "question_resolved") {
      target.store.getState().clearQuestion();
      if (target.status === "awaiting_approval") {
        m.setStatus(target.id, target.store.getState().isRunning ? "running" : "idle");
      }
    }
  };

  // One-shot recovery for the active session: replay persisted transcript
  // headers (terminal TraceEvent.result). Runs on mount, on every session
  // switch, and after every channel (re)connect — the upsert in the trace
  // store is idempotent (keyed by node), so a full replay doubles as the
  // reconnect gap fill.
  const replayActiveSession = () => {
    const sid = useSessionManager.getState().activeId;
    if (!sid) return;
    const daemonId = useSessionManager.getState().entries[sid]?.daemonId ?? sid;
    void (async () => {
      try {
        for (const ev of await client!.traceReplay(daemonId)) handleEvent(ev);
      } catch {
        // Best-effort; retried on the next reconnect / session switch.
      }
    })();
  };

  useEffect(() => {
    if (!client) return;
    replayActiveSession();
    void recoverPendingPrompts();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [client, activeId]);

  useEffect(() => {
    if (!client) return;

    const unsubTrace = wsChannel.subscribeTrace(handleEvent);
    const unsubReconnect = wsChannel.onReconnected(() => {
      void recoverPendingPrompts();
      replayActiveSession();
    });
    wsChannel.connect();

    return () => {
      unsubTrace();
      unsubReconnect();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [client]);
}
