---
change: mcp-hot-reload
design-doc: docs/superpowers/specs/2026-12-24-mcp-hot-reload-design.md
base-ref: 13760f306cb882b8fde7a5f553d5e2f94d73e38a
archived-with: 2026-12-25-mcp-hot-reload
---

# MCP 热重载 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 修改 `settings.json` 的 MCP server 配置后无需重启 daemon 即可增量生效，并提供 `POST /api/v1/mcp/reload` 端点与 TUI/Web `/mcp` 斜杠命令。

**Architecture:** 采用设计文档方案 A：`McpManager` 持有 agent `Arc<ToolRegistry>`（`RwLock<Option<Arc<ToolRegistry>>>`，daemon 启动时 set，None 时退化为现状）。`plan_reload(old, new)` 纯函数产生 Connect/Reconnect/Remove 计划；单一执行器 `McpManager::reload` 在 `tokio::Mutex` 内串行执行，watcher 回调与 HTTP 端点共用同一入口；重连/新增后经 `register_external` 注册（写 `tool_sources`），Remove 经 `remove_external_tools_for` 清理。

**Tech Stack:** Rust（tokio、axum、serde）、现有 `src/mcp` / `src/tools` / `src/daemon` 模块；Web 端 TypeScript + React + vitest。无新 crate 依赖。

**设计文档：** `docs/superpowers/specs/2026-12-24-mcp-hot-reload-design.md`（canonical spec：`openspec/changes/mcp-hot-reload/specs/`；任务边界：`openspec/changes/mcp-hot-reload/tasks.md`）

## Global Constraints

- 无新 crate 依赖；无 breaking API 变更（`POST /api/v1/mcp/reload` 为新增）。
- 启动路径 `connect_configured_tools` 唯一调用方为 `src/daemon/state.rs:1459` 一带的后台任务；headless 走 `build_tool_proxies` 自组装，不受影响，不得改动 headless 行为。
- `plan_reload` 比较字段仅 `command`/`args`/`env`/`cwd`/`auto_start`；`status` 是运行时态，不参与比较。
- codegraph 自动注入规则必须在启动与重载路径一致（抽 `resolve_effective_configs` 共用）。
- `McpManager.agent_registry` 为 `None` 时（CLI 直连场景）行为退化为现状：只连接并记录 `servers` 状态，不触碰任何 registry。
- 重载互斥使用 `tokio::sync::Mutex<()>`；watcher 回调（专用线程）内只允许内存比较 + `tokio::spawn`，不得阻塞。
- 单 server 失败必须隔离：error 文本进 outcome，继续处理其余 server，daemon 不崩。
- 提交信息使用英文 conventional commit（如 `feat(mcp): ...`），代码注释可中文。
- 每个 Task 完成后运行其验证命令并 commit；最终验证门槛：`cargo fmt` + `cargo test -p wgenty-code mcp`；web `vitest run` + `tsc --noEmit`；`openspec validate mcp-hot-reload --strict`。

## File Structure

| 文件 | 职责 | 操作 |
|---|---|---|
| `src/mcp/mod.rs` | `ReloadPlan`/`ReloadSummary` 类型、`plan_reload` 纯函数、`resolve_effective_configs`、`McpManager::reload` 执行器、启动路径改造、单测 | Modify |
| `src/tools/mod.rs` | `ToolRegistry::remove_external_tools_for` + 单测 | Modify |
| `src/daemon/state.rs` | DaemonState 新增 `reload_mutex` 字段、启动时 set agent registry、watcher 回调指纹派发、`reload_mcp` 共享执行入口 | Modify |
| `src/daemon/models.rs` | `ReloadMcpResponse` / `McpReloadAction` 响应 DTO | Modify |
| `src/daemon/handlers/mcp.rs` | `reload_mcp_servers` handler | Modify |
| `src/daemon/routes.rs` | 注册 `POST /api/v1/mcp/reload` | Modify |
| `src/daemon/handlers/tests.rs` | reload 端点契约测试（幂等、摘要结构） | Modify |
| `src/tui/client.rs` | `DaemonClient::reload_mcp()` | Modify |
| `src/tui/app/input.rs` | `/mcp` 输入路由分支 | Modify |
| `src/tui/completion.rs` | `CommandEntry` 注册 `mcp` | Modify |
| `web/src/api/types.ts` | `McpReloadResponse` / `McpReloadAction` 类型 | Modify |
| `web/src/api/client.ts` | `DaemonClient.reloadMcp()` | Modify |
| `web/src/components/slashCommands.ts` | `SLASH_COMMANDS` 注册 `/mcp` | Modify |
| `web/src/App.tsx` | `handleCommand` 分发 `/mcp` | Modify |
| `web/src/components/slashCommands.test.ts` | `/mcp` 补全测试扩展 | Modify |

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 1: `plan_reload` 纯函数 + `resolve_effective_configs` 抽取

**Files:**
- Modify: `src/mcp/mod.rs`（类型定义区约 38-47 行之后插入新类型；`list_servers_for_settings` 135-168 行与 `connect_configured_tools` 259-318 行中的注入代码块 264-276 行）
- Test: `src/mcp/mod.rs` 底部新增 `#[cfg(test)] mod reload_plan_tests`

**Interfaces:**
- Consumes: 现有 `McpConfig`（`src/config/mcp_config.rs:14`，字段 `name`/`command`/`args`/`env`/`cwd`/`status`/`capabilities`/`auto_start`/`filesystem_path`）、`crate::config::Settings`。
- Produces:
  - `pub enum ReloadAction { Connect, Reconnect, Remove }`（derive `Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize`，serde snake_case）
  - `pub struct ReloadPlan { pub actions: Vec<(ReloadAction, McpConfig)> }`
  - `pub struct ServerReloadOutcome { pub name: String, pub action: ReloadAction, pub error: Option<String> }`
  - `pub struct ReloadSummary { pub changed: bool, pub outcomes: Vec<ServerReloadOutcome> }`
  - `pub(crate) fn resolve_effective_configs(settings: &crate::config::Settings) -> Vec<McpConfig>` — codegraph 注入 + cwd 归一；daemon watcher 指纹比较复用同一函数
  - `pub(crate) fn mcp_config_fingerprint(settings: &crate::config::Settings) -> String` — `resolve_effective_configs` 的规范化序列化（`env` 排序、server 按 `name` 排序后 `serde_json::to_string`），供 Task 5 watcher 比较
  - `pub(crate) fn plan_reload(old: &[McpConfig], new: &[McpConfig]) -> ReloadPlan`

- [x] **Step 1: 写失败测试（表格驱动）**

在 `src/mcp/mod.rs` 文件末尾（`external_registration_tests` 之后）追加：

```rust
#[cfg(test)]
mod reload_plan_tests {
    use super::*;

    fn cfg(name: &str) -> McpConfig {
        McpConfig {
            name: name.to_string(),
            command: "cmd".to_string(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            status: McpServerStatus::Unknown,
            capabilities: vec![],
            auto_start: true,
            filesystem_path: None,
        }
    }

    #[test]
    fn plan_reload_table() {
        let base = cfg("a");
        let removed = plan_reload(&[base.clone()], &[]);
        assert_eq!(removed.actions.len(), 1);
        assert_eq!(removed.actions[0].0, ReloadAction::Remove);
        assert_eq!(removed.actions[0].1.name, "a");

        let added = plan_reload(&[], &[base.clone()]);
        assert_eq!(added.actions.len(), 1);
        assert_eq!(added.actions[0].0, ReloadAction::Connect);

        let same = plan_reload(&[base.clone()], &[base.clone()]);
        assert!(same.actions.is_empty(), "unchanged server 不进 plan");

        // status 不参与比较
        let mut running = base.clone();
        running.status = McpServerStatus::Running;
        assert!(plan_reload(&[base.clone()], &[running]).actions.is_empty());

        // 逐字段变更均触发 Reconnect
        let mut by_command = base.clone();
        by_command.command = "other".to_string();
        let mut by_args = base.clone();
        by_args.args = vec!["--x".to_string()];
        let mut by_env = base.clone();
        by_env.env.insert("K".to_string(), "V".to_string());
        let mut by_cwd = base.clone();
        by_cwd.cwd = Some(std::path::PathBuf::from("/tmp"));
        let mut by_auto = base.clone();
        by_auto.auto_start = false;
        for variant in [by_command, by_args, by_env, by_cwd, by_auto] {
            let plan = plan_reload(&[base.clone()], &[variant]);
            assert_eq!(plan.actions.len(), 1);
            assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        }
    }

    #[test]
    fn resolve_effective_configs_injects_codegraph_once() {
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = std::path::PathBuf::from("/tmp/proj");
        let configs = resolve_effective_configs(&settings);
        assert!(configs
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case("codegraph")));
        // 已有 codegraph 条目不重复注入
        settings
            .integrations
            .mcp_servers
            .push(McpConfig::codegraph_for_project(&settings.storage.working_dir));
        let configs = resolve_effective_configs(&settings);
        assert_eq!(
            configs
                .iter()
                .filter(|c| c.name.eq_ignore_ascii_case("codegraph"))
                .count(),
            1
        );
    }

    #[test]
    fn mcp_config_fingerprint_ignores_server_and_env_order() {
        let mut a = crate::config::Settings::default();
        let mut first = cfg("a");
        first.env.insert("Z".to_string(), "last".to_string());
        first.env.insert("A".to_string(), "first".to_string());
        let second = cfg("b");
        a.integrations.mcp_servers = vec![first.clone(), second.clone()];
        let mut b = a.clone();
        b.integrations.mcp_servers.reverse();
        b.integrations.mcp_servers[1].env = first
            .env
            .iter()
            .rev()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(mcp_config_fingerprint(&a), mcp_config_fingerprint(&b));

        b.integrations.mcp_servers[0].args.push("--changed".to_string());
        assert_ne!(mcp_config_fingerprint(&a), mcp_config_fingerprint(&b));
    }
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib mcp::reload_plan_tests 2>&1 | tail -20`
Expected: 编译失败，`cannot find function plan_reload` / `cannot find type ReloadAction`。

- [x] **Step 3: 实现类型与纯函数**

在 `McpServerInfo` 定义之后插入：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadAction {
    Connect,
    Reconnect,
    Remove,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReloadPlan {
    pub actions: Vec<(ReloadAction, McpConfig)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerReloadOutcome {
    pub name: String,
    pub action: ReloadAction,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReloadSummary {
    pub changed: bool,
    pub outcomes: Vec<ServerReloadOutcome>,
}

/// 统一 codegraph 注入 + cwd 归一：启动（connect_configured_tools）、
/// 列表（list_servers_for_settings）与重载（reload）共用同一份归一化形态。
pub(crate) fn resolve_effective_configs(
    settings: &crate::config::Settings,
) -> Vec<McpConfig> {
    let mut configs = settings.integrations.mcp_servers.clone();
    if !configs
        .iter()
        .any(|config| config.name.eq_ignore_ascii_case("codegraph"))
    {
        configs.push(McpConfig::codegraph_for_project(
            &settings.storage.working_dir,
        ));
    }
    for config in &mut configs {
        if config.name.eq_ignore_ascii_case("codegraph") && config.cwd.is_none() {
            config.cwd = Some(settings.storage.working_dir.clone());
        }
    }
    configs
}

/// 纯函数 diff：新增 → Connect；参数变更 → Reconnect；消失 → Remove；
/// 未变化（含仅 status 变化）不进 plan。`Remove` 的 config 取旧值。
pub(crate) fn plan_reload(old: &[McpConfig], new: &[McpConfig]) -> ReloadPlan {
    fn differs(a: &McpConfig, b: &McpConfig) -> bool {
        a.command != b.command
            || a.args != b.args
            || a.env != b.env
            || a.cwd != b.cwd
            || a.auto_start != b.auto_start
    }
    let mut actions = Vec::new();
    for old_config in old {
        match new.iter().find(|c| c.name == old_config.name) {
            None => actions.push((ReloadAction::Remove, old_config.clone())),
            Some(new_config) if differs(old_config, new_config) => {
                actions.push((ReloadAction::Reconnect, new_config.clone()))
            }
            Some(_) => {}
        }
    }
    for new_config in new {
        if !old.iter().any(|c| c.name == new_config.name) {
            actions.push((ReloadAction::Connect, new_config.clone()));
        }
    }
    ReloadPlan { actions }
}

/// MCP 配置指纹：对注入后的 effective configs 做规范化序列化，供 watcher
/// 在专用线程内做纯内存比较。`env` 的 HashMap 顺序与 settings 中 server
/// 的排列顺序不应造成伪变化，因此先排序再序列化。
pub(crate) fn mcp_config_fingerprint(settings: &crate::config::Settings) -> String {
    let mut configs = resolve_effective_configs(settings);
    configs.sort_by(|a, b| a.name.cmp(&b.name));
    let normalized: Vec<serde_json::Value> = configs
        .into_iter()
        .map(|config| {
            serde_json::json!({
                "name": config.name,
                "command": config.command,
                "args": config.args,
                "env": config.env.into_iter().collect::<std::collections::BTreeMap<_, _>>(),
                "cwd": config.cwd,
                "auto_start": config.auto_start,
            })
        })
        .collect();
    serde_json::to_string(&normalized).unwrap_or_default()
}
```

- [x] **Step 4: 替换两处重复的注入代码块**

`list_servers_for_settings`（135-168 行）：把 `let mut configs = ...` 到 cwd 归一循环结束的整段（140-152 行）替换为：

```rust
let configs = resolve_effective_configs(settings);
```

`connect_configured_tools`（259-318 行）：把 264-276 行同样替换为：

```rust
let configs = resolve_effective_configs(settings);
```

（`auto_start_configs` 的收集方式不变，仍为 `configs.iter().filter(...)`。）

- [x] **Step 5: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib mcp 2>&1 | tail -20`
Expected: `reload_plan_tests` 3 个测试 PASS，`external_registration_tests` 不回归。

- [x] **Step 6: Commit**

```bash
git add src/mcp/mod.rs
git commit -m "feat(mcp): add plan_reload diff and shared resolve_effective_configs"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 2: `ToolRegistry::remove_external_tools_for`

**Files:**
- Modify: `src/tools/mod.rs`（`register_external` 459-478 行之后插入新方法；`tools` 字段 201 行、`tool_sources` 字段 205 行）
- Test: `src/tools/mod.rs` 底部测试模块新增

**Interfaces:**
- Consumes: 现有 `ToolRegistry { tools: RwLock<HashMap<String, Arc<dyn Tool>>>, tool_sources: RwLock<HashMap<String, String>> }`（std RwLock）、`register`、`register_external`。
- Produces: `pub fn remove_external_tools_for(&self, server_name: &str) -> usize` — 同时清 `tools` 与 `tool_sources`，返回移除数量。

- [x] **Step 1: 写失败测试**

在 `src/tools/mod.rs` 已有的 `external_tool_tests` 模块（883 行）中追加：

```rust
struct DummyTool(&'static str);

#[async_trait::async_trait]
impl Tool for DummyTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "dummy"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok"))
    }
}

#[test]
fn remove_external_tools_for_scopes_to_server() {
    let registry = ToolRegistry::new();
    registry.register_external("alpha", Box::new(DummyTool("shared")));
    registry.register_external("beta", Box::new(DummyTool("shared")));
    registry.register_external("beta", Box::new(DummyTool("beta_only")));

    // beta 的 "shared" 因冲突被命名为 "beta__shared"；alpha 保留原名。
    assert!(registry.get("shared").is_some());
    assert!(registry.get("beta__shared").is_some());

    let removed = registry.remove_external_tools_for("beta");
    assert_eq!(removed, 2);
    assert!(registry.get("beta__shared").is_none());
    assert!(registry.get("beta_only").is_none());
    // alpha 的工具（含同名 "shared"）不受影响
    assert!(registry.get("shared").is_some());
    assert_eq!(registry.tool_sources.read().unwrap().get("shared").unwrap(), "alpha");

    // 幂等：再次移除返回 0
    assert_eq!(registry.remove_external_tools_for("beta"), 0);
}
```

注意：`registry.get` 与 `tool_sources` 字段在同模块测试内可直接访问；测试工具输出使用现有构造器 `ToolOutput::text("ok")`（`src/tools/mod.rs:97`）。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib tools:: 2>&1 | tail -20`
Expected: 编译失败，`no method named remove_external_tools_for found`。

- [x] **Step 3: 实现方法**

在 `register_external` 之后插入：

```rust
/// Remove every external tool contributed by `server_name`, cleaning both
/// the `tools` map and the `tool_sources` mapping. Built-in tools (no
/// source entry) and other servers' tools are untouched. Returns the
/// number of removed tools. Used by MCP hot-reload and server shutdown.
pub fn remove_external_tools_for(&self, server_name: &str) -> usize {
    let names: Vec<String> = self
        .tool_sources
        .read()
        .expect("lock poisoned: tool sources")
        .iter()
        .filter(|(_, source)| *source == server_name)
        .map(|(name, _)| name.clone())
        .collect();
    let mut tools = self.tools.write().expect("lock poisoned: tools");
    let mut sources = self.tool_sources.write().expect("lock poisoned: tool sources");
    for name in &names {
        tools.remove(name);
        sources.remove(name);
    }
    names.len()
}
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib tools:: 2>&1 | tail -20`
Expected: 新测试 PASS，既有 tools 测试不回归。

- [x] **Step 5: Commit**

```bash
git add src/tools/mod.rs
git commit -m "feat(tools): add ToolRegistry::remove_external_tools_for"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 3: `McpManager` 持有 agent registry + 启动路径统一 `register_external`

**Files:**
- Modify: `src/mcp/mod.rs`（`McpManager` 结构体 103-109 行、`new` 120-128 行、`connect_configured_tools` 259-318 行）
- Modify: `src/tools/mod.rs`（`register_external` 459-478 行之后新增 `register_external_prexposed`）
- Modify: `src/daemon/state.rs`（后台 MCP 连接任务 1454-1476 行；删除 reserved 名单提取 1437-1444 行）
- Test: `src/mcp/mod.rs` 的 `external_registration_tests` 扩展

**Interfaces:**
- Consumes: Task 1 的 `resolve_effective_configs`；Task 2 的 `remove_external_tools_for`（本任务未直接调用，Task 4 用）；现有 `build_tool_proxies(server_name, tools, caller, reserved_names) -> Vec<Box<dyn Tool>>`、`ToolRegistry::list()`（`src/tools/mod.rs:504`）、`register_external`。
- Produces:
  - `McpManager` 新字段 `agent_registry: RwLock<Option<Arc<ToolRegistry>>>`（tokio RwLock）
  - `pub async fn set_agent_registry(&self, registry: Arc<ToolRegistry>)`
  - 改造后签名：`pub async fn connect_configured_tools(&self, settings: &crate::config::Settings) -> usize`（返回注册工具数；不再返回 `Vec<Box<dyn Tool>>`，不再接收 `reserved_names`）

- [x] **Step 1: 写失败测试（agent registry None 退化 + 有 registry 时写 sources）**

在 `external_registration_tests` 模块中追加：

```rust
#[tokio::test]
async fn connect_configured_tools_registers_into_agent_registry_when_set() {
    let manager = McpManager::new();
    let agent = Arc::new(crate::tools::ToolRegistry::new());
    manager.set_agent_registry(agent.clone()).await;

    // settings 只含 auto_start=false 的 server + 注入的 codegraph（可能被
    // skip_codegraph 跳过）→ 不发起真实子进程连接，仅验证空配置下不 panic
    // 且 agent registry 可用。真实注册行为由 Task 4 fake 连接函数测试覆盖。
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = std::path::PathBuf::from("/tmp");
    let count = manager.connect_configured_tools(&settings).await;
    assert_eq!(count, 0);

    // None 退化路径：新建 manager 不 set，行为相同（不 panic、返回 0）。
    let plain = McpManager::new();
    assert_eq!(plain.connect_configured_tools(&settings).await, 0);
}
```

（真实连接需要子进程，单测只覆盖"无 auto_start server 时安全空跑 + 签名正确"；注册路径的完整验证在 Task 4 用 fake 连接函数做。）

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib mcp 2>&1 | tail -20`
Expected: 编译失败，`set_agent_registry` 不存在、参数数量不匹配。

- [x] **Step 3: 实现 McpManager 字段与启动路径改造**

`McpManager` 结构体加字段，`new()` 初始化为 `RwLock::new(None)`：

```rust
pub struct McpManager {
    servers: Arc<RwLock<HashMap<String, McpServerConnection>>>,
    tool_registry: Arc<ToolRegistry>,
    resource_manager: Arc<ResourceManager>,
    prompt_manager: Arc<PromptManager>,
    sampling_manager: Arc<SamplingManager>,
    /// daemon 启动时注入的 agent 工具注册表；CLI 直连场景为 None，
    /// 此时 connect/reload 只维护 servers 状态，不触碰任何 registry。
    agent_registry: RwLock<Option<Arc<ToolRegistry>>>,
}

impl McpManager {
    pub async fn set_agent_registry(&self, registry: Arc<ToolRegistry>) {
        *self.agent_registry.write().await = Some(registry);
    }
}

// McpManager::new() 的 struct literal 中追加：
// agent_registry: RwLock::new(None),
```

`connect_configured_tools` 改为内部注册版本：

```rust
/// Connect configured MCP servers and register their remote tools into the
/// agent's native tool registry via `register_external` (writing
/// `tool_sources`, so hot-reload cleanup works for startup-registered tools
/// too). When no agent registry is set (CLI direct mode) tools are built
/// and immediately dropped, preserving the old "no agent tools" behavior.
/// Individual server failures are recorded and logged but never abort startup.
pub async fn connect_configured_tools(&self, settings: &crate::config::Settings) -> usize {
    let configs = resolve_effective_configs(settings);
    let skip_codegraph =
        codegraph::should_skip_codegraph(codegraph::probe_install_state(settings));
    let auto_start_configs: Vec<&McpConfig> = configs
        .iter()
        .filter(|config| config.auto_start && config.name != "filesystem")
        .filter(|config| !(skip_codegraph && config.name.eq_ignore_ascii_case("codegraph")))
        .collect();
    let connect_futures: Vec<_> = auto_start_configs
        .iter()
        .map(|config| async move { (config.name.clone(), self.connect_server(config).await) })
        .collect();
    let results = join_all(connect_futures).await;

    let agent = self.agent_registry.read().await.clone();
    // reserved 名单从 registry 现有工具名重建，名称冲突规则与注册路径同构。
    let mut registered = 0usize;
    match agent {
        Some(registry) => {
            let mut reserved: HashSet<String> =
                registry.list().iter().map(|t| t.name().to_string()).collect();
            for (name, result) in results {
                match result {
                    Ok((session, tools)) => {
                        let caller: Arc<dyn McpToolCaller> = session;
                        let proxies =
                            build_tool_proxies(&name, tools, caller, &mut reserved);
                        for proxy in proxies {
                            // build_tool_proxies 已解析暴露名；直接注册并补写
                            // tool_sources（与 register_external 同语义，避免
                            // 二次加前缀）。
                            registry.register_external_prexposed(&name, proxy);
                            registered += 1;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(server = %name, error = %error,
                            "MCP server unavailable; continuing without its tools");
                    }
                }
            }
        }
        None => {
            for (name, result) in results {
                if let Err(error) = result {
                    tracing::warn!(server = %name, error = %error,
                        "MCP server unavailable; continuing without its tools");
                }
            }
        }
    }
    registered
}
```

注意：本任务只改函数签名与注册路径；`last_effective_configs` 快照字段由 Task 4 加入，本任务暂不写快照。

同时在 `src/tools/mod.rs` 增加一个不做二次加前缀的内部注册入口（`build_tool_proxies` 已解析好暴露名）：

```rust
/// Register a proxy whose exposed name was already de-duplicated by the
/// caller (e.g. `build_tool_proxies`). Writes `tool_sources` so the tool is
/// covered by `remove_external_tools_for`. Semantically identical to
/// `register_external` minus the prefixing pass.
pub fn register_external_prexposed(&self, server_name: &str, tool: Box<dyn Tool>) -> String {
    let exposed_name = tool.name().to_string();
    self.tool_sources
        .write()
        .expect("lock poisoned: tool sources")
        .insert(exposed_name.clone(), server_name.to_string());
    self.tools
        .write()
        .expect("lock poisoned: tools")
        .insert(exposed_name.clone(), Arc::from(tool));
    exposed_name
}
```

`src/daemon/state.rs` 1454-1476 行后台任务改为：

```rust
{
    let mcp_manager = Arc::clone(&mcp_manager);
    let settings = app_state.settings.clone();
    mcp_manager
        .set_agent_registry(Arc::clone(&tool_registry))
        .await;
    tokio::spawn(async move {
        let count = mcp_manager.connect_configured_tools(&settings).await;
        crate::utils::startup_timing::mark("daemon state: mcp tools connected (background)");
        crate::utils::startup_timing::mark("daemon state: mcp tools registered");
        tracing::info!(registered = count, "background MCP tool connection complete");
    });
}
```

同时删除 1437-1444 行的 `reserved_tool_names` 提取块（不再使用）。

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib mcp 2>&1 | tail -20 && cargo check -p wgenty-code 2>&1 | tail -5`
Expected: mcp 测试 PASS；全 crate 编译无 error（`state.rs` 调用点已同步更新）。

- [x] **Step 5: Commit**

```bash
git add src/mcp/mod.rs src/tools/mod.rs src/daemon/state.rs
git commit -m "feat(mcp): register startup MCP tools via register_external path"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 4: `McpManager::reload` 执行器（fake 连接函数注入）

**Files:**
- Modify: `src/mcp/mod.rs`（`McpManager` impl 内新增 `reload` 与内部 `reload_with_connector`）
- Test: `src/mcp/mod.rs` 新增 `#[cfg(test)] mod reload_executor_tests`

**Interfaces:**
- Consumes: Task 1 的 `plan_reload`/`resolve_effective_configs`/`ReloadSummary`/`ServerReloadOutcome`/`ReloadAction`；Task 2 的 `remove_external_tools_for`；Task 3 的 `agent_registry`/`register_external_prexposed`；现有 `stop_server`、`connect_server`。
- Produces:
  - `pub async fn reload(&self, settings: &crate::config::Settings) -> ReloadSummary` — 生产入口，用真实 `connect_server`
  - `pub(crate) type ConnectFn = dyn Fn(&McpConfig) -> futures::future::BoxFuture<'static, anyhow::Result<Vec<McpRemoteTool>>> + Send + Sync`
  - `pub(crate) async fn reload_with_connector(&self, settings: &crate::config::Settings, connect: &ConnectFn) -> ReloadSummary` — 可注入测试入口；fake 只造工具列表，不真实 spawn（测试内不校验 session 状态，仅校验 registry 与 outcomes）

实现要点：为保持可测性，`reload_with_connector` 不调用 `connect_server`，而是用注入的 `connect` 拿工具列表，再复用"build proxies + register"的注册段；`servers` 状态更新仅在生产 `reload` 路径由 `connect_server` 负责，fake 路径下测试直接断言 outcomes 与 registry 内容。

- [x] **Step 1: 写失败测试**

```rust
#[cfg(test)]
mod reload_executor_tests {
    use super::*;
    use crate::mcp::client::McpRemoteTool;
    use serde_json::json;

    fn cfg(name: &str) -> McpConfig {
        McpConfig {
            name: name.to_string(),
            command: "cmd".to_string(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            status: McpServerStatus::Unknown,
            capabilities: vec![],
            auto_start: true,
            filesystem_path: None,
        }
    }

    fn tool(name: &str) -> McpRemoteTool {
        McpRemoteTool {
            name: name.to_string(),
            description: "d".to_string(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn outcome<'a>(summary: &'a ReloadSummary, name: &str) -> &'a ServerReloadOutcome {
        summary
            .outcomes
            .iter()
            .find(|outcome| outcome.name == name)
            .unwrap_or_else(|| panic!("missing outcome for {name}: {summary:?}"))
    }

    #[tokio::test]
    async fn reload_connect_registers_and_remove_cleans_up() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;

        // 第一轮：old 为空，settings 有 alpha；resolve_effective_configs 还会
        // 注入 codegraph，所以按名字找 alpha，不断言 outcomes 总数。
        let mut settings = crate::config::Settings::default();
        settings.integrations.mcp_servers = vec![cfg("alpha")];
        let connect: &ConnectFn = &|config: &McpConfig| {
            let tools = if config.name.eq_ignore_ascii_case("codegraph") {
                vec![]
            } else {
                vec![tool(&format!("{}_tool", config.name))]
            };
            Box::pin(async move { Ok(tools) })
        };
        let summary = manager.reload_with_connector(&settings, connect).await;
        assert!(summary.changed);
        let alpha = outcome(&summary, "alpha");
        assert_eq!(alpha.action, ReloadAction::Connect);
        assert!(alpha.error.is_none());
        assert!(agent.get("alpha_tool").is_some());

        // 第二轮：配置不变 → 空跑 changed=false
        let summary = manager.reload_with_connector(&settings, connect).await;
        assert!(!summary.changed);
        assert!(summary.outcomes.is_empty());

        // 第三轮：alpha 消失 → Remove，工具被清理
        settings.integrations.mcp_servers = vec![];
        let summary = manager.reload_with_connector(&settings, connect).await;
        assert!(summary.changed);
        assert_eq!(outcome(&summary, "alpha").action, ReloadAction::Remove);
        assert!(agent.get("alpha_tool").is_none());
    }

    #[tokio::test]
    async fn reload_isolates_single_server_failure() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;

        let mut settings = crate::config::Settings::default();
        settings.integrations.mcp_servers = vec![cfg("good"), cfg("bad")];
        let connect: &ConnectFn = &|config: &McpConfig| {
            let name = config.name.clone();
            Box::pin(async move {
                if name == "bad" {
                    anyhow::bail!("boom")
                } else if name.eq_ignore_ascii_case("codegraph") {
                    Ok(vec![])
                } else {
                    Ok(vec![tool("good_tool")])
                }
            })
        };
        let summary = manager.reload_with_connector(&settings, connect).await;
        assert!(summary.changed);
        let bad = outcome(&summary, "bad");
        assert!(bad.error.as_deref().unwrap().contains("boom"));
        let good = outcome(&summary, "good");
        assert!(good.error.is_none());
        assert!(agent.get("good_tool").is_some());
    }

    #[tokio::test]
    async fn reload_without_agent_registry_degrades_to_noop_registration() {
        let manager = McpManager::new(); // 不 set agent registry
        let mut settings = crate::config::Settings::default();
        settings.integrations.mcp_servers = vec![cfg("alpha")];
        let connect: &ConnectFn = &|config: &McpConfig| {
            let tools = if config.name.eq_ignore_ascii_case("codegraph") {
                vec![]
            } else {
                vec![tool("alpha_tool")]
            };
            Box::pin(async move { Ok(tools) })
        };
        let summary = manager.reload_with_connector(&settings, connect).await;
        assert!(summary.changed);
        assert!(outcome(&summary, "alpha").error.is_none());
    }

    #[tokio::test]
    async fn reload_reconnect_replaces_changed_server_tools() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;
        let mut settings = crate::config::Settings::default();
        settings.integrations.mcp_servers = vec![cfg("alpha")];
        let connect: &ConnectFn = &|config: &McpConfig| {
            let tools = if config.name.eq_ignore_ascii_case("codegraph") {
                vec![]
            } else {
                vec![tool(&format!("{}_tool", config.name))]
            };
            Box::pin(async move { Ok(tools) })
        };
        let _ = manager.reload_with_connector(&settings, connect).await;

        settings.integrations.mcp_servers[0].args = vec!["--new".to_string()];
        let summary = manager.reload_with_connector(&settings, connect).await;
        assert!(summary.changed);
        assert_eq!(outcome(&summary, "alpha").action, ReloadAction::Reconnect);
        let tools = agent.list();
        assert_eq!(tools.iter().filter(|tool| tool.name() == "alpha_tool").count(), 1);
        assert_eq!(agent.tool_sources.read().unwrap().get("alpha_tool").unwrap(), "alpha");
    }
}
```

注意：`reload_with_connector` 的 old 集合取“上一轮 effective configs 快照”（见 Step 3 的 `last_effective_configs` 字段），不是 `servers` 运行时态；因此 fake 路径不需要真实 session。所有 outcomes 均按 server 名查找，避免自动注入的 codegraph 条目影响断言。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib mcp::reload_executor_tests 2>&1 | tail -20`
Expected: 编译失败，`reload_with_connector`/`ConnectFn` 不存在。

- [x] **Step 3: 实现执行器**

`McpManager` 增加上次生效配置快照字段（重载 diff 的 old 侧；启动后台任务完成后由 `connect_configured_tools` 写入）：

```rust
// 在 Task 3 的 McpManager 定义中追加：
last_effective_configs: RwLock<Vec<McpConfig>>,

// 在 McpManager::new() 初始化中追加：
last_effective_configs: RwLock::new(Vec::new()),
```

`last_effective_configs` 是上一次生效的 effective configs（含 codegraph 注入）；reload 的 old 侧由此而来，而非 `servers` 运行时态。

新增类型与执行器：

```rust
pub(crate) type ConnectFn = dyn Fn(&McpConfig) -> futures::future::BoxFuture<'static, anyhow::Result<Vec<McpRemoteTool>>>
    + Send + Sync;

impl McpManager {
    /// 生产重载入口：真实 connect_server（内部维护 servers 状态与 last_error）。
    /// 互斥锁由 DaemonState::reload_mcp 持有；McpManager 本身不嵌套加锁。
    pub async fn reload(&self, settings: &crate::config::Settings) -> ReloadSummary {
        let new = resolve_effective_configs(settings);
        let old = self.last_effective_configs.read().await.clone();
        let plan = plan_reload(&old, &new);
        if plan.actions.is_empty() {
            return ReloadSummary { changed: false, outcomes: vec![] };
        }
        let skip_codegraph =
            codegraph::should_skip_codegraph(codegraph::probe_install_state(settings));
        let agent = self.agent_registry.read().await.clone();
        let mut outcomes = Vec::new();
        for (action, config) in plan.actions {
            let name = config.name.clone();
            let result = self
                .apply_reload_action(&action, &config, skip_codegraph, agent.as_ref(), None)
                .await;
            outcomes.push(ServerReloadOutcome {
                name,
                action,
                error: result.err().map(|e| format!("{e:#}")),
            });
        }
        // 失败项保留旧快照，使下一次 watcher/手动 reload 能重试；成功项推进
        // 快照，避免成功 server 被重复 Connect/Remove。
        let mut next = new.clone();
        for outcome in &outcomes {
            if outcome.error.is_none() {
                continue;
            }
            match outcome.action {
                ReloadAction::Connect | ReloadAction::Reconnect => {
                    if let Some(old_config) = old.iter().find(|c| c.name == outcome.name) {
                        if let Some(slot) = next.iter_mut().find(|c| c.name == outcome.name) {
                            *slot = old_config.clone();
                        } else {
                            next.push(old_config.clone());
                        }
                    } else {
                        next.retain(|c| c.name != outcome.name);
                    }
                }
                ReloadAction::Remove => {
                    if let Some(old_config) = old.iter().find(|c| c.name == outcome.name) {
                        next.push(old_config.clone());
                    }
                }
            }
        }
        *self.last_effective_configs.write().await = next;
        ReloadSummary { changed: true, outcomes }
    }

    /// 可注入连接函数的重载入口（测试用 fake，不 spawn 子进程）。
    pub(crate) async fn reload_with_connector(
        &self,
        settings: &crate::config::Settings,
        connect: &ConnectFn,
    ) -> ReloadSummary {
        let new = resolve_effective_configs(settings);
        let old = self.last_effective_configs.read().await.clone();
        let plan = plan_reload(&old, &new);
        if plan.actions.is_empty() {
            return ReloadSummary { changed: false, outcomes: vec![] };
        }
        let agent = self.agent_registry.read().await.clone();
        let mut outcomes = Vec::new();
        for (action, config) in plan.actions {
            let name = config.name.clone();
            let result = self
                .apply_reload_action(&action, &config, false, agent.as_ref(), Some(connect))
                .await;
            outcomes.push(ServerReloadOutcome {
                name,
                action,
                error: result.err().map(|e| format!("{e:#}")),
            });
        }
        // 与生产 reload 相同：失败项不推进快照，保留后续重试机会。
        let mut next = new.clone();
        for outcome in &outcomes {
            if outcome.error.is_none() {
                continue;
            }
            match outcome.action {
                ReloadAction::Connect | ReloadAction::Reconnect => {
                    if let Some(old_config) = old.iter().find(|c| c.name == outcome.name) {
                        if let Some(slot) = next.iter_mut().find(|c| c.name == outcome.name) {
                            *slot = old_config.clone();
                        } else {
                            next.push(old_config.clone());
                        }
                    } else {
                        next.retain(|c| c.name != outcome.name);
                    }
                }
                ReloadAction::Remove => {
                    if let Some(old_config) = old.iter().find(|c| c.name == outcome.name) {
                        next.push(old_config.clone());
                    }
                }
            }
        }
        *self.last_effective_configs.write().await = next;
        ReloadSummary { changed: true, outcomes }
    }

    /// 单个 action 的执行体。`fake_connect` 为 None 时走真实 connect_server。
    async fn apply_reload_action(
        &self,
        action: &ReloadAction,
        config: &McpConfig,
        skip_codegraph: bool,
        agent: Option<&Arc<ToolRegistry>>,
        fake_connect: Option<&ConnectFn>,
    ) -> anyhow::Result<()> {
        let name = config.name.clone();
        match action {
            ReloadAction::Remove => {
                self.stop_server(&name).await?;
                if let Some(registry) = agent {
                    registry.remove_external_tools_for(&name);
                }
                Ok(())
            }
            ReloadAction::Connect | ReloadAction::Reconnect => {
                if matches!(action, ReloadAction::Reconnect) {
                    self.stop_server(&name).await?;
                    if let Some(registry) = agent {
                        registry.remove_external_tools_for(&name);
                    }
                }
                if !config.auto_start
                    || name == "filesystem"
                    || (skip_codegraph && name.eq_ignore_ascii_case("codegraph"))
                {
                    // auto_start=false 的新条目不主动连接，视为成功空操作。
                    return Ok(());
                }
                let tools = match fake_connect {
                    Some(connect) => connect(config).await?,
                    None => self.connect_server(config).await.map(|(_, tools)| tools)?,
                };
                if let Some(registry) = agent {
                    let mut reserved: HashSet<String> =
                        registry.list().iter().map(|t| t.name().to_string()).collect();
                    let caller: Arc<dyn McpToolCaller> = match fake_connect {
                        // fake 路径没有真实 session；用占位 caller（工具不会被
                        // 真正调用，测试只断言注册表内容）。
                        Some(_) => Arc::new(FakeCaller),
                        None => {
                            // 真实路径：connect_server 已把 session 写进 servers。
                            let session = self
                                .servers
                                .read()
                                .await
                                .get(&name)
                                .and_then(|c| c.session.clone())
                                .ok_or_else(|| anyhow::anyhow!("session missing after connect"))?;
                            session
                        }
                    };
                    let proxies = build_tool_proxies(&name, tools, caller, &mut reserved);
                    for proxy in proxies {
                        registry.register_external_prexposed(&name, proxy);
                    }
                }
                Ok(())
            }
        }
    }
}

/// 测试专用占位 caller：任何调用都返回错误，不会被测试触发。
struct FakeCaller;

#[async_trait::async_trait]
impl McpToolCaller for FakeCaller {
    async fn call_tool(
        &self,
        _name: &str,
        _arguments: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        anyhow::bail!("FakeCaller cannot execute tools")
    }
}
```

`connect_configured_tools`（Task 3 版本）末尾在 `registered` 返回前补一行写快照：

```rust
*self.last_effective_configs.write().await = configs;
```

（`configs` 为函数开头 `resolve_effective_configs(settings)` 的产物；收集 `auto_start_configs` 只借用 `configs`，因此返回值前可直接把 `configs` 移入快照。）

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib mcp 2>&1 | tail -30`
Expected: `reload_executor_tests` 4 个测试 PASS，Task 1/3 测试不回归。

- [x] **Step 5: Commit**

```bash
git add src/mcp/mod.rs
git commit -m "feat(mcp): add reload executor with injectable connect function"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 5: daemon state 挂接（reload 互斥 + watcher 指纹派发 + 共享执行入口）

**Files:**
- Modify: `src/daemon/state.rs`（`DaemonState` 结构体 696 行起、删除 `new()` 内 watcher 挂接 1541-1547 行、`Self { ... }` 初始化 1549-1607 行、新增 `start_settings_watcher`）
- Modify: `src/daemon/mod.rs:56`（`run()` 中 `Arc<DaemonState>` 创建后立即启动 watcher）
- Modify: `src/tui/util.rs:381`（`spawn_embedded_daemon()` 中同样启动 watcher）
- Test: `src/daemon/handlers/tests.rs`（本任务仅加互斥去重的单元级验证；端点契约测试在 Task 6）

**Interfaces:**
- Consumes: Task 4 的 `McpManager::reload(settings) -> ReloadSummary`；Task 1 的 `mcp_config_fingerprint`（`pub(crate)`，state.rs 同 crate 可用）；现有 `settings_handle: crate::config::watcher::SettingsHandle`（`Arc<std::sync::RwLock<Settings>>`）、`broadcast_global`（1611-1624 行）、`GlobalEventKind::ConfigChanged`。
- Produces:
  - `DaemonState` 新字段 `pub mcp_reload_mutex: Arc<tokio::sync::Mutex<()>>`
  - `pub async fn reload_mcp(self: &Arc<Self>) -> anyhow::Result<crate::mcp::ReloadSummary>` — 唯一执行入口：拿锁 → 读 `settings_handle` 当前值二次 diff（`McpManager::reload` 内部 plan 为空即返回 `changed:false`）→ 若 `changed` 广播 `ConfigChanged` → 返回 summary
  - `pub fn start_settings_watcher(self: &Arc<Self>)` — 在 Arc 构造完成后启动 settings watcher；初始指纹取 `mcp_config_fingerprint` 当前值，避免首次文件变化误触发；回调只做指纹比较和 `tokio::spawn`

- [x] **Step 1: 写失败测试（幂等 no-op）**

在 `src/daemon/handlers/tests.rs` 追加：

```rust
#[tokio::test]
async fn reload_mcp_is_noop_when_config_unchanged() {
    let (state, _temp) = test_app_state_default().await;
    let state = std::sync::Arc::new(state);
    // 默认 settings 无用户 MCP server。第一轮建立 effective-config 快照；
    // 即使 codegraph 连接失败，失败项会保留下次重试，第二轮最多重试一次。
    let _first = state.reload_mcp().await.expect("first reload");
    let _second = state.reload_mcp().await.expect("second reload");
    let third = state.reload_mcp().await.expect("third reload");
    assert!(!third.changed, "unchanged config must converge to no-op, got {third:?}");
    assert!(third.outcomes.is_empty());
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib daemon::handlers::tests::reload_mcp_is_noop 2>&1 | tail -20`
Expected: 编译失败，`reload_mcp` 不存在。

- [x] **Step 3: 实现 DaemonState 字段、执行入口与 watcher 派发**

`DaemonState` 结构体加字段并在 `Self { ... }` 初始化中补 `mcp_reload_mutex: Arc::new(tokio::sync::Mutex::new(())),`：

```rust
/// 串行化所有 MCP 热重载入口（watcher 派发、HTTP /mcp/reload）。
pub mcp_reload_mutex: Arc<tokio::sync::Mutex<()>>,
```

在 `new()` 返回的 `Self { ... }` struct literal 中加入对应初始化：

```rust
mcp_reload_mutex: Arc::new(tokio::sync::Mutex::new(())),
```

新增方法（放在 `broadcast_global` 之后）：

```rust
/// MCP 热重载唯一执行入口。拿互斥锁后用 settings_handle 当前值执行
/// diff；配置未变时 McpManager::reload 返回 changed:false（空跑去重）。
/// 有实际变更时广播 ConfigChanged，面板/会话工具集随之刷新。
pub async fn reload_mcp(self: &Arc<Self>) -> anyhow::Result<crate::mcp::ReloadSummary> {
    let _guard = self.mcp_reload_mutex.lock().await;
    let settings = self
        .settings_handle
        .read()
        .expect("lock poisoned: settings")
        .clone();
    let summary = self.mcp_manager.reload(&settings).await;
    if summary.changed {
        self.broadcast_global(
            crate::daemon::global_events::GlobalEventKind::ConfigChanged,
            serde_json::json!({ "reason": "mcp_reload" }),
        );
    }
    Ok(summary)
}
```

watcher 回调签名是 `impl Fn(Settings) + Send + 'static`（`src/config/watcher.rs:22`），运行在专用线程。把 watcher 启动从 `DaemonState::new()` 移到 Arc 构造完成后，避免在 `new()` 内伪造 `Arc<Self>` 或引入 OnceLock。删除 `new()` 内 1541-1547 行原调用，新增：

```rust
/// 在持有 Arc<DaemonState> 的启动入口调用一次。watcher 的 baseline 取当前
/// effective-config 指纹；首个变化事件若只是 baseline 尚未对应的真实变化，
/// 只更新指纹，不重复连接。真实配置变化经 tokio::spawn 进入 reload_mcp。
pub fn start_settings_watcher(self: &Arc<Self>) {
    let initial = self
        .settings_handle
        .read()
        .expect("lock poisoned: settings")
        .clone();
    let last_fingerprint = std::sync::Arc::new(std::sync::Mutex::new(
        crate::mcp::mcp_config_fingerprint(&initial),
    ));
    let fingerprint_for_callback = last_fingerprint.clone();
    let weak_state = std::sync::Arc::downgrade(self);
    let settings_handle = self.settings_handle.clone();

    crate::config::watcher::start_watching(settings_handle, move |new_settings| {
        tracing::info!(
            active_profile = ?new_settings.models.active_profile,
            main_model = %new_settings.models.main.name,
            "settings.json reloaded via file watcher"
        );

        let fingerprint = crate::mcp::mcp_config_fingerprint(&new_settings);
        {
            let mut last = fingerprint_for_callback
                .lock()
                .expect("lock poisoned: MCP fingerprint");
            if *last == fingerprint {
                return;
            }
            *last = fingerprint;
        }

        if let Some(state) = weak_state.upgrade() {
            // on_change 位于 watcher 专用线程：这里只做内存比较和 spawn，
            // 连接、shutdown、registry 清理全部在 tokio 任务中执行。
            tokio::spawn(async move {
                if let Err(error) = state.reload_mcp().await {
                    tracing::warn!(error = %error, "MCP hot reload failed");
                }
            });
        }
    });
}
```

在两个生产 daemon 启动点补调用，确保独立 daemon 与 TUI 内嵌 daemon 行为一致：

```rust
// src/daemon/mod.rs:56，run()
let daemon_state = Arc::new(DaemonState::new(app_state).await);
daemon_state.start_settings_watcher();
```

```rust
// src/tui/util.rs:381，spawn_embedded_daemon()
let daemon_state = Arc::new(DaemonState::new(app_state).await);
daemon_state.start_settings_watcher();
```

测试构造的 `DaemonState` 不调用 `start_settings_watcher()`，因此 hermetic handler 测试不会启动真实 settings 文件 watcher。

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib daemon:: 2>&1 | tail -20 && cargo check -p wgenty-code 2>&1 | tail -5`
Expected: 新测试 PASS；既有 daemon 测试不回归；编译无 error。

- [x] **Step 5: Commit**

```bash
git add src/daemon/state.rs src/daemon/mod.rs src/tui/util.rs src/daemon/handlers/tests.rs
git commit -m "feat(daemon): wire MCP hot reload into settings watcher with fingerprint dispatch"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 6: `POST /api/v1/mcp/reload` 端点 + 契约测试

**Files:**
- Modify: `src/daemon/models.rs`（`ListMcpServersResponse` 270 行附近追加）
- Modify: `src/daemon/handlers/mcp.rs`（文件末尾 `restart_mcp_server` 之后）
- Modify: `src/daemon/routes.rs`（194-195 行 restart 路由之后）
- Test: `src/daemon/handlers/tests.rs`

**Interfaces:**
- Consumes: Task 5 的 `DaemonState::reload_mcp`；Task 1 的 `ReloadSummary`/`ServerReloadOutcome`/`ReloadAction`（serde snake_case）；`handlers/mod.rs` 的 `pub use` 结构（handler 通过 `super::*` 拿 `State`/`Json`/`StatusCode`）。
- Produces:
  - `pub struct ReloadMcpResponse { pub changed: bool, pub actions: Vec<McpReloadAction> }`
  - `pub struct McpReloadAction { pub name: String, pub action: String, pub error: Option<String> }`（`action` 为 `"connect"|"reconnect"|"remove"` snake_case 字符串）
  - `pub async fn reload_mcp_servers(State(state): State<Arc<DaemonState>>) -> Result<Json<ReloadMcpResponse>, (StatusCode, String)>`
  - 路由 `POST /api/v1/mcp/reload`

- [x] **Step 1: 写失败测试（端点契约）**

在 `src/daemon/handlers/tests.rs` 追加：

```rust
#[tokio::test]
async fn reload_mcp_endpoint_contract_and_auth() {
    use tower::Service as _;

    let (state, _temp) = test_app_state_default().await;
    let state = std::sync::Arc::new(state);
    // 启动后台连接可能尚未写完快照；先建立快照，再验证 no-op。
    let _ = state.reload_mcp().await.expect("baseline reload");
    let _ = state.reload_mcp().await.expect("converged reload");

    let (_health, mut protected) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let unauthorized = protected
        .call(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/mcp/reload")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let response = protected
        .call(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/mcp/reload")
                .header("authorization", "Bearer test-token")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["changed"], serde_json::json!(false));
    assert_eq!(value["actions"], serde_json::json!([]));
}
```

注意：测试通过真实 protected router 发请求，覆盖路由注册、既有 Bearer 鉴权与响应结构，而不是只直接调用 handler。无需新 HTTP 测试依赖，使用项目已有 `tower::Service` 与 `axum::body::to_bytes`。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib daemon::handlers::tests::reload_mcp_endpoint 2>&1 | tail -20`
Expected: 编译失败，`reload_mcp_servers`/`ReloadMcpResponse` 不存在。

- [x] **Step 3: 实现 DTO、handler 与路由**

`src/daemon/models.rs`：

```rust
#[derive(Debug, Serialize)]
pub struct McpReloadAction {
    pub name: String,
    pub action: String,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ReloadMcpResponse {
    pub changed: bool,
    pub actions: Vec<McpReloadAction>,
}
```

`src/daemon/handlers/mcp.rs` 追加：

```rust
/// `POST /api/v1/mcp/reload` — manually trigger an MCP hot reload using the
/// live settings handle. Serialised with watcher-triggered reloads through
/// `DaemonState::reload_mcp`; ConfigChanged is broadcast there on change.
pub async fn reload_mcp_servers(
    State(state): State<Arc<DaemonState>>,
) -> Result<Json<ReloadMcpResponse>, (StatusCode, String)> {
    let summary = state
        .reload_mcp()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok(Json(ReloadMcpResponse {
        changed: summary.changed,
        actions: summary
            .outcomes
            .into_iter()
            .map(|o| McpReloadAction {
                name: o.name,
                action: match o.action {
                    crate::mcp::ReloadAction::Connect => "connect",
                    crate::mcp::ReloadAction::Reconnect => "reconnect",
                    crate::mcp::ReloadAction::Remove => "remove",
                }
                .to_string(),
                error: o.error,
            })
            .collect(),
    }))
}
```

`src/daemon/routes.rs` 在 restart 路由后追加：

```rust
.route(
    "/api/v1/mcp/reload",
    post(handlers::reload_mcp_servers),
)
```

`src/daemon/handlers/mod.rs` 已有 `pub use mcp::*;`（60 行），新 handler 自动 re-export；`use crate::daemon::models::*;` 也已导入新 DTO，无需另加 use。

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib daemon::handlers 2>&1 | tail -20`
Expected: 新契约测试 PASS，Task 5 幂等测试与既有 handlers 测试不回归。

- [x] **Step 5: Commit**

```bash
git add src/daemon/models.rs src/daemon/handlers/mcp.rs src/daemon/routes.rs src/daemon/handlers/mod.rs src/daemon/handlers/tests.rs
git commit -m "feat(daemon): add POST /api/v1/mcp/reload endpoint"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 7: TUI `/mcp` 命令（client + 输入路由 + 补全）

**Files:**
- Modify: `src/tui/client.rs`（`reload_skills` 502-520 行之后插入）
- Modify: `src/tui/app/input.rs`（`/compact` 分支 253-263 行之后插入）
- Modify: `src/tui/app/types.rs:516`（AppEvent 新增请求/结果事件）
- Modify: `src/tui/app/event.rs:1065`（参照 SkillsReloadRequested 异步派发）
- Modify: `src/tui/util.rs:825`（AppEvent 穷尽匹配新增分支）
- Modify: `src/tui/completion.rs`（`default_builtin_commands` 35-106 行；测试 409-417 行）
- Test: `src/tui/completion.rs` 既有测试更新

**Interfaces:**
- Consumes: Task 6 端点；`DaemonClient` 的 `http_tools()`/`base_url`（参照 `reload_skills`）；`App` 的 `push_system_message`、`event_tx`、`phase`；现有 `daemon_client` 字段与 SkillsReloadRequested 的 spawn 模式（`src/tui/app/event.rs:1072`）。client.rs 当前没有 MCP 方法，需要新增列表与 reload 两个本地 DTO。
- Produces:
  - `pub async fn reload_mcp(&self) -> anyhow::Result<ReloadMcpSummaryDto>`，DTO 定义在 client.rs：`pub struct ReloadMcpSummaryDto { pub changed: bool, pub actions: Vec<ReloadMcpActionDto> }`、`pub struct ReloadMcpActionDto { pub name: String, pub action: String, pub error: Option<String> }`（均 derive `Debug, serde::Deserialize`）
  - `pub async fn list_mcp_servers(&self) -> anyhow::Result<Vec<McpServerInfoDto>>`，其中 `McpServerInfoDto { name: String, status: String, tools_count: usize, resources_count: usize }`（client.rs 本地 DTO；daemon 的 McpServerInfo 当前仅 Serialize，不能复用反序列化）
  - AppEvent：`McpListRequested`、`McpReloadRequested`、`McpServersLoaded(Result<Vec<McpServerInfoDto>, String>)`、`McpReloaded(Result<ReloadMcpSummaryDto, String>)`
  - TUI 命令 `/mcp`（无参 → 状态列表）、`/mcp reload`（触发热重载并回显摘要）
  - `CommandEntry { name: "mcp", description: "List MCP servers or hot-reload config", args_hint: Some("[reload]"), category: "Built-in" }`

- [x] **Step 1: 更新补全测试（失败先行）**

`src/tui/completion.rs` 的 `test_default_commands_include_builtin_slash_commands_with_category`（401-417 行）在 expected 数组中加入 `"mcp"`：

```rust
for expected in [
    "clear", "plan", "continue", "undo", "init", "compact", "session", "memory", "model",
    "skills", "mcp", "help",
] {
    assert!(
        command_names.contains(&expected),
        "missing builtin command: {expected}"
    );
}
```

（保持原测试的 contains 断言风格，只把 `skills`/`help` 一并补入已有覆盖，并新增 `mcp`。）

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib tui::completion 2>&1 | tail -20`
Expected: 断言失败，列表缺少 `mcp`。

- [x] **Step 3: 注册补全 + client 方法 + 输入路由**

`completion.rs` 的 `default_builtin_commands` 在 `skills` 条目后插入：

```rust
CommandEntry {
    name: "mcp".to_string(),
    description: "List MCP servers or hot-reload config".to_string(),
    args_hint: Some("[reload]".to_string()),
    category: "Built-in".to_string(),
},
```

`client.rs` 在 `reload_skills` 之后插入：

```rust
#[derive(Debug, Clone, serde::Deserialize)]
pub struct McpServerInfoDto {
    pub name: String,
    pub status: String,
    pub tools_count: usize,
    pub resources_count: usize,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ReloadMcpActionDto {
    pub name: String,
    pub action: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ReloadMcpSummaryDto {
    pub changed: bool,
    pub actions: Vec<ReloadMcpActionDto>,
}

impl DaemonClient {
    /// `POST /api/v1/mcp/reload` — trigger MCP hot reload; backs `/mcp reload`.
    pub async fn reload_mcp(&self) -> anyhow::Result<ReloadMcpSummaryDto> {
        let url = format!("{}/api/v1/mcp/reload", self.base_url);
        let resp = self
            .http_tools()
            .post(&url)
            .timeout(std::time::Duration::from_secs(60))
            .send()
            .await
            .context("reload mcp")?;
        if !resp.status().is_success() {
            anyhow::bail!("reload_mcp ({})", resp.status());
        }
        resp.json().await.context("decode mcp reload")
    }

    /// `GET /api/v1/mcp/servers` — list MCP servers; backs bare `/mcp`.
    pub async fn list_mcp_servers(&self) -> anyhow::Result<Vec<McpServerInfoDto>> {
        let url = format!("{}/api/v1/mcp/servers", self.base_url);
        let resp = self.http_tools().get(&url).send().await.context("list mcp")?;
        if !resp.status().is_success() {
            anyhow::bail!("list_mcp_servers ({})", resp.status());
        }
        #[derive(serde::Deserialize)]
        struct ListResponse {
            servers: Vec<McpServerInfoDto>,
        }
        let parsed: ListResponse = resp.json().await.context("decode mcp servers")?;
        Ok(parsed.servers)
    }
}
```

`src/tui/app/types.rs` 在 SkillsReloadFailed 之前新增：

```rust
McpListRequested,
McpReloadRequested,
McpServersLoaded(Result<Vec<crate::tui::client::McpServerInfoDto>, String>),
McpReloaded(Result<crate::tui::client::ReloadMcpSummaryDto, String>),
```

`input.rs` 在 `/compact` 分支后插入。未知子参数不能静默当作列表：

```rust
// /mcp          → 本地状态列表（读 daemon list_mcp_servers）
// /mcp reload   → 触发 daemon 热重载并回显摘要
if slash == "/mcp" || slash.starts_with("/mcp ") {
    let rest = slash.strip_prefix("/mcp").unwrap_or("").trim();
    match rest {
        "" => {
            let _ = self.event_tx.send(AppEvent::McpListRequested);
        }
        "reload" => {
            self.push_system_message("🔄 Reloading MCP configuration…");
            let _ = self.event_tx.send(AppEvent::McpReloadRequested);
        }
        other => {
            self.push_system_message(format!(
                "Unknown /mcp argument: {other}. Usage: /mcp [reload]"
            ));
        }
    }
    self.phase = AgentPhase::Idle;
    return;
}
```

`src/tui/app/event.rs` 参照 SkillsReloadRequested 的 spawn 模式新增请求分支；HTTP 等待不阻塞事件循环：

```rust
AppEvent::McpListRequested => {
    let client = self.daemon_client.clone();
    let event_tx = self.event_tx.clone();
    tokio::spawn(async move {
        let result = client
            .list_mcp_servers()
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send(AppEvent::McpServersLoaded(result));
    });
}
AppEvent::McpReloadRequested => {
    let client = self.daemon_client.clone();
    let event_tx = self.event_tx.clone();
    tokio::spawn(async move {
        let result = client
            .reload_mcp()
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = event_tx.send(AppEvent::McpReloaded(result));
    });
}
```

同一 event.rs 中新增结果渲染分支（`push_system_message` 接受 String，与 1056 行现有用法一致）：

```rust
AppEvent::McpServersLoaded(Ok(servers)) => {
    let mut text = String::from("MCP servers:\n");
    for server in servers {
        text.push_str(&format!(
            "  {} — {} ({} tools)\n",
            server.name, server.status, server.tools_count
        ));
    }
    self.push_system_message(text);
    self.phase = AgentPhase::Idle;
}
AppEvent::McpServersLoaded(Err(error)) => {
    self.push_system_message(format!("❌ /mcp failed: {error}"));
    self.phase = AgentPhase::Idle;
}
AppEvent::McpReloaded(Ok(summary)) => {
    if !summary.changed {
        self.push_system_message("✅ MCP 配置无变化（no-op）".to_string());
    } else {
        let mut text = String::from("🔄 MCP reload:\n");
        for action in summary.actions {
            text.push_str(&match action.error {
                Some(error) => format!("  {} {} — ❌ {}\n", action.action, action.name, error),
                None => format!("  {} {} — ✅\n", action.action, action.name),
            });
        }
        self.push_system_message(text);
    }
    self.phase = AgentPhase::Idle;
}
AppEvent::McpReloaded(Err(error)) => {
    self.push_system_message(format!("❌ /mcp reload failed: {error}"));
    self.phase = AgentPhase::Idle;
}
```

`src/tui/util.rs:825` 的 AppEvent 穷尽匹配中追加：

```rust
| AppEvent::McpListRequested
| AppEvent::McpReloadRequested
| AppEvent::McpServersLoaded(_)
| AppEvent::McpReloaded(_) => None,
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib tui:: 2>&1 | tail -20 && cargo check -p wgenty-code 2>&1 | tail -5`
Expected: completion 测试 PASS；编译无 error。

- [x] **Step 5: 手动验证脚本（不可自动化部分）**

记录到 commit message 或 PR 描述：
1. 启动 daemon + TUI，输入 `/` 确认补全列表出现 `mcp`。
2. 输入 `/mcp` 回车，确认显示各 server 名称/状态/工具数。
3. 编辑 `~/.wgenty-code/settings.json` 改一个 server 的 args，输入 `/mcp reload`，确认回显 reconnect 摘要，随后 `/mcp` 列表工具数更新。

- [x] **Step 6: Commit**

```bash
git add src/tui/client.rs src/tui/app/input.rs src/tui/app/types.rs src/tui/app/event.rs src/tui/util.rs src/tui/completion.rs
git commit -m "feat(tui): add /mcp slash command with reload support"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 8: Web `/mcp` 命令（types + client + 注册 + 分发 + 测试）

**Files:**
- Modify: `web/src/api/types.ts`（`McpServerInfo` 120-125 行附近追加）
- Modify: `web/src/api/client.ts`（`listMcpServers` 893-898 行附近追加）
- Modify: `web/src/components/slashCommands.ts`（`SLASH_COMMANDS` 18-25 行）
- Modify: `web/src/App.tsx`（`handleCommand` 377-405 行）
- Test: `web/src/components/slashCommands.test.ts`

**Interfaces:**
- Consumes: Task 6 端点响应 `{ changed, actions: [{name, action, error}] }`；现有 `DaemonClient.authedFetch`、`jsonOrThrow`、`toast`（App.tsx 中 `/reload-skills` 用法 395-403 行）、`matchSlashCommand`（精确匹配整串，`/mcp reload` 需走 `send: true` 之外的方案——见 Step 3）。
- Produces:
  - `export interface McpReloadAction { name: string; action: string; error: string | null }`
  - `export interface McpReloadResponse { changed: boolean; actions: McpReloadAction[] }`
  - `DaemonClient.reloadMcp(): Promise<McpReloadResponse>`
  - `SLASH_COMMANDS` 新条目 `{ name: "/mcp", description: "List MCP servers; /mcp reload hot-reloads config" }`

- [x] **Step 1: 更新失败测试**

`web/src/components/slashCommands.test.ts` 修改/追加：

```ts
it("lists all commands on bare slash", () => {
  expect(filterSlashCommands("/")).toHaveLength(7);
});

it("filters /mcp by prefix", () => {
  expect(filterSlashCommands("/mc").map((c) => c.name)).toEqual(["/mcp"]);
  expect(filterSlashCommands("/m").map((c) => c.name)).toEqual([
    "/model",
    "/memory",
    "/mcp",
  ]);
});

it("matches /mcp and its reload subcommand", () => {
  expect(matchSlashCommand("/mcp")?.name).toBe("/mcp");
  expect(matchSlashCommand("/mcp reload")?.name).toBe("/mcp reload");
  expect(matchSlashCommand("/mcp unknown")).toBeNull();
  expect(matchSlashCommand("/model other")).toBeNull();
});
```

（`/m` 过滤的期望顺序与 `SLASH_COMMANDS` 数组注册顺序一致：`/model` 与 `/memory` 在前，`/mcp` 追加在数组末尾。）

- [x] **Step 2: 运行测试确认失败**

Run: `cd web && npx vitest run src/components/slashCommands.test.ts 2>&1 | tail -20`
Expected: 数量断言失败（6 ≠ 7）、`/mc` 过滤为空。

- [x] **Step 3: 实现注册、类型、client 与分发**

`slashCommands.ts`：

```ts
export const SLASH_COMMANDS: SlashCommand[] = [
  { name: "/model", description: "Switch model profile" },
  { name: "/sessions", description: "Open sessions panel" },
  { name: "/memory", description: "Open memory panel" },
  { name: "/undo", description: "Open checkpoints panel" },
  { name: "/compact", description: "Compact conversation history" },
  { name: "/reload-skills", description: "Rescan skill directories without restarting" },
  { name: "/mcp", description: "List MCP servers; /mcp reload hot-reloads config" },
];
```

`web/src/api/types.ts`：

```ts
export interface McpReloadAction {
  name: string;
  action: string;
  error: string | null;
}

export interface McpReloadResponse {
  changed: boolean;
  actions: McpReloadAction[];
}
```

`web/src/api/client.ts`：

```ts
/** POST /mcp/reload — trigger MCP hot reload from the live settings handle. */
async reloadMcp(): Promise<McpReloadResponse> {
  return jsonOrThrow(await this.authedFetch(`${this.base}/mcp/reload`, { method: "POST" }));
}
```

（`McpReloadResponse` 的 import 并入文件顶部既有 `types` import 列表。）

`web/src/App.tsx` `handleCommand` 增加 case。`/mcp` 无参时用 toast 渲染状态列表摘要（与现有命令回显风格一致，不新增面板——YAGNI；详细状态本就有 McpPanel）：

```tsx
case "/mcp":
  client
    .listMcpServers()
    .then((servers) => {
      const text = servers
        .map((s) => `${s.name}: ${s.status} (${s.tools_count} tools)`)
        .join("\n");
      toast.info(text || "No MCP servers configured");
    })
    .catch((e) => toast.error(`MCP list failed: ${String(e).slice(0, 120)}`));
  break;
case "/mcp reload":
  client
    .reloadMcp()
    .then((res) => {
      if (!res.changed) {
        toast.success("MCP config unchanged (no-op)");
      } else {
        const failed = res.actions.filter((a) => a.error);
        const text = res.actions
          .map((a) => `${a.action} ${a.name}${a.error ? ` — ${a.error}` : ""}`)
          .join("\n");
        if (failed.length > 0) toast.warning(`MCP reloaded with errors:\n${text}`);
        else toast.success(`MCP reloaded:\n${text}`);
      }
    })
    .catch((e) => toast.error(`MCP reload failed: ${String(e).slice(0, 120)}`));
  break;
```

`/mcp reload` 通过 Composer 现有的 `matchSlashCommand`（`web/src/features/chat/Composer.tsx:71`）进入 `handleCommand`。最小改动是只对 `/mcp reload` 增加精确子命令匹配；其他带参数输入仍作为普通聊天消息，避免改变现有命令语义：

```ts
/** Exact command match — Enter on this input opens the modal/panel, not a message. */
export function matchSlashCommand(input: string): SlashCommand | null {
  const trimmed = input.trim();
  if (trimmed === "/mcp reload") {
    const mcp = SLASH_COMMANDS.find((command) => command.name === "/mcp");
    return mcp ? { ...mcp, name: "/mcp reload" } : null;
  }
  return SLASH_COMMANDS.find((command) => command.name === trimmed) ?? null;
}
```

`filterSlashCommands` 对含空格输入仍返回空（补全只在裸斜杠前缀时生效）；`/mcp unknown`、`/model other` 仍不匹配，行为与 Step 1 测试一致。

- [x] **Step 4: 运行测试确认通过**

Run: `cd web && npx vitest run 2>&1 | tail -20 && npx tsc --noEmit 2>&1 | tail -5`
Expected: vitest 全绿；tsc 无 error。

- [x] **Step 5: Commit**

```bash
git add web/src/api/types.ts web/src/api/client.ts web/src/components/slashCommands.ts web/src/components/slashCommands.test.ts web/src/App.tsx
git commit -m "feat(web): add /mcp slash command with reload support"
```

archived-with: 2026-12-25-mcp-hot-reload
---

### Task 9: 全量验证收尾

**Files:**
- Modify: `openspec/changes/mcp-hot-reload/tasks.md`（勾选完成项）

**Interfaces:**
- Consumes: 全部前置任务。
- Produces: 绿色验证门槛 + tasks.md 勾选。

- [x] **Step 1: Rust 格式与测试**

Run: `cargo fmt && cargo test -p wgenty-code mcp 2>&1 | tail -30`
Expected: fmt 无 diff（或自动修复后无残留）；所有含 `mcp` 的测试 PASS（含 `reload_plan_tests`、`reload_executor_tests`、handlers 契约测试）。

- [x] **Step 2: 全 crate 回归**

Run: `cargo test -p wgenty-code --lib 2>&1 | tail -15`
Expected: 全 lib 测试无新增失败（若 base-ref 上已有失败项，与 `git stash` 后基线对比确认不回归）。

- [x] **Step 3: Web 验证**

Run: `cd web && npx vitest run 2>&1 | tail -10 && npx tsc --noEmit`
Expected: 全绿，tsc 无输出。

- [x] **Step 4: openspec 校验**

Run: `openspec validate mcp-hot-reload --strict`
Expected: 通过。

- [x] **Step 5: 勾选 tasks.md 并提交**

将 `openspec/changes/mcp-hot-reload/tasks.md` 中 1.1-5.3 各项 `- [ ]` 改为 `- [x]`（若有未完成的子项，保持未勾选并在提交信息中说明原因）。

```bash
git add openspec/changes/mcp-hot-reload/tasks.md
git commit -m "chore(openspec): mark mcp-hot-reload tasks complete"
```

archived-with: 2026-12-25-mcp-hot-reload
---

## Self-Review 记录

- **Spec 覆盖**：plan_reload（Task 1）、remove_external_tools_for（Task 2）、reload 执行器含 codegraph 注入复用与失败隔离（Task 1/4）、启动注册统一（Task 3）、watcher 派发 + 互斥（Task 5）、HTTP 端点 + 广播（Task 5/6）、TUI（Task 7）、Web（Task 8）、验证门槛（Task 9）。设计文档"明确不做"三项（配置编辑 UI、headless 热重载、工具级 diff）均未引入。
- **类型一致性**：`ReloadSummary { changed, outcomes }`（mcp 层）→ `ReloadMcpResponse { changed, actions }`（HTTP DTO，显式映射）→ TS `McpReloadResponse`（字段名与 HTTP JSON 一致）；`register_external_prexposed` 在 Task 3 定义、Task 4 复用；`reload_mcp()` 在 Task 5 定义、Task 6 调用。
- **已知实现注意点**（已在任务内标注）：watcher 回调需 `Arc<Self>` 时序问题（Task 5 采用 `start_settings_watcher` 方案）；`matchSlashCommand` 子参数匹配仅对 `/mcp` 开放（Task 8）；测试中 codegraph 注入条目对 outcomes 计数的影响（Task 4）。
