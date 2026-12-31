import { fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { SessionTabBar } from "./SessionTabBar";
import { useSessionManager } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";
import { DaemonClient } from "../../api/client";
import { openDaemonSession } from "../../features/sessions/openSession";

function seed() {
  const mgr = useSessionManager.getState();
  const a = mgr.createLocalSession("Alpha");
  const b = mgr.createLocalSession("Beta");
  useSessionManager.getState().setActive(a);
  // Mirror what startUiSync does in the real app: activating a session also
  // sets the unified active tab.
  useUiStore.setState({ openTabs: [a, b], activeTabId: a, subagentTabs: {} });
  return { a, b };
}

describe("SessionTabBar", () => {
  beforeEach(() => {
    useSessionManager.setState({ entries: {}, order: [], activeId: null });
    useUiStore.setState({ openTabs: [], activeTabId: null, subagentTabs: {}, previewTabs: {} });
  });

  it("renders a tab per open session, marks the active one", () => {
    seed();
    render(<SessionTabBar />);
    expect(screen.getByText("Alpha")).toBeInTheDocument();
    expect(screen.getByText("Beta")).toBeInTheDocument();
    expect(screen.getByText("Alpha").closest("[data-active]")).toHaveAttribute(
      "data-active",
      "true",
    );
  });

  it("clicking a tab activates its session", async () => {
    const { b } = seed();
    render(<SessionTabBar />);
    await userEvent.click(screen.getByText("Beta"));
    expect(useSessionManager.getState().activeId).toBe(b);
  });

  it("closing the active tab activates its neighbor", async () => {
    const { a, b } = seed();
    render(<SessionTabBar />);
    const tab = screen.getByText("Alpha").closest("[data-active]")!;
    await userEvent.click(tab.querySelector("[data-close]") as HTMLElement);
    expect(useUiStore.getState().openTabs).toEqual([b]);
    expect(useSessionManager.getState().activeId).toBe(b);
    expect(a).not.toBe(useSessionManager.getState().activeId);
  });

  it("workgraph tab renders icon+label and activates without touching session manager", () => {
    useUiStore.setState({ openTabs: ["workgraph:s1"], activeTabId: null });
    render(<SessionTabBar />);
    expect(screen.getByText("Work Graph")).toBeTruthy();
    fireEvent.click(screen.getByText("Work Graph"));
    expect(useUiStore.getState().activeTabId).toBe("workgraph:s1");
    expect(useSessionManager.getState().activeId).toBeNull(); // 不动活跃会话
  });

  it("shows an automation name and triggered time in the real session title area", async () => {
    vi.spyOn(DaemonClient.prototype, "getUsageSummary").mockResolvedValue({ groups: [] } as never);
    await openDaemonSession(
      new DaemonClient(),
      {
        id: "automation-session",
        name: "Scheduled standup",
        status: "Active",
        created_at: "2026-12-29T09:00:00Z",
        updated_at: "2026-12-29T09:01:00Z",
        message_count: 0,
      },
      {
        full: {
          id: "automation-session",
          name: "Scheduled standup",
          created_at: "2026-12-29T09:00:00Z",
          updated_at: "2026-12-29T09:01:00Z",
          messages: [],
          ui_messages: [],
          metadata: {
            origin: "automation",
            automation_name: "standup",
            triggered_at: "2026-12-29T09:00:00Z",
          },
        },
      },
    );
    useUiStore.setState({
      openTabs: ["automation-session"],
      activeTabId: "automation-session",
    });

    render(<SessionTabBar />);

    const origin = screen.getByLabelText("Automation standup session origin");
    expect(origin).toHaveTextContent("Automation · standup");
    expect(origin).toHaveTextContent("12/29 09:00");
    expect(screen.getByText("Scheduled standup")).toBeInTheDocument();
    expect(origin).not.toHaveAttribute("title");
  });

  it("does not add an origin badge to an ordinary session tab", () => {
    seed();
    render(<SessionTabBar />);
    expect(screen.queryByLabelText(/session origin/)).not.toBeInTheDocument();
  });
});
