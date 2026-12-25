import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  PlanGraph,
  WorkGraphDetail,
  WorkGraphOverview,
} from "./WorkGraphPanel";
import { assignLayers } from "./workGraphLayout";
import type { DaemonClient } from "../../api/client";
import type { WorkGraphResponse } from "../../api/types";
import { useSessionManager } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";

const plan = {
  template_id: "impl+test+risk-medium+spec-1",
  nodes: [
    { id: "diagnose", role: "RootCause" },
    { id: "implement", role: "GeneralPurpose" },
    { id: "verify", role: "Verification" },
  ],
  edges: [
    { from: "diagnose", to: "implement" },
    { from: "implement", to: "verify" },
  ],
  phases: ["compile_anchor", "test_anchor", "verify_gate"],
  revision: 2,
};

const response: WorkGraphResponse = {
  sessions: [
    {
      session_id: "session-viz",
      graph_depth: 0,
      plan,
      nodes: [
        {
          id: "n1",
          goal: "implement the graph panel",
          status: "running",
          retry_count: 1,
          start_turn_id: "turn-0",
          created_at: "2026-09-18T00:00:00Z",
        },
      ],
      units: [
        {
          unit_id: "unit-0",
          goal: "child unit goal",
          plan,
          outcome: { passed: true, attempts_used: 2, summary: "ok" },
        },
      ],
      audit_summary: {
        profiles_resolved: 1,
        anchors_completed: 2,
        compile_failures: 0,
        test_failures: 1,
        verify_failures: 0,
        root_cause_routes: 1,
        implement_routes: 2,
        completed_routes: 0,
        escalated_routes: 0,
        plan_adaptations: 1,
        decompositions: 1,
      },
      recent_events: [
        {
          node_id: "n1",
          attempt: 1,
          kind: "profile_resolved",
          anchor: null,
          route: null,
          profile: "rust",
          commands: [],
          adapted: null,
          parent_node_id: null,
          timestamp: "2026-09-18T00:00:01Z",
        },
        {
          node_id: "n1",
          attempt: 1,
          kind: "anchor_completed",
          anchor: "test",
          route: null,
          profile: "rust",
          commands: [{ command: "cargo test", exit_code: 1, stderr: "" }],
          adapted: null,
          parent_node_id: null,
          timestamp: "2026-09-18T00:00:02Z",
        },
        {
          node_id: "n1",
          attempt: 1,
          kind: "adapted",
          anchor: null,
          route: null,
          profile: null,
          commands: [],
          adapted: {
            reason: { repeated_test_anchor_failure: { consecutive_failures: 2 } },
            revision_from: 1,
            revision_to: 2,
          },
          parent_node_id: null,
          timestamp: "2026-09-18T00:00:03Z",
        },
        {
          node_id: "n1",
          attempt: 2,
          kind: "route_selected",
          anchor: null,
          route: "implement",
          profile: null,
          commands: [],
          adapted: null,
          parent_node_id: null,
          timestamp: "2026-09-18T00:00:04Z",
        },
      ],
    },
  ],
};

function resetStores() {
  useSessionManager.setState({
    entries: {},
    order: [],
    activeId: null,
    connection: "unknown",
  });
  useUiStore.setState({ openTabs: [], activeTabId: null });
}

describe("WorkGraphOverview", () => {
  beforeEach(resetStores);
  afterEach(() => vi.clearAllMocks());

  it("renders compact vertical DAG + stage + expand", async () => {
    const client = {
      getWorkGraph: vi.fn().mockResolvedValue(response),
    } as unknown as DaemonClient;
    useSessionManager.getState().createLocalSession("S1");
    useSessionManager.setState({ activeId: "session-viz" });
    render(<WorkGraphOverview client={client} />);

    await screen.findByLabelText("Expand work graph");
    // compact 模式：role 文本隐藏
    expect(screen.queryByText("RootCause")).toBeNull();
    // stage 行（recent_events 末尾是 route_selected implement 时）
    expect(screen.getByText(/→/)).toBeTruthy();
  });

  it("expand click opens the workgraph tab for the active session", async () => {
    const client = {
      getWorkGraph: vi.fn().mockResolvedValue(response),
    } as unknown as DaemonClient;
    useSessionManager.getState().createLocalSession("S1");
    useSessionManager.setState({ activeId: "session-viz" });
    render(<WorkGraphOverview client={client} />);

    await userEvent.click(await screen.findByLabelText("Expand work graph"));
    expect(useUiStore.getState().openTabs).toContain("workgraph:session-viz");
    expect(useUiStore.getState().activeTabId).toBe("workgraph:session-viz");
  });

  it("expand click is a no-op without an active session", async () => {
    const client = {
      getWorkGraph: vi.fn().mockResolvedValue(response),
    } as unknown as DaemonClient;
    render(<WorkGraphOverview client={client} />);
    await screen.findByText(/No active Work-Graph/);
    expect(useUiStore.getState().openTabs).toEqual([]);
  });

  it("renders the empty state without snapshots", async () => {
    const emptyClient = {
      getWorkGraph: vi.fn().mockResolvedValue({ sessions: [] }),
    } as unknown as DaemonClient;
    render(<WorkGraphOverview client={emptyClient} />);
    expect(
      await screen.findByText(/No active Work-Graph/),
    ).toBeInTheDocument();
  });

  it("renders the error state when polling fails", async () => {
    const failingClient = {
      getWorkGraph: vi.fn().mockRejectedValue(new Error("daemon down")),
    } as unknown as DaemonClient;
    render(<WorkGraphOverview client={failingClient} />);
    expect(await screen.findByText("daemon down")).toBeInTheDocument();
  });
});

describe("WorkGraphDetail", () => {
  beforeEach(resetStores);
  afterEach(() => vi.clearAllMocks());

  it("renders full sections and locks to its sessionId", async () => {
    const client = {
      getWorkGraph: vi.fn().mockResolvedValue(response),
    } as unknown as DaemonClient;
    render(<WorkGraphDetail client={client} sessionId="session-viz" />);

    await screen.findByText("implement the graph panel"); // 节点链 goal
    expect(screen.getByText("child unit goal")).toBeTruthy(); // 分解单元
    expect(screen.getAllByText(/anchor/).length).toBeGreaterThan(0); // 审计流
    // full-size plan: role labels visible (non-compact)
    expect(screen.getByText("RootCause")).toBeTruthy();
    // plan signature + revision
    expect(screen.getByText("impl+test+risk-medium+spec-1")).toBeTruthy();
    // evolution audit tail shows newest route first
    expect(screen.getByText("→ implement")).toBeTruthy();
    expect(screen.getByText(/adapted rev 1→2/)).toBeTruthy();
  });

  it("shows the ended placeholder when the snapshot disappears", async () => {
    const client = {
      getWorkGraph: vi.fn().mockResolvedValue({ sessions: [] }),
    } as unknown as DaemonClient;
    render(<WorkGraphDetail client={client} sessionId="session-viz" />);
    expect(
      await screen.findByText("Work-Graph ended / no active runtime"),
    ).toBeInTheDocument();
  });

  it("renders the error state when polling fails", async () => {
    const failingClient = {
      getWorkGraph: vi.fn().mockRejectedValue(new Error("daemon down")),
    } as unknown as DaemonClient;
    render(<WorkGraphDetail client={failingClient} sessionId="session-viz" />);
    expect(await screen.findByText("daemon down")).toBeInTheDocument();
  });
});

describe("PlanGraph / assignLayers", () => {
  it("assignLayers is direction-agnostic and PlanGraph renders vertical layout", () => {
    const layers = assignLayers(
      [{ id: "a" }, { id: "b" }, { id: "c" }],
      [
        { from: "a", to: "b" },
        { from: "b", to: "c" },
      ],
    );
    expect(layers.get("a")).toBe(0);
    expect(layers.get("b")).toBe(1);
    expect(layers.get("c")).toBe(2);

    const { container } = render(
      <PlanGraph plan={plan} events={[]} layout="vertical" compact={false} />,
    );
    const svg = container.querySelector("svg");
    // 竖向：3 层 → 高度 > 宽度；横向则相反。
    expect(Number(svg!.getAttribute("height"))).toBeGreaterThan(
      Number(svg!.getAttribute("width")),
    );
  });
});
