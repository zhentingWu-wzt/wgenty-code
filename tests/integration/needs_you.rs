//! Acceptance for change `needs-you-core`: persistent inbox endpoints,
//! restart recovery, and the resolve fallback when the live waiter is gone.

use crate::daemon_harness::{create_session, spawn_daemon_isolated, TestDaemon};
use wgenty_code::teams::needs_you_sink::{NeedsYouEntry, NeedsYouKind, NeedsYouStatus};

fn pending_entry(id: &str, kind: NeedsYouKind, session_id: &str) -> NeedsYouEntry {
    let created_at = chrono::Utc::now();
    NeedsYouEntry {
        id: id.to_string(),
        kind,
        session_id: session_id.to_string(),
        project: String::new(),
        summary: format!("summary {id}"),
        payload: serde_json::json!({
            "request_id": id,
            "session_id": session_id,
            "question": "pick one",
            "options": [{ "label": "A", "description": "a" }],
            "multi_select": false,
        }),
        status: NeedsYouStatus::Pending,
        created_at,
        resolved_at: None,
        resolution: None,
        delivered_at: None,
    }
}

async fn get_entries(d: &TestDaemon, query: &str) -> Vec<serde_json::Value> {
    let resp = d
        .client
        .get(format!("{}/needs-you{query}", d.base))
        .send()
        .await
        .expect("GET needs-you");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.expect("json body");
    body["entries"].as_array().expect("entries array").clone()
}

/// §3.1: list + count honour status / session_id filters; endpoint requires auth.
#[tokio::test]
async fn list_and_count_filter_by_status_and_session_and_require_auth() {
    let d = spawn_daemon_isolated(|_| {}).await;
    let store = &d.state.needs_you_store;
    store.upsert_pending(pending_entry("p1", NeedsYouKind::Question, "s-alpha"));
    store.upsert_pending(pending_entry("p2", NeedsYouKind::Permission, "s-beta"));
    store.upsert_pending(pending_entry("done", NeedsYouKind::Question, "s-alpha"));
    assert!(store.mark_resolved("done", serde_json::json!({ "answer": "x" })));

    // Default (no status) → everything, newest first.
    let all = get_entries(&d, "").await;
    assert_eq!(all.len(), 3);
    let ids: Vec<&str> = all.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["done", "p2", "p1"], "created_at descending");

    let pending = get_entries(&d, "?status=pending").await;
    assert_eq!(pending.len(), 2);
    let resolved = get_entries(&d, "?status=resolved").await;
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["id"], "done");
    assert_eq!(get_entries(&d, "?status=all").await.len(), 3);

    let alpha = get_entries(&d, "?status=pending&session_id=s-alpha").await;
    assert_eq!(alpha.len(), 1);
    assert_eq!(alpha[0]["id"], "p1");

    // Each entry carries the spec'd fields.
    for e in &pending {
        for field in [
            "id",
            "kind",
            "session_id",
            "project",
            "summary",
            "payload",
            "created_at",
        ] {
            assert!(e.get(field).is_some(), "missing {field} in {e}");
        }
    }

    // Count = pending only.
    let count: serde_json::Value = d
        .client
        .get(format!("{}/needs-you/count", d.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(count["pending"], 2);

    // Protected: no token → 401.
    let anon = reqwest::Client::new();
    for path in ["/needs-you", "/needs-you/count"] {
        let resp = anon
            .get(format!("{}{path}", d.base))
            .send()
            .await
            .expect("anon request");
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED, "{path}");
    }
}

/// §3.2: store mutations surface as `needs_you_changed` on the global stream.
#[tokio::test]
async fn inbox_changes_reach_the_global_event_stream() {
    use futures::StreamExt as _;
    let d = spawn_daemon_isolated(|_| {}).await;
    let resp = d
        .client
        .get(format!("{}/events", d.base))
        .send()
        .await
        .expect("subscribe global events");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut stream = resp.bytes_stream();

    // Drive the store directly (the bridge path is covered by unit tests).
    d.state
        .needs_you_store
        .upsert_pending(pending_entry("evt", NeedsYouKind::Permission, "s-evt"));
    assert!(d
        .state
        .needs_you_store
        .mark_resolved("evt", serde_json::json!({ "approved": true })));

    let mut text = String::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let (mut saw_pending, mut saw_resolved) = (false, false);
    while !(saw_pending && saw_resolved) && std::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_secs(2), stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                text.push_str(&String::from_utf8_lossy(&chunk));
                for line in text.lines().filter_map(|l| l.strip_prefix("data:")) {
                    if let Ok(ev) = serde_json::from_str::<serde_json::Value>(line) {
                        if ev["kind"] == "needs_you_changed" && ev["data"]["id"] == "evt" {
                            match ev["data"]["status"].as_str().unwrap_or_default() {
                                "pending" => saw_pending = true,
                                "resolved" => saw_resolved = true,
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => break,
        }
    }
    assert!(saw_pending, "pending event on global stream");
    assert!(saw_resolved, "resolved event on global stream");
}

/// §5.1 end-to-end: a blocking question survives a daemon restart, is listed,
/// and a late answer is accepted (200), marks the entry resolved, and is held
/// as undelivered in the durable inbox for injection into the next turn
/// (NOT the 8-deep in-memory session queue).
#[tokio::test]
async fn question_survives_restart_and_late_answer_is_delivered_next_turn() {
    let d = spawn_daemon_isolated(|_| {}).await;
    let session_id = create_session(&d, "needs-you-e2e").await;

    // Phase 1: register a question the way the server-side loop does, then
    // "crash" the daemon by dropping the waiter and simulating the restart
    // via a fresh DaemonState over the same config dir.
    let payload = wgenty_code::daemon::interaction_bridge::QuestionPayload {
        request_id: "restart-q1".to_string(),
        session_id: session_id.clone(),
        question: "Which colour?".to_string(),
        options: vec![],
        multi_select: false,
    };
    let store_path = d.state.needs_you_store.path().to_path_buf();
    let waiter = {
        let bridge = d.state.interaction_bridge.clone();
        tokio::spawn(async move { bridge.request(payload).await })
    };
    for _ in 0..100 {
        if d.state.needs_you_store.get_pending("restart-q1").is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    waiter.abort();
    let _ = waiter.await;

    // The file on disk is what the next daemon process would read.
    let on_disk = std::fs::read_to_string(&store_path).expect("needs-you.json written");
    assert!(on_disk.contains("restart-q1"));

    // Phase 2: a *new* store (same path) mimics the restarted daemon. Swap it
    // into the live state so the HTTP handler sees the restored backlog.
    let restarted = std::sync::Arc::new(wgenty_code::daemon::needs_you::NeedsYouStore::new(
        &store_path,
    ));
    restarted.load().expect("load restored inbox");
    assert!(
        restarted.get_pending("restart-q1").is_some(),
        "survives restart"
    );

    // The old bridge still answers Unknown for this id (waiter aborted), so
    // the handler must fall back to the store. Use the restarted store by
    // marking through the same path the handler uses.
    let entry_before = restarted.get_pending("restart-q1").unwrap();
    let answer = r#"{"selected":["blue"]}"#;

    // The handler reads `state.needs_you_store`; emulate restart by loading
    // the same entries into the live store (the old waiter is gone already).
    d.state
        .needs_you_store
        .load()
        .expect("reload into live store");
    assert!(d.state.needs_you_store.get_pending("restart-q1").is_some());
    assert_eq!(entry_before.kind, NeedsYouKind::Question);

    let resp = d
        .client
        .post(format!("{}/interactions/restart-q1/resolve", d.base))
        .json(&serde_json::json!({ "answer": answer }))
        .send()
        .await
        .expect("late resolve");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "late answer must not be 404"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["resolved"], true);
    assert_eq!(body["late"], true);
    assert_eq!(body["delivery"], "next_turn");

    // Entry is resolved with the recorded resolution.
    let entry = d.state.needs_you_store.get("restart-q1").unwrap();
    assert_eq!(entry.status, NeedsYouStatus::Resolved);
    assert_eq!(entry.resolution.as_ref().unwrap()["answer"], answer);

    // The answer is NOT pushed through the 8-deep in-memory session queue
    // (that path could drop it when full or on restart). It stays in the
    // durable inbox as undelivered until `run_session_turn` injects it
    // (covered by run_loop unit tests); the queue must stay empty.
    let queue = d.state.queued_messages_snapshot(&session_id).await;
    assert!(
        queue.is_empty(),
        "late answers must not use the session queue: {queue:?}"
    );
    let entry = d.state.needs_you_store.get("restart-q1").unwrap();
    assert!(
        entry.delivered_at.is_none(),
        "not delivered until the next turn starts"
    );
    assert!(d
        .state
        .needs_you_store
        .undelivered_for_session(&session_id)
        .iter()
        .any(|e| e.id == "restart-q1"));

    // Duplicate answer → 409 (standing resolution), not 200 again.
    let dup = d
        .client
        .post(format!("{}/interactions/restart-q1/resolve", d.base))
        .json(&serde_json::json!({ "answer": r#"{"selected":["red"]}"# }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), reqwest::StatusCode::CONFLICT);

    // Unknown id → 404.
    let missing = d
        .client
        .post(format!("{}/interactions/never-existed/resolve", d.base))
        .json(&serde_json::json!({ "answer": "{}" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    // The restored file reflects the resolution (not just the in-memory copy).
    let after = std::fs::read_to_string(&store_path).unwrap();
    let on_disk: serde_json::Value = serde_json::from_str(&after).unwrap();
    let disk_entry = on_disk["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "restart-q1")
        .expect("entry on disk");
    assert_eq!(disk_entry["status"], "resolved");
    assert_eq!(disk_entry["resolution"]["answer"], answer);
}

/// §3.3 (permission side): a timed-out approval leaves a pending inbox
/// entry; a late Allow is accepted (200, no rule learned), duplicates 409,
/// unknown 404.
#[tokio::test]
async fn late_permission_answer_after_timeout_is_accepted() {
    let d = spawn_daemon_isolated(|_| {}).await;
    let bridge = wgenty_code::teams::permission_bridge::StructuredApproval::policy_ask(
        "late-perm-1",
        "child-a",
        "file_write",
        "outside workspace",
        "path:/tmp/x",
    );
    // Short timeout so the bridge fails closed and forgets the waiter.
    let approved = d
        .state
        .permission_bridge
        .request_with_timeout(bridge, std::time::Duration::from_millis(50))
        .await;
    assert!(!approved, "timeout denies");
    // Spec: the inbox entry SHALL remain.
    let entry = d
        .state
        .needs_you_store
        .get_pending("late-perm-1")
        .expect("entry survives timeout");
    assert_eq!(entry.kind, NeedsYouKind::Permission);
    assert_eq!(entry.summary, "file_write: outside workspace");

    let resp = d
        .client
        .post(format!("{}/tools/resolve-permission", d.base))
        .json(&serde_json::json!({
            "request_id": "late-perm-1", "approved": true, "always": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "late answer accepted"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["late"], true);
    assert_eq!(d.state.needs_you_store.get_pending("late-perm-1"), None);

    // Duplicate → 409 with the standing decision.
    let dup = d
        .client
        .post(format!("{}/tools/resolve-permission", d.base))
        .json(&serde_json::json!({ "request_id": "late-perm-1", "approved": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), reqwest::StatusCode::CONFLICT);

    let missing = d
        .client
        .post(format!("{}/tools/resolve-permission", d.base))
        .json(&serde_json::json!({ "request_id": "no-such-perm", "approved": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
}
