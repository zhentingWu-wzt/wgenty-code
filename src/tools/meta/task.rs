//! Task Tool — subagent spawning for complex, multi-step tasks.
//!
//! The `task` tool allows the parent agent to delegate work to an isolated
//! subagent with its own message context, filtered tool set, and a complete
//! agent loop. Explore/plan are leaf types (no spawn tools). General-purpose
//! may attempt nested `task` calls; depth is enforced by the coordinator, and
//! blocked deeper spawns self-execute in the non-root parent (structural
//! fallback) so the delegated work is not dropped.
//!
//! Available subagent types:
//! - `general-purpose` (default) — general tool-use tasks
//! - `explore`                   — codebase search and analysis
//! - `plan`                      — architecture planning and breakdown

use crate::agent::{AgentCoordinator, ChildTerminal, CoordinatorError, SpawnChildRequest};
use crate::api::ApiClient;
use crate::config::{RootPermissionMode, Settings};
use crate::permissions::policy::ToolPermissionPolicy;
use crate::permissions::{PermissionModeEntry, PermissionModeStore};
use crate::progress::{ErrorType, ProgressCallback, SubagentProgress, SubagentStatus};
use crate::runtime::guardian::Guardian;
use crate::teams::guarding_tool_port::SubagentPermissionContext;
use crate::teams::permission_bridge::PermissionBridge;
use crate::teams::subagent_loop::{run_subagent_loop_with_permissions, SubagentError};
use crate::teams::subagent_mailbox::SubagentResultMailbox;
use crate::tools::context::ToolContext;
use crate::tools::{Tool, ToolError, ToolOutput};
use crate::transcript::TranscriptStatus;
use async_trait::async_trait;
use futures::FutureExt;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;

/// Working directory for a subagent loop: the dedicated worktree when
/// isolation created one, otherwise the parent invocation's workdir. Passing
/// `None` here makes every subagent tool call record a NULL project path.
fn subagent_workdir(
    worktree: Option<&crate::teams::WorktreeIsolation>,
    fallback: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    worktree
        .map(|wt| wt.path.clone())
        .or_else(|| fallback.map(std::path::Path::to_path_buf))
}

mod heuristic;
pub(crate) mod routing;
pub(crate) mod transcript;

use self::transcript::{new_transcript_id, save_minimal_transcript};

/// Convert a live `SubagentEvent` (progress timeline) into the persisted
/// `SubagentEventRecord` (transcript) shape.
fn convert_event(e: &crate::progress::SubagentEvent) -> crate::transcript::SubagentEventRecord {
    use crate::progress::SubagentEventType;
    let (event_type, tool_name, data) = match &e.event_type {
        SubagentEventType::Thought { text } => ("thought".to_string(), None, text.clone()),
        SubagentEventType::Action {
            tool_name,
            params_summary,
        } => (
            "action".to_string(),
            Some(tool_name.clone()),
            params_summary.clone(),
        ),
        SubagentEventType::ToolResult {
            tool_name,
            success,
            summary,
        } => (
            "tool_result".to_string(),
            Some(tool_name.clone()),
            format!("success={success} {summary}"),
        ),
        SubagentEventType::Error { message, .. } => ("error".to_string(), None, message.clone()),
        SubagentEventType::Completion { status, summary } => (
            "completion".to_string(),
            None,
            format!("{status} {}", summary.as_deref().unwrap_or("")),
        ),
        SubagentEventType::Permission { kind, detail } => {
            ("permission".to_string(), None, format!("{kind}: {detail}"))
        }
    };
    crate::transcript::SubagentEventRecord {
        round: 0,
        event_type,
        tool_name,
        tool_params: None,
        data,
        elapsed_ms: e.elapsed_ms,
        token_count: None,
    }
}

#[cfg(test)]
mod tests;

use transcript::build_transcript;

pub(crate) type SessionSettingsResolver =
    Arc<dyn Fn(&str) -> anyhow::Result<Settings> + Send + Sync>;
pub(crate) type SessionPermissionResolver =
    Arc<dyn Fn(&str) -> crate::permissions::PermissionModeEntry + Send + Sync>;

pub struct TaskTool {
    /// Shared hot-reloadable settings. Read a fresh clone per subagent spawn
    /// via [`Self::settings()`] so `/model` switches and file-watcher reloads
    /// take effect without a daemon restart.
    settings_handle: crate::config::watcher::SettingsHandle,
    session_settings_resolver: Option<SessionSettingsResolver>,
    tool_registry: std::sync::Weak<crate::tools::ToolRegistry>,
    /// Exclusive owner of agent spawning, concurrency, and lifecycle. The
    /// `task` tool delegates all child creation and completion to it; it never
    /// derives identity from model-supplied JSON.
    coordinator: Arc<AgentCoordinator>,
    /// Mailbox for offloading large subagent results to disk.
    mailbox: SubagentResultMailbox,
    /// Shared store for subagent progress updates (session_id → node_id → progress).
    progress_store: Arc<RwLock<HashMap<String, HashMap<String, SubagentProgress>>>>,
    /// Optional transcript store for persisting subagent execution transcripts to SQLite.
    transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    /// Optional shared approval bridge for subagent policy Ask.
    permission_bridge: Option<Arc<PermissionBridge>>,
    /// Optional shared session rules with the root ToolExecutor.
    session_rules: Option<Arc<RwLock<HashSet<String>>>>,
    /// Shared Propose approval cache (root + subagents, change
    /// `unattended-permission-profile` design D6). When absent (tests /
    /// headless construction) each subagent snapshot gets a private empty
    /// cache, matching pre-wiring behavior (the Propose gate only fires for
    /// Propose-mode subagents anyway).
    propose_cache: Option<Arc<crate::permissions::ProposeApprovalCache>>,
    /// Shared root agent permission mode (Yolo/AcceptEdits/Normal).
    /// Subagents snapshot the current value at spawn time. Uses std::sync so
    /// `build_permission_context` can read it without an async context.
    root_mode: Arc<std::sync::RwLock<RootPermissionMode>>,
    /// Sandbox effective mode (includes Plan). Snapshotted into
    /// SubagentPermissionContext at spawn.
    effective_mode: Arc<std::sync::RwLock<crate::sandbox::EffectiveMode>>,
    /// Daemon-only binding for the code-selected RootCause route. The handle
    /// remains empty for normal registry/test construction.
    root_cause_runtime: crate::exec_session::RootCauseRuntimeHandle,
    /// Per-project permission modes (root + effective). Each subagent
    /// snapshots the entry for its invocation's workdir at spawn time.
    permission_modes: PermissionModeStore,
    /// Session-scoped permission resolver (session override > project store >
    /// default), wired by the daemon to `DaemonState::effective_permission`.
    /// When absent (tests / headless construction), subagents snapshot the
    /// per-project store entry as before.
    session_permission_resolver: Option<SessionPermissionResolver>,
    /// daemon 注入的 subagent background 结果来源（`None` = 未注入，退回仅 mailbox）。
    agent_background_results: Option<Arc<dyn crate::teams::AgentBackgroundResults>>,
}

impl TaskTool {
    pub fn new(
        settings_handle: crate::config::watcher::SettingsHandle,
        tool_registry: std::sync::Weak<crate::tools::ToolRegistry>,
        coordinator: Arc<AgentCoordinator>,
        progress_store: Arc<RwLock<HashMap<String, HashMap<String, SubagentProgress>>>>,
        transcript_store: Option<Arc<crate::transcript::SubagentTranscriptStore>>,
    ) -> Self {
        Self {
            settings_handle,
            session_settings_resolver: None,
            tool_registry,
            coordinator,
            progress_store,
            mailbox: SubagentResultMailbox::default_location(),
            transcript_store,
            permission_bridge: None,
            session_rules: None,
            propose_cache: None,
            root_mode: Arc::new(std::sync::RwLock::new(RootPermissionMode::Normal)),
            effective_mode: Arc::new(std::sync::RwLock::new(
                crate::sandbox::EffectiveMode::Normal,
            )),
            root_cause_runtime: crate::exec_session::root_cause_runtime_handle(),
            permission_modes: PermissionModeStore::new(),
            session_permission_resolver: None,
            agent_background_results: None,
        }
    }

    /// Snapshot the live settings. Read from the shared handle so subagent
    /// model routing picks up `/model` switches and config-file reloads.
    fn settings(&self) -> Settings {
        self.settings_handle
            .read()
            .expect("lock poisoned: settings")
            .clone()
    }

    fn settings_for_session(&self, session_id: &str) -> anyhow::Result<Settings> {
        self.session_settings_resolver
            .as_ref()
            .map(|resolver| resolver(session_id))
            .unwrap_or_else(|| Ok(self.settings()))
    }

    pub fn with_session_settings_resolver(mut self, resolver: SessionSettingsResolver) -> Self {
        self.session_settings_resolver = Some(resolver);
        self
    }

    pub fn with_permission_bridge(mut self, bridge: Arc<PermissionBridge>) -> Self {
        self.permission_bridge = Some(bridge);
        self
    }

    pub fn with_session_rules(mut self, rules: Arc<RwLock<HashSet<String>>>) -> Self {
        self.session_rules = Some(rules);
        self
    }

    /// Share the daemon's Propose approval cache with spawned subagents, so a
    /// root-approved identical call is not re-asked when a subagent of the
    /// same daemon makes it (design D6). The subagent snapshot falls back to a
    /// private empty cache when unset.
    pub fn with_propose_cache(
        mut self,
        cache: Arc<crate::permissions::ProposeApprovalCache>,
    ) -> Self {
        self.propose_cache = Some(cache);
        self
    }

    /// Share the daemon's per-project permission mode store. Each subagent
    /// looks up the entry for its invocation's workdir at spawn time, so
    /// different projects can run under different modes (Normal/Yolo/...).
    pub fn with_permission_modes(mut self, modes: PermissionModeStore) -> Self {
        self.permission_modes = modes;
        self
    }

    /// Bind the session-scoped permission resolver (session override >
    /// project store > default). The daemon wires this to
    /// `DaemonState::effective_permission` so a session's permission override
    /// reaches the subagent permission snapshot — without it, a session
    /// overriding to Yolo under an AcceptEdits project would still spawn
    /// subagents under the project mode (and vice versa).
    pub fn with_session_permission_resolver(
        mut self,
        resolver: Arc<dyn Fn(&str) -> crate::permissions::PermissionModeEntry + Send + Sync>,
    ) -> Self {
        self.session_permission_resolver = Some(resolver);
        self
    }

    /// Share the daemon's root permission mode lock (Yolo/AcceptEdits/Normal).
    pub fn with_root_mode(mut self, mode: Arc<std::sync::RwLock<RootPermissionMode>>) -> Self {
        self.root_mode = mode;
        self
    }

    /// Share the daemon's effective mode lock (includes Plan).
    pub fn with_effective_mode(
        mut self,
        mode: Arc<std::sync::RwLock<crate::sandbox::EffectiveMode>>,
    ) -> Self {
        self.effective_mode = mode;
        self
    }

    /// Shares the daemon's late-bound static RootCause route runtime.
    pub fn with_root_cause_runtime(
        mut self,
        runtime: crate::exec_session::RootCauseRuntimeHandle,
    ) -> Self {
        self.root_cause_runtime = runtime;
        self
    }

    /// 注入 daemon 的 subagent background 结果来源（agent 分区认领 + 退出清理）。
    pub fn with_agent_background_results(
        mut self,
        source: Arc<dyn crate::teams::AgentBackgroundResults>,
    ) -> Self {
        self.agent_background_results = Some(source);
        self
    }

    /// Update the root permission mode at runtime.
    pub fn set_root_mode(&self, mode: RootPermissionMode) {
        *self.root_mode.write().unwrap() = mode;
    }

    /// Resolve the permission entry for a subagent spawn: the session chain
    /// (session override > project store > default) when a resolver is bound,
    /// otherwise the per-project entry for `workdir` (falling back to
    /// `Normal`), preserving pre-daemon-wiring behavior.
    fn permission_entry_for_session(
        &self,
        session_id: &str,
        workdir: Option<&std::path::Path>,
    ) -> PermissionModeEntry {
        match self.session_permission_resolver.as_ref() {
            Some(resolve) => resolve(session_id),
            None => match workdir {
                Some(wd) => self.permission_modes.get(wd),
                None => PermissionModeEntry::default(),
            },
        }
    }

    /// Build the subagent permission context from the caller's settings
    /// snapshot (`settings` is the same session-resolved snapshot used to
    /// build the child's execution client, so one spawn can never mix two
    /// different settings reads) and the session-scoped permission entry.
    fn build_permission_context(
        &self,
        agent_id: &str,
        session_id: &str,
        settings: &Settings,
        workdir: Option<&std::path::Path>,
    ) -> SubagentPermissionContext {
        let workspace = settings.storage.working_dir.clone();
        let limits = &settings.agent.subagent;
        let entry = self.permission_entry_for_session(session_id, workdir);
        // `agent.subagent.permission_mode` (spec: Optional mode override):
        // a concrete value replaces the root session's mode for this subagent
        // in both directions (root Propose + explicit Normal, root Normal +
        // explicit Propose). `None` → follow the root session (design: mode follow).
        let (root_mode, effective_mode) = crate::teams::resolve_subagent_mode_override(
            limits.permission_mode.as_deref(),
            entry.root_mode,
            entry.effective_mode,
        );
        SubagentPermissionContext {
            policy: ToolPermissionPolicy::new(workspace),
            session_rules: self
                .session_rules
                .clone()
                .unwrap_or_else(|| Arc::new(RwLock::new(HashSet::new()))),
            bridge: self.permission_bridge.clone(),
            ask_strategy: limits.ask_strategy,
            approval_timeout_secs: limits.approval_timeout_secs,
            timeout_decision: limits.timeout_decision,
            // Honour the user's integrations.guardian settings; the previous
            // Guardian::default() silently ignored them for subagents.
            guardian: Guardian::new(crate::runtime::guardian::GuardianConfig::from(
                &settings.integrations.guardian,
            )),
            agent_id: agent_id.to_string(),
            root_session_id: session_id.to_string(),
            session_root: workdir
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| settings.storage.working_dir.clone()),
            root_mode,
            effective_mode,
            denial_log: Arc::new(Mutex::new(Vec::new())),
            event_log: Arc::new(Mutex::new(Vec::new())),
            propose_cache: self
                .propose_cache
                .clone()
                .unwrap_or_else(|| Arc::new(crate::permissions::ProposeApprovalCache::new())),
        }
    }

    /// Create a ProgressCallback that writes to the shared progress store.
    fn make_progress_callback(
        store: Arc<RwLock<HashMap<String, HashMap<String, SubagentProgress>>>>,
        session_id: String,
        node_id: String,
        parent_id: Option<String>,
        label: String,
    ) -> ProgressCallback {
        Arc::new(move |mut progress: SubagentProgress| {
            progress.node_id = node_id.clone();
            progress.parent_id = parent_id.clone();
            progress.label = label.clone();
            let store = store.clone();
            let node_id = node_id.clone();
            let sid = session_id.clone();
            tokio::spawn(async move {
                let mut store = store.write().await;
                let session = store.entry(sid).or_default();
                // Callback writes are spawned tasks that may land out of order:
                // never let a non-terminal snapshot overwrite a terminal one.
                let regress = session
                    .get(&node_id)
                    .map(|existing| existing.status.is_terminal() && !progress.status.is_terminal())
                    .unwrap_or(false);
                if !regress {
                    session.insert(node_id, progress);
                }
            });
        })
    }

    pub(crate) fn make_progress_patcher(
        store: Arc<RwLock<HashMap<String, HashMap<String, SubagentProgress>>>>,
        session_id: String,
        node_id: String,
    ) -> crate::progress::ProgressPatcher {
        Arc::new(move |_child_id, info| {
            let store = store.clone();
            let session_id = session_id.clone();
            let node_id = node_id.clone();
            let info = info.clone();
            tokio::spawn(async move {
                let mut store = store.write().await;
                if let Some(progress) = store
                    .get_mut(&session_id)
                    .and_then(|session| session.get_mut(&node_id))
                {
                    progress.model_routing = Some(info);
                }
            });
        })
    }

    /// Interception point 1: synchronous fallback execution inside TaskTool.
    ///
    /// Called when `reserve_child_in_group` fails with a structural
    /// `CoordinatorError` (`DepthLimitReached` / `ConcurrencyClosed` / `TaskGroup`).
    /// Runs `full_prompt` using the parent agent's api client and tool registry,
    /// returning the result as a `ToolOutput`. The parent agent model is unaware
    /// that a fallback occurred.
    ///
    /// Guards:
    /// - `!is_root_caller(context.agent)` (root must not self-execute; Comet isolation)
    /// - `!fallback_already_used` (single-shot, non-recursive constraint)
    ///
    /// The fallback loop is intentionally a leaf execution: spawn tools
    /// (`task` / `delegate`) are stripped so the synthetic ghost agent cannot
    /// re-enter nested dispatch (it is not registered in coordinator scopes).
    ///
    /// On fallback execution failure: returns `ToolError` (degrades to root model,
    /// no recursion). Structural failures do not swap the model.
    async fn execute_fallback_sync(
        &self,
        context: &ToolContext<'_>,
        description: &str,
        full_prompt: &str,
        system_prompt: &str,
        fallback_key: &str,
        node_type: &crate::org_graph::NodeType,
    ) -> Result<ToolOutput, ToolError> {
        use crate::agent::fallback::{prepare_structural_fallback, FallbackBlocked, FallbackKind};

        tracing::info!(
            fallback = "interception1",
            kind = ?FallbackKind::Structural,
            description = %description,
            "Subagent dispatch fallback: synchronous execution in TaskTool"
        );

        // Shared guard + ghost-context preparation (root-caller rejection +
        // single-shot constraint), marked used BEFORE execution to prevent
        // re-entry. See `agent::fallback::prepare_structural_fallback`.
        let prepared =
            match prepare_structural_fallback(&self.coordinator, context.agent, fallback_key).await
            {
                Ok(p) => p,
                Err(FallbackBlocked::RootCaller) => {
                    return Err(ToolError {
                        message: "fallback unavailable: root caller cannot self-execute"
                            .to_string(),
                        code: Some("fallback_root_blocked".to_string()),
                        exit_code: None,
                    });
                }
                Err(FallbackBlocked::AlreadyUsed) => {
                    return Err(ToolError {
                        message: "fallback already used for this child".to_string(),
                        code: Some("fallback_already_used".to_string()),
                        exit_code: None,
                    });
                }
            };

        // Structural failure does not swap the model: reuse parent's settings.
        let settings = self
            .settings_for_session(context.agent.session_id.as_str())
            .map_err(|error| ToolError {
                message: error.to_string(),
                code: Some("session_model_unavailable".to_string()),
                exit_code: None,
            })?;
        let tool_registry = self.tool_registry.upgrade().ok_or_else(|| ToolError {
            message: "tool registry unavailable for fallback".to_string(),
            code: Some("fallback_no_registry".to_string()),
            exit_code: None,
        })?;

        // Ghost leaf context (`parent_id = None`) so SubagentSynthesis treats
        // this loop as a root-like leaf and skips collect_children_for_synthesis.
        // The ghost is not registered in coordinator scopes; a non-root
        // parent_id would make synthesis call active_owner_status -> NotVisible
        // and abort the work.
        let child_context = prepared.ghost;
        let child_agent_id_str = prepared.agent_id;
        let mut fallback_usage_ctx =
            crate::usage::UsageContext::main(context.agent.session_id.as_str());
        if let Some(workdir) = context.workdir {
            fallback_usage_ctx =
                fallback_usage_ctx.with_project_path(workdir.to_string_lossy().to_string());
        }
        let fallback_usage_ctx = fallback_usage_ctx
            .for_subagent(Some(child_context.agent_id.as_str()), Some("subagent"));
        let api_client = ApiClient::new(settings.clone()).with_usage_context(fallback_usage_ctx);

        // Leaf tool set only: stripping spawn tools forces the fallback to
        // complete the delegated work itself (depth-limit takeover).
        let allowed_tools: Vec<String> = tool_registry
            .list()
            .iter()
            .map(|t| t.name().to_string())
            .filter(|name| name != "task" && name != "delegate")
            .collect();
        let timeout_secs = settings.agent.subagent.timeout_secs;
        // Structural fallback must keep the ORIGINAL session root so the
        // Propose cache scope does not drift (verify CRITICAL 2).
        let workdir: Option<std::path::PathBuf> = Some(
            context
                .workdir
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| settings.storage.working_dir.clone()),
        );
        let permission = self.build_permission_context(
            &child_agent_id_str,
            context.agent.session_id.as_str(),
            &settings,
            workdir.as_deref(),
        );

        let started_at = chrono::Utc::now().timestamp_millis();
        let result = run_subagent_loop_with_permissions(
            &api_client,
            tool_registry.clone(),
            &child_context,
            self.coordinator.clone(),
            system_prompt,
            full_prompt,
            &allowed_tools,
            settings.subagent_effective_max_rounds(),
            timeout_secs,
            None,
            None,
            workdir,
            permission,
            Arc::new(settings.clone()),
            self.transcript_store.clone(),
            context.origin_turn_id.map(|s| s.to_string()),
            self.agent_background_results.clone(),
            None, // model_routing
            None, // progress_patcher
        )
        .await;

        // Best-effort transcript save for the fallback path (the main path
        // saves via the progress-store observer; fallback has no observer).
        if let Some(ref store) = self.transcript_store {
            let retention = if settings.storage.transcript.max_age_days > 0 {
                Some(settings.storage.transcript.max_age_days)
            } else {
                None
            };
            save_minimal_transcript(
                store,
                &new_transcript_id(),
                context.agent.session_id.as_str(),
                description,
                Some(system_prompt.to_string()),
                full_prompt.to_string(),
                started_at,
                settings.subagent_effective_max_rounds(),
                &result,
                settings.agent.subagent.trace.context_char_limit,
                retention,
                context.workdir.map(|p| p.to_string_lossy().to_string()),
                Some(node_type.clone()),
            );
        }

        match result {
            Ok(output) => {
                tracing::info!(
                    fallback = "interception1",
                    result = "success",
                    "Subagent dispatch fallback succeeded"
                );
                Ok(ToolOutput::text(output))
            }
            Err(e) => {
                tracing::warn!(
                    fallback = "interception1",
                    result = "failure",
                    error = %e.full_message(),
                    "Subagent dispatch fallback failed; degrading to root model"
                );
                Err(ToolError {
                    message: format!(
                        "Fallback execution failed: {}. Original dispatch error preserved.",
                        e.full_message()
                    ),
                    code: Some("fallback_execution_failed".to_string()),
                    exit_code: None,
                })
            }
        }
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn description(&self) -> &str {
        "Launch a subagent to handle complex, multi-step tasks. \
         Available types: general-purpose (default), explore (codebase search), \
         plan (architecture), root-cause (read-only diagnosis). Subagents have isolated context and filtered tools. \
         Explore/plan never spawn further agents. General-purpose may call task \
         again; if depth limit blocks the nested spawn, the system self-executes \
         that delegated prompt in the calling subagent (structural fallback) so \
         the work is not dropped. \
         Use for: tasks requiring reasoning across multiple files, architecture \
         analysis, refactoring planning, debugging complex bugs, or research \
         that needs an LLM loop. \
         AVOID for: purely deterministic tasks (pattern search, statistics, \
         counting occurrences, finding simple text patterns) — use grep/glob \
         directly in parallel instead. \
         AVOID for: reading a single known file — use file_read directly. \
         AVOID for: running a single known command — use run_shell_command directly. \
         Results are delivered automatically as a new turn on completion — do not poll, sleep-wait, or read task result files."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "subagent_type": {
                    "type": "string",
                    "description": "Type of subagent: general-purpose, explore, plan, or root-cause",
                    "enum": ["general-purpose", "explore", "plan", "root-cause"]
                },
                "description": {
                    "type": "string",
                    "description": "Short (3-5 word) description of the task"
                },
                "model_tier": {
                    "type": "string",
                    "enum": ["light", "medium", "heavy"],
                    "description": "Model tier for this subagent: 'light' (fast/cheap, for mechanical work with a clear spec), 'medium' (balanced), 'heavy' (strong reasoning, for design judgment). Omit to let auto-routing decide (type default, then prompt scoring, then the session's current model)."
                },
                "use_small_model": {
                    "type": "boolean",
                    "description": "DEPRECATED — use model_tier instead. true is equivalent to model_tier: \"light\". false no longer upgrades to a heavy model; it means \"not specified\"."
                },
                "token_budget": {
                    "type": "integer",
                    "description": "Optional token budget in thousands (e.g., 10 = 10k tokens). 0 = use the configured default (from settings.agent.token_budget.subagent_default_k). Omit the parameter for unlimited. Default: 0"
                },
                "max_rounds_override": {
                    "type": "integer",
                    "description": "This-call-only override for the subagent's max_rounds (e.g., 300/500/1000 when retrying a run that hit the round limit). Applies only to this spawn; settings.json is never modified."
                },
                "timeout_secs_override": {
                    "type": "integer",
                    "description": "This-call-only override for the subagent's timeout in seconds (e.g., raising it when retrying a timed-out run). Applies only to this spawn; settings.json is never modified."
                },
                "prompt": {
                    "type": "string",
                    "description": "The detailed task for the subagent to perform"
                },
                "isolation": {
                    "type": "string",
                    "enum": ["shared", "worktree"],
                    "description": "Working directory isolation: 'shared' (default, main checkout) or 'worktree' (dedicated git worktree on a new branch). Worktree isolation forces serial execution; the subagent is told to operate within the worktree path using absolute paths."
                },
                "comet_context": {
                    "type": "object",
                    "description": "Optional Comet workflow context for implementer subagents",
                    "properties": {
                        "change": {
                            "type": "string",
                            "description": "The name of the Comet change being worked on"
                        },
                        "task_index": {
                            "type": "integer",
                            "description": "The task index within the change (1-based)"
                        }
                    }
                }
            },
            "required": ["description", "prompt"]
        })
    }

    /// Direct (context-free) execution is rejected: `task` is identity-sensitive
    /// and requires a trusted [`ToolContext`]. This defensive path returns an
    /// error so no caller can spawn a child without the coordinator-derived
    /// agent context.
    async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError {
            message: "task requires trusted agent context".to_string(),
            code: Some("missing_agent_context".to_string()),
            exit_code: None,
        })
    }

    /// Contextual execution: derive child identity, parentage, and depth from
    /// the trusted `context.agent`, ignoring all model-supplied `_`-prefixed
    /// fields. Child creation and completion go through the `AgentCoordinator`.
    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let _subagent_type = input["subagent_type"].as_str().unwrap_or("general-purpose");
        // Map the model-supplied type string to a trusted NodeType and resolve
        // its NodeContract. The contract is the single source of truth for the
        // system prompt, allowed tools, and budget; the coordinator enforces the
        // same contract (two-layer split). The model JSON never reaches
        // SpawnChildRequest directly — it flows through parse_node_type.
        let node_type = parse_node_type(_subagent_type);
        let contract = self
            .coordinator
            .node_contract(&node_type)
            .ok_or_else(|| ToolError {
                message: format!("no NodeContract registered for {:?} node type", node_type),
                code: Some("unknown_node_type".to_string()),
                exit_code: None,
            })?;
        let description = input["description"].as_str().unwrap_or("Subagent task");
        let prompt = input["prompt"].as_str().unwrap_or("");
        // Fail fast on invalid model_tier BEFORE reserving a child slot: a `?` after reservation would leak the permit and leave a Pending agent record.
        let tier_request = parse_tier_request(&input)?;
        // `background` is a legacy mode switch that is now ignored: every
        // `task` call spawns asynchronously. Track whether the model supplied
        // it so the acknowledgement can report it as ignored rather than
        // silently dropping a field the model thinks it controls.
        let background_supplied = input.get("background").is_some();
        let settings = self
            .settings_for_session(context.agent.session_id.as_str())
            .map_err(|error| ToolError {
                message: error.to_string(),
                code: Some("session_model_unavailable".to_string()),
                exit_code: None,
            })?;

        // Token budget: 4-level fallback per spec §3.3a.
        // 1. explicit input.token_budget (caller-explicit; 0 = unlimited stays None)
        // 2. agent.subagent.token_budget_k (subagent override)
        // 3. agent.token_budget.subagent_default_k (when > 0)
        // 4. agent.token_budget.main_k (when > 0; 0 = unlimited)
        let token_budget: Option<u64> = input
            .get("token_budget")
            .and_then(|v| v.as_u64())
            .filter(|&v| v != 0)
            .or_else(|| settings.agent.subagent.token_budget_k.map(|v| v as u64))
            .or_else(|| {
                let d = settings.agent.token_budget.subagent_default_k;
                if d > 0 {
                    Some(d as u64)
                } else {
                    None
                }
            })
            .or_else(|| {
                let m = settings.agent.token_budget.main_k;
                if m > 0 {
                    Some(m as u64)
                } else {
                    None
                }
            });

        // Extract optional Comet workflow context and build implementer prefix.
        let comet_prefix: Option<String> = input.get("comet_context").and_then(|cc| {
            let change = cc.get("change").and_then(|v| v.as_str())?;
            let task_index = cc.get("task_index").and_then(|v| v.as_i64())?;
            Some(format!(
                "You are a Comet implementer subagent working on change '{}', task #{}. Follow test-driven-development: write tests first, ensure they fail, then implement the minimum code to pass. Report your results back to the coordinator.\n\n",
                change, task_index
            ))
        });

        // Trusted session identity: derived from the execution context, never
        // from model-supplied JSON. `_session_id` in input is ignored.
        // s12 worktree isolation: optional dedicated checkout for this subagent.
        let isolation = input["isolation"].as_str().unwrap_or("shared");
        let worktree_guard: Option<crate::teams::WorktreeIsolation> = if isolation == "worktree" {
            let repo_root =
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            match crate::teams::WorktreeIsolation::create(
                &repo_root,
                context.agent.agent_id.as_str(),
                None,
            ) {
                Ok(wt) => {
                    tracing::info!(
                        worktree = %wt.path.display(),
                        branch = %wt.branch,
                        "task: created worktree isolation"
                    );
                    Some(wt)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "task: worktree creation failed; falling back to shared");
                    None
                }
            }
        } else {
            None
        };
        let session_id = context.agent.session_id.as_str().to_string();

        tracing::info!(
            subagent_type = _subagent_type,
            description = description,
            prompt_len = prompt.len(),
            session_id = %session_id,
            background_supplied = background_supplied,
            "TaskTool: executing subagent"
        );

        // Upgrade the Weak reference to the tool registry.
        let tool_registry = self.tool_registry.upgrade().ok_or_else(|| ToolError {
            message: "Tool registry is no longer available".to_string(),
            code: Some("registry_dropped".to_string()),
            exit_code: None,
        })?;

        // Filter tools for the *spawned child* (not the caller). Depth comes
        // from the trusted execution context, never model input.
        //
        // `explore` and `plan` subagents never spawn children: recursive
        // `task`/`delegate` calls make a root task-group's ready condition
        // depend on every transitively-spawned descendant terminating, so one
        // slow/stuck grandchild blocks the parent's delivery indefinitely.
        // Explore is a leaf search agent and plan is a leaf analysis agent --
        // give them only leaf tools.
        //
        // `general-purpose` keeps spawn tools even at `max_depth`. The
        // coordinator hard-rejects deeper reserves with `DepthLimitReached`,
        // and interception-point 1 then self-executes the delegated prompt in
        // the non-root parent (depth-limit takeover). Soft-stripping `task` at
        // the limit would make that fallback path unreachable.
        let allowed_tools: Vec<String> = filter_allowed_tools(
            tool_registry.list().iter().map(|t| t.name().to_string()),
            contract,
        );

        // System prompt comes from the NodeContract (migrated from the old
        // hardcoded match arms; the contract holds the identical strings).
        let base_system_prompt: &str = contract.system_prompt.as_str();
        let system_prompt = if let Some(ref prefix) = comet_prefix {
            format!("{}{}", prefix, base_system_prompt)
        } else {
            base_system_prompt.to_string()
        };

        // Build the full user prompt with context.
        // If isolated, tell the subagent where to work (absolute paths).
        let worktree_note = worktree_guard.as_ref().map(|wt| {
            format!(
                "\n\n<worktree-isolation>\nYou are running in an isolated git worktree at: {}\nAll file operations MUST use absolute paths within this directory. Do not touch the main checkout. When done, summarize changes; the parent will merge or discard.\n</worktree-isolation>\n",
                wt.path.display()
            )
        }).unwrap_or_default();
        let full_prompt = format!(
            "## Task Description\n{}\n\n## Task Details\n{}{}",
            description, prompt, worktree_note
        );

        // ── Guard: concurrency limit — queue until slot opens ───────────
        let _ = settings.agent.subagent.max_concurrent; // retained for acknowledgement metadata
                                                        // ── Unified asynchronous path ───────────────────────────────────
                                                        // `task` always spawns a coordinator-owned child and returns a
                                                        // structured acknowledgement immediately. The legacy sync/background
                                                        // split is retired: a parent observes child results through the
                                                        // coordinator (non-root parents get a synthesis round; the persistent
                                                        // root consumes ready groups via the daemon delivery API).
        let is_root_call = context.agent.parent_id.is_none();
        let group_id = if is_root_call {
            let turn_id = context.origin_turn_id.ok_or_else(|| ToolError {
                message: "root task invocation is missing its trusted turn id".to_string(),
                code: Some("missing_turn_context".to_string()),
                exit_code: None,
            })?;
            self.coordinator
                .current_or_create_root_group(context.agent, turn_id)
                .await
                .map_err(map_coordinator_error)?
        } else {
            self.coordinator
                .current_or_create_parent_group(context.agent)
                .await
                .map_err(map_coordinator_error)?
        };

        // Resolve the model for this subagent (see `routing::decide`):
        //   explicit model_tier → type default → judgment score (+ classifier)
        //   → session's current model. `Fallback` never calls endpoint_for_tier.
        // `tier_request` was already parsed above, before the reservation.
        let models = &settings.models;
        let routing_cfg = &models.routing;
        let has_light = models.has_tier(crate::config::models::ModelTier::Light);
        let has_heavy = models.has_tier(crate::config::models::ModelTier::Heavy);

        let choice = routing::decide(
            &routing::DecideInput {
                request: tier_request,
                prompt: &full_prompt,
                subagent_type: _subagent_type,
            },
            routing_cfg,
            |t| models.has_tier(t),
        );

        let (tier, source, fallback_reason, score): (
            Option<crate::config::models::ModelTier>,
            routing::RouteSource,
            Option<routing::FallbackReason>,
            Option<f64>,
        ) = match &choice {
            routing::ModelChoice::NeedsLlm { score, fallback } if routing_cfg.llm_fallback => {
                // Borderline + LLM fallback enabled: ask the small model for a
                // sharper score. Indeterminate or failed → session model.
                let classifier_client = ApiClient::new(settings.small_model_settings())
                    .with_usage_context(
                        crate::usage::UsageContext::main(session_id.clone())
                            .with_purpose(crate::usage::UsagePurpose::Rlm),
                    );
                match crate::tools::meta::rlm::classifier::classify_complexity(
                    &classifier_client,
                    &full_prompt,
                )
                .await
                {
                    Ok(s) if s < routing_cfg.boundary_low && has_light => (
                        Some(crate::config::models::ModelTier::Light),
                        routing::RouteSource::Classified,
                        None,
                        Some(s),
                    ),
                    Ok(s) if s > routing_cfg.boundary_high && has_heavy => (
                        Some(crate::config::models::ModelTier::Heavy),
                        routing::RouteSource::Classified,
                        None,
                        Some(s),
                    ),
                    // Indeterminate (inside the band, or the tier it points at
                    // is unavailable): the borderline reason carries over.
                    Ok(s) => (
                        None,
                        routing::RouteSource::Fallback,
                        Some(*fallback),
                        Some(s),
                    ),
                    Err(e) => {
                        tracing::debug!(
                            target: "routing",
                            error = %e,
                            "LLM complexity classifier failed, falling back to session model"
                        );
                        (
                            None,
                            routing::RouteSource::Fallback,
                            Some(routing::FallbackReason::ClassifierFailed),
                            Some(*score),
                        )
                    }
                }
            }
            other => (
                other.tier(),
                other.source(),
                other.fallback_reason(),
                other.score(),
            ),
        };

        let resolution = tier.map(|tier| models.endpoint_for_tier_affine(tier));
        let tier_endpoint = resolution
            .as_ref()
            .map(|resolution| resolution.endpoint.clone())
            .unwrap_or_else(|| models.main.clone());
        let routing_info = crate::progress::ModelRoutingInfo {
            provider: resolution
                .as_ref()
                .and_then(|resolution| resolution.matched_provider.clone())
                .or_else(|| models.session_provider().map(str::to_string))
                .unwrap_or_else(|| "legacy".to_string()),
            model: tier_endpoint.name.clone(),
            tier,
            route_source: source,
            fallback_reason,
            cross_provider: resolution
                .as_ref()
                .map(|resolution| resolution.cross_provider)
                .unwrap_or(false),
            score,
            returned_to_session: false,
        };
        tracing::debug!(
            target: "routing",
            tier = ?tier,
            source = ?source,
            fallback_reason = ?fallback_reason,
            score = ?score,
            model = %tier_endpoint.name,
            provider = %routing_info.provider,
            cross_provider = %routing_info.cross_provider,
            subagent_type = _subagent_type,
            "subagent model routed"
        );

        // Build a Settings clone with `models.main` set to the chosen tier's
        // endpoint, mirroring how `small_model_settings()` worked but for any
        // tier. This keeps every downstream path (subagent loop, fallback,
        // transcript) reading the correct model from `settings.models.main`.
        let reservation = match self
            .coordinator
            .reserve_child_in_group(
                context.agent,
                SpawnChildRequest::new(description)
                    .with_node_type(node_type.clone())
                    .with_model_routing(routing_info.clone()),
                group_id.clone(),
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // Interception point 1: pre-dispatch structural failure.
                use crate::agent::fallback::fallback_eligible_from_coordinator_error;
                if fallback_eligible_from_coordinator_error(&e).is_some() {
                    let fallback_key = format!("pending:{}", description);
                    return self
                        .execute_fallback_sync(
                            context,
                            description,
                            &full_prompt,
                            &system_prompt,
                            &fallback_key,
                            &node_type,
                        )
                        .await;
                }
                return Err(map_coordinator_error(e));
            }
        };
        let child_context = reservation.context.clone();
        let child_id = child_context.agent_id.clone();

        let mut child_settings = settings.clone();
        child_settings.models.main = tier_endpoint;
        let mut subagent_usage_ctx = crate::usage::UsageContext::main(session_id.clone());
        if let Some(workdir) = context.workdir {
            subagent_usage_ctx =
                subagent_usage_ctx.with_project_path(workdir.to_string_lossy().to_string());
        }
        let subagent_usage_ctx =
            subagent_usage_ctx.for_subagent(Some(child_id.as_str()), Some(_subagent_type));
        let api_client =
            ApiClient::new(child_settings.clone()).with_usage_context(subagent_usage_ctx);

        // ── Unified spawn: progress record + spawned child future ──────
        // Retry overrides: this-call-only adjustments for a failed-run retry
        // (e.g. raise max_rounds after a round-limit failure). They apply to
        // this spawn only and are never written back to settings.json.
        let (max_rounds, timeout_secs) = resolve_spawn_limits(
            &input,
            settings.subagent_effective_max_rounds(),
            settings.agent.subagent.timeout_secs,
        );
        let mailbox_bg = self.mailbox.clone();
        let st_bg = _subagent_type.to_string();
        let desc_full_bg = description.to_string();
        let sid_bg = session_id.clone();
        let desc_bg = description.to_string();
        let sys_prompt_bg = system_prompt.clone();
        let prompt_bg = full_prompt.clone();
        let node_type_bg = node_type.clone();
        let transcript_store_bg = self.transcript_store.clone();
        let retention_days = settings.storage.transcript.max_age_days;
        let started_at_bg = chrono::Utc::now().timestamp_millis();
        let subagent_node_id = child_context.agent_id.as_str().to_string();
        let bg_node_id = subagent_node_id.clone();
        {
            let mut store = self.progress_store.write().await;
            store.entry(session_id.clone()).or_default().insert(
                subagent_node_id.clone(),
                SubagentProgress {
                    node_id: subagent_node_id.clone(),
                    parent_id: None,
                    label: format!("subagent: {}", description),
                    status: SubagentStatus::Pending,
                    round: None,
                    max_rounds: Some(max_rounds),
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
                    model_routing: Some(routing_info.clone()),
                },
            );
        }
        let cb = Self::make_progress_callback(
            self.progress_store.clone(),
            session_id.clone(),
            subagent_node_id.clone(),
            None,
            format!("subagent: {}", description),
        );

        let progress_patcher = Self::make_progress_patcher(
            self.progress_store.clone(),
            session_id.clone(),
            subagent_node_id.clone(),
        );

        let reg = tool_registry.clone();
        let tools = allowed_tools.clone();
        let progress_store_for_transcript = self.progress_store.clone();
        // `settings_bg` mirrors the child's actual model so interception-2
        // fallback reads the correct `failed_model` and `select_fallback_model`
        // does not pick the same model. `child_settings` already has
        // `models.main` set to the routed tier endpoint, so reuse it directly.
        let settings_bg = child_settings.clone();
        let coordinator_bg = self.coordinator.clone();
        // Reuse the spawn's session-resolved settings snapshot (resolved once
        // above) instead of re-reading it here: one spawn must not mix two
        // different settings reads (guardian/subagent limits could otherwise
        // come from a hot-reloaded different file than the child's model).
        let permission_ctx = self.build_permission_context(
            child_context.agent_id.as_str(),
            &session_id,
            &settings,
            context.workdir,
        );
        // Fold subagent file edits into the root turn's checkpoint snapshot.
        let origin_turn_id_bg = context.origin_turn_id.map(|s| s.to_string());
        let workdir_bg = context.workdir.map(|p| p.to_path_buf());

        // The coordinator-owned child context moves into the spawned task so
        // the loop runs as the child agent and cancellation propagates. The
        // spawned future persists its own terminal through the coordinator so
        // root children become deliverable even when no parent joins them.
        let bg_child_context = child_context.clone();
        let worktree_guard_bg = worktree_guard;
        // Fall back to the invocation workdir when no worktree was created so
        // subagent tool calls carry a project path instead of NULL.
        let subagent_workdir_bg =
            subagent_workdir(worktree_guard_bg.as_ref(), workdir_bg.as_deref());
        // Bind the code-owned diagnostic route after the coordinator has
        // reserved a trusted child identity, but *before* spawning its future.
        // A RootCause child can publish immediately on its first poll, so
        // binding after the task acknowledgement is a real TOCTOU bug.
        let root_cause_route_bound =
            if is_root_call && node_type == crate::org_graph::NodeType::RootCause {
                let runtime = self
                    .root_cause_runtime
                    .read()
                    .map_err(|error| ToolError {
                        message: format!("root-cause runtime handle lock: {error}"),
                        code: Some("root_cause_dispatch_failed".into()),
                        exit_code: None,
                    })?
                    .clone();
                if let Some(runtime) = runtime {
                    match runtime.try_bind_root_cause_child(
                        &child_context.session_id,
                        child_id.as_str().to_string(),
                    ) {
                        Ok(bound) => bound,
                        Err(error) => {
                            self.coordinator
                                .finish_child(&child_context, ChildTerminal::Cancelled)
                                .await
                                .map_err(map_coordinator_error)?;
                            return Err(ToolError {
                                message: format!("bind static root-cause child: {error:#}"),
                                code: Some("root_cause_dispatch_failed".into()),
                                exit_code: None,
                            });
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            };
        let root_cause_runtime_bg = if root_cause_route_bound {
            self.root_cause_runtime
                .read()
                .map_err(|error| ToolError {
                    message: format!("root-cause runtime handle lock: {error}"),
                    code: Some("root_cause_dispatch_failed".into()),
                    exit_code: None,
                })?
                .clone()
        } else {
            None
        };
        let root_cause_session_bg = child_context.session_id.clone();
        let root_cause_child_id_bg = child_id.as_str().to_string();
        let agent_background_results_bg = self.agent_background_results.clone();
        let routing_info_bg = routing_info.clone();

        let handle = tokio::spawn(async move {
            let _worktree_guard = worktree_guard_bg;
            // Wrap the subagent loop in `catch_unwind` so a panic inside the
            // loop is converted to a `SubagentError` instead of aborting the
            // spawned future before `finish_child` can run. Without this, a
            // panicking child would leave its task-group slot unfilled forever,
            // causing the parent agent to wait for a delivery that never comes.
            let loop_future = async {
                run_subagent_loop_with_permissions(
                    &api_client,
                    reg.clone(),
                    &bg_child_context,
                    coordinator_bg.clone(),
                    &sys_prompt_bg,
                    &prompt_bg,
                    &tools,
                    max_rounds,
                    timeout_secs,
                    Some(cb),
                    token_budget,
                    subagent_workdir_bg,
                    permission_ctx,
                    Arc::new(settings_bg.clone()),
                    transcript_store_bg.clone(),
                    origin_turn_id_bg,
                    agent_background_results_bg,
                    Some(routing_info_bg.clone()), // model_routing
                    Some(progress_patcher),        // progress_patcher
                )
                .await
            };

            let result = match AssertUnwindSafe(loop_future).catch_unwind().await {
                Ok(r) => r,
                Err(_) => Err(SubagentError {
                    message: "subagent panicked during execution".to_string(),
                    error_type: ErrorType::Unknown,
                    partial_result: None,
                    progress: None,
                }),
            };

            // Ensure the progress store always reflects a terminal status, even
            // if `run_subagent_loop` exited early via `?` (e.g. API timeout or
            // failure on the first round) without calling `emit`. The TUI
            // selector uses `is_terminal()` to decide when to remove a
            // subagent; without this, a non-terminal progress entry would keep
            // the subagent pinned in the selector forever.
            //
            // MERGE (not replace): only update `status` and `elapsed_ms`.
            // Preserve `cumulative_tokens`, `round`, `events`, and
            // `error_details` captured by the real terminal emit. If the real
            // emit's tokio::spawn write hasn't landed yet (race), fill in
            // `error_details` from the SubagentError result so diagnostics are
            // never NULL. This fixes the race where cleanup clobbered good
            // telemetry with zeros/defaults.
            {
                let (status, error_msg) = match &result {
                    Ok(_) => (SubagentStatus::Completed, None),
                    Err(e) => (SubagentStatus::Failed, Some(e.full_message())),
                };
                let now_ms = chrono::Utc::now().timestamp_millis();
                let mut store = progress_store_for_transcript.write().await;
                if let Some(m) = store.get_mut(&sid_bg) {
                    if let Some(p) = m.get_mut(&bg_node_id) {
                        p.status = status;
                        p.elapsed_ms = (now_ms - started_at_bg) as u64;
                        // Only fill error_details if the real emit didn't.
                        if p.error_details.is_none() {
                            if let Some(msg) = &error_msg {
                                p.error_details = Some(crate::progress::ErrorInfo {
                                    error_type: ErrorType::Unknown,
                                    message: msg.clone(),
                                    last_tool: None,
                                    last_params: None,
                                    round: p.round.unwrap_or(0) as u32,
                                    retryable: false,
                                    ..Default::default()
                                });
                            }
                        }
                    }
                }
            }

            let (terminal, content, error_message, summary) = match result {
                Ok(r) => {
                    let summary: String =
                        mailbox_bg.tiered_summary(&st_bg, &desc_full_bg, &sid_bg, &r);
                    (
                        ChildTerminal::Completed {
                            summary: summary.clone(),
                        },
                        r,
                        None,
                        Some(summary),
                    )
                }
                Err(e) => {
                    let msg = e.full_message();
                    let tiered_msg =
                        mailbox_bg.tiered_summary(&st_bg, &desc_full_bg, &sid_bg, &msg);
                    (
                        ChildTerminal::Failed {
                            code: e.code().to_string(),
                            message: tiered_msg,
                            partial_result: e.partial_result.as_ref().map(|p| {
                                mailbox_bg.tiered_summary(&st_bg, &desc_full_bg, &sid_bg, p)
                            }),
                            progress: e.progress.clone(),
                        },
                        format!("Subagent error: {}", msg),
                        Some(msg),
                        None,
                    )
                }
            };

            // Persist the child's terminal state and release its permit
            // through the coordinator. The coordinator (not a background
            // manager) owns the child lifetime. If `finish_child` fails (e.g.,
            // store I/O error), fall back to `force_record_child_result` so the
            // group result is still recorded and the parent agent receives the
            // delivery instead of waiting forever.
            if let Err(error) = coordinator_bg
                .finish_child(&bg_child_context, terminal.clone())
                .await
            {
                tracing::error!(
                    child_id = %bg_child_context.agent_id,
                    error = %error,
                    "failed to persist child terminal state; attempting fallback"
                );
                coordinator_bg
                    .force_record_child_result(&bg_child_context, &terminal)
                    .await;
            }

            // A report clears the route synchronously before the child reaches
            // this terminal path. Any other terminal outcome must fail closed:
            // record Escalate and consume the pending route rather than leaving
            // the root agent blocked forever or letting it edit around it.
            if let Some(runtime) = root_cause_runtime_bg {
                if let Err(error) = runtime.resolve_root_cause_child_terminal(
                    &root_cause_session_bg,
                    &root_cause_child_id_bg,
                ) {
                    tracing::error!(
                        child_id = %root_cause_child_id_bg,
                        error = %error,
                        "failed to resolve static root-cause child terminal"
                    );
                }
            }

            // Offload large results to mailbox before storing transcript.
            let content = mailbox_bg
                .offload_if_large(&st_bg, &desc_full_bg, &sid_bg, &content)
                .to_content();
            let success = !content.starts_with("Subagent error:");

            // ── Save transcript ────────────────────────────────────────
            if let Some(ref store) = transcript_store_bg {
                let retention = if retention_days > 0 {
                    Some(retention_days)
                } else {
                    None
                };
                // Pull real token/event/round telemetry from the last progress
                // callback the subagent loop emitted (defaults to 0/empty if
                // it never reported - e.g. early API failure).
                let (total_tokens, actual_rounds, events, failure_diagnostics) = {
                    let store = progress_store_for_transcript.read().await;
                    store
                        .get(&sid_bg)
                        .and_then(|m| m.get(&bg_node_id))
                        .map(|p| {
                            let events: Vec<crate::transcript::SubagentEventRecord> =
                                p.events.iter().map(convert_event).collect();
                            (
                                p.cumulative_tokens,
                                p.round.unwrap_or(0) as u32,
                                events,
                                p.error_details.clone(),
                            )
                        })
                        .unwrap_or((0, 0, Vec::new(), None))
                };
                let project_path = workdir_bg
                    .as_deref()
                    .map(|p| p.to_string_lossy().to_string());
                let transcript = build_transcript(
                    bg_node_id,
                    &sid_bg,
                    &desc_bg,
                    if success {
                        TranscriptStatus::Completed
                    } else {
                        TranscriptStatus::Failed
                    },
                    Some(sys_prompt_bg),
                    prompt_bg,
                    started_at_bg,
                    max_rounds,
                    total_tokens,
                    actual_rounds,
                    token_budget,
                    error_message,
                    // Persist the terminal summary so cold-start trace replay
                    // (`trace_event_from_header`) can deliver the result text
                    // to reconnecting SSE clients.
                    summary,
                    events,
                    failure_diagnostics,
                    project_path,
                    Some(node_type_bg),
                );
                let _ = store.save(&transcript, retention);
            }

            terminal
        });

        // The coordinator owns the spawned handle so finalization, joining,
        // and cancellation can await or abort it. Registration cannot fail
        // for a freshly reserved child scope.
        if let Err(error) = self.coordinator.register_task(&child_context, handle).await {
            tracing::error!(
                child_id = %child_id,
                error = %error,
                "failed to register child task handle with coordinator"
            );
        }

        // ── Return one structured acknowledgement ───────────────────────
        let mut metadata = HashMap::from([
            ("child_id".to_string(), serde_json::json!(child_id.as_str())),
            (
                "task_group_id".to_string(),
                serde_json::json!(group_id.as_str()),
            ),
            ("status".to_string(), serde_json::json!("running")),
            (
                "subagent_type".to_string(),
                serde_json::json!(_subagent_type),
            ),
            ("description".to_string(), serde_json::json!(description)),
        ]);
        if root_cause_route_bound {
            metadata.insert(
                "root_cause_route_bound".to_string(),
                serde_json::json!(true),
            );
        }
        // Report this-call retry overrides so the acknowledgement reflects the
        // effective limits (the values are never persisted to settings).
        if input.get("max_rounds_override").is_some() {
            metadata.insert(
                "max_rounds_override".to_string(),
                serde_json::json!(max_rounds),
            );
        }
        if input.get("timeout_secs_override").is_some() {
            metadata.insert(
                "timeout_secs_override".to_string(),
                serde_json::json!(timeout_secs),
            );
        }
        // Compatibility: report the legacy `background` switch as ignored when
        // the model supplies it, instead of branching on its value.
        if background_supplied {
            metadata.insert(
                "ignored_arguments".to_string(),
                serde_json::json!(["background"]),
            );
        }
        Ok(ToolOutput {
            output_type: "json".to_string(),
            content: serde_json::json!({
                "child_id": child_id.as_str(),
                "task_group_id": group_id.as_str(),
                "status": "running"
            })
            .to_string(),
            metadata,
        })
    }
}

/// Mutating filesystem tools removed from explore/plan when `explore_readonly`.
const MUTATING_FS_TOOLS: &[&str] = &["file_write", "file_edit", "apply_patch"];

/// Map the model-supplied `subagent_type` string to a trusted [`NodeType`].
///
/// Mirrors the mapping in `cli/args.rs`. Unknown strings fall back to
/// `GeneralPurpose`, matching the pre-change `unwrap_or("general-purpose")`
/// behavior. The model JSON is never injected directly into `SpawnChildRequest`;
/// it always passes through this trusted dispatch-layer mapping.
/// Resolve this-call spawn limits: model-supplied retry overrides win when
/// present and positive; otherwise the session settings apply. Returned in
/// `(max_rounds, timeout_secs)` order. Overrides affect only this spawn —
/// callers never write them back to `settings.json`.
fn resolve_spawn_limits(
    input: &serde_json::Value,
    settings_max_rounds: usize,
    settings_timeout_secs: u64,
) -> (usize, u64) {
    let max_rounds = input
        .get("max_rounds_override")
        .and_then(|v| v.as_u64())
        .filter(|&v| v > 0)
        .map(|v| v as usize)
        .unwrap_or(settings_max_rounds);
    let timeout_secs = input
        .get("timeout_secs_override")
        .and_then(|v| v.as_u64())
        .filter(|&v| v > 0)
        .unwrap_or(settings_timeout_secs);
    (max_rounds, timeout_secs)
}

/// Parse `model_tier` + legacy `use_small_model` into a [`routing::TierRequest`].
///
/// JSON `null` is treated as absent (some providers serialize unset optional
/// fields as `null`). Any other invalid `model_tier` → error listing the valid
/// values (schema enums are not enforced by every provider).
pub(super) fn parse_tier_request(
    input: &serde_json::Value,
) -> Result<routing::TierRequest, ToolError> {
    if let Some(v) = input.get("model_tier").filter(|v| !v.is_null()) {
        let tier = match v.as_str().map(str::trim) {
            Some("light") => Some(crate::config::models::ModelTier::Light),
            Some("medium") => Some(crate::config::models::ModelTier::Medium),
            Some("heavy") => Some(crate::config::models::ModelTier::Heavy),
            _ => None,
        };
        return match tier {
            Some(t) => Ok(routing::TierRequest::Explicit(t)),
            None => Err(ToolError::coded(
                format!("invalid model_tier {v}; expected one of: light, medium, heavy"),
                "invalid_param",
            )),
        };
    }
    let legacy = input.get("use_small_model").and_then(|v| v.as_bool());
    Ok(routing::TierRequest::from_fields(None, legacy))
}

fn parse_node_type(s: &str) -> crate::org_graph::NodeType {
    use crate::org_graph::NodeType;
    match s {
        "explore" => NodeType::Explore,
        "plan" => NodeType::Plan,
        "general-purpose" | "general" => NodeType::GeneralPurpose,
        "verify" | "verification" => NodeType::Verification,
        "root-cause" | "root_cause" => NodeType::RootCause,
        "guide" | "wgenty-code-guide" => NodeType::WgentyCodeGuide,
        _ => NodeType::GeneralPurpose,
    }
}

/// Filter the registry tool list for a node contract.
///
/// Three dimensions, all read from the same [`NodeContract`] the coordinator
/// enforces (the two-layer split from the spec):
/// - **capability** (`capabilities.allowed_tools`): when non-empty, a whitelist;
///   empty means wildcard (all pass). Builtin contracts use empty to mirror the
///   pre-change "all tools minus spawn/mutating-fs" semantics.
/// - **permission.can_spawn**: when false, `task`/`delegate` are stripped (leaf
///   nodes never coordinate).
/// - **permission.can_mutate_fs**: when false, [`MUTATING_FS_TOOLS`] are
///   stripped (driven by `explore_readonly` at contract-build time).
///
/// `start_shell_session` remains visible (`can_exec` is declared, not enforced here;
/// still gated by policy + guardian). Depth limiting is enforced by
/// `AgentCoordinator::reserve_child`.
pub(crate) fn filter_allowed_tools(
    names: impl IntoIterator<Item = String>,
    contract: &crate::org_graph::NodeContract,
) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| {
            // Dimension 1: capability whitelist (empty = wildcard).
            if !contract.capabilities.allowed_tools.is_empty()
                && !contract.capabilities.allowed_tools.contains(name)
            {
                return false;
            }
            // Dimension 2: can_spawn — leaf nodes never get spawn tools.
            let is_spawn = name == "task" || name == "delegate";
            if is_spawn && !contract.permissions.can_spawn {
                return false;
            }
            // Dimension 3: can_mutate_fs — strip mutating FS tools.
            if MUTATING_FS_TOOLS.contains(&name.as_str()) && !contract.permissions.can_mutate_fs {
                return false;
            }
            true
        })
        .collect()
}

/// Maps a coordinator error to a user-facing `ToolError`.
///
/// `DepthLimitReached` surfaces the configured limit so the model can adjust;
/// `NotVisible` and other operational failures map to a stable code without
/// leaking hidden agent identifiers.
fn map_coordinator_error(e: CoordinatorError) -> ToolError {
    match e {
        CoordinatorError::DepthLimitReached { limit } => ToolError {
            message: format!(
                "Maximum subagent depth ({}) reached. Refusing to spawn deeper subagent.",
                limit
            ),
            code: Some("depth_limit_reached".to_string()),
            exit_code: None,
        },
        CoordinatorError::NotVisible => ToolError {
            message: "agent is not visible from the current execution scope".to_string(),
            code: Some("not_visible".to_string()),
            exit_code: None,
        },
        CoordinatorError::ContractViolation {
            node_type,
            dimension,
            reason,
        } => ToolError {
            message: format!(
                "contract violation for {:?} node ({:?}): {}",
                node_type, dimension, reason
            ),
            code: Some("contract_violation".to_string()),
            exit_code: None,
        },
        other => ToolError {
            message: other.to_string(),
            code: Some("coordinator_error".to_string()),
            exit_code: None,
        },
    }
}
