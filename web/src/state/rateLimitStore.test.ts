import { beforeEach, describe, expect, it, vi } from "vitest";
import type { TraceEvent } from "../api/types";
import { useRateLimitStore } from "./rateLimitStore";

function rlEv(kind: "rate_limited" | "rate_limit_cleared", nodeId: string, secs = 7): TraceEvent {
  return {
    ts: Date.now(),
    session_id: "sess",
    node_id: nodeId,
    parent_id: null,
    label: "rate limited",
    status: kind === "rate_limited" ? "rate_limited" : "running",
    elapsed_ms: 0,
    cumulative_tokens: 0,
    kind,
    rate_limit: { agent_id: nodeId, session_id: "sess", retry_after_secs: secs },
  };
}

describe("rateLimitStore", () => {
  beforeEach(() => {
    useRateLimitStore.setState({ limited: new Map() });
    vi.useRealTimers();
  });

  it("lights on rate_limited, clears on rate_limit_cleared", () => {
    const s = useRateLimitStore.getState();
    s.applyEvent(rlEv("rate_limited", "agent-1", 7));
    expect(useRateLimitStore.getState().limited.get("agent-1")?.retryAfterSecs).toBe(7);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limit_cleared", "agent-1"));
    expect(useRateLimitStore.getState().limited.has("agent-1")).toBe(false);
  });

  it("a repeated rate_limited resets the countdown (since updates)", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limited", "agent-1", 7));
    vi.setSystemTime(5_000);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limited", "agent-1", 9));
    const entry = useRateLimitStore.getState().limited.get("agent-1");
    expect(entry?.since).toBe(5_000);
    expect(entry?.retryAfterSecs).toBe(9);
  });

  it("sweep removes entries past retryAfterSecs + 60s grace without a cleared event", () => {
    vi.useFakeTimers();
    vi.setSystemTime(0);
    useRateLimitStore.getState().applyEvent(rlEv("rate_limited", "agent-1", 2));
    vi.setSystemTime(63_000);
    useRateLimitStore.getState().sweep();
    expect(useRateLimitStore.getState().limited.has("agent-1")).toBe(false);
  });

  it("progress and other kinds do not affect rate-limit state", () => {
    const s = useRateLimitStore.getState();
    s.applyEvent(rlEv("rate_limited", "agent-1"));
    s.applyEvent({ ...rlEv("rate_limited", "agent-2"), kind: "progress" });
    expect(useRateLimitStore.getState().limited.has("agent-2")).toBe(false);
    expect(useRateLimitStore.getState().limited.has("agent-1")).toBe(true);
  });
});
