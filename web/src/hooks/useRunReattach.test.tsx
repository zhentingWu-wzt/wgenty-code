import { describe, it, expect, vi, afterEach } from "vitest";
import { renderHook } from "@testing-library/react";
import { useRunReattach } from "./useRunReattach";
import { useSessionManager } from "../state/sessionManager";
import { wsChannel } from "../api/wsChannel";
import type { DaemonClient } from "../api/client";

/**
 * Refresh-reattach regression: a run started before the page reload keeps
 * running daemon-side with no local observer. The hook must probe the run
 * slot per bound session and attach an observer for active ones; sessions
 * that are locally driven (isRunning) or idle must stay untouched.
 */

function entry(name: string, daemonId: string | null) {
  const m = useSessionManager.getState();
  const id = m.createLocalSession(name, { ...(daemonId ? { daemonId } : {}) });
  return useSessionManager.getState().entries[id];
}

afterEach(() => {
  vi.restoreAllMocks();
  const m = useSessionManager.getState();
  for (const id of [...m.order]) m.removeSession(id);
});

describe("useRunReattach", () => {
  it("attaches an observer (flips the store to running) for a session with an active run", async () => {
    const e = entry("s1", "daemon-1");
    const client = {
      getRunStatus: vi.fn().mockResolvedValue({ run_id: "run-live", queued: 0 }),
    } as unknown as DaemonClient;

    // observeDaemonRun learns the run id from the first live session event;
    // deliver one through the real channel subscription the observer opens.
    let deliver: ((text: string) => void) | null = null;
    const sub = vi
      .spyOn(wsChannel, "subscribeSession")
      .mockImplementation((_sid, handler) => {
        deliver = (text: string) =>
          handler({
            seq: 1,
            session_id: "daemon-1",
            run_id: "run-live",
            kind: "content_delta",
            data: { text },
          });
        return { unsubscribe: () => {} };
      });

    renderHook(() => useRunReattach(client));
    // getRunStatus → observeDaemonRun (microtask) → subscribe (sync).
    for (let i = 0; i < 20; i++) await Promise.resolve();
    expect(client.getRunStatus).toHaveBeenCalledWith("daemon-1");
    expect(sub).toHaveBeenCalled();

    deliver!("hello from the surviving run");
    expect(e.store.getState().isRunning).toBe(true);
    // Deltas flush into `messages` on a rAF cadence; the synchronous markers
    // prove the event was mirrored: the streaming phase and the preview.
    expect(e.store.getState().agentPhase).toEqual({ phase: "streaming" });
    const refreshed = useSessionManager.getState().entries[e.id];
    expect(refreshed.lastPreview).toBe("hello from the surviving run");
  });

  it("skips sessions without an active run", async () => {
    entry("s2", "daemon-2");
    const client = {
      getRunStatus: vi.fn().mockResolvedValue({ run_id: null, queued: 0 }),
    } as unknown as DaemonClient;
    const sub = vi.spyOn(wsChannel, "subscribeSession");

    renderHook(() => useRunReattach(client));
    for (let i = 0; i < 20; i++) await Promise.resolve();
    expect(client.getRunStatus).toHaveBeenCalledWith("daemon-2");
    expect(sub).not.toHaveBeenCalled();
  });

  it("skips unbound tabs and locally-driven (running) sessions", async () => {
    entry("s3", null);
    const running = entry("s4", "daemon-4");
    running.store.getState().setRunning(true);
    const client = {
      getRunStatus: vi.fn(),
    } as unknown as DaemonClient;

    renderHook(() => useRunReattach(client));
    for (let i = 0; i < 20; i++) await Promise.resolve();
    expect(client.getRunStatus).not.toHaveBeenCalled();
  });
});
