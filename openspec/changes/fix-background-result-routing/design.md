## Context

`background` 工具（`src/tools/execution/background.rs`）把 `session_id` 传给 `BackgroundManager::spawn_for_session`；daemon 层用 `result_hook` 把完成的 `BackgroundResult` 放进 `BackgroundResultInbox`（按 session 分区），再由 `prepare_background_continuation` 在下一个 turn 边界注入该 session 的主 loop。`BackgroundResult` 目前只有 session 归属，没有 agent 归属。subagent 通过 `AgentExecutionContext` 共享 `session_id`，其 `agent_id` 才是自身身份。

## Goals / Non-Goals

**Goals:**
- subagent spawn 的 background 命令结果回到该 subagent（在其 loop 内可见），不再注入父 session 主 agent
- subagent 终止/取消时清理其未完成 background 任务
- root agent 的 background 行为与现有测试完全不变

**Non-Goals:**
- 不改 background 工具的参数、超时、沙箱语义
- 不改 TUI/web 的 background 结果展示协议（只在路由层分流）
- 不引入持久化 schema 变更

## Decisions

### D1: `BackgroundResult` 增加可选 `agent_id`，root 为 None
`agent_id: Option<String>`，由 `BackgroundTool::run` 从 `ToolContext.agent` 采集：
- subagent（`context.agent.depth > 0` 或 `parent_id.is_some()`）→ `Some(agent_id)`
- root → `None`
兼容旧数据/旧结果（serde default）；缺失视为 root 结果，保持现有行为。

### D2: daemon 路由按 (session_id, agent_id) 分流
`BackgroundResultInbox` 增加按 agent 维度的分区。`prepare_background_continuation` 只 claim `agent_id == None`（root）的结果注入主 loop。带 `agent_id` 的结果不进入主 loop 的 continuation 队列。

### D3: subagent 接收自身 background 结果的 seam
subagent loop 需要一个读取点：在 subagent 的回合/round 边界检查自己的 background 结果并注入其上下文（与主 loop 的 inbox 注入同构，但限定 `agent_id`）。
备选（简化）：subagent 直接通过 `background` 工具的 `write_stdin`/轮询拿结果——被否，与「结果自动送达」的中断模型不一致，也不符合本次目标。

### D4: subagent 终止/取消时清理 background 任务
`BackgroundManager` 跟踪每个 task 的 `agent_id`；subagent 的 cancellation token（`AgentExecutionContext.cancellation`）触发时，kill 该 agent 名下仍运行的 background 任务，并丢弃其未消费结果。实现（Task 3 人类裁决）：Unix 上把 background 任务放进独立进程组（`process_group(0)` + `SandboxManager::execute_with_pid` 记录 PGID），`cancel_agent_tasks` 先读 PGID 再 `abort()`，并对整组发 `kill(-pgid, SIGKILL)` 以终止孙进程；Windows 直连路径仅 `abort()` + `kill_on_drop`（已知限制）。详见 Design Doc 的 Implementation Divergence 节。

## Risks / Trade-offs

- **结果归属在 subagent 退出后到达**：结果被丢弃（不允许泄漏到主 session）。这是有意取舍：宁可丢失也不污染主 agent。
- **并发/生命周期**：subagent α 的结果必须只给 α，不能给同一 session 的 β 或 root。按 `agent_id` 精确匹配。
- **回归风险**：root 路径必须零变化；靠现有 background/daemon 测试 + 新增 subagent 路由测试兜底。
- **实现复杂度**：subagent loop 需要新增一个收件点（D3），可能触及 loop 的 round 边界逻辑，需仔细对齐现有 inbox 注入模式。
