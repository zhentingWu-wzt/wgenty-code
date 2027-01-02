//! Tool listing, execution and approval handlers.

use super::*;

pub async fn list_tools(State(state): State<Arc<DaemonState>>) -> Json<ListToolsResponse> {
    let tools: Vec<ToolInfo> = state
        .tool_registry
        .list()
        .into_iter()
        .map(|t| ToolInfo {
            name: t.name().to_string(),
            description: t.description().to_string(),
            input_schema: t.input_schema(),
            is_read_only: t.is_read_only(),
        })
        .collect();

    Json(ListToolsResponse { tools })
}

/// Mid-turn readiness hint: append a `<reminder>` to the tool response when
/// the session has a ready root-direct subagent group. Delivery stays with
/// the atomic claim (await endpoint / idle poll / daemon scheduler at turn
/// end); this only tells the agent it may finish early to receive results.
/// Best-effort: probe errors skip the hint.
async fn append_ready_subagent_hint(
    state: &DaemonState,
    session_id: &str,
    response: ExecuteToolResponse,
) -> ExecuteToolResponse {
    if response.permission_required.is_some() || response.content.is_none() {
        return response;
    }
    let hint = match state.root_context(session_id).await {
        Ok(root) => {
            let generation = state.coordinator.current_generation(&root.session_id).await;
            match state
                .coordinator
                .peek_ready_root_count(&root, generation)
                .await
            {
                Ok(Some(count)) if count > 0 => Some(format!(
                    "\n<reminder>{count} background subagent result(s) are ready and will be \
                     delivered when this turn ends. You may finish this turn early to receive \
                     them.</reminder>"
                )),
                _ => None,
            }
        }
        Err(_) => None,
    };
    match hint {
        Some(hint) => {
            let mut response = response;
            response.content = Some(format!("{}{}", response.content.unwrap_or_default(), hint));
            response
        }
        None => response,
    }
}

pub async fn execute_tool(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<ExecuteToolRequest>,
) -> Result<Json<ExecuteToolResponse>, StatusCode> {
    let tool_name = &body.tool_name;
    let args = &body.arguments;
    // deprecated(compat): legacy chat_stream client path; server-side callers
    // must pass session_id. Removal is a separate change.
    let session_id = body.session_id.as_deref().unwrap_or("default");

    // Multi-project: validate against the session's own effective root (bound
    // worktree > project > main working_dir) so the policy boundary always
    // matches the execution workdir, and snapshot into that project's
    // checkpoint store.
    let session_root = state.effective_session_root(session_id).await;
    let (_, cp_store) = state.checkpoints_for_project(&session_root);

    let mode_entry = state.effective_permission(session_id).await;
    let propose_scope = crate::permissions::ProposeScope::new(session_id, &session_root);

    // Validate against policy
    let decision = {
        let policy = ToolPermissionPolicy::new(session_root.clone());
        let rules_handle = state.tool_executor.session_rules_handle();
        let rules = rules_handle.read().await;
        crate::tools::executor::validate_tool_call_shared(
            &state.tool_registry,
            &policy,
            &rules,
            tool_name,
            args,
        )
    };
    tracing::info!("🔐 Daemon: policy for '{}' = {:?}", tool_name, decision);
    // Propose gate before policy (design D1): this endpoint is not a
    // ToolPort, so it must apply the same gate or it would silently
    // rule-approve writes in Propose sessions. On ForceAsk the synthetic
    // `propose:` ask replaces whatever policy decided (usually `Allow` via a
    // standing rule) — that replacement is the gate's whole point.
    let propose_decision = {
        let tool = state.tool_registry.get(tool_name);
        let cache_hit =
            state
                .propose_cache
                .contains(&crate::permissions::propose_cache_key_scoped(
                    &propose_scope,
                    tool_name,
                    args,
                ));
        crate::permissions::propose_gate(
            mode_entry.effective_mode,
            tool.as_deref(),
            args,
            cache_hit,
        )
    };
    let decision = if propose_decision == crate::permissions::ProposeDecision::ForceAsk {
        let request =
            crate::permissions::propose_permission_request(&propose_scope, tool_name, args);
        state.propose_cache.register_execute_ask(
            request.session_rule.clone(),
            crate::permissions::propose_cache_key_scoped(&propose_scope, tool_name, args),
        );
        Ok(PolicyDecision::Ask(request))
    } else {
        decision
    };
    match decision {
        Ok(PolicyDecision::Allow) => {
            // Build the trusted root execution context for this session. Uses
            // the coordinator's ensure_root so the root scope is registered and
            // the task tool can reserve children under it.
            let root_context = state
                .root_context(session_id)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let effective_mode = mode_entry.effective_mode;
            let tool_context = crate::agent::ToolContext {
                agent: &root_context,
                invocation_id: crate::agent::ToolInvocationId::new(
                    uuid::Uuid::new_v4().to_string(),
                ),
                origin_turn_id: body.turn_id.as_deref(),
                workdir: Some(session_root.as_path()),
                effective_mode,
                checkpoint: Some(cp_store.as_ref()),
            };
            // Execute directly with hooks
            let msg = state
                .tool_executor
                .execute_with_hooks(&tool_context, "api", tool_name, args.clone())
                .await;
            let content = msg.content.unwrap_or_default();
            let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();

            Ok(Json(
                append_ready_subagent_hint(
                    &state,
                    session_id,
                    ExecuteToolResponse {
                        success: parsed["success"].as_bool().unwrap_or(false),
                        output_type: parsed["output_type"].as_str().map(|s| s.to_string()),
                        content: parsed["content"].as_str().map(|s| s.to_string()),
                        error: parsed["error"]
                            .get("message")
                            .and_then(|m| m.as_str())
                            .map(|s| s.to_string()),
                        metadata: parsed.get("metadata").cloned(),
                        permission_required: None,
                    },
                )
                .await,
            ))
        }
        Ok(PolicyDecision::Ask(req)) => {
            // Check if rule was already approved for this session, OR root mode
            // auto-approves this tool (AcceptEdits / Yolo). Without the mode
            // bypass, AcceptEdits still bounced every write through the TUI.
            // Propose auto-approves nothing (`auto_approves(Propose) == false`),
            // so `mode_auto` is gated to non-Propose asks for clarity
            // (explicit defense, mirrors RootToolPort::resolve_ask).
            let mode_auto = !crate::permissions::is_propose_rule(&req.session_rule)
                && mode_entry.root_mode.auto_approves(tool_name);
            let already = state.is_rule_approved(session_id, &req.session_rule).await;
            // Propose (design D2): a cached (identical-call) approval answers
            // the ordinary policy Ask without re-asking — same short-circuit
            // position as RootToolPort::resolve_ask's `propose_cached`.
            let propose_cached = mode_entry.effective_mode
                == crate::sandbox::EffectiveMode::Propose
                && state
                    .propose_cache
                    .contains(&crate::permissions::propose_cache_key_scoped(
                        &propose_scope,
                        tool_name,
                        args,
                    ));
            if already || mode_auto || propose_cached {
                if mode_auto && !already {
                    tracing::info!(
                        "🔐 Daemon: root_mode auto-approved '{}' (rule: {})",
                        tool_name,
                        req.session_rule
                    );
                }
                // Per-tool git-stash checkpoints removed: pre-edit capture happens
                // inside ToolRegistry::execute_with_context via CheckpointStore
                // (snapshot materializes lazily on first capture).
                let root_context = state
                    .root_context(session_id)
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                let effective_mode = mode_entry.effective_mode;
                let tool_context = crate::agent::ToolContext {
                    agent: &root_context,
                    invocation_id: crate::agent::ToolInvocationId::new(
                        uuid::Uuid::new_v4().to_string(),
                    ),
                    origin_turn_id: body.turn_id.as_deref(),
                    workdir: Some(session_root.as_path()),
                    effective_mode,
                    checkpoint: Some(cp_store.as_ref()),
                };
                let msg = state
                    .tool_executor
                    .execute_with_hooks(&tool_context, "api", tool_name, args.clone())
                    .await;
                let content = msg.content.unwrap_or_default();
                let parsed: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();

                return Ok(Json(
                    append_ready_subagent_hint(
                        &state,
                        session_id,
                        ExecuteToolResponse {
                            success: parsed["success"].as_bool().unwrap_or(false),
                            output_type: parsed["output_type"].as_str().map(|s| s.to_string()),
                            content: parsed["content"].as_str().map(|s| s.to_string()),
                            error: parsed["error"]
                                .get("message")
                                .and_then(|m| m.as_str())
                                .map(|s| s.to_string()),
                            metadata: parsed.get("metadata").cloned(),
                            permission_required: None,
                        },
                    )
                    .await,
                ));
            }

            // Need permission from user. A Propose ask stays response-only
            // here: `execute_tool` is a stateless HTTP call with no client
            // answer channel, so (unlike the ToolPorts) it does NOT park a
            // waiter on the bridge. Approvals reach the cache via the port
            // asks; a byte-identical retry then passes the gate on cache_hit.
            tracing::info!(
                "🔐 Daemon: permission required for '{}': {} (rule: {})",
                tool_name,
                req.reason,
                req.session_rule
            );
            Ok(Json(ExecuteToolResponse {
                success: false,
                output_type: None,
                content: None,
                error: None,
                metadata: None,
                permission_required: Some(PermissionRequiredInfo {
                    tool_name: tool_name.clone(),
                    reason: req.reason,
                    session_rule: req.session_rule,
                }),
            }))
        }
        Err(e) => Ok(Json(ExecuteToolResponse {
            success: false,
            output_type: None,
            content: None,
            error: Some(e.message),
            metadata: None,
            permission_required: None,
        })),
    }
}

pub async fn approve_tool(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<ApproveToolRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    // Synthetic `propose:` rules are never learnable (design D3): approvals
    // live in the process-local ProposeApprovalCache, not the rule set.
    if crate::permissions::is_propose_rule(&body.session_rule) {
        return Err(StatusCode::BAD_REQUEST);
    }
    state
        .tool_executor
        .approve_rule(body.session_rule.clone())
        .await;
    // deprecated(compat): legacy chat_stream client path; server-side callers
    // must pass session_id. Removal is a separate change.
    state.approve_rule("default", body.session_rule).await;

    Ok(Json(serde_json::json!({"success": true})))
}

/// One-shot approval for a Propose ask on the legacy client-side
/// `/tools/execute` loop (Critical 2). Unlike `approve_tool`, a Propose
/// approval is never a rule: the handler consumes a server-registered
/// `/tools/execute` ask, recomputes the cache key from the rule's embedded
/// tool and the client's arguments, and requires the full registered key to
/// match before inserting into `propose_cache`. The client then retries
/// `/tools/execute`, where the gate's `cache_hit` short-circuits and runs.
pub async fn approve_propose_tool(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<ApproveProposeToolRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if !crate::permissions::is_propose_rule(&body.session_rule) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let tool_name = body
        .session_rule
        .trim_start_matches(crate::permissions::PROPOSE_RULE_PREFIX)
        .rsplit_once(':')
        .map(|(tool, _)| tool)
        .unwrap_or_default();
    let session_id = body.session_id.as_deref().unwrap_or("default");
    let session_root = state.effective_session_root(session_id).await;
    let propose_scope = crate::permissions::ProposeScope::new(session_id, session_root);
    if tool_name.is_empty()
        || !crate::permissions::propose_rule_matches(
            &propose_scope,
            &body.session_rule,
            tool_name,
            &body.arguments,
        )
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let key =
        crate::permissions::propose_cache_key_scoped(&propose_scope, tool_name, &body.arguments);
    let Some(registered_key) = state.propose_cache.take_execute_ask(&body.session_rule) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if key != registered_key {
        return Err(StatusCode::BAD_REQUEST);
    }
    state.propose_cache.insert(key, session_id.to_string());
    Ok(Json(serde_json::json!({"success": true})))
}

pub async fn unapprove_tool(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<ApproveToolRequest>,
) -> Json<serde_json::Value> {
    state.tool_executor.unapprove_rule(&body.session_rule).await;
    // deprecated(compat): legacy chat_stream client path; server-side callers
    // must pass session_id. Removal is a separate change.
    state.unapprove_rule("default", &body.session_rule).await;

    Json(serde_json::json!({"success": true}))
}
