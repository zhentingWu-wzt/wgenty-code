## MODIFIED Requirements

### Requirement: Mode to sandbox profile matrix

The system SHALL resolve a sandbox `SecurityLevel` and `FailMode` from the call’s `EffectiveMode` for shell/exec tools. `Propose` SHALL resolve to the same defaults as `Normal` (Standard / HardFail / network Full); its level MAY be overridden independently via `integrations.sandbox.levels.propose`.

#### Scenario: Plan uses High and HardFail

- **WHEN** `EffectiveMode` is Plan and settings use defaults
- **THEN** resolved level is High and fail mode is HardFail

#### Scenario: Normal uses Standard and HardFail

- **WHEN** `EffectiveMode` is Normal and settings use defaults
- **THEN** resolved level is Standard, fail mode is HardFail, and network policy is Full (package managers; FS remains workspace-scoped)

#### Scenario: Yolo uses Minimal and DegradeWithMark

- **WHEN** `EffectiveMode` is Yolo and settings use defaults
- **THEN** resolved level is Minimal and fail mode is DegradeWithMark

#### Scenario: AcceptEdits shell matches Standard HardFail

- **WHEN** `EffectiveMode` is AcceptEdits for a shell tool
- **THEN** resolved level is Standard and fail mode is HardFail

#### Scenario: Propose shell matches Normal defaults

- **WHEN** `EffectiveMode` is Propose for a shell tool and settings use defaults
- **THEN** resolved level is Standard and fail mode is HardFail

### Requirement: ToolContext carries EffectiveMode

Sandbox resolution SHALL use `ToolContext.effective_mode` only (no process-global mode lock for sandbox). `Propose` SHALL be a first-class `EffectiveMode` variant carried through `ToolContext` like the other modes.

#### Scenario: Missing mode defaults to Normal

- **WHEN** callers omit or default `effective_mode`
- **THEN** resolution uses Normal (Standard + HardFail defaults)

#### Scenario: Propose flows through ToolContext

- **WHEN** a session is in `Propose` mode and a read-only shell tool executes
- **THEN** `ToolContext.effective_mode == Propose` and sandbox metadata reports `permission_mode: "propose"`

## ADDED Requirements

### Requirement: Propose mode forces Ask for every non-read-only tool

When the effective mode is `Propose`, any tool whose `is_read_only()` is false SHALL be escalated to a human decision (`Ask`) regardless of session approval rules (`tool:<name>`), project-level rules, or `auto_approves`. Read-only tools SHALL execute directly. A human approval SHALL apply to that single invocation only and SHALL NOT be persisted as a session rule.

#### Scenario: Write tool escalates despite prior session approval

- **WHEN** the session is in `Propose` and holds a session rule approving `tool:file_write`
- **AND** the agent calls `file_write`
- **THEN** the call SHALL raise an `Ask` to the user instead of executing
- **AND** with the Needs you inbox present the request appears there as `kind == "permission"`

#### Scenario: Read-only tool executes directly

- **WHEN** the session is in `Propose`
- **AND** the agent calls `file_read` or `grep`
- **THEN** the call executes without any prompt

#### Scenario: Approval is one-shot

- **WHEN** the user approves a `file_write` under `Propose`
- **AND** the agent calls `file_write` again in the same turn
- **THEN** the second call SHALL raise a new `Ask`

#### Scenario: Approved write is checkpointed

- **WHEN** the user approves a `file_write` under `Propose`
- **THEN** the pre-edit capture runs so `/undo` can list the change
