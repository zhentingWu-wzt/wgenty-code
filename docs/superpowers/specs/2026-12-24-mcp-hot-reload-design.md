---
comet_change: mcp-hot-reload
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-25-mcp-hot-reload
status: final
---

# Design Doc: mcp-hot-reload

MCP 配置热重载（无 daemon 重启）+ `/mcp` 斜杠命令。canonical spec 见 `openspec/changes/mcp-hot-reload/specs/`。

## 1. 现状与问题

MCP 生命周期分散三处且互不知晓：

- daemon 启动：`state.rs` 后台任务调 `McpManager::connect_configured_tools(&settings, &mut reserved)` 拿回 `Vec<Box<dyn Tool>>`，用 `registry.register()` 逐个插入——**不写 `tool_sources` 映射**
- watcher：`config/watcher.rs` 只更新 `SettingsHandle`，不触 MCP
- 断线重连：`McpClientSession::call_tool` 用启动时的 config 克隆 re-spawn

后果：改 `settings.json` 的 `integrations.mcp_servers` 只能重启 daemon；`/mcp restart` 不是命令，输入直接发给模型。

## 2. 架构（方案 A，用户已确认）

```
settings.json 变更 ──▶ watcher(on_change, 专用线程)
                        │ 指纹比较(过 codegraph 注入后的归一化形态)
                        │ 有差异 → tokio::spawn(reload_task)
                        ▼
              ┌─ reload 互斥锁 (tokio::Mutex) ─┐   POST /api/v1/mcp/reload
              │  锁内二次对比(收敛+去重)        │◀──────────────────────┘
              ▼                                │
        McpManager::reload(settings)           │
              │ plan_reload(old, new)          │ 同一执行器
              │ 纯函数 diff                     │
              ▼                                │
   Connect/Reconnect → connect_server(注入式)  │
   Remove → stop_server + registry 清理        │
              │                                │
              ▼                                ▼
   agent ToolRegistry: remove_external_tools_for(server)
                        + register_external(server, proxy)
              │
              ▼ 广播 ConfigChanged（全局事件，面板自刷）
```

### 2.1 组件与职责

| 单元 | 职责 | 依赖 |
|---|---|---|
| `plan_reload(old, new) -> ReloadPlan`（mcp/mod.rs） | 纯函数 diff：`Connect(name)` / `Reconnect(name)` / `Remove(name)` / unchanged；比较 command/args/env/cwd/auto_start（status 是运行时态不比） | 无 |
| `resolve_effective_configs(settings)`（mcp/mod.rs） | 统一 codegraph 注入 + cwd 归一（`list_servers_for_settings` 与 reload/启动共用，消除三处重复） | settings |
| `McpManager::reload(settings) -> ReloadSummary` | 持互斥锁执行 plan；Connect/Reconnect 走 `connect_server`（先 stop）；Remove 走 `stop_server` + `remove_external_tools_for`；失败进 summary 继续 | agent registry（新增引用）、连接函数 |
| `ToolRegistry::remove_external_tools_for(server) -> usize`（tools/mod.rs） | 清 `tools` + `tool_sources` 中该 server 的全部 external 工具 | 无 |
| daemon state 挂接（state.rs） | McpManager set agent registry；watcher 回调派发；reload 互斥任务管理 | McpManager、watcher |
| `POST /api/v1/mcp/reload`（handlers/mcp.rs） | 调同一执行入口（读 `settings_handle` 当前值），返回摘要，广播 `ConfigChanged` | DaemonState |
| TUI `/mcp`（tui/app/input.rs + completion.rs） | 无参→本地状态列表；`reload`→调端点回显摘要；补全注册 | tui client |
| Web `/mcp`（slashCommands.ts + App.tsx + client.ts） | 同上，本地消息渲染 | DaemonClient |

### 2.2 关键数据结构

```rust
// mcp/mod.rs
pub enum ReloadAction { Connect, Reconnect, Remove }
pub struct ReloadPlan { pub actions: Vec<(ReloadAction, McpConfig)> } // unchanged 不入 plan
pub struct ServerReloadOutcome {
    pub name: String,
    pub action: ReloadAction,
    #[serde(default)] pub skipped: bool, // 有意不执行（auto_start=false 等）：成功空操作
    pub error: Option<String>,
}
pub struct ReloadSummary { pub changed: bool, pub outcomes: Vec<ServerReloadOutcome> }
```

### 2.3 注册路径统一（修正 open 阶段 D2 缺陷）

- `connect_configured_tools` 唯一调用方是 `state.rs`（headless 走 `build_tool_proxies` 自组装，已核实）
- McpManager 持 `agent_registry: RwLock<Option<Arc<ToolRegistry>>>`（daemon 启动 set；CLI 直连场景为 None 时行为退化为现状）
- 启动与重载统一 `register_external(server, proxy)`（写 sources）+ `remove_external_tools_for`，清理对启动注册的工具同样有效
- `reserved` 名单不再由调用方维护：注册时从 registry 现有工具名重建，保证名称冲突规则与启动路径同构

## 3. 并发与生命周期

- **重载互斥**：`reload_mutex: tokio::sync::Mutex<()>`；所有入口（watcher 派发、HTTP 端点、`/mcp reload`）经同一执行器拿锁；锁内用 `settings_handle` 当前值二次 diff，配置未变则空跑返回 `changed: false`
- **watcher 回调不阻塞**：`on_change` 在 watcher 专用线程，仅做内存比较 + spawn；指纹 = `resolve_effective_configs` 后的 Vec 序列化
- **运行中 turn**：`Arc<dyn Tool>` 代理持 caller session `Arc`，旧子进程 drop 前可响应；进程死后调用走 `is_connection_error` 可读错误（既有行为）；被移除工具的后续调用收"工具不存在"类错误
- **首启竞态**：watcher 首个周期记 baseline 不触发，启动后台连接任务与首次重载天然错开；即便重叠，互斥锁 + 二次 diff 收敛
- **`start_server`/`stop_server`（面板按钮）与 reload 并发**：二者均持 `servers` 写锁，天然互斥；面板 add/remove 写盘后由 watcher 路径收敛（幂等 diff 使第二次 no-op）

## 4. 错误处理

- 单 server 连接失败：`connect_server` 已把 Error 状态写进 `McpServerConnection.last_error`；reload 将 error 文本进 outcome，继续处理其余 server（spec 失败隔离）
- **失败重试记账（`pending_retry`，final review I1 修正）**：仅靠"失败项保留旧快照使下一次 reload 能重试"的旧论断不完整——快照回滚只恢复**配置态**；Reconnect 失败时旧 session 已杀、旧工具已移除，若用户随后把配置改回旧值，`plan_reload(old == new)` 得出空 plan → `changed:false` → 工具静默永久丢失。因此 `McpManager` 另持 `pending_retry: std::sync::Mutex<HashSet<String>>`（同步段短持有、不跨 await）：action 失败记名、成功（含 skipped）清名；下一次 reload 在 diff plan 之外对未覆盖的记名强制补发 action——new 有该名字且 old 有 → Reconnect（取 new）；new 有 old 无 → Connect（取 new）；new 无 → Remove（取 old）；old/new 均无 → 陈旧记名直接清除。补发成功即重建运行态（session + 工具）并清名
- 有意跳过的 action（auto_start=false / filesystem 内建 / codegraph skip）在 outcome 中标注 `skipped: true`（成功空操作，非 error），HTTP DTO / TUI / Web 三端透传并渲染为"⏭ skipped"，避免"connect ✅"的成功假象
- `Settings::load` 失败：watcher 既有 warn + 不更新 handle；reload 端点 400 + 可读错误
- 全部失败：summary.changed=true + outcomes 全 error，daemon 不崩

## 5. 测试策略

| 层 | 内容 |
|---|---|
| 纯函数 | `plan_reload` 表格驱动：新增/删除/参数变更（逐字段）/unchanged/status 不参与比较 |
| registry | `remove_external_tools_for`：单 server、多 server、前缀冲突名（`other__tool`）、非该 server 工具不受影响 |
| 执行器 | 注入 fake 连接函数（返回预置 tools/Err）：Connect/Reconnect/Remove/unchanged、单 server 失败隔离、codegraph 注入保留、agent registry None 时退化 |
| daemon | `handlers/tests.rs` 增 reload 端点契约：幂等（无变化→changed:false）、摘要结构、鉴权沿用 |
| TUI | `/mcp` 输入路由分支 + completion 注册（沿用现有命令测试模式；不可测部分走手动验证脚本） |
| Web | `slashCommands.test.ts`：`/` 列表含 `/mcp`、过滤命中；App 分发 reload 调用（mock client） |
| 门槛 | `cargo fmt` + `cargo test -p wgenty-code mcp`；web `vitest` + `tsc --noEmit`；`openspec validate --strict` |

## 6. 风险与缓解

- [McpManager 新增 registry 依赖] → None 退化路径保 CLI 兼容；daemon 是唯一真实消费者
- [registry 写锁与高频 `list()` 竞争] → 按 server 批量、短窗口；与启动注册同一模式
- [锁内二次 diff 仍可能滞后于刚写盘的配置] → 下一轮 watcher 触发收敛（500ms 级）
- [指纹比较用注入后形态] → codegraph 安装状态变化（如安装 codegraph 后）也触发重载，符合"重载路径沿用注入规则"的 spec 要求

## 7. 明确不做

- 配置编辑 UI（McpPanel 已有 add/remove）
- headless/CLI 直连热重载
- per-session 工具集、工具级 diff（unchanged server 不动）
