import { beforeEach, describe, expect, it, vi } from "vitest";
import type { DaemonClient } from "../../api/client";
import type { SessionInfo, SessionResponse } from "../../api/types";
import { useSessionManager } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";
import {
  automationSessionLabel,
  automationSessionOrigin,
  connectorSessionOrigin,
  formatAutomationTriggeredAt,
  getAutomationSessionOrigin,
  openDaemonSession,
} from "./openSession";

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

  it("labels an unnamed automation session without inventing a name", () => {
    expect(automationSessionLabel({ origin: "automation" })).toBe("Automation");
    expect(automationSessionLabel({ origin: "automation", automation_id: "a1" })).toBe(
      "Automation · a1",
    );
  });

  it("formats triggered_at safely for non-ASCII, short and empty values", () => {
    expect(formatAutomationTriggeredAt("2026-12-29T09:00:00Z")).toBe("12/29 09:00");
    // Untrusted daemon metadata must not be sliced into a panic or mojibake.
    // A non-ASCII value long enough to pass the byte-length guard must not be
    // sliced at fixed offsets into mojibake.
    const localized = "二零二六年十二月二十九日 09:00:00";
    expect(formatAutomationTriggeredAt(localized)).toBe(localized);
    expect(formatAutomationTriggeredAt("2026-12")).toBe("2026-12");
    expect(formatAutomationTriggeredAt("")).toBe("");
    expect(automationSessionOrigin({ origin: "automation" })?.triggeredAt).toBeNull();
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

  it("shares a deferred first open by daemon id without duplicate hydration", async () => {
    let resolveLoad!: (response: SessionResponse) => void;
    const client = clientWith(null);
    vi.mocked(client.loadSession).mockImplementation(
      () =>
        new Promise<SessionResponse>((resolve) => {
          resolveLoad = resolve;
        }),
    );

    const first = openDaemonSession(client, info(), { activate: false });
    const second = openDaemonSession(client, info(), { activate: true });
    await vi.waitFor(() => expect(client.loadSession).toHaveBeenCalledTimes(1));
    resolveLoad(full());

    const [openedFirst, openedSecond] = await Promise.all([first, second]);
    expect(openedFirst?.entry.id).toBe("automation-session");
    expect(openedSecond?.entry.id).toBe("automation-session");
    expect(useSessionManager.getState().order).toEqual(["automation-session"]);
    expect(useSessionManager.getState().activeId).toBe("automation-session");
    expect(
      useSessionManager.getState().entries["automation-session"].store.getState().messages,
    ).toHaveLength(1);
  });

  it("does not activate an existing entry when activate is false", async () => {
    const client = clientWith(full());
    await openDaemonSession(client, info());
    useSessionManager.getState().createLocalSession("user selection", {
      id: "user-selection",
      daemonId: "user-selection",
    });

    await openDaemonSession(client, info(), { full: full(), activate: false });

    expect(useSessionManager.getState().activeId).toBe("user-selection");
  });

  it("does not activate an entry that appears during an activate:false load", async () => {
    let resolveLoad!: (response: SessionResponse) => void;
    const client = clientWith(null);
    vi.mocked(client.loadSession).mockImplementation(
      () =>
        new Promise<SessionResponse>((resolve) => {
          resolveLoad = resolve;
        }),
    );
    const opening = openDaemonSession(client, info(), { activate: false });
    await vi.waitFor(() => expect(client.loadSession).toHaveBeenCalledTimes(1));
    useSessionManager.getState().createLocalSession("user selection", {
      id: "user-selection",
      daemonId: "user-selection",
    });
    useSessionManager.getState().createLocalSession("concurrent existing", {
      id: "automation-session",
      daemonId: "automation-session",
      activate: false,
    });

    resolveLoad(full());
    const opened = await opening;
    expect(opened?.entry.id).toBe("automation-session");
    expect(opened?.entry.store.getState().messages).toHaveLength(1);
    expect(useSessionManager.getState().activeId).toBe("user-selection");
  });

  it("aborts a cancelled open before committing an entry or session store messages", async () => {
    let resolveLoad!: (response: SessionResponse) => void;
    const cancel = new AbortController();
    const client = clientWith(null);
    vi.mocked(client.loadSession).mockImplementation(
      () =>
        new Promise<SessionResponse>((resolve) => {
          resolveLoad = resolve;
        }),
    );

    const opening = openDaemonSession(client, info(), {
      activate: false,
      signal: cancel.signal,
    });
    await vi.waitFor(() => expect(client.loadSession).toHaveBeenCalledTimes(1));
    cancel.abort();
    resolveLoad(full());

    expect(await opening).toBeNull();
    expect(useSessionManager.getState()).toMatchObject({ entries: {}, order: [], activeId: null });
  });

  it("does not bump the origin revision when the origin is unchanged", async () => {
    const client = clientWith(full());
    await openDaemonSession(client, info());
    const before = useUiStore.getState().sessionOriginsRevision;

    await openDaemonSession(client, info(), { full: full() });

    expect(useUiStore.getState().sessionOriginsRevision).toBe(before);
  });

  it("drops origin bookkeeping for sessions that no longer exist", async () => {
    const client = clientWith(full());
    const opened = await openDaemonSession(client, info());
    expect(getAutomationSessionOrigin(opened!.entry.id)).not.toBeNull();

    useSessionManager.getState().removeSession(opened!.entry.id);
    await openDaemonSession(
      clientWith(
        full({
          id: "other-session",
          metadata: { origin: "interactive" },
        }),
      ),
      info({ id: "other-session" }),
    );

    expect(getAutomationSessionOrigin("automation-session")).toBeNull();
  });

  it("labels a connector-originated session with platform and chat", () => {
    const origin = connectorSessionOrigin({
      origin: "connector:feishu",
      connector_chat: "oc_1234567890",
    });
    // Same suffix rule as the connector's own session name: last 8 chars.
    expect(origin?.label).toBe("Feishu · 34567890");
    expect(origin?.platform).toBe("feishu");
    // Unrecognised origins stay ordinary sessions.
    expect(connectorSessionOrigin({ origin: "automation" })).toBeNull();
    expect(connectorSessionOrigin({})).toBeNull();
    expect(connectorSessionOrigin(undefined)).toBeNull();
    // A missing connector_chat must not throw: fall back to the platform name.
    expect(connectorSessionOrigin({ origin: "connector:feishu" })?.label).toBe("Feishu");
    // An unknown platform is still displayed.
    expect(connectorSessionOrigin({ origin: "connector:slack", connector_chat: "C1" })?.label).toBe(
      "Slack · C1",
    );
  });

  it("automation origin behaviour is unchanged", () => {
    const origin = automationSessionOrigin({ origin: "automation", automation_name: "standup" });
    expect(origin?.label).toBe("Automation · standup");
  });

  it("hydrates a connector session's tab origin through the daemon open path", async () => {
    const client = clientWith(
      full({
        id: "connector-session",
        name: "Feishu · 34567890",
        metadata: {
          origin: "connector:feishu",
          connector_chat: "oc_1234567890",
          connector_thread: "omt_1",
        },
      }),
    );

    const opened = await openDaemonSession(client, info({ id: "connector-session" }));

    expect(opened?.automationLabel).toBe("Feishu · 34567890");
    // Connector origins carry no automation trigger time.
    expect(opened?.automationTriggeredAt).toBeNull();
    expect(getAutomationSessionOrigin(opened!.entry.id)?.label).toBe("Feishu · 34567890");
  });
});
