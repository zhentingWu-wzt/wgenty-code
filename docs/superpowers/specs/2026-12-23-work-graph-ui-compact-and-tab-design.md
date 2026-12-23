# Work-Graph UI：右栏精简概览 + 主区域大图 Tab

> 状态：Design 已确认（brainstorming 收敛，用户选定方案 C）
> 前置 change：feature/work-graph-ui 已合并进 dev（70ea1b69），本设计在其上迭代

## 背景与问题

Work-Graph 可视化面板当前只注册在右侧栏。右侧栏固定 `w-72`（288px），而 DAG
节点 84×30px + 列间距 46px（`web/src/features/panels/WorkGraphPanel.tsx`
`NODE_W/NODE_H/COL_GAP`），三层以上的 plan 图只能横向滚动，节点链、审计事件
流、分解单元三块内容挤在同一窄栏内，常态监控与细节排查两个场景都做不好。

用户确认的使用场景是两者都要（方案 C）：右栏做常态精简监控，主区域做细节
排查。

## 目标

- 右栏：288px 内呈现「一眼监控」所需的全部信息——压缩版 DAG + 当前 stage
  状态 + 锚点相位 chips，不需要横向滚动即可看清 plan 全貌。
- 主区域：大图查看态承载细节排查——原始尺寸 DAG、节点链时间线、审计事件
  流、分解单元，复用现有 tab 系统打开。
- 右栏与 tab 两个视图共享组件与数据源，行为一致。

## 非目标

- 不引入图布局库（沿用最长路径分层自绘）。
- 不改变 daemon 侧 `/api/v1/workgraph` 快照接口与数据形状。
- 不做右栏宽度拖拽（现有的 `leftWidth` 拖拽模式不在本次范围；若后续右栏
  普遍需要再加）。
- 不做实时 push（仍用 2s 轮询）。

## 设计

### D1 右栏：WorkGraphOverview（精简监控态）

右栏 `workgraph` 面板渲染新的 `WorkGraphOverview` 组件，只包含：

1. **压缩 DAG**：
   - 布局改为**竖向分层**——最长路径层从上到下排列，同层节点横向排列。
     竖向适配 288px 宽、高度不受限的栏位约束；层数多时用 CSS
     `transform: scale()` 整体缩小（下限 ~0.6，保持文字可读的缩放边界内
     自然撑满宽度）。
   - 节点缩到小尺寸（~48×20px）：只显示节点 id，角色只用填充/描边颜色
     表达（配色沿用 `ROLE_COLORS`，图例在底部已有）。
   - 当前 route 节点保留脉冲高亮（复用现有 active rect 动画）。
2. **当前 stage 一行**：最近一次 `route_selected` 事件（`ROUTE_LABEL` 映射）
   + 锚点相位 chips（`AnchorPhases` 组件原样复用）。
3. **Expand 入口**：面板标题右侧放一个 expand 按钮（`Maximize2` 图标），
   点击打开主区域大图 tab（见 D2）。

右栏**移除**节点链时间线、审计事件流、分解单元三块（细看场景交给大图）。

### D2 主区域：WorkGraphDetail tab（大图查看态）

复用现有 tab 系统（`uiStore.openTabs` + `activeTabId` 前缀路由，与
`subagent:` / `preview:` / `diff:` 一致）：

- **Tab id**：`workgraph:<sessionId>`。sessionId 从 tab id 直接解析，**不
  新增 meta 存储**（与 subagent/preview tab 需要 meta 不同——这里不需要
  额外元数据）。tab 打开时锁定当时的 session，之后切换会话不影响 tab
  内容（与 subagent tab 行为一致）。
- **打开路径**：右栏 Expand 按钮 → `openTab("workgraph:<activeSessionId>")`
  + `setActiveTabId(...)`。SessionTabBar 的开关/排序/关闭逻辑零改动复用；
  tab 标题显示 "Work Graph"。
- **App.tsx 路由**：`activeTabId.startsWith("workgraph:")` 时主区域渲染
  `WorkGraphDetail`（取代 ChatView，同 subagent/preview tab 的 swap 模式）。
- **WorkGraphDetail 内容**：
  - DAG 用原始尺寸（84×30px）**横向分层**（宽屏主区域天然适配左→右流），
    容器横向滚动兜底；当前 route 高亮、相位 chips 复用。
  - 节点链时间线、审计事件流、分解单元三块回归（即现有
    `WorkGraphPanel` 的主体内容）。
  - 2s 轮询同一 `GET /api/v1/workgraph`，从 `sessions` 中取 tab 锁定的
    `sessionId` 对应快照渲染；session 消失（run 结束、store 清空）时显示
    "Work-Graph ended / no active runtime" 占位，不自动关 tab（与
    subagent tab 对历史会话的展示语义一致）。

### D3 组件拆分

`web/src/features/panels/WorkGraphPanel.tsx` 拆分：

- **纯共享组件**（导出）：`PlanGraph`（加 `layout: "horizontal" |
  "vertical"` 与 `compact: boolean` 两个参数）、`AnchorPhases`、
  `EventLine`、`currentRoute`、`anchorPassed`、`assignLayers`（加方向参
  数）。
- **`WorkGraphOverview`**（右栏）：竖向 compact DAG + stage 行 + 相位
  chips + Expand 按钮。自身持有轮询。
- **`WorkGraphDetail`**（tab）：横向原尺寸 DAG + 节点链 + 分解单元 + 审计
  流。自身持有轮询，按 `sessionId` prop 过滤快照。
- `RightRail` 的 `workgraph` 分支改渲染 `WorkGraphOverview`；原
  `WorkGraphPanel` 组件移除（两个壳组件取代它）。

两处各自轮询（每视图一个 `usePolling`）。不做共享 store——2s 轮询的
开销与共享 store 的复杂度不划算（YAGNI）。

### D4 uiStore 变更

- `openTab` / `closeTab` / `reorderTab` 对 `workgraph:` 前缀无特殊逻辑
  （无 meta 存储，与现状 session id tab 一致）。
- App.tsx 的 activeTab 分支加 `workgraph:` 前缀判断。
- SessionTabBar 的 tab 标签解析加 `workgraph:` → "Work Graph"（复用
  `PREVIEW_PREFIX` 的解析模式）。

### D5 移动端

移动端右栏是 fixed 覆盖抽屉，`WorkGraphOverview` 沿用同一窄栏渲染，行为
不变。大图 tab 在主区域渲染，横向滚动即可，不做响应式重排。

## 数据流

```
daemon GET /api/v1/workgraph (2s poll × 2 视图)
  ├─ WorkGraphOverview (右栏): sessions.find(activeSession) → compact 渲染
  └─ WorkGraphDetail (tab):    sessions.find(tabLockedSessionId) → 全尺寸渲染
```

两处都处理三种状态：加载中（sessions === null）、错误（红色 message）、
空（无活跃图 / 锁定 session 已消失）。

## 错误处理

- 轮询失败：保留上一次成功快照，标题栏显示错误（现有 `usePolling` + error
  state 模式沿用）。
- 锁定 session 的快照消失：占位文案，不抛错、不自动关 tab。

## 测试

- `WorkGraphPanel.test.tsx` 拆分更新：
  - `PlanGraph` 竖向分层的层分配断言（复用现有横向断言镜像）。
  - `WorkGraphOverview` 渲染 compact DAG + stage 行 + Expand 按钮触发
    `openTab`/`setActiveTabId`（mock uiStore）。
  - `WorkGraphDetail` 按 `sessionId` prop 渲染对应快照；锁定 session 消失
    时渲染占位。
  - App 级：`workgraph:<id>` activeTab 渲染 detail、tab 关闭逻辑与
    subagent tab 对称。
- `RightRail.test.tsx`：workgraph 项渲染 overview。
- 现有 daemon 侧 snapshot / runtime_store 测试不动（接口未变）。
- web 全量 `vitest run` + `tsc -b --noEmit` 通过；`cargo` 侧无改动。

## 验收

1. 右栏 288px 内：compact DAG 全貌无横向滚动可见（≤4 层 plan），stage 行
   与相位 chips 正确反映最新审计事件。
2. 点击 Expand 打开 `workgraph:<sessionId>` tab：大图横向布局、节点链/
   审计/分解单元完整；切换活跃会话后 tab 内容仍锁定原 session。
3. 两个视图 2s 轮询同步更新；session 结束（快照消失）后右栏回到空态文
   案、tab 显示占位。
4. web 全量测试与类型检查通过。
