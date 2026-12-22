import { beforeEach, describe, expect, it } from "vitest";
import { resolveComposerTarget, useSubagentComposerStore } from "./subagentComposerStore";

describe("subagentComposerStore", () => {
  beforeEach(() => useSubagentComposerStore.getState().clear());

  it("setTarget records cap/session/terminal; clear resets", () => {
    useSubagentComposerStore.getState().setTarget("cap-1", "sess-1", false);
    expect(useSubagentComposerStore.getState().targetCap).toBe("cap-1");
    expect(useSubagentComposerStore.getState().rootSessionId).toBe("sess-1");
    expect(useSubagentComposerStore.getState().terminal).toBe(false);
    useSubagentComposerStore.getState().clear();
    expect(useSubagentComposerStore.getState().targetCap).toBeNull();
    expect(useSubagentComposerStore.getState().rootSessionId).toBeNull();
    expect(useSubagentComposerStore.getState().terminal).toBe(false);
  });
});

describe("resolveComposerTarget", () => {
  it("routes a live subagent tab to the child inbox", () => {
    expect(
      resolveComposerTarget("subagent:sess-1:n1", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: false,
      }),
    ).toEqual({ kind: "child", sessionId: "sess-1", cap: "cap-1" });
  });

  it("falls back to main for a chat tab, terminal child, or missing cap", () => {
    expect(
      resolveComposerTarget("chat", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: false,
      }),
    ).toEqual({ kind: "main" });
    expect(
      resolveComposerTarget("subagent:sess-1:n1", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: true,
      }),
    ).toEqual({ kind: "main" });
    expect(
      resolveComposerTarget("subagent:sess-1:n1", {
        targetCap: null,
        rootSessionId: null,
        terminal: false,
      }),
    ).toEqual({ kind: "main" });
    expect(
      resolveComposerTarget("subagent:sess-1:n1", {
        targetCap: "cap-1",
        rootSessionId: null,
        terminal: false,
      }),
    ).toEqual({ kind: "main" });
  });
});
