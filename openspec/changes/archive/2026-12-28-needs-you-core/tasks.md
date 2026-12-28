# Tasks

## 1. 存储与 sink trait

- [x] 1.1 新增 `src/teams/needs_you_sink.rs`：`pub struct NeedsYouEntry { id, kind: NeedsYouKind, session_id, project, summary, payload: serde_json::Value, status: NeedsYouStatus, created_at: DateTime<Utc>, resolved_at: Option<DateTime<Utc>>, resolution: Option<serde_json::Value> }`（serde）与 `pub trait NeedsYouSink: Send + Sync { fn on_pending(&self, entry: NeedsYouEntry); fn on_resolved(&self, id: &str, resolution: &serde_json::Value); fn on_pruned(&self, id: &str); }`；在 `teams/mod.rs` 导出。验证：`cargo check` 通过；`NeedsYouEntry` serde 往返单测。
- [x] 1.2 新增 `src/daemon/needs_you.rs`：`NeedsYouStore`（`Arc<RwLock<Vec<NeedsYouEntry>>>` + `path: PathBuf`），`fn new(path)`、`fn load(&self) -> Result<()>`（文件缺失视为空）、`fn upsert_pending(entry)`、`fn mark_resolved(id, resolution) -> bool`、`fn get_pending(id) -> Option<..>`、`fn list(status, session_id) -> Vec<..>`、`fn count_pending()`、`fn prune(older_than: DateTime<Utc>) -> Vec<String>`；每次变更 `write_atomic()`（同目录临时文件 0600 + `rename`）。实现 `NeedsYouSink` 并在变更后经 `global_events` 发布 `NeedsYouChanged`（hub 以 `OnceCell`/`global` 方式获取，与 `trace_hub()` 同模式）。验证：单测——`upsert_pending` 后文件存在且权限 0600、`load` 能读回；`mark_resolved` 后 `count_pending` 减一；`prune` 只删 `resolved_at < 7d` 的条目、`pending` 条目保留。

## 2. bridge 接入

- [x] 2.1 `PermissionBridge` 新增 `sink: Option<Arc<dyn NeedsYouSink>>` 与 `pub fn with_sink(mut self, sink) -> Self`；`request()`（或现有注册 pending 的入口）注册成功后调用 `sink.on_pending`（`payload` = `StructuredApproval` 序列化，`command` 截断 200 字符，`summary = human_summary`，`project` 从 approval 可得字段或空）；`resolve()` 首次 `Resolved` 时调用 `sink.on_resolved`。超时 deny 路径**不**调用 `on_resolved`（条目保留）。验证：现有 `permission_bridge` 单测不改断言通过；新增单测用 recording sink 断言 pending/resolved 各一次、超时后 sink 未收到 resolved。
- [x] 2.2 `InteractionBridge` 同样增加 `with_sink`；`request()` 注册后 `on_pending`（`payload` = `QuestionPayload`，`summary` = question 前 80 字符）；`resolve()` 首次 `Resolved` 时 `on_resolved`。验证：现有单测通过；新增 recording sink 单测。
- [x] 2.3 `DaemonState` 构造：创建 `Arc<NeedsYouStore>(~/.wgenty-code/needs-you.json)`、`load()`（失败 `tracing::warn` 不阻断启动）、注入两个 bridge；把 store 放入 `DaemonState` 供 handler 使用。验证：`cargo check`；启动集成测试：预置一个 `pending` 条目文件后启动 daemon，`GET /api/v1/needs-you` 返回该条目。

## 3. 端点与事件

- [x] 3.1 新增 `GET /api/v1/needs-you`（`Query { status: Option<pending|resolved|all>, session_id: Option<String> }`，`created_at` 降序）与 `GET /api/v1/needs-you/count`，注册到受保护路由。验证：集成测试——写入 3 条（2 pending、1 resolved）后 `status=pending` 返回 2 条、`count` 为 2、`session_id` 过滤生效、未带 token 返回 401。
- [x] 3.2 `GlobalEventKind` 新增 `NeedsYouChanged`，`GlobalEvent` 载荷含 `id / kind / status(pending|resolved|pruned) / session_id / summary`；`NeedsYouStore` 变更时发布。验证：单测——`upsert_pending` 后订阅 `global_events` hub 收到 `status == "pending"`。
- [x] 3.3 `resolve_interaction` handler：bridge 返回 `Unknown` 时查 store，若 `pending` → `mark_resolved(answer)` + 返回 200 + 排入该 session 的 steer 队列（复用 `post_steer_queued_message` 内部函数，带来源标记 `[needs-you answer]`）；store 也无 → 404。`resolve_subagent_permission` handler：同样兜底，`pending` → `mark_resolved` + 200，不排队列。验证：集成测试——预置 pending 条目、无 waiter 时 resolve 返回 200 且条目 `resolved`、队列中出现答案；对不存在 id 返回 404；对已 resolved 返回 409。
- [x] 3.4 周期清理：在现有 30s 周期任务中每 20 tick（10 分钟）调用 `prune(now - 7 days)`，每个被删 id 发 `NeedsYouChanged { status: "pruned" }`。验证：单测——预置 `resolved_at = 8d ago` 与 `1d ago` 两条，prune 后前者被删后者保留。

## 3b. 补答投递修订（verify 阶段 reopen，设计 D7）

- [x] 3b.1 `NeedsYouEntry` 新增 `delivered_at: Option<DateTime<Utc>>`（`#[serde(default)]`，旧文件可读）；所有构造点补齐；serde 往返单测覆盖 legacy 无该字段与 resolved 未投递两种情形
- [x] 3b.2 `NeedsYouStore`：`prune` 改为只删 `delivered_at` 早于保留期的条目（pending 与未投递的 resolved 永不过期）；新增 `undelivered_for_session(session_id)`（按 `resolved_at` 升序）与 `mark_delivered(ids) -> usize`（幂等、忽略未知 id、持久化一次）。单测：prune 保留 30 天前未投递条目；undelivered 按 session 过滤且排除 pending；mark_delivered 幂等且 reload 后仍为已投递；多答案按 resolved_at 排序
- [x] 3b.3 `resolve_interaction` 兜底路径移除 `enqueue_message`，响应改为 `{resolved, late, delivery: "next_turn"}`
- [x] 3b.4 `run_session_turn`：构造 `seed` 时注入该 session 全部未投递补答（`[needs-you answer] You asked earlier: … The user answered: …`，位于本轮新用户消息之前）；start save 成功后 `mark_delivered`。单测（recording upstream）：补答出现在模型输入且早于新消息、`delivered_at` 已标记、第二轮不重复注入、其他 session 的补答不泄漏
- [x] 3b.5 集成测试 `question_survives_restart_and_late_answer_is_delivered_next_turn`：断言响应 `delivery == "next_turn"`、session 队列为空、条目 `delivered_at` 为空且在 `undelivered_for_session` 中
- [x] 3b.6 delta spec（`needs-you-inbox` / `server-interaction-tools`）、proposal、design（D7）同步修订；`openspec validate --strict` 通过

<!-- §4 客户端（Web/TUI 面板）已拆分到独立 change `needs-you-clients`，不属于本 change（needs-you-core）。本 change 只交付核心存储、bridge 接入、端点与事件。 -->

## 5. 集成验证

- [x] 5.1 端到端（集成测试或手动脚本）：server-side turn 中 `ask_user_question` 阻塞 → 杀掉 daemon → 重启 → `GET /needs-you` 含该条目 → `POST /interactions/:id/resolve` 返回 200 → 条目 `resolved` → 该 session 下一 turn 的输入上下文含答案。验证：测试脚本输出每步断言通过。
- [x] 5.2 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code needs_you` / `permission_bridge` / `interaction_bridge` 全绿；`cargo test --all` 全绿。验证：命令零 error。
- [x] 5.3 `openspec validate needs-you-core --strict` 通过；`docs/API.md` 新增两个端点与事件说明；`CHANGELOG.md` 新增 `feat(daemon): persistent Needs you inbox for questions and permission approvals`。
