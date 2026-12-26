---
comet_change: subagent-message-pending-queue
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-26-subagent-message-pending-queue
status: final
---

# Design Doc: subagent-message-pending-queue

子代理消息排队可见性：发送回执 + 消费回执 + 队列编辑/删除，Web 与 TUI 双端。canonical spec 见 `openspec/changes/subagent-message-pending-queue/specs/`。

## 1. 现状与问题

- **发送链路无身份**：Web `App.tsx` 子代理 tab → `client.sendChildMessage()` → `toast.success`。daemon `send_child_message`（`handlers/agents.rs:501`）向 `.team/inbox/{agent_id}.jsonl` 追加 `TeamMessage::Message { from: "user", .. }`，响应 `{ queued: true }`——没有消息标识，客户端无法把"已发送"与"已消费"对上。
- **消费链路无回执**：`MailboxInbox::drain`（`subagent_loop.rs:1542`）在子代理 round boundary 调 `mailbox.receive_all()`，对 `from == "user"` 的消息 `wrap_steered_user_message` 后以 `user` 角色注入 history。`MailboxInbox` 不持 progress store；progress 由 `SubagentObserver`（`subagent_loop.rs:1189`）唯一写出。两者在同一函数 `run_subagent_loop_with_permissions` 内构造（`:1512` / `:1851`）。
- **TUI 无发送入口**：focus view（`subagent_focus_view.rs`）纯只读，`event_key.rs:19-90` 分发后 `_ => return` 吞键。`DaemonClient::cancel_child`（`client.rs:373`）展示了 `send_scoped_request` 的 capability-scoped 请求模式但未绑键。主输入框用 `components/input.rs::InputBox`，Enter 判定散落在 `event_key.rs:627-640`。
- **两端消费 progress 的路径**：Web `SubagentDetailPanel` 3s 轮询 `LocalAgentViewResponse`（`self_view` / `children[]`）+ WS trace 进 `subagentTraceStore`；TUI `server_side.rs` trace 事件 → `trace_event_to_progress` → `subagent_tree.upsert`。
- **不复用主会话 `SessionMessageQueue`**：其语义是「等待下一轮启动」（`QueuedStatus::Pending | Steering | Claimed` + `queue_update` 事件）；子代理队列语义是「已送达 inbox、等待轮边界消费」。

## 2. 架构（用户已确认 2026-12-25）

```
Web Composer / TUI focus input
   │ send(text)                                 DELETE /message/:id
   ▼                                               │
daemon send_child_message ──▶ { queued, message_id }   Mailbox::remove(id) ──▶ 原子重写 jsonl
   │ append Message{id: uuid}                          200 / 404(已读) / 409(终态)
   ▼
.team/inbox/{agent}.jsonl
   │ round boundary
   ▼
MailboxInbox::drain ──▶ consumed_user_ids: Arc<Mutex<Vec<String>>>  (clear + push 本轮 user ids)
   │ 注入 history                          │ 共享
   ▼                                       ▼
SubagentObserver::emit ──▶ SubagentProgress { consumed_message_ids: lock().clone() }   ← 整轮每帧携带
   │
   ├─ trace_sink::TraceEvent ──▶ WS ──▶ Web subagentTraceStore / TUI trace_event_to_progress
   └─ assemble_local_view / to_directory_entry ──▶ polling view（兜底）
                                              │
                                              ▼
                           客户端按 id 从本地队列移出；terminal 且队列非空 → 清空 + 提示
```

### 2.1 组件与职责

| 单元 | 变更 | 依赖 |
|---|---|---|
| `teams/mailbox.rs` `TeamMessage::Message` | 新增 `#[serde(default)] id: Option<String>`；`Mailbox::remove(id) -> Result<bool>`（复用 `lock`，读全文件 → 过滤 → 临时文件 + rename） | — |
| `daemon/handlers/agents.rs` `send_child_message` | 生成 `uuid`，响应 `SendChildMessageResponse { queued, message_id: Option<String> }`；新 handler `delete_child_message`：未命中 404，终态 409 | `resolve_navigation_context`、terminal 检查（均已有） |
| `daemon/routes.rs` / `models.rs` | `DELETE /api/v1/agents/children/:capability/message/:message_id?session_id=`；`SendChildMessageResponse` 加 `message_id` | — |
| `teams/subagent_loop.rs` | `MailboxInbox` 新增 `consumed_user_ids: Arc<Mutex<Vec<String>>>`；`drain` 开头 `clear()` + push `from=="user" && id.is_some()`；`SubagentObserver` 持同一 `Arc`，`emit` 每次 `lock().clone()` | `progress.rs` |
| `progress.rs` `SubagentProgress` | 新增 `#[serde(default, skip_serializing_if = "Vec::is_empty")] consumed_message_ids: Vec<String>`（**不** derive `Default`，与现有字段风格一致） | — |
| 28 处 `SubagentProgress { .. }` 字面量 / 14 文件 | 补 `consumed_message_ids: Vec::new()`；`trace_sink.rs::TraceEvent` / `trace_event_to_progress` / `assemble_local_view` / `to_directory_entry` 透传真实值 | — |
| `team_message.rs` / `mailbox.rs:286` 等 agent 间消息构造点 | 写 `id: None`（不参与队列） | — |
| Web `subagentComposerStore` | 新增 `pendingChildMessages: Record<agentId, PendingChildMessage[]>`；`SubagentComposerTarget` 补 `agentId`；操作 `enqueue / removeById / clearAgent / retainExcept(ids)` | — |
| Web `App.tsx` / `Composer.tsx` / `SubagentDetailPanel` | 入队替代 toast；子代理 tab 数据源切换、无 Send now、✕ → DELETE、编辑 = 失焦删除+重发；poll `consumed_message_ids` → 移出；terminal 清空 + toast | `api/types.ts`、`client.ts` |
| TUI `App` | `pending_child_messages: HashMap<String, Vec<PendingChildMessage>>`；`focus_input: Option<InputBox>` | — |
| TUI `components/input.rs` | 抽 `pub fn is_submit_key(key: KeyEvent) -> bool`（Shift+Enter / Ctrl+J 为换行，否则 submit）；主输入框同步改用 | — |
| TUI `event_key.rs` | 键位分层（见 2.3） | `InputBox`、`is_submit_key` |
| TUI `client.rs` | `send_child_message(session_id, capability, text) -> MessageId`；`delete_child_message(session_id, capability, id) -> Result<DeleteOutcome>` | `send_scoped_request` |
| TUI `event.rs:670` | upsert 后按 `consumed_message_ids` 移出；terminal 且队列非空 → 清空 + notice | — |
| TUI `subagent_focus_view.rs` | 布局加 queue_row / input / transient notice；help 追加键位 | — |

### 2.2 关键数据结构

```rust
// progress.rs
#[serde(default, skip_serializing_if = "Vec::is_empty")]
pub consumed_message_ids: Vec<String>,

// mailbox.rs
Message {
    #[serde(default)]
    id: Option<String>,   // None = 旧记录或 agent 间消息
    from: String, to: String, content: String, timestamp: String,
}

// daemon/models.rs
pub struct SendChildMessageResponse {
    pub queued: bool,
    pub message_id: Option<String>,
}

// tui/app/types.rs
pub struct PendingChildMessage { pub id: String, pub text: String, pub sent_at: Instant }
```

```ts
// web/stores/subagentComposerStore.ts
type PendingChildMessage = { messageId: string; text: string; sentAt: number };
pendingChildMessages: Record<string /* agentId */, PendingChildMessage[]>;
```

### 2.3 TUI 键位分层（`event_key.rs` focus view 分支）

```
if let Some(input) = self.focus_input.as_mut() {
    Ctrl+P / Ctrl+L          → passthrough（在 _ 之前，与现有模式一致）
    Esc                      → self.focus_input = None
    is_submit_key(key)       → send + enqueue；失败 → 状态栏错误，保留输入与草稿
    _                        → input.textarea.input(key)   // ↑↓ / t / Ctrl+O / Ctrl+E 全部不触发
}
// 非输入模式，既有分发之前：
'i'  且 displayed 非终态   → self.focus_input = Some(InputBox::new())
'd'  且队列非空            → delete_child_message(队首)；404 → notice「已被读取」+ 移出；409 → notice error
```

- capability 来源：`subagent_tree.capability_for_child(node_id)`（`replace_local` 时从 `children[].navigation_capability` 缓存）；为 `None` → notice「无法寻址该子代理」。只对直接子节点有效，子作用域内 `i` 被拒并提示。
- 输入模式下 Esc 只退出输入，不关 focus view。

### 2.4 TUI 渲染（`FocusView::render`）

布局 `[header(5), queue_row(0|2), input(0|n), timeline(Min), selector(8), help(1)]`，queue_row / input 用 `Constraint::Length(0)` 折叠。

- 队列行：`⏳ N queued — 子代理下一轮读取 · <最旧文本截断>`。
- 终态：`FocusViewState.undelivered_notice: Option<(String, Instant)>` 在队列行位置显示 ≤5s，同时发 `SystemNotice` 到状态栏。
- help 追加 `i 发送消息 · d 删除队首`（非终态时）。

### 2.5 Web 行为

- 发送：`App.tsx:517-523` 子代理分支 `sendChildMessage().then(res => store.enqueue(agentId, res.messageId, text))` 替代 `toast.success`。
- `Composer.tsx:138-175` pending 块：子代理 tab 下数据源切到 `pendingChildMessages[agentId]`，文案 `N queued — 子代理下一轮读取`，隐藏 Send now；✕ → DELETE（404 也移出并提示「已被读取」，409 → `toast.error`）；编辑 = textarea **失焦**且文本变化 → 删除 + 重发（新 id）。Enter 在该 textarea 内为换行。
- `SubagentDetailPanel` poll `self_view.consumed_message_ids` → `retainExcept`；terminal 且队列非空 → 清空 + `toast.info("子代理已结束，N 条消息未送达")`。

## 3. 并发与竞态

- **消费回执整轮携带（D-A）**：`drain` 时 `clear()` + push 本轮 id；整个 round 内每一帧 progress 与 polling view 都携带同一集合；下一次 drain 覆盖。任一 trace 帧丢失不会卡住队列（下一帧或 poll 补上）。代价：该轮 trace 帧多几十字节。
- **`remove` vs `drain`**：drain 先读完 → 消息已注入，`remove` 返回 `false` → 404 → 前端提示「已被读取」并移出（消费回执稍后也会到）。可接受。
- **`Mailbox::remove` 原子性**：复用既有 `lock: Mutex<()>`；临时文件写入 + `rename`，与 `receive_all` 全量读同量级。

## 4. 错误处理

- 发送到终态子代理：daemon 409（已有）；两端 catch 后提示，不入队。TUI 保留输入模式与草稿。
- DELETE 404：视为已被消费，移出 + 信息提示；DELETE 409：错误提示，不移出。
- 旧 jsonl（无 `id`）被消费无回执 → 升级前已排队项到子代理终态才清。spec 已接受。

## 5. 测试策略

| 层 | 内容 |
|---|---|
| `Mailbox` | `remove` 命中 / 未命中 / 与 `send` 交错 |
| `MailboxInbox::drain` | 记录 `from=="user" && id.is_some()` 的 id；整轮每帧携带同一集合；下一次 drain 覆盖；无 id 不记录 |
| `trace_sink` | `TraceEvent` 序列化含 `consumed_message_ids`；空时省略 |
| daemon handler | DELETE 200 / 404 / 409；`send_child_message` 响应含 `message_id` |
| `is_submit_key` | Enter / Shift+Enter / Ctrl+J / 其他键 边界 |
| `event_key` focus view | 输入模式 ↑↓ 不动；Esc 不关 focus；终态 `i` 无反应；`d` 删队首 |
| `FocusView::render` | 无队列 / 有队列 / 终态 transient notice |
| Web store | `enqueue` / `removeById` / `clearAgent` / `retainExcept` + 多 agent 隔离 |
| Web 组件 | App 入队替代 toast；Composer 子代理队列 / 无 Send now / 失焦重发；DetailPanel 消费移出 / 终态清空 / 409 |
| 门槛 | `cargo fmt --check`、`cargo clippy --all-targets -D warnings`、`cargo test --all`、`cd web && npm test && npm run lint` |

## 6. 风险与缓解

- [与 `subagent-model-visibility-provider-affinity` 改同一批 `SubagentProgress` 字面量] → 串行合入，后合入者 rebase；新字段 `#[serde(default)]`，合并只需两边都保留。
- [28 处字面量（OpenSpec design 估 13 处）] → 编译器逐处报错，不会漏；`cargo clippy -D warnings` 守住未初始化字段。
- [`capability_for_child` 只对直接子节点有效] → 子作用域内 `i` 被拒并提示，不静默。
- [`remove` 与 `drain` 竞态] → 404 语义已定义，前端按「已被读取」处理。
- [不新增 trace 事件类型] → 沿 progress 字段透出，改动面小一个量级；`TraceEvent`（非 `SubagentProgressEvent`）已是现有类型。

## 7. 明确不做

- 不改 inbox 文件格式（JSONL 一行一条）、不改 `receive_all` 全量语义。
- 不支持原地编辑（= 删除 + 重发）。
- 不做「立即发送」（Send now）。
- 不改主会话 `SessionMessageQueue`。
- 不新增 trace 事件类型、不新增 daemon 队列状态。

## 8. Spec Patch（已回写 delta spec）

- `subagent-interaction-visibility`：「当 subagent 消费了某条排队消息…」段补「该集合 SHALL 在本轮内的进度记录中持续携带（非仅一次事件），并在下一轮被覆盖」。
- `subagent-focus-view`：Input mode exception 段补「非输入模式下按 `d` SHALL 删除当前显示 subagent 队列的队首消息」+ 场景「d 删除队首」；Queue row 要求补「transient notice SHALL 显示不超过 5 秒」。

## 9. Migration

纯代码变更。`id` 与 `consumed_message_ids` 均 `#[serde(default)]`，旧数据可读、旧前端忽略新字段。回滚 = revert。与 `subagent-model-visibility-provider-affinity` 串行合入。
