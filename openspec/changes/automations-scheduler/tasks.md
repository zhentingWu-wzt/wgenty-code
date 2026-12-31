# Tasks

## 1. 模型、存储与 cron 解析

- [x] 1.1 新增依赖 `cron`、`chrono-tz`（`Cargo.toml`）；`cargo build --release` 后对比二进制大小增量（AGENTS.md 约束 ≤500KB），结果记录在 PR 描述；超限则回到 design D1 的回退方案并更新 design。验证：`cargo build --release` 成功；`ls -lh target/release/wgenty_code` 前后对比有记录。（实测 delta = 2,645,664 bytes（不含 gitignored `web/dist`）/ 8,111,520 bytes（含）；用户已明确接受该超限，见 6.2 与 `.git/sdd/task-14-report.md`。）
- [x] 1.2 `src/daemon/automations/model.rs`：`Automation`、`When::{Cron{expr,tz}, Now}`、`Target::{Repo{project, worktree}, Workspace{path}, Session{id}}`、`SessionPolicy::{Fresh,Reuse}`、`ReportTo`、`PermissionModeSetting`、`Precheck`、`RunRecord`、`RunStatus`、`RunFlags`（serde，`rename_all = snake_case`）；`validate_when()` 用 `cron::Schedule::parse` + `chrono_tz::Tz::from_str`。验证：单测——合法/非法 cron、非法 tz、`next_due` 在 `Asia/Shanghai` 跨 DST 的正确性（用一个有 DST 的 tz 如 `America/New_York` 测 09:00 墙钟不变）。
- [x] 1.3 `src/daemon/automations/store.rs`：`AutomationStore`（`automations.json`，0600，原子写；`list/get/insert/update/remove`、`set_enabled`、`set_last_run`）与 `RunLog`（`automations/runs.jsonl` 追加写；`append`、`recent(limit)`、`dedup_set(load_last=1000) -> HashSet<(id, due_at)>`）。验证：单测——insert 后文件权限 0600 且能 load 回；`recent(200)` 截断；`dedup_set` 包含最后 N 条的键。

## 2. Runner

- [x] 2.1 抽出 internal 函数（若不存在）：`create_session_internal(state, name, project_path, metadata) -> Session`、`create_worktree_internal(state, req) -> Worktree`、`bind_worktree_internal(state, session_id, path)`、`set_session_mode_internal(state, session_id, mode)`；对应 handler 改为调用它们（行为不变）。验证：现有 daemon handler 测试全部通过。
- [x] 2.2 `src/daemon/automations/runner.rs`：`async fn execute_run(state, automation, due_at, flags, bypass_precheck: bool) -> RunRecord`：① precheck（经 `ToolExecutor::execute_with_hooks_raw("run_shell_command", {command, timeout?}, workdir=target_dir)`，`tokio::time::timeout(timeout_secs)`；非 0/超时 → `skipped_precheck`）；② 目标准备（`Repo+worktree` → `create_worktree_internal(path=<project>/.wgenty-worktrees/<automation_id>/<run_id>, branch="automation/<id>/<run_id>", project)`，失败 → 回退主工作区 + `worktree_fallback`）；③ session（Fresh → `create_session_internal` 带 `metadata { origin: "automation", automation_id, run_id, scheduled_for }`；Reuse → 读 `last_session_id` 或新建）；`Workspace/Session` 目标绑定相应路径/session；④ `set_session_mode_internal(permission_mode)`；⑤ `bind_worktree_internal`（有 worktree 时）；⑥ prompt（`rerun` 时前置补跑说明）；⑦ 调用 `post_run` 内部实现（`queue: true`）；⑧ 追加 `RunRecord { status: running }` 并 `set_last_run`/`set_last_session`。验证：集成测试——`Now` + `Workspace` 目标 + 假 LLM：run 记录 running → session 收到消息；`precheck` 退出 1 → `skipped_precheck` 且无 session 创建；非 git 目录 + `worktree: true` → `worktree_fallback` 且 run 继续。
- [x] 2.3 run 终态 watcher：订阅 session 事件（`subscribe_session_events`），`TurnDone → succeeded`、`TurnError → failed`（`note` 含 `kind` 若为 `sleep_interrupted`）、cancel/`TurnAborted → cancelled`；24h 超时 → `failed` + `note: "watch timeout"`；更新 `runs.jsonl` 中该记录（按 `run_id` 替换最后一条同 id 记录或追加终态记录——取追加终态记录，`recent` 读取时按 `run_id` 取最新）。验证：集成测试——假 LLM 正常结束 → `succeeded`；注入错误 → `failed`；`POST /cancel` → `cancelled`。

## 3. 调度器

- [x] 3.1 `src/daemon/automations/scheduler.rs`：`spawn_scheduler(state)`：`loop { sleep_until(next_minute_boundary); tick().await }`；`tick`：加载 store 与 `dedup_set`；对每个 enabled Cron 计算 `due_at`（从 `max(last_fired, now - grace)` 起的下一个 `<= now` 的 due）；若 `due_at` 不在 dedup 集合 → 若 `now - due_at <= grace` → `execute_run(flags = if now - due_at > 90s { missed_catchup } else { [] })`，否则记录 `skipped_stale`（新增状态，仅历史不通知）；grace 内多个 due 只取最近一个。`Now` 类型在创建时由 handler 直接调用 `execute_run`，调度器忽略。验证：单测（`tokio::time::pause` 推进）——`*/2` 表达式在 6 分钟内触发 3 次；重启（重建 scheduler 并用同一 store）不重复；grace=120、睡眠 90 分钟后补跑一次且 `missed_catchup`；睡眠 20 小时不补跑。
- [x] 3.2 daemon 启动时 `spawn_scheduler`；若 `daemon-service-install` 的唤醒检测存在，唤醒事件触发一次立即 `tick`。验证：集成——daemon 启动后 scheduler 任务存在（日志/状态端点）。

## 4. API、CLI、工具

- [x] 4.1 `src/daemon/automations/handlers.rs` + `routes.rs`：`GET/POST /api/v1/automations`、`GET/PATCH/DELETE /:id`、`POST /:id/run`（`bypass_precheck=true`，flags `manual`）、`POST /:id/pause|resume`、`GET /:id/runs?limit=`、`POST /runs/:run_id/rerun`；创建时 `permission_mode: yolo` 需 `allow_yolo: true` 否则 400；PATCH 不允许改 `runs`。每次变更发 `AutomationChanged`/`AutomationRunChanged`（`global_events.rs` 新增两种 kind）。验证：`daemon/handlers/tests.rs` 新增——CRUD 往返、yolo 无标志 400、pause 后 `enabled == false`、未鉴权 401、事件广播。
- [x] 4.2 `src/tools/meta/automation_manage.rs`：`Tool` 实现，`input_schema { op: create|list|show|pause|resume|remove|run|runs, ... }`，`is_read_only() == false`，`execute` 调用 store/scheduler 内部函数；create 强制 `enabled: false`、`created_by: "agent"`，返回文本提示需人工开启；在 `ToolRegistry` 注册。验证：工具单测——create 返回 `enabled: false` 与提示；list 格式；Propose session 下该工具调用进入 Ask（依赖 `unattended-permission-profile`，否则标记跳过并说明）。
- [x] 4.3 `src/cli/automation_admin.rs` + `args.rs` `Commands::Automation { action }`：`list|show|create|edit|run|pause|resume|remove|runs`，`create` 参数 `--name --cron|--every <hourly|daily|weekdays> --tz --prompt --project --worktree/--no-worktree --session-policy fresh|reuse --permission-mode propose|normal|yolo --allow-yolo --precheck --precheck-timeout --grace`；走 HTTP API（复用 `daemon_admin` 的 token/base_url 读取）。验证：`cargo check`；`wgenty-code automation list` 对运行中的 daemon 返回 JSON 表。

## 5. Web 面板

- [x] 5.1 `web/src/api/types.ts` + `client.ts`：`Automation`、`RunRecord` 类型与全部端点；`web/src/features/automations/AutomationsPanel.tsx`：列表（名称、cron/tz 摘要、enabled 开关、last_run、target）、创建/编辑表单、Run now、历史抽屉（状态、时间、session 链接、flags）；订阅 `AutomationChanged`/`AutomationRunChanged` 刷新。验证：vitest——渲染列表、切换开关调用 resume/pause、Run now 调用 run、收到 RunChanged 后历史更新。

## 6. 集成验证

- [x] 6.1 端到端：`automation create`（`--every weekdays --tz Asia/Shanghai --prompt "..."`）→ `resume` → `tokio::time::pause` 或把 cron 改为 `* * * * *` 等待 → run 产生、worktree 创建、session 以 Propose 运行、历史记录 `succeeded`；`pause` 后不再触发。验证：脚本输出每步断言。
- [x] 6.2 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code automations` 全绿；`cargo test --all` 全绿；`cd web && npm test` 全绿；release 二进制增量在约束内。验证：命令零 error。（实测：delta = 2,645,664 bytes（不含 gitignored 本地 `web/dist` 构建产物）/ 8,111,520 bytes（含）；用户已明确接受该超限继续收尾，原始数字与根因保留在 `.git/sdd/task-14-report.md`。）
- [x] 6.3 `openspec validate automations-scheduler --strict` 通过；`docs/API.md` 新增 automations 端点；`QUICKSTART.md` 或新 `docs/AUTOMATIONS.md` 写 CLI 用法与"默认关闭/Propose/独立 worktree"三条安全默认；`CHANGELOG.md` 新增 `feat(daemon): automation scheduler with cron, precheck, missed-run grace and run history`。
