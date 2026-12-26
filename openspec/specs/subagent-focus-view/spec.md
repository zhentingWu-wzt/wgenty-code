# subagent-focus-view Specification

## Purpose
TBD - created by archiving change subagent-focus-view. Update Purpose after archive.

## Requirements

### Requirement: Full-screen subagent focus view
The TUI SHALL provide a full-screen focus view that replaces the main chat layout when a user selects a subagent from the status bar and presses Enter. The focus view SHALL display the complete execution timeline of the selected subagent, including all events (Thought, Action, ToolResult, Error, Completion) without truncation.

#### Scenario: Entering focus view from status bar
- **WHEN** the subagent status bar is visible with at least one active subagent
- **AND** the user navigates with ↑↓ to select a subagent and presses Enter
- **THEN** the TUI SHALL replace the main chat + input layout with a full-screen focus view for the selected subagent

#### Scenario: Focus view shows complete event timeline
- **WHEN** a subagent has produced 5 Thought events, 3 Action events, and 2 ToolResult events
- **THEN** the focus view SHALL display all events in chronological order, each with its type icon, elapsed timestamp, and full content (no truncation)

#### Scenario: Focus view real-time updates
- **WHEN** the selected subagent is still Running while the focus view is open
- **THEN** the focus view SHALL continue polling for progress updates and append new events to the timeline as they arrive

#### Scenario: Focus view header shows summary metadata
- **WHEN** the focus view is open for a subagent
- **THEN** the top of the focus view SHALL display the subagent label, status icon, elapsed time, round progress (when available), and cumulative token count

### Requirement: Focus view navigation and exit
The focus view SHALL use the subagent selector as the sole keyboard-interactive area for navigation: ↑↓ SHALL navigate the selector (the "main" entry plus all visible subagents) and Enter SHALL switch the displayed subagent or exit to the main chat. The event timeline SHALL be read-only, scrollable only via mouse wheel. Fold shortcuts (`t`, `Ctrl+O`, `Ctrl+E`) SHALL be always available and SHALL NOT depend on any focus area; while the focus view is open they SHALL operate on the focus view's timeline and SHALL NOT affect the main chat's message collapse state. The focus view SHALL return to the main chat layout when the user presses Esc or selects the "main" entry and presses Enter.

**Input mode exception.** While the displayed subagent is non-terminal, pressing `i` SHALL enter the focus view's input mode: an input box SHALL appear below the header, keyboard input SHALL route to that input box (navigation and fold shortcuts SHALL be suspended), Enter SHALL send the text to the displayed subagent's inbox and exit input mode, and Esc SHALL discard the draft and exit input mode without sending. While in input mode, Esc SHALL NOT close the focus view. Pressing `i` while the displayed subagent is terminal SHALL be a no-op. The input mode SHALL NOT be available for the "main" entry.

#### Scenario: Arrow keys navigate the selector
- **WHEN** the focus view is open
- **THEN** ↑↓ SHALL move the selector cursor (▶) among the "main" entry and all visible subagents, wrapping at both ends
- **AND** ↑↓ SHALL NOT scroll the event timeline

#### Scenario: Enter switches subagent or exits to main
- **WHEN** the selector cursor is on a subagent and the user presses Enter
- **THEN** the focus view SHALL switch to display that subagent's event timeline
- **AND** the timeline scroll position SHALL reset to the latest event
- **WHEN** the selector cursor is on the "main" entry and the user presses Enter
- **THEN** the TUI SHALL close the focus view and restore the main chat layout

#### Scenario: Timeline scrolls only via mouse wheel
- **WHEN** the focus view is open and the event timeline exceeds the visible area
- **THEN** mouse wheel SHALL scroll the timeline (ScrollUp toward older, ScrollDown toward newer)
- **AND** PageUp/PageDown SHALL have no effect inside the focus view

#### Scenario: Fold toggle is always available
- **WHEN** the user presses `t` inside the focus view (not in input mode)
- **THEN** the focus view SHALL toggle fold/expand of all tool calls in the timeline
- **AND** this behavior SHALL NOT depend on any focus area

#### Scenario: Ctrl+E toggles fold of all tool calls in focus view
- **WHEN** the focus view is open and the user presses Ctrl+E (not in input mode)
- **THEN** the focus view SHALL toggle fold/expand of all tool calls in the timeline (same as `t`)
- **AND** SHALL NOT affect the main chat's message collapse state

#### Scenario: Ctrl+O toggles fold of the last tool call in focus view
- **WHEN** the focus view is open and the user presses Ctrl+O (not in input mode)
- **THEN** the focus view SHALL toggle fold/expand of the last tool call in the timeline
- **AND** SHALL NOT affect the main chat's message collapse state

#### Scenario: Tab is a no-op
- **WHEN** the user presses Tab inside the focus view (not in input mode)
- **THEN** no focus toggle SHALL occur; Tab SHALL be a no-op

#### Scenario: Exiting focus view returns to main chat
- **WHEN** the user presses Esc while in the focus view (not in input mode)
- **THEN** the TUI SHALL close the focus view and restore the main chat + input layout
- **AND** the input box SHALL regain focus for text entry
- **AND** the subagent status bar SHALL remain visible if subagents are still running

#### Scenario: Enter input mode with i
- **WHEN** the focus view displays a non-terminal subagent and the user presses `i`
- **THEN** an input box SHALL appear below the header
- **AND** the selector border SHALL no longer be highlighted as the active interactive area
- **AND** typing SHALL edit the input box rather than trigger navigation shortcuts

#### Scenario: Send from input mode
- **WHEN** the user types text in input mode and presses Enter
- **THEN** the text SHALL be sent to the displayed subagent's inbox
- **AND** the text SHALL appear in the focus view's pending queue row
- **AND** input mode SHALL exit and the selector SHALL regain interactive highlight

#### Scenario: Cancel input mode
- **WHEN** the user presses Esc in input mode
- **THEN** the draft SHALL be discarded without sending
- **AND** input mode SHALL exit and the focus view SHALL remain open

#### Scenario: i is a no-op on terminal subagent
- **WHEN** the focus view displays a terminal (completed / failed / cancelled) subagent and the user presses `i`
- **THEN** no input box SHALL appear
- **AND** the selector SHALL remain the interactive area

#### Scenario: d deletes the head of the queue
- **WHEN** the displayed subagent has one or more queued messages and the user presses `d` (not in input mode)
- **THEN** the focus view SHALL request deletion of the oldest queued message via the message deletion endpoint
- **AND** on success the queue row SHALL reflect the remaining count (or disappear when empty)
- **AND** if the message was already consumed (deletion rejected as not found), the queue item SHALL be removed and the user SHALL see a notice that it was already read
- **AND** when the queue is empty `d` SHALL be a no-op

### Requirement: Focus view subagent selector bar
The focus view SHALL include a subagent selector bar at the bottom of the screen, listing a "main" entry (for returning to the main chat) followed by all real subagents (active and completed) with their status icons and labels. Placeholder/wrapper nodes that carry no execution information SHALL NOT appear in the selector — this includes both 1:1 wrapper nodes (e.g., a "task:" entry wrapping a single subagent) and 1:N grouping nodes (e.g., a "delegate:" entry that groups several sub-tasks but has no events or messages of its own). Grouping nodes SHALL be excluded from the selector, from active/total counts, and from the active-node list used by the status bar. The selector allows direct switching between subagent views without returning to the main chat. The selector SHALL be the sole keyboard-interactive area in the focus view, except while input mode is active (see 「Focus view navigation and exit」).

#### Scenario: Selector shows main entry plus real subagents only
- **WHEN** the focus view is open and there are 3 real subagents (1 running, 2 completed)
- **THEN** the selector SHALL display a "main" entry at index 0 followed by exactly those 3 subagents with their status icons and labels
- **AND** the selector SHALL NOT display any placeholder/wrapper node (e.g., a "task:" entry with no events)
- **AND** the selector SHALL be at least 8 rows tall (including borders) so that the "main" entry plus several subagents are visible without scrolling

#### Scenario: Grouping nodes are excluded from selector and counts
- **WHEN** a `delegate` invocation creates a 1:N grouping node (e.g., "delegate: ...") with up to 8 child sub-task nodes, and the grouping node has no events or messages of its own
- **THEN** the selector SHALL NOT display the grouping node
- **AND** the selector SHALL display the child sub-task nodes as real subagents
- **AND** the active count, total count, and active-node list used by the status bar SHALL exclude the grouping node so its stale "Running" status does not inflate counts
- **AND** the grouping node SHALL remain in the tree as a parent for its children, only filtered from display and counts

#### Scenario: Cursor aligns with current subagent on entry
- **WHEN** the user opens the focus view for subagent "explore" from the status bar
- **THEN** the selector cursor (▶) SHALL start on "explore" (the currently viewed subagent)
- **AND** the current-view marker (●) SHALL also be on "explore", so ▶ and ● are aligned on entry

#### Scenario: Selector scrolls to keep cursor visible
- **WHEN** there are more subagents than visible selector rows and the user navigates the cursor past the bottom of the visible window
- **THEN** the selector SHALL scroll so the cursor remains visible
- **AND** the "main" entry MAY scroll out of view when the cursor is far down the list

#### Scenario: Selector wraps around including main
- **WHEN** the user navigates past the last visible subagent in the selector with ↓
- **THEN** the selection SHALL wrap around to the "main" entry (index 0)
- **AND** navigating past the "main" entry with ↑ SHALL wrap to the last visible subagent

#### Scenario: Selector distinguishes cursor from current view
- **WHEN** the focus view is displaying subagent "explore" and the cursor is on a different subagent
- **THEN** the selector SHALL visually distinguish the currently viewed subagent (● marker) from the cursor position (▶ marker)

#### Scenario: Selector border indicates interactive area
- **WHEN** the focus view is open (not in input mode)
- **THEN** the selector border SHALL be highlighted (active color) to indicate it is the interactive area
- **AND** the timeline border SHALL be dimmed to indicate it is read-only

#### Scenario: Completed subagents are dimmed
- **WHEN** a subagent in the selector has completed (Completed, Failed, or Cancelled) and is still within the removal window
- **THEN** the selector SHALL render that subagent's label in a dimmed color while keeping its status icon
- **AND** the subagent SHALL remain navigable and switchable until it is removed

#### Scenario: Completed subagents are removed after a delay
- **WHEN** a subagent completed more than N seconds ago (default 10)
- **THEN** the selector SHALL no longer display that subagent
- **AND** the wrap-around length SHALL reflect the reduced visible list
- **AND** the currently viewed subagent SHALL be exempt from removal so its timeline remains accessible

#### Scenario: Removal state persists across focus view sessions
- **WHEN** a subagent completed more than N seconds ago and the user exits and re-enters the focus view
- **THEN** that subagent SHALL still not appear in the selector
- **AND** the completion timestamp SHALL be reset when a new turn starts (subagent tree cleared)

### Requirement: Focus view event type visual distinction
Each event type in the focus view timeline SHALL be visually distinguishable by color and icon, so users can quickly scan the execution flow.

#### Scenario: Thought event display
- **WHEN** a Thought event is displayed in the timeline
- **THEN** it SHALL be rendered with a 💬 icon and a muted color, with the full model text wrapped to the terminal width

#### Scenario: Action event display
- **WHEN** an Action event (tool call) is displayed
- **THEN** it SHALL be rendered with a 🛠 icon and a blue accent color, showing `tool_name("params_summary")`

#### Scenario: ToolResult event display
- **WHEN** a ToolResult event is displayed
- **THEN** it SHALL be rendered with a ✅ or ❌ icon based on success, with a green or red accent color, showing the result summary

#### Scenario: Error event display
- **WHEN** an Error event is displayed
- **THEN** it SHALL be rendered with a ❌ icon and red color, showing the error message and error type

#### Scenario: Completion event display
- **WHEN** a Completion event is displayed
- **THEN** it SHALL be rendered with a ✅ icon and green color, showing the completion status and optional summary

### Requirement: Focus view pending-message queue row

While the focus view displays a subagent that has one or more messages waiting to be consumed, the focus view SHALL render a pending queue row directly below the header showing the number of queued messages and the text of the oldest queued message. The row SHALL disappear when the queue becomes empty. When the displayed subagent reaches a terminal state with messages still queued, the queue SHALL be cleared and the row SHALL be replaced by a transient notice stating that the subagent ended with N messages undelivered; the transient notice SHALL be displayed for no more than 5 seconds. The queue SHALL be keyed per subagent so that switching the displayed subagent shows that subagent's own queue.

#### Scenario: Queue row appears after sending
- **WHEN** the user sends a message from input mode
- **THEN** a queue row SHALL appear below the header showing 1 queued message and its text

#### Scenario: Queue row updates on consumption
- **WHEN** the displayed subagent consumes a queued message
- **THEN** the queue row SHALL show the remaining count
- **AND** the consumed message SHALL appear in the timeline as a user message without the steering envelope
- **AND** the row SHALL disappear once the queue is empty

#### Scenario: Queue row is per subagent
- **WHEN** subagent A has 2 queued messages and subagent B has none
- **AND** the user switches the focus view from A to B
- **THEN** the queue row SHALL not be shown for B
- **AND** switching back to A SHALL show the queue row with 2 queued messages

#### Scenario: Terminal subagent clears the queue
- **WHEN** the displayed subagent reaches a terminal state with 2 messages still queued
- **THEN** the queue SHALL be cleared
- **AND** the focus view SHALL show a notice that the subagent ended with 2 messages undelivered
