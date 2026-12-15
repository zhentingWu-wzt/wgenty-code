//! Protected usage summary endpoint.

use super::*;
use crate::usage::{parse_time_filter, query_summary, GroupBy, UsageFilter, UsageSummary};
use std::path::Path;

#[derive(Debug, Default, serde::Deserialize)]
pub struct UsageSummaryQuery {
    #[serde(default)]
    pub group_by: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub until: Option<String>,
}

pub fn usage_summary_for_path(
    path: &Path,
    query: &UsageSummaryQuery,
) -> Result<UsageSummary, (StatusCode, String)> {
    let group_by = GroupBy::parse(query.group_by.as_deref().unwrap_or("none"))
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let (since, until) = parse_time_filter(query.since.as_deref(), query.until.as_deref())
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    let filter = UsageFilter {
        since,
        until,
        session_id: query.session_id.clone(),
        provider: query.provider.clone(),
        model: query.model.clone(),
    };
    query_summary(path, &filter, group_by)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// `GET /api/v1/usage/summary`
pub async fn usage_summary(
    State(_state): State<Arc<DaemonState>>,
    Query(query): Query<UsageSummaryQuery>,
) -> Result<Json<UsageSummary>, (StatusCode, Json<serde_json::Value>)> {
    let summary = tokio::task::spawn_blocking(move || {
        if let Some(ledger) = crate::usage::global_usage_ledger() {
            ledger.flush();
        }
        let path = crate::usage::active_usage_db_path();
        usage_summary_for_path(&path, &query)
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
    use crate::usage::{UsageEventRecord, UsageLedger};

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wgenty-daemon-usage-{}-{}-{}",
            name,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("usage.db")
    }

    fn rec(session: &str, provider: &str, model: &str, cost: Option<f64>) -> UsageEventRecord {
        UsageEventRecord {
            occurred_at_ms: 1000,
            session_id: session.to_string(),
            purpose: "main".to_string(),
            agent: None,
            provider: provider.to_string(),
            model: model.to_string(),
            input_tokens: 10,
            uncached_input_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 5,
            total_tokens: 15,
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
    fn empty_path_returns_zero_summary() {
        let path = temp_db("empty");
        let summary = usage_summary_for_path(
            &path,
            &UsageSummaryQuery {
                group_by: Some("provider".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(summary.totals.calls, 0);
        assert_eq!(summary.totals.cost_usd, Some(0.0));
        assert!(summary.groups.is_empty());
        assert!(!path.exists(), "query must not create the ledger");
    }

    #[test]
    fn filters_and_grouping_work() {
        let path = temp_db("data");
        let ledger = UsageLedger::open(&path).unwrap();
        ledger.record(rec("s1", "openai", "gpt-4o", Some(0.5)));
        ledger.record(rec("s2", "acme", "m", None));
        ledger.drop_flush();

        let grouped = usage_summary_for_path(
            &path,
            &UsageSummaryQuery {
                group_by: Some("session".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(grouped.totals.calls, 2);
        assert_eq!(grouped.groups.len(), 2);

        let filtered = usage_summary_for_path(
            &path,
            &UsageSummaryQuery {
                session_id: Some("s2".into()),
                provider: Some("acme".into()),
                model: Some("m".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(filtered.totals.calls, 1);
        assert_eq!(filtered.totals.cost_usd, None);
        assert_eq!(filtered.totals.unknown_cost_calls, 1);
    }

    #[test]
    fn invalid_params_return_400() {
        let path = temp_db("invalid");
        let bad_group = usage_summary_for_path(
            &path,
            &UsageSummaryQuery {
                group_by: Some("bogus".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(bad_group.0, StatusCode::BAD_REQUEST);

        let bad_time = usage_summary_for_path(
            &path,
            &UsageSummaryQuery {
                since: Some("not-a-date".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(bad_time.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn route_requires_auth() {
        use crate::config::Settings;
        use crate::state::AppState;

        let temp = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings.storage.transcript.db_path = temp
            .path()
            .join("usage-auth.db")
            .to_string_lossy()
            .into_owned();
        let state = Arc::new(DaemonState::new(AppState::new(settings)).await);
        let token = "usage-token".to_string();
        let (health, protected) = crate::daemon::routes::create_routers(state, token);
        let app = health.merge(protected);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/api/v1/usage/summary"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = client
            .get(format!("http://{addr}/api/v1/usage/summary?group_by=bogus"))
            .bearer_auth("usage-token")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn cli_and_daemon_api_return_consistent_summaries() {
        let path = temp_db("consistency");
        let ledger = UsageLedger::open(&path).unwrap();
        ledger.record(rec("s1", "openai", "gpt-4o", Some(0.5)));
        ledger.record(rec("s2", "acme", "m", None));
        ledger.drop_flush();

        let cases: [(Option<&str>, Option<&str>, Option<&str>); 5] = [
            (Some("provider"), None, None),
            (Some("model"), None, None),
            (Some("session"), None, None),
            (None, Some("openai"), None),
            (Some("session"), None, Some("s2")),
        ];
        for (group, provider, session) in cases {
            let api = usage_summary_for_path(
                &path,
                &UsageSummaryQuery {
                    group_by: group.map(str::to_string),
                    session_id: session.map(str::to_string),
                    provider: provider.map(str::to_string),
                    ..Default::default()
                },
            )
            .unwrap();
            let (cli, _) = crate::cli::usage::run_with_path(
                &path,
                crate::cli::usage::UsageQueryArgs {
                    session: session.map(str::to_string),
                    group_by: group.map(str::to_string),
                    provider: provider.map(str::to_string),
                    model: None,
                    since: None,
                    until: None,
                    json: true,
                },
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(&api).unwrap(),
                serde_json::to_value(&cli).unwrap(),
                "mismatch for group={group:?} provider={provider:?} session={session:?}"
            );
        }

        // Session-level summary equals the matching row of the global session grouping.
        let grouped = usage_summary_for_path(
            &path,
            &UsageSummaryQuery {
                group_by: Some("session".into()),
                ..Default::default()
            },
        )
        .unwrap();
        for group in &grouped.groups {
            let session_summary = usage_summary_for_path(
                &path,
                &UsageSummaryQuery {
                    session_id: Some(group.key.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(&session_summary.totals).unwrap(),
                serde_json::to_value(&group.aggregate).unwrap()
            );
        }
    }
}
