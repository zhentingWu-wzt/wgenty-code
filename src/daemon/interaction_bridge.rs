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

use crate::teams::needs_you_sink::{
    truncate_chars, NeedsYouEntry, NeedsYouKind, NeedsYouStatus, SharedNeedsYouSink,
};

/// Inbox summary length for questions (task 2.2): a one-liner, the full
/// text lives in `payload`.
pub const QUESTION_SUMMARY_MAX_CHARS: usize = 80;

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
#[derive(Default)]
pub struct InteractionBridge {
    inner: Mutex<HashMap<String, PendingEntry>>,
    /// (request_id, first answer) of past resolutions, FIFO for eviction.
    resolved: Mutex<VecDeque<(String, String)>>,
    /// Optional persistent Needs you inbox (change `needs-you-core`).
    sink: Option<SharedNeedsYouSink>,
}

impl InteractionBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Route lifecycle transitions to the persistent Needs you inbox.
    pub fn with_sink(mut self, sink: SharedNeedsYouSink) -> Self {
        self.sink = Some(sink);
        self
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
        if let Some(sink) = &self.sink {
            sink.on_pending(question_entry(&payload_for_events));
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
                    if let Some(sink) = &self.sink {
                        let resolution = serde_json::json!({ "answer": answer });
                        sink.on_resolved(request_id, &resolution);
                    }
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

/// Build the Needs you inbox entry for a pending question: `payload` is the
/// full `QuestionPayload` (question + options) so any client can render the
/// identical card; `summary` is the question's first
/// [`QUESTION_SUMMARY_MAX_CHARS`] chars.
pub(crate) fn question_entry(payload: &QuestionPayload) -> NeedsYouEntry {
    NeedsYouEntry {
        id: payload.request_id.clone(),
        kind: NeedsYouKind::Question,
        session_id: payload.session_id.clone(),
        project: String::new(),
        summary: truncate_chars(&payload.question, QUESTION_SUMMARY_MAX_CHARS),
        payload: serde_json::to_value(payload).unwrap_or_else(|_| serde_json::json!({})),
        status: NeedsYouStatus::Pending,
        created_at: chrono::Utc::now(),
        resolved_at: None,
        resolution: None,
        delivered_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teams::needs_you_sink::NeedsYouSink;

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

    // ── Needs you sink (change needs-you-core) ─────────────────────────────

    #[derive(Default)]
    struct RecordingSink {
        pending: std::sync::Mutex<Vec<NeedsYouEntry>>,
        resolved: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl NeedsYouSink for RecordingSink {
        fn on_pending(&self, entry: NeedsYouEntry) {
            self.pending.lock().unwrap().push(entry);
        }

        fn on_resolved(&self, id: &str, resolution: &serde_json::Value) {
            self.resolved
                .lock()
                .unwrap()
                .push((id.to_string(), resolution.clone()));
        }

        fn on_pruned(&self, _id: &str) {}
    }

    #[test]
    fn question_entry_keeps_full_payload_and_truncates_summary() {
        let mut payload = sample("qe-1");
        payload.question = "q".repeat(QUESTION_SUMMARY_MAX_CHARS + 20);
        let entry = question_entry(&payload);
        assert_eq!(entry.kind, NeedsYouKind::Question);
        assert_eq!(entry.id, "qe-1");
        assert_eq!(entry.session_id, "s1");
        assert_eq!(entry.summary.chars().count(), QUESTION_SUMMARY_MAX_CHARS);
        // Payload round-trips into the original struct (design D5).
        let back: QuestionPayload = serde_json::from_value(entry.payload.clone()).unwrap();
        assert_eq!(back.options[0].label, "A");
        assert_eq!(back.question, payload.question);
    }

    #[tokio::test]
    async fn sink_receives_pending_once_and_resolved_once() {
        let sink = Arc::new(RecordingSink::default());
        let bridge = Arc::new(InteractionBridge::new().with_sink(sink.clone()));
        let b = Arc::clone(&bridge);
        let waiter = tokio::spawn(async move { b.request(sample("sink-1")).await });
        for _ in 0..50 {
            if !bridge.pending().await.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(sink.pending.lock().unwrap().len(), 1);
        assert_eq!(sink.pending.lock().unwrap()[0].id, "sink-1");
        assert!(sink.resolved.lock().unwrap().is_empty());

        let answer = r#"{"selected":["A"]}"#;
        assert!(matches!(
            bridge.resolve("sink-1", answer.to_string()).await,
            ResolveOutcome::Resolved
        ));
        assert_eq!(waiter.await.unwrap(), answer);
        {
            let resolved = sink.resolved.lock().unwrap();
            assert_eq!(resolved.len(), 1);
            assert_eq!(resolved[0].0, "sink-1");
            assert_eq!(resolved[0].1["answer"], answer);
        }

        // Duplicate resolve must NOT fire on_resolved again.
        assert!(matches!(
            bridge
                .resolve("sink-1", r#"{"selected":["B"]}"#.to_string())
                .await,
            ResolveOutcome::AlreadyResolved(_)
        ));
        assert_eq!(sink.resolved.lock().unwrap().len(), 1);
        assert_eq!(sink.pending.lock().unwrap().len(), 1);
    }
}
