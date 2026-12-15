//! Attribution metadata for LLM usage records.
//!
//! Only attribution identifiers live here — never prompts, responses, tool
//! output, credentials or headers.

use serde::{Deserialize, Serialize};

/// Session id used when a call has no usable session attribution.
pub const UNATTRIBUTED_SESSION: &str = "__unattributed__";

/// What a recorded LLM call was made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UsagePurpose {
    #[default]
    Main,
    Subagent,
    Compaction,
    Memory,
    Planner,
    Rlm,
    WebFetch,
    Voice,
    Knowledge,
    Mcp,
    Other,
}

impl UsagePurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Subagent => "subagent",
            Self::Compaction => "compaction",
            Self::Memory => "memory",
            Self::Planner => "planner",
            Self::Rlm => "rlm",
            Self::WebFetch => "web_fetch",
            Self::Voice => "voice",
            Self::Knowledge => "knowledge",
            Self::Mcp => "mcp",
            Self::Other => "other",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "main" => Self::Main,
            "subagent" => Self::Subagent,
            "compaction" => Self::Compaction,
            "memory" => Self::Memory,
            "planner" => Self::Planner,
            "rlm" => Self::Rlm,
            "web_fetch" | "webfetch" => Self::WebFetch,
            "voice" => Self::Voice,
            "knowledge" => Self::Knowledge,
            "mcp" | "mcp_sampling" => Self::Mcp,
            _ => Self::Other,
        }
    }
}

/// Context attached to an [`crate::api::ApiClient`] or agent runtime.
///
/// For subagents, `session_id` is always the *parent* (root) session id;
/// `purpose = Subagent` and `agent` identify the child instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageContext {
    pub session_id: Option<String>,
    #[serde(default)]
    pub purpose: UsagePurpose,
    pub agent: Option<String>,
    pub project_path: Option<String>,
}

impl Default for UsageContext {
    fn default() -> Self {
        Self {
            session_id: None,
            purpose: UsagePurpose::Main,
            agent: None,
            project_path: None,
        }
    }
}

impl UsageContext {
    pub fn main(session_id: impl Into<String>) -> Self {
        Self {
            session_id: Some(session_id.into()),
            purpose: UsagePurpose::Main,
            agent: None,
            project_path: None,
        }
    }

    pub fn unattributed() -> Self {
        Self::default()
    }

    pub fn with_purpose(mut self, purpose: UsagePurpose) -> Self {
        self.purpose = purpose;
        self
    }

    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }

    pub fn with_project_path(mut self, project_path: impl Into<String>) -> Self {
        self.project_path = Some(project_path.into());
        self
    }

    /// Effective session id; missing/blank falls back to the unattributed
    /// sentinel so usage is never lost.
    pub fn effective_session_id(&self) -> String {
        self.session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(UNATTRIBUTED_SESSION)
            .to_string()
    }

    /// Derive a subagent context. The parent session id always wins (nested
    /// subagents keep propagating the same root session), even when the child
    /// has its own internal child session id.
    pub fn for_subagent(&self, _child_session_id: Option<&str>, agent: Option<&str>) -> Self {
        // Never fall back to the child's internal id: without a parent session
        // the call is unattributed rather than misattributed to a child.
        let session_id = self
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self {
            session_id,
            purpose: UsagePurpose::Subagent,
            agent: agent.map(str::to_string).or_else(|| self.agent.clone()),
            project_path: self.project_path.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_session_uses_sentinel() {
        assert_eq!(
            UsageContext::default().effective_session_id(),
            UNATTRIBUTED_SESSION
        );
        let blank = UsageContext {
            session_id: Some("   ".into()),
            ..Default::default()
        };
        assert_eq!(blank.effective_session_id(), UNATTRIBUTED_SESSION);
    }

    #[test]
    fn subagent_always_uses_parent_session_and_nested_propagates() {
        let parent = UsageContext::main("parent-session").with_project_path("/proj");
        let child = parent.for_subagent(Some("child-internal"), Some("explorer"));
        assert_eq!(child.effective_session_id(), "parent-session");
        assert_eq!(child.purpose, UsagePurpose::Subagent);
        assert_eq!(child.agent.as_deref(), Some("explorer"));
        assert_eq!(child.project_path.as_deref(), Some("/proj"));

        let grandchild = child.for_subagent(Some("grandchild-internal"), Some("worker"));
        assert_eq!(grandchild.effective_session_id(), "parent-session");
        assert_eq!(grandchild.purpose, UsagePurpose::Subagent);
        assert_eq!(grandchild.agent.as_deref(), Some("worker"));

        // A missing/blank parent must never adopt the child's internal id.
        let orphan = UsageContext::default().for_subagent(Some("child-internal"), Some("worker"));
        assert_eq!(orphan.effective_session_id(), UNATTRIBUTED_SESSION);
        let blank_parent = UsageContext {
            session_id: Some("   ".into()),
            ..Default::default()
        }
        .for_subagent(Some("child-internal"), Some("worker"));
        assert_eq!(blank_parent.effective_session_id(), UNATTRIBUTED_SESSION);
    }
}
