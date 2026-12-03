## Why

工作区存在一批已实现但未归档的未提交改动（subagent 进度/结果投递链路、会话保存、subagent timeout 默认值提升、fd 限制工具），是先前「subagent-result-delivery-timing」工作流（tasks 6/6 完成但未归档）的后续收尾与强化实现。需要将这批代码事实收编进 Comet 状态机统一跟踪，避免散落在 dirty worktree 中丢失归属。

## What Changes

- `src/teams/subagent_loop.rs`：子代理循环的进度/结果投递改进（约 137 行改动）。
- `src/tools/execution/session_manager.rs`：会话保存/恢复强化（约 148 行改动）。
- `src/teams/subagent_health.rs`、`src/tools/meta/rlm/pipeline.rs`、`run_script.rs`、`task.rs`、`task/tests.rs`、`task/transcript.rs`：transcript 落盘、失败诊断与超时相关收尾。
- `src/utils/fd_limits.rs`（新）+ `src/utils/mod.rs`、`src/main.rs`、`Cargo.toml`：fd 限制工具引入与装配。
- README/README.zh.md：配置表更新（含 subagent timeout 默认 3h）。
- 归档遗留：`openspec/changes/tool-call-natural-language/` 的删除（已归档至 archive，工作区删除是其收尾）。

## Capabilities

### New Capabilities
- `subagent-result-delivery-hardening`: 子代理结果投递链路的收尾强化：进度/结果投递改进、会话保存强化、超时提升与 fd 限制工具。

### Modified Capabilities
<!-- 本 change 收编已存在代码，行为级 delta 以实现实际内容为准，实现核对后补充 -->

## Impact

- 上述 src/teams、src/tools、src/utils、src/main.rs、Cargo.toml、README。
- 与 `subagent-result-delivery-timing`（前序 change，已 complete 未归档）的归档关系需在 build/verify 阶段核对。
- 不与 `subagent-streaming-visibility` change 重叠（该 change 尚未开始实现）。
