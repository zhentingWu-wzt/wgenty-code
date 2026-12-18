//! Append-only SQLite ledger of tool-call outcomes with a background writer.
//!
//! Each row is one tool invocation: who called which tool, whether it
//! succeeded, why it failed (a closed [`FailureCategory`] plus the raw
//! `ToolError.code`), and how long it took. Arguments and outputs are never
//! persisted.

use crate::tool_metrics::query::FailureCategory;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 2;
const BUSY_TIMEOUT_MS: u64 = 5000;

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("tool metrics database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("tool metrics io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Coarse outcome of one tool invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallOutcome {
    /// Tool returned `Ok(output)`.
    Success,
    /// Tool returned `Err(ToolError)`.
    Failed,
    /// Call never reached the tool: permission policy, guardian or a
    /// PreToolUse hook refused it.
    Denied,
}

impl ToolCallOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Denied => "denied",
        }
    }
}

/// One recorded tool invocation (metadata only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallRecord {
    pub occurred_at_ms: i64,
    pub session_id: String,
    /// Agent identity within the session (`None` for the root agent).
    pub agent_id: Option<String>,
    /// `root` or a named subagent role (`explore`, `plan`, …).
    pub agent_role: Option<String>,
    pub tool_name: String,
    /// `builtin` or the MCP server name for proxied tools.
    pub tool_source: String,
    pub outcome: ToolCallOutcome,
    /// `Success` → `None`; otherwise the closed classification.
    pub category: Option<FailureCategory>,
    /// Raw `ToolError.code` (or denial reason) as emitted by the tool.
    pub error_code: Option<String>,
    pub duration_ms: u64,
    /// Byte length of the tool output content (`0` for failures).
    pub output_bytes: u64,
    /// Process exit code when the tool ran a command.
    pub exit_code: Option<i32>,
    pub project_path: Option<String>,
    /// Sanitized first token of the command for command-class tools.
    ///
    /// Only the leading token is kept (`cargo`, `./scripts/deploy.sh`), never
    /// arguments; a token outside the allowlist is stored as `<other>`.
    ///
    /// Known trade-offs, all deliberate:
    /// - A token may be a full **absolute path** (`/Users/alice/proj/run.sh`),
    ///   so a user name or directory name can land in the ledger. Only
    ///   arguments and environment values are guaranteed to be excluded.
    /// - Commands that start with a quote (`"cargo" test`) or use a non-ASCII
    ///   executable name (`café …`) fall outside the allowlist and collapse
    ///   into `<other>` in the command-head breakdown.
    pub command_head: Option<String>,
}

impl ToolCallRecord {
    /// Build a success record from the measured call.
    pub fn success(
        occurred_at_ms: i64,
        session_id: impl Into<String>,
        tool_name: impl Into<String>,
        tool_source: impl Into<String>,
        duration_ms: u64,
        output_bytes: u64,
    ) -> Self {
        Self {
            occurred_at_ms,
            session_id: session_id.into(),
            agent_id: None,
            agent_role: None,
            tool_name: tool_name.into(),
            tool_source: tool_source.into(),
            outcome: ToolCallOutcome::Success,
            category: None,
            error_code: None,
            duration_ms,
            output_bytes,
            exit_code: None,
            project_path: None,
            command_head: None,
        }
    }

    /// Build a failure record with its classification.
    pub fn failure(
        occurred_at_ms: i64,
        session_id: impl Into<String>,
        tool_name: impl Into<String>,
        tool_source: impl Into<String>,
        category: FailureCategory,
        error_code: Option<String>,
        duration_ms: u64,
    ) -> Self {
        Self {
            occurred_at_ms,
            session_id: session_id.into(),
            agent_id: None,
            agent_role: None,
            tool_name: tool_name.into(),
            tool_source: tool_source.into(),
            outcome: ToolCallOutcome::Failed,
            category: Some(category),
            error_code,
            duration_ms,
            output_bytes: 0,
            exit_code: None,
            project_path: None,
            command_head: None,
        }
    }

    /// Build a denial record (policy / guardian / hook refused before run).
    pub fn denied(
        occurred_at_ms: i64,
        session_id: impl Into<String>,
        tool_name: impl Into<String>,
        tool_source: impl Into<String>,
        category: FailureCategory,
        reason: impl Into<String>,
        duration_ms: u64,
    ) -> Self {
        Self {
            occurred_at_ms,
            session_id: session_id.into(),
            agent_id: None,
            agent_role: None,
            tool_name: tool_name.into(),
            tool_source: tool_source.into(),
            outcome: ToolCallOutcome::Denied,
            category: Some(category),
            error_code: Some(reason.into()),
            duration_ms,
            output_bytes: 0,
            exit_code: None,
            project_path: None,
            command_head: None,
        }
    }

    pub fn with_agent(mut self, agent_id: Option<impl Into<String>>, role: Option<String>) -> Self {
        self.agent_id = agent_id.map(Into::into);
        self.agent_role = role;
        self
    }

    pub fn with_exit_code(mut self, exit_code: Option<i32>) -> Self {
        self.exit_code = exit_code;
        self
    }

    pub fn with_project_path(mut self, path: Option<impl Into<String>>) -> Self {
        self.project_path = path.map(Into::into);
        self
    }

    /// Attach the sanitized command head (command-class tools only).
    pub fn with_command_head(mut self, head: Option<String>) -> Self {
        self.command_head = head;
        self
    }
}

/// Open a SQLite connection and run idempotent migrations.
pub fn open_tool_metrics_db(path: &Path) -> Result<Connection, LedgerError> {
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

/// Ensure the database uses WAL so a reader (CLI query) never blocks the
/// background writer, and vice versa.
///
/// `PRAGMA journal_mode = WAL` needs an exclusive lock and SQLite returns
/// `SQLITE_BUSY` immediately for it — the `busy_timeout` handler does *not*
/// apply to the journal-mode switch. When two processes open the same file at
/// the same time (daemon + CLI after an upgrade) one of them would fail here,
/// so the switch is retried with a short backoff until it succeeds, the file is
/// already WAL, or the timeout elapses.
fn ensure_wal_journal(conn: &Connection) -> Result<(), rusqlite::Error> {
    let deadline = std::time::Instant::now() + Duration::from_millis(BUSY_TIMEOUT_MS);
    let mut backoff = Duration::from_millis(2);
    loop {
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if mode.eq_ignore_ascii_case("wal") {
            return Ok(());
        }
        match conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(error) => {
                let busy = matches!(
                    error,
                    rusqlite::Error::SqliteFailure(e, _)
                        if e.code == rusqlite::ErrorCode::DatabaseBusy
                            || e.code == rusqlite::ErrorCode::DatabaseLocked
                );
                if !busy || std::time::Instant::now() >= deadline {
                    return Err(error);
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
        }
    }
}

fn migrate(conn: &Connection) -> Result<(), rusqlite::Error> {
    // Fast path (no write lock): an already-migrated database returns here
    // after a plain `PRAGMA user_version` read. This is what makes the read
    // path (CLI query, daemon `query_summary`) genuinely lock-free, as the
    // WAL comment above promises: taking `BEGIN IMMEDIATE` — or even touching
    // `PRAGMA journal_mode` — on every open would grab a write lock and make a
    // reader block behind (or fail against) the background writer.
    //
    // Known, accepted trade-offs of this fast path:
    // 1. The write transaction's column-existence check is skipped, so a
    //    database stamped at `SCHEMA_VERSION` whose `command_head` column was
    //    dropped by an external actor no longer self-heals on open (it used to
    //    converge via that check). This state cannot arise through this code's
    //    own paths — the DDL, the `ALTER TABLE` and the version stamp are
    //    applied atomically in one transaction — so trading the self-healing of
    //    a hand-edited/corrupted file for a lock-free read path is deliberate.
    // 2. `ensure_wal_journal` is skipped too, so a v2 database that is *not* in
    //    WAL mode is not switched over on open. It cannot happen for files this
    //    code created or migrated: `journal_mode=WAL` is a persistent property
    //    of the database file and the migrating path above always sets it
    //    before stamping the version.
    let current: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current >= SCHEMA_VERSION {
        return Ok(());
    }

    // `journal_mode` cannot be changed inside a transaction.
    ensure_wal_journal(conn)?;

    // The whole migration runs inside one `BEGIN IMMEDIATE` write transaction
    // so the version read, the DDL and the version stamp are atomic. Readers
    // (or a second opener racing us) cannot observe — or produce — a half
    // migrated file, and concurrent openers serialize instead of one of them
    // failing with `duplicate column name: command_head`.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    // Re-read the version inside the transaction; the value read before
    // acquiring the write lock is only a hint.
    let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current < 1 {
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS tool_calls (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                occurred_at_ms INTEGER NOT NULL,
                session_id TEXT NOT NULL,
                agent_id TEXT,
                agent_role TEXT,
                tool_name TEXT NOT NULL,
                tool_source TEXT NOT NULL,
                outcome TEXT NOT NULL,
                category TEXT,
                error_code TEXT,
                duration_ms INTEGER NOT NULL,
                output_bytes INTEGER NOT NULL,
                exit_code INTEGER,
                project_path TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_tool_calls_time ON tool_calls(occurred_at_ms);
            CREATE INDEX IF NOT EXISTS idx_tool_calls_tool_time ON tool_calls(tool_name, occurred_at_ms);
            CREATE INDEX IF NOT EXISTS idx_tool_calls_session_time ON tool_calls(session_id, occurred_at_ms);
            CREATE INDEX IF NOT EXISTS idx_tool_calls_outcome ON tool_calls(outcome, occurred_at_ms);
            ",
        )?;
    }

    // v1 -> v2: add `command_head`. Guarded by a column-existence check (now
    // inside the write transaction) rather than only the version stamp, so a
    // partially migrated database (column already added, version not stamped)
    // converges instead of erroring on a duplicate ADD COLUMN.
    if !column_exists(&tx, "tool_calls", "command_head")? {
        tx.execute_batch("ALTER TABLE tool_calls ADD COLUMN command_head TEXT;")?;
    }
    if current < SCHEMA_VERSION {
        tx.execute_batch("PRAGMA user_version = 2;")?;
    }
    tx.commit()?;
    Ok(())
}

/// Whether `table` already has a column named `column`.
fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({})", table))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn insert_record(conn: &Connection, record: &ToolCallRecord) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO tool_calls (
            occurred_at_ms, session_id, agent_id, agent_role, tool_name, tool_source,
            outcome, category, error_code, duration_ms, output_bytes, exit_code, project_path,
            command_head
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            record.occurred_at_ms,
            record.session_id,
            record.agent_id,
            record.agent_role,
            record.tool_name,
            record.tool_source,
            record.outcome.as_str(),
            record.category.map(|c| c.as_str()),
            record.error_code,
            record.duration_ms as i64,
            record.output_bytes as i64,
            record.exit_code,
            record.project_path,
            record.command_head,
        ],
    )?;
    Ok(())
}

fn write_record(conn: &mut Connection, record: &ToolCallRecord) -> Result<(), rusqlite::Error> {
    let tx = conn.transaction()?;
    insert_record(&tx, record)?;
    tx.commit()
}

enum LedgerMsg {
    Record(Box<ToolCallRecord>),
    Flush(std::sync::mpsc::Sender<()>),
    Shutdown,
}

struct LedgerInner {
    db_path: PathBuf,
    sender: Mutex<Option<Sender<LedgerMsg>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// Cloneable handle to the background writer thread.
#[derive(Clone)]
pub struct ToolMetricsLedger {
    inner: Arc<LedgerInner>,
}

impl ToolMetricsLedger {
    /// Open (creating/migrating if needed) and start the writer thread.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, LedgerError> {
        let db_path = path.into();
        let conn = open_tool_metrics_db(&db_path)?;
        let (tx, rx) = mpsc::channel::<LedgerMsg>();
        let writer_path = db_path.clone();
        let handle = thread::Builder::new()
            .name("wgenty-tool-metrics".to_string())
            .spawn(move || {
                let mut conn = conn;
                while let Ok(msg) = rx.recv() {
                    match msg {
                        LedgerMsg::Record(record) => {
                            if let Err(error) = write_record(&mut conn, &record) {
                                tracing::warn!(
                                    error = %error,
                                    path = %writer_path.display(),
                                    "tool metrics write failed; continuing without failing request"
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

    /// Queue one record. Failures are logged only and never propagate to the
    /// tool-call path.
    pub fn record(&self, record: ToolCallRecord) {
        let sender = self
            .inner
            .sender
            .lock()
            .expect("lock poisoned: tool metrics sender")
            .clone();
        if let Some(tx) = sender {
            if tx.send(LedgerMsg::Record(Box::new(record.clone()))).is_ok() {
                return;
            }
        }
        // Writer thread gone: best-effort synchronous fallback.
        match open_tool_metrics_db(&self.inner.db_path)
            .and_then(|mut conn| write_record(&mut conn, &record).map_err(LedgerError::from))
        {
            Ok(()) => {}
            Err(error) => {
                tracing::warn!(error = %error, "tool metrics fallback write failed; ignoring");
            }
        }
    }

    /// Wait until all previously queued records have been processed.
    pub fn flush(&self) {
        let sender = self
            .inner
            .sender
            .lock()
            .expect("lock poisoned: tool metrics sender")
            .clone();
        if let Some(tx) = sender {
            let (ack_tx, ack_rx) = mpsc::channel();
            if tx.send(LedgerMsg::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv_timeout(Duration::from_secs(5));
            }
        }
    }

    /// Flush and stop the writer thread.
    pub fn shutdown(&self) {
        let sender = self
            .inner
            .sender
            .lock()
            .expect("lock poisoned: tool metrics sender")
            .take();
        if let Some(tx) = sender {
            let _ = tx.send(LedgerMsg::Shutdown);
        }
        if let Some(handle) = self
            .inner
            .thread
            .lock()
            .expect("lock poisoned: tool metrics thread")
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-tool-metrics-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("tool_metrics.db")
    }

    #[test]
    fn open_creates_schema_and_round_trips_a_record() {
        let path = temp_db("roundtrip");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        let mut record = ToolCallRecord::failure(
            1_700_000_000_000,
            "s1",
            "file_edit",
            "builtin",
            FailureCategory::NotFound,
            Some("content_not_found".to_string()),
            12,
        );
        record.agent_id = Some("a1".to_string());
        record.agent_role = Some("root".to_string());
        record.exit_code = Some(1);
        record.project_path = Some("/tmp/proj".to_string());
        ledger.record(record.clone());
        ledger.drop_flush();

        let conn = open_tool_metrics_db(&path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM tool_calls", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let (outcome, category, code, exit): (String, Option<String>, Option<String>, Option<i32>) =
            conn.query_row(
                "SELECT outcome, category, error_code, exit_code FROM tool_calls",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(outcome, "failed");
        assert_eq!(category.as_deref(), Some("not_found"));
        assert_eq!(code.as_deref(), Some("content_not_found"));
        assert_eq!(exit, Some(1));
    }

    #[test]
    fn record_after_shutdown_falls_back_to_sync_write() {
        let path = temp_db("fallback");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.shutdown();
        ledger.record(ToolCallRecord::success(1, "s1", "grep", "builtin", 3, 100));
        let conn = open_tool_metrics_db(&path).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM tool_calls", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn migrate_v1_to_v2_adds_command_head_idempotently() {
        let path = temp_db("migrate-v2");
        // 构造 v1 库：手动建表（无 command_head）+ user_version=1
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE tool_calls (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    occurred_at_ms INTEGER NOT NULL,
                    session_id TEXT NOT NULL,
                    agent_id TEXT, agent_role TEXT,
                    tool_name TEXT NOT NULL, tool_source TEXT NOT NULL,
                    outcome TEXT NOT NULL, category TEXT, error_code TEXT,
                    duration_ms INTEGER NOT NULL, output_bytes INTEGER NOT NULL,
                    exit_code INTEGER, project_path TEXT
                );
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        // 第一次迁移
        let conn = open_tool_metrics_db(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 2);
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(tool_calls)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(cols.iter().any(|c| c == "command_head"));
        drop(conn);
        // 第二次打开（幂等，不报错）
        let conn2 = open_tool_metrics_db(&path).unwrap();
        let version2: i64 = conn2
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version2, 2);
    }

    /// Regression (I1): two processes/threads opening the same v1 database
    /// concurrently must both succeed. The column-existence check therefore has
    /// to happen *inside* the `BEGIN IMMEDIATE` transaction, otherwise the
    /// second opener races and dies with `duplicate column name`.
    #[test]
    fn concurrent_open_of_v1_database_migrates_without_error() {
        for attempt in 0..24 {
            let path = temp_db(&format!("migrate-race-{attempt}"));
            {
                let conn = rusqlite::Connection::open(&path).unwrap();
                conn.execute_batch(
                    "CREATE TABLE tool_calls (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        occurred_at_ms INTEGER NOT NULL,
                        session_id TEXT NOT NULL,
                        agent_id TEXT, agent_role TEXT,
                        tool_name TEXT NOT NULL, tool_source TEXT NOT NULL,
                        outcome TEXT NOT NULL, category TEXT, error_code TEXT,
                        duration_ms INTEGER NOT NULL, output_bytes INTEGER NOT NULL,
                        exit_code INTEGER, project_path TEXT
                    );
                    PRAGMA user_version = 1;",
                )
                .unwrap();
            }
            let barrier = Arc::new(std::sync::Barrier::new(4));
            let results: Vec<_> = (0..4)
                .map(|_| {
                    let path = path.clone();
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        open_tool_metrics_db(&path)
                    })
                })
                .collect();
            for result in results {
                let conn = result
                    .join()
                    .expect("opener thread must not panic")
                    .expect("concurrent open of a v1 database must succeed");
                let cols: Vec<String> = conn
                    .prepare("PRAGMA table_info(tool_calls)")
                    .unwrap()
                    .query_map([], |r| r.get::<_, String>(1))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert!(cols.iter().any(|c| c == "command_head"));
            }
            let conn = open_tool_metrics_db(&path).unwrap();
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, 2);
        }
    }

    /// Regression (N1): opening an *already migrated* (v2) database must not
    /// take a write lock. A reader (CLI query, daemon `query_summary`) used to
    /// run `ensure_wal_journal` + `BEGIN IMMEDIATE` on every open, which
    /// contradicted the promise that readers never block the background writer
    /// (and vice versa): while an external connection held a write transaction,
    /// the open sat in the 5s `busy_timeout` and then failed with
    /// `SQLITE_BUSY`. The `user_version >= SCHEMA_VERSION` fast path returns
    /// after a plain read instead.
    #[test]
    fn open_of_migrated_v2_database_does_not_take_a_write_lock() {
        let path = temp_db("v2-fast-path");
        // Seed: reach v2 through the normal (migrating) path.
        {
            let conn = open_tool_metrics_db(&path).unwrap();
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, 2);
        }

        // Hold a RESERVED (write) lock on the file for the whole open below.
        // WAL lets readers proceed through it; anything that needs the write
        // lock — `BEGIN IMMEDIATE`, or a journal-mode switch — cannot.
        let holder = rusqlite::Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let started = std::time::Instant::now();
        let opened = open_tool_metrics_db(&path);
        let elapsed = started.elapsed();
        holder.execute_batch("ROLLBACK;").unwrap();
        drop(holder);

        let conn = opened
            .expect("opening an already-migrated database must not wait on an external write lock");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 2);
        // A lock-taking open would burn the 5s `BUSY_TIMEOUT_MS` before erroring;
        // the lock-free path has to return well inside that window.
        assert!(
            elapsed < Duration::from_secs(2),
            "open of an already-migrated database took {elapsed:?}, expected a lock-free fast path"
        );

        // The fast path must not have downgraded the journal mode either.
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "journal_mode was {mode}");
    }

    #[test]
    fn record_round_trips_command_head() {
        let path = temp_db("cmd-head");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        let record = ToolCallRecord::success(1, "s1", "run_shell_command", "builtin", 5, 10)
            .with_command_head(Some("cargo".to_string()));
        ledger.record(record);
        ledger.drop_flush();
        let conn = open_tool_metrics_db(&path).unwrap();
        let head: Option<String> = conn
            .query_row("SELECT command_head FROM tool_calls", [], |r| r.get(0))
            .unwrap();
        assert_eq!(head.as_deref(), Some("cargo"));
    }

    #[test]
    fn constructors_set_outcome_and_category() {
        let ok = ToolCallRecord::success(1, "s", "t", "builtin", 1, 10);
        assert_eq!(ok.outcome, ToolCallOutcome::Success);
        assert!(ok.category.is_none());
        let denied = ToolCallRecord::denied(
            1,
            "s",
            "t",
            "builtin",
            FailureCategory::PermissionDenied,
            "policy",
            0,
        );
        assert_eq!(denied.outcome, ToolCallOutcome::Denied);
        assert_eq!(denied.category, Some(FailureCategory::PermissionDenied));
        assert_eq!(denied.error_code.as_deref(), Some("policy"));
    }
}
