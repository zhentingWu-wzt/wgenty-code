# Spec: sandbox-permission-linkage

## Purpose

Link shell/exec OS sandbox profiles to permission `EffectiveMode` with fail-closed defaults, settings overrides, observability metadata, TUI bypass visibility, and CLI controls.

## Requirements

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

### Requirement: Settings overrides

The system SHALL load `integrations.sandbox` with `enabled`, optional per-mode level overrides, and optional per-mode fail mode overrides.

#### Scenario: Level override

- **WHEN** `defaults_by_mode.normal` is `minimal`
- **THEN** Normal resolves to Minimal (source SettingsOverride)

#### Scenario: Sandbox disabled

- **WHEN** `enabled` is false
- **THEN** fail mode is DegradeWithMark for all modes and source is Disabled

### Requirement: Fail closed vs marked degrade

Silent direct spawn without metadata SHALL NOT occur on product paths after this change.

#### Scenario: HardFail on infrastructure error

- **WHEN** fail mode is HardFail and sandbox spawn fails
- **THEN** the tool returns an error and MUST NOT run the command via direct spawn

#### Scenario: DegradeWithMark on infrastructure error

- **WHEN** fail mode is DegradeWithMark and sandbox spawn fails
- **THEN** the tool MAY direct-spawn and MUST set metadata `sandbox_bypassed` true

### Requirement: ToolContext carries EffectiveMode

Sandbox resolution SHALL use `ToolContext.effective_mode` only (no process-global mode lock for sandbox). `Propose` SHALL be a first-class `EffectiveMode` variant carried through `ToolContext` like the other modes.

#### Scenario: Missing mode defaults to Normal

- **WHEN** callers omit or default `effective_mode`
- **THEN** resolution uses Normal (Standard + HardFail defaults)

#### Scenario: Propose flows through ToolContext

- **WHEN** a session is in `Propose` mode and a read-only shell tool executes
- **THEN** `ToolContext.effective_mode == Propose` and sandbox metadata reports `permission_mode: "propose"`

### Requirement: Observability metadata

Successful or degraded shell results SHOULD include sandbox-related metadata fields: permission mode, level, backend, enforced, bypassed, fail mode, enforcement fidelity (`full`|`partial`|`none`).

#### Scenario: TUI surfaces bypass

- **WHEN** a shell tool result has `sandbox_bypassed=true`
- **THEN** the TUI sets a sticky session indicator and shows a user-visible notice (not metadata-only)

### Requirement: CLI sandbox controls

The system SHALL persist `integrations.sandbox.enabled` via CLI enable/disable and surface resolved mode matrix on status.

#### Scenario: Disable persists

- **WHEN** the user runs `sandbox disable`
- **THEN** settings `enabled` is false and subsequent resolves force DegradeWithMark with bypass marks

### Requirement: Propose mode forces Ask for every non-read-only tool

When the effective mode is `Propose`, any tool whose `is_read_only()` is false SHALL be escalated to a human decision (`Ask`) regardless of session approval rules (`tool:<name>`), project-level rules, or `auto_approves`. Read-only tools SHALL execute directly. The escalation SHALL be recognisable as a Propose ask (its `session_rule` SHALL NOT use the `tool:<name>` form) so that neither the server nor a client can turn it into a persistent rule. A human approval SHALL apply to that invocation and to an identical subsequent call (same tool, same canonical arguments) within the same daemon process; it SHALL NOT be persisted as a session rule, SHALL NOT be learned from an "always" answer, and SHALL NOT survive a daemon restart. An approval SHALL be ignored when the effective mode is no longer `Propose`.

#### Scenario: Write tool escalates despite prior session approval

- **WHEN** the session is in `Propose` and holds a session rule approving `tool:file_write`
- **AND** the agent calls `file_write`
- **THEN** the call SHALL raise an `Ask` to the user instead of executing
- **AND** with the Needs you inbox present the request appears there as `kind == "permission"`

#### Scenario: Read-only tool executes directly

- **WHEN** the session is in `Propose`
- **AND** the agent calls `file_read` or `grep`
- **THEN** the call executes without any prompt

#### Scenario: Identical retry is not re-asked

- **WHEN** the user approves a `file_write` under `Propose`
- **AND** the agent repeats the same `file_write` with identical arguments in the same daemon process
- **THEN** the repeat call SHALL execute without a new `Ask`
- **AND** it SHALL go through the same execution path as the first approved call (guardian, hooks, pre-edit capture)

#### Scenario: Changed arguments ask again

- **WHEN** the user approves a `file_write` under `Propose`
- **AND** the agent calls `file_write` with any argument changed
- **THEN** the call SHALL raise a new `Ask`

#### Scenario: Restart forgets approvals

- **WHEN** the daemon restarts after a Propose approval
- **AND** the session resumes in `Propose`
- **THEN** the identical call SHALL raise a new `Ask`

#### Scenario: Always answer does not become a rule

- **WHEN** a Propose ask is resolved with `approved == true` and `always == true`
- **THEN** no session rule SHALL be added
- **AND** a call to the same tool with different arguments SHALL raise a new `Ask`

#### Scenario: Approved write is checkpointed

- **WHEN** the user approves a `file_write` under `Propose`
- **THEN** the pre-edit capture runs so `/undo` can list the change
