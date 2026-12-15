//! `wgenty-code usage` — query the local usage ledger.

use crate::usage::{parse_time_filter, query_summary, GroupBy, UsageFilter, UsageSummary};
use anyhow::{Context, Result};
use std::path::Path;

pub struct UsageQueryArgs {
    pub session: Option<String>,
    pub group_by: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub json: bool,
}

/// Build a [`UsageFilter`] + [`GroupBy`] from raw CLI/API strings.
pub fn parse_usage_args(
    session: Option<&str>,
    group_by: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<(UsageFilter, GroupBy)> {
    let group_by = GroupBy::parse(group_by.unwrap_or("none"))?;
    let (since_ms, until_ms) = parse_time_filter(since, until)?;
    let filter = UsageFilter {
        since: since_ms,
        until: until_ms,
        session_id: session.map(str::to_string),
        provider: provider.map(str::to_string),
        model: model.map(str::to_string),
    };
    Ok((filter, group_by))
}

pub fn run_usage(args: UsageQueryArgs) -> Result<()> {
    let (filter, group_by) = parse_usage_args(
        args.session.as_deref(),
        args.group_by.as_deref(),
        args.provider.as_deref(),
        args.model.as_deref(),
        args.since.as_deref(),
        args.until.as_deref(),
    )?;
    let path = crate::usage::default_usage_db_path();
    let summary = query_summary(&path, &filter, group_by)
        .with_context(|| format!("failed to query usage ledger at {}", path.display()))?;
    if args.json {
        println!("{}", render_json(&summary)?);
    } else {
        print!("{}", render_text(&summary));
    }
    Ok(())
}

pub fn render_json(summary: &UsageSummary) -> Result<String> {
    Ok(serde_json::to_string_pretty(summary)?)
}

pub fn format_cost(cost: Option<f64>) -> String {
    match cost {
        Some(value) => format!("${:.6}", value),
        None => "—".to_string(),
    }
}

fn header() -> String {
    format!(
        "{:<24} {:>8} {:>12} {:>12} {:>12} {:>12} {:>12} {:>12} {:>14}\n",
        "key", "calls", "input", "uncached", "cache_read", "cache_write", "output", "total", "cost"
    )
}

fn row(key: &str, agg: &crate::usage::UsageAggregate) -> String {
    format!(
        "{:<24} {:>8} {:>12} {:>12} {:>12} {:>12} {:>12} {:>12} {:>14}\n",
        key,
        agg.calls,
        agg.input_tokens,
        agg.uncached_input_tokens,
        agg.cache_read_tokens,
        agg.cache_write_tokens,
        agg.output_tokens,
        agg.total_tokens,
        format_cost(agg.cost_usd)
    )
}

pub fn render_text(summary: &UsageSummary) -> String {
    let mut out = String::new();
    out.push_str(&header());
    out.push_str(&row("total", &summary.totals));
    for group in &summary.groups {
        out.push_str(&row(&group.key, &group.aggregate));
    }
    out
}

pub fn run_with_path(path: &Path, args: UsageQueryArgs) -> Result<(UsageSummary, String)> {
    let (filter, group_by) = parse_usage_args(
        args.session.as_deref(),
        args.group_by.as_deref(),
        args.provider.as_deref(),
        args.model.as_deref(),
        args.since.as_deref(),
        args.until.as_deref(),
    )?;
    let summary = query_summary(path, &filter, group_by)?;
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
    use crate::usage::{UsageEventRecord, UsageLedger};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-cli-usage-{}-{}-{}",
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
            input_tokens: 100,
            uncached_input_tokens: 80,
            cache_read_tokens: 20,
            cache_write_tokens: 0,
            output_tokens: 20,
            total_tokens: 120,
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
    fn empty_ledger_renders_zero_total_and_succeeds() {
        let path = temp_db("empty");
        let (summary, text) = run_with_path(
            &path,
            UsageQueryArgs {
                session: None,
                group_by: None,
                provider: None,
                model: None,
                since: None,
                until: None,
                json: false,
            },
        )
        .unwrap();
        assert_eq!(summary.totals.calls, 0);
        assert_eq!(summary.totals.cost_usd, Some(0.0));
        assert!(text.contains("total"));
        assert!(text.contains("$0.000000"));
    }

    #[test]
    fn groups_filters_json_and_unknown_cost_display() {
        let path = temp_db("groups");
        let ledger = UsageLedger::open(&path).unwrap();
        ledger.record(rec("s1", "openai", "gpt-4o", Some(0.25), 1000));
        ledger.record(rec("s2", "mystery", "unknown-model", None, 2000));
        ledger.drop_flush();

        let args = UsageQueryArgs {
            session: None,
            group_by: Some("provider".into()),
            provider: None,
            model: None,
            since: None,
            until: None,
            json: true,
        };
        let (summary, json) = run_with_path(&path, args).unwrap();
        assert_eq!(summary.groups.len(), 2);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["totals"]["calls"], 2);
        assert!(parsed["totals"]["cost_usd"].is_null());
        assert!(parsed["groups"].is_array());

        let (filtered, text) = run_with_path(
            &path,
            UsageQueryArgs {
                session: Some("s2".into()),
                group_by: Some("session".into()),
                provider: None,
                model: None,
                since: None,
                until: None,
                json: false,
            },
        )
        .unwrap();
        assert_eq!(filtered.totals.calls, 1);
        assert_eq!(filtered.totals.cost_usd, None);
        assert!(text.contains('—'));
        assert!(!text.contains("$0.000000"));
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        let path = temp_db("invalid");
        let bad_group = run_with_path(
            &path,
            UsageQueryArgs {
                session: None,
                group_by: Some("bogus".into()),
                provider: None,
                model: None,
                since: None,
                until: None,
                json: false,
            },
        );
        assert!(bad_group.is_err());
        let bad_time = run_with_path(
            &path,
            UsageQueryArgs {
                session: None,
                group_by: None,
                provider: None,
                model: None,
                since: Some("nope".into()),
                until: None,
                json: false,
            },
        );
        assert!(bad_time.is_err());
    }
}
