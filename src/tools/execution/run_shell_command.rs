//! Execute Command Tool — runs shell commands with sandbox isolation.

use crate::rtk::execute::CompactOutcome;
use crate::rtk::recall::{RecallConfig, RecallStore};
use crate::rtk::result::RawCommandOutput;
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

/// A signal-0 probe may disarm only when the OS says the group does not exist.
/// Permission and other probe failures are inconclusive and must not disarm.
#[cfg(unix)]
fn process_group_probe_allows_clear(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESRCH)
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
        // SAFETY: signal 0 only probes existence and delivers no signal. Only
        // ESRCH proves absence; EPERM and other failures must retain the slot.
        if unsafe { libc::kill(-pgid, 0) } != 0
            && process_group_probe_allows_clear(&std::io::Error::last_os_error())
        {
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
    rtk: crate::config::RtkSettings,
    recall: Option<Arc<RecallStore>>,
    guardian: crate::runtime::guardian::Guardian,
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
        Self {
            sandbox: None,
            rtk: crate::config::RtkSettings::default(),
            recall: None,
            guardian: crate::runtime::guardian::Guardian::default(),
        }
    }

    /// Create with sandbox enabled.
    pub fn with_sandbox(sandbox: std::sync::Arc<SandboxManager>) -> Self {
        Self {
            sandbox: Some(sandbox),
            ..Self::new()
        }
    }

    /// Enable or configure native RTK filtering.
    pub fn with_rtk(mut self, settings: crate::config::RtkSettings) -> Self {
        self.rtk = settings;
        self
    }

    /// Use the user's configured Guardian policy when validating plan
    /// adjustments. The default is the standard Guardian configuration.
    pub fn with_guardian(mut self, guardian: crate::runtime::guardian::Guardian) -> Self {
        self.guardian = guardian;
        self
    }

    /// Bind the project-local original-output recall store.
    pub fn with_rtk_recall(mut self, project_root: impl AsRef<std::path::Path>) -> Self {
        self.recall = Some(Arc::new(RecallStore::new(
            project_root,
            RecallConfig::from(&self.rtk.recall),
        )));
        self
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

    fn is_read_only_call(&self, args: &serde_json::Value) -> bool {
        args.get("command")
            .and_then(serde_json::Value::as_str)
            .is_some_and(crate::permissions::is_read_only_shell_command)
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
        self.run(
            command,
            user_timeout,
            None,
            EffectiveMode::default(),
            None,
            None,
        )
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
            Some(context.agent.session_id.as_str()),
            Some(context.invocation_id.as_str()),
        )
        .await
    }
}

impl RunShellCommandTool {
    /// Select a compact output only when native RTK is enabled and the
    /// conservative planner recognizes the command. `None` means the original
    /// output path applies unchanged.
    fn select_output(
        &self,
        plan: Option<&crate::rtk::plan::ExecutionPlan>,
        raw: RawCommandOutput,
        session_id: Option<&str>,
        invocation_id: Option<&str>,
    ) -> Option<CompactOutcome> {
        let plan = plan?;
        Some(crate::rtk::execute::compact_output_with_metrics(
            plan,
            raw,
            self.recall.as_deref(),
            session_id.unwrap_or("local"),
            invocation_id.unwrap_or(""),
            Some(crate::rtk::metrics::global_metrics().as_ref()),
        ))
    }

    /// Build the execution plan once and reject any adjustment that fails the
    /// final safety gate. The optional Cargo diagnostic flag is never applied
    /// unless both the original and final commands pass Guardian risk review.
    fn prepare_plan(&self, command: &str) -> Option<crate::rtk::plan::ExecutionPlan> {
        if !self.rtk.enabled {
            return None;
        }
        let plan = crate::rtk::plan::validate_plan(&crate::rtk::plan::plan(command)?)?;
        if plan.adjusted
            && !self
                .guardian
                .check("run_shell_command", &plan.final_command)
                .allowed
        {
            return None;
        }
        Some(plan)
    }

    /// Core execution: resolve mode policy, sandbox first, HardFail vs Degrade.
    /// `workdir` overrides the process cwd (s12 worktree isolation).
    async fn run(
        &self,
        command: &str,
        user_timeout: u64,
        workdir: Option<&std::path::Path>,
        mode: EffectiveMode,
        session_id: Option<&str>,
        invocation_id: Option<&str>,
    ) -> Result<ToolOutput, ToolError> {
        let rtk_plan = self.prepare_plan(command);
        let exec_command = rtk_plan
            .as_ref()
            .map(|plan| plan.final_command.clone())
            .unwrap_or_else(|| command.to_string());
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
                    .execute_with_pid(
                        &exec_command,
                        &policy.profile,
                        pg_slot.as_ref().map(|_| on_spawn),
                    )
                    .await
                {
                    Ok(output) => {
                        // EOF and the direct child's status do not prove that
                        // every descendant exited; disarm only if none remain.
                        if let Some(slot) = &pg_slot {
                            slot.clear_if_not_running();
                        }
                        if output.killed_by_sandbox {
                            let raw = RawCommandOutput::new(
                                output.stdout.clone(),
                                output.stderr.clone(),
                                output.exit_code,
                            );
                            let message = match self.select_output(
                                rtk_plan.as_ref(),
                                raw,
                                session_id,
                                invocation_id,
                            ) {
                                Some(outcome) if outcome.filtered() => {
                                    let hint = outcome.recall_hint().unwrap_or_default();
                                    format!(
                                        "command killed by sandbox ({})\n{}{}",
                                        sb.status().backend_name,
                                        outcome.content(),
                                        hint
                                    )
                                }
                                _ => format!(
                                    "command killed by sandbox ({})\nstdout:\n{}\nstderr:\n{}",
                                    sb.status().backend_name,
                                    output.stdout,
                                    output.stderr
                                ),
                            };
                            return Err(ToolError::with_exit_code(
                                message,
                                "sandbox_killed",
                                output.exit_code,
                            ));
                        }
                        if output.exit_code != 0 {
                            let raw = RawCommandOutput::new(
                                output.stdout.clone(),
                                output.stderr.clone(),
                                output.exit_code,
                            );
                            let message = match self.select_output(
                                rtk_plan.as_ref(),
                                raw,
                                session_id,
                                invocation_id,
                            ) {
                                Some(outcome) if outcome.filtered() => {
                                    let hint = outcome.recall_hint().unwrap_or_default();
                                    format!(
                                        "exit code: {}\n{}{}",
                                        output.exit_code,
                                        outcome.content(),
                                        hint
                                    )
                                }
                                _ => format!(
                                    "exit code: {}\nstdout:\n{}\nstderr:\n{}",
                                    output.exit_code, output.stdout, output.stderr
                                ),
                            };
                            return Err(ToolError::with_exit_code(
                                message,
                                "non_zero_exit",
                                output.exit_code,
                            ));
                        }
                        let raw = RawCommandOutput::new(
                            output.stdout.clone(),
                            output.stderr.clone(),
                            output.exit_code,
                        );
                        let (content, rtk_metadata) = match self.select_output(
                            rtk_plan.as_ref(),
                            raw,
                            session_id,
                            invocation_id,
                        ) {
                            Some(outcome) => {
                                let mut content = outcome.content();
                                if let Some(hint) = outcome.recall_hint() {
                                    if !content.is_empty() && !content.ends_with('\n') {
                                        content.push('\n');
                                    }
                                    content.push_str(&hint);
                                }
                                (content, outcome.metadata())
                            }
                            None => (
                                combine_output(output.stdout, output.stderr),
                                Default::default(),
                            ),
                        };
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
                        metadata.extend(rtk_metadata);
                        return Ok(ToolOutput {
                            output_type: "text".to_string(),
                            content,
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
                let mut cmd = shell_command_captured(&exec_command);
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
                let mut cmd = shell_command_captured(&exec_command);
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
                    let raw = RawCommandOutput::new(stdout.clone(), stderr.clone(), exit_code);
                    let message = match self.select_output(
                        rtk_plan.as_ref(),
                        raw,
                        session_id,
                        invocation_id,
                    ) {
                        Some(outcome) if outcome.filtered() => {
                            let hint = outcome.recall_hint().unwrap_or_default();
                            format!("exit code: {}\n{}{}", result.status, outcome.content(), hint)
                        }
                        _ => format!(
                            "exit code: {}\nstdout:\n{}\nstderr:\n{}",
                            result.status, stdout, stderr
                        ),
                    };
                    return Err(ToolError::with_exit_code(
                        message,
                        "non_zero_exit",
                        exit_code,
                    ));
                }
                let mut metadata = metadata;
                metadata.insert("exit_code".to_string(), serde_json::json!(exit_code));
                let raw = RawCommandOutput::new(stdout.clone(), stderr.clone(), exit_code);
                let (content, rtk_metadata) = self
                    .select_output(rtk_plan.as_ref(), raw, session_id, invocation_id)
                    .map(|outcome| {
                        let mut content = outcome.content();
                        if let Some(hint) = outcome.recall_hint() {
                            if !content.is_empty() && !content.ends_with('\n') {
                                content.push('\n');
                            }
                            content.push_str(&hint);
                        }
                        (content, outcome.metadata())
                    })
                    .unwrap_or_else(|| {
                        (
                            combine_output(stdout.clone(), stderr.clone()),
                            Default::default(),
                        )
                    });
                metadata.extend(rtk_metadata);
                Ok(ToolOutput {
                    output_type: "text".to_string(),
                    content,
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

    #[cfg(unix)]
    fn process_is_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only queries process existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[cfg(unix)]
    async fn wait_for_exit(pid: i32) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while process_is_alive(pid) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("process {pid} did not exit"));
    }

    #[cfg(unix)]
    #[test]
    fn process_group_probe_only_clears_on_esrch() {
        assert!(process_group_probe_allows_clear(
            &std::io::Error::from_raw_os_error(libc::ESRCH)
        ));
        for error in [libc::EPERM, libc::EIO] {
            assert!(
                !process_group_probe_allows_clear(&std::io::Error::from_raw_os_error(error)),
                "OS error {error} must retain the slot for deadline cleanup"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn clear_retains_group_when_probe_returns_eperm() {
        // Root cannot rely on PGID 1 producing EPERM, so exercise the same
        // error classification seam without claiming an OS-level EPERM check.
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            assert!(!process_group_probe_allows_clear(
                &std::io::Error::from_raw_os_error(libc::EPERM)
            ));
            return;
        }

        let slot = ProcessGroupSlot::default();
        slot.record(1);
        slot.clear_if_not_running();
        assert_eq!(
            slot.peek(),
            Some(1),
            "a non-root probe of PGID 1 must return EPERM and retain the slot"
        );
        // Deliberately never call terminate: this test must not signal init.
    }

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

    /// The root shell exits, but its worker remains alive in the same group.
    /// Completion probing must retain that group so the owner can terminate it.
    #[cfg(unix)]
    #[tokio::test]
    async fn clear_retains_live_group_and_terminate_cleans_it_up() {
        let slot = ProcessGroupSlot::default();
        let mut root = tokio::process::Command::new("sh");
        root.arg("-c")
            .arg("echo $$; sleep 30 & echo $!; wait")
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut root = root.spawn().expect("spawn root shell");
        let root_pid = root.id().expect("root pid") as i32;
        slot.record(root_pid as u32);
        let mut output = root.stdout.take().expect("captured stdout");
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(&mut output).lines();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap().trim(),
            root_pid.to_string()
        );
        let worker: i32 = lines
            .next_line()
            .await
            .unwrap()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(lines);
        drop(output);

        slot.clear_if_not_running();
        assert_eq!(slot.peek(), Some(root_pid));
        assert!(process_is_alive(root_pid));
        assert!(process_is_alive(worker));
        assert_eq!(
            unsafe { libc::getpgid(worker) },
            root_pid,
            "worker must belong to the retained group"
        );
        assert_eq!(
            slot.terminate(),
            ProcessTreeTermination::Signalled(format!("process group {root_pid}"))
        );
        root.wait().await.expect("reap root shell");
        wait_for_exit(worker).await;
        assert!(!process_is_alive(root_pid));
    }

    /// A group that is already gone is disarmed: later cleanup cannot signal a
    /// recycled PGID.
    #[cfg(unix)]
    #[tokio::test]
    async fn clear_disarms_a_group_that_has_already_disappeared() {
        let slot = ProcessGroupSlot::default();
        let mut child = tokio::process::Command::new("sh");
        child
            .arg("-c")
            .arg("exit 0")
            .process_group(0)
            .kill_on_drop(true);
        let mut child = child.spawn().expect("spawn child");
        let pgid = child.id().expect("child pid");
        slot.record(pgid);
        child.wait().await.expect("reap child");
        slot.clear_if_not_running();
        assert_eq!(slot.peek(), None);
        assert_eq!(slot.terminate(), ProcessTreeTermination::NotSpawned);
    }

    /// Drive the capture lifecycle directly: the root is waited/reaped and both
    /// pipes reach EOF only after the worker exits. The worker still belongs to
    /// the live group when `clear_if_not_running` runs and remains terminable.
    #[cfg(unix)]
    #[tokio::test]
    async fn captured_root_exit_retains_pipe_owning_worker_for_cleanup() {
        let slot = ProcessGroupSlot::default();
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 30 & echo $!")
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // The background worker is the root's child and inherits both pipes;
        // the root does not wait for it.
        let mut root = command.spawn().expect("spawn captured root");
        let root_pid = root.id().expect("root pid") as i32;
        slot.record(root_pid as u32);
        let stdout = root.stdout.take().expect("take captured stdout");
        let stderr = root.stderr.take().expect("take captured stderr");
        let status = root.wait().await.expect("wait for and reap root");
        assert!(status.success());

        let capture = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut stdout = stdout;
            let mut stderr = stderr;
            let mut out = Vec::new();
            let mut err = Vec::new();
            let (out_result, err_result) =
                tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
            out_result.expect("read captured stdout");
            err_result.expect("read captured stderr");
            (out, err)
        });
        // Pipes are open because the worker owns them. Do not wait for capture
        // completion before probing and terminating that live group.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!capture.is_finished(), "worker must still hold the pipes");
        slot.clear_if_not_running();
        assert_eq!(slot.peek(), Some(root_pid));
        assert_eq!(
            slot.terminate(),
            ProcessTreeTermination::Signalled(format!("process group {root_pid}"))
        );
        let (out, err) = tokio::time::timeout(std::time::Duration::from_secs(5), capture)
            .await
            .expect("worker exit must close captured pipes")
            .expect("join capture");
        let worker: i32 = String::from_utf8(out)
            .unwrap()
            .trim()
            .parse()
            .expect("worker pid");
        assert!(err.is_empty());
        wait_for_exit(worker).await;
        assert_eq!(slot.peek(), None);
    }

    fn rtk_enabled_tool(project_root: &std::path::Path) -> RunShellCommandTool {
        let settings = crate::config::RtkSettings {
            enabled: true,
            ..Default::default()
        };
        RunShellCommandTool::new()
            .with_rtk(settings)
            .with_rtk_recall(project_root)
    }

    #[tokio::test]
    async fn rtk_disabled_output_is_unchanged() {
        let tool = RunShellCommandTool::new();
        let root = AgentExecutionContext::root(SessionId::new("rtk-disabled"));
        let ctx = direct_context(&root);
        let output = tool
            .execute_with_context(
                &ctx,
                json!({"command": "printf 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\\n'"}),
            )
            .await
            .expect("command");
        assert!(output.content.contains("test result: ok. 2 passed"));
        assert!(!output.metadata.contains_key("rtk_filtered"));
    }

    #[tokio::test]
    async fn rtk_enabled_toml_rule_filters_known_command() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tool = rtk_enabled_tool(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("rtk-toml"));
        let ctx = direct_context(&root);
        let script = temp.path().join("make");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'make[1]: Entering directory /x\\nbuild ok\\nmake[1]: Leaving directory /x\\n'\n",
        )
        .expect("write fake make");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let command = format!("{} all", script.display());
        let output = tool
            .execute_with_context(&ctx, json!({"command": command}))
            .await
            .expect("command");
        assert!(output.content.contains("build ok"));
        assert_eq!(
            output.metadata.get("rtk_filter").and_then(|v| v.as_str()),
            Some("toml:make")
        );
        assert_eq!(
            output
                .metadata
                .get("rtk_filtered")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[tokio::test]
    async fn rtk_enabled_unknown_command_falls_back_to_raw() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tool = rtk_enabled_tool(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("rtk-unknown"));
        let ctx = direct_context(&root);
        let output = tool
            .execute_with_context(&ctx, json!({"command": "printf 'hello rtk fallback\\n'"}))
            .await
            .expect("command");
        assert_eq!(output.content.trim(), "hello rtk fallback");
        assert!(!output.metadata.contains_key("rtk_filtered"));
    }

    #[tokio::test]
    async fn rtk_enabled_filters_cargo_output_and_saves_recall() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tool = rtk_enabled_tool(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("rtk-cargo"));
        let ctx = direct_context(&root);
        let script = temp.path().join("cargo");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\\n'\n",
        )
        .expect("write fake cargo");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let command = format!("{} test", script.display());
        let output = tool
            .execute_with_context(&ctx, json!({"command": command}))
            .await
            .expect("command");
        assert!(output.content.contains("cargo test: 2 passed"));
        assert_eq!(
            output
                .metadata
                .get("rtk_filtered")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        let recall_id = output
            .metadata
            .get("rtk_recall_id")
            .and_then(|v| v.as_str())
            .expect("recall id");
        let store = RecallStore::new(temp.path(), RecallConfig::default());
        let record = store
            .get("rtk-cargo", recall_id)
            .expect("lookup")
            .expect("record");
        assert!(record.stdout.contains("test result: ok. 2 passed"));
    }

    #[tokio::test]
    async fn rtk_enabled_nonzero_exit_remains_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tool = rtk_enabled_tool(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("rtk-fail"));
        let ctx = direct_context(&root);
        let command =
            "printf 'error[E0308]: mismatched types\\n  --> src/lib.rs:3:5\\n' >&2; exit 1";
        let error = tool
            .execute_with_context(&ctx, json!({"command": command}))
            .await
            .expect_err("non-zero exit must remain a tool error");
        assert_eq!(error.code.as_deref(), Some("non_zero_exit"));
        assert_eq!(error.exit_code, Some(1));
    }

    #[tokio::test]
    async fn rtk_enabled_git_status_is_filtered() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tool = rtk_enabled_tool(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("rtk-git"));
        let ctx = direct_context(&root);
        let script = temp.path().join("git");
        std::fs::write(&script, "#!/bin/sh\nprintf '## main\\n M file.txt\\n'\n")
            .expect("write fake git");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let command = format!("{} status", script.display());
        let output = tool
            .execute_with_context(&ctx, json!({"command": command}))
            .await
            .expect("command");
        assert!(output.content.contains("* main"));
        assert!(output.content.contains("M file.txt"));
        assert_eq!(
            output
                .metadata
                .get("rtk_filtered")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }

    #[tokio::test]
    async fn rtk_enabled_language_filter_routes_subcommand() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tool = rtk_enabled_tool(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("rtk-pytest"));
        let ctx = direct_context(&root);
        let script = temp.path().join("pytest");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '=== test session starts ===\\ncollected 5 items\\n=== 5 passed in 0.50s ===\\n'\n",
        )
        .expect("write fake pytest");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let command = format!("{} -q", script.display());
        let output = tool
            .execute_with_context(&ctx, json!({"command": command}))
            .await
            .expect("command");
        assert!(output.content.contains("Pytest: 5 passed in 0.50s"));
        assert_eq!(
            output.metadata.get("rtk_filter").and_then(|v| v.as_str()),
            Some("pytest")
        );
        assert_eq!(
            output
                .metadata
                .get("rtk_filtered")
                .and_then(|v| v.as_bool()),
            Some(true)
        );
    }
}
