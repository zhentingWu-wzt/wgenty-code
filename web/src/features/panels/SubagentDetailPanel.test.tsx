/**
 * SubagentDetailPanel 重试按钮测试：失败态子代理显示"重试"按钮，点击后调用
 * POST /sessions/:id/subagents/:nodeId/retry 并展示结果提示；非失败态不显示。
 */
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { DaemonClient } from "../../api/client";
import { useSubagentDirectoryStore } from "../../state/subagentDirectoryStore";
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
  afterEach(() => vi.unstubAllGlobals());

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
      expect(
        screen.getByText(/已带上之前尝试的进度上下文/),
      ).toBeInTheDocument();
    });
    expect(postCalls).toHaveLength(1);
    expect(postCalls[0].url).toContain(
      `/api/v1/sessions/${SESSION_ID}/subagents/${NODE_ID}/retry`,
    );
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

    // 折叠态：只显示末尾 6 行（L4..L9），早前行与"展开完整流"按钮可见。
    // 注：RTL 传给函数匹配器的 content 已被默认 normalizer 折叠空白
    // （\n -> 空格），而 el.textContent 保留原始换行，两侧需分别对齐。
    await screen.findByText("Running");
    expect(screen.getByText(/展开完整流/)).toBeInTheDocument();
    const collapsedCard = screen.getByText(
      (_content, el) =>
        el?.tagName === "PRE" &&
        (el.textContent ?? "").replace(/\s+/g, " ") === "L4 L5 L6 L7 L8 L9 …",
    );
    expect(collapsedCard).toBeInTheDocument();
    expect(screen.queryByText("L1")).not.toBeInTheDocument();

    // 展开后全量可见，按钮变为"收起"。
    await userEvent.click(screen.getByRole("button", { name: "展开完整流" }));
    expect(
      screen.getByText(
        (_content, el) =>
          el?.tagName === "PRE" &&
          (el.textContent ?? "").replace(/\s+/g, " ") === "L1 L2 L3 L4 L5 L6 L7 L8 L9",
      ),
    ).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "收起" })).toBeInTheDocument();
  });

  it("收起后回到折叠态（末尾 6 行）", async () => {
    vi.stubGlobal("fetch", stubFetch("Running", []));
    seedTraceNode();
    renderPanel();

    await screen.findByText("Running");
    await userEvent.click(screen.getByRole("button", { name: "展开完整流" }));
    await userEvent.click(screen.getByRole("button", { name: "收起" }));

    expect(screen.getByText(/展开完整流/)).toBeInTheDocument();
    expect(screen.queryByText("L1")).not.toBeInTheDocument();
  });

  it("终态节点只显示 resultText（权威收口），不显示 live 流", async () => {
    vi.stubGlobal("fetch", stubFetch("Completed", []));
    seedTraceNode({ status: "completed", liveText: "", resultText: "final result" });
    renderPanel();

    await screen.findByText("Completed");
    expect(screen.getByText("final result")).toBeInTheDocument();
    expect(screen.queryByText(/展开完整流/)).not.toBeInTheDocument();
    expect(screen.queryByText("L1")).not.toBeInTheDocument();
  });

  it("短 liveText（≤6 行）不出现折叠按钮", async () => {
    vi.stubGlobal("fetch", stubFetch("Running", []));
    seedTraceNode({ liveText: "S1\nS2" });
    renderPanel();

    await screen.findByText("Running");
    expect(
      screen.getByText(
        (_content, el) =>
          el?.tagName === "PRE" &&
          (el.textContent ?? "").replace(/\s+/g, " ") === "S1 S2",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText(/展开完整流/)).not.toBeInTheDocument();
  });
});
