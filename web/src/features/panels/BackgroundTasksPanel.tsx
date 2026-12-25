import { useEffect, useState, useSyncExternalStore, type ReactNode } from "react";
import { Terminal } from "lucide-react";
import { useSessionManager } from "../../state/sessionManager";
import type { BackgroundTask } from "../../state/sessionStore";
import { cn } from "../../lib/utils";
import { formatMs } from "../chat/backgroundTaskFormat";

/**
 * Right-rail panel listing the active session's background commands:
 * running tasks first (live elapsed), then completed ones (duration + exit
 * code). Click a row to scroll the chat timeline to its terminal-style card
 * and flash it, so a task buried under later messages is one click away.
 *
 * Data is the store's `backgroundTasks` (fed by the `background` tool's
 * tool_start/tool_result, the `background_result` global event, and receipt
 * replay on history load) — no polling.
 */
export function BackgroundTasksPanel() {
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
  const hasLive = tasks.some((t) => t.status !== "completed");
  useEffect(() => {
    if (!hasLive) return;
    const prime = setTimeout(() => setNow(Date.now()), 0);
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => {
      clearTimeout(prime);
      clearInterval(id);
    };
  }, [hasLive]);

  const running = tasks.filter((t) => t.status !== "completed");
  const completed = tasks.filter((t) => t.status === "completed").reverse();

  return (
    <div className="flex flex-col gap-3 p-3 text-[12px]">
      <Section title="Running" count={running.length} live>
        {running.length === 0 && <Empty>No background tasks running</Empty>}
        {running.map((t) => (
          <TaskRow key={rowKey(t)} task={t} now={now} />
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

function TaskRow({ task, now }: { task: BackgroundTask; now?: number }) {
  const live = task.status !== "completed";
  const ok = task.success !== false;
  const elapsed =
    task.durationMs ?? (live && now != null ? Math.max(0, now - task.startedAt) : undefined);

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

  return (
    <button
      type="button"
      onClick={jump}
      disabled={!clickable}
      title={clickable ? "跳转到聊天中的任务卡片" : undefined}
      data-testid="background-task-row"
      data-task-id={task.task_id || undefined}
      className={cn(
        "flex w-full flex-col gap-0.5 rounded-md border border-border px-2 py-1.5 text-left transition-colors",
        clickable ? "hover:bg-accent/50" : "cursor-default",
      )}
    >
      <span className="flex items-center gap-1.5">
        <Terminal
          size={11}
          className={cn("shrink-0", live ? "text-primary" : ok ? "text-success" : "text-danger")}
        />
        <span className="truncate font-mono font-medium text-foreground">
          {task.task_id || "starting…"}
        </span>
        <span
          className={cn(
            "ml-auto shrink-0 font-mono text-[10px] uppercase",
            live ? "text-primary" : ok ? "text-success" : "text-danger",
          )}
        >
          {live ? "running" : task.exit_code == null ? "failed" : `exit ${task.exit_code}`}
        </span>
      </span>
      <code className="truncate font-mono text-[11px] text-muted-foreground">
        {task.command || "—"}
      </code>
      <span className="font-mono text-[10px] tabular-nums text-muted-foreground">
        {elapsed != null ? formatMs(elapsed) : ""}
      </span>
    </button>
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
