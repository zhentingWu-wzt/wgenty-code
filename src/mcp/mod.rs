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

pub struct McpManager {
    servers: Arc<RwLock<HashMap<String, McpServerConnection>>>,
    tool_registry: Arc<ToolRegistry>,
    resource_manager: Arc<ResourceManager>,
    prompt_manager: Arc<PromptManager>,
    sampling_manager: Arc<SamplingManager>,
    /// daemon 启动时注入的 agent 工具注册表；CLI 直连场景为 None，
    /// 此时 connect/reload 只维护 servers 状态，不触碰任何 registry。
    agent_registry: RwLock<Option<Arc<crate::tools::ToolRegistry>>>,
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

        // 逐字段变更均触发 Reconnect，且 plan 携带的是新配置
        // （T2 执行器依赖此契约：用新参数重连，而非沿用旧值）
        let mut by_command = base.clone();
        by_command.command = "other".to_string();
        let plan = plan_reload(&[base.clone()], &[by_command.clone()]);
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(plan.actions[0].1.command, "other");

        let mut by_args = base.clone();
        by_args.args = vec!["--x".to_string()];
        let plan = plan_reload(&[base.clone()], &[by_args.clone()]);
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(plan.actions[0].1.args, vec!["--x".to_string()]);

        let mut by_env = base.clone();
        by_env.env.insert("K".to_string(), "V".to_string());
        let plan = plan_reload(&[base.clone()], &[by_env.clone()]);
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(plan.actions[0].1.env.get("K").unwrap(), "V");

        let mut by_cwd = base.clone();
        by_cwd.cwd = Some(std::path::PathBuf::from("/tmp"));
        let plan = plan_reload(&[base.clone()], &[by_cwd.clone()]);
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].0, ReloadAction::Reconnect);
        assert_eq!(
            plan.actions[0].1.cwd.as_deref(),
            Some(std::path::Path::new("/tmp"))
        );

        let mut by_auto = base.clone();
        by_auto.auto_start = false;
        let plan = plan_reload(&[base.clone()], &[by_auto.clone()]);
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
