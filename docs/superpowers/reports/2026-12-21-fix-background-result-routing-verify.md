# Verification Report — fix-background-result-routing

- 日期：2026-12-21
- Change：`openspec/changes/fix-background-result-routing/`
- 验证模式：full（13 tasks / 2 delta capabilities / 33 changed files）
- 分支：`dev`（change 提交已合入并追加在 `dev` 上）

## Summary

| 维度 | 状态 |
|---|---|
| Completeness | 13/13 tasks `[x]`；2 个 delta spec 的 3+1 requirements 全部实现 |
| Correctness | 所有 scenario 均有实现与测试映射；全量回归通过 |
| Coherence | 存在 1 处 design doc 漂移（见下方，待用户裁决） |
| 分支处理 | 待用户决策（`finishing-a-development-branch` 阻塞点） |

## 1. Completeness

- tasks.md：13/13 `[x]`，0 未完成。
- delta specs：
  - `background-result-agent-routing`：3 个 Requirement / 6 个 Scenario
  - `subagent-result-delivery`：1 个 Requirement / 1 个 Scenario
- 实现文件（对照干净重放评审包 15 commits / 23 files）：
  - `src/tools/execution/background.rs`（`agent_id`、`initiating_agent_id`、`AgentTaskHandle`、`cancel_agent_tasks`、`kill_process_group`）
  - `src/teams/agent_background_results.rs`（新增 trait）
  - `src/teams/subagent_loop.rs`（`SubagentInbox`、`cleanup_agent_background`、17 参 `run_subagent_loop_with_permissions`）
  - `src/daemon/state.rs`（`BackgroundResultInbox` agent 分区、`ResultRoute`、`DaemonAgentBackgroundResults`）
  - `src/daemon/run_loop.rs`、`src/sandbox/mod.rs`、`src/sandbox/backends/*`、`src/tools/meta/{task,run_script}.rs`、`src/tools/meta/rlm/pipeline.rs`、`src/tui/app/{turn,event_key}.rs` 及 tests/web。

## 2. Correctness

- `openspec validate fix-background-result-routing --strict` → valid。
- 全量验证（本轮实际执行）：
  - `cargo build` → Finished（通过）
  - `cargo test --lib` → 2301 passed, 0 failed, 1 ignored
  - `cargo test --tests`（含 integration）→ 2301 passed + 223 passed, 0 failed
  - `cargo clippy --all-targets -- -D warnings` → 零 warning
  - `cargo fmt -- --check` → exit 0（注：`src/tools/execution/run_test.rs` 的既有 fmt 漂移为本仓库 baseline 问题，与本次 change 无关，已确认该文件未被本 change 任何提交触碰）
- Scenario → 测试映射（节选，详见 `.superpowers/sdd/2026-12-18-fix-background-result-routing/final-review.md`）：
  - subagent 发起 → `subagent_context_result_carries_initiating_agent_id`
  - root 发起 → `root_context_result_has_no_agent_id`、`root_owned_result_omits_agent_id_on_the_wire`、`legacy_serialized_result_without_agent_id_is_root_owned`
  - 不注入主 agent / 不发 ResultReady → `agent_result_does_not_send_result_ready_to_background_scheduler`
  - 精确路由 → `agent_partitions_are_isolated_by_session_and_agent`、`subagent_inbox_returns_mailbox_messages_before_background_results`
  - 取消无泄漏 → `cancel_agent_tasks_aborts_only_that_agents_tasks`、`cancel_agent_tasks_never_touches_root_tasks`、`exit_cleanup_cancels_then_discards_agent_background_state`

## 3. Coherence

**CRITICAL**：无
**WARNING**：1 处 design doc 漂移

- **Design Doc / openspec design.md 未记录 Task 3 人类裁决的「进程组级终止」扩展**
  - 证据：`openspec/changes/fix-background-result-routing/design.md:33`（D4）写「kill 该 agent 名下仍运行的 background 任务（复用已有 `kill_session`/terminate 逻辑）」；
    `docs/superpowers/specs/2026-12-18-fix-background-result-routing-design.md` §4 只写 `cancel_agent_tasks` 调 `abort.abort()`。
  - 实际实现（plan 第 1106 行起有记录，Task 3 人类裁决）：Unix 上用 `process_group(0)` 独立进程组 + `kill_process_group(pgid)` 发 `kill(-pgid, SIGKILL)` 杀整棵进程树，并新增 `SandboxManager::execute_with_pid` 及 4 个 sandbox backend 的进程组设置。
  - 影响：delta spec 描述的行为（「终止其 background 任务」「不泄漏」）未被违反——实现比 design 记录更强；但 design doc 未记录该扩展，属 Build 期范围扩展未回写。
  - 需用户按 verify skill 的 Spec 漂移处理方式选择（见下表）。

## 4. 用户决策与处理结果

### 决策点 A：Spec/Design Doc 漂移处理

- 用户选择 **A**：在 `docs/superpowers/specs/2026-12-18-fix-background-result-routing-design.md` 追加「Implementation Divergence」节记录进程组级终止扩展，并同步补 `openspec/changes/fix-background-result-routing/design.md` D4。
- 已执行：两处文档已更新；已重新生成 design handoff（`handoff_hash=f950f0e4049dd3c0efa408c800efaba5794669928cabc38dd4d8d04cfee289ce`）。

### 决策点 B：分支处理

- 用户选择：提交然后合并到 dev，推送 dev。
- 处理：本次 verify 产物提交到 `dev` 后，推送 `dev` 到 `origin/dev`。
