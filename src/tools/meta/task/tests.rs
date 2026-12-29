use super::heuristic::is_complex_task;
use super::*;
use crate::config::agent::SubagentLimits;
use crate::org_graph::{NodeContract, NodeRegistry, NodeType};

// ── provider-affine dispatch ────────────────────────────────────────

fn affine_provider(
    base_url: &str,
    models: Vec<(&str, Option<crate::config::models::ModelTier>)>,
) -> crate::config::models::ProviderGroup {
    crate::config::models::ProviderGroup {
        display_name: None,
        base_url: base_url.to_string(),
        api_key: Some("test-key".to_string()),
        protocol: Some("openai".to_string()),
        models: models
            .into_iter()
            .map(|(name, tier)| crate::config::models::ProviderModel {
                name: name.to_string(),
                profile_key: None,
                tier,
                api_key: Some("test-key".to_string()),
                base_url: None,
                context_window: None,
                temperature: None,
            })
            .collect(),
    }
}

async fn affine_mock_server(
    request_tx: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
) -> (String, tokio::task::JoinHandle<()>) {
    async fn mock_chat(
        axum::extract::State(tx): axum::extract::State<
            tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
        >,
        axum::Json(request): axum::Json<serde_json::Value>,
    ) -> (
        [(axum::http::header::HeaderName, &'static str); 1],
        &'static str,
    ) {
        let _ = tx.send(request);
        (
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            "data: {\"id\":\"mock\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"done\"},\"finish_reason\":null}]}\n\n\
             data: {\"id\":\"mock\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind model mock");
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new()
                .route("/v1/chat/completions", axum::routing::post(mock_chat))
                .with_state(request_tx),
        )
        .await
        .unwrap();
    });
    (format!("http://{address}/v1"), server)
}

#[tokio::test]
async fn routed_light_prefers_session_provider() {
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (base_url, server) = affine_mock_server(request_tx).await;
    let mut settings = Settings::default();
    for (provider, models) in [
        (
            "a",
            vec![("a-light", Some(crate::config::models::ModelTier::Light))],
        ),
        (
            "z",
            vec![
                ("z-main", None),
                ("z-light", Some(crate::config::models::ModelTier::Light)),
            ],
        ),
    ] {
        settings
            .models
            .providers
            .insert(provider.to_string(), affine_provider(&base_url, models));
    }
    settings.models.active_model = Some(crate::config::models::ActiveModelRef {
        provider: "z".to_string(),
        model: "z-main".to_string(),
    });
    settings.models.main.name = "z-main".to_string();
    settings.models.main.base_url = Some(base_url.clone());
    settings.models.routing.llm_fallback = false;
    let (tool, _registry, root, ctx) = root_task_fixture(4, 3, "affine-light").await;
    *tool.settings_handle.write().unwrap() = settings;
    let output = tool
        .execute_with_context(
            &ctx,
            serde_json::json!({
                "description": "affine routing",
                "prompt": "read src/lib.rs and summarize",
                "model_tier": "light"
            }),
        )
        .await
        .unwrap();
    let child_id = output.metadata["child_id"].as_str().unwrap().to_string();
    let request = tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request["model"], "z-light");
    let progress = tool.progress_store.read().await;
    let routing = progress[root.session_id.as_str()][&child_id]
        .model_routing
        .as_ref()
        .expect("routing info");
    assert_eq!(routing.provider, "z");
    assert_eq!(routing.model, "z-light");
    assert_eq!(routing.route_source, crate::progress::RouteSource::Explicit);
    assert_eq!(routing.tier, Some(crate::config::models::ModelTier::Light));
    assert!(!routing.cross_provider);
    drop(progress);
    let results = tool
        .coordinator
        .join_children(&root, crate::agent::JoinPolicy::AllRequired)
        .await
        .unwrap();
    assert_eq!(results[0].model_routing.as_ref().unwrap().model, "z-light");
    let _ = tool
        .coordinator
        .cancel_subtree(&root, AgentId::new(child_id))
        .await;
    root.cancellation.cancel();
    server.abort();
}

#[tokio::test]
async fn heavy_falls_back_cross_provider_when_session_lacks_tier() {
    use crate::config::models::{ActiveModelRef, ModelTier};
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (base_url, server) = affine_mock_server(request_tx).await;
    let mut settings = Settings::default();
    settings.models.providers.insert(
        "z".to_string(),
        affine_provider(&base_url, vec![("z-light", Some(ModelTier::Light))]),
    );
    settings.models.providers.insert(
        "k".to_string(),
        affine_provider(&base_url, vec![("k-heavy", Some(ModelTier::Heavy))]),
    );
    settings.models.active_model = Some(ActiveModelRef {
        provider: "z".to_string(),
        model: "z-light".to_string(),
    });
    settings.models.routing.llm_fallback = false;
    let (tool, _registry, root, ctx) = root_task_fixture(4, 3, "affine-heavy").await;
    *tool.settings_handle.write().unwrap() = settings;
    let output = tool
        .execute_with_context(
            &ctx,
            serde_json::json!({
                "description": "affine routing",
                "prompt": "solve the architecture",
                "model_tier": "heavy"
            }),
        )
        .await
        .unwrap();
    let child_id = output.metadata["child_id"].as_str().unwrap().to_string();
    let request = tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request["model"], "k-heavy");
    let routing = tool.progress_store.read().await[root.session_id.as_str()][&child_id]
        .model_routing
        .clone()
        .expect("routing info");
    assert_eq!(routing.provider, "k");
    assert!(routing.cross_provider);
    assert_eq!(routing.tier, Some(ModelTier::Heavy));
    let _ = tool
        .coordinator
        .cancel_subtree(&root, AgentId::new(child_id))
        .await;
    root.cancellation.cancel();
    server.abort();
}

#[tokio::test]
async fn session_override_lacking_tier_uses_session_model() {
    use crate::config::models::{ActiveModelRef, ModelTier};
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (base_url, server) = affine_mock_server(request_tx).await;
    let mut global = Settings::default();
    global.models.providers.insert(
        "z".to_string(),
        affine_provider(
            &base_url,
            vec![("z-main", None), ("z-light", Some(ModelTier::Light))],
        ),
    );
    global.models.providers.insert(
        "k".to_string(),
        affine_provider(&base_url, vec![("k-heavy", Some(ModelTier::Heavy))]),
    );
    let mut session = global.clone();
    session.models.active_model = Some(ActiveModelRef {
        provider: "z".to_string(),
        model: "z-main".to_string(),
    });
    session.models.main = session.models.resolve_endpoint("z", "z-main").unwrap();
    session
        .models
        .providers
        .retain(|provider, _| provider == "z");
    let (tool, _registry, root, ctx) = root_task_fixture(4, 3, "affine-override").await;
    *tool.settings_handle.write().unwrap() = global;
    let tool = tool.with_session_settings_resolver(Arc::new(move |_| Ok(session.clone())));
    let output = tool
        .execute_with_context(
            &ctx,
            serde_json::json!({
                "description": "affine routing",
                "prompt": "solve the architecture",
                "model_tier": "heavy"
            }),
        )
        .await
        .unwrap();
    let child_id = output.metadata["child_id"].as_str().unwrap().to_string();
    let request = tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request["model"], "z-main");
    let routing = tool.progress_store.read().await[root.session_id.as_str()][&child_id]
        .model_routing
        .clone()
        .expect("routing info");
    assert_eq!(routing.provider, "z");
    assert_eq!(routing.tier, None);
    assert_eq!(routing.route_source, crate::progress::RouteSource::Fallback);
    assert_eq!(
        routing.fallback_reason,
        Some(crate::progress::FallbackReason::TierUnavailable(
            ModelTier::Heavy
        ))
    );
    assert!(!routing.cross_provider);
    let _ = tool
        .coordinator
        .cancel_subtree(&root, AgentId::new(child_id))
        .await;
    root.cancellation.cancel();
    server.abort();
}

#[tokio::test]
async fn no_active_model_matches_legacy_selection() {
    use crate::config::models::ModelTier;
    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (base_url, server) = affine_mock_server(request_tx).await;
    let mut settings = Settings::default();
    settings.models.providers.insert(
        "b".to_string(),
        affine_provider(&base_url, vec![("b-light", Some(ModelTier::Light))]),
    );
    settings.models.providers.insert(
        "a".to_string(),
        affine_provider(&base_url, vec![("a-light", Some(ModelTier::Light))]),
    );
    let (tool, _registry, root, ctx) = root_task_fixture(4, 3, "affine-legacy").await;
    *tool.settings_handle.write().unwrap() = settings;
    let output = tool
        .execute_with_context(
            &ctx,
            serde_json::json!({
                "description": "affine routing",
                "prompt": "read src/lib.rs and summarize",
                "model_tier": "light"
            }),
        )
        .await
        .unwrap();
    let child_id = output.metadata["child_id"].as_str().unwrap().to_string();
    let request = tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request["model"], "a-light");
    let routing = tool.progress_store.read().await[root.session_id.as_str()][&child_id]
        .model_routing
        .clone()
        .expect("routing info");
    assert_eq!(routing.provider, "a");
    assert!(!routing.cross_provider);
    let _ = tool
        .coordinator
        .cancel_subtree(&root, AgentId::new(child_id))
        .await;
    root.cancellation.cancel();
    server.abort();
}

#[test]
fn subagent_workdir_falls_back_to_invocation_workdir() {
    let fallback = std::path::Path::new("/projects/alpha");
    assert_eq!(
        subagent_workdir(None, Some(fallback)),
        Some(std::path::PathBuf::from("/projects/alpha")),
        "without worktree isolation the subagent workdir must inherit the parent invocation workdir"
    );
    assert_eq!(
        subagent_workdir(None, None),
        None,
        "no worktree and no fallback stays None"
    );
}

/// The `task` tool must explicitly forbid polling for subagent results.
///
/// Real sessions showed the parent agent dispatching `task` and then burning
/// turns on `background`/`start_shell_session` + `sleep` loops to poll the
/// result files. Completion is already delivered as a new turn, so the tool
/// description has to say so in plain words.
#[test]
fn task_description_forbids_polling_for_results() {
    let desc = task_tool_with_coordinator(4, 3).description().to_string();
    let normalized = desc.to_lowercase();

    assert!(
        normalized.contains("do not poll"),
        "task description must forbid polling; got: '{}'",
        desc
    );
    assert!(
        normalized.contains("sleep-wait") || normalized.contains("sleep wait"),
        "task description must forbid sleep-waiting; got: '{}'",
        desc
    );
    assert!(
        normalized.contains("result file"),
        "task description must forbid reading task result files; got: '{}'",
        desc
    );
    assert!(
        normalized.contains("new turn"),
        "task description must state results arrive as a new turn; got: '{}'",
        desc
    );
}

#[test]
fn background_description_forbids_use_as_subagent_poller() {
    let desc =
        crate::tools::execution::background::BackgroundTool::new(Arc::new(Default::default()))
            .description()
            .to_lowercase();

    assert!(
        desc.contains("do not use this tool to poll"),
        "background description must forbid polling subagent results"
    );
    assert!(
        desc.contains("automatically"),
        "background description must say results are delivered automatically"
    );
}

#[test]
fn tasktool_resolver_overrides_global_settings() {
    let mut global = Settings::default();
    global.models.main.name = "global-model".to_string();
    let mut session = Settings::default();
    session.models.main.name = "glm-5.3-flash".to_string();
    let tool = task_tool_with_coordinator(4, 3)
        .with_session_settings_resolver(Arc::new(move |_| Ok(session.clone())));

    *tool.settings_handle.write().unwrap() = global;
    assert_eq!(
        tool.settings_for_session("session-a")
            .unwrap()
            .models
            .main
            .name,
        "glm-5.3-flash"
    );
}

#[test]
fn tasktool_without_resolver_falls_back_to_global() {
    let mut global = Settings::default();
    global.models.main.name = "global-model".to_string();
    let tool = task_tool_with_coordinator(4, 3);
    *tool.settings_handle.write().unwrap() = global;

    assert_eq!(
        tool.settings_for_session("session-a")
            .unwrap()
            .models
            .main
            .name,
        "global-model"
    );
}

#[test]
fn tasktool_permission_resolver_overrides_project_store() {
    // Session A overrides Yolo while the project store says AcceptEdits: the
    // subagent permission snapshot must follow the session chain, not the
    // project-level entry (spec: A executes yolo, B executes accept_edits).
    let project_root = std::path::PathBuf::from("/projects/alpha");
    let store = crate::permissions::PermissionModeStore::new();
    store.set(
        project_root.clone(),
        crate::config::RootPermissionMode::AcceptEdits,
        crate::sandbox::EffectiveMode::AcceptEdits,
    );
    let tool = task_tool_with_coordinator(4, 3)
        .with_permission_modes(store)
        .with_session_permission_resolver(Arc::new(|session_id: &str| {
            if session_id == "session-a" {
                crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::Yolo,
                    effective_mode: crate::sandbox::EffectiveMode::Yolo,
                }
            } else {
                crate::permissions::PermissionModeEntry {
                    root_mode: crate::config::RootPermissionMode::AcceptEdits,
                    effective_mode: crate::sandbox::EffectiveMode::AcceptEdits,
                }
            }
        }));

    let ctx_a = tool.build_permission_context(
        "agent-a",
        "session-a",
        &Settings::default(),
        Some(project_root.as_path()),
    );
    assert_eq!(
        ctx_a.root_mode,
        crate::config::RootPermissionMode::Yolo,
        "session-a's override must win over the project store entry"
    );
    assert_eq!(ctx_a.effective_mode, crate::sandbox::EffectiveMode::Yolo);
    assert_eq!(ctx_a.root_session_id, "session-a");
    assert_eq!(ctx_a.session_root, project_root);

    let ctx_b = tool.build_permission_context(
        "agent-b",
        "session-b",
        &Settings::default(),
        Some(project_root.as_path()),
    );
    assert_eq!(
        ctx_b.root_mode,
        crate::config::RootPermissionMode::AcceptEdits
    );
    assert_eq!(
        ctx_b.effective_mode,
        crate::sandbox::EffectiveMode::AcceptEdits
    );
    assert_eq!(ctx_b.root_session_id, "session-b");
}

#[test]
fn tasktool_permission_without_resolver_falls_back_to_project_store() {
    let project_root = std::path::PathBuf::from("/projects/alpha");
    let store = crate::permissions::PermissionModeStore::new();
    store.set(
        project_root.clone(),
        crate::config::RootPermissionMode::AcceptEdits,
        crate::sandbox::EffectiveMode::AcceptEdits,
    );
    let tool = task_tool_with_coordinator(4, 3).with_permission_modes(store);

    let ctx = tool.build_permission_context(
        "agent-a",
        "session-a",
        &Settings::default(),
        Some(project_root.as_path()),
    );
    assert_eq!(
        ctx.root_mode,
        crate::config::RootPermissionMode::AcceptEdits,
        "without a resolver the per-project store entry must keep working"
    );

    let no_workdir =
        tool.build_permission_context("agent-a", "session-a", &Settings::default(), None);
    assert_eq!(
        no_workdir.root_mode,
        crate::config::RootPermissionMode::Normal,
        "no resolver + no workdir defaults to Normal"
    );
}

/// Build the builtin registry contract for `node_type` under the given
/// `explore_readonly` setting, mirroring the production contract-build path.
/// The coordinator and task.rs read the same registry, so no-regression tests
/// must exercise it rather than hand-built contracts.
fn builtin_contract(node_type: NodeType, explore_readonly: bool) -> NodeContract {
    let limits = SubagentLimits {
        explore_readonly,
        ..Default::default()
    };
    let registry = NodeRegistry::builtin(&limits);
    registry
        .get(&node_type)
        .cloned()
        .unwrap_or_else(|| panic!("no builtin contract for {:?}", node_type))
}

#[test]
fn explore_readonly_filters_mutating_fs_tools() {
    // explore node, readonly=true: strips mutating FS + spawn tools.
    let contract = builtin_contract(NodeType::Explore, true);
    let all = vec![
        "file_read".into(),
        "file_write".into(),
        "file_edit".into(),
        "apply_patch".into(),
        "grep".into(),
        "start_shell_session".into(),
        "task".into(),
        "delegate".into(),
    ];
    let filtered = filter_allowed_tools(all, &contract);
    assert!(filtered.contains(&"file_read".to_string()));
    assert!(filtered.contains(&"grep".to_string()));
    assert!(filtered.contains(&"start_shell_session".to_string()));
    assert!(!filtered.contains(&"file_write".to_string()));
    assert!(!filtered.contains(&"file_edit".to_string()));
    assert!(!filtered.contains(&"apply_patch".to_string()));
    assert!(!filtered.contains(&"task".to_string()));
    assert!(!filtered.contains(&"delegate".to_string()));
}

#[test]
fn explore_readonly_false_keeps_mutating_tools() {
    // explore node, readonly=false: mutating FS allowed (can_mutate_fs=true);
    // spawn tools still stripped (explore is a leaf).
    let contract = builtin_contract(NodeType::Explore, false);
    let all = vec!["file_write".into(), "task".into()];
    let filtered = filter_allowed_tools(all, &contract);
    assert!(filtered.contains(&"file_write".to_string()));
    assert!(!filtered.contains(&"task".to_string()));
}

#[test]
fn general_purpose_keeps_spawn_tools() {
    // GP may spawn. Depth is no longer a filter concern: the coordinator's hard
    // gate + interception-point 1 fallback (DepthLimitReached → parent
    // self-execute) own depth-limit behavior, so soft-stripping `task` at the
    // limit would make that fallback path unreachable.
    let contract = builtin_contract(NodeType::GeneralPurpose, true);
    let all = vec![
        "file_read".into(),
        "task".into(),
        "delegate".into(),
        "grep".into(),
    ];
    let filtered = filter_allowed_tools(all, &contract);
    assert!(filtered.contains(&"task".to_string()));
    assert!(filtered.contains(&"delegate".to_string()));
    assert!(filtered.contains(&"file_read".to_string()));
    assert!(filtered.contains(&"grep".to_string()));
}

#[test]
fn explore_and_plan_never_keep_spawn_tools() {
    // Leaf nodes (explore/plan) never keep spawn tools regardless of readonly.
    let all = vec!["task".into(), "delegate".into(), "file_read".into()];
    for nt in [NodeType::Explore, NodeType::Plan] {
        for explore_readonly in [true, false] {
            let contract = builtin_contract(nt.clone(), explore_readonly);
            let filtered = filter_allowed_tools(all.clone(), &contract);
            assert!(
                !filtered.contains(&"task".to_string()),
                "{:?} must not keep task (readonly={})",
                nt,
                explore_readonly
            );
            assert!(
                !filtered.contains(&"delegate".to_string()),
                "{:?} must not keep delegate (readonly={})",
                nt,
                explore_readonly
            );
            assert!(filtered.contains(&"file_read".to_string()));
        }
    }
}

// ── parse_node_type: trusted dispatch-layer string→NodeType mapping ────

#[test]
fn parse_node_type_maps_all_known_strings() {
    assert_eq!(parse_node_type("explore"), NodeType::Explore);
    assert_eq!(parse_node_type("plan"), NodeType::Plan);
    assert_eq!(parse_node_type("general-purpose"), NodeType::GeneralPurpose);
    assert_eq!(parse_node_type("general"), NodeType::GeneralPurpose);
    assert_eq!(parse_node_type("verify"), NodeType::Verification);
    assert_eq!(parse_node_type("verification"), NodeType::Verification);
    assert_eq!(parse_node_type("root-cause"), NodeType::RootCause);
    assert_eq!(parse_node_type("root_cause"), NodeType::RootCause);
    assert_eq!(parse_node_type("guide"), NodeType::WgentyCodeGuide);
    assert_eq!(
        parse_node_type("wgenty-code-guide"),
        NodeType::WgentyCodeGuide
    );
}

#[test]
fn parse_node_type_unknown_falls_back_to_general_purpose() {
    // Unknown strings must not panic or inject arbitrary node types; they fall
    // back to GeneralPurpose, matching the pre-change `unwrap_or` default.
    assert_eq!(parse_node_type(""), NodeType::GeneralPurpose);
    assert_eq!(parse_node_type("researcher"), NodeType::GeneralPurpose);
    assert_eq!(parse_node_type("EXPLORE"), NodeType::GeneralPurpose); // case-sensitive
}

// ── filter_allowed_tools: three-dimension enforcement (unit isolation) ──

#[test]
fn filter_capability_whitelist_when_non_empty() {
    // When allowed_tools is non-empty, ONLY whitelisted tools pass (the
    // permission dimensions still apply on top). Builtin contracts leave this
    // empty (wildcard); a custom contract can lock a node to a narrow toolset.
    let contract = NodeContract {
        node_type: NodeType::GeneralPurpose,
        name: "test-narrow".to_string(),
        description: String::new(),
        when_to_use: String::new(),
        system_prompt: String::new(),
        model: String::new(),
        capabilities: crate::org_graph::Capability {
            allowed_tools: vec!["file_read".into(), "grep".into()],
        },
        permissions: crate::org_graph::PermissionBoundary {
            can_spawn: true,
            can_mutate_fs: true,
            can_exec: true,
        },
        budget: Default::default(),
        input_type: Default::default(),
        output_type: Default::default(),
    };
    let all = vec![
        "file_read".into(),
        "grep".into(),
        "file_write".into(),
        "task".into(),
        "start_shell_session".into(),
    ];
    let filtered = filter_allowed_tools(all, &contract);
    assert_eq!(filtered, vec!["file_read".to_string(), "grep".to_string()]);
}

#[test]
fn filter_can_spawn_false_strips_task_and_delegate() {
    let mut contract = builtin_contract(NodeType::GeneralPurpose, true);
    contract.permissions.can_spawn = false;
    let all = vec!["task".into(), "delegate".into(), "file_read".into()];
    let filtered = filter_allowed_tools(all, &contract);
    assert!(!filtered.contains(&"task".to_string()));
    assert!(!filtered.contains(&"delegate".to_string()));
    assert!(filtered.contains(&"file_read".to_string()));
}

#[test]
fn filter_can_mutate_fs_false_strips_mutating_fs_tools() {
    let mut contract = builtin_contract(NodeType::GeneralPurpose, true);
    contract.permissions.can_mutate_fs = false;
    let all = vec![
        "file_write".into(),
        "file_edit".into(),
        "apply_patch".into(),
        "file_read".into(),
    ];
    let filtered = filter_allowed_tools(all, &contract);
    assert!(!filtered.contains(&"file_write".to_string()));
    assert!(!filtered.contains(&"file_edit".to_string()));
    assert!(!filtered.contains(&"apply_patch".to_string()));
    assert!(filtered.contains(&"file_read".to_string()));
}

#[test]
fn test_simple_prompt_not_complex() {
    assert!(!is_complex_task(
        "create a file called config.json with default settings",
        false
    ));
    assert!(!is_complex_task(
        "read the file src/main.rs and tell me what it does",
        false
    ));
    assert!(!is_complex_task(
        "search for the authenticate function",
        false
    ));
}

#[test]
fn test_numbered_steps_is_complex() {
    let prompt = "1. Refactor the auth module\n2. Update all callers\n3. Add unit tests";
    assert!(is_complex_task(prompt, false));
}

#[test]
fn test_dependency_chain_is_complex() {
    let prompt = "step by step: first, analyze the codebase, then you should identify \
                      the issues, finally, write a fix that depends on the analysis results";
    assert!(is_complex_task(prompt, false));
}

#[test]
fn test_long_but_simple_not_automatically_complex() {
    let long_simple = "Please write a comprehensive explanation of how memory management \
            works in modern operating systems. Cover the basic concepts including virtual \
            memory, paging, segmentation, and how the kernel allocates and frees memory \
            for user processes. Explain the tradeoffs between different allocation \
            strategies such as best fit and first fit. Discuss how garbage collection \
            works in managed languages compared to manual memory management. Include \
            information about how modern CPUs support memory management through hardware \
            features like TLBs and page tables. Describe the role of the MMU in protecting \
            process memory spaces from each other. Provide examples of how these concepts \
            apply in practice when developing applications. Make sure to explain everything \
            clearly for someone who is new to the topic but has basic programming knowledge. \
            The explanation should be thorough but accessible and should help the reader \
            build a solid mental model of how memory management functions at both the \
            hardware and operating system levels.";
    assert!(
        long_simple.len() > 1000,
        "test precondition: text must be >1000 chars"
    );
    assert!(!is_complex_task(long_simple, false));
}

#[test]
fn test_small_model_never_complex() {
    let prompt = "1. Refactor auth\n2. Update callers\n3. Add tests\n4. Update docs\n5. Deploy";
    assert!(!is_complex_task(prompt, true));
}

// ── token_budget extraction tests ───────────────────────────────────

#[test]
fn test_token_budget_schema_description_is_accurate() {
    let schema = TaskTool::new(
        std::sync::Arc::new(std::sync::RwLock::new(Settings::default())),
        std::sync::Weak::new(),
        std::sync::Arc::new(crate::agent::AgentCoordinator::new(5, 3)),
        std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        None, // transcript_store
    )
    .input_schema();
    let desc = schema["properties"]["token_budget"]["description"]
        .as_str()
        .unwrap();
    // Must NOT claim "0 = unlimited" since 0 → fallback to settings default.
    assert!(
        desc.contains("configured default"),
        "Description should say '0 = use the configured default', got: '{}'",
        desc
    );
    // Must mention how to get true unlimited.
    assert!(
        desc.contains("omit") || desc.contains("Omit"),
        "Description should mention 'Omit the parameter for unlimited', got: '{}'",
        desc
    );
}

#[test]
fn test_token_budget_zero_is_unlimited() {
    // token_budget=0 must produce None (unlimited), not Some(0) which
    // immediately triggers budget exceeded in the subagent loop.
    let default_k = 0u64;
    let input = serde_json::json!({"token_budget": 0});
    let result: Option<u64> = input
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .filter(|&v| v != 0)
        .or(if default_k > 0 { Some(default_k) } else { None });
    assert_eq!(
        result, None,
        "token_budget=0 should produce None (unlimited)"
    );
}

#[test]
fn test_token_budget_positive_is_preserved() {
    let default_k = 0u64;
    let input = serde_json::json!({"token_budget": 10});
    let result: Option<u64> = input
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .filter(|&v| v != 0)
        .or(if default_k > 0 { Some(default_k) } else { None });
    assert_eq!(result, Some(10), "token_budget=10 should produce Some(10)");
}

#[test]
fn test_token_budget_missing_defaults_to_none() {
    let default_k = 0u64;
    let input = serde_json::json!({"prompt": "hello"});
    let result: Option<u64> = input
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .filter(|&v| v != 0)
        .or(if default_k > 0 { Some(default_k) } else { None });
    assert_eq!(
        result, None,
        "missing token_budget with no default should produce None"
    );
}

#[test]
fn test_token_budget_uses_settings_default_when_missing() {
    let default_k = 20u64;
    let input = serde_json::json!({"prompt": "hello"});
    let result: Option<u64> = input
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .filter(|&v| v != 0)
        .or(if default_k > 0 { Some(default_k) } else { None });
    assert_eq!(
        result,
        Some(20),
        "missing token_budget with default=20 should produce Some(20)"
    );
}

#[test]
fn test_token_budget_zero_with_nonzero_default_falls_back_to_default() {
    // When token_budget=0 is explicit but settings has a non-zero default,
    // the 0→None mapping makes or_else pick up the default.
    let default_k = 20u64;
    let input = serde_json::json!({"token_budget": 0});
    let result: Option<u64> = input
        .get("token_budget")
        .and_then(|v| v.as_u64())
        .filter(|&v| v != 0)
        .or(if default_k > 0 { Some(default_k) } else { None });
    assert_eq!(
        result,
        Some(20),
        "explicit token_budget=0 with non-zero default should use the default"
    );
}

// ── Coordinator-owned children: forge-field and depth tests ─────────────

use crate::agent::AgentCoordinator;
use crate::tools::context::{AgentId, SessionId, ToolContext, ToolInvocationId};

/// Build a TaskTool wired to a coordinator with the given limits and a fresh
/// tool registry (so `tool_registry.upgrade()` succeeds in execute_with_context).
fn task_tool_with_coordinator(max_concurrent: usize, max_depth: usize) -> TaskTool {
    let registry = std::sync::Arc::new(crate::tools::ToolRegistry::new());
    TaskTool::new(
        std::sync::Arc::new(std::sync::RwLock::new(Settings::default())),
        std::sync::Arc::downgrade(&registry),
        std::sync::Arc::new(AgentCoordinator::new(max_concurrent, max_depth)),
        std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        None,
    )
}

/// Build a TaskTool whose coordinator has already registered a trusted root
/// scope, plus the root context and a trusted `ToolContext` referencing it.
/// `origin_turn_id` is propagated so root-direct children group under one turn.
async fn root_task_fixture(
    max_concurrent: usize,
    max_depth: usize,
    origin_turn_id: &'static str,
) -> (
    TaskTool,
    std::sync::Arc<crate::tools::ToolRegistry>,
    crate::agent::AgentExecutionContext,
    ToolContext<'static>,
) {
    let registry = std::sync::Arc::new(crate::tools::ToolRegistry::new());
    let coordinator = std::sync::Arc::new(AgentCoordinator::new(max_concurrent, max_depth));
    let root = coordinator.ensure_root(SessionId::new("s")).await.unwrap();
    let tool = TaskTool::new(
        std::sync::Arc::new(std::sync::RwLock::new(Settings::default())),
        std::sync::Arc::downgrade(&registry),
        coordinator,
        std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        None,
    );
    // Leak the root so the returned ToolContext can borrow it for `'static`.
    let root_ref: &'static crate::agent::AgentExecutionContext = Box::leak(Box::new(root.clone()));
    let ctx = ToolContext {
        agent: root_ref,
        invocation_id: ToolInvocationId::new("inv"),
        origin_turn_id: Some(origin_turn_id),
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::default(),
        checkpoint: None,
    };
    (tool, registry, root, ctx)
}

/// Standard task invocation input used by the acknowledgement tests.
fn task_input() -> serde_json::Value {
    serde_json::json!({
        "description": "inspect module",
        "prompt": "read src/lib.rs and summarize",
    })
}

#[test]
fn task_schema_has_no_background_switch() {
    let schema = task_tool_with_coordinator(4, 3).input_schema();
    assert!(
        schema["properties"].get("background").is_none(),
        "background mode switch must be removed from the task schema"
    );
}

#[tokio::test]
async fn task_spawn_uses_effective_round_limit_in_loop_and_progress() {
    let (tool, _registry, root, ctx) = root_task_fixture(4, 3, "turn-round-limit").await;
    *tool.settings_handle.write().unwrap() = {
        let mut settings = Settings::default();
        settings.agent.max_rounds = Some(17);
        settings
    };

    let output = tool
        .execute_with_context(&ctx, task_input())
        .await
        .expect("task must spawn");
    let child_id = output.metadata["child_id"].as_str().unwrap().to_string();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let observed_max_rounds = loop {
        let progress = tool.progress_store.read().await;
        if let Some(progress) = progress
            .get(root.session_id.as_str())
            .and_then(|children| children.get(&child_id))
        {
            if progress.round.is_some() {
                break progress.max_rounds;
            }
        }
        drop(progress);
        assert!(
            std::time::Instant::now() < deadline,
            "child made no progress"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };

    assert_eq!(observed_max_rounds, Some(17));
    root.cancellation.cancel();
    let _ = tool
        .coordinator
        .cancel_subtree(&root, AgentId::new(child_id))
        .await;
}

#[tokio::test]
async fn task_returns_running_acknowledgement_and_registers_child() {
    // The unified `task` path always spawns the child and returns a
    // structured acknowledgement immediately; it never blocks on the child
    // result. The coordinator-issued child id is the progress-store key and
    // appears in the local view, proving the child was reserved and the
    // spawned future is owned by the coordinator (not joined inline).
    let (tool, _registry, root, ctx) = root_task_fixture(4, 3, "turn-1").await;
    let output = tool
        .execute_with_context(&ctx, task_input())
        .await
        .expect("task must return a running acknowledgement");

    // Acknowledgement metadata.
    assert_eq!(output.metadata["status"], serde_json::json!("running"));
    let child_id = output.metadata["child_id"]
        .as_str()
        .expect("ack must carry child_id")
        .to_string();
    assert!(
        output.metadata["task_group_id"].as_str().is_some(),
        "ack must carry task_group_id"
    );
    // Content JSON mirrors the metadata.
    let parsed: serde_json::Value = serde_json::from_str(&output.content).unwrap_or_default();
    assert_eq!(parsed["status"], serde_json::json!("running"));
    assert_eq!(parsed["child_id"], serde_json::json!(child_id));

    // The child must be registered under the trusted root: its id appears in
    // the root's local view (self + direct children).
    let view = tool
        .coordinator
        .list_local(&root)
        .await
        .expect("root local view");
    let child_ids: Vec<&str> = view.children.iter().map(|c| c.agent_id.as_str()).collect();
    assert!(
        child_ids.contains(&child_id.as_str()),
        "spawned child {child_id} must appear in root local view {child_ids:?}"
    );

    // Cancel the root scope so the spawned child loop (wrapped in
    // `context.cancellation.cancelled()`) observes cancellation and exits
    // promptly. Without this the child's real ApiClient call outlives the
    // test runtime and can stall later test runs.
    root.cancellation.cancel();
    // Cancel the registered child subtree: this awaits the spawned handle
    // (bounded by the coordinator shutdown timeout) and releases its permit,
    // so no live task remains when the test returns.
    let _ = tool
        .coordinator
        .cancel_subtree(&root, AgentId::new(child_id.clone()))
        .await;
    tokio::task::yield_now().await;
}

#[tokio::test]
async fn forged_identity_fields_cannot_bypass_depth_limit() {
    // max_depth=0 means the root (depth 0) cannot spawn. Forged
    // `_subagent_depth: 0` must NOT bypass DepthLimitReached, and forged
    // `_session_id`/`_agent_id`/`_parent_id` must not influence identity.
    // Hold a strong Arc to the registry so the tool's Weak upgrades.
    let registry = std::sync::Arc::new(crate::tools::ToolRegistry::new());
    let coordinator = std::sync::Arc::new(AgentCoordinator::new(4, 0));
    // Register the root scope with the coordinator so reserve_child sees a
    // running parent. (In production the daemon does this via ensure_root.)
    let root = coordinator.ensure_root(SessionId::new("s")).await.unwrap();
    let tool = TaskTool::new(
        std::sync::Arc::new(std::sync::RwLock::new(Settings::default())),
        std::sync::Arc::downgrade(&registry),
        coordinator.clone(),
        std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        None,
    );
    let ctx = ToolContext {
        agent: &root,
        invocation_id: ToolInvocationId::new("inv"),
        origin_turn_id: Some("turn-1"),
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::default(),
        checkpoint: None,
    };
    let forged = serde_json::json!({
        "description": "nested work",
        "prompt": "inspect module",
        "background": false,
        "_session_id": "forged-session",
        "_agent_id": "forged-agent",
        "_parent_id": "forged-parent",
        "_subagent_depth": 0,
    });
    let result = tool.execute_with_context(&ctx, forged).await;
    let err = result.expect_err("expected depth-limit / fallback-root-blocked error");
    // Root caller at max_depth=0: structural DepthLimitReached is fallback-eligible,
    // but root callers must not self-execute (Comet isolation), so the fallback
    // guard rejects with `fallback_root_blocked`. The forged `_subagent_depth`
    // / `_session_id` / `_agent_id` / `_parent_id` fields are still ignored --
    // depth comes from the trusted context, and the call is still rejected
    // (the depth limit is not bypassed).
    assert_eq!(err.code.as_deref(), Some("fallback_root_blocked"));
}

#[tokio::test]
async fn nested_parent_depth_limit_triggers_structural_self_execute() {
    // Default topology: max_depth=1.
    // Root (depth 0) -> child (depth 1). When the child tries to spawn a
    // grandchild, DepthLimitReached fires and interception-point 1 must
    // self-execute inside the non-root parent (not block with a hard error).
    // Without a live model the loop fails, but the error code must be
    // `fallback_execution_failed` (proving fallback ran), never
    // `depth_limit_reached` or `fallback_root_blocked`.
    let registry = std::sync::Arc::new(crate::tools::ToolRegistry::new());
    let coordinator = std::sync::Arc::new(AgentCoordinator::new(4, 1));
    let root = coordinator
        .ensure_root(SessionId::new("s-nested"))
        .await
        .unwrap();
    let child = coordinator
        .reserve_child(&root, crate::agent::SpawnChildRequest::new("child"))
        .await
        .expect("root must be able to spawn depth-1 child")
        .context;
    assert_eq!(child.depth, 1);
    assert!(child.parent_id.is_some());

    let tool = TaskTool::new(
        std::sync::Arc::new(std::sync::RwLock::new(Settings::default())),
        std::sync::Arc::downgrade(&registry),
        coordinator.clone(),
        std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        None,
    );
    let ctx = ToolContext {
        agent: &child,
        invocation_id: ToolInvocationId::new("inv-nested"),
        origin_turn_id: None,
        workdir: None,
        effective_mode: crate::sandbox::EffectiveMode::default(),
        checkpoint: None,
    };
    let result = tool
        .execute_with_context(
            &ctx,
            serde_json::json!({
                "description": "grandchild work",
                "prompt": "do the leaf work inline when depth blocks spawn",
            }),
        )
        .await;

    match result {
        Ok(output) => {
            // Live model available: fallback completed the work as tool output.
            assert_ne!(
                output.metadata.get("status").and_then(|v| v.as_str()),
                Some("running"),
                "depth-limit fallback must not spawn a running child"
            );
        }
        Err(err) => {
            assert_eq!(
                err.code.as_deref(),
                Some("fallback_execution_failed"),
                "nested depth-limit must enter structural self-execute; got {:?}",
                err
            );
            // Ghost fallback must not hit coordinator NotVisible (unregistered
            // non-root synthesis). Without a live model the failure is an API /
            // stream error, never "agent is not visible".
            assert!(
                !err.message.contains("not visible"),
                "ghost fallback must skip synthesis NotVisible; got: {}",
                err.message
            );
            assert!(
                coordinator
                    .fallback_already_used("pending:grandchild work")
                    .await,
                "fallback_used marker must be set for the pending key"
            );
        }
    }

    root.cancellation.cancel();
    let _ = coordinator
        .cancel_subtree(&root, child.agent_id.clone())
        .await;
}

#[tokio::test]
async fn direct_execute_rejects_without_trusted_context() {
    // The context-free `execute` path is a defensive error: no caller can
    // spawn a child without the coordinator-derived agent context.
    let tool = task_tool_with_coordinator(4, 3);
    let err = tool
        .execute(serde_json::json!({"description": "x", "prompt": "y"}))
        .await
        .expect_err("expected missing_agent_context");
    assert_eq!(err.code.as_deref(), Some("missing_agent_context"));
}

/// Task 3.3: retry overrides replace the settings-derived limits for this
/// call only; absent/invalid overrides fall through to settings values.
#[test]
fn resolve_spawn_limits_overrides_win_over_settings() {
    let input = serde_json::json!({
        "description": "retry",
        "prompt": "p",
        "max_rounds_override": 500,
        "timeout_secs_override": 7200
    });
    let (max_rounds, timeout_secs) = resolve_spawn_limits(&input, 300, 10_800);
    assert_eq!(max_rounds, 500);
    assert_eq!(timeout_secs, 7200);
}

#[test]
fn resolve_spawn_limits_without_overrides_uses_settings() {
    let input = serde_json::json!({"description": "fresh", "prompt": "p"});
    let (max_rounds, timeout_secs) = resolve_spawn_limits(&input, 300, 10_800);
    assert_eq!(max_rounds, 300);
    assert_eq!(timeout_secs, 10_800);
}

#[test]
fn resolve_spawn_limits_ignores_non_positive_overrides() {
    let input = serde_json::json!({
        "description": "x",
        "prompt": "p",
        "max_rounds_override": 0,
        "timeout_secs_override": -5
    });
    let (max_rounds, timeout_secs) = resolve_spawn_limits(&input, 300, 10_800);
    assert_eq!(max_rounds, 300);
    assert_eq!(timeout_secs, 10_800);
}

#[test]
fn task_input_schema_documents_override_params() {
    let tool = task_tool_with_coordinator(4, 3);
    let schema = tool.input_schema();
    let props = schema["properties"].as_object().expect("properties object");
    assert!(
        props.contains_key("max_rounds_override"),
        "schema must advertise max_rounds_override"
    );
    assert!(
        props.contains_key("timeout_secs_override"),
        "schema must advertise timeout_secs_override"
    );
    // Neither override is required: both fall back to settings.
    let required = schema["required"].as_array().expect("required array");
    assert!(!required.iter().any(|r| r == "max_rounds_override"));
    assert!(!required.iter().any(|r| r == "timeout_secs_override"));
}

// ── model_tier parsing ─────────────────────────────────────────────

#[test]
fn parse_tier_request_explicit_values() {
    use super::parse_tier_request;
    use crate::config::models::ModelTier;
    use crate::tools::meta::task::routing::TierRequest;
    assert_eq!(
        parse_tier_request(&serde_json::json!({"model_tier": "light"})).unwrap(),
        TierRequest::Explicit(ModelTier::Light)
    );
    assert_eq!(
        parse_tier_request(&serde_json::json!({"model_tier": "heavy"})).unwrap(),
        TierRequest::Explicit(ModelTier::Heavy)
    );
    assert_eq!(
        parse_tier_request(&serde_json::json!({"model_tier": " medium "})).unwrap(),
        TierRequest::Explicit(ModelTier::Medium)
    );
}

#[test]
fn parse_tier_request_invalid_value_lists_options() {
    use super::parse_tier_request;
    let err = parse_tier_request(&serde_json::json!({"model_tier": "ultra"})).unwrap_err();
    assert!(
        err.message.contains("light")
            && err.message.contains("medium")
            && err.message.contains("heavy"),
        "{}",
        err.message
    );
    assert!(err.code.as_deref() == Some("invalid_param"));
    // 非字符串非 null 也拒绝（null 视为缺省，见 `parse_tier_request_null_is_absent`）
    assert!(parse_tier_request(&serde_json::json!({"model_tier": true})).is_err());
    assert!(parse_tier_request(&serde_json::json!({"model_tier": 42})).is_err());
}

#[test]
fn parse_tier_request_legacy_bool_mapping() {
    use super::parse_tier_request;
    use crate::config::models::ModelTier;
    use crate::tools::meta::task::routing::TierRequest;
    assert_eq!(
        parse_tier_request(&serde_json::json!({"use_small_model": true})).unwrap(),
        TierRequest::Explicit(ModelTier::Light)
    );
    assert_eq!(
        parse_tier_request(&serde_json::json!({"use_small_model": false})).unwrap(),
        TierRequest::Unspecified
    );
    assert_eq!(
        parse_tier_request(&serde_json::json!({})).unwrap(),
        TierRequest::Unspecified
    );
    // 同时出现：新字段优先
    assert_eq!(
        parse_tier_request(&serde_json::json!({"use_small_model": true, "model_tier": "heavy"}))
            .unwrap(),
        TierRequest::Explicit(ModelTier::Heavy)
    );
}

/// `"model_tier": null` 与字段缺失等价：部分 provider 会把可选字段显式序列化为
/// `null`，不能当作非法值报错；旧布尔 `use_small_model` 仍按原规则回退。
#[test]
fn parse_tier_request_null_is_absent() {
    use super::parse_tier_request;
    use crate::config::models::ModelTier;
    use crate::tools::meta::task::routing::TierRequest;
    assert_eq!(
        parse_tier_request(&serde_json::json!({"model_tier": null, "use_small_model": true}))
            .unwrap(),
        TierRequest::Explicit(ModelTier::Light)
    );
    assert_eq!(
        parse_tier_request(&serde_json::json!({"model_tier": null})).unwrap(),
        TierRequest::Unspecified
    );
    assert_eq!(
        parse_tier_request(&serde_json::json!({"model_tier": null, "use_small_model": false}))
            .unwrap(),
        TierRequest::Unspecified
    );
}

#[test]
fn task_schema_declares_model_tier_and_deprecates_use_small_model() {
    let schema = TaskTool::new(
        std::sync::Arc::new(std::sync::RwLock::new(Settings::default())),
        std::sync::Weak::new(),
        std::sync::Arc::new(crate::agent::AgentCoordinator::new(5, 3)),
        std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        None, // transcript_store
    )
    .input_schema();
    let mt = &schema["properties"]["model_tier"];
    assert_eq!(mt["type"], "string");
    assert_eq!(mt["enum"], serde_json::json!(["light", "medium", "heavy"]));
    let usm = &schema["properties"]["use_small_model"]["description"]
        .as_str()
        .unwrap();
    assert!(usm.contains("DEPRECATED"), "{usm}");
    assert!(usm.contains("model_tier"), "{usm}");
    assert!(!usm.contains("Default: false"), "{usm}");
}

// ── fail-fast ordering: model_tier is validated BEFORE a child slot is reserved ──
//
// `execute_with_context` cannot be driven from a unit test (it needs a trusted
// `ToolContext`, a live `AgentCoordinator` and a tool registry), so the
// ordering invariant is asserted on the source itself. A `?` return after
// `reserve_child_in_group` would leak the permit and leave a Pending agent
// record that never gets `finish_child`, so the group would never be ready.
// BRITTLE: source-ordering guard; anchors are intentional — update if execute_with_context/full_prompt are renamed.
#[test]
fn parse_tier_request_runs_before_child_reservation() {
    const TASK_SRC: &str = include_str!("../task.rs");

    let fn_start = TASK_SRC
        .find("async fn execute_with_context(")
        .expect("execute_with_context must exist in task.rs");
    let body = &TASK_SRC[fn_start..];

    let parse_offset = body
        .find("parse_tier_request(&input)?")
        .expect("execute_with_context must call parse_tier_request(&input)?");
    // Exactly one call site: a second one after the reservation would
    // reintroduce the leak.
    assert!(
        !body[parse_offset + 1..].contains("parse_tier_request(&input)"),
        "parse_tier_request(&input) must have exactly one call site in execute_with_context"
    );

    let reserve_offset = body
        .find(".reserve_child_in_group(")
        .expect("execute_with_context must reserve a child slot");
    assert!(
        parse_offset < reserve_offset,
        "parse_tier_request(&input)? (byte {parse_offset}) must run BEFORE \
         reserve_child_in_group (byte {reserve_offset}); a `?` after the \
         reservation leaks the permit and leaves a Pending agent record"
    );

    // The controller's placement: right after the early `description`/`prompt`
    // reads, before `full_prompt` is assembled.
    let full_prompt_offset = body
        .find("let full_prompt = format!(")
        .expect("execute_with_context must build full_prompt");
    assert!(
        parse_offset < full_prompt_offset,
        "parse_tier_request(&input)? must be hoisted above full_prompt construction"
    );
}
