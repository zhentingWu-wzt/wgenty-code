---
comet_change: automations-scheduler
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-31-automations-scheduler
status: final
---

# Automations Scheduler 技术设计

## 目标与边界

在 daemon 内提供持久化的 cron 自动化：在指定项目、工作目录或既有 session 中，按计划提交一个 prompt，经既有 session/run/worktree/permission 路径执行，并记录可追溯的运行历史。CLI、受保护的 HTTP API、Web 面板和 `automation_manage` 工具共享同一套管理逻辑。

本 change 不实现事件或 webhook 触发、跨主机调度、项目级定义文件、RRULE 或高级并发配置。`hourly`、`daily`、`weekdays` 仅是 CLI 对五字段 cron 的语法糖。

## 架构与数据流

新增 `src/daemon/automations/{mod,model,store,scheduler,runner,handlers}.rs`，各自只承担一种职责：

- `model.rs`：Automation、目标、权限、运行记录及 cron/时区校验。
- `store.rs`：定义与运行历史的持久化、并发写入及重启去重数据。
- `scheduler.rs`：分钟级 tick、到期计算、grace 补跑和幂等。
- `runner.rs`：precheck、执行目标准备、session 创建/复用、提交 run、终态观察。
- `handlers.rs`：REST 管理及全局变更事件。

调度数据流为：读取 enabled 定义 → 计算本地时区中最近一个到期时刻 → 以 `(automation_id, due_at)` 去重 → 执行 precheck → 准备目标目录 → 创建或复用 session → 设置权限模式 → 调用既有 `post_run` → 订阅该 session 的终态事件并追加运行结果。

Agent 创建的自动化强制 `enabled=false`、`created_by="agent"`；人工在 CLI/API/Web 显式开启后才调度。立即运行与 Rerun 均绕过 precheck；Rerun 保留原 `scheduled_for` 并在 prompt 首行加入原计划时间。

## 数据模型

`Automation` 持久化以下字段：`id`、`name`、`when`、`prompt`、`target`、`session_policy`、`report_to`、`permission_mode`、`enabled`、`precheck`、`missed_run_grace_minutes`、`last_run_at`、`created_at`、`updated_at`、`created_by`、`last_session_id`。后两个字段分别用于来源展示和 `Reuse` 策略；它们不改变 spec 中的既有管理语义。

- `When`：`Cron { expr, tz }` 或 `Now`。cron 使用五字段表达式，时区使用 IANA 名称。
- `Target`：`Repo { project, worktree }`、`Workspace { path }` 或 `Session { id }`。
- `SessionPolicy`：`Fresh` 每次新建 session；`Reuse` 优先复用该 automation 上次的 session。
- `ReportTo`：`Session`、`NeedsYou` 或 `Both`。运行始终产生 session 历史；Needs You 仅作为可选结果通知，不替代运行记录。复用 `NeedsYouStore` 的持久化与广播，新增 `NeedsYouKind::AutomationResult`，终态以 resolved 结果条目保存，携带 automation id、run id、状态及 session id，不进入待回答问题/权限审批计数。
- `PermissionModeSetting`：默认 `propose`，可选 `normal`、`yolo`。创建或编辑为 yolo 时 API 必须同时收到 `allow_yolo=true`。
- `Precheck`：`cmd` 与默认 60 秒的 `timeout_secs`。
- `RunRecord`：`run_id`、`automation_id`、`scheduled_for`、`started_at`、`finished_at`、`status`、`session_id`、`worktree_path`、`flags`、`note`。
- `RunStatus`：`running`、`succeeded`、`failed`、`skipped_precheck`、`cancelled`。调度器内部可记录超窗跳过审计，但它不创建 session，也不进入面向用户的 run 状态集合。
- `RunFlags`：`worktree_fallback`、`missed_catchup`、`manual`、`rerun`，serde 使用 snake_case。

定义和运行记录中的时间使用带时区的 RFC 3339 时间戳；调度去重在内存与持久化读取中使用同一 UTC 时刻表示，避免本地时间偏移导致键不一致。

## cron 与调度正确性

采用 `cron = "0.12"` 与 `chrono-tz = "0.9"`。crate 的秒字段固定在 `0`，用户仍只输入五字段表达式；通过 `Schedule` 在 `chrono_tz::Tz` 下迭代到期时刻，确保 DST 切换后仍按本地墙钟触发。创建和编辑先校验表达式与 IANA 时区，非法输入返回 400，且不修改文件。

daemon 启动后立即执行一次 tick，随后睡到下一分钟边界再 tick。若存在 daemon-service-install 的唤醒检测，唤醒也请求一次立即 tick；分钟循环自身的下一次 tick 仍是最终兜底。tick 对每个 enabled Cron：

1. 读取最近历史构造 `(automation_id, due_at)` 去重集合。
2. 从 `now - grace` 起枚举不超过 `now` 的到期时刻，只选择最近一个。
3. 已存在同键记录则不重复执行。
4. 到期距 `now` 不超过 grace 时执行；若非当前分钟到期，则标记 `missed_catchup`。
5. 超过 grace 的到期不补跑，等待下一次正常到期。
6. 同一 tick 中先记录 running 再启动执行，防止失败重入产生重复 run。

`Now` 仅在显式 Run now 或一次性立即创建流程中执行，不由周期 tick 重复扫描。

## 持久化与并发

用户数据目录下使用两个文件：

- `automations.json`：定义数组或带版本的定义文档。整体原子替换：同目录临时文件写入、flush、按平台 rename；Unix 文件权限为 0600。
- `automations/runs.jsonl`：追加写 JSONL，Unix 权限 0600。初始 running 与终态均追加一条相同 `run_id` 的记录，读取时按 `run_id` 保留最后一条。

`AutomationStore` 提供 `list/get/insert/update/remove/set_enabled/set_last_run`，`RunLog` 提供 `append/recent/dedup_set`。管理修改在写锁内完成 read-modify-write，避免并发 PATCH 覆盖。run append 同样串行化。`recent(limit)` 逆序返回最新状态；启动去重只加载最后 1000 条原始记录，再按运行键构造集合。

定义不存在时视为空列表；运行文件不存在时视为空历史。损坏定义返回可操作错误，避免以空列表覆盖用户数据；单行损坏的历史记录记录警告并跳过，不让整个 daemon 启动失败。

## Runner 与既有执行路径复用

从现有 handlers 提取共享的内部函数，原 handlers 改为薄包装，保持外部 HTTP 语义：

- `create_session_internal(state, name, project_path, metadata)`：选择目标项目 session manager，创建并保存带 metadata 的 session。
- `create_worktree_internal(state, CreateWorktreeRequest)`：执行既有 git worktree 创建逻辑。
- `bind_worktree_internal(state, session_id, path)`：规范化、校验并绑定 worktree。
- `set_session_mode_internal(state, session_id, mode)`：复用现有权限模式校验及广播逻辑。

自动化 session 的 metadata 包含 `origin: "automation"`、`automation_id`、automation 名称与触发时间。现有客户端忽略未知 metadata，不影响 session 展示与操作。

执行前按 target 解析目录。Repo + worktree 使用分支 `automation/<automation_id>/<run_id>` 创建独立 worktree；失败时回退到项目主目录并设置 `worktree_fallback`。Workspace 直接使用规范化目录。Session 目标复用指定 session。Fresh 总是新建 session；Reuse 优先使用 `last_session_id`，不存在时新建。

precheck 通过与普通 shell 工具相同的 `ToolExecutor::execute_with_hooks_raw` 和可信 `ToolContext` 执行，workdir 为上述目标目录，并包 `tokio::time::timeout`。拒绝、非零退出、执行错误或超时均形成 `skipped_precheck` 终态，且不创建 session、不提交 prompt。`Run now` 和 `Rerun` 明确跳过此步骤。

权限在提交 prompt 前设置。即使 automation 为 yolo，precheck 仍经正常 guardian/hook 路径，不能借 `allow_yolo` 绕过。

调用现有 `post_run` 时使用 `queue=true`；Reuse session 正忙时进入既有 FIFO，不返回 409。watcher 按 daemon 返回的真实 `run_id` 过滤事件，避免把前一个 run 的终态归到排队 automation。`TurnDone` 映射为 succeeded，`TurnError` 为 failed，`TurnAborted`/取消为 cancelled；24 小时未结束则 failed 且 `note="watch timeout"`。所有终态更新 `last_run_at` 并广播 `AutomationRunChanged`。

## 管理接口与工具

REST 路由：

- `GET/POST /api/v1/automations`
- `GET/PATCH/DELETE /api/v1/automations/:id`
- `POST /api/v1/automations/:id/run`
- `POST /api/v1/automations/:id/pause`
- `POST /api/v1/automations/:id/resume`
- `GET /api/v1/automations/:id/runs?limit=`
- `POST /api/v1/automations/runs/:run_id/rerun`

这些路由进入现有 bearer-token protected router。创建/编辑经过统一校验；PATCH 必须重新校验合并后的完整定义。删除只删除定义，不抹除历史，便于审计。手动 Run now 设置 `manual` 并绕过 precheck；Rerun 仅接受 failed 或 cancelled 的原记录，设置 `rerun` 并保留 `scheduled_for`。

`GlobalEventKind` 新增 `AutomationChanged` 与 `AutomationRunChanged`。前者携带 automation id 和变更操作，后者携带 automation id、run id、状态及 session id。两者沿用同一个全局单调序号和广播 hub。

新增 `src/tools/meta/automation_manage.rs`，注册到 `ToolRegistry`，支持 `create/list/show/pause/resume/remove/run/runs`。工具 `is_read_only() == false`，因此在 Propose 下管理操作本身也需要批准。create 无论输入如何都强制 disabled 与 agent 来源，并在输出明确提示人工开启。工具复用管理内部函数，不建立另一条校验路径。

CLI 新增 `automation list|show|create|edit|run|pause|resume|remove|runs`，通过 daemon HTTP API。create 支持 `--cron` 或 `--every hourly|daily|weekdays`，以及 `--tz`、`--prompt`、target、session policy、permission mode、`--allow-yolo` 和 grace 参数。pause/resume/remove/run 可接受 id；解析名称时必须保证唯一，否则报错。

## Web 面板

`web/src/api/types.ts` 与 `client.ts` 镜像 Rust 模型和全部端点。`web/src/features/automations/AutomationsPanel.tsx` 提供：

- 列表：名称、cron/tz、enabled、目标、上次运行及来源。
- 创建/编辑表单：五字段 cron、IANA 时区、prompt、target、precheck、权限和 grace；yolo 必须另行显式确认。
- Run now、暂停/恢复及历史视图：状态、时间、flags、note 与 session 链接。

订阅 `automation_changed` 和 `automation_run_changed` 后重新读取列表/历史，避免前端自行推断运行状态。沿用现有页面组件、按钮、状态色和测试工具，不引入新 UI 框架。

## 安全与失败处理

- prompt 仅作为 `RunRequest.message` 传递，绝不与 shell 命令拼接。
- precheck 是用户配置的命令，经 guardian、hook 和 sandbox；超时杀死/终止等待并形成审计记录。
- 默认 disabled、Propose 和独立 worktree 是三项安全默认。
- Yolo 必须双字段显式确认；编辑成 yolo 同样校验，不能由旧定义或 agent 输入绕过。
- 工具写操作在 Propose 下进入审批；工具内部不得二次提权。
- 原子写失败保留旧定义；append 失败报告错误并不宣称 run 已记录。
- 调度单条 automation 失败不阻断其他 automation 或 daemon 主循环。

## 测试与发布约束

- 模型：非法 cron/tz、默认 Propose、America/New_York DST 前后 09:00 墙钟一致。
- store：Unix 0600、原子替换、CRUD、JSONL 同 run_id 取最新、最近 1000 条去重。
- scheduler：整分钟触发、连续 tick 幂等、重启不重复、grace 内只补最近一个、超窗不补、pause 不触发。
- runner：precheck 非零/超时无 session；Fresh/Reuse、worktree 回退、Propose 设置、手动/Rerun 绕过及 prompt 注入。
- watcher：done/error/abort 映射、按 run_id 过滤、超时失败。
- API：CRUD、yolo 拒绝、pause/resume、历史排序和全局事件。
- Web：列表渲染、开关、Run now、事件刷新和表单校验。

依次运行相关 Rust 测试、`cargo fmt`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all`、Web vitest 与 `openspec validate automations-scheduler --strict`。记录新增依赖前后的 release 二进制大小，增量不得超过 500KB；超限则回到 OpenSpec design D1 重新确认回退及 DST 约束，不静默放宽规格。
