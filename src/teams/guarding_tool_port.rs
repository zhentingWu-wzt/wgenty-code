//! GuardingToolPort — unified permission pipeline for subagents.
//!
//! Pipeline: allowed_tools → policy validate → Ask resolve → guardian → execute.

use crate::agent::runtime::ports::{ToolPort, ToolRequest, ToolResponse};
use crate::agent::{AgentExecutionContext, ToolContext, ToolInvocationId};
use crate::api::ToolDefinition;
use crate::config::{RootPermissionMode, SubagentAskStrategy, TimeoutDecision};
use crate::permissions::policy::{PermissionRequest, PolicyDecision, ToolPermissionPolicy};
use crate::permissions::ProposeApprovalCache;
use crate::runtime::guardian::Guardian;
use crate::teams::mailbox::TeamMessage;
use crate::teams::permission_bridge::{PermissionBridge, StructuredApproval};
use crate::tools::executor::validate_tool_call_shared;
use crate::tools::ToolRegistry;
use async_trait::async_trait;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::RwLock;
use uuid::Uuid;

/// Permission knobs passed into a subagent loop.
#[derive(Clone)]
pub struct SubagentPermissionContext {
    pub policy: ToolPermissionPolicy,
    pub session_rules: Arc<RwLock<HashSet<String>>>,
    pub bridge: Option<Arc<PermissionBridge>>,
    pub ask_strategy: SubagentAskStrategy,
    pub approval_timeout_secs: u64,
    pub timeout_decision: TimeoutDecision,
    pub guardian: Guardian,
    pub agent_id: String,
    /// Root session shared with all descendants; never the child's agent id.
    pub root_session_id: String,
    /// Canonicalized by `ProposeScope`; explicit `workdir` takes precedence.
    pub session_root: PathBuf,
    /// Root agent's runtime permission mode, mirrored from the TUI so subagents
    /// can short-circuit policy `Ask` (Yolo/AcceptEdits) without blocking on
    /// the approval bridge. Defaults to `Normal` (escalate/deny per ask_strategy).
    pub root_mode: RootPermissionMode,
    /// Sandbox effective mode for this subagent (includes Plan). Used when
    /// building ToolContext for shell tools.
    pub effective_mode: crate::sandbox::EffectiveMode,
    /// Shared denial reasons for finish summary.
    pub denial_log: Arc<Mutex<Vec<String>>>,
    /// Shared permission lifecycle events for progress/action_log.
    ///
    /// Each entry is `(kind, detail)` where kind is one of
    /// `permission_denied`, `approval_requested`, `approval_resolved`.
    pub event_log: Arc<Mutex<Vec<(String, String)>>>,
    /// Propose-mode approvals shared with the root port (design D6): the same
    /// `Arc<ProposeApprovalCache>` the daemon holds, threaded through
    /// `TaskTool` so a root-approved identical call is not re-asked by
    /// subagents of the same daemon. Headless callers get a private cache.
    pub propose_cache: Arc<crate::permissions::ProposeApprovalCache>,
}

/// Permission state captured from the caller of a headless subagent.
///
/// Optional handles preserve the old standalone/headless construction defaults
/// when absent. Daemon-created RLM and RunScript children receive the same
/// shared handles as `TaskTool` children.
#[derive(Clone, Default)]
pub struct SubagentPermissionSeed {
    pub root_session_id: Option<String>,
    /// Canonical session root the caller was executing under. Fallback
    /// re-dispatch must restore THIS, not the daemon's global working dir,
    /// or the Propose cache scope would drift across projects (verify CRITICAL 2).
    pub session_root: Option<PathBuf>,
    pub root_mode: RootPermissionMode,
    pub effective_mode: crate::sandbox::EffectiveMode,
    pub bridge: Option<Arc<PermissionBridge>>,
    pub session_rules: Option<Arc<RwLock<HashSet<String>>>>,
    pub propose_cache: Option<Arc<ProposeApprovalCache>>,
}

impl SubagentPermissionContext {
    /// Headless defaults: Ask fails closed (no bridge).
    pub fn headless(workspace: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        let workspace = workspace.into();
        let agent_id = agent_id.into();
        Self {
            policy: ToolPermissionPolicy::new(workspace.clone()),
            session_rules: Arc::new(RwLock::new(HashSet::new())),
            bridge: None,
            ask_strategy: SubagentAskStrategy::EscalateToUser,
            approval_timeout_secs: 60,
            timeout_decision: TimeoutDecision::Deny,
            guardian: Guardian::default(),
            root_session_id: agent_id.clone(),
            session_root: workspace,
            agent_id,
            root_mode: RootPermissionMode::Normal,
            effective_mode: crate::sandbox::EffectiveMode::Normal,
            denial_log: Arc::new(Mutex::new(Vec::new())),
            event_log: Arc::new(Mutex::new(Vec::new())),
            propose_cache: Arc::new(crate::permissions::ProposeApprovalCache::new()),
        }
    }

    /// Construct a headless child from a caller permission snapshot.
    pub fn headless_with_seed(
        workspace: impl Into<PathBuf>,
        agent_id: impl Into<String>,
        seed: SubagentPermissionSeed,
    ) -> Self {
        let mut context = Self::headless(workspace, agent_id)
            .with_inherited_mode(seed.root_mode, seed.effective_mode);
        if let Some(bridge) = seed.bridge {
            context = context.with_bridge(bridge);
        }
        if let Some(rules) = seed.session_rules {
            context = context.with_session_rules(rules);
        }
        if let Some(cache) = seed.propose_cache {
            context = context.with_propose_cache(cache);
        }
        if let Some(root_session_id) = seed.root_session_id {
            context.root_session_id = root_session_id;
        }
        if let Some(root) = seed.session_root {
            context.session_root = root;
        }
        context
    }

    pub fn with_inherited_mode(
        mut self,
        root_mode: RootPermissionMode,
        effective_mode: crate::sandbox::EffectiveMode,
    ) -> Self {
        self.root_mode = root_mode;
        self.effective_mode = effective_mode;
        self
    }

    pub fn with_bridge(mut self, bridge: Arc<PermissionBridge>) -> Self {
        self.bridge = Some(bridge);
        self
    }

    pub fn with_session_rules(mut self, rules: Arc<RwLock<HashSet<String>>>) -> Self {
        self.session_rules = rules;
        self
    }

    pub fn with_propose_cache(mut self, cache: Arc<ProposeApprovalCache>) -> Self {
        self.propose_cache = cache;
        self
    }

    /// Capture the inheritable portion for a model-fallback re-dispatch.
    pub fn permission_seed(&self) -> SubagentPermissionSeed {
        SubagentPermissionSeed {
            root_session_id: Some(self.root_session_id.clone()),
            session_root: Some(self.session_root.clone()),
            root_mode: self.root_mode,
            effective_mode: self.effective_mode,
            bridge: self.bridge.clone(),
            session_rules: Some(Arc::clone(&self.session_rules)),
            propose_cache: Some(Arc::clone(&self.propose_cache)),
        }
    }

    /// The session root a fallback child must execute under: the captured
    /// seed root when present, else `fallback` (the daemon global cwd).
    pub fn seed_or_workdir(seed: &SubagentPermissionSeed, fallback: &Path) -> PathBuf {
        seed.session_root
            .clone()
            .unwrap_or_else(|| fallback.to_path_buf())
    }
}

/// Resolve `agent.subagent.permission_mode` over the root session's mode.
///
/// A concrete, valid mode string replaces BOTH the root and effective mode
/// (spec: Optional mode override, bidirectional). `None`, or an unparseable
/// string, follows the root session (verify CRITICAL 4). Shared by TaskTool,
/// RLM and RunScript so the override semantics stay identical.
pub fn resolve_subagent_mode_override(
    override_mode: Option<&str>,
    root_mode: RootPermissionMode,
    effective_mode: crate::sandbox::EffectiveMode,
) -> (RootPermissionMode, crate::sandbox::EffectiveMode) {
    let Some(mode_str) = override_mode else {
        return (root_mode, effective_mode);
    };
    match serde_json::from_value::<RootPermissionMode>(serde_json::Value::String(
        mode_str.to_string(),
    )) {
        Ok(mode) => (
            mode,
            crate::sandbox::EffectiveMode::from_root_permission_mode(mode),
        ),
        Err(_) => {
            tracing::warn!(
                mode = %mode_str,
                "agent.subagent.permission_mode is not a valid mode; following root session"
            );
            (root_mode, effective_mode)
        }
    }
}

/// Format a one-line denial summary suffix for parent-visible results.
pub fn format_permission_summary(reasons: &[String]) -> String {
    if reasons.is_empty() {
        return String::new();
    }
    let n = reasons.len();
    let last: Vec<&str> = reasons.iter().rev().take(3).map(String::as_str).collect();
    let last_joined = last.into_iter().rev().collect::<Vec<_>>().join(", ");
    format!("[permissions: {n} denials; last: {last_joined}]")
}

/// ToolPort that enforces visibility + policy + guardian before registry execute.
pub struct GuardingToolPort<'a> {
    registry: &'a ToolRegistry,
    context: &'a AgentExecutionContext,
    allowed: HashSet<String>,
    workdir: Option<PathBuf>,
    permission: SubagentPermissionContext,
    /// Root turn id shared with the parent so subagent edits fold into the
    /// same per-turn checkpoint snapshot. `None` disables capture.
    origin_turn_id: Option<String>,
}

impl<'a> GuardingToolPort<'a> {
    pub fn new(
        registry: &'a ToolRegistry,
        context: &'a AgentExecutionContext,
        allowed: HashSet<String>,
        workdir: Option<PathBuf>,
        permission: SubagentPermissionContext,
    ) -> Self {
        Self {
            registry,
            context,
            allowed,
            workdir,
            permission,
            origin_turn_id: None,
        }
    }

    /// Fold subagent file edits into the root turn's checkpoint snapshot.
    pub fn with_origin_turn_id(mut self, turn_id: Option<String>) -> Self {
        self.origin_turn_id = turn_id;
        self
    }

    fn record_denial(&self, tool_name: &str, reason: &str) {
        if let Ok(mut log) = self.permission.denial_log.lock() {
            log.push(reason.to_string());
        }
        self.record_event("permission_denied", reason);
        // The subagent workdir is the project root the denial applied to, so
        // denials carry the same project attribution as executed calls.
        let workdir = self.workdir.as_deref().and_then(|p| p.to_str());
        crate::tool_metrics::record_denial(
            tool_name,
            self.context.session_id.as_str(),
            Some(self.context.agent_id.as_str()),
            reason,
            0,
            workdir,
        );
    }

    fn record_event(&self, kind: &str, detail: impl Into<String>) {
        if let Ok(mut log) = self.permission.event_log.lock() {
            log.push((kind.to_string(), detail.into()));
        }
    }

    fn fail(code: &str, message: impl Into<String>) -> ToolResponse {
        let message = message.into();
        ToolResponse {
            content: serde_json::json!({
                "success": false,
                "error": { "message": message, "code": code }
            })
            .to_string(),
            success: false,
            metadata: None,
        }
    }

    /// Resolve a policy `Ask`: approved rule / auto-approving root mode
    /// short-circuit; otherwise escalate to the bridge and wait. `args` are
    /// the tool arguments of the asking call: Propose asks key their cache
    /// entry off them (design D2/D6). A Propose approval is NEVER inserted
    /// into the shared session rules — the cache (not a rule) remembers it.
    async fn resolve_ask(
        &self,
        perm: &PermissionRequest,
        args: &serde_json::Value,
    ) -> Result<(), ToolResponse> {
        let propose_scope = self.propose_scope();
        let propose_ask = crate::permissions::is_propose_rule(&perm.session_rule);
        // Propose (design D2/D6): a cached (identical-call) approval answers
        // the ask without the bridge, at the same short-circuit position as
        // the rule check. Mode-gated, not rule-gated: the gate in `execute`
        // downgrades ForceAsk to Bypass on a cache hit, so the ask reaching
        // here is the ordinary policy Ask (e.g. `path:` for a write); the
        // cache answers it, never a `propose:` rule (same correction as
        // `RootToolPort::resolve_ask`).
        let propose_mode = self.permission.effective_mode == crate::sandbox::EffectiveMode::Propose;
        let propose_cached = propose_mode
            && self.permission.propose_cache.contains(
                &crate::permissions::propose_cache_key_scoped(
                    &propose_scope,
                    &perm.tool_name,
                    args,
                ),
            );
        {
            let rules = self.permission.session_rules.read().await;
            if rules.contains(&perm.session_rule) || propose_cached {
                return Ok(());
            }
        }

        // Root agent runtime mode bypass: when the root agent is in Yolo or
        // AcceptEdits mode, auto-approve matching tools without blocking on the
        // approval bridge. Guardian still runs afterward for exec tools.
        // Propose asks never take this branch (`auto_approves(Propose) ==
        // false` anyway; the gate keeps the pairing explicit).
        if !propose_ask && self.permission.root_mode.auto_approves(&perm.tool_name) {
            self.record_event(
                "root_mode_bypass",
                format!(
                    "tool={} mode={:?}",
                    perm.tool_name, self.permission.root_mode
                ),
            );
            return Ok(());
        }

        match self.permission.ask_strategy {
            SubagentAskStrategy::Deny => {
                self.record_denial(&perm.tool_name, "permission_denied");
                return Err(Self::fail(
                    "permission_denied",
                    format!(
                        "Permission denied for `{}`: {} (ask_strategy=deny)",
                        perm.tool_name, perm.reason
                    ),
                ));
            }
            SubagentAskStrategy::EscalateToUser => {}
        }

        let Some(bridge) = self.permission.bridge.as_ref() else {
            self.record_denial(&perm.tool_name, "approval_unavailable");
            return Err(Self::fail(
                "approval_unavailable",
                format!(
                    "Permission requires approval for `{}` but no approval bridge is available: {}",
                    perm.tool_name, perm.reason
                ),
            ));
        };

        let mut approval = StructuredApproval::policy_ask(
            Uuid::new_v4().to_string(),
            self.permission.agent_id.clone(),
            perm.tool_name.clone(),
            perm.reason.clone(),
            perm.session_rule.clone(),
        );
        // `from` is the child agent id; carry the owning root session so UIs
        // route this prompt to the conversation the subagent belongs to
        // instead of showing it on an unrelated session.
        approval.root_session_id = Some(self.permission.root_session_id.clone());
        // Prefer path-shaped session rules as paths for structured consumers.
        if let Some(path) = perm.session_rule.strip_prefix("path:") {
            approval.paths = vec![path.to_string()];
        } else if let Some(cmd) = perm.session_rule.strip_prefix("command:") {
            approval.command = Some(cmd.to_string());
        }

        // Propose (design D2/D6): remember which cache key this pending ask
        // corresponds to, so a resolver (the shared daemon resolve handler)
        // can learn the key from the request id. Registered BEFORE the event
        // is published so no client can resolve between publish and
        // registration.
        if propose_ask {
            self.permission.propose_cache.register_request(
                approval.request_id.clone(),
                crate::permissions::propose_cache_key_scoped(&propose_scope, &perm.tool_name, args),
            );
        }
        let request_id = approval.request_id.clone();
        // The drop guard forgets the mapping on deny, timeout AND on a dropped
        // (cancelled) execute future; on approval it is disarmed below so the
        // resolve handler still finds the key. For non-Propose asks it is inert.
        let mut propose_guard = self
            .permission
            .propose_cache
            .guard_request(&request_id, propose_ask);

        self.record_event(
            "approval_requested",
            format!(
                "tool={} request_id={} rule={}",
                approval.tool, approval.request_id, approval.session_rule
            ),
        );

        // Best-effort observability via mailbox (resolution still uses the bridge).
        let structured_msg = TeamMessage::approval_request_from_structured(&approval);
        if let Ok(cwd) = std::env::current_dir() {
            let safe: String = self
                .permission
                .agent_id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            // Parent-facing observability file under .team/inbox (non-blocking).
            let path = cwd
                .join(".team")
                .join("inbox")
                .join(format!("approval-obs-{safe}.jsonl"));
            let mailbox = crate::teams::mailbox::Mailbox::new(path);
            let _ = mailbox.send(&structured_msg).await;
        }

        let timeout = Duration::from_secs(self.permission.approval_timeout_secs.max(1));
        let approved = bridge.request_with_timeout(approval, timeout).await;
        if approved {
            // Propose (design D2): the resolve handler takes the request-id →
            // cache-key mapping on approval, so the guard must NOT steal it.
            // Deny/timeout/cancel are all covered by the guard's `Drop` (the
            // bridge's `WaiterGuard` only cleans the bridge's own entry).
            propose_guard.disarm();
        }
        self.record_event(
            "approval_resolved",
            format!("request_id={request_id} approved={approved}"),
        );
        if approved {
            return Ok(());
        }

        let _ = self.permission.timeout_decision;
        self.record_denial(&perm.tool_name, "permission_denied");
        Err(Self::fail(
            "permission_denied",
            format!(
                "Permission denied for `{}`: {} (denied or timed out)",
                perm.tool_name, perm.reason
            ),
        ))
    }

    fn guardian_block(&self, tool_name: &str, args: &serde_json::Value) -> Option<ToolResponse> {
        let cmd = crate::runtime::guardian::shell_text_for_tool(tool_name, args)?;
        let decision = self.permission.guardian.check(tool_name, cmd);
        if !decision.allowed {
            return Some(Self::fail(
                "guardian_blocked",
                format!("Guardian blocked command: {}", decision.rationale),
            ));
        }
        None
    }

    fn propose_scope(&self) -> crate::permissions::ProposeScope {
        crate::permissions::ProposeScope::new(
            &self.permission.root_session_id,
            self.workdir
                .as_deref()
                .unwrap_or(self.permission.session_root.as_path()),
        )
    }
}

#[async_trait]
impl ToolPort for GuardingToolPort<'_> {
    async fn execute(&self, req: ToolRequest) -> ToolResponse {
        if !self.allowed.contains(&req.name) {
            self.record_denial(&req.name, "tool_not_allowed");
            return Self::fail(
                "tool_not_allowed",
                format!(
                    "Tool `{}` is not in the allowed tool set for this subagent",
                    req.name
                ),
            );
        }

        // Propose gate (design D1): evaluated BEFORE policy so session rules /
        // root_mode never short-circuit it, same position as RootToolPort.
        // Non-Propose subagents get `Bypass` and run the original path
        // byte-for-byte.
        let gate = {
            let propose_scope = self.propose_scope();
            let tool = self.registry.get(&req.name);
            let cache_hit = self.permission.propose_cache.contains(
                &crate::permissions::propose_cache_key_scoped(
                    &propose_scope,
                    &req.name,
                    &req.arguments,
                ),
            );
            crate::permissions::propose_gate(
                self.permission.effective_mode,
                tool.as_deref(),
                &req.arguments,
                cache_hit,
            )
        };
        let decision = if gate == crate::permissions::ProposeDecision::ForceAsk {
            // ForceAsk skips policy entirely and raises the synthetic
            // `propose:` ask (never `tool:<name>`/`path:`), so clients and the
            // resolve handler can recognise it (design D1/D2).
            PolicyDecision::Ask(crate::permissions::propose_permission_request(
                &self.propose_scope(),
                &req.name,
                &req.arguments,
            ))
        } else {
            let rules = self.permission.session_rules.read().await;
            match validate_tool_call_shared(
                self.registry,
                &self.permission.policy,
                &rules,
                &req.name,
                &req.arguments,
            ) {
                Ok(d) => d,
                Err(e) => {
                    self.record_denial(&req.name, e.code.as_deref().unwrap_or("policy_error"));
                    return Self::fail(e.code.as_deref().unwrap_or("policy_error"), e.message);
                }
            }
        };

        match decision {
            PolicyDecision::Allow => {}
            PolicyDecision::Ask(perm) => {
                if let Err(resp) = self.resolve_ask(&perm, &req.arguments).await {
                    return resp;
                }
            }
        }

        if let Some(resp) = self.guardian_block(&req.name, &req.arguments) {
            self.record_denial(&req.name, "guardian_blocked");
            return resp;
        }

        let inv_id = req
            .invocation_id
            .clone()
            .unwrap_or_else(|| format!("{}-inv", req.name));
        // Prefer the root turn id (shared checkpoint) over the subagent's own
        // ToolRequest turn_id, which the shared loop may leave unset.
        let turn_id = self.origin_turn_id.as_deref().or(req.turn_id.as_deref());
        let tool_context = ToolContext {
            agent: self.context,
            invocation_id: ToolInvocationId::new(inv_id),
            origin_turn_id: turn_id,
            workdir: self.workdir.as_deref(),
            effective_mode: self.permission.effective_mode,
            checkpoint: Some(self.registry.checkpoint_store.as_ref()),
        };

        match self
            .registry
            .execute_with_context(&tool_context, &req.name, req.arguments)
            .await
        {
            Ok(output) => ToolResponse {
                content: output.content,
                success: true,
                metadata: Some(serde_json::to_value(output.metadata).unwrap_or_default()),
            },
            Err(e) => ToolResponse {
                content: format!("Error: {}", e.message),
                success: false,
                metadata: None,
            },
        }
    }

    fn definitions(&self) -> Vec<ToolDefinition> {
        self.registry
            .list()
            .into_iter()
            .filter(|t| self.allowed.contains(t.name()))
            .map(|t| ToolDefinition::new(t.name(), t.description(), t.input_schema()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::runtime::ports::ToolPort;
    use crate::agent::{AgentExecutionContext, SessionId};
    use crate::config::SubagentAskStrategy;
    use std::time::Duration;

    fn write_req(path: &str) -> ToolRequest {
        ToolRequest {
            name: "file_write".into(),
            arguments: serde_json::json!({"path": path, "content": "secret"}),
            session_id: "s".into(),
            turn_id: None,
            invocation_id: Some("i1".into()),
            parallel: false,
        }
    }

    #[test]
    fn denial_summary_suffix_format() {
        let reasons = vec![
            "tool_not_allowed".to_string(),
            "permission_denied".to_string(),
        ];
        let s = format_permission_summary(&reasons);
        assert!(s.contains("2 denials"));
        assert!(s.contains("permission_denied"));
    }

    #[test]
    fn empty_denial_summary_is_empty() {
        assert_eq!(format_permission_summary(&[]), "");
    }

    #[tokio::test]
    async fn propose_seed_without_bridge_denies_non_read_only_tool() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("fail-closed.txt");
        let registry = ToolRegistry::with_project_root(temp.path(), 2);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let permission = SubagentPermissionContext::headless_with_seed(
            temp.path(),
            "no-bridge",
            SubagentPermissionSeed {
                root_session_id: Some("root-session".into()),
                session_root: None,
                root_mode: RootPermissionMode::Propose,
                effective_mode: crate::sandbox::EffectiveMode::Propose,
                bridge: None,
                session_rules: None,
                propose_cache: None,
            },
        );
        let port = GuardingToolPort::new(
            &registry,
            &root,
            HashSet::from(["file_write".to_string()]),
            None,
            permission,
        );
        let response = port
            .execute(write_req(target.to_str().expect("utf8 path")))
            .await;
        assert!(!response.success);
        assert!(
            response.content.contains("approval_unavailable"),
            "{response:?}"
        );
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn propose_seed_reuses_shared_approval_cache() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("shared-cache.txt");
        let args = serde_json::json!({"path": target.to_string_lossy(), "content": "approved"});
        let cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        cache.insert(
            crate::permissions::propose_cache_key_scoped(
                &crate::permissions::ProposeScope::new("root-session", temp.path()),
                "file_write",
                &args,
            ),
            "root-session".to_string(),
        );
        let registry = ToolRegistry::with_project_root(temp.path(), 2);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let permission = SubagentPermissionContext::headless_with_seed(
            temp.path(),
            "cached",
            SubagentPermissionSeed {
                root_session_id: Some("root-session".into()),
                session_root: None,
                root_mode: RootPermissionMode::Propose,
                effective_mode: crate::sandbox::EffectiveMode::Propose,
                bridge: None,
                session_rules: None,
                propose_cache: Some(cache),
            },
        );
        let port = GuardingToolPort::new(
            &registry,
            &root,
            HashSet::from(["file_write".to_string()]),
            None,
            permission,
        );
        let response = port
            .execute(ToolRequest {
                name: "file_write".to_string(),
                arguments: args,
                session_id: "s".to_string(),
                turn_id: None,
                invocation_id: Some("cached".to_string()),
                parallel: false,
            })
            .await;
        assert!(response.success, "{response:?}");
        assert_eq!(std::fs::read_to_string(target).unwrap(), "approved");
    }

    #[tokio::test]
    async fn non_propose_seed_preserves_headless_policy_behavior() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("normal.txt");
        let registry = ToolRegistry::with_project_root(temp.path(), 2);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let permission = SubagentPermissionContext::headless_with_seed(
            temp.path(),
            "normal",
            SubagentPermissionSeed::default(),
        );
        assert_eq!(permission.root_mode, RootPermissionMode::Normal);
        assert_eq!(
            permission.effective_mode,
            crate::sandbox::EffectiveMode::Normal
        );
        assert!(permission.bridge.is_none());
        let port = GuardingToolPort::new(
            &registry,
            &root,
            HashSet::from(["file_write".to_string()]),
            None,
            permission,
        );
        let response = port
            .execute(write_req(target.to_str().expect("utf8 path")))
            .await;
        assert!(!response.success);
        assert!(
            response.content.contains("approval_unavailable"),
            "{response:?}"
        );
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn tool_not_allowed_returns_structured_error() {
        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_read".to_string());
        let perm = SubagentPermissionContext::headless(".", "child");
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);
        let resp = port
            .execute(ToolRequest {
                name: "file_write".into(),
                arguments: serde_json::json!({"path": "x", "content": "y"}),
                session_id: "s".into(),
                turn_id: None,
                invocation_id: Some("i1".into()),
                parallel: false,
            })
            .await;
        assert!(!resp.success);
        assert!(resp.content.contains("tool_not_allowed"));
    }

    #[tokio::test]
    async fn write_outside_workspace_is_not_silent_allow() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("outside.txt");

        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        // Headless: no bridge → Ask fails closed (approval_unavailable).
        let perm = SubagentPermissionContext::headless(&workspace, "child");
        let denial_log = Arc::clone(&perm.denial_log);
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);
        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;

        assert!(!resp.success, "outside write must not silently allow");
        assert!(
            resp.content.contains("approval_unavailable")
                || resp.content.contains("permission_denied"),
            "expected permission error, got {}",
            resp.content
        );
        assert!(!outside.exists(), "side effect must not execute");
        let denials = denial_log.lock().expect("denial_log");
        assert!(!denials.is_empty());
    }

    #[tokio::test]
    async fn ask_with_session_rule_allows_without_bridge() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("allowed-outside.txt");

        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        let policy = ToolPermissionPolicy::new(workspace.clone());
        let rule = policy
            .path_rule_key(outside.to_str().expect("utf8"))
            .expect("rule key ok")
            .expect("outside path needs rule");
        let mut rules = HashSet::new();
        rules.insert(rule);

        let mut perm = SubagentPermissionContext::headless(&workspace, "child");
        perm.session_rules = Arc::new(RwLock::new(rules));
        perm.bridge = None;

        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);
        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;
        assert!(
            resp.success,
            "pre-approved rule should allow: {}",
            resp.content
        );
        assert!(outside.exists(), "approved write should execute");
    }

    #[tokio::test]
    async fn ask_deny_via_bridge_has_no_side_effect() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("timeout-outside.txt");

        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let mut perm = SubagentPermissionContext::headless(&workspace, "child");
        perm.bridge = Some(Arc::clone(&bridge));
        perm.approval_timeout_secs = 5;
        let event_log = Arc::clone(&perm.event_log);
        let denial_log = Arc::clone(&perm.denial_log);
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        let bridge_for_resolve = Arc::clone(&bridge);
        let wait = tokio::spawn(async move {
            for _ in 0..100 {
                let pending = bridge_for_resolve.pending().await;
                if let Some(p) = pending.first() {
                    let _ = bridge_for_resolve.resolve(&p.request_id, false).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("approval request never appeared");
        });

        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;
        wait.await.expect("resolver join");

        assert!(!resp.success);
        assert!(resp.content.contains("permission_denied"));
        assert!(!outside.exists());
        let denials = denial_log.lock().expect("denial_log");
        assert!(denials.iter().any(|d| d == "permission_denied"));
        let events = event_log.lock().expect("event_log");
        assert!(
            events.iter().any(|(k, _)| k == "approval_requested"),
            "expected approval_requested event: {events:?}"
        );
        assert!(
            events.iter().any(|(k, _)| k == "approval_resolved"),
            "expected approval_resolved event: {events:?}"
        );
    }

    #[tokio::test]
    async fn ask_approve_allows_and_executes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("approve-outside.txt");

        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let mut perm = SubagentPermissionContext::headless(&workspace, "child");
        perm.bridge = Some(Arc::clone(&bridge));
        perm.ask_strategy = SubagentAskStrategy::EscalateToUser;
        perm.approval_timeout_secs = 5;
        let event_log = Arc::clone(&perm.event_log);
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        let bridge_for_resolve = Arc::clone(&bridge);
        let wait = tokio::spawn(async move {
            for _ in 0..100 {
                let pending = bridge_for_resolve.pending().await;
                if let Some(p) = pending.first() {
                    assert_eq!(p.tool, "file_write");
                    assert!(!p.session_rule.is_empty());
                    let _ = bridge_for_resolve.resolve(&p.request_id, true).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("approval request never appeared");
        });

        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;
        wait.await.expect("resolver join");

        assert!(
            resp.success,
            "approved write should succeed: {}",
            resp.content
        );
        assert!(outside.exists());
        let events = event_log.lock().expect("event_log");
        assert!(events
            .iter()
            .any(|(k, d)| k == "approval_resolved" && d.contains("approved=true")));
    }

    #[tokio::test]
    async fn multiple_denials_surface_in_summary() {
        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_read".to_string());
        let mut perm = SubagentPermissionContext::headless(".", "child");
        let denial_log = Arc::clone(&perm.denial_log);
        perm.ask_strategy = SubagentAskStrategy::Deny;
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        // Two disallowed tools.
        for name in ["file_write", "file_edit"] {
            let resp = port
                .execute(ToolRequest {
                    name: name.into(),
                    arguments: serde_json::json!({"path": "x", "content": "y"}),
                    session_id: "s".into(),
                    turn_id: None,
                    invocation_id: Some("i".into()),
                    parallel: false,
                })
                .await;
            assert!(!resp.success);
        }
        let reasons = denial_log.lock().expect("denial_log").clone();
        assert!(reasons.len() >= 2);
        let summary = format_permission_summary(&reasons);
        assert!(summary.contains("denials"));
        assert!(summary.contains("tool_not_allowed"));
    }

    #[tokio::test]
    async fn yolo_mode_bypasses_ask_without_bridge() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("yolo-outside.txt");

        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        // Headless (no bridge) but with root_mode = Yolo: Ask is bypassed.
        let mut perm = SubagentPermissionContext::headless(&workspace, "child");
        perm.root_mode = RootPermissionMode::Yolo;
        let event_log = Arc::clone(&perm.event_log);
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;

        // The Ask was bypassed - no approval_unavailable error.
        assert!(
            !resp.content.contains("approval_unavailable"),
            "Yolo mode should bypass Ask, got: {}",
            resp.content
        );

        // Verify the bypass event was recorded.
        let events = event_log.lock().expect("event_log");
        assert!(
            events.iter().any(|(k, _)| k == "root_mode_bypass"),
            "expected root_mode_bypass event, got: {:?}",
            events
        );
    }

    #[tokio::test]
    async fn accept_edits_mode_bypasses_ask_for_file_tools_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("edits-outside.txt");

        let registry = ToolRegistry::new();
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());
        allowed.insert("file_edit".to_string());

        // Headless (no bridge) with root_mode = AcceptEdits: file_write Ask is bypassed.
        let mut perm = SubagentPermissionContext::headless(&workspace, "child");
        perm.root_mode = RootPermissionMode::AcceptEdits;
        let event_log = Arc::clone(&perm.event_log);
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;

        // The Ask was bypassed for file_write - no approval_unavailable error.
        assert!(
            !resp.content.contains("approval_unavailable"),
            "AcceptEdits should bypass Ask for file_write, got: {}",
            resp.content
        );

        let events = event_log.lock().expect("event_log");
        assert!(
            events.iter().any(|(k, _)| k == "root_mode_bypass"),
            "expected root_mode_bypass event, got: {:?}",
            events
        );
    }

    #[test]
    fn structured_approval_serializes_with_legacy_payload() {
        let approval = StructuredApproval::policy_ask(
            "req-1",
            "child-a",
            "file_write",
            "write path is outside the workspace: /tmp/x",
            "path:/tmp/x",
        );
        let msg = TeamMessage::approval_request_from_structured(&approval);
        let json = serde_json::to_string(&msg).expect("serialize");
        assert!(json.contains("\"type\":\"approval_request\""));
        assert!(json.contains("\"tool\":\"file_write\""));
        assert!(json.contains("\"session_rule\":\"path:/tmp/x\""));
        // Legacy free-text payload still present.
        assert!(json.contains("\"payload\""));

        // Legacy free-text-only still deserializes.
        let legacy = r#"{"type":"approval_request","from":"a","request_id":"r","kind":"generic","payload":"please"}"#;
        let parsed: TeamMessage = serde_json::from_str(legacy).expect("legacy parse");
        match parsed {
            TeamMessage::ApprovalRequest {
                payload,
                tool,
                session_rule,
                ..
            } => {
                assert_eq!(payload, "please");
                assert!(tool.is_none());
                assert!(session_rule.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn propose_subagent_write_escalates_to_bridge_despite_rule() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("propose-outside.txt");

        let registry = ToolRegistry::with_project_root(temp.path(), 5);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let mut perm = SubagentPermissionContext::headless(&workspace, "sub-propose");
        perm.root_session_id = "root-session".into();
        perm.bridge = Some(Arc::clone(&bridge));
        perm.root_mode = RootPermissionMode::Propose;
        perm.effective_mode = crate::sandbox::EffectiveMode::Propose;
        perm.propose_cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        perm.approval_timeout_secs = 5;

        // The real approval rule for this write: under Normal it executes with
        // NO bridge round-trip (ask_with_session_rule_allows_without_bridge);
        // Propose must still escalate (gate before policy, design D1).
        let policy = ToolPermissionPolicy::new(workspace.clone());
        let rule = policy
            .path_rule_key(outside.to_str().expect("utf8 path"))
            .expect("rule key ok")
            .expect("outside path needs rule");
        let rules_handle = Arc::new(RwLock::new(HashSet::from([rule.clone()])));
        perm.session_rules = Arc::clone(&rules_handle);

        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        let bridge_for_resolve = Arc::clone(&bridge);
        let wait = tokio::spawn(async move {
            for _ in 0..200 {
                let pending = bridge_for_resolve.pending().await;
                if let Some(p) = pending.first() {
                    assert!(
                        p.session_rule.starts_with("propose:file_write:"),
                        "expected propose rule, got {}",
                        p.session_rule
                    );
                    let _ = bridge_for_resolve.resolve(&p.request_id, true).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("approval request never appeared");
        });

        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;
        wait.await.expect("resolver join");

        assert!(resp.success, "approved propose write: {}", resp.content);
        assert!(outside.exists(), "approved write should execute");
        // Propose approvals never become rules (design D2/D3): the pre-seeded
        // path rule is untouched and no `propose:` rule was inserted.
        let rules = rules_handle.read().await;
        assert_eq!(rules.len(), 1, "rules must stay: {rules:?}");
        assert!(rules.contains(&rule));
        assert!(
            !rules
                .iter()
                .any(|r| r.starts_with(crate::permissions::PROPOSE_RULE_PREFIX)),
            "no propose rule may be persisted: {rules:?}"
        );
    }

    #[tokio::test]
    async fn propose_headless_subagent_write_requires_bridge_approval() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let target = workspace.join("headless-propose.txt");

        let registry = ToolRegistry::with_project_root(&workspace, 5);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let allowed = HashSet::from(["file_write".to_string()]);
        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let permission = SubagentPermissionContext::headless_with_seed(
            &workspace,
            "headless-propose",
            crate::teams::guarding_tool_port::SubagentPermissionSeed {
                root_session_id: None,
                session_root: None,
                root_mode: RootPermissionMode::Propose,
                effective_mode: crate::sandbox::EffectiveMode::Propose,
                bridge: Some(Arc::clone(&bridge)),
                session_rules: None,
                propose_cache: None,
            },
        );
        let port = GuardingToolPort::new(&registry, &root, allowed, None, permission);

        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_by_waiter = Arc::clone(&observed);
        let bridge_for_waiter = Arc::clone(&bridge);
        let waiter = tokio::spawn(async move {
            for _ in 0..100 {
                if let Some(pending) = bridge_for_waiter.pending().await.first().cloned() {
                    assert!(pending.session_rule.starts_with("propose:file_write:"));
                    observed_by_waiter.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = bridge_for_waiter.resolve(&pending.request_id, false).await;
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        let response = port
            .execute(write_req(target.to_str().expect("utf8 path")))
            .await;
        waiter.await.expect("bridge waiter");
        assert!(
            observed.load(std::sync::atomic::Ordering::SeqCst),
            "Propose headless child must publish a bridge pending ask, not run as Normal"
        );
        assert!(!response.success, "denied Propose write must fail closed");
        assert!(
            !target.exists(),
            "unapproved write must have no side effect"
        );
    }

    #[tokio::test]
    async fn propose_subagent_identical_retry_uses_cache_without_bridge() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("propose-cache-outside.txt");

        let registry = ToolRegistry::with_project_root(temp.path(), 5);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        let mut perm = SubagentPermissionContext::headless(&workspace, "sub-propose");
        perm.root_session_id = "root-session".into();
        perm.bridge = Some(Arc::clone(&bridge));
        perm.root_mode = RootPermissionMode::Propose;
        perm.effective_mode = crate::sandbox::EffectiveMode::Propose;
        perm.propose_cache = Arc::clone(&cache);
        // Fail fast (1s deny) instead of hanging if the cache short-circuit
        // regresses and the ask falls through to the bridge.
        perm.approval_timeout_secs = 1;
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        // Root-approved identical call, pre-seeded in the shared cache keyed
        // off the exact same arguments (design D6).
        let args = serde_json::json!({
            "path": outside.to_str().expect("utf8 path"),
            "content": "same",
        });
        cache.insert(
            crate::permissions::propose_cache_key_scoped(
                &crate::permissions::ProposeScope::new("root-session", &workspace),
                "file_write",
                &args,
            ),
            "root-session".into(),
        );

        let resp = port
            .execute(ToolRequest {
                name: "file_write".into(),
                arguments: args,
                session_id: "s".into(),
                turn_id: None,
                invocation_id: Some("i1".into()),
                parallel: false,
            })
            .await;
        assert!(
            bridge.pending().await.is_empty(),
            "cached retry must not reach the bridge"
        );
        assert!(resp.success, "cached retry: {}", resp.content);
        assert!(outside.exists(), "cached retry should execute");
    }

    #[tokio::test]
    async fn propose_subagent_cancel_mid_wait_cleans_pending_request() {
        // Regression (Task 4 fix round 1): dropping the execute future while
        // the ask is pending must forget the request-id → cache-key mapping.
        // The bridge's `WaiterGuard` only removes the bridge entry; the
        // Propose side table needs its own drop guard in `resolve_ask`.
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("propose-cancel-outside.txt");

        let registry = ToolRegistry::with_project_root(temp.path(), 5);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        // `GuardingToolPort` borrows the registry and the agent context, but a
        // cancellation test must own its future in a spawned task: leak the
        // fixtures for the lifetime of this test process (test-only).
        let registry: &'static ToolRegistry = Box::leak(Box::new(registry));
        let root: &'static AgentExecutionContext = Box::leak(Box::new(root));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let cache = Arc::new(crate::permissions::ProposeApprovalCache::new());
        let mut perm = SubagentPermissionContext::headless(&workspace, "sub-propose");
        perm.bridge = Some(Arc::clone(&bridge));
        perm.root_mode = RootPermissionMode::Propose;
        perm.effective_mode = crate::sandbox::EffectiveMode::Propose;
        perm.propose_cache = Arc::clone(&cache);
        // Generous timeout: the cancellation must happen while pending.
        perm.approval_timeout_secs = 30;

        let port = GuardingToolPort::new(registry, root, allowed, None, perm);
        let path = outside.to_str().expect("utf8 path").to_string();
        let executing = tokio::spawn(async move { port.execute(write_req(&path)).await });

        let mut request_id = None;
        for _ in 0..200 {
            let pending = bridge.pending().await;
            if let Some(p) = pending.first() {
                assert!(
                    p.session_rule.starts_with("propose:file_write:"),
                    "expected propose rule, got {}",
                    p.session_rule
                );
                request_id = Some(p.request_id.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let request_id = request_id.expect("approval request never appeared");
        assert!(!executing.is_finished(), "ask must still be pending");

        // Cancel the waiter while the ask is pending.
        executing.abort();
        assert!(executing.await.expect_err("aborted").is_cancelled());
        // Let the dropped future's guards run.
        tokio::task::yield_now().await;

        assert!(
            bridge.pending().await.is_empty(),
            "bridge WaiterGuard removes the pending ask on cancel"
        );
        assert_eq!(
            cache.take_request(&request_id),
            None,
            "cancel must forget the Propose pending-request mapping"
        );
        assert!(!outside.exists(), "a cancelled ask must never execute");
    }

    #[tokio::test]
    async fn normal_subagent_still_bypasses_on_session_rule_regression() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let outside = temp.path().join("normal-outside.txt");

        let registry = ToolRegistry::with_project_root(temp.path(), 5);
        let root = AgentExecutionContext::root(SessionId::new("s"));
        let mut allowed = HashSet::new();
        allowed.insert("file_write".to_string());

        let bridge = Arc::new(PermissionBridge::new(Duration::from_secs(5)));
        let mut perm = SubagentPermissionContext::headless(&workspace, "sub-normal");
        perm.bridge = Some(Arc::clone(&bridge));
        perm.propose_cache = Arc::new(crate::permissions::ProposeApprovalCache::new());

        // Non-Propose: the pre-approved path rule bypasses the Ask entirely —
        // the port must behave byte-for-byte like before this change.
        let policy = ToolPermissionPolicy::new(workspace.clone());
        let rule = policy
            .path_rule_key(outside.to_str().expect("utf8 path"))
            .expect("rule key ok")
            .expect("outside path needs rule");
        perm.session_rules = Arc::new(RwLock::new(HashSet::from([rule])));
        let port = GuardingToolPort::new(&registry, &root, allowed, None, perm);

        let resp = port
            .execute(write_req(outside.to_str().expect("utf8 path")))
            .await;
        assert!(bridge.pending().await.is_empty());
        assert!(resp.success, "rule bypass: {}", resp.content);
        assert!(outside.exists(), "approved write should execute");
    }

    #[test]
    fn seed_or_workdir_restores_captured_root_not_global_cwd() {
        // CRITICAL 2: a fallback child must execute under the ORIGINAL
        // session root so the Propose cache scope (root_session_id +
        // session_root) does not drift to the daemon's global working dir.
        let original_root = PathBuf::from("/project-b");
        let global_cwd = PathBuf::from("/project-a");
        let seed = SubagentPermissionSeed {
            root_session_id: Some("s".into()),
            session_root: Some(original_root.clone()),
            ..SubagentPermissionSeed::default()
        };
        assert_eq!(
            SubagentPermissionContext::seed_or_workdir(&seed, &global_cwd),
            original_root,
            "seed root wins over the global cwd"
        );

        // No captured root → fall back to the provided cwd (legacy headless).
        let seed_no_root = SubagentPermissionSeed::default();
        assert_eq!(
            SubagentPermissionContext::seed_or_workdir(&seed_no_root, &global_cwd),
            global_cwd
        );
    }

    #[test]
    fn permission_seed_captures_session_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut perm = SubagentPermissionContext::headless(temp.path(), "agent-1");
        perm.session_root = PathBuf::from("/original/root");
        let seed = perm.permission_seed();
        assert_eq!(seed.session_root, Some(PathBuf::from("/original/root")));
        assert_eq!(seed.root_session_id, Some(perm.root_session_id.clone()));
    }

    #[test]
    fn subagent_mode_override_is_bidirectional() {
        use crate::config::RootPermissionMode;
        use crate::sandbox::EffectiveMode;

        // Root Propose + explicit Normal → subagent runs as Normal.
        let (rm, em) = resolve_subagent_mode_override(
            Some("normal"),
            RootPermissionMode::Propose,
            EffectiveMode::Propose,
        );
        assert_eq!(rm, RootPermissionMode::Normal);
        assert_eq!(em, EffectiveMode::Normal);

        // Root Normal + explicit Propose → subagent enforces Propose.
        let (rm, em) = resolve_subagent_mode_override(
            Some("propose"),
            RootPermissionMode::Normal,
            EffectiveMode::Normal,
        );
        assert_eq!(rm, RootPermissionMode::Propose);
        assert_eq!(em, EffectiveMode::Propose);

        // No override → follow the root session.
        let (rm, em) = resolve_subagent_mode_override(
            None,
            RootPermissionMode::Propose,
            EffectiveMode::Propose,
        );
        assert_eq!(rm, RootPermissionMode::Propose);
        assert_eq!(em, EffectiveMode::Propose);

        // Invalid override string → follow the root session (fail-safe).
        let (rm, em) = resolve_subagent_mode_override(
            Some("not-a-mode"),
            RootPermissionMode::Propose,
            EffectiveMode::Propose,
        );
        assert_eq!(rm, RootPermissionMode::Propose);
        assert_eq!(em, EffectiveMode::Propose);
    }
}
