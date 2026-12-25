import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BackgroundTasksPanel } from "./BackgroundTasksPanel";
import { useSessionManager } from "../../state/sessionManager";
import type { BackgroundTask } from "../../state/sessionStore";
import type { DaemonClient } from "../../api/client";

afterEach(() => {
  useSessionManager.setState({ entries: {}, order: [], activeId: null });
});

/** Active session with the given background tasks pre-seeded. */
function seed(tasks: Partial<BackgroundTask>[]) {
  const id = useSessionManager.getState().createLocalSession("s1");
  useSessionManager.getState().setActive(id);
  const store = useSessionManager.getState().entries[id].store;
  for (const t of tasks) {
    if (t.status === "completed") {
      store.getState().completeBackgroundTask({
        task_id: t.task_id ?? "bg_?",
        name: t.name,
        command: t.command ?? "",
        exit_code: t.exit_code ?? 0,
        success: t.success,
        duration_ms: t.durationMs ?? null,
      });
    } else if (t.status === "cancelled") {
      store
        .getState()
        .bindBackgroundTask(t.task_id ?? "bg_?", { command: t.command ?? "", name: t.name });
      store.getState().cancelBackgroundTaskLocally(t.task_id ?? "bg_?");
    } else {
      store
        .getState()
        .bindBackgroundTask(t.task_id ?? "bg_?", { command: t.command ?? "", name: t.name });
    }
  }
  return store;
}

/** Minimal client stub: only `cancelBackgroundTask` is exercised by the panel. */
function stubClient(cancel = vi.fn().mockResolvedValue({ cancelled: true })) {
  return { cancelBackgroundTask: cancel } as unknown as DaemonClient;
}

describe("BackgroundTasksPanel", () => {
  it("splits running and completed tasks with counts, ids, commands and timing", () => {
    seed([
      { task_id: "bg_1", command: "sleep 30", status: "running" },
      {
        task_id: "bg_2",
        command: "npm test",
        status: "completed",
        exit_code: 0,
        success: true,
        durationMs: 2_500,
      },
      {
        task_id: "bg_3",
        command: "npm build",
        status: "completed",
        exit_code: 1,
        success: false,
        durationMs: 300,
      },
    ]);
    render(<BackgroundTasksPanel client={stubClient()} />);

    const rows = screen.getAllByTestId("background-task-row");
    expect(rows).toHaveLength(3);
    // Newest completed first.
    expect(rows.map((r) => r.getAttribute("data-task-id"))).toEqual(["bg_1", "bg_3", "bg_2"]);

    const running = rows[0];
    expect(within(running).getByText("bg_1")).toBeInTheDocument();
    expect(within(running).getByText("running")).toBeInTheDocument();
    // Label (line 1) and the raw command (line 2) coincide for `sleep 30`.
    expect(within(running).getAllByText("sleep 30")).toHaveLength(2);

    const failed = rows[1];
    expect(within(failed).getByText("exit 1")).toBeInTheDocument();
    expect(within(failed).getByText("300ms")).toBeInTheDocument();

    const ok = rows[2];
    expect(within(ok).getByText("exit 0")).toBeInTheDocument();
    expect(within(ok).getByText("2.5s")).toBeInTheDocument();

    expect(screen.getByText("Running")).toBeInTheDocument();
    expect(screen.getByText("Completed")).toBeInTheDocument();
  });

  it("shows empty hints when nothing is tracked", () => {
    seed([]);
    render(<BackgroundTasksPanel client={stubClient()} />);
    expect(screen.getByText("No background tasks running")).toBeInTheDocument();
    expect(screen.getByText("No completed tasks yet")).toBeInTheDocument();
  });

  it("clicking a row scrolls the timeline card into view and flashes it", async () => {
    seed([{ task_id: "bg_1", command: "ls", status: "running" }]);
    // Stand-in for the chat timeline card the panel looks up by task id.
    const card = document.createElement("div");
    card.setAttribute("data-task-id", "bg_1");
    const scrollIntoView = vi.fn();
    card.scrollIntoView = scrollIntoView;
    document.body.appendChild(card);

    render(<BackgroundTasksPanel client={stubClient()} />);
    // The row is a flex container (jump button + stop button); click the jump
    // area by targeting the task id label inside it.
    await userEvent.click(screen.getByText("bg_1"));

    expect(scrollIntoView).toHaveBeenCalledWith({ behavior: "smooth", block: "center" });
    expect(card.classList.contains("ring-2")).toBe(true);
    card.remove();
  });

  it("leads with the model-given name, else a label derived from the command", () => {
    seed([
      {
        task_id: "bg_1",
        command: "cargo test --all-features",
        name: "run unit tests",
        status: "running",
      },
      { task_id: "bg_2", command: "npm run build -- --watch", status: "running" },
    ]);
    render(<BackgroundTasksPanel client={stubClient()} />);

    const rows = screen.getAllByTestId("background-task-row");
    expect(rows[0]).toHaveAttribute("data-label", "run unit tests");
    expect(rows[1]).toHaveAttribute("data-label", "npm run build");
    // The opaque id is still visible but demoted below the purpose line.
    expect(within(rows[0]).getByText("bg_1")).toBeInTheDocument();
    expect(within(rows[1]).getByText("bg_2")).toBeInTheDocument();
  });

  it("hover shows the full command and the id since the row truncates both", () => {
    const long =
      "cargo test --all-features --release -- --nocapture --test-threads=1 " + "x".repeat(80);
    seed([{ task_id: "bg_1", command: long, status: "running" }]);
    render(<BackgroundTasksPanel client={stubClient()} />);
    const jump = screen.getByText(long, { selector: "code" }).closest("button");
    expect(jump).toHaveAttribute("title", expect.stringContaining(long));
    expect(jump).toHaveAttribute("title", expect.stringContaining("bg_1"));
  });

  it("stop button cancels the task via the daemon and marks the row cancelled", async () => {
    const cancel = vi.fn().mockResolvedValue({ cancelled: true });
    const store = seed([{ task_id: "bg_1", command: "sleep 30", status: "running" }]);
    render(<BackgroundTasksPanel client={stubClient(cancel)} />);

    const stop = screen.getByTestId("background-task-stop");
    expect(stop).toHaveAttribute("title", "停止该后台任务");
    await userEvent.click(stop);

    expect(cancel).toHaveBeenCalledWith("bg_1");
    const [task] = store.getState().backgroundTasks;
    expect(task.status).toBe("cancelled");
    // Cancelled rows leave "Running" and show under "Completed" with their
    // own label instead of a misleading exit code.
    expect(screen.getByText("cancelled")).toBeInTheDocument();
    expect(screen.getByText("No background tasks running")).toBeInTheDocument();
    expect(screen.queryByTestId("background-task-stop")).not.toBeInTheDocument();
  });

  it("a failed cancel leaves the row running (never lies about state)", async () => {
    const cancel = vi.fn().mockRejectedValue(new Error("network down"));
    const store = seed([{ task_id: "bg_1", command: "sleep 30", status: "running" }]);
    render(<BackgroundTasksPanel client={stubClient(cancel)} />);

    await userEvent.click(screen.getByTestId("background-task-stop"));

    expect(cancel).toHaveBeenCalledWith("bg_1");
    expect(store.getState().backgroundTasks[0].status).toBe("running");
    expect(screen.getByTestId("background-task-stop")).toBeInTheDocument();
  });

  it("starting placeholders have no stop button (no task id to cancel yet)", () => {
    const id = useSessionManager.getState().createLocalSession("s1");
    useSessionManager.getState().setActive(id);
    const store = useSessionManager.getState().entries[id].store;
    store.getState().startBackgroundTask({
      task_id: "",
      command: "echo hi",
      startedAt: Date.now(),
      msgId: "m1",
    });
    render(<BackgroundTasksPanel client={stubClient()} />);
    expect(screen.getByText("starting…")).toBeInTheDocument();
    expect(screen.queryByTestId("background-task-stop")).not.toBeInTheDocument();
  });
});
