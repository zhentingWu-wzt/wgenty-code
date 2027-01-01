//! Model-facing recovery of original output elided by native RTK filters.

use crate::rtk::recall::RecallStore;
use crate::tools::context::ToolContext;
use crate::tools::{Tool, ToolError, ToolOutput};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;

const DEFAULT_MAX_CHARS: usize = 20_000;
const HARD_MAX_CHARS: usize = 100_000;

/// Retrieve original stdout/stderr stored by a native RTK filter.
pub struct RecallOutputTool {
    store: Arc<RecallStore>,
}

impl RecallOutputTool {
    pub fn new(store: Arc<RecallStore>) -> Self {
        Self { store }
    }

    fn execute_inner(&self, session_id: &str, input: &Value) -> Result<ToolOutput, ToolError> {
        let recall_id = input
            .get("recall_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ToolError {
                message: "recall_id is required".to_string(),
                code: Some("missing_parameter".to_string()),
                exit_code: None,
            })?;
        let stream = input
            .get("stream")
            .and_then(Value::as_str)
            .unwrap_or("combined");
        if !matches!(stream, "combined" | "stdout" | "stderr") {
            return Err(ToolError {
                message: "stream must be one of combined, stdout, stderr".to_string(),
                code: Some("invalid_parameter".to_string()),
                exit_code: None,
            });
        }
        let offset = input.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let max_chars = input
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|value| value.min(HARD_MAX_CHARS as u64) as usize)
            .unwrap_or(DEFAULT_MAX_CHARS)
            .max(1);

        let record = match self.store.get(session_id, recall_id) {
            Ok(Some(record)) => record,
            Ok(None) => {
                return Err(ToolError {
                    message: format!(
                        "No original output found for recall_id `{recall_id}` in this session"
                    ),
                    code: Some("recall_not_found".to_string()),
                    exit_code: None,
                });
            }
            Err(error) => {
                return Err(ToolError {
                    message: format!("Failed to read original output: {error}"),
                    code: Some("recall_read_failed".to_string()),
                    exit_code: None,
                });
            }
        };

        let text = match stream {
            "stdout" => record.stdout.clone(),
            "stderr" => record.stderr.clone(),
            _ => {
                if record.stderr.trim().is_empty() {
                    record.stdout.clone()
                } else if record.stdout.trim().is_empty() {
                    record.stderr.clone()
                } else if record.stdout.ends_with('\n') {
                    format!("{}{}", record.stdout, record.stderr)
                } else {
                    format!("{}\n{}", record.stdout, record.stderr)
                }
            }
        };
        let total_chars = text.chars().count();
        let offset = offset.min(total_chars);
        let chunk: String = text.chars().skip(offset).take(max_chars).collect();
        let next_offset = offset.saturating_add(chunk.chars().count());
        let truncated = next_offset < total_chars;

        let mut metadata = std::collections::HashMap::new();
        metadata.insert("rtk_recall_id".to_string(), serde_json::json!(recall_id));
        metadata.insert("stream".to_string(), serde_json::json!(stream));
        metadata.insert("offset".to_string(), serde_json::json!(offset));
        metadata.insert("total_chars".to_string(), serde_json::json!(total_chars));
        metadata.insert("exit_code".to_string(), serde_json::json!(record.exit_code));
        if truncated {
            metadata.insert("next_offset".to_string(), serde_json::json!(next_offset));
        }

        let mut content = format!(
            "[original output for {recall_id} | stream={stream} | chars {offset}..{next_offset} of {total_chars}]\n{chunk}"
        );
        if truncated {
            content.push_str(&format!(
                "\n[truncated; call recall_output again with offset={next_offset}]"
            ));
        }
        Ok(ToolOutput {
            output_type: "text".to_string(),
            content,
            metadata,
        })
    }
}

#[async_trait]
impl Tool for RecallOutputTool {
    fn name(&self) -> &str {
        "recall_output"
    }

    fn description(&self) -> &str {
        "Read the full original stdout/stderr saved by native output filtering. Use the recall_id shown in the filtered tool result. Supports stream selection and character offsets for long outputs."
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn input_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "recall_id": {
                    "type": "string",
                    "description": "Recall identifier shown in a filtered result"
                },
                "stream": {
                    "type": "string",
                    "enum": ["combined", "stdout", "stderr"],
                    "description": "Which captured stream to read (default combined)"
                },
                "offset": {
                    "type": "integer",
                    "description": "Character offset to start from (default 0)"
                },
                "max_chars": {
                    "type": "integer",
                    "description": "Maximum characters to return (default 20000, max 100000)"
                }
            },
            "required": ["recall_id"]
        })
    }

    async fn execute(&self, _input: Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError {
            message: "recall_output requires a trusted session context".to_string(),
            code: Some("context_required".to_string()),
            exit_code: None,
        })
    }

    async fn execute_with_context(
        &self,
        context: &ToolContext<'_>,
        input: Value,
    ) -> Result<ToolOutput, ToolError> {
        self.execute_inner(context.agent.session_id.as_str(), &input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtk::recall::RecallConfig;
    use crate::tools::context::ToolContext;
    use crate::tools::context::{AgentExecutionContext, SessionId, ToolInvocationId};
    use serde_json::json;

    fn context<'a>(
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
    async fn recalls_scoped_original_output() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RecallStore::new(temp.path(), RecallConfig::default()));
        let id = store
            .save(
                "session-1",
                "inv-1",
                "cargo test",
                "raw stdout",
                "raw stderr",
                0,
            )
            .unwrap();
        let tool = RecallOutputTool::new(store);
        let root = AgentExecutionContext::root(SessionId::new("session-1"));
        let invocation = ToolInvocationId::new("inv-2");
        let ctx = context(&root, &invocation);
        let output = tool
            .execute_with_context(&ctx, json!({"recall_id": id.as_str()}))
            .await
            .expect("recalled");
        assert!(output.content.contains("raw stdout"));
        assert!(output.content.contains("raw stderr"));
        assert_eq!(
            output.metadata.get("total_chars").and_then(Value::as_u64),
            Some("raw stdout\nraw stderr".chars().count() as u64)
        );
    }

    #[tokio::test]
    async fn rejects_other_session() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(RecallStore::new(temp.path(), RecallConfig::default()));
        let id = store
            .save("session-1", "inv-1", "cmd", "out", "", 0)
            .unwrap();
        let tool = RecallOutputTool::new(store);
        let root = AgentExecutionContext::root(SessionId::new("session-2"));
        let invocation = ToolInvocationId::new("inv-2");
        let ctx = context(&root, &invocation);
        let error = tool
            .execute_with_context(&ctx, json!({"recall_id": id.as_str()}))
            .await
            .expect_err("must be isolated");
        assert_eq!(error.code.as_deref(), Some("recall_not_found"));
    }
}
