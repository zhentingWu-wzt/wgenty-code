//! Subagent model routing decision logic.
//!
//! [`decide`] takes the caller's [`TierRequest`] (explicit tier or
//! unspecified), the task prompt, the subagent type, and the routing config,
//! and returns a [`ModelChoice`]. The decision follows a strict priority
//! chain (see [`ModelChoice`] docs):
//!
//! 1. Explicit tier — always honored, even when routing is disabled.
//! 2. Routing disabled / no tier models — session model ([`FallbackReason`]).
//! 3. Type default — `explore → Light`, `root-cause → Medium`, `plan → Heavy`
//!    (config override wins). Unavailable → session model, never scored.
//! 4. Judgment-density score ([`judgment_score`]) — decisive low/high tiers
//!    are returned as [`ModelChoice::Scored`] without an LLM call.
//! 5. Borderline — surfaced as [`ModelChoice::NeedsLlm`] so the caller can
//!    decide whether to spend an LLM call (via
//!    [`crate::tools::meta::rlm::classifier`]) or fall back to the session
//!    model.
//!
//! Every fall-back carries a [`FallbackReason`] for the routing log. There is
//! no implicit "resolve to Medium": `tier()` returns `None` and the caller
//! uses the session's current model.

use crate::config::models::{ModelRoutingConfig, ModelTier};
// `task::heuristic` is private to `task`; re-export the router's scoring input
// so `rlm::pipeline` can record it in the delegate sub-task routing log.
pub use crate::tools::meta::task::heuristic::judgment_score;

/// 调用方的显式档位请求。由 `task.rs` / `planner.rs` 从 `model_tier` + `use_small_model` 合成。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierRequest {
    /// `model_tier` 给了合法值；或旧布尔为 `true`（等价 light）。
    Explicit(ModelTier),
    /// 未指定：两个字段都没传，或旧布尔为 `false`。
    Unspecified,
}

impl TierRequest {
    /// `model_tier` 优先；缺失时回退旧布尔：`true → Light`，`false → Unspecified`。
    pub fn from_fields(model_tier: Option<ModelTier>, use_small_model: Option<bool>) -> Self {
        match model_tier {
            Some(t) => TierRequest::Explicit(t),
            None => match use_small_model {
                Some(true) => TierRequest::Explicit(ModelTier::Light),
                _ => TierRequest::Unspecified,
            },
        }
    }
}

/// 档位判定的来源，进路由日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteSource {
    Explicit,
    TypeDefault,
    Scored,
    /// 仅 `task` 路径：分类器返回的分数落在阈值之外，据此刻意选档。
    Classified,
    /// 使用会话当前模型。
    Fallback,
}

/// 回退到会话当前模型的原因，进路由日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    RoutingDisabled,
    NoTierModels,
    /// 显式或类型默认要求的档位在会话厂商内没有候选。
    TierUnavailable(ModelTier),
    /// 分数落在边界带且未咨询分类器。
    Borderline,
    /// 分类器调用失败。
    ClassifierFailed,
}

/// The routing decision for a subagent task.
///
/// Priority order (first match wins, see `decide`):
/// 1. [`Explicit`](Self::Explicit) — caller named a tier.
/// 2. [`Fallback`](Self::Fallback) — routing disabled / no tier models.
/// 3. [`TypeDefault`](Self::TypeDefault) — subagent type has a default tier.
/// 4. [`Scored`](Self::Scored) / [`NeedsLlm`](Self::NeedsLlm) — judgment score.
/// 5. [`Fallback`](Self::Fallback) — session's current model.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelChoice {
    Explicit(ModelTier),
    TypeDefault(ModelTier),
    Scored(ModelTier),
    /// Borderline score. The caller decides whether to consult the LLM
    /// classifier; `fallback` is the reason if it does not.
    NeedsLlm {
        score: f64,
        fallback: FallbackReason,
    },
    /// Use the session's current model; do not call `endpoint_for_tier`.
    Fallback(FallbackReason),
}

impl ModelChoice {
    pub fn tier(&self) -> Option<ModelTier> {
        match self {
            ModelChoice::Explicit(t) | ModelChoice::TypeDefault(t) | ModelChoice::Scored(t) => {
                Some(*t)
            }
            ModelChoice::NeedsLlm { .. } | ModelChoice::Fallback(_) => None,
        }
    }

    pub fn source(&self) -> RouteSource {
        match self {
            ModelChoice::Explicit(_) => RouteSource::Explicit,
            ModelChoice::TypeDefault(_) => RouteSource::TypeDefault,
            ModelChoice::Scored(_) => RouteSource::Scored,
            ModelChoice::NeedsLlm { .. } | ModelChoice::Fallback(_) => RouteSource::Fallback,
        }
    }

    pub fn fallback_reason(&self) -> Option<FallbackReason> {
        match self {
            ModelChoice::NeedsLlm { fallback, .. } => Some(*fallback),
            ModelChoice::Fallback(r) => Some(*r),
            _ => None,
        }
    }

    /// The judgment-density score behind a [`ModelChoice::NeedsLlm`]
    /// (`None` for every other choice). Recorded in the routing log.
    pub fn score(&self) -> Option<f64> {
        match self {
            ModelChoice::NeedsLlm { score, .. } => Some(*score),
            _ => None,
        }
    }
}

pub struct DecideInput<'a> {
    pub request: TierRequest,
    pub prompt: &'a str,
    pub subagent_type: &'a str,
}

/// Decide the model routing for a subagent task (pure, no I/O).
///
/// `has_tier` is queried lazily: type defaults may be any of the three tiers,
/// so the caller passes `|t| models.has_tier(t)`.
pub fn decide(
    input: &DecideInput,
    routing: &ModelRoutingConfig,
    has_tier: impl Fn(ModelTier) -> bool,
) -> ModelChoice {
    // 1. Explicit tier wins; unavailable → session model (no cross-tier downgrade).
    if let TierRequest::Explicit(t) = input.request {
        return if has_tier(t) {
            ModelChoice::Explicit(t)
        } else {
            ModelChoice::Fallback(FallbackReason::TierUnavailable(t))
        };
    }

    // 2. Routing disabled → session model (type defaults do not apply).
    if !routing.enabled {
        return ModelChoice::Fallback(FallbackReason::RoutingDisabled);
    }

    // 3. No tier models at all.
    if !has_tier(ModelTier::Light) && !has_tier(ModelTier::Medium) && !has_tier(ModelTier::Heavy) {
        return ModelChoice::Fallback(FallbackReason::NoTierModels);
    }

    // 4. Type default; unavailable → session model, never falls through to scoring.
    if let Some(t) = routing.default_tier_for_type(input.subagent_type) {
        return if has_tier(t) {
            ModelChoice::TypeDefault(t)
        } else {
            ModelChoice::Fallback(FallbackReason::TierUnavailable(t))
        };
    }

    // 5. Judgment-density score.
    let score = judgment_score(input.prompt);
    if score < routing.boundary_low && has_tier(ModelTier::Light) {
        return ModelChoice::Scored(ModelTier::Light);
    }
    if score > routing.boundary_high && has_tier(ModelTier::Heavy) {
        return ModelChoice::Scored(ModelTier::Heavy);
    }
    ModelChoice::NeedsLlm {
        score,
        fallback: FallbackReason::Borderline,
    }
}

/// Score-only tier selection shared by `delegate` sub-tasks: never consults
/// the classifier. Borderline (or unavailable tier) → `None` = session model.
pub fn score_only_tier(
    prompt: &str,
    routing: &ModelRoutingConfig,
    has_tier: impl Fn(ModelTier) -> bool,
) -> Option<ModelTier> {
    if !routing.enabled {
        return None;
    }
    let score = judgment_score(prompt);
    if score < routing.boundary_low && has_tier(ModelTier::Light) {
        return Some(ModelTier::Light);
    }
    if score > routing.boundary_high && has_tier(ModelTier::Heavy) {
        return Some(ModelTier::Heavy);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routing() -> ModelRoutingConfig {
        ModelRoutingConfig::default()
    }

    fn all_tiers(_: ModelTier) -> bool {
        true
    }

    fn input<'a>(request: TierRequest, prompt: &'a str, subagent_type: &'a str) -> DecideInput<'a> {
        DecideInput {
            request,
            prompt,
            subagent_type,
        }
    }

    const SIMPLE: &str = "read the file";
    const COMPLEX_SHAPE: &str = "1. a\n2. b\n3. c\n4. d\n5. e";
    const JUDGMENT: &str = "比较两种方案的取舍并决定接口签名";

    // ── 1. 显式指定 ────────────────────────────────────────────────

    #[test]
    fn explicit_true_wins_over_everything() {
        let c = decide(
            &input(TierRequest::Explicit(ModelTier::Light), SIMPLE, "plan"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Light));
    }

    #[test]
    fn explicit_tier_overrides_type_default() {
        let c = decide(
            &input(TierRequest::Explicit(ModelTier::Light), JUDGMENT, "plan"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Light));
    }

    #[test]
    fn explicit_medium_routes_medium() {
        let c = decide(
            &input(
                TierRequest::Explicit(ModelTier::Medium),
                SIMPLE,
                "general-purpose",
            ),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Medium));
    }

    #[test]
    fn explicit_tier_unavailable_falls_back() {
        let c = decide(
            &input(
                TierRequest::Explicit(ModelTier::Medium),
                SIMPLE,
                "general-purpose",
            ),
            &routing(),
            |t| t != ModelTier::Medium,
        );
        assert_eq!(
            c,
            ModelChoice::Fallback(FallbackReason::TierUnavailable(ModelTier::Medium))
        );
    }

    #[test]
    fn explicit_tier_wins_even_when_routing_disabled() {
        let mut cfg = routing();
        cfg.enabled = false;
        let c = decide(
            &input(TierRequest::Explicit(ModelTier::Heavy), SIMPLE, "explore"),
            &cfg,
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Heavy));
    }

    // ── 2. 路由关闭 ────────────────────────────────────────────────

    #[test]
    fn routing_disabled_falls_back_even_with_type_default() {
        let mut cfg = routing();
        cfg.enabled = false;
        let c = decide(
            &input(TierRequest::Unspecified, SIMPLE, "explore"),
            &cfg,
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Fallback(FallbackReason::RoutingDisabled));
    }

    // ── 3. 无档位模型 ──────────────────────────────────────────────

    #[test]
    fn no_tier_models_falls_back() {
        let c = decide(
            &input(TierRequest::Unspecified, COMPLEX_SHAPE, "general-purpose"),
            &routing(),
            |_| false,
        );
        assert_eq!(c, ModelChoice::Fallback(FallbackReason::NoTierModels));
    }

    #[test]
    fn no_tier_models_wins_over_type_default() {
        // 步骤 (3) 先于 (4)：plan 的默认档位是 heavy，但组内没有任何档位模型时
        // 直接 Fallback(NoTierModels)，而不是 TierUnavailable(Heavy)。
        let c = decide(
            &input(TierRequest::Unspecified, SIMPLE, "plan"),
            &routing(),
            |_| false,
        );
        assert_eq!(c, ModelChoice::Fallback(FallbackReason::NoTierModels));
    }

    // ── 4. 类型默认 ────────────────────────────────────────────────

    #[test]
    fn type_default_explore_light_plan_heavy() {
        let c = decide(
            &input(TierRequest::Unspecified, COMPLEX_SHAPE, "explore"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::TypeDefault(ModelTier::Light));
        let c = decide(
            &input(TierRequest::Unspecified, SIMPLE, "plan"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::TypeDefault(ModelTier::Heavy));
        let c = decide(
            &input(TierRequest::Unspecified, SIMPLE, "root-cause"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::TypeDefault(ModelTier::Medium));
    }

    #[test]
    fn type_default_unavailable_falls_back_without_scoring() {
        // plan 的默认是 heavy；组内没有 heavy → 直接 Fallback，即使 prompt 是高分判断类。
        let c = decide(
            &input(TierRequest::Unspecified, JUDGMENT, "plan"),
            &routing(),
            |t| t != ModelTier::Heavy,
        );
        assert_eq!(
            c,
            ModelChoice::Fallback(FallbackReason::TierUnavailable(ModelTier::Heavy))
        );
    }

    #[test]
    fn general_purpose_and_unknown_types_go_to_scoring() {
        let c = decide(
            &input(TierRequest::Unspecified, JUDGMENT, "general-purpose"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Scored(ModelTier::Heavy));
        let c = decide(
            &input(TierRequest::Unspecified, JUDGMENT, "some-unknown-type"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Scored(ModelTier::Heavy));
    }

    // ── 5. 打分 ────────────────────────────────────────────────────

    #[test]
    fn scored_low_to_light() {
        let c = decide(
            &input(TierRequest::Unspecified, SIMPLE, "general-purpose"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Scored(ModelTier::Light));
    }

    #[test]
    fn scored_high_to_heavy() {
        let c = decide(
            &input(TierRequest::Unspecified, JUDGMENT, "general-purpose"),
            &routing(),
            all_tiers,
        );
        assert_eq!(c, ModelChoice::Scored(ModelTier::Heavy));
    }

    #[test]
    fn borderline_is_needs_llm() {
        // 8 文件批量改：无判断信号、形状封顶 0.48 → 边界带
        let p = "把 `src/a.rs`、`src/b.rs`、`src/c.rs`、`src/d.rs`、`src/e.rs`、`src/f.rs`、`src/g.rs`、`src/h.rs` 这 8 个文件的 import 路径从 `old_mod` 改成 `new_mod`";
        match decide(
            &input(TierRequest::Unspecified, p, "general-purpose"),
            &routing(),
            all_tiers,
        ) {
            ModelChoice::NeedsLlm { score, fallback } => {
                assert!((0.3..=0.7).contains(&score), "got {score}");
                assert_eq!(fallback, FallbackReason::Borderline);
            }
            other => panic!("expected NeedsLlm, got {other:?}"),
        }
    }

    #[test]
    fn high_score_without_heavy_is_needs_llm() {
        // 高分但无 heavy：不降级到 light，交调用方回退
        let c = decide(
            &input(TierRequest::Unspecified, JUDGMENT, "general-purpose"),
            &routing(),
            |t| t != ModelTier::Heavy,
        );
        assert!(matches!(
            c,
            ModelChoice::NeedsLlm {
                fallback: FallbackReason::Borderline,
                ..
            }
        ));
    }

    // ── 旧布尔映射 ─────────────────────────────────────────────────

    #[test]
    fn legacy_false_is_unspecified_not_heavy() {
        let r = TierRequest::from_fields(None, Some(false));
        assert_eq!(r, TierRequest::Unspecified);
        // 复杂形状 + false + general-purpose：不升 heavy，落边界带
        let c = decide(
            &input(r, COMPLEX_SHAPE, "general-purpose"),
            &routing(),
            all_tiers,
        );
        assert!(matches!(c, ModelChoice::NeedsLlm { .. }));
    }

    #[test]
    fn legacy_true_is_explicit_light() {
        assert_eq!(
            TierRequest::from_fields(None, Some(true)),
            TierRequest::Explicit(ModelTier::Light)
        );
    }

    #[test]
    fn model_tier_wins_over_legacy_bool() {
        let r = TierRequest::from_fields(Some(ModelTier::Heavy), Some(true));
        assert_eq!(r, TierRequest::Explicit(ModelTier::Heavy));
    }

    #[test]
    fn no_fields_is_unspecified() {
        assert_eq!(
            TierRequest::from_fields(None, None),
            TierRequest::Unspecified
        );
    }

    // ── score_only_tier（delegate 路径） ───────────────────────────

    #[test]
    fn score_only_tier_borderline_is_none() {
        let p = "把 `src/a.rs`、`src/b.rs`、`src/c.rs`、`src/d.rs`、`src/e.rs`、`src/f.rs`、`src/g.rs`、`src/h.rs` 这 8 个文件的 import 路径从 `old_mod` 改成 `new_mod`";
        assert_eq!(score_only_tier(p, &routing(), all_tiers), None);
    }

    #[test]
    fn score_only_tier_decisive_scores() {
        assert_eq!(
            score_only_tier(SIMPLE, &routing(), all_tiers),
            Some(ModelTier::Light)
        );
        assert_eq!(
            score_only_tier(JUDGMENT, &routing(), all_tiers),
            Some(ModelTier::Heavy)
        );
    }

    #[test]
    fn score_only_tier_disabled_or_unavailable_is_none() {
        let mut cfg = routing();
        cfg.enabled = false;
        assert_eq!(score_only_tier(JUDGMENT, &cfg, all_tiers), None);
        assert_eq!(
            score_only_tier(JUDGMENT, &routing(), |t| t != ModelTier::Heavy),
            None
        );
    }

    // ── source / tier 访问器 ───────────────────────────────────────

    #[test]
    fn model_choice_accessors() {
        assert_eq!(
            ModelChoice::Explicit(ModelTier::Light).tier(),
            Some(ModelTier::Light)
        );
        assert_eq!(
            ModelChoice::Explicit(ModelTier::Light).source(),
            RouteSource::Explicit
        );
        assert_eq!(
            ModelChoice::TypeDefault(ModelTier::Heavy).source(),
            RouteSource::TypeDefault
        );
        assert_eq!(
            ModelChoice::Scored(ModelTier::Light).source(),
            RouteSource::Scored
        );
        assert_eq!(
            ModelChoice::NeedsLlm {
                score: 0.5,
                fallback: FallbackReason::Borderline
            }
            .tier(),
            None
        );
        assert_eq!(
            ModelChoice::NeedsLlm {
                score: 0.5,
                fallback: FallbackReason::Borderline
            }
            .source(),
            RouteSource::Fallback
        );
        assert_eq!(
            ModelChoice::Fallback(FallbackReason::NoTierModels).tier(),
            None
        );
        assert_eq!(
            ModelChoice::Fallback(FallbackReason::NoTierModels).source(),
            RouteSource::Fallback
        );
        // `score()` feeds the `score` field of the routing log (M-2).
        assert_eq!(
            ModelChoice::NeedsLlm {
                score: 0.42,
                fallback: FallbackReason::Borderline
            }
            .score(),
            Some(0.42)
        );
        assert_eq!(ModelChoice::Scored(ModelTier::Heavy).score(), None);
        assert_eq!(
            ModelChoice::Fallback(FallbackReason::ClassifierFailed).score(),
            None
        );
    }
}
