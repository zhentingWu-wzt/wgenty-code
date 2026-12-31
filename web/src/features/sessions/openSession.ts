import type { SessionInfo, SessionResponse } from "../../api/types";
import type { DaemonClient } from "../../api/client";
import { sessionMessagesToDisplay } from "../../agent/sessionLoad";
import { loadSessionUsage } from "../../agent/sessionUsage";
import { useSessionManager, type SessionEntry } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";

interface OpenOperation {
  signals: Set<AbortSignal | undefined>;
  promise: Promise<OpenedDaemonSession | null>;
}

const inFlight = new Map<string, OpenOperation>();

function hasLiveCaller(operation: OpenOperation): boolean {
  return [...operation.signals].some((signal) => !signal?.aborted);
}

async function loadAndHydrate(
  client: DaemonClient,
  info: SessionInfo,
  fullResponse: SessionResponse | undefined,
  operation: OpenOperation,
): Promise<OpenedDaemonSession | null> {
  const fullPromise = fullResponse
    ? Promise.resolve(fullResponse)
    : client.loadSession(info.id).catch(() => null);
  const [full, usage] = await Promise.all([fullPromise, loadSessionUsage(client, info.id)]);
  // Every caller may have unmounted while the network was in flight. Do not
  // even create a local entry in that case, let alone mutate global stores.
  if (!full || !hasLiveCaller(operation)) return null;

  // Commit synchronously: creation, hydration and origin bookkeeping cannot be
  // interleaved by a second caller. Sharing `operation` already guarantees one
  // loader per daemon id; this block also covers an entry created meanwhile.
  let entry = Object.values(useSessionManager.getState().entries).find(
    (candidate) => candidate.daemonId === info.id,
  );
  if (!entry) {
    const localId = useSessionManager.getState().createLocalSession(info.name ?? "Session", {
      id: info.id,
      daemonId: info.id,
      projectPath: info.project_path ?? null,
      // Activation belongs to each caller after the shared operation resolves.
      activate: false,
      ...(info.worktree ? { worktree: info.worktree } : {}),
    });
    entry = useSessionManager.getState().entries[localId];
  }

  for (const message of sessionMessagesToDisplay(full.messages ?? [])) {
    entry.store.getState().pushLoadedMessage(message);
  }
  if (usage) entry.store.getState().setSessionUsage(usage);
  const origin = automationSessionOrigin(full.metadata);
  setOrigin(entry.id, origin);

  return {
    entry,
    automationLabel: origin?.label ?? null,
    automationTriggeredAt: origin?.triggeredAt ?? null,
  };
}
export interface AutomationSessionOrigin {
  label: string;
  automationId: string | null;
  triggeredAt: string | null;
}

const origins = new Map<string, AutomationSessionOrigin>();

function sameOrigin(
  a: AutomationSessionOrigin | null,
  b: AutomationSessionOrigin | null,
): boolean {
  return (
    a?.label === b?.label &&
    a?.automationId === b?.automationId &&
    a?.triggeredAt === b?.triggeredAt
  );
}

function setOrigin(sessionId: string, origin: AutomationSessionOrigin | null) {
  const pruned = pruneOrigins();
  const previous = origins.get(sessionId) ?? null;
  // Reopening the same session must not churn tab-title subscribers.
  const changed = !sameOrigin(previous, origin);
  if (changed) {
    if (origin) origins.set(sessionId, origin);
    else origins.delete(sessionId);
  }
  if (pruned || changed) useUiStore.getState().bumpSessionOriginsRevision();
}

/** Origins live beside `sessionManager.entries`; drop bookkeeping for entries
 * that were closed or deleted so the Map cannot grow without bound and a
 * later session reusing the id cannot inherit a stale badge.
 *
 * Only ever called from the open/commit path — never from a render-time
 * getter, which must stay side-effect free. */
function pruneOrigins(): boolean {
  if (origins.size === 0) return false;
  const live = new Set(
    Object.values(useSessionManager.getState().entries).map((entry) => entry.id),
  );
  let changed = false;
  for (const id of [...origins.keys()]) {
    if (!live.has(id)) {
      origins.delete(id);
      changed = true;
    }
  }
  return changed;
}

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

/** Wire timestamps stay authoritative; the title uses a compact, visible form
 * rather than hiding the trigger time in a hover tooltip. */
export function formatAutomationTriggeredAt(value: string): string {
  // `triggered_at` is untrusted daemon metadata. Only the plain ASCII ISO
  // prefix has fixed offsets; anything else is shown verbatim so it can never
  // be sliced into mojibake. Mirrors the TUI `format_triggered_at`.
  // Plain-ASCII check (charCodeAt keeps this free of a control-character
  // regex, which eslint's `no-control-regex` rejects).
  const isAscii = [...value].every((char) => char.charCodeAt(0) < 0x80);
  if (value.length >= 16 && isAscii) {
    return `${value.slice(5, 7)}/${value.slice(8, 10)} ${value.slice(11, 16)}`;
  }
  return value;
}

export interface OpenDaemonSessionOptions {
  /** Reuse the full response already fetched by Automation RunHistory. */
  full?: SessionResponse;
  /** Startup restores several sessions without activating each one in turn. */
  activate?: boolean;
  /** A cancelled caller stops observing the shared load and never commits or
   * activates. Other concurrent callers may still use the same load. */
  signal?: AbortSignal;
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
  if (options.signal?.aborted) return null;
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
      setOrigin(existing.id, origin);
    }
    void loadSessionUsage(client, info.id).then((usage) => {
      if (usage && !options.signal?.aborted) existing.store.getState().setSessionUsage(usage);
    });
    return {
      entry: existing,
      automationLabel: origin?.label ?? null,
      automationTriggeredAt: origin?.triggeredAt ?? null,
    };
  }

  let operation = inFlight.get(info.id);
  if (!operation) {
    const created = {
      signals: new Set<AbortSignal | undefined>([options.signal]),
    } as OpenOperation;
    inFlight.set(info.id, created);
    created.promise = loadAndHydrate(client, info, options.full, created);
    operation = created;
  } else {
    operation.signals.add(options.signal);
  }

  try {
    const opened = await operation.promise;
    if (!opened || options.signal?.aborted) return null;
    if (activate && useSessionManager.getState().entries[opened.entry.id]) {
      useSessionManager.getState().setActive(opened.entry.id);
    }
    return opened;
  } finally {
    operation.signals.delete(options.signal);
    if (operation.signals.size === 0 && inFlight.get(info.id) === operation) {
      inFlight.delete(info.id);
    }
  }
}
