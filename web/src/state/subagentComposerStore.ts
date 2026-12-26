/**
 * Bridge between SubagentDetailPanel (which resolves the scoped navigation
 * capability via polling) and the App-level Composer (which owns send/stop).
 * The panel publishes its target on mount/poll; the App routes Composer
 * callbacks to the child inbox while a subagent tab is active.
 *
 * Also owns the per-subagent pending-message queue. The queue is client
 * state keyed by the server-issued `message_id`: items enter on a successful
 * send and leave when a progress view / trace frame reports the id in
 * `consumed_message_ids`, when the user deletes them, or when the subagent
 * reaches a terminal state.
 */
import { create } from "zustand";

import { DaemonError } from "../api/client";

export interface PendingChildMessage {
  messageId: string;
  text: string;
  sentAt: number;
}

export interface SubagentComposerTarget {
  targetCap: string | null;
  rootSessionId: string | null;
  /** Agent id of the subagent the active tab points at (queue key). */
  agentId: string | null;
  terminal: boolean;
  /** Queued messages per agent id; survives tab switches (spec: 队列按 subagent 隔离). */
  pendingChildMessages: Record<string, PendingChildMessage[]>;
  setTarget: (
    cap: string | null,
    rootSessionId: string | null,
    terminal: boolean,
    agentId?: string | null,
  ) => void;
  clear: () => void;
  /** Remove every queue (tests / session reset). */
  clearAllQueues: () => void;
  enqueueChildMessage: (agentId: string, messageId: string, text: string) => void;
  /** Drop the matching items for `agentId`; returns how many were removed. */
  markChildMessagesConsumed: (agentId: string, messageIds: string[]) => number;
  removeChildMessage: (agentId: string, messageId: string) => boolean;
  /** Drop the whole queue for `agentId`; returns how many were discarded. */
  clearChildMessages: (agentId: string) => number;
  /** Queue head for `agentId` or `null`（读助手，同时暴露为 store 方法以方便组件）。 */
  oldestChildMessage: (agentId: string) => PendingChildMessage | null;
}

export const useSubagentComposerStore = create<SubagentComposerTarget>((set, get) => ({
  targetCap: null,
  rootSessionId: null,
  agentId: null,
  terminal: false,
  pendingChildMessages: {},
  setTarget: (targetCap, rootSessionId, terminal, agentId = null) =>
    set({ targetCap, rootSessionId, terminal, agentId }),
  // Only the routing target is cleared on unmount — queued messages belong
  // to the agent, not to the tab, and must survive switching away and back.
  clear: () => set({ targetCap: null, rootSessionId: null, agentId: null, terminal: false }),
  clearAllQueues: () => set({ pendingChildMessages: {} }),

  enqueueChildMessage: (agentId, messageId, text) => {
    const queue = get().pendingChildMessages[agentId] ?? [];
    if (queue.some((m) => m.messageId === messageId)) return;
    set({
      pendingChildMessages: {
        ...get().pendingChildMessages,
        [agentId]: [...queue, { messageId, text, sentAt: Date.now() }],
      },
    });
  },

  markChildMessagesConsumed: (agentId, messageIds) => {
    const queue = get().pendingChildMessages[agentId];
    if (!queue || queue.length === 0 || messageIds.length === 0) return 0;
    const consumed = new Set(messageIds);
    const kept = queue.filter((m) => !consumed.has(m.messageId));
    const removed = queue.length - kept.length;
    if (removed === 0) return 0;
    set({
      pendingChildMessages: { ...get().pendingChildMessages, [agentId]: kept },
    });
    return removed;
  },

  removeChildMessage: (agentId, messageId) => {
    const queue = get().pendingChildMessages[agentId];
    if (!queue || !queue.some((m) => m.messageId === messageId)) return false;
    set({
      pendingChildMessages: {
        ...get().pendingChildMessages,
        [agentId]: queue.filter((m) => m.messageId !== messageId),
      },
    });
    return true;
  },

  clearChildMessages: (agentId) => {
    const queue = get().pendingChildMessages[agentId];
    if (!queue || queue.length === 0) return 0;
    const next = { ...get().pendingChildMessages };
    delete next[agentId];
    set({ pendingChildMessages: next });
    return queue.length;
  },

  oldestChildMessage: (agentId) =>
    get().pendingChildMessages[agentId]?.[0] ?? null,
}));

/** Oldest queued message for `agentId` (queue head) or `null`. Non-reactive
 *  module-level convenience wrapper over the store method — use for one-off
 *  reads; subscribe via the hook when a component must re-render on change. */
export function oldestChildMessage(
  agentId: string,
): PendingChildMessage | null {
  return useSubagentComposerStore.getState().oldestChildMessage(agentId);
}

/** Test-only: replace one agent's queue wholesale. */
export function setChildMessagesForTest(
  agentId: string,
  messages: PendingChildMessage[],
): void {
  useSubagentComposerStore.setState((s) => ({
    pendingChildMessages: { ...s.pendingChildMessages, [agentId]: messages },
  }));
}

/** Pure routing decision for the App-level Composer (unit-testable). */
export type ComposerRoute =
  | { kind: "child"; sessionId: string; cap: string; agentId: string }
  | { kind: "main" };

export function resolveComposerTarget(
  activeTabId: string | null,
  target: Pick<SubagentComposerTarget, "targetCap" | "rootSessionId" | "terminal" | "agentId">,
): ComposerRoute {
  if (
    activeTabId?.startsWith("subagent:") &&
    target.targetCap &&
    target.rootSessionId &&
    !target.terminal
  ) {
    // Tab ids are `subagent:<nodeId>` and nodeId === agent_id, so the whole
    // suffix is the agent id — do not split on ':' (ids may legitimately
    // contain it). The store's `agentId` (published by the detail panel) wins
    // when present; the tab id is the fallback.
    return {
      kind: "child",
      sessionId: target.rootSessionId,
      cap: target.targetCap,
      agentId: target.agentId ?? activeTabId.slice("subagent:".length),
    };
  }
  return { kind: "main" };
}

export interface ChildSendTarget {
  sessionId: string;
  cap: string;
  agentId: string;
}

type SendFn = (
  sessionId: string,
  cap: string,
  content: string,
) => Promise<{ queued: boolean; message_id: string | null }>;

/** Outcome of [`sendChildMessageOrReport`]. `notice` is what the caller should
 *  surface inline (the queue itself is the success feedback — spec: 发送 SHALL
 *  NOT 以 toast 作为唯一反馈); `null` means enqueued, say nothing. */
export type ChildSendOutcome =
  | { ok: true }
  | { ok: false; notice: { kind: "error"; text: string } };

/**
 * Send a message to a subagent inbox and enqueue it on success. Returns the
 * notice the caller should display (if any) instead of touching the UI, so
 * this module stays free of presentation concerns.
 */
export async function sendChildMessageOrReport(
  target: ChildSendTarget,
  text: string,
  send: SendFn,
): Promise<ChildSendOutcome> {
  try {
    const res = await send(target.sessionId, target.cap, text);
    if (!res.message_id) {
      // `message_id` is `Option<String>` on the wire (types.ts); a null/empty
      // id can never be reconciled against `consumed_message_ids`, so it is a
      // failed send.
      return { ok: false, notice: { kind: "error", text: "发送失败：daemon 未返回消息标识" } };
    }
    useSubagentComposerStore.getState().enqueueChildMessage(target.agentId, res.message_id, text);
    return { ok: true };
  } catch (e) {
    if (e instanceof DaemonError && e.status === 409) {
      return { ok: false, notice: { kind: "error", text: "该子代理已结束，无法继续对话。" } };
    }
    return { ok: false, notice: { kind: "error", text: `发送失败：${e instanceof Error ? e.message : String(e)}` } };
  }
}
