# Tasks

## 1. BackgroundResult 增加 agent 归属

- [x] 1.1 `src/tools/execution/background.rs`：`BackgroundResult` 增加 `agent_id: Option<String>`（serde default，向后兼容）；`background_from_sandbox` / `failed_result` / 测试构造补字段
- [x] 1.2 `BackgroundTool::run` 从 `ToolContext.agent` 采集发起者：subagent（depth>0 / parent_id.is_some）→ Some(agent_id)，root → None；`spawn_for_session` 传递 agent_id
- [x] 1.3 单测：subagent 上下文产生结果带 agent_id；root 上下文为 None

## 2. daemon 按 agent 路由分流

- [ ] 2.1 `src/daemon/state.rs`：`BackgroundResultInbox` 按 `(session_id, agent_id)` 分区/标记；`claim_background_results_for_session` 与相关 snapshot 仅对 root（agent_id=None）结果生效（或按 agent 查询的 API）
- [ ] 2.2 `src/daemon/run_loop.rs`：`prepare_background_continuation` 不改（依赖 inbox 的 root 过滤）；确认 `record_background_result`/`retain_and_broadcast_background_result` 对带 agent_id 的结果不触发 root session 的 ResultReady 调度
- [ ] 2.3 单测：带 agent_id 的结果不触发主 session continuation；root 结果行为不变（保留既有测试）

## 3. subagent 接收自身 background 结果

- [ ] 3.1 在 subagent loop（`src/teams/subagent_loop.rs`）增加读取自身 background 结果的 seam：按 `(session_id, agent_id)` 查询/claim 已完成结果并注入其上下文/回合
- [ ] 3.2 单测：subagent 的 background 结果被该 subagent 消费；不会送给同 session 的其他 agent

## 4. subagent 终止时清理 background 任务

- [ ] 4.1 `BackgroundManager` 跟踪 task→agent 归属；提供按 agent 取消/终止的运行中任务接口
- [ ] 4.2 `subagent_loop` 在退出/取消/失败路径调用清理，丢弃其未消费结果；确保不再注入父 session
- [ ] 4.3 单测：subagent 取消后其 background 任务被终止且无结果泄漏

## 5. 收尾

- [ ] 5.1 `openspec validate fix-background-result-routing --strict` 通过
- [ ] 5.2 `cargo build` + `cargo test --lib` + `cargo clippy --all-targets -- -D warnings` 通过
