import { Fragment, memo, useEffect, useMemo, useRef, useState } from "react";
import type { ComponentPropsWithoutRef } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { ChevronDown, ChevronUp } from "lucide-react";
import { useSessionStore } from "../../state/sessionContext";
import type { DisplayMessage } from "../../state/sessionStore";
import { cn } from "../../lib/utils";
import { Button } from "../../components/ui/button";
import { RunningToolCard, ToolCallCard } from "./ToolCallCard";
import { BackgroundReceiptCard } from "./BackgroundReceiptCard";
import { BackgroundTaskCard } from "./BackgroundTaskCard";
import { RuntimeNoticeCard } from "./RuntimeNoticeCard";
import { ShellBlockCard } from "./ShellBlockCard";
import { deriveToolRuns, type ToolRunItem } from "./toolRuns";
import { describeTool } from "./toolDescribe";
import { CodeBlock } from "./CodeBlock";
import { MermaidBlock } from "./MermaidBlock";

/**
 * Render assistant content as GFM Markdown. Re-parses on every render — for
 * MVP-scale streamed output this is acceptable; if huge outputs become a
 * problem, throttle with requestAnimationFrame (design D3 risk note).
 *
 * Only assistant output is Markdown-rendered. User input stays plain text so a
 * user's literal typing (e.g. `## foo`) isn't misread as formatting.
 */

/**
 * react-markdown v10 routes both inline and fenced code through `code`, but
 * only fenced blocks carry a `language-xxx` className. Route fenced blocks to
 * <CodeBlock> (syntax highlighting); leave inline code to the wrapper's
 * descendant-selector styling ([&_code]:… on the Markdown container).
 */
function MarkdownCode(props: ComponentPropsWithoutRef<"code">) {
  const { className, children } = props;
  const match = /language-(\w+)/.exec(className ?? "");
  // Inline code (no language class) — render as-is; wrapper classes style it.
  if (!match) return <code className={className}>{children}</code>;

  const text = String(children).replace(/\n$/, "");
  // Diagram languages render as figures, not highlighted code.
  if (match[1] === "mermaid") return <MermaidBlock value={text} />;
  return <CodeBlock language={match[1]} value={text} />;
}

/** GFM typography expressed as descendant selectors on the wrapper. */
const MARKDOWN_CLASSES = cn(
  "leading-relaxed",
  "[&>*:first-child]:mt-0 [&>*:last-child]:mb-0",
  "[&_p]:my-2 [&_p]:leading-relaxed",
  "[&_h1]:my-3 [&_h1]:text-[1.3em] [&_h1]:font-semibold [&_h1]:leading-snug",
  "[&_h2]:my-3 [&_h2]:text-[1.15em] [&_h2]:font-semibold [&_h2]:leading-snug",
  "[&_h3]:my-3 [&_h3]:text-[1.05em] [&_h3]:font-semibold [&_h3]:leading-snug",
  "[&_h4]:my-3 [&_h4]:font-semibold [&_h4]:leading-snug",
  "[&_ul]:my-1.5 [&_ul]:list-disc [&_ul]:pl-5",
  "[&_ol]:my-1.5 [&_ol]:list-decimal [&_ol]:pl-5",
  "[&_li]:my-0.5 [&_li>p]:my-0.5",
  "[&_a]:text-primary [&_a]:no-underline [&_a:hover]:underline",
  "[&_blockquote]:my-2 [&_blockquote]:border-l-[3px] [&_blockquote]:border-border [&_blockquote]:py-0.5 [&_blockquote]:pl-3.5 [&_blockquote]:text-muted-foreground",
  "[&_code]:rounded-sm [&_code]:bg-background [&_code]:px-1 [&_code]:py-0.5 [&_code]:font-mono [&_code]:text-[0.85em]",
  // 自适应换行：内联 code（长路径/命令）与链接在任意字符处断行；代码块
  // pre 内的代码同样按字符断行，不再出现块级横向滚动条；表格改为块级 +
  // 自动布局收缩到容器宽度（display:block 后内部仍按匿名 table 盒渲染，
  // 列对齐保留），宽表不再撑破布局。
  "[&_code]:[overflow-wrap:anywhere] [&_a]:break-all",
  "[&_pre]:whitespace-pre-wrap [&_pre]:[overflow-wrap:anywhere] [&_pre]:break-all",
  "[&_table]:block [&_table]:table-fixed [&_table]:w-full [&_table]:[overflow-wrap:anywhere]",
  "[&_pre]:my-2.5 [&_pre]:overflow-x-auto [&_pre]:rounded-md [&_pre]:border [&_pre]:border-border [&_pre]:bg-background! [&_pre]:px-3.5 [&_pre]:py-2.5",
  "[&_pre_code]:bg-transparent [&_pre_code]:p-0 [&_pre_code]:text-[0.82em] [&_pre_code]:leading-normal",
  "[&_table]:my-2.5 [&_table]:border-collapse [&_table]:text-[0.88em]",
  "[&_th]:border [&_th]:border-border [&_th]:px-2 [&_th]:py-1 [&_th]:text-left",
  "[&_td]:border [&_td]:border-border [&_td]:px-2 [&_td]:py-1",
  "[&_hr]:my-3 [&_hr]:border-border",
);

/** GFM renderer shared with the file preview panel (.md files). */
export function Markdown({ children }: { children: string }) {
  return (
    <div className={MARKDOWN_CLASSES}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{ code: MarkdownCode }}
        // Disallow raw HTML — assistant output must not inject markup. Images
        // are also disabled for now (no origin trust on tool-produced text).
        disallowedElements={["script", "style", "img", "iframe"]}
        unwrapDisallowed
      >
        {children}
      </ReactMarkdown>
    </div>
  );
}

/**
 * Timeline-mode tool entry: a running placeholder while the tool executes,
 * a result card once tool_result arrives, and a plain-text fallback for
 * standalone tool messages from saved history that carry no parsed result.
 */
function ToolEntry({ m }: { m: DisplayMessage }) {
  // The `background` tool is tracked by the store (live timer + completion
  // mirror); render its terminal-style card instead of the generic one.
  if (m.toolName === "background") return <BackgroundTrackedEntry msgId={m.id} fallback={m} />;
  if (m.streaming) return <RunningToolCard name={m.toolName ?? "tool"} args={m.toolArgs} />;
  if (m.toolExec) return <ToolCallCard exec={m.toolExec} />;
  if (m.content) {
    return (
      <div className="w-full rounded-md border border-border bg-card px-3 py-2 font-mono text-[12px] whitespace-pre-wrap text-muted-foreground">
        {m.content}
      </div>
    );
  }
  return null;
}

/**
 * Background-tool entry bound to the store's task record. The placeholder
 * opened at tool_start carries the message id, so the lookup is by `msgId`
 * (the task_id is unknown until the tool_result). Falls back to the generic
 * cards when no record exists — e.g. a `background` call replayed from a
 * history that predates task tracking, or whose start we never saw.
 */
function BackgroundTrackedEntry({ msgId, fallback }: { msgId: string; fallback: DisplayMessage }) {
  const task = useSessionStore((s) => s.backgroundTasks.find((t) => t.msgId === msgId));
  if (task) return <BackgroundTaskCard task={task} />;
  // Untracked (history that predates tracking, or a start we never saw):
  // degrade to the generic tool cards so nothing disappears.
  if (fallback.toolExec) return <ToolCallCard exec={fallback.toolExec} />;
  if (fallback.streaming) return <RunningToolCard name="background" args={fallback.toolArgs} />;
  return null;
}

/**
 * Completion receipt (daemon-injected user message). When every task in the
 * batch already has its own tracked card in the timeline, the receipt would
 * only repeat it — hide it. Otherwise (untracked tasks, or the generic
 * receipt is the only record) render the collapsed receipt card as before.
 */
function ReceiptEntry({ m }: { m: DisplayMessage }) {
  const receipt = m.backgroundReceipt!;
  const allTracked = useSessionStore((s) =>
    receipt.results.every((r) => s.backgroundTasks.some((t) => t.task_id === r.task_id)),
  );
  if (allTracked) return null;
  return <BackgroundReceiptCard results={receipt.results} messageId={receipt.messageId} />;
}

/**
 * Aggregated card for a consecutive read-only tool run: one summary line
 * (last-call description + ×N), click to expand member rows (each a normal
 * ToolCallCard / RunningToolCard in its own collapsed state) — two-layer
 * progressive expand, mirroring the TUI's tool_runs grouping.
 */
function ToolRunGroupCard({
  item,
  expanded,
  onToggle,
}: {
  item: Extract<ToolRunItem<DisplayMessage>, { kind: "group" }>;
  expanded: boolean;
  onToggle: () => void;
}) {
  const lastArgs = (item.lastArgs ?? undefined) as Record<string, unknown> | undefined;
  const lastDesc = describeTool(item.lastToolName, lastArgs, false);
  return (
    <div className="flex flex-col gap-1">
      <button
        type="button"
        onClick={onToggle}
        className="flex w-full items-center gap-1.5 rounded-md border border-border bg-card px-3 py-1.5 text-left text-[12px] text-muted-foreground hover:bg-accent/50"
      >
        <span className="text-muted-foreground">{expanded ? "▾" : "▸"}</span>
        <span className="truncate">{lastDesc}</span>
        <span className="ml-auto shrink-0 rounded-sm bg-muted px-1.5 py-0.5 font-mono text-[11px]">
          ×{item.members.length}
        </span>
      </button>
      {expanded && (
        <div className="flex flex-col gap-1 border-l-2 border-border pl-3">
          {item.members.map((m) => (
            <ToolEntry key={m.id} m={m} />
          ))}
        </div>
      )}
    </div>
  );
}

/** Reasoning trace block. The trace lives in its own scroll area
 * (`max-h-96`), so the timeline's stick-to-bottom cannot reveal new text —
 * while the message streams, this block keeps itself pinned to its own
 * bottom instead. Scrolling up inside the block pauses the follow (same
 * contract as the outer stick-to-bottom); it stays put once streaming ends. */
function ReasoningBlock({ text, live }: { text: string; live: boolean }) {
  const preRef = useRef<HTMLPreElement>(null);
  const pinnedRef = useRef(true);
  useEffect(() => {
    const el = preRef.current;
    if (el && live && pinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [text, live]);
  return (
    <div className="rounded-md border border-border bg-background text-[12px] text-muted-foreground">
      <div className="px-2 py-1 font-medium">reasoning</div>
      <pre
        ref={preRef}
        onScroll={() => {
          const el = preRef.current;
          if (el) pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
        }}
        className="max-h-96 overflow-y-auto overflow-x-hidden px-2 pb-2 whitespace-pre-wrap [overflow-wrap:anywhere]"
      >
        {text}
      </pre>
    </div>
  );
}

/** One timeline row, memoized: streamed deltas rebuild the `messages` array
 * but keep untouched message identities (sessionStore.appendAssistant), so a
 * per-frame commit re-renders ONLY the streaming bubble — completed bubbles
 * skip their ReactMarkdown re-parse and shiki re-highlight entirely. Without
 * this, long turns froze the UI (design D3). */
const MessageRow = memo(function MessageRow({
  m,
  showDivider,
}: {
  m: DisplayMessage;
  showDivider: boolean;
}) {
  return (
    <Fragment>
      {showDivider && <div className="my-2 border-t border-border" />}
      <div
        className={cn(
          "flex flex-col gap-1 px-2 py-2 sm:px-4",
          m.role === "user" &&
            !m.backgroundReceipt &&
            !m.runtimeNotice &&
            !m.shell &&
            "items-end",
        )}
      >
        {m.shell ? (
          <ShellBlockCard generation={m.shell.generation} />
        ) : m.backgroundReceipt ? (
          <ReceiptEntry m={m} />
        ) : m.runtimeNotice ? (
          <>
            <RuntimeNoticeCard notice={m.runtimeNotice} />
            {/* Reminder-prepended mixed message: the notice folds, the
                user's own trailing text stays a normal bubble below it. */}
            {m.content && (
              <div className="max-w-[85%] rounded-lg bg-primary/10 px-3 py-2 text-[13px] whitespace-pre-wrap [overflow-wrap:anywhere]">
                {m.content}
              </div>
            )}
          </>
        ) : m.role === "tool" ? (
          <ToolEntry m={m} />
        ) : (
          <>
            <div className="flex items-center gap-1.5 text-[12px] font-semibold text-foreground">
              <span
                className={cn(
                  "h-1.5 w-1.5 rounded-full",
                  m.role === "assistant" ? "bg-primary" : "bg-muted-foreground",
                )}
              />
              {m.role}
              {m.round && m.round > 1 ? ` · round ${m.round}` : ""}
              {m.streaming ? " · …" : ""}
            </div>
            {/* Reasoning is a streaming-time affordance only (TUI parity:
                reasoning never lands in the chat area): visible while the
                round streams so the user can watch progress, hidden once the
                round finalizes so long traces don't bury the answer. The text
                stays on the message for inspector/debug views. */}
            {m.streaming && m.reasoning && <ReasoningBlock text={m.reasoning} live />}
            {!m.streaming && m.role === "assistant" && !m.content && m.reasoning && (
              <div className="px-1 text-[11px] italic text-muted-foreground/70">
                reasoning only — no content this round
              </div>
            )}
            {m.content && (
              <div
                className={cn(
                  "rounded-lg px-3 py-2 text-[13px]",
                  m.role === "user"
                    ? "max-w-[85%] bg-primary/10 whitespace-pre-wrap [overflow-wrap:anywhere]"
                    : "bg-card",
                )}
              >
                {m.role === "assistant" ? (
                  <>
                    <Markdown>{m.content}</Markdown>
                    {m.streaming && (
                      <span className="animate-[pulse-cursor_1s_infinite] text-primary">▍</span>
                    )}
                  </>
                ) : (
                  m.content
                )}
              </div>
            )}
          </>
        )}
      </div>
    </Fragment>
  );
});

/** Scrolling message list with stick-to-bottom auto-scroll.
 *
 * While streaming, `messages` changes every token batch. Naively calling
 * `scrollIntoView({behavior:"smooth"})` on each change (a) queues overlapping
 * smooth animations → visible jumping, and (b) hijacks the scroll position so
 * the user cannot scroll up at all. Instead we track whether the user is
 * "pinned" near the bottom (within PIN_THRESHOLD px) via a passive scroll
 * listener, and only follow the stream while pinned — using an instant
 * scrollTop assignment (no animation to fight the user). Sending a new user
 * message re-pins the view. */
export function ChatView() {
  const messages = useSessionStore((s) => s.messages);
  const lastError = useSessionStore((s) => s.lastError);
  const [expandedRunKeys, setExpandedRunKeys] = useState<Set<string>>(() => new Set());
  const bottomRef = useRef<HTMLDivElement>(null);
  // The scroll container is the <main> wrapper in App.tsx (overflow-y-auto);
  // discovered from the bottom sentinel via closest().
  const scrollerRef = useRef<HTMLElement | null>(null);
  const pinnedRef = useRef(true);
  const PIN_THRESHOLD = 80;
  const hasMessages = messages.length > 0;

  // Jump-to-top / jump-to-bottom floating buttons. Both are driven by the
  // same scroll position state as the pinned-to-bottom tracking above: the
  // ↑ button hides at the very top, the ↓ button hides when pinned at the
  // bottom — so each button only appears when it can actually do something.
  const [atTop, setAtTop] = useState(true);
  const [atBottom, setAtBottom] = useState(true);
  const EDGE_THRESHOLD = 40;

  // MUST stay a top-level unconditional hook: this component is NOT remounted
  // on session switches, and the empty-state early return below used to skip
  // this useMemo — flipping between an empty and a non-empty session crashed
  // React with "Rendered more hooks than during the previous render" (black
  // screen). deriveToolRuns([]) returns [], so the empty branch is safe too.
  const runItems = useMemo(() => deriveToolRuns(messages), [messages]);

  // (Re)discover the scroll container when the sentinel mounts (the empty
  // state renders no sentinel, so discovery must retry once messages exist).
  useEffect(() => {
    scrollerRef.current = bottomRef.current?.closest("main") ?? null;
    const el = scrollerRef.current;
    if (!el) return;
    const onScroll = () => {
      pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < PIN_THRESHOLD;
      setAtTop(el.scrollTop <= EDGE_THRESHOLD);
      setAtBottom(el.scrollHeight - el.scrollTop - el.clientHeight <= EDGE_THRESHOLD);
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => el.removeEventListener("scroll", onScroll);
  }, [hasMessages]);

  useEffect(() => {
    // A fresh user message means a new turn is starting — re-pin so the
    // response follows even if the user had scrolled up to re-read.
    if (messages[messages.length - 1]?.role === "user") pinnedRef.current = true;
    const el = scrollerRef.current;
    if (el && pinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [messages, lastError]);

  if (messages.length === 0) {
    return (
      <div className="mt-12 text-center text-muted-foreground">
        <p>Send a message to start.</p>
        <p className="mx-auto max-w-[480px] text-[12px] leading-relaxed">
          Read-only requests (e.g. “summarize README.md”) need no approval. File-writing requests
          will pop up a permission dialog.
        </p>
      </div>
    );
  }

  return (
    <div className="flex w-full flex-col">
      <div className="mx-auto flex w-full max-w-[1100px] flex-col gap-2 px-3 pt-4 sm:px-6 sm:pt-6">
        {runItems.map((item, idx) => {
          if (item.kind === "single") {
            const m = item.message;
            const showDivider = m.role === "user" && idx > 0;
            return <MessageRow key={m.id} m={m} showDivider={showDivider} />;
          }
          const isExpanded = expandedRunKeys.has(item.memberIds[0]);
          return (
            <ToolRunGroupCard
              key={item.memberIds[0]}
              item={item}
              expanded={isExpanded}
              onToggle={() =>
                setExpandedRunKeys((prevKeys) => {
                  const next = new Set(prevKeys);
                  if (next.has(item.memberIds[0])) next.delete(item.memberIds[0]);
                  else next.add(item.memberIds[0]);
                  return next;
                })
              }
            />
          );
        })}
        {lastError && (
          <div className="flex items-center justify-between gap-2 rounded-md border border-danger bg-danger/10 px-3 py-2 font-mono text-[13px] whitespace-pre-wrap text-danger">
            <span>{lastError.message}</span>
            {lastError.retry && (
              <Button
                variant="destructive"
                size="sm"
                className="shrink-0"
                onClick={lastError.retry}
              >
                Retry
              </Button>
            )}
          </div>
        )}
        <div ref={bottomRef} />
      </div>
      {/* 一键到顶/到底浮动按钮：sticky 定位跟随聊天视口右下角。这一层是
          <main> 下的全宽兄弟节点（内容列 max-w-[1100px] 已在上方闭合），
          因此按钮锚定视口右缘：宽屏时落在内容列右侧留白区，不遮正文。
          ↑ 在顶部隐藏、↓ 在底部隐藏 —— 只在"按了才有意义"时出现。
          点击用平滑滚动；↓ 到底后 pinnedRef 恢复，流式输出继续自动跟随。 */}
      <div className="pointer-events-none sticky bottom-3 z-20 -mt-9 flex w-full justify-end pr-2">
        <div className="pointer-events-auto flex flex-col gap-1">
          {!atTop && (
            <button
              type="button"
              aria-label="滚动到顶部"
              title="滚动到顶部"
              className="flex h-8 w-8 items-center justify-center rounded-full border border-border bg-card/90 text-muted-foreground shadow-sm backdrop-blur transition-colors hover:bg-accent hover:text-foreground"
              onClick={() => {
                const el = scrollerRef.current;
                if (!el) return;
                pinnedRef.current = false;
                el.scrollTo({ top: 0, behavior: "smooth" });
              }}
            >
              <ChevronUp size={16} />
            </button>
          )}
          {!atBottom && (
            <button
              type="button"
              aria-label="滚动到底部"
              title="滚动到底部"
              className="flex h-8 w-8 items-center justify-center rounded-full border border-border bg-card/90 text-muted-foreground shadow-sm backdrop-blur transition-colors hover:bg-accent hover:text-foreground"
              onClick={() => {
                const el = scrollerRef.current;
                if (!el) return;
                pinnedRef.current = true;
                el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
              }}
            >
              <ChevronDown size={16} />
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
