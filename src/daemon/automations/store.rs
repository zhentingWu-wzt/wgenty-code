//! Durable storage for automation definitions and run history.
//!
//! Definitions live in a single JSON document ([`AutomationDocument`]) that is
//! replaced from a uniquely named, flushed temp file in the same directory.
//! Unix uses atomic rename; Windows uses `MoveFileExW` replacement directly,
//! without first renaming the old target away. Run history is an append-only
//! JSONL audit log; readers deduplicate by `run_id`, keeping the last record.
//! These synchronous filesystem operations are for low-frequency scheduler
//! control-plane writes and small files, not a hot data path.

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use anyhow::{anyhow, bail, Context};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

#[cfg(test)]
use super::model::RunStatus;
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

#[cfg(all(test, unix))]
std::thread_local! {
    /// One-shot failure consumed immediately before the production Unix rename.
    static FAIL_NEXT_REPLACEMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Locks shared by all store instances for one canonical path in this daemon.
/// This is deliberately process-local, not a cross-daemon/distributed lock.
static PATH_LOCKS: OnceLock<std::sync::Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();

async fn path_lock(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let path = std::fs::canonicalize(&absolute).unwrap_or_else(|_| {
        // A missing target can still be aliased through `..` or a symlinked
        // parent. Canonicalize its parent without creating anything on disk.
        match (absolute.parent(), absolute.file_name()) {
            (Some(parent), Some(file_name)) => std::fs::canonicalize(parent)
                .map(|parent| parent.join(file_name))
                .unwrap_or(absolute),
            _ => absolute,
        }
    });
    #[cfg(windows)]
    let path = PathBuf::from(path.to_string_lossy().to_lowercase());
    let lock = {
        let locks = PATH_LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
        let mut locks = locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.get(&path).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(Mutex::new(()));
            locks.insert(path.clone(), Arc::downgrade(&lock));
            lock
        })
    };
    lock.lock_owned().await
}

fn temp_file_name(parent: &Path, file_name: &str, unique: u64) -> PathBuf {
    parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        unique
    ))
}

/// Exclusively create a fresh temp file, never truncating stale leftovers.
fn create_temp_file(
    parent: &Path,
    file_name: &str,
    start: u64,
) -> std::io::Result<(PathBuf, std::fs::File)> {
    for offset in 0..1024_u64 {
        let unique = start.wrapping_add(offset);
        let path = temp_file_name(parent, file_name, unique);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        ErrorKind::AlreadyExists,
        format!("could not allocate a fresh temp file for {file_name}"),
    ))
}

/// Write `bytes` via a unique same-directory temp file, `flush` + `sync_all`,
/// 0600, then platform replacement. Earlier failures leave the target intact.
/// Once the temp file exists, every error is returned and triggers best-effort
/// temp cleanup; no backup file is created. On Unix, a failed rename leaves the
/// old target intact.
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
    let (tmp, mut file) = create_temp_file(parent, &file_name, unique)
        .with_context(|| format!("create temp file for {}", path.display()))?;

    let write_result = (|| -> anyhow::Result<()> {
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
        sync_parent_dir(parent);
        Ok(())
    })();

    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
}

/// Best-effort parent directory sync. Directory handles are not supported by
/// Rust on every platform/filesystem; failure to open/sync one is non-fatal.
fn sync_parent_dir(parent: &Path) {
    if let Err(err) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
        tracing::debug!(path = %parent.display(), %err, "could not sync parent directory");
    }
}

#[cfg(windows)]
fn windows_move_file_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "MoveFileExW"]
        fn move_file_ex_w(existing: *const u16, replacement: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: both UTF-16 buffers are NUL terminated and live for the call.
    let result = unsafe {
        move_file_ex_w(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Write and flush one append record. Kept separate from file opening so a
/// real `Write::write` failure can be exercised without relying on a platform
/// special device.
fn write_append_line(mut writer: impl Write, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush().map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("flush {} after append: {err}", path.display()),
        )
    })
}

/// Unix uses the platform's atomic rename-over-existing operation. Windows
/// directly calls `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)` rather than
/// moving the old file away first; real-OS atomicity has not been tested in
/// this environment.
fn replace_file(tmp: &Path, path: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        windows_move_file_replace(tmp, path)
            .with_context(|| format!("replace {} with {}", path.display(), tmp.display()))
    }
    #[cfg(not(windows))]
    {
        #[cfg(all(test, unix))]
        if FAIL_NEXT_REPLACEMENT.with(|failure| failure.replace(false)) {
            return Err(std::io::Error::other("injected replacement failure"))
                .with_context(|| format!("rename {} over {}", tmp.display(), path.display()));
        }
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
    #[cfg(test)]
    fail_next_set_last_run: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    block_next_set_last_run: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl AutomationStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            #[cfg(test)]
            fail_next_set_last_run: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            block_next_set_last_run: std::sync::Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn fail_next_set_last_run(&self) {
        self.fail_next_set_last_run.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub fn block_next_set_last_run(&self) -> tokio::sync::oneshot::Sender<()> {
        let (release, wait) = tokio::sync::oneshot::channel();
        *self.block_next_set_last_run.lock().unwrap() = Some(wait);
        release
    }

    fn read_bytes(&self) -> anyhow::Result<Option<Vec<u8>>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", self.path.display()));
            }
        };
        Ok(Some(bytes))
    }

    /// Load and validate the document. Missing files yield an empty document;
    /// corrupt JSON or invalid definitions are an error and the file is left
    /// untouched.
    fn load(&self) -> anyhow::Result<Vec<Automation>> {
        let Some(bytes) = self.read_bytes()? else {
            return Ok(Vec::new());
        };
        let document: AutomationDocument = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse automation definitions {}", self.path.display()))?;
        let framing: serde_json::Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse automation definitions {}", self.path.display()))?;
        if !framing
            .get("automations")
            .is_some_and(serde_json::Value::is_array)
        {
            bail!(
                "invalid automation definitions {}: automations must be an array",
                self.path.display()
            );
        }
        if document.version != 1 {
            bail!(
                "unsupported automation document version {} in {}; expected version 1",
                document.version,
                self.path.display()
            );
        }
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
        let _guard = path_lock(&self.path).await;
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

    /// Scheduler-only per-entry fault isolation. Document framing errors stay
    /// fatal; malformed records are warned about and omitted without rewriting.
    pub(crate) async fn list_for_scheduling(&self) -> anyhow::Result<Vec<Automation>> {
        let Some(bytes) = self.read_bytes()? else {
            return Ok(Vec::new());
        };
        let document: serde_json::Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse automation definitions {}", self.path.display()))?;
        let version = document
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                anyhow!(
                    "invalid or missing automation document version in {}",
                    self.path.display()
                )
            })?;
        if version != 1 {
            bail!(
                "unsupported automation document version {version} in {}; expected version 1",
                self.path.display()
            );
        }
        let entries = document
            .get("automations")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                anyhow!(
                    "invalid automation definitions {}: automations must be an array",
                    self.path.display()
                )
            })?;
        let mut automations = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let parsed = (|| {
                for field in ["id", "created_at", "updated_at"] {
                    if entry.get(field).is_none() {
                        bail!("missing required persisted field {field}");
                    }
                }
                let automation: Automation = serde_json::from_value(entry.clone())
                    .with_context(|| format!("deserialize automation entry {index}"))?;
                automation
                    .validate()
                    .with_context(|| format!("invalid automation {}", automation.id))?;
                Ok(automation)
            })();
            match parsed {
                Ok(automation) => automations.push(automation),
                Err(error) => tracing::warn!(
                    path = %self.path.display(),
                    index,
                    automation_id = entry.get("id").and_then(serde_json::Value::as_str).unwrap_or("<unknown>"),
                    error = format!("{error:#}"),
                    "automation scheduler skipped malformed definition"
                ),
            }
        }
        Ok(automations)
    }

    pub async fn get(&self, id: &str) -> anyhow::Result<Option<Automation>> {
        Ok(self.load()?.into_iter().find(|a| a.id == id))
    }

    pub async fn insert(&self, value: Automation) -> anyhow::Result<Automation> {
        let _guard = path_lock(&self.path).await;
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
        let _guard = path_lock(&self.path).await;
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
        #[cfg(test)]
        if self.fail_next_set_last_run.swap(false, Ordering::AcqRel) {
            bail!("injected set_last_run failure");
        }
        #[cfg(test)]
        let wait = self.block_next_set_last_run.lock().unwrap().take();
        #[cfg(test)]
        if let Some(wait) = wait {
            let _ = wait.await;
        }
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
    #[cfg(test)]
    fail_next_session_running_append: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_next_session_terminal_append: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    terminal_append_failure_observed: std::sync::atomic::AtomicBool,
}

impl RunLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            #[cfg(test)]
            fail_next_session_running_append: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_session_terminal_append: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            terminal_append_failure_observed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub fn fail_next_session_running_append(&self) {
        self.fail_next_session_running_append
            .store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub fn fail_next_session_terminal_append(&self) {
        self.fail_next_session_terminal_append
            .store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub fn terminal_append_failure_was_observed(&self) -> bool {
        self.terminal_append_failure_observed
            .load(Ordering::Acquire)
    }

    /// Parse every raw byte line, skipping (and warning on) bad UTF-8/JSON.
    fn read_all(&self) -> anyhow::Result<Vec<RunRecord>> {
        let contents = match std::fs::read(&self.path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", self.path.display()));
            }
        };
        Ok(Self::parse_lines(
            Self::raw_lines(&contents)
                .into_iter()
                .enumerate()
                .map(|(index, line)| (index + 1, line)),
        ))
    }

    fn raw_lines(bytes: &[u8]) -> Vec<&[u8]> {
        if bytes.is_empty() {
            return Vec::new();
        }
        let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
        if bytes.last() == Some(&b'\n') {
            lines.pop();
        }
        lines
    }

    fn parse_lines<'a>(lines: impl Iterator<Item = (usize, &'a [u8])>) -> Vec<RunRecord> {
        let mut records = Vec::new();
        for (line_number, line) in lines {
            if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                continue;
            }
            let line = match std::str::from_utf8(line) {
                Ok(line) => line,
                Err(err) => {
                    tracing::warn!(
                        line = line_number,
                        error = %err,
                        "skipping non-UTF8 run history line"
                    );
                    continue;
                }
            };
            match serde_json::from_str::<RunRecord>(line) {
                Ok(record) => records.push(record),
                Err(err) => {
                    tracing::warn!(
                        line = line_number,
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

    /// Append one record as a JSON line. Serialized through `path_lock`,
    /// ends with `\n`, flushes (and syncs) before returning.
    pub async fn append(&self, record: &RunRecord) -> anyhow::Result<()> {
        #[cfg(test)]
        if record.status == RunStatus::Running
            && record.finished_at.is_none()
            && record.session_id.is_some()
            && self
                .fail_next_session_running_append
                .swap(false, Ordering::AcqRel)
        {
            bail!("injected accepted running append failure");
        }
        #[cfg(test)]
        if record.finished_at.is_some()
            && record.session_id.is_some()
            && self
                .fail_next_session_terminal_append
                .swap(false, Ordering::AcqRel)
        {
            self.terminal_append_failure_observed
                .store(true, Ordering::Release);
            bail!("injected terminal append failure");
        }
        let _guard = path_lock(&self.path).await;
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
        write_append_line(&mut file, &self.path, line.as_bytes())
            .with_context(|| format!("append to {}", self.path.display()))?;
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
        let contents = match std::fs::read(&self.path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(HashSet::new());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", self.path.display()));
            }
        };
        let lines = Self::raw_lines(&contents);
        let start = lines.len().saturating_sub(DEDUP_WINDOW_LINES);
        let window = lines
            .into_iter()
            .enumerate()
            .skip(start)
            .map(|(index, line)| (index + 1, line));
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
        let write_err = AutomationStore::new(&path)
            .insert(sample_automation("must-not-be-written"))
            .await
            .unwrap_err();
        assert!(format!("{write_err:#}").contains("automations.json"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn scheduling_list_skips_only_bad_entries_and_preserves_identity_requirements() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        let store = AutomationStore::new(&path);
        let good = store.insert(sample_automation("good")).await.unwrap();
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut malformed_cron = document["automations"][0].clone();
        malformed_cron["id"] = serde_json::json!("bad-cron");
        malformed_cron["when"]["expr"] = serde_json::json!("not a cron");
        let mut missing_id = document["automations"][0].clone();
        missing_id["id"] = serde_json::json!("must-not-be-replaced");
        missing_id.as_object_mut().unwrap().remove("id");
        let mut missing_created_at = document["automations"][0].clone();
        missing_created_at["id"] = serde_json::json!("must-not-get-a-new-timestamp");
        missing_created_at
            .as_object_mut()
            .unwrap()
            .remove("created_at");
        let mut missing_updated_at = document["automations"][0].clone();
        missing_updated_at["id"] = serde_json::json!("must-not-get-an-update-timestamp");
        missing_updated_at
            .as_object_mut()
            .unwrap()
            .remove("updated_at");
        let mut invalid_target = document["automations"][0].clone();
        invalid_target["id"] = serde_json::json!("must-not-get-a-default-target");
        invalid_target["target"] = serde_json::json!({"kind": "invalid_target"});
        document["automations"] = serde_json::json!([
            malformed_cron,
            missing_id,
            missing_created_at,
            missing_updated_at,
            invalid_target,
            document["automations"][0].clone(),
        ]);
        std::fs::write(&path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();

        let loaded = store.list_for_scheduling().await.unwrap();
        assert_eq!(
            loaded
                .iter()
                .map(|automation| automation.id.as_str())
                .collect::<Vec<_>>(),
            vec![good.id.as_str()]
        );
        assert!(store.list().await.is_err());

        std::fs::write(&path, "{broken").unwrap();
        let error = store.list_for_scheduling().await.unwrap_err();
        assert!(format!("{error:#}").contains(&path.display().to_string()));
        for invalid in [
            serde_json::json!({"version": 2, "automations": []}),
            serde_json::json!({"version": 1}),
            serde_json::json!({"version": 1, "automations": {}}),
        ] {
            std::fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            let error = store.list_for_scheduling().await.unwrap_err();
            assert!(
                format!("{error:#}").contains(&path.display().to_string()),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn document_errors_preserve_bytes_across_strict_reads_and_writes() {
        for (label, contents) in [
            ("malformed JSON", "{broken".as_bytes()),
            (
                "unsupported version",
                br#"{"version":2,"automations":[],"preserve":"bytes"}"#,
            ),
            (
                "missing automations",
                br#"{"version":1,"preserve":"bytes"}"#,
            ),
            (
                "non-array automations",
                br#"{"version":1,"automations":{},"preserve":"bytes"}"#,
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("automations.json");
            std::fs::write(&path, contents).unwrap();
            let before = std::fs::read(&path).unwrap();
            let store = AutomationStore::new(&path);

            assert!(store.list().await.is_err(), "{label}: strict list");
            assert!(
                store.list_for_scheduling().await.is_err(),
                "{label}: scheduling list"
            );
            assert!(
                store
                    .insert(sample_automation("must-not-write"))
                    .await
                    .is_err(),
                "{label}: insert"
            );
            assert!(
                store
                    .update("missing", |automation| automation.enabled = true)
                    .await
                    .is_err(),
                "{label}: update"
            );
            assert!(store.remove("missing").await.is_err(), "{label}: remove");
            assert!(
                store.set_enabled("missing", true).await.is_err(),
                "{label}: set_enabled"
            );
            assert!(
                store
                    .set_last_run("missing", Utc::now(), None)
                    .await
                    .is_err(),
                "{label}: set_last_run"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before, "{label}");
        }
    }

    #[tokio::test]
    async fn unsupported_document_version_is_an_error_and_writes_preserve_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        let before = br#"{
  "version": 2,
  "automations": [],
  "future_field": "preserve me exactly"
}"#;
        std::fs::write(&path, before).unwrap();

        let store = AutomationStore::new(&path);
        let err = store.list().await.unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("automations.json"), "{message}");
        assert!(message.contains("version 2"), "{message}");

        let write_err = store
            .insert(sample_automation("must-not-be-written"))
            .await
            .unwrap_err();
        assert!(format!("{write_err:#}").contains("version 2"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    async fn assert_concurrent_rmw_updates_survive(first_path: &Path, second_path: &Path) {
        let target = sample_automation("standup");
        let target_id = target.id.clone();
        let automations = std::iter::once(target)
            .chain((0..2_000).map(|index| {
                let mut automation = sample_automation(&format!("padding-{index}"));
                automation.id = format!("padding-{index}");
                automation
            }))
            .collect();
        std::fs::write(
            first_path,
            serde_json::to_vec(&AutomationDocument {
                version: 1,
                automations,
            })
            .unwrap(),
        )
        .unwrap();

        for round in 0..8 {
            let first = AutomationStore::new(first_path);
            let second = AutomationStore::new(second_path);
            let start = std::sync::Arc::new(std::sync::Barrier::new(2));
            let first_start = start.clone();
            let second_start = start.clone();
            let first_id = target_id.clone();
            let second_id = target_id.clone();
            let (first_result, second_result) = tokio::join!(
                tokio::spawn(async move {
                    first_start.wait();
                    first
                        .update(&first_id, move |automation| {
                            automation.name = format!("renamed-{round}");
                        })
                        .await
                }),
                tokio::spawn(async move {
                    second_start.wait();
                    second
                        .update(&second_id, move |automation| {
                            automation.prompt = format!("new-prompt-{round}");
                        })
                        .await
                }),
            );
            first_result.unwrap().unwrap();
            second_result.unwrap().unwrap();

            let after = AutomationStore::new(first_path)
                .get(&target_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after.name, format!("renamed-{round}"));
            assert_eq!(after.prompt, format!("new-prompt-{round}"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn independent_store_instances_do_not_lose_concurrent_rmw_updates() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        assert_concurrent_rmw_updates_survive(&path, &path).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn independent_store_aliases_join_without_losing_updates() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        std::fs::create_dir(temp.path().join("nested")).unwrap();
        let alias = temp
            .path()
            .join("nested")
            .join("..")
            .join("automations.json");
        assert_concurrent_rmw_updates_survive(&path, &alias).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_targets_under_symlinked_parents_share_one_lock() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let direct = real.join("automations.json");
        let via_alias = alias.join("automations.json");

        let alias_guard = path_lock(&via_alias).await;
        let mut waiting = tokio::spawn(async move { path_lock(&direct).await });
        let early = tokio::time::timeout(std::time::Duration::from_millis(50), &mut waiting).await;
        assert!(
            early.is_err(),
            "aliases for one missing target acquired independent locks"
        );
        drop(alias_guard);
        let _direct_guard = waiting.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn independent_run_log_instances_preserve_all_concurrent_appends() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runs.jsonl");
        let first = RunLog::new(&path);
        let second = RunLog::new(&path);
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let first_start = start.clone();
        let second_start = start.clone();
        let (first_result, second_result) = tokio::join!(
            tokio::spawn(async move {
                first_start.wait();
                for index in 0..10 {
                    let mut record =
                        sample_run("first", "2026-12-29T09:00:00Z", RunStatus::Succeeded);
                    record.run_id = format!("first-{index}");
                    first.append(&record).await.unwrap();
                }
            }),
            tokio::spawn(async move {
                second_start.wait();
                for index in 0..10 {
                    let mut record =
                        sample_run("second", "2026-12-29T10:00:00Z", RunStatus::Succeeded);
                    record.run_id = format!("second-{index}");
                    second.append(&record).await.unwrap();
                }
            }),
        );
        first_result.unwrap();
        second_result.unwrap();

        let log = RunLog::new(&path);
        assert_eq!(log.recent("first", 20).await.unwrap().len(), 10);
        assert_eq!(log.recent("second", 20).await.unwrap().len(), 10);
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

    #[tokio::test]
    async fn invalid_utf8_only_skips_the_corrupt_raw_line() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runs.jsonl");
        let first = sample_run("first", "2026-12-28T00:00:00Z", RunStatus::Succeeded);
        let last = sample_run("last", "2026-12-29T00:00:00Z", RunStatus::Succeeded);
        let mut bytes = serde_json::to_vec(&first).unwrap();
        bytes.extend_from_slice(b"\n\xff\xfe_not_utf8\n");
        bytes.extend_from_slice(&serde_json::to_vec(&last).unwrap());
        bytes.push(b'\n');
        std::fs::write(&path, bytes).unwrap();

        let log = RunLog::new(&path);
        assert_eq!(
            log.get(&first.run_id).await.unwrap().unwrap().run_id,
            first.run_id
        );
        assert_eq!(
            log.get(&last.run_id).await.unwrap().unwrap().run_id,
            last.run_id
        );
        let keys = log.dedup_set().await.unwrap();
        assert!(keys.contains(&(first.automation_id.clone(), first.scheduled_for)));
        assert!(keys.contains(&(last.automation_id.clone(), last.scheduled_for)));
    }

    #[tokio::test]
    async fn dedup_bad_line_warning_uses_the_original_file_line_number() {
        #[derive(Clone)]
        struct SharedBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for SharedBuffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runs.jsonl");
        let old = serde_json::to_string(&sample_run(
            "old",
            "2026-12-01T00:00:00Z",
            RunStatus::Succeeded,
        ))
        .unwrap();
        std::fs::write(
            &path,
            format!("{old}\n{old}\n{}not-json\n", format!("{old}\n").repeat(999)),
        )
        .unwrap();
        let output = SharedBuffer(Default::default());
        let captured = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || output.clone())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);

        RunLog::new(&path).dedup_set().await.unwrap();
        let output = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("line=1002"), "captured logs: {output}");
    }

    #[tokio::test]
    async fn recent_sorts_multiple_records_by_scheduled_for_before_limit() {
        let temp = tempfile::tempdir().unwrap();
        let log = RunLog::new(temp.path().join("runs.jsonl"));
        for (run_id, scheduled_for) in [
            ("oldest", "2026-12-27T00:00:00Z"),
            ("newest", "2026-12-29T00:00:00Z"),
            ("middle", "2026-12-28T00:00:00Z"),
        ] {
            let mut record = sample_run("a", scheduled_for, RunStatus::Succeeded);
            record.run_id = run_id.to_string();
            log.append(&record).await.unwrap();
        }

        let rows = log.recent("a", 2).await.unwrap();
        let run_ids: Vec<&str> = rows.iter().map(|row| row.run_id.as_str()).collect();
        assert_eq!(run_ids, ["newest", "middle"]);
        assert!(log.recent("a", 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn append_open_or_write_failure_is_returned() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runs.jsonl");
        std::fs::create_dir(&path).unwrap();
        let record = sample_run("a", "2026-12-29T00:00:00Z", RunStatus::Running);
        let err = RunLog::new(&path).append(&record).await.unwrap_err();
        assert!(format!("{err:#}").contains("runs.jsonl"));
    }

    #[test]
    fn temp_creation_does_not_truncate_a_stale_colliding_file() {
        let temp = tempfile::tempdir().unwrap();
        let (_first_path, first_file) =
            create_temp_file(temp.path(), "automations.json", 0).unwrap();
        drop(first_file);
        let stale_path = temp_file_name(temp.path(), "automations.json", 1);
        std::fs::write(&stale_path, b"stale bytes that must survive").unwrap();

        let (_actual_path, actual_file) =
            create_temp_file(temp.path(), "automations.json", 0).unwrap();
        drop(actual_file);
        assert_eq!(
            std::fs::read(&stale_path).unwrap(),
            b"stale bytes that must survive"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_replacement_failure_preserves_target_and_cleans_temporary_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("automations.json");
        let store = AutomationStore::new(&path);
        let inserted = store.insert(sample_automation("before")).await.unwrap();
        let before = std::fs::read(&path).unwrap();

        FAIL_NEXT_REPLACEMENT.with(|failure| failure.set(true));
        let err = store.set_enabled(&inserted.id, true).await.unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message.contains("injected replacement failure"),
            "{message}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let leftovers: Vec<PathBuf> = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|entry| {
                entry
                    .extension()
                    .is_some_and(|extension| extension == "tmp" || extension == "bak")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "replacement left files: {leftovers:?}"
        );
    }

    #[test]
    fn append_writer_failure_is_propagated() {
        struct FailingWriter;

        impl std::io::Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("injected append write failure"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let err = write_append_line(FailingWriter, Path::new("runs.jsonl"), b"{}\n").unwrap_err();
        assert_eq!(err.to_string(), "injected append write failure");
    }
}
