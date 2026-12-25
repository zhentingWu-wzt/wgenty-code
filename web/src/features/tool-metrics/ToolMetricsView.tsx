import { useEffect, useMemo, useState } from "react";
import type { DaemonClient } from "../../api/client";
import type { ToolMetricsSummary, ToolCallTotals } from "../../api/types";

/** Percentage display; em dash when the set is empty. */
function formatRate(rate: number | null): string {
  return rate === null ? "—" : `${(rate * 100).toFixed(1)}%`;
}

function formatMs(ms: number): string {
  if (ms >= 1000) return `${(ms / 1000).toFixed(1)}s`;
  return `${Math.round(ms)}ms`;
}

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

function TotalsMetrics({ totals }: { totals: ToolCallTotals }) {
  return (
    <div className="flex flex-wrap gap-2">
      <Metric label="Calls" value={totals.calls} />
      <Metric label="Success rate" value={formatRate(totals.success_rate)} />
      <Metric label="Failed" value={totals.failures} />
      <Metric label="Command failures" value={totals.command_failures} />
      <Metric label="Denied" value={totals.denials} />
      <Metric label="Avg latency" value={formatMs(totals.avg_duration_ms)} />
      <Metric label="P50" value={formatMs(totals.p50_duration_ms)} />
      <Metric label="P95" value={formatMs(totals.p95_duration_ms)} />
      <Metric label="Max" value={formatMs(totals.max_duration_ms)} />
    </div>
  );
}

export function ToolMetricsView({
  client,
  onClose,
}: {
  client: Pick<DaemonClient, "getToolMetricsSummary">;
  onClose?: () => void;
}) {
  const [since, setSince] = useState("");
  const [until, setUntil] = useState("");
  const [tool, setTool] = useState("");
  const [failuresOnly, setFailuresOnly] = useState(false);
  const [summary, setSummary] = useState<ToolMetricsSummary | null>(null);
  const request = useMemo(
    () => ({ client, since, until, tool, failuresOnly }),
    [client, since, until, tool, failuresOnly],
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
      .getToolMetricsSummary({
        ...(since ? { since } : {}),
        ...(until ? { until } : {}),
        ...(tool ? { tool } : {}),
        ...(failuresOnly ? { failures_only: true } : {}),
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
  }, [client, since, until, tool, failuresOnly, request]);

  return (
    <div className="flex h-full flex-col overflow-y-auto p-4">
      <div className="flex items-center gap-2">
        <h1 className="text-[16px] font-semibold">Tool-call monitoring</h1>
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
        <label className="flex flex-col text-[11px] text-muted-foreground">
          Tool
          <input
            aria-label="Tool"
            type="text"
            placeholder="file_edit"
            value={tool}
            onChange={(e) => setTool(e.target.value)}
            className="rounded-sm border border-border bg-background px-2 py-1 text-[12px] text-foreground"
          />
        </label>
        <label className="flex items-center gap-1 text-[12px] text-muted-foreground">
          <input
            aria-label="Failures only"
            type="checkbox"
            checked={failuresOnly}
            onChange={(e) => setFailuresOnly(e.target.checked)}
          />
          Failures only
        </label>
      </div>

      <div className="mt-4 flex flex-col gap-4">
        {error && <div className="text-[12px] text-danger">Failed to load tool metrics: {error}</div>}
        {!error && loading && !summary && (
          <div className="text-[12px] text-muted-foreground">Loading tool metrics…</div>
        )}
        {summary && (
          <>
            <section>
              <h2 className="mb-1 text-[12px] font-medium text-muted-foreground">Totals</h2>
              <TotalsMetrics totals={summary.totals} />
            </section>

            {summary.totals.calls === 0 ? (
              <div className="rounded-sm border border-dashed border-border p-4 text-[12px] text-muted-foreground">
                No tool calls recorded for this filter yet.
              </div>
            ) : (
              <>
                <section className="overflow-x-auto">
                  <h2 className="mb-1 text-[12px] font-medium text-muted-foreground">By tool</h2>
                  <table className="w-full text-left text-[12px]">
                    <thead className="text-muted-foreground">
                      <tr>
                        <th className="py-1 pr-3 font-medium">Tool</th>
                        <th className="py-1 pr-3 font-medium">Source</th>
                        <th className="py-1 pr-3 text-right font-medium">Calls</th>
                        <th className="py-1 pr-3 text-right font-medium">Rate</th>
                        <th className="py-1 pr-3 text-right font-medium">Fail</th>
                        <th className="py-1 pr-3 text-right font-medium">Cmd fail</th>
                        <th className="py-1 pr-3 text-right font-medium">Denied</th>
                        <th className="py-1 pr-3 text-right font-medium">P50</th>
                        <th className="py-1 pr-3 text-right font-medium">P95</th>
                        <th className="py-1 text-right font-medium">Max</th>
                        <th className="py-1 pl-3 font-medium">Command heads</th>
                      </tr>
                    </thead>
                    <tbody>
                      {summary.tools.map((g) => (
                        <tr key={`${g.tool_source}:${g.tool_name}`} className="border-t border-border">
                          <td className="py-1 pr-3 font-mono">{g.tool_name}</td>
                          <td className="py-1 pr-3 text-muted-foreground">{g.tool_source}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">{formatInt(g.calls)}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">{formatRate(g.success_rate)}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">{formatInt(g.failures)}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">{formatInt(g.command_failures)}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">{formatInt(g.denials)}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">{formatMs(g.p50_duration_ms)}</td>
                          <td className="py-1 pr-3 text-right tabular-nums">{formatMs(g.p95_duration_ms)}</td>
                          <td className="py-1 text-right tabular-nums">{formatMs(g.max_duration_ms)}</td>
                          <td className="py-1 pl-3 font-mono text-muted-foreground">
                            {g.command_heads.length === 0
                              ? "—"
                              : g.command_heads.map(([head, n]) => `${head} (${n})`).join(", ")}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </section>

                {summary.failure_reasons.length > 0 && (
                  <section className="overflow-x-auto">
                    <h2 className="mb-1 text-[12px] font-medium text-muted-foreground">
                      Top failure reasons
                    </h2>
                    <table className="w-full text-left text-[12px]">
                      <thead className="text-muted-foreground">
                        <tr>
                          <th className="py-1 pr-3 font-medium">Category</th>
                          <th className="py-1 pr-3 font-medium">Error code</th>
                          <th className="py-1 pr-3 font-medium">Tool</th>
                          <th className="py-1 text-right font-medium">Count</th>
                        </tr>
                      </thead>
                      <tbody>
                        {summary.failure_reasons.map((b, i) => (
                          <tr key={`${b.category}:${b.error_code ?? ""}:${b.tool_name ?? ""}:${i}`} className="border-t border-border">
                            <td className="py-1 pr-3 font-mono">{b.category}</td>
                            <td className="py-1 pr-3 font-mono text-muted-foreground">{b.error_code ?? "—"}</td>
                            <td className="py-1 pr-3 font-mono">{b.tool_name ?? "*"}</td>
                            <td className="py-1 text-right tabular-nums">{formatInt(b.count)}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </section>
                )}

                {summary.timeouts.count > 0 && (
                  <section className="overflow-x-auto">
                    <h2 className="mb-1 text-[12px] font-medium text-muted-foreground">
                      Timeouts ({formatInt(summary.timeouts.count)})
                    </h2>
                    <table className="w-full text-left text-[12px]">
                      <thead className="text-muted-foreground">
                        <tr>
                          <th className="py-1 pr-3 font-medium">Tool</th>
                          <th className="py-1 text-right font-medium">Duration</th>
                        </tr>
                      </thead>
                      <tbody>
                        {summary.timeouts.top.map((t, i) => (
                          <tr key={`${t.tool_name}:${t.duration_ms}:${i}`} className="border-t border-border">
                            <td className="py-1 pr-3 font-mono">{t.tool_name}</td>
                            <td className="py-1 text-right tabular-nums">{formatMs(t.duration_ms)}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </section>
                )}

                {summary.oversized_outputs.count > 0 && (
                  <section className="overflow-x-auto">
                    <h2 className="mb-1 text-[12px] font-medium text-muted-foreground">
                      Oversized outputs (&gt;1MB) ({formatInt(summary.oversized_outputs.count)})
                    </h2>
                    <table className="w-full text-left text-[12px]">
                      <thead className="text-muted-foreground">
                        <tr>
                          <th className="py-1 pr-3 font-medium">Tool</th>
                          <th className="py-1 text-right font-medium">Count</th>
                        </tr>
                      </thead>
                      <tbody>
                        {summary.oversized_outputs.by_tool.map(([tool, n], i) => (
                          <tr key={`${tool}:${i}`} className="border-t border-border">
                            <td className="py-1 pr-3 font-mono">{tool}</td>
                            <td className="py-1 text-right tabular-nums">{formatInt(n)}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </section>
                )}
              </>
            )}
          </>
        )}
      </div>
    </div>
  );
}
