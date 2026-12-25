import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { BackgroundTaskCard } from "./BackgroundTaskCard";
import { formatMs } from "./backgroundTaskFormat";
import type { BackgroundTask } from "../../state/sessionStore";

const base = (over: Partial<BackgroundTask> = {}): BackgroundTask => ({
  task_id: "bg_1",
  command: "npm test",
  status: "running",
  startedAt: Date.now() - 5_000,
  msgId: "m1",
  ...over,
});

/** ~5s (may render as `5s` or `5.0s` depending on the sub-second sample). */
const ABOUT_5S = /^5(\.0)?s$/;

describe("BackgroundTaskCard", () => {
  it("running: shows task id, live status, elapsed and the command in prompt form", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      render(<BackgroundTaskCard task={base()} />);
      const card = screen.getByTestId("background-task-card");
      expect(card).toHaveAttribute("data-status", "running");
      expect(card).toHaveAttribute("data-task-id", "bg_1");
      expect(screen.getByText("bg_1")).toBeInTheDocument();
      expect(screen.getByText("running")).toBeInTheDocument();
      expect(screen.getByText("$")).toBeInTheDocument();
      expect(screen.getByText("npm test")).toBeInTheDocument();
      // Elapsed ticks from startedAt (5s ago); the clock primes on the first
      // macrotask, so wait for it.
      expect(await screen.findByText(ABOUT_5S)).toBeInTheDocument();
      // No exit code while running.
      expect(screen.queryByText(/^exit /)).not.toBeInTheDocument();
      // Output toggle only appears once there is output.
      expect(screen.queryByText(/output/)).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("completed: shows daemon duration, exit code and a collapsible output", async () => {
    render(
      <BackgroundTaskCard
        task={base({
          status: "completed",
          exit_code: 0,
          success: true,
          durationMs: 1_230,
          stdout: "all green\n3 passed",
        })}
      />,
    );
    expect(screen.getByTestId("background-task-card")).toHaveAttribute("data-status", "done");
    expect(screen.getByText("1.2s")).toBeInTheDocument();
    expect(screen.getByText("exit 0")).toBeInTheDocument();
    // Collapsed by default on success.
    expect(screen.queryByText(/all green/)).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: /output/ }));
    expect(screen.getByText(/all green/)).toBeInTheDocument();
    // Toggle back closed.
    await userEvent.click(screen.getByRole("button", { name: /output/ }));
    expect(screen.queryByText(/all green/)).not.toBeInTheDocument();
  });

  it("failed completion auto-expands stderr so the error is visible", () => {
    render(
      <BackgroundTaskCard
        task={base({
          status: "completed",
          exit_code: 1,
          success: false,
          durationMs: 300,
          stderr: "boom: something broke",
        })}
      />,
    );
    expect(screen.getByTestId("background-task-card")).toHaveAttribute("data-status", "failed");
    expect(screen.getByText(/boom: something broke/)).toBeInTheDocument();
    expect(screen.getByText("exit 1")).toBeInTheDocument();
  });

  it("completed live task without daemon duration keeps the last observed elapsed", async () => {
    const { rerender } = render(<BackgroundTaskCard task={base()} />);
    expect(await screen.findByText(ABOUT_5S)).toBeInTheDocument();
    rerender(
      <BackgroundTaskCard task={base({ status: "completed", exit_code: 0, success: true })} />,
    );
    // The clock stops but its last value remains as the fallback.
    expect(screen.getByText(ABOUT_5S)).toBeInTheDocument();
  });

  it("replayed receipt (never live) shows no fabricated duration", () => {
    render(
      <BackgroundTaskCard
        task={base({
          status: "completed",
          exit_code: 0,
          success: true,
          durationMs: null,
          msgId: undefined,
        })}
      />,
    );
    expect(screen.getByText("exit 0")).toBeInTheDocument();
    expect(screen.queryByText(/^0ms$/)).not.toBeInTheDocument();
    expect(screen.queryByText(ABOUT_5S)).not.toBeInTheDocument();
  });

  it("flags sandbox-bypassed commands", () => {
    render(<BackgroundTaskCard task={base({ sandbox_bypassed: true })} />);
    expect(screen.getByText("no sandbox")).toBeInTheDocument();
  });

  it("starting placeholder (no task id yet) labels itself as background/starting", () => {
    render(<BackgroundTaskCard task={base({ task_id: "", status: "starting" })} />);
    expect(screen.getByTestId("background-task-card")).toHaveAttribute("data-status", "starting");
    expect(screen.getByText("background")).toBeInTheDocument();
    expect(screen.getByText("starting")).toBeInTheDocument();
  });

  it("elapsed advances once a second while running", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      render(<BackgroundTaskCard task={base({ startedAt: Date.now() - 1_000 })} />);
      expect(await screen.findByText(/^1(\.0)?s$/)).toBeInTheDocument();
      await vi.advanceTimersByTimeAsync(2_000);
      expect(screen.getByText(/^3(\.0)?s$/)).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("formatMs", () => {
  it("formats sub-second, seconds and minutes", () => {
    expect(formatMs(250)).toBe("250ms");
    expect(formatMs(1_234)).toBe("1.2s");
    expect(formatMs(12_000)).toBe("12s");
    expect(formatMs(125_000)).toBe("2m 5s");
  });
});
