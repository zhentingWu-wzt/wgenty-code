//! Needs you inbox handlers (change `needs-you-core`).
//!
//! Read-only list/count over the persistent store. Answering an entry goes
//! through the existing resolve endpoints (`interactions/:id/resolve`,
//! `tools/resolve-permission`), which fall back to the store when the live
//! waiter is gone (see `permissions.rs`).

use super::*;

/// `GET /api/v1/needs-you?status=pending|resolved|all&session_id=…`
#[derive(Debug, serde::Deserialize)]
pub struct ListNeedsYouQuery {
    pub status: Option<String>,
    pub session_id: Option<String>,
}

pub async fn list_needs_you(
    State(state): State<Arc<DaemonState>>,
    Query(query): Query<ListNeedsYouQuery>,
) -> Json<serde_json::Value> {
    let entries = state
        .needs_you_store
        .list(query.status.as_deref(), query.session_id.as_deref());
    Json(serde_json::json!({ "entries": entries }))
}

/// `GET /api/v1/needs-you/count` → `{ "pending": <n> }`
pub async fn needs_you_count(State(state): State<Arc<DaemonState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "pending": state.needs_you_store.count_pending() }))
}
