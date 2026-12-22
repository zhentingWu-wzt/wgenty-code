//! Static wiring guard for fix-subagent-result-truncation Task 4.
//!
//! The two `ChildTerminal` construction sites in `src/tools/meta/rlm/pipeline.rs`
//! (execute phase + replan phase) must derive terminal summaries via
//! `SubagentResultMailbox::tiered_summary`, not via a hard 500-char
//! `chars().take(500)` truncation (Completed branch) or a static
//! "sub-task failed" string (Failed branch). The construction points live
//! inside spawned async closures and cannot be reached by a direct unit test,
//! so this test asserts the source-level wiring invariant directly.

#[test]
fn rlm_pipeline_terminal_construction_uses_tiered_summary_not_hard_truncation() {
    let source = include_str!("../src/tools/meta/rlm/pipeline.rs");

    // No remaining hard 500-char truncation anywhere in pipeline.rs.
    assert!(
        !source.contains("chars().take(500)"),
        "src/tools/meta/rlm/pipeline.rs still contains a hard `.chars().take(500)` truncation"
    );

    // The Failed branches must not return static placeholder messages that
    // discard the real error content.
    assert!(
        !source.contains("message: \"sub-task failed\".to_string()"),
        "src/tools/meta/rlm/pipeline.rs still discards the real error with a static \"sub-task failed\" message"
    );
    assert!(
        !source.contains("message: \"replacement sub-task failed\".to_string()"),
        "src/tools/meta/rlm/pipeline.rs still discards the real error with a static \"replacement sub-task failed\" message"
    );

    // Four tiered_summary call sites: two ChildTerminal constructions
    // (execute + replan), each with an Ok summary and an Err message.
    let tiered_calls = source.matches("tiered_summary(").count();
    assert_eq!(
        tiered_calls, 4,
        "expected exactly 4 tiered_summary call sites in src/tools/meta/rlm/pipeline.rs, found {tiered_calls}"
    );
}
