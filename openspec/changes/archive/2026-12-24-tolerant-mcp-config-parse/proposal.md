## Why

`settings.json` 中单个 MCP server 条目与 `McpConfig` schema 不匹配时（真实案例：`"type": "http"` + `url` 的远程 MCP 条目缺少 `command` 字段），整个配置文件反序列化失败，应用启动直接报错退出（`missing field \`command\``）。一个非关键字条目不应使整个应用不可用。

## What Changes

- `integrations.mcp_servers` 列表反序列化改为逐条目容错：schema 不匹配的条目（如缺 `command`、`args` 类型错误）跳过并记录警告，不再让整个 settings.json 解析失败
- `McpConfig` 的列表/可选字段（`args`、`env`、`cwd`、`status`、`capabilities`、`auto_start`、`filesystem_path`）补 `#[serde(default)]`，手写配置省略字段时可正常解析
- `command` 保持必填语义：缺失时该条目无法标识为可执行 server，按坏条目跳过处理
- 不改变 MCP 连接与传输行为本身；HTTP/SSE 型远程 MCP 传输支持不在本 change 范围（用户侧可用 mcp-remote 桥接）

## Capabilities

### New Capabilities

- `mcp-config-tolerant-parsing`: settings.json 中 MCP server 条目的容错解析行为——坏条目跳过并警告，好条目不受影响，应用可正常启动

### Modified Capabilities

（无——现有规格均未覆盖配置条目解析容错行为）

## Impact

- `src/config/mcp_config.rs`：`McpConfig` 字段 default 与列表级容错反序列化
- `src/config/mod.rs`：`load_from_disk` 路径不变，容错经由字段级反序列化生效
- 测试：config 模块单元测试；含坏条目配置的启动回归验证
- 已知取舍：被跳过的坏条目不会保留在内存中，应用下次保存 settings.json 时不会写回（警告提示用户，配合手动备份恢复）
