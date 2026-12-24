---
comet_change: align-tier-routing-with-judgment-vs-labor
role: technical-design
canonical_spec: openspec
status: final
archived-with: 2026-12-24-align-tier-routing-with-judgment-vs-labor
---

# 子代理 tier 路由对齐「判断 vs 劳动」 — 技术设计

日期：2026-12-24
Change：`openspec/changes/align-tier-routing-with-judgment-vs-labor/`（proposal / design / tasks / delta specs 为 canonical 需求源；高层选型见该目录下 `design.md` 的 D1–D7，本文不重复理由，只给落地细节）

## 0. 现状（代码事实，基线 `6902e5e`）

| 位置 | 现状 |
| - | - |
| `src/tools/meta/task/routing.rs` | `ModelChoice { Explicit(tier), Auto(tier), NeedsLlm { score } }`；`decide(use_small_model: Option<bool>, prompt, routing, has_light, has_heavy)`；`Some(false)` → `Explicit(Heavy)`；路由关闭或无档位模型 → `Auto(Medium)`；`tier_or_medium()` 把 `NeedsLlm` 折成 `Medium` |
| `src/tools/meta/task.rs:872-930` | 读 `use_small_model: Option<bool>`，调 `decide()`；`NeedsLlm` 且 `llm_fallback` 时调 `classifier::classify_complexity`（小模型客户端），失败 → `Medium`；否则 `tier_or_medium()`；`endpoint_for_tier(tier)` 后构造子代理 Settings；日志只记 `tier / model / explicit` |
| `src/tools/meta/task/heuristic.rs` | `complexity_score()`：编号步骤、文件引用、依赖短语、长度四项形状信号，OR 倾向加权（主导信号 × 0.8 + 长度 × 0.2）；`is_complex_task()` = `score >= 0.7`，供 RLM 分流；9 个单测 |
| `src/tools/meta/task/tests.rs:387-443` | 5 个 `is_complex_task` 用例，受 `task-complexity-detection` spec 约束 |
| `src/tools/meta/rlm/classifier.rs:24-30` | 系统提示词两端为「trivial (read/search/one step)」与「very complex (multi-step, cross-file, with dependencies)」 |
| `src/tools/meta/rlm/pipeline.rs:129-185` | `Planner::plan(settings, …)` 内部用会话当前模型；执行阶段预构造 `main_client`（= heavy 端点，若存在）与 `small_client`（= light 端点，若与 heavy 不同名）；子任务按 `use_small_model` 二选一（`:241`），替换子任务同（`:679`）；聚合用 `main_client`（heavy，`:936`） |
| `src/tools/meta/rlm/planner.rs` | `SubTask { prompt, use_small_model: bool, depends_on }`；`ReplacementSubTask { replaces_id, prompt, use_small_model: bool, depends_on }`；`plan()` / `replan_incremental()` 各自 `ApiClient::new(settings.clone())` |
| `src/config/models.rs:277` | `ModelRoutingConfig { enabled, llm_fallback, boundary_low = 0.3, boundary_high = 0.7 }`，无类型默认 |
| `src/config/models.rs:625-679` | `endpoint_for_tier(tier)`：厂商内按 `(provider_key, model_name)` 字母序取第一个声明该 tier 的模型；缺档位时 Light 退到 `models.small`，Medium/Heavy 退到 `main`。`has_tier(tier)` 只回答「有没有声明」 |
| `src/utils/lenient_json.rs:135-153` | 字符串宽松解析字段表无 `model_tier` |
| `src/config/tests.rs:1191-1219` | `reconcile_routing()`：`agent.rlm.auto_routing = false` 时强制 `models.routing.enabled = false`（旧 kill switch，本次不动） |

会话厂商锁在派发前已生效（锁定会话的配置只保留该厂商组），`has_tier` / `endpoint_for_tier` 天然在厂商范围内解析；本次不改这一层。

## 1. 目标与硬约束

目标（对应高层 design Goals）：

1. 判定依据从「prompt 形状」换成「需要做判断的程度」，中英文都能识别。
2. 结构化信号（`subagent_type`）先于文本推断。
3. 消掉「子代理强于父代理」的两条路径：`use_small_model: false` 与 `delegate` 执行阶段。
4. `task` 与 `delegate` 对「未指定档位的子任务用什么模型」给出一致答案。

硬约束：

- `complexity_score()` **不动**：同时服务 `is_complex_task()`，改含义会连带破坏规格与 5 个测试。新增并列的 `judgment_score()`。
- `endpoint_for_tier` 的候选选择规则（厂商锁、字母序）不动；不跨厂商补档位；不降级到同厂商其他档位。
- `use_small_model` 必须继续可用。
- 「会话当前模型」= `settings.models.main`（派发时已含会话覆盖）。`Fallback` 直接用它，**不映射成 `Medium`**：组内恰有 medium 候选时 `Medium` 会选到 medium 而非会话当前模型，与规格字面不符。

## 2. 判定链（`routing.rs`）

### 2.1 新类型

```rust
/// 调用方的显式档位请求。由 `task.rs` / `planner.rs` 从 `model_tier` + `use_small_model` 合成。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierRequest {
    /// `model_tier` 给了合法值；或旧布尔为 `true`（等价 light）。
    Explicit(ModelTier),
    /// 未指定：两个字段都没传，或旧布尔为 `false`。
    Unspecified,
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
    /// 分数落在边界带且未咨询分类器（`llm_fallback` 关闭或 delegate 路径）。
    Borderline,
    /// 分类器调用失败。
    ClassifierFailed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelChoice {
    Explicit(ModelTier),
    TypeDefault(ModelTier),
    Scored(ModelTier),
    /// 边界分数：调用方决定是否咨询分类器。`fallback` 是不咨询时的回退原因。
    NeedsLlm { score: f64, fallback: FallbackReason },
    /// 使用会话当前模型；调用方不调用 `endpoint_for_tier`。
    Fallback(FallbackReason),
}

impl ModelChoice {
    pub fn tier(&self) -> Option<ModelTier> { /* Explicit/TypeDefault/Scored → Some */ }
    pub fn source(&self) -> RouteSource { /* 见下表 */ }
}
```

| 变体 | `tier()` | `source()` |
| - | - | - |
| `Explicit(t)` | `Some(t)` | `Explicit` |
| `TypeDefault(t)` | `Some(t)` | `TypeDefault` |
| `Scored(t)` | `Some(t)` | `Scored` |
| `NeedsLlm { .. }` | `None` | `Fallback`（调用方咨询后改写为 `Classified` 或 `Fallback`） |
| `Fallback(_)` | `None` | `Fallback` |

`FallbackReason` 是本设计在 brainstorm 定稿基础上新增的小扩展（定稿只写了 `Fallback` 变体）。目的：规格「路由依据可追溯」要求记录判定来源，而「回退」有五种原因，只记 `Fallback` 不足以排查「为什么这个子代理用了会话当前模型」。它只影响日志，不改变任何路由结果。

### 2.2 `decide()` 签名

```rust
pub struct DecideInput<'a> {
    pub request: TierRequest,
    pub prompt: &'a str,
    pub subagent_type: &'a str,
}

pub fn decide(
    input: &DecideInput,
    routing: &ModelRoutingConfig,
    has_tier: impl Fn(ModelTier) -> bool,
) -> ModelChoice
```

- `has_tier` 闭包：调用方传 `|t| models.has_tier(t)`。类型默认档位可能是三档中任意一个，不能再是两个固定布尔。
- `decide()` 是纯函数，不做 I/O，不调分类器。
- 类型默认由 `routing.type_tiers` 解析（§4），`decide()` 只调 `routing.default_tier_for_type(input.subagent_type)`。

### 2.3 判定链（先命中者生效）

| # | 条件 | 输出 |
| - | - | - |
| 1 | `request == Explicit(t)` 且 `has_tier(t)` | `Explicit(t)` |
| 1' | `request == Explicit(t)` 且 `!has_tier(t)` | `Fallback(TierUnavailable(t))` |
| 2 | `!routing.enabled` | `Fallback(RoutingDisabled)` |
| 3 | 三档都没有候选 | `Fallback(NoTierModels)` |
| 4 | `default_tier_for_type(subagent_type) == Some(t)` 且 `has_tier(t)` | `TypeDefault(t)` |
| 4' | `default_tier_for_type(subagent_type) == Some(t)` 且 `!has_tier(t)` | `Fallback(TierUnavailable(t))`（**不进打分**） |
| 5 | 无类型默认 → `score = judgment_score(prompt)` | 见下表 |

| 打分条件 | 输出 |
| - | - |
| `score < boundary_low` 且 `has_tier(Light)` | `Scored(Light)` |
| `score > boundary_high` 且 `has_tier(Heavy)` | `Scored(Heavy)` |
| 其余（含低分但无 light、高分但无 heavy、边界带） | `NeedsLlm { score, fallback: Borderline }` |

步骤 3 的「三档都没有候选」只在 `general-purpose`（无类型默认）路径上有实际意义：对有类型默认的类型，步骤 4' 已经给出精确的 `TierUnavailable(t)`。

**为什么 `NeedsLlm` 在「低分但无 light / 高分但无 heavy」时也记 `Borderline`**：这两种情况下调用方无论是否咨询分类器，最终都会回退到会话当前模型（分类器给出低分 → 无 light → 回退；给出高分 → 无 heavy → 回退）。精确原因不改变行为，日志里 `Borderline` + 「无 light 候选」已足够定位。

### 2.4 `task.rs` 调用点

```rust
let tier_request = parse_tier_request(&input)?;   // §2.5
let _subagent_type = input["subagent_type"].as_str().unwrap_or("general-purpose");
let models = &settings.models;
let routing_cfg = &models.routing;

let choice = routing::decide(
    &DecideInput { request: tier_request, prompt: &full_prompt, subagent_type: _subagent_type },
    routing_cfg,
    |t| models.has_tier(t),
);

// 把 ModelChoice 解析成 (最终端点, RouteSource)。None 表示会话当前模型。
let (tier, source): (Option<ModelTier>, RouteSource) = match choice {
    ModelChoice::NeedsLlm { fallback, .. } if !routing_cfg.llm_fallback => {
        (None, RouteSource::Fallback)   // 原因 = fallback，日志一起记
    }
    ModelChoice::NeedsLlm { .. } => {
        match classifier::classify_complexity(&classifier_client, &full_prompt).await {
            Ok(s) if s < routing_cfg.boundary_low && models.has_tier(Light) => (Some(Light), Classified),
            Ok(s) if s > routing_cfg.boundary_high && models.has_tier(Heavy) => (Some(Heavy), Classified),
            Ok(_) => (None, Fallback),   // 分类器也拿不准
            Err(_) => (None, Fallback),   // ClassifierFailed
        }
    }
    ModelChoice::Fallback(_) => (None, RouteSource::Fallback),
    other => (other.tier(), other.source()),
};

let tier_endpoint = match tier {
    Some(t) => models.endpoint_for_tier(t),
    None => models.main.clone(),        // Fallback：不调 endpoint_for_tier
};
```

现有代码里 `NeedsLlm` 分支的 `has_light` / `has_heavy` 局部变量保留，供分类器返回后的判断使用。

**日志**（替换 `task.rs:924-930` 的 `tracing::debug!`）：

```rust
tracing::debug!(
    target: "routing",
    tier = ?tier,                       // None = 会话当前模型
    source = ?source,
    fallback_reason = ?fallback_reason, // 仅 Fallback 时 Some
    model = %tier_endpoint.name,
    subagent_type = _subagent_type,
    score,                              // 打分路径才有
    "subagent model routed"
);
```

`fallback_reason` 从 `choice` 里取（`NeedsLlm { fallback }` / `Fallback(r)`），其他变体为 `None`。

### 2.5 显式档位解析（`task.rs` 新增 `parse_tier_request`）

```rust
fn parse_tier_request(input: &serde_json::Value) -> Result<TierRequest, ToolError> {
    if let Some(v) = input.get("model_tier") {
        return match v.as_str().map(str::trim) {
            Some("light") => Ok(TierRequest::Explicit(ModelTier::Light)),
            Some("medium") => Ok(TierRequest::Explicit(ModelTier::Medium)),
            Some("heavy") => Ok(TierRequest::Explicit(ModelTier::Heavy)),
            _ => Err(ToolError::invalid_param(
                "model_tier",
                format!("invalid value {v}; expected one of: light, medium, heavy"),
            )),
        };
    }
    Ok(match input.get("use_small_model").and_then(|v| v.as_bool()) {
        Some(true) => TierRequest::Explicit(ModelTier::Light),
        Some(false) | None => TierRequest::Unspecified,
    })
}
```

- `model_tier` 存在但不是字符串（如 `"model_tier": true`）同样报错——走 `_ =>` 分支。
- `ToolError::invalid_param` 若不存在，用现有 `ToolError { message, code: Some("invalid_param") , exit_code: None }` 构造。
- 非法值错误消息**列出可选取值**，不依赖 JSON Schema enum（部分provider 不校验 schema）。

### 2.6 `lenient_json.rs`

字符串字段表（`:135-153`）追加 `"model_tier"`。补一条单测：截断 JSON 中 `"model_tier": "heavy"` 能被提取。

### 2.7 `task` 工具 schema（`task.rs:582-585`）

```json
"model_tier": {
    "type": "string",
    "enum": ["light", "medium", "heavy"],
    "description": "Model tier for this subagent: 'light' (fast/cheap, for mechanical work with a clear spec), 'medium' (balanced), 'heavy' (strong reasoning, for design judgment). Omit to let auto-routing decide (type default, then prompt scoring, then the session's current model)."
},
"use_small_model": {
    "type": "boolean",
    "description": "DEPRECATED — use model_tier instead. true is equivalent to model_tier: \"light\". false no longer upgrades to a heavy model; it means \"not specified\"."
}
```

移除现有的 `Default: false`（与实现不符：字段缺省时进入自动路由，不是 `false`）。

### 2.8 不变的部分

- `endpoint_for_tier` / `has_tier` 的实现与候选选择规则。
- `reconcile_routing()`。
- `is_complex_task()` 与 RLM 分流。
- `ModelTier` 枚举。
- `tier_or_medium()` 删除（无调用方后）；若其他模块仍引用，保留并标记 `#[deprecated]`。

## 3. 判断密度打分（`heuristic.rs` 新增 `judgment_score()`）

### 3.1 信号提取

```rust
/// 判断类信号：任务要求做出设计决定或取舍。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JudgmentSignals {
    pub tradeoff: u32,        // 方案比较与取舍
    pub interface: u32,       // 接口或数据结构的决定
    pub acceptance: u32,      // 验收条件的确定
    pub compat: u32,          // 兼容性或迁移影响
    pub security: u32,        // 安全或权限边界
    pub architecture: u32,    // 架构或依赖关系的权衡
    /// 「按已定方案执行」类表述：压制判断信号的上限。
    pub preset: u32,
}

pub fn extract_judgment_signals(prompt: &str) -> JudgmentSignals;
```

匹配规则：`prompt.to_lowercase()` 后做子串匹配（与 `dependency_signals` 同一套做法）；中文词表不做分词，直接子串。每类最多计 1（布尔化），避免一个词重复出现把分数推高。

### 3.2 词表（常量，中英文各一份）

| 类别 | 中文 | 英文 |
| - | - | - |
| `tradeoff` | `取舍`、`权衡`、`比较`、`对比`、`方案 a`、`方案 b`、`哪个更好`、`优缺点` | `trade-off`、`tradeoff`、`weigh`、`compare`、`pros and cons`、`which approach`、`alternative` |
| `interface` | `接口定义`、`接口设计`、`数据结构`、`签名`、`字段设计`、`schema`、`返回结构` | `api design`、`interface`、`data model`、`signature`、`schema`、`contract` |
| `acceptance` | `验收`、`验收标准`、`验收用例`、`怎样算完成`、`done 的标准` | `acceptance`、`acceptance criteria`、`definition of done`、`test plan` |
| `compat` | `兼容`、`向后兼容`、`迁移`、`破坏性变更`、`降级`、`旧版本` | `backward`、`compat`、`migration`、`breaking change`、`legacy` |
| `security` | `安全`、`权限`、`鉴权`、`越权`、`注入`、`审计日志` | `security`、`permission`、`authz`、`authentication`、`injection`、`audit log` |
| `architecture` | `架构`、`依赖关系`、`模块边界`、`耦合`、`分层`、`循环依赖` | `architecture`、`dependency graph`、`module boundary`、`coupling`、`layered`、`circular dependency` |
| `preset` | `按以下步骤`、`按方案实现`、`照着`、`参照已确定`、`按既定`、`严格按`、`不要改动设计` | `implement the following`、`as designed`、`as specified in`、`follow the spec`、`exactly as`、`do not change the design` |

词表是初始版本，实现时允许按测试样例增删词条；**类别与合成规则不变**。

### 3.3 合成

```
judgment_hit = (tradeoff | interface | acceptance | compat | security | architecture) > 0

judgment_score =
    if !judgment_hit        → 0.0                      // 无判断信号：交给形状信号
    else if preset > 0      → 0.45                     // 有「按方案执行」表述：压到边界带
    else                    → 0.85                     // 纯判断类：确定 heavy

final = max(judgment_score, complexity_score(prompt) * 0.6)   // 形状信号封顶 0.6
```

```rust
pub fn judgment_score(prompt: &str) -> f64 {
    let j = extract_judgment_signals(prompt);
    let hit = j.tradeoff + j.interface + j.acceptance + j.compat + j.security + j.architecture > 0;
    let judgment = if !hit {
        0.0
    } else if j.preset > 0 {
        0.45
    } else {
        0.85
    };
    let shape = complexity_score(prompt) * SHAPE_CAP;   // SHAPE_CAP = 0.6
    judgment.max(shape).clamp(0.0, 1.0)
}
```

阈值对照（`boundary_low = 0.3`、`boundary_high = 0.7`）：

| 情形 | `judgment` | `shape` | `final` | 落点 |
| - | - | - | - | - |
| 无判断信号、形状简单（读文件） | 0 | < 0.18 | < 0.3 | `< low` → Light |
| 无判断信号、形状复杂（8 文件批量改） | 0 | ≤ 0.6 | ≤ 0.6 | 边界带 → `NeedsLlm` |
| 有判断信号 + 按方案执行 | 0.45 | ≤ 0.6 | ≤ 0.6 | 边界带 → `NeedsLlm` |
| 纯判断类 | 0.85 | ≤ 0.6 | 0.85 | `> high` → Heavy |

**已知局限**：词表只能识别「提到了」，不能识别「要做」。误判方向偏向 heavier（多一次分类器调用或用 heavy），代价是成本而非质量。由两档上限 + 分类器兜底。

### 3.4 `is_complex_task()` 不动

`is_complex_task()` 继续用 `complexity_score() >= 0.7`，决定走 RLM 还是直接派子代理。`task/tests.rs:387-443` 的 5 个用例不改。

## 4. 配置：类型默认档位（`config/models.rs`）

### 4.1 新字段

```rust
pub struct ModelRoutingConfig {
    // 现有字段不动：enabled / llm_fallback / boundary_low / boundary_high
    /// 按子代理类型覆盖默认档位。键为 `subagent_type`，值为 light / medium / heavy。
    /// 未配置的类型走内置默认（`builtin_type_tier`）。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub type_tiers: HashMap<String, ModelTier>,
}

impl ModelRoutingConfig {
    /// 先查配置覆盖，再查内置默认。未知类型 → None（进入打分）。
    pub fn default_tier_for_type(&self, subagent_type: &str) -> Option<ModelTier> {
        self.type_tiers.get(subagent_type).copied().or_else(|| builtin_type_tier(subagent_type))
    }
}

fn builtin_type_tier(subagent_type: &str) -> Option<ModelTier> {
    match subagent_type {
        "explore" => Some(ModelTier::Light),
        "root-cause" => Some(ModelTier::Medium),
        "plan" => Some(ModelTier::Heavy),
        _ => None,
    }
}
```

- `ModelTier` 已是 `serde(rename_all = "lowercase")`，直接复用；非法值反序列化失败由 serde 报错，符合规格「配置值必须是 light / medium / heavy 之一」。
- `skip_serializing_if = "HashMap::is_empty"`：现有 `settings.json` 序列化往返不新增字段。
- 配置了未知类型名（如 `"foo": "heavy"`）：解析成功但永远匹配不到，自然忽略；不额外记日志（无害）。
- `reconcile_routing()` 不动：`auto_routing = false` 仍强制 `routing.enabled = false`，此时步骤 2 给 `Fallback(RoutingDisabled)`。

### 4.2 `config/tests.rs` 新增用例

| 用例 | 断言 |
| - | - |
| `type_tiers_default_roundtrip` | `ModelRoutingConfig::default()` 序列化不含 `type_tiers` |
| `type_tiers_explicit_parse` | `{"type_tiers":{"explore":"medium"}}` 可解析，`default_tier_for_type("explore") == Some(Medium)` |
| `type_tiers_builtin_fallback` | 无配置时 `plan → Heavy`、`explore → Light`、`root-cause → Medium`、`general-purpose → None` |
| `type_tiers_invalid_value_rejected` | `{"type_tiers":{"explore":"ultra"}}` 反序列化失败 |

## 5. 分类器（`classifier.rs`）

### 5.1 提示词

系统提示词两端改为判断密度（规格「分类器衡量判断密度」），移除步骤数 / 文件数措辞：

```rust
let sys = "You are a task classifier for an AI coding agent. Given a task prompt, output ONLY a \
           JSON object with a single field \"score\" in [0.0, 1.0], where 0.0 = executing an \
           already-decided plan with no choices to make (apply given steps, run commands, \
           mechanical edits) and 1.0 = work that requires comparing approaches and living with \
           the trade-offs (design decisions, interface choices, compatibility or security \
           trade-offs). Judge the degree of judgment the task demands, not the number of steps \
           or files involved. No explanation, no markdown.";

let user = format!("Rate how much judgment this task requires:\n\n{snippet}\n\nJSON:");
```

### 5.2 模块文档注释

文件头注释（`:1-10`）与函数文档注释（`:15-18`）同步改为「判断密度分类器」，`complexity_score` 的链接改指向 `judgment_score`。函数名 `classify_complexity` **不改**：它被 `task.rs:895` 和可能的测试引用，改名收益小；文档注释说明它现在衡量的是判断密度。

### 5.3 调用方阈值逻辑不变

`task.rs` 分类器返回后的三段判断（`< low && has_light → Light`、`> high && has_heavy → Heavy`、否则回退）保持现有结构，只把「否则」从 `Medium` 改成 `Fallback`。

## 6. `delegate` 流水线

### 6.1 阶段 × 客户端

| 阶段 | 现在 | 改后 |
| - | - | - |
| 规划 `Planner::plan` | 会话当前模型 | heavy（`has_tier(Heavy)` 时 `endpoint_for_tier(Heavy)`），否则会话当前模型 |
| 重规划 `Planner::replan_incremental` | 会话当前模型 | 同上 |
| 子任务执行 | heavy（可用时），否则会话当前模型 | 按子任务档位（§6.3） |
| 替换子任务执行 | 同上 | 同上 |
| 聚合 | heavy | 会话当前模型 |

### 6.2 `Planner` 签名（`planner.rs`）

```rust
pub async fn plan(
    client: &ApiClient,        // 新增：调用方决定规划用什么模型
    task: &str,
    context: &str,
) -> Result<Vec<SubTask>, String>

pub async fn replan_incremental(
    client: &ApiClient,        // 新增
    original_plan: &[SubTask],
    replace_ids: &[usize],
    failure_reasons: &HashMap<usize, String>,
    partial_results: &HashMap<usize, String>,
) -> Result<Vec<ReplacementSubTask>, String>
```

- 删除函数内的 `ApiClient::new(settings.clone()).with_usage_context(...)`。
- `session_id` 参数删除：它只用于 `UsageContext::main(session_id)`，现在由调用方在构造 `client` 时注入（`pipeline.rs` 已有同样的 `with_usage_context` 调用模式，`:164-167`）。
- `settings` 参数删除：函数体不再读 settings。

`pipeline.rs` 调用处：

```rust
// 规划客户端：heavy 可用时用 heavy，否则会话当前模型。
let has_heavy = settings.models.has_tier(ModelTier::Heavy);
let planner_client = client_for_endpoint(
    settings,
    if has_heavy { settings.models.endpoint_for_tier(ModelTier::Heavy) } else { settings.models.main.clone() },
    caller.session_id.as_str(),
);
let sub_tasks = Planner::plan(&planner_client, task, context).await?;
```

`client_for_endpoint` 是对现有 `main_client` 构造块（`:159-168`）的提取：clone settings → 覆写 `models.main` → `ApiClient::new(s).with_usage_context(Rlm)`。heavy 不可用时的 `tracing::warn!`「No heavy-tier model, planner uses session model」保留现有告警风格。

### 6.3 子任务客户端选择（`pipeline.rs`，与 `task` 共用）

新增共用函数（放在 `routing.rs`，`pipeline.rs` 调用）：

```rust
/// `task` 与 `delegate` 共用的「未显式指定时按打分选档」。
/// 不咨询分类器：边界带 → None（会话当前模型）。
pub fn score_only_tier(
    prompt: &str,
    routing: &ModelRoutingConfig,
    has_tier: impl Fn(ModelTier) -> bool,
) -> Option<ModelTier> {
    if !routing.enabled { return None; }
    let score = judgment_score(prompt);
    if score < routing.boundary_low && has_tier(ModelTier::Light) { return Some(ModelTier::Light); }
    if score > routing.boundary_high && has_tier(ModelTier::Heavy) { return Some(ModelTier::Heavy); }
    None
}
```

`pipeline.rs` 执行阶段：

```rust
// 删除 main_client / small_client 的预构造，改为按子任务现算。
let tier_for_subtask = |request: TierRequest, prompt: &str| -> Option<ModelTier> {
    match request {
        TierRequest::Explicit(t) if settings.models.has_tier(t) => Some(t),
        TierRequest::Explicit(_) => None,   // TierUnavailable → 会话当前模型
        TierRequest::Unspecified => score_only_tier(prompt, &settings.models.routing, |t| settings.models.has_tier(t)),
    }
};

// 执行循环内
let client = match tier_for_subtask(request, &prompt) {
    Some(t) => client_for_endpoint(settings, settings.models.endpoint_for_tier(t), session_id),
    None => client_for_endpoint(settings, settings.models.main.clone(), session_id),
};
```

`delegate` 子任务不传 `subagent_type`（`general-purpose`，无类型默认），所以直接走 `score_only_tier`，**不咨询分类器**（规格「delegate 边界分数不咨询分类器」）。

客户端按子任务现算而不是预构造，是因为档位现在有四种结果（light / heavy / 会话当前模型 / 任意显式档位），预构造所有组合不如按需构造。`ApiClient::new` 只是配置 clone + reqwest client 复用，开销可忽略（现有代码每条流水线已构造 2 个）。

### 6.4 `SubTask` / `ReplacementSubTask` 新增字段

```rust
pub struct SubTask {
    pub prompt: String,
    pub use_small_model: bool,          // 保留：解析兼容 + replan 上下文渲染
    pub model_tier: Option<ModelTier>,  // 新增：规划器显式指定
    pub depends_on: Vec<usize>,
}
```

`ReplacementSubTask` 同样加 `model_tier: Option<ModelTier>`。

解析（`planner.rs:131-134` / `:329-332`）：

```rust
let model_tier = value.get("model_tier").and_then(|s| s.as_str()).and_then(|s| {
    match s.trim() {
        "light" => Some(ModelTier::Light),
        "medium" => Some(ModelTier::Medium),
        "heavy" => Some(ModelTier::Heavy),
        _ => None,   // 规划器输出不合法 → 当作未指定，不报错
    }
});
```

规划器输出是 LLM 生成的，不合法值静默当未指定（与现有 `use_small_model` 解析失败当 `false` 的容错一致），不像 `task` 工具入参那样报错。

合成 `TierRequest` 的共用函数（`routing.rs`）：

```rust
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
```

`task.rs` 的 `parse_tier_request`（§2.5）负责字符串 → `ModelTier` 与报错；`planner.rs` 负责容错解析；两者最后都调 `TierRequest::from_fields`。

### 6.5 规划器提示词

`plan()` 的 `<example>`（`:60-68`）与 `replan_incremental()` 的 Output schema（`:252`）：示例字段改用 `"model_tier": "light" | "medium" | "heavy"`，并在 Rules 里加一条：

```
- Set "model_tier" per sub-task: "heavy" for sub-tasks that need design judgment
  (comparing approaches, deciding interfaces, compatibility calls), "light" for
  mechanical work with a clear spec, "medium" otherwise. Omit it to let the runtime
  score the prompt.
```

`use_small_model` 仍在示例里出现一次并标注 `deprecated, use model_tier`，避免老模型只认旧字段。

### 6.6 聚合

`pipeline.rs:936` 的 `main_client` 改为 `client_for_endpoint(settings, settings.models.main.clone(), session_id)`。

## 7. 测试策略

| 层 | 文件 | 用例 |
| - | - | --- |
| `config` | `src/config/tests.rs` | §4.2 的 4 条 |
| `heuristic` | `heuristic.rs` `mod tests` | (a) 6 类判断信号各一条中文 + 一条英文 → `judgment_score > 0.7`；(b) 「8 个文件 import 路径批量替换」→ `<= 0.6` 且 `> 0.3`；(c) 判断信号 + 「按以下步骤实现」→ `<= 0.6`；(d) 中英同义描述得分相等；(e) 无判断信号的简单任务 `< 0.3`；(f) **现有 9 个 `complexity_score` 用例全部不改** |
| `routing` | `routing.rs` `mod tests` | 判定链每行至少一条：`explicit_true` / `explicit_heavy` / `explicit_medium` / `explicit_ultra`（解析层）/ `explicit_tier_unavailable → Fallback(TierUnavailable)` / `routing_disabled → Fallback(RoutingDisabled)` / `no_tier_models → Fallback(NoTierModels)` / `type_default_explore_light` / `type_default_plan_heavy` / `type_default_unavailable → Fallback, 不进打分` / `explicit_overrides_type_default` / `generalPurpose_goes_to_score` / `scored_low → Scored(Light)` / `scored_high → Scored(Heavy)` / `borderline → NeedsLlm` / `legacy_false_not_upgraded` / `legacy_true_plus_model_tier_heavy → Heavy` / `score_only_tier_borderline → None` |
| `task` | `task/tests.rs` | `parse_tier_request` 四分支 + 非法值错误消息含 `light, medium, heavy`；`TierRequest::from_fields` 三种组合；`lenient_json` 提取 `model_tier`；**`is_complex_task` 的 5 个用例不改** |
| `classifier` | `classifier.rs` | 提示词断言：含 `judgment`、不含 `multi-step` / `cross-file` / `number of steps` |
| `pipeline` | `pipeline.rs` `mod tests` | `tier_for_subtask`：显式 heavy → Heavy 客户端；显式 heavy 但无候选 → 会话当前模型；未指定 + 判断类 prompt → Heavy；未指定 + 机械 prompt（无判断信号、形状简单）→ Light；未指定 + 边界带 → 会话当前模型且分类器未被调用（分类器函数打桩计数或断言无 `NeedsLlm` 分支）；`use_small_model: true` → Light；聚合客户端 = 会话当前模型 |
| 集成 | `tests/task*_tiered_*` | 回归：现有 tiered 路由测试不改语义 |

现有需修改的测试：`routing.rs` 的 `explicit_false_wins_over_everything`（改为断言不升 heavy）、`light_only_available_no_heavy_profile`（断言 `Fallback` 而非 `Auto(Medium)`）、`absent_hint_disabled_routing_falls_to_medium` → 改名 `..._falls_back`。

## 8. 场景 → 设计节对照

| 规格场景 | 设计节 | 测试层 |
| - | - | --- |
| 显式指定优先于类型默认 | §2.3 行 1 | routing |
| 自动路由关闭时类型默认不生效 | §2.3 行 2 | routing |
| 会话厂商内没有类型默认档位时使用会话当前模型 | §2.3 行 4' | routing |
| 没有任何模型声明档位时使用会话当前模型 | §2.3 行 3 | routing |
| 显式指定 heavy / medium | §2.3 行 1、§2.5 | routing、task |
| 显式指定不合法的档位 | §2.5 | task |
| 旧字段为 true / false / 同时出现 | §2.5、§6.4 `from_fields` | routing、task |
| 工具描述标明废弃 | §2.7 | task（schema 断言） |
| explore / root-cause / plan 默认档位 | §4.1 `builtin_type_tier` | config、routing |
| general-purpose 进入打分 | §4.1 `_ => None` | config、routing |
| 类型默认档位可配置 | §4.1 `type_tiers` | config |
| 方案比较类任务得到高分 | §3.2、§3.3 | heuristic |
| 机械批量修改不因文件数得到高分 | §3.3（形状封顶 0.6） | heuristic |
| 中英文判断信号同样有效 | §3.2 词表 | heuristic |
| 边界分数咨询分类器 / 分类器不可用时使用会话当前模型 | §2.4 | task（回归） |
| 分类器提示词描述判断密度 | §5.1 | classifier |
| delegate 规划阶段使用 heavy | §6.1、§6.2 | pipeline |
| delegate 执行阶段不整体使用 heavy | §6.3 | pipeline |
| 子任务请求小模型 / 子任务显式指定档位 | §6.4 | pipeline |
| delegate 重规划阶段使用 heavy | §6.1、§6.2 | pipeline |
| delegate 边界分数不咨询分类器 | §6.3 `score_only_tier` | pipeline |
| 日志包含判定来源 | §2.4 日志 | task |

## 9. 阈值核对（tasks 4.4）

`boundary_low = 0.3`、`boundary_high = 0.7` 不改。两个打分档位与之的关系：

- `0.85 > 0.7`：纯判断类确定 heavy，有余量。
- `0.45`、`0.6` 都在 `(0.3, 0.7)`：边界带，交分类器（`task`）或会话当前模型（`delegate`）。
- 无判断信号 + 形状简单：`complexity_score * 0.6 < 0.3` 要求 `complexity_score < 0.5`。「读文件」「跑单命令」类 `complexity_score` ≈ 0.0–0.16，满足。

实现后用 §7 heuristic 的 (a)(b)(c) 样例实测 `judgment_score`，确认落点；若需调整词表（不改类别与合成规则），在 PR 描述里记录样例与分数。

## 10. 变更清单

| 文件 | 变更 |
| - | --- |
| `src/config/models.rs` | `ModelRoutingConfig.type_tiers`、`default_tier_for_type`、`builtin_type_tier` |
| `src/config/tests.rs` | 4 条配置用例 |
| `src/tools/meta/task/routing.rs` | `TierRequest`、`RouteSource`、`FallbackReason`、`ModelChoice` 重构、`decide()` 新签名、`score_only_tier`、`TierRequest::from_fields` |
| `src/tools/meta/task/heuristic.rs` | `JudgmentSignals`、`extract_judgment_signals`、`judgment_score`、`SHAPE_CAP` |
| `src/tools/meta/task.rs` | schema `model_tier` + `use_small_model` 废弃说明；`parse_tier_request`；`decide()` 调用；`Fallback` → `models.main`；日志 |
| `src/tools/meta/task/tests.rs` | `parse_tier_request` / `from_fields` / schema 用例 |
| `src/utils/lenient_json.rs` | 字符串字段表 + `model_tier`；单测 |
| `src/tools/meta/rlm/classifier.rs` | 提示词、文档注释 |
| `src/tools/meta/rlm/planner.rs` | `plan` / `replan_incremental` 签名；`SubTask.model_tier`；解析；提示词 |
| `src/tools/meta/rlm/pipeline.rs` | `client_for_endpoint`；规划/重规划客户端；执行阶段 `tier_for_subtask`；聚合客户端；单测 |


## 11. Implementation Divergence

> 本节由 Comet verify 阶段追加（2026-12-24），记录实现过程中相对 §2–§6 的接口扩展。
> 行为语义与判定链不变，仅扩展了日志所需的来源/分数信息。

### 11.1 `tier_for_subtask` 返回三元组（§6.3）

- 设计：`tier_for_subtask(settings, request, prompt) -> Option<ModelTier>`
- 实现：`pipeline.rs:142` `-> (Option<ModelTier>, RouteSource, Option<f64>)`
- 原因：终审（final whole-branch review）I-2 指出 `delegate` 子任务路由没有任何 `tracing` 输出，与规格「路由依据可追溯」的「每次自动路由」不符。补日志需要 `RouteSource` 与分数。
- 来源映射：`Explicit` 可用 → `RouteSource::Explicit`；`Explicit` 不可用 → `Fallback`；`Unspecified` 且 `score_only_tier` 返回 `Some` → `Scored`；`Unspecified` 且返回 `None` → `Fallback`。分数仅在 `Unspecified` 路径计算（`judgment_score(prompt)`）。
- 日志落点：`pipeline.rs:170` `subtask_client` 统一发出 `tracing::debug!(target: "routing", tier, source, model, score, "delegate sub-task routed")`，子任务执行（`:300`）与替换执行（`:739`）两处调用点均经此 helper。
- 已知取舍：`Unspecified` 路径下 `judgment_score` 被纯文本计算两次（`tier_for_subtask` 一次、`score_only_tier` 内部一次）。为保持 `score_only_tier` 签名不变的有意选择，开销可忽略。

### 11.2 `judgment_score` 经 `routing.rs` 再导出

- `task::heuristic` 是私有模块，`pipeline.rs` 无法直达。`routing.rs:26` 新增 `pub use crate::tools::meta::task::heuristic::judgment_score;`（`routing` 已是 `pub(crate) mod`）。

### 11.3 `ModelChoice::score()`（§2.1）

- 设计：`ModelChoice` 访问器只有 `tier()` / `source()` / `fallback_reason()`。
- 实现：`routing.rs:127` 新增 `pub fn score(&self) -> Option<f64>`，仅 `NeedsLlm { score, .. }` 返回 `Some`。
- 原因：终审 M-2 要求 `task.rs` 路由日志携带 `score` 字段。

### 11.4 `parse_tier_request` 对 `null` 的处理（§2.5）

- 设计：`model_tier` 存在但不是字符串即报错。
- 实现：`task.rs:1455` 先 `filter(|v| !v.is_null())`，JSON `null` 视为字段缺失（再走旧布尔回退）；非 `null` 非字符串（`true` / `42`）仍报错。
- 原因：终审 I-1——OpenAI 兼容 API 常把可选参数显式置 `null`；`dev` 上 `use_small_model: null` 本就被 `as_bool()` 静默当作缺省，对新字段收紧为硬失败是行为回归。

### 11.5 规格场景「机械批量修改」的措辞修订

- 本 change 的 delta spec 在 design 守卫阶段已把「机械批量修改得到低分」改为「机械批量修改不因文件数得到高分」（分数介于两阈值之间、不因文件数用 heavy）。此处记录以便归档时对照：实现 `heuristic.rs` 的 `SHAPE_CAP = 0.6` 使 8 文件批量改得 ≈0.48，与修订后的规格一致，与 §3.3 的阈值表一致。
