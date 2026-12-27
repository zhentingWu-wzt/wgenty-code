# Proposal

## Why

Orca 式 bot 的核心是"**能被定时唤醒**"。目前 wgenty-code 没有任何 cron/调度能力：daemon 的周期任务只有 30s 清理与 discovery 心跳，`AutoDream` 仅在启动时跑一次，`AutonomousWorker` 只 claim+notify 不跑 loop。要让 bot 在"每个工作日 9 点"或"每 4 小时"无人值守地执行一个 prompt，需要一个持久化的 Automation 模型、一个 daemon 内的调度器、运行历史与 CLI/Web 管理入口。参考 `docs/design/2026-12-27-orca-bots-reference.md` §2.1 与 Phase B.1–B.4。本 change 是 `automation-event-triggers` 的前置。

## What Changes

- **Automation 模型**：`{ id, name, when: Cron { expr, tz } | Now, prompt, target: Repo { project, worktree: bool } | Workspace { path } | Session { id }, session_policy: Fresh | Reuse, report_to: Session | NeedsYou | Both, permission_mode: Propose | Normal | Yolo(explicit), enabled, precheck: Option<{ cmd, timeout_secs }>, missed_run_grace_minutes, last_run_at, created_at, updated_at }`，持久化于 `~/.wgenty-code/automations.json`（全局；project 级后续）。
- **调度器**：daemon 内 tokio 任务，每分钟 tick；对每个 enabled 的 Cron automation 计算"下一次触发"（IANA 时区）；触发时依次：precheck（非 0/超时 → `skipped_precheck`）→ 准备目标（`Repo+worktree` 则 `POST /worktrees` 建新分支 worktree；失败回退主工作区并标记 `worktree_fallback`）→ 创建（Fresh）或复用（Reuse）session 并绑定目标 → 设置 session 模式为 `permission_mode`（`Yolo` 仅当显式配置）→ `POST /sessions/:id/run`。**创建默认 disabled**。
- **Missed-run grace**：daemon 启动或唤醒后，若某 automation 的 `last_due_at` 落在 `now - grace` 内且未被记录为运行，补跑一次并标记 `missed_catchup`。
- **Run history**：`~/.wgenty-code/automations/runs.jsonl`（追加写）每个 run 记 `{ run_id, automation_id, scheduled_for, started_at, finished_at, status: running|succeeded|failed|skipped_precheck|cancelled, session_id, worktree_path?, note }`；`last_run_at` 回写 automation。
- **入口**：CLI `wgenty-code automation list|show|create|edit|run|pause|resume|remove|runs`（走 daemon HTTP API）；daemon API `GET/POST /api/v1/automations`、`GET/PATCH/DELETE /api/v1/automations/:id`、`POST /api/v1/automations/:id/run`、`POST /api/v1/automations/:id/pause|resume`、`GET /api/v1/automations/:id/runs`；Web 面板（列表、开关、运行历史、"Run now"）。
- **bot 可在聊天中创建自动化**：新增工具 `automation_manage`（create/list/pause/resume/remove/runs），让 agent 能替用户设置自动化（对应 Orca "ask the bot in chat"）；创建默认 `enabled: false`，需人在面板或 CLI 开启。
- **无人值守权限**：automation 的 `permission_mode` 默认 `Propose`（依赖 `unattended-permission-profile`）；`Yolo` 需 `--allow-yolo` 显式标志且 API 侧校验。
- **Run now 绕过 precheck**；失败 run 可 **Rerun**（保留原 `scheduled_for` 并在 prompt 前注入"本次为补跑，原计划时间 X"）。
- **不变**：手动 session 的行为；`AutoDream`（Memory upkeep 周期化属后续 change，但可后续作为内置 automation 接入本调度器）。

## Capabilities

### New Capabilities

- `automation-scheduler`: 持久化的 Automation 定义、cron 调度、precheck、missed-run grace、运行历史、CLI/API/Web 管理入口、agent 可用的 `automation_manage` 工具；自动化 run 默认使用 Propose 权限与独立 worktree。

### Modified Capabilities

- `daemon-event-stream`: 全局事件新增 `AutomationChanged`（定义变更）与 `AutomationRunChanged`（run 状态变更）。
- `daemon-session-orchestration`: 「向后兼容」补充——调度器创建的 session 与手动 session 走同一 run/events 路径，仅多一个 `origin: automation` 元数据字段；现有端点语义不变。

## Impact

- **后端**：新增 `src/daemon/automations/{mod,model,store,scheduler,runner,handlers}.rs`；`src/daemon/routes.rs` 注册路由；`src/daemon/global_events.rs` 新增事件；`src/tools/meta/automation_manage.rs` 新工具（`is_read_only() = false`）；`src/cli/automation_admin.rs` + `args.rs` 新增 `Commands::Automation`。
- **依赖**：cron 表达式解析需要新 crate（候选 `cron` 0.12 + `chrono-tz`，或自实现 5 字段解析）。见 design D1。
- **数据**：`automations.json`（0600）、`automations/runs.jsonl`（0600）。
- **前端**：`web/src/features/automations/`（列表、编辑表单、运行历史）、`api/client.ts` 新端点与类型。
- **安全**：`prompt` 来自用户或 agent，调度器只把它作为 `RunRequest.message`，不做命令拼接；precheck 命令以 daemon 用户身份在目标目录执行，经 guardian（与 `run_shell_command` 同策略）；`Yolo` 显式校验。
- **风险**：调度器与手动 run 共享 `RunRegistry`（一 session 一活跃 run）；Reuse 策略下若上一 run 未结束，新触发排队（`queue: true`）而非 409。
