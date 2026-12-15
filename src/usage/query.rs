//! Shared query/aggregation layer for CLI, daemon API, Web and TUI.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Error type for usage queries.
#[derive(Debug, thiserror::Error)]
pub enum UsageQueryError {
    #[error("invalid time filter: {0}")]
    InvalidTime(String),
    #[error("invalid group-by value: {0}")]
    InvalidGroupBy(String),
    #[error("usage database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Shared filter across all surfaces. `since`/`until` are inclusive epoch ms.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageFilter {
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub session_id: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// Grouping dimension for summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    None,
    Provider,
    Model,
    Session,
}

impl GroupBy {
    pub fn parse(value: &str) -> Result<Self, UsageQueryError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "none" => Ok(Self::None),
            "provider" => Ok(Self::Provider),
            "model" => Ok(Self::Model),
            "session" | "session_id" => Ok(Self::Session),
            other => Err(UsageQueryError::InvalidGroupBy(other.to_string())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Provider => "provider",
            Self::Model => "model",
            Self::Session => "session",
        }
    }
}

/// Aggregate metrics for a set of calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageAggregate {
    pub calls: u64,
    pub input_tokens: u64,
    pub uncached_input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Numeric only when every call in the set has a known cost. `Some(0.0)`
    /// for an empty set.
    pub cost_usd: Option<f64>,
    pub unknown_cost_calls: u64,
}

impl Default for UsageAggregate {
    fn default() -> Self {
        Self {
            calls: 0,
            input_tokens: 0,
            uncached_input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cost_usd: Some(0.0),
            unknown_cost_calls: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageGroup {
    pub key: String,
    pub aggregate: UsageAggregate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub totals: UsageAggregate,
    pub groups: Vec<UsageGroup>,
}

/// Parse `since`/`until` input. Accepts RFC3339 or `YYYY-MM-DD` (UTC). A
/// date-only `until` covers the entire day (`23:59:59.999`).
pub fn parse_time_bound(value: &str, is_until: bool) -> Result<i64, UsageQueryError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(UsageQueryError::InvalidTime("empty time value".into()));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Ok(dt.with_timezone(&Utc).timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        let dt = if is_until {
            date.and_hms_milli_opt(23, 59, 59, 999)
        } else {
            date.and_hms_milli_opt(0, 0, 0, 0)
        }
        .ok_or_else(|| UsageQueryError::InvalidTime(value.to_string()))?;
        let dt = Utc.from_utc_datetime(&dt);
        return Ok(dt.timestamp_millis());
    }
    Err(UsageQueryError::InvalidTime(value.to_string()))
}

/// Build a filter from optional CLI/API string bounds.
pub fn parse_time_filter(
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<i64>, Option<i64>), UsageQueryError> {
    let since = since.map(|v| parse_time_bound(v, false)).transpose()?;
    let until = until.map(|v| parse_time_bound(v, true)).transpose()?;
    if let (Some(s), Some(u)) = (since, until) {
        if u < s {
            return Err(UsageQueryError::InvalidTime(
                "until is earlier than since".into(),
            ));
        }
    }
    Ok((since, until))
}

fn push_condition(
    clauses: &mut Vec<String>,
    value: Option<&String>,
    expr: &str,
    params: &mut Vec<String>,
) {
    if let Some(v) = value.filter(|v| !v.trim().is_empty()) {
        clauses.push(format!("{} = ?", expr));
        params.push(v.clone());
    }
}

fn build_where(
    filter: &UsageFilter,
    extra: Option<(&str, &str)>,
) -> (String, Vec<rusqlite::types::Value>) {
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
    if let Some(provider) = filter.provider.as_ref().filter(|v| !v.trim().is_empty()) {
        clauses.push("provider = ?".to_string());
        params.push(Value::Text(provider.clone()));
    }
    if let Some(model) = filter.model.as_ref().filter(|v| !v.trim().is_empty()) {
        clauses.push("model = ?".to_string());
        params.push(Value::Text(model.clone()));
    }
    if let Some((expr, value)) = extra {
        clauses.push(format!("{} = ?", expr));
        params.push(Value::Text(value.to_string()));
    }
    let _ = push_condition; // reserved helper for future filters
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    (where_sql, params)
}

fn aggregate_sql(extra_select: &str, where_sql: &str) -> String {
    format!(
        "SELECT {} count(*) AS calls,
            COALESCE(SUM(input_tokens), 0),
            COALESCE(SUM(uncached_input_tokens), 0),
            COALESCE(SUM(cache_read_tokens), 0),
            COALESCE(SUM(cache_write_tokens), 0),
            COALESCE(SUM(output_tokens), 0),
            COALESCE(SUM(total_tokens), 0),
            COALESCE(SUM(CASE WHEN cost_usd IS NULL THEN 1 ELSE 0 END), 0),
            SUM(CASE WHEN cost_usd IS NOT NULL THEN cost_usd ELSE 0.0 END),
            COALESCE(SUM(total_tokens), 0) AS sort_total
         FROM usage_events{}",
        extra_select, where_sql
    )
}

fn row_to_aggregate(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<UsageAggregate> {
    let calls: i64 = row.get(offset)?;
    let input: i64 = row.get(offset + 1)?;
    let uncached: i64 = row.get(offset + 2)?;
    let cache_read: i64 = row.get(offset + 3)?;
    let cache_write: i64 = row.get(offset + 4)?;
    let output: i64 = row.get(offset + 5)?;
    let total: i64 = row.get(offset + 6)?;
    let unknown: i64 = row.get(offset + 7)?;
    let known_cost: Option<f64> = row.get(offset + 8)?;
    let (cost_usd, unknown_cost_calls) = if unknown > 0 {
        (None, unknown as u64)
    } else {
        (Some(known_cost.unwrap_or(0.0)), 0)
    };
    Ok(UsageAggregate {
        calls: calls.max(0) as u64,
        input_tokens: input.max(0) as u64,
        uncached_input_tokens: uncached.max(0) as u64,
        cache_read_tokens: cache_read.max(0) as u64,
        cache_write_tokens: cache_write.max(0) as u64,
        output_tokens: output.max(0) as u64,
        total_tokens: total.max(0) as u64,
        cost_usd,
        unknown_cost_calls,
    })
}

/// Run an aggregate query against the SQLite database at `path`.
///
/// A missing database file is treated as an empty ledger (zero summary).
pub fn query_summary(
    path: &Path,
    filter: &UsageFilter,
    group_by: GroupBy,
) -> Result<UsageSummary, UsageQueryError> {
    if !path.exists() {
        return Ok(UsageSummary {
            totals: UsageAggregate::default(),
            groups: Vec::new(),
        });
    }
    let conn = rusqlite::Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    query_summary_conn(&conn, filter, group_by)
}

pub fn query_summary_conn(
    conn: &rusqlite::Connection,
    filter: &UsageFilter,
    group_by: GroupBy,
) -> Result<UsageSummary, UsageQueryError> {
    let (where_sql, params) = build_where(filter, None);
    let totals_sql = aggregate_sql("", &where_sql);
    let totals = conn.query_row(
        &totals_sql,
        rusqlite::params_from_iter(params.iter()),
        |row| row_to_aggregate(row, 0),
    )?;

    let mut groups = Vec::new();
    if group_by != GroupBy::None {
        let key_expr = match group_by {
            GroupBy::Provider => "provider",
            GroupBy::Model => "model",
            GroupBy::Session => "session_id",
            GroupBy::None => unreachable!(),
        };
        let sql = format!(
            "{} GROUP BY {} ORDER BY sort_total DESC, {} ASC",
            aggregate_sql(&format!("{} AS group_key,", key_expr), &where_sql),
            key_expr,
            key_expr
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            let key: String = row.get(0)?;
            let aggregate = row_to_aggregate(row, 1)?;
            Ok(UsageGroup { key, aggregate })
        })?;
        for row in rows {
            groups.push(row?);
        }
    }

    Ok(UsageSummary { totals, groups })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::ledger::{UsageEventRecord, UsageLedger};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-usage-query-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("usage.db")
    }

    fn rec(
        session: &str,
        provider: &str,
        model: &str,
        input: u64,
        output: u64,
        cost: Option<f64>,
        ts: i64,
    ) -> UsageEventRecord {
        UsageEventRecord {
            occurred_at_ms: ts,
            session_id: session.to_string(),
            purpose: "main".to_string(),
            agent: None,
            provider: provider.to_string(),
            model: model.to_string(),
            input_tokens: input,
            uncached_input_tokens: input,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: output,
            total_tokens: input + output,
            cost_usd: cost,
            pricing_source: if cost.is_some() {
                "builtin".into()
            } else {
                "unknown".into()
            },
            project_path: None,
        }
    }

    #[test]
    fn empty_ledger_returns_zeros_and_no_error() {
        let path = temp_db("empty");
        let summary = query_summary(&path, &UsageFilter::default(), GroupBy::Provider).unwrap();
        assert_eq!(summary.totals, UsageAggregate::default());
        assert_eq!(summary.totals.cost_usd, Some(0.0));
        assert!(summary.groups.is_empty());
    }

    #[test]
    fn group_sums_equal_totals_and_combined_filters_work() {
        let path = temp_db("groups");
        let ledger = UsageLedger::open(&path).unwrap();
        ledger.record(rec("s1", "openai", "gpt-4o", 100, 50, Some(1.0), 1000));
        ledger.record(rec("s1", "openai", "gpt-4o", 10, 5, Some(0.5), 2000));
        ledger.record(rec("s2", "anthropic", "claude", 200, 20, Some(2.0), 3000));
        ledger.record(rec("s2", "anthropic", "claude", 20, 2, None, 4000));
        ledger.drop_flush();

        for group in [GroupBy::Provider, GroupBy::Model, GroupBy::Session] {
            let summary = query_summary(&path, &UsageFilter::default(), group).unwrap();
            let sum_calls: u64 = summary.groups.iter().map(|g| g.aggregate.calls).sum();
            let sum_total: u64 = summary
                .groups
                .iter()
                .map(|g| g.aggregate.total_tokens)
                .sum();
            assert_eq!(sum_calls, summary.totals.calls);
            assert_eq!(sum_total, summary.totals.total_tokens);
        }

        let filtered = query_summary(
            &path,
            &UsageFilter {
                session_id: Some("s2".into()),
                provider: Some("anthropic".into()),
                model: Some("claude".into()),
                since: Some(3000),
                until: Some(4000),
            },
            GroupBy::None,
        )
        .unwrap();
        assert_eq!(filtered.totals.calls, 2);
        assert_eq!(filtered.totals.total_tokens, 242);
        // One call has unknown cost -> group cost null + unknown count.
        assert_eq!(filtered.totals.cost_usd, None);
        assert_eq!(filtered.totals.unknown_cost_calls, 1);
    }

    #[test]
    fn time_parsing_accepts_rfc3339_and_date_and_rejects_invalid() {
        let start = parse_time_bound("2026-12-15", false).unwrap();
        let end = parse_time_bound("2026-12-15", true).unwrap();
        assert!(end > start);
        assert_eq!(end - start, 86_400_000 - 1);
        let rfc = parse_time_bound("2026-12-15T12:00:00Z", false).unwrap();
        assert!(rfc > start && rfc < end);
        assert!(matches!(
            parse_time_bound("not-a-date", false),
            Err(UsageQueryError::InvalidTime(_))
        ));
        assert!(parse_time_filter(Some("2026-12-16"), Some("2026-12-15")).is_err());
        assert!(matches!(
            GroupBy::parse("bogus"),
            Err(UsageQueryError::InvalidGroupBy(_))
        ));
    }
}
