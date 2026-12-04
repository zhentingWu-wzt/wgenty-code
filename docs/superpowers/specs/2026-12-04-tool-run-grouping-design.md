---
comet_change: tool-call-collapsible-display
role: technical-design
canonical_spec: openspec
status: final
archived-with: 2026-12-04-tool-call-collapsible-display
status: final
---

# Design: tool-call-collapsible-display — 连续同类工具调用聚合计数

## Context

探索期连续工具调用逐条刷屏。现有基础：TUI 单条折叠（`tool_collapsed` 默认 true）+ `ToggleCollapse`/`ToggleCollapseLatest` 全局与末条切换；Web `ToolCallCard` 折叠卡片。缺"连续同类聚合计数"。brainstorming 用户决策：只读类跨名聚合、两层渐进展开、成员行保留名字。

## Goals / Non-Goals

**Goals:** TUI + Web 主聊天流聚合（≥3）；复用既有折叠体系；纯渲染层派生。

**Non-Goals:** 不聚合子代理 action log/状态栏/聚焦视图；不改持久化与回放；写类工具永不聚合（只读清单跨名聚合为用户确认的最终语义）；不做 Web/TUI 状态同步。

## Decisions

### D1: 渲染层派生，不写回数据

`derive_tool_runs(messages) -> Vec<RenderItem>`，`RenderItem = Single(idx) | RunGroup { count, member_indices, last_args, last_desc }`。TUI 在 `chat.rs render()` 入口扫描；Web 在 `ChatView` useMemo。UIMessage/store/持久化零改动。

### D2: 分组键 = 只读类跨名 + 非 running + 连续 + ≥3（用户确认）

`READ_ONLY_TOOLS` 清单（grep/glob/search/file_read/ls/list/web_search/web_fetch/subagent_trace/codegraph_*/memory_*/think）——`Tool::is_read_only()` 存在于 trait 但 UIMessage/ToolExecution 不携带标记，清单法零结构改动；TUI（chat.rs 旁）与 Web（toolDescribe.ts 旁）各一份注释互指。running 消息独立渲染并打断分组。阈值 `TOOL_RUN_GROUP_MIN = 3`（TUI/Web 语义一致）。

### D3: 展开两层渐进（用户确认）

- 组行：`• {last_desc} ×N (collapsed)`（D4 聚合行信息）。
- 组展开（第一层）：显示成员行列表，每行 = 既有 `tool_description(name, args)` 单行折叠卡片（保留名字与参数，用户确认）。
- 成员行展开（第二层）：既有行为，看完整输出。
- TUI：App 加 `tool_run_expanded: HashSet<usize>`（组起始索引；消息只追加，索引稳定）。`ToggleCollapseLatest` 末条在组内 → toggle 组；`ToggleCollapse` 全局展开 → 成员 `tool_collapsed=false` 退出分组（组解散）。
- 键盘取舍（确认）：组展开后，第二层（成员行 → 完整输出）以鼠标点击成员行为主；键盘 Enter 在末组时作用于组级 toggle。非末组无键盘路径，接受。
- Web：`ChatView` 内 `useState<Set<组首消息id>>`；成员行渲染既有 `ToolCallCard`。

### D4: 聚合行 = 末次调用描述 + 计数

`tool_description(name, last_args)` 复用既有自然语言描述 + `×N` + collapsed 指示。

## Risks / Trade-offs

- [组展开 ≠ 内容全展开的预期差] → 两层渐进，文案"展开 N 条"。
- [running 完成后组边界重建闪烁] → 低频，可接受。
- [只读清单维护] → 新只读工具登记；集合稳定。
- [TUI 索引 key 稳定性] → 消息只追加不中间插入，索引稳定。

## Testing Strategy

- 派生纯函数单测：spec 4 Scenario（×12 聚合、2 条不聚、running 打断、只读跨名连续累积）。
- TUI 组展开交互测试；Web vitest（×4 聚合条目/展开 ToolCallCard/running 打断）。
- 既有 chat.rs / ChatView 测试守卫。
