import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useLayoutEffect, StrictMode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { DaemonClient } from "./api/client";
import type { GlobalEvent, SessionInfo, SessionResponse } from "./api/types";
import { useSessionManager } from "./state/sessionManager";
import { useUiStore } from "./state/uiStore";

const wsTest = vi.hoisted(() => ({
  globalHandlers: new Set<(ev: GlobalEvent) => void>(),
}));

vi.mock("./api/wsChannel", () => ({
  wsChannel: {
    connect: () => {},
    status: () => "idle" as const,
    subscribeTrace: () => () => {},
    subscribeGlobal: (handler: (ev: GlobalEvent) => void) => {
      wsTest.globalHandlers.add(handler);
      return () => wsTest.globalHandlers.delete(handler);
    },
    subscribeSession: () => ({ unsubscribe: () => {} }),
    onReconnected: () => () => {},
  },
}));

const SESSION_USAGE = {
  calls: 3,
  input_tokens: 120,
  uncached_input_tokens: 80,
  cache_read_tokens: 40,
  cache_write_tokens: 0,
  output_tokens: 30,
  total_tokens: 150,
  cost_usd: 0.25,
  unknown_cost_calls: 0,
};

function sessionInfo(id: string, overrides: Partial<SessionInfo> = {}): SessionInfo {
  return {
    id,
    name: id,
    status: "Active",
    created_at: "2026-12-29T09:00:00Z",
    updated_at: "2026-12-29T09:00:00Z",
    message_count: 0,
    ...overrides,
  };
}

function sessionResponse(id: string, overrides: Partial<SessionResponse> = {}): SessionResponse {
  return {
    id,
    name: id,
    created_at: "2026-12-29T09:00:00Z",
    updated_at: "2026-12-29T09:00:00Z",
    messages: [],
    ui_messages: [],
    ...overrides,
  };
}

function resetStores() {
  useSessionManager.setState({
    entries: {},
    order: [],
    activeId: null,
    connection: "unknown",
    contextWindow: null,
  });
  useUiStore.setState({
    openTabs: [],
    activeTabId: null,
    usagePageOpen: false,
    toolMetricsPageOpen: false,
    automationsPageOpen: false,
    subagentTabs: {},
    previewTabs: {},
    diffTabs: {},
  });
  wsTest.globalHandlers.clear();
  window.history.replaceState(null, "", `${window.location.pathname}${window.location.search}`);
}

describe("App welcome screen", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    resetStores();
    vi.spyOn(DaemonClient.prototype, "health").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "getConfig").mockResolvedValue({
      model: "global-model",
      api_base: "http://localhost",
      max_tokens: 1000,
      timeout: 60,
      streaming: true,
      context_window: 128000,
    });
    vi.spyOn(DaemonClient.prototype, "traceReplay").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "listPendingPermissions").mockRejectedValue(
      new Error("offline"),
    );
    vi.spyOn(DaemonClient.prototype, "listWorktrees").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "listSkills").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "listSessions").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "getUsageSummary").mockResolvedValue({
      totals: SESSION_USAGE,
      groups: [],
    });
  });

  it("shows the welcome screen after the last tab closes", async () => {
    render(<App />);
    // Bootstrap resolves (daemon offline) → welcome screen.
    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Session model:/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Permission mode:/ })).not.toBeInTheDocument();

    // Open a session from the welcome screen.
    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: /new session/i }));
    await waitFor(() => expect(useSessionManager.getState().activeId).not.toBeNull());
    // Welcome is replaced by the chat shell with session-scoped chips above Composer.
    expect(screen.queryByText("Wgenty Code", { selector: "h1" })).not.toBeInTheDocument();
    const modelChip = screen.getByRole("button", { name: "Session model: -" });
    const composer = screen.getByRole("textbox");
    expect(modelChip.compareDocumentPosition(composer)).toBe(Node.DOCUMENT_POSITION_FOLLOWING);
    expect(screen.getByRole("button", { name: "Permission mode: -" })).toBeInTheDocument();

    // Close the only tab → back to the welcome screen (no crash / blank).
    const closeBtn = await screen.findAllByRole("button", { name: /^Close /i });
    await user.click(closeBtn[0]);

    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();
    expect(useSessionManager.getState().activeId).toBeNull();
  });

  it("shows the welcome screen after the last tab closes (history restored)", async () => {
    // Regression: bootstrap's restore-success path returned early without
    // setting `booted`, so a later last-tab-close made App render null — a
    // full-screen blank (black in dark theme) instead of the welcome screen.
    vi.spyOn(DaemonClient.prototype, "listSessions").mockResolvedValue([
      {
        id: "d1",
        name: "restored",
        status: "Active",
        created_at: "2025-01-01T00:00:00Z",
        updated_at: "2025-01-01T00:00:00Z",
        message_count: 0,
      },
    ]);
    vi.spyOn(DaemonClient.prototype, "loadSession").mockResolvedValue({
      id: "d1",
      name: "restored",
      messages: [],
    } as never);

    const user = userEvent.setup();
    render(<App />);

    // Session restored + activated → chat shell (no welcome yet).
    await waitFor(() => expect(useSessionManager.getState().activeId).toBe("d1"));
    expect(screen.queryByText("Wgenty Code", { selector: "h1" })).not.toBeInTheDocument();
    // Restored sessions load their cumulative usage from the ledger.
    await waitFor(() =>
      expect(useSessionManager.getState().entries["d1"].store.getState().sessionUsage).toEqual(
        SESSION_USAGE,
      ),
    );

    // Close the only tab → welcome screen, not a blank app.
    const closeBtn = await screen.findAllByRole("button", { name: /^Close /i });
    await user.click(closeBtn[0]);

    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();
    expect(useSessionManager.getState().activeId).toBeNull();
  });

  it("restores the newest sessions per project, not just the global top 5", async () => {
    // Regression: bootstrap kept only the 5 globally-newest sessions, so an
    // active project could vanish from the left rail after a reload when
    // another project owned all 5 newest sessions.
    vi.spyOn(DaemonClient.prototype, "listProjects").mockRejectedValue(new Error("offline"));
    const mk = (id: string, project: string | null, at: string) => ({
      id,
      name: id,
      project_path: project,
      status: "Active",
      created_at: at,
      updated_at: at,
      message_count: 0,
    });
    vi.spyOn(DaemonClient.prototype, "listSessions").mockResolvedValue([
      mk("main-1", null, "2026-01-05T00:00:00Z"),
      mk("main-2", null, "2026-01-04T00:00:00Z"),
      mk("docs-1", "/repo/docs", "2026-01-03T00:00:00Z"),
      mk("main-3", null, "2026-01-02T00:00:00Z"),
      mk("main-4", null, "2026-01-01T00:00:00Z"),
      mk("docs-2", "/repo/docs", "2025-12-31T00:00:00Z"),
      mk("main-5", null, "2025-12-30T00:00:00Z"),
      mk("main-6", null, "2025-12-29T00:00:00Z"),
    ]);
    vi.spyOn(DaemonClient.prototype, "loadSession").mockImplementation(
      async (id: string) =>
        ({
          id,
          name: id,
          messages: [],
        }) as never,
    );

    render(<App />);

    // Per-project cap of 5: main keeps 5 of its 6, docs keeps both of its 2.
    await waitFor(() => {
      const entries = useSessionManager.getState().entries;
      expect(Object.keys(entries).sort()).toEqual(
        ["main-1", "main-2", "main-3", "main-4", "main-5", "docs-1", "docs-2"].sort(),
      );
    });
  });

  it("latches boot when a session appears before the bootstrap effect", async () => {
    const listSessions = vi
      .spyOn(DaemonClient.prototype, "listSessions")
      .mockImplementation(() => new Promise(() => {}));
    function SessionBeforeEffects() {
      useLayoutEffect(() => {
        useSessionManager
          .getState()
          .createLocalSession("interleaved", { id: "interleaved", daemonId: "interleaved" });
      }, []);
      return <App />;
    }
    render(<SessionBeforeEffects />);
    expect(listSessions).not.toHaveBeenCalled();

    const user = userEvent.setup();
    const closeBtn = await screen.findAllByRole("button", { name: /^Close /i });
    await user.click(closeBtn[0]);

    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();
  });

  it("does not steal a user's selection after deferred startup restoration", async () => {
    let resolveLoad!: (response: SessionResponse) => void;
    vi.spyOn(DaemonClient.prototype, "listSessions").mockResolvedValue([sessionInfo("d1")]);
    vi.spyOn(DaemonClient.prototype, "loadSession").mockImplementation(
      () =>
        new Promise<SessionResponse>((resolve) => {
          resolveLoad = resolve;
        }),
    );
    render(<App />);
    await waitFor(() => expect(DaemonClient.prototype.loadSession).toHaveBeenCalledWith("d1"));

    act(() => {
      useSessionManager.getState().createLocalSession("user selection", {
        id: "user-selection",
        daemonId: "user-selection",
      });
    });
    await act(async () => resolveLoad(sessionResponse("d1")));

    expect(useSessionManager.getState().entries).toHaveProperty("d1");
    expect(useSessionManager.getState().activeId).toBe("user-selection");
  });

  it("does not commit restored entries or writes after unmount", async () => {
    let resolveLoad!: (response: SessionResponse) => void;
    vi.spyOn(DaemonClient.prototype, "listSessions").mockResolvedValue([sessionInfo("late")]);
    vi.spyOn(DaemonClient.prototype, "loadSession").mockImplementation(
      () =>
        new Promise<SessionResponse>((resolve) => {
          resolveLoad = resolve;
        }),
    );
    const view = render(<App />);
    await waitFor(() => expect(DaemonClient.prototype.loadSession).toHaveBeenCalledWith("late"));
    view.unmount();
    await act(async () => resolveLoad(sessionResponse("late")));

    expect(useSessionManager.getState()).toMatchObject({ entries: {}, order: [], activeId: null });
    expect(useUiStore.getState().openTabs).toEqual([]);
  });

  it("routes model_changed broadcasts to the matching session entry", async () => {
    const m = useSessionManager.getState();
    const a = m.createLocalSession("a", { id: "daemon-a", daemonId: "daemon-a" });
    const b = m.createLocalSession("b", {
      id: "daemon-b",
      daemonId: "daemon-b",
      activate: false,
    });
    m.setSessionModel(a, { provider: "kimi", model: "k2", isOverride: false });
    m.setSessionModel(b, { provider: "kimi", model: "k2", isOverride: false });
    render(<App />);
    await waitFor(() => expect(wsTest.globalHandlers.size).toBeGreaterThan(0));

    act(() => {
      for (const handler of wsTest.globalHandlers) {
        handler({
          seq: 1,
          kind: "model_changed",
          data: { session_id: "daemon-a", provider: "zhipu", model_name: "glm-5.3" },
        });
      }
    });

    const entries = useSessionManager.getState().entries;
    expect(entries[a].model).toEqual({ provider: "zhipu", model: "glm-5.3", isOverride: true });
    expect(entries[b].model).toEqual({ provider: "kimi", model: "k2", isOverride: false });
  });

  it("deep-links automations and keeps global page navigation and back/forward in sync", async () => {
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({ automations: [] });
    window.location.hash = "#/automations";
    render(<App />);

    expect(
      await screen.findByRole("heading", { name: "Automations", level: 1 }),
    ).toBeInTheDocument();
    expect(
      await screen.findByText("No automations yet. Create one to schedule a prompt."),
    ).toBeInTheDocument();
    expect(useUiStore.getState()).toMatchObject({
      automationsPageOpen: true,
      usagePageOpen: false,
      toolMetricsPageOpen: false,
    });
    expect(screen.getByTitle("Automations")).toHaveAttribute("aria-pressed", "true");

    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "Back to chat" }));
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
    expect(window.location.hash).toBe("");
    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();

    await user.click(screen.getByTitle("Automations"));
    expect(window.location.hash).toBe("#/automations");
    await user.click(screen.getByTitle("Usage statistics"));
    expect(window.location.hash).toBe("#/usage");
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
    expect(await screen.findByRole("heading", { name: "Usage statistics" })).toBeInTheDocument();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();

    await user.click(screen.getByTitle("Automations"));
    expect(window.location.hash).toBe("#/automations");
    expect(useUiStore.getState().usagePageOpen).toBe(false);
    expect(
      await screen.findByText("No automations yet. Create one to schedule a prompt."),
    ).toBeInTheDocument();
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();

    act(() => {
      window.location.hash = "#/tool-metrics";
    });
    expect(
      await screen.findByRole("heading", { name: "Tool-call monitoring" }),
    ).toBeInTheDocument();
    expect(useUiStore.getState().automationsPageOpen).toBe(false);

    act(() => {
      window.location.hash = "#/automations";
    });
    expect(
      await screen.findByText("No automations yet. Create one to schedule a prompt."),
    ).toBeInTheDocument();
    act(() => {
      window.location.hash = "";
    });
    await waitFor(() => expect(useUiStore.getState().automationsPageOpen).toBe(false));
    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();
  });

  it("opens an automation run session and returns to chat without losing its origin", async () => {
    const automation = {
      id: "a1",
      name: "standup",
      when: { kind: "cron" as const, expr: "0 9 * * 1-5", tz: "Asia/Shanghai" },
      prompt: "Summarize the day",
      target: { kind: "repo" as const, project: "/repo/main", worktree: true },
      session_policy: "fresh" as const,
      report_to: "session" as const,
      permission_mode: "propose" as const,
      enabled: true,
      precheck: null,
      missed_run_grace_minutes: 0,
      last_run_at: "2026-12-29T09:00:00Z",
      created_at: "2026-12-01T00:00:00Z",
      updated_at: "2026-12-01T00:00:00Z",
      created_by: "user",
      last_session_id: null,
    };
    const run = {
      run_id: "run-1",
      automation_id: "a1",
      scheduled_for: "2026-12-29T09:00:00Z",
      started_at: "2026-12-29T09:00:01Z",
      finished_at: "2026-12-29T09:00:02Z",
      status: "failed" as const,
      session_id: "automation-session",
      worktree_path: "/repo/main/.worktrees/automation",
      flags: [],
      note: null,
    };
    const saved = {
      id: "automation-session",
      name: "Scheduled standup",
      project_path: "/repo/main",
      worktree: { path: "/repo/main/.worktrees/automation", branch: "automation/a1" },
      created_at: "2026-12-29T09:00:00Z",
      updated_at: "2026-12-29T09:01:00Z",
      message_count: 1,
      status: "Active",
    };
    const loaded = {
      ...saved,
      messages: [{ role: "user", content: "Summarize the day" }],
      ui_messages: [],
      metadata: {
        origin: "automation",
        automation_id: "a1",
        automation_name: "standup",
        triggered_at: "2026-12-29T09:00:00Z",
      },
    };
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({
      automations: [automation],
    });
    vi.spyOn(DaemonClient.prototype, "listAutomationRuns").mockResolvedValue([run]);
    const loadSession = vi.spyOn(DaemonClient.prototype, "loadSession").mockResolvedValue(loaded);
    vi.spyOn(DaemonClient.prototype, "listSessions").mockResolvedValue([saved]);
    window.location.hash = "#/automations";
    const user = userEvent.setup();
    render(<App />);

    await user.click(await screen.findByRole("button", { name: "History standup" }));
    await user.click(await screen.findByRole("link", { name: "Open session automation-session" }));

    await waitFor(() => expect(useSessionManager.getState().activeId).toBe("automation-session"));
    expect(loadSession).toHaveBeenCalledWith("automation-session");
    expect(useSessionManager.getState().entries["automation-session"]).toMatchObject({
      projectPath: "/repo/main",
      worktree: saved.worktree,
    });
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
    expect(window.location.hash).toBe("");
    expect(await screen.findByRole("textbox")).toBeInTheDocument();
    const origin = await screen.findByLabelText("Automation standup session origin");
    expect(origin).toHaveTextContent("Automation · standup");
    expect(origin).toHaveTextContent("12/29 09:00");
    expect(origin).not.toHaveAttribute("title");
    expect(screen.queryAllByText("Automation · standup")).toHaveLength(1);
  });

  it("keeps project lookup failures visible and retries without regrouping under main", async () => {
    const automation = {
      id: "a1",
      name: "standup",
      when: { kind: "cron" as const, expr: "0 9 * * 1-5", tz: "Asia/Shanghai" },
      prompt: "Summarize the day",
      target: { kind: "repo" as const, project: "/repo/main", worktree: true },
      session_policy: "fresh" as const,
      report_to: "session" as const,
      permission_mode: "propose" as const,
      enabled: true,
      precheck: null,
      missed_run_grace_minutes: 0,
      last_run_at: null,
      created_at: "2026-12-01T00:00:00Z",
      updated_at: "2026-12-01T00:00:00Z",
      created_by: "user",
      last_session_id: null,
    };
    const run = {
      run_id: "run-1",
      automation_id: "a1",
      scheduled_for: "2026-12-29T09:00:00Z",
      started_at: "2026-12-29T09:00:01Z",
      finished_at: "2026-12-29T09:00:02Z",
      status: "failed" as const,
      session_id: "automation-session",
      worktree_path: "/repo/main/.worktrees/automation",
      flags: [],
      note: null,
    };
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({
      automations: [automation],
    });
    vi.spyOn(DaemonClient.prototype, "listAutomationRuns").mockResolvedValue([run]);
    vi.spyOn(DaemonClient.prototype, "loadSession").mockResolvedValue(
      sessionResponse("automation-session", {
        worktree: { path: "/repo/main/.worktrees/automation", branch: "automation/a1" },
      } as never),
    );
    const listSessions = vi
      .spyOn(DaemonClient.prototype, "listSessions")
      .mockResolvedValueOnce([])
      .mockRejectedValueOnce(new Error("project lookup unavailable"))
      .mockResolvedValueOnce([
        sessionInfo("automation-session", { project_path: "/repo/automation-project" }),
      ]);
    window.location.hash = "#/automations";
    const user = userEvent.setup();
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "History standup" }));

    await user.click(await screen.findByRole("link", { name: "Open session automation-session" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("project lookup unavailable");
    expect(useSessionManager.getState().entries["automation-session"]).toBeUndefined();
    expect(useUiStore.getState().automationsPageOpen).toBe(true);

    await user.click(screen.getByRole("link", { name: "Open session automation-session" }));
    await waitFor(() => expect(listSessions).toHaveBeenCalledTimes(3));
    expect(useSessionManager.getState().entries["automation-session"]).toMatchObject({
      projectPath: "/repo/automation-project",
      worktree: { path: "/repo/main/.worktrees/automation", branch: "automation/a1" },
    });
  });

  it("supports browser back and forward between global pages opened from the topbar", async () => {
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({ automations: [] });
    const user = userEvent.setup();
    render(<App />);
    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();

    await user.click(screen.getByTitle("Automations"));
    await user.click(screen.getByTitle("Usage statistics"));
    expect(window.location.hash).toBe("#/usage");

    act(() => window.history.back());
    await waitFor(() => expect(window.location.hash).toBe("#/automations"));
    expect(useUiStore.getState().automationsPageOpen).toBe(true);
    expect(useUiStore.getState().usagePageOpen).toBe(false);

    act(() => window.history.forward());
    await waitFor(() => expect(window.location.hash).toBe("#/usage"));
    expect(useUiStore.getState().usagePageOpen).toBe(true);
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
  });

  it("does not silently regroup an automation session under main when its summary is missing", async () => {
    const automation = {
      id: "a1",
      name: "standup",
      when: { kind: "cron" as const, expr: "0 9 * * 1-5", tz: "Asia/Shanghai" },
      prompt: "Summarize the day",
      target: { kind: "repo" as const, project: "/repo/main", worktree: true },
      session_policy: "fresh" as const,
      report_to: "session" as const,
      permission_mode: "propose" as const,
      enabled: true,
      precheck: null,
      missed_run_grace_minutes: 0,
      last_run_at: null,
      created_at: "2026-12-01T00:00:00Z",
      updated_at: "2026-12-01T00:00:00Z",
      created_by: "user",
      last_session_id: null,
    };
    const run = {
      run_id: "run-1",
      automation_id: "a1",
      scheduled_for: "2026-12-29T09:00:00Z",
      started_at: "2026-12-29T09:00:01Z",
      finished_at: "2026-12-29T09:00:02Z",
      status: "failed" as const,
      session_id: "automation-session",
      worktree_path: "/repo/main/.worktrees/automation",
      flags: [],
      note: null,
    };
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({
      automations: [automation],
    });
    vi.spyOn(DaemonClient.prototype, "listAutomationRuns").mockResolvedValue([run]);
    vi.spyOn(DaemonClient.prototype, "loadSession").mockResolvedValue(
      sessionResponse("automation-session", {
        worktree: { path: "/repo/main/.worktrees/automation", branch: "automation/a1" },
      } as never),
    );
    // The summary lookup succeeds but no longer contains the session (e.g. a
    // deleted/recreated automation session). Silently keeping `projectPath:
    // null` would file the session under the main checkout.
    vi.spyOn(DaemonClient.prototype, "listSessions")
      .mockResolvedValueOnce([]) // startup bootstrap
      .mockResolvedValueOnce([sessionInfo("some-other-session")]);
    window.location.hash = "#/automations";
    const user = userEvent.setup();
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "History standup" }));
    await user.click(await screen.findByRole("link", { name: "Open session automation-session" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(/automation-session/);
    expect(useSessionManager.getState().entries["automation-session"]).toBeUndefined();
    expect(useUiStore.getState().automationsPageOpen).toBe(true);
  });

  it("does not add a history entry when deep-linking to a global page", async () => {
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({ automations: [] });
    window.location.hash = "#/automations";
    const startLength = window.history.length;
    const user = userEvent.setup();
    render(<App />);
    expect(
      await screen.findByText("No automations yet. Create one to schedule a prompt."),
    ).toBeInTheDocument();

    // Deep-linking is a history traversal, not a navigation: the reverse
    // effect must not push a second #/automations entry (which would make
    // "back" bounce through a duplicate).
    expect(window.history.length).toBe(startLength);

    await user.click(screen.getByRole("button", { name: "Back to chat" }));
    expect(window.location.hash).toBe("");
  });

  it("keeps an automations deep-link and its history entry under StrictMode", async () => {
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({ automations: [] });
    window.location.hash = "#/automations";
    const startLength = window.history.length;
    render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
    expect(
      await screen.findByText("No automations yet. Create one to schedule a prompt."),
    ).toBeInTheDocument();

    // StrictMode double-invokes effects with the same closure; the second run
    // must still read the live page state instead of clearing the hash and
    // pushing it back as an extra history entry.
    expect(window.location.hash).toBe("#/automations");
    expect(window.history.length).toBe(startLength);
    expect(useUiStore.getState().automationsPageOpen).toBe(true);
  });

  it("keeps a usage deep-link and its history entry under StrictMode", async () => {
    window.location.hash = "#/usage";
    const startLength = window.history.length;
    render(
      <StrictMode>
        <App />
      </StrictMode>,
    );
    expect(await screen.findByRole("heading", { name: "Usage statistics" })).toBeInTheDocument();

    expect(window.location.hash).toBe("#/usage");
    expect(window.history.length).toBe(startLength);
    expect(useUiStore.getState().usagePageOpen).toBe(true);
  });

  it("keeps the automations 'Back to chat' control out of the panel's own header row", async () => {
    vi.spyOn(DaemonClient.prototype, "listAutomations").mockResolvedValue({ automations: [] });
    window.location.hash = "#/automations";
    render(<App />);
    await screen.findByText("No automations yet. Create one to schedule a prompt.");

    const back = screen.getByRole("button", { name: "Back to chat" });
    // An absolutely positioned overlay sits on top of AutomationsPanel's
    // "New automation" button in the same top-right corner.
    expect(back.className).not.toMatch(/\babsolute\b/);
    const newAutomation = screen.getByRole("button", { name: /new automation/i });
    expect(back.contains(newAutomation)).toBe(false);
    expect(newAutomation.contains(back)).toBe(false);
  });
});
