use crate::tools::execution::CommandSessionManager;
use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;

pub struct WriteStdinTool {
    sessions: Arc<CommandSessionManager>,
    rtk: crate::config::RtkSettings,
    recall: Option<Arc<crate::rtk::recall::RecallStore>>,
}

impl WriteStdinTool {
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

    async fn maybe_filter_completed(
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
}

#[async_trait]
impl Tool for WriteStdinTool {
    fn name(&self) -> &str {
        "write_stdin"
    }

    fn description(&self) -> &str {
        "Write input to a running command session and collect incremental output"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "integer",
                    "description": "Session ID returned by start_shell_session"
                },
                "chars": {
                    "type": "string",
                    "description": "Characters to write to stdin"
                },
                "yield_time_ms": {
                    "type": "integer",
                    "description": "Milliseconds to wait before collecting output"
                },
                "max_output_chars": {
                    "type": "integer",
                    "description": "Maximum number of characters to return from stdout/stderr"
                }
            },
            "required": ["session_id"]
        })
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let session_id = input["session_id"].as_u64().ok_or_else(|| ToolError {
            message: "session_id is required".to_string(),
            code: Some("missing_parameter".to_string()),
            exit_code: None,
        })?;
        let chars = input["chars"].as_str().unwrap_or("");
        let yield_time_ms = input["yield_time_ms"]
            .as_u64()
            .unwrap_or(super::DEFAULT_YIELD_TIME_MS);
        let max_output_chars = input["max_output_chars"]
            .as_u64()
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
            .unwrap_or(super::DEFAULT_MAX_OUTPUT_CHARS);

        let mut chunk = self
            .sessions
            .write_stdin(session_id, chars, yield_time_ms, max_output_chars)
            .await?;
        if let Some(command) = self.sessions.session_command(session_id).await {
            self.maybe_filter_completed(&command, &mut chunk, None, None)
                .await;
        }
        // `write_stdin` does not carry the original command, so completed
        // interactive sessions remain unfiltered to avoid guessing command
        // identity from partial output.

        let mut metadata = HashMap::new();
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

    async fn execute_with_context(
        &self,
        context: &crate::tools::context::ToolContext<'_>,
        input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        let session_id = input["session_id"].as_u64().ok_or_else(|| ToolError {
            message: "session_id is required".to_string(),
            code: Some("missing_parameter".to_string()),
            exit_code: None,
        })?;
        let chars = input["chars"].as_str().unwrap_or("");
        let yield_time_ms = input["yield_time_ms"]
            .as_u64()
            .unwrap_or(super::DEFAULT_YIELD_TIME_MS);
        let max_output_chars = input["max_output_chars"]
            .as_u64()
            .map(|v| usize::try_from(v).unwrap_or(usize::MAX))
            .unwrap_or(super::DEFAULT_MAX_OUTPUT_CHARS);
        let mut chunk = self
            .sessions
            .write_stdin(session_id, chars, yield_time_ms, max_output_chars)
            .await?;
        if let Some(command) = self.sessions.session_command(session_id).await {
            self.maybe_filter_completed(
                &command,
                &mut chunk,
                Some(context.agent.session_id.as_str()),
                Some(context.invocation_id.as_str()),
            )
            .await;
        }
        let mut metadata = HashMap::new();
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
