# server-interaction-tools Specification

## Purpose
TBD - created by archiving change ask-user-question-server. Update Purpose after archive.

## Requirements

### Requirement: Server-side loop drives interaction tools

The daemon's server-side agent loop SHALL support `ask_user_question` (and future interaction-class tools) by routing them through an `InteractionPort` instead of executing them via the normal ToolPort, so the tool blocks until a frontend supplies an answer. The loop SHALL also emit tool lifecycle events (start and result) for `ask_user_question` on the session event stream, identical in shape to regular tool events, so observer frontends can render the question (and later the answer) in the chat transcript.

#### Scenario: Agent calls ask_user_question during a server-side run

- **WHEN** the server-side loop encounters a tool call whose name is `ask_user_question`
- **THEN** the loop invokes `InteractionPort::ask_user_question(args)` (not ToolPort::execute), which blocks the turn until a client resolves the prompt
- **AND** the tool's serialized result (the user's answer) is fed back into the loop as the tool result
- **AND** a tool-start event carrying the question text and options is emitted on the session event stream before the loop blocks
- **AND** a tool-result event carrying the resolved answer is emitted after the user answers

#### Scenario: No frontend connected

- **WHEN** `ask_user_question` is invoked and no client resolves the prompt within the bridge's timeout
- **THEN** the tool returns a denial/default (fail-closed), the loop continues, and no phantom prompt lingers (WaiterGuard cleans up)

### Requirement: Interaction prompt push via trace SSE

The daemon SHALL broadcast interaction prompts (and their resolutions) on the existing trace hub (`trace_hub`) so frontends already subscribed to `/api/v1/subagents/trace/stream` receive them without a new SSE connection or polling. Prompt payloads SHALL be tolerant of malformed tool arguments: a snake_case `multi_select` key MUST be accepted, and a missing or non-string `question` MUST fall back to a readable default question text instead of an empty prompt. In-process consumers (such as IM connectors) MAY subscribe to the same hub directly and render prompts as actionable cards; their answers go through the same resolve endpoints as browser clients.

#### Scenario: Prompt pushed to subscribers

- **WHEN** an interaction prompt is registered (tool awaiting answer)
- **THEN** a `TraceEvent` with `kind: "question_pending"` and a `question` payload (request_id, question, options, multi_select) is published on the trace hub
- **AND** subscribers see it on the existing trace SSE stream

#### Scenario: Resolution pushed

- **WHEN** a prompt is resolved (answered, timed out, or the waiter dropped)
- **THEN** a `TraceEvent` with `kind: "question_resolved"` is published so frontends can dismiss the prompt

#### Scenario: snake_case multi_select accepted

- **WHEN** the tool arguments carry `multi_select` (snake_case) instead of `multiSelect`
- **THEN** the pushed question payload reflects the multi-select flag

#### Scenario: Missing question falls back to a default

- **WHEN** the tool arguments lack a usable `question` string
- **THEN** the pushed question payload carries a readable default question text, not an empty string

#### Scenario: In-process connector consumes the same hub

- **WHEN** an IM connector is running and a `question_pending` event is published
- **THEN** the connector receives the same payload a browser would
- **AND** its card-button answer resolves the prompt through `POST /api/v1/interactions/:request_id/resolve`

### Requirement: Interaction resolve endpoint

The daemon SHALL expose `POST /api/v1/interactions/:request_id/resolve` on the protected router to accept a client's answer and unblock the waiting tool. When the original waiter is no longer present (daemon restarted) but the Needs you inbox still holds a `pending` entry for that `request_id`, the endpoint SHALL accept the answer (200), record it as the entry's `resolution`, and surface the answer as the session's next user-input context; it SHALL NOT return 404 for such an entry. Duplicate answers for an already-resolved entry SHALL keep the existing 409 semantics.

#### Scenario: Resolve succeeds

- **WHEN** an authenticated client posts `{ "answer": "..." }` to a pending interaction's resolve endpoint
- **THEN** the waiting `InteractionPort::ask_user_question` future completes with the answer string, and the loop continues

#### Scenario: Resolve unknown or expired

- **WHEN** the request_id has no pending interaction (already resolved, timed out, or never existed) AND the Needs you inbox holds no `pending` entry for it
- **THEN** the endpoint returns 404

#### Scenario: Resolve after daemon restart

- **WHEN** a client posts an answer for a `request_id` whose waiter is gone but whose inbox entry is `pending`
- **THEN** the endpoint returns 200
- **AND** the inbox entry becomes `resolved` with the recorded `resolution`
- **AND** the answer is held as undelivered in the durable inbox and injected as next-user-input context when that session's next turn starts (not via the bounded in-memory message queue)

#### Scenario: Duplicate answer still conflicts

- **WHEN** a client posts a second answer for an already-resolved `request_id`
- **THEN** the endpoint returns 409 with the standing resolution

### Requirement: Shell 执行工具命名

系统提供的 shell 执行工具 SHALL 使用语义自解释的命名：阻塞一次性执行工具名为 `run_shell_command`，交互式会话工具名为 `start_shell_session`。旧名 `execute_command` 与 `exec_command` SHALL 从工具注册表中移除，不再出现在提供给模型的工具列表与 prompt 工具表中。前端工具描述映射可保留旧名 case 仅用于历史会话回放展示（不提供给模型）。历史会话与 tool metrics 账本中的旧名记录保留原样展示，不回迁。

#### Scenario: 模型可见的工具列表使用新名

- **WHEN** 系统向模型下发工具定义列表
- **THEN** 阻塞执行工具以 `run_shell_command` 出现，交互式会话工具以 `start_shell_session` 出现
- **AND** 列表中不存在 `execute_command` 或 `exec_command`

#### Scenario: 新名工具行为与旧名一致

- **WHEN** 模型调用 `run_shell_command`（含 command/timeout 参数）或 `start_shell_session`（含 command/workdir/yield_time_ms/max_output_chars 参数）
- **THEN** 执行语义、沙箱策略、超时与输出行为与重命名前完全一致

#### Scenario: 历史数据显示兼容

- **WHEN** 恢复包含旧工具名的历史会话或查询历史 metrics
- **THEN** 旧名以原文本展示，不报错、不丢失
