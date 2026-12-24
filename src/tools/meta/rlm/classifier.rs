//! LLM-based judgment-density classifier — the fallback for borderline
//! judgment-density scores (`task::heuristic::judgment_score`).
//!
//! When `task::heuristic::judgment_score` returns a borderline judgment-density
//! score, the router may invoke [`classify_complexity`] for a sharper
//! assessment. The call uses the small model (cost-efficient), sends a minimal
//! prompt, and parses a single `{"score": 0.0-1.0}` JSON response. Any failure
//! returns `Err` so the caller falls back to the session's current model
//! (there is no implicit `Medium`).
//!
//! The scale is about judgment, not shape: its two ends are "execute an
//! already-decided plan" (0.0) and "compare approaches and live with
//! trade-offs" (1.0), matching `task::heuristic::judgment_score` so the score
//! stays comparable to the heuristic.
//!
//! [`classify_complexity`]: classify_complexity

use crate::api::{ApiClient, ChatMessage};
use crate::tools::meta::rlm::pipeline::extract_json;

/// Build the (system, user) prompt pair. Extracted for testability.
fn build_prompts(snippet: &str) -> (String, String) {
    let sys =
        "You are a task classifier for an AI coding agent. Given a task prompt, output ONLY a \
               JSON object with a single field \"score\" in [0.0, 1.0], where 0.0 = executing an \
               already-decided plan with no choices to make (apply given steps, run commands, \
               mechanical edits) and 1.0 = work that requires comparing approaches and living with \
               the trade-offs (design decisions, interface choices, compatibility or security \
               trade-offs). Judge the degree of judgment the task demands — not how many steps or \
               files it touches. No explanation, no markdown.";
    let user = format!("Rate how much judgment this task requires:\n\n{snippet}\n\nJSON:");
    (sys.to_string(), user)
}

/// Ask the model to score the task's judgment density in `[0.0, 1.0]`.
///
/// Designed to be cheap: one short exchange, no tools, small model. The prompt
/// is explicit about the scale — 0.0 = executing an already-decided plan,
/// 1.0 = comparing approaches and living with the trade-offs — so the score is
/// comparable to the heuristic `task::heuristic::judgment_score`.
pub async fn classify_complexity(client: &ApiClient, prompt: &str) -> Result<f64, String> {
    // Truncate very long prompts so the classification call stays small. The
    // first ~2000 chars carry enough signal for a judgment-density assessment.
    let snippet: String = prompt.chars().take(2000).collect();

    let (sys, user) = build_prompts(&snippet);

    let messages = vec![ChatMessage::system(&sys), ChatMessage::user(&user)];

    let response = client.chat(messages, None).await.map_err(|e| {
        tracing::debug!(target: "routing", error = %e, "complexity classifier API call failed");
        format!("complexity classifier call failed: {e}")
    })?;

    let content = response
        .choices
        .first()
        .and_then(|c| c.message.content.as_deref())
        .unwrap_or("");

    let json_str = extract_json(content);
    let parsed: serde_json::Value = serde_json::from_str(&json_str).map_err(|e| {
        tracing::debug!(
            target: "routing",
            parse_error = %e,
            raw = %content,
            "complexity classifier returned non-JSON"
        );
        format!("complexity classifier parse failed: {e}")
    })?;

    let score = parsed
        .get("score")
        .and_then(|v| v.as_f64())
        .ok_or_else(|| "complexity classifier: missing 'score' field".to_string())?;

    // Clamp to [0, 1] — models occasionally emit slight overshoots.
    Ok(score.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    #[test]
    fn prompt_describes_judgment_density_not_step_count() {
        let (sys, _user) = super::build_prompts("anything");
        let s = sys.to_lowercase();
        assert!(
            s.contains("judgment"),
            "system prompt must mention judgment: {sys}"
        );
        assert!(
            s.contains("trade-off"),
            "must describe living with trade-offs: {sys}"
        );
        for banned in ["multi-step", "cross-file", "number of steps"] {
            assert!(
                !s.contains(banned),
                "system prompt must not describe shape: found {banned}"
            );
        }
    }
}
