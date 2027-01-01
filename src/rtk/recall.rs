//! Project-scoped original-output storage for the native RTK integration.
//!
//! Records live under `<project>/.wgenty-code/rtk/recall/` with a per-project
//! manifest. Writes are atomic (temp file + rename) and bounded by entry count
//! and retention days. This module never depends on RTK's databases or CLI.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const SCHEMA_VERSION: u32 = 1;
const DEFAULT_MAX_ENTRIES: usize = 200;
const DEFAULT_RETENTION_DAYS: i64 = 30;
const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallConfig {
    pub enabled: bool,
    pub max_entries: usize,
    pub retention_days: i64,
}

impl From<&crate::config::RtkRecallSettings> for RecallConfig {
    fn from(value: &crate::config::RtkRecallSettings) -> Self {
        Self {
            enabled: value.enabled,
            max_entries: value.max_entries.max(1),
            retention_days: value.retention_days.max(1),
        }
    }
}

impl Default for RecallConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_entries: DEFAULT_MAX_ENTRIES,
            retention_days: DEFAULT_RETENTION_DAYS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallRecord {
    pub schema_version: u32,
    pub id: String,
    pub project: String,
    pub session_id: String,
    pub invocation_id: String,
    pub command: String,
    pub created_at: DateTime<Utc>,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecallId(pub String);

impl RecallId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub enum RecallError {
    Disabled,
    TooLarge { bytes: usize, limit: usize },
    Io(io::Error),
    Serialize(serde_json::Error),
}

impl fmt::Display for RecallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecallError::Disabled => f.write_str("recall storage is disabled"),
            RecallError::TooLarge { bytes, limit } => {
                write!(f, "recall entry is {bytes} bytes, limit is {limit}")
            }
            RecallError::Io(error) => write!(f, "recall storage I/O error: {error}"),
            RecallError::Serialize(error) => write!(f, "recall serialization error: {error}"),
        }
    }
}

impl std::error::Error for RecallError {}

impl From<io::Error> for RecallError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for RecallError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialize(value)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecallIndex {
    schema_version: u32,
    entries: Vec<RecallIndexEntry>,
}

impl Default for RecallIndex {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecallIndexEntry {
    id: String,
    session_id: String,
    invocation_id: String,
    created_at: DateTime<Utc>,
}

/// Project-local recall store.
#[derive(Debug, Clone)]
pub struct RecallStore {
    root: PathBuf,
    project_id: String,
    config: RecallConfig,
    lock: Arc<Mutex<()>>,
}

impl RecallStore {
    pub fn new(project_root: impl AsRef<Path>, config: RecallConfig) -> Self {
        let project_root = project_root.as_ref();
        let root = project_root.join(".wgenty-code").join("rtk").join("recall");
        let project_id = canonical_or_normalized(project_root)
            .to_string_lossy()
            .to_string();
        Self {
            root,
            project_id,
            config,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_defaults(project_root: impl AsRef<Path>) -> Self {
        Self::new(project_root, RecallConfig::default())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> &RecallConfig {
        &self.config
    }

    /// Save original command streams and return a stable recall identifier.
    pub fn save(
        &self,
        session_id: &str,
        invocation_id: &str,
        command: &str,
        stdout: &str,
        stderr: &str,
        exit_code: i32,
    ) -> Result<RecallId, RecallError> {
        if !self.config.enabled {
            return Err(RecallError::Disabled);
        }
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let payload_bytes =
            stdout
                .len()
                .checked_add(stderr.len())
                .ok_or(RecallError::TooLarge {
                    bytes: usize::MAX,
                    limit: MAX_ENTRY_BYTES,
                })?;
        if payload_bytes > MAX_ENTRY_BYTES {
            return Err(RecallError::TooLarge {
                bytes: payload_bytes,
                limit: MAX_ENTRY_BYTES,
            });
        }

        fs::create_dir_all(&self.root)?;
        restrict_dir(&self.root)?;
        let id = new_id();
        let record = RecallRecord {
            schema_version: SCHEMA_VERSION,
            id: id.clone(),
            project: self.project_id.clone(),
            session_id: session_id.to_string(),
            invocation_id: invocation_id.to_string(),
            command: command.to_string(),
            created_at: Utc::now(),
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            exit_code,
        };
        let path = self.record_path(&id);
        atomic_write_json(&path, &record)?;
        restrict_file(&path)?;

        let mut index = self.load_index().unwrap_or_default();
        index.entries.push(RecallIndexEntry {
            id: id.clone(),
            session_id: session_id.to_string(),
            invocation_id: invocation_id.to_string(),
            created_at: record.created_at,
        });
        self.prune(&mut index)?;
        self.write_index(&index)?;
        Ok(RecallId(id))
    }

    /// Load a record only when it belongs to the requested session.
    pub fn get(&self, session_id: &str, id: &str) -> Result<Option<RecallRecord>, RecallError> {
        if !self.config.enabled || !is_safe_id(id) {
            return Ok(None);
        }
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path = self.record_path(id);
        if !path.exists() {
            return Ok(None);
        }
        let record: RecallRecord = serde_json::from_str(&fs::read_to_string(&path)?)?;
        if record.project != self.project_id || record.session_id != session_id || record.id != id {
            return Ok(None);
        }
        let cutoff = Utc::now() - Duration::days(self.config.retention_days.max(1));
        if record.created_at < cutoff {
            let _ = fs::remove_file(&path);
            if let Ok(mut index) = self.load_index() {
                index.entries.retain(|entry| entry.id != id);
                let _ = self.write_index(&index);
            }
            return Ok(None);
        }
        Ok(Some(record))
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("index.json")
    }

    fn load_index(&self) -> Result<RecallIndex, RecallError> {
        let path = self.index_path();
        if !path.exists() {
            return Ok(RecallIndex::default());
        }
        let mut index: RecallIndex = serde_json::from_str(&fs::read_to_string(path)?)?;
        if index.schema_version != SCHEMA_VERSION {
            return Err(RecallError::Serialize(serde_json::Error::io(
                io::Error::new(io::ErrorKind::InvalidData, "unsupported recall schema"),
            )));
        }
        index.entries.retain(|entry| is_safe_id(&entry.id));
        Ok(index)
    }

    fn write_index(&self, index: &RecallIndex) -> Result<(), RecallError> {
        atomic_write_json(&self.index_path(), index)?;
        restrict_file(&self.index_path())?;
        Ok(())
    }

    fn prune(&self, index: &mut RecallIndex) -> Result<(), RecallError> {
        let cutoff = Utc::now() - Duration::days(self.config.retention_days.max(1));
        let max_entries = self.config.max_entries.max(1);
        let mut kept = Vec::with_capacity(index.entries.len());
        let mut ordered = index.entries.clone();
        ordered.sort_by_key(|entry| entry.created_at);
        let skip_count = ordered.len().saturating_sub(max_entries);
        for (position, entry) in ordered.into_iter().enumerate() {
            if position < skip_count || entry.created_at < cutoff {
                let _ = fs::remove_file(self.record_path(&entry.id));
                continue;
            }
            kept.push(entry);
        }
        index.entries = kept;
        Ok(())
    }
}

fn canonical_or_normalized(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), RecallError> {
    let parent = path.parent().ok_or_else(|| {
        RecallError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "recall path has no parent",
        ))
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("record"),
        new_id()
    ));
    let bytes = serde_json::to_vec(value)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    restrict_file(&tmp)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

#[cfg(unix)]
fn restrict_dir(path: &Path) -> Result<(), RecallError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_dir(_path: &Path) -> Result<(), RecallError> {
    Ok(())
}

#[cfg(unix)]
fn restrict_file(path: &Path) -> Result<(), RecallError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_file(_path: &Path) -> Result<(), RecallError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(root: &Path) -> RecallStore {
        RecallStore::new(
            root,
            RecallConfig {
                enabled: true,
                max_entries: 2,
                retention_days: 30,
            },
        )
    }

    #[test]
    fn save_and_get_roundtrip_is_session_scoped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = store(temp.path());
        let id = store
            .save("s1", "inv1", "git status", "out", "err", 1)
            .expect("save");
        let record = store.get("s1", id.as_str()).expect("get").expect("record");
        assert_eq!(record.stdout, "out");
        assert_eq!(record.stderr, "err");
        assert_eq!(record.exit_code, 1);
        assert!(store.get("other-session", id.as_str()).unwrap().is_none());
    }

    #[test]
    fn disabled_store_refuses_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = RecallStore::new(
            temp.path(),
            RecallConfig {
                enabled: false,
                ..RecallConfig::default()
            },
        );
        assert!(matches!(
            store.save("s1", "i1", "git status", "a", "b", 0),
            Err(RecallError::Disabled)
        ));
    }

    #[test]
    fn max_entries_prunes_oldest() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = store(temp.path());
        let first = store.save("s1", "i1", "one", "a", "", 0).unwrap();
        let _second = store.save("s1", "i2", "two", "b", "", 0).unwrap();
        let _third = store.save("s1", "i3", "three", "c", "", 0).unwrap();
        assert!(store.get("s1", first.as_str()).unwrap().is_none());
    }

    #[test]
    fn oversized_entry_is_rejected() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = store(temp.path());
        let huge = "x".repeat(MAX_ENTRY_BYTES + 1);
        assert!(matches!(
            store.save("s1", "i1", "cmd", &huge, "", 0),
            Err(RecallError::TooLarge { .. })
        ));
    }

    #[test]
    fn expired_record_is_not_returned() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = store(temp.path());
        let id = store.save("s1", "i1", "cmd", "out", "", 0).unwrap();
        let path = store.record_path(id.as_str());
        let text = fs::read_to_string(&path).unwrap();
        let mut record: RecallRecord = serde_json::from_str(&text).unwrap();
        record.created_at = Utc::now() - Duration::days(31);
        atomic_write_json(&path, &record).unwrap();
        assert!(store.get("s1", id.as_str()).unwrap().is_none());
    }
}
