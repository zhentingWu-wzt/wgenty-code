//! Session worktree binding + archive endpoints (project v1: single repo).
//!
//! Binding contract (docs/superpowers/specs/2026-08-02-session-worktree-binding-design.md):
//! N:1 — multiple sessions may bind the same worktree; unbound sessions run in
//! the main working_dir. Bindings persist in `Session.metadata["worktree"]`.
//! Archive uses the existing `SessionStatus::Archived` (list visibility flag).

use crate::context::memory_session::SessionWorktree;
use crate::daemon::models::WorktreeRef;
use crate::daemon::state::DaemonState;
use axum::{
    extract::{Path as AxumPath, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Deserialize)]
pub struct BindWorktreeRequest {
    pub path: String,
    pub branch: String,
}

#[derive(Debug, Serialize)]
pub struct BindWorktreeResponse {
    pub session_id: String,
    pub worktree: WorktreeRef,
}

#[derive(Debug, Deserialize)]
pub struct SetArchivedRequest {
    pub archived: bool,
}

#[derive(Debug, Serialize)]
pub struct SetArchivedResponse {
    pub session_id: String,
    pub archived: bool,
}

/// Canonicalize `input` (joined to `root` when relative) and require it to
/// exist and stay inside `root`. Err carries a client-facing message.
pub(crate) fn resolve_worktree_path(root: &Path, input: &str) -> Result<PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("bad working_dir: {e}"))?;
    let joined = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        root.join(input)
    };
    let canon = joined
        .canonicalize()
        .map_err(|_| format!("worktree does not exist: {input}"))?;
    if !canon.starts_with(&root) {
        return Err(format!("worktree path escapes the project: {input}"));
    }
    Ok(canon)
}

fn bad_request(msg: String) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, msg)
}

/// Bind a session to a worktree (N:1) and persist the binding. Shared by
/// `PUT /sessions/:id/worktree` and trusted in-process callers (automations):
/// create worktree → create session → bind, without an HTTP round-trip.
/// The worktree must live inside the session's own project (not necessarily
/// the daemon's main working_dir).
pub(crate) async fn bind_worktree_internal(
    state: &DaemonState,
    id: &str,
    path: &str,
    branch: &str,
) -> Result<BindWorktreeResponse, (StatusCode, String)> {
    // The daemon session must exist (single identity: this id is also the
    // /tools/execute session_id). Resolution spans all project stores.
    let (mgr, session) = state
        .resolve_session(id)
        .await
        .ok_or((StatusCode::NOT_FOUND, format!("no such session: {id}")))?;

    let root = state.session_project_root(&session);
    let canon = resolve_worktree_path(&root, path).map_err(bad_request)?;

    let wt = SessionWorktree {
        path: canon.to_string_lossy().to_string(),
        branch: branch.to_string(),
    };
    state.bind_session_worktree(id, canon);
    mgr.set_metadata(
        id,
        "worktree",
        // A two-field plain struct — serialization cannot fail.
        Some(serde_json::to_value(&wt).expect("SessionWorktree serialization is infallible")),
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(BindWorktreeResponse {
        session_id: id.to_string(),
        worktree: WorktreeRef {
            path: wt.path,
            branch: wt.branch,
        },
    })
}

/// PUT /api/v1/sessions/:id/worktree — bind a session to a worktree (N:1).
pub async fn bind_worktree(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<BindWorktreeRequest>,
) -> Result<Json<BindWorktreeResponse>, (StatusCode, String)> {
    let resp = bind_worktree_internal(&state, &id, &body.path, &body.branch).await?;
    Ok(Json(resp))
}

/// DELETE /api/v1/sessions/:id/worktree — unbind (session returns to its
/// project's main checkout; the on-disk worktree is untouched). Idempotent 204.
pub async fn unbind_worktree(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> StatusCode {
    state.unbind_session_worktree(&id);
    if let Some((mgr, _)) = state.resolve_session(&id).await {
        let _ = mgr.set_metadata(&id, "worktree", None).await;
    }
    StatusCode::NO_CONTENT
}

/// PUT /api/v1/sessions/:id/archive — set/clear the archived flag. Archived
/// sessions are hidden from default list views (client-side filtering).
pub async fn set_archived(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<SetArchivedRequest>,
) -> Result<Json<SetArchivedResponse>, (StatusCode, String)> {
    let (mgr, _session) = state
        .resolve_session(&id)
        .await
        .ok_or((StatusCode::NOT_FOUND, format!("no such session: {id}")))?;
    if body.archived {
        // 归档即不再可见：终止运行中的 `!` 命令并释放 shell 状态。
        state.shell.cleanup(&id).await;
        mgr.archive(&id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    } else {
        mgr.unarchive(&id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    Ok(Json(SetArchivedResponse {
        session_id: id,
        archived: body.archived,
    }))
}

/// Rebuild the in-memory binding map from persisted session metadata. Called
/// once at daemon startup after `load_index` so bindings survive restarts.
/// Spans the main project and every registered project.
pub async fn reconcile_worktree_bindings(state: &DaemonState) {
    let mut managers = vec![state.session_manager.clone()];
    for root in state.projects.registered_roots() {
        managers.push(state.session_manager_for_project(&root).await);
    }
    for mgr in managers {
        match mgr.list().await {
            Ok(sessions) => {
                for info in sessions {
                    if let Some(wt) = info.worktree {
                        state.bind_session_worktree(&info.id, PathBuf::from(wt.path));
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "reconcile_worktree_bindings failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::memory_session::worktree_of;

    #[test]
    fn resolve_accepts_existing_path_inside_root() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join(".worktrees").join("a");
        std::fs::create_dir_all(&wt).unwrap();
        let resolved = resolve_worktree_path(dir.path(), ".worktrees/a").unwrap();
        assert_eq!(resolved, wt.canonicalize().unwrap());
    }

    #[test]
    fn resolve_rejects_escape_and_outside() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_worktree_path(dir.path(), "../outside").is_err());
        assert!(resolve_worktree_path(dir.path(), "/etc").is_err());
    }

    #[test]
    fn resolve_rejects_nonexistent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_worktree_path(dir.path(), ".worktrees/nope").is_err());
    }

    #[test]
    fn worktree_metadata_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = crate::context::memory_session::SessionManager::with_project_root(
            dir.path().to_path_buf(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let s = mgr.create(Some("t")).await.unwrap();
            let wt = SessionWorktree {
                path: "/repo/.worktrees/a".to_string(),
                branch: "a".to_string(),
            };
            assert!(mgr
                .set_metadata(&s.id, "worktree", Some(serde_json::to_value(&wt).unwrap()))
                .await
                .unwrap());
            let loaded = mgr.get(&s.id).await.unwrap();
            assert_eq!(worktree_of(&loaded), Some(wt));

            // Clearing removes the key.
            assert!(mgr.set_metadata(&s.id, "worktree", None).await.unwrap());
            let loaded = mgr.get(&s.id).await.unwrap();
            assert_eq!(worktree_of(&loaded), None);

            // Unknown session → false.
            assert!(!mgr.set_metadata("nope", "k", None).await.unwrap());
        });
    }
}
