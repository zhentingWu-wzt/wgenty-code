import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { ToolMetricsView } from "./ToolMetricsView";
import type { DaemonClient } from "../../api/client";
import type { ToolCallTotals, ToolMetricsSummary } from "../../api/types";

function totals(over: Partial<ToolCallTotals> = {}): ToolCallTotals {
  return {
    calls: 12,
    successes: 9,
    failures: 2,
    denials: 1,
    command_failures: 0,
    success_rate: 0.75,
    avg_duration_ms: 120,
    p50_duration_ms: 40,
    p95_duration_ms: 1500,
    max_duration_ms: 4200,
    output_bytes: 4096,
    ...over,
  };
}

function summary(): ToolMetricsSummary {
  return {
    totals: totals(),
    tools: [
      {
        tool_name: "file_edit",
        tool_source: "builtin",
        calls: 5,
        successes: 3,
        failures: 2,
        denials: 0,
        command_failures: 0,
        success_rate: 0.6,
        avg_duration_ms: 80,
        p50_duration_ms: 30,
        p95_duration_ms: 900,
        max_duration_ms: 900,
        output_bytes: 1024,
        command_heads: [],
      },
      {
        tool_name: "execute_command",
        tool_source: "builtin",
        calls: 7,
        successes: 6,
        failures: 0,
        denials: 1,
        command_failures: 0,
        success_rate: 0.8571428571428571,
        avg_duration_ms: 1500,
        p50_duration_ms: 200,
        p95_duration_ms: 4200,
        max_duration_ms: 4200,
        output_bytes: 3072,
        command_heads: [
          ["cargo", 4],
          ["npm", 2],
        ],
      },
    ],
    failure_reasons: [
      { category: "content_mismatch", error_code: "content_not_found", tool_name: "file_edit", count: 2 },
      { category: "permission_denied", error_code: "guardian_blocked", tool_name: "execute_command", count: 1 },
    ],
    timeouts: {
      count: 1,
      top: [{ tool_name: "run_shell_command", duration_ms: 120000 }],
    },
    oversized_outputs: {
      count: 2,
      by_tool: [["run_shell_command", 2]],
    },
  };
}

function mockClient(data: ToolMetricsSummary) {
  const getToolMetricsSummary = vi.fn().mockResolvedValue(data);
  return {
    client: { getToolMetricsSummary } as unknown as Pick<DaemonClient, "getToolMetricsSummary">,
    getToolMetricsSummary,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function summaryWithCalls(calls: number): ToolMetricsSummary {
  return { ...summary(), totals: totals({ calls }) };
}

describe("ToolMetricsView", () => {
  it("keeps a new A request pending after A to B to A instead of reusing A's old error", async () => {
    const requestB = deferred<ToolMetricsSummary>();
    const requestA2 = deferred<ToolMetricsSummary>();
    const getToolMetricsSummary = vi
      .fn()
      .mockRejectedValueOnce(new Error("offline"))
      .mockImplementationOnce(() => requestB.promise)
      .mockImplementationOnce(() => requestA2.promise);
    const client = { getToolMetricsSummary } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    render(<ToolMetricsView client={client} />);
    expect(await screen.findByText(/Failed to load tool metrics: offline/)).toBeInTheDocument();

    const tool = screen.getByLabelText("Tool");
    fireEvent.change(tool, { target: { value: "other" } });
    fireEvent.change(tool, { target: { value: "" } });

    expect(getToolMetricsSummary).toHaveBeenCalledTimes(3);
    expect(screen.queryByText(/Failed to load tool metrics: offline/)).not.toBeInTheDocument();
    expect(screen.getByText("Loading tool metrics…")).toBeInTheDocument();

    await act(async () => requestA2.resolve(summary()));
    expect(await screen.findByText("Totals")).toBeInTheDocument();
  });

  it("keeps a same-key request for a new client pending instead of showing the previous error", async () => {
    const next = deferred<ToolMetricsSummary>();
    const getToolMetricsSummary = vi.fn().mockRejectedValue(new Error("offline"));
    const firstClient = { getToolMetricsSummary } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    const nextClient = {
      getToolMetricsSummary: vi.fn(() => next.promise),
    } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    const { rerender } = render(<ToolMetricsView client={firstClient} />);
    expect(await screen.findByText(/Failed to load tool metrics: offline/)).toBeInTheDocument();

    rerender(<ToolMetricsView client={nextClient} />);

    expect(screen.queryByText(/Failed to load tool metrics: offline/)).not.toBeInTheDocument();
    expect(screen.getByText("Loading tool metrics…")).toBeInTheDocument();
    await act(async () => next.resolve(summary()));
    expect(await screen.findByText("Totals")).toBeInTheDocument();
  });

  it("ignores an older same-key response that completes after the new client", async () => {
    const older = deferred<ToolMetricsSummary>();
    const latest = deferred<ToolMetricsSummary>();
    const oldClient = {
      getToolMetricsSummary: vi.fn(() => older.promise),
    } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    const newClient = {
      getToolMetricsSummary: vi.fn(() => latest.promise),
    } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    const { rerender } = render(<ToolMetricsView client={oldClient} />);
    rerender(<ToolMetricsView client={newClient} />);

    await act(async () => latest.resolve(summaryWithCalls(99)));
    expect(await screen.findByText("99")).toBeInTheDocument();
    await act(async () => older.resolve(summaryWithCalls(77)));
    expect(screen.getByText("99")).toBeInTheDocument();
    expect(screen.queryByText("77")).not.toBeInTheDocument();
  });

  it("shows loading instead of the previous summary while a new request is pending", async () => {
    const next = deferred<ToolMetricsSummary>();
    const getToolMetricsSummary = vi
      .fn()
      .mockResolvedValueOnce(summaryWithCalls(12))
      .mockImplementationOnce(() => next.promise);
    const client = { getToolMetricsSummary } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    render(<ToolMetricsView client={client} />);
    expect(await screen.findByText("12")).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("Tool"), { target: { value: "other" } });

    expect(screen.getByText("Loading tool metrics…")).toBeInTheDocument();
    expect(screen.queryByText("12")).not.toBeInTheDocument();

    await act(async () => next.resolve(summaryWithCalls(34)));
    expect(await screen.findByText("34")).toBeInTheDocument();
  });

  it("drops the previous summary when the new request fails", async () => {
    const getToolMetricsSummary = vi
      .fn()
      .mockResolvedValueOnce(summaryWithCalls(12))
      .mockRejectedValueOnce(new Error("offline"));
    const client = { getToolMetricsSummary } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    render(<ToolMetricsView client={client} />);
    expect(await screen.findByText("12")).toBeInTheDocument();

    fireEvent.change(screen.getByLabelText("Tool"), { target: { value: "other" } });

    expect(await screen.findByText(/Failed to load tool metrics: offline/)).toBeInTheDocument();
    expect(screen.queryByText("12")).not.toBeInTheDocument();
  });

  it("shows loading immediately when filters change after a failed request", async () => {
    let rejectNext!: (reason: Error) => void;
    const getToolMetricsSummary = vi
      .fn()
      .mockRejectedValueOnce(new Error("offline"))
      .mockImplementationOnce(
        () =>
          new Promise<ToolMetricsSummary>((_, reject) => {
            rejectNext = reject;
          }),
      );
    const client = { getToolMetricsSummary } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    const user = userEvent.setup();
    render(<ToolMetricsView client={client} />);

    expect(await screen.findByText(/Failed to load tool metrics: offline/)).toBeInTheDocument();
    await user.type(screen.getByLabelText("Tool"), "g");
    expect(screen.getByText("Loading tool metrics…")).toBeInTheDocument();
    await act(async () => rejectNext(new Error("offline")));
    expect(await screen.findByText(/Failed to load tool metrics: offline/)).toBeInTheDocument();
  });

  it("renders totals, per-tool latency and failure reasons", async () => {
    const { client, getToolMetricsSummary } = mockClient(summary());
    render(<ToolMetricsView client={client} />);

    expect(await screen.findByText("Totals")).toBeInTheDocument();
    expect(screen.getByText("75.0%")).toBeInTheDocument();
    expect(screen.getByText("1.5s")).toBeInTheDocument(); // totals P95
    // `file_edit` appears both in the per-tool table and the failure table.
    expect(screen.getAllByText("file_edit").length).toBeGreaterThan(0);
    expect(screen.getByText("60.0%")).toBeInTheDocument();
    expect(screen.getByText("content_not_found")).toBeInTheDocument();
    expect(screen.getByText("guardian_blocked")).toBeInTheDocument();
    // New dimensions: timeouts, oversized outputs and command heads.
    expect(screen.getByText(/Timeouts \(1\)/)).toBeInTheDocument();
    expect(screen.getByText("120.0s")).toBeInTheDocument();
    expect(screen.getByText(/Oversized outputs \(>1MB\) \(2\)/)).toBeInTheDocument();
    expect(screen.getByText("cargo (4), npm (2)")).toBeInTheDocument();
    expect(getToolMetricsSummary).toHaveBeenLastCalledWith({});
  });

  it("hides the timeout and oversized sections when there are none", async () => {
    const { client } = mockClient({
      ...summary(),
      timeouts: { count: 0, top: [] },
      oversized_outputs: { count: 0, by_tool: [] },
    });
    render(<ToolMetricsView client={client} />);

    expect(await screen.findByText("Totals")).toBeInTheDocument();
    expect(screen.queryByText(/Timeouts/)).not.toBeInTheDocument();
    expect(screen.queryByText(/Oversized outputs/)).not.toBeInTheDocument();
  });

  it("shows an empty state when no calls are recorded", async () => {
    const { client } = mockClient({
      totals: totals({
        calls: 0,
        successes: 0,
        failures: 0,
        denials: 0,
        command_failures: 0,
        success_rate: null,
        avg_duration_ms: 0,
        p50_duration_ms: 0,
        p95_duration_ms: 0,
        max_duration_ms: 0,
        output_bytes: 0,
      }),
      tools: [],
      failure_reasons: [],
      timeouts: { count: 0, top: [] },
      oversized_outputs: { count: 0, by_tool: [] },
    });
    render(<ToolMetricsView client={client} />);
    expect(await screen.findByText(/No tool calls recorded/)).toBeInTheDocument();
    expect(screen.getByText("—")).toBeInTheDocument(); // null success rate
  });

  it("applies tool, time range and failures-only filters", async () => {
    const { client, getToolMetricsSummary } = mockClient(summary());
    const user = userEvent.setup();
    render(<ToolMetricsView client={client} />);
    await screen.findByText("Totals");

    await user.type(screen.getByLabelText("Tool"), "grep");
    await waitFor(() =>
      expect(getToolMetricsSummary).toHaveBeenLastCalledWith({ tool: "grep" }),
    );

    await user.click(screen.getByLabelText("Failures only"));
    await waitFor(() =>
      expect(getToolMetricsSummary).toHaveBeenLastCalledWith({
        tool: "grep",
        failures_only: true,
      }),
    );

    await user.type(screen.getByLabelText("Since"), "2026-12-15");
    await waitFor(() =>
      expect(getToolMetricsSummary).toHaveBeenLastCalledWith({
        tool: "grep",
        failures_only: true,
        since: "2026-12-15",
      }),
    );
  });

  it("surfaces load errors", async () => {
    const getToolMetricsSummary = vi.fn().mockRejectedValue(new Error("boom"));
    const client = { getToolMetricsSummary } as unknown as Pick<DaemonClient, "getToolMetricsSummary">;
    render(<ToolMetricsView client={client} />);
    expect(await screen.findByText(/Failed to load tool metrics: boom/)).toBeInTheDocument();
  });
});
