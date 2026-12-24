## 方案

`src/config/mcp_config.rs`：

1. `McpConfig` 的 `args`、`env`、`cwd`、`status`、`capabilities`、`auto_start`、`filesystem_path` 字段加 `#[serde(default)]`（缺省值与 `McpConfig::default()` 一致；`status` 已有自定义 Deserialize，缺省值 `Unknown`）。
2. 在 `Settings` 的 `mcp_servers` 字段（`src/config/services.rs`）用 `#[serde(default, deserialize_with = "...")]` 挂接列表级容错函数：逐条目先解析为 `serde_json::Value`，再尝试转成 `McpConfig`；单条目失败时 `tracing::warn!`（含条目 `name` 字段值与 serde 错误信息）并跳过，不影响其余条目。

`command` 保持必填：它是"条目是否为可执行 stdio server"的身份字段，缺失即整条跳过，符合 spec 的坏条目语义。

`Settings::load_from_disk()`（`src/config/mod.rs`）不需要改动——容错在字段级反序列化层生效，`from_value` 整体调用不再因单条目失败而失败。

## 取舍

- **坏条目不保留**：跳过的条目不进入内存列表，应用下次保存 settings.json 时不会写回。缓解：警告日志明确指出被跳过的条目与原因；用户按本会话先例可自行备份恢复。完整的"保留原始条目"需要引入 raw capture 结构，超出 tweak 范围。
- **警告通道**：用 `tracing::warn!`，与项目现有配置告警一致；不新增 Settings 字段，不阻塞启动。
- **HTTP/SSE 传输支持**：明确不做（独立功能）；用户侧以 `npx mcp-remote <url>` stdio 桥接为当前方案。

## 测试策略

- config 模块单元测试（`src/config/mcp_config.rs` / `services.rs` 既有测试风格）：
  - 含缺 `command` 条目的 settings JSON 可解析，坏条目被跳过，好条目保留
  - 仅含 `name`+`command` 的最小条目按默认值解析
  - 非对象条目（如字符串）同样跳过不致命
- 手动回归：将 http 型 atlassian 条目临时放回 settings.json，`cargo run --features daemon -- daemon --port 8371` 能启动且该条目被跳过（恢复原配置后清理）
