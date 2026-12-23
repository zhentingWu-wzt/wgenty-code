import { act, render, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { DaemonClient } from "./api/client";
import { useSessionManager } from "./state/sessionManager";
import { useUiStore } from "./state/uiStore";

// Same wsChannel no-op as App.test.tsx / App.welcome.test.tsx.
vi.mock("./api/wsChannel", () => ({
  wsChannel: {
    connect: () => {},
    status: () => "idle" as const,
    subscribeTrace: () => () => {},
    subscribeGlobal: () => () => {},
    subscribeSession: () => ({ unsubscribe: () => {} }),
    onReconnected: () => () => {},
  },
}));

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
    subagentTabs: {},
    previewTabs: {},
    diffTabs: {},
    usagePageOpen: false,
    toolMetricsPageOpen: false,
  });
}

/**
 * Regression test for the critical Composer regression introduced in
 * 2364498e: the TurnStatus/ModelModeChips/Composer hide-condition chain grew
 * `!subagentTabMeta`, hiding the Composer under subagent tabs. The
 * SubagentDetailPanel deliberately has no in-panel textarea — it publishes a
 * composer target via useSubagentComposerStore and the App-level Composer's
 * onSend routes through `client.sendChildMessage`
 * (subagent-interaction-visibility, 2026-12-22) — so hiding the Composer
 * there made subagents unanswerable.
 *
 * The Composer must stay visible under a subagent tab, and stay hidden under
 * preview/diff/workgraph tabs (the intentional part of 2364498e).
 */
describe("App composer visibility per tab kind", () => {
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
    // SubagentDetailPanel polls these; the daemon is offline here.
    vi.spyOn(DaemonClient.prototype, "getAgentSelf").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "getUsageSummary").mockResolvedValue({
      totals: {
        calls: 0,
        input_tokens: 0,
        uncached_input_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        cost_usd: 0,
        unknown_cost_calls: 0,
      },
      groups: [],
    });
  });

  function setupShellWithActiveTab(tabId: string, metaPatch: Partial<ReturnType<typeof useUiStore.getState>>) {
    let sessionId!: string;
    act(() => {
      // Pre-seed an active session so bootstrap short-circuits (no
      // daemon-dependent restore) and the chat shell renders immediately.
      sessionId = useSessionManager.getState().createLocalSession("regression");
      useUiStore.setState({
        openTabs: [tabId],
        activeTabId: tabId,
        ...metaPatch,
      });
    });
    return sessionId;
  }

  it("keeps the Composer visible while a subagent tab is active", async () => {
    setupShellWithActiveTab("subagent:root:n1", {
      subagentTabs: {
        "subagent:root:n1": { nodeId: "root:n1", label: "child-1", rootSessionId: "root" },
      },
    });
    render(<App />);
    // The subagent tab owns the center pane (no chat composer inside the
    // panel), so the App-level Composer must remain reachable.
    expect(await screen.findByRole("textbox")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Permission mode: -" })).toBeInTheDocument();
  });

  it.each([
    {
      name: "preview",
      tabId: "preview:/tmp/a.ts",
      metaPatch: {
        previewTabs: {
          "preview:/tmp/a.ts": {
            workspaceRoot: "/tmp",
            absPath: "/tmp/a.ts",
            relPath: "a.ts",
            kind: "text" as const,
          },
        },
      },
    },
    {
      name: "diff",
      tabId: "diff:/tmp/a.ts",
      metaPatch: {
        diffTabs: {
          "diff:/tmp/a.ts": {
            workspaceRoot: "/tmp",
            absPath: "/tmp/a.ts",
            relPath: "a.ts",
            status: "modified" as const,
          },
        },
      },
    },
    { name: "workgraph", tabId: "workgraph:s1", metaPatch: {} },
  ])("hides the Composer while a $name tab is active", async ({ tabId, metaPatch }) => {
    setupShellWithActiveTab(tabId, metaPatch);
    render(<App />);
    // Wait until the shell is past bootstrap: the tab bar shows the open tab's
    // close button, so any Composer block that would mount is already mounted
    // (for these non-chat tabs it must NOT mount at all). The model/mode chips
    // can't serve as the wait anchor — under a workgraph tab the panel's
    // offline fetch failure aborts that sibling subtree via the main-area
    // error boundary.
    expect((await screen.findAllByRole("button", { name: /^Close /i })).length).toBeGreaterThan(0);
    await act(async () => {
      await Promise.resolve();
    });
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();
  });
});
