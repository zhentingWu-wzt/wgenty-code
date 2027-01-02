//! Permission resolution and mode handlers.

use super::*;
use crate::config::agent::RootPermissionMode;

/// GET /api/v1/tools/pending-permissions — subagent policy Ask waiters.
pub async fn list_pending_permissions(
    State(state): State<Arc<DaemonState>>,
) -> Json<crate::daemon::models::ListPendingPermissionsResponse> {
    // Pending approvals carry their owning root session: subagent asks set
    // `root_session_id` (their `from` is a child agent id); root-tool asks use
    // the session id as `from`. For asks that never set `root_session_id`,
    // reverse-resolve the agent id through the live subagent progress map
    // (session → nodes keyed by agent id) and finally fall back to `from`
    // itself (the root-tool convention).
    let progress = state.subagent_progress.read().await;
    let pending = state
        .permission_bridge
        .pending()
        .await
        .into_iter()
        .map(|a| {
            let session_id = a
                .root_session_id
                .clone()
                .or_else(|| {
                    progress.iter().find_map(|(session_id, nodes)| {
                        (nodes.contains_key(&a.from) || nodes.values().any(|p| p.node_id == a.from))
                            .then(|| session_id.clone())
                    })
                })
                .or_else(|| Some(a.from.clone()));
            crate::daemon::models::PendingSubagentPermission {
                request_id: a.request_id,
                from: a.from,
                kind: a.kind,
                tool: a.tool,
                policy_reason: a.policy_reason,
                session_rule: a.session_rule,
                human_summary: a.human_summary,
                session_id,
            }
        })
        .collect();
    drop(progress);
    Json(crate::daemon::models::ListPendingPermissionsResponse { pending })
}

/// Outcome of the in-process interaction answer path (Task 1.4).
///
/// `ResolvedLate` exists so the HTTP handler can keep emitting the
/// `late: true` / `delivery: "next_turn"` body: it marks an answer accepted
/// against the durable Needs you inbox after the live waiter was gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InteractionResolution {
    Resolved,
    ResolvedLate,
    /// Already answered; carries the standing (first) answer — 409 semantics.
    AlreadyResolved(String),
    NotFound,
}

/// Outcome of the in-process permission answer path (Task 1.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionResolution {
    Resolved,
    /// Late answer accepted against the durable Needs you inbox.
    ResolvedLate,
    /// Already decided; carries the standing (first) decision — 409 semantics.
    AlreadyResolved(bool),
    NotFound,
}

/// `POST /api/v1/interactions/:id/resolve` 的进程内等价实现：含 Unknown/late 的
/// needs-you 记录（`late: true`）与 409/404 语义，不含 HTTP 提取器。
///
/// Single source of truth for answering a pending `ask_user_question`: the
/// HTTP handler and the connector framework both call this.
pub(crate) async fn resolve_interaction_internal(
    state: &Arc<DaemonState>,
    request_id: &str,
    answer: String,
) -> InteractionResolution {
    match state
        .interaction_bridge
        .resolve(request_id, answer.clone())
        .await
    {
        crate::daemon::interaction_bridge::ResolveOutcome::Resolved => {
            InteractionResolution::Resolved
        }
        // Duplicate answer: conflict, and hand back the standing resolution.
        crate::daemon::interaction_bridge::ResolveOutcome::AlreadyResolved(answer) => {
            InteractionResolution::AlreadyResolved(answer)
        }
        // Waiter gone (daemon restarted) — the inbox may still hold the
        // question as pending. Accept the answer, record it, and surface it
        // as the session's next user-input context (spec: Resolve after
        // daemon restart). We do NOT try to wake the dead turn.
        crate::daemon::interaction_bridge::ResolveOutcome::Unknown => {
            let resolution = serde_json::json!({
                "answer": answer,
                "late": true,
            });
            let Some(_) = state.needs_you_store.get_pending(request_id) else {
                return match state.needs_you_store.get(request_id) {
                    Some(entry)
                        if entry.status
                            == crate::teams::needs_you_sink::NeedsYouStatus::Resolved =>
                    {
                        let answer = entry
                            .resolution
                            .as_ref()
                            .and_then(|r| r.get("answer"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        InteractionResolution::AlreadyResolved(answer)
                    }
                    _ => InteractionResolution::NotFound,
                };
            };
            if !state.needs_you_store.mark_resolved(request_id, resolution) {
                // Lost a race with a concurrent answer between the snapshot and
                // the write: hand back the standing answer (409) instead of
                // silently dropping the decision.
                let answer = state
                    .needs_you_store
                    .get(request_id)
                    .and_then(|entry| entry.resolution)
                    .and_then(|resolution| {
                        resolution
                            .get("answer")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                return InteractionResolution::AlreadyResolved(answer);
            }
            // The answer lives in the durable inbox entry (`resolution`).
            // `run_session_turn` injects every undelivered answer for the
            // session into the NEXT turn's input context and stamps
            // `delivered_at` — no queue involved, so neither the 8-deep
            // in-memory message queue nor a daemon restart can drop it.
            InteractionResolution::ResolvedLate
        }
    }
}

/// `POST /api/v1/tools/resolve-permission` 的进程内等价实现：含 propose cache
/// 归还、`always` 规则学习、Approved/Denied 后 needs-you late 记录。
///
/// Single source of truth for answering a pending subagent Ask: the HTTP
/// handler and the connector framework (`always == false`) both call this.
pub(crate) async fn resolve_permission_internal(
    state: &Arc<DaemonState>,
    request_id: &str,
    approved: bool,
    always: bool,
) -> PermissionResolution {
    use crate::teams::PermissionResolveOutcome as Outcome;

    // The server-side pending approval is authoritative. A client must not be
    // able to reclassify a Propose ask (or choose which rule `always` learns)
    // by supplying a different `session_rule`. Snapshot before `resolve`,
    // which removes the pending entry.
    let pending = state
        .permission_bridge
        .pending()
        .await
        .into_iter()
        .find(|a| a.request_id == request_id);
    let propose_rule = pending
        .as_ref()
        .is_some_and(|a| crate::permissions::is_propose_rule(&a.session_rule));
    // Propose asks learn into the cache under the asking SESSION: the root
    // port sets `from = session_id` (`ResolveSubagentPermissionRequest`
    // carries no session field).
    let from = pending.as_ref().map(|a| a.from.clone());
    let server_session_rule = pending.map(|a| a.session_rule);
    match state.permission_bridge.resolve(request_id, approved).await {
        Outcome::Resolved => {
            // Propose asks (synthetic `propose:` rule) never become rules:
            // `always` is ignored and the approval is remembered in the
            // process-local cache instead (design D2/D3).
            if approved {
                if propose_rule {
                    // The port's ProposeRequestGuard is disarmed on approval,
                    // so it does NOT take the key; the handler takes it here.
                    // On deny/timeout/cancel the guard already took it — a
                    // missing key must not error the resolution.
                    if let Some(key) = state.propose_cache.take_request(request_id) {
                        let session_id = from.unwrap_or_else(|| "unknown".to_string());
                        state.propose_cache.insert(key, session_id);
                    }
                } else if always {
                    // Approve the standing rule only on the FIRST resolution —
                    // a duplicate answer must produce no second effect
                    // (spec §审批).
                    if let Some(rule) = server_session_rule {
                        state.tool_executor.approve_rule(rule.clone()).await;
                        // deprecated(compat): legacy global rule scope, see Task 12.
                        state.approve_rule("default", rule).await;
                    }
                }
            } else {
                // Denied: forget the pending key so it cannot be learned later.
                state.propose_cache.take_request(request_id);
            }
            PermissionResolution::Resolved
        }
        Outcome::AlreadyResolved(approved) => PermissionResolution::AlreadyResolved(approved),
        Outcome::Unknown => {
            // Waiter gone (daemon restarted / timed out) but the inbox may
            // still hold a pending entry for this id: accept the late answer
            // so the decision is recorded (spec: Timeout keeps the inbox
            // entry). No live tool call to approve, so no rule is learned.
            let resolution = serde_json::json!({ "approved": approved, "late": true });
            if state.needs_you_store.mark_resolved(request_id, resolution) {
                return PermissionResolution::ResolvedLate;
            }
            match state.needs_you_store.get(request_id) {
                // Already answered (possibly before a restart): keep 409.
                Some(entry)
                    if entry.status == crate::teams::needs_you_sink::NeedsYouStatus::Resolved =>
                {
                    let approved = entry
                        .resolution
                        .as_ref()
                        .and_then(|r| r.get("approved"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    PermissionResolution::AlreadyResolved(approved)
                }
                _ => PermissionResolution::NotFound,
            }
        }
    }
}

/// POST /api/v1/tools/resolve-permission — unblock a subagent Ask waiter.
///
/// Duplicate answers get 409 with the standing (first) decision instead of an
/// indistinguishable `{success:false}`; unknown ids get 404.
pub async fn resolve_subagent_permission(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<crate::daemon::models::ResolveSubagentPermissionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match resolve_permission_internal(&state, &body.request_id, body.approved, body.always).await {
        PermissionResolution::Resolved => Ok(Json(
            serde_json::json!({ "success": true, "resolved": true }),
        )),
        PermissionResolution::ResolvedLate => Ok(Json(
            serde_json::json!({ "success": true, "resolved": true, "late": true }),
        )),
        PermissionResolution::AlreadyResolved(approved) => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "success": false, "resolved": true, "approved": approved,
            })),
        )),
        PermissionResolution::NotFound => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "success": false, "resolved": false })),
        )),
    }
}

/// `GET /api/v1/interactions/pending` — snapshot of ask_user_question prompts
/// still blocking a server-side loop. Web reconnect recovery mirrors
/// `list_pending_permissions`: without it a page refresh loses the only copy
/// of the prompt (trace events are push-only, not persisted) and the loop
/// waits forever with no modal to answer.
pub async fn list_pending_interactions(
    State(state): State<Arc<DaemonState>>,
) -> Json<serde_json::Value> {
    let pending = state.interaction_bridge.pending().await;
    Json(serde_json::json!({ "pending": pending }))
}

/// `POST /api/v1/interactions/:id/resolve` — answer a pending ask_user_question
/// prompt from the server-side loop. The answer string unblocks the waiting
/// InteractionBridge waiter. Duplicate answers get 409 with the standing
/// (first) resolution instead of an indistinguishable 404.
pub async fn resolve_interaction(
    State(state): State<Arc<DaemonState>>,
    Path(request_id): Path<String>,
    Json(body): Json<crate::daemon::models::ResolveInteractionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match resolve_interaction_internal(&state, &request_id, body.answer.clone()).await {
        InteractionResolution::Resolved => Ok(Json(serde_json::json!({ "resolved": true }))),
        InteractionResolution::ResolvedLate => Ok(Json(serde_json::json!({
            "resolved": true,
            "late": true,
            "delivery": "next_turn",
        }))),
        InteractionResolution::AlreadyResolved(answer) => {
            // Duplicate answer: conflict, and hand back the standing resolution.
            Err((
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "resolved": false, "answer": answer })),
            ))
        }
        InteractionResolution::NotFound => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "unknown interaction" })),
        )),
    }
}

/// POST /api/v1/permission-mode - update the session's permission mode
/// (Yolo/AcceptEdits/Normal) and optional sandbox effective mode (Plan).
/// Plan is normalized before the override is persisted.
pub async fn set_permission_mode(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<crate::daemon::models::SetPermissionModeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    // Server-side path: approvals/rules must belong to a real session
    // (design §4) — missing session_id is a client bug, not a default.
    let Some(session_id) = body.session_id.as_deref() else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "session_id required"})),
        ));
    };
    // Reject ids that could escape the sessions directory (path traversal /
    // absolute paths) before any storage access: a hostile id is a client
    // bug worth a 400, never a 500 from a failed write.
    if crate::context::memory_session::validate_id(session_id).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid session_id"})),
        ));
    }

    if body.reset && (body.mode.is_some() || body.effective_mode.is_some()) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "reset cannot be combined with mode or effective_mode"
            })),
        ));
    }

    if body.reset {
        let _update_guard = state.session_update_lock.lock().await;
        if let Some((sessions, _)) = state.resolve_session(session_id).await {
            sessions
                .update_session_record(session_id, |session| {
                    session.permission_override = None;
                })
                .await
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": format!("clear session permission: {error}")
                        })),
                    )
                })?;
        }
        let entry = state.effective_permission(session_id).await;
        state.broadcast_global(
            crate::daemon::global_events::GlobalEventKind::ModeChanged,
            serde_json::json!({
                "session_id": session_id,
                "mode": entry.root_mode,
                "effective_mode": entry.effective_mode,
                "reset": true,
                "is_override": false,
            }),
        );
        return Ok(Json(serde_json::json!({
            "success": true,
            "session_id": session_id,
            "mode": entry.root_mode,
            "effective_mode": entry.effective_mode,
            "reset": true,
            "is_override": false,
        })));
    }

    let Some(mode) = body.mode else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "mode required"})),
        ));
    };
    let effective = body
        .effective_mode
        .unwrap_or_else(|| crate::sandbox::EffectiveMode::from_root_permission_mode(mode));
    let body = apply_session_mode(&state, session_id, mode, effective).await?;
    Ok(Json(body))
}

/// Set a session's root permission mode for trusted in-process callers
/// (automations): `reset = false`, mode explicit, effective mode derived
/// from it. Same persisted write, version bump and `ModeChanged` broadcast
/// as the HTTP endpoint; the id is validated so a hostile id is a 400, never
/// a storage failure.
pub(crate) async fn set_session_mode_internal(
    state: &DaemonState,
    id: &str,
    mode: RootPermissionMode,
) -> Result<serde_json::Value, (StatusCode, Json<serde_json::Value>)> {
    if crate::context::memory_session::validate_id(id).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid session_id"})),
        ));
    }
    let effective = crate::sandbox::EffectiveMode::from_root_permission_mode(mode);
    apply_session_mode(state, id, mode, effective).await
}

/// Non-reset mode write shared by the HTTP endpoint and the in-process
/// entry point: targeted in-lock update of a known session, or a main-store
/// upsert for an unknown one; then the `ModeChanged` broadcast and the
/// response JSON.
async fn apply_session_mode(
    state: &DaemonState,
    session_id: &str,
    mode: RootPermissionMode,
    effective: crate::sandbox::EffectiveMode,
) -> Result<serde_json::Value, (StatusCode, Json<serde_json::Value>)> {
    // Serialize with PUT overwrites (which take the same lock around their
    // load → version check → save sequence) so the two full-record writers
    // cannot interleave.
    let _update_guard = state.session_update_lock.lock().await;
    match state.resolve_session(session_id).await {
        Some((sessions, _)) => {
            // Targeted in-lock update: a concurrent run save (mid-turn mode
            // switches are allowed) can neither be clobbered by this write
            // nor erase the override afterwards; version bumps per contract.
            sessions
                .update_session_record(session_id, |session| {
                    session.permission_override = Some(crate::permissions::PermissionModeEntry {
                        root_mode: mode,
                        effective_mode: effective,
                    });
                })
                .await
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": format!("save session permission: {error}")
                        })),
                    )
                })?;
        }
        None => {
            // Session not known to any project store yet: create it in the
            // main project's manager with the override applied (same shape
            // the previous full-record write produced). The creating write
            // advances the version like a PUT upsert does.
            let mut session = crate::context::memory_session::Session::with_id(session_id, None)
                .with_permission_override(crate::permissions::PermissionModeEntry {
                    root_mode: mode,
                    effective_mode: effective,
                });
            session.version += 1;
            state
                .session_manager
                .save(&session)
                .await
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": format!("save session permission: {error}")
                        })),
                    )
                })?;
        }
    }
    tracing::info!(
        mode = ?mode,
        effective_mode = ?effective,
        "root permission / effective mode updated"
    );
    state.broadcast_global(
        crate::daemon::global_events::GlobalEventKind::ModeChanged,
        serde_json::json!({
            "session_id": session_id,
            "mode": mode,
            "effective_mode": effective,
            "is_override": true,
        }),
    );
    Ok(serde_json::json!({
        "success": true,
        "mode": mode,
        "effective_mode": effective,
        "is_override": true,
    }))
}

/// GET /api/v1/permission-mode - get the session's effective permission mode.
pub async fn get_permission_mode(
    State(state): State<Arc<DaemonState>>,
    Query(params): Query<crate::daemon::models::PermissionModeQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    // Server-side path: approvals/rules must belong to a real session
    // (design §4) — missing session_id is a client bug, not a default.
    let Some(session_id) = params.session_id.as_deref() else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "session_id required"})),
        ));
    };
    let (entry, is_override) = permission_mode_snapshot_for(&state, session_id).await;
    Ok(Json(serde_json::json!({
        "mode": entry.root_mode,
        "effective_mode": entry.effective_mode,
        "is_override": is_override,
    })))
}

fn permission_mode_snapshot(
    state: &DaemonState,
    session_id: &str,
    session: Option<crate::context::memory_session::Session>,
) -> (crate::permissions::PermissionModeEntry, bool) {
    let root = match session {
        Some(session) => {
            if let Some(permission) = session.permission_override {
                return (permission, true);
            }
            state
                .session_workdir(session_id)
                .unwrap_or_else(|| state.session_project_root(&session))
        }
        None => state
            .session_workdir(session_id)
            .unwrap_or_else(|| state.projects.main_root()),
    };
    (state.permission_modes.get(&root), false)
}

/// Session-scoped snapshot for callers that only have a session id (the IM
/// connector's `/mode` and `/status` replies). Same semantics as the
/// `permission_mode_snapshot` used by `GET /api/v1/permission-mode` — the
/// workdir/project-root resolution lives in ONE place so the two can't drift.
pub(crate) async fn permission_mode_snapshot_for(
    state: &DaemonState,
    session_id: &str,
) -> (crate::permissions::PermissionModeEntry, bool) {
    let session = state
        .resolve_session(session_id)
        .await
        .map(|(_, session)| session);
    permission_mode_snapshot(state, session_id, session)
}

// ── Tasks ────────────────────────────────────────────────────────────────────
