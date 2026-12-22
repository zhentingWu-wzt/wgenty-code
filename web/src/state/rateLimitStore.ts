/**
 * Volatile rate-limit badge state, driven by rate_limited /
 * rate_limit_cleared trace events. NOT persisted (design: badge is advisory;
 * a lost `cleared` event is healed by the sweep grace window).
 */
import { create } from "zustand";
import type { TraceEvent } from "../api/types";

export interface RateLimitEntry {
  retryAfterSecs: number;
  since: number;
}

/** Grace beyond retry_after before a never-cleared entry is swept. */
const SWEEP_GRACE_MS = 60_000;

interface RateLimitState {
  /** Keyed by trace event node_id (subagent agent_id, or session id for the
   *  main loop's degraded routing). */
  limited: Map<string, RateLimitEntry>;
  applyEvent: (ev: TraceEvent) => void;
  sweep: () => void;
}

export const useRateLimitStore = create<RateLimitState>((set) => ({
  limited: new Map(),
  applyEvent: (ev) => {
    if (ev.kind !== "rate_limited" && ev.kind !== "rate_limit_cleared") return;
    set((state) => {
      const limited = new Map(state.limited);
      if (ev.kind === "rate_limit_cleared") {
        limited.delete(ev.node_id);
      } else {
        limited.set(ev.node_id, {
          retryAfterSecs: ev.rate_limit?.retry_after_secs ?? 0,
          since: Date.now(),
        });
      }
      return { limited };
    });
  },
  sweep: () => {
    const now = Date.now();
    set((state) => {
      const limited = new Map(state.limited);
      for (const [k, v] of limited) {
        if (now - v.since > v.retryAfterSecs * 1000 + SWEEP_GRACE_MS) limited.delete(k);
      }
      return { limited };
    });
  },
}));
