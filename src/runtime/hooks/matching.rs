use super::types::HookEvent;

/// Check if a hook's matcher matches the given tool name or event.
///
/// - `None` / `""` → matches all
/// - `"ToolA|ToolB"` → matches if tool_name equals any pipe-separated part
/// - For Notification events, the matcher is compared against a notification subtype
pub fn matches_matcher(
    matcher: &Option<String>,
    event: &HookEvent,
    tool_name: Option<&str>,
    notification_subtype: Option<&str>,
) -> bool {
    let pattern_str = match matcher {
        None => return true,
        Some(s) if s.is_empty() => return true,
        Some(s) => s.as_str(),
    };

    // Pipe-separated: try each part
    for part in pattern_str.split('|') {
        let part = part.trim();
        if part.is_empty() {
            return true;
        }
        if *event == HookEvent::Notification {
            if let Some(sub) = notification_subtype {
                if part == sub {
                    return true;
                }
            }
        } else if let Some(name) = tool_name {
            if part == name {
                return true;
            }
        }
    }
    false
}

/// Expand `%tool%`, `%input%`, and `%<variables-key>%` in a hook command string.
///
/// Scan the original command exactly once. Replacement values are appended
/// verbatim (after shell escaping) and are never scanned again, so a literal
/// `%key%` inside tool input or a variable cannot trigger recursive expansion.
pub fn expand_hook_variables(
    command: &str,
    tool_name: Option<&str>,
    tool_input: Option<&str>,
    variables: &std::collections::HashMap<String, String>,
) -> String {
    let mut result = String::with_capacity(command.len());
    let mut rest = command;
    while let Some(open) = rest.find('%') {
        result.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('%') else {
            result.push_str(&rest[open..]);
            return result;
        };
        let key = &after_open[..close];
        let replacement = match key {
            "tool" => tool_name.map(shell_escape),
            "input" => tool_input.map(shell_escape),
            _ => variables.get(key).map(|value| shell_escape(value)),
        };
        if let Some(replacement) = replacement {
            result.push_str(&replacement);
        } else {
            // Missing optional values and unknown keys retain their original
            // token, matching the pre-existing placeholder behavior.
            result.push_str(&rest[..open + close + 2]);
        }
        rest = &after_open[close + 1..];
    }
    result.push_str(rest);
    result
}

/// Shell-escape a string by wrapping in single quotes and escaping internal quotes.
pub(super) fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn expands_variables_keys_with_shell_escape() {
        let mut vars = HashMap::new();
        vars.insert("stop_reason".into(), "error".into());
        vars.insert("session_id".into(), "sess-1".into());
        let out = expand_hook_variables("echo %stop_reason% %session_id%", None, None, &vars);
        assert_eq!(
            out,
            format!("echo {} {}", shell_escape("error"), shell_escape("sess-1"))
        );
    }

    #[test]
    fn tool_and_input_expansion_unchanged() {
        let vars = HashMap::new();
        let out = expand_hook_variables(
            "run %tool% %input%",
            Some("file_write"),
            Some("a\"b"),
            &vars,
        );
        assert!(out.contains(&shell_escape("file_write")));
        assert!(out.contains(&shell_escape("a\"b")));
    }

    #[test]
    fn replacement_values_are_not_expanded_recursively() {
        let mut vars = HashMap::new();
        vars.insert("event".into(), "Stop".into());
        vars.insert("session_id".into(), "sess-secret".into());
        vars.insert("note".into(), "literal %session_id%".into());

        let out = expand_hook_variables("run %input% %note%", None, Some("literal %event%"), &vars);

        assert_eq!(
            out,
            format!(
                "run {} {}",
                shell_escape("literal %event%"),
                shell_escape("literal %session_id%")
            )
        );
    }

    #[test]
    fn expansion_is_independent_of_variable_insertion_order() {
        let mut first = HashMap::new();
        first.insert("first".into(), "%second%".into());
        first.insert("second".into(), "%first%".into());
        let mut second = HashMap::new();
        second.insert("second".into(), "%first%".into());
        second.insert("first".into(), "%second%".into());

        let expected = format!(
            "echo {} {}",
            shell_escape("%second%"),
            shell_escape("%first%")
        );
        assert_eq!(
            expand_hook_variables("echo %first% %second%", None, None, &first),
            expected
        );
        assert_eq!(
            expand_hook_variables("echo %first% %second%", None, None, &second),
            expected
        );
    }
}
