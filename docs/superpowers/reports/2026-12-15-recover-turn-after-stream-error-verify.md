# recover-turn-after-stream-error 验证报告

## 结论

| 维度 | 结果 |
| --- | --- |
| Completeness | 4/4 tasks 完成，无 delta spec |
| Correctness | 可恢复错误非终止、最终失败终止均有覆盖 |
| Coherence | 遵循 design.md 的 `stream_error` / `turn_error` 分离决策 |
| 独立审查 | 已修复审查指出的最终失败终止遗漏：`publish_turn_error` 覆盖所有 run 退出失败路径 |
| 全量测试 | 2142 通过、1 失败、1 忽略；失败为无关的既有配置迁移用例 |

## 证据

- No Project session `9789e2bf-440a-4111-82e7-d16bff78c37b`：运行中的 daemon run 在报错后继续产生工具轮次；两条后续消息保留在队列，未丢失。
- `cargo test ... daemon::run_loop::tests --lib`：62 通过。
- `cargo test ... tui::app::server_side::tests --lib`：21 通过。
- `cargo test ... agent::runtime::stream --lib`：3 通过。
- Web `sessionRunner.test.ts` + `wsChannel.test.ts`：36 通过。
- `npm run build`：通过。
- `cargo test --lib`：2142 通过、1 失败、1 忽略。
- `cargo fmt -- --check`：通过。

## 审查闭环

- 审查基于中间版本发现：所有 `StreamError` 改为非终止后，`run_agent_loop` 返回 `Err`、取消及启动/最终保存失败会丢失终止事件。
- 当前 `src/daemon/run_loop.rs` 已通过 `publish_turn_error` 在 `run_session_turn` 的启动失败、模型/root 初始化失败、取消、循环失败和最终保存失败边界发布 `turn_error`。
- 只有循环内部的模型/流错误发布非终止 `stream_error`；daemon 62 项、TUI 21 项、Web 26 项回归测试在修复后重新通过。

## 已知非阻塞项

- `config::tests::load_from_disk_rejects_conflicting_same_name_profiles_without_rewriting` 在全量测试失败，位置 `src/config/tests.rs:1462`。本次未修改配置或迁移代码；目标回归测试均通过。此失败单独记录，不在本 bug 修复中扩展处理。
- 分支与提交均保持用户现状，未自动提交、合并或归档。
