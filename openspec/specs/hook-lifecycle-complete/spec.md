# hook-lifecycle-complete Specification

## Purpose
TBD - created by archiving change comet-workflow-compat. Update Purpose after archive.

## Requirements

### Requirement: SessionStart hook fires on session creation
The system SHALL fire the `SessionStart` hook event immediately after a new TUI app session is fully initialized. The hook context SHALL carry the session ID and working directory.

#### Scenario: SessionStart hook blocks on startup error
- **WHEN** a `SessionStart` hook is configured that returns `{ "continue_execution": false }`
- **THEN** the hook outcome SHALL be logged as blocked
- **AND** the session SHALL still proceed (SessionStart hook does not prevent session creation)

#### Scenario: SessionStart context contains session info
- **WHEN** a `SessionStart` hook fires
- **THEN** the hook context JSON SHALL include `session_id`, `working_directory`, and `timestamp`

### Requirement: SessionEnd hook fires on session exit
The system SHALL fire the `SessionEnd` hook event before the daemon is shut down and the terminal is restored. The hook context SHALL carry the session ID.

#### Scenario: SessionEnd fires before daemon shutdown
- **WHEN** the user quits the TUI (double Ctrl+C or equivalent)
- **THEN** the `SessionEnd` hook SHALL fire before the daemon shutdown signal is sent
- **AND** hook execution SHALL complete (or timeout) before the process exits

### Requirement: UserPromptSubmit hook fires on every input submission

The system SHALL fire `UserPromptSubmit` hooks inside the agent turn task and `await` their outcomes, so that injected content can be consumed by the next outgoing user message in the model request.

**Previous behavior**: hooks were fired via `tokio::spawn` from the TUI input handler the instant the user submitted, with outcomes discarded.

**New behavior**: hooks fire inside `AgentLoop::process_input_inner` at the start of each turn task. The fire is `await`-ed (not spawn-and-forget) and outcomes are passed to the reminder builder. Hook execution is bounded by a 10-second timeout; on timeout the turn proceeds with empty outcomes.

#### Scenario: Hook fires inside agent turn task
- **WHEN** the user submits a prompt and a `UserPromptSubmit` hook is configured
- **THEN** the hook SHALL fire inside the agent turn task before the user message is sent to the model
- **AND** the hook outcomes SHALL be consumed by the reminder builder for `injected_content` extraction

#### Scenario: Hook timeout degrades gracefully
- **WHEN** a `UserPromptSubmit` hook does not complete within 10 seconds
- **THEN** the system SHALL log a warning
- **AND** proceed with empty outcomes
- **AND** the user turn SHALL continue without blocking

#### Scenario: Hook does not fire on built-in commands
- **WHEN** the user input is a built-in slash command (e.g. `/help`)
- **THEN** the `UserPromptSubmit` hook SHALL NOT fire (unchanged behavior)

---

### Requirement: Stop hook fires on turn completion or abort

The system SHALL fire the `Stop` hook event when an agent turn completes normally (`TurnComplete`) or is aborted (`TurnAborted`). This SHALL hold for both the client-side loop and the daemon-hosted server-side loop (`POST /sessions/:id/run`); the server-side loop SHALL additionally fire `Stop` when the turn ends with an error or is cancelled mid-stream, with the hook context carrying a `stop_reason` variable (`stop` / `aborted` / `cancelled` / `error`). A server-side turn SHALL fire `Stop` **exactly once** per turn that entered the agent loop; a turn that fails **before** entering the agent loop (e.g. session missing, history conversion failure, settings load failure) SHALL NOT fire `Stop`. When the turn ends with `MaxRoundsExceeded`, `stop_reason` SHALL be `aborted`; when it ends with any other runtime error, `stop_reason` SHALL be `error` and the context SHALL include an error summary.

#### Scenario: Stop hook fires on normal turn completion

- **WHEN** an agent turn finishes without error and `TurnComplete` event is emitted
- **THEN** the `Stop` hook SHALL fire with the turn finish reason "stop"

#### Scenario: Stop hook fires on turn abort

- **WHEN** an agent turn is cancelled or exceeds max rounds and `TurnAborted` event is emitted
- **THEN** the `Stop` hook SHALL fire with the abort reason in the hook context

#### Scenario: Stop hook fires on server-side turn completion

- **WHEN** a turn driven by `POST /sessions/:id/run` finishes normally
- **THEN** the `Stop` hook SHALL fire exactly once with `stop_reason = "stop"`
- **AND** the hook context SHALL carry the real session ID and working directory

#### Scenario: Stop hook fires on server-side cancel

- **WHEN** a server-side turn is cancelled via `POST /sessions/:id/cancel` while streaming
- **THEN** the `Stop` hook SHALL fire with `stop_reason = "cancelled"`

#### Scenario: Stop hook fires on server-side error

- **WHEN** a server-side turn ends with a provider or runtime error
- **THEN** the `Stop` hook SHALL fire with `stop_reason = "error"`
- **AND** the hook context SHALL include the error summary

#### Scenario: Stop hook reports aborted on max rounds exceeded

- **WHEN** a server-side turn ends because `RuntimeError::MaxRoundsExceeded` is returned
- **THEN** the `Stop` hook SHALL fire exactly once with `stop_reason = "aborted"`

#### Scenario: Stop hook does not fire on pre-loop failure

- **WHEN** a server-side turn fails before entering the agent loop (session missing, history conversion failure, or settings load failure)
- **THEN** a `turn_error` event SHALL be published
- **AND** the `Stop` hook SHALL NOT fire

#### Scenario: turn_error precedes Stop on error exit

- **WHEN** a server-side turn ends with a runtime error
- **THEN** the `turn_error` event SHALL be published before the `Stop` hook fires

### Requirement: PermissionRequest hook fires before user permission prompt
The system SHALL fire the `PermissionRequest` hook event when a tool execution requires user permission (via `PermissionRequired` event), BEFORE the permission prompt is shown to the user.

#### Scenario: Hook can auto-deny permission without showing prompt
- **WHEN** a `PermissionRequest` hook is configured that returns `{ "continue_execution": false, "reason": "auto-denied by policy" }`
- **THEN** the permission prompt SHALL NOT be shown to the user
- **AND** the tool execution SHALL be denied with the hook's reason

### Requirement: Notification hook fires on comet guard phase events

The system SHALL fire the `Notification` hook event when comet phase guard detects a phase-related event (e.g., tool blocked by phase restriction, phase transition detected). The daemon-hosted server-side loop SHALL additionally fire `Notification` when a tool call escalates to a human permission decision (subtype `permission_prompt`) and when `ask_user_question` blocks waiting for an answer (subtype `idle_prompt`), with the session ID, tool or question summary, and working directory in the hook context.

#### Scenario: Notification on phase-restricted tool attempt

- **WHEN** the agent attempts `file_write` during open/design phase
- **AND** comet phase guard blocks it
- **THEN** a `Notification` hook SHALL fire with subtype `comet_phase_block`
- **AND** the notification context SHALL include the blocked tool name, current phase, and reason

#### Scenario: Notification on server-side permission escalation

- **WHEN** a server-side tool call resolves to an `Ask` policy decision and the bridge is waiting for a human
- **THEN** a `Notification` hook SHALL fire with subtype `permission_prompt`
- **AND** the context SHALL include the tool name and session ID

#### Scenario: Notification on server-side question

- **WHEN** `ask_user_question` is dispatched by the server-side loop and blocks on the interaction bridge
- **THEN** a `Notification` hook SHALL fire with subtype `idle_prompt`
- **AND** the context SHALL include the question text and session ID

### Requirement: HookAction::InjectContext content reaches the next user turn

The system SHALL consume `outcomes[].injected_content` produced by hook actions (especially from `UserPromptSubmit` hooks) and surface the content to the next outgoing user message in the model request.

#### Scenario: UserPromptSubmit hook returns injected content
- **WHEN** a `UserPromptSubmit` hook is configured with a `HookAction::InjectContext` action that produces `injected_content = "<extra context>"`
- **AND** the hook fires after the user submits a prompt
- **THEN** the next outgoing user message to the model SHALL contain the string `<extra context>` accessible to the model
- **AND** the injection SHALL persist independently from static reminder file sources

#### Scenario: Multiple injecting hooks are concatenated
- **WHEN** two hooks both produce `injected_content` for the same `UserPromptSubmit` event
- **THEN** both contents SHALL be included in the next user message
- **AND** the concatenation order SHALL follow the order in which the hooks are declared in `settings.json`

#### Scenario: Hook returns no injected content
- **WHEN** a hook fires but its outcome's `injected_content` is `None` or empty
- **THEN** no extra content SHALL be added to the next user message from that hook

#### Scenario: Hook with continue_execution=false still injects
- **WHEN** a hook returns `{ continue_execution: false, injected_content: "blocked context" }`
- **THEN** the turn SHALL be blocked (per existing semantics)
- **AND** the injected content SHALL still be appended to the next user message that does eventually proceed

---

### Requirement: Injected hook content coordinates with reminder block

The system SHALL place hook-injected content in a deterministic position relative to the static `<system-reminder>` block when both are present.

#### Scenario: Reminder present, hook injects content
- **WHEN** both a non-empty `<system-reminder>` block (from file sources) and a non-empty hook `injected_content` exist for the same user turn
- **THEN** the user message content SHALL contain the `<system-reminder>` block first, followed by the hook-injected content, followed by the user's original prompt text

#### Scenario: Only hook content (no file sources)
- **WHEN** all four reminder file sources are missing but a hook produces `injected_content`
- **THEN** the user message SHALL contain a `<system-reminder>` block wrapping the hook-injected content (between the standard opening and closing preambles), followed by the user's prompt
- **AND** no orphan file-source attribution headers (`Contents of ...`) SHALL appear inside the block

#### Scenario: Only reminder block (no hook content)
- **WHEN** the reminder block is non-empty but no hook produces `injected_content`
- **THEN** the user message SHALL contain only the `<system-reminder>` block followed by the user's prompt

---

### Requirement: Inject visibility honored

The system SHALL respect the `LayerVisibility` field on `HookAction::InjectContext` when wiring content into the next user message.

#### Scenario: Visible layer reaches the model
- **WHEN** a hook injects with `visibility: Visible`
- **THEN** the content SHALL appear in the user message sent to the model

#### Scenario: Internal layer reaches the model but is flagged
- **WHEN** a hook injects with `visibility: Internal`
- **THEN** the content SHALL appear in the user message sent to the model (model can read it)
- **AND** the TUI SHALL NOT echo the content to the visible chat transcript

---

### Requirement: Inject priority orders multiple sources

When more than one hook injects content for the same user turn, the system SHALL order the contents by their `priority` field (lower priority value renders earlier), with ties broken by hook declaration order in `settings.json`.

#### Scenario: Two hooks with different priorities
- **WHEN** hook A injects with `priority: 10` and hook B injects with `priority: 1` for the same turn
- **THEN** hook B's content SHALL appear before hook A's content in the user message

#### Scenario: Two hooks with identical priorities
- **WHEN** hook A and hook B both inject with `priority: 5` for the same turn, and hook A is declared before hook B in `settings.json`
- **THEN** hook A's content SHALL appear before hook B's content

### Requirement: PreToolUse and PostToolUse hooks fire around every tool execution

The system SHALL fire `PreToolUse` before and `PostToolUse` after every tool execution performed by an agent loop, on both the client-side and daemon-hosted server-side loops. A denying `PreToolUse` hook SHALL prevent the tool from running and return its denial message to the model; an injecting `PreToolUse` hook SHALL make its content visible to the model. Intentional exceptions (project `task_management` route; loop-dispatched tools) appear in the scenarios below.

#### Scenario: PreToolUse hook blocks a server-side tool call

- **WHEN** a `PreToolUse` hook matching `file_write` is configured with a deny outcome
- **AND** the server-side loop dispatches `file_write`
- **THEN** the file SHALL NOT be written
- **AND** the model SHALL receive the hook's denial message as the tool result

#### Scenario: PostToolUse hook fires after a server-side tool call

- **WHEN** the server-side loop dispatches a tool that succeeds
- **THEN** a matching `PostToolUse` hook SHALL fire with the tool name and result summary in the context

#### Scenario: Hooks are not double-fired on the legacy tools endpoint

- **WHEN** a tool is executed through the legacy `POST /tools/execute` proxy path
- **THEN** `PreToolUse`/`PostToolUse` SHALL fire exactly once (existing behavior unchanged)

#### Scenario: task_management project route skips tool hooks

- **WHEN** the server-side loop dispatches `task_management` (routed to the per-project task manager)
- **THEN** no `PreToolUse`/`PostToolUse` hook SHALL fire for that call (intentional divergence: project-level delegation, not a registry tool)

#### Scenario: loop-dispatched tools skip tool hooks

- **WHEN** the agent loop dispatches `ask_user_question`, `update_plan`, or `compact` through its special handling
- **THEN** no `PreToolUse`/`PostToolUse` hook SHALL fire for that call (these bypass the tool port on both loops)
