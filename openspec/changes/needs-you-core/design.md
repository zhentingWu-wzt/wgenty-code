# Design

## Context

见 proposal.md「Why」。与实现直接相关的现状：

- **两个 bridge、两个 resolve 端点**：`InteractionBridge`（`src/daemon/interaction_bridge.rs`，内存 `HashMap<String, PendingEntry>`，无超时，`resolved` 环形缓存 256 条用于 409）与 `PermissionBridge`（`src/teams/permission_bridge.rs`，`std::Mutex<HashMap>`，`default_timeout` 后 fail closed → deny，`resolved` 缓存 256）。端点：`POST /interactions/:id/resolve`、`POST /tools/resolve-permission`、`GET /tools/pending-permissions`。
- **依赖方向**：`teams/` 不得依赖 `daemon/`（`PermissionBridge` 文件头注释明确）。`InteractionBridge` 在 `daemon/`。
- **全局事件流**：`src/daemon/global_events.rs`，`GlobalEventKind` 枚举 + `broadcast::Sender`，`seq` 单调，"live-only、重连后重读 GET 端点"契约。
- **持久化惯例**：`~/.wgenty-code/` 下 JSON 文件（`projects.json`、`daemon.json`）；有 30s 周期清理任务与 discovery 心跳可挂清理逻辑。
- **前端**：Web 端 `web/src/hooks/usePermissionTrace.ts` 经 `trace_hub`（`/subagents/trace/stream`）收 `question_pending`/`question_resolved` 与权限事件，`GET /tools/pending-permissions` 补捞权限；TUI 经 `AppEvent::PermissionRequired` / `ServerPermissionRequired` 弹窗。
- **"补答进下一条用户输入"的现有机制**：daemon 已有 `post_steer_queued_message` / `SteerInbox`（`run_loop.rs:1155/2348`）把消息排入 session 队列，下一轮边界消费。

## Goals / Non-Goals

**Goals:**
- pending 条目在 daemon 重启后仍可见、可答。
- 提供全局读取端点与变更事件，使客户端（IM connector、TUI、Web）能"看到所有待我决定的事"，未读数实时。
- 不破坏两个 bridge 的现有阻塞/409/超时语义，不改依赖方向。

**Non-Goals:**
- 不做条目转派（Reassign）、不做跨主机聚合、不做按项目/标签筛选之外的高级检索。
- 不改变 `PermissionBridge` 超时拒绝的默认行为（无人值守 profile 属于 `unattended-permission-profile`）。
- 不做条目的"过期自动拒绝"。
- 不做 TUI/Web 客户端面板（拆分到 `needs-you-clients`）。

## Decisions

### D1. 存储为单文件 JSON `~/.wgenty-code/needs-you.json`，由新的 `NeedsYouStore` 管理

**选择**：`src/daemon/needs_you.rs` 定义 `NeedsYouEntry { id, kind, session_id, project, summary, payload: Value, status, created_at, resolved_at: Option<_>, resolution: Option<Value> }` 与 `NeedsYouStore { inner: Arc<RwLock<Vec<NeedsYouEntry>>>, path }`。提供 `upsert_pending / mark_resolved / list(filter) / count_pending / prune(ts)`；每次变更后整体写入（临时文件 → `rename`）。文件 0600。

**理由**：条目数量级为十到百，整体重写成本可忽略；与 `projects.json` 的惯例一致，不需要引入 sqlite。原子替换避免半写。

**备选**：*复用 `subagent_transcripts.db`（sqlite）*。否决：为十几个条目引入 sql 依赖与迁移不值；且 transcript 库是只追加的审计用途。

### D2. bridge 通过 `Arc<dyn NeedsYouSink>` trait 注入，`teams` 不依赖 `daemon`

**选择**：在 `src/teams/` 新增 `pub trait NeedsYouSink: Send + Sync { fn on_pending(&self, entry: NeedsYouEntry); fn on_resolved(&self, id: &str, resolution: &Value); }` 与一个 `NeedsYouEntry` 的**协议级**结构（或复用 `StructuredApproval`/`QuestionPayload` 序列化为 `payload`）。`PermissionBridge::new(timeout)` 增加 `with_sink(Arc<dyn NeedsYouSink>)`；`InteractionBridge` 同样。`daemon` 侧的 `NeedsYouStore` 实现 `NeedsYouSink`，在 `DaemonState` 构造时注入。未注入时行为与现状完全一致。

**理由**：保持 `AGENTS.md` 的模块依赖原则；两个 bridge 可单测不依赖 daemon。

**备选**：*bridge 持有 `Arc<NeedsYouStore>` 具体类型*。否决：`teams → daemon` 反向依赖。

### D3. 重启恢复 = 把 `pending` 条目"复活为可见"，不重建 oneshot 等待者

**选择**：daemon 启动时 `NeedsYouStore::load()`；不向 bridge 重新注册 waiter（旧 turn 已不存在，注册 waiter 只会让下一个无关 turn 误消费）。resolve 端点在 bridge 返回 `Unknown` 时**先查 store**：若 store 有 `pending` → `mark_resolved` + 返回 200 + 把答案经 `post_steer_queued_message` 等价路径排入该 session 队列（kind=question）；若 store 也没有 → 404。权限类补答只标记 resolved 并写入 resolution，不排入用户消息（审批对已结束的 turn 无可应用对象，但记录可审计；下一次同类请求走正常 bridge）。

**理由**：Orca 的"Needs you 可直接回答"在重启场景下的合理近似——人看到问题、给出答案、答案成为该 session 的下一条输入，agent 在新 turn 里读到。不假装能恢复旧 turn。

**备选**：*重启时重建 waiter 让旧 session 的 run 恢复*。否决：daemon 重启意味着所有 run 已终止，没有 loop 在等。

### D4. 清理挂到既有 30s 周期任务

**选择**：在 daemon 现有周期清理任务中每 N 个 tick（如每 10 分钟）调用 `store.prune(now - 7d)`。prune 后发 `NeedsYouChanged { status: "pruned" }`。

**理由**：不新开 tokio 任务。

### D5. 客户端"打开条目"复用现有弹窗（属 needs-you-clients）

**选择**：条目 `payload` 就是 `QuestionPayload` / `StructuredApproval` 的 JSON，客户端反序列化后直接推入现有弹窗 store（Web：`pushQuestion` / permissions store；TUI：构造 `AppEvent::ServerPermissionRequired` 等价事件）。回答调用现有 resolve 端点。

**理由**：零新 UI 交互路径。本 change（core）只保证 payload 可反序列化回原结构；具体面板实现拆分到 `needs-you-clients`。

### D6. `permission.command` 截断

`StructuredApproval.command` 现状为 `Option<String>`（完整命令）。写入 store 时截断到 200 字符。渲染端已能显示完整命令（实时场景来自 bridge），收件箱场景显示摘要即可；spec 已要求。

### D7. 补答投递 = 收件箱内的 `delivered_at`，由下一轮 turn 启动时注入（verify 阶段修订）

**选择**：`NeedsYouEntry` 新增 `delivered_at: Option<DateTime<Utc>>`。resolve 兜底路径只 `mark_resolved`，不再 `enqueue_message`。`run_session_turn` 在构造 `seed` 时读取 `undelivered_for_session(session_id)`（`resolved` 且 `delivered_at` 为空，按 `resolved_at` 升序），以 `[needs-you answer] You asked earlier: … The user answered: …` 的 user 消息注入到本轮新用户消息之前；start save 成功后 `mark_delivered(ids)`。`prune` 只删 `delivered_at` 早于保留期的条目。

**理由**：原 D3 让补答走 `enqueue_message` 进 session 消息队列，但该队列 (a) 深度上限 8（`MESSAGE_QUEUE_MAX_DEPTH`，为人工打字预输入设计），无人值守下一个 session 可能挂起十几条待答，队列满时补答被静默丢弃；(b) 纯内存，daemon 重启即丢——与「收件箱重启可恢复」的目标自相矛盾。收件箱条目本身已经持久化、按 `session_id` 键控、`resolution.answer` 就是答案，是最自然的待投递存储，无需第二个持久化文件。未投递条目不参与 prune，否则 7 天后 agent 还没跑过 turn 的答案会被删掉。

**备选**：*写入 `Session.metadata`*。否决：metadata 被多条路径写入，mid-run 的 session save 会把旧值写回复活已消费补答；且它不是为「列表 + 原子消费」设计的槽位。

**备选**：*仅把 `MESSAGE_QUEUE_MAX_DEPTH` 调大*。否决：只是延后问题，且不解决重启丢失。

## Risks / Trade-offs

- [`needs-you.json` 包含问题文本/工具参数，可能含代码片段或路径] → 0600；`command` 截断；文档说明该文件位置，用户可自行清理。
- [整体重写在条目多时有锁竞争] → 单进程 daemon、条目 < 1k、写频率 = bridge 事件频率（极低），`RwLock` 足够。
- [resolve 端点在 bridge `Unknown` 时查 store，可能与"真正的 404"混淆] → 仅当 store 中该 id 为 `pending` 才返回 200；否则保持 404。
- ~~[补答排队到 session 队列可能与用户正在输入的消息交错]~~ → D7 取代：补答在 turn 启动时注入 seed，不与用户输入交错；队列深度与重启丢失两个风险随之消失。
- [`PermissionBridge` 超时后条目保留，用户 later 回答却无处应用] → spec 明确为审计/可见性用途；TUI/Web 对该条目标注"原请求已超时"。

## Migration Plan

- 无需迁移；文件不存在时 store 为空。
- 回滚：删除 `needs-you.json` 即可；bridge 的 sink 注入为可选。

## Open Questions

- TUI 面板是独立 `/needs-you` 全屏面板还是状态栏下拉？本 design 取独立面板 + 状态栏计数徽标；不影响 spec。
