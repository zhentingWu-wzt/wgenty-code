import { useCallback, useEffect, useState, type ReactNode } from "react";
import {
  Archive,
  ChevronDown,
  ChevronRight,
  CircleAlert,
  History,
  FolderGit2,
  FolderMinus,
  GitBranchPlus,
  MessageSquarePlus,
  Trash2,
} from "lucide-react";
import type { DaemonClient } from "../../api/client";
import type { ProjectInfo, SessionInfo, WorktreeInfo } from "../../api/types";
import { sessionMessagesToDisplay } from "../../agent/sessionLoad";
import { loadSessionUsage } from "../../agent/sessionUsage";
import { cn } from "../../lib/utils";
import { useSessionManager, type SessionEntry } from "../../state/sessionManager";
import { NewSessionModal, type NewSessionPreset } from "./NewSessionModal";
import { NewTaskModal } from "./NewTaskModal";

/**
 * Project tree — the LeftSidebar's unified hierarchy:
 *   project (registered repo, main project first)
 *   └── task (worktree, main checkout first)
 *       └── session (conversations running in that workspace)
 *
 * Replaces the old split Sessions / Worktrees panels. Worktree remove
 * unbinds bound sessions first (they return to the main checkout).
 *
 * Multi-project: the daemon keeps a project registry (main project = its
 * working dir, always first). Sessions group under a project by
 * `entry.projectPath` (null = main project). Non-git projects skip all
 * worktree calls — the daemon 400s on them — and hide git-only actions.
 *
 * Action buttons are icon-only and live on the node they create under:
 * "+ task" on the project node, "+ session" on each task node. Node actions
 * reveal on hover/focus to keep the tree uncluttered.
 */

const TREE_ACTION_BTN =
  "inline-flex items-center rounded-sm p-1 text-muted-foreground hover:bg-accent hover:text-foreground";

const STATUS_DOT: Record<string, string> = {
  running: "text-success",
  awaiting_approval: "text-warning",
  error: "text-danger",
};

/** Non-open daemon sessions listed under each project's "Show more" node. */
function MoreSessions({
  sessions,
  onOpen,
}: {
  sessions: SessionInfo[];
  onOpen: (info: SessionInfo) => void;
}) {
  if (sessions.length === 0) return null;
  return (
    <TreeNode
      icon={<History size={12} />}
      title="Show more"
      count={sessions.length}
      defaultCollapsed
    >
      <ul className="m-0 flex list-none flex-col gap-1 p-0">
        {sessions.map((s) => (
          <li key={s.id} className="flex items-center gap-1">
            <button
              type="button"
              className="flex min-w-0 flex-1 items-center gap-1.5 rounded-md border border-border bg-card px-2 py-1 text-left text-[13px] hover:bg-accent"
              onClick={() => onOpen(s)}
            >
              <span className="flex min-w-0 flex-1 flex-col">
                <span className="truncate font-medium">{s.name}</span>
                <span className="truncate text-[11px] text-muted-foreground">
                  {s.message_count} messages · {new Date(s.updated_at).toLocaleDateString()}
                </span>
              </span>
            </button>
          </li>
        ))}
      </ul>
    </TreeNode>
  );
}

function TreeNode({
  icon,
  title,
  subtitle,
  count,
  actions,
  defaultCollapsed = false,
  children,
}: {
  icon: ReactNode;
  title: string;
  subtitle?: string;
  count?: number;
  actions?: ReactNode;
  defaultCollapsed?: boolean;
  children: ReactNode;
}) {
  const [collapsed, setCollapsed] = useState(defaultCollapsed);
  return (
    <div>
      <div className="group flex items-center gap-1 rounded-sm px-1 py-0.5 hover:bg-accent">
        <button
          type="button"
          aria-expanded={!collapsed}
          onClick={() => setCollapsed((c) => !c)}
          className="flex min-w-0 flex-1 items-center gap-1 text-left text-[13px]"
        >
          {collapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
          {icon}
          <span className="truncate font-medium">{title}</span>
          {subtitle && <span className="truncate text-muted-foreground">{subtitle}</span>}
          {count !== undefined && (
            <span className="ml-auto text-[11px] text-muted-foreground">{count}</span>
          )}
        </button>
        {actions && (
          <span className="hidden items-center gap-0.5 group-hover:flex group-focus-within:flex">
            {actions}
          </span>
        )}
      </div>
      {!collapsed && <div className="ml-4 flex flex-col gap-0.5">{children}</div>}
    </div>
  );
}

function SessionCard({
  entry,
  active,
  onArchive,
  onDelete,
}: {
  entry: SessionEntry;
  active: boolean;
  onArchive: (e: SessionEntry) => void;
  onDelete: (e: SessionEntry) => void;
}) {
  return (
    <li className="group flex items-center gap-1">
      <button
        type="button"
        className={cn(
          "flex min-w-0 flex-1 items-center gap-1.5 rounded-md border px-2 py-1 text-left text-[13px]",
          active ? "border-primary/50 bg-accent" : "border-border bg-card hover:bg-accent",
        )}
        onClick={() => useSessionManager.getState().setActive(entry.id)}
      >
        <span
          className={cn(
            "h-[7px] w-[7px] shrink-0 rounded-full bg-current",
            STATUS_DOT[entry.status] ?? "text-muted-foreground",
          )}
        />
        <span className="flex min-w-0 flex-1 flex-col">
          <span className="truncate font-medium">{entry.name}</span>
          {entry.lastPreview && (
            <span className="truncate text-[11px] text-muted-foreground">{entry.lastPreview}</span>
          )}
        </span>
        {entry.status === "awaiting_approval" && (
          <span className="flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-full bg-warning text-background">
            <CircleAlert size={11} />
          </span>
        )}
      </button>
      <span className="hidden shrink-0 items-center gap-0.5 group-hover:flex">
        <button
          type="button"
          className={TREE_ACTION_BTN}
          title={`Archive ${entry.name}`}
          onClick={() => onArchive(entry)}
        >
          <Archive size={11} />
        </button>
        <button
          type="button"
          className={cn(TREE_ACTION_BTN, "hover:text-danger")}
          title={`Delete ${entry.name}`}
          onClick={() => onDelete(entry)}
        >
          <Trash2 size={11} />
        </button>
      </span>
    </li>
  );
}

export function ProjectTree({
  client,
  refreshKey = 0,
}: {
  client: DaemonClient;
  /** Bumped by the parent (LeftSidebar's "Add project") to force a refetch. */
  refreshKey?: number;
}) {
  const order = useSessionManager((s) => s.order);
  const entries = useSessionManager((s) => s.entries);
  const activeId = useSessionManager((s) => s.activeId);

  const [projects, setProjects] = useState<ProjectInfo[] | null>(null);
  const [worktreesByProject, setWorktreesByProject] = useState<Record<string, WorktreeInfo[]>>({});
  // Daemon-side session index for the "Show more" sections: everything not
  // currently open locally, grouped per project on render.
  const [daemonSessions, setDaemonSessions] = useState<SessionInfo[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [newSession, setNewSession] = useState<{ preset?: NewSessionPreset } | null>(null);
  const [newTask, setNewTask] = useState<{ project: ProjectInfo } | null>(null);

  const refresh = useCallback(() => {
    client
      .listProjects()
      .then(async (ps) => {
        setProjects(ps);
        setError(null);
        // Worktrees are per-project; non-git projects 400 on the endpoint,
        // so only query git repos. A failed per-project fetch keeps the
        // previous list (`null`) instead of wiping the worktree nodes (and
        // with them, every worktree-bound session) until the next success.
        const [sessionList, results] = await Promise.all([
          client.listSessions().catch(() => null),
          Promise.all(
            ps
              .filter((p) => p.is_git_repo)
              .map(async (p) => {
                try {
                  return [p.path, await client.listWorktrees(p.path)] as const;
                } catch {
                  return [p.path, null] as const;
                }
              }),
          ),
        ]);
        setDaemonSessions((prev) => sessionList ?? prev);
        // Reconcile local open entries with daemon truth: if the daemon has
        // unbound a session's worktree (removed on disk / another client
        // unbound it), clear the local binding too so the session lands under
        // the main checkout instead of staying stranded under a gone worktree.
        if (sessionList) {
          const m = useSessionManager.getState();
          for (const e of Object.values(m.entries)) {
            if (!e.daemonId) continue;
            const s = sessionList.find((x) => x.id === e.daemonId);
            if (!s) continue;
            const bound = s.worktree ?? null;
            const same =
              (e.worktree?.path ?? null) === (bound?.path ?? null) &&
              (e.worktree?.branch ?? "") === (bound?.branch ?? "");
            if (!same) m.setWorktree(e.id, bound);
          }
        }
        setWorktreesByProject((prev) => {
          const next = { ...prev };
          for (const [path, list] of results) {
            if (list !== null) next[path] = list;
          }
          return next;
        });
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, [client]);

  useEffect(refresh, [refresh, refreshKey]);

  // The worktree list / daemon sessions can change outside this component
  // (another tab, the TUI, an agent running `git worktree add`). Refresh when
  // the tab regains focus/visibility, plus a light interval so the tree stays
  // current without a manual reload.
  useEffect(() => {
    const onFocus = () => {
      if (!document.hidden) refresh();
    };
    const onVisibility = () => {
      if (!document.hidden) refresh();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisibility);
    const timer = setInterval(() => {
      if (!document.hidden) refresh();
    }, 15_000);
    return () => {
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisibility);
      clearInterval(timer);
    };
  }, [refresh]);

  // Sessions with projectPath null belong to the main project.
  const mainPath = projects?.find((p) => p.is_main)?.path ?? null;

  // Match a session's bound worktree to a listed worktree. Path comparison is
  // exact (both canonical after bind); branch comparison requires non-empty
  // branches so detached worktrees (branch null) never cross-match.
  const sameWorktree = (
    bound: { path?: string; branch?: string } | null | undefined,
    wt: WorktreeInfo,
  ): boolean => {
    if (!bound) return false;
    if (bound.path && bound.path === wt.path) return true;
    return !!bound.branch && !!wt.branch && bound.branch === wt.branch;
  };

  // A binding whose worktree is no longer listed (removed on disk, e.g. by an
  // agent calling `git worktree remove`) falls back to the main checkout
  // instead of making the session invisible. Skipped until the worktree list
  // has loaded so sessions don't flicker through main on first render.
  const isOrphanWorktree = (
    project: ProjectInfo,
    bound: { path?: string; branch?: string } | null | undefined,
  ): boolean => {
    if (!bound) return false;
    const wts = worktreesByProject[project.path];
    if (!wts) return false;
    return !wts.some((w) => sameWorktree(bound, w));
  };

  const sessionsIn = (project: ProjectInfo, wt: WorktreeInfo | null): SessionEntry[] =>
    order
      .map((id) => entries[id])
      .filter((e) => {
        if ((e.projectPath ?? mainPath) !== project.path) return false;
        if (!wt) return !e.worktree || isOrphanWorktree(project, e.worktree);
        return sameWorktree(e.worktree, wt);
      });

  /** Daemon sessions under `project`/`wt` that are not open locally — the
   *  "Show more" pool. Mirrors `sessionsIn`'s grouping rules (projectPath
   *  fallback to main; worktree match by branch or path). */
  const moreSessionsIn = (project: ProjectInfo, wt: WorktreeInfo | null): SessionInfo[] => {
    if (!daemonSessions) return [];
    const openIds = new Set(
      Object.values(entries)
        .map((e) => e.daemonId)
        .filter((id): id is string => id !== null),
    );
    return daemonSessions
      .filter((s) => s.status !== "Archived")
      .filter((s) => {
        if ((s.project_path ?? mainPath) !== project.path) return false;
        if (!wt) return !s.worktree || isOrphanWorktree(project, s.worktree);
        return sameWorktree(s.worktree, wt);
      })
      .filter((s) => !openIds.has(s.id))
      .sort((a, b) => b.updated_at.localeCompare(a.updated_at));
  };

  /** Open a daemon session from a "Show more" list: same restore path the
   *  right-rail Sessions panel uses (load full history, create local entry). */
  const openDaemonSession = async (info: SessionInfo) => {
    const [full, usage] = await Promise.all([
      client.loadSession(info.id).catch(() => null),
      loadSessionUsage(client, info.id),
    ]);
    if (!full) {
      setError(`Failed to open session "${info.name ?? info.id}"`);
      return;
    }
    useSessionManager.getState().createLocalSession(info.name ?? "Session", {
      id: info.id,
      daemonId: info.id,
      projectPath: info.project_path ?? null,
      ...(info.worktree ? { worktree: info.worktree } : {}),
    });
    const store = useSessionManager.getState().entries[info.id]?.store;
    for (const dm of sessionMessagesToDisplay(full.messages ?? [])) {
      store?.getState().pushLoadedMessage(dm);
    }
    if (usage) store?.getState().setSessionUsage(usage);
  };

  // ── Session actions ────────────────────────────────────────────────────────
  const archiveSession = async (e: SessionEntry) => {
    try {
      setError(null);
      setNotice(null);
      if (e.daemonId) await client.setSessionArchived(e.daemonId, true);
      useSessionManager.getState().removeSession(e.id);
    } catch (err) {
      setError(`Archive failed: ${err instanceof Error ? err.message : String(err)}`);
    }
  };

  const deleteSession = async (e: SessionEntry) => {
    if (!window.confirm(`Delete session "${e.name}"? This removes its saved history.`)) return;
    try {
      setError(null);
      setNotice(null);
      if (e.daemonId) await client.deleteSession(e.daemonId);
      useSessionManager.getState().removeSession(e.id);
    } catch (err) {
      setError(`Delete failed: ${err instanceof Error ? err.message : String(err)}`);
    }
  };

  // ── Task (worktree) actions ────────────────────────────────────────────────
  // Opens the New task dialog; the worktree is created inside the modal.
  const createTask = (project: ProjectInfo) => {
    setNewTask({ project });
  };

  const removeTask = async (project: ProjectInfo, w: WorktreeInfo) => {
    try {
      setError(null);
      setNotice(null);
      // Reverse-lookup bound sessions; unbind them first (they return to the
      // main checkout). Only this project's sessions can be bound here.
      const sessions = await client.listSessions().catch(() => [] as SessionInfo[]);
      const bound = sessions.filter(
        (s) =>
          (s.project_path ?? mainPath) === project.path &&
          s.worktree &&
          (s.worktree.path === w.path || s.worktree.branch === w.branch),
      );
      const msg =
        bound.length > 0
          ? `"${w.branch ?? w.path}" has ${bound.length} bound session(s); they will be unbound and return to the main checkout. Remove the worktree?`
          : `Remove worktree ${w.path}?`;
      if (!window.confirm(msg)) return;

      for (const s of bound) {
        await client.unbindWorktree(s.id);
        const m = useSessionManager.getState();
        const entry = Object.values(m.entries).find((e) => e.daemonId === s.id);
        if (entry) m.setWorktree(entry.id, null);
      }
      await client.deleteWorktree(w.path, project.path);
      setError(null);
      setNotice(`Worktree ${w.path} removed`);
      refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  // ── Project actions ────────────────────────────────────────────────────────
  const removeProject = async (p: ProjectInfo) => {
    if (!window.confirm(`Remove project ${p.path} from the list? Files on disk are not touched.`))
      return;
    try {
      setError(null);
      setNotice(null);
      await client.removeProject(p.path);
      // uiSync only prunes tabs, it never rebuilds entries from the daemon —
      // drop this project's local entries here or they would strand invisible.
      const m = useSessionManager.getState();
      for (const e of Object.values(m.entries)) {
        if (e.projectPath === p.path) m.removeSession(e.id);
      }
      setError(null);
      setNotice(`Project ${p.name} removed`);
      refresh();
    } catch (e) {
      setError(`Remove failed: ${e instanceof Error ? e.message : String(e)}`);
    }
  };

  const renderSessions = (list: SessionEntry[]) => (
    <ul className="m-0 flex list-none flex-col gap-1 p-0">
      {list.map((e) => (
        <SessionCard
          key={e.id}
          entry={e}
          active={e.id === activeId}
          onArchive={archiveSession}
          onDelete={deleteSession}
        />
      ))}
    </ul>
  );

  return (
    <div className="flex flex-col gap-1">
      {error && (
        <div className="mb-1 rounded-sm border border-danger/40 bg-danger/10 px-2 py-1 text-xs text-danger">
          {error}
        </div>
      )}
      {notice && (
        <div
          role="status"
          className="mb-1 rounded-sm border border-border bg-muted/40 px-2 py-1 text-xs text-muted-foreground"
        >
          {notice}
        </div>
      )}
      {(projects ?? []).map((p) => {
        const wts = worktreesByProject[p.path] ?? [];
        const main = wts.find((w) => w.is_main) ?? null;
        const linked = wts.filter((w) => !w.is_main);
        return (
          <TreeNode
            key={p.path}
            icon={<FolderGit2 size={13} />}
            title={p.name}
            actions={
              <>
                {p.is_git_repo && (
                  <button
                    type="button"
                    className={TREE_ACTION_BTN}
                    title={`New task in ${p.name}`}
                    onClick={() => createTask(p)}
                  >
                    <GitBranchPlus size={12} />
                  </button>
                )}
                {p.is_no_project && (
                  <button
                    type="button"
                    className={TREE_ACTION_BTN}
                    title="New session in No Project"
                    onClick={() =>
                      setNewSession({
                        preset: { mode: "main", project: p.path, noProject: true },
                      })
                    }
                  >
                    <MessageSquarePlus size={12} />
                  </button>
                )}
                {!p.is_main && !p.is_no_project && (
                  <button
                    type="button"
                    className={cn(TREE_ACTION_BTN, "hover:text-danger")}
                    title={`Remove project ${p.name}`}
                    onClick={() => removeProject(p)}
                  >
                    <FolderMinus size={12} />
                  </button>
                )}
              </>
            }
          >
            {p.is_no_project ? (
              // The synthetic scratch workspace: one flat session list, no
              // branch/worktree layer.
              <>
                <div className="pl-5 pr-1 pb-1 text-[11px] text-muted-foreground">
                  Detached scratch space for sessions without a project
                </div>
                {renderSessions(sessionsIn(p, null))}
                <MoreSessions sessions={moreSessionsIn(p, null)} onOpen={openDaemonSession} />
              </>
            ) : (
              <>
                {/* Main checkout = default workspace (unbound sessions).
                    Non-git projects have no branch, so show the path instead
                    of git terms. */}
                <TreeNode
                  icon={<span className="text-[13px] text-primary">⎇</span>}
                  title={p.is_git_repo ? (main?.branch ?? "main") : "main"}
                  subtitle={p.is_git_repo ? "main checkout" : p.path}
                  count={sessionsIn(p, null).length}
                  actions={
                    <button
                      type="button"
                      className={TREE_ACTION_BTN}
                      title="New session"
                      onClick={() => setNewSession({ preset: { mode: "main", project: p.path } })}
                    >
                      <MessageSquarePlus size={12} />
                    </button>
                  }
                >
                  {renderSessions(sessionsIn(p, null))}
                  <MoreSessions sessions={moreSessionsIn(p, null)} onOpen={openDaemonSession} />
                </TreeNode>

                {/* One task node per linked worktree. */}
                {linked.map((w) => (
                  <TreeNode
                    key={w.path}
                    icon={<span className="text-[13px] text-primary">⎇</span>}
                    title={w.branch ?? "(detached)"}
                    count={sessionsIn(p, w).length}
                    actions={
                      <>
                        <button
                          type="button"
                          className={TREE_ACTION_BTN}
                          title={`New session in ${w.branch ?? w.path}`}
                          onClick={() =>
                            setNewSession({
                              preset: {
                                mode: "existing",
                                project: p.path,
                                path: w.path,
                                branch: w.branch ?? "",
                              },
                            })
                          }
                        >
                          <MessageSquarePlus size={12} />
                        </button>
                        <button
                          type="button"
                          className={cn(TREE_ACTION_BTN, "hover:text-danger")}
                          title={`Remove worktree ${w.branch ?? w.path}`}
                          onClick={() => removeTask(p, w)}
                        >
                          <Trash2 size={11} />
                        </button>
                      </>
                    }
                  >
                    {renderSessions(sessionsIn(p, w))}
                    <MoreSessions sessions={moreSessionsIn(p, w)} onOpen={openDaemonSession} />
                  </TreeNode>
                ))}
              </>
            )}
          </TreeNode>
        );
      })}
      {newSession && (
        <NewSessionModal
          client={client}
          preset={newSession.preset}
          onClose={() => setNewSession(null)}
          onCreated={refresh}
        />
      )}
      {newTask && (
        <NewTaskModal
          client={client}
          project={newTask.project}
          onClose={() => setNewTask(null)}
          onCreated={refresh}
        />
      )}
    </div>
  );
}
