//! Daemon-owned background continuation scheduling acceptance tests.

use crate::daemon_harness::{create_session, spawn_daemon_custom};
use axum::extract::State;
use axum::http::header;
use axum::routing::post;
use axum::{Json, Router};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Notify};
use wgenty_code::tools::execution::background::BackgroundResult;

#[derive(Clone)]
struct MockModelState {
    calls: Arc<AtomicUsize>,
    first_call_gate: Arc<Notify>,
    requests: mpsc::UnboundedSender<serde_json::Value>,
}

async fn mock_chat_stream(
    State(state): State<MockModelState>,
    Json(request): Json<serde_json::Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let call = state.calls.fetch_add(1, Ordering::SeqCst);
    let _ = state.requests.send(request);
    if call == 0 {
        state.first_call_gate.notified().await;
    }
    let body = format!(
        "data: {{\"id\":\"mock-{call}\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"ack-{call}\"}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"id\":\"mock-{call}\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: [DONE]\n\n"
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], body)
}

fn result_for(session_id: &str) -> BackgroundResult {
    BackgroundResult {
        task_id: "bg_1".to_string(),
        session_id: Some(session_id.to_string()),
        agent_id: None,
        name: None,
        result_type: "command".to_string(),
        command: "printf done".to_string(),
        stdout: "done".to_string(),
        stderr: String::new(),
        exit_code: Some(0),
        success: true,
        duration_ms: None,
        sandbox_bypassed: false,
        permission_mode: None,
        sandbox_level: None,
    }
}

#[tokio::test]
async fn busy_run_final_save_precedes_background_continuation() {
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let model_state = MockModelState {
        calls: Arc::new(AtomicUsize::new(0)),
        first_call_gate: Arc::new(Notify::new()),
        requests: request_tx,
    };
    let model_gate = Arc::clone(&model_state.first_call_gate);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock model");
    let model_addr = listener.local_addr().expect("mock model address");
    let model_server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/v1/chat/completions", post(mock_chat_stream))
                .with_state(model_state),
        )
        .await
        .expect("serve mock model");
    });

    let daemon = spawn_daemon_custom(
        |settings| {
            settings.models.main.name = "mock".to_string();
            settings.models.main.base_url = Some(format!("http://{model_addr}/v1"));
            settings.models.main.api_key = Some("test-key".to_string());
            settings.models.main.provider = Some("openai".to_string());
        },
        |_| {},
    )
    .await;
    let session_id = create_session(&daemon, "background-handoff").await;

    let response = daemon
        .client
        .post(format!("{}/sessions/{session_id}/run", daemon.base))
        .json(&serde_json::json!({"message": "foreground"}))
        .send()
        .await
        .expect("start foreground run");
    assert_eq!(response.status(), reqwest::StatusCode::ACCEPTED);
    let first_request = tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
        .await
        .expect("foreground reaches model")
        .expect("model request channel");
    assert_eq!(
        first_request["messages"]
            .as_array()
            .expect("messages")
            .last()
            .and_then(|message| message["content"].as_str()),
        Some("foreground")
    );

    daemon
        .state
        .record_background_result(result_for(&session_id))
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        daemon
            .state
            .background_results_snapshot_for_session(&session_id)
            .await
            .len(),
        1,
        "busy run leaves the inbox untouched"
    );
    assert!(request_rx.try_recv().is_err(), "no hidden run while busy");

    model_gate.notify_one();
    let continuation_request =
        tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
            .await
            .expect("continuation reaches model")
            .expect("continuation request channel");
    let messages = continuation_request["messages"]
        .as_array()
        .expect("continuation messages");
    assert!(messages
        .iter()
        .any(|message| { message["role"] == "assistant" && message["content"] == "ack-0" }));
    let continuation: serde_json::Value = serde_json::from_str(
        messages
            .last()
            .and_then(|message| message["content"].as_str())
            .expect("structured continuation user message"),
    )
    .expect("continuation JSON");
    assert_eq!(continuation["type"], "background_task_results");
    assert_eq!(continuation["results"][0]["task_id"], "bg_1");
    assert!(daemon
        .state
        .background_results_snapshot_for_session(&session_id)
        .await
        .is_empty());
    assert!(
        !daemon
            .state
            .record_background_result(result_for(&session_id))
            .await,
        "start-save ack installs a tombstone before model execution"
    );

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while daemon.state.session_runs.is_active(&session_id) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("continuation finishes");
    assert!(daemon
        .state
        .background_results_snapshot_for_session(&session_id)
        .await
        .is_empty());

    model_server.abort();
}

/// Queued-run contract + run-status reconciliation endpoint (web freeze
/// regression): while a run holds the session slot, POST /run must queue the
/// message and answer a NON-EMPTY pre-minted `run_id` (the legacy empty-string
/// answer made the web observer filter out every event of the turn and freeze
/// on "running" forever), and GET /sessions/:id/run must expose the active
/// run id plus the FIFO depth so a sync_lost client can reconcile.
#[tokio::test]
async fn busy_session_queues_with_pre_minted_run_id_and_reports_run_status() {
    let daemon = spawn_daemon_custom(|_| {}, |_| {}).await;
    let session_id = create_session(&daemon, "queued-contract").await;

    // Occupy the run slot without an HTTP run: the queue path only races the
    // slot claim, so a direct claim is enough and avoids model timing.
    let foreground_run_id = "foreground-run".to_string();
    daemon
        .state
        .session_runs
        .claim(
            &session_id,
            wgenty_code::daemon::run_loop::SessionRun {
                run_id: foreground_run_id.clone(),
                cancel: tokio_util::sync::CancellationToken::new(),
                started_at: std::time::Instant::now(),
            },
        )
        .expect("claim foreground slot");

    let queued_response = daemon
        .client
        .post(format!("{}/sessions/{session_id}/run", daemon.base))
        .json(&serde_json::json!({"message": "follow-up"}))
        .send()
        .await
        .expect("queue while busy");
    assert_eq!(queued_response.status(), reqwest::StatusCode::ACCEPTED);
    let queued_body: serde_json::Value = queued_response.json().await.expect("queued body");
    assert_eq!(queued_body["queued"], serde_json::json!(true));
    assert_eq!(queued_body["queue_position"], serde_json::json!(1));
    let queued_run_id = queued_body["run_id"]
        .as_str()
        .expect("pre-minted run id")
        .to_string();
    assert!(!queued_run_id.is_empty(), "queued run_id must be non-empty");

    // Reconciliation snapshot: the foreground run is active, one message queued.
    let run_status: serde_json::Value = daemon
        .client
        .get(format!("{}/sessions/{session_id}/run", daemon.base))
        .send()
        .await
        .expect("get run status")
        .json()
        .await
        .expect("run status body");
    assert_eq!(run_status["run_id"], serde_json::json!(foreground_run_id));
    assert_eq!(run_status["queued"], serde_json::json!(1));

    // The scheduler will claim the queued head under the SAME pre-minted id
    // once the slot frees (id reuse is unit-tested in run_loop::tests:
    // `queued_message_waits_for_an_idle_session`).
    let snapshot = daemon.state.queued_messages_snapshot(&session_id).await;
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].run_id, queued_run_id);
}

/// "Send now" (steer) contract: while a run holds the session slot, a queued
/// message can be steered into that run — POST /run enqueues with a
/// `message_id` in the response; POST /queue/:id/send answers 202 with the
/// fresh snapshot (message shows `status: "steering"`); steering without an
/// active run answers 409; double-steer and unknown ids answer 409.
#[tokio::test]
async fn queued_message_steer_into_active_run_contract() {
    let daemon = spawn_daemon_custom(|_| {}, |_| {}).await;
    let session_id = create_session(&daemon, "steer-contract").await;

    // No active run yet: a queue entry cannot be steered (nobody drains it).
    // POST /run starts a REAL turn here, so occupy the slot only afterwards;
    // for the no-run 409 use an id that can never exist.
    let unknown_before = daemon
        .client
        .post(format!(
            "{}/sessions/{session_id}/queue/no-such-id/send",
            daemon.base
        ))
        .send()
        .await
        .expect("steer unknown id (idle)");
    assert_eq!(unknown_before.status(), reqwest::StatusCode::CONFLICT);

    // Occupy the slot (queue-path race only; no model involved).
    daemon
        .state
        .session_runs
        .claim(
            &session_id,
            wgenty_code::daemon::run_loop::SessionRun {
                run_id: "foreground-run".to_string(),
                cancel: tokio_util::sync::CancellationToken::new(),
                started_at: std::time::Instant::now(),
            },
        )
        .expect("claim foreground slot");

    // Enqueue via the public POST /run contract (busy run → queued + message_id).
    let queued_response = daemon
        .client
        .post(format!("{}/sessions/{session_id}/run", daemon.base))
        .json(&serde_json::json!({"message": "steer me"}))
        .send()
        .await
        .expect("queue while busy");
    assert_eq!(queued_response.status(), reqwest::StatusCode::ACCEPTED);
    let queued_body: serde_json::Value = queued_response.json().await.expect("queued body");
    let message_id = queued_body["message_id"]
        .as_str()
        .expect("queue entry message_id in RunResponse")
        .to_string();
    assert!(!message_id.is_empty());

    // Steer now succeeds and the response snapshot marks it steering.
    let steered = daemon
        .client
        .post(format!(
            "{}/sessions/{session_id}/queue/{message_id}/send",
            daemon.base
        ))
        .send()
        .await
        .expect("steer into active run");
    assert_eq!(steered.status(), reqwest::StatusCode::ACCEPTED);
    let body: serde_json::Value = steered.json().await.expect("steer body");
    let snapshot_entries = body["snapshot"].as_array().expect("snapshot array");
    assert_eq!(snapshot_entries.len(), 1);
    assert_eq!(snapshot_entries[0]["status"], serde_json::json!("steering"));

    // Double-steer is a 409 (already steering), and unknown ids too.
    let again = daemon
        .client
        .post(format!(
            "{}/sessions/{session_id}/queue/{message_id}/send",
            daemon.base
        ))
        .send()
        .await
        .expect("double steer");
    assert_eq!(again.status(), reqwest::StatusCode::CONFLICT);
    let unknown = daemon
        .client
        .post(format!(
            "{}/sessions/{session_id}/queue/no-such-id/send",
            daemon.base
        ))
        .send()
        .await
        .expect("steer unknown id");
    assert_eq!(unknown.status(), reqwest::StatusCode::CONFLICT);
}
