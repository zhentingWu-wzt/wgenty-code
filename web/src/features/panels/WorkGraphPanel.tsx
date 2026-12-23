import { useCallback, useState } from "react";
import { Maximize2 } from "lucide-react";
import type { DaemonClient } from "../../api/client";
import type {
  WorkGraphAuditEventDto,
  WorkGraphPlanDto,
  WorkGraphSessionSnapshot,
} from "../../api/types";
import { usePolling } from "../../hooks/usePolling";
import { useSessionManager } from "../../state/sessionManager";
import { useUiStore } from "../../state/uiStore";

/**
 * Work-Graph 壳组件（Task 2）：
 *  - WorkGraphOverview：右栏紧凑视图（竖向 compact PlanGraph + stage 行 +
 *    锚点相位 + Expand 按钮），轮询 GET /workgraph 并锁定当前 active session。
 *  - WorkGraphDetail：主区域 tab 的全尺寸视图（横向 PlanGraph + 节点链 +
 *    分解单元 + 审计流），锁定调用方传入的 sessionId；快照消失时显示
 *    "Work-Graph ended / no active runtime" 占位（不自动关闭 tab）。
 * 图布局不引入图库依赖：≤8 节点的有界 plan 用最长路径分层自绘即可。
 */

// ── 布局常量（SVG 自然宽度，容器横向滚动兜底 3 层以上的图） ─────────────────
const NODE_W = 84;
const NODE_H = 30;
const COL_GAP = 46;
const ROW_GAP = 12;
const PAD = 6;

/** Plan 节点角色 → 配色（与 Mermaid 渲染器的语义一致：readonly 白 / mutate 黄 / spawn 绿）。 */
const ROLE_COLORS: Record<string, { fill: string; stroke: string }> = {
  GeneralPurpose: { fill: "#e8f5e9", stroke: "#2e7d32" },
  RootCause: { fill: "#ede7f6", stroke: "#6a1b9a" },
  Verification: { fill: "#e3f2fd", stroke: "#1565c0" },
  HumanReview: { fill: "#fff8e1", stroke: "#f57c00" },
};

const DEFAULT_ROLE_COLOR = { fill: "#eceff1", stroke: "#546e7a" };

function roleColor(role: string) {
  return ROLE_COLORS[role] ?? DEFAULT_ROLE_COLOR;
}

/** 最长路径分层（plan 校验保证无环）。分层结果与渲染方向无关：
 * 横向还是竖向由 PlanGraph 的 layout prop 决定。 */
export function assignLayers(
  nodes: { id: string }[],
  edges: { from: string; to: string }[],
): Map<string, number> {
  const layer = new Map(nodes.map((n) => [n.id, 0]));
  for (let i = 0; i < nodes.length; i += 1) {
    let changed = false;
    for (const e of edges) {
      const next = (layer.get(e.from) ?? 0) + 1;
      if (next > (layer.get(e.to) ?? 0)) {
        layer.set(e.to, next);
        changed = true;
      }
    }
    if (!changed) break;
  }
  return layer;
}

/** route（snake_case）→ plan 节点 id。锚点相位路由没有对应 plan 节点。 */
function nodeForRoute(
  plan: WorkGraphPlanDto,
  route: string,
): string | null {
  const byId: Record<string, string> = {
    implement: "implement",
    root_cause: "diagnose",
    verify_gate: "verify",
  };
  if (byId[route] && plan.nodes.some((n) => n.id === byId[route])) {
    return byId[route];
  }
  const byRole: Record<string, string> = {
    implement: "GeneralPurpose",
    root_cause: "RootCause",
    human_review: "HumanReview",
    verify_gate: "Verification",
  };
  const role = byRole[route];
  const hit = role ? plan.nodes.find((n) => n.role === role) : undefined;
  return hit?.id ?? null;
}

/** 最近一次 route_selected 事件（当前执行 stage 的权威来源）。 */
function currentRoute(events: WorkGraphAuditEventDto[]): string | null {
  for (let i = events.length - 1; i >= 0; i -= 1) {
    if (events[i].kind === "route_selected" && events[i].route) {
      return events[i].route;
    }
  }
  return null;
}

/** 锚点相位是否已通过（全部命令 exit 0）。 */
function anchorPassed(
  events: WorkGraphAuditEventDto[],
  anchor: string,
): boolean {
  return events.some(
    (e) =>
      e.kind === "anchor_completed" &&
      e.anchor === anchor &&
      e.commands.length > 0 &&
      e.commands.every((c) => c.exit_code === 0),
  );
}

const PHASE_LABEL: Record<string, string> = {
  compile_anchor: "Compile",
  test_anchor: "Test",
  verify_gate: "Verify",
};

const STATUS_DOT: Record<string, string> = {
  running: "bg-blue-500",
  verifying: "bg-amber-500",
  verified: "bg-green-600",
  failed: "bg-red-500",
  pending: "bg-muted-foreground",
};

const ROUTE_LABEL: Record<string, string> = {
  root_cause: "diagnose",
  implement: "implement",
  compile_anchor: "compile",
  test_anchor: "test",
  verify_gate: "verify",
  human_review: "human review",
  complete: "complete",
  escalate: "escalate",
};

export function PlanGraph({
  plan,
  events,
  layout = "horizontal",
  compact = false,
}: {
  plan: WorkGraphPlanDto;
  events: WorkGraphAuditEventDto[];
  layout?: "horizontal" | "vertical";
  compact?: boolean;
}) {
  const layers = assignLayers(plan.nodes, plan.edges);
  const activeRoute = currentRoute(events);
  const activeNode = activeRoute ? nodeForRoute(plan, activeRoute) : null;

  // compact：节点 48×20px 只显示 id；否则 84×30px 双行文本。
  const nodeW = compact ? 48 : NODE_W;
  const nodeH = compact ? 20 : NODE_H;
  const colGap = compact ? 16 : COL_GAP;
  const rowGap = compact ? 8 : ROW_GAP;

  // 按层分组定位。
  const byLayer = new Map<number, { id: string; role: string }[]>();
  for (const n of plan.nodes) {
    const l = layers.get(n.id) ?? 0;
    if (!byLayer.has(l)) byLayer.set(l, []);
    byLayer.get(l)!.push(n);
  }
  const maxLayer = Math.max(...byLayer.keys(), 0);
  const pos = new Map<string, { x: number; y: number }>();
  for (let l = 0; l <= maxLayer; l += 1) {
    const col = byLayer.get(l) ?? [];
    col.forEach((n, row) => {
      if (layout === "vertical") {
        pos.set(n.id, {
          x: PAD + row * (nodeW + colGap),
          y: PAD + l * (nodeH + rowGap),
        });
      } else {
        pos.set(n.id, {
          x: PAD + l * (nodeW + colGap),
          y: PAD + row * (nodeH + rowGap),
        });
      }
    });
  }
  const rowCount = Math.max(
    ...Array.from(byLayer.values()).map((c) => c.length),
    1,
  );
  const width =
    layout === "vertical"
      ? PAD * 2 + rowCount * nodeW + (rowCount - 1) * colGap
      : PAD * 2 + (maxLayer + 1) * nodeW + maxLayer * colGap;
  const height =
    layout === "vertical"
      ? PAD * 2 + (maxLayer + 1) * nodeH + maxLayer * rowGap
      : PAD * 2 + rowCount * nodeH + (rowCount - 1) * rowGap;

  return (
    <div className="overflow-x-auto rounded-md border border-border bg-background p-1">
      <svg
        width={width}
        height={height}
        viewBox={`0 0 ${width} ${height}`}
        role="img"
        aria-label="Work-Graph plan"
      >
        <defs>
          <marker
            id="wge-arrow"
            viewBox="0 0 8 8"
            refX={7}
            refY={4}
            markerWidth={6}
            markerHeight={6}
            orient="auto-start-reverse"
          >
            <path d="M0,0 L8,4 L0,8 z" fill="#94a3b8" />
          </marker>
        </defs>
        {plan.edges.map((e) => {
          const a = pos.get(e.from);
          const b = pos.get(e.to);
          if (!a || !b) return null;
          if (layout === "vertical") {
            const x1 = a.x + nodeW / 2;
            const y1 = a.y + nodeH;
            const x2 = b.x + nodeW / 2;
            const y2 = b.y;
            const mid = (y1 + y2) / 2;
            return (
              <path
                key={`${e.from}->${e.to}`}
                d={`M ${x1} ${y1} C ${x1} ${mid}, ${x2} ${mid}, ${x2} ${y2}`}
                fill="none"
                stroke="#94a3b8"
                strokeWidth={1.2}
                markerEnd="url(#wge-arrow)"
              />
            );
          }
          const x1 = a.x + nodeW;
          const y1 = a.y + nodeH / 2;
          const x2 = b.x;
          const y2 = b.y + nodeH / 2;
          const mid = (x1 + x2) / 2;
          return (
            <path
              key={`${e.from}->${e.to}`}
              d={`M ${x1} ${y1} C ${mid} ${y1}, ${mid} ${y2}, ${x2} ${y2}`}
              fill="none"
              stroke="#94a3b8"
              strokeWidth={1.2}
              markerEnd="url(#wge-arrow)"
            />
          );
        })}
        {plan.nodes.map((n) => {
          const p = pos.get(n.id)!;
          const color = roleColor(n.role);
          const active = n.id === activeNode;
          return (
            <g key={n.id}>
              {active && (
                <rect
                  x={p.x - 3}
                  y={p.y - 3}
                  width={nodeW + 6}
                  height={nodeH + 6}
                  rx={7}
                  fill="none"
                  stroke={color.stroke}
                  strokeWidth={1.6}
                >
                  <animate
                    attributeName="stroke-opacity"
                    values="1;0.15;1"
                    dur="1.6s"
                    repeatCount="indefinite"
                  />
                </rect>
              )}
              <rect
                x={p.x}
                y={p.y}
                width={nodeW}
                height={nodeH}
                rx={5}
                fill={color.fill}
                stroke={color.stroke}
                strokeWidth={active ? 1.6 : 1}
              />
              {compact ? (
                <text
                  x={p.x + nodeW / 2}
                  y={p.y + nodeH / 2 + 3}
                  textAnchor="middle"
                  fontSize={8}
                  fontWeight={600}
                  fill="#1f2937"
                >
                  {n.id}
                </text>
              ) : (
                <>
                  <text
                    x={p.x + nodeW / 2}
                    y={p.y + 13}
                    textAnchor="middle"
                    fontSize={9}
                    fontWeight={600}
                    fill="#1f2937"
                  >
                    {n.id}
                  </text>
                  <text
                    x={p.x + nodeW / 2}
                    y={p.y + 24}
                    textAnchor="middle"
                    fontSize={7.5}
                    fill="#4b5563"
                  >
                    {n.role}
                  </text>
                </>
              )}
            </g>
          );
        })}
      </svg>
    </div>
  );
}

function AnchorPhases({
  plan,
  events,
}: {
  plan: WorkGraphPlanDto;
  events: WorkGraphAuditEventDto[];
}) {
  return (
    <div className="flex flex-wrap gap-1">
      {plan.phases.map((phase) => {
        const passed = anchorPassed(events, phase.replace("_anchor", "").replace("verify_gate", "verify"));
        return (
          <span
            key={phase}
            className={
              "rounded-full border px-1.5 py-0.5 text-[10px] " +
              (passed
                ? "border-green-600/40 bg-green-50 text-green-700 dark:bg-green-950 dark:text-green-300"
                : "border-border bg-sidebar text-muted-foreground")
            }
          >
            {passed ? "✓ " : ""}
            {PHASE_LABEL[phase] ?? phase}
          </span>
        );
      })}
    </div>
  );
}

function EventLine({ event }: { event: WorkGraphAuditEventDto }) {
  const failed =
    event.commands.length > 0 && event.commands.every((c) => c.exit_code !== 0);
  let text = "";
  switch (event.kind) {
    case "profile_resolved":
      text = `profile: ${event.profile ?? "?"}`;
      break;
    case "anchor_completed":
      text = `${event.anchor ?? "?"} anchor ${failed ? "✗" : "✓"}`;
      if (failed) {
        const cmd = event.commands.find((c) => c.exit_code !== 0);
        text += cmd ? ` · ${cmd.command} (exit ${cmd.exit_code})` : "";
      }
      break;
    case "route_selected":
      text = `→ ${ROUTE_LABEL[event.route ?? ""] ?? event.route}`;
      break;
    case "adapted": {
      const reasonKey = event.adapted?.reason
        ? Object.keys(event.adapted.reason)[0]
        : "adapted";
      const streak = event.adapted?.reason
        ? Object.values(event.adapted.reason)[0]?.consecutive_failures
        : undefined;
      text = `adapted rev ${event.adapted?.revision_from ?? "?"}→${event.adapted?.revision_to ?? "?"} (${reasonKey}${streak != null ? ` ×${streak}` : ""})`;
      break;
    }
    case "decomposed":
      text = `decomposed (unit of ${event.parent_node_id ?? event.node_id})`;
      break;
  }
  return (
    <li className="flex items-start gap-2 rounded-sm px-2 py-0.5 text-[11px] hover:bg-accent">
      <span className="w-12 shrink-0 text-muted-foreground">
        n{event.node_id.replace(/\D/g, "") || event.node_id}·a{event.attempt}
      </span>
      <span className={failed ? "text-red-600 dark:text-red-400" : ""}>{text}</span>
    </li>
  );
}

/** 签名行：template/rev/depth 徽标 + 审计计数摘要。 */
function SessionHeader({ snapshot }: { snapshot: WorkGraphSessionSnapshot }) {
  const s = snapshot.audit_summary;
  return (
    <div className="flex flex-wrap items-center gap-1 px-1">
      <span className="rounded-sm bg-sidebar-accent px-1.5 py-0.5 font-mono text-[10px]">
        {snapshot.plan?.template_id ?? "no plan"}
      </span>
      {snapshot.plan && (
        <span className="text-[10px] text-muted-foreground">
          rev {snapshot.plan.revision}
        </span>
      )}
      {snapshot.graph_depth > 0 && (
        <span className="text-[10px] text-muted-foreground">depth {snapshot.graph_depth}</span>
      )}
      <span className="ml-auto text-[10px] text-muted-foreground">
        {s.completed_routes}✓ · {s.test_failures + s.compile_failures + s.verify_failures}✗ ·
        {" "}{s.plan_adaptations}↻ · {s.decompositions}⑂
      </span>
    </div>
  );
}

function NodeChain({ snapshot }: { snapshot: WorkGraphSessionSnapshot }) {
  return (
    <div>
      <h3 className="px-1 pb-1 text-[11px] font-semibold uppercase text-muted-foreground">
        Node Chain
      </h3>
      <ul className="flex flex-col gap-0.5">
        {snapshot.nodes.map((n) => (
          <li
            key={n.id}
            className="flex items-center gap-2 rounded-sm px-2 py-1 text-[12px] hover:bg-accent"
          >
            <span className={`h-1.5 w-1.5 shrink-0 rounded-full ${STATUS_DOT[n.status] ?? "bg-muted-foreground"}`} />
            <span className="font-mono text-[11px]">{n.id}</span>
            <span className="truncate" title={n.goal}>{n.goal}</span>
            <span className="ml-auto shrink-0 text-[10px] text-muted-foreground">
              {n.status}
              {n.retry_count > 0 ? ` · retry ${n.retry_count}` : ""}
            </span>
          </li>
        ))}
        {snapshot.nodes.length === 0 && (
          <li className="px-2 py-1 text-[12px] text-muted-foreground">No nodes yet</li>
        )}
      </ul>
    </div>
  );
}

function DecompositionSection({ snapshot }: { snapshot: WorkGraphSessionSnapshot }) {
  if (snapshot.units.length === 0) return null;
  return (
    <div>
      <h3 className="px-1 pb-1 text-[11px] font-semibold uppercase text-muted-foreground">
        Decomposition
      </h3>
      <ul className="flex flex-col gap-0.5">
        {snapshot.units.map((u) => (
          <li
            key={u.unit_id}
            className="flex items-center gap-2 rounded-sm px-2 py-1 text-[12px] hover:bg-accent"
          >
            <span>
              {u.outcome ? (u.outcome.passed ? "✓" : "✗") : "…"}
            </span>
            <span className="truncate" title={u.goal}>{u.goal}</span>
            <span className="ml-auto shrink-0 text-[10px] text-muted-foreground">
              {u.outcome ? `attempts ${u.outcome.attempts_used}` : u.plan.template_id}
            </span>
          </li>
        ))}
      </ul>
    </div>
  );
}

function EvolutionSection({ snapshot }: { snapshot: WorkGraphSessionSnapshot }) {
  return (
    <div>
      <h3 className="px-1 pb-1 text-[11px] font-semibold uppercase text-muted-foreground">
        Evolution
      </h3>
      <ul className="flex flex-col gap-0.5">
        {[...snapshot.recent_events].reverse().map((e, i) => (
          <EventLine key={`${e.node_id}-${e.kind}-${i}`} event={e} />
        ))}
        {snapshot.recent_events.length === 0 && (
          <li className="px-2 py-1 text-[12px] text-muted-foreground">No audit events</li>
        )}
      </ul>
    </div>
  );
}

/** GET /workgraph 2s 轮询 hook —— 两个壳组件共享。图随每次
 * anchor/route/adaptation 变化，保持近实时而不压垮 daemon。 */
function useWorkGraphPolling(client: DaemonClient) {
  const [sessions, setSessions] = useState<WorkGraphSessionSnapshot[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      const res = await client.getWorkGraph();
      setSessions(res.sessions);
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, [client]);

  usePolling(refresh, true, 2000);
  return { sessions, error };
}

/**
 * 右栏紧凑 Work-Graph 视图：竖向 compact PlanGraph + 当前 stage 行 +
 * 锚点相位 + Expand 按钮（在主区域打开同一会话的 detail tab）。
 */
export function WorkGraphOverview({ client }: { client: DaemonClient }) {
  const { sessions, error } = useWorkGraphPolling(client);

  if (error) return <div className="p-3 text-danger">{error}</div>;

  const activeId = useSessionManager.getState().activeId;
  const snapshot = (sessions ?? []).find((s) => s.session_id === activeId);

  if (!snapshot || !snapshot.plan) {
    return (
      <div className="flex flex-col gap-3 p-2">
        <div className="px-2 py-1 text-[12px] text-muted-foreground">
          No active Work-Graph — the graph appears once a node begins
          (begin_node).
        </div>
      </div>
    );
  }

  const events = snapshot.recent_events;
  const route = currentRoute(events);

  const onExpand = () => {
    const id = useSessionManager.getState().activeId;
    if (!id) return;
    const ui = useUiStore.getState();
    ui.openTab(`workgraph:${id}`);
    ui.setActiveTab(`workgraph:${id}`);
  };

  return (
    <div className="flex flex-col gap-2 p-2">
      <PlanGraph plan={snapshot.plan} events={events} layout="vertical" compact />
      <div className="px-1 text-[11px] text-muted-foreground">
        Stage:{" "}
        <span className="font-medium text-foreground">
          {route ? `→ ${ROUTE_LABEL[route] ?? route}` : "—"}
        </span>
      </div>
      <AnchorPhases plan={snapshot.plan} events={events} />
      <button
        type="button"
        aria-label="Expand work graph"
        title="Expand work graph"
        onClick={onExpand}
        className="flex items-center gap-1 self-start rounded-md border border-border px-2 py-1 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
      >
        <Maximize2 size={12} />
        Expand
      </button>
    </div>
  );
}

/**
 * 主区域 detail tab 的全尺寸 Work-Graph 视图：横向 PlanGraph + 节点链 +
 * 分解单元 + 审计流。快照消失（会话结束 / 无活动 runtime）时渲染占位文案，
 * 不自动关闭 tab。
 */
export function WorkGraphDetail({
  client,
  sessionId,
}: {
  client: DaemonClient;
  sessionId: string;
}) {
  const { sessions, error } = useWorkGraphPolling(client);

  if (error) return <div className="p-3 text-danger">{error}</div>;

  const snapshot = (sessions ?? []).find((s) => s.session_id === sessionId);

  if (!snapshot) {
    return (
      <div className="p-4 text-[13px] text-muted-foreground">
        Work-Graph ended / no active runtime
      </div>
    );
  }

  return (
    <section className="flex flex-col gap-2 p-3">
      <SessionHeader snapshot={snapshot} />
      {snapshot.plan && (
        <>
          <PlanGraph plan={snapshot.plan} events={snapshot.recent_events} layout="horizontal" />
          <AnchorPhases plan={snapshot.plan} events={snapshot.recent_events} />
        </>
      )}
      <NodeChain snapshot={snapshot} />
      <DecompositionSection snapshot={snapshot} />
      <EvolutionSection snapshot={snapshot} />
    </section>
  );
}
