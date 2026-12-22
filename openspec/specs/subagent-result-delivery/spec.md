# subagent-result-delivery Specification

## Purpose
TBD - created by archiving change split-api-and-subagent-result-relief. Update Purpose after archive.

## Requirements

### Requirement: Large subagent results remain accessible without loss
When a subagent produces a result exceeding the persistence threshold, the system SHALL preserve the full content such that the parent agent can access it without lossy truncation. The parent agent SHALL NOT be presented with a fixed-length prefix summary as the only representation of a large result. Truncation at any delivery layer SHALL be explicit (a visible marker) rather than silent, and SHALL be accompanied by a recovery path to the full content.

This requirement applies to every layer a subagent's final reply passes through, including the terminal summary recorded when the child finishes: the summary SHALL be delivered with the same tiered semantics as result content (full inline below the persistence threshold; above it, either full inline plus a disk copy, or a head-prefix summary plus a disk copy). A fixed hard cap (e.g. 500 chars) applied at the terminal-construction layer, with no marker and no recovery path, is a violation.

The sanitize boundary (`sanitize_child_result`) SHALL admit every tier without re-truncating it: the summary cap is `MAX_FULL_INLINE_LEN` (8000), matching the `partial_result` cap, so `Inline` (≤4000) and `Offloaded` (4000-8000, full inline) summaries pass through verbatim, and `Summarized` summaries (head + marker, ≈1600 chars) sit far below the cap. Marker blocks therefore appear only in the `Summarized` tier (>8000), where truncation is both explicit and recoverable.

#### Scenario: Terminal summary no longer hard-truncated at 500 chars
- **WHEN** a subagent completes and its final reply is shorter than `MAX_INLINE_RESULT_LEN` (4000 chars)
- **THEN** the terminal summary delivered to the parent agent SHALL contain the full reply verbatim
- **AND** the summary SHALL NOT be truncated to a 500-character prefix

#### Scenario: Parent agent can recover full content of a large result
- **WHEN** a subagent produces a result larger than `MAX_INLINE_RESULT_LEN` (4000 chars)
- **THEN** the full content SHALL be persisted to disk
- **AND** the parent agent SHALL be able to access the full content (either inline or via a recovery path)

#### Scenario: Large result not replaced by short prefix-only summary
- **WHEN** a subagent result exceeds the persistence threshold
- **THEN** the parent agent SHALL NOT receive only a short prefix summary as the sole representation
- **AND** the full content SHALL remain recoverable
- **AND** when a head-prefix summary is presented, it SHALL carry an explicit truncation marker and the disk path for recovery

#### Scenario: Failed subagent diagnostics are not silently truncated
- **WHEN** a subagent fails and its combined error message (including any partial results) exceeds the legacy 500-char terminal cap
- **THEN** the failure message delivered to the parent agent SHALL follow the same tiered semantics as successful results
- **AND** the parent agent SHALL NOT receive a silently truncated diagnostic that misrepresents the failure

#### Scenario: Persistence failure does not lose content
- **WHEN** disk persistence fails for a large terminal summary
- **THEN** the full summary SHALL still be returned to the parent agent inline (no truncation)
- **AND** the failure SHALL be logged

### Requirement: Large result delivery controls parent context token cost
The system SHALL deliver large subagent results to the parent agent through a mechanism that bounds the parent agent's context token consumption, rather than unconditionally inlining the full content. The specific mechanism (on-demand loading, compaction-time degradation, or hybrid) is determined by design.

#### Scenario: Full content not unconditionally inlined
- **WHEN** a subagent result exceeds the persistence threshold
- **THEN** the system SHALL NOT unconditionally inline the entire content into the parent agent's context as the sole delivery strategy
- **AND** a token-bounding mechanism SHALL be in place

### Requirement: Disk persistence for recovery
When a subagent result exceeds the persistence threshold, the system SHALL persist a copy to the JSONL mailbox so the full content can be recovered later (e.g., after context compaction).

#### Scenario: Large result persisted to disk
- **WHEN** a subagent result exceeds `MAX_INLINE_RESULT_LEN`
- **THEN** a copy SHALL be written to the JSONL mailbox file
- **AND** the recovery path SHALL be communicated to the parent agent

#### Scenario: Persistence failure does not lose content
- **WHEN** disk persistence fails for a large result
- **THEN** the full content SHALL still be returned to the parent agent inline (no truncation)
- **AND** the failure SHALL be logged

### Requirement: Failed subagent delivers structured error code and partial results
When a subagent fails (model-availability failure, timeout, budget exhaustion, stuck detection, parse error, or max-rounds exceeded), the system SHALL return a structured `SubagentError` to the parent agent carrying (1) a categorized error type that maps to a stable error-code string and (2) the subagent's last accumulated text snapshot as a partial result. The parent agent SHALL receive both the structured error code (via `ToolError::code`) and the partial work (via `ToolError::message`, which appends the partial result through `full_message()`), so it can salvage partial work and make informed retry/continue/abort decisions rather than receiving a bare error string with no recoverable output. The failed transcript SHALL record the same `full_message()` as its result snapshot.

For a failed subagent delivered through `<child-results>`, the child result SHALL additionally carry the actionable failure diagnostics defined by the `subagent-failure-recovery` capability (failure category, short reason, and recovery suggestion), so the parent agent has enough information to explain the failure to the user and offer recovery options rather than only seeing a truncated summary.

When the failure is fallback-eligible (model-availability failure, or a pre-dispatch structural failure such as depth-limit, concurrency-closed, or task-group-add failure), the system SHALL additionally invoke the parent self-execution fallback defined in the `subagent-dispatch-fallback` capability. The fallback takes a hybrid two-path form: a model-availability runtime failure (which passes through `ChildTerminal` and `collect_children_for_synthesis`) SHALL trigger a re-dispatched fallback child using a configured fallback model; a pre-dispatch structural failure (which does NOT pass through `ChildTerminal` or `collect_children_for_synthesis`, since no child ever ran) SHALL be handled directly at the `TaskTool::execute_with_context` dispatch point by synchronous execution of the task's `full_prompt`. Failures that are not fallback-eligible (timeout, stuck/max-rounds, panic, parent-scope cancellation) SHALL continue to be delivered to the parent agent's model for a decision without triggering the fallback — and the parent's decision flow is governed by the `subagent-failure-recovery` capability (ask the user, offer dynamic recovery options, or auto-take-over in non-interactive contexts).

#### Scenario: Subagent timeout delivers structured error code and partial results
- **WHEN** a subagent exceeds `agent.subagent.timeout_secs`
- **THEN** the parent agent SHALL receive a `ToolError` whose `code` is `subagent_timeout`
- **AND** the `ToolError::message` SHALL include any text the subagent accumulated before timing out, appended via `full_message()`'s "Partial results" section
- **AND** the failed transcript SHALL record the same `full_message()` as its result snapshot
- **AND** the system SHALL NOT trigger the parent self-execution fallback (timeout is not fallback-eligible)

#### Scenario: Budget exhaustion delivers budget_exceeded code and partial results
- **WHEN** a subagent exhausts its token budget
- **THEN** the parent agent SHALL receive a `ToolError` whose `code` is `budget_exceeded`
- **AND** the `ToolError::message` SHALL include the subagent's partial work accumulated before budget exhaustion
- **AND** the system SHALL NOT trigger the parent self-execution fallback

#### Scenario: Model-availability failure triggers parent self-execution fallback
- **WHEN** a subagent fails because its model endpoint is unavailable (non-2xx HTTP response or model-endpoint connection error)
- **THEN** the parent agent SHALL receive a `ToolError` whose `code` is `subagent_model_unavailable`
- **AND** the `ToolError::message` SHALL include any text the subagent accumulated before failing
- **AND** the system SHALL invoke the parent self-execution fallback, executing the task in the dispatching parent's context using a configured fallback model

#### Scenario: Empty partial result does not append an empty segment
- **WHEN** a subagent fails and has no accumulated text snapshot, or the snapshot is empty/whitespace-only
- **THEN** `full_message()` SHALL return only the error message
- **AND** SHALL NOT append a "Partial results (before failure)" section
- **AND** if the failure is fallback-eligible, the fallback SHALL still proceed without salvage context

#### Scenario: Failed child result carries actionable diagnostics
- **WHEN** a subagent fails and its result is delivered to the parent agent as a child result
- **THEN** the child result SHALL include the failure category and a recovery suggestion (in addition to the existing error code and summary) so the parent agent can explain the cause and propose recovery options

### Requirement: background 命令结果归属发起 agent

subagent 通过 `background` 工具启动的后台命令，其结果 SHALL 归属发起它的 subagent，而不是其父 session 的主 agent；其结果送达遵循与「按 agent 路由」一致的语义，不得作为父 agent 的 subagent 结果或 background continuation 注入。

#### Scenario: subagent 的后台命令不污染父 agent

- **WHEN** subagent 调用 background 启动命令并在终止前完成
- **THEN** 该结果不会作为父 agent 的 background continuation 被注入
- **AND** 不会作为子代理「结果投递」误送给父 agent
