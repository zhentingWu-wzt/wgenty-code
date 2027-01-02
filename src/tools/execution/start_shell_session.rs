use crate::sandbox::EffectiveMode;
use crate::tools::context::ToolContext;
use crate::tools::execution::sandbox_exec::{resolve_for_context, sandbox_metadata};
use crate::tools::execution::CommandSessionManager;
use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use std::sync::Arc;

/// Trusted session metadata passed from the caller into `run`.
struct ShellSessionContext<'a> {
    session_id: Option<&'a str>,
    invocation_id: Option<&'a str>,
}

/// Combine denoised stdout/stderr back into the chunk's `combined` field.
pub struct StartShellSessionTool {
    sessions: Arc<CommandSessionManager>,
    rtk: crate::config::RtkSettings,
    recall: Option<Arc<crate::rtk::recall::RecallStore>>,
}

impl StartShellSessionTool {
    pub fn new(sessions: Arc<CommandSessionManager>) -> Self {
        Self {
            sessions,
            rtk: crate::config::RtkSettings::default(),
            recall: None,
        }
    }

    /// Enable optional native RTK filtering for completed command sessions.
    pub fn with_rtk(mut self, settings: crate::config::RtkSettings) -> Self {
        self.rtk = settings;
        self
    }

    /// Bind the project-local original-output recall store.
    pub fn with_rtk_recall(mut self, project_root: impl AsRef<std::path::Path>) -> Self {
        self.recall = Some(Arc::new(crate::rtk::recall::RecallStore::new(
            project_root,
            crate::rtk::recall::RecallConfig::from(&self.rtk.recall),
        )));
        self
    }

    fn maybe_filter_chunk(
        &self,
        command: &str,
        chunk: &mut crate::tools::execution::session_manager::SessionChunk,
        session_id: Option<&str>,
        invocation_id: Option<&str>,
    ) {
        if !self.rtk.enabled {
            return;
        }
        if !chunk.finished {
            // Running session: only stateless per-line denoising for known
            // command kinds. Full filtering waits for the completed chunk.
            let kind = crate::rtk::plan::plan(command).map(|p| p.segments[0].kind);
            if let Some(kind) = kind {
                let stdout = crate::rtk::stream::denoise_for_stream(Some(kind), &chunk.stdout);
                let stderr = crate::rtk::stream::denoise_for_stream(Some(kind), &chunk.stderr);
                if stdout != chunk.stdout || stderr != chunk.stderr {
                    chunk.combined = crate::tools::execution::session_manager::combine_stream_parts(
                        &stdout, &stderr,
                    );
                    chunk.stdout = stdout;
                    chunk.stderr = stderr;
                }
            }
            return;
        }
        let Some(plan) = crate::rtk::plan::plan(command) else {
            return;
        };
        let raw = crate::rtk::result::RawCommandOutput::new(
            chunk.stdout.clone(),
            chunk.stderr.clone(),
            chunk.exit_code.unwrap_or(-1),
        );
        let outcome = crate::rtk::execute::compact_output_with_metrics(
            &plan,
            raw,
            self.recall.as_deref(),
            session_id.unwrap_or("local"),
            invocation_id.unwrap_or(""),
            Some(crate::rtk::metrics::global_metrics().as_ref()),
        );
        if outcome.filtered() {
            let mut content = outcome.content();
            if let Some(hint) = outcome.recall_hint() {
                if !content.is_empty() && !content.ends_with('\n') {
                    content.push('\n');
                }
                content.push_str(&hint);
            }
            chunk.combined = content;
            chunk.stdout.clear();
            chunk.stderr.clear();
        }
    }

    async fn run(
        &self,
        command: &str,
        workdir: Option<std::path::PathBuf>,
        yield_time_ms: u64,
        max_output_chars: usize,
        mode: EffectiveMode,
        session_context: ShellSessionContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let policy = resolve_for_context(mode, workdir.as_deref(), None);
        // Best-effort: if settings disabled sandbox, mark bypassed. Runtime
        // degrade-on-spawn is still reflected only when spawn fails open under
        // DegradeWithMark (session continues; full fidelity needs spawn result).
        let status = self.sessions.sandbox_status();
        let session_id = self.sessions.spawn(command, workdir.clone(), mode).await?;
        let mut chunk = self
            .sessions
            .read_incremental(session_id, yield_time_ms, max_output_chars)
            .await?;
        self.maybe_filter_chunk(
            command,
            &mut chunk,
            session_context.session_id,
            session_context.invocation_id,
        );

        let bypassed = !policy.enabled;
        let mut metadata = sandbox_metadata(
            mode,
            policy.level,
            &status.backend_name,
            bypassed,
            status.is_hardware_enforced && !bypassed,
            policy.fail_mode,
        );
        metadata.insert(
            "session_id".to_string(),
            serde_json::json!(chunk.session_id),
        );
        metadata.insert("stdout".to_string(), serde_json::json!(chunk.stdout));
        metadata.insert("stderr".to_string(), serde_json::json!(chunk.stderr));
        metadata.insert("finished".to_string(), serde_json::json!(chunk.finished));
        metadata.insert("exit_code".to_string(), serde_json::json!(chunk.exit_code));

        Ok(ToolOutput {
            output_type: "text".to_string(),
            content: crate::tools::execution::session_manager::with_session_status(&chunk),
            metadata,
        })
    }
}

#[async_trait]
impl Tool for StartShellSessionTool {
    fn name(&self) -> &str {
        "start_shell_session"
    }

    fn description(&self) -> &str {
        "Start an interactive shell command session; returns a session ID for follow-up via write_stdin/kill_session. Yields incremental output after yield_time_ms and returns immediately even while the process is still running (finished=false). Use only when you need to write to the command's stdin or read its output incrementally while it runs (REPLs, prompts, dev servers you must inspect live). For one-shot commands — including long-running ones such as builds, tests, sleep — use run_shell_command with a timeout (it blocks and returns the full output). For a long command whose result you do not need right away, use background (it notifies you on completion)."
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "workdir": {
                    "type": "string",
                    "description": "Working directory for the command (optional)"
                },
                "yield_time_ms": {
                    "type": "integer",
                    "description": "Milliseconds to wait before collecting initial output (not the command's total runtime; the process keeps running in the background after this returns)"
                },
                "max_output_chars": {
                    "type": "integer",
                    "description": "Maximum number of characters to return from stdout/stderr"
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
        let workdir = input["workdir"].as_str().map(std::path::PathBuf::from);
        let yield_time_ms = input["yield_time_ms"]
            .as_u64()
            .unwrap_or(super::DEFAULT_YIELD_TIME_MS);
        let max_output_chars = input["max_output_chars"]
            .as_u64()
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
            .unwrap_or(super::DEFAULT_MAX_OUTPUT_CHARS);

        self.run(
            command,
            workdir,
            yield_time_ms,
            max_output_chars,
            EffectiveMode::default(),
            ShellSessionContext {
                session_id: None,
                invocation_id: None,
            },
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
        let workdir = input["workdir"]
            .as_str()
            .map(std::path::PathBuf::from)
            .or_else(|| context.workdir.map(|p| p.to_path_buf()));
        let yield_time_ms = input["yield_time_ms"]
            .as_u64()
            .unwrap_or(super::DEFAULT_YIELD_TIME_MS);
        let max_output_chars = input["max_output_chars"]
            .as_u64()
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
            .unwrap_or(super::DEFAULT_MAX_OUTPUT_CHARS);

        self.run(
            command,
            workdir,
            yield_time_ms,
            max_output_chars,
            context.effective_mode,
            ShellSessionContext {
                session_id: Some(context.agent.session_id.as_str()),
                invocation_id: Some(context.invocation_id.as_str()),
            },
        )
        .await
    }
}

#[cfg(test)]
mod rtk_tests {
    use super::*;
    use crate::tools::context::{AgentExecutionContext, SessionId, ToolInvocationId};
    use serde_json::json;

    #[tokio::test]
    async fn completed_session_uses_native_filter_and_preserves_status() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = Arc::new(CommandSessionManager::new());
        let settings = crate::config::RtkSettings {
            enabled: true,
            ..Default::default()
        };
        let tool = StartShellSessionTool::new(sessions)
            .with_rtk(settings)
            .with_rtk_recall(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("session-rtk"));
        let invocation = ToolInvocationId::new("inv-rtk");
        let ctx = ToolContext {
            agent: &root,
            invocation_id: invocation,
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };
        let script = temp.path().join("pytest");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '=== test session starts ===\\ncollected 5 items\\n=== 5 passed in 0.50s ===\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let output = tool
            .execute_with_context(
                &ctx,
                json!({
                    "command": format!("{} -q", script.display()),
                    "yield_time_ms": 2000
                }),
            )
            .await
            .expect("session command");
        assert!(output.content.contains("Pytest: 5 passed in 0.50s"));
        assert!(output.content.contains("[session_id="));
        assert!(output.content.contains("finished=true"));
    }

    #[tokio::test]
    async fn running_chunk_drops_known_progress_noise_only() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = Arc::new(CommandSessionManager::new());
        let settings = crate::config::RtkSettings {
            enabled: true,
            ..Default::default()
        };
        let tool = StartShellSessionTool::new(sessions)
            .with_rtk(settings)
            .with_rtk_recall(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("session-stream"));
        let invocation = ToolInvocationId::new("inv-stream");
        let ctx = ToolContext {
            agent: &root,
            invocation_id: invocation,
            origin_turn_id: None,
            workdir: None,
            effective_mode: EffectiveMode::Yolo,
            checkpoint: None,
        };
        // Pretend a `cargo build` session emits a progress line and then keeps
        // running; the running chunk must drop the progress line but keep the
        // diagnostic.
        let script = temp.path().join("cargo");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '   Compiling foo v1.0.0\\nerror[E0308]: mismatched types\\n'\nsleep 30\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let output = tool
            .execute_with_context(
                &ctx,
                json!({
                    "command": format!("{} build", script.display()),
                    "yield_time_ms": 3000
                }),
            )
            .await
            .expect("session command");
        assert!(output.content.contains("finished=false"));
        assert!(output.content.contains("error[E0308]"));
        assert!(!output.content.contains("Compiling foo"));
    }
}
