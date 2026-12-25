//! JSONL mailbox for team communication (s09 team-message protocol).
//!
//! Each team member has a dedicated JSONL inbox file at `.team/inbox/{name}.jsonl`.
//! Messages are appended; reading drains the mailbox (read + truncate).
//! Thread safety is provided by a per-instance tokio::sync::Mutex: it
//! serializes calls on the SAME `Mailbox` instance only. Mutual exclusion
//! across instances sharing one inbox path is the caller's responsibility.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

/// Message types for team communication
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TeamMessage {
    /// Direct message to a team member
    Message {
        /// 发送方为用户消息分配的标识（daemon `send_child_message` 生成 uuid）。
        /// `None` = agent 间消息或升级前的记录；不参与待投递队列。
        /// 序列化时省略该字段（与 `ApprovalRequest` 可选字段风格一致，旧格
        /// 式 agent 间消息保持逐字节不变，不产生 `"id":null`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        from: String,
        to: String,
        content: String,
        timestamp: String,
    },
    /// Broadcast to all team members
    Broadcast {
        from: String,
        content: String,
        timestamp: String,
    },
    /// Request to shut down a teammate
    ShutdownRequest { from: String, request_id: String },
    /// Response to a shutdown request
    ShutdownResponse {
        from: String,
        request_id: String,
        approve: bool,
    },
    /// Request approval from a parent/peer before proceeding (s10).
    ///
    /// `payload` remains the free-text / human-readable body for backward
    /// compatibility. Structured policy-Ask fields are optional and may be
    /// absent on legacy free-text requests.
    ApprovalRequest {
        from: String,
        request_id: String,
        kind: String,
        payload: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_rule: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        risk: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        human_summary: Option<String>,
    },
    /// Response to an approval request (s10).
    ApprovalResponse {
        from: String,
        request_id: String,
        approve: bool,
        reason: Option<String>,
    },
}

impl TeamMessage {
    /// Build an ApprovalRequest from a structured policy-Ask payload.
    ///
    /// Free-text `payload` is filled from `human_summary` (or a tool/reason
    /// fallback) so legacy consumers still see a readable body.
    pub fn approval_request_from_structured(
        approval: &crate::teams::permission_bridge::StructuredApproval,
    ) -> Self {
        let payload = if approval.human_summary.is_empty() {
            format!("{}: {}", approval.tool, approval.policy_reason)
        } else {
            approval.human_summary.clone()
        };
        TeamMessage::ApprovalRequest {
            from: approval.from.clone(),
            request_id: approval.request_id.clone(),
            kind: approval.kind.clone(),
            payload,
            tool: Some(approval.tool.clone()),
            policy_reason: Some(approval.policy_reason.clone()),
            session_rule: Some(approval.session_rule.clone()),
            paths: approval.paths.clone(),
            command: approval.command.clone(),
            risk: approval.risk.clone(),
            human_summary: if approval.human_summary.is_empty() {
                None
            } else {
                Some(approval.human_summary.clone())
            },
        }
    }
}

/// Configuration for the team
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamConfig {
    pub team_name: String,
    pub members: Vec<TeamMember>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMember {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub status: String, // "idle", "working", "closed"
}

/// Restrict mailbox file names to a safe subset (agent ids are UUIDs, but be
/// defensive).
pub fn sanitize_mailbox_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Path to `agent_id`'s inbox under the current working directory
/// (`.team/inbox/{sanitized}.jsonl`), the same location `MailboxInbox::drain`
/// reads from.
pub fn agent_inbox_path(agent_id: &str) -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    Some(
        cwd.join(".team")
            .join("inbox")
            .join(format!("{}.jsonl", sanitize_mailbox_name(agent_id))),
    )
}

/// A JSONL mailbox for a team member
pub struct Mailbox {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Mailbox {
    /// Open (or create) a mailbox at the given path
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    /// Send a message to this mailbox (append JSON line)
    pub async fn send(&self, message: &TeamMessage) -> std::io::Result<()> {
        let _guard = self.lock.lock().await;

        // Ensure parent directory exists
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).await?;
        }

        let json = serde_json::to_string(message)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let line = json + "\n";

        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await?
            .write_all(line.as_bytes())
            .await?;

        Ok(())
    }

    /// Read and drain all messages from this mailbox
    pub async fn receive_all(&self) -> std::io::Result<Vec<TeamMessage>> {
        let _guard = self.lock.lock().await;

        if !self.path.exists() {
            return Ok(Vec::new());
        }

        let file = fs::File::open(&self.path).await?;
        let reader = BufReader::new(file);
        let mut lines = reader.lines();

        let mut messages = Vec::new();
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<TeamMessage>(&line) {
                messages.push(msg);
            }
        }

        // Drain: truncate the file
        fs::write(&self.path, "").await?;

        Ok(messages)
    }

    /// Remove all `Message` records whose `id` equals `id` (expected: exactly
    /// one; uuid ids make duplicates impossible). Returns `true` if a line was
    /// removed, `false` if no record matched (already drained, legacy record
    /// without id, or unknown id).
    ///
    /// Concurrency: the mutex serializes `remove`/`send`/`receive_all` calls on
    /// the SAME `Mailbox` instance only. Production opens multiple `Mailbox`
    /// instances for the same inbox path (daemon `send_child_message` per
    /// request, `MailboxInbox::for_agent`, the DELETE handler); cross-instance
    /// mutual exclusion is the caller's responsibility (to be provided by
    /// sharing one `Mailbox` instance per agent on the daemon side, Task 4).
    /// For readers, `rename` is atomic: they observe either the old file or
    /// the fully rewritten file, never a half-written one.
    ///
    /// Unparseable lines are preserved verbatim (unlike `receive_all`, which
    /// drops them) — this is intentional, so unknown/legacy records are never
    /// silently destroyed by a removal.
    pub async fn remove(&self, id: &str) -> std::io::Result<bool> {
        let _guard = self.lock.lock().await;

        if !self.path.exists() {
            return Ok(false);
        }

        let file = fs::File::open(&self.path).await?;
        let reader = BufReader::new(file);
        let mut lines = reader.lines();

        let mut kept: Vec<String> = Vec::new();
        let mut removed = false;
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let is_target = serde_json::from_str::<TeamMessage>(&line).ok().is_some_and(
                |m| matches!(m, TeamMessage::Message { id: Some(ref x), .. } if x == id),
            );
            if is_target {
                removed = true;
            } else {
                kept.push(line);
            }
        }

        if !removed {
            return Ok(false);
        }

        // 每次调用生成唯一临时文件名：多个 `Mailbox` 实例指向同一路径时
        // 也不会互相覆盖对方的临时文件（rename 前中断最多残留一个孤儿
        // tmp 文件，不影响主文件）。
        let tmp = self
            .path
            .with_extension(format!("jsonl.{}.tmp", uuid::Uuid::new_v4()));
        let result: std::io::Result<()> = async {
            let mut out = fs::File::create(&tmp).await?;
            // 空结果写 0 字节，与 `receive_all` 的 truncate 语义一致，保证
            // `has_messages()`（length > 0）在清空后为 false。
            let body = if kept.is_empty() {
                String::new()
            } else {
                kept.join("\n") + "\n"
            };
            out.write_all(body.as_bytes()).await?;
            // tokio `File` 无用户态缓冲，`flush` 是 no-op；`sync_all` 才真正
            // 表达「rename 前数据落盘」的意图。
            out.sync_all().await?;
            drop(out);
            fs::rename(&tmp, &self.path).await?;
            Ok(())
        }
        .await;
        // 失败路径清理临时文件，避免残留孤儿 tmp（rename 已成功时是 no-op）。
        if result.is_err() {
            let _ = fs::remove_file(&tmp).await;
        }
        result.map(|_| true)
    }

    /// Check if there are pending messages (without draining)
    pub async fn has_messages(&self) -> std::io::Result<bool> {
        let _guard = self.lock.lock().await;

        if !self.path.exists() {
            return Ok(false);
        }

        let metadata = fs::metadata(&self.path).await?;
        Ok(metadata.len() > 0)
    }
}

/// Team manager that coordinates mailboxes for all members
pub struct TeamManager {
    config: TeamConfig,
    mailboxes: HashMap<String, Mailbox>,
}

impl TeamManager {
    /// Load team configuration from .team/config.json
    pub fn load(project_root: &std::path::Path) -> Option<Self> {
        let config_path = project_root.join(".team").join("config.json");
        if !config_path.exists() {
            return None;
        }

        let content = std::fs::read_to_string(&config_path).ok()?;
        let config: TeamConfig = serde_json::from_str(&content).ok()?;

        let base_dir = project_root.join(".team").join("inbox");
        let mut mailboxes = HashMap::new();

        for member in &config.members {
            let mbox_path = base_dir.join(format!("{}.jsonl", member.name));
            mailboxes.insert(member.name.clone(), Mailbox::new(mbox_path));
        }

        Some(Self { config, mailboxes })
    }

    /// Send a message to a specific team member's mailbox
    pub async fn send_to(&self, member_name: &str, message: &TeamMessage) -> std::io::Result<()> {
        if let Some(mailbox) = self.mailboxes.get(member_name) {
            mailbox.send(message).await
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Team member '{}' not found", member_name),
            ))
        }
    }

    /// Broadcast a message to all team members
    pub async fn broadcast(&self, from: &str, content: &str) -> Vec<std::io::Result<()>> {
        let msg = TeamMessage::Broadcast {
            from: from.to_string(),
            content: content.to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
        };

        let mut results = Vec::new();
        for member in &self.config.members {
            if member.name != from {
                results.push(self.send_to(&member.name, &msg).await);
            }
        }
        results
    }

    /// Send direct message
    pub async fn send_message(&self, from: &str, to: &str, content: &str) -> std::io::Result<()> {
        let msg = TeamMessage::Message {
            id: None,
            from: from.to_string(),
            to: to.to_string(),
            content: content.to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
        };
        self.send_to(to, &msg).await
    }

    /// Read all messages from a member's mailbox (drains the mailbox)
    pub async fn receive(&self, member_name: &str) -> std::io::Result<Vec<TeamMessage>> {
        if let Some(mailbox) = self.mailboxes.get(member_name) {
            mailbox.receive_all().await
        } else {
            Ok(Vec::new())
        }
    }

    /// Get team members
    pub fn members(&self) -> Vec<&TeamMember> {
        self.config.members.iter().collect()
    }

    /// Get team name
    pub fn team_name(&self) -> &str {
        &self.config.team_name
    }

    /// Check if team is configured
    pub fn is_active(&self) -> bool {
        !self.config.members.is_empty()
    }
}

#[cfg(test)]
mod mailbox_tests {
    use super::*;

    /// 返回 `(TempDir, Mailbox, 路径)`；`TempDir` 由测试持有到结束，panic
    /// 时也会被 drop 清理，无需手动 `remove_dir_all`。
    fn temp_mailbox() -> (tempfile::TempDir, Mailbox, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inbox.jsonl");
        (dir, Mailbox::new(path.clone()), path)
    }

    fn user_msg(id: &str, content: &str) -> TeamMessage {
        TeamMessage::Message {
            id: Some(id.to_string()),
            from: "user".to_string(),
            to: "agent-1".to_string(),
            content: content.to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[tokio::test]
    async fn remove_deletes_only_the_matching_id() {
        let (_dir, mailbox, _path) = temp_mailbox();
        mailbox.send(&user_msg("a", "first")).await.unwrap();
        mailbox.send(&user_msg("b", "second")).await.unwrap();
        mailbox.send(&user_msg("c", "third")).await.unwrap();

        assert!(mailbox.remove("b").await.unwrap(), "b must be removed");
        let left = mailbox.receive_all().await.unwrap();
        let ids: Vec<&str> = left
            .iter()
            .map(|m| match m {
                TeamMessage::Message { id, .. } => id.as_deref().unwrap_or(""),
                _ => "",
            })
            .collect();
        assert_eq!(ids, vec!["a", "c"], "order preserved, b gone");
    }

    #[tokio::test]
    async fn remove_missing_id_returns_false_and_keeps_file() {
        let (_dir, mailbox, path) = temp_mailbox();
        mailbox.send(&user_msg("a", "first")).await.unwrap();

        assert!(!mailbox.remove("zzz").await.unwrap(), "no hit -> false");
        assert!(path.exists(), "file must not vanish on a miss");
        let left = mailbox.receive_all().await.unwrap();
        assert_eq!(left.len(), 1);
    }

    #[tokio::test]
    async fn remove_skips_records_without_id_and_other_variants() {
        let (_dir, mailbox, _path) = temp_mailbox();
        // 升级前的记录：无 id 字段。
        mailbox
            .send(&TeamMessage::Message {
                id: None,
                from: "user".to_string(),
                to: "agent-1".to_string(),
                content: "legacy".to_string(),
                timestamp: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        mailbox
            .send(&TeamMessage::Broadcast {
                from: "root".to_string(),
                content: "hello all".to_string(),
                timestamp: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        mailbox.send(&user_msg("x", "target")).await.unwrap();

        assert!(mailbox.remove("x").await.unwrap());
        let left = mailbox.receive_all().await.unwrap();
        assert_eq!(left.len(), 2, "legacy + broadcast untouched");
    }

    #[test]
    fn legacy_json_without_id_still_deserializes() {
        let line = r#"{"type":"message","from":"user","to":"a","content":"old","timestamp":"t"}"#;
        let msg: TeamMessage = serde_json::from_str(line).expect("legacy record must parse");
        assert!(matches!(msg, TeamMessage::Message { id: None, .. }));
    }

    #[tokio::test]
    async fn remove_racing_with_send_never_loses_the_new_message() {
        let (_dir, mailbox, _path) = temp_mailbox();
        mailbox.send(&user_msg("a", "first")).await.unwrap();
        // 并发：删除 a 的同时追加 b。二者共用同一把 tokio 锁，串行化后
        // 无论谁先拿锁，b 都必须存活。
        let late = user_msg("b", "late");
        let (removed, _) = tokio::join!(mailbox.remove("a"), mailbox.send(&late));
        assert!(removed.unwrap());
        let left = mailbox.receive_all().await.unwrap();
        assert_eq!(left.len(), 1, "exactly the late message survives");
    }

    #[tokio::test]
    async fn message_without_id_serializes_without_id_field() {
        let msg = TeamMessage::Message {
            id: None,
            from: "user".to_string(),
            to: "agent-1".to_string(),
            content: "legacy".to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(!json.contains("\"id\""), "no \"id\" key: got {}", json);
    }

    #[tokio::test]
    async fn remove_only_line_leaves_empty_file_and_no_pending() {
        let (_dir, mailbox, path) = temp_mailbox();
        mailbox.send(&user_msg("only", "solo")).await.unwrap();

        assert!(mailbox.remove("only").await.unwrap());
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(len, 0, "file must be truncated to 0 bytes, got {}", len);
        assert!(!mailbox.has_messages().await.unwrap());
    }
}
