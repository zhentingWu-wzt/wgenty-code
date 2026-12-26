import { useEffect, useState, useSyncExternalStore, type ReactNode } from "react";
import { Loader2, Square, Terminal } from "lucide-react";
import type { DaemonClient } from "../../api/client";
import { useSessionManager } from "../../state/sessionManager";
import { isBackgroundTaskLive, taskLabel, type BackgroundTask } from "../../state/sessionStore";
import { cn } from "../../lib/utils";
import { formatMs } from "../chat/backgroundTaskFormat";

/**
 * Right-rail panel listing the active session's background commands:
 * running tasks first (live elapsed), then completed ones (duration + exit
 * code). Click a row to scroll the chat timeline to its terminal-style card
 * and flash it, so a task buried under later messages is one click away.
 * Each running row has a stop button that calls
 * `POST /background/tasks/:id/cancel`; the daemon aborts the task without
 * delivering a result, so the row is flipped to `cancelled` locally.
 *
 * Data is the store's `backgroundTasks` (fed by the `background` tool's
 * tool_start/tool_result, the `background_result` global event, and receipt
 * replay on history load) — no polling.
 */
export function BackgroundTasksPanel({ client }: { client: DaemonClient }) {
  const activeStore = useSessionManager(
    (s) => (s.activeId ? s.entries[s.activeId]?.store : null) ?? null,
  );
  const tasks = useSyncExternalStore(
    activeStore?.subscribe ?? noopSubscribe,
    () => activeStore?.getState().backgroundTasks ?? EMPTY,
  );
  // Advance the running rows' elapsed counters once a second. The clock is
  // sampled in the interval callback only (never during render).
  const [now, setNow] = useState(() => Date.now());
  const hasLive = tasks.some(isBackgroundTaskLive);
  useEffect(() => {
    if (!hasLive) return;
    const prime = setTimeout(() => setNow(Date.now()), 0);
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => {
      clearTimeout(prime);
      clearInterval(id);
    };
  }, [hasLive]);

  const running = tasks.filter(isBackgroundTaskLive);
  const completed = tasks.filter((t) => !isBackgroundTaskLive(t)).reverse();

  return (
    <div className="flex flex-col gap-3 p-3 text-[12px]">
      <Section title="Running" count={running.length} live>
        {running.length === 0 && <Empty>No background tasks running</Empty>}
        {running.map((t) => (
          <TaskRow key={rowKey(t)} task={t} now={now} client={client} activeStore={activeStore} />
        ))}
      </Section>
      <Section title="Completed" count={completed.length}>
        {completed.length === 0 && <Empty>No completed tasks yet</Empty>}
        {completed.map((t) => (
          <TaskRow key={rowKey(t)} task={t} />
        ))}
      </Section>
    </div>
  );
}

function Section({
  title,
  count,
  live,
  children,
}: {
  title: string;
  count: number;
  live?: boolean;
  children: ReactNode;
}) {
  return (
    <section className="flex flex-col gap-1">
      <header className="flex items-center gap-1.5 px-1 text-[11px] font-medium text-muted-foreground">
        {live && count > 0 && (
          <span className="inline-block h-1.5 w-1.5 animate-pulse rounded-full bg-primary" />
        )}
        <span>{title}</span>
        <span className="ml-auto rounded-sm bg-muted px-1.5 font-mono text-[10px]">{count}</span>
      </header>
      {children}
    </section>
  );
}

/** Structural view of the session store the stop button needs — just the
 *  `getState` accessor, so the zustand `UseBoundStore` fits without importing
 *  the full `SessionState` type into the row. */
type SessionStoreWithCancel = {
  getState: () => { cancelBackgroundTaskLocally: (taskId: string) => void };
};

function TaskRow({
  task,
  now,
  client,
  activeStore,
}: {
  task: BackgroundTask;
  now?: number;
  client?: DaemonClient;
  activeStore?: SessionStoreWithCancel | null;
}) {
  const live = isBackgroundTaskLive(task);
  const cancelled = task.status === "cancelled";
  const ok = task.success !== false;
  const elapsed =
    task.durationMs ?? (live && now != null ? Math.max(0, now - task.startedAt) : undefined);
  const [stopping, setStopping] = useState(false);

  const jump = () => {
    // Prefer the tracked card (by task id); a replayed receipt has no card
    // but its message is addressable by the receipt message id.
    const el = task.task_id
      ? document.querySelector(`[data-task-id="${task.task_id}"]`)
      : task.receiptMsgId
        ? document.querySelector(`[data-receipt-id="${task.receiptMsgId}"]`)
        : null;
    if (!el) return;
    el.scrollIntoView({ behavior: "smooth", block: "center" });
    el.classList.add("ring-2", "ring-primary");
    setTimeout(() => el.classList.remove("ring-2", "ring-primary"), 1200);
  };
  const clickable = Boolean(task.task_id || task.receiptMsgId);

  const stop = async () => {
    if (!client || !task.task_id || stopping) return;
    setStopping(true);
    try {
      await client.cancelBackgroundTask(task.task_id);
      // The daemon never delivers a result for a cancelled task, so flip
      // the row locally. `cancelled: false` (already finished, result in
      // flight) still lands here; the incoming completion overwrites us.
      activeStore?.getState().cancelBackgroundTaskLocally(task.task_id);
    } catch {
      // Leave the row as-is: a failed cancel must not lie about state.
    } finally {
      setStopping(false);
    }
  };

  const statusLabel = live
    ? "running"
    : cancelled
      ? "cancelled"
      : task.exit_code == null
        ? "failed"
        : `exit ${task.exit_code}`;
  const tone = live
    ? "text-primary"
    : cancelled
      ? "text-muted-foreground"
      : ok
        ? "text-success"
        : "text-danger";
  // Primary text is the purpose (model-given name, else derived from the
  // command); the opaque id is demoted to the secondary line.
  const label = taskLabel(task);
  const idOrPlaceholder = task.task_id || "starting…";
  // Hover shows everything the row truncates: full command first, id second.
  const hover = [task.command, task.task_id].filter(Boolean).join("\n");

  return (
    <div
      className={cn(
        "group/row flex w-full items-stretch rounded-md border border-border transition-colors",
        clickable && "hover:bg-accent/50",
      )}
      data-testid="background-task-row"
      data-task-id={task.task_id || undefined}
      data-status={statusLabel}
      data-label={label}
    >
      <button
        type="button"
        onClick={jump}
        disabled={!clickable}
        title={clickable ? `${hover}\n\n点击跳转到聊天中的任务卡片` : hover || undefined}
        className="flex min-w-0 flex-1 flex-col gap-0.5 px-2 py-1.5 text-left"
      >
        <span className="flex items-center gap-1.5">
          {live ? (
            <Loader2 size={11} className="shrink-0 animate-spin text-primary" />
          ) : (
            <Terminal size={11} className={cn("shrink-0", tone)} />
          )}
          <span className="min-w-0 flex-1 truncate text-[12px] font-medium text-foreground">
            {label}
          </span>
          <span className={cn("shrink-0 font-mono text-[10px] uppercase", tone)}>
            {statusLabel}
          </span>
        </span>
        <span className="flex min-w-0 items-center gap-1.5 text-[10px] text-muted-foreground">
          <span className="shrink-0 font-mono">{idOrPlaceholder}</span>
          <code className="min-w-0 truncate font-mono">{task.command || "—"}</code>
        </span>
        <span className="font-mono text-[10px] tabular-nums text-muted-foreground">
          {elapsed != null ? formatMs(elapsed) : ""}
        </span>
      </button>
      {live && task.task_id && client && (
        <button
          type="button"
          onClick={stop}
          disabled={stopping || task.status === "starting"}
          aria-label={`停止 ${label}`}
          title="停止该后台任务"
          data-testid="background-task-stop"
          className="flex w-7 shrink-0 items-center justify-center border-l border-border text-muted-foreground transition-colors hover:bg-danger/10 hover:text-danger disabled:cursor-not-allowed disabled:opacity-50"
        >
          <Loader2 size={12} className={cn("animate-spin", !stopping && "hidden")} />
          <Square size={11} className={cn(stopping && "hidden")} />
        </button>
      )}
    </div>
  );
}

function Empty({ children }: { children: ReactNode }) {
  return <p className="px-1 py-1 text-[11px] text-muted-foreground/70">{children}</p>;
}

const EMPTY: BackgroundTask[] = [];
const noopSubscribe = () => () => {};

/** Rows keyed by task id; `starting` placeholders have none yet, so key by
 *  their message id instead (stable until bound). */
function rowKey(t: BackgroundTask): string {
  return t.task_id || `msg:${t.msgId ?? "?"}`;
}
