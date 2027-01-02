//! Integration coverage for connector startup + hot reconcile (Task 2.3).
//!
//! The first three tests drive the production startup path
//! (`DaemonState::start_connectors`) and assert on the manager's own status
//! snapshot plus the daemon's `/health` endpoint — no connector task may ever
//! reach the network here. The remaining tests cover the protected
//! `/api/v1/connectors*` endpoints and the `connector` CLI (Task 3.1).

use crate::daemon_harness::{spawn_daemon_isolated, TestDaemon, TEST_TOKEN};

/// Drain the global event bus until a `ConfigChanged` payload matches `pred`.
async fn wait_config_changed(
    rx: &mut tokio::sync::broadcast::Receiver<wgenty_code::daemon::global_events::GlobalEvent>,
    what: &str,
    mut pred: impl FnMut(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("no matching ConfigChanged event within 5s: {what}"))
            .expect("global event hub closed");
        if event.kind == wgenty_code::daemon::global_events::GlobalEventKind::ConfigChanged
            && pred(&event.data)
        {
            return event.data;
        }
    }
}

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

/// Boot an isolated daemon whose connector desired state has been reconciled
/// once (production always does this in `daemon::run` via `start_connectors`;
/// tests that stay hermetic await `reconcile_connectors` directly so no task
/// is spawned asynchronously).
async fn daemon_with_reconciled_connectors(
    configure: impl FnOnce(&mut wgenty_code::config::Settings),
) -> TestDaemon {
    let d = spawn_daemon_isolated(configure).await;
    d.state.reconcile_connectors().await;
    d
}

/// `WGENTY_HOME` is process-global and `Settings::config_path()` resolves
/// `$WGENTY_HOME/.wgenty-code/settings.json`. `spawn_daemon_isolated` injects
/// the daemon's own `config_dir` (`<temp>/.wgenty-code`) but never sets that
/// env var, so a PUT would otherwise read and rewrite the developer's real
/// `~/.wgenty-code/settings.json`. Pointing `WGENTY_HOME` at `<temp>` makes
/// the handler's disk path exactly the daemon's injected config dir.
struct WgentyHomeGuard {
    prev: Option<std::ffi::OsString>,
}

impl WgentyHomeGuard {
    fn for_daemon(d: &TestDaemon) -> Self {
        let home = d
            .config_dir
            .parent()
            .expect("config_dir has a parent")
            .to_path_buf();
        assert_eq!(
            home.join(".wgenty-code"),
            d.config_dir,
            "daemon config_dir must be $WGENTY_HOME/.wgenty-code"
        );
        let prev = std::env::var_os("WGENTY_HOME");
        std::env::set_var("WGENTY_HOME", &home);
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

#[tokio::test]
#[serial_test::serial]
async fn connectors_endpoints_require_bearer_and_put_enable_reconciles() {
    let d = daemon_with_reconciled_connectors(|settings| {
        settings.integrations.connectors.feishu.enabled = false;
    })
    .await;
    let _home = WgentyHomeGuard::for_daemon(&d);

    // No token → rejected by the protected router.
    let anon = reqwest::Client::new();
    let res = anon
        .get(format!("{}/connectors", d.base))
        .send()
        .await
        .unwrap();
    assert!(
        res.status().is_client_error(),
        "unauthenticated list must be rejected, got {}",
        res.status()
    );

    // List: a disabled connector is still visible.
    let list: serde_json::Value = d
        .client
        .get(format!("{}/connectors", d.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["connectors"][0]["platform"], "feishu");
    assert_eq!(list["connectors"][0]["enabled"], false);
    assert_eq!(list["connectors"][0]["connected"], false);

    // Single-connector read.
    let one: serde_json::Value = d
        .client
        .get(format!("{}/connectors/feishu", d.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(one["platform"], "feishu");
    assert_eq!(one["enabled"], false);

    // PUT enable: persists to disk, updates the live handle, reconciles and
    // broadcasts ConfigChanged. Credentials are unresolved in tests, so the
    // desired state flips while no task starts.
    let mut events = d.state.global_event_hub.subscribe();
    let put: serde_json::Value = d
        .client
        .put(format!("{}/connectors/feishu", d.base))
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put["enabled"], true);
    assert_eq!(put["connected"], false);
    assert!(
        d.state
            .settings_handle
            .read()
            .unwrap()
            .integrations
            .connectors
            .feishu
            .enabled,
        "live settings handle must flip with the PUT"
    );
    let broadcast = wait_config_changed(&mut events, "connector enabled", |data| {
        data["connectors"] == "feishu" && data["enabled"] == true
    })
    .await;
    assert_eq!(broadcast["connectors"], "feishu");
    assert!(
        !d.state.connectors.is_running("feishu").await,
        "unresolved credentials must never start a connector task"
    );

    // The PUT is durable: a fresh disk read (in the isolated home) sees it.
    let disk = wgenty_code::config::Settings::load_from_disk().expect("reload settings.json");
    assert!(disk.integrations.connectors.feishu.enabled);

    // Unknown platform → 404 on GET and PUT.
    let nope = d
        .client
        .get(format!("{}/connectors/slack", d.base))
        .send()
        .await
        .unwrap();
    assert_eq!(nope.status(), reqwest::StatusCode::NOT_FOUND);
    let nope = d
        .client
        .put(format!("{}/connectors/slack", d.base))
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(nope.status(), reqwest::StatusCode::NOT_FOUND);
    let nope = d
        .client
        .get(format!("{}/connectors/slack/audit", d.base))
        .send()
        .await
        .unwrap();
    assert_eq!(nope.status(), reqwest::StatusCode::NOT_FOUND);

    // Audit endpoint: an empty array rather than 404.
    let audit: serde_json::Value = d
        .client
        .get(format!("{}/connectors/feishu/audit?limit=5", d.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(audit["platform"], "feishu");
    assert!(audit["records"].as_array().unwrap().is_empty());

    // Disabling again must round-trip too.
    let put: serde_json::Value = d
        .client
        .put(format!("{}/connectors/feishu", d.base))
        .json(&serde_json::json!({"enabled": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put["enabled"], false);
    assert!(
        !d.state
            .settings_handle
            .read()
            .unwrap()
            .integrations
            .connectors
            .feishu
            .enabled
    );

    d.state.connectors.shutdown_all().await;
}

#[tokio::test]
#[serial_test::serial]
async fn connector_audit_endpoint_returns_seeded_records_newest_last() {
    let d = daemon_with_reconciled_connectors(|_| {}).await;
    let _home = WgentyHomeGuard::for_daemon(&d);

    // Seed the audit log the endpoint reads (`{config_dir}/connectors/...`).
    let audit = wgenty_code::daemon::connectors::audit::ConnectorAudit::new(
        &d.state.app_state.paths.config_dir,
        "feishu",
    );
    for i in 0..3 {
        audit
            .record(&wgenty_code::daemon::connectors::audit::InboundRecord {
                received_at: chrono::Utc::now(),
                user: format!("ou_{i}"),
                chat: "oc_1".into(),
                thread: None,
                session_id: None,
                status: wgenty_code::daemon::connectors::audit::AuditStatus::Accepted,
                text_digest: wgenty_code::daemon::connectors::audit::digest("hello"),
            })
            .await
            .unwrap();
    }

    let body: serde_json::Value = d
        .client
        .get(format!("{}/connectors/feishu/audit?limit=2", d.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let records = body["records"].as_array().unwrap();
    assert_eq!(records.len(), 2, "limit must be honored: {body}");
    assert_eq!(records[0]["user"], "ou_1");
    assert_eq!(records[1]["user"], "ou_2");
    assert!(
        body.to_string().contains("text_digest") && !body.to_string().contains("hello"),
        "audit rows carry a digest only, never the raw text: {body}"
    );

    // Omitted limit uses the default window, which still returns all 3 rows.
    let body: serde_json::Value = d
        .client
        .get(format!("{}/connectors/feishu/audit", d.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["records"].as_array().unwrap().len(), 3);

    d.state.connectors.shutdown_all().await;
}
#[tokio::test]
#[serial_test::serial]
async fn connector_cli_status_and_enable_roundtrip() {
    use wgenty_code::cli::connector_admin::{execute_with_client, ConnectorCommands};

    let d = daemon_with_reconciled_connectors(|settings| {
        settings.integrations.connectors.feishu.enabled = false;
    })
    .await;
    let _home = WgentyHomeGuard::for_daemon(&d);

    let mut out = Vec::new();
    execute_with_client(
        ConnectorCommands::Status {
            platform: None,
            json: false,
        },
        &d.client,
        d.base.clone(),
        TEST_TOKEN,
        &mut out,
    )
    .await
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("not enabled"), "status output: {text}");
    assert!(text.contains("feishu"), "status output: {text}");

    let mut out = Vec::new();
    execute_with_client(
        ConnectorCommands::Status {
            platform: Some("feishu".into()),
            json: false,
        },
        &d.client,
        d.base.clone(),
        TEST_TOKEN,
        &mut out,
    )
    .await
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.trim(), "feishu not enabled");

    let mut out = Vec::new();
    execute_with_client(
        ConnectorCommands::Enable {
            platform: "feishu".into(),
        },
        &d.client,
        d.base.clone(),
        TEST_TOKEN,
        &mut out,
    )
    .await
    .unwrap();
    assert!(
        String::from_utf8(out).unwrap().contains("feishu enabled"),
        "enable must report the new state"
    );

    let mut out = Vec::new();
    execute_with_client(
        ConnectorCommands::Status {
            platform: Some("feishu".into()),
            json: true,
        },
        &d.client,
        d.base.clone(),
        TEST_TOKEN,
        &mut out,
    )
    .await
    .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(status["enabled"], true);
    // Credentials are unresolved in tests → the connector stays in
    // "enabled but not connected" (i.e. connecting), never connected.
    assert_eq!(status["connected"], false);

    let mut out = Vec::new();
    execute_with_client(
        ConnectorCommands::Status {
            platform: Some("feishu".into()),
            json: false,
        },
        &d.client,
        d.base.clone(),
        TEST_TOKEN,
        &mut out,
    )
    .await
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap().trim(),
        "feishu connecting",
        "enabled && !connected renders as connecting"
    );

    let mut out = Vec::new();
    execute_with_client(
        ConnectorCommands::Disable {
            platform: "feishu".into(),
        },
        &d.client,
        d.base.clone(),
        TEST_TOKEN,
        &mut out,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("feishu disabled"));

    // Unknown platform → non-2xx → Err.
    assert!(execute_with_client(
        ConnectorCommands::Enable {
            platform: "slack".into()
        },
        &d.client,
        d.base.clone(),
        TEST_TOKEN,
        &mut Vec::new()
    )
    .await
    .is_err());

    d.state.connectors.shutdown_all().await;
}

// ── connector-created sessions are ordinary daemon sessions (Task 3.3) ──────

/// delta spec `daemon-session-orchestration`「connector session 可被现有客户端打开」:
/// a connector-created session must be readable through the pre-existing HTTP
/// surface (session detail, event stream, session list) and must carry the
/// connector origin metadata both clients turn into their origin badge.
///
/// The turn is driven through the *queue* path — a pre-claimed run slot makes
/// `handle_inbound` enqueue instead of spawning a model turn — so the test
/// stays hermetic: no loopback LLM stub and no network.
#[tokio::test]
async fn connector_created_session_is_listable_with_origin_metadata() {
    use wgenty_code::daemon::connectors::context::{InboundMessage, InboundOutcome};
    use wgenty_code::daemon::connectors::session_map::SessionMap;

    // Admission is allowlist-driven: an empty `allow_users` rejects everything.
    let d = spawn_daemon_isolated(|settings| {
        settings.integrations.connectors.feishu.allow_users = vec!["ou_alice".into()];
    })
    .await;
    let ctx = wgenty_code::daemon::connectors::build_context("feishu", &d.state)
        .expect("feishu connector context");

    let message = |text: &str| InboundMessage {
        platform: "feishu".into(),
        user_id: "ou_alice".into(),
        user_name: "alice".into(),
        chat_id: "oc_1234567890".into(),
        thread_id: None,
        text: text.into(),
        mentions_bot: false,
        is_group: false,
        message_id: Some("om_1".into()),
    };

    // 1) `/new` creates the daemon session and persists the chat mapping.
    let created = ctx.handle_inbound(message("/new")).await;
    assert_eq!(created, InboundOutcome::CommandHandled);
    let key = SessionMap::key("feishu", "oc_1234567890", None);
    let mapped = ctx.sessions.get(&key).await.expect("session mapping");

    // 2) Occupying the session's run slot sends the next inbound down the queue
    //    path: deterministic, and no model call leaves the machine.
    d.state
        .session_runs
        .claim(
            &mapped.session_id,
            wgenty_code::daemon::run_loop::SessionRun {
                run_id: "blocker-run".into(),
                cancel: tokio_util::sync::CancellationToken::new(),
                started_at: std::time::Instant::now(),
            },
        )
        .expect("claim the run slot");
    assert_eq!(
        ctx.handle_inbound(message("修复登录 bug")).await,
        InboundOutcome::Queued
    );

    // Existing client path #1: session detail carries the origin metadata the
    // Web/TUI badges decode (`origin = "connector:<platform>"`, `connector_chat`).
    let resp: serde_json::Value = d
        .client
        .get(format!("{}/sessions/{}", d.base, mapped.session_id))
        .send()
        .await
        .expect("GET session")
        .json()
        .await
        .expect("session json");
    assert_eq!(resp["metadata"]["origin"], "connector:feishu");
    assert_eq!(resp["metadata"]["connector_chat"], "oc_1234567890");
    assert!(
        resp["metadata"].get("automation_name").is_none(),
        "a connector origin must never be written into the automation branch: {resp}"
    );
    // The badge label equals the connector's own session name: platform + the
    // last 8 characters of the chat id.
    assert_eq!(resp["name"], "Feishu · 34567890");

    // Existing client path #2: the event stream opens (200, not 404).
    let events = d
        .client
        .get(format!(
            "{}/sessions/{}/events?after=0",
            d.base, mapped.session_id
        ))
        .send()
        .await
        .expect("GET session events");
    assert!(
        events.status().is_success(),
        "session events must be readable, got {}",
        events.status()
    );

    // Existing client path #3: the session is listed, so it appears in the
    // client's session panel like any other session.
    let listed: serde_json::Value = d
        .client
        .get(format!("{}/sessions", d.base))
        .send()
        .await
        .expect("GET sessions")
        .json()
        .await
        .expect("sessions json");
    let rows = listed.as_array().expect("session list is an array");
    assert!(
        rows.iter()
            .any(|row| row["id"] == mapped.session_id.as_str()),
        "connector session must appear in the session list: {listed}"
    );

    d.state.connectors.shutdown_all().await;
}

// ── /mode end-to-end through build_context (tasks.md 4.3) ────────────────────

/// delta spec `im-connector-framework`「Permission mode slash command is
/// admin-gated」 + `feishu-connector`「Admin users gate permission mode
/// changes」: the real `build_context` must build the `IdentityMap` from
/// `admin_users`, and `/mode` must funnel into `set_session_mode_internal` so
/// `state.effective_permission` reflects the switch.
#[tokio::test]
async fn mode_command_switches_permission_mode_only_for_configured_admins() {
    use wgenty_code::config::RootPermissionMode as M;
    use wgenty_code::daemon::connectors::context::{InboundMessage, InboundOutcome};
    use wgenty_code::daemon::connectors::session_map::SessionMap;

    let d = spawn_daemon_isolated(|settings| {
        let feishu = &mut settings.integrations.connectors.feishu;
        feishu.allow_users = vec!["ou_alice".into(), "ou_bob".into()];
        // 只有 ou_alice 是管理员；ou_bob 在白名单内但不是。
        feishu.admin_users = vec!["ou_alice".into()];
    })
    .await;
    let ctx = wgenty_code::daemon::connectors::build_context("feishu", &d.state)
        .expect("feishu connector context");

    let message = |user: &str, text: &str| InboundMessage {
        platform: "feishu".into(),
        user_id: user.into(),
        user_name: user.into(),
        chat_id: "oc_1234567890".into(),
        thread_id: None,
        text: text.into(),
        mentions_bot: false,
        is_group: false,
        message_id: Some("om_1".into()),
    };

    // 1) `/new` 建会话并写入映射（归属者 = ou_alice）。
    assert_eq!(
        ctx.handle_inbound(message("ou_alice", "/new")).await,
        InboundOutcome::CommandHandled
    );
    let key = SessionMap::key("feishu", "oc_1234567890", None);
    let mapped = ctx.sessions.get(&key).await.expect("session mapping");
    let sid = mapped.session_id.clone();
    assert_eq!(
        mapped.requested_by.as_deref(),
        Some("ou_alice"),
        "建会话时必须记下归属者（--all 依赖它）"
    );
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::Propose,
        "connector 建的会话初始为 Propose"
    );

    // 2) 白名单内但非管理员：拒绝，模式不变。
    assert_eq!(
        ctx.handle_inbound(message("ou_bob", "/mode accept_edits"))
            .await,
        InboundOutcome::CommandHandled
    );
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::Propose,
        "非管理员不得切换模式"
    );

    // 3) 管理员：切换生效。
    assert_eq!(
        ctx.handle_inbound(message("ou_alice", "/mode accept_edits"))
            .await,
        InboundOutcome::CommandHandled
    );
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::AcceptEdits
    );

    // 4) yolo 需 --confirm：先拒绝，再生效。
    ctx.handle_inbound(message("ou_alice", "/mode yolo")).await;
    assert_eq!(
        d.state.effective_permission(&sid).await.root_mode,
        M::AcceptEdits,
        "缺 --confirm 不得切到 yolo"
    );
    ctx.handle_inbound(message("ou_alice", "/mode yolo --confirm"))
        .await;
    assert_eq!(d.state.effective_permission(&sid).await.root_mode, M::Yolo);

    // 5) `/status` 反映当前模式。
    ctx.handle_inbound(message("ou_alice", "/status")).await;
    // （回复 sink 未在此用例安装，故只断言持久化状态。）

    d.state.connectors.shutdown_all().await;
}
