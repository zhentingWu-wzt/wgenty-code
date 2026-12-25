//! Shared stuck detector — reused by both the main agent loop and subagent loop.
//!
//! Tracks consecutive tool-call patterns to detect when an LLM is stuck
//! repeating identical operations without making progress.

/// Tracks consecutive tool-call patterns to detect when the LLM is stuck
/// repeating identical operations without making progress.
///
/// Signatures live only inside one detector instance (compared across
/// adjacent rounds, never persisted), so process-stable hashing is enough.
pub struct StuckDetector {
    prev_signatures: Vec<(String, String)>,
    stale_rounds: usize,
}

impl Default for StuckDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl StuckDetector {
    pub fn new() -> Self {
        Self {
            prev_signatures: Vec::new(),
            stale_rounds: 0,
        }
    }

    /// Record a round of tool calls. Returns:
    /// - `StuckStatus::Ok` on first 7 occurrences (legitimate multi-step operations)
    /// - `StuckStatus::Warn(msg)` on 8th-9th repeat (warning to inject into tool results)
    /// - `StuckStatus::Abort(msg)` on 10th+ repeat (agent is genuinely stuck)
    pub fn record_round(&mut self, tool_calls: &[crate::api::ToolCall]) -> StuckStatus {
        let signatures: Vec<(String, String)> = tool_calls
            .iter()
            .map(|tc| {
                let sig = args_signature(&tc.function.arguments);
                (tc.function.name.clone(), sig)
            })
            .collect();

        if signatures == self.prev_signatures && !signatures.is_empty() {
            self.stale_rounds += 1;
        } else {
            self.stale_rounds = 0;
        }
        self.prev_signatures = signatures;

        // `stale_rounds` counts how many times this exact signature vector has
        // been seen *again* (the first occurrence scores 0), so it is exactly
        // the number of repeats the message should report.
        match self.stale_rounds {
            0..=7 => StuckStatus::Ok, // first 7 repeats: legitimate multi-step work
            8..=9 => {
                let names = repeated_tool_names(&self.prev_signatures);
                StuckStatus::Warn(format!(
                    "\n\n\u{26A0}\u{FE0F} You have repeated the same tool calls {} times in a row ({}). \
                     Consider a different approach or ask the user for guidance.",
                    self.stale_rounds, names
                ))
            }
            _ => {
                let names = repeated_tool_names(&self.prev_signatures);
                StuckStatus::Abort(format!(
                    "Stuck in loop: repeated identical tool calls {}+ times ({})",
                    self.stale_rounds, names
                ))
            }
        }
    }
}

/// Deduplicated tool names from a signature vector, in first-seen order.
fn repeated_tool_names(signatures: &[(String, String)]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for (name, _) in signatures {
        if !names.contains(&name.as_str()) {
            names.push(name);
        }
    }
    names.join(", ")
}

#[derive(Debug)]
pub enum StuckStatus {
    Ok,
    Warn(String),
    Abort(String),
}

/// Build a stable signature from tool arguments including both keys and values,
/// so that calls with different parameter values produce different signatures.
fn args_signature(args_json: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(args_json) {
        if let Some(obj) = v.as_object() {
            let mut pairs: Vec<(&str, String)> = obj
                .iter()
                .map(|(k, val)| (k.as_str(), value_fragment(val)))
                .collect();
            pairs.sort_by_key(|(k, _)| *k);
            return pairs
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>()
                .join(",");
        }
    }
    String::new()
}

/// Extract a short string representation of a JSON value for signature use.
///
/// Arrays and objects are serialized and then treated like any other string
/// value (verbatim when short, hashed when long). Previously they collapsed
/// to `[len=N]` / `{…}`, so two rounds with different-but-equal-length arrays
/// looked identical — the same false-positive class as the string prefix bug.
fn value_fragment(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => string_fragment(s),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            string_fragment(&v.to_string())
        }
    }
}

/// Compact, collision-resistant fragment for a string argument value.
///
/// Short strings are kept verbatim (readable in tests and logs). Long strings
/// are hashed instead of prefix-truncated: truncation made two commands that
/// differ only after the 80th byte look identical, which surfaced as false
/// "stuck" aborts during exploration-heavy turns. `DefaultHasher` is
/// process-stable, which is all a detector needs (see struct docs). The hash
/// fragment carries the input length so it can never equal a verbatim short
/// value and two long values must match in both length and hash.
fn string_fragment(s: &str) -> String {
    if s.len() > 80 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.hash(&mut h);
        format!("hash:{}:{:016x}", s.len(), h.finish())
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ToolCall, ToolCallFunction};

    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: "c".to_string(),
            r#type: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: arguments.to_string(),
            },
        }
    }

    fn rounds(n: usize, calls: Vec<ToolCall>) -> StuckStatus {
        let mut d = StuckDetector::new();
        let mut last = StuckStatus::Ok;
        for _ in 0..n {
            last = d.record_round(&calls);
        }
        last
    }

    fn shell(command: &str) -> ToolCall {
        call(
            "run_shell_command",
            &serde_json::json!({ "command": command }).to_string(),
        )
    }

    #[test]
    fn long_commands_differing_after_80_chars_are_not_stuck() {
        // Regression: 80-byte prefix truncation made these look identical.
        let prefix = "x".repeat(100);
        let mut d = StuckDetector::new();
        for i in 0..12 {
            let status = d.record_round(&[shell(&format!("{prefix}-{i}"))]);
            assert!(
                matches!(status, StuckStatus::Ok),
                "distinct commands must never be flagged (round {i})"
            );
        }
    }

    #[test]
    fn identical_long_commands_still_abort() {
        // 11 calls = 10 repeats: the first call scores 0, each identical one adds 1.
        let status = rounds(11, vec![shell(&"y".repeat(200))]);
        match status {
            StuckStatus::Abort(msg) => {
                assert!(msg.contains("Stuck in loop"), "{msg}");
                assert!(msg.contains("run_shell_command"), "names in message: {msg}");
                assert!(msg.contains("10+ times"), "repeat count in message: {msg}");
            }
            other => panic!("expected Abort, got {other:?}"),
        }
    }

    #[test]
    fn short_args_keep_verbatim_signature_and_abort_semantics() {
        // Mirrors loop_tests::stuck_detector_aborts_on_repeat (file_read {"path":"a"}).
        let status = rounds(11, vec![call("file_read", r#"{"path":"a"}"#)]);
        assert!(matches!(status, StuckStatus::Abort(_)));
        // Distinct short args are still distinct.
        let mut d = StuckDetector::new();
        for p in ["a", "b", "c"] {
            let s = d.record_round(&[call("file_read", &format!(r#"{{"path":"{p}"}}"#))]);
            assert!(matches!(s, StuckStatus::Ok));
        }
    }

    #[test]
    fn warn_at_8_abort_at_10_with_names() {
        let calls = vec![call("file_read", r#"{"path":"a"}"#), shell("ls")];
        let mut d = StuckDetector::new();
        let mut saw = Vec::new();
        for _ in 0..11 {
            saw.push(d.record_round(&calls));
        }
        // calls 1..=8 -> stale 0..=7 -> Ok
        assert!(matches!(saw[7], StuckStatus::Ok));
        // call 9 -> stale 8 -> Warn
        match &saw[8] {
            StuckStatus::Warn(msg) => {
                assert!(msg.contains("8 times"), "{msg}");
                assert!(
                    msg.contains("file_read, run_shell_command"),
                    "deduped ordered names: {msg}"
                );
            }
            other => panic!("9th call must Warn, got {other:?}"),
        }
        assert!(matches!(saw[9], StuckStatus::Warn(_)));
        // call 11 -> stale 10 -> Abort
        match &saw[10] {
            StuckStatus::Abort(msg) => assert!(msg.contains("10+ times"), "{msg}"),
            other => panic!("11th call must Abort, got {other:?}"),
        }
    }

    #[test]
    fn any_change_resets_the_counter() {
        let mut d = StuckDetector::new();
        for _ in 0..9 {
            d.record_round(&[call("file_read", r#"{"path":"a"}"#)]);
        }
        assert!(matches!(
            d.record_round(&[call("file_read", r#"{"path":"b"}"#)]),
            StuckStatus::Ok
        ));
        assert!(matches!(
            d.record_round(&[call("file_read", r#"{"path":"a"}"#)]),
            StuckStatus::Ok
        ));
    }

    #[test]
    fn multibyte_strings_sharing_an_80_byte_prefix_stay_distinct() {
        // 40 CJK chars = 120 bytes: exceeds the threshold and would have been
        // truncated to the same 80-char prefix by the old code.
        let prefix = "内".repeat(40);
        let mut d = StuckDetector::new();
        for suffix in ["甲", "乙", "丙"] {
            let status = d.record_round(&[shell(&format!("{prefix}{suffix}"))]);
            assert!(
                matches!(status, StuckStatus::Ok),
                "suffix {suffix} must be distinct"
            );
        }
    }

    #[test]
    fn arrays_with_different_content_but_equal_length_are_distinct() {
        // Old code collapsed both to "[len=2]".
        let a = call("grep", r#"{"pattern":"x","include":["a.rs","b.rs"]}"#);
        let b = call("grep", r#"{"pattern":"x","include":["c.rs","d.rs"]}"#);
        let mut d = StuckDetector::new();
        assert!(matches!(
            d.record_round(std::slice::from_ref(&a)),
            StuckStatus::Ok
        ));
        assert!(matches!(
            d.record_round(std::slice::from_ref(&b)),
            StuckStatus::Ok
        ));
        // Identical arrays still repeat.
        assert!(matches!(
            d.record_round(std::slice::from_ref(&b)),
            StuckStatus::Ok
        ));
        assert_eq!(d.stale_rounds, 1);
    }

    #[test]
    fn string_fragment_threshold_is_80_bytes() {
        assert_eq!(
            string_fragment(&"a".repeat(80)),
            "a".repeat(80),
            "80 bytes stay verbatim"
        );
        let hashed = string_fragment(&"a".repeat(81));
        assert!(
            hashed.starts_with("hash:81:"),
            "81 bytes hash with length prefix: {hashed}"
        );
        // A verbatim value can never equal a hashed one, even if it spells like one.
        let fake = format!("hash:81:{}", "0".repeat(16));
        assert_eq!(
            string_fragment(&fake),
            fake,
            "short lookalike stays verbatim"
        );
        assert_ne!(string_fragment(&fake), hashed);
    }
}
