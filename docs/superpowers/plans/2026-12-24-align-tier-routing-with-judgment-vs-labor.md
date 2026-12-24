---
change: align-tier-routing-with-judgment-vs-labor
design-doc: docs/superpowers/specs/2026-12-24-align-tier-routing-with-judgment-vs-labor-design.md
base-ref: 6902e5e3750bebf3128c4bcea9e20a55003a6679
archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

# 子代理 tier 路由对齐「判断 vs 劳动」 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 子代理模型档位由「显式 `model_tier` > 子代理类型默认 > 判断密度打分 > 会话当前模型」决定，`delegate` 仅规划阶段用 heavy，`use_small_model: false` 不再升档。

**Architecture:** `routing::decide()` 改为接收 `TierRequest` + `subagent_type` + `has_tier` 闭包，输出带来源的 `ModelChoice`（新增 `Fallback` 变体）。新增独立的 `heuristic::judgment_score()`（`complexity_score()` 不动）。`ModelRoutingConfig` 新增 `type_tiers`。`Planner::plan/replan_incremental` 改为接收 `client: &ApiClient`；`pipeline.rs` 子任务按档位现算客户端。

**Tech Stack:** Rust 2021、serde、tokio、tracing；测试用 `cargo test`（crate 名 `wgenty_code`，lib 单元测试路径 `src/**/mod tests`）。

**Language:** 中文（所有输出、commit message 正文用中文；commit 标题沿用仓库惯例 `type: 英文/中文简述`）。

## Global Constraints

- Design Doc 为 `docs/superpowers/specs/2026-12-24-align-tier-routing-with-judgment-vs-labor-design.md`，下文以 §N 引用其节号。规格为 `openspec/changes/align-tier-routing-with-judgment-vs-labor/specs/subagent-tier-routing/spec.md`（29 场景）。
- **`complexity_score()` 与 `is_complex_task()` 不得修改**，`src/tools/meta/task/heuristic.rs` 现有 9 个测试与 `src/tools/meta/task/tests.rs:387-443` 的 5 个 `is_complex_task` 测试一行都不能改（§3.4）。
- `endpoint_for_tier` / `has_tier` 的实现与候选选择规则不动；不跨厂商补档位（§2.8）。
- 「会话当前模型」= `settings.models.main`。`Fallback` 时**不调** `endpoint_for_tier`（§1）。
- `boundary_low = 0.3`、`boundary_high = 0.7`、`SHAPE_CAP = 0.6`、判断档 `0.85` / `0.45` 四个常量值精确使用（§3.3、§9）。
- 词表 6 类 + `preset`，中英文各一份，子串匹配、每类布尔化（§3.1、§3.2）。实现时可按测试样例增删词条，**类别与合成规则不变**。
- 每个 task 完成后：`cargo test -p wgenty_code <filter>` 通过 → 勾选 `tasks.md` 对应编号 → `git commit`。连续 3 次 fmt 不过就报告，不要无限调。
- 验证命令统一前缀：`cargo test -p wgenty_code --lib`（单元测试都在 lib 内）。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

## 文件结构

| 文件 | 职责 | 任务 |
| - | - | - |
| `src/config/models.rs` | `ModelRoutingConfig.type_tiers` + `default_tier_for_type` + `builtin_type_tier` | 1 |
| `src/config/tests.rs` | 配置往返 / 覆盖 / 内置默认 / 非法值 | 1 |
| `src/tools/meta/task/heuristic.rs` | `JudgmentSignals`、`extract_judgment_signals`、`judgment_score`、`SHAPE_CAP` | 2 |
| `src/tools/meta/task/routing.rs` | `TierRequest`、`RouteSource`、`FallbackReason`、`ModelChoice`、`decide`、`score_only_tier`、`TierRequest::from_fields` | 3 |
| `src/tools/meta/task.rs` | schema、`parse_tier_request`、`decide` 调用、`Fallback` → main、日志 | 4 |
| `src/utils/lenient_json.rs` | 字符串字段表加 `model_tier` | 5 |
| `src/tools/meta/rlm/classifier.rs` | 提示词 + 文档注释 | 6 |
| `src/tools/meta/rlm/planner.rs` | 两个函数签名、`SubTask.model_tier`、解析、提示词 | 7 |
| `src/tools/meta/rlm/pipeline.rs` | `client_for_endpoint`、规划/重规划客户端、`tier_for_subtask`、聚合 | 8 |
| `WGENTY.md` / docs | 用户文档 | 9 |
| `tasks.md` + 验证报告 | 场景对照 | 10 |

依赖顺序：1 → 2 → 3 → 4 → 5 → 6 → 7 → 8 → 9 → 10。任务 4 依赖 3 的类型；任务 8 依赖 3 的 `score_only_tier` 与 7 的 `Planner` 签名。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 1: 配置——类型默认档位（tasks 1.1、1.2）

**Files:**
- Modify: `src/config/models.rs:276-316`（`ModelRoutingConfig` 定义、`Default` impl）
- Test: `src/config/tests.rs`（文件末尾追加）

**Interfaces:**
- Produces: `ModelRoutingConfig.type_tiers: HashMap<String, ModelTier>`；`ModelRoutingConfig::default_tier_for_type(&self, subagent_type: &str) -> Option<ModelTier>`；`fn builtin_type_tier(subagent_type: &str) -> Option<ModelTier>`（私有）。

- [x] **Step 1: 写失败测试**

在 `src/config/tests.rs` 末尾追加：

```rust
use crate::config::models::ModelTier;

#[test]
fn type_tiers_default_roundtrip_omits_field() {
    let json = serde_json::to_string(&ModelRoutingConfig::default()).unwrap();
    assert!(!json.contains("type_tiers"), "default must not serialize type_tiers: {json}");
    let back: ModelRoutingConfig = serde_json::from_str(&json).unwrap();
    assert!(back.type_tiers.is_empty());
}

#[test]
fn type_tiers_explicit_parse_overrides_builtin() {
    let cfg: ModelRoutingConfig = serde_json::from_str(r#"{"type_tiers":{"explore":"medium"}}"#).unwrap();
    assert_eq!(cfg.default_tier_for_type("explore"), Some(ModelTier::Medium));
    // 未配置的类型仍走内置默认
    assert_eq!(cfg.default_tier_for_type("plan"), Some(ModelTier::Heavy));
}

#[test]
fn type_tiers_builtin_defaults_when_unconfigured() {
    let cfg = ModelRoutingConfig::default();
    assert_eq!(cfg.default_tier_for_type("explore"), Some(ModelTier::Light));
    assert_eq!(cfg.default_tier_for_type("root-cause"), Some(ModelTier::Medium));
    assert_eq!(cfg.default_tier_for_type("plan"), Some(ModelTier::Heavy));
    assert_eq!(cfg.default_tier_for_type("general-purpose"), None);
    assert_eq!(cfg.default_tier_for_type("unknown-type"), None);
}

#[test]
fn type_tiers_invalid_value_rejected() {
    let r = serde_json::from_str::<ModelRoutingConfig>(r#"{"type_tiers":{"explore":"ultra"}}"#);
    assert!(r.is_err(), "ultra is not a valid tier");
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib type_tiers`
Expected: 编译失败，`no field type_tiers` / `no method default_tier_for_type`。

- [x] **Step 3: 实现**

`src/config/models.rs` 的 `ModelRoutingConfig` 在 `boundary_high` 字段后追加（§4.1）：

```rust
    /// 按子代理类型覆盖默认档位。键为 `subagent_type`，值为 light / medium / heavy。
    /// 未配置的类型走内置默认（`builtin_type_tier`）。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub type_tiers: HashMap<String, ModelTier>,
```

`impl Default for ModelRoutingConfig` 加一行 `type_tiers: HashMap::new(),`。

在 `impl ModelRoutingConfig`（若无则新建，放在 `Default` impl 之后）加：

```rust
impl ModelRoutingConfig {
    /// 先查配置覆盖，再查内置默认。未知类型 → None（进入打分）。
    pub fn default_tier_for_type(&self, subagent_type: &str) -> Option<ModelTier> {
        self.type_tiers
            .get(subagent_type)
            .copied()
            .or_else(|| builtin_type_tier(subagent_type))
    }
}

/// 内置类型默认档位（spec「按子代理类型设置默认档位」表）。
fn builtin_type_tier(subagent_type: &str) -> Option<ModelTier> {
    match subagent_type {
        "explore" => Some(ModelTier::Light),
        "root-cause" => Some(ModelTier::Medium),
        "plan" => Some(ModelTier::Heavy),
        _ => None,
    }
}
```

同时更新 `ModelRoutingConfig` 的文档注释（`:271-275`）：把「based on task complexity … `use_small_model` field is absent」改为「based on explicit `model_tier` → subagent-type default → judgment-density score …」。`HashMap` 已在文件顶部 `use std::collections::HashMap;`。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib type_tiers && cargo test -p wgenty_code --lib test_routing_config_defaults`
Expected: 4 个新测试 PASS，`test_routing_config_defaults` 仍 PASS。

- [x] **Step 5: 提交**

```bash
git add src/config/models.rs src/config/tests.rs
git commit -m "feat(config): add models.routing.type_tiers with builtin per-type defaults"
```

勾选 `tasks.md` 1.1、1.2。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 2: 判断密度打分 `judgment_score()`（tasks 4.1、4.2、4.4）

**Files:**
- Modify: `src/tools/meta/task/heuristic.rs`（文件头注释、新增 struct/fn 在 `complexity_score` 之后、`is_complex_task` 之前；测试追加到 `mod tests` 末尾）
- Test: 同文件 `mod tests`

**Interfaces:**
- Produces: `pub const SHAPE_CAP: f64 = 0.6`；`pub struct JudgmentSignals { pub tradeoff: u32, pub interface: u32, pub acceptance: u32, pub compat: u32, pub security: u32, pub architecture: u32, pub preset: u32 }`（`Debug, Clone, Default, PartialEq, Eq`）；`pub fn extract_judgment_signals(prompt: &str) -> JudgmentSignals`；`pub fn judgment_score(prompt: &str) -> f64`。

- [x] **Step 1: 写失败测试**

在 `heuristic.rs` 的 `mod tests` 末尾（`score_is_in_unit_range` 之后、闭括号前）追加：

```rust
    // ── judgment_score ──────────────────────────────────────────────

    /// 规格场景「方案比较类任务得到高分」原文。
    const PLAN_COMPARISON_ZH: &str = "比较客户端筛选和服务端筛选的取舍，检查分页和旧接口兼容性，给出改动范围与验收用例";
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
        assert_eq!(judgment_score(PLAN_COMPARISON_ZH), judgment_score(PLAN_COMPARISON_EN));
    }

    #[test]
    fn judgment_score_bulk_import_edit_not_high() {
        let s = judgment_score(BULK_IMPORT_ZH);
        assert!(s <= 0.6, "bulk mechanical edit must not exceed SHAPE_CAP, got {s}");
        assert!(s > 0.3, "shape signal should keep it in the borderline band, got {s}");
        assert_eq!(extract_judgment_signals(BULK_IMPORT_ZH), JudgmentSignals::default());
    }

    #[test]
    fn judgment_score_preset_wording_caps_to_borderline() {
        let p = format!("比较两种方案的取舍，决定接口签名；按以下步骤实现：{PLAN_COMPARISON_ZH}");
        let s = judgment_score(&p);
        assert!(s <= 0.6, "preset wording must cap to borderline band, got {s}");
        assert!(s >= 0.45, "judgment signal still present, got {s}");
        let p_en = format!("Weigh the alternatives and decide the API contract; implement the following as designed: {PLAN_COMPARISON_EN}");
        let s_en = judgment_score(&p_en);
        assert!(s_en <= 0.6 && s_en >= 0.45, "english preset wording, got {s_en}");
    }

    #[test]
    fn judgment_score_each_of_six_signal_classes_zh() {
        let cases: [(&str, fn(&JudgmentSignals) -> u32); 6] = [
            ("请比较两个方案的优缺点", |j| j.tradeoff),
            ("需要决定返回结构的数据结构设计", |j| j.interface),
            ("给出验收标准", |j| j.acceptance),
            ("检查向后兼容", |j| j.compat),
            ("确认权限边界", |j| j.security),
            ("评估模块边界的耦合", |j| j.architecture),
        ];
        for (p, get) in cases {
            let j = extract_judgment_signals(p);
            assert!(get(&j) > 0, "signal should fire for {p}: {j:?}");
            assert!(judgment_score(p) > 0.7, "single judgment signal must be high, got {} for {p}", judgment_score(p));
        }
    }

    #[test]
    fn judgment_score_each_of_six_signal_classes_en() {
        let cases: [(&str, fn(&JudgmentSignals) -> u32); 6] = [
            ("Compare the pros and cons of both approaches", |j| j.tradeoff),
            ("Decide the data model for the response", |j| j.interface),
            ("Define the acceptance criteria", |j| j.acceptance),
            ("Check backward compatibility", |j| j.compat),
            ("Review the permission boundary", |j| j.security),
            ("Assess the coupling at the module boundary", |j| j.architecture),
        ];
        for (p, get) in cases {
            let j = extract_judgment_signals(p);
            assert!(get(&j) > 0, "signal should fire for {p}: {j:?}");
            assert!(judgment_score(p) > 0.7, "got {} for {p}", judgment_score(p));
        }
    }

    #[test]
    fn judgment_score_no_judgment_simple_task_is_low() {
        let s = judgment_score("read the file src/main.rs and summarize it");
        assert!(s < 0.3, "no judgment signal + simple shape must be < 0.3, got {s}");
    }

    #[test]
    fn judgment_score_empty_is_zero() {
        assert_eq!(judgment_score(""), 0.0);
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib judgment_score`
Expected: 编译失败，`cannot find function judgment_score`。

- [x] **Step 3: 实现**

在 `heuristic.rs` 的 `complexity_score` 函数之后（`:112` 后）、`is_complex_task` 之前插入（§3.1–§3.3）：

```rust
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
            "取舍", "权衡", "比较", "对比", "方案 a", "方案 b", "哪个更好", "优缺点",
            "trade-off", "tradeoff", "weigh", "compare", "pros and cons", "which approach", "alternative",
        ],
    ),
    (
        "interface",
        &[
            "接口定义", "接口设计", "数据结构", "签名", "字段设计", "schema", "返回结构",
            "api design", "interface", "data model", "signature", "schema", "contract",
        ],
    ),
    (
        "acceptance",
        &[
            "验收", "怎样算完成", "done 的标准",
            "acceptance", "definition of done", "test plan",
        ],
    ),
    (
        "compat",
        &[
            "兼容", "迁移", "破坏性变更", "降级", "旧版本", "旧接口",
            "backward", "compat", "migration", "breaking change", "legacy",
        ],
    ),
    (
        "security",
        &[
            "安全", "权限", "鉴权", "越权", "注入", "审计日志",
            "security", "permission", "authz", "authentication", "injection", "audit log",
        ],
    ),
    (
        "architecture",
        &[
            "架构", "依赖关系", "模块边界", "耦合", "分层", "循环依赖",
            "architecture", "dependency graph", "module boundary", "coupling", "layered", "circular dependency",
        ],
    ),
    (
        "preset",
        &[
            "按以下步骤", "按方案实现", "照着", "参照已确定", "按既定", "严格按", "不要改动设计",
            "implement the following", "as designed", "as specified in", "follow the spec", "exactly as", "do not change the design",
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
```

更新文件头注释（`:1-10`）：加一段「[`judgment_score`] scores judgment density for tier routing; [`complexity_score`] is kept for `is_complex_task`」。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib heuristic`
Expected: 9 个旧测试 + 8 个新测试全部 PASS。

**词表核对注意**：若 `judgment_score_bulk_import_edit_not_high` 因 `extract_judgment_signals` 命中而失败，检查 `BULK_IMPORT_ZH` 中「改成」「路径」等词是否误中词表——当前词表无此二词，应通过。若 `judgment_score_each_of_six_signal_classes_en` 的 "Decide the data model for the response" 未命中 `interface`，确认 `"data model"` 在词表内（已在）。

- [x] **Step 5: 提交**

```bash
git add src/tools/meta/task/heuristic.rs
git commit -m "feat(heuristic): add judgment_score for judgment-density tier routing (complexity_score unchanged)"
```

勾选 `tasks.md` 4.1、4.2、4.4（4.4 的阈值核对由测试 `> 0.7` / `<= 0.6` / `< 0.3` 三条断言直接证明）。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 3: 判定链重构 `routing.rs`（tasks 2.1、2.2、2.3）

**Files:**
- Modify: `src/tools/meta/task/routing.rs`（整文件重写：模块注释、类型、`decide`、测试）

**Interfaces:**
- Consumes: Task 1 的 `ModelRoutingConfig::default_tier_for_type`；Task 2 的 `judgment_score`。
- Produces（后续任务依赖的精确签名）：
  - `pub enum TierRequest { Explicit(ModelTier), Unspecified }`
  - `pub enum RouteSource { Explicit, TypeDefault, Scored, Classified, Fallback }`
  - `pub enum FallbackReason { RoutingDisabled, NoTierModels, TierUnavailable(ModelTier), Borderline, ClassifierFailed }`
  - `pub enum ModelChoice { Explicit(ModelTier), TypeDefault(ModelTier), Scored(ModelTier), NeedsLlm { score: f64, fallback: FallbackReason }, Fallback(FallbackReason) }`
  - `impl ModelChoice { pub fn tier(&self) -> Option<ModelTier>; pub fn source(&self) -> RouteSource }`
  - `pub struct DecideInput<'a> { pub request: TierRequest, pub prompt: &'a str, pub subagent_type: &'a str }`
  - `pub fn decide(input: &DecideInput, routing: &ModelRoutingConfig, has_tier: impl Fn(ModelTier) -> bool) -> ModelChoice`
  - `pub fn score_only_tier(prompt: &str, routing: &ModelRoutingConfig, has_tier: impl Fn(ModelTier) -> bool) -> Option<ModelTier>`
  - `impl TierRequest { pub fn from_fields(model_tier: Option<ModelTier>, use_small_model: Option<bool>) -> Self }`
  - 删除 `tier_or_medium()`（唯一调用方 `task.rs:920` 在 Task 4 改掉；本任务提交后 `task.rs` 暂时编译失败也可接受——但为保持每步可编译，**本任务同时在 `task.rs:886-921` 做最小适配**：见 Step 3 末尾）。

- [x] **Step 1: 写失败测试**

把 `routing.rs` 的 `mod tests` 整体替换为：

```rust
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
        DecideInput { request, prompt, subagent_type }
    }

    const SIMPLE: &str = "read the file";
    const COMPLEX_SHAPE: &str = "1. a\n2. b\n3. c\n4. d\n5. e";
    const JUDGMENT: &str = "比较两种方案的取舍并决定接口签名";

    // ── 1. 显式指定 ────────────────────────────────────────────────

    #[test]
    fn explicit_true_wins_over_everything() {
        let c = decide(&input(TierRequest::Explicit(ModelTier::Light), SIMPLE, "plan"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Light));
    }

    #[test]
    fn explicit_tier_overrides_type_default() {
        let c = decide(&input(TierRequest::Explicit(ModelTier::Light), JUDGMENT, "plan"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Light));
    }

    #[test]
    fn explicit_medium_routes_medium() {
        let c = decide(&input(TierRequest::Explicit(ModelTier::Medium), SIMPLE, "general-purpose"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Medium));
    }

    #[test]
    fn explicit_tier_unavailable_falls_back() {
        let c = decide(
            &input(TierRequest::Explicit(ModelTier::Medium), SIMPLE, "general-purpose"),
            &routing(),
            |t| t != ModelTier::Medium,
        );
        assert_eq!(c, ModelChoice::Fallback(FallbackReason::TierUnavailable(ModelTier::Medium)));
    }

    #[test]
    fn explicit_tier_wins_even_when_routing_disabled() {
        let mut cfg = routing();
        cfg.enabled = false;
        let c = decide(&input(TierRequest::Explicit(ModelTier::Heavy), SIMPLE, "explore"), &cfg, all_tiers);
        assert_eq!(c, ModelChoice::Explicit(ModelTier::Heavy));
    }

    // ── 2. 路由关闭 ────────────────────────────────────────────────

    #[test]
    fn routing_disabled_falls_back_even_with_type_default() {
        let mut cfg = routing();
        cfg.enabled = false;
        let c = decide(&input(TierRequest::Unspecified, SIMPLE, "explore"), &cfg, all_tiers);
        assert_eq!(c, ModelChoice::Fallback(FallbackReason::RoutingDisabled));
    }

    // ── 3. 无档位模型 ──────────────────────────────────────────────

    #[test]
    fn no_tier_models_falls_back() {
        let c = decide(&input(TierRequest::Unspecified, COMPLEX_SHAPE, "general-purpose"), &routing(), |_| false);
        assert_eq!(c, ModelChoice::Fallback(FallbackReason::NoTierModels));
    }

    // ── 4. 类型默认 ────────────────────────────────────────────────

    #[test]
    fn type_default_explore_light_plan_heavy() {
        let c = decide(&input(TierRequest::Unspecified, COMPLEX_SHAPE, "explore"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::TypeDefault(ModelTier::Light));
        let c = decide(&input(TierRequest::Unspecified, SIMPLE, "plan"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::TypeDefault(ModelTier::Heavy));
        let c = decide(&input(TierRequest::Unspecified, SIMPLE, "root-cause"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::TypeDefault(ModelTier::Medium));
    }

    #[test]
    fn type_default_unavailable_falls_back_without_scoring() {
        // plan 的默认是 heavy；组内没有 heavy → 直接 Fallback，即使 prompt 是高分判断类。
        let c = decide(&input(TierRequest::Unspecified, JUDGMENT, "plan"), &routing(), |t| t != ModelTier::Heavy);
        assert_eq!(c, ModelChoice::Fallback(FallbackReason::TierUnavailable(ModelTier::Heavy)));
    }

    #[test]
    fn general_purpose_and_unknown_types_go_to_scoring() {
        let c = decide(&input(TierRequest::Unspecified, JUDGMENT, "general-purpose"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::Scored(ModelTier::Heavy));
        let c = decide(&input(TierRequest::Unspecified, JUDGMENT, "some-unknown-type"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::Scored(ModelTier::Heavy));
    }

    // ── 5. 打分 ────────────────────────────────────────────────────

    #[test]
    fn scored_low_to_light() {
        let c = decide(&input(TierRequest::Unspecified, SIMPLE, "general-purpose"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::Scored(ModelTier::Light));
    }

    #[test]
    fn scored_high_to_heavy() {
        let c = decide(&input(TierRequest::Unspecified, JUDGMENT, "general-purpose"), &routing(), all_tiers);
        assert_eq!(c, ModelChoice::Scored(ModelTier::Heavy));
    }

    #[test]
    fn borderline_is_needs_llm() {
        // 8 文件批量改：无判断信号、形状封顶 0.48 → 边界带
        let p = "把 `src/a.rs`、`src/b.rs`、`src/c.rs`、`src/d.rs`、`src/e.rs`、`src/f.rs`、`src/g.rs`、`src/h.rs` 这 8 个文件的 import 路径从 `old_mod` 改成 `new_mod`";
        match decide(&input(TierRequest::Unspecified, p, "general-purpose"), &routing(), all_tiers) {
            ModelChoice::NeedsLlm { score, fallback } => {
                assert!((0.3..=0.7).contains(&score), "got {score}");
                assert_eq!(fallback, FallbackReason::Borderline);
            }
            other => panic!("expected NeedsLlm, got {other:?}"),
        }
    }

    #[test]
    fn low_score_without_light_is_needs_llm() {
        // 高分但无 heavy：不降级到 light，交调用方回退
        let c = decide(&input(TierRequest::Unspecified, JUDGMENT, "general-purpose"), &routing(), |t| t != ModelTier::Heavy);
        assert!(matches!(c, ModelChoice::NeedsLlm { fallback: FallbackReason::Borderline, .. }));
    }

    // ── 旧布尔映射 ─────────────────────────────────────────────────

    #[test]
    fn legacy_false_is_unspecified_not_heavy() {
        let r = TierRequest::from_fields(None, Some(false));
        assert_eq!(r, TierRequest::Unspecified);
        // 复杂形状 + false + general-purpose：不升 heavy，落边界带
        let c = decide(&input(r, COMPLEX_SHAPE, "general-purpose"), &routing(), all_tiers);
        assert!(matches!(c, ModelChoice::NeedsLlm { .. }));
    }

    #[test]
    fn legacy_true_is_explicit_light() {
        assert_eq!(TierRequest::from_fields(None, Some(true)), TierRequest::Explicit(ModelTier::Light));
    }

    #[test]
    fn model_tier_wins_over_legacy_bool() {
        let r = TierRequest::from_fields(Some(ModelTier::Heavy), Some(true));
        assert_eq!(r, TierRequest::Explicit(ModelTier::Heavy));
    }

    #[test]
    fn no_fields_is_unspecified() {
        assert_eq!(TierRequest::from_fields(None, None), TierRequest::Unspecified);
    }

    // ── score_only_tier（delegate 路径） ───────────────────────────

    #[test]
    fn score_only_tier_borderline_is_none() {
        let p = "把 `src/a.rs`、`src/b.rs`、`src/c.rs`、`src/d.rs`、`src/e.rs`、`src/f.rs`、`src/g.rs`、`src/h.rs` 这 8 个文件的 import 路径从 `old_mod` 改成 `new_mod`";
        assert_eq!(score_only_tier(p, &routing(), all_tiers), None);
    }

    #[test]
    fn score_only_tier_decisive_scores() {
        assert_eq!(score_only_tier(SIMPLE, &routing(), all_tiers), Some(ModelTier::Light));
        assert_eq!(score_only_tier(JUDGMENT, &routing(), all_tiers), Some(ModelTier::Heavy));
    }

    #[test]
    fn score_only_tier_disabled_or_unavailable_is_none() {
        let mut cfg = routing();
        cfg.enabled = false;
        assert_eq!(score_only_tier(JUDGMENT, &cfg, all_tiers), None);
        assert_eq!(score_only_tier(JUDGMENT, &routing(), |t| t != ModelTier::Heavy), None);
    }

    // ── source / tier 访问器 ───────────────────────────────────────

    #[test]
    fn model_choice_accessors() {
        assert_eq!(ModelChoice::Explicit(ModelTier::Light).tier(), Some(ModelTier::Light));
        assert_eq!(ModelChoice::Explicit(ModelTier::Light).source(), RouteSource::Explicit);
        assert_eq!(ModelChoice::TypeDefault(ModelTier::Heavy).source(), RouteSource::TypeDefault);
        assert_eq!(ModelChoice::Scored(ModelTier::Light).source(), RouteSource::Scored);
        assert_eq!(ModelChoice::NeedsLlm { score: 0.5, fallback: FallbackReason::Borderline }.tier(), None);
        assert_eq!(ModelChoice::NeedsLlm { score: 0.5, fallback: FallbackReason::Borderline }.source(), RouteSource::Fallback);
        assert_eq!(ModelChoice::Fallback(FallbackReason::NoTierModels).tier(), None);
        assert_eq!(ModelChoice::Fallback(FallbackReason::NoTierModels).source(), RouteSource::Fallback);
    }
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib routing::`
Expected: 编译失败，`TierRequest` / `DecideInput` 未定义。

- [x] **Step 3: 实现**

把 `routing.rs` 的 `use` 之后、`#[cfg(test)]` 之前的全部内容替换为（§2.1–§2.3、§6.3、§6.4）：

```rust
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
    NeedsLlm { score: f64, fallback: FallbackReason },
    /// Use the session's current model; do not call `endpoint_for_tier`.
    Fallback(FallbackReason),
}

impl ModelChoice {
    pub fn tier(&self) -> Option<ModelTier> {
        match self {
            ModelChoice::Explicit(t) | ModelChoice::TypeDefault(t) | ModelChoice::Scored(t) => Some(*t),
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
    ModelChoice::NeedsLlm { score, fallback: FallbackReason::Borderline }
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
```

模块注释（`:1-11`）改为描述新优先级链；`use` 行把 `complexity_score` 改为 `judgment_score`。

**最小适配 `task.rs:886-921`**（让本任务提交后仍可编译；Task 4 再做完整改造）：把 `other => other.tier_or_medium(),` 改为 `other => other.tier().unwrap_or(crate::config::models::ModelTier::Medium),`。这一行是临时的，Task 4 会整段替换。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib routing:: && cargo test -p wgenty_code --lib task::tests`
Expected: routing 新测试 20 个 PASS；`task::tests` 现有测试 PASS（它们只测 `is_complex_task`，不受影响）。

- [x] **Step 5: 提交**

```bash
git add src/tools/meta/task/routing.rs src/tools/meta/task.rs
git commit -m "refactor(routing): tier chain explicit > type-default > judgment score > session model"
```

勾选 `tasks.md` 2.1、2.2、2.3。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 4: `task` 工具——schema、解析、调用点、日志（tasks 3.1、3.2、3.3、3.5）

**Files:**
- Modify: `src/tools/meta/task.rs:582-585`（schema）、`:860-930`（路由块）
- Test: `src/tools/meta/task/tests.rs`（末尾追加）

**Interfaces:**
- Consumes: Task 3 的 `TierRequest`、`DecideInput`、`ModelChoice`、`decide`。
- Produces: `fn parse_tier_request(input: &serde_json::Value) -> Result<TierRequest, ToolError>`（私有，`task.rs` 内）。

- [x] **Step 1: 写失败测试**

`src/tools/meta/task/tests.rs` 末尾追加：

```rust
// ── model_tier parsing ─────────────────────────────────────────────

#[test]
fn parse_tier_request_explicit_values() {
    use crate::config::models::ModelTier;
    use crate::tools::meta::task::routing::TierRequest;
    use super::parse_tier_request;
    assert_eq!(parse_tier_request(&serde_json::json!({"model_tier": "light"})).unwrap(), TierRequest::Explicit(ModelTier::Light));
    assert_eq!(parse_tier_request(&serde_json::json!({"model_tier": "heavy"})).unwrap(), TierRequest::Explicit(ModelTier::Heavy));
    assert_eq!(parse_tier_request(&serde_json::json!({"model_tier": " medium "})).unwrap(), TierRequest::Explicit(ModelTier::Medium));
}

#[test]
fn parse_tier_request_invalid_value_lists_options() {
    use super::parse_tier_request;
    let err = parse_tier_request(&serde_json::json!({"model_tier": "ultra"})).unwrap_err();
    assert!(err.message.contains("light") && err.message.contains("medium") && err.message.contains("heavy"), "{}", err.message);
    assert!(err.code.as_deref() == Some("invalid_param"));
    // 非字符串也拒绝
    assert!(parse_tier_request(&serde_json::json!({"model_tier": true})).is_err());
}

#[test]
fn parse_tier_request_legacy_bool_mapping() {
    use crate::config::models::ModelTier;
    use crate::tools::meta::task::routing::TierRequest;
    use super::parse_tier_request;
    assert_eq!(parse_tier_request(&serde_json::json!({"use_small_model": true})).unwrap(), TierRequest::Explicit(ModelTier::Light));
    assert_eq!(parse_tier_request(&serde_json::json!({"use_small_model": false})).unwrap(), TierRequest::Unspecified);
    assert_eq!(parse_tier_request(&serde_json::json!({})).unwrap(), TierRequest::Unspecified);
    // 同时出现：新字段优先
    assert_eq!(
        parse_tier_request(&serde_json::json!({"use_small_model": true, "model_tier": "heavy"})).unwrap(),
        TierRequest::Explicit(ModelTier::Heavy)
    );
}

#[test]
fn task_schema_declares_model_tier_and_deprecates_use_small_model() {
    let tool = TaskTool::new(
        std::sync::Arc::new(std::sync::RwLock::new(Settings::default())),
        /* coordinator */ unimplemented_placeholder(),
    );
    let _ = tool;
}
```

**注意**：最后一个测试里的 `unimplemented_placeholder()` 需要替换成 `task/tests.rs` 里现有 schema 测试的构造方式——查 `test_token_budget_schema_description_is_accurate`（`:447`）怎么构造 `TaskTool`，照抄，然后：

```rust
    let schema = tool.input_schema();
    let mt = &schema["properties"]["model_tier"];
    assert_eq!(mt["type"], "string");
    assert_eq!(mt["enum"], serde_json::json!(["light", "medium", "heavy"]));
    let usm = &schema["properties"]["use_small_model"]["description"].as_str().unwrap();
    assert!(usm.contains("DEPRECATED"), "{usm}");
    assert!(usm.contains("model_tier"), "{usm}");
    assert!(!usm.contains("Default: false"), "{usm}");
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib parse_tier_request`
Expected: 编译失败，`parse_tier_request` 未定义。

- [x] **Step 3: 实现**

(a) schema（`task.rs:582-585` 替换，§2.7）：

```rust
                "model_tier": {
                    "type": "string",
                    "enum": ["light", "medium", "heavy"],
                    "description": "Model tier for this subagent: 'light' (fast/cheap, for mechanical work with a clear spec), 'medium' (balanced), 'heavy' (strong reasoning, for design judgment). Omit to let auto-routing decide (type default, then prompt scoring, then the session's current model)."
                },
                "use_small_model": {
                    "type": "boolean",
                    "description": "DEPRECATED — use model_tier instead. true is equivalent to model_tier: \"light\". false no longer upgrades to a heavy model; it means \"not specified\"."
                },
```

(b) 新增 `parse_tier_request`（放在 `resolve_spawn_limits` 附近，§2.5）：

```rust
/// Parse `model_tier` + legacy `use_small_model` into a [`routing::TierRequest`].
/// Invalid `model_tier` → error listing the valid values (schema enums are
/// not enforced by every provider).
fn parse_tier_request(input: &serde_json::Value) -> Result<routing::TierRequest, ToolError> {
    if let Some(v) = input.get("model_tier") {
        let tier = match v.as_str().map(str::trim) {
            Some("light") => Some(crate::config::models::ModelTier::Light),
            Some("medium") => Some(crate::config::models::ModelTier::Medium),
            Some("heavy") => Some(crate::config::models::ModelTier::Heavy),
            _ => None,
        };
        return match tier {
            Some(t) => Ok(routing::TierRequest::Explicit(t)),
            None => Err(ToolError::coded(
                format!("invalid model_tier {v}; expected one of: light, medium, heavy"),
                "invalid_param",
            )),
        };
    }
    let legacy = input.get("use_small_model").and_then(|v| v.as_bool());
    Ok(routing::TierRequest::from_fields(None, legacy))
}
```

(c) 路由块（`:860-930`）替换为（§2.4）：

```rust
        // Resolve the model for this subagent (see `routing::decide`):
        //   explicit model_tier → type default → judgment score (+ classifier)
        //   → session's current model. `Fallback` never calls endpoint_for_tier.
        let tier_request = parse_tier_request(&input)?;
        let models = &settings.models;
        let routing_cfg = &models.routing;
        let has_light = models.has_tier(crate::config::models::ModelTier::Light);
        let has_heavy = models.has_tier(crate::config::models::ModelTier::Heavy);

        let choice = routing::decide(
            &routing::DecideInput {
                request: tier_request,
                prompt: &full_prompt,
                subagent_type: _subagent_type,
            },
            routing_cfg,
            |t| models.has_tier(t),
        );

        let (tier, source): (Option<crate::config::models::ModelTier>, routing::RouteSource) = match &choice {
            routing::ModelChoice::NeedsLlm { .. } if routing_cfg.llm_fallback => {
                // Borderline + LLM fallback enabled: ask the small model for a
                // sharper score. Indeterminate or failed → session model.
                let classifier_client = ApiClient::new(settings.small_model_settings())
                    .with_usage_context(
                        crate::usage::UsageContext::main(session_id.clone())
                            .with_purpose(crate::usage::UsagePurpose::Rlm),
                    );
                match crate::tools::meta::rlm::classifier::classify_complexity(
                    &classifier_client,
                    &full_prompt,
                )
                .await
                {
                    Ok(score) if score < routing_cfg.boundary_low && has_light => {
                        (Some(crate::config::models::ModelTier::Light), routing::RouteSource::Classified)
                    }
                    Ok(score) if score > routing_cfg.boundary_high && has_heavy => {
                        (Some(crate::config::models::ModelTier::Heavy), routing::RouteSource::Classified)
                    }
                    Ok(_) => (None, routing::RouteSource::Fallback),
                    Err(e) => {
                        tracing::debug!(
                            target: "routing",
                            error = %e,
                            "LLM complexity classifier failed, falling back to session model"
                        );
                        (None, routing::RouteSource::Fallback)
                    }
                }
            }
            other => (other.tier(), other.source()),
        };

        let tier_endpoint = match tier {
            Some(t) => models.endpoint_for_tier(t),
            None => models.main.clone(),
        };
        tracing::debug!(
            target: "routing",
            tier = ?tier,
            source = ?source,
            fallback_reason = ?choice.fallback_reason(),
            model = %tier_endpoint.name,
            subagent_type = _subagent_type,
            "subagent model routed"
        );
```

把 `// Priority chain …` 旧注释块（`:861-871`）一并替换。`session_id` 变量名沿用当前作用域。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib task::tests`
Expected: 全部 PASS（含新增 4 条 + 既有 `is_complex_task` 5 条不变）。

- [x] **Step 5: 提交**

```bash
git add src/tools/meta/task.rs src/tools/meta/task/tests.rs
git commit -m "feat(task): add model_tier param, deprecate use_small_model, route Fallback to session model"
```

勾选 `tasks.md` 3.1、3.2、3.3、3.5。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 5: `lenient_json` 宽松解析 `model_tier`（tasks 3.4）

**Files:**
- Modify: `src/utils/lenient_json.rs:135-153`（字符串字段表）
- Test: 同文件 `mod tests`

- [x] **Step 1: 写失败测试**

`mod tests` 末尾追加：

```rust
    #[test]
    fn test_extract_model_tier_from_truncated_json() {
        let raw = r#"{"prompt": "do the thing", "model_tier": "heavy", "subagent_type": "explore""#;
        let (val, err) = parse_tool_args_lenient(raw, "task");
        assert!(err.is_some());
        assert_eq!(val["model_tier"].as_str(), Some("heavy"));
        assert_eq!(val["subagent_type"].as_str(), Some("explore"));
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib test_extract_model_tier`
Expected: FAIL，`val["model_tier"]` 为 Null。

- [x] **Step 3: 实现**

`extract_partial_fields` 的字符串字段数组（`:135-153`）在 `"subagent_type",` 后加一行 `"model_tier",`。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib lenient_json`
Expected: PASS。

- [x] **Step 5: 提交**

```bash
git add src/utils/lenient_json.rs
git commit -m "feat(lenient_json): recover model_tier from truncated task args"
```

勾选 `tasks.md` 3.4。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 6: 分类器提示词改为判断密度（tasks 4.3）

**Files:**
- Modify: `src/tools/meta/rlm/classifier.rs:1-10`（模块注释）、`:15-30`（fn 注释 + 提示词）
- Test: 同文件新增 `#[cfg(test)] mod tests`

- [x] **Step 1: 写失败测试**

文件末尾追加：

```rust
#[cfg(test)]
mod tests {
    #[test]
    fn prompt_describes_judgment_density_not_step_count() {
        let (sys, _user) = super::build_prompts("anything");
        let s = sys.to_lowercase();
        assert!(s.contains("judgment"), "system prompt must mention judgment: {sys}");
        assert!(s.contains("trade-off"), "must describe living with trade-offs: {sys}");
        for banned in ["multi-step", "cross-file", "number of steps"] {
            assert!(!s.contains(banned), "system prompt must not describe shape: found {banned}");
        }
    }
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib classifier::`
Expected: 编译失败，`build_prompts` 未定义。

- [x] **Step 3: 实现**

把 `classify_complexity` 内联的 `sys` / `user` 提取为（§5.1）：

```rust
/// Build the (system, user) prompt pair. Extracted for testability.
fn build_prompts(snippet: &str) -> (String, String) {
    let sys = "You are a task classifier for an AI coding agent. Given a task prompt, output ONLY a \
               JSON object with a single field \"score\" in [0.0, 1.0], where 0.0 = executing an \
               already-decided plan with no choices to make (apply given steps, run commands, \
               mechanical edits) and 1.0 = work that requires comparing approaches and living with \
               the trade-offs (design decisions, interface choices, compatibility or security \
               trade-offs). Judge the degree of judgment the task demands, not the number of steps \
               or files involved. No explanation, no markdown.";
    let user = format!("Rate how much judgment this task requires:\n\n{snippet}\n\nJSON:");
    (sys.to_string(), user)
}
```

`classify_complexity` 改为 `let (sys, user) = build_prompts(&snippet); let messages = vec![ChatMessage::system(&sys), ChatMessage::user(&user)];`。

模块注释（`:1-10`）改为「LLM-based judgment-density classifier — the fallback for borderline `task::heuristic::judgment_score` values … two ends: execute an already-decided plan ↔ compare approaches and live with trade-offs」，链接改为 `crate::tools::meta::task::heuristic::judgment_score`。函数注释（`:15-18`）同步。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib classifier::`
Expected: PASS。

- [x] **Step 5: 提交**

```bash
git add src/tools/meta/rlm/classifier.rs
git commit -m "feat(classifier): score judgment density instead of step/file counts"
```

勾选 `tasks.md` 4.3。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 7: `Planner` 接收客户端、`SubTask.model_tier`、提示词（tasks 5.2、5.3）

**Files:**
- Modify: `src/tools/meta/rlm/planner.rs`（整文件相关段：`:12-29` 结构体、`:40-49` plan 签名+客户端、`:60-68` 示例、`:131-150` 解析、`:183-194` replan 签名+客户端、`:252` schema、`:329-350` 解析）
- Test: 同文件新增 `#[cfg(test)] mod tests`

**Interfaces:**
- Produces: `SubTask { pub prompt: String, pub use_small_model: bool, pub model_tier: Option<ModelTier>, pub depends_on: Vec<usize> }`；`ReplacementSubTask` 同加 `model_tier`；`pub async fn plan(client: &ApiClient, task: &str, context: &str) -> Result<Vec<SubTask>, String>`；`pub async fn replan_incremental(client: &ApiClient, original_plan: &[SubTask], replace_ids: &[usize], failure_reasons: &HashMap<usize, String>, partial_results: &HashMap<usize, String>) -> Result<Vec<ReplacementSubTask>, String>`；`fn parse_model_tier(value: &serde_json::Value) -> Option<ModelTier>`（私有）。

- [x] **Step 1: 写失败测试**

文件末尾追加：

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::models::ModelTier;

    #[test]
    fn parse_model_tier_valid_invalid_absent() {
        assert_eq!(parse_model_tier(&serde_json::json!({"model_tier":"light"})), Some(ModelTier::Light));
        assert_eq!(parse_model_tier(&serde_json::json!({"model_tier":" heavy "})), Some(ModelTier::Heavy));
        assert_eq!(parse_model_tier(&serde_json::json!({"model_tier":"ultra"})), None, "planner output is LLM-generated: invalid → unspecified");
        assert_eq!(parse_model_tier(&serde_json::json!(true)), None);
        assert_eq!(parse_model_tier(&serde_json::json!(null)), None);
    }

    #[test]
    fn plan_prompt_mentions_model_tier_and_deprecates_use_small_model() {
        let p = plan_prompt("t", "c");
        assert!(p.contains("\"model_tier\""));
        assert!(p.contains("deprecated, use model_tier"));
    }

    #[test]
    fn replan_prompt_mentions_model_tier() {
        let plan = vec![SubTask { prompt: "x".into(), use_small_model: false, model_tier: None, depends_on: vec![] }];
        let p = replan_prompt(&plan, &[0], &HashMap::new(), &HashMap::new());
        assert!(p.contains("\"model_tier\""));
    }
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib planner::`
Expected: 编译失败。

- [x] **Step 3: 实现**

(a) 结构体（`:12-29`）：

```rust
#[derive(Debug, Clone)]
pub struct SubTask {
    pub prompt: String,
    /// Legacy boolean kept for parse compatibility and replan context rendering.
    pub use_small_model: bool,
    /// Explicit tier from the planner (`model_tier`), `None` = let runtime score.
    pub model_tier: Option<crate::config::models::ModelTier>,
    pub depends_on: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct ReplacementSubTask {
    pub replaces_id: usize,
    pub prompt: String,
    pub use_small_model: bool,
    pub model_tier: Option<crate::config::models::ModelTier>,
    pub depends_on: Vec<usize>,
}
```

(b) `plan` 签名与客户端（`:40-49`）：

```rust
    pub async fn plan(
        client: &ApiClient,
        task: &str,
        context: &str,
    ) -> Result<Vec<SubTask>, String> {
        let planner_prompt = plan_prompt(task, context);
```

删除 `let planner_client = ApiClient::new(...)...` 块；下方 `planner_client.chat(` 改为 `client.chat(`。把 `format!(r#"..."#)` 提取为 `fn plan_prompt(task: &str, context: &str) -> String`（把 `{task}`/`{context}` 占位保持不变）。

(c) 示例（`:60-68`）改为：

```
<example>
Input: "Refactor the authentication module to use JWT tokens"
Output: [
  {{"prompt": "Read and analyze the current auth module in src/auth/ to understand the existing flow, data structures, and dependencies", "model_tier": "light", "depends_on": []}},
  {{"prompt": "Compare JWT library options for this project - weigh the trade-offs, check dependencies in Cargo.toml and recommend a crate", "model_tier": "heavy", "depends_on": []}},
  {{"prompt": "Implement the JWT token generation and verification logic in a new src/auth/jwt.rs module as designed. Include token creation with claims, expiry, and refresh token support", "model_tier": "light", "use_small_model": true, "depends_on": [0, 1]}},
  {{"prompt": "Update the login endpoint to return JWT tokens instead of session cookies, and add middleware for token validation", "model_tier": "medium", "depends_on": [2]}}
]
</example>
```

Rules 段追加（§6.5）：

```
- Set "model_tier" per sub-task: "heavy" for sub-tasks that need design judgment (comparing approaches, deciding interfaces, compatibility calls), "light" for mechanical work with a clear spec, "medium" otherwise. Omit it to let the runtime score the prompt. "use_small_model" is deprecated, use model_tier.
```

(d) 解析（`:126-150`）：在 `let use_small_model = …` 后加 `let model_tier = parse_model_tier(value);`（注意此处 `value` 是 `&serde_json::Value`，`.get()` 调用方式不变），`SubTask { prompt, use_small_model, model_tier, depends_on }`。新增：

```rust
/// Planner output is LLM-generated: an invalid tier is treated as
/// unspecified (never an error), unlike the `task` tool's input.
fn parse_model_tier(value: &serde_json::Value) -> Option<crate::config::models::ModelTier> {
    match value.get("model_tier").and_then(|s| s.as_str()).map(str::trim) {
        Some("light") => Some(crate::config::models::ModelTier::Light),
        Some("medium") => Some(crate::config::models::ModelTier::Medium),
        Some("heavy") => Some(crate::config::models::ModelTier::Heavy),
        _ => None,
    }
}
```

(e) `replan_incremental` 签名（`:183-194`）：

```rust
    pub async fn replan_incremental(
        client: &ApiClient,
        original_plan: &[SubTask],
        replace_ids: &[usize],
        failure_reasons: &HashMap<usize, String>,
        partial_results: &HashMap<usize, String>,
    ) -> Result<Vec<ReplacementSubTask>, String> {
```

删除 `let replanner_client = ApiClient::new(...)` 块；`replanner_client.chat(` → `client.chat(`；`format!(r#"..."#)` 提取为 `fn replan_prompt(original_plan: &[SubTask], replace_ids: &[usize], failure_reasons: &HashMap<usize, String>, partial_results: &HashMap<usize, String>) -> String`。Output schema 行（`:252`）改为：

```
[{{"replaces_id": <id>, "prompt": "...", "model_tier": "light|medium|heavy", "depends_on": [<preserved_id>, ...]}}]
```

替换解析（`:329-350`）同样加 `let model_tier = parse_model_tier(value);` 并填入结构体。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib planner::`
Expected: 3 个新测试 PASS。此时 `pipeline.rs:130` 与 `:620` 的调用会编译失败（签名变了）——这是预期的，**本任务不提交**，直接进入 Task 8 修复后一起提交；或者如果希望每步可编译，先把 Task 8 Step 3(a) 的两处调用改掉再提交。

- [x] **Step 5: 提交（与 Task 8 合并）**

见 Task 8。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 8: `pipeline.rs` 五阶段客户端（tasks 5.1、5.4）

**Files:**
- Modify: `src/tools/meta/rlm/pipeline.rs:129-185`（规划调用 + 客户端构造）、`:239-245`（执行选客户端）、`:620-627`（重规划调用）、`:676-683`（替换执行选客户端）、`:936`（聚合）、测试里所有 `SubTask {` / `ReplacementSubTask {` 字面量（`:1183-1250`）加 `model_tier: None`
- Test: 同文件 `mod tests` 追加

**Interfaces:**
- Consumes: Task 3 的 `score_only_tier`、`TierRequest`；Task 7 的 `Planner::plan(client, task, context)`、`SubTask.model_tier`。
- Produces: `fn client_for_endpoint(settings: &Settings, endpoint: crate::config::models::ModelEndpoint, session_id: &str) -> ApiClient`；`fn tier_for_subtask(settings: &Settings, request: TierRequest, prompt: &str) -> Option<ModelTier>`；`fn planner_endpoint(settings: &Settings) -> ModelEndpoint`（三个都是私有 fn，可单测）。

- [x] **Step 1: 写失败测试**

`mod tests` 内追加：

```rust
    fn settings_with_tiers(light: bool, heavy: bool) -> Settings {
        let mut s = Settings::default();
        s.models.profiles.clear();
        s.models.providers.clear();
        if light {
            s.models.profiles.insert("lite".into(), crate::config::models::ModelEndpoint {
                name: "lite-model".into(), tier: Some(ModelTier::Light), ..Default::default()
            });
        }
        if heavy {
            s.models.profiles.insert("strong".into(), crate::config::models::ModelEndpoint {
                name: "strong-model".into(), tier: Some(ModelTier::Heavy), ..Default::default()
            });
        }
        s
    }

    #[test]
    fn planner_endpoint_is_heavy_when_available_else_main() {
        let s = settings_with_tiers(true, true);
        assert_eq!(planner_endpoint(&s).name, "strong-model");
        let s = settings_with_tiers(true, false);
        assert_eq!(planner_endpoint(&s).name, s.models.main.name);
    }

    #[test]
    fn tier_for_subtask_explicit_tier_wins_and_unavailable_falls_back() {
        let s = settings_with_tiers(true, true);
        assert_eq!(tier_for_subtask(&s, TierRequest::Explicit(ModelTier::Heavy), "read"), Some(ModelTier::Heavy));
        let s = settings_with_tiers(true, false);
        assert_eq!(tier_for_subtask(&s, TierRequest::Explicit(ModelTier::Heavy), "read"), None, "explicit heavy without heavy profile → session model");
    }

    #[test]
    fn tier_for_subtask_unspecified_scores_without_classifier() {
        let s = settings_with_tiers(true, true);
        assert_eq!(tier_for_subtask(&s, TierRequest::Unspecified, "read the file"), Some(ModelTier::Light));
        assert_eq!(tier_for_subtask(&s, TierRequest::Unspecified, "比较两种方案的取舍并决定接口签名"), Some(ModelTier::Heavy));
        let bulk = "把 `src/a.rs`、`src/b.rs`、`src/c.rs`、`src/d.rs`、`src/e.rs`、`src/f.rs`、`src/g.rs`、`src/h.rs` 这 8 个文件的 import 路径从 `old_mod` 改成 `new_mod`";
        assert_eq!(tier_for_subtask(&s, TierRequest::Unspecified, bulk), None, "borderline → session model, no classifier");
    }

    #[test]
    fn tier_for_subtask_legacy_small_model_is_light() {
        let s = settings_with_tiers(true, true);
        let r = TierRequest::from_fields(None, Some(true));
        assert_eq!(tier_for_subtask(&s, r, "compare approaches and decide the interface"), Some(ModelTier::Light));
    }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code --lib tier_for_subtask`
Expected: 编译失败。

- [x] **Step 3: 实现**

(a) 规划调用（`:129-130`）替换：

```rust
    let planner_client = client_for_endpoint(
        settings,
        planner_endpoint(settings),
        caller.session_id.as_str(),
    );
    let sub_tasks: Vec<SubTask> = Planner::plan(&planner_client, task, context).await?;
```

(b) 删除 `:145-185` 整个「Executor phase … small_client」块（含 `heavy_endpoint` / `light_endpoint` / `main_client` / `small_client` 构造），换成：

```rust
    // ── Executor phase ────────────────────────────────────────────────
    // Per-sub-task client: explicit tier → scored tier → session model.
    // No pre-built heavy/light clients: a heavy endpoint existing must not
    // lift the execution phase as a whole.
```

(c) 新增三个私有 fn（放在 `run_rlm_pipeline` 之前）：

```rust
/// Build an RLM-usage client whose `models.main` is `endpoint`.
fn client_for_endpoint(
    settings: &Settings,
    endpoint: crate::config::models::ModelEndpoint,
    session_id: &str,
) -> ApiClient {
    let mut s = settings.clone();
    s.models.main = endpoint;
    ApiClient::new(s).with_usage_context(
        crate::usage::UsageContext::main(session_id).with_purpose(crate::usage::UsagePurpose::Rlm),
    )
}

/// Planner / replanner model: heavy when a heavy tier exists, else session model.
fn planner_endpoint(settings: &Settings) -> crate::config::models::ModelEndpoint {
    if settings.models.has_tier(ModelTier::Heavy) {
        settings.models.endpoint_for_tier(ModelTier::Heavy)
    } else {
        tracing::warn!(target: "rlm", phase = "plan", "No heavy-tier model configured, planner uses session model");
        settings.models.main.clone()
    }
}

/// Sub-task tier: explicit (if available) → score-only (no classifier) → None.
fn tier_for_subtask(settings: &Settings, request: TierRequest, prompt: &str) -> Option<ModelTier> {
    match request {
        TierRequest::Explicit(t) if settings.models.has_tier(t) => Some(t),
        TierRequest::Explicit(_) => None,
        TierRequest::Unspecified => score_only_tier(prompt, &settings.models.routing, |t| settings.models.has_tier(t)),
    }
}
```

(d) 执行循环（`:239-245`）：

```rust
                let prompt = task_def.prompt.clone();
                let request = TierRequest::from_fields(task_def.model_tier, Some(task_def.use_small_model));
                let client = match tier_for_subtask(settings, request, &prompt) {
                    Some(t) => client_for_endpoint(settings, settings.models.endpoint_for_tier(t), caller.session_id.as_str()),
                    None => client_for_endpoint(settings, settings.models.main.clone(), caller.session_id.as_str()),
                };
```

(e) 重规划调用（`:620-627`）：

```rust
            let replanner_client = client_for_endpoint(settings, planner_endpoint(settings), caller.session_id.as_str());
            let replacements = match Planner::replan_incremental(
                &replanner_client,
                &sub_tasks,
                &replace_ids,
                &failure_reasons,
                &partial_results,
            )
```

(f) 替换执行（`:676-683`）：

```rust
                let replaces_id = repl.replaces_id;
                let prompt = repl.prompt.clone();
                let request = TierRequest::from_fields(repl.model_tier, Some(repl.use_small_model));
                let client = match tier_for_subtask(settings, request, &prompt) {
                    Some(t) => client_for_endpoint(settings, settings.models.endpoint_for_tier(t), caller.session_id.as_str()),
                    None => client_for_endpoint(settings, settings.models.main.clone(), caller.session_id.as_str()),
                };
```

(g) 聚合（`:936`）：`main_client.chat(` → `client_for_endpoint(settings, settings.models.main.clone(), caller.session_id.as_str()).chat(`。

(h) 顶部 `use`：加 `use crate::tools::meta::task::routing::{score_only_tier, TierRequest};`。**前置**：`src/tools/meta/task.rs:49` 的 `mod routing;` 须改为 `pub(crate) mod routing;`，否则 `E0603` 私有模块错误——把这一行纳入本任务改动范围。，`ModelTier` 已在函数内 `use`，提到文件顶部。

(i) 测试里 `SubTask { … }` / `ReplacementSubTask { … }` 字面量（`:1183-1250`）每个加 `model_tier: None,`。

- [x] **Step 4: 运行确认通过**

Run: `cargo test -p wgenty_code --lib rlm::`
Expected: pipeline 新测试 4 条 + 既有测试 PASS；planner 3 条 PASS。

- [x] **Step 5: 提交**

```bash
git add src/tools/meta/rlm/planner.rs src/tools/meta/rlm/pipeline.rs
git commit -m "feat(rlm): planner/replanner take a client (heavy when available); sub-tasks route per tier, aggregate on session model"
```

勾选 `tasks.md` 5.1、5.2、5.3、5.4。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 9: 用户文档（tasks 6.3）

**Files:**
- Modify: `WGENTY.md`（搜索 `use_small_model` 段落）；`docs/` 下若存在 tier routing 说明则同步

- [x] **Step 1: 定位**

Run: `grep -rn "use_small_model\|tier routing\|models.routing\|boundary_low" WGENTY.md docs/*.md docs/**/*.md 2>/dev/null | grep -v superpowers | head -20`

- [x] **Step 2: 编辑**

在每处 `use_small_model` 说明旁追加（中文，与周边风格一致）：

```markdown
- `model_tier`（可选）：`light` / `medium` / `heavy`，显式指定子代理档位。非法取值返回参数错误。
- `use_small_model` 已废弃：`true` 等价于 `model_tier: "light"`；`false` 不再升档，表示「未指定」。
- 未指定档位时的判定顺序：显式 `model_tier` → 子代理类型默认（`explore` → light，`root-cause` → medium，`plan` → heavy，`general-purpose` 打分）→ 判断密度打分（边界带咨询分类器）→ 会话当前模型。
- 类型默认可在 `settings.json` 的 `models.routing.type_tiers` 覆盖，例如 `{"explore": "medium"}`。
- 所选档位在当前厂商内没有模型时直接用会话当前模型，不跨厂商、不降档。
- `delegate`：规划与重规划在 heavy 可用时用 heavy；子任务按各自 `model_tier` 或打分执行，边界带直接用会话当前模型（不调分类器）；聚合用会话当前模型。
```

- [x] **Step 3: 提交**

```bash
git add WGENTY.md docs/
git commit -m "docs: document model_tier, type_tiers and the judgment-density routing order"
```

勾选 `tasks.md` 6.3。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

### Task 10: 回归、lint、场景对照（tasks 6.1、6.2、6.4）

- [x] **Step 1: 全量相关测试**

Run: `cargo test -p wgenty_code --lib config:: && cargo test -p wgenty_code --lib task:: && cargo test -p wgenty_code --lib rlm:: && cargo test -p wgenty_code --lib lenient_json`
Expected: 全部 PASS。

- [x] **Step 2: 集成测试**

Run: `cargo test -p wgenty-code --test '*' tiered 2>&1 | tail -20`
Expected: 既有 `tests/task*_tiered_*` PASS（它们验证 `endpoint_for_tier` 选择规则，本次未改）。

- [x] **Step 3: fmt + clippy**

Run: `cargo fmt -- --check && cargo clippy -p wgenty_code --all-targets -- -D warnings`
Expected: 无输出 / 无 warning。fmt 不过就 `cargo fmt` 后重跑；clippy 报 `needless_pass_by_value` 之类按提示修。

- [x] **Step 4: 场景对照报告**

新建 `openspec/changes/align-tier-routing-with-judgment-vs-labor/.comet/handoff/scenario-coverage.md`，逐条写 29 个场景 → 测试函数名（从 Task 1–8 的测试里取）：

| 场景 | 测试 |
| - | - |
| 显式指定优先于类型默认 | `explicit_tier_overrides_type_default` |
| 自动路由关闭时类型默认不生效 | `routing_disabled_falls_back_even_with_type_default` |
| 会话厂商内没有类型默认档位时使用会话当前模型 | `type_default_unavailable_falls_back_without_scoring` |
| 没有任何模型声明档位时使用会话当前模型 | `no_tier_models_falls_back` |
| 显式指定 heavy / medium | `explicit_true_wins_over_everything` / `explicit_medium_routes_medium` |
| 显式指定不合法的档位 | `parse_tier_request_invalid_value_lists_options` |
| 旧字段为 true / false / 同时出现 | `parse_tier_request_legacy_bool_mapping` / `legacy_false_is_unspecified_not_heavy` / `model_tier_wins_over_legacy_bool` |
| 工具描述标明废弃 | `task_schema_declares_model_tier_and_deprecates_use_small_model` |
| explore / root-cause / plan 默认档位 | `type_default_explore_light_plan_heavy` / `type_tiers_builtin_defaults_when_unconfigured` |
| general-purpose 进入打分 | `general_purpose_and_unknown_types_go_to_scoring` |
| 类型默认档位可配置 | `type_tiers_explicit_parse_overrides_builtin` / `type_tiers_invalid_value_rejected` |
| 方案比较类任务得到高分 | `judgment_score_plan_comparison_is_high_zh_and_en` |
| 机械批量修改不因文件数得到高分 | `judgment_score_bulk_import_edit_not_high` / `borderline_is_needs_llm` |
| 中英文判断信号同样有效 | `judgment_score_same_meaning_zh_en_equal` / `judgment_score_each_of_six_signal_classes_en` |
| 边界分数咨询分类器 | Task 4 Step 3(c) 代码路径（回归，`llm_fallback` 分支保留） |
| 分类器不可用时使用会话当前模型 | Task 4 Step 3(c) `Err(_)` 分支 → `Fallback` |
| 分类器提示词描述判断密度 | `prompt_describes_judgment_density_not_step_count` |
| delegate 规划阶段使用 heavy | `planner_endpoint_is_heavy_when_available_else_main` |
| delegate 执行阶段不整体使用 heavy | `tier_for_subtask_unspecified_scores_without_classifier` |
| 子任务请求小模型 / 子任务显式指定档位 | `tier_for_subtask_legacy_small_model_is_light` / `tier_for_subtask_explicit_tier_wins_and_unavailable_falls_back` |
| delegate 重规划阶段使用 heavy | 同 `planner_endpoint`（重规划复用同一函数） |
| delegate 边界分数不咨询分类器 | `score_only_tier_borderline_is_none` / `tier_for_subtask_unspecified_scores_without_classifier` |
| 日志包含判定来源 | Task 4 Step 3(c) `tracing::debug!` 字段 `source` / `fallback_reason`（人工核对日志字段名） |

- [x] **Step 5: 提交**

```bash
git add openspec/changes/align-tier-routing-with-judgment-vs-labor/.comet/handoff/scenario-coverage.md
git commit -m "docs(comet): scenario → test coverage map for align-tier-routing"
```

勾选 `tasks.md` 6.1、6.2、6.4。

archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

## Self-Review

**Spec coverage**：29 场景全部映射到 Task 1–8 的具体测试函数（见 Task 10 Step 4 表）。9 条需求：「优先级」→Task 3；「显式档位」→Task 3+4；「旧布尔」→Task 3+4；「类型默认」+「可配置」→Task 1+3；「判断密度分档」→Task 2+3+4；「分类器」→Task 6；「delegate」→Task 7+8；「可追溯」→Task 4 日志。

**Placeholder scan**：Task 4 Step 1 最后一个测试的 `unimplemented_placeholder()` 已显式标注「需替换为 `test_token_budget_schema_description_is_accurate` 的构造方式」——这是唯一一处需要执行者查现有代码的点，不是占位符。

**Type consistency**：`TierRequest::from_fields(Option<ModelTier>, Option<bool>)` 在 Task 3 定义、Task 4/7/8 使用，签名一致。`score_only_tier(&str, &ModelRoutingConfig, impl Fn(ModelTier)->bool)` Task 3 定义、Task 8 使用，一致。`client_for_endpoint(&Settings, ModelEndpoint, &str)` Task 8 内定义与使用一致。`SubTask.model_tier: Option<ModelTier>` Task 7 定义、Task 8 使用，一致。
