//! Run Script Tool — execute Rhai scripts for programmatic agent orchestration.
//!
//! Gives the model control-flow capabilities (loops, conditions, variables)
//! through a sandboxed Rhai scripting engine. Exposes key agent APIs as Rhai
//! functions: `task`, `grep`, `read`, `exec`, `log`.

use crate::agent::AgentCoordinator;
use crate::api::ApiClient;
#[cfg(test)]
use crate::config::Settings;
use crate::teams::guarding_tool_port::{SubagentPermissionContext, SubagentPermissionSeed};
use crate::teams::permission_bridge::PermissionBridge;
use crate::teams::subagent_loop::run_subagent_loop_with_permissions;
use crate::tools::context::ToolContext;
use crate::tools::meta::task::transcript::{new_transcript_id, save_minimal_transcript};
use crate::tools::meta::task::SessionPermissionResolver;
use crate::tools::{Tool, ToolError, ToolOutput, ToolRegistry};
use crate::transcript::SubagentTranscriptStore;
use async_trait::async_trait;
use rhai::Engine;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub struct RunScriptTool {
    /// Shared hot-reloadable settings; read per script `task()` call so
    /// `/model` switches and config-file reloads take effect without a restart.
    settings_handle: crate::config::watcher::SettingsHandle,
    tool_registry: std::sync::Weak<ToolRegistry>,
    coordinator: Arc<AgentCoordinator>,
    transcript_store: Option<Arc<SubagentTranscriptStore>>,
    permission_bridge: Option<Arc<PermissionBridge>>,
    session_rules: Option<Arc<tokio::sync::RwLock<HashSet<String>>>>,
    propose_cache: Option<Arc<crate::permissions::ProposeApprovalCache>>,
    permission_modes: crate::permissions::PermissionModeStore,
    session_permission_resolver: Option<SessionPermissionResolver>,
}

impl RunScriptTool {
    pub fn new(
        settings_handle: crate::config::watcher::SettingsHandle,
        tool_registry: std::sync::Weak<ToolRegistry>,
        coordinator: Arc<AgentCoordinator>,
        transcript_store: Option<Arc<SubagentTranscriptStore>>,
    ) -> Self {
        Self {
            settings_handle,
            tool_registry,
            coordinator,
            transcript_store,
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
    pub fn with_session_rules(mut self, rules: Arc<tokio::sync::RwLock<HashSet<String>>>) -> Self {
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
        // `agent.subagent.permission_mode` override (verify CRITICAL 4).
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
}

#[cfg(all(test, feature = "scripting"))]
mod propose_permission_tests {
    use super::*;
    use crate::config::RootPermissionMode;
    use crate::permissions::PermissionModeEntry;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    async fn mock_child_model(
        tool_name: &'static str,
        arguments: serde_json::Value,
    ) -> (String, tokio::task::JoinHandle<()>) {
        async fn chat(
            axum::extract::State((tool_name, arguments, calls)): axum::extract::State<(
                &'static str,
                serde_json::Value,
                Arc<AtomicUsize>,
            )>,
            axum::Json(_request): axum::Json<serde_json::Value>,
        ) -> ([(axum::http::header::HeaderName, &'static str); 1], String) {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let delta = if call == 0 {
                serde_json::json!({
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0, "id": "script-permission-call", "type": "function",
                        "function": {"name": tool_name, "arguments": arguments.to_string()}
                    }]
                })
            } else {
                serde_json::json!({"role": "assistant", "content": "done"})
            };
            let finish = if call == 0 { "tool_calls" } else { "stop" };
            let body = format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                serde_json::json!({
                    "id": "mock", "object": "chat.completion.chunk", "created": 0,
                    "model": "mock", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
                }),
                serde_json::json!({
                    "id": "mock", "object": "chat.completion.chunk", "created": 0,
                    "model": "mock", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]
                })
            );
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                body,
            )
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new()
                    .route("/v1/chat/completions", axum::routing::post(chat))
                    .with_state((tool_name, arguments, Arc::new(AtomicUsize::new(0)))),
            )
            .await
            .unwrap();
        });
        (format!("http://{address}/v1"), server)
    }

    async fn assert_run_script_child_asks(tool_name: &'static str) {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("run-script-propose.txt");
        let arguments = if tool_name == "file_write" {
            serde_json::json!({"path": target.to_string_lossy(), "content": "no"})
        } else {
            serde_json::json!({"content": "no", "scope": "project"})
        };
        let (base_url, server) = mock_child_model(tool_name, arguments).await;
        let mut settings = Settings::default();
        settings.models.main.base_url = Some(base_url);
        settings.models.main.api_key = Some("test-key".into());
        settings.models.main.provider = Some("openai".into());
        settings.models.main.name = "mock".into();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.agent.subagent.timeout_secs = 5;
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
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let coordinator = Arc::new(AgentCoordinator::new(2, 2));
        let agent = coordinator
            .ensure_root(crate::agent::SessionId::new("script-propose"))
            .await
            .expect("running root");
        let tool = RunScriptTool::new(
            Arc::new(std::sync::RwLock::new(settings)),
            Arc::downgrade(&registry),
            coordinator,
            None,
        )
        .with_permission_bridge(Arc::clone(&bridge))
        .with_session_rules(Arc::new(tokio::sync::RwLock::new(HashSet::new())))
        .with_propose_cache(Arc::new(crate::permissions::ProposeApprovalCache::new()))
        .with_session_permission_resolver(Arc::new(|_| PermissionModeEntry {
            root_mode: RootPermissionMode::Propose,
            effective_mode: crate::sandbox::EffectiveMode::Propose,
        }));
        let workdir = temp.path().to_path_buf();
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
                    observed_by_waiter.store(true, Ordering::SeqCst);
                    let _ = bridge_for_waiter.resolve(&ask.request_id, false).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("child runtime");
        let output = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let context = ToolContext {
                        agent: &agent,
                        invocation_id: crate::agent::ToolInvocationId::new("script"),
                        origin_turn_id: None,
                        workdir: Some(&workdir),
                        effective_mode: crate::sandbox::EffectiveMode::Propose,
                        checkpoint: None,
                    };
                    // Enter the runtime on a plain OS thread. `Handle::block_on`
                    // from the synchronous Rhai callback then observes the same
                    // runtime context as production instead of trying to create
                    // a second runtime.
                    let _runtime_context = runtime.enter();
                    futures::executor::block_on(tool.execute_with_context(
                        &context,
                        serde_json::json!({"script": "task(\"child permission test\")"}),
                    ))
                })
                .join()
                .expect("script thread")
        })
        .expect("script output");
        waiter.await.expect("permission waiter");
        assert!(
            observed.load(Ordering::SeqCst),
            "RunScript child must ask instead of directly Allow; output={}",
            output.content
        );
        assert!(!target.exists());
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn propose_run_script_child_file_write_publishes_bridge_pending() {
        assert_run_script_child_asks("file_write").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn propose_run_script_child_memory_add_publishes_bridge_pending() {
        assert_run_script_child_asks("memory_add").await;
    }

    async fn run_exec_script_in_mode(
        effective_mode: crate::sandbox::EffectiveMode,
        marker: &std::path::Path,
    ) -> String {
        let temp = tempfile::tempdir().expect("tempdir");
        let settings = Settings::default();
        let registry = Arc::new(ToolRegistry::with_project_root(temp.path(), 2));
        let coordinator = Arc::new(AgentCoordinator::new(2, 2));
        let agent = coordinator
            .ensure_root(crate::agent::SessionId::new("script-exec"))
            .await
            .expect("running root");
        let tool = RunScriptTool::new(
            Arc::new(std::sync::RwLock::new(settings)),
            Arc::downgrade(&registry),
            coordinator,
            None,
        );
        let workdir = temp.path().to_path_buf();
        let context = ToolContext {
            agent: &agent,
            invocation_id: crate::agent::ToolInvocationId::new("script-exec"),
            origin_turn_id: None,
            workdir: Some(&workdir),
            effective_mode,
            checkpoint: None,
        };
        let script = format!("exec(\"touch {}\")", marker.to_string_lossy());
        let output = tool
            .execute_with_context(&context, serde_json::json!({"script": script}))
            .await
            .expect("script output");
        output.content
    }

    /// F1: in Propose mode the bare Rhai `exec(cmd)` must NOT run the shell
    /// command — it must fail closed and point the model at the gated
    /// `run_shell_command` tool instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn propose_run_script_exec_is_disabled_fail_closed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("exec-must-not-run.marker");
        let content =
            run_exec_script_in_mode(crate::sandbox::EffectiveMode::Propose, &marker).await;
        assert!(
            content.contains("[ERROR] exec is disabled in Propose mode"),
            "expected fail-closed error, got: {content}"
        );
        assert!(
            !marker.exists(),
            "exec must not execute the shell command in Propose mode"
        );
    }

    /// Non-Propose modes keep the legacy behavior: `exec(cmd)` runs the shell
    /// command directly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn normal_run_script_exec_still_runs_shell_command() {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("exec-runs.marker");
        run_exec_script_in_mode(crate::sandbox::EffectiveMode::Normal, &marker).await;
        assert!(
            marker.exists(),
            "exec must still run the shell command outside Propose mode"
        );
    }
}

#[async_trait]
impl Tool for RunScriptTool {
    fn name(&self) -> &str {
        "run_script"
    }
    fn description(&self) -> &str {
        "Execute a Rhai script to orchestrate multiple agent operations with loops, conditions, and variables. Exposed functions: task(prompt), grep(pattern), read(path), exec(cmd), log(msg). Use for complex multi-step workflows. Rhai syntax is similar to Rust/JS."
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "script": {
                    "type": "string",
                    "description": "Rhai script to execute. Available functions: task(prompt), grep(pattern), read(path), exec(cmd), log(msg). Script must return a string."
                }
            },
            "required": ["script"]
        })
    }

    async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError {
            message: "run_script requires trusted agent context".to_string(),
            code: Some("missing_agent_context".to_string()),
            exit_code: None,
        })
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let script = input["script"].as_str().unwrap_or("");
        let tool_registry = self.tool_registry.upgrade().ok_or_else(|| ToolError {
            message: "Tool registry unavailable".to_string(),
            code: Some("registry_dropped".to_string()),
            exit_code: None,
        })?;

        // ── Build Rhai engine with sandboxed functions ──────────────────
        let mut engine = Engine::new_raw();
        engine.set_max_operations(5000);

        let allowed_tools: Vec<String> = tool_registry
            .list()
            .iter()
            .map(|t| t.name().to_string())
            .filter(|n| n != "task" && n != "delegate" && n != "run_script")
            .collect();

        let call_count = Arc::new(AtomicU32::new(0));
        let output = Arc::new(Mutex::new(String::new()));

        // register task(prompt) -> String
        {
            let reg = tool_registry.clone();
            let settings = self
                .settings_handle
                .read()
                .expect("lock poisoned: settings")
                .clone();
            let tools = allowed_tools.clone();
            let cnt = call_count.clone();
            let rt = tokio::runtime::Handle::current();
            let caller_context = context.agent.clone();
            let coordinator = self.coordinator.clone();
            let transcript_store = self.transcript_store.clone();
            let session_id = context.agent.session_id.as_str().to_string();
            let workdir = context.workdir.map(std::path::Path::to_path_buf);
            let permission_seed = self.permission_seed_for_context(context, &settings);
            engine.register_fn("task", move |prompt: String| -> String {
                let n = cnt.fetch_add(1, Ordering::Relaxed);
                if n >= 10 { return "[ERROR] Max 10 subagent calls per script".to_string(); }
                let client = ApiClient::new(settings.clone())
                    .with_usage_context(crate::usage::UsageContext::main(session_id.clone()).for_subagent(None, Some("script")));
                let coordinator = coordinator.clone();
                let caller = caller_context.clone();
                let permission_seed = permission_seed.clone();
                rt.block_on(async {
                    // Reserve a coordinator-owned child derived from the trusted
                    // caller context (never synthesized from tool arguments).
                    // Script-spawned workers are GeneralPurpose (design OQ1).
                    let reservation = match coordinator
                        .reserve_child(
                            &caller,
                            crate::agent::SpawnChildRequest::new(&prompt)
                                .with_node_type(crate::org_graph::NodeType::GeneralPurpose),
                        )
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            // Structural failure (depth / concurrency / task-group):
                            // self-execute the prompt inline via the shared
                            // fallback path so depth-limit does not drop work.
                            use crate::agent::fallback::{
                                fallback_eligible_from_coordinator_error,
                                prepare_structural_fallback, FallbackBlocked,
                            };
                            if fallback_eligible_from_coordinator_error(&e).is_none() {
                                return format!(
                                    "[ERROR] coordinator reserve failed: {}",
                                    e
                                );
                            }
                            let fallback_key = format!("pending:{}", prompt);
                            let prepared = match prepare_structural_fallback(
                                &coordinator,
                                &caller,
                                &fallback_key,
                            )
                            .await
                            {
                                Ok(p) => p,
                                Err(FallbackBlocked::RootCaller) => {
                                    return format!(
                                        "[ERROR] coordinator reserve failed (root cannot self-execute): {}",
                                        e
                                    );
                                }
                                Err(FallbackBlocked::AlreadyUsed) => {
                                    return format!(
                                        "[ERROR] coordinator reserve failed (fallback already used): {}",
                                        e
                                    );
                                }
                            };
                            let ghost = prepared.ghost;
                            let ghost_agent_id = ghost.agent_id.as_str().to_string();
                            let permission = SubagentPermissionContext::headless_with_seed(
                                std::env::current_dir()
                                    .unwrap_or_else(|_| std::path::PathBuf::from(".")),
                                ghost_agent_id,
                                permission_seed.clone(),
                            );
                            let started_at = chrono::Utc::now().timestamp_millis();
                            let sub_system_prompt = "You are a sub-agent in a Rhai script. Execute the task precisely and return a concise result.";
                            let result = run_subagent_loop_with_permissions(
                                &client,
                                reg.clone(),
                                &ghost,
                                coordinator.clone(),
                                sub_system_prompt,
                                &prompt,
                                &tools,
                                settings.subagent_effective_max_rounds(),
                                settings.agent.subagent.timeout_secs,
                                None,
                                None,
                                workdir.clone(),
                                permission,
                                Arc::new(settings.clone()),
                                transcript_store.clone(),
                                None,
                                None,
                                None, // model_routing
                                None, // progress_patcher
                            )
                            .await;
                            if let Some(ref store) = transcript_store {
                                let retention = if settings.storage.transcript.max_age_days > 0 {
                                    Some(settings.storage.transcript.max_age_days)
                                } else {
                                    None
                                };
                                save_minimal_transcript(
                                    store,
                                    &new_transcript_id(),
                                    &session_id,
                                    &prompt,
                                    Some(sub_system_prompt.to_string()),
                                    prompt.clone(),
                                    started_at,
                                    settings.subagent_effective_max_rounds(),
                                    &result,
                                    settings.agent.subagent.trace.context_char_limit,
                                    retention,
                                    Some(settings.storage.working_dir.to_string_lossy().to_string()),
                                    Some(crate::org_graph::NodeType::GeneralPurpose),
                                );
                            }
                            return match result {
                                Ok(r) => r,
                                Err(err) => format!(
                                    "[ERROR] fallback execution failed: {}",
                                    err
                                ),
                            };
                        }
                    };
                    let child_context = reservation.context.clone();
                    let child_agent_id = child_context.agent_id.as_str().to_string();
                    let permission = SubagentPermissionContext::headless_with_seed(
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from(".")),
                        child_agent_id,
                        permission_seed,
                    );
                    let started_at = chrono::Utc::now().timestamp_millis();
                    let sub_system_prompt = "You are a sub-agent in a Rhai script. Execute the task precisely and return a concise result.";
                    let result = run_subagent_loop_with_permissions(
                        &client, reg.clone(), &child_context, coordinator.clone(),
                        sub_system_prompt,
                        &prompt, &tools, settings.subagent_effective_max_rounds(), settings.agent.subagent.timeout_secs, None, None, workdir.clone(),
                        permission, Arc::new(settings.clone()), transcript_store.clone(), None, None,
                        None, // model_routing
                        None, // progress_patcher
                    ).await;
                    if let Some(ref store) = transcript_store {
                        let retention = if settings.storage.transcript.max_age_days > 0 {
                            Some(settings.storage.transcript.max_age_days)
                        } else {
                            None
                        };
                        save_minimal_transcript(
                            store,
                            &new_transcript_id(),
                            &session_id,
                            &prompt,
                            Some(sub_system_prompt.to_string()),
                            prompt.clone(),
                            started_at,
                            settings.subagent_effective_max_rounds(),
                            &result,
                            settings.agent.subagent.trace.context_char_limit,
                            retention,
                            Some(settings.storage.working_dir.to_string_lossy().to_string()),
                            Some(crate::org_graph::NodeType::GeneralPurpose),
                        );
                    }
                    let mailbox =
                        crate::teams::subagent_mailbox::SubagentResultMailbox::default_location();
                    let (terminal, content) = match result {
                        Ok(r) => (
                            crate::agent::ChildTerminal::Completed {
                                summary: mailbox.tiered_summary("run_script", &prompt, &session_id, &r),
                            },
                            r,
                        ),
                        Err(e) => (
                            crate::agent::ChildTerminal::Failed {
                                code: "subagent_failed".to_string(),
                                message: mailbox.tiered_summary(
                                    "run_script",
                                    &prompt,
                                    &session_id,
                                    &e.full_message(),
                                ),
                                partial_result: None,
                                progress: None,
                            },
                            format!("[ERROR] {}", e),
                        ),
                    };
                    let _ = coordinator.finish_child(&child_context, terminal).await;
                    content
                })
            });
        }

        // register grep(pattern) -> String
        engine.register_fn("grep", move |pattern: String| -> String {
            let output = std::process::Command::new("rg")
                .args(["-l", &pattern])
                .output();
            match output {
                Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
                Err(e) => format!("[ERROR] grep failed: {}", e),
            }
        });

        // register read(path) -> String
        engine.register_fn("read", move |path: String| -> String {
            std::fs::read_to_string(&path).unwrap_or_else(|e| format!("[ERROR] read failed: {}", e))
        });

        // register exec(cmd) -> String
        //
        // Propose mode (F1): this bare Rhai `exec` runs shell commands directly
        // via `std_shell_command`, bypassing the tool registry and the
        // `propose_gate` approval flow. In Propose mode every non-read-only
        // action must Ask a human, and routing `exec` through the tool
        // registry from inside the synchronous Rhai callback would hit the
        // runtime `block_on` problem (see Task 10). Fail closed instead: the
        // model can still run shell commands via the `run_shell_command` tool,
        // which goes through `propose_gate`.
        {
            let exec_mode = context.effective_mode;
            engine.register_fn("exec", move |cmd: String| -> String {
                if exec_mode == crate::sandbox::EffectiveMode::Propose {
                    return "[ERROR] exec is disabled in Propose mode: shell commands need approval via the run_shell_command tool".to_string();
                }
                let output = crate::sandbox::std_shell_command(&cmd).output();
                match output {
                    Ok(o) => {
                        let stdout = String::from_utf8_lossy(&o.stdout).to_string();
                        let stderr = String::from_utf8_lossy(&o.stderr).to_string();
                        let stderr_part = if stderr.is_empty() {
                            String::new()
                        } else {
                            format!("\n[stderr]\n{}", stderr)
                        };
                        format!("{}{}", stdout, stderr_part)
                    }
                    Err(e) => format!("[ERROR] exec failed: {}", e),
                }
            });
        }

        // register log(msg) -> appends to output
        {
            let out = output.clone();
            engine.register_fn("log", move |msg: String| {
                if let Ok(mut o) = out.lock() {
                    o.push_str(&msg);
                    o.push('\n');
                }
            });
        }

        // ── Compile and run ────────────────────────────────────────────
        let ast = engine.compile(script).map_err(|e| ToolError {
            message: format!("Rhai compile error: {}", e),
            code: Some("rhai_compile_error".to_string()),
            exit_code: None,
        })?;

        let result: String = engine.eval_ast(&ast).map_err(|e| ToolError {
            message: format!("Rhai runtime error: {}", e),
            code: Some("rhai_runtime_error".to_string()),
            exit_code: None,
        })?;

        let log_output = output.lock().expect("lock poisoned: script output").clone();
        let final_output = if log_output.is_empty() {
            result
        } else {
            format!("{}\n[Log]\n{}", result, log_output)
        };

        Ok(ToolOutput {
            output_type: "text".to_string(),
            content: final_output,
            metadata: {
                let mut m = HashMap::new();
                m.insert(
                    "subagent_calls".to_string(),
                    serde_json::json!(call_count.load(Ordering::Relaxed)),
                );
                m
            },
        })
    }
}
