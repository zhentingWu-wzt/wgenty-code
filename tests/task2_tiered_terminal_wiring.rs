//! Static wiring guard for fix-subagent-result-truncation Task 2.
//!
//! The `ChildTerminal` construction sites in the background-spawn closure of
//! `src/tools/meta/task.rs` must derive terminal summaries via
//! `SubagentResultMailbox::tiered_summary`, not via a hard 500-char
//! `chars().take(500)` truncation. The construction point cannot be reached by
//! a direct unit test (it lives inside the spawned closure of the full task
//! tool chain), so this test asserts the source-level wiring invariant
//! directly.

#[test]
fn task_terminal_construction_uses_tiered_summary_not_500_char_truncation() {
    let source = include_str!("../src/tools/meta/task.rs");

    // No remaining hard 500-char truncation anywhere in the main task path.
    assert!(
        !source.contains("chars().take(500)"),
        "src/tools/meta/task.rs still contains a hard `.chars().take(500)` truncation"
    );

    // All three ChildTerminal construction sites must call tiered_summary.
    let tiered_calls = source.matches("tiered_summary(").count();
    assert_eq!(
        tiered_calls, 3,
        "expected exactly 3 tiered_summary call sites in src/tools/meta/task.rs, found {tiered_calls}"
    );
}
