import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { RightRail } from "./RightRail";
import { useUiStore } from "../../state/uiStore";
import { useSessionManager } from "../../state/sessionManager";
import type { DaemonClient } from "../../api/client";
import type { WorkGraphResponse } from "../../api/types";

const WORKGRAPH_RESPONSE: WorkGraphResponse = {
  sessions: [
    {
      session_id: "session-viz",
      graph_depth: 0,
      plan: {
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
        revision: 1,
      },
      nodes: [],
      units: [],
      audit_summary: {
        profiles_resolved: 0,
        anchors_completed: 0,
        compile_failures: 0,
        test_failures: 0,
        verify_failures: 0,
        root_cause_routes: 0,
        implement_routes: 0,
        completed_routes: 0,
        escalated_routes: 0,
        plan_adaptations: 0,
        decompositions: 0,
      },
      recent_events: [],
    },
  ],
};

const fakeClient = {
  listSkills: vi.fn().mockResolvedValue([]),
  getTodos: vi.fn().mockResolvedValue({ items: [], has_open_items: false, display: "" }),
  listTasks: vi.fn().mockResolvedValue({ tasks: [] }),
  getWorkGraph: vi.fn().mockResolvedValue({ sessions: [] }),
} as unknown as DaemonClient;

describe("RightRail", () => {
  beforeEach(() => {
    useUiStore.setState({ rightPanel: null });
    // Tests below mutate the active session (e.g. "session-viz"); reset so
    // the leak can't affect other suites sharing this worker.
    useSessionManager.setState({ entries: {}, order: [], activeId: null });
  });

  it("renders only the activity bar when no panel is open", () => {
    render(<RightRail client={fakeClient} />);
    expect(screen.getByTitle("Skills")).toBeInTheDocument();
    expect(screen.queryByTestId("right-panel-host")).not.toBeInTheDocument();
  });

  it("opens the skills panel via its activity icon", async () => {
    render(<RightRail client={fakeClient} />);
    await userEvent.click(screen.getByTitle("Skills"));
    expect(useUiStore.getState().rightPanel).toBe("skills");
    expect(screen.getByTestId("right-panel-host")).toBeInTheDocument();
  });

  it("renders WorkGraphOverview when the workgraph panel opens", async () => {
    const client = {
      ...fakeClient,
      getWorkGraph: vi.fn().mockResolvedValue(WORKGRAPH_RESPONSE),
    } as unknown as DaemonClient;
    useSessionManager.setState({ activeId: "session-viz" });
    useUiStore.setState({ rightPanel: "workgraph" });
    render(<RightRail client={client} />);
    expect(await screen.findByLabelText("Expand work graph")).toBeInTheDocument();
  });
});
