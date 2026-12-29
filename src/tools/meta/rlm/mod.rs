//! RLM Delegate Tool — Recursive Language Model delegation.
//!
//! The `delegate` tool implements a Planner → Executor → Aggregator pipeline
//! for complex tasks. The parent agent delegates a complex task, the RLM
//! system automatically:
//!   1. Decomposes the task into independent sub-tasks (Planner)
//!   2. Executes sub-tasks in parallel via subagent loops (Executor)
//!   3. Merges results into a coherent response (Aggregator)
//!
//! This coexists with the existing `task` tool: simple tasks use `task` directly,
//! complex tasks use `delegate` to trigger the full RLM pipeline.

pub mod budget;
pub mod classifier;
pub mod formats;
mod pipeline;
pub mod planner;

pub use pipeline::{extract_json, run_rlm_pipeline, RlmResult};
pub use planner::{Planner, SubTask};

use crate::agent::AgentCoordinator;
use crate::config::models::ModelTier;
use crate::config::watcher::SettingsHandle;
use crate::config::Settings;
use crate::progress::{ModelRoutingInfo, SubagentProgress, SubagentStatus};
use crate::teams::guarding_tool_port::SubagentPermissionSeed;
use crate::teams::permission_bridge::PermissionBridge;
use crate::tools::context::ToolContext;
use crate::tools::meta::task::{SessionPermissionResolver, SessionSettingsResolver};
use crate::tools::{Tool, ToolError, ToolOutput, ToolRegistry};
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct RlmDelegateTool {
    /// Shared hot-reloadable settings; read per delegation so `/model`
    /// switches and config-file reloads take effect without a restart.
    settings_handle: SettingsHandle,
    tool_registry: std::sync::Weak<ToolRegistry>,
    coordinator: Arc<AgentCoordinator>,
    progress_store: Arc<RwLock<HashMap<String, HashMap<String, SubagentProgress>>>>,
    transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    session_settings_resolver: Option<SessionSettingsResolver>,
    permission_bridge: Option<Arc<PermissionBridge>>,
    session_rules: Option<Arc<RwLock<HashSet<String>>>>,
    propose_cache: Option<Arc<crate::permissions::ProposeApprovalCache>>,
    permission_modes: crate::permissions::PermissionModeStore,
    session_permission_resolver: Option<SessionPermissionResolver>,
}

impl RlmDelegateTool {
    pub fn new(
        settings_handle: SettingsHandle,
        tool_registry: std::sync::Weak<ToolRegistry>,
        coordinator: Arc<AgentCoordinator>,
        progress_store: Arc<RwLock<HashMap<String, HashMap<String, SubagentProgress>>>>,
        transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    ) -> Self {
        Self {
            settings_handle,
            tool_registry,
            coordinator,
            progress_store,
            transcript_store,
            session_settings_resolver: None,
            permission_bridge: None,
            session_rules: None,
            propose_cache: None,
            permission_modes: crate::permissions::PermissionModeStore::new(),
            session_permission_resolver: None,
        }
    }

    #[must_use]
    pub fn with_permission_bridge(mut self, bridge: Arc<PermissionBridge>) -> Self {
        self.permission_bridge = Some(bridge);
        self
    }

    #[must_use]
    pub fn with_session_rules(mut self, rules: Arc<RwLock<HashSet<String>>>) -> Self {
        self.session_rules = Some(rules);
        self
    }

    #[must_use]
    pub fn with_propose_cache(
        mut self,
        cache: Arc<crate::permissions::ProposeApprovalCache>,
    ) -> Self {
        self.propose_cache = Some(cache);
        self
    }

    #[must_use]
    pub fn with_permission_modes(mut self, modes: crate::permissions::PermissionModeStore) -> Self {
        self.permission_modes = modes;
        self
    }

    #[must_use]
    pub fn with_session_permission_resolver(mut self, resolver: SessionPermissionResolver) -> Self {
        self.session_permission_resolver = Some(resolver);
        self
    }

    fn permission_seed_for_context(
        &self,
        context: &ToolContext<'_>,
        settings: &crate::config::Settings,
    ) -> SubagentPermissionSeed {
        let root_mode = match self.session_permission_resolver.as_ref() {
            Some(resolve) => resolve(context.agent.session_id.as_str()).root_mode,
            None => match context.workdir {
                Some(workdir) => self.permission_modes.get(workdir).root_mode,
                None => crate::config::RootPermissionMode::default(),
            },
        };
        // `agent.subagent.permission_mode` overrides the root session's mode
        // for RLM children (spec: Optional mode override, verify CRITICAL 4).
        let (root_mode, effective_mode) = crate::teams::resolve_subagent_mode_override(
            settings.agent.subagent.permission_mode.as_deref(),
            root_mode,
            context.effective_mode,
        );
        SubagentPermissionSeed {
            root_session_id: Some(context.agent.session_id.as_str().to_string()),
            session_root: context.workdir.map(std::path::Path::to_path_buf),
            root_mode,
            effective_mode,
            bridge: self.permission_bridge.clone(),
            session_rules: self.session_rules.clone(),
            propose_cache: self.propose_cache.clone(),
        }
    }

    #[must_use]
    pub fn with_session_settings_resolver(mut self, resolver: SessionSettingsResolver) -> Self {
        self.session_settings_resolver = Some(resolver);
        self
    }

    fn settings_for_session(&self, session_id: &str) -> Settings {
        if let Some(resolver) = &self.session_settings_resolver {
            match resolver(session_id) {
                Ok(settings) => return settings,
                Err(error) => tracing::warn!(
                    session_id,
                    %error,
                    "session model resolution failed; delegate uses global settings"
                ),
            }
        }
        self.settings_handle
            .read()
            .expect("lock poisoned: settings")
            .clone()
    }
}

fn planner_routing_info(settings: &Settings) -> ModelRoutingInfo {
    let resolution = pipeline::planner_endpoint(settings);
    ModelRoutingInfo {
        provider: resolution
            .matched_provider
            .clone()
            .or_else(|| settings.models.session_provider().map(str::to_string))
            .unwrap_or_else(|| "legacy".to_string()),
        model: resolution.endpoint.name,
        tier: resolution
            .matched_provider
            .as_ref()
            .map(|_| ModelTier::Heavy),
        route_source: crate::progress::RouteSource::Scored,
        fallback_reason: resolution
            .matched_provider
            .is_none()
            .then_some(crate::progress::FallbackReason::NoTierModels),
        cross_provider: resolution.cross_provider,
        score: None,
        returned_to_session: false,
    }
}

#[async_trait]
impl Tool for RlmDelegateTool {
    fn name(&self) -> &str {
        "delegate"
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn description(&self) -> &str {
        "Delegate a complex task to the RLM system for automatic decomposition, parallel execution, and result aggregation. Use for complex, multi-step tasks that benefit from structured planning and parallel sub-agent execution. Simple tasks should use the `task` tool instead."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "The complex task to delegate — describe what needs to be done, including context and constraints"
                },
                "context": {
                    "type": "string",
                    "description": "Optional context or reference information to help the planner decompose the task effectively"
                }
            },
            "required": ["task"]
        })
    }

    async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError {
            message: "delegate requires trusted agent context".to_string(),
            code: Some("missing_agent_context".to_string()),
            exit_code: None,
        })
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let task = input["task"].as_str().unwrap_or("");
        let context_str = input["context"].as_str().unwrap_or("");
        // Trusted session identity from the execution context; `_session_id`
        // in input is ignored.
        let session_id = context.agent.session_id.as_str().to_string();

        let tool_registry = self.tool_registry.upgrade().ok_or_else(|| ToolError {
            message: "Tool registry is no longer available".to_string(),
            code: Some("registry_dropped".to_string()),
            exit_code: None,
        })?;

        let settings_snapshot = self.settings_for_session(&session_id);

        // Register root node in progress store.
        let root_node_id = uuid::Uuid::new_v4().to_string();
        {
            let mut store = self.progress_store.write().await;
            store.entry(session_id.clone()).or_default().insert(
                root_node_id.clone(),
                SubagentProgress {
                    node_id: root_node_id.clone(),
                    parent_id: None,
                    label: format!("delegate: {}", task),
                    status: SubagentStatus::Running,
                    round: None,
                    max_rounds: None,
                    current_tool: None,
                    current_params: None,
                    action_log: Vec::new(),
                    text_snapshot: None,
                    started_at: chrono::Utc::now().timestamp_millis(),
                    elapsed_ms: 0,
                    metadata: None,
                    progress_delta: None,
                    token_budget_k: None,
                    cumulative_tokens: 0,
                    error_details: None,
                    events: Vec::new(),
                    messages: Vec::new(),
                    consumed_message_ids: Vec::new(),
                    text_delta: None,
                    reasoning_delta: None,
                    llm_phase: None,
                    model_routing: Some(planner_routing_info(&settings_snapshot)),
                },
            );
        }
        let result = run_rlm_pipeline(
            &settings_snapshot,
            tool_registry,
            self.coordinator.clone(),
            context.agent,
            task,
            context_str,
            Some((self.progress_store.clone(), session_id)),
            Some(root_node_id),
            None,
            context.workdir.map(std::path::Path::to_path_buf),
            self.transcript_store.clone(),
            self.permission_seed_for_context(context, &settings_snapshot),
        )
        .await
        .map_err(|e| ToolError {
            message: e.clone(),
            code: Some("rlm_pipeline_error".to_string()),
            exit_code: None,
        })?;

        Ok(ToolOutput {
            output_type: "text".to_string(),
            content: result.aggregated,
            metadata: {
                let mut m = HashMap::new();
                m.insert(
                    "sub_task_count".to_string(),
                    serde_json::json!(result.sub_task_count),
                );
                m.insert("completed".to_string(), serde_json::json!(result.completed));
                m.insert("failed".to_string(), serde_json::json!(result.failed));
                m
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_propose_delegate_server(
        tool_name: &'static str,
        arguments: serde_json::Value,
    ) -> (String, tokio::task::JoinHandle<()>) {
        async fn chat(
            axum::extract::State((tool_name, arguments, call)): axum::extract::State<(
                &'static str,
                serde_json::Value,
                Arc<std::sync::atomic::AtomicUsize>,
            )>,
            axum::Json(request): axum::Json<serde_json::Value>,
        ) -> ([(axum::http::header::HeaderName, &'static str); 1], String) {
            let call = call.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let is_stream = request["stream"].as_bool().unwrap_or(false);
            let has_tool_result = request["messages"]
                .as_array()
                .map(|messages| messages.iter().any(|message| message["role"] == "tool"))
                .unwrap_or(false);
            let content = match call {
                0 => "[{\"prompt\":\"exercise child permissions\",\"depends_on\":[]}]".to_string(),
                1 => String::new(),
                _ => "child result".to_string(),
            };
            let planner_delta = if is_stream && !has_tool_result {
                serde_json::json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": "permission-call",
                        "type": "function",
                        "function": {"name": tool_name, "arguments": arguments.to_string()}
                    }]
                })
            } else {
                serde_json::json!({"role": "assistant", "content": content})
            };
            let body = if is_stream {
                let content = if has_tool_result { "child result" } else { "" };
                let delta = if has_tool_result {
                    serde_json::json!({"role": "assistant", "content": content})
                } else {
                    planner_delta
                };
                let finish = if has_tool_result {
                    "stop"
                } else {
                    "tool_calls"
                };
                format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({
                        "id": "mock", "object": "chat.completion.chunk", "created": 0,
                        "model": "mock", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
                    }),
                    serde_json::json!({
                        "id": "mock", "object": "chat.completion.chunk", "created": 0,
                        "model": "mock", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]
                    })
                )
            } else {
                serde_json::json!({
                    "id": "mock", "object": "chat.completion", "created": 0,
                    "model": "mock",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}]
                })
                .to_string()
            };
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                body,
            )
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock model");
        let address = listener.local_addr().unwrap();
        let call = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new()
                    .route("/v1/chat/completions", axum::routing::post(chat))
                    .with_state((tool_name, arguments, call)),
            )
            .await
            .unwrap();
        });
        (format!("http://{address}/v1"), server)
    }

    async fn run_propose_delegate_permission_case(tool_name: &'static str) {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("rlm-propose.txt");
        let arguments = if tool_name == "file_write" {
            serde_json::json!({"path": target.to_string_lossy(), "content": "must not write"})
        } else {
            serde_json::json!({"content": "must not persist", "scope": "project"})
        };
        let (base_url, server) = spawn_propose_delegate_server(tool_name, arguments).await;
        let mut settings = Settings::default();
        settings.models.profiles.clear();
        settings.models.providers.clear();
        settings.models.main.base_url = Some(base_url);
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.main.name = "mock".to_string();
        settings.agent.subagent.timeout_secs = 2;
        settings.agent.rlm.retry_enabled = false;
        settings.storage.working_dir = temp.path().to_path_buf();

        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 2));
        if tool_name == "memory_add" {
            let memory = crate::context::MemoryManager::with_settings_and_global(
                &settings,
                temp.path().to_path_buf(),
                temp.path().join("global-memory"),
            );
            registry.register(Box::new(crate::tools::meta::MemoryAddTool::new(Arc::new(
                memory,
            ))));
        }
        let bridge = Arc::new(PermissionBridge::with_timeout_secs(5));
        let cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        let coordinator = Arc::new(AgentCoordinator::new(2, 2));
        let root = coordinator
            .ensure_root(crate::agent::SessionId::new("propose-rlm"))
            .await
            .expect("running root");
        let tool = RlmDelegateTool::new(
            Arc::new(std::sync::RwLock::new(settings)),
            Arc::downgrade(&registry),
            coordinator,
            Arc::new(RwLock::new(HashMap::new())),
            None,
        )
        .with_permission_bridge(Arc::clone(&bridge))
        .with_session_rules(Arc::new(RwLock::new(HashSet::new())))
        .with_propose_cache(cache)
        .with_session_permission_resolver(Arc::new(|_| {
            crate::permissions::PermissionModeEntry {
                root_mode: crate::config::RootPermissionMode::Propose,
                effective_mode: crate::sandbox::EffectiveMode::Propose,
            }
        }));
        let context = ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("delegate-propose"),
            origin_turn_id: None,
            workdir: Some(temp.path()),
            effective_mode: crate::sandbox::EffectiveMode::Propose,
            checkpoint: None,
        };
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_by_waiter = Arc::clone(&observed);
        let bridge_for_waiter = Arc::clone(&bridge);
        let waiter = tokio::spawn(async move {
            for _ in 0..400 {
                if let Some(ask) = bridge_for_waiter.pending().await.into_iter().find(|ask| {
                    ask.tool == tool_name
                        && ask
                            .session_rule
                            .starts_with(&format!("propose:{tool_name}:"))
                }) {
                    observed_by_waiter.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = bridge_for_waiter.resolve(&ask.request_id, false).await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tool.execute_with_context(
                &context,
                serde_json::json!({"task": "trigger a mutating child tool"}),
            ),
        )
        .await
        .expect("delegate timed out")
        .expect("delegate result");
        waiter.await.expect("permission waiter");
        assert!(
            observed.load(std::sync::atomic::Ordering::SeqCst),
            "RLM child must inherit Propose and publish a pending ask; result={}",
            result.content
        );
        assert!(!target.exists(), "unapproved child write must not execute");
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn propose_rlm_child_file_write_publishes_bridge_pending() {
        run_propose_delegate_permission_case("file_write").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn propose_rlm_child_memory_add_publishes_bridge_pending() {
        run_propose_delegate_permission_case("memory_add").await;
    }

    #[test]
    fn resolver_err_falls_back_to_global_settings() {
        let registry = Arc::new(ToolRegistry::new());
        let coordinator = Arc::new(AgentCoordinator::new(2, 2));
        let progress_store = Arc::new(RwLock::new(HashMap::new()));
        let settings_handle = Arc::new(std::sync::RwLock::new(crate::config::Settings::default()));
        settings_handle.write().unwrap().models.main.name = "global-model".to_string();
        let tool = RlmDelegateTool::new(
            settings_handle,
            Arc::downgrade(&registry),
            coordinator,
            progress_store,
            None,
        )
        .with_session_settings_resolver(Arc::new(|_| anyhow::bail!("override unavailable")));

        let settings = tool.settings_for_session("session-a");
        assert_eq!(settings.models.main.name, "global-model");
    }

    #[test]
    fn planner_routing_marks_cross_provider_fallback() {
        let mut settings = crate::config::Settings::default();
        settings.models.profiles.clear();
        settings.models.providers.insert(
            "z".to_string(),
            crate::config::models::ProviderGroup {
                display_name: None,
                base_url: "https://z.example".to_string(),
                api_key: None,
                protocol: Some("openai".to_string()),
                models: vec![],
            },
        );
        settings.models.active_model = Some(crate::config::models::ActiveModelRef {
            provider: "z".to_string(),
            model: "z-main".to_string(),
        });
        let routing = planner_routing_info(&settings);
        assert_eq!(routing.provider, "z");
        assert_eq!(routing.tier, None);
        assert_eq!(routing.route_source, crate::progress::RouteSource::Scored);
        assert_eq!(
            routing.fallback_reason,
            Some(crate::progress::FallbackReason::NoTierModels)
        );
        assert!(!routing.cross_provider);
    }
}
