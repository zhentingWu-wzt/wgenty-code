import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { usePermissionTrace } from "./usePermissionTrace";
import { useSessionManager } from "../state/sessionManager";
import { useUnmatchedPromptStore } from "../state/unmatchedPromptStore";
import type { DaemonClient } from "../api/client";
import type { PendingSubagentPermission, TraceEvent } from "../api/types";

/**
 * P1a route regression: the trace hub and pending-permissions snapshot are
 * process-global, so a prompt whose session is not loaded in this tab must
 * NOT be pushed into the active session's store. It is recorded in the
 * unmatched prompt store instead (status-bar badge), and opening the owning
 * session promotes it to that session's store.
 */

const wsTest = vi.hoisted(() => ({
  traceHandlers: new Set<(ev: TraceEvent) => void>(),
  reconnectedHandlers: new Set<() => void>(),
}));

vi.mock("../api/wsChannel", () => ({
  wsChannel: {
    subscribeTrace: (handler: (ev: TraceEvent) => void) => {
      wsTest.traceHandlers.add(handler);
      return () => wsTest.traceHandlers.delete(handler);
    },
    onReconnected: (handler: () => void) => {
      wsTest.reconnectedHandlers.add(handler);
      return () => wsTest.reconnectedHandlers.delete(handler);
    },
    connect: () => {},
  },
}));

function permissionPending(sessionId: string, requestId: string): TraceEvent {
  return {
    ts: 1,
    session_id: sessionId,
    node_id: `permission:${requestId}`,
    label: "file_write: outside workspace",
    status: "pending",
    epoch_ms: 0,
    elapsed_ms: 0,
    cumulative_tokens: 0,
    kind: "permission_pending",
    permission: {
      request_id: requestId,
      from: "child-agent",
      root_session_id: sessionId,
      kind: "policy_ask",
      tool: "file_write",
      policy_reason: "outside workspace",
      session_rule: "path:/tmp/x",
      human_summary: "file_write: outside workspace",
    },
  } as TraceEvent;
}

function pendingPermission(sessionId: string, requestId: string): PendingSubagentPermission {
  return {
    request_id: requestId,
    from: "child-agent",
    kind: "policy_ask",
    tool: "file_write",
    policy_reason: "outside workspace",
    session_rule: "path:/tmp/x",
    human_summary: "file_write: outside workspace",
    session_id: sessionId,
  };
}

function resetState() {
  useSessionManager.setState({
    entries: {},
    order: [],
    activeId: null,
    connection: "connected",
    contextWindow: null,
  });
  useUnmatchedPromptStore.getState().clear();
  wsTest.traceHandlers.clear();
  wsTest.reconnectedHandlers.clear();
}

function fakeClient(overrides: Partial<DaemonClient> = {}): DaemonClient {
  return {
    listPendingPermissions: vi.fn().mockResolvedValue({ pending: [] }),
    listPendingInteractions: vi.fn().mockResolvedValue({ pending: [] }),
    traceReplay: vi.fn().mockResolvedValue([]),
    ...overrides,
  } as unknown as DaemonClient;
}

beforeEach(resetState);
afterEach(() => vi.restoreAllMocks());

describe("usePermissionTrace routing", () => {
  it("records an unmatched prompt instead of pushing it into the active session", async () => {
    const m = useSessionManager.getState();
    const active = m.createLocalSession("a", { id: "local-a", daemonId: "daemon-a" });

    renderHook(() => usePermissionTrace(fakeClient()));
    act(() => {
      for (const handler of wsTest.traceHandlers) {
        handler(permissionPending("connector-session", "req-1"));
      }
    });

    // Active session untouched; prompt sits in the unmatched store (badge).
    expect(useSessionManager.getState().entries[active].store.getState().pendingSubagent).toBeNull();
    expect(useSessionManager.getState().entries[active].status).toBe("idle");
    expect(useUnmatchedPromptStore.getState().prompts).toHaveLength(1);
    expect(useUnmatchedPromptStore.getState().prompts[0].sessionId).toBe("connector-session");
  });

  it("routes a prompt to a loaded non-active session instead of the active one", async () => {
    const m = useSessionManager.getState();
    const active = m.createLocalSession("a", { id: "local-a", daemonId: "daemon-a" });
    const other = m.createLocalSession("b", {
      id: "local-b",
      daemonId: "daemon-b",
      activate: false,
    });
    // Simulate a prompt belonging to local-b (daemon id == daemonId).
    m.setActive(active);

    renderHook(() => usePermissionTrace(fakeClient()));
    act(() => {
      for (const handler of wsTest.traceHandlers) {
        handler(permissionPending("daemon-b", "req-2"));
      }
    });

    const entries = useSessionManager.getState().entries;
    expect(entries[other].store.getState().pendingSubagent?.request_id).toBe("req-2");
    expect(entries[active].store.getState().pendingSubagent).toBeNull();
    expect(useUnmatchedPromptStore.getState().prompts).toHaveLength(0);
  });

  it("promotes an unmatched prompt when the owning session is opened", async () => {
    useSessionManager.getState().createLocalSession("a", { id: "local-a", daemonId: "daemon-a" });
    const client = fakeClient({
      listPendingPermissions: vi
        .fn()
        .mockResolvedValue({ pending: [pendingPermission("connector-session", "req-3")] }),
    });

    const { rerender } = renderHook(() => usePermissionTrace(client));
    await waitFor(() => {
      expect(useUnmatchedPromptStore.getState().prompts).toHaveLength(1);
    });

    // Opening the owning session re-runs recovery; the snapshot now routes to
    // the freshly loaded session and clears the unmatched badge.
    act(() => {
      useSessionManager.getState().createLocalSession("c", {
        id: "connector-session",
        daemonId: "connector-session",
      });
    });
    rerender();

    await waitFor(() => {
      const entry = useSessionManager.getState().entries["connector-session"];
      expect(entry.store.getState().pendingSubagent?.request_id).toBe("req-3");
    });
    expect(useUnmatchedPromptStore.getState().prompts).toHaveLength(0);
  });
});
