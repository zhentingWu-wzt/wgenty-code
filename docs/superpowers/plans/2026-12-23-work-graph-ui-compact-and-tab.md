# Work-Graph UI 精简概览 + 大图 Tab Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把右栏 Work-Graph 面板改为精简监控态（竖向 compact DAG + stage 行 + 相位 chips + Expand 入口），并复用现有 tab 系统在主区域打开全尺寸 `workgraph:<sessionId>` 大图查看态。

**Architecture:** 拆分 `WorkGraphPanel.tsx` 为共享纯组件（`PlanGraph` 加 `layout`/`compact` 参数、`AnchorPhases`、`EventLine`、辅助函数）+ 两个壳组件（`WorkGraphOverview` 右栏 / `WorkGraphDetail` tab）。Tab 复用 `openTabs`/`activeTabId` 前缀路由模式，id 内嵌 sessionId、无 meta 存储；uiSync 的 stale-prune 排除 `workgraph:` 前缀。daemon 接口零改动。

**Tech Stack:** React 18, zustand, Vitest, Testing Library, TypeScript。

**Spec:** `docs/superpowers/specs/2026-12-23-work-graph-ui-compact-and-tab-design.md`

## Global Constraints

- daemon 侧 `/api/v1/workgraph` 接口与数据形状零改动；`cargo` 侧无改动。
- 不引入图布局库；沿用最长路径分层自绘（`assignLayers`）。
- 节点角色配色沿用 `ROLE_COLORS`（GeneralPurpose/RootCause/Verification/HumanReview）。
- 右栏固定 288px，compact DAG 不得需要横向滚动（≤4 层 plan 在缩放下限内可见）。
- Tab 打开时锁定当前活跃 session；切换活跃会话后 tab 内容不跟随。
- `usePolling(fn, active, intervalMs)` 每视图独立实例，2s 间隔。
- 验证命令：`cd web && npx tsc -b --noEmit` + `cd web && npx vitest run`。

## File Structure

- `web/src/features/panels/WorkGraphPanel.tsx` — **修改/拆分**：导出共享纯组件与辅助函数；`WorkGraphPanel` 改为默认导出 `WorkGraphOverview`（保持 RightRail 现有 import 可用），并导出 `WorkGraphDetail`。
- `web/src/state/uiStore.ts` — **修改**：加 `openWorkGraphTab(sessionId)` action。
- `web/src/state/uiSync.ts` — **修改**：stale-prune 过滤加 `workgraph:` 前缀。
- `web/src/components/layout/SessionTabBar.tsx` — **修改**：`workgraph:` 前缀的图标/标签/激活/关闭分支。
- `web/src/App.tsx` — **修改**：主区域 swap 加 `workgraph:` 分支；TodoPill/PermissionModal/QuestionModal/TurnStatus/ModelModeChips/Composer 的隐藏条件加 `workgraphTabId`。
- `web/src/components/layout/RightRail.tsx` — **修改**：workgraph 面板渲染 `WorkGraphOverview`。
- `web/src/features/panels/WorkGraphPanel.test.tsx` — **修改/扩充**：Overview/Detail/PlanGraph/Expand 接线测试。
- `web/src/components/layout/RightRail.test.tsx` — **修改**：workgraph 项渲染 overview。
- `web/src/components/layout/SessionTabBar.test.tsx` — **新建**（如不存在则并入现有）：workgraph tab 激活/关闭。
- `web/src/state/uiSync.test.ts` — **修改**：`workgraph:` tab 不被 prune。

---

### Task 1: PlanGraph 竖向布局 + compact 参数

**Files:**
- Modify: `web/src/features/panels/WorkGraphPanel.tsx`
- Test: `web/src/features/panels/WorkGraphPanel.test.tsx`

**Interfaces:**
- Consumes: 现有 `WorkGraphPlanDto`、`WorkGraphAuditEventDto`（`web/src/api/types.ts`）。
- Produces:
  - `assignLayers(nodes: {id: string}[], edges: {from: string; to: string}[]): Map<string, number>` — 保持不变（纯层分配，方向无关）。
  - `function PlanGraph({ plan, events, layout, compact }: { plan: WorkGraphPlanDto; events: WorkGraphAuditEventDto[]; layout: "horizontal" | "vertical"; compact: boolean }): JSX.Element`
    - `layout="horizontal"`：现有行为（层从左到右，同层纵向排列）。
    - `layout="vertical"`：层从上到下（y = PAD + layer * (NODE_H + ROW_GAP)），同层横向排列（x = PAD + row * (NODE_W + COL_GAP)）。
    - `compact=true`：节点 48×20px、只显示节点 id（隐藏 role 文本）；`compact=false`：现有 84×30px 双行文本。
    - 当前 route 节点脉冲高亮逻辑不变。

- [ ] **Step 1: 写竖向布局的 failing test**

在 `WorkGraphPanel.test.tsx` 加：

```tsx
it("assignLayers is direction-agnostic and PlanGraph renders vertical layout", () => {
  const layers = assignLayers(
    [{ id: "a" }, { id: "b" }, { id: "c" }],
    [
      { from: "a", to: "b" },
      { from: "b", to: "c" },
    ],
  );
  expect(layers.get("a")).toBe(0);
  expect(layers.get("b")).toBe(1);
  expect(layers.get("c")).toBe(2);

  const { container } = render(
    <PlanGraph plan={plan} events={[]} layout="vertical" compact={false} />,
  );
  const svg = container.querySelector("svg");
  // 竖向：3 层 → 高度 > 宽度；横向则相反。
  expect(Number(svg!.getAttribute("height"))).toBeGreaterThan(
    Number(svg!.getAttribute("width")),
  );
});
```

- [ ] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/features/panels/WorkGraphPanel.test.tsx`
Expected: FAIL — `PlanGraph` 不接受 `layout` prop（TS 错误或断言失败）。

- [ ] **Step 3: 实现 PlanGraph 的 layout/compact**

在 `WorkGraphPanel.tsx`：

- 组件签名改为 `PlanGraph({ plan, events, layout = "horizontal", compact = false })`。
- 定位循环：

```tsx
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
```

其中 compact 时 `nodeW=48, nodeH=20, colGap=16, rowGap=8`；否则 `nodeW=NODE_W(84), nodeH=NODE_H(30), colGap=COL_GAP(46), rowGap=ROW_GAP(12)`。
- width/height 按方向取 max：vertical 时 `width = PAD*2 + rowCount*nodeW + (rowCount-1)*colGap`、`height = PAD*2 + (maxLayer+1)*nodeH + maxLayer*rowGap`；horizontal 反之。
- 边绘制：vertical 时曲线从 `(a.x + nodeW/2, a.y + nodeH)` 到 `(b.x + nodeW/2, b.y)`（控制点 y 取中点）；horizontal 保持现有 `(x1,y1)-(x2,y2)` 中点 x 曲线。
- 节点文本：compact 时只渲染 id（fontSize 8）；非 compact 保持 id + role 双行。

- [ ] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/features/panels/WorkGraphPanel.test.tsx`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add web/src/features/panels/WorkGraphPanel.tsx web/src/features/panels/WorkGraphPanel.test.tsx
git commit -m "feat(web): PlanGraph vertical layout + compact mode"
```

---

### Task 2: WorkGraphOverview 右栏壳组件

**Files:**
- Modify: `web/src/features/panels/WorkGraphPanel.tsx`
- Modify: `web/src/components/layout/RightRail.tsx`
- Test: `web/src/features/panels/WorkGraphPanel.test.tsx`

**Interfaces:**
- Consumes: Task 1 的 `PlanGraph`、`AnchorPhases`、`currentRoute`、`assignLayers`；`DaemonClient.getWorkGraph()`；`usePolling`；`useSessionManager.getState().activeId`；`useUiStore.getState().openWorkGraphTab`（Task 4 提供——本 Task 先以 `useUiStore` 直取 `openTab`+`setActiveTab` 内联实现，Task 4 统一换成 `openWorkGraphTab`）。
- Produces:
  - `export function WorkGraphOverview({ client }: { client: DaemonClient }): JSX.Element`
    - 轮询 `client.getWorkGraph()`（2s，`usePolling`），取 `sessions.find(s => s.session_id === useSessionManager.getState().activeId)`。
    - 渲染：`PlanGraph layout="vertical" compact` + stage 行（`currentRoute(events)` 经 `ROUTE_LABEL` 映射，无事件显示 "—"）+ `AnchorPhases` + Expand 按钮（`Maximize2` 图标，`aria-label="Expand work graph"`）。
    - Expand 点击：`useUiStore.getState().openWorkGraphTab(activeId)`（Task 4 后），本 Task 先 `openTab("workgraph:" + activeId); setActiveTab(...)`。
    - 空态：`plan === null` 或快照缺失显示 "No active Work-Graph" 文案。
  - `export function WorkGraphDetail({ client, sessionId }: { client: DaemonClient; sessionId: string }): JSX.Element`
    - 轮询同一接口，过滤 `sessionId`；渲染 `PlanGraph layout="horizontal" compact=false` + 节点链 `<ul>` + 分解单元区 + `EventLine` 审计流（即现有 `SessionSection` 主体，plan 部分换 `PlanGraph`）。
    - 快照消失显示 "Work-Graph ended / no active runtime" 占位。
  - 原 `WorkGraphPanel` 删除（RightRail 在本 Task 同步改 import `WorkGraphOverview`）。

- [ ] **Step 1: 写 Overview/Detail 的 failing test**

```tsx
it("WorkGraphOverview renders compact vertical DAG + stage + expand", async () => {
  const client = { getWorkGraph: vi.fn().mockResolvedValue(response) } as unknown as DaemonClient;
  // active session 锁定到 response.sessions[0].session_id
  useSessionManager.setState({
    entries: { "session-viz": makeEntry("session-viz") },
    order: ["session-viz"],
    activeId: "session-viz",
  });
  render(<WorkGraphOverview client={client} />);
  await screen.findByLabelText("Expand work graph");
  // compact 模式：role 文本隐藏
  expect(screen.queryByText("RootCause")).toBeNull();
  // stage 行（recent_events 末尾是 route_selected implement 时）
  expect(screen.getByText(/→/)).toBeTruthy();
});

it("WorkGraphDetail renders full sections and locks to its sessionId", async () => {
  const client = { getWorkGraph: vi.fn().mockResolvedValue(response) } as unknown as DaemonClient;
  render(<WorkGraphDetail client={client} sessionId="session-viz" />);
  await screen.findByText("implement the graph panel"); // 节点链 goal
  expect(screen.getByText("child unit goal")).toBeTruthy(); // 分解单元
  expect(screen.getAllByText(/anchor/).length).toBeGreaterThan(0); // 审计流
});
```

（`makeEntry` 用现有测试工具；若无则用 `useSessionManager.getState().createLocalSession` 并手动 setState activeId。）

- [ ] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/features/panels/WorkGraphPanel.test.tsx`
Expected: FAIL — `WorkGraphOverview`/`WorkGraphDetail` 未导出。

- [ ] **Step 3: 实现两个壳组件**

在 `WorkGraphPanel.tsx` 按 Interfaces 实现；`WorkGraphOverview` 内部轮询与选择逻辑与现 `WorkGraphPanel` 相同，只是渲染收窄；`WorkGraphDetail` 主体复用现有 `SessionSection` 代码（plan 渲染换 `PlanGraph layout="horizontal" compact=false`）。

RightRail 修改：

```tsx
import { WorkGraphOverview } from "../../features/panels/WorkGraphPanel";
// ...
{rightPanel === "workgraph" && <WorkGraphOverview client={client} />}
```

- [ ] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/features/panels/WorkGraphPanel.test.tsx src/components/layout/RightRail.test.tsx`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add web/src/features/panels/WorkGraphPanel.tsx web/src/features/panels/WorkGraphPanel.test.tsx web/src/components/layout/RightRail.tsx web/src/components/layout/RightRail.test.tsx
git commit -m "feat(web): split WorkGraphPanel into right-rail overview + detail tab shells"
```

---

### Task 3: SessionTabBar + uiSync 支持 workgraph: 前缀

**Files:**
- Modify: `web/src/components/layout/SessionTabBar.tsx`
- Modify: `web/src/state/uiSync.ts`
- Test: `web/src/components/layout/SessionTabBar.test.tsx`、`web/src/state/uiSync.test.ts`

**Interfaces:**
- Consumes: `useUiStore` 现有 tab 字段。
- Produces:
  - `SessionTabBar`：`WORKGRAPH_PREFIX = "workgraph:"`；该前缀 tab 用 `Workflow` 图标、标签 "Work Graph"；`activate`/`close` 的「非会话 tab」判断（当前 `SUBAGENT_PREFIX || PREVIEW_PREFIX || DIFF_PREFIX`）加 `WORKGRAPH_PREFIX`。
  - `uiSync`：stale-prune 过滤加 `!id.startsWith("workgraph:")`。

- [ ] **Step 1: 写 failing test**

`SessionTabBar.test.tsx`（新建或并入现有）：

```tsx
it("workgraph tab renders icon+label and activates without touching session manager", () => {
  useUiStore.setState({ openTabs: ["workgraph:s1"], activeTabId: null });
  render(<SessionTabBar />);
  expect(screen.getByText("Work Graph")).toBeTruthy();
  fireEvent.click(screen.getByText("Work Graph"));
  expect(useUiStore.getState().activeTabId).toBe("workgraph:s1");
  expect(useSessionManager.getState().activeId).toBeNull(); // 不动活跃会话
});
```

`uiSync.test.ts`：

```ts
it("does not prune workgraph tabs when sessions change", () => {
  useUiStore.setState({ openTabs: ["workgraph:s1"] });
  const stop = startUiSync();
  useSessionManager.getState().createLocalSession("S1");
  expect(useUiStore.getState().openTabs).toContain("workgraph:s1");
  stop();
});
```

- [ ] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/components/layout/SessionTabBar.test.tsx src/state/uiSync.test.ts`
Expected: FAIL（tab 被 prune / 标签不显示）。

- [ ] **Step 3: 实现**

`SessionTabBar.tsx`：

```tsx
import { FileMinus, FileText, Network, Workflow, X } from "lucide-react";
const WORKGRAPH_PREFIX = "workgraph:";
// activate():
if (
  id.startsWith(SUBAGENT_PREFIX) ||
  id.startsWith(PREVIEW_PREFIX) ||
  id.startsWith(DIFF_PREFIX) ||
  id.startsWith(WORKGRAPH_PREFIX)
) { useUiStore.getState().setActiveTab(id); } else { ... }
// close() 的 next 判断同样加 WORKGRAPH_PREFIX。
// 渲染：
const isWorkgraph = id.startsWith(WORKGRAPH_PREFIX);
// entry 判断: const entry = !isSubagent && !isPreview && !isDiff && !isWorkgraph ? entries[id] : undefined;
// 存在判断: if (!meta && !previewMeta && !diffMeta && !entry && !isWorkgraph) return null;
// 图标分支: isWorkgraph ? <Workflow size={12} className="shrink-0 text-primary" /> : ...
// 标签: const title = isWorkgraph ? "Work Graph" : meta?.label ?? entry?.name ?? id;
```

`uiSync.ts`：

```ts
const SUBAGENT_TAB_PREFIX = "subagent:";
const WORKGRAPH_TAB_PREFIX = "workgraph:";
// 两处 stale filter 改为:
(id) =>
  !id.startsWith(SUBAGENT_TAB_PREFIX) &&
  !id.startsWith(WORKGRAPH_TAB_PREFIX) &&
  !s.entries[id]
```

- [ ] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/components/layout/SessionTabBar.test.tsx src/state/uiSync.test.ts`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add web/src/components/layout/SessionTabBar.tsx web/src/components/layout/SessionTabBar.test.tsx web/src/state/uiSync.ts web/src/state/uiSync.test.ts
git commit -m "feat(web): workgraph tab prefix in tab bar and uiSync prune exemption"
```

---

### Task 4: uiStore.openWorkGraphTab + App.tsx 主区域路由

**Files:**
- Modify: `web/src/state/uiStore.ts`
- Modify: `web/src/App.tsx`
- Modify: `web/src/features/panels/WorkGraphPanel.tsx`（Overview 的 Expand 换用 `openWorkGraphTab`）
- Test: `web/src/state/uiStore.test.ts`、`web/src/App.test.tsx`（如存在；否则并入 `WorkGraphPanel.test.tsx` 的接线测试）

**Interfaces:**
- Consumes: Task 2 的 `WorkGraphDetail`；Task 3 的 tab 前缀支持。
- Produces:
  - `useUiStore.openWorkGraphTab(sessionId: string)`：`openTab("workgraph:" + sessionId)` + `setActiveTab(...)`（同 `openPreviewTab` 的幂等模式，无 meta 存储）。
  - `App.tsx`：`const workgraphTabId = activeTabId?.startsWith("workgraph:") ? activeTabId.slice("workgraph:".length) : null;` 主区域 swap 加分支：

```tsx
) : workgraphTabId ? (
  <WorkGraphDetail key={workgraphTabId} client={client} sessionId={workgraphTabId} />
) : (
```

  - TodoPill / PermissionModal / QuestionModal / TurnStatus+ModelModeChips+Composer 的 `!diffTabMeta` 等隐藏条件各加 `&& !workgraphTabId`。

- [ ] **Step 1: 写 failing test**

`uiStore.test.ts`：

```ts
it("openWorkGraphTab opens and activates a workgraph tab idempotently", () => {
  useUiStore.setState({ openTabs: [], activeTabId: null });
  useUiStore.getState().openWorkGraphTab("s1");
  expect(useUiStore.getState().openTabs).toEqual(["workgraph:s1"]);
  expect(useUiStore.getState().activeTabId).toBe("workgraph:s1");
  useUiStore.getState().openWorkGraphTab("s1"); // 幂等
  expect(useUiStore.getState().openTabs).toEqual(["workgraph:s1"]);
});
```

`WorkGraphPanel.test.tsx` 接线测试：

```tsx
it("overview expand button opens and activates the workgraph tab", async () => {
  // setup active session = session-viz, render overview, click expand
  const btn = await screen.findByLabelText("Expand work graph");
  fireEvent.click(btn);
  expect(useUiStore.getState().openTabs).toContain("workgraph:session-viz");
  expect(useUiStore.getState().activeTabId).toBe("workgraph:session-viz");
});
```

- [ ] **Step 2: 运行确认失败**

Run: `cd web && npx vitest run src/state/uiStore.test.ts src/features/panels/WorkGraphPanel.test.tsx`
Expected: FAIL（`openWorkGraphTab` 不存在）。

- [ ] **Step 3: 实现**

`uiStore.ts`（接口与实现）：

```ts
/** 打开（或聚焦）一个 Work-Graph 大图 tab 并激活；同 session 幂等。 */
openWorkGraphTab: (sessionId: string) => void;
// 实现：
openWorkGraphTab: (sessionId) => {
  const tabId = `workgraph:${sessionId}`;
  set((s) => ({
    openTabs: s.openTabs.includes(tabId) ? s.openTabs : [...s.openTabs, tabId],
    activeTabId: tabId,
  }));
},
```

`App.tsx`：按 Produces 加 `workgraphTabId` 解析、swap 分支、隐藏条件。
`WorkGraphPanel.tsx` 的 Overview Expand 改为 `useUiStore.getState().openWorkGraphTab(activeId)`。

- [ ] **Step 4: 运行确认通过**

Run: `cd web && npx vitest run src/state/uiStore.test.ts src/features/panels/WorkGraphPanel.test.tsx`
Expected: PASS。

- [ ] **Step 5: Commit**

```bash
git add web/src/state/uiStore.ts web/src/state/uiStore.test.ts web/src/App.tsx web/src/features/panels/WorkGraphPanel.tsx web/src/features/panels/WorkGraphPanel.test.tsx
git commit -m "feat(web): openWorkGraphTab + main-area routing for workgraph detail tab"
```

---

### Task 5: 全量验证 + CHANGELOG

**Files:**
- Modify: `CHANGELOG.md`
- Test: web 全量

- [ ] **Step 1: 全量测试**

Run: `cd web && npx vitest run`
Expected: 全部通过（含既有 454 测试 + 新增）。

- [ ] **Step 2: 类型检查 + lint**

Run: `cd web && npx tsc -b --noEmit && npx eslint src/features/panels/WorkGraphPanel.tsx src/components/layout/SessionTabBar.tsx src/state/uiSync.ts src/state/uiStore.ts src/App.tsx src/components/layout/RightRail.tsx`
Expected: 无 error。

- [ ] **Step 3: 手写 smoke 清单验证**

启动 daemon + 打开 `http://127.0.0.1:8371/`：
- 右栏 Work Graph 面板显示 compact 竖向 DAG、stage 行、相位 chips；288px 内无横向滚动。
- 点击 Expand 打开 `workgraph:<sessionId>` tab，主区域横向大图 + 节点链 + 审计流。
- 切换左侧会话：tab 内容锁定原 session。
- `begin_node` 开始一个带 work-graph 的会话，两视图 2s 内同步更新。
- session 结束（快照消失）：右栏回空态文案，tab 显示 "Work-Graph ended" 占位且不自动关闭。

- [ ] **Step 4: CHANGELOG**

在 `CHANGELOG.md` Unreleased 的 `### Added (Web / Daemon)` 区加一条：

```markdown
- **Work-Graph 面板双态**：右栏改为精简监控态（竖向 compact DAG + stage
  行 + 相位 chips），点击 Expand 在主区域打开 `workgraph:<sessionId>`
  大图 tab（横向全尺寸 DAG + 节点链 + 分解单元 + 审计流），复用现有
  tab 系统；tab 打开时锁定 session，切换会话不跟随。
```

- [ ] **Step 5: Commit**

```bash
git add CHANGELOG.md
git commit -m "docs(changelog): work-graph panel dual-state (overview + detail tab)"
```

---

## Self-Review Notes

- Spec 覆盖：D1（Task 1+2）、D2（Task 3+4+2）、D3（Task 1+2）、D4（Task 4+3）、D5（Task 5 smoke 覆盖移动端不变）、错误处理/测试（Task 2+5）、验收（Task 5）。✓
- 类型一致性：`assignLayers` 签名保持（层分配方向无关）；`PlanGraph` 新签名在 Task 1 定义、Task 2 消费；`openWorkGraphTab` Task 4 定义、Task 2 的 Step 3 已注明 Task 4 后换用（Task 4 Step 3 收尾统一）。✓
- 无占位符。✓
