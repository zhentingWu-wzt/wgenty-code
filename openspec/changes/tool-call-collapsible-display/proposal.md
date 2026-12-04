## Why

子代理执行或主 agent 的探索阶段会连续产生大量同类工具调用（如连续 `grep`/`file_read`/`execute_command`），TUI 与 Web 目前逐条展示为独立折叠卡片，视觉上刷屏且信息密度低——用户真正关心的"做了什么"被淹没在重复卡片里。参考主流编码代理的行为，连续同类调用应聚合成一条带计数的摘要行（如 "ran grep ×12"），按需展开查看全部。

## What Changes

- **TUI**：`committed_messages` 渲染层引入"连续同类工具调用 run-grouping"——连续 N 条（N ≥ 阈值 3）同名工具（且均非 running、均已折叠）在渲染时聚合为一行 `• grep ×12 (collapsed)`；展开操作（既有全局/单条切换事件复用）可展开该组全部成员。聚合是**渲染层派生视图**，不改动 `committed_messages` 数据结构与持久化。
- **Web**：`ChatView` 对连续同类 `ToolCallCard` 渲染为聚合条目（同样阈值 3），展示计数 + 最后一次调用的摘要，点开展开列表。
- 聚合规则：同名 + 同 role(tool) + 连续位置 + 全部非 running；任一 running 或不同名则打断分组。
- 展开状态与既有 `tool_collapsed` 折叠体系兼容（聚合展开 = 组内每条维持各自折叠态，组行本身可再点开/收起）。

## Capabilities

### New Capabilities
- `tool-run-grouping`: 连续同类工具调用的聚合计数显示（TUI + Web），阈值、打断规则、展开交互。

### Modified Capabilities
- `subagent-action-visibility`: 子代理 action log 在状态栏/聚焦视图的展示与聚合规则的关系（聚合不适用于子代理 action log——那边逐条是有意设计；本 capability 仅覆盖主聊天流）。

## Impact

- `src/tui/components/chat.rs`（渲染层分组派生）、`src/tui/app/event.rs` / `event_key.rs`（展开事件的组语义适配）。
- `web/src/features/chat/ChatView.tsx`（分组渲染）+ 新聚合组件；`ToolCallCard` 不改。
- 持久化/会话存储零改动（纯渲染派生）。
- 风险：分组边界与 streaming running 状态交错的闪烁——运行中的工具不参与分组。
