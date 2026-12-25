/**
 * Subagent trace tree store — maintains a live view of the subagent execution
 * tree, fed by `progress` events from the daemon's trace SSE stream.
 *
 * Each TraceEvent carries `node_id` + `parent_id`, forming a tree. We store a
 * flat map keyed by `node_id` and reconstruct the tree in the UI via
 * `parent_id` lookups. Nodes are updated in-place on each progress event;
 * stale nodes (from a previous turn) are cleared when a new root node arrives.
 */
import { create } from "zustand";
import type { ModelRoutingInfo, TraceEvent } from "../api/types";

export interface SubagentNode {
  nodeId: string;
  parentId: string | null;
  /** Root daemon session id this subagent belongs to (used as the
   *  `session_id` query param for the capability-scoped agent API). */
  sessionId: string;
  label: string;
  status: string;
  round: number | null;
  currentTool: string | null;
  /** Accumulated live text deltas (non-terminal streaming). Replaced by
   *  `resultText` when the terminal event arrives (single source of truth). */
  liveText: string;
  /** Accumulated live reasoning deltas (non-terminal). Cleared on terminal,
   *  same contract as `liveText`. */
  liveReasoning: string;
  /** Final result text (from the terminal trace event's `result`). */
  resultText: string | null;
  elapsedMs: number;
  cumulativeTokens: number;
  lastUpdated: number;
  /** Model routing decision carried by the latest progress event that
   *  included it; events without the field keep the node's previous value. */
  model_routing?: ModelRoutingInfo;
}

export interface SubagentTraceState {
  nodes: Map<string, SubagentNode>;
  rootSessionId: string | null;

  /** Upsert a node from a trace event. Clears the tree when a new root arrives. */
  upsertFromEvent: (ev: TraceEvent) => void;
  /** Clear all nodes (e.g. on session switch). */
  clear: () => void;
}

/**
 * Terminal lifecycle statuses — the event's `result` (if any) is authoritative
 * for these; the live text buffer is dropped. Mirrors the panel's `isTerminal`.
 */
function isTerminalStatus(status: string): boolean {
  const s = status.toLowerCase();
  return (
    s === "completed" ||
    s === "done" ||
    s === "failed" ||
    s === "error" ||
    s === "cancelled"
  );
}

export const useSubagentTraceStore = create<SubagentTraceState>((set, get) => ({
  nodes: new Map(),
  rootSessionId: null,

  upsertFromEvent: (ev) => {
    set((state) => {
      // Merge against the existing node so live text deltas ACCUMULATE: the
      // current implementation replaces the whole node object, which would
      // reset `liveText` to just the latest chunk on every progress event.
      // Note: deltas may be missing frames (SSE replay / slow-subscriber
      // `Lagged` drops) — the buffer is best-effort only; the terminal
      // event's `result` remains the single source of truth for final text.
      const existing = state.nodes.get(ev.node_id);
      const terminal = isTerminalStatus(ev.status);
      const nodes = new Map(state.nodes);
      const isRoot = !ev.parent_id;

      const node: SubagentNode = {
        nodeId: ev.node_id,
        parentId: ev.parent_id ?? null,
        sessionId: ev.session_id,
        label: ev.label,
        status: ev.status,
        round: ev.round ?? null,
        currentTool: ev.current_tool ?? null,
        // Delta append for non-terminal streaming; on the terminal event the
        // result REPLACES the buffer (never concatenated) and liveText clears.
        liveText:
          !terminal && ev.text_delta
            ? (existing?.liveText ?? "") + ev.text_delta
            : terminal
              ? ""
              : (existing?.liveText ?? ""),
        liveReasoning:
          !terminal && ev.reasoning_delta
            ? (existing?.liveReasoning ?? "") + ev.reasoning_delta
            : terminal
              ? ""
              : (existing?.liveReasoning ?? ""),
        // Terminal event: resultText wins, liveText cleared above.
        resultText: ev.result ?? null,
        elapsedMs: ev.elapsed_ms,
        cumulativeTokens: ev.cumulative_tokens,
        lastUpdated: Date.now(),
        // Events that omit model_routing (or send null) keep the node's
        // previous routing info; only a present value replaces it.
        model_routing: ev.model_routing ?? existing?.model_routing,
      };

      // When a new root arrives, clear previous turn's tree (the old root
      // has completed). This keeps the view focused on the current activity.
      if (isRoot && state.rootSessionId && state.rootSessionId !== ev.session_id) {
        nodes.clear();
      }

      nodes.set(node.nodeId, node);
      return {
        nodes,
        rootSessionId: isRoot ? ev.session_id : state.rootSessionId,
      };
    });
  },

  clear: () => {
    get().nodes.clear();
    set({ nodes: new Map(), rootSessionId: null });
  },
}));

/**
 * Build a children map from the flat node map, keyed by parent_id.
 * Root nodes (parent_id null) are collected separately.
 */
export function buildChildrenMap(
  nodes: Map<string, SubagentNode>,
): { roots: SubagentNode[]; children: Map<string, SubagentNode[]> } {
  const roots: SubagentNode[] = [];
  const children = new Map<string, SubagentNode[]>();

  for (const node of nodes.values()) {
    if (!node.parentId) {
      roots.push(node);
    } else {
      const siblings = children.get(node.parentId);
      if (siblings) {
        siblings.push(node);
      } else {
        children.set(node.parentId, [node]);
      }
    }
  }

  // Sort by lastUpdated for stable display.
  roots.sort((a, b) => a.lastUpdated - b.lastUpdated);
  for (const siblings of children.values()) {
    siblings.sort((a, b) => a.lastUpdated - b.lastUpdated);
  }

  return { roots, children };
}

/**
 * Reconstruct the ancestor chain of agent ids for `nodeId`, root-first
 * (root ... target). Returns `[]` if the node is unknown. Used to navigate the
 * capability-scoped agent API from the root session down to a target subagent:
 * each level's navigation capability is discovered from its parent's local
 * view, so the caller must walk the chain one `navigateAgentView` at a time.
 */
export function buildAncestorChain(
  nodes: Map<string, SubagentNode>,
  nodeId: string,
): string[] {
  const chain: string[] = [];
  if (!nodes.has(nodeId)) return chain;
  const seen = new Set<string>();
  let n: SubagentNode | undefined = nodes.get(nodeId);
  while (n && !seen.has(n.nodeId)) {
    seen.add(n.nodeId);
    chain.push(n.nodeId);
    if (!n.parentId) break;
    n = nodes.get(n.parentId);
  }
  chain.reverse(); // root-first
  return chain;
}
