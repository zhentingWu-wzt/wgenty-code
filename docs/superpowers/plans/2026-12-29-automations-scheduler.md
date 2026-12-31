---
change: automations-scheduler
design-doc: docs/superpowers/specs/2026-12-29-automations-scheduler-design.md
base-ref: 21b0a9fd31938bd0d108cdc8909c62b59af77249
archived-with: 2026-12-31-automations-scheduler
---
# Automations Scheduler Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 daemon 内交付可持久化、幂等且可审计的 cron 自动化，并让 CLI、受保护 HTTP API、Web 面板和 agent 工具共享同一条管理、执行与历史路径。

**Architecture:** `model/store` 管理定义与 append-only 历史；单 tokio scheduler 以 `(automation_id, due_at_utc)` 去重，runner 复用现有 session/worktree/permission/run 逻辑，再以同一 daemon `run_id` 观察终态。REST/CLI/Web/agent 工具都调用同一管理服务；全局事件沿用 `DaemonState::broadcast_global`，自动化 session 仍走现有 `post_run` 和 run/events/cancel 路径。

**Tech Stack:** Rust 2021、tokio、axum 0.7、serde/serde_json、chrono 0.4、uuid、anyhow/thiserror；新增 `cron = "0.12"`、`chrono-tz = "0.9"`；reqwest CLI；React 18 + TypeScript + Zustand + Vitest + Testing Library；无新 UI 框架。

## Global Constraints

- 非目标：事件/webhook 触发、跨主机、项目级定义文件、RRULE、高级并发配置；`hourly|daily|weekdays` 只在 CLI 映射为五字段 cron，核心只识别 cron 与 `Now`。
- 新建（含 API 用户创建和 agent 创建）默认 `enabled=false`；`created_by` 只能是 `user|agent`。agent 工具强制 `enabled=false`、`created_by="agent"`，不得接受输入覆盖。
- 默认权限 `propose`；`normal` 可选；创建和 PATCH 合并结果为 `yolo` 时必须同请求 `allow_yolo=true`。该标志仅许可自动化 session 的 yolo 模式，precheck 永远走 guardian/hook/sandbox。
- `Run now` 与 `Rerun` 绕过 precheck；前者加 `manual`，后者加 `rerun`。Rerun 只接受 `failed|cancelled`，保留原 `scheduled_for`，prompt 第一行严格为 `本次为补跑，原计划时间为 <scheduled_for>`，第二行为空行，第三行起是原 prompt。
- cron 仅五字段；传给 `cron` crate 时前缀 `0 `；时区必须 IANA。所有持久化时间采用 RFC3339 `DateTime<Utc>`，去重键采用相同 UTC 时刻。
- 生产文件：`AppPaths.config_dir/automations.json` 与 `AppPaths.config_dir/automations/runs.jsonl`，通常为 `~/.wgenty-code/...`；Unix 0600。定义原子替换，历史逐行追加；测试必须注入 `AppState::with_paths` 和 tempdir，禁止读写真实 home。
- `automations.json` 缺失 = 空列表；损坏定义必须返回含路径的可操作错误，绝不能以空列表覆盖。历史文件缺失 = 空；单行损坏仅 warn+skip。历史同一 `run_id` 以最后一条为准。
- scheduler 启动立即 tick，随后睡到下一分钟边界；唤醒检测不存在，不虚构 API。分钟循环检测 `Instant` 睡眠显著晚于预期即补一次立即 tick；若之后引入真实 wake hook，只复用同一 `Scheduler::request_tick()`。
- 每个 automation 失败不能阻断其他 automation/daemon；调度先持久化 running 再 spawn runner，防重入。单 tick 只补最近一个到期，超 grace 不补；`Now` 不被周期 tick 扫描。
- precheck 必须用 `DaemonState.tool_executor.execute_with_hooks_raw` 和 `ToolContext { agent, invocation_id, origin_turn_id, workdir, effective_mode: EffectiveMode::Normal, checkpoint: None }`；参数 `{ command, timeout }`，超时外层再包 `tokio::time::timeout`。拒绝、非零、错误、超时均为 `skipped_precheck`，不创建 session、不发送 prompt。
- prompt 只作为 `RunRequest.message` 传，不拼 shell；prompt/名称/目标校验失败不得写文件。CLI 名称解析必须唯一，重名时明确报错并要求 id。
- 自动化 worktree 分支 `automation/<automation_id>/<daemon_run_id>`；worktree 失败回退项目主目录并加 `worktree_fallback`。Reuse 用 `last_session_id`，目标 Session 优先显式 session；post_run 必须 `queue=true`，不得把 Reuse 忙 session 变成 409。
- watcher 只接受目标 `session_id + daemon run_id` 的事件，先忽略其他 run。正常 `TurnDone` → `succeeded`，普通 `TurnError` → `failed`，取消 → `cancelled`，24h → `failed` 且 `note="watch timeout"`。终态更新历史、`last_run_at` 和 `AutomationRunChanged`。
- 为准确区分取消与失败，允许在 `TurnError.data` 增加可选 `reason: "cancelled"`（普通错误无此字段）；不得修改现有 run/events/cancel URL 或非自动化语义。不得宣称已有 `TurnAborted` variant。
- `ReportTo` 仅影响结果通知，不替代历史；Needs You 只新增必要 `automation_result` kind，不能伪造 permission/question 审批。
- 现有 TUI client/server 两种 loop 与 server-side `/undo`、plan、subagent 行为不变。自动化 session metadata 必须含 `origin="automation"`、`automation_id`、`automation_name`、`triggered_at`，现有客户端未知字段不能导致解析失败。
- Rust 遵循现有命名、错误 context、`cargo fmt`；用户可见 CLI 文案按仓库惯例接 i18n，不把 prompt 拼进 shell。commit 使用英文 Conventional Commits。
- 所有相关任务采用 TDD：先写失败测试、运行并记录 RED、最小实现、运行 GREEN、最后独立 commit。重构类任务用现有测试先证明行为基线，再改结构并回归。
- release 基线已核实：`target/release/wgenty-code` = **31,790,384 bytes**。本计划编写阶段不重编译；执行末尾运行 `cargo build --release` 和 `stat -f '%z' target/release/wgenty-code`（Linux 用 `stat -c '%s'`），增量必须 ≤ **512,000 bytes**。超限不得静默放宽 DST 规格，必须回到 OpenSpec design D1 请求重新确认。
- 最终质量门：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all`、`cd web && npm test -- --run`、`cd web && npm run typecheck`、`openspec validate automations-scheduler --strict` 全部通过。

archived-with: 2026-12-31-automations-scheduler
---

## File Map

| 文件 | 动作 | 职责 |
|---|---|---|
| `Cargo.toml`, `Cargo.lock` | 修改 | cron/chrono-tz 依赖 |
| `src/daemon/automations/{mod,model,store,scheduler,runner,handlers}.rs` | 新建 | 模型、持久化、调度、执行、管理 API（单测同文件） |
| `src/daemon/{mod,state,routes,global_events,run_loop,session_admin,worktrees}.rs`, `src/daemon/handlers/{sessions,permissions}.rs`, `src/daemon/models.rs` | 修改 | daemon 装配、共享 internal、run ID、事件与 metadata |
| `src/tools/meta/automation_manage.rs`, `src/tools/meta/mod.rs`, `src/tools/mod.rs`, `src/daemon/state.rs` | 新建/修改 | agent 工具与 daemon 注入 |
| `src/cli/{mod,args,automation_admin}.rs`, `src/main.rs` | 新建/修改 | CLI 子命令与 daemon HTTP client |
| `web/src/api/{types,client}.ts`, `web/src/features/automations/*` | 修改/新建 | TS 模型、HTTP、列表/表单/历史 |
| `web/src/state/uiStore.ts`, `web/src/components/layout/AppTopbar.tsx`, `web/src/App.tsx` | 修改 | `#/automations` 全局页真实导航 |
| `web/src/features/sessions/openSession.ts`, `SessionsPanel.tsx`, `ProjectTree.tsx`, `web/src/agent/sessionRunner.ts`, `src/tui/app/server_side.rs` | 新建/修改 | session 来源展示与取消兼容 |
| `tests/integration/{main,automations_scheduler}.rs` | 修改/新建 | 真实 router + store + scheduler 集成回归 |
| `docs/API.md`, `docs/AUTOMATIONS.md`, `CHANGELOG.md`, `openspec/changes/automations-scheduler/tasks.md` | 修改/新建 | API、使用与发布文档 |

## 共享接口契约（后续任务不得改名）

```rust
pub type DueKey = (String, DateTime<Utc>);

pub struct AutomationStore { /* path + tokio::sync::Mutex<()> */ }
impl AutomationStore {
    pub fn new(path: impl Into<PathBuf>) -> Self;
    pub async fn list(&self) -> anyhow::Result<Vec<Automation>>;
    pub async fn get(&self, id: &str) -> anyhow::Result<Option<Automation>>;
    pub async fn insert(&self, value: Automation) -> anyhow::Result<Automation>;
    pub async fn update(&self, id: &str, f: impl FnOnce(&mut Automation)) -> anyhow::Result<Automation>;
    pub async fn remove(&self, id: &str) -> anyhow::Result<bool>;
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> anyhow::Result<Automation>;
    pub async fn set_last_run(&self, id: &str, at: DateTime<Utc>, session_id: Option<&str>) -> anyhow::Result<Automation>;
}
pub struct RunLog { /* path + tokio::sync::Mutex<()> */ }
impl RunLog {
    pub fn new(path: impl Into<PathBuf>) -> Self;
    pub async fn append(&self, record: &RunRecord) -> anyhow::Result<()>;
    pub async fn recent(&self, automation_id: &str, limit: usize) -> anyhow::Result<Vec<RunRecord>>;
    pub async fn get(&self, run_id: &str) -> anyhow::Result<Option<RunRecord>>;
    pub async fn dedup_set(&self) -> anyhow::Result<HashSet<DueKey>>; // 最后 1000 条原始记录
}

pub struct Scheduler { /* state + Notify + AtomicBool */ }
impl Scheduler {
    pub fn new(state: Arc<DaemonState>) -> Self;
    pub fn request_tick(&self);
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()>;
    pub async fn tick_at(&self, now: DateTime<Utc>) -> anyhow::Result<usize>;
}
pub struct RunInvocation {
    pub run_id: String, // 与 post_run / watcher 共用的 daemon run id
    pub record: RunRecord, // 已持久化的 running 行；precheck skip 是 running 的合法后继
}
pub async fn prepare_run(
    state: Arc<DaemonState>, automation: Automation,
    scheduled_for: DateTime<Utc>, flags: BTreeSet<RunFlag>,
) -> anyhow::Result<RunInvocation>;
pub async fn execute_run(
    state: Arc<DaemonState>, invocation: RunInvocation,
    bypass_precheck: bool, prompt: String,
) -> anyhow::Result<RunRecord>;
pub async fn rerun_prompt(automation: &Automation, original: &RunRecord) -> String;

pub struct AutomationService { /* store + run_log */ }
impl AutomationService {
    pub fn new(config_dir: &Path) -> Self; // 生产只由 DaemonState 构造一次并共享
    pub async fn create(&self, req: CreateAutomationRequest, actor: Actor) -> Result<Automation, ManagementError>;
    pub async fn patch(&self, id: &str, req: PatchAutomationRequest) -> Result<Automation, ManagementError>;
    pub async fn run_now(&self, state: Arc<DaemonState>, id: &str) -> Result<RunRecord, ManagementError>;
    pub async fn rerun(&self, state: Arc<DaemonState>, run_id: &str) -> Result<RunRecord, ManagementError>;
}
```

`RunInvocation/prepare_run/execute_run` 在 `runner.rs`；`Actor::{User,Agent}` 与 `ManagementError::{BadRequest(String),NotFound(String),Conflict(String),Internal(anyhow::Error)}` 在 `handlers.rs` 定义；HTTP 分别映射 400/404/409/500。请求类型只含业务字段和 `allow_yolo`；actor 由入口决定，不由 JSON 决定。

### Task 1: 自动化模型、默认值与 cron/DST 校验

**Files:**
- Create: `src/daemon/automations/mod.rs`
- Create: `src/daemon/automations/model.rs`
- Modify: `src/daemon/mod.rs`（`pub mod automations`）
- Modify: `Cargo.toml`, `Cargo.lock`
- Test: `src/daemon/automations/model.rs`

**Interfaces:**
- Produces: `Automation`、`When::{Cron { expr, tz }, Now}`、`Target::{Repo { project, worktree }, Workspace { path }, Session { id }}`、`SessionPolicy`、`ReportTo`、`PermissionModeSetting`、`Precheck`、`RunRecord`、`RunStatus`、`RunFlag`、`Automation::validate()`、`CronSpec::next_after(after)` / `latest_due(now, grace)`。
- Consumes: 无；时间统一 `DateTime<Utc>`，flags 持久化为 `Vec<RunFlag>`（serde 是数组），执行参数可用 `BTreeSet<RunFlag>` 去重后调用 `RunRecord::set_flags` 转为稳定 Vec；禁止全文混用 `RunFlags` 复数类型名。

- [x] **Step 1: 写默认值与 serde 形状失败测试**

在 `model.rs` 新建测试，先引用上述尚不存在的类型，覆盖用户默认关闭、默认 Propose、60s precheck、snake_case：

```rust
#[test]
fn automation_defaults_are_safe() {
    let input = serde_json::json!({
        "name":"standup", "when":{"kind":"cron","expr":"0 9 * * 1-5","tz":"Asia/Shanghai"},
        "prompt":"summarize", "target":{"kind":"workspace","path":"/tmp"},
        "precheck":{"cmd":"git status --porcelain"}
    });
    let a: Automation = serde_json::from_value(input).expect("valid automation");
    assert!(!a.enabled);
    assert_eq!(a.permission_mode, PermissionModeSetting::Propose);
    assert_eq!(a.precheck.as_ref().unwrap().timeout_secs, 60);
    assert_eq!(a.session_policy, SessionPolicy::Fresh);
    assert_eq!(a.report_to, ReportTo::Session);
}

#[test]
fn run_flags_and_status_use_snake_case() {
    let json = serde_json::to_value(RunFlag::MissedCatchup).unwrap();
    assert_eq!(json, "missed_catchup");
    assert_eq!(serde_json::to_value(RunStatus::SkippedPrecheck).unwrap(), "skipped_precheck");
}
```

统一使用内部 tag `#[serde(tag="kind", rename_all="snake_case")]`：cron 为 `{ "kind":"cron", "expr":"0 9 * * 1-5", "tz":"Asia/Shanghai" }`，Now 为 `{ "kind":"now" }`；Target 为 `{ "kind":"repo", "project":..., "worktree":true }` / `{ "kind":"workspace", "path":... }` / `{ "kind":"session", "id":... }`。测试 fixture 必须使用这一形状，不得后续静默改 wire 格式。

- [x] **Step 2: 运行默认值测试确认 RED**

Run: `cargo test -p wgenty_code automation_defaults_are_safe -- --nocapture`
Expected: 编译失败，`Automation`/`PermissionModeSetting` 未定义；这是 RED，不得先加空实现让测试跳过。

- [x] **Step 3: 写 cron 字段、IANA、DST 失败测试**

```rust
#[test]
fn cron_requires_five_fields_and_iana_timezone() {
    for (expr, tz, field) in [
        ("* * * * * *", "Asia/Shanghai", "when.cron.expr"),
        ("0 9 * * *", "Mars/Olympus", "when.cron.tz"),
        ("0 9 * * *", "UTC+8", "when.cron.tz"),
    ] {
        let err = CronSpec::parse(expr, tz).unwrap_err();
        assert!(err.field().contains(field), "{err:?}");
    }
}

#[test]
fn new_york_dst_keeps_nine_am_wall_clock() {
    let spec = CronSpec::parse("0 9 * * *", "America/New_York").unwrap();
    let before = Utc.with_ymd_and_hms(2026, 3, 6, 0, 0, 0).unwrap();
    let after = spec.next_after(before).unwrap();       // 2026-03-06 09:00 EST
    let across = spec.next_after(after).unwrap();       // 2026-03-09 09:00 EDT
    assert_eq!(before.with_timezone(&chrono_tz::America::New_York).format("%F %T %Z").to_string(), "2026-03-06 00:00:00 EST");
    assert_eq!(after.with_timezone(&chrono_tz::America::New_York).format("%F %T").to_string(), "2026-03-06 09:00");
    assert_eq!(across.with_timezone(&chrono_tz::America::New_York).format("%F %T %Z").to_string(), "2026-03-09 09:00 EDT");
    assert_eq!(across - after, chrono::Duration::hours(71));
}

#[test]
fn shanghai_weekday_uses_local_nine() {
    let spec = CronSpec::parse("0 9 * * 1-5", "Asia/Shanghai").unwrap();
    let due = spec.next_after(Utc.with_ymd_and_hms(2026,12,27,16,0,0).unwrap()).unwrap();
    assert_eq!(due, Utc.with_ymd_and_hms(2026,12,28,1,0,0).unwrap());
}
```

- [x] **Step 4: 运行 cron/DST 测试确认 RED**

Run: `cargo test -p wgenty_code automations::model::tests -- --nocapture`
Expected: 编译失败，`CronSpec` 未实现或 crate `cron`/`chrono-tz` 未解析。

- [x] **Step 5: 添加依赖并最小实现**

`Cargo.toml` 在 Time 区域添加：

```toml
cron = "0.12"
chrono-tz = "0.9"
```

实现完整字段模型与 `AutomationValidationError { field, message }`；`Automation::new` 生成 UUID、UTC 时间和默认 `created_by="user"`；`validate()` 检查非空 name/prompt、Workspace 路径非空、cron 恰好五字段、grace 非负、precheck timeout >0。`CronSpec` 用 `format!("0 {expr}").parse::<cron::Schedule>()` + `tz.parse::<chrono_tz::Tz>()`；`latest_due` 从 `now-grace` 向后枚举且只保留 `<=now` 的最近一个，明确不返回超窗 due。不要添加并发配置或 RRULE。

- [x] **Step 6: 运行模型测试确认 GREEN**

Run: `cargo test -p wgenty_code automations::model::tests -- --nocapture`
Expected: 默认安全、serde、非法字段、Asia/Shanghai、DST 71 小时间隔全部 PASS；`cargo fmt --all`。

- [x] **Step 7: Commit**

```bash
git add Cargo.toml Cargo.lock src/daemon/mod.rs src/daemon/automations/mod.rs src/daemon/automations/model.rs
git commit -m "feat(daemon): add automation model and cron validation"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 2: 定义原子持久化与历史 JSONL

**Files:**
- Create: `src/daemon/automations/store.rs`
- Modify: `src/daemon/automations/mod.rs`
- Test: `src/daemon/automations/store.rs`

**Interfaces:**
- Consumes: Task 1 的 `Automation` / `RunRecord` / `DueKey`。
- Produces: 上文 `AutomationStore` 和 `RunLog` 的方法（`update` 可用 `impl FnOnce`，其余签名不变）；`AutomationDocument { version: 1, automations }`；文件权限辅助 `restrict_file_0600(path)`。

- [x] **Step 1: 写 CRUD、原子保留和权限失败测试**

```rust
#[tokio::test]
async fn definitions_roundtrip_and_are_0600() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("automations.json");
    let store = AutomationStore::new(&path);
    assert!(store.list().await.unwrap().is_empty());
    let inserted = store.insert(sample_automation("standup")).await.unwrap();
    assert_eq!(store.get(&inserted.id).await.unwrap().unwrap().name, "standup");
    store.set_enabled(&inserted.id, true).await.unwrap();
    assert!(store.get(&inserted.id).await.unwrap().unwrap().enabled);
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let reloaded = AutomationStore::new(&path);
    assert_eq!(reloaded.list().await.unwrap().len(), 1);
    assert!(reloaded.remove(&inserted.id).await.unwrap());
}

#[tokio::test]
async fn corrupt_definition_is_error_not_empty_overwrite() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("automations.json");
    std::fs::write(&path, "{broken").unwrap();
    let before = std::fs::read(&path).unwrap();
    let err = AutomationStore::new(&path).list().await.unwrap_err();
    assert!(format!("{err:#}").contains("automations.json"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
```

增加两个 `tokio::join!` PATCH 不同字段的测试，断言 read-modify-write 锁内两个字段都保留；不要以顺序写替代并发测试。

- [x] **Step 2: 运行定义存储测试确认 RED**

Run: `cargo test -p wgenty_code automations::store::tests::definitions -- --nocapture`
Expected: `AutomationStore` 未实现而 FAIL。

- [x] **Step 3: 最小实现定义存储**

在 store 内用 `tokio::sync::Mutex<()>` 串行化所有写操作及读改写；同一目录唯一临时名写入、`sync_all`、0600、rename，Windows 先使用安全的替换策略并保留旧文件备份；父目录 `create_dir_all`。禁止在序列化/rename 失败后覆盖旧定义。`update` 返回不存在错误，`set_last_run` 同时更新 `last_run_at`、可选 `last_session_id`、`updated_at`。

- [x] **Step 4: 写 JSONL 同 run 最新值、逆序、1000 尾窗和坏行测试**

```rust
#[tokio::test]
async fn run_log_keeps_last_version_and_sorts_recent() {
    let temp = tempfile::tempdir().unwrap();
    let log = RunLog::new(temp.path().join("automations/runs.jsonl"));
    let mut running = sample_run("a", "2026-12-29T09:00:00Z", RunStatus::Running);
    log.append(&running).await.unwrap();
    let mut done = running.clone();
    done.status = RunStatus::Succeeded;
    done.finished_at = Some(Utc::now());
    done.session_id = Some("s-1".into());
    log.append(&done).await.unwrap();
    running.automation_id = "b".into();
    running.run_id = "other".into();
    log.append(&running).await.unwrap();
    let rows = log.recent("a", 10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, RunStatus::Succeeded);
    assert_eq!(rows[0].session_id.as_deref(), Some("s-1"));
    assert_eq!(log.get(&done.run_id).await.unwrap().unwrap().status, RunStatus::Succeeded);
    assert!(temp.path().join("automations/runs.jsonl").exists());
}

#[tokio::test]
async fn dedup_reads_only_last_1000_raw_lines_and_skips_bad_lines() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runs.jsonl");
    let old = serde_json::to_string(&sample_run("old", "2026-12-01T00:00:00Z", RunStatus::Succeeded)).unwrap();
    let recent = serde_json::to_string(&sample_run("recent", "2026-12-29T00:00:00Z", RunStatus::Succeeded)).unwrap();
    std::fs::write(&path, format!("{old}\n{}\nnot-json\n{recent}\n", "{}\n".repeat(999))).unwrap();
    let keys = RunLog::new(&path).dedup_set().await.unwrap();
    assert!(keys.contains(&("recent".into(), sample_run("recent", "2026-12-29T00:00:00Z", RunStatus::Succeeded).scheduled_for)));
    assert!(!keys.iter().any(|(id, _)| id == "old"));
}
```

`recent` 最终按 `scheduled_for` 降序，不是 append 顺序；追加同 run running+终态后只返回一条最新状态，文件仍是两条审计行。追加写失败必须 `Err`，调用方不得广播“已记录”。

- [x] **Step 5: 运行 JSONL 测试确认 RED**

Run: `cargo test -p wgenty_code automations::store::tests::run_log -- --nocapture`
Expected: `RunLog` 未实现而 FAIL。

- [x] **Step 6: 最小实现历史存储并回归**

读取时保留原始行序号，只取最后 1000 行用于去重；每行 `serde_json::from_str` 失败 `tracing::warn!` 后继续。`append` 串行加换行、`flush`，Unix 0600。`recent(limit)` 按 run_id 去重后过滤、排序、`take(limit)`；limit=0 返回空。运行：

Run: `cargo test -p wgenty_code automations::store::tests -- --nocapture`
Expected: CRUD、锁、权限、原子保留、最新终态、1000 尾窗、坏行跳过全部 PASS。

- [x] **Step 7: Commit**

```bash
git add src/daemon/automations/mod.rs src/daemon/automations/store.rs
git commit -m "feat(daemon): persist automation definitions and run history"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 3: 抽取既有 session/worktree/mode internal，保持 HTTP 行为

**Files:**
- Modify: `src/daemon/handlers/sessions.rs:71-103`（`create_session`）
- Modify: `src/daemon/models.rs:384-409`（`SessionResponse`/`CreateSessionRequest`）
- Modify: `src/daemon/session_admin.rs:68-106`
- Modify: `src/daemon/worktrees.rs:114-147`
- Modify: `src/daemon/handlers/permissions.rs:232-381`
- Test: `src/daemon/handlers/tests.rs`、`src/daemon/session_admin.rs`

**Interfaces:**
- Produces:
  - `pub(crate) async fn create_session_internal(state: &DaemonState, name: Option<&str>, project_path: Option<&str>, metadata: HashMap<String, Value>) -> Result<Session, (StatusCode,String)>`；
  - `pub(crate) async fn create_worktree_internal(state: &DaemonState, req: CreateWorktreeRequest) -> Result<PathBuf, (StatusCode,String)>`；
  - `pub(crate) async fn bind_worktree_internal(state: &DaemonState, id: &str, path: &str, branch: &str) -> Result<BindWorktreeResponse, (StatusCode,String)>`；
  - `pub(crate) async fn set_session_mode_internal(state: &DaemonState, id: &str, mode: RootPermissionMode) -> Result<Value, (StatusCode,Json<Value>)>`。
- Consumes: 现有 `ProjectRegistry::resolve/main_root`、`SessionManager::save/update_session_record`、`resolve_worktree_path`、`DaemonState::broadcast_global`。
- 原 axum handlers 仅做 extractor→internal→JSON/status 包装；不引入 HTTP 自调用。

- [x] **Step 1: 先写 internal metadata 行为失败测试**

```rust
#[tokio::test]
async fn create_session_internal_persists_automation_metadata() {
    let (state, _temp) = test_app_state_default().await;
    let mut metadata = HashMap::new();
    metadata.insert("origin".into(), serde_json::json!("automation"));
    metadata.insert("automation_id".into(), serde_json::json!("a-1"));
    metadata.insert("automation_name".into(), serde_json::json!("standup"));
    metadata.insert("triggered_at".into(), serde_json::json!("2026-12-29T09:00:00Z"));
    let s = create_session_internal(&state, Some("standup"), None, metadata).await.unwrap();
    let loaded = state.session_manager.get(&s.id).await.unwrap().unwrap();
    assert_eq!(loaded.metadata["origin"], "automation");
    assert_eq!(loaded.metadata["automation_name"], "standup");
}
```

并加 legacy 测试：`create_session(State, Json(CreateSessionRequest{name, project_path}))` 不传 metadata 时得到空 map；普通 create 的 id/name/status/version 行为保持。对 `set_session_mode_internal` 用现有 `set_permission_mode_bumps_session_version_and_keeps_messages` 回归。

- [x] **Step 2: 运行测试确认 RED**

Run: `cargo test -p wgenty_code create_session_internal_persists_automation_metadata -- --nocapture`
Expected: 函数不存在 FAIL。

- [x] **Step 3: 最小抽取四个 internal**

`CreateSessionRequest` 增加 `#[serde(default)] pub metadata: HashMap<String,Value>` 只供 trusted server 内部传递；`SessionResponse` 增加可选 metadata 以便现有客户端显示来源。不要从 `origin` 推断或信任外部普通 create 的特权标志，普通客户端仅能传展示 metadata，权限仍由 mode 端点决定。`create_worktree_internal` 返回 canonical 路径，保留非 git 时 400 与 stderr；bind 保持项目根限制；mode 保持现有 upsert/reset/广播，新 internal 只覆盖 `reset=false` 且 mode/effective 明确的调用。

- [x] **Step 4: 运行现有与新增测试确认 GREEN**

Run: `cargo test -p wgenty_code daemon::handlers::tests -- --nocapture`
Expected: 全部 PASS。
Run: `cargo test -p wgenty_code daemon::session_admin::tests -- --nocapture`
Expected: worktree metadata 和路径约束 PASS。

- [x] **Step 5: Commit**

```bash
git add src/daemon/handlers/sessions.rs src/daemon/models.rs src/daemon/session_admin.rs src/daemon/worktrees.rs src/daemon/handlers/permissions.rs src/daemon/handlers/tests.rs
git commit -m "refactor(daemon): extract reusable session execution helpers"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 4: 可预分配 daemon run id 与准确的取消终态

**Files:**
- Modify: `src/daemon/run_loop.rs`（`post_run`、`MessageInbox` 调用、取消事件）
- Modify: `src/daemon/state.rs`（`MessageInbox::enqueue` / `enqueue_message`）
- Modify: `web/src/api/types.ts`, `web/src/agent/sessionRunner.ts`
- Modify: `src/tui/app/server_side.rs`
- Test: `src/daemon/run_loop.rs`, `web/src/agent/sessionRunner.test.ts`, `src/tui/app/server_side.rs`

**Interfaces:**
- Produces: `pub(crate) async fn post_run_with_run_id(state: Arc<DaemonState>, id: String, body: RunRequest, run_id: Option<String>) -> Result<(StatusCode,Json<RunResponse>),(StatusCode,String)>`；`post_run` 仍保留 extractor 签名并传 `None`。`enqueue_message_with_run_id(session_id,message,plan_mode,run_id: Option<String>)` 供 immediate/queue 共用预分配 id。
- Produces: 取消路径 `TurnError.data.reason == "cancelled"`；普通错误 data 无该字段。固定不新增事件 variant，避免改变 wire；后续任务不得改用 `TurnAborted`。

- [x] **Step 1: 写预分配 id 的 busy queue 失败测试**

```rust
#[tokio::test]
async fn queued_post_run_preserves_supplied_run_id() {
    let state = test_state().await;
    save_test_session(&state, "s-auto").await;
    let active = SessionRun { run_id:"busy".into(), cancel:CancellationToken::new(), started_at:Instant::now() };
    state.session_runs.claim("s-auto", active).unwrap();
    let (_status, Json(resp)) = post_run_with_run_id(
        state.clone(), "s-auto".into(),
        RunRequest { message:"hello".into(), plan_mode:false, queue:true },
        Some("daemon-auto-run".into()),
    ).await.unwrap();
    assert_eq!(resp.run_id, "daemon-auto-run");
    assert!(resp.queued);
    assert_eq!(state.queued_head_run_id("s-auto").await.as_deref(), Some("daemon-auto-run"));
}
```

立即路径同样断言 `RunResponse.run_id` 和事件 sink 使用该 id；未传 id 的 HTTP wrapper 继续 UUID，断言 queue 默认仍 true、409/429 语义不变。

- [x] **Step 2: 运行 run id 测试确认 RED**

Run: `cargo test -p wgenty_code queued_post_run_preserves_supplied_run_id -- --nocapture`
Expected: `post_run_with_run_id` 不存在 FAIL。

- [x] **Step 3: 最小重构 post_run 与 queue id**

保留所有 validation/workflow slash-command 路由原顺序；handler 只生成 None。内部 `let run_id = supplied.unwrap_or_else(new_uuid)`，claim 成功和 `enqueue_message_with_run_id` 都使用该值。`post_subagent_retry` 不传 supplied，行为不变。不可改变 queued response 的 message_id/queue_position 或 FIFO。

- [x] **Step 4: 写取消原因失败测试**

```rust
#[test]
fn cancellation_error_carries_machine_reason() {
    let data = terminal_error_data("run cancelled", Some("cancelled"));
    assert_eq!(data["reason"], "cancelled");
    assert_eq!(data["message"], "run cancelled");
    let ordinary = terminal_error_data("run failed: provider", None);
    assert!(ordinary.get("reason").is_none());
}
```

- [x] **Step 5: 运行确认 RED**

Run: `cargo test -p wgenty_code cancellation_error_carries_machine_reason -- --nocapture`
Expected: helper/variant 不存在 FAIL。

- [x] **Step 6: 最小实现取消 data，并完成 Web/TUI 回归测试**

`publish_turn_error` 改为委托 `publish_turn_error_with_reason(message, Option<&str>)`，仅 `cancel.cancelled()` 分支传 Some("cancelled")。普通 cancel API、compaction timeout 和 provider error 不能被误标。Web 在 `sessionRunner.ts` 内为单测导出 `isTerminalEvent` 和事件映射纯 helper（不新增公开产品 API）`isTerminalEvent` 仍接受 `turn_error`，增加测试 `run_error_distinguishes_cancel_reason_without_changing_terminal_behavior`：

```ts
expect(isTerminalEvent({ ...ev, kind:"turn_error", data:{ message:"run cancelled", reason:"cancelled" }})).toBe(true);
expect(() => mapSessionEvent({ ...ev, kind:"turn_error", data:{ message:"run failed: provider" }})).not.toThrow();
```

TUI `session_event_to_app_events` 测试 cancelled 仍产生 `StreamError + ServerTurnTerminated`，普通 TurnDone(tool_calls) 仍非终态。不得靠文案 `"run cancelled"` 在 watcher 或客户端判断。

- [x] **Step 7: 运行 GREEN**

Run: `cargo test -p wgenty_code daemon::run_loop::tests -- --nocapture`
Expected: run/queue/cancel 全部 PASS。
Run: `cd web && npm test -- --run src/agent/sessionRunner.test.ts`
Expected: 所有 PASS。

- [x] **Step 8: Commit**

```bash
git add src/daemon/run_loop.rs src/daemon/state.rs src/tui/app/server_side.rs web/src/api/types.ts web/src/agent/sessionRunner.ts web/src/agent/sessionRunner.test.ts
git commit -m "refactor(daemon): preserve supplied run ids and cancellation reasons"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 5: precheck 可信执行与 skipped_precheck

**Files:**
- Create: `src/daemon/automations/runner.rs`
- Modify: `src/daemon/state.rs`（`pub automation_store: Arc<AutomationStore>`, `pub automation_runs: Arc<RunLog>`，由 Task 7 装配；本任务可用显式 store 参数测试）
- Test: `src/daemon/automations/runner.rs`

**Interfaces:**
- Consumes: Task 1 `Precheck`、Task 2 `RunLog`、Task 4 `ToolContext` 的真实构造。
- Produces: `async fn execute_precheck(state: &DaemonState, invocation: &RunInvocation, precheck: &Precheck, workdir: &Path) -> Result<(), PrecheckFailure>`；`PrecheckFailure { reason: String }`。
- Test fixture：先用 Task 1/2 的 `RunRecord` 和 `prepare_run` 生成 running invocation，再调用 precheck；这样非零/超时可直接断言历史从 running→skipped_precheck，而不只测试布尔返回。
- `prepare_run` 在 precheck 前生成 running invocation；`execute_run` 在 precheck 通过前不得创建 session。precheck 通过后进入后续 task 的 worktree/session/run。

- [x] **Step 1: 写可信 workdir、guardian、非零失败测试**

测试使用 tempdir，在 target 放 `cwd.txt`，precheck 为跨平台小命令或临时 shell 脚本；Guardian/hook 测试使用真实 `ToolExecutor`；runner 边界可用 spy 记录 post_run，但 precheck 的安全路径不得 mock 掉 `execute_with_hooks_raw`，不能绕开工具直接调用 shell：

```rust
#[tokio::test]
async fn precheck_nonzero_skips_before_session_and_prompt() {
    let (state, _temp) = automation_test_state().await;
    let automation = sample_automation("precheck");
    let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let precheck = Precheck { cmd: failing_test_command(), timeout_secs: 60 };
    let err = execute_precheck(&state, &invocation, &precheck, dir.path()).await.unwrap_err();
    assert!(err.reason.contains("non_zero_exit") || err.reason.contains("exit code"));
    let latest = state.automation_runs.get(&invocation.run_id).await.unwrap().unwrap();
    assert_eq!(latest.status, RunStatus::SkippedPrecheck);
    assert_eq!(latest.session_id, None);
    assert_eq!(state.session_manager.list().await.unwrap().len(), 0);
    // Runner test spy also asserts no post_run invocation.
}
```

使用 `PreToolUse` hook 返回 `continue_execution=false` 的测试断言 `code=="hook_blocked"` 同样 skipped；另装一个拒绝指定 command 的 Guardian，断言在 spawn 前返回 `guardian_denied`、session/post_run 均为零。然后写 `precheck_guardian_denial_skips_before_spawn`，让 Guardian 对 command 返回 `allowed=false`，断言 `PrecheckFailure.reason`、executor spy 零调用、无 session。增加 `EffectiveMode::Normal` 和 `workdir` 断言，证明 yolo automation 不改变 precheck context。

- [x] **Step 2: 运行非零测试确认 RED**

Run: `cargo test -p wgenty_code precheck_nonzero_skips_before_session_and_prompt -- --nocapture`
Expected: runner/precheck helper 未实现 FAIL。

- [x] **Step 3: 最小实现 execute_precheck**

```rust
let agent = AgentExecutionContext::root(SessionId::new(format!("automation-precheck:{automation_id}")));
let ctx = ToolContext {
    agent: &agent,
    invocation_id: ToolInvocationId::new(Uuid::new_v4().to_string()),
    origin_turn_id: None,
    workdir: Some(workdir),
    effective_mode: EffectiveMode::Normal,
    checkpoint: None,
};
let args = json!({"command": precheck.cmd, "timeout": precheck.timeout_secs});
if let Some(decision) = state.tool_executor.guardian_check("run_shell_command", &args) {
    return Err(PrecheckFailure { reason: format!("guardian denied: {:?}", decision.risk_level) });
}
let result = tokio::time::timeout(Duration::from_secs(precheck.timeout_secs),
    state.tool_executor.execute_with_hooks_raw(&ctx, "automation-precheck", "run_shell_command",
        args)).await;
```

处理 timeout/error/非零为 `PrecheckFailure`，不吞错。现有 `execute_with_hooks_raw` 覆盖 hook，但源码证实它不会自行调用 guardian，因此必须先显式 `guardian_check`，并增加 `precheck_guardian_denial_skips_before_spawn` 测试。注意 shell 工具自身 timeout 的最小限制，外层 precheck timeout 必须独立可测试；测试用 `tokio::time::pause/advance` 而非真实等待。

- [x] **Step 4: 写超时与成功路径失败测试**

```rust
#[tokio::test(start_paused = true)]
async fn precheck_timeout_is_skipped() {
    let (state, _temp) = automation_test_state().await;
    let automation = sample_automation("timeout");
    let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pending = Precheck { cmd: sleeping_test_command(30), timeout_secs: 1 };
    let fut = execute_precheck(&state, &invocation, &pending, dir.path());
    tokio::pin!(fut);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(fut.await.unwrap_err().reason.contains("timeout"));
}
```

真实工具返回成功后，测试在 cwd 写出的 `precheck-ran.txt` 必须存在，证明 workdir 可信且不是 request JSON 伪造。

- [x] **Step 5: 运行 GREEN**

Run: `cargo test -p wgenty_code automations::runner::tests::precheck -- --nocapture`
Expected: 非零、guardian deny、hook deny、timeout、成功 workdir 全 PASS。

- [x] **Step 6: Commit**

```bash
git add src/daemon/automations/runner.rs src/daemon/automations/mod.rs
git commit -m "feat(daemon): run automation prechecks through trusted tools"
```

archived-with: 2026-12-31-automations-scheduler
---
### Task 6: Runner 目标解析、worktree 回退、Fresh/Reuse 与 post_run

**Files:**
- Modify: `src/daemon/automations/runner.rs`
- Modify: `src/daemon/state.rs`
- Test: `src/daemon/automations/runner.rs`, `src/daemon/handlers/tests.rs`

**Interfaces:**
- Test helper（只用于本文件示例）：
  ```rust
  async fn execute_prepared(state: Arc<DaemonState>, automation: Automation,
      scheduled_for: DateTime<Utc>, flags: BTreeSet<RunFlag>, bypass: bool
  ) -> anyhow::Result<RunRecord> {
      let invocation = prepare_run(state.clone(), automation.clone(), scheduled_for, flags).await?;
      execute_run(state, invocation, bypass, automation.prompt.clone()).await
  }
  ```
- Consumes: Task 3 internals、Task 4 `post_run_with_run_id`、Task 5 precheck、Task 2 store/run log。
- Produces: `PreparedTarget { root: PathBuf, explicit_session_id: Option<String>, worktree_path: Option<PathBuf>, flags: BTreeSet<RunFlag> }`；`prepare_run(...)` 只生成并持久化 running `RunInvocation`，`execute_run(invocation,bypass,prompt)` 复用它并 spawn watcher；二者不得重复 mint id 或重复 append running。
- `prepare_run` 在任何工作开始前 mint daemon run UUID，用它生成 running 记录；后续 worktree 分支、post_run 与 watcher 全用 `invocation.run_id`，不得 post_run 后换 id。

- [x] **Step 1: 写 Repo worktree 成功和回退失败测试**

```rust
#[tokio::test]
async fn repo_worktree_branch_and_binding_share_daemon_run_id() {
    let (state, _temp) = automation_test_state().await;
    let automation = sample_repo_automation(true, SessionPolicy::Fresh);
    let before = Utc::now();
    let record = execute_prepared(state.clone(), automation, before, BTreeSet::new(), false).await.unwrap();
    let run_id = record.run_id.clone();
    assert_eq!(record.status, RunStatus::Running);
    let branch = format!("automation/{}/{}", record.automation_id, run_id);
    let (mgr, session) = state.resolve_session(record.session_id.as_deref().unwrap()).await.unwrap();
    assert_eq!(session.metadata["origin"], "automation");
    let wt = worktree_of(&session).unwrap();
    assert_eq!(wt.branch, branch);
    assert!(PathBuf::from(wt.path).exists());
    assert_eq!(record.worktree_path, Some(PathBuf::from(&wt.path)));
    drop(mgr);
}
```

worktree 失败测试注册一个非 git tempdir project，断言主项目 path 被采用、`record.flags.contains(RunFlag::WorktreeFallback)`、仍只有一个 session、fallback 不阻断 prompt。成功测试初始化真实临时 git repo（已有 `init_git_repo` 测试 helper 可复用），避免 mock 丢失 git 语义。

- [x] **Step 2: 运行 worktree 测试确认 RED**

Run: `cargo test -p wgenty_code repo_worktree_branch_and_binding_share_daemon_run_id -- --nocapture`
Expected: `execute_run`/目标准备未实现 FAIL。

- [x] **Step 3: 最小实现目标准备与 Fresh**

顺序严格：`prepare_run` mint id 并落 running → 解析主目录 → precheck → Repo+worktree 创建（失败降级）→ Fresh `create_session_internal` → bind worktree → mode → 先以 `subscribe_session_events(Some(0), ...)` 建立 replay/live watcher → `post_run_with_run_id(queue=true)` → spawn 已过滤目标 run_id 的 watcher。post_run 前建立 replay 订阅消除竞态；watcher 只处理 invocation.run_id。若 precheck 失败，追加 skipped_precheck；若 post_run 失败/queue full，追加 failed 并返回 Err，不留下永远 running。

- [x] **Step 4: 写 Workspace、显式 Session、Reuse queue 和 permission 失败测试**

```rust
#[tokio::test]
async fn reuse_busy_session_queues_under_same_run_id() {
    let (state, _temp) = automation_test_state().await;
    let existing = create_session_internal(&state, Some("reuse"), None, HashMap::new()).await.unwrap();
    let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
    automation.target = Target::Session { id: existing.id.clone() };
    automation.permission_mode = PermissionModeSetting::Propose;
    state.automation_store.set_last_run(&automation.id, Utc::now(), Some(&existing.id)).await.unwrap();
    let active = SessionRun { run_id:"previous".into(), cancel:CancellationToken::new(), started_at:Instant::now() };
    state.session_runs.claim(&existing.id, active).unwrap();
    let rec = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true).await.unwrap();
    assert_eq!(rec.session_id.as_deref(), Some(existing.id.as_str()));
    let queued = state.queued_messages_snapshot(&existing.id).await;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].run_id, rec.run_id);
    assert_eq!(queued[0].message, automation.prompt);
    let (_, session) = state.resolve_session(&existing.id).await.unwrap();
    assert_eq!(session.permission_override.unwrap().root_mode, RootPermissionMode::Propose);
}

#[tokio::test]
async fn workspace_uses_canonical_directory_and_fresh_creates_each_time() {
    let (state, _temp) = automation_test_state().await;
    let dir = tempfile::tempdir().unwrap();
    let mut a = sample_automation("workspace");
    a.target = Target::Workspace { path: dir.path().to_string_lossy().into() };
    let first = execute_prepared(state.clone(), a.clone(), Utc::now(), BTreeSet::new(), true).await.unwrap();
    let second = execute_prepared(state, a, Utc::now(), BTreeSet::new(), true).await.unwrap();
    assert_ne!(first.session_id, second.session_id);
    assert_eq!(first.worktree_path, None);
}
```

另加 spy 断言 `queue=true`；Fresh 不复用 `last_session_id`，Reuse 若 last_session 已删除则创建并更新 `last_session_id`；显式 `Target::Session` 永远复用指定 id。默认 Propose 的审批语义由 Task 4/现有 permission 测试加一条 `execute_tool(file_write)` 返回 `permission_required`，而非只断言 enum。

- [x] **Step 5: 运行目标与 queue 测试确认 RED**

Run: `cargo test -p wgenty_code automations::runner::tests::target -- --nocapture`
Expected: Reuse/Workspace/Fresh 行为 FAIL。

- [x] **Step 6: 最小实现 Reuse/Workspace 与 mode**

统一 `select_session`：显式 Session 优先；否则 Fresh 创建；Reuse 先 `automation.last_session_id` 并 `resolve_session` 验证，失效才创建。Repo/Workspace 下新 session metadata 传 `origin/automation_id/automation_name/triggered_at`。权限 mode 在 post_run 之前设置，映射 `PermissionModeSetting::{Propose,Normal,Yolo} -> RootPermissionMode`。目录必须存在且可 canonicalize，错误进入 failed 历史。

- [x] **Step 7: 运行 GREEN**

Run: `cargo test -p wgenty_code automations::runner::tests -- --nocapture`
Expected: precheck、worktree 成功/回退、Fresh/Reuse、Workspace/Session、queue、permission、post_run 失败全部 PASS。

- [x] **Step 8: Commit**

```bash
git add src/daemon/automations/runner.rs src/daemon/state.rs src/daemon/handlers/tests.rs
git commit -m "feat(daemon): execute automation runs through existing sessions"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 7: 按 daemon run_id 过滤终态 watcher、通知与状态装配

**Files:**
- Modify: `src/daemon/automations/runner.rs`
- Create/Modify: `src/daemon/automations/handlers.rs`（事件 payload helper，可在 Task 9 扩展）
- Modify: `src/daemon/global_events.rs`
- Modify: `src/daemon/state.rs`（store/run log 装配与 config_dir）
- Modify: `src/daemon/mod.rs`
- Modify: `src/teams/needs_you_sink.rs`, `src/daemon/needs_you.rs`
- Test: `src/daemon/automations/runner.rs`, `src/daemon/global_events.rs`, `src/daemon/needs_you.rs`

**Interfaces:**
- Produces: `spawn_run_watcher(state, automation, record, subscription)`；`map_terminal_event(&SessionEvent) -> Option<RunStatus>`；`finish_run(state, automation_id, record, status, note)`。
- Global data：`AutomationChanged { automation_id, action }`、`AutomationRunChanged { automation_id, run_id, status, session_id }`；enum 仍是 serde snake_case。
- Needs You：`NeedsYouKind::AutomationResult`，payload `{ automation_id, run_id, status, note }`；`ReportTo::{NeedsYou,Both}` 在成功/失败/取消/跳过终态创建结果通知，Session/Both 均有 session 历史；precheck skip 没有 session，若 `ReportTo::Session` 仅写历史即可。

- [x] **Step 1: 写终态映射与 run_id 隔离失败测试**

构造共享 broadcast hub，两个不同 run 的事件按不同 seq 发送，目标 watcher 必须忽略 previous：

```rust
#[tokio::test]
async fn watcher_ignores_other_run_and_maps_terminal_events() {
    let (state, _temp) = automation_test_state().await;
    let a = sample_automation("watch");
    let rec = sample_running_record("target-run", &a.id, "s-target");
    state.automation_runs.append(&rec).await.unwrap();
    let sub = subscribe_session_events(Some(0), &state.session_buffer("s-target"), &state.session_event_hub);
    spawn_run_watcher(state.clone(), a, rec, sub);
    publish_test_event(&state, session_event("s-target", "previous", SessionEventKind::TurnError, json!({"message":"old"})));
    publish_test_event(&state, session_event("s-target", "target-run", SessionEventKind::TurnDone, json!({"finish_reason":"stop"})));
    let latest = wait_for_run_status(&state, "target-run", RunStatus::Succeeded).await;
    assert_eq!(latest.session_id.as_deref(), Some("s-target"));
}
```

`TurnError {reason:"cancelled"}` → cancelled；普通 TurnError → failed；`TurnDone(tool_calls)` 不得提前结束（沿用 TUI 对 round boundary 的语义）。Session A 的事件即使同 run_id 也不能完成 Session B watcher。

- [x] **Step 2: 运行 watcher 测试确认 RED**

Run: `cargo test -p wgenty_code watcher_ignores_other_run_and_maps_terminal_events -- --nocapture`
Expected: watcher/map/finalizer 未实现 FAIL。

- [x] **Step 3: 最小实现 watcher 与 24h 超时**

订阅必须在 post_run 之前建立，使用 `subscribe_session_events(Some(0), buffer, hub)`；先重放 CatchUp 再处理 live，且按 `(session_id,run_id,seq)` 去重（replay 与 live seam 都可能重复）。这样即使 post_run 立即完成也不会丢终态。循环 `timeout_at(start+24h, next_event)` 处理 Lagged/Closed。终态 append 同 run id 新行、set_last_run、广播；重复终态幂等，不得重复 NeedsYou/AutomationRunChanged。`watch timeout` note 精确，普通 error note 保留 message，data.kind == "sleep_interrupted" 时 note 追加 `"; kind=sleep_interrupted"`，普通错误保留原 message。

- [x] **Step 4: 写 24h 超时、全局事件与 ReportTo 失败测试**

```rust
#[tokio::test(start_paused = true)]
async fn watcher_timeout_is_failed() {
    let (state, _temp) = automation_test_state().await;
    let rec = start_watcher_without_events(&state).await;
    tokio::time::advance(Duration::from_secs(24*60*60 + 1)).await;
    let got = wait_for_run_status(&state, &rec.run_id, RunStatus::Failed).await;
    assert_eq!(got.note.as_deref(), Some("watch timeout"));
}

#[tokio::test]
async fn automation_events_share_global_sequence_and_needs_you_is_optional() {
    let (state, _temp) = automation_test_state().await;
    let mut rx = state.global_event_hub.subscribe();
    publish_automation_changed(&state, "a-1", "created");
    finish_sample_run(&state, ReportTo::Both).await;
    let first = rx.recv().await.unwrap();
    let second = rx.recv().await.unwrap();
    assert_eq!(first.kind, GlobalEventKind::AutomationChanged);
    assert_eq!(second.kind, GlobalEventKind::AutomationRunChanged);
    assert_eq!(second.seq, first.seq + 1);
    assert_eq!(second.data["run_id"], "target-run");
    assert_eq!(second.data["status"], "succeeded");
    assert!(state.needs_you_store.snapshot().iter().any(|e| e.kind == NeedsYouKind::AutomationResult));
}
```

另以 `ReportTo::Session` 断言没有 automation_result 通知但 history 成功，避免把通知当审计。

- [x] **Step 5: 运行确认 RED**

Run: `cargo test -p wgenty_code watcher_timeout_is_failed -- --nocapture`
Run: `cargo test -p wgenty_code automation_events_share_global_sequence_and_needs_you_is_optional -- --nocapture`
Expected: timeout/global/report_to 行为 FAIL。

- [x] **Step 6: 最小实现事件和 Needs You kind**

`DaemonState::new` 从 `app_state.paths.config_dir` 构造 `AutomationStore::new(config_dir.join("automations.json"))` 和 `RunLog::new(config_dir.join("automations/runs.jsonl"))`，不要在每次请求重建丢锁。NeedsYou 新 kind 更新 UI 类型可保留未知 kind 容忍，payload 不需要人工 resolve。finish 先持久化再广播；append 失败记录 error，不广播成功。

- [x] **Step 7: 运行 GREEN**

Run: `cargo test -p wgenty_code automations::runner::tests::watcher -- --nocapture`
Run: `cargo test -p wgenty_code daemon::global_events::tests -- --nocapture`
Run: `cargo test -p wgenty_code daemon::needs_you::tests -- --nocapture`
Expected: 所有 PASS。

- [x] **Step 8: Commit**

```bash
git add src/daemon/automations/runner.rs src/daemon/automations/handlers.rs src/daemon/global_events.rs src/daemon/state.rs src/daemon/mod.rs src/teams/needs_you_sink.rs src/daemon/needs_you.rs
git commit -m "feat(daemon): record automation terminal events and notifications"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 8: 分钟 scheduler、grace、幂等与 daemon 启动

**Files:**
- Create: `src/daemon/automations/scheduler.rs`
- Modify: `src/daemon/automations/mod.rs`
- Modify: `src/daemon/routes.rs:77-88`（router 启动后台任务处）
- Modify: `src/daemon/mod.rs`（生产启动）
- Test: `src/daemon/automations/scheduler.rs`, `tests/integration/automations_scheduler.rs`, `tests/integration/main.rs`

**Interfaces:**
- Consumes: `AutomationStore.list`、`RunLog.dedup_set`、`CronSpec.latest_due`、`execute_run`、`Scheduler::request_tick`。
- Produces: `spawn_scheduler(state: Arc<DaemonState>) -> JoinHandle<()>`（幂等启动）；`tick_at(now)` 返回本次启动的 run 数；`TickTrigger::{Startup,MinuteBoundary,WakeDetected}` 仅日志标签。
- `request_tick` 用 `tokio::sync::Notify` coalesce，不允许多个 scheduler loop；running 先落历史后 spawn execute_run。

- [x] **Step 1: 写 enabled、Now 和重复 tick 失败测试**

```rust
#[tokio::test]
async fn tick_fires_enabled_even_minutes_and_never_now() {
    let (state, _temp) = automation_test_state().await;
    insert_automation(&state, cron_automation("even", "*/2 * * * *", true)).await;
    insert_automation(&state, cron_automation("paused", "* * * * *", false)).await;
    insert_automation(&state, now_automation("once", true)).await;
    let scheduler = Scheduler::new(state.clone());
    let now = Utc.with_ymd_and_hms(2026,12,29,10,2,0).unwrap();
    assert_eq!(scheduler.tick_at(now).await.unwrap(), 1);
    assert_eq!(scheduler.tick_at(now).await.unwrap(), 0);
    let records = state.automation_runs.recent("even", 10).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].scheduled_for, now);
    assert!(state.automation_runs.recent("once", 10).await.unwrap().is_empty());
}
```

runner 用 spy 替代昂贵真实 LLM，记录 execute 调用；tick 本身已通过 `prepare_run` 持久化 running，spy 不得再写第二条 running。测试不能等网络。

- [x] **Step 2: 运行到点测试确认 RED**

Run: `cargo test -p wgenty_code tick_fires_enabled_even_minutes_and_never_now -- --nocapture`
Expected: `Scheduler` 未实现 FAIL。

- [x] **Step 3: 最小实现 tick 与 running 幂等**

每个 enabled Cron 独立 try/catch；候选 due 来自 grace 窗口最近一个，若 key 在 dedup 则跳过。非当前 UTC 分钟 due 加 `MissedCatchup`。先 `prepare_run` append `RunRecord(status=running, session_id=None)`，再 spawn `execute_run(invocation, false, automation.prompt.clone())`；执行必须复用 invocation.run_id，不得重复 append running。若 spawn 前 append 失败，记日志并继续下一 automation。

- [x] **Step 4: 写重启、grace 多 due、超窗和 wake 失败测试**

```rust
#[tokio::test]
async fn restart_dedups_by_persisted_due_key() {
    let (state, _temp) = automation_test_state().await;
    insert_automation(&state, cron_automation("restart", "* * * * *", true)).await;
    let at = Utc.with_ymd_and_hms(2026,12,29,10,2,0).unwrap();
    Scheduler::new(state.clone()).tick_at(at).await.unwrap();
    let before = state.automation_runs.recent("restart", 10).await.unwrap().len();
    let restarted = Scheduler::new(state.clone()); // 新 scheduler + 同一磁盘 store
    restarted.tick_at(at).await.unwrap();
    assert_eq!(state.automation_runs.recent("restart", 10).await.unwrap().len(), before);
}

#[tokio::test]
async fn grace_catches_only_latest_and_marks_it() {
    let (state, _temp) = automation_test_state().await;
    let mut a = cron_automation("daily", "0 9 * * *", true);
    a.missed_run_grace_minutes = 120;
    insert_automation(&state, a).await;
    let now = Utc.with_ymd_and_hms(2026,12,29,10,30,0).unwrap();
    Scheduler::new(state.clone()).tick_at(now).await.unwrap();
    let runs = state.automation_runs.recent("daily", 10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].scheduled_for, Utc.with_ymd_and_hms(2026,12,29,9,0,0).unwrap());
    assert!(runs[0].flags.contains(&RunFlag::MissedCatchup));
}
```

补 `*/1` 在 grace 内有多个 due 只选最新；次日（now-due>grace）不补；pause 无 run；单条 malformed cron 或 runner error 不阻断下一 enabled automation；历史含同 key 的任何 running/terminal 状态都 dedup。

- [x] **Step 5: 运行 grace 测试确认 RED**

Run: `cargo test -p wgenty_code automations::scheduler::tests -- --nocapture`
Expected: 重启/grace/超窗/pause 断言 FAIL。

- [x] **Step 6: 实现 loop 和 daemon spawn**

`spawn` 先 `request_tick()` 再 `sleep_until(next_minute_boundary)`；每轮先 drain notify。用 wall-clock due 计算，不能只用 Tokio Instant 做时区调度；若 minute sleep 延迟超过一个分钟，记 `WakeDetected` 立即 tick。`create_routers` 里只调用一次幂等 `state.start_automation_scheduler()`，现有 test router 会因此启动 scheduler，测试 tempdir 不污染 home。

- [x] **Step 7: 运行 GREEN 与启动集成测试**

Run: `cargo test -p wgenty_code automations::scheduler::tests -- --nocapture`
Expected: 所有 tick 语义 PASS。
Run: `cargo test -p wgenty_code --test integration automations_scheduler -- --nocapture`
Expected: `spawn_scheduler_is_single_and_immediate` PASS，日志/spy 证实 startup tick 与 Notify coalesce，无额外 run。

- [x] **Step 8: Commit**

```bash
git add src/daemon/automations/scheduler.rs src/daemon/automations/mod.rs src/daemon/routes.rs src/daemon/mod.rs src/daemon/state.rs tests/integration/main.rs tests/integration/automations_scheduler.rs
git commit -m "feat(daemon): schedule enabled automations with missed-run grace"
```

archived-with: 2026-12-31-automations-scheduler
---
### Task 9: AutomationService 与受保护 REST CRUD/Run/Rerun

**Files:**
- Modify: `src/daemon/automations/handlers.rs`
- Modify: `src/daemon/routes.rs`
- Modify: `src/daemon/automations/runner.rs`（Run now/Rerun 入口）
- Test: `src/daemon/automations/handlers.rs`, `tests/integration/automations_scheduler.rs`

**Interfaces:**
- Produces: `CreateAutomationRequest`、`PatchAutomationRequest`（Patch 字段 Option，含 `allow_yolo`）、`AutomationService`；HTTP handlers `list/create/get/patch/delete/run/pause/resume/runs/rerun`。
- Routes：`GET/POST /api/v1/automations`；`GET/PATCH/DELETE /api/v1/automations/:id`；`POST /:id/run|pause|resume`；`GET /:id/runs?limit=`；`POST /api/v1/automations/runs/:run_id/rerun`。全在 protected router 的 auth layer 之前注册。
- Rerun prompt 由 `rerun_prompt` 统一构造；Run now 与 Rerun 都是异步返回 running record，状态由 watcher 更新。

- [x] **Step 1: 写 CRUD、PATCH 合并和 yolo 双确认失败测试**

直接调用 service 与 router 双层断言，至少覆盖：

```rust
#[tokio::test]
async fn create_defaults_disabled_and_yolo_needs_confirmation() {
    let (state, _temp) = automation_test_state().await;
    let service = state.automation_service();
    let req = sample_create_request();
    let created = service.create(req, Actor::User).await.unwrap();
    assert!(!created.enabled);
    assert_eq!(created.permission_mode, PermissionModeSetting::Propose);
    let mut yolo = sample_create_request();
    yolo.permission_mode = Some(PermissionModeSetting::Yolo);
    yolo.allow_yolo = false;
    let err = service.create(yolo.clone(), Actor::User).await.unwrap_err();
    assert!(matches!(err, ManagementError::BadRequest(ref m) if m.contains("allow_yolo")));
    assert!(!state.automation_store.list().await.unwrap().iter().any(|a| a.permission_mode == PermissionModeSetting::Yolo));
    yolo.allow_yolo = true;
    assert_eq!(service.create(yolo, Actor::User).await.unwrap().permission_mode, PermissionModeSetting::Yolo);
}

#[tokio::test]
async fn patch_validates_merged_definition_before_write() {
    let (state, _temp) = automation_test_state().await;
    let service = state.automation_service();
    let original = service.create(sample_create_request(), Actor::User).await.unwrap();
    let patch = PatchAutomationRequest { when: Some(invalid_when()), ..Default::default() };
    assert!(matches!(service.patch(&original.id, patch).await, Err(ManagementError::BadRequest(_))));
    assert_eq!(service.store.get(&original.id).await.unwrap().unwrap().when, original.when);
    let patch = PatchAutomationRequest { permission_mode:Some(PermissionModeSetting::Yolo), allow_yolo:false, ..Default::default() };
    assert!(service.patch(&original.id, patch).await.is_err());
}
```

还要断言 invalid create 不创建文件，create `enabled` 省略=false；PATCH 改回 yolo 时必须本次 `allow_yolo=true`，即使旧定义已经 yolo，也不能用 PATCH 自动绕过。

- [x] **Step 2: 运行 CRUD/yolo 测试确认 RED**

Run: `cargo test -p wgenty_code automations::handlers::tests::create -- --nocapture`
Expected: service/request 类型未实现 FAIL。

- [x] **Step 3: 最小实现 service 与 CRUD handlers**

统一 `validate_for_actor(req, actor)`：agent 强制 actor 安全字段，user 默认 disabled；不允许 API `created_by` 覆盖。service 内先构造/合并完整 `Automation`，validate 后再 store insert/update。delete 只删定义；runs 在删除后仍可由 RunLog 按 run id 读取，普通 `:id/runs` 对不存在定义 404。`limit` 默认 200，0 返回空，超 1000 钳制 1000。

- [x] **Step 4: 写 Run now、Rerun 和 REST auth 失败测试**

```rust
#[tokio::test]
async fn manual_run_bypasses_precheck_and_rerun_preserves_schedule() {
    let (state, _temp) = automation_test_state().await;
    let mut a = sample_automation("manual");
    a.precheck = Some(Precheck { cmd: command_that_must_not_run(), timeout_secs:1 });
    state.automation_store.insert(a.clone()).await.unwrap();
    let manual = run_now(state.clone(), &a.id).await.unwrap();
    assert!(manual.flags.contains(&RunFlag::Manual));
    assert!(!precheck_marker_exists());
    let mut failed = manual.clone();
    failed.status = RunStatus::Failed;
    failed.finished_at = Some(Utc::now());
    state.automation_runs.append(&failed).await.unwrap();
    let scheduled = failed.scheduled_for;
    let rerun = rerun_run(state.clone(), &failed.run_id).await.unwrap();
    assert!(rerun.flags.contains(&RunFlag::Rerun));
    assert_eq!(rerun.scheduled_for, scheduled);
    let prompt = last_posted_prompt(&state, &rerun.session_id.unwrap());
    assert_eq!(prompt, format!("本次为补跑，原计划时间为 {}\n\n{}", scheduled.to_rfc3339(), a.prompt));
    assert!(!precheck_marker_exists());
}
```

补 cancelled 可 rerun，running/succeeded/skipped_precheck 返回 409，unknown run 404，delete 后历史仍存在；REST 无 token/wrong token →401，合法 token CRUD→2xx；`GET runs` 明确断言 `scheduled_for` 降序；create/edit/pause/resume/delete/run/rerun 事件 data 和 seq 递增。

- [x] **Step 5: 运行 Run/Rerun/auth 测试确认 RED**

Run: `cargo test -p wgenty_code automations::handlers::tests::manual -- --nocapture`
Run: `cargo test -p wgenty_code --test integration automations_scheduler -- --nocapture`
Expected: Run now/Rerun/REST 行为 FAIL。

- [x] **Step 6: 最小实现 run/rerun 与 REST**

Run now 无论 disabled 都允许手动执行，scheduled_for=Utc::now、flags={manual}、bypass=true。Rerun 从原 run 找 automation 和 scheduled_for，flags={rerun}（不必继承 manual/missed flags），bypass=true。新建 run id，不覆盖原历史。路由 `.route("/api/v1/automations/runs/:run_id/rerun", post(...))` 必须放在 `/:id` 不会吞掉的位置；axum 静态段优先仍需集成测试验证。

- [x] **Step 7: 运行 GREEN**

Run: `cargo test -p wgenty_code automations::handlers::tests -- --nocapture`
Run: `cargo test -p wgenty_code --test integration automations_scheduler -- --nocapture`
Expected: CRUD、auth、双 yolo、事件、Run/Rerun、历史排序全 PASS。

- [x] **Step 8: Commit**

```bash
git add src/daemon/automations/handlers.rs src/daemon/automations/runner.rs src/daemon/routes.rs tests/integration/automations_scheduler.rs
git commit -m "feat(daemon): expose protected automation management api"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 10: agent `automation_manage` 工具共享管理逻辑

**Files:**
- Create: `src/tools/meta/automation_manage.rs`
- Modify: `src/tools/meta/mod.rs`
- Modify: `src/tools/mod.rs`（若需要导出）
- Modify: `src/daemon/state.rs`（daemon registry 注册与 service 注入）
- Test: `src/tools/meta/automation_manage.rs`, `src/daemon/handlers/tests.rs`

**Interfaces:**
- Produces: `AutomationManageTool { service: AutomationService, state: Weak<DaemonState> }`；`Tool::name()=="automation_manage"`，`is_read_only()==false`。
- input `{ op: create|list|show|pause|resume|remove|run|runs, id?, run_id?, automation?, allow_yolo? }`；输出 `ToolOutput { output_type:"json", content, metadata }`。
- Consumes: Task 9 service，actor=`Agent`；不能复刻 cron/yolo 校验。

- [x] **Step 1: 写工具 create 强制 disabled/agent 和 is_read_only 失败测试**

```rust
#[tokio::test]
async fn agent_create_is_always_disabled_and_requires_human_enable() {
    let (state, _temp) = automation_test_state().await;
    let tool = AutomationManageTool::new(state.automation_service(), Arc::downgrade(&state));
    assert!(!tool.is_read_only());
    let out = tool.execute(json!({
        "op":"create", "automation": sample_create_json_with_enabled(true),
        "allow_yolo":false
    })).await.unwrap();
    let value: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(value["automation"]["enabled"], false);
    assert_eq!(value["automation"]["created_by"], "agent");
    assert!(value["message"].as_str().unwrap().contains("human") || value["message"].as_str().unwrap().contains("人工"));
    assert!(tool.input_schema()["properties"]["op"]["enum"].as_array().unwrap().contains(&json!("runs")));
}
```

create `permission_mode=yolo` 缺 allow_yolo 仍 400 ToolError，证明工具不能绕过 service；schema required 包含 op，run 要 id，runs 要 id，rerun 不在工具 op（spec 工具仅 create/list/show/pause/resume/remove/run/runs）。

- [x] **Step 2: 运行工具 create 测试确认 RED**

Run: `cargo test -p wgenty_code agent_create_is_always_disabled_and_requires_human_enable -- --nocapture`
Expected: tool 未实现 FAIL。

- [x] **Step 3: 最小实现 create/list/show 与错误映射**

`execute` 将 JSON 反序列化为 service 请求；只读 list/show/runs 仍保持工具整体非只读，避免 mix op 权限绕过。错误 `ToolError { message, code: Some("automation_bad_request"|"automation_not_found"|"automation_conflict"), exit_code:None }`。create 输出 message 明确“已创建但默认关闭，需人工通过 CLI/API/Web 开启”。

- [x] **Step 4: 写其余 op、注册和 Propose 审批失败测试**

```rust
#[tokio::test]
async fn tool_pause_resume_remove_run_and_runs_share_service() {
    let (state, _temp) = automation_test_state().await;
    let tool = AutomationManageTool::new(state.automation_service(), Arc::downgrade(&state));
    let created = create_disabled(&tool).await;
    let resumed = invoke(&tool, json!({"op":"resume","id":created.id})).await;
    assert_eq!(resumed["automation"]["enabled"], true);
    let paused = invoke(&tool, json!({"op":"pause","id":created.id})).await;
    assert_eq!(paused["automation"]["enabled"], false);
    assert_eq!(invoke(&tool, json!({"op":"list"})).await["automations"].as_array().unwrap().len(), 1);
    assert_eq!(invoke(&tool, json!({"op":"show","id":created.id})).await["automation"]["name"], created.name);
    invoke(&tool, json!({"op":"run","id":created.id})).await;
    assert_eq!(invoke(&tool, json!({"op":"runs","id":created.id})).await["runs"].as_array().unwrap().len(), 1);
    invoke(&tool, json!({"op":"remove","id":created.id})).await;
    assert!(state.automation_store.get(&created.id).await.unwrap().is_none());
}
```

Daemon registry 测试 `daemon_registers_automation_manage_tool` 断言 get(name).is_some；Propose 下调用 `/tools/execute` 对 `automation_manage` 返回 `permission_required`，不直接执行写操作；用既有 approval helper 放行后才 create。

- [x] **Step 5: 运行注册/op 测试确认 RED**

Run: `cargo test -p wgenty_code tool_pause_resume_remove_run_and_runs_share_service -- --nocapture`
Run: `cargo test -p wgenty_code daemon_registers_automation_manage_tool -- --nocapture`
Expected: 工具 op 未实现/未注册 FAIL。

- [x] **Step 6: 实现所有 op 并仅在 daemon registry 注入**

不要让全局 `ToolRegistry::with_project_root` 构造 `DaemonState` 循环依赖；在 `DaemonState::new` 的 `Arc::new_cyclic` registry 构建阶段注册持有 `AutomationService` 的工具，service 只依赖路径，执行 run 的 state 通过后续 `with_daemon_state(Weak<DaemonState>)` 注入。若循环约束不划算，可工具构造保存 service + `OnceLock<Weak<DaemonState>>`，路由启动后设置一次；不得 clone 整条 DaemonState。

- [x] **Step 7: 运行 GREEN**

Run: `cargo test -p wgenty_code automation_manage -- --nocapture`
Run: `cargo test -p wgenty_code daemon_registers_automation_manage_tool -- --nocapture`
Expected: 所有 op、disabled、来源、yolo、注册、Propose 审批 PASS。

- [x] **Step 8: Commit**

```bash
git add src/tools/meta/automation_manage.rs src/tools/meta/mod.rs src/tools/mod.rs src/daemon/state.rs src/daemon/handlers/tests.rs
git commit -m "feat(tools): add agent automation management tool"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 11: CLI 全子命令、cron 语法糖与唯一名称解析

**Files:**
- Create: `src/cli/automation_admin.rs`
- Modify: `src/cli/mod.rs`（`Commands::Automation`）
- Modify: `src/cli/args.rs:22-180`（dispatch）
- Modify: `src/main.rs`（non-agent command ledger 初始化分类）
- Test: `src/cli/automation_admin.rs`, `tests/integration/automations_scheduler.rs`

**Interfaces:**
- Produces: `AutomationCommands::{List,Show,Create(CreateAutomationArgs),Edit(EditAutomationArgs),Run,Pause,Resume,Remove,Runs}`；`run_automation(args, client)`；`DaemonAdminClient { base_url, token, http }` 可注入 mock HTTP。
- CLI create/edit 参数：`--name --cron|--every hourly|daily|weekdays --tz --prompt --project --worktree/--no-worktree --workspace --session --session-policy fresh|reuse --permission-mode propose|normal|yolo --allow-yolo --precheck-cmd --precheck-timeout-secs --grace-minutes --report-to session|needs-you|both`。
- list/show/runs 支持 `--json` 方便自动化验证；id 参数为 String，支持唯一 name 解析。

- [x] **Step 1: 写 clap 解析与 cron 语法糖失败测试**

```rust
#[test]
fn parses_create_and_maps_presets_to_five_field_cron() {
    for (preset, expected) in [("hourly","0 * * * *"),("daily","0 9 * * *"),("weekdays","0 9 * * 1-5")] {
        assert_eq!(every_to_cron(preset).unwrap(), expected);
    }
    let cli = Cli::try_parse_from([
        "wgenty-code","automation","create","--name","standup",
        "--every","weekdays","--tz","Asia/Shanghai","--prompt","...",
        "--project","/repo","--worktree","--session-policy","reuse",
        "--permission-mode","yolo","--allow-yolo"
    ]).unwrap();
    let Some(Commands::Automation { action: AutomationCommands::Create(args) }) = cli.command else { panic!("wrong command") };
    assert_eq!(args.every.as_deref(), Some("weekdays"));
    assert_eq!(args.permission_mode.as_deref(), Some("yolo"));
    assert!(args.allow_yolo);
}
```

`--cron` 与 `--every` 冲突；缺 prompt/name/target 组合错误；`--allow-yolo` 不自动把 mode 改 yolo；`--worktree` 与 `--no-worktree` 互斥且默认 worktree=true（安全默认）。

- [x] **Step 2: 运行 clap 测试确认 RED**

Run: `cargo test -p wgenty_code parses_create_and_maps_presets_to_five_field_cron -- --nocapture`
Expected: Commands/AutomationCommands 未定义 FAIL。

- [x] **Step 3: 最小实现 clap 和 preset 转换**

在 `Commands` 加 `Automation { #[command(subcommand)] action: AutomationCommands }`；在 args dispatch 调用 `automation_admin::run`，main 把 Automation 纳入 non_agent_cmd，避免管理命令无用初始化 LLM ledger。映射 hourly=`0 * * * *`、daily=`0 9 * * *`、weekdays=`0 9 * * 1-5`，tz 单独传，不在 core 造特殊表达式。

- [x] **Step 4: 写 HTTP 请求与唯一 name 失败测试**

用 `tests/integration/daemon_harness.rs` 的真实 router 和 reqwest client：

```rust
#[tokio::test]
async fn cli_create_resume_and_list_roundtrip() {
    let d = spawn_daemon_isolated(|_| {}).await;
    let mut out = Vec::new();
    automation_admin::execute_with_client(
        AutomationCommands::Create(sample_cli_create_args("standup")), &d.client, d.base.clone(), &mut out
    ).await.unwrap();
    automation_admin::execute_with_client(AutomationCommands::Resume { id:"standup".into() }, &d.client, d.base.clone(), &mut out).await.unwrap();
    let list = d.client.get(format!("{}/automations", d.base)).send().await.unwrap().json::<Value>().await.unwrap();
    let row = list["automations"].as_array().unwrap().iter().find(|v| v["name"] == "standup").unwrap();
    assert_eq!(row["enabled"], true);
}
```

插入两个同名 automation，resume by name 返回包含“ambiguous”与“use id”的错误且不发 POST；show/pause/remove/run/runs 同样走统一 `resolve_id`；create JSON 不含 actor 字段；edit 发 PATCH；remove 发 DELETE；`runs --limit 2` 查询字符串正确。

- [x] **Step 5: 运行 CLI HTTP 测试确认 RED**

Run: `cargo test -p wgenty_code --test integration automation_cli -- --nocapture`
Expected: CLI client/run/resolve_id 未实现 FAIL。

- [x] **Step 6: 最小实现 HTTP client、所有子命令与错误输出**

复用 `read_daemon_token` 和 discovery port；请求 bearer、3s 管理超时、非 2xx 含 response body 的 anyhow context。JSON 输出格式化稳定，table 至少 `ID NAME WHEN ENABLED LAST_RUN CREATED_BY`；list 过滤 name 时必须在唯一匹配后才能 mutate。

- [x] **Step 7: 运行 GREEN**

Run: `cargo test -p wgenty_code automation_admin -- --nocapture`
Run: `cargo test -p wgenty_code --test integration automation_cli -- --nocapture`
Expected: clap、preset、create/resume/list、重名拒绝、所有 HTTP verb 全 PASS。

- [x] **Step 8: Commit**

```bash
git add src/cli/mod.rs src/cli/args.rs src/cli/automation_admin.rs src/main.rs tests/integration/automations_scheduler.rs
git commit -m "feat(cli): add automation management commands"
```

archived-with: 2026-12-31-automations-scheduler
---
### Task 12: Web API 类型与完整客户端

**Files:**
- Modify: `web/src/api/types.ts`
- Modify: `web/src/api/client.ts`
- Test: `web/src/api/client.test.ts`

**Interfaces:**
- Produces: TS `AutomationListResponse { automations: Automation[] }`、`Automation`, `AutomationWhen`, `AutomationTarget`, `RunRecord`, `RunStatus`, `RunFlag`, `AutomationInput`, `AutomationPatch`；`DaemonClient.listAutomations/getAutomation/createAutomation/patchAutomation/deleteAutomation/runAutomation/pauseAutomation/resumeAutomation/listAutomationRuns/rerunAutomationRun`。
- `RunRecord.run_id` 是 daemon run id，类型不可与 automation id 混淆；`SessionResponse.metadata?: Record<string,unknown>` 用于来源展示。

- [x] **Step 1: 写全部 HTTP method/url/body 失败测试**

采用现有 `vi.stubGlobal("fetch", ...)`，不要 mock DaemonClient 本身：

```ts
it("uses automation endpoints and encodes ids", async () => {
  const calls: { url:string; init?:RequestInit }[] = [];
  vi.stubGlobal("fetch", vi.fn(async (input: RequestInfo|URL, init?:RequestInit) => {
    calls.push({ url:String(input), init });
    return new Response(JSON.stringify({ id:"a/1", name:"standup" }), { status:200 });
  }));
  const client = new DaemonClient("http://daemon/api/v1");
  await client.getAutomation("a/1");
  await client.pauseAutomation("a/1");
  await client.resumeAutomation("a/1");
  await client.runAutomation("a/1");
  await client.deleteAutomation("a/1");
  await client.rerunAutomationRun("run/1");
  expect(calls.map(c => new URL(c.url).pathname)).toEqual([
    "/api/v1/automations/a%2F1",
    "/api/v1/automations/a%2F1/pause",
    "/api/v1/automations/a%2F1/resume",
    "/api/v1/automations/a%2F1/run",
    "/api/v1/automations/a%2F1",
    "/api/v1/automations/runs/run%2F1/rerun",
  ]);
  expect(calls[1].init?.method).toBe("POST");
  expect(calls[4].init?.method).toBe("DELETE");
});
```

另断言 create body 保留 `allow_yolo`、enabled 省略不被前端强改 true；`listAutomationRuns("a", 2)` 为 `/automations/a/runs?limit=2`；204 delete 返回 undefined；400 body 进入 `DaemonError.status/message`。测试代理 token helper 按现有 client tests mock。

- [x] **Step 2: 运行 client 测试确认 RED**

Run: `cd web && npm test -- --run src/api/client.test.ts -t "automation"`
Expected: 方法不存在 TypeScript/test FAIL。

- [x] **Step 3: 最小实现 TS 类型和全部 client 方法**

Rust/TS 字段保持 snake_case；可选 `enabled?` 不用 `!!input.enabled` 强制写入。所有 id `encodeURIComponent`。client 只使用现有 `authedFetch/jsonOrThrow`，不复制 token 逻辑。

- [x] **Step 4: 运行 GREEN**

Run: `cd web && npm test -- --run src/api/client.test.ts`
Expected: 现有与 automation client tests 全 PASS。
Run: `cd web && npm run typecheck`
Expected: 无新 TS error。

- [x] **Step 5: Commit**

```bash
git add web/src/api/types.ts web/src/api/client.ts web/src/api/client.test.ts
git commit -m "feat(web): add automation api client types"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 13: Web Automations 面板、yolo 确认与事件刷新

**Files:**
- Create: `web/src/features/automations/AutomationsPanel.tsx`
- Create: `web/src/features/automations/AutomationForm.tsx`
- Create: `web/src/features/automations/RunHistory.tsx`
- Create: `web/src/features/automations/AutomationsPanel.test.tsx`
- Create: `web/src/features/automations/AutomationForm.test.tsx`
- Test: `web/src/features/automations/RunHistory.test.tsx`

**Interfaces:**
- Consumes: Task 12 client 方法、`wsChannel.subscribeGlobal`、`GlobalEvent { kind,data }`、`DaemonClient.loadSession`、现有 `useSessionManager`/`useUiStore`。
- Produces: `AutomationsPanel({client,onOpenSession})`；`AutomationForm({initial?,onSubmit,onCancel})`；`RunHistory({automationId,client,onRerun,onOpenSession})`。
- 表单输出 Task 12 `AutomationInput|AutomationPatch`，不自行发 HTTP；panel 负责刷新与错误展示。

- [x] **Step 1: 写列表、开关、Run now、事件刷新失败测试**

```tsx
it("renders list and refreshes from global automation events", async () => {
  const listAutomations = vi.fn()
    .mockResolvedValueOnce([automation({id:"a1",enabled:false})])
    .mockResolvedValueOnce([automation({id:"a1",enabled:true})]);
  const client = { ...automationClientStub(), listAutomations };
  render(<AutomationsPanel client={client} onOpenSession={vi.fn()} />);
  expect(await screen.findByText("standup")).toBeInTheDocument();
  expect(screen.getByText(/0 9 \* \* 1-5/)).toBeInTheDocument();
  expect(screen.getByText("Asia/Shanghai")).toBeInTheDocument();
  await userEvent.click(screen.getByRole("button", {name:"Resume standup"}));
  expect(client.resumeAutomation).toHaveBeenCalledWith("a1");
  await userEvent.click(screen.getByRole("button", {name:"Run now standup"}));
  expect(client.runAutomation).toHaveBeenCalledWith("a1");
  serverSendGlobal({seq:2,kind:"automation_changed",data:{automation_id:"a1",action:"resumed"}});
  await waitFor(() => expect(listAutomations).toHaveBeenCalledTimes(3));
  serverSendGlobal({seq:3,kind:"automation_run_changed",data:{automation_id:"a1",run_id:"r1",status:"succeeded"}});
  await waitFor(() => expect(listAutomations).toHaveBeenCalledTimes(4));
});
```

事件 seq 去重：同 seq 重发不重复 fetch；断线重连先重新 list，subscribe cleanup 不泄漏。列表还显示 target、last_run_at、created_by；空态、error 文案具体。

- [x] **Step 2: 运行面板测试确认 RED**

Run: `cd web && npm test -- --run src/features/automations/AutomationsPanel.test.tsx`
Expected: component 不存在 FAIL。

- [x] **Step 3: 最小实现列表与事件订阅**

使用现有 Button/Tailwind 风格；无新依赖。enabled toggle 调 pause/resume 后重取，不以本地猜测为权威。Run now 展示返回 run id 或 error。global 事件仅对 automation kinds 触发 list refresh，history 由选中 id 过滤。

- [x] **Step 4: 写表单双 yolo、编辑合并与历史失败测试**

```tsx
it("requires separate confirmation for yolo on create and edit", async () => {
  const onSubmit = vi.fn();
  render(<AutomationForm onSubmit={onSubmit} onCancel={vi.fn()} />);
  await userEvent.selectOptions(screen.getByLabelText("Permission mode"), "yolo");
  await userEvent.click(screen.getByRole("button", {name:"Create automation"}));
  expect(onSubmit).not.toHaveBeenCalled();
  expect(screen.getByRole("alert")).toHaveTextContent(/confirm.*yolo/i);
  await userEvent.click(screen.getByLabelText("I understand yolo allows unattended writes"));
  await userEvent.click(screen.getByRole("button", {name:"Create automation"}));
  expect(onSubmit).toHaveBeenCalledWith(expect.objectContaining({permission_mode:"yolo",allow_yolo:true,enabled:false}));
});

it("shows descending run history and only reruns failed or cancelled", async () => {
  const client = automationClientStub();
  client.listAutomationRuns.mockResolvedValue([run({run_id:"new",scheduled_for:"2026-12-29T09:00:00Z",status:"failed",flags:["missed_catchup"],note:"boom"})]);
  render(<RunHistory automationId="a1" client={client} onRerun={vi.fn()} onOpenSession={vi.fn()} />);
  expect(await screen.findByText("missed_catchup")).toBeInTheDocument();
  expect(screen.getByText("boom")).toBeInTheDocument();
  expect(screen.getByRole("button", {name:"Rerun run new"})).toBeEnabled();
  await userEvent.click(screen.getByRole("link", {name:/Open session/}));
  expect(client.loadSession).toHaveBeenCalledWith("s-1");
});
```

表单必须包括 name/cron/tz/prompt/target/session policy/report_to/precheck/grace/mode/enabled；创建初始 enabled=false，但用户可明确勾选；编辑 non-yolo→yolo 同样双确认。cron 前端只做非空与五字段辅助校验，权威 IANA/cron 校验仍在 daemon；API 400 显示字段错误。成功的 run 不显示 enabled Rerun，failed/cancelled 才显示；history 显示 worktree_path、note、flags、session link。

- [x] **Step 5: 运行表单/历史测试确认 RED**

Run: `cd web && npm test -- --run src/features/automations/AutomationForm.test.tsx src/features/automations/RunHistory.test.tsx`
Expected: 组件不存在或双确认 FAIL。

- [x] **Step 6: 最小实现表单与历史**

表单用 controlled state，submit 构造完整 create 或仅修改字段 patch；勾选 yolo confirmation 时 `allow_yolo=true`，其他 mode 为 false；切换离开 yolo 清空确认。不要在前端实现 IANA/DST 算法。RunHistory 调 `listAutomationRuns(id)` 并消费 `automation_run_changed` 刷新；Rerun 调 `rerunAutomationRun(run_id)`，失败只显示 error，不伪造成功。

- [x] **Step 7: 运行 GREEN**

Run: `cd web && npm test -- --run src/features/automations`
Expected: 列表、开关、Run now、事件、表单、历史、Rerun 全 PASS。
Run: `cd web && npm run typecheck`
Expected: 无 error。

- [x] **Step 8: Commit**

```bash
git add web/src/features/automations
git commit -m "feat(web): add automation management panel"
```

archived-with: 2026-12-31-automations-scheduler
---

### Task 14: Web 真实导航与自动化 session 来源展示

**Files:**
- Modify: `web/src/state/uiStore.ts:53-139`
- Modify: `web/src/components/layout/AppTopbar.tsx`
- Modify: `web/src/App.tsx:76-139,506-599`
- Modify: `web/src/features/panels/SessionsPanel.tsx`, `web/src/features/sessions/ProjectTree.tsx`
- Create: `web/src/features/sessions/openSession.ts`
- Modify: `web/src/components/layout/AppTopbar.test.tsx`, `web/src/App.welcome.test.tsx`
- Test: `web/src/features/sessions/openSession.test.tsx`

**Interfaces:**
- Produces: `automationsPageOpen`, `setAutomationsPageOpen`, `toggleAutomationsPage`；全局页互斥函数 `openGlobalPage("usage"|"tool-metrics"|"automations"|null)`；hash `#/automations`。
- `openDaemonSession(client, info)` 统一 SessionsPanel/ProjectTree/App 的 restore helper，保留 message hydration、usage、project/worktree，metadata 派生 `automationLabel(session)`。
- 不把 Automations 错塞到 LeftSidebar；真实全局导航在 AppTopbar，面板渲染在 App main。

- [x] **Step 1: 写导航互斥和 deep-link 失败测试**

```tsx
it("opens #/automations from topbar and closes other global pages", async () => {
  render(<AppTopbar />);
  useUiStore.getState().setUsagePageOpen(true);
  await userEvent.click(screen.getByRole("button", {name:"Automations"}));
  const s = useUiStore.getState();
  expect(s.automationsPageOpen).toBe(true);
  expect(s.usagePageOpen).toBe(false);
  expect(s.toolMetricsPageOpen).toBe(false);
  expect(window.location.hash).toBe("#/automations");
});
```

App 测试在 hash 初始 `#/automations` 时找 `AutomationsPanel` testid，usage hash 时不渲染 automations；关闭回 chat 清理 hash；Back/Forward hashchange 工作；Composer/PermissionModal/TodoPill 在 automations 全局页隐藏，与 usage/tool-metrics 一致。

- [x] **Step 2: 运行导航测试确认 RED**

Run: `cd web && npm test -- --run src/components/layout/AppTopbar.test.tsx src/App.welcome.test.tsx -t "automation"`
Expected: 缺少 button/store state/panel FAIL。

- [x] **Step 3: 最小实现 hash 导航与 App 分支**

用 CalendarClock lucide 图标；uiStore 三页互斥，App 中目标 hash priority 明确，既有 usage/tool-metrics 行为不回归。import Task 13 panel，onClose 调 `setAutomationsPageOpen(false)`，隐藏条件加 `!automationsPageOpen`。

- [x] **Step 4: 写自动化 session 可打开及来源展示失败测试**

```tsx
it("opens automation session with name and trigger time", async () => {
  const info = sessionInfo({id:"s-auto"});
  const full = sessionResponse({id:"s-auto",metadata:{
    origin:"automation", automation_id:"a-1", automation_name:"standup",
    triggered_at:"2026-12-29T09:00:00Z"
  }});
  const client = sessionClientStub(full);
  await openDaemonSession(client, info);
  const entry = useSessionManager.getState().entries["s-auto"];
  expect(entry.automation).toEqual({name:"standup",triggeredAt:"2026-12-29T09:00:00Z"});
  render(<SessionOriginLabel sessionId="s-auto" />);
  expect(screen.getByText(/Automation: standup/)).toBeInTheDocument();
  expect(screen.getByText(/2026-12-29T09:00:00Z/)).toBeInTheDocument();
  expect(entry.store.getState().messages.length).toBe(full.messages.length);
});
```

补 metadata 缺字段/未知额外字段不报错、普通 session 不显示 Automation badge；TUI session response 反序列化同样接受 metadata。历史 events 继续使用 `runSessionTurn/observeDaemonRun`，不新增自动化专用 run channel。

- [x] **Step 5: 运行来源测试确认 RED**

Run: `cd web && npm test -- --run src/features/sessions/openSession.test.tsx`
Run: `cargo test -p wgenty_code session_response -- --nocapture`
Expected: metadata/label helper 不存在 FAIL。

- [x] **Step 6: 最小实现共享 restore 与来源展示**

将 SessionsPanel 和 ProjectTree 重复 restore 收敛到 `openDaemonSession`，App bootstrap 可保留性能优化但调用相同 metadata mapper。在 `SessionEntry` 增加可选 automation 展示字段；在 ChatView header 或 SessionTabBar 的已有标题区域显示 `Automation: <name> · <triggered_at>`，不要新增全局 run 状态。TUI 对应打开路径在 session title/status 区显示相同 metadata，未知字段安全忽略。

- [x] **Step 7: 运行 GREEN**

Run: `cd web && npm test -- --run src/components/layout/AppTopbar.test.tsx src/App.welcome.test.tsx src/features/sessions/openSession.test.tsx src/features/panels/SessionsPanel.test.tsx src/features/sessions/ProjectTree.test.tsx`
Expected: 导航和 session 兼容全 PASS。
Run: `cargo test -p wgenty_code session -- --nocapture`
Expected: Rust session metadata 反序列化 PASS。

- [x] **Step 8: Commit**

```bash
git add web/src/state/uiStore.ts web/src/components/layout/AppTopbar.tsx web/src/App.tsx web/src/features/panels/SessionsPanel.tsx web/src/features/sessions/ProjectTree.tsx web/src/features/sessions/openSession.ts web/src/components/layout/AppTopbar.test.tsx web/src/App.welcome.test.tsx src/daemon/models.rs src/tui/app/server_side.rs
git commit -m "feat(web): integrate automation navigation and session origins"
```

archived-with: 2026-12-31-automations-scheduler
---
### Task 15: 真实端到端流程、双 TUI 回归与发布文档

**Files:**
- Modify: `tests/integration/automations_scheduler.rs`, `tests/integration/main.rs`
- Create: `docs/AUTOMATIONS.md`
- Modify: `docs/API.md`, `CHANGELOG.md`, `openspec/changes/automations-scheduler/tasks.md`
- Modify: `Cargo.lock`（仅最终 build 自动变化时）
- Test: 既有 `src/tui/app/server_side.rs`、`src/daemon/run_loop.rs`、Web tests

**Interfaces:**
- Consumes: 所有前序任务；不新增产品接口。
- Produces: 可执行验收脚本断言与文档，以及 release 二进制大小记录。

- [x] **Step 1: 写端到端 cron→resume→run→pause 失败集成测试**

测试不走真实 LLM：用注入的 runner spy 完成 `post_run` 后发布目标 run_id 的 `TurnDone`，真实路径覆盖 CLI→HTTP→store→scheduler→worktree→session→mode→history。核心断言必须如下：

```rust
#[tokio::test]
async fn automation_end_to_end_create_resume_run_pause() {
    let d = spawn_daemon_isolated(|_| {}).await;
    let created = cli_create_json(&d, "standup", "weekdays", "Asia/Shanghai", "summarize").await;
    assert_eq!(created["enabled"], false);
    cli_resume(&d, created["id"].as_str().unwrap()).await;
    set_due_cron_for_test(&d, &created, "* * * * *").await;
    let run = wait_for_one_run(&d, created["id"].as_str().unwrap()).await;
    assert!(run["session_id"].as_str().is_some());
    assert_eq!(run["flags"], json!([]));
    let session = get_session(&d, run["session_id"].as_str().unwrap()).await;
    assert_eq!(session["metadata"]["origin"], "automation");
    assert_eq!(session["permission_override"]["root_mode"], "propose");
    publish_turn_done_for_run(&d, &run).await;
    let done = wait_for_status(&d, &run, "succeeded").await;
    assert!(done["finished_at"].is_string());
    cli_pause(&d, created["id"].as_str().unwrap()).await;
    advance_one_minute_and_tick(&d).await;
    assert_eq!(count_runs(&d, created["id"].as_str().unwrap()).await, 1);
}
```

另在同一 e2e 或相邻测试覆盖：Repo worktree 分支/非 git fallback、precheck exit 1 无 session、Run now 不执行 precheck、failed Rerun 的 scheduled_for 与中文首行、daemon restart 不重复、删除定义历史保留。要求步骤输出 JSON snapshot，不能只断言函数没报错。

- [x] **Step 2: 运行 e2e 验收并定位任何 wiring 缺口**

Run: `cargo test -p wgenty_code --test integration automation_end_to_end_create_resume_run_pause -- --nocapture`
Expected: 若前序任务均忠实完成则此用例直接 PASS，作为跨模块 GREEN 验收；若失败，按 systematic-debugging 定位真实 wiring 缺口，最小修复后重跑。不得为制造 RED 故意破坏生产代码，也不得用 mock 屏蔽生产路径；TDD 的 RED 已在各前序任务捕获。

- [x] **Step 3: 最小修复 e2e 并补双模式回归**

对 `daemon-session-orchestration` 的每个场景映射到已有测试并运行：
- 默认 server-side 与 status：`src/tui/app/server_side.rs` / `src/tui/app/turn.rs` 的默认 loop 测试；
- `agent.client_side_loop=true` 与 `/server-side OFF`：现有 loop 选择测试；
- server-side `/undo`、plan 阻写、subagent 面板：现有 checkpoint/permission/subagent integration tests；
- 自动化 session metadata：Task 14。

如果任一场景没有测试，新增具体行为测试，不得只写“人工回归”：
```rust
#[test]
fn automation_change_does_not_change_tui_loop_defaults() {
    let default = App::new(test_client(), "s-1".into(), test_settings_handle(None));
    assert!(default.server_side_loop);
    let client_side = App::new(test_client(), "s-2".into(), test_settings_handle(Some(true)));
    assert!(!client_side.server_side_loop);
}
```

- [x] **Step 4: 运行完整回归确认 GREEN**

Run: `cargo test -p wgenty_code --test integration automations_scheduler -- --nocapture`
Run: `cargo test -p wgenty_code tui::app::server_side -- --nocapture`
Run: `cargo test -p wgenty_code tui::app::turn -- --nocapture`
Run: `cargo test -p wgenty_code --test integration daemon_subagent_scope -- --nocapture`
Expected: 所有 PASS；client-side/server-side、undo/plan/subagent 无行为变化。

- [x] **Step 5: 写文档与更新 tasks**

`docs/API.md` 列全部 REST、请求/响应示例、错误 400/401/404/409/429、event data 和 0600 文件。`docs/AUTOMATIONS.md` 写：
```bash
wgenty-code automation create --name standup --every weekdays --tz Asia/Shanghai --prompt "..." --project /repo --worktree
wgenty-code automation resume standup
wgenty-code automation run standup
wgenty-code automation runs standup --limit 20 --json
```
明确默认 disabled/Propose/独立 worktree、yolo 双字段、precheck guardian、Run/Rerun bypass、FIFO queue、grace、历史保留、NeedsYou 可选、无 webhook/RRULE。CHANGELOG 写 `feat(daemon): automation scheduler with cron, precheck, missed-run grace and run history`。勾选 OpenSpec tasks 仅对真实完成项，未完成的发布门不能提前打勾。

- [x] **Step 6: 全量质量门与 release 大小检查**

Run（逐项零 error）:
```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
(cd web && npm test -- --run)
(cd web && npm run typecheck)
openspec validate automations-scheduler --strict
cargo build --release
python3 - <<'PY'
from pathlib import Path
p=Path('target/release/wgenty-code')
size=p.stat().st_size
baseline=31_790_384
delta=size-baseline
print(f'baseline={baseline} current={size} delta={delta} bytes limit=512000')
assert delta <= 512_000, 'binary exceeds 500KiB budget; return to OpenSpec design D1'
PY
```

同时执行 `time ./target/release/wgenty-code --version`，记录启动增量≤5%；无法在无干净基线进程时比较，只能报告测量值，不能捏造百分比。跨平台编译至少 `cargo check --no-default-features --features daemon`，Unix 权限测试 `#[cfg(unix)]`、Windows rename 分支不能仅靠 Unix 验证宣称已测试。

- [x] **Step 7: 提交文档和验收修复**

```bash
git add docs/API.md docs/AUTOMATIONS.md CHANGELOG.md openspec/changes/automations-scheduler/tasks.md tests/integration/main.rs tests/integration/automations_scheduler.rs Cargo.lock
git commit -m "docs: document automation scheduler and release verification"
```

archived-with: 2026-12-31-automations-scheduler
---

## Canonical Spec 场景覆盖表

| Canonical 场景 | 覆盖任务与断言 |
|---|---|
| 创建默认关闭 | T1 默认值 serde；T9 API disabled；T10 agent 强制 disabled；T8 pause/disabled tick 不触发 |
| 时区解析/跨 DST 09:00 | T1 `new_york_dst_keeps_nine_am_wall_clock` 71h + Shanghai weekday UTC |
| 非法 cron/tz 400 且不写 | T1 字段错误；T9 service/API patch 合并与文件不变 |
| 到点触发 `*/2` | T8 enabled even minutes、Now 不扫描 |
| 重启不重复 | T2 dedup 1000 尾窗；T8 `restart_dedups_by_persisted_due_key` |
| 默认新 worktree 并绑定 | T6 同 daemon run id 的 branch/worktree/session |
| worktree 失败回退 | T6 非 git project 主目录 + `worktree_fallback` |
| Reuse 与忙时 FIFO | T4 supplied run id 保留；T6 `reuse_busy_session_queues_under_same_run_id` |
| 默认 Propose 且写工具审批 | T1 默认；T6 session override + `/tools/execute` permission_required |
| Yolo 双确认 | T9 create/PATCH 合并无文件；T10 工具不可绕过；T13 Web checkbox |
| precheck 非零跳过 | T5 trusted context/workdir/hook/非零；T15 e2e 无 session |
| precheck 超时/拒绝/错误 | T5 timeout/hook_blocked/execution_error 全 skipped |
| 错过补跑与 grace 内只补最近 | T8 09:00→10:30 + `missed_catchup`；多 due 仅最新 |
| 超 grace 不补 | T8 次日不触发历史旧 due |
| 成功历史与 run_id 过滤 | T2 JSONL 最新终态；T7 previous event 被忽略后 target succeeded |
| done/error/cancel/24h | T4 取消 reason；T7 terminal mapping 和 watch timeout |
| 历史按 scheduled_for 降序 | T2 recent；T9 API runs；T13 RunHistory |
| CLI create/resume/list | T11 真实 router roundtrip + 重名解析 |
| agent create disabled 提示人工 | T10 actor 强制 + message |
| Run now manual 绕过 precheck | T9 manual flag + precheck marker 不存在 |
| Rerun 保留 schedule 与首行说明 | T9 failed/cancelled only + `本次为补跑...` + 新 run id |
| API 所有管理入口与 bearer | T9 protected router、静态 rerun path、delete 保留历史 |
| Web 列表/开关/编辑/Run/history | T12-14 client、form、events、全局导航 |
| `AutomationChanged/RunChanged` 全局事件 | T7 seq 共享、payload；T9 CRUD/run；T13 Web refresh |
| 自动化 session 现有客户端可打开 | T3 metadata；T14 Web restore 与名称/触发时间；T15 TUI 兼容 |
| TUI 双模式、默认 server-side、OFF、undo/plan/subagent | T4/T14 不破坏；T15 逐项运行现有或新增行为测试 |
| Needs You 可选而非历史替代 | T7 ReportTo Session vs Both；history 独立存在 |
| 原子写/坏历史/失败隔离 | T2 原子旧文件保留、坏行 warn skip；T8 单 automation 错误不阻断 |
| release ≤500KiB、性能约束、跨平台 | Global Constraints + T15 精确 baseline/delta/时间/检查 |

## 实施顺序与审查门

1. T1→T2 是数据底座；T3→T4 是行为不变的执行链重构，必须先合入并审查。
2. T5→T6→T7 构成 runner 纵切面；T8 在 runner 可调用后接入 scheduler，禁止先跑一个无历史/无 watcher 的简化调度器。
3. T9 是服务/API 单一事实源；T10/T11/T12/T13 可依次消费，但每个都独立 commit 和回归。T14 导航依赖 T13 panel。
4. T15 最后整合，不得用全量测试代替前序具体断言。若二进制超限，停止发布并回到 D1；不要删除 DST 测试或改 spec 掩盖。
5. 每个任务实现者只依赖本任务的 Files/Interfaces 和 Global Constraints；相邻任务接口若必须调整，先回到本计划同步修改所有引用，再实施。
