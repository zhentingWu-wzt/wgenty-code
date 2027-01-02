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
    /// 管理员 open_id（`/mode` 门禁）。空集合 → 无人可切（fail-closed）。
    admin_users: HashSet<String>,
}

impl IdentityMap {
    pub fn new(
        allow_users: Vec<String>,
        allow_chats: Vec<String>,
        display_names: HashMap<String, String>,
        admin_users: Vec<String>,
    ) -> Self {
        let clean = |items: Vec<String>| -> HashSet<String> {
            items
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        Self {
            allow_users: clean(allow_users),
            allow_chats: clean(allow_chats),
            display_names,
            admin_users: clean(admin_users),
        }
    }

    /// Whether `user_id` may run `/mode`.
    ///
    /// Exact `open_id` match only: no wildcard, case-sensitive. An empty
    /// `admin_users` denies everyone (fail-closed) — and being in
    /// `allow_users` never implies admin.
    pub fn is_admin(&self, user_id: &str) -> bool {
        self.admin_users.contains(user_id)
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
        let map = IdentityMap::new(vec![], vec!["oc_1".into()], Default::default(), vec![]);
        assert_eq!(
            map.check(&msg("ou_1", "oc_1", false)),
            Allow::No("allow_users_empty")
        );
    }

    #[test]
    fn user_must_be_allowlisted() {
        let map = IdentityMap::new(vec!["ou_alice".into()], vec![], Default::default(), vec![]);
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
            vec![],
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
            vec![],
        );
        assert_eq!(star.check(&msg("ou_alice", "oc_any", true)), Allow::Yes);
    }

    #[test]
    fn blank_allowlist_entries_are_filtered_and_entries_are_trimmed() {
        // `[""]`（或纯空白）等价于空列表 → 拒绝一切
        let blank = IdentityMap::new(vec!["  ".into()], vec![], Default::default(), vec![]);
        assert_eq!(
            blank.check(&msg("ou_alice", "oc_x", false)),
            Allow::No("allow_users_empty")
        );

        let padded = IdentityMap::new(
            vec![" ou_alice ".into()],
            vec![],
            Default::default(),
            vec![],
        );
        assert_eq!(padded.check(&msg("ou_alice", "oc_x", false)), Allow::Yes);
    }

    #[test]
    fn display_name_prefers_configured_map_then_truncates_id() {
        let mut names = std::collections::HashMap::new();
        names.insert("ou_alice".to_string(), "Alice".to_string());
        let map = IdentityMap::new(vec!["ou_alice".into()], vec![], names, vec![]);
        assert_eq!(map.display_name("ou_alice"), "Alice");
        assert_eq!(
            map.display_name("ou_1234567890abcdefghij").chars().count(),
            16
        );
    }

    /// 管理员判定：精确匹配、区分大小写、不接受通配、空白被过滤；空名单
    /// 恒 false（fail-closed）；在 `allow_users` 里不等于管理员。
    #[test]
    fn is_admin_is_exact_fail_closed_and_never_wildcarded() {
        let no_admins =
            IdentityMap::new(vec!["ou_alice".into()], vec![], Default::default(), vec![]);
        assert!(!no_admins.is_admin("ou_alice"), "allow_users ≠ admin_users");
        assert!(!no_admins.is_admin("*"), "`*` 在 admin 名单里也不算命中");

        let admins = IdentityMap::new(
            vec!["ou_alice".into(), "ou_admin".into()],
            vec![],
            Default::default(),
            vec![" ou_admin ".into(), "   ".into()],
        );
        assert!(admins.is_admin("ou_admin"), "trim 后精确命中");
        assert!(!admins.is_admin("ou_alice"), "白名单内但非管理员 → false");
        assert!(!admins.is_admin("OU_ADMIN"), "区分大小写");
        assert!(!admins.is_admin("*"), "不接受通配符");
        assert!(!admins.is_admin(""), "空白项被过滤，空串不命中");
    }
}
