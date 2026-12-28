# Verification Report — needs-you-core

- Date: 2026-12-28
- Mode: full（scale 评估：12 tasks / 4 delta capabilities / 19 files，三项均超阈值）
- Base: df9b8ad1 (dev) → HEAD c4c0b2e3
- Branch: feature/20261228/needs-you-core

## Process Note

Build 阶段在主会话直接完成（`build_mode: direct`，`direct_override: true`），未经
`/comet-build` 入口，分支在实现完成后才从 `dev` 切出。用户知情并选择「切分支 + 补状态
→ /comet-verify」。实现未重做。

## Summary

| Dimension | Status |
|---|---|
| Completeness | 12/12 tasks checked；4 delta-spec capability 全部有实现 |
| Correctness | 8/8 本 change 相关 Requirement 有实现；新增 Scenario 全部映射到测试 |
| Coherence | 遵循 Design Doc 全部 6 项 Decision（1 项文档措辞不一致，见下） |

## Fresh Verification Evidence（verify 阶段复跑）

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

## Design Adherence（design.md D1–D6）

| Decision | Status |
|---|---|
| D1 单文件 JSON `~/.wgenty-code/needs-you.json`，整体重写 | ✅ `NeedsYouStore::write_atomic`，走 `app_state.paths.config_dir`（测试 hermetic） |
| D2 `Arc<dyn NeedsYouSink>` trait 注入，`teams` 不依赖 `daemon` | ✅ `src/teams/needs_you_sink.rs`；`permission_bridge.rs` 无 `crate::daemon` 引用 |
| D3 重启恢复 = pending 可见 + resolve 兜底，不重建 waiter | ✅ `handlers/permissions.rs` `Unknown → get_pending → mark_resolved → enqueue_message` |
| D4 清理挂既有 30s 任务 | ✅ 每 20 tick（10 分钟）`prune_default` |
| D5 payload 可反序列化回原结构 | ✅ `question_entry_keeps_full_payload_and_truncates_summary` 做了 `QuestionPayload` 往返 |
| D6 `command` 截断 200 | ✅ `COMMAND_SUMMARY_MAX_CHARS`，`permission_entry` |

## Scenario → Test Mapping（本 change 新增/修改的 Scenario）

| Scenario | Test |
|---|---|
| 提问阻塞时写入收件箱 | `interaction_bridge::tests::sink_receives_pending_once_and_resolved_once` |
| 权限审批阻塞时写入收件箱 | `permission_bridge::tests::sink_receives_pending_once_and_resolved_once`、`permission_entry_truncates_command_and_keeps_summary` |
| 重启后仍能看到待答问题 | `needs_you::tests::upsert_creates_file_with_0600_and_load_reads_back`、`needs_you::question_survives_restart_and_late_answer_is_queued` |
| 重启后补答被接受 | `needs_you::question_survives_restart_and_late_answer_is_queued`（200 / resolved / 队列 / 磁盘） |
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

用户选择本地合并到 `dev`（ff-merge，与 persistent-bang-shell / fix-compact-run-stuck-claim 惯例一致）。
GitHub 在本次会话中不可达（fetch 失败），未执行 pull/push；本地 `dev` 已是最后已知的 `origin/dev`（df9b8ad1）。
合并后在合并结果上复跑 `cargo test --all` 确认全绿，随后删除 feature 分支。

3 commits：
- 7d699c89 feat(daemon): persistent Needs you inbox for questions and permission approvals
- ca6b99f9 fix(daemon): satisfy clippy manual_is_multiple_of in needs-you prune tick
- c4c0b2e3 test(daemon): de-flake Notification hook tests under cargo test --all
