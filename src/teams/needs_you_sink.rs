//! Protocol-level contract between the two human-decision bridges and the
//! persistent Needs you inbox (change `needs-you-core`).
//!
//! `PermissionBridge` (`teams/`) and `InteractionBridge` (`daemon/`) both
//! block a run until a human decides. The inbox that outlives the daemon
//! lives in `daemon/`, so the bridges cannot hold the concrete store without
//! reversing the `teams → daemon` dependency rule. Instead each bridge
//! accepts an `Arc<dyn NeedsYouSink>` and reports lifecycle transitions; the
//! daemon's `NeedsYouStore` implements the trait.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Which bridge produced the entry; decides how clients render `payload`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedsYouKind {
    /// `ask_user_question` blocking a server-side loop; `payload` is a
    /// serialized `QuestionPayload`.
    Question,
    /// Subagent policy `Ask` escalated to the user; `payload` is a
    /// serialized `StructuredApproval` (with `command` truncated).
    Permission,
    /// Terminal automation output; already resolved and never a human decision.
    AutomationResult,
    /// Forward-compatible placeholder. Unknown entries remain visible but are
    /// never interpreted as questions/permissions or injected as human answers.
    #[serde(other)]
    Unknown,
}

/// Lifecycle of an inbox entry. `pending` entries never expire by time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NeedsYouStatus {
    Pending,
    Resolved,
}

/// One Needs you inbox item — the unit the store persists and the list
/// endpoint returns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NeedsYouEntry {
    /// The bridge `request_id`; unique and stable across daemon restarts.
    pub id: String,
    pub kind: NeedsYouKind,
    pub session_id: String,
    /// Project (working dir) the session belongs to, empty when unknown.
    pub project: String,
    /// Human-readable one-liner (question text / `human_summary`).
    pub summary: String,
    /// Kind-specific rendering payload (`QuestionPayload` / `StructuredApproval`).
    pub payload: serde_json::Value,
    pub status: NeedsYouStatus,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub resolved_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub resolution: Option<serde_json::Value>,
    /// When the agent actually saw the answer (injected into a turn's input
    /// context). `None` while resolved-but-undelivered: such entries never
    /// expire and never count toward retention. `#[serde(default)]` keeps
    /// files written before this field loadable. Non-interactive automation
    /// results need no agent delivery and are immediately retention-eligible;
    /// their timestamp does not imply injection into a session. Question and
    /// permission delivery semantics are unchanged.
    #[serde(default)]
    pub delivered_at: Option<DateTime<Utc>>,
}

/// Maximum length of `payload.command` persisted for permission entries
/// (design D6): the inbox shows a summary, the live prompt shows the full
/// command.
pub const COMMAND_SUMMARY_MAX_CHARS: usize = 200;

/// Truncate a command line for inbox persistence (design D6).
pub fn command_summary(command: &str) -> String {
    truncate_chars(command, COMMAND_SUMMARY_MAX_CHARS)
}

/// Truncate to at most `max` characters (Unicode-safe, no `char_indices`
/// slicing panics).
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect()
}

/// Receiver of inbox lifecycle transitions from a bridge.
///
/// Callbacks are synchronous and must not block: the store implementation
/// does a small in-memory mutation plus an atomic file write.
pub trait NeedsYouSink: Send + Sync {
    /// A decision request is now waiting for a human.
    fn on_pending(&self, entry: NeedsYouEntry);
    /// A human answered. Fired exactly once per `id`, on the first resolve.
    fn on_resolved(&self, id: &str, resolution: &serde_json::Value);
    /// The store dropped an old resolved entry (retention pruning).
    fn on_pruned(&self, id: &str);
}

/// Convenience for bridges that keep the sink optional.
pub type SharedNeedsYouSink = Arc<dyn NeedsYouSink>;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> NeedsYouEntry {
        NeedsYouEntry {
            id: "req-1".into(),
            kind: NeedsYouKind::Question,
            session_id: "s-1".into(),
            project: "/repo".into(),
            summary: "pick one".into(),
            payload: serde_json::json!({ "question": "pick one", "options": [] }),
            status: NeedsYouStatus::Pending,
            created_at: DateTime::parse_from_rfc3339("2026-12-27T10:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            resolved_at: None,
            resolution: None,
            delivered_at: None,
        }
    }

    #[test]
    fn entry_serde_roundtrip_pending() {
        let entry = sample();
        let json = serde_json::to_string(&entry).unwrap();
        let back: NeedsYouEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back, entry);
        assert!(json.contains("\"kind\":\"question\""));
        assert!(json.contains("\"status\":\"pending\""));
    }

    #[test]
    fn entry_serde_roundtrip_resolved() {
        let mut entry = sample();
        entry.status = NeedsYouStatus::Resolved;
        entry.resolved_at = Some(Utc::now());
        entry.resolution = Some(serde_json::json!({ "selected": ["A"] }));
        entry.delivered_at = None;
        let back: NeedsYouEntry =
            serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
        assert_eq!(back.status, NeedsYouStatus::Resolved);
        assert_eq!(back.resolution.as_ref().unwrap()["selected"][0], "A");
        assert_eq!(back.delivered_at, None);
    }

    #[test]
    fn legacy_entry_without_optional_fields_loads() {
        // Older / hand-written files may omit `resolved_at` / `resolution`.
        let json = r#"{
            "id": "x", "kind": "permission", "session_id": "s", "project": "",
            "summary": "file_write: outside workspace",
            "payload": { "tool": "file_write" },
            "status": "pending",
            "created_at": "2026-12-27T10:00:00Z"
        }"#;
        let entry: NeedsYouEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.resolved_at, None);
        assert_eq!(entry.resolution, None);
        assert_eq!(
            entry.delivered_at, None,
            "legacy file without delivered_at loads as None"
        );
        assert_eq!(entry.kind, NeedsYouKind::Permission);
    }

    #[test]
    fn command_summary_truncates_at_char_boundary() {
        let long: String = "é".repeat(COMMAND_SUMMARY_MAX_CHARS + 10);
        assert_eq!(
            command_summary(&long).chars().count(),
            COMMAND_SUMMARY_MAX_CHARS
        );
        assert_eq!(command_summary("ls -la"), "ls -la");
        assert_eq!(command_summary(""), "");
    }
}
