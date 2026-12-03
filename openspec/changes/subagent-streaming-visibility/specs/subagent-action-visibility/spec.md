# subagent-action-visibility Delta

## MODIFIED Requirements

### Requirement: Model text is displayed alongside tool calls

The TUI SHALL display the model's text responses alongside tool calls so users can see the think→call→think→call loop. While a subagent round is streaming, the model's text SHALL render incrementally (live) in the subagent status bar and focus view, in addition to the per-round text snapshot. The text snapshot shows what the model is analyzing or concluding; the action log shows what tools it called.

#### Scenario: Model text followed by tool call
- **WHEN** a subagent outputs text "I need to find where authentication logic is defined" then calls `grep("fn authenticate")`
- **THEN** the TUI SHALL display the text snapshot above the current tool action, so the display reads: the model's thought → then the action it took

#### Scenario: Tool call followed by model analysis
- **WHEN** a subagent completes a `file_read` call and the model responds with "Found the auth module, it needs refactoring in 3 places"
- **THEN** the TUI SHALL update the text snapshot to show the model's analysis, with the completed tool call now in the action history

#### Scenario: Full text preserved in transcript
- **WHEN** a subagent produces a text response of any length
- **THEN** the full text SHALL be recorded in the SQLite transcript; the TUI text snapshot MAY truncate for inline display but the detail view SHALL show the complete text

#### Scenario: Live incremental text during streaming
- **WHEN** a subagent's round is in flight and text deltas arrive progressively
- **THEN** the TUI SHALL render the text incrementally in the subagent status bar / focus view as it arrives, replacing the final snapshot when the round completes

#### Scenario: Status bar shows trailing text summary alongside current tool
- **WHEN** a running subagent has streamed text deltas and a current tool action
- **THEN** the TUI status bar SHALL display a trailing summary of the latest streamed text (last ~80 characters, ellipsis-prefixed) next to the current tool, while the focus view shows the full live stream

#### Scenario: Fallback without streaming shows round-boundary snapshot
- **WHEN** subagent streaming is disabled or unavailable and the round completes non-streaming
- **THEN** the TUI SHALL display the round's text snapshot at the round boundary as before, with no live incremental rendering
