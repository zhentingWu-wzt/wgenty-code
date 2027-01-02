import { useCallback, useEffect, useRef, useState } from "react";
import type { DaemonClient } from "../../api/client";
import type {
  ConnectorAuditRecord,
  ConnectorListResponse,
  ConnectorStatus,
  GlobalEvent,
} from "../../api/types";
import { wsChannel } from "../../api/wsChannel";
import { Button } from "../../components/ui/button";

/** Rows requested from the audit endpoint — mirrors the daemon's own default. */
const AUDIT_LIMIT = 20;

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** Localized timestamp; the wire sends RFC3339 UTC. */
function formatTime(value: string | null): string {
  if (!value) return "—";
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString();
}

/** Ids and digests are only context hints in this table — 8 chars is plenty. */
function short(value: string | null | undefined): string {
  if (!value) return "—";
  return value.length > 8 ? value.slice(0, 8) : value;
}

/** Status badge: connected / connecting (enabled but not live) / not enabled. */
function badgeFor(connector: ConnectorStatus): { label: string; className: string } {
  if (!connector.enabled) {
    return { label: "not enabled", className: "border-border text-muted-foreground" };
  }
  if (connector.connected) {
    return {
      label: "connected",
      className: "border-success/50 bg-success/10 text-success",
    };
  }
  return { label: "connecting", className: "border-border bg-muted/40 text-muted-foreground" };
}

interface ConnectorPanelProps {
  client: DaemonClient;
}

/** IM connector management is a daemon-backed view: the browser never infers
 *  enable/live state, it re-reads it (`listConnectors` + audit) on every change
 *  broadcast, on reconnect, and after each successful PUT. */
export function ConnectorPanel({ client }: ConnectorPanelProps) {
  const [connectors, setConnectors] = useState<ConnectorStatus[] | null>(null);
  const [audit, setAudit] = useState<ConnectorAuditRecord[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busyPlatform, setBusyPlatform] = useState<string | null>(null);
  const mounted = useRef(true);
  const generation = useRef(0);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const loadAudit = useCallback(
    async (platform: string): Promise<void> => {
      const response = await client.getConnectorAudit(platform, AUDIT_LIMIT);
      if (mounted.current) setAudit(response.records);
    },
    [client],
  );

  /** Apply one `GET /connectors` answer plus the audit of its first platform.
   *  The audit platform comes from the list (never hard-coded); a stale answer
   *  (superseded generation) is dropped so rapid refreshes cannot interleave. */
  const applyList = useCallback(
    async (response: ConnectorListResponse, request: number): Promise<void> => {
      if (!mounted.current || request !== generation.current) return;
      setConnectors(response.connectors);
      setError(null);
      const platform = response.connectors[0]?.platform;
      if (!platform) {
        setAudit([]);
        return;
      }
      const records = await client.getConnectorAudit(platform, AUDIT_LIMIT);
      if (!mounted.current || request !== generation.current) return;
      setAudit(records.records);
    },
    [client],
  );

  const reportLoadError = useCallback((loadError: unknown, request: number): void => {
    if (mounted.current && request === generation.current) setError(errorText(loadError));
  }, []);

  /** Re-read desired + live state, then the audit of the first platform. The
   *  audit platform comes from the list (never hard-coded). */
  const refresh = useCallback(async (): Promise<void> => {
    const request = ++generation.current;
    try {
      const response = await client.listConnectors();
      await applyList(response, request);
    } catch (loadError) {
      reportLoadError(loadError, request);
    }
  }, [applyList, client, reportLoadError]);

  useEffect(() => {
    // 首次加载走 promise 链（同 AutomationsPanel 范式）：effect 体内不同步
    // 触发 setState，避免一轮额外的级联渲染。
    const request = ++generation.current;
    client
      .listConnectors()
      .then((response) => applyList(response, request))
      .catch((loadError) => reportLoadError(loadError, request));
    const seen = new Set<number>();
    const unsubscribe = wsChannel.subscribeGlobal((event: GlobalEvent) => {
      if (event.kind !== "config_changed" || seen.has(event.seq)) return;
      seen.add(event.seq);
      void refresh();
    });
    const unsubReconnected = wsChannel.onReconnected(() => void refresh());
    return () => {
      unsubscribe();
      unsubReconnected();
    };
  }, [applyList, client, refresh, reportLoadError]);

  /** Flip the daemon-persisted flag. No optimistic update: on failure the
   *  switch keeps showing the last state the daemon confirmed. */
  const toggle = async (connector: ConnectorStatus): Promise<void> => {
    setBusyPlatform(connector.platform);
    setError(null);
    try {
      const next = await client.putConnector(connector.platform, !connector.enabled);
      if (!mounted.current) return;
      setConnectors((prev) =>
        (prev ?? []).map((item) => (item.platform === next.platform ? next : item)),
      );
      // The audit table always belongs to the list's first platform: toggling
      // another row must refresh that table, not swap in a different log.
      await loadAudit(connectors?.[0]?.platform ?? connector.platform);
    } catch (updateError) {
      if (mounted.current)
        setError(`Failed to update ${connector.platform}: ${errorText(updateError)}`);
    } finally {
      if (mounted.current) setBusyPlatform(null);
    }
  };

  return (
    <div className="mx-auto flex w-full max-w-5xl flex-col gap-3 p-3 sm:p-5">
      <header className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h1 className="text-lg font-semibold">Connectors</h1>
          <p className="text-[12px] text-muted-foreground">
            IM platform status, enable switches, and the latest inbound audit rows.
          </p>
        </div>
        <Button type="button" variant="outline" size="sm" onClick={() => void refresh()}>
          Refresh
        </Button>
      </header>

      {error && (
        <div
          role="alert"
          className="rounded-md border border-destructive/50 p-3 text-[13px] text-danger"
        >
          {error}
        </div>
      )}

      {!connectors ? (
        !error && (
          <div role="status" className="p-3 text-[13px] text-muted-foreground">
            Loading connectors…
          </div>
        )
      ) : connectors.length === 0 ? (
        <div className="rounded-md border border-dashed border-border p-5 text-center text-[13px] text-muted-foreground">
          No connectors are configured.
        </div>
      ) : (
        <ul className="flex flex-col gap-2" aria-label="Connectors">
          {connectors.map((connector) => {
            const badge = badgeFor(connector);
            return (
              <li
                key={connector.platform}
                className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-border bg-card p-3"
              >
                <div className="min-w-0">
                  <div className="flex flex-wrap items-center gap-2">
                    <h2 className="text-[14px] font-semibold">{connector.platform}</h2>
                    <span
                      className={`rounded-sm border px-1.5 py-0.5 text-[11px] ${badge.className}`}
                    >
                      {badge.label}
                    </span>
                    <span className="text-[11px] text-muted-foreground">
                      reconnects: {connector.reconnects}
                    </span>
                    <span className="text-[11px] text-muted-foreground">
                      last event: {formatTime(connector.last_event_at)}
                    </span>
                  </div>
                  {connector.last_error && (
                    <p className="mt-1 text-[11px] text-muted-foreground">{connector.last_error}</p>
                  )}
                </div>
                <button
                  type="button"
                  role="switch"
                  aria-checked={connector.enabled}
                  aria-label={`Enable ${connector.platform}`}
                  disabled={busyPlatform === connector.platform}
                  onClick={() => void toggle(connector)}
                  className={`relative h-5 w-9 shrink-0 rounded-full border border-border transition-colors focus-visible:outline-2 focus-visible:outline-ring disabled:opacity-50 ${
                    connector.enabled ? "bg-primary" : "bg-muted"
                  }`}
                >
                  <span
                    className={`absolute top-0.5 h-3.5 w-3.5 rounded-full bg-background shadow-sm transition-all ${
                      connector.enabled ? "left-[18px]" : "left-0.5"
                    }`}
                  />
                </button>
              </li>
            );
          })}
        </ul>
      )}

      <section className="flex flex-col gap-2">
        <h2 className="text-[14px] font-semibold">Latest inbound events</h2>
        {!audit ? (
          <div role="status" className="text-[12px] text-muted-foreground">
            Loading audit…
          </div>
        ) : audit.length === 0 ? (
          <div className="rounded-md border border-dashed border-border p-4 text-[12px] text-muted-foreground">
            No inbound events yet.
          </div>
        ) : (
          <div className="overflow-x-auto rounded-md border border-border">
            <table className="w-full text-left text-[12px]">
              <thead className="text-[11px] text-muted-foreground">
                <tr>
                  <th className="px-2 py-1 font-medium">Time</th>
                  <th className="px-2 py-1 font-medium">User</th>
                  <th className="px-2 py-1 font-medium">Chat</th>
                  <th className="px-2 py-1 font-medium">Status</th>
                  <th className="px-2 py-1 font-medium">Session</th>
                  <th className="px-2 py-1 font-medium">Digest</th>
                </tr>
              </thead>
              <tbody>
                {audit.map((row, index) => (
                  <tr
                    key={`${row.received_at}:${row.user}:${index}`}
                    data-testid={`connector-audit-row-${index}`}
                    className="border-t border-border"
                  >
                    <td className="whitespace-nowrap px-2 py-1">{formatTime(row.received_at)}</td>
                    <td className="px-2 py-1">{row.user}</td>
                    <td className="px-2 py-1">{row.chat}</td>
                    <td className="px-2 py-1">{row.status}</td>
                    <td className="px-2 py-1 font-mono">{short(row.session_id)}</td>
                    <td className="px-2 py-1 font-mono">{short(row.text_digest)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>
    </div>
  );
}
