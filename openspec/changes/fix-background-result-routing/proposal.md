## Why

Subagent 调用 `background` 工具时，工具上下文里的 `session_id` 是父 session（`AgentExecutionContext` 共享 session，`agent_id` 才是 subagent 自己的身份）。`BackgroundResult` 只带 `session_id` 没有 `agent_id`，结果因此被投递到父 session 的主 agent——subagent 自己永远看不到它启动的后台命令结果，而主 agent 会收到一条自己没发起的 background 通知。此外 subagent 结束/取消后其后台命令仍在运行，结果继续泄漏到后续 turn（真实会话中已观察到大量历史遗留结果）。

## What Changes

- `BackgroundResult` 增加 `agent_id` 字段；`background` 工具在 subagent 上下文里记录发起者的 `agent_id`（root agent 为 `None`）
- subagent loop 增加接收自身 background 结果的 seam：结果按 `(session_id, agent_id)` 路由回发起的 subagent，而非注入父 session
- root agent 的 background 结果行为保持不变（仍注入自身 session 的主 loop）
- subagent 终止/取消时，清理（kill）它尚未完成的 background 任务，防止结果在后续 turn 泄漏
- 补充对应单测与集成测试

## Capabilities

### New Capabilities
- `background-result-agent-routing`: 按 agent 归属路由 background 命令结果（subagent 接收自己的结果；root 行为不变），并在 subagent 终止时清理其后台任务

### Modified Capabilities
- `subagent-result-delivery`: subagent 结果投递事务补充「background 命令结果归属发起 agent」的约束（与既有子代理结果投递语义一致）

## Impact

- 代码：`src/tools/execution/background.rs`、`src/tools/context.rs`（如需）、`src/daemon/state.rs`、`src/daemon/run_loop.rs`、`src/teams/subagent_loop.rs`、`src/teams/guarding_tool_port.rs` 及相应测试
- 数据：`BackgroundResult` 新增可选 `agent_id` 字段（兼容旧记录，缺失视为 root）
- 无迁移（内存/队列结构，不涉及持久化 schema）
