## MODIFIED Requirements

### Requirement: Configurable subagent permission defaults

The system SHALL expose configuration for subagent permission mode, ask strategy, explore readonly enforcement, approval timeout, and timeout decision (default deny). When `permission_mode` is unset/null, the subagent SHALL follow the root session permission mode. Defaults SHALL be: follow root mode, escalate-to-user for Ask, explore readonly on, timeout deny. When the root session mode is `Propose`, a following subagent's non-read-only tool calls SHALL escalate to the user via the existing `escalate_to_user` path and SHALL NOT be auto-approved by inherited session rules. An approval granted to a subagent call SHALL apply to that call and to an identical retry (same tool, same canonical arguments) by the same root session's agents within the same daemon process, following the root `Propose` approval scope; it SHALL NOT be persisted as a session rule.

#### Scenario: Defaults follow root mode and fail closed on ask timeout

- **WHEN** no user overrides are set for subagent permission settings
- **THEN** the subagent permission mode SHALL follow the root session mode
- **AND** explore readonly SHALL be enabled
- **AND** Ask timeout SHALL deny
- **AND** ask strategy SHALL escalate to the user by default

#### Scenario: Optional mode override

- **WHEN** `agent.subagent.permission_mode` is set to a concrete mode
- **THEN** the subagent SHALL use that mode instead of the root session mode

#### Scenario: Subagent follows Propose

- **WHEN** the root session is `Propose` and the subagent has no explicit `permission_mode`
- **AND** the subagent calls a non-read-only tool
- **THEN** the call escalates to the user
- **AND** the approval, if granted, applies to that invocation and to an identical retry within the same daemon process, not as a persistent rule

#### Scenario: Subagent identical retry is not re-asked

- **WHEN** the root session is `Propose`
- **AND** the user approved a subagent's `file_write` with specific arguments
- **AND** any agent of that session repeats `file_write` with identical arguments
- **THEN** the call executes without a new escalation
