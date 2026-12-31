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

// ── End-to-end acceptance (Task 15 / OpenSpec tasks 6.1) ───────────────────
//
// Everything in this module drives the *production* path end to end:
//
//   CLI (`automation_admin`) → protected HTTP router → `AutomationStore` /
//   `RunLog` on disk → `Scheduler::tick_at` → runner (precheck / worktree /
//   session / permission mode / `post_run`) → the real daemon run loop → the
//   run's terminal session event → run history + global events.
//
// The only stand-in is the LLM endpoint: a loopback axum stub that answers a
// one-chunk SSE stream finishing with `finish_reason: "stop"`, so the turn
// ends with a genuine `TurnDone` published by the real run loop (no real
// network, no injected runner spy, no faked terminal event).
//
// The production minute loop is stopped right after its real startup tick and
// each later tick is driven at an exact instant through the same public
// `Scheduler::tick_at` entry the loop itself calls — that removes the "wait
// for the next minute boundary" flakiness without bypassing scheduling logic.
mod e2e {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chrono::{DateTime, Duration as ChronoDuration, Timelike, Utc};
    use wgenty_code::daemon::automations::scheduler::Scheduler;
    use wgenty_code::daemon::routes;
    use wgenty_code::daemon::run_loop::SessionRun;
    use wgenty_code::daemon::state::DaemonState;
    use wgenty_code::state::AppState;

    use super::super::daemon_harness::{create_session, spawn_daemon_isolated, TestDaemon};

    /// Print one auditable JSON snapshot per end-to-end step.
    macro_rules! step {
        ($label:expr, $value:expr) => {
            eprintln!(
                "[e2e] {} {}",
                $label,
                serde_json::to_string(&$value).expect("step snapshot is serializable")
            )
        };
    }

    // ── loopback LLM stub ────────────────────────────────────────────────

    #[derive(Clone)]
    struct StubLlm {
        calls: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<serde_json::Value>>>,
        /// `host:port` the stub is listening on (set once bound).
        address: Arc<Mutex<String>>,
    }

    impl StubLlm {
        fn new() -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                requests: Arc::new(Mutex::new(Vec::new())),
                address: Arc::new(Mutex::new(String::new())),
            }
        }

        fn address(&self) -> String {
            self.address.lock().expect("stub address lock").clone()
        }

        fn set_address(&self, address: String) {
            *self.address.lock().expect("stub address lock") = address;
        }

        fn record(&self, body: &serde_json::Value) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests
                .lock()
                .expect("stub request lock")
                .push(body.clone());
        }

        /// User-role messages the model actually received, in call order.
        fn user_messages(&self) -> Vec<String> {
            let mut out = Vec::new();
            for request in self.requests.lock().expect("stub request lock").iter() {
                let Some(messages) = request["messages"].as_array() else {
                    continue;
                };
                for message in messages {
                    if message["role"] == "user" {
                        if let Some(content) = message["content"].as_str() {
                            out.push(content.to_string());
                        }
                    }
                }
            }
            out
        }
    }

    async fn stub_chat(
        axum::extract::State(stub): axum::extract::State<StubLlm>,
        axum::Json(body): axum::Json<serde_json::Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        stub.record(&body);
        if !body
            .get("stream")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            return axum::Json(json!({
                "id": "e2e-resp",
                "object": "chat.completion",
                "created": 0,
                "model": "e2e-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "e2e done"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }))
            .into_response();
        }
        let sse = concat!(
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"e2e-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"e2e done\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"e2e-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        ([("content-type", "text/event-stream")], sse.to_string()).into_response()
    }

    /// Boot the real router over an isolated tempdir daemon whose active model
    /// points at the loopback stub, then stop the production minute loop.
    async fn spawn_e2e_daemon() -> (TestDaemon, StubLlm) {
        let stub = StubLlm::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub LLM");
        let address = listener.local_addr().expect("stub LLM address");
        stub.set_address(address.to_string());
        let router = axum::Router::new()
            .route("/v1/chat/completions", axum::routing::post(stub_chat))
            .with_state(stub.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let daemon = spawn_daemon_isolated(|settings| {
            settings.models.main.name = "e2e-model".to_string();
            settings.models.main.base_url = Some(format!("http://{address}/v1"));
            settings.models.main.api_key = Some("test-key".to_string());
            settings.models.main.provider = Some("openai".to_string());
            settings.models.transport.max_tokens = 100;
            settings.models.transport.streaming = true;
        })
        .await;
        // `create_routers` starts the real minute loop and its startup tick has
        // already run by now. The permit below makes the loop return on its
        // next wait; every later tick is driven explicitly at an exact instant.
        daemon.state.shutdown_notify.notify_one();
        (daemon, stub)
    }

    // ── small helpers over the real surfaces ─────────────────────────────

    async fn cli(daemon: &TestDaemon, action: AutomationCommands) -> String {
        let mut out = Vec::new();
        execute_with_client(action, &daemon.client, daemon.base.clone(), &mut out)
            .await
            .expect("CLI command through the real router");
        String::from_utf8(out).expect("UTF-8 CLI output")
    }

    async fn automations(daemon: &TestDaemon) -> Vec<Value> {
        let envelope: Value = daemon
            .client
            .get(automations_url(daemon))
            .send()
            .await
            .expect("GET /automations")
            .json()
            .await
            .expect("automations envelope");
        envelope["automations"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    async fn automation_named(daemon: &TestDaemon, name: &str) -> Value {
        automations(daemon)
            .await
            .into_iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("automation {name} must exist"))
    }

    async fn http_runs(daemon: &TestDaemon, id: &str) -> Vec<RunRecord> {
        let response = daemon
            .client
            .get(format!("{}/{}/runs?limit=200", automations_url(daemon), id))
            .send()
            .await
            .expect("GET runs");
        assert_eq!(response.status(), StatusCode::OK, "runs endpoint");
        response.json().await.expect("runs JSON")
    }

    async fn latest_run(daemon: &TestDaemon, id: &str, run_id: &str) -> RunRecord {
        http_runs(daemon, id)
            .await
            .into_iter()
            .find(|record| record.run_id == run_id)
            .unwrap_or_else(|| panic!("run {run_id} must be in the history"))
    }

    /// Poll the HTTP run history until `run_id` reaches a terminal status.
    async fn wait_terminal(daemon: &TestDaemon, id: &str, run_id: &str) -> RunRecord {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let record = latest_run(daemon, id, run_id).await;
                if record.status != RunStatus::Running {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("run {run_id} must reach a terminal status"))
    }

    /// Poll the run history until the accepted `Running` row carries the
    /// session id prepared by the runner.
    async fn wait_for_session(daemon: &TestDaemon, id: &str, run_id: &str) -> RunRecord {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let record = latest_run(daemon, id, run_id).await;
                if record.session_id.is_some() {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("run {run_id} must bind a session"))
    }

    fn next_minute_boundary() -> DateTime<Utc> {
        (Utc::now() + ChronoDuration::minutes(1))
            .with_second(0)
            .expect("second zero")
            .with_nanosecond(0)
            .expect("nanosecond zero")
    }

    /// The exact entry point the production minute loop calls.
    async fn tick_at(daemon: &TestDaemon, now: DateTime<Utc>) -> usize {
        Scheduler::new(daemon.state.clone())
            .tick_at(now)
            .await
            .expect("scheduler tick")
    }

    fn init_git_repo(root: &std::path::Path) {
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("spawn git");
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "e2e@example.invalid"]);
        git(&["config", "user.name", "E2E"]);
        std::fs::write(root.join("tracked.txt"), "initial\n").expect("write tracked file");
        git(&["add", "tracked.txt"]);
        git(&["commit", "-m", "initial"]);
    }

    async fn register_project(daemon: &TestDaemon, path: &std::path::Path) {
        let response = daemon
            .client
            .post(format!("{}/projects", daemon.base))
            .json(&json!({"path": path.display().to_string()}))
            .send()
            .await
            .expect("POST /projects");
        assert_eq!(response.status(), StatusCode::CREATED, "register project");
    }

    #[cfg(unix)]
    fn assert_mode_0600(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()))
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "{} must be 0600", path.display());
    }

    #[cfg(not(unix))]
    fn assert_mode_0600(_path: &std::path::Path) {}

    fn create_args(name: &str) -> CreateAutomationArgs {
        CreateAutomationArgs {
            name: name.into(),
            cron: None,
            every: Some("weekdays".into()),
            tz: Some("Asia/Shanghai".into()),
            prompt: "summarize the repository".into(),
            project: None,
            workspace: None,
            session: None,
            worktree: true,
            no_worktree: false,
            session_policy: Some("fresh".into()),
            permission_mode: None,
            allow_yolo: false,
            precheck_cmd: None,
            precheck_timeout_secs: None,
            grace_minutes: Some(15),
            report_to: None,
        }
    }

    // ── the headline end-to-end acceptance ───────────────────────────────
    //
    // CLI create (disabled) → resume → real cron tick → run → worktree branch
    // → automation session in Propose mode → real TurnDone published by the
    // daemon run loop → `succeeded` with finished_at → restart dedup → pause
    // stops further runs → delete keeps the run history.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automation_end_to_end_create_resume_run_pause() {
        let (daemon, llm) = spawn_e2e_daemon().await;

        // A registered git project: the automation's `Repo { worktree: true }`
        // target creates a real branch worktree inside it.
        let repo = daemon._temp.path().join("standup-repo");
        std::fs::create_dir_all(&repo).expect("repo dir");
        init_git_repo(&repo);
        register_project(&daemon, &repo).await;

        // Step 1 — CLI create over the real router: disabled by default.
        let mut args = create_args("standup");
        args.project = Some(repo.display().to_string());
        let create_output = cli(&daemon, AutomationCommands::Create(args)).await;
        assert!(
            create_output.contains("disabled") && create_output.contains("resume"),
            "create must explain the safe default: {create_output}"
        );
        let created = automation_named(&daemon, "standup").await;
        let automation_id = created["id"].as_str().expect("automation id").to_string();
        assert_eq!(created["enabled"], false, "new automations are disabled");
        assert_eq!(
            created["permission_mode"], "propose",
            "unattended runs default to Propose"
        );
        assert_eq!(created["when"]["expr"], "0 9 * * 1-5");
        assert_eq!(created["when"]["tz"], "Asia/Shanghai");
        assert_eq!(created["target"]["worktree"], true);
        step!(
            "create",
            json!({
                "id": automation_id,
                "enabled": created["enabled"],
                "permission_mode": created["permission_mode"],
                "when": created["when"],
                "target": created["target"],
            })
        );

        // The disabled automation's own cron time does not fire.
        let weekday_0900_shanghai = created["when"]["expr"]
            .as_str()
            .map(|expr| {
                wgenty_code::daemon::automations::model::CronSpec::parse(
                    expr,
                    created["when"]["tz"].as_str().unwrap(),
                )
                .expect("validated cron")
                .next_after(
                    Utc::now()
                        - ChronoDuration::minutes(
                            (Utc::now().hour() as i64 * 60) + Utc::now().minute() as i64,
                        ),
                )
                .expect("next firing")
            })
            .expect("cron expr");
        assert_eq!(
            tick_at(&daemon, weekday_0900_shanghai).await,
            0,
            "a disabled automation must never fire"
        );

        // Step 2 — CLI resume enables it.
        let resume_output = cli(
            &daemon,
            AutomationCommands::Resume {
                id: "standup".into(),
            },
        )
        .await;
        assert!(
            resume_output.contains(&automation_id),
            "resume names the resolved definition: {resume_output}"
        );
        assert!(resume_output.contains("Resume"), "{resume_output}");
        let resumed = automation_named(&daemon, "standup").await;
        assert_eq!(resumed["enabled"], true);
        step!("resume", json!({"enabled": resumed["enabled"]}));

        // Step 3 — bring the schedule due within the test: `* * * * *`.
        let patched: Value = daemon
            .client
            .patch(format!("{}/{}", automations_url(&daemon), automation_id))
            .json(&json!({"when": {"kind": "cron", "expr": "* * * * *", "tz": "Asia/Shanghai"}}))
            .send()
            .await
            .expect("PATCH cron")
            .json()
            .await
            .expect("PATCH JSON");
        assert_eq!(patched["when"]["expr"], "* * * * *");

        // Step 4 — one real scheduler tick at an exact due instant.
        let due = next_minute_boundary();
        let started = tick_at(&daemon, due).await;
        assert_eq!(started, 1, "the enabled cron must start exactly one run");
        let runs = http_runs(&daemon, &automation_id).await;
        assert_eq!(runs.len(), 1, "one running row per due instant");
        let run = runs[0].clone();
        assert_eq!(run.scheduled_for, due);
        assert_eq!(run.status, RunStatus::Running);
        step!(
            "tick",
            json!({"started": started, "run_id": run.run_id, "scheduled_for": run.scheduled_for})
        );

        // The runner binds the worktree-ci, session and mode before the turn.
        let bound = wait_for_session(&daemon, &automation_id, &run.run_id).await;
        let session_id = bound.session_id.clone().expect("session id");
        let expected_branch = format!("automation/{automation_id}/{}", run.run_id);
        let bound_session: Value = daemon
            .client
            .get(format!("{}/sessions/{session_id}", daemon.base))
            .send()
            .await
            .expect("GET session")
            .json()
            .await
            .expect("session JSON");
        assert_eq!(
            bound_session["metadata"]["origin"], "automation",
            "automation sessions carry origin metadata"
        );
        assert_eq!(bound_session["metadata"]["automation_id"], automation_id);
        assert_eq!(bound_session["metadata"]["automation_name"], "standup");
        assert_eq!(
            bound_session["metadata"]["triggered_at"],
            json!(due.to_rfc3339()),
            "triggered_at is the cron due instant"
        );
        assert_eq!(
            bound_session["worktree"]["branch"], expected_branch,
            "worktree branch is automation/<id>/<daemon run id>"
        );
        let worktree_path = bound_session["worktree"]["path"]
            .as_str()
            .expect("bound worktree path")
            .to_string();
        assert!(
            std::path::Path::new(&worktree_path).is_dir(),
            "the worktree directory exists: {worktree_path}"
        );
        let canonical_repo = repo.canonicalize().expect("canonical repo root");
        assert!(
            std::path::Path::new(&worktree_path).starts_with(&canonical_repo),
            "the worktree lives inside the target project: {worktree_path} vs {canonical_repo:?}"
        );
        step!(
            "target",
            json!({
                "session_id": session_id,
                "worktree": bound_session["worktree"],
                "metadata": bound_session["metadata"],
            })
        );

        // Propose: the exposed mode endpoint and the trusted in-process view
        // both report the unattended default.
        let mode: Value = daemon
            .client
            .get(format!(
                "{}/permission-mode?session_id={session_id}",
                daemon.base
            ))
            .send()
            .await
            .expect("GET permission-mode")
            .json()
            .await
            .expect("permission-mode JSON");
        assert_eq!(mode["mode"], "propose", "run session is Propose");
        assert_eq!(mode["effective_mode"], "propose");
        assert_eq!(mode["is_override"], true);
        let (_, in_process) = daemon
            .state
            .resolve_session(&session_id)
            .await
            .expect("session resolves");
        assert_eq!(
            in_process.permission_override.expect("override").root_mode,
            wgenty_code::config::RootPermissionMode::Propose
        );
        step!("permission", mode);

        // Step 5 — the real run loop calls the (stub) model and publishes a
        // genuine TurnDone; the watcher turns it into `succeeded`.
        let done = wait_terminal(&daemon, &automation_id, &run.run_id).await;
        assert_eq!(done.status, RunStatus::Succeeded);
        assert!(done.finished_at.is_some(), "finished_at is stamped");
        assert_eq!(done.session_id.as_deref(), Some(session_id.as_str()));
        assert_eq!(done.worktree_path.as_deref(), Some(worktree_path.as_str()));
        assert!(done.flags.is_empty(), "no audit flags on a plain run");
        assert!(
            llm.calls.load(Ordering::SeqCst) >= 1,
            "the automation prompt went through the real model path"
        );
        assert!(
            llm.user_messages()
                .iter()
                .any(|message| message.contains("summarize the repository")),
            "the automation prompt reached the model: {:?}",
            llm.user_messages()
        );
        step!(
            "completed",
            json!({
                "run_id": done.run_id,
                "status": done.status,
                "finished_at": done.finished_at,
                "flags": done.flags,
                "llm_calls": llm.calls.load(Ordering::SeqCst),
            })
        );

        // Step 6 — restart dedup: a brand-new scheduler (fresh process-local
        // state) over the same persisted history must not repeat this due.
        assert!(
            daemon
                .state
                .automation_runs
                .dedup_set()
                .await
                .expect("dedup set")
                .contains(&(automation_id.clone(), due)),
            "the fired due instant is part of the durable dedup window"
        );
        let restarted = Scheduler::new(daemon.state.clone());
        assert_eq!(
            restarted
                .tick_at(due)
                .await
                .expect("restarted scheduler tick"),
            0,
            "a restarted scheduler must not re-fire an already-persisted due instant"
        );
        assert_eq!(
            http_runs(&daemon, &automation_id).await.len(),
            1,
            "history still holds exactly one run after the restart tick"
        );
        step!("restart_dedup", json!({"started": 0, "runs": 1}));

        // Step 7 — pause: the next due instant produces nothing.
        cli(
            &daemon,
            AutomationCommands::Pause {
                id: automation_id.clone(),
            },
        )
        .await;
        assert_eq!(automation_named(&daemon, "standup").await["enabled"], false);
        let later = due + ChronoDuration::minutes(1);
        assert_eq!(
            tick_at(&daemon, later).await,
            0,
            "a paused automation must not fire"
        );
        assert_eq!(
            http_runs(&daemon, &automation_id).await.len(),
            1,
            "no run was added after pause"
        );
        step!("paused", json!({"started": 0, "runs": 1}));

        // Step 8 — delete removes the definition but keeps the run history.
        cli(
            &daemon,
            AutomationCommands::Remove {
                id: automation_id.clone(),
            },
        )
        .await;
        let gone = daemon
            .client
            .get(format!("{}/{}", automations_url(&daemon), automation_id))
            .send()
            .await
            .expect("GET deleted automation");
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
        let runs_endpoint = daemon
            .client
            .get(format!(
                "{}/{}/runs",
                automations_url(&daemon),
                automation_id
            ))
            .send()
            .await
            .expect("GET deleted runs");
        assert_eq!(
            runs_endpoint.status(),
            StatusCode::NOT_FOUND,
            "runs for a removed definition are not exposed"
        );
        let retained = daemon
            .state
            .automation_runs
            .recent(&automation_id, 50)
            .await
            .expect("run history");
        assert_eq!(retained.len(), 1, "delete keeps the run history");
        assert_eq!(retained[0].run_id, run.run_id);
        assert_eq!(retained[0].status, RunStatus::Succeeded);
        let definitions = std::fs::read_to_string(daemon.config_dir.join("automations.json"))
            .expect("definitions file");
        assert!(
            !definitions.contains(&automation_id),
            "the definition is gone from disk"
        );
        let history = std::fs::read_to_string(daemon.config_dir.join("automations/runs.jsonl"))
            .expect("run history file");
        assert!(history.contains(&run.run_id), "run history stays on disk");
        assert_mode_0600(&daemon.config_dir.join("automations/runs.jsonl"));
        step!(
            "deleted",
            json!({"definition": "removed", "history_runs": retained.len()})
        );
    }

    // ── daemon restart does not re-fire an already persisted due instant ──

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automation_e2e_daemon_restart_does_not_refire_persisted_due() {
        use wgenty_code::daemon::projects::ProjectRegistry;
        use wgenty_code::utils::AppPaths;

        let (first, stub) = spawn_e2e_daemon().await;
        let repo = first._temp.path().join("restart-repo");
        std::fs::create_dir_all(&repo).expect("repo dir");
        init_git_repo(&repo);
        register_project(&first, &repo).await;

        let mut args = create_args("restart-guard");
        args.project = Some(repo.display().to_string());
        args.worktree = false;
        cli(&first, AutomationCommands::Create(args)).await;
        let created = automation_named(&first, "restart-guard").await;
        let id = created["id"].as_str().unwrap().to_string();
        cli(&first, AutomationCommands::Resume { id: id.clone() }).await;
        let _: Value = first
            .client
            .patch(format!("{}/{}", automations_url(&first), id))
            .json(&json!({"when": {"kind": "cron", "expr": "* * * * *", "tz": "UTC"}}))
            .send()
            .await
            .expect("PATCH cron")
            .json()
            .await
            .expect("PATCH JSON");

        let due = next_minute_boundary();
        assert_eq!(tick_at(&first, due).await, 1);
        let run = http_runs(&first, &id).await.remove(0);
        let done = wait_terminal(&first, &id, &run.run_id).await;
        assert_eq!(done.status, RunStatus::Succeeded);
        assert_eq!(done.scheduled_for, due);
        step!(
            "first_daemon",
            json!({"run_id": done.run_id, "scheduled_for": due, "status": done.status})
        );

        // "Restart": stop the first HTTP server and boot a second, brand-new
        // daemon over the SAME persisted config dir / projects registry. Its
        // process-local scheduler state is empty — only disk history remains.
        first._server.abort();
        let second_config_dir = first.config_dir.clone();
        let second_projects = first._temp.path().join("projects.json");
        let working_dir = first._temp.path().join("restarted-working-dir");
        std::fs::create_dir_all(&working_dir).expect("restart working dir");
        let stub_addr = stub.address();
        let mut settings = wgenty_code::config::Settings::default();
        settings.storage.working_dir = working_dir.clone();
        settings.models.main.name = "e2e-model".to_string();
        settings.models.main.base_url = Some(format!("http://{stub_addr}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        let app = AppState::with_paths(
            settings,
            AppPaths {
                config_dir: second_config_dir.clone(),
            },
        );
        let mut second_state = DaemonState::new(app).await;
        second_state.projects = ProjectRegistry::load(working_dir, second_projects);
        // Keep the restarted daemon able to resolve the automation target, so
        // any legitimate missed-catchup firing resolves like production does.
        let repo_string = repo.display().to_string();
        if second_state.projects.resolve(&repo_string).is_none() {
            second_state
                .projects
                .add(&repo_string)
                .expect("register the repo in the restarted registry");
        }
        let second_state = std::sync::Arc::new(second_state);
        let (health, protected) =
            routes::create_routers(second_state.clone(), TEST_TOKEN.to_string());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind restarted daemon");
        let addr = listener.local_addr().expect("restarted daemon address");
        tokio::spawn(async move {
            axum::serve(listener, health.merge(protected))
                .await
                .expect("serve restarted daemon");
        });
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {TEST_TOKEN}").parse().expect("auth header"),
        );
        let second_client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .expect("restarted client");
        let second = TestDaemon {
            base: format!("http://{addr}/api/v1"),
            state: second_state.clone(),
            client: second_client,
            _temp: tempfile::tempdir().expect("placeholder tempdir"),
            _server: tokio::spawn(async {}),
            config_dir: second_config_dir.clone(),
        };
        // Stop the restarted production minute loop: every later tick is
        // driven at an exact instant, like the first daemon.
        second.state.shutdown_notify.notify_one();

        // The restarted scheduler at the SAME due instant must produce no
        // second run, and the persisted history still holds exactly one row
        // for that due.
        assert_eq!(
            tick_at(&second, due).await,
            0,
            "a restarted daemon must not re-fire an already persisted due"
        );
        let rows = http_runs(&second, &id).await;
        assert_eq!(
            rows.iter().filter(|row| row.scheduled_for == due).count(),
            1,
            "exactly one run exists for the persisted due instant"
        );
        assert!(rows.iter().any(|row| row.run_id == done.run_id));
        step!(
            "restarted_daemon",
            json!({
                "due_rows": rows.iter().filter(|row| row.scheduled_for == due).count(),
                "total_rows": rows.len(),
            })
        );
        // The restarted daemon's startup tick may legitimately fire a fresh
        // missed-catchup due (a different instant). Stop the loop so it does
        // not outlive the test.
        second.state.shutdown_notify.notify_one();
    }

    // ── worktree branch + non-git fallback ───────────────────────────────

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automation_e2e_worktree_branch_and_non_git_fallback() {
        let (daemon, _llm) = spawn_e2e_daemon().await;

        // A real git project: the manual run creates the branch worktree.
        let repo = daemon._temp.path().join("wt-repo");
        std::fs::create_dir_all(&repo).expect("repo dir");
        init_git_repo(&repo);
        register_project(&daemon, &repo).await;

        let mut git_args = create_args("wt-git");
        git_args.project = Some(repo.display().to_string());
        git_args.worktree = true;
        cli(&daemon, AutomationCommands::Create(git_args)).await;
        let git_automation = automation_named(&daemon, "wt-git").await;
        let git_id = git_automation["id"].as_str().unwrap().to_string();
        cli(&daemon, AutomationCommands::Run { id: git_id.clone() }).await;
        let git_run = http_runs(&daemon, &git_id).await.remove(0);
        let git_done = wait_terminal(&daemon, &git_id, &git_run.run_id).await;
        assert_eq!(git_done.status, RunStatus::Succeeded);
        assert_eq!(
            git_done.flags,
            vec![RunFlag::Manual],
            "a successful worktree run is audited with only its manual flag"
        );
        let git_session: Value = daemon
            .client
            .get(format!(
                "{}/sessions/{}",
                daemon.base,
                git_done.session_id.as_deref().unwrap()
            ))
            .send()
            .await
            .expect("GET git session")
            .json()
            .await
            .expect("git session JSON");
        let branch = format!("automation/{git_id}/{}", git_run.run_id);
        assert_eq!(git_session["worktree"]["branch"], branch);
        assert_eq!(
            git_done.worktree_path.as_deref(),
            git_session["worktree"]["path"].as_str()
        );
        assert!(std::path::Path::new(git_done.worktree_path.as_deref().unwrap()).is_dir());
        step!(
            "worktree_branch",
            json!({"run_id": git_run.run_id, "worktree": git_session["worktree"]})
        );

        // A project directory that is not a git repository: the worktree
        // creation fails and the run falls back to the main project checkout.
        let plain = daemon._temp.path().join("plain-project");
        std::fs::create_dir_all(&plain).expect("plain project dir");
        register_project(&daemon, &plain).await;
        let mut plain_args = create_args("wt-plain");
        plain_args.project = Some(plain.display().to_string());
        plain_args.worktree = true;
        cli(&daemon, AutomationCommands::Create(plain_args)).await;
        let plain_automation = automation_named(&daemon, "wt-plain").await;
        let plain_id = plain_automation["id"].as_str().unwrap().to_string();
        cli(
            &daemon,
            AutomationCommands::Run {
                id: plain_id.clone(),
            },
        )
        .await;
        let plain_run = http_runs(&daemon, &plain_id).await.remove(0);
        let plain_done = wait_terminal(&daemon, &plain_id, &plain_run.run_id).await;
        assert_eq!(plain_done.status, RunStatus::Succeeded);
        assert_eq!(
            plain_done.flags,
            vec![RunFlag::WorktreeFallback, RunFlag::Manual],
            "a failed worktree is audited, not fatal (manual Run now + fallback)"
        );
        assert_eq!(plain_done.worktree_path, None);
        let plain_session: Value = daemon
            .client
            .get(format!(
                "{}/sessions/{}",
                daemon.base,
                plain_done.session_id.as_deref().unwrap()
            ))
            .send()
            .await
            .expect("GET plain session")
            .json()
            .await
            .expect("plain session JSON");
        assert!(plain_session["worktree"].is_null(), "no worktree is bound");
        assert_eq!(plain_session["metadata"]["origin"], "automation");
        step!(
            "worktree_fallback",
            json!({
                "run_id": plain_run.run_id,
                "flags": plain_done.flags,
                "worktree_path": plain_done.worktree_path,
            })
        );
    }

    // ── precheck exit 1 → skipped_precheck, no session; Run now bypasses ──

    fn failing_precheck_command(marker: &std::path::Path) -> String {
        let marker = marker.display();
        if cfg!(windows) {
            format!("cmd /C echo ran > \"{marker}\" & exit 3")
        } else {
            format!("printf ran > \"{marker}\"; exit 3")
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automation_e2e_precheck_exit1_skips_without_session_and_run_now_bypasses() {
        let (daemon, _llm) = spawn_e2e_daemon().await;
        let workspace = daemon._temp.path().join("precheck-workspace");
        std::fs::create_dir_all(&workspace).expect("workspace dir");
        let marker = workspace.join("precheck-ran.txt");

        let mut args = create_args("precheck-guard");
        args.project = None;
        args.every = None;
        args.cron = Some("* * * * *".into());
        args.tz = Some("UTC".into());
        args.workspace = Some(workspace.display().to_string());
        args.worktree = false;
        args.precheck_cmd = Some(failing_precheck_command(&marker));
        args.precheck_timeout_secs = Some(30);
        cli(&daemon, AutomationCommands::Create(args)).await;
        let automation = automation_named(&daemon, "precheck-guard").await;
        let id = automation["id"].as_str().unwrap().to_string();
        assert_eq!(automation["precheck"]["timeout_secs"], 30);
        cli(&daemon, AutomationCommands::Resume { id: id.clone() }).await;

        let due = next_minute_boundary();
        assert_eq!(tick_at(&daemon, due).await, 1);
        let run = http_runs(&daemon, &id).await.remove(0);
        let skipped = wait_terminal(&daemon, &id, &run.run_id).await;
        assert_eq!(skipped.status, RunStatus::SkippedPrecheck);
        assert_eq!(
            skipped.session_id, None,
            "a skipped precheck never creates a session"
        );
        assert!(skipped.finished_at.is_some());
        assert!(
            skipped
                .note
                .as_deref()
                .is_some_and(|note| note.contains("non_zero_exit")),
            "the note names the tool failure code: {:?}",
            skipped.note
        );
        assert!(
            marker.exists(),
            "the precheck really ran in the target workdir"
        );
        let sessions = daemon
            .state
            .session_manager
            .list()
            .await
            .expect("session list");
        assert!(
            sessions.is_empty(),
            "no session exists after a skipped precheck: {sessions:?}"
        );
        step!(
            "precheck_skipped",
            json!({
                "run_id": skipped.run_id,
                "status": skipped.status,
                "note": skipped.note,
                "session_id": skipped.session_id,
            })
        );

        // Run now bypasses the precheck: no marker rewrite, `manual` flag, a
        // real session, and the prompt reaches the model.
        std::fs::remove_file(&marker).expect("clear precheck marker");
        cli(&daemon, AutomationCommands::Run { id: id.clone() }).await;
        let manual = http_runs(&daemon, &id)
            .await
            .into_iter()
            .find(|record| record.flags.contains(&RunFlag::Manual))
            .expect("manual run row");
        assert_eq!(manual.status, RunStatus::Running);
        let manual_done = wait_terminal(&daemon, &id, &manual.run_id).await;
        assert_eq!(manual_done.status, RunStatus::Succeeded);
        assert_eq!(manual_done.flags, vec![RunFlag::Manual]);
        assert!(!marker.exists(), "Run now bypasses the precheck entirely");
        assert!(
            manual_done.session_id.is_some(),
            "the manual run creates its session"
        );
        step!(
            "run_now_bypass",
            json!({
                "run_id": manual_done.run_id,
                "flags": manual_done.flags,
                "status": manual_done.status,
                "precheck_marker": marker.exists(),
            })
        );
    }

    // ── failed rerun: schedule preserved + Chinese first line ────────────

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automation_e2e_failed_rerun_preserves_schedule_and_prompt_first_line() {
        let (daemon, _llm) = spawn_e2e_daemon().await;
        let session_id = create_session(&daemon, "rerun target").await;

        let mut args = create_args("rerun-guard");
        args.every = None;
        args.cron = Some("* * * * *".into());
        args.tz = Some("UTC".into());
        args.project = None;
        args.worktree = false;
        args.session = Some("session-that-does-not-exist".into());
        args.prompt = "collect the weekly report".into();
        cli(&daemon, AutomationCommands::Create(args)).await;
        let automation = automation_named(&daemon, "rerun-guard").await;
        let id = automation["id"].as_str().unwrap().to_string();
        assert_eq!(automation["when"]["kind"], "cron");
        cli(&daemon, AutomationCommands::Resume { id: id.clone() }).await;

        // A genuine scheduled failure: the target session does not exist.
        assert_eq!(tick_at(&daemon, next_minute_boundary()).await, 1);
        let failed_run = http_runs(&daemon, &id).await.remove(0);
        assert_eq!(
            failed_run.flags,
            Vec::<RunFlag>::new(),
            "a scheduled run carries no manual/rerun flag"
        );
        let failed = wait_terminal(&daemon, &id, &failed_run.run_id).await;
        assert_eq!(failed.status, RunStatus::Failed);
        assert!(failed.finished_at.is_some());
        assert!(
            failed
                .note
                .as_deref()
                .is_some_and(|note| note.contains("no such session")),
            "the failure note explains the missing target: {:?}",
            failed.note
        );
        step!(
            "failed_run",
            json!({"run_id": failed.run_id, "status": failed.status, "note": failed.note,
                   "scheduled_for": failed.scheduled_for})
        );

        // Point the automation at a live session and occupy its run slot so
        // the rerun's prompt is observable in the real FIFO.
        let patched: Value = daemon
            .client
            .patch(format!("{}/{}", automations_url(&daemon), id))
            .json(&json!({"target": {"kind": "session", "id": session_id}}))
            .send()
            .await
            .expect("PATCH target")
            .json()
            .await
            .expect("PATCH JSON");
        assert_eq!(patched["target"]["id"], session_id);
        daemon
            .state
            .session_runs
            .claim(
                &session_id,
                SessionRun {
                    run_id: "e2e-occupant".into(),
                    cancel: tokio_util::sync::CancellationToken::new(),
                    started_at: std::time::Instant::now(),
                },
            )
            .expect("occupy the rerun target session");

        // Rerun through the static protected route.
        let response = daemon
            .client
            .post(format!(
                "{}/runs/{}/rerun",
                automations_url(&daemon),
                failed.run_id
            ))
            .send()
            .await
            .expect("POST rerun");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let rerun: RunRecord = response.json().await.expect("rerun JSON");
        assert_ne!(rerun.run_id, failed.run_id, "rerun mints a fresh run id");
        assert_eq!(rerun.flags, vec![RunFlag::Rerun]);
        assert_eq!(
            rerun.scheduled_for, failed.scheduled_for,
            "rerun keeps the original scheduled_for"
        );

        let expected_prompt = format!(
            "本次为补跑，原计划时间为 {}\n\n{}",
            failed.scheduled_for.to_rfc3339(),
            "collect the weekly report"
        );
        let queue: Value = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let snapshot: Value = daemon
                    .client
                    .get(format!("{}/sessions/{session_id}/queue", daemon.base))
                    .send()
                    .await
                    .expect("GET queue")
                    .json()
                    .await
                    .expect("queue JSON");
                if snapshot["messages"]
                    .as_array()
                    .is_some_and(|messages| !messages.is_empty())
                {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the rerun prompt must land in the real FIFO");
        let queued = &queue["messages"][0];
        assert_eq!(queued["message"], expected_prompt);
        assert_eq!(queued["run_id"], rerun.run_id);
        step!(
            "rerun_prompt",
            json!({
                "run_id": rerun.run_id,
                "scheduled_for": rerun.scheduled_for,
                "first_line": queued["message"].as_str().unwrap().lines().next(),
            })
        );

        // Only failed/cancelled runs may be rerun; a running one is a 409.
        let conflict = daemon
            .client
            .post(format!(
                "{}/runs/{}/rerun",
                automations_url(&daemon),
                rerun.run_id
            ))
            .send()
            .await
            .expect("POST rerun of a running run");
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        let missing = daemon
            .client
            .post(format!(
                "{}/runs/does-not-exist/rerun",
                automations_url(&daemon)
            ))
            .send()
            .await
            .expect("POST rerun of an unknown run");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}
