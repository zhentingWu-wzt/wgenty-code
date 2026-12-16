import { useEffect } from "react";
import type { DaemonClient } from "../api/client";
import { wsChannel } from "../api/wsChannel";
import { useSessionManager } from "../state/sessionManager";
import type { BackgroundTaskResultEntry } from "../state/sessionStore";

/**
 * Mirror daemon background-task completions into the owning session's store.
 *
 * The `background` tool answers with a task_id immediately; the command keeps
 * running daemon-side and its result arrives later as a `background_result`
 * GLOBAL event (payload `{ result: BackgroundResult }`, now carrying
 * `duration_ms`). The session stream itself never carries the completion —
 * the daemon injects it as a user turn for the model, which is invisible to
 * web while live — so this hook is the only live path that flips a tracked
 * task from `running` to `completed` (and lets the card show the real exit
 * code, output and run time the moment the command ends).
 *
 * Routing: the result's `session_id` selects the session store. Unowned
 * results (no session_id — library/CLI spawns) have no store to land in and
 * are ignored here. A result for a task this session never saw start is
 * appended as completed (the store handles unknown ids), so tasks started
 * before a reload still show up once they finish.
 */
export function useBackgroundResults(client: DaemonClient | null): void {
  useEffect(() => {
    if (!client) return;
    const unsub = wsChannel.subscribeGlobal((ev) => {
      if (ev.kind !== "background_result") return;
      const raw = ev.data["result"];
      if (!raw || typeof raw !== "object") return;
      const result = raw as Partial<BackgroundTaskResultEntry> & { session_id?: string };
      const sessionId = result.session_id;
      if (!sessionId || typeof result.task_id !== "string") return;
      const entry = Object.values(useSessionManager.getState().entries).find(
        (e) => e.daemonId === sessionId,
      );
      if (!entry) return;
      const picked: BackgroundTaskResultEntry = {
        task_id: result.task_id,
        command: typeof result.command === "string" ? result.command : "",
        exit_code: typeof result.exit_code === "number" ? result.exit_code : null,
        success: typeof result.success === "boolean" ? result.success : undefined,
        stdout: typeof result.stdout === "string" ? result.stdout : undefined,
        stderr: typeof result.stderr === "string" ? result.stderr : undefined,
        duration_ms: typeof result.duration_ms === "number" ? result.duration_ms : null,
        sandbox_bypassed:
          typeof result.sandbox_bypassed === "boolean" ? result.sandbox_bypassed : undefined,
      };
      entry.store.getState().completeBackgroundTask(picked);
    });
    wsChannel.connect();
    return unsub;
  }, [client]);
}
