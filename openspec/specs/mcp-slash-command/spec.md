# mcp-slash-command Specification

## Purpose
在 TUI 与 Web 端提供 `/mcp` 斜杠命令：查看 MCP server 状态列表、通过 `/mcp reload` 手动触发 MCP 配置热重载并回显结果摘要。

## Requirements

### Requirement: /mcp 状态列表

用户在 TUI 或 Web 输入 `/mcp`（无参数）时，系统 SHALL 显示当前 MCP server 列表：每个 server 的名称、连接状态与工具数量。

#### Scenario: TUI 显示状态列表

- **WHEN** 用户在 TUI 输入框输入 `/mcp` 并回车
- **THEN** 输入不被发送给模型，界面显示各 MCP server 的名称、状态与工具数

#### Scenario: Web 显示状态列表

- **WHEN** 用户在 Web 聊天输入框输入 `/mcp` 并发送
- **THEN** 消息不进入模型对话，页面以本地消息形式展示各 MCP server 的名称、状态与工具数

### Requirement: /mcp reload 触发热重载

用户输入 `/mcp reload` 时，系统 SHALL 调用 MCP 热重载流程，并将结果摘要（各 server 动作与失败原因）作为系统/本地消息回显给用户。

#### Scenario: 重载成功回显摘要

- **WHEN** 用户输入 `/mcp reload` 且重载完成
- **THEN** 用户看到各 server 的处理动作（如 reconnected/added/removed）汇总；命令本身不进入模型对话

#### Scenario: 重载请求失败回显错误

- **WHEN** 用户输入 `/mcp reload` 且重载调用失败（daemon 不可达等）
- **THEN** 用户看到可读的错误提示

### Requirement: /mcp 命令可补全

TUI 与 Web 的斜杠命令补全数据源 SHALL 包含 `/mcp`（描述含状态与 reload 子命令说明），与其他内置斜杠命令一致。

#### Scenario: 输入斜杠可见 /mcp

- **WHEN** 用户在 TUI 或 Web 输入 `/` 触发命令补全
- **THEN** 补全列表包含 `/mcp`
