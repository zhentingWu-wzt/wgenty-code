use crate::sandbox::EffectiveMode;
use crate::tools::context::ToolContext;
use crate::tools::execution::sandbox_exec::{resolve_for_context, sandbox_metadata};
use crate::tools::execution::CommandSessionManager;
use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use std::sync::Arc;

pub struct StartShellSessionTool {
    sessions: Arc<CommandSessionManager>,
}

impl StartShellSessionTool {
    pub fn new(sessions: Arc<CommandSessionManager>) -> Self {
        Self { sessions }
    }

    async fn run(
        &self,
        command: &str,
        workdir: Option<std::path::PathBuf>,
        yield_time_ms: u64,
        max_output_chars: usize,
        mode: EffectiveMode,
    ) -> Result<ToolOutput, ToolError> {
        let policy = resolve_for_context(mode, workdir.as_deref(), None);
        // Best-effort: if settings disabled sandbox, mark bypassed. Runtime
        // degrade-on-spawn is still reflected only when spawn fails open under
        // DegradeWithMark (session continues; full fidelity needs spawn result).
        let status = self.sessions.sandbox_status();
        let session_id = self.sessions.spawn(command, workdir.clone(), mode).await?;
        let chunk = self
            .sessions
            .read_incremental(session_id, yield_time_ms, max_output_chars)
            .await?;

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
        )
        .await
    }
}
