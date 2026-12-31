//! Automation runner — precheck execution, target preparation and prompt dispatch.
//!
//! This module owns the trusted precheck boundary: a precheck runs through the
//! daemon's own `ToolExecutor::execute_with_hooks_raw` with a trusted
//! `ToolContext`, so guardian, hooks and sandbox policy apply exactly as they
//! do for any agent-issued shell call. Every precheck failure records a
//! `skipped_precheck` run row and never creates a session or submits the
//! prompt.
//!
//! Target worktrees are always rebound through the daemon's validated session
//! administration boundary; prompt submission uses the shared run-loop entry
//! point and the invocation's pre-allocated run id.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::daemon::automations::model::Automation;
use crate::daemon::automations::model::{
    PermissionModeSetting, Precheck, RunFlag, RunRecord, RunStatus, Target,
};
use crate::daemon::handlers::{create_session_internal, set_session_mode_internal};
use crate::daemon::run_loop::{post_run_with_run_id, RunRequest};
use crate::daemon::session_admin::bind_worktree_internal;
use crate::daemon::state::DaemonState;
use crate::daemon::worktrees::{create_worktree_internal, CreateWorktreeRequest};
use crate::tools::context::{AgentExecutionContext, SessionId, ToolContext, ToolInvocationId};
use crate::tools::execution::run_shell_command::{
    scope_process_group, ProcessGroupSlot, ProcessTreeTermination,
};

/// Tool name used for every precheck invocation. Prechecks are always shell
/// commands — an automation definition can never route its precheck through a
/// different tool.
const PRECHECK_TOOL: &str = "run_shell_command";

/// Prefix of the synthetic session id used for precheck tool contexts. It is
/// not a real session (nothing is persisted under it); it only gives hooks and
/// tool metrics a stable attribution for the precheck call.
const PRECHECK_SESSION_PREFIX: &str = "automation-precheck:";

/// An in-flight automation run: the daemon run id plus the already-persisted
/// `running` history row. Every later step (precheck, worktree, prompt
/// submission, terminal watcher) reuses `run_id`.
#[derive(Debug, Clone)]
pub struct RunInvocation {
    /// Daemon run id shared with `post_run` and the terminal watcher.
    pub run_id: String,
    /// The persisted `running` row. `skipped_precheck` is a legal successor.
    pub record: RunRecord,
    /// Immutable definition captured when the invocation is prepared.
    pub automation: Automation,
}

/// Why a precheck did not pass. `reason` is the audit string stored in the run
/// record's `note` and returned to the scheduler for logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecheckFailure {
    pub reason: String,
}

impl std::fmt::Display for PrecheckFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Mint the daemon run id and persist the `running` history row.
///
/// Called before any work starts so a crash mid-run still leaves an auditable
/// `running` row. `scheduled_for` is the cron due instant (or the original due
/// instant for a rerun); `flags` carries the audit markers.
pub async fn prepare_run(
    state: std::sync::Arc<DaemonState>,
    automation: Automation,
    scheduled_for: DateTime<Utc>,
    flags: BTreeSet<RunFlag>,
) -> anyhow::Result<RunInvocation> {
    let mut record = RunRecord {
        run_id: Uuid::new_v4().to_string(),
        automation_id: automation.id.clone(),
        scheduled_for,
        started_at: Utc::now(),
        finished_at: None,
        status: RunStatus::Running,
        session_id: None,
        worktree_path: None,
        flags: Vec::new(),
        note: None,
    };
    record.set_flags(flags);
    state.automation_runs.append(&record).await?;
    Ok(RunInvocation {
        run_id: record.run_id.clone(),
        record,
        automation,
    })
}

/// A canonical target root and the optional worktree created for this run.
#[derive(Debug, Clone)]
pub struct PreparedTarget {
    pub root: PathBuf,
    pub explicit_session_id: Option<String>,
    pub worktree_path: Option<PathBuf>,
    pub flags: BTreeSet<RunFlag>,
}

async fn resolve_target(
    state: &DaemonState,
    automation: &Automation,
) -> anyhow::Result<PreparedTarget> {
    match &automation.target {
        Target::Session { id } => {
            // Precheck and the run must target the session's own project
            // root, not the daemon main root. A missing session fails here
            // (same as the later `no such session` error) instead of silently
            // running against the wrong directory.
            let root = match state.resolve_session(id).await {
                Some((_mgr, session)) => state.session_project_root(&session),
                None => anyhow::bail!("no such session: {id}"),
            };
            Ok(PreparedTarget {
                root,
                explicit_session_id: Some(id.clone()),
                worktree_path: None,
                flags: BTreeSet::new(),
            })
        }
        Target::Workspace { path } => {
            let root = PathBuf::from(path)
                .canonicalize()
                .map_err(|err| anyhow::anyhow!("workspace {path}: {err}"))?;
            if !root.is_dir() {
                anyhow::bail!("workspace is not a directory: {path}");
            }
            Ok(PreparedTarget {
                root,
                explicit_session_id: None,
                worktree_path: None,
                flags: BTreeSet::new(),
            })
        }
        Target::Repo {
            project,
            worktree: _,
        } => {
            let root = if project.is_empty() {
                state.projects.main_root()
            } else {
                state
                    .projects
                    .resolve(project)
                    .ok_or_else(|| anyhow::anyhow!("not a registered project: {project}"))?
            };
            Ok(PreparedTarget {
                root,
                explicit_session_id: None,
                worktree_path: None,
                flags: BTreeSet::new(),
            })
        }
    }
}

async fn fail_run(state: &DaemonState, record: &RunRecord, error: anyhow::Error) -> anyhow::Error {
    let note = error.to_string();
    if !finish_run(
        state,
        &record.automation_id,
        record,
        RunStatus::Failed,
        Some(note),
    )
    .await
    {
        let append_error = anyhow::anyhow!("terminal persistence was not completed");
        return anyhow::anyhow!("{error:#}; failed to record automation failure: {append_error:#}");
    }
    error
}

async fn prepare_worktree(
    state: &DaemonState,
    invocation: &RunInvocation,
    automation: &Automation,
    target: &mut PreparedTarget,
) {
    let Target::Repo {
        project,
        worktree: true,
    } = &automation.target
    else {
        return;
    };
    let relative = format!(".wgenty-worktrees/{}/{}", automation.id, invocation.run_id);
    let branch = format!("automation/{}/{}", automation.id, invocation.run_id);
    match create_worktree_internal(
        state,
        CreateWorktreeRequest {
            path: relative,
            branch,
            project: (!project.is_empty()).then(|| project.clone()),
        },
    )
    .await
    {
        Ok(path) => target.worktree_path = Some(path),
        Err((status, message)) => {
            tracing::warn!(%status, %message, "automation worktree failed; using main project");
            target.flags.insert(RunFlag::WorktreeFallback);
        }
    }
}

async fn create_automation_session(
    state: &DaemonState,
    invocation: &RunInvocation,
    automation: &Automation,
    root: &Path,
) -> anyhow::Result<crate::context::memory_session::Session> {
    let mut metadata = std::collections::HashMap::new();
    metadata.insert("origin".to_string(), serde_json::json!("automation"));
    metadata.insert(
        "automation_id".to_string(),
        serde_json::json!(automation.id),
    );
    metadata.insert(
        "automation_name".to_string(),
        serde_json::json!(automation.name),
    );
    metadata.insert(
        "triggered_at".to_string(),
        serde_json::json!(invocation.record.scheduled_for.to_rfc3339()),
    );
    let project_path = match &automation.target {
        Target::Workspace { .. } => {
            let canonical = root.to_string_lossy();
            if state.projects.resolve(&canonical).is_none() {
                state.projects.add(&canonical).map_err(anyhow::Error::msg)?;
            }
            Some(canonical.into_owned())
        }
        Target::Repo { .. } => Some(root.to_string_lossy().into_owned()),
        Target::Session { .. } => None,
    };
    match create_session_internal(
        state,
        Some(&automation.name),
        project_path.as_deref(),
        metadata,
    )
    .await
    {
        Ok(session) => Ok(session),
        Err((_status, message)) => Err(anyhow::anyhow!(message)),
    }
}

/// Execute a previously prepared invocation without minting another run id.
pub async fn execute_run(
    state: std::sync::Arc<DaemonState>,
    invocation: RunInvocation,
    bypass_precheck: bool,
    prompt: String,
) -> anyhow::Result<RunRecord> {
    let automation = invocation.automation.clone();
    let mut target = match resolve_target(&state, &automation).await {
        Ok(target) => target,
        Err(err) => return Err(fail_run(&state, &invocation.record, err).await),
    };
    if !bypass_precheck {
        if let Some(precheck) = &automation.precheck {
            if let Err(failure) =
                execute_precheck(&state, &invocation, precheck, &target.root).await
            {
                return Err(anyhow::anyhow!(failure.reason));
            }
        }
    }

    prepare_worktree(&state, &invocation, &automation, &mut target).await;

    let reusable = target.explicit_session_id.or_else(|| {
        (automation.session_policy == crate::daemon::automations::model::SessionPolicy::Reuse)
            .then(|| automation.last_session_id.clone())
            .flatten()
    });
    let selected = if let Some(id) = reusable {
        match state.resolve_session(&id).await {
            Some((_mgr, session)) => Ok(session),
            None if matches!(automation.target, Target::Session { .. }) => {
                Err(anyhow::anyhow!("no such session: {id}"))
            }
            None => create_automation_session(&state, &invocation, &automation, &target.root).await,
        }
    } else {
        create_automation_session(&state, &invocation, &automation, &target.root).await
    };
    let session = match selected {
        Ok(session) => session,
        Err(error) => return Err(fail_run(&state, &invocation.record, error).await),
    };

    let mut record = invocation.record.clone();
    let mut flags = BTreeSet::new();
    for flag in &record.flags {
        flags.insert(*flag);
    }
    flags.extend(target.flags);
    record.set_flags(flags);
    record.session_id = Some(session.id.clone());

    if let Some(worktree) = target.worktree_path {
        let branch = format!("automation/{}/{}", automation.id, invocation.run_id);
        match bind_worktree_internal(&state, &session.id, &worktree.to_string_lossy(), &branch)
            .await
        {
            Ok(bound) => record.worktree_path = Some(bound.worktree.path),
            Err((_status, message)) => {
                record.session_id = Some(session.id);
                return Err(fail_run(&state, &record, anyhow::anyhow!(message)).await);
            }
        }
    }

    let mode = match automation.permission_mode {
        PermissionModeSetting::Propose => crate::config::RootPermissionMode::Propose,
        PermissionModeSetting::Normal => crate::config::RootPermissionMode::Normal,
        PermissionModeSetting::Yolo => crate::config::RootPermissionMode::Yolo,
    };
    if let Err((_status, body)) = set_session_mode_internal(&state, &session.id, mode).await {
        return Err(fail_run(
            &state,
            &record,
            anyhow::anyhow!(body["error"]
                .as_str()
                .unwrap_or("set permission mode failed")
                .to_string()),
        )
        .await);
    }

    let subscription = crate::daemon::run_loop::subscribe_session_events(
        Some(0),
        &state.session_buffer(&session.id),
        &state.session_event_hub,
    );
    let submitted = post_run_with_run_id(
        state.clone(),
        session.id.clone(),
        RunRequest {
            message: prompt,
            plan_mode: false,
            queue: true,
        },
        Some(invocation.run_id.clone()),
    )
    .await;
    if let Err((status, message)) = submitted {
        return Err(fail_run(
            &state,
            &record,
            anyhow::anyhow!("prompt submission failed ({status}): {message}"),
        )
        .await);
    }

    // post_run success is the irreversible acceptance boundary: the turn has
    // either spawned or entered the FIFO. Audit failures cannot roll it back
    // and must not prevent its real terminal event from being recorded.
    let mut audit_errors = Vec::new();
    if let Err(err) = state
        .automation_store
        .set_last_run(
            &automation.id,
            invocation.record.started_at,
            Some(&session.id),
        )
        .await
    {
        tracing::error!(%err, run_id = %record.run_id, "failed to persist automation last-run metadata after acceptance");
        audit_errors.push(format!("last-run metadata: {err:#}"));
    }
    if let Err(err) = state.automation_runs.append(&record).await {
        tracing::error!(%err, run_id = %record.run_id, "failed to append accepted automation running row");
        audit_errors.push(format!("running audit row: {err:#}"));
    }
    spawn_run_watcher(state, automation, record.clone(), subscription);
    if audit_errors.is_empty() {
        Ok(record)
    } else {
        Err(anyhow::anyhow!(
            "automation run {} accepted; audit persistence failed: {}",
            record.run_id,
            audit_errors.join("; ")
        ))
    }
}

async fn append_watched_terminal(
    state: &DaemonState,
    record: &RunRecord,
    event: crate::daemon::run_loop::SessionEvent,
) -> bool {
    let Some(status) = map_terminal_event(&event) else {
        return false;
    };
    let note = (status != RunStatus::Succeeded)
        .then(|| event.data["message"].as_str().map(str::to_string))
        .flatten();
    finish_run(state, &record.automation_id, record, status, note).await
}

/// Persist a terminal run before publishing any externally visible success.
/// Definition metadata and result-notification failures are best effort: the
/// terminal run row remains the source of truth.
async fn finish_run(
    state: &DaemonState,
    automation_id: &str,
    record: &RunRecord,
    status: RunStatus,
    note: Option<String>,
) -> bool {
    if state
        .automation_runs
        .get(&record.run_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|existing| existing.status != RunStatus::Running)
    {
        return false;
    }
    let mut done = record.clone();
    done.status = status;
    done.finished_at = Some(Utc::now());
    done.note = note;
    if let Err(err) = state.automation_runs.append(&done).await {
        tracing::error!(
            err = format!("{err:#}"),
            run_id = %done.run_id,
            automation_id = %done.automation_id,
            session_id = done.session_id.as_deref().unwrap_or_default(),
            ?status,
            ?done.finished_at,
            "failed to append automation terminal row; manual reconciliation required"
        );
        return false;
    }

    let finished_at = done.finished_at.expect("terminal timestamp set above");
    let automation = match state.automation_store.get(automation_id).await {
        Ok(automation) => automation,
        Err(err) => {
            tracing::error!(%err, %automation_id, run_id = %done.run_id, "failed to load automation for terminal reporting");
            None
        }
    };
    if let Err(err) = state
        .automation_store
        .set_last_run(automation_id, finished_at, done.session_id.as_deref())
        .await
    {
        tracing::error!(%err, %automation_id, run_id = %done.run_id, "failed to persist automation terminal metadata");
    }

    if automation.is_some_and(|automation| {
        matches!(
            automation.report_to,
            crate::daemon::automations::model::ReportTo::NeedsYou
                | crate::daemon::automations::model::ReportTo::Both
        )
    }) {
        let now = Utc::now();
        let entry = crate::teams::needs_you_sink::NeedsYouEntry {
            id: format!("automation-result:{}", done.run_id),
            kind: crate::teams::needs_you_sink::NeedsYouKind::AutomationResult,
            session_id: done.session_id.clone().unwrap_or_default(),
            project: String::new(),
            summary: format!("Automation {}: {status:?}", automation_id),
            payload: serde_json::json!({
                "automation_id": automation_id,
                "run_id": done.run_id,
                "status": status,
                "session_id": done.session_id,
                "note": done.note,
            }),
            status: crate::teams::needs_you_sink::NeedsYouStatus::Resolved,
            created_at: now,
            resolved_at: Some(now),
            resolution: None,
            // Non-interactive results need no agent delivery. This starts the
            // retention window immediately; it does NOT mean the result was
            // injected into session history or a turn's input context.
            delivered_at: Some(now),
        };
        let _ = state.needs_you_store.insert_resolved(entry);
    }

    state.broadcast_global(
        crate::daemon::global_events::GlobalEventKind::AutomationRunChanged,
        serde_json::json!({
            "automation_id": automation_id,
            "run_id": done.run_id,
            "status": status,
            "session_id": done.session_id,
        }),
    );
    true
}

fn map_terminal_event(event: &crate::daemon::run_loop::SessionEvent) -> Option<RunStatus> {
    match event.kind {
        crate::daemon::run_loop::SessionEventKind::TurnDone
            if event.data["finish_reason"] != "tool_calls" =>
        {
            Some(RunStatus::Succeeded)
        }
        crate::daemon::run_loop::SessionEventKind::TurnError => {
            if event.data["reason"] == "cancelled" {
                Some(RunStatus::Cancelled)
            } else {
                Some(RunStatus::Failed)
            }
        }
        _ => None,
    }
}

fn spawn_run_watcher(
    state: std::sync::Arc<DaemonState>,
    automation: Automation,
    record: RunRecord,
    subscription: crate::daemon::run_loop::SessionEventSubscription,
) {
    spawn_run_watcher_with_timeout(
        state,
        automation,
        record,
        subscription,
        Duration::from_secs(24 * 60 * 60),
    );
}

fn spawn_run_watcher_with_timeout(
    state: std::sync::Arc<DaemonState>,
    automation: Automation,
    record: RunRecord,
    mut subscription: crate::daemon::run_loop::SessionEventSubscription,
    timeout: Duration,
) {
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + timeout;
        let replay = match subscription.catch_up {
            crate::daemon::run_loop::CatchUp::Replay(events) => events,
            _ => Vec::new(),
        };
        for event in replay {
            if event.session_id != record.session_id.as_deref().unwrap_or_default()
                || event.run_id != record.run_id
            {
                continue;
            }
            if append_watched_terminal(&state, &record, event).await {
                return;
            }
        }
        loop {
            let next = tokio::time::timeout_at(deadline, subscription.live.recv()).await;
            if next.is_err() {
                finish_run(
                    &state,
                    &automation.id,
                    &record,
                    RunStatus::Failed,
                    Some("watch timeout".to_string()),
                )
                .await;
                return;
            }
            match next.unwrap() {
                Ok(event) => {
                    if event.seq <= subscription.seam_seq
                        || event.session_id != record.session_id.as_deref().unwrap_or_default()
                        || event.run_id != record.run_id
                    {
                        continue;
                    }
                    subscription.seam_seq = event.seq;
                    if append_watched_terminal(&state, &record, event).await {
                        return;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    // Advance to the newest replayable event. A later matching
                    // terminal is still accepted only for this session/run;
                    // otherwise the fixed watch deadline bounds the gap.
                    let buffer =
                        state.session_buffer(record.session_id.as_deref().unwrap_or_default());
                    let resync = crate::daemon::run_loop::plan_lagged_resync(
                        record.session_id.as_deref().unwrap_or_default(),
                        &mut subscription.seam_seq,
                        &buffer,
                    );
                    tracing::warn!(%skipped, latest_seq = subscription.seam_seq, %resync.seq, "automation event watcher lagged");
                }
            }
        }
    });
}

/// Append the `skipped_precheck` terminal row for `invocation`.
///
/// Same `run_id` as the `running` row (the run log keeps the latest line per
/// id), `session_id` stays `None` because no session was ever created, and
/// `note` carries the failure reason for the history view.
async fn record_skipped_precheck(
    state: &DaemonState,
    invocation: &RunInvocation,
    reason: &str,
) -> anyhow::Result<RunRecord> {
    let mut record = invocation.record.clone();
    record.status = RunStatus::SkippedPrecheck;
    record.finished_at = Some(Utc::now());
    record.session_id = None;
    record.note = Some(reason.to_string());
    if !finish_run(
        state,
        &invocation.automation.id,
        &invocation.record,
        RunStatus::SkippedPrecheck,
        Some(reason.to_string()),
    )
    .await
    {
        anyhow::bail!("terminal persistence was not completed");
    }
    Ok(record)
}

/// Run `precheck.cmd` in `workdir` through the trusted tool boundary.
///
/// Order: build the trusted context → guardian check → execute through
/// `ToolExecutor::execute_with_hooks_raw` under an outer wall-clock timeout.
/// Every failure mode (guardian denial, hook block, non-zero exit, execution
/// error, timeout) records a `skipped_precheck` row and returns
/// [`PrecheckFailure`]; none of them creates a session or submits the prompt.
///
/// Security invariants:
/// - The tool name is fixed to `run_shell_command`.
/// - `workdir` is the resolved automation target directory, never derived from
///   the command string or the prompt.
/// - `effective_mode` is always [`crate::sandbox::EffectiveMode::Normal`]: a
///   yolo automation does not loosen the precheck's sandbox or approval path.
/// - Guardian is checked explicitly before execution because
///   `execute_with_hooks_raw` covers hooks only, not the guardian.
/// - The prompt is never concatenated into the command.
pub async fn execute_precheck(
    state: &DaemonState,
    invocation: &RunInvocation,
    precheck: &Precheck,
    workdir: &Path,
) -> Result<(), PrecheckFailure> {
    let agent = AgentExecutionContext::root(SessionId::new(format!(
        "{PRECHECK_SESSION_PREFIX}{}",
        invocation.record.automation_id
    )));
    let ctx = ToolContext {
        agent: &agent,
        invocation_id: ToolInvocationId::new(Uuid::new_v4().to_string()),
        origin_turn_id: None,
        workdir: Some(workdir),
        effective_mode: crate::sandbox::EffectiveMode::Normal,
        checkpoint: None,
    };
    let args = serde_json::json!({
        "command": precheck.cmd,
        "timeout": precheck.timeout_secs,
    });

    // Guardian first: `execute_with_hooks_raw` does not consult it.
    if let Some(decision) = state.tool_executor.guardian_check(PRECHECK_TOOL, &args) {
        return skip(
            state,
            invocation,
            format!("guardian_denied: risk={:?}", decision.risk_level),
        )
        .await;
    }

    // Trusted execution boundary for the process tree. The slot is what makes
    // the outer timeout below actually signals the command's process group:
    // without it the dropped future only `kill_on_drop`s the direct child
    // (`sh` / the sandbox wrapper), allowing descendants to be reparented.
    let process_group = ProcessGroupSlot::default();
    // Outer wall-clock timeout, independent of the shell tool's own minimum
    // limit. `args.timeout` is *not* the effective limit: the tool floors it at
    // `max(timeout + 30, 120)` (see `run_shell_command_limit_secs`), so it can
    // never cut this call off before the precheck budget below expires. The
    // precheck deadline is therefore enforced here, on the outside.
    let outcome = tokio::time::timeout(
        Duration::from_secs(precheck.timeout_secs),
        scope_process_group(
            process_group.clone(),
            state.tool_executor.execute_with_hooks_raw(
                &ctx,
                &format!("{PRECHECK_SESSION_PREFIX}{}", invocation.run_id),
                PRECHECK_TOOL,
                args,
            ),
        ),
    )
    .await;

    match outcome {
        Ok(Ok(_output)) => Ok(()),
        Ok(Err(err)) => {
            let code = err.code.as_deref().unwrap_or("execution_error");
            skip(
                state,
                invocation,
                format!("precheck {code}: {}", err.message),
            )
            .await
        }
        Err(_elapsed) => {
            // Dropping the future may kill only the direct child, and it can
            // already be a zombie awaiting reaping. Signal any recorded group
            // as well; a successful return confirms delivery, not group exit.
            let termination = process_group.terminate();
            let mut reason = format!("precheck timeout after {}s", precheck.timeout_secs);
            match termination {
                ProcessTreeTermination::NotSpawned => {}
                ProcessTreeTermination::Signalled(target) => {
                    reason.push_str(&format!("; signalled {target}"));
                }
                ProcessTreeTermination::NotRunning(target) => reason.push_str(&format!(
                    "; {target} not_running (no live members; normally already reaped)"
                )),
                ProcessTreeTermination::Failed(target) => {
                    reason.push_str(&format!("; process tree cleanup failed: {target}"));
                }
            }
            skip(state, invocation, reason).await
        }
    }
}

/// Persist the `skipped_precheck` row, then surface `reason` as the failure.
///
/// A failed append is reported too (never a silent "recorded"), but the
/// original precheck reason stays first so operators see why the run was
/// skipped.
async fn skip(
    state: &DaemonState,
    invocation: &RunInvocation,
    reason: String,
) -> Result<(), PrecheckFailure> {
    record_skipped_precheck(state, invocation, &reason)
        .await
        .map_err(|err| PrecheckFailure {
            reason: format!("{reason}; failed to record skipped_precheck: {err}"),
        })?;
    Err(PrecheckFailure { reason })
}

#[cfg(test)]
thread_local! {
    /// `(workdir, effective_mode)` of every spied `run_shell_command` call.
    static OBSERVED_CONTEXT: std::cell::RefCell<Vec<(Option<std::path::PathBuf>, crate::sandbox::EffectiveMode)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::memory_session::worktree_of;
    use crate::daemon::automations::model::ReportTo;
    use crate::daemon::automations::model::{PermissionModeSetting, SessionPolicy, Target, When};
    use crate::daemon::automations::store::{AutomationStore, RunLog};
    use crate::daemon::global_events::GlobalEventKind;
    use crate::runtime::guardian::{Guardian, GuardianConfig};
    use crate::runtime::hooks::{HookAction, HookDefinition, HookEvent, HookManager};
    use crate::state::AppState;
    use crate::teams::needs_you_sink::{NeedsYouKind, NeedsYouStatus};
    use crate::tools::executor::ToolExecutor;
    use crate::tools::{Tool, ToolError, ToolOutput};
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Registry-level spy that replaces `run_shell_command` for one test and
    /// records the trusted `ToolContext` it was invoked with.
    ///
    /// `execute_with_hooks_raw` and the whole executor path still run for real;
    /// only the tool itself is swapped through the public `ToolRegistry::register`
    /// DI point, so the production code needs no test-only observation seam.
    struct ContextSpyTool;

    /// Leaves a chosen PGID in the production precheck slot and then stays
    /// alive until the real outer deadline drops this tool future.
    #[cfg(unix)]
    struct PrecheckProcessGroupTool(i32);

    #[cfg(unix)]
    #[async_trait::async_trait]
    impl Tool for PrecheckProcessGroupTool {
        fn name(&self) -> &str {
            PRECHECK_TOOL
        }

        fn description(&self) -> &str {
            "exercises precheck process-group cleanup outcomes"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            unreachable!("execute_with_context is overridden")
        }

        async fn execute_with_context(
            &self,
            _context: &ToolContext<'_>,
            _input: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            crate::tools::execution::run_shell_command::record_scoped_process_group_for_test(
                self.0,
            );
            std::future::pending().await
        }
    }

    #[async_trait::async_trait]
    impl Tool for ContextSpyTool {
        fn name(&self) -> &str {
            PRECHECK_TOOL
        }

        fn description(&self) -> &str {
            "records the trusted ToolContext of one shell call"
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            })
        }

        async fn execute(&self, _input: serde_json::Value) -> Result<ToolOutput, ToolError> {
            unreachable!("execute_with_context is overridden and records the context")
        }

        async fn execute_with_context(
            &self,
            context: &ToolContext<'_>,
            _input: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            OBSERVED_CONTEXT.with(|slot| {
                slot.borrow_mut().push((
                    context.workdir.map(std::path::Path::to_path_buf),
                    context.effective_mode,
                ))
            });
            Ok(ToolOutput::text("spied"))
        }
    }

    /// Cross-platform "write a file in the current directory" command.
    fn touch_command(name: &str) -> String {
        if cfg!(windows) {
            format!("cmd /C echo ran > {name}")
        } else {
            format!("printf 'ran' > {name}")
        }
    }

    /// Cross-platform failing command (exit 3).
    fn failing_test_command() -> String {
        if cfg!(windows) {
            "cmd /C exit 3".to_string()
        } else {
            "exit 3".to_string()
        }
    }

    /// Cross-platform sleeping command.
    fn sleeping_test_command(secs: u64) -> String {
        if cfg!(windows) {
            format!("ping -n {} 127.0.0.1 > NUL", secs + 1)
        } else {
            format!("sleep {secs}")
        }
    }

    fn sample_automation(name: &str) -> Automation {
        Automation::new(
            name.to_string(),
            When::Cron {
                expr: "0 9 * * *".to_string(),
                tz: "Asia/Shanghai".to_string(),
            },
            "say hi".to_string(),
            Target::Workspace {
                path: "/tmp/ws".to_string(),
            },
        )
    }

    async fn execute_prepared(
        state: Arc<DaemonState>,
        automation: Automation,
        scheduled_for: DateTime<Utc>,
        flags: BTreeSet<RunFlag>,
        bypass: bool,
    ) -> anyhow::Result<RunRecord> {
        match state.automation_store.get(&automation.id).await? {
            Some(_) => {
                state
                    .automation_store
                    .update(&automation.id, |stored| {
                        *stored = automation.clone();
                    })
                    .await?;
            }
            None => {
                state.automation_store.insert(automation.clone()).await?;
            }
        }
        let prompt = automation.prompt.clone();
        let invocation = prepare_run(state.clone(), automation, scheduled_for, flags).await?;
        execute_run(state, invocation, bypass, prompt).await
    }

    fn init_git_repo(root: &Path) {
        let run = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "automation-test@example.invalid"]);
        run(&["config", "user.name", "Automation Test"]);
        std::fs::write(root.join("tracked.txt"), "initial\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "initial"]);
    }

    fn sample_repo_automation(worktree: bool, policy: SessionPolicy) -> Automation {
        let mut automation = sample_automation("repo");
        automation.target = Target::Repo {
            project: String::new(),
            worktree,
        };
        automation.session_policy = policy;
        automation
    }

    /// Hermetic daemon state with a tempdir-backed automation store and run
    /// log. `customize_executor` lets a test install a real guardian or hook
    /// manager; every other part of the tool path stays production.
    async fn automation_test_state_with(
        customize_executor: impl FnOnce(ToolExecutor) -> ToolExecutor,
    ) -> (Arc<DaemonState>, tempfile::TempDir) {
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
        // Swap the production executor out for a placeholder so the customizer
        // can take it by value, then install the customized one.
        let placeholder = ToolExecutor::new(
            Arc::clone(&state.tool_registry),
            state.tool_executor.policy().clone(),
        );
        let production = std::mem::replace(&mut state.tool_executor, placeholder);
        state.tool_executor = customize_executor(production);
        (Arc::new(state), temp)
    }

    async fn automation_test_state() -> (Arc<DaemonState>, tempfile::TempDir) {
        automation_test_state_with(|executor| executor).await
    }

    async fn successful_automation_test_state() -> (
        Arc<DaemonState>,
        tempfile::TempDir,
        Arc<tokio::sync::Notify>,
        Arc<tokio::sync::Notify>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        async fn chat_completions(
            axum::extract::State(upstream): axum::extract::State<Upstream>,
            axum::Json(body): axum::Json<serde_json::Value>,
        ) -> axum::response::Response {
            if !body
                .get("stream")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                return axum::Json(serde_json::json!({
                    "id": "resp-1",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "test-model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "{}"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                }))
                .into_response();
            }
            if upstream.block_first.load(AtomicOrdering::SeqCst)
                && upstream.calls.fetch_add(1, AtomicOrdering::SeqCst) == 0
            {
                upstream.first_started.notify_one();
                upstream.release_first.notified().await;
            }
            let sse = concat!(
                "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"test-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );

            ([("content-type", "text/event-stream")], sse.to_string()).into_response()
        }

        #[derive(Clone)]
        struct Upstream {
            calls: Arc<AtomicUsize>,
            block_first: Arc<std::sync::atomic::AtomicBool>,
            first_started: Arc<tokio::sync::Notify>,
            release_first: Arc<tokio::sync::Notify>,
        }

        let first_started = Arc::new(tokio::sync::Notify::new());
        let release_first = Arc::new(tokio::sync::Notify::new());
        let block_first = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let upstream = Upstream {
            calls: Arc::new(AtomicUsize::new(0)),
            block_first: block_first.clone(),
            first_started: first_started.clone(),
            release_first: release_first.clone(),
        };

        let app = axum::Router::new()
            .route(
                "/v1/chat/completions",
                axum::routing::post(chat_completions),
            )
            .with_state(upstream);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        settings.models.main.name = "test-model".to_string();
        settings.models.main.base_url = Some(format!("http://{address}/v1"));
        settings.models.main.api_key = Some("test-key".to_string());
        settings.models.main.provider = Some("openai".to_string());
        settings.models.transport.max_tokens = 100;
        settings.models.transport.streaming = true;
        let app = AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        let mut daemon = DaemonState::new(app).await;
        daemon.automation_store =
            Arc::new(AutomationStore::new(temp.path().join("automations.json")));
        daemon.automation_runs = Arc::new(RunLog::new(temp.path().join("automations/runs.jsonl")));
        let state = Arc::new(daemon);
        state.start_background_continuation_scheduler();
        (state, temp, first_started, release_first, block_first)
    }

    async fn prepared(state: Arc<DaemonState>, automation: Automation) -> RunInvocation {
        prepare_run(state, automation, Utc::now(), BTreeSet::new())
            .await
            .expect("prepare running invocation")
    }

    async fn latest(state: &DaemonState, run_id: &str) -> RunRecord {
        state
            .automation_runs
            .get(run_id)
            .await
            .unwrap()
            .expect("run history row")
    }

    async fn wait_for_terminal(state: &DaemonState, run_id: &str) -> RunRecord {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let record = latest(state, run_id).await;
                if record.status != RunStatus::Running {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("accepted run watcher must publish a terminal row")
    }

    fn publish_queued_terminal(state: &DaemonState, session_id: &str, run_id: &str) {
        publish_queued_event(
            state,
            session_id,
            run_id,
            crate::daemon::run_loop::SessionEventKind::TurnDone,
            serde_json::json!({"finish_reason": "stop"}),
        );
    }

    fn publish_queued_event(
        state: &DaemonState,
        session_id: &str,
        run_id: &str,
        kind: crate::daemon::run_loop::SessionEventKind,
        data: serde_json::Value,
    ) {
        let seq = state
            .session_seq_counter(session_id)
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let event = crate::daemon::run_loop::SessionEvent {
            seq,
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            kind,
            data,
        };
        let _ = state.session_event_hub.send(event.clone());
        state
            .session_buffer(session_id)
            .write()
            .unwrap()
            .push(event);
    }

    fn sample_running_record(run_id: &str, automation_id: &str, session_id: &str) -> RunRecord {
        RunRecord {
            run_id: run_id.to_string(),
            automation_id: automation_id.to_string(),
            scheduled_for: Utc::now(),
            started_at: Utc::now(),
            finished_at: None,
            status: RunStatus::Running,
            session_id: Some(session_id.to_string()),
            worktree_path: None,
            flags: Vec::new(),
            note: None,
        }
    }

    #[test]
    fn terminal_mapping_waits_through_tool_rounds_and_distinguishes_cancellation() {
        let event = |kind, data| crate::daemon::run_loop::SessionEvent {
            seq: 1,
            session_id: "s-target".into(),
            run_id: "target-run".into(),
            kind,
            data,
        };
        use crate::daemon::run_loop::SessionEventKind;
        assert_eq!(
            map_terminal_event(&event(
                SessionEventKind::TurnDone,
                serde_json::json!({"finish_reason": "tool_calls"}),
            )),
            None,
            "tool_calls is a round boundary, not the end of the turn"
        );
        assert_eq!(
            map_terminal_event(&event(
                SessionEventKind::TurnDone,
                serde_json::json!({"finish_reason": "stop"}),
            )),
            Some(RunStatus::Succeeded)
        );
        assert_eq!(
            map_terminal_event(&event(
                SessionEventKind::TurnError,
                serde_json::json!({"message": "model failed"}),
            )),
            Some(RunStatus::Failed)
        );
        assert_eq!(
            map_terminal_event(&event(
                SessionEventKind::TurnError,
                serde_json::json!({"message": "stopped", "reason": "cancelled"}),
            )),
            Some(RunStatus::Cancelled)
        );
    }

    #[tokio::test]
    async fn watcher_ignores_other_run_and_maps_terminal_events() {
        let (state, _temp) = automation_test_state().await;
        let automation = sample_automation("watch");
        let record = sample_running_record("target-run", &automation.id, "s-target");
        let previous = sample_running_record("previous", &automation.id, "s-target");
        state.automation_runs.append(&record).await.unwrap();
        state.automation_runs.append(&previous).await.unwrap();
        let subscription = crate::daemon::run_loop::subscribe_session_events(
            Some(0),
            &state.session_buffer("s-target"),
            &state.session_event_hub,
        );
        spawn_run_watcher(state.clone(), automation, record, subscription);

        publish_queued_event(
            &state,
            "s-target",
            "previous",
            crate::daemon::run_loop::SessionEventKind::TurnError,
            serde_json::json!({"message": "old"}),
        );
        publish_queued_event(
            &state,
            "other-session",
            "target-run",
            crate::daemon::run_loop::SessionEventKind::TurnError,
            serde_json::json!({"message": "wrong session"}),
        );
        publish_queued_event(
            &state,
            "s-target",
            "target-run",
            crate::daemon::run_loop::SessionEventKind::TurnDone,
            serde_json::json!({"finish_reason": "stop"}),
        );

        let terminal = wait_for_terminal(&state, "target-run").await;
        assert_eq!(terminal.status, RunStatus::Succeeded);
        assert_eq!(terminal.session_id.as_deref(), Some("s-target"));
        assert_eq!(latest(&state, "previous").await.status, RunStatus::Running);
    }

    #[tokio::test]
    async fn watcher_records_error_and_cancelled_terminal_notes() {
        for (run_id, reason, expected, note) in [
            ("failed-run", None, RunStatus::Failed, "model failed"),
            (
                "cancelled-run",
                Some("cancelled"),
                RunStatus::Cancelled,
                "stopped by user",
            ),
        ] {
            let (state, _temp) = automation_test_state().await;
            let automation = sample_automation(run_id);
            let record = sample_running_record(run_id, &automation.id, "s-target");
            state.automation_runs.append(&record).await.unwrap();
            let subscription = crate::daemon::run_loop::subscribe_session_events(
                Some(0),
                &state.session_buffer("s-target"),
                &state.session_event_hub,
            );
            spawn_run_watcher_with_timeout(
                state.clone(),
                automation,
                record,
                subscription,
                Duration::from_secs(1),
            );
            let mut data = serde_json::json!({"message": note});
            if let Some(reason) = reason {
                data["reason"] = serde_json::json!(reason);
            }
            publish_queued_event(
                &state,
                "s-target",
                run_id,
                crate::daemon::run_loop::SessionEventKind::TurnError,
                data,
            );
            let terminal = wait_for_terminal(&state, run_id).await;
            assert_eq!(terminal.status, expected);
            assert_eq!(terminal.note.as_deref(), Some(note));
        }
    }

    #[tokio::test]
    async fn watcher_timeout_is_failed() {
        let (state, _temp) = automation_test_state().await;
        let automation = sample_automation("watch-timeout");
        let record = sample_running_record("timeout-run", &automation.id, "s-target");
        state.automation_runs.append(&record).await.unwrap();
        let subscription = crate::daemon::run_loop::subscribe_session_events(
            Some(0),
            &state.session_buffer("s-target"),
            &state.session_event_hub,
        );
        spawn_run_watcher_with_timeout(
            state.clone(),
            automation,
            record,
            subscription,
            Duration::from_millis(25),
        );
        let terminal = wait_for_terminal(&state, "timeout-run").await;
        assert_eq!(terminal.status, RunStatus::Failed);
        assert_eq!(terminal.note.as_deref(), Some("watch timeout"));
    }

    async fn finish_sample_run(
        state: &Arc<DaemonState>,
        report_to: crate::daemon::automations::model::ReportTo,
    ) {
        let mut automation = sample_automation("finish");
        automation.report_to = report_to;
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let record = sample_running_record("target-run", &automation.id, "s-target");
        state.automation_runs.append(&record).await.unwrap();
        let subscription = crate::daemon::run_loop::subscribe_session_events(
            Some(0),
            &state.session_buffer("s-target"),
            &state.session_event_hub,
        );
        spawn_run_watcher(state.clone(), automation, record, subscription);
        publish_queued_event(
            state,
            "s-target",
            "target-run",
            crate::daemon::run_loop::SessionEventKind::TurnDone,
            serde_json::json!({"finish_reason": "stop"}),
        );
        let done = wait_for_terminal(state, "target-run").await;
        assert_eq!(done.status, RunStatus::Succeeded);
    }

    #[tokio::test]
    async fn automation_events_share_global_sequence_and_needs_you_is_optional() {
        let (state, _temp) = automation_test_state().await;
        let mut rx = state.global_event_hub.subscribe();
        state.broadcast_global(
            GlobalEventKind::AutomationChanged,
            serde_json::json!({"automation_id": "a-1", "action": "created"}),
        );
        finish_sample_run(&state, ReportTo::Both).await;

        async fn next(
            rx: &mut tokio::sync::broadcast::Receiver<crate::daemon::global_events::GlobalEvent>,
        ) -> crate::daemon::global_events::GlobalEvent {
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("automation must publish its global event")
                .unwrap()
        }
        let first = next(&mut rx).await;
        let second = next(&mut rx).await;
        let third = next(&mut rx).await;
        assert_eq!(first.kind, GlobalEventKind::AutomationChanged);
        assert_eq!(second.kind, GlobalEventKind::NeedsYouChanged);
        assert_eq!(second.seq, first.seq + 1);
        assert_eq!(third.kind, GlobalEventKind::AutomationRunChanged);
        assert_eq!(third.seq, second.seq + 1);
        assert_eq!(third.data["run_id"], "target-run");
        assert_eq!(third.data["status"], "succeeded");
        assert_eq!(third.data["session_id"], "s-target");
        assert!(third.data["automation_id"].is_string());
        assert_eq!(second.data["id"], "automation-result:target-run");
        assert_eq!(second.data["kind"], "automation_result");
        assert_eq!(second.data["status"], "resolved");
        assert_eq!(second.data["session_id"], "s-target");
        assert_eq!(
            second.data["summary"],
            format!(
                "Automation {}: Succeeded",
                third.data["automation_id"].as_str().unwrap()
            )
        );
        assert!(state
            .needs_you_store
            .snapshot()
            .iter()
            .any(|entry| entry.kind == NeedsYouKind::AutomationResult));
        assert_eq!(
            latest(&state, "target-run").await.status,
            RunStatus::Succeeded
        );
        let stored = state
            .automation_store
            .list()
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(stored.last_session_id.as_deref(), Some("s-target"));
        assert!(stored.last_run_at.is_some());

        let notifications: Vec<_> = state
            .needs_you_store
            .snapshot()
            .into_iter()
            .filter(|entry| entry.kind == NeedsYouKind::AutomationResult)
            .collect();
        assert_eq!(notifications.len(), 1);
        let entry = &notifications[0];
        assert_eq!(entry.status, NeedsYouStatus::Resolved);
        assert_eq!(entry.payload["run_id"], "target-run");
        assert_eq!(entry.payload["status"], "succeeded");
        assert_eq!(entry.payload["session_id"], "s-target");
        assert!(entry.payload["automation_id"].is_string());
        assert_eq!(state.needs_you_store.count_pending(), 0);
        assert!(state
            .needs_you_store
            .undelivered_for_session("s-target")
            .is_empty());
    }

    #[tokio::test]
    async fn report_to_session_persists_real_history_without_result_notifications() {
        let (state, _temp, _first_started, _release_first, _block_first) =
            successful_automation_test_state().await;
        let mut automation = sample_repo_automation(false, SessionPolicy::Fresh);
        automation.report_to = ReportTo::Session;
        automation.prompt = "session history survives without notifications".to_string();
        let session =
            execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
                .await
                .expect("real automation run is accepted");
        let session_id = session.session_id.expect("automation session id");
        let terminal = wait_for_terminal(&state, &session.run_id).await;
        assert_eq!(terminal.status, RunStatus::Succeeded);

        let persisted = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let Some((_, session)) = state.resolve_session(&session_id).await else {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                };
                if session
                    .messages
                    .iter()
                    .any(|message| message.role == "assistant" && message.content == "done")
                {
                    break session;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("real post_run final history save completes");
        assert!(persisted.messages.iter().any(|message| {
            message.role == "user"
                && message
                    .content
                    .contains("session history survives without notifications")
        }));
        assert!(!state
            .needs_you_store
            .snapshot()
            .iter()
            .any(|entry| entry.kind == NeedsYouKind::AutomationResult));
    }

    #[tokio::test]
    async fn precheck_skip_uses_report_to_needs_you_without_creating_a_session() {
        let (state, _temp) = automation_test_state().await;
        let mut automation = sample_automation("skipped-notification");
        automation.report_to = ReportTo::NeedsYou;
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let failure = execute_precheck(
            &state,
            &invocation,
            &Precheck {
                cmd: failing_test_command(),
                timeout_secs: 30,
            },
            _temp.path(),
        )
        .await
        .unwrap_err();
        let done = latest(&state, &invocation.run_id).await;
        assert_eq!(done.status, RunStatus::SkippedPrecheck);
        let notifications = state.needs_you_store.snapshot();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].kind, NeedsYouKind::AutomationResult);
        assert_eq!(notifications[0].status, NeedsYouStatus::Resolved);
        assert_eq!(notifications[0].payload["status"], "skipped_precheck");
        assert_eq!(notifications[0].payload["note"], failure.reason);
        assert!(notifications[0].payload["session_id"].is_null());
        assert_eq!(state.needs_you_store.count_pending(), 0);
        assert_no_session(&state).await;
    }

    #[tokio::test]
    async fn pre_session_failure_uses_terminal_reporting() {
        let (state, _temp) = automation_test_state().await;
        let mut automation = sample_automation("failed-notification");
        automation.report_to = ReportTo::NeedsYou;
        automation.target = Target::Workspace {
            path: _temp.path().join("missing").display().to_string(),
        };
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let error = execute_run(
            state.clone(),
            invocation.clone(),
            true,
            "must not run".to_string(),
        )
        .await
        .unwrap_err();
        let entry = state
            .needs_you_store
            .snapshot()
            .into_iter()
            .find(|entry| entry.kind == NeedsYouKind::AutomationResult)
            .expect("pre-session terminal failure should notify NeedsYou");
        assert_eq!(entry.payload["status"], "failed");
        assert_eq!(entry.payload["note"], error.to_string());
        assert!(entry.payload["session_id"].is_null());
    }

    async fn assert_no_session(state: &DaemonState) {
        assert!(
            state.session_manager.list().await.unwrap().is_empty(),
            "no session may be created for a skipped run"
        );
    }

    /// The precheck runs in the resolved target directory (not the process
    /// cwd), and success leaves the `running` row intact.
    #[tokio::test]
    async fn precheck_success_runs_in_trusted_workdir() {
        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("workdir")).await;
        let precheck = Precheck {
            cmd: touch_command("precheck-ran.txt"),
            timeout_secs: 60,
        };
        execute_precheck(&state, &invocation, &precheck, dir.path())
            .await
            .expect("precheck succeeds");
        assert!(
            dir.path().join("precheck-ran.txt").exists(),
            "the precheck must run with workdir = the resolved target directory"
        );
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::Running);
        assert_eq!(row.session_id, None);
        assert_no_session(&state).await;
    }

    #[cfg(unix)]
    async fn precheck_timeout_with_process_group(pgid: i32) -> (PrecheckFailure, RunRecord) {
        let (state, _temp) = automation_test_state().await;
        state
            .tool_registry
            .register(Box::new(PrecheckProcessGroupTool(pgid)));
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("cleanup-audit")).await;
        let pending = Precheck {
            cmd: "unused by process-group test tool".to_string(),
            timeout_secs: 1,
        };
        let failure = tokio::time::timeout(
            Duration::from_secs(10),
            execute_precheck(&state, &invocation, &pending, dir.path()),
        )
        .await
        .expect("the real precheck deadline must fire")
        .unwrap_err();
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.note.as_deref(), Some(failure.reason.as_str()));
        assert_no_session(&state).await;
        (failure, row)
    }

    /// An OS error must remain a failed cleanup, never a successful tree exit.
    /// The daemon's own PGID deterministically exercises the safety error
    /// without sending a signal to this test process or any of its children.
    #[cfg(unix)]
    #[tokio::test]
    async fn precheck_timeout_does_not_claim_failed_cleanup_succeeded() {
        // SAFETY: `getpgrp` only reads this process's process-group id.
        let own_pgid = unsafe { libc::getpgrp() };
        let (failure, row) = precheck_timeout_with_process_group(own_pgid).await;
        let expected = format!(
            "precheck timeout after 1s; process tree cleanup failed: process group {own_pgid}: refusing to signal the daemon's own process group"
        );
        assert_eq!(failure.reason, expected);
        assert_eq!(row.note.as_deref(), Some(expected.as_str()));
    }

    /// The root shell can exit while a background worker still owns the
    /// captured stdout/stderr pipes. Reaping that root must not disarm cleanup:
    /// the outer deadline still has to reach the live worker's process group.
    #[cfg(unix)]
    #[tokio::test]
    async fn precheck_timeout_kills_worker_after_root_shell_exits() {
        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("orphaned-worker")).await;
        let pending = Precheck {
            cmd: "echo $$ > shell.pid; sleep 30 & echo $! > worker.pid".to_string(),
            timeout_secs: 2,
        };
        let state_for_run = state.clone();
        let invocation_for_run = invocation.clone();
        let run_dir = dir.path().to_path_buf();
        let mut run = tokio::spawn(async move {
            execute_precheck(&state_for_run, &invocation_for_run, &pending, &run_dir).await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dir.path().join("shell.pid").exists() || !dir.path().join("worker.pid").exists()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the real shell and worker must write their pids");
        let shell_pid = read_pid(dir.path(), "shell.pid");
        let worker_pid = read_pid(dir.path(), "worker.pid");
        assert!(
            wait_until_dead(shell_pid).await,
            "the root shell (pid {shell_pid}) must be reaped before the deadline"
        );
        assert!(
            process_alive(worker_pid),
            "the pipe-owning worker (pid {worker_pid}) must still be alive after the root is reaped"
        );
        let failure = tokio::time::timeout(Duration::from_secs(15), &mut run)
            .await
            .expect("the precheck deadline must fire while the worker owns the pipes")
            .expect("the real precheck task must not panic")
            .expect_err("a live pipe-owning worker cannot pass the precheck");
        assert!(
            failure.reason.contains("signalled process group")
                || failure.reason.contains("not_running"),
            "cleanup outcome must be explicit, got: {}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("terminated process group"),
            "signal delivery must not be described as confirmed exit: {}",
            failure.reason
        );
        assert!(
            wait_until_dead(shell_pid).await,
            "the root shell (pid {shell_pid}) must remain reaped"
        );
        assert!(
            wait_until_dead(worker_pid).await,
            "the pipe-owning worker (pid {worker_pid}) must die at the precheck deadline"
        );
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.note.as_deref(), Some(failure.reason.as_str()));
        assert_no_session(&state).await;
    }

    /// `kill(-pgid)` returning zero proves only signal delivery. The precheck
    /// must not claim that it observed every group member exit.
    #[cfg(unix)]
    #[tokio::test]
    async fn precheck_timeout_reports_signal_delivery_not_confirmed_exit() {
        let mut command = std::process::Command::new("sleep");
        command.arg("30");
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
        let mut process = command.spawn().expect("spawn real process-group leader");
        let pgid = i32::try_from(process.id()).expect("pid fits i32");
        use futures::FutureExt as _;
        let result = std::panic::AssertUnwindSafe(precheck_timeout_with_process_group(pgid))
            .catch_unwind()
            .await;
        let _ = process.kill();
        let _ = process.wait();
        let (failure, row) = result.expect("precheck itself must not panic");
        let expected = format!("precheck timeout after 1s; signalled process group {pgid}");
        assert_eq!(failure.reason, expected);
        assert_eq!(row.note.as_deref(), Some(expected.as_str()));
    }

    /// ESRCH means the group has already disappeared. It is not evidence that
    /// this deadline killed it, but it is also not a failed tree cleanup.
    #[cfg(unix)]
    #[tokio::test]
    async fn precheck_timeout_reports_esrch_as_not_running() {
        let missing_pgid = i32::MAX;
        let (failure, row) = precheck_timeout_with_process_group(missing_pgid).await;
        let expected = format!(
            "precheck timeout after 1s; process group {missing_pgid} not_running (no live members; normally already reaped)"
        );
        assert_eq!(failure.reason, expected);
        assert_eq!(row.note.as_deref(), Some(expected.as_str()));
    }

    /// A non-zero precheck exit is `skipped_precheck`, with no session and no
    /// prompt submission.
    #[tokio::test]
    async fn precheck_nonzero_skips_before_session_and_prompt() {
        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("precheck")).await;
        let precheck = Precheck {
            cmd: failing_test_command(),
            timeout_secs: 60,
        };
        let err = execute_precheck(&state, &invocation, &precheck, dir.path())
            .await
            .unwrap_err();
        assert!(
            err.reason.contains("non_zero_exit"),
            "reason must name the tool failure code, got: {}",
            err.reason
        );
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.session_id, None);
        assert_eq!(row.note.as_deref(), Some(err.reason.as_str()));
        assert_no_session(&state).await;
    }

    /// A guardian denial is caught before any process is spawned, and yields
    /// the same `skipped_precheck` terminal state.
    #[tokio::test]
    async fn precheck_guardian_denial_skips_before_spawn() {
        let (state, _temp) = automation_test_state_with(|executor| {
            executor.with_guardian(Guardian::new(GuardianConfig {
                enabled: true,
                llm_review: false,
                auto_deny_critical: true,
            }))
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("guardian")).await;
        let precheck = Precheck {
            cmd: "rm -rf / --no-preserve-root".to_string(),
            timeout_secs: 60,
        };
        let err = execute_precheck(&state, &invocation, &precheck, dir.path())
            .await
            .unwrap_err();
        assert!(
            err.reason.contains("guardian_denied"),
            "a guardian denial must be reported as guardian_denied, got: {}",
            err.reason
        );
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.session_id, None);
        assert_no_session(&state).await;
    }

    /// A PreToolUse hook returning `continue_execution=false` blocks the
    /// precheck through the real hook path and yields `hook_blocked`.
    #[tokio::test]
    async fn precheck_hook_block_is_skipped() {
        let mut hooks = HookManager::default();
        hooks.register_workflow_hooks(vec![HookDefinition {
            event: HookEvent::PreToolUse,
            matcher: Some(PRECHECK_TOOL.to_string()),
            when_state: None,
            actions: vec![HookAction::Command {
                // CC-compatible block protocol: exit 2 with the reason on stderr.
                command: "echo 'blocked by test hook' >&2; exit 2".to_string(),
                timeout_secs: 10,
            }],
        }]);
        let hook_manager = Arc::new(hooks);
        let (state, _temp) =
            automation_test_state_with(|executor| executor.with_hooks(hook_manager)).await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("hook")).await;
        let precheck = Precheck {
            cmd: touch_command("must-not-exist.txt"),
            timeout_secs: 60,
        };
        let err = execute_precheck(&state, &invocation, &precheck, dir.path())
            .await
            .unwrap_err();
        assert!(
            err.reason.contains("hook_blocked"),
            "a blocked precheck must surface hook_blocked, got: {}",
            err.reason
        );
        assert!(
            !dir.path().join("must-not-exist.txt").exists(),
            "a hook-blocked precheck must not run"
        );
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.session_id, None);
        assert_no_session(&state).await;
    }

    /// The outer precheck timeout is independent of the shell tool's own
    /// minimum limit (`max(timeout + 30, 120)`), so a 1s budget really cuts a
    /// long command off instead of waiting 120s.
    ///
    /// Uses a real (short) 1s deadline: `tokio`'s `test-util` paused clock is
    /// not enabled in this workspace, and a 1s wait is cheap and deterministic.
    #[tokio::test]
    async fn precheck_timeout_is_skipped() {
        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("timeout")).await;
        let pending = Precheck {
            cmd: sleeping_test_command(30),
            timeout_secs: 1,
        };
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            execute_precheck(&state, &invocation, &pending, dir.path()),
        )
        .await
        .expect("the outer precheck timeout must fire, not the 120s tool limit")
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "the outer timeout must cut the precheck off early"
        );
        assert!(
            err.reason.contains("timeout"),
            "a timed-out precheck must report timeout, got: {}",
            err.reason
        );
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.session_id, None);
        assert_no_session(&state).await;
    }

    /// Command that stays in the shell (so `sh` is not replaced by `exec`) while
    /// a real worker child sleeps in the *same* process group. Both pids are
    /// written into the workdir so the test can observe the whole tree.
    fn process_tree_command() -> String {
        "echo $$ > shell.pid; sleep 30 & echo $! > worker.pid; wait".to_string()
    }

    /// Unix-only liveness probe: `kill(pid, 0)` answers whether `pid` still
    /// names a live process (zombies count as live until their parent reaps
    /// them, so callers poll with a deadline).
    #[cfg(unix)]
    fn process_alive(pid: i32) -> bool {
        // SAFETY: signal 0 performs no signal delivery — it only checks that
        // `pid` exists and that we may signal it.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM means the process exists but belongs to someone else.
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// Read a pid the precheck command wrote into `dir`.
    fn read_pid(dir: &std::path::Path, name: &str) -> i32 {
        let raw = std::fs::read_to_string(dir.join(name))
            .unwrap_or_else(|e| panic!("{name} must be written by the precheck: {e}"));
        raw.trim().parse::<i32>().expect("pid is an integer")
    }

    /// Poll until `pid` disappears, so reaping latency (reparent to PID 1) is
    /// absorbed instead of making the assertion flaky.
    #[cfg(unix)]
    async fn wait_until_dead(pid: i32) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if !process_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// A timed-out precheck must not leave its command tree running.
    ///
    /// Before the fix the outer timeout only dropped the tool future:
    /// `kill_on_drop` killed the direct child (`sh` / the sandbox wrapper)
    /// while the worker kept running reparented to PID 1. The precheck must
    /// terminate the *whole* process group it spawned.
    #[cfg(unix)]
    #[tokio::test]
    async fn precheck_timeout_terminates_the_whole_process_group() {
        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("pgid-kill")).await;
        let pending = Precheck {
            cmd: process_tree_command(),
            timeout_secs: 2,
        };
        let started = std::time::Instant::now();
        let err = tokio::time::timeout(
            Duration::from_secs(20),
            execute_precheck(&state, &invocation, &pending, dir.path()),
        )
        .await
        .expect("the outer precheck timeout must fire")
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the outer timeout must cut the precheck off early"
        );
        assert!(
            err.reason.contains("timeout"),
            "a timed-out precheck must report timeout, got: {}",
            err.reason
        );

        let shell_pid = read_pid(dir.path(), "shell.pid");
        let worker_pid = read_pid(dir.path(), "worker.pid");
        assert!(
            wait_until_dead(shell_pid).await,
            "the precheck shell (pid {shell_pid}) must be terminated with its process group"
        );
        assert!(
            wait_until_dead(worker_pid).await,
            "the precheck worker (pid {worker_pid}) must not outlive the timed-out precheck"
        );

        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.session_id, None);
        assert_no_session(&state).await;
    }

    /// Terminating the timed-out precheck's process group must not touch an
    /// unrelated process that happens to run at the same time.
    #[cfg(unix)]
    #[tokio::test]
    async fn precheck_timeout_kill_spares_unrelated_processes() {
        let mut bystander = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn a bystander process");
        let bystander_pid = i32::try_from(bystander.id()).expect("bystander pid fits in i32");

        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("pgid-scope")).await;
        let pending = Precheck {
            cmd: process_tree_command(),
            timeout_secs: 2,
        };
        let err = tokio::time::timeout(
            Duration::from_secs(20),
            execute_precheck(&state, &invocation, &pending, dir.path()),
        )
        .await
        .expect("the outer precheck timeout must fire")
        .unwrap_err();
        assert!(err.reason.contains("timeout"), "got: {}", err.reason);

        let worker_pid = read_pid(dir.path(), "worker.pid");
        assert!(
            wait_until_dead(worker_pid).await,
            "the precheck worker (pid {worker_pid}) must be terminated"
        );
        assert!(
            process_alive(bystander_pid),
            "an unrelated process (pid {bystander_pid}) must survive the precheck group kill"
        );
        let _ = bystander.kill();
        let _ = bystander.wait();
    }

    /// A non-Critical guardian verdict is `allowed` (even when it asks for
    /// approval), so the precheck must not add a second gate on top of it.
    ///
    /// `git push` classifies as Medium risk: `guardian_check` logs the
    /// `requires_approval` flag and returns `None`, so the command runs. This
    /// pins the "precheck does not tighten the guardian" contract: only an
    /// actual denial (Critical under `auto_deny_critical`) short-circuits.
    #[tokio::test]
    async fn precheck_guardian_allows_non_critical_command() {
        let (state, _temp) = automation_test_state_with(|executor| {
            executor.with_guardian(Guardian::new(GuardianConfig {
                enabled: true,
                llm_review: false,
                auto_deny_critical: true,
            }))
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let invocation = prepared(state.clone(), sample_automation("guardian-allowed")).await;
        // Medium risk (matches the `git push` caution pattern) yet harmless.
        let precheck = Precheck {
            cmd: touch_command("guardian-allowed.txt").replace("ran", "git push"),
            timeout_secs: 60,
        };
        execute_precheck(&state, &invocation, &precheck, dir.path())
            .await
            .expect("an allowed (Medium-risk) precheck must run");
        assert!(
            dir.path().join("guardian-allowed.txt").exists(),
            "the allowed precheck must actually execute"
        );
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(
            row.status,
            RunStatus::Running,
            "an allowed precheck must not record skipped_precheck"
        );
        assert_no_session(&state).await;
    }

    /// `prepare_run` mints the run id and persists exactly one `running` row;
    /// the precheck appends its terminal row under the *same* id (the run log
    /// keeps the latest line per id), so history reads running → skipped.
    #[tokio::test]
    async fn prepare_run_persists_running_and_precheck_reuses_the_run_id() {
        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let automation = sample_automation("identity");
        let scheduled_for = Utc::now();
        let invocation = prepare_run(
            state.clone(),
            automation.clone(),
            scheduled_for,
            BTreeSet::from([RunFlag::Manual]),
        )
        .await
        .unwrap();
        assert_eq!(invocation.run_id, invocation.record.run_id);
        assert_eq!(invocation.record.status, RunStatus::Running);
        assert_eq!(invocation.record.automation_id, automation.id);
        assert_eq!(invocation.record.scheduled_for, scheduled_for);
        assert_eq!(invocation.record.flags, vec![RunFlag::Manual]);

        let precheck = Precheck {
            cmd: failing_test_command(),
            timeout_secs: 60,
        };
        let err = execute_precheck(&state, &invocation, &precheck, dir.path())
            .await
            .unwrap_err();
        let row = latest(&state, &invocation.run_id).await;
        assert_eq!(row.status, RunStatus::SkippedPrecheck);
        assert_eq!(row.run_id, invocation.run_id);
        assert_eq!(row.flags, vec![RunFlag::Manual]);
        assert!(row.finished_at.is_some());
        assert_eq!(row.note.as_deref(), Some(err.reason.as_str()));
    }

    #[tokio::test]
    async fn target_workspace_uses_canonical_directory_and_fresh_creates_each_time() {
        let (state, _temp) = automation_test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let mut automation = sample_automation("workspace");
        automation.target = Target::Workspace {
            path: format!("{}/./", dir.path().display()),
        };
        let scheduled_for = Utc::now();
        let first = execute_prepared(
            state.clone(),
            automation.clone(),
            scheduled_for,
            BTreeSet::new(),
            true,
        )
        .await
        .unwrap();
        let second = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        assert_ne!(first.session_id, second.session_id);
        assert_eq!(first.worktree_path, None);
        let (_, session) = state
            .resolve_session(first.session_id.as_deref().unwrap())
            .await
            .unwrap();
        assert_eq!(
            session.project_path.as_deref(),
            Some(dir.path().canonicalize().unwrap().as_path())
        );
        assert_eq!(session.metadata["origin"], "automation");
        assert_eq!(session.metadata["automation_name"], "workspace");
        assert_eq!(session.metadata["triggered_at"], scheduled_for.to_rfc3339());
    }

    #[tokio::test]
    async fn session_target_precheck_runs_in_the_session_project_root() {
        let (state, _temp) = automation_test_state().await;
        // Register a second project and put a session in it, so the session
        // root differs from the daemon main root.
        let project_dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(project_dir.path()).unwrap();
        state.projects.add(&canonical.to_string_lossy()).unwrap();
        let session = create_session_internal(
            &state,
            Some("in-project"),
            Some(&canonical.to_string_lossy()),
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(session.project_path.as_deref(), Some(canonical.as_path()));

        let marker = "session-precheck.txt";
        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.target = Target::Session {
            id: session.id.clone(),
        };
        automation.precheck = Some(Precheck {
            cmd: touch_command(marker),
            timeout_secs: 60,
        });
        let record = execute_prepared(
            state.clone(),
            automation,
            Utc::now(),
            BTreeSet::new(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(record.status, RunStatus::Running);
        assert!(
            canonical.join(marker).exists(),
            "the precheck must run in the session's project root, not the daemon main root"
        );
    }

    #[tokio::test]
    async fn target_explicit_session_reuse_busy_queues_under_same_run_id() {
        let (state, _temp) = automation_test_state().await;
        let existing = create_session_internal(
            &state,
            Some("reuse"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        automation.permission_mode = PermissionModeSetting::Propose;
        let active = crate::daemon::run_loop::SessionRun {
            run_id: "previous".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            started_at: std::time::Instant::now(),
        };
        state.session_runs.claim(&existing.id, active).unwrap();
        let record = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        assert_eq!(record.session_id.as_deref(), Some(existing.id.as_str()));
        let queued = state.queued_messages_snapshot(&existing.id).await;
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].run_id, record.run_id);
        assert_eq!(queued[0].message, "say hi");
        let (_, session) = state.resolve_session(&existing.id).await.unwrap();
        assert_eq!(
            session.permission_override.unwrap().root_mode,
            crate::config::RootPermissionMode::Propose
        );
        assert_eq!(state.session_manager.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn target_reuse_prefers_last_session_but_explicit_session_wins() {
        let (state, _temp) = automation_test_state().await;
        let previous = create_session_internal(
            &state,
            Some("previous"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let explicit = create_session_internal(
            &state,
            Some("explicit"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.last_session_id = Some(previous.id.clone());
        let first = execute_prepared(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(first.session_id, Some(previous.id));

        automation.target = Target::Session {
            id: explicit.id.clone(),
        };
        let second = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        assert_eq!(second.session_id, Some(explicit.id));
    }

    #[tokio::test]
    async fn target_fresh_ignores_last_session_and_missing_reuse_session_is_replaced() {
        let (state, _temp) = automation_test_state().await;
        let existing = create_session_internal(
            &state,
            Some("existing"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Fresh);
        automation.last_session_id = Some(existing.id.clone());
        let fresh = execute_prepared(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
            true,
        )
        .await
        .unwrap();
        assert_ne!(fresh.session_id, Some(existing.id));
        let stored = state
            .automation_store
            .get(&automation.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.last_session_id, fresh.session_id);

        automation.session_policy = SessionPolicy::Reuse;
        automation.last_session_id = Some("deleted-session".to_string());
        let replacement = execute_prepared(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
            true,
        )
        .await
        .unwrap();
        assert_ne!(replacement.session_id.as_deref(), Some("deleted-session"));
        let stored = state
            .automation_store
            .get(&automation.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.last_session_id, replacement.session_id);
    }

    #[tokio::test]
    async fn target_reuse_busy_session_preserves_fifo_and_preallocated_run_ids() {
        let (state, _temp) = automation_test_state().await;
        let existing =
            create_session_internal(&state, Some("fifo"), None, std::collections::HashMap::new())
                .await
                .unwrap();
        let active = crate::daemon::run_loop::SessionRun {
            run_id: "previous".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            started_at: std::time::Instant::now(),
        };
        state.session_runs.claim(&existing.id, active).unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        let first = execute_prepared(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
            true,
        )
        .await
        .unwrap();
        let second = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        let queued = state.queued_messages_snapshot(&existing.id).await;
        assert_eq!(queued.len(), 2);
        assert_eq!(queued[0].run_id, first.run_id);
        assert_eq!(queued[1].run_id, second.run_id);
        assert_ne!(first.run_id, second.run_id);
        assert_eq!(queued[0].message, "say hi");
        assert_eq!(queued[1].message, "say hi");
    }

    async fn accepted_run_survives_audit_failure(
        inject_failure: impl FnOnce(&DaemonState),
        expected_injected_errors: &[&str],
    ) {
        let (state, _temp) = automation_test_state().await;
        let existing = create_session_internal(
            &state,
            Some("accepted"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let active = crate::daemon::run_loop::SessionRun {
            run_id: "previous".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            started_at: std::time::Instant::now(),
        };
        state.session_runs.claim(&existing.id, active).unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let run_id = invocation.run_id.clone();
        inject_failure(&state);

        // This is the real runner -> post_run_with_run_id -> FIFO acceptance
        // path. The queued run cannot execute until the preceding claim ends.
        let submitted = execute_run(state.clone(), invocation, true, "say hi".to_string()).await;
        let queued = state.queued_messages_snapshot(&existing.id).await;
        assert_eq!(queued.len(), 1, "post_run must have accepted the prompt");
        assert_eq!(queued[0].run_id, run_id);

        publish_queued_terminal(&state, &existing.id, &run_id);
        let terminal = wait_for_terminal(&state, &run_id).await;
        assert_eq!(
            terminal.status,
            RunStatus::Succeeded,
            "an accepted run must converge to its real terminal state even after audit errors"
        );
        assert_eq!(terminal.run_id, run_id);
        assert_eq!(terminal.session_id.as_deref(), Some(existing.id.as_str()));

        let error = submitted
            .expect_err("audit errors must remain actionable after the run is accepted")
            .to_string();
        assert!(error.contains("accepted"), "{error}");
        for expected in expected_injected_errors {
            assert!(error.contains(expected), "{error}");
        }
        assert!(error.contains(&run_id), "{error}");
        let contents =
            std::fs::read_to_string(_temp.path().join("automations/runs.jsonl")).unwrap();
        assert!(
            !contents
                .lines()
                .filter(|line| line.contains(&run_id))
                .any(|line| line.contains("\"status\":\"failed\"")),
            "an audit failure must not masquerade as prompt submission failure"
        );
    }

    #[tokio::test]
    async fn accepted_run_watches_synthetic_terminal_when_set_last_run_fails() {
        accepted_run_survives_audit_failure(
            |state| state.automation_store.fail_next_set_last_run(),
            &["injected set_last_run failure"],
        )
        .await;
    }

    #[tokio::test]
    async fn accepted_run_watches_synthetic_terminal_when_running_append_fails() {
        accepted_run_survives_audit_failure(
            |state| state.automation_runs.fail_next_session_running_append(),
            &["injected accepted running append failure"],
        )
        .await;
    }

    #[tokio::test]
    async fn accepted_run_watches_synthetic_terminal_and_aggregates_audit_failures() {
        accepted_run_survives_audit_failure(
            |state| {
                state.automation_store.fail_next_set_last_run();
                state.automation_runs.fail_next_session_running_append();
            },
            &[
                "injected set_last_run failure",
                "injected accepted running append failure",
            ],
        )
        .await;
    }

    async fn accepted_fifo_reaches_real_terminal_despite_audit_failure(
        inject_failure: impl FnOnce(&DaemonState),
    ) {
        let (state, _temp, first_started, release_first, block_first) =
            successful_automation_test_state().await;
        block_first.store(true, std::sync::atomic::Ordering::SeqCst);
        let existing = create_session_internal(
            &state,
            Some("real-fifo"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let previous = post_run_with_run_id(
            state.clone(),
            existing.id.clone(),
            RunRequest {
                message: "hold the run slot".to_string(),
                plan_mode: false,
                queue: false,
            },
            Some("previous-real-run".to_string()),
        )
        .await;
        assert!(previous.is_ok());
        tokio::time::timeout(Duration::from_secs(5), first_started.notified())
            .await
            .expect("previous run reaches the local upstream");

        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let run_id = invocation.run_id.clone();
        inject_failure(&state);
        let submitted = execute_run(state.clone(), invocation, true, "say hi".to_string()).await;
        assert!(submitted
            .expect_err("accepted run still reports its audit error")
            .to_string()
            .contains("accepted"));
        assert_eq!(state.queued_messages_snapshot(&existing.id).await.len(), 1);

        // No synthetic event: production RunFinished -> continuation
        // scheduler -> queued turn drains the FIFO and publishes the terminal.
        release_first.notify_one();
        let terminal = wait_for_terminal(&state, &run_id).await;
        assert_eq!(terminal.status, RunStatus::Succeeded);
        assert_eq!(terminal.run_id, run_id);
        assert!(state
            .queued_messages_snapshot(&existing.id)
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn accepted_fifo_real_terminal_survives_set_last_run_failure() {
        accepted_fifo_reaches_real_terminal_despite_audit_failure(|state| {
            state.automation_store.fail_next_set_last_run();
        })
        .await;
    }

    #[tokio::test]
    async fn accepted_fifo_real_terminal_survives_running_append_failure() {
        accepted_fifo_reaches_real_terminal_despite_audit_failure(|state| {
            state.automation_runs.fail_next_session_running_append();
        })
        .await;
    }

    /// Deleting a definition while its run is still finishing must never
    /// resurrect it: the real FIFO terminal still lands in history, and
    /// `set_last_run` against the removed definition only logs an error.
    #[tokio::test]
    async fn accepted_fifo_real_terminal_after_delete_keeps_definition_deleted() {
        let (state, _temp, first_started, release_first, block_first) =
            successful_automation_test_state().await;
        block_first.store(true, std::sync::atomic::Ordering::SeqCst);
        let existing = create_session_internal(
            &state,
            Some("delete-fifo"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        assert!(post_run_with_run_id(
            state.clone(),
            existing.id.clone(),
            RunRequest {
                message: "hold the run slot".to_string(),
                plan_mode: false,
                queue: false,
            },
            Some("previous-real-run".to_string()),
        )
        .await
        .is_ok());
        tokio::time::timeout(Duration::from_secs(5), first_started.notified())
            .await
            .expect("previous run reaches the local upstream");

        let mut automation = sample_repo_automation(false, SessionPolicy::Fresh);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let invocation = prepare_run(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
        )
        .await
        .unwrap();
        let run_id = invocation.run_id.clone();
        execute_run(state.clone(), invocation, true, "say hi".to_string())
            .await
            .expect("automation run is accepted into the FIFO");
        assert_eq!(state.queued_messages_snapshot(&existing.id).await.len(), 1);
        state
            .automation_service()
            .delete(&automation.id)
            .await
            .expect("definition is deleted while its run is still queued");
        assert!(state
            .automation_store
            .get(&automation.id)
            .await
            .unwrap()
            .is_none());

        // No synthetic event: the real continuation drains the FIFO and the
        // watcher publishes the terminal row for the deleted definition.
        release_first.notify_one();
        let terminal = wait_for_terminal(&state, &run_id).await;
        assert_eq!(terminal.status, RunStatus::Succeeded);
        assert_eq!(terminal.automation_id, automation.id);
        assert!(
            state
                .automation_store
                .get(&automation.id)
                .await
                .unwrap()
                .is_none(),
            "set_last_run must not resurrect a deleted definition"
        );
        assert!(
            !state
                .automation_store
                .list()
                .await
                .unwrap()
                .iter()
                .any(|candidate| candidate.id == automation.id),
            "the definition file must stay free of the deleted entry"
        );
    }

    #[tokio::test]
    async fn accepted_run_terminal_during_metadata_audit_is_not_lost() {
        let (state, _temp, _first_started, _release_first, _block_first) =
            successful_automation_test_state().await;
        let existing = create_session_internal(
            &state,
            Some("audit-race"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Fresh);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let run_id = invocation.run_id.clone();
        let release_audit = state.automation_store.block_next_set_last_run();
        let executing = tokio::spawn(execute_run(
            state.clone(),
            invocation,
            true,
            "say hi".to_string(),
        ));
        let session_id = existing.id;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let terminal_arrived = state
                    .session_buffer(&session_id)
                    .read()
                    .unwrap()
                    .events_after(0)
                    .any(|event| {
                        event.run_id == run_id
                            && event.kind == crate::daemon::run_loop::SessionEventKind::TurnDone
                    });
                if terminal_arrived {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("real terminal arrives while metadata audit is blocked");
        assert_eq!(latest(&state, &run_id).await.status, RunStatus::Running);

        // No sleeps or injected terminal: the local upstream normally finishes
        // while set_last_run is held. Releasing the audit must reveal the same
        // real terminal regardless of which task wins the final scheduling.
        release_audit.send(()).unwrap();
        let submitted = executing.await.unwrap();
        submitted.expect("metadata persistence succeeds after the blocked audit");
        let terminal = wait_for_terminal(&state, &run_id).await;
        assert_eq!(terminal.status, RunStatus::Succeeded);
        assert_eq!(terminal.run_id, run_id);
        let contents =
            std::fs::read_to_string(_temp.path().join("automations/runs.jsonl")).unwrap();
        assert_eq!(
            contents
                .lines()
                .filter(|line| line.contains(&run_id) && line.contains("succeeded"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn accepted_run_terminal_append_failure_does_not_fake_terminal_success() {
        let (state, _temp) = automation_test_state().await;
        let existing = create_session_internal(
            &state,
            Some("terminal-io"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let active = crate::daemon::run_loop::SessionRun {
            run_id: "previous".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            started_at: std::time::Instant::now(),
        };
        state.session_runs.claim(&existing.id, active).unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        state.automation_store.insert(automation).await.unwrap();
        let invocation = prepare_run(
            state.clone(),
            state.automation_store.list().await.unwrap().remove(0),
            Utc::now(),
            BTreeSet::new(),
        )
        .await
        .unwrap();
        let run_id = invocation.run_id.clone();
        state.automation_runs.fail_next_session_terminal_append();
        execute_run(state.clone(), invocation, true, "say hi".to_string())
            .await
            .expect("acceptance and audit persistence both succeed before terminal I/O fails");
        publish_queued_terminal(&state, &existing.id, &run_id);

        tokio::time::timeout(Duration::from_secs(5), async {
            while !state.automation_runs.terminal_append_failure_was_observed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("watcher must consume the injected terminal append failure");
        assert_eq!(latest(&state, &run_id).await.status, RunStatus::Running);
        let contents =
            std::fs::read_to_string(_temp.path().join("automations/runs.jsonl")).unwrap();
        assert!(
            !contents
                .lines()
                .filter(|line| line.contains(&run_id))
                .any(|line| line.contains("\"status\":\"succeeded\"")),
            "a failed terminal append must never leave a fabricated succeeded row"
        );
    }

    #[derive(Clone, Default)]
    struct TerminalLogCapture(Arc<std::sync::Mutex<Vec<String>>>);

    impl std::io::Write for TerminalLogCapture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(bytes).into_owned());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn terminal_append_failure_logs_complete_recovery_context() {
        let (state, _temp) = automation_test_state().await;
        let session_id = "terminal-log".to_string();
        let run_id = "terminal-log-run".to_string();
        let buffer = state.session_buffer(&session_id);
        let subscription = crate::daemon::run_loop::subscribe_session_events(
            None,
            &buffer,
            &state.session_event_hub,
        );
        let record = RunRecord {
            run_id: run_id.clone(),
            automation_id: "terminal-log-automation".to_string(),
            scheduled_for: Utc::now(),
            started_at: Utc::now(),
            finished_at: None,
            status: RunStatus::Running,
            session_id: Some(session_id.clone()),
            worktree_path: None,
            flags: Vec::new(),
            note: None,
        };
        state.automation_runs.fail_next_session_terminal_append();
        let capture = TerminalLogCapture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .without_time()
            .with_writer({
                let capture = capture.clone();
                move || capture.clone()
            })
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        spawn_run_watcher(
            state.clone(),
            sample_automation("terminal-log-automation"),
            record,
            subscription,
        );
        publish_queued_terminal(&state, &session_id, &run_id);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !state.automation_runs.terminal_append_failure_was_observed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::task::yield_now().await;
        let logs = capture.0.lock().unwrap().join("");
        assert!(logs.contains("injected terminal append failure"), "{logs}");
        assert!(logs.contains(&run_id), "{logs}");
        assert!(logs.contains("terminal-log-automation"), "{logs}");
        assert!(logs.contains(&session_id), "{logs}");
        assert!(logs.contains("Succeeded"), "{logs}");
        assert!(logs.contains("finished_at"), "{logs}");
    }

    #[tokio::test]
    async fn target_missing_directory_and_explicit_session_are_failed_runs() {
        let (state, _temp) = automation_test_state().await;
        let mut automation = sample_automation("missing-directory");
        automation.target = Target::Workspace {
            path: _temp.path().join("does-not-exist").display().to_string(),
        };
        let error = execute_prepared(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
            true,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("workspace"));
        let record = state
            .automation_runs
            .recent(&automation.id, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(record.status, RunStatus::Failed);
        assert!(record.finished_at.is_some());
        assert_eq!(record.session_id, None);

        automation.target = Target::Session {
            id: "missing-session".to_string(),
        };
        let error = execute_prepared(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
            true,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("no such session"));
        let record = state
            .automation_runs
            .recent(&automation.id, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(record.status, RunStatus::Failed);
        assert_eq!(record.session_id, None);
    }

    #[tokio::test]
    async fn target_workspace_file_is_rejected_and_recorded_failed() {
        let (state, _temp) = automation_test_state().await;
        let file = _temp.path().join("not-a-directory.txt");
        std::fs::write(&file, "file, not directory").unwrap();
        let mut automation = sample_automation("workspace-file");
        automation.target = Target::Workspace {
            path: file.display().to_string(),
        };
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let run_id = invocation.run_id.clone();
        let error = execute_run(
            state.clone(),
            invocation,
            true,
            "prompt must not run".to_string(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("directory"));
        let failed = latest(&state, &run_id).await;
        assert_eq!(failed.status, RunStatus::Failed);
        assert!(failed.finished_at.is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn target_outside_worktree_return_is_rejected_by_bind_before_prompt() {
        let (state, _temp) = automation_test_state().await;
        init_git_repo(_temp.path());
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), _temp.path().join(".wgenty-worktrees")).unwrap();
        let automation = sample_repo_automation(true, SessionPolicy::Fresh);
        state
            .automation_store
            .insert(automation.clone())
            .await
            .unwrap();
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let error = execute_run(state.clone(), invocation, true, "must not run".to_string())
            .await
            .expect_err("bind must reject the real outside worktree return")
            .to_string();
        assert!(error.contains("escapes the project"), "{error}");
        let sessions = state.session_manager.list().await.unwrap();
        assert_eq!(sessions.len(), 1);
        let session_id = sessions[0].id.clone();
        let (_, session) = state.resolve_session(&session_id).await.unwrap();
        assert!(session.messages.is_empty());
        assert!(session.permission_override.is_none());
        assert!(worktree_of(&session).is_none());
        assert!(state.queued_messages_snapshot(&session_id).await.is_empty());
        assert!(state.session_runs.active_run_id(&session_id).is_none());
    }

    #[tokio::test]
    async fn target_noncanonical_outside_worktree_is_rejected_by_shared_bind() {
        let (state, _temp) = automation_test_state().await;
        let outside = tempfile::tempdir().unwrap();
        let nested = outside.path().join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let noncanonical = nested.join("..");
        let session = create_session_internal(
            &state,
            Some("noncanonical-bind"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let error = bind_worktree_internal(
            &state,
            &session.id,
            &noncanonical.to_string_lossy(),
            "automation/test/run",
        )
        .await
        .expect_err("bind must revalidate even a noncanonical upstream return")
        .1;
        assert!(error.contains("escapes the project"), "{error}");
        let (_, persisted) = state.resolve_session(&session.id).await.unwrap();
        assert!(persisted.messages.is_empty());
        assert!(worktree_of(&persisted).is_none());
        assert!(state.queued_messages_snapshot(&session.id).await.is_empty());
        assert!(state.session_runs.active_run_id(&session.id).is_none());
    }

    #[tokio::test]
    async fn target_failed_precheck_never_creates_a_worktree_or_session() {
        let (state, _temp) = automation_test_state().await;
        init_git_repo(_temp.path());
        let mut automation = sample_repo_automation(true, SessionPolicy::Fresh);
        automation.precheck = Some(Precheck {
            cmd: failing_test_command(),
            timeout_secs: 60,
        });
        let automation_id = automation.id.clone();
        let error = execute_prepared(
            state.clone(),
            automation,
            Utc::now(),
            BTreeSet::new(),
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("non_zero_exit"));
        let worktrees = crate::daemon::worktrees::list_worktrees(
            axum::extract::State(state.clone()),
            axum::extract::Query(crate::daemon::worktrees::WorktreeProjectQuery { project: None }),
        )
        .await
        .unwrap();
        assert_eq!(worktrees.0.len(), 1, "only the main worktree may exist");
        assert_no_session(&state).await;
        let record = state
            .automation_runs
            .recent(&automation_id, 1)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(record.status, RunStatus::SkippedPrecheck);
    }

    #[tokio::test]
    async fn target_precheck_bypass_skips_command_but_not_permission_or_prompt() {
        let (state, _temp) = automation_test_state().await;
        let automation = sample_automation("bypass");
        let mut automation = automation;
        automation.target = Target::Workspace {
            path: _temp.path().display().to_string(),
        };
        automation.precheck = Some(Precheck {
            cmd: failing_test_command(),
            timeout_secs: 60,
        });
        let record = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        assert_eq!(record.status, RunStatus::Running);
        let (_, session) = state
            .resolve_session(record.session_id.as_deref().unwrap())
            .await
            .unwrap();
        assert_eq!(
            session.permission_override.unwrap().root_mode,
            crate::config::RootPermissionMode::Propose
        );
    }

    #[tokio::test]
    async fn target_propose_mode_really_requires_file_write_permission() {
        use axum::{extract::State, Json};
        let (state, _temp) = automation_test_state().await;
        let automation = sample_repo_automation(false, SessionPolicy::Fresh);
        let record = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        let session_id = record.session_id.unwrap();
        let target = _temp.path().join("propose-must-not-write.txt");
        let Json(response) = crate::daemon::handlers::execute_tool(
            State(state),
            Json(crate::daemon::models::ExecuteToolRequest {
                tool_name: "file_write".into(),
                arguments: serde_json::json!({"path": target, "content": "blocked"}),
                session_id: Some(session_id),
                turn_id: None,
            }),
        )
        .await
        .unwrap();
        assert!(response.permission_required.is_some());
        assert!(!response.success);
        assert!(!target.exists());
    }

    #[tokio::test]
    async fn target_post_run_failure_appends_failed_with_finished_at() {
        let (state, _temp) = automation_test_state().await;
        let automation = sample_repo_automation(false, SessionPolicy::Fresh);
        let automation_id = automation.id.clone();
        let invocation = prepare_run(state.clone(), automation, Utc::now(), BTreeSet::new())
            .await
            .unwrap();
        let run_id = invocation.run_id.clone();
        let error = execute_run(state.clone(), invocation, true, String::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("message must not be empty"));
        let record = latest(&state, &run_id).await;
        assert_eq!(record.status, RunStatus::Failed);
        assert!(record.finished_at.is_some());
        assert!(record.session_id.is_some());
        assert!(record.note.unwrap().contains("message must not be empty"));
        let rows = state
            .automation_runs
            .recent(&automation_id, 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn target_replayed_terminal_before_spawn_is_not_lost_or_duplicated() {
        let (state, _temp) = automation_test_state().await;
        let automation = sample_repo_automation(false, SessionPolicy::Fresh);
        let invocation = prepare_run(
            state.clone(),
            automation.clone(),
            Utc::now(),
            BTreeSet::new(),
        )
        .await
        .unwrap();
        let run_id = invocation.run_id.clone();
        let existing = create_session_internal(
            &state,
            Some("replay-race"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let mut invocation = invocation;
        invocation.automation.target = Target::Session {
            id: existing.id.clone(),
        };
        let buffer = state.session_buffer(&existing.id);
        let subscription = crate::daemon::run_loop::subscribe_session_events(
            Some(0),
            &buffer,
            &state.session_event_hub,
        );
        let event = crate::daemon::run_loop::SessionEvent {
            seq: 1,
            session_id: existing.id.clone(),
            run_id: run_id.clone(),
            kind: crate::daemon::run_loop::SessionEventKind::TurnDone,
            data: serde_json::json!({"finish_reason": "stop"}),
        };
        buffer.write().unwrap().push(event.clone());
        state.session_event_hub.send(event).unwrap();
        let mut record = invocation.record.clone();
        record.session_id = Some(existing.id.clone());
        spawn_run_watcher(state.clone(), automation, record, subscription);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let terminal = latest(&state, &run_id).await;
        assert_eq!(terminal.status, RunStatus::Succeeded);
        let contents =
            std::fs::read_to_string(_temp.path().join("automations/runs.jsonl")).unwrap();
        let succeeded = contents
            .lines()
            .filter(|line| line.contains(&run_id) && line.contains("succeeded"))
            .count();
        assert_eq!(succeeded, 1, "replay/live seam must not double-finalize");
    }

    #[tokio::test]
    async fn target_old_run_replay_and_live_terminals_cannot_finalize_new_run() {
        let (state, _temp) = automation_test_state().await;
        let existing = create_session_internal(
            &state,
            Some("old-run-isolation"),
            None,
            std::collections::HashMap::new(),
        )
        .await
        .unwrap();
        let active = crate::daemon::run_loop::SessionRun {
            run_id: "previous".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            started_at: std::time::Instant::now(),
        };
        state.session_runs.claim(&existing.id, active).unwrap();
        let mut automation = sample_repo_automation(false, SessionPolicy::Reuse);
        automation.target = Target::Session {
            id: existing.id.clone(),
        };
        let old_run_id = "old-run-terminal".to_string();
        // The old terminal predates the new run's subscription and is present
        // in its actual replay plan (subscribe_session_events(Some(0), ...)).
        publish_queued_terminal(&state, &existing.id, &old_run_id);
        let replay = crate::daemon::run_loop::subscribe_session_events(
            Some(0),
            &state.session_buffer(&existing.id),
            &state.session_event_hub,
        );
        assert!(matches!(
            replay.catch_up,
            crate::daemon::run_loop::CatchUp::Replay(ref events)
                if events.iter().any(|event| {
                    event.run_id == old_run_id
                        && event.kind == crate::daemon::run_loop::SessionEventKind::TurnDone
                })
        ));
        drop(replay);
        let record = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        let new_run_id = record.run_id.clone();
        assert_ne!(new_run_id, old_run_id);

        publish_queued_event(
            &state,
            &existing.id,
            &old_run_id,
            crate::daemon::run_loop::SessionEventKind::TurnError,
            serde_json::json!({"message": "old failure"}),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            latest(&state, &new_run_id).await.status,
            RunStatus::Running,
            "neither replayed nor live old-run terminal may finalize the new run"
        );

        publish_queued_terminal(&state, &existing.id, &new_run_id);
        let terminal = wait_for_terminal(&state, &new_run_id).await;
        assert_eq!(terminal.status, RunStatus::Succeeded);
        assert_eq!(terminal.run_id, new_run_id);
        assert_eq!(terminal.note, None);
    }

    #[tokio::test]
    async fn target_immediate_terminal_event_is_recorded_under_the_same_run_id() {
        let (state, _temp) = automation_test_state().await;
        let automation = sample_repo_automation(false, SessionPolicy::Fresh);
        let record = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        let run_id = record.run_id.clone();
        let done = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let record = latest(&state, &run_id).await;
                if record.status != RunStatus::Running {
                    break record;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the pre-subscribed watcher must observe even an immediate failure");
        assert_eq!(done.status, RunStatus::Failed);
        assert_eq!(done.run_id, run_id);
        assert!(done.finished_at.is_some());
    }

    #[tokio::test]
    async fn repo_worktree_branch_and_binding_share_daemon_run_id() {
        let (state, _temp) = automation_test_state().await;
        init_git_repo(_temp.path());
        let automation = sample_repo_automation(true, SessionPolicy::Fresh);
        let before = Utc::now();
        let record = execute_prepared(state.clone(), automation, before, BTreeSet::new(), true)
            .await
            .unwrap();
        let run_id = record.run_id.clone();
        assert_eq!(record.status, RunStatus::Running);
        let branch = format!("automation/{}/{}", record.automation_id, run_id);
        let (mgr, session) = state
            .resolve_session(record.session_id.as_deref().unwrap())
            .await
            .unwrap();
        assert_eq!(session.metadata["origin"], "automation");
        let wt = worktree_of(&session).unwrap();
        assert_eq!(wt.branch, branch);
        assert!(PathBuf::from(&wt.path).exists());
        assert_eq!(record.worktree_path, Some(wt.path.clone()));
        drop(mgr);
    }

    #[tokio::test]
    async fn repo_worktree_failure_falls_back_to_main_project_without_blocking_prompt() {
        let (state, _temp) = automation_test_state().await;
        let automation = sample_repo_automation(true, SessionPolicy::Fresh);
        let record = execute_prepared(state.clone(), automation, Utc::now(), BTreeSet::new(), true)
            .await
            .unwrap();
        let sessions = state.session_manager.list().await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(record.worktree_path, None);
        assert!(record.flags.contains(&RunFlag::WorktreeFallback));
        let session_id = record.session_id.as_deref().unwrap();
        let session = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let Some((_, session)) = state.resolve_session(session_id).await else {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                };
                if !session.messages.is_empty() {
                    break session;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the fallback run must submit its prompt");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].content, "say hi");
        assert!(worktree_of(&session).is_none());
    }

    /// The precheck context is always `EffectiveMode::Normal` with the target
    /// directory as workdir — a yolo automation never loosens it.
    ///
    /// Observed through a registry-level spy tool rather than a production
    /// test seam: the executor, hooks and guardian paths all still run for
    /// real, and only the tool is replaced via `ToolRegistry::register`.
    #[tokio::test]
    async fn precheck_context_is_normal_mode_and_target_workdir() {
        OBSERVED_CONTEXT.with(|slot| slot.borrow_mut().clear());
        let (state, _temp) = automation_test_state().await;
        state.tool_registry.register(Box::new(ContextSpyTool));
        let dir = tempfile::tempdir().unwrap();
        let mut automation = sample_automation("yolo");
        automation.permission_mode = crate::daemon::automations::model::PermissionModeSetting::Yolo;
        let invocation = prepared(state.clone(), automation).await;
        let precheck = Precheck {
            cmd: touch_command("mode.txt"),
            timeout_secs: 60,
        };
        execute_precheck(&state, &invocation, &precheck, dir.path())
            .await
            .expect("precheck succeeds");
        let seen = OBSERVED_CONTEXT.with(|slot| slot.borrow().clone());
        assert_eq!(seen.len(), 1, "exactly one precheck tool call");
        assert_eq!(seen[0].0.as_deref(), Some(dir.path()));
        assert_eq!(seen[0].1, crate::sandbox::EffectiveMode::Normal);
        assert!(
            !dir.path().join("mode.txt").exists(),
            "the spy replaces the shell tool, so no command runs here"
        );
    }
}
