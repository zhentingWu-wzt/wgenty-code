//! HTTP integration coverage for automation management and manual reruns.
//!
//! These tests use the real protected router on an ephemeral port. Run
//! execution targets an occupied session, so prompts use the existing queue
//! seam instead of contacting an LLM.

use chrono::Utc;
use reqwest::StatusCode;
use serde_json::{json, Value};

#[tokio::test]
async fn automation_cli_create_resume_and_list_roundtrip() {
    let daemon = spawn_daemon_isolated(|_| {}).await;
    let mut out = Vec::new();
    execute_with_client(
        AutomationCommands::Create(sample_cli_create_args(
            "cli-standup",
            daemon._temp.path().display().to_string(),
        )),
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("CLI create through the real router");
    let create_output = String::from_utf8(out.clone()).expect("UTF-8 create output");
    assert!(
        create_output.contains("disabled") && create_output.contains("resume"),
        "create must explain how to enable the automation: {create_output}"
    );

    execute_with_client(
        AutomationCommands::Resume {
            id: "cli-standup".into(),
        },
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("CLI resume by unique name");
    out.clear();
    execute_with_client(
        AutomationCommands::List { json: false },
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("CLI list through the real router");
    let list_output = String::from_utf8(out).expect("UTF-8 list output");
    assert!(list_output.contains("ENABLED"), "{list_output}");
    assert!(list_output.contains("true"), "{list_output}");

    let list = daemon
        .client
        .get(automations_url(&daemon))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let row = list["automations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|value| value["name"] == "cli-standup")
        .expect("created automation");
    assert_eq!(row["enabled"], true);
    assert_eq!(row["when"]["expr"], "0 9 * * 1-5");
    assert_eq!(row["missed_run_grace_minutes"], 15);
}

#[tokio::test]
async fn automation_cli_resolves_exact_id_before_unique_name_and_rejects_ambiguity() {
    let daemon = spawn_daemon_isolated(|_| {}).await;
    let first = create_automation(
        &daemon,
        &json!({
            "name": "duplicate",
            "when": {"kind": "now"},
            "prompt": "first",
            "target": {"kind": "workspace", "path": "/tmp"}
        }),
    )
    .await;
    let second = create_automation(
        &daemon,
        &json!({
            "name": "duplicate",
            "when": {"kind": "now"},
            "prompt": "second",
            "target": {"kind": "workspace", "path": "/tmp"}
        }),
    )
    .await;
    let named_like_target_id = create_automation(
        &daemon,
        &json!({
            "name": first.id,
            "when": {"kind": "now"},
            "prompt": "name collides with another automation id",
            "target": {"kind": "workspace", "path": "/tmp"}
        }),
    )
    .await;

    let mut out = Vec::new();
    execute_with_client(
        AutomationCommands::Show {
            id: first.id.clone(),
            json: true,
        },
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("exact id wins even when names are ambiguous");
    let shown: Value = serde_json::from_slice(&out).expect("show --json");
    assert_eq!(shown["id"], first.id);
    out.clear();
    execute_with_client(
        AutomationCommands::Edit(EditAutomationArgs {
            id: first.id.clone(),
            prompt: Some("exact-id-won".into()),
            ..sample_cli_edit_args("unused")
        }),
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("an exact id must win over another automation's matching name");
    let renamed: Automation = daemon
        .client
        .get(format!("{}/{}", automations_url(&daemon), first.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let name_collision: Automation = daemon
        .client
        .get(format!(
            "{}/{}",
            automations_url(&daemon),
            named_like_target_id.id
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed.prompt, "exact-id-won");
    assert_eq!(name_collision.name, first.id);
    assert_eq!(
        name_collision.prompt,
        "name collides with another automation id"
    );

    for action in [
        AutomationCommands::Pause {
            id: "duplicate".into(),
        },
        AutomationCommands::Resume {
            id: "duplicate".into(),
        },
        AutomationCommands::Run {
            id: "duplicate".into(),
        },
        AutomationCommands::Remove {
            id: "duplicate".into(),
        },
        AutomationCommands::Runs {
            id: "duplicate".into(),
            limit: 2,
            json: true,
        },
        AutomationCommands::Edit(EditAutomationArgs {
            id: "duplicate".into(),
            name: Some("renamed".into()),
            cron: None,
            every: None,
            tz: None,
            prompt: None,
            project: None,
            workspace: None,
            session: None,
            worktree: false,
            no_worktree: false,
            session_policy: None,
            permission_mode: None,
            allow_yolo: false,
            precheck_cmd: None,
            precheck_timeout_secs: None,
            grace_minutes: None,
            report_to: None,
        }),
    ] {
        let error = execute_with_client(action, &daemon.client, daemon.base.clone(), &mut out)
            .await
            .expect_err("ambiguous name must be rejected before mutation");
        let message = format!("{error:#}");
        assert!(message.contains("ambiguous"), "{message}");
        assert!(message.contains("use id"), "{message}");
    }

    let error = execute_with_client(
        AutomationCommands::Pause {
            id: "does-not-exist".into(),
        },
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect_err("missing name must fail");
    assert!(format!("{error:#}").contains("not found"));
    let still_there = daemon
        .client
        .get(format!("{}/{}", automations_url(&daemon), second.id))
        .send()
        .await
        .unwrap();
    assert_eq!(still_there.status(), StatusCode::OK);
}

#[tokio::test]
async fn automation_cli_edit_preserves_repo_schedule_and_precheck_fields() {
    let daemon = spawn_daemon_isolated(|_| {}).await;
    let project = daemon._temp.path().display().to_string();
    let created = create_automation(
        &daemon,
        &json!({
            "name": "edit-preservation",
            "when": {"kind": "cron", "expr": "15 7 * * 1-5", "tz": "Asia/Shanghai"},
            "prompt": "preserve this prompt",
            "target": {"kind": "repo", "project": project, "worktree": false},
            "precheck": {"cmd": "before", "timeout_secs": 17},
            "missed_run_grace_minutes": 15
        }),
    )
    .await;
    let url = format!("{}/{}", automations_url(&daemon), created.id);
    let mut out = Vec::new();

    execute_with_client(
        AutomationCommands::Edit(EditAutomationArgs {
            id: created.id.clone(),
            precheck_cmd: Some("after".into()),
            ..sample_cli_edit_args("unused")
        }),
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("command-only precheck edit");
    execute_with_client(
        AutomationCommands::Edit(EditAutomationArgs {
            id: created.id.clone(),
            precheck_timeout_secs: Some(23),
            ..sample_cli_edit_args("unused")
        }),
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("timeout-only precheck edit");
    for (worktree, no_worktree) in [(true, false), (false, true)] {
        execute_with_client(
            AutomationCommands::Edit(EditAutomationArgs {
                id: created.id.clone(),
                worktree,
                no_worktree,
                ..sample_cli_edit_args("unused")
            }),
            &daemon.client,
            daemon.base.clone(),
            &mut out,
        )
        .await
        .expect("worktree-only edit");
        let after_flag: Automation = daemon
            .client
            .get(&url)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            serde_json::to_value(&after_flag.target).unwrap()["worktree"],
            worktree
        );
        assert_eq!(after_flag.when, created.when);
        assert_eq!(after_flag.precheck.as_ref().unwrap().cmd, "after");
        assert_eq!(after_flag.precheck.as_ref().unwrap().timeout_secs, 23);
    }

    let edited: Automation = daemon
        .client
        .get(&url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edited.prompt, "preserve this prompt");
    assert_eq!(edited.missed_run_grace_minutes, 15);
    let precheck = edited.precheck.as_ref().expect("edited precheck");
    assert_eq!(precheck.cmd, "after");
    assert_eq!(precheck.timeout_secs, 23);
    assert_eq!(edited.target, created.target);
    assert_eq!(edited.when, created.when);
}

#[tokio::test]
async fn automation_cli_edit_rejects_invalid_worktree_and_cleared_precheck_edits() {
    let daemon = spawn_daemon_isolated(|_| {}).await;
    let workspace = daemon._temp.path().display().to_string();
    let created = create_automation(
        &daemon,
        &json!({
            "name": "edit-errors",
            "when": {"kind": "now"},
            "prompt": "unchanged",
            "target": {"kind": "workspace", "path": workspace},
            "precheck": {"cmd": "before", "timeout_secs": 17}
        }),
    )
    .await;
    let mut out = Vec::new();
    for (worktree, no_worktree) in [(true, false), (false, true)] {
        let error = execute_with_client(
            AutomationCommands::Edit(EditAutomationArgs {
                id: created.id.clone(),
                worktree,
                no_worktree,
                ..sample_cli_edit_args("unused")
            }),
            &daemon.client,
            daemon.base.clone(),
            &mut out,
        )
        .await
        .expect_err("worktree flags on a workspace must be rejected");
        let message = format!("{error:#}");
        assert!(
            message.contains("worktree") && message.contains("repo"),
            "{message}"
        );
    }

    execute_with_client(
        AutomationCommands::Edit(EditAutomationArgs {
            id: created.id.clone(),
            precheck_cmd: Some(String::new()),
            ..sample_cli_edit_args("unused")
        }),
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect("clear precheck");
    let error = execute_with_client(
        AutomationCommands::Edit(EditAutomationArgs {
            id: created.id.clone(),
            precheck_timeout_secs: Some(23),
            ..sample_cli_edit_args("unused")
        }),
        &daemon.client,
        daemon.base.clone(),
        &mut out,
    )
    .await
    .expect_err("a timeout cannot be applied after clearing the precheck");
    assert!(format!("{error:#}").contains("--precheck-cmd"));
    let unchanged: Automation = daemon
        .client
        .get(format!("{}/{}", automations_url(&daemon), created.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unchanged.target, created.target);
    assert_eq!(unchanged.precheck, None);
}

fn sample_cli_edit_args(id: &str) -> EditAutomationArgs {
    EditAutomationArgs {
        id: id.into(),
        name: None,
        cron: None,
        every: None,
        tz: None,
        prompt: None,
        project: None,
        workspace: None,
        session: None,
        worktree: false,
        no_worktree: false,
        session_policy: None,
        permission_mode: None,
        allow_yolo: false,
        precheck_cmd: None,
        precheck_timeout_secs: None,
        grace_minutes: None,
        report_to: None,
    }
}

fn sample_cli_create_args(name: &str, project: String) -> CreateAutomationArgs {
    CreateAutomationArgs {
        name: name.into(),
        cron: None,
        every: Some("weekdays".into()),
        tz: Some("Asia/Shanghai".into()),
        prompt: "summarize the repository".into(),
        project: Some(project),
        workspace: None,
        session: None,
        worktree: true,
        no_worktree: false,
        session_policy: Some("reuse".into()),
        permission_mode: None,
        allow_yolo: false,
        precheck_cmd: None,
        precheck_timeout_secs: None,
        grace_minutes: Some(15),
        report_to: None,
    }
}
use wgenty_code::cli::automation_admin::{
    execute_with_client, AutomationCommands, CreateAutomationArgs, EditAutomationArgs,
};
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

    // The accepted Running row is appended asynchronously after the response.
    // Wait for it before writing Failed: RunLog is append-only and the last
    // row per run_id wins, so racing this fixture would overwrite Failed.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let current = daemon
                .state
                .automation_runs
                .get(&manual.run_id)
                .await
                .expect("read accepted running row");
            if current.is_some_and(|record| {
                record.status == RunStatus::Running && record.session_id.is_some()
            }) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("accepted Running audit row must be persisted");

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
        .any(|record| record.run_id == failed.run_id && record.status == RunStatus::Failed));
    assert!(history
        .iter()
        .any(|record| record.run_id == rerun.run_id && record.flags == vec![RunFlag::Rerun]));
}
