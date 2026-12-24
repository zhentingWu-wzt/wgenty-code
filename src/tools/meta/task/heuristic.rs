//! Heuristic scoring for automatic model routing and RLM dispatch.
//!
//! [`judgment_score`] returns a 0.0–1.0 judgment-density score — how much
//! comparing, deciding and living with trade-offs the prompt demands, rather
//! than how it is shaped. **This is the score the router thresholds** (see
//! [`ModelRoutingConfig`]) to pick a [`ModelTier`], optionally consulting an
//! LLM for borderline cases. Its shape component is
//! `complexity_score(prompt) * SHAPE_CAP`, so structure alone can never reach
//! the heavy band.
//!
//! [`complexity_score`] is the older structural score (numbered steps, file
//! references, dependency markers, length). It is **not** what the router
//! thresholds; it feeds [`is_complex_task`], the legacy boolean classifier.
//!
//! [`ModelRoutingConfig`]: crate::config::models::ModelRoutingConfig
//! [`ModelTier`]: crate::config::models::ModelTier

/// Raw structural signals extracted from a prompt. Exposed so the router and
/// tests can inspect *why* a score came out the way it did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComplexitySignals {
    pub numbered_steps: u32,
    pub file_refs: u32,
    pub dependency_hits: u32,
    pub length: usize,
}

/// Extract structural complexity signals from `prompt`.
///
/// These are the same signals the legacy `is_complex_task` checked, now exposed
/// individually so [`complexity_score`] can weight them continuously.
pub fn extract_signals(prompt: &str) -> ComplexitySignals {
    let prompt = prompt.trim();
    let length = prompt.len();

    // Numbered steps: "1. Refactor auth\n2. Update callers\n3. Add tests"
    let numbered_steps = {
        let mut count = 0u32;
        for line in prompt.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with(|c: char| c.is_ascii_digit())
                && trimmed.chars().find(|c| !c.is_ascii_digit()) == Some('.')
            {
                count += 1;
            }
        }
        count
    };

    // File path references: `src/auth.rs`, "path/to/file", extensions, etc.
    let file_refs = (prompt.matches('`').count() / 2 // paired backticks
        + prompt.matches("src/").count()
        + prompt.matches("tests/").count()
        + prompt.matches(".rs").count()
        + prompt.matches(".ts").count()
        + prompt.matches(".js").count()
        + prompt.matches(".py").count()) as u32;

    // Explicit dependency/sequencing markers — phrase-based to avoid matching
    // common words like "first" or "after" in isolation.
    let lower = prompt.to_lowercase();
    let dependency_signals = [
        "depends on",
        "must complete before",
        "after that",
        "then you should",
        "before you",
        "first you",
        "first, ",
        "second, ",
        "finally, ",
        "step by step",
        "one by one",
    ];
    let dependency_hits = dependency_signals
        .iter()
        .filter(|kw| lower.contains(*kw))
        .count() as u32;

    ComplexitySignals {
        numbered_steps,
        file_refs,
        dependency_hits,
        length,
    }
}

/// Continuous complexity score in `[0.0, 1.0]`.
///
/// Each signal contributes a sub-score capped at 1.0, then the dominant
/// structural signal carries 0.8 of the weight and prompt length is a mild
/// 0.2 amplifier. The final score is clamped to `[0.0, 1.0]`.
///
/// Intuition:
/// - A trivial prompt ("read this file") → near 0.0.
/// - A structured multi-step task with dependencies → near 1.0.
/// - The router's default thresholds (`boundary_low=0.3`, `boundary_high=0.7`)
///   mean scores in `[0.3, 0.7]` are "borderline" and may trigger LLM fallback.
pub fn complexity_score(prompt: &str) -> f64 {
    let s = extract_signals(prompt);

    // Each signal is normalized so its "clearly complex" threshold maps to ~1.0.
    // steps: 3+ numbered steps is a multi-step task; saturate at 3.
    let steps_score = (s.numbered_steps as f64 / 3.0).min(1.0);
    // file_refs: 3+ refs indicates cross-file work; saturate at 8 so that a
    // single incidental path mention (e.g. "read src/main.rs") doesn't register.
    let files_score = (s.file_refs as f64 / 8.0).min(1.0);
    // dependencies: 3+ markers indicates explicit sequencing; saturate at 4.
    let deps_score = (s.dependency_hits as f64 / 4.0).min(1.0);
    // length: only matters as a mild amplifier above 500 chars; saturate at 2000.
    let length_score = ((s.length as f64 - 500.0) / 1500.0).clamp(0.0, 1.0);

    // Any single strong structural signal should be enough to mark a task
    // complex, so the dominant signal carries most of the weight (0.8) and
    // length is a mild amplifier (0.2). This is an OR-leaning blend: a prompt
    // with 3 numbered steps but no file refs / deps still scores 0.8.
    let blended = steps_score.max(deps_score).max(files_score) * 0.8 + length_score * 0.2;
    blended.clamp(0.0, 1.0)
}

/// Shape-signal ceiling inside [`judgment_score`]: structural complexity can
/// keep a task in the borderline band but never push it to heavy on its own.
pub const SHAPE_CAP: f64 = 0.6;

/// Judgment-density signals: whether the task asks for design decisions or
/// trade-offs, plus "execute the given plan" wording that caps them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JudgmentSignals {
    /// 方案比较与取舍
    pub tradeoff: u32,
    /// 接口或数据结构的决定
    pub interface: u32,
    /// 验收条件的确定
    pub acceptance: u32,
    /// 兼容性或迁移影响
    pub compat: u32,
    /// 安全或权限边界
    pub security: u32,
    /// 架构或依赖关系的权衡
    pub architecture: u32,
    /// 「按已定方案执行」类表述（压制判断信号）
    pub preset: u32,
}

/// 判断类词表（中英文），每类一组，子串匹配，每类布尔化。
const JUDGMENT_VOCAB: [(&str, &[&str]); 7] = [
    (
        "tradeoff",
        &[
            "取舍",
            "权衡",
            "比较",
            "对比",
            "方案 a",
            "方案 b",
            "哪个更好",
            "优缺点",
            "trade-off",
            "tradeoff",
            "weigh",
            "compare",
            "pros and cons",
            "which approach",
            "alternative",
        ],
    ),
    (
        "interface",
        &[
            "接口定义",
            "接口设计",
            "数据结构",
            "签名",
            "字段设计",
            "schema",
            "返回结构",
            "api design",
            "interface",
            "data model",
            "signature",
            "contract",
        ],
    ),
    (
        "acceptance",
        &[
            "验收",
            "怎样算完成",
            "done 的标准",
            "acceptance",
            "definition of done",
            "test plan",
        ],
    ),
    (
        "compat",
        &[
            "兼容",
            "迁移",
            "破坏性变更",
            "降级",
            "旧版本",
            "旧接口",
            "backward",
            "compat",
            "migration",
            "breaking change",
            "legacy",
        ],
    ),
    (
        "security",
        &[
            "安全",
            "权限",
            "鉴权",
            "越权",
            "注入",
            "审计日志",
            "security",
            "permission",
            "authz",
            "authentication",
            "injection",
            "audit log",
        ],
    ),
    (
        "architecture",
        &[
            "架构",
            "依赖关系",
            "模块边界",
            "耦合",
            "分层",
            "循环依赖",
            "architecture",
            "dependency graph",
            "module boundary",
            "coupling",
            "layered",
            "circular dependency",
        ],
    ),
    (
        "preset",
        &[
            "按以下步骤",
            "按方案实现",
            "照着",
            "参照已确定",
            "按既定",
            "严格按",
            "不要改动设计",
            "implement the following",
            "as designed",
            "as specified in",
            "follow the spec",
            "exactly as",
            "do not change the design",
        ],
    ),
];

/// Extract judgment-density signals from `prompt`.
pub fn extract_judgment_signals(prompt: &str) -> JudgmentSignals {
    let lower = prompt.to_lowercase();
    let mut hits = [0u32; 7];
    for (i, (_, words)) in JUDGMENT_VOCAB.iter().enumerate() {
        hits[i] = words.iter().any(|w| lower.contains(w)) as u32;
    }
    JudgmentSignals {
        tradeoff: hits[0],
        interface: hits[1],
        acceptance: hits[2],
        compat: hits[3],
        security: hits[4],
        architecture: hits[5],
        preset: hits[6],
    }
}

/// Judgment-density score in `[0.0, 1.0]` for tier routing (§3.3).
///
/// - No judgment signal → 0.0 (shape signals decide, capped at [`SHAPE_CAP`]).
/// - Judgment signal + "execute the given plan" wording → 0.45 (borderline).
/// - Judgment signal alone → 0.85 (decisively heavy).
/// - `final = max(judgment, complexity_score(prompt) * SHAPE_CAP)`.
///
/// [`complexity_score`] itself is unchanged and still serves `is_complex_task`.
pub fn judgment_score(prompt: &str) -> f64 {
    let j = extract_judgment_signals(prompt);
    let hit = j.tradeoff + j.interface + j.acceptance + j.compat + j.security + j.architecture > 0;
    let judgment: f64 = if !hit {
        0.0
    } else if j.preset > 0 {
        0.45
    } else {
        0.85
    };
    let shape = complexity_score(prompt) * SHAPE_CAP;
    judgment.max(shape).clamp(0.0, 1.0)
}

/// Legacy boolean classifier, retained for compatibility.
///
/// Returns `true` when [`complexity_score`] exceeds `0.7` (clearly complex) and
/// `use_small_model` was not explicitly requested. The router uses the
/// continuous score directly; this helper exists for callers that still want a
/// hard boolean (e.g. deciding whether to dispatch to the RLM pipeline).
#[allow(dead_code)]
pub fn is_complex_task(prompt: &str, use_small_model: bool) -> bool {
    if use_small_model {
        return false; // User explicitly asked for cheap model.
    }
    complexity_score(prompt) >= 0.7
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trivial_prompt_scores_low() {
        let score = complexity_score("read the file src/main.rs");
        assert!(
            score < 0.3,
            "trivial prompt should score < 0.3, got {score}"
        );
    }

    #[test]
    fn empty_prompt_scores_zero() {
        assert_eq!(complexity_score(""), 0.0);
        assert_eq!(complexity_score("   "), 0.0);
    }

    #[test]
    fn multi_step_numbered_scores_high() {
        let prompt = "1. Refactor auth module\n2. Update all callers\n3. Add tests\n4. Update docs\n5. Migrate config";
        let score = complexity_score(prompt);
        assert!(
            score > 0.7,
            "5 numbered steps should score > 0.7, got {score}"
        );
    }

    #[test]
    fn dependency_markers_boost_score() {
        let prompt = "First, refactor the auth module. After that, update the callers. Finally, depends on the config migration step by step.";
        let score = complexity_score(prompt);
        // Multiple dependency phrases should push this into at least medium.
        assert!(
            score > 0.4,
            "dependency markers should boost score > 0.4, got {score}"
        );
    }

    #[test]
    fn many_file_refs_boost_score() {
        let prompt = "Update `src/auth.rs`, `src/api/mod.rs`, `src/config/models.rs`, `tests/auth_test.rs`, and `src/lib.rs`";
        let score = complexity_score(prompt);
        assert!(
            score > 0.3,
            "many file refs should boost score > 0.3, got {score}"
        );
    }

    #[test]
    fn is_complex_task_legacy_bool() {
        // Explicit small-model request always returns false.
        assert!(!is_complex_task("1. a\n2. b\n3. c\n4. d\n5. e", true));
        // Clearly complex (5 steps) without explicit small → true.
        assert!(is_complex_task("1. a\n2. b\n3. c\n4. d\n5. e", false));
        // Trivial → false.
        assert!(!is_complex_task("read file", false));
    }

    #[test]
    fn extract_signals_counts_correctly() {
        let s = extract_signals("1. First step\n2. Second step\nupdate `src/a.rs`");
        assert_eq!(s.numbered_steps, 2);
        assert!(s.file_refs >= 2); // `src/a.rs` → 1 backtick-pair + "src/" + ".rs"
    }

    #[test]
    fn score_is_in_unit_range() {
        // A pathological prompt with every signal maxed should still clamp.
        let mut prompt = String::new();
        for i in 1..=20 {
            prompt.push_str(&format!(
                "{i}. step depends on first, after that, finally, step by step `src/file{i}.rs`\n"
            ));
        }
        let score = complexity_score(&prompt);
        assert!(score <= 1.0, "score must be clamped to <= 1.0, got {score}");
    }

    // ── judgment_score ──────────────────────────────────────────────

    /// 规格场景「方案比较类任务得到高分」原文。
    const PLAN_COMPARISON_ZH: &str =
        "比较客户端筛选和服务端筛选的取舍，检查分页和旧接口兼容性，给出改动范围与验收用例";
    const PLAN_COMPARISON_EN: &str = "Compare the trade-offs of client-side vs server-side filtering, check pagination and legacy API compatibility, and give the change scope and acceptance criteria";

    /// 规格场景「机械批量修改不因文件数得到高分」原文。
    const BULK_IMPORT_ZH: &str = "把 `src/a.rs`、`src/b.rs`、`src/c.rs`、`src/d.rs`、`src/e.rs`、`src/f.rs`、`src/g.rs`、`src/h.rs` 这 8 个文件的 import 路径从 `old_mod` 改成 `new_mod`";

    #[test]
    fn judgment_score_plan_comparison_is_high_zh_and_en() {
        for p in [PLAN_COMPARISON_ZH, PLAN_COMPARISON_EN] {
            let s = judgment_score(p);
            assert!(s > 0.7, "plan comparison must be > 0.7, got {s} for {p}");
        }
    }

    #[test]
    fn judgment_score_same_meaning_zh_en_equal() {
        assert_eq!(
            judgment_score(PLAN_COMPARISON_ZH),
            judgment_score(PLAN_COMPARISON_EN)
        );
    }

    #[test]
    fn judgment_score_bulk_import_edit_not_high() {
        let s = judgment_score(BULK_IMPORT_ZH);
        assert!(
            s <= 0.6,
            "bulk mechanical edit must not exceed SHAPE_CAP, got {s}"
        );
        assert!(
            s > 0.3,
            "shape signal should keep it in the borderline band, got {s}"
        );
        assert_eq!(
            extract_judgment_signals(BULK_IMPORT_ZH),
            JudgmentSignals::default()
        );
    }

    #[test]
    fn judgment_score_preset_wording_caps_to_borderline() {
        let p = format!("比较两种方案的取舍，决定接口签名；按以下步骤实现：{PLAN_COMPARISON_ZH}");
        let s = judgment_score(&p);
        assert!(
            s <= 0.6,
            "preset wording must cap to borderline band, got {s}"
        );
        assert!(s >= 0.45, "judgment signal still present, got {s}");
        let p_en = format!(
            "Weigh the alternatives and decide the API contract; implement the following as designed: {PLAN_COMPARISON_EN}"
        );
        let s_en = judgment_score(&p_en);
        assert!(
            (0.45..=0.6).contains(&s_en),
            "english preset wording, got {s_en}"
        );
    }

    /// Each prompt must fire exactly ONE judgment class (§3.1 class isolation),
    /// so the full `JudgmentSignals` value is asserted — not just the target class.
    #[test]
    fn judgment_score_each_of_six_signal_classes_zh() {
        let cases: [(&str, JudgmentSignals); 6] = [
            (
                "请比较两个方案的优缺点",
                JudgmentSignals {
                    tradeoff: 1,
                    ..Default::default()
                },
            ),
            (
                "需要决定返回结构的数据结构设计",
                JudgmentSignals {
                    interface: 1,
                    ..Default::default()
                },
            ),
            (
                "给出验收标准",
                JudgmentSignals {
                    acceptance: 1,
                    ..Default::default()
                },
            ),
            (
                "检查向后兼容",
                JudgmentSignals {
                    compat: 1,
                    ..Default::default()
                },
            ),
            (
                "确认权限边界",
                JudgmentSignals {
                    security: 1,
                    ..Default::default()
                },
            ),
            (
                "评估模块边界的耦合",
                JudgmentSignals {
                    architecture: 1,
                    ..Default::default()
                },
            ),
        ];
        for (p, expected) in cases {
            assert_eq!(
                extract_judgment_signals(p),
                expected,
                "prompt must fire exactly one class: {p}"
            );
            assert!(
                judgment_score(p) > 0.7,
                "single judgment signal must be high, got {} for {p}",
                judgment_score(p)
            );
        }
    }

    /// Each prompt must fire exactly ONE judgment class (§3.1 class isolation),
    /// so the full `JudgmentSignals` value is asserted — not just the target class.
    #[test]
    fn judgment_score_each_of_six_signal_classes_en() {
        let cases: [(&str, JudgmentSignals); 6] = [
            (
                "Compare the pros and cons of both approaches",
                JudgmentSignals {
                    tradeoff: 1,
                    ..Default::default()
                },
            ),
            (
                "Decide the data model for the response",
                JudgmentSignals {
                    interface: 1,
                    ..Default::default()
                },
            ),
            (
                "Define the acceptance criteria",
                JudgmentSignals {
                    acceptance: 1,
                    ..Default::default()
                },
            ),
            (
                "Check backward compatibility",
                JudgmentSignals {
                    compat: 1,
                    ..Default::default()
                },
            ),
            (
                "Review the permission boundary",
                JudgmentSignals {
                    security: 1,
                    ..Default::default()
                },
            ),
            (
                "Assess the coupling at the module boundary",
                JudgmentSignals {
                    architecture: 1,
                    ..Default::default()
                },
            ),
        ];
        for (p, expected) in cases {
            assert_eq!(
                extract_judgment_signals(p),
                expected,
                "prompt must fire exactly one class: {p}"
            );
            assert!(
                judgment_score(p) > 0.7,
                "single judgment signal must be high, got {} for {p}",
                judgment_score(p)
            );
        }
    }

    #[test]
    fn judgment_score_no_judgment_simple_task_is_low() {
        let s = judgment_score("read the file src/main.rs and summarize it");
        assert!(
            s < 0.3,
            "no judgment signal + simple shape must be < 0.3, got {s}"
        );
    }

    #[test]
    fn judgment_score_empty_is_zero() {
        assert_eq!(judgment_score(""), 0.0);
    }
}
