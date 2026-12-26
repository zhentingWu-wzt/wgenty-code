/**
 * subagentTraceStore liveText 语义测试：
 * - 非终态 progress 事件的 text_delta 增量累积到 liveText；
 * - 终态事件（completed/failed/cancelled）的 result 是唯一权威：
 *   resultText = result、liveText 清空，不得把 delta 与 result 拼接；
 * - 丢帧（SSE 重放 / 慢订阅 Lagged）容忍：delta 缺帧不炸，UI 不假设连续完整。
 */
import { beforeEach, describe, expect, it } from "vitest";
import type { ModelRoutingInfo, TraceEvent } from "../api/types";
import { useSubagentTraceStore } from "./subagentTraceStore";

const SESSION = "sess-live";

function ev(partial: Partial<TraceEvent> & { node_id: string }): TraceEvent {
  return {
    ts: Date.now(),
    session_id: SESSION,
    node_id: partial.node_id,
    parent_id: partial.parent_id ?? "root-1",
    label: partial.label ?? "task: analyze the auth flow",
    status: partial.status ?? "running",
    round: partial.round ?? 1,
    current_tool: partial.current_tool ?? null,
    elapsed_ms: partial.elapsed_ms ?? 100,
    cumulative_tokens: partial.cumulative_tokens ?? 42,
    result: partial.result,
    text_delta: partial.text_delta,
    reasoning_delta: partial.reasoning_delta,
    model_routing: partial.model_routing,
    kind: "progress",
  };
}

/** 重置 store：直接换新 Map，绕开 clear() 对旧 Map 引用的原地清空。 */
function resetStore() {
  useSubagentTraceStore.setState({ nodes: new Map(), rootSessionId: null });
}

function nodeOf(nodeId: string) {
  return useSubagentTraceStore.getState().nodes.get(nodeId);
}

describe("subagentTraceStore liveText", () => {
  beforeEach(resetStore);

  it("appends text_delta to liveText and collapses on terminal", () => {
    const s = useSubagentTraceStore.getState();

    // 两个非终态 delta："a" + "b" -> liveText "ab"
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "a" }));
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "b" }));
    let n = nodeOf("n1");
    expect(n?.liveText).toBe("ab");
    expect(n?.resultText).toBeNull();

    // 终态：result "final" 收口 -> liveText 清空、resultText = "final"，
    // 绝不是 "abfinal"（不拼接）。
    s.upsertFromEvent(ev({ node_id: "n1", status: "completed", result: "final" }));
    n = nodeOf("n1");
    expect(n?.liveText).toBe("");
    expect(n?.resultText).toBe("final");
  });

  it("clears liveText on every terminal status variant", () => {
    const s = useSubagentTraceStore.getState();
    for (const [i, status] of ["failed", "error", "cancelled", "done"].entries()) {
      const id = `n-${status}`;
      s.upsertFromEvent(ev({ node_id: id, text_delta: "partial text" }));
      expect(nodeOf(id)?.liveText).toBe("partial text");
      s.upsertFromEvent(
        ev({ node_id: id, status, result: status === "done" ? null : `err ${i}` }),
      );
      expect(nodeOf(id)?.liveText).toBe("");
    }
  });

  it("keeps accumulated liveText when a non-terminal event carries no delta", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "chunk1" }));
    // 进度/工具事件常不带 text_delta：不应把已有缓冲清掉。
    s.upsertFromEvent(ev({ node_id: "n1", current_tool: "grep", text_delta: null }));
    expect(nodeOf("n1")?.liveText).toBe("chunk1");
    expect(nodeOf("n1")?.currentTool).toBe("grep");
  });

  it("tolerates missing delta frames (replay / slow-subscriber drops)", () => {
    const s = useSubagentTraceStore.getState();
    // 帧序列 ["a", <丢>, "c"]：缓冲是尽力而为的 "ac"，不抛错、不重复。
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "a" }));
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "c" }));
    expect(nodeOf("n1")?.liveText).toBe("ac");
  });

  it("does not leak liveText between sibling nodes", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "one" }));
    s.upsertFromEvent(ev({ node_id: "n2", text_delta: "two" }));
    expect(nodeOf("n1")?.liveText).toBe("one");
    expect(nodeOf("n2")?.liveText).toBe("two");
  });

  it("unknown node without delta starts with empty liveText", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "fresh", current_tool: "read" }));
    expect(nodeOf("fresh")?.liveText).toBe("");
  });
});

describe("subagentTraceStore model_routing", () => {
  beforeEach(resetStore);

  const ROUTING_HEAVY: ModelRoutingInfo = {
    provider: "anthropic",
    model: "claude-opus-4",
    tier: "heavy",
    route_source: "explicit",
    fallback_reason: null,
    cross_provider: false,
    score: null,
    returned_to_session: false,
  };

  const ROUTING_LIGHT: ModelRoutingInfo = {
    provider: "zhipu",
    model: "glm-4.5-air",
    tier: "light",
    route_source: "scored",
    fallback_reason: { tier_unavailable: "heavy" },
    cross_provider: true,
    score: 0.87,
    returned_to_session: true,
  };

  it("事件带 model_routing 时更新 SubagentNode.model_routing", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", model_routing: ROUTING_HEAVY }));
    expect(nodeOf("n1")?.model_routing).toEqual(ROUTING_HEAVY);

    // 后续事件携带新的路由信息时覆盖旧值。
    s.upsertFromEvent(ev({ node_id: "n1", model_routing: ROUTING_LIGHT }));
    expect(nodeOf("n1")?.model_routing).toEqual(ROUTING_LIGHT);
  });

  it("事件不带 model_routing 或为 null 时保留同节点旧值，不影响其他节点", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", model_routing: ROUTING_HEAVY }));

    // 同一节点：后续事件缺省该字段 -> 保留旧值。
    s.upsertFromEvent(ev({ node_id: "n1", current_tool: "grep" }));
    expect(nodeOf("n1")?.model_routing).toEqual(ROUTING_HEAVY);

    // 同一节点：显式 null -> 同样保留旧值。
    s.upsertFromEvent(ev({ node_id: "n1", model_routing: null }));
    expect(nodeOf("n1")?.model_routing).toEqual(ROUTING_HEAVY);

    // 其他节点不受影响：新节点不带该字段 -> undefined。
    s.upsertFromEvent(ev({ node_id: "n2", model_routing: ROUTING_LIGHT }));
    s.upsertFromEvent(ev({ node_id: "n3" }));
    expect(nodeOf("n1")?.model_routing).toEqual(ROUTING_HEAVY);
    expect(nodeOf("n2")?.model_routing).toEqual(ROUTING_LIGHT);
    expect(nodeOf("n3")?.model_routing).toBeUndefined();
  });
});

describe("subagentTraceStore liveReasoning", () => {
  beforeEach(() => useSubagentTraceStore.getState().clear());

  it("非终态 reasoning_delta 累积到 liveReasoning", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", reasoning_delta: "想一" }));
    s.upsertFromEvent(ev({ node_id: "n1", reasoning_delta: "想二" }));
    expect(useSubagentTraceStore.getState().nodes.get("n1")?.liveReasoning).toBe("想一想二");
  });

  it("终态事件清空 liveReasoning，且不与 result 拼接", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", reasoning_delta: "想" }));
    s.upsertFromEvent(ev({ node_id: "n1", status: "completed", result: "最终正文" }));
    const node = useSubagentTraceStore.getState().nodes.get("n1");
    expect(node?.liveReasoning).toBe("");
    expect(node?.resultText).toBe("最终正文");
  });

  it("缺 reasoning_delta 字段的事件不炸（旧 daemon 降级）", () => {
    const s = useSubagentTraceStore.getState();
    s.upsertFromEvent(ev({ node_id: "n1", text_delta: "正文" }));
    expect(useSubagentTraceStore.getState().nodes.get("n1")?.liveReasoning).toBe("");
  });
});
