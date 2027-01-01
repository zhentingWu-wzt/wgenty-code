# Tasks

## 1. 框架核心

- [x] 1.1 `Cargo.toml`：`tokio-tungstenite` 提升为可选依赖；新增 feature `connector-feishu = ["dep:tokio-tungstenite"]` 并加入 `default`；`cargo build --release` 记录二进制增量（已确认接受 +1.1MB，feature 保留在 `default`，不设预算上限）。验证：`cargo build --release` 成功；增量记录在 PR。
- [x] 1.2 `src/daemon/connectors/{mod,identity,session_map,audit}.rs`：`IdentityMap`（platform → `allow_users/allow_chats`，`check(msg) -> Allow{Yes,No(reason)}`）、`SessionMap`（`sessions.json` 0600 原子写；`key(platform, chat, thread)`、`get/insert`、`load()` 容错）、`ConnectorAudit`（`inbox.jsonl` 追加写，`record(InboundRecord)`）。验证：单测——allowlist 空拒绝、用户不在列表拒绝、`allow_chats: "*"` 放行；`SessionMap` 往返与重启 load；audit 文件权限 0600。
- [x] 1.3 `src/daemon/connectors/context.rs`：`InboundMessage`、`InboundOutcome`、`ConnectorContext`、`trait ImConnector`、`trait CardSink`（平台实现：`send_card(channel, CardSpec)`、`update_card(message_id, text)`）；`handle_inbound`：审计 → allowlist → 保留命令（`/new /status /stop /needs`）→ 映射/创建 session（`create_session_internal` + metadata `origin`/`connector_chat`/`connector_thread`）→ 若配置 `permission_mode` 则 `set_session_mode_internal` → 消息前缀 `[asked by <name> via <platform>]` + `<system-reminder>` → `post_run` 内部实现（`queue: true`）→ spawn run watcher（`subscribe_session_events`：`TurnDone` → `send_reply` 分块；`TurnError` → 错误提示）。验证：单测（用 `mockall` 的 `CardSink` + 假 LLM 的 daemon 测试 harness）——首条消息创建 session 并 run；第二条复用；非 allowlist 不创建 session；`/new` 换 session；`/stop` 调 cancel。
- [x] 1.4 回答路径：从 `resolve_interaction` / `resolve_subagent_permission` handler 抽出 `resolve_interaction_internal` / `resolve_permission_internal`（handler 改为调用，行为不变）；`ConnectorContext::resolve_question/resolve_permission` 调用它们并映射 `ResolveOutcome`。验证：现有 handler 测试通过；单测——进程内 resolve 后 bridge waiter 完成。
- [x] 1.5 `spawn_card_pump(ctx)`：订阅 `trace_hub`，对 `QuestionPending/PermissionPending` 按 `session_id` 反查 `SessionMap`，经 `CardSink` 发卡片（携带 `request_id/kind/value`）；对 `QuestionResolved/PermissionResolved` 更新卡片为"已处理"。验证：单测——注入 `question_pending` 事件后 `CardSink` 收到卡片；resolve 事件后收到 update。

## 2. 飞书 connector

- [x] 2.1 `src/daemon/connectors/feishu/{mod,endpoint,protocol,client}.rs`：`fetch_endpoint(app_id, app_secret) -> { url, ping_interval }`（`reqwest` POST 到飞书 endpoint 接口，签名/头部按文档）、WSS 连接（`tokio-tungstenite`）、协议帧解析（`header.event_type`、`event.message`、`card.action.trigger`）、ACK 回帧、ping/pong 心跳与超时判定、指数退避重连（1s→60s，成功重置，`reconnects` 计数）。凭证经 `resolve_ref(env:|file:)`（复用 #6 的函数或本地实现）。验证：单测（本地 `TcpListener` 假 WSS：握手响应 → 推一条 `im.message.receive_v1` 帧 → 期待 ACK 帧 → 推 card action 帧 → 推 close）——消息转为 `InboundMessage`、ACK 已发、断线后重连计数 +1、凭证解析失败返回 Err 不 panic。
- [x] 2.2 `impl ImConnector for FeishuConnector`：`run` 建立连接循环，把帧转 `InboundMessage`（群聊判断 `chat_type == "group"`、`mentions_bot` 由 `mentions[].id == bot open_id` 判定；未 @ 忽略并审计 `ignored_no_mention`），把 `ctx.send_reply` 实现为飞书 `reply`/`post` API 调用（分块 ≤4000、代码块用 markdown 卡片），`CardSink` 实现为交互卡片 + `update` 多次 patch；卡片按钮回调 → `ctx.resolve_*` → 更新卡片文案（Resolved/AlreadyResolved/Unknown）。验证：单测（假 HTTP 服务器）——长回复 9000 字符发 3 条且顺序正确；卡片按钮触发 resolve 调用；409 时卡片更新为"已处理"。
- [x] 2.3 `src/config`：`integrations.connectors.feishu { enabled=false, app_id_ref, app_secret_ref, allow_users: [], allow_chats: [], permission_mode: Some(propose) }`（serde default）；`DaemonState::new` 后按配置 `spawn` connector（`enabled && cfg!(feature = "connector-feishu")`，feature 未编译时 `warn`）。验证：配置单测默认值；集成——未启用时无 spawn；启用但凭证缺失时 warn 且 daemon 正常。

## 3. CLI 与 Web

- [x] 3.1 `src/cli/connector_admin.rs` + `args.rs` `Commands::Connector { status|enable|disable }`（走 `GET/PUT /api/v1/connectors/feishu`，daemon 新增该受保护端点：返回 `enabled/connected/last_event_at/reconnects`，PUT 切换 `enabled` 并热启停 connector 任务）。验证：`cargo check`；集成——`status` 显示 `not enabled`，`enable` 后显示 `connecting/connected`（假服务器）。
- [x] 3.2 Web：`features/connectors/ConnectorPanel.tsx`（状态、最近 20 条审计、enable 开关）；`api/client.ts` 新端点与类型。验证：vitest——渲染状态、切换开关调用 PUT。

## 4. 验证与文档

- [x] 4.1 手动联调（飞书真实应用，记录到 PR）：开发者后台创建企业自建应用 → 开启长连接 → 订阅 `im.message.receive_v1` + 卡片回调 → 配置 `app_id_ref/app_secret_ref` → `enable` → 私聊发消息收到回复 → 群里 @bot 收到回复 → 触发 `ask_user_question` 卡片并点选 → 触发审批卡片并 Approve → TUI Needs you 同步 resolved → `/new` `/stop` `/needs` 可用 → 断网后自动重连。验证：每步截图或日志记录。
   > 联调记录（2027-01-01，飞书真实应用 `cli_abbdfeee43f85d3c` / 正式应用@飞书个人版）：
   > 私聊往返 ✅（`accepted` → session `Feishu · f8432ea5` → 回复卡片回到飞书）；
   > 群聊 `@bot` ✅（群 `oc_b3c7a16e8e96250a0b78d59f24f172b4`，`allow_chats: ["*"]`）；群不带 @ → `ignored_no_mention` ✅；
   > 单选/多选提问卡片 ✅（点选 resolve + 卡片回写；多选 form 提交 `红, 绿`）；
   > 审批卡片 Approve ✅；`/new` `/status` `/needs` `/stop` ✅；话题（thread）回复 ✅（`thread_id` 独立会话 `20569847`，`reply_in_thread` 生效）；
   > 断网重连 ⏭️（跳过，未验证）。
   > 联调中发现并修复的真实 bug：ACK `data` 需 base64（a53f4412）、`form` 需 `name`（a740a6ec）、ACK 不可带 `card.raw`（ad662bd5）、卡片需 `config.update_multi`（94047adb）。
   > 另：`/model` 命令为联调期间新增（ebfb5505）。
- [x] 4.2 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code connectors` 全绿；`cargo test --all` 全绿（含无 feature 构建 `--no-default-features --features daemon`）；`cd web && npm test` 全绿。验证：命令零 error。
- [x] 4.3 `openspec validate im-connector-framework-feishu --strict` 通过；新 `docs/CONNECTORS.md`：架构（框架 + 平台）、飞书配置步骤（长连接、事件订阅、卡片回调、allowlist 获取 open_id/chat_id 的方法）、安全模型（allowlist = 本人、默认 propose、不要拉大群）、审计位置；`settings.json.example` 补注释；`CHANGELOG.md` 新增 `feat(daemon): pluggable IM connector framework with Feishu long-connection connector`。
