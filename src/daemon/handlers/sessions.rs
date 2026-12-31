//! Session CRUD and search handlers.

use super::*;

/// Map a stored [`SessionInfo`] to its API response shape (shared by the list
/// and search handlers).
pub(super) fn session_info_response(
    s: crate::context::memory_session::SessionInfo,
) -> SessionInfoResponse {
    SessionInfoResponse {
        id: s.id,
        name: s.name,
        project_path: s.project_path.map(|p| p.to_string_lossy().to_string()),
        created_at: s.created_at.to_rfc3339(),
        updated_at: s.updated_at.to_rfc3339(),
        message_count: s.message_count,
        status: format!("{:?}", s.status),
        worktree: s.worktree.map(|w| WorktreeRef {
            path: w.path,
            branch: w.branch,
        }),
    }
}

/// Sessions stored under a non-main project's directory but lacking
/// `project_path` (e.g. moved there manually) still group under that project.
pub(super) fn fill_project(
    root: &std::path::Path,
    sessions: &mut [crate::context::memory_session::SessionInfo],
) {
    for s in sessions.iter_mut() {
        if s.project_path.is_none() {
            s.project_path = Some(root.to_path_buf());
        }
    }
}

pub async fn list_sessions(
    State(state): State<Arc<DaemonState>>,
) -> Result<Json<Vec<SessionInfoResponse>>, StatusCode> {
    // Aggregate the main project and every registered project. If a worktree
    // was deleted out-of-band (agent tool / shell `git worktree remove`), the
    // bound sessions heal back to their project root here so they stay visible
    // (under the main checkout) instead of vanishing with the worktree node.
    let mut sessions = state
        .session_manager
        .list()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    state
        .prune_missing_worktrees(&state.session_manager, &mut sessions)
        .await;
    for root in state.projects.registered_roots() {
        let mgr = state.session_manager_for_project(&root).await;
        let mut project_sessions = mgr
            .list()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        fill_project(&root, &mut project_sessions);
        state
            .prune_missing_worktrees(&mgr, &mut project_sessions)
            .await;
        sessions.extend(project_sessions);
    }

    Ok(Json(
        sessions.into_iter().map(session_info_response).collect(),
    ))
}

/// Map a stored [`Session`] to its API response shape (shared by the create,
/// get and update handlers). Metadata is exposed only for display; empty
/// maps are omitted so legacy clients see an unchanged payload.
pub(super) fn session_response(s: crate::context::memory_session::Session) -> SessionResponse {
    SessionResponse {
        worktree: crate::context::memory_session::worktree_of(&s).map(|w| WorktreeRef {
            path: w.path,
            branch: w.branch,
        }),
        id: s.id,
        name: s.name,
        created_at: s.created_at.to_rfc3339(),
        updated_at: s.updated_at.to_rfc3339(),
        version: s.version,
        messages: s.messages,
        ui_messages: s.ui_messages,
        // Reserved keys are internal state, not display data: the worktree
        // binding travels in the typed `worktree` field and the compaction
        // view is never a client concern. Echoing them would hand a client
        // the exact shape it needs to forge them next time.
        metadata: {
            let display: HashMap<String, serde_json::Value> = s
                .metadata
                .iter()
                .filter(|(key, _)| !is_reserved_session_metadata_key(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            (!display.is_empty()).then_some(display)
        },
    }
}

/// Create a session in the owning project's store (default: main project)
/// with the given display metadata. Shared by `POST /sessions` and trusted
/// in-process callers (automations); returns the persisted session so the
/// caller can continue without re-reading.
///
/// Reserved daemon-owned metadata keys are stripped here — the single choke
/// point both create paths share — so neither a client nor an in-process
/// caller can mint a worktree binding or a compaction view. Those have
/// exactly one authority each: `bind_worktree_internal` (project-root
/// validated) and the run loop's compaction save. The returned session
/// carries exactly the metadata that was persisted.
pub(crate) async fn create_session_internal(
    state: &DaemonState,
    name: Option<&str>,
    project_path: Option<&str>,
    metadata: HashMap<String, serde_json::Value>,
) -> Result<crate::context::memory_session::Session, (StatusCode, String)> {
    // Route to the owning project's session store (default: main project).
    let root = match project_path {
        Some(p) => state.projects.resolve(p).ok_or((
            StatusCode::BAD_REQUEST,
            format!("not a registered project: {p}"),
        ))?,
        None => state.projects.main_root(),
    };
    let mgr = state.session_manager_for_project(&root).await;
    let mut session = crate::context::memory_session::Session::new(name).with_project(root);

    // Strip (never store) the daemon-owned keys. Both the HTTP handler and
    // trusted in-process callers funnel through here, so this is the one
    // place the boundary needs to be enforced.
    let mut reserved = Vec::new();
    let mut display = HashMap::new();
    for (key, value) in metadata {
        if is_reserved_session_metadata_key(&key) {
            reserved.push(key);
        } else {
            display.insert(key, value);
        }
    }
    if !reserved.is_empty() {
        tracing::warn!(
            keys = ?reserved,
            "ignoring reserved session metadata keys on create; worktree bindings come from the bind endpoint and the compaction view from the run loop"
        );
    }
    session.metadata = display;

    mgr.save(&session)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(session)
}

pub async fn create_session(
    State(state): State<Arc<DaemonState>>,
    Json(body): Json<CreateSessionRequest>,
) -> Result<Json<SessionResponse>, (StatusCode, String)> {
    let session = create_session_internal(
        &state,
        body.name.as_deref(),
        body.project_path.as_deref(),
        body.metadata,
    )
    .await?;
    Ok(Json(session_response(session)))
}

pub async fn get_session(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionResponse>, StatusCode> {
    let (_mgr, session) = state
        .resolve_session(&id)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;

    Ok(Json(session_response(session)))
}

pub async fn update_session(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateSessionRequest>,
) -> Result<Json<SessionResponse>, (StatusCode, Json<serde_json::Value>)> {
    // Serialize the load → expected_version check → save sequence: without
    // this lock two concurrent PUTs with the same expected_version can both
    // read the pre-write version, both pass the check, and both "succeed" at
    // the same new version (observed in the T17 acceptance test). Held across
    // the disk I/O below; saves are small and infrequent, so a single global
    // lock costs nothing measurable on a loopback daemon.
    let _update_guard = state.session_update_lock.lock().await;

    // Run lock: mutating a session mid-run would race the run's final save.
    if state.session_runs.is_active(&id) {
        return Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "run active"})),
        ));
    }

    // Route to the owning project's store; an unknown id upserts into the
    // main project (legacy TUI behavior).
    let (mgr, mut session) = match state.resolve_session(&id).await {
        Some((mgr, session)) => (mgr, session),
        // Upsert must preserve the path id. Session::new() mints a fresh UUID and
        // previously caused every SaveSession to write a new file (duplicate names
        // in the session panel) while the TUI continued using the original id.
        None => (
            state.session_manager.clone(),
            crate::context::memory_session::Session::with_id(id.clone(), None),
        ),
    };

    // Defense in depth: even if a future constructor changes, never let the
    // on-disk / response id diverge from the request path.
    session.id = id;

    // Optimistic concurrency guard: `Some(v)` must match the stored version
    // (read via `load`, i.e. the real on-disk value, not the lazy index);
    // `None` keeps legacy last-write-wins behavior.
    if let Some(expected) = body.expected_version {
        if expected != session.version {
            return Err((
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "version conflict",
                    "current_version": session.version,
                })),
            ));
        }
    }

    if let Some(name) = &body.name {
        session.name = name.clone();
    }
    if let Some(messages) = body.messages {
        session.messages = messages;
        session
            .metadata
            .remove(crate::context::memory_session::AUTO_COMPACTION_METADATA_KEY);
    }
    if let Some(ui_messages) = body.ui_messages {
        session.ui_messages = ui_messages;
    }
    session.updated_at = chrono::Utc::now();
    // Every persisted write advances the optimistic-concurrency version.
    session.version += 1;
    // Fully materialised write — clear any lazy index marker.
    session.lazy_message_count = None;

    mgr.save(&session).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
    })?;

    Ok(Json(session_response(session)))
}

pub async fn delete_session(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    // 终止该 session 下所有运行中的 `!` 命令并释放 shell 状态（cwd/generation）。
    state.shell.cleanup(&id).await;
    let mgr = match state.resolve_session(&id).await {
        Some((mgr, _)) => mgr,
        // Unknown id: keep the legacy error semantics of the main store.
        None => state.session_manager.clone(),
    };
    match mgr.delete(&id).await {
        Ok(()) => {
            state.propose_cache.retain_session(&id);
            Ok(Json(serde_json::json!({"success": true})))
        }
        Err(e) => {
            if e.to_string().contains("Invalid session ID") {
                Err(StatusCode::BAD_REQUEST)
            } else {
                Err(StatusCode::INTERNAL_SERVER_ERROR)
            }
        }
    }
}

pub async fn search_sessions(
    State(state): State<Arc<DaemonState>>,
    Query(query): Query<SearchSessionsQuery>,
) -> Result<Json<Vec<SessionInfoResponse>>, StatusCode> {
    let mut sessions = state.session_manager.search(&query.q).await;
    for root in state.projects.registered_roots() {
        let mgr = state.session_manager_for_project(&root).await;
        let mut project_sessions = mgr.search(&query.q).await;
        fill_project(&root, &mut project_sessions);
        sessions.extend(project_sessions);
    }

    Ok(Json(
        sessions.into_iter().map(session_info_response).collect(),
    ))
}

// ── Undo ───────────────────────────────────────────────────────────────────
