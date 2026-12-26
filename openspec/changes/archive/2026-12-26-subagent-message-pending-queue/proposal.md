# Proposal: subagent-message-pending-queue

## Why

在 subagent tab 给运行中的子代理发消息，目前是「fire-and-forget」：Web 只弹一个 toast「消息已发送，子代理将在下一轮开始时收到」，daemon 把消息追加到 `.team/inbox/{agent_id}.jsonl` 后立即返回；消息要等子代理跑完当前 round 才注入 history，期间用户既看不到消息在哪、也无法撤回。TUI 的 subagent focus view 则根本没有发送入口。主 agent 的消息队列（可见、可编辑、可删除、有 `queue_update` 状态回执）在这一路径上完全缺席。

## What Changes

- **子代理消息待投递队列（Web）**：subagent tab 下 Composer 发送的消息进入按子代理键控的待投递队列并在 Composer 上方可见（替代 toast）；队列项可删除、可「编辑 = 删除后重新发送」；无「立即发送」按钮。
- **TUI focus view 新增输入模式与队列**：focus view 按 `i` 进入输入模式（`InputBox`），Enter 发送进队列、Esc 退出输入模式；header 下方显示 `⏳ N queued` 队列行。放宽现有「selector 是唯一键盘交互区」的条款以允许输入模式。
- **daemon 发送回执 `message_id`**：`POST /agents/children/:capability/message` 为每条用户消息生成 `message_id` 并在响应中返回；`TeamMessage::Message` 新增可选 `id`（旧 jsonl 记录无 `id` 仍可读）。
- **消费回执透出**：子代理在 round boundary 消费 inbox 时记录被消费的用户消息 id，经 `SubagentProgress.consumed_message_ids`（每轮覆盖，非累计）随现有 trace 事件 / polling view 透出；Web 与 TUI 按 id 把对应队列项移出。
- **终态处理**：子代理进入终态时队列清空并提示「子代理已结束，N 条消息未送达」；向终态子代理发送仍返回 409，前端提示且不进队列。
- 主 agent 的 `pendingInputs` / steer 队列行为**不变**；`<steered-user-message>` wrap 格式**不变**；不做中途打断注入。

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

- `subagent-interaction-visibility`：「subagent tab 下复用主 Composer」要求中的发送反馈从「消息进入 inbox」扩展为「消息进入可见的待投递队列，子代理消费后自动移出，终态时清空并提示未送达」；新增 `message_id` 回执与 `consumed_message_ids` 透出的要求。
- `subagent-focus-view`：「Focus view navigation and exit」与「Focus view subagent selector bar」中「selector SHALL be the sole keyboard-interactive area」条款改为：selector 是导航的唯一键盘交互区，**输入模式例外**——按 `i` 进入输入模式后键盘归 `InputBox`，Enter 发送、Esc 退出；新增 focus view 待投递队列行的展示要求。

## Impact

- **Rust mailbox**：`src/teams/mailbox.rs`（`TeamMessage::Message` 新增 `#[serde(default)] id: Option<String>`；6 处构造点补 `id: None`）。
- **Rust daemon**：`src/daemon/handlers/agents.rs`（`send_child_message` 生成并返回 `message_id`）、`src/daemon/models.rs`（`SendChildMessageResponse` 加 `message_id`；`DirectChildResponse` / `SelfAgentResponse` / `AgentDirectoryEntry` 透出 `consumed_message_ids`）。
- **Rust 子代理循环**：`src/teams/subagent_loop.rs`（`MailboxInbox` 记录本轮消费的 user message id，`SubagentObserver` 构造 `SubagentProgress` 时写入 `consumed_message_ids`）、`src/progress.rs`（`SubagentProgress` 新增字段；13 处字面量补 `Vec::new()`）、`src/teams/trace_sink.rs`（`SubagentProgressEvent` 透传）。
- **TUI**：`src/tui/client.rs`（新增 `send_child_message`）、`src/tui/app/types.rs` / `mod.rs`（`pending_child_messages` + `focus_input` 状态）、`src/tui/app/event_key.rs`（`i` 进入输入模式、输入模式键路由）、`src/tui/app/event.rs` / `server_side.rs`（trace 事件透传与按 id 移出）、`src/tui/components/subagent_focus_view.rs`（队列行 + 输入模式渲染）。
- **Web**：`web/src/state/subagentComposerStore.ts`（子代理队列 store）、`web/src/App.tsx`（入队替代 toast）、`web/src/features/chat/Composer.tsx`（子代理 tab 队列渲染）、`web/src/features/panels/SubagentDetailPanel.tsx`（消费回执处理、终态清空）、`web/src/api/types.ts` / `client.ts`。
- **不涉及**：主 agent 的 session message queue（`SessionMessageQueue` / `SteerInbox` / `pendingInputs`）、`<steered-user-message>` wrap 格式、子代理 inbox 的 round-boundary 消费时机、`subagent_status_bar` 渲染。
- **与在途 change 的关系**：`subagent-model-visibility-provider-affinity` 同样给 `SubagentProgress` 加字段并修改同一批 13 处字面量、`trace_sink.rs`、`daemon/models.rs`、`handlers/agents.rs`、`tui/app/server_side.rs`。两者需串行合入，后合入者 rebase。
- **兼容性**：`id` 与 `consumed_message_ids` 均 `#[serde(default)]`；旧 jsonl 记录被消费时不产生回执（仅影响升级前已排队的消息）。
