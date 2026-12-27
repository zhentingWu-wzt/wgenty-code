## MODIFIED Requirements

### Requirement: REQ-HEA-003 — variable expansion

Hook 命令执行前 MUST 展开 `%tool%` 和 `%input%` 变量。此外，`HookContext.variables` 中的每个键 `key` MUST 可在 hook 命令中以 `%key%` 引用，其值 MUST 经 shell 转义后替换。`HookManager` 构造 `PreToolUse` / `PostToolUse` / `Stop` / `Notification` 上下文时 MUST 在 `variables` 中填充通用键（`event`、`session_id`，以及 Stop 的 `stop_reason`、error 时追加的 `error_summary`），使命令 hook 可统一使用 `%session_id%`、`%stop_reason%` 等变量。构造函数 MUST NOT 写入名为 `tool` 或 `input` 的键。

#### Scenario: %tool% expansion
- GIVEN hook 命令 = "echo %tool%"
- WHEN TaskCreate 工具触发 hook
- THEN 展开后命令包含 "TaskCreate"

#### Scenario: %input% expansion with shell escaping
- GIVEN tool_input 包含引号
- WHEN 变量展开执行
- THEN 输入值被 shell-escaped

#### Scenario: %<variables-key>% expansion for Stop
- GIVEN `Stop` hook 命令 = "echo %stop_reason% %session_id%"
- WHEN 一个 server-side turn 以 `stop_reason = "error"` 结束
- THEN 展开后命令包含 `error` 与真实 session ID
- AND `error_summary` 的值被 shell-escaped

#### Scenario: variables keys do not shadow %tool% / %input%
- GIVEN 一个 `PreToolUse` hook 命令同时包含 `%tool%` 与 `%session_id%`
- WHEN 变量展开执行
- THEN `%tool%` 展开为工具名，`%session_id%` 展开为会话 ID
- AND 上下文构造函数未向 `variables` 写入 `tool` 或 `input` 键
