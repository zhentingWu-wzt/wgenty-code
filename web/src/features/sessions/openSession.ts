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
  const origin = sessionOrigin(full.metadata);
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

/** A connector chat origin additionally knows the platform and chat id that
 * produced the session. Display-only, like the automation badge. */
export interface ConnectorSessionOrigin extends AutomationSessionOrigin {
  platform: string;
  chatId: string | null;
}

/** Anything the tab bar can render as an origin badge. */
export type SessionOrigin = AutomationSessionOrigin | ConnectorSessionOrigin;

const origins = new Map<string, SessionOrigin>();

/** Every field the tab bar renders — or could render later — is compared, so
 * reopening the same session does not churn title subscribers while a genuine
 * change (e.g. a new automation `triggered_at`) still refreshes them. */
function sameOrigin(a: SessionOrigin | null, b: SessionOrigin | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  const aConnector = "platform" in a ? a : null;
  const bConnector = "platform" in b ? b : null;
  return (
    a.label === b.label &&
    a.automationId === b.automationId &&
    a.triggeredAt === b.triggeredAt &&
    aConnector?.platform === bConnector?.platform &&
    aConnector?.chatId === bConnector?.chatId
  );
}

function setOrigin(sessionId: string, origin: SessionOrigin | null) {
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

/** Chat-id suffix shown in the badge: the last 8 characters, matching the
 * session name the connector itself minted (`tail_chars(chat_id, 8)`). */
const CONNECTOR_CHAT_TAIL = 8;

function platformLabel(platform: string): string {
  return platform.charAt(0).toUpperCase() + platform.slice(1);
}

/** Connector-created sessions are tagged `origin = "connector:<platform>"` with
 * `connector_chat` (and optional `connector_thread`). Display-only: anything
 * unrecognised stays an ordinary session, so old responses keep working. */
export function connectorSessionOrigin(
  metadata: Record<string, unknown> | undefined,
): ConnectorSessionOrigin | null {
  const origin = metadataString(metadata, "origin");
  if (!origin?.startsWith("connector:")) return null;
  const platform = origin.slice("connector:".length);
  if (!platform) return null;
  const chatId = metadataString(metadata, "connector_chat");
  const tail = chatId ? chatId.slice(-CONNECTOR_CHAT_TAIL) : "";
  return {
    label: `${platformLabel(platform)}${tail ? ` · ${tail}` : ""}`,
    automationId: null,
    triggeredAt: null,
    platform,
    chatId,
  };
}

/** The single entry point for "what is this session's origin?" — automation
 * runs and connector chats are both display-only daemon metadata; everything
 * else is an ordinary session. */
function sessionOrigin(metadata: Record<string, unknown> | undefined): SessionOrigin | null {
  return automationSessionOrigin(metadata) ?? connectorSessionOrigin(metadata);
}

/** Named for the automation badge it started as; it now returns either origin
 * kind because the tab bar only consumes `label` / `triggeredAt`. */
export function getAutomationSessionOrigin(sessionId: string): SessionOrigin | null {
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
  /** Tab-title origin badge. Despite the name it now carries either an
   * automation ("Automation · standup") or a connector ("Feishu · 34567890")
   * origin; the field is kept so existing consumers need no change. */
  automationLabel: string | null;
  /** Automation runs only — connector origins have no trigger time. */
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
        ? sessionOrigin(options.full.metadata)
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
