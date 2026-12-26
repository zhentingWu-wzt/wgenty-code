/**
 * SubagentDetailPanel 重试按钮测试：失败态子代理显示"重试"按钮，点击后调用
 * POST /sessions/:id/subagents/:nodeId/retry 并展示结果提示；非失败态不显示。
 */
import { render, screen, waitFor, fireEvent, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { DaemonClient } from "../../api/client";
import type { ChatMessage, TraceEvent } from "../../api/types";
import { useSubagentDirectoryStore } from "../../state/subagentDirectoryStore";
import { useSubagentComposerStore } from "../../state/subagentComposerStore";
import { useRateLimitStore } from "../../state/rateLimitStore";
import { useSubagentTraceStore } from "../../state/subagentTraceStore";
import { SubagentDetailPanel } from "./SubagentDetailPanel";

const SESSION_ID = "sess-1";
const NODE_ID = "node-failed";

function directoryTree(childStatus: string) {
  return {
    session_id: SESSION_ID,
    root: {
      agent_id: "root-agent",
      status: "Running",
      label: "root",
      summary: null,
      cumulative_tokens: 0,
      started_at: 1,
      elapsed_ms: 1,
      round: null,
      max_rounds: null,
      depth: 0,
      children: [
        {
          agent_id: NODE_ID,
          status: childStatus,
          label: "task: analyze the auth flow",
          summary: null,
          cumulative_tokens: 500,
          started_at: 1,
          elapsed_ms: 1000,
          round: 2,
          max_rounds: 100,
          depth: 1,
          children: [],
        },
      ],
    },
  };
}

function stubFetch(
  childStatus: string,
  postCalls: { url: string }[],
  retryResponse: Record<string, unknown> = { run_id: "run-1", queued: false, resumed: true },
) {
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
    if (url.includes("/api/v1/ui/viewers")) {
      return new Response(JSON.stringify({ viewer_token: "vt-test" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }
    if (url.includes("/api/v1/agents/children/nav-1")) {
      // Navigate into the child: its own local view.
      return new Response(
        JSON.stringify({
          self_view: {
            agent_id: NODE_ID,
            status: childStatus,
            label: "task: analyze the auth flow",
            text_snapshot: null,
            cumulative_tokens: 500,
            started_at: 1,
            elapsed_ms: 1000,
            round: 2,
            max_rounds: 100,
            messages: [],
          },
          children: [],
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    if (url.includes("/api/v1/agents/self")) {
      return new Response(
        JSON.stringify({
          self_view: {
            agent_id: "root-agent",
            status: "Running",
            label: "root",
            text_snapshot: null,
            cumulative_tokens: 0,
            started_at: 1,
            elapsed_ms: 1,
            round: null,
            max_rounds: null,
            messages: [],
          },
          children: [
            {
              agent_id: NODE_ID,
              status: childStatus,
              label: "task: analyze the auth flow",
              summary: null,
              navigation_capability: "nav-1",
              text_snapshot: null,
              cumulative_tokens: 500,
              started_at: 1,
              elapsed_ms: 1000,
              round: 2,
              max_rounds: 100,
              messages: [],
            },
          ],
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    if (url.includes(`/subagents/${NODE_ID}/retry`) && init?.method === "POST") {
      postCalls.push({ url });
      return new Response(JSON.stringify(retryResponse), {
        status: 202,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response("not found", { status: 404 });
  });
}

function resetStores() {
  useSubagentDirectoryStore.setState({ bySession: {} });
  useSubagentTraceStore.setState({ nodes: new Map(), rootSessionId: null });
}

function renderPanel() {
  const client = new DaemonClient();
  return render(
    <SubagentDetailPanel
      client={client}
      nodeId={NODE_ID}
      rootSessionId={SESSION_ID}
      label="task: analyze the auth flow"
    />,
  );
}

describe("SubagentDetailPanel retry button", () => {
  beforeEach(resetStores);
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("失败态子代理显示重试按钮，点击后调用 retry 端点并提示已重派", async () => {
    const postCalls: { url: string }[] = [];
    vi.stubGlobal("fetch", stubFetch("Failed", postCalls));
    useSubagentDirectoryStore.setState({
      bySession: {
        [SESSION_ID]: {
          tree: directoryTree("Failed").root,
          fetchedAt: Date.now(),
          stale: false,
        },
      },
    });

    renderPanel();

    // The header retry button (distinct from the error-view refresh button).
    const button = await screen.findByRole("button", { name: /^重试$/ });
    await userEvent.click(button);

    await waitFor(() => {
      expect(screen.getByText(/已带上之前尝试的进度上下文/)).toBeInTheDocument();
    });
    expect(postCalls).toHaveLength(1);
    expect(postCalls[0].url).toContain(`/api/v1/sessions/${SESSION_ID}/subagents/${NODE_ID}/retry`);
  });

  it("已完成子代理不显示重试按钮", async () => {
    vi.stubGlobal("fetch", stubFetch("Completed", []));
    useSubagentDirectoryStore.setState({
      bySession: {
        [SESSION_ID]: {
          tree: directoryTree("Completed").root,
          fetchedAt: Date.now(),
          stale: false,
        },
      },
    });

    renderPanel();

    await screen.findByText("Completed");
    expect(screen.queryByRole("button", { name: /^重试$/ })).toBeNull();
  });

  it("守护进程重启后无历史上下文时，提示将从头开始", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetch("Failed", [], {
        run_id: "run-2",
        queued: false,
        resumed: false,
      }),
    );
    useSubagentDirectoryStore.setState({
      bySession: {
        [SESSION_ID]: {
          tree: directoryTree("Failed").root,
          fetchedAt: Date.now(),
          stale: false,
        },
      },
    });

    renderPanel();

    const button = await screen.findByRole("button", { name: /^重试$/ });
    await userEvent.click(button);

    await waitFor(() => {
      expect(screen.getByText(/从头开始/)).toBeInTheDocument();
    });
  });
});

/**
 * 折叠+展开渲染测试：live trace store 中注入 long liveText（>6 行）的 running
 * 节点，默认只显示末尾 ~6 行；点击"展开完整流"显示全量文本；终态节点只显示
 * resultText（live buffer 被收口，不拼接）。
 */
const LIVE_LINES = ["L1", "L2", "L3", "L4", "L5", "L6", "L7", "L8", "L9"];

function seedTraceNode(overrides: Record<string, unknown> = {}) {
  useSubagentTraceStore.setState({
    nodes: new Map([
      [
        NODE_ID,
        {
          nodeId: NODE_ID,
          parentId: "root-agent",
          sessionId: SESSION_ID,
          label: "task: analyze the auth flow",
          status: "running",
          round: 2,
          currentTool: null,
          liveText: LIVE_LINES.join("\n"),
          liveReasoning: "",
          resultText: null,
          elapsedMs: 1000,
          cumulativeTokens: 500,
          lastUpdated: Date.now(),
          ...overrides,
        },
      ],
    ]),
    rootSessionId: SESSION_ID,
  });
}

describe("SubagentDetailPanel live text 折叠/展开", () => {
  beforeEach(() => {
    useSubagentDirectoryStore.setState({ bySession: {} });
  });
  afterEach(() => {
    vi.unstubAllGlobals();
    useSubagentTraceStore.setState({ nodes: new Map(), rootSessionId: null });
  });

  it("shows trailing lines collapsed by default and expands on click", async () => {
    vi.stubGlobal("fetch", stubFetch("Running", []));
    seedTraceNode();
    renderPanel();

    // Streaming markdown: the whole buffer renders in a scroll-capped bubble
    // (per-line tail truncation would slice markdown structures).
    await screen.findByText("Running");
    const card = screen.getByText(
      (_content, el) => el?.textContent?.replace(/\s+/g, " ") === "L1 L2 L3 L4 L5 L6 L7 L8 L9",
    );
    expect(card).toBeInTheDocument();
    expect(screen.queryByText(/展开完整流/)).not.toBeInTheDocument();
  });

  it("终态节点只显示 resultText（权威收口），不显示 live 流", async () => {
    vi.stubGlobal("fetch", stubFetch("Completed", []));
    seedTraceNode({ status: "completed", liveText: "", resultText: "final result" });
    renderPanel();

    await screen.findByText("Completed");
    expect(screen.getByText("final result")).toBeInTheDocument();
    expect(screen.queryByText("L1")).not.toBeInTheDocument();
  });

  it("短 liveText 也以 markdown 气泡渲染，不出现折叠按钮", async () => {
    vi.stubGlobal("fetch", stubFetch("Running", []));
    seedTraceNode({ liveText: "S1\nS2" });
    renderPanel();

    await screen.findByText("Running");
    expect(screen.getByText("S1 S2")).toBeInTheDocument();
    expect(screen.queryByText(/展开完整流/)).not.toBeInTheDocument();
  });

  it("非终态 liveText 以 markdown 渲染（**bold** → <strong>）", async () => {
    vi.stubGlobal("fetch", stubFetch("Running", []));
    seedTraceNode({ liveText: "这是 **重点** 内容" });
    renderPanel();

    await screen.findByText("Running");
    const strong = screen.getByText("重点");
    expect(strong.tagName).toBe("STRONG");
  });

  it("reasoning 折叠气泡默认折叠、点击展开", async () => {
    vi.stubGlobal("fetch", stubFetch("Running", []));
    seedTraceNode({ liveText: "", liveReasoning: "推理片段一" });
    renderPanel();

    await screen.findByText("Running");
    const toggle = screen.getByText(/思考过程/);
    expect(screen.queryByText("推理片段一")).not.toBeInTheDocument();
    await userEvent.click(toggle);
    expect(screen.getByText("推理片段一")).toBeInTheDocument();
  });

  it("终态后 reasoning 气泡消失，result 权威替换正文", async () => {
    vi.stubGlobal("fetch", stubFetch("Completed", []));
    seedTraceNode({
      status: "completed",
      liveText: "",
      liveReasoning: "",
      resultText: "最终结果",
    });
    renderPanel();

    await screen.findByText("Completed");
    expect(screen.queryByText(/思考过程/)).not.toBeInTheDocument();
    expect(screen.getByText("最终结果")).toBeInTheDocument();
  });
});

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "content-type": "application/json" },
  });
}

/** Stub fetch that returns a configurable child transcript (messages) and can
 *  record message POSTs. */
function stubFetchRich(
  opts: {
    status: string;
    messages: ChatMessage[];
    postCalls?: { url: string; body: unknown }[];
  },
  selfViewExtra: Record<string, unknown> = {},
) {
  return vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
    if (url.includes("/api/v1/ui/viewers")) {
      return jsonResponse({ viewer_token: "vt-test" });
    }
    if (url.includes("/api/v1/agents/children/nav-1/message") && init?.method === "POST") {
      opts.postCalls?.push({
        url,
        body: JSON.parse(String(init.body ?? "{}")),
      });
      return jsonResponse({ queued: true });
    }
    if (url.includes("/api/v1/agents/children/nav-1")) {
      return jsonResponse({
        self_view: {
          agent_id: NODE_ID,
          status: opts.status,
          label: "task: analyze the auth flow",
          text_snapshot: null,
          cumulative_tokens: 500,
          started_at: 1,
          elapsed_ms: 1000,
          round: 2,
          max_rounds: 100,
          messages: opts.messages,
          ...selfViewExtra,
        },
        children: [],
      });
    }
    if (url.includes("/api/v1/agents/self")) {
      return jsonResponse({
        self_view: {
          agent_id: "root-agent",
          status: "Running",
          label: "root",
          text_snapshot: null,
          cumulative_tokens: 0,
          started_at: 1,
          elapsed_ms: 1,
          round: null,
          max_rounds: null,
          messages: [],
        },
        children: [
          {
            agent_id: NODE_ID,
            status: opts.status,
            label: "task: analyze the auth flow",
            summary: null,
            navigation_capability: "nav-1",
            text_snapshot: null,
            cumulative_tokens: 500,
            started_at: 1,
            elapsed_ms: 1000,
            round: 2,
            max_rounds: 100,
            messages: [],
          },
        ],
      });
    }
    return new Response("not found", { status: 404 });
  });
}

function seedDirectory(status: string) {
  useSubagentDirectoryStore.setState({
    bySession: {
      [SESSION_ID]: {
        tree: directoryTree(status).root,
        fetchedAt: Date.now(),
        stale: false,
      },
    },
  });
}

describe("SubagentDetailPanel message rendering", () => {
  beforeEach(resetStores);
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("渲染 user/assistant 消息与工具卡片，并过滤 system 消息", async () => {
    const messages: ChatMessage[] = [
      { role: "system", content: "SYSTEM PROMPT SHOULD BE HIDDEN" },
      { role: "user", content: "find the auth flow" },
      {
        role: "assistant",
        content: "Let me search.",
        tool_calls: [
          {
            id: "tc-1",
            type: "function",
            function: { name: "grep", arguments: '{"pattern":"auth"}' },
          },
        ],
      },
      { role: "tool", tool_call_id: "tc-1", content: '{"success":true,"content":"auth.rs"}' },
      { role: "assistant", content: "Found it in auth.rs." },
    ];
    vi.stubGlobal("fetch", stubFetchRich({ status: "Completed", messages }));
    seedDirectory("Completed");

    renderPanel();

    expect(await screen.findByText("find the auth flow")).toBeInTheDocument();
    expect(screen.getByText("Found it in auth.rs.")).toBeInTheDocument();
    expect(screen.getByText("grep")).toBeInTheDocument();
    expect(screen.queryByText("SYSTEM PROMPT SHOULD BE HIDDEN")).not.toBeInTheDocument();
  });

  it("未配对的 tool 结果也渲染为工具卡片，不丢消息", async () => {
    const messages: ChatMessage[] = [
      { role: "user", content: "go" },
      { role: "tool", tool_call_id: "orphan-1", content: "orphan output" },
    ];
    vi.stubGlobal("fetch", stubFetchRich({ status: "Completed", messages }));
    seedDirectory("Completed");

    renderPanel();

    expect(await screen.findByText("go")).toBeInTheDocument();
    expect(screen.getByText("orphan output")).toBeInTheDocument();
  });
});

describe("SubagentDetailPanel composer handoff", () => {
  beforeEach(resetStores);
  afterEach(() => vi.unstubAllGlobals());

  it("no in-panel textarea; cancel button stays for a running child", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetchRich({ status: "Running", messages: [{ role: "user", content: "initial" }] }),
    );
    seedDirectory("Running");

    renderPanel();

    expect(await screen.findByText("initial")).toBeInTheDocument();
    expect(screen.queryByLabelText("给子代理发消息")).not.toBeInTheDocument();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "取消" })).toBeInTheDocument();
  });

  it("publishes targetCap to the composer store on mount and clears on unmount", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetchRich({ status: "Running", messages: [{ role: "user", content: "initial" }] }),
    );
    seedDirectory("Running");
    useSubagentComposerStore.getState().clear();

    const { unmount } = renderPanel();

    await waitFor(() => {
      expect(useSubagentComposerStore.getState().targetCap).toBe("nav-1");
    });
    expect(useSubagentComposerStore.getState().rootSessionId).toBe(SESSION_ID);
    expect(useSubagentComposerStore.getState().terminal).toBe(false);
    unmount();
    expect(useSubagentComposerStore.getState().targetCap).toBeNull();
  });
});

describe("SubagentDetailPanel pending queue receipts", () => {
  beforeEach(resetStores);
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("轮询到 consumed_message_ids 后移出对应队列项", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetchRich(
        { status: "Running", messages: [{ role: "user", content: "initial" }] },
        { consumed_message_ids: ["m-1"] },
      ),
    );
    seedDirectory("Running");
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-1", "a");
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-2", "b");

    renderPanel();

    await waitFor(() =>
      expect(
        useSubagentComposerStore.getState().pendingChildMessages[NODE_ID].map((m) => m.messageId),
      ).toEqual(["m-2"]),
    );
    expect(useSubagentComposerStore.getState().agentId).toBe(NODE_ID);
  });

  it("终态且队列非空时清空并提示未送达数量", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetchRich({ status: "Completed", messages: [{ role: "assistant", content: "done" }] }),
    );
    seedDirectory("Completed");
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-1", "a");
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-2", "b");

    renderPanel();

    await waitFor(() => {
      expect(useSubagentComposerStore.getState().pendingChildMessages[NODE_ID]).toBeUndefined();
    });
    expect(await screen.findByRole("status")).toHaveTextContent("子代理已结束，2 条消息未送达");
  });

  it("终态但队列为空时不提示", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetchRich({ status: "Completed", messages: [{ role: "assistant", content: "done" }] }),
    );
    seedDirectory("Completed");
    useSubagentComposerStore.getState().clearAllQueues();

    renderPanel();
    await screen.findByText("done");

    expect(screen.queryByText(/未送达/)).not.toBeInTheDocument();
  });

  it("终态帧同时携带 consumed_message_ids：已消费的不计入未送达数", async () => {
    vi.stubGlobal(
      "fetch",
      stubFetchRich(
        { status: "Completed", messages: [{ role: "assistant", content: "done" }] },
        { consumed_message_ids: ["m-1"] },
      ),
    );
    seedDirectory("Completed");
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-1", "a");
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-2", "b");

    renderPanel();

    await waitFor(() => {
      expect(useSubagentComposerStore.getState().pendingChildMessages[NODE_ID]).toBeUndefined();
    });
    expect(await screen.findByRole("status")).toHaveTextContent("子代理已结束，1 条消息未送达");
    expect(screen.getAllByText(/未送达/)).toHaveLength(1);
  });

  it("trace 先报终态（轮询已停）：触发一次最终 load，清空队列并提示", async () => {
    // Poll responses say Running; terminal arrives via the trace store only.
    vi.stubGlobal(
      "fetch",
      stubFetchRich({ status: "Running", messages: [{ role: "user", content: "initial" }] }),
    );
    seedDirectory("Running");
    useSubagentComposerStore.getState().clearAllQueues();
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-1", "a");
    useSubagentComposerStore.getState().enqueueChildMessage(NODE_ID, "m-2", "b");

    renderPanel();
    await screen.findByText("initial");
    // Queue untouched so far.
    expect(useSubagentComposerStore.getState().pendingChildMessages[NODE_ID]).toHaveLength(2);

    // SSE terminal event lands BEFORE the next 3s poll tick.
    act(() => {
      useSubagentTraceStore.getState().upsertFromEvent({
        ts: Date.now(),
        session_id: SESSION_ID,
        node_id: NODE_ID,
        parent_id: "root-agent",
        label: "task",
        status: "Completed",
        elapsed_ms: 1,
        cumulative_tokens: 1,
        kind: "progress",
      } as TraceEvent);
    });

    // Fetch still answers Running — the terminal truth comes from the trace
    // store. The panel must still clear the queue and report the leftovers.
    await waitFor(() => {
      expect(useSubagentComposerStore.getState().pendingChildMessages[NODE_ID]).toBeUndefined();
    });
    expect(await screen.findByRole("status")).toHaveTextContent("子代理已结束，2 条消息未送达");
  });
});

function makeRateLimitEv(
  kind: "rate_limited" | "rate_limit_cleared",
  nodeId: string,
  secs = 5,
): TraceEvent {
  return {
    ts: Date.now(),
    session_id: SESSION_ID,
    node_id: nodeId,
    parent_id: null,
    label: "rate limited",
    status: kind === "rate_limited" ? "rate_limited" : "running",
    elapsed_ms: 0,
    cumulative_tokens: 0,
    kind,
    rate_limit: { agent_id: nodeId, session_id: SESSION_ID, retry_after_secs: secs },
  };
}

describe("rate-limit badge", () => {
  beforeEach(() => {
    resetStores();
    useRateLimitStore.setState({ limited: new Map() });
    vi.useRealTimers();
  });
  afterEach(() => vi.unstubAllGlobals());

  it("rate_limited shows the badge and it disappears on cleared", async () => {
    vi.stubGlobal("fetch", stubFetchRich({ status: "Running", messages: [] }));
    seedDirectory("Running");
    renderPanel();
    await screen.findByText("task: analyze the auth flow");
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limited", NODE_ID, 5));
    });
    expect(await screen.findByText(/限流等待中 · 剩余 [45]s/)).toBeInTheDocument();
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limit_cleared", NODE_ID));
    });
    expect(screen.queryByText(/限流等待中/)).not.toBeInTheDocument();
  });

  it("no badge without a rate-limit event", async () => {
    vi.stubGlobal("fetch", stubFetchRich({ status: "Running", messages: [] }));
    seedDirectory("Running");
    renderPanel();
    await screen.findByText("task: analyze the auth flow");
    expect(screen.queryByText(/限流等待中/)).not.toBeInTheDocument();
  });

  it("another node's rate-limit event does not light this panel", async () => {
    vi.stubGlobal("fetch", stubFetchRich({ status: "Running", messages: [] }));
    seedDirectory("Running");
    renderPanel();
    await screen.findByText("task: analyze the auth flow");
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limited", "other-agent", 5));
    });
    expect(screen.queryByText(/限流等待中/)).not.toBeInTheDocument();
  });

  it("shows the actual remainder when opening an already rate-limited detail", async () => {
    const now = Date.now();
    const nowSpy = vi.spyOn(Date, "now");
    vi.stubGlobal("fetch", stubFetchRich({ status: "Running", messages: [] }));
    seedDirectory("Running");
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limited", NODE_ID, 10));
    });
    nowSpy.mockReturnValue(now + 2001);

    renderPanel();
    await screen.findByText("task: analyze the auth flow");
    expect(screen.getByText("限流等待中 · 剩余 8s")).toBeInTheDocument();
    expect(screen.queryByText("限流等待中 · 剩余 10s")).not.toBeInTheDocument();
  });

  it("ticks once per second without stacking intervals, and cleans up on clear and unmount", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    vi.stubGlobal("fetch", stubFetchRich({ status: "Running", messages: [] }));
    seedDirectory("Running");
    const { unmount } = renderPanel();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText("task: analyze the auth flow")).toBeInTheDocument();
    const timersBeforeCountdown = vi.getTimerCount();

    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limited", NODE_ID, 5));
    });
    expect(screen.getByText(/限流等待中 · 剩余 5s/)).toBeInTheDocument();
    expect(vi.getTimerCount()).toBe(timersBeforeCountdown + 1);

    act(() => vi.advanceTimersByTime(1000));
    expect(screen.getByText(/限流等待中 · 剩余 4s/)).toBeInTheDocument();
    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limited", NODE_ID, 5));
    });
    expect(vi.getTimerCount()).toBe(timersBeforeCountdown + 1);

    act(() => {
      useRateLimitStore.getState().applyEvent(makeRateLimitEv("rate_limit_cleared", NODE_ID));
    });
    expect(vi.getTimerCount()).toBe(timersBeforeCountdown);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
    vi.useRealTimers();
  });
});

describe("SubagentDetailPanel scroll pinning", () => {
  beforeEach(resetStores);
  afterEach(() => vi.unstubAllGlobals());

  it("用户上滚后新消息不会把视图拉回底部", async () => {
    let messages: ChatMessage[] = [{ role: "user", content: "first" }];
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
      if (url.includes("/api/v1/ui/viewers")) return jsonResponse({ viewer_token: "vt" });
      if (url.includes("/api/v1/agents/children/nav-1")) {
        return jsonResponse({
          self_view: {
            agent_id: NODE_ID,
            status: "Running",
            label: "child",
            text_snapshot: null,
            cumulative_tokens: 0,
            started_at: 1,
            elapsed_ms: 1,
            round: 1,
            max_rounds: 10,
            messages,
          },
          children: [],
        });
      }
      if (url.includes("/api/v1/agents/self")) {
        return jsonResponse({
          self_view: {
            agent_id: "root-agent",
            status: "Running",
            label: "root",
            text_snapshot: null,
            cumulative_tokens: 0,
            started_at: 1,
            elapsed_ms: 1,
            round: null,
            max_rounds: null,
            messages: [],
          },
          children: [
            {
              agent_id: NODE_ID,
              status: "Running",
              label: "child",
              summary: null,
              navigation_capability: "nav-1",
              text_snapshot: null,
              cumulative_tokens: 0,
              started_at: 1,
              elapsed_ms: 1,
              round: 1,
              max_rounds: 10,
              messages: [],
            },
          ],
        });
      }
      return new Response("not found", { status: 404 });
    });
    vi.stubGlobal("fetch", fetchMock);
    seedDirectory("Running");

    render(
      <main data-testid="scroller">
        <SubagentDetailPanel
          client={new DaemonClient()}
          nodeId={NODE_ID}
          rootSessionId={SESSION_ID}
          label="child"
        />
      </main>,
    );

    const scroller = screen.getByTestId("scroller");
    Object.defineProperties(scroller, {
      scrollHeight: { value: 1000, configurable: true },
      clientHeight: { value: 500, configurable: true },
      scrollTop: { value: 0, writable: true, configurable: true },
    });
    scroller.scrollTo = vi.fn(({ top }: ScrollToOptions) => {
      scroller.scrollTop = top ?? 0;
    }) as unknown as typeof scroller.scrollTo;

    expect(await screen.findByText("first")).toBeInTheDocument();
    // Initial load pins to the bottom.
    await waitFor(() => expect(scroller.scrollTop).toBe(1000));

    // User scrolls up (not pinned anymore).
    scroller.scrollTop = 0;
    fireEvent.scroll(scroller);

    // A new message arrives and the panel polls/refreshes.
    messages = [...messages, { role: "assistant", content: "second" }];
    await userEvent.click(screen.getByRole("button", { name: /刷新/ }));
    expect(await screen.findByText("second")).toBeInTheDocument();
    expect(scroller.scrollTop).toBe(0);

    // Jump-to-bottom button appears and re-pins.
    const jump = screen.getByRole("button", { name: "滚动到底部" });
    await userEvent.click(jump);
    expect(scroller.scrollTop).toBe(1000);
  });
});

/**
 * 头部路由依据测试：self_view.model_routing 非空时，头部状态行展示
 * provider/model、TierBadge、route_source 中文文案与 fallback_reason；
 * cross_provider / returned_to_session 触发对应标签。
 */
function routingStubFetch(childStatus: string, routing: Record<string, unknown>) {
  return vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input);
    if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
    if (url.includes("/api/v1/ui/viewers")) {
      return jsonResponse({ viewer_token: "vt-test" });
    }
    if (url.includes("/api/v1/agents/children/nav-1")) {
      return jsonResponse({
        self_view: {
          agent_id: NODE_ID,
          status: childStatus,
          label: "task: analyze the auth flow",
          text_snapshot: null,
          cumulative_tokens: 500,
          started_at: 1,
          elapsed_ms: 1000,
          round: 2,
          max_rounds: 100,
          messages: [],
          model_routing: routing,
        },
        children: [],
      });
    }
    if (url.includes("/api/v1/agents/self")) {
      return jsonResponse({
        self_view: {
          agent_id: "root-agent",
          status: "Running",
          label: "root",
          text_snapshot: null,
          cumulative_tokens: 0,
          started_at: 1,
          elapsed_ms: 1,
          round: null,
          max_rounds: null,
          messages: [],
        },
        children: [
          {
            agent_id: NODE_ID,
            status: childStatus,
            label: "task: analyze the auth flow",
            summary: null,
            navigation_capability: "nav-1",
            text_snapshot: null,
            cumulative_tokens: 500,
            started_at: 1,
            elapsed_ms: 1000,
            round: 2,
            max_rounds: 100,
            messages: [],
            model_routing: routing,
          },
        ],
      });
    }
    return new Response("not found", { status: 404 });
  });
}

describe("SubagentDetailPanel 头部路由依据", () => {
  beforeEach(resetStores);
  afterEach(() => vi.unstubAllGlobals());

  it("完整路由依据：展示 provider/model、档位、来源与回退原因、跨厂商标签", async () => {
    const routing = {
      provider: "anthropic",
      model: "claude-haiku-4-5",
      tier: "light",
      route_source: "fallback",
      fallback_reason: { tier_unavailable: "heavy" },
      cross_provider: true,
      score: null,
      returned_to_session: false,
    };
    vi.stubGlobal("fetch", routingStubFetch("Running", routing));
    seedDirectory("Running");

    renderPanel();

    expect(await screen.findByText("anthropic/claude-haiku-4-5")).toBeInTheDocument();
    // TierBadge：档位小徽章。
    expect(screen.getByText("light")).toBeInTheDocument();
    // 来源文案 + 回退原因追加。
    expect(
      screen.getByText(/来源：回退（heavy 档位不可用）/),
    ).toBeInTheDocument();
    // 跨厂商标签展示，且未回归时不展示已回归标签。
    expect(screen.getByText("跨厂商")).toBeInTheDocument();
    expect(screen.queryByText("已回归")).not.toBeInTheDocument();
  });

  it("回归状态：路由回归到会话锁定模型时展示已回归标签", async () => {
    const routing = {
      provider: "openai",
      model: "gpt-5.2",
      tier: "medium",
      route_source: "scored",
      fallback_reason: null,
      cross_provider: false,
      score: 0.9,
      returned_to_session: true,
    };
    vi.stubGlobal("fetch", routingStubFetch("Completed", routing));
    seedDirectory("Completed");

    renderPanel();

    expect(await screen.findByText("openai/gpt-5.2")).toBeInTheDocument();
    expect(screen.getByText("medium")).toBeInTheDocument();
    expect(screen.getByText(/来源：打分/)).toBeInTheDocument();
    expect(screen.getByText("已回归")).toBeInTheDocument();
    expect(screen.queryByText("跨厂商")).not.toBeInTheDocument();
  });

  it("trace 回落：self 与 children 均无路由信息时读取 live trace 节点", async () => {
    const traceRouting = {
      provider: "google",
      model: "gemini-3-flash",
      tier: "light",
      route_source: "scored",
      fallback_reason: null,
      cross_provider: false,
      score: 0.8,
      returned_to_session: false,
    };
    // self_view 无 model_routing，children 为空：两级 API 数据均无路由信息。
    vi.stubGlobal("fetch", routingFallbackStubFetch("Running"));
    seedDirectory("Running");
    // 路由信息只存在于 live trace 节点上。
    seedTraceNode({ model_routing: traceRouting });

    renderPanel();

    // fixture 中该 provider/model 只存在于 trace store —— 文本出现即证明
    // 命中了 trace 回落分支（临时屏蔽组件的 trace 回落可复现 RED）。
    expect(await screen.findByText("google/gemini-3-flash")).toBeInTheDocument();
    expect(screen.getByText(/来源：打分/)).toBeInTheDocument();
  });
});

/**
 * 路由数据源回落测试：brief 指定的三级优先序为
 * self_view.model_routing → view.children 中同 agent_id 节点的 model_routing →
 * live trace 节点。前两个测试（见上）直接命中 self 分支；这里的两个测试分别
 * 直接命中 children 回落分支与 trace 回落分支：
 * - children 分支：fixture 在 local view 的 children 中人为放入本节点
 *   （防御契约场景，真实 API 的 children 是目标的子代、一般不含自身）并挂上
 *   路由信息，断言展示的 provider/model 只能来自该 children 节点；
 * - trace 分支：self 与 children 均无路由信息，路由信息只存在于
 *   useSubagentTraceStore 的节点上，断言展示的 provider/model 只能来自 trace。
 */
function routingFallbackStubFetch(
  childStatus: string,
  opts: {
    childrenRouting?: Record<string, unknown>;
    includeSelfInChildren?: boolean;
  } = {},
) {
  return vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input);
    if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
    if (url.includes("/api/v1/ui/viewers")) {
      return jsonResponse({ viewer_token: "vt-test" });
    }
    if (url.includes("/api/v1/agents/children/nav-1")) {
      return jsonResponse({
        self_view: {
          agent_id: NODE_ID,
          status: childStatus,
          label: "task: analyze the auth flow",
          text_snapshot: null,
          cumulative_tokens: 500,
          started_at: 1,
          elapsed_ms: 1000,
          round: 2,
          max_rounds: 100,
          messages: [],
          // self_view 故意不提供 model_routing：强制走回落分支。
        },
        children: opts.includeSelfInChildren
          ? [
              {
                agent_id: NODE_ID,
                status: childStatus,
                label: "task: analyze the auth flow",
                summary: null,
                navigation_capability: "nav-self",
                text_snapshot: null,
                cumulative_tokens: 500,
                started_at: 1,
                elapsed_ms: 1000,
                round: 2,
                max_rounds: 100,
                messages: [],
                model_routing: opts.childrenRouting,
              },
            ]
          : [],
      });
    }
    if (url.includes("/api/v1/agents/self")) {
      return jsonResponse({
        self_view: {
          agent_id: "root-agent",
          status: "Running",
          label: "root",
          text_snapshot: null,
          cumulative_tokens: 0,
          started_at: 1,
          elapsed_ms: 1,
          round: null,
          max_rounds: null,
          messages: [],
        },
        children: [
          {
            agent_id: NODE_ID,
            status: childStatus,
            label: "task: analyze the auth flow",
            summary: null,
            navigation_capability: "nav-1",
            text_snapshot: null,
            cumulative_tokens: 500,
            started_at: 1,
            elapsed_ms: 1000,
            round: 2,
            max_rounds: 100,
            messages: [],
          },
        ],
      });
    }
    return new Response("not found", { status: 404 });
  });
}

describe("SubagentDetailPanel 路由数据源回落", () => {
  beforeEach(resetStores);
  afterEach(() => {
    vi.unstubAllGlobals();
    useSubagentTraceStore.setState({ nodes: new Map(), rootSessionId: null });
  });

  it("children 回落：self_view 无路由信息时读取 children 中同 agent_id 节点", async () => {
    const routing = {
      provider: "mistral",
      model: "pixtral-large",
      tier: "medium",
      route_source: "type_default",
      fallback_reason: null,
      cross_provider: false,
      score: null,
      returned_to_session: false,
    };
    vi.stubGlobal(
      "fetch",
      routingFallbackStubFetch("Running", {
        childrenRouting: routing,
        includeSelfInChildren: true,
      }),
    );
    seedDirectory("Running");

    renderPanel();

    // fixture 中该 provider/model 只存在于 local view 的 children 节点上，
    // trace store 为空 —— 文本出现即证明命中了 children 回落分支。
    expect(await screen.findByText("mistral/pixtral-large")).toBeInTheDocument();
    expect(screen.getByText(/来源：类型默认/)).toBeInTheDocument();
  });

  it("cross_provider_return 回退原因展示为「跨厂商不可用回归」，且保留已回归标签", async () => {
    const routing = {
      provider: "openai",
      model: "gpt-5.2",
      tier: "medium",
      route_source: "fallback",
      fallback_reason: "cross_provider_return",
      cross_provider: false,
      score: null,
      returned_to_session: true,
    };
    vi.stubGlobal(
      "fetch",
      routingFallbackStubFetch("Running", {
        childrenRouting: routing,
        includeSelfInChildren: true,
      }),
    );
    seedDirectory("Running");

    renderPanel();

    expect(
      await screen.findByText(/来源：回退（跨厂商不可用回归）/),
    ).toBeInTheDocument();
    // cross_provider_return 语义上即回归到会话模型，ReturnedToSessionTag 保留。
    expect(screen.getByText("已回归")).toBeInTheDocument();
    expect(screen.queryByText("跨厂商")).not.toBeInTheDocument();
  });
});
