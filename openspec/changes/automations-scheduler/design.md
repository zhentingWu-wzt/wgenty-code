# Design

## Context

见 proposal.md「Why」。与实现直接相关的现状：

- **session 创建与运行**：`POST /sessions`（`CreateSessionRequest { name, project_path }`）→ `POST /sessions/:id/run`（`RunRequest { message, plan_mode, queue }`，`queue` 默认 true，活跃 run 时排队）；`PUT /sessions/:id/worktree` 绑定 worktree；`PUT /sessions/:id/mode` 切权限模式；`Session.metadata: HashMap<String, Value>` 可放来源元数据。
- **worktree**：`POST /api/v1/worktrees`（`CreateWorktreeRequest { path, branch, project }`）。
- **RunRegistry**：一 session 一活跃 run；`background_continuation_scheduler` 是 daemon 内既有 tokio 任务的样板。
- **周期任务**：`ws_push` 心跳、`system.rs:584` 5s 清理、discovery 30s。daemon 有"唤醒检测"（`daemon-service-install` 引入）可挂 missed-run 检查。
- **依赖**：`chrono` 0.4 已有（含 serde）；无 cron 解析库、无 `chrono-tz`。
- **CLI**：`Commands::*` 枚举 + 每个子命令一个 `*_admin.rs` 走 HTTP API（`daemon_admin.rs` 模式）。
- **工具注册**：`tools/meta/*.rs` 实现 `Tool`，在 `ToolRegistry` 构造时注册。

## Goals / Non-Goals

**Goals:**
- 调度器正确性：时区、幂等（重启不重复）、precheck、grace、历史。
- 复用现有 session/run/worktree/mode 端点，不造第二套执行路径。
- 人与 agent 都能管理自动化，agent 创建的东西默认不启动。

**Non-Goals:**
- 事件/webhook 触发（`automation-event-triggers`）。
- project 级 automation 文件、跨主机。
- RRULE、`hourly/daily/weekdays` 预设的 CLI 语法糖（只接 5 字段 cron + tz；预设可在 CLI 层映射，本 change 做最常用的 3 个）。
- 并发上限与队列策略的高级配置。

## Decisions

### D1. cron 解析用 `cron` crate + `chrono-tz`

**选择**：新增依赖 `cron = "0.12"`、`chrono-tz = "0.9"`。`Schedule::parse(expr)` + `schedule.after(&tz.now())` 取下一次；时区用 `chrono_tz::Tz::from_str`。二进制增量需在 AGENTS.md 的 ≤500KB 约束内验证（`chrono-tz` 含 tz 数据约 ~几百 KB，release 构建后测量；超限则改为自实现 5 字段解析 + 固定 UTC offset 回退）。

**理由**：自实现 cron 的 DST/月末/闰年边角容易出错；`chrono-tz` 是 Rust 生态标准。先测量再决定是否回退。

**备选**：*自实现 5 字段解析 + 固定 offset*。轻量但 DST 不正确，spec 要求"跨夏令时仍按本地墙钟"。

### D2. 调度器是单 tokio 任务，分钟级 tick，状态机按 `(automation_id, due_at)` 去重

**选择**：`src/daemon/automations/scheduler.rs`：`spawn_scheduler(state)` → `loop { sleep_until(next_minute); tick(now).await }`。`tick`：加载 store → 对每个 enabled Cron 计算 `due_at = last_fired(automation).map(next_after).unwrap_or(first_due_in_window)`；若 `due_at <= now && due_at > now - grace` 且 `runs.jsonl` 中不存在 `(automation_id, due_at)` → 触发。去重键 `(automation_id, due_at)` 写入 run 记录，启动时加载最近 N 条构建 `HashSet`。`last_run_at` 不作为去重依据（手动 run 也会更新它）。

**理由**：以"计划时刻"而非"上次运行时刻"做幂等键，才能同时满足"重启不重复"与"错过补跑"。

### D3. run 执行经 daemon 内部函数调用，而非 HTTP 自调用

**选择**：`runner.rs` 的 `execute_run(state, automation, due_at, flags)` 直接调用与 handler 相同的内部函数（`session_admin::create_session_internal`、`run_loop::post_run` 的内部实现、`worktrees::create_worktree_internal`、`session_admin::set_mode_internal`），不经 HTTP。若现有 handler 没有可复用的 internal fn，抽出并让 handler 调用它（不改行为）。

**理由**：避免 daemon 向自己发 HTTP（token、端口、超时都是多余复杂度）；且 integration test 更容易。

### D4. 存储分两个文件：定义 `automations.json`，历史 `automations/runs.jsonl`

**选择**：定义整体重写（量小）；历史追加写 JSONL（量随时间增长），`GET runs` 读最近 200 条（倒序）；启动时只读最后 1000 行构建去重集合。

**理由**：定义需要原子替换与编辑；历史是 append-only 审计，与 `mailbox.jsonl` 惯例一致。

### D5. precheck 经 guardian 执行

**选择**：`precheck.cmd` 用与 `run_shell_command` 相同的 `ToolExecutor::execute_with_hooks_raw("run_shell_command", { command, workdir })`，workdir = 目标目录。这样 guardian、hooks（`daemon-turn-host-alignment` 之后）与 sandbox 都生效。超时用 `precheck.timeout_secs`（默认 60）包 `tokio::time::timeout`。

**理由**：不绕过安全层。

### D6. `automation_manage` 工具是 API 层的薄包装

**选择**：工具 `execute` 直接调用 store/scheduler 的内部函数（与 handler 同源），不依赖 `permission_mode == Propose` 时的自身审批（它是 `is_read_only() = false` 的工具，在 Propose 下会被 Ask——这是正确的：agent 要改自动化也需人批准）。

### D7. 失败判定订阅 session 终态

**选择**：`execute_run` 在 `post_run` 后 spawn 一个 watcher 订阅该 session 的事件流（`subscribe_session_events`），看到 `TurnDone` → `succeeded`、`TurnError` → `failed`、`TurnAborted`/cancel → `cancelled`；或 run 被 queue 时等待实际开始。watcher 超时（如 24h）标记 `failed` 并 `note: "watch timeout"`。

**理由**：复用既有事件流，不新增状态通道。

## Risks / Trade-offs

- [`chrono-tz` 体积] → 测量 release 二进制增量；超 500KB 则换 `chrono-tz` 的 `filter` feature 只编入用到的时区不可行（用户可配任意 tz）——回退方案是自实现 + 接受 DST 偏差，并在 spec 中放宽。
- [调度器与手动 run 共享 RunRegistry，Reuse 策略下排队累积] → `queue: true` 既有 FIFO；文档说明；后续可加"跳过若上一次未结束"策略（不在本 change）。
- [prompt 注入补跑说明改变 agent 看到的首条消息] → 只在 `rerun` 时加一行，且有 spec 约束格式。
- [agent 创建自动化的 prompt 质量差导致高成本运行] → 默认 disabled + 面板显示创建者（`created_by: user|agent`）。
- [precheck 命令被滥用] → 经 guardian + 用户/AI 审批；`--allow-yolo` 不影响 precheck 的 guardian 路径。
- [tick 的 `sleep_until(next_minute)` 在睡眠期间不推进] → 唤醒后第一次 tick 会同时看到多个 due；grace 内的只补跑最近一个（spec：同一到期时刻只一个 run；多个到期时刻在 grace 内时**只补跑最近一次**，更早的忽略——在 spec 的"错过补跑"场景中隐含，tasks 中补测试）。

## Migration Plan

- 无迁移；文件不存在时为空。
- 回滚：删除 `automations.json` 与 `automations/` 目录；调度器任务随版本移除。

## Open Questions

- 无。
