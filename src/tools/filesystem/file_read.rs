//! File Read Tool

use crate::tools::context::ToolContext;
use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use serde_json;
use std::collections::HashMap;
use std::path::Path;

pub struct FileReadTool;

impl Default for FileReadTool {
    fn default() -> Self {
        Self
    }
}

impl Default for RtkFileReadTool {
    fn default() -> Self {
        Self::new()
    }
}

impl FileReadTool {
    pub fn new() -> Self {
        Self
    }
}

/// Configurable `file_read` implementation used when native RTK is enabled.
pub struct RtkFileReadTool {
    rtk: crate::config::RtkSettings,
    recall: Option<std::sync::Arc<crate::rtk::recall::RecallStore>>,
}

impl RtkFileReadTool {
    pub fn new() -> Self {
        Self {
            rtk: crate::config::RtkSettings::default(),
            recall: None,
        }
    }

    /// Enable optional native RTK JSON reading behavior.
    pub fn with_rtk(mut self, settings: crate::config::RtkSettings) -> Self {
        self.rtk = settings;
        self
    }

    /// Bind the project-local original-output recall store.
    pub fn with_rtk_recall(mut self, project_root: impl AsRef<Path>) -> Self {
        self.recall = Some(std::sync::Arc::new(crate::rtk::recall::RecallStore::new(
            project_root,
            crate::rtk::recall::RecallConfig::from(&self.rtk.recall),
        )));
        self
    }
}

#[async_trait]
impl Tool for FileReadTool {
    fn name(&self) -> &str {
        "file_read"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Read file contents, optionally restricted to a line range"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to read"
                },
                "start_line": {
                    "type": "integer",
                    "description": "1-based start line (optional)"
                },
                "end_line": {
                    "type": "integer",
                    "description": "1-based end line inclusive (optional)"
                },
                "max_chars": {
                    "type": "integer",
                    "description": "Maximum number of characters to return"
                }
            },
            "required": ["path"]
        })
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        mut input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        // s12: resolve relative paths against the per-agent workdir.
        if let Some(path) = input.get("path").and_then(|v| v.as_str()) {
            let resolved = crate::tools::resolve_path(path, context.workdir);
            input["path"] = serde_json::Value::String(resolved.to_string_lossy().into_owned());
        }
        RtkFileReadTool::new()
            .execute_inner(
                input,
                Some(context.agent.session_id.as_str()),
                Some(context.invocation_id.as_str()),
            )
            .await
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        RtkFileReadTool::new()
            .execute_inner(input, None, None)
            .await
    }
}

impl RtkFileReadTool {
    async fn execute_inner(
        &self,
        input: serde_json::Value,
        session_id: Option<&str>,
        invocation_id: Option<&str>,
    ) -> Result<ToolOutput, ToolError> {
        let file_path = input["path"].as_str().ok_or_else(|| ToolError {
            message: "path is required".to_string(),
            code: Some("missing_parameter".to_string()),
            exit_code: None,
        })?;

        let path = Path::new(file_path);

        // Use tokio::fs to avoid blocking the async runtime.
        // Skip the exists() TOCTOU check — read already returns a clear
        // error if the file doesn't exist.
        let bytes = tokio::fs::read(path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ToolError {
                    message: format!("File does not exist: {}", file_path),
                    code: Some("file_not_found".to_string()),
                    exit_code: None,
                }
            } else {
                ToolError {
                    message: format!("Failed to read file: {}", e),
                    code: Some("read_error".to_string()),
                    exit_code: None,
                }
            }
        })?;

        if bytes.contains(&0) {
            return Err(ToolError {
                message: format!("Refusing to read binary file: {}", file_path),
                code: Some("binary_file".to_string()),
                exit_code: None,
            });
        }

        let content = String::from_utf8(bytes).map_err(|e| ToolError {
            message: format!("Failed to decode file as UTF-8: {}", e),
            code: Some("encoding_error".to_string()),
            exit_code: None,
        })?;

        let start_line = input["start_line"]
            .as_u64()
            .map(|v| v as usize)
            .unwrap_or(1);
        let end_line = input["end_line"].as_u64().map(|v| v as usize);
        let max_chars = input["max_chars"]
            .as_u64()
            .map(|v| v as usize)
            .unwrap_or(6000);

        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        if total_lines == 0 {
            return Ok(ToolOutput {
                output_type: "text".to_string(),
                content: String::new(),
                metadata: {
                    let mut m = HashMap::new();
                    m.insert("path".to_string(), serde_json::json!(file_path));
                    m.insert("total_lines".to_string(), serde_json::json!(0));
                    m
                },
            });
        }

        let start_idx = (start_line.saturating_sub(1)).min(total_lines.saturating_sub(1));
        let end_idx = end_line
            .unwrap_or(total_lines)
            .min(total_lines)
            .max(start_idx + 1); // ensure end > start, at least 1 line

        let max_line_len: usize = 300;
        let mut rendered = lines[start_idx..end_idx]
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                let display_line = if line.chars().count() > max_line_len {
                    format!(
                        "{}…[truncated]",
                        line.chars().take(max_line_len).collect::<String>()
                    )
                } else {
                    (*line).to_string()
                };
                format!("{:>4}\t{}", start_idx + idx + 1, display_line)
            })
            .collect::<Vec<_>>()
            .join("\n");

        let truncated = rendered.chars().count() > max_chars;
        if truncated {
            rendered = format!(
                "{}\n...[truncated]",
                rendered.chars().take(max_chars).collect::<String>()
            );
        }

        let extension = path.extension().and_then(|ext| ext.to_str());
        let rtk_compact = if self.rtk.enabled
            && !truncated
            && start_line == 1
            && end_line.is_none()
            && extension.is_some_and(|ext| {
                ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("trx")
            }) {
            let (compact, filter_name) =
                if extension.is_some_and(|ext| ext.eq_ignore_ascii_case("trx")) {
                    (
                        Some(crate::rtk::filters::ecosystem::filter_trx_output(&content)),
                        "trx-summary",
                    )
                } else {
                    (
                        crate::rtk::filters::system::filter_json_compact(&content, 5),
                        "json-compact",
                    )
                };
            match (compact, self.recall.as_deref()) {
                (Some(compact), Some(recall)) if compact.len() < content.len() => {
                    match recall.save(
                        session_id.unwrap_or("local"),
                        invocation_id.unwrap_or(""),
                        &format!("file_read {}", path.display()),
                        &content,
                        "",
                        0,
                    ) {
                        Ok(recall_id) => Some((compact, recall_id, filter_name)),
                        Err(_) => None,
                    }
                }
                _ => None,
            }
        } else {
            None
        };

        let mut metadata = HashMap::new();
        metadata.insert("path".to_string(), serde_json::json!(file_path));
        metadata.insert("start_line".to_string(), serde_json::json!(start_idx + 1));
        metadata.insert("end_line".to_string(), serde_json::json!(end_idx));
        metadata.insert("total_lines".to_string(), serde_json::json!(total_lines));
        metadata.insert("truncated".to_string(), serde_json::json!(truncated));

        if let Some((compact, recall_id, filter_name)) = rtk_compact {
            let numbered = compact
                .lines()
                .enumerate()
                .map(|(idx, line)| format!("{:>4}\t{}", idx + 1, line))
                .collect::<Vec<_>>()
                .join("\n");
            metadata.insert("rtk_filtered".to_string(), serde_json::json!(true));
            metadata.insert("rtk_filter".to_string(), serde_json::json!(filter_name));
            metadata.insert(
                "rtk_recall_id".to_string(),
                serde_json::json!(recall_id.as_str()),
            );
            return Ok(ToolOutput {
                output_type: "text".to_string(),
                content: format!(
                    "{numbered}\n[original file saved: rtk_recall_id={}]",
                    recall_id.as_str()
                ),
                metadata,
            });
        }

        Ok(ToolOutput {
            output_type: "text".to_string(),
            content: rendered,
            metadata,
        })
    }
}

#[async_trait]
impl Tool for RtkFileReadTool {
    fn name(&self) -> &str {
        "file_read"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Read file contents, optionally restricted to a line range"
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path to the file to read"},
                "start_line": {"type": "integer", "description": "1-based start line (optional)"},
                "end_line": {"type": "integer", "description": "1-based end line inclusive (optional)"},
                "max_chars": {"type": "integer", "description": "Maximum number of characters to return"}
            },
            "required": ["path"]
        })
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        mut input: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        if let Some(path) = input.get("path").and_then(|v| v.as_str()) {
            let resolved = crate::tools::resolve_path(path, context.workdir);
            input["path"] = serde_json::Value::String(resolved.to_string_lossy().into_owned());
        }
        self.execute_inner(
            input,
            Some(context.agent.session_id.as_str()),
            Some(context.invocation_id.as_str()),
        )
        .await
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        self.execute_inner(input, None, None).await
    }
}

#[cfg(test)]
mod rtk_tests {
    use super::*;
    use crate::tools::context::{AgentExecutionContext, SessionId, ToolInvocationId};
    use serde_json::json;

    fn ctx<'a>(
        root: &'a AgentExecutionContext,
        invocation: &'a ToolInvocationId,
    ) -> ToolContext<'a> {
        ToolContext {
            agent: root,
            invocation_id: invocation.clone(),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::Yolo,
            checkpoint: None,
        }
    }

    #[tokio::test]
    async fn rtk_enabled_compacts_full_json_read_and_saves_recall() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("data.json");
        let mut raw = String::from("{\"items\":[");
        for index in 0..20 {
            if index > 0 {
                raw.push(',');
            }
            raw.push_str(&format!("{{\"id\":{index},\"name\":\"item-{index}\"}}"));
        }
        raw.push_str("],\"ok\":true,\"description\":\"a long description value\"}");
        std::fs::write(&path, &raw).unwrap();

        let settings = crate::config::RtkSettings {
            enabled: true,
            ..Default::default()
        };
        let tool = RtkFileReadTool::new()
            .with_rtk(settings)
            .with_rtk_recall(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("json-session"));
        let invocation = ToolInvocationId::new("json-inv");
        let context = ctx(&root, &invocation);
        let out = tool
            .execute_with_context(&context, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(
            out.metadata.get("rtk_filtered").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert!(out.content.contains("rtk_recall_id="));
        assert!(out.content.len() < raw.len());
    }

    #[tokio::test]
    async fn rtk_enabled_leaves_ranged_json_read_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("data.json");
        let raw = "{\n  \"a\": 1,\n  \"b\": 2\n}";
        std::fs::write(&path, raw).unwrap();
        let settings = crate::config::RtkSettings {
            enabled: true,
            ..Default::default()
        };
        let tool = RtkFileReadTool::new()
            .with_rtk(settings)
            .with_rtk_recall(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("json-range"));
        let invocation = ToolInvocationId::new("json-range-inv");
        let context = ctx(&root, &invocation);
        let out = tool
            .execute_with_context(
                &context,
                json!({"path": path.to_string_lossy(), "start_line": 2, "end_line": 2}),
            )
            .await
            .unwrap();
        assert!(!out.metadata.contains_key("rtk_filtered"));
        assert!(out.content.contains("\"a\": 1"));
    }

    #[tokio::test]
    async fn rtk_enabled_summarizes_trx_read_and_saves_recall() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("results.trx");
        let trx = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010">
  <Results>
    <UnitTestResult testName="Tests.Add" outcome="Passed" />
    <UnitTestResult testName="Tests.Divide" outcome="Failed">
      <Output><ErrorInfo><Message>Assert.Equal() Failure</Message></ErrorInfo></Output>
    </UnitTestResult>
  </Results>
  <ResultSummary><Counters total="2" passed="1" failed="1" /></ResultSummary>
</TestRun>"#;
        std::fs::write(&path, trx).unwrap();
        let settings = crate::config::RtkSettings {
            enabled: true,
            ..Default::default()
        };
        let tool = RtkFileReadTool::new()
            .with_rtk(settings)
            .with_rtk_recall(temp.path());
        let root = AgentExecutionContext::root(SessionId::new("trx-session"));
        let invocation = ToolInvocationId::new("trx-inv");
        let context = ctx(&root, &invocation);
        let out = tool
            .execute_with_context(&context, json!({"path": path.to_string_lossy()}))
            .await
            .unwrap();
        assert_eq!(
            out.metadata.get("rtk_filter").and_then(|v| v.as_str()),
            Some("trx-summary")
        );
        assert!(out.content.contains("TRX: 1, 1 failed"));
        assert!(out.content.contains("Tests.Divide"));
        assert!(out.content.contains("rtk_recall_id="));
    }
}
