/**
 * SubagentTreePanel 集成测试：用 daemon 真实返回的 directory payload
 * （2026-09-18 从运行中的 daemon 抓取）驱动 useSubagentDirectory 轮询 →
 * subagentDirectoryStore → 面板渲染的完整链路，验证面板能显示子代理。
 */
import { render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DaemonClient } from "../../api/client";
import type { AgentDirectoryResponse } from "../../api/types";
import { useSessionManager } from "../../state/sessionManager";
import { useSubagentDirectoryStore } from "../../state/subagentDirectoryStore";
import { useSubagentTraceStore } from "../../state/subagentTraceStore";
import { useSubagentDirectory } from "../../hooks/useSubagentDirectory";
import { SubagentTreePanel } from "./SubagentTreePanel";

/** 运行中 daemon 的真实响应（root + 1 个 completed child）。 */
const REAL_DIRECTORY = {
  session_id: "740a99dc-9eaa-4f3f-9d93-d0d8087ba9bc",
  root: {
    agent_id: "86738eaa-f44c-49dd-86bf-e24c67745a3b",
    status: "Pending",
    label: "",
    summary: null,
    cumulative_tokens: 0,
    started_at: 0,
    elapsed_ms: 0,
    round: null,
    max_rounds: null,
    depth: 0,
    children: [
      {
        agent_id: "75a701a4-84ad-4dc3-9eb9-f3b8156e7b0b",
        status: "Completed",
        label: "测试subagent功能",
        summary: "连通性测试完成",
        cumulative_tokens: 17252,
        started_at: 1789696339936,
        elapsed_ms: 23729,
        round: 2,
        max_rounds: 100,
        depth: 1,
        children: [],
      },
    ],
  },
};

function stubFetch() {
  return vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input);
    if (url.includes("/api/v1/ui/viewers"))
      return new Response(JSON.stringify({ viewer_token: "vt-test" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    if (url.includes("/api/v1/agents/directory"))
      return new Response(JSON.stringify(REAL_DIRECTORY), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
    return new Response("not found", { status: 404 });
  });
}

function reset() {
  useSessionManager.setState({
    entries: {},
    order: [],
    activeId: null,
    connection: "unknown",
  });
}

function Harness({ client }: { client: DaemonClient }) {
  useSubagentDirectory(client);
  return <SubagentTreePanel />;
}

describe("SubagentTreePanel (real daemon payload)", () => {
  beforeEach(reset);
  afterEach(() => vi.unstubAllGlobals());

  it("已绑定 daemon 的会话：轮询目录后面板显示子代理节点", async () => {
    vi.stubGlobal("fetch", stubFetch());
    const m = useSessionManager.getState();
    m.createLocalSession("subagent能正常工作吗", {
      id: "740a99dc-9eaa-4f3f-9d93-d0d8087ba9bc",
      daemonId: "740a99dc-9eaa-4f3f-9d93-d0d8087ba9bc",
    });

    render(<Harness client={new DaemonClient()} />);

    // 轮询落地后子代理标签出现（而非"暂无子代理"空态）。
    expect(await screen.findByText("测试subagent功能")).toBeInTheDocument();
    expect(screen.getByText("Completed")).toBeInTheDocument();
    expect(screen.queryByText(/本会话暂无子代理/)).not.toBeInTheDocument();
  });

  it("目录为空（root 无 children）时显示空态而非加载中", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url.includes("/api/v1/ui/viewers"))
          return new Response(JSON.stringify({ viewer_token: "vt-test" }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        if (url.includes("/api/v1/agents/directory"))
          return new Response(
            JSON.stringify({
              session_id: "s-empty",
              root: { ...REAL_DIRECTORY.root, children: [] },
            }),
            { status: 200, headers: { "content-type": "application/json" } },
          );
        if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
        return new Response("not found", { status: 404 });
      }),
    );
    const m = useSessionManager.getState();
    m.createLocalSession("empty session", { id: "s-empty", daemonId: "s-empty" });

    render(<Harness client={new DaemonClient()} />);

    expect(await screen.findByText(/本会话暂无子代理/)).toBeInTheDocument();
    expect(screen.queryByText(/加载中/)).not.toBeInTheDocument();
  });

  it("daemon 重启后旧 viewer token 失效：404 触发重建 viewer 并恢复轮询", async () => {
    // 旧行为：viewer token 只创建一次、永不刷新，daemon 重启后所有 scoped
    // 请求永久 404，面板卡在"加载中"。新行为：404 → 重建 viewer → 重试。
    let viewerCalls = 0;
    let directoryCalls = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url.includes("/api/v1/ui/viewers")) {
          viewerCalls += 1;
          return new Response(JSON.stringify({ viewer_token: `vt-${viewerCalls}` }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        if (url.includes("/api/v1/agents/directory")) {
          directoryCalls += 1;
          const token = new Headers(init?.headers).get("x-wgenty-viewer-token");
          if (token === "vt-1") return new Response("stale viewer", { status: 404 });
          return new Response(JSON.stringify(REAL_DIRECTORY), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        if (url.includes("/__daemon-info")) return new Response("nf", { status: 404 });
        return new Response("not found", { status: 404 });
      }),
    );
    const m = useSessionManager.getState();
    m.createLocalSession("subagent能正常工作吗", {
      id: "740a99dc-9eaa-4f3f-9d93-d0d8087ba9bc",
      daemonId: "740a99dc-9eaa-4f3f-9d93-d0d8087ba9bc",
    });

    render(<Harness client={new DaemonClient()} />);

    // 第一次目录请求 404（旧 token），自动重建 viewer 重试后面板恢复。
    expect(await screen.findByText("测试subagent功能")).toBeInTheDocument();
    expect(viewerCalls).toBe(2);
    expect(directoryCalls).toBeGreaterThanOrEqual(2);
  });
});

// ── Task 5.3: 行内档位徽章与模型 ─────────────────────────────────────────────

const ROUTED_DIRECTORY: AgentDirectoryResponse = {
  session_id: "s-routing",
  root: {
    agent_id: "root-a",
    status: "Running",
    label: "根代理",
    summary: null,
    cumulative_tokens: 0,
    started_at: 0,
    elapsed_ms: 0,
    round: null,
    max_rounds: null,
    depth: 0,
    children: [
      {
        agent_id: "routed-a",
        status: "Completed",
        label: "带路由的子代理",
        summary: null,
        cumulative_tokens: 0,
        started_at: 100,
        elapsed_ms: 50,
        round: null,
        max_rounds: null,
        depth: 1,
        children: [],
        model_routing: {
          provider: "anthropic",
          model: "claude-sonnet-4-5",
          tier: "medium",
          route_source: "explicit",
          fallback_reason: null,
          cross_provider: false,
          score: null,
          returned_to_session: false,
        },
      },
      {
        agent_id: "routed-b",
        status: "Completed",
        label: "trace回落的子代理",
        summary: null,
        cumulative_tokens: 0,
        started_at: 200,
        elapsed_ms: 60,
        round: null,
        max_rounds: null,
        depth: 1,
        children: [],
        model_routing: null,
      },
      {
        agent_id: "routed-c",
        status: "Completed",
        label: "无路由的子代理",
        summary: null,
        cumulative_tokens: 0,
        started_at: 300,
        elapsed_ms: 70,
        round: null,
        max_rounds: null,
        depth: 1,
        children: [],
        model_routing: null,
      },
      {
        agent_id: "routed-d",
        status: "Completed",
        label: "跨厂商的子代理",
        summary: null,
        cumulative_tokens: 0,
        started_at: 400,
        elapsed_ms: 80,
        round: null,
        max_rounds: null,
        depth: 1,
        children: [],
        model_routing: {
          provider: "openai",
          model: "gpt-5.1-codex",
          tier: "heavy",
          route_source: "scored",
          fallback_reason: null,
          cross_provider: true,
          score: 0.9,
          returned_to_session: false,
        },
      },
    ],
  },
};

function seedRoutingTree() {
  useSessionManager.setState({
    entries: {
      "s-routing": {
        id: "s-routing",
        daemonId: "s-routing",
        name: "routing session",
        status: "idle",
      },
    } as never,
    order: ["s-routing"],
    activeId: "s-routing",
  });
  useSubagentTraceStore.setState({ nodes: new Map(), rootSessionId: null });
  useSubagentDirectoryStore.setState({
    bySession: {
      "s-routing": {
        tree: ROUTED_DIRECTORY.root,
        fetchedAt: Date.now(),
        stale: false,
      },
    },
  });
}

describe("SubagentTreePanel (Task 5.3 行内档位徽章)", () => {
  beforeEach(reset);
  afterEach(() => vi.unstubAllGlobals());

  it("有路由信息：行内显示档位徽章与模型，directory 缺省时回落 traceNodes", () => {
    seedRoutingTree();
    useSubagentTraceStore.setState({
      nodes: new Map([
        [
          "routed-b",
          {
            nodeId: "routed-b",
            parentId: "root-a",
            sessionId: "s-routing",
            label: "trace回落的子代理",
            status: "Completed",
            round: null,
            currentTool: null,
            liveText: "",
            liveReasoning: "",
            resultText: null,
            elapsedMs: 0,
            cumulativeTokens: 0,
            lastUpdated: 0,
            model_routing: {
              provider: "google",
              model: "gemini-3-pro",
              tier: "light",
              route_source: "type_default",
              fallback_reason: null,
              cross_provider: false,
              score: null,
              returned_to_session: false,
            },
          },
        ],
      ]),
    });

    render(<SubagentTreePanel />);

    // directory entry 自带路由：档位 + 模型行内展示（TierBadge 用 CSS
    // uppercase 视觉大写，textContent 保留原始小写）。
    const rowA = screen.getByText("带路由的子代理").closest("li")!;
    expect(rowA.textContent).toContain("medium");
    expect(rowA.textContent).toContain("claude-sonnet-4-5");

    // directory 无路由 → 回落 traceNodes 同 agent_id。
    const rowB = screen.getByText("trace回落的子代理").closest("li")!;
    expect(rowB.textContent).toContain("light");
    expect(rowB.textContent).toContain("gemini-3-pro");
  });

  it("无路由信息：不显示档位徽章与模型", () => {
    seedRoutingTree();
    render(<SubagentTreePanel />);

    const rowC = screen.getByText("无路由的子代理").closest("li")!;
    // 无路由时该行不应出现任何档位/模型。
    expect(rowC.textContent).not.toMatch(/light|medium|heavy/);
    expect(rowC.textContent).not.toContain("claude-sonnet-4-5");
    expect(rowC.textContent).not.toContain("gemini-3-pro");
    expect(rowC.textContent).not.toContain("gpt-5.1-codex");
    expect(rowC.querySelector(".hidden.xl\\:inline")).toBeNull();
  });

  it("跨厂商路由：显示跨厂商警示标签", () => {
    seedRoutingTree();
    render(<SubagentTreePanel />);

    const rowD = screen.getByText("跨厂商的子代理").closest("li")!;
    expect(
      rowD.querySelector('[aria-label*="跨厂商"]'),
    ).not.toBeNull();
    // 非跨厂商节点不显示警示。
    const rowA = screen.getByText("带路由的子代理").closest("li")!;
    expect(rowA.querySelector('[aria-label*="跨厂商"]')).toBeNull();
  });
});
