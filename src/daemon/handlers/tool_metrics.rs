//! Protected tool-metrics summary endpoint.
//!
//! Mirrors [`super::usage`]: flush the background ledger, then run the
//! blocking SQLite aggregation in `spawn_blocking`.

use super::*;
use crate::tool_metrics::{parse_time_filter, query_summary, ToolCallFilter, ToolMetricsSummary};
use std::path::Path;

#[derive(Debug, Default, serde::Deserialize)]
pub struct ToolMetricsSummaryQuery {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub until: Option<String>,
    /// Only count failed / denied calls.
    #[serde(default)]
    pub failures_only: Option<bool>,
    /// Number of failure reasons to return (default 10).
    #[serde(default)]
    pub top: Option<usize>,
}

pub fn tool_metrics_summary_for_path(
    path: &Path,
    query: &ToolMetricsSummaryQuery,
) -> Result<ToolMetricsSummary, (StatusCode, String)> {
    let (since, until) = parse_time_filter(query.since.as_deref(), query.until.as_deref())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let filter = ToolCallFilter {
        since,
        until,
        session_id: query.session_id.clone(),
        tool_name: query.tool.clone(),
        tool_source: query.source.clone(),
        failures_only: query.failures_only,
    };
    query_summary(path, &filter, query.top.unwrap_or(10))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// `GET /api/v1/tool-metrics/summary`
pub async fn tool_metrics_summary(
    State(_state): State<Arc<DaemonState>>,
    Query(query): Query<ToolMetricsSummaryQuery>,
) -> Result<Json<ToolMetricsSummary>, (StatusCode, Json<serde_json::Value>)> {
    let summary = tokio::task::spawn_blocking(move || {
        crate::tool_metrics::flush_global();
        let path = crate::tool_metrics::active_tool_metrics_db_path();
        tool_metrics_summary_for_path(&path, &query)
    })
    .await
    .map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error.to_string() })),
        )
    })?;
    summary
        .map(Json)
        .map_err(|(status, message)| (status, Json(serde_json::json!({ "error": message }))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_metrics::{FailureCategory, ToolCallRecord, ToolMetricsLedger};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-daemon-tool-metrics-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("tool_metrics.db")
    }

    #[test]
    fn empty_db_returns_zero_summary() {
        let path = temp_db("empty");
        let summary =
            tool_metrics_summary_for_path(&path, &ToolMetricsSummaryQuery::default()).unwrap();
        assert_eq!(summary.totals.calls, 0);
        assert!(summary.tools.is_empty());
    }

    #[test]
    fn filters_and_failure_breakdown_are_applied() {
        let path = temp_db("summary");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(ToolCallRecord::success(
            1000, "s1", "grep", "builtin", 20, 512,
        ));
        ledger.record(ToolCallRecord::failure(
            1001,
            "s1",
            "file_edit",
            "builtin",
            FailureCategory::ContentMismatch,
            Some("content_not_found".into()),
            9,
        ));
        ledger.record(ToolCallRecord::denied(
            1002,
            "s1",
            "run_shell_command",
            "builtin",
            FailureCategory::PermissionDenied,
            "guardian_blocked",
            0,
        ));
        ledger.drop_flush();

        let all =
            tool_metrics_summary_for_path(&path, &ToolMetricsSummaryQuery::default()).unwrap();
        assert_eq!(all.totals.calls, 3);
        assert_eq!(all.totals.successes, 1);
        assert_eq!(all.totals.failures, 1);
        assert_eq!(all.totals.denials, 1);
        assert_eq!(all.tools.len(), 3);
        assert_eq!(all.failure_reasons.len(), 2);

        let fails_only = tool_metrics_summary_for_path(
            &path,
            &ToolMetricsSummaryQuery {
                failures_only: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(fails_only.totals.calls, 2);

        let one_tool = tool_metrics_summary_for_path(
            &path,
            &ToolMetricsSummaryQuery {
                tool: Some("grep".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(one_tool.totals.calls, 1);
        assert!(one_tool.failure_reasons.is_empty());

        let bad_time = tool_metrics_summary_for_path(
            &path,
            &ToolMetricsSummaryQuery {
                since: Some("not-a-date".into()),
                ..Default::default()
            },
        );
        assert_eq!(bad_time.unwrap_err().0, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn summary_exposes_timeout_and_oversized_dimensions() {
        let path = temp_db("dims");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(
            ToolCallRecord::failure(
                1000,
                "s1",
                "run_shell_command",
                "builtin",
                FailureCategory::Timeout,
                Some("timeout".into()),
                120_000,
            )
            .with_command_head(Some("cargo".into())),
        );
        ledger.record(
            ToolCallRecord::success(
                1001,
                "s1",
                "run_shell_command",
                "builtin",
                300,
                2 * 1024 * 1024,
            )
            .with_command_head(Some("cargo".into())),
        );
        ledger.drop_flush();

        let summary =
            tool_metrics_summary_for_path(&path, &ToolMetricsSummaryQuery::default()).unwrap();
        assert_eq!(summary.timeouts.count, 1);
        assert_eq!(summary.timeouts.top[0].duration_ms, 120_000);
        assert_eq!(summary.oversized_outputs.count, 1);
        assert_eq!(
            summary.oversized_outputs.by_tool,
            vec![("run_shell_command".to_string(), 1)]
        );
        let shell = summary
            .tools
            .iter()
            .find(|g| g.tool_name == "run_shell_command")
            .unwrap();
        assert_eq!(shell.command_heads, vec![("cargo".to_string(), 2)]);

        // The wire shape carries the new dimensions (web reads them by name).
        let json = serde_json::to_value(&summary).unwrap();
        assert!(json["timeouts"]["top"].is_array());
        assert!(json["oversized_outputs"]["by_tool"].is_array());
        assert!(json["tools"][0]["command_heads"].is_array());
    }
}
