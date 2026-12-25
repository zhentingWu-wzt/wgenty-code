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
});
