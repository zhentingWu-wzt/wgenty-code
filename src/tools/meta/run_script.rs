//! Run Script Tool — execute Rhai scripts for programmatic agent orchestration.
//!
//! Gives the model control-flow capabilities (loops, conditions, variables)
//! through a sandboxed Rhai scripting engine. Exposes key agent APIs as Rhai
//! functions: `task`, `grep`, `read`, `exec`, `log`.

use crate::agent::AgentCoordinator;
use crate::api::ApiClient;
use crate::config::Settings;
use crate::teams::guarding_tool_port::SubagentPermissionContext;
use crate::teams::subagent_loop::run_subagent_loop_with_permissions;
use crate::tools::context::ToolContext;
use crate::tools::meta::task::transcript::{new_transcript_id, save_minimal_transcript};
use crate::tools::{Tool, ToolError, ToolOutput, ToolRegistry};
use crate::transcript::SubagentTranscriptStore;
use async_trait::async_trait;
use rhai::Engine;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub struct RunScriptTool {
    /// Shared hot-reloadable settings; read per script `task()` call so
    /// `/model` switches and config-file reloads take effect without a restart.
    settings_handle: crate::config::watcher::SettingsHandle,
    tool_registry: std::sync::Weak<ToolRegistry>,
    coordinator: Arc<AgentCoordinator>,
    transcript_store: Option<Arc<SubagentTranscriptStore>>,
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
        }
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
            engine.register_fn("task", move |prompt: String| -> String {
                let n = cnt.fetch_add(1, Ordering::Relaxed);
                if n >= 10 { return "[ERROR] Max 10 subagent calls per script".to_string(); }
                let client = ApiClient::new(settings.clone())
                    .with_usage_context(crate::usage::UsageContext::main(session_id.clone()).for_subagent(None, Some("script")));
                let coordinator = coordinator.clone();
                let caller = caller_context.clone();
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
                            let permission = SubagentPermissionContext::headless(
                                std::env::current_dir()
                                    .unwrap_or_else(|_| std::path::PathBuf::from(".")),
                                ghost_agent_id,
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
                    let permission = SubagentPermissionContext::headless(
                        std::env::current_dir()
                            .unwrap_or_else(|_| std::path::PathBuf::from(".")),
                        child_agent_id,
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
        engine.register_fn("exec", move |cmd: String| -> String {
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
