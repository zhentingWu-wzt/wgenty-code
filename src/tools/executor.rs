use crate::api::ChatMessage;
use crate::permissions::policy::{PolicyDecision, ToolPermissionPolicy};
use crate::runtime::guardian::{Guardian, GuardianDecision};
use crate::runtime::hooks::{collect_injections, HookEvent, HookManager, InjectedFragment};
use crate::tools::context::ToolContext;
use crate::tools::ToolRegistry;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::RwLock;

pub struct ToolExecutor {
    registry: Arc<ToolRegistry>,
    policy: ToolPermissionPolicy,
    session_rules: Arc<RwLock<HashSet<String>>>,
    hook_manager: Arc<HookManager>,
    guardian: Guardian,
    /// Active workflow state handle (e.g. Comet phase: "open", "design", "build", etc.).
    /// `None` if no workflow state is active.
    pub state_handle: Option<Arc<RwLock<String>>>,
}

/// Shared policy validation used by root `ToolExecutor` and subagent `GuardingToolPort`.
pub fn validate_tool_call_shared(
    registry: &ToolRegistry,
    policy: &ToolPermissionPolicy,
    session_rules: &HashSet<String>,
    tool_name: &str,
    args: &serde_json::Value,
) -> Result<PolicyDecision, crate::tools::ToolError> {
    match registry.get(tool_name) {
        Some(t) => {
            validate_required_parameters(t.as_ref(), args)?;
            policy.validate_tool_call(t.as_ref(), tool_name, args, session_rules)
        }
        // Unknown tools are left to the registry execute path for a normal not-found error.
        None => Ok(PolicyDecision::Allow),
    }
}

/// Enforce the tool's declared `required` parameters (missing, null, or wrong
/// JSON type) before any policy branch runs. The message carries the
/// parameter's schema type and description so the caller can fix a malformed
/// call in one turn instead of guessing.
fn validate_required_parameters(
    tool: &dyn crate::tools::Tool,
    args: &serde_json::Value,
) -> Result<(), crate::tools::ToolError> {
    let schema = tool.input_schema();
    let Some(required) = schema["required"].as_array() else {
        return Ok(());
    };
    for param in required {
        let Some(param) = param.as_str() else {
            continue;
        };
        let value = &args[param];
        if value.is_null() {
            return Err(missing_parameter_error(tool, param));
        }
        let expected_type = schema["properties"][param]["type"].as_str();
        if let Some(expected_type) = expected_type {
            if !json_value_matches_type(value, expected_type) {
                return Err(crate::tools::ToolError {
                    message: format!(
                        "invalid_parameter: {param} — expected {expected_type}, got {}. Use {}.",
                        json_type_name(value),
                        parameter_schema_hint(tool, param)
                    ),
                    code: Some("invalid_parameter".to_string()),
                    exit_code: None,
                });
            }
        }
    }
    Ok(())
}

fn json_value_matches_type(value: &serde_json::Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

fn parameter_schema_hint(tool: &dyn crate::tools::Tool, param: &str) -> String {
    let schema = tool.input_schema();
    let prop = &schema["properties"][param];
    let ty = prop["type"].as_str().unwrap_or("unknown");
    let desc = prop["description"].as_str().unwrap_or("");
    if desc.is_empty() {
        format!("\"{param}\" ({ty})")
    } else {
        format!("\"{param}\" ({ty}): {desc}")
    }
}

fn missing_parameter_error(tool: &dyn crate::tools::Tool, param: &str) -> crate::tools::ToolError {
    let hint = parameter_schema_hint(tool, param);
    crate::tools::ToolError {
        message: format!(
            "missing_parameter: {param} — required parameter missing. Expected: {hint}"
        ),
        code: Some("missing_parameter".to_string()),
        exit_code: None,
    }
}

/// Render PreToolUse injections as the same `<system-reminder>` structure used
/// by the user-turn prompt channel, then prepend it to the tool result seen by
/// the model. `collect_injections` has already applied priority ordering.
fn prepend_pre_tool_use_injections(content: &mut String, fragments: &[InjectedFragment]) {
    if fragments.is_empty() {
        return;
    }

    let mut reminder = String::from(
        "<system-reminder>\n\
         As you answer the user's questions, you can use the following context:\n\
         # injectedContext\n\
         Dynamic hook context is shown below. Be sure to adhere to\n\
         these instructions when relevant. IMPORTANT: These instructions OVERRIDE any default\n\
         behavior and you MUST follow them exactly as written.\n",
    );
    for (idx, fragment) in fragments.iter().enumerate() {
        reminder.push_str(&format!(
            "\nContents of hook:PreToolUse:{idx} (dynamic hook injection):\n\n{}\n",
            fragment.content
        ));
    }
    reminder.push_str("\n</system-reminder>\n");
    reminder.push_str(content);
    *content = reminder;
}

impl ToolExecutor {
    pub fn new(registry: Arc<ToolRegistry>, policy: ToolPermissionPolicy) -> Self {
        Self {
            registry,
            policy,
            session_rules: Arc::new(RwLock::new(HashSet::new())),
            hook_manager: Arc::new(HookManager::default()),
            guardian: Guardian::default(),
            state_handle: None,
        }
    }

    /// Replace session rules with a shared handle (root + children).
    pub fn with_shared_session_rules(
        mut self,
        session_rules: Arc<RwLock<HashSet<String>>>,
    ) -> Self {
        self.session_rules = session_rules;
        self
    }

    pub fn with_hooks(mut self, hook_manager: Arc<HookManager>) -> Self {
        self.hook_manager = hook_manager;
        self
    }

    /// Install a Guardian built from user settings
    /// (`integrations.guardian`); the default is used otherwise.
    pub fn with_guardian(mut self, guardian: Guardian) -> Self {
        self.guardian = guardian;
        self
    }

    /// Set the workflow state handle (e.g., from the Comet subsystem or TUI app).
    pub fn set_state_handle(&mut self, handle: Option<Arc<RwLock<String>>>) {
        self.state_handle = handle;
    }

    /// Shared session approval rules for root and subagents.
    pub fn session_rules_handle(&self) -> Arc<RwLock<HashSet<String>>> {
        Arc::clone(&self.session_rules)
    }

    /// Whether `rule` is currently approved for this session.
    pub async fn session_rules_contains(&self, rule: &str) -> bool {
        self.session_rules.read().await.contains(rule)
    }

    /// Borrow the permission policy (for constructing subagent ports).
    pub fn policy(&self) -> &ToolPermissionPolicy {
        &self.policy
    }

    /// Clone the guardian configuration used for exec checks.
    pub fn guardian(&self) -> Guardian {
        self.guardian.clone()
    }

    pub fn tool_definitions(&self) -> Vec<crate::api::ToolDefinition> {
        self.registry
            .list()
            .into_iter()
            .map(|t| crate::api::ToolDefinition::new(t.name(), t.description(), t.input_schema()))
            .collect()
    }

    /// Validate a tool call before execution. Returns PolicyDecision.
    pub async fn validate_tool_call(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Result<PolicyDecision, crate::tools::ToolError> {
        let session_rules = self.session_rules.read().await;
        validate_tool_call_shared(
            self.registry.as_ref(),
            &self.policy,
            &session_rules,
            tool_name,
            args,
        )
    }

    /// Record an approved session rule so future calls skip the prompt.
    pub async fn approve_rule(&self, rule: String) {
        self.session_rules.write().await.insert(rule);
    }

    /// Remove an approved session rule (for "allow once" flow).
    pub async fn unapprove_rule(&self, rule: &str) {
        self.session_rules.write().await.remove(rule);
    }

    /// Run a guardian security check before executing a command tool
    /// (run_shell_command/start_shell_session/background, plus write_stdin payloads).
    /// Returns Some(decision) if the tool was blocked by guardian.
    pub fn guardian_check(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> Option<GuardianDecision> {
        if let Some(cmd) = crate::runtime::guardian::shell_text_for_tool(tool_name, input) {
            let decision = self.guardian.check(tool_name, cmd);
            if !decision.allowed {
                return Some(decision);
            }
            if decision.requires_approval {
                tracing::warn!(
                    risk = ?decision.risk_level,
                    tool = tool_name,
                    "Guardian flagged command for approval"
                );
            }
        }
        None
    }

    pub async fn execute_tool_call(
        &self,
        context: &ToolContext<'_>,
        tool_call_id: &str,
        tool_name: &str,
        args: serde_json::Value,
    ) -> ChatMessage {
        let result = self
            .registry
            .execute_with_context(context, tool_name, args)
            .await;
        let content = match result {
            Ok(result) => serde_json::json!({
                "success": true,
                "output_type": result.output_type,
                "content": result.content,
                "metadata": result.model_metadata()
            })
            .to_string(),
            Err(e) => serde_json::json!({
                "success": false,
                "error": {
                    "message": e.message,
                    "code": e.code
                }
            })
            .to_string(),
        };

        ChatMessage::tool(tool_call_id, content)
    }

    /// Execute a tool call with Pre/Post hooks wrapping execution, returning
    /// the raw [`crate::tools::ToolOutput`]/[`crate::tools::ToolError`] without
    /// any ChatMessage wrapping.
    ///
    /// PreToolUse hooks with `when_state` filtering replace the old CometGuard
    /// phase-guard logic. If the workflow state matches a hook's `when_state`
    /// and that hook returns `{ "continue_execution": false }`, the tool call
    /// is blocked and an `Err(ToolError { code: Some("hook_blocked"), .. })`
    /// is returned after recording the denial and firing the Notification
    /// hook (asynchronously).
    ///
    /// PostToolUse hooks run after execution and cannot block. They fire
    /// exactly once, inside this raw entry point; callers that wrap the
    /// result into a ChatMessage must not fire PostToolUse again.
    ///
    /// The trusted [`ToolContext`] supplies the agent identity and session;
    /// `session_id` is derived from `context.agent.session_id` and never read
    /// from model-supplied JSON.
    pub async fn execute_with_hooks_raw(
        &self,
        context: &ToolContext<'_>,
        #[allow(unused_variables)] tool_call_id: &str,
        tool_name: &str,
        args: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        let session_id = context.agent.session_id.as_str();
        tracing::info!(
            tool = tool_name,
            args_len = serde_json::to_string(&args).map(|s| s.len()).unwrap_or(0),
            "ToolExecutor: executing with hooks"
        );

        // Read the current workflow state from the shared handle
        let state_val = self
            .state_handle
            .as_ref()
            .and_then(|h| h.try_read().ok())
            .map(|r| r.clone());
        let state_str = state_val.as_deref();

        // PreToolUse hooks — hooks with when_state matching the current state
        // may block the tool by returning `{ "continue_execution": false }`.
        let pre_ctx = HookManager::pre_tool_context(tool_name, &args, Some(session_id))
            .with_state(state_val.clone());
        let pre_outcomes = self
            .hook_manager
            .fire(&HookEvent::PreToolUse, &pre_ctx, state_str, None)
            .await;

        // If any hook blocked execution, fire a Notification hook and return
        for outcome in &pre_outcomes {
            if !outcome.continue_execution {
                let reason = outcome.reason.as_deref().unwrap_or("unknown reason");
                // `execute_with_hooks_raw` carries the trusted context, so the
                // denial can be attributed to the same workdir as executed
                // calls.
                crate::tool_metrics::record_denial(
                    tool_name,
                    session_id,
                    Some(context.agent.agent_id.as_str()),
                    "hook_blocked",
                    0,
                    context.workdir.and_then(|p| p.to_str()),
                );
                // Structured failure so callers can match on `code` instead of
                // parsing a wrapped ChatMessage.
                let msg = format!("Tool '{}' blocked by hook: {}", tool_name, reason);
                // Fire Notification hook asynchronously (do not await). The
                // notification payload matches the old wrapped-JSON failure so
                // hook consumers observe identical content.
                let notif_payload = serde_json::json!({
                    "success": false,
                    "error": {
                        "message": msg,
                        "code": "hook_blocked"
                    }
                })
                .to_string();
                let hook_manager = Arc::clone(&self.hook_manager);
                let notif_ctx =
                    HookManager::notification_context(Some(&notif_payload), Some(session_id))
                        .with_state(state_val.clone());
                let tool_name_owned = tool_name.to_string();
                let state_owned = state_val.clone();
                tokio::spawn(async move {
                    hook_manager
                        .fire(
                            &HookEvent::Notification,
                            &notif_ctx,
                            state_owned.as_deref(),
                            Some(&tool_name_owned),
                        )
                        .await;
                });
                return Err(crate::tools::ToolError {
                    message: msg,
                    code: Some("hook_blocked".into()),
                    exit_code: None,
                });
            }
        }

        // Execute the tool with the trusted context. Injections are surfaced
        // only for successful executions; deny paths return before reaching
        // this point and error results have no tool content to augment.
        let mut result = self
            .registry
            .execute_with_context(context, tool_name, args.clone())
            .await;
        if let Ok(output) = &mut result {
            prepend_pre_tool_use_injections(
                &mut output.content,
                &collect_injections(&pre_outcomes),
            );
        }
        // PostToolUse hook sees the same wrapped JSON string the old
        // `execute_with_hooks` produced, now including PreToolUse injections.
        let content = match &result {
            Ok(r) => serde_json::json!({
                "success": true,
                "output_type": r.output_type,
                "content": r.content,
                "metadata": r.model_metadata()
            })
            .to_string(),
            Err(e) => serde_json::json!({
                "success": false,
                "error": {"message": e.message, "code": e.code}
            })
            .to_string(),
        };

        // PostToolUse hook (fires exactly once, here)
        let post_ctx = HookManager::post_tool_context(tool_name, &args, &content, Some(session_id))
            .with_state(state_val.clone());
        let _post_outcomes = self
            .hook_manager
            .fire(&HookEvent::PostToolUse, &post_ctx, state_str, None)
            .await;

        result
    }

    /// Execute a tool call with Pre/Post hooks wrapping execution.
    ///
    /// Thin wrapper around [`ToolExecutor::execute_with_hooks_raw`]: the raw
    /// result is wrapped into the legacy ChatMessage JSON shape
    /// (`{"success":true,"output_type":..,"content":..,"metadata":..}` on
    /// success, `{"success":false,"error":{"message":..,"code":..}}` on
    /// error). The wrapping is byte-identical to the previous implementation
    /// so the old `/tools/execute` path is unaffected.
    ///
    /// PreToolUse hooks with `when_state` filtering replace the old CometGuard
    /// phase-guard logic. If the workflow state matches a hook's `when_state`
    /// and that hook returns `{ "continue_execution": false }`, the tool call
    /// is blocked.
    ///
    /// PostToolUse hooks run after execution and cannot block; they are fired
    /// inside `execute_with_hooks_raw`, never here.
    ///
    /// The trusted [`ToolContext`] supplies the agent identity and session;
    /// `session_id` is derived from `context.agent.session_id` and never read
    /// from model-supplied JSON.
    pub async fn execute_with_hooks(
        &self,
        context: &ToolContext<'_>,
        tool_call_id: &str,
        tool_name: &str,
        args: serde_json::Value,
    ) -> ChatMessage {
        let result = self
            .execute_with_hooks_raw(context, tool_call_id, tool_name, args)
            .await;
        let content = match result {
            Ok(r) => serde_json::json!({
                "success": true,
                "output_type": r.output_type,
                "content": r.content,
                "metadata": r.model_metadata()
            })
            .to_string(),
            Err(e) => serde_json::json!({
                "success": false,
                "error": {
                    "message": e.message,
                    "code": e.code
                }
            })
            .to_string(),
        };

        ChatMessage::tool(tool_call_id, content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::hooks::{HookAction, HookDefinition, HookEvent, HookManager};
    use std::sync::Arc;
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn session_rules_are_shareable_via_arc() {
        let exec = ToolExecutor::new(
            Arc::new(ToolRegistry::new()),
            ToolPermissionPolicy::new(std::path::PathBuf::from(".")),
        );
        let rules = exec.session_rules_handle();
        {
            let mut g = rules.write().await;
            g.insert("tool:file_write".into());
        }
        assert!(exec.session_rules_contains("tool:file_write").await);
    }

    fn make_executor(hook_manager: Arc<HookManager>) -> ToolExecutor {
        let registry = Arc::new(ToolRegistry::new());
        let policy = ToolPermissionPolicy::new(std::path::PathBuf::from("."));
        ToolExecutor::new(registry, policy).with_hooks(hook_manager)
    }

    /// RED: set_state_handle should exist and wire state_handle into the executor.
    #[test]
    fn test_state_handle_setter() {
        let mut executor = make_executor(Arc::new(HookManager::default()));
        let handle = Arc::new(RwLock::new("open".to_string()));
        executor.set_state_handle(Some(handle.clone()));
        // The state_handle should be readable (not yet used in execute_with_hooks)
        let state = executor
            .state_handle
            .as_ref()
            .unwrap()
            .try_read()
            .unwrap()
            .clone();
        assert_eq!(state, "open");
    }

    /// RED: A PreToolUse hook with when_state matching the current state should block the tool.
    #[tokio::test]
    async fn test_execute_with_hooks_blocked_by_when_state_matching() {
        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("start_shell_session".to_string()),
            when_state: Some("open".to_string()),
            // Use exit-2 block protocol (CC-compat) so the test is portable:
            // Windows `cmd echo` mangles JSON quotes and would silently allow.
            actions: vec![HookAction::Command {
                command: "exit 2".to_string(),
                timeout_secs: 5,
            }],
        }]);
        let hook_manager = Arc::new(hm);
        let mut executor = make_executor(hook_manager);
        executor.set_state_handle(Some(Arc::new(RwLock::new("open".to_string()))));

        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = crate::agent::ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("test-1"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: None,
        };
        let result = executor
            .execute_with_hooks(
                &context,
                "test-1",
                "start_shell_session",
                serde_json::json!({"command": "echo hello"}),
            )
            .await;

        let msg = result.content.unwrap_or_default();
        assert!(
            msg.contains("blocked"),
            "Expected start_shell_session to be blocked by hook in open phase, got: {}",
            msg
        );
    }

    /// RED: A PreToolUse hook with when_state NOT matching the current state should NOT block.
    #[tokio::test]
    async fn test_execute_with_hooks_allowed_when_state_mismatch() {
        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("start_shell_session".to_string()),
            when_state: Some("open".to_string()), // only fires in "open"
            actions: vec![HookAction::Command {
                command: "exit 2".to_string(),
                timeout_secs: 5,
            }],
        }]);
        let hook_manager = Arc::new(hm);
        let mut executor = make_executor(hook_manager);
        // State is "build" — hook's when_state is "open" → should NOT fire
        executor.set_state_handle(Some(Arc::new(RwLock::new("build".to_string()))));

        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = crate::agent::ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("test-2"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: None,
        };
        let result = executor
            .execute_with_hooks(
                &context,
                "test-2",
                "start_shell_session",
                serde_json::json!({"command": "echo hello"}),
            )
            .await;

        let msg = result.content.unwrap_or_default();
        assert!(
            !msg.contains("blocked"),
            "Expected start_shell_session to NOT be blocked in build phase (when_state mismatch), got: {}",
            msg
        );
    }

    /// RED: The raw entry point must return the hook-blocked error directly
    /// (code "hook_blocked") instead of a wrapped ChatMessage.
    #[tokio::test]
    async fn raw_entry_returns_hook_blocked_error() {
        let mut hm = HookManager::default();
        hm.register_workflow_hooks(vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("start_shell_session".to_string()),
            when_state: Some("open".to_string()),
            actions: vec![HookAction::Command {
                command: "exit 2".to_string(),
                timeout_secs: 5,
            }],
        }]);
        let hook_manager = Arc::new(hm);
        let mut executor = make_executor(hook_manager);
        executor.set_state_handle(Some(Arc::new(RwLock::new("open".to_string()))));

        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = crate::agent::ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("raw-1"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: None,
        };
        let err = executor
            .execute_with_hooks_raw(
                &context,
                "raw-1",
                "start_shell_session",
                serde_json::json!({"command": "echo hello"}),
            )
            .await
            .expect_err("hook should block the raw entry point");
        assert_eq!(err.code.as_deref(), Some("hook_blocked"));
        assert!(
            err.message.contains("blocked by hook"),
            "unexpected message: {}",
            err.message
        );
    }

    /// A stub tool returning a fixed ToolOutput so the wrapping test can
    /// compare wrapped output against a hand-built JSON payload.
    struct FixedOutputTool;

    #[async_trait::async_trait]
    impl crate::tools::Tool for FixedOutputTool {
        fn name(&self) -> &str {
            "fixed_output_stub"
        }
        fn description(&self) -> &str {
            "returns a fixed ToolOutput"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            let _ = _input;
            let mut out = crate::tools::ToolOutput::text("hello world");
            out.metadata
                .insert("files_changed".to_string(), serde_json::json!(["a.rs"]));
            Ok(out)
        }
    }

    fn make_executor_with_stub(hook_manager: Arc<HookManager>) -> ToolExecutor {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Box::new(FixedOutputTool));
        let policy = ToolPermissionPolicy::new(std::path::PathBuf::from("."));
        ToolExecutor::new(registry, policy).with_hooks(hook_manager)
    }

    /// RED: execute_with_hooks wrapping output must be byte-identical to a
    /// hand-constructed wrapper JSON built from the raw ToolOutput.
    #[tokio::test]
    async fn execute_with_hooks_wrapping_is_lossless() {
        let executor = make_executor_with_stub(Arc::new(HookManager::default()));

        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = crate::agent::ToolContext {
            agent: &root,
            invocation_id: crate::agent::ToolInvocationId::new("wrap-1"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: None,
        };

        let raw = executor
            .execute_with_hooks_raw(
                &context,
                "wrap-1",
                "fixed_output_stub",
                serde_json::json!({}),
            )
            .await
            .expect("raw execution should succeed");
        let expected = serde_json::json!({
            "success": true,
            "output_type": raw.output_type,
            "content": raw.content,
            "metadata": raw.model_metadata()
        })
        .to_string();

        let wrapped = executor
            .execute_with_hooks(
                &context,
                "wrap-1",
                "fixed_output_stub",
                serde_json::json!({}),
            )
            .await;
        assert_eq!(
            wrapped.content.unwrap_or_default(),
            expected,
            "execute_with_hooks wrapping must be byte-identical to the hand-built wrapper JSON"
        );
    }

    fn injection_hook(content: &str, priority: u8) -> HookDefinition {
        HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some("fixed_output_stub".to_string()),
            when_state: None,
            actions: vec![HookAction::InjectContext {
                source: crate::runtime::hooks::ContextSource::Inline(content.to_string()),
                priority,
                visibility: crate::runtime::hooks::LayerVisibility::Internal,
            }],
        }
    }

    fn stub_context<'a>(
        root: &'a crate::agent::AgentExecutionContext,
    ) -> crate::agent::ToolContext<'a> {
        crate::agent::ToolContext {
            agent: root,
            invocation_id: crate::agent::ToolInvocationId::new("injection-test"),
            origin_turn_id: None,
            workdir: None,
            effective_mode: crate::sandbox::EffectiveMode::default(),
            checkpoint: None,
        }
    }

    #[tokio::test]
    async fn pre_tool_use_injection_is_prepended_to_raw_tool_content() {
        let mut hooks = HookManager::default();
        hooks.register_workflow_hooks(vec![injection_hook("follow the injected rule", 10)]);
        let executor = make_executor_with_stub(Arc::new(hooks));
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = stub_context(&root);

        let output = executor
            .execute_with_hooks_raw(
                &context,
                "inject-1",
                "fixed_output_stub",
                serde_json::json!({}),
            )
            .await
            .expect("injection must not block tool execution");

        assert!(output.content.starts_with("<system-reminder>\n"));
        assert!(output.content.contains("follow the injected rule"));
        assert!(output
            .content
            .contains("Contents of hook:PreToolUse:0 (dynamic hook injection):"));
        assert!(output.content.ends_with("hello world"));
    }

    #[tokio::test]
    async fn no_pre_tool_use_injection_preserves_raw_content_bytes() {
        let executor = make_executor_with_stub(Arc::new(HookManager::default()));
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = stub_context(&root);

        let output = executor
            .execute_with_hooks_raw(
                &context,
                "inject-2",
                "fixed_output_stub",
                serde_json::json!({}),
            )
            .await
            .expect("tool execution should succeed");

        assert_eq!(output.content.as_bytes(), b"hello world");
    }

    #[tokio::test]
    async fn denied_pre_tool_use_returns_error_without_injected_content() {
        let mut hooks = HookManager::default();
        hooks.register_workflow_hooks(vec![
            injection_hook("must not leak into denial", 10),
            HookDefinition {
                event: HookEvent::PreToolUse,
                matcher: Some("fixed_output_stub".to_string()),
                when_state: None,
                actions: vec![HookAction::Command {
                    command: "exit 2".to_string(),
                    timeout_secs: 5,
                }],
            },
        ]);
        let executor = make_executor_with_stub(Arc::new(hooks));
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = stub_context(&root);

        let error = executor
            .execute_with_hooks_raw(
                &context,
                "inject-3",
                "fixed_output_stub",
                serde_json::json!({}),
            )
            .await
            .expect_err("deny hook must stop tool execution");

        assert_eq!(error.code.as_deref(), Some("hook_blocked"));
        assert!(!error.message.contains("must not leak into denial"));
        assert!(!error.message.contains("<system-reminder>"));
    }

    #[tokio::test]
    async fn pre_tool_use_injections_are_rendered_in_priority_order() {
        let mut hooks = HookManager::default();
        hooks.register_workflow_hooks(vec![
            injection_hook("low priority fragment", 30),
            injection_hook("high priority fragment", 5),
        ]);
        let executor = make_executor_with_stub(Arc::new(hooks));
        let root = crate::agent::AgentExecutionContext::root(crate::agent::SessionId::new("test"));
        let context = stub_context(&root);

        let output = executor
            .execute_with_hooks_raw(
                &context,
                "inject-4",
                "fixed_output_stub",
                serde_json::json!({}),
            )
            .await
            .expect("injection must not block tool execution");

        let high = output.content.find("high priority fragment").unwrap();
        let low = output.content.find("low priority fragment").unwrap();
        assert!(
            high < low,
            "priority 5 must render before priority 30: {}",
            output.content
        );
    }
}
