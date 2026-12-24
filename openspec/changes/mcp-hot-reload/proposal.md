## Why

`~/.wgenty-code/settings.json` 中 MCP server 配置的修改目前只能通过重启 daemon 生效：MCP 工具只在 daemon 启动时通过 `connect_configured_tools` 注册一次；settings watcher 只刷新显示用的 handle 不重连 MCP；`McpClientSession` 断线重连用的也是启动时的旧配置。用户按 Claude Code 习惯输入 `/mcp restart` 没有任何效果（该斜杠命令不存在，输入被当作普通消息发给模型），Web 端 McpPanel 的 start/stop 也只影响连接状态、不会把新工具注册给 agent。

## What Changes

- 新增 `McpManager` 增量重载：对比新旧 `mcp_servers` 配置，仅重连有变更（command/args/env/cwd/auto_start 变化）的 server，shutdown 并移除已删除条目的连接与工具，新条目按 `auto_start` 连接；codegraph 自动注入逻辑在重载路径同样生效
- `ToolRegistry` 新增按来源 server 批量移除 external 工具的能力（基于现有 `tool_sources` 映射），移除后按新会话重新注册，保障名称冲突规则一致
- daemon 侧挂接：`settings.json` 文件 watcher 的回调在 MCP 配置变化时触发后台热重载；新增 `POST /api/v1/mcp/reload` 端点手动触发；重载完成后广播 `ConfigChanged` 全局事件
- 新增 `/mcp` 斜杠命令（TUI + Web）：无参数显示 MCP server 状态列表；`/mcp reload` 触发热重载并回显结果摘要
- 单个 server 连接失败记录 `last_error` 并继续，不影响其他 server 与重载整体结果

## Capabilities

### New Capabilities

- `mcp-hot-reload`: 修改 MCP server 配置后无需重启 daemon，agent 可用工具集自动增量更新；含按 server 清理工具、失败隔离与手动触发接口
- `mcp-slash-command`: TUI 与 Web 端 `/mcp` 斜杠命令——查看 MCP server 状态、`/mcp reload` 手动触发热重载

### Modified Capabilities

（无——`tui-command-completion` 覆盖插件命令补全，`/mcp` 作为内置命令注册进同一 completion 数据源，不改变其既有规格行为；`mcp-config-tolerant-parsing` 的容错解析行为不变，重载路径复用同一 `Settings::load`。）

## Impact

- **代码**：`src/mcp/mod.rs`（重载计划与执行）、`src/tools/mod.rs`（按 server 移除）、`src/daemon/state.rs`（watcher 挂接、重载任务）、`src/daemon/handlers/mcp.rs` + `src/daemon/routes.rs`（reload 端点）、TUI 输入处理与补全注册、`web/src/components/slashCommands.ts`、`web/src/api/client.ts`、`web/src/App.tsx`
- **API**：新增 `POST /api/v1/mcp/reload`（只增不改，无 breaking）
- **依赖**：无新 crate
- **风险**：运行中 turn 与重载并发（registry 为 RwLock，需测试覆盖）；watcher 触发与手动 `/mcp reload` 并发去重
