## Why

Web 端 agent 调用 `ask_user_question` 提问时，问题只出现在输入框上方的内嵌横幅（QuestionModal），聊天内容流中完全不可见：不回答问题时无法回顾 agent 问了什么；会话回放/刷新后问答记录丢失。同时提问参数解析存在容错缺口——模型输出 snake_case `multi_select`、`question` 字段异常时 payload 静默降级，出现「弹窗有框但无问题描述」的坏体验。

## What Changes

- `ask_user_question` 工具调用在 web 聊天流中渲染完整问答卡片：发起时显示「问题 + 选项列表」，用户提交后卡片补上所选答案（tool_start → tool_result 卡片模式，回放可见）。
- 服务端 agent loop 对 `ask_user_question` 发射 `RuntimeEvent::ToolStart`/`ToolResult`（当前直接走 `dispatch_ask`，聊天流无记录），并使 web `sessionRunner` 消费这些事件。
- `QuestionPayload::from_args` 参数容错对齐 TUI 端：`multi_select` snake_case 回退、`question` 缺失时回退默认文案，不再产出空问题 payload。
- 弹窗（QuestionModal）与聊天卡片展示同一份 payload 数据，行为保持一致。

## Capabilities

### New Capabilities

- `question-chat-card`: web 聊天流中的 ask_user_question 问答卡片展示——发起时的问题与选项、提交后的答案回填、回放可见性。

### Modified Capabilities

- `server-interaction-tools`: ask_user_question 的参数解析容错（multi_select snake_case、question 缺失回退）与事件发射（ToolStart/ToolResult 进入会话事件流）属于规格级行为变化，需 delta spec。

## Impact

- **服务端**：`src/agent/runtime/loop_.rs`（dispatch_ask 附近的事件发射）、`src/daemon/interaction_bridge.rs`（`QuestionPayload::from_args` 容错）、`src/daemon/run_loop.rs`（RootToolPort 事件转发，若需要）。
- **Web 前端**：`web/src/agent/sessionRunner.ts`（AskUser 事件消费→工具卡）、`web/src/state/sessionStore.ts`、聊天工具卡渲染组件（`web/src/features/chat/`）。
- **测试**：loop 事件发射单测、from_args 容错单测、sessionRunner 事件处理测试、卡片渲染测试。
- **不涉及**：TUI 端展示（QuestionPopup 已有）、resolve HTTP 协议、PermissionModal。
