# 验证报告：fix-web-auto-compaction

- 日期：2026-12-16
- 变更：`fix-web-auto-compaction`
- 验证模式：full（规模评估：8 任务 / 2 capabilities / 21 文件）
- Design Doc：`docs/superpowers/specs/2026-12-16-fix-web-auto-compaction-design.md`
- 实现提交：`3d92e6a8`、`9dfb43f8`、`d064a6c6`、`e56b5cd9`、`4aecc281`

## 1. 完整性与实现映射

| 维度 | 检查项 | 结果 | 证据 |
|---|---|---|---|
| Completeness | tasks.md 8/8 完成 | ✅ | `openspec instructions apply` → 8 complete / 0 remaining |
| Completeness | 计划 24 步全部勾选 | ✅ | `docs/superpowers/plans/2026-12-16-fix-web-auto-compaction.md` |
| Completeness | 普通 daemon run 接入 ApiCompactor | ✅ | `src/daemon/run_loop.rs:2686-2690`（构造）、`2898`（LoopHooks.compactor） |
| Completeness | 跨轮压缩状态持久化与恢复 | ✅ | `src/context/memory_session.rs:13-71`（metadata 编解码）、`src/daemon/run_loop.rs:2632,2640`（起始读取与传入保存）、`2849-2881`（快照恢复） |
| Completeness | 原子保存 history + 压缩状态 | ✅ | `src/daemon/run_loop.rs:2491-2527`（单次 `update_session_record` 闭包内写入两者） |
| Completeness | 外部 history 替换清理状态 | ✅ | `src/daemon/handlers/sessions.rs:176-180`（PUT messages 清除）；`src/daemon/run_loop.rs:2498-2520`（sanitize 插入消息时丢弃陈旧索引） |
| Completeness | 明确上下文/token-limit 错误分类 | ✅ | `src/agent/runtime/compactor.rs:146-160`（仅匹配明确短语，不裸匹配 400） |
| Completeness | 有界恢复（摘要优先、微压缩兜底） | ✅ | `src/agent/runtime/loop_.rs:1392-1470`（`recover_context_limit`、`view_chars`）、`159-169`（`context_limit_recovery_attempted`） |
| Correctness | 压缩不改写原始 history | ✅ | `save_session_history` 仅把 `messages` 设为原始 history；测试 `save_session_history_persists_validated_compaction_state_once` |
| Correctness | 旧会话/损坏状态安全降级 | ✅ | `memory_session::tests::compaction_metadata`（3 tests） |
| Coherence | 与 Design Doc 方案 A 一致 | ✅ | Session metadata 存版本化状态；原始 history 保留；索引严格校验 |
| Coherence | delta spec 与 design doc 无矛盾 | ✅ | 两个 delta spec 与 design doc 描述一致（无 Implementation Divergence） |

## 2. 场景覆盖

| Delta Spec 场景 | 结果 | 测试/实现证据 |
|---|---|---|
| 长会话在模型请求前自动压缩 | ✅ | `ordinary_run_auto_compacts_and_restores_view_across_turns`（真实本地假上游，断言摘要块进入请求与 compactor 被调用） |
| 压缩失败不丢失历史 | ✅ | `failed_summary_keeps_raw_history_intact`（压缩失败后旧消息逐字保留，仅追加新回复） |
| 下一轮沿用已压缩前缀 | ✅ | `ordinary_run_auto_compacts_and_restores_view_across_turns`（第二轮断言不再重复压缩且请求含摘要块） |
| 旧会话与损坏状态安全降级 | ✅ | `legacy_and_invalid_compaction_metadata_degrade_safely` |
| 外部 history 替换使压缩状态失效 | ✅ | `update_session_messages_clears_stale_auto_compaction_metadata`；`save_drops_compaction_state_when_sanitize_shifts_indices` |
| Kimi token-limit 错误触发压缩重试 | ✅ | `context_limit_error_compacts_and_retries_once`（使用真实 Moonshot/LiteLLM 400 样本） |
| 非上下文 400 不被误恢复 | ✅ | `non_context_400_never_triggers_compaction`；`detects_only_explicit_context_limit_errors` |
| 取消优先于恢复 | ✅ | `cancelled_context_limit_recovery_does_not_issue_retry` |
| 自动压缩后保存完整历史 | ✅ | `save_session_history_persists_validated_compaction_state_once` |
| 非法状态不使用摘要替代历史 | ✅ | `compaction_state` 单测（空摘要/越界/版本/摘要与边界不匹配） |
| 恢复后的请求遵循既有视图策略 | ✅ | `context_limit_without_compactor_can_micro_compact` + 既有微压缩测试集 |
| 重复上下文超限停止恢复 | ✅ | `repeated_context_limit_does_not_loop_forever`（两次超限后终止，最多 2 次请求） |

## 3. 验证命令与证据

| 命令 | 结果 |
|---|---|
| `cargo check --lib` | ✅ 通过 |
| `cargo test --lib agent::runtime::loop_tests::` | ✅ 32 passed, 0 failed |
| `cargo test --lib daemon::run_loop::tests::` | ✅ 67 passed, 0 failed |
| `cargo test --lib context::memory_session::tests::compaction_metadata` | ✅ 3 passed, 0 failed |
| `cargo test --tests` | ✅ 223 passed, 0 failed |
| `cargo clippy --all-targets -- -D warnings` | ✅ 通过，0 warnings |
| 改动文件 `rustfmt --edition 2021 --check` | ✅ 通过 |
| `cargo test --all-targets` | ✅ lib 2243 passed / 0 failed / 1 ignored；集成 223 passed / 0 failed / 3 ignored |

## 4. 问题清单

### 已修复（首轮 verify 失败项）

- **`daemon::handlers::tests::await_task_group_delivers_ready_group_without_waiting`** 首轮失败：`fast path must not wait`（`src/daemon/handlers/tests.rs:3703`）。
  - 根因：`global_event_test_state` 未隔离项目注册表，`await_task_group` 的 `effective_session_root → resolve_session` 遍历了开发者真实 `~/.wgenty-code/projects.json` 中的 12 个已注册项目并触发磁盘扫描，耗时超过测试的 1 秒阈值。
  - 修复：`global_event_test_state` 用 tempdir 中的 `ProjectRegistry::load` 覆盖 `state.projects`，与 `multi_project_session_routing` 等测试的既有隔离方式一致（commit `4aecc281`）。
  - 复验：单测通过；`cargo test --all-targets` 全绿。

### CRITICAL / IMPORTANT

- 无。

## 5. 结论

- 本 change 的实现完整、正确、与设计与 delta specs 一致；全部新增与既有测试通过。
- 首轮验证发现的唯一失败项已定位为测试状态未隔离环境的根因并修复、复验通过。
- 具备归档条件。
