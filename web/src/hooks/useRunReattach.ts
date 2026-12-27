import { useEffect } from "react";
import type { DaemonClient } from "../api/client";
import { wsChannel } from "../api/wsChannel";
import { useSessionManager } from "../state/sessionManager";
import { observeDaemonRun } from "../agent/sessionRunner";

/**
 * Re-attach live run observers after a page refresh or a ws reconnect.
 *
 * A run observed before the refresh keeps running daemon-side, but its
 * observer lived in page memory: after a reload NOTHING re-subscribes to the
 * session stream (subscriptions are ref-counted per page), so the surviving
 * run's output never reached the UI — the chat appeared frozen until the run
 * ended AND the user manually reloaded or switched sessions. The same gap
 * applies to a reconnect that outlives the channel's replay cursor.
 *
 * Recovery: probe `GET /sessions/:id/run` for every bound session (mount, and
 * again whenever the session set grows — the startup restore fills it
 * asynchronously — plus on every channel (re)connect). An active run id means
 * a daemon-side turn is alive with no local driver, so attach
 * `observeDaemonRun` (adoption mode: it adopts the run id from the first live
 * event; fresh ws subscriptions are LiveOnly, so no stale-run adoption).
 * `observeDaemonRun`'s own gates (isRunning / observingRuns) make duplicate
 * triggers harmless.
 */
export function useRunReattach(client: DaemonClient | null): void {
  // The session list fills asynchronously on boot (App bootstrap). `order`
  // only changes when sessions are created/closed, so this does NOT re-run on
  // every status/preview update (those patch `entries`).
  const orderLength = useSessionManager((s) => s.order.length);

  useEffect(() => {
    if (!client) return;

    const reattachAll = async () => {
      const m = useSessionManager.getState();
      for (const entry of Object.values(m.entries)) {
        if (!entry.daemonId) continue; // unbound tab: no daemon session yet
        if (entry.store.getState().isRunning) continue; // a live driver owns it
        try {
          const st = await client.getRunStatus(entry.daemonId);
          if (st.run_id !== null) void observeDaemonRun(client, entry.daemonId);
        } catch {
          // Daemon unreachable (or session pruned): retried on the next
          // reconnect / session-set change.
        }
      }
    };

    void reattachAll();
    const unsubReconnect = wsChannel.onReconnected(() => {
      void reattachAll();
    });
    return unsubReconnect;
  }, [client, orderLength]);
}
