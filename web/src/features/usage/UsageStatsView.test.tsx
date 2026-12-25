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

describe("UsageStatsView", () => {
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
