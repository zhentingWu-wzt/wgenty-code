# mcp-config-tolerant-parsing Specification

## Purpose
TBD - created by archiving change tolerant-mcp-config-parse. Update Purpose after archive.
## Requirements
### Requirement: 容错加载 MCP server 条目

应用加载 `settings.json` 时，`integrations.mcp_servers` 列表 SHALL 逐条目解析：与 schema 不匹配的条目 SHALL 被跳过并记录警告，且不得导致整个配置文件解析失败或应用启动失败。

#### Scenario: 含坏条目时应用可启动

- **GIVEN** `settings.json` 的 `mcp_servers` 含一个缺少 `command` 字段的条目（如 `"type": "http"` + `url` 的远程 MCP 条目）
- **WHEN** `Settings::load_from_disk()` 加载配置
- **THEN** 解析成功返回，应用正常启动，其余配置字段全部生效

#### Scenario: 坏条目跳过并记录警告

- **GIVEN** `mcp_servers` 含一个 schema 不匹配的条目
- **WHEN** 配置加载完成
- **THEN** 该条目不出现在 `settings.integrations.mcp_servers` 中，且加载过程记录包含条目标识与失败原因的警告日志

#### Scenario: 好条目不受影响

- **GIVEN** `mcp_servers` 同时含一个坏条目和两个合法 stdio 条目
- **WHEN** 配置加载完成
- **THEN** 两个合法条目完整保留，可正常 auto_start 连接

### Requirement: 可选字段缺省解析

`McpConfig` 的 `args`、`env`、`cwd`、`status`、`capabilities`、`auto_start`、`filesystem_path` 字段 SHALL 支持缺省：手写配置条目省略这些字段时 SHALL 使用与 `McpConfig::default()` 一致的默认值正常解析；`command` 保持必填。

#### Scenario: 手写最小条目解析

- **GIVEN** `mcp_servers` 条目仅含 `name` 与 `command` 两个字段
- **WHEN** 配置加载完成
- **THEN** 该条目正常解析，`args` 为空列表、`auto_start` 等字段取默认值

