# Design: subagent-model-visibility-provider-affinity

## Context

动机见 proposal.md「Why」。本节只描述约束设计的技术现状。

**现状路由解析**（`src/config/models.rs`）：
- `ModelsConfig::has_tier(t)` 在全部 `profiles` + `providers` 上全局扫描。
- `ModelsConfig::endpoint_for_tier(t)` 先按 `(provider_key, model_name)` 字典序取全局第一个 provider model，再查 legacy profiles，最后 `Light→small→main`、`Medium/Heavy→main`。
- 调用方：`task.rs`（子代理）、`rlm/pipeline.rs`（planner + sub-task）、`config/mod.rs::small_model_settings`（classifier）。

**现有会话级解析**（`src/daemon/state.rs::resolve_session_model`）：有 `session.model_override` 时解析端点并 **`providers.retain(|p| p == override.provider)`** 裁剪掉其他厂商；无覆盖时返回全局 settings **不裁剪**。`TaskTool` 通过 `session_settings_resolver` 拿到裁剪后的 settings；`RlmDelegateTool` 直接读全局 `settings_handle`，**没有**接 resolver。

**现有失败处理**（`src/teams/subagent_loop.rs::apply_runtime_fallback` → `attempt_model_fallback`）：`ModelUnavailable` → `select_fallback_model` 取 `agent.subagent.fallback_models` 中第一个 ≠ `settings.models.main.name` 的裸模型名 → `fallback_model_settings(name)` 只换 `main.name`、**复用失败子代理的 endpoint**。单次约束通过 `coordinator.mark_fallback_used(child_id)` 保证。

**现有可见性数据链**：`SubagentProgress`（`src/progress.rs`）→ `trace_sink::SubagentProgressEvent`（SSE 给 web/TUI）+ `handlers/agents.rs` 交叉填充到 `SelfAgentResponse` / `DirectChildResponse` / `AgentDirectoryEntry`（polling）。TUI `server_side.rs` 从 trace 事件重建 `SubagentProgress`。`restore.rs` 从 transcript header 重建 progress（无路由信息）。路由日志目前只有 `tracing::debug!(target: "routing", ...)`。

**既有决策**：`complexity_score()` 不动，判断密度打分用独立的 `judgment_score()`。

## Goals / Non-Goals

**Goals:**
- 一个纯粹的、可单测的「亲和解析」函数，三条派发路径共用，返回 `(endpoint, cross_provider)`。
- `RlmDelegateTool` 与 `TaskTool` 共用同一个 `session_settings_resolver`。
- 路由信息一次写入 `SubagentProgress`，沿现有数据链自然透出，不新增 API 端点。
- interception-2 能从 `ChildResult` 直接判断是否跨厂商，不查 store、不改 SQLite schema。

**Non-Goals:**
- 不修 `attempt_model_fallback` 用父模型名作 `failed_model` 的既有问题（另开 change）。
- 不把路由信息持久化到 transcript（restore 后为空是 spec 允许的）。
- 不改 `/model` picker、`task` acknowledgement metadata、ApiClient 重试策略。

## Decisions

### D1. 亲和解析放在 `ModelsConfig` 上，以 `active_model.provider` 为亲和基准

新增 `ModelsConfig::session_provider(&self) -> Option<&str>`：返回 `active_model.as_ref().map(|r| r.provider.as_str())`。

新增 `ModelsConfig::endpoint_for_tier_affine(&self, tier) -> TierResolution`：
```
struct TierResolution {
    endpoint: ModelEndpoint,
    cross_provider: bool,        // 命中的 provider != session_provider
    matched_provider: Option<String>,  // None = 走了 small/main 兜底
}
```
逻辑：
1. 收集所有 `providers` 中 `tier == Some(t)` 的候选，按 `(provider_key, model_name)` 排序（复用现有确定性顺序）。
2. 若 `session_provider = Some(p)` 且候选中存在 `provider_key == p` → 取该候选，`cross_provider = false`。
3. 否则若有候选 → 取第一个，`cross_provider = session_provider.is_some()`（无亲和基准时不算跨厂商）。
4. 否则走现有 legacy profiles → small → main 链，`cross_provider = false, matched_provider = None`。

新增 `ModelsConfig::has_tier_affine(&self, tier) -> bool`：语义不变（任何厂商有该档位即可路由），直接复用 `has_tier`。**决策**：`has_tier` 不做亲和过滤——因为 spec 允许跨厂商兜底，"档位可用"的判定范围仍是全局。这样 `routing::decide()` 的纯函数签名和 20+ 个单测完全不用动。

`resolve_session_model` 中的 `providers.retain(...)` 裁剪**保留**：它是会话覆盖的既有语义，且裁剪后 `endpoint_for_tier_affine` 自然只会命中覆盖厂商。但无覆盖时不裁剪，亲和靠 D1 的 `session_provider` 排序实现。

**备选**：在 `routing::decide()` 里传 `session_provider` 做过滤 → 要改 `has_tier` 闭包语义，与"跨厂商兜底允许"矛盾；且 decide 返回的是 `ModelTier`，具体 endpoint 的选择本来就在它之后。**否决**。

**备选**：给所有用户统一裁剪 providers（无覆盖时也 `retain(active_model.provider)`）→ 这会让跨厂商兜底失效，与用户决策冲突。**否决**。

### D2. `ModelRoutingInfo` 定义在 `progress.rs`，作为单一数据结构

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelRoutingInfo {
    pub provider: String,                  // 实际使用的厂商 key
    pub model: String,                     // 实际模型名
    pub tier: Option<ModelTier>,
    pub route_source: RouteSource,         // 复用 routing::RouteSource（加 Classified）
    pub fallback_reason: Option<FallbackReason>,
    pub cross_provider: bool,
    pub score: Option<f64>,
    #[serde(default)]
    pub returned_to_session: bool,         // 跨厂商回归重试标记
}
```
`SubagentProgress.model_routing: Option<ModelRoutingInfo>`，`#[serde(default, skip_serializing_if = "Option::is_none")]`。

`RouteSource` / `FallbackReason` / `ModelTier` 已是 `Copy + Serialize`，直接复用，不复制定义。需要把 `progress.rs` 对 `tools::meta::task::routing` 的依赖方向理清：`ModelRoutingInfo` 放在 `progress.rs`，`use crate::config::models::ModelTier` + `use crate::tools::meta::task::routing::{RouteSource, FallbackReason}`。`progress.rs` 目前是叶子模块，引入对 `tools::meta` 的依赖会造成层级倒置 → **改为把 `RouteSource` / `FallbackReason` 移到 `progress.rs`**（或新建 `src/agent/routing_info.rs`），`routing.rs` 通过 `pub use` 转发保持现有导入路径 `routing::RouteSource` 不变。这样 `routing.rs` 的测试和 `pipeline.rs` 的 `use` 零改动。

### D3. 三条路径统一走一个 helper 写入路由信息

`task.rs`：在 `let tier_endpoint = match tier {...}` 处改为调 `endpoint_for_tier_affine`，构造 `ModelRoutingInfo`，在创建 `SubagentProgress` 时填入 `model_routing`。classifier 分支的 `has_light` / `has_heavy` 判定保持用全局 `has_tier`，但分类器自身 client 用 `endpoint_for_tier_affine(Light)`（通过 `small_model_settings` 内部改调 affine 版本）。

`pipeline.rs`：
- `planner_endpoint(settings)` → `has_tier(Heavy) ? endpoint_for_tier_affine(Heavy) : main`，返回 `TierResolution` 以便 planner node 写路由信息。
- `subtask_client(...)` 返回 `(ApiClient, ModelRoutingInfo)`，`run_rlm_pipeline` 在创建 sub-task `SubagentProgress` 时写入。
- `tier_for_subtask` 不改（返回 tier），`subtask_client` 负责具体 endpoint 的亲和。

`rlm/mod.rs`：`RlmDelegateTool` 新增 `session_settings_resolver: Option<SessionSettingsResolver>` + `with_session_settings_resolver()`；`execute_with_context` 中 `settings_snapshot` 改为 `(self.session_settings_resolver)(session_id)?`，fallback 到全局 handle。`daemon/state.rs` 构造 `rlm_tool` 时加 `.with_session_settings_resolver(session_settings_resolver.clone())`。

`task.rs` / `pipeline.rs` 构建 `child_settings = settings.clone()` 后只覆盖 `models.main`，`models.session_model`（D4b）自然随 clone 保留，不需要显式处理。

### D4. 路由信息经 `SpawnChildRequest` 挂到 coordinator child state，随 `ChildResult` 回到父循环

`ChildResult` 由 coordinator 的 `child_result_from_terminal` 从 `ChildTerminal` 构造（`src/agent/coordinator.rs`），`finish_child` 有 6+ 个调用点，改 `ChildTerminal` 签名代价大。采用与 `node_type` 完全同构的路径：

1. `SpawnChildRequest` 新增 `model_routing: Option<ModelRoutingInfo>` + `#[must_use] pub fn with_model_routing(...)` builder。
2. `reserve_child_in_group` / `reserve_child` 把它写入 child scope state（新增字段 `model_routing: Option<ModelRoutingInfo>`）。
3. `ChildResult` 新增 `#[serde(default, skip_serializing_if = "Option::is_none")] pub model_routing: Option<ModelRoutingInfo>`；`child_result_from_terminal` 从 scope state 读取填入；`sanitize_child_result` 初始化为 `None`。
4. `task.rs` 在 `SpawnChildRequest::new(description).with_node_type(...)` 后链式 `.with_model_routing(info.clone())`；`pipeline.rs` 的 sub-task 预留同样处理。`run_script.rs` / `specialist_report_tool.rs` 不传，默认 `None`。

interception-2 直接读 `r.model_routing`。

**备选**：改 `ChildTerminal::Failed` 加字段 → 6+ 调用点，且 Completed 也需要携带（回归重试成功后要更新路由信息）。**否决**。
**备选**：interception-2 查 `progress_store` → `SubagentSynthesis` 不持有 store；progress 可能被 terminal 事件覆盖。**否决**。
**备选**：写 transcript header → 改 SQLite schema。**否决**。

回归重试成功后 `attempt_return_to_session` 构造的替换 `ChildResult` 直接携带更新后的 `ModelRoutingInfo`（`returned_to_session: true`），不经过 coordinator。

### D5. interception-2 跨厂商回归分支

`apply_runtime_fallback` 中，`fallback_eligible == ModelUnavailable` 且 `!fallback_already_used` 时：
```
if let Some(info) = &r.model_routing && info.cross_provider {
    attempt_return_to_session(&r)     // 新函数
} else {
    attempt_model_fallback(&r)        // 原函数不动
}
```
`attempt_return_to_session`：
- **回归目标 = `settings.models.session_model`**（见 D4b），`None` 时回退 `settings.models.main`。
- 复用 `attempt_model_fallback` 的步骤 2–6（transcript 取 prompt、ghost context、`run_subagent_loop_with_permissions`、transcript 保存、结果投递），差异只在 `fallback_settings = self.settings.clone()` 并把 `models.main` 设为回归目标，以及 `routing_info` 更新为 `{provider: session_provider, model: session_model, tier: None, route_source: Fallback, fallback_reason: Some(CrossProviderReturn), cross_provider: false, returned_to_session: true}`。
- `mark_fallback_used` 在分支判断**之前**调用（现有位置不变），两种路径共享单次配额。
- `FallbackReason` 新增变体 `CrossProviderReturn`，`RouteSource` 不加变体（回归是 Fallback 的一种）。

抽公共部分为 `redispatch_child(&self, failed, settings, routing_info, description)` 避免复制 100 行。

**为什么不能直接用 `self.settings.models.main`**：`SubagentSynthesis.settings` 是该循环的 settings。root → child 场景下 root 的 settings 来自 `resolve_session_model`，`models.main` = 会话模型 ✓；但 root → child → grandchild 场景下 child 的 settings 是 `child_settings`（`models.main` = child 的路由端点，如 Kimi/heavy），`models.main` 不是会话模型 ✗。

### D4b. `ModelsConfig.session_model`：保留根会话模型引用

`ModelsConfig` 新增：
```rust
/// Root session's effective model, set by `resolve_session_model`. survives
/// `child_settings` clones so nested interception-2 can return to it.
#[serde(skip)]
pub session_model: Option<ModelEndpoint>,
```
- `resolve_session_model` 末尾写入 `resolved.models.session_model = Some(resolved.models.main.clone())`。
- `TaskTool` / `RlmDelegateTool` 构建 `child_settings = settings.clone()` 时自然保留。
- 无 resolver 的路径（单测、headless）`session_model = None` → D5 回退到 `models.main`，行为与"回归父模型"等价，兼容。
- 放 `ModelsConfig` 而非 `Settings`：`ModelsConfig` 仅 1 处 struct literal（`models.rs:1169` 测试），`Settings` 有 42 处。
- `ModelsConfig` 需手写 `Default` 已存在（`impl Default for ModelsConfig`），加 `session_model: None`。

### D6. 透出层：`trace_sink` + `agents.rs` + `models.rs` + TUI

- `SubagentProgressEvent` 加 `#[serde(default, skip_serializing_if = "Option::is_none")] model_routing: Option<ModelRoutingInfo>`，`from_progress` 透传。
- `SelfAgentResponse` / `DirectChildResponse` / `AgentDirectoryEntry` 各加 `#[serde(default)] model_routing: Option<ModelRoutingInfo>`，`build_local_view` / `to_directory_entry` 交叉填充。
- TUI `server_side.rs` 事件→progress 转换处加 `model_routing: ev.model_routing.clone()`；`subagent_tree.rs` 节点渲染在 label 后加 `[light]` 风格徽章 + 模型名（宽度受限时只显示徽章）；`subagent_focus_view.rs` 头部加一行 `provider/model · tier · 来源 [跨厂商] [已回归]`。
- Web `SubagentTreePanel` 行加 `<TierBadge tier>` + 模型名，跨厂商时 `text-warning` 小标；`SubagentDetailPanel` 头部状态行加 `provider/model`、`TierBadge`、来源文案、跨厂商/回归标识。新建 `web/src/features/panels/ModelRoutingBadge.tsx` 复用。文案沿用两个面板现有的硬编码风格（英文状态词 + `title` 属性中文说明），不引入 i18n 框架。

### D7. 路由日志升级

`tracing::debug!(target: "routing", ...)` 三处加 `provider = %info.provider, cross_provider = %info.cross_provider`。不改 level。

## Risks / Trade-offs

- [Risk] `endpoint_for_tier_affine` 在无 `active_model` 的极旧配置下 `session_provider = None`，行为退化为现状（全局字典序）。→ 这正是 spec 要求的；用单测锁定「无 active_model 时 cross_provider 恒为 false 且选择与 `endpoint_for_tier` 一致」。
- [Risk] `resolve_session_model` 的 `providers.retain` 裁剪 + D1 亲和叠加：有会话覆盖时覆盖厂商没有该档位 → `retain` 已把其他厂商裁掉 → 回退会话模型而非跨厂商。→ 这是 D8 的有意设计（覆盖硬锁），不是缺陷。用单测锁定「有覆盖且厂商无该档位 → Fallback(TierUnavailable)」，并在 spec 的「会话厂商亲和」中显式写出。
- [Risk] `ChildResult` 新增字段影响序列化兼容。→ `#[serde(default)]`，与 `failure` 字段同模式。
- [Risk] TUI 子代理树宽度有限，加徽章 + 模型名可能挤压 label。→ 徽章优先，模型名仅在宽度 ≥ 阈值时显示；focus view 显示完整。
- [Trade-off] `has_tier` 不做亲和过滤意味着 `routing::decide` 在"会话厂商无 light 但 Kimi 有 light"时返回 `Scored(Light)`，UI 会显示 `cross_provider=true`。这是预期行为，不是 bug。

### D8. 会话覆盖下的 `providers.retain` 保留（已决策：覆盖硬锁，全局软偏好）

`resolve_session_model` 的 `providers.retain(...)` 裁剪**保留不动**。语义分层：

- **会话覆盖**（`session.model_override`）= 用户在该会话明确锁定厂商 → `providers` 被裁剪为单一厂商，D1 的 `session_provider` 恒等于该厂商，候选集里不可能有其他厂商，跨厂商兜底**结构上不可能发生**。该厂商没有该档位 → 回退会话模型。
- **全局 `active_model`**（无覆盖）= 「上次选择」的软偏好 → 不裁剪，D1 亲和排序生效，没有该档位时允许跨厂商兜底并标记。

因此 `endpoint_for_tier_affine` 不需要感知"是否覆盖"——裁剪已经把硬锁表达在数据上。现有测试 `spawned_tier_model_stays_inside_session_override_provider` 继续通过且语义不变。

`FallbackReason::TierUnavailable` 在有覆盖时是唯一回退原因；无覆盖且回退时原因同样是 `TierUnavailable`（所有厂商都没有）。两种情况 UI 都显示「回退 · 档位不可用」，不额外区分。

## Migration Plan

纯代码变更，无配置格式变更、无数据库 schema 变更。所有新增字段均 `#[serde(default)]`，旧 trace / 旧 `ChildResult` 可反序列化。回滚 = revert 分支。
