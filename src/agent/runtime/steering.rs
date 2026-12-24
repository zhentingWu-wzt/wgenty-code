//! Steering envelope: the single source of truth for the "user messaged a
//! running agent" wrapper.
//!
//! When the user sends a message while a turn is already running ("send
//! now"), the runtime injects it into the next LLM round wrapped in a
//! `<steered-user-message>` envelope plus a model-facing instruction tail.
//! The wrapper exists for the model; display surfaces (TUI chat, web
//! transcript, subagent focus view) strip it and show only what the user
//! actually typed.
//!
//! Both producers use [`wrap_steered_user_message`]:
//! - main agent: `daemon/run_loop.rs` `SteerInbox`
//! - subagent: `teams/subagent_loop.rs` `SubagentInbox`
//!
//! Both display surfaces use [`strip_steered_user_message`]. Keeping the tag
//! name and the parse logic in one place prevents the historical drift where
//! the two paths used different tag names (`steered-user-message` vs
//! `user-message`) and each renderer hard-coded its own strip.

/// Opening tag for the steering envelope.
pub const STEERED_USER_MESSAGE_TAG: &str = "steered-user-message";

/// Wrap user text in the steering envelope with the model-facing instruction
/// tail. This exact text is what the model sees; renderers strip it.
pub fn wrap_steered_user_message(content: &str) -> String {
    format!(
        "<{tag}>\n{content}\n</{tag}>\n\n\
         The user sent this message while your current turn was running. \
         Treat it as new user input steering this turn and address it in your ongoing work.",
        tag = STEERED_USER_MESSAGE_TAG,
        content = content,
    )
}

/// Strip the steering envelope (and its instruction tail) from an injected
/// user message, returning only what the user actually typed.
///
/// Returns the input unchanged when it is not a steering envelope. An
/// unterminated envelope is returned unchanged (defensive: not produced by
/// [`wrap_steered_user_message`], and we never hide user text we don't
/// recognize).
pub fn strip_steered_user_message(content: &str) -> String {
    let trimmed = content.trim_start();
    let open = format!("<{}>", STEERED_USER_MESSAGE_TAG);
    let close = format!("</{}>", STEERED_USER_MESSAGE_TAG);
    if !trimmed.starts_with(&open) {
        return content.to_string();
    }
    let after_open = &trimmed[open.len()..];
    let Some(end) = after_open.find(&close) else {
        return content.to_string();
    };
    after_open[..end].trim().to_string()
}

/// Whether a message is a steering envelope (used by classifiers that render
/// it as a notice rather than a plain bubble).
pub fn is_steered_user_message(content: &str) -> bool {
    content
        .trim_start()
        .starts_with(&format!("<{}>", STEERED_USER_MESSAGE_TAG))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_wrap_then_strip() {
        let wrapped = wrap_steered_user_message("please also check the tests");
        assert!(is_steered_user_message(&wrapped));
        assert_eq!(
            strip_steered_user_message(&wrapped),
            "please also check the tests"
        );
    }

    #[test]
    fn strip_preserves_multiline_user_text() {
        let wrapped = wrap_steered_user_message("line one\nline two");
        assert_eq!(strip_steered_user_message(&wrapped), "line one\nline two");
    }

    #[test]
    fn strip_leaves_plain_content_untouched() {
        assert_eq!(strip_steered_user_message("hello world"), "hello world");
        // Unterminated envelope: not produced by the wrapper; show as-is.
        assert_eq!(
            strip_steered_user_message("<steered-user-message>\nno closing"),
            "<steered-user-message>\nno closing"
        );
    }

    #[test]
    fn is_steered_only_matches_opening_tag() {
        assert!(is_steered_user_message(
            "<steered-user-message>\nx\n</steered-user-message>"
        ));
        assert!(!is_steered_user_message("hello"));
        assert!(!is_steered_user_message("<child-results>…"));
    }
}
