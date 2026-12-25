import { useEffect, useState } from "react";
import { FileText, FolderGit2 } from "lucide-react";
import type { DaemonClient } from "../../api/client";
import type {
  ChangeArtifactsGroup,
  ChangeArtifactEntry,
} from "../../api/types";
import { useUiStore } from "../../state/uiStore";
import { cn } from "../../lib/utils";

/**
 * "Changes" tab in the Files panel — lists Comet change artifacts (active +
 * archived) as clickable entries that open in the preview panel via the
 * existing /fs/file pipeline. See `comet-artifact-links` spec.
 */

const KIND_LABEL: Record<string, string> = {
  proposal: "proposal",
  design: "design",
  tasks: "tasks",
  specs: "specs",
  plan: "plan",
  report: "report",
  handoff: "handoff",
  other: "",
};

export function ChangesTab({
  client,
  workspaceRoot,
  projectPath,
}: {
  client: DaemonClient;
  /** FilesPanel's current root — may be a session worktree; NOT used for
   *  artifact paths (comet changes live in the main checkout). */
  workspaceRoot: string;
  /** Main project path used to build artifact absolute paths. */
  projectPath?: string | null;
}) {
  const [groups, setGroups] = useState<ChangeArtifactsGroup[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  /** Collapsed group names. Absence = expanded (archived groups seed this
   *  set collapsed on first load; active groups default open). */
  const [collapsed, setCollapsed] = useState<Set<string>>(() => new Set());

  useEffect(() => {
    let cancelled = false;
    client
      .listChangeArtifacts()
      .then((resp) => {
        if (cancelled) return;
        setError(null);
        setGroups(resp.groups);
        setCollapsed((prev) => {
          // First sight of an archived group: seed it collapsed. A name the
          // user already toggled open is absent from the set — preserved.
          const next = new Set(prev);
          for (const g of resp.groups) {
            if (!g.active && !prev.has(`open:${g.change}`)) {
              next.add(g.change);
            }
          }
          return next;
        });
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        setError(e instanceof Error ? e.message : String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [client]);

  const openArtifact = (entry: ChangeArtifactEntry) => {
    // Artifacts live under the MAIN project root (never the session
    // worktree), so absolute paths are built from projectPath.
    const base = projectPath ?? workspaceRoot;
    useUiStore.getState().openPreviewTab({
      workspaceRoot: base,
      absPath: `${base}/${entry.path}`,
      relPath: entry.path,
      kind: "text",
    });
  };

  const toggleGroup = (change: string) => {
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(change)) next.delete(change);
      else next.add(change);
      return next;
    });
  };

  const isCollapsed = (g: ChangeArtifactsGroup) => collapsed.has(g.change);

  if (error) {
    return <div className="p-3 text-xs text-danger">{error}</div>;
  }
  if (groups === null) {
    return <div className="p-3 text-xs text-muted-foreground">加载中…</div>;
  }
  if (groups.length === 0) {
    return (
      <div className="flex flex-col items-start gap-2 p-3 text-xs text-muted-foreground">
        <FolderGit2 size={14} />
        <span>此项目没有 Comet change 产物。</span>
      </div>
    );
  }

  const active = groups.filter((g) => g.active);
  const archived = groups.filter((g) => !g.active);

  return (
    <div className="flex flex-col gap-2 p-2" data-testid="changes-tab">
      {[...active, ...archived].map((g) => {
        const groupCollapsed = isCollapsed(g);
        return (
          <div key={g.change} className="rounded-md border border-border">
            <button
              type="button"
              onClick={() => toggleGroup(g.change)}
              className={cn(
                "flex w-full items-center gap-1.5 px-2 py-1.5 text-left text-[12px] font-medium",
                g.active ? "text-foreground" : "text-muted-foreground",
              )}
            >
              <span className="text-muted-foreground">
                {groupCollapsed ? "▸" : "▾"}
              </span>
              <span className="truncate">{g.change}</span>
              <span
                className={cn(
                  "ml-auto shrink-0 rounded-sm px-1.5 py-0.5 text-[10px]",
                  g.active
                    ? "bg-primary/10 text-primary"
                    : "bg-muted text-muted-foreground",
                )}
              >
                {g.active ? "active" : "archived"}
              </span>
            </button>
            {!groupCollapsed && (
              <ul className="border-t border-border">
                {g.artifacts.map((a) => (
                  <li key={a.path}>
                    <button
                      type="button"
                      onClick={() => openArtifact(a)}
                      className="flex w-full items-center gap-1.5 px-3 py-1 text-left text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
                    >
                      <FileText size={11} className="shrink-0" />
                      {KIND_LABEL[a.kind] && (
                        <span className="shrink-0 rounded-sm bg-muted px-1 text-[10px]">
                          {KIND_LABEL[a.kind]}
                        </span>
                      )}
                      <span className="truncate">
                        {a.path.split("/").pop()}
                      </span>
                    </button>
                  </li>
                ))}
              </ul>
            )}
          </div>
        );
      })}
      {archived.length > 0 && (
        <p className="px-1 text-[10px] text-muted-foreground">
          {archived.length} archived change(s)
        </p>
      )}
    </div>
  );
}
