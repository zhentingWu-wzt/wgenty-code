---
comet_change: fix-background-result-routing
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-21-fix-background-result-routing
status: final
---

# Background 结果按 Agent 路由 — 技术设计

日期：2026-12-18
Change：`openspec/changes/fix-background-result-routing/`（proposal/design/tasks/delta specs 为 canonical 需求源）

## 背景

`background` 工具在 subagent 上下文里调用时，`ToolContext.agent.session_id` 是父 session（`AgentExecutionContext` 的 session 对 root 和所有子代理共享，`agent_id` 才是子代理自身身份）。`BackgroundResult` 只带 `session_id`，没有 `agent_id`，导致：
- 结果被投递到父 session 的主 agent（`prepare_background_continuation` 按 session 注入主 loop）
- subagent 自己永远看不到它启动的后台命令结果
- subagent 终止后其 background 任务仍在跑，结果继续在后续 turn 泄漏到主 session

## 方案

### 1. `BackgroundResult` 增加可选 `agent_id`

- 字段 `agent_id: Option<String>`（`#[serde(default)]`，向后兼容旧记录）
- `BackgroundTool::run` 从 `ToolContext.agent` 采集：`context.agent.depth > 0 || context.agent.parent_id.is_some()` → `Some(agent_id)`；root → `None`
- `BackgroundManager::spawn_for_session` 增加 `agent_id: Option<String>` 参数，透传到所有结果构造点（`background_from_sandbox`、`failed_result`、direct 分支、timeout 分支、`push_subagent_result` 补 `agent_id: None`）

### 2. daemon 按 `(session_id, agent_id)` 分流

- `BackgroundResultInbox`：新增 `agent_partitions: HashMap<(String session_id, String agent_id), Vec<BackgroundResult>>`（按到达顺序）
- `BackgroundResultInbox::enqueue`：
  - `agent_id == None` → 现有 `by_session` 路径（root，行为不变）
  - `agent_id == Some(a)` → 存入 `agent_partitions[(session_id, a)]`
- `retain_and_broadcast_background_result` 仍然保留+广播（UI 可见），但**只在 `agent_id == None` 时**向 scheduler 发 `BackgroundSchedulerEvent::ResultReady`（root continuation 只消费 root 结果）
- `claim_background_results_for_session` 只 claim `by_session`（root）——不变
- 新增 `claim_agent_background_results(session_id, agent_id)` 供 subagent 读取并移除
- 新增 `discard_agent_background_results(session_id, agent_id)` 供 subagent 终止时清理

### 3. subagent 接收自身 background 结果

- subagent loop 的 `InboxPort` 是 `Option<&dyn InboxPort>`，在 `run_subagent_loop_with_permissions` 装配处构造一个组合 inbox：
  - `SubagentInbox { mailbox: Option<MailboxInbox>, background: Option<Arc<BackgroundResultSource>>, agent_id, session_id }`
  - `drain()`: 先 drain mailbox（现有行为），再 `claim_agent_background_results(session_id, agent_id)`，用 `BackgroundManager::format_notification(&results)` 格式化为 `ChatMessage::user(...)` 一并返回
- 结果来源：daemon 的 `DaemonState` 需要通过某种方式在 subagent loop 可访问。最小侵入方案：给 `run_subagent_loop_with_permissions` 加一个可选参数 `background_result_source: Option<Arc<dyn AgentBackgroundResults>>`（trait 定义在 teams 层，daemon 在装配 `TaskTool` 时注入实现，读 `DaemonState` 的 agent 分区）。
- 若 daemon 未注入（headless CLI 等），回退为仅 mailbox（当前行为）

### 4. subagent 终止时清理

- `BackgroundManager` 增加 `running_tasks: Arc<Mutex<HashMap<String, AgentTaskHandle>>>`，`AgentTaskHandle { agent_id: Option<String>, abort: AbortHandle }`
- `spawn_for_session` 保存 `JoinHandle::abort_handle()`；任务结束时移除该条目
- 新增 `cancel_agent_tasks(agent_id: &str)`：对 `agent_id` 匹配的运行中任务调用 `abort.abort()` 并移除
- subagent 退出路径（`run_subagent_loop_with_permissions` 的 cancel/timeout/return）在返回前调用：
  - `background_manager.cancel_agent_tasks(agent_id)`（需通过上述注入的来源或给 `BackgroundManager` 直接访问）
  - `discard_agent_background_results(session_id, agent_id)`（丢弃未消费结果）

## 测试策略

- 单测：subagent 上下文 `background` spawn → `BackgroundResult.agent_id == Some(agent_id)`；root → `None`
- 单测：`BackgroundResultInbox` 带 agent_id 的结果不进 `by_session`、不触发 `has_pending_for_session`；`claim_agent_background_results` 按 `(session, agent)` 精确返回
- 单测：`prepare_background_continuation` 对带 agent_id 的结果不产生 continuation；root 结果行为不变（保留既有测试）
- 单测：`SubagentInbox::drain` 返回 mailbox 消息 + 自己的 background 结果；同 session 另一个 agent 的结果不出现
- 单测：`cancel_agent_tasks` abort 运行中任务并清理；`discard_agent_background_results` 清空分区
- 回归：现有 background/daemon/teams 测试全绿

## 风险

- **跨 daemon 注入 seam**：`run_subagent_loop_with_permissions` 签名扩展需同步所有调用点（task spawn、model fallback、teams）；以 `Option` 参数减少侵入
- **subagent 退出后到达的结果**：丢弃，不泄漏到主 session（有意取舍）
- **root 行为零变化**：`by_session`/`ResultReady` 路径不动；靠现有测试 + 新增 agent 分区测试兜底
- **内存**：agent 分区在 subagent 终止时必须清理（`discard_agent_background_results`），否则未消费结果累积

## Implementation Divergence

实现阶段（Task 3，人类裁决）对「subagent 终止时清理 background 任务」做了范围扩展，以真正终止被取消的命令：

- 原设计（§4）只写 `cancel_agent_tasks` 对运行中任务调用 `abort.abort()`。但 `abort()` 取消 tokio 任务后 `Child` 被 drop，`kill_on_drop` 只向直接子进程（`sh` / 沙箱包装进程）发信号，真正的命令是孙进程，会被 reparent 到 PID 1 继续运行。
- 实际实现（Unix）：所有 background spawn 路径在 spawn 前设置 `cmd.process_group(0)`，使直接子进程成为新进程组组长（PGID = 子进程 PID）；`cancel_agent_tasks` 在被 abort 任务尚未 `is_finished()` 时（先读 PGID 再 abort）调用 `kill_process_group(pgid)` 对整组发 `libc::kill(-pgid, SIGKILL)`。涉及 `src/tools/execution/background.rs`、`src/sandbox/mod.rs`（新增 `SandboxManager::execute_with_pid` 回传 spawn 后 PID）、`src/sandbox/backends/{linux,macos,none,windows}.rs` 的 spawn 前进程组设置。
- Windows：直连路径无进程组/Job Object，保持 `abort()` + `kill_on_drop`（仅终止直接子进程，已知限制，代码注释已注明）。
- 未改变 background 工具的参数、超时、沙箱语义；未改变 `run_shell_command` / session_manager 的进程组语义（只在 background 直连与沙箱 spawn 路径设置）。

该扩展不违反 delta spec 语义（行为更强），仅补记于此处。
