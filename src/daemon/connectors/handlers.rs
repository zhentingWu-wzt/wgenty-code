//! Protected HTTP handlers for the IM connector endpoints.
//!
//! Four routes live in the protected router (`src/daemon/routes.rs`):
//! `GET /api/v1/connectors`, `GET|PUT /api/v1/connectors/:platform` and
//! `GET /api/v1/connectors/:platform/audit`.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::daemon::connectors::audit::{ConnectorAudit, InboundRecord};
use crate::daemon::connectors::ConnectorStatus;
use crate::daemon::global_events::GlobalEventKind;
use crate::daemon::state::DaemonState;

/// Rows returned by the audit endpoint when the caller omits `?limit=`.
pub const DEFAULT_AUDIT_LIMIT: usize = 20;
/// Hard cap on `?limit=` so one request can never read an unbounded log.
pub const MAX_AUDIT_LIMIT: usize = 200;

#[derive(Debug, Serialize)]
pub struct ConnectorListResponse {
    pub connectors: Vec<ConnectorStatus>,
}

#[derive(Debug, Deserialize)]
pub struct PutConnectorRequest {
    pub enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct ConnectorAuditResponse {
    pub platform: String,
    pub records: Vec<InboundRecord>,
}

#[derive(Debug, Default, Deserialize)]
pub struct AuditQuery {
    pub limit: Option<usize>,
}

/// `(StatusCode, Json)` error body shared by every connector endpoint.
type ApiError = (StatusCode, Json<serde_json::Value>);

fn unknown_connector() -> ApiError {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({"error": "unknown connector"})),
    )
}

/// Whitelisted platform → settings mutation. Returns `false` for a platform
/// this build does not serve, so an unknown `:platform` can never write an
/// arbitrary key into `settings.json`.
fn set_enabled(settings: &mut crate::config::Settings, platform: &str, enabled: bool) -> bool {
    match platform {
        "feishu" => {
            settings.integrations.connectors.feishu.enabled = enabled;
            true
        }
        _ => false,
    }
}

/// `GET /api/v1/connectors` — every platform the manager knows about,
/// disabled ones included (the CLI/Web views depend on that).
pub async fn list_connectors(State(state): State<Arc<DaemonState>>) -> Json<ConnectorListResponse> {
    Json(ConnectorListResponse {
        connectors: state.connectors.status().await,
    })
}

/// `GET /api/v1/connectors/:platform` — one platform's desired + live state.
pub async fn get_connector(
    State(state): State<Arc<DaemonState>>,
    Path(platform): Path<String>,
) -> Result<Json<ConnectorStatus>, ApiError> {
    state
        .connectors
        .status_of(&platform)
        .await
        .map(Json)
        .ok_or_else(unknown_connector)
}

/// `PUT /api/v1/connectors/:platform {"enabled": bool}` — persist the flag,
/// mirror it into the live settings handle, hot reconcile and broadcast.
pub async fn put_connector(
    State(state): State<Arc<DaemonState>>,
    Path(platform): Path<String>,
    Json(body): Json<PutConnectorRequest>,
) -> Result<Json<ConnectorStatus>, ApiError> {
    // 1) Platform whitelist: only registered platforms are writable.
    if state.connectors.status_of(&platform).await.is_none() {
        return Err(unknown_connector());
    }

    // 2) Disk read-modify-write (disk form keeps the relative `working_dir`,
    //    same precedent as `update_config`). Falls back to the live handle
    //    when the file cannot be parsed so the toggle still takes effect
    //    in-process.
    let mut disk = crate::config::Settings::load_from_disk().unwrap_or_else(|_| {
        state
            .settings_handle
            .read()
            .expect("lock poisoned: settings")
            .clone()
    });
    if !set_enabled(&mut disk, &platform, body.enabled) {
        return Err(unknown_connector());
    }
    disk.save().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("failed to persist settings: {e}")})),
        )
    })?;

    // 3) Update the live handle the rest of the daemon reads.
    {
        let mut live = state
            .settings_handle
            .write()
            .expect("lock poisoned: settings");
        set_enabled(&mut live, &platform, body.enabled);
    }

    // 4) Hot start/stop (credentials unresolved → desired state only).
    state.reconcile_connectors().await;

    // 5) Tell connected clients to refresh.
    state.broadcast_global(
        GlobalEventKind::ConfigChanged,
        serde_json::json!({"connectors": platform, "enabled": body.enabled}),
    );

    // 6) Latest snapshot.
    state
        .connectors
        .status_of(&platform)
        .await
        .map(Json)
        .ok_or_else(unknown_connector)
}

/// `GET /api/v1/connectors/:platform/audit?limit=N` — tail of the inbound
/// audit log (default 20 rows, hard cap 200), oldest row first.
pub async fn get_connector_audit(
    State(state): State<Arc<DaemonState>>,
    Path(platform): Path<String>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<ConnectorAuditResponse>, ApiError> {
    if state.connectors.status_of(&platform).await.is_none() {
        return Err(unknown_connector());
    }
    let limit = query
        .limit
        .unwrap_or(DEFAULT_AUDIT_LIMIT)
        .min(MAX_AUDIT_LIMIT);
    let audit = ConnectorAudit::new(&state.app_state.paths.config_dir, &platform);
    let records = audit.read_last(limit).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("failed to read audit log: {e}")})),
        )
    })?;
    Ok(Json(ConnectorAuditResponse { platform, records }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::connectors::audit::{digest, AuditStatus, ConnectorAudit, InboundRecord};
    use crate::daemon::global_events::GlobalEventKind;
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use std::sync::Arc;

    /// `WGENTY_HOME` is process-global: the PUT handler persists through
    /// `Settings::load_from_disk()` / `save()`. Without this guard a unit test
    /// would target (and rewrite) the developer's real settings.json.
    struct WgentyHomeGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl WgentyHomeGuard {
        fn set(path: &std::path::Path) -> Self {
            let prev = std::env::var_os("WGENTY_HOME");
            std::env::set_var("WGENTY_HOME", path);
            Self { prev }
        }
    }

    impl Drop for WgentyHomeGuard {
        fn drop(&mut self) {
            match self.prev.take() {
                Some(value) => std::env::set_var("WGENTY_HOME", value),
                None => std::env::remove_var("WGENTY_HOME"),
            }
        }
    }

    async fn connector_test_state(
        configure: impl FnOnce(&mut crate::config::Settings),
    ) -> (Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        configure(&mut settings);
        let app = AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);
        // Production reconciles the desired state at startup; handlers read it.
        state.reconcile_connectors().await;
        (state, temp)
    }

    fn audit_query(limit: Option<usize>) -> axum::extract::Query<AuditQuery> {
        axum::extract::Query(AuditQuery { limit })
    }

    #[tokio::test]
    async fn list_connectors_reports_each_platform_including_disabled() {
        let (state, _temp) = connector_test_state(|settings| {
            settings.integrations.connectors.feishu.enabled = false;
        })
        .await;

        let axum::Json(body) = list_connectors(axum::extract::State(state.clone())).await;
        assert_eq!(body.connectors.len(), 1);
        assert_eq!(body.connectors[0].platform, "feishu");
        assert!(!body.connectors[0].enabled);
        assert!(!body.connectors[0].connected);

        state.connectors.shutdown_all().await;
    }

    #[tokio::test]
    async fn unknown_platform_is_404_on_get_put_and_audit() {
        let (state, _temp) = connector_test_state(|_| {}).await;

        let (status, axum::Json(error)) = get_connector(
            axum::extract::State(state.clone()),
            axum::extract::Path("slack".to_string()),
        )
        .await
        .expect_err("unknown platform must 404 on GET");
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(error["error"], "unknown connector");

        let (status, _) = put_connector(
            axum::extract::State(state.clone()),
            axum::extract::Path("slack".to_string()),
            axum::Json(PutConnectorRequest { enabled: true }),
        )
        .await
        .expect_err("unknown platform must 404 on PUT");
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

        let (status, _) = get_connector_audit(
            axum::extract::State(state.clone()),
            axum::extract::Path("slack".to_string()),
            audit_query(Some(5)),
        )
        .await
        .expect_err("unknown platform must 404 on audit");
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);

        state.connectors.shutdown_all().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn put_connector_persists_live_handle_reconciles_and_broadcasts() {
        let fake_home = tempfile::tempdir().expect("fake home");
        let _home = WgentyHomeGuard::set(fake_home.path());
        let (state, _temp) = connector_test_state(|settings| {
            settings.integrations.connectors.feishu.enabled = false;
        })
        .await;
        let mut events = state.global_event_hub.subscribe();

        let axum::Json(status) = put_connector(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
            axum::Json(PutConnectorRequest { enabled: true }),
        )
        .await
        .expect("PUT feishu");
        assert_eq!(status.platform, "feishu");
        assert!(status.enabled, "desired state must flip");
        assert!(
            !status.connected,
            "no credentials in tests → never connected"
        );

        // Live handle (what the rest of the daemon reads).
        assert!(
            state
                .settings_handle
                .read()
                .expect("settings lock")
                .integrations
                .connectors
                .feishu
                .enabled
        );

        // Persisted under the isolated home — never the real one.
        let written = fake_home.path().join(".wgenty-code").join("settings.json");
        let persisted: crate::config::Settings = serde_json::from_str(
            &std::fs::read_to_string(&written).expect("settings.json written to fake home"),
        )
        .expect("persisted settings parse");
        assert!(persisted.integrations.connectors.feishu.enabled);
        assert_eq!(
            persisted.storage.working_dir,
            std::path::PathBuf::from("."),
            "disk form keeps the relative working_dir, like update_config"
        );

        // ConfigChanged broadcast so Web clients refresh.
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.expect("global event");
                if event.kind == GlobalEventKind::ConfigChanged {
                    return event;
                }
            }
        })
        .await
        .expect("ConfigChanged broadcast");
        assert_eq!(event.data["connectors"], "feishu");
        assert_eq!(event.data["enabled"], true);

        // Reconcile ran: desired state mirrored, no task started (no creds).
        assert!(
            state
                .connectors
                .status_of("feishu")
                .await
                .expect("feishu status")
                .enabled
        );
        assert!(!state.connectors.is_running("feishu").await);

        // Disable round-trips too.
        let axum::Json(status) = put_connector(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
            axum::Json(PutConnectorRequest { enabled: false }),
        )
        .await
        .expect("PUT feishu disable");
        assert!(!status.enabled);
        assert!(
            !state
                .settings_handle
                .read()
                .expect("settings lock")
                .integrations
                .connectors
                .feishu
                .enabled
        );

        state.connectors.shutdown_all().await;
    }

    #[tokio::test]
    async fn audit_limit_defaults_to_20_and_caps_at_200() {
        let (state, _temp) = connector_test_state(|_| {}).await;
        let config_dir = state.app_state.paths.config_dir.clone();
        let audit = ConnectorAudit::new(&config_dir, "feishu");
        for i in 0..250 {
            audit
                .record(&InboundRecord {
                    received_at: chrono::Utc::now(),
                    user: format!("ou_{i}"),
                    chat: "oc_1".into(),
                    thread: None,
                    session_id: None,
                    status: AuditStatus::Accepted,
                    text_digest: digest("secret text"),
                })
                .await
                .expect("seed audit record");
        }

        // Default window.
        let axum::Json(body) = get_connector_audit(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
            audit_query(None),
        )
        .await
        .expect("audit default");
        assert_eq!(body.platform, "feishu");
        let records = body.records;
        assert_eq!(records.len(), 20, "default limit is 20");
        assert_eq!(records.first().unwrap().user, "ou_230");
        assert_eq!(records.last().unwrap().user, "ou_249");

        // Explicit limit is honored.
        let axum::Json(body) = get_connector_audit(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
            audit_query(Some(5)),
        )
        .await
        .expect("audit explicit limit");
        assert_eq!(body.records.len(), 5);

        // Above the cap: clamped to 200, never the full 250.
        let axum::Json(body) = get_connector_audit(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
            audit_query(Some(10_000)),
        )
        .await
        .expect("audit capped limit");
        assert_eq!(body.records.len(), 200, "limit is capped at 200");

        // Zero → empty (no rows), not an error.
        let axum::Json(body) = get_connector_audit(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
            audit_query(Some(0)),
        )
        .await
        .expect("audit zero limit");
        assert!(body.records.is_empty());

        state.connectors.shutdown_all().await;
    }

    #[tokio::test]
    async fn audit_for_platform_without_a_log_returns_an_empty_list() {
        let (state, _temp) = connector_test_state(|_| {}).await;
        let axum::Json(body) = get_connector_audit(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
            audit_query(Some(5)),
        )
        .await
        .expect("audit on empty log");
        assert!(body.records.is_empty());
        state.connectors.shutdown_all().await;
    }

    #[tokio::test]
    async fn get_connector_returns_the_manager_snapshot() {
        let (state, _temp) = connector_test_state(|settings| {
            settings.integrations.connectors.feishu.enabled = true;
        })
        .await;
        let axum::Json(status) = get_connector(
            axum::extract::State(state.clone()),
            axum::extract::Path("feishu".to_string()),
        )
        .await
        .expect("GET feishu");
        assert_eq!(status.platform, "feishu");
        assert!(status.enabled);
        assert!(!status.connected);
        assert_eq!(status.reconnects, 0);
        state.connectors.shutdown_all().await;
    }
}
