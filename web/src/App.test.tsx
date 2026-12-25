import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "./App";
import { DaemonClient } from "./api/client";
import type { McpReloadResponse } from "./api/types";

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

// Sonner renders into a portal with real timers; mock the module so the
// /mcp reload toast payload can be asserted directly on the toast calls.
const toastTest = vi.hoisted(() => ({
  success: vi.fn(),
  error: vi.fn(),
  warning: vi.fn(),
  info: vi.fn(),
}));
vi.mock("sonner", () => ({
  Toaster: () => null,
  toast: toastTest,
}));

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
   * toast payload. Cast keeps the fixture compiling before the type gains
   * the optional `skipped` field, so the failure is behavioral.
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

    await waitFor(() => expect(toastTest.success).toHaveBeenCalledTimes(1));
    const payload = toastTest.success.mock.calls[0][0] as string;
    const [header, skippedLine, appliedLine] = payload.split("\n");
    expect(header).toBe("MCP reloaded:");
    expect(skippedLine).toBe("connect alpha — skipped");
    expect(appliedLine).toBe("reconnect beta");
  });
});
