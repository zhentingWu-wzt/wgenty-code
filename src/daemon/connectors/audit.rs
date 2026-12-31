//! 入站审计（`{config_dir}/connectors/<platform>/inbox.jsonl`，0600 追加，绝不落原文）。
//!
//! Append-only JSONL: one [`InboundRecord`] per line, owner-only permissions on
//! Unix, parent directory `0700`. Only a digest of the message text is stored —
//! never the raw text. Readers tolerate structurally invalid lines by skipping
//! them with a warning, and return rows in file order (oldest → newest).

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

/// Number of leading characters of the message text that feed the digest.
const DIGEST_CHARS: usize = 120;

/// Why an inbound platform event was handled (or dropped).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditStatus {
    Accepted,
    RejectedAllowlist,
    RejectedDisabled,
    Command,
    IgnoredNoMention,
    IgnoredUnsupported,
}

/// One audited inbound event. Carries a digest, never the raw message text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboundRecord {
    pub received_at: DateTime<Utc>,
    pub user: String,
    pub chat: String,
    #[serde(default)]
    pub thread: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    pub status: AuditStatus,
    pub text_digest: String,
}

/// Lowercase hex SHA-256 of the first [`DIGEST_CHARS`] characters of `text`.
pub fn digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        text.chars()
            .take(DIGEST_CHARS)
            .collect::<String>()
            .as_bytes(),
    );
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Append-only per-platform inbound audit log.
pub struct ConnectorAudit {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl ConnectorAudit {
    /// Audit log at `{config_dir}/connectors/{platform}/inbox.jsonl`.
    pub fn new(config_dir: &Path, platform: &str) -> Self {
        Self {
            path: config_dir
                .join("connectors")
                .join(platform)
                .join("inbox.jsonl"),
            write_lock: Mutex::new(()),
        }
    }

    /// Append one record as a single JSON line.
    pub async fn record(&self, record: &InboundRecord) -> anyhow::Result<()> {
        let line = serde_json::to_string(record).context("serialize inbound audit record")?;
        let _guard = self.write_lock.lock().await;
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", self.path.display()))?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create audit dir {}", parent.display()))?;
        restrict_dir_0700(parent);
        let existed = self.path.exists();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("open audit log {}", self.path.display()))?;
        if !existed {
            restrict_0600(&self.path)
                .with_context(|| format!("restrict permissions on {}", self.path.display()))?;
        }
        file.write_all(line.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.flush())
            .with_context(|| format!("append to audit log {}", self.path.display()))?;
        Ok(())
    }

    /// Last `n` structurally valid records, oldest first. `n == 0` → empty.
    ///
    /// A missing log returns an empty vector. Unparsable lines are skipped with
    /// a warning rather than failing the read.
    pub fn read_last(&self, n: usize) -> anyhow::Result<Vec<InboundRecord>> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| format!("read audit log {}", self.path.display()));
            }
        };
        let mut rows = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<InboundRecord>(line) {
                Ok(record) => rows.push(record),
                Err(err) => {
                    tracing::warn!(
                        path = %self.path.display(),
                        line = idx + 1,
                        %err,
                        "skipping invalid connector audit line"
                    );
                }
            }
        }
        let start = rows.len().saturating_sub(n);
        Ok(rows.split_off(start))
    }
}

/// Restrict `path` to owner-only access. No-op off Unix.
fn restrict_0600(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Restrict `path` (a directory) to owner-only access. No-op off Unix.
fn restrict_dir_0700(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)) {
            tracing::debug!(path = %path.display(), %err, "could not restrict audit dir");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn audit_appends_private_jsonl_and_reads_tail_in_order() {
        let temp = tempfile::tempdir().unwrap();
        let audit = ConnectorAudit::new(temp.path(), "feishu");
        let path = temp.path().join("connectors/feishu/inbox.jsonl");
        for i in 0..3 {
            audit
                .record(&InboundRecord {
                    received_at: chrono::Utc::now(),
                    user: format!("ou_{i}"),
                    chat: "oc_1".into(),
                    thread: None,
                    session_id: None,
                    status: AuditStatus::Accepted,
                    text_digest: digest("secret text"),
                })
                .await
                .unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let tail = audit.read_last(2).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].user, "ou_1");
        assert_eq!(tail[1].user, "ou_2");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("secret text"));
        assert_eq!(digest("secret text").len(), 64);
    }

    #[tokio::test]
    async fn digest_hashes_only_the_first_120_chars() {
        let prefix: String = "a".repeat(120);
        let long = format!("{prefix}{}", "b".repeat(80));
        assert_eq!(digest(&long), digest(&prefix));
        assert_ne!(digest(&prefix), digest(&long[..119]));
        assert_eq!(digest(&long).len(), 64);
    }

    #[tokio::test]
    async fn audit_read_last_skips_bad_lines() {
        let temp = tempfile::tempdir().unwrap();
        let audit = ConnectorAudit::new(temp.path(), "feishu");
        audit
            .record(&InboundRecord {
                received_at: chrono::Utc::now(),
                user: "ou_ok".into(),
                chat: "oc_1".into(),
                thread: None,
                session_id: None,
                status: AuditStatus::RejectedAllowlist,
                text_digest: "abc".into(),
            })
            .await
            .unwrap();
        let path = temp.path().join("connectors/feishu/inbox.jsonl");
        std::fs::write(&path, "not-json\n{}\n").unwrap(); // 坏行 + 缺字段行
        let rows = audit.read_last(10).unwrap();
        assert!(
            rows.is_empty(),
            "structurally invalid rows are skipped, got {rows:?}"
        );
        assert_eq!(audit.read_last(0).unwrap().len(), 0);
        // 目录不存在时 read_last 返回空而不是 Err
        let empty = ConnectorAudit::new(temp.path(), "slack");
        assert!(empty.read_last(5).unwrap().is_empty());
    }
}
