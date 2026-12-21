# subagent-failure-diagnostics Specification

## Purpose
TBD - created by archiving change subagent-chain-tracing. Update Purpose after archive.

## Requirements

### Requirement: Failure root-cause classification
The system SHALL classify every subagent failure into a structured `FailureRootCause` enum captured at failure time: `TokenBudgetExceeded`, `GuardianRejected` (with reason), `SandboxFailed`, `ApiError`, `ToolPanic`, `Timeout`, `UserCancelled`, or `Unknown`. Classification SHALL be determined from structured signals available at the capture site (e.g., guardian decision, sandbox error variant, token-budget counter), not solely from post-hoc string matching of the error message.

#### Scenario: Guardian rejection classified structurally
- **WHEN** a subagent fails because the guardian denied a tool call
- **THEN** the failure `root_cause` SHALL be `GuardianRejected` carrying the guardian's denial reason, regardless of the error message wording

#### Scenario: Token budget exceeded classified from counter
- **WHEN** a subagent fails because its cumulative token usage exceeds the configured budget
- **THEN** the failure `root_cause` SHALL be `TokenBudgetExceeded`, determined from the token counter rather than message text

#### Scenario: Unknown fallback preserves raw message
- **WHEN** a failure cannot be mapped to a known root cause
- **THEN** the `root_cause` SHALL be `Unknown` and the original `error_message` SHALL be preserved verbatim for manual inspection

### Requirement: Complete failed tool-call sequence captured
On failure, the system SHALL capture the complete ordered sequence of tool calls executed during the failing round (or the failing attempt), each entry recording tool name, a redacted summary of key parameters, and per-step elapsed milliseconds--not only the last tool call.

#### Scenario: Full sequence retained on failure
- **WHEN** a subagent fails after invoking tools A, B, C in the failing round
- **THEN** the failure diagnostics SHALL contain all three tool-call steps (A, B, C) in order, each with its tool name, redacted parameter summary, and elapsed_ms

#### Scenario: Sensitive parameters redacted
- **WHEN** a tool call in the failing sequence carries parameters with sensitive keys (api_key, token, secret, password)
- **THEN** those values SHALL be redacted in the captured parameter summary before persistence or emission

### Requirement: Failed-round full context captured
On failure, the system SHALL capture the failing round's assistant text and the final tool's raw output, each truncated to a configurable character limit (`subagent.trace.context_char_limit`, default 2000), to allow post-hoc reconstruction of the subagent's reasoning at failure.

#### Scenario: Assistant text and tool output retained truncated
- **WHEN** a subagent fails in round N
- **THEN** the diagnostics SHALL include the round-N assistant text and the final tool raw output, each truncated at char boundaries to the configured limit

#### Scenario: Truncation is char-boundary safe
- **WHEN** the configured truncation limit falls within a multi-byte UTF-8 character
- **THEN** truncation SHALL adjust to the nearest valid character boundary without panicking

### Requirement: Retry history recorded
When a subagent execution is retried, the system SHALL record a `RetryAttempt` per attempt, capturing that attempt's error, root cause, the retry strategy that triggered the retry, and the final outcome (succeeded/failed). The historical `retryable: bool` flag SHALL remain available for backward compatibility. When a retry is initiated by the parent agent under a recovery decision (temporary parameter override or parent takeover), the retry strategy SHALL record the chosen recovery action (e.g. temporary `max_rounds`/`timeout_secs` override, parent takeover) so the failure history reflects why the retry occurred.

#### Scenario: Multiple retries each recorded
- **WHEN** a subagent is retried twice (attempts 1, 2, 3) and attempt 3 succeeds
- **THEN** the diagnostics SHALL contain three `RetryAttempt` entries with their respective errors/root causes and a final `succeeded` outcome on attempt 3

#### Scenario: No retry yields empty history
- **WHEN** a subagent fails with no retries
- **THEN** `retry_history` SHALL be empty and `retryable` SHALL reflect whether a retry was permitted

#### Scenario: Recovery-driven retry records the chosen action
- **WHEN** a subagent is retried after the user chose to raise `max_rounds` for that one retry
- **THEN** the retry history SHALL record a retry strategy identifying the temporary `max_rounds` override

### Requirement: 失败类别到恢复建议的映射
失败诊断 SHALL 为每一种已知失败类别提供一条面向主 agent 的恢复建议，覆盖至少：轮次上限、超时、token 预算耗尽、卡死、模型不可用、工具错误、解析错误、取消。该建议 SHALL 与失败诊断一同暴露给主 agent（例如随 `<child-results>` 交付），而不只用于健康面板的聚合统计。

#### Scenario: 轮次上限给出可操作建议
- **WHEN** 子代理失败类别被判定为轮次上限
- **THEN** 面向主 agent 的恢复建议 SHALL 提示可临时提高轮次上限后重试或由主 agent 接管

#### Scenario: 模型不可用给出模型切换建议
- **WHEN** 子代理失败类别被判定为模型不可用
- **THEN** 面向主 agent 的恢复建议 SHALL 提示可改用备用/回退模型或由主 agent 接管

#### Scenario: 健康面板聚合建议保持不变
- **WHEN** 系统计算子代理健康面板的失败模式统计与建议
- **THEN** 既有的按失败模式聚合建议行为保持不变，且与新暴露给主 agent 的单次失败建议保持同一分类源

#### Scenario: 失败诊断作为伴生信息交付且保持 ChildResult 不变量
- **WHEN** 失败的子代理结果经 `<child-results>` 交付给主 agent
- **THEN** 面向主 agent 的失败诊断（category/reason/suggestion/completed_steps/artifacts）SHALL 以 `<child-results>` 的伴生 XML 块交付，仅针对 `status == Failed` 的 child
- **AND** `ChildResult` 结构 SHALL 保持既有的五字段（`child_id`/`status`/`summary`/`error_code`/`partial_result`）与隐私边界，不新增 descendant/transcript/messages/events 字段
- **AND** 当 progress store 无对应诊断数据时 SHALL 优雅退化为仅使用 `error_code` + `summary`，不得报错
