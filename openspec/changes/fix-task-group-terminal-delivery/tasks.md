# Tasks: fix-task-group-terminal-delivery

- [x] 1.1 `src/agent/task_group.rs`：过期清扫只给**确实没有终态**的 child 合成 `timeout`，并让真实终态可以覆盖这个合成占位；`add_child` 仍拒绝过期 group，真实终态重复写入仍返回 `ResultAlreadyRecorded`。先写 RED 测试（`expired_group_rejects_new_children_and_late_results` 改为断言真实终态可覆盖 timeout 占位；新增：真实终态先到、清扫后不被改写）。
- [x] 1.2 `src/agent/coordinator.rs`：`record_mapped_child_result` 不再因组状态丢弃终态——组已过期时 `record_result` 已用真实终态覆盖合成 timeout 占位（task 1.1）；组已被 claim/移除（`GroupNotFound`）时清理映射并返回 `Ok(())`，不再让 `finish_child` / `force_record_child_result` 报「group may remain blocked」。补 coordinator 层测试：过期后 `finish_child` 成功结果仍能被 claim 到且 `status == Completed`；claim 后晚到的终态不报错。
- [x] 1.3 验证：`cargo test -p wgenty_code agent::` 全绿（含 `task_group` 与 `coordinator` 新增/调整测试）；`cargo fmt -- --check`；`cargo clippy -p wgenty_code --all-targets -- -D warnings` 零 warning。
  - 实测：`agent::` 249 passed / 0 failed（新增 5 个：task_group 3、coordinator 2）；`cargo fmt -- --check` 零差异；clippy 零 warning。
  - 审查后补丁（I-1/I-2/I-3 + M-1/M-2）：`GroupNotFound` 分支加 `tracing::debug!` 记录被丢弃的晚到终态；兜底 `Err` 分支也清理 `child_groups` 映射；`GroupClosed` 分支注明为防御性不变量；加强 claim 后晚到终态测试（断言映射清理 + 不重复交付）；新增「部分替换占位」与「claim 后 `record_result` 返回 `GroupNotFound`」测试。
