# Tasks: tolerant-mcp-config-parse

- [x] 1. `McpConfig` 可选字段补 `#[serde(default)]`；在 `Settings.integrations.mcp_servers` 挂接列表级容错反序列化（坏条目跳过 + `tracing::warn!` 警告）
- [x] 2. 单元测试：坏条目（缺 `command`/http 型/非对象）跳过且好条目保留；最小条目（仅 name+command）按默认值解析
- [x] 3. 回归验证：config 相关 `cargo test` 通过；含 http 型坏条目的 settings.json 下 daemon 可启动且跳过该条目
