import { describe, expect, it, vi, beforeEach } from "vitest";
import { act, render, screen, fireEvent, waitFor } from "@testing-library/react";
import { ChangesTab } from "./ChangesTab";
import type { DaemonClient } from "../../api/client";
import type { ChangeArtifactsResponse } from "../../api/types";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function responseFor(change: string): ChangeArtifactsResponse {
  return { groups: [{ change, active: true, artifacts: [] }] };
}

function deferredClient(request: ReturnType<typeof deferred<ChangeArtifactsResponse>>) {
  return {
    listChangeArtifacts: vi.fn(() => request.promise),
  } as unknown as DaemonClient;
}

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

  it("ignores a stale response after the client changes", async () => {
    let rejectStale!: (reason: Error) => void;
    const staleClient = {
      listChangeArtifacts: vi.fn(
        () =>
          new Promise<ChangeArtifactsResponse>((_, reject) => {
            rejectStale = reject;
          }),
      ),
    } as unknown as DaemonClient;
    const currentClient = {
      listChangeArtifacts: vi.fn().mockResolvedValue({ groups: fixture }),
    } as unknown as DaemonClient;
    const { rerender } = render(<ChangesTab client={staleClient} workspaceRoot="/ws" />);
    rerender(<ChangesTab client={currentClient} workspaceRoot="/ws" />);
    expect(await screen.findByText("proposal.md")).toBeInTheDocument();

    await act(async () => rejectStale(new Error("stale failure")));
    expect(screen.getByText("proposal.md")).toBeInTheDocument();
    expect(screen.queryByText("stale failure")).not.toBeInTheDocument();
  });

  it("ignores an old success after a newer error and latest success, which clears the error", async () => {
    const oldest = deferred<ChangeArtifactsResponse>();
    const failed = deferred<ChangeArtifactsResponse>();
    const latest = deferred<ChangeArtifactsResponse>();
    const { rerender } = render(
      <ChangesTab client={deferredClient(oldest)} workspaceRoot="/ws" />,
    );
    rerender(<ChangesTab client={deferredClient(failed)} workspaceRoot="/ws" />);
    await act(async () => failed.reject(new Error("latest failure")));
    expect(await screen.findByText("latest failure")).toBeInTheDocument();

    rerender(<ChangesTab client={deferredClient(latest)} workspaceRoot="/ws" />);
    await act(async () => latest.resolve(responseFor("latest-groups")));
    expect(await screen.findByText("latest-groups")).toBeInTheDocument();
    expect(screen.queryByText("latest failure")).not.toBeInTheDocument();

    await act(async () => oldest.resolve(responseFor("stale-groups")));
    expect(screen.getByText("latest-groups")).toBeInTheDocument();
    expect(screen.queryByText("stale-groups")).not.toBeInTheDocument();
  });
});
