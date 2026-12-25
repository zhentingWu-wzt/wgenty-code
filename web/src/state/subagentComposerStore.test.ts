import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { toast } from "sonner";
import { DaemonError } from "../api/client";
import {
  resolveComposerTarget,
  sendChildMessageOrReport,
  setChildMessagesForTest,
  useSubagentComposerStore,
} from "./subagentComposerStore";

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
  // Real tab ids are `subagent:<nodeId>` (uiStore.ts:194) and nodeId === agent_id.
  it("routes a live subagent tab to the child inbox, deriving agentId from the tab id", () => {
    expect(
      resolveComposerTarget("subagent:n1", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: false,
        agentId: null,
      }),
    ).toEqual({ kind: "child", sessionId: "sess-1", cap: "cap-1", agentId: "n1" });
  });

  it("prefers the store agentId over the tab-id suffix", () => {
    expect(
      resolveComposerTarget("subagent:n1", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: false,
        agentId: "agent-A",
      }),
    ).toEqual({ kind: "child", sessionId: "sess-1", cap: "cap-1", agentId: "agent-A" });
  });

  it("keeps an agent id containing ':' intact (no suffix truncation)", () => {
    expect(
      resolveComposerTarget("subagent:team:lead", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: false,
        agentId: null,
      }),
    ).toEqual({ kind: "child", sessionId: "sess-1", cap: "cap-1", agentId: "team:lead" });
  });

  it("falls back to main for a chat tab, terminal child, or missing cap", () => {
    expect(
      resolveComposerTarget("chat", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: false,
        agentId: null,
      }),
    ).toEqual({ kind: "main" });
    expect(
      resolveComposerTarget("subagent:n1", {
        targetCap: "cap-1",
        rootSessionId: "sess-1",
        terminal: true,
        agentId: null,
      }),
    ).toEqual({ kind: "main" });
    expect(
      resolveComposerTarget("subagent:n1", {
        targetCap: null,
        rootSessionId: null,
        terminal: false,
        agentId: null,
      }),
    ).toEqual({ kind: "main" });
    expect(
      resolveComposerTarget("subagent:n1", {
        targetCap: "cap-1",
        rootSessionId: null,
        terminal: false,
        agentId: null,
      }),
    ).toEqual({ kind: "main" });
  });
});

describe("pendingChildMessages", () => {
  beforeEach(() => {
    useSubagentComposerStore.getState().clear();
    useSubagentComposerStore.getState().clearAllQueues();
  });

  it("enqueue 按发送顺序追加且按 agentId 隔离", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "first");
    s.enqueueChildMessage("A", "m-2", "second");
    s.enqueueChildMessage("B", "m-3", "other");
    const q = useSubagentComposerStore.getState().pendingChildMessages;
    expect(q.A.map((m) => m.messageId)).toEqual(["m-1", "m-2"]);
    expect(q.B.map((m) => m.messageId)).toEqual(["m-3"]);
  });

  it("enqueue 不重复同一 messageId", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "first");
    s.enqueueChildMessage("A", "m-1", "dup");
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toHaveLength(1);
  });

  it("markChildMessagesConsumed 移出匹配项并返回数量；未知 agentId 返回 0", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "a");
    s.enqueueChildMessage("A", "m-2", "b");
    s.enqueueChildMessage("A", "m-3", "c");
    expect(s.markChildMessagesConsumed("A", ["m-1", "m-3"])).toBe(2);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A.map((m) => m.messageId)).toEqual(["m-2"]);
    expect(useSubagentComposerStore.getState().markChildMessagesConsumed("ZZ", ["m-1"])).toBe(0);
  });

  it("removeChildMessage 本地移出并返回是否命中", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "a");
    expect(s.removeChildMessage("A", "m-1")).toBe(true);
    expect(s.removeChildMessage("A", "m-1")).toBe(false);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toEqual([]);
  });

  it("clearChildMessages 清空并返回被丢弃的数量", () => {
    const s = useSubagentComposerStore.getState();
    s.enqueueChildMessage("A", "m-1", "a");
    s.enqueueChildMessage("A", "m-2", "b");
    s.enqueueChildMessage("B", "m-3", "c");
    expect(s.clearChildMessages("A")).toBe(2);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toBeUndefined();
    expect(useSubagentComposerStore.getState().pendingChildMessages.B).toHaveLength(1);
  });

  it("setTarget 记录 agentId；clear 清空 agentId 但保留队列", () => {
    useSubagentComposerStore.getState().setTarget("cap", "sess", false, "A");
    expect(useSubagentComposerStore.getState().agentId).toBe("A");
    useSubagentComposerStore.getState().enqueueChildMessage("A", "m-1", "a");
    useSubagentComposerStore.getState().clear();
    expect(useSubagentComposerStore.getState().agentId).toBeNull();
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toHaveLength(1);
  });

  it("oldestChildMessage 返回队首，空队列返回 null", () => {
    const s = useSubagentComposerStore.getState();
    expect(s.oldestChildMessage("A")).toBeNull();
    s.enqueueChildMessage("A", "m-1", "first");
    s.enqueueChildMessage("A", "m-2", "second");
    expect(s.oldestChildMessage("A")?.messageId).toBe("m-1");
  });
});

describe("setChildMessagesForTest", () => {
  it("直接设置某 agent 的队列（测试夹具）", () => {
    setChildMessagesForTest("A", [{ messageId: "x", text: "t", sentAt: 1 }]);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toHaveLength(1);
  });
});

describe("sendChildMessageOrReport", () => {
  beforeEach(() => {
    useSubagentComposerStore.getState().clearAllQueues();
  });
  // Restore after every test so the last spy does not outlive this describe.
  afterEach(() => vi.restoreAllMocks());

  it("成功时以响应 message_id 入队且不弹 toast", async () => {
    const spies = [
      vi.spyOn(toast, "success"),
      vi.spyOn(toast, "error"),
      vi.spyOn(toast, "info"),
      vi.spyOn(toast, "warning"),
    ];
    const send = vi.fn(async () => ({ queued: true, message_id: "srv-1" }));
    await sendChildMessageOrReport({ sessionId: "s", cap: "c", agentId: "A" }, "hello", send);
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toEqual([
      { messageId: "srv-1", text: "hello", sentAt: expect.any(Number) },
    ]);
    for (const spy of spies) expect(spy).not.toHaveBeenCalled();
  });

  it("409 时提示『已结束』且不入队", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    const send = vi.fn(async () => {
      throw new DaemonError("subagent A is Completed — no longer accepting messages", 409);
    });
    await sendChildMessageOrReport({ sessionId: "s", cap: "c", agentId: "A" }, "hello", send);
    expect(errorSpy).toHaveBeenCalledWith(expect.stringContaining("已结束"));
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toBeUndefined();
  });

  it("响应缺 message_id 视为失败并提示，不入队", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    const send = vi.fn(async () => ({ queued: true, message_id: "" }));
    await sendChildMessageOrReport({ sessionId: "s", cap: "c", agentId: "A" }, "hello", send);
    expect(errorSpy).toHaveBeenCalled();
    expect(useSubagentComposerStore.getState().pendingChildMessages.A).toBeUndefined();
  });

  it("非 409 错误透传错误文案", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    const send = vi.fn(async () => {
      throw new DaemonError("boom", 500);
    });
    await sendChildMessageOrReport({ sessionId: "s", cap: "c", agentId: "A" }, "hello", send);
    expect(errorSpy).toHaveBeenCalledWith(expect.stringContaining("boom"));
  });
});
