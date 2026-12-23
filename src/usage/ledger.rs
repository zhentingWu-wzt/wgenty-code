//! SQLite-backed append-only usage ledger with a background writer thread.

use super::attribution::UsagePurpose;
use crate::config::models::ModelEndpoint;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT_MS: u64 = 5000;

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("ledger database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("ledger io error: {0}")]
    Io(#[from] std::io::Error),
}

/// One recorded LLM call. Contains only token counts, cost and attribution
/// metadata — never prompts, responses, tool output or credentials.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageEventRecord {
    pub occurred_at_ms: i64,
    pub session_id: String,
    pub purpose: String,
    pub agent: Option<String>,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub uncached_input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: Option<f64>,
    pub pricing_source: String,
    pub project_path: Option<String>,
}

/// Resolve the default `usage.db` path respecting `WGENTY_HOME` (same layout
/// as settings: `$WGENTY_HOME/.wgenty-code/usage.db`).
pub fn default_usage_db_path() -> PathBuf {
    let home = std::env::var_os("WGENTY_HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    usage_db_path_for_home(&home)
}

pub fn usage_db_path_for_home(home: &Path) -> PathBuf {
    home.join(".wgenty-code").join("usage.db")
}

/// Open a SQLite connection and run idempotent migrations.
pub fn open_usage_db(path: &Path) -> Result<Connection, LedgerError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    migrate(&conn)?;
    Ok(conn)
}

fn migrate(conn: &Connection) -> Result<(), rusqlite::Error> {
    // WAL is best-effort (in-memory/test paths may report "memory").
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current >= SCHEMA_VERSION {
        return Ok(());
    }
    conn.execute_batch(
        "
        BEGIN IMMEDIATE;
        CREATE TABLE IF NOT EXISTS usage_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            occurred_at_ms INTEGER NOT NULL,
            session_id TEXT NOT NULL,
            purpose TEXT NOT NULL,
            agent TEXT,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            uncached_input_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,
            cache_write_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            total_tokens INTEGER NOT NULL,
            cost_usd REAL,
            pricing_source TEXT NOT NULL,
            project_path TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_usage_events_time ON usage_events(occurred_at_ms);
        CREATE INDEX IF NOT EXISTS idx_usage_events_session_time ON usage_events(session_id, occurred_at_ms);
        CREATE INDEX IF NOT EXISTS idx_usage_events_provider_model ON usage_events(provider, model);
        PRAGMA user_version = 1;
        COMMIT;
        ",
    )?;
    Ok(())
}

fn insert_record(conn: &Connection, record: &UsageEventRecord) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO usage_events (
            occurred_at_ms, session_id, purpose, agent, provider, model,
            input_tokens, uncached_input_tokens, cache_read_tokens,
            cache_write_tokens, output_tokens, total_tokens,
            cost_usd, pricing_source, project_path
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            record.occurred_at_ms,
            record.session_id,
            record.purpose,
            record.agent,
            record.provider,
            record.model,
            record.input_tokens as i64,
            record.uncached_input_tokens as i64,
            record.cache_read_tokens as i64,
            record.cache_write_tokens as i64,
            record.output_tokens as i64,
            record.total_tokens as i64,
            record.cost_usd,
            record.pricing_source,
            record.project_path,
        ],
    )?;
    Ok(())
}

enum LedgerMsg {
    Record(Box<UsageEventRecord>),
    Flush(Sender<()>),
    Shutdown,
}

struct LedgerInner {
    db_path: PathBuf,
    sender: Mutex<Option<Sender<LedgerMsg>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Cloneable handle to the background usage writer.
#[derive(Clone)]
pub struct UsageLedger {
    inner: Arc<LedgerInner>,
}

impl UsageLedger {
    /// Open (creating/migrating if needed) and start the writer thread.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, LedgerError> {
        let db_path = path.into();
        let conn = open_usage_db(&db_path)?;
        let (tx, rx) = mpsc::channel::<LedgerMsg>();
        let writer_path = db_path.clone();
        let handle = thread::Builder::new()
            .name("wgenty-usage-ledger".to_string())
            .spawn(move || {
                let mut conn = conn;
                while let Ok(msg) = rx.recv() {
                    match msg {
                        LedgerMsg::Record(record) => {
                            if let Err(error) = write_record(&mut conn, &record) {
                                tracing::warn!(
                                    error = %error,
                                    path = %writer_path.display(),
                                    "usage ledger write failed; continuing without failing request"
                                );
                            }
                        }
                        LedgerMsg::Flush(ack) => {
                            let _ = ack.send(());
                        }
                        LedgerMsg::Shutdown => break,
                    }
                }
            })?;
        Ok(Self {
            inner: Arc::new(LedgerInner {
                db_path,
                sender: Mutex::new(Some(tx)),
                thread: Mutex::new(Some(handle)),
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.db_path
    }

    /// Queue one record for persistence. Failures are logged/warned only and
    /// never propagate to the LLM request path.
    pub fn record(&self, record: UsageEventRecord) {
        let sender = self
            .inner
            .sender
            .lock()
            .expect("lock poisoned: usage ledger sender")
            .clone();
        if let Some(tx) = sender {
            if tx.send(LedgerMsg::Record(Box::new(record.clone()))).is_ok() {
                return;
            }
        }
        // Writer thread gone: best-effort synchronous fallback.
        match open_usage_db(&self.inner.db_path)
            .and_then(|mut conn| write_record(&mut conn, &record).map_err(LedgerError::from))
        {
            Ok(()) => {}
            Err(error) => {
                tracing::warn!(
                    error = %error,
                    "usage ledger fallback write failed; ignoring"
                );
            }
        }
    }

    /// Wait until all previously queued records have been processed.
    pub fn flush(&self) {
        let sender = self
            .inner
            .sender
            .lock()
            .expect("lock poisoned: usage ledger sender")
            .clone();
        if let Some(tx) = sender {
            let (ack_tx, ack_rx) = mpsc::channel();
            if tx.send(LedgerMsg::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv_timeout(Duration::from_secs(5));
            }
        }
    }

    /// Flush and stop the writer thread (used by tests and explicit shutdown).
    pub fn shutdown(&self) {
        let sender = self
            .inner
            .sender
            .lock()
            .expect("lock poisoned: usage ledger sender")
            .take();
        if let Some(tx) = sender {
            let _ = tx.send(LedgerMsg::Shutdown);
        }
        if let Some(handle) = self
            .inner
            .thread
            .lock()
            .expect("lock poisoned: usage ledger thread")
            .take()
        {
            let _ = handle.join();
        }
    }

    /// Alias kept for tests: flush and shut down.
    pub fn drop_flush(&self) {
        self.flush();
        self.shutdown();
    }
}

fn write_record(conn: &mut Connection, record: &UsageEventRecord) -> Result<(), rusqlite::Error> {
    let tx = conn.transaction()?;
    insert_record(&tx, record)?;
    tx.commit()
}

impl Drop for LedgerInner {
    fn drop(&mut self) {
        let sender = self.sender.lock().ok().and_then(|mut s| s.take());
        if let Some(tx) = sender {
            let _ = tx.send(LedgerMsg::Shutdown);
        }
        if let Some(handle) = self.thread.lock().ok().and_then(|mut h| h.take()) {
            let _ = handle.join();
        }
    }
}

/// Attribution and model identity for one completed API call.
#[derive(Debug, Clone)]
pub struct RecordAttribution {
    pub session_id: String,
    pub purpose: UsagePurpose,
    pub agent: Option<String>,
    pub project_path: Option<String>,
    pub provider: String,
    pub model: String,
}

/// Build a ledger record from a completed API call.
pub fn build_record(
    endpoint: &ModelEndpoint,
    attribution: &RecordAttribution,
    usage: &crate::api::Usage,
    occurred_at_ms: i64,
) -> UsageEventRecord {
    let split = super::pricing::token_split(usage);
    let quote = super::pricing::resolve_quote_for_endpoint(
        endpoint,
        &attribution.provider,
        &attribution.model,
        &split,
    );
    UsageEventRecord {
        occurred_at_ms,
        session_id: attribution.session_id.clone(),
        purpose: attribution.purpose.as_str().to_string(),
        agent: attribution.agent.clone(),
        provider: attribution.provider.clone(),
        model: attribution.model.clone(),
        input_tokens: split.input_tokens,
        uncached_input_tokens: split.uncached_input_tokens,
        cache_read_tokens: split.cache_read_tokens,
        cache_write_tokens: split.cache_write_tokens,
        output_tokens: split.output_tokens,
        total_tokens: split.total_tokens,
        cost_usd: quote.cost_usd,
        pricing_source: quote.source.as_str().to_string(),
        project_path: attribution.project_path.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::query::{query_summary, GroupBy, UsageFilter};
    use rusqlite::Connection;
    use std::sync::Arc;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-usage-ledger-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("usage.db")
    }

    fn sample(ts: i64, session: &str) -> UsageEventRecord {
        UsageEventRecord {
            occurred_at_ms: ts,
            session_id: session.to_string(),
            purpose: "main".to_string(),
            agent: None,
            provider: "openai".to_string(),
            model: "gpt-4o".to_string(),
            input_tokens: 10,
            uncached_input_tokens: 8,
            cache_read_tokens: 2,
            cache_write_tokens: 0,
            output_tokens: 5,
            total_tokens: 15,
            cost_usd: Some(0.001),
            pricing_source: "builtin".to_string(),
            project_path: Some("/proj".to_string()),
        }
    }

    #[test]
    fn path_resolution_respects_home() {
        let p = usage_db_path_for_home(Path::new("/tmp/fake-home"));
        assert_eq!(p, PathBuf::from("/tmp/fake-home/.wgenty-code/usage.db"));
    }

    #[test]
    fn init_is_idempotent_and_wal_enabled() {
        let path = temp_path("migrate");
        let _first = UsageLedger::open(&path).unwrap();
        let _second = UsageLedger::open(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn restart_persists_records() {
        let path = temp_path("restart");
        {
            let ledger = UsageLedger::open(&path).unwrap();
            ledger.record(sample(1000, "s1"));
            ledger.drop_flush();
        }
        let reopened = UsageLedger::open(&path).unwrap();
        reopened.record(sample(2000, "s1"));
        reopened.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 2);
        assert_eq!(summary.totals.total_tokens, 30);
    }

    #[test]
    fn concurrent_writes_are_not_lost() {
        let path = temp_path("concurrent");
        let ledger = Arc::new(UsageLedger::open(&path).unwrap());
        let mut handles = Vec::new();
        for t in 0..4 {
            let ledger = Arc::clone(&ledger);
            handles.push(thread::spawn(move || {
                for i in 0..25 {
                    ledger.record(sample(1000 + t * 100 + i, &format!("s{}", t)));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        ledger.drop_flush();
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 100);
    }

    #[test]
    fn record_after_failure_does_not_panic() {
        let path = temp_path("fallback");
        let ledger = UsageLedger::open(&path).unwrap();
        ledger.shutdown();
        // Writer thread is gone; record falls back to synchronous insert.
        ledger.record(sample(1000, "s1"));
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::None).unwrap();
        assert_eq!(summary.totals.calls, 1);
        // An invalid path is rejected at open, while record on a no-op global
        // ledger is covered elsewhere. The path must fail at the OS level on
        // every platform: /dev/null is a file on Unix; on Windows, a reserved
        // device name as a directory component is rejected by CreateFileW.
        #[cfg(unix)]
        let bad = "/dev/null/not-a-dir/usage.db".to_string();
        #[cfg(windows)]
        let bad = "C:\\NUL\\not-a-dir\\usage.db".to_string();
        assert!(UsageLedger::open(&bad).is_err());
    }
}
