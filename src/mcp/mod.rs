//! MCP (Model Context Protocol) Module
//!
//! Complete implementation of MCP server with:
//! - Tool registration and execution
//! - Resource management
//! - Prompt system
//! - Sampling support

pub mod client;
pub mod codegraph;
pub mod prompts;
pub mod proxy;
pub mod resources;
pub mod sampling;
pub mod server;
pub mod tools;
pub mod transport;

use chrono::{DateTime, Utc};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::mcp::client::{McpClientSession, McpRemoteTool};
use crate::mcp::proxy::{is_known_read_only_tool, McpToolCaller, McpToolProxy};
use crate::tools::Tool;

pub use crate::config::mcp_config::{McpConfig, McpServerStatus};
pub use codegraph::{install_state_notice, probe_install_state, CodegraphInstallState};
pub use prompts::{Prompt, PromptManager};
pub use resources::{Resource, ResourceManager};
pub use sampling::{SamplingManager, SamplingRequest};
pub use server::McpServer;
pub use tools::{McpTool, ToolRegistry};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub status: McpServerStatus,
    pub tools_count: usize,
    pub resources_count: usize,
    pub prompts_count: usize,
    pub started_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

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
    /// The action was deliberately not applied (auto_start=false entry, the
    /// `filesystem` builtin, or a skipped codegraph probe) — a successful
    /// no-op, not an error. `serde(default)` keeps old serialized forms
    /// (without the field) decodable.
    #[serde(default)]
    pub skipped: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReloadSummary {
    pub changed: bool,
    pub outcomes: Vec<ServerReloadOutcome>,
}

/// 统一 codegraph 注入 + cwd 归一：启动（connect_configured_tools）、
/// 列表（list_servers_for_settings）与重载（reload）共用同一份归一化形态。
pub(crate) fn resolve_effective_configs(settings: &crate::config::Settings) -> Vec<McpConfig> {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpMessage {
    pub jsonrpc: String,
    pub id: Option<i64>,
    pub method: Option<String>,
    pub params: Option<serde_json::Value>,
    pub result: Option<serde_json::Value>,
    pub error: Option<McpError>,
}

impl McpMessage {
    pub fn request(id: i64, method: &str, params: Option<serde_json::Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: Some(method.to_string()),
            params,
            result: None,
            error: None,
        }
    }

    pub fn response(id: i64, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        }
    }

    pub fn error_response(id: i64, code: i32, message: &str) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: None,
            error: Some(McpError {
                code,
                message: message.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpError {
    pub code: i32,
    pub message: String,
}

/// 结果 of executing a single reload action: applied normally, deliberately
/// skipped, or failed (Err).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionApplied {
    /// Action executed (connect / reconnect done, or removal applied).
    Applied,
    /// Deliberately not executed: `auto_start=false`, the `filesystem`
    /// builtin, or a skipped codegraph probe. A successful no-op — the
    /// outcome is reported with `skipped: true` instead of a success mark.
    Skipped,
}

/// Injectable connect function used by the reload executor: takes a config,
/// returns the remote tool list. Production `reload` passes `connect_server`
/// semantics; tests inject a fake that fabricates tools without spawning.
pub(crate) type ConnectFn = dyn Fn(&McpConfig) -> futures::future::BoxFuture<'static, anyhow::Result<Vec<McpRemoteTool>>>
    + Send
    + Sync;

pub struct McpManager {
    servers: Arc<RwLock<HashMap<String, McpServerConnection>>>,
    tool_registry: Arc<ToolRegistry>,
    resource_manager: Arc<ResourceManager>,
    prompt_manager: Arc<PromptManager>,
    sampling_manager: Arc<SamplingManager>,
    /// daemon 启动时注入的 agent 工具注册表；CLI 直连场景为 None，
    /// 此时 connect/reload 只维护 servers 状态，不触碰任何 registry。
    agent_registry: RwLock<Option<Arc<crate::tools::ToolRegistry>>>,
    /// 上一次生效的 effective configs（含 codegraph 注入）。reload diff 的
    /// old 侧由此而来，而非 `servers` 运行时态；启动后台任务完成后由
    /// `connect_configured_tools` 写入。
    last_effective_configs: RwLock<Vec<McpConfig>>,
    /// 上一次 reload 中 action 失败的 server 名字（final review I1）。
    /// `advance_snapshot` 只回退配置快照，运行态（session + 已注册工具）
    /// 没有回滚——若用户随后把配置改回旧值，plan_reload(old==new) 会得出
    /// 空 plan，工具静默永久丢失。此记名集合在下一次 reload 时强制补发
    /// action 重建运行态。std::sync::Mutex：仅在同步代码段短持有，绝不跨
    /// await，避免与 tokio 锁混用。
    pending_retry: std::sync::Mutex<HashSet<String>>,
}

struct McpServerConnection {
    config: McpConfig,
    session: Option<Arc<McpClientSession>>,
    tools_count: usize,
    started_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

impl McpManager {
    pub fn new() -> Self {
        Self {
            servers: Arc::new(RwLock::new(HashMap::new())),
            tool_registry: Arc::new(ToolRegistry::new()),
            resource_manager: Arc::new(ResourceManager::new()),
            prompt_manager: Arc::new(PromptManager::new()),
            sampling_manager: Arc::new(SamplingManager::new()),
            agent_registry: RwLock::new(None),
            last_effective_configs: RwLock::new(Vec::new()),
            pending_retry: std::sync::Mutex::new(HashSet::new()),
        }
    }

    /// 注入 daemon 的 agent 工具注册表。daemon 启动路径调用一次；
    /// CLI 直连场景不调用（保持 None，connect 只维护 servers 状态）。
    pub async fn set_agent_registry(&self, registry: Arc<crate::tools::ToolRegistry>) {
        *self.agent_registry.write().await = Some(registry);
    }

    pub async fn list_servers(&self) -> anyhow::Result<Vec<McpServerInfo>> {
        let settings = crate::config::Settings::load()?;
        Ok(self.list_servers_for_settings(&settings).await)
    }

    pub async fn list_servers_for_settings(
        &self,
        settings: &crate::config::Settings,
    ) -> Vec<McpServerInfo> {
        let servers = self.servers.read().await;
        let configs = resolve_effective_configs(settings);
        configs
            .iter()
            .map(|config| {
                let conn = servers.get(&config.name);
                McpServerInfo {
                    name: config.name.clone(),
                    status: conn.map_or(config.status.clone(), |c| c.config.status.clone()),
                    tools_count: conn.map_or(0, |c| c.tools_count),
                    resources_count: 0,
                    prompts_count: 0,
                    started_at: conn.and_then(|c| c.started_at),
                    last_error: conn.and_then(|c| c.last_error.clone()),
                }
            })
            .collect()
    }

    pub async fn add_server(&self, config: McpConfig) -> anyhow::Result<()> {
        let mut settings = crate::config::Settings::load_from_disk()?;
        settings.integrations.mcp_servers.push(config);
        settings.save()?;
        Ok(())
    }

    pub async fn remove_server(&self, name: &str) -> anyhow::Result<()> {
        self.stop_server(name).await?;

        let mut settings = crate::config::Settings::load_from_disk()?;
        settings.integrations.mcp_servers.retain(|s| s.name != name);
        settings.save()?;
        Ok(())
    }

    pub async fn start_server(&self, name: &str) -> anyhow::Result<()> {
        if name == "filesystem" {
            let settings = crate::config::Settings::load()?;
            let mut config = settings
                .integrations
                .mcp_servers
                .iter()
                .find(|s| s.name == name)
                .cloned()
                .unwrap_or_else(|| crate::config::McpConfig::new("filesystem", ""));

            config.status = crate::config::McpServerStatus::Running;
            let mut servers = self.servers.write().await;
            servers.insert(
                name.to_string(),
                McpServerConnection {
                    config,
                    session: None,
                    tools_count: 0,
                    started_at: Some(Utc::now()),
                    last_error: None,
                },
            );
            println!("✅ Filesystem MCP 已启动（内置模式，无需外部进程）");
            return Ok(());
        }
        let settings = crate::config::Settings::load()?;
        let config = settings
            .integrations
            .mcp_servers
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| anyhow::anyhow!("Server not found: {}", name))?
            .clone();

        self.connect_server(&config).await.map(|_| ())
    }

    pub async fn stop_server(&self, name: &str) -> anyhow::Result<()> {
        let session = {
            let mut servers = self.servers.write().await;
            let Some(conn) = servers.get_mut(name) else {
                return Ok(());
            };
            conn.config.status = McpServerStatus::Stopped;
            conn.session.take()
        };
        if let Some(session) = session {
            session.shutdown().await?;
        }
        println!("🛑 MCP server stopped: {}", name);
        Ok(())
    }

    pub async fn restart_server(&self, name: &str) -> anyhow::Result<()> {
        self.stop_server(name).await?;
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        self.start_server(name).await
    }

    pub async fn start_all(&self) -> anyhow::Result<()> {
        let settings = crate::config::Settings::load()?;
        for server in &settings.integrations.mcp_servers {
            if server.auto_start {
                let _ = self.start_server(&server.name).await;
            }
        }
        Ok(())
    }

    /// Connect configured MCP servers and register their remote tools into the
    /// agent's native tool registry via `register_external` (writing
    /// `tool_sources`, so hot-reload cleanup works for startup-registered tools
    /// too). When no agent registry is set (CLI direct mode) tools are built
    /// and immediately dropped, preserving the old "no agent tools" behavior.
    /// Individual server failures are recorded and logged but never abort startup.
    pub async fn connect_configured_tools(&self, settings: &crate::config::Settings) -> usize {
        let configs = resolve_effective_configs(settings);

        // Probe CodeGraph availability. Skip the spawn entirely when the binary
        // is absent or the user dismissed guidance -- `codegraph serve` would
        // fail with "command not found" (fast but noisy) or run unwanted.
        let skip_codegraph =
            codegraph::should_skip_codegraph(codegraph::probe_install_state(settings));

        // Connect to all auto-start MCP servers concurrently. The slow part of
        // each connection (subprocess spawn + initialize + tools/list, each
        // bounded by a 15s timeout) runs in parallel, so total connect time
        // approaches the max individual time instead of the sum. Proxy building
        // (name reservation) is done serially afterward - it's fast and needs
        // exclusive access to `reserved_names`.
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
                let mut reserved: HashSet<String> = registry
                    .list()
                    .iter()
                    .map(|t| t.name().to_string())
                    .collect();
                for (name, result) in results {
                    match result {
                        Ok((session, tools)) => {
                            let caller: Arc<dyn McpToolCaller> = session;
                            let proxies = build_tool_proxies(&name, tools, caller, &mut reserved);
                            for proxy in proxies {
                                // build_tool_proxies 已解析暴露名；直接注册并补写
                                // tool_sources（与 register_external 同语义，避免
                                // 二次加前缀）。
                                registry.register_external_pre_exposed(&name, proxy);
                                registered += 1;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                server = %name,
                                error = %error,
                                "MCP server unavailable; continuing without its tools"
                            );
                        }
                    }
                }
            }
            None => {
                for (name, result) in results {
                    if let Err(error) = result {
                        tracing::warn!(
                            server = %name,
                            error = %error,
                            "MCP server unavailable; continuing without its tools"
                        );
                    }
                }
            }
        }
        // 启动完成后把生效配置写入快照，作为后续 reload diff 的 old 侧。
        *self.last_effective_configs.write().await = configs;
        registered
    }

    async fn connect_server(
        &self,
        config: &McpConfig,
    ) -> anyhow::Result<(Arc<McpClientSession>, Vec<McpRemoteTool>)> {
        let result = async {
            let session = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                McpClientSession::spawn(config),
            )
            .await
            .map_err(|_| {
                anyhow::anyhow!("MCP server `{}` initialization timed out", config.name)
            })??;
            let tools =
                tokio::time::timeout(std::time::Duration::from_secs(15), session.list_tools())
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("MCP server `{}` tools/list timed out", config.name)
                    })??;
            Ok::<_, anyhow::Error>((session, tools))
        }
        .await;

        match result {
            Ok((session, tools)) => {
                self.servers.write().await.insert(
                    config.name.clone(),
                    McpServerConnection {
                        config: McpConfig {
                            status: McpServerStatus::Running,
                            ..config.clone()
                        },
                        session: Some(session.clone()),
                        tools_count: tools.len(),
                        started_at: Some(Utc::now()),
                        last_error: None,
                    },
                );
                Ok((session, tools))
            }
            Err(error) => {
                self.servers.write().await.insert(
                    config.name.clone(),
                    McpServerConnection {
                        config: McpConfig {
                            status: McpServerStatus::Error,
                            ..config.clone()
                        },
                        session: None,
                        tools_count: 0,
                        started_at: None,
                        last_error: Some(format!("{error:#}")),
                    },
                );
                Err(error)
            }
        }
    }

    pub async fn stop_all(&self) -> anyhow::Result<()> {
        let servers = self.servers.read().await;
        let names: Vec<String> = servers.keys().cloned().collect();
        drop(servers);

        for name in names {
            self.stop_server(&name).await?;
        }
        Ok(())
    }

    pub fn tool_registry(&self) -> Arc<ToolRegistry> {
        self.tool_registry.clone()
    }

    pub fn resource_manager(&self) -> Arc<ResourceManager> {
        self.resource_manager.clone()
    }

    pub fn prompt_manager(&self) -> Arc<PromptManager> {
        self.prompt_manager.clone()
    }

    pub fn sampling_manager(&self) -> Arc<SamplingManager> {
        self.sampling_manager.clone()
    }

    /// 生产重载入口：真实 connect_server（内部维护 servers 状态与 last_error）。
    /// 互斥锁由 DaemonState::reload_mcp 持有；McpManager 本身不嵌套加锁。
    pub async fn reload(&self, settings: &crate::config::Settings) -> ReloadSummary {
        let new = resolve_effective_configs(settings);
        let old = self.last_effective_configs.read().await.clone();
        let mut plan = plan_reload(&old, &new);
        self.augment_plan_with_pending_retries(&mut plan, &old, &new);
        if plan.actions.is_empty() {
            return ReloadSummary {
                changed: false,
                outcomes: vec![],
            };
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
            let skipped = matches!(result, Ok(ActionApplied::Skipped));
            let error = result.err().map(|e| format!("{e:#}"));
            self.record_pending_retry(&name, &error);
            outcomes.push(ServerReloadOutcome {
                name,
                action,
                skipped,
                error,
            });
        }
        // 失败项保留旧快照（并已记入 pending_retry，改回旧配置时强制补发
        // action 恢复运行态）；成功项推进快照，避免成功 server 被重复
        // Connect/Remove。
        let next = Self::advance_snapshot(old, new, &outcomes);
        *self.last_effective_configs.write().await = next;
        ReloadSummary {
            changed: true,
            outcomes,
        }
    }

    /// 可注入连接函数的重载入口（测试用 fake，不 spawn 子进程）。
    /// servers 状态更新仅由生产 `reload` 路径的 `connect_server` 负责；
    /// 本路径只校验 outcomes 与 registry 内容。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn reload_with_connector(
        &self,
        settings: &crate::config::Settings,
        connect: &ConnectFn,
    ) -> ReloadSummary {
        let new = resolve_effective_configs(settings);
        let old = self.last_effective_configs.read().await.clone();
        let mut plan = plan_reload(&old, &new);
        self.augment_plan_with_pending_retries(&mut plan, &old, &new);
        if plan.actions.is_empty() {
            return ReloadSummary {
                changed: false,
                outcomes: vec![],
            };
        }
        let agent = self.agent_registry.read().await.clone();
        let mut outcomes = Vec::new();
        for (action, config) in plan.actions {
            let name = config.name.clone();
            let result = self
                .apply_reload_action(&action, &config, false, agent.as_ref(), Some(connect))
                .await;
            let skipped = matches!(result, Ok(ActionApplied::Skipped));
            let error = result.err().map(|e| format!("{e:#}"));
            self.record_pending_retry(&name, &error);
            outcomes.push(ServerReloadOutcome {
                name,
                action,
                skipped,
                error,
            });
        }
        // 与生产 reload 相同：失败项不推进快照（并记入 pending_retry），保留
        // 后续重试机会。
        let next = Self::advance_snapshot(old, new, &outcomes);
        *self.last_effective_configs.write().await = next;
        ReloadSummary {
            changed: true,
            outcomes,
        }
    }

    /// pending_retry 记账（final review I1）：action 失败 → 记名（下一次
    /// reload 强制补发）；成功（含 skipped 空操作）→ 清名。锁在同步段内
    /// 短持有，不跨 await。
    fn record_pending_retry(&self, name: &str, error: &Option<String>) {
        let mut pending = self.pending_retry.lock().expect("pending_retry poisoned");
        if error.is_some() {
            pending.insert(name.to_string());
        } else {
            pending.remove(name);
        }
    }

    /// 对 pending_retry 中未被 plan 覆盖的名字强制补发 action（final
    /// review I1）：快照回滚只恢复配置态，运行态（session + 工具）需要
    /// 补发重建。action 类型按 old/new 判定：new 中有该名字 → old 中有则
    /// Reconnect 否则 Connect（config 取 new）；new 中无 → Remove（config
    /// 取 old）。名字在 old/new 均不存在（陈旧记名）直接清除，避免泄漏。
    fn augment_plan_with_pending_retries(
        &self,
        plan: &mut ReloadPlan,
        old: &[McpConfig],
        new: &[McpConfig],
    ) {
        let pending_names: Vec<String> = self
            .pending_retry
            .lock()
            .expect("pending_retry poisoned")
            .iter()
            .cloned()
            .collect();
        for name in pending_names {
            if plan.actions.iter().any(|(_, config)| config.name == name) {
                // plan 已含该名字的 action（如失败后未改配置的下一轮），
                // 由 plan 自行重试，不重复补发。
                continue;
            }
            let new_config = new.iter().find(|config| config.name == name);
            let old_config = old.iter().find(|config| config.name == name);
            match (new_config, old_config) {
                (Some(new_config), Some(_)) => {
                    plan.actions
                        .push((ReloadAction::Reconnect, new_config.clone()));
                }
                (Some(new_config), None) => {
                    plan.actions
                        .push((ReloadAction::Connect, new_config.clone()));
                }
                (None, Some(old_config)) => {
                    plan.actions
                        .push((ReloadAction::Remove, old_config.clone()));
                }
                (None, None) => {
                    self.pending_retry
                        .lock()
                        .expect("pending_retry poisoned")
                        .remove(&name);
                }
            }
        }
    }

    /// 单个 action 的执行体。`fake_connect` 为 None 时走真实 connect_server。
    /// 返回 `ActionApplied::Skipped` 表示有意不执行（auto_start=false /
    /// filesystem 内建 / codegraph skip）——是成功空操作，不是错误。
    async fn apply_reload_action(
        &self,
        action: &ReloadAction,
        config: &McpConfig,
        skip_codegraph: bool,
        agent: Option<&Arc<crate::tools::ToolRegistry>>,
        fake_connect: Option<&ConnectFn>,
    ) -> anyhow::Result<ActionApplied> {
        let name = config.name.clone();
        match action {
            ReloadAction::Remove => {
                self.stop_server(&name).await?;
                if let Some(registry) = agent {
                    registry.remove_external_tools_for(&name);
                }
                Ok(ActionApplied::Applied)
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
                    return Ok(ActionApplied::Skipped);
                }
                let tools = match fake_connect {
                    Some(connect) => connect(config).await?,
                    None => self.connect_server(config).await.map(|(_, tools)| tools)?,
                };
                if let Some(registry) = agent {
                    let mut reserved: HashSet<String> = registry
                        .list()
                        .iter()
                        .map(|t| t.name().to_string())
                        .collect();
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
                        registry.register_external_pre_exposed(&name, proxy);
                    }
                }
                Ok(ActionApplied::Applied)
            }
        }
    }

    /// 快照推进：成功项取 new 值；失败项回退为 old 值（Connect/Reconnect 失败
    /// 保留旧配置或整体移除，Remove 失败把旧配置加回），使下一次 reload 可重试。
    fn advance_snapshot(
        old: Vec<McpConfig>,
        new: Vec<McpConfig>,
        outcomes: &[ServerReloadOutcome],
    ) -> Vec<McpConfig> {
        let mut next = new;
        for outcome in outcomes {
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
        next
    }
}

pub(crate) fn build_tool_proxies(
    server_name: &str,
    tools: Vec<McpRemoteTool>,
    caller: Arc<dyn McpToolCaller>,
    reserved_names: &mut HashSet<String>,
) -> Vec<Box<dyn Tool>> {
    tools
        .into_iter()
        .map(|tool| {
            let exposed_name = if reserved_names.insert(tool.name.clone()) {
                tool.name.clone()
            } else {
                let prefixed = format!("{server_name}__{}", tool.name);
                reserved_names.insert(prefixed.clone());
                prefixed
            };
            Box::new(McpToolProxy::new(
                server_name.to_string(),
                exposed_name,
                tool.name.clone(),
                tool.description,
                tool.input_schema,
                is_known_read_only_tool(server_name, &tool.name),
                caller.clone(),
            )) as Box<dyn Tool>
        })
        .collect()
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

/// 测试专用占位 caller：任何调用都返回错误，不会被测试触发。
/// 仅在 `reload_with_connector` 的 fake 路径中作为 proxies 的占位 session。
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

#[cfg(test)]
mod external_registration_tests {
    use super::*;
    use crate::mcp::client::McpRemoteTool;
    use crate::mcp::proxy::McpToolCaller;
    use serde_json::json;

    struct NoopCaller;

    #[async_trait::async_trait]
    impl McpToolCaller for NoopCaller {
        async fn call_tool(
            &self,
            _name: &str,
            _arguments: serde_json::Value,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(json!({"content": []}))
        }
    }

    #[test]
    fn builds_read_only_codegraph_proxies_with_standard_names() {
        let tools = vec![McpRemoteTool {
            name: "codegraph_node".to_string(),
            description: "Find symbols".to_string(),
            input_schema: json!({"type": "object"}),
        }];

        let proxies = build_tool_proxies(
            "codegraph",
            tools,
            std::sync::Arc::new(NoopCaller),
            &mut std::collections::HashSet::new(),
        );
        assert_eq!(proxies.len(), 1);
        assert_eq!(proxies[0].name(), "codegraph_node");
        assert!(proxies[0].is_read_only());
    }

    #[tokio::test]
    async fn connect_configured_tools_registers_into_agent_registry_when_set() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;

        // hermetic（同 Task 5 模式）：working_dir 指向临时目录并把它注入
        // codegraph dismissed_paths（纯内存 settings 字段，不落盘）→
        // is_dismissed 确定性返回 Dismissed → resolve_effective_configs 注入的
        // codegraph 条目被 skip，**无论主机是否安装 codegraph**。settings 只含
        // auto_start=false 的 server → 不发起真实子进程连接，仅验证空配置下
        // 不 panic 且 agent registry 可用。真实注册行为由 Task 4 fake 连接
        // 函数测试覆盖。
        let temp = tempfile::tempdir().expect("temp directory");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let count = manager.connect_configured_tools(&settings).await;
        assert_eq!(count, 0);

        // None 退化路径：新建 manager 不 set，行为相同（不 panic、返回 0）。
        let plain = McpManager::new();
        assert_eq!(plain.connect_configured_tools(&settings).await, 0);
    }
}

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
        let removed = plan_reload(std::slice::from_ref(&base), &[]);
        assert_eq!(removed.actions.len(), 1);
        assert_eq!(removed.actions[0].0, ReloadAction::Remove);
        assert_eq!(removed.actions[0].1.name, "a");

        let added = plan_reload(&[], std::slice::from_ref(&base));
        assert_eq!(added.actions.len(), 1);
        assert_eq!(added.actions[0].0, ReloadAction::Connect);

        let same = plan_reload(std::slice::from_ref(&base), std::slice::from_ref(&base));
        assert!(same.actions.is_empty(), "unchanged server 不进 plan");

        // status 不参与比较
        let mut running = base.clone();
        running.status = McpServerStatus::Running;
        assert!(plan_reload(std::slice::from_ref(&base), &[running])
            .actions
            .is_empty());

        // 逐字段变更均触发 Reconnect，且 plan 携带的是新配置
        // （T2 执行器依赖此契约：用新参数重连，而非沿用旧值）
        let mut by_command = base.clone();
        by_command.command = "other".to_string();
        let plan = plan_reload(
            std::slice::from_ref(&base),
            std::slice::from_ref(&by_command),
        );
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(plan.actions[0].1.command, "other");

        let mut by_args = base.clone();
        by_args.args = vec!["--x".to_string()];
        let plan = plan_reload(std::slice::from_ref(&base), std::slice::from_ref(&by_args));
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(plan.actions[0].1.args, vec!["--x".to_string()]);

        let mut by_env = base.clone();
        by_env.env.insert("K".to_string(), "V".to_string());
        let plan = plan_reload(std::slice::from_ref(&base), std::slice::from_ref(&by_env));
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(plan.actions[0].1.env.get("K").unwrap(), "V");

        let mut by_cwd = base.clone();
        by_cwd.cwd = Some(std::path::PathBuf::from("/tmp"));
        let plan = plan_reload(std::slice::from_ref(&base), std::slice::from_ref(&by_cwd));
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(
            plan.actions[0].1.cwd.as_deref(),
            Some(std::path::Path::new("/tmp"))
        );

        let mut by_auto = base.clone();
        by_auto.auto_start = false;
        let plan = plan_reload(std::slice::from_ref(&base), std::slice::from_ref(&by_auto));
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert!(!plan.actions[0].1.auto_start);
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
            .push(McpConfig::codegraph_for_project(
                &settings.storage.working_dir,
            ));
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
    fn resolve_effective_configs_normalizes_existing_codegraph_cwd() {
        // 显式 codegraph 条目且 cwd: None → 归一为 working_dir
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = std::path::PathBuf::from("/tmp/proj");
        settings
            .integrations
            .mcp_servers
            .push(McpConfig::codegraph_for_project(
                &settings.storage.working_dir,
            ));
        settings.integrations.mcp_servers[0].cwd = None;
        let configs = resolve_effective_configs(&settings);
        assert_eq!(configs.len(), 1, "已有条目不应重复注入");
        let codegraph = configs
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case("codegraph"))
            .expect("explicit codegraph entry must survive resolve");
        assert_eq!(
            codegraph.cwd.as_deref(),
            Some(settings.storage.working_dir.as_path())
        );

        // cwd 已有值时不被覆盖
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = std::path::PathBuf::from("/tmp/proj");
        settings
            .integrations
            .mcp_servers
            .push(McpConfig::codegraph_for_project(std::path::Path::new(
                "/elsewhere",
            )));
        let configs = resolve_effective_configs(&settings);
        let codegraph = configs
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case("codegraph"))
            .expect("explicit codegraph entry must survive resolve");
        assert_eq!(
            codegraph.cwd.as_deref(),
            Some(std::path::Path::new("/elsewhere"))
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
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(mcp_config_fingerprint(&a), mcp_config_fingerprint(&b));

        b.integrations.mcp_servers[0]
            .args
            .push("--changed".to_string());
        assert_ne!(mcp_config_fingerprint(&a), mcp_config_fingerprint(&b));
    }
}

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
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool.name() == "alpha_tool")
                .count(),
            1
        );
        assert_eq!(
            agent.external_tool_source("alpha_tool").as_deref(),
            Some("alpha")
        );
    }

    /// 回归（final review I1）：Reconnect 失败后用户把配置改回旧值时，
    /// 仅靠快照回滚会让 plan_reload 得出空 plan（old == new），工具静默
    /// 永久丢失。pending_retry 机制必须在空 plan 时强制补发 Reconnect，
    /// 恢复运行态（session + 已注册工具），并在成功后清除记名。
    #[tokio::test]
    async fn reload_after_failed_reconnect_and_revert_restores_tools() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;

        // fake：cmd=B 连接失败，其余（cmd=A、codegraph）成功。
        let connect: &ConnectFn = &|config: &McpConfig| {
            let config = config.clone();
            Box::pin(async move {
                if config.command == "B" {
                    anyhow::bail!("bad command")
                } else if config.name.eq_ignore_ascii_case("codegraph") {
                    Ok(vec![])
                } else {
                    Ok(vec![tool("alpha_tool")])
                }
            })
        };

        // 轮 1：cmd=A 连接成功，工具注册。
        let mut settings = crate::config::Settings::default();
        settings.integrations.mcp_servers = vec![cfg("alpha")];
        settings.integrations.mcp_servers[0].command = "A".to_string();
        let first = manager.reload_with_connector(&settings, connect).await;
        assert!(first.changed);
        let alpha = outcome(&first, "alpha");
        assert_eq!(alpha.action, ReloadAction::Connect);
        assert!(alpha.error.is_none());
        assert!(agent.get("alpha_tool").is_some());

        // 轮 2：改 cmd=B（坏）→ Reconnect 失败：旧 session 已杀、工具已移除。
        settings.integrations.mcp_servers[0].command = "B".to_string();
        let second = manager.reload_with_connector(&settings, connect).await;
        assert!(second.changed);
        let alpha = outcome(&second, "alpha");
        assert_eq!(alpha.action, ReloadAction::Reconnect);
        assert!(alpha.error.as_deref().unwrap().contains("bad command"));
        assert!(agent.get("alpha_tool").is_none(), "失败后旧工具已被移除");

        // 轮 3：用户改回 cmd=A → 快照已回滚为 [A]，diff 为空；
        // pending_retry 必须强制补发 Reconnect(cmd=A) 并恢复工具。
        settings.integrations.mcp_servers[0].command = "A".to_string();
        let third = manager.reload_with_connector(&settings, connect).await;
        assert!(
            third.changed,
            "改回旧值后必须补发 action 而非报 no-op: {third:?}"
        );
        let alpha = outcome(&third, "alpha");
        assert_eq!(alpha.action, ReloadAction::Reconnect);
        assert!(alpha.error.is_none(), "强制补发必须成功: {alpha:?}");
        assert!(agent.get("alpha_tool").is_some(), "工具必须恢复注册");

        // 轮 4：恢复完成 → 记名清除，配置一致 → 空跑 changed=false。
        let fourth = manager.reload_with_connector(&settings, connect).await;
        assert!(!fourth.changed, "恢复后不应重复补发: {fourth:?}");
        assert!(fourth.outcomes.is_empty());
    }

    /// 回归（final review I1 附）：失败 Connect 的名字会被快照丢弃；用户随后
    /// 把该条目从配置中删除时，old/new 均无此名 → 记名直接清除（不补发、
    /// 不报 changed），避免陈旧记名造成每轮 reload 永久 changed:true。
    #[tokio::test]
    async fn reload_clears_stale_pending_name_removed_from_settings() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;

        // 轮 1：alpha 是全新条目，Connect 失败（快照会丢弃该名字）。
        let mut settings = crate::config::Settings::default();
        settings.integrations.mcp_servers = vec![cfg("alpha")];
        let connect: &ConnectFn = &|config: &McpConfig| {
            let name = config.name.clone();
            Box::pin(async move {
                if name == "alpha" {
                    anyhow::bail!("boom")
                } else {
                    Ok(vec![])
                }
            })
        };
        let first = manager.reload_with_connector(&settings, connect).await;
        assert!(outcome(&first, "alpha").error.is_some());
        assert!(
            manager
                .pending_retry
                .lock()
                .expect("pending_retry poisoned")
                .contains("alpha"),
            "失败项必须记入 pending_retry"
        );

        // 轮 2：用户删掉 alpha 条目。快照已丢弃 alpha、new 也没有它 →
        // 陈旧记名被清除，本轮 no-op（不是永久 changed）。
        settings.integrations.mcp_servers = vec![];
        let second = manager.reload_with_connector(&settings, connect).await;
        assert!(!second.changed, "陈旧记名清除后应 no-op: {second:?}");
        assert!(second.outcomes.is_empty());
        assert!(
            !manager
                .pending_retry
                .lock()
                .expect("pending_retry poisoned")
                .contains("alpha"),
            "陈旧记名必须被清除"
        );

        // 轮 3：保持一致 → 依旧 no-op（无永久抖动）。
        let third = manager.reload_with_connector(&settings, connect).await;
        assert!(!third.changed, "{third:?}");
    }

    /// `augment_plan_with_pending_retries` 的分支表（final review I1）：
    /// 直接驱动私有方法，覆盖集成路径不可达的强制 Remove / Connect 分支
    /// （old 有 new 无时 plan_reload 本就给出 Remove；old 无 new 有时本就
    /// 给出 Connect——直接注入空 plan 以隔离补发逻辑本身）。
    #[test]
    fn augment_plan_covers_all_pending_branches() {
        let manager = McpManager::new();
        let mut alpha_a = cfg("alpha");
        alpha_a.command = "A".to_string();
        let mut alpha_b = cfg("alpha");
        alpha_b.command = "B".to_string();
        let beta = cfg("beta");

        // pending∩plan 有名字 → 不重复补发。
        manager
            .pending_retry
            .lock()
            .expect("pending_retry poisoned")
            .insert("alpha".to_string());
        let mut plan = ReloadPlan {
            actions: vec![(ReloadAction::Remove, alpha_a.clone())],
        };
        manager.augment_plan_with_pending_retries(&mut plan, std::slice::from_ref(&alpha_a), &[]);
        assert_eq!(plan.actions.len(), 1, "{:?}", plan.actions);

        // new 有、old 有（plan 恰未覆盖，如用户改回旧值）→ Reconnect 取 new。
        let mut plan = ReloadPlan { actions: vec![] };
        manager.augment_plan_with_pending_retries(
            &mut plan,
            std::slice::from_ref(&alpha_a),
            std::slice::from_ref(&alpha_b),
        );
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(plan.actions[0].1.command, "B", "补发 action 取 new 配置");

        // new 有、old 无 → Connect 取 new。
        let mut plan = ReloadPlan { actions: vec![] };
        manager.augment_plan_with_pending_retries(
            &mut plan,
            std::slice::from_ref(&beta),
            std::slice::from_ref(&alpha_b),
        );
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Connect);
        assert_eq!(plan.actions[0].1.command, "B");

        // new 无、old 有 → Remove 取 old。
        let mut plan = ReloadPlan { actions: vec![] };
        manager.augment_plan_with_pending_retries(
            &mut plan,
            std::slice::from_ref(&alpha_a),
            std::slice::from_ref(&beta),
        );
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Remove);
        assert_eq!(plan.actions[0].1.command, "A", "Remove 补发取 old 配置");

        // new 无、old 无（快照已丢弃 + 用户已删除）→ 清名不补发。
        let mut plan = ReloadPlan { actions: vec![] };
        manager.augment_plan_with_pending_retries(
            &mut plan,
            std::slice::from_ref(&beta),
            std::slice::from_ref(&beta),
        );
        assert!(plan.actions.is_empty(), "{:?}", plan.actions);
        assert!(
            !manager
                .pending_retry
                .lock()
                .expect("pending_retry poisoned")
                .contains("alpha"),
            "old/new 均无的名字必须清名"
        );
    }

    /// 回归（final review I3）：auto_start=false 的条目进 plan 后执行为
    /// "有意跳过"的空操作——outcome 必须标注 skipped=true 且 error=None，
    /// 不注册任何工具（skip 分支在连接之前返回，fake 不应被调用）。
    #[tokio::test]
    async fn reload_marks_auto_start_disabled_outcome_as_skipped() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;

        let mut settings = crate::config::Settings::default();
        let mut alpha = cfg("alpha");
        alpha.auto_start = false;
        settings.integrations.mcp_servers = vec![alpha];
        let connect: &ConnectFn = &|config: &McpConfig| {
            let name = config.name.clone();
            Box::pin(async move {
                // alpha 不应走到连接；其余（codegraph）返回空工具。
                assert_ne!(name, "alpha", "skipped action must not attempt connect");
                Ok(vec![])
            })
        };
        let summary = manager.reload_with_connector(&settings, connect).await;
        assert!(summary.changed, "{summary:?}");
        let alpha = outcome(&summary, "alpha");
        assert_eq!(alpha.action, ReloadAction::Connect);
        assert!(
            alpha.skipped,
            "auto_start=false 必须标注 skipped: {alpha:?}"
        );
        assert!(alpha.error.is_none(), "{alpha:?}");
        assert!(agent.get("alpha_tool").is_none());
    }

    /// 回归（final review I1 附）：pending_retry 中被强制补发的 action 若
    /// 判定为 skipped（如用户把失败 server 改为 auto_start=false），按
    /// "成功空操作"清除记名，避免后续每轮 reload 永远 changed:true。
    #[tokio::test]
    async fn reload_clears_pending_when_forced_action_is_skipped() {
        let manager = McpManager::new();
        let agent = Arc::new(crate::tools::ToolRegistry::new());
        manager.set_agent_registry(agent.clone()).await;

        let mut settings = crate::config::Settings::default();
        settings.integrations.mcp_servers = vec![cfg("alpha")];
        let connect: &ConnectFn = &|config: &McpConfig| {
            let name = config.name.clone();
            Box::pin(async move {
                if name == "alpha" {
                    anyhow::bail!("boom")
                } else {
                    Ok(vec![])
                }
            })
        };
        // 轮 1：alpha Connect 失败 → pending={alpha}（快照无 old 条目，
        // advance_snapshot 会丢弃 alpha）。
        let first = manager.reload_with_connector(&settings, connect).await;
        assert!(outcome(&first, "alpha").error.is_some());
        assert!(manager
            .pending_retry
            .lock()
            .expect("pending_retry poisoned")
            .contains("alpha"));

        // 轮 2：用户把 alpha 改为 auto_start=false。old/new 参数有差异 →
        // plan 自然给出 Reconnect → 执行为 skipped → 记名必须清除。
        settings.integrations.mcp_servers[0].auto_start = false;
        let second = manager.reload_with_connector(&settings, connect).await;
        assert!(second.changed, "{second:?}");
        let alpha = outcome(&second, "alpha");
        assert!(alpha.skipped, "{alpha:?}");
        assert!(
            !manager
                .pending_retry
                .lock()
                .expect("pending_retry poisoned")
                .contains("alpha"),
            "skipped 视为已决，清除记名"
        );

        // 轮 3：配置一致、无记名 → no-op（不永久抖动）。
        let third = manager.reload_with_connector(&settings, connect).await;
        assert!(!third.changed, "{third:?}");
    }

    fn out(name: &str, action: ReloadAction, error: Option<&str>) -> ServerReloadOutcome {
        ServerReloadOutcome {
            name: name.to_string(),
            action,
            skipped: false,
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn advance_snapshot_connect_failure_without_old_entry_drops_server() {
        // Connect 失败且 old 无此名 → next 移除该条目，下一轮 diff 会重新 Connect
        let next = McpManager::advance_snapshot(
            vec![],
            vec![cfg("alpha")],
            &[out("alpha", ReloadAction::Connect, Some("boom"))],
        );
        assert!(next.is_empty(), "next={next:?}");
    }

    #[test]
    fn advance_snapshot_reconnect_failure_restores_old_config() {
        // Reconnect 失败 → next 恢复 old 值，下一轮重新 diff 出 Reconnect
        let mut old = cfg("alpha");
        old.command = "old".to_string();
        let mut new = cfg("alpha");
        new.command = "new".to_string();
        let next = McpManager::advance_snapshot(
            vec![old],
            vec![new],
            &[out("alpha", ReloadAction::Reconnect, Some("boom"))],
        );
        assert_eq!(next.len(), 1, "next={next:?}");
        assert_eq!(next[0].command, "old");
    }

    #[test]
    fn advance_snapshot_remove_failure_keeps_old_entry() {
        // Remove 失败 → next 保留 old 条目，下一轮重新 Remove
        // （此分支在 fake 集成路径不可达：stop_server 对不存在 server 容错恒成功，
        //   故只能直接单测覆盖。）
        let next = McpManager::advance_snapshot(
            vec![cfg("alpha")],
            vec![],
            &[out("alpha", ReloadAction::Remove, Some("boom"))],
        );
        assert_eq!(next.len(), 1, "next={next:?}");
        assert_eq!(next[0].name, "alpha");
    }

    #[test]
    fn advance_snapshot_success_takes_new_values_and_keeps_mixed_results() {
        // 成功项取 new 值；同轮混合成功/失败时未变化项原样保留
        let mut old_alpha = cfg("alpha");
        old_alpha.args = vec!["--old".to_string()];
        let mut new_alpha = cfg("alpha");
        new_alpha.args = vec!["--new".to_string()];
        let keep = cfg("keep");
        let next = McpManager::advance_snapshot(
            vec![old_alpha, keep.clone()],
            vec![new_alpha, keep.clone(), cfg("beta")],
            &[
                out("alpha", ReloadAction::Reconnect, None),
                out("beta", ReloadAction::Connect, None),
            ],
        );
        assert_eq!(next.len(), 3, "next={next:?}");
        assert_eq!(next[0].name, "alpha");
        assert_eq!(next[0].args, vec!["--new".to_string()]);
        assert_eq!(next[1].name, "keep");
        assert_eq!(next[2].name, "beta");
    }

    #[tokio::test]
    async fn reload_failure_rolls_back_snapshot_and_retries_next_round() {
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
        // 第一轮：bad Connect 失败 → 快照回滚，bad 不被推进
        let first = manager.reload_with_connector(&settings, connect).await;
        assert!(first.changed);
        assert!(outcome(&first, "bad").error.is_some());
        assert!(outcome(&first, "good").error.is_none());

        // 第二轮（配置不变）：失败项未进快照 → bad 重新 diff 出并再次 Connect；
        // good/codegraph 已在快照中，不应重复出现。
        let second = manager.reload_with_connector(&settings, connect).await;
        assert!(second.changed);
        assert_eq!(second.outcomes.len(), 1, "outcomes={:?}", second.outcomes);
        let bad = outcome(&second, "bad");
        assert_eq!(bad.action, ReloadAction::Connect);
        assert!(bad.error.as_deref().unwrap().contains("boom"));
    }
}
