use super::*;

/// Tempdir-backed AppState for all daemon handler tests. Returns
/// (DaemonState, TempDir) — the caller must keep the TempDir binding alive
/// for the whole test (dropping it deletes the injected config dir).
///
/// All user-level persistent paths (projects.json, permission-modes.json,
/// global memory) derive from the injected AppPaths.config_dir, so no test
/// touches the real ~/.wgenty-code/ (hermetic-test-isolation Task 3).
async fn test_app_state(settings: crate::config::Settings) -> (DaemonState, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("tempdir for test_app_state");
    let mut settings = settings;
    settings.storage.working_dir = temp.path().to_path_buf();
    // Hermetic (I2 fix): dismiss codegraph for the tempdir so MCP connect /
    // reload paths always take the skip branch regardless of whether the host
    // has `codegraph` on PATH. Without this, `probe_install_state` →
    // `which::which("codegraph")` made test outcomes host-dependent (CI
    // without codegraph passed; dev machines with codegraph but a failing /
    // slow `serve` in a tempdir failed deterministically).
    settings
        .integrations
        .codegraph
        .dismissed_paths
        .push(temp.path().to_path_buf());
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = DaemonState::new(app).await;
    // 测试不走真实 daemon 启动流程（new() 不再 spawn 后台 MCP 连接任务，
    // spawn_mcp_startup_connect 由生产启动点显式调用），这里显式打开
    // startup-ready 门闸，否则 reload_mcp 会等真实连接。
    state.mark_mcp_startup_ready();
    (state, temp)
}

/// Zero-config variant: default settings + tempdir paths.
async fn test_app_state_default() -> (DaemonState, tempfile::TempDir) {
    test_app_state(crate::config::Settings::default()).await
}

/// Exact production registration sequence, with its otherwise-detached scheduler
/// handle returned so lifecycle tests can await the loop before checking ownership.
fn start_automation_scheduler_with_active_handle(
    state: &Arc<DaemonState>,
) -> tokio::task::JoinHandle<()> {
    state.tool_registry.register(Box::new(
        crate::tools::meta::automation_manage::AutomationManageTool::new(
            state.automation_service(),
            Arc::downgrade(state),
        ),
    ));
    crate::daemon::automations::scheduler::spawn_scheduler(state.clone())
}

#[tokio::test]
async fn registered_automation_tool_does_not_retain_daemon_state_after_scheduler_stops() {
    #[derive(Clone)]
    struct SharedBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    // Force the real first scheduler tick to return immediately, making this
    // test independent of disk errors or one-minute timing.
    std::fs::write(
        _temp.path().join(".wgenty-code/automations.json"),
        "{broken",
    )
    .unwrap();
    let output = SharedBuffer(Arc::new(std::sync::Mutex::new(Vec::new())));
    let captured = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || output.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);

    let scheduler = start_automation_scheduler_with_active_handle(&state);
    let tool = state
        .tool_registry
        .get("automation_manage")
        .expect("real daemon registration must expose the tool");
    let state_lifetime = Arc::downgrade(&state);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
            if logs.contains("automation scheduler tick failed") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the real scheduler must complete its first tick");

    // notify_one retains a permit even if the scheduler has not reached select!.
    state.shutdown_notify.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), scheduler)
        .await
        .expect("the active scheduler must release its state on shutdown")
        .unwrap();
    drop(state);

    assert!(
        state_lifetime.upgrade().is_none(),
        "the registered tool and externally held tool Arc must not retain DaemonState"
    );
    drop(tool);
}

#[tokio::test]
async fn daemon_registers_automation_manage_tool() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    // This is the existing post-Arc daemon assembly seam used by both daemon
    // startup and router construction. Ordinary CLI ToolRegistry::new never
    // needs or constructs DaemonState.
    state.start_automation_scheduler();
    let tool = state
        .tool_registry
        .get("automation_manage")
        .expect("daemon-only automation management tool");
    assert!(!tool.is_read_only());
    assert!(crate::tools::ToolRegistry::new()
        .get("automation_manage")
        .is_none());

    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let (status, body) = get_json(&mut app, "/api/v1/tools").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let info = body["tools"]
        .as_array()
        .and_then(|tools| {
            tools
                .iter()
                .find(|tool| tool["name"] == "automation_manage")
        })
        .expect("automation_manage must be present in daemon tool listing");
    assert_eq!(info["is_read_only"], false);
    assert_eq!(info["input_schema"]["required"], serde_json::json!(["op"]));
    assert_eq!(info["input_schema"]["additionalProperties"], false);
    assert_eq!(
        info["input_schema"]["properties"]["op"]["enum"],
        serde_json::json!(["create", "list", "show", "pause", "resume", "remove", "run", "runs"])
    );
}

#[tokio::test]
async fn automation_manage_propose_create_requires_approval_then_uses_shared_service() {
    let (state, temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let session_id = "s-automation-manage";
    let (status, body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": session_id, "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let args = serde_json::json!({
        "op": "create",
        "automation": {
            "name": "approval-gated automation",
            "when": {"kind": "now"},
            "prompt": "summarize",
            "target": {"kind": "workspace", "path": temp.path()},
            "enabled": true,
            "session_id": "forged-model-session"
        }
    });
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": session_id,
            "tool_name": "automation_manage",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], false);
    let rule = body["permission_required"]["session_rule"]
        .as_str()
        .unwrap_or_else(|| panic!("Propose must gate the write: {body}"))
        .to_string();
    assert!(rule.starts_with("propose:automation_manage:"), "{rule}");
    assert!(
        state.automation_store.list().await.unwrap().is_empty(),
        "approval gate must run before the tool mutates the shared store"
    );

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_id": session_id,
            "session_rule": rule,
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": session_id,
            "tool_name": "automation_manage",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["permission_required"].is_null(), "{body}");
    assert_eq!(body["success"], true, "{body}");
    let content: serde_json::Value =
        serde_json::from_str(body["content"].as_str().expect("tool JSON content"))
            .expect("nested automation tool output");
    let id = content["automation"]["id"].as_str().expect("created id");
    assert_eq!(content["automation"]["enabled"], false);
    assert_eq!(content["automation"]["created_by"], "agent");
    let stored = state
        .automation_service()
        .get(id)
        .await
        .expect("same shared service observes tool create");
    assert!(!stored.enabled);
    assert_eq!(stored.created_by, "agent");
}

#[tokio::test]
async fn daemon_registers_contextual_work_graph_tools() {
    use crate::config::Settings;

    let temp = tempfile::tempdir().expect("temp directory");
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = DaemonState::new(app).await;

    for name in [
        "begin_node",
        "verify_node",
        "rollback_node",
        "verify_and_complete",
        "submit_specialist_report",
    ] {
        assert!(
            state.tool_registry.get(name).is_some(),
            "missing contextual work-graph tool {name}"
        );
    }
}

#[tokio::test]
async fn mcp_server_list_reads_live_settings_handle() {
    use crate::config::mcp_config::McpConfig;
    use crate::config::Settings;

    let temp = tempfile::tempdir().expect("temp directory");
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = std::sync::Arc::new(DaemonState::new(app).await);

    // Simulate an external settings.json edit. In production the file watcher
    // performs the same in-place update on the live handle; the frozen
    // `app_state.settings` snapshot deliberately never learns about this server.
    {
        let mut live = state.settings_handle.write().expect("settings lock");
        live.integrations
            .mcp_servers
            .push(McpConfig::new("atlassian", "npx"));
    }

    let response = list_mcp_servers(axum::extract::State(state.clone())).await;
    assert!(
        response
            .0
            .servers
            .iter()
            .any(|server| server.name == "atlassian"),
        "MCP list must reflect live settings, not the startup snapshot"
    );
    assert!(
        !state
            .app_state
            .settings
            .integrations
            .mcp_servers
            .iter()
            .any(|server| server.name == "atlassian"),
        "precondition: the frozen snapshot must not contain the server"
    );
}

/// The reactive `/tools/execute` ask is consumable exactly once. Reusing the
/// same rule must not mint a fresh approval after the registration was taken.
#[tokio::test]
async fn approve_propose_is_one_shot_for_a_registered_execute_ask() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let args = serde_json::json!({"path": "one-shot.txt", "content": "x"});

    let (status, _) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-one-shot", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-one-shot",
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rule = body["permission_required"]["session_rule"]
        .as_str()
        .unwrap_or_else(|| panic!("Propose write must ask: {body}"))
        .to_string();

    for expected in [StatusCode::OK, StatusCode::BAD_REQUEST] {
        let (status, body) = post_json(
            &mut app,
            "/api/v1/tools/approve-propose",
            serde_json::json!({
                "session_rule": rule,
                "session_id": "s-one-shot",
                "arguments": args,
            }),
        )
        .await;
        assert_eq!(status, expected, "second approval must be rejected: {body}");
    }
}

#[tokio::test]
async fn root_context_restores_persisted_subagent_history() {
    use crate::agent::AgentId;
    use crate::config::Settings;
    use crate::transcript::{SubagentTranscript, SubagentTranscriptStore, TranscriptStatus};

    let temp = tempfile::tempdir().expect("temp directory");
    let db_path = temp.path().join("restore.db");
    {
        let store = SubagentTranscriptStore::open(&db_path).unwrap();
        let mk = |id: &str, status: TranscriptStatus, summary: Option<&str>| SubagentTranscript {
            id: id.into(),
            session_id: "restore-session".into(),
            parent_id: None,
            label: format!("task: {id}"),
            status,
            system_prompt: None,
            user_prompt: "u".into(),
            started_at: 1_000,
            finished_at: Some(6_000),
            total_tokens: 42,
            max_rounds: None,
            actual_rounds: 3,
            token_budget_k: None,
            error_message: None,
            summary: summary.map(str::to_string),
            failure_diagnostics: None,
            project_path: None,
            node_type: None,
            events: vec![],
        };
        store
            .save(
                &mk("agent-done", TranscriptStatus::Completed, Some("all good")),
                None,
            )
            .unwrap();
        store
            .save(
                &mk("agent-dead-running", TranscriptStatus::Running, None),
                None,
            )
            .unwrap();
    }

    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = db_path.to_string_lossy().into_owned();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = DaemonState::new(app).await;

    // First touch of the session replays the persisted history.
    let root = state.root_context("restore-session").await.expect("root");

    // The directory projection sees the terminal child under the fresh root.
    let directory = state
        .coordinator
        .trusted_ui_directory(&root.session_id, &root.agent_id)
        .await
        .expect("directory");
    let child_ids: Vec<&str> = directory
        .children
        .iter()
        .map(|c| c.agent_id.as_str())
        .collect();
    assert_eq!(child_ids, vec!["agent-done"]);
    assert_eq!(directory.children[0].label, "task: agent-done");
    assert_eq!(directory.children[0].summary.as_deref(), Some("all good"));
    assert!(directory.children[0].status.is_terminal());

    // Non-terminal rows are NOT restored — a dead process stays dead.
    assert!(!child_ids.contains(&"agent-dead-running"));

    // Progress cross-fill: the restored node carries token/round telemetry so
    // the tree doesn't render zeroed metrics.
    {
        let progress = state.subagent_progress.read().await;
        let session_map = progress.get("restore-session").expect("session progress");
        let node = session_map.get("agent-done").expect("restored progress");
        assert_eq!(node.cumulative_tokens, 42);
        assert_eq!(node.round, Some(3));
        assert!(node.status.is_terminal());
    }

    // Second root_context is a cache hit — restore does not run again and the
    // restored state stays stable (idempotent insert would also be a no-op).
    let _again = state.root_context("restore-session").await.expect("root 2");
    let directory2 = state
        .coordinator
        .trusted_ui_directory(&root.session_id, &root.agent_id)
        .await
        .expect("directory 2");
    assert_eq!(directory2.children.len(), 1);

    // A session with no persisted history restores nothing and still works.
    let other = state
        .root_context("empty-session")
        .await
        .expect("other root");
    let other_dir = state
        .coordinator
        .trusted_ui_directory(&other.session_id, &other.agent_id)
        .await
        .expect("other directory");
    assert!(other_dir.children.is_empty());

    // Restored nodes resolve through the trusted record path (navigate/detail
    // view dependency) and never collide with live ids.
    let record = state
        .coordinator
        .trusted_ui_record(
            &crate::agent::SessionId::new("restore-session"),
            &AgentId::new("agent-done".to_string()),
        )
        .await
        .expect("restored record resolves");
    assert!(record.status.is_terminal());
}

#[tokio::test]
async fn daemon_specialist_tool_accepts_a_trusted_root_cause_child() {
    use crate::agent::{SpawnChildRequest, ToolContext, ToolInvocationId};
    use crate::config::Settings;
    use crate::org_graph::NodeType;

    let temp = tempfile::tempdir().expect("temp directory");
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = DaemonState::new(app).await;
    let root = state
        .root_context("specialist-tool-session")
        .await
        .expect("root context");
    let child = state
        .coordinator
        .reserve_child(
            &root,
            SpawnChildRequest::new("diagnose").with_node_type(NodeType::RootCause),
        )
        .await
        .expect("reserve root-cause child");
    state
        .work_graph_runtime_store
        .ensure_turn(&root.session_id)
        .expect("start graph turn");
    let root_tool_context = ToolContext {
        agent: &root,
        invocation_id: ToolInvocationId::new("begin-specialist-node"),
        origin_turn_id: None,
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::Normal,
        checkpoint: None,
    };
    state
        .tool_registry
        .execute_with_context(
            &root_tool_context,
            "begin_node",
            serde_json::json!({
                "goal": "diagnose defect",
                "verify_commands": [],
                "expected_files": []
            }),
        )
        .await
        .expect("start graph node through daemon registry");
    state
        .work_graph_runtime_store
        .seed_root_cause_route_for_test(&root.session_id);
    assert!(matches!(
        state
            .work_graph_runtime_store
            .prepare_root_cause_dispatch(&root.session_id)
            .expect("prepare root-cause dispatch"),
        crate::exec_session::RootCauseDispatchState::Ready(_)
    ));
    state
        .work_graph_runtime_store
        .bind_root_cause_child(
            &root.session_id,
            child.context.agent_id.as_str().to_string(),
        )
        .expect("bind root-cause child");
    let context = ToolContext {
        agent: &child.context,
        invocation_id: ToolInvocationId::new("specialist-tool"),
        origin_turn_id: None,
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::Normal,
        checkpoint: None,
    };

    let output = state
            .tool_registry
            .execute_with_context(
                &context,
                "submit_specialist_report",
                serde_json::json!({
                    "kind": "root_cause",
                    "summary": "A guard is bypassed.",
                    "evidence": [{ "path": "src/guard.rs", "detail": "A branch returns before validation." }],
                    "suspected_files": ["src/guard.rs"],
                    "recommended_actions": ["Validate before branching."]
                }),
            )
            .await
            .expect("submit specialist report through daemon registry");

    assert!(output.content.contains("recorded"));
}

#[tokio::test]
async fn work_graph_sessions_are_isolated() {
    use crate::config::Settings;

    let temp = tempfile::tempdir().expect("temp directory");
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root_a = state.root_context("graph-session-a").await.expect("root a");
    let root_b = state.root_context("graph-session-b").await.expect("root b");
    let context_a = crate::agent::ToolContext {
        agent: &root_a,
        invocation_id: crate::agent::ToolInvocationId::new("graph-a"),
        origin_turn_id: None,
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::Normal,
        checkpoint: None,
    };
    let context_b = crate::agent::ToolContext {
        agent: &root_b,
        invocation_id: crate::agent::ToolInvocationId::new("graph-b"),
        origin_turn_id: None,
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::Normal,
        checkpoint: None,
    };
    let begin = serde_json::json!({
        "goal": "isolated node",
        "verify_commands": ["true"],
        "expected_files": []
    });

    state
        .tool_registry
        .execute_with_context(&context_a, "begin_node", begin.clone())
        .await
        .expect("begin session a node");
    state
        .tool_registry
        .execute_with_context(&context_b, "begin_node", begin.clone())
        .await
        .expect("begin session b node");
    state
        .tool_registry
        .execute_with_context(&context_a, "verify_node", serde_json::json!({}))
        .await
        .expect("verify session a node");
    let second_a = state
        .tool_registry
        .execute_with_context(&context_a, "begin_node", begin)
        .await
        .expect("session a may advance after its own verification");
    assert!(second_a.content.contains("n2"));

    let second_b = state
        .tool_registry
        .execute_with_context(
            &context_b,
            "begin_node",
            serde_json::json!({
                "goal": "must remain running",
                "verify_commands": ["true"],
                "expected_files": []
            }),
        )
        .await
        .expect_err("session b must not observe session a verification");
    assert_eq!(second_b.code.as_deref(), Some("begin_node_failed"));
    for session_id in ["graph-session-a", "graph-session-b"] {
        assert!(
            temp.path()
                .join(".wgenty-code")
                .join("snapshots")
                .join(session_id)
                .join("session.json")
                .is_file(),
            "missing isolated session record for {session_id}"
        );
    }
}

#[tokio::test]
async fn daemon_state_saves_sessions_under_project_local_dir() {
    use crate::config::Settings;
    use crate::daemon::models::{SessionResponse, UpdateSessionRequest};
    use crate::utils::project_sessions_dir;
    use axum::extract::{Path, State};
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    // Do not override session_manager — this asserts DaemonState::new wires
    // MemorySessionManager::with_project_root(working_dir).
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);

    let fixed_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string();
    let body = UpdateSessionRequest {
        name: Some("project-local".to_string()),
        messages: Some(vec![crate::context::memory_session::SessionMessage {
            role: "user".to_string(),
            content: "hello".to_string(),
            tool_call_id: None,
            tool_calls: None,
            timestamp: chrono::Utc::now(),
            metadata: Default::default(),
        }]),
        ui_messages: None,
        expected_version: None,
    };
    let Json(resp): Json<SessionResponse> =
        update_session(State(state.clone()), Path(fixed_id.clone()), Json(body))
            .await
            .expect("update_session should succeed");
    assert_eq!(resp.id, fixed_id);

    let expected_path = project_sessions_dir(temp.path()).join(format!("{fixed_id}.json"));
    assert!(
        expected_path.is_file(),
        "session must be written under project-local dir, expected {}",
        expected_path.display()
    );

    // Must not land only in the global home sessions dir for this working_dir.
    let home_sessions = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".wgenty-code")
        .join("sessions")
        .join(format!("{fixed_id}.json"));
    assert!(
        !home_sessions.is_file(),
        "session must not be written to global ~/.wgenty-code/sessions when project dir is writable"
    );
}

#[tokio::test]
async fn update_session_messages_clears_stale_auto_compaction_metadata() {
    use crate::api::ChatMessage;
    use crate::config::Settings;
    use crate::context::memory_session::{
        auto_compaction_state, set_auto_compaction_metadata, Session, SessionMessage,
        AUTO_COMPACTION_METADATA_KEY,
    };
    use crate::daemon::models::UpdateSessionRequest;
    use axum::extract::{Path, State};
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let mut session = Session::with_id("put-clears-compaction", None);
    let mut history: Vec<ChatMessage> = vec![
        ChatMessage::user("first"),
        ChatMessage::assistant("a"),
        ChatMessage::user("second"),
    ];
    session.messages = serde_json::from_value(serde_json::to_value(&history).unwrap()).unwrap();
    let compaction = crate::agent::runtime::CompactionState {
        version: crate::agent::runtime::COMPACTION_STATE_VERSION,
        summary: "stale summary".to_string(),
        boundary: 1,
        micro_compact_frontier: 1,
    };
    assert!(set_auto_compaction_metadata(
        &mut session,
        Some(&compaction)
    ));
    state.session_manager.save(&session).await.unwrap();
    assert!(auto_compaction_state(&session).is_some());

    // Replace the history through the session PUT path: the automatic view
    // state belongs to the old history and must be cleared.
    history.push(ChatMessage::user("replacement"));
    let replacement: Vec<SessionMessage> =
        serde_json::from_value(serde_json::to_value(&history).unwrap()).unwrap();
    let Json(_response) = update_session(
        State(state.clone()),
        Path("put-clears-compaction".to_string()),
        Json(UpdateSessionRequest {
            name: None,
            messages: Some(replacement),
            ui_messages: None,
            expected_version: None,
        }),
    )
    .await
    .expect("PUT history replacement must succeed");

    let persisted = state
        .session_manager
        .load("put-clears-compaction")
        .await
        .unwrap()
        .unwrap();
    assert!(
        !persisted
            .metadata
            .contains_key(AUTO_COMPACTION_METADATA_KEY),
        "history replacement must clear automatic compaction metadata"
    );
    assert!(auto_compaction_state(&persisted).is_none());
    assert_eq!(persisted.messages.len(), 4);
}

#[tokio::test]
async fn await_task_group_exits_immediately_when_no_group_exists() {
    use axum::extract::State;
    use axum::Json;

    // No subagent was ever spawned: the session has no task group at all.
    // The await must return immediately instead of burning its timeout —
    // RootSynthesisPort calls it at EVERY turn finalize, so a blind wait
    // would add the full timeout to every plain turn.
    let state = Arc::new(global_event_test_state().await);
    state.root_context("s").await.expect("root context");

    let started = std::time::Instant::now();
    let result = await_task_group(
        State(state),
        Json(crate::daemon::models::AwaitTaskGroupRequest {
            session_id: "s".to_string(),
            generation: 0,
            timeout_ms: Some(10_000),
        }),
    )
    .await;
    assert!(
        matches!(result, Err(StatusCode::NO_CONTENT)),
        "no-group await must 204"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "no-group await must not wait out its timeout (elapsed: {:?})",
        started.elapsed()
    );
}

#[tokio::test]
async fn multi_project_session_routing() {
    use crate::config::Settings;
    use crate::daemon::models::CreateSessionRequest;
    use axum::extract::{Path, State};
    use axum::Json;

    let main = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = main.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: main.path().join(".wgenty-code"),
        },
    );
    let mut state = DaemonState::new(app).await;
    // Isolate the registry from the developer's real projects.json.
    let reg_store = tempfile::tempdir().unwrap();
    state.projects = crate::daemon::projects::ProjectRegistry::load(
        main.path().to_path_buf(),
        reg_store.path().join("projects.json"),
    );
    let state = Arc::new(state);

    // Register project B and create a session in it.
    let proj_b = tempfile::tempdir().unwrap();
    let b_canon = proj_b.path().canonicalize().unwrap();
    state.projects.add(proj_b.path().to_str().unwrap()).unwrap();
    let Json(created) = create_session(
        State(state.clone()),
        Json(CreateSessionRequest {
            name: Some("in-b".to_string()),
            project_path: Some(b_canon.to_string_lossy().to_string()),
            metadata: Default::default(),
        }),
    )
    .await
    .expect("create_session into project B");
    let sid = created.id;

    // The session file lands under project B's store, not the main one.
    assert!(crate::utils::project_sessions_dir(&b_canon)
        .join(format!("{sid}.json"))
        .is_file());
    assert!(!crate::utils::project_sessions_dir(main.path())
        .join(format!("{sid}.json"))
        .is_file());

    // list_sessions aggregates both projects and tags the entry.
    let Json(listed) = list_sessions(State(state.clone())).await.unwrap();
    let entry = listed.iter().find(|s| s.id == sid).expect("listed");
    assert_eq!(
        entry.project_path.as_deref(),
        Some(b_canon.to_string_lossy().as_ref())
    );

    // get/update/delete route across projects.
    let Json(got) = get_session(State(state.clone()), Path(sid.clone()))
        .await
        .expect("get_session routes to project B");
    assert_eq!(got.name, "in-b");

    // The effective working root follows the session's project.
    assert_eq!(state.effective_session_root(&sid).await, b_canon);

    // Unknown project path is rejected.
    let rejected = create_session(
        State(state.clone()),
        Json(CreateSessionRequest {
            name: None,
            project_path: Some("/no/such/project".to_string()),
            metadata: Default::default(),
        }),
    )
    .await;
    assert!(rejected.is_err());

    // delete routes to the owning store.
    let _ = delete_session(State(state.clone()), Path(sid.clone()))
        .await
        .expect("delete routes to project B");
    assert!(state.resolve_session(&sid).await.is_none());
}

#[tokio::test]
async fn no_project_session_routes_to_scratch_workspace() {
    use crate::config::Settings;
    use crate::daemon::models::CreateSessionRequest;
    use axum::extract::{Path, State};
    use axum::Json;

    let main = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = main.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: main.path().join(".wgenty-code"),
        },
    );
    let mut state = DaemonState::new(app).await;
    // Isolate the registry; enable No Project at a tempdir scratch root.
    let reg_store = tempfile::tempdir().unwrap();
    let registry = crate::daemon::projects::ProjectRegistry::load(
        main.path().to_path_buf(),
        reg_store.path().join("projects.json"),
    );
    let scratch = tempfile::tempdir().unwrap();
    let scratch_canon = scratch.path().canonicalize().unwrap();
    registry.enable_no_project_at(scratch.path().to_path_buf());
    state.projects = registry;
    let state = Arc::new(state);

    // The scratch root resolves like any registered project.
    assert_eq!(
        state.projects.resolve(scratch_canon.to_str().unwrap()),
        Some(scratch_canon.clone())
    );

    // Creating with project_path = the scratch root stores under it.
    let Json(created) = create_session(
        State(state.clone()),
        Json(CreateSessionRequest {
            name: Some("scratch".to_string()),
            project_path: Some(scratch_canon.to_string_lossy().to_string()),
            metadata: Default::default(),
        }),
    )
    .await
    .expect("create_session into No Project");
    let sid = created.id;

    assert!(crate::utils::project_sessions_dir(&scratch_canon)
        .join(format!("{sid}.json"))
        .is_file());
    assert!(!crate::utils::project_sessions_dir(main.path())
        .join(format!("{sid}.json"))
        .is_file());

    // list_sessions aggregates it with the scratch root as project_path.
    let Json(listed) = list_sessions(State(state.clone())).await.unwrap();
    let entry = listed.iter().find(|s| s.id == sid).expect("listed");
    assert_eq!(
        entry.project_path.as_deref(),
        Some(scratch_canon.to_string_lossy().as_ref())
    );

    // The session's effective working root is the scratch root — its file
    // tools are policy-locked there instead of the main project.
    assert_eq!(state.effective_session_root(&sid).await, scratch_canon);

    // The scratch workspace cannot be removed via the endpoint contract.
    assert!(state
        .projects
        .remove(scratch_canon.to_str().unwrap())
        .is_err());

    // delete routes to the owning store.
    let _ = delete_session(State(state.clone()), Path(sid.clone()))
        .await
        .expect("delete routes to No Project store");
    assert!(state.resolve_session(&sid).await.is_none());
}

#[tokio::test]
async fn update_session_upsert_preserves_path_id_across_saves() {
    use crate::config::Settings;
    use crate::daemon::models::{SessionResponse, UpdateSessionRequest};
    use axum::extract::{Path, State};
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    // Isolate session files for this test before wrapping in Arc.
    let sessions_dir = temp.path().join("sessions-test");
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let mut state = DaemonState::new(app).await;
    state.session_manager =
        crate::context::memory_session::SessionManager::with_dir(sessions_dir.clone());
    let state = Arc::new(state);

    let fixed_id = "11111111-2222-3333-4444-555555555555".to_string();
    for i in 0..3 {
        let body = UpdateSessionRequest {
            name: Some("duplicate-name".to_string()),
            messages: Some(vec![crate::context::memory_session::SessionMessage {
                role: "user".to_string(),
                content: format!("turn-{i}"),
                tool_call_id: None,
                tool_calls: None,
                timestamp: chrono::Utc::now(),
                metadata: Default::default(),
            }]),
            ui_messages: None,
            expected_version: None,
        };
        let Json(resp): Json<SessionResponse> =
            update_session(State(state.clone()), Path(fixed_id.clone()), Json(body))
                .await
                .expect("update_session should succeed");
        assert_eq!(resp.id, fixed_id, "response id must match path id");
        assert_eq!(resp.name, "duplicate-name");
    }

    let mut entries = tokio::fs::read_dir(&sessions_dir).await.unwrap();
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await.unwrap() {
        files.push(entry.file_name().to_string_lossy().into_owned());
    }
    assert_eq!(
        files,
        vec![format!("{fixed_id}.json")],
        "must not mint a new file per save"
    );

    let loaded = state
        .session_manager
        .load(&fixed_id)
        .await
        .unwrap()
        .expect("session file exists");
    assert_eq!(loaded.id, fixed_id);
    assert_eq!(loaded.messages.len(), 1); // last write replaces messages
}

#[tokio::test]
async fn update_session_version_matrix() {
    use crate::config::Settings;
    use crate::daemon::models::UpdateSessionRequest;
    use axum::extract::{Path, State};
    use axum::Json;

    // Keep the tempdir alive for the whole test: sessions persist under
    // `working_dir`'s project-local dir (mirrors the first test above).
    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let id = "ver-matrix".to_string();

    let body = |expected_version: Option<u64>| UpdateSessionRequest {
        name: None,
        messages: None,
        ui_messages: None,
        expected_version,
    };

    // First upsert (no expected_version) → version 0 -> 1.
    let Json(r1) = update_session(State(state.clone()), Path(id.clone()), Json(body(None)))
        .await
        .expect("upsert ok");
    assert_eq!(r1.version, 1);

    // Some(0) no longer matches the current version 1 → 409 + current_version.
    let err = update_session(State(state.clone()), Path(id.clone()), Json(body(Some(0))))
        .await
        .expect_err("stale expected_version conflicts");
    assert_eq!(err.0, StatusCode::CONFLICT);
    assert_eq!(err.1 .0["current_version"], 1);

    // Some(1) matches → success, version advances to 2.
    let Json(r3) = update_session(State(state.clone()), Path(id.clone()), Json(body(Some(1))))
        .await
        .expect("matching expected_version ok");
    assert_eq!(r3.version, 2);

    // None → legacy last-write-wins path, still succeeds.
    let Json(r4) = update_session(State(state.clone()), Path(id.clone()), Json(body(None)))
        .await
        .expect("no expected_version stays compatible");
    assert_eq!(r4.version, 3);
}

#[tokio::test]
async fn agent_routes_support_recursive_generation_bound_navigation() {
    use crate::agent::capability::CapabilityGrant;
    use crate::agent::SpawnChildRequest;
    use crate::config::Settings;
    use crate::daemon::models::{CreateViewerResponse, LocalAgentViewResponse};

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp
        .path()
        .join("subagent-transcripts.db")
        .to_string_lossy()
        .into_owned();
    // This test exercises a root -> child -> grandchild chain (depth 3),
    // but the product default disables subagent recursion (max_depth=1).
    // Raise the limit here so the navigation scenario under test can run.
    settings.agent.subagent.max_depth = 3;
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root = state.root_context("session").await.unwrap();
    assert_eq!(
        state.coordinator.advance_generation(&root.session_id).await,
        1
    );
    let child = state
        .coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;

    // The endpoint now reads the persisted transcript row keyed by the
    // child's agent_id; seed one so the read has something to return
    // (reserve_child alone does not run the loop that would save it).
    crate::tools::meta::task::transcript::save_minimal_transcript(
        state.transcript_store.as_ref().unwrap(),
        child.agent_id.as_str(),
        root.session_id.as_str(),
        "child transcript fixture",
        None,
        "child prompt".to_string(),
        chrono::Utc::now().timestamp_millis(),
        10,
        &Ok("child done".to_string()),
        2000,
        None,
        None,
        None,
    );
    assert!(
        state
            .transcript_store
            .as_ref()
            .unwrap()
            .get_by_id(child.agent_id.as_str())
            .unwrap()
            .is_some(),
        "fixture transcript row must exist before the endpoint call"
    );
    let grandchild = state
        .coordinator
        .reserve_child(&child, SpawnChildRequest::new("grandchild"))
        .await
        .unwrap()
        .context;

    let app = crate::daemon::routes::agent_routes().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();

    let viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    let root_response = client
        .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(root_response.status(), StatusCode::OK);
    let root_view = root_response
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    assert_eq!(root_view.self_view.agent_id, root.agent_id.as_str());
    assert_eq!(root_view.children.len(), 1);
    assert_eq!(root_view.children[0].agent_id, child.agent_id.as_str());

    let child_capability = &root_view.children[0].navigation_capability;
    let child_response = client
        .get(format!(
            "{base_url}/api/v1/agents/children/{child_capability}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(child_response.status(), StatusCode::OK);
    let child_view = child_response
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    assert_eq!(child_view.self_view.agent_id, child.agent_id.as_str());
    assert_eq!(child_view.children.len(), 1);
    assert_eq!(
        child_view.children[0].agent_id,
        grandchild.agent_id.as_str()
    );

    let grandchild_capability = &child_view.children[0].navigation_capability;
    let grandchild_response = client
        .get(format!(
            "{base_url}/api/v1/agents/children/{grandchild_capability}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(grandchild_response.status(), StatusCode::OK);
    let grandchild_view = grandchild_response
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    assert_eq!(
        grandchild_view.self_view.agent_id,
        grandchild.agent_id.as_str()
    );
    assert!(grandchild_view.children.is_empty());

    let wrong_viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    for (capability, denied_viewer, denied_session) in [
        (
            grandchild_capability.as_str(),
            wrong_viewer.as_str(),
            "session",
        ),
        (grandchild_capability.as_str(), viewer.as_str(), "other"),
        ("forged-capability", viewer.as_str(), "session"),
    ] {
        let response = client
            .get(format!(
                "{base_url}/api/v1/agents/children/{capability}?session_id={denied_session}"
            ))
            .header(VIEWER_TOKEN_HEADER, denied_viewer)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    let stale_capability = state
        .capability_service
        .issue(&CapabilityGrant::navigate(
            viewer.as_str(),
            "session",
            grandchild.agent_id.as_str(),
            0,
        ))
        .await;
    let stale_response = client
        .get(format!(
            "{base_url}/api/v1/agents/children/{stale_capability}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(stale_response.status(), StatusCode::NOT_FOUND);

    server.abort();
}

/// End-to-end regression for the transcript + cancel endpoints: the frontend
/// only ever receives Navigate grants, so those endpoints must resolve the
/// presented navigation capability to its stored target instead of matching it
/// against never-issued Transcript/Cancel grants (the original always-404 bug).
#[tokio::test]
async fn transcript_and_cancel_endpoints_work_via_navigation_capability() {
    use crate::agent::SpawnChildRequest;
    use crate::config::Settings;
    use crate::daemon::models::{CreateViewerResponse, LocalAgentViewResponse};

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp
        .path()
        .join("subagent-transcripts.db")
        .to_string_lossy()
        .into_owned();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root = state.root_context("session").await.unwrap();
    assert_eq!(
        state.coordinator.advance_generation(&root.session_id).await,
        1
    );
    let child = state
        .coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;

    // Seed the persisted transcript row keyed by the child's agent_id (the
    // endpoint reads the real store now; reserve_child alone saves nothing).
    crate::tools::meta::task::transcript::save_minimal_transcript(
        state.transcript_store.as_ref().unwrap(),
        child.agent_id.as_str(),
        root.session_id.as_str(),
        "child transcript fixture",
        None,
        "child prompt".to_string(),
        chrono::Utc::now().timestamp_millis(),
        10,
        &Ok("child done".to_string()),
        2000,
        None,
        None,
        None,
    );

    let app = crate::daemon::routes::agent_routes().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();

    let viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    let root_view = client
        .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap()
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    let capability = &root_view.children[0].navigation_capability;

    // Transcript: the navigation capability must deliver the transcript
    // (previously always 404 because no Transcript grant is ever issued).
    let transcript_response = client
        .get(format!(
            "{base_url}/api/v1/agents/children/{capability}/transcript?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(
        transcript_response.status(),
        StatusCode::OK,
        "navigation capability must authorize the transcript read"
    );
    let body: serde_json::Value = transcript_response.json().await.unwrap();
    let transcript = &body["transcript"];
    assert_eq!(
        transcript["id"].as_str(),
        Some(child.agent_id.as_str()),
        "transcript must be the persisted row for the target child"
    );
    assert!(
        transcript["events"].is_array(),
        "transcript must carry the event stream"
    );

    // Cancel: same capability must cancel the child (204).
    let cancel_response = client
        .post(format!(
            "{base_url}/api/v1/agents/children/{capability}/cancel?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(
        cancel_response.status(),
        StatusCode::NO_CONTENT,
        "navigation capability must authorize the cancel"
    );

    // Indistinguishable denial: wrong viewer and forged token stay 404.
    let wrong_viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    for (path, token_viewer, session) in [
        (
            format!("/api/v1/agents/children/{capability}/transcript"),
            wrong_viewer.as_str(),
            "session",
        ),
        (
            "/api/v1/agents/children/forged/transcript".to_string(),
            viewer.as_str(),
            "session",
        ),
        (
            format!("/api/v1/agents/children/{capability}/transcript"),
            viewer.as_str(),
            "other-session",
        ),
    ] {
        let response = client
            .get(format!("{base_url}{path}?session_id={session}"))
            .header(VIEWER_TOKEN_HEADER, token_viewer)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let forged_cancel = client
        .post(format!(
            "{base_url}/api/v1/agents/children/forged/cancel?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(forged_cancel.status(), StatusCode::NOT_FOUND);

    server.abort();
}

/// Minimal [`crate::agent::SubagentProgress`] for directory cross-fill
/// tests: only the fields the handler reads are populated.
fn directory_progress(
    agent_id: &str,
    status: crate::agent::SubagentStatus,
    started_at: i64,
    elapsed_ms: u64,
    cumulative_tokens: u64,
    round: Option<usize>,
    max_rounds: Option<usize>,
) -> crate::agent::SubagentProgress {
    crate::agent::SubagentProgress {
        node_id: agent_id.to_string(),
        parent_id: None,
        label: agent_id.to_string(),
        status,
        round,
        max_rounds,
        current_tool: None,
        current_params: None,
        action_log: Vec::new(),
        text_snapshot: None,
        started_at,
        elapsed_ms,
        metadata: None,
        progress_delta: None,
        token_budget_k: None,
        cumulative_tokens,
        error_details: None,
        events: Vec::new(),
        messages: Vec::new(),
        consumed_message_ids: Vec::new(),
        text_delta: None,
        reasoning_delta: None,
        llm_phase: None,
        model_routing: None,
    }
}

#[tokio::test]
async fn agent_directory_endpoint_serves_recursive_tree_with_progress_crossfill() {
    use crate::agent::SpawnChildRequest;
    use crate::config::Settings;
    use crate::daemon::models::{AgentDirectoryResponse, CreateViewerResponse};
    use std::collections::HashMap;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp
        .path()
        .join("subagent-transcripts.db")
        .to_string_lossy()
        .into_owned();
    // This test exercises a root -> child -> grandchild chain (depth 3),
    // but the product default disables subagent recursion (max_depth=1).
    // Raise the limit here so the directory scenario under test can run.
    settings.agent.subagent.max_depth = 3;
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root = state.root_context("session").await.unwrap();
    assert_eq!(
        state.coordinator.advance_generation(&root.session_id).await,
        1
    );
    let child = state
        .coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;
    let grandchild = state
        .coordinator
        .reserve_child(&child, SpawnChildRequest::new("grandchild"))
        .await
        .unwrap()
        .context;
    // Complete the child through the public coordinator surface; the
    // directory must keep terminal agents visible.
    state
        .coordinator
        .finish_child(
            &child,
            crate::agent::ChildTerminal::Completed {
                summary: "child finished".to_string(),
            },
        )
        .await
        .unwrap();
    // Cross-fill source: seed the legacy progress store with entries for
    // the terminal child (stored elapsed wins) and the running grandchild
    // (elapsed recomputed live from started_at).
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut entries = HashMap::new();
    entries.insert(
        child.agent_id.as_str().to_string(),
        directory_progress(
            child.agent_id.as_str(),
            crate::agent::SubagentStatus::Completed,
            now_ms - 60_000,
            12_000,
            4_321,
            Some(3),
            Some(5),
        ),
    );
    entries.insert(
        grandchild.agent_id.as_str().to_string(),
        directory_progress(
            grandchild.agent_id.as_str(),
            crate::agent::SubagentStatus::Running,
            now_ms - 10_000,
            0,
            999,
            Some(2),
            Some(7),
        ),
    );
    state
        .subagent_progress
        .write()
        .await
        .insert(root.session_id.as_str().to_string(), entries);

    let app = crate::daemon::routes::agent_routes().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();

    let viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    let response = client
        .get(format!(
            "{base_url}/api/v1/agents/directory?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let directory = response.json::<AgentDirectoryResponse>().await.unwrap();
    assert_eq!(directory.session_id, "session");
    assert_eq!(directory.root.agent_id, root.agent_id.as_str());
    assert_eq!(directory.root.depth, 0);
    // The root agent has no progress entry: defaults, not fake metrics.
    assert_eq!(directory.root.cumulative_tokens, 0);
    assert_eq!(directory.root.started_at, 0);
    assert_eq!(directory.root.round, None);
    assert_eq!(directory.root.children.len(), 1);

    let child_entry = &directory.root.children[0];
    assert_eq!(child_entry.agent_id, child.agent_id.as_str());
    assert_eq!(child_entry.depth, 1);
    assert_eq!(
        child_entry.status,
        crate::agent::AgentLifecycleStatus::Completed
    );
    assert_eq!(child_entry.summary.as_deref(), Some("child finished"));
    // Progress cross-fill from the legacy store.
    assert_eq!(child_entry.cumulative_tokens, 4_321);
    assert_eq!(child_entry.round, Some(3));
    assert_eq!(child_entry.max_rounds, Some(5));
    // Terminal agents keep their stored elapsed value.
    assert_eq!(child_entry.elapsed_ms, 12_000);

    assert_eq!(child_entry.children.len(), 1);
    let grandchild_entry = &child_entry.children[0];
    assert_eq!(grandchild_entry.agent_id, grandchild.agent_id.as_str());
    assert_eq!(grandchild_entry.depth, 2);
    assert_eq!(grandchild_entry.cumulative_tokens, 999);
    assert_eq!(grandchild_entry.round, Some(2));
    assert_eq!(grandchild_entry.max_rounds, Some(7));
    // Running agents get a live-recomputed timer from started_at.
    assert!(grandchild_entry.elapsed_ms >= 10_000);
    assert!(grandchild_entry.children.is_empty());

    // Missing session_id is a client bug, not a denial: 400.
    let missing = client
        .get(format!("{base_url}/api/v1/agents/directory"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

    // Unknown viewer token maps to the same stable 404 as the other
    // scoped endpoints.
    let unknown_viewer = client
        .get(format!(
            "{base_url}/api/v1/agents/directory?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, "not-a-viewer")
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_viewer.status(), StatusCode::NOT_FOUND);

    server.abort();
}

#[tokio::test]
async fn agent_directory_keeps_terminal_children_navigable_after_generation_reset() {
    use crate::agent::SpawnChildRequest;
    use crate::config::Settings;
    use crate::daemon::models::{
        AgentDirectoryResponse, CreateViewerResponse, LocalAgentViewResponse,
    };

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp
        .path()
        .join("subagent-transcripts.db")
        .to_string_lossy()
        .into_owned();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root = state.root_context("session").await.unwrap();
    let child = state
        .coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;
    state
        .coordinator
        .finish_child(
            &child,
            crate::agent::ChildTerminal::Completed {
                summary: "child finished".to_string(),
            },
        )
        .await
        .unwrap();

    let app = crate::daemon::routes::agent_routes().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();

    let viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;

    // A new turn advances the generation, cancelling obsolete subtrees —
    // but terminal records must stay visible and navigable (regression:
    // detail panels must keep opening completed subagents after the turn
    // ends; the records are not deleted by the reset).
    let reset = client
        .post(format!("{base_url}/api/v1/agents/generation/reset"))
        .json(&serde_json::json!({"session_id": "session"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), StatusCode::OK);

    let response = client
        .get(format!(
            "{base_url}/api/v1/agents/directory?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let directory = response.json::<AgentDirectoryResponse>().await.unwrap();
    assert_eq!(directory.root.children.len(), 1);
    assert_eq!(
        directory.root.children[0].status,
        crate::agent::AgentLifecycleStatus::Completed
    );
    assert_eq!(directory.root.children[0].agent_id, child.agent_id.as_str());

    // Fresh navigation capability for the terminal child still resolves:
    // /agents/self re-issues it and the scoped children endpoint accepts
    // it, so detail tabs keep working past the turn boundary.
    let self_response = client
        .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(self_response.status(), StatusCode::OK);
    let view = self_response
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    assert_eq!(view.children.len(), 1);
    let cap = view.children[0].navigation_capability.clone();
    let nav = client
        .get(format!(
            "{base_url}/api/v1/agents/children/{cap}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(nav.status(), StatusCode::OK);
    let nav_view = nav.json::<LocalAgentViewResponse>().await.unwrap();
    assert_eq!(nav_view.self_view.agent_id, child.agent_id.as_str());

    server.abort();
}

#[tokio::test]
async fn agent_directory_endpoint_returns_empty_tree_for_root_only_session() {
    use crate::config::Settings;
    use crate::daemon::models::AgentDirectoryResponse;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp
        .path()
        .join("subagent-transcripts.db")
        .to_string_lossy()
        .into_owned();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root = state.root_context("empty").await.unwrap();

    let app = crate::daemon::routes::agent_routes().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();

    let viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<crate::daemon::models::CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    let response = client
        .get(format!(
            "{base_url}/api/v1/agents/directory?session_id=empty"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let raw = response.text().await.unwrap();
    let directory: AgentDirectoryResponse = serde_json::from_str(&raw).unwrap();
    assert_eq!(directory.session_id, "empty");
    assert_eq!(directory.root.agent_id, root.agent_id.as_str());
    assert!(directory.root.children.is_empty());
    // The polling payload is hierarchy + metrics only: no messages or
    // trace ids anywhere in the wire format.
    assert!(!raw.contains("messages"));
    assert!(!raw.contains("trace_id"));

    server.abort();
}

#[tokio::test]
async fn navigation_resolves_recursive_targets_with_canonical_hierarchy() {
    use crate::agent::capability::{CapabilityGrant, CapabilityService, ViewerId};
    use crate::agent::{AgentCoordinator, SessionId, SpawnChildRequest};
    use std::collections::HashMap;

    let coordinator = AgentCoordinator::new(8, 4);
    let root = coordinator
        .ensure_root(SessionId::new("session"))
        .await
        .unwrap();
    assert_eq!(coordinator.advance_generation(&root.session_id).await, 1);
    let child = coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;
    let grandchild = coordinator
        .reserve_child(&child, SpawnChildRequest::new("grandchild"))
        .await
        .unwrap()
        .context;
    let service = CapabilityService::new([7; 32]);
    let viewer = ViewerId::new("viewer");
    let progress = HashMap::new();

    let root_response = assemble_local_view(&coordinator, &service, &progress, &root, &viewer)
        .await
        .unwrap();
    assert_eq!(root_response.self_view.agent_id, root.agent_id.as_str());
    assert_eq!(root_response.children.len(), 1);
    assert!(!root_response
        .children
        .iter()
        .any(|record| record.agent_id == grandchild.agent_id.as_str()));

    let child_capability = &root_response.children[0].navigation_capability;
    let child_context =
        resolve_navigation_context(&coordinator, &service, child_capability, &viewer, "session")
            .await
            .unwrap();
    assert_eq!(child_context.agent_id, child.agent_id);
    assert_eq!(child_context.parent_id, Some(root.agent_id.clone()));
    assert_eq!(child_context.depth, 1);
    let child_response =
        assemble_local_view(&coordinator, &service, &progress, &child_context, &viewer)
            .await
            .unwrap();
    assert_eq!(child_response.self_view.agent_id, child.agent_id.as_str());
    assert_eq!(child_response.children.len(), 1);
    assert_eq!(
        child_response.children[0].agent_id,
        grandchild.agent_id.as_str()
    );

    let grandchild_capability = &child_response.children[0].navigation_capability;
    let grandchild_context = resolve_navigation_context(
        &coordinator,
        &service,
        grandchild_capability,
        &viewer,
        "session",
    )
    .await
    .unwrap();
    assert_eq!(grandchild_context.agent_id, grandchild.agent_id);
    assert_eq!(grandchild_context.parent_id, Some(child.agent_id.clone()));
    assert_eq!(grandchild_context.depth, 2);
    let grandchild_response = assemble_local_view(
        &coordinator,
        &service,
        &progress,
        &grandchild_context,
        &viewer,
    )
    .await
    .unwrap();
    assert_eq!(
        grandchild_response.self_view.agent_id,
        grandchild.agent_id.as_str()
    );
    assert!(grandchild_response.children.is_empty());

    let stale_capability = service
        .issue(&CapabilityGrant::navigate(
            viewer.as_str(),
            "session",
            grandchild.agent_id.as_str(),
            0,
        ))
        .await;
    assert_eq!(
        resolve_navigation_context(
            &coordinator,
            &service,
            &stale_capability,
            &viewer,
            "session",
        )
        .await
        .unwrap_err(),
        StatusCode::NOT_FOUND
    );

    for (capability, denied_viewer, denied_session) in [
        (
            grandchild_capability.as_str(),
            ViewerId::new("wrong-viewer"),
            "session",
        ),
        (
            grandchild_capability.as_str(),
            viewer.clone(),
            "wrong-session",
        ),
        ("forged-capability", viewer.clone(), "session"),
    ] {
        assert_eq!(
            resolve_navigation_context(
                &coordinator,
                &service,
                capability,
                &denied_viewer,
                denied_session,
            )
            .await
            .unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }
}

#[test]
fn scoped_coordinator_error_preserves_not_found_boundary() {
    assert_eq!(
        map_scoped_coordinator_error(crate::agent::CoordinatorError::NotVisible),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        map_scoped_coordinator_error(crate::agent::CoordinatorError::Storage(
            "invariant".to_string()
        )),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

// ── Subagent trace SSE (Task 3.4 / 3.5) ──────────────────────────────────

#[tokio::test]
async fn replay_session_events_filters_by_session_and_since() {
    use crate::transcript::{SubagentTranscript, SubagentTranscriptStore, TranscriptStatus};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("replay.db");
    let store = SubagentTranscriptStore::open(&db).unwrap();

    let mk = |id: &str, sid: &str, started_at: i64, status: TranscriptStatus| SubagentTranscript {
        id: id.into(),
        session_id: sid.into(),
        parent_id: None,
        label: format!("label-{id}"),
        status,
        system_prompt: None,
        user_prompt: "u".into(),
        started_at,
        finished_at: Some(started_at + 1000),
        total_tokens: 100,
        max_rounds: None,
        actual_rounds: 3,
        token_budget_k: None,
        error_message: None,
        summary: None,
        failure_diagnostics: None,
        project_path: None,
        node_type: None,
        events: vec![],
    };

    store
        .save(&mk("a", "alpha", 1000, TranscriptStatus::Completed), None)
        .unwrap();
    store
        .save(&mk("b", "alpha", 2000, TranscriptStatus::Failed), None)
        .unwrap();
    store
        .save(&mk("c", "beta", 3000, TranscriptStatus::Completed), None)
        .unwrap();

    // No since filter: both alpha events, ascending by started_at
    // (list_by_session returns DESC; replay reverses to ASC).
    let evs = replay_session_events(&store, "alpha", 0);
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].node_id, "a");
    assert_eq!(evs[0].ts, 1000);
    assert_eq!(evs[1].node_id, "b");
    assert_eq!(evs[1].ts, 2000);

    // since=1000 skips the first (ts <= since is inclusive-skip).
    let evs = replay_session_events(&store, "alpha", 1000);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].node_id, "b");

    // beta only.
    let evs = replay_session_events(&store, "beta", 0);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].node_id, "c");

    // unknown session -> empty.
    assert!(replay_session_events(&store, "gamma", 0).is_empty());
}

#[test]
fn should_emit_live_filters_session_and_since() {
    use crate::teams::trace_sink::TraceEvent;

    let mk = |ts: i64, sid: &str| TraceEvent {
        ts,
        session_id: sid.into(),
        node_id: "n".into(),
        parent_id: None,
        label: "l".into(),
        status: "Running".into(),
        round: None,
        current_tool: None,
        current_params: None,
        elapsed_ms: 0,
        progress_delta: None,
        token_budget_k: None,
        cumulative_tokens: 0,
        error: None,
        result: None,
        text_delta: None,
        reasoning_delta: None,
        llm_phase: None,
        model_routing: None,
        kind: crate::teams::trace_sink::TraceEventKind::Progress,
        permission: None,
        question: None,
        consumed_message_ids: Vec::new(),
        rate_limit: None,
    };

    // session filter keeps matching, drops non-matching.
    assert!(should_emit_live(&mk(100, "alpha"), Some("alpha"), 0));
    assert!(!should_emit_live(&mk(100, "beta"), Some("alpha"), 0));
    // no session filter (global) keeps all sessions.
    assert!(should_emit_live(&mk(100, "alpha"), None, 0));
    // since: ts > since passes; ts <= since dropped.
    assert!(should_emit_live(&mk(101, "alpha"), Some("alpha"), 100));
    assert!(!should_emit_live(&mk(100, "alpha"), Some("alpha"), 100));
}

#[tokio::test]
async fn sse_trace_stream_requires_bearer_auth() {
    use crate::config::Settings;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.storage.transcript.db_path = temp
        .path()
        .join("sse-auth.db")
        .to_string_lossy()
        .into_owned();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let token = "sse-auth-token".to_string();
    let (health, protected) = crate::daemon::routes::create_routers(state, token);
    let app = health.merge(protected);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    // No bearer -> 401 (middleware short-circuits before the handler).
    let resp = client
        .get(format!("http://{addr}/api/v1/subagents/trace/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // Wrong bearer -> 401.
    let resp = client
        .get(format!("http://{addr}/api/v1/subagents/trace/stream"))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sse_trace_stream_cold_start_replays_persisted_session() {
    use crate::config::Settings;
    use crate::transcript::{SubagentTranscript, SubagentTranscriptStore, TranscriptStatus};
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let db_path = temp.path().join("sse-replay.db");
    settings.storage.transcript.db_path = db_path.to_string_lossy().into_owned();

    // Seed a persisted transcript for session "alpha-cs" before starting the
    // daemon so the SSE cold-start path has history to replay.
    {
        let store = SubagentTranscriptStore::open(&db_path).unwrap();
        let t = SubagentTranscript {
            id: "node-cs-1".into(),
            session_id: "alpha-cs".into(),
            parent_id: None,
            label: "cold-start-seed".into(),
            status: TranscriptStatus::Completed,
            system_prompt: None,
            user_prompt: "u".into(),
            started_at: 5_000,
            finished_at: Some(6_000),
            total_tokens: 42,
            max_rounds: None,
            actual_rounds: 2,
            token_budget_k: None,
            error_message: None,
            summary: None,
            failure_diagnostics: None,
            project_path: None,
            node_type: None,
            events: vec![],
        };
        store.save(&t, None).unwrap();
    }

    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let token = "sse-replay-token".to_string();
    let (health, protected) = crate::daemon::routes::create_routers(state, token);
    let app = health.merge(protected);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "http://{addr}/api/v1/subagents/trace/stream?session_id=alpha-cs"
        ))
        .bearer_auth("sse-replay-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Read the SSE body stream; cold-start replay emits the seeded header
    // immediately. Collect with a deadline (the live loop never ends).
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_millis(250), stream.next()).await
        {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            if buf.contains("\"node_id\":\"node-cs-1\"") {
                break;
            }
        }
    }
    assert!(
        buf.contains("\"node_id\":\"node-cs-1\""),
        "cold-start replay event missing; got: {buf}"
    );
    assert!(
        buf.contains("\"session_id\":\"alpha-cs\""),
        "session-scoped replay missing; got: {buf}"
    );
}

#[tokio::test]
async fn memory_list_filters_by_scope_and_importance() {
    use crate::config::Settings;
    use crate::context::{MemoryEntry, MemoryOrigin, MemoryType};
    use crate::daemon::models::MemoryListQuery;
    use axum::extract::{Query, State};
    use axum::Json;
    use std::sync::Arc;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let mut state = DaemonState::new(app).await;
    // Isolate the global memory pool: the default manager writes global
    // memories to the real `~/.wgenty-code/memory/` regardless of
    // working_dir, so swap in a test manager backed by the tempdir.
    state.memory_manager = Arc::new(crate::context::MemoryManager::new_for_test(
        temp.path().to_path_buf(),
        temp.path().join("global-memory"),
    ));
    let state = Arc::new(state);

    // Seed: one high-importance project memory, one low project, one global.
    let mut hi = MemoryEntry::new(MemoryType::Knowledge, "important project fact");
    hi.importance = 0.9;
    let mut lo = MemoryEntry::new(MemoryType::Session, "trivial project note");
    lo.importance = 0.1;
    let mut gl = MemoryEntry::new(MemoryType::Preference, "global pref");
    gl.importance = 0.8;
    state
        .memory_manager
        .add_memory(hi, MemoryOrigin::Project)
        .await
        .unwrap();
    state
        .memory_manager
        .add_memory(lo, MemoryOrigin::Project)
        .await
        .unwrap();
    state
        .memory_manager
        .add_memory(gl, MemoryOrigin::Global)
        .await
        .unwrap();

    // No filter → all three.
    let Json(all) = list_memory(State(state.clone()), Query(MemoryListQuery::default()))
        .await
        .expect("list all");
    assert_eq!(all.total, 3, "default list should return all 3 memories");

    // Scope=project → only the two project entries.
    let Json(proj) = list_memory(
        State(state.clone()),
        Query(MemoryListQuery {
            scope: Some("project".to_string()),
            ..Default::default()
        }),
    )
    .await
    .expect("list project");
    assert_eq!(proj.total, 2, "project scope should return 2");
    assert!(proj.items.iter().all(|m| m.origin == "project"));

    // Scope=global → one global entry.
    let Json(glob) = list_memory(
        State(state.clone()),
        Query(MemoryListQuery {
            scope: Some("global".to_string()),
            ..Default::default()
        }),
    )
    .await
    .expect("list global");
    assert_eq!(glob.total, 1, "global scope should return 1");
    assert_eq!(glob.items[0].origin, "global");

    // min_importance=0.5 → only the two >= 0.5 entries (hi + global).
    let Json(imp) = list_memory(
        State(state.clone()),
        Query(MemoryListQuery {
            min_importance: Some(0.5),
            ..Default::default()
        }),
    )
    .await
    .expect("list by importance");
    assert_eq!(imp.total, 2, "importance>=0.5 should return 2");
    assert!(imp.items.iter().all(|m| m.entry.importance >= 0.5));
}

#[tokio::test]
async fn memory_prune_dry_run_is_noop() {
    use crate::config::Settings;
    use crate::context::{MemoryEntry, MemoryOrigin, MemoryType};
    use crate::daemon::models::PruneRequest;
    use axum::extract::State;
    use axum::Json;
    use std::sync::Arc;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);

    let entry = MemoryEntry::new(MemoryType::Knowledge, "kept");
    state
        .memory_manager
        .add_memory(entry, MemoryOrigin::Project)
        .await
        .unwrap();

    // Dry-run must not remove anything: before == after.
    let Json(result) = prune_memory(
        State(state.clone()),
        Query(MemoryProjectQuery { project: None }),
        Some(Json(PruneRequest { dry_run: true })),
    )
    .await
    .expect("dry-run prune");
    assert_eq!(result.removed, 0, "dry-run must remove nothing");
    assert_eq!(result.before, result.after);

    // The memory is still there.
    let Json(still) = crate::daemon::handlers::memory_status(
        State(state.clone()),
        Query(MemoryProjectQuery { project: None }),
    )
    .await
    .expect("status");
    assert!(
        still.total_memories >= 1,
        "memory must survive a dry-run prune"
    );
}

// ── Global event producers (daemon-session-orchestration Task 7) ─────────

/// Tempdir-backed DaemonState for global-event tests. All persistent paths
/// derive from the injected AppPaths (hermetic by construction), so no
/// post-construction ProjectRegistry swap is needed.
async fn global_event_test_state() -> DaemonState {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let state = DaemonState::new(crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    ))
    .await;
    state
}

#[tokio::test]
async fn apply_todos_update_broadcasts_full_snapshot() {
    let (state, _temp_guard) = test_app_state_default().await;
    let mut rx = state.global_event_hub.subscribe();
    state
        .apply_todos_update(
            "test-session",
            vec![crate::tasks::TodoItem {
                content: "write plan".into(),
                status: "in_progress".into(),
                active_form: String::new(),
                subagent: None,
            }],
        )
        .await;
    let ev = rx.recv().await.expect("todos event");
    assert_eq!(
        ev.kind,
        crate::daemon::global_events::GlobalEventKind::TodosChanged
    );
    assert_eq!(ev.data["items"][0]["content"], "write plan");
    // Multi-project dimension: clients filter by `project`.
    assert!(ev.data["project"].is_string(), "data: {}", ev.data);
    assert_eq!(ev.data["has_open_items"], true);
    // 快照与 GET /todos 读取同源（route through the same session path）。
    let todo_state = state.todo_state_for_session("test-session").await;
    let todos = todo_state.read().await;
    assert_eq!(todos.items.len(), 1);
}

#[tokio::test]
async fn effective_permission_session_overrides_project() {
    let state = global_event_test_state().await;
    let root = state.effective_session_root("session-a").await;
    state.permission_modes.set(
        root,
        crate::config::RootPermissionMode::AcceptEdits,
        crate::sandbox::EffectiveMode::AcceptEdits,
    );
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-a", None)
                .with_permission_override(crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::Yolo,
                    effective_mode: crate::sandbox::EffectiveMode::Yolo,
                }),
        )
        .await
        .unwrap();
    state
        .session_manager
        .save(&crate::context::memory_session::Session::with_id(
            "session-b",
            None,
        ))
        .await
        .unwrap();

    assert_eq!(
        state.effective_permission("session-a").await.root_mode,
        crate::config::RootPermissionMode::Yolo
    );
    assert_eq!(
        state.effective_permission("session-b").await.root_mode,
        crate::config::RootPermissionMode::AcceptEdits
    );
}

#[tokio::test]
async fn execute_tool_session_normal_does_not_inherit_project_yolo() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    state.permission_modes.set(
        state.projects.main_root(),
        crate::config::RootPermissionMode::Yolo,
        crate::sandbox::EffectiveMode::Yolo,
    );
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-normal", None)
                .with_permission_override(crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::Normal,
                    effective_mode: crate::sandbox::EffectiveMode::Normal,
                }),
        )
        .await
        .unwrap();
    let target = temp.path().join("must-not-exist.txt");

    let Json(response) = execute_tool(
        State(state),
        Json(crate::daemon::models::ExecuteToolRequest {
            tool_name: "file_write".into(),
            arguments: serde_json::json!({
                "path": target,
                "content": "session override must win"
            }),
            session_id: Some("session-normal".into()),
            turn_id: None,
        }),
    )
    .await
    .expect("permission Ask is a successful API response");

    assert!(response.permission_required.is_some());
    assert!(!response.success);
    assert!(!target.exists());
}

#[cfg(unix)] // `echo` tool is a Unix shell builtin; Windows test spawns lack it.
#[tokio::test]
async fn execute_tool_appends_ready_subagent_hint_only_when_a_group_is_ready() {
    use axum::extract::State;
    use axum::Json;

    fn echo_request() -> crate::daemon::models::ExecuteToolRequest {
        crate::daemon::models::ExecuteToolRequest {
            tool_name: "start_shell_session".into(),
            arguments: serde_json::json!({
                "command": "echo hint-probe",
                "yield_time_ms": 2000
            }),
            session_id: Some("s".into()),
            turn_id: None,
        }
    }

    let state = Arc::new(global_event_test_state().await);

    // No ready group: no hint.
    let Json(plain) = execute_tool(State(state.clone()), Json(echo_request()))
        .await
        .expect("tool executes");
    let content = plain.content.expect("echo tool returns content");
    assert!(
        !content.contains("<reminder>"),
        "no ready group must not append a hint: {content}"
    );

    // Make the session's root group ready: reserve a child, finish it.
    let root = state.root_context("s").await.expect("root context");
    let group = state
        .coordinator
        .create_root_task_group(
            &root,
            "turn-1",
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await
        .expect("root group");
    let child = state
        .coordinator
        .reserve_child_in_group(&root, crate::agent::SpawnChildRequest::new("work"), group)
        .await
        .expect("reserve child");
    state
        .coordinator
        .finish_child(
            &child.context,
            crate::agent::ChildTerminal::completed("done"),
        )
        .await
        .expect("finish child");

    let Json(hinted) = execute_tool(State(state), Json(echo_request()))
        .await
        .expect("tool executes");
    let content = hinted.content.expect("echo tool returns content");
    assert!(
        content.contains("hint-probe"),
        "original content must survive: {content}"
    );
    assert!(
        content
            .contains("<reminder>1 background subagent result(s) are ready and will be delivered"),
        "ready group must append the hint: {content}"
    );
}

#[tokio::test]
async fn execute_tool_session_yolo_overrides_project_normal() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    state.permission_modes.set(
        state.projects.main_root(),
        crate::config::RootPermissionMode::Normal,
        crate::sandbox::EffectiveMode::Normal,
    );
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-yolo", None)
                .with_permission_override(crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::Yolo,
                    effective_mode: crate::sandbox::EffectiveMode::Yolo,
                }),
        )
        .await
        .unwrap();
    let target = temp.path().join("written.txt");

    let Json(response) = execute_tool(
        State(state),
        Json(crate::daemon::models::ExecuteToolRequest {
            tool_name: "file_write".into(),
            arguments: serde_json::json!({
                "path": &target,
                "content": "session override must win"
            }),
            session_id: Some("session-yolo".into()),
            turn_id: None,
        }),
    )
    .await
    .expect("Yolo auto-approval executes the tool");

    assert!(response.permission_required.is_none());
    assert!(response.success, "tool error: {:?}", response.error);
    assert_eq!(
        std::fs::read_to_string(target).unwrap(),
        "session override must win"
    );
}

#[tokio::test]
async fn set_permission_mode_scopes_override_to_session() {
    let mut state = global_event_test_state().await;
    state.permission_modes = crate::permissions::PermissionModeStore::new();
    let root = state.effective_session_root("session-a").await;
    state.permission_modes.set(
        root,
        crate::config::RootPermissionMode::AcceptEdits,
        crate::sandbox::EffectiveMode::AcceptEdits,
    );
    for session_id in ["session-a", "session-b"] {
        state
            .session_manager
            .save(&crate::context::memory_session::Session::with_id(
                session_id, None,
            ))
            .await
            .unwrap();
    }
    let state = Arc::new(state);

    let _ = set_permission_mode(
        State(state.clone()),
        Json(crate::daemon::models::SetPermissionModeRequest {
            mode: Some(crate::config::RootPermissionMode::Yolo),
            effective_mode: None,
            reset: false,
            session_id: Some("session-a".to_string()),
        }),
    )
    .await
    .unwrap();

    assert_eq!(
        state.effective_permission("session-a").await.root_mode,
        crate::config::RootPermissionMode::Yolo
    );
    assert_eq!(
        state.effective_permission("session-b").await.root_mode,
        crate::config::RootPermissionMode::AcceptEdits
    );
    let saved = state
        .session_manager
        .load("session-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.permission_override.unwrap().root_mode,
        crate::config::RootPermissionMode::Yolo
    );
}

#[tokio::test]
async fn set_permission_mode_keeps_runtime_plan_but_persists_derived_mode() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    state
        .session_manager
        .save(&crate::context::memory_session::Session::with_id(
            "session-a",
            None,
        ))
        .await
        .unwrap();

    let Json(response) = set_permission_mode(
        State(state.clone()),
        Json(crate::daemon::models::SetPermissionModeRequest {
            mode: Some(crate::config::RootPermissionMode::Normal),
            effective_mode: Some(crate::sandbox::EffectiveMode::Plan),
            reset: false,
            session_id: Some("session-a".to_string()),
        }),
    )
    .await
    .unwrap();

    assert_eq!(response["effective_mode"], "plan");
    assert_eq!(
        state.effective_permission("session-a").await.effective_mode,
        crate::sandbox::EffectiveMode::Plan
    );
    let current = state
        .session_manager
        .load("session-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        current.permission_override.unwrap().effective_mode,
        crate::sandbox::EffectiveMode::Plan
    );

    let sessions_dir = state
        .projects
        .main_root()
        .join(".wgenty-code")
        .join("sessions");
    let raw: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(sessions_dir.join("session-a.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(raw["permission_override"]["effective_mode"], "normal");
    let restarted = crate::context::memory_session::SessionManager::with_dir(sessions_dir)
        .load("session-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restarted.permission_override.unwrap().effective_mode,
        crate::sandbox::EffectiveMode::Normal
    );
}

#[tokio::test]
async fn set_permission_mode_rejects_unsafe_session_id_without_writing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    let session_id = temp.path().join("escaped").to_string_lossy().into_owned();

    let result = set_permission_mode(
        State(state),
        Json(crate::daemon::models::SetPermissionModeRequest {
            mode: Some(crate::config::RootPermissionMode::Yolo),
            effective_mode: None,
            reset: false,
            session_id: Some(session_id),
        }),
    )
    .await;

    let (status, _) = result.expect_err("unsafe session id must be rejected");
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "path-traversal ids are a client bug, not a storage failure"
    );
    assert!(!temp.path().join("escaped.json").exists());
}

#[tokio::test]
async fn set_permission_mode_bumps_session_version_and_keeps_messages() {
    let mut state = global_event_test_state().await;
    state.permission_modes = crate::permissions::PermissionModeStore::new();
    let mut session = crate::context::memory_session::Session::with_id("session-a", None);
    session.add_message("user", "hello");
    state.session_manager.save(&session).await.unwrap();
    let state = Arc::new(state);

    let _ = set_permission_mode(
        State(state.clone()),
        Json(crate::daemon::models::SetPermissionModeRequest {
            mode: Some(crate::config::RootPermissionMode::Yolo),
            effective_mode: None,
            reset: false,
            session_id: Some("session-a".to_string()),
        }),
    )
    .await
    .unwrap();

    let saved = state
        .session_manager
        .load("session-a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.version, 1,
        "a permission write is a persisted write and must bump the session version"
    );
    assert_eq!(
        saved.messages.len(),
        1,
        "the targeted override write must not drop concurrent message data"
    );
    assert_eq!(
        saved.permission_override.unwrap().root_mode,
        crate::config::RootPermissionMode::Yolo
    );
}

/// A fake home keeps daemon construction isolated from the developer's config.
#[tokio::test]
#[serial_test::serial]
async fn set_permission_mode_broadcasts_mode_changed() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().expect("tempdir");
    let fake_home = tempfile::tempdir().expect("fake home");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let prev_wgenty_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());

    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: fake_home.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    let mut rx = state.global_event_hub.subscribe();
    let Json(resp) = set_permission_mode(
        State(state.clone()),
        Json(crate::daemon::models::SetPermissionModeRequest {
            mode: Some(crate::config::agent::RootPermissionMode::Yolo),
            effective_mode: None,
            reset: false,
            session_id: Some("s1".to_string()),
        }),
    )
    .await
    .expect("set_permission_mode with session_id");

    let ev = rx.recv().await.expect("mode event");
    let assertions = (
        resp["success"].clone(),
        ev.data["session_id"].clone(),
        ev.data["mode"].clone(),
        // Derived from the root mode when effective_mode is omitted.
        ev.data["effective_mode"].clone(),
    );
    match prev_wgenty_home {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    assert_eq!(assertions.0, true);
    assert_eq!(
        ev.kind,
        crate::daemon::global_events::GlobalEventKind::ModeChanged
    );
    assert_eq!(assertions.1, "s1");
    assert_eq!(assertions.2, "yolo");
    assert_eq!(assertions.3, "yolo");
}

fn permission_request_from_json(
    value: serde_json::Value,
) -> crate::daemon::models::SetPermissionModeRequest {
    let parsed = serde_json::from_value(value);
    assert!(
        parsed.is_ok(),
        "permission request must deserialize: {:?}",
        parsed.err()
    );
    parsed.unwrap()
}

#[tokio::test]
async fn permission_mode_reset_restores_fallback_without_touching_other_sessions() {
    let mut state = global_event_test_state().await;
    state.permission_modes = crate::permissions::PermissionModeStore::new();
    let root = state.effective_session_root("session-a").await;
    state.permission_modes.set(
        root.clone(),
        crate::config::RootPermissionMode::AcceptEdits,
        crate::sandbox::EffectiveMode::AcceptEdits,
    );
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-a", None)
                .with_permission_override(crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::Yolo,
                    effective_mode: crate::sandbox::EffectiveMode::Yolo,
                }),
        )
        .await
        .unwrap();
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-b", None)
                .with_permission_override(crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::Normal,
                    effective_mode: crate::sandbox::EffectiveMode::Normal,
                }),
        )
        .await
        .unwrap();
    let state = Arc::new(state);
    let mut rx = state.global_event_hub.subscribe();

    let axum::Json(response) = set_permission_mode(
        State(state.clone()),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": "session-a",
            "reset": true,
        }))),
    )
    .await
    .expect("reset without a dummy mode succeeds");

    assert_eq!(response["success"], true);
    assert_eq!(response["session_id"], "session-a");
    assert_eq!(response["mode"], "accept_edits");
    assert_eq!(response["effective_mode"], "accept_edits");
    assert_eq!(response["reset"], true);
    let event = rx.recv().await.expect("mode reset event");
    assert_eq!(
        event.kind,
        crate::daemon::global_events::GlobalEventKind::ModeChanged
    );
    assert_eq!(event.data["session_id"], "session-a");
    assert_eq!(event.data["mode"], "accept_edits");
    assert_eq!(event.data["effective_mode"], "accept_edits");
    assert_eq!(event.data["reset"], true);

    let session_a = state
        .session_manager
        .load("session-a")
        .await
        .unwrap()
        .unwrap();
    let session_b = state
        .session_manager
        .load("session-b")
        .await
        .unwrap()
        .unwrap();
    assert!(session_a.permission_override.is_none());
    assert_eq!(
        session_b.permission_override.unwrap().root_mode,
        crate::config::RootPermissionMode::Normal
    );
    assert_eq!(
        state.permission_modes.get(&root).root_mode,
        crate::config::RootPermissionMode::AcceptEdits
    );

    let axum::Json(second) = set_permission_mode(
        State(state.clone()),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": "session-a",
            "reset": true,
        }))),
    )
    .await
    .expect("repeated reset is idempotent");
    assert_eq!(second["mode"], "accept_edits");
    assert!(state
        .session_manager
        .load("session-a")
        .await
        .unwrap()
        .unwrap()
        .permission_override
        .is_none());

    let _ = set_permission_mode(
        State(state.clone()),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": "unknown-session",
            "reset": true,
        }))),
    )
    .await
    .expect("unknown session reset succeeds without creating a record");
    assert!(state.resolve_session("unknown-session").await.is_none());
}

#[tokio::test]
async fn permission_mode_set_still_requires_mode_when_reset_is_absent() {
    let state = Arc::new(global_event_test_state().await);
    let result = set_permission_mode(
        State(state),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": "session-a",
        }))),
    )
    .await;
    let (status, body) = result.expect_err("a non-reset request requires mode");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body.0, serde_json::json!({"error": "mode required"}));
}

#[tokio::test]
async fn permission_mode_reset_rejects_mode_fields_without_breaking_reset_or_set() {
    let state = Arc::new(global_event_test_state().await);
    let result = set_permission_mode(
        State(state.clone()),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": "session-a",
            "reset": true,
            "mode": "yolo",
            "effective_mode": "plan",
        }))),
    )
    .await;
    let (status, body) = result.expect_err("reset must reject ambiguous mode fields");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body.0,
        serde_json::json!({"error": "reset cannot be combined with mode or effective_mode"})
    );

    let reset = set_permission_mode(
        State(state.clone()),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": "session-a",
            "reset": true,
        }))),
    )
    .await;
    assert!(reset.is_ok(), "an ordinary reset remains valid");

    let set = set_permission_mode(
        State(state),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": "session-a",
            "mode": "yolo",
        }))),
    )
    .await;
    assert!(set.is_ok(), "the legacy set request remains valid");
}

#[tokio::test]
async fn permission_mode_reset_rejects_unsafe_session_id_without_writing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    let session_id = temp.path().join("escaped").to_string_lossy().into_owned();

    let result = set_permission_mode(
        State(state),
        Json(permission_request_from_json(serde_json::json!({
            "session_id": session_id,
            "reset": true,
        }))),
    )
    .await;
    let (status, _) = result.expect_err("unsafe reset session id must be rejected");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!temp.path().join("escaped.json").exists());
}

#[tokio::test]
async fn override_metadata_distinguishes_equal_values_from_no_override() {
    use axum::extract::Query;

    let temp = tempfile::tempdir().unwrap();
    let app = crate::state::AppState::with_paths(
        provider_test_settings(temp.path()),
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-a", None)
                .with_model_override(crate::config::models::ActiveModelRef {
                    provider: "zhipu".to_string(),
                    model: "glm-5.3".to_string(),
                })
                .with_permission_override(crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::Normal,
                    effective_mode: crate::sandbox::EffectiveMode::Normal,
                }),
        )
        .await
        .unwrap();
    state
        .session_manager
        .save(&crate::context::memory_session::Session::with_id(
            "session-b",
            None,
        ))
        .await
        .unwrap();

    let mut model_flags = Vec::new();
    for session_id in [None, Some("session-a"), Some("session-b")] {
        let response = list_models(
            State(state.clone()),
            Query(ListModelsQuery {
                session_id: session_id.map(str::to_string),
            }),
        )
        .await;
        model_flags.push(serde_json::to_value(response.0).unwrap()["is_override"].clone());
    }
    let mut permission_flags = Vec::new();
    for session_id in ["session-a", "session-b"] {
        let axum::Json(response) = get_permission_mode(
            State(state.clone()),
            Query(crate::daemon::models::PermissionModeQuery {
                session_id: Some(session_id.to_string()),
            }),
        )
        .await
        .unwrap();
        permission_flags.push(response["is_override"].clone());
    }

    assert_eq!(
        model_flags,
        vec![
            serde_json::json!(false),
            serde_json::json!(true),
            serde_json::json!(false)
        ],
        "model override metadata must come from the session record, not value equality"
    );
    assert_eq!(
        permission_flags,
        vec![serde_json::json!(true), serde_json::json!(false)],
        "permission override metadata must come from the session record, not value equality"
    );
}

#[tokio::test]
async fn list_models_effective_and_override_share_session_snapshot() {
    use axum::extract::Query;

    let server = crate::daemon::catalog::test_support::MockCatalogServer::start_with_delay(
        200,
        &[],
        std::time::Duration::from_secs(2),
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut settings = provider_test_settings(temp.path());
    {
        let zhipu = settings.models.providers.get_mut("zhipu").unwrap();
        zhipu.base_url = server.base_url.clone();
        zhipu.api_key = Some("snapshot-test-key".to_string());
    }
    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-a", None)
                .with_model_override(crate::config::models::ActiveModelRef {
                    provider: "zhipu".to_string(),
                    model: "glm-5.2".to_string(),
                }),
        )
        .await
        .unwrap();

    let get_state = state.clone();
    let get = tokio::spawn(async move {
        list_models(
            State(get_state),
            Query(ListModelsQuery {
                session_id: Some("session-a".to_string()),
            }),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while server.hits() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("models GET reached the delayed catalog read");
    state
        .session_manager
        .update_session_record("session-a", |session| {
            session.model_override = None;
        })
        .await
        .expect("reset during catalog read");

    let response = tokio::time::timeout(std::time::Duration::from_secs(4), get)
        .await
        .expect("models GET completes")
        .expect("models GET task")
        .0;
    let active_model = response
        .providers
        .iter()
        .flat_map(|provider| provider.models.iter())
        .find(|model| model.active)
        .map(|model| model.name.as_str());
    assert!(
        matches!(
            (active_model, response.is_override),
            (Some("glm-5.2"), true) | (Some("glm-5.3"), false)
        ),
        "effective model and override flag must describe one Session snapshot: active={active_model:?}, is_override={}",
        response.is_override
    );
}

/// Provider-grouped settings shared by the v2 `/models` suite: two vendors
/// (zhipu with two models, anthropic with one), global active = zhipu/glm-5.3.
fn provider_test_settings(workdir: &std::path::Path) -> crate::config::Settings {
    use crate::config::models::{ActiveModelRef, ModelTier, ProviderGroup, ProviderModel};
    let mk_model = |name: &str, tier: Option<ModelTier>| ProviderModel {
        name: name.to_string(),
        profile_key: None,
        tier,
        api_key: None,
        base_url: None,
        context_window: None,
        temperature: None,
    };
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = workdir.to_path_buf();
    settings.models.providers.insert(
        "zhipu".to_string(),
        ProviderGroup {
            display_name: Some("Zhipu AI".to_string()),
            base_url: "http://127.0.0.1:9".to_string(),
            api_key: None,
            protocol: Some("openai".to_string()),
            models: vec![
                mk_model("glm-5.2", None),
                mk_model("glm-5.3", Some(ModelTier::Heavy)),
            ],
        },
    );
    settings.models.providers.insert(
        "anthropic".to_string(),
        ProviderGroup {
            display_name: None,
            base_url: "https://api.anthropic.com".to_string(),
            api_key: None,
            protocol: Some("anthropic".to_string()),
            models: vec![mk_model("claude-sonnet-4-5", None)],
        },
    );
    settings.models.active_model = Some(ActiveModelRef {
        provider: "zhipu".to_string(),
        model: "glm-5.3".to_string(),
    });
    settings.models.main = settings
        .models
        .resolve_endpoint("zhipu", "glm-5.3")
        .expect("seed active endpoint resolves");
    settings
}

/// Seed the on-disk `settings.json` under `fake_home` with `settings` (the
/// handler's load-from-disk path must find the same provider catalog) and
/// return the written bytes for later untouched-assertions.
fn seed_settings_disk(fake_home: &std::path::Path, settings: &crate::config::Settings) -> String {
    let cfg_dir = fake_home.join(".wgenty-code");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let raw = serde_json::to_string_pretty(settings).unwrap();
    std::fs::write(cfg_dir.join("settings.json"), &raw).unwrap();
    raw
}

#[tokio::test]
#[serial_test::serial]
async fn hanging_catalogs_do_not_block_manual_models_and_fetch_concurrently() {
    use axum::extract::{Query, State};
    use axum::Json;

    let server = crate::daemon::catalog::test_support::MockCatalogServer::start_with_delay(
        200,
        &["dynamic-model"],
        std::time::Duration::from_secs(60),
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let mut settings = provider_test_settings(temp.path());
    for group in settings.models.providers.values_mut() {
        group.base_url = server.base_url.clone();
        group.api_key = Some("catalog-test-key".to_string());
        group.protocol = Some("openai".to_string());
    }
    let previous_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        let state = Arc::new(
            DaemonState::new(crate::state::AppState::with_paths(
                settings,
                crate::utils::AppPaths {
                    config_dir: fake_home.path().join(".wgenty-code"),
                },
            ))
            .await,
        );
        let Json(response) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            list_models(
                State(state.clone()),
                Query(ListModelsQuery { session_id: None }),
            ),
        )
        .await
        .expect("hanging catalogs must not block the manual catalog");
        let names: Vec<&str> = response
            .providers
            .iter()
            .flat_map(|provider| provider.models.iter())
            .map(|model| model.name.as_str())
            .collect();
        assert!(names.contains(&"glm-5.3"));
        assert!(names.contains(&"claude-sonnet-4-5"));
        assert_eq!(server.hits(), 2);
        assert_eq!(
            server.max_concurrent(),
            2,
            "independent provider catalogs must not be fetched serially"
        );

        let switched = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            switch_model(
                State(state),
                Json(SwitchModelRequest {
                    provider: "zhipu".to_string(),
                    model: "glm-5.3".to_string(),
                    profile: None,
                    session_id: Some("manual-during-hang".to_string()),
                }),
            ),
        )
        .await
        .expect("manual model switch must not wait for catalog refresh")
        .expect("manual model remains switchable");
        assert!(switched.success);
    }
    .await;
    match previous_home {
        Some(value) => std::env::set_var("WGENTY_HOME", value),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

/// v2 `GET /models`: vendor-grouped projection of `models.providers`, sorted
/// by group key then model name, with the global `active_model` pair marked
/// `active` (no session scope). Manual settings entries are `configured`.
#[tokio::test]
async fn list_models_v2_groups_and_marks_active() {
    use axum::extract::{Query, State};

    let temp = tempfile::tempdir().unwrap();
    let app = crate::state::AppState::with_paths(
        provider_test_settings(temp.path()),
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);

    let axum::Json(list) = list_models(
        State(state.clone()),
        Query(ListModelsQuery { session_id: None }),
    )
    .await;

    // Groups sorted by key; display_name falls back to the key.
    let keys: Vec<&str> = list.providers.iter().map(|p| p.key.as_str()).collect();
    assert_eq!(keys, vec!["anthropic", "zhipu"]);
    assert_eq!(list.providers[0].display_name, "anthropic");
    let zhipu = &list.providers[1];
    assert_eq!(zhipu.display_name, "Zhipu AI");
    assert_eq!(zhipu.protocol.as_deref(), Some("openai"));

    // Manual and built-in rows merge by name; only manual rows are configured.
    let names: Vec<&str> = zhipu.models.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["glm-5.2", "glm-5.3", "glm-5.3-air", "glm-5.3-flash"]
    );
    assert!(zhipu.models[0].configured && zhipu.models[1].configured);
    assert!(!zhipu.models[2].configured && !zhipu.models[3].configured);
    assert_eq!(zhipu.models[1].tier.as_deref(), Some("heavy"));

    // Global active_model (zhipu/glm-5.3) is the only marked row.
    assert!(zhipu.models[1].active, "global active must be marked");
    assert!(!zhipu.models[0].active);
    assert!(!list.providers[0].models[0].active);
}

/// `POST /model/switch` with `session_id` writes ONLY the session override:
/// no global live-handle change, no settings.json write, and a ModelChanged
/// broadcast carrying the session_id. `GET /models?session_id=` then marks
/// the synthesized (override) pair active instead of the global one.
#[tokio::test]
#[serial_test::serial]
async fn switch_model_with_session_writes_override_only() {
    use axum::extract::{Query, State};
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let settings = provider_test_settings(temp.path());
    let disk_before = seed_settings_disk(fake_home.path(), &settings);

    let prev_wgenty_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        let state = Arc::new(
            DaemonState::new(crate::state::AppState::with_paths(
                settings,
                crate::utils::AppPaths {
                    config_dir: fake_home.path().join(".wgenty-code"),
                },
            ))
            .await,
        );
        state
            .session_manager
            .save(&crate::context::memory_session::Session::with_id(
                "session-a",
                None,
            ))
            .await
            .unwrap();
        let mut rx = state.global_event_hub.subscribe();

        let resp = switch_model(
            State(state.clone()),
            Json(SwitchModelRequest {
                provider: "zhipu".to_string(),
                model: "glm-5.2".to_string(),
                profile: None,
                session_id: Some("session-a".to_string()),
            }),
        )
        .await
        .expect("session-scoped switch");
        assert!(resp.success);
        assert_eq!(resp.model_name, "glm-5.2");

        // Override persisted on the session record only (targeted write).
        let saved = state
            .session_manager
            .load("session-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.model_override,
            Some(crate::config::models::ActiveModelRef {
                provider: "zhipu".to_string(),
                model: "glm-5.2".to_string(),
            })
        );

        // Global live handle untouched.
        {
            let s = state.settings_handle.read().expect("lock poisoned");
            assert_eq!(s.models.active_model.as_ref().unwrap().model, "glm-5.3");
        }

        // Global settings.json byte-for-byte unchanged (no disk persist).
        assert_eq!(
            std::fs::read_to_string(fake_home.path().join(".wgenty-code/settings.json")).unwrap(),
            disk_before,
            "session-scoped switch must not persist global settings"
        );

        // Broadcast carries the session scope + effective model.
        let ev = rx.recv().await.expect("model event");
        assert_eq!(
            ev.kind,
            crate::daemon::global_events::GlobalEventKind::ModelChanged
        );
        assert_eq!(ev.data["session_id"], "session-a");
        assert_eq!(ev.data["provider"], "zhipu");
        assert_eq!(ev.data["model_name"], "glm-5.2");

        // Session resolution applies the override; a second session keeps
        // the global default.
        assert_eq!(
            state
                .resolve_session_model("session-a")
                .await
                .expect("session override resolves")
                .models
                .main
                .name,
            "glm-5.2"
        );

        // ?session_id= active follows the synthesized value: the override's
        // (provider, model) pair is the only marked row.
        let axum::Json(list) = list_models(
            State(state.clone()),
            Query(ListModelsQuery {
                session_id: Some("session-a".to_string()),
            }),
        )
        .await;
        let zhipu = list.providers.iter().find(|p| p.key == "zhipu").unwrap();
        assert!(
            zhipu
                .models
                .iter()
                .find(|m| m.name == "glm-5.2")
                .unwrap()
                .active
        );
        assert!(
            !zhipu
                .models
                .iter()
                .find(|m| m.name == "glm-5.3")
                .unwrap()
                .active
        );
    }
    .await;
    match prev_wgenty_home {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

/// `POST /model/switch` WITHOUT session_id keeps the global semantics:
/// `active_model` + runtime `main` updated on the live handle, persisted to
/// settings.json, and broadcast without a session scope. Switching back
/// restores the original endpoint (non-destructive round trip).
#[tokio::test]
#[serial_test::serial]
async fn switch_model_without_session_preserves_global_path() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let settings = provider_test_settings(temp.path());
    seed_settings_disk(fake_home.path(), &settings);

    let prev_wgenty_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        let state = Arc::new(
            DaemonState::new(crate::state::AppState::with_paths(
                settings,
                crate::utils::AppPaths {
                    config_dir: fake_home.path().join(".wgenty-code"),
                },
            ))
            .await,
        );
        let mut rx = state.global_event_hub.subscribe();

        let resp = switch_model(
            State(state.clone()),
            Json(SwitchModelRequest {
                provider: "anthropic".to_string(),
                model: "claude-sonnet-4-5".to_string(),
                profile: None,
                session_id: None,
            }),
        )
        .await
        .expect("global switch");
        assert!(resp.success);
        assert_eq!(resp.model_name, "claude-sonnet-4-5");

        // Live handle: active_model + main runtime cache follow the switch.
        {
            let s = state.settings_handle.read().expect("lock poisoned");
            assert_eq!(
                s.models.active_model,
                Some(crate::config::models::ActiveModelRef {
                    provider: "anthropic".to_string(),
                    model: "claude-sonnet-4-5".to_string(),
                })
            );
            assert_eq!(s.models.main.name, "claude-sonnet-4-5");
        }

        // Persisted to disk in the new format (no legacy main).
        let disk_raw =
            std::fs::read_to_string(fake_home.path().join(".wgenty-code/settings.json")).unwrap();
        let disk: serde_json::Value = serde_json::from_str(&disk_raw).unwrap();
        assert!(disk["models"].get("main").is_none());
        assert_eq!(disk["models"]["active_model"]["provider"], "anthropic");
        assert_eq!(disk["models"]["active_model"]["model"], "claude-sonnet-4-5");

        // Global broadcast carries the model but no session scope.
        let ev = rx.recv().await.expect("model event");
        assert_eq!(
            ev.kind,
            crate::daemon::global_events::GlobalEventKind::ModelChanged
        );
        assert_eq!(ev.data["provider"], "anthropic");
        assert_eq!(ev.data["model_name"], "claude-sonnet-4-5");
        assert!(
            ev.data.get("session_id").is_none(),
            "global switch is not session-scoped"
        );

        // Switch back: original endpoint restored (non-destructive).
        let resp = switch_model(
            State(state.clone()),
            Json(SwitchModelRequest {
                provider: "zhipu".to_string(),
                model: "glm-5.3".to_string(),
                profile: None,
                session_id: None,
            }),
        )
        .await
        .expect("switch back");
        assert_eq!(resp.model_name, "glm-5.3");
        {
            let s = state.settings_handle.read().expect("lock poisoned");
            assert_eq!(s.models.main.name, "glm-5.3");
        }
    }
    .await;
    match prev_wgenty_home {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

fn legacy_switch_request(profile: &str, session_id: Option<&str>) -> SwitchModelRequest {
    serde_json::from_value(serde_json::json!({
        "profile": profile,
        "session_id": session_id,
    }))
    .expect("legacy switch request deserializes")
}

/// A migrated legacy profile key resolves to its canonical provider/model
/// pair on both switch paths, without changing their session/global scope.
#[tokio::test]
#[serial_test::serial]
async fn switch_model_legacy_profile_key_preserves_switch_scope() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let mut settings = provider_test_settings(temp.path());
    settings
        .models
        .providers
        .get_mut("zhipu")
        .unwrap()
        .models
        .iter_mut()
        .find(|model| model.name == "glm-5.2")
        .unwrap()
        .profile_key = Some("legacy-glm".to_string());
    let disk_before = seed_settings_disk(fake_home.path(), &settings);

    let prev_wgenty_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        let state = Arc::new(
            DaemonState::new(crate::state::AppState::with_paths(
                settings,
                crate::utils::AppPaths {
                    config_dir: fake_home.path().join(".wgenty-code"),
                },
            ))
            .await,
        );
        state
            .session_manager
            .save(&crate::context::memory_session::Session::with_id(
                "session-a",
                None,
            ))
            .await
            .unwrap();

        let resp = switch_model(
            State(state.clone()),
            Json(legacy_switch_request("legacy-glm", Some("session-a"))),
        )
        .await
        .expect("legacy session-scoped switch");
        assert_eq!(resp.provider.as_deref(), Some("zhipu"));
        assert_eq!(resp.model_name, "glm-5.2");
        let saved = state
            .session_manager
            .load("session-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.model_override,
            Some(crate::config::models::ActiveModelRef {
                provider: "zhipu".to_string(),
                model: "glm-5.2".to_string(),
            })
        );
        assert_eq!(
            state
                .settings_handle
                .read()
                .expect("lock poisoned")
                .models
                .active_model
                .as_ref()
                .unwrap()
                .model,
            "glm-5.3"
        );
        assert_eq!(
            std::fs::read_to_string(fake_home.path().join(".wgenty-code/settings.json")).unwrap(),
            disk_before,
            "legacy session switch must not persist global settings"
        );

        let resp = switch_model(
            State(state.clone()),
            Json(legacy_switch_request("legacy-glm", None)),
        )
        .await
        .expect("legacy global switch");
        assert_eq!(resp.provider.as_deref(), Some("zhipu"));
        assert_eq!(resp.model_name, "glm-5.2");
        assert_eq!(
            state
                .settings_handle
                .read()
                .expect("lock poisoned")
                .models
                .active_model,
            Some(crate::config::models::ActiveModelRef {
                provider: "zhipu".to_string(),
                model: "glm-5.2".to_string(),
            })
        );
        let disk: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(fake_home.path().join(".wgenty-code/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(disk["models"]["active_model"]["provider"], "zhipu");
        assert_eq!(disk["models"]["active_model"]["model"], "glm-5.2");
    }
    .await;
    match prev_wgenty_home {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

/// Legacy compatibility is keyed only by the preserved profile key; a bare
/// model name must not trigger cross-provider name guessing.
#[tokio::test]
async fn switch_model_legacy_profile_does_not_guess_bare_model_name() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let app = crate::state::AppState::with_paths(
        provider_test_settings(temp.path()),
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);

    let (status, _) = switch_model(State(state), Json(legacy_switch_request("glm-5.2", None)))
        .await
        .expect_err("a bare model name is not a legacy profile key");
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// `POST /api/v1/model/reset` clears the session's model override: the
/// session falls back to the global default, the version bumps (persisted
/// write), and the ModelChanged broadcast carries the session_id so clients
/// refresh that session's display.
#[tokio::test]
async fn model_reset_clears_override() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let app = crate::state::AppState::with_paths(
        provider_test_settings(temp.path()),
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    state
        .session_manager
        .save(
            &crate::context::memory_session::Session::with_id("session-a", None)
                .with_model_override(crate::config::models::ActiveModelRef {
                    provider: "zhipu".to_string(),
                    model: "glm-5.2".to_string(),
                }),
        )
        .await
        .unwrap();
    let mut rx = state.global_event_hub.subscribe();

    let axum::Json(resp) = reset_session_model(
        State(state.clone()),
        Json(ResetSessionModelRequest {
            session_id: "session-a".to_string(),
        }),
    )
    .await
    .expect("reset");
    assert_eq!(resp["success"], true);
    assert_eq!(resp["session_id"], "session-a");

    // Override cleared on the persisted record; version bumped by the write.
    let saved = state
        .session_manager
        .load("session-a")
        .await
        .unwrap()
        .unwrap();
    assert!(
        saved.model_override.is_none(),
        "reset must clear the model override"
    );
    assert_eq!(saved.version, 1, "reset is a persisted write");

    // Effective model falls back to the global default.
    assert_eq!(
        state
            .resolve_session_model("session-a")
            .await
            .expect("global fallback resolves after reset")
            .models
            .main
            .name,
        "glm-5.3"
    );

    // Broadcast is session-scoped so only that session's display updates.
    let ev = rx.recv().await.expect("model event after reset");
    assert_eq!(
        ev.kind,
        crate::daemon::global_events::GlobalEventKind::ModelChanged
    );
    assert_eq!(ev.data["session_id"], "session-a");
    assert_eq!(ev.data["model_name"], "glm-5.3");
}

#[tokio::test]
async fn model_reset_broadcasts_legacy_fallback_with_null_provider() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings.models.active_model = None;
    settings.models.main.name = "legacy-main".to_string();
    settings.models.main.provider = None;
    let state = Arc::new(
        DaemonState::new(crate::state::AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        ))
        .await,
    );
    let mut rx = state.global_event_hub.subscribe();

    let _ = reset_session_model(
        State(state),
        Json(ResetSessionModelRequest {
            session_id: "legacy-session".to_string(),
        }),
    )
    .await
    .expect("legacy reset succeeds");

    let event = rx.recv().await.expect("model reset event");
    assert_eq!(event.data["session_id"], "legacy-session");
    assert_eq!(event.data["provider"], serde_json::Value::Null);
    assert_eq!(event.data["model_name"], "legacy-main");
    assert_eq!(event.data["reset"], true);
}

/// Session-scoped model endpoints reject unsafe session ids at the handler
/// entry (path traversal / absolute paths) with 400 and never touch storage —
/// same pattern as `set_permission_mode`.
#[tokio::test]
async fn model_switch_and_reset_reject_unsafe_session_id() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let app = crate::state::AppState::with_paths(
        provider_test_settings(temp.path()),
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let session_id = temp.path().join("escaped").to_string_lossy().into_owned();

    let result = switch_model(
        State(state.clone()),
        Json(SwitchModelRequest {
            provider: "zhipu".to_string(),
            model: "glm-5.2".to_string(),
            profile: None,
            session_id: Some(session_id.clone()),
        }),
    )
    .await;
    let (status, _) = result.expect_err("unsafe session id must be rejected");
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let result = reset_session_model(
        State(state.clone()),
        Json(ResetSessionModelRequest { session_id }),
    )
    .await;
    let (status, _) = result.expect_err("unsafe session id must be rejected");
    assert_eq!(status, StatusCode::BAD_REQUEST);

    assert!(
        !temp.path().join("escaped.json").exists(),
        "a rejected id must not create a session file"
    );
}

/// An unknown (provider, model) pair is a 400 whose body lists the available
/// `provider/model` selections — actionable for the picker, on both the
/// session-scoped and the global path.
#[tokio::test]
async fn switch_model_unknown_pair_returns_400_listing_models() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let app = crate::state::AppState::with_paths(
        provider_test_settings(temp.path()),
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);

    for session_id in [None, Some("session-a".to_string())] {
        let (status, body) = switch_model(
            State(state.clone()),
            Json(SwitchModelRequest {
                provider: "zhipu".to_string(),
                model: "nonexistent".to_string(),
                profile: None,
                session_id: session_id.clone(),
            }),
        )
        .await
        .expect_err("unknown pair must be rejected");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            body.contains("anthropic/claude-sonnet-4-5")
                && body.contains("zhipu/glm-5.3")
                && body.contains("zhipu/glm-5.2"),
            "error must list every available provider/model pair: {body}"
        );
    }
}

#[tokio::test]
async fn claim_task_group_broadcasts_task_group_result() {
    use axum::extract::State;
    use axum::Json;

    let state = Arc::new(global_event_test_state().await);
    // Produce a ready root group through the coordinator (same path as
    // coordinator.rs tests): reserve a child in the group, finish it.
    let root = state.root_context("s").await.expect("root context");
    let group = state
        .coordinator
        .create_root_task_group(
            &root,
            "turn-1",
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await
        .expect("root group");
    let child = state
        .coordinator
        .reserve_child_in_group(
            &root,
            crate::agent::SpawnChildRequest::new("work"),
            group.clone(),
        )
        .await
        .expect("reserve child");
    state
        .coordinator
        .finish_child(
            &child.context,
            crate::agent::ChildTerminal::completed("done"),
        )
        .await
        .expect("finish child");

    let mut rx = state.global_event_hub.subscribe();
    let Json(resp) = claim_task_group(
        State(state.clone()),
        Json(ClaimTaskGroupRequest {
            session_id: "s".to_string(),
            generation: 0,
        }),
    )
    .await
    .expect("claim should deliver the ready group");
    assert_eq!(resp.results.len(), 1);

    let ev = rx.recv().await.expect("task-group event");
    assert_eq!(
        ev.kind,
        crate::daemon::global_events::GlobalEventKind::TaskGroupResult
    );
    assert_eq!(ev.data["task_group_id"], group.as_str());
    assert_eq!(ev.data["session_id"], "s");
    assert_eq!(ev.data["generation"], 0);
    assert_eq!(ev.data["result_count"], 1);
    // Multi-project dimension: clients filter by `project`.
    assert!(ev.data["project"].is_string(), "data: {}", ev.data);
}

#[tokio::test]
async fn await_task_group_delivers_ready_group_without_waiting() {
    use axum::extract::State;
    use axum::Json;

    let state = Arc::new(global_event_test_state().await);
    let root = state.root_context("s").await.expect("root context");
    let group = state
        .coordinator
        .create_root_task_group(
            &root,
            "turn-1",
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await
        .expect("root group");
    let child = state
        .coordinator
        .reserve_child_in_group(
            &root,
            crate::agent::SpawnChildRequest::new("work"),
            group.clone(),
        )
        .await
        .expect("reserve child");
    state
        .coordinator
        .finish_child(
            &child.context,
            crate::agent::ChildTerminal::completed("done"),
        )
        .await
        .expect("finish child");

    // Fast path: the group is already ready, so a zero timeout still delivers.
    let started = std::time::Instant::now();
    let Json(resp) = await_task_group(
        State(state.clone()),
        Json(crate::daemon::models::AwaitTaskGroupRequest {
            session_id: "s".to_string(),
            generation: 0,
            timeout_ms: Some(0),
        }),
    )
    .await
    .expect("await should deliver the ready group immediately");
    assert_eq!(resp.results.len(), 1);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "fast path must not wait"
    );

    // Exactly-once: a second await (and claim) now finds nothing.
    let second = await_task_group(
        State(state.clone()),
        Json(crate::daemon::models::AwaitTaskGroupRequest {
            session_id: "s".to_string(),
            generation: 0,
            timeout_ms: Some(0),
        }),
    )
    .await;
    assert!(
        matches!(second, Err(StatusCode::NO_CONTENT)),
        "second await must find nothing"
    );
    let third = claim_task_group(
        State(state),
        Json(ClaimTaskGroupRequest {
            session_id: "s".to_string(),
            generation: 0,
        }),
    )
    .await;
    assert!(
        matches!(third, Err(StatusCode::NO_CONTENT)),
        "claim after await must find nothing"
    );
}

#[tokio::test]
async fn await_task_group_times_out_with_no_content_when_nothing_ready() {
    use axum::extract::State;
    use axum::Json;

    let state = Arc::new(global_event_test_state().await);
    let root = state.root_context("s").await.expect("root context");
    let group = state
        .coordinator
        .create_root_task_group(
            &root,
            "turn-1",
            tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        )
        .await
        .expect("root group");
    let child = state
        .coordinator
        .reserve_child_in_group(
            &root,
            crate::agent::SpawnChildRequest::new("slow-work"),
            group,
        )
        .await
        .expect("reserve child");
    // Child reserved but never finished: the group stays unready.
    drop(child);

    let started = std::time::Instant::now();
    let result = await_task_group(
        State(state),
        Json(crate::daemon::models::AwaitTaskGroupRequest {
            session_id: "s".to_string(),
            generation: 0,
            timeout_ms: Some(500),
        }),
    )
    .await;
    assert!(
        matches!(result, Err(StatusCode::NO_CONTENT)),
        "nothing-ready await must time out with 204"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(400),
        "the wait must honor the timeout bound (elapsed: {:?})",
        started.elapsed()
    );
}

/// The global events SSE endpoint lives on the protected router: no (or
/// wrong) bearer token must short-circuit with 401 before the handler.
#[tokio::test]
async fn global_events_stream_requires_bearer_auth() {
    let state = Arc::new(global_event_test_state().await);
    let (health, protected) =
        crate::daemon::routes::create_routers(state, "events-auth-token".to_string());
    let app = health.merge(protected);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    // No bearer -> 401 (middleware short-circuits before the handler).
    let resp = client
        .get(format!("http://{addr}/api/v1/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // Wrong bearer -> 401.
    let resp = client
        .get(format!("http://{addr}/api/v1/events"))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// ── Background results retention (daemon-session-orchestration Task 8) ────

fn sample_bg_result(
    task_id: &str,
    session_id: Option<&str>,
) -> crate::tools::execution::background::BackgroundResult {
    crate::tools::execution::background::BackgroundResult {
        task_id: task_id.to_string(),
        session_id: session_id.map(str::to_string),
        agent_id: None,
        name: None,
        result_type: "command".to_string(),
        command: "true".to_string(),
        stdout: String::new(),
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
async fn background_results_are_retained_per_session() {
    let state = global_event_test_state().await;
    state
        .record_background_result(sample_bg_result("a-1", Some("session-a")))
        .await;
    state
        .record_background_result(sample_bg_result("a-2", Some("session-a")))
        .await;

    let snapshot = state
        .background_results_snapshot_for_session("session-a")
        .await;
    let task_ids: Vec<&str> = snapshot
        .iter()
        .map(|result| result.task_id.as_str())
        .collect();
    assert_eq!(task_ids, vec!["a-1", "a-2"]);
}

#[tokio::test]
async fn background_results_deduplicate_task_ids_before_publication() {
    let state = global_event_test_state().await;
    let mut rx = state.global_event_hub.subscribe();
    let first = sample_bg_result("same-task", Some("session-a"));
    let mut duplicate = first.clone();
    duplicate.command = "must not replace first result".to_string();

    state.record_background_result(first).await;
    rx.recv().await.expect("first result broadcast");
    state.record_background_result(duplicate).await;

    let snapshot = state
        .background_results_snapshot_for_session("session-a")
        .await;
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].command, "true");
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn background_results_are_isolated_from_foreign_and_unowned_sessions() {
    let state = global_event_test_state().await;
    let mut rx = state.global_event_hub.subscribe();
    state
        .record_background_result(sample_bg_result("shared-task", Some("session-a")))
        .await;
    rx.recv().await.expect("owned result broadcast");
    let mut foreign = sample_bg_result("shared-task", Some("session-b"));
    foreign.command = "foreign command".to_string();
    state.record_background_result(foreign).await;
    rx.recv().await.expect("foreign owned result broadcast");
    state
        .record_background_result(sample_bg_result("legacy", None))
        .await;

    let session_a = state
        .background_results_snapshot_for_session("session-a")
        .await;
    assert_eq!(session_a.len(), 1);
    assert_eq!(session_a[0].task_id, "shared-task");
    assert_eq!(session_a[0].command, "true");
    let session_b = state
        .background_results_snapshot_for_session("session-b")
        .await;
    assert_eq!(session_b.len(), 1);
    assert_eq!(session_b[0].task_id, "shared-task");
    assert_eq!(session_b[0].command, "foreign command");
    assert!(state
        .background_results_snapshot()
        .await
        .iter()
        .all(|result| result.task_id != "legacy"));
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    assert!(state
        .background_results_snapshot_for_session("missing-session")
        .await
        .is_empty());
}

#[tokio::test]
async fn background_results_are_retained_not_drained() {
    let state = global_event_test_state().await;
    let mut rx = state.global_event_hub.subscribe();
    state
        .record_background_result(sample_bg_result("r1", Some("session-a")))
        .await;
    state
        .record_background_result(sample_bg_result("r2", Some("session-a")))
        .await;
    // 广播在入队之后到达。
    let ev = rx.recv().await.expect("broadcast");
    assert_eq!(
        ev.kind,
        crate::daemon::global_events::GlobalEventKind::BackgroundResult
    );
    assert_eq!(ev.data["result"]["session_id"], "session-a");
    // 两次快照读取内容一致（不再先到先得）。
    let first = state.background_results_snapshot().await;
    let second = state.background_results_snapshot().await;
    assert_eq!(first.len(), 2);
    assert_eq!(first.len(), second.len());
}

#[tokio::test]
async fn background_results_evict_oldest_beyond_capacity() {
    let state = global_event_test_state().await;
    let capacity = crate::daemon::state::BACKGROUND_RESULTS_CAPACITY;
    // capacity + 1 results: the oldest ("r0") must be evicted.
    for i in 0..=capacity {
        state
            .record_background_result(sample_bg_result(&format!("r{i}"), Some("session-a")))
            .await;
    }
    let snapshot = state
        .background_results_snapshot_for_session("session-a")
        .await;
    assert_eq!(snapshot.len(), capacity);
    assert_eq!(snapshot[0].task_id, "r1");
    assert_eq!(
        snapshot.last().expect("non-empty snapshot").task_id,
        format!("r{capacity}")
    );
}

#[tokio::test]
async fn get_background_results_returns_snapshot_without_draining() {
    use axum::extract::State;
    use axum::Json;

    let state = Arc::new(global_event_test_state().await);
    state
        .record_background_result(sample_bg_result("r1", Some("session-a")))
        .await;
    state
        .record_background_result(sample_bg_result("r2", Some("session-a")))
        .await;
    // Two consecutive reads see the same results (no first-come-first-served
    // drain): old polling clients keep working, results are not stolen.
    let Json(first) = get_background_results(State(state.clone())).await;
    let Json(second) = get_background_results(State(state.clone())).await;
    assert_eq!(first["results"].as_array().expect("results array").len(), 2);
    assert_eq!(first, second);
}

/// `POST /background/tasks/:id/cancel` returns `cancelled: true` for a
/// running task (and the task then delivers no result), `false` for an
/// unknown id — both as 200 so a stale panel row is a harmless no-op.
#[cfg(unix)] // spawn + process-group kill chain uses Unix shell primitives.
#[tokio::test]
async fn cancel_background_task_stops_running_task_and_reports_unknown_ids() {
    use axum::extract::{Path, State};
    use axum::Json;

    let state = Arc::new(global_event_test_state().await);
    let task_id = state
        .background_manager
        .spawn_for_session(
            "sleep 30",
            30,
            crate::sandbox::EffectiveMode::Yolo,
            None,
            crate::tools::execution::background::SpawnOptions {
                session_id: Some("session-a".to_string()),
                agent_id: None,
                name: None,
            },
        )
        .await
        .expect("spawn long-running task");

    let Json(body) = cancel_background_task(State(state.clone()), Path(task_id.clone())).await;
    assert_eq!(body["cancelled"], serde_json::json!(true));
    // Cancelled tasks never deliver a result; a second cancel is a no-op.
    assert!(state.background_manager.drain_results().await.is_empty());
    let Json(again) = cancel_background_task(State(state.clone()), Path(task_id.clone())).await;
    assert_eq!(again["cancelled"], serde_json::json!(false));

    // Unknown id → {"cancelled": false} with 200.
    let Json(unknown) = cancel_background_task(State(state), Path("bg_unknown".to_string())).await;
    assert_eq!(unknown["cancelled"], serde_json::json!(false));
}

/// End-to-end wiring: results completed in the tool-layer background
/// manager flow into the daemon's retained queue (hook replaces the
/// drain queue daemon-side) and are broadcast on the global event bus.
#[tokio::test]
async fn background_manager_results_flow_into_retained_queue() {
    let state = global_event_test_state().await;
    let mut rx = state.global_event_hub.subscribe();
    state
        .background_manager
        .spawn_for_session(
            "true",
            300,
            crate::sandbox::EffectiveMode::Yolo,
            None,
            crate::tools::execution::background::SpawnOptions {
                session_id: Some("session-a".to_string()),
                agent_id: None,
                name: None,
            },
        )
        .await
        .expect("background command starts");
    // Retain-before-broadcast: once the event arrives the result is
    // guaranteed queryable via the snapshot.
    let ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("event within timeout")
        .expect("broadcast");
    assert_eq!(
        ev.kind,
        crate::daemon::global_events::GlobalEventKind::BackgroundResult
    );
    let snapshot = state
        .background_results_snapshot_for_session("session-a")
        .await;
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].result_type, "command");
    // The tool-layer drain queue stays empty: the retained queue is the
    // single source of truth daemon-side.
    assert!(state.background_manager.drain_results().await.is_empty());
}

// ── session_id required on server-side paths (daemon-session-orchestration Task 12) ──

/// Viewer-token headers for the agents/* handlers (they resolve the
/// viewer before touching session_id).
async fn viewer_headers(state: &DaemonState) -> axum::http::HeaderMap {
    let token = state.create_viewer().await;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        VIEWER_TOKEN_HEADER,
        axum::http::HeaderValue::from_str(&token).expect("token is header-safe"),
    );
    headers
}

#[tokio::test]
async fn set_permission_mode_without_session_id_is_rejected() {
    let state = Arc::new(global_event_test_state().await);
    let result = set_permission_mode(
        State(state),
        Json(crate::daemon::models::SetPermissionModeRequest {
            mode: Some(crate::config::agent::RootPermissionMode::Normal),
            effective_mode: None,
            reset: false,
            session_id: None,
        }),
    )
    .await;
    let Err((status, Json(body))) = result else {
        panic!("missing session_id must be rejected with 400");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({"error": "session_id required"}));
}

/// `set_permission_mode` persists the override in the project session, so a
/// daemon restart reloads the same mode. A fake home isolates unrelated config.
#[tokio::test]
#[serial_test::serial]
async fn set_permission_mode_persists_across_daemon_restart() {
    use axum::extract::State;
    use axum::Json;

    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();

    let prev_wgenty_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        // First daemon lifetime: switch the main project to AcceptEdits.
        let app = crate::state::AppState::with_paths(
            settings.clone(),
            crate::utils::AppPaths {
                config_dir: fake_home.path().join(".wgenty-code"),
            },
        );
        let state = Arc::new(DaemonState::new(app).await);
        let Json(resp) = set_permission_mode(
            State(state),
            Json(crate::daemon::models::SetPermissionModeRequest {
                mode: Some(crate::config::agent::RootPermissionMode::AcceptEdits),
                effective_mode: None,
                reset: false,
                session_id: Some("s1".to_string()),
            }),
        )
        .await
        .expect("set_permission_mode succeeds");
        assert_eq!(resp["success"], true);

        let persist_path = temp
            .path()
            .join(".wgenty-code")
            .join("sessions")
            .join("s1.json");
        let on_disk: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&persist_path).expect("session file written"),
        )
        .expect("valid json");
        assert_eq!(on_disk["permission_override"]["root_mode"], "accept_edits");
        assert_eq!(
            on_disk["permission_override"]["effective_mode"],
            "accept_edits"
        );

        // Second daemon lifetime (fresh DaemonState): GET returns the same mode.
        let state2 = DaemonState::new(crate::state::AppState::with_paths(
            settings.clone(),
            crate::utils::AppPaths {
                config_dir: fake_home.path().join(".wgenty-code"),
            },
        ))
        .await;
        let Json(pm) = get_permission_mode(
            State(Arc::new(state2)),
            Query(crate::daemon::models::PermissionModeQuery {
                session_id: Some("s1".to_string()),
            }),
        )
        .await
        .expect("get_permission_mode succeeds");
        assert_eq!(pm["mode"], "accept_edits");
        assert_eq!(pm["effective_mode"], "accept_edits");
    }
    .await;
    match prev_wgenty_home {
        Some(v) => std::env::set_var("WGENTY_HOME", v),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

#[tokio::test]
async fn get_permission_mode_without_session_id_is_rejected() {
    let state = Arc::new(global_event_test_state().await);
    let result = get_permission_mode(
        State(state),
        Query(crate::daemon::models::PermissionModeQuery { session_id: None }),
    )
    .await;
    let Err((status, Json(body))) = result else {
        panic!("missing session_id must be rejected with 400");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({"error": "session_id required"}));
}

#[tokio::test]
async fn get_agent_self_without_session_id_is_rejected() {
    let state = Arc::new(global_event_test_state().await);
    let headers = viewer_headers(&state).await;
    let result = get_agent_self(State(state), Query(HashMap::new()), headers).await;
    assert!(
        matches!(result, Err(StatusCode::BAD_REQUEST)),
        "missing session_id must be rejected with 400"
    );
}

#[tokio::test]
async fn navigate_agent_view_without_session_id_is_rejected() {
    let state = Arc::new(global_event_test_state().await);
    let headers = viewer_headers(&state).await;
    let result = navigate_agent_view(
        State(state),
        Path("cap".to_string()),
        Query(HashMap::new()),
        headers,
    )
    .await;
    assert!(
        matches!(result, Err(StatusCode::BAD_REQUEST)),
        "missing session_id must be rejected with 400"
    );
}

#[tokio::test]
async fn get_child_transcript_without_session_id_is_rejected() {
    let state = Arc::new(global_event_test_state().await);
    let headers = viewer_headers(&state).await;
    let result = get_child_transcript(
        State(state),
        Path("cap".to_string()),
        Query(HashMap::new()),
        headers,
    )
    .await;
    assert!(
        matches!(result, Err(StatusCode::BAD_REQUEST)),
        "missing session_id must be rejected with 400"
    );
}

#[tokio::test]
async fn cancel_child_without_session_id_is_rejected() {
    let state = Arc::new(global_event_test_state().await);
    let headers = viewer_headers(&state).await;
    let result = cancel_child(
        State(state),
        Path("cap".to_string()),
        Query(HashMap::new()),
        headers,
    )
    .await;
    assert!(
        matches!(result, Err(StatusCode::BAD_REQUEST)),
        "missing session_id must be rejected with 400"
    );
}

#[tokio::test]
async fn send_child_message_without_session_id_is_rejected() {
    let state = Arc::new(global_event_test_state().await);
    let headers = viewer_headers(&state).await;
    let result = send_child_message(
        State(state),
        Path("cap".to_string()),
        Query(HashMap::new()),
        headers,
        Json(crate::daemon::models::SendChildMessageRequest {
            content: "hello".to_string(),
        }),
    )
    .await;
    match result {
        Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
        Ok(_) => panic!("missing session_id must be rejected with 400"),
    }
}

/// A fetched, not-manually-configured row is genuinely selectable for one
/// session: the override resolves later without changing global live/disk state.
#[tokio::test]
#[serial_test::serial]
async fn catalog_entry_session_switch_resolves_without_global_write() {
    use axum::extract::{Query, State};
    use axum::Json;

    let server =
        crate::daemon::catalog::test_support::MockCatalogServer::start(200, &["new-model"]).await;
    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let mut settings = provider_test_settings(temp.path());
    {
        let zhipu = settings.models.providers.get_mut("zhipu").unwrap();
        zhipu.base_url = server.base_url.clone();
        zhipu.api_key = Some("catalog-test-key".to_string());
    }
    let disk_before = seed_settings_disk(fake_home.path(), &settings);
    let previous_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        let state = Arc::new(
            DaemonState::new(crate::state::AppState::with_paths(
                settings,
                crate::utils::AppPaths {
                    config_dir: fake_home.path().join(".wgenty-code"),
                },
            ))
            .await,
        );

        let axum::Json(list) = list_models(
            State(state.clone()),
            Query(ListModelsQuery { session_id: None }),
        )
        .await;
        let dynamic = list
            .providers
            .iter()
            .find(|provider| provider.key == "zhipu")
            .unwrap()
            .models
            .iter()
            .find(|model| model.name == "new-model")
            .expect("fetched row is listed");
        assert!(!dynamic.configured);

        let response = switch_model(
            State(state.clone()),
            Json(SwitchModelRequest {
                provider: "zhipu".to_string(),
                model: "new-model".to_string(),
                profile: None,
                session_id: Some("catalog-session".to_string()),
            }),
        )
        .await
        .expect("catalog row can be selected for a session");
        assert!(response.success);

        let resolved = state
            .resolve_session_model("catalog-session")
            .await
            .expect("fetched session override resolves");
        assert_eq!(resolved.models.main.name, "new-model");
        assert_eq!(
            resolved.models.main.base_url.as_deref(),
            Some(server.base_url.as_str())
        );
        assert_eq!(
            resolved.models.main.api_key.as_deref(),
            Some("catalog-test-key")
        );
        assert_eq!(
            resolved.models.active_model,
            Some(crate::config::models::ActiveModelRef {
                provider: "zhipu".to_string(),
                model: "new-model".to_string(),
            })
        );
        {
            let global = state.settings_handle.read().expect("settings lock");
            assert_eq!(
                global.models.active_model.as_ref().unwrap().model,
                "glm-5.3"
            );
            assert!(
                !global.models.providers["zhipu"]
                    .models
                    .iter()
                    .any(|model| model.name == "new-model"),
                "session selection must not materialize a global provider model"
            );
        }
        assert_eq!(
            std::fs::read_to_string(fake_home.path().join(".wgenty-code/settings.json")).unwrap(),
            disk_before,
            "session catalog selection must not write global settings"
        );
    }
    .await;
    match previous_home {
        Some(value) => std::env::set_var("WGENTY_HOME", value),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

#[tokio::test]
#[serial_test::serial]
async fn fetched_only_override_restart_failure_does_not_activate_global_provider() {
    use axum::extract::{Query, State};
    use axum::Json;

    let server = crate::daemon::catalog::test_support::MockCatalogServer::start(
        200,
        &["fetched-only-model"],
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let mut settings = provider_test_settings(temp.path());
    for group in settings.models.providers.values_mut() {
        group.base_url = server.base_url.clone();
        group.api_key = Some("catalog-test-key".to_string());
        group.protocol = Some("openai".to_string());
    }
    seed_settings_disk(fake_home.path(), &settings);
    let previous_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        {
            let state = Arc::new(
                DaemonState::new(crate::state::AppState::with_paths(
                    settings.clone(),
                    crate::utils::AppPaths {
                        config_dir: fake_home.path().join(".wgenty-code"),
                    },
                ))
                .await,
            );
            let _ = switch_model(
                State(state),
                Json(SwitchModelRequest {
                    provider: "anthropic".to_string(),
                    model: "fetched-only-model".to_string(),
                    profile: None,
                    session_id: Some("fetched-restart".to_string()),
                }),
            )
            .await
            .expect("fetched row can be selected before restart");
        }
        server.set_reply(500, &[]);
        let restarted = Arc::new(
            DaemonState::new(crate::state::AppState::with_paths(
                settings,
                crate::utils::AppPaths {
                    config_dir: fake_home.path().join(".wgenty-code"),
                },
            ))
            .await,
        );
        let Json(response) = list_models(
            State(restarted),
            Query(ListModelsQuery {
                session_id: Some("fetched-restart".to_string()),
            }),
        )
        .await;

        assert!(response.is_override, "the session still has an override");
        assert!(
            response
                .providers
                .iter()
                .flat_map(|provider| provider.models.iter())
                .all(|model| !model.active),
            "an unavailable override must not mark the global provider model active"
        );
    }
    .await;
    match previous_home {
        Some(value) => std::env::set_var("WGENTY_HOME", value),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

/// Global selection of the same dynamic row uses the existing global switch
/// semantics and persists enough model data to resolve after a restart.
#[tokio::test]
#[serial_test::serial]
async fn catalog_entry_global_switch_persists_resolvable_model() {
    use axum::extract::State;
    use axum::Json;

    let server =
        crate::daemon::catalog::test_support::MockCatalogServer::start(200, &["new-model"]).await;
    let temp = tempfile::tempdir().unwrap();
    let fake_home = tempfile::tempdir().unwrap();
    let mut settings = provider_test_settings(temp.path());
    {
        let zhipu = settings.models.providers.get_mut("zhipu").unwrap();
        zhipu.base_url = server.base_url.clone();
        zhipu.api_key = Some("catalog-test-key".to_string());
    }
    seed_settings_disk(fake_home.path(), &settings);
    let previous_home = std::env::var_os("WGENTY_HOME");
    std::env::set_var("WGENTY_HOME", fake_home.path());
    let run = async {
        let state = Arc::new(
            DaemonState::new(crate::state::AppState::with_paths(
                settings,
                crate::utils::AppPaths {
                    config_dir: fake_home.path().join(".wgenty-code"),
                },
            ))
            .await,
        );
        let response = switch_model(
            State(state.clone()),
            Json(SwitchModelRequest {
                provider: "zhipu".to_string(),
                model: "new-model".to_string(),
                profile: None,
                session_id: None,
            }),
        )
        .await
        .expect("catalog row can be selected globally");
        assert_eq!(response.model_name, "new-model");
        {
            let global = state.settings_handle.read().expect("settings lock");
            assert_eq!(global.models.main.name, "new-model");
            assert_eq!(
                global.models.active_model.as_ref().unwrap().model,
                "new-model"
            );
        }

        let disk = crate::config::Settings::load_from_disk().expect("reload switched settings");
        let endpoint = disk
            .models
            .resolve_endpoint("zhipu", "new-model")
            .expect("persisted catalog selection resolves after reload");
        assert_eq!(endpoint.base_url.as_deref(), Some(server.base_url.as_str()));
        assert_eq!(endpoint.api_key.as_deref(), Some("catalog-test-key"));
    }
    .await;
    match previous_home {
        Some(value) => std::env::set_var("WGENTY_HOME", value),
        None => std::env::remove_var("WGENTY_HOME"),
    }
    run
}

#[tokio::test]
async fn root_context_redispatches_recovered_root_cause_with_trusted_turn_id() {
    use crate::config::Settings;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct RecordTurnIdTaskProbe {
        seen_turn_id: Arc<std::sync::Mutex<Option<String>>>,
        invoked: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for RecordTurnIdTaskProbe {
        fn name(&self) -> &str {
            "task"
        }

        fn description(&self) -> &str {
            "records the trusted turn id passed by root-cause recovery"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            Err(crate::tools::ToolError {
                message: "task requires a trusted context".into(),
                code: Some("missing_agent_context".into()),
                exit_code: None,
            })
        }

        async fn execute_with_context(
            &self,
            context: &crate::agent::ToolContext<'_>,
            _input: serde_json::Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            *self.seen_turn_id.lock().expect("turn-id lock") =
                context.origin_turn_id.map(str::to_owned);
            self.invoked.store(true, Ordering::SeqCst);
            Ok(crate::tools::ToolOutput {
                output_type: "json".into(),
                content: "{}".into(),
                metadata: HashMap::from([
                    ("child_id".into(), serde_json::json!("recovered-child")),
                    ("root_cause_route_bound".into(), serde_json::json!(true)),
                ]),
            })
        }
    }

    let temp = tempfile::tempdir().expect("temp directory");
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = DaemonState::new(app).await;
    let session_id = "recovered-root-cause-trusted-turn";

    state
        .work_graph_runtime_store
        .ensure_turn(&crate::agent::SessionId::new(session_id))
        .expect("start graph turn");
    state
        .work_graph_runtime_store
        .runtime_for(&crate::agent::SessionId::new(session_id))
        .expect("resolve runtime")
        .begin_node("diagnose".into(), Vec::new(), Vec::new())
        .await
        .expect("start graph node");
    state
        .work_graph_runtime_store
        .seed_root_cause_route_for_test(&crate::agent::SessionId::new(session_id));

    let seen_turn_id = Arc::new(std::sync::Mutex::new(None));
    let invoked = Arc::new(AtomicBool::new(false));
    state
        .tool_registry
        .register(Box::new(RecordTurnIdTaskProbe {
            seen_turn_id: seen_turn_id.clone(),
            invoked: invoked.clone(),
        }));

    state
        .root_context(session_id)
        .await
        .expect("root context recovers the root-cause route");

    assert!(
        invoked.load(Ordering::SeqCst),
        "recovery must invoke the registered task tool"
    );
    assert_eq!(
        seen_turn_id.lock().expect("turn-id lock").as_deref(),
        Some("turn-0"),
        "recovery must propagate the coordinator's trusted active turn id"
    );
}

/// A session bound to a worktree that was deleted out-of-band (e.g. an agent
/// ran `git worktree remove` or a shell command) must heal back to the main
/// checkout on the next session list instead of vanishing from the UI.
#[tokio::test]
async fn list_sessions_prunes_missing_worktree_binding() {
    use axum::extract::State;
    use axum::Json;

    let state = Arc::new(global_event_test_state().await);
    let session = state
        .session_manager
        .create(Some("orphan-worktree-session"))
        .await
        .expect("create session");
    // A path that definitely does not exist on disk (simulates a worktree
    // removed out-of-band by `git worktree remove`).
    let missing_path = std::env::temp_dir()
        .join(format!("wgenty-missing-wt-{}", uuid::Uuid::new_v4()))
        .join("deleted");
    let wt = crate::context::memory_session::SessionWorktree {
        path: missing_path.to_string_lossy().to_string(),
        branch: "feat-gone".to_string(),
    };
    state
        .session_manager
        .set_metadata(
            &session.id,
            "worktree",
            Some(serde_json::to_value(&wt).unwrap()),
        )
        .await
        .expect("set worktree metadata");
    state.bind_session_worktree(&session.id, missing_path.clone());

    let Json(listed) = list_sessions(State(state.clone())).await.unwrap();
    let entry = listed
        .iter()
        .find(|s| s.id == session.id)
        .expect("session listed");
    assert!(
        entry.worktree.is_none(),
        "missing worktree binding must be pruned from the list response"
    );
    // Persisted metadata + in-memory map were healed too.
    let loaded = state.session_manager.get(&session.id).await.unwrap();
    assert!(crate::context::memory_session::worktree_of(&loaded).is_none());
    assert!(state.session_workdir(&session.id).is_none());
}

#[tokio::test]
async fn unbind_sessions_for_worktree_clears_matching_bindings() {
    let state = Arc::new(global_event_test_state().await);
    // The path only needs to be distinctive for the match; the worktree is
    // removed by the endpoint before this helper runs in production.
    let deleted_path = std::path::PathBuf::from("/tmp/wgenty-removed-worktree");
    let s1 = state.session_manager.create(Some("bound-1")).await.unwrap();
    let s2 = state.session_manager.create(Some("bound-2")).await.unwrap();
    for s in [&s1, &s2] {
        state
            .session_manager
            .set_metadata(
                &s.id,
                "worktree",
                Some(
                    serde_json::to_value(crate::context::memory_session::SessionWorktree {
                        path: deleted_path.to_string_lossy().to_string(),
                        branch: "gone".to_string(),
                    })
                    .unwrap(),
                ),
            )
            .await
            .unwrap();
        state.bind_session_worktree(&s.id, deleted_path.clone());
    }

    state.unbind_sessions_for_worktree(&deleted_path).await;

    for s in [&s1, &s2] {
        let loaded = state.session_manager.get(&s.id).await.unwrap();
        assert!(
            crate::context::memory_session::worktree_of(&loaded).is_none(),
            "metadata worktree must be cleared"
        );
        assert!(
            state.session_workdir(&s.id).is_none(),
            "in-memory binding must be cleared"
        );
    }
}

// ── Task 4: send_child_message message_id + DELETE endpoint ─────────────────

/// 启动一个带单个已预留子节点的 daemon，返回 `(client, base_url, viewer,
/// capability, inbox 路径, state)`。供 send / remove / view 三组端点测试共用。
/// 启动流程克隆自 `transcript_and_cancel_endpoints_work_via_navigation_capability`。
async fn child_message_fixture() -> (
    reqwest::Client,
    String,
    String,
    String,
    std::path::PathBuf,
    Arc<DaemonState>,
) {
    use crate::agent::SpawnChildRequest;
    use crate::config::Settings;
    use crate::daemon::models::CreateViewerResponse;

    let temp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = Arc::new(DaemonState::new(app).await);
    let root = state.root_context("session").await.unwrap();
    assert_eq!(
        state.coordinator.advance_generation(&root.session_id).await,
        1
    );
    let child = state
        .coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;
    let inbox = crate::teams::mailbox::agent_inbox_path(child.agent_id.as_str()).unwrap();

    let app = crate::daemon::routes::agent_routes().with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::new();
    let viewer = client
        .post(format!("{base_url}/api/v1/ui/viewers"))
        .send()
        .await
        .unwrap()
        .json::<CreateViewerResponse>()
        .await
        .unwrap()
        .viewer_token;
    let root_view = client
        .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap()
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    let capability = root_view.children[0].navigation_capability.clone();
    // Keep the tempdir alive for the caller by leaking it: tests are short-lived.
    std::mem::forget(temp);
    (client, base_url, viewer, capability, inbox, state)
}

#[tokio::test]
async fn send_child_message_returns_id_and_persists_it() {
    use crate::daemon::models::{SendChildMessageRequest, SendChildMessageResponse};
    let (client, base_url, viewer, capability, inbox, _state) = child_message_fixture().await;

    let sent = client
        .post(format!(
            "{base_url}/api/v1/agents/children/{capability}/message?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .json(&SendChildMessageRequest {
            content: "hello child".to_string(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), StatusCode::OK);
    let body: SendChildMessageResponse = sent.json().await.unwrap();
    assert!(body.queued);
    let id = body
        .message_id
        .expect("send response must carry message_id");
    assert!(!id.is_empty());

    let line = tokio::fs::read_to_string(&inbox).await.unwrap();
    assert!(
        line.contains(&format!("\"id\":\"{id}\"")),
        "id persisted in inbox: {line}"
    );
    assert!(line.contains("\"from\":\"user\""));
}

#[tokio::test]
async fn remove_child_message_deletes_persists_then_404() {
    use crate::daemon::models::{SendChildMessageRequest, SendChildMessageResponse};
    let (client, base_url, viewer, capability, inbox, _state) = child_message_fixture().await;

    let send = |content: &str| {
        let client = client.clone();
        let url =
            format!("{base_url}/api/v1/agents/children/{capability}/message?session_id=session");
        let viewer = viewer.clone();
        let content = content.to_string();
        async move {
            client
                .post(url)
                .header(VIEWER_TOKEN_HEADER, &viewer)
                .json(&SendChildMessageRequest { content })
                .send()
                .await
                .unwrap()
                .json::<SendChildMessageResponse>()
                .await
                .unwrap()
                .message_id
                .unwrap()
        }
    };
    let keep = send("keep me").await;
    let drop = send("delete me").await;

    let remove = |id: &str, session: &str| {
        let client = client.clone();
        let url = format!(
            "{base_url}/api/v1/agents/children/{capability}/message/{id}?session_id={session}"
        );
        let viewer = viewer.clone();
        async move {
            client
                .delete(url)
                .header(VIEWER_TOKEN_HEADER, &viewer)
                .send()
                .await
                .unwrap()
        }
    };

    assert_eq!(
        remove(&drop, "session").await.status(),
        StatusCode::NO_CONTENT
    );
    let left = tokio::fs::read_to_string(&inbox).await.unwrap();
    assert!(left.contains(&keep), "other message untouched");
    assert!(!left.contains(&drop), "removed id gone from inbox");

    // 再删一次：已不在 inbox（与"已被消费"同一路径）→ 404。
    assert_eq!(
        remove(&drop, "session").await.status(),
        StatusCode::NOT_FOUND
    );
    // 缺 session_id → 400。
    assert_eq!(remove(&keep, "").await.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn remove_child_message_on_terminal_child_is_409() {
    use crate::daemon::models::{SendChildMessageRequest, SendChildMessageResponse};
    let (client, base_url, viewer, capability, _inbox, state) = child_message_fixture().await;
    let id = client
        .post(format!(
            "{base_url}/api/v1/agents/children/{capability}/message?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .json(&SendChildMessageRequest {
            content: "later".to_string(),
        })
        .send()
        .await
        .unwrap()
        .json::<SendChildMessageResponse>()
        .await
        .unwrap()
        .message_id
        .unwrap();
    let child_id = {
        let root_view = client
            .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
            .header(VIEWER_TOKEN_HEADER, &viewer)
            .send()
            .await
            .unwrap()
            .json::<LocalAgentViewResponse>()
            .await
            .unwrap();
        root_view.children[0].agent_id.clone()
    };
    state
        .subagent_progress
        .write()
        .await
        .entry("session".to_string())
        .or_default()
        .insert(
            child_id.clone(),
            directory_progress(
                &child_id,
                crate::agent::SubagentStatus::Completed,
                1,
                1,
                0,
                Some(1),
                Some(1),
            ),
        );

    let resp = client
        .delete(format!(
            "{base_url}/api/v1/agents/children/{capability}/message/{id}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

// ── Task 5: 轮询 view 透出 consumed_message_ids ─────────────────────────────

#[tokio::test]
async fn local_view_carries_consumed_message_ids_from_progress() {
    use crate::daemon::models::LocalAgentViewResponse;
    let (client, base_url, viewer, capability, _inbox, state) = child_message_fixture().await;
    let root_view = client
        .get(format!("{base_url}/api/v1/agents/self?session_id=session"))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap()
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    let child_id = root_view.children[0].agent_id.clone();
    assert!(
        root_view.children[0].consumed_message_ids.is_empty(),
        "no progress yet -> empty"
    );

    let mut p = directory_progress(
        &child_id,
        crate::agent::SubagentStatus::Running,
        1,
        1,
        0,
        None,
        None,
    );
    p.consumed_message_ids = vec!["m-1".into()];
    state
        .subagent_progress
        .write()
        .await
        .entry("session".to_string())
        .or_default()
        .insert(child_id.clone(), p);

    let scoped = client
        .get(format!(
            "{base_url}/api/v1/agents/children/{capability}?session_id=session"
        ))
        .header(VIEWER_TOKEN_HEADER, &viewer)
        .send()
        .await
        .unwrap()
        .json::<LocalAgentViewResponse>()
        .await
        .unwrap();
    assert_eq!(
        scoped.self_view.consumed_message_ids,
        vec!["m-1".to_string()]
    );
}

#[tokio::test]
async fn reload_mcp_endpoint_contract_and_auth() {
    use tower::Service as _;

    let (state, _temp) = test_app_state_default().await;
    let state = std::sync::Arc::new(state);
    // 启动后台连接可能尚未写完快照；先建立快照，再验证 no-op。
    let _ = state.reload_mcp().await.expect("baseline reload");
    let _ = state.reload_mcp().await.expect("converged reload");

    let (_health, mut protected) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let unauthorized = protected
        .call(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/mcp/reload")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let response = protected
        .call(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/mcp/reload")
                .header("authorization", "Bearer test-token")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["changed"], serde_json::json!(false));
    assert_eq!(value["actions"], serde_json::json!([]));
}

/// 回归（final review I3）：auto_start=false 的 server 在 reload 中是"有意
/// 不连接"的空操作，但结果摘要必须如实标注 `skipped: true`（而非
/// connect + 无 error 的成功假象）。走生产 reload 路径（不 spawn 子进程：
/// skip 分支在连接之前返回），经 HTTP 端点断言 wire 契约。
#[tokio::test]
async fn reload_mcp_endpoint_marks_skipped_actions() {
    use tower::Service as _;

    let mut settings = crate::config::Settings::default();
    settings.integrations.mcp_servers = vec![crate::config::mcp_config::McpConfig {
        name: "alpha".to_string(),
        command: "cmd".to_string(),
        args: vec![],
        env: Default::default(),
        cwd: None,
        status: crate::config::mcp_config::McpServerStatus::Unknown,
        capabilities: vec![],
        auto_start: false,
        filesystem_path: None,
    }];
    let (state, _temp) = test_app_state(settings).await;
    let state = std::sync::Arc::new(state);

    // 首轮 reload 经 HTTP 端点：快照为空 → alpha 进 plan（Connect）→
    // auto_start=false → skipped 空操作（不 spawn 子进程：skip 分支在连接
    // 之前返回；codegraph 注入条目经 dismissed 也走 skip）。
    let (_health, mut protected) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let response = protected
        .call(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/mcp/reload")
                .header("authorization", "Bearer test-token")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["changed"], serde_json::json!(true), "{value}");
    let alpha_action = value["actions"]
        .as_array()
        .and_then(|actions| {
            actions
                .iter()
                .find(|action| action["name"] == serde_json::json!("alpha"))
        })
        .unwrap_or_else(|| panic!("missing alpha action: {value}"));
    assert_eq!(
        alpha_action["skipped"],
        serde_json::json!(true),
        "auto_start=false 条目必须标注 skipped: {alpha_action}"
    );
    assert_eq!(alpha_action["error"], serde_json::json!(null));
}

// ── Task 4.2: daemon API 透出 model_routing ─────────────────────────────────

fn routing_info() -> crate::progress::ModelRoutingInfo {
    crate::progress::ModelRoutingInfo {
        provider: "kimi".to_string(),
        model: "kimi-k3".to_string(),
        tier: Some(crate::config::models::ModelTier::Heavy),
        route_source: crate::progress::RouteSource::TypeDefault,
        fallback_reason: None,
        cross_provider: true,
        score: Some(0.82),
        returned_to_session: false,
    }
}

#[tokio::test]
async fn assemble_local_view_carries_model_routing_for_self_and_children() {
    use crate::agent::capability::{CapabilityService, ViewerId};
    use crate::agent::{AgentCoordinator, SessionId, SpawnChildRequest};

    let coordinator = AgentCoordinator::new(8, 4);
    let root = coordinator
        .ensure_root(SessionId::new("session"))
        .await
        .unwrap();
    assert_eq!(coordinator.advance_generation(&root.session_id).await, 1);
    let child = coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;
    let service = CapabilityService::new([7; 32]);
    let viewer = ViewerId::new("viewer");

    let mut progress = HashMap::new();
    let mut self_progress = directory_progress(
        root.agent_id.as_str(),
        crate::agent::SubagentStatus::Running,
        1,
        2,
        3,
        None,
        None,
    );
    self_progress.model_routing = Some(routing_info());
    progress.insert(root.agent_id.as_str().to_string(), self_progress);
    let mut child_progress = directory_progress(
        child.agent_id.as_str(),
        crate::agent::SubagentStatus::Running,
        1,
        2,
        3,
        None,
        None,
    );
    child_progress.model_routing = Some(routing_info());
    progress.insert(child.agent_id.as_str().to_string(), child_progress);

    let view = assemble_local_view(&coordinator, &service, &progress, &root, &viewer)
        .await
        .unwrap();
    assert_eq!(view.self_view.model_routing.as_ref(), Some(&routing_info()));
    assert_eq!(view.children.len(), 1);
    assert_eq!(
        view.children[0].model_routing.as_ref(),
        Some(&routing_info())
    );

    // Wire format: self + children carry the routing payload.
    let value = serde_json::to_value(&view).unwrap();
    assert_eq!(value["self_view"]["model_routing"]["provider"], "kimi");
    assert_eq!(value["children"][0]["model_routing"]["model"], "kimi-k3");
}

#[tokio::test]
async fn assemble_local_view_omits_model_routing_when_absent() {
    use crate::agent::capability::{CapabilityService, ViewerId};
    use crate::agent::{AgentCoordinator, SessionId, SpawnChildRequest};

    let coordinator = AgentCoordinator::new(8, 4);
    let root = coordinator
        .ensure_root(SessionId::new("session"))
        .await
        .unwrap();
    assert_eq!(coordinator.advance_generation(&root.session_id).await, 1);
    let child = coordinator
        .reserve_child(&root, SpawnChildRequest::new("child"))
        .await
        .unwrap()
        .context;
    let service = CapabilityService::new([7; 32]);
    let viewer = ViewerId::new("viewer");
    // No progress entries at all: the old JSON contract must hold.
    let progress = HashMap::new();

    let view = assemble_local_view(&coordinator, &service, &progress, &root, &viewer)
        .await
        .unwrap();
    assert_eq!(view.self_view.model_routing, None);
    assert_eq!(view.children.len(), 1);
    assert_eq!(view.children[0].model_routing, None);

    let value = serde_json::to_value(&view).unwrap();
    // Absent routing must be omitted entirely — no `model_routing: null`.
    assert!(value["self_view"].get("model_routing").is_none());
    assert!(value["children"][0].get("model_routing").is_none());

    // And the old wire format (without the field) still deserializes.
    let legacy = serde_json::json!({
        "agent_id": child.agent_id.as_str(),
        "status": "Running",
        "label": "child",
        "summary": null,
        "navigation_capability": "cap",
    });
    let decoded: crate::daemon::models::DirectChildResponse =
        serde_json::from_value(legacy).unwrap();
    assert_eq!(decoded.model_routing, None);
}

#[test]
fn to_directory_entry_carries_model_routing_and_omits_none() {
    use crate::agent::store::DirectoryEntry;
    use crate::agent::{AgentId, AgentLifecycleStatus};

    fn entry(agent_id: &str, children: Vec<DirectoryEntry>) -> DirectoryEntry {
        DirectoryEntry {
            agent_id: AgentId::new(agent_id),
            status: AgentLifecycleStatus::Running,
            label: agent_id.to_string(),
            summary: None,
            depth: 0,
            children,
        }
    }

    let mut progress = HashMap::new();
    let mut routed = directory_progress(
        "child",
        crate::agent::SubagentStatus::Running,
        1,
        2,
        3,
        None,
        None,
    );
    routed.model_routing = Some(routing_info());
    progress.insert("child".to_string(), routed);
    // "plain" stays in the progress map without routing.
    progress.insert(
        "plain".to_string(),
        directory_progress(
            "plain",
            crate::agent::SubagentStatus::Running,
            1,
            2,
            3,
            None,
            None,
        ),
    );

    let root = entry("root", vec![entry("child", vec![]), entry("plain", vec![])]);
    let directory = to_directory_entry(root, &progress);
    assert_eq!(directory.model_routing, None);
    assert_eq!(directory.children.len(), 2);
    let routed_entry = directory
        .children
        .iter()
        .find(|child| child.agent_id == "child")
        .unwrap();
    assert_eq!(routed_entry.model_routing.as_ref(), Some(&routing_info()));
    let plain_entry = directory
        .children
        .iter()
        .find(|child| child.agent_id == "plain")
        .unwrap();
    assert_eq!(plain_entry.model_routing, None);

    let value = serde_json::to_value(&directory).unwrap();
    assert_eq!(value["children"][0]["model_routing"]["provider"], "kimi");
    // Root (no progress) and unrouted child omit the key entirely.
    assert!(value.get("model_routing").is_none());
    assert!(value["children"][1].get("model_routing").is_none());

    // Old wire format (without the field) still deserializes.
    let legacy = serde_json::json!({
        "agent_id": "root",
        "status": "Running",
        "children": [],
    });
    let decoded: crate::daemon::models::AgentDirectoryEntry =
        serde_json::from_value(legacy).unwrap();
    assert_eq!(decoded.model_routing, None);
}

/// MCP 热重载唯一执行入口 `DaemonState::reload_mcp` 的幂等性契约：
/// 配置未变化时第三轮必须收敛为 no-op（changed:false、无 outcomes）。
/// 同时隐式覆盖互斥锁存在性：连续三轮 reload 串行执行，无死锁。
/// timeout 保护：startup-ready 门闸若有回归（错过唤醒）测试会快速失败
/// 而不是永久挂起 CI。
#[tokio::test]
async fn reload_mcp_is_noop_when_config_unchanged() {
    let third = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (state, _temp) = test_app_state_default().await;
        let state = std::sync::Arc::new(state);
        // 默认 settings 无用户 MCP server（helper 已注入 codegraph dismissed，
        // 使三轮 reload 的 codegraph 探测固定走 skip 路径，不依赖主机是否
        // 安装 codegraph —— I2）。第一轮建立 effective-config 快照；三轮
        // 配置一致，收敛为 no-op。
        let _first = state.reload_mcp().await.expect("first reload");
        let _second = state.reload_mcp().await.expect("second reload");
        state.reload_mcp().await.expect("third reload")
    })
    .await
    .expect("test timed out: startup-ready gate deadlocked?");
    assert!(
        !third.changed,
        "unchanged config must converge to no-op, got {third:?}"
    );
    assert!(third.outcomes.is_empty());
}

/// C1 回归（fix round 1）：**不手动开门**的接线测试。
///
/// 前一实现中 `new()` 后台连接任务 clone 的是局部 `startup_ready_gate`（实例
/// A），而 `Self.mcp_startup_ready` 字段初始化为 `Arc::new(StartupGate::new())`
/// （全新实例 B）——生产 `reload_mcp` 等待的 B 永不就绪，首次 reload 永久挂起
/// 且永久持有 `mcp_reload_mutex`，后续 reload 排队死锁。现有测试全部经
/// `mark_mcp_startup_ready()` 手动开门（对 B 置位），掩盖了断连。
///
/// 本测试驱动生产启动点使用的同一入口 `spawn_mcp_startup_connect()`（daemon::
/// run / tui::spawn_embedded_daemon 都调用它），**不调用任何开门 helper**：
/// 后台连接任务完成后，`state` 字段持有的门闸必须变为就绪——闭包里的门闸
/// 与字段里的门闸必须同源，C1 类断连会被这里捕获。
///
/// hermetic（I2 同源诉求）：注入 codegraph dismissed 状态（working_dir 在
/// dismissed_paths），`connect_configured_tools` 走 skip 路径立即完成，测试
/// 不依赖主机是否安装 codegraph。timeout 保护：门闸若再次断连，测试快速
/// 失败而非挂死 CI。
#[tokio::test]
async fn mcp_startup_ready_gate_opens_after_background_connect() {
    let temp = tempfile::tempdir().expect("temp directory");
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = temp.path().to_path_buf();
    settings
        .integrations
        .codegraph
        .dismissed_paths
        .push(temp.path().to_path_buf());
    let app = crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: temp.path().join(".wgenty-code"),
        },
    );
    let state = std::sync::Arc::new(DaemonState::new(app).await);
    // 生产接线：后台连接任务由启动入口显式 spawn（不手动 mark ready）。
    state.spawn_mcp_startup_connect();
    let opened = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        state.mcp_startup_ready.wait_ready().await;
    })
    .await;
    assert!(
        opened.is_ok(),
        "startup-ready gate never opened: the background MCP connect task marks \
         a different StartupGate instance than the one DaemonState.mcp_startup_ready \
         holds (C1: dual gate instances -> production reload_mcp deadlocks)"
    );
}

// ── Bang shell endpoints (persistent-bang-shell Task 4) ───────────────────

/// 搭建带 token 鉴权的完整 router；返回 (base_url, client-with-auth)。
async fn shell_test_server() -> (String, reqwest::Client, Arc<DaemonState>, tempfile::TempDir) {
    let (state, temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (health, protected) =
        crate::daemon::routes::create_routers(state.clone(), "shell-token".to_string());
    let app = health.merge(protected);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "authorization",
        reqwest::header::HeaderValue::from_str("Bearer shell-token").unwrap(),
    );
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();
    (format!("http://{addr}"), client, state, temp)
}

/// 读取一行 SSE `data:` 载荷为 SessionEvent（跳过 keep-alive 空行）。
async fn next_session_event(body: &mut reqwest::Response) -> crate::daemon::run_loop::SessionEvent {
    let bytes = body.chunk().await.unwrap().unwrap();
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        if let Some(json) = line.strip_prefix("data:") {
            if let Ok(ev) = serde_json::from_str(json.trim()) {
                return ev;
            }
        }
    }
    panic!("no session event in SSE chunk: {text:?}");
}

#[tokio::test]
async fn shell_endpoints_require_bearer_auth() {
    let (base, _authed, _state, _temp) = shell_test_server().await;
    let anon = reqwest::Client::new();
    let resp = anon
        .post(format!("{base}/api/v1/sessions/s1/shell"))
        .json(&serde_json::json!({ "command": "true" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = anon
        .post(format!("{base}/api/v1/sessions/s1/shell/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn shell_endpoint_rejects_empty_command() {
    let (base, client, _state, _temp) = shell_test_server().await;
    let resp = client
        .post(format!("{base}/api/v1/sessions/s1/shell"))
        .json(&serde_json::json!({ "command": "   " }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = client
        .post(format!("{base}/api/v1/sessions/s1/shell"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// SSE 可订阅 shell_output；`after=N` 重放包含它；两条并行命令 generation 不串。
#[tokio::test]
#[serial_test::serial]
async fn shell_output_streams_over_sse_replays_and_keeps_generations_apart() {
    let (base, client, state, _temp) = shell_test_server().await;
    // brief 原稿用臆造 id "shell-sse"，但 GET /sessions/:id/events 对不存在
    // 的 session 返回 404（resolve_session）——SSE 订阅需要真实 session，
    // 这里先创建一个再订阅；shell POST 本身不要求 session 存在。
    let session = state
        .session_manager
        .create(Some("shell-sse"))
        .await
        .expect("create session for SSE subscription");
    let sid = session.id;

    // 先订阅（live），再发起两条命令。
    let mut sse = client
        .get(format!("{base}/api/v1/sessions/{sid}/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), StatusCode::OK);

    let g1: serde_json::Value = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell"))
        .json(&serde_json::json!({ "command": "sleep 20" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let g2: serde_json::Value = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell"))
        .json(&serde_json::json!({ "command": "echo two" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (g1, g2) = (
        g1["generation"].as_u64().unwrap(),
        g2["generation"].as_u64().unwrap(),
    );
    assert_ne!(g1, g2, "each command gets its own generation");
    assert_eq!(g2, g1 + 1, "generations are monotonic");

    // 收集事件直到 g2 终态；校验 kind 与 generation 归属。
    let mut seen_g2_terminal = false;
    let mut first_g1_seq = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut by_gen: HashMap<u64, Vec<serde_json::Value>> = HashMap::new();
    while !seen_g2_terminal {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for g2 terminal"
        );
        let ev = tokio::time::timeout_at(deadline, next_session_event(&mut sse))
            .await
            .unwrap();
        if ev.session_id != sid {
            continue;
        }
        assert_eq!(
            ev.kind,
            crate::daemon::run_loop::SessionEventKind::ShellOutput
        );
        assert_eq!(ev.run_id, "");
        let generation = ev.data["generation"].as_u64().unwrap();
        assert!(
            generation == g1 || generation == g2,
            "no cross-talk: {generation}"
        );
        assert!(
            ev.data["command"].is_string(),
            "command is repeated on every event"
        );
        if generation == g1 && first_g1_seq.is_none() {
            first_g1_seq = Some(ev.seq);
        }
        if generation == g2 && !ev.data["exit_code"].is_null() {
            seen_g2_terminal = true;
            assert_eq!(ev.data["exit_code"], 0);
        }
        by_gen.entry(generation).or_default().push(ev.data);
    }
    let g2_text: String = by_gen[&g2]
        .iter()
        .map(|d| d["chunk"].as_str().unwrap_or(""))
        .collect();
    assert!(g2_text.contains("two"), "g2 output: {g2_text:?}");
    assert!(
        !g2_text.contains('\u{1}'),
        "sentinel never reaches the client"
    );

    // after=N 重放：从 g1 首事件之前重放，必须包含 g1 的事件。
    let after = first_g1_seq.unwrap() - 1;
    let mut replay = client
        .get(format!("{base}/api/v1/sessions/{sid}/events?after={after}"))
        .send()
        .await
        .unwrap();
    let ev = next_session_event(&mut replay).await;
    assert_eq!(ev.session_id, sid);
    assert_eq!(
        ev.kind,
        crate::daemon::run_loop::SessionEventKind::ShellOutput
    );
    assert_eq!(ev.data["generation"].as_u64().unwrap(), g1);

    // cancel 幂等：命中返回 204，再取消同 generation 仍 204。
    let resp = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell/cancel"))
        .json(&serde_json::json!({ "generation": g1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    // cancel 只投递 kill；reader 在下一轮 poll（≤150ms）才把 generation 摘出
    // running 集合，这里轮询等待而非立即断言（异步摘除的竞态）。
    let drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if state.shell.running_generations(&sid).is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < drain_deadline,
            "running generations never drained: {:?}",
            state.shell.running_generations(&sid)
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        state.shell.running_generations(&sid).is_empty(),
        "g1 was cancelled, g2 finished"
    );
}

// ── Task 5 (change `unattended-permission-profile`): handler-level Propose
// wiring — resolve handler cuts off "Always", `execute_tool` is gated,
// `approve_tool` refuses `propose:` rules.
//
// Brief-placeholder mapping: `test_app()` → `test_app_state_default()` +
// `create_routers(...)`; `post_json` / `get_json` →
// `tower::Service::call` requests with the `Bearer test-token` header;
// `test_root_port` / `clone_port` → `RootToolPort::new(&state, "s-propose",
// "run-1", root, AgentExecutionContext::root(...))` inside an `Arc` (clone of
// the `Arc` for the spawned waiter).

/// Drive a root write through `RootToolPort` on a Propose session until the
/// bridge holds the pending `propose:` ask, then return (rule, request_id,
/// waiter). The waiter resolves once the HTTP resolve endpoint answers.
async fn drive_propose_root_write(
    state: &Arc<DaemonState>,
    session_id: &str,
) -> (
    String,
    String,
    tokio::task::JoinHandle<crate::agent::runtime::ports::ToolResponse>,
) {
    use crate::agent::runtime::ports::{ToolPort, ToolRequest};

    let root = state.effective_session_root(session_id).await;
    let agent = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new(session_id));
    let port = Arc::new(crate::daemon::run_loop::RootToolPort::new(
        state, session_id, "run-1", root, agent,
    ));
    let waiter = tokio::spawn({
        let port = Arc::clone(&port);
        let session_id = session_id.to_string();
        async move {
            port.execute(ToolRequest {
                name: "file_write".into(),
                arguments: serde_json::json!({
                    "path": "handler-propose.txt",
                    "content": "x"
                }),
                session_id,
                turn_id: None,
                invocation_id: None,
                parallel: false,
            })
            .await
        }
    });
    let mut pending = Vec::new();
    for _ in 0..200 {
        pending = state.permission_bridge.pending().await;
        if !pending.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(pending.len(), 1, "exactly one pending Propose ask");
    (
        pending[0].session_rule.clone(),
        pending[0].request_id.clone(),
        waiter,
    )
}

/// POST a JSON body to the protected router and return (status, body value).
async fn post_json(
    router: &mut axum::Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    use tower::Service as _;

    let response = router
        .call(
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", "Bearer test-token")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).unwrap_or(serde_json::json!(null));
    (status, value)
}

/// GET a JSON response from the protected router.
async fn get_json(router: &mut axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    use tower::Service as _;

    let response = router
        .call(
            axum::http::Request::builder()
                .method("GET")
                .uri(uri)
                .header("authorization", "Bearer test-token")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).unwrap_or(serde_json::json!(null));
    (status, value)
}

/// A session in Propose whose write ask is answered with `always: true` must
/// NOT learn `tool:file_write` as a rule; instead the approval is cached in
/// `propose_cache`. The `ModeChanged` broadcast must carry `mode == "propose"`.
#[tokio::test]
async fn resolve_permission_ignores_always_for_propose_asks() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    // Put the session in Propose.
    let mut events = state.global_event_hub.subscribe();
    let (status, _body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-propose", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Broadcast carries the serde value "propose" (no handler change needed).
    let mut saw_propose = false;
    for _ in 0..20 {
        let Ok(ev) = events.try_recv() else { break };
        if ev.kind == crate::daemon::global_events::GlobalEventKind::ModeChanged
            && ev.data["mode"] == serde_json::json!("propose")
        {
            saw_propose = true;
        }
    }
    assert!(
        saw_propose,
        "ModeChanged broadcast must carry mode == \"propose\""
    );

    // Drive a root write through the port so the gate raises a Propose ask.
    let (rule, request_id, waiter) = drive_propose_root_write(&state, "s-propose").await;
    assert!(rule.starts_with("propose:file_write:"), "{rule}");

    // "Always" must be ignored: no rule learned, cache populated.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": request_id,
            "approved": true,
            "always": true,
            "session_rule": rule
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !state
            .tool_executor
            .session_rules_handle()
            .read()
            .await
            .contains("tool:file_write"),
        "propose asks never become standing rules"
    );
    assert!(
        !state.propose_cache.is_empty(),
        "approval must be remembered in the process-local propose cache"
    );
    let response = waiter.await.expect("join");
    assert!(
        response.success,
        "the gated write completes once the ask is approved: {:?}",
        response.content
    );

    // GET /permission-mode reports propose.
    let (status, get) = get_json(&mut app, "/api/v1/permission-mode?session_id=s-propose").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(get["mode"], serde_json::json!("propose"));
}

/// Regression: a NON-Propose ask answered with `always: true` still learns
/// the standing rule — behaviour byte-for-byte unchanged.
#[tokio::test]
async fn resolve_permission_still_learns_rule_for_normal_asks_regression() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
        "req-normal",
        "s-normal",
        "file_write",
        "test",
        "tool:file_write",
    );
    let waiter = tokio::spawn({
        let bridge = Arc::clone(&state.permission_bridge);
        async move { bridge.request_indefinite(approval).await }
    });
    for _ in 0..200 {
        if !state.permission_bridge.pending().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": "req-normal",
            "approved": true,
            "always": true,
            "session_rule": "tool:file_write"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        state
            .tool_executor
            .session_rules_handle()
            .read()
            .await
            .contains("tool:file_write"),
        "normal asks must still learn the rule on always=true"
    );
    assert!(waiter.await.expect("join"));
}

/// The pending approval is authoritative: a client cannot turn a real Propose
/// ask into a persistent rule by forging a non-Propose `session_rule`.
#[tokio::test]
async fn resolve_permission_uses_server_propose_classification_despite_forged_rule() {
    let (state, temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let (status, _body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-forged-resolve", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_rule, request_id, waiter) = drive_propose_root_write(&state, "s-forged-resolve").await;

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": request_id,
            "approved": true,
            "always": true,
            "session_rule": "tool:file_write"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !state
            .tool_executor
            .session_rules_handle()
            .read()
            .await
            .contains("tool:file_write"),
        "a forged non-Propose rule must not be learned for a Propose ask"
    );
    assert!(
        state
            .propose_cache
            .contains(&crate::permissions::propose_cache_key_scoped(
                &crate::permissions::ProposeScope::new("s-forged-resolve", temp.path()),
                "file_write",
                &serde_json::json!({"path": "handler-propose.txt", "content": "x"}),
            )),
        "the approval is cached under the server-side pending session"
    );
    assert!(waiter.await.expect("join").success);
}

/// Older clients may omit `session_rule`; the server still learns its own
/// pending rule for an ordinary `always` approval.
#[tokio::test]
async fn resolve_permission_uses_server_rule_when_client_rule_is_omitted() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
        "req-normal-omitted-rule",
        "s-normal-omitted-rule",
        "file_write",
        "test",
        "tool:file_write",
    );
    let waiter = tokio::spawn({
        let bridge = Arc::clone(&state.permission_bridge);
        async move { bridge.request_indefinite(approval).await }
    });
    for _ in 0..200 {
        if !state.permission_bridge.pending().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": "req-normal-omitted-rule",
            "approved": true,
            "always": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        state
            .tool_executor
            .session_rules_handle()
            .read()
            .await
            .contains("tool:file_write"),
        "the server-side pending rule must be learned"
    );
    assert!(waiter.await.expect("join"));
}

/// A denied Propose ask forgets the pending key and the waiter resolves
/// `false`; approving an id whose key was already forgotten must not error.
#[tokio::test]
async fn resolve_permission_forgets_propose_key_on_deny_and_tolerates_missing_key() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let (status, _body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-deny", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (rule, request_id, waiter) = drive_propose_root_write(&state, "s-deny").await;
    assert!(rule.starts_with("propose:file_write:"), "{rule}");

    // Deny: the drop guard already took the key; resolve must succeed and the
    // cache must stay empty.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": request_id,
            "approved": false,
            "always": false,
            "session_rule": rule.clone()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        state.propose_cache.is_empty(),
        "deny must never populate the propose cache"
    );
    let response = waiter.await.expect("join");
    assert!(!response.success, "denied write must fail");

    // Late approved answer for a request id whose pending key is gone:
    // `take_request` returns None — the handler must not require it.
    let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
        "req-missing-key",
        "s-deny",
        "file_write",
        "propose mode: file_write is not read-only and needs approval",
        rule,
    );
    let waiter = tokio::spawn({
        let bridge = Arc::clone(&state.permission_bridge);
        async move { bridge.request_indefinite(approval).await }
    });
    for _ in 0..200 {
        if !state.permission_bridge.pending().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": "req-missing-key",
            "approved": true,
            "always": true,
            "session_rule": "propose:file_write:abcdef0123456789"
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "missing propose key on approve must not error: {body}"
    );
    assert!(waiter.await.expect("join"));
}

/// A Needs you inbox entry for the resolve-path tests (Task 1.4): the bridges
/// normally mint these, but the late-answer/late-resolve paths start from a
/// restored inbox entry whose waiter is already gone.
fn needs_you_entry_for_test(
    id: &str,
    kind: crate::teams::needs_you_sink::NeedsYouKind,
) -> crate::teams::needs_you_sink::NeedsYouEntry {
    crate::teams::needs_you_sink::NeedsYouEntry {
        id: id.to_string(),
        kind,
        session_id: "s-needs-you".into(),
        project: String::new(),
        summary: "pick one".into(),
        payload: serde_json::json!({}),
        status: crate::teams::needs_you_sink::NeedsYouStatus::Pending,
        created_at: chrono::Utc::now(),
        resolved_at: None,
        resolution: None,
        delivered_at: None,
    }
}

/// Task 1.4 Step 1 baseline (1/3): `POST /interactions/:id/resolve` 回答一次 →
/// `{resolved:true}`；再答同 id → 409 且 body 含首次答案；未知 id → 404。
/// Bodies are compared field-for-field so the extraction into
/// `resolve_interaction_internal` cannot drift the HTTP contract.
#[tokio::test]
async fn interaction_resolve_http_contract_is_exact_for_first_duplicate_and_unknown() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let payload = crate::daemon::interaction_bridge::QuestionPayload::from_args(
        &serde_json::json!({
            "question": "pick one",
            "options": [{"label": "A", "description": ""}]
        }),
        "s-interaction-http",
    );
    let request_id = payload.request_id.clone();
    let bridge = state.interaction_bridge.clone();
    let waiter = tokio::spawn(async move { bridge.request(payload).await });
    for _ in 0..200 {
        if !state.interaction_bridge.pending().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let url = format!("/api/v1/interactions/{request_id}/resolve");
    let (status, body) = post_json(&mut app, &url, serde_json::json!({ "answer": "A" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "resolved": true }));
    assert_eq!(waiter.await.expect("waiter joins"), "A");

    // Duplicate answer → 409 carrying the standing (first) answer.
    let (status, body) = post_json(&mut app, &url, serde_json::json!({ "answer": "B" })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        serde_json::json!({ "resolved": false, "answer": "A" })
    );

    // Unknown id → 404.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/interactions/never-existed/resolve",
        serde_json::json!({ "answer": "{}" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, serde_json::json!({ "error": "unknown interaction" }));
}

/// Task 1.4 Step 1 baseline (2/3): `resolve_subagent_permission` 的首答是
/// `{success:true,resolved:true}`；重复答案 → 409 且 `approved` 等于首次决定；
/// 未知 id → 404 `{success:false,resolved:false}`。
#[tokio::test]
async fn resolve_permission_http_contract_is_exact_for_first_duplicate_and_unknown() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
        "req-http-contract",
        "s-http-contract",
        "run_shell_command",
        "not in rules",
        "command:cargo test",
    );
    let waiter = tokio::spawn({
        let bridge = Arc::clone(&state.permission_bridge);
        async move { bridge.request_indefinite(approval).await }
    });
    for _ in 0..200 {
        if !state.permission_bridge.pending().await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": "req-http-contract",
            "approved": true,
            "always": false
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({ "success": true, "resolved": true })
    );
    assert!(waiter.await.expect("waiter joins"));

    // Duplicate (contradictory) answer → 409 with the standing decision.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({ "request_id": "req-http-contract", "approved": false }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body,
        serde_json::json!({ "success": false, "resolved": true, "approved": true })
    );

    // Unknown id → 404.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({ "request_id": "nope", "approved": true }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        serde_json::json!({ "success": false, "resolved": false })
    );
}

/// Task 1.4 Step 1 baseline (3/3): 迟到回答（waiter 已消失、inbox 仍有 pending
/// 条目）在两个端点上的响应体必须逐字段不变。
#[tokio::test]
async fn late_answers_http_contract_is_exact_for_interactions_and_permissions() {
    use crate::teams::needs_you_sink::NeedsYouKind;

    let (state, _temp) = test_app_state_default().await;
    state
        .needs_you_store
        .upsert_pending(needs_you_entry_for_test(
            "req-late-http",
            NeedsYouKind::Question,
        ));
    state
        .needs_you_store
        .upsert_pending(needs_you_entry_for_test(
            "req-late-perm-http",
            NeedsYouKind::Permission,
        ));
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let (status, body) = post_json(
        &mut app,
        "/api/v1/interactions/req-late-http/resolve",
        serde_json::json!({ "answer": "B" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({ "resolved": true, "late": true, "delivery": "next_turn" })
    );

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": "req-late-perm-http",
            "approved": true,
            "always": false
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({ "success": true, "resolved": true, "late": true })
    );
}

/// Task 1.4 Step 2 (1/3): the in-process resolution path wakes the real
/// InteractionBridge waiter and distinguishes a duplicate answer
/// (409 semantics) from an unknown id.
#[tokio::test]
async fn resolve_interaction_internal_wakes_bridge_waiter() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let payload = crate::daemon::interaction_bridge::QuestionPayload::from_args(
        &serde_json::json!({"question":"pick one","options":[{"label":"A","description":""}]}),
        "sess-1",
    );
    let request_id = payload.request_id.clone();
    let bridge = state.interaction_bridge.clone();
    let waiter = tokio::spawn(async move { bridge.request(payload).await });
    tokio::task::yield_now().await;
    for _ in 0..200 {
        if !state.interaction_bridge.pending().await.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        resolve_interaction_internal(&state, &request_id, "A".to_string()).await,
        InteractionResolution::Resolved
    );
    assert_eq!(waiter.await.unwrap(), "A");
    // Second answer is AlreadyResolved (409 semantics), not NotFound.
    assert_eq!(
        resolve_interaction_internal(&state, &request_id, "B".to_string()).await,
        InteractionResolution::AlreadyResolved("A".to_string())
    );
    // Never-seen id: no live waiter and no inbox entry.
    assert_eq!(
        resolve_interaction_internal(&state, "never-existed", "A".to_string()).await,
        InteractionResolution::NotFound
    );
}

/// Task 1.4 Step 2 (2/3): the in-process permission path wakes the real
/// PermissionBridge waiter, never learns a rule when `always == false`
/// (connector semantics), and reports duplicate/unknown ids.
#[tokio::test]
async fn resolve_permission_internal_wakes_bridge_waiter_and_does_not_learn_rules() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let approval = crate::teams::permission_bridge::StructuredApproval::policy_ask(
        "req-1",
        "sess-1",
        "run_shell_command",
        "not in rules",
        "command:cargo test",
    );
    let bridge = state.permission_bridge.clone();
    let waiter = tokio::spawn(async move { bridge.request_indefinite(approval).await });
    tokio::task::yield_now().await;
    for _ in 0..200 {
        if !state.permission_bridge.pending().await.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        resolve_permission_internal(&state, "req-1", true, false).await,
        PermissionResolution::Resolved
    );
    assert!(waiter.await.unwrap());
    assert!(
        !state
            .tool_executor
            .session_rules_handle()
            .read()
            .await
            .contains("command:cargo test"),
        "always=false must never learn a session rule"
    );
    assert_eq!(
        resolve_permission_internal(&state, "req-1", false, false).await,
        PermissionResolution::AlreadyResolved(true)
    );
    assert_eq!(
        resolve_permission_internal(&state, "nope", true, true).await,
        PermissionResolution::NotFound
    );
}

/// Task 1.4 Step 2 (3/3): a late answer (waiter gone, inbox entry still
/// pending) records the decision in the durable inbox and reports the `late`
/// outcome so the HTTP handler can keep emitting `late: true` /
/// `delivery: "next_turn"`.
#[tokio::test]
async fn late_answer_records_needs_you_and_reports_late() {
    use crate::teams::needs_you_sink::{NeedsYouKind, NeedsYouStatus};

    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    state
        .needs_you_store
        .upsert_pending(needs_you_entry_for_test("req-late", NeedsYouKind::Question));
    let out = resolve_interaction_internal(&state, "req-late", "B".to_string()).await;
    assert_eq!(out, InteractionResolution::ResolvedLate);
    let entry = state.needs_you_store.get("req-late").unwrap();
    assert_eq!(entry.status, NeedsYouStatus::Resolved);
    assert_eq!(entry.resolution.unwrap()["answer"], "B");

    // Permission side: same late path, `{approved, late}` recorded.
    state
        .needs_you_store
        .upsert_pending(needs_you_entry_for_test(
            "req-late-perm",
            NeedsYouKind::Permission,
        ));
    let out = resolve_permission_internal(&state, "req-late-perm", true, false).await;
    assert_eq!(out, PermissionResolution::ResolvedLate);
    let entry = state.needs_you_store.get("req-late-perm").unwrap();
    assert_eq!(entry.status, NeedsYouStatus::Resolved);
    assert_eq!(entry.resolution.unwrap()["approved"], true);

    // Answering an already-resolved inbox entry is a conflict (409), not 404.
    assert_eq!(
        resolve_interaction_internal(&state, "req-late", "C".to_string()).await,
        InteractionResolution::AlreadyResolved("B".to_string())
    );
    assert_eq!(
        resolve_permission_internal(&state, "req-late-perm", false, false).await,
        PermissionResolution::AlreadyResolved(true)
    );
}

/// `POST /api/v1/tools/execute` is the third policy caller: a Propose write
/// must return `permission_required` carrying the synthetic `propose:` rule
/// even when `tool:file_write` is approved. The response itself is the ask
/// (purely reactive — no bridge waiter is registered for `/tools/execute`);
/// the HTTP caller answers by retrying once approval is cached.
#[tokio::test]
async fn execute_tool_endpoint_returns_permission_required_for_propose_write() {
    let (state, temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let (status, _body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-ex", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // A rule that would Allow the write in Normal mode must NOT short-circuit
    // Propose (the gate runs before policy).
    state
        .tool_executor
        .approve_rule("tool:file_write".into())
        .await;

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-ex",
            "tool_name": "file_write",
            "arguments": {"path": "ex-propose.txt", "content": "x"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], serde_json::json!(false));
    let pr = body["permission_required"]
        .as_object()
        .expect("permission_required must be present for a Propose write");
    assert!(
        pr["session_rule"]
            .as_str()
            .unwrap()
            .starts_with("propose:file_write:"),
        "permission_required must carry the synthetic propose rule: {pr:?}"
    );

    // The response is the ask (no bridge waiter — the HTTP client answers by
    // other means). With a cached approval for the byte-identical call the
    // retry passes the gate (cache_hit) and executes.
    let key = crate::permissions::propose_cache_key_scoped(
        &crate::permissions::ProposeScope::new("s-ex", temp.path()),
        "file_write",
        &serde_json::json!({"path": "ex-propose.txt", "content": "x"}),
    );
    state.propose_cache.insert(key, "s-ex".into());
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-ex",
            "tool_name": "file_write",
            "arguments": {"path": "ex-propose.txt", "content": "x"}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["permission_required"].is_null(),
        "cached approval must not re-ask: {body}"
    );
    assert_eq!(body["success"], serde_json::json!(true), "{body}");
}

// ── Task 12 (change `unattended-permission-profile`, Critical 2): the legacy
// client-side `/tools/execute` AllowOnce flow is fixed by a dedicated
// `POST /api/v1/tools/approve-propose` endpoint. The TUI's AllowOnce branch
// posts the original `propose:` rule + the byte-identical arguments; the
// handler recomputes the cache key, verifies the rule's short digest, and
// inserts into `propose_cache` — the retry then passes the gate.

/// End-to-end: a Propose write via `/tools/execute` returns
/// `permission_required` with a `propose:` rule; `approve-propose` with the
/// original arguments returns 200 and the byte-identical retry executes.
#[tokio::test]
async fn approve_propose_end_to_end_legacy_allow_once_flow() {
    let (state, temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let (status, _body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-ap", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let args = serde_json::json!({
        "path": temp.path().join("approve-propose-e2e.txt").to_string_lossy(),
        "content": "allow-once"
    });
    // 1) The write is gated: permission_required carries the propose: rule.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-ap",
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rule = body["permission_required"]["session_rule"]
        .as_str()
        .unwrap_or_else(|| panic!("propose write must ask: {body}"))
        .to_string();
    assert!(rule.starts_with("propose:file_write:"), "{rule}");
    assert!(
        !temp.path().join("approve-propose-e2e.txt").exists(),
        "the gated write must not have run yet"
    );

    // 2) The legacy AllowOnce answer: approve the propose rule with the
    //    byte-identical arguments.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_rule": rule,
            "session_id": "s-ap",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], serde_json::json!(true), "{body}");
    assert!(
        state
            .propose_cache
            .contains(&crate::permissions::propose_cache_key_scoped(
                &crate::permissions::ProposeScope::new("s-ap", temp.path()),
                "file_write",
                &args,
            )),
        "approval must land in the propose cache"
    );

    // 3) Retry: the gate's cache_hit short-circuits and the write runs.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-ap",
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["permission_required"].is_null(),
        "cached approval must not re-ask: {body}"
    );
    assert_eq!(body["success"], serde_json::json!(true), "{body}");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("approve-propose-e2e.txt")).expect("written"),
        "allow-once"
    );
}

/// Leaving Propose must restore Normal's ordinary policy path: a non-read-only
/// call cannot be auto-approved by the Propose-only cache entry.
#[tokio::test]
async fn normal_mode_does_not_use_cached_propose_approval() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let session_id = "s-normal-after-propose";
    let args = serde_json::json!({"path": "normal-after-propose.txt", "content": "x"});

    let (status, _) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": session_id, "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": session_id,
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rule = body["permission_required"]["session_rule"]
        .as_str()
        .expect("Propose call must ask")
        .to_string();
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_id": session_id,
            "session_rule": rule,
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": session_id, "mode": "normal"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": session_id,
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], serde_json::json!(false), "{body}");
    let normal_rule = body["permission_required"]["session_rule"]
        .as_str()
        .unwrap_or_else(|| panic!("Normal must follow its ordinary Ask path: {body}"));
    assert!(!normal_rule.starts_with("propose:"), "{normal_rule}");
    assert!(
        !state.propose_cache.is_empty(),
        "the cache need not be cleared; it must be ignored"
    );
}

/// Full manual/script verification for openspec 4.2. One real daemon state,
/// protected router, root tool port and tempdir-backed filesystem are shared
/// by all seven steps; each observation is printed for `--nocapture` logs.
#[tokio::test]
async fn propose_full_scenario() {
    use crate::agent::runtime::ports::{ToolPort, ToolRequest};

    async fn wait_for_ask(
        state: &Arc<DaemonState>,
    ) -> crate::teams::permission_bridge::StructuredApproval {
        for _ in 0..200 {
            let pending = state.permission_bridge.pending().await;
            if pending.len() == 1 {
                return pending.into_iter().next().expect("one pending ask");
            }
            assert!(pending.is_empty(), "expected at most one pending ask");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for a permission ask");
    }

    let (state, temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let session_id = "s-propose-full-scenario";
    let turn_id = "propose-full-scenario-turn";
    let root = state.effective_session_root(session_id).await;
    let agent = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new(session_id));
    let port = Arc::new(crate::daemon::run_loop::RootToolPort::new(
        &state,
        session_id,
        "run-propose-full-scenario",
        root.clone(),
        agent,
    ));
    let request = |name: &str, arguments: serde_json::Value| ToolRequest {
        name: name.to_string(),
        arguments,
        session_id: session_id.to_string(),
        turn_id: Some(turn_id.to_string()),
        invocation_id: None,
        parallel: false,
    };

    // 1. Switch the session to Propose through the real HTTP handler.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": session_id, "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get_json(
        &mut app,
        &format!("/api/v1/permission-mode?session_id={session_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], serde_json::json!("propose"));
    println!("STEP 1: mode=propose set");

    // 2. Read-only tools bypass the Propose ask entirely.
    let read_path = temp.path().join("propose-full-scenario-read.txt");
    std::fs::write(&read_path, "read-ok").expect("seed readable file");
    let read_args = serde_json::json!({"path": read_path.to_string_lossy()});
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        port.execute(request("file_read", read_args)),
    )
    .await
    .expect("file_read must not wait for approval");
    assert!(response.success, "file_read failed: {}", response.content);
    assert!(response.content.contains("read-ok"), "{}", response.content);
    assert!(state.permission_bridge.pending().await.is_empty());
    println!("STEP 2: file_read executed without ask");

    // 3. A write raises a synthetic Propose ask and persists a Needs You item.
    let target_path = temp.path().join("propose-full-scenario-target.txt");
    std::fs::write(&target_path, "before").expect("seed write target");
    let write_args = serde_json::json!({
        "path": target_path.to_string_lossy(),
        "content": "approved-content"
    });
    let first_write = tokio::spawn({
        let port = Arc::clone(&port);
        let request = request("file_write", write_args.clone());
        async move { port.execute(request).await }
    });
    let ask = wait_for_ask(&state).await;
    assert!(
        ask.session_rule.starts_with("propose:file_write:"),
        "{ask:?}"
    );
    let (status, body) = get_json(
        &mut app,
        &format!("/api/v1/needs-you?status=pending&session_id={session_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| {
                entry["id"] == serde_json::json!(ask.request_id)
                    && entry["kind"] == serde_json::json!("permission")
            })),
        "Needs You must contain the pending permission ask: {body}"
    );
    println!("STEP 3: file_write raised a propose ask; needs-you kind==permission present");

    // 4. `always` is deliberately ignored for Propose. Approval only populates
    // the identical-call cache; the real write still captures its checkpoint.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": ask.request_id,
            "approved": true,
            "always": true,
            "session_rule": ask.session_rule,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response = first_write.await.expect("first write waiter join");
    assert!(
        response.success,
        "approved write failed: {}",
        response.content
    );
    assert_eq!(
        std::fs::read_to_string(&target_path).expect("approved file must exist"),
        "approved-content"
    );
    let rules = state.tool_executor.session_rules_handle();
    assert!(
        !rules.read().await.contains("tool:file_write"),
        "always=true must not learn a standing file_write rule"
    );
    let cache_key = crate::permissions::propose_cache_key_scoped(
        &crate::permissions::ProposeScope::new(session_id, &root),
        "file_write",
        &write_args,
    );
    assert!(state.propose_cache.contains(&cache_key));
    let (status, body) = get_json(&mut app, "/api/v1/checkpoints").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.as_array()
            .is_some_and(|turns| turns.iter().any(|turn| {
                turn["turn_id"].as_str() == Some(turn_id)
                    && turn["files"].as_array().is_some_and(|files| {
                        files.iter().any(|file| {
                            file["path"].as_str().is_some_and(|path| {
                                std::path::Path::new(path).file_name() == target_path.file_name()
                            })
                        })
                    })
            })),
        "the /undo checkpoint listing must contain the written file: {body}"
    );
    println!("STEP 4: approved with always:true → file written, NO session rule learned, checkpoint captured");

    // 5. The byte-identical retry is answered by the cache without the bridge.
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        port.execute(request("file_write", write_args.clone())),
    )
    .await
    .expect("identical retry must not wait for a new ask");
    assert!(
        response.success,
        "identical retry failed: {}",
        response.content
    );
    assert!(state.permission_bridge.pending().await.is_empty());
    println!("STEP 5: identical retry executed without a new ask");

    // 6. Changing one argument produces a different cache key and asks again.
    let changed_args = serde_json::json!({
        "path": target_path.to_string_lossy(),
        "content": "changed-content"
    });
    let changed_write = tokio::spawn({
        let port = Arc::clone(&port);
        let request = request("file_write", changed_args);
        async move { port.execute(request).await }
    });
    let changed_ask = wait_for_ask(&state).await;
    assert_ne!(changed_ask.request_id, ask.request_id);
    assert!(
        changed_ask.session_rule.starts_with("propose:file_write:"),
        "{changed_ask:?}"
    );
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": changed_ask.request_id,
            "approved": false,
            "always": false,
            "session_rule": changed_ask.session_rule,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!changed_write.await.expect("changed write join").success);
    println!("STEP 6: changed args raised a new ask");

    // 7. Normal does not consume the still-present Propose cache entry: the
    // identical write reaches the ordinary policy path and asks with its rule.
    let (status, body) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": session_id, "mode": "normal"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(state.propose_cache.contains(&cache_key));
    let normal_write = tokio::spawn({
        let port = Arc::clone(&port);
        let request = request("file_write", write_args);
        async move { port.execute(request).await }
    });
    let normal_ask = wait_for_ask(&state).await;
    assert!(
        !normal_ask.session_rule.starts_with("propose:"),
        "Normal must use its ordinary policy rule: {normal_ask:?}"
    );
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/resolve-permission",
        serde_json::json!({
            "request_id": normal_ask.request_id,
            "approved": false,
            "always": false,
            "session_rule": normal_ask.session_rule,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!normal_write.await.expect("normal write join").success);
    println!("STEP 7: normal mode ignores the propose cache");
}

#[tokio::test]
async fn delete_session_prunes_only_its_propose_approvals() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let key = |session_id: &str| {
        crate::permissions::propose_cache_key_scoped(
            &crate::permissions::ProposeScope::new(session_id, state.projects.main_root()),
            "file_write",
            &serde_json::json!({"path": "x", "content": "x"}),
        )
    };
    state.propose_cache.insert(key("deleted"), "deleted".into());
    state.propose_cache.insert(key("kept"), "kept".into());

    let result = delete_session(State(state.clone()), Path("deleted".to_string())).await;

    assert!(result.is_ok(), "{result:?}");
    assert_eq!(state.propose_cache.len(), 1);
    assert!(state.propose_cache.contains(&key("kept")));
}

#[tokio::test]
async fn stale_subagent_cleanup_prunes_only_stale_propose_approvals() {
    let (state, _temp) = test_app_state_default().await;
    let key = |session_id: &str| {
        crate::permissions::propose_cache_key_scoped(
            &crate::permissions::ProposeScope::new(session_id, state.projects.main_root()),
            "file_write",
            &serde_json::json!({"path": "x", "content": "x"}),
        )
    };
    state.propose_cache.insert(key("stale"), "stale".into());
    state.propose_cache.insert(key("live"), "live".into());
    state.subagent_poll_times.write().await.insert(
        "stale".into(),
        std::time::Instant::now() - std::time::Duration::from_secs(2),
    );
    state.touch_subagent_session("live").await;

    state
        .cleanup_stale_subagent_sessions(std::time::Duration::from_secs(1))
        .await;

    assert!(!state.subagent_poll_times.read().await.contains_key("stale"));
    assert!(state.subagent_poll_times.read().await.contains_key("live"));
    assert!(!state.propose_cache.contains(&key("stale")));
    assert!(state.propose_cache.contains(&key("live")));
}

/// Tamper guard: arguments that do not reproduce the rule's short digest are
/// rejected with 400 and nothing is cached (a client must not be able to use
/// one propose rule to approve different arguments).
#[tokio::test]
async fn approve_propose_rejects_tampered_arguments() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let original_args = serde_json::json!({"path": "orig.txt", "content": "original content"});
    let (status, _) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-ap", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-ap",
            "tool_name": "file_write",
            "arguments": original_args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rule = body["permission_required"]["session_rule"]
        .as_str()
        .unwrap_or_else(|| panic!("Propose write must ask: {body}"))
        .to_string();

    let tampered_args = serde_json::json!({"path": "orig.txt", "content": "tampered"});
    let (status, _body) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_rule": rule,
            "session_id": "s-ap",
            "arguments": tampered_args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        !state
            .propose_cache
            .contains(&crate::permissions::propose_cache_key_scoped(
                &crate::permissions::ProposeScope::new(
                    "s-ap",
                    state.effective_session_root("s-ap").await,
                ),
                "file_write",
                &tampered_args,
            )),
        "a digest mismatch must not populate the cache"
    );
}

/// Forgery regression: even a full, self-computed 16-hex digest is insufficient
/// when `/tools/execute` never issued that exact ask. The unrelated ask models
/// a token holder observing a legitimate rule before forging another call.
#[tokio::test]
async fn approve_propose_rejects_digest_for_ask_never_issued() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let observed_args = serde_json::json!({"path": "observed.txt", "content": "observed"});
    let forged_args = serde_json::json!({"path": "forged.txt", "content": "forged"});

    let (status, _) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-forged", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-forged",
            "tool_name": "file_write",
            "arguments": observed_args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["permission_required"]["session_rule"]
            .as_str()
            .is_some_and(|rule| rule.starts_with("propose:file_write:")),
        "precondition: an unrelated ask was issued: {body}"
    );

    let forged_key = crate::permissions::propose_cache_key_scoped(
        &crate::permissions::ProposeScope::new(
            "s-forged",
            state.effective_session_root("s-forged").await,
        ),
        "file_write",
        &forged_args,
    );
    let forged_rule = format!(
        "propose:file_write:{}",
        &forged_key.rsplit(':').next().expect("digest")[..16]
    );
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_rule": forged_rule,
            "session_id": "s-forged",
            "arguments": forged_args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        !state.propose_cache.contains(&forged_key),
        "an unissued ask must not populate the approval cache"
    );
}

/// A registered full-digest ask must not be replaceable by a one-hex-character
/// prefix, which would otherwise match many unrelated calls by chance.
#[tokio::test]
async fn approve_propose_rejects_truncated_digest_for_registered_ask() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    let args = serde_json::json!({"path": "truncated.txt", "content": "x"});

    let (status, _) = post_json(
        &mut app,
        "/api/v1/permission-mode",
        serde_json::json!({"session_id": "s-truncated", "mode": "propose"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": "s-truncated",
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rule = body["permission_required"]["session_rule"]
        .as_str()
        .unwrap_or_else(|| panic!("Propose write must ask: {body}"))
        .to_string();
    let (tool, digest) = rule
        .trim_start_matches(crate::permissions::PROPOSE_RULE_PREFIX)
        .rsplit_once(':')
        .expect("issued rule shape");
    assert_eq!(digest.len(), 16);
    let truncated_rule = format!(
        "{}{}:{}",
        crate::permissions::PROPOSE_RULE_PREFIX,
        tool,
        &digest[..1]
    );

    let (status, body) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_rule": truncated_rule,
            "session_id": "s-truncated",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        state.propose_cache.is_empty(),
        "a truncated rule must not authorize any cached call"
    );
}

/// Final review Flag A: a root approval belongs to its session and effective
/// project root. Project B must re-ask for a byte-identical call.
#[tokio::test]
async fn approve_propose_does_not_leak_across_projects() {
    let (state, project_a) = test_app_state_default().await;
    let state = Arc::new(state);
    let project_b = tempfile::tempdir().expect("project B");
    let project_b_root = project_b.path().canonicalize().expect("canonical B");
    let session_a = state
        .session_manager
        .create(Some("propose-project-a"))
        .await
        .expect("session A");
    let session_b = state
        .session_manager
        .create(Some("propose-project-b"))
        .await
        .expect("session B");
    state.bind_session_worktree(&session_b.id, project_b_root);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());
    for session_id in [&session_a.id, &session_b.id] {
        let (status, _) = post_json(
            &mut app,
            "/api/v1/permission-mode",
            serde_json::json!({"session_id": session_id, "mode": "propose"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let args = serde_json::json!({"path":"notes.txt","content":"x"});

    let (status, body_a) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": session_a.id,
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rule = body_a["permission_required"]["session_rule"]
        .as_str()
        .expect("project A asks")
        .to_string();
    let (status, _) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_rule": rule,
            "session_id": session_a.id,
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body_b) = post_json(
        &mut app,
        "/api/v1/tools/execute",
        serde_json::json!({
            "session_id": session_b.id,
            "tool_name": "file_write",
            "arguments": args,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body_b["permission_required"].is_object(),
        "project B must re-ask instead of spending A's approval: {body_b}"
    );
    assert!(!project_a.path().join("notes.txt").exists());
    assert!(!project_b.path().join("notes.txt").exists());
}

/// `approve-propose` refuses non-propose rules with 400; `approve_tool` keeps
/// its own 400-for-propose guard (correct behaviour, unchanged).
#[tokio::test]
async fn approve_propose_rejects_non_propose_rule() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let (status, _body) = post_json(
        &mut app,
        "/api/v1/tools/approve-propose",
        serde_json::json!({
            "session_rule": "tool:file_write",
            "session_id": "s-ap",
            "arguments": {},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        state.propose_cache.is_empty(),
        "a rejected non-propose rule must not populate the cache"
    );

    // Malformed propose rules (no tool or no digest segment) are also 400.
    for rule in [
        "propose:",
        "propose:file_write",
        "propose::",
        "propose::deadbeef",
    ] {
        let (status, _body) = post_json(
            &mut app,
            "/api/v1/tools/approve-propose",
            serde_json::json!({
                "session_rule": rule,
                "session_id": "s-ap",
                "arguments": {},
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}");
    }

    // The existing guard is untouched: propose rules still 400 on /approve.
    let (status, _body) = post_json(
        &mut app,
        "/api/v1/tools/approve",
        serde_json::json!({"session_rule": "propose:file_write:abcdef0123456789"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// `approve_tool` must refuse to learn `propose:` synthetic rules; ordinary
/// rules still return 200.
#[tokio::test]
async fn approve_tool_rejects_propose_rule() {
    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    let (status, _body) = post_json(
        &mut app,
        "/api/v1/tools/approve",
        serde_json::json!({"session_rule": "propose:file_write:abcdef0123456789"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        !state
            .tool_executor
            .session_rules_handle()
            .read()
            .await
            .contains("propose:file_write:abcdef0123456789"),
        "a rejected propose rule must not be learned"
    );

    // Normal rules are unaffected.
    let (status, _body) = post_json(
        &mut app,
        "/api/v1/tools/approve",
        serde_json::json!({"session_rule": "tool:file_read"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

// ── Reusable session execution internals (automations-scheduler Task 3) ──────

/// Security regression (metadata authority bypass): a plain HTTP create may
/// not write the daemon-owned session metadata keys. `worktree` is read as
/// the session's execution root (and permission-policy root) by
/// `effective_session_root` and rebuilt into the in-memory binding map by
/// `reconcile_worktree_bindings`; `auto_compaction` is the persisted request
/// view. A client that supplied them verbatim could point its session at a
/// directory outside the project, or forge the model's compacted view.
#[tokio::test]
async fn create_session_client_cannot_forge_reserved_metadata_authority() {
    use crate::daemon::models::CreateSessionRequest;
    use axum::extract::State;
    use axum::Json;

    let (state, temp) = test_app_state_default().await;
    let project_root = temp.path().canonicalize().unwrap();
    let state = Arc::new(state);

    // An out-of-project directory that really exists, so the forged binding
    // would be usable if the daemon honoured it.
    let outside = tempfile::tempdir().unwrap();
    let outside_dir = outside.path().canonicalize().unwrap();

    let mut metadata = HashMap::new();
    metadata.insert(
        "worktree".into(),
        serde_json::json!({
            "path": outside_dir.to_string_lossy(),
            "branch": "pwned",
        }),
    );
    // A well-formed forged compaction snapshot (right schema version) so the
    // only thing keeping it out is the create boundary.
    metadata.insert(
        crate::context::memory_session::AUTO_COMPACTION_METADATA_KEY.into(),
        serde_json::json!({
            "version": 1,
            "summary": "forged summary",
            "boundary": 0,
            "micro_compact_frontier": 0,
        }),
    );

    let Json(resp) = create_session(
        State(state.clone()),
        Json(CreateSessionRequest {
            name: Some("forge".to_string()),
            project_path: None,
            metadata,
        }),
    )
    .await
    .expect("create_session still succeeds for a plain client");

    let sid = resp.id.clone();

    // 1. Nothing reserved reached the session record.
    let loaded = state.session_manager.get(&sid).await.unwrap();
    assert!(
        !loaded.metadata.contains_key("worktree"),
        "client-supplied worktree binding must not be persisted"
    );
    assert!(
        !loaded
            .metadata
            .contains_key(crate::context::memory_session::AUTO_COMPACTION_METADATA_KEY),
        "client-supplied compaction view must not be persisted"
    );
    assert!(crate::context::memory_session::worktree_of(&loaded).is_none());
    assert!(
        crate::context::memory_session::auto_compaction_state(&loaded).is_none(),
        "no forged compaction view may survive"
    );

    // 2. The startup reconcile (which trusts persisted metadata) must not
    //    bind anything either.
    crate::daemon::session_admin::reconcile_worktree_bindings(&state).await;
    assert!(
        state.session_workdir(&sid).is_none(),
        "reconcile must not bind a client-supplied worktree"
    );

    // 3. The execution / permission root stays the project root.
    assert_eq!(state.effective_session_root(&sid).await, project_root);

    // 4. The response never echoes reserved keys (the worktree has its own
    //    typed field, which stays None here).
    assert!(resp.worktree.is_none());
    if let Some(exposed) = &resp.metadata {
        assert!(!exposed.contains_key("worktree"));
        assert!(!exposed.contains_key(crate::context::memory_session::AUTO_COMPACTION_METADATA_KEY));
    }
}

/// Defence in depth for the trusted entry point too: even an in-process
/// caller cannot use `create_session_internal` to mint a worktree binding or
/// a compaction view. Those only ever come from `bind_worktree_internal`
/// (project-root validated) and the run loop's compaction save, so there is
/// exactly one root authority.
#[tokio::test]
async fn create_session_internal_strips_reserved_metadata_keys() {
    let (state, temp) = test_app_state_default().await;
    let project_root = temp.path().canonicalize().unwrap();

    let outside = tempfile::tempdir().unwrap();
    let outside_dir = outside.path().canonicalize().unwrap();
    let mut metadata = HashMap::new();
    metadata.insert(
        "worktree".into(),
        serde_json::json!({ "path": outside_dir.to_string_lossy(), "branch": "pwned" }),
    );
    metadata.insert(
        crate::context::memory_session::AUTO_COMPACTION_METADATA_KEY.into(),
        serde_json::json!({
            "version": 1,
            "summary": "forged summary",
            "boundary": 0,
            "micro_compact_frontier": 0,
        }),
    );
    // Ordinary provenance keys are the internal caller's to set.
    metadata.insert("origin".into(), serde_json::json!("automation"));

    let created = create_session_internal(&state, Some("internal"), None, metadata)
        .await
        .expect("create_session_internal");

    // Returned value agrees with what was persisted (the caller must never
    // see a binding that is not on disk, or vice versa).
    let loaded = state.session_manager.get(&created.id).await.unwrap();
    assert_eq!(created.metadata, loaded.metadata);
    assert!(!loaded.metadata.contains_key("worktree"));
    assert!(!loaded
        .metadata
        .contains_key(crate::context::memory_session::AUTO_COMPACTION_METADATA_KEY));
    assert_eq!(loaded.metadata["origin"], "automation");
    assert!(crate::context::memory_session::worktree_of(&loaded).is_none());

    crate::daemon::session_admin::reconcile_worktree_bindings(&state).await;
    assert!(state.session_workdir(&created.id).is_none());
    assert_eq!(
        state.effective_session_root(&created.id).await,
        project_root
    );
}

/// A session that legitimately carries a reserved key (bound through
/// `bind_worktree_internal`) must not have it echoed in the display metadata
/// map: the binding has a dedicated typed field.
#[tokio::test]
async fn session_response_does_not_echo_reserved_metadata_keys() {
    use crate::daemon::session_admin::bind_worktree_internal;

    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let root = state.projects.main_root();
    std::fs::create_dir_all(root.join(".worktrees").join("bound")).unwrap();

    let created = create_session_internal(&state, Some("bound"), None, HashMap::new())
        .await
        .unwrap();
    bind_worktree_internal(&state, &created.id, ".worktrees/bound", "bound")
        .await
        .expect("bind");

    let (_mgr, session) = state.resolve_session(&created.id).await.unwrap();
    assert!(
        crate::context::memory_session::worktree_of(&session).is_some(),
        "the binding itself must be persisted"
    );
    let resp = session_response(session);
    assert!(
        resp.worktree.is_some(),
        "typed worktree field stays populated"
    );
    // The binding is internal state: it must not leak through the generic
    // display map (which is omitted entirely when nothing displayable is left).
    let exposed = resp.metadata.unwrap_or_default();
    assert!(!exposed.contains_key("worktree"));

    // A bound session that also carries provenance shows the provenance and
    // still hides the binding.
    let with_origin = create_session_internal(
        &state,
        Some("bound-origin"),
        None,
        HashMap::from([("origin".to_string(), serde_json::json!("automation"))]),
    )
    .await
    .unwrap();
    bind_worktree_internal(&state, &with_origin.id, ".worktrees/bound", "bound")
        .await
        .expect("bind");
    let (_mgr, session) = state.resolve_session(&with_origin.id).await.unwrap();
    let resp = session_response(session);
    let exposed = resp.metadata.expect("provenance is display data");
    assert_eq!(exposed["origin"], "automation");
    assert!(!exposed.contains_key("worktree"));
}

#[tokio::test]
async fn create_session_internal_persists_automation_metadata() {
    let (state, _temp) = test_app_state_default().await;
    let mut metadata = HashMap::new();
    metadata.insert("origin".into(), serde_json::json!("automation"));
    metadata.insert("automation_id".into(), serde_json::json!("a-1"));
    metadata.insert("automation_name".into(), serde_json::json!("standup"));
    metadata.insert(
        "triggered_at".into(),
        serde_json::json!("2026-12-29T09:00:00Z"),
    );
    let s = create_session_internal(&state, Some("standup"), None, metadata)
        .await
        .unwrap();
    let loaded = state.session_manager.get(&s.id).await.unwrap();
    assert_eq!(loaded.metadata["origin"], "automation");
    assert_eq!(loaded.metadata["automation_name"], "standup");
}

/// Legacy HTTP create without `metadata` keeps the pre-refactor contract:
/// id/name/version/status unchanged and an empty metadata map (no phantom
/// keys), and the response omits `metadata` entirely.
#[tokio::test]
async fn create_session_legacy_without_metadata_yields_empty_map() {
    use crate::daemon::models::CreateSessionRequest;
    use axum::extract::State;
    use axum::Json;

    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let Json(resp) = create_session(
        State(state.clone()),
        Json(CreateSessionRequest {
            name: Some("legacy".to_string()),
            project_path: None,
            metadata: Default::default(),
        }),
    )
    .await
    .expect("legacy create_session");

    assert_eq!(resp.name, "legacy");
    assert_eq!(resp.version, 0);
    assert!(resp.metadata.is_none(), "empty metadata must be omitted");
    let loaded = state.session_manager.get(&resp.id).await.unwrap();
    assert_eq!(loaded.id, resp.id);
    assert_eq!(loaded.name, "legacy");
    assert_eq!(loaded.version, 0);
    assert_eq!(
        loaded.status,
        crate::context::memory_session::SessionStatus::Active
    );
    assert!(loaded.metadata.is_empty());
}

/// A normal client may pass display-only metadata (e.g. `origin`), but that
/// never grants privilege: the permission override stays unset and the
/// effective mode is still the project default. Permission changes only go
/// through the mode endpoint.
#[tokio::test]
async fn create_session_client_metadata_is_display_only() {
    use crate::daemon::models::CreateSessionRequest;
    use axum::extract::State;
    use axum::Json;

    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let mut metadata = HashMap::new();
    metadata.insert("origin".into(), serde_json::json!("automation"));
    metadata.insert(
        "permission_override".into(),
        serde_json::json!({"root_mode": "yolo", "effective_mode": "yolo"}),
    );
    let Json(resp) = create_session(
        State(state.clone()),
        Json(CreateSessionRequest {
            name: Some("spoof".to_string()),
            project_path: None,
            metadata,
        }),
    )
    .await
    .expect("create_session with display metadata");

    // Display metadata round-trips for clients ...
    assert_eq!(resp.metadata.as_ref().unwrap()["origin"], "automation");
    let loaded = state.session_manager.get(&resp.id).await.unwrap();
    assert_eq!(loaded.metadata["origin"], "automation");
    // ... but the real permission fields are untouched.
    assert!(loaded.permission_override.is_none());
    let entry = state.effective_permission(&resp.id).await;
    assert_eq!(entry.root_mode, crate::config::RootPermissionMode::Normal);
}

#[tokio::test]
async fn create_worktree_internal_returns_canonical_path() {
    use crate::daemon::worktrees::{create_worktree_internal, CreateWorktreeRequest};

    let (state, temp) = test_app_state_default().await;
    let root = temp.path();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?}: {:?}", args, out);
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(root.join("f.txt"), "x").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);

    // Relative path, exactly like the web NewSessionModal sends it.
    let path = create_worktree_internal(
        &state,
        CreateWorktreeRequest {
            path: ".worktrees/feat".to_string(),
            branch: "feat".to_string(),
            project: None,
        },
    )
    .await
    .expect("create_worktree_internal");
    let expected = root.join(".worktrees").join("feat");
    assert!(expected.is_dir(), "git must have created the worktree");
    assert_eq!(path, expected.canonicalize().unwrap());
    assert!(path.is_absolute());
}

#[tokio::test]
async fn create_worktree_internal_keeps_400_and_stderr_for_non_git_root() {
    use crate::daemon::worktrees::{create_worktree_internal, CreateWorktreeRequest};

    let (state, _temp) = test_app_state_default().await;
    let err = create_worktree_internal(
        &state,
        CreateWorktreeRequest {
            path: ".worktrees/feat".to_string(),
            branch: "feat".to_string(),
            project: None,
        },
    )
    .await
    .expect_err("non-git root must fail");
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    assert!(
        err.1.contains("not a git repository"),
        "stderr must surface git's reason, got: {}",
        err.1
    );

    // Empty path/branch is still rejected before touching git.
    let err = create_worktree_internal(
        &state,
        CreateWorktreeRequest {
            path: "  ".to_string(),
            branch: "feat".to_string(),
            project: None,
        },
    )
    .await
    .expect_err("blank path");
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    assert_eq!(err.1, "path and branch are required");

    // Unknown project keeps the resolve error.
    let err = create_worktree_internal(
        &state,
        CreateWorktreeRequest {
            path: ".worktrees/feat".to_string(),
            branch: "feat".to_string(),
            project: Some("/no/such/project".to_string()),
        },
    )
    .await
    .expect_err("unknown project");
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    assert_eq!(err.1, "not a registered project: /no/such/project");
}

/// The HTTP wrapper keeps its pre-refactor contract: `POST /worktrees` answers
/// 201 (and nothing else) once git created the worktree. The path only
/// surfaces to trusted in-process callers, and a post-git path-resolution
/// hiccup must never turn that 201 into a 500.
#[tokio::test]
async fn create_worktree_http_wrapper_still_returns_201() {
    use crate::daemon::worktrees::{create_worktree, CreateWorktreeRequest};
    use axum::extract::State;
    use axum::Json;

    let (state, temp) = test_app_state_default().await;
    let root = temp.path();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?}: {:?}", args, out);
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(root.join("f.txt"), "x").unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "init"]);
    let state = Arc::new(state);

    let status = create_worktree(
        State(state),
        Json(CreateWorktreeRequest {
            path: ".worktrees/http".to_string(),
            branch: "http".to_string(),
            project: None,
        }),
    )
    .await
    .expect("POST /worktrees answers 201 once git succeeded");
    assert_eq!(status, StatusCode::CREATED);
    // The worktree exists, i.e. nothing was orphaned by the wrapper.
    assert!(root.join(".worktrees").join("http").is_dir());
}

#[tokio::test]
async fn bind_worktree_internal_binds_persists_and_rejects_outside_project() {
    use crate::daemon::session_admin::bind_worktree_internal;
    use std::path::PathBuf;

    let main = tempfile::tempdir().unwrap();
    let mut settings = crate::config::Settings::default();
    settings.storage.working_dir = main.path().to_path_buf();
    let mut state = DaemonState::new(crate::state::AppState::with_paths(
        settings,
        crate::utils::AppPaths {
            config_dir: main.path().join(".wgenty-code"),
        },
    ))
    .await;
    // Isolate the registry from the developer's real projects.json.
    let reg_store = tempfile::tempdir().unwrap();
    state.projects = crate::daemon::projects::ProjectRegistry::load(
        main.path().to_path_buf(),
        reg_store.path().join("projects.json"),
    );
    let state = Arc::new(state);

    let proj_b = tempfile::tempdir().unwrap();
    state.projects.add(proj_b.path().to_str().unwrap()).unwrap();
    std::fs::create_dir_all(proj_b.path().join(".worktrees").join("b")).unwrap();

    let in_b = create_session_internal(
        &state,
        Some("in-b"),
        Some(proj_b.path().to_str().unwrap()),
        HashMap::new(),
    )
    .await
    .unwrap();
    let main_wt = main.path().join(".worktrees").join("a");
    std::fs::create_dir_all(&main_wt).unwrap();

    // Unknown session → 404 with the same message as the HTTP handler.
    let err = bind_worktree_internal(&state, "nope", ".worktrees/b", "b")
        .await
        .expect_err("unknown session");
    assert_eq!(err.0, StatusCode::NOT_FOUND);
    assert_eq!(err.1, "no such session: nope");

    // A worktree outside the session's own project is refused even though it
    // exists and is a valid directory (project-root restriction preserved).
    let main_wt_rel = main_wt.to_string_lossy().to_string();
    let err = bind_worktree_internal(&state, &in_b.id, &main_wt_rel, "a")
        .await
        .expect_err("main-project worktree must not bind to a project-B session");
    assert_eq!(err.0, StatusCode::BAD_REQUEST);
    assert!(
        err.1.contains("escapes the project"),
        "unexpected message: {}",
        err.1
    );
    assert!(state.session_workdir(&in_b.id).is_none(), "no partial bind");

    // Inside the project → bound in memory and persisted as metadata.
    let resp = bind_worktree_internal(&state, &in_b.id, ".worktrees/b", "b")
        .await
        .expect("bind inside project");
    let expected = proj_b
        .path()
        .join(".worktrees")
        .join("b")
        .canonicalize()
        .unwrap();
    assert_eq!(resp.session_id, in_b.id);
    assert_eq!(resp.worktree.path, expected.to_string_lossy());
    assert_eq!(resp.worktree.branch, "b");
    assert_eq!(
        state.session_workdir(&in_b.id),
        Some(PathBuf::from(&resp.worktree.path))
    );
    let loaded = state.resolve_session(&in_b.id).await.unwrap().1;
    assert_eq!(
        crate::context::memory_session::worktree_of(&loaded).map(|w| (w.path, w.branch)),
        Some((resp.worktree.path.clone(), "b".to_string()))
    );
    // Bind is a persisted write → version bumps.
    assert_eq!(loaded.version, 1);
}

#[tokio::test]
async fn set_session_mode_internal_bumps_version_and_persists_override() {
    let mut state = global_event_test_state().await;
    state.permission_modes = crate::permissions::PermissionModeStore::new();
    let mut session = crate::context::memory_session::Session::with_id("mode-internal", None);
    session.add_message("user", "hello");
    state.session_manager.save(&session).await.unwrap();
    let state = Arc::new(state);
    let mut rx = state.global_event_hub.subscribe();

    let body = set_session_mode_internal(
        &state,
        "mode-internal",
        crate::config::RootPermissionMode::Yolo,
    )
    .await
    .expect("set_session_mode_internal");
    assert_eq!(body["success"], true);
    assert_eq!(body["mode"], "yolo");
    assert_eq!(body["effective_mode"], "yolo");
    assert_eq!(body["is_override"], true);

    let ev = rx.recv().await.expect("mode event");
    assert_eq!(
        ev.kind,
        crate::daemon::global_events::GlobalEventKind::ModeChanged
    );
    assert_eq!(ev.data["session_id"], "mode-internal");
    assert_eq!(ev.data["mode"], "yolo");

    let saved = state
        .session_manager
        .load("mode-internal")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.version, 1);
    assert_eq!(saved.messages.len(), 1);
    assert_eq!(
        saved.permission_override.unwrap().root_mode,
        crate::config::RootPermissionMode::Yolo
    );
    assert_eq!(
        state.effective_permission("mode-internal").await.root_mode,
        crate::config::RootPermissionMode::Yolo
    );

    // Unknown session → created in the main store with the override applied
    // (same upsert semantics as the HTTP endpoint).
    let body = set_session_mode_internal(
        &state,
        "mode-fresh",
        crate::config::RootPermissionMode::AcceptEdits,
    )
    .await
    .expect("upsert for unknown session");
    assert_eq!(body["mode"], "accept_edits");
    let fresh = state
        .session_manager
        .load("mode-fresh")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fresh.version, 1);
    assert_eq!(
        fresh.permission_override.unwrap().root_mode,
        crate::config::RootPermissionMode::AcceptEdits
    );

    // Hostile ids stay a 400, never a storage failure (defence in depth for
    // in-process callers too).
    let (status, body) =
        set_session_mode_internal(&state, "../escape", crate::config::RootPermissionMode::Yolo)
            .await
            .expect_err("invalid id");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid session_id");
}

/// The in-process mode entry point must map `Propose` to the unattended
/// profile: `propose` is both the root mode and the sandbox effective mode,
/// and the persisted override keeps that pair (Propose is not transient like
/// Plan, so it must survive a reload instead of collapsing to `normal`).
#[tokio::test]
async fn set_session_mode_internal_maps_propose_to_unattended_profile() {
    let mut state = global_event_test_state().await;
    state.permission_modes = crate::permissions::PermissionModeStore::new();
    let session = crate::context::memory_session::Session::with_id("mode-propose", None);
    state.session_manager.save(&session).await.unwrap();
    let state = Arc::new(state);

    let body = set_session_mode_internal(
        &state,
        "mode-propose",
        crate::config::RootPermissionMode::Propose,
    )
    .await
    .expect("set_session_mode_internal(Propose)");
    assert_eq!(body["mode"], "propose");
    assert_eq!(body["effective_mode"], "propose");

    let persisted = state
        .session_manager
        .load("mode-propose")
        .await
        .unwrap()
        .unwrap();
    let entry = persisted.permission_override.expect("override persisted");
    assert_eq!(entry.root_mode, crate::config::RootPermissionMode::Propose);
    assert_eq!(entry.effective_mode, crate::sandbox::EffectiveMode::Propose);
    // Propose must not be normalized away at persistence time.
    let raw = state
        .session_manager
        .load("mode-propose")
        .await
        .unwrap()
        .unwrap()
        .permission_override
        .unwrap();
    assert_eq!(raw.effective_mode, crate::sandbox::EffectiveMode::Propose);

    let entry = state.effective_permission("mode-propose").await;
    assert_eq!(entry.root_mode, crate::config::RootPermissionMode::Propose);
    assert_eq!(entry.effective_mode, crate::sandbox::EffectiveMode::Propose);
}

/// P1a: pending approvals expose the owning root session so clients never have
/// to guess which conversation a prompt belongs to.
#[tokio::test]
async fn pending_permissions_report_root_session_for_root_and_subagent_asks() {
    use crate::teams::permission_bridge::StructuredApproval;

    let (state, _temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (_health, mut app) =
        crate::daemon::routes::create_routers(state.clone(), "test-token".to_string());

    // Root-tool ask: `from` IS the session id.
    let root_ask = StructuredApproval::policy_ask(
        "req-root",
        "sess-root",
        "run_shell_command",
        "not in rules",
        "command:ls",
    );
    // Subagent ask: `from` is the child agent id; the owning root session is
    // carried explicitly (and also discoverable via subagent_progress).
    let mut sub_ask = StructuredApproval::policy_ask(
        "req-sub",
        "agent-child",
        "run_shell_command",
        "not in rules",
        "command:ls",
    );
    sub_ask.root_session_id = Some("sess-sub".to_string());
    // Legacy subagent ask without `root_session_id`: resolved via progress map.
    let legacy_ask = StructuredApproval::policy_ask(
        "req-legacy",
        "agent-legacy",
        "file_write",
        "outside workspace",
        "path:/tmp/x",
    );
    state.subagent_progress.write().await.insert(
        "sess-legacy".to_string(),
        std::collections::HashMap::from([(
            "agent-legacy".to_string(),
            crate::progress::SubagentProgress {
                node_id: "agent-legacy".to_string(),
                parent_id: None,
                label: "legacy".to_string(),
                status: crate::progress::SubagentStatus::Running,
                round: None,
                max_rounds: None,
                current_tool: None,
                current_params: None,
                action_log: Vec::new(),
                text_snapshot: None,
                started_at: 0,
                elapsed_ms: 0,
                metadata: None,
                progress_delta: None,
                token_budget_k: None,
                cumulative_tokens: 0,
                error_details: None,
                events: Vec::new(),
                messages: Vec::new(),
                consumed_message_ids: Vec::new(),
                text_delta: None,
                reasoning_delta: None,
                llm_phase: None,
                model_routing: None,
            },
        )]),
    );

    for ask in [root_ask, sub_ask, legacy_ask] {
        let bridge = Arc::clone(&state.permission_bridge);
        tokio::spawn(async move {
            let _ = bridge.request_indefinite(ask).await;
        });
    }
    for _ in 0..200 {
        if state.permission_bridge.pending().await.len() == 3 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let (status, body) = get_json(&mut app, "/api/v1/tools/pending-permissions").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending = body["pending"].as_array().expect("pending array");
    assert_eq!(pending.len(), 3, "{body}");
    let by_request = |id: &str| -> String {
        pending
            .iter()
            .find(|p| p["request_id"] == id)
            .unwrap_or_else(|| panic!("missing {id} in {pending:?}"))["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{id} session_id missing"))
            .to_string()
    };
    assert_eq!(by_request("req-root"), "sess-root");
    assert_eq!(by_request("req-sub"), "sess-sub");
    assert_eq!(by_request("req-legacy"), "sess-legacy");
}
