# Design: subagent-message-pending-queue

## Context

动机见 proposal.md「Why」。本节只描述约束设计的技术现状。

**现状发送链路（Web）**：`App.tsx` 子代理 tab 下 `Composer.onSend` → `client.sendChildMessage()` → `toast.success(...)`。daemon `send_child_message`（`handlers/agents.rs:501`）把 `TeamMessage::Message { from: "user", ... }` 追加到 `.team/inbox/{agent_id}.jsonl`，响应 `{ queued: true }`，**没有消息标识**。

**现状消费链路**：`MailboxInbox::drain`（`subagent_loop.rs:1542`）在子代理每个 round boundary 调 `mailbox.receive_all()`，对 `from == "user"` 的消息 `wrap_steered_user_message` 后以 `user` 角色注入 history。`MailboxInbox` 只持有 `mailbox` / `name` / `cancellation` / `pending_approvals`，**不持有** progress store；progress 由 `SubagentObserver`（持有 `on_progress: ProgressCallback`）在每次 round / tool / completion 回调时整条重建 `SubagentProgress` 写出。

**现状 TUI**：focus view（`subagent_focus_view.rs`）纯只读，键位在 `event_key.rs:19-90` 全部分发后 `_ => return` 吞掉其余键；TUI 无子代理发送入口。TUI 走 `DaemonClient`（server-side 模式），`cancel_child` 展示了 capability-scoped 请求模式（`send_scoped_request`）。主输入框用 `components/input.rs::InputBox`（独立 `TextArea`，可另实例化）。

**现状两端消费 progress 的路径**：Web `SubagentDetailPanel` 3s 轮询 `LocalAgentViewResponse`（`self_view` / `children[].messages` 等）+ WS trace 事件进 `subagentTraceStore`；TUI `server_side.rs` trace 事件 → `trace_event_to_progress` → `subagent_tree.upsert`。

**对比主会话队列**：`SessionMessageQueue`（`state.rs`）有 `message_id` / `QueuedStatus::Pending | Steering | Claimed` / `queue_update` 事件。本设计**不**复用它——子代理队列语义是「已送达 inbox、等待轮边界消费」，不是「等待下一轮启动」。

## Goals / Non-Goals

**Goals:**
- 发送回执与消费回执以 `message_id` 为键，两端零文本推断。
- 回执沿**现有** progress 数据链透出（trace 事件 + polling view），不新增端点、不新增事件类型。
- TUI 输入模式与现有 focus view 键位零冲突，主输入框编辑逻辑可复用。

**Non-Goals:**
- 不改 inbox 文件格式（JSONL 一行一条），不改 `receive_all` 的全量读取语义。
- 不支持原地编辑已排队消息（spec 定义为删除 + 重发）。
- 不做「立即发送」。
- 不改主会话 `SessionMessageQueue`。

## Decisions

### D1. `message_id` 由 daemon 生成，作为 `TeamMessage::Message` 的可选字段

```rust
// teams/mailbox.rs
Message {
    #[serde(default)]
    id: Option<String>,   // 新增；None = 旧记录或 agent 间消息
    from: String, to: String, content: String, timestamp: String,
}
```

- `send_child_message` 生成 `uuid::Uuid::new_v4().to_string()`，写入 `id`，响应 `SendChildMessageResponse { queued: true, message_id: Some(id) }`。
- `team_message` 工具（agent 间消息）的 3 处构造点写 `id: None`——它们不是用户消息，不参与队列。
- 6 处构造点全部显式写 `id`（enum variant 不支持 `..`）。

**备选**：复用 `timestamp` 作键 → 同毫秒两条消息冲突；文本匹配 → 歧义。**否决**。

### D2. 消费回执经 `SubagentProgress.consumed_message_ids` 透出，每轮覆盖

```rust
// progress.rs
#[serde(default, skip_serializing_if = "Vec::is_empty")]
pub consumed_message_ids: Vec<String>,
```

- `MailboxInbox` 新增 `consumed_user_ids: Arc<Mutex<Vec<String>>>`，`drain` **开头** `clear()`，再对本轮 `from == "user" && id.is_some()` 的消息 push id（用户确认决策 D-A）。
- `SubagentObserver` 持有同一个 `Arc`；每次构造 `SubagentProgress` 时 `consumed_message_ids = consumed.lock().clone()`（**只读不清**）。
  - 这意味着**本轮所有** progress 回调都携带同一组 id，直到下一次 `drain` 覆盖；客户端收到即按 id 移出，重复帧天然幂等（Risks 段「帧丢失」缓解的落地形态）。
  - 为什么不跨轮累计：字段只装「本轮」的 id，下一次 `drain` 即重置；长对话的 trace 帧不会无限增长。
- 为什么用 `Arc<Mutex<Vec>>` 而不是在 `MailboxInbox` 里直接调 progress 回调：`MailboxInbox` 是 `InboxPort` 的实现，不该知道 progress；observer 已经是 progress 的唯一写者。共享缓冲让两者解耦。
- 透出：`trace_sink::SubagentProgressEvent` 加同名字段；`DirectChildResponse` / `SelfAgentResponse` / `AgentDirectoryEntry` 加同名字段（polling 兜底）；TUI `trace_event_to_progress` 透传。

> **Implementation Divergence（verify 阶段补记）**：D2 正文原写 `take()`（一次性消费），实现采用 Risks 段记录的缓解方案——`drain` 清空 + observer 整轮只读携带——与 delta spec「整轮每帧携带、非累计」一致。上文已同步。

**备选**：新增 `message_consumed` trace 事件类型 → 要改事件枚举、两端 dispatch 白名单、replay 格式；沿 progress 字段透出改动面小一个量级。**否决**。

**备选**：daemon 直接维护队列并在消费时 `DELETE` 回执 → 需要新的持久状态与清理逻辑，且 TUI/Web 都要订阅变化。**否决**。

### D3. 队列状态归客户端，daemon 不维护子代理队列

Web `subagentComposerStore` 新增 `pendingChildMessages: Record<agentId, PendingChildMessage[]>`（`{ messageId, text, sentAt }`）；TUI `App` 新增 `pending_child_messages: HashMap<String, Vec<PendingChildMessage>>`。

- 发送成功 → 以响应 `message_id` 入队。
- 收到 `consumed_message_ids` 非空 → `retain(|m| !ids.contains(&m.messageId))`。
- 子代理终态（progress status terminal）→ 清空 + 提示未送达数。
- 删除 = 本地移除（消息仍在 jsonl 里，但**不能**让子代理读到）→ **需要 daemon 支持**：新增 `DELETE /agents/children/:capability/message/:message_id`，从 jsonl 过滤掉该行。没有这个，删除只是视觉上的。

**修正**：删除/编辑（= 删除 + 重发）要真正生效，daemon 必须提供按 id 删除。实现：`Mailbox` 新增 `remove(id)`——读全文件、过滤 `id == Some(id)` 的行、原子重写（写临时文件 + rename）。`receive_all` 已经是全量读取，`remove` 同量级。jsonl 里单条消息很小，重写成本可忽略。

**备选**：删除只做本地，消息照常投递 → 违反 spec「subagent SHALL NOT 再收到该消息」。**否决**。

### D4. TUI 输入模式：focus view 内独立 `InputBox`，键位分层

`App` 新增 `focus_input: Option<InputBox>`。`event_key.rs` 的 focus view 分支开头：

```
if let Some(input) = self.focus_input.as_mut() {
    match key {
        Esc  => { self.focus_input = None; return; }
        Enter (无 Shift) => { 发送 + 入队; self.focus_input = None; return; }
        _    => { input.textarea.input(key); return; }   // 含 Ctrl+J / Shift+Enter 换行
    }
}
// 既有 focus view 键位分发之前，先判 i：
KeyCode::Char('i') if displayed_is_non_terminal => { self.focus_input = Some(InputBox::new()); return; }
```

- 输入模式下 ↑↓ / `t` / Ctrl+O / Ctrl+E 不触发（被 `_ => input` 吞掉）；`Ctrl+P` / `Ctrl+L` 需在 `_` 之前 passthrough（与现有模式一致）。
- 发送：`DaemonClient::send_child_message(session_id, capability, text)` → 成功入队；失败 → 状态栏错误提示，**保留输入模式与草稿**。
- 渲染：`FocusView::render` 的 `Constraint` 改为 `[header, queue_row?, input?, timeline(Min), selector, help]`，queue_row 与 input 用 `Constraint::Length(0)` 折叠。
- capability 来源：focus view 当前只持有 `node_id`；需要 `SubagentTree` 节点上有 capability。现有 `subagent_tree.capability_for_child(child_id)` 已从 `LocalAgentViewResponse.children[].navigation_capability` 缓存（`replace_local`），可直接用；为 `None` 时（节点已不在 local view）提示「无法寻址该子代理」。

**备选**：复用主输入框 + 前缀路由（`@A 消息`）→ 要动主输入解析与 tab 补全，且与主队列语义混淆。**否决**。

### D5. Web Composer 队列渲染复用 pending 列表样式，去掉 steer 按钮

`Composer.tsx` 现有 `pendingInputs` 渲染块（:138-175）：数量文案 + 每条（文本 input / Send now / ✕）。子代理 tab 下切换数据源为 `pendingChildMessages[agentId]`，隐藏 Send now，保留编辑（onBlur 或 Enter 触发「删除 + 重发」）与 ✕（调 DELETE）。文案改为 `N queued — 子代理下一轮读取`。

**编辑实现**：文本 input 失焦且内容变化 → `removeChildMessage(id)` + `sendChildMessage(newText)` → 以新 id 替换。期间短暂少一条；可接受（spec 定义编辑就是删除 + 重发）。

### D6. 终态处理统一在两端 store 层

Web：`SubagentDetailPanel` 已有 `terminal` 判定（`subagentComposerStore.terminal`）；在 poll 到 `terminal` 且队列非空时清空 + `toast.info("子代理已结束，N 条消息未送达")`。TUI：`event.rs:681` upsert 后检查 status terminal → 同样处理，notice 走现有状态栏 notice 通道。

发送到终态子代理：daemon 已返回 409；两端 catch 后提示，不入队。

## Risks / Trade-offs

- [Risk] 与 `subagent-model-visibility-provider-affinity` 改同一批 13 处 `SubagentProgress` 字面量 + `trace_sink` / `models.rs` / `agents.rs` / `server_side.rs`。→ 串行合入，后者 rebase；字段都是 `#[serde(default)]`，合并只需两边都保留。
- [Risk] 消费回执只在那一次 progress 回调携带；若该 trace 帧丢失（SSE lagged），队列项卡住。→ Web 有 3s 轮询 view、TUI 有 progress poller，但 view 快照是「当前 progress」，若 poller 恰好也错过那一帧则永久卡住。**缓解**：observer 改为「本轮消费的 id」保留到**下一次 round boundary**（即 `take()` 改为在下一次 `drain` 时清空而非 progress 写出时清空）——这样整个 round 期间（通常数秒到数分钟）所有 progress 帧都携带 id，poller 一定能看到。实现：`MailboxInbox.drain` 开头 `consumed.lock().clear()`，然后 push 本轮 id；observer 只读不清。
- [Risk] `Mailbox::remove` 与 `receive_all` 并发（用户删除的瞬间子代理正在 drain）。→ drain 先读完则消息已注入，删除返回 404（`id` 不在文件中）→ 前端提示「消息已被读取」并把队列项移出（消费回执稍后也会到）。可接受。
- [Risk] TUI `InputBox` 的 Enter / Shift+Enter / Ctrl+J 判定逻辑与主输入框重复。→ 抽一个 `fn is_submit_key(key) -> bool` 放 `components/input.rs`，两处共用。
- [Trade-off] 旧 jsonl 记录（无 `id`）被消费时无回执 → 升级前已排队消息的队列项不会自动消失，直到子代理终态清空。spec 已声明可接受。

## Migration Plan

纯代码变更，无配置变更。`id` 与 `consumed_message_ids` 均 `#[serde(default)]`，旧数据可读；旧前端忽略新字段。回滚 = revert。与 `subagent-model-visibility-provider-affinity` 串行合入。

## Open Questions

- TUI notice「子代理已结束，N 条消息未送达」用现有状态栏 notice 还是 focus view 内的 transient 行——Design 阶段定，不影响 spec。
- Web 编辑触发时机（失焦 vs Enter）——Design 阶段定。
