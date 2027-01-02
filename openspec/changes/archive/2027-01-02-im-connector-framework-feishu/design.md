# Design

## Context

见 proposal.md「Why」。与实现直接相关的现状：

- **daemon 内长连接任务的样板**：`ws_push.rs`（服务端 WS）、`background_continuation_scheduler`、`spawn_discovery_writer`、`spawn_mcp_startup_connect`——都是 `DaemonState::new` 后 `tokio::spawn` 的模式。
- **session/run 内部函数**：`automations-scheduler` 抽出 `create_session_internal` / `set_session_mode_internal` / `bind_worktree_internal`，`post_run` 内部实现（`queue: true`）；本 change 直接复用。
- **提问/审批推送**：`trace_hub()`（`teams/trace_sink.rs`）是 `broadcast::Sender<TraceEvent>`，`TraceEventKind::{QuestionPending, QuestionResolved, PermissionPending, PermissionResolved}`，载荷在 `question: Option<QuestionPayload>` / `permission: Option<StructuredApproval>`。TUI/Web 已经消费它。
- **回答端点**：`POST /interactions/:id/resolve`、`POST /tools/resolve-permission`（受保护，bearer）。connector 在进程内可直接调用 handler 的内部函数，不必走 HTTP。
- **session 事件流**：`subscribe_session_events`（`run_loop.rs`）可订阅某 session 的 `SessionEvent`，`TurnDone` 带最终文本、`TurnError` 带错误。
- **依赖**：`tokio-tungstenite 0.24`（dev-dep，`connect` + `handshake`）；`reqwest` 已有（可用于取 tenant token 等 HTTP 调用，若长连接方案不需要则不用）；`serde_json` 已有。
- **feature**：`daemon` feature 已是默认；按 AGENTS.md 新功能用 feature flag，新增 `connector-feishu`，**默认开启**（否则用户装了默认版本无法用），但编译开关存在以便裁剪。
- **密钥引用**：复用 `automation-event-triggers` 的 `resolve_ref(env:|file:)`（若该 change 未先落地，本 change 自行实现同一语义的小函数并注明后续合并）。

## Goals / Non-Goals

**Goals:**
- 框架与平台解耦：新增平台 = 实现一个 trait + 注册，不碰 session/权限/Needs you 逻辑。
- IM 上的一切回答都走既有端点，不产生第二套审批语义。
- 默认关闭、allowlist 空拒绝、无新开放端口。

**Non-Goals:**
- 其他平台、跨主机、Orca 云中继。
- IM 内切换 plan mode / 模型。
- 富文本编辑、文件上传（首版只处理文本消息）。
- 多用户多身份。

## Decisions

### D1. `ImConnector` trait + `ConnectorContext`，框架拥有全部横切逻辑

**选择**：
```rust
#[async_trait]
pub trait ImConnector: Send + Sync + 'static {
    fn platform(&self) -> &'static str;
    async fn run(self: Arc<Self>, ctx: ConnectorContext);
}
pub struct ConnectorContext {
    state: Arc<DaemonState>,
    identity: Arc<IdentityMap>,     // platform → allowlist, display name cache
    sessions: Arc<SessionMap>,      // channel_key → session_id (sessions.json)
    audit: Arc<ConnectorAudit>,     // inbox.jsonl
}
impl ConnectorContext {
    pub async fn handle_inbound(&self, msg: InboundMessage) -> InboundOutcome; // allowlist → command → session map → run
    pub async fn send_reply(&self, channel: &ChannelRef, text: &str) -> Result<()>; // 由 trait 实现者提供的 sender 回调
    pub fn subscribe_trace(&self) -> broadcast::Receiver<TraceEvent>;
    pub async fn resolve_question(&self, id, answer) -> Result<ResolveOutcome>;   // 进程内调用 handler 内部函数
    pub async fn resolve_permission(&self, id, approved) -> Result<ResolveOutcome>;
}
pub struct InboundMessage { platform, user_id, user_name, chat_id, thread_id: Option<String>, text, mentions_bot: bool, is_group }
```
平台实现只做：连接管理、协议编解码、把平台事件转成 `InboundMessage` 交给 `ctx.handle_inbound`、把 `send_reply`/卡片渲染落到平台 API。**回复路由**：`handle_inbound` 在 `post_run` 后 spawn 一个 per-run watcher（订阅 session 事件），`TurnDone` → `ctx.send_reply`。卡片：`spawn_card_pump(ctx)` 一个任务订阅 `trace_hub`，按 `session_id → channel_ref` 反查映射，渲染回调由平台实现提供（`CardRenderer` trait 或 `ctx` 持有 `Arc<dyn CardSink>`）。

**理由**：横切逻辑（身份、映射、审计、回答）只写一次；新平台只写协议层。

**备选**：*每个平台独立实现全部逻辑*。否决：重复且易漂移。

### D2. 飞书长连接自实现，不引入 SDK；放 `connector-feishu` feature 后

**选择**：`tokio-tungstenite` 从 dev-dep 提升为可选依赖 `dep:tokio-tungstenite`，新 feature `connector-feishu = ["dep:tokio-tungstenite"]`，并加入 `default`。握手流程：`GET https://open.feishu.cn/callback/ws/endpoint`（app_id + app_secret + AppID 头）→ 返回 `Endpoint` + `PingInterval` → WSS 连接 → 定期 ping → 收 `im.message.receive_v1` 等 JSON 帧（`{ schema, header: { event_id, event_type, token }, event: {...} }`），需回 ACK。卡片回调：用卡片"回调交互"时飞书把 `card.action.trigger` 经同一长连接下发。具体字段以飞书文档为准，tasks 中要求对照文档写集成测试用假 WSS 服务器。

**理由**：Rust 无飞书官方 SDK；长连接协议是简单的 JSON over WSS；`tokio-tungstenite` 已在依赖树。

**备选**：*HTTP webhook 模式*。否决：需公网地址或内网穿透，与 Orca "无需开放端口"的核心优势相悖。

### D3. 身份 = allowlist 内的人即本人；connector 可指定 session 模式默认 `propose`

**选择**：`integrations.connectors.feishu.permission_mode: Option<RootPermissionMode>`，默认 `propose`（更保守：IM 里发起的写操作都要在 IM/TUI/Web 审批）。allowlist 用户的消息直接以 owner 身份进 session。`[asked by <name> via feishu]` 前缀让 agent 知道来源。

**理由**：决策 C；默认 propose 符合 Orca "对外可问的 bot 改为 Ask for approval" 的建议，且与 #3 衔接。

### D4. 回答走进程内 handler 内部函数，不走 HTTP

**选择**：从 `resolve_interaction` / `resolve_subagent_permission` handler 抽出 `resolve_interaction_internal(state, id, answer)` / `resolve_permission_internal(state, id, approved, always)`，handler 与 connector 共用。connector 持有 `Arc<DaemonState>`。

**理由**：同进程自调用 HTTP 需要 token、端口、超时处理，多余；且 integration test 更直接。

### D5. 映射与审计存储

`sessions.json`：`{ "<platform>:<chat_id>[:<thread_id>]": { session_id, created_at, last_used_at } }`，0600 原子写。`inbox.jsonl`：追加写。目录 `~/.wgenty-code/connectors/<platform>/`。

### D6. 卡片按钮 → 回调 → 端点 → 更新卡片

按钮 value 携带 `{"request_id","kind":"question|permission","value"}`；`card.action.trigger` 到达后 connector 调 `ctx.resolve_*`；按结果更新卡片（`ResolveOutcome::{Resolved, AlreadyResolved, Unknown}` → 文案）。

### D7. 回复分块策略

按段落优先（`\n\n`）切，单块 > 4000 字符再按行切；代码块整体不切，超长代码块单独一条。

## Risks / Trade-offs

- [长连接协议细节与飞书文档不一致导致连不上] → tasks 中先用假 WSS 服务器覆盖握手/ACK/ping；真机联调作为手动验证项并记录。
- [`connector-feishu` 默认开启增加二进制体积] → `tokio-tungstenite` 已在 dev 依赖树，release 构建实测增量约 +1.1MB（37.78MB → 38.92MB）；已确认接受该增量，feature 留在 `default`（可用 `--no-default-features --features "i18n daemon bundled-skills"` 排除）。
- [IM 里的审批卡片被 allowlist 内的人误点] → 他们 = 本人（决策 C）；卡片文案包含完整 `human_summary`；所有回答进审计。
- [群聊里 bot 回复泄露敏感内容] → 回复只发到原 chat；`allow_chats` 控制哪些群可用；文档提醒不要把 bot 拉进大群。
- [长回复分块乱序] → 串行发送，等待上一条 ack 再发下一条。
- [映射文件损坏] → 加载失败时 `warn` 并从空映射开始（不丢 session，只是需 `/new`）。

## Migration Plan

- 无迁移；默认关闭。
- 回滚：关闭 `enabled`；卸载 feature 需重新编译。

## Open Questions

- 飞书卡片回调是否必须开启"卡片回调"配置并在开发者后台勾选长连接模式——属部署细节，在文档中说明，不影响设计。
