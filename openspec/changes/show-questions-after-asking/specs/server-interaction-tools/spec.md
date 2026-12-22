## MODIFIED Requirements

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

The daemon SHALL broadcast interaction prompts (and their resolutions) on the existing trace hub (`trace_hub`) so frontends already subscribed to `/api/v1/subagents/trace/stream` receive them without a new SSE connection or polling. Prompt payloads SHALL be tolerant of malformed tool arguments: a snake_case `multi_select` key MUST be accepted, and a missing or non-string `question` MUST fall back to a readable default question text instead of an empty prompt.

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
