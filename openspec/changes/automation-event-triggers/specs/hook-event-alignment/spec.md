## MODIFIED Requirements

### Requirement: REQ-HEA-004 — CC hooks format compatibility

CC hooks format compatibility :: `HookManager::from_settings()` SHALL remain compatible with Claude Code hooks format after migration to `src/runtime/`. The `cc_adapter` module SHALL be preserved and SHALL forward the `env` field of each CC-format hook item into `HookAction::Command.env` instead of discarding it.

#### Scenario: CC nested array format still parsed after migration

- **WHEN** hooks config uses CC format `{"Stop": [[{"type": "command", "command": "..."}]]}`
- **AND** `HookManager::from_settings()` is called from `src/runtime/`
- **THEN** hooks SHALL be correctly parsed into `Vec<HookDefinition>` with matcher and type fields

#### Scenario: CC format env preserved

- **WHEN** a CC-format hook item declares `"env": {"FOO": "bar"}`
- **THEN** the adapted `HookAction::Command` carries `env == {"FOO": "bar"}`
- **AND** the hook command runs with `FOO=bar` in its environment

#### Scenario: CC format without env unchanged

- **WHEN** a CC-format hook item has no `env`
- **THEN** the adapted action has `env` empty and behaves as before
