import type { DaemonClient } from "../../api/client";
import type { SessionInfo, SessionResponse } from "../../api/types";
import { sessionMessagesToDisplay } from "../../agent/sessionLoad";
import { loadSessionUsage } from "../../agent/sessionUsage";
import { useSessionManager, type SessionEntry } from "../../state/sessionManager";

export interface AutomationSessionOrigin {
  label: string;
  automationId: string | null;
  triggeredAt: string | null;
}

const origins = new Map<string, AutomationSessionOrigin>();

function metadataString(metadata: Record<string, unknown> | undefined, key: string): string | null {
  const value = metadata?.[key];
  return typeof value === "string" && value.length > 0 ? value : null;
}

/** Session origin is display-only daemon metadata. Unknown fields and older
 * responses without metadata deliberately remain ordinary sessions. */
export function automationSessionOrigin(
  metadata: Record<string, unknown> | undefined,
): AutomationSessionOrigin | null {
  if (metadata?.origin !== "automation") return null;
  const name = metadataString(metadata, "automation_name");
  const automationId = metadataString(metadata, "automation_id");
  return {
    label: `Automation${name ? ` · ${name}` : automationId ? ` · ${automationId}` : ""}`,
    automationId,
    triggeredAt: metadataString(metadata, "triggered_at"),
  };
}

export function automationSessionLabel(
  metadata: Record<string, unknown> | undefined,
): string | null {
  return automationSessionOrigin(metadata)?.label ?? null;
}

export function getAutomationSessionOrigin(sessionId: string): AutomationSessionOrigin | null {
  return origins.get(sessionId) ?? null;
}

export interface OpenDaemonSessionOptions {
  /** Reuse the full response already fetched by Automation RunHistory. */
  full?: SessionResponse;
  /** Startup restores several sessions without activating each one in turn. */
  activate?: boolean;
}

export interface OpenedDaemonSession {
  entry: SessionEntry;
  automationLabel: string | null;
  automationTriggeredAt: string | null;
}

/** Shared open/restore path for SessionsPanel, ProjectTree, App startup and
 * Automation RunHistory. The daemon response remains authoritative for
 * messages and provenance; the summary supplies project/worktree grouping. */
export async function openDaemonSession(
  client: DaemonClient,
  info: SessionInfo,
  options: OpenDaemonSessionOptions = {},
): Promise<OpenedDaemonSession | null> {
  const activate = options.activate !== false;
  const manager = useSessionManager.getState();
  const existing = Object.values(manager.entries).find((entry) => entry.daemonId === info.id);

  if (existing) {
    if (activate) manager.setActive(existing.id);
    // RunHistory already fetched the full response, but the existing entry is
    // still authoritative for its live transcript: never append hydration a
    // second time when a user reopens an automation session. An absent full
    // response also must not clear a previously restored source badge.
    const origin =
      options.full !== undefined
        ? automationSessionOrigin(options.full.metadata)
        : getAutomationSessionOrigin(existing.id);
    if (options.full !== undefined) {
      if (origin) origins.set(existing.id, origin);
      else origins.delete(existing.id);
    }
    void loadSessionUsage(client, info.id).then((usage) => {
      if (usage) existing.store.getState().setSessionUsage(usage);
    });
    return {
      entry: existing,
      automationLabel: origin?.label ?? null,
      automationTriggeredAt: origin?.triggeredAt ?? null,
    };
  }

  const fullPromise = options.full
    ? Promise.resolve(options.full)
    : client.loadSession(info.id).catch(() => null);
  const [full, usage] = await Promise.all([fullPromise, loadSessionUsage(client, info.id)]);
  if (!full) return null;

  let entry = Object.values(useSessionManager.getState().entries).find(
    (candidate) => candidate.daemonId === info.id,
  );
  if (!entry) {
    const localId = useSessionManager.getState().createLocalSession(info.name ?? "Session", {
      id: info.id,
      daemonId: info.id,
      projectPath: info.project_path ?? null,
      activate,
      ...(info.worktree ? { worktree: info.worktree } : {}),
    });
    entry = useSessionManager.getState().entries[localId];
  } else if (activate) {
    useSessionManager.getState().setActive(entry.id);
  }

  for (const message of sessionMessagesToDisplay(full.messages ?? [])) {
    entry.store.getState().pushLoadedMessage(message);
  }
  if (usage) entry.store.getState().setSessionUsage(usage);
  const origin = automationSessionOrigin(full.metadata);
  if (origin) origins.set(entry.id, origin);
  else origins.delete(entry.id);

  return {
    entry,
    automationLabel: origin?.label ?? null,
    automationTriggeredAt: origin?.triggeredAt ?? null,
  };
}
