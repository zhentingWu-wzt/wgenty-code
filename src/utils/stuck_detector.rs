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

        let names = repeated_tool_names(&self.prev_signatures);
        match self.stale_rounds {
            0..=7 => StuckStatus::Ok, // first 7 repeats: legitimate multi-step work
            8..=9 => StuckStatus::Warn(format!(
                "\n\n\u{26A0}\u{FE0F} You have repeated the same tool calls {} times in a row ({}). \
                 Consider a different approach or ask the user for guidance.",
                self.stale_rounds + 1,
                names
            )),
            _ => StuckStatus::Abort(format!(
                "Stuck in loop: repeated identical tool calls {}+ times ({})",
                self.stale_rounds + 1,
                names
            )),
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
fn value_fragment(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => string_fragment(s),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Array(arr) => format!("[len={}]", arr.len()),
        serde_json::Value::Object(_) => "{…}".to_string(),
    }
}

/// Compact, collision-resistant fragment for a string argument value.
///
/// Short strings are kept verbatim (readable in tests and logs). Long strings
/// are hashed instead of prefix-truncated: truncation made two commands that
/// differ only after the 80th char look identical, which surfaced as false
/// "stuck" aborts during exploration-heavy turns. `DefaultHasher` is
/// process-stable, which is all a detector needs (see struct docs).
fn string_fragment(s: &str) -> String {
    if s.len() > 80 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.hash(&mut h);
        format!("hash:{:016x}", h.finish())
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
        // Regression: 80-char prefix truncation made these look identical.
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
        // `stale_rounds` counts consecutive *repeats* (first round = 0), so
        // the 11th identical round is the first one past the `8..=9` Warn band.
        let status = rounds(11, vec![shell(&"y".repeat(200))]);
        match status {
            StuckStatus::Abort(msg) => {
                assert!(msg.contains("Stuck in loop"), "{msg}");
                assert!(msg.contains("run_shell_command"), "names in message: {msg}");
                assert!(msg.contains("11+ times"), "round count in message: {msg}");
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
    fn warn_at_9_abort_at_11_with_names() {
        let calls = vec![call("file_read", r#"{"path":"a"}"#), shell("ls")];
        let mut d = StuckDetector::new();
        let mut saw = Vec::new();
        for _ in 0..11 {
            saw.push(d.record_round(&calls));
        }
        // Rounds are 1-based in the message (`stale_rounds + 1`); the 9th
        // identical round is the first Warn, the 11th the first Abort.
        assert!(matches!(saw[7], StuckStatus::Ok));
        match &saw[8] {
            StuckStatus::Warn(msg) => {
                assert!(msg.contains("9 times"), "{msg}");
                assert!(
                    msg.contains("file_read, run_shell_command"),
                    "deduped ordered names: {msg}"
                );
            }
            other => panic!("round 9 must Warn, got {other:?}"),
        }
        assert!(matches!(saw[9], StuckStatus::Warn(_)));
        match &saw[10] {
            StuckStatus::Abort(msg) => assert!(msg.contains("11+ times"), "{msg}"),
            other => panic!("round 11 must Abort, got {other:?}"),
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
}
