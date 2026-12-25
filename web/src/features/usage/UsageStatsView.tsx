import { useEffect, useMemo, useState } from "react";
import type { DaemonClient } from "../../api/client";
import type { UsageAggregate, UsageGroupBy, UsageSummary } from "../../api/types";
import { formatUsageCost } from "./usageFormat";

export type UsageDimension = "total" | "provider" | "model" | "session";

const DIMENSIONS: { id: UsageDimension; label: string; groupBy: UsageGroupBy }[] = [
  { id: "total", label: "Total", groupBy: "none" },
  { id: "provider", label: "Provider", groupBy: "provider" },
  { id: "model", label: "Model", groupBy: "model" },
  { id: "session", label: "Session", groupBy: "session" },
];

function formatInt(n: number): string {
  return n.toLocaleString();
}

function Metric({ label, value }: { label: string; value: string | number }) {
  return (
    <div className="flex min-w-[96px] flex-col rounded-sm border border-border p-2">
      <span className="text-[11px] text-muted-foreground">{label}</span>
      <span className="text-[15px] font-semibold tabular-nums">
        {typeof value === "number" ? formatInt(value) : value}
      </span>
    </div>
  );
}

function AggregateMetrics({ agg }: { agg: UsageAggregate }) {
  return (
    <div className="flex flex-wrap gap-2">
      <Metric label="Calls" value={agg.calls} />
      <Metric label="Total tokens" value={agg.total_tokens} />
      <Metric label="Input tokens" value={agg.input_tokens} />
      <Metric label="Output tokens" value={agg.output_tokens} />
      <Metric label="Cache read" value={agg.cache_read_tokens} />
      <Metric label="Cache write" value={agg.cache_write_tokens} />
      <div className="flex min-w-[96px] flex-col rounded-sm border border-border p-2">
        <span className="text-[11px] text-muted-foreground">Cost</span>
        <span
          className="text-[15px] font-semibold tabular-nums"
          title={
            agg.cost_usd === null
              ? `Unknown pricing for ${agg.unknown_cost_calls} call(s)`
              : "Known cost"
          }
        >
          {formatUsageCost(agg.cost_usd)}
        </span>
        {agg.unknown_cost_calls > 0 && (
          <span className="text-[10px] text-muted-foreground">
            {agg.unknown_cost_calls} unknown
          </span>
        )}
      </div>
    </div>
  );
}

export function UsageStatsView({
  client,
  onClose,
}: {
  client: Pick<DaemonClient, "getUsageSummary">;
  onClose?: () => void;
}) {
  const [dimension, setDimension] = useState<UsageDimension>("total");
  const [since, setSince] = useState("");
  const [until, setUntil] = useState("");
  const [summary, setSummary] = useState<UsageSummary | null>(null);

  const groupBy = useMemo(
    () => DIMENSIONS.find((d) => d.id === dimension)?.groupBy ?? "none",
    [dimension],
  );
  const request = useMemo(
    () => ({ client, groupBy, since, until }),
    [client, groupBy, since, until],
  );
  const [result, setResult] = useState<{
    request: typeof request;
    error: string | null;
  } | null>(null);
  const loading = result?.request !== request;
  const error = loading ? null : result.error;

  if (result !== null && result.request !== request) {
    setResult(null);
  }

  useEffect(() => {
    let cancelled = false;
    client
      .getUsageSummary({
        group_by: groupBy,
        ...(since ? { since } : {}),
        ...(until ? { until } : {}),
      })
      .then((res) => {
        if (cancelled) return;
        setSummary(res);
        setResult({ request, error: null });
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        setResult({ request, error: e instanceof Error ? e.message : String(e) });
      });
    return () => {
      cancelled = true;
    };
  }, [client, groupBy, since, until, request]);

  return (
    <div className="flex h-full flex-col overflow-y-auto p-4">
      <div className="flex items-center gap-2">
        <h1 className="text-[16px] font-semibold">Usage statistics</h1>
        {onClose && (
          <button
            type="button"
            className="ml-auto rounded-sm px-2 py-1 text-[12px] text-muted-foreground hover:bg-accent"
            onClick={onClose}
          >
            Back to chat
          </button>
        )}
      </div>

      <div className="mt-3 flex flex-wrap items-end gap-3">
        <div className="flex gap-1" role="tablist" aria-label="Usage dimension">
          {DIMENSIONS.map((d) => (
            <button
              key={d.id}
              type="button"
              role="tab"
              aria-selected={dimension === d.id}
              className={
                "rounded-sm px-2 py-1 text-[12px] " +
                (dimension === d.id
                  ? "bg-sidebar-accent text-foreground"
                  : "text-muted-foreground hover:bg-accent")
              }
              onClick={() => setDimension(d.id)}
            >
              {d.label}
            </button>
          ))}
        </div>
        <label className="flex flex-col text-[11px] text-muted-foreground">
          Since
          <input
            aria-label="Since"
            type="date"
            value={since}
            onChange={(e) => setSince(e.target.value)}
            className="rounded-sm border border-border bg-background px-2 py-1 text-[12px] text-foreground"
          />
        </label>
        <label className="flex flex-col text-[11px] text-muted-foreground">
          Until
          <input
            aria-label="Until"
            type="date"
            value={until}
            onChange={(e) => setUntil(e.target.value)}
            className="rounded-sm border border-border bg-background px-2 py-1 text-[12px] text-foreground"
          />
        </label>
      </div>

      <div className="mt-4 flex flex-col gap-4">
        {error && <div className="text-[12px] text-danger">Failed to load usage: {error}</div>}
        {!error && loading && !summary && (
          <div className="text-[12px] text-muted-foreground">Loading usage…</div>
        )}
        {summary && (
          <>
            <section>
              <h2 className="mb-1 text-[12px] font-medium text-muted-foreground">Totals</h2>
              <AggregateMetrics agg={summary.totals} />
            </section>

            {summary.totals.calls === 0 ? (
              <div className="rounded-sm border border-dashed border-border p-4 text-[12px] text-muted-foreground">
                No usage recorded for this filter yet.
              </div>
            ) : (
              dimension !== "total" && (
                <section className="overflow-x-auto">
                  <h2 className="mb-1 text-[12px] font-medium text-muted-foreground">
                    By {dimension}
                  </h2>
                  <table className="w-full text-left text-[12px]">
                    <thead className="text-muted-foreground">
                      <tr>
                        <th className="py-1 pr-3 font-medium">{dimension}</th>
                        <th className="py-1 pr-3 text-right font-medium">Calls</th>
                        <th className="py-1 pr-3 text-right font-medium">Input</th>
                        <th className="py-1 pr-3 text-right font-medium">Output</th>
                        <th className="py-1 pr-3 text-right font-medium">Total</th>
                        <th className="py-1 text-right font-medium">Cost</th>
                      </tr>
                    </thead>
                    <tbody>
                      {summary.groups.map((g) => (
                        <tr key={g.key} className="border-t border-border">
                          <td className="py-1 pr-3 font-mono">{g.key}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">
                            {formatInt(g.aggregate.calls)}
                          </td>
                          <td className="py-1 pr-3 text-right tabular-nums">
                            {formatInt(g.aggregate.input_tokens)}
                          </td>
                          <td className="py-1 pr-3 text-right tabular-nums">
                            {formatInt(g.aggregate.output_tokens)}
                          </td>
                          <td className="py-1 pr-3 text-right tabular-nums">
                            {formatInt(g.aggregate.total_tokens)}
                          </td>
                          <td className="py-1 text-right tabular-nums">
                            {formatUsageCost(g.aggregate.cost_usd)}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </section>
              )
            )}
          </>
        )}
      </div>
    </div>
  );
}
