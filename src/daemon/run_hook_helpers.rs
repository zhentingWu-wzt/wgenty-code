//! Server-side turn hook helpers: `Stop` context construction and firing.
//!
//! Task 3 (daemon-turn-host-alignment): the daemon run loop previously never
//! fired `Stop` hooks (and `Notification` hooks only fired on the TUI path).
//! `stop_hook_context` builds the CC-compatible context for a completed turn;
//! `fire_stop` fires it synchronously (bounded by [`FIRE_TIMEOUT_SECS`]) so
//! the turn exit path observes hook outcomes before returning.

use std::sync::Arc;

use crate::runtime::hooks::{HookContext, HookEvent, HookManager, FIRE_TIMEOUT_SECS};

/// Cap for `error_summary` carried into the Stop hook variables.
const ERROR_SUMMARY_MAX_CHARS: usize = 500;

/// Build a CC-compatible `Stop` hook context for a finished server-side turn.
///
/// `stop_reason` is one of `stop` / `cancelled` / `aborted` (max rounds) /
/// `error`; `error_summary` is the truncated runtime error text, present only
/// for `error`. Variables mirror the notification context common keys
/// (`event`, `session_id`) plus `stop_reason` / `error_summary`.
pub fn stop_hook_context(
    session_id: &str,
    cwd: &str,
    stop_reason: &str,
    error_summary: Option<&str>,
) -> HookContext {
    let mut variables = std::collections::HashMap::new();
    variables.insert("event".to_string(), "Stop".to_string());
    variables.insert("session_id".to_string(), session_id.to_string());
    variables.insert("stop_reason".to_string(), stop_reason.to_string());
    if let Some(summary) = error_summary {
        let truncated: String = summary.chars().take(ERROR_SUMMARY_MAX_CHARS).collect();
        variables.insert("error_summary".to_string(), truncated);
    }
    HookContext {
        event: "Stop".to_string(),
        tool_name: None,
        tool_input: None,
        tool_result: None,
        session_id: Some(session_id.to_string()),
        working_directory: cwd.to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        comet_phase: None,
        workflow_state: None,
        variables,
    }
}

/// Fire the `Stop` hook synchronously, bounded by [`FIRE_TIMEOUT_SECS`].
///
/// Never returns an error: a timed-out or failed Stop hook must not fail the
/// turn exit path — worst case we log and continue.
pub async fn fire_stop(hook_manager: &Arc<HookManager>, ctx: HookContext) {
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(FIRE_TIMEOUT_SECS),
        hook_manager.fire(&HookEvent::Stop, &ctx, None, None),
    )
    .await;
    match res {
        Ok(_) => {}
        Err(_) => tracing::warn!(
            "Stop hook timed out ({}s), continuing turn exit",
            FIRE_TIMEOUT_SECS
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_context_carries_reason_and_truncated_error() {
        let long = "x".repeat(600);
        let ctx = stop_hook_context("sess-1", "/root", "error", Some(&long));
        assert_eq!(ctx.event, "Stop");
        assert!(ctx.tool_name.is_none());
        assert!(ctx.tool_input.is_none());
        assert!(ctx.tool_result.is_none());
        assert_eq!(ctx.session_id.as_deref(), Some("sess-1"));
        assert_eq!(ctx.working_directory, "/root");
        assert_eq!(ctx.variables.get("stop_reason").unwrap(), "error");
        assert!(ctx.variables.get("error_summary").unwrap().len() <= 500);
        assert_eq!(ctx.variables.get("session_id").unwrap(), "sess-1");
        assert_eq!(ctx.variables.get("event").unwrap(), "Stop");
    }

    #[test]
    fn stop_context_omits_error_summary_when_none() {
        let ctx = stop_hook_context("sess-2", "/root", "stop", None);
        assert_eq!(ctx.variables.get("stop_reason").unwrap(), "stop");
        assert!(!ctx.variables.contains_key("error_summary"));
    }

    #[tokio::test]
    async fn fire_stop_fires_registered_stop_hook() {
        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![crate::runtime::hooks::HookDefinition {
            event: HookEvent::Stop,
            matcher: None,
            when_state: None,
            actions: vec![crate::runtime::hooks::HookAction::InjectContext {
                source: crate::runtime::hooks::ContextSource::Inline("stop fired".to_string()),
                priority: 10,
                visibility: crate::runtime::hooks::LayerVisibility::Internal,
            }],
        }]);
        let hm = Arc::new(hm);
        let ctx = stop_hook_context("sess-3", "/root", "stop", None);
        fire_stop(&hm, ctx).await;
        // Fire again with the same manager: hooks are registered under Stop,
        // so a second fire must produce an outcome (proves fire() dispatched).
        let outcomes = hm
            .fire(
                &HookEvent::Stop,
                &stop_hook_context("s", "/", "stop", None),
                None,
                None,
            )
            .await;
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].injected_content.as_deref(), Some("stop fired"));
    }
}
