//! Headless agent runtime used by `wgenty-code query`.
//!
//! Builds in-process ports (ApiClient + ToolRegistry) and runs the shared
//! multi-round loop so CLI gets the same tool / compaction policy as TUI
//! (micro-compact always; auto-summary via [`ApiCompactor`]).

use crate::agent::runtime::{
    run_agent_loop, ApiCompactor, ApiLlmPort, EventSink, LoopHooks, LoopTurnState,
    MutexHistoryStore, RunLoopArgs, RuntimeConfig, RuntimeEvent, StreamStyle, ToolPort,
    ToolRequest, ToolResponse,
};
use crate::agent::{AgentExecutionContext, SessionId, ToolContext, ToolInvocationId};
use crate::api::{ApiClient, ChatMessage, ToolDefinition};
use crate::config::{resolve_context_window, Settings};
use crate::context::MemoryManager;
use crate::permissions::{propose_cache_key, propose_gate, ProposeApprovalCache, ProposeDecision};
use crate::prompts::{self, PromptContext};
use crate::sandbox::EffectiveMode;
use crate::tools::ToolRegistry;
use async_trait::async_trait;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
use uuid::Uuid;

/// stdout/stderr event sink for headless runs.
pub struct CliEventSink {
    verbose: bool,
}

impl CliEventSink {
    pub fn new(verbose: bool) -> Self {
        Self { verbose }
    }
}

impl EventSink for CliEventSink {
    fn emit(&self, event: RuntimeEvent) {
        match event {
            RuntimeEvent::ContentDelta(text) => {
                let _ = write!(io::stdout(), "{}", text);
                let _ = io::stdout().flush();
            }
            RuntimeEvent::ReasoningDelta(text) if self.verbose => {
                let _ = write!(io::stderr(), "{}", text);
                let _ = io::stderr().flush();
            }
            RuntimeEvent::StreamError(msg) => {
                eprintln!("[stream] {}", msg);
            }
            RuntimeEvent::CompactionStarted => {
                eprintln!("[compact] summarizing conversation…");
            }
            RuntimeEvent::ContextCompacted {
                summary_chars,
                compressed_len: _,
            } => {
                eprintln!("[compact] done (summary ~{} chars)", summary_chars);
            }
            RuntimeEvent::ToolStart { name, args } if self.verbose => {
                let args_preview: String = if args.is_null() {
                    String::new()
                } else {
                    args.to_string().chars().take(300).collect()
                };
                eprintln!("\n[tool] >>> {} {}", name, args_preview);
            }
            RuntimeEvent::ToolResult { name, content, .. } if self.verbose => {
                let preview: String = content.chars().take(500).collect();
                eprintln!(
                    "\n[tool] <<< {} ({} chars) {}",
                    name,
                    content.len(),
                    preview
                );
            }
            RuntimeEvent::Connecting {
                attempt,
                max_retries,
            } if self.verbose => {
                eprintln!("[connect] attempt {}/{}", attempt, max_retries);
            }
            RuntimeEvent::PreparingTools if self.verbose => {
                eprintln!("[stream] preparing tools…");
            }
            RuntimeEvent::BackgroundTaskResult(msg) => {
                eprintln!("[background] {}", msg);
            }
            RuntimeEvent::PlanUpdate(v) if self.verbose => {
                eprintln!("[plan] {}", v);
            }
            RuntimeEvent::SaveSession if self.verbose => {
                eprintln!("[session] save checkpoint");
            }
            _ => {}
        }
    }
}

/// Headless [`TaskProgressPort`] backed by a shared in-memory task map.
///
/// Mirrors the TUI's task-board nudge: when the agent creates tasks via
/// `task_management` but ignores ready ones for several rounds, the loop
/// injects a gentle reminder.
struct HeadlessTaskProgress {
    tasks: Arc<tokio::sync::RwLock<std::collections::HashMap<String, crate::tasks::types::Task>>>,
}

#[async_trait::async_trait]
impl crate::agent::runtime::TaskProgressPort for HeadlessTaskProgress {
    async fn blocked_and_ready(&self) -> (usize, usize) {
        use crate::tasks::types::TaskStatus;
        let tasks = self.tasks.read().await;
        let mut blocked = 0;
        let mut ready = 0;
        for task in tasks.values() {
            if matches!(task.status, TaskStatus::Completed | TaskStatus::Deleted) {
                continue;
            }
            let has_unmet = task.blocked_by.iter().any(|dep_id| {
                tasks
                    .get(dep_id)
                    .map(|dep| !matches!(dep.status, TaskStatus::Completed))
                    .unwrap_or(true)
            });
            if has_unmet {
                blocked += 1;
            } else {
                ready += 1;
            }
        }
        (blocked, ready)
    }
}

/// In-process tool port over [`ToolRegistry`].
pub struct RegistryToolPort {
    registry: Arc<ToolRegistry>,
    agent: AgentExecutionContext,
    effective_mode: EffectiveMode,
    /// Process-local approval cache matching the daemon's D6 semantics. The
    /// headless CLI has no approval bridge, so ForceAsk fails closed.
    propose_cache: ProposeApprovalCache,
    /// Project root denials are attributed to in the tool-metrics ledger.
    project_root: PathBuf,
}

impl RegistryToolPort {
    pub fn new(registry: Arc<ToolRegistry>, session_id: &str) -> Self {
        Self {
            registry,
            agent: AgentExecutionContext::root(SessionId::new(session_id)),
            effective_mode: EffectiveMode::default(),
            propose_cache: ProposeApprovalCache::new(),
            project_root: crate::utils::current_project_root(),
        }
    }

    /// Override the sandbox effective mode applied to tool execution. In
    /// [`EffectiveMode::Yolo`] the guardian critical-risk block is bypassed
    /// so the agent can run arbitrary commands in disposable sandboxes.
    pub fn with_effective_mode(mut self, mode: EffectiveMode) -> Self {
        self.effective_mode = mode;
        self
    }
}

#[async_trait]
impl ToolPort for RegistryToolPort {
    async fn execute(&self, req: ToolRequest) -> ToolResponse {
        // Propose must gate before any execution or guardian side effects.
        // Unlike RootToolPort, headless CLI has no approval bridge: ForceAsk
        // is therefore an approval_unavailable denial, never an execution.
        let gate = {
            let tool = self.registry.get(&req.name);
            let cache_hit = self
                .propose_cache
                .contains(&propose_cache_key(&req.name, &req.arguments));
            propose_gate(
                self.effective_mode,
                tool.as_deref(),
                &req.arguments,
                cache_hit,
            )
        };
        if gate == ProposeDecision::ForceAsk {
            let root = self.project_root.to_string_lossy().to_string();
            crate::tool_metrics::record_denial(
                &req.name,
                self.agent.session_id.as_str(),
                Some(self.agent.agent_id.as_str()),
                "approval_unavailable",
                0,
                Some(root.as_str()),
            );
            let message = format!(
                "propose mode: {} requires approval but no approval bridge is available in headless CLI",
                req.name
            );
            let content = serde_json::json!({
                "success": false,
                "error": {
                    "message": message,
                    "code": "approval_unavailable"
                }
            })
            .to_string();
            return ToolResponse {
                content,
                success: false,
                metadata: None,
            };
        }

        // YOLO bypasses the guardian critical-risk block so the agent can run
        // arbitrary commands (builds, tests, installs) in disposable sandboxes.
        if self.effective_mode != EffectiveMode::Yolo {
            if let Some(cmd) =
                crate::runtime::guardian::shell_text_for_tool(&req.name, &req.arguments)
            {
                let risk = crate::runtime::guardian::classify_risk(cmd);
                if risk >= crate::runtime::guardian::RiskLevel::Critical {
                    let root = self.project_root.to_string_lossy().to_string();
                    crate::tool_metrics::record_denial(
                        &req.name,
                        self.agent.session_id.as_str(),
                        Some(self.agent.agent_id.as_str()),
                        "guardian_blocked",
                        0,
                        Some(root.as_str()),
                    );
                    let content = format!(
                        r#"{{"success":false,"error":"GUARDIAN BLOCK: critical-risk command rejected. {}"}}"#,
                        cmd
                    );
                    return ToolResponse {
                        content,
                        success: false,
                        metadata: None,
                    };
                }
            }
        }

        let inv_id = req
            .invocation_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let context = ToolContext {
            agent: &self.agent,
            invocation_id: ToolInvocationId::new(inv_id),
            origin_turn_id: req.turn_id.as_deref(),
            workdir: None,
            effective_mode: self.effective_mode,
            checkpoint: Some(self.registry.checkpoint_store.as_ref()),
        };
        match self
            .registry
            .execute_with_context(&context, &req.name, req.arguments)
            .await
        {
            Ok(result) => {
                let model_metadata = result.model_metadata();
                let content = serde_json::json!({
                    "success": true,
                    "output_type": result.output_type,
                    "content": result.content,
                    "metadata": model_metadata
                })
                .to_string();
                ToolResponse {
                    content,
                    success: true,
                    metadata: Some(serde_json::to_value(result.metadata).unwrap_or_default()),
                }
            }
            Err(e) => {
                let content = serde_json::json!({
                    "success": false,
                    "error": {
                        "message": e.message,
                        "code": e.code
                    }
                })
                .to_string();
                ToolResponse {
                    content,
                    success: false,
                    metadata: None,
                }
            }
        }
    }

    fn definitions(&self) -> Vec<ToolDefinition> {
        self.registry
            .list()
            .into_iter()
            .map(|t| ToolDefinition::new(t.name(), t.description(), t.input_schema()))
            .collect()
    }
}

/// Run a single headless agent turn (tools + micro/auto compaction, streaming to stdout).
///
/// `yolo` switches the run to autonomous mode: the sandbox effective mode is
/// [`EffectiveMode::Yolo`] (full filesystem/network access, guardian critical
/// block bypassed) and the prompt labels advertise `disabled`/`never`, so the
/// agent freely edits files and runs commands without approval gating. Intended
/// for disposable sandboxed eval runs (e.g. DeepSWE).
///
/// `max_rounds_override` takes precedence over `settings.agent.max_rounds`.
pub async fn run_oneshot(
    settings: Settings,
    prompt: String,
    yolo: bool,
    max_rounds_override: Option<usize>,
) -> anyhow::Result<()> {
    let client = ApiClient::new(settings.clone());
    if client.get_api_key().is_none() {
        anyhow::bail!(
            "API key not configured. Set ANTHROPIC_API_KEY / DEEPSEEK_API_KEY / DASHSCOPE_API_KEY \
             or run: wgenty-code config set models.main.api_key \"your-key\""
        );
    }

    // CodeGraph availability notice (silent when installed+initialized or
    // dismissed). Printed to stderr so it never pollutes query stdout.
    if let Some(msg) = crate::mcp::codegraph::install_state_notice(
        crate::mcp::codegraph::probe_install_state(&settings),
    ) {
        eprintln!("{msg}");
    }

    let session_id = Uuid::new_v4().to_string();
    let project_root = crate::utils::current_project_root();
    let main_usage_ctx = crate::usage::UsageContext::main(session_id.clone())
        .with_project_path(project_root.to_string_lossy().to_string());
    let client = client.with_usage_context(main_usage_ctx.clone());

    // One-time legacy session migration (idempotent via marker file).
    crate::context::migration::migrate_legacy_sessions();

    // Shared memory manager: recall at start + extract during auto-compact.
    // Created before prompt assembly so global memories can be injected into
    // the system prompt's <global-memory> block.
    let memory_manager = Arc::new(MemoryManager::new(crate::utils::current_project_root()));
    let memories_loaded = memory_manager.load().await.is_ok();

    // Headless defaults to Normal (workspace-write + on-request); `--yolo`
    // advertises disabled/never so the model freely edits and runs commands.
    let mut prompt_ctx = if yolo {
        PromptContext::default()
            .with_sandbox("disabled")
            .with_approval("never")
    } else {
        PromptContext::default()
            .with_sandbox("workspace-write")
            .with_approval("on-request")
    }
    .with_codegraph_state(crate::mcp::codegraph::probe_install_state(&settings));
    if memories_loaded {
        let global_lines =
            crate::context::inject::MemoryContextInjector::format_global(memory_manager.as_ref())
                .await;
        if !global_lines.is_empty() {
            prompt_ctx = prompt_ctx.with_global_memories(global_lines);
        }
    }

    let assembled = prompts::assemble_instructions(&settings, &prompt_ctx);
    let system_messages = assembled.system_messages;
    let mut seed = vec![ChatMessage::user(&prompt)];

    if memories_loaded {
        let recall_top_n = settings.storage.memory.recall_top_n;
        let recall_threshold = settings.storage.memory.recall_min_effective_importance;
        crate::context::inject::MemoryContextInjector::inject(
            &mut seed,
            memory_manager.as_ref(),
            &prompt,
            recall_top_n,
            recall_threshold as f64,
        )
        .await;
    }

    let history = MutexHistoryStore::new(Arc::new(Mutex::new(seed)));
    let llm = ApiLlmPort::new(client.clone());
    // Same client for summarization (tools omitted in chat_completion call).
    let compact_client = client.clone().with_usage_context(
        main_usage_ctx
            .clone()
            .with_purpose(crate::usage::UsagePurpose::Compaction),
    );
    let llm_for_compact: Arc<dyn crate::agent::runtime::LlmPort> =
        Arc::new(ApiLlmPort::new(compact_client));
    // Attach the LLM for tier-2 ambiguous-relation review at add-time.
    // The adapter bridges agent's LlmPort to context's MemoryReviewLlm.
    let review_client = client.clone().with_usage_context(
        main_usage_ctx
            .clone()
            .with_purpose(crate::usage::UsagePurpose::Memory),
    );
    let review = Arc::new(crate::agent::runtime::adapters::MemoryReviewAdapter::new(
        Arc::new(ApiLlmPort::new(review_client)),
    ));
    memory_manager.set_review_llm(Some(review)).await;
    let registry = Arc::new(
        ToolRegistry::with_project_root(
            settings.storage.working_dir.clone(),
            settings.agent.checkpoint.keep_n,
        )
        .with_settings(&settings),
    );
    let work_graph_runtime_store =
        Arc::new(crate::exec_session::ExecutionSessionRuntimeStore::new(
            settings.storage.working_dir.clone(),
            registry.checkpoint_store.clone(),
            2,
        ));
    registry.register_exec_session_tools(work_graph_runtime_store);
    registry.register(Box::new(crate::tools::meta::MemoryAddTool::new(
        memory_manager.clone(),
    )));

    // ── Remove interaction-dependent tools in autonomous (YOLO) mode ──
    // These tools require an InteractionPort or subagent infrastructure
    // that headless mode doesn't provide. Leaving them registered wastes
    // rounds if the model tries to call them.
    if yolo {
        for tool_name in &[
            "ask_user_question",
            "request_approval",
            "delegate",
            "team_message",
        ] {
            registry.remove_tool(tool_name);
        }
    }

    // ── Shared task store for TaskManagementTool + TaskProgressPort ──
    // In TUI mode the daemon shares a task store between the
    // task_management tool and the task_progress loop hook. We replicate
    // this by creating a shared Arc<RwLock<HashMap>> so the loop can nudge
    // the agent when ready tasks go unattended.
    let shared_tasks: Arc<
        tokio::sync::RwLock<std::collections::HashMap<String, crate::tasks::types::Task>>,
    > = Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
    registry.remove_tool("task_management");
    registry.register(Box::new(
        crate::tasks::management::TaskManagementTool::from_arc(shared_tasks.clone()),
    ));

    // ── CodeGraph MCP: connect if installed and initialized ──────────
    // In headless mode, MCP servers are not started automatically. We
    // manually spawn the CodeGraph MCP server and register its tools so
    // the agent gets code navigation (symbol lookup, call graphs) instead
    // of falling back to slower grep-based search.
    let _codegraph_session: Option<std::sync::Arc<crate::mcp::client::McpClientSession>> = {
        use crate::mcp::codegraph::{probe_install_state, CodegraphInstallState};
        let state = probe_install_state(&settings);
        if matches!(state, CodegraphInstallState::Ready) {
            let config =
                crate::config::McpConfig::codegraph_for_project(&settings.storage.working_dir);
            match crate::mcp::client::McpClientSession::spawn(&config).await {
                Ok(session) => match session.list_tools().await {
                    Ok(tools) => {
                        let caller: std::sync::Arc<dyn crate::mcp::proxy::McpToolCaller> =
                            session.clone();
                        let mut reserved = std::collections::HashSet::new();
                        let proxies = crate::mcp::build_tool_proxies(
                            "codegraph",
                            tools,
                            caller,
                            &mut reserved,
                        );
                        let count = proxies.len();
                        for proxy in proxies {
                            registry.register_external("codegraph", proxy);
                        }
                        eprintln!("[codegraph] Connected, {count} tools registered");
                        Some(session)
                    }
                    Err(e) => {
                        eprintln!("[codegraph] tools/list failed: {e}");
                        None
                    }
                },
                Err(e) => {
                    eprintln!("[codegraph] spawn failed: {e}");
                    None
                }
            }
        } else {
            None
        }
    };

    // ── D4: AutoDream startup check (fire-and-forget) ──────────────────
    // headless is a single-shot CLI process; a background tick is meaningless
    // (process exits immediately), but the startup check covers "each headless
    // invocation tries to consolidate once". Failure only logs - never blocks
    // the agent loop. Semantically identical to the daemon-side spawn (D1).
    {
        let autodream = crate::services::AutoDreamService::new(None, Some(memory_manager.clone()));
        tokio::spawn(async move {
            match autodream.check_and_run().await {
                Ok(true) => tracing::info!("AutoDream: consolidation triggered (headless)"),
                Ok(false) => tracing::debug!("AutoDream: gate not met, skipped (headless)"),
                Err(e) => tracing::warn!(error = %e, "AutoDream check_and_run failed (headless)"),
            }
        });
    }

    // One turn id for the whole headless run. The snapshot materializes lazily
    // on the first file-tool capture (pure-chat runs leave no empty snapshot).
    let turn_id = Uuid::new_v4().to_string();
    let tools = RegistryToolPort::new(registry, &session_id);
    let tools = if yolo {
        tools.with_effective_mode(EffectiveMode::Yolo)
    } else {
        tools
    };
    let events = CliEventSink::new(std::env::var("WGENTY_VERBOSE").is_ok());

    let verbose = std::env::var("WGENTY_VERBOSE").is_ok();
    let compactor =
        ApiCompactor::new(llm_for_compact, Some(memory_manager)).with_status_sink(move |msg| {
            // Always show compact status on stderr (not only when verbose).
            eprintln!("[compact] {}", msg);
            let _ = verbose; // silence unused when not verbose-gated
        });

    let config = RuntimeConfig {
        max_rounds: crate::config::resolve_max_rounds(
            max_rounds_override.or(settings.agent.max_rounds),
        ),
        plan_mode: false,
        subagent_timeout_secs: settings.agent.subagent.timeout_secs,
        context_window: resolve_context_window(
            &settings.models.main,
            settings.models.context_window,
        ),
        max_tokens: settings.models.transport.max_tokens,
        session_id,
        turn_id: Some(turn_id),
        agent_generation: 0,
        stream_max_retries: settings.agent.stream_max_retries,
        stream_idle_timeout_secs: settings.agent.effective_stream_idle_timeout_secs(),
        usage_recorder: Some(Arc::new(crate::usage::UsageRecorder::from_settings(
            &settings,
            main_usage_ctx.clone(),
        ))),
    };

    let mut stuck_detector = crate::utils::stuck_detector::StuckDetector::new();
    let token_counter = crate::api::token_counter::TokenCounter::new();
    let task_progress = HeadlessTaskProgress {
        tasks: shared_tasks,
    };

    let mut state = LoopTurnState::default();
    let _final = run_agent_loop(RunLoopArgs {
        llm: &llm,
        tools: &tools,
        events: &events,
        history: &history,
        config: &config,
        state: &mut state,
        stream_style: StreamStyle::default(),
        hooks: LoopHooks {
            compactor: Some(&compactor),
            compaction_state: None,
            interaction: None,
            planner: None,
            stuck_detector: Some(&mut stuck_detector),
            token_counter: Some(&token_counter),
            synthesis: None,
            observer: None,
            task_progress: Some(&task_progress),
            inbox: None,
            session: None,
        },
        system_messages: &system_messages,
    })
    .await?;

    // Content was already streamed via CliEventSink::ContentDelta.
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_request(name: &str, arguments: serde_json::Value) -> ToolRequest {
        ToolRequest {
            name: name.to_string(),
            arguments,
            session_id: "headless-test".to_string(),
            turn_id: None,
            invocation_id: None,
            parallel: false,
        }
    }

    #[tokio::test]
    async fn propose_headless_port_denies_write_but_allows_read() {
        let temp = tempfile::tempdir().expect("tempdir");
        let read_path = temp.path().join("read.txt");
        let write_path = temp.path().join("write.txt");
        std::fs::write(&read_path, "seed").expect("seed file");
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let port = RegistryToolPort::new(registry, "headless-test")
            .with_effective_mode(EffectiveMode::Propose);

        let denied = port
            .execute(tool_request(
                "file_write",
                serde_json::json!({
                    "path": write_path.to_string_lossy(),
                    "content": "must not be written"
                }),
            ))
            .await;
        assert!(!denied.success, "{denied:?}");
        assert!(
            denied.content.contains(
                "propose mode: file_write requires approval but no approval bridge is available in headless CLI"
            ),
            "{}",
            denied.content
        );
        assert!(
            !write_path.exists(),
            "Propose denial must happen before file_write executes"
        );

        let read = port
            .execute(tool_request(
                "file_read",
                serde_json::json!({"path": read_path.to_string_lossy()}),
            ))
            .await;
        assert!(read.success, "{read:?}");
        assert!(read.content.contains("seed"), "{}", read.content);
    }

    #[tokio::test]
    async fn normal_headless_port_still_executes_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        let write_path = temp.path().join("normal.txt");
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 5));
        let port = RegistryToolPort::new(registry, "headless-test")
            .with_effective_mode(EffectiveMode::Normal);

        let response = port
            .execute(tool_request(
                "file_write",
                serde_json::json!({
                    "path": write_path.to_string_lossy(),
                    "content": "normal write"
                }),
            ))
            .await;

        assert!(response.success, "{response:?}");
        assert_eq!(
            std::fs::read_to_string(write_path).expect("normal write"),
            "normal write"
        );
    }
}
