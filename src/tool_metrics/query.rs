//! Shared query/aggregation layer for tool-call metrics (CLI, daemon API, Web).

use chrono::TimeZone;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Closed classification of why a tool call did not succeed.
///
/// Deliberately small and stable so it can be charted over time. The raw
/// `ToolError.code` is kept alongside for drill-down; this enum is what
/// dashboards aggregate on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    /// Missing or malformed tool arguments.
    InvalidInput,
    /// A file, path or resource the tool was asked to act on does not exist.
    NotFound,
    /// Requested edit did not match the current file content.
    ContentMismatch,
    /// Permission policy, guardian or a PreToolUse hook refused the call.
    PermissionDenied,
    /// Sandbox killed the command or sandbox infrastructure failed.
    Sandbox,
    /// Command completed with a non-zero exit code.
    NonZeroExit,
    /// Command or tool exceeded its time budget.
    Timeout,
    /// Local filesystem / network I/O failure.
    IoError,
    /// Remote MCP server or external service failed.
    ExternalError,
    /// Tool does not exist or is not available in this context.
    ToolUnavailable,
    /// Everything else (including tools that have not adopted codes yet).
    Internal,
}

impl FailureCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::NotFound => "not_found",
            Self::ContentMismatch => "content_mismatch",
            Self::PermissionDenied => "permission_denied",
            Self::Sandbox => "sandbox",
            Self::NonZeroExit => "non_zero_exit",
            Self::Timeout => "timeout",
            Self::IoError => "io_error",
            Self::ExternalError => "external_error",
            Self::ToolUnavailable => "tool_unavailable",
            Self::Internal => "internal",
        }
    }

    /// Parse the persisted wire form; unknown values map to [`Self::Internal`].
    pub fn parse(value: &str) -> Self {
        match value {
            "invalid_input" => Self::InvalidInput,
            "not_found" => Self::NotFound,
            "content_mismatch" => Self::ContentMismatch,
            "permission_denied" => Self::PermissionDenied,
            "sandbox" => Self::Sandbox,
            "non_zero_exit" => Self::NonZeroExit,
            "timeout" => Self::Timeout,
            "io_error" => Self::IoError,
            "external_error" => Self::ExternalError,
            "tool_unavailable" => Self::ToolUnavailable,
            _ => Self::Internal,
        }
    }

    /// Map a raw `ToolError.code` (as emitted by tools today) to a category.
    ///
    /// Codes not listed here fall back to [`Self::Internal`] so new codes are
    /// still recorded (with their raw code) rather than dropped.
    pub fn from_error_code(code: Option<&str>) -> Self {
        let Some(code) = code else {
            return Self::Internal;
        };
        match code {
            "missing_parameter"
            | "invalid_parameter"
            | "invalid_pattern"
            | "invalid_patch"
            | "invalid_operation"
            | "invalid_input"
            | "missing_content"
            | "missing_to"
            | "missing_operation"
            | "missing_request_id"
            | "missing_agent_context" => Self::InvalidInput,

            "file_not_found" | "path_not_found" | "not_found" | "tool_not_found"
            | "session_not_found" => Self::NotFound,

            "content_not_found" | "context_not_found" | "content_mismatch" | "no_match"
            | "file_exists" => Self::ContentMismatch,

            "permission_denied"
            | "policy_error"
            | "guardian_blocked"
            | "hook_blocked"
            | "tool_not_allowed"
            | "approval_unavailable"
            | "specialist_identity_rejected"
            | "interactive_required"
            | "root_cause_pending" => Self::PermissionDenied,

            "sandbox_killed" | "sandbox_error" | "sandbox_unavailable" | "sandbox_infra" => {
                Self::Sandbox
            }

            "non_zero_exit" | "nonzero_exit" | "git_command_failed" => Self::NonZeroExit,

            "timeout" | "command_timeout" => Self::Timeout,

            "read_error" | "write_error" | "io_error" | "execution_error" => Self::IoError,

            "mcp_error" | "mcp_tool_error" | "mcp_timeout" | "mcp_unavailable"
            | "upstream_error" | "rate_limited" => Self::ExternalError,

            "tool_unavailable" | "disabled" | "unsupported" => Self::ToolUnavailable,

            _ => Self::Internal,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ToolMetricsError {
    #[error("invalid time filter: {0}")]
    InvalidTime(String),
    #[error("invalid outcome value: {0}")]
    InvalidOutcome(String),
    #[error("tool metrics database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Let the read path reuse the migrating opener in the ledger module.
impl From<crate::tool_metrics::ledger::LedgerError> for ToolMetricsError {
    fn from(error: crate::tool_metrics::ledger::LedgerError) -> Self {
        match error {
            crate::tool_metrics::ledger::LedgerError::Database(error) => Self::Database(error),
            crate::tool_metrics::ledger::LedgerError::Io(error) => Self::Io(error),
        }
    }
}

/// Shared filter across all surfaces. `since`/`until` are inclusive epoch ms.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCallFilter {
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub session_id: Option<String>,
    pub tool_name: Option<String>,
    pub tool_source: Option<String>,
    /// Restrict to non-success rows (`failed` / `denied`) when `Some(true)`.
    pub failures_only: Option<bool>,
}

/// Per-tool aggregate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallGroup {
    pub tool_name: String,
    pub tool_source: String,
    pub calls: u64,
    pub successes: u64,
    pub failures: u64,
    pub denials: u64,
    /// Commands that ran and exited non-zero. Recorded as tool invocations
    /// that worked as designed, so they are excluded from `success_rate`.
    pub command_failures: u64,
    /// `successes / calls`; `None` when `calls == 0`.
    pub success_rate: Option<f64>,
    /// Mean latency in ms over all calls.
    pub avg_duration_ms: f64,
    pub p50_duration_ms: u64,
    pub p95_duration_ms: u64,
    pub max_duration_ms: u64,
    /// Total output bytes produced by successful calls.
    pub output_bytes: u64,
    /// Most frequent sanitized command heads `(head, count)`, capped at
    /// [`COMMAND_HEAD_TOP_N`]. Rows recorded before the `command_head` column
    /// existed count as `<unknown>`.
    pub command_heads: Vec<(String, u64)>,
}

/// How many command heads are kept per tool in [`ToolCallGroup`].
pub const COMMAND_HEAD_TOP_N: usize = 5;

/// Output size above which a successful call counts as oversized (1 MiB).
pub const OVERSIZED_OUTPUT_THRESHOLD_BYTES: u64 = 1_048_576;

/// One timed-out call, for the slowest-first list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeoutEntry {
    pub tool_name: String,
    pub duration_ms: u64,
}

/// Timed-out calls (`category == "timeout"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeoutStats {
    pub count: u64,
    /// Slowest timeouts first, capped at the query's `top_n`.
    pub top: Vec<TimeoutEntry>,
}

/// Calls whose output exceeded [`OVERSIZED_OUTPUT_THRESHOLD_BYTES`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OversizedStats {
    pub count: u64,
    /// `(tool_name, count)`, most frequent first.
    pub by_tool: Vec<(String, u64)>,
}

/// One bucket of the failure-reason breakdown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailureBucket {
    pub category: FailureCategory,
    /// Raw `ToolError.code` / denial reason; `None` when the tool set none.
    pub error_code: Option<String>,
    pub tool_name: Option<String>,
    pub count: u64,
}

/// Overall totals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallTotals {
    pub calls: u64,
    pub successes: u64,
    pub failures: u64,
    pub denials: u64,
    /// Commands that ran and exited non-zero. Excluded from `success_rate`.
    pub command_failures: u64,
    pub success_rate: Option<f64>,
    pub avg_duration_ms: f64,
    pub p50_duration_ms: u64,
    pub p95_duration_ms: u64,
    pub max_duration_ms: u64,
    pub output_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolMetricsSummary {
    pub totals: ToolCallTotals,
    /// One row per `(tool_name, tool_source)`, most-called first.
    pub tools: Vec<ToolCallGroup>,
    /// Failure and denial reasons, most frequent first, at most `top_n`.
    pub failure_reasons: Vec<FailureBucket>,
    pub timeouts: TimeoutStats,
    pub oversized_outputs: OversizedStats,
}

/// Parse `since`/`until` input. Accepts RFC3339 or `YYYY-MM-DD` (UTC).
pub fn parse_time_bound(value: &str, is_until: bool) -> Result<i64, ToolMetricsError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ToolMetricsError::InvalidTime("empty time value".into()));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(value) {
        return Ok(dt.with_timezone(&chrono::Utc).timestamp_millis());
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let dt = if is_until {
            date.and_hms_milli_opt(23, 59, 59, 999)
        } else {
            date.and_hms_milli_opt(0, 0, 0, 0)
        }
        .ok_or_else(|| ToolMetricsError::InvalidTime(value.to_string()))?;
        let dt = chrono::Utc.from_utc_datetime(&dt);
        return Ok(dt.timestamp_millis());
    }
    Err(ToolMetricsError::InvalidTime(value.to_string()))
}

/// Build time bounds from optional CLI/API strings.
pub fn parse_time_filter(
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<i64>, Option<i64>), ToolMetricsError> {
    let since = since.map(|v| parse_time_bound(v, false)).transpose()?;
    let until = until.map(|v| parse_time_bound(v, true)).transpose()?;
    if let (Some(s), Some(u)) = (since, until) {
        if u < s {
            return Err(ToolMetricsError::InvalidTime(
                "until is earlier than since".into(),
            ));
        }
    }
    Ok((since, until))
}

fn build_where(filter: &ToolCallFilter) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    let mut clauses = Vec::new();
    let mut params: Vec<Value> = Vec::new();
    if let Some(since) = filter.since {
        clauses.push("occurred_at_ms >= ?".to_string());
        params.push(Value::Integer(since));
    }
    if let Some(until) = filter.until {
        clauses.push("occurred_at_ms <= ?".to_string());
        params.push(Value::Integer(until));
    }
    if let Some(session) = filter.session_id.as_ref().filter(|v| !v.trim().is_empty()) {
        clauses.push("session_id = ?".to_string());
        params.push(Value::Text(session.clone()));
    }
    if let Some(tool) = filter.tool_name.as_ref().filter(|v| !v.trim().is_empty()) {
        clauses.push("tool_name = ?".to_string());
        params.push(Value::Text(tool.clone()));
    }
    if let Some(source) = filter.tool_source.as_ref().filter(|v| !v.trim().is_empty()) {
        clauses.push("tool_source = ?".to_string());
        params.push(Value::Text(source.clone()));
    }
    if filter.failures_only == Some(true) {
        clauses.push("outcome != 'success'".to_string());
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    (where_sql, params)
}

/// Nearest-rank percentile over an ordered list of durations.
fn percentile(sorted: &[i64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx].max(0) as u64
}

struct LatencyAcc {
    values: Vec<i64>,
    sum: i64,
}

/// Running per-group counters plus the latency distribution.
struct GroupAcc {
    calls: u64,
    successes: u64,
    failures: u64,
    denials: u64,
    command_failures: u64,
    latency: LatencyAcc,
    output_bytes: u64,
}

impl GroupAcc {
    fn new() -> Self {
        Self {
            calls: 0,
            successes: 0,
            failures: 0,
            denials: 0,
            command_failures: 0,
            latency: LatencyAcc::new(),
            output_bytes: 0,
        }
    }
}

impl LatencyAcc {
    fn new() -> Self {
        Self {
            values: Vec::new(),
            sum: 0,
        }
    }
    fn push(&mut self, v: i64) {
        self.values.push(v);
        self.sum += v;
    }
    fn avg(&self) -> f64 {
        if self.values.is_empty() {
            0.0
        } else {
            self.sum as f64 / self.values.len() as f64
        }
    }
    fn p(&self, pct: f64) -> u64 {
        let mut sorted = self.values.clone();
        sorted.sort_unstable();
        percentile(&sorted, pct)
    }
    fn max(&self) -> u64 {
        self.values.iter().copied().max().unwrap_or(0).max(0) as u64
    }
}

/// Tool-invocation reliability: `non_zero_exit` means the tool ran the
/// command as asked and the command exited non-zero, so it is reported as a
/// command result (`command_failures`) rather than a tool-call failure.
fn tool_success_rate(successes: u64, calls: u64, command_failures: u64) -> Option<f64> {
    let tool_calls = calls.saturating_sub(command_failures);
    (tool_calls > 0).then(|| successes as f64 / tool_calls as f64)
}

/// Run the aggregation against the SQLite database at `path`.
///
/// A missing database file is treated as an empty ledger. An existing file is
/// opened through [`open_tool_metrics_db`], which runs idempotent migrations —
/// the read path must not assume the file is already at the current schema
/// version (`wgenty-code tool-metrics` never initializes the write-side
/// ledger, so an untouched v1 database is exactly what it sees).
///
/// [`open_tool_metrics_db`]: crate::tool_metrics::ledger::open_tool_metrics_db
pub fn query_summary(
    path: &Path,
    filter: &ToolCallFilter,
    top_n: usize,
) -> Result<ToolMetricsSummary, ToolMetricsError> {
    if !path.exists() {
        return Ok(ToolMetricsSummary {
            totals: ToolCallTotals {
                calls: 0,
                successes: 0,
                failures: 0,
                denials: 0,
                command_failures: 0,
                success_rate: None,
                avg_duration_ms: 0.0,
                p50_duration_ms: 0,
                p95_duration_ms: 0,
                max_duration_ms: 0,
                output_bytes: 0,
            },
            tools: Vec::new(),
            failure_reasons: Vec::new(),
            timeouts: TimeoutStats {
                count: 0,
                top: Vec::new(),
            },
            oversized_outputs: OversizedStats {
                count: 0,
                by_tool: Vec::new(),
            },
        });
    }
    let conn = crate::tool_metrics::ledger::open_tool_metrics_db(path)?;
    query_summary_conn(&conn, filter, top_n)
}

pub fn query_summary_conn(
    conn: &rusqlite::Connection,
    filter: &ToolCallFilter,
    top_n: usize,
) -> Result<ToolMetricsSummary, ToolMetricsError> {
    let (where_sql, params) = build_where(filter);

    // Load every matching row's (tool, source, outcome, category, duration,
    // bytes, command_head) once and aggregate in Rust: percentile ranks need
    // the full distribution and the ledger is small enough (metadata rows
    // only) for this to be cheap.
    let sql = format!(
        "SELECT tool_name, tool_source, outcome, category, duration_ms, output_bytes, command_head
         FROM tool_calls{}
         ORDER BY occurred_at_ms ASC, id ASC",
        where_sql
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
        let tool: String = row.get(0)?;
        let source: String = row.get(1)?;
        let outcome: String = row.get(2)?;
        let category: Option<String> = row.get(3)?;
        let duration: i64 = row.get(4)?;
        let bytes: i64 = row.get(5)?;
        let command_head: Option<String> = row.get(6)?;
        Ok((
            tool,
            source,
            outcome,
            category,
            duration,
            bytes,
            command_head,
        ))
    })?;

    use std::collections::HashMap;
    let mut groups: HashMap<(String, String), GroupAcc> = HashMap::new();
    let mut totals = GroupAcc::new();
    // Command-head counts per (tool, source) group. Rows recorded before the
    // column existed have NULL and are bucketed as `<unknown>` so historical
    // data stays visible instead of disappearing.
    let mut command_heads: HashMap<(String, String), HashMap<String, u64>> = HashMap::new();
    let mut timeout_rows: Vec<(String, u64)> = Vec::new();
    let mut oversized_count: u64 = 0;
    let mut oversized_by_tool: HashMap<String, u64> = HashMap::new();

    for row in rows {
        let (tool, source, outcome, category, duration, bytes, command_head) = row?;
        let duration = duration.max(0);
        let bytes = bytes.max(0) as u64;
        let head = command_head.unwrap_or_else(|| "<unknown>".to_string());
        let entry = groups
            .entry((tool.clone(), source.clone()))
            .or_insert_with(GroupAcc::new);
        *command_heads
            .entry((tool.clone(), source.clone()))
            .or_default()
            .entry(head)
            .or_insert(0) += 1;
        entry.calls += 1;
        totals.calls += 1;
        match outcome.as_str() {
            "success" => {
                entry.successes += 1;
                totals.successes += 1;
                entry.output_bytes += bytes;
                totals.output_bytes += bytes;
                if bytes > OVERSIZED_OUTPUT_THRESHOLD_BYTES {
                    oversized_count += 1;
                    *oversized_by_tool.entry(tool.clone()).or_insert(0) += 1;
                }
            }
            "failed" => {
                entry.failures += 1;
                totals.failures += 1;
                if category.as_deref() == Some(FailureCategory::NonZeroExit.as_str()) {
                    entry.command_failures += 1;
                    totals.command_failures += 1;
                }
            }
            "denied" => {
                entry.denials += 1;
                totals.denials += 1;
            }
            other => return Err(ToolMetricsError::InvalidOutcome(other.to_string())),
        }
        if category.as_deref() == Some(FailureCategory::Timeout.as_str()) {
            timeout_rows.push((tool.clone(), duration as u64));
        }
        entry.latency.push(duration);
        totals.latency.push(duration);
    }

    let mut tools: Vec<ToolCallGroup> = groups
        .into_iter()
        .map(|((tool_name, tool_source), acc)| {
            let mut heads: Vec<(String, u64)> = command_heads
                .remove(&(tool_name.clone(), tool_source.clone()))
                .unwrap_or_default()
                .into_iter()
                .collect();
            heads.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            heads.truncate(COMMAND_HEAD_TOP_N);
            ToolCallGroup {
                tool_name,
                tool_source,
                calls: acc.calls,
                successes: acc.successes,
                failures: acc.failures,
                denials: acc.denials,
                command_failures: acc.command_failures,
                success_rate: tool_success_rate(acc.successes, acc.calls, acc.command_failures),
                avg_duration_ms: acc.latency.avg(),
                p50_duration_ms: acc.latency.p(50.0),
                p95_duration_ms: acc.latency.p(95.0),
                max_duration_ms: acc.latency.max(),
                output_bytes: acc.output_bytes,
                command_heads: heads,
            }
        })
        .collect();
    tools.sort_by(|a, b| {
        b.calls
            .cmp(&a.calls)
            .then_with(|| a.tool_name.cmp(&b.tool_name))
    });

    let failure_reasons = query_failure_reasons_conn(conn, filter, top_n)?;

    // Slowest timeouts first; ties keep the chronological order established by
    // the `ORDER BY occurred_at_ms, id` above (stable sort).
    timeout_rows.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let timeouts = TimeoutStats {
        count: timeout_rows.len() as u64,
        top: timeout_rows
            .into_iter()
            .take(top_n.max(1))
            .map(|(tool_name, duration_ms)| TimeoutEntry {
                tool_name,
                duration_ms,
            })
            .collect(),
    };

    let mut oversized_by_tool: Vec<(String, u64)> = oversized_by_tool.into_iter().collect();
    oversized_by_tool.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let oversized_outputs = OversizedStats {
        count: oversized_count,
        by_tool: oversized_by_tool,
    };

    Ok(ToolMetricsSummary {
        totals: ToolCallTotals {
            calls: totals.calls,
            successes: totals.successes,
            failures: totals.failures,
            denials: totals.denials,
            command_failures: totals.command_failures,
            success_rate: tool_success_rate(
                totals.successes,
                totals.calls,
                totals.command_failures,
            ),
            avg_duration_ms: totals.latency.avg(),
            p50_duration_ms: totals.latency.p(50.0),
            p95_duration_ms: totals.latency.p(95.0),
            max_duration_ms: totals.latency.max(),
            output_bytes: totals.output_bytes,
        },
        tools,
        failure_reasons,
        timeouts,
        oversized_outputs,
    })
}

/// Top-N non-success reasons grouped by `(category, error_code, tool_name)`.
pub fn query_failure_reasons_conn(
    conn: &rusqlite::Connection,
    filter: &ToolCallFilter,
    top_n: usize,
) -> Result<Vec<FailureBucket>, ToolMetricsError> {
    // Reuse the filter but force failures-only for this breakdown.
    let mut f = filter.clone();
    f.failures_only = Some(true);
    let (where_sql, mut params) = build_where(&f);
    let sql = format!(
        "SELECT category, error_code, tool_name, count(*) AS n
         FROM tool_calls{}
         GROUP BY category, error_code, tool_name
         ORDER BY n DESC, category ASC, error_code ASC
         LIMIT ?",
        where_sql
    );
    let mut stmt = conn.prepare(&sql)?;
    let limit = top_n.max(1) as i64;
    params.push(rusqlite::types::Value::Integer(limit));
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
        let category: Option<String> = row.get(0)?;
        let code: Option<String> = row.get(1)?;
        let tool: String = row.get(2)?;
        let n: i64 = row.get(3)?;
        Ok((category, code, tool, n))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (category, code, tool, n) = row?;
        out.push(FailureBucket {
            category: category
                .map(|c| FailureCategory::parse(&c))
                .unwrap_or(FailureCategory::Internal),
            error_code: code,
            tool_name: Some(tool),
            count: n.max(0) as u64,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_metrics::ledger::{ToolCallOutcome, ToolCallRecord, ToolMetricsLedger};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-tool-metrics-query-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("tool_metrics.db")
    }

    fn ok(tool: &str, ms: u64, bytes: u64, ts: i64) -> ToolCallRecord {
        let mut r = ToolCallRecord::success(ts, "s1", tool, "builtin", ms, bytes);
        r.exit_code = Some(0);
        r
    }

    fn fail(tool: &str, code: &str, ms: u64, ts: i64) -> ToolCallRecord {
        ToolCallRecord::failure(
            ts,
            "s1",
            tool,
            "builtin",
            FailureCategory::from_error_code(Some(code)),
            Some(code.to_string()),
            ms,
        )
    }

    #[test]
    fn empty_ledger_returns_zero_summary() {
        let path = temp_db("empty");
        let s = query_summary(&path, &ToolCallFilter::default(), 10).unwrap();
        assert_eq!(s.totals.calls, 0);
        assert_eq!(s.totals.success_rate, None);
        assert!(s.tools.is_empty());
        assert!(s.failure_reasons.is_empty());
        assert_eq!(s.timeouts.count, 0);
        assert!(s.timeouts.top.is_empty());
        assert_eq!(s.oversized_outputs.count, 0);
        assert!(s.oversized_outputs.by_tool.is_empty());
    }

    #[test]
    fn summary_includes_timeouts_oversized_and_command_heads() {
        let path = temp_db("summary-v2");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        // 2 个 timeout 失败（不同耗时）
        ledger.record(
            fail("run_shell_command", "timeout", 120_000, 2000)
                .with_command_head(Some("cargo".into())),
        );
        ledger.record(
            fail("start_shell_session", "command_timeout", 60_000, 2001)
                .with_command_head(Some("npm".into())),
        );
        // 1 个超大输出成功（>1MB）
        ledger.record(
            ok("run_shell_command", 300, 2 * 1024 * 1024, 2002)
                .with_command_head(Some("cargo".into())),
        );
        // 1 个旧记录：command_head NULL
        ledger.record(ok("grep", 10, 100, 2003));
        ledger.drop_flush();

        let s = query_summary(&path, &ToolCallFilter::default(), 10).unwrap();
        assert_eq!(s.timeouts.count, 2);
        assert_eq!(s.timeouts.top.len(), 2);
        assert_eq!(s.timeouts.top[0].tool_name, "run_shell_command");
        assert_eq!(s.timeouts.top[0].duration_ms, 120_000);
        assert_eq!(s.oversized_outputs.count, 1);
        assert_eq!(
            s.oversized_outputs.by_tool,
            vec![("run_shell_command".to_string(), 1)]
        );
        let shell = s
            .tools
            .iter()
            .find(|g| g.tool_name == "run_shell_command")
            .unwrap();
        assert_eq!(shell.command_heads, vec![("cargo".to_string(), 2)]);
        let grep = s.tools.iter().find(|g| g.tool_name == "grep").unwrap();
        assert_eq!(grep.command_heads, vec![("<unknown>".to_string(), 1)]);
    }

    #[test]
    fn command_heads_capped_at_top_5_and_timeout_top_capped_by_top_n() {
        let path = temp_db("caps");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        // 7 distinct command heads on one tool → top-5 only (count desc, name asc)
        // counts: g=7, f=6, e=5, d=4, c=3, b=2, a=1
        for (i, head) in ["g", "f", "e", "d", "c", "b", "a"].iter().enumerate() {
            for _ in 0..=(6 - i) {
                ledger.record(
                    ok("run_shell_command", 10, 10, 3000 + i as i64)
                        .with_command_head(Some((*head).to_string())),
                );
            }
        }
        // 3 timeouts with different durations on another tool (so they do not
        // add an `<unknown>` bucket to the run_shell_command group).
        ledger.record(fail("background", "timeout", 5_000, 3100));
        ledger.record(fail("background", "timeout", 90_000, 3101));
        ledger.record(fail("background", "timeout", 30_000, 3102));
        ledger.drop_flush();

        let s = query_summary(&path, &ToolCallFilter::default(), 2).unwrap();
        let shell = s
            .tools
            .iter()
            .find(|g| g.tool_name == "run_shell_command")
            .unwrap();
        assert_eq!(shell.command_heads.len(), 5);
        assert_eq!(
            shell
                .command_heads
                .iter()
                .map(|(h, _)| h.as_str())
                .collect::<Vec<_>>(),
            vec!["g", "f", "e", "d", "c"]
        );
        assert_eq!(s.timeouts.count, 3);
        assert_eq!(s.timeouts.top.len(), 2);
        assert_eq!(s.timeouts.top[0].duration_ms, 90_000);
        assert_eq!(s.timeouts.top[1].duration_ms, 30_000);
        // Rows with no recorded head still surface as `<unknown>`.
        let bg = s
            .tools
            .iter()
            .find(|g| g.tool_name == "background")
            .unwrap();
        assert_eq!(bg.command_heads, vec![("<unknown>".to_string(), 3)]);
    }

    /// Regression (C2): a pre-existing v1 database (no `command_head` column)
    /// must still be queryable through the read path alone — `wgenty-code
    /// tool-metrics` skips ledger initialization, so `query_summary` is the
    /// only code that touches the file. Legacy rows surface as `<unknown>`.
    #[test]
    fn query_summary_reads_a_v1_database_by_migrating_in_place() {
        let path = temp_db("v1-read-path");
        // Build a v1 ledger by hand: schema v1 has no `command_head`.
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
                INSERT INTO tool_calls (
                    occurred_at_ms, session_id, tool_name, tool_source, outcome,
                    duration_ms, output_bytes
                ) VALUES (1000, 's1', 'run_shell_command', 'builtin', 'success', 120, 64);
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }

        let s = query_summary(&path, &ToolCallFilter::default(), 10)
            .expect("v1 database must stay queryable");
        assert_eq!(s.totals.calls, 1);
        assert_eq!(s.totals.successes, 1);
        let shell = s
            .tools
            .iter()
            .find(|g| g.tool_name == "run_shell_command")
            .expect("legacy row is aggregated");
        assert_eq!(
            shell.command_heads,
            vec![("<unknown>".to_string(), 1)],
            "rows recorded before the column existed bucket as <unknown>"
        );

        // The read path migrated the file in place, so re-reading is stable.
        let s2 = query_summary(&path, &ToolCallFilter::default(), 10).unwrap();
        assert_eq!(s2.totals.calls, 1);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 2);
    }

    #[test]
    fn oversized_threshold_is_strictly_greater_than_one_mebibyte() {
        let path = temp_db("oversized-boundary");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(ok("a", 1, 1_048_576, 4000)); // exactly 1MB → not oversized
        ledger.record(ok("b", 1, 1_048_577, 4001)); // one byte over → oversized
        ledger.drop_flush();

        let s = query_summary(&path, &ToolCallFilter::default(), 10).unwrap();
        assert_eq!(s.oversized_outputs.count, 1);
        assert_eq!(s.oversized_outputs.by_tool, vec![("b".to_string(), 1)]);
    }

    #[test]
    fn aggregates_per_tool_latency_percentiles_and_failure_reasons() {
        let path = temp_db("agg");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        // grep: 8 successes (10..80ms) + 2 failures
        for i in 1..=8u64 {
            ledger.record(ok("grep", i * 10, 100, 1000 + i as i64));
        }
        ledger.record(fail("grep", "invalid_pattern", 5, 1100));
        ledger.record(fail("grep", "invalid_pattern", 6, 1101));
        // file_edit: 1 success, 3 failures (content_not_found x2, read_error x1)
        ledger.record(ok("file_edit", 20, 50, 1200));
        ledger.record(fail("file_edit", "content_not_found", 15, 1201));
        ledger.record(fail("file_edit", "content_not_found", 15, 1202));
        ledger.record(fail("file_edit", "read_error", 15, 1203));
        // run_shell_command: denied by guardian
        ledger.record(ToolCallRecord::denied(
            1300,
            "s1",
            "run_shell_command",
            "builtin",
            FailureCategory::PermissionDenied,
            "guardian_blocked",
            0,
        ));
        ledger.drop_flush();

        let s = query_summary(&path, &ToolCallFilter::default(), 10).unwrap();
        assert_eq!(s.totals.calls, 15);
        assert_eq!(s.totals.successes, 9);
        assert_eq!(s.totals.failures, 5);
        assert_eq!(s.totals.denials, 1);
        assert!((s.totals.success_rate.unwrap() - 9.0 / 15.0).abs() < 1e-9);

        let grep = s.tools.iter().find(|t| t.tool_name == "grep").unwrap();
        assert_eq!(grep.calls, 10);
        assert_eq!(grep.successes, 8);
        // Durations sorted: 5, 6, 10, 20, 30, 40, 50, 60, 70, 80 → P50 is
        // the 5th value (30), P95 the 10th (80).
        assert_eq!(grep.p50_duration_ms, 30);
        assert_eq!(grep.p95_duration_ms, 80);
        assert_eq!(grep.output_bytes, 800);

        let edit = s.tools.iter().find(|t| t.tool_name == "file_edit").unwrap();
        assert_eq!(edit.calls, 4);
        assert_eq!(edit.failures, 3);

        // sorted by calls desc
        assert_eq!(s.tools[0].tool_name, "grep");

        // top failure reason overall is content_not_found (3) — tie with invalid_pattern (2)? no: 3 > 2
        assert_eq!(
            s.failure_reasons[0].error_code.as_deref(),
            Some("content_not_found")
        );
        assert_eq!(
            s.failure_reasons[0].category,
            FailureCategory::ContentMismatch
        );
        assert_eq!(s.failure_reasons[0].count, 2);
        let read_err = s
            .failure_reasons
            .iter()
            .find(|b| b.error_code.as_deref() == Some("read_error"))
            .unwrap();
        assert_eq!(read_err.category, FailureCategory::IoError);
        let denied = s
            .failure_reasons
            .iter()
            .find(|b| b.error_code.as_deref() == Some("guardian_blocked"))
            .unwrap();
        assert_eq!(denied.category, FailureCategory::PermissionDenied);
    }

    #[test]
    fn filters_by_tool_session_time_and_failures_only() {
        let path = temp_db("filters");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(ok("grep", 10, 1, 1000));
        let mut r = fail("grep", "invalid_pattern", 2, 2000);
        r.session_id = "s2".to_string();
        ledger.record(r);
        ledger.record(ok("glob", 10, 1, 3000));
        ledger.drop_flush();

        let by_tool = query_summary(
            &path,
            &ToolCallFilter {
                tool_name: Some("grep".into()),
                ..Default::default()
            },
            10,
        )
        .unwrap();
        assert_eq!(by_tool.totals.calls, 2);

        let by_session = query_summary(
            &path,
            &ToolCallFilter {
                session_id: Some("s2".into()),
                ..Default::default()
            },
            10,
        )
        .unwrap();
        assert_eq!(by_session.totals.calls, 1);
        assert_eq!(by_session.totals.failures, 1);

        let window = query_summary(
            &path,
            &ToolCallFilter {
                since: Some(2500),
                ..Default::default()
            },
            10,
        )
        .unwrap();
        assert_eq!(window.totals.calls, 1);
        assert_eq!(window.tools[0].tool_name, "glob");

        let fails = query_summary(
            &path,
            &ToolCallFilter {
                failures_only: Some(true),
                ..Default::default()
            },
            10,
        )
        .unwrap();
        assert_eq!(fails.totals.calls, 1);
        assert_eq!(fails.totals.successes, 0);
    }

    #[test]
    fn top_n_limits_failure_buckets() {
        let path = temp_db("topn");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        for code in ["a", "b", "c", "d"] {
            ledger.record(fail("t", code, 1, 1000));
        }
        ledger.drop_flush();
        let s = query_summary(&path, &ToolCallFilter::default(), 2).unwrap();
        assert_eq!(s.failure_reasons.len(), 2);
    }

    #[test]
    fn non_zero_exit_counts_as_command_failure_not_tool_failure() {
        let path = temp_db("nzx-rate");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(ok("run_shell_command", 10, 100, 1000));
        ledger.record(ok("run_shell_command", 10, 100, 1001));
        // A command that ran and exited 1: recorded as failed/non_zero_exit,
        // but the tool invocation itself worked as designed.
        ledger.record(fail("run_shell_command", "non_zero_exit", 10, 1002));
        // A real tool failure stays in the reliability denominator.
        ledger.record(fail("run_shell_command", "timeout", 10, 1003));
        ledger.drop_flush();

        let s = query_summary(&path, &ToolCallFilter::default(), 10).unwrap();
        assert_eq!(s.totals.calls, 4);
        assert_eq!(s.totals.successes, 2);
        assert_eq!(s.totals.failures, 2);
        assert_eq!(s.totals.command_failures, 1);
        // 2 successes out of 3 tool calls (the non-zero exit is a command
        // result, not a tool-call failure).
        assert!((s.totals.success_rate.unwrap() - 2.0 / 3.0).abs() < 1e-9);

        let shell = s
            .tools
            .iter()
            .find(|g| g.tool_name == "run_shell_command")
            .unwrap();
        assert_eq!(shell.command_failures, 1);
        assert!((shell.success_rate.unwrap() - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn diagnostic_error_codes_map_to_their_real_categories() {
        assert_eq!(
            FailureCategory::from_error_code(Some("context_not_found")),
            FailureCategory::ContentMismatch
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("tool_not_allowed")),
            FailureCategory::PermissionDenied
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("mcp_tool_error")),
            FailureCategory::ExternalError
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("session_not_found")),
            FailureCategory::NotFound
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("git_command_failed")),
            FailureCategory::NonZeroExit
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("execution_error")),
            FailureCategory::IoError
        );
    }

    #[test]
    fn error_code_mapping_and_time_parsing() {
        assert_eq!(
            FailureCategory::from_error_code(Some("content_not_found")),
            FailureCategory::ContentMismatch
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("non_zero_exit")),
            FailureCategory::NonZeroExit
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("timeout")),
            FailureCategory::Timeout
        );
        assert_eq!(
            FailureCategory::from_error_code(Some("weird_new_code")),
            FailureCategory::Internal
        );
        assert_eq!(
            FailureCategory::from_error_code(None),
            FailureCategory::Internal
        );
        for c in [
            FailureCategory::InvalidInput,
            FailureCategory::NotFound,
            FailureCategory::ContentMismatch,
            FailureCategory::PermissionDenied,
            FailureCategory::Sandbox,
            FailureCategory::NonZeroExit,
            FailureCategory::Timeout,
            FailureCategory::IoError,
            FailureCategory::ExternalError,
            FailureCategory::ToolUnavailable,
            FailureCategory::Internal,
        ] {
            assert_eq!(FailureCategory::parse(c.as_str()), c);
        }
        let start = parse_time_bound("2026-12-15", false).unwrap();
        let end = parse_time_bound("2026-12-15", true).unwrap();
        assert_eq!(end - start, 86_400_000 - 1);
        assert!(parse_time_filter(Some("2026-12-16"), Some("2026-12-15")).is_err());
        assert!(matches!(
            parse_time_bound("nope", false),
            Err(ToolMetricsError::InvalidTime(_))
        ));
        assert_eq!(ToolCallOutcome::Success.as_str(), "success");
    }

    #[test]
    fn percentile_nearest_rank_edges() {
        assert_eq!(percentile(&[], 50.0), 0);
        assert_eq!(percentile(&[7], 95.0), 7);
        assert_eq!(percentile(&[1, 2, 3, 4], 50.0), 2);
        assert_eq!(percentile(&[1, 2, 3, 4], 95.0), 4);
    }
}
