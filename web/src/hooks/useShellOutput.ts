import { useEffect } from "react";
import type { DaemonClient } from "../api/client";
import type { ShellOutputData } from "../api/types";
import { wsChannel } from "../api/wsChannel";
import { applyShellOutput } from "../agent/sessionRunner";
import { useSessionManager } from "../state/sessionManager";

/**
 * Always-on consumer of `shell_output` session events for the ACTIVE session.
 *
 * `handleEvent` (sessionRunner) only runs inside a turn, but `!` commands run
 * while the session is idle, so this hook subscribes to the session's WS
 * channel independently of any turn and routes every `shell_output` event
 * into the store. It is the single consumer: `handleEvent` ignores the kind.
 *
 * Subscribe happens on mount / active-session change — before the user can
 * type a `!` command — so the first event is never missed in practice. The
 * daemon repeats `command` on every event, so even a late subscriber builds a
 * correct block.
 *
 * Keyed by `entry.daemonId` (NOT the local tab id): every shell endpoint and
 * the session event stream live on the daemon id. `postShellToDaemon` /
 * `stopSessionShellCommands` (agent/sessionRunner) resolve the same id before
 * posting, so the producer and this consumer always address one session —
 * including a fresh tab whose daemon session is created on the first `!`.
 *
 * N-2 — subscription timing vs. POST: this effect runs after React commit,
 * while `onShell` posts right after `setDaemonId`, so on a slow device the
 * first `!` of a fresh tab can POST before the subscribe frame reaches the
 * daemon. A live-only subscription would then miss the block-creation event.
 * Seeding the subscription with `after: 0` makes the daemon classify it as
 * Replay rather than LiveOnly (`plan_catch_up`, run_loop.rs): everything the
 * session buffer holds is replayed, and `applyShellOutput`'s `lastSeq`
 * dedup absorbs the replay of events this client already saw live — the
 * store never double-appends. (`wsChannel` forwards the envelope `seq` into
 * the payload below, so the dedup key is present on replayed events too.)
 */
export function useShellOutput(client: DaemonClient | null): void {
  const activeId = useSessionManager((s) => s.activeId);
  const daemonId = useSessionManager(
    (s) => (activeId ? (s.entries[activeId]?.daemonId ?? null) : null),
  );
  useEffect(() => {
    if (!client || !daemonId) return;
    const entry = useSessionManager.getState().entries[activeId!];
    const store = entry?.store;
    if (!store) return;
    const sub = wsChannel.subscribeSession(
      daemonId,
      (ev) => {
        if (ev.kind !== "shell_output") return;
        // Pass the envelope's seq into the payload: the store dedups WS replays
        // by event sequence (ShellBlock.lastSeq), not by chunk text.
        applyShellOutput(store, { ...(ev.data as unknown as ShellOutputData), seq: ev.seq });
      },
      { after: 0 },
    );
    wsChannel.connect();
    return () => sub.unsubscribe();
  }, [client, daemonId, activeId]);
}
