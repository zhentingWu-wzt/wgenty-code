//! `wgenty-code tool-metrics` — query the local tool-call metrics ledger.

use crate::tool_metrics::{parse_time_filter, query_summary, ToolCallFilter, ToolMetricsSummary};
use anyhow::{Context, Result};
use std::path::Path;

pub struct ToolMetricsQueryArgs {
    pub session: Option<String>,
    pub tool: Option<String>,
    pub source: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub failures_only: bool,
    pub top: usize,
    pub json: bool,
}

/// Build a [`ToolCallFilter`] from raw CLI/API strings.
pub fn parse_tool_metrics_args(
    session: Option<&str>,
    tool: Option<&str>,
    source: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    failures_only: bool,
) -> Result<ToolCallFilter> {
    let (since_ms, until_ms) = parse_time_filter(since, until)?;
    Ok(ToolCallFilter {
        since: since_ms,
        until: until_ms,
        session_id: session.map(str::to_string),
        tool_name: tool.map(str::to_string),
        tool_source: source.map(str::to_string),
        failures_only: Some(failures_only),
    })
}

pub fn run_tool_metrics(args: ToolMetricsQueryArgs) -> Result<()> {
    let path = crate::tool_metrics::active_tool_metrics_db_path();
    let (summary, rendered) = run_with_path(&path, args)
        .with_context(|| format!("failed to query tool metrics ledger at {}", path.display()))?;
    let _ = summary;
    print!("{}", rendered);
    Ok(())
}

pub fn render_json(summary: &ToolMetricsSummary) -> Result<String> {
    Ok(serde_json::to_string_pretty(summary)?)
}

fn pct(rate: Option<f64>) -> String {
    match rate {
        Some(r) => format!("{:.1}%", r * 100.0),
        None => "—".to_string(),
    }
}

fn ms(v: u64) -> String {
    if v >= 1000 {
        format!("{:.1}s", v as f64 / 1000.0)
    } else {
        format!("{}ms", v)
    }
}

pub fn render_text(summary: &ToolMetricsSummary) -> String {
    let mut out = String::new();
    let t = &summary.totals;
    out.push_str(&format!(
        "calls {}  success {}  failed {}  denied {}  command_failures {}  rate {}  p50 {}  p95 {}  max {}\n",
        t.calls,
        t.successes,
        t.failures,
        t.denials,
        t.command_failures,
        pct(t.success_rate),
        ms(t.p50_duration_ms),
        ms(t.p95_duration_ms),
        ms(t.max_duration_ms),
    ));
    out.push('\n');

    out.push_str(&format!(
        "{:<28} {:<10} {:>6} {:>7} {:>7} {:>7} {:>7} {:>7} {:>8} {:>8} {:>8}\n",
        "tool", "source", "calls", "ok", "fail", "denied", "cmd_fail", "rate", "p50", "p95", "max"
    ));
    for g in &summary.tools {
        out.push_str(&format!(
            "{:<28} {:<10} {:>6} {:>7} {:>7} {:>7} {:>7} {:>7} {:>8} {:>8} {:>8}\n",
            g.tool_name,
            g.tool_source,
            g.calls,
            g.successes,
            g.failures,
            g.denials,
            g.command_failures,
            pct(g.success_rate),
            ms(g.p50_duration_ms),
            ms(g.p95_duration_ms),
            ms(g.max_duration_ms),
        ));
    }

    if !summary.failure_reasons.is_empty() {
        out.push('\n');
        out.push_str(&format!("{:<22} {:<28} {:>6}\n", "reason", "tool", "count"));
        for b in &summary.failure_reasons {
            let reason = match &b.error_code {
                Some(code) => format!("{} ({})", b.category.as_str(), code),
                None => b.category.as_str().to_string(),
            };
            out.push_str(&format!(
                "{:<22} {:<28} {:>6}\n",
                reason,
                b.tool_name.as_deref().unwrap_or("*"),
                b.count
            ));
        }
    }

    if summary.timeouts.count > 0 {
        out.push('\n');
        out.push_str(&format!("timeouts: {}\n", summary.timeouts.count));
        for e in &summary.timeouts.top {
            out.push_str(&format!("  {:<28} {}\n", e.tool_name, ms(e.duration_ms)));
        }
    }

    if summary.oversized_outputs.count > 0 {
        out.push('\n');
        out.push_str(&format!(
            "oversized outputs (>1MB): {}\n",
            summary.oversized_outputs.count
        ));
        for (tool, n) in &summary.oversized_outputs.by_tool {
            out.push_str(&format!("  {:<28} {}\n", tool, n));
        }
    }

    let with_heads: Vec<_> = summary
        .tools
        .iter()
        .filter(|g| !g.command_heads.is_empty())
        .collect();
    if !with_heads.is_empty() {
        out.push('\n');
        out.push_str("command heads (top 5 per tool)\n");
        for g in with_heads {
            let heads = g
                .command_heads
                .iter()
                .map(|(head, n)| format!("{} x{}", head, n))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("  {:<28} {}\n", g.tool_name, heads));
        }
    }
    out
}

pub fn run_with_path(
    path: &Path,
    args: ToolMetricsQueryArgs,
) -> Result<(ToolMetricsSummary, String)> {
    let filter = parse_tool_metrics_args(
        args.session.as_deref(),
        args.tool.as_deref(),
        args.source.as_deref(),
        args.since.as_deref(),
        args.until.as_deref(),
        args.failures_only,
    )?;
    let summary = query_summary(path, &filter, args.top)?;
    let rendered = if args.json {
        render_json(&summary)?
    } else {
        render_text(&summary)
    };
    Ok((summary, rendered))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_metrics::ledger::{ToolCallRecord, ToolMetricsLedger};
    use crate::tool_metrics::FailureCategory;

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-cli-tool-metrics-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("tool_metrics.db")
    }

    fn args(json: bool) -> ToolMetricsQueryArgs {
        ToolMetricsQueryArgs {
            session: None,
            tool: None,
            source: None,
            since: None,
            until: None,
            failures_only: false,
            top: 10,
            json,
        }
    }

    #[test]
    fn empty_ledger_renders_zero_totals() {
        let path = temp_db("empty");
        let (summary, text) = run_with_path(&path, args(false)).unwrap();
        assert_eq!(summary.totals.calls, 0);
        assert!(text.contains("calls 0"));
        assert!(text.contains("tool"));
    }

    #[test]
    fn renders_tools_failures_and_json() {
        let path = temp_db("render");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(ToolCallRecord::success(
            1000, "s1", "grep", "builtin", 12, 300,
        ));
        ledger.record(ToolCallRecord::failure(
            1001,
            "s1",
            "file_edit",
            "builtin",
            FailureCategory::ContentMismatch,
            Some("content_not_found".into()),
            8,
        ));
        ledger.drop_flush();

        let (summary, text) = run_with_path(&path, args(false)).unwrap();
        assert_eq!(summary.totals.calls, 2);
        assert!(text.contains("grep"));
        assert!(text.contains("content_not_found"));
        assert!(text.contains("50.0%"));

        let (_, json) = run_with_path(&path, args(true)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["totals"]["calls"], 2);
        assert!(parsed["failure_reasons"].is_array());
    }

    #[test]
    fn renders_timeouts_and_oversized_sections() {
        let path = temp_db("timeouts");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(ToolCallRecord::failure(
            1000,
            "s1",
            "run_shell_command",
            "builtin",
            FailureCategory::Timeout,
            Some("timeout".into()),
            120_000,
        ));
        ledger.record(ToolCallRecord::success(
            1001,
            "s1",
            "run_shell_command",
            "builtin",
            300,
            2 * 1024 * 1024,
        ));
        ledger.drop_flush();

        let (summary, text) = run_with_path(&path, args(false)).unwrap();
        assert_eq!(summary.timeouts.count, 1);
        assert!(text.contains("timeouts: 1"));
        assert!(text.contains("run_shell_command"));
        assert!(text.contains("oversized outputs (>1MB): 1"));
    }

    #[test]
    fn failures_only_and_invalid_args() {
        let path = temp_db("filters");
        let ledger = ToolMetricsLedger::open(&path).unwrap();
        ledger.record(ToolCallRecord::success(
            1000, "s1", "grep", "builtin", 12, 300,
        ));
        ledger.record(ToolCallRecord::failure(
            1001,
            "s1",
            "grep",
            "builtin",
            FailureCategory::InvalidInput,
            Some("invalid_pattern".into()),
            8,
        ));
        ledger.drop_flush();

        let mut a = args(false);
        a.failures_only = true;
        let (summary, _) = run_with_path(&path, a).unwrap();
        assert_eq!(summary.totals.calls, 1);
        assert_eq!(summary.totals.failures, 1);

        let mut bad = args(false);
        bad.since = Some("nope".into());
        assert!(run_with_path(&path, bad).is_err());
    }
}
