import { useEffect, useState } from "react";
import { ChevronDown, ChevronRight, Loader2, Terminal } from "lucide-react";
import { isBackgroundTaskLive, taskLabel, type BackgroundTask } from "../../state/sessionStore";
import { cn } from "../../lib/utils";

/**
 * Terminal-style card for one background command, rendered in the chat
 * timeline in place of the generic ToolCallCard while (and after) the command
 * runs. Header: status icon + task id + live elapsed / final duration + exit
 * code. Body: the command line in a prompt form, and the captured
 * stdout/stderr behind an expand toggle (auto-open on failure).
 *
 * Elapsed ticks from the task's `startedAt` while status is `starting`/
 * `running`; the daemon's `durationMs` takes over on completion when
 * available, otherwise the observed wall-clock is used.
 */
export function BackgroundTaskCard({ task }: { task: BackgroundTask }) {
  const live = isBackgroundTaskLive(task);
  const cancelled = task.status === "cancelled";
  // Purpose-first labeling shared with the tasks panel.
  const label = taskLabel(task);
  // Clock only ticks while live; after completion the daemon's duration wins,
  // else the last OBSERVED elapsed (only meaningful when the card was ever
  // live — a replayed receipt has no measurement and shows nothing rather
  // than a fake 0ms).
  const clock = useElapsedMs(live ? task.startedAt : null);
  const durationMs = task.durationMs ?? (clock.measured ? clock.ms : null);

  const ok = task.success !== false;
  const exitLabel =
    task.status === "completed"
      ? task.exit_code == null
        ? "no exit code"
        : `exit ${task.exit_code}`
      : null;

  const statusText = cancelled
    ? "cancelled"
    : task.status === "starting"
      ? "starting"
      : task.status === "running"
        ? "running"
        : ok
          ? "done"
          : "failed";

  // Output starts collapsed, except on failure (so the error is not hidden).
  // `touched` flips once the user toggles, after which their choice wins even
  // if the task later completes unsuccessfully.
  const [touched, setTouched] = useState(false);
  const [userOpen, setUserOpen] = useState(false);
  const open = touched ? userOpen : task.status === "completed" && !ok;

  const hasOutput = Boolean(task.stdout || task.stderr);

  return (
    <div
      className={cn(
        "overflow-hidden rounded-md border border-border border-l-[3px] bg-card font-mono text-[12px]",
        task.status === "completed"
          ? ok
            ? "border-l-success"
            : "border-l-danger"
          : cancelled
            ? "border-l-muted-foreground"
            : "border-l-primary",
      )}
      data-testid="background-task-card"
      data-task-id={task.task_id || undefined}
      data-status={statusText}
    >
      {/* Header — terminal title bar */}
      <div className="flex items-center gap-2 border-b border-border bg-background/60 px-2.5 py-1.5">
        {live ? (
          <Loader2 size={12} className="shrink-0 animate-spin text-primary" />
        ) : (
          <Terminal
            size={12}
            className={cn(
              "shrink-0",
              cancelled ? "text-muted-foreground" : ok ? "text-success" : "text-danger",
            )}
          />
        )}
        {/* Purpose first (model-given name or derived), id as a quiet tag —
            always shown so the task stays referenceable from the chat. */}
        <span className="min-w-0 truncate font-medium text-foreground" title={label}>
          {label}
        </span>
        {task.task_id && (
          <span className="shrink-0 font-mono text-[10px] text-muted-foreground">
            {task.task_id}
          </span>
        )}
        <span className="shrink-0 text-[10px] tracking-wide uppercase text-muted-foreground">
          {statusText}
        </span>
        <span className="ml-auto flex shrink-0 items-center gap-2 text-[10px] text-muted-foreground">
          {durationMs != null && (
            <span
              className="tabular-nums"
              title={task.durationMs != null ? "daemon 报告的执行时长" : "观测到的执行时长"}
            >
              {formatMs(durationMs)}
            </span>
          )}
          {exitLabel && (
            <span className={cn("tabular-nums", ok ? "text-success" : "text-danger")}>
              {exitLabel}
            </span>
          )}
          {task.sandbox_bypassed && (
            <span
              className="rounded-sm bg-muted px-1 py-0.5 text-[9px] text-warning"
              title="该命令在沙箱外执行"
            >
              no sandbox
            </span>
          )}
        </span>
      </div>
      {/* Command line — prompt form */}
      <div className="flex items-start gap-1.5 px-2.5 py-1.5 text-[11px]">
        <span className="shrink-0 select-none text-muted-foreground">$</span>
        <code className="min-w-0 whitespace-pre-wrap text-foreground [overflow-wrap:anywhere]">
          {task.command}
        </code>
      </div>
      {/* Output toggle */}
      {hasOutput && (
        <>
          <button
            type="button"
            onClick={() => {
              setTouched(true);
              setUserOpen(!open);
            }}
            aria-expanded={open}
            className="flex w-full items-center gap-1 border-t border-border px-2.5 py-1 text-left text-[10px] text-muted-foreground hover:bg-accent/50 hover:text-foreground"
          >
            {open ? <ChevronDown size={11} /> : <ChevronRight size={11} />}
            output
            {task.stderr ? <span className="text-danger">· stderr</span> : <span>· stdout</span>}
          </button>
          {open && (
            <div className="border-t border-border bg-background/80">
              {task.stdout && (
                <pre className="max-h-56 overflow-y-auto px-2.5 py-1.5 text-[11px] whitespace-pre-wrap text-muted-foreground [overflow-wrap:anywhere]">
                  {truncate(task.stdout, 4000)}
                </pre>
              )}
              {task.stderr && (
                <pre className="max-h-56 overflow-y-auto px-2.5 py-1.5 text-[11px] whitespace-pre-wrap text-danger [overflow-wrap:anywhere]">
                  {truncate(task.stderr, 4000)}
                </pre>
              )}
            </div>
          )}
        </>
      )}
    </div>
  );
}

/** Live elapsed-ms counter for a task started at `startedAt` (epoch ms).
 *  Re-renders once a second while `startedAt` is non-null; the clock is
 *  sampled inside timer callbacks only (never during render). When
 *  `startedAt` becomes null (task completed) the LAST measured value stays
 *  in state (`measured: true`) so the card can fall back to it when the
 *  daemon reports no duration. A brand-new `startedAt` resets the counter
 *  first so a task switch never shows the previous task's value. */
function useElapsedMs(startedAt: number | null): { measured: boolean; ms: number } {
  const [elapsed, setElapsed] = useState<{ measured: boolean; ms: number }>({
    measured: false,
    ms: 0,
  });
  useEffect(() => {
    if (startedAt === null) return;
    // Prime asynchronously so the first frame after a (re)start shows 0
    // instead of a stale value, then tick every second.
    const measure = () => setElapsed({ measured: true, ms: Math.max(0, Date.now() - startedAt) });
    const prime = setTimeout(measure, 0);
    const id = setInterval(measure, 1000);
    return () => {
      clearTimeout(prime);
      clearInterval(id);
    };
  }, [startedAt]);
  return elapsed;
}

/** `1.2s` / `65s` / `2m 5s` — mirrors statusPhase.formatDuration but keeps
 *  sub-second precision for short commands. */
export function formatMs(ms: number): string {
  if (ms < 1000) return `${ms}ms`;
  const secs = ms / 1000;
  if (secs < 60) return `${secs < 10 ? secs.toFixed(1) : Math.round(secs)}s`;
  const mins = Math.floor(secs / 60);
  const rest = Math.round(secs % 60);
  return `${mins}m ${rest}s`;
}

function truncate(s: string, max: number): string {
  if (s.length <= max) return s;
  return `${s.slice(0, max)}\n… (${s.length - max} more chars truncated)`;
}
