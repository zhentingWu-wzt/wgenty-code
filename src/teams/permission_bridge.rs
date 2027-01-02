//! Session-scoped bridge for subagent policy `Ask` escalations.
//!
//! Waiters block on oneshot channels with a timeout (fail closed → deny).
//! The root TUI/daemon drains [`PermissionBridge::pending`] and calls
//! [`PermissionBridge::resolve`] after the user chooses Allow once / Always / Deny.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

use crate::teams::needs_you_sink::{
    command_summary, truncate_chars, NeedsYouEntry, NeedsYouKind, NeedsYouStatus,
    SharedNeedsYouSink,
};

/// Structured approval payload for policy Ask escalations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StructuredApproval {
    pub request_id: String,
    pub from: String,
    /// Owning root session id. Root-tool asks leave this `None` (`from` IS the
    /// session id); subagent asks set it because `from` is the child agent id
    /// and UIs must route the prompt to the root conversation.
    #[serde(default)]
    pub root_session_id: Option<String>,
    pub kind: String,
    pub tool: String,
    pub policy_reason: String,
    pub session_rule: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub risk: Option<String>,
    #[serde(default)]
    pub human_summary: String,
}

impl StructuredApproval {
    pub fn policy_ask(
        request_id: impl Into<String>,
        from: impl Into<String>,
        tool: impl Into<String>,
        policy_reason: impl Into<String>,
        session_rule: impl Into<String>,
    ) -> Self {
        let tool = tool.into();
        let policy_reason = policy_reason.into();
        let human_summary = format!("{tool}: {policy_reason}");
        Self {
            request_id: request_id.into(),
            from: from.into(),
            root_session_id: None,
            kind: "policy_ask".to_string(),
            tool,
            policy_reason,
            session_rule: session_rule.into(),
            paths: Vec::new(),
            command: None,
            risk: None,
            human_summary,
        }
    }

    /// Session a UI should attribute this approval to: the owning root
    /// session when known (subagent asks), else `from` (root-tool asks use the
    /// session id directly).
    pub fn session_id(&self) -> &str {
        self.root_session_id.as_deref().unwrap_or(&self.from)
    }
}

impl StructuredApproval {
    /// Fill the display fields (`command` / `paths`) from the raw tool-arguments
    /// JSON, so approval consumers that have no live prompt (Needs you inbox, IM
    /// cards) can show *what* is being approved.
    ///
    /// Adapters avoid guessing from `session_rule` prefixes: Propose rules are
    /// `propose:{tool}:{digest}` and carry no argument text at all.
    pub fn describe_args(&mut self, tool: &str, args: &serde_json::Value) {
        let arg = |key: &str| -> Option<String> {
            args.get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        match tool {
            "run_shell_command" | "start_shell_session" | "background" => {
                self.command = self.command.take().or_else(|| arg("command"));
            }
            "write_stdin" => {
                self.command = self.command.take().or_else(|| arg("chars"));
            }
            "file_write" | "file_edit" | "apply_patch" if self.paths.is_empty() => {
                for key in ["path", "file_path"] {
                    if let Some(path) = arg(key) {
                        if !self.paths.contains(&path) {
                            self.paths.push(path);
                        }
                    }
                }
                if let Some(targets) = args.get("targets").and_then(|v| v.as_array()) {
                    for target in targets {
                        if let Some(path) = target
                            .get("path")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                        {
                            if !self.paths.contains(&path) {
                                self.paths.push(path);
                            }
                        }
                    }
                }
            }
            "git_operations" if self.command.is_none() => {
                let op = arg("operation");
                let rest = args
                    .get("args")
                    .and_then(|v| v.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let summary = match (op, rest.is_empty()) {
                    (Some(op), true) => Some(format!("git {op}")),
                    (Some(op), false) => Some(format!("git {op} {rest}")),
                    (None, false) => Some(format!("git {rest}")),
                    (None, true) => None,
                };
                if let Some(summary) = summary {
                    self.command = Some(summary);
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
struct PendingEntry {
    approval: StructuredApproval,
    tx: oneshot::Sender<bool>,
}

/// Outcome of resolving a pending approval (design §4: duplicate answers get
/// a distinguishable signal instead of a bare "not found").
///
/// Mirrors [`crate::daemon::interaction_bridge::ResolveOutcome`] but lives in
/// the teams layer on purpose — PermissionBridge must not depend on daemon
/// types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionResolveOutcome {
    /// Waiter found and answered.
    Resolved,
    /// Same request resolved before; carries the FIRST approved value so the
    /// 409 response can show the standing resolution. A duplicate answer must
    /// never overwrite the first decision or trigger side effects again.
    AlreadyResolved(bool),
    /// Never existed (or waiter cleaned up without resolve).
    Unknown,
}

/// Cap on remembered resolutions; eviction at cap is fine — a duplicate
/// answer long after the fact degrades to 404 (client stops retrying anyway).
const RESOLVED_CAP: usize = 256;

/// In-memory approval bridge shared by subagents and the root UI.
///
/// std Mutex (not tokio): every critical section is a single HashMap op never
/// held across `.await`, and a sync lock lets the waiter drop guard clean up
/// reliably from `Drop` (no runtime handle needed).
#[derive(Default)]
pub struct PermissionBridge {
    inner: Mutex<HashMap<String, PendingEntry>>,
    /// (request_id, first approved) of past resolutions, FIFO for eviction.
    resolved: Mutex<VecDeque<(String, bool)>>,
    default_timeout: Duration,
    /// Optional persistent Needs you inbox (change `needs-you-core`). Set by
    /// the daemon via [`Self::with_sink`]; `teams/` only knows the trait.
    sink: Option<SharedNeedsYouSink>,
}

impl PermissionBridge {
    pub fn new(default_timeout: Duration) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            resolved: Mutex::new(VecDeque::new()),
            default_timeout,
            sink: None,
        }
    }

    pub fn with_timeout_secs(secs: u64) -> Self {
        Self::new(Duration::from_secs(secs.max(1)))
    }

    /// Route lifecycle transitions to the persistent Needs you inbox.
    pub fn with_sink(mut self, sink: SharedNeedsYouSink) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Register a pending approval and wait until resolved or timeout.
    ///
    /// Returns `true` if approved, `false` on deny or timeout (fail closed).
    pub async fn request(&self, approval: StructuredApproval) -> bool {
        self.request_with_timeout(approval, self.default_timeout)
            .await
    }

    /// Register a pending approval (fail closed on timeout, deny, or drop).
    ///
    /// Returns `true` if approved, `false` on deny or timeout (fail closed).
    pub async fn request_with_timeout(
        &self,
        approval: StructuredApproval,
        timeout: Duration,
    ) -> bool {
        let (request_id, approval_for_events, rx) = self.enqueue(approval).await;
        let mut guard = WaiterGuard::new(self, &request_id, &approval_for_events);
        let result = tokio::time::timeout(timeout, rx).await;
        let approved = match result {
            Ok(Ok(approved)) => approved,
            Ok(Err(_)) => false, // sender dropped
            Err(_) => false,     // timeout → deny
        };
        // Normal path: `finish` removes the entry and publishes the resolved
        // trace, so the guard must not repeat it.
        guard.disarm();
        self.finish(&request_id, &approval_for_events, approved)
            .await
    }

    /// Register a pending approval and wait with no deadline.
    ///
    /// Used by root server loops where the human decides when to answer.
    /// Returns `false` if the sender is dropped without resolving (fail closed).
    /// If this future is itself dropped while suspended (e.g. a run cancelled
    /// under a `select!`), the drop guard removes the pending entry and
    /// publishes the resolved trace, so no phantom approval leaks.
    pub async fn request_indefinite(&self, approval: StructuredApproval) -> bool {
        let (request_id, approval_for_events, rx) = self.enqueue(approval).await;
        let mut guard = WaiterGuard::new(self, &request_id, &approval_for_events);
        let approved = rx.await.unwrap_or(false); // sender dropped → deny
        guard.disarm();
        self.finish(&request_id, &approval_for_events, approved)
            .await
    }

    /// Shared body: insert the waiter into `inner` and publish the pending
    /// trace event. Returns the request id, an approval copy for the resolved
    /// trace, and the oneshot receiver.
    ///
    /// The approval copy is needed because `resolve()` removes the entry
    /// itself, so the waiter can't read the approval back after wake-up.
    async fn enqueue(
        &self,
        approval: StructuredApproval,
    ) -> (String, StructuredApproval, oneshot::Receiver<bool>) {
        let request_id = approval.request_id.clone();
        let approval_for_events = approval.clone();
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.inner.lock().expect("permission bridge lock poisoned");
            // Replace any stale waiter with the same id.
            guard.insert(request_id.clone(), PendingEntry { approval, tx });
        }
        if let Some(sink) = &self.sink {
            sink.on_pending(permission_entry(&approval_for_events));
        }

        // Notify SSE subscribers (TUI / web) that a permission prompt is ready,
        // so they don't have to poll /tools/pending-permissions. Use `from` as
        // the session hint; the live stream is global anyway.
        let pending_ev = crate::teams::trace_sink::TraceEvent::permission(
            &approval_for_events,
            approval_for_events.session_id(),
            false,
        );
        let _ = crate::teams::trace_sink::trace_hub().send(pending_ev);

        (request_id, approval_for_events, rx)
    }

    /// Shared cleanup: remove the entry and publish the resolved trace event
    /// (approved / denied / timed out) so the UI can dismiss a prompt answered
    /// elsewhere or expired. `resolve()` may have already removed the entry —
    /// remove is a no-op on a missing key.
    async fn finish(
        &self,
        request_id: &str,
        approval: &StructuredApproval,
        approved: bool,
    ) -> bool {
        self.inner
            .lock()
            .expect("permission bridge lock poisoned")
            .remove(request_id);

        let resolved_ev =
            crate::teams::trace_sink::TraceEvent::permission(approval, approval.session_id(), true);
        let _ = crate::teams::trace_sink::trace_hub().send(resolved_ev);

        approved
    }

    /// Snapshot of pending approvals for the root UI.
    pub async fn pending(&self) -> Vec<StructuredApproval> {
        self.inner
            .lock()
            .expect("permission bridge lock poisoned")
            .values()
            .map(|e| e.approval.clone())
            .collect()
    }

    /// Resolve a pending request. Distinguishes first resolve from a
    /// duplicate (409 semantics at the HTTP layer) and from unknown ids.
    ///
    /// Removes the entry and signals its oneshot. The resolved trace event is
    /// published by the waiter in `finish` (which holds an approval copy for
    /// exactly this purpose), so resolution emits exactly one event regardless
    /// of path (explicit resolve, timeout, or drop).
    ///
    /// Only a successful first delivery is remembered; the first decision can
    /// never be overwritten by a later duplicate answer.
    pub async fn resolve(&self, request_id: &str, approved: bool) -> PermissionResolveOutcome {
        let entry = self
            .inner
            .lock()
            .expect("permission bridge lock poisoned")
            .remove(request_id);
        match entry {
            Some(entry) => {
                let delivered = entry.tx.send(approved).is_ok();
                if delivered {
                    if let Some(sink) = &self.sink {
                        sink.on_resolved(request_id, &serde_json::json!({ "approved": approved }));
                    }
                    let mut resolved = self.resolved.lock().expect("resolved lock poisoned");
                    if resolved.len() == RESOLVED_CAP {
                        resolved.pop_front();
                    }
                    resolved.push_back((request_id.to_string(), approved));
                    PermissionResolveOutcome::Resolved
                } else {
                    // Waiter dropped (run cancelled) — treat as unknown.
                    PermissionResolveOutcome::Unknown
                }
            }
            None => {
                let resolved = self.resolved.lock().expect("resolved lock poisoned");
                match resolved.iter().find(|(id, _)| id == request_id) {
                    Some((_, first_approved)) => {
                        PermissionResolveOutcome::AlreadyResolved(*first_approved)
                    }
                    None => PermissionResolveOutcome::Unknown,
                }
            }
        }
    }
}

/// Self-cleanup for a waiter dropped before finishing. Held across the rx
/// await in `request_with_timeout` / `request_indefinite`; if the future is
/// dropped while suspended (e.g. a run cancelled under a `select!`), `Drop`
/// removes the still-pending entry and publishes the resolved trace event so
/// `GET /tools/pending-permissions` never shows a phantom prompt. The normal
/// completion path disarms the guard before `finish` runs, so the resolved
/// event is published exactly once. If `resolve()` already removed the entry,
/// `Drop` finds nothing and stays silent (no double-publish).
struct WaiterGuard<'a> {
    bridge: &'a PermissionBridge,
    request_id: String,
    approval: StructuredApproval,
    armed: bool,
}

impl<'a> WaiterGuard<'a> {
    fn new(bridge: &'a PermissionBridge, request_id: &str, approval: &StructuredApproval) -> Self {
        Self {
            bridge,
            request_id: request_id.to_string(),
            approval: approval.clone(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let removed = self
            .bridge
            .inner
            .lock()
            .expect("permission bridge lock poisoned")
            .remove(&self.request_id)
            .is_some();
        if removed {
            // Mirror `finish`'s resolved event exactly — the trace model has
            // no distinct "cancelled" outcome, and clients parse this shape.
            let resolved_ev = crate::teams::trace_sink::TraceEvent::permission(
                &self.approval,
                self.approval.session_id(),
                true,
            );
            let _ = crate::teams::trace_sink::trace_hub().send(resolved_ev);
        }
    }
}

/// Shared handle type used across root + children.
pub type SharedPermissionBridge = Arc<PermissionBridge>;

/// One-line human summary for an approval: `tool: reason` plus the concrete
/// command / paths when known, so a consumer without a live prompt shows what
/// is actually being approved.
pub fn summarize_approval(approval: &StructuredApproval) -> String {
    let mut out = format!("{}: {}", approval.tool, approval.policy_reason);
    if let Some(command) = approval
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(" [{}]", truncate_chars(command, 120)));
    } else if !approval.paths.is_empty() {
        let joined = approval.paths.join(", ");
        out.push_str(&format!(" [{}]", truncate_chars(&joined, 120)));
    }
    out
}

/// Build the Needs you inbox entry for a policy `Ask` approval.
///
/// `payload` is the full `StructuredApproval` with `command` truncated to
/// [`COMMAND_SUMMARY_MAX_CHARS`] chars (design D6) — the live prompt shows
/// the whole command, the inbox only needs a summary. `project` is left
/// empty: the approval carries only the child agent name in `from`.
pub(crate) fn permission_entry(approval: &StructuredApproval) -> NeedsYouEntry {
    let mut payload = serde_json::to_value(approval)
        .unwrap_or_else(|_| serde_json::json!({ "tool": approval.tool }));
    if let Some(command) = approval.command.as_deref() {
        payload["command"] = serde_json::Value::String(command_summary(command));
    }
    NeedsYouEntry {
        id: approval.request_id.clone(),
        kind: NeedsYouKind::Permission,
        session_id: approval.session_id().to_string(),
        project: String::new(),
        summary: approval.human_summary.clone(),
        payload,
        status: NeedsYouStatus::Pending,
        created_at: chrono::Utc::now(),
        resolved_at: None,
        resolution: None,
        delivered_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teams::needs_you_sink::{NeedsYouSink, COMMAND_SUMMARY_MAX_CHARS};

    fn sample(id: &str) -> StructuredApproval {
        StructuredApproval::policy_ask(
            id,
            "child-a",
            "file_write",
            "outside workspace",
            "path:/tmp/x",
        )
    }

    #[tokio::test]
    async fn approve_resolves_waiter() {
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let req = sample("r1");
        let bridge_wait = Arc::clone(&bridge);
        let wait = tokio::spawn(async move { bridge_wait.request(req).await });
        // Wait until the request is registered.
        for _ in 0..50 {
            if bridge.pending().await.iter().any(|p| p.request_id == "r1") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            bridge.pending().await.iter().any(|p| p.request_id == "r1"),
            "request should be pending"
        );
        assert!(matches!(
            bridge.resolve("r1", true).await,
            PermissionResolveOutcome::Resolved
        ));
        assert!(wait.await.expect("join"));
        assert!(bridge.pending().await.is_empty());
    }

    #[tokio::test]
    async fn timeout_denies() {
        let bridge = PermissionBridge::new(Duration::from_millis(30));
        let approved = bridge.request(sample("r2")).await;
        assert!(!approved);
        assert!(bridge.pending().await.is_empty());
    }

    #[tokio::test]
    async fn indefinite_waits_until_resolved() {
        let bridge = Arc::new(PermissionBridge::with_timeout_secs(1)); // timeout 与此路径无关
        let approval = StructuredApproval::policy_ask(
            "r1".to_string(),
            "sess".to_string(),
            "file_edit".to_string(),
            "reason".to_string(),
            "path:/x".to_string(),
        );
        let other = Arc::clone(&bridge);
        let waiter = tokio::spawn(async move { other.request_indefinite(approval).await });
        // 等 pending 注册后 resolve；不应在 1s 默认超时时返回
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(!waiter.is_finished()); // 超过了 default_timeout 仍在挂起
        let pending = bridge.pending().await;
        assert!(matches!(
            bridge.resolve(&pending[0].request_id, true).await,
            PermissionResolveOutcome::Resolved
        ));
        assert!(waiter.await.expect("join"));
    }

    #[tokio::test]
    async fn deny_resolves_false() {
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let bridge_wait = Arc::clone(&bridge);
        let wait = tokio::spawn(async move { bridge_wait.request(sample("r3")).await });
        for _ in 0..50 {
            if bridge.pending().await.iter().any(|p| p.request_id == "r3") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(matches!(
            bridge.resolve("r3", false).await,
            PermissionResolveOutcome::Resolved
        ));
        assert!(!wait.await.expect("join"));
    }

    #[tokio::test]
    async fn duplicate_subagent_permission_resolve_conflicts() {
        // First resolve delivers and reports Resolved; a duplicate answer
        // reports AlreadyResolved carrying the FIRST decision (it must not
        // overwrite or re-deliver); an unknown id reports Unknown.
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let bridge_wait = Arc::clone(&bridge);
        let wait = tokio::spawn(async move { bridge_wait.request(sample("dup1")).await });
        for _ in 0..50 {
            if bridge
                .pending()
                .await
                .iter()
                .any(|p| p.request_id == "dup1")
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        assert!(matches!(
            bridge.resolve("dup1", true).await,
            PermissionResolveOutcome::Resolved
        ));
        assert!(wait.await.expect("join"), "first decision was approve");

        // Duplicate with a DIFFERENT answer: first resolution stands.
        assert!(matches!(
            bridge.resolve("dup1", false).await,
            PermissionResolveOutcome::AlreadyResolved(true)
        ));
        assert!(matches!(
            bridge.resolve("never-existed", true).await,
            PermissionResolveOutcome::Unknown
        ));
    }

    #[tokio::test]
    async fn dropped_indefinite_waiter_cleans_up_pending() {
        // Regression: a run cancelled while suspended in `request_indefinite`
        // (the future dropped by a select!) must not leak a phantom pending
        // approval; the drop guard removes the entry and publishes the
        // resolved trace event.
        let bridge = Arc::new(PermissionBridge::with_timeout_secs(5));
        let mut trace_rx = crate::teams::trace_sink::trace_hub_subscribe();
        let bridge_wait = Arc::clone(&bridge);
        let wait = tokio::spawn(async move { bridge_wait.request_indefinite(sample("r4")).await });
        for _ in 0..50 {
            if bridge.pending().await.iter().any(|p| p.request_id == "r4") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            bridge.pending().await.iter().any(|p| p.request_id == "r4"),
            "request should be pending"
        );

        // Simulate run cancellation: abort drops the suspended future.
        wait.abort();
        let _ = wait.await;

        // No phantom entry, and the id is gone for good.
        assert!(
            bridge.pending().await.is_empty(),
            "dropped waiter must not leak a pending approval"
        );
        assert!(matches!(
            bridge.resolve("r4", true).await,
            PermissionResolveOutcome::Unknown
        ));

        // A resolved trace event was published for the dropped request
        // (drain past the pending event published at enqueue time).
        let mut saw_resolved = false;
        while let Ok(ev) = trace_rx.try_recv() {
            if ev.node_id == "permission:r4"
                && ev.kind == crate::teams::trace_sink::TraceEventKind::PermissionResolved
            {
                saw_resolved = true;
            }
        }
        assert!(saw_resolved, "drop guard must publish the resolved trace");
    }

    // ── Needs you sink (change needs-you-core) ─────────────────────────────

    /// Records every sink callback in order for assertions.
    #[derive(Default)]
    struct RecordingSink {
        pending: std::sync::Mutex<Vec<NeedsYouEntry>>,
        resolved: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
        pruned: std::sync::Mutex<Vec<String>>,
    }

    impl NeedsYouSink for RecordingSink {
        fn on_pending(&self, entry: NeedsYouEntry) {
            self.pending.lock().unwrap().push(entry);
        }

        fn on_resolved(&self, id: &str, resolution: &serde_json::Value) {
            self.resolved
                .lock()
                .unwrap()
                .push((id.to_string(), resolution.clone()));
        }

        fn on_pruned(&self, id: &str) {
            self.pruned.lock().unwrap().push(id.to_string());
        }
    }

    impl RecordingSink {
        fn pending_ids(&self) -> Vec<String> {
            self.pending
                .lock()
                .unwrap()
                .iter()
                .map(|e| e.id.clone())
                .collect()
        }

        fn resolved_ids(&self) -> Vec<String> {
            self.resolved
                .lock()
                .unwrap()
                .iter()
                .map(|(id, _)| id.clone())
                .collect()
        }
    }

    #[test]
    fn permission_entry_truncates_command_and_keeps_summary() {
        let long_cmd = "x".repeat(COMMAND_SUMMARY_MAX_CHARS + 50);
        let approval = StructuredApproval {
            command: Some(long_cmd.clone()),
            human_summary: "file_write: outside workspace".into(),
            ..sample("pe-1")
        };
        let entry = permission_entry(&approval);
        assert_eq!(entry.kind, NeedsYouKind::Permission);
        assert_eq!(entry.summary, "file_write: outside workspace");
        assert_eq!(entry.id, "pe-1");
        let stored_cmd = entry.payload["command"].as_str().unwrap();
        assert_eq!(stored_cmd.chars().count(), COMMAND_SUMMARY_MAX_CHARS);
        assert_ne!(stored_cmd, long_cmd.as_str());
        // Everything else needed to render the prompt is preserved.
        assert_eq!(entry.payload["tool"], "file_write");
        assert_eq!(entry.payload["policy_reason"], "outside workspace");
    }

    #[tokio::test]
    async fn sink_receives_pending_once_and_resolved_once() {
        let sink = Arc::new(RecordingSink::default());
        let bridge = PermissionBridge::new(Duration::from_secs(5)).with_sink(sink.clone());
        let bridge = Arc::new(bridge);
        let other = Arc::clone(&bridge);
        let wait = tokio::spawn(async move { other.request(sample("sink-1")).await });
        for _ in 0..50 {
            if bridge
                .pending()
                .await
                .iter()
                .any(|p| p.request_id == "sink-1")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(sink.pending_ids(), vec!["sink-1".to_string()]);
        assert!(sink.resolved_ids().is_empty(), "not resolved yet");

        assert!(matches!(
            bridge.resolve("sink-1", true).await,
            PermissionResolveOutcome::Resolved
        ));
        assert!(wait.await.expect("join"));
        assert_eq!(sink.resolved_ids(), vec!["sink-1".to_string()]);
        let resolution = sink.resolved.lock().unwrap()[0].1.clone();
        assert_eq!(resolution["approved"], true);

        // Duplicate resolve must NOT fire on_resolved again.
        assert!(matches!(
            bridge.resolve("sink-1", false).await,
            PermissionResolveOutcome::AlreadyResolved(true)
        ));
        assert_eq!(sink.resolved.lock().unwrap().len(), 1);
        // And no second pending entry either.
        assert_eq!(sink.pending.lock().unwrap().len(), 1);
    }

    #[test]
    fn describe_args_extracts_command_and_paths_for_display() {
        let mut approval = StructuredApproval::policy_ask(
            "r1",
            "s1",
            "run_shell_command",
            "propose mode: run_shell_command is not read-only and needs approval",
            "propose:run_shell_command:abcdef0123456789",
        );
        assert!(approval.command.is_none());
        approval.describe_args(
            "run_shell_command",
            &serde_json::json!({ "command": "ls -la" }),
        );
        assert_eq!(approval.command.as_deref(), Some("ls -la"));
        let summary = summarize_approval(&approval);
        assert!(summary.contains("ls -la"), "summary: {summary}");

        let mut write = StructuredApproval::policy_ask(
            "r2",
            "s1",
            "file_write",
            "propose mode: file_write is not read-only and needs approval",
            "propose:file_write:abcdef0123456789",
        );
        write.describe_args("file_write", &serde_json::json!({ "path": "src/a.rs" }));
        assert_eq!(write.paths, vec!["src/a.rs".to_string()]);
        assert!(summarize_approval(&write).contains("src/a.rs"));

        let mut git = StructuredApproval::policy_ask(
            "r3",
            "s1",
            "git_operations",
            "propose mode: git_operations is not read-only and needs approval",
            "propose:git_operations:abcdef0123456789",
        );
        git.describe_args(
            "git_operations",
            &serde_json::json!({ "operation": "commit", "args": ["-m", "hi"] }),
        );
        assert_eq!(git.command.as_deref(), Some("git commit -m hi"));

        // known field set does not overwrite an existing command
        let mut prefilled =
            StructuredApproval::policy_ask("r4", "s1", "run_shell_command", "r", "x");
        prefilled.command = Some("from-rule".into());
        prefilled.describe_args("run_shell_command", &serde_json::json!({ "command": "ls" }));
        assert_eq!(prefilled.command.as_deref(), Some("from-rule"));
    }

    #[tokio::test]
    async fn timeout_denies_without_resolving_the_inbox_entry() {
        // Spec (subagent-tool-permissions): a bridge timeout denies the tool
        // call but the inbox entry SHALL remain pending.
        let sink = Arc::new(RecordingSink::default());
        let bridge = PermissionBridge::new(Duration::from_millis(80)).with_sink(sink.clone());
        let approved = bridge.request(sample("timeout-1")).await;
        assert!(!approved, "timeout fails closed");
        assert_eq!(sink.pending_ids(), vec!["timeout-1".to_string()]);
        assert!(
            sink.resolved_ids().is_empty(),
            "timeout must not resolve the entry"
        );
    }
}
