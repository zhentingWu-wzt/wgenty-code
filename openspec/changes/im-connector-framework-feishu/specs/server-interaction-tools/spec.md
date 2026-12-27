## MODIFIED Requirements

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
