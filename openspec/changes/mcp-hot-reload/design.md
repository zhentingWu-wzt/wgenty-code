# Design: mcp-hot-reload

## Context

当前 MCP 生命周期分散在三处且互不知晓：daemon 启动时 `connect_configured_tools`（`src/daemon/state.rs:1459`）一次性注册工具；`settings.json` watcher（`src/config/watcher.rs`）只更新 `SettingsHandle`；`McpClientSession::call_tool` 断线重连复用启动时的 `config` 克隆。因此配置变更只能重启 daemon。`ToolRegistry` 已有 `tool_sources: name → server` 映射与 `register_external`/`remove_tool`，具备按 server 清理的基础设施；`McpManager.servers: RwLock<HashMap<name, McpServerConnection>>` 提供连接状态的单一事实源。

## Goals / Non-Goals

**Goals:**
- 一条统一的增量重载路径，供 watcher 自动触发、`/mcp reload` 与 HTTP 端点共用
- 复用启动路径的既有语义（codegraph 注入、auto_start 过滤、15s 超时、失败隔离、`build_tool_proxies` 名称规则）
- 结果可观测：每 server 动作 + 失败原因，回显给 `/mcp` 用户并记入日志

**Non-Goals:**
- 不做配置编辑 UI（McpPanel 已有 add/remove 走 `add_server`/`remove_server`，它们写盘后自然被 watcher 路径收敛）
- 不改 headless/CLI 直连路径（`cli/headless_runtime.rs` 一次性运行，无热重载需求）
- 不做 per-session 工具集——全局 registry 保持单一事实源

## Decisions

### D1: 重载计划 = 纯函数 diff，执行 = 复用 connect_server

`plan_reload(old: &[McpConfig], new: &[McpConfig]) -> ReloadPlan` 纯函数产出三类动作：`Connect(name)`（新条目）、`Reconnect(name)`（连接参数变化的既有条目）、`Remove(name)`（消失条目）；参数相等的条目 `unchanged`。变更比较用启动无关字段全集（name/command/args/env/cwd/auto_start）——`status` 是运行时状态不参与。执行器对 Connect/Reconnect 统一走既有 `connect_server`（先 `stop_server` 语义化断开），Remove 走 `stop_server` + 工具清理。

备选：整表重建（全部断开重连）实现更简单，但打爆所有活跃连接、慢（每个 15s 超时上限），且与"增量"目标冲突。纯函数 diff 可独立单测，执行器保持薄。

### D2: 工具清理按 server 名批量移除

`ToolRegistry` 新增 `remove_external_tools_for(server_name) -> usize`：在 `tools` 与 `tool_sources` 两把写锁下移除该 server 的所有 external 工具，返回数量用于日志。重连/新增后由 `register_external` 重新注册（沿用既有名称冲突规则），`reserved` 名单从 registry 现有工具名重建，保证与启动路径同构。

备选：逐工具 diff（对比新旧工具列表只增删差异）——复杂度高收益低（工具发现是连接的一部分，重连本身就刷新了列表），仅在 unchanged 的 server 上才有纯工具级 diff 的可能，放弃。

### D3: watcher 回调内做 MCP 配置指纹比较，只派发异步任务

watcher 的 `on_change` 在专用线程回调，不能阻塞：比较 `new_settings.integrations.mcp_servers` 与快照的归一化指纹（过 codegraph 注入后的最终形态）。有差异时 `tokio::spawn` 重载任务并更新快照；无差异仅更新快照。用 `tokio::sync::Mutex` 串行化"进行中重载"防止 watcher(500ms 轮询) 与 `/mcp reload` 并发双跑；晚到的配置在锁释放后再次对比（去重 + 收敛）。

### D4: HTTP 端点复用同一执行器，返回结构化摘要

`POST /api/v1/mcp/reload` → `{ changed: bool, actions: [{ name, action, error? }] }`，handler 调用与 watcher 相同的执行入口（拿 `settings_handle` 当前值），不做独立的第二条重载实现。成功后广播 `ConfigChanged`（既有全局事件），Web/TUI 面板自会刷新。

### D5: `/mcp` 命令最小闭环

TUI：在输入路由的内置命令区新增 `/mcp`（对齐 `/compact` 等的处理位置），无参数→本地 push 状态列表（`list_servers_for_settings` 直读 handle）；`/mcp reload`→调用 daemon 端点并回显摘要。Web：`SLASH_COMMANDS` 注册 `/mcp`，`App.handleCommand` 分发到本地消息 + `client.reloadMcp()`。两端命令不进入模型对话。

备选：把 `/mcp` 做成插件命令——插件系统面向可分发生态，内置核心命令不应依赖插件加载时序。

## Risks / Trade-offs

- [运行中 turn 正持有某工具的 `Arc`，重载期间调用旧 session] → `Arc<dyn Tool>` 持有代理，代理持有 caller session `Arc`，旧子进程在被 drop 前仍可响应；`McpClientSession` 断线自动重连已兜底。进程终止后调用收到可读错误（closed stdout/timeout 已被 `is_connection_error` 覆盖）
- [watcher 与手动 reload 并发] → D3 的互斥锁 + 锁内二次对比配置，最坏情况多跑一次空 diff
- [`remove_server`（McpPanel 删除按钮）写盘后 500ms 内 watcher 又跑一次] → 幂等 diff 使第二次成为 no-op
- [registry 写锁与高频 `list()` 竞争] → 移除/注册按 server 批量进行，锁窗口小且为短暂写锁；可接受
- [`Settings::load` 失败（半写状态）] → watcher 已有 warn + 不更新 handle 的行为；reload 端点直接返回 400 可读错误

## Migration Plan

纯增量：新端点只增、命令只增、既有 CLI/面板行为不变。回滚 = revert 提交，无数据迁移。

## Open Questions

（无——codegraph 注入、超时常量、事件广播均沿用既有行为，无待定决策。）
