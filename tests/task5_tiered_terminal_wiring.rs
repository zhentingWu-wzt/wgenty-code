//! Static wiring guard for fix-subagent-result-truncation Task 5.
//!
//! The `Ok(text)` summary site in `save_minimal_transcript`
//! (`src/tools/meta/task/transcript.rs`) must derive the persisted summary via
//! `SubagentResultMailbox::tiered_summary`, not via a hard 500-char
//! `chars().take(500)` truncation. The function is `pub(crate)` and writes to a
//! real sqlite transcript store, so the construction-site wiring invariant is
//! asserted at the source level (mirroring the task2/task3/task4 guard tests);
//! the behavioral semantics of `tiered_summary` are covered by Task 1's unit
//! tests in `subagent_mailbox.rs`.

#[test]
fn transcript_minimal_summary_uses_tiered_summary_not_500_char_truncation() {
    let source = include_str!("../src/tools/meta/task/transcript.rs");

    // No remaining hard 500-char truncation anywhere in transcript.rs.
    assert!(
        !source.contains("chars().take(500)"),
        "src/tools/meta/task/transcript.rs still contains a hard `.chars().take(500)` truncation"
    );

    // The save_minimal_transcript summary site must call tiered_summary.
    let tiered_calls = source.matches("tiered_summary(").count();
    assert_eq!(
        tiered_calls, 1,
        "expected exactly 1 tiered_summary call site in src/tools/meta/task/transcript.rs, found {tiered_calls}"
    );
}
