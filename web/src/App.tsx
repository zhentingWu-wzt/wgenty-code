import { useCallback, useEffect, useRef, useState } from "react";
import { DaemonClient } from "./api/client";
import { wsChannel } from "./api/wsChannel";
import { getPlatform } from "./platform";
import {
  compactSessionTurn,
  postShellToDaemon,
  pushSessionNotice,
  runSessionTurn,
  steerQueuedInput,
  stopSessionShellCommands,
  stopSessionTurn,
} from "./agent/sessionRunner";
import { useContinuationObserver } from "./hooks/useContinuationObserver";
import { useRunReattach } from "./hooks/useRunReattach";
import { useBackgroundResults } from "./hooks/useBackgroundResults";
import { useShellOutput } from "./hooks/useShellOutput";
import { useSessionManager } from "./state/sessionManager";
import { SessionStoreContext } from "./state/sessionContext";
import { ConfirmProvider } from "./components/ui/ConfirmModal";
import { StatusBar } from "./components/StatusBar";
import { TurnStatus } from "./components/TurnStatus";
import { WelcomeView } from "./components/WelcomeView";
import { LeftSidebar } from "./components/layout/LeftSidebar";
import { SessionTabBar } from "./components/layout/SessionTabBar";
import { ChatView } from "./features/chat/ChatView";
import { Composer } from "./features/chat/Composer";
import { ModelModeChips } from "./features/chat/ModelModeChips";
import { TodoPill } from "./features/chat/TodoPill";
import { TodoPillShift } from "./features/chat/TodoPillShift";
import { PermissionModal } from "./features/permissions/PermissionModal";
import { QuestionModal } from "./features/permissions/QuestionModal";
import { CommandModal } from "./features/panels/CommandModal";
import { RightRail } from "./components/layout/RightRail";
import { ModelPanel } from "./features/panels/ModelPanel";
import { SubagentDetailPanel } from "./features/panels/SubagentDetailPanel";
import { WorkGraphDetail } from "./features/panels/WorkGraphPanel";
import { PreviewPanel } from "./features/files/PreviewPanel";
import { DiffView } from "./features/scm/DiffView";
import { AppTopbar } from "./components/layout/AppTopbar";
import type { SlashCommand } from "./components/slashCommands";
import { setSkillCommands } from "./components/slashCommands";

import { usePermissionTrace } from "./hooks/usePermissionTrace";
import {
  resolveComposerTarget,
  sendChildMessageOrReport,
  useSubagentComposerStore,
} from "./state/subagentComposerStore";
import { usePermissionModeSync } from "./hooks/usePermissionModeSync";
import { useSubagentDirectory } from "./hooks/useSubagentDirectory";
import { usePolling } from "./hooks/usePolling";
import { startUiSync } from "./state/uiSync";
import { useUiStore } from "./state/uiStore";
import { UsageStatsView } from "./features/usage/UsageStatsView";
import { ToolMetricsView } from "./features/tool-metrics/ToolMetricsView";
import { AutomationsPanel } from "./features/automations/AutomationsPanel";
import { ConnectorPanel } from "./features/connectors/ConnectorPanel";
import { openDaemonSession } from "./features/sessions/openSession";
import type { SessionInfo, SessionResponse } from "./api/types";

/** How many most-recent daemon sessions to restore into the left rail on
 *  startup (newest first) **per project** — every project re-appears with its
 *  latest history after a reload, not just whichever projects happen to own
 *  the 5 globally-newest sessions. Older sessions stay reachable via each
 *  project's "Show more" section in the ProjectTree. */
const RECENT_SESSION_LIMIT = 5;

/** Hash routes that address a global page rather than the chat shell. */
const GLOBAL_PAGE_HASHES = ["#/usage", "#/tool-metrics", "#/automations", "#/connectors"];

/**
 * App — wires the per-session agent runners to the UI stores.
 *
 * The architecture mirrors `src/tui` as a parallel thin client: this React app
 * is just another frontend over the same daemon API. The daemon owns the agent
 * loop (`POST /sessions/:id/run` runs LLM + tools + persistence server-side);
 * each `runSessionTurn` POSTs a run then subscribes to the session-event SSE
 * stream, mirroring events into the store. Sessions progress concurrently and
 * independently, and survive a browser close/reopen.
 */
export function App() {
  // One stable client for the app's lifetime. useState's lazy initializer is
  // the idiomatic way to hold a non-reactive instance (avoids reading a ref
  // during render).
  const [client] = useState(() => new DaemonClient());

  const setConnection = useSessionManager((s) => s.setConnection);
  const setContextWindow = useSessionManager((s) => s.setContextWindow);
  const activeId = useSessionManager((s) => s.activeId);

  // Active session's store. Each session keeps its own store; only the active
  // one is provided to the center pane.
  const activeStore = useSessionManager((s) => (s.activeId ? s.entries[s.activeId].store : null));

  // Unified active tab: a session id, `subagent:<nodeId>`, or
  // `preview:<absPath>`. When it's a subagent tab, the center pane shows the
  // subagent detail panel instead of the chat view (the active session store
  // stays bound for the Composer); a preview tab likewise swaps in the file
  // preview panel.
  const activeTabId = useUiStore((s) => s.activeTabId);
  // Composer is hidden under preview/diff/workgraph tabs; for a subagent tab
  // the App-level Composer sends into the child inbox. Its inline result
  // stays next to the input instead of using a transient toast, and the
  // attached key auto-hides it when the tab or active session changes.
  const composerNoticeKey = `${activeTabId ?? ""}:${activeId ?? ""}`;
  const [composerNotice, setComposerNotice] = useState<{
    key: string;
    kind: "info" | "error";
    text: string;
  } | null>(null);
  const subagentTabs = useUiStore((s) => s.subagentTabs);
  const subagentTabMeta =
    activeTabId && activeTabId.startsWith("subagent:") ? subagentTabs[activeTabId] : undefined;
  const usagePageOpen = useUiStore((s) => s.usagePageOpen);
  const setUsagePageOpen = useUiStore((s) => s.setUsagePageOpen);
  const toolMetricsPageOpen = useUiStore((s) => s.toolMetricsPageOpen);
  const setToolMetricsPageOpen = useUiStore((s) => s.setToolMetricsPageOpen);
  const automationsPageOpen = useUiStore((s) => s.automationsPageOpen);
  const setAutomationsPageOpen = useUiStore((s) => s.setAutomationsPageOpen);
  const connectorsPageOpen = useUiStore((s) => s.connectorsPageOpen);
  const setConnectorsPageOpen = useUiStore((s) => s.setConnectorsPageOpen);

  // Hash routes deep-link to global pages (and back/forward works). All four
  // page states are mutually exclusive in uiStore as well as in this hash sync.
  useEffect(() => {
    const syncFromHash = () => {
      setUsagePageOpen(window.location.hash === "#/usage");
      setToolMetricsPageOpen(window.location.hash === "#/tool-metrics");
      setAutomationsPageOpen(window.location.hash === "#/automations");
      setConnectorsPageOpen(window.location.hash === "#/connectors");
    };
    syncFromHash();
    window.addEventListener("hashchange", syncFromHash);
    return () => window.removeEventListener("hashchange", syncFromHash);
  }, [setUsagePageOpen, setToolMetricsPageOpen, setAutomationsPageOpen, setConnectorsPageOpen]);

  useEffect(() => {
    // Read the live store instead of the render closure: StrictMode re-runs
    // this effect with the same closure, where the captured page flags are
    // stale (false) even though the deep-linked hash is already correct.
    const {
      automationsPageOpen: automationsOpen,
      connectorsPageOpen: connectorsOpen,
      toolMetricsPageOpen: toolMetricsOpen,
      usagePageOpen: usageOpen,
    } = useUiStore.getState();
    const targetHash = automationsOpen
      ? "#/automations"
      : connectorsOpen
        ? "#/connectors"
        : toolMetricsOpen
          ? "#/tool-metrics"
          : usageOpen
            ? "#/usage"
            : null;
    // Always compare against the live location: a hashchange that re-derived
    // this state already put the right entry in history.
    if (window.location.hash === (targetHash ?? "")) return;
    const base = `${window.location.pathname}${window.location.search}`;
    if (targetHash) {
      window.history.pushState(null, "", `${base}${targetHash}`);
      return;
    }
    if (GLOBAL_PAGE_HASHES.includes(window.location.hash)) {
      window.history.replaceState(null, "", base);
    }
  }, [usagePageOpen, toolMetricsPageOpen, automationsPageOpen, connectorsPageOpen]);

  const openAutomationSession = useCallback(
    async (full: SessionResponse) => {
      // SessionResponse intentionally has no project_path. Recover the summary
      // when available so an opened automation session stays in its real
      // project/worktree rather than being regrouped under the main checkout.
      // A failed summary lookup is not an empty project assignment. Let the
      // existing RunHistory error surface keep the page open so the user can
      // retry rather than silently grouping this session under main.
      const summaries = await client.listSessions();
      const response = full as SessionResponse & Pick<SessionInfo, "worktree">;
      const summary = summaries.find((item) => item.id === full.id);
      if (!summary) {
        // The session exists (we just loaded its full transcript) but the
        // summary listing lost it. Continuing would leave `projectPath` null
        // and silently regroup the session under the main checkout, so fail
        // loudly instead — RunHistory turns this into a retryable alert.
        throw new Error(
          `Could not find session "${full.id}" in the session list; retry to restore its project.`,
        );
      }
      const info: SessionInfo = {
        ...summary,
        // The freshly loaded transcript is authoritative for the title and
        // message count; the summary snapshot can lag behind it.
        name: full.name ?? summary.name,
        message_count: full.messages?.length ?? summary.message_count,
        worktree: summary.worktree ?? response.worktree ?? null,
      };
      const opened = await openDaemonSession(client, info, { full });
      if (!opened) throw new Error(`Failed to open session "${full.name ?? full.id}"`);
      setAutomationsPageOpen(false);
    },
    [client, setAutomationsPageOpen],
  );

  const previewTabs = useUiStore((s) => s.previewTabs);
  const previewTabMeta =
    activeTabId && activeTabId.startsWith("preview:") ? previewTabs[activeTabId] : undefined;
  const diffTabs = useUiStore((s) => s.diffTabs);
  const diffTabMeta =
    activeTabId && activeTabId.startsWith("diff:") ? diffTabs[activeTabId] : undefined;
  const workgraphTabId = activeTabId?.startsWith("workgraph:")
    ? activeTabId.slice("workgraph:".length)
    : null;

  // Set once the startup restore below finishes (success or not); gates the
  // welcome screen so it doesn't flash before history restores.
  const [booted, setBooted] = useState(() => useSessionManager.getState().activeId !== null);

  // Bootstrap: restore the most recent daemon sessions so the left rail shows
  // real history on startup, and activate the newest one (TUI-aligned). When
  // the daemon is unreachable (e.g. browser before the user starts it) or there
  // is no history yet, boot into the welcome screen instead of creating a
  // throwaway session. Must live in an effect — creating a session during
  // render is a render-phase side effect (react-hooks purity rules).
  useEffect(() => {
    let cancelled = false;
    const controller = new AbortController();
    let selectionChanged = false;
    if (useSessionManager.getState().activeId) {
      queueMicrotask(() => {
        if (!cancelled) setBooted(true);
      });
      return () => {
        cancelled = true;
      };
    }
    const unsubscribeSelection = useSessionManager.subscribe((state, previous) => {
      if (state.activeId !== previous.activeId) selectionChanged = true;
    });
    (async () => {
      try {
        const sessions = await client.listSessions();
        if (cancelled) return;
        // Newest first per project; archived sessions stay hidden from the
        // default view (same client-side filtering as the right-rail Sessions
        // panel). Grouping by project keeps every project represented after a
        // reload instead of only the globally-newest sessions.
        const active = sessions
          .filter((s) => s.status !== "Archived")
          .sort((a, b) => b.updated_at.localeCompare(a.updated_at));
        // Per-project restore counters (project path → sessions kept so far).
        const kept = new Map<string, number>();
        const recent = active.filter((s) => {
          // Unscoped sessions (no project_path) all belong to the main
          // project — bucket them together so they share one quota.
          const key = s.project_path ?? "";
          if ((kept.get(key) ?? 0) >= RECENT_SESSION_LIMIT) return false;
          kept.set(key, (kept.get(key) ?? 0) + 1);
          return true;
        });
        if (recent.length > 0) {
          // Restore through the same helper used by the Sessions panel,
          // ProjectTree and Automation RunHistory.
          const loaded = await Promise.all(
            recent.map(async (info) => {
              const opened = await openDaemonSession(client, info, {
                activate: false,
                signal: controller.signal,
              });
              return opened?.entry.id ?? null;
            }),
          );
          if (cancelled) return;
          // Activate the newest restored session (first after the desc sort;
          // createLocalSession appends to `order`, so order[0] is the newest).
          // When every load failed (daemon died mid-restore) there is no
          // `firstLoaded`; booting anyway shows the welcome screen instead of
          // a blank rail.
          const st = useSessionManager.getState();
          const firstLoaded = loaded.find((id): id is string => id !== null);
          if (firstLoaded && st.entries[firstLoaded] && !selectionChanged) {
            st.setActive(firstLoaded);
          }
          setBooted(true);
          return;
        }
      } catch {
        // Daemon unreachable at startup — welcome screen (user can start a
        // session explicitly; it will bind to the daemon on first message).
      }
      if (!cancelled) setBooted(true);
    })();
    return () => {
      cancelled = true;
      controller.abort();
      unsubscribeSelection();
    };
  }, [client]);

  // Ensure the daemon is running before the first health check. In the browser
  // this is a no-op (user starts the daemon manually). In Tauri, the host
  // spawns/reuses the daemon. Failures are non-fatal — the health poll below
  // surfaces the persistent disconnected state in the StatusBar.
  useEffect(() => {
    getPlatform()
      .ensureDaemon?.()
      .catch((e) => {
        console.warn("ensureDaemon failed (non-fatal):", e);
      });
  }, []);

  // sessionManager → uiStore.openTabs 单向同步（激活补开 tab、删除剪 tab）。
  useEffect(() => startUiSync(), []);

  // Skill slash-command hints: fetch once at bootstrap and register them in
  // the composer's `/` menu (e.g. `/comet`). Best-effort — a daemon hiccup
  // just leaves the built-in commands. Re-run after `/reload-skills` or the
  // Skills panel refresh so newly installed skills appear in the menu.
  const refreshSkillCommands = useCallback(() => {
    client
      .listSkills()
      .then((skills) => setSkillCommands(skills))
      .catch(() => {});
  }, [client]);
  useEffect(() => {
    refreshSkillCommands();
  }, [refreshSkillCommands]);

  // Warn before unloading the page while any session is mid-turn. The run
  // itself lives on the daemon (closing the tab will not kill it), but leaving
  // disconnects the live SSE observer - a heads-up avoids surprise.
  useEffect(() => {
    const handler = (e: BeforeUnloadEvent) => {
      const running = Object.values(useSessionManager.getState().entries).filter(
        (x) => x.status === "running" || x.status === "awaiting_approval",
      ).length;
      if (running > 0) e.preventDefault();
    };
    window.addEventListener("beforeunload", handler);
    return () => window.removeEventListener("beforeunload", handler);
  }, []);

  // Thin-client heartbeat: the singleton WebSocket push channel IS the
  // heartbeat — the daemon counts an authenticated ws connection as an
  // active client (idle-shutdown deferral) exactly like the old SSE
  // heartbeat, and the channel's reconnect loop replaces EventSource's
  // auto-retry. Connect is idempotent; the channel lives until the tab
  // closes. The daemon shuts down after 5 minutes with no connected client
  // and no authenticated API activity, so page refreshes and brief
  // disconnects are tolerated.
  useEffect(() => {
    wsChannel.connect();
  }, []);

  // Subscribe to the trace SSE for pushed subagent permission prompts
  // (design D2.1: replaces 500ms polling of /tools/pending-permissions).
  usePermissionTrace(client);

  // Keep each session's effective model/mode aligned with daemon truth on
  // activation, reconnect, and targeted change broadcasts.
  usePermissionModeSync(client);

  // Observe daemon-initiated runs (subagent synthesis continuations) live —
  // otherwise web only renders turns it started itself.
  useContinuationObserver(client);

  // Re-attach observers to runs that were started before a refresh/reconnect —
  // without this, a surviving daemon-side run stops updating the chat.
  useRunReattach(client);

  // Mirror background-task completions (global `background_result` events)
  // into the owning session's task list so cards flip to done with their real
  // exit code / duration, and the Background Tasks panel stays current.
  useBackgroundResults(client);

  // Always-on `shell_output` consumer for the active session: `!` bang shell
  // blocks must stream while the session is idle (handleEvent only runs
  // inside a turn), so this hook owns the session-subscription side of the
  // bang shell pipeline (Composer/ChatView wiring lands in Task 8).
  useShellOutput(client);

  // Model events update only their routed entry. A global switch can also
  // change the context window, so refresh that app-level config value.
  useEffect(() => {
    return wsChannel.subscribeGlobal((ev) => {
      if (ev.kind !== "model_changed") return;
      useSessionManager.getState().applyModelChanged(ev);
      client
        .getConfig()
        .then((cfg) => {
          useSessionManager.getState().setContextWindow(cfg.context_window);
        })
        .catch(() => {
          // Non-fatal: the health poll's one-shot load remains in effect.
        });
    });
  }, [client]);

  // Poll the lightweight agent directory into the per-session store so the
  // Subagents panel always has the whole-session tree (not just SSE-active
  // nodes). Pauses while the tab is hidden; caches per session on switch.
  useSubagentDirectory(client);

  // ── Daemon health heartbeat (design D7.1) ──────────────────────────────────
  // Poll /health on a slow cadence so the status bar reflects daemon
  // death/recovery (was: one-shot probe that lied forever after a restart).
  // The global context window is read once on first connect.
  const configLoadedRef = useRef(false);
  usePolling(
    async () => {
      try {
        await client.health();
        setConnection("connected");
        if (!configLoadedRef.current) {
          configLoadedRef.current = true;
          const cfg = await client.getConfig();
          setContextWindow(cfg.context_window);
        }
      } catch {
        // Persistent state lives in the StatusBar (online / offline); no
        // transient global toast for a condition the bar already shows.
        setConnection("disconnected");
        // Daemon is gone — any in-flight turn is dead. Mark running sessions
        // errored so they don't sit in "running" forever.
        const m = useSessionManager.getState();
        for (const e of Object.values(m.entries)) {
          if (e.status === "running" || e.status === "awaiting_approval") {
            m.setStatus(e.id, "error");
          }
        }
      }
    },
    true,
    10_000,
  );

  // Slash commands: `/model` opens a modal; `/sessions` `/memory` `/undo`
  // toggle the corresponding right-rail panel; `/compact` runs a
  // compaction-only daemon turn (web twin of the TUI's /compact).
  const [openCommand, setOpenCommand] = useState<SlashCommand | null>(null);
  const closeCommand = () => setOpenCommand(null);
  const handleCommand = (cmd: SlashCommand) => {
    const ui = useUiStore.getState();
    switch (cmd.name) {
      case "/model":
        setOpenCommand(cmd);
        break;
      case "/sessions":
        ui.toggleRightPanel("sessions");
        break;
      case "/memory":
        ui.toggleRightPanel("memory");
        break;
      case "/undo":
        ui.toggleRightPanel("checkpoints");
        break;
      case "/compact":
        if (activeId) void compactSessionTurn(client, activeId);
        break;
      case "/reload-skills":
        client
          .reloadSkills()
          .then((res) => {
            setSkillCommands(res.skills);
            const entry = activeId ? useSessionManager.getState().entries[activeId] : null;
            if (entry) {
              pushSessionNotice(entry.store, "技能已重载", `共 ${res.count} 个技能。`);
            }
          })
          .catch((e) => {
            const entry = activeId ? useSessionManager.getState().entries[activeId] : null;
            if (entry) {
              entry.store.getState().setError({
                message: `Skills reload failed: ${String(e).slice(0, 120)}`,
                kind: "upstream",
              });
            }
          });
        break;
      // MCP feedback follows the post-toast pattern (see /reload-skills):
      // results land as inline notice cards on the ACTIVE session's
      // timeline; without a session there is nowhere to show them, so we
      // silently no-op just like /reload-skills.
      case "/mcp":
        client
          .listMcpServers()
          .then((servers) => {
            const entry = activeId ? useSessionManager.getState().entries[activeId] : null;
            if (entry) {
              const text = servers
                .map((s) => `${s.name}: ${s.status} (${s.tools_count} tools)`)
                .join("\n");
              pushSessionNotice(entry.store, "MCP servers", text || "No MCP servers configured");
            }
          })
          .catch((e) => {
            const entry = activeId ? useSessionManager.getState().entries[activeId] : null;
            if (entry) {
              entry.store.getState().setError({
                message: `MCP list failed: ${String(e).slice(0, 120)}`,
                kind: "upstream",
              });
            }
          });
        break;
      case "/mcp reload":
        client
          .reloadMcp()
          .then((res) => {
            const entry = activeId ? useSessionManager.getState().entries[activeId] : null;
            if (!entry) return;
            if (!res.changed) {
              pushSessionNotice(entry.store, "MCP 配置无变化", "no-op：配置未变化，未执行重载。");
            } else {
              const failed = res.actions.filter((a) => a.error);
              // skipped: deliberately not applied (auto_start=false etc.) —
              // neither a success nor a failure; rendered inline per line.
              const text = res.actions
                .map((a) => {
                  const suffix = a.error ? ` — ${a.error}` : a.skipped ? " — skipped" : "";
                  return `${a.action} ${a.name}${suffix}`;
                })
                .join("\n");
              // Partial failure is domain-level feedback, not a session
              // error (the turn/session itself is healthy) — the per-line
              // "— <error>" suffixes carry the failure detail inline.
              if (failed.length > 0) {
                pushSessionNotice(entry.store, "MCP reloaded（部分失败）", text);
              } else {
                pushSessionNotice(entry.store, "MCP reloaded", text);
              }
            }
          })
          .catch((e) => {
            const entry = activeId ? useSessionManager.getState().entries[activeId] : null;
            if (entry) {
              entry.store.getState().setError({
                message: `MCP reload failed: ${String(e).slice(0, 120)}`,
                kind: "upstream",
              });
            }
          });
        break;
    }
  };

  // Bootstrap still in flight (first frame(s) before history restore lands):
  // keep the old blank state — rendering ChatView with a null store throws.
  if (!activeStore && !booted) return null;

  // No active session: welcome screen (fresh launch with no restorable
  // history, or after the last tab closed). Rendered inside the shell so the
  // sidebar/topbar/status bar stay available.
  const showWelcome = !activeStore;

  return (
    <ConfirmProvider>
      {/* h-dvh（动态视口高度）：手机地址栏伸缩时 100vh 会大于可视区域，
          导致文档级滚动条；overflow-hidden + overscroll-none 兜底禁止
          页面级双轴滚动 —— 滚动只发生在内部容器（消息列表、代码块）。 */}
      <div className="flex h-dvh flex-col overflow-hidden overscroll-none bg-background text-foreground">
        <AppTopbar />
        <div className="flex min-h-0 flex-1">
          <LeftSidebar client={client} />
          <SessionStoreContext.Provider value={activeStore}>
            <div className="flex min-w-0 flex-1 flex-col">
              <SessionTabBar />
              <div className="relative min-h-0 flex-1">
                <TodoPillShift>
                  <main className="h-full overflow-y-auto">
                    {automationsPageOpen ? (
                      <div className="flex flex-col">
                        {/* In-flow row, not an absolute overlay: the panel's own
                            header puts "New automation" in the same top-right
                            corner, so a floating button would cover it. */}
                        <div className="mx-auto flex w-full max-w-5xl justify-end px-3 pt-3 sm:px-5">
                          <button
                            type="button"
                            className="rounded-sm border border-border bg-background px-2 py-1 text-[12px] text-muted-foreground shadow-sm hover:bg-accent"
                            onClick={() => setAutomationsPageOpen(false)}
                          >
                            Back to chat
                          </button>
                        </div>
                        <AutomationsPanel client={client} onOpenSession={openAutomationSession} />
                      </div>
                    ) : connectorsPageOpen ? (
                      <div className="flex flex-col">
                        <div className="mx-auto flex w-full max-w-5xl justify-end px-3 pt-3 sm:px-5">
                          <button
                            type="button"
                            className="rounded-sm border border-border bg-background px-2 py-1 text-[12px] text-muted-foreground shadow-sm hover:bg-accent"
                            onClick={() => setConnectorsPageOpen(false)}
                          >
                            Back to chat
                          </button>
                        </div>
                        <ConnectorPanel client={client} />
                      </div>
                    ) : toolMetricsPageOpen ? (
                      <ToolMetricsView
                        client={client}
                        onClose={() => setToolMetricsPageOpen(false)}
                      />
                    ) : usagePageOpen ? (
                      <UsageStatsView client={client} onClose={() => setUsagePageOpen(false)} />
                    ) : showWelcome ? (
                      <WelcomeView client={client} />
                    ) : subagentTabMeta ? (
                      <SubagentDetailPanel
                        key={subagentTabMeta.nodeId}
                        client={client}
                        nodeId={subagentTabMeta.nodeId}
                        rootSessionId={subagentTabMeta.rootSessionId}
                        label={subagentTabMeta.label}
                      />
                    ) : previewTabMeta ? (
                      // key = absPath so switching preview files remounts the
                      // panel (fetch/blob-URL state resets per file).
                      <PreviewPanel
                        key={previewTabMeta.absPath}
                        client={client}
                        meta={previewTabMeta}
                      />
                    ) : diffTabMeta ? (
                      <DiffView key={diffTabMeta.absPath} client={client} meta={diffTabMeta} />
                    ) : workgraphTabId ? (
                      <WorkGraphDetail
                        key={workgraphTabId}
                        client={client}
                        sessionId={workgraphTabId}
                      />
                    ) : (
                      <ChatView />
                    )}
                  </main>
                </TodoPillShift>
                {/* 计划进度胶囊：聊天视口右上角常驻（有计划时才渲染），
                  无需打开右侧栏即可看到当轮计划完成度。外层 relative
                  包裹层锚定 <main>（不含 SessionTabBar），悬浮在消息流
                  之上但不遮内容流；展开时由 TodoPillShift 让 <main> 右让位。 */}
                {!usagePageOpen &&
                  !toolMetricsPageOpen &&
                  !automationsPageOpen &&
                  !connectorsPageOpen &&
                  !showWelcome &&
                  !subagentTabMeta &&
                  !previewTabMeta &&
                  !diffTabMeta &&
                  !workgraphTabId && <TodoPill client={client} sessionId={activeId ?? undefined} />}
              </div>
              {/* 权限/问答卡片内嵌在聊天区与输入框之间（非 fixed 悬浮）：
                  出现时 flex 列让聊天区收缩让位，底部消息可滚动查看，
                  不遮挡任何内容。仅活跃会话有待处理项时占位。 */}
              {!usagePageOpen &&
                !toolMetricsPageOpen &&
                !automationsPageOpen &&
                !connectorsPageOpen &&
                !showWelcome &&
                !subagentTabMeta &&
                !previewTabMeta &&
                !diffTabMeta &&
                !workgraphTabId && <PermissionModal client={client} />}
              {!usagePageOpen &&
                !toolMetricsPageOpen &&
                !automationsPageOpen &&
                !connectorsPageOpen &&
                !showWelcome &&
                !subagentTabMeta &&
                !previewTabMeta &&
                !diffTabMeta &&
                !workgraphTabId && <QuestionModal client={client} />}
              {/* 轮次状态条仅显示 turn phase；会话级模型/模式 chips 紧贴输入框上方。 */}
              {/* 子代理 tab 下保持可见：SubagentDetailPanel 无内嵌输入框，
                  Composer 的 onSend 通过 route.kind === "child" 走
                  client.sendChildMessage（subagent-interaction-visibility）。 */}
              {!usagePageOpen &&
                !toolMetricsPageOpen &&
                !automationsPageOpen &&
                !connectorsPageOpen &&
                !showWelcome &&
                !previewTabMeta &&
                !diffTabMeta &&
                !workgraphTabId && (
                  <>
                    <TurnStatus />
                    <ModelModeChips client={client} />
                    {composerNotice && composerNotice.key === composerNoticeKey && (
                      <div
                        role={composerNotice.kind === "error" ? "alert" : "status"}
                        className={`mx-3 mb-1 rounded-sm border px-2 py-1 text-[11px] ${
                          composerNotice.kind === "error"
                            ? "border-danger/40 bg-danger/10 text-danger"
                            : "border-border bg-muted/40 text-muted-foreground"
                        }`}
                      >
                        {composerNotice.text}
                      </div>
                    )}
                    <Composer
                      onSend={(text) => {
                        const route = resolveComposerTarget(
                          activeTabId,
                          useSubagentComposerStore.getState(),
                        );
                        if (route.kind === "child") {
                          setComposerNotice(null);
                          void sendChildMessageOrReport(
                            route,
                            text,
                            client.sendChildMessage.bind(client),
                          ).then((outcome) => {
                            if (!outcome.ok) {
                              setComposerNotice({ key: composerNoticeKey, ...outcome.notice });
                            }
                          });
                          return;
                        }
                        const subState = useSubagentComposerStore.getState();
                        if (
                          activeTabId?.startsWith("subagent:") &&
                          (subState.terminal || !subState.targetCap)
                        ) {
                          setComposerNotice({
                            key: composerNoticeKey,
                            kind: "error",
                            text: "该子代理已结束或不可寻址，无法继续对话。",
                          });
                          return;
                        }
                        if (!activeId || !activeStore) return;
                        const state = activeStore.getState();
                        if (state.isRunning) {
                          // A turn is active — queue the message and auto-send it
                          // once the current turn finishes cleanly. Mirrors the
                          // TUI pending_inputs / submit_input path.
                          state.enqueueInput(text);
                        } else {
                          void runSessionTurn(client, activeId, text);
                        }
                      }}
                      onStop={() => {
                        const route = resolveComposerTarget(
                          activeTabId,
                          useSubagentComposerStore.getState(),
                        );
                        if (route.kind === "child") {
                          void client.cancelChild(route.sessionId, route.cap);
                          return;
                        }
                        if (activeId) void stopSessionTurn(client, activeId);
                        // 同时中断该会话所有运行中的 `!` 命令（无 turn 时 Stop 亦可见）。
                        if (activeId) void stopSessionShellCommands(client, activeId);
                      }}
                      onShell={(command) => {
                        if (!activeId) return;
                        setComposerNotice(null);
                        void postShellToDaemon(client, activeId, command).catch((e) => {
                          setComposerNotice({
                            key: composerNoticeKey,
                            kind: "error",
                            text: `会话尚未就绪，未执行：${e instanceof Error ? e.message : String(e)}`,
                          });
                        });
                      }}
                      onShellUsage={() =>
                        setComposerNotice({
                          key: composerNoticeKey,
                          kind: "info",
                          text: "用法：! <command> —— 直接在会话工作目录执行 shell 命令，输出实时显示，ESC/Stop 可中断。",
                        })
                      }
                      onSteer={(index) => {
                        if (activeId) void steerQueuedInput(client, activeId, index);
                      }}
                      onRemoveChildMessage={async (id) => {
                        const route = resolveComposerTarget(
                          activeTabId,
                          useSubagentComposerStore.getState(),
                        );
                        if (route.kind !== "child") throw new Error("子代理已结束或不可寻址");
                        return client.removeChildMessage(route.sessionId, route.cap, id);
                      }}
                      onResendChildMessage={async (oldId, newText) => {
                        const route = resolveComposerTarget(
                          activeTabId,
                          useSubagentComposerStore.getState(),
                        );
                        if (route.kind !== "child") return;
                        await client
                          .removeChildMessage(route.sessionId, route.cap, oldId)
                          .catch(() => {});
                        useSubagentComposerStore
                          .getState()
                          .removeChildMessage(route.agentId, oldId);
                        const outcome = await sendChildMessageOrReport(
                          route,
                          newText,
                          client.sendChildMessage.bind(client),
                        );
                        if (!outcome.ok) {
                          setComposerNotice({ key: composerNoticeKey, ...outcome.notice });
                        }
                      }}
                      onChildQueueNotice={(notice) =>
                        setComposerNotice({ key: composerNoticeKey, ...notice })
                      }
                      onCommand={handleCommand}
                    />
                  </>
                )}
            </div>
          </SessionStoreContext.Provider>
          <RightRail client={client} />
        </div>
        <StatusBar client={client} />
        {openCommand?.name === "/model" && (
          <CommandModal title="Switch model" onClose={closeCommand}>
            <ModelPanel client={client} />
          </CommandModal>
        )}
      </div>
    </ConfirmProvider>
  );
}
