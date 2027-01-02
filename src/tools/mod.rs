//! Tools Module — the agent's hands: file I/O, search, command execution.
//!
//! Organized by capability domain:
//!   - filesystem/  — read, write, edit, apply_patch, list_files, view
//!   - search/      — grep, glob, full-text search
//!   - execution/   — shell commands, session management, git
//!   - meta/        — think, lsp, ask_user_question

pub mod checkpoint;
pub mod checkpoint_store;
pub mod context;
pub mod execution;
pub mod executor;
pub mod filesystem;
pub mod meta;
pub mod search;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock, Weak};

pub use context::ToolContext;

/// Resolve a (possibly relative) file path against an optional per-agent workdir.
///
/// Absolute paths are returned unchanged. Relative paths join `workdir` when set
/// (s12 worktree isolation), otherwise fall back to the process cwd. The
/// returned path is owned so callers can use it directly in fs APIs.
pub fn resolve_path(file_path: &str, workdir: Option<&std::path::Path>) -> std::path::PathBuf {
    let p = std::path::Path::new(file_path);
    if p.is_absolute() {
        p.to_path_buf()
    } else if let Some(dir) = workdir {
        dir.join(p)
    } else {
        p.to_path_buf()
    }
}

/// Tool trait for all tools
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn input_schema(&self) -> serde_json::Value;

    fn is_read_only(&self) -> bool {
        false
    }

    /// Whether *this specific call* is read-only. Defaults to the tool-level
    /// [`is_read_only`](Self::is_read_only) classification; only tools with an
    /// internal classifier override it (e.g. `run_shell_command` accepts a
    /// single provably read-only command in Propose mode).
    fn is_read_only_call(&self, _args: &serde_json::Value) -> bool {
        self.is_read_only()
    }

    /// Whether this tool requires explicit user confirmation before execution.
    /// External MCP tools use this when the client cannot prove they are
    /// read-only; built-in tools retain their existing specialized policies.
    fn requires_confirmation(&self) -> bool {
        false
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError>;

    /// Contextual execution path.
    ///
    /// Identity-sensitive tools override this to read the trusted
    /// [`ToolContext`] (agent identity, session, depth, cancellation) instead
    /// of trusting model-supplied JSON. The default adapter delegates to
    /// [`execute`](Self::execute) so context-free tools need no changes; they
    /// simply ignore the context.
    async fn execute_with_context(
        &self,
        _context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        self.execute(input).await
    }

    fn tool_definition(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "function",
            "function": {
                "name": self.name(),
                "description": self.description(),
                "parameters": self.input_schema()
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    pub output_type: String,
    pub content: String,
    pub metadata: HashMap<String, serde_json::Value>,
}

impl ToolOutput {
    /// Creates a plain-text tool output with no metadata.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            output_type: "text".to_string(),
            content: content.into(),
            metadata: HashMap::new(),
        }
    }

    /// Metadata serialized for the model-visible tool result.
    ///
    /// UI/event consumers still receive the full [`ToolOutput::metadata`], but
    /// bulky edit payloads (full old/new file contents) are omitted here so
    /// they are not echoed back into the conversation on every later round.
    pub fn model_metadata(&self) -> serde_json::Value {
        let full = serde_json::to_value(&self.metadata)
            .unwrap_or_else(|_| serde_json::Value::Object(serde_json::Map::new()));
        sanitize_metadata_for_model(&full)
    }
}

/// Metadata keys that carry bulky or host-internal payloads for UI/event
/// consumers only; omit them from model-visible tool results.
const MODEL_OMIT_METADATA_KEYS: &[&str] =
    &["diffs", "old_content", "new_content", "permission_mode"];

/// Metadata key prefixes omitted from model-visible tool results (sandbox
/// backend details are useful for the UI but not for the model).
const MODEL_OMIT_METADATA_PREFIXES: &[&str] = &["sandbox_"];

/// Remove UI-only bulky fields from metadata before exposing it in a
/// model-visible tool result. Non-object metadata is returned unchanged.
pub fn sanitize_metadata_for_model(metadata: &serde_json::Value) -> serde_json::Value {
    match metadata {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, value) in map {
                let omitted = MODEL_OMIT_METADATA_KEYS.contains(&key.as_str())
                    || MODEL_OMIT_METADATA_PREFIXES
                        .iter()
                        .any(|prefix| key.starts_with(prefix));
                if !omitted {
                    out.insert(key.clone(), value.clone());
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod model_metadata_tests {
    use super::*;

    #[test]
    fn sanitize_metadata_omits_ui_and_sandbox_fields() {
        let input = serde_json::json!({
            "files_changed": ["a.py"],
            "diffs": {"a.py": {"old_content": "x", "new_content": "y"}},
            "old_content": "x",
            "new_content": "y",
            "permission_mode": "yolo",
            "sandbox_backend": "seatbelt",
            "sandbox_bypassed": true,
        });
        let out = sanitize_metadata_for_model(&input);
        assert_eq!(out, serde_json::json!({"files_changed": ["a.py"]}));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolError {
    pub message: String,
    pub code: Option<String>,
    /// Process exit code when the failure is a command that ran and exited
    /// non-zero (or was killed by the sandbox). Recorded in tool metrics.
    pub exit_code: Option<i32>,
}

impl ToolError {
    /// Build a coded tool error with no process exit code.
    pub fn coded(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: Some(code.into()),
            exit_code: None,
        }
    }

    /// Build a tool error for a process that exited with `exit_code`.
    pub fn with_exit_code(
        message: impl Into<String>,
        code: impl Into<String>,
        exit_code: i32,
    ) -> Self {
        Self {
            message: message.into(),
            code: Some(code.into()),
            exit_code: Some(exit_code),
        }
    }
}

pub struct ToolRegistry {
    tools: RwLock<HashMap<String, Arc<dyn Tool>>>,
    /// Tool name → source label (`builtin` or MCP server name). Populated at
    /// registration so metrics can attribute calls without re-deriving from
    /// naming conventions (remote names are only prefixed on collision).
    tool_sources: RwLock<HashMap<String, String>>,
    root_cause_guard: RwLock<Option<Arc<crate::exec_session::ExecutionSessionRuntimeStore>>>,
    pub checkpoint_manager: Arc<CheckpointManager>,
    pub checkpoint_store: Arc<CheckpointStore>,
    sandbox: Arc<crate::sandbox::SandboxManager>,
    command_sessions: Arc<execution::session_manager::CommandSessionManager>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::with_project_root(
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            checkpoint_store::DEFAULT_KEEP_N,
        )
    }

    /// Construct a registry scoped to `project_root` (checkpoint snapshots live
    /// under `<project_root>/.wgenty-code/checkpoints/`).
    pub fn with_project_root(project_root: impl Into<std::path::PathBuf>, keep_n: usize) -> Self {
        let sandbox = std::sync::Arc::new(crate::sandbox::SandboxManager::new());
        let command_sessions = std::sync::Arc::new(
            execution::session_manager::CommandSessionManager::new().with_sandbox(sandbox.clone()),
        );
        let store = std::sync::Arc::new(CheckpointStore::with_keep_n(project_root, keep_n));
        let checkpoint_manager =
            std::sync::Arc::new(checkpoint::CheckpointManager::new(store.clone()));
        let registry = Self {
            tools: RwLock::new(HashMap::new()),
            tool_sources: RwLock::new(HashMap::new()),
            root_cause_guard: RwLock::new(None),
            checkpoint_manager: checkpoint_manager.clone(),
            checkpoint_store: store,
            sandbox: sandbox.clone(),
            command_sessions: command_sessions.clone(),
        };

        // Checkpoint tools
        registry.register(Box::new(checkpoint::CheckpointTool::new(
            checkpoint_manager.clone(),
        )));
        registry.register(Box::new(checkpoint::UndoTool::new(
            checkpoint_manager.clone(),
        )));
        // Meta tools
        registry.register(Box::new(meta::ask_user_question::AskUserQuestionTool::new()));
        registry.register(Box::new(meta::update_plan::UpdatePlanTool::new()));
        registry.register(Box::new(meta::skill::SkillTool::new()));
        registry.register(Box::new(meta::team_message::TeamMessageTool::new()));
        registry.register(Box::new(meta::request_approval::RequestApprovalTool::new()));
        // Filesystem tools
        registry.register(Box::new(filesystem::apply_patch::ApplyPatchTool::new()));
        registry.register(Box::new(filesystem::file_read::FileReadTool::new()));
        registry.register(Box::new(filesystem::file_edit::FileEditTool::new()));
        registry.register(Box::new(filesystem::file_write::FileWriteTool::new()));
        // Execution tools
        registry.register(Box::new(
            execution::run_shell_command::RunShellCommandTool::with_sandbox(sandbox.clone()),
        ));
        registry.register(Box::new(
            execution::start_shell_session::StartShellSessionTool::new(command_sessions.clone()),
        ));
        registry.register(Box::new(execution::write_stdin::WriteStdinTool::new(
            command_sessions.clone(),
        )));
        registry.register(Box::new(execution::kill_session::KillSessionTool::new(
            command_sessions,
        )));
        // Search tools
        registry.register(Box::new(search::search::SearchTool::new()));
        registry.register(Box::new(search::web_search::WebSearchTool::new()));
        registry.register(Box::new(search::web_fetch::WebFetchTool::new()));
        registry.register(Box::new(search::glob_search::GlobTool::new()));
        registry.register(Box::new(search::grep::GrepTool::new()));
        // Filesystem tools (more)
        registry.register(Box::new(filesystem::list_files::ListFilesTool::new()));
        registry.register(Box::new(filesystem::view::ViewTool::new()));
        // Execution tools (git)
        registry.register(Box::new(execution::git_operations::GitOperationsTool::new()));
        // Execution tools (test runner)
        registry.register(Box::new(execution::run_test::RunTestTool::new(sandbox)));
        // Meta tools (more)
        registry.register(Box::new(meta::think::ThinkTool::new()));
        registry.register(Box::new(meta::compact::CompactTool::new()));
        registry.register(Box::new(meta::lsp::LspTool::new()));
        registry.register(Box::new(
            meta::dismiss_codegraph_guidance::DismissCodegraphGuidanceTool::new(),
        ));
        registry.register(Box::new(crate::tasks::management::TaskManagementTool::new()));
        registry
    }

    /// Register context-scoped ExecutionSession tools backed by `runtime_store`.
    ///
    /// The registry is global and can serve multiple trusted agent sessions,
    /// so it must not retain one mutable `SessionCoordinator`. Each adapter
    /// resolves a per-session runtime exclusively from its [`ToolContext`].
    pub fn register_exec_session_tools(
        &self,
        runtime_store: Arc<crate::exec_session::ExecutionSessionRuntimeStore>,
    ) {
        self.register(Box::new(
            crate::exec_session::VerifyAndCompleteTool::with_runtime_store(Arc::clone(
                &runtime_store,
            )),
        ));
        self.register(Box::new(
            crate::exec_session::BeginNodeTool::with_runtime_store(Arc::clone(&runtime_store)),
        ));
        self.register(Box::new(
            crate::exec_session::DecomposeNodeTool::with_runtime_store(Arc::clone(&runtime_store)),
        ));
        self.register(Box::new(
            crate::exec_session::VerifyNodeTool::with_runtime_store(Arc::clone(&runtime_store)),
        ));
        self.register(Box::new(
            crate::exec_session::RollbackNodeTool::with_runtime_store(runtime_store),
        ));
    }

    /// Enables the daemon-only fixed RootCause route: the `verify_node` tool
    /// launches the registered specialist and root-agent mutating calls are
    /// held until that child publishes its trusted handoff.
    pub fn enable_static_root_cause_route(
        self: &Arc<Self>,
        runtime_store: Arc<crate::exec_session::ExecutionSessionRuntimeStore>,
    ) {
        let dispatcher = Arc::new(RegistryRootCauseDispatcher {
            registry: Arc::downgrade(self),
        });
        self.register(Box::new(
            crate::exec_session::VerifyNodeTool::with_runtime_store_and_root_cause_dispatcher(
                Arc::clone(&runtime_store),
                dispatcher,
            ),
        ));
        *self
            .root_cause_guard
            .write()
            .expect("lock poisoned: root-cause guard") = Some(runtime_store);
    }

    /// Dispatches a RootCause specialist only when a trusted session's
    /// persisted Work-Graph state indicates that recovery is required.
    ///
    /// The session and parent identity are derived from `context`; callers
    /// cannot select a route, node, attempt, or child role through tool JSON.
    pub async fn dispatch_recovered_root_cause(
        self: &Arc<Self>,
        context: &crate::agent::ToolContext<'_>,
    ) -> Result<Option<String>, ToolError> {
        let store = self
            .root_cause_guard
            .read()
            .expect("lock poisoned: root-cause guard")
            .clone()
            .ok_or_else(|| ToolError {
                message: "static root-cause route is not enabled".into(),
                code: Some("root_cause_dispatch_failed".into()),
                exit_code: None,
            })?;
        let Some(request) = store
            .prepare_recovered_root_cause_dispatch(&context.agent.session_id)
            .map_err(|error| ToolError {
                message: format!("{error:#}"),
                code: Some("root_cause_dispatch_failed".into()),
                exit_code: None,
            })?
        else {
            return Ok(None);
        };
        let dispatcher = RegistryRootCauseDispatcher {
            registry: Arc::downgrade(self),
        };
        match crate::exec_session::node_tools::RootCauseDispatcher::dispatch(
            &dispatcher,
            context,
            request,
        )
        .await
        {
            Ok(dispatch) => Ok(Some(dispatch.child_id)),
            Err(error) => {
                store
                    .cancel_root_cause_dispatch(&context.agent.session_id)
                    .map_err(|cleanup| ToolError {
                        message: format!("{cleanup:#}"),
                        code: Some("root_cause_dispatch_failed".into()),
                        exit_code: None,
                    })?;
                Err(error)
            }
        }
    }

    /// Register the trusted specialist handoff sink used by daemon sub-agents.
    ///
    /// Unlike general ExecutionSession lifecycle tools, this adapter also
    /// needs the daemon's [`AgentCoordinator`](crate::agent::AgentCoordinator)
    /// to derive the live child role from a trusted execution context.
    pub fn register_specialist_report_tool(
        &self,
        runtime_store: Arc<crate::exec_session::ExecutionSessionRuntimeStore>,
        coordinator: Arc<crate::agent::AgentCoordinator>,
    ) {
        self.register(Box::new(
            crate::exec_session::SubmitSpecialistReportTool::new(runtime_store, coordinator),
        ));
    }

    /// Apply provider-aware configuration after construction.
    ///
    /// The local `web_search` tool stays registered for every provider:
    ///
    /// - `anthropic`: the request layer rewrites the `web_search` entry into
    ///   the server-side `web_search_20250305` tool (see
    ///   `convert_tools_to_anthropic`), so the model uses Anthropic's native
    ///   search. Removing the local entry here would disable search entirely —
    ///   the server-side tool is only injected by converting this exact entry.
    /// - `openai`-compat / `deepseek`: the entry executes locally
    ///   (DuckDuckGo → keyless Bing fallback → optional Tavily).
    pub fn with_settings(self, settings: &crate::config::Settings) -> Self {
        let provider = crate::api::provider::resolve_provider(
            &settings.models.main.endpoint_base_url(),
            settings.models.main.provider.as_deref(),
        );
        tracing::debug!(
            provider = provider.name(),
            "web_search stays registered for all providers"
        );
        let rtk_settings = settings.integrations.rtk.clone();
        let recall = std::sync::Arc::new(crate::rtk::recall::RecallStore::new(
            self.checkpoint_store.project_root(),
            crate::rtk::recall::RecallConfig::from(&rtk_settings.recall),
        ));
        self.register(Box::new(
            execution::run_shell_command::RunShellCommandTool::with_sandbox(self.sandbox.clone())
                .with_rtk(rtk_settings.clone())
                .with_rtk_recall(self.checkpoint_store.project_root())
                .with_guardian(crate::runtime::guardian::Guardian::new(
                    crate::runtime::guardian::GuardianConfig::from(&settings.integrations.guardian),
                )),
        ));
        self.register(Box::new(
            search::grep::GrepTool::new()
                .with_rtk(rtk_settings.clone())
                .with_rtk_recall(self.checkpoint_store.project_root()),
        ));
        self.register(Box::new(
            filesystem::file_read::RtkFileReadTool::new()
                .with_rtk(rtk_settings.clone())
                .with_rtk_recall(self.checkpoint_store.project_root()),
        ));
        self.register(Box::new(
            execution::start_shell_session::StartShellSessionTool::new(
                self.command_sessions.clone(),
            )
            .with_rtk(rtk_settings.clone())
            .with_rtk_recall(self.checkpoint_store.project_root()),
        ));
        self.register(Box::new(
            execution::write_stdin::WriteStdinTool::new(self.command_sessions.clone())
                .with_rtk(rtk_settings.clone())
                .with_rtk_recall(self.checkpoint_store.project_root()),
        ));
        if rtk_settings.enabled && rtk_settings.recall.enabled {
            self.register(Box::new(execution::recall::RecallOutputTool::new(recall)));
        }
        self
    }

    /// Register a tool. Takes `&self` so it works on an `Arc<ToolRegistry>`,
    /// enabling runtime registration (e.g. background MCP tool connection).
    pub fn register(&self, tool: Box<dyn Tool>) {
        let name = tool.name().to_string();
        self.tools
            .write()
            .expect("lock poisoned: tools")
            .insert(name, Arc::from(tool));
    }

    /// Remove a tool by name. Used in headless/autonomous mode to strip
    /// tools that require interaction (ask_user_question, delegate, etc.).
    pub fn remove_tool(&self, name: &str) {
        self.tools
            .write()
            .expect("lock poisoned: tools")
            .remove(name);
        self.tool_sources
            .write()
            .expect("lock poisoned: tool sources")
            .remove(name);
    }

    /// Register a remote tool, preserving its standard name when available and
    /// prefixing it with the server name only when it collides with an existing
    /// built-in or remote tool.
    pub fn register_external(&self, server_name: &str, tool: Box<dyn Tool>) -> String {
        let original_name = tool.name().to_string();
        let mut tools = self.tools.write().expect("lock poisoned: tools");
        if !tools.contains_key(&original_name) {
            self.tool_sources
                .write()
                .expect("lock poisoned: tool sources")
                .insert(original_name.clone(), server_name.to_string());
            tools.insert(original_name.clone(), Arc::from(tool));
            return original_name;
        }

        let exposed_name = format!("{server_name}__{original_name}");
        self.tool_sources
            .write()
            .expect("lock poisoned: tool sources")
            .insert(exposed_name.clone(), server_name.to_string());
        tools.insert(exposed_name.clone(), Arc::from(tool));
        exposed_name
    }

    /// Register a proxy whose exposed name was already de-duplicated by the
    /// caller (e.g. `build_tool_proxies`). Writes `tool_sources` so the tool is
    /// covered by `remove_external_tools_for`. Semantically identical to
    /// `register_external` minus the prefixing pass.
    pub fn register_external_pre_exposed(&self, server_name: &str, tool: Box<dyn Tool>) -> String {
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
        let mut sources = self
            .tool_sources
            .write()
            .expect("lock poisoned: tool sources");
        for name in &names {
            tools.remove(name);
            sources.remove(name);
        }
        names.len()
    }

    /// Wire the external skill registry into the `skill` tool so it can resolve external skills.
    ///
    /// Replaces the existing `SkillTool` (created via `SkillTool::new()` without a registry)
    /// with one that has the registry wired, enabling the model to invoke external skills
    /// via the `skill` tool.
    pub fn wire_skill_registry(&self, registry: Arc<crate::knowledge::ExternalSkillRegistry>) {
        let new_tool: Box<dyn Tool> = Box::new(meta::skill::SkillTool::with_registry(
            registry,
            crate::knowledge::LoadedSkillContext::default(),
        ));
        self.tools
            .write()
            .expect("lock poisoned: tools")
            .insert("skill".to_string(), Arc::from(new_tool));
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools
            .read()
            .expect("lock poisoned: tools")
            .get(name)
            .cloned()
    }

    /// Source server name for a registered external tool (read-clone), used by
    /// MCP hot-reload tests to assert `tool_sources` mapping without exposing
    /// the private field. Returns None for built-in tools.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn external_tool_source(&self, tool_name: &str) -> Option<String> {
        self.tool_sources
            .read()
            .expect("lock poisoned: tool sources")
            .get(tool_name)
            .cloned()
    }

    pub fn list(&self) -> Vec<Arc<dyn Tool>> {
        self.tools
            .read()
            .expect("lock poisoned: tools")
            .values()
            .cloned()
            .collect()
    }

    /// Tool-not-found message with closest-name suggestions so a misremembered
    /// tool name can be corrected in the same turn.
    fn unknown_tool_message(&self, name: &str) -> String {
        let tools = self.tools.read().expect("lock poisoned: tools");
        let mut candidates: Vec<(usize, &str)> = tools
            .keys()
            .map(|candidate| (suggestion_distance(name, candidate), candidate.as_str()))
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        let suggestions: Vec<&str> = candidates
            .into_iter()
            .filter(|(distance, _)| *distance <= 3)
            .take(3)
            .map(|(_, candidate)| candidate)
            .collect();
        if suggestions.is_empty() {
            let mut all: Vec<&str> = tools.keys().map(String::as_str).collect();
            all.sort_unstable();
            format!(
                "Tool not found: {}. Available tools: {}",
                name,
                all.join(", ")
            )
        } else {
            format!(
                "Tool not found: {}. Did you mean: {}?",
                name,
                suggestions.join(", ")
            )
        }
    }

    pub async fn execute(
        &self,
        name: &str,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let tool = self
            .tools
            .read()
            .expect("lock poisoned: tools")
            .get(name)
            .cloned();
        match tool {
            Some(tool) => tool.execute(input).await,
            None => Err(ToolError {
                message: self.unknown_tool_message(name),
                code: Some("tool_not_found".to_string()),
                exit_code: None,
            }),
        }
    }

    /// Executes a tool with the trusted [`ToolContext`].
    ///
    /// This is the path identity-sensitive tools must use: the agent identity,
    /// session, depth, and cancellation token come from trusted runtime state,
    /// never from model-supplied JSON. Forging `_agent_id`/`_session_id`/
    /// `_subagent_depth` in `input` has no effect because the context is
    /// authoritative.
    ///
    /// Before executing mutating filesystem tools (`file_edit`, `file_write`,
    /// `apply_patch`), captures pre-edit file content into the active turn
    /// snapshot when `context.checkpoint` and `context.origin_turn_id` are set.
    /// Read-only tools plus the command-execution family that must stay
    /// available while a root-cause specialist runs in the background.
    ///
    /// Command execution is technically not read-only — a shell command can
    /// write anything, including tracked sources — but command side effects
    /// are never captured by `maybe_capture_pre_edit` (only file_edit /
    /// file_write / apply_patch are), during the wait or otherwise. The race
    /// this guard exists to prevent is *checkpointed* persistent edits vs.
    /// rollback; admitting commands does not weaken that invariant because
    /// they never participated in checkpointing in the first place. Blocking
    /// them froze the waiting agent completely: it could not run tests or
    /// builds to verify the fix the specialist would later assess.
    /// When the tool-metrics ledger is active, every call through this path is
    /// timed and recorded (outcome, failure category, latency, output size).
    /// Arguments and outputs are never persisted.
    fn is_allowed_during_root_cause_wait(tool: &dyn Tool) -> bool {
        tool.is_read_only()
            || matches!(
                tool.name(),
                "start_shell_session"
                    | "run_shell_command"
                    | "run_test"
                    | "background"
                    | "write_stdin"
                    | "kill_session"
            )
    }

    pub async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        name: &str,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        if !crate::tool_metrics::is_enabled() {
            return self.execute_with_context_inner(context, name, input).await;
        }
        // Extract the command head before `input` is moved into the call.
        // Only the leading token is kept, so arguments never reach the ledger.
        let command_head = match name {
            "run_shell_command" | "start_shell_session" | "background" => input
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(crate::tool_metrics::sanitize_command_head),
            // `run_test` takes no command text (it derives cargo/jest/pytest
            // from the project), so it has no head to record.
            _ => None,
        };
        let started = std::time::Instant::now();
        let result = self.execute_with_context_inner(context, name, input).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let source = self.tool_source_of(name);
        let role = (context.agent.depth > 0).then(|| "subagent".to_string());
        let record = match &result {
            Ok(output) => {
                let mut record = crate::tool_metrics::ToolCallRecord::success(
                    crate::tool_metrics::now_ms(),
                    context.agent.session_id.as_str(),
                    name,
                    source,
                    duration_ms,
                    output.content.len() as u64,
                );
                record.exit_code = output
                    .metadata
                    .get("exit_code")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|v| i32::try_from(v).ok());
                record
            }
            Err(error) => crate::tool_metrics::ToolCallRecord::failure(
                crate::tool_metrics::now_ms(),
                context.agent.session_id.as_str(),
                name,
                source,
                crate::tool_metrics::FailureCategory::from_error_code(error.code.as_deref()),
                error.code.clone(),
                duration_ms,
            )
            .with_exit_code(error.exit_code),
        };
        let record = record
            .with_agent(Some(context.agent.agent_id.as_str()), role)
            .with_project_path(context.workdir.and_then(|p| p.to_str()))
            .with_command_head(command_head);
        crate::tool_metrics::record_global(record);
        result
    }

    /// Source label for metrics: the MCP server name for remote tools,
    /// `builtin` otherwise.
    fn tool_source_of(&self, name: &str) -> String {
        self.tool_sources
            .read()
            .expect("lock poisoned: tool sources")
            .get(name)
            .cloned()
            .unwrap_or_else(|| "builtin".to_string())
    }

    async fn execute_with_context_inner(
        &self,
        context: &ToolContext<'_>,
        name: &str,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let tool = self
            .tools
            .read()
            .expect("lock poisoned: tools")
            .get(name)
            .cloned();
        match tool {
            Some(tool) => {
                if !Self::is_allowed_during_root_cause_wait(tool.as_ref())
                    && name != "submit_specialist_report"
                    && self
                        .root_cause_guard
                        .read()
                        .expect("lock poisoned: root-cause guard")
                        .as_ref()
                        .is_some_and(|store| {
                            store
                                .root_cause_pending(&context.agent.session_id)
                                .unwrap_or(true)
                        })
                {
                    return Err(ToolError {
                        message:
                            "the static Work-Graph is waiting for its root-cause specialist report"
                                .into(),
                        code: Some("root_cause_pending".into()),
                        exit_code: None,
                    });
                }
                maybe_capture_pre_edit(context, name, &input);
                tool.execute_with_context(context, input).await
            }
            None => Err(ToolError {
                message: self.unknown_tool_message(name),
                code: Some("tool_not_found".to_string()),
                exit_code: None,
            }),
        }
    }
}

/// Levenshtein edit distance over Unicode scalar values.
fn edit_distance(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    for (i, ca) in a_chars.iter().enumerate() {
        let mut curr = vec![i + 1];
        for (j, cb) in b_chars.iter().enumerate() {
            curr.push(if ca == cb {
                prev[j]
            } else {
                1 + prev[j].min(curr[j]).min(prev[j + 1])
            });
        }
        prev = curr;
    }
    prev[b_chars.len()]
}

/// Distance used for tool-name suggestions: plain edit distance, but a name
/// whose underscore-separated tokens appear in order inside the registered
/// name (e.g. `read` → `file_read`, `run_command` → `run_shell_command`) is a
/// strong match regardless of the extra prefix tokens.
fn suggestion_distance(name: &str, candidate: &str) -> usize {
    let direct = edit_distance(name, candidate);
    let name_tokens: Vec<&str> = name.split('_').filter(|t| !t.is_empty()).collect();
    let candidate_tokens: Vec<&str> = candidate.split('_').filter(|t| !t.is_empty()).collect();
    if !name_tokens.is_empty() {
        let mut cursor = 0;
        let mut matched = 0;
        for token in &name_tokens {
            if let Some(offset) = candidate_tokens[cursor..]
                .iter()
                .position(|candidate_token| candidate_token == token)
            {
                cursor += offset + 1;
                matched += 1;
            }
        }
        if matched == name_tokens.len() {
            return direct.min(1);
        }
    }
    direct
}

struct RegistryRootCauseDispatcher {
    registry: Weak<ToolRegistry>,
}

#[async_trait]
impl crate::exec_session::node_tools::RootCauseDispatcher for RegistryRootCauseDispatcher {
    async fn dispatch(
        &self,
        context: &ToolContext<'_>,
        request: crate::exec_session::RootCauseDispatchRequest,
    ) -> Result<crate::exec_session::node_tools::RootCauseDispatch, ToolError> {
        let registry = self.registry.upgrade().ok_or_else(|| ToolError {
            message: "tool registry is no longer available for root-cause dispatch".into(),
            code: Some("root_cause_dispatch_failed".into()),
            exit_code: None,
        })?;
        let task = registry.get("task").ok_or_else(|| ToolError {
            message: "registered task tool is unavailable for root-cause dispatch".into(),
            code: Some("root_cause_dispatch_failed".into()),
            exit_code: None,
        })?;
        // This is the sole code-owned edge that may cross the root mutation
        // guard while a RootCause route is reserved. Calling the registered
        // TaskTool directly avoids treating the runtime's own child launch as
        // an agent-originated write; ordinary root `task` calls still enter
        // `ToolRegistry::execute_with_context` and remain blocked.
        let output = task
            .execute_with_context(
                context,
                serde_json::json!({
                    "subagent_type": "root-cause",
                    "description": "Diagnose anchored failure",
                    "prompt": request.prompt
                }),
            )
            .await?;
        let child_id = output
            .metadata
            .get("child_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| ToolError {
                message: "root-cause task did not return a trusted child id".into(),
                code: Some("root_cause_dispatch_failed".into()),
                exit_code: None,
            })?;
        if output.metadata.get("root_cause_route_bound") != Some(&serde_json::json!(true)) {
            return Err(ToolError {
                message: "root-cause child was not bound before it started".into(),
                code: Some("root_cause_dispatch_failed".into()),
                exit_code: None,
            });
        }
        Ok(crate::exec_session::node_tools::RootCauseDispatch {
            child_id: child_id.to_string(),
        })
    }
}

/// Best-effort pre-edit capture for mutating filesystem tools. Never blocks
/// the tool call: missing context / path extraction failures are ignored
/// (logged by the capture implementation).
fn maybe_capture_pre_edit(context: &ToolContext<'_>, tool_name: &str, args: &serde_json::Value) {
    let (Some(capture), Some(turn_id)) = (context.checkpoint, context.origin_turn_id) else {
        return;
    };
    if context.effective_mode == crate::sandbox::EffectiveMode::Plan {
        return;
    }
    let paths = match tool_name {
        "file_edit" | "file_write" => args
            .get("path")
            .and_then(|v| v.as_str())
            .map(|p| vec![p.to_string()])
            .unwrap_or_default(),
        "apply_patch" => args
            .get("patch")
            .and_then(|v| v.as_str())
            .map(filesystem::extract_patch_paths)
            .unwrap_or_default(),
        _ => return,
    };
    for path in paths {
        if path.is_empty() {
            continue;
        }
        let abs = resolve_path(&path, context.workdir);
        capture.capture_file(turn_id, &abs);
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// Re-export all tool types
pub use checkpoint::{CheckpointManager, CheckpointTool, UndoTool};
pub use checkpoint_store::CheckpointStore;
pub use execution::{
    BackgroundManager, BackgroundResult, BackgroundTool, CommandSessionManager, GitOperationsTool,
    KillSessionTool, RunShellCommandTool, RunTestTool, StartShellSessionTool, WriteStdinTool,
};
pub use executor::ToolExecutor;
pub use filesystem::{
    ApplyPatchTool, FileEditTool, FileReadTool, FileWriteTool, ListFilesTool, ViewTool,
};
pub use meta::{
    AskUserQuestionTool, CompactTool, LoadSkillTool, LspTool, RlmDelegateTool, SkillTool,
    SubagentTraceTool, TaskTool, TeamMessageTool, ThinkTool, UpdatePlanTool,
};
pub use search::{GlobTool, GrepTool, SearchTool, WebFetchTool, WebSearchTool};

#[cfg(test)]
mod external_tool_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct NamedTool(&'static str);

    #[test]
    fn unknown_tool_message_suggests_closest_names() {
        let registry = ToolRegistry::new();
        let message = registry.unknown_tool_message("read");
        assert!(
            message.contains("Did you mean:") && message.contains("file_read"),
            "unknown tool error must suggest the closest registered tool; got: {message}"
        );
    }

    #[test]
    fn unknown_tool_message_lists_available_tools_when_nothing_is_close() {
        let registry = ToolRegistry::new();
        let message = registry.unknown_tool_message("totally_unrelated_tool_name");
        assert!(
            message.contains("Available tools:") && message.contains("file_read"),
            "no close match must list the available tools; got: {message}"
        );
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "test"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                output_type: "text".to_string(),
                content: String::new(),
                metadata: HashMap::new(),
            })
        }
    }

    /// A probe tool that records the trusted caller identity from the
    /// contextual path and panics if the context-free path is used.
    struct ContextProbe;

    #[async_trait]
    impl Tool for ContextProbe {
        fn name(&self) -> &str {
            "context_probe"
        }
        fn description(&self) -> &str {
            "records trusted context"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            panic!("contextual path must be used")
        }
        async fn execute_with_context(
            &self,
            context: &ToolContext<'_>,
            _input: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(context.agent.agent_id.to_string()))
        }
    }

    struct RootCauseTaskProbe(Arc<AtomicBool>);

    #[async_trait]
    impl Tool for RootCauseTaskProbe {
        fn name(&self) -> &str {
            "task"
        }

        fn description(&self) -> &str {
            "records internal root-cause dispatch"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            Err(ToolError {
                message: "task requires a trusted context".into(),
                code: Some("missing_agent_context".into()),
                exit_code: None,
            })
        }

        async fn execute_with_context(
            &self,
            _context: &ToolContext<'_>,
            _input: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.0.store(true, Ordering::SeqCst);
            Ok(ToolOutput {
                output_type: "json".into(),
                content: "{}".into(),
                metadata: HashMap::from([
                    ("child_id".into(), serde_json::json!("root-cause-child")),
                    ("root_cause_route_bound".into(), serde_json::json!(true)),
                ]),
            })
        }
    }

    #[tokio::test]
    async fn execute_with_context_uses_trusted_agent_id_not_forged_input() {
        let registry = ToolRegistry::new();
        registry.register(Box::new(ContextProbe));

        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("s"));
        let invocation_id = crate::agent::ToolInvocationId::new("inv-1");
        let context = ToolContext {
            agent: &root,
            invocation_id,
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: None,
        };

        // Input carries forged identity fields; they must be ignored.
        let forged = serde_json::json!({
            "_agent_id": "forged-agent",
            "_session_id": "forged-session",
            "_subagent_depth": 0,
        });

        let output = registry
            .execute_with_context(&context, "context_probe", forged)
            .await
            .unwrap();

        assert_eq!(output.content, root.agent_id.to_string());
        assert_ne!(output.content, "forged-agent");
    }

    #[tokio::test]
    async fn execute_with_context_defaults_to_context_free_execute() {
        // NamedTool does not override execute_with_context, so the default
        // adapter must delegate to execute.
        let registry = ToolRegistry::new();
        registry.register(Box::new(NamedTool("adapter_probe")));

        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("s"));
        let context = ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("inv-2"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: None,
        };

        let output = registry
            .execute_with_context(&context, "adapter_probe", serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(output.output_type, "text");
    }

    #[test]
    fn rtk_recall_tool_is_registered_only_when_enabled() {
        let temp = tempfile::tempdir().unwrap();
        let disabled = ToolRegistry::with_project_root(temp.path(), 2)
            .with_settings(&crate::config::Settings::default());
        assert!(disabled.get("recall_output").is_none());

        let mut settings = crate::config::Settings::default();
        settings.integrations.rtk.enabled = true;
        let enabled = ToolRegistry::with_project_root(temp.path(), 2).with_settings(&settings);
        assert!(enabled.get("recall_output").is_some());
    }

    #[tokio::test]
    async fn pre_edit_capture_runs_before_file_write_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("a.txt"), "original").unwrap();

        let registry = ToolRegistry::with_project_root(root, 10);
        let store = registry.checkpoint_store.clone();
        store.begin_turn("turn-1").unwrap();

        let root_agent =
            crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("s"));
        let context = ToolContext {
            agent: &root_agent,
            invocation_id: crate::agent::ToolInvocationId::new("inv-cap"),
            origin_turn_id: Some("turn-1"),
            workdir: Some(root),
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: Some(store.as_ref()),
        };

        // First write captures pre-edit content then overwrites.
        registry
            .execute_with_context(
                &context,
                "file_write",
                serde_json::json!({"path": "a.txt", "content": "first"}),
            )
            .await
            .unwrap();
        // Second write of same file must not replace the first capture.
        registry
            .execute_with_context(
                &context,
                "file_write",
                serde_json::json!({"path": "a.txt", "content": "second"}),
            )
            .await
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "second"
        );
        let summary = store.rewind("turn-1").unwrap();
        assert!(summary.contains("restored 1"), "{summary}");
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "original"
        );
    }

    #[tokio::test]
    async fn pre_edit_capture_skipped_in_plan_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("a.txt"), "original").unwrap();
        let registry = ToolRegistry::with_project_root(root, 10);
        let store = registry.checkpoint_store.clone();
        store.begin_turn("turn-plan").unwrap();
        let root_agent =
            crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("s"));
        let context = ToolContext {
            agent: &root_agent,
            invocation_id: crate::agent::ToolInvocationId::new("inv-plan"),
            origin_turn_id: Some("turn-plan"),
            workdir: Some(root),
            effective_mode: crate::sandbox::EffectiveMode::Plan,
            checkpoint: Some(store.as_ref()),
        };
        registry
            .execute_with_context(
                &context,
                "file_write",
                serde_json::json!({"path": "a.txt", "content": "changed"}),
            )
            .await
            .unwrap();
        let infos = store.list().unwrap();
        let turn = infos.iter().find(|t| t.turn_id == "turn-plan").unwrap();
        assert_eq!(turn.file_count, 0, "plan mode must not capture files");
    }

    #[tokio::test]
    async fn propose_mode_still_captures_pre_edit() {
        // T-Checkpoint (change `unattended-permission-profile`): only Plan
        // skips capture — Propose-approved writes must be checkpointed for
        // /undo, mirroring the Plan test above with the new mode.
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::write(root.join("cp.txt"), "before").expect("seed file");
        let registry = ToolRegistry::with_project_root(root, 10);
        let store = registry.checkpoint_store.clone();
        store.begin_turn("turn-propose").expect("begin turn");
        let root_agent =
            crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("s"));
        let context = ToolContext {
            agent: &root_agent,
            invocation_id: crate::agent::ToolInvocationId::new("inv-propose"),
            origin_turn_id: Some("turn-propose"),
            workdir: Some(root),
            effective_mode: crate::sandbox::EffectiveMode::Propose,
            checkpoint: Some(store.as_ref()),
        };
        registry
            .execute_with_context(
                &context,
                "file_write",
                serde_json::json!({"path": "cp.txt", "content": "after"}),
            )
            .await
            .expect("write executes");
        let infos = store.list().unwrap();
        let turn = infos
            .iter()
            .find(|t| t.turn_id == "turn-propose")
            .expect("propose turn snapshot exists");
        assert_eq!(
            turn.file_count, 1,
            "Propose-approved writes must be checkpointed for /undo"
        );
        assert!(
            turn.files.iter().any(|f| f.path.ends_with("cp.txt")),
            "the written file must be in the manifest: {:?}",
            turn.files
        );
    }

    #[test]
    fn external_tools_keep_names_unless_they_collide() {
        let registry = ToolRegistry::new();
        let first = registry.register_external("codegraph", Box::new(NamedTool("remote_unique")));
        let second = registry.register_external("other", Box::new(NamedTool("remote_unique")));

        assert_eq!(first, "remote_unique");
        assert_eq!(second, "other__remote_unique");
        assert!(registry.get("remote_unique").is_some());
        assert!(registry.get("other__remote_unique").is_some());
    }

    #[tokio::test]
    async fn static_root_cause_route_blocks_root_mutation_while_child_is_unbound() {
        let directory = tempfile::tempdir().expect("temp directory");
        let registry = Arc::new(ToolRegistry::with_project_root(directory.path(), 2));
        let runtime_store = Arc::new(crate::exec_session::ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            registry.checkpoint_store.clone(),
            2,
        ));
        registry.register_exec_session_tools(runtime_store.clone());
        registry.enable_static_root_cause_route(runtime_store.clone());
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new(
            "root-cause-guard-session",
        ));
        runtime_store
            .ensure_turn(&root.session_id)
            .expect("start graph turn");
        runtime_store
            .runtime_for(&root.session_id)
            .expect("resolve graph runtime")
            .begin_node("diagnose".into(), Vec::new(), Vec::new())
            .await
            .expect("start graph node");
        runtime_store.seed_root_cause_route_for_test(&root.session_id);
        runtime_store
            .prepare_root_cause_dispatch(&root.session_id)
            .expect("reserve root-cause route");
        let context = ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("blocked-root-mutation"),
            origin_turn_id: None,
            workdir: Some(directory.path()),
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };

        let error = registry
            .execute_with_context(
                &context,
                "file_write",
                serde_json::json!({ "path": "blocked.txt", "content": "must wait" }),
            )
            .await
            .expect_err("root must wait while the root-cause child is being created");

        assert_eq!(error.code.as_deref(), Some("root_cause_pending"));
        assert!(!directory.path().join("blocked.txt").exists());

        let child = crate::agent::AgentExecutionContext {
            session_id: root.session_id.clone(),
            agent_id: crate::agent::AgentId::new("untrusted-root-cause-child"),
            parent_id: Some(root.agent_id.clone()),
            depth: 1,
            cancellation: root.cancellation.child_token(),
        };
        let child_context = ToolContext {
            agent: &child,
            invocation_id: crate::agent::ToolInvocationId::new("blocked-child-verify"),
            origin_turn_id: None,
            workdir: Some(directory.path()),
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };
        let error = registry
            .execute_with_context(&child_context, "verify_node", serde_json::json!({}))
            .await
            .expect_err("a root-cause child must not restart anchored verification");
        assert_eq!(error.code.as_deref(), Some("root_cause_pending"));
    }

    #[cfg(unix)] // sandbox spawn (job-object) requires Unix process primitives; Windows returns Access is denied.
    #[tokio::test]
    async fn root_cause_wait_allows_read_only_and_command_tools_but_blocks_mutation() {
        let directory = tempfile::tempdir().expect("temp directory");
        let registry = Arc::new(ToolRegistry::with_project_root(directory.path(), 2));
        let runtime_store = Arc::new(crate::exec_session::ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            registry.checkpoint_store.clone(),
            2,
        ));
        registry.register_exec_session_tools(runtime_store.clone());
        registry.enable_static_root_cause_route(runtime_store.clone());
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new(
            "root-cause-wait-allowance",
        ));
        runtime_store
            .ensure_turn(&root.session_id)
            .expect("start graph turn");
        runtime_store
            .runtime_for(&root.session_id)
            .expect("resolve graph runtime")
            .begin_node("diagnose".into(), Vec::new(), Vec::new())
            .await
            .expect("start graph node");
        runtime_store.seed_root_cause_route_for_test(&root.session_id);
        runtime_store
            .prepare_root_cause_dispatch(&root.session_id)
            .expect("reserve root-cause route");
        let context = ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("wait-allowance"),
            origin_turn_id: None,
            workdir: Some(directory.path()),
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };

        // Read-only search tool: allowed.
        registry
            .execute_with_context(
                &context,
                "grep",
                serde_json::json!({ "pattern": "nothing", "path": "." }),
            )
            .await
            .expect("read-only grep must be allowed while waiting");

        // Command-execution family: allowed so the waiting agent can run
        // tests/builds to verify the fix the specialist will assess.
        let output = registry
            .execute_with_context(
                &context,
                "run_shell_command",
                serde_json::json!({ "command": "echo wait-ok" }),
            )
            .await
            .expect("run_shell_command must be allowed while waiting");
        assert!(output.content.contains("wait-ok"), "{:?}", output.content);

        // Mutating filesystem tools: still blocked.
        let error = registry
            .execute_with_context(
                &context,
                "file_write",
                serde_json::json!({ "path": "blocked.txt", "content": "must wait" }),
            )
            .await
            .expect_err("mutation must stay blocked while waiting");
        assert_eq!(error.code.as_deref(), Some("root_cause_pending"));
        assert!(!directory.path().join("blocked.txt").exists());
    }

    #[tokio::test]
    async fn internal_root_cause_dispatch_bypasses_only_the_registry_guard() {
        let directory = tempfile::tempdir().expect("temp directory");
        let registry = Arc::new(ToolRegistry::with_project_root(directory.path(), 2));
        let runtime_store = Arc::new(crate::exec_session::ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            registry.checkpoint_store.clone(),
            2,
        ));
        registry.enable_static_root_cause_route(runtime_store.clone());
        let invoked = Arc::new(AtomicBool::new(false));
        registry.register(Box::new(RootCauseTaskProbe(invoked.clone())));

        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new(
            "internal-root-cause-dispatch",
        ));
        runtime_store
            .ensure_turn(&root.session_id)
            .expect("start graph turn");
        runtime_store
            .runtime_for(&root.session_id)
            .expect("resolve runtime")
            .begin_node("diagnose".into(), Vec::new(), Vec::new())
            .await
            .expect("start graph node");
        runtime_store.seed_root_cause_route_for_test(&root.session_id);
        let crate::exec_session::RootCauseDispatchState::Ready(request) = runtime_store
            .prepare_root_cause_dispatch(&root.session_id)
            .expect("reserve static route")
        else {
            panic!("route must be ready for its first child");
        };
        let context = ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("internal-root-cause-dispatch"),
            origin_turn_id: None,
            workdir: Some(directory.path()),
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };

        let dispatcher = RegistryRootCauseDispatcher {
            registry: Arc::downgrade(&registry),
        };
        let dispatch = crate::exec_session::node_tools::RootCauseDispatcher::dispatch(
            &dispatcher,
            &context,
            request,
        )
        .await
        .expect("code-owned dispatcher must cross the root guard");

        assert_eq!(dispatch.child_id, "root-cause-child");
        assert!(invoked.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn recovered_root_cause_dispatch_uses_new_bound_child_without_running_anchors() {
        let directory = tempfile::tempdir().expect("temp directory");
        let registry = Arc::new(ToolRegistry::with_project_root(directory.path(), 2));
        let first_store = Arc::new(crate::exec_session::ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            registry.checkpoint_store.clone(),
            2,
        ));
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new(
            "recovered-root-cause-dispatch",
        ));
        first_store
            .ensure_turn(&root.session_id)
            .expect("start graph turn");
        first_store
            .runtime_for(&root.session_id)
            .expect("resolve runtime")
            .begin_node("diagnose".into(), Vec::new(), Vec::new())
            .await
            .expect("start graph node");
        first_store.seed_root_cause_route_for_test(&root.session_id);
        drop(first_store);

        let recovered_store = Arc::new(crate::exec_session::ExecutionSessionRuntimeStore::new(
            directory.path().to_path_buf(),
            registry.checkpoint_store.clone(),
            2,
        ));
        registry.enable_static_root_cause_route(recovered_store.clone());
        let invoked = Arc::new(AtomicBool::new(false));
        registry.register(Box::new(RootCauseTaskProbe(invoked.clone())));
        let context = ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("recovered-root-cause-dispatch"),
            origin_turn_id: None,
            workdir: Some(directory.path()),
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };

        let child_id = registry
            .dispatch_recovered_root_cause(&context)
            .await
            .expect("dispatch recovered route")
            .expect("recovered route needs a new child");

        assert_eq!(child_id, "root-cause-child");
        assert!(invoked.load(Ordering::SeqCst));
        assert_eq!(
            recovered_store
                .work_state_for_test(&root.session_id)
                .graph_audit()
                .iter()
                .filter(|event| event.kind == crate::org_graph::GraphAuditKind::AnchorCompleted)
                .count(),
            0,
            "recovery must not rerun anchors"
        );
    }

    /// Records only the sanitized leading token of `command` for
    /// command-class tools; arguments never reach the ledger.
    #[serial_test::serial]
    #[tokio::test]
    async fn execute_with_context_records_only_the_command_head() {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-tools-mod-cmd-head-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("tool_metrics.db");
        let ledger = crate::tool_metrics::ToolMetricsLedger::open(&db).expect("ledger");
        let previous = crate::tool_metrics::global_tool_metrics_ledger();
        crate::tool_metrics::set_global_tool_metrics_ledger(Some(ledger.clone()));

        let registry = ToolRegistry::new();
        registry.register(Box::new(NamedTool("run_shell_command")));
        registry.register(Box::new(NamedTool("grep")));
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("s"));
        let context = ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("inv-cmd-head"),
            origin_turn_id: None,
            workdir: Some(dir.as_path()),
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            checkpoint: None,
        };

        registry
            .execute_with_context(
                &context,
                "run_shell_command",
                serde_json::json!({ "command": "cargo test -- --secret-token" }),
            )
            .await
            .expect("command tool succeeds");
        registry
            .execute_with_context(
                &context,
                "grep",
                serde_json::json!({ "pattern": "needle", "path": "." }),
            )
            .await
            .expect("grep succeeds");

        ledger.flush();
        crate::tool_metrics::set_global_tool_metrics_ledger(previous);

        let conn = crate::tool_metrics::ledger::open_tool_metrics_db(&db).expect("reopen");
        let head_for = |tool: &str| -> Option<String> {
            conn.query_row(
                "SELECT command_head FROM tool_calls WHERE tool_name = ?1",
                [tool],
                |r| r.get(0),
            )
            .expect("row present")
        };
        assert_eq!(head_for("run_shell_command").as_deref(), Some("cargo"));
        assert_eq!(head_for("grep"), None, "non-command tools record no head");

        // Nothing beyond the first token — arguments never reach the ledger.
        let dump: Vec<String> = conn
            .prepare("SELECT coalesce(command_head, '') || ' ' || coalesce(error_code, '') || ' ' || coalesce(category, '') FROM tool_calls")
            .expect("prepare")
            .query_map([], |r| r.get::<_, String>(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("collect");
        for row in &dump {
            assert!(
                !row.contains("secret-token") && !row.contains("needle"),
                "tool arguments must never be persisted: {row}"
            );
        }
    }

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
        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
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
        assert_eq!(
            registry.tool_sources.read().unwrap().get("shared").unwrap(),
            "alpha"
        );

        // 幂等：再次移除返回 0
        assert_eq!(registry.remove_external_tools_for("beta"), 0);
    }
}
