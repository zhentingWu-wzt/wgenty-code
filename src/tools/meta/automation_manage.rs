use std::collections::HashMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::daemon::automations::handlers::{
    Actor, AutomationService, CreateAutomationRequest, ManagementError,
};
use crate::daemon::automations::model::PermissionModeSetting;
use crate::daemon::state::DaemonState;
use crate::tools::{Tool, ToolError, ToolOutput};

/// In-process agent adapter for the daemon's single automation service.
///
/// The tool owns no store and performs no HTTP self-call. Its only caller
/// identity is the trusted `Actor::Agent` selected below; request JSON cannot
/// select a session, user, or other actor.
pub struct AutomationManageTool {
    service: AutomationService,
    // Kept as the daemon-lifetime boundary. The service already owns the same
    // shared stores; this weak handle avoids introducing a registry -> state
    // ownership cycle if later operations need the trusted daemon context.
    state: Weak<DaemonState>,
}

impl AutomationManageTool {
    pub fn new(service: AutomationService, state: Weak<DaemonState>) -> Self {
        Self { service, state }
    }

    fn state(&self) -> Result<Arc<DaemonState>, ToolError> {
        self.state.upgrade().ok_or_else(|| {
            ToolError::coded(
                "automation daemon state is no longer available",
                "automation_internal",
            )
        })
    }

    fn bad_request(message: impl Into<String>) -> ToolError {
        ToolError::coded(message, "automation_bad_request")
    }

    fn required_id(input: &Value) -> Result<&str, ToolError> {
        match input.get("id") {
            Some(Value::String(id)) if !id.trim().is_empty() => Ok(id),
            Some(Value::String(_)) | None => Err(Self::bad_request(
                "a non-empty string `id` is required for this operation",
            )),
            Some(_) => Err(Self::bad_request("`id` must be a string")),
        }
    }
    fn map_error(error: ManagementError) -> ToolError {
        let (message, code) = match error {
            ManagementError::BadRequest(message) => (message, "automation_bad_request"),
            ManagementError::NotFound(message) => (message, "automation_not_found"),
            ManagementError::Conflict(message) => (message, "automation_conflict"),
            ManagementError::Internal(message) => (message, "automation_internal"),
        };
        ToolError::coded(message, code)
    }

    fn output(value: Value) -> Result<ToolOutput, ToolError> {
        let content = serde_json::to_string(&value).map_err(|error| {
            ToolError::coded(
                format!("failed to serialize automation response: {error}"),
                "automation_internal",
            )
        })?;
        Ok(ToolOutput {
            output_type: "json".to_string(),
            content,
            metadata: HashMap::new(),
        })
    }

    fn validate_input(input: &Value) -> Result<(), ToolError> {
        let object = input
            .as_object()
            .ok_or_else(|| Self::bad_request("input must be a JSON object"))?;
        let allowed = ["op", "id", "run_id", "automation", "allow_yolo"];
        if let Some(field) = object
            .keys()
            .find(|field| !allowed.contains(&field.as_str()))
        {
            return Err(Self::bad_request(format!(
                "unknown field `{field}`; allowed fields: op, id, run_id, automation, allow_yolo"
            )));
        }
        let op = object
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| Self::bad_request("`op` is required and must be a string"))?;
        if ![
            "create", "list", "show", "pause", "resume", "remove", "run", "runs",
        ]
        .contains(&op)
        {
            return Err(Self::bad_request(format!(
                "unknown automation operation `{op}`"
            )));
        }
        for field in ["id", "run_id"] {
            if let Some(value) = object.get(field) {
                if !value.is_string() {
                    return Err(Self::bad_request(format!("`{field}` must be a string")));
                }
            }
        }
        if let Some(value) = object.get("allow_yolo") {
            if !value.is_boolean() {
                return Err(Self::bad_request("`allow_yolo` must be a boolean"));
            }
        }
        if op == "create" {
            match object.get("automation") {
                Some(Value::Object(_)) => {}
                Some(Value::Null) | None => {
                    return Err(Self::bad_request(
                        "`automation` object is required for create",
                    ));
                }
                Some(_) => return Err(Self::bad_request("`automation` must be an object")),
            }
        } else if object.contains_key("automation") {
            return Err(Self::bad_request(
                "`automation` is only valid for the create operation",
            ));
        }
        Ok(())
    }

    async fn create(&self, input: &Value) -> Result<ToolOutput, ToolError> {
        let mut automation = input["automation"].clone();
        // Session identity is never part of the tool contract. Ignore a model
        // supplied value rather than threading it into a target or actor.
        if let Some(object) = automation.as_object_mut() {
            object.remove("session_id");
        }
        let mut request: CreateAutomationRequest = serde_json::from_value(automation)
            .map_err(|error| Self::bad_request(format!("invalid automation: {error}")))?;
        request.allow_yolo = input
            .get("allow_yolo")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // Actor::Agent is authoritative. The service, not this adapter, owns
        // disabled/created_by/permission_mode enforcement and all validation.
        let created = self
            .service
            .create(request, Actor::Agent)
            .await
            .map_err(Self::map_error)?;
        debug_assert!(!created.enabled && created.created_by == "agent");
        debug_assert_eq!(created.permission_mode, PermissionModeSetting::Propose);
        Self::output(json!({
            "automation": created,
            "message": "已创建但默认关闭，需人工通过 CLI/API/Web 开启 (human enable required)."
        }))
    }
}

#[async_trait]
impl Tool for AutomationManageTool {
    fn name(&self) -> &str {
        "automation_manage"
    }

    fn description(&self) -> &str {
        "Manage daemon automations through the shared automation service. Agent-created \
         automations stay disabled and use propose mode; a human must enable them explicitly."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["create", "list", "show", "pause", "resume", "remove", "run", "runs"],
                    "description": "Management operation. This tool has no rerun operation."
                },
                "id": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Automation id; required by show/pause/resume/remove/run/runs."
                },
                "run_id": {
                    "type": "string",
                    "description": "Reserved run identifier; rerun is not exposed by this tool."
                },
                "automation": {
                    "type": "object",
                    "description": "CreateAutomationRequest for create. enabled and created_by cannot be forged."
                },
                "allow_yolo": {
                    "type": "boolean",
                    "description": "Yolo acknowledgement passed to the service; agents still cannot request yolo."
                }
            },
            "required": ["op"]
        })
    }

    fn is_read_only(&self) -> bool {
        false
    }

    async fn execute(&self, input: Value) -> Result<ToolOutput, ToolError> {
        Self::validate_input(&input)?;
        let op = input["op"].as_str().expect("validated operation");
        match op {
            "create" => self.create(&input).await,
            "list" => {
                let automations = self.service.list().await.map_err(Self::map_error)?;
                Self::output(json!({"automations": automations}))
            }
            "show" => {
                let id = Self::required_id(&input)?;
                let automation = self.service.get(id).await.map_err(Self::map_error)?;
                Self::output(json!({"automation": automation}))
            }
            "pause" | "resume" => {
                let id = Self::required_id(&input)?;
                let automation = if op == "pause" {
                    self.service.pause(id, Actor::Agent).await
                } else {
                    self.service.resume(id, Actor::Agent).await
                }
                .map_err(Self::map_error)?;
                Self::output(json!({"automation": automation}))
            }
            "remove" => {
                let id = Self::required_id(&input)?;
                let automation = self.service.delete(id).await.map_err(Self::map_error)?;
                Self::output(json!({"automation": automation}))
            }
            "run" => {
                let id = Self::required_id(&input)?;
                let _state = self.state()?;
                let run = self.service.run_now(id).await.map_err(Self::map_error)?;
                Self::output(json!({"run": run}))
            }
            "runs" => {
                let id = Self::required_id(&input)?;
                let runs = self.service.runs(id, None).await.map_err(Self::map_error)?;
                Self::output(json!({"runs": runs}))
            }
            _ => unreachable!("validated operation"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AutomationManageTool;
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use crate::tools::{Tool, ToolOutput};
    use serde_json::{json, Value};
    use std::sync::Arc;

    async fn automation_test_state() -> (Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let app = AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        (Arc::new(DaemonState::new(app).await), temp)
    }

    fn test_tool(state: &Arc<DaemonState>) -> AutomationManageTool {
        AutomationManageTool::new(state.automation_service(), Arc::downgrade(state))
    }

    fn sample_create_json() -> Value {
        json!({
            "name": "standup",
            "when": {"kind": "cron", "expr": "0 9 * * *", "tz": "Asia/Shanghai"},
            "prompt": "summarize yesterday",
            "target": {"kind": "workspace", "path": "/tmp"}
        })
    }

    async fn invoke(tool: &AutomationManageTool, input: Value) -> Value {
        let output: ToolOutput = tool.execute(input).await.expect("tool call");
        assert_eq!(output.output_type, "json");
        serde_json::from_str(&output.content).expect("JSON tool output")
    }

    async fn create_disabled(tool: &AutomationManageTool) -> Value {
        let created = invoke(
            tool,
            json!({"op": "create", "automation": sample_create_json()}),
        )
        .await;
        assert_eq!(created["automation"]["enabled"], false);
        created["automation"].clone()
    }

    #[tokio::test]
    async fn tool_pause_resume_remove_run_and_runs_share_service() {
        let (state, _temp) = automation_test_state().await;
        let tool = test_tool(&state);
        let created = create_disabled(&tool).await;
        let id = created["id"].as_str().unwrap();

        // An agent may pause but must not enable an automation; a human
        // resumes it (the tool's `resume` is rejected with a bad-request).
        let resumed = tool
            .execute(json!({"op": "resume", "id": id}))
            .await
            .expect_err("agent resume must be rejected");
        assert_eq!(resumed.code.as_deref(), Some("automation_bad_request"));
        assert!(
            !state
                .automation_store
                .get(id)
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        state
            .automation_service()
            .resume(id, crate::daemon::automations::handlers::Actor::User)
            .await
            .unwrap();
        let paused = invoke(&tool, json!({"op": "pause", "id": id})).await;
        assert_eq!(paused["automation"]["enabled"], false);
        assert_eq!(
            invoke(&tool, json!({"op": "list"})).await["automations"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            invoke(&tool, json!({"op": "show", "id": id})).await["automation"]["name"],
            created["name"]
        );

        let run = invoke(&tool, json!({"op": "run", "id": id})).await;
        assert_eq!(run["run"]["automation_id"], id);
        assert_eq!(run["run"]["status"], "running");
        assert!(run["run"]["run_id"].as_str().is_some());
        let runs = invoke(&tool, json!({"op": "runs", "id": id})).await;
        assert_eq!(runs["runs"].as_array().unwrap().len(), 1);
        assert_eq!(runs["runs"][0]["run_id"], run["run"]["run_id"]);

        let removed = invoke(&tool, json!({"op": "remove", "id": id})).await;
        assert_eq!(removed["automation"]["id"], id);
        assert!(state.automation_store.get(id).await.unwrap().is_none());
        assert!(state
            .automation_runs
            .recent(id, 10)
            .await
            .expect("run history remains in the shared RunLog after definition removal")
            .iter()
            .any(|record| record.run_id == run["run"]["run_id"]));
    }

    #[tokio::test]
    async fn service_errors_are_not_swallowed_and_have_stable_codes() {
        let (state, _temp) = automation_test_state().await;
        let tool = test_tool(&state);
        for op in ["show", "pause", "resume", "remove", "run", "runs"] {
            let error = tool
                .execute(json!({"op": op, "id": "missing"}))
                .await
                .expect_err("missing automation must fail");
            assert_eq!(error.code.as_deref(), Some("automation_not_found"), "{op}");
            assert!(error.message.contains("missing"), "{op}: {}", error.message);
            assert_eq!(error.exit_code, None);
        }
    }

    #[tokio::test]
    async fn registry_tool_executes_against_the_same_daemon_stores() {
        let (state, _temp) = automation_test_state().await;
        state.start_automation_scheduler();
        let tool = state
            .tool_registry
            .get("automation_manage")
            .expect("registered");
        let output = tool
            .execute(json!({"op": "create", "automation": sample_create_json()}))
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&output.content).unwrap();
        let id = value["automation"]["id"].as_str().unwrap();
        assert!(state.automation_store.get(id).await.unwrap().is_some());
        assert_eq!(
            state.automation_service().get(id).await.unwrap().created_by,
            "agent"
        );
    }

    #[tokio::test]
    async fn agent_create_is_always_disabled_and_requires_human_enable() {
        let (state, _temp) = automation_test_state().await;
        let tool = test_tool(&state);
        assert_eq!(tool.name(), "automation_manage");
        assert!(!tool.is_read_only());

        let mut automation = sample_create_json();
        automation["enabled"] = json!(true);
        automation["session_id"] = json!("forged-session");
        let out = tool
            .execute(json!({"op": "create", "automation": automation, "allow_yolo": false}))
            .await
            .unwrap();
        assert_eq!(out.output_type, "json");
        let value: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(value["automation"]["enabled"], false);
        assert_eq!(value["automation"]["created_by"], "agent");
        assert_eq!(value["automation"]["permission_mode"], "propose");
        let message = value["message"].as_str().unwrap();
        assert!(
            message.contains("human") || message.contains("人工"),
            "{message}"
        );
        assert!(tool.input_schema()["properties"]["op"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("runs")));
    }

    #[tokio::test]
    async fn invalid_cron_from_the_real_service_maps_to_bad_request() {
        let (state, temp) = automation_test_state().await;
        let tool = test_tool(&state);
        let mut automation = sample_create_json();
        automation["when"]["expr"] = json!("not a cron");

        let error = tool
            .execute(json!({"op": "create", "automation": automation}))
            .await
            .expect_err("the shared service must reject invalid cron");
        assert_eq!(error.code.as_deref(), Some("automation_bad_request"));
        assert_eq!(error.exit_code, None);
        assert!(!temp.path().join("automations.json").exists());
    }

    #[tokio::test]
    async fn controlled_store_failure_maps_to_internal_error() {
        let (state, temp) = automation_test_state().await;
        let tool = test_tool(&state);
        let store_path = temp.path().join(".wgenty-code/automations.json");
        std::fs::create_dir_all(store_path.parent().unwrap()).expect("controlled store parent");
        std::fs::create_dir(&store_path).expect("controlled store read failure");

        let error = tool
            .execute(json!({"op": "create", "automation": sample_create_json()}))
            .await
            .expect_err("the store failure must reach the tool boundary");
        assert_eq!(error.code.as_deref(), Some("automation_internal"));
        assert_eq!(error.exit_code, None);
        assert!(error.message.contains("automations.json"));
    }

    #[tokio::test]
    async fn schema_rejects_invalid_operations_and_arguments() {
        let (state, _temp) = automation_test_state().await;
        let tool = test_tool(&state);
        let schema = tool.input_schema();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["op"]));
        assert_eq!(
            schema["properties"]["op"]["enum"],
            json!(["create", "list", "show", "pause", "resume", "remove", "run", "runs"])
        );
        assert!(!schema["properties"]["op"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("rerun")));

        for input in [
            json!({}),
            json!({"op": "rerun", "run_id": "r-1"}),
            json!({"op": "list", "unexpected": true}),
            json!({"op": "create"}),
            json!({"op": "create", "automation": null}),
            json!({"op": "create", "automation": sample_create_json(), "allow_yolo": "yes"}),
            json!({"op": "show"}),
            json!({"op": "show", "id": 42}),
            json!({"op": "run"}),
            json!({"op": "runs"}),
            json!({"op": "runs", "id": "a-1", "run_id": 42}),
            json!({"op": "pause", "id": ""}),
        ] {
            let error = tool
                .execute(input)
                .await
                .expect_err("input must be rejected");
            assert_eq!(error.code.as_deref(), Some("automation_bad_request"));
            assert_eq!(error.exit_code, None);
        }
    }

    #[tokio::test]
    async fn yolo_agent_create_is_rejected_not_silently_downgraded() {
        let (state, temp) = automation_test_state().await;
        let tool = test_tool(&state);
        let mut automation = sample_create_json();
        automation["permission_mode"] = json!("yolo");
        let error = tool
            .execute(json!({"op": "create", "automation": automation, "allow_yolo": true}))
            .await
            .expect_err("agent yolo request must fail");
        assert_eq!(error.code.as_deref(), Some("automation_bad_request"));
        assert!(error.message.contains("yolo"), "{}", error.message);
        assert!(state.automation_store.list().await.unwrap().is_empty());
        assert!(!temp.path().join("automations.json").exists());
    }
}
