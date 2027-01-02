//! thread → session 持久映射（`{config_dir}/connectors/sessions.json`，0600 原子写）。
//!
//! On-disk shape: `{"version":1,"sessions":{"<platform>:<chat_id>[:<thread>]":{...}}}`.
//! Writes go through a flushed same-directory temp file and an atomic rename, so
//! a failed write never touches the live document. A corrupt document is never
//! rewritten: it is reported via `tracing::warn!` and the map starts empty.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// Current on-disk document version.
const DOC_VERSION: u32 = 1;

/// One chat/thread → session mapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMapEntry {
    pub session_id: String,
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    /// 该 chat/thread 最近一条**入站**平台消息 id（`om_...`）。
    ///
    /// 出站回复以「回复该消息」的形式发出（飞书 reply 端点），这样回复落在
    /// 话题里而不是群聊根上；旧文件没有这个字段 → `None`（回退成发 chat）。
    #[serde(default)]
    pub last_message_id: Option<String>,
    /// 创建这条映射的**发送者** open_id（首个为这个 chat 建会话 / `/new` 的
    /// 那个人）。`/mode --all` 用它判定「属于你的会话」；旧文件没有这个字段
    /// → `None`，`--all` 保守跳过（用户可 `/new` 重建或单会话 `/mode`）。
    #[serde(default)]
    pub requested_by: Option<String>,
}

/// On-disk document. Unknown fields are tolerated; a missing `sessions` map
/// deserializes to an empty one.
#[derive(Debug, Serialize, Deserialize)]
struct SessionMapDocument {
    version: u32,
    #[serde(default)]
    sessions: HashMap<String, SessionMapEntry>,
}

/// Persistent mapping from connector chat/thread keys to agent sessions.
pub struct SessionMap {
    path: PathBuf,
    entries: Mutex<HashMap<String, SessionMapEntry>>,
}

impl SessionMap {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Canonical key for a chat: `<platform>:<chat_id>[:<thread_id>]`.
    pub fn key(platform: &str, chat_id: &str, thread_id: Option<&str>) -> String {
        match thread_id {
            Some(thread) => format!("{platform}:{chat_id}:{thread}"),
            None => format!("{platform}:{chat_id}"),
        }
    }

    /// Load the document from disk.
    ///
    /// Missing file → empty map, `Ok(())`. Unreadable or unparsable file → warn,
    /// empty map, `Ok(())`, and **no** write (a corrupt file is preserved).
    pub async fn load(&self) -> anyhow::Result<()> {
        let mut entries = self.entries.lock().await;
        entries.clear();
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "corrupt connector sessions file; starting empty"
                );
                return Ok(());
            }
        };
        match serde_json::from_str::<SessionMapDocument>(&raw) {
            Ok(doc) => {
                *entries = doc.sessions;
            }
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "corrupt connector sessions file; starting empty"
                );
            }
        }
        Ok(())
    }

    /// Current entry for `key`, if any.
    pub async fn get(&self, key: &str) -> Option<SessionMapEntry> {
        self.entries.lock().await.get(key).cloned()
    }

    /// Insert (or replace) the entry for its canonical key and persist.
    pub async fn insert(&self, entry: SessionMapEntry) -> anyhow::Result<()> {
        let key = Self::key(&entry.platform, &entry.chat_id, entry.thread_id.as_deref());
        let mut entries = self.entries.lock().await;
        let previous = entries.insert(key.clone(), entry);
        if let Err(err) = self.persist(&entries).await {
            match previous {
                Some(old) => {
                    entries.insert(key, old);
                }
                None => {
                    entries.remove(&key);
                }
            }
            return Err(err);
        }
        Ok(())
    }

    /// Remove `key` and persist. A missing key is a no-op.
    pub async fn remove(&self, key: &str) -> anyhow::Result<()> {
        let mut entries = self.entries.lock().await;
        let Some(previous) = entries.remove(key) else {
            return Ok(());
        };
        if let Err(err) = self.persist(&entries).await {
            entries.insert(key.to_string(), previous);
            return Err(err);
        }
        Ok(())
    }

    /// Most recently used entry bound to `session_id`.
    ///
    /// Ties on `last_used_at` resolve deterministically by smaller map key
    /// (the `session_id` component of every candidate is identical by
    /// construction, so the key is the only remaining discriminator).
    pub async fn by_session(&self, session_id: &str) -> Option<SessionMapEntry> {
        let entries = self.entries.lock().await;
        let mut best: Option<(&String, &SessionMapEntry)> = None;
        for (key, entry) in entries.iter().filter(|(_, e)| e.session_id == session_id) {
            best = match best {
                None => Some((key, entry)),
                Some((best_key, best_entry)) => {
                    let newer = entry.last_used_at > best_entry.last_used_at
                        || (entry.last_used_at == best_entry.last_used_at && key < best_key);
                    if newer {
                        Some((key, entry))
                    } else {
                        Some((best_key, best_entry))
                    }
                }
            };
        }
        best.map(|(_, entry)| entry.clone())
    }

    /// Every entry on `platform` that `user_id` created, ordered by map key.
    ///
    /// Entries written before `requested_by` existed (`None`) are deliberately
    /// excluded: `/mode --all` must never touch a session whose owner is unknown.
    pub async fn entries_for_user(&self, platform: &str, user_id: &str) -> Vec<SessionMapEntry> {
        let entries = self.entries.lock().await;
        let mut matched: Vec<(String, SessionMapEntry)> = entries
            .iter()
            .filter(|(_, e)| e.platform == platform && e.requested_by.as_deref() == Some(user_id))
            .map(|(key, e)| (key.clone(), e.clone()))
            .collect();
        matched.sort_by(|left, right| left.0.cmp(&right.0));
        matched.into_iter().map(|(_, e)| e).collect()
    }

    /// Serialize the whole map and replace the document atomically.
    async fn persist(&self, entries: &HashMap<String, SessionMapEntry>) -> anyhow::Result<()> {
        let doc = SessionMapDocument {
            version: DOC_VERSION,
            sessions: entries.clone(),
        };
        let bytes =
            serde_json::to_vec_pretty(&doc).context("serialize connector sessions document")?;
        write_private(&self.path, &bytes)
    }
}

/// Write `bytes` to `path` via a flushed same-directory temp file, owner-only
/// permissions on Unix, and an atomic rename. Any earlier failure leaves the
/// target untouched; the temp file is cleaned up best-effort.
fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create parent dir for {}", path.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?
        .to_string_lossy()
        .into_owned();
    let tmp = parent.join(format!("{file_name}.tmp.{}", uuid::Uuid::new_v4()));

    let write_result = (|| -> anyhow::Result<()> {
        let mut file = std::fs::File::create(&tmp)
            .with_context(|| format!("create temp file {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write temp file {}", tmp.display()))?;
        file.flush()
            .with_context(|| format!("flush temp file {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("sync temp file {}", tmp.display()))?;
        drop(file);
        restrict_0600(&tmp)
            .with_context(|| format!("restrict permissions on {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_map_roundtrips_with_0600_and_survives_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("connectors").join("sessions.json");
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        let key = SessionMap::key("feishu", "oc_1", Some("omt_2"));
        assert_eq!(key, "feishu:oc_1:omt_2");
        let now = chrono::Utc::now();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_1".into(),
            thread_id: Some("omt_2".into()),
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: None,
        })
        .await
        .unwrap();
        assert_eq!(map.get(&key).await.unwrap().session_id, "s-1");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let reloaded = SessionMap::new(&path);
        reloaded.load().await.unwrap();
        assert_eq!(reloaded.get(&key).await.unwrap().session_id, "s-1");
    }

    /// `last_message_id` 必须随文档往返（回复靠它发到话题里），而**旧文件**
    /// 没有这个字段时仍要能读（缺失 → `None`，不报错、不丢条目）。
    #[tokio::test]
    async fn last_message_id_roundtrips_and_old_documents_still_deserialize() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.json");
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        let key = SessionMap::key("feishu", "oc_1", Some("omt_2"));
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_1".into(),
            thread_id: Some("omt_2".into()),
            created_at: now,
            last_used_at: now,
            last_message_id: Some("om_inbound".into()),
            requested_by: None,
        })
        .await
        .unwrap();
        assert_eq!(
            map.get(&key).await.unwrap().last_message_id.as_deref(),
            Some("om_inbound")
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("\"last_message_id\": \"om_inbound\""),
            "the field must be on disk: {raw}"
        );
        let reloaded = SessionMap::new(&path);
        reloaded.load().await.unwrap();
        assert_eq!(
            reloaded.get(&key).await.unwrap().last_message_id.as_deref(),
            Some("om_inbound"),
            "last_message_id must survive a restart"
        );

        // 旧文档（没有 last_message_id 字段）仍可读：None，不报错、不丢条目。
        let legacy = temp.path().join("legacy.json");
        std::fs::write(
            &legacy,
            serde_json::json!({
                "version": 1,
                "sessions": {
                    "feishu:oc_legacy": {
                        "session_id": "s-legacy",
                        "platform": "feishu",
                        "chat_id": "oc_legacy",
                        "thread_id": null,
                        "created_at": now,
                        "last_used_at": now,
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let legacy_map = SessionMap::new(&legacy);
        legacy_map.load().await.unwrap();
        let entry = legacy_map
            .get("feishu:oc_legacy")
            .await
            .expect("legacy entry must survive the load");
        assert_eq!(entry.session_id, "s-legacy");
        assert_eq!(entry.last_message_id, None);
    }

    #[tokio::test]
    async fn corrupt_sessions_file_starts_empty_without_overwriting() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.json");
        std::fs::write(&path, "{not json").unwrap();
        let before = std::fs::read(&path).unwrap();
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        assert!(map.get("feishu:oc_1").await.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn document_is_versioned_sessions_map() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.json");
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_1".into(),
            thread_id: None,
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: None,
        })
        .await
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(doc["version"], 1);
        assert_eq!(doc["sessions"]["feishu:oc_1"]["session_id"], "s-1");
    }

    #[tokio::test]
    async fn remove_drops_entry_and_persists() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.json");
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_1".into(),
            thread_id: None,
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: None,
        })
        .await
        .unwrap();
        map.remove("feishu:oc_1").await.unwrap();
        assert!(map.get("feishu:oc_1").await.is_none());
        // 移除同样落盘：重新 load 后仍为空
        let reloaded = SessionMap::new(&path);
        reloaded.load().await.unwrap();
        assert!(reloaded.get("feishu:oc_1").await.is_none());
        // 不存在的 key 是 no-op，不报错
        map.remove("feishu:oc_missing").await.unwrap();
    }

    #[tokio::test]
    async fn failed_persist_keeps_memory_unchanged_and_leaves_no_temp_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("connectors").join("sessions.json");
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_1".into(),
            thread_id: None,
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: None,
        })
        .await
        .unwrap();

        // 用同名目录占位目标路径，使 rename 失败
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let err = map
            .insert(SessionMapEntry {
                session_id: "s-2".into(),
                platform: "feishu".into(),
                chat_id: "oc_2".into(),
                thread_id: None,
                created_at: now,
                last_used_at: now,
                last_message_id: None,
                requested_by: None,
            })
            .await;
        assert!(err.is_err(), "persist failure must surface as Err");
        assert!(map.get("feishu:oc_2").await.is_none());
        assert_eq!(map.get("feishu:oc_1").await.unwrap().session_id, "s-1");
        // 失败路径不留下临时文件
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[tokio::test]
    async fn dm_key_omits_thread_and_by_session_picks_most_recent() {
        let temp = tempfile::tempdir().unwrap();
        let map = SessionMap::new(temp.path().join("sessions.json"));
        map.load().await.unwrap();
        assert_eq!(SessionMap::key("feishu", "oc_1", None), "feishu:oc_1");
        let t0 = chrono::Utc::now() - chrono::Duration::seconds(60);
        let t1 = chrono::Utc::now();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_old".into(),
            thread_id: None,
            created_at: t0,
            last_used_at: t0,
            last_message_id: None,
            requested_by: None,
        })
        .await
        .unwrap();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_new".into(),
            thread_id: None,
            created_at: t0,
            last_used_at: t1,
            last_message_id: None,
            requested_by: None,
        })
        .await
        .unwrap();
        assert_eq!(map.by_session("s-1").await.unwrap().chat_id, "oc_new");
        // `/new` 覆盖：同 key 再 insert 后 get 返回新 session
        map.insert(SessionMapEntry {
            session_id: "s-2".into(),
            platform: "feishu".into(),
            chat_id: "oc_old".into(),
            thread_id: None,
            created_at: t1,
            last_used_at: t1,
            last_message_id: None,
            requested_by: None,
        })
        .await
        .unwrap();
        assert_eq!(map.get("feishu:oc_old").await.unwrap().session_id, "s-2");
        assert!(map.by_session("s-2").await.is_some());
    }

    /// `requested_by` 随文档往返；**旧文件**没有该字段时读成 `None`
    /// （`--all` 保守跳过它，不报错、不丢条目）。
    #[tokio::test]
    async fn requested_by_roundtrips_and_old_documents_load_as_none() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.json");
        let map = SessionMap::new(&path);
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        map.insert(SessionMapEntry {
            session_id: "s-1".into(),
            platform: "feishu".into(),
            chat_id: "oc_1".into(),
            thread_id: None,
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: Some("ou_alice".into()),
        })
        .await
        .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("\"requested_by\": \"ou_alice\""),
            "requested_by 必须落盘：{raw}"
        );
        let reloaded = SessionMap::new(&path);
        reloaded.load().await.unwrap();
        assert_eq!(
            reloaded
                .get("feishu:oc_1")
                .await
                .unwrap()
                .requested_by
                .as_deref(),
            Some("ou_alice")
        );

        // 旧文档（连 requested_by 字段都没有）
        let legacy = temp.path().join("legacy_owner.json");
        std::fs::write(
            &legacy,
            serde_json::json!({
                "version": 1,
                "sessions": {
                    "feishu:oc_legacy": {
                        "session_id": "s-legacy",
                        "platform": "feishu",
                        "chat_id": "oc_legacy",
                        "thread_id": null,
                        "created_at": now,
                        "last_used_at": now
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let legacy_map = SessionMap::new(&legacy);
        legacy_map.load().await.unwrap();
        let entry = legacy_map
            .get("feishu:oc_legacy")
            .await
            .expect("legacy entry must survive the load");
        assert_eq!(entry.session_id, "s-legacy");
        assert_eq!(entry.requested_by, None);
    }

    /// `--all` 的取数口径：只返回该平台、该用户、且写明了归属的条目。
    #[tokio::test]
    async fn entries_for_user_returns_only_that_platform_and_owner() {
        let temp = tempfile::tempdir().unwrap();
        let map = SessionMap::new(temp.path().join("sessions.json"));
        map.load().await.unwrap();
        let now = chrono::Utc::now();
        let entry = |sid: &str, platform: &str, chat: &str, owner: Option<&str>| SessionMapEntry {
            session_id: sid.into(),
            platform: platform.into(),
            chat_id: chat.into(),
            thread_id: None,
            created_at: now,
            last_used_at: now,
            last_message_id: None,
            requested_by: owner.map(str::to_string),
        };
        map.insert(entry("s-a", "feishu", "oc_a", Some("ou_alice")))
            .await
            .unwrap();
        map.insert(entry("s-b", "feishu", "oc_b", Some("ou_alice")))
            .await
            .unwrap();
        map.insert(entry("s-bob", "feishu", "oc_bob", Some("ou_bob")))
            .await
            .unwrap();
        map.insert(entry("s-legacy", "feishu", "oc_legacy", None))
            .await
            .unwrap();
        map.insert(entry("s-other", "slack", "sc_a", Some("ou_alice")))
            .await
            .unwrap();

        let owned: Vec<String> = map
            .entries_for_user("feishu", "ou_alice")
            .await
            .into_iter()
            .map(|e| e.session_id)
            .collect();
        assert_eq!(
            owned,
            vec!["s-a".to_string(), "s-b".to_string()],
            "只返回本平台 + 本用户；他人条目、无归属的旧条目、其他平台条目都不在内"
        );
        assert!(map.entries_for_user("feishu", "ou_nobody").await.is_empty());
        assert!(map.entries_for_user("slack", "ou_alice").await.len() == 1);
    }
}
