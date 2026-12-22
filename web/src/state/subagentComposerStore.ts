/**
 * Bridge between SubagentDetailPanel (which resolves the scoped navigation
 * capability via polling) and the App-level Composer (which owns send/stop).
 * The panel publishes its target on mount/poll; the App routes Composer
 * callbacks to the child inbox while a subagent tab is active.
 */
import { create } from "zustand";

export interface SubagentComposerTarget {
  targetCap: string | null;
  rootSessionId: string | null;
  terminal: boolean;
  setTarget: (cap: string | null, rootSessionId: string | null, terminal: boolean) => void;
  clear: () => void;
}

export const useSubagentComposerStore = create<SubagentComposerTarget>((set) => ({
  targetCap: null,
  rootSessionId: null,
  terminal: false,
  setTarget: (targetCap, rootSessionId, terminal) => set({ targetCap, rootSessionId, terminal }),
  clear: () => set({ targetCap: null, rootSessionId: null, terminal: false }),
}));

/** Pure routing decision for the App-level Composer (unit-testable). */
export type ComposerRoute =
  | { kind: "child"; sessionId: string; cap: string }
  | { kind: "main" };

export function resolveComposerTarget(
  activeTabId: string | null,
  target: Pick<SubagentComposerTarget, "targetCap" | "rootSessionId" | "terminal">,
): ComposerRoute {
  if (
    activeTabId?.startsWith("subagent:") &&
    target.targetCap &&
    target.rootSessionId &&
    !target.terminal
  ) {
    return { kind: "child", sessionId: target.rootSessionId, cap: target.targetCap };
  }
  return { kind: "main" };
}
