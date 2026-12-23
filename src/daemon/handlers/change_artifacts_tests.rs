//! Tests for the Comet change artifacts listing endpoint's enumeration
//! rules (active / archived / associated docs / empty project).

use crate::config::Settings;
use crate::daemon::state::DaemonState;
use crate::state::AppState;
use axum::http::StatusCode;
use std::sync::Arc;

fn urlencode(s: &str) -> String {
    // Test paths are ASCII temp dirs; minimal encoding for the query param.
    s.replace('/', "%2F").replace(':', "%3A")
}

fn seed_project(root: &std::path::Path) {
    // Active change with full artifacts.
    let active = root.join("openspec/changes/demo-change");
    std::fs::create_dir_all(active.join("specs/demo-cap")).unwrap();
    std::fs::create_dir_all(active.join(".comet/handoff")).unwrap();
    std::fs::write(active.join("proposal.md"), "# demo proposal").unwrap();
    std::fs::write(active.join("design.md"), "# demo design").unwrap();
    std::fs::write(active.join("tasks.md"), "- [x] t").unwrap();
    std::fs::write(active.join("specs/demo-cap/spec.md"), "# spec").unwrap();
    std::fs::write(active.join(".comet/handoff/design-context.md"), "handoff").unwrap();

    // Archived change.
    let archived = root.join("openspec/changes/archive/2026-01-01-old-change");
    std::fs::create_dir_all(&archived).unwrap();
    std::fs::write(archived.join("proposal.md"), "# old").unwrap();

    // Associated docs mentioning the active change by name.
    for rel in [
        "docs/superpowers/specs/2026-01-01-demo-change-design.md",
        "docs/superpowers/plans/2026-01-01-demo-change-plan.md",
        "docs/superpowers/reports/2026-01-01-demo-change-verify.md",
    ] {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "# doc").unwrap();
    }
}

#[tokio::test]
async fn change_artifacts_list_active_archived_and_assoc_docs() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp.path().join("t.db").to_string_lossy().into_owned();
    seed_project(temp.path());
    let state = Arc::new(DaemonState::new(AppState::new(settings)).await);

    let token = "test-token".to_string();
    let (health, protected) = crate::daemon::routes::create_routers(state, token);
    let app = health.merge(protected);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();

    let root_str = temp.path().to_string_lossy().to_string();
    let resp = client
        .get(format!(
            "{base_url}/api/v1/changes/artifacts?session_id=session&root={}",
            urlencode(&root_str)
        ))
        .header("authorization", "Bearer test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    let groups = body["groups"].as_array().unwrap();
    assert!(!groups.is_empty(), "must list at least the active change");

    let demo = groups
        .iter()
        .find(|g| g["change"] == "demo-change" && g["active"] == true)
        .expect("active demo-change group");
    let paths: Vec<&str> = demo["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["path"].as_str().unwrap())
        .collect();
    assert!(paths.iter().any(|p| p.ends_with("proposal.md")));
    assert!(paths.iter().any(|p| p.ends_with("tasks.md")));
    let sep = std::path::MAIN_SEPARATOR;
    assert!(paths.iter().any(|p| p.contains(&format!("specs{}", sep))));
    assert!(paths
        .iter()
        .any(|p| p.contains(&format!(".comet{}handoff{}", sep, sep))));
    // Associated docs matched by change name.
    assert!(paths.iter().any(|p| p.contains("demo-change-design")));
    assert!(paths.iter().any(|p| p.contains("demo-change-verify")));

    let old = groups
        .iter()
        .find(|g| g["change"].as_str().unwrap().contains("old-change"))
        .expect("archived group");
    assert_eq!(old["active"], serde_json::Value::Bool(false));
}

#[tokio::test]
async fn change_artifacts_empty_project_returns_empty_groups() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp.path().join("t.db").to_string_lossy().into_owned();
    let state = Arc::new(DaemonState::new(AppState::new(settings)).await);

    let token = "test-token".to_string();
    let (health, protected) = crate::daemon::routes::create_routers(state, token);
    let app = health.merge(protected);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // Unregistered root -> 403 (boundary respected).
    let resp = reqwest::Client::new()
        .get(format!(
            "http://{address}/api/v1/changes/artifacts?session_id=session&root=/etc"
        ))
        .header("authorization", "Bearer test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Registered (seeded) root without comet dirs -> 200 empty groups.
    let root_str = temp.path().to_string_lossy().to_string();
    let resp = reqwest::Client::new()
        .get(format!(
            "http://{address}/api/v1/changes/artifacts?session_id=session&root={}",
            urlencode(&root_str)
        ))
        .header("authorization", "Bearer test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body["groups"].as_array().map(|a| a.len()),
        Some(0),
        "no comet dirs -> empty groups"
    );
}
