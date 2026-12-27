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

/// Expand %tool%, %input%, and %<variables-key>% in a hook command string.
///
/// `%tool%` and `%input%` are expanded first (unchanged behavior), then each
/// entry of `variables` replaces `%<key>%` with its shell-escaped value.
pub fn expand_hook_variables(
    command: &str,
    tool_name: Option<&str>,
    tool_input: Option<&str>,
    variables: &std::collections::HashMap<String, String>,
) -> String {
    let mut result = command.to_string();
    if let Some(name) = tool_name {
        result = result.replace("%tool%", &shell_escape(name));
    }
    if let Some(input) = tool_input {
        result = result.replace("%input%", &shell_escape(input));
    }
    for (k, v) in variables {
        result = result.replace(&format!("%{}%", k), &shell_escape(v));
    }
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
}
