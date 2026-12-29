import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import type { DaemonClient } from "../../api/client";
import { isProposeRule, type StructuredApproval } from "../../api/types";
import { SessionStoreContext } from "../../state/sessionContext";
import { createSessionStore, type SessionStore } from "../../state/sessionStore";
import { PermissionModal } from "./PermissionModal";

function subagentApproval(sessionRule: string): StructuredApproval {
  return {
    request_id: "r1",
    from: "subagent-1",
    kind: "permission_pending",
    tool: "file_write",
    policy_reason: "propose mode: file_write is not read-only and needs approval",
    session_rule: sessionRule,
    human_summary: "write a file",
  };
}

function createClientMock() {
  return {
    resolveSubagentPermission: vi.fn().mockResolvedValue(undefined),
  };
}

function renderModal(store: SessionStore, client = createClientMock()) {
  render(
    <SessionStoreContext.Provider value={store}>
      <PermissionModal client={client as unknown as DaemonClient} />
    </SessionStoreContext.Provider>,
  );
  return client;
}

describe("isProposeRule", () => {
  it("matches synthetic propose: rules only", () => {
    expect(isProposeRule("propose:file_write:abcdef0123456789")).toBe(true);
    expect(isProposeRule("file_write:/repo/**")).toBe(false);
    expect(isProposeRule("propose")).toBe(false);
    expect(isProposeRule("")).toBe(false);
    expect(isProposeRule(undefined)).toBe(false);
    expect(isProposeRule(null)).toBe(false);
  });
});

describe("PermissionModal", () => {
  it("hides the Always button for subagent propose: rules while keeping Allow once and Deny", () => {
    const store = createSessionStore();
    store
      .getState()
      .pushSubagentPermission(subagentApproval("propose:file_write:abcdef0123456789"));

    renderModal(store);

    expect(screen.getByRole("button", { name: "Allow once" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Deny" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /always/i })).toBeNull();
    expect(
      screen.getByText(
        "Propose mode: approval applies only to this exact call (same arguments) in this session.",
      ),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Approvals are global/)).toBeNull();
  });

  it("hides the Always button for root-tool propose: rules", () => {
    const store = createSessionStore();
    void store.getState().requestPermission({
      tool_name: "file_write",
      reason: "propose mode: file_write is not read-only and needs approval",
      session_rule: "propose:file_write:abcdef0123456789",
    });

    renderModal(store);

    expect(screen.getByRole("button", { name: "Allow once" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Deny" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /always/i })).toBeNull();
  });

  it("keeps the Always button working for non-propose subagent rules", async () => {
    const user = userEvent.setup();
    const store = createSessionStore();
    store.getState().pushSubagentPermission(subagentApproval("file_write:/repo/**"));

    const client = renderModal(store);

    const always = screen.getByRole("button", { name: "Always allow" });
    expect(always).toBeInTheDocument();
    expect(
      screen.getByText("Approvals are global — they apply to all sessions."),
    ).toBeInTheDocument();
    expect(screen.queryByText(/Propose mode: approval applies/)).toBeNull();
    expect(screen.getByRole("button", { name: "Allow once" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Deny" })).toBeInTheDocument();

    await user.click(always);
    await waitFor(() =>
      expect(client.resolveSubagentPermission).toHaveBeenCalledWith(
        "r1",
        true,
        true,
        "file_write:/repo/**",
      ),
    );
  });

  it("keeps the Always button working for non-propose root rules", async () => {
    const user = userEvent.setup();
    const store = createSessionStore();
    const pending = store.getState().requestPermission({
      tool_name: "bash",
      reason: "command requires approval",
      session_rule: "bash:ls",
    });

    renderModal(store);

    await user.click(screen.getByRole("button", { name: "Always allow" }));
    await expect(pending).resolves.toBe("alwaysAllow");
    expect(store.getState().pendingPermission).toBeNull();
  });
});
