//! Execute Command Tool — runs shell commands with sandbox isolation.

use crate::sandbox::{shell_command_captured, EffectiveMode, SandboxManager};
use crate::tools::context::ToolContext;
use crate::tools::execution::sandbox_exec::{
    resolve_for_context, sandbox_infra_tool_error, sandbox_metadata, should_degrade_to_direct,
};
use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use std::sync::{Arc, Mutex};

/// Handle to the process group of a running shell command, shared between the
/// trusted caller that owns the deadline and this tool.
///
/// # Why it exists
///
/// `kill_on_drop` only reaches the *direct* child (`sh`, or the sandbox
/// wrapper). The command the caller actually asked for is usually a
/// grandchild, so dropping a timed-out future leaves it running reparented to
/// PID 1. Callers that own an outer deadline (the daemon's automation
/// precheck) install a slot via [`scope_process_group`]; the tool then:
///
/// - puts the direct spawn in its own process group (`process_group(0)`), and
/// - reports the spawned PGID here (Unix: the child pid *is* the PGID because
///   every sandbox backend already sets `process_group(0)`),
///
/// so the caller can `kill(-pgid, SIGKILL)` the whole tree when its deadline
/// fires. Captured output keeps the slot alive until stdout/stderr reach EOF:
/// reaping only the direct child is not proof that its descendants exited.
/// Before disarming, the slot checks that the group no longer exists rather
/// than retaining ownership of a potentially reusable PGID.
///
/// Nothing is armed unless a caller explicitly scopes a slot, so the ordinary
/// `run_shell_command` path is behaviourally unchanged.
#[derive(Clone, Default)]
pub struct ProcessGroupSlot(Arc<Mutex<Option<i32>>>);

/// The actual result of requesting command-tree termination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessTreeTermination {
    NotSpawned,
    Signalled(String),
    NotRunning(String),
    Failed(String),
}

impl ProcessGroupSlot {
    /// Record the PGID of the just-spawned child (`pid` is the PGID on Unix).
    fn record(&self, pid: u32) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(pid as i32);
    }

    /// Disarm after captured execution has finished only when this process
    /// group is actually gone. A reaped direct child may leave descendants
    /// holding stdout/stderr open, which the outer deadline must still kill.
    /// Checking liveness while holding the slot lock prevents the normal
    /// completion path from racing the deadline between its check and signal.
    fn clear_if_not_running(&self) {
        let mut slot = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(pgid) = *slot else { return };
        #[cfg(unix)]
        // SAFETY: signal 0 only probes existence and delivers no signal. A
        // failed probe disarms without attempting a destructive group kill.
        if unsafe { libc::kill(-pgid, 0) } != 0 {
            *slot = None;
        }
        #[cfg(not(unix))]
        {
            let _ = pgid;
            *slot = None;
        }
    }

    /// Signal the whole process group and report the actual OS outcome. A
    /// successful signal is not confirmation that every member has exited.
    /// `NotSpawned` means no PGID remains to manage (for example, guardian
    /// denial, hook block, timeout before spawn, or a fully reaped group).
    pub fn terminate(&self) -> ProcessTreeTermination {
        let Some(pgid) = self.0.lock().unwrap_or_else(|p| p.into_inner()).take() else {
            return ProcessTreeTermination::NotSpawned;
        };
        #[cfg(unix)]
        {
            match crate::tools::execution::background::kill_process_group(pgid) {
                Ok(()) => ProcessTreeTermination::Signalled(format!("process group {pgid}")),
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {
                    ProcessTreeTermination::NotRunning(format!("process group {pgid}"))
                }
                Err(error) => {
                    ProcessTreeTermination::Failed(format!("process group {pgid}: {error}"))
                }
            }
        }
        // Windows process-tree cleanup is intentionally deferred. Dropping the
        // child still requests direct-child termination through kill_on_drop,
        // but descendants may survive; never claim the tree was terminated.
        #[cfg(not(unix))]
        {
            ProcessTreeTermination::Failed(format!(
                "process {pgid}: Windows process-tree cleanup unsupported; only direct-child termination requested"
            ))
        }
    }

    /// The PGID recorded so far, without terminating anything.
    #[cfg(test)]
    pub(crate) fn peek(&self) -> Option<i32> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

tokio::task_local! {
    /// Process-group slot for the in-flight shell call, set only by trusted
    /// callers through [`scope_process_group`].
    static PROCESS_GROUP_SLOT: ProcessGroupSlot;
}

/// Run `future` with `slot` installed as the process-group boundary for every
/// `run_shell_command` spawn it performs.
///
/// This task-local is scoped to the current future. It does not automatically
/// propagate through `tokio::spawn`; a moved execution must explicitly carry
/// the slot into the spawned future.
pub fn scope_process_group<F: std::future::Future>(
    slot: ProcessGroupSlot,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    PROCESS_GROUP_SLOT.scope(slot, future)
}

/// The slot installed for the current call, if the caller asked for one.
fn current_process_group_slot() -> Option<ProcessGroupSlot> {
    PROCESS_GROUP_SLOT.try_with(Clone::clone).ok()
}

/// Install a test process-group outcome through the same task-local boundary
/// used by the production shell tool.
#[cfg(test)]
pub(crate) fn record_scoped_process_group_for_test(pgid: i32) {
    current_process_group_slot()
        .expect("test must run inside scope_process_group")
        .record(pgid as u32);
}

pub struct RunShellCommandTool {
    sandbox: Option<std::sync::Arc<SandboxManager>>,
}

/// Combine stdout and stderr for successful commands so tools that report
/// results on stderr (e.g. `python -m unittest`) are still visible to the
/// model without a follow-up retry command.
fn combine_output(stdout: String, stderr: String) -> String {
    if stderr.trim().is_empty() {
        return stdout;
    }
    if stdout.trim().is_empty() {
        return stderr;
    }
    if stdout.ends_with('\n') {
        format!("{}{}", stdout, stderr)
    } else {
        format!("{}\n{}", stdout, stderr)
    }
}

impl RunShellCommandTool {
    pub fn new() -> Self {
        Self { sandbox: None }
    }

    /// Create with sandbox enabled.
    pub fn with_sandbox(sandbox: std::sync::Arc<SandboxManager>) -> Self {
        Self {
            sandbox: Some(sandbox),
        }
    }
}

impl Default for RunShellCommandTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for RunShellCommandTool {
    fn name(&self) -> &str {
        "run_shell_command"
    }

    fn description(&self) -> &str {
        "Execute a shell command and block until it completes or times out (sandboxed when available). This is the default for one-shot commands, including long-running ones (builds, tests, sleep, watches) — set timeout (seconds, default 120) for commands that may exceed it. The effective limit is your timeout plus a 30s buffer, never below 120s. Returns full stdout on success; returns an error on non-zero exit or timeout. Alternatives: background when you do not need the result right away (it runs in parallel and notifies you on completion); start_shell_session when you must write to stdin or read output incrementally."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Command to execute"
                },
                "timeout": {
                    "type": "integer",
                    "description": "Timeout in seconds (default 120); the effective limit adds a 30s buffer and is never below 120s"
                }
            },
            "required": ["command"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let command = input["command"].as_str().ok_or_else(|| ToolError {
            message: "command is required".to_string(),
            code: Some("missing_parameter".to_string()),
            exit_code: None,
        })?;
        let user_timeout =
            crate::agent::runtime::timeout::run_shell_command_limit_secs(input["timeout"].as_u64());
        self.run(command, user_timeout, None, EffectiveMode::default())
            .await
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let command = input["command"].as_str().ok_or_else(|| ToolError {
            message: "command is required".to_string(),
            code: Some("missing_parameter".to_string()),
            exit_code: None,
        })?;
        let user_timeout =
            crate::agent::runtime::timeout::run_shell_command_limit_secs(input["timeout"].as_u64());
        self.run(
            command,
            user_timeout,
            context.workdir,
            context.effective_mode,
        )
        .await
    }
}

impl RunShellCommandTool {
    /// Core execution: resolve mode policy, sandbox first, HardFail vs Degrade.
    /// `workdir` overrides the process cwd (s12 worktree isolation).
    async fn run(
        &self,
        command: &str,
        user_timeout: u64,
        workdir: Option<&std::path::Path>,
        mode: EffectiveMode,
    ) -> Result<ToolOutput, ToolError> {
        let mut policy = resolve_for_context(mode, workdir, None);
        policy.profile.resources.max_wall_seconds = user_timeout;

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

        // Attempt sandboxed execution when manager present and sandbox enabled.
        if policy.enabled {
            if let Some(ref sb) = self.sandbox {
                // Every sandbox backend spawns with `process_group(0)` on Unix,
                // so the child pid *is* the PGID and one `kill(-pgid)` reaches
                // the whole tree. Reporting it is opt-in (`execute_with_pid`
                // with `None` is exactly `execute`), so nothing changes for
                // ordinary agent calls.
                let pg_slot = current_process_group_slot();
                // The closure borrows `slot`, which outlives this call.
                let record = |pid: u32| {
                    if let Some(slot) = &pg_slot {
                        slot.record(pid);
                    }
                };
                let on_spawn: &(dyn Fn(u32) + Send + Sync) = &record;
                match sb
                    .execute_with_pid(command, &policy.profile, pg_slot.as_ref().map(|_| on_spawn))
                    .await
                {
                    Ok(output) => {
                        // EOF and the direct child's status do not prove that
                        // every descendant exited; disarm only if none remain.
                        if let Some(slot) = &pg_slot {
                            slot.clear_if_not_running();
                        }
                        if output.killed_by_sandbox {
                            return Err(ToolError::with_exit_code(
                                format!(
                                    "command killed by sandbox ({})\nstdout:\n{}\nstderr:\n{}",
                                    sb.status().backend_name,
                                    output.stdout,
                                    output.stderr
                                ),
                                "sandbox_killed",
                                output.exit_code,
                            ));
                        }
                        if output.exit_code != 0 {
                            return Err(ToolError::with_exit_code(
                                format!(
                                    "exit code: {}\nstdout:\n{}\nstderr:\n{}",
                                    output.exit_code, output.stdout, output.stderr
                                ),
                                "non_zero_exit",
                                output.exit_code,
                            ));
                        }
                        let mut metadata = sandbox_metadata(
                            mode,
                            policy.level,
                            &sb.status().backend_name,
                            false,
                            sb.status().is_hardware_enforced,
                            policy.fail_mode,
                        );
                        metadata
                            .insert("exit_code".to_string(), serde_json::json!(output.exit_code));
                        return Ok(ToolOutput {
                            output_type: "text".to_string(),
                            content: combine_output(output.stdout, output.stderr),
                            metadata,
                        });
                    }
                    Err(e) => {
                        if !should_degrade_to_direct(policy.fail_mode) {
                            return Err(sandbox_infra_tool_error(&sb.status().backend_name, e));
                        }
                        tracing::warn!(
                            command = %command,
                            backend = %sb.status().backend_name,
                            error = %e,
                            "Sandbox execution failed; degrading to direct (captured stdio)"
                        );
                    }
                }
            } else {
                // No manager installed: treat as infrastructure missing.
                if !should_degrade_to_direct(policy.fail_mode) {
                    return Err(sandbox_infra_tool_error(
                        "none",
                        "sandbox manager not attached",
                    ));
                }
            }
        }

        // Direct execution (settings disabled, DegradeWithMark, or missing manager under degrade).
        let bypassed = true;
        let metadata = sandbox_metadata(
            mode,
            policy.level,
            &backend_name,
            bypassed,
            hardware_enforced && !bypassed,
            policy.fail_mode,
        );

        // `spawn()` + `wait_with_output()` is what `output()` does internally
        // (same piped stdio, same capture); splitting it is the only way to
        // learn the PGID before waiting. Only a caller that owns an outer
        // deadline (the automation precheck) takes that path.
        let pg_slot = current_process_group_slot();
        let output = match pg_slot {
            Some(slot) => {
                let mut cmd = shell_command_captured(command);
                if let Some(dir) = workdir {
                    cmd.current_dir(dir);
                }
                // Isolated process group so one `kill(-pgid)` reaches the whole
                // tree. Ordinary agent calls keep inheriting the daemon's
                // process group (terminal signal delivery stays as before).
                #[cfg(unix)]
                cmd.process_group(0);
                #[cfg(not(unix))]
                let _ = &slot;

                tokio::time::timeout(std::time::Duration::from_secs(user_timeout), async move {
                    let child = cmd.spawn()?;
                    if let Some(pid) = child.id() {
                        slot.record(pid);
                    }
                    let out = child.wait_with_output().await?;
                    // As above, preserve the group if descendants outlived the
                    // direct child and still need deadline management.
                    slot.clear_if_not_running();
                    Ok(out)
                })
                .await
            }
            None => {
                let mut cmd = shell_command_captured(command);
                if let Some(dir) = workdir {
                    cmd.current_dir(dir);
                }
                tokio::time::timeout(std::time::Duration::from_secs(user_timeout), cmd.output())
                    .await
            }
        };

        match output {
            Ok(Ok(result)) => {
                let stdout = String::from_utf8_lossy(&result.stdout).to_string();
                let stderr = String::from_utf8_lossy(&result.stderr).to_string();
                let exit_code = result.status.code().unwrap_or(-1);
                if !result.status.success() {
                    return Err(ToolError::with_exit_code(
                        format!(
                            "exit code: {}\nstdout:\n{}\nstderr:\n{}",
                            result.status, stdout, stderr
                        ),
                        "non_zero_exit",
                        exit_code,
                    ));
                }
                let mut metadata = metadata;
                metadata.insert("exit_code".to_string(), serde_json::json!(exit_code));
                Ok(ToolOutput {
                    output_type: "text".to_string(),
                    content: combine_output(stdout, stderr),
                    metadata,
                })
            }
            Ok(Err(e)) => Err(ToolError {
                message: format!("Failed to execute command: {}", e),
                code: Some("execution_error".to_string()),
                exit_code: None,
            }),
            Err(_) => Err(ToolError {
                message: format!(
                    "Command timed out after {}s (limit {}s). If it needs longer, retry with a larger timeout (e.g. timeout: {}), or use background / start_shell_session for long-running commands.",
                    user_timeout,
                    user_timeout,
                    user_timeout * 2
                ),
                code: Some("timeout".to_string()),
                exit_code: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::context::{AgentExecutionContext, SessionId, ToolInvocationId};
    use serde_json::json;

    #[test]
    fn combine_output_includes_stderr_when_present() {
        assert_eq!(combine_output("out\n".into(), "".into()), "out\n");
        assert_eq!(combine_output("out".into(), "err".into()), "out\nerr");
        assert_eq!(combine_output("".into(), "err".into()), "err");
    }

    #[tokio::test]
    async fn normal_without_sandbox_manager_hard_fails() {
        let tool = RunShellCommandTool::new();
        let err = tool
            .execute(json!({"command": "echo hi"}))
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("sandbox_spawn_failed"));
    }

    #[tokio::test]
    async fn yolo_without_sandbox_manager_degrades() {
        let tool = RunShellCommandTool::new();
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
            .expect("yolo should degrade to direct");
        assert_eq!(
            out.metadata
                .get("sandbox_bypassed")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            out.metadata.get("permission_mode").and_then(|v| v.as_str()),
            Some("yolo")
        );
    }

    /// Yolo degrades to the direct path, so this is the direct spawn under a
    /// real `ProcessGroupSlot`.
    fn direct_context(root: &AgentExecutionContext) -> ToolContext<'_> {
        ToolContext {
            agent: root,
            invocation_id: ToolInvocationId::new("inv"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        }
    }

    /// A scoped slot makes the direct spawn join its *own* process group (so
    /// `kill(-pgid)` is meaningful) and report that PGID. Once the whole group
    /// has been reaped, the slot disarms without sending a signal.
    #[cfg(unix)]
    #[tokio::test]
    async fn scoped_slot_records_the_spawned_process_group() {
        let tool = RunShellCommandTool::new();
        let root = AgentExecutionContext::root(SessionId::new("test-session"));
        let ctx = direct_context(&root);
        let slot = ProcessGroupSlot::default();
        let out = scope_process_group(
            slot.clone(),
            tool.execute_with_context(&ctx, json!({"command": "echo hi"})),
        )
        .await
        .expect("yolo should degrade to direct");
        assert_eq!(out.content.trim(), "hi");
        assert_eq!(
            slot.terminate(),
            ProcessTreeTermination::NotSpawned,
            "a reaped command must leave no PGID in the slot"
        );
    }

    /// Without a scoped slot the direct spawn keeps the inherited process
    /// group (no isolation, no reporting) — the ordinary agent path.
    #[cfg(unix)]
    #[tokio::test]
    async fn unscoped_direct_spawn_reports_no_process_group() {
        let tool = RunShellCommandTool::new();
        let root = AgentExecutionContext::root(SessionId::new("test-session"));
        let ctx = direct_context(&root);
        tool.execute_with_context(&ctx, json!({"command": "echo hi"}))
            .await
            .expect("yolo should degrade to direct");
        assert!(
            current_process_group_slot().is_none(),
            "no slot may be installed outside scope_process_group"
        );
    }

    /// A cancelled direct spawn must leave a *live, self-owned* process group
    /// behind so the caller can kill the whole tree.
    ///
    /// Both halves matter. Without `process_group(0)` the shell inherits our
    /// pgid, so `kill(-pgid)` is a no-op and the worker survives — but the
    /// direct child is already gone by then (`kill_on_drop`), so a naive
    /// `pgid != getpgrp()` comparison passes vacuously. Observing a real
    /// *survivor* in that group is what makes this a real check.
    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_direct_spawn_owns_a_live_process_group() {
        let tool = RunShellCommandTool::new();
        let root = AgentExecutionContext::root(SessionId::new("test-session"));
        let ctx = direct_context(&root);
        let slot = ProcessGroupSlot::default();
        // `sh` stays alive in `wait`, and the worker is a real child in the
        // same process group.
        let worker_file =
            std::env::temp_dir().join(format!("wgenty-rsc-worker-{}.pid", std::process::id()));
        let command = format!("sleep 30 & echo $! > '{}'; wait", worker_file.display());
        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            scope_process_group(
                slot.clone(),
                tool.execute_with_context(&ctx, json!({"command": command})),
            ),
        )
        .await;
        assert!(
            outcome.is_err(),
            "the command must still be running when the deadline fires"
        );
        let pgid = slot
            .peek()
            .expect("a cancelled spawn must leave its PGID for the caller to kill");

        // SAFETY: `getpgid`/`getpgrp` only read kernel process state.
        let own_pgrp = unsafe { libc::getpgrp() };
        assert_ne!(
            pgid, own_pgrp,
            "the precheck spawn must not share the daemon's process group, \
             otherwise killing it would hit unrelated work"
        );
        // The surviving worker must actually be a member of that group.
        let worker: i32 = std::fs::read_to_string(&worker_file)
            .expect("worker pid file")
            .trim()
            .parse()
            .expect("worker pid");
        assert_eq!(
            // SAFETY: read-only kernel query.
            unsafe { libc::getpgid(worker) },
            pgid,
            "the surviving worker must belong to the spawned process group"
        );

        // Now the group kill must reach the whole tree.
        assert_eq!(
            slot.terminate(),
            ProcessTreeTermination::Signalled(format!("process group {pgid}"))
        );
        let _ = std::fs::remove_file(&worker_file);
    }
}
