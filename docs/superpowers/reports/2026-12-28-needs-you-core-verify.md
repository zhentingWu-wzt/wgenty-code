# Verification Report — needs-you-core

- Date: 2026-12-28
- Mode: full（scale 评估：18 tasks / 4 delta capabilities / 19+ files，三项均超阈值）
- Base: df9b8ad1 (dev) → Round 1 HEAD c4c0b2e3 → Round 2 HEAD eb5762c7
- Branch: feature/20261228/needs-you-core

## Process Note

**Round 2（2026-12-28）**：Round 1 验证通过后、归档前，用户质疑「session 队列 8 条就满，补答为什么还要
受它限制」。核实后确认 Round 1 的 D3 实现（补答经 `enqueue_message` 进 session 内存队列）有两个真实缺陷：
队列满时补答被静默丢弃；daemon 重启时队列内容丢失。经用户决策 `archive-reopen → verify-fail` 回 build，
以设计 D7 修订：补答持久保存在收件箱（`delivered_at`），下一轮 turn 启动时注入。Round 2 覆盖修订后的全部制品。


Build 阶段在主会话直接完成（`build_mode: direct`，`direct_override: true`），未经
`/comet-build` 入口，分支在实现完成后才从 `dev` 切出。用户知情并选择「切分支 + 补状态
→ /comet-verify」。实现未重做。

## Summary

| Dimension | Status |
|---|---|
| Completeness | 12/12 tasks checked；4 delta-spec capability 全部有实现 |
| Correctness | 8/8 本 change 相关 Requirement 有实现；新增 Scenario 全部映射到测试 |
| Coherence | 遵循 Design Doc 全部 6 项 Decision（1 项文档措辞不一致，见下） |

## Round 1 — Fresh Verification Evidence

| Check | Command | Result |
|---|---|---|
| Format | `cargo fmt --check` | CLEAN |
| Lint | `cargo clippy --all-targets -- -D warnings` | 0 warnings |
| Unit tests | `cargo test -p wgenty_code --lib -- needs_you permission_bridge interaction_bridge` | 31 passed / 0 failed |
| Integration | `cargo test -p wgenty_code --test integration needs_you` | 4 passed / 0 failed |
| Full suite | `cargo test --all` | 2684 lib + 228 integration passed / 0 failed / 1+3 ignored（exit 0） |
| Docs | `cargo doc --no-deps -p wgenty_code` | 0 warnings |
| Spec | `openspec validate needs-you-core --strict` | valid |

## Issues Discovered & Disposition

| # | Severity | Finding | Disposition |
|---|---|---|---|
| 1 | CRITICAL（构建门禁） | `src/daemon/mod.rs` 的 `tick % PRUNE_EVERY_TICKS == 0` 触发 `clippy::manual_is_multiple_of`，`-D warnings` 下编译失败。build 阶段加 prune 循环后未重跑 clippy | 已修：改用 `is_multiple_of`（ca6b99f9） |
| 2 | WARNING（spec/proposal 不一致） | core delta spec 残留 `Requirement: Clients can act on inbox items`（TUI 面板 / Web 顶栏 2 个 Scenario），但 proposal 与 tasks 明确将客户端 UI 拆分至 `needs-you-clients`；后者已有自己的 `Clients render and answer the inbox`。若归档会把一个未实现的 SHALL 写进主 spec 并与 clients 重复 | 已修：从 core delta spec 删除（ca6b99f9），用户决策 |
| 3 | SUGGESTION（文档措辞） | tasks.md 1.2 写「hub 以 OnceCell/global 方式获取，与 trace_hub() 同模式」，实现为 `DaemonState` 注入（`with_event_bus`）。Superpowers Design Doc 原文即 `hub: GlobalEventHub, // injected from DaemonState` / `new(path, hub)`——注入是设计原意，是 tasks.md 转述有误 | 不改代码。注入优于全局单例：`DaemonState::new` 在测试中多次构造，全局 hub 会让测试串台、seq 混乱 |
| 5 | CRITICAL（全量测试门禁） | `cargo test --all` 2 个失败：`run_loop::tests::{ask_user_question_fires_idle_prompt_notification_before_waiter, resolve_ask_fires_permission_prompt_notification_before_waiter}`。**非本 change 引入**——在 `dev` 基线 worktree 上 5/5 失败（`daemon-turn-host-alignment` 遗留）。根因：测试等到同步 `AskUser`/`PermissionRequired` 事件后立刻读 hook recorder 文件，而 Notification hook 由 detached `tokio::spawn` 跑外部命令（`echo >> FILE; cat >> FILE.stdin`），记录行更晚落地、stdin JSON 更更晚，读到空或截断 JSON | 已修（用户选择顺手修）：新增 `wait_for_notification_events` 轮询至记录行与 stdin JSON 均就绪；`recorded_notification_working_directories` 对截断 chunk 返回 None 而非 panic。修后 10/10 通过。仅改测试代码（c4c0b2e3） |
| 4 | 流程（非代码） | `.comet.yaml` 的 `handoff_context` 引用的 design-context.json 从未生成（design 阶段遗留），守卫校验失败 | 已修：用 `comet-handoff --write` 重建（临时切 phase design 再切回） |

## Round 2 — Fresh Verification Evidence（D7 修订后）

| Check | Command | Result |
|---|---|---|
| Format | `cargo fmt --check` | CLEAN |
| Lint | `cargo clippy --all-targets -- -D warnings` | 0 warnings |
| Unit tests | `cargo test -p wgenty_code --lib -- needs_you permission_bridge interaction_bridge late_needs_you late_answers_for_other` | 16 + 2 注入测试 passed / 0 failed |
| Integration | `cargo test -p wgenty_code --test integration needs_you` | 4 passed / 0 failed |
| Full suite ×2 | `cargo test --all`（连续两次） | 2924 passed / 0 failed 两次均绿 |
| Docs | `cargo doc --no-deps -p wgenty_code` | 0 warnings |
| Spec | `openspec validate needs-you-core --strict` | valid |

### Round 2 改动

- `NeedsYouEntry.delivered_at: Option<DateTime<Utc>>`（`#[serde(default)]`）
- `NeedsYouStore::prune` 只删 `delivered_at` 超过保留期的条目；新增 `undelivered_for_session` / `mark_delivered`
- `resolve_interaction` 兜底移除 `enqueue_message`；响应 `{resolved, late, delivery: "next_turn"}`
- `run_session_turn` 在 seed 构造时注入未投递补答（早于新用户消息），start save 成功后 `mark_delivered`
- delta spec（`needs-you-inbox` 新增 Scenario「补答跨重启与队列深度限制仍能送达」、prune 语义改为自 `delivered_at` 起算；`server-interaction-tools` 措辞）、proposal、design D7、tasks 3b.1–3b.6、`docs/API.md`、`CHANGELOG.md`

### Round 2 Issues

| # | Severity | Finding | Disposition |
|---|---|---|---|
| 6 | CRITICAL（设计缺陷，Round 1 漏检） | D3 让补答走 session 内存消息队列：`MESSAGE_QUEUE_MAX_DEPTH=8` 满时补答被静默丢弃（Round 1 实现返回 200+`warning`，客户端无从得知）；队列不持久化，重启即丢——与「收件箱重启可恢复」目标矛盾 | 已修：D7，见上。根因是 Round 1 把 `enqueue_message` 当作「下一轮用户输入」的等价物，未核对该队列的容量与持久化语义 |
| 7 | WARNING（既有 flaky，范围外） | `tools::external_tool_tests::execute_with_context_records_only_the_command_head` 在 `cargo test --all` 下 8 次中 2 次失败。根因：`326bbd89` 引入的 `GLOBAL_LEDGER`（`OnceLock<RwLock<Option<_>>>`）为进程全局，5 处测试 `set_global_tool_metrics_ledger` 在并行下互相覆盖。本 change 未触及 `tools/` 与 `tool_metrics*`；单独运行 3/3 通过；Round 2 新增的 2 个真实 turn 测试提高了并发压力使其暴露 | 用户决策：记 WARNING，另开 hotfix。连续两次全量 2924/0 |

## Design Adherence（design.md D1–D6）

| Decision | Status |
|---|---|
| D1 单文件 JSON `~/.wgenty-code/needs-you.json`，整体重写 | ✅ `NeedsYouStore::write_atomic`，走 `app_state.paths.config_dir`（测试 hermetic） |
| D2 `Arc<dyn NeedsYouSink>` trait 注入，`teams` 不依赖 `daemon` | ✅ `src/teams/needs_you_sink.rs`；`permission_bridge.rs` 无 `crate::daemon` 引用 |
| D3 重启恢复 = pending 可见 + resolve 兜底，不重建 waiter | ✅ `handlers/permissions.rs` `Unknown → get_pending → mark_resolved → enqueue_message` |
| D4 清理挂既有 30s 任务 | ✅ 每 20 tick（10 分钟）`prune_default` |
| D5 payload 可反序列化回原结构 | ✅ `question_entry_keeps_full_payload_and_truncates_summary` 做了 `QuestionPayload` 往返 |
| D6 `command` 截断 200 | ✅ `COMMAND_SUMMARY_MAX_CHARS`，`permission_entry` |
| D7（Round 2）补答 = 收件箱 `delivered_at`，下一轮注入 | ✅ `undelivered_for_session` / `mark_delivered`；`run_loop.rs` seed 注入；测试 `late_needs_you_answer_is_injected_before_the_new_message_and_marked_delivered` |
| ~~D3 的「排入 session 队列」~~ | 被 D7 取代；D3 其余部分（不重建 waiter、resolve 兜底）不变 |

## Scenario → Test Mapping（本 change 新增/修改的 Scenario）

| Scenario | Test |
|---|---|
| 提问阻塞时写入收件箱 | `interaction_bridge::tests::sink_receives_pending_once_and_resolved_once` |
| 权限审批阻塞时写入收件箱 | `permission_bridge::tests::sink_receives_pending_once_and_resolved_once`、`permission_entry_truncates_command_and_keeps_summary` |
| 重启后仍能看到待答问题 | `needs_you::tests::upsert_creates_file_with_0600_and_load_reads_back`、`needs_you::question_survives_restart_and_late_answer_is_queued` |
| 重启后补答被接受 | `needs_you::question_survives_restart_and_late_answer_is_delivered_next_turn`（200 / resolved / `delivery=next_turn` / 队列为空 / 磁盘） |
| 补答跨重启与队列深度限制仍能送达（Round 2 新增） | `run_loop::tests::late_needs_you_answer_is_injected_before_the_new_message_and_marked_delivered`、`late_answers_for_other_sessions_are_not_injected`、`needs_you::tests::{undelivered_answers_are_per_session_filtered_and_delivered_once, undelivered_answers_are_ordered_by_resolution_time, prune_removes_only_old_resolved_entries}` |
| 已解决条目过期清理 | `needs_you::tests::prune_removes_only_old_resolved_entries`（含 pending 永不过期） |
| 列出全部待办 / 未读计数 | `needs_you::list_and_count_filter_by_status_and_session_and_require_auth` |
| 新提问实时推送 / 回答后事件同步 / Needs you 变更推送 | `needs_you::tests::upsert_and_resolve_publish_needs_you_changed`、`prune_publishes_pruned_events`、`needs_you::inbox_changes_reach_the_global_event_stream`（SSE 端到端） |
| Resolve succeeds / Duplicate 409 / Unknown 404 | 既有 `daemon_conflicts.rs` + restart 测试后段 |
| Resolve after daemon restart | `needs_you::question_survives_restart_and_late_answer_is_queued` |
| Timeout keeps the inbox entry | `permission_bridge::tests::timeout_denies_without_resolving_the_inbox_entry`、`needs_you::late_permission_answer_after_timeout_is_accepted` |

既有 Scenario（session rule 放行 / escalation timeout deny / headless deny / todos·mode·WS-SSE 全局事件）
由既有测试覆盖，本 change 未改变其行为。

## Accepted Deviations

- **无代码层偏差。** Item 3 为文档措辞问题，代码与 Superpowers Design Doc 一致。
- **范围外修复（Item 5）**：修复了上一个 change 遗留的 2 个 flaky 测试。仅触及 `src/daemon/run_loop.rs` 的 `#[cfg(test)]` 区，产品代码零改动。用户决策：在本 change 顺手修而非另开 hotfix。

## Pending（非本 change 范围）

- TUI/Web 面板：`needs-you-clients`（已开 change，phase=open）。
- 真实 daemon 进程级重启（kill + 重启二进制）的端到端：集成测试用「同路径新 store + 重载」模拟，
  未起真实子进程。`load()` 路径与 resolve 兜底路径均已覆盖；进程级验证建议在 clients change
  或手动验收时补一次。

## Branch Handling

**Round 2**：`feature/20261228/needs-you-core-fix-delivery`（自 dev `e69ea5fc` 切出），处理方式见本节末尾 Round 2 记录。

### Round 1

用户选择本地合并到 `dev`（ff-merge，与 persistent-bang-shell / fix-compact-run-stuck-claim 惯例一致）。
GitHub 在本次会话中不可达（fetch 失败），未执行 pull/push；本地 `dev` 已是最后已知的 `origin/dev`（df9b8ad1）。
合并后在合并结果上复跑 `cargo test --all` 确认全绿，随后删除 feature 分支。

3 commits：
- 7d699c89 feat(daemon): persistent Needs you inbox for questions and permission approvals
- ca6b99f9 fix(daemon): satisfy clippy manual_is_multiple_of in needs-you prune tick
- c4c0b2e3 test(daemon): de-flake Notification hook tests under cargo test --all

### Round 2

用户选择本地 ff-merge 到 `dev`（与 Round 1 一致）。合并后在结果上复跑 `cargo test --all` → 2924/0。
feature 分支已删除。

3 commits：
- eb5762c7 fix(daemon): deliver late Needs you answers from the durable inbox, not the session queue
- 1d928e80 docs(needs-you-core): verification report Round 2 (D7 delivery revision)
- 915e24e1 chore(needs-you-core): round-2 build-complete → phase=verify
