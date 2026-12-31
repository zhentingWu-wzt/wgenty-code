# Design: fix-task-group-terminal-delivery

## 现状

- `TaskGroupStore::expire_due_groups`（`src/agent/task_group.rs`）遍历已过 deadline 的 active group，对 `child_ids` 中**没有结果**的 child 插入 `ChildResult { status: Failed, error_code: Some("timeout"), summary: "" }`，并把 group 置为 `Expired`。
- `TaskGroupStore::record_result` 在 `lifecycle != Active` 时返回 `TaskGroupError::GroupClosed`。
- `AgentCoordinator::finish_child` 先写 store（`update_status` / `set_summary`），再调用 `record_mapped_child_result`。该函数拿到 `GroupClosed` 后直接 `Err`；`task.rs` 的 `force_record_child_result` 复用同一函数，同样失败。
- 因此「子代理成功 → 组已过期 → 结果写不进 → 组里保留一个空的 timeout 占位」这条路径会同时触发两个症状：成功结果丢失 + 上层看到伪造的 timeout。

## 方案

### 1. `expire_due_groups` 只给真正无终态的 child 合成 timeout

清扫时对每个 unfinished child，先看 coordinator 侧是否有可用的终态；更简单且不跨层的做法：**把清扫改成「只在 child 确实没有终态时写 timeout」，并且允许后续真实终态覆盖这个占位结果**。

具体：
- 在 `TaskGroupStore` 里区分「合成 timeout 占位」与「真实终态结果」（给 `GroupRecord` 增加一个 `synthetic_timeouts: HashSet<AgentId>`，或给 `ChildResult` 内部记录不加字段，用 group 级集合标记哪些结果是清扫合成的）。
- `record_result` 对已过期 group 的 child，如果该 child 的结果是合成 timeout，允许用真实终态替换（不返回 `GroupClosed`）；如果是真实终态已记录，仍返回 `ResultAlreadyRecorded`（保持幂等）。
- 对从未注册进 group 的 child 或已关闭 group 的新 child，仍返回 `GroupClosed` / `ChildNotRegistered`（保持既有安全语义，`expired_group_rejects_new_children_and_late_results` 的 add_child 断言不变）。

### 2. `finish_child` / 兜底路径不因 `GroupClosed` 丢弃终态

`record_mapped_child_result` 在 `record_result` 返回 `GroupClosed` 时：
- 若 group 仍然存在（只是 Expired），调用新增的 `record_terminal_result`（允许覆盖合成 timeout 占位）；
- 若 group 已被 claim/移除（`GroupNotFound`），说明结果已经交付或组已不存在，返回 `Ok(())` 并记录 debug 日志，不再当作错误让 `force_record_child_result` 报「group may remain blocked」。

`task.rs` 的 `force_record_child_result` 语义不变，只是不再走到「必然失败」的分支。

## 影响面

- 只动 `src/agent/task_group.rs` 与 `src/agent/coordinator.rs`，不新增模块、不改公共 JSON 契约。
- `expired_group_rejects_new_children_and_late_results` 需要按新语义调整：晚到的**真实**结果（`Completed`）应被接受并替换合成 timeout，而 `add_child` 仍被拒绝。
- 既有 `ResultAlreadyRecorded` 幂等断言继续成立。

## 风险

- 允许覆盖合成 timeout 后，若真实终态晚到，父代理可能先收到一次 timeout 批次（已 claim）后又收到真实结果——但 claim 后 group 会被 `remove_delivery` 移除，晚到结果走 `GroupNotFound → Ok(())` 被静默丢弃，与现状一致，不会重复交付。设计上保持「已 claim 的组不复活」。
- 不改变 deadline，因此长时间子代理仍会在 1 小时后被清扫——但至少不会被错误标记为 timeout 或丢失成功结果。
