import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { DaemonClient } from "./api/client";
import type { McpReloadResponse } from "./api/types";
import { useSessionManager } from "./state/sessionManager";

// The singleton ws push channel is a no-op here: jsdom has no daemon to talk
// to, and the real channel's backoff loop would leave live timers spinning
// after the test.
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

// (No sonner mock anymore: dev removed the toast dependency; /mcp feedback
//  is asserted on the session store's inline runtime notices instead.)

/**
 * Smoke test: the full shell must render with the daemon offline.
 * Regresses the bug where PermissionModal/QuestionModal were mounted outside
 * SessionStoreContext.Provider and threw on first render (white screen).
 * All client methods reject; every caller in the tree handles errors locally.
 */
describe("App", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    // The session manager is a module singleton: without a reset, a session
    // created by an earlier test keeps the app past the welcome screen and
    // the "new session" button is gone for every later test.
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
  });

  it("renders the app shell", async () => {
    render(<App />);
    expect(await screen.findByText("wgenty-code")).toBeInTheDocument();
  });

  /**
   * Regression (final review I3): a reload action that was deliberately not
   * applied (auto_start=false / codegraph skip / filesystem builtin) must be
   * rendered as "— skipped", not presented as a plain success line. Drives
   * the full slash-command path: /mcp reload → DaemonClient.reloadMcp →
   * inline runtime notice on the active session's timeline. Cast keeps the
   * fixture compiling before the type gains the optional `skipped` field,
   * so the failure is behavioral.
   */
  it("renders skipped /mcp reload actions distinctly", async () => {
    const reloadMcpResponse = {
      changed: true,
      actions: [
        { name: "alpha", action: "connect", error: null, skipped: true },
        { name: "beta", action: "reconnect", error: null, skipped: false },
      ],
    } as unknown as McpReloadResponse;
    vi.spyOn(DaemonClient.prototype, "reloadMcp").mockResolvedValue(reloadMcpResponse);

    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("wgenty-code");
    // No sessions (listSessions rejects) → welcome screen; open a chat to
    // get the composer.
    await user.click(screen.getByRole("button", { name: /new session/i }));
    const composer = await screen.findByRole("textbox");
    await user.type(composer, "/mcp reload");
    await user.keyboard("{Enter}");

    // The notice lands on the newly created local session's store.
    const notice = await waitFor(() => {
      const s = useSessionManager.getState();
      const entry = s.entries[s.activeId ?? ""];
      const msg = entry?.store.getState().messages.find((m) => m.runtimeNotice);
      expect(msg).toBeDefined();
      return msg!.runtimeNotice!;
    });
    expect(notice.title).toBe("MCP reloaded");
    const [skippedLine, appliedLine] = notice.body.split("\n");
    expect(skippedLine).toBe("connect alpha — skipped");
    expect(appliedLine).toBe("reconnect beta");
  });

  /**
   * Final review I-2: `!` must be addressed by the DAEMON session id, not the
   * local tab id. A fresh local tab (WelcomeView / NewSessionModal) has
   * `daemonId: null`; posting to `activeId` runs the command on a session
   * nobody subscribes to — "command runs, zero feedback".
   */
  it("routes ! commands to the daemon session id (creating it when unbound)", async () => {
    const postShellCommand = vi
      .spyOn(DaemonClient.prototype, "postShellCommand")
      .mockResolvedValue({ generation: 1 });
    vi.spyOn(DaemonClient.prototype, "createSession").mockResolvedValue({
      id: "daemon-for-bang",
      name: "New Session",
      created_at: "",
      updated_at: "",
      version: 1,
      messages: [],
      ui_messages: [],
    } as never);

    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("wgenty-code");
    await user.click(screen.getByRole("button", { name: /new session/i }));
    const composer = await screen.findByRole("textbox");
    const activeId = useSessionManager.getState().activeId!;
    expect(useSessionManager.getState().entries[activeId].daemonId).toBeNull();

    await user.type(composer, "!echo hi");
    await user.keyboard("{Enter}");

    await waitFor(() => expect(postShellCommand).toHaveBeenCalledTimes(1));
    expect(postShellCommand).toHaveBeenCalledWith("daemon-for-bang", "echo hi");
    expect(useSessionManager.getState().entries[activeId].daemonId).toBe("daemon-for-bang");
  });

  /**
   * I-2 (bound branch): once a local tab has sent a message it carries a
   * daemon id that differs from the tab id; `!` must reuse it and must not
   * create a second session.
   */
  it("reuses an already bound daemon id for ! commands", async () => {
    const createSession = vi
      .spyOn(DaemonClient.prototype, "createSession")
      .mockResolvedValue({ id: "daemon-new", name: "x" } as never);
    const postShellCommand = vi
      .spyOn(DaemonClient.prototype, "postShellCommand")
      .mockResolvedValue({ generation: 2 });

    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("wgenty-code");
    await user.click(screen.getByRole("button", { name: /new session/i }));
    const composer = await screen.findByRole("textbox");
    const activeId = useSessionManager.getState().activeId!;
    useSessionManager.getState().setDaemonId(activeId, "daemon-bound");

    await user.type(composer, "!ls");
    await user.keyboard("{Enter}");

    await waitFor(() => expect(postShellCommand).toHaveBeenCalledTimes(1));
    expect(postShellCommand).toHaveBeenCalledWith("daemon-bound", "ls");
    expect(createSession).not.toHaveBeenCalled();
  });

  /**
   * I-2 failure branch: when the daemon session cannot be created the command
   * must not be posted and the composer notice must say the session is not
   * ready — instead of silently running with no feedback.
   */
  it("shows a notice instead of posting ! when the daemon session cannot be created", async () => {
    vi.spyOn(DaemonClient.prototype, "createSession").mockRejectedValue(
      new Error("daemon down"),
    );
    const postShellCommand = vi
      .spyOn(DaemonClient.prototype, "postShellCommand")
      .mockResolvedValue({ generation: 3 });

    const user = userEvent.setup();
    render(<App />);
    await screen.findByText("wgenty-code");
    await user.click(screen.getByRole("button", { name: /new session/i }));
    const composer = await screen.findByRole("textbox");
    await user.type(composer, "!pwd");
    await user.keyboard("{Enter}");

    expect(await screen.findByText(/会话尚未就绪/)).toBeInTheDocument();
    expect(postShellCommand).not.toHaveBeenCalled();
  });
});
