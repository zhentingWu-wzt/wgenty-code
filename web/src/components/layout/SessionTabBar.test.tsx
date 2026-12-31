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

/** tailwind spacing unit in px (h-9 = 36px, h-12 = 48px …). */
const SPACING = 4;

/** The px value of a fixed-size utility class such as `h-9`, or null. */
function classPx(el: HTMLElement, prefix: string): number | null {
  for (const cls of el.className.split(/\s+/)) {
    if (!cls.startsWith(prefix)) continue;
    const value = Number(cls.slice(prefix.length));
    if (cls.length > prefix.length && Number.isFinite(value)) return value * SPACING;
  }
  return null;
}

async function renderAutomationTab() {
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
  const tab = origin.closest("[data-active]") as HTMLElement;
  return {
    origin,
    tab,
    strip: tab.parentElement as HTMLElement,
    bar: tab.parentElement!.parentElement as HTMLElement,
  };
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

  it("grows the tab bar around a two-line origin tab instead of clipping it", async () => {
    const { tab, bar, strip, origin } = await renderAutomationTab();

    // `overflow-x-auto` clips the vertical axis too, so a fixed-height bar
    // (`h-9` = 36px) cuts off the taller origin row underneath the name.
    expect(classPx(bar, "h-")).toBeNull();
    expect(classPx(bar, "min-h-")).toBeGreaterThanOrEqual(9 * SPACING);
    // The strip must not cap growth either.
    expect(classPx(strip, "h-")).toBeNull();
    expect(classPx(strip, "max-h-")).toBeNull();
    // The origin tab keeps a min-height (never a fixed h-12 taller than the bar).
    expect(classPx(tab, "h-")).toBeNull();
    expect(classPx(tab, "min-h-")).toBeGreaterThanOrEqual(12 * SPACING);
    // A 360px viewport still fits the name plus the triggered time.
    expect(classPx(tab, "max-w-")).toBeGreaterThanOrEqual(320);
    // …and both lines stay real, directly clickable DOM text (no tooltip-only).
    expect(tab).toContainElement(origin);
    const time = origin.querySelector("time");
    expect(time).not.toBeNull();
    expect(origin).not.toHaveAttribute("title");
    fireEvent.click(time as HTMLElement);
    expect(useSessionManager.getState().activeId).toBe("automation-session");
  });
});
