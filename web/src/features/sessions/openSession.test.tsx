import { beforeEach, describe, expect, it, vi } from "vitest";
import type { DaemonClient } from "../../api/client";
import type { SessionInfo, SessionResponse } from "../../api/types";
import { useSessionManager } from "../../state/sessionManager";
import { automationSessionLabel, openDaemonSession } from "./openSession";

const usage = {
  calls: 2,
  input_tokens: 20,
  uncached_input_tokens: 20,
  cache_read_tokens: 0,
  cache_write_tokens: 0,
  output_tokens: 5,
  total_tokens: 25,
  cost_usd: 0.01,
  unknown_cost_calls: 0,
};

function info(overrides: Partial<SessionInfo> = {}): SessionInfo {
  return {
    id: "automation-session",
    name: "Scheduled standup",
    project_path: "/repo/main",
    worktree: { path: "/repo/main/.worktrees/automation", branch: "automation/a1" },
    created_at: "2026-12-29T09:00:00Z",
    updated_at: "2026-12-29T09:01:00Z",
    message_count: 1,
    status: "Active",
    ...overrides,
  };
}

function full(overrides: Partial<SessionResponse> = {}): SessionResponse {
  return {
    id: "automation-session",
    name: "Scheduled standup",
    created_at: "2026-12-29T09:00:00Z",
    updated_at: "2026-12-29T09:01:00Z",
    messages: [{ role: "user", content: "Summarize the day" }],
    ui_messages: [],
    metadata: {
      origin: "automation",
      automation_id: "a1",
      automation_name: "standup",
      triggered_at: "2026-12-29T09:00:00Z",
      future_metadata: { ignored: true },
    },
    ...overrides,
  };
}

function clientWith(response: SessionResponse | null) {
  return {
    loadSession: vi.fn().mockResolvedValue(response),
    getUsageSummary: vi.fn().mockResolvedValue({ totals: usage, groups: [] }),
  } as unknown as DaemonClient;
}

describe("openDaemonSession", () => {
  beforeEach(() => {
    useSessionManager.setState({ entries: {}, order: [], activeId: null });
  });

  it("hydrates messages, usage, project and worktree through the real loadSession path", async () => {
    const response = full();
    const client = clientWith(response);

    const opened = await openDaemonSession(client, info());

    expect(client.loadSession).toHaveBeenCalledWith("automation-session");
    expect(opened?.entry.id).toBe("automation-session");
    expect(opened?.entry.projectPath).toBe("/repo/main");
    expect(opened?.entry.worktree).toEqual(info().worktree);
    expect(opened?.entry.store.getState().messages[0].content).toBe("Summarize the day");
    expect(opened?.entry.store.getState().sessionUsage).toEqual(usage);
    expect(opened?.automationLabel).toBe("Automation · standup");
    expect(opened?.automationTriggeredAt).toBe("2026-12-29T09:00:00Z");
  });

  it("does not tag ordinary sessions and tolerates unknown metadata fields", async () => {
    const client = clientWith(
      full({ metadata: { origin: "interactive", future_metadata: ["anything"] } }),
    );

    const opened = await openDaemonSession(client, info({ worktree: null }));

    expect(opened?.automationLabel).toBeNull();
    expect(automationSessionLabel({ future_only: true })).toBeNull();
  });

  it("accepts an already loaded automation response without loading it twice", async () => {
    const client = clientWith(null);

    const opened = await openDaemonSession(client, info(), { full: full() });

    expect(client.loadSession).not.toHaveBeenCalled();
    expect(opened?.automationLabel).toBe("Automation · standup");
  });

  it("focuses an existing entry without duplicating hydrated messages", async () => {
    const response = full();
    const client = clientWith(response);
    const first = await openDaemonSession(client, info());

    const second = await openDaemonSession(client, info(), { full: full() });

    expect(second?.entry.id).toBe(first?.entry.id);
    expect(useSessionManager.getState().order).toEqual(["automation-session"]);
    expect(second?.entry.store.getState().messages).toHaveLength(1);
    expect(client.loadSession).toHaveBeenCalledTimes(1);
  });
});
