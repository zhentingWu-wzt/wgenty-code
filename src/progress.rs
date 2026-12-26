//! Subagent progress types for real-time execution visibility.
//!
//! These types are standalone — they do NOT depend on AppEvent or TUI types.
//! The subagent loop emits `SubagentProgress` events through an optional
//! `ProgressCallback`. The daemon stores them in a shared store; the TUI
//! consumes scoped `LocalAgentViewResponse` updates (`AppEvent::AgentLocalView`)
//! for rendering rather than polling a flat progress map.

use crate::api::ChatMessage;
use crate::config::models::ModelTier;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::teams::failure_diagnostics::{
    FailedRoundContext, FailureRootCause, RetryAttempt, ToolCallStep,
};

/// 档位判定的来源，进路由日志与子代理路由信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSource {
    Explicit,
    TypeDefault,
    Scored,
    /// 仅 `task` 路径：分类器返回的分数落在阈值之外，据此刻意选档。
    Classified,
    /// 使用会话当前模型。
    Fallback,
}

/// 回退到会话当前模型的原因，进路由日志与子代理路由信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    RoutingDisabled,
    NoTierModels,
    /// 显式或类型默认要求的档位在会话厂商内没有候选。
    TierUnavailable(ModelTier),
    /// 分数落在边界带且未咨询分类器。
    Borderline,
    /// 分类器调用失败。
    ClassifierFailed,
    /// 跨厂商派发的子代理遭遇模型不可用后，用会话模型重派（interception-2）。
    CrossProviderReturn,
}

/// 一次子代理派发的模型路由结果：实际使用的厂商与模型、所属档位、判定
/// 来源、回退原因、是否跨厂商，以及是否经历过跨厂商回归重试。作为
/// [`SubagentProgress::model_routing`] 透出到 daemon API / trace / TUI / Web。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRoutingInfo {
    /// 实际使用的厂商 key（兜底路径取会话厂商；无法确定时为 `"legacy"`）。
    pub provider: String,
    /// 实际使用的模型名。
    pub model: String,
    /// 所属档位；未使用档位模型（回退到会话模型）时为 `None`。
    pub tier: Option<ModelTier>,
    pub route_source: RouteSource,
    pub fallback_reason: Option<FallbackReason>,
    /// 命中的厂商不是会话厂商（跨厂商兜底）。
    pub cross_provider: bool,
    /// 判断密度分数（进行过打分时）。
    pub score: Option<f64>,
    /// 跨厂商派发失败后回归会话模型重派的标记。
    #[serde(default)]
    pub returned_to_session: bool,
}

/// 按 child_id 更新已有 progress 记录的 `model_routing`（字段级 patch，
/// 不覆盖 status / messages 等其他字段）。节点不存在则跳过。
pub type ProgressPatcher = Arc<dyn Fn(&str, &ModelRoutingInfo) + Send + Sync>;

/// Fine-grained LLM-call phase for a running subagent.
///
/// Coarser than `AgentPhase` in the TUI: a subagent has no interactive input,
/// so only the model-facing phases are surfaced. This lets the subagent
/// status bar / focus view show "Connecting… / Streaming… / Thinking…" the
/// way the main agent's status bar does, instead of a bare `Running`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentPhase {
    /// Opening the SSE request to the LLM (attempt N of M).
    Connecting { attempt: usize, max_retries: usize },
    /// Receiving content/reasoning deltas from the provider.
    Streaming,
    /// Waiting on the model (round started, no stream activity yet), or a
    /// non-streaming LLM round in flight.
    Thinking,
}

impl SubagentPhase {
    /// Short human label for compact status surfaces (subagent status bar,
    /// focus-view header). Matches the main-agent status bar wording.
    pub fn label(&self) -> String {
        match self {
            Self::Connecting {
                attempt,
                max_retries,
            } if *max_retries > 1 => {
                format!("Connecting (attempt {}/{})…", attempt, max_retries)
            }
            Self::Connecting { .. } => "Connecting…".to_string(),
            Self::Streaming => "Streaming…".to_string(),
            Self::Thinking => "Thinking…".to_string(),
        }
    }
}

/// An event in a subagent's execution timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentEvent {
    pub event_type: SubagentEventType,
    /// Milliseconds elapsed since subagent started when this event occurred.
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SubagentEventType {
    /// The model output text (analysis, planning, conclusion).
    /// Full text stored here — TUI layer truncates for display.
    Thought { text: String },
    /// The model called a tool.
    Action {
        tool_name: String,
        params_summary: String,
    },
    /// A tool execution result.
    ToolResult {
        tool_name: String,
        success: bool,
        summary: String,
    },
    /// An error occurred.
    Error {
        message: String,
        error_type: ErrorType,
    },
    /// Subagent completed.
    Completion {
        status: String,
        summary: Option<String>,
    },
    /// Permission / approval lifecycle event for parent observability.
    ///
    /// `kind` is one of: `permission_denied`, `approval_requested`,
    /// `approval_resolved`.
    Permission { kind: String, detail: String },
}

/// Categorized error types for subagent execution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorType {
    Timeout,
    BudgetExceeded {
        limit_k: u64,
        used: u64,
    },
    Stuck {
        reason: String,
    },
    ToolError {
        tool: String,
        message: String,
    },
    ParseError {
        message: String,
    },
    /// The subagent was cancelled via its execution context's cancellation token.
    Cancelled,
    /// The model endpoint was unavailable (API HTTP error, connection refused, etc.).
    /// Eligible for fallback to a backup model.
    ModelUnavailable,
    #[default]
    Unknown,
}

/// Detailed error information for a failed subagent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub error_type: ErrorType,
    pub message: String,
    pub last_tool: Option<String>,
    pub last_params: Option<String>,
    pub round: u32,
    pub retryable: bool,
    /// Structured root cause determined at capture time from structured signals.
    #[serde(default)]
    pub root_cause: FailureRootCause,
    /// Full ordered tool-call sequence of the failing round (params redacted).
    #[serde(default)]
    pub failed_tool_sequence: Vec<ToolCallStep>,
    /// Truncated assistant text + final tool output of the failing round.
    #[serde(default)]
    pub failed_round_context: Option<FailedRoundContext>,
    /// Per-attempt retry records (error, root cause, strategy, outcome).
    #[serde(default)]
    pub retry_history: Vec<RetryAttempt>,
}

/// A progress update emitted by a subagent at key lifecycle points.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentProgress {
    pub node_id: String,
    pub parent_id: Option<String>,
    pub label: String,
    pub status: SubagentStatus,
    pub round: Option<usize>,
    pub max_rounds: Option<usize>,
    pub current_tool: Option<String>,
    /// Human-readable summary of the current tool's key parameters.
    /// e.g., `"src/auth.rs"` when `current_tool` is `"file_read"`.
    pub current_params: Option<String>,
    /// Execution event timeline (earliest → latest), no truncation.
    pub action_log: Vec<SubagentEvent>,
    /// Last assistant text response (full text, TUI truncates for display).
    pub text_snapshot: Option<String>,
    /// Live text delta chunk (throttled aggregation). `Some` only on
    /// non-terminal streaming progress events; terminal events carry the
    /// full `text_snapshot` instead.
    #[serde(default)]
    pub text_delta: Option<String>,
    /// Live reasoning delta chunk (throttled). `Some` only on non-terminal
    /// streaming progress events.
    #[serde(default)]
    pub reasoning_delta: Option<String>,
    /// Fine-grained LLM phase while the subagent is running. `None` for
    /// terminal events and producers that don't track phases (older trace
    /// events, scoped-view replays); the UI falls back to the coarse
    /// `status` in that case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_phase: Option<SubagentPhase>,
    /// Unix epoch timestamp in milliseconds when this subagent started.
    pub started_at: i64,
    pub elapsed_ms: u64,
    pub metadata: Option<SubagentMetadata>,

    // === New fields ===
    /// Incremental progress delta for the last round (0.0-1.0).
    pub progress_delta: Option<f32>,
    /// Token budget in thousands (0 = unlimited).
    pub token_budget_k: Option<u64>,
    /// Cumulative tokens used so far.
    pub cumulative_tokens: u64,
    /// Error details when status is Failed or Cancelled.
    pub error_details: Option<ErrorInfo>,
    /// Full event stream (replaces old action_log for new code, kept for compat).
    pub events: Vec<SubagentEvent>,
    /// Full conversation messages from the subagent's loop,
    /// for rendering the focus view as a chat history.
    pub messages: Vec<ChatMessage>,
    /// 本轮被该 subagent 消费的用户消息 id（非累计）。由 `MailboxInbox::drain`
    /// 在轮边界写入、`SubagentObserver::emit` 每帧 clone 进来：整个 round 期间
    /// 持续携带同一集合，下一次 drain 覆盖。客户端据此把待投递队列项移出。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_message_ids: Vec<String>,
    /// 本次派发的模型路由结果；未经自动路由的记录（结构性回退叶子、
    /// 父代理自执行、从旧 trace 恢复）为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<ModelRoutingInfo>,
}

/// Serializable lifecycle state reported by a subagent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SubagentStatus {
    /// Created but not yet executing.
    Pending,
    /// Actively executing model or tool work.
    Running,
    /// Waiting for child subagents to finish.
    WaitingForChildren,
    /// Producing the final result.
    Finalizing,
    /// Cancellation is in progress.
    Cancelling,
    /// Finished successfully.
    Completed,
    /// Finished with an error.
    Failed,
    /// Finished due to cancellation.
    Cancelled,
}

impl From<crate::agent::AgentLifecycleStatus> for SubagentStatus {
    fn from(s: crate::agent::AgentLifecycleStatus) -> Self {
        match s {
            crate::agent::AgentLifecycleStatus::Pending => Self::Pending,
            crate::agent::AgentLifecycleStatus::Running => Self::Running,
            crate::agent::AgentLifecycleStatus::WaitingForChildren => Self::WaitingForChildren,
            crate::agent::AgentLifecycleStatus::Finalizing => Self::Finalizing,
            crate::agent::AgentLifecycleStatus::Cancelling => Self::Cancelling,
            crate::agent::AgentLifecycleStatus::Completed => Self::Completed,
            crate::agent::AgentLifecycleStatus::Failed => Self::Failed,
            crate::agent::AgentLifecycleStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl SubagentStatus {
    /// Returns whether the subagent has finished and requires no further work.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentMetadata {
    pub token_count: Option<usize>,
    pub error: Option<String>,
    pub depends_on: Vec<String>,
}

pub type ProgressCallback = Arc<dyn Fn(SubagentProgress) + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subagent_event_type_thought_serialize() {
        let event = SubagentEvent {
            event_type: SubagentEventType::Thought {
                text: "hello".to_string(),
            },
            elapsed_ms: 100,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("Thought"));
        assert!(json.contains("hello"));
        let deserialized: SubagentEvent = serde_json::from_str(&json).unwrap();
        match deserialized.event_type {
            SubagentEventType::Thought { text } => assert_eq!(text, "hello"),
            _ => panic!("expected Thought"),
        }
        assert_eq!(deserialized.elapsed_ms, 100);
    }

    #[test]
    fn test_subagent_event_type_action_serialize() {
        let event = SubagentEvent {
            event_type: SubagentEventType::Action {
                tool_name: "read_file".to_string(),
                params_summary: "src/main.rs".to_string(),
            },
            elapsed_ms: 200,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("Action"));
        assert!(json.contains("read_file"));
        let deserialized: SubagentEvent = serde_json::from_str(&json).unwrap();
        match deserialized.event_type {
            SubagentEventType::Action {
                tool_name,
                params_summary,
            } => {
                assert_eq!(tool_name, "read_file");
                assert_eq!(params_summary, "src/main.rs");
            }
            _ => panic!("expected Action"),
        }
    }

    #[test]
    fn test_subagent_event_type_tool_result_serialize() {
        let event = SubagentEvent {
            event_type: SubagentEventType::ToolResult {
                tool_name: "read_file".to_string(),
                success: true,
                summary: "file read successfully".to_string(),
            },
            elapsed_ms: 300,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("ToolResult"));
        assert!(json.contains("read_file"));
        assert!(json.contains("true"));
        let deserialized: SubagentEvent = serde_json::from_str(&json).unwrap();
        match deserialized.event_type {
            SubagentEventType::ToolResult {
                tool_name,
                success,
                summary,
            } => {
                assert_eq!(tool_name, "read_file");
                assert!(success);
                assert_eq!(summary, "file read successfully");
            }
            _ => panic!("expected ToolResult"),
        }
    }

    #[test]
    fn test_subagent_event_type_error_serialize() {
        let event = SubagentEvent {
            event_type: SubagentEventType::Error {
                message: "timeout occurred".to_string(),
                error_type: ErrorType::Timeout,
            },
            elapsed_ms: 400,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("Error"));
        assert!(json.contains("Timeout"));
        let deserialized: SubagentEvent = serde_json::from_str(&json).unwrap();
        match deserialized.event_type {
            SubagentEventType::Error {
                message,
                error_type,
            } => {
                assert_eq!(message, "timeout occurred");
                assert!(matches!(error_type, ErrorType::Timeout));
            }
            _ => panic!("expected Error"),
        }
    }

    #[test]
    fn test_subagent_event_type_error_budget_exceeded() {
        let event = SubagentEvent {
            event_type: SubagentEventType::Error {
                message: "budget exceeded".to_string(),
                error_type: ErrorType::BudgetExceeded {
                    limit_k: 10,
                    used: 15,
                },
            },
            elapsed_ms: 500,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("BudgetExceeded"));
        assert!(json.contains("10"));
        assert!(json.contains("15"));
        let deserialized: SubagentEvent = serde_json::from_str(&json).unwrap();
        match deserialized.event_type {
            SubagentEventType::Error {
                error_type: ErrorType::BudgetExceeded { limit_k, used },
                ..
            } => {
                assert_eq!(limit_k, 10);
                assert_eq!(used, 15);
            }
            _ => panic!("expected BudgetExceeded"),
        }
    }

    #[test]
    fn test_subagent_event_type_completion_serialize() {
        let event = SubagentEvent {
            event_type: SubagentEventType::Completion {
                status: "completed".to_string(),
                summary: Some("all done".to_string()),
            },
            elapsed_ms: 600,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("Completion"));
        assert!(json.contains("completed"));
        assert!(json.contains("all done"));
        let deserialized: SubagentEvent = serde_json::from_str(&json).unwrap();
        match deserialized.event_type {
            SubagentEventType::Completion { status, summary } => {
                assert_eq!(status, "completed");
                assert_eq!(summary, Some("all done".to_string()));
            }
            _ => panic!("expected Completion"),
        }
    }

    #[test]
    fn test_subagent_event_type_completion_no_summary() {
        let event = SubagentEvent {
            event_type: SubagentEventType::Completion {
                status: "failed".to_string(),
                summary: None,
            },
            elapsed_ms: 700,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("failed"));
        // summary should be null
        assert!(json.contains("\"summary\":null") || !json.contains("all done"));
        let deserialized: SubagentEvent = serde_json::from_str(&json).unwrap();
        match deserialized.event_type {
            SubagentEventType::Completion { status, summary } => {
                assert_eq!(status, "failed");
                assert_eq!(summary, None);
            }
            _ => panic!("expected Completion"),
        }
    }

    #[test]
    fn test_error_type_variants() {
        assert!(matches!(ErrorType::Timeout, ErrorType::Timeout));
        assert!(matches!(ErrorType::Unknown, ErrorType::Unknown));
        assert!(matches!(
            ErrorType::BudgetExceeded {
                limit_k: 5,
                used: 10
            },
            ErrorType::BudgetExceeded { .. }
        ));
        assert!(matches!(
            ErrorType::Stuck {
                reason: String::new()
            },
            ErrorType::Stuck { .. }
        ));
        assert!(matches!(
            ErrorType::ToolError {
                tool: String::new(),
                message: String::new()
            },
            ErrorType::ToolError { .. }
        ));
        assert!(matches!(
            ErrorType::ParseError {
                message: String::new()
            },
            ErrorType::ParseError { .. }
        ));
    }

    #[test]
    fn test_error_type_serialization() {
        // Test Timeout
        let json = serde_json::to_string(&ErrorType::Timeout).unwrap();
        assert_eq!(json, "\"Timeout\"");

        // Test Unknown
        let json = serde_json::to_string(&ErrorType::Unknown).unwrap();
        assert_eq!(json, "\"Unknown\"");

        // Test BudgetExceeded
        let be = ErrorType::BudgetExceeded {
            limit_k: 10,
            used: 15,
        };
        let json = serde_json::to_string(&be).unwrap();
        assert!(json.contains("BudgetExceeded"));
        let deserialized: ErrorType = serde_json::from_str(&json).unwrap();
        match deserialized {
            ErrorType::BudgetExceeded { limit_k, used } => {
                assert_eq!(limit_k, 10);
                assert_eq!(used, 15);
            }
            _ => panic!("expected BudgetExceeded"),
        }
    }

    #[test]
    fn test_error_info_struct() {
        let info = ErrorInfo {
            error_type: ErrorType::Timeout,
            message: "timed out after 30s".to_string(),
            last_tool: Some("read_file".to_string()),
            last_params: Some("src/main.rs".to_string()),
            round: 5,
            retryable: true,
            ..Default::default()
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("Timeout"));
        assert!(json.contains("timed out after 30s"));
        assert!(json.contains("read_file"));
        assert!(json.contains("5"));
        assert!(json.contains("true"));

        let deserialized: ErrorInfo = serde_json::from_str(&json).unwrap();
        assert!(matches!(deserialized.error_type, ErrorType::Timeout));
        assert_eq!(deserialized.message, "timed out after 30s");
        assert_eq!(deserialized.last_tool, Some("read_file".to_string()));
        assert_eq!(deserialized.last_params, Some("src/main.rs".to_string()));
        assert_eq!(deserialized.round, 5);
        assert!(deserialized.retryable);
    }

    #[test]
    fn test_error_info_minimal() {
        let info = ErrorInfo {
            error_type: ErrorType::Unknown,
            message: "something went wrong".to_string(),
            last_tool: None,
            last_params: None,
            round: 0,
            retryable: false,
            ..Default::default()
        };
        let json = serde_json::to_string(&info).unwrap();
        let deserialized: ErrorInfo = serde_json::from_str(&json).unwrap();
        assert!(matches!(deserialized.error_type, ErrorType::Unknown));
        assert_eq!(deserialized.round, 0);
        assert!(!deserialized.retryable);
        assert!(deserialized.last_tool.is_none());
        assert!(deserialized.last_params.is_none());
    }

    #[test]
    fn test_subagent_progress_new_fields() {
        let progress = SubagentProgress {
            node_id: "node1".to_string(),
            parent_id: None,
            label: "test".to_string(),
            status: SubagentStatus::Running,
            round: Some(1),
            max_rounds: Some(10),
            current_tool: Some("read_file".to_string()),
            current_params: Some("src/main.rs".to_string()),
            action_log: vec![],
            text_snapshot: Some("working".to_string()),
            started_at: 1000,
            elapsed_ms: 500,
            metadata: None,
            progress_delta: Some(0.5),
            token_budget_k: Some(10),
            cumulative_tokens: 5000,
            error_details: None,
            events: vec![],
            messages: vec![],
            consumed_message_ids: Vec::new(),
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
        };
        let json = serde_json::to_string(&progress).unwrap();
        assert!(json.contains("progress_delta"));
        assert!(json.contains("token_budget_k"));
        assert!(json.contains("cumulative_tokens"));
        assert!(json.contains("error_details"));
        assert!(json.contains("events"));
        assert!(json.contains("0.5"));
        assert!(json.contains("10"));
        assert!(json.contains("5000"));

        let deserialized: SubagentProgress = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.progress_delta, Some(0.5));
        assert_eq!(deserialized.token_budget_k, Some(10));
        assert_eq!(deserialized.cumulative_tokens, 5000);
        assert!(deserialized.error_details.is_none());
        assert!(deserialized.events.is_empty());
    }

    #[test]
    fn test_subagent_progress_new_fields_defaults() {
        let progress = SubagentProgress {
            node_id: "node1".to_string(),
            parent_id: None,
            label: "test".to_string(),
            status: SubagentStatus::Running,
            round: Some(1),
            max_rounds: Some(10),
            current_tool: None,
            current_params: None,
            action_log: vec![],
            text_snapshot: None,
            started_at: 1000,
            elapsed_ms: 500,
            metadata: None,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error_details: None,
            events: vec![],
            messages: vec![],
            consumed_message_ids: Vec::new(),
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
        };
        let json = serde_json::to_string(&progress).unwrap();
        let deserialized: SubagentProgress = serde_json::from_str(&json).unwrap();
        assert!(deserialized.progress_delta.is_none());
        assert!(deserialized.token_budget_k.is_none());
        assert_eq!(deserialized.cumulative_tokens, 0);
        assert!(deserialized.error_details.is_none());
        assert!(deserialized.events.is_empty());
    }

    #[test]
    fn consumed_message_ids_serializes_and_omits_when_empty() {
        let mut p = SubagentProgress {
            model_routing: None,
            consumed_message_ids: vec!["m-1".to_string(), "m-2".to_string()],
            node_id: "n".to_string(),
            parent_id: None,
            label: String::new(),
            status: SubagentStatus::Running,
            round: None,
            max_rounds: None,
            current_tool: None,
            current_params: None,
            action_log: vec![],
            text_snapshot: None,
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            started_at: 0,
            elapsed_ms: 0,
            metadata: None,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error_details: None,
            events: vec![],
            messages: vec![],
        };
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(
            json["consumed_message_ids"],
            serde_json::json!(["m-1", "m-2"])
        );

        p.consumed_message_ids.clear();
        let json = serde_json::to_value(&p).unwrap();
        assert!(
            json.get("consumed_message_ids").is_none(),
            "empty -> omitted"
        );

        let legacy = serde_json::to_value(&p).unwrap();
        let back: SubagentProgress = serde_json::from_value(legacy).unwrap();
        assert!(back.consumed_message_ids.is_empty(), "missing -> default");
    }

    #[test]
    fn test_subagent_status_variants() {
        assert_eq!(SubagentStatus::Pending, SubagentStatus::Pending);
        assert_eq!(SubagentStatus::Running, SubagentStatus::Running);
        assert_eq!(SubagentStatus::Completed, SubagentStatus::Completed);
        assert_eq!(SubagentStatus::Failed, SubagentStatus::Failed);
        assert_eq!(SubagentStatus::Cancelled, SubagentStatus::Cancelled);
        assert_ne!(SubagentStatus::Pending, SubagentStatus::Running);
    }

    #[test]
    fn test_subagent_status_terminal_semantics() {
        for status in [
            SubagentStatus::Pending,
            SubagentStatus::Running,
            SubagentStatus::WaitingForChildren,
            SubagentStatus::Finalizing,
            SubagentStatus::Cancelling,
        ] {
            assert!(!status.is_terminal(), "{status:?} must remain active");
        }

        for status in [
            SubagentStatus::Completed,
            SubagentStatus::Failed,
            SubagentStatus::Cancelled,
        ] {
            assert!(status.is_terminal(), "{status:?} must be terminal");
        }
    }

    // ── contract tests for error_details population ──

    /// Verify the ErrorInfo construction formula used in subagent_loop and task.rs/pipeline.rs.
    #[test]
    fn test_error_details_construction_formula() {
        let error_msg = Some("Token budget exceeded: limit 10k, used 15k".to_string());
        let current_tool = Some("read_file".to_string());
        let current_params = Some("src/main.rs".to_string());
        let round = 5usize;

        let details = error_msg.as_ref().map(|msg| ErrorInfo {
            error_type: ErrorType::Unknown,
            message: msg.clone(),
            last_tool: current_tool.clone(),
            last_params: current_params.clone(),
            round: round as u32,
            retryable: true,
            ..Default::default()
        });

        assert!(
            details.is_some(),
            "error_details should be Some when error_msg is Some"
        );
        let d = details.unwrap();
        assert!(matches!(d.error_type, ErrorType::Unknown));
        assert_eq!(d.message, "Token budget exceeded: limit 10k, used 15k");
        assert_eq!(d.last_tool, Some("read_file".to_string()));
        assert_eq!(d.last_params, Some("src/main.rs".to_string()));
        assert_eq!(d.round, 5);
        assert!(d.retryable);
    }

    #[test]
    fn test_error_details_none_when_no_error() {
        let error_msg: Option<String> = None;
        let current_tool: Option<String> = None;
        let current_params: Option<String> = None;

        let details = error_msg.as_ref().map(|msg| ErrorInfo {
            error_type: ErrorType::Unknown,
            message: msg.clone(),
            last_tool: current_tool.clone(),
            last_params: current_params.clone(),
            round: 0,
            retryable: true,
            ..Default::default()
        });

        assert!(
            details.is_none(),
            "error_details should be None when error_msg is None"
        );
    }

    // ── progress_delta construction formula test ──

    #[test]
    fn test_progress_delta_computed_during_running_emit() {
        // Simulate the delta computation pattern from subagent_loop.rs:
        // tool_types_used tracks all tool types seen so far.
        // After a round with tools, the delta is computed and should be >0 if new types seen.
        let mut tool_types_used: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let round_tool_names = vec!["read_file".to_string(), "grep".to_string()];
        let round_tool_types: std::collections::HashSet<String> =
            round_tool_names.into_iter().collect();
        let new_types: Vec<&String> = round_tool_types.difference(&tool_types_used).collect();
        let delta = if tool_types_used.is_empty() {
            1.0f32
        } else {
            new_types.len() as f32 / tool_types_used.len() as f32
        };
        tool_types_used.extend(round_tool_types);

        // The delta should be 1.0 for the first round (new types / empty = 1.0)
        assert_eq!(delta, 1.0f32, "First round should have delta=1.0");

        // After the second round with the same tool types, delta should be 0.0
        let round_tool_names2 = vec!["read_file".to_string(), "grep".to_string()];
        let round_tool_types2: std::collections::HashSet<String> =
            round_tool_names2.into_iter().collect();
        let new_types2: Vec<&String> = round_tool_types2.difference(&tool_types_used).collect();
        let delta2 = if tool_types_used.is_empty() {
            1.0f32
        } else {
            new_types2.len() as f32 / tool_types_used.len() as f32
        };
        assert_eq!(delta2, 0.0f32, "Repeated tool types should yield delta=0.0");
    }

    #[test]
    fn model_routing_info_round_trips_with_fallback_reason() {
        let info = ModelRoutingInfo {
            provider: "kimi".to_string(),
            model: "kimi-k3".to_string(),
            tier: Some(crate::config::models::ModelTier::Heavy),
            route_source: RouteSource::TypeDefault,
            fallback_reason: Some(FallbackReason::TierUnavailable(
                crate::config::models::ModelTier::Heavy,
            )),
            cross_provider: true,
            score: Some(0.82),
            returned_to_session: false,
        };
        let json = serde_json::to_string(&info).unwrap();
        let back: ModelRoutingInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back, info);
    }

    #[test]
    fn model_routing_info_tier_unavailable_serializes_externally_tagged() {
        let info = ModelRoutingInfo {
            provider: "kimi".to_string(),
            model: "kimi-k3".to_string(),
            tier: Some(crate::config::models::ModelTier::Heavy),
            route_source: RouteSource::TypeDefault,
            fallback_reason: Some(FallbackReason::TierUnavailable(
                crate::config::models::ModelTier::Heavy,
            )),
            cross_provider: true,
            score: None,
            returned_to_session: false,
        };
        let v = serde_json::to_value(&info).unwrap();
        assert_eq!(v["route_source"], "type_default");
        assert_eq!(v["tier"], "heavy");
        assert_eq!(v["fallback_reason"]["tier_unavailable"], "heavy");
    }

    #[test]
    fn subagent_progress_omits_model_routing_when_none() {
        let p = SubagentProgress {
            consumed_message_ids: vec![],
            node_id: "n".to_string(),
            parent_id: None,
            label: String::new(),
            status: SubagentStatus::Running,
            round: None,
            max_rounds: None,
            current_tool: None,
            current_params: None,
            action_log: Vec::new(),
            text_snapshot: None,
            started_at: 0,
            elapsed_ms: 0,
            metadata: None,
            progress_delta: None,
            token_budget_k: None,
            cumulative_tokens: 0,
            error_details: None,
            events: Vec::new(),
            messages: Vec::new(),
            text_delta: None,
            reasoning_delta: None,
            llm_phase: None,
            model_routing: None,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("model_routing"));
    }

    #[test]
    fn cross_provider_return_variant_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&FallbackReason::CrossProviderReturn).unwrap(),
            "\"cross_provider_return\""
        );
    }
}
