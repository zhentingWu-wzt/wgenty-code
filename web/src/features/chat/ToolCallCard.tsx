import { Check, CircleSlash, Loader2, X } from "lucide-react";
import type { ToolExecution } from "../../agent/types";
import { cn } from "../../lib/utils";
import { DiffView } from "./DiffView";
import { hasDiff } from "./diffUtils";
import { QuestionToolSection } from "./QuestionToolSection";
import { hasQuestionSection } from "./questionToolUtils";
import { describeTool } from "./toolDescribe";

/** Status → accent classes (left color bar + status text/icon color). */
const STATUS_STYLES = {
  ok: { bar: "border-l-success", text: "text-success" },
  error: { bar: "border-l-danger", text: "text-danger" },
  denied: { bar: "border-l-warning", text: "text-warning" },
} as const;

/**
 * Collapsed-by-default tool call (Codex-style: one summary line, click to
 * expand). The summary shows the tool name + a one-field arg preview + status,
 * so a run of tool calls reads as a compact log rather than a wall of boxes.
 */
export function ToolCallCard({ exec }: { exec: ToolExecution }) {
  const { call, response, permissionDecision } = exec;
  const ok = response.success;
  const denied = permissionDecision === "deny";
  const toolName = call.function.name;
  const showDiff = hasDiff(toolName, response);
  const argsRecord = parseArgs(call.function.arguments);
  const summary = describeTool(toolName, argsRecord, false);

  let argsPreview = call.function.arguments;
  try {
    argsPreview = JSON.stringify(JSON.parse(call.function.arguments), null, 2);
  } catch {
    // leave raw
  }

  const status = denied ? "denied" : ok ? "ok" : "error";
  const styles = STATUS_STYLES[status];
  const statusIcon = denied ? (
    <CircleSlash size={12} />
  ) : ok ? (
    <Check size={12} />
  ) : (
    <X size={12} />
  );

  const askSection = hasQuestionSection(exec);

  return (
    <details
      className={cn(
        "overflow-hidden rounded-md border border-border border-l-[3px] text-[12px] open:bg-card",
        styles.bar,
      )}
      data-status={status}
    >
      <summary className="flex cursor-pointer items-center gap-2 px-2.5 py-1.5 text-[12px] select-none">
        <span className={cn("inline-flex shrink-0", styles.text)}>{statusIcon}</span>
        <span className="shrink-0 font-mono font-medium text-foreground">{toolName}</span>
        {summary && (
          <span className="min-w-0 truncate font-mono text-[11px] text-muted-foreground">
            {summary}
          </span>
        )}
        <span className={cn("ml-auto shrink-0 text-[10px] tracking-wide uppercase", styles.text)}>
          {status}
        </span>
      </summary>
      <div className="border-t border-border px-2.5 pb-2">
        {askSection ? <QuestionToolSection exec={exec} /> : null}
        {argsPreview && !showDiff && !askSection && (
          <pre className="mt-1.5 max-h-56 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-muted-foreground">
            {argsPreview}
          </pre>
        )}
        {response.error && (
          <pre className="mt-1.5 max-h-56 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-danger">
            {typeof response.error === "string"
              ? response.error
              : JSON.stringify(response.error, null, 2)}
          </pre>
        )}
        {showDiff ? (
          <DiffView toolName={toolName} response={response} />
        ) : (
          response.content && (
            <pre className="mt-1.5 max-h-56 overflow-y-auto font-mono text-[11px] whitespace-pre-wrap text-muted-foreground">
              {truncate(response.content, 2000)}
            </pre>
          )
        )}
      </div>
    </details>
  );
}

/**
 * Timeline-mode placeholder shown while a tool is executing: same compact
 * one-line shape as ToolCallCard, but with a spinner instead of a result.
 * Replaced in place by <ToolCallCard> when the tool_result arrives.
 */
export function RunningToolCard({ name, args }: { name: string; args?: Record<string, unknown> }) {
  const summary = describeTool(name, args, true);
  return (
    <div className="flex items-center gap-2 overflow-hidden rounded-md border border-border border-l-[3px] border-l-primary px-2.5 py-1.5 text-[12px] text-muted-foreground">
      <Loader2 size={12} className="shrink-0 animate-spin text-primary" />
      <span className="shrink-0 font-mono font-medium text-foreground">{name}</span>
      {summary && (
        <span className="min-w-0 truncate font-mono text-[11px] text-muted-foreground">
          {summary}
        </span>
      )}
      <span className="ml-auto shrink-0 text-[10px] tracking-wide uppercase text-muted-foreground">
        running…
      </span>
    </div>
  );
}

/** Parse a tool-call arguments JSON string into a record. */
function parseArgs(argsJson: string): Record<string, unknown> | undefined {
  try {
    return JSON.parse(argsJson) as Record<string, unknown>;
  } catch {
    return undefined;
  }
}

function truncate(s: string, max: number): string {
  if (s.length <= max) return s;
  return `${s.slice(0, max)}\n… (${s.length - max} more chars truncated)`;
}
