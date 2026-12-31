# Proposal: fix-task-group-terminal-delivery

## Why

子代理结果交付链路存在两个相邻缺陷，都会让「子代理已经成功」这一事实被吞掉：

1. **终态写不进已关闭的 task group 时，成功结果直接丢失。** `AgentCoordinator::finish_child` 先更新 store，再调 `record_mapped_child_result`；后者在 `TaskGroupStore::record_result` 返回 `GroupClosed` 时把错误冒泡。`task.rs` 的兜底路径 `force_record_child_result` 走同一函数，同样失败，日志只有 `force_record_child_result: fallback recording also failed; group may remain blocked`。实测：一个 Task 14 子代理 `Subagent: completed successfully`，但终态落盘失败，结果未交付。
2. **过期清扫会把「已成功但未落盘」的子代理伪造成 `timeout`。** `TaskGroupStore::expire_due_groups` 对 group 内所有没有结果的 child 一律写入 `Failed + error_code: "timeout"`、`summary: ""`，不区分该 child 是否已经完成。上层（主会话）只看到 `<child-results>` 里 `status: Failed, error_code: timeout`，于是把一次成功运行误判为超时并据此决策。

## What

1. 终态写入遇到 `GroupClosed` 时不再吞掉结果：把已完成/已失败的结果落进该 group 的兜底记录（不因为 group 已过期就丢失终态），并且不再把 `GroupClosed` 当作需要 fallback 的错误上报。
2. 过期清扫只对**确实没有终态**的 child 合成 `timeout`；对已有终态、只是结果未落盘的 child，优先保留其真实终态（成功仍是成功），不再一律改写成 `timeout`。

## Scope

- `src/agent/task_group.rs`（`expire_due_groups`、`record_result` 语义与相关测试）
- `src/agent/coordinator.rs`（`record_mapped_child_result` / `finish_child` 对 `GroupClosed` 的处理）
- 相关单测。

## Non-Goals

- 不改变 task group 的 1 小时 deadline 本身。
- 不改变 `subagent_timeout_secs` 默认值或 `timeout_secs_override` 语义。
- 不改 `<child-results>` JSON 契约、不改 `ChildResult` 字段结构。
- 不引入持久化/重启恢复。
