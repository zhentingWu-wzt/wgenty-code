## 1. 数据层：消息标识与消费回执（纯逻辑，无 UI）

- [x] 1.1 `src/teams/mailbox.rs`：`TeamMessage::Message` 新增 `#[serde(default)] id: Option<String>`；补全 6 处构造点（`team_message.rs:124,260`、`handlers/agents.rs:555`、`subagent_loop.rs:3132,3237`、`mailbox.rs:286`）；新增 `Mailbox::remove(id: &str) -> Result<bool>`（读全文件 → 过滤 `Message{id: Some(x) if x == id}` → 写临时文件 + rename 原子替换）；补单测「旧 jsonl 行无 id 可反序列化」「remove 只删目标行且保留其他行顺序」「remove 不存在的 id 返回 false」
- [x] 1.2 `src/progress.rs`：`SubagentProgress` 新增 `#[serde(default, skip_serializing_if = "Vec::is_empty")] consumed_message_ids: Vec<String>`；逐处补全 `SubagentProgress { .. }` 字面量（13 个文件，不加 `Default`）；确认 `cargo build` 通过
- [x] 1.3 `src/teams/subagent_loop.rs`：`MailboxInbox` 新增 `consumed_user_ids: Arc<Mutex<Vec<String>>>`，`drain` 开头 `clear()` 再 push 本轮 `from == "user" && id.is_some()` 的 id；`SubagentObserver` 持有同一 `Arc`，每次构造 `SubagentProgress` 时只读写入 `consumed_message_ids`（不清空，整轮携带）；`run_subagent_loop_with_permissions` 构造处共享该 `Arc`；补单测「消费两条用户消息后该轮 progress 携带两个 id」「下一轮 drain 后被新一轮覆盖」「agent 间消息（id=None / from!=user）不计入」

## 2. daemon API

- [x] 2.1 `src/daemon/handlers/agents.rs` + `src/daemon/models.rs` + `src/daemon/routes.rs`：`send_child_message` 生成 `uuid` 写入 `id`，`SendChildMessageResponse` 新增 `message_id: Option<String>`（与 Design Doc D1 一致）；新增 `DELETE /api/v1/agents/children/:capability/message/:message_id?session_id=`（capability 解析复用 `resolve_navigation_context`；调 `Mailbox::remove`；404 当 id 不存在/已消费；409 当子代理终态）；补 handler 测试「响应含 message_id」「删除后 inbox 文件不含该行」「删除已消费的 id 返回 404」
- [x] 2.2 `src/teams/trace_sink.rs`：`TraceEvent` 新增 `#[serde(default, skip_serializing_if = "Vec::is_empty")] consumed_message_ids`，`from_progress` 透传；补单测「事件 JSON 含字段且空时不序列化」
- [x] 2.3 `src/daemon/models.rs` + `src/daemon/handlers/agents.rs`：`SelfAgentResponse` / `DirectChildResponse` / `AgentDirectoryEntry` 新增 `consumed_message_ids`，`assemble_local_view` 与 `to_directory_entry` 交叉填充；补 handler 测试；**移交（Task 2 审查）**：TUI `subagent_tree.rs::replace_local`（:110/:130）从 `LocalAgentViewResponse` 构造 `SubagentProgress`，须透传 `self_view.consumed_message_ids` / `child.consumed_message_ids`，否则 local view 轮询会把 trace upsert 带来的回执归零

## 3. Web：待投递队列

- [x] 3.1 `web/src/api/types.ts` + `web/src/api/client.ts`：`sendChildMessage` 返回 `{ queued: boolean; message_id: string }`；新增 `removeChildMessage(sessionId, capability, messageId)`；`DirectChildResponse` / `SelfAgentResponse` / `AgentDirectoryEntry` 加 `consumed_message_ids?: string[]`
- [x] 3.2 `web/src/state/subagentComposerStore.ts`：新增 `pendingChildMessages: Record<string, PendingChildMessage[]>` 与 `enqueueChildMessage / removeChildMessage / markChildMessagesConsumed(agentId, ids) / clearChildMessages(agentId) -> number`；`SubagentComposerTarget` 补 `agentId`（队列键；当前只有 `targetCap`）；`SubagentDetailPanel` 的 `setTarget` 调用处传入 `nodeId`；补单测「按 agentId 隔离」「markConsumed 只移出匹配 id」「clear 返回清空数量」
- [x] 3.3 `web/src/App.tsx`：子代理路由分支改为 `sendChildMessage` 成功后 `enqueueChildMessage(agentId, {messageId, text})`，删除 `toast.success(...)`；catch 时保留错误 toast；补 `resolveComposerTarget` 相关单测不变
- [x] 3.4 `web/src/features/chat/Composer.tsx`：子代理 tab 下 pending 区块数据源切换为 `pendingChildMessages[agentId]`，文案 `N queued — 子代理下一轮读取`，隐藏「Send now」，保留 ✕（调 `removeChildMessage` + `Mailbox DELETE`，404 时也移出并提示「已被读取」）；编辑 = 文本变化且失焦时「删除 + 重发」；`Composer.test.tsx` 新增「子代理 tab 显示子代理队列 / 无 Send now / 主 tab 行为不变」
- [x] 3.5 `web/src/features/panels/SubagentDetailPanel.tsx`：poll 到 `self_view.consumed_message_ids` 非空 → `markChildMessagesConsumed`；poll 到 `terminal` 且队列非空 → `clearChildMessages` 并 `toast.info("子代理已结束，N 条消息未送达")`（这是唯一保留的 toast，终态场景）；发送 409 → `toast.error`；补 `SubagentDetailPanel.test.tsx`「消费回执移出队列项」「终态清空并提示」
- [x] 3.6 运行 `cd web && npm test` 与 `npm run lint` 确认全绿

## 4. TUI：输入模式与队列

- [x] 4.1 `src/tui/client.rs`：新增 `send_child_message(session_id, capability, content) -> anyhow::Result<String>`（复用 `send_scoped_request`，解析 `message_id`）与 `remove_child_message(session_id, capability, message_id)`；404 映射为特定错误文案「消息已被读取」
- [x] 4.2 `src/tui/app/types.rs` + `src/tui/app/mod.rs`：新增 `PendingChildMessage { message_id, text }`、`App.pending_child_messages: HashMap<String, Vec<PendingChildMessage>>`、`App.focus_input: Option<InputBox>`；`components/input.rs` 抽出 `pub fn is_submit_key(key: KeyEvent) -> bool`（Enter 无 Shift；Ctrl+J 由 textarea 处理）并让主输入框复用
- [x] 4.3 `src/tui/app/event_key.rs`：focus view 分支开头加输入模式路由（Esc 退出 / `is_submit_key` 发送 / 其余交 `textarea.input`，`Ctrl+P` `Ctrl+L` passthrough）；非输入模式下 `i` 且当前节点非终态 → 进入输入模式；补单测「输入模式下 ↑↓ 不移动 selector」「输入模式下 Esc 不关闭 focus view」「终态节点按 i 无反应」「i 进入后 textarea 收到字符」
- [x] 4.4 `src/tui/app/event.rs`：发送事件处理（`SendChildMessageRequested` → 调 client → 成功入队 / 失败 notice 且保留草稿）；trace 事件 upsert 后读 `progress.consumed_message_ids` 移出队列；节点终态且队列非空 → 清空 + notice；补单测；**移交（Task 5 审查）**：剥离逻辑须抽成共用函数，`AgentLocalView` 处理器在 `replace_local` 之后也要调用——客户端侧模式（`server_side_loop == false`）不处理 trace upsert，回执唯一来源是轮询帧
- [x] 4.5 `src/tui/app/server_side.rs`：`trace_event_to_progress` 透传 `consumed_message_ids`；补单测
- [x] 4.6 `src/tui/components/subagent_focus_view.rs`：`render` 布局改为 `[header, queue_row(0|2), input(0|n), timeline(Min), selector, help]`；队列行 `⏳ N queued — 子代理下一轮读取 · <最旧一条文本截断>`；输入模式渲染 `InputBox`，selector 边框在输入模式下不高亮；help 文案在非终态节点追加 `i 发送消息`；补渲染单测「有队列显示行 / 无队列不占行 / 输入模式显示输入框」
- [x] 4.7 删除队首（已确认 D-B，必做）：非输入模式下按 `d` 且队列非空 → 调 `remove_child_message` 删队首；404 → notice「已被读取」并移出，409 → notice error；补单测「d 删队首」「队列空时 d 无操作」

## 5. 全量验证

- [x] 5.1 `cargo fmt -- --check` 与 `cargo clippy --all-targets -- -D warnings` 零 warning
- [x] 5.2 `cargo test --all` 全绿；特别确认 `subagent_loop.rs` 的 inbox 测试（`own.drain()` / `drained[0].role == "user"` 等）与 `trace_sink` / `handlers/tests.rs` 的既有用例继续通过
- [x] 5.3 手动验证（Web）：子代理运行中发送 → Composer 上方出现队列无 toast → 子代理下一轮消费 → 队列消失且面板显示消息 → 删除一条后子代理未收到 → 子代理结束后队列清空 + 提示  （**搁置**：自动门槛 fmt/clippy/全量 cargo test/Web vitest+tsc+lint 已全部通过；手动验证需真 daemon + 运行中子代理，由用户在合并前执行，结果回填此处）
- [x] 5.4 手动验证（TUI）：focus view 按 `i` 输入 Enter → 队列行出现 → 下一轮消费 → 队列行消失 + timeline 出现消息 → Esc 退出输入模式不关 focus view → 终态节点按 `i` 无反应  （**搁置**：自动门槛 fmt/clippy/全量 cargo test/Web vitest+tsc+lint 已全部通过；手动验证需真 daemon + 运行中子代理，由用户在合并前执行，结果回填此处）
- [x] 5.5 更新 `CHANGELOG.md`（`feat(subagent): ...`）；若 `docs/` 有 subagent focus view 或 interaction 的用户文档，补「待投递队列 / i 输入模式」说明
