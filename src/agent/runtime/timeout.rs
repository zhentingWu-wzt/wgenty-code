//! Tool-call timeout policy shared by every agent loop path.

use std::cmp;
use std::time::Duration;

/// Resolve the timeout for a tool call based on its name and arguments.
///
/// | tool                         | timeout                                              |
/// |------------------------------|------------------------------------------------------|
/// | `task` / `delegate`          | `subagent_timeout_secs + 120s` buffer                |
/// | `run_shell_command`            | `max(args.timeout + 30, 120)` where timeout defaults to 60 |
/// | `start_shell_session`               | `max(args.yield_time_ms/1000 + 30, 60)` where yield defaults to 1000ms |
/// | all other tools              | 120s                                                 |
///
/// `subagent_timeout_secs` must always be > the subagent's own loop timeout
/// so the subagent reports its own timeout before the parent cuts the connection.
pub fn resolve_tool_timeout(
    tool_name: &str,
    args: &serde_json::Value,
    subagent_timeout_secs: u64,
) -> Duration {
    match tool_name {
        "task" | "delegate" => Duration::from_secs(subagent_timeout_secs.saturating_add(120)),
        "run_shell_command" => Duration::from_secs(run_shell_command_limit_secs(
            args.get("timeout").and_then(|v| v.as_u64()),
        )),
        "start_shell_session" => {
            // start_shell_session is a session-style tool: execute() returns after at
            // most yield_time_ms (read_incremental polls until the command
            // finishes or yield elapses). The tool timeout must cover that
            // yield plus a buffer, otherwise a large yield_time_ms would be
            // truncated by the outer tokio::time::timeout.
            let yield_ms = args
                .get("yield_time_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(1000);
            let yield_secs = yield_ms / 1000;
            Duration::from_secs(cmp::max(yield_secs + 30, 60))
        }
        _ => Duration::from_secs(120),
    }
}

/// Effective wall-clock limit for `run_shell_command`, shared by the tool's
/// own execution timeout and the outer agent-loop tool-call timeout.
///
/// The caller's timeout defaults to 120s; the effective limit adds a 30s
/// buffer and is never below 120s. Keeping both layers on the same formula
/// prevents the tool from cutting a call off before the outer limit.
pub fn run_shell_command_limit_secs(user_timeout: Option<u64>) -> u64 {
    match user_timeout {
        Some(secs) => secs.saturating_add(30).max(120),
        None => 120,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn test_timeout_task() {
        let args = json!({});
        // subagent_timeout_secs = default 1800 → 1800 + 120 = 1920
        assert_eq!(
            resolve_tool_timeout("task", &args, 1800),
            Duration::from_secs(1920)
        );
    }

    #[test]
    fn test_timeout_delegate() {
        let args = json!({});
        assert_eq!(
            resolve_tool_timeout("delegate", &args, 1800),
            Duration::from_secs(1920)
        );
    }

    #[test]
    fn test_timeout_task_with_custom_subagent_timeout() {
        let args = json!({});
        // subagent_timeout_secs = 600 → 600 + 120 = 720
        assert_eq!(
            resolve_tool_timeout("task", &args, 600),
            Duration::from_secs(720)
        );
    }

    #[test]
    fn test_timeout_run_shell_command_with_default_timeout() {
        // No timeout in args → defaults to 60 → max(60+30, 120) = 120
        // subagent_timeout_secs is irrelevant for run_shell_command, use 1800
        let args = json!({"command": "echo hello"});
        assert_eq!(
            resolve_tool_timeout("run_shell_command", &args, 1800),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn test_timeout_run_shell_command_with_custom_timeout_under_min() {
        // timeout=30 → max(30+30, 120) = 120
        let args = json!({"command": "echo hello", "timeout": 30});
        assert_eq!(
            resolve_tool_timeout("run_shell_command", &args, 1800),
            Duration::from_secs(120)
        );
    }

    #[test]
    fn run_shell_command_limit_defaults_to_120() {
        assert_eq!(run_shell_command_limit_secs(None), 120);
        assert_eq!(run_shell_command_limit_secs(Some(0)), 120);
        assert_eq!(run_shell_command_limit_secs(Some(30)), 120);
        assert_eq!(run_shell_command_limit_secs(Some(200)), 230);
    }

    #[test]
    fn test_timeout_run_shell_command_with_large_timeout() {
        // timeout=200 → max(200+30, 120) = 230
        let args = json!({"command": "echo hello", "timeout": 200});
        assert_eq!(
            resolve_tool_timeout("run_shell_command", &args, 1800),
            Duration::from_secs(230)
        );
    }

    #[test]
    fn test_timeout_start_shell_session_default_yield() {
        // No yield_time_ms -> defaults to 1000ms -> max(1 + 30, 60) = 60
        let args = json!({"command": "echo hello"});
        assert_eq!(
            resolve_tool_timeout("start_shell_session", &args, 1800),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn test_timeout_start_shell_session_large_yield() {
        // yield_time_ms=120000 -> max(120 + 30, 60) = 150 (not truncated)
        let args = json!({"command": "echo hello", "yield_time_ms": 120000});
        assert_eq!(
            resolve_tool_timeout("start_shell_session", &args, 1800),
            Duration::from_secs(150)
        );
    }

    #[test]
    fn test_timeout_other_tool() {
        let args = json!({});
        assert_eq!(
            resolve_tool_timeout("Bash", &args, 1800),
            Duration::from_secs(120)
        );
        assert_eq!(
            resolve_tool_timeout("Read", &args, 1800),
            Duration::from_secs(120)
        );
        assert_eq!(
            resolve_tool_timeout("WebSearch", &args, 1800),
            Duration::from_secs(120)
        );
    }
}
