//! HTTP integration coverage for automation management and manual reruns.
//!
//! These tests use the real protected router on an ephemeral port. Run
//! execution targets an occupied session, so prompts use the existing queue
//! seam instead of contacting an LLM.

use chrono::Utc;
use reqwest::StatusCode;
use serde_json::{json, Value};
use wgenty_code::daemon::automations::model::{
    Automation, PermissionModeSetting, RunFlag, RunRecord, RunStatus,
};
use wgenty_code::daemon::run_loop::SessionRun;

use super::daemon_harness::{create_session, spawn_daemon_isolated, TestDaemon, TEST_TOKEN};

fn automations_url(daemon: &TestDaemon) -> String {
    format!("{}/automations", daemon.base)
}

async fn create_automation(daemon: &TestDaemon, body: &Value) -> Automation {
    let response = daemon
        .client
        .post(automations_url(daemon))
        .json(body)
        .send()
        .await
        .expect("create automation over HTTP");
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json().await.expect("created automation JSON")
}

#[tokio::test]
async fn rest_crud_defaults_list_envelope_and_patch_validation() {
    let daemon = spawn_daemon_isolated(|_| {}).await;
    let base = automations_url(&daemon);
    let created = create_automation(
        &daemon,
        &json!({
            "name": "integration-defaults",
            "when": {"kind": "now"},
            "prompt": "integration prompt",
            "target": {
                "kind": "workspace",
                "path": daemon._temp.path().display().to_string()
            },
            "precheck": {"cmd": "before", "timeout_secs": 1}
        }),
    )
    .await;
    assert!(!created.enabled, "enabled must default to false");
    assert_eq!(created.permission_mode, PermissionModeSetting::Propose);
    assert!(created.precheck.is_some());

    let response = daemon
        .client
        .get(&base)
        .send()
        .await
        .expect("list automations over HTTP");
    assert_eq!(response.status(), StatusCode::OK);
    let envelope: Value = response.json().await.expect("list envelope JSON");
    let automations = envelope["automations"]
        .as_array()
        .expect("list response must be an automations envelope");
    assert_eq!(automations.len(), 1);
    assert_eq!(automations[0]["id"], created.id);

    let single = format!("{base}/{}", created.id);
    let response = daemon
        .client
        .patch(&single)
        .json(&json!({"precheck": null}))
        .send()
        .await
        .expect("clear precheck over HTTP");
    assert_eq!(response.status(), StatusCode::OK);
    let cleared: Automation = response.json().await.expect("patched automation JSON");
    assert_eq!(cleared.precheck, None, "JSON null must clear precheck");

    let response = daemon
        .client
        .patch(&single)
        .json(&json!({"permission_mode": "yolo"}))
        .send()
        .await
        .expect("unconfirmed yolo patch over HTTP");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: Value = response.json().await.expect("validation error JSON");
    assert!(
        error["error"]
            .as_str()
            .is_some_and(|message| message.contains("allow_yolo")),
        "error should explain the same-request confirmation: {error}"
    );

    let response = daemon
        .client
        .get(&single)
        .send()
        .await
        .expect("get automation after rejected patch");
    assert_eq!(response.status(), StatusCode::OK);
    let unchanged: Automation = response.json().await.expect("automation JSON");
    assert_eq!(unchanged.permission_mode, PermissionModeSetting::Propose);
    assert_eq!(unchanged.precheck, None);

    for action in ["pause", "resume"] {
        let response = daemon
            .client
            .post(format!("{single}/{action}"))
            .send()
            .await
            .expect("automation state change over HTTP");
        assert_eq!(response.status(), StatusCode::OK, "POST {action}");
    }

    let response = daemon
        .client
        .delete(&single)
        .send()
        .await
        .expect("delete automation over HTTP");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = daemon
        .client
        .get(&single)
        .send()
        .await
        .expect("get deleted automation over HTTP");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn protected_router_rejects_missing_and_wrong_bearer_tokens() {
    let daemon = spawn_daemon_isolated(|_| {}).await;
    let client = reqwest::Client::new();

    for token in [None, Some("wrong-token")] {
        let mut request = client.get(automations_url(&daemon));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("authentication response");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "token={token:?}"
        );
    }

    let response = client
        .get(automations_url(&daemon))
        .bearer_auth(TEST_TOKEN)
        .send()
        .await
        .expect("authorized list response");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn http_run_and_static_rerun_route_preserve_audit_fields() {
    let daemon = spawn_daemon_isolated(|_| {}).await;
    let session_id = create_session(&daemon, "automation integration target").await;

    // This is the existing public runner seam: an occupied session accepts a
    // queued prompt without starting a model request. It keeps both HTTP runs
    // deterministic and entirely offline.
    daemon
        .state
        .session_runs
        .claim(
            &session_id,
            SessionRun {
                run_id: "integration-occupant".into(),
                cancel: tokio_util::sync::CancellationToken::new(),
                started_at: std::time::Instant::now(),
            },
        )
        .expect("occupy automation target session");

    let automation = create_automation(
        &daemon,
        &json!({
            "name": "integration-run",
            "when": {"kind": "now"},
            "prompt": "queued integration prompt",
            "target": {"kind": "session", "id": session_id}
        }),
    )
    .await;
    let base = automations_url(&daemon);
    let before = Utc::now();
    let response = daemon
        .client
        .post(format!("{base}/{}/run", automation.id))
        .send()
        .await
        .expect("manual run over HTTP");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let manual: RunRecord = response.json().await.expect("manual run JSON");
    let after = Utc::now();
    assert_eq!(manual.status, RunStatus::Running);
    assert_eq!(manual.flags, vec![RunFlag::Manual]);
    assert!(manual.scheduled_for >= before && manual.scheduled_for <= after);

    // Reuse the public RunLog state seam to finish the run as failed. No new
    // production endpoint or executor hook is needed for this fixture.
    let mut failed = manual.clone();
    failed.status = RunStatus::Failed;
    failed.finished_at = Some(Utc::now());
    daemon
        .state
        .automation_runs
        .append(&failed)
        .await
        .expect("record failed manual run");

    let response = daemon
        .client
        .post(format!("{base}/runs/{}/rerun", failed.run_id))
        .send()
        .await
        .expect("rerun through static HTTP route");
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "the static runs/:run_id/rerun route must not be captured by :id"
    );
    let rerun: RunRecord = response.json().await.expect("rerun JSON");
    assert_eq!(rerun.status, RunStatus::Running);
    assert_eq!(rerun.flags, vec![RunFlag::Rerun]);
    assert_ne!(rerun.run_id, failed.run_id);
    assert_eq!(rerun.automation_id, automation.id);
    assert_eq!(rerun.scheduled_for, failed.scheduled_for);

    let response = daemon
        .client
        .get(format!("{base}/{}/runs", automation.id))
        .send()
        .await
        .expect("run history over HTTP");
    assert_eq!(response.status(), StatusCode::OK);
    let history: Vec<RunRecord> = response.json().await.expect("run history JSON");
    assert!(history
        .iter()
        .any(|record| { record.run_id == failed.run_id && record.status == RunStatus::Failed }));
    assert!(history
        .iter()
        .any(|record| record.run_id == rerun.run_id && record.flags == vec![RunFlag::Rerun]));
}
