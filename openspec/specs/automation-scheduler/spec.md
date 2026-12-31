# automation-scheduler Specification

## Purpose
持久化的自动化定义与 cron 调度：按计划或手动触发一个 prompt 在目标工作区无人值守运行，带 precheck、错过补跑、运行历史与管理入口。

## Requirements

### Requirement: Automation definitions are persisted

系统 SHALL 以 `Automation` 记录持久化自动化定义（`id / name / when / prompt / target / session_policy / report_to / permission_mode / enabled / precheck / missed_run_grace_minutes / last_run_at / created_at / updated_at`），存储于用户数据目录单文件，权限 0600，原子写入。`when` 支持 `Cron { expr (5 字段), tz (IANA) }` 与 `Now`（立即触发一次后不重复）。新建的 Automation SHALL 默认 `enabled: false`。

#### Scenario: 创建默认关闭

- **WHEN** 用户或 agent 创建一条 Cron automation 未指定 `enabled`
- **THEN** 保存的记录 `enabled == false`
- **AND** 调度器不会在到达 cron 时间时触发它

#### Scenario: 时区解析

- **WHEN** automation 的 `when` 为 `Cron { expr: "0 9 * * 1-5", tz: "Asia/Shanghai" }`
- **THEN** 下一次触发时间按 `Asia/Shanghai` 的 09:00 计算
- **AND** 跨夏令时切换时仍按本地墙钟 09:00

#### Scenario: 非法 cron 被拒绝

- **WHEN** 创建时 `expr` 不是合法 5 字段表达式或 `tz` 不是合法 IANA 名称
- **THEN** 创建请求返回 400 并指出字段
- **AND** 不写入文件

#### Scenario: Now 创建即触发一次

- **WHEN** 创建一条 `when: { kind: "now" }` 的 automation
- **THEN** 创建成功后立即产生一条 run（`scheduled_for` 为创建时刻，无 `manual` flag）
- **AND** 周期 tick 不会再次触发该 automation

### Requirement: Scheduler fires enabled automations on time

daemon SHALL 运行一个每分钟 tick 的调度任务；对每条 `enabled` 的 Cron automation，当当前 tick 覆盖其到期时刻时 SHALL 创建一个 run 并执行。同一 automation 的同一到期时刻 SHALL 只产生一个 run（幂等，daemon 重启后不重复）。

#### Scenario: 到点触发

- **WHEN** automation 为 `*/2 * * * *` 且 enabled，调度器连续 tick
- **THEN** 每个偶数分钟产生一个 run

#### Scenario: 重启不重复触发

- **WHEN** 某到期时刻已产生 run 后 daemon 重启
- **THEN** 同一到期时刻 SHALL NOT 产生第二个 run

### Requirement: Run preparation follows the target

每个 run SHALL 按其 `target` 准备执行环境：`Repo { project, worktree: true }` 时为该项目创建新分支 worktree 并把 session 绑定到该 worktree；worktree 创建失败时 SHALL 回退到该项目主工作区并在 run 记录标记 `worktree_fallback`。`Workspace { path }` 时直接使用该路径。`Session { id }` 时复用指定 session。`session_policy == Fresh` 时每次运行新建 session；`Reuse` 时复用该 automation 上一次的 session。

#### Scenario: 默认新 worktree

- **WHEN** run 的 target 为 `Repo { worktree: true }`
- **THEN** 系统创建分支 `automation/<id>/<run_id>` 的 worktree
- **AND** 该 run 的 session 绑定到该 worktree

#### Scenario: worktree 失败回退

- **WHEN** 目标项目不是 git 仓库导致 worktree 创建失败
- **THEN** run 在主工作区执行
- **AND** run 记录含 `worktree_fallback`

#### Scenario: 复用 session

- **WHEN** automation 为 `Reuse` 且已有上一次运行的 session
- **THEN** 本次 run 使用同一 session
- **AND** 若该 session 仍有活跃 run，本次消息排队而非 409

### Requirement: Unattended runs default to Propose

automation 的 `permission_mode` SHALL 默认为 `propose`；每个 run 的 session SHALL 以该模式启动。`yolo` SHALL 仅在创建/编辑时显式指定且经 API 侧确认标志才被接受；`normal` 可选。

#### Scenario: 默认 Propose

- **WHEN** 创建 automation 未指定 `permission_mode`
- **THEN** 记录为 `propose`
- **AND** 其 run 的 session 中非只读工具调用进入审批

#### Scenario: Yolo 需显式确认

- **WHEN** 创建请求 `permission_mode: "yolo"` 但未带 `allow_yolo: true`
- **THEN** 返回 400
- **AND** 不写入记录

### Requirement: Precheck and missed-run grace

若配置了 `precheck`，调度器在创建 run 前 SHALL 在目标目录执行该命令；非 0 退出或超时 SHALL 产生 `skipped_precheck` 记录且不运行 prompt。`Run now` 与 `Rerun` SHALL 绕过 precheck。daemon 启动或检测到唤醒后，对每条 enabled automation，若存在落在 `now - missed_run_grace_minutes` 内且尚无 run 的到期时刻，SHALL 补跑一次并标记 `missed_catchup`。

#### Scenario: precheck 非零跳过

- **WHEN** `precheck.cmd` 退出码为 1
- **THEN** run 记录 `status == "skipped_precheck"`
- **AND** 不创建 session、不发送 prompt

#### Scenario: 错过补跑

- **WHEN** automation 为每日 09:00、grace 为 120 分钟，机器从 08:50 睡到 10:30
- **THEN** 唤醒后调度器补跑一次
- **AND** run 记录标记 `missed_catchup`

#### Scenario: 超出 grace 不补跑

- **WHEN** 同上但机器睡到次日
- **THEN** 不补跑，仅按下一次到期触发

### Requirement: Run history is recorded

每个 run SHALL 产生一条记录 `{ run_id, automation_id, scheduled_for, started_at, finished_at, status, session_id, worktree_path?, flags: [worktree_fallback|missed_catchup|manual|rerun], note }`，追加写入运行历史文件；`status` 为 `running|succeeded|failed|skipped_precheck|cancelled`。run 的成败 SHALL 由 session 的终态事件决定（`TurnDone` → succeeded，`TurnError`/cancel → failed/cancelled）。

#### Scenario: 成功运行记录

- **WHEN** 一个 run 的 session 正常结束
- **THEN** 历史新增一条 `status == "succeeded"` 且含 `session_id` 的记录

#### Scenario: 列出运行历史

- **WHEN** 客户端请求某 automation 的 runs
- **THEN** 返回按 `scheduled_for` 降序的记录列表

### Requirement: Management entry points

系统 SHALL 提供 CLI `automation list|show|create|edit|run|pause|resume|remove|runs`、受保护的 daemon API（列表/创建/读取/编辑/删除/立即运行/暂停/恢复/运行历史）与 Web 面板（列表、启用开关、编辑、Run now、历史）。agent SHALL 可通过 `automation_manage` 工具执行相同操作（创建默认 disabled）。

#### Scenario: CLI 创建与开启

- **WHEN** 用户执行 `automation create --name standup --cron "0 9 * * 1-5" --tz Asia/Shanghai --prompt "..."` 后执行 `automation resume standup`
- **THEN** `automation list` 显示该条 `enabled == true`

#### Scenario: agent 创建的自动化默认关闭

- **WHEN** agent 调用 `automation_manage { op: create, ... }`
- **THEN** 创建的记录 `enabled == false`
- **AND** 工具返回中提示需人工开启

#### Scenario: Run now 绕过 precheck

- **WHEN** 用户对配置了 precheck 的 automation 执行 `run`
- **THEN** 立即产生一个 `flags` 含 `manual` 的 run
- **AND** precheck 不执行

### Requirement: Rerun keeps the original schedule

对失败 run 执行 Rerun SHALL 产生新 run，保留原 `scheduled_for`，`flags` 含 `rerun`，并在 prompt 前注入一行说明"本次为补跑，原计划时间为 <scheduled_for>"，使 agent 对"昨天/上周"等相对时间有正确锚点。

#### Scenario: Rerun 注入说明

- **WHEN** 对 3 天前失败的 run 执行 Rerun
- **THEN** 新 run 的 prompt 以补跑说明开头
- **AND** 新 run 的 `scheduled_for` 等于原 run

#### Scenario: Needs You 自动化结果通知

- **WHEN** `report_to` 为 `needs_you` 或 `both` 的 automation 到达终态
- **THEN** Needs You 收件箱新增一条 `kind == "automation_result"` 的已完成结果通知，携带 automation id、run id、状态及 session id
- **AND** 该通知不伪装成等待回答的问题或权限审批，也不替代 session 运行历史
