//! Subagent Health Dashboard — observability and analytics for subagent execution.
//!
//! Queries the SubagentTranscriptStore to compute:
//!   - Overall success/failure/cancellation rates
//!   - Per-failure-mode breakdown (timeout, budget, stuck, parse_error, max_rounds, api_error)
//!   - Average rounds/tokens/latency per subagent
//!   - Health score (0–100) with trend analysis
//!   - Recommendation engine based on failure patterns

use crate::transcript::{SubagentTranscriptHeader, SubagentTranscriptStore};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::teams::failure_diagnostics::FailureRootCause;

#[derive(Debug, Clone, Copy)]
pub enum HealthPeriod {
    Last1h,
    Last24h,
    Last7d,
    Last30d,
    AllTime,
}

impl HealthPeriod {
    fn cutoff_ms(&self) -> Option<i64> {
        let now = chrono::Utc::now().timestamp_millis();
        match self {
            Self::Last1h => Some(now - 3600 * 1000),
            Self::Last24h => Some(now - 86400 * 1000),
            Self::Last7d => Some(now - 7 * 86400 * 1000),
            Self::Last30d => Some(now - 30 * 86400 * 1000),
            Self::AllTime => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum FailureMode {
    Timeout,
    TokenBudgetExceeded,
    StuckLoop,
    ParseError,
    MaxRoundsExceeded,
    ApiError,
    ModelUnavailable,
    ToolError,
    GuardianRejected,
    SandboxFailed,
    ToolPanic,
    Cancelled,
    Unknown,
}

impl FailureMode {
    pub fn classify(error_msg: &str) -> Self {
        let lower = error_msg.to_lowercase();
        if lower.contains("model_unavailable") || lower.contains("model unavailable") {
            Self::ModelUnavailable
        } else if lower.contains("timeout") || lower.contains("timed out") {
            Self::Timeout
        } else if lower.contains("budget") || lower.contains("token") {
            Self::TokenBudgetExceeded
        } else if lower.contains("stuck") || lower.contains("loop") || lower.contains("repeated") {
            Self::StuckLoop
        } else if lower.contains("parse") || lower.contains("json") || lower.contains("malformed") {
            Self::ParseError
        } else if lower.contains("max") && lower.contains("round") {
            Self::MaxRoundsExceeded
        } else if lower.contains("api") || lower.contains("connection") || lower.contains("network")
        {
            Self::ApiError
        } else if lower.contains("tool") || lower.contains("execut") {
            Self::ToolError
        } else if lower.contains("cancel") {
            Self::Cancelled
        } else {
            Self::Unknown
        }
    }

    /// Structured classification at the capture site. When explicit signals are
    /// present they take priority over free-text matching; otherwise this falls
    /// back to [`FailureMode::classify`].
    ///
    /// Priority: user-cancelled > guardian rejection > sandbox failure > tool
    /// panic > string-based classification. Per design D2 the guardian/sandbox/
    /// panic signals are unstable in error messages, so structured signals are
    /// authoritative when available.
    pub fn classify_with_signals(error_msg: &str, signals: &FailureSignals) -> Self {
        if signals.user_cancelled {
            return Self::Cancelled;
        }
        if signals.guardian_rejected_reason.is_some() {
            return Self::GuardianRejected;
        }
        if signals.sandbox_failed {
            return Self::SandboxFailed;
        }
        if signals.tool_panic {
            return Self::ToolPanic;
        }
        Self::classify(error_msg)
    }

    /// Emit the structured [`FailureRootCause`]. `reason` is used only for the
    /// `GuardianRejected` variant (which carries a reason string); for all other
    /// variants it is ignored. A missing reason degrades to `"unspecified"`.
    pub fn to_root_cause(&self, reason: Option<&str>) -> FailureRootCause {
        match self {
            Self::TokenBudgetExceeded => FailureRootCause::TokenBudgetExceeded,
            Self::GuardianRejected => FailureRootCause::GuardianRejected {
                reason: reason.unwrap_or("unspecified").to_string(),
            },
            Self::SandboxFailed => FailureRootCause::SandboxFailed,
            Self::ApiError | Self::ModelUnavailable => FailureRootCause::ApiError,
            Self::ToolPanic => FailureRootCause::ToolPanic,
            Self::Timeout => FailureRootCause::Timeout,
            Self::Cancelled => FailureRootCause::UserCancelled,
            // String-detected modes with no dedicated root-cause variant
            // (StuckLoop/ParseError/MaxRoundsExceeded/ToolError/Unknown) degrade
            // to Unknown: their authoritative root cause requires structured
            // signals unavailable from `classify` alone.
            Self::StuckLoop
            | Self::ParseError
            | Self::MaxRoundsExceeded
            | Self::ToolError
            | Self::Unknown => FailureRootCause::Unknown,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Timeout => "Timeout",
            Self::TokenBudgetExceeded => "Token Budget Exceeded",
            Self::StuckLoop => "Stuck Loop Detected",
            Self::ParseError => "Parse Error Cascade",
            Self::MaxRoundsExceeded => "Max Rounds Exceeded",
            Self::ApiError => "API/Network Error",
            Self::ModelUnavailable => "Model Unavailable",
            Self::ToolError => "Tool Execution Error",
            Self::GuardianRejected => "Guardian Rejected",
            Self::SandboxFailed => "Sandbox Execution Failed",
            Self::ToolPanic => "Tool Panic",
            Self::Cancelled => "Cancelled",
            Self::Unknown => "Unknown",
        }
    }

    pub fn severity(&self) -> &'static str {
        match self {
            Self::Timeout | Self::ApiError | Self::ModelUnavailable => "Critical",
            Self::GuardianRejected | Self::SandboxFailed | Self::ToolPanic => "Critical",
            Self::TokenBudgetExceeded | Self::MaxRoundsExceeded => "Warning",
            Self::StuckLoop | Self::ParseError | Self::ToolError => "Warning",
            Self::Cancelled | Self::Unknown => "Info",
        }
    }

    /// Main-agent-facing failure diagnostics: category + reason + recovery
    /// suggestion, shared with the health panel's `recommend()` copy source so
    /// both surfaces stay in sync. Attached to failed `<child-results>` so the
    /// parent agent can explain the failure and propose recovery options.
    /// `progress` is attached separately from observer state at the capture
    /// site (see `ChildTerminal::failure_diagnostic` callers).
    pub fn failure_diagnostic(&self) -> ChildFailureDiagnostic {
        ChildFailureDiagnostic {
            category: self.diagnostic_category().to_string(),
            reason: format!("{}: {}", self.label(), self.diagnostic_reason()),
            suggestion: self.diagnostic_suggestion(),
            progress: None,
        }
    }

    /// Short stable snake_case category used as the diagnostic label.
    fn diagnostic_category(&self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::TokenBudgetExceeded => "token_budget",
            Self::StuckLoop => "stuck",
            Self::ParseError => "parse_error",
            Self::MaxRoundsExceeded => "max_rounds",
            Self::ApiError => "api_error",
            Self::ModelUnavailable => "model_unavailable",
            Self::ToolError => "tool_error",
            Self::GuardianRejected => "guardian_rejected",
            Self::SandboxFailed => "sandbox_failed",
            Self::ToolPanic => "tool_panic",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// One-line human-readable cause, kept free of copy duplication with
    /// [`FailureMode::diagnostic_suggestion`].
    fn diagnostic_reason(&self) -> &'static str {
        match self {
            Self::Timeout => {
                "run exceeded the per-subagent timeout before reaching a terminal state"
            }
            Self::TokenBudgetExceeded => {
                "run exhausted its token budget before completing the task"
            }
            Self::StuckLoop => "repeated identical tool calls detected; the run made no progress",
            Self::ParseError => "model output could not be parsed into a valid action",
            Self::MaxRoundsExceeded => "run hit the max_rounds limit before completing the task",
            Self::ApiError => "API/network error while contacting the model endpoint",
            Self::ModelUnavailable => {
                "model endpoint unavailable (HTTP error or connection failure)"
            }
            Self::ToolError => "a tool invocation returned an error",
            Self::GuardianRejected => "the guardian policy rejected a command",
            Self::SandboxFailed => "the OS sandbox rejected or failed to execute a command",
            Self::ToolPanic => "a tool invocation panicked instead of returning an error",
            Self::Cancelled => "run was cancelled by the user",
            Self::Unknown => "failure could not be classified from available signals",
        }
    }

    /// Recovery suggestion for the parent agent. Max-rounds copy is derived
    /// from the effective default so it stays correct when settings change.
    fn diagnostic_suggestion(&self) -> String {
        match self {
            Self::Timeout => format!(
                "Increase agent.subagent.timeout_secs (default {}s) or split the task, then retry",
                crate::config::DEFAULT_SUBAGENT_TIMEOUT_SECS
            ),
            Self::TokenBudgetExceeded => {
                "Increase token_budget_k or split the task, then retry".into()
            }
            Self::StuckLoop => "Rephrase the task with more specific instructions, or take over the remaining work directly".into(),
            Self::ParseError => {
                "Retry with a more capable model, or take over the remaining work directly".into()
            }
            Self::MaxRoundsExceeded => "Retry with a higher max_rounds override, or split the task into smaller pieces".into(),
            Self::ApiError => "Check API endpoint availability and rate limits, then retry".into(),
            Self::ModelUnavailable => "Configure agent.subagent.fallback_models or retry when the endpoint recovers".into(),
            Self::ToolError => "Verify file paths, permissions, and tool availability, then retry".into(),
            Self::GuardianRejected => {
                "Review the guardian policy or rephrase the command, then retry".into()
            }
            Self::SandboxFailed => {
                "Check sandbox config and OS permissions, then retry".into()
            }
            Self::ToolPanic => {
                "Inspect the tool implementation; take over the remaining work directly".into()
            }
            Self::Cancelled => "Re-dispatch only if the user re-approves the task".into(),
            Self::Unknown => "Review the failure details and take over the remaining work directly".into(),
        }
    }
}

/// Structured failure signals available at the capture site (`subagent_loop`).
///
/// These take priority over free-text matching in
/// [`FailureMode::classify_with_signals`] because guardian/sandbox/panic
/// information is unstable in error messages (design D2).
#[derive(Debug, Clone, Default)]
pub struct FailureSignals {
    /// Non-empty when the guardian rejected a command; carries the rejection
    /// reason (used as the `FailureRootCause::GuardianRejected` reason).
    pub guardian_rejected_reason: Option<String>,
    /// True when the OS sandbox rejected or failed to execute the command.
    pub sandbox_failed: bool,
    /// True when a tool invocation panicked (unwind/abort) rather than
    /// returning a normal error.
    pub tool_panic: bool,
    /// True when the user explicitly cancelled the subagent run.
    pub user_cancelled: bool,
}

/// Parent-facing failure diagnostic carried by failed `ChildResult`s.
///
/// `category` is a stable snake_case label (one of: timeout, token_budget,
/// stuck, parse_error, max_rounds, api_error, model_unavailable, tool_error,
/// guardian_rejected, sandbox_failed, tool_panic, cancelled, unknown);
/// `reason` is a short human-readable cause; `suggestion` is the recovery
/// advice derived from the same copy source as the health panel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChildFailureDiagnostic {
    pub category: String,
    pub reason: String,
    pub suggestion: String,
    /// Progress snapshot (completed steps + artifacts) from the failed run,
    /// present when observer state was available at the failure site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<crate::teams::failure_diagnostics::SubagentProgressSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailureModeStats {
    pub mode: FailureMode,
    pub label: String,
    pub count: usize,
    pub percentage: f64,
    pub severity: String,
    pub recommendation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentHealth {
    pub period: String,
    pub total_runs: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub success_rate: f64,
    pub failure_rate: f64,
    pub avg_rounds: f64,
    pub avg_tokens: f64,
    pub avg_duration_ms: f64,
    pub health_score: f64,
    pub status: HealthStatus,
    pub failure_modes: Vec<FailureModeStats>,
    pub recommendations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum HealthStatus {
    Healthy,
    Degraded,
    Unhealthy,
    Critical,
}

impl HealthStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Healthy => "🟢 Healthy",
            Self::Degraded => "🟡 Degraded",
            Self::Unhealthy => "🟠 Unhealthy",
            Self::Critical => "🔴 Critical",
        }
    }

    pub fn from_success_rate(rate: f64) -> Self {
        if rate >= 0.90 {
            Self::Healthy
        } else if rate >= 0.70 {
            Self::Degraded
        } else if rate >= 0.50 {
            Self::Unhealthy
        } else {
            Self::Critical
        }
    }
}

pub struct SubagentHealthAnalyzer {
    store: std::sync::Arc<SubagentTranscriptStore>,
}

impl SubagentHealthAnalyzer {
    pub fn new(store: std::sync::Arc<SubagentTranscriptStore>) -> Self {
        Self { store }
    }

    pub fn compute_health(
        &self,
        session_id: Option<&str>,
        project: Option<&str>,
        period: HealthPeriod,
    ) -> Result<SubagentHealth, String> {
        let cutoff = period.cutoff_ms();
        let transcripts: Vec<SubagentTranscriptHeader> = if let Some(pp) = project {
            self.store
                .list_by_project(pp)
                .map_err(|e| format!("Failed to list transcripts: {}", e))?
        } else if let Some(sid) = session_id {
            self.store
                .list_by_session(sid)
                .map_err(|e| format!("Failed to list transcripts: {}", e))?
        } else {
            let mut all = Vec::new();
            for prefix in &["task:", "subagent:", "sub:", "explore:", "plan:"] {
                if let Ok(results) = self.store.search(prefix) {
                    all.extend(results);
                }
            }
            for sid in &["default", "main"] {
                if let Ok(results) = self.store.list_by_session(sid) {
                    all.extend(results);
                }
            }
            all
        };

        let filtered: Vec<&SubagentTranscriptHeader> = if let Some(cutoff_ms) = cutoff {
            transcripts
                .iter()
                .filter(|t| t.started_at >= cutoff_ms)
                .collect()
        } else {
            transcripts.iter().collect()
        };

        self.compute_from_headers(&filtered, period)
    }

    pub fn compute_from_headers(
        &self,
        transcripts: &[&SubagentTranscriptHeader],
        period: HealthPeriod,
    ) -> Result<SubagentHealth, String> {
        let total = transcripts.len();
        if total == 0 {
            return Ok(SubagentHealth {
                period: format!("{:?}", period),
                total_runs: 0,
                completed: 0,
                failed: 0,
                cancelled: 0,
                success_rate: 0.0,
                failure_rate: 0.0,
                avg_rounds: 0.0,
                avg_tokens: 0.0,
                avg_duration_ms: 0.0,
                health_score: 0.0,
                status: HealthStatus::Healthy,
                failure_modes: Vec::new(),
                recommendations: vec![
                    "No subagent data yet. Run some subagent tasks to populate the dashboard."
                        .to_string(),
                ],
            });
        }

        let completed = transcripts
            .iter()
            .filter(|t| t.status == "completed")
            .count();
        let failed = transcripts.iter().filter(|t| t.status == "failed").count();
        let cancelled = transcripts
            .iter()
            .filter(|t| t.status == "cancelled")
            .count();
        let success_rate = completed as f64 / total.max(1) as f64;
        let failure_rate = (failed + cancelled) as f64 / total.max(1) as f64;
        let avg_rounds = transcripts
            .iter()
            .map(|t| t.actual_rounds as f64)
            .sum::<f64>()
            / total.max(1) as f64;
        let avg_tokens = transcripts
            .iter()
            .map(|t| t.total_tokens as f64)
            .sum::<f64>()
            / total.max(1) as f64;
        let avg_duration_ms = transcripts
            .iter()
            .filter_map(|t| t.finished_at.map(|f| (f - t.started_at) as f64))
            .sum::<f64>()
            / total.max(1) as f64;

        let mut mode_counts: HashMap<FailureMode, usize> = HashMap::new();
        for t in transcripts.iter() {
            if t.status == "failed" || t.status == "cancelled" {
                let mode = if t.status == "cancelled" {
                    FailureMode::Cancelled
                } else if let Some(ref err_msg) = t.error_message {
                    FailureMode::classify(err_msg)
                } else {
                    FailureMode::Unknown
                };
                *mode_counts.entry(mode).or_insert(0) += 1;
            }
        }

        let total_failures: usize = mode_counts.values().sum();
        let mut failure_modes: Vec<FailureModeStats> = mode_counts
            .into_iter()
            .map(|(mode, count)| {
                let percentage = if total_failures > 0 {
                    count as f64 / total_failures as f64 * 100.0
                } else {
                    0.0
                };
                FailureModeStats {
                    recommendation: recommend(&mode, count, avg_rounds),
                    label: mode.label().to_string(),
                    severity: mode.severity().to_string(),
                    mode,
                    count,
                    percentage,
                }
            })
            .collect();
        failure_modes.sort_by_key(|b| std::cmp::Reverse(b.count));

        let health_score = score(success_rate, avg_rounds, avg_tokens, &failure_modes);
        let status = HealthStatus::from_success_rate(success_rate);
        let mut recommendations =
            gen_recs(success_rate, avg_rounds, avg_tokens, &failure_modes, total);
        recommendations.push(format!(
            "Total {} subagent runs analyzed across period {:?}",
            total, period
        ));

        Ok(SubagentHealth {
            period: format!("{:?}", period),
            total_runs: total,
            completed,
            failed,
            cancelled,
            success_rate,
            failure_rate,
            avg_rounds,
            avg_tokens,
            avg_duration_ms,
            health_score,
            status,
            failure_modes,
            recommendations,
        })
    }

    pub fn print_health_report(health: &SubagentHealth) {
        println!();
        println!("{}", "═".repeat(70));
        println!(
            "📊 SUBAGENT HEALTH DASHBOARD — {}  {}",
            health.status.label(),
            health.period
        );
        println!("{}", "═".repeat(70));
        println!();
        println!("┌─ Overview ─────────────────────────────────────────────");
        println!("│ Total runs:        {:>6}", health.total_runs);
        println!(
            "│ ✅ Completed:       {:>6}  ({:.1}%)",
            health.completed,
            health.success_rate * 100.0
        );
        println!(
            "│ ❌ Failed:          {:>6}  ({:.1}%)",
            health.failed,
            (health.failed as f64 / health.total_runs.max(1) as f64) * 100.0
        );
        println!(
            "│ 🚫 Cancelled:       {:>6}  ({:.1}%)",
            health.cancelled,
            (health.cancelled as f64 / health.total_runs.max(1) as f64) * 100.0
        );
        println!("│ 📈 Health Score:    {:>6.0}/100", health.health_score);
        println!("│ 📐 Avg rounds:      {:>6.1}", health.avg_rounds);
        println!("│ 🪙 Avg tokens:      {:>6.0}", health.avg_tokens);
        println!("│ ⏱️  Avg duration:    {:>6.0}ms", health.avg_duration_ms);
        println!("└────────────────────────────────────────────────────────");

        if !health.failure_modes.is_empty() {
            println!();
            println!("┌─ Failure Mode Breakdown ──────────────────────────────");
            for fm in &health.failure_modes {
                let bar = "█".repeat((fm.percentage / 2.0) as usize);
                println!(
                    "│ [{}] {:30} {:>4} ({:5.1}%) {}",
                    fm.severity.chars().next().unwrap_or('?'),
                    fm.label,
                    fm.count,
                    fm.percentage,
                    bar
                );
                println!("│      → {}", fm.recommendation);
            }
            println!("└────────────────────────────────────────────────────────");
        }

        if !health.recommendations.is_empty() {
            println!();
            println!("┌─ Recommendations ─────────────────────────────────────");
            for (i, rec) in health.recommendations.iter().enumerate() {
                println!("│ {}. {}", i + 1, rec);
            }
            println!("└────────────────────────────────────────────────────────");
        }
        println!();
    }
}

fn score(
    success_rate: f64,
    avg_rounds: f64,
    avg_tokens: f64,
    failure_modes: &[FailureModeStats],
) -> f64 {
    let base = success_rate * 70.0;
    let rounds_score = if avg_rounds > 25.0 {
        0.0
    } else if avg_rounds > 15.0 {
        5.0
    } else if avg_rounds > 8.0 {
        10.0
    } else {
        15.0
    };
    let token_score = if avg_tokens > 50_000.0 {
        0.0
    } else if avg_tokens > 20_000.0 {
        3.0
    } else if avg_tokens > 8_000.0 {
        7.0
    } else {
        10.0
    };
    let critical: f64 = failure_modes
        .iter()
        .filter(|fm| fm.severity == "Critical")
        .map(|fm| fm.count as f64)
        .sum();
    let total_f: f64 = failure_modes.iter().map(|fm| fm.count as f64).sum();
    let penalty = if total_f > 0.0 {
        (critical / total_f) * 15.0
    } else {
        0.0
    };
    (base + rounds_score + token_score - penalty).clamp(0.0, 100.0)
}

fn recommend(mode: &FailureMode, count: usize, _avg_rounds: f64) -> String {
    match mode {
        FailureMode::Timeout => {
            if count >= 3 {
                format!(
                    "Consider increasing agent.subagent.timeout_secs (default {}s)",
                    crate::config::DEFAULT_SUBAGENT_TIMEOUT_SECS
                )
            } else {
                "Occasional timeouts — monitor API latency".into()
            }
        }
        FailureMode::TokenBudgetExceeded => "Increase token_budget_k in settings".into(),
        FailureMode::StuckLoop => format!(
            "Stuck detection in {} runs — consider more specific prompts",
            count
        ),
        FailureMode::ParseError => "JSON parse errors — consider using a more capable model".into(),
        FailureMode::MaxRoundsExceeded => {
            "Subagents hitting max rounds — increase max_rounds or split tasks".into()
        }
        FailureMode::ApiError => "Check API endpoint availability and rate limits".into(),
        FailureMode::ModelUnavailable => {
            "Configure agent.subagent.fallback_models so model-unavailable failures auto-retry with a backup model".into()
        }
        FailureMode::ToolError => "Verify file paths, permissions, and tool availability".into(),
        FailureMode::GuardianRejected => {
            "Guardian rejected a command - review guardian policy or prompt constraints".into()
        }
        FailureMode::SandboxFailed => {
            "Sandbox execution failed - check sandbox config and OS permissions".into()
        }
        FailureMode::ToolPanic => {
            "Tool panicked - inspect tool implementation for unwinds/aborts".into()
        }
        FailureMode::Cancelled => "User cancelled — not a system issue".into(),
        FailureMode::Unknown => "Unclassified failure — review transcript details".into(),
    }
}

fn gen_recs(
    success_rate: f64,
    avg_rounds: f64,
    avg_tokens: f64,
    failure_modes: &[FailureModeStats],
    total: usize,
) -> Vec<String> {
    let mut r = Vec::new();
    if success_rate < 0.50 {
        r.push(format!(
            "🔴 CRITICAL: {}% success rate. Immediate investigation required.",
            (success_rate * 100.0) as u32
        ));
    } else if success_rate < 0.70 {
        r.push(format!(
            "🟠 WARNING: {}% success rate. Review failure patterns.",
            (success_rate * 100.0) as u32
        ));
    } else if success_rate < 0.90 {
        r.push(format!(
            "🟡 NOTICE: {}% success rate — monitoring recommended.",
            (success_rate * 100.0) as u32
        ));
    }
    if let Some(top) = failure_modes.first() {
        if top.percentage > 50.0 {
            r.push(format!(
                "Dominant failure: {} ({}%) — focus here first.",
                top.label, top.percentage as u32
            ));
        }
    }
    if avg_rounds > 20.0 {
        r.push(format!(
            "High avg rounds ({:.0}) — consider splitting complex tasks or checking agent.subagent.max_rounds.",
            avg_rounds
        ));
    }
    if avg_tokens > 40_000.0 && total > 5 {
        r.push(format!(
            "High avg tokens ({:.0}/run) — if budget is set, raise it.",
            avg_tokens
        ));
    }
    if total < 10 {
        r.push("Low sample size — more runs needed for accurate metrics.".into());
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teams::failure_diagnostics::FailureRootCause;
    use crate::transcript::SubagentTranscriptHeader;

    fn hdr(
        status: &str,
        err: Option<&str>,
        rounds: u32,
        tokens: u64,
        started: i64,
        finished: i64,
    ) -> SubagentTranscriptHeader {
        SubagentTranscriptHeader {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: "test".into(),
            parent_id: None,
            label: "test".into(),
            status: status.into(),
            started_at: started,
            finished_at: Some(finished),
            total_tokens: tokens,
            actual_rounds: rounds,
            error_message: err.map(|s| s.into()),
            summary: None,
            root_cause: FailureRootCause::default(),
            project_path: None,
            node_type: None,
        }
    }

    #[test]
    fn test_classify() {
        assert_eq!(
            FailureMode::classify("Subagent timed out after 600s"),
            FailureMode::Timeout
        );
        assert_eq!(
            FailureMode::classify("Token budget exceeded: limit 50k"),
            FailureMode::TokenBudgetExceeded
        );
        assert_eq!(
            FailureMode::classify("Stuck in loop: repeated 3+ times"),
            FailureMode::StuckLoop
        );
        assert_eq!(
            FailureMode::classify("3 consecutive irrecoverable JSON errors"),
            FailureMode::ParseError
        );
        assert_eq!(
            FailureMode::classify("Subagent exceeded maximum rounds"),
            FailureMode::MaxRoundsExceeded
        );
        assert_eq!(
            FailureMode::classify("API call failed: connection refused"),
            FailureMode::ApiError
        );
    }

    #[test]
    fn timeout_recommendation_uses_current_default() {
        let recommendation = recommend(&FailureMode::Timeout, 3, 0.0);
        assert!(recommendation.contains("default 10800s"));
    }

    #[test]
    fn high_round_recommendation_does_not_assume_hardcoded_limit() {
        let recommendations = gen_recs(1.0, 25.0, 0.0, &[], 1);
        assert!(recommendations
            .iter()
            .any(|item| item.contains("avg rounds (25)")));
        assert!(!recommendations.iter().any(|item| item.contains("/100")));
    }

    #[test]
    fn test_classify_with_signals_guardian() {
        let signals = FailureSignals {
            guardian_rejected_reason: Some("dangerous command".into()),
            ..Default::default()
        };
        assert_eq!(
            FailureMode::classify_with_signals("tool exec failed", &signals),
            FailureMode::GuardianRejected
        );
    }

    #[test]
    fn test_classify_with_signals_sandbox() {
        let signals = FailureSignals {
            sandbox_failed: true,
            ..Default::default()
        };
        assert_eq!(
            FailureMode::classify_with_signals("exec failed", &signals),
            FailureMode::SandboxFailed
        );
    }

    #[test]
    fn test_classify_with_signals_tool_panic() {
        let signals = FailureSignals {
            tool_panic: true,
            ..Default::default()
        };
        assert_eq!(
            FailureMode::classify_with_signals("unknown error", &signals),
            FailureMode::ToolPanic
        );
    }

    #[test]
    fn test_classify_with_signals_user_cancelled() {
        let signals = FailureSignals {
            user_cancelled: true,
            ..Default::default()
        };
        assert_eq!(
            FailureMode::classify_with_signals("whatever", &signals),
            FailureMode::Cancelled
        );
    }

    #[test]
    fn test_classify_with_signals_falls_back_to_string() {
        let signals = FailureSignals::default();
        assert_eq!(
            FailureMode::classify_with_signals("Subagent timed out after 600s", &signals),
            FailureMode::Timeout
        );
        assert_eq!(
            FailureMode::classify_with_signals("completely unrecognized message", &signals),
            FailureMode::Unknown
        );
    }

    #[test]
    fn test_classify_does_not_detect_new_categories_via_string() {
        // D2: string match is degradation; guardian/sandbox/panic not detected.
        assert_eq!(
            FailureMode::classify("guardian rejected the command"),
            FailureMode::Unknown
        );
        // "sandbox execution failed" contains "execut" -> degrades to ToolError.
        assert_eq!(
            FailureMode::classify("sandbox execution failed"),
            FailureMode::ToolError
        );
        // "tool panicked" contains "tool" -> degrades to ToolError.
        assert_eq!(
            FailureMode::classify("tool panicked and aborted"),
            FailureMode::ToolError
        );
    }

    #[test]
    fn test_to_root_cause_mapping() {
        assert_eq!(
            FailureMode::TokenBudgetExceeded.to_root_cause(None),
            FailureRootCause::TokenBudgetExceeded
        );
        assert_eq!(
            FailureMode::Timeout.to_root_cause(None),
            FailureRootCause::Timeout
        );
        assert_eq!(
            FailureMode::Cancelled.to_root_cause(None),
            FailureRootCause::UserCancelled
        );
        assert_eq!(
            FailureMode::ApiError.to_root_cause(None),
            FailureRootCause::ApiError
        );
        assert_eq!(
            FailureMode::ModelUnavailable.to_root_cause(None),
            FailureRootCause::ApiError
        );
        assert_eq!(
            FailureMode::SandboxFailed.to_root_cause(None),
            FailureRootCause::SandboxFailed
        );
        assert_eq!(
            FailureMode::ToolPanic.to_root_cause(None),
            FailureRootCause::ToolPanic
        );
        assert_eq!(
            FailureMode::ToolError.to_root_cause(None),
            FailureRootCause::Unknown
        );
        assert_eq!(
            FailureMode::StuckLoop.to_root_cause(None),
            FailureRootCause::Unknown
        );
        assert_eq!(
            FailureMode::ParseError.to_root_cause(None),
            FailureRootCause::Unknown
        );
        assert_eq!(
            FailureMode::MaxRoundsExceeded.to_root_cause(None),
            FailureRootCause::Unknown
        );
        assert_eq!(
            FailureMode::Unknown.to_root_cause(None),
            FailureRootCause::Unknown
        );

        // GuardianRejected carries a reason when provided.
        match FailureMode::GuardianRejected.to_root_cause(Some("rm -rf")) {
            FailureRootCause::GuardianRejected { reason } => assert_eq!(reason, "rm -rf"),
            other => panic!("expected GuardianRejected, got {:?}", other),
        }
        // Missing reason -> "unspecified".
        match FailureMode::GuardianRejected.to_root_cause(None) {
            FailureRootCause::GuardianRejected { reason } => assert_eq!(reason, "unspecified"),
            other => panic!("expected GuardianRejected, got {:?}", other),
        }
    }

    #[test]
    fn test_new_variants_label_and_severity() {
        assert_eq!(FailureMode::GuardianRejected.label(), "Guardian Rejected");
        assert_eq!(
            FailureMode::SandboxFailed.label(),
            "Sandbox Execution Failed"
        );
        assert_eq!(FailureMode::ToolPanic.label(), "Tool Panic");

        // Guardian/sandbox rejections and tool panics are Critical: they indicate
        // a security-boundary enforcement or an unexpected crash.
        assert_eq!(FailureMode::GuardianRejected.severity(), "Critical");
        assert_eq!(FailureMode::SandboxFailed.severity(), "Critical");
        assert_eq!(FailureMode::ToolPanic.severity(), "Critical");
    }

    #[test]
    fn test_health_perfect() {
        let s = score(1.0, 5.0, 5000.0, &[]);
        assert!(s > 90.0, "perfect should score >90, got {}", s);
    }

    #[test]
    fn test_health_critical() {
        let fm = vec![FailureModeStats {
            mode: FailureMode::Timeout,
            label: "T".into(),
            count: 10,
            percentage: 80.0,
            severity: "Critical".into(),
            recommendation: "".into(),
        }];
        let s = score(0.2, 28.0, 60000.0, &fm);
        assert!(s < 40.0, "critical should score <40, got {}", s);
    }

    #[test]
    fn test_status() {
        assert_eq!(HealthStatus::from_success_rate(0.95), HealthStatus::Healthy);
        assert_eq!(
            HealthStatus::from_success_rate(0.80),
            HealthStatus::Degraded
        );
        assert_eq!(
            HealthStatus::from_success_rate(0.60),
            HealthStatus::Unhealthy
        );
        assert_eq!(
            HealthStatus::from_success_rate(0.30),
            HealthStatus::Critical
        );
    }

    #[test]
    fn test_empty() {
        let a = SubagentHealthAnalyzer {
            store: std::sync::Arc::new(
                SubagentTranscriptStore::open(std::path::Path::new("/tmp/h_empty.db")).unwrap(),
            ),
        };
        let h = a.compute_from_headers(&[], HealthPeriod::AllTime).unwrap();
        assert_eq!(h.total_runs, 0);
        assert_eq!(h.status, HealthStatus::Healthy);
    }

    #[test]
    fn test_mixed() {
        let now = chrono::Utc::now().timestamp_millis();
        let hdrs: Vec<SubagentTranscriptHeader> = vec![
            hdr("completed", None, 5, 8000, now - 10000, now),
            hdr("completed", None, 8, 12000, now - 20000, now - 5000),
            hdr(
                "failed",
                Some("timed out after 600s"),
                15,
                25000,
                now - 30000,
                now - 10000,
            ),
            hdr(
                "failed",
                Some("stuck in loop"),
                12,
                18000,
                now - 40000,
                now - 15000,
            ),
            hdr("completed", None, 3, 5000, now - 50000, now - 40000),
        ];
        let a = SubagentHealthAnalyzer {
            store: std::sync::Arc::new(
                SubagentTranscriptStore::open(std::path::Path::new("/tmp/h_mixed.db")).unwrap(),
            ),
        };
        let h = a
            .compute_from_headers(&hdrs.iter().collect::<Vec<_>>(), HealthPeriod::AllTime)
            .unwrap();
        assert_eq!(h.total_runs, 5);
        assert_eq!(h.completed, 3);
        assert_eq!(h.failed, 2);
        assert!((h.success_rate - 0.6).abs() < 0.01);
        assert_eq!(h.failure_modes.len(), 2);
        assert_eq!(h.status, HealthStatus::Unhealthy);
    }
}

#[cfg(test)]
mod model_unavailable_health_tests {
    use super::*;

    #[test]
    fn classifies_model_unavailable_code() {
        assert_eq!(
            FailureMode::classify("subagent_model_unavailable"),
            FailureMode::ModelUnavailable
        );
    }

    #[test]
    fn classifies_model_unavailable_message() {
        assert_eq!(
            FailureMode::classify("model unavailable: endpoint down"),
            FailureMode::ModelUnavailable
        );
    }

    #[test]
    fn model_unavailable_label() {
        assert_eq!(FailureMode::ModelUnavailable.label(), "Model Unavailable");
    }

    #[test]
    fn model_unavailable_severity_is_critical() {
        assert_eq!(FailureMode::ModelUnavailable.severity(), "Critical");
    }

    #[test]
    fn failure_diagnostic_max_rounds_has_category_reason_suggestion() {
        let diag = FailureMode::MaxRoundsExceeded.failure_diagnostic();
        assert_eq!(diag.category, "max_rounds");
        assert!(diag.reason.contains("max_rounds"));
        assert!(diag.reason.contains("Max Rounds Exceeded"));
        assert!(diag.suggestion.contains("max_rounds"));
    }

    #[test]
    fn failure_diagnostic_timeout_suggestion_uses_current_default() {
        let diag = FailureMode::Timeout.failure_diagnostic();
        assert_eq!(diag.category, "timeout");
        assert!(diag
            .suggestion
            .contains(&format!("{}", crate::config::DEFAULT_SUBAGENT_TIMEOUT_SECS)));
    }

    #[test]
    fn failure_diagnostic_classify_paths_cover_rounds_and_timeout() {
        let rounds = FailureMode::classify("Subagent exceeded maximum rounds").failure_diagnostic();
        assert_eq!(rounds.category, "max_rounds");
        let timeout = FailureMode::classify("Subagent timed out after 100s").failure_diagnostic();
        assert_eq!(timeout.category, "timeout");
        let unknown = FailureMode::classify("something inexplicable").failure_diagnostic();
        assert_eq!(unknown.category, "unknown");
    }
}
