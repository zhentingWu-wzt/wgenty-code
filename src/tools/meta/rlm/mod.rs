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
use crate::tools::context::ToolContext;
use crate::tools::meta::task::SessionSettingsResolver;
use crate::tools::{Tool, ToolError, ToolOutput, ToolRegistry};
use async_trait::async_trait;
use std::collections::HashMap;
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
            None,
            self.transcript_store.clone(),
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
