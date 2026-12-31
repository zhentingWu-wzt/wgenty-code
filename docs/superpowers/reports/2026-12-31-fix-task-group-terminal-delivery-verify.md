# Verify Report: fix-task-group-terminal-delivery

- 日期：2026-12-31
- 模式：light（脚本因 OpenSpec 产物计入文件数判 full；实际代码改动 2 文件、3 tasks、0 delta spec，符合 tweak 轻量条件，手动覆盖为 light）
- 提交区间：`48b56bb9..0071956a`（2 个提交：`8a9ac1d0`、`0071956a`）
- 代码改动：`src/agent/task_group.rs`、`src/agent/coordinator.rs` 两个文件

## 6 项检查

| # | 检查项 | 结果 | 证据 |
|---|---|---|---|
| 1 | tasks.md 全部勾选 | PASS | `grep -c '^\- \[x\]'` = 3，未勾选 0 |
| 2 | 改动文件与 tasks 一致 | PASS | `git diff --name-only 48b56bb9..HEAD -- src/` → 仅 `agent/coordinator.rs`、`agent/task_group.rs` |
| 3 | 编译通过 | PASS | `cargo build -p wgenty_code` Finished |
| 4 | 相关测试通过 | PASS | `cargo test -p wgenty_code --lib agent::` → 249 passed / 0 failed / 1 ignored |
| 5 | 无安全问题 | PASS | 无 `unsafe`、无硬编码密钥；改动限于内存状态机 |
| 6 | 简化代码审查 | PASS | 两轮 `requesting-code-review`，见下 |

## 代码审查记录

| 轮次 | 审查对象 | 结果 | 处理 |
|---|---|---|---|
| 1 | `8a9ac1d0` | 0 Critical / 3 Important / 4 Minor | 全部修复 → `0071956a`：`GroupNotFound` 加日志、加强 claim 后晚到终态断言、标注 `GroupClosed` 为防御性不变量并清理兜底 Err 映射；补 M-1 部分替换测试、M-2 claim 后 `record_result` 断言 |
| 2 | `0071956a` | 0 / 0 / 4 Minor | `Ready to merge? Yes`；剩余 4 条均为可观测性/可测试性建议，不影响正确性 |

## 接受的 Minor（不影响行为）

- 第二轮 Minor-1：`tracing::debug!` 在默认 `wgenty_code=info` 下不可见 → 该事件频率低，保留 `debug!` 避免噪声，必要时可提升等级。
- 第二轮 Minor-2：兜底 `Err` 分支清理映射后，`force_record_child_result` 不再打印「group may remain blocked」→ 该分支按不变量不可达，已由 `task.rs` 的「failed to persist child terminal state」日志覆盖。
- 第二轮 Minor-3/4：防御性分支无测试覆盖、注释措辞 → 不影响正确性。

## 红绿验证

- `expired_group_rejects_new_children_but_accepts_real_terminal_over_timeout_placeholder`：旧代码在 `record_result` 处返回 `GroupClosed` → RED；修复后 GREEN。
- `finish_child_after_group_claimed_is_not_an_error`：旧代码 `finish_child` 返回 `TaskGroup(does not exist)` → RED；修复后 GREEN。

## 结论

**PASS** — 无 CRITICAL / IMPORTANT 问题。两个缺陷已修复：过期清扫不再伪造 `timeout` 覆盖真实终态；claim/移除后的晚到终态不再让 `finish_child` 失败并误报「group may remain blocked」。
