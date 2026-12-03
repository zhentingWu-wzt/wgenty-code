## Why

子代理运行期间对用户近乎"黑盒"：进度通道只报工具调用（read/grep 一串刷屏），模型的分析文字只在终态随结果一次性投递。用户无法判断子代理"正在想什么、是否走偏"，遇权限审批时信息量更低（只有工具名卡片）。主 agent 有实时 `ContentDelta` 流而子代理没有，属于同一条运行时链路上的可见性断层。现在补齐的基础设施已就绪：trace hub 广播 + WebSocket/SSE 推送 + `SubagentObserver` 文本捕获机制均已存在，只差把子代理切换到流式并放行增量事件。

## What Changes

- 子代理 LLM 请求从非流式整轮返回切换为流式：`StreamStyle::subagent()` 的 `prefer_non_stream` 改为 `false`，子代理循环装配点同步更新。
- 子代理运行时事件不再全量丢弃：`SubagentObserver` / 子代理循环的事件出口放行 `ContentDelta`（助手增量文字）与 `ReasoningDelta`（推理增量），映射为 `SubagentProgress` 的非终态增量事件，经 trace hub 实时推给 TUI/Web。
- `SubagentProgress` 新增增量字段（text delta / reasoning delta 携带通道），保持既有终态 `text_snapshot` 投递语义不变。
- 非流式 fallback 保留：provider 不支持流式或流式失败时回退到整轮返回，进度退回当前行为（轮次边界 Thought 事件），行为不劣化。
- 全局并发闸联动：文档化"主 agent 流 + 5 子代理流 ≤ `max_concurrent_llm_requests`"的容量关系；流式长连接占用计入该闸。
- Web/TUI 展示层：子代理节点显示实时文字流（状态栏/聚焦视图的 live text 区域），增量渲染、终态收口。

## Capabilities

### New Capabilities
- `subagent-streaming-visibility`: 子代理运行中的实时文字/推理增量流：流式请求、增量事件通道、UI 实时渲染、非流式回退与并发闸容量关系。

### Modified Capabilities
- `subagent-trace-streaming`: trace 流（SSE/WS）新增子代理文字增量事件类型，非终态事件携带 text delta；既有事件类型与脱敏语义不变。
- `subagent-action-visibility`: "Model text is displayed alongside tool calls" 的要求从"轮次边界快照"升级为"流式实时增量 + 快照"，TUI 展示语义扩展。

## Impact

- `src/agent/runtime/loop_.rs`：`StreamStyle::subagent()` 语义变更（流式化）。
- `src/teams/subagent_loop.rs`：事件出口 `emit` 放行策略、`SubagentObserver` 增量转发、非流式 fallback。
- `src/progress.rs`：`SubagentProgress` 增量字段（向后兼容，可选字段）。
- `src/teams/trace_sink.rs` / `src/daemon/handlers.rs`：新事件类型映射与推送。
- `web/src/**`、TUI 子代理状态组件：实时文字渲染。
- 并发：`models.transport.max_concurrent_llm_requests`（默认 8）同时承载主 agent 与子代理的流式长连接；文档与容量说明更新。
- 风险：并发子代理全部流式时在飞请求数上升（429 退避已有 `rate_limit_retry_wait` 兜底）；非流式 provider 兼容性由 fallback 保证。
