//! Durable minute-based scheduling for cron automations.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Timelike, Utc};
use tokio::sync::Notify;

use super::model::{Automation, CronSpec, RunFlag, RunRecord, When};
use super::runner::{execute_run, prepare_run, RunInvocation};
use super::store::DueKey;
use crate::daemon::state::DaemonState;

type ExecutionFn =
    dyn Fn(Arc<DaemonState>, RunInvocation, bool, String) -> ExecutionFuture + Send + Sync;
type ClockFn = dyn Fn() -> DateTime<Utc> + Send + Sync;
type SleepFn = dyn Fn(StdDuration) -> SleepFuture + Send + Sync;

type ExecutionFuture = Pin<Box<dyn Future<Output = anyhow::Result<RunRecord>> + Send + 'static>>;
type SleepFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

#[derive(Debug, Clone, Copy)]
pub enum TickTrigger {
    Startup,
    MinuteBoundary,
    WakeDetected,
}

impl TickTrigger {
    fn label(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::MinuteBoundary => "minute_boundary",
            Self::WakeDetected => "wake_detected",
        }
    }
}

/// One scheduler owns one coalescing wake-up channel. Durable run history, not
/// process-local scheduler state, is the deduplication authority.
pub struct Scheduler {
    state: Arc<DaemonState>,
    notify: Arc<Notify>,
    executor: Arc<ExecutionFn>,
    clock: Arc<ClockFn>,
    sleep: Arc<SleepFn>,
}

impl Scheduler {
    pub fn new(state: Arc<DaemonState>) -> Self {
        Self::with_executor(state, |state, invocation, bypass, prompt| {
            Box::pin(execute_run(state, invocation, bypass, prompt))
        })
    }

    fn with_executor(
        state: Arc<DaemonState>,
        executor: impl Fn(Arc<DaemonState>, RunInvocation, bool, String) -> ExecutionFuture
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            state,
            notify: Arc::new(Notify::new()),
            executor: Arc::new(executor),
            clock: Arc::new(Utc::now),
            sleep: Arc::new(|duration| Box::pin(tokio::time::sleep(duration))),
        }
    }

    #[cfg(test)]
    fn with_clock(
        mut self,
        clock: impl Fn() -> DateTime<Utc> + Send + Sync + 'static,
        sleep: impl Fn(StdDuration) -> SleepFuture + Send + Sync + 'static,
    ) -> Self {
        self.clock = Arc::new(clock);
        self.sleep = Arc::new(sleep);
        self
    }

    pub fn request_tick(&self) {
        self.notify.notify_one();
    }

    /// Production ticks address a UTC minute, not the subsecond instant at
    /// which Tokio happened to wake. Direct `tick_at` remains exact for
    /// arbitrary-time catch-up tests and callers.
    async fn tick_now(&self) -> anyhow::Result<usize> {
        let now = (self.clock)()
            .with_nanosecond(0)
            .expect("nanosecond zero is valid");
        self.tick_at(now).await
    }

    /// Scan every enabled cron independently. Only one latest due per
    /// definition is considered, even when the grace window contains many.
    pub async fn tick_at(&self, now: DateTime<Utc>) -> anyhow::Result<usize> {
        let automations = self.state.automation_store.list().await?;
        let dedup = self.state.automation_runs.dedup_set().await?;
        let mut claimed = HashSet::<DueKey>::new();
        let mut started = 0;
        for automation in automations {
            if !automation.enabled {
                continue;
            }
            let When::Cron { expr, tz } = automation.when.clone() else {
                continue;
            };
            match self
                .tick_automation(automation.clone(), &expr, &tz, now, &dedup, &mut claimed)
                .await
            {
                Ok(true) => started += 1,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    error = format!("{error:#}"),
                    automation_id = %automation.id,
                    "automation scheduler skipped one definition"
                ),
            }
        }
        Ok(started)
    }

    async fn tick_automation(
        &self,
        automation: Automation,
        expr: &str,
        tz: &str,
        now: DateTime<Utc>,
        persisted: &HashSet<DueKey>,
        claimed: &mut HashSet<DueKey>,
    ) -> anyhow::Result<bool> {
        let spec = CronSpec::parse(expr, tz)?;
        let grace = Duration::minutes(automation.missed_run_grace_minutes);
        let Some(due) = spec.latest_due(now, grace) else {
            return Ok(false);
        };
        let key = (automation.id.clone(), due);
        if persisted.contains(&key) || !claimed.insert(key) {
            return Ok(false);
        }

        let mut flags = BTreeSet::new();
        if due
            != now
                .with_second(0)
                .and_then(|now| now.with_nanosecond(0))
                .expect("start of minute is valid")
        {
            flags.insert(RunFlag::MissedCatchup);
        }
        let prompt = automation.prompt.clone();
        // This is the durable claim boundary: spawn nothing until the running
        // row has been appended and synced. The runner reuses this invocation.
        let invocation = match prepare_run(self.state.clone(), automation.clone(), due, flags).await
        {
            Ok(invocation) => invocation,
            Err(error) => {
                claimed.remove(&(automation.id.clone(), due));
                return Err(error);
            }
        };
        let state = self.state.clone();
        let executor = self.executor.clone();
        let run_id = invocation.run_id.clone();
        let automation_id = invocation.automation.id.clone();
        tokio::spawn(async move {
            if let Err(error) = executor(state, invocation, false, prompt).await {
                tracing::warn!(
                    error = format!("{error:#}"),
                    %run_id,
                    %automation_id,
                    "scheduled automation execution failed"
                );
            }
        });
        Ok(true)
    }

    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.run_loop().await;
        })
    }

    async fn run_loop(&self) {
        tracing::info!("automation scheduler started");
        let mut trigger = TickTrigger::Startup;
        loop {
            match self.tick_now().await {
                Ok(started) => tracing::debug!(
                    trigger = trigger.label(),
                    started,
                    "automation scheduler tick"
                ),
                Err(error) => tracing::warn!(
                    error = format!("{error:#}"),
                    trigger = trigger.label(),
                    "automation scheduler tick failed"
                ),
            }

            let after = (self.clock)();
            let boundary = next_minute(after);
            // A fresh Notified future is created for every wait. Notify stores
            // one permit, so early requests and request bursts both coalesce.
            tokio::select! {
                _ = (self.sleep)(duration_to_next_minute(after)) => {
                    trigger = if (self.clock)() > boundary + Duration::minutes(1) {
                        TickTrigger::WakeDetected
                    } else {
                        TickTrigger::MinuteBoundary
                    };
                }
                _ = self.notify.notified() => {
                    trigger = TickTrigger::WakeDetected;
                }
                _ = self.state.shutdown_notify.notified() => {
                    tracing::info!("automation scheduler stopped");
                    return;
                }
            }
        }
    }
}

fn next_minute(now: DateTime<Utc>) -> DateTime<Utc> {
    (now + Duration::minutes(1))
        .with_second(0)
        .expect("second zero is valid")
        .with_nanosecond(0)
        .expect("nanosecond zero is valid")
}

fn duration_to_next_minute(now: DateTime<Utc>) -> StdDuration {
    (next_minute(now) - now)
        .to_std()
        .unwrap_or(StdDuration::ZERO)
}

/// Public entry point used by `daemon::run`. Idempotence belongs to the daemon
/// state's one-shot startup guard, so router construction never starts a loop.
pub fn spawn_scheduler(state: Arc<DaemonState>) -> tokio::task::JoinHandle<()> {
    Arc::new(Scheduler::new(state)).spawn()
}

#[cfg(test)]
mod tests {
    #[cfg(test)]
    use super::ExecutionFuture;
    use super::{Scheduler, SleepFuture};
    use crate::daemon::automations::model::{
        Automation, RunFlag, RunRecord, RunStatus, Target, When,
    };
    use crate::daemon::automations::runner::RunInvocation;
    use crate::daemon::automations::store::{AutomationStore, RunLog};
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use chrono::{DateTime, Duration, TimeZone, Utc};
    use futures::FutureExt;
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<RunInvocation>>>;
    type TestExecutor =
        dyn Fn(Arc<DaemonState>, RunInvocation, bool, String) -> ExecutionFuture + Send + Sync;
    type RecordingExecutor = (Arc<TestExecutor>, Calls, Arc<tokio::sync::Notify>);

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

    fn cron_automation(id: &str, expr: &str, enabled: bool) -> Automation {
        let mut automation = Automation::new(
            id.to_string(),
            When::Cron {
                expr: expr.to_string(),
                tz: "UTC".to_string(),
            },
            format!("prompt for {id}"),
            Target::Workspace {
                path: "/tmp".to_string(),
            },
        );
        automation.id = id.to_string();
        automation.enabled = enabled;
        automation
    }

    fn now_automation(id: &str, enabled: bool) -> Automation {
        let mut automation = cron_automation(id, "* * * * *", enabled);
        automation.when = When::Now;
        automation
    }

    async fn insert_automation(state: &DaemonState, automation: Automation) {
        state
            .automation_store
            .insert(automation)
            .await
            .expect("insert automation");
    }

    fn recording_executor() -> RecordingExecutor {
        let calls = Calls::default();
        let observed = Arc::new(tokio::sync::Notify::new());
        let executor_calls = calls.clone();
        let executor_observed = observed.clone();
        let executor = move |_state: Arc<DaemonState>,
                             invocation: RunInvocation,
                             _bypass: bool,
                             _prompt: String| {
            let calls = executor_calls.clone();
            let observed = executor_observed.clone();
            Box::pin(async move {
                let record = invocation.record.clone();
                calls.lock().unwrap().push(invocation);
                observed.notify_one();
                Ok(record)
            }) as ExecutionFuture
        };
        (Arc::new(executor), calls, observed)
    }

    fn successful_executor(
    ) -> impl Fn(Arc<DaemonState>, RunInvocation, bool, String) -> ExecutionFuture + Send + Sync + 'static
    {
        |_state, invocation, _bypass, _prompt| {
            Box::pin(async move { Ok(invocation.record) }) as ExecutionFuture
        }
    }

    async fn wait_for_calls(calls: &Calls, observed: &tokio::sync::Notify, expected: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if calls.lock().unwrap().len() >= expected {
                    return;
                }
                observed.notified().await;
            }
        })
        .await
        .expect("timed out waiting for injected automation executor");
    }

    fn at(hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 29, hour, minute, second)
            .unwrap()
    }

    #[tokio::test]
    async fn tick_fires_enabled_even_minutes_and_never_now() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("even", "*/2 * * * *", true)).await;
        insert_automation(&state, cron_automation("paused", "* * * * *", false)).await;
        insert_automation(&state, now_automation("once", true)).await;
        let scheduler = Scheduler::with_executor(state.clone(), successful_executor());
        let now = at(10, 2, 0);

        assert_eq!(scheduler.tick_at(now).await.unwrap(), 1);
        assert_eq!(scheduler.tick_at(now).await.unwrap(), 0);
        let records = state.automation_runs.recent("even", 10).await.unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].scheduled_for, now);
        assert_eq!(records[0].status, RunStatus::Running);
        assert!(records[0].session_id.is_none());
        assert!(state
            .automation_runs
            .recent("paused", 10)
            .await
            .unwrap()
            .is_empty());
        assert!(state
            .automation_runs
            .recent("once", 10)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn restart_dedups_by_persisted_due_key() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("restart", "* * * * *", true)).await;
        let now = at(10, 2, 0);
        let first = Scheduler::with_executor(state.clone(), successful_executor());
        assert_eq!(first.tick_at(now).await.unwrap(), 1);
        let before = state
            .automation_runs
            .recent("restart", 10)
            .await
            .unwrap()
            .len();

        let restarted = Scheduler::with_executor(state.clone(), successful_executor());
        assert_eq!(restarted.tick_at(now).await.unwrap(), 0);
        assert_eq!(
            state
                .automation_runs
                .recent("restart", 10)
                .await
                .unwrap()
                .len(),
            before
        );
    }

    #[tokio::test]
    async fn terminal_history_also_dedups_a_due_key() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("terminal", "* * * * *", true)).await;
        let due = at(10, 2, 0);
        state
            .automation_runs
            .append(&RunRecord {
                run_id: "already-finished".to_string(),
                automation_id: "terminal".to_string(),
                scheduled_for: due,
                started_at: due,
                finished_at: Some(due + Duration::seconds(1)),
                status: RunStatus::Succeeded,
                session_id: Some("session-1".to_string()),
                worktree_path: None,
                flags: Vec::new(),
                note: None,
            })
            .await
            .unwrap();

        let scheduler = Scheduler::with_executor(state.clone(), successful_executor());
        assert_eq!(scheduler.tick_at(due).await.unwrap(), 0);
        assert_eq!(
            state
                .automation_runs
                .recent("terminal", 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn grace_catches_only_latest_and_marks_it() {
        let (state, _temp) = automation_test_state().await;
        let mut daily = cron_automation("daily", "0 9 * * *", true);
        daily.missed_run_grace_minutes = 120;
        insert_automation(&state, daily).await;
        let mut minutely = cron_automation("minutely", "* * * * *", true);
        minutely.missed_run_grace_minutes = 5;
        insert_automation(&state, minutely).await;
        let scheduler = Scheduler::with_executor(state.clone(), successful_executor());

        assert_eq!(scheduler.tick_at(at(10, 30, 0)).await.unwrap(), 2);
        let daily_runs = state.automation_runs.recent("daily", 10).await.unwrap();
        assert_eq!(daily_runs.len(), 1);
        assert_eq!(daily_runs[0].scheduled_for, at(9, 0, 0));
        assert!(daily_runs[0].flags.contains(&RunFlag::MissedCatchup));

        let minutely_runs = state.automation_runs.recent("minutely", 10).await.unwrap();
        assert_eq!(minutely_runs.len(), 1, "only the latest due is caught up");
        assert_eq!(minutely_runs[0].scheduled_for, at(10, 30, 0));
        assert!(!minutely_runs[0].flags.contains(&RunFlag::MissedCatchup));
    }

    #[tokio::test]
    async fn multiple_dues_choose_latest_and_mark_an_older_minute() {
        let (state, _temp) = automation_test_state().await;
        let mut automation = cron_automation("multi", "* * * * *", true);
        automation.missed_run_grace_minutes = 5;
        insert_automation(&state, automation).await;
        let scheduler = Scheduler::with_executor(state.clone(), successful_executor());

        assert_eq!(scheduler.tick_at(at(10, 2, 30)).await.unwrap(), 1);
        let runs = state.automation_runs.recent("multi", 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].scheduled_for, at(10, 2, 0));
        assert!(!runs[0].flags.contains(&RunFlag::MissedCatchup));
        assert_eq!(scheduler.tick_at(at(10, 2, 45)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn outside_grace_does_not_catch_up() {
        let (state, _temp) = automation_test_state().await;
        let mut automation = cron_automation("old", "0 9 * * *", true);
        automation.missed_run_grace_minutes = 30;
        insert_automation(&state, automation).await;
        let scheduler = Scheduler::with_executor(state.clone(), successful_executor());

        assert_eq!(scheduler.tick_at(at(10, 30, 0)).await.unwrap(), 0);
        assert!(state
            .automation_runs
            .recent("old", 10)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn zero_grace_only_fires_at_the_real_minute_instant() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("zero", "* * * * *", true)).await;
        let scheduler = Scheduler::with_executor(state.clone(), successful_executor());

        assert_eq!(scheduler.tick_at(at(10, 1, 30)).await.unwrap(), 0);
        assert_eq!(scheduler.tick_at(at(10, 2, 0)).await.unwrap(), 1);
        assert_eq!(scheduler.tick_at(at(10, 2, 1)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn production_tick_truncates_subsecond_jitter_but_not_a_nonfiring_tick() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("jitter", "* * * * *", true)).await;
        let now = Arc::new(Mutex::new(at(10, 2, 0) + Duration::milliseconds(250)));
        let clock_now = now.clone();
        let scheduler = Scheduler::with_executor(state.clone(), successful_executor()).with_clock(
            move || *clock_now.lock().unwrap(),
            |_duration| Box::pin(std::future::pending()) as SleepFuture,
        );

        assert_eq!(scheduler.tick_now().await.unwrap(), 1);
        *now.lock().unwrap() = at(10, 2, 30);
        assert_eq!(scheduler.tick_now().await.unwrap(), 0);
        let runs = state.automation_runs.recent("jitter", 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].scheduled_for, at(10, 2, 0));
    }

    #[tokio::test]
    async fn running_is_persisted_before_execution_with_the_same_run_id() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("ordered", "* * * * *", true)).await;
        let observations = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::new(tokio::sync::Notify::new());
        let executor_observations = observations.clone();
        let executor_observed = observed.clone();
        let scheduler =
            Scheduler::with_executor(state.clone(), move |state, invocation, bypass, prompt| {
                let observations = executor_observations.clone();
                let observed = executor_observed.clone();
                Box::pin(async move {
                    let persisted = state
                        .automation_runs
                        .get(&invocation.run_id)
                        .await
                        .unwrap()
                        .expect("running row must exist before executor starts");
                    observations.lock().unwrap().push((
                        persisted.run_id,
                        persisted.status,
                        invocation.run_id,
                        bypass,
                        prompt,
                    ));
                    observed.notify_one();
                    Ok(invocation.record)
                }) as ExecutionFuture
            });

        assert_eq!(scheduler.tick_at(at(10, 2, 0)).await.unwrap(), 1);
        tokio::time::timeout(std::time::Duration::from_secs(2), observed.notified())
            .await
            .expect("executor observation");
        let observations = observations.lock().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].0, observations[0].2);
        assert_eq!(observations[0].1, RunStatus::Running);
        assert!(!observations[0].3);
        assert_eq!(observations[0].4, "prompt for ordered");
    }

    #[tokio::test]
    async fn runner_failure_does_not_block_other_automations() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("bad", "* * * * *", true)).await;
        insert_automation(&state, cron_automation("good", "* * * * *", true)).await;
        let (executor, calls, observed) = recording_executor();
        let scheduler =
            Scheduler::with_executor(state.clone(), move |state, invocation, bypass, prompt| {
                if invocation.automation.id == "bad" {
                    Box::pin(async move { Err(anyhow::anyhow!("injected runner failure")) })
                        as ExecutionFuture
                } else {
                    executor(state, invocation, bypass, prompt)
                }
            });

        assert_eq!(scheduler.tick_at(at(10, 2, 0)).await.unwrap(), 2);
        wait_for_calls(&calls, &observed, 1).await;
        assert_eq!(calls.lock().unwrap()[0].automation.id, "good");
        assert_eq!(
            state.automation_runs.recent("bad", 10).await.unwrap().len(),
            1
        );
        assert_eq!(
            state
                .automation_runs
                .recent("good", 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn loop_ticks_at_startup_then_uses_the_next_minute_boundary() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("loop", "* * * * *", true)).await;
        let (executor, calls, observed) = recording_executor();
        let now = Arc::new(Mutex::new(at(10, 0, 0)));
        let clock_now = now.clone();
        let sleep_now = now.clone();
        let sleeps = Arc::new(Mutex::new(0_usize));
        let sleep_count = sleeps.clone();
        let scheduler =
            Scheduler::with_executor(state.clone(), move |state, invocation, bypass, prompt| {
                executor(state, invocation, bypass, prompt)
            })
            .with_clock(
                move || *clock_now.lock().unwrap(),
                move |_duration| {
                    let now = sleep_now.clone();
                    let sleeps = sleep_count.clone();
                    Box::pin(async move {
                        let first = {
                            let mut sleeps = sleeps.lock().unwrap();
                            *sleeps += 1;
                            *sleeps == 1
                        };
                        if first {
                            *now.lock().unwrap() = at(10, 1, 0);
                        } else {
                            std::future::pending::<()>().await;
                        }
                    }) as SleepFuture
                },
            );

        let task = Arc::new(scheduler).spawn();
        wait_for_calls(&calls, &observed, 2).await;
        task.abort();
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].record.scheduled_for, at(10, 0, 0));
        assert_eq!(calls[1].record.scheduled_for, at(10, 1, 0));
        assert_eq!(*sleeps.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn request_tick_wakes_loop_and_coalesces_duplicate_due_runs() {
        let (state, _temp) = automation_test_state().await;
        insert_automation(&state, cron_automation("wake", "* * * * *", true)).await;
        let (executor, calls, observed) = recording_executor();
        let now = Arc::new(Mutex::new(at(10, 0, 30)));
        let clock_now = now.clone();
        let sleeping = Arc::new(tokio::sync::Notify::new());
        let sleep_observed = sleeping.clone();
        let scheduler = Arc::new(
            Scheduler::with_executor(state.clone(), move |state, invocation, bypass, prompt| {
                executor(state, invocation, bypass, prompt)
            })
            .with_clock(
                move || *clock_now.lock().unwrap(),
                move |_duration| {
                    let sleeping = sleep_observed.clone();
                    Box::pin(async move {
                        sleeping.notify_one();
                        std::future::pending::<()>().await;
                    }) as SleepFuture
                },
            ),
        );

        let task = scheduler.clone().spawn();
        tokio::time::timeout(std::time::Duration::from_secs(2), sleeping.notified())
            .await
            .expect("scheduler reached its minute sleep");
        *now.lock().unwrap() = at(10, 1, 0);
        for _ in 0..8 {
            scheduler.request_tick();
        }
        wait_for_calls(&calls, &observed, 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        task.abort();

        assert_eq!(calls.lock().unwrap().len(), 1);
        let runs = state.automation_runs.recent("wake", 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].scheduled_for, at(10, 1, 0));
    }

    #[tokio::test]
    async fn late_minute_sleep_uses_wall_clock_and_grace() {
        let (state, _temp) = automation_test_state().await;
        let mut automation = cron_automation("late", "0 9 * * *", true);
        automation.missed_run_grace_minutes = 120;
        insert_automation(&state, automation).await;
        let (executor, calls, observed) = recording_executor();
        let now = Arc::new(Mutex::new(at(8, 0, 30)));
        let clock_now = now.clone();
        let sleep_now = now.clone();
        let sleeps = Arc::new(Mutex::new(0_usize));
        let sleep_count = sleeps.clone();
        let scheduler =
            Scheduler::with_executor(state.clone(), move |state, invocation, bypass, prompt| {
                executor(state, invocation, bypass, prompt)
            })
            .with_clock(
                move || *clock_now.lock().unwrap(),
                move |_duration| {
                    let now = sleep_now.clone();
                    let sleeps = sleep_count.clone();
                    Box::pin(async move {
                        let first = {
                            let mut sleeps = sleeps.lock().unwrap();
                            *sleeps += 1;
                            *sleeps == 1
                        };
                        if first {
                            // Simulates a real wall-clock suspend/resume. Tokio's
                            // test-util paused clock is neither used nor claimed.
                            *now.lock().unwrap() = at(10, 30, 0);
                        } else {
                            std::future::pending::<()>().await;
                        }
                    }) as SleepFuture
                },
            );

        let task = Arc::new(scheduler).spawn();
        wait_for_calls(&calls, &observed, 1).await;
        task.abort();
        let runs = state.automation_runs.recent("late", 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].scheduled_for, at(9, 0, 0));
        assert!(runs[0].flags.contains(&RunFlag::MissedCatchup));
    }

    #[tokio::test]
    async fn daemon_scheduler_start_is_single_immediate_and_tolerates_corruption() {
        #[derive(Clone)]
        struct SharedBuffer(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for SharedBuffer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (state, temp) = automation_test_state().await;
        std::fs::write(temp.path().join("automations.json"), "{broken").unwrap();
        let output = SharedBuffer(Arc::new(Mutex::new(Vec::new())));
        let captured = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || output.clone())
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);

        state.start_automation_scheduler();
        state.start_automation_scheduler();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
                if logs.contains("automation scheduler started")
                    && logs.contains("automation scheduler tick failed")
                {
                    break logs;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("startup tick must run without a minute wait");
        let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("automation scheduler started").count(), 1);
        assert!(state.shutdown_notify.notified().now_or_never().is_none());
    }
}
