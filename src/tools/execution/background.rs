//! Background task management — run shell commands in the background
//! and receive their results via a notification queue that gets injected
//! into the agent loop on the next iteration.
//!
//! Spawns go through the same mode-linked sandbox policy as foreground
//! shell tools (HardFail vs DegradeWithMark).

use crate::sandbox::{shell_command_captured, EffectiveMode, SandboxManager, SandboxOutput};
use crate::tools::context::ToolContext;
use crate::tools::execution::sandbox_exec::{
    resolve_for_context, sandbox_infra_tool_error, sandbox_metadata, should_degrade_to_direct,
};
use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::Mutex;

/// A completed background task result
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BackgroundResult {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// 发起该后台命令的 agent 身份。`None` 表示 root agent（或缺失该字段的
    /// 旧记录）——沿用按 session 注入的既有路径。`Some(_)` 的结果只会被该
    /// agent 自己的 subagent loop 认领，绝不注入父 session 的主 agent。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub result_type: String,
    pub command: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub success: bool,
    /// Wall-clock duration of the command in milliseconds. `None` for
    /// results produced before this field existed (older retained payloads
    /// replayed from history) or for subagent results pushed without timing.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// True when the command ran outside the OS sandbox (degrade / disabled).
    #[serde(default)]
    pub sandbox_bypassed: bool,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub sandbox_level: Option<String>,
}

impl BackgroundResult {
    /// Human-facing completion details shown by both live SSE delivery and
    /// retained snapshot recovery.
    pub(crate) fn format_completion_notification(&self) -> String {
        format!(
            "[Background task {} completed: {}]\ncommand: {}\nexit code: {}\nstdout:\n{}\nstderr:\n{}",
            self.task_id,
            if self.success { "SUCCESS" } else { "FAILED" },
            self.command,
            self.exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            self.stdout,
            self.stderr,
        )
    }
}

/// 采集「发起 background 命令的 agent」身份。
///
/// subagent（`depth > 0` 或绑定了 parent）拥有自己的结果；root（depth=0 且
/// 无 parent）返回 `None`，保持变更前的 session 级行为。
fn initiating_agent_id(agent: &crate::tools::context::AgentExecutionContext) -> Option<String> {
    if agent.depth > 0 || agent.parent_id.is_some() {
        Some(agent.agent_id.as_str().to_string())
    } else {
        None
    }
}

/// Delivery hook for completed results. When installed (daemon retained-queue
/// path), results go to the hook instead of the internal drain queue.
type ResultHook = Arc<dyn Fn(BackgroundResult) + Send + Sync>;

/// Manages background command execution and notification delivery.
pub struct BackgroundManager {
    results: Arc<Mutex<Vec<BackgroundResult>>>,
    /// Optional delivery hook; when set, completed results are delivered to
    /// the hook instead of the internal drain queue. std RwLock: set once at
    /// startup, read for a single clone per completion, never held across
    /// `.await`.
    result_hook: Arc<std::sync::RwLock<Option<ResultHook>>>,
    next_id: Arc<Mutex<u64>>,
    /// Shared with shell tools when attached via [`with_sandbox`](Self::with_sandbox).
    pub(crate) sandbox: Option<Arc<SandboxManager>>,
}

impl BackgroundManager {
    pub fn new() -> Self {
        Self {
            results: Arc::new(Mutex::new(Vec::new())),
            result_hook: Arc::new(std::sync::RwLock::new(None)),
            next_id: Arc::new(Mutex::new(1)),
            sandbox: None,
        }
    }

    /// Install a delivery hook for completed results. With a hook set,
    /// results are delivered to the hook instead of the internal drain queue
    /// (daemon retained-queue path); without a hook the CLI drain path is
    /// unchanged.
    pub fn set_result_hook(&self, hook: impl Fn(BackgroundResult) + Send + Sync + 'static) {
        *self
            .result_hook
            .write()
            .expect("background result hook lock poisoned") = Some(Arc::new(hook));
    }

    /// Deliver a completed result: to the installed hook if present, else
    /// onto the internal drain queue.
    async fn deliver_result(
        results: &Arc<Mutex<Vec<BackgroundResult>>>,
        hook_slot: &Arc<std::sync::RwLock<Option<ResultHook>>>,
        result: BackgroundResult,
    ) {
        let hook = hook_slot
            .read()
            .expect("background result hook lock poisoned")
            .clone();
        if let Some(hook) = hook {
            hook(result);
        } else {
            results.lock().await.push(result);
        }
    }

    /// Attach a sandbox manager so background spawns share shell isolation.
    pub fn with_sandbox(mut self, sandbox: Arc<SandboxManager>) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    /// Spawn a command in the background under the mode-linked sandbox policy.
    ///
    /// Returns the task_id immediately. Infrastructure HardFail is returned
    /// before the task is queued so callers never believe a denied spawn started.
    pub async fn spawn(
        &self,
        command: &str,
        timeout_secs: u64,
        mode: EffectiveMode,
        workdir: Option<&std::path::Path>,
    ) -> Result<String, ToolError> {
        self.spawn_for_session(command, timeout_secs, mode, workdir, None, None)
            .await
    }

    /// Spawn a command associated with a daemon session.
    ///
    /// Session-aware tool execution uses this entry point so retained results
    /// can be delivered only to the owning session. Library callers that do
    /// not have a session continue to use [`Self::spawn`].
    ///
    /// `agent_id` records the initiating subagent, letting its own loop claim
    /// the result instead of injecting it into the parent session's root agent.
    /// `None` means the root agent (or a context-free caller).
    pub async fn spawn_for_session(
        &self,
        command: &str,
        timeout_secs: u64,
        mode: EffectiveMode,
        workdir: Option<&std::path::Path>,
        session_id: Option<String>,
        agent_id: Option<String>,
    ) -> Result<String, ToolError> {
        let mut id_lock = self.next_id.lock().await;
        let task_id = format!("bg_{}", *id_lock);
        *id_lock += 1;
        drop(id_lock);

        let mut policy = resolve_for_context(mode, workdir, None);
        policy.profile.resources.max_wall_seconds = timeout_secs.max(300);

        let backend_name = self
            .sandbox
            .as_ref()
            .map(|sb| sb.status().backend_name.clone())
            .unwrap_or_else(|| "none".to_string());
        let hardware_enforced = self
            .sandbox
            .as_ref()
            .map(|sb| sb.status().is_hardware_enforced)
            .unwrap_or(false);

        // Resolve whether we will attempt sandbox or must degrade / hard-fail now.
        let mut start_bypassed = !policy.enabled;
        if policy.enabled && self.sandbox.is_none() {
            if !should_degrade_to_direct(policy.fail_mode) {
                return Err(sandbox_infra_tool_error(
                    "none",
                    "sandbox manager not attached",
                ));
            }
            start_bypassed = true;
        }

        let task_id_clone = task_id.clone();
        let session_id_clone = session_id.clone();
        let agent_id_clone = agent_id.clone();
        let command_clone = command.to_string();
        let results = self.results.clone();
        let result_hook = self.result_hook.clone();
        let sandbox = self.sandbox.clone();
        let profile = policy.profile.clone();
        let fail_mode = policy.fail_mode;
        let level = policy.level;
        let enabled = policy.enabled;
        let mode_str = mode.as_str().to_string();
        let level_str = level.as_str().to_string();
        let workdir_owned = workdir.map(|p| p.to_path_buf());

        tokio::spawn(async move {
            let timeout = std::time::Duration::from_secs(timeout_secs.max(300));
            let cmd_inner = command_clone.clone();
            let started_at = std::time::Instant::now();

            let run = async {
                // Prefer sandboxed execute when enabled and manager present.
                if enabled {
                    if let Some(ref sb) = sandbox {
                        match sb.execute(&cmd_inner, &profile).await {
                            Ok(out) => {
                                return background_from_sandbox(
                                    &task_id_clone,
                                    &cmd_inner,
                                    out,
                                    false,
                                    &mode_str,
                                    &level_str,
                                    session_id_clone.clone(),
                                    agent_id_clone.clone(),
                                    started_at.elapsed().as_millis() as u64,
                                );
                            }
                            Err(e) => {
                                if !should_degrade_to_direct(fail_mode) {
                                    return failed_result(
                                        &task_id_clone,
                                        &cmd_inner,
                                        format!(
                                            "sandbox unavailable ({}): {}",
                                            sb.status().backend_name,
                                            e
                                        ),
                                        false,
                                        &mode_str,
                                        &level_str,
                                        session_id_clone.clone(),
                                        agent_id_clone.clone(),
                                        started_at.elapsed().as_millis() as u64,
                                    );
                                }
                                tracing::warn!(
                                    command = %cmd_inner,
                                    backend = %sb.status().backend_name,
                                    error = %e,
                                    "Background sandbox failed; degrading to direct"
                                );
                            }
                        }
                    }
                }

                // Direct (disabled, degrade, or missing manager under degrade).
                let mut cmd = shell_command_captured(&cmd_inner);
                if let Some(ref dir) = workdir_owned {
                    cmd.current_dir(dir);
                }
                match cmd.output().await {
                    Ok(out) => BackgroundResult {
                        task_id: task_id_clone.clone(),
                        session_id: session_id_clone.clone(),
                        agent_id: agent_id_clone.clone(),
                        result_type: "command".to_string(),
                        command: cmd_inner.clone(),
                        stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                        stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                        exit_code: out.status.code(),
                        success: out.status.success(),
                        duration_ms: Some(started_at.elapsed().as_millis() as u64),
                        sandbox_bypassed: true,
                        permission_mode: Some(mode_str.clone()),
                        sandbox_level: Some(level_str.clone()),
                    },
                    Err(e) => failed_result(
                        &task_id_clone,
                        &cmd_inner,
                        format!("Failed to execute: {}", e),
                        true,
                        &mode_str,
                        &level_str,
                        session_id_clone.clone(),
                        agent_id_clone.clone(),
                        started_at.elapsed().as_millis() as u64,
                    ),
                }
            };

            // Silence unused warning when start_bypassed only used for future metadata.
            let _ = (start_bypassed, hardware_enforced, backend_name);

            let final_result = match tokio::time::timeout(timeout, run).await {
                Ok(r) => r,
                Err(_) => failed_result(
                    &task_id_clone,
                    &command_clone,
                    "Command timed out".to_string(),
                    start_bypassed,
                    &mode_str,
                    &level_str,
                    session_id_clone,
                    agent_id_clone,
                    started_at.elapsed().as_millis() as u64,
                ),
            };

            Self::deliver_result(&results, &result_hook, final_result).await;
        });

        Ok(task_id)
    }

    /// Push a subagent result into the completed queue (for background subagents).
    pub async fn push_subagent_result(&self, description: &str, stdout: &str, success: bool) {
        let mut id_lock = self.next_id.lock().await;
        let task_id = format!("subagent_{}", *id_lock);
        *id_lock += 1;
        drop(id_lock);

        Self::deliver_result(
            &self.results,
            &self.result_hook,
            BackgroundResult {
                task_id,
                session_id: None,
                agent_id: None,
                result_type: "subagent".to_string(),
                command: description.to_string(),
                stdout: stdout.to_string(),
                stderr: String::new(),
                exit_code: if success { Some(0) } else { Some(1) },
                success,
                duration_ms: None,
                sandbox_bypassed: false,
                permission_mode: None,
                sandbox_level: None,
            },
        )
        .await;
    }

    /// Drain all completed results from the queue.
    pub async fn drain_results(&self) -> Vec<BackgroundResult> {
        let mut results = self.results.lock().await;
        std::mem::take(&mut *results)
    }

    /// Check if any results are ready.
    pub async fn has_results(&self) -> bool {
        let results = self.results.lock().await;
        !results.is_empty()
    }

    /// Format results as a notification message for injection into the agent loop.
    pub fn format_notification(results: &[BackgroundResult]) -> Option<String> {
        if results.is_empty() {
            return None;
        }

        let mut lines = vec!["## Background Task Results\n".to_string()];
        for r in results {
            let status = if r.success { "SUCCESS" } else { "FAILED" };
            let output = if r.success { &r.stdout } else { &r.stderr };
            let bypass = if r.sandbox_bypassed {
                " [sandbox bypassed]"
            } else {
                ""
            };
            let truncated = if output.chars().count() > 2000 {
                let t: String = output.chars().take(2000).collect();
                format!("{}…", t)
            } else {
                output.clone()
            };
            lines.push(format!(
                "### {} [{}]{} (exit: {:?})\n```\n{}\n```",
                r.task_id, status, bypass, r.exit_code, truncated
            ));
        }
        Some(lines.join("\n"))
    }
}

#[allow(clippy::too_many_arguments)]
fn background_from_sandbox(
    task_id: &str,
    command: &str,
    out: SandboxOutput,
    bypassed: bool,
    mode: &str,
    level: &str,
    session_id: Option<String>,
    agent_id: Option<String>,
    duration_ms: u64,
) -> BackgroundResult {
    let success = out.exit_code == 0 && !out.killed_by_sandbox;
    let stderr = if out.killed_by_sandbox {
        format!("killed by sandbox\n{}", out.stderr)
    } else {
        out.stderr
    };
    BackgroundResult {
        task_id: task_id.to_string(),
        session_id,
        agent_id,
        result_type: "command".to_string(),
        command: command.to_string(),
        stdout: out.stdout,
        stderr,
        exit_code: Some(out.exit_code),
        success,
        duration_ms: Some(duration_ms),
        sandbox_bypassed: bypassed,
        permission_mode: Some(mode.to_string()),
        sandbox_level: Some(level.to_string()),
    }
}

/// A failed / non-executed background command: no stdout, no exit code, and
/// the failure reason on stderr. Shared by the sandbox-unavailable (HardFail),
/// spawn-failure and timeout paths so their shape stays identical.
#[allow(clippy::too_many_arguments)]
fn failed_result(
    task_id: &str,
    command: &str,
    stderr: String,
    sandbox_bypassed: bool,
    mode: &str,
    level: &str,
    session_id: Option<String>,
    agent_id: Option<String>,
    duration_ms: u64,
) -> BackgroundResult {
    BackgroundResult {
        task_id: task_id.to_string(),
        session_id,
        agent_id,
        result_type: "command".to_string(),
        command: command.to_string(),
        stdout: String::new(),
        stderr,
        exit_code: None,
        success: false,
        duration_ms: Some(duration_ms),
        sandbox_bypassed,
        permission_mode: Some(mode.to_string()),
        sandbox_level: Some(level.to_string()),
    }
}

impl Default for BackgroundManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Tool for running shell commands in the background.
pub struct BackgroundTool {
    manager: Arc<BackgroundManager>,
}

impl BackgroundTool {
    pub fn new(manager: Arc<BackgroundManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl Tool for BackgroundTool {
    fn name(&self) -> &str {
        "background"
    }

    fn description(&self) -> &str {
        "Run a shell command in the background. Returns a task_id immediately. \
         Results will be delivered when the command completes. \
         Use for long-running commands where you don't need the result right away. \
         Do NOT use this tool to poll subagent/task results — those are delivered automatically. \
         Uses the same sandbox policy as run_shell_command for the current permission mode."
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The shell command to run in the background"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Max execution time in seconds (default 300)",
                    "default": 300
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        self.run(input, EffectiveMode::default(), None, None, None)
            .await
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let agent_id = initiating_agent_id(context.agent);
        self.run(
            input,
            context.effective_mode,
            context.workdir,
            Some(context.agent.session_id.as_str()),
            agent_id.as_deref(),
        )
        .await
    }
}

impl BackgroundTool {
    /// Runs the background tool body, threading the caller's session and the
    /// initiating agent (if any) into the spawned task's result.
    async fn run(
        &self,
        input: serde_json::Value,
        mode: EffectiveMode,
        workdir: Option<&std::path::Path>,
        session_id: Option<&str>,
        agent_id: Option<&str>,
    ) -> Result<ToolOutput, ToolError> {
        let command = input["command"].as_str().unwrap_or("");
        if command.is_empty() {
            return Err(ToolError {
                message: "command is required".to_string(),
                code: Some("missing_parameter".to_string()),
                exit_code: None,
            });
        }
        let timeout = input["timeout_secs"]
            .as_u64()
            .unwrap_or(super::DEFAULT_BACKGROUND_TIMEOUT_SECS);

        let policy = resolve_for_context(mode, workdir, None);
        let backend_name = self
            .manager
            .sandbox
            .as_ref()
            .map(|sb| sb.status().backend_name.clone())
            .unwrap_or_else(|| "none".to_string());
        let hardware = self
            .manager
            .sandbox
            .as_ref()
            .map(|sb| sb.status().is_hardware_enforced)
            .unwrap_or(false);

        // Pre-check HardFail when no sandbox manager and enabled (spawn also checks).
        let task_id = self
            .manager
            .spawn_for_session(
                command,
                timeout,
                mode,
                workdir,
                session_id.map(str::to_string),
                agent_id.map(str::to_string),
            )
            .await?;

        // At accept time we do not yet know if runtime will degrade; mark intent.
        let bypassed = !policy.enabled
            || self.manager.sandbox.is_none() && should_degrade_to_direct(policy.fail_mode);
        let metadata = sandbox_metadata(
            mode,
            policy.level,
            &backend_name,
            bypassed,
            hardware && !bypassed,
            policy.fail_mode,
        );

        Ok(ToolOutput {
            output_type: "json".to_string(),
            content: serde_json::json!({
                "success": true,
                "task_id": task_id,
                "message": format!(
                    "Background task '{}' started. Results will be delivered when ready.",
                    task_id
                )
            })
            .to_string(),
            metadata,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::context::{AgentExecutionContext, SessionId, ToolInvocationId};
    use serde_json::json;

    async fn wait_for_result(manager: &BackgroundManager) -> BackgroundResult {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(result) = manager.drain_results().await.into_iter().next() {
                    return result;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background command should complete")
    }

    #[tokio::test]
    async fn normal_without_sandbox_hard_fails() {
        let mgr = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(mgr);
        let err = tool
            .execute(json!({"command": "echo hi"}))
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("sandbox_spawn_failed"));
    }

    #[tokio::test]
    async fn yolo_without_sandbox_starts() {
        let mgr = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(mgr);
        let root = AgentExecutionContext::root(SessionId::new("test-session"));
        let ctx = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };
        let out = tool
            .execute_with_context(&ctx, json!({"command": "echo hi"}))
            .await
            .expect("yolo should allow degrade");
        assert_eq!(
            out.metadata
                .get("sandbox_bypassed")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[tokio::test]
    async fn legacy_four_argument_spawn_remains_source_compatible() {
        let manager = BackgroundManager::new();

        let task_id = manager
            .spawn("true", 300, EffectiveMode::Yolo, None)
            .await
            .expect("legacy spawn call should compile and start");

        assert_eq!(task_id, "bg_1");
    }

    /// A contextual background command must retain its originating session
    /// through asynchronous completion delivery.
    #[tokio::test]
    async fn contextual_execution_scopes_result_to_originating_session() {
        let manager = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(manager.clone());
        let root = AgentExecutionContext::root(SessionId::new("session-a"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };

        tool.execute_with_context(&context, json!({"command": "echo hi"}))
            .await
            .expect("background command should start");

        let result = wait_for_result(&manager).await;
        assert_eq!(result.session_id.as_deref(), Some("session-a"));
    }

    /// Completed command results carry a wall-clock duration so frontends can
    /// show "ran for N s" on the receipt (subagent pushes stay untimed).
    #[tokio::test]
    async fn completed_result_carries_wall_clock_duration() {
        let manager = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(manager.clone());
        let root = AgentExecutionContext::root(SessionId::new("session-timed"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };

        tool.execute_with_context(&context, json!({"command": "sleep 0.2"}))
            .await
            .expect("background command should start");

        let result = wait_for_result(&manager).await;
        // `sleep 0.2` must take at least 200ms; allow generous headroom for
        // process spawn on slow CI but never accept an untimed (None) result.
        let duration = result.duration_ms.expect("command result should be timed");
        assert!(duration >= 150, "duration too short: {duration}ms");
    }

    /// Context-free calls deliberately leave completed results unscoped.
    #[tokio::test]
    async fn context_free_execution_leaves_result_unscoped() {
        let manager =
            Arc::new(BackgroundManager::new().with_sandbox(Arc::new(SandboxManager::new())));
        let tool = BackgroundTool::new(manager.clone());

        tool.execute(json!({"command": "echo hi"}))
            .await
            .expect("background command should start");

        let result = wait_for_result(&manager).await;
        assert_eq!(result.session_id, None);
    }

    /// With a result hook installed (daemon retained-queue path), completed
    /// results are delivered to the hook instead of the internal drain queue.
    #[tokio::test]
    async fn result_hook_receives_results_instead_of_drain_queue() {
        let mgr = BackgroundManager::new();
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let received_in_hook = received.clone();
        mgr.set_result_hook(move |result| {
            received_in_hook
                .lock()
                .expect("received lock poisoned")
                .push(result);
        });
        mgr.push_subagent_result("desc", "out", true).await;
        {
            let got = received.lock().expect("received lock poisoned");
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].result_type, "subagent");
        }
        assert!(mgr.drain_results().await.is_empty());
    }

    /// Without a hook the CLI drain path is unchanged.
    #[tokio::test]
    async fn results_still_queue_without_hook() {
        let mgr = BackgroundManager::new();
        mgr.push_subagent_result("desc", "out", true).await;
        assert_eq!(mgr.drain_results().await.len(), 1);
    }

    /// 旧记录（无 `agent_id` 字段）必须仍可反序列化，并被视为 root 结果。
    #[test]
    fn legacy_serialized_result_without_agent_id_is_root_owned() {
        let json = r#"{
            "task_id": "bg_1",
            "session_id": "session-a",
            "result_type": "command",
            "command": "true",
            "stdout": "ok",
            "stderr": "",
            "exit_code": 0,
            "success": true
        }"#;
        let result: BackgroundResult =
            serde_json::from_str(json).expect("legacy result must still deserialize");
        assert_eq!(result.agent_id, None);
        assert_eq!(result.session_id.as_deref(), Some("session-a"));
    }

    /// root 归属的结果不序列化 `agent_id` 字段（线上格式与变更前一致）。
    #[test]
    fn root_owned_result_omits_agent_id_on_the_wire() {
        let mut result = BackgroundResult {
            task_id: "bg_1".to_string(),
            session_id: Some("session-a".to_string()),
            agent_id: None,
            result_type: "command".to_string(),
            command: "true".to_string(),
            stdout: String::new(),
            stderr: String::new(),
            exit_code: Some(0),
            success: true,
            duration_ms: None,
            sandbox_bypassed: false,
            permission_mode: None,
            sandbox_level: None,
        };
        assert!(!serde_json::to_string(&result)
            .expect("serialize")
            .contains("agent_id"));
        result.agent_id = Some("child-1".to_string());
        assert!(serde_json::to_string(&result)
            .expect("serialize")
            .contains("\"agent_id\":\"child-1\""));
    }

    /// subagent 上下文启动的后台命令，其结果携带发起者 agent_id。
    #[tokio::test]
    async fn subagent_context_result_carries_initiating_agent_id() {
        let manager = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(manager.clone());
        let root = AgentExecutionContext::root(SessionId::new("session-a"));
        let child = root.child(crate::tools::context::AgentId::new("child-1"));
        let context = ToolContext {
            agent: &child,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };

        tool.execute_with_context(&context, json!({"command": "echo hi"}))
            .await
            .expect("background command should start");

        let result = wait_for_result(&manager).await;
        assert_eq!(result.session_id.as_deref(), Some("session-a"));
        assert_eq!(result.agent_id.as_deref(), Some("child-1"));
    }

    /// root 上下文（depth=0, parent_id=None）的结果 agent_id 为 None。
    #[tokio::test]
    async fn root_context_result_has_no_agent_id() {
        let manager = Arc::new(BackgroundManager::new());
        let tool = BackgroundTool::new(manager.clone());
        let root = AgentExecutionContext::root(SessionId::new("session-root"));
        let context = ToolContext {
            agent: &root,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };

        tool.execute_with_context(&context, json!({"command": "echo hi"}))
            .await
            .expect("background command should start");

        let result = wait_for_result(&manager).await;
        assert_eq!(result.agent_id, None);
    }
}
