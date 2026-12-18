# Verification Report: tool-call-optimization

日期：2026-12-18
Change：`openspec/changes/tool-call-optimization/`
验证模式：full（19 任务 / 2 delta spec capabilities / 75 变更文件）

## Summary

| Dimension | Status |
|---|---|
| Completeness | 19/19 tasks checked ✅；2 capability delta specs 全部有实现 |
| Correctness | 7/7 requirements 实现并有测试覆盖 |
| Coherence | 与 Design Doc 一致（final review 通过；2 条规范文本漂移已修正） |

## 验证命令证据（本轮实测）

| 命令 | 结果 |
|---|---|
| `cargo build` | exit 0（Finished dev profile 0.42s） |
| `cargo clippy --all-targets -- -D warnings` | exit 0（0 warning） |
| `cargo test --lib` | **2269 passed; 0 failed; 1 ignored** |
| `openspec validate tool-call-optimization --strict` | Change 'tool-call-optimization' is valid |
| tasks.md 未勾选项 | 0 |
| plan 未勾选项 | 0 |

## Requirement → 实现/测试映射

| Requirement | 实现证据 | 测试证据 |
|---|---|---|
| apply_patch 失败上下文回显 | `src/tools/filesystem/apply_patch.rs:369-378`（`nearest_context`，exact≻prefix 分层、±10 行、≤2KB） | `apply_patch.rs` tests（context_not_found_echoes_nearest_snippet / without_any_candidate / truncates_over_2kb / 边界） |
| 参数校验 denial 自包含提示 | `src/permissions/policy.rs:289,835-848`（`missing_param_message`） | `policy.rs` tests（missing_command_param_message_includes_schema_hint 等 4 项） |
| metrics 账本命令头维度 | `src/tool_metrics/ledger.rs`（SCHEMA_VERSION=2, migrate 事务内 column_exists）、`mod.rs:98` `sanitize_command_head`、`src/tools/mod.rs:584-592` 填充 | ledger/ mod 单测（迁移幂等、record round-trip、sanitize allowlist） |
| metrics summary 超时与超大输出 | `src/tool_metrics/query.rs:190-215`（TimeoutStats / OversizedStats / 阈值 1_048_576）、CLI `src/cli/tool_metrics.rs:128-155`、daemon handler、web types/视图 | query.rs tests（summary_includes_timeouts_oversized_and_command_heads、阈值边界、top 5 上限） |
| subagent 调用记录 project_path | `src/teams/guarding_tool_port.rs:124-131`、`src/daemon/run_loop.rs`、`src/cli/headless_runtime.rs` | `src/tool_metrics/mod.rs` record_denial_persists_project_path（#[serial]） |
| 禁止轮询 subagent 结果指引 | `src/prompts/base.md:153`、`src/tools/meta/task.rs:532`、`src/tools/execution/background.rs:464` | `src/tools/meta/task/tests.rs`（description 断言） |
| Shell 工具命名（run_shell_command / start_shell_session） | `src/tools/mod.rs:564-585` 注册/白名单；全仓旧名仅剩展示回放 + 负向断言 | `tests/integration/integration_test.rs:37-38` 负向断言 + 全量 2269 测试 |

## 已知并接受的偏差

- **web vitest 未执行**：`web/node_modules` 不存在，`cd web && npm test` 无法运行（延期验证）。web 改动为 switch-case/测试字符串替换 + 新字段渲染，已由 final review 静态复核。
- **`src/tools/execution/run_test.rs` 既有 rustfmt 漂移**：pre-existing，非本 change 引入。
- **CLI 额外 `command heads` 区块**：brief 外增益，已披露，不破坏既有断言。
- **只读介质查询会写盘**（migrate 快路径前的 WAL/迁移路径）：已披露取舍。
- **final review 2 条 Important 规范文本漂移**：已在本轮修正（`server-interaction-tools/spec.md` 澄清前端旧名仅历史回放；`tool-call-diagnostics/spec.md` 移除 run_test）。

## Final Whole-Branch Review 结论

通过（无 Critical；4 条验证命令全部 EXIT=0）。
