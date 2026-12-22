//! End-to-end delivery tests for fix-subagent-result-truncation Task 6.
//!
//! Covers the delivery chain from `SubagentResultMailbox::tiered_summary`
//! through `AgentCoordinator::sanitize_child_result` and
//! `format_child_result_batch` (the `<child-results>` payload delivered to
//! the parent agent). Exercises the three tiers plus the sanitize boundary.

use wgenty_code::agent::coordinator::{AgentCoordinator, ChildTerminalStatus};
use wgenty_code::teams::subagent_loop::format_child_result_batch;
use wgenty_code::teams::subagent_mailbox::{
    SubagentResultMailbox, MAX_FULL_INLINE_LEN, MAX_INLINE_RESULT_LEN, SUMMARY_HEAD_LEN,
};
use wgenty_code::tools::context::AgentId;

fn temp_mailbox(label: &str) -> SubagentResultMailbox {
    SubagentResultMailbox::new(std::env::temp_dir().join(label))
}

/// The exact regression this change fixes: a final reply longer than the old
/// 500-char cap but within the inline threshold must reach the parent agent
/// verbatim through the sanitize boundary.
#[test]
fn report_between_500_and_4000_chars_is_delivered_verbatim() {
    let content = "r".repeat(3000);
    assert!(content.chars().count() > 500);
    assert!(content.chars().count() <= MAX_INLINE_RESULT_LEN);

    let mailbox = temp_mailbox("wgenty_test_e2e_inline_verbatim");
    let summary = mailbox.tiered_summary("explore", "desc", "session1", &content);

    let result = AgentCoordinator::sanitize_child_result(
        AgentId::new("child-1"),
        ChildTerminalStatus::Completed,
        &summary,
        None,
        None,
    );

    assert_eq!(
        result.summary, content,
        "≤4000 reply must be delivered verbatim"
    );
    assert_eq!(result.summary.chars().count(), 3000);

    let batch = format_child_result_batch(&[result]);
    assert!(batch.contains("<child-results>"));
    assert!(
        batch.contains(&content),
        "batch payload must carry the full reply"
    );
}

/// Known design boundary (D5): the `Offloaded` tier returns full inline text
/// with a disk copy but NO marker. The downstream `sanitize_child_result`
/// boundary still caps the delivered summary at `MAX_INLINE_RESULT_LEN`
/// (4000), so the 4000-8000 range arrives as a 4000-char prefix and the full
/// text is recoverable only from the disk copy.
#[test]
fn offloaded_tier_is_capped_at_sanitize_boundary() {
    let content = "o".repeat(6000);

    let mailbox = temp_mailbox("wgenty_test_e2e_offloaded_cap");
    let summary = mailbox.tiered_summary("explore", "desc", "session1", &content);

    // tiered_summary itself returns the full 6000 chars (no marker).
    assert_eq!(summary.chars().count(), MAX_FULL_INLINE_LEN - 2000);
    assert!(
        !summary.contains("truncated at"),
        "Offloaded tier has no marker"
    );

    let result = AgentCoordinator::sanitize_child_result(
        AgentId::new("child-2"),
        ChildTerminalStatus::Completed,
        &summary,
        None,
        None,
    );
    assert_eq!(
        result.summary.chars().count(),
        MAX_INLINE_RESULT_LEN,
        "sanitize boundary caps inline summary at MAX_INLINE_RESULT_LEN"
    );
}

/// A very large reply (>8000 chars) arrives as a 1500-char head plus an
/// explicit marker naming the disk file; the persisted file contains the full
/// reply, and the summary passes through sanitize untouched.
#[test]
fn report_over_8000_chars_has_head_marker_and_readable_disk_copy() {
    let content = "g".repeat(9000);

    let mailbox = temp_mailbox("wgenty_test_e2e_over_8000");
    let summary = mailbox.tiered_summary("explore", "desc", "session1", &content);

    let expected_head: String = "g".repeat(SUMMARY_HEAD_LEN);
    assert!(
        summary.starts_with(&expected_head),
        "summary must open with the head"
    );
    assert!(
        summary.contains("…[truncated at 9000 chars — full result at "),
        "summary must carry the explicit truncation marker"
    );
    assert!(summary.contains("; read with file_read]"));

    // The marker's path must resolve to a file containing the full reply.
    let marker_start = summary.find("full result at ").unwrap() + "full result at ".len();
    let marker_end = summary[marker_start..].find(';').unwrap() + marker_start;
    let path = &summary[marker_start..marker_end];
    let on_disk = std::fs::read_to_string(path).expect("marker path must be readable");
    assert!(
        on_disk.contains(&content),
        "persisted file must hold the full >8000 reply"
    );

    let result = AgentCoordinator::sanitize_child_result(
        AgentId::new("child-3"),
        ChildTerminalStatus::Completed,
        &summary,
        None,
        None,
    );
    assert_eq!(
        result.summary, summary,
        "Summarized tier must pass through sanitize untouched"
    );
    assert!(result.summary.len() <= MAX_INLINE_RESULT_LEN);

    let batch = format_child_result_batch(&[result]);
    assert!(batch.contains("truncated at 9000 chars"));
    assert!(batch.contains("read with file_read"));
}
