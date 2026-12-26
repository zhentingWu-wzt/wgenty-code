import { Check, Terminal, X } from "lucide-react";
import { taskLabel, type BackgroundTaskResultEntry } from "../../state/sessionStore";
import { cn } from "../../lib/utils";

/**
 * Collapsed-by-default receipt card for the daemon-injected
 * `background_task_results` user message, replayed from saved history on
 * reload. Mirrors ToolCallCard's one-line summary shape: one row per completed
 * task (id + exit code + command preview), click to expand stdout/stderr.
 *
 * The raw JSON is never rendered — this replaces the pre-fix bare-JSON user
 * bubble on the replay path.
 */
export function BackgroundReceiptCard({
  results,
  messageId,
}: {
  results: BackgroundTaskResultEntry[];
  /** Receipt message id — addressable from the tasks panel's jump action. */
  messageId?: string;
}) {
  const allOk = results.every((r) => r.success !== false);
  return (
    <div className="flex flex-col gap-1" data-receipt-id={messageId}>
      <div
        className={cn(
          "flex items-center gap-2 rounded-md border border-border border-l-[3px] px-2.5 py-1.5 text-[12px]",
          allOk ? "border-l-success" : "border-l-warning",
        )}
      >
        <Terminal size={12} className="shrink-0 text-muted-foreground" />
        <span className="font-mono font-medium text-foreground">后台任务完成</span>
        <span className="text-[10px] tracking-wide text-muted-foreground">×{results.length}</span>
      </div>
      <div className="flex flex-col gap-1 border-l-2 border-border pl-3">
        {results.map((r) => (
          <BackgroundReceiptRow key={r.task_id} result={r} />
        ))}
      </div>
    </div>
  );
}

/** One task's receipt: summary line (status + label + id + exit), details
 *  (command + stdout/stderr) behind a native <details> toggle. */
function BackgroundReceiptRow({ result }: { result: BackgroundTaskResultEntry }) {
  const ok = result.success !== false;
  const exitCode = result.exit_code == null ? "unknown" : String(result.exit_code);
  const label = taskLabel(result);
  return (
    <details
      className="overflow-hidden rounded-md border border-border text-[12px] open:bg-card"
      data-task-id={result.task_id}
    >
      <summary
        className="flex cursor-pointer items-center gap-2 px-2.5 py-1.5 text-[12px] select-none"
        title={result.command}
      >
        <span className={cn("inline-flex shrink-0", ok ? "text-success" : "text-danger")}>
          {ok ? <Check size={12} /> : <X size={12} />}
        </span>
        <span className="min-w-0 truncate font-medium text-foreground">{label}</span>
        <span className="shrink-0 font-mono text-[10px] text-muted-foreground">
          {result.task_id}
        </span>
        <span
          className={cn(
            "ml-auto shrink-0 font-mono text-[10px] uppercase",
            ok ? "text-success" : "text-danger",
          )}
        >
          exit {exitCode}
        </span>
      </summary>
      <div className="border-t border-border px-2.5 pb-2">
        <code className="mt-1.5 block font-mono text-[11px] whitespace-pre-wrap text-foreground [overflow-wrap:anywhere]">
          $ {result.command}
        </code>
        {result.stdout && (
          <pre className="mt-1.5 max-h-56 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-muted-foreground">
            {truncate(result.stdout, 2000)}
          </pre>
        )}
        {result.stderr && (
          <pre className="mt-1.5 max-h-56 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-danger">
            {truncate(result.stderr, 2000)}
          </pre>
        )}
      </div>
    </details>
  );
}

function truncate(s: string, max: number): string {
  if (s.length <= max) return s;
  return `${s.slice(0, max)}\n… (${s.length - max} more chars truncated)`;
}
