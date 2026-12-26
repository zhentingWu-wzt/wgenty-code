import { useCallback, useEffect, useRef, useState } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";

import {
  AlertCircle,
  ChevronDown,
  ChevronRight,
  Loader2,
  Network,
  RefreshCw,
  RotateCcw,
  Timer,
} from "lucide-react";
import type { DaemonClient } from "../../api/client";
import type {
  ChatMessage,
  FallbackReason,
  LocalAgentViewResponse,
  RouteSource,
} from "../../api/types";
import { buildAncestorChain, useSubagentTraceStore } from "../../state/subagentTraceStore";
import { useRateLimitStore, type RateLimitEntry } from "../../state/rateLimitStore";
import {
  directoryAncestorChain,
  useSubagentDirectoryStore,
} from "../../state/subagentDirectoryStore";
import { useUiStore } from "../../state/uiStore";
import { useSubagentComposerStore } from "../../state/subagentComposerStore";
import { stripSteeredUserMessage } from "../../agent/steering";
import { cn } from "../../lib/utils";
import { Button } from "../../components/ui/button";
import { RunningToolCard, ToolCallCard } from "../chat/ToolCallCard";
import { CrossProviderTag, ReturnedToSessionTag, TierBadge } from "./ModelRoutingBadge";

/**
 * Subagent detail panel - the content of a `subagent:<nodeId>` tab.
 *
 * Loads the subagent's local view (self + direct children) by walking the
 * capability-scoped agent API from the root session down to the target:
 *   getAgentSelf -> navigateAgentView (per ancestor level) -> target view.
 * The ancestor chain is reconstructed from the per-session directory tree
 * (durable across turns, reloads, and trace-store clears); the live trace
 * tree is only a fallback for nodes not yet present in the last directory
 * poll. Only when both sources lack the node does the panel report it as not
 * found in the session's agent tree.
 *
 * Self messages are rendered as a read-only transcript (system prompts
 * filtered out). While the subagent is still running the panel also offers a
 * message box that injects a user message via the child's inbox (consumed at
 * the next round boundary). Direct children are listed and open their own
 * detail tab on click. transcript/cancel are best-effort (the daemon only
 * grants them for root-direct children).
 */
interface Props {
  client: DaemonClient;
  nodeId: string;
  rootSessionId: string;
  label: string;
}

const REFRESH_MS = 3000;

function RateLimitCountdown({ rateLimited }: { rateLimited: RateLimitEntry }) {
  const measure = useCallback(
    () =>
      Math.max(
        Math.ceil((rateLimited.since + rateLimited.retryAfterSecs * 1000 - Date.now()) / 1000),
        0,
      ),
    [rateLimited],
  );
  const [remainSecs, setRemainSecs] = useState(measure);
  useEffect(() => {
    const tick = () => setRemainSecs(measure());
    const id = setInterval(tick, 1000);
    return () => clearInterval(id);
  }, [measure]);
  return (
    <span className="inline-flex items-center gap-1 rounded-full bg-warning/10 px-2 py-0.5 text-[11px] font-medium text-warning">
      <Timer size={11} /> 限流等待中 · 剩余 {remainSecs}s
    </span>
  );
}

function statusColor(status: string): string {
  const s = status.toLowerCase();
  if (s === "running" || s === "thinking") return "text-green-500";
  if (s === "completed" || s === "done") return "text-muted-foreground";
  if (s === "failed" || s === "error" || s === "cancelled") return "text-danger";
  if (s.includes("await")) return "text-warning";
  return "text-muted-foreground";
}

function isTerminal(status: string): boolean {
  const s = status.toLowerCase();
  return s === "completed" || s === "done" || s === "failed" || s === "error" || s === "cancelled";
}

/** route_source → 中文来源文案（与树面板硬编码风格一致，不引 i18n）。 */
const ROUTE_SOURCE_TEXT: Record<RouteSource, string> = {
  explicit: "显式",
  type_default: "类型默认",
  scored: "打分",
  classified: "分类器",
  fallback: "回退",
};

/** fallback_reason → 中文原因文案；带参数的 TierUnavailable 展开为档位名。 */
function fallbackReasonText(reason: FallbackReason): string {
  if (typeof reason === "string") {
    switch (reason) {
      case "routing_disabled":
        return "路由未启用";
      case "no_tier_models":
        return "档位无可用模型";
      case "borderline":
        return "打分处于边界";
      case "classifier_failed":
        return "分类器失败";
      case "cross_provider_return":
        return "跨厂商不可用回归";
    }
  }
  return `${reason.tier_unavailable} 档位不可用`;
}

export function SubagentDetailPanel({ client, nodeId, rootSessionId, label }: Props) {
  const liveNode = useSubagentTraceStore((s) => s.nodes.get(nodeId));
  const openSubagentTab = useUiStore((s) => s.openSubagentTab);

  const [view, setView] = useState<LocalAgentViewResponse | null>(null);
  const [targetCap, setTargetCap] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [transcript, setTranscript] = useState<unknown>(null);
  const [transcriptLoading, setTranscriptLoading] = useState(false);
  const [transcriptError, setTranscriptError] = useState<string | null>(null);
  const [cancelling, setCancelling] = useState(false);
  const [retrying, setRetrying] = useState(false);
  const [retryNotice, setRetryNotice] = useState<string | null>(null);
  // Terminal-with-leftovers: the shared queue is cleared and this inline
  // notice replaces the toast the spec asked for (the app no longer uses
  // sonner). Disappears with the next non-terminal load or tab switch.
  const [undeliveredNotice, setUndeliveredNotice] = useState<string | null>(null);
  const bottomRef = useRef<HTMLDivElement>(null);
  // The scroll container is the <main> wrapper in App.tsx (overflow-y-auto);
  // discovered from the bottom sentinel via closest(). Unlike the main chat
  // this panel does not own the scroller, so it tracks pinned-to-bottom state
  // itself: only follow new output while the user has not scrolled up.
  const scrollerRef = useRef<HTMLElement | null>(null);
  const pinnedRef = useRef(true);
  const PIN_THRESHOLD = 80;
  const [atBottom, setAtBottom] = useState(true);
  const EDGE_THRESHOLD = 40;

  const load = useCallback(async () => {
    // Prefer the durable per-session directory tree; fall back to the volatile
    // trace store when the directory has not loaded yet or is missing a
    // just-spawned node (poll lag).
    const dirTree = useSubagentDirectoryStore.getState().bySession[rootSessionId]?.tree ?? null;
    let chain = directoryAncestorChain(dirTree, nodeId);
    if (chain.length === 0) {
      chain = buildAncestorChain(useSubagentTraceStore.getState().nodes, nodeId);
    }
    if (chain.length === 0) {
      setError("未在当前会话的代理树中找到该 subagent（会话可能已重启或记录已被清理）。");
      setView(null);
      setLoading(false);
      return;
    }
    try {
      let v = await client.getAgentSelf(rootSessionId);
      let parentChildren = v.children;
      let cap: string | null = null;
      for (let i = 1; i < chain.length; i++) {
        const child = parentChildren.find((c) => c.agent_id === chain[i]);
        if (!child) throw new Error(`在父级子代理中未找到 ${chain[i]}`);
        cap = child.navigation_capability;
        v = await client.navigateAgentView(rootSessionId, child.navigation_capability);
        parentChildren = v.children;
      }
      setView(v);
      // 消费回执：按 id 移出待投递队列项（整轮每帧携带同一集合，重复调用幂等）。
      const consumed = v.self_view.consumed_message_ids ?? [];
      if (consumed.length > 0) {
        useSubagentComposerStore.getState().markChildMessagesConsumed(nodeId, consumed);
      }
      // 终态：剩余消息不会再被消费，清空并提示数量。Trace-first：the SSE
      // terminal event usually lands before the poll that would observe it, so
      // trust the trace store's node status alongside the view.
      const traceStatus =
        useSubagentTraceStore.getState().nodes.get(nodeId)?.status ?? "";
      if (isTerminal(v.self_view.status) || isTerminal(traceStatus)) {
        const discarded = useSubagentComposerStore.getState().clearChildMessages(nodeId);
        if (discarded > 0) {
          setUndeliveredNotice(`子代理已结束，${discarded} 条消息未送达`);
        }
      } else {
        setUndeliveredNotice(null);
      }
      setTargetCap(chain.length > 1 ? cap : null);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, [client, nodeId, rootSessionId]);

  // Auto-scroll to the latest message, only while pinned near the bottom.
  // Depends on a content-derived key, not the messages array itself: polling
  // replaces the array reference every REFRESH_MS, and a reference dep would
  // yank the user back to the bottom even when nothing new arrived. Uses a
  // scrollTop assignment rather than scrollIntoView (smooth scrolling queued
  // overlapping animations while streaming and hijacked the user's scroll).
  const messages = view?.self_view.messages ?? [];
  const lastMessage = messages[messages.length - 1];
  const scrollKey = `${messages.length}:${lastMessage?.content?.length ?? 0}:${
    lastMessage?.tool_calls?.length ?? 0
  }`;
  const hasView = view != null;
  useEffect(() => {
    scrollerRef.current = bottomRef.current?.closest("main") ?? null;
    const el = scrollerRef.current;
    if (!el) return;
    const onScroll = () => {
      pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < PIN_THRESHOLD;
      setAtBottom(el.scrollHeight - el.scrollTop - el.clientHeight <= EDGE_THRESHOLD);
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => el.removeEventListener("scroll", onScroll);
  }, [hasView]);
  useEffect(() => {
    const el = scrollerRef.current;
    if (el && pinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [scrollKey]);

  // Initial load on mount. Switching tabs remounts via `key={nodeId}` (App),
  // so state resets naturally. Fetching remote data on mount is a legitimate
  // effect use (React docs); setState happens inside `load`, so we disable the
  // local rule (same pattern as DirectoryPickerModal).
  const loadInitial = useCallback(() => {
    void load();
  }, [load]);
  // eslint-disable-next-line react-hooks/set-state-in-effect
  useEffect(loadInitial, [loadInitial]);

  // Poll while the subagent is still active; stop once terminal.
  const status = liveNode?.status ?? view?.self_view.status ?? "";
  useEffect(() => {
    if (!status || isTerminal(status)) return;
    const t = setInterval(() => void load(), REFRESH_MS);
    return () => clearInterval(t);
  }, [load, status]);

  // Publish the Composer routing target for the App-level Composer (the
  // panel's in-panel textarea is gone; the shared Composer owns send/stop).
  const terminalNow = isTerminal(status);
  // Terminal usually arrives via the trace store before the next poll tick
  // would observe it; the poll effect above then stops without a final load.
  // Run one final load on that flip so receipts apply and leftovers clear.
  // Idempotent: a queue already cleared returns 0 → no second toast. Skip the
  // mount pass (loadInitial already covers a view that is terminal on mount).
  const mountedRef = useRef(false);
  useEffect(() => {
    if (!mountedRef.current) {
      mountedRef.current = true;
      return;
    }
    if (!terminalNow) return;
    // Deferred like the poll tick so the rule sees no synchronous setState.
    const t = setTimeout(() => void load(), 0);
    return () => clearTimeout(t);
  }, [terminalNow, load]);
  useEffect(() => {
    useSubagentComposerStore.getState().setTarget(targetCap, rootSessionId, terminalNow, nodeId);
    return () => useSubagentComposerStore.getState().clear();
  }, [targetCap, rootSessionId, terminalNow, nodeId]);

  // Volatile rate-limit badge: driven by rate_limited / rate_limit_cleared
  // trace events keyed by nodeId; countdown ticks once a second.
  const rateLimited = useRateLimitStore((s) => s.limited.get(nodeId));

  // Lost `rate_limit_cleared` events (SSE Lagged) would pin the badge
  // forever; sweep stale entries periodically.
  useEffect(() => {
    const id = setInterval(() => useRateLimitStore.getState().sweep(), 30_000);
    return () => clearInterval(id);
  }, []);

  const loadTranscript = async () => {
    if (!targetCap) return;
    setTranscriptLoading(true);
    setTranscriptError(null);
    try {
      const r = await client.getChildTranscript(rootSessionId, targetCap);
      setTranscript(r.transcript);
    } catch (e) {
      setTranscriptError(e instanceof Error ? e.message : String(e));
    } finally {
      setTranscriptLoading(false);
    }
  };

  const retry = async () => {
    setRetrying(true);
    setRetryNotice(null);
    try {
      const r = await client.retrySubagent(rootSessionId, nodeId);
      const dispatch = r.queued
        ? `已加入会话队列（第 ${r.queue_position ?? 1} 位），当前运行结束后自动重派。`
        : "重试指令已发送，父代理正在重新派发该子代理。";
      setRetryNotice(
        r.resumed
          ? `${dispatch}已带上之前尝试的进度上下文（结论与已完成的步骤），新子代理将接着继续而不是从头开始。`
          : `${dispatch}未找到历史上下文（守护进程可能已重启），新子代理将从头开始。`,
      );
    } catch (e) {
      setRetryNotice(`重试失败：${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setRetrying(false);
    }
  };

  const cancel = async () => {
    if (!targetCap) return;
    setCancelling(true);
    try {
      await client.cancelChild(rootSessionId, targetCap);
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setCancelling(false);
    }
  };

  if (loading && !view) {
    return (
      <div className="flex h-full items-center justify-center gap-2 text-muted-foreground">
        <Loader2 size={16} className="animate-spin" /> 加载中…
      </div>
    );
  }
  if (error && !view) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 px-6 text-center text-muted-foreground">
        <AlertCircle size={20} />
        <span className="max-w-[420px] text-[13px]">{error}</span>
        <Button
          variant="outline"
          size="sm"
          onClick={() => {
            setLoading(true);
            void load();
          }}
        >
          <RefreshCw size={13} /> 重试
        </Button>
      </div>
    );
  }
  if (!view) return null;

  const self = view.self_view;
  const curStatus = liveNode?.status ?? self.status;
  const elapsed = liveNode?.elapsedMs ?? self.elapsed_ms;
  const tokens = liveNode?.cumulativeTokens ?? self.cumulative_tokens;
  const terminal = isTerminal(curStatus);
  const failed = curStatus.toLowerCase() === "failed" || curStatus.toLowerCase() === "error";
  // 路由依据数据源优先级（brief 契约，三级均保留）：self_view → children 中
  // 同 agent_id 节点 → live trace。children 一级为防御性读取：按契约保留，但
  // 实际 local view 的 children 是目标的子代、一般不含自身，通常由 trace 回落。
  const routing =
    self.model_routing ??
    view.children.find((c) => c.agent_id === nodeId)?.model_routing ??
    liveNode?.model_routing ??
    null;

  return (
    <div className="mx-auto flex max-w-[1100px] flex-col gap-3 px-3 py-4 sm:px-6">
      {/* Header */}
      <div className="flex items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-2">
          <Network size={16} className="shrink-0 text-primary" />
          <h2 className="truncate text-[15px] font-semibold">{self.label || label}</h2>
          <span className={cn("shrink-0 text-[12px]", statusColor(curStatus))}>{curStatus}</span>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {failed && (
            <Button variant="outline" size="sm" disabled={retrying} onClick={() => void retry()}>
              {retrying ? <Loader2 size={13} className="animate-spin" /> : <RotateCcw size={13} />}
              重试
            </Button>
          )}
          {targetCap && !terminal && (
            <Button variant="outline" size="sm" disabled={cancelling} onClick={() => void cancel()}>
              {cancelling ? "取消中…" : "取消"}
            </Button>
          )}
          <Button variant="ghost" size="sm" onClick={() => void load()}>
            <RefreshCw size={13} /> 刷新
          </Button>
        </div>
      </div>

      {retryNotice && (
        <div className="rounded-md border border-border bg-muted/40 px-3 py-2 text-[12px] text-muted-foreground">
          {retryNotice}
        </div>
      )}
      {undeliveredNotice && (
        <div
          role="status"
          className="rounded-md border border-warning/40 bg-warning/10 px-3 py-2 text-[12px] text-warning"
        >
          {undeliveredNotice}
        </div>
      )}

      {/* Meta */}
      <div className="flex flex-wrap gap-3 text-[12px] text-muted-foreground">
        {routing && (
          <span className="inline-flex items-center gap-1">
            <span>{`${routing.provider}/${routing.model}`}</span>
            <TierBadge tier={routing.tier} />
            <span>
              {`来源：${ROUTE_SOURCE_TEXT[routing.route_source]}`}
              {routing.fallback_reason != null &&
                `（${fallbackReasonText(routing.fallback_reason)}）`}
            </span>
            {routing.cross_provider && <CrossProviderTag />}
            {routing.returned_to_session && <ReturnedToSessionTag />}
          </span>
        )}
        <span>⏱ {(elapsed / 1000).toFixed(1)}s</span>
        {tokens > 0 && <span>{(tokens / 1000).toFixed(1)}k tokens</span>}
        {self.round != null && (
          <span>
            round {self.round}
            {self.max_rounds ? `/${self.max_rounds}` : ""}
          </span>
        )}
        {liveNode?.currentTool && <span className="text-primary">🔧 {liveNode.currentTool}</span>}
        {rateLimited && (
          <RateLimitCountdown
            key={`${rateLimited.since}:${rateLimited.retryAfterSecs}`}
            rateLimited={rateLimited}
          />
        )}
      </div>

      {/* Messages */}
      <SubagentMessages messages={self.messages} textSnapshot={self.text_snapshot} />

      {/* Live reasoning + text stream (SSE deltas). Reasoning renders as a
          collapsible bubble; the terminal `result` replaces both. */}
      {!terminal && liveNode?.liveReasoning && (
        <ReasoningCard text={liveNode.liveReasoning} streaming />
      )}
      {!terminal && liveNode?.liveText && <LiveTextCard text={liveNode.liveText} streaming />}
      {terminal && liveNode?.resultText && <LiveTextCard text={liveNode.resultText} />}

      {/* Direct children */}
      {view.children.length > 0 && (
        <div className="flex flex-col gap-1">
          <div className="text-[12px] font-semibold text-muted-foreground">
            子代理 ({view.children.length})
          </div>
          <ul className="flex flex-col gap-0.5">
            {view.children.map((c) => (
              <li key={c.agent_id}>
                <button
                  type="button"
                  className="flex w-full items-center gap-2 rounded-md px-2 py-1 text-left text-[12px] hover:bg-accent"
                  onClick={() =>
                    openSubagentTab({
                      nodeId: c.agent_id,
                      label: c.label || c.agent_id,
                      rootSessionId,
                    })
                  }
                >
                  <Network size={12} className="shrink-0 text-muted-foreground" />
                  <span className="min-w-0 flex-1 truncate">{c.label || c.agent_id}</span>
                  <span className={cn("shrink-0", statusColor(c.status))}>{c.status}</span>
                </button>
              </li>
            ))}
          </ul>
        </div>
      )}

      {/* Full transcript (best-effort; root-direct children only) */}
      {targetCap && (
        <div className="rounded-md border border-border bg-card">
          <div className="flex items-center gap-2 px-3 py-2">
            <Button
              variant="ghost"
              size="sm"
              onClick={() => void loadTranscript()}
              disabled={transcriptLoading}
            >
              {transcriptLoading ? "加载中…" : "查看完整 transcript"}
            </Button>
            {transcriptError && <span className="text-[12px] text-danger">{transcriptError}</span>}
          </div>
          {transcript != null && (
            <pre className="max-h-96 overflow-auto border-t border-border px-3 py-2 text-[11px] whitespace-pre-wrap">
              {typeof transcript === "string" ? transcript : JSON.stringify(transcript, null, 2)}
            </pre>
          )}
        </div>
      )}
      <div ref={bottomRef} />
      {/* Jump-to-bottom: only visible after the user scrolls up (un-pins the
          auto-follow). Clicking re-pins and returns to the latest message. */}
      {!atBottom && (
        <div className="pointer-events-none sticky bottom-3 z-20 flex w-full justify-end pr-2">
          <button
            type="button"
            aria-label="滚动到底部"
            title="滚动到底部"
            className="pointer-events-auto flex h-8 w-8 items-center justify-center rounded-full border border-border bg-card/90 text-muted-foreground shadow-sm backdrop-blur transition-colors hover:bg-accent hover:text-foreground"
            onClick={() => {
              const el = scrollerRef.current;
              if (!el) return;
              pinnedRef.current = true;
              el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
            }}
          >
            <ChevronDown size={16} />
          </button>
        </div>
      )}
    </div>
  );
}

/**
 * Markdown bubble for live (streaming) or terminal assistant text. The whole
 * accumulated buffer renders inside a scroll-capped container; per-line tail
 * truncation is intentionally not used because it would slice markdown
 * structures. The buffer is best-effort — SSE Lagged drops are tolerated; the
 * terminal event's `result` replaces it once the node finishes.
 */
function LiveTextCard({ text, streaming = false }: { text: string; streaming?: boolean }) {
  const tailRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const tail = tailRef.current;
    if (streaming && tail) tail.scrollTop = tail.scrollHeight;
  }, [streaming, text]);

  return (
    <div
      ref={tailRef}
      className="max-h-64 overflow-y-auto rounded-md border border-border bg-muted/40 px-3 py-2 text-[13px]"
    >
      <ReactMarkdown remarkPlugins={[remarkGfm]}>{text}</ReactMarkdown>
      {streaming && <span className="animate-pulse text-muted-foreground">▍</span>}
    </div>
  );
}

/**
 * Collapsible reasoning bubble (default collapsed). Visually distinct from the
 * assistant text bubble so the chain of thought reads as supporting detail.
 */
function ReasoningCard({ text, streaming = false }: { text: string; streaming?: boolean }) {
  const [expanded, setExpanded] = useState(false);
  return (
    <div className="rounded-md border border-dashed border-border bg-muted/20 px-3 py-2 text-[12px] italic text-muted-foreground">
      <button
        type="button"
        className="flex w-full items-center gap-1 text-left"
        onClick={() => setExpanded((v) => !v)}
      >
        {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
        思考过程（{text.length} 字符）{streaming ? "· 生成中" : ""}
      </button>
      {expanded && (
        <div className="mt-1">
          <ReactMarkdown remarkPlugins={[remarkGfm]}>{text}</ReactMarkdown>
        </div>
      )}
    </div>
  );
}

/** Read-only rendering of a subagent's captured ChatMessages. */
function SubagentMessages({
  messages,
  textSnapshot,
}: {
  messages: ChatMessage[];
  textSnapshot?: string | null;
}) {
  // System messages are the subagent's instruction prompt, not conversation;
  // the main chat hides them too, so skip them here.
  const visible = messages.filter((m) => m.role !== "system");

  if (visible.length === 0) {
    if (textSnapshot) {
      return (
        <div className="rounded-md border border-border bg-card p-3 text-[13px] whitespace-pre-wrap">
          {textSnapshot}
        </div>
      );
    }
    return <div className="text-[12px] text-muted-foreground">暂无消息。</div>;
  }

  // Index role:"tool" results by tool_call_id so each tool call renders as one
  // collapsed ToolCallCard (call + result paired) instead of flat chips; the
  // tool messages themselves are skipped — they are shown inside their card.
  const toolResults = new Map<string, ChatMessage>();
  for (const m of visible) {
    if (m.role === "tool" && m.tool_call_id) toolResults.set(m.tool_call_id, m);
  }
  const pairedToolIds = new Set<string>();
  for (const m of visible) {
    if (m.role === "assistant" && m.tool_calls) {
      for (const tc of m.tool_calls) {
        if (toolResults.has(tc.id)) pairedToolIds.add(tc.id);
      }
    }
  }

  return (
    <div className="flex flex-col gap-2">
      {visible.map((m, i) => {
        if (m.role === "tool") {
          // Unpaired tool results (their assistant tool_calls entry was
          // compacted away) render as a standalone card so nothing is lost.
          if (!m.tool_call_id || pairedToolIds.has(m.tool_call_id)) return null;
          const content = m.content ?? "";
          const success = !looksLikeToolError(content);
          return (
            <ToolCallCard
              key={`unpaired-${i}`}
              exec={{
                call: {
                  id: m.tool_call_id ?? `tool-${i}`,
                  type: "function",
                  function: { name: "tool", arguments: "{}" },
                },
                response: { success, content },
              }}
            />
          );
        }
        return (
          <div
            key={i}
            className={cn(
              "flex flex-col gap-1 rounded-lg px-3 py-2",
              m.role === "user" ? "bg-primary/10 items-end" : "bg-card",
            )}
          >
            <div className="flex items-center gap-1.5 text-[12px] font-semibold text-foreground">
              <span
                className={cn(
                  "h-1.5 w-1.5 rounded-full",
                  m.role === "assistant" ? "bg-primary" : "bg-muted-foreground",
                )}
              />
              {m.role}
            </div>
            {m.content && (
              <div className={cn("text-[13px]", m.role === "user" && "max-w-[85%]")}>
                {m.role === "assistant" ? (
                  <Markdown>{m.content}</Markdown>
                ) : (
                  // Steered ("send now") user input arrives wrapped in a
                  // `<steered-user-message>` envelope for the model; the
                  // transcript shows only what the user typed.
                  <span className="whitespace-pre-wrap">
                    {m.role === "user" ? stripSteeredUserMessage(m.content) : m.content}
                  </span>
                )}
              </div>
            )}
            {m.tool_calls && m.tool_calls.length > 0 && (
              <div className="flex w-full flex-col gap-1">
                {m.tool_calls.map((tc) => {
                  const result = toolResults.get(tc.id);
                  return result ? (
                    <ToolCallCard
                      key={tc.id}
                      exec={{
                        call: tc,
                        response: {
                          success: !looksLikeToolError(result.content ?? ""),
                          content: result.content,
                        },
                      }}
                    />
                  ) : (
                    <RunningToolCard
                      key={tc.id}
                      name={tc.function.name}
                      args={parseArgs(tc.function.arguments)}
                    />
                  );
                })}
              </div>
            )}
          </div>
        );
      })}
    </div>
  );
}

/** Best-effort detection of a failed tool result from its serialized body. */
function looksLikeToolError(content: string): boolean {
  const trimmed = content.trimStart();
  if (trimmed.startsWith("Error") || trimmed.startsWith("Tool '")) return true;
  try {
    const parsed = JSON.parse(trimmed) as { success?: unknown };
    return parsed.success === false;
  } catch {
    return false;
  }
}

/** Best-effort parse of a tool call's JSON argument string. */
function parseArgs(argsJson: string): Record<string, unknown> {
  try {
    return JSON.parse(argsJson) as Record<string, unknown>;
  } catch {
    return {};
  }
}

/** Compact GFM markdown renderer for read-only subagent output. */
function Markdown({ children }: { children: string }) {
  return (
    <div
      className={cn(
        "leading-relaxed",
        "[&_p]:my-1.5",
        "[&_ul]:my-1 [&_ul]:list-disc [&_ul]:pl-5",
        "[&_ol]:my-1 [&_ol]:list-decimal [&_ol]:pl-5",
        "[&_li]:my-0.5",
        "[&_code]:rounded [&_code]:bg-background [&_code]:px-1 [&_code]:font-mono [&_code]:text-[0.85em] [&_code]:[overflow-wrap:anywhere]",
        "[&_pre]:my-2 [&_pre]:whitespace-pre-wrap [&_pre]:[overflow-wrap:anywhere] [&_pre]:rounded-md [&_pre]:border [&_pre]:border-border [&_pre]:bg-background [&_pre]:px-3 [&_pre]:py-2",
      )}
    >
      <ReactMarkdown remarkPlugins={[remarkGfm]}>{children}</ReactMarkdown>
    </div>
  );
}
