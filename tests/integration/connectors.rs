//! Integration coverage for connector startup + hot reconcile (Task 2.3).
//!
//! The HTTP `/api/v1/connectors` endpoint lands with Task 3.1, so these tests
//! drive the production startup path (`DaemonState::start_connectors`) and
//! assert on the manager's own status snapshot plus the daemon's `/health`
//! endpoint — no connector task may ever reach the network here.

use crate::daemon_harness::spawn_daemon_isolated;

/// Poll the manager's status until `pred` holds. `start_connectors` spawns the
/// reconcile, so the desired state shows up a few polls later.
async fn wait_status(
    state: &std::sync::Arc<wgenty_code::daemon::state::DaemonState>,
    what: &str,
    mut pred: impl FnMut(&[wgenty_code::daemon::connectors::ConnectorStatus]) -> bool,
) -> Vec<wgenty_code::daemon::connectors::ConnectorStatus> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = state.connectors.status().await;
        if pred(&status) {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "condition not met within 5s: {what} (status = {status:?})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn disabled_connector_creates_no_task_and_status_is_visible() {
    let d = spawn_daemon_isolated(|settings| {
        settings.integrations.connectors.feishu.enabled = false;
    })
    .await;
    d.state.start_connectors();
    // start_connectors is idempotent: a second call must not double-start.
    d.state.start_connectors();

    let status = wait_status(&d.state, "feishu appears in status", |s| {
        s.iter().any(|entry| entry.platform == "feishu")
    })
    .await;
    assert_eq!(status.len(), 1, "one status entry per platform");
    assert_eq!(status[0].platform, "feishu");
    assert!(!status[0].enabled);
    assert!(!status[0].connected);
    assert!(status[0].last_error.is_none());
    assert!(!d.state.connectors.is_running("feishu").await);

    d.state.connectors.shutdown_all().await;
}

#[tokio::test]
async fn enabled_with_missing_credentials_warns_and_daemon_stays_healthy() {
    let d = spawn_daemon_isolated(|settings| {
        let feishu = &mut settings.integrations.connectors.feishu;
        feishu.enabled = true;
        feishu.app_id_ref = Some("env:WGENTY_TEST_MISSING_APP_ID".into());
        feishu.app_secret_ref = Some("env:WGENTY_TEST_MISSING_SECRET".into());
    })
    .await;

    d.state.start_connectors();
    let status = wait_status(&d.state, "feishu reported enabled", |s| {
        s.iter()
            .any(|entry| entry.platform == "feishu" && entry.enabled)
    })
    .await;
    assert!(
        status[0].enabled,
        "desired state must be mirrored even when unresolved"
    );
    assert!(!status[0].connected);
    assert!(
        status[0].last_error.is_none(),
        "missing credentials must not surface as a runtime error"
    );
    assert!(
        !d.state.connectors.is_running("feishu").await,
        "unresolved credentials must never start a connector task"
    );

    let health: serde_json::Value = d
        .client
        .get(format!("{}/health", d.base))
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["status"], "ok");

    d.state.connectors.shutdown_all().await;
}

/// Hot reload: flipping `enabled` in the live settings handle + reconciling
/// must be reflected in the exported status (the CLI/Web views read this).
#[tokio::test]
async fn hot_reconcile_tracks_the_live_enabled_flag() {
    let d = spawn_daemon_isolated(|_| {}).await;
    d.state.start_connectors();
    wait_status(&d.state, "initial reconcile landed", |s| {
        s.iter().any(|entry| entry.platform == "feishu")
    })
    .await;
    assert!(
        !d.state
            .connectors
            .status_of("feishu")
            .await
            .unwrap()
            .enabled
    );

    {
        let mut settings = d
            .state
            .settings_handle
            .read()
            .expect("settings lock")
            .clone();
        settings.integrations.connectors.feishu.enabled = true;
        *d.state.settings_handle.write().expect("settings lock") = settings;
    }
    d.state.reconcile_connectors().await;
    d.state.reconcile_connectors().await; // idempotent
    assert!(
        d.state
            .connectors
            .status_of("feishu")
            .await
            .unwrap()
            .enabled
    );
    assert!(
        !d.state.connectors.is_running("feishu").await,
        "credentials are missing in this test → no task may be spawned"
    );

    {
        let mut settings = d
            .state
            .settings_handle
            .read()
            .expect("settings lock")
            .clone();
        settings.integrations.connectors.feishu.enabled = false;
        *d.state.settings_handle.write().expect("settings lock") = settings;
    }
    d.state.reconcile_connectors().await;
    assert!(
        !d.state
            .connectors
            .status_of("feishu")
            .await
            .unwrap()
            .enabled
    );

    d.state.connectors.shutdown_all().await;
}
