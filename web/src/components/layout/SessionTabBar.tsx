import { useRef } from "react";
import { FileMinus, FileText, Network, Workflow, X } from "lucide-react";
import { useSessionManager, type SessionStatus } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";
import { cn } from "../../lib/utils";
import {
  formatAutomationTriggeredAt,
  getAutomationSessionOrigin,
} from "../../features/sessions/openSession";

const STATUS_DOT: Record<SessionStatus, string> = {
  running: "bg-primary",
  awaiting_approval: "bg-warning",
  idle: "bg-success",
  error: "bg-danger",
};

/** subagent 详情 tab id 前缀。 */
const SUBAGENT_PREFIX = "subagent:";

/** 文件预览 tab id 前缀。 */
const PREVIEW_PREFIX = "preview:";

/** 文件 diff tab id 前缀。 */
const DIFF_PREFIX = "diff:";

/** workgraph 主区 tab id 前缀（无元数据，前缀本身即可渲染）。 */
const WORKGRAPH_PREFIX = "workgraph:";

/** 会话 tab 栏：每个打开的会话、subagent 详情或文件预览一个 tab。点击激活、
 *  中键/X 关闭、HTML5 拖拽排序。subagent tab 用 Network 图标，预览 tab 用
 *  FileText 图标（标签取文件名，title 悬浮完整 relPath），会话 tab 用状态点。 */
export function SessionTabBar() {
  const openTabs = useUiStore((s) => s.openTabs);
  const entries = useSessionManager((s) => s.entries);
  const subagentTabs = useUiStore((s) => s.subagentTabs);
  const previewTabs = useUiStore((s) => s.previewTabs);
  const diffTabs = useUiStore((s) => s.diffTabs);
  const activeTabId = useUiStore((s) => s.activeTabId);
  const sessionOriginsRevision = useUiStore((s) => s.sessionOriginsRevision);
  const dragId = useRef<string | null>(null);

  const activate = (id: string) => {
    // subagent/preview tab 只切活动 tab，不动活跃会话（Composer 仍指当前会话）。
    if (
      id.startsWith(SUBAGENT_PREFIX) ||
      id.startsWith(PREVIEW_PREFIX) ||
      id.startsWith(DIFF_PREFIX) ||
      id.startsWith(WORKGRAPH_PREFIX)
    ) {
      useUiStore.getState().setActiveTab(id);
    } else {
      useSessionManager.getState().setActive(id);
      // uiSync 只在 activeId 变化时同步 activeTabId；从 subagent/preview tab
      // 点回当前活跃会话时 activeId 前后相同，必须显式切回，否则界面停在原 tab。
      useUiStore.getState().setActiveTab(id);
    }
  };

  const close = (id: string) => {
    const ui = useUiStore.getState();
    const next = ui.closeTab(id);
    if (ui.activeTabId !== id) return;
    if (!next) {
      // Last tab closed — no active session; the center pane falls back to
      // the welcome screen.
      useUiStore.getState().setActiveTab(null);
      useSessionManager.getState().clearActive();
      return;
    }
    if (
      next.startsWith(SUBAGENT_PREFIX) ||
      next.startsWith(PREVIEW_PREFIX) ||
      next.startsWith(DIFF_PREFIX) ||
      next.startsWith(WORKGRAPH_PREFIX)
    ) {
      ui.setActiveTab(next);
    } else {
      useSessionManager.getState().setActive(next);
    }
  };

  if (openTabs.length === 0) return null;

  return (
    // `min-h-9` rather than a fixed `h-9`: an origin tab carries a second
    // line (name + trigger time) and the strip below is `overflow-x-auto`,
    // which clips the vertical axis too. A fixed bar height would hide the
    // origin row entirely.
    <div className="flex min-h-9 shrink-0 items-stretch border-b border-border bg-sidebar">
      <div className="flex min-w-0 flex-1 items-end gap-0.5 overflow-x-auto px-1">
        {openTabs.map((id) => {
          const isSubagent = id.startsWith(SUBAGENT_PREFIX);
          const isPreview = id.startsWith(PREVIEW_PREFIX);
          const isDiff = id.startsWith(DIFF_PREFIX);
          const isWorkgraph = id.startsWith(WORKGRAPH_PREFIX);
          const meta = isSubagent ? subagentTabs[id] : undefined;
          const previewMeta = isPreview ? previewTabs[id] : undefined;
          const diffMeta = isDiff ? diffTabs[id] : undefined;
          const entry =
            !isSubagent && !isPreview && !isDiff && !isWorkgraph ? entries[id] : undefined;
          if (!meta && !previewMeta && !diffMeta && !entry && !isWorkgraph) return null;
          const active = id === activeTabId;
          const previewLabel = previewMeta
            ? previewMeta.relPath.split("/").pop() || previewMeta.relPath
            : null;
          const diffLabel = diffMeta ? diffMeta.relPath.split("/").pop() || diffMeta.relPath : null;
          const title = isWorkgraph ? "Work Graph" : (meta?.label ?? entry?.name ?? id);
          // Read the revision so an origin hydrated after its entry appears
          // refreshes the real title area too.
          void sessionOriginsRevision;
          const origin = entry ? getAutomationSessionOrigin(entry.id) : null;
          return (
            <div
              key={id}
              data-active={active}
              draggable
              onDragStart={(e) => {
                e.dataTransfer.setData("text/plain", id);
                dragId.current = id;
              }}
              onDragEnd={() => (dragId.current = null)}
              onDragOver={(e) => e.preventDefault()}
              onDrop={() => {
                if (dragId.current && dragId.current !== id) {
                  useUiStore.getState().moveTab(dragId.current, id);
                }
                dragId.current = null;
              }}
              className={cn(
                "group flex min-h-8 max-w-40 cursor-pointer items-center gap-1.5 rounded-t-md border border-b-0 border-transparent px-2.5 text-[12px]",
                origin && "min-h-12 max-w-80 shrink-0 py-1",
                active
                  ? "border-border bg-background text-foreground"
                  : "text-muted-foreground hover:bg-accent",
              )}
              onClick={() => activate(id)}
              onAuxClick={(e) => {
                if (e.button === 1) close(id);
              }}
            >
              {isSubagent ? (
                <Network size={12} className="shrink-0 text-primary" />
              ) : isWorkgraph ? (
                <Workflow size={12} className="shrink-0 text-primary" />
              ) : isDiff ? (
                <FileMinus size={12} className="shrink-0 text-primary" />
              ) : isPreview ? (
                <FileText size={12} className="shrink-0 text-primary" />
              ) : (
                <span
                  className={cn(
                    "h-1.5 w-1.5 shrink-0 rounded-full",
                    entry ? STATUS_DOT[entry.status] : "",
                  )}
                />
              )}
              <div
                className={cn(
                  "flex min-w-0 max-w-full items-center gap-1.5",
                  origin && "flex-col items-start gap-0.5",
                )}
              >
                <span
                  className="truncate"
                  title={
                    previewMeta ? previewMeta.relPath : diffMeta ? diffMeta.relPath : undefined
                  }
                >
                  {previewLabel ?? diffLabel ?? title}
                </span>
                {origin && (
                  <span
                    aria-label={`${origin.label.replace(" · ", " ")} session origin`}
                    className="max-w-full truncate text-[10px] leading-none text-primary"
                  >
                    {origin.label}
                    {origin.triggeredAt && (
                      <time dateTime={origin.triggeredAt}>
                        {` · ${formatAutomationTriggeredAt(origin.triggeredAt)}`}
                      </time>
                    )}
                  </span>
                )}
              </div>
              <button
                type="button"
                data-close
                aria-label={`Close ${previewLabel ?? title}`}
                className="ml-0.5 hidden rounded-sm p-0.5 hover:bg-accent group-hover:block"
                onClick={(e) => {
                  e.stopPropagation();
                  close(id);
                }}
              >
                <X size={11} />
              </button>
            </div>
          );
        })}
      </div>
    </div>
  );
}
