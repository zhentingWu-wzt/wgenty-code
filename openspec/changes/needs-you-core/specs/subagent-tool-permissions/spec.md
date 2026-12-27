## MODIFIED Requirements

### Requirement: Ask decisions have a resolved recipient

When policy returns `Ask` for a subagent tool call, the system SHALL resolve the decision via one of: matching session approval rules, configured escalation (`escalate_to_user` or `escalate_to_parent`), or explicit deny. The system SHALL NOT leave `Ask` hanging without a decision path. On approval timeout, the system SHALL fail closed (deny) by default. A bridge timeout SHALL deny the current tool call only; if the Needs you inbox holds a `pending` entry for the same `request_id`, that entry SHALL remain in the inbox (not deleted by the timeout) so a human can still answer it later.

#### Scenario: Session rule allows without re-prompt

- **WHEN** policy returns `Ask` with a `session_rule` already approved for the session
- **THEN** the tool call SHALL proceed without a new user/parent prompt

#### Scenario: Escalation timeout denies

- **WHEN** policy returns `Ask` and escalation is waiting for an approval response
- **AND** no response arrives before `approval_timeout_secs`
- **THEN** the tool call SHALL fail with a permission denial
- **AND** the side effect of the tool SHALL NOT execute

#### Scenario: Headless without escalation target denies

- **WHEN** policy returns `Ask` and no interactive user/parent approval path is available
- **THEN** the tool call SHALL fail closed with an explicit permission-related error code

#### Scenario: Timeout keeps the inbox entry

- **WHEN** a subagent tool call escalates to the user and the inbox holds its `pending` entry
- **AND** the bridge times out and denies the call
- **THEN** the inbox entry SHALL remain `pending`
- **AND** a later human answer SHALL mark it `resolved` and be visible in the session's history
