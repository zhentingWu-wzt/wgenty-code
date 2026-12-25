import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { UsageStatsView } from "./UsageStatsView";
import type { DaemonClient } from "../../api/client";
import type { UsageAggregate, UsageSummary } from "../../api/types";

function agg(over: Partial<UsageAggregate> = {}): UsageAggregate {
  return {
    calls: 2,
    input_tokens: 120,
    uncached_input_tokens: 100,
    cache_read_tokens: 20,
    cache_write_tokens: 0,
    output_tokens: 30,
    total_tokens: 150,
    cost_usd: 0.001234,
    unknown_cost_calls: 0,
    ...over,
  };
}

function mockClient(summary: UsageSummary) {
  const getUsageSummary = vi.fn().mockResolvedValue(summary);
  return {
    client: { getUsageSummary } as unknown as Pick<DaemonClient, "getUsageSummary">,
    getUsageSummary,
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

function summaryWithCalls(calls: number): UsageSummary {
  return { totals: agg({ calls }), groups: [] };
}

describe("UsageStatsView", () => {
  it("keeps a new total request pending after total to provider to total instead of reusing its old error", async () => {
    const providerRequest = deferred<UsageSummary>();
    const totalRequest = deferred<UsageSummary>();
    const getUsageSummary = vi
      .fn()
      .mockRejectedValueOnce(new Error("offline"))
      .mockImplementationOnce(() => providerRequest.promise)
      .mockImplementationOnce(() => totalRequest.promise);
    const client = { getUsageSummary } as unknown as Pick<DaemonClient, "getUsageSummary">;
    render(<UsageStatsView client={client} />);
    expect(await screen.findByText(/Failed to load usage: offline/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("tab", { name: "Provider" }));
    fireEvent.click(screen.getByRole("tab", { name: "Total" }));

    expect(getUsageSummary).toHaveBeenCalledTimes(3);
    expect(screen.queryByText(/Failed to load usage: offline/)).not.toBeInTheDocument();
    expect(screen.getByText("Loading usage…")).toBeInTheDocument();
    await act(async () => totalRequest.resolve(summaryWithCalls(2)));
    expect(await screen.findByText("Totals")).toBeInTheDocument();
  });

  it("keeps a same-key request for a new client pending instead of showing the previous error", async () => {
    const next = deferred<UsageSummary>();
    const getUsageSummary = vi.fn().mockRejectedValue(new Error("offline"));
    const firstClient = { getUsageSummary } as unknown as Pick<DaemonClient, "getUsageSummary">;
    const nextClient = {
      getUsageSummary: vi.fn(() => next.promise),
    } as unknown as Pick<DaemonClient, "getUsageSummary">;
    const { rerender } = render(<UsageStatsView client={firstClient} />);
    expect(await screen.findByText(/Failed to load usage: offline/)).toBeInTheDocument();

    rerender(<UsageStatsView client={nextClient} />);

    expect(screen.queryByText(/Failed to load usage: offline/)).not.toBeInTheDocument();
    expect(screen.getByText("Loading usage…")).toBeInTheDocument();
    await act(async () => next.resolve(summaryWithCalls(2)));
    expect(await screen.findByText("Totals")).toBeInTheDocument();
  });

  it("ignores an older same-key response that completes after the new client", async () => {
    const older = deferred<UsageSummary>();
    const latest = deferred<UsageSummary>();
    const oldClient = {
      getUsageSummary: vi.fn(() => older.promise),
    } as unknown as Pick<DaemonClient, "getUsageSummary">;
    const newClient = {
      getUsageSummary: vi.fn(() => latest.promise),
    } as unknown as Pick<DaemonClient, "getUsageSummary">;
    const { rerender } = render(<UsageStatsView client={oldClient} />);
    rerender(<UsageStatsView client={newClient} />);

    await act(async () => latest.resolve(summaryWithCalls(99)));
    expect(await screen.findByText("99")).toBeInTheDocument();
    await act(async () => older.resolve(summaryWithCalls(77)));
    expect(screen.getByText("99")).toBeInTheDocument();
    expect(screen.queryByText("77")).not.toBeInTheDocument();
  });

  it("shows loading instead of the previous summary while a new request is pending", async () => {
    const next = deferred<UsageSummary>();
    const getUsageSummary = vi
      .fn()
      .mockResolvedValueOnce(summaryWithCalls(2))
      .mockImplementationOnce(() => next.promise);
    const client = { getUsageSummary } as unknown as Pick<DaemonClient, "getUsageSummary">;
    render(<UsageStatsView client={client} />);
    expect(await screen.findByText("2")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("tab", { name: "Provider" }));

    expect(screen.getByText("Loading usage…")).toBeInTheDocument();
    expect(screen.queryByText("2")).not.toBeInTheDocument();

    await act(async () => next.resolve(summaryWithCalls(3)));
    expect(await screen.findByText("3")).toBeInTheDocument();
  });

  it("drops the previous summary when the new request fails", async () => {
    const getUsageSummary = vi
      .fn()
      .mockResolvedValueOnce(summaryWithCalls(2))
      .mockRejectedValueOnce(new Error("offline"));
    const client = { getUsageSummary } as unknown as Pick<DaemonClient, "getUsageSummary">;
    render(<UsageStatsView client={client} />);
    expect(await screen.findByText("2")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("tab", { name: "Provider" }));

    expect(await screen.findByText(/Failed to load usage: offline/)).toBeInTheDocument();
    expect(screen.queryByText("2")).not.toBeInTheDocument();
  });

  it("shows loading immediately when filters change after a failed request", async () => {
    let rejectNext!: (reason: Error) => void;
    const getUsageSummary = vi
      .fn()
      .mockRejectedValueOnce(new Error("offline"))
      .mockImplementationOnce(
        () =>
          new Promise<UsageSummary>((_, reject) => {
            rejectNext = reject;
          }),
      );
    const client = { getUsageSummary } as unknown as Pick<DaemonClient, "getUsageSummary">;
    const user = userEvent.setup();
    render(<UsageStatsView client={client} />);

    expect(await screen.findByText(/Failed to load usage: offline/)).toBeInTheDocument();
    await user.click(screen.getByRole("tab", { name: "Provider" }));
    expect(screen.getByText("Loading usage…")).toBeInTheDocument();
    await act(async () => rejectNext(new Error("offline")));
    expect(await screen.findByText(/Failed to load usage: offline/)).toBeInTheDocument();
  });

  it("renders totals and switches provider/model/session dimensions", async () => {
    const { client, getUsageSummary } = mockClient({
      totals: agg(),
      groups: [
        { key: "openai", aggregate: agg({ calls: 2 }) },
        { key: "acme", aggregate: agg({ calls: 1, cost_usd: null, unknown_cost_calls: 1 }) },
      ],
    });
    const user = userEvent.setup();
    render(<UsageStatsView client={client} />);

    expect(await screen.findByText("Totals")).toBeInTheDocument();
    expect(screen.getByText("150")).toBeInTheDocument();
    expect(getUsageSummary).toHaveBeenLastCalledWith({ group_by: "none" });

    await user.click(screen.getByRole("tab", { name: "Provider" }));
    await waitFor(() => expect(getUsageSummary).toHaveBeenLastCalledWith({ group_by: "provider" }));
    // Known cost and unknown cost are visually distinct.
    expect((await screen.findAllByText("$0.001234")).length).toBeGreaterThan(0);
    expect(screen.getAllByText("—").length).toBeGreaterThan(0);
    expect(screen.queryByText("$0.000000")).not.toBeInTheDocument();

    await user.click(screen.getByRole("tab", { name: "Model" }));
    await waitFor(() => expect(getUsageSummary).toHaveBeenLastCalledWith({ group_by: "model" }));
    await user.click(screen.getByRole("tab", { name: "Session" }));
    await waitFor(() => expect(getUsageSummary).toHaveBeenLastCalledWith({ group_by: "session" }));
  });

  it("shows an empty state and known zero cost for an empty ledger", async () => {
    const { client } = mockClient({
      totals: agg({
        calls: 0,
        input_tokens: 0,
        uncached_input_tokens: 0,
        cache_read_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        cost_usd: 0,
        unknown_cost_calls: 0,
      }),
      groups: [],
    });
    render(<UsageStatsView client={client} />);
    expect(await screen.findByText("$0.000000")).toBeInTheDocument();
    expect(screen.getByText("No usage recorded for this filter yet.")).toBeInTheDocument();
  });

  it("passes since/until time filters to the API", async () => {
    const { client, getUsageSummary } = mockClient({ totals: agg(), groups: [] });
    render(<UsageStatsView client={client} />);
    await screen.findByText("Totals");

    const since = screen.getByLabelText("Since");
    const until = screen.getByLabelText("Until");
    fireEvent.change(since, { target: { value: "2026-01-01" } });
    fireEvent.change(until, { target: { value: "2026-02-01" } });

    await waitFor(() =>
      expect(getUsageSummary).toHaveBeenLastCalledWith({
        group_by: "none",
        since: "2026-01-01",
        until: "2026-02-01",
      }),
    );
  });
});
