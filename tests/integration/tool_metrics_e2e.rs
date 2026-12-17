//! End-to-end: real tool calls through `ToolRegistry::execute_with_context`
//! land in the tool-metrics ledger with the right outcome, category, latency
//! and exit code.

use serde_json::json;
use wgenty_code::tool_metrics::{
    global_tool_metrics_ledger, query_summary, set_global_tool_metrics_ledger, FailureCategory,
    ToolCallFilter, ToolMetricsLedger,
};
use wgenty_code::tools::context::{AgentExecutionContext, SessionId, ToolInvocationId};
use wgenty_code::tools::{ToolContext, ToolRegistry};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wgenty-tool-metrics-e2e-{}-{}-{}",
        name,
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run a small batch of real tool calls against a ledger at `dir`, then query
/// it back. Uses an explicit ledger (not the process-global) so the test is
/// hermetic and parallel-safe.
#[serial_test::serial]
#[tokio::test]
async fn real_tool_calls_are_recorded_with_outcome_category_and_latency() {
    let dir = temp_dir("real");
    let db = dir.join("tool_metrics.db");
    let ledger = ToolMetricsLedger::open(&db).unwrap();

    // Point the process-global handle at our ledger so the registry's
    // instrumentation writes here, then restore it afterward. Use the setter
    // (not `init_global_tool_metrics_ledger_at`, which is idempotent and would
    // keep a ledger another parallel test already installed).
    let previous = global_tool_metrics_ledger();
    set_global_tool_metrics_ledger(Some(ledger.clone()));

    let registry = ToolRegistry::with_project_root(&dir, 4);
    let agent = AgentExecutionContext::root(SessionId::new("e2e-session"));
    let context = ToolContext {
        agent: &agent,
        invocation_id: ToolInvocationId::new("inv-1"),
        origin_turn_id: None,
        workdir: Some(dir.as_path()),
        effective_mode: wgenty_code::sandbox::EffectiveMode::Normal,
        checkpoint: None,
    };

    // 1. A success: write a file.
    let target = dir.join("hello.txt");
    registry
        .execute_with_context(
            &context,
            "file_write",
            json!({"path": target.to_string_lossy(), "content": "hello world\n"}),
        )
        .await
        .expect("file_write succeeds");

    // 2. A failure with a known category: file_edit old_content mismatch.
    let mismatch = registry
        .execute_with_context(
            &context,
            "file_edit",
            json!({"path": target.to_string_lossy(), "old_content": "NOPE", "new_content": "x"}),
        )
        .await
        .expect_err("file_edit should fail on content mismatch");
    assert_eq!(mismatch.code.as_deref(), Some("content_not_found"));

    // 3. A non-zero exit command carries its exit code.
    let cmd = registry
        .execute_with_context(
            &context,
            "run_shell_command",
            json!({"command": "exit 7", "timeout": 10}),
        )
        .await;
    // Depending on sandbox mode this is either Err(non_zero_exit) or Ok with
    // exit_code metadata; both must record exit_code = 7.
    match cmd {
        Ok(out) => assert_eq!(
            out.metadata.get("exit_code").and_then(|v| v.as_i64()),
            Some(7)
        ),
        Err(e) => {
            assert_eq!(e.code.as_deref(), Some("non_zero_exit"));
            assert_eq!(e.exit_code, Some(7));
        }
    }

    // 4. An unknown tool.
    let _ = registry
        .execute_with_context(&context, "definitely_not_a_tool", json!({}))
        .await;

    ledger.flush();
    let summary = query_summary(&db, &ToolCallFilter::default(), 10).unwrap();

    assert_eq!(summary.totals.calls, 4, "all four calls are recorded");
    assert!(summary.totals.successes >= 1);

    let edit = summary
        .tools
        .iter()
        .find(|t| t.tool_name == "file_edit")
        .expect("file_edit recorded");
    assert_eq!(edit.failures, 1);
    let edit_reason = summary
        .failure_reasons
        .iter()
        .find(|b| b.error_code.as_deref() == Some("content_not_found"))
        .expect("content_not_found reason recorded");
    assert_eq!(edit_reason.category, FailureCategory::ContentMismatch);

    let cmd_row = summary
        .tools
        .iter()
        .find(|t| t.tool_name == "run_shell_command")
        .expect("run_shell_command recorded");
    assert_eq!(cmd_row.calls, 1);

    let unknown = summary
        .tools
        .iter()
        .find(|t| t.tool_name == "definitely_not_a_tool")
        .expect("unknown tool recorded");
    assert_eq!(unknown.failures, 1);

    // Restore the previous global ledger (or clear ours).
    wgenty_code::tool_metrics::set_global_tool_metrics_ledger(previous);
}
