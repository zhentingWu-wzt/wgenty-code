import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { App } from "../../App";
import { DaemonClient } from "../../api/client";
import type { ConnectorAuditRecord, ConnectorStatus, GlobalEvent } from "../../api/types";
import { AppTopbar } from "../../components/layout/AppTopbar";
import { useSessionManager } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";
import { ConnectorPanel } from "./ConnectorPanel";

const wsTest = vi.hoisted(() => ({
  globalHandlers: new Set<(event: GlobalEvent) => void>(),
  reconnectHandlers: new Set<() => void>(),
}));

vi.mock("../../api/wsChannel", () => ({
  wsChannel: {
    connect: vi.fn(),
    status: () => "idle" as const,
    subscribeTrace: () => () => {},
    subscribeGlobal: (handler: (event: GlobalEvent) => void) => {
      wsTest.globalHandlers.add(handler);
      return () => wsTest.globalHandlers.delete(handler);
    },
    subscribeSession: () => ({ unsubscribe: () => {} }),
    onReconnected: (handler: () => void) => {
      wsTest.reconnectHandlers.add(handler);
      return () => wsTest.reconnectHandlers.delete(handler);
    },
  },
}));

function serverSendGlobal(event: GlobalEvent): void {
  for (const handler of wsTest.globalHandlers) handler(event);
}

function serverReconnect(): void {
  for (const handler of wsTest.reconnectHandlers) handler();
}

function status(overrides: Partial<ConnectorStatus> = {}): ConnectorStatus {
  return {
    platform: "feishu",
    enabled: false,
    connected: false,
    last_event_at: null,
    reconnects: 0,
    last_error: null,
    ...overrides,
  };
}

function record(overrides: Partial<ConnectorAuditRecord> = {}): ConnectorAuditRecord {
  return {
    received_at: "2026-12-31T10:00:00Z",
    user: "ou_alice",
    chat: "oc_chat",
    thread: null,
    session_id: "abcdef0123456789",
    status: "accepted",
    text_digest: "0123456789abcdef",
    ...overrides,
  };
}

function fakeClient(overrides: Partial<DaemonClient> = {}) {
  return {
    listConnectors: vi.fn(async () => ({
      connectors: [status({ enabled: false, connected: false })],
    })),
    putConnector: vi.fn(async (_p: string, enabled: boolean) => status({ enabled })),
    getConnectorAudit: vi.fn(async () => ({ platform: "feishu", records: [record()] })),
    ...overrides,
  } as unknown as DaemonClient;
}

describe("ConnectorPanel", () => {
  beforeEach(() => {
    wsTest.globalHandlers.clear();
    wsTest.reconnectHandlers.clear();
  });

  it("renders connector status and toggles enable through PUT", async () => {
    const client = fakeClient();
    render(<ConnectorPanel client={client} />);
    await screen.findByText(/feishu/i);
    const toggle = screen.getByRole("switch", { name: /enable feishu/i });
    expect(toggle).toHaveAttribute("aria-checked", "false");
    expect(screen.getByText(/not enabled/i)).toBeInTheDocument();

    await userEvent.click(toggle);
    await waitFor(() => expect(client.putConnector).toHaveBeenCalledWith("feishu", true));
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: /enable feishu/i })).toHaveAttribute(
        "aria-checked",
        "true",
      ),
    );
  });

  it("shows the latest audit rows with status and user", async () => {
    const client = fakeClient();
    render(<ConnectorPanel client={client} />);
    const row = await screen.findByTestId("connector-audit-row-0");
    expect(within(row).getByText(/ou_alice/)).toBeInTheDocument();
    expect(within(row).getByText(/accepted/)).toBeInTheDocument();
    expect(client.getConnectorAudit).toHaveBeenCalledWith("feishu", 20);
  });

  it("shows connected badge and reconnects count", async () => {
    const client = fakeClient({
      listConnectors: vi.fn(async () => ({
        connectors: [
          status({
            enabled: true,
            connected: true,
            reconnects: 3,
            last_event_at: "2026-12-31T10:00:00Z",
          }),
        ],
      })),
    });
    render(<ConnectorPanel client={client} />);
    expect(await screen.findByText(/connected/i)).toBeInTheDocument();
    expect(screen.getByText(/reconnects:?\s*3/i)).toBeInTheDocument();
  });

  it("reports an error when PUT fails without flipping the switch", async () => {
    const client = fakeClient({
      putConnector: vi.fn(async () => {
        throw new Error("boom");
      }),
    });
    render(<ConnectorPanel client={client} />);
    const toggle = await screen.findByRole("switch", { name: /enable feishu/i });
    await userEvent.click(toggle);
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent(/boom|failed/i));
    expect(screen.getByRole("switch", { name: /enable feishu/i })).toHaveAttribute(
      "aria-checked",
      "false",
    );
  });

  it("reloads status and audit on config_changed, ignoring other events", async () => {
    const client = fakeClient();
    render(<ConnectorPanel client={client} />);
    await screen.findByTestId("connector-audit-row-0");

    await act(async () => {
      serverSendGlobal({ seq: 1, kind: "session_started", data: {} });
    });
    expect(client.listConnectors).toHaveBeenCalledTimes(1);

    await act(async () => {
      serverSendGlobal({ seq: 2, kind: "config_changed", data: {} });
    });
    await waitFor(() => expect(client.listConnectors).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(client.getConnectorAudit).toHaveBeenCalledTimes(2));
  });

  it("reloads status and audit after a ws reconnect", async () => {
    const client = fakeClient();
    render(<ConnectorPanel client={client} />);
    await screen.findByTestId("connector-audit-row-0");

    await act(async () => serverReconnect());

    await waitFor(() => expect(client.listConnectors).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(client.getConnectorAudit).toHaveBeenCalledTimes(2));
  });

  it("renders an empty state when no connector is configured", async () => {
    const client = fakeClient({
      listConnectors: vi.fn(async () => ({ connectors: [] })),
    });
    render(<ConnectorPanel client={client} />);
    expect(await screen.findByText(/no connectors/i)).toBeInTheDocument();
    expect(client.getConnectorAudit).not.toHaveBeenCalled();
  });

  it("reloads the audit of the platform the audit table is showing", async () => {
    const client = fakeClient({
      listConnectors: vi.fn(async () => ({
        connectors: [status({ platform: "feishu" }), status({ platform: "slack" })],
      })),
    });
    render(<ConnectorPanel client={client} />);
    await screen.findByTestId("connector-audit-row-0");

    await userEvent.click(screen.getByRole("switch", { name: /enable slack/i }));

    await waitFor(() => expect(client.putConnector).toHaveBeenCalledWith("slack", true));
    // The audit table shows the first platform's records; toggling another
    // platform must not swap the table over to a different platform's log.
    await waitFor(() => expect(client.getConnectorAudit).toHaveBeenLastCalledWith("feishu", 20));
  });

  it("surfaces the last_error text for a failing connector", async () => {
    const client = fakeClient({
      listConnectors: vi.fn(async () => ({
        connectors: [status({ enabled: true, last_error: "invalid app secret" })],
      })),
    });
    render(<ConnectorPanel client={client} />);
    expect(await screen.findByText(/invalid app secret/i)).toBeInTheDocument();
    expect(screen.getByRole("switch", { name: /enable feishu/i })).toHaveAttribute(
      "aria-checked",
      "true",
    );
  });
});

describe("connectors global page navigation", () => {
  beforeEach(() => {
    useUiStore.setState({
      usagePageOpen: false,
      toolMetricsPageOpen: false,
      automationsPageOpen: false,
      connectorsPageOpen: false,
    });
  });

  it("opens connectors from the topbar and closes the other global pages", async () => {
    useUiStore.setState({ automationsPageOpen: true, usagePageOpen: false });
    render(<AppTopbar />);

    await userEvent.click(screen.getByTitle("Connectors"));

    expect(useUiStore.getState().connectorsPageOpen).toBe(true);
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
    expect(useUiStore.getState().usagePageOpen).toBe(false);
    expect(useUiStore.getState().toolMetricsPageOpen).toBe(false);

    await userEvent.click(screen.getByTitle("Automations"));
    expect(useUiStore.getState().connectorsPageOpen).toBe(false);
    expect(useUiStore.getState().automationsPageOpen).toBe(true);

    await userEvent.click(screen.getByTitle("Connectors"));
    await userEvent.click(screen.getByTitle("Usage statistics"));
    expect(useUiStore.getState().connectorsPageOpen).toBe(false);
    await userEvent.click(screen.getByTitle("Connectors"));
    await userEvent.click(screen.getByTitle("Tool-call monitoring"));
    expect(useUiStore.getState().connectorsPageOpen).toBe(false);
  });

  it("keeps the connectors entry pressed state in sync with uiStore", async () => {
    render(<AppTopbar />);
    const entry = screen.getByTitle("Connectors");

    await userEvent.click(entry);
    expect(entry).toHaveAttribute("aria-pressed", "true");
    await userEvent.click(entry);

    expect(useUiStore.getState().connectorsPageOpen).toBe(false);
    expect(entry).toHaveAttribute("aria-pressed", "false");
  });

  it("closes the other global pages when the connectors page opens", () => {
    useUiStore.setState({
      usagePageOpen: true,
      toolMetricsPageOpen: true,
      automationsPageOpen: true,
      connectorsPageOpen: false,
    });

    useUiStore.getState().setConnectorsPageOpen(true);

    expect(useUiStore.getState()).toMatchObject({
      connectorsPageOpen: true,
      usagePageOpen: false,
      toolMetricsPageOpen: false,
      automationsPageOpen: false,
    });
  });
});

describe("#/connectors deep link", () => {
  beforeEach(() => {
    wsTest.globalHandlers.clear();
    wsTest.reconnectHandlers.clear();
    window.location.hash = "";
    useUiStore.setState({
      usagePageOpen: false,
      toolMetricsPageOpen: false,
      automationsPageOpen: false,
      connectorsPageOpen: false,
    });
    useSessionManager.setState({
      entries: {},
      order: [],
      activeId: null,
      connection: "unknown",
      contextWindow: null,
    });
    vi.spyOn(DaemonClient.prototype, "health").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "traceReplay").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "listPendingPermissions").mockRejectedValue(
      new Error("offline"),
    );
    vi.spyOn(DaemonClient.prototype, "listWorktrees").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "listSkills").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "listSessions").mockRejectedValue(new Error("offline"));
    vi.spyOn(DaemonClient.prototype, "listConnectors").mockResolvedValue({
      connectors: [status({ enabled: false, connected: false })],
    });
    vi.spyOn(DaemonClient.prototype, "getConnectorAudit").mockResolvedValue({
      platform: "feishu",
      records: [record()],
    });
  });

  it("renders the panel from the hash, pushes and clears #/connectors", async () => {
    window.location.hash = "#/connectors";
    render(<App />);

    expect(
      await screen.findByRole("heading", { name: "Connectors", level: 1 }),
    ).toBeInTheDocument();
    expect(await screen.findByTestId("connector-audit-row-0")).toBeInTheDocument();
    expect(useUiStore.getState()).toMatchObject({
      connectorsPageOpen: true,
      automationsPageOpen: false,
      usagePageOpen: false,
      toolMetricsPageOpen: false,
    });
    expect(screen.getByTitle("Connectors")).toHaveAttribute("aria-pressed", "true");
    // The chat composer is not rendered while a global page owns <main>.
    expect(screen.queryByRole("textbox")).not.toBeInTheDocument();

    const user = userEvent.setup();
    await user.click(screen.getByRole("button", { name: "Back to chat" }));
    expect(useUiStore.getState().connectorsPageOpen).toBe(false);
    expect(window.location.hash).toBe("");
    expect(await screen.findByText("Wgenty Code", { selector: "h1" })).toBeInTheDocument();

    await user.click(screen.getByTitle("Connectors"));
    await waitFor(() => expect(window.location.hash).toBe("#/connectors"));
    expect(useUiStore.getState().connectorsPageOpen).toBe(true);

    await user.click(screen.getByTitle("Automations"));
    await waitFor(() => expect(window.location.hash).toBe("#/automations"));
    expect(useUiStore.getState()).toMatchObject({
      automationsPageOpen: true,
      connectorsPageOpen: false,
    });

    act(() => {
      window.location.hash = "#/connectors";
    });
    await waitFor(() => expect(useUiStore.getState().connectorsPageOpen).toBe(true));
    expect(useUiStore.getState().automationsPageOpen).toBe(false);
  });
});
