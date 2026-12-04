# Design: tool-call-collapsible-display

## Context

现状：TUI 工具消息已有单条折叠（`tool_collapsed` 默认 true）+ 全局/末条切换（`ToggleCollapse` / `ToggleCollapseLatest`）；Web 已有 `ToolCallCard` 折叠卡片。缺的是**连续同类调用的聚合计数**——探索期连发 grep/read 时仍逐条占行。见 proposal。

## Goals / Non-Goals

**Goals:** TUI + Web 主聊天流的连续同类工具聚合（≥3 阈值）；展开交互复用既有折叠体系；纯渲染层派生，零持久化改动。

**Non-Goals:** 不聚合子代理 action log / 状态栏 / 聚焦视图（那边逐条是有意设计）；不改会话持久化与回放格式；不做跨名模糊分组（如"所有只读工具"一类）——同名严格匹配；不做 Web/TUI 状态同步（各自独立 UI state）。

## Decisions

### D1: 聚合是渲染层派生，不写回数据

TUI 在 `chat.rs render()` 入口对 `committed_messages` 做一次线性扫描，产出"渲染项序列"（单条 | 聚合组）枚举再逐项渲染；Web 在 `ChatView` 对消息数组做同样派生（`useMemo`）。`UIMessage`/store 结构零改动，会话回放/持久化天然不受影响。

备选（否决）：写入时合并进聚合容器结构——污染数据模型，折叠/持久化/回放全要跟着改，且破坏"消息流 = 真相源"。

### D2: 分组规则 = 连续 + 同名 + 非 running + ≥3，running 打断

- 同名：`tool_name` 严格相等（不做只读/写分类扩展，YAGNI）。
- 非 running：`tool_running == true` 的消息独立渲染并打断前段分组（运行中需要 spinner 可见性）。
- 阈值常量 `TOOL_RUN_GROUP_MIN = 3`，TUI/Web 共享语义（各自实现，值一致）。
- 组内成员各自保留既有 `tool_collapsed` 折叠态：展开组 = 显示全部成员行（各自仍是单行折叠卡片），不强制展开内容。

### D3: 展开交互复用既有事件，新增"组展开" UI 状态

- TUI：组行渲染为 `• grep ×12 (collapsed)`；既有 `ToggleCollapse`（全局）语义自然覆盖——组内成员的 `tool_collapsed` 被全局切换后，下一帧派生扫描结果自动变化（如全部展开则组解散为逐条）。新增仅一个渲染层状态：组级展开 `Set<组起始索引>`（App 字段），单条切换事件（`ToggleCollapseLatest`）作用于组尾成员。键盘交互沿用既有绑定，不新增键。
- Web：`ChatView` 组件内 `useState<Set<string>>` 记录展开的组 key（起始消息 id），点击聚合条目 toggle；组内卡片保持 ToolCallCard 原样。

### D4: 聚合行信息 = 工具描述 + 计数 + 尾参摘要

聚合行显示 `tool_description(name, 最后一次调用的 args)`（复用既有自然语言描述函数）+ `×N`，让用户不用展开就知道这组最后在干嘛。

## Risks / Trade-offs

- [展开组内成员仍是折叠卡片，用户预期"展开=看全部内容"落空] → 聚合行展开显示成员行列表（每行仍可单条展开），两层渐进；文案写清楚"展开 12 条"。
- [running 打断导致的组边界跳变（完成后重新分组的闪烁）] → 完成 → 组重建是低频事件（每条完成一次），可接受；running 行本身始终独立可见。
- [组起始索引作为 key 在消息插入/回放时漂移] → Web 用首条消息 id 作 key（稳定）；TUI 用渲染时派生，无跨帧状态（组展开 Set 按起始索引——消息只追加不中间插入，索引稳定）。

## Testing Strategy

- TUI 纯函数单测：分组派生函数（连续/打断/阈值/running 边界 ×各场景，对应 spec 4 个 Scenario）。
- TUI 交互：组展开 Set toggle、全局切换后组解散。
- Web vitest：ChatView 分组渲染（4 条同名 → ×4 条目；点击展开 ToolCallCard 列表；running 打断）。
- 既有守卫：chat.rs 既有渲染测试、ChatView 既有测试全过。

## Migration Plan

单 PR 直接落地（纯渲染派生 + 新组件，无数据迁移）。回滚 = revert commit。
