# Proposal

## Why

前 6 个 change 让 daemon 能无人值守地跑 turn、把需要人的事留在 Needs you、按计划或 webhook 触发——但人只能在 TUI/Web 前回答。Orca 式 bot 的核心体验是"**在聊天软件里叫它，它在聊天软件里答，需要你决定的事也出现在聊天软件里**"。本 change 在 daemon 内建立可插拔的 IM connector 框架（会话映射、身份、allowlist、消息缓冲、提问/审批回传），并以 **飞书/Lark 长连接** 作为首个内置平台。已确认决策：内置框架 + 可插拔平台；首个平台飞书；allowlist 内的人即本人；thread→session 持久绑定；IM 可回答提问与审批。参考 `docs/design/2026-12-27-orca-bots-reference.md` §2.2 与 Phase C。

## What Changes

- **Connector 框架**（`src/daemon/connectors/`）：`trait ImConnector { fn name(); async fn run(self, ctx: ConnectorContext); }` + `ConnectorContext`（daemon state、`IdentityMap`、`SessionMap`、`ReplyRouter`）。框架负责：入站消息 → 身份校验（allowlist）→ 会话映射（`channel_key = <platform>:<chat_id>[:<thread_id>]` → wgenty `session_id`，首次自动 `create_session_internal` 并写 `metadata.origin = "connector:<platform>"`）→ 以 `RunRequest { queue: true }` 发起 run → 订阅该 session 的事件流，把最终文本回复经 `ConnectorContext::send_reply` 推回 IM；订阅 `trace_hub()` 把 `QuestionPending` / `PermissionPending` 渲染为 IM 交互卡片，按钮回调走既有 `POST /interactions/:id/resolve` / `POST /tools/resolve-permission`。
- **飞书 Connector**（`src/daemon/connectors/feishu.rs`）：使用飞书开放平台 **长连接（WebSocket）** 模式订阅 `im.message.receive_v1`，本机主动连出、不开放端口；以 app 身份发消息、发交互卡片（`interactive` msg_type + card action 回调经同一长连接）。
- **身份与准入**：`integrations.connectors.feishu { enabled, app_id_ref, app_secret_ref, allow_users: [open_id], allow_chats: [chat_id] | "*" }`。默认 `enabled: false`；allowlist 为空时拒绝一切；非 owner（不在 `allow_users`）的消息直接忽略并审计。`allow_users` 内的人视为本人，run 使用 owner 的权限（默认 session 模式沿用项目设置；若要更保守可在 connector 配置里指定 `permission_mode`，默认 `propose`）。
- **消息语义**：群聊需 @robot 才响应；私聊直接响应。每条 IM 消息前缀 `[asked by <name> via feishu]`（Orca "asked by" 标注）进入 session；外部内容标注 `<system-reminder>` 与 webhook 一致。长回复分段发送（飞书单条上限），代码块用 card 的 markdown 元素。
- **Slash 命令**（在 IM 内）：`/new` 新建 session、`/status` 显示当前 session 状态、`/stop` 取消当前 run、`/needs` 列出待我决定的事。其他 `/` 透传给 session。
- **审计**：`~/.wgenty-code/connectors/<platform>/inbox.jsonl` 记录每条入站消息（时间、user、chat、session、处理结果）。
- **CLI**：`wgenty-code connector status|enable|disable`；Web 面板显示连接状态与最近消息。
- **不做**：其他平台（Slack/Discord/Telegram，后续 change 各自实现 `ImConnector`）、跨主机、Orca 云中继、IM 内的 plan mode 切换。

## Capabilities

### New Capabilities

- `im-connector-framework`: 可插拔 IM connector 框架——身份 allowlist、thread→session 持久映射、回复路由、提问/审批以交互卡片回传并可回答、IM 内 slash 命令、入站审计；connector 默认关闭。
- `feishu-connector`: 飞书长连接 connector——`im.message.receive_v1` 订阅、以 app 身份回复、卡片交互回调、@机器人触发、分段发送。

### Modified Capabilities

- `needs-you-inbox`: 「Clients can act on inbox items」补充——IM connector 也是合法客户端：IM 上的回答与 TUI/Web 回答等价（同一 resolve 端点、同一 409 语义）。（核心收件箱由 `needs-you-core` change 交付，本 change 依赖其端点与事件。）
- `server-interaction-tools`: 「Interaction prompt push via trace SSE」补充——connector 订阅 `trace_hub` 收到提问/审批并渲染为 IM 卡片是受支持的消费方式（已有端点不变）。
- `daemon-session-orchestration`: 「向后兼容」补充——connector 创建的 session 带 `origin: "connector:<platform>"` 元数据，走与手动 session 完全相同的 run/events 路径。

## Impact

- **后端**：新增 `src/daemon/connectors/{mod,context,identity,session_map,reply,commands,audit,feishu}.rs`；`src/daemon/state.rs` 在 `DaemonState::new` 后按配置 `spawn` 已启用的 connector；`src/config` 新增 `integrations.connectors.feishu`；`src/cli/connector_admin.rs` + `args.rs` 新增 `Commands::Connector`。
- **依赖**：飞书长连接需要 WebSocket 客户端（`tokio-tungstenite` 已在可选依赖中，需在 `daemon` feature 启用或新增 feature `connector-feishu`）与 JSON（已有）。不引入飞书官方 SDK（Rust 无官方 SDK；长连接协议为 WSS + JSON 帧，自实现握手与心跳）。见 design D2。
- **密钥**：`app_id_ref` / `app_secret_ref` 复用 #6 的 `env:` / `file:` 间接引用（`~/.wgenty-code/secrets/`，0600）。
- **安全**：默认关闭；allowlist 空拒绝一切；非 allowlist 消息不触发任何 run；connector 内所有出站消息只发往已映射的 chat；IM 里的权限审批只对 allowlist 内的人开放（因为 = 本人）。
- **风险**：长连接协议细节（握手、心跳、重连、事件 ACK）需对照飞书文档实现并在 tasks 中用假服务器测试；网络抖动时重连退避。
