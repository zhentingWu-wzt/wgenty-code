import type { DaemonClient } from "../api/client";
import type { UsageAggregate } from "../api/types";

/**
 * Load a session's cumulative usage from the daemon ledger. Returns null on
 * transport/parse failure so restoring a session still succeeds when usage is
 * temporarily unavailable.
 */
export async function loadSessionUsage(
  client: Pick<DaemonClient, "getUsageSummary">,
  sessionId: string,
): Promise<UsageAggregate | null> {
  try {
    const summary = await client.getUsageSummary({ session_id: sessionId });
    return summary?.totals ?? null;
  } catch {
    return null;
  }
}
