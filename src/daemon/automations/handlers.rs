//! Automation management service and protected HTTP handlers.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::model::{
    Automation, PermissionModeSetting, Precheck, ReportTo, RunFlag, RunRecord, RunStatus,
    SessionPolicy, Target, When,
};
use super::runner::{execute_run, prepare_run, RunInvocation};
use super::store::{AutomationStore, RunLog};
use crate::daemon::global_events::GlobalEventKind;
use crate::daemon::state::DaemonState;

/// Trusted caller identity, selected by the entry point rather than request JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Actor {
    User,
    Agent,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateAutomationRequest {
    pub name: String,
    pub when: When,
    pub prompt: String,
    pub target: Target,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub session_policy: Option<SessionPolicy>,
    #[serde(default)]
    pub report_to: Option<ReportTo>,
    #[serde(default)]
    pub permission_mode: Option<PermissionModeSetting>,
    #[serde(default)]
    pub precheck: Option<Precheck>,
    #[serde(default)]
    pub missed_run_grace_minutes: Option<i64>,
    #[serde(default)]
    pub allow_yolo: bool,
}

fn deserialize_precheck<'de, D>(deserializer: D) -> Result<Option<Option<Precheck>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::deserialize(deserializer).map(Some)
}

impl Default for CreateAutomationRequest {
    fn default() -> Self {
        Self {
            name: String::new(),
            when: When::Now,
            prompt: String::new(),
            target: Target::Workspace {
                path: String::new(),
            },
            enabled: None,
            session_policy: None,
            report_to: None,
            permission_mode: None,
            precheck: None,
            missed_run_grace_minutes: None,
            allow_yolo: false,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchAutomationRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub when: Option<When>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub session_policy: Option<SessionPolicy>,
    #[serde(default)]
    pub report_to: Option<ReportTo>,
    #[serde(default)]
    pub permission_mode: Option<PermissionModeSetting>,
    #[serde(default, deserialize_with = "deserialize_precheck")]
    pub precheck: Option<Option<Precheck>>,
    #[serde(default)]
    pub missed_run_grace_minutes: Option<i64>,
    #[serde(default)]
    pub allow_yolo: bool,
}

#[derive(Debug)]
pub enum ManagementError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for ManagementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(message)
            | Self::NotFound(message)
            | Self::Conflict(message)
            | Self::Internal(message) => f.write_str(message),
        }
    }
}

impl ManagementError {
    fn internal(error: anyhow::Error) -> Self {
        Self::Internal(format!("{error:#}"))
    }

    fn validate(automation: &Automation) -> Result<(), Self> {
        automation
            .validate()
            .map_err(|error| Self::BadRequest(error.to_string()))
    }

    fn confirm_yolo(automation: &Automation, allow_yolo: bool) -> Result<(), Self> {
        if automation.permission_mode == PermissionModeSetting::Yolo && !allow_yolo {
            return Err(Self::BadRequest(
                "permission_mode=yolo requires allow_yolo=true in the same request".into(),
            ));
        }
        Ok(())
    }
}

impl IntoResponse for ManagementError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            Self::NotFound(message) => (StatusCode::NOT_FOUND, message),
            Self::Conflict(message) => (StatusCode::CONFLICT, message),
            Self::Internal(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        (status, Json(serde_json::json!({"error": message}))).into_response()
    }
}

/// JSON body extractor whose failures are the same 400 as a body that parses
/// but fails validation. Axum's `Json` answers 422 for a well-formed body that
/// does not match the request type (for example a forged `created_by`); the
/// automation API reports every rejected body as `BadRequest`.
pub struct ApiJson<T>(pub T);

#[async_trait::async_trait]
impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ManagementError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(ManagementError::BadRequest(reject(rejection))),
        }
    }
}

fn reject(rejection: JsonRejection) -> String {
    match rejection {
        JsonRejection::JsonDataError(error) => error.body_text(),
        JsonRejection::JsonSyntaxError(error) => error.body_text(),
        JsonRejection::MissingJsonContentType(_) => {
            "expected a request with Content-Type: application/json".to_string()
        }
        other => other.to_string(),
    }
}

pub struct AutomationService {
    state: Weak<DaemonState>,
    pub store: Arc<AutomationStore>,
    pub runs: Arc<RunLog>,
}

/// Apply only the fields this request carries onto a stored definition. Server
/// bookkeeping (`id`, `created_by`, `created_at`, `last_run_at`,
/// `last_session_id`) is never a request field, so a PATCH carries it through
/// unchanged.
fn merge_patch(mut base: Automation, request: &PatchAutomationRequest) -> Automation {
    if let Some(value) = &request.name {
        base.name = value.clone();
    }
    if let Some(value) = &request.when {
        base.when = value.clone();
    }
    if let Some(value) = &request.prompt {
        base.prompt = value.clone();
    }
    if let Some(value) = &request.target {
        base.target = value.clone();
    }
    if let Some(value) = request.enabled {
        base.enabled = value;
    }
    if let Some(value) = request.session_policy {
        base.session_policy = value;
    }
    if let Some(value) = request.report_to {
        base.report_to = value;
    }
    if let Some(value) = request.permission_mode {
        base.permission_mode = value;
    }
    if let Some(value) = &request.precheck {
        base.precheck = value.clone();
    }
    if let Some(value) = request.missed_run_grace_minutes {
        base.missed_run_grace_minutes = value;
    }
    base.updated_at = Utc::now();
    base
}

impl AutomationService {
    pub fn new(state: Arc<DaemonState>) -> Self {
        Self {
            store: state.automation_store.clone(),
            runs: state.automation_runs.clone(),
            state: Arc::downgrade(&state),
        }
    }

    fn missing(id: &str) -> ManagementError {
        ManagementError::NotFound(format!("automation {id} not found"))
    }

    fn changed(&self, id: &str, action: &str) {
        if let Some(state) = self.state.upgrade() {
            state.broadcast_global(
                GlobalEventKind::AutomationChanged,
                serde_json::json!({"automation_id": id, "action": action}),
            );
        }
    }

    fn daemon_state(&self) -> Result<Arc<DaemonState>, ManagementError> {
        self.state.upgrade().ok_or_else(|| {
            ManagementError::Internal("automation daemon state is no longer available".into())
        })
    }

    pub async fn list(&self) -> Result<Vec<Automation>, ManagementError> {
        self.store.list().await.map_err(ManagementError::internal)
    }

    pub async fn get(&self, id: &str) -> Result<Automation, ManagementError> {
        self.store
            .get(id)
            .await
            .map_err(ManagementError::internal)?
            .ok_or_else(|| Self::missing(id))
    }

    pub async fn create(
        &self,
        request: CreateAutomationRequest,
        actor: Actor,
    ) -> Result<Automation, ManagementError> {
        if actor == Actor::Agent && request.permission_mode == Some(PermissionModeSetting::Yolo) {
            return Err(ManagementError::BadRequest(
                "agents may not request permission_mode=yolo; omit it to use propose".into(),
            ));
        }
        let mut value = Automation::new(request.name, request.when, request.prompt, request.target);
        value.enabled = match actor {
            Actor::User => request.enabled.unwrap_or(false),
            Actor::Agent => false,
        };
        value.session_policy = request.session_policy.unwrap_or_default();
        value.report_to = request.report_to.unwrap_or_default();
        value.permission_mode = match actor {
            Actor::User => request.permission_mode.unwrap_or_default(),
            Actor::Agent => PermissionModeSetting::Propose,
        };
        value.precheck = request.precheck;
        value.missed_run_grace_minutes = request.missed_run_grace_minutes.unwrap_or(0);
        value.created_by = match actor {
            Actor::User => "user",
            Actor::Agent => "agent",
        }
        .into();
        ManagementError::validate(&value)?;
        ManagementError::confirm_yolo(&value, request.allow_yolo)?;
        let created = self
            .store
            .insert(value)
            .await
            .map_err(ManagementError::internal)?;
        self.changed(&created.id, "created");
        if created.when == When::Now {
            // Spec: a `Now` automation fires immediately once after creation
            // and is never scanned by the periodic tick. The definition is
            // already persisted, so a failure to start the run must not turn
            // the create into an error (nor roll back the definition) — log
            // it and still return the created automation.
            match self.daemon_state() {
                Ok(state) => {
                    let prompt = created.prompt.clone();
                    let prepared =
                        prepare_run(state.clone(), created.clone(), Utc::now(), BTreeSet::new())
                            .await;
                    match prepared {
                        Ok(invocation) => {
                            if let Err(error) = execute_prepared(state, invocation, prompt).await {
                                tracing::warn!(
                                    automation_id = %created.id,
                                    error = %error,
                                    "failed to start the initial run for a Now automation"
                                );
                            }
                        }
                        Err(error) => tracing::warn!(
                            automation_id = %created.id,
                            error = %error,
                            "failed to prepare the initial run for a Now automation"
                        ),
                    }
                }
                Err(error) => tracing::warn!(
                    automation_id = %created.id,
                    error = %error,
                    "daemon state unavailable; skipped the initial run for a Now automation"
                ),
            }
        }
        Ok(created)
    }

    pub async fn patch(
        &self,
        id: &str,
        request: PatchAutomationRequest,
    ) -> Result<Automation, ManagementError> {
        // Reject before the store is touched at all: the same merge is derived
        // again inside the write lock below, so a rejection that only appears
        // on the freshest snapshot is still refused and never persisted.
        let preview = merge_patch(self.get(id).await?, &request);
        ManagementError::validate(&preview)?;
        ManagementError::confirm_yolo(&preview, request.allow_yolo)?;

        // The merge happens inside the store's read-modify-write lock and only
        // applies this request's fields to the freshest definition, so two
        // concurrent PATCHes of different fields cannot lose each other's
        // change. A rejection detected here leaves the stored record untouched.
        let failure: Arc<std::sync::Mutex<Option<ManagementError>>> =
            Arc::new(std::sync::Mutex::new(None));
        let recorded = failure.clone();
        let applied = request.clone();
        let updated = self
            .store
            .update(id, move |stored| {
                let merged = merge_patch(stored.clone(), &applied);
                let verdict = ManagementError::validate(&merged)
                    .and_then(|()| ManagementError::confirm_yolo(&merged, applied.allow_yolo));
                match verdict {
                    Ok(()) => *stored = merged,
                    Err(error) => *recorded.lock().unwrap() = Some(error),
                }
            })
            .await;
        if let Some(error) = failure.lock().unwrap().take() {
            return Err(error);
        }
        // The definition may have been deleted between the preview read and
        // the locked update; answer 404 like `set_enabled` instead of 500.
        let updated = updated.map_err(|error| {
            if error.to_string() == format!("automation {id} not found") {
                Self::missing(id)
            } else {
                ManagementError::internal(error)
            }
        })?;
        self.changed(id, "updated");
        Ok(updated)
    }

    async fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        actor: Actor,
    ) -> Result<Automation, ManagementError> {
        // Look up first so a missing id still answers 404 rather than 400.
        self.get(id).await?;
        // Enabling is a human decision: an agent may pause, but must not
        // flip an automation back to enabled (mirrors the create rule that
        // agent-created automations start disabled).
        if enabled && actor == Actor::Agent {
            return Err(ManagementError::BadRequest(
                "agents may not enable an automation; a human must resume it".into(),
            ));
        }
        let updated = self.store.set_enabled(id, enabled).await.map_err(|error| {
            if error.to_string() == format!("automation {id} not found") {
                Self::missing(id)
            } else {
                ManagementError::internal(error)
            }
        })?;
        self.changed(id, if enabled { "resumed" } else { "paused" });
        Ok(updated)
    }

    pub async fn pause(&self, id: &str, actor: Actor) -> Result<Automation, ManagementError> {
        self.set_enabled(id, false, actor).await
    }

    pub async fn resume(&self, id: &str, actor: Actor) -> Result<Automation, ManagementError> {
        self.set_enabled(id, true, actor).await
    }

    pub async fn delete(&self, id: &str) -> Result<Automation, ManagementError> {
        let existing = self.get(id).await?;
        if !self
            .store
            .remove(id)
            .await
            .map_err(ManagementError::internal)?
        {
            return Err(Self::missing(id));
        }
        self.changed(id, "deleted");
        Ok(existing)
    }

    pub async fn runs(
        &self,
        id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<RunRecord>, ManagementError> {
        self.get(id).await?;
        self.runs
            .recent(id, limit.unwrap_or(200).min(1000))
            .await
            .map_err(ManagementError::internal)
    }

    pub async fn run_now(&self, id: &str) -> Result<RunRecord, ManagementError> {
        run_now(self.daemon_state()?, id).await
    }

    pub async fn rerun(&self, run_id: &str) -> Result<RunRecord, ManagementError> {
        rerun_run(self.daemon_state()?, run_id).await
    }
}

pub fn rerun_prompt(scheduled_for: DateTime<Utc>, prompt: &str) -> String {
    format!(
        "本次为补跑，原计划时间为 {}\n\n{}",
        scheduled_for.to_rfc3339(),
        prompt
    )
}

async fn execute_prepared(
    state: Arc<DaemonState>,
    invocation: RunInvocation,
    prompt: String,
) -> Result<RunRecord, ManagementError> {
    let record = invocation.record.clone();
    let run_id = record.run_id.clone();
    let automation_id = record.automation_id.clone();
    tokio::spawn(async move {
        if let Err(error) = execute_run(state, invocation, true, prompt).await {
            tracing::warn!(error = format!("{error:#}"), %run_id, %automation_id, "manual automation execution failed");
        }
    });
    Ok(record)
}

pub async fn run_now(state: Arc<DaemonState>, id: &str) -> Result<RunRecord, ManagementError> {
    let automation = state
        .automation_store
        .get(id)
        .await
        .map_err(ManagementError::internal)?
        .ok_or_else(|| AutomationService::missing(id))?;
    let prompt = automation.prompt.clone();
    let invocation = prepare_run(
        state.clone(),
        automation,
        Utc::now(),
        [RunFlag::Manual].into_iter().collect(),
    )
    .await
    .map_err(ManagementError::internal)?;
    let record = execute_prepared(state.clone(), invocation, prompt).await?;
    state.broadcast_global(
        GlobalEventKind::AutomationChanged,
        serde_json::json!({"automation_id": id, "action": "run", "run_id": record.run_id}),
    );
    Ok(record)
}

pub async fn rerun_run(
    state: Arc<DaemonState>,
    run_id: &str,
) -> Result<RunRecord, ManagementError> {
    let original = state
        .automation_runs
        .get(run_id)
        .await
        .map_err(ManagementError::internal)?
        .ok_or_else(|| ManagementError::NotFound(format!("automation run {run_id} not found")))?;
    if !matches!(original.status, RunStatus::Failed | RunStatus::Cancelled) {
        return Err(ManagementError::Conflict(format!(
            "automation run {run_id} is {:?}; only failed or cancelled runs can be rerun",
            original.status
        )));
    }
    let automation = state
        .automation_store
        .get(&original.automation_id)
        .await
        .map_err(ManagementError::internal)?
        .ok_or_else(|| AutomationService::missing(&original.automation_id))?;
    let prompt = rerun_prompt(original.scheduled_for, &automation.prompt);
    let invocation = prepare_run(
        state.clone(),
        automation,
        original.scheduled_for,
        [RunFlag::Rerun].into_iter().collect(),
    )
    .await
    .map_err(ManagementError::internal)?;
    let record = execute_prepared(state.clone(), invocation, prompt).await?;
    state.broadcast_global(
        GlobalEventKind::AutomationChanged,
        serde_json::json!({
            "automation_id": original.automation_id,
            "action": "rerun",
            "run_id": record.run_id,
            "source_run_id": run_id,
        }),
    );
    Ok(record)
}

#[derive(Debug, Default, Deserialize)]
pub struct RunsQuery {
    pub limit: Option<usize>,
}

pub async fn list(
    State(state): State<Arc<DaemonState>>,
) -> Result<Json<serde_json::Value>, ManagementError> {
    Ok(Json(serde_json::json!({
        "automations": state.automation_service().list().await?
    })))
}

pub async fn create(
    State(state): State<Arc<DaemonState>>,
    ApiJson(request): ApiJson<CreateAutomationRequest>,
) -> Result<(StatusCode, Json<Automation>), ManagementError> {
    Ok((
        StatusCode::CREATED,
        Json(
            state
                .automation_service()
                .create(request, Actor::User)
                .await?,
        ),
    ))
}

pub async fn get(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<Automation>, ManagementError> {
    Ok(Json(state.automation_service().get(&id).await?))
}

pub async fn patch(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<PatchAutomationRequest>,
) -> Result<Json<Automation>, ManagementError> {
    Ok(Json(state.automation_service().patch(&id, request).await?))
}

pub async fn delete(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ManagementError> {
    state.automation_service().delete(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn pause(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<Automation>, ManagementError> {
    Ok(Json(
        state.automation_service().pause(&id, Actor::User).await?,
    ))
}

pub async fn resume(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<Json<Automation>, ManagementError> {
    Ok(Json(
        state.automation_service().resume(&id, Actor::User).await?,
    ))
}

pub async fn runs(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<Vec<RunRecord>>, ManagementError> {
    Ok(Json(
        state.automation_service().runs(&id, query.limit).await?,
    ))
}

pub async fn run(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<RunRecord>), ManagementError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(state.automation_service().run_now(&id).await?),
    ))
}

pub async fn rerun(
    State(state): State<Arc<DaemonState>>,
    Path(run_id): Path<String>,
) -> Result<(StatusCode, Json<RunRecord>), ManagementError> {
    Ok((
        StatusCode::ACCEPTED,
        Json(state.automation_service().rerun(&run_id).await?),
    ))
}

#[cfg(test)]
mod tests {
    use super::{Actor, CreateAutomationRequest, ManagementError, PatchAutomationRequest};
    use crate::daemon::automations::model::{
        PermissionModeSetting, Precheck, RunFlag, RunRecord, RunStatus, SessionPolicy, Target, When,
    };
    use crate::daemon::automations::store::{AutomationStore, RunLog};
    use crate::daemon::global_events::GlobalEventKind;
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use chrono::Utc;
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
        let mut state = DaemonState::new(app).await;
        state.automation_store =
            Arc::new(AutomationStore::new(temp.path().join("automations.json")));
        state.automation_runs = Arc::new(RunLog::new(temp.path().join("automations/runs.jsonl")));
        (Arc::new(state), temp)
    }

    fn sample_create_request() -> CreateAutomationRequest {
        CreateAutomationRequest {
            name: "standup".to_string(),
            when: When::Cron {
                expr: "0 9 * * *".to_string(),
                tz: "Asia/Shanghai".to_string(),
            },
            prompt: "summarize yesterday".to_string(),
            target: Target::Workspace {
                path: "/tmp".to_string(),
            },
            enabled: None,
            permission_mode: None,
            allow_yolo: false,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn agent_yolo_create_is_rejected_without_writing_a_definition() {
        let (state, temp) = automation_test_state().await;
        let mut request = sample_create_request();
        request.permission_mode = Some(PermissionModeSetting::Yolo);
        request.allow_yolo = true;

        let error = state
            .automation_service()
            .create(request, Actor::Agent)
            .await
            .expect_err("the service must reject agent yolo requests");
        assert!(matches!(error, ManagementError::BadRequest(_)));
        assert!(state.automation_store.list().await.unwrap().is_empty());
        assert!(!temp.path().join("automations.json").exists());
    }

    #[tokio::test]
    async fn retaining_an_automation_service_does_not_retain_daemon_state() {
        let (state, _temp) = automation_test_state().await;
        let service = state.automation_service();
        let state_lifetime = Arc::downgrade(&state);

        drop(state);

        assert!(
            state_lifetime.upgrade().is_none(),
            "an existing AutomationService must not keep DaemonState alive"
        );
        drop(service);
    }

    #[tokio::test]
    async fn create_defaults_disabled_and_yolo_needs_confirmation() {
        let (state, temp) = automation_test_state().await;
        let service = state.automation_service();
        let created = service
            .create(sample_create_request(), Actor::User)
            .await
            .unwrap();
        assert!(!created.enabled);
        assert_eq!(created.permission_mode, PermissionModeSetting::Propose);
        assert_eq!(created.created_by, "user");

        let mut yolo = sample_create_request();
        yolo.permission_mode = Some(PermissionModeSetting::Yolo);
        let before_yolo = std::fs::read(temp.path().join("automations.json")).unwrap();
        let err = service.create(yolo.clone(), Actor::User).await.unwrap_err();
        assert!(
            matches!(err, ManagementError::BadRequest(ref message) if message.contains("allow_yolo"))
        );
        assert!(!state
            .automation_store
            .list()
            .await
            .unwrap()
            .iter()
            .any(|automation| automation.permission_mode == PermissionModeSetting::Yolo));
        assert_eq!(
            std::fs::read(temp.path().join("automations.json")).unwrap(),
            before_yolo,
            "a rejected yolo create must not append or rewrite definitions"
        );

        yolo.allow_yolo = true;
        let confirmed = service.create(yolo, Actor::User).await.unwrap();
        assert_eq!(confirmed.permission_mode, PermissionModeSetting::Yolo);
        assert!(
            !confirmed.enabled,
            "omitted enabled always defaults to false"
        );
    }

    #[tokio::test]
    async fn invalid_create_cron_or_timezone_never_writes_a_definition() {
        for when in [
            When::Cron {
                expr: "not a cron".to_string(),
                tz: "UTC".to_string(),
            },
            When::Cron {
                expr: "0 9 * * *".to_string(),
                tz: "Mars/Olympus".to_string(),
            },
        ] {
            let (state, temp) = automation_test_state().await;
            let mut request = sample_create_request();
            request.when = when;
            let error = state
                .automation_service()
                .create(request, Actor::User)
                .await
                .unwrap_err();
            assert!(matches!(error, ManagementError::BadRequest(_)));
            assert!(!temp.path().join("automations.json").exists());
            assert!(state.automation_store.list().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn patch_validates_merged_definition_before_write_and_rechecks_yolo() {
        let (state, temp) = automation_test_state().await;
        let service = state.automation_service();
        let original = service
            .create(sample_create_request(), Actor::User)
            .await
            .unwrap();
        let path = temp.path().join("automations.json");
        let before = std::fs::read(&path).unwrap();
        let patch = PatchAutomationRequest {
            when: Some(When::Cron {
                expr: "* * *".to_string(),
                tz: "UTC".to_string(),
            }),
            ..Default::default()
        };
        assert!(matches!(
            service.patch(&original.id, patch).await,
            Err(ManagementError::BadRequest(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            service.store.get(&original.id).await.unwrap().unwrap().when,
            original.when
        );

        let mut request = sample_create_request();
        request.permission_mode = Some(PermissionModeSetting::Yolo);
        request.allow_yolo = true;
        let yolo = service.create(request, Actor::User).await.unwrap();
        let error = service
            .patch(
                &yolo.id,
                PatchAutomationRequest {
                    name: Some("still yolo".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, ManagementError::BadRequest(ref message) if message.contains("allow_yolo"))
        );

        let patched = service
            .patch(
                &yolo.id,
                PatchAutomationRequest {
                    name: Some("confirmed yolo".to_string()),
                    prompt: Some("merged prompt".to_string()),
                    session_policy: Some(SessionPolicy::Reuse),
                    precheck: Some(Some(Precheck {
                        cmd: "true".to_string(),
                        timeout_secs: 1,
                    })),
                    allow_yolo: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(patched.name, "confirmed yolo");
        assert_eq!(patched.prompt, "merged prompt");
        assert_eq!(patched.when, yolo.when);
        assert_eq!(patched.session_policy, SessionPolicy::Reuse);
        assert_eq!(patched.permission_mode, PermissionModeSetting::Yolo);
        assert_eq!(patched.created_at, yolo.created_at);
        assert!(patched.updated_at >= yolo.updated_at);
    }

    #[tokio::test]
    async fn patch_precheck_supports_clear_omit_and_replace() {
        let (state, _temp) = automation_test_state().await;
        let service = state.automation_service();
        let mut create = sample_create_request();
        create.precheck = Some(Precheck {
            cmd: "before".to_string(),
            timeout_secs: 1,
        });
        let original = service.create(create, Actor::User).await.unwrap();

        let omitted: PatchAutomationRequest =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(omitted.precheck, None);
        let unchanged = service.patch(&original.id, omitted).await.unwrap();
        assert_eq!(unchanged.precheck, original.precheck);

        let replacement = serde_json::json!({
            "precheck": {"cmd": "after", "timeout_secs": 2}
        });
        let parsed: PatchAutomationRequest = serde_json::from_value(replacement).unwrap();
        assert!(parsed.precheck.is_some());
        let replaced = service.patch(&original.id, parsed).await.unwrap();
        assert_eq!(
            replaced.precheck,
            Some(Precheck {
                cmd: "after".to_string(),
                timeout_secs: 2,
            })
        );

        let clear: PatchAutomationRequest =
            serde_json::from_value(serde_json::json!({"precheck": null})).unwrap();
        assert_eq!(clear.precheck, Some(None));
        let cleared = service.patch(&original.id, clear).await.unwrap();
        assert_eq!(cleared.precheck, None);
        assert_eq!(
            service
                .store
                .get(&original.id)
                .await
                .unwrap()
                .unwrap()
                .precheck,
            None
        );
    }

    #[tokio::test]
    async fn agent_cannot_resume_an_automation() {
        let (state, _temp) = automation_test_state().await;
        let service = state.automation_service();
        let automation = service
            .create(sample_create_request(), Actor::User)
            .await
            .unwrap();
        assert!(!automation.enabled);

        let error = service
            .resume(&automation.id, Actor::Agent)
            .await
            .expect_err("agents must not be able to enable an automation");
        assert!(matches!(error, ManagementError::BadRequest(_)));
        assert!(
            !service.get(&automation.id).await.unwrap().enabled,
            "a rejected agent resume must not flip enabled"
        );

        // A human may still enable it.
        let enabled = service.resume(&automation.id, Actor::User).await.unwrap();
        assert!(enabled.enabled);
    }

    #[tokio::test]
    async fn actor_owns_safety_fields_and_definition_events_are_sequenced() {
        let (state, _temp) = automation_test_state().await;
        let service = state.automation_service();
        let mut events = state.global_event_hub.subscribe();
        let mut request = sample_create_request();
        request.enabled = Some(true);
        let agent = service.create(request, Actor::Agent).await.unwrap();
        assert!(!agent.enabled, "agent cannot create an enabled automation");
        assert_eq!(agent.permission_mode, PermissionModeSetting::Propose);
        assert_eq!(
            agent.created_by, "agent",
            "source comes from Actor, not JSON"
        );

        let enabled = service.resume(&agent.id, Actor::User).await.unwrap();
        assert!(enabled.enabled);
        let paused = service.pause(&agent.id, Actor::User).await.unwrap();
        assert!(!paused.enabled);
        let deleted = service.delete(&agent.id).await.unwrap();
        assert_eq!(deleted.id, agent.id);
        assert!(matches!(
            service.get(&agent.id).await,
            Err(ManagementError::NotFound(_))
        ));

        let mut previous = 0;
        for action in ["created", "resumed", "paused", "deleted"] {
            let event = events.recv().await.unwrap();
            assert_eq!(event.kind, GlobalEventKind::AutomationChanged);
            assert_eq!(event.data["automation_id"], agent.id);
            assert_eq!(event.data["action"], action);
            assert!(event.seq > previous, "global sequence must increase");
            previous = event.seq;
        }
    }

    #[tokio::test]
    async fn delete_preserves_run_history_and_unknown_ids_are_not_found() {
        let (state, _temp) = automation_test_state().await;
        let service = state.automation_service();
        let automation = service
            .create(sample_create_request(), Actor::User)
            .await
            .unwrap();
        let run = RunRecord {
            run_id: "historic-run".to_string(),
            automation_id: automation.id.clone(),
            scheduled_for: Utc::now(),
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            status: RunStatus::Failed,
            session_id: None,
            worktree_path: None,
            flags: Vec::new(),
            note: None,
        };
        state.automation_runs.append(&run).await.unwrap();
        service.delete(&automation.id).await.unwrap();
        assert_eq!(
            state
                .automation_runs
                .get(&run.run_id)
                .await
                .unwrap()
                .unwrap()
                .run_id,
            run.run_id
        );
        for result in [
            service.get("missing").await.map(|_| ()),
            service.pause("missing", Actor::User).await.map(|_| ()),
            service.delete("missing").await.map(|_| ()),
        ] {
            assert!(matches!(result, Err(ManagementError::NotFound(_))));
        }
    }

    #[tokio::test]
    async fn creating_a_now_automation_fires_once() {
        let (state, _temp) = automation_test_state().await;
        let service = state.automation_service();
        let mut request = sample_create_request();
        request.when = When::Now;
        let created = service.create(request, Actor::User).await.unwrap();
        assert_eq!(created.when, When::Now);

        // The spec says `Now` fires immediately once after creation. The
        // handler is not required to run it synchronously, so poll briefly
        // for the running row the run path appends.
        let runs = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let runs = state
                    .automation_runs
                    .recent(&created.id, 10)
                    .await
                    .unwrap_or_default();
                if !runs.is_empty() {
                    return runs;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("creating a Now automation must start one run");
        assert_eq!(runs.len(), 1);
        assert_ne!(
            runs[0].flags,
            vec![RunFlag::Manual],
            "a Now creation run is scheduled, not a manual run"
        );
    }

    #[tokio::test]
    async fn set_enabled_after_store_removal_is_not_found_and_does_not_broadcast() {
        let (state, _temp) = automation_test_state().await;
        let service = state.automation_service();
        let automation = service
            .create(sample_create_request(), Actor::User)
            .await
            .unwrap();
        assert!(state.automation_store.remove(&automation.id).await.unwrap());
        let mut events = state.global_event_hub.subscribe();

        let error = service
            .resume(&automation.id, Actor::User)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ManagementError::NotFound(ref message)
                if message == &format!("automation {} not found", automation.id)
        ));
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
    }
}

#[cfg(test)]
mod run_and_rest_tests {
    use super::{Actor, CreateAutomationRequest, ManagementError};
    use crate::daemon::automations::model::{
        Automation, PermissionModeSetting, Precheck, RunFlag, RunRecord, RunStatus, Target, When,
    };
    use crate::daemon::automations::store::{AutomationStore, RunLog};
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use chrono::{Duration, TimeZone, Utc};
    use std::sync::Arc;

    async fn state() -> (Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().unwrap();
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
                config_dir: temp.path().join("config"),
            },
        );
        let mut state = DaemonState::new(app).await;
        state.automation_store =
            Arc::new(AutomationStore::new(temp.path().join("automations.json")));
        state.automation_runs = Arc::new(RunLog::new(temp.path().join("runs.jsonl")));
        (Arc::new(state), temp)
    }

    fn occupy(state: &DaemonState, session: &str) {
        state
            .session_runs
            .claim(
                session,
                crate::daemon::run_loop::SessionRun {
                    run_id: "occupied".into(),
                    cancel: tokio_util::sync::CancellationToken::new(),
                    started_at: std::time::Instant::now(),
                },
            )
            .unwrap();
    }

    async fn queued_prompt(state: &DaemonState, session: &str) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(message) = state
                    .queued_messages_snapshot(session)
                    .await
                    .into_iter()
                    .next()
                {
                    return message.message;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn manual_run_bypasses_precheck_and_rerun_preserves_schedule_and_prompt() {
        let (state, temp) = state().await;
        let mut events = state.global_event_hub.subscribe();
        let session = crate::context::memory_session::Session::new(Some("target"));
        state.session_manager.save(&session).await.unwrap();
        occupy(&state, &session.id);
        let marker = temp.path().join("precheck-ran");
        let mut automation = Automation::new(
            "manual".into(),
            When::Now,
            "original prompt".into(),
            Target::Session {
                id: session.id.clone(),
            },
        );
        automation.precheck = Some(Precheck {
            cmd: format!("printf ran > {}", marker.display()),
            timeout_secs: 1,
        });
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let manual = super::run_now(state.clone(), &automation.id).await.unwrap();
        assert_eq!(manual.flags, vec![RunFlag::Manual]);
        assert_eq!(manual.status, RunStatus::Running);
        assert!(!marker.exists());
        assert_eq!(queued_prompt(&state, &session.id).await, automation.prompt);

        let mut failed = manual.clone();
        failed.status = RunStatus::Failed;
        failed.finished_at = Some(Utc::now());
        state.automation_runs.append(&failed).await.unwrap();
        let rerun = super::rerun_run(state.clone(), &failed.run_id)
            .await
            .unwrap();
        assert_ne!(rerun.run_id, failed.run_id);
        assert_eq!(rerun.flags, vec![RunFlag::Rerun]);
        assert_eq!(rerun.scheduled_for, failed.scheduled_for);
        assert!(!marker.exists());
        let queued = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let queued = state.queued_messages_snapshot(&session.id).await;
                if queued.len() == 2 {
                    break queued;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[1].run_id, rerun.run_id);
        assert_eq!(
            queued[1].message,
            format!(
                "本次为补跑，原计划时间为 {}\n\n{}",
                failed.scheduled_for.to_rfc3339(),
                automation.prompt
            )
        );
        let run_event = events.recv().await.unwrap();
        let rerun_event = loop {
            let event = events.recv().await.unwrap();
            if event.kind == crate::daemon::global_events::GlobalEventKind::AutomationChanged {
                break event;
            }
        };
        assert_eq!(run_event.data["automation_id"], automation.id);
        assert_eq!(run_event.data["action"], "run");
        assert_eq!(run_event.data["run_id"], manual.run_id);
        assert_eq!(rerun_event.data["automation_id"], automation.id);
        assert_eq!(rerun_event.data["action"], "rerun");
        assert_eq!(rerun_event.data["run_id"], rerun.run_id);
        assert_eq!(rerun_event.data["source_run_id"], failed.run_id);
        assert!(rerun_event.seq > run_event.seq);
    }

    #[tokio::test]
    async fn rerun_only_accepts_failed_or_cancelled() {
        for (status, accepted) in [
            (RunStatus::Running, false),
            (RunStatus::Succeeded, false),
            (RunStatus::SkippedPrecheck, false),
            (RunStatus::Failed, true),
            (RunStatus::Cancelled, true),
        ] {
            let (state, _temp) = state().await;
            let session = crate::context::memory_session::Session::new(Some("target"));
            state.session_manager.save(&session).await.unwrap();
            occupy(&state, &session.id);
            let automation = Automation::new(
                format!("{status:?}"),
                When::Now,
                "retry".into(),
                Target::Session {
                    id: session.id.clone(),
                },
            );
            state
                .automation_store
                .insert(automation.clone())
                .await
                .unwrap();
            let original = RunRecord {
                run_id: format!("original-{status:?}"),
                automation_id: automation.id,
                scheduled_for: Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap(),
                started_at: Utc::now(),
                finished_at: Some(Utc::now()),
                status,
                session_id: None,
                worktree_path: None,
                flags: vec![RunFlag::Manual],
                note: None,
            };
            state.automation_runs.append(&original).await.unwrap();
            let result = super::rerun_run(state.clone(), &original.run_id).await;
            if accepted {
                let rerun = result.unwrap();
                assert_eq!(rerun.scheduled_for, original.scheduled_for);
                assert_eq!(rerun.flags, vec![RunFlag::Rerun]);
                let prompt = queued_prompt(&state, &session.id).await;
                assert_eq!(
                    prompt,
                    format!(
                        "本次为补跑，原计划时间为 {}\n\nretry",
                        original.scheduled_for.to_rfc3339()
                    )
                );
            } else {
                assert!(matches!(result, Err(ManagementError::Conflict(_))));
            }
        }
        let (state, _temp) = state().await;
        assert!(matches!(
            super::rerun_run(state, "unknown").await,
            Err(ManagementError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn history_sort_limit_and_delete_preserves_history() {
        let (state, _temp) = state().await;
        let service = state.automation_service();
        let request = CreateAutomationRequest {
            name: "history".into(),
            when: When::Now,
            prompt: "history".into(),
            target: Target::Workspace {
                path: "/tmp".into(),
            },
            enabled: None,
            permission_mode: Some(PermissionModeSetting::Propose),
            allow_yolo: false,
            ..Default::default()
        };
        let automation = service.create(request, Actor::User).await.unwrap();
        for offset in [1_i64, 3, 2] {
            let at = Utc::now() + Duration::minutes(offset);
            state
                .automation_runs
                .append(&RunRecord {
                    run_id: format!("run-{offset}"),
                    automation_id: automation.id.clone(),
                    scheduled_for: at,
                    started_at: at,
                    finished_at: Some(at),
                    status: RunStatus::Failed,
                    session_id: None,
                    worktree_path: None,
                    flags: Vec::new(),
                    note: None,
                })
                .await
                .unwrap();
        }
        let runs = service.runs(&automation.id, Some(2)).await.unwrap();
        assert_eq!(runs.len(), 2);
        assert!(runs[0].scheduled_for > runs[1].scheduled_for);
        assert_eq!(runs[0].run_id, "run-3");
        assert!(service
            .runs(&automation.id, Some(0))
            .await
            .unwrap()
            .is_empty());
        service.delete(&automation.id).await.unwrap();
        assert!(matches!(
            service.runs(&automation.id, None).await,
            Err(ManagementError::NotFound(_))
        ));
        assert!(state.automation_runs.get("run-1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn failed_definition_write_is_not_broadcast_as_success() {
        let (state, temp) = state().await;
        let service = state.automation_service();
        let mut events = state.global_event_hub.subscribe();
        let request = CreateAutomationRequest {
            name: "write-failure".into(),
            when: When::Now,
            prompt: "do not claim success".into(),
            target: Target::Workspace {
                path: "/tmp".into(),
            },
            ..Default::default()
        };
        std::fs::create_dir(temp.path().join("automations.json")).unwrap();
        let error = service.create(request, Actor::User).await.unwrap_err();
        assert!(matches!(error, ManagementError::Internal(_)));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn deleting_a_running_definition_keeps_it_deleted_when_history_finishes() {
        let (state, _temp) = state().await;
        let session = crate::context::memory_session::Session::new(Some("delete running"));
        state.session_manager.save(&session).await.unwrap();
        occupy(&state, &session.id);
        let automation = Automation::new(
            "delete-running".into(),
            When::Now,
            "finish after deletion".into(),
            Target::Session {
                id: session.id.clone(),
            },
        );
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let record = super::run_now(state.clone(), &automation.id).await.unwrap();
        let _ = queued_prompt(&state, &session.id).await;
        state
            .automation_service()
            .delete(&automation.id)
            .await
            .unwrap();

        let sequence = state
            .session_seq_counter(&session.id)
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let event = crate::daemon::run_loop::SessionEvent {
            seq: sequence,
            session_id: session.id.clone(),
            run_id: record.run_id.clone(),
            kind: crate::daemon::run_loop::SessionEventKind::TurnDone,
            data: serde_json::json!({"finish_reason": "stop"}),
        };
        let _ = state.session_event_hub.send(event.clone());
        state
            .session_buffer(&session.id)
            .write()
            .unwrap()
            .push(event);

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let latest = state
                    .automation_runs
                    .get(&record.run_id)
                    .await
                    .unwrap()
                    .unwrap();
                if latest.status == RunStatus::Succeeded {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(state
            .automation_store
            .get(&automation.id)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn protected_rest_crud_auth_patch_runs_and_rerun_route_order() {
        let (state, temp) = state().await;
        let (health, protected) =
            crate::daemon::routes::create_routers(state.clone(), "secret".into());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, health.merge(protected))
                .await
                .unwrap();
        });
        let base = format!("http://{address}/api/v1/automations");
        let client = reqwest::Client::new();
        for token in [None, Some("wrong")] {
            let mut request = client.get(&base);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            assert_eq!(
                request.send().await.unwrap().status(),
                reqwest::StatusCode::UNAUTHORIZED
            );
        }
        let response = client
            .post(&base)
            .bearer_auth("secret")
            .json(&serde_json::json!({
                "name": "rest-now", "when": {"kind": "cron", "expr": "0 9 * * *", "tz": "UTC"}, "prompt": "rest prompt",
                "target": {"kind": "workspace", "path": temp.path().display().to_string()}
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CREATED);
        let created: Automation = response.json().await.unwrap();
        assert!(!created.enabled);
        assert_eq!(created.created_by, "user");
        let session = crate::context::memory_session::Session::new(Some("rest target"));
        state.session_manager.save(&session).await.unwrap();
        occupy(&state, &session.id);
        state
            .automation_store
            .update(&created.id, |value| {
                value.target = Target::Session {
                    id: session.id.clone(),
                };
            })
            .await
            .unwrap();
        let listed = client
            .get(&base)
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), reqwest::StatusCode::OK);
        let envelope: serde_json::Value = listed.json().await.unwrap();
        let automations = envelope["automations"].as_array().unwrap();
        assert_eq!(automations.len(), 1);
        assert_eq!(automations[0]["id"], created.id);
        assert_eq!(
            client
                .get(format!("{base}/{}", created.id))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );

        let before = std::fs::read(temp.path().join("automations.json")).unwrap();
        let invalid = client
            .patch(format!("{base}/{}", created.id))
            .bearer_auth("secret")
            .json(&serde_json::json!({"when": {"kind": "cron", "expr": "* * *", "tz": "UTC"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(
            std::fs::read(temp.path().join("automations.json")).unwrap(),
            before
        );
        assert_eq!(
            client
                .patch(format!("{base}/{}", created.id))
                .bearer_auth("secret")
                .json(&serde_json::json!({"name":"patched"}))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!("{base}/{}/pause", created.id))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!("{base}/{}/resume", created.id))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        let runs = client
            .get(format!("{base}/{}/runs?limit=0", created.id))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert_eq!(runs.status(), reqwest::StatusCode::OK);
        assert!(runs.json::<Vec<RunRecord>>().await.unwrap().is_empty());

        let manual = client
            .post(format!("{base}/{}/run", created.id))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert_eq!(manual.status(), reqwest::StatusCode::ACCEPTED);
        let manual: RunRecord = manual.json().await.unwrap();
        assert_eq!(manual.flags, vec![RunFlag::Manual]);
        assert_eq!(queued_prompt(&state, &session.id).await, "rest prompt");

        state
            .automation_runs
            .append(&RunRecord {
                run_id: "rest-failed".into(),
                automation_id: created.id.clone(),
                scheduled_for: Utc::now(),
                started_at: Utc::now(),
                finished_at: Some(Utc::now()),
                status: RunStatus::Failed,
                session_id: None,
                worktree_path: None,
                flags: Vec::new(),
                note: None,
            })
            .await
            .unwrap();
        let rerun = client
            .post(format!("{base}/runs/rest-failed/rerun"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert_eq!(rerun.status(), reqwest::StatusCode::ACCEPTED);
        let record: RunRecord = rerun.json().await.unwrap();
        assert_eq!(record.flags, vec![RunFlag::Rerun]);
        assert_eq!(
            client
                .post(format!("{base}/runs/missing/rerun"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            client
                .delete(format!("{base}/{}", created.id))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NO_CONTENT
        );
        assert_eq!(
            client
                .get(format!("{base}/{}", created.id))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(state
            .automation_runs
            .get("rest-failed")
            .await
            .unwrap()
            .is_some());
    }

    /// Boot the production router pair for the automation REST tests and return
    /// the `/api/v1/automations` base URL.
    async fn spawn_rest_router(state: Arc<DaemonState>, token: &str) -> String {
        let (health, protected) = crate::daemon::routes::create_routers(state, token.to_string());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, health.merge(protected))
                .await
                .unwrap();
        });
        format!("http://{address}/api/v1/automations")
    }

    #[tokio::test]
    async fn rest_validation_errors_are_400_and_never_write_definitions() {
        let (state, temp) = state().await;
        let base = spawn_rest_router(state.clone(), "secret").await;
        let client = reqwest::Client::new();
        let definitions = temp.path().join("automations.json");

        let valid = serde_json::json!({
            "name": "rest-validated",
            "when": {"kind": "cron", "expr": "0 9 * * *", "tz": "UTC"},
            "prompt": "p",
            "target": {"kind": "workspace", "path": "/tmp"},
        });
        let mut rejected = Vec::new();
        // Actor, identity and bookkeeping fields are server-owned, never JSON.
        for (field, value) in [
            ("created_by", serde_json::json!("agent")),
            ("id", serde_json::json!("forged")),
            ("last_run_at", serde_json::json!("2026-01-01T00:00:00Z")),
            ("last_session_id", serde_json::json!("forged-session")),
        ] {
            let mut body = valid.clone();
            body[field] = value;
            rejected.push(body);
        }
        // A semantically invalid create is also 400.
        rejected.push(serde_json::json!({
            "name": "rest-bad-cron",
            "when": {"kind": "cron", "expr": "* * *", "tz": "UTC"},
            "prompt": "p",
            "target": {"kind": "workspace", "path": "/tmp"},
        }));
        for body in rejected {
            let response = client
                .post(&base)
                .bearer_auth("secret")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::BAD_REQUEST,
                "body: {body}"
            );
            assert!(
                !definitions.exists(),
                "a rejected create must not write definitions: {body}"
            );
        }

        let created: Automation = client
            .post(&base)
            .bearer_auth("secret")
            .json(&valid)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let before = std::fs::read(&definitions).unwrap();
        let url = format!("{base}/{}", created.id);
        let mut rejected_patches = Vec::new();
        for (field, value) in [
            ("created_by", serde_json::json!("agent")),
            ("id", serde_json::json!("forged")),
            ("runs", serde_json::json!([])),
            ("last_run_at", serde_json::json!("2026-01-01T00:00:00Z")),
        ] {
            rejected_patches.push(serde_json::json!({ field: value }));
        }
        // Merged-definition validation and the yolo double confirmation.
        rejected_patches.push(serde_json::json!({
            "when": {"kind": "cron", "expr": "* * *", "tz": "UTC"}
        }));
        rejected_patches.push(serde_json::json!({"permission_mode": "yolo"}));
        for body in rejected_patches {
            let response = client
                .patch(&url)
                .bearer_auth("secret")
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::BAD_REQUEST,
                "patch body: {body}"
            );
            assert_eq!(
                std::fs::read(&definitions).unwrap(),
                before,
                "a rejected patch must not rewrite definitions: {body}"
            );
        }
    }

    /// Every automation REST route must answer 401 for a missing or wrong
    /// bearer token before reaching the handler, and 2xx for the real token.
    #[tokio::test]
    async fn rest_auth_matrix_covers_every_automation_route() {
        let (state, temp) = state().await;
        let base = spawn_rest_router(state.clone(), "secret").await;
        let client = reqwest::Client::new();
        let definitions = temp.path().join("automations.json");

        let created: Automation = client
            .post(&base)
            .bearer_auth("secret")
            .json(&serde_json::json!({
                "name": "auth-matrix",
                "when": {"kind": "cron", "expr": "0 9 * * *", "tz": "UTC"},
                "prompt": "auth matrix",
                "target": {"kind": "workspace", "path": temp.path().display().to_string()},
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let session = crate::context::memory_session::Session::new(Some("auth target"));
        state.session_manager.save(&session).await.unwrap();
        occupy(&state, &session.id);
        state
            .automation_store
            .update(&created.id, |value| {
                value.target = Target::Session {
                    id: session.id.clone(),
                };
            })
            .await
            .unwrap();
        state
            .automation_runs
            .append(&RunRecord {
                run_id: "auth-failed".into(),
                automation_id: created.id.clone(),
                scheduled_for: Utc::now(),
                started_at: Utc::now(),
                finished_at: Some(Utc::now()),
                status: RunStatus::Failed,
                session_id: None,
                worktree_path: None,
                flags: Vec::new(),
                note: None,
            })
            .await
            .unwrap();

        let single = format!("{base}/{}", created.id);
        let cases: Vec<(&str, String)> = vec![
            ("GET", base.clone()),
            ("POST", base.clone()),
            ("GET", single.clone()),
            ("PATCH", single.clone()),
            ("DELETE", single.clone()),
            ("POST", format!("{single}/run")),
            ("POST", format!("{single}/pause")),
            ("POST", format!("{single}/resume")),
            ("GET", format!("{single}/runs")),
            ("POST", format!("{base}/runs/auth-failed/rerun")),
        ];
        let before = std::fs::read(&definitions).unwrap();
        for (method, url) in &cases {
            for token in [None, Some("wrong")] {
                let verb = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
                let mut request = client.request(verb.clone(), url);
                if let Some(token) = token {
                    request = request.bearer_auth(token);
                }
                let body = if verb == reqwest::Method::POST && url == &base {
                    serde_json::json!({
                        "name": "unauthorized",
                        "when": {"kind": "now"},
                        "prompt": "must not land",
                        "target": {"kind": "workspace", "path": "/tmp"},
                    })
                } else if verb == reqwest::Method::PATCH {
                    serde_json::json!({"name": "unauthorized"})
                } else {
                    serde_json::Value::Null
                };
                let request = if body.is_null() {
                    request
                } else {
                    request.json(&body)
                };
                assert_eq!(
                    request.send().await.unwrap().status(),
                    reqwest::StatusCode::UNAUTHORIZED,
                    "{verb} {url} token={token:?}"
                );
                assert_eq!(
                    std::fs::read(&definitions).unwrap(),
                    before,
                    "an unauthorized request must not rewrite definitions: {verb} {url}"
                );
            }
        }

        // The same routes are live for the real token.
        assert_eq!(
            client
                .get(&base)
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            client
                .patch(&single)
                .bearer_auth("secret")
                .json(&serde_json::json!({"name": "renamed"}))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!("{single}/pause"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!("{single}/resume"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            client
                .get(format!("{single}/runs"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!("{base}/runs/auth-failed/rerun"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::ACCEPTED
        );
        assert_eq!(
            client
                .delete(&single)
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NO_CONTENT
        );
    }

    /// Rerun's conflict boundary must be visible through the REST layer too:
    /// running/succeeded/skipped_precheck are 409, an unknown run is 404.
    #[tokio::test]
    async fn rest_rerun_reports_409_for_ineligible_statuses_and_404_for_unknown() {
        let (state, temp) = state().await;
        let base = spawn_rest_router(state.clone(), "secret").await;
        let client = reqwest::Client::new();
        let session = crate::context::memory_session::Session::new(Some("rerun target"));
        state.session_manager.save(&session).await.unwrap();
        occupy(&state, &session.id);
        let automation = Automation::new(
            "rerun-rest".into(),
            When::Now,
            "rerun".into(),
            Target::Session {
                id: session.id.clone(),
            },
        );
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let marker = temp.path().join("rerun-marker");
        let before = std::fs::read(temp.path().join("automations.json")).unwrap();

        for (status, run_id) in [
            (RunStatus::Running, "rest-running"),
            (RunStatus::Succeeded, "rest-succeeded"),
            (RunStatus::SkippedPrecheck, "rest-skipped"),
        ] {
            state
                .automation_runs
                .append(&RunRecord {
                    run_id: run_id.into(),
                    automation_id: automation.id.clone(),
                    scheduled_for: Utc::now(),
                    started_at: Utc::now(),
                    finished_at: Some(Utc::now()),
                    status,
                    session_id: None,
                    worktree_path: None,
                    flags: Vec::new(),
                    note: None,
                })
                .await
                .unwrap();
            let response = client
                .post(format!("{base}/runs/{run_id}/rerun"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::CONFLICT,
                "{status:?} must not be rerunnable"
            );
        }
        assert_eq!(
            client
                .post(format!("{base}/runs/unknown-run/rerun"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(!marker.exists());
        assert_eq!(
            std::fs::read(temp.path().join("automations.json")).unwrap(),
            before,
            "rejected reruns must not rewrite definitions"
        );
    }

    /// An unreadable definitions file is a 500 that never writes; the corrupt
    /// file keeps its bytes while every automation route reports the failure.
    #[tokio::test]
    async fn unreadable_or_corrupt_definitions_are_500_and_never_written() {
        let (state, temp) = state().await;
        let base = spawn_rest_router(state.clone(), "secret").await;
        let client = reqwest::Client::new();
        let definitions = temp.path().join("automations.json");
        std::fs::write(&definitions, "{broken").unwrap();
        let broken = std::fs::read(&definitions).unwrap();

        assert_eq!(
            client
                .get(&base)
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            client
                .post(&base)
                .bearer_auth("secret")
                .json(&serde_json::json!({
                    "name": "must-not-write",
                    "when": {"kind": "now"},
                    "prompt": "p",
                    "target": {"kind": "workspace", "path": "/tmp"},
                }))
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(std::fs::read(&definitions).unwrap(), broken);

        // A definitions path that cannot be read at all: it is a directory,
        // which fails every reader regardless of the effective uid.
        std::fs::remove_file(&definitions).unwrap();
        std::fs::create_dir(&definitions).unwrap();
        for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
            let response = client
                .request(method.clone(), format!("{base}/any-id"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "{method} against an unreadable definitions path"
            );
        }
        assert_eq!(
            client
                .get(&base)
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(
            definitions.is_dir(),
            "a failed read must never replace the definitions path"
        );
    }

    /// PATCH is a merge: server-owned bookkeeping survives, and yolo stays
    /// double-confirmed even when the stored definition is already yolo.
    #[tokio::test]
    async fn patch_preserves_bookkeeping_and_rechecks_yolo_from_the_old_definition() {
        let (state, temp) = state().await;
        let base = spawn_rest_router(state.clone(), "secret").await;
        let client = reqwest::Client::new();
        let definitions = temp.path().join("automations.json");

        let created: Automation = client
            .post(&base)
            .bearer_auth("secret")
            .json(&serde_json::json!({
                "name": "bookkeeping",
                "when": {"kind": "cron", "expr": "0 9 * * *", "tz": "UTC"},
                "prompt": "keep bookkeeping",
                "target": {"kind": "workspace", "path": "/tmp"},
                "permission_mode": "yolo",
                "allow_yolo": true,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(created.permission_mode, PermissionModeSetting::Yolo);
        let bookkept = state
            .automation_store
            .set_last_run(&created.id, Utc::now(), Some("session-bookkept"))
            .await
            .unwrap();
        assert!(bookkept.last_run_at.is_some());
        let url = format!("{base}/{}", created.id);
        let before = std::fs::read(&definitions).unwrap();

        // The stored definition is already yolo; this PATCH omits allow_yolo.
        let rejected = client
            .patch(&url)
            .bearer_auth("secret")
            .json(&serde_json::json!({"name": "sneaky rename"}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(std::fs::read(&definitions).unwrap(), before);

        // A yolo patch that is confirmed in the same request still cannot
        // rewrite identity or bookkeeping fields.
        let patched: Automation = client
            .patch(&url)
            .bearer_auth("secret")
            .json(&serde_json::json!({
                "name": "confirmed yolo",
                "permission_mode": "yolo",
                "allow_yolo": true,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(patched.id, created.id);
        assert_eq!(patched.created_by, created.created_by);
        assert_eq!(patched.created_at, created.created_at);
        assert_eq!(patched.last_run_at, bookkept.last_run_at);
        assert_eq!(patched.last_session_id.as_deref(), Some("session-bookkept"));
        assert_eq!(patched.permission_mode, PermissionModeSetting::Yolo);
    }
}

#[cfg(test)]
mod patch_concurrency_tests {
    use super::{CreateAutomationRequest, PatchAutomationRequest};
    use crate::daemon::automations::store::{AutomationStore, RunLog};
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use std::sync::Arc;

    async fn state() -> (Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().unwrap();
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
                config_dir: temp.path().join("config"),
            },
        );
        let mut state = DaemonState::new(app).await;
        state.automation_store =
            Arc::new(AutomationStore::new(temp.path().join("automations.json")));
        state.automation_runs = Arc::new(RunLog::new(temp.path().join("runs.jsonl")));
        (Arc::new(state), temp)
    }

    fn sample_create_request() -> CreateAutomationRequest {
        CreateAutomationRequest {
            name: "standup".to_string(),
            when: crate::daemon::automations::model::When::Cron {
                expr: "0 9 * * *".to_string(),
                tz: "Asia/Shanghai".to_string(),
            },
            prompt: "summarize yesterday".to_string(),
            target: crate::daemon::automations::model::Target::Workspace {
                path: "/tmp".to_string(),
            },
            ..Default::default()
        }
    }

    /// PATCH holds the store's read-modify-write lock for the whole merge, so
    /// two concurrent PATCHes of different fields must both survive, and each
    /// accepted PATCH publishes its own sequenced `updated` event.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_patches_preserve_both_fields_and_publish_sequenced_events() {
        let (state, _temp) = state().await;
        let service = state.automation_service();
        let mut events = state.global_event_hub.subscribe();
        let original = service
            .create(sample_create_request(), super::Actor::User)
            .await
            .unwrap();

        // Hold the definition write lock so both PATCHes must merge from the
        // same observed snapshot before either write lands.
        let holder = state.automation_store.clone();
        let held_id = original.id.clone();
        let hold = tokio::spawn(async move {
            holder
                .update(&held_id, |_| {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                })
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (name_result, prompt_result) = tokio::join!(
            service.patch(
                &original.id,
                PatchAutomationRequest {
                    name: Some("renamed".to_string()),
                    ..Default::default()
                },
            ),
            service.patch(
                &original.id,
                PatchAutomationRequest {
                    prompt: Some("new prompt".to_string()),
                    ..Default::default()
                },
            )
        );
        hold.await.unwrap().unwrap();
        name_result.unwrap();
        prompt_result.unwrap();

        let stored = service.store.get(&original.id).await.unwrap().unwrap();
        assert_eq!(stored.name, "renamed", "the name PATCH must survive");
        assert_eq!(stored.prompt, "new prompt", "the prompt PATCH must survive");
        assert_eq!(stored.created_by, original.created_by);
        assert_eq!(stored.created_at, original.created_at);
        assert_eq!(stored.id, original.id);

        let mut previous = 0;
        for expected in ["created", "updated", "updated"] {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .expect("automation event within timeout")
                .unwrap();
            assert_eq!(
                event.kind,
                crate::daemon::global_events::GlobalEventKind::AutomationChanged
            );
            assert_eq!(event.data["automation_id"], original.id);
            assert_eq!(event.data["action"], expected);
            assert!(event.seq > previous, "global sequence must increase");
            previous = event.seq;
        }
    }
}
