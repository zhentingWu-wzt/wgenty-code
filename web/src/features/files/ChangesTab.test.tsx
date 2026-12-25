import { describe, expect, it, vi, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { ChangesTab } from "./ChangesTab";
import type { DaemonClient } from "../../api/client";
import type { ChangeArtifactsResponse } from "../../api/types";

function makeClient(groups: ChangeArtifactsResponse["groups"]) {
  return {
    listChangeArtifacts: vi.fn().mockResolvedValue({ groups }),
  } as unknown as DaemonClient;
}

const fixture: ChangeArtifactsResponse["groups"] = [
  {
    change: "demo-change",
    active: true,
    artifacts: [
      { path: "openspec/changes/demo-change/proposal.md", kind: "proposal" },
      { path: "openspec/changes/demo-change/design.md", kind: "design" },
      {
        path: "docs/superpowers/reports/2026-01-01-demo-change-verify.md",
        kind: "report",
      },
    ],
  },
  {
    change: "2026-01-01-old-change",
    active: false,
    artifacts: [{ path: "openspec/changes/archive/2026-01-01-old-change/tasks.md", kind: "tasks" }],
  },
];

describe("ChangesTab", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("renders active group expanded and archived group collapsed by default", async () => {
    render(<ChangesTab client={makeClient(fixture)} workspaceRoot="/ws" projectPath="/ws" />);
    await waitFor(() => expect(screen.getByText("proposal.md")).toBeTruthy());
    // Archived group is collapsed: its artifact is not rendered.
    expect(screen.queryByText("tasks.md")).toBeNull();
    expect(screen.getByText(/1 archived change/)).toBeTruthy();
  });

  it("expands an archived group on click", async () => {
    render(<ChangesTab client={makeClient(fixture)} workspaceRoot="/ws" projectPath="/ws" />);
    await waitFor(() => expect(screen.getByText("2026-01-01-old-change")).toBeTruthy());
    fireEvent.click(screen.getByText("2026-01-01-old-change"));
    expect(screen.getByText("tasks.md")).toBeTruthy();
  });

  it("opens an artifact via openPreviewTab on click", async () => {
    const { useUiStore } = await import("../../state/uiStore");
    const spy = vi.spyOn(useUiStore.getState(), "openPreviewTab").mockImplementation(() => {});
    render(<ChangesTab client={makeClient(fixture)} workspaceRoot="/ws" projectPath="/ws" />);
    await waitFor(() => expect(screen.getByText("proposal.md")).toBeTruthy());
    fireEvent.click(screen.getByText("proposal.md"));
    expect(spy).toHaveBeenCalledWith(
      expect.objectContaining({
        relPath: "openspec/changes/demo-change/proposal.md",
        kind: "text",
      }),
    );
  });

  it("shows an empty hint when there are no comet artifacts", async () => {
    render(<ChangesTab client={makeClient([])} workspaceRoot="/ws" projectPath="/ws" />);
    await waitFor(() =>
      expect(screen.getByText(/没有 Comet change 产物/)).toBeTruthy(),
    );
  });

  it("keeps a load failure visible while a retry is pending", async () => {
    const listChangeArtifacts = vi.fn().mockRejectedValue(new Error("offline"));
    const client = { listChangeArtifacts } as unknown as DaemonClient;
    const { rerender } = render(<ChangesTab client={client} workspaceRoot="/ws" />);
    expect(await screen.findByText("offline")).toBeInTheDocument();

    const pendingClient = {
      listChangeArtifacts: vi.fn(() => new Promise(() => {})),
    } as unknown as DaemonClient;
    rerender(<ChangesTab client={pendingClient} workspaceRoot="/ws" />);
    expect(screen.getByText("offline")).toBeInTheDocument();
  });
});
