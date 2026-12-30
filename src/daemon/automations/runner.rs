//! Automation runner — precheck execution and run identity.
//!
//! This module owns the trusted precheck boundary: a precheck runs through the
//! daemon's own `ToolExecutor::execute_with_hooks_raw` with a trusted
//! `ToolContext`, so guardian, hooks and sandbox policy apply exactly as they
//! do for any agent-issued shell call. Every precheck failure records a
//! `skipped_precheck` run row and never creates a session or submits the
//! prompt.
//!
//! `execute_run` (target resolution, worktree fallback, session creation,
//! prompt submission) is wired by a later task and consumes the same
//! [`RunInvocation`] produced here.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::daemon::automations::model::Automation;
use crate::daemon::automations::model::{Precheck, RunFlag, RunRecord, RunStatus};
use crate::daemon::state::DaemonState;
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
    })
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
    state.automation_runs.append(&record).await?;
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
    use crate::daemon::automations::model::{Target, When};
    use crate::daemon::automations::store::{AutomationStore, RunLog};
    use crate::runtime::guardian::{Guardian, GuardianConfig};
    use crate::runtime::hooks::{HookAction, HookDefinition, HookEvent, HookManager};
    use crate::state::AppState;
    use crate::tools::executor::ToolExecutor;
    use crate::tools::{Tool, ToolError, ToolOutput};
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
