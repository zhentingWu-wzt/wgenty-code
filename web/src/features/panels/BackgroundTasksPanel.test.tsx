import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BackgroundTasksPanel } from "./BackgroundTasksPanel";
import { useSessionManager } from "../../state/sessionManager";
import type { BackgroundTask } from "../../state/sessionStore";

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
        command: t.command ?? "",
        exit_code: t.exit_code ?? 0,
        success: t.success,
        duration_ms: t.durationMs ?? null,
      });
    } else {
      store.getState().bindBackgroundTask(t.task_id ?? "bg_?", { command: t.command ?? "" });
    }
  }
  return store;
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
    render(<BackgroundTasksPanel />);

    const rows = screen.getAllByTestId("background-task-row");
    expect(rows).toHaveLength(3);
    // Newest completed first.
    expect(rows.map((r) => r.getAttribute("data-task-id"))).toEqual(["bg_1", "bg_3", "bg_2"]);

    const running = rows[0];
    expect(within(running).getByText("bg_1")).toBeInTheDocument();
    expect(within(running).getByText("running")).toBeInTheDocument();
    expect(within(running).getByText("sleep 30")).toBeInTheDocument();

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
    render(<BackgroundTasksPanel />);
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

    render(<BackgroundTasksPanel />);
    await userEvent.click(screen.getByTestId("background-task-row"));

    expect(scrollIntoView).toHaveBeenCalledWith({ behavior: "smooth", block: "center" });
    expect(card.classList.contains("ring-2")).toBe(true);
    card.remove();
  });
});
