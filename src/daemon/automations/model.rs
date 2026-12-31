//! Automation data model, defaults, and cron/DST validation.
//!
//! All persisted timestamps are RFC 3339 `DateTime<Utc>`; run flags persist as
//! `Vec<RunFlag>` (serde array) while execution code may deduplicate into a
//! `BTreeSet<RunFlag>` and call [`RunRecord::set_flags`] to restore a stable
//! `Vec`. The singular `RunFlag` name is authoritative — no plural
//! `RunFlags` type exists.

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// Default precheck timeout in seconds.
pub const DEFAULT_PRECHECK_TIMEOUT_SECS: u64 = 60;

/// Upper bound for `missed_run_grace_minutes` (7 days). The grace window is
/// meant to catch up runs missed across a short outage, not to scan years of
/// cron firings — an unbounded value would overflow `chrono::Duration` and
/// make `CronSpec::latest_due` walk the schedule for a huge span.
pub const MAX_MISSED_RUN_GRACE_MINUTES: i64 = 7 * 24 * 60;

/// A validation failure tied to a specific field of an [`Automation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationValidationError {
    field: String,
    message: String,
}

impl AutomationValidationError {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }

    pub fn field(&self) -> &str {
        &self.field
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for AutomationValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for AutomationValidationError {}

/// When an automation fires: a recurring cron schedule or an explicit
/// one-shot "now" (never scanned by the periodic tick).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum When {
    Cron { expr: String, tz: String },
    Now,
}

/// Where an automation run executes its prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    Repo { project: String, worktree: bool },
    Workspace { path: String },
    Session { id: String },
}

/// Whether each run gets a fresh session or reuses the last one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionPolicy {
    #[default]
    Fresh,
    Reuse,
}

/// Where terminal run results are surfaced. Session history is always
/// written; `NeedsYou`/`Both` additionally emit a Needs You notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReportTo {
    #[default]
    Session,
    NeedsYou,
    Both,
}

/// Permission mode applied to the automation session. Defaults to `propose`;
/// `yolo` requires an explicit `allow_yolo` acknowledgement at the API layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionModeSetting {
    Normal,
    #[default]
    Propose,
    Yolo,
}

/// Shell command run before submitting the prompt; any failure skips the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Precheck {
    pub cmd: String,
    #[serde(default = "default_precheck_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_precheck_timeout_secs() -> u64 {
    DEFAULT_PRECHECK_TIMEOUT_SECS
}

/// A persisted automation definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Automation {
    #[serde(default = "new_automation_id")]
    pub id: String,
    pub name: String,
    pub when: When,
    pub prompt: String,
    pub target: Target,
    #[serde(default)]
    pub session_policy: SessionPolicy,
    #[serde(default)]
    pub report_to: ReportTo,
    #[serde(default)]
    pub permission_mode: PermissionModeSetting,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub precheck: Option<Precheck>,
    #[serde(default)]
    pub missed_run_grace_minutes: i64,
    #[serde(default)]
    pub last_run_at: Option<DateTime<Utc>>,
    #[serde(default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
    #[serde(default = "default_created_by")]
    pub created_by: String,
    #[serde(default)]
    pub last_session_id: Option<String>,
}

fn new_automation_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn default_created_by() -> String {
    "user".to_string()
}

impl Automation {
    /// Create a new automation with a fresh UUID, UTC timestamps, and
    /// `created_by = "user"`. Safe defaults apply: disabled, Propose mode.
    pub fn new(name: String, when: When, prompt: String, target: Target) -> Self {
        let now = Utc::now();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            when,
            prompt,
            target,
            session_policy: SessionPolicy::default(),
            report_to: ReportTo::default(),
            permission_mode: PermissionModeSetting::default(),
            enabled: false,
            precheck: None,
            missed_run_grace_minutes: 0,
            last_run_at: None,
            created_at: now,
            updated_at: now,
            created_by: default_created_by(),
            last_session_id: None,
        }
    }

    /// Validate the definition. Returns the first violation found.
    pub fn validate(&self) -> Result<(), AutomationValidationError> {
        if self.name.trim().is_empty() {
            return Err(AutomationValidationError::new(
                "name",
                "name must not be empty",
            ));
        }
        if self.prompt.trim().is_empty() {
            return Err(AutomationValidationError::new(
                "prompt",
                "prompt must not be empty",
            ));
        }
        if let Target::Workspace { path } = &self.target {
            if path.trim().is_empty() {
                return Err(AutomationValidationError::new(
                    "target.workspace.path",
                    "workspace path must not be empty",
                ));
            }
        }
        if let When::Cron { expr, tz } = &self.when {
            CronSpec::parse(expr, tz)?;
        }
        if self.missed_run_grace_minutes < 0 {
            return Err(AutomationValidationError::new(
                "missed_run_grace_minutes",
                "grace must be non-negative",
            ));
        }
        if self.missed_run_grace_minutes > MAX_MISSED_RUN_GRACE_MINUTES {
            return Err(AutomationValidationError::new(
                "missed_run_grace_minutes",
                format!("grace must be at most {MAX_MISSED_RUN_GRACE_MINUTES} minutes (7 days)"),
            ));
        }
        if let Some(precheck) = &self.precheck {
            if precheck.timeout_secs == 0 {
                return Err(AutomationValidationError::new(
                    "precheck.timeout_secs",
                    "precheck timeout must be > 0",
                ));
            }
        }
        Ok(())
    }
}

/// Terminal or in-flight status of a single run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Succeeded,
    Failed,
    SkippedPrecheck,
    Cancelled,
}

/// Audit flags attached to a run; serialized as snake_case strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunFlag {
    WorktreeFallback,
    MissedCatchup,
    Manual,
    Rerun,
}

/// One entry of the append-only run history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub automation_id: String,
    pub scheduled_for: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub flags: Vec<RunFlag>,
    #[serde(default)]
    pub note: Option<String>,
}

impl RunRecord {
    /// Replace `flags` with a deduplicated, stably ordered `Vec`.
    pub fn set_flags(&mut self, flags: BTreeSet<RunFlag>) {
        self.flags = flags.into_iter().collect();
    }
}

/// A validated five-field cron expression in a concrete IANA timezone.
///
/// The `cron` crate expects a leading seconds field, so the user's five-field
/// expression is prefixed with `0 ` (fires at second 0 of the minute).
#[derive(Debug, Clone)]
pub struct CronSpec {
    schedule: cron::Schedule,
    tz: chrono_tz::Tz,
}

impl CronSpec {
    /// Parse and validate a five-field cron expression plus IANA timezone.
    pub fn parse(expr: &str, tz: &str) -> Result<Self, AutomationValidationError> {
        if expr.split_whitespace().count() != 5 {
            return Err(AutomationValidationError::new(
                "when.cron.expr",
                "cron expression must have exactly five fields",
            ));
        }
        let tz: chrono_tz::Tz = tz.parse().map_err(|_| {
            AutomationValidationError::new("when.cron.tz", "timezone must be an IANA name")
        })?;
        let schedule = format!("0 {expr}").parse::<cron::Schedule>().map_err(|e| {
            AutomationValidationError::new("when.cron.expr", format!("invalid cron: {e}"))
        })?;
        Ok(Self { schedule, tz })
    }

    /// The next due instant strictly after `after`, in UTC.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.schedule
            .after(&after.with_timezone(&self.tz))
            .next()
            .map(|dt| dt.with_timezone(&Utc))
    }

    /// The latest due instant within `(now - grace, now]`, or `None` when no
    /// due time falls inside the window. Overdue instants older than
    /// `now - grace` are never returned (no catch-up beyond the grace window).
    /// With `grace = 0` the window collapses to the single instant `now`:
    /// a firing exactly at `now` is due.
    pub fn latest_due(&self, now: DateTime<Utc>, grace: Duration) -> Option<DateTime<Utc>> {
        // Defensive clamp: validated automations are bounded by
        // `MAX_MISSED_RUN_GRACE_MINUTES`, but a direct caller (or a legacy
        // persisted record) could pass a huge grace. Clamping keeps the scan
        // bounded and prevents `DateTime::sub` overflow.
        let grace = grace.min(Duration::minutes(MAX_MISSED_RUN_GRACE_MINUTES));
        let window_start = now
            .checked_sub_signed(grace)
            .unwrap_or(DateTime::<Utc>::MIN_UTC);
        let mut latest: Option<DateTime<Utc>> = None;
        // `next_after(t)` is strictly greater than `t`, so a firing exactly
        // at `t` is invisible to the scan below. Only the degenerate
        // zero-width window needs that firing (it sits at `now` itself);
        // with `grace > 0` a firing exactly at `now - grace` is the open
        // lower bound and must be excluded.
        if grace == Duration::zero() && self.next_after(now - Duration::seconds(1)) == Some(now) {
            latest = Some(now);
        }
        let mut cursor = window_start;
        while let Some(next) = self.next_after(cursor) {
            if next > now {
                break;
            }
            latest = Some(next);
            cursor = next;
        }
        latest
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn automation_defaults_are_safe() {
        let input = serde_json::json!({
            "name":"standup", "when":{"kind":"cron","expr":"0 9 * * 1-5","tz":"Asia/Shanghai"},
            "prompt":"summarize", "target":{"kind":"workspace","path":"/tmp"},
            "precheck":{"cmd":"git status --porcelain"}
        });
        let a: Automation = serde_json::from_value(input).expect("valid automation");
        assert!(!a.enabled);
        assert_eq!(a.permission_mode, PermissionModeSetting::Propose);
        assert_eq!(a.precheck.as_ref().unwrap().timeout_secs, 60);
        assert_eq!(a.session_policy, SessionPolicy::Fresh);
        assert_eq!(a.report_to, ReportTo::Session);
    }

    #[test]
    fn run_flags_and_status_use_snake_case() {
        let json = serde_json::to_value(RunFlag::MissedCatchup).unwrap();
        assert_eq!(json, "missed_catchup");
        assert_eq!(
            serde_json::to_value(RunStatus::SkippedPrecheck).unwrap(),
            "skipped_precheck"
        );
    }

    #[test]
    fn cron_requires_five_fields_and_iana_timezone() {
        for (expr, tz, field) in [
            ("* * * * * *", "Asia/Shanghai", "when.cron.expr"),
            ("0 9 * * *", "Mars/Olympus", "when.cron.tz"),
            ("0 9 * * *", "UTC+8", "when.cron.tz"),
        ] {
            let err = CronSpec::parse(expr, tz).unwrap_err();
            assert!(err.field().contains(field), "{err:?}");
        }
    }

    #[test]
    fn new_york_dst_keeps_nine_am_wall_clock() {
        // Daily 09:00 wall clock iterated across the 2026-03-08 EST→EDT
        // spring-forward (02:00→03:00, one local hour lost). Every firing
        // keeps 09:00 local; the three consecutive firings spanning the
        // transition are Fri 09:00 EST → Sat 09:00 EST (24h) → Sun 09:00 EDT
        // (23h) → Mon 09:00 EDT (24h), i.e. Fri→Mon is 24+23+24 = 71h —
        // the brief's 71h figure requires stepping over the intermediate
        // firings, so a real daily schedule cannot yield 71h from a single
        // `next_after` pair.
        let spec = CronSpec::parse("0 9 * * *", "America/New_York").unwrap();
        // Friday 2026-03-06 00:00:00 EST (pre-transition) in UTC.
        let before = Utc.with_ymd_and_hms(2026, 3, 6, 5, 0, 0).unwrap();
        let after = spec.next_after(before).unwrap(); // Friday 2026-03-06 09:00 EST
        let saturday = spec.next_after(after).unwrap(); // Saturday 2026-03-07 09:00 EST
        let sunday = spec.next_after(saturday).unwrap(); // Sunday 2026-03-08 09:00 EDT
        let across = spec.next_after(sunday).unwrap(); // Monday 2026-03-09 09:00 EDT
        assert_eq!(
            before
                .with_timezone(&chrono_tz::America::New_York)
                .format("%F %T %Z")
                .to_string(),
            "2026-03-06 00:00:00 EST"
        );
        assert_eq!(
            after
                .with_timezone(&chrono_tz::America::New_York)
                .format("%F %T")
                .to_string(),
            "2026-03-06 09:00:00"
        );
        assert_eq!(
            saturday
                .with_timezone(&chrono_tz::America::New_York)
                .format("%F %T %Z")
                .to_string(),
            "2026-03-07 09:00:00 EST"
        );
        assert_eq!(
            sunday
                .with_timezone(&chrono_tz::America::New_York)
                .format("%F %T %Z")
                .to_string(),
            "2026-03-08 09:00:00 EDT"
        );
        assert_eq!(
            across
                .with_timezone(&chrono_tz::America::New_York)
                .format("%F %T %Z")
                .to_string(),
            "2026-03-09 09:00:00 EDT"
        );
        assert_eq!(saturday - after, chrono::Duration::hours(24));
        assert_eq!(sunday - saturday, chrono::Duration::hours(23));
        assert_eq!(across - sunday, chrono::Duration::hours(24));
        assert_eq!(across - after, chrono::Duration::hours(71));
    }

    #[test]
    fn shanghai_weekday_uses_local_nine() {
        let spec = CronSpec::parse("0 9 * * 1-5", "Asia/Shanghai").unwrap();
        let due = spec
            .next_after(Utc.with_ymd_and_hms(2026, 12, 27, 16, 0, 0).unwrap())
            .unwrap();
        assert_eq!(due, Utc.with_ymd_and_hms(2026, 12, 28, 1, 0, 0).unwrap());
    }

    /// Every-minute UTC cron firing at second :00 of each minute.
    /// now = 2026-01-05T10:02:00Z; with grace = 2 minutes the documented
    /// half-open window is `(now - grace, now]` = (10:00, 10:02].
    fn minute_spec_window() -> (CronSpec, DateTime<Utc>) {
        let spec = CronSpec::parse("* * * * *", "UTC").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 5, 10, 2, 0).unwrap();
        (spec, now)
    }

    #[test]
    fn latest_due_returns_firing_exactly_at_now() {
        let (spec, now) = minute_spec_window();
        let due = spec
            .latest_due(now, Duration::minutes(2))
            .expect("a firing exactly at now is inside the window");
        assert_eq!(due, Utc.with_ymd_and_hms(2026, 1, 5, 10, 2, 0).unwrap());
    }

    #[test]
    fn latest_due_window_start_is_open() {
        let (spec, _) = minute_spec_window();
        // now = 10:00:30, grace = 30s → window (10:00:00, 10:00:30]. The
        // only nearby firing sits exactly at the open lower bound 10:00:00,
        // and the next firing (10:01) is in the future, so nothing is due.
        // A closed lower bound would wrongly return 10:00:00 here.
        let now = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 30).unwrap();
        assert_eq!(spec.latest_due(now, Duration::seconds(30)), None);
        // The schedule really does fire exactly at the excluded boundary
        // 10:00:00 — if `latest_due` ever returns it, the lower bound has
        // regressed to closed.
        assert!(fires_at(
            &spec,
            Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap()
        ));
        // now = 10:01, grace = 1 min → window (10:00, 10:01]: the 10:00
        // firing at the open bound is excluded; the latest due is 10:01.
        let now = Utc.with_ymd_and_hms(2026, 1, 5, 10, 1, 0).unwrap();
        let due = spec
            .latest_due(now, Duration::minutes(1))
            .expect("the firing at now is inside the window");
        assert_eq!(due, Utc.with_ymd_and_hms(2026, 1, 5, 10, 1, 0).unwrap());
    }

    #[test]
    fn latest_due_picks_most_recent_firing_within_window() {
        let (spec, _) = minute_spec_window();
        // now = 10:02:30, grace = 2 min → window (10:00:30, 10:02:30]
        // contains 10:01 and 10:02; the most recent one wins.
        let now = Utc.with_ymd_and_hms(2026, 1, 5, 10, 2, 30).unwrap();
        let due = spec
            .latest_due(now, Duration::minutes(2))
            .expect("multiple firings fall inside the window");
        assert_eq!(due, Utc.with_ymd_and_hms(2026, 1, 5, 10, 2, 0).unwrap());
    }

    #[test]
    fn latest_due_with_zero_grace_only_matches_a_firing_exactly_at_now() {
        let (spec, _) = minute_spec_window();
        // Window (10:01, 10:01] contains exactly the firing at now.
        let now = Utc.with_ymd_and_hms(2026, 1, 5, 10, 1, 0).unwrap();
        let due = spec
            .latest_due(now, Duration::zero())
            .expect("grace 0 still returns the firing exactly at now");
        assert_eq!(due, Utc.with_ymd_and_hms(2026, 1, 5, 10, 1, 0).unwrap());
        // now not on a firing → empty window.
        let now = Utc.with_ymd_and_hms(2026, 1, 5, 10, 1, 30).unwrap();
        assert_eq!(spec.latest_due(now, Duration::zero()), None);
    }

    #[test]
    fn latest_due_returns_none_when_no_firing_within_window() {
        // Hourly cron; the last firing (10:00) is older than
        // now - grace (10:15) and must never be caught up.
        let spec = CronSpec::parse("0 * * * *", "UTC").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 5, 10, 45, 0).unwrap();
        assert_eq!(spec.latest_due(now, Duration::minutes(30)), None);
    }

    /// Build a minimal valid automation; tests mutate individual fields to
    /// exercise each negative validation path.
    fn valid_automation() -> Automation {
        Automation::new(
            "standup".to_string(),
            When::Cron {
                expr: "0 9 * * 1-5".to_string(),
                tz: "Asia/Shanghai".to_string(),
            },
            "summarize".to_string(),
            Target::Workspace {
                path: "/tmp".to_string(),
            },
        )
    }

    /// Whether a cron schedule fires exactly at `instant` (i.e. `instant`
    /// itself is a scheduled firing, not merely `> instant`).
    fn fires_at(spec: &CronSpec, instant: DateTime<Utc>) -> bool {
        spec.next_after(instant - Duration::seconds(1)) == Some(instant)
    }

    #[test]
    fn cron_schedule_iterator_is_strictly_after_its_cursor() {
        // Regression lock for the boundary helper used by `latest_due`:
        // `next_after(t)` never returns `t` itself, so an inclusive boundary
        // check must probe `next_after(t - 1s)`.
        let (spec, _) = minute_spec_window();
        let firing = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
        assert_eq!(spec.next_after(firing), Some(firing + Duration::minutes(1)));
        assert!(fires_at(&spec, firing));
        assert!(!fires_at(&spec, firing + Duration::seconds(30)));
    }

    #[test]
    fn validate_rejects_empty_name_and_prompt() {
        // Sanity: the un-mutated fixture is valid.
        assert!(valid_automation().validate().is_ok());
        let mut a = valid_automation();
        a.name = "   ".to_string();
        let err = a.validate().unwrap_err();
        assert_eq!(err.field(), "name", "{err:?}");
        let mut a = valid_automation();
        a.prompt = String::new();
        let err = a.validate().unwrap_err();
        assert_eq!(err.field(), "prompt", "{err:?}");
    }

    #[test]
    fn validate_rejects_empty_workspace_path() {
        let mut a = valid_automation();
        a.target = Target::Workspace {
            path: "   ".to_string(),
        };
        let err = a.validate().unwrap_err();
        assert_eq!(err.field(), "target.workspace.path", "{err:?}");
    }

    #[test]
    fn validate_rejects_negative_grace() {
        let mut a = valid_automation();
        a.missed_run_grace_minutes = -1;
        let err = a.validate().unwrap_err();
        assert_eq!(err.field(), "missed_run_grace_minutes", "{err:?}");
    }

    #[test]
    fn validate_rejects_out_of_range_grace() {
        let mut a = valid_automation();
        a.missed_run_grace_minutes = i64::MAX;
        let err = a.validate().unwrap_err();
        assert_eq!(err.field(), "missed_run_grace_minutes", "{err:?}");

        let mut a = valid_automation();
        a.missed_run_grace_minutes = MAX_MISSED_RUN_GRACE_MINUTES + 1;
        let err = a.validate().unwrap_err();
        assert_eq!(err.field(), "missed_run_grace_minutes", "{err:?}");

        // The bound itself is accepted.
        let mut a = valid_automation();
        a.missed_run_grace_minutes = MAX_MISSED_RUN_GRACE_MINUTES;
        a.validate().expect("upper bound is inclusive");
    }

    #[test]
    fn latest_due_tolerates_an_absurd_grace_without_panicking_or_scanning() {
        let (spec, now) = minute_spec_window();
        // A grace far beyond the validated bound must not overflow
        // `now - grace` or walk the schedule from the window start.
        let huge = Duration::days(365 * 10_000);
        assert_eq!(spec.latest_due(now, huge), Some(now));
    }

    #[test]
    fn validate_rejects_zero_precheck_timeout() {
        let mut a = valid_automation();
        a.precheck = Some(Precheck {
            cmd: "git status --porcelain".to_string(),
            timeout_secs: 0,
        });
        let err = a.validate().unwrap_err();
        assert_eq!(err.field(), "precheck.timeout_secs", "{err:?}");
    }
}
