//! Static wiring guard for fix-subagent-result-truncation Task 3.
//!
//! The `ChildTerminal` construction sites in the `task()` closure of
//! `src/tools/meta/run_script.rs` must derive terminal summaries via
//! `SubagentResultMailbox::tiered_summary`, not via a hard 500-char
//! `chars().take(500)` truncation. The construction point cannot be reached by
//! a direct unit test (it lives inside a Rhai-registered closure), so this
//! test asserts the source-level wiring invariant directly.

#[test]
fn run_script_terminal_construction_uses_tiered_summary_not_500_char_truncation() {
    let source = include_str!("../src/tools/meta/run_script.rs");

    // No remaining hard 500-char truncation anywhere in run_script.rs.
    assert!(
        !source.contains("chars().take(500)"),
        "src/tools/meta/run_script.rs still contains a hard `.chars().take(500)` truncation"
    );

    // Both ChildTerminal construction sites (Completed summary, Failed
    // message) must call tiered_summary.
    let tiered_calls = source.matches("tiered_summary(").count();
    assert_eq!(
        tiered_calls, 2,
        "expected exactly 2 tiered_summary call sites in src/tools/meta/run_script.rs, found {tiered_calls}"
    );
}
