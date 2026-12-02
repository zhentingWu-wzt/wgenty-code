# Spec: tool-call-display-language

## Purpose

Defines how tool invocations in the agent timeline are rendered as natural-language sentences describing what the tool is doing, on both the TUI and the Web frontend, in English and Chinese.

## ADDED Requirements

### Requirement: Tool calls are rendered as natural-language sentences

Each tool invocation shown in the chat timeline SHALL be accompanied by a human-readable sentence describing the action, composed from the tool name and its key argument(s), rather than only the raw tool name and a bare parameter value.

#### Scenario: Reading a file

- **WHEN** the `file_read` (or `read_file`) tool is invoked with `path = "src/tui/util.rs"`
- **THEN** the timeline entry reads as a sentence equivalent to "Read file src/tui/util.rs" (English) or "读取文件 src/tui/util.rs" (Chinese)

#### Scenario: Searching with a scope

- **WHEN** the `grep` tool is invoked with `pattern = "tool_call"` and `path = "src/tui"`
- **THEN** the timeline entry reads as a sentence equivalent to "Searched for \"tool_call\" in src/tui" (English) or "在 src/tui 中搜索 \"tool_call\"" (Chinese)

#### Scenario: Running a command

- **WHEN** the `execute_command` (or `exec_command`) tool is invoked with `command = "cargo test"`
- **THEN** the timeline entry reads as a sentence equivalent to "Ran `cargo test`" (English) or "运行 `cargo test`" (Chinese)

#### Scenario: Editing files via patch

- **WHEN** the `apply_patch` tool is invoked with a patch touching 3 files
- **THEN** the timeline entry aggregates the files, reading as a sentence equivalent to "Edited 3 files" (English) or "编辑了 3 个文件" (Chinese), rather than dumping raw patch text

#### Scenario: Spawning a subagent

- **WHEN** the `task` tool is invoked with a subagent type and description
- **THEN** the timeline entry includes the subagent type and a short description, e.g. "Spawned explore subagent: analyze tool display" (English) or "派出 explore 子代理：analyze tool display" (Chinese)

### Requirement: Running tools use progressive tense

While a tool is still executing, its timeline entry SHALL use a progressive/ongoing form distinct from the completed form.

#### Scenario: Tool in progress

- **WHEN** a `file_read` tool call has started but not yet returned
- **THEN** the timeline entry reads as an ongoing action, e.g. "Reading src/tui/util.rs…" (English) or "正在读取 src/tui/util.rs…" (Chinese)

#### Scenario: Tool completes

- **WHEN** that same tool call returns its result
- **THEN** the timeline entry switches to the completed form ("Read file …" / "读取文件 …") without changing the identifying argument

### Requirement: Bilingual support via i18n

Tool descriptions SHALL be available in at least English and Chinese, selected by the user's language setting on each frontend.

#### Scenario: Chinese locale on TUI

- **WHEN** the TUI language is set to Chinese and any mapped tool is invoked
- **THEN** its description sentence is rendered in Chinese

#### Scenario: English locale on Web

- **WHEN** the Web frontend language is English and any mapped tool is invoked
- **THEN** its description sentence is rendered in English

#### Scenario: Missing translation falls back to English

- **WHEN** a description template has no entry for the active language
- **THEN** the English template is used

### Requirement: Unknown tools degrade gracefully

A tool whose name has no specific mapping SHALL still produce a readable generic sentence rather than failing, panicking, or rendering an empty label.

#### Scenario: Unmapped tool

- **WHEN** a tool named `acme_custom_tool` is invoked and has no specific mapping
- **THEN** the timeline entry reads as a generic sentence including the tool name, e.g. "Used acme_custom_tool" (English) or "使用工具 acme_custom_tool" (Chinese)

### Requirement: Long arguments are truncated in the summary

Key argument values embedded in the description sentence SHALL be truncated to keep the summary line readable, without breaking the sentence structure.

#### Scenario: Long command

- **WHEN** a tool's key argument exceeds the configured summary length (nominally ~60 characters)
- **THEN** the sentence embeds a truncated form of the argument ending with an ellipsis, and the sentence remains grammatically intact

#### Scenario: Full detail still available

- **WHEN** the user expands a tool entry (TUI) or opens the tool card (Web)
- **THEN** the full, untruncated arguments remain visible as before

## Non-Goals (out of scope for this capability)

- Grouping or folding of consecutive same-category tool calls
- Changing the expanded detail view of a tool call (args JSON / result body)
- LLM-generated descriptions (all descriptions are deterministic templates)
- Localizing UI chrome outside the tool-call timeline on the Web frontend
