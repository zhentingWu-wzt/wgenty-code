//! Durable storage for automation definitions and run history.
//!
//! Definitions live in a single JSON document ([`AutomationDocument`]) that is
//! replaced atomically on every write: serialize to a uniquely named temp
//! file in the same directory, `flush` + `sync_all`, restrict to 0600, then
//! `rename` over the target. A failed serialize/rename never touches the
//! previous file. Run history is an append-only JSONL audit log; readers
//! deduplicate by `run_id`, keeping the last record.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{anyhow, bail, Context};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::model::{Automation, RunRecord};

/// Startup dedup key: automation id + the scheduled instant of a run.
pub type DueKey = (String, DateTime<Utc>);

/// Number of trailing raw JSONL lines scanned when building the dedup set.
const DEDUP_WINDOW_LINES: usize = 1000;

/// On-disk definition document. `version` allows future migrations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationDocument {
    pub version: u32,
    #[serde(default)]
    pub automations: Vec<Automation>,
}

/// Restrict `path` to owner-only access. No-op off Unix.
pub fn restrict_file_0600(path: &Path) -> std::io::Result<()> {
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

/// Monotonic source of unique temp file names within a process.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path` atomically: unique same-directory temp file,
/// flush + `sync_all`, 0600, then rename. The previous file is left intact
/// when any earlier step fails. On Windows `rename` cannot replace an
/// existing destination, so the old file is first moved aside as a `.bak`
/// backup and restored if the final rename fails.
fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create parent dir for {}", path.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?
        .to_string_lossy();
    let unique = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        unique
    ));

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
        restrict_file_0600(&tmp)
            .with_context(|| format!("restrict permissions on {}", tmp.display()))?;
        replace_file(&tmp, path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

/// Rename `tmp` over `path`. Windows cannot rename over an existing
/// destination, so there the old file is moved to a `.bak` sibling first and
/// restored if the rename fails, never leaving the target missing.
fn replace_file(tmp: &Path, path: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let backup = path.with_extension("bak");
        let had_previous = path.exists();
        if had_previous {
            let _ = std::fs::remove_file(&backup);
            std::fs::rename(path, &backup).with_context(|| {
                format!("back up previous file {} before replace", path.display())
            })?;
        }
        if let Err(err) = std::fs::rename(tmp, path) {
            if had_previous {
                let _ = std::fs::rename(&backup, path);
            }
            return Err(err)
                .with_context(|| format!("rename {} over {}", tmp.display(), path.display()));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(tmp, path)
            .with_context(|| format!("rename {} over {}", tmp.display(), path.display()))
    }
}

/// Persistent store for automation definitions backed by one JSON file.
///
/// A single `tokio::sync::Mutex<()>` serializes every read-modify-write so
/// concurrent updates to different fields of the same definition never lose
/// each other's changes.
pub struct AutomationStore {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl AutomationStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            write_lock: Mutex::new(()),
        }
    }

    /// Load and validate the document. Missing files yield an empty document;
    /// corrupt JSON or invalid definitions are an error and the file is left
    /// untouched.
    fn load(&self) -> anyhow::Result<Vec<Automation>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", self.path.display()));
            }
        };
        let document: AutomationDocument = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse automation definitions {}", self.path.display()))?;
        // Records may carry serde defaults for `id`/timestamps, so every
        // loaded definition must still pass validation before use; a negative
        // grace must never flow out of the store.
        for automation in &document.automations {
            automation.validate().with_context(|| {
                format!(
                    "invalid automation {} in {}",
                    automation.id,
                    self.path.display()
                )
            })?;
        }
        Ok(document.automations)
    }

    /// Persist the full document. Never called on the error path of `load`,
    /// so a corrupt file can never be silently overwritten.
    fn save(&self, automations: Vec<Automation>) -> anyhow::Result<()> {
        let document = AutomationDocument {
            version: 1,
            automations,
        };
        let bytes =
            serde_json::to_vec_pretty(&document).context("serialize automation definitions")?;
        atomic_write(&self.path, &bytes)
    }

    /// Apply `f` to the matching definition inside one read-modify-write
    /// hold of the write lock.
    async fn mutate(
        &self,
        id: &str,
        f: impl FnOnce(&mut Automation),
    ) -> anyhow::Result<Automation> {
        let _guard = self.write_lock.lock().await;
        let mut automations = self.load()?;
        let target = automations
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or_else(|| anyhow!("automation {id} not found"))?;
        f(target);
        target
            .validate()
            .with_context(|| format!("updated automation {id} failed validation"))?;
        let updated = target.clone();
        self.save(automations)?;
        Ok(updated)
    }

    pub async fn list(&self) -> anyhow::Result<Vec<Automation>> {
        self.load()
    }

    pub async fn get(&self, id: &str) -> anyhow::Result<Option<Automation>> {
        Ok(self.load()?.into_iter().find(|a| a.id == id))
    }

    pub async fn insert(&self, value: Automation) -> anyhow::Result<Automation> {
        let _guard = self.write_lock.lock().await;
        value
            .validate()
            .with_context(|| format!("automation {} failed validation", value.id))?;
        let mut automations = self.load()?;
        if automations.iter().any(|a| a.id == value.id) {
            bail!("automation {} already exists", value.id);
        }
        let inserted = value;
        automations.push(inserted.clone());
        self.save(automations)?;
        Ok(inserted)
    }

    pub async fn update(
        &self,
        id: &str,
        f: impl FnOnce(&mut Automation),
    ) -> anyhow::Result<Automation> {
        self.mutate(id, f).await
    }

    pub async fn remove(&self, id: &str) -> anyhow::Result<bool> {
        let _guard = self.write_lock.lock().await;
        let mut automations = self.load()?;
        let before = automations.len();
        automations.retain(|a| a.id != id);
        if automations.len() == before {
            return Ok(false);
        }
        self.save(automations)?;
        Ok(true)
    }

    pub async fn set_enabled(&self, id: &str, enabled: bool) -> anyhow::Result<Automation> {
        self.mutate(id, |a| {
            a.enabled = enabled;
            a.updated_at = Utc::now();
        })
        .await
    }

    pub async fn set_last_run(
        &self,
        id: &str,
        at: DateTime<Utc>,
        session_id: Option<&str>,
    ) -> anyhow::Result<Automation> {
        let session_id = session_id.map(str::to_string);
        self.mutate(id, |a| {
            a.last_run_at = Some(at);
            if let Some(session_id) = session_id {
                a.last_session_id = Some(session_id);
            }
            a.updated_at = Utc::now();
        })
        .await
    }
}

/// Append-only JSONL audit log of run records.
///
/// Appends are serialized through a mutex and flushed before returning; a
/// failed append is an error, never a silent "recorded". Readers parse the
/// file tolerantly: lines that fail to deserialize are warned and skipped.
pub struct RunLog {
    path: PathBuf,
    append_lock: Mutex<()>,
}

impl RunLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            append_lock: Mutex::new(()),
        }
    }

    /// Parse every raw line, skipping (and warning on) bad ones.
    fn read_all(&self) -> anyhow::Result<Vec<RunRecord>> {
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", self.path.display()));
            }
        };
        Ok(Self::parse_lines(contents.lines()))
    }

    fn parse_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<RunRecord> {
        let mut records = Vec::new();
        for (index, line) in lines.enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<RunRecord>(line) {
                Ok(record) => records.push(record),
                Err(err) => {
                    tracing::warn!(
                        line = index + 1,
                        error = %err,
                        "skipping corrupt run history line"
                    );
                }
            }
        }
        records
    }

    /// Last record per `run_id` (file order: later lines win).
    fn dedup_by_run_id(records: Vec<RunRecord>) -> Vec<RunRecord> {
        let mut latest: HashMap<String, RunRecord> = HashMap::new();
        for record in records {
            latest.insert(record.run_id.clone(), record);
        }
        latest.into_values().collect()
    }

    /// Append one record as a JSON line. Serialized through `append_lock`,
    /// ends with `\n`, flushes (and syncs) before returning.
    pub async fn append(&self, record: &RunRecord) -> anyhow::Result<()> {
        let _guard = self.append_lock.lock().await;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir for {}", self.path.display()))?;
        }
        let mut line = serde_json::to_string(record).context("serialize run record")?;
        line.push('\n');
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("open {} for append", self.path.display()))?;
        restrict_file_0600(&self.path)
            .with_context(|| format!("restrict permissions on {}", self.path.display()))?;
        let mut file = file;
        file.write_all(line.as_bytes())
            .with_context(|| format!("append to {}", self.path.display()))?;
        file.flush()
            .with_context(|| format!("flush {}", self.path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", self.path.display()))?;
        Ok(())
    }

    /// Latest record per run for one automation, `scheduled_for` descending,
    /// truncated to `limit`. `limit = 0` returns empty.
    pub async fn recent(
        &self,
        automation_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<RunRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut rows: Vec<RunRecord> = Self::dedup_by_run_id(self.read_all()?)
            .into_iter()
            .filter(|r| r.automation_id == automation_id)
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.scheduled_for));
        rows.truncate(limit);
        Ok(rows)
    }

    /// The latest record for one `run_id`, across all automations.
    pub async fn get(&self, run_id: &str) -> anyhow::Result<Option<RunRecord>> {
        Ok(Self::dedup_by_run_id(self.read_all()?)
            .into_iter()
            .find(|r| r.run_id == run_id))
    }

    /// Dedup keys built from the last [`DEDUP_WINDOW_LINES`] raw lines only.
    /// Bad lines inside the window are warned and skipped.
    pub async fn dedup_set(&self) -> anyhow::Result<HashSet<DueKey>> {
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(HashSet::new());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", self.path.display()));
            }
        };
        let lines: Vec<&str> = contents.lines().collect();
        let window = lines
            .iter()
            .skip(lines.len().saturating_sub(DEDUP_WINDOW_LINES))
            .copied();
        let keys = Self::parse_lines(window)
            .into_iter()
            .map(|record| (record.automation_id, record.scheduled_for))
            .collect();
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::automations::model::{Automation, RunRecord, RunStatus, Target, When};
    use chrono::{DateTime, Utc};

    fn sample_automation(name: &str) -> Automation {
        Automation::new(
            name.to_string(),
            When::Cron {
                expr: "0 9 * * *".to_string(),
                tz: "Asia/Shanghai".to_string(),
            },
            "say hi".to_string(),
            Target::Workspace {
                path: "/tmp/ws".to_string(),
            },
        )
    }

    fn sample_run(automation_id: &str, scheduled_for: &str, status: RunStatus) -> RunRecord {
        RunRecord {
            run_id: format!("run-{automation_id}"),
            automation_id: automation_id.to_string(),
            scheduled_for: DateTime::parse_from_rfc3339(scheduled_for)
                .unwrap()
                .with_timezone(&Utc),
            started_at: Utc::now(),
            finished_at: None,
            status,
            session_id: None,
            worktree_path: None,
            flags: Vec::new(),
            note: None,
        }
    }

    #[tokio::test]
    async fn definitions_roundtrip_and_are_0600() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        let store = AutomationStore::new(&path);
        assert!(store.list().await.unwrap().is_empty());
        let inserted = store.insert(sample_automation("standup")).await.unwrap();
        assert_eq!(
            store.get(&inserted.id).await.unwrap().unwrap().name,
            "standup"
        );
        store.set_enabled(&inserted.id, true).await.unwrap();
        assert!(store.get(&inserted.id).await.unwrap().unwrap().enabled);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let reloaded = AutomationStore::new(&path);
        assert_eq!(reloaded.list().await.unwrap().len(), 1);
        assert!(reloaded.remove(&inserted.id).await.unwrap());
    }

    #[tokio::test]
    async fn corrupt_definition_is_error_not_empty_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        std::fs::write(&path, "{broken").unwrap();
        let before = std::fs::read(&path).unwrap();
        let err = AutomationStore::new(&path).list().await.unwrap_err();
        assert!(format!("{err:#}").contains("automations.json"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn concurrent_updates_to_different_fields_both_survive() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        let store = AutomationStore::new(&path);
        let inserted = store.insert(sample_automation("standup")).await.unwrap();
        let id = inserted.id.clone();
        let id2 = id.clone();
        let (name_result, prompt_result) = tokio::join!(
            store.update(&id, |a| a.name = "renamed".to_string()),
            store.update(&id2, |a| a.prompt = "new prompt".to_string()),
        );
        name_result.unwrap();
        prompt_result.unwrap();
        let reloaded = AutomationStore::new(&path);
        let after = reloaded.get(&id).await.unwrap().unwrap();
        assert_eq!(after.name, "renamed");
        assert_eq!(after.prompt, "new prompt");
    }

    #[tokio::test]
    async fn concurrent_enable_and_last_run_both_survive() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        let store = AutomationStore::new(&path);
        let inserted = store.insert(sample_automation("standup")).await.unwrap();
        let id = inserted.id.clone();
        let id2 = id.clone();
        let at = Utc::now();
        let (enabled_result, run_result) = tokio::join!(
            store.set_enabled(&id, true),
            store.set_last_run(&id2, at, Some("s-9")),
        );
        enabled_result.unwrap();
        run_result.unwrap();
        let reloaded = AutomationStore::new(&path);
        let after = reloaded.get(&id).await.unwrap().unwrap();
        assert!(after.enabled);
        assert_eq!(after.last_run_at, Some(at));
        assert_eq!(after.last_session_id.as_deref(), Some("s-9"));
        assert!(after.updated_at >= inserted.updated_at);
    }

    #[tokio::test]
    async fn run_log_keeps_last_version_and_sorts_recent() {
        let temp = tempfile::tempdir().unwrap();
        let log = RunLog::new(temp.path().join("automations/runs.jsonl"));
        let mut running = sample_run("a", "2026-12-29T09:00:00Z", RunStatus::Running);
        log.append(&running).await.unwrap();
        let mut done = running.clone();
        done.status = RunStatus::Succeeded;
        done.finished_at = Some(Utc::now());
        done.session_id = Some("s-1".into());
        log.append(&done).await.unwrap();
        running.automation_id = "b".into();
        running.run_id = "other".into();
        log.append(&running).await.unwrap();
        let rows = log.recent("a", 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, RunStatus::Succeeded);
        assert_eq!(rows[0].session_id.as_deref(), Some("s-1"));
        assert_eq!(
            log.get(&done.run_id).await.unwrap().unwrap().status,
            RunStatus::Succeeded
        );
        assert!(temp.path().join("automations/runs.jsonl").exists());
    }

    #[tokio::test]
    async fn dedup_reads_only_last_1000_raw_lines_and_skips_bad_lines() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runs.jsonl");
        let old = serde_json::to_string(&sample_run(
            "old",
            "2026-12-01T00:00:00Z",
            RunStatus::Succeeded,
        ))
        .unwrap();
        let recent = serde_json::to_string(&sample_run(
            "recent",
            "2026-12-29T00:00:00Z",
            RunStatus::Succeeded,
        ))
        .unwrap();
        std::fs::write(
            &path,
            format!("{old}\n{}\nnot-json\n{recent}\n", "{}\n".repeat(999)),
        )
        .unwrap();
        let keys = RunLog::new(&path).dedup_set().await.unwrap();
        assert!(keys.contains(&(
            "recent".into(),
            sample_run("recent", "2026-12-29T00:00:00Z", RunStatus::Succeeded).scheduled_for,
        )));
        assert!(!keys.iter().any(|(id, _)| id == "old"));
    }
}
