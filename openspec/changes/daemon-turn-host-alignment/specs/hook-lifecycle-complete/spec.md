# Spec Delta

## MODIFIED Requirements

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

## ADDED Requirements

### Requirement: PreToolUse and PostToolUse hooks fire around every tool execution

The system SHALL fire `PreToolUse` before and `PostToolUse` after every tool execution performed by an agent loop, on both the client-side loop and the daemon-hosted server-side loop. A `PreToolUse` hook that denies SHALL prevent the tool from running and SHALL return the hook's denial message to the model as the tool result; a `PreToolUse` hook that injects content SHALL have that content visible to the model.

**Scope exceptions (intentional):**
- The per-project `task_management` route on the server-side path is a project-level delegation, not a registry tool execution, and SHALL NOT fire `PreToolUse`/`PostToolUse`.
- `ask_user_question`, `update_plan`, and `compact` are dispatched by the agent loop's special handling (not through the tool port) and SHALL NOT fire `PreToolUse`/`PostToolUse`. This holds identically on the client-side and server-side loops.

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
