//! Static wiring guard for the model-fallback terminal summary.
//!
//! `attempt_model_fallback` in `src/teams/subagent_loop.rs` builds the
//! replacement `ChildResult` delivered to the parent through `<child-results>`.
//! Its summary must derive from `SubagentResultMailbox::tiered_summary`, not a
//! hard 500-char `chars().take(500)` truncation. The construction point lives
//! inside an async re-dispatch that needs a live model endpoint, so this test
//! asserts the source-level wiring invariant directly.

#[test]
fn model_fallback_summary_uses_tiered_summary_not_500_char_truncation() {
    let source = include_str!("../src/teams/subagent_loop.rs");

    assert!(
        !source.contains("chars().take(500)"),
        "src/teams/subagent_loop.rs still contains a hard `.chars().take(500)` truncation"
    );

    let tiered_calls = source.matches("tiered_summary(").count();
    assert_eq!(
        tiered_calls, 1,
        "expected exactly 1 tiered_summary call site in src/teams/subagent_loop.rs, found {tiered_calls}"
    );
}
