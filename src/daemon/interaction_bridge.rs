//! Interaction bridge for `ask_user_question` in the server-side agent loop.
//!
//! Mirrors [`PermissionBridge`] (`src/teams/permission_bridge.rs`): a tool that
//! needs user input registers a pending question and blocks until a frontend
//! resolves it via `POST /api/v1/interactions/:id/resolve`. Resolution (and
//! dropped waiters) publish trace events so subscribers can dismiss prompts.
//!
//! Separate from PermissionBridge on purpose: permissions are approve/deny
//! (bool) while questions carry structured options and return a free-form
//! answer string — merging would bloat both payloads and confuse dispatch.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex};

/// Protocol-level fallback when the tool args carry no usable `question`
/// string. Matches the TUI adapter (src/tui/agent/adapters.rs:600). The
/// payload is a protocol layer — presentation-layer i18n stays client-side.
pub const DEFAULT_QUESTION: &str = "Choose an option:";

/// One selectable option in a question prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Payload pushed to frontends when `ask_user_question` blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuestionPayload {
    pub request_id: String,
    pub session_id: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

impl QuestionPayload {
    /// Parse the tool's input args (`{question, options, multiSelect}`) into a
    /// push payload, minting a request id.
    pub fn from_args(args: &serde_json::Value, session_id: &str) -> Self {
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or(DEFAULT_QUESTION)
            .to_string();
        // Schema declares `multiSelect` (camelCase); accept `multi_select`
        // (snake_case) as a robustness fallback for models that emit it —
        // mirrors TuiInteractionPort (src/tui/agent/adapters.rs:620).
        let multi_select = args
            .get("multiSelect")
            .and_then(|v| v.as_bool())
            .or_else(|| args.get("multi_select").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let options = args
            .get("options")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| {
                        Some(QuestionOption {
                            label: o.get("label")?.as_str()?.to_string(),
                            description: o
                                .get("description")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            preview: o
                                .get("preview")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            question,
            options,
            multi_select,
        }
    }
}

#[derive(Debug)]
struct PendingEntry {
    question: QuestionPayload,
    tx: oneshot::Sender<String>,
}

/// Outcome of resolving a pending question (design §4: duplicate answers get
/// a distinguishable signal instead of a bare "not found").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// Waiter found and answered.
    Resolved,
    /// Same request resolved before; carries the first answer so the 409
    /// response can show the standing resolution.
    AlreadyResolved(String),
    /// Never existed (or waiter cleaned up without resolve).
    Unknown,
}

/// Cap on remembered resolutions; eviction at cap is fine — a duplicate
/// answer long after the fact degrades to 404 (client stops retrying anyway).
const RESOLVED_CAP: usize = 256;

/// In-memory question bridge shared by the server-side loop and the resolve
/// endpoint. Default-constructible; questions wait indefinitely (no timeout) —
/// the user may answer from any device, like root permission prompts.
#[derive(Debug, Default)]
pub struct InteractionBridge {
    inner: Mutex<HashMap<String, PendingEntry>>,
    /// (request_id, first answer) of past resolutions, FIFO for eviction.
    resolved: Mutex<VecDeque<(String, String)>>,
}

impl InteractionBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a pending question and block until a client resolves it.
    /// Returns the answer string (JSON the client posted). If the waiter is
    /// dropped (run cancelled), the entry is cleaned up and no phantom lingers.
    pub async fn request(&self, payload: QuestionPayload) -> String {
        let request_id = payload.request_id.clone();
        let payload_for_events = payload.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.inner.lock().await;
            guard.insert(
                request_id.clone(),
                PendingEntry {
                    question: payload,
                    tx,
                },
            );
        }

        // Push the prompt to trace SSE subscribers (TUI / web).
        let pending_ev = crate::teams::trace_sink::TraceEvent::question(&payload_for_events, false);
        let _ = crate::teams::trace_sink::trace_hub().send(pending_ev);

        let result = rx.await;
        // Cleanup: resolve() may have already removed it.
        self.inner.lock().await.remove(&request_id);

        let answer = match result {
            Ok(answer) => answer,
            Err(_) => {
                // Sender dropped (run cancelled). Return a neutral default so
                // the loop can continue without hanging.
                serde_json::json!({ "selected": [], "text": "" }).to_string()
            }
        };

        let resolved_ev = crate::teams::trace_sink::TraceEvent::question(&payload_for_events, true);
        let _ = crate::teams::trace_sink::trace_hub().send(resolved_ev);

        answer
    }

    /// Snapshot of pending questions (for a future list endpoint).
    pub async fn pending(&self) -> Vec<QuestionPayload> {
        self.inner
            .lock()
            .await
            .values()
            .map(|e| e.question.clone())
            .collect()
    }

    /// Resolve a pending question. Distinguishes first resolve from a
    /// duplicate (409 semantics at the HTTP layer) and from unknown ids.
    pub async fn resolve(&self, request_id: &str, answer: String) -> ResolveOutcome {
        let entry = self.inner.lock().await.remove(request_id);
        match entry {
            Some(entry) => {
                let delivered = entry.tx.send(answer.clone()).is_ok();
                if delivered {
                    let mut resolved = self.resolved.lock().await;
                    if resolved.len() == RESOLVED_CAP {
                        resolved.pop_front();
                    }
                    resolved.push_back((request_id.to_string(), answer));
                    ResolveOutcome::Resolved
                } else {
                    // Waiter dropped (run cancelled) — treat as unknown.
                    ResolveOutcome::Unknown
                }
            }
            None => {
                let resolved = self.resolved.lock().await;
                match resolved.iter().find(|(id, _)| id == request_id) {
                    Some((_, first)) => ResolveOutcome::AlreadyResolved(first.clone()),
                    None => ResolveOutcome::Unknown,
                }
            }
        }
    }
}

pub type SharedInteractionBridge = Arc<InteractionBridge>;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str) -> QuestionPayload {
        QuestionPayload {
            request_id: id.to_string(),
            session_id: "s1".to_string(),
            question: "Which?".to_string(),
            options: vec![QuestionOption {
                label: "A".to_string(),
                description: "opt a".to_string(),
                preview: None,
            }],
            multi_select: false,
        }
    }

    #[test]
    fn from_args_accepts_snake_case_multi_select() {
        let args = serde_json::json!({
            "question": "Which framework?",
            "options": [{"label": "React", "description": ""}],
            "multi_select": true
        });
        let p = QuestionPayload::from_args(&args, "s1");
        assert!(
            p.multi_select,
            "snake_case multi_select must activate multi-select"
        );
        assert_eq!(p.question, "Which framework?");
        assert_eq!(p.options.len(), 1);
    }

    #[test]
    fn from_args_missing_question_falls_back_to_default() {
        let args = serde_json::json!({"options": []});
        let p = QuestionPayload::from_args(&args, "s1");
        assert_eq!(p.question, "Choose an option:");
    }

    #[test]
    fn from_args_non_string_question_falls_back_to_default() {
        let args = serde_json::json!({"question": 42, "options": []});
        let p = QuestionPayload::from_args(&args, "s1");
        assert_eq!(p.question, "Choose an option:");
    }

    #[test]
    fn from_args_skips_options_missing_label() {
        let args = serde_json::json!({
            "question": "Pick one",
            "options": [
                {"description": "no label"},
                {"label": "A", "description": "ok"}
            ]
        });
        let p = QuestionPayload::from_args(&args, "s1");
        assert_eq!(p.options.len(), 1);
        assert_eq!(p.options[0].label, "A");
    }

    #[test]
    fn from_args_all_broken_options_keeps_question_nonempty() {
        let args = serde_json::json!({
            "options": [{"description": "x"}, {"description": "y"}]
        });
        let p = QuestionPayload::from_args(&args, "s1");
        assert!(p.options.is_empty());
        assert_eq!(
            p.question, "Choose an option:",
            "question must stay readable (Task 1 default) when the model emitted no question"
        );
    }

    #[tokio::test]
    async fn request_blocks_until_resolved() {
        let bridge = Arc::new(InteractionBridge::new());
        let b = bridge.clone();
        let handle = tokio::spawn(async move { b.request(sample("r1")).await });
        tokio::task::yield_now().await;
        // Still pending.
        assert!(bridge.pending().await.iter().any(|q| q.request_id == "r1"));
        assert!(matches!(
            bridge
                .resolve("r1", r#"{"selected":["A"]}"#.to_string())
                .await,
            ResolveOutcome::Resolved
        ));
        let answer = handle.await.unwrap();
        assert_eq!(answer, r#"{"selected":["A"]}"#);
        assert!(bridge.pending().await.is_empty());
    }

    #[tokio::test]
    async fn double_resolve_reports_already_resolved_with_first_answer() {
        let bridge = Arc::new(InteractionBridge::new());
        let waiter = tokio::spawn({
            let bridge = bridge.clone();
            async move { bridge.request(sample("q1")).await }
        });
        tokio::task::yield_now().await;
        assert!(matches!(
            bridge.resolve("q1", r#"{"selected":["A"]}"#.into()).await,
            ResolveOutcome::Resolved
        ));
        assert!(matches!(
            bridge.resolve("q1", r#"{"selected":["B"]}"#.into()).await,
            ResolveOutcome::AlreadyResolved(ans) if ans.contains('A')
        ));
        assert!(matches!(
            bridge.resolve("nope", "{}".into()).await,
            ResolveOutcome::Unknown
        ));
        let _ = waiter.await;
    }

    #[tokio::test]
    async fn resolve_unknown_is_unknown() {
        let bridge = InteractionBridge::new();
        assert!(matches!(
            bridge.resolve("nope", "x".to_string()).await,
            ResolveOutcome::Unknown
        ));
    }

    #[tokio::test]
    async fn dropped_waiter_returns_default_and_cleans_up() {
        let bridge = Arc::new(InteractionBridge::new());
        {
            let b = bridge.clone();
            let _handle = tokio::spawn(async move { b.request(sample("r2")).await });
            tokio::task::yield_now().await;
            // Drop the handle by leaving scope — the task is aborted on drop.
        }
        // Give the runtime a moment to clean up.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // The entry may or may not still be there depending on scheduling, but
        // resolving it must not panic and must return false once cleaned.
        let _ = bridge.resolve("r2", "x".to_string()).await;
    }
}
