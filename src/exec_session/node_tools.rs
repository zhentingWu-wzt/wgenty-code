//! Agent-facing tools for the node-level state machine.
//!
//! These tools wrap [`NodeRuntime`] methods and implement the [`Tool`] trait
//! so the agent can drive node lifecycle via tool calls. Each tool holds an
//! `Arc<NodeRuntime>` (shared with the agent loop).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;

use crate::agent::ToolContext;
use crate::org_graph::{Risk, WorkGraphRequest, WorkGraphTaskKind};
use crate::tools::{Tool, ToolError, ToolOutput};

use super::node_runtime::{NodeRollbackResult, NodeRuntime, NodeVerificationOutcome};
use super::runtime_store::ExecutionSessionRuntimeStore;
use super::{RootCauseDispatchRequest, RootCauseDispatchState, WorkGraphStep};

/// Result of launching the predeclared RootCause specialist for one static
/// Work-Graph route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootCauseDispatch {
    /// Trusted identity assigned by the coordinator to the launched child.
    pub child_id: String,
}

/// Daemon-owned launcher for the fixed RootCause specialist.
#[async_trait]
pub trait RootCauseDispatcher: Send + Sync {
    /// Launch the registered RootCause child using the trusted parent context.
    async fn dispatch(
        &self,
        context: &ToolContext<'_>,
        request: RootCauseDispatchRequest,
    ) -> Result<RootCauseDispatch, ToolError>;
}

pub(crate) enum RuntimeBinding {
    Fixed(Arc<NodeRuntime>),
    Store(Arc<ExecutionSessionRuntimeStore>),
}

impl RuntimeBinding {
    pub(crate) fn resolve(
        &self,
        context: Option<&ToolContext<'_>>,
        ensure_turn: bool,
    ) -> Result<Arc<NodeRuntime>, ToolError> {
        match self {
            Self::Fixed(runtime) => Ok(Arc::clone(runtime)),
            Self::Store(store) => {
                let context = context.ok_or_else(missing_tool_context)?;
                let result = if ensure_turn {
                    store.ensure_turn(&context.agent.session_id)
                } else {
                    store.runtime_for(&context.agent.session_id)
                };
                result.map_err(|error| ToolError {
                    message: format!("{error:#}"),
                    code: Some("execution_session_runtime_failed".into()),
                    exit_code: None,
                })
            }
        }
    }
}

pub(crate) fn missing_tool_context() -> ToolError {
    ToolError {
        message: "work-graph tools require a trusted tool context".into(),
        code: Some("missing_tool_context".into()),
        exit_code: None,
    }
}

/// `begin_node` -- start a new verifiable work unit.
pub struct BeginNodeTool {
    runtime: RuntimeBinding,
}

impl BeginNodeTool {
    pub fn new(runtime: Arc<NodeRuntime>) -> Self {
        Self {
            runtime: RuntimeBinding::Fixed(runtime),
        }
    }

    /// Creates a context-scoped node tool backed by a runtime store.
    pub fn with_runtime_store(store: Arc<ExecutionSessionRuntimeStore>) -> Self {
        Self {
            runtime: RuntimeBinding::Store(store),
        }
    }

    async fn execute_for_runtime(
        runtime: Arc<NodeRuntime>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let goal = input
            .get("goal")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError {
                message: "missing or invalid 'goal' field".into(),
                code: Some("invalid_input".into()),
                exit_code: None,
            })?
            .to_string();
        let verify_commands = input
            .get("verify_commands")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ToolError {
                message: "missing or invalid 'verify_commands' field".into(),
                code: Some("invalid_input".into()),
                exit_code: None,
            })?
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect::<Vec<_>>();
        let expected_files = input
            .get("expected_files")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let task_kind = match input.get("task_kind").and_then(|value| value.as_str()) {
            None => WorkGraphTaskKind::Implementation,
            Some(value) => serde_json::from_value(serde_json::Value::String(value.into()))
                .map_err(|_| ToolError {
                    message: "invalid 'task_kind': expected 'implementation' or 'diagnosis'".into(),
                    code: Some("invalid_input".into()),
                    exit_code: None,
                })?,
        };
        let requires_human_review = input
            .get("requires_human_review")
            .map(|value| {
                value.as_bool().ok_or_else(|| ToolError {
                    message: "invalid 'requires_human_review': expected boolean".into(),
                    code: Some("invalid_input".into()),
                    exit_code: None,
                })
            })
            .transpose()?
            .unwrap_or(false);
        let risk = match input.get("risk") {
            None => Risk::Medium,
            Some(value) => serde_json::from_value(value.clone()).map_err(|_| ToolError {
                message: "invalid 'risk': expected 'low', 'medium', or 'high'".into(),
                code: Some("invalid_input".into()),
                exit_code: None,
            })?,
        };
        let has_test_infra = input
            .get("has_test_infra")
            .map(|value| {
                value.as_bool().ok_or_else(|| ToolError {
                    message: "invalid 'has_test_infra': expected boolean".into(),
                    code: Some("invalid_input".into()),
                    exit_code: None,
                })
            })
            .transpose()?
            .unwrap_or(true);
        let max_specialists = input
            .get("max_specialists")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|number| *number <= 3)
                    .ok_or_else(|| ToolError {
                        message: "invalid 'max_specialists': expected an integer in 0..=3".into(),
                        code: Some("invalid_input".into()),
                        exit_code: None,
                    })
            })
            .transpose()?
            .unwrap_or(1) as u8;
        let node_id = runtime
            .begin_node_with_work_graph(
                goal,
                Vec::new(),
                Vec::new(),
                verify_commands,
                expected_files,
                WorkGraphRequest {
                    task_kind,
                    requires_human_review,
                    risk,
                    has_test_infra,
                    max_specialists,
                },
            )
            .await
            .map_err(|e| ToolError {
                message: format!("{e:#}"),
                code: Some("begin_node_failed".into()),
                exit_code: None,
            })?;

        Ok(ToolOutput {
            output_type: "text".into(),
            content: json!({
                "node_id": node_id,
                "status": "running"
            })
            .to_string(),
            metadata: std::collections::HashMap::new(),
        })
    }
}

#[async_trait]
impl Tool for BeginNodeTool {
    fn name(&self) -> &str {
        "begin_node"
    }

    fn description(&self) -> &str {
        "Start a new verifiable work unit (node) with a goal, verify commands, \
and expected changed files. The current node must be Verified or absent. \
The runtime records the current turn as the node's start point for later \
verify scope and rollback."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "goal": {
                    "type": "string",
                    "description": "Human-readable goal for this work unit."
                },
                "verify_commands": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Supplemental final verification commands run after runtime-owned verification anchors (e.g. cargo test --doc)."
                },
                "expected_files": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Files expected to change within this node. Empty = no boundary check.",
                    "default": []
                },
                "task_kind": {
                    "type": "string",
                    "enum": ["implementation", "diagnosis"],
                    "description": "Bounded code-owned Work-Graph template category.",
                    "default": "implementation"
                },
                "requires_human_review": {
                    "type": "boolean",
                    "description": "Require a trusted human approval before completion.",
                    "default": false
                },
                "risk": {
                    "type": "string",
                    "enum": ["low", "medium", "high"],
                    "description": "Risk tier. 'high' forces the terminal human review gate; 'low' strips the predeclared diagnose stage.",
                    "default": "medium"
                },
                "has_test_infra": {
                    "type": "boolean",
                    "description": "Set false when the workspace has no deterministic test commands; composes a compile+verify graph without the test anchor phase.",
                    "default": true
                },
                "max_specialists": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 3,
                    "description": "Diagnostic channel capacity; 0 strips the diagnose stage entirely.",
                    "default": 1
                }
            },
            "required": ["goal", "verify_commands"]
        })
    }

    // is_read_only defaults to false.

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        Self::execute_for_runtime(self.runtime.resolve(None, false)?, input).await
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Self::execute_for_runtime(self.runtime.resolve(Some(context), true)?, input).await
    }
}

/// `verify_node` -- verify the current node.
pub struct VerifyNodeTool {
    runtime: RuntimeBinding,
    root_cause_dispatcher: Option<Arc<dyn RootCauseDispatcher>>,
}

impl VerifyNodeTool {
    pub fn new(runtime: Arc<NodeRuntime>) -> Self {
        Self {
            runtime: RuntimeBinding::Fixed(runtime),
            root_cause_dispatcher: None,
        }
    }

    /// Creates a context-scoped verification tool backed by a runtime store.
    pub fn with_runtime_store(store: Arc<ExecutionSessionRuntimeStore>) -> Self {
        Self {
            runtime: RuntimeBinding::Store(store),
            root_cause_dispatcher: None,
        }
    }

    /// Creates a daemon-scoped verification tool that launches the registered
    /// RootCause child whenever code-owned routing selects that static edge.
    pub fn with_runtime_store_and_root_cause_dispatcher(
        store: Arc<ExecutionSessionRuntimeStore>,
        root_cause_dispatcher: Arc<dyn RootCauseDispatcher>,
    ) -> Self {
        Self {
            runtime: RuntimeBinding::Store(store),
            root_cause_dispatcher: Some(root_cause_dispatcher),
        }
    }

    async fn execute_for_runtime(runtime: Arc<NodeRuntime>) -> Result<ToolOutput, ToolError> {
        let outcome = runtime.verify_current_node().await.map_err(|e| ToolError {
            message: format!("{e:#}"),
            code: Some("verify_node_failed".into()),
            exit_code: None,
        })?;

        if let NodeVerificationOutcome::WorkGraph(result) = outcome {
            let mut metadata = std::collections::HashMap::new();
            metadata.insert("next_step".into(), json!(result.next_step));
            return Ok(ToolOutput {
                output_type: "text".into(),
                content: json!({ "next_step": result.next_step }).to_string(),
                metadata,
            });
        }
        let NodeVerificationOutcome::Legacy(result) = outcome else {
            unreachable!("work graph returned above");
        };

        let mut metadata = std::collections::HashMap::new();
        metadata.insert("status".into(), json!(result.status));
        metadata.insert("retry_count".into(), json!(result.retry_count));

        Ok(ToolOutput {
            output_type: "text".into(),
            content: json!({
                "status": result.status,
                "retry_count": result.retry_count,
                "failure_reason": result.failure_reason
            })
            .to_string(),
            metadata,
        })
    }
}

#[async_trait]
impl Tool for VerifyNodeTool {
    fn name(&self) -> &str {
        "verify_node"
    }

    fn description(&self) -> &str {
        "Verify the current node by executing its verify commands and checking \
for out-of-bounds changes. On success the node transitions to Verified. \
On failure the node transitions to Failed and the failure reason is returned \
for self-correction. After exceeding the retry budget, the session is marked \
Failed."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        Self::execute_for_runtime(self.runtime.resolve(None, false)?).await
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        _input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let runtime = self.runtime.resolve(Some(context), false)?;
        let mut output = Self::execute_for_runtime(runtime).await?;
        let is_root_cause_route =
            output.metadata.get("next_step") == Some(&json!(WorkGraphStep::RootCause));
        let (RuntimeBinding::Store(store), Some(dispatcher)) =
            (&self.runtime, &self.root_cause_dispatcher)
        else {
            return Ok(output);
        };
        if !is_root_cause_route {
            return Ok(output);
        }

        match store
            .prepare_root_cause_dispatch(&context.agent.session_id)
            .map_err(|error| ToolError {
                message: format!("{error:#}"),
                code: Some("root_cause_dispatch_failed".into()),
                exit_code: None,
            })? {
            RootCauseDispatchState::Pending { child_id } => {
                output
                    .metadata
                    .insert("root_cause_child_id".into(), json!(child_id));
            }
            RootCauseDispatchState::Ready(request) => {
                match dispatcher.dispatch(context, request).await {
                    Ok(dispatch) => {
                        output
                            .metadata
                            .insert("root_cause_child_id".into(), json!(dispatch.child_id));
                    }
                    Err(error) => {
                        store
                            .cancel_root_cause_dispatch(&context.agent.session_id)
                            .map_err(|cleanup| ToolError {
                                message: format!("{cleanup:#}"),
                                code: Some("root_cause_dispatch_failed".into()),
                                exit_code: None,
                            })?;
                        return Err(error);
                    }
                }
            }
        }
        output.content = json!({
            "next_step": WorkGraphStep::RootCause,
            "status": "root_cause_dispatched",
            "root_cause_child_id": output.metadata.get("root_cause_child_id"),
            "waiting_on": format!(
                "root-cause specialist {} is running in the background; its report arrives via <child-results>. \
                 Read-only tools plus start_shell_session/run_shell_command/run_test remain available while waiting; \
                 mutating tools stay blocked until the report is submitted.",
                output.metadata.get("root_cause_child_id").and_then(|id| id.as_str()).unwrap_or("unknown")
            )
        })
        .to_string();
        Ok(output)
    }
}

/// `rollback_node` -- roll back to the most recent verified node.
pub struct RollbackNodeTool {
    runtime: RuntimeBinding,
}

impl RollbackNodeTool {
    pub fn new(runtime: Arc<NodeRuntime>) -> Self {
        Self {
            runtime: RuntimeBinding::Fixed(runtime),
        }
    }

    /// Creates a context-scoped rollback tool backed by a runtime store.
    pub fn with_runtime_store(store: Arc<ExecutionSessionRuntimeStore>) -> Self {
        Self {
            runtime: RuntimeBinding::Store(store),
        }
    }

    async fn execute_for_runtime(runtime: Arc<NodeRuntime>) -> Result<ToolOutput, ToolError> {
        let result: NodeRollbackResult = runtime.rollback_node().await.map_err(|e| ToolError {
            message: format!("{e:#}"),
            code: Some("rollback_node_failed".into()),
            exit_code: None,
        })?;

        Ok(ToolOutput {
            output_type: "text".into(),
            content: json!({
                "rolled_back_to": result.rolled_back_to,
                "removed_nodes": result.removed_nodes
            })
            .to_string(),
            metadata: std::collections::HashMap::new(),
        })
    }
}

#[async_trait]
impl Tool for RollbackNodeTool {
    fn name(&self) -> &str {
        "rollback_node"
    }

    fn description(&self) -> &str {
        "Roll back to the most recent Verified node, removing all nodes after \
it and restoring the workspace to that node's state. Requires at least one \
Verified node."
    }

    fn input_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {}
        })
    }

    async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        Self::execute_for_runtime(self.runtime.resolve(None, false)?).await
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        _input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Self::execute_for_runtime(self.runtime.resolve(Some(context), false)?).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex, RwLock};

    use anyhow::Result;
    use async_trait::async_trait;
    use tempfile::TempDir;

    use super::*;
    use crate::agent::{AgentExecutionContext, SessionId, ToolContext, ToolInvocationId};
    use crate::exec_session::{
        CommandExecutor, CommandRun, ExecutionSessionRuntimeStore, NodeStatus, SessionCoordinator,
        SessionSource, VerifyGate,
    };
    use crate::tools::checkpoint_store::CheckpointStore;

    struct RecordingExecutor {
        calls: Arc<Mutex<Vec<String>>>,
    }

    struct FailingExecutor;

    #[async_trait]
    impl CommandExecutor for RecordingExecutor {
        async fn execute(&self, command: &str, _project_root: &Path) -> Result<CommandRun> {
            self.calls.lock().expect("calls lock").push(command.into());
            Ok(CommandRun {
                cmd: command.into(),
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[async_trait]
    impl CommandExecutor for FailingExecutor {
        async fn execute(&self, command: &str, _project_root: &Path) -> Result<CommandRun> {
            Ok(CommandRun {
                cmd: command.into(),
                exit_code: Some(1),
                stdout: String::new(),
                stderr: "command failed".into(),
            })
        }
    }

    #[tokio::test]
    async fn contextual_begin_and_verify_run_one_session_graph() {
        let directory = TempDir::new().expect("temp directory");
        let store = Arc::new(ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            Arc::new(CheckpointStore::new(directory.path())),
            2,
        ));
        let root = AgentExecutionContext::root(SessionId::new("contextual-session"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("tool-a"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };
        let begin = BeginNodeTool::with_runtime_store(Arc::clone(&store));
        let verify = VerifyNodeTool::with_runtime_store(store);

        let begin_output = begin
            .execute_with_context(
                &context,
                json!({
                    "goal": "contextual graph",
                    "verify_commands": ["true"],
                    "expected_files": []
                }),
            )
            .await
            .expect("begin scoped node");
        let verify_output = verify
            .execute_with_context(&context, json!({}))
            .await
            .expect("verify scoped node");

        assert!(begin_output.content.contains("node_id"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&verify_output.content)
                .expect("structured verify output")["status"],
            "verified"
        );
    }

    #[tokio::test]
    async fn begin_node_tool_persists_requested_diagnosis_template() {
        let directory = TempDir::new().expect("temp directory");
        let store = Arc::new(ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            Arc::new(CheckpointStore::new(directory.path())),
            2,
        ));
        let root = AgentExecutionContext::root(SessionId::new("diagnosis-template"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("tool-diagnosis"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };
        let begin = BeginNodeTool::with_runtime_store(Arc::clone(&store));

        begin
            .execute_with_context(
                &context,
                json!({
                    "goal": "diagnose a failing test",
                    "verify_commands": ["true"],
                    "task_kind": "diagnosis"
                }),
            )
            .await
            .expect("begin diagnosis node");

        assert_eq!(
            store.selected_template_id_for_test(&root.session_id),
            Some("diagnosis-v1".into())
        );
    }

    #[tokio::test]
    async fn begin_node_tool_composes_signature_template_from_facts() {
        let directory = TempDir::new().expect("temp directory");
        let store = Arc::new(ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            Arc::new(CheckpointStore::new(directory.path())),
            2,
        ));
        let root = AgentExecutionContext::root(SessionId::new("signature-template"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("tool-signature"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };
        let begin = BeginNodeTool::with_runtime_store(Arc::clone(&store));

        begin
            .execute_with_context(
                &context,
                json!({
                    "goal": "risky change without test infra",
                    "verify_commands": ["true"],
                    "risk": "high",
                    "has_test_infra": false
                }),
            )
            .await
            .expect("begin composed node");

        assert_eq!(
            store.selected_template_id_for_test(&root.session_id),
            Some("impl+no-test+review+risk-high".into())
        );
    }

    #[tokio::test]
    async fn begin_node_tool_rejects_invalid_closed_set_facts() {
        let directory = TempDir::new().expect("temp directory");
        let store = Arc::new(ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            Arc::new(CheckpointStore::new(directory.path())),
            2,
        ));
        let root = AgentExecutionContext::root(SessionId::new("invalid-facts"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("tool-invalid-facts"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };
        let begin = BeginNodeTool::with_runtime_store(Arc::clone(&store));

        for (field, value, expected_fragment) in [
            ("risk", json!("extreme"), "'risk'"),
            ("max_specialists", json!(4), "'max_specialists'"),
            ("max_specialists", json!(-1), "'max_specialists'"),
            ("has_test_infra", json!("yes"), "'has_test_infra'"),
        ] {
            let error = begin
                .execute_with_context(
                    &context,
                    json!({
                        "goal": "invalid facts",
                        "verify_commands": ["true"],
                        field: value
                    }),
                )
                .await
                .expect_err("closed-set violations must be rejected");
            assert_eq!(error.code.as_deref(), Some("invalid_input"));
            assert!(
                error.message.contains(expected_fragment),
                "error should name the field: {}",
                error.message
            );
        }
        assert!(
            store
                .selected_template_id_for_test(&root.session_id)
                .is_none(),
            "rejected calls must not persist a work graph"
        );
    }

    #[tokio::test]
    async fn store_backed_begin_without_context_is_rejected_without_creating_a_runtime() {
        let directory = TempDir::new().expect("temp directory");
        let begin = BeginNodeTool::with_runtime_store(Arc::new(ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            Arc::new(CheckpointStore::new(directory.path())),
            2,
        )));

        let error = begin
            .execute(json!({
                "goal": "unscoped graph",
                "verify_commands": ["true"],
                "expected_files": []
            }))
            .await
            .expect_err("context-free graph tool must fail closed");

        assert_eq!(error.code.as_deref(), Some("missing_tool_context"));
        assert!(
            !directory
                .path()
                .join(".wgenty-code")
                .join("snapshots")
                .exists(),
            "unscoped tool call must not create a runtime session"
        );
    }

    #[tokio::test]
    async fn node_tools_use_rust_profile_anchors_in_order() {
        let directory = TempDir::new().expect("temp directory");
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"p\"\n",
        )
        .expect("write manifest");
        let coordinator = Arc::new(RwLock::new(
            SessionCoordinator::new(
                "tool-e2e".into(),
                SessionSource::AgentSelf,
                directory.path(),
                Arc::new(CheckpointStore::new(directory.path())),
            )
            .expect("session coordinator"),
        ));
        coordinator
            .write()
            .expect("coordinator write lock")
            .begin_turn()
            .expect("begin turn");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(VerifyGate::new_with_default_hooks(
            Arc::clone(&coordinator),
            Arc::new(RecordingExecutor {
                calls: Arc::clone(&calls),
            }),
        ));
        let runtime = Arc::new(NodeRuntime::new_with_default_hooks(
            coordinator.clone(),
            gate,
            2,
        ));
        let begin = BeginNodeTool::new(Arc::clone(&runtime));
        let verify = VerifyNodeTool::new(runtime);

        let schema = begin.input_schema();
        assert!(schema["properties"].get("compile_commands").is_none());
        assert!(schema["properties"].get("test_commands").is_none());

        begin
            .execute(json!({
                "goal": "tool e2e",
                "verify_commands": ["cargo test --doc"],
                "expected_files": []
            }))
            .await
            .expect("begin node tool");
        let output = verify.execute(json!({})).await.expect("verify node tool");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output.content).expect("structured output")
                ["next_step"],
            "Complete"
        );
        assert_eq!(
            calls.lock().expect("calls lock").as_slice(),
            [
                "cargo check",
                "cargo test --all",
                "cargo clippy --all-targets -- -D warnings",
                "cargo test --doc",
            ]
        );
        assert_eq!(
            coordinator
                .read()
                .expect("coordinator read lock")
                .current_node()
                .expect("current node")
                .status,
            NodeStatus::Verified
        );
    }

    #[tokio::test]
    async fn verify_node_tool_marks_node_failed_when_work_graph_escalates() {
        let directory = TempDir::new().expect("temp directory");
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname = \"p\"\n",
        )
        .expect("write manifest");
        let coordinator = Arc::new(RwLock::new(
            SessionCoordinator::new(
                "tool-escalation".into(),
                SessionSource::AgentSelf,
                directory.path(),
                Arc::new(CheckpointStore::new(directory.path())),
            )
            .expect("session coordinator"),
        ));
        coordinator
            .write()
            .expect("coordinator write lock")
            .begin_turn()
            .expect("begin turn");
        let gate = Arc::new(VerifyGate::new_with_default_hooks(
            Arc::clone(&coordinator),
            Arc::new(FailingExecutor),
        ));
        let runtime = Arc::new(NodeRuntime::new_with_default_hooks(
            Arc::clone(&coordinator),
            gate,
            1,
        ));
        BeginNodeTool::new(Arc::clone(&runtime))
            .execute(json!({
                "goal": "tool escalation",
                "verify_commands": [],
                "expected_files": []
            }))
            .await
            .expect("begin node tool");

        let output = VerifyNodeTool::new(runtime)
            .execute(json!({}))
            .await
            .expect("verify node tool");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output.content).expect("structured output")
                ["next_step"],
            "Escalate"
        );
        assert_eq!(
            coordinator
                .read()
                .expect("coordinator")
                .current_node()
                .expect("current node")
                .status,
            NodeStatus::Failed
        );
    }
}
