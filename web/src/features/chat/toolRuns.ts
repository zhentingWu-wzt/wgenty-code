/**
 * Tool run grouping (read-only cross-name collapse) — mirrors the TUI side
 * (`src/tui/components/tool_runs.rs` `READ_ONLY_TOOLS`). Comment-to-comment
 * sync, no shared config by design.
 */

/** Minimum consecutive read-only tool calls required to form a group. */
export const TOOL_RUN_GROUP_MIN = 3;

/** Cross-name read-only set eligible for run grouping. */
const READ_ONLY_TOOLS = new Set([
  "grep",
  "glob",
  "search",
  "file_read",
  "ls",
  "list_files",
  "view",
  "web_search",
  "web_fetch",
  "subagent_trace",
  "memory_search",
  "think",
]);

export function isReadOnlyTool(name: string | undefined): boolean {
  return !!name && READ_ONLY_TOOLS.has(name.toLowerCase());
}

/** A render item produced by {@link deriveToolRuns}. */
export type ToolRunItem<T> =
  | { kind: "single"; index: number; message: T }
  | {
      kind: "group";
      /** Message ids of the group members (first is the group key). */
      memberIds: string[];
      members: T[];
      lastToolName: string;
      lastArgs: unknown;
    };

interface GroupableMessage {
  id: string;
  role: string;
  toolName?: string;
  toolArgs?: unknown;
  streaming?: boolean;
  /** Assistant round text; empty means the bubble carries no visible
   *  content (a round boundary that only called tools). */
  content?: string;
}

function groupable(m: GroupableMessage & { collapsed?: boolean }): boolean {
  // `collapsed === false` = the user globally expanded tool output; such
  // members leave their run (global expand dissolves groups, mirroring TUI).
  return m.role === "tool" && !m.streaming && m.collapsed !== false && isReadOnlyTool(m.toolName);
}

/**
 * Derive render items: consecutive groupable runs of length
 * ≥ {@link TOOL_RUN_GROUP_MIN} become a group; shorter runs and any
 * non-groupable message stay single.
 *
 * Round-boundary assistant bubbles (no visible text — the round only called
 * tools) do NOT break a run: they render nothing, so grouping across them
 * keeps the timeline compact without hiding information. An assistant bubble
 * with content still breaks the run — the model spoke between calls and its
 * text must stay positioned between them.
 */
export function deriveToolRuns<T extends GroupableMessage>(
  messages: T[],
): ToolRunItem<T>[] {
  const items: ToolRunItem<T>[] = [];
  let run: T[] = [];

  const flush = () => {
    if (run.length >= TOOL_RUN_GROUP_MIN) {
      const last = run[run.length - 1];
      items.push({
        kind: "group",
        memberIds: run.map((m) => m.id),
        members: run,
        lastToolName: last.toolName ?? "tool",
        lastArgs: last.toolArgs,
      });
    } else {
      for (const m of run) items.push({ kind: "single", index: -1, message: m });
    }
    run = [];
  };

  const invisibleRoundBoundary = (m: T): boolean =>
    m.role === "assistant" && !m.streaming && !(m.content ?? "").trim();

  for (const m of messages) {
    if (groupable(m)) {
      run.push(m);
    } else if (run.length > 0 && invisibleRoundBoundary(m)) {
      // Empty assistant round bubble between tool calls: skip it — the run
      // continues across the round boundary instead of splitting.
      continue;
    } else {
      flush();
      items.push({ kind: "single", index: -1, message: m });
    }
  }
  flush();
  return items;
}
