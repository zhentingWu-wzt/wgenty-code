import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { useShellOutput } from "./useShellOutput";
import { useSessionManager } from "../state/sessionManager";
import { createSessionStore } from "../state/sessionStore";
import type { DaemonClient } from "../api/client";
import type { SessionEvent } from "../api/types";

// The hook's job is wiring: subscribe by daemon id with a replay seed, and
// route `shell_output` events (with their envelope seq) into the store. The
// store's block building / seq dedup is covered by sessionStore.test.ts; here
// we only assert the wiring and that a replay is applied exactly once.

// ── Fake ws push channel ─────────────────────────────────────────────────────

const wsTest = vi.hoisted(() => {
  const state = {
    sessionHandlers: new Map<string, Set<(ev: SessionEvent) => void>>(),
    // Every subscribeSession call with its options — the N-2 assertion target.
    subscriptions: [] as Array<{ session_id: string; after: number | undefined }>,
  };
  return state;
});

vi.mock("../api/wsChannel", () => ({
  wsChannel: {
    connect: vi.fn(),
    status: () => "open" as const,
    subscribeTrace: () => () => {},
    subscribeGlobal: () => () => {},
    subscribeSession: (
      sessionId: string,
      handler: (ev: SessionEvent) => void,
      opts?: { after?: number },
    ) => {
      let set = wsTest.sessionHandlers.get(sessionId);
      if (!set) {
        set = new Set();
        wsTest.sessionHandlers.set(sessionId, set);
      }
      set.add(handler);
      wsTest.subscriptions.push({ session_id: sessionId, after: opts?.after });
      return { unsubscribe: () => set?.delete(handler) };
    },
    onReconnected: () => () => {},
  },
}));

/** Deliver a session event to every registered subscriber (server → client). */
function serverSend(sessionId: string, ev: SessionEvent): void {
  for (const h of wsTest.sessionHandlers.get(sessionId) ?? []) h(ev);
}

const client = {} as DaemonClient;

function shellEvent(seq: number, chunk: string, exitCode: number | null = null): SessionEvent {
  return {
    seq,
    session_id: "daemon-s1",
    run_id: "",
    kind: "shell_output",
    data: {
      generation: 7,
      command: "echo hi",
      chunk,
      exit_code: exitCode,
      cwd_reset: null,
    },
  };
}

describe("useShellOutput", () => {
  beforeEach(() => {
    wsTest.sessionHandlers.clear();
    wsTest.subscriptions.length = 0;
    const m = useSessionManager.getState();
    for (const id of Object.keys(m.entries)) m.removeSession(id);
  });

  afterEach(() => {
    wsTest.sessionHandlers.clear();
  });

  /** Create a local tab with a bound daemon id and its store. */
  function bindTab(daemonId: string): string {
    const m = useSessionManager.getState();
    const id = m.createLocalSession();
    m.setActive(id);
    m.setDaemonId(id, daemonId);
    return id;
  }

  it("seeds the session subscription with after:0 so a fast command replays", () => {
    bindTab("daemon-s1");
    renderHook(() => useShellOutput(client));

    expect(wsTest.subscriptions).toEqual([
      { session_id: "daemon-s1", after: 0 },
    ]);
  });

  it("subscribes nothing while the client or daemon id is missing", () => {
    const m = useSessionManager.getState();
    const id = m.createLocalSession();
    m.setActive(id); // daemonId still null
    renderHook(() => useShellOutput(client));
    expect(wsTest.subscriptions).toEqual([]);

    const { unmount } = renderHook(() => useShellOutput(null));
    unmount();
    expect(wsTest.subscriptions).toEqual([]);
  });

  it("routes shell_output into the store and dedups a replayed event by seq", () => {
    bindTab("daemon-s1");
    const entry = Object.values(useSessionManager.getState().entries)[0];
    const store = entry.store as ReturnType<typeof createSessionStore>;

    renderHook(() => useShellOutput(client));

    // Live: block creation (F1 contract — daemon's first event is an empty
    // chunk receipt carrying `command`), then a real chunk.
    serverSend("daemon-s1", shellEvent(1, "", null));
    serverSend("daemon-s1", shellEvent(2, "hi\n", null));
    let block = store.getState().shellBlocks["7"];
    expect(block).toBeDefined();
    expect(block?.command).toBe("echo hi");
    expect(block?.content).toBe("hi\n");

    // Replay of the SAME events (daemon Replay instead of LiveOnly, e.g. after
    // a resubscribe): identical seq must not append the chunk a second time.
    serverSend("daemon-s1", shellEvent(1, "", null));
    serverSend("daemon-s1", shellEvent(2, "hi\n", null));
    block = store.getState().shellBlocks["7"];
    expect(block?.content).toBe("hi\n");

    // The terminal event advances the cursor and finishes the block.
    serverSend("daemon-s1", shellEvent(3, "", 0));
    block = store.getState().shellBlocks["7"];
    expect(block?.running).toBe(false);
    expect(block?.exitCode).toBe(0);
    expect(block?.lastSeq).toBe(3);
  });

  it("ignores non-shell events and unsubscribes on unmount", () => {
    bindTab("daemon-s1");
    const { unmount } = renderHook(() => useShellOutput(client));

    serverSend("daemon-s1", {
      seq: 1,
      session_id: "daemon-s1",
      run_id: "",
      kind: "content_delta",
      data: { text: "ignored" },
    });
    const entry = Object.values(useSessionManager.getState().entries)[0];
    const store = entry.store as ReturnType<typeof createSessionStore>;
    expect(store.getState().shellBlocks["7"]).toBeUndefined();

    unmount();
    expect(wsTest.sessionHandlers.get("daemon-s1")?.size ?? 0).toBe(0);
  });
});
