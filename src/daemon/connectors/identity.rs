//! 准入控制：allowlist 身份判定（`allow_users` 为空即拒绝一切）。

use crate::daemon::connectors::context::InboundMessage;
use std::collections::{HashMap, HashSet};

/// Admission decision for an inbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allow {
    Yes,
    No(&'static str),
}

/// Allowlist-backed identity map for one connector platform.
pub struct IdentityMap {
    allow_users: HashSet<String>,
    allow_chats: HashSet<String>,
    display_names: HashMap<String, String>,
}

impl IdentityMap {
    pub fn new(
        allow_users: Vec<String>,
        allow_chats: Vec<String>,
        display_names: HashMap<String, String>,
    ) -> Self {
        Self {
            allow_users: allow_users
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            allow_chats: allow_chats
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            display_names,
        }
    }

    /// Decide whether `msg` may enter the pipeline.
    ///
    /// An empty (or all-blank) `allow_users` denies everything. Group chats must
    /// additionally match `allow_chats` (or `"*"`); DMs skip the chat check.
    pub fn check(&self, msg: &InboundMessage) -> Allow {
        if self.allow_users.is_empty() {
            return Allow::No("allow_users_empty");
        }
        if !self.allow_users.contains(&msg.user_id) {
            return Allow::No("user_not_allowed");
        }
        if msg.is_group
            && !self.allow_chats.contains("*")
            && !self.allow_chats.contains(&msg.chat_id)
        {
            return Allow::No("chat_not_allowed");
        }
        Allow::Yes
    }

    /// Configured display name, else the user id truncated to 16 characters.
    pub fn display_name(&self, user_id: &str) -> String {
        self.display_names
            .get(user_id)
            .cloned()
            .unwrap_or_else(|| user_id.chars().take(16).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::connectors::context::InboundMessage;

    fn msg(user: &str, chat: &str, is_group: bool) -> InboundMessage {
        InboundMessage {
            platform: "feishu".into(),
            user_id: user.into(),
            user_name: user.into(),
            chat_id: chat.into(),
            thread_id: None,
            text: "hi".into(),
            mentions_bot: true,
            is_group,
            message_id: Some("om_1".into()),
        }
    }

    #[test]
    fn empty_allow_users_denies_everything() {
        let map = IdentityMap::new(vec![], vec!["oc_1".into()], Default::default());
        assert_eq!(
            map.check(&msg("ou_1", "oc_1", false)),
            Allow::No("allow_users_empty")
        );
    }

    #[test]
    fn user_must_be_allowlisted() {
        let map = IdentityMap::new(vec!["ou_alice".into()], vec![], Default::default());
        assert_eq!(map.check(&msg("ou_alice", "oc_x", false)), Allow::Yes);
        assert_eq!(
            map.check(&msg("ou_bob", "oc_x", false)),
            Allow::No("user_not_allowed")
        );
    }

    #[test]
    fn group_requires_chat_match_or_star_and_dm_ignores_chat() {
        let strict = IdentityMap::new(
            vec!["ou_alice".into()],
            vec!["oc_ok".into()],
            Default::default(),
        );
        assert_eq!(strict.check(&msg("ou_alice", "oc_ok", true)), Allow::Yes);
        assert_eq!(
            strict.check(&msg("ou_alice", "oc_other", true)),
            Allow::No("chat_not_allowed")
        );
        assert_eq!(
            strict.check(&msg("ou_alice", "oc_other", false)),
            Allow::Yes
        ); // DM 不查 chat

        let star = IdentityMap::new(
            vec!["ou_alice".into()],
            vec!["*".into()],
            Default::default(),
        );
        assert_eq!(star.check(&msg("ou_alice", "oc_any", true)), Allow::Yes);
    }

    #[test]
    fn blank_allowlist_entries_are_filtered_and_entries_are_trimmed() {
        // `[""]`（或纯空白）等价于空列表 → 拒绝一切
        let blank = IdentityMap::new(vec!["  ".into()], vec![], Default::default());
        assert_eq!(
            blank.check(&msg("ou_alice", "oc_x", false)),
            Allow::No("allow_users_empty")
        );

        let padded = IdentityMap::new(vec![" ou_alice ".into()], vec![], Default::default());
        assert_eq!(padded.check(&msg("ou_alice", "oc_x", false)), Allow::Yes);
    }

    #[test]
    fn display_name_prefers_configured_map_then_truncates_id() {
        let mut names = std::collections::HashMap::new();
        names.insert("ou_alice".to_string(), "Alice".to_string());
        let map = IdentityMap::new(vec!["ou_alice".into()], vec![], names);
        assert_eq!(map.display_name("ou_alice"), "Alice");
        assert_eq!(
            map.display_name("ou_1234567890abcdefghij").chars().count(),
            16
        );
    }
}
