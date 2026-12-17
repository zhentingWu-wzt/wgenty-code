//! Tool-call monitoring: per-invocation outcome ledger with failure
//! classification, latency and a shared query layer for CLI / daemon / Web UI.
//!
//! Mirrors [`crate::usage`]: an append-only SQLite ledger
//! (`tool_metrics.db`) with a background writer thread and a process-global
//! handle. Only metadata is recorded — never tool arguments, outputs or
//! credentials — so the ledger is safe to keep across projects.

pub mod ledger;
pub mod query;

pub use ledger::{ToolCallOutcome, ToolCallRecord, ToolMetricsLedger};
pub use query::{
    parse_time_bound, parse_time_filter, query_summary, FailureBucket, FailureCategory,
    OversizedStats, TimeoutEntry, TimeoutStats, ToolCallFilter, ToolCallGroup, ToolMetricsError,
    ToolMetricsSummary,
};

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};

static GLOBAL_LEDGER: OnceLock<RwLock<Option<ToolMetricsLedger>>> = OnceLock::new();

fn global_slot() -> &'static RwLock<Option<ToolMetricsLedger>> {
    GLOBAL_LEDGER.get_or_init(|| RwLock::new(None))
}

/// Default `tool_metrics.db` path, next to `usage.db`
/// (`$WGENTY_HOME/.wgenty-code/tool_metrics.db`).
pub fn default_tool_metrics_db_path() -> PathBuf {
    let home = std::env::var_os("WGENTY_HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".wgenty-code").join("tool_metrics.db")
}

/// Initialize the process-global ledger at the default path. Idempotent.
pub fn init_global_tool_metrics_ledger() -> Option<ToolMetricsLedger> {
    init_global_tool_metrics_ledger_at(default_tool_metrics_db_path())
}

/// Initialize the process-global ledger at an explicit path.
pub fn init_global_tool_metrics_ledger_at(path: impl Into<PathBuf>) -> Option<ToolMetricsLedger> {
    let path = path.into();
    if let Some(existing) = global_tool_metrics_ledger() {
        return Some(existing);
    }
    match ToolMetricsLedger::open(path) {
        Ok(ledger) => {
            *global_slot()
                .write()
                .expect("lock poisoned: global tool metrics ledger") = Some(ledger.clone());
            Some(ledger)
        }
        Err(error) => {
            tracing::warn!(error = %error, "failed to initialize tool metrics ledger; monitoring disabled");
            None
        }
    }
}

/// Active global ledger, if initialized.
pub fn global_tool_metrics_ledger() -> Option<ToolMetricsLedger> {
    global_slot()
        .read()
        .expect("lock poisoned: global tool metrics ledger")
        .clone()
}

/// Replace/clear the global ledger. Intended for tests.
pub fn set_global_tool_metrics_ledger(ledger: Option<ToolMetricsLedger>) {
    *global_slot()
        .write()
        .expect("lock poisoned: global tool metrics ledger") = ledger;
}

/// Path of the active ledger (global handle if initialized, else default).
pub fn active_tool_metrics_db_path() -> PathBuf {
    global_tool_metrics_ledger()
        .map(|ledger| ledger.path().to_path_buf())
        .unwrap_or_else(default_tool_metrics_db_path)
}

/// Record one call through the global ledger if initialized. Never fails.
pub fn record_global(record: ToolCallRecord) {
    if let Some(ledger) = global_tool_metrics_ledger() {
        ledger.record(record);
    }
}

/// Sanitized first token of a shell command for the metrics ledger.
///
/// Only the leading token is kept, and only when every character is in the
/// allowlist `[A-Za-z0-9-_./]`; anything else is recorded as `<other>`. This
/// deliberately never records arguments or environment values, so a compound
/// command such as `echo $SECRET` records just `echo`.
pub fn sanitize_command_head(command: &str) -> String {
    let Some(head) = command.split_whitespace().next() else {
        return "<other>".to_string();
    };
    let allowed = !head.is_empty()
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'));
    if allowed {
        head.to_string()
    } else {
        "<other>".to_string()
    }
}

/// Record a call that was refused before reaching the tool (policy, guardian,
/// hook). `tool_name` may be empty for policy rejections that never named a
/// tool; it is stored as `<unknown>` so it still shows up in the breakdown.
///
/// `project_path` is the working root the denial applied to; callers pass the
/// subagent `workdir` / session root when known so the ledger can attribute
/// denials per project.
pub fn record_denial(
    tool_name: &str,
    session_id: &str,
    agent_id: Option<&str>,
    reason: &str,
    duration_ms: u64,
    project_path: Option<&str>,
) {
    if !is_enabled() {
        return;
    }
    let tool_name = if tool_name.trim().is_empty() {
        "<unknown>"
    } else {
        tool_name
    };
    let category = FailureCategory::from_error_code(Some(reason));
    let record = ToolCallRecord::denied(
        now_ms(),
        session_id,
        tool_name,
        "builtin",
        category,
        reason,
        duration_ms,
    )
    .with_agent(agent_id, None)
    .with_project_path(project_path);
    record_global(record);
}

/// Flush the global ledger if initialized.
pub fn flush_global() {
    if let Some(ledger) = global_tool_metrics_ledger() {
        ledger.flush();
    }
}

/// Whether a global ledger is active (used by callers deciding whether to
/// pay for duration measurement bookkeeping).
pub fn is_enabled() -> bool {
    global_tool_metrics_ledger().is_some()
}

/// Current wall-clock time in epoch milliseconds (ledger timestamp source).
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `Arc` alias so callers can share a ledger without cloning the handle type.
pub type SharedToolMetricsLedger = Arc<ToolMetricsLedger>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_command_head_allowlist() {
        assert_eq!(sanitize_command_head("cargo test"), "cargo");
        assert_eq!(sanitize_command_head("git status"), "git");
        assert_eq!(
            sanitize_command_head("./scripts/deploy.sh --prod"),
            "./scripts/deploy.sh"
        );
        assert_eq!(sanitize_command_head(""), "<other>");
        assert_eq!(sanitize_command_head("   "), "<other>");
        assert_eq!(sanitize_command_head("echo $SECRET"), "echo");
        assert_eq!(sanitize_command_head("$(rm -rf /)"), "<other>"); // 含非法字符
        assert_eq!(sanitize_command_head("python3 -m pytest"), "python3");
    }

    /// Restores the process-global ledger when a test ends, even on panic, so
    /// a failed assertion cannot leak a dangling temp-dir ledger into the
    /// other serial tests.
    struct GlobalLedgerGuard(Option<ToolMetricsLedger>);

    impl Drop for GlobalLedgerGuard {
        fn drop(&mut self) {
            set_global_tool_metrics_ledger(self.0.take());
        }
    }

    /// Serialized: this test swaps the process-global ledger, and
    /// `tools::external_tool_tests::execute_with_context_records_only_the_command_head`
    /// does the same. Without the shared serial key they interleave and each
    /// sees the other's ledger (flaky `QueryReturnedNoRows`).
    #[serial_test::serial]
    #[test]
    fn record_denial_persists_project_path() {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-tool-metrics-denial-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tool_metrics.db");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        let _guard = GlobalLedgerGuard(global_tool_metrics_ledger());
        set_global_tool_metrics_ledger(Some(ledger.clone()));

        record_denial(
            "run_shell_command",
            "s1",
            Some("agent-1"),
            "missing_parameter",
            0,
            Some("/tmp/proj"),
        );
        ledger.flush();
        set_global_tool_metrics_ledger(None);

        let conn = ledger::open_tool_metrics_db(&path).unwrap();
        let (tool, project): (String, Option<String>) = conn
            .query_row("SELECT tool_name, project_path FROM tool_calls", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(tool, "run_shell_command");
        assert_eq!(project.as_deref(), Some("/tmp/proj"));
    }
}
