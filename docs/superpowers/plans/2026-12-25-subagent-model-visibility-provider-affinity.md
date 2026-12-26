---
change: subagent-model-visibility-provider-affinity
design-doc: docs/superpowers/specs/2026-12-25-subagent-model-visibility-provider-affinity-design.md
base-ref: 0242e4a7ad77658e66d986a2031f552d66e78b6f
archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

# Subagent 模型可见性与厂商亲和路由 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让子代理档位路由优先会话厂商（跨厂商兜底并标记）、让跨厂商失败回归根会话模型，并把路由结果（厂商/模型/档位/来源/跨厂商/回归）透出到 Web 与 TUI 子代理面板。

**Architecture:** 在 `ModelsConfig` 新增 `session_provider()` / `endpoint_for_tier_affine()`（纯函数，候选按 `(provider_key, model_name)` 排序后先找会话厂商）；三条派发路径（`task`、`task` 的 borderline classifier、`delegate` planner + sub-task）统一产出 `ModelRoutingInfo`，经 `SubagentProgress`（observer 透传）与 `SpawnChildRequest → ScopeState → ChildResult` 两条链携带；interception-2 对 `cross_provider` 的子代理用 `ModelsConfig.session_model`（根会话模型，`#[serde(skip)]`，随 `child_settings.clone()` 保留）重派。

**Tech Stack:** Rust（tokio、serde）、React/TypeScript（vitest）、ratatui。

**Canonical 需求源：** `openspec/changes/subagent-model-visibility-provider-affinity/`（proposal / design D1–D8 / tasks / 3 个 delta spec）。**落地细节以 Design Doc 为准**，尤其是 F1–F6 差异表（`RouteSource` 需补 `Serialize`、`model_routing` 放 `ScopeState`、`ProgressPatcher` 回调、planner 路由挂 delegate root node）。

## Global Constraints

- 每个任务都遵循 TDD（`tdd_mode` 由用户在 build 阶段选定；默认 tdd）：先写失败测试 → 运行确认失败 → 最小实现 → 运行转绿 → commit。
- 不改 `routing::decide()` 的纯函数签名与 `has_tier` 语义（跨厂商兜底允许，"档位可用"判定范围仍是全局）。
- 不改 `attempt_model_fallback` 用父模型名作 `failed_model` 的既有问题（另开 change）。
- 不改 `/model` picker、`task` acknowledgement metadata、`ApiClient` 重试策略、`agent.subagent.fallback_models` 配置形态、`judgment_score` / classifier 算法、settings.json 的 tier 声明。
- 所有新增字段 `#[serde(default)]`（`Option` 加 `skip_serializing_if = "Option::is_none"`，`Vec` 加 `skip_serializing_if = "Vec::is_empty"`），旧 trace / 旧 `ChildResult` 可反序列化。
- `SubagentProgress` 不加 `Default`；逐处补全字面量。
- 与 change `subagent-message-pending-queue` 改同一批文件（`SubagentProgress` 字段、`trace_sink`、`daemon/models.rs`、`handlers/agents.rs`、`server_side.rs`），串行合入。
- 回归测试必须继续通过：`spawned_tier_model_stays_inside_session_override_provider`、`resolve_session_model_applies_override_without_global_write`、`endpoint_for_tier_cross_provider_deterministic`。
- 提交信息用 conventional commits（`feat(routing): ...` / `test(routing): ...`）。

**阶段顺序：** 第 1 组 → 第 2 组 → 第 3 组 → 第 4 组 →（第 5 组 ∥ 第 6 组）→ 第 7 组。每组内任务按编号顺序。

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 1.1: 数据结构与 13 处 `SubagentProgress` 字面量补全

**Files:**
- Modify: `src/progress.rs:9-13,145-197`
- Modify: `src/tools/meta/task/routing.rs:50-73`
- Modify: `src/config/models.rs:430-500`
- Modify: 13 个 `SubagentProgress { .. }` 字面量所在文件（见 Step 4 清单）

**Interfaces:**
- Produces: `progress::ModelRoutingInfo { provider: String, model: String, tier: Option<ModelTier>, route_source: RouteSource, fallback_reason: Option<FallbackReason>, cross_provider: bool, score: Option<f64>, returned_to_session: bool }`
- Produces: `progress::RouteSource { Explicit, TypeDefault, Scored, Classified, Fallback }`、`progress::FallbackReason { RoutingDisabled, NoTierModels, TierUnavailable(ModelTier), Borderline, ClassifierFailed, CrossProviderReturn }`
- `routing::RouteSource` / `routing::FallbackReason` 通过 `pub use` 转发保持可用（零改动调用方）

- [x] **Step 1: 写失败测试**（`src/progress.rs` 测试模块）

```rust
#[test]
fn model_routing_info_round_trips_with_fallback_reason() {
    let info = ModelRoutingInfo {
        provider: "kimi".into(),
        model: "kimi-k3".into(),
        tier: Some(crate::config::models::ModelTier::Heavy),
        route_source: RouteSource::TypeDefault,
        fallback_reason: None,
        cross_provider: true,
        score: Some(0.82),
        returned_to_session: false,
    };
    let json = serde_json::to_string(&info).unwrap();
    let back: ModelRoutingInfo = serde_json::from_str(&json).unwrap();
    assert_eq!(back, info);
}

#[test]
fn subagent_progress_omits_model_routing_when_none() {
    let p = SubagentProgress { /* …现有测试用的最小字面量… */ model_routing: None };
    let json = serde_json::to_string(&p).unwrap();
    assert!(!json.contains("model_routing"));
}

#[test]
fn cross_provider_return_variant_serializes_snake_case() {
    assert_eq!(
        serde_json::to_string(&FallbackReason::CrossProviderReturn).unwrap(),
        "\"cross_provider_return\""
    );
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib progress::tests::model_routing_info_round_trips_with_fallback_reason`
Expected: FAIL（`ModelRoutingInfo` / `CrossProviderReturn` 未定义）

- [x] **Step 3: 实现**

1. 把 `RouteSource` / `FallbackReason` 的定义（含文档注释）从 `routing.rs:50-73` 移到 `progress.rs`，derive 改为 `#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]` + `#[serde(rename_all = "snake_case")]`；`FallbackReason` 追加 `CrossProviderReturn`。**serde 风格定案**：项目里 `SubagentStatus` 无 rename（PascalCase）、`SubagentPhase` 用 `snake_case`、`ModelTier` 用 `lowercase`；新 enum 取 `snake_case`（与同文件 `SubagentPhase` 一致），`ModelTier` 保持 `lowercase` 不动。因此 `RouteSource::TypeDefault` → `"type_default"`、`FallbackReason::TierUnavailable(Heavy)` → `{"tier_unavailable":"heavy"}`。
2. `routing.rs` 顶部加 `pub use crate::progress::{FallbackReason, RouteSource};`，删除被移走的定义。
3. `progress.rs` 加 `ModelRoutingInfo`，derive `#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]`（**不 derive `Eq`**：`score: Option<f64>`）；`returned_to_session` 加 `#[serde(default)]`。
4. `SubagentProgress` 末尾加 `#[serde(default, skip_serializing_if = "Option::is_none")] pub model_routing: Option<ModelRoutingInfo>`。
5. `ModelsConfig` 加 `#[serde(skip)] pub session_model: Option<ModelEndpoint>`，`impl Default`（:493）加 `session_model: None`（`models.rs:1169` 的 `..Default::default()` 字面量无需改）。
6. 13 个文件的 `SubagentProgress { .. }` 字面量补 `model_routing: None`（`task.rs` / `pipeline.rs` / `rlm/mod.rs` / `subagent_loop.rs` 先占位 `None`，后续任务替换为 `Some(...)`）：

| 文件 | 位置 |
|---|---|
| `src/tools/meta/task.rs` | :1006 |
| `src/tools/meta/rlm/mod.rs` | :118（delegate root） |
| `src/tools/meta/rlm/pipeline.rs` | `build_sub_progress` :57 |
| `src/teams/subagent_loop.rs` | :1258（observer 回调） |
| `src/teams/trace_sink.rs` | :277, :316, :359, :698 |
| `src/daemon/restore.rs` | :219 |
| `src/daemon/run_loop.rs` | grep 定位 |
| `src/daemon/handlers/tests.rs` | 测试 |
| `src/tui/app/server_side.rs` | :471 |
| `src/tui/components/subagent_focus_view.rs` | 测试 helper |
| `src/tui/components/subagent_status_bar.rs` | 测试 helper |
| `src/tui/components/subagent_tree.rs` | `make_progress` :350 |
| `src/progress.rs` | :551, :595 |

- [x] **Step 4: 运行转绿**

Run: `cargo test --lib progress::` && `cargo build`
Expected: 全绿 + 编译通过

- [x] **Step 5: Commit**

```bash
git add src/progress.rs src/tools/meta/task/routing.rs src/config/models.rs src/tools/meta/task.rs src/tools/meta/rlm/ src/teams/ src/daemon/ src/tui/
git commit -m "feat(progress): ModelRoutingInfo + SubagentProgress.model_routing（占位 None）"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 1.2: `session_provider()` 与 `endpoint_for_tier_affine()`

**Files:**
- Modify: `src/config/models.rs:660-715`（新增函数放在 `endpoint_for_tier` 之后）
- Test: `src/config/models.rs` 测试模块

**Interfaces:**
- Consumes: `ModelsConfig.session_model`（1.1）
- Produces: `pub struct TierResolution { pub endpoint: ModelEndpoint, pub cross_provider: bool, pub matched_provider: Option<String> }`
- Produces: `ModelsConfig::session_provider(&self) -> Option<&str>`、`ModelsConfig::endpoint_for_tier_affine(&self, tier: ModelTier) -> TierResolution`

- [x] **Step 1: 写 7 个失败测试**（测试辅助 `fn cfg(providers: &[(&str, &[(&str, ModelTier)])], active: Option<(&str, &str)>) -> ModelsConfig` 构造 `ProviderGroup { base_url: format!("https://{}.example", p), models: … }`，`active_model` 用 `ActiveModelRef`）

```rust
#[test] fn affine_prefers_session_provider() {
    // 会话厂商 z 与字典序更前的 a 都有 light → 选 z/light
}
#[test] fn affine_cross_provider_when_session_provider_missing_tier() {
    // 会话厂商 z 无 heavy，仅 k 有 → endpoint = k/heavy，cross_provider = true
}
#[test] fn affine_without_active_model_matches_legacy() {
    // 无 active_model → endpoint == endpoint_for_tier(...)，cross_provider = false
}
#[test] fn affine_deterministic_across_other_providers() {
    // z 无 light，k 与 d 都有 → 两次调用选同一个（字典序）
}
#[test] fn affine_falls_through_to_legacy_profiles() {
    // providers 全空，profiles 有 tier → matched_provider = None，cross = false
}
#[test] fn affine_light_falls_back_to_small_then_main() {
    // 无任何 tier 声明 → Light 用 small 覆盖 main；无 small 用 main；matched_provider = None
}
#[test] fn affine_after_override_retain_sees_single_provider() {
    // 模拟 resolve_session_model 的 providers.retain 后只剩 z → 即使有 k/heavy 也不会命中
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib config::models::tests::affine_`
Expected: 全部 FAIL（`session_provider` / `endpoint_for_tier_affine` 未定义）

- [x] **Step 3: 实现**（严格按 Design Doc §1.5：候选收集与排序与 `endpoint_for_tier` :660-672 完全一致；`session_provider` 命中候选用 `.find()`，否则 `.first()`；`resolve_endpoint` 返回 `None` 时与现有行为一致掉到 legacy profiles；legacy profiles 分支（:679-695）与 small/main 兜底（:696-703）原样复用，抽私有辅助避免复制；`cross_provider = session_provider.is_some_and(|p| p != provider)`）

- [x] **Step 4: 运行转绿 + 现有测试回归**

Run: `cargo test --lib config::models::` && `cargo test --lib endpoint_for_tier`
Expected: 全绿；`endpoint_for_tier_cross_provider_deterministic` 继续通过

- [x] **Step 5: Commit**

```bash
git add src/config/models.rs
git commit -m "feat(config): endpoint_for_tier_affine — 会话厂商亲和 + 跨厂商兜底"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 1.3: `small_model_settings` 走亲和

**Files:**
- Modify: `src/config/mod.rs:267-282`
- Test: `src/config/tests.rs`

**Interfaces:**
- Consumes: `ModelsConfig::endpoint_for_tier_affine`（1.2）

- [x] **Step 1: 写失败测试**（`src/config/tests.rs`）

```rust
#[test]
fn small_model_settings_follows_session_provider() {
    // active_model 指向 z，z 与 a 都有 light → small_model_settings().models.main
    // 的 name 为 z 的 light 模型名（而非 a 的）
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib small_model_settings_follows_session_provider`
Expected: FAIL（选到 a 的 light）

- [x] **Step 3: 实现**（`small_model_settings` 的 `.endpoint_for_tier(ModelTier::Light)` 改为 `.endpoint_for_tier_affine(ModelTier::Light).endpoint`，其余逻辑不动）

- [x] **Step 4: 运行转绿**（含 `small_model_settings` 现有 2 个测试）

- [x] **Step 5: Commit**

```bash
git add src/config/mod.rs src/config/tests.rs
git commit -m "feat(config): small_model_settings 跟随会话厂商（classifier 亲和）"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 2.1: `task` 路径的失败测试

**Files:**
- Test: `src/tools/meta/task/tests.rs`
- Test fixture: 复用现有 `test_settings()` 风格构造（`settings.models.providers` 插入两个 ProviderGroup，`active_model = Some(...)`）

**Interfaces:**
- Produces（供 2.2 断言）：`SubagentProgress.model_routing` 字段值、`child_settings.models.main.name`

- [x] **Step 1: 写 4 个失败测试**

```rust
#[test] fn routed_light_prefers_session_provider() {
    // active_model = z；z/light 与 a/light 都有 → child model = z/light，cross_provider = false
}
#[test] fn heavy_falls_back_cross_provider_when_session_lacks_tier() {
    // active_model = z；z 无 heavy，k/heavy 有 → child model = k/heavy，cross_provider = true
}
#[test] fn session_override_lacking_tier_uses_session_model() {
    // resolve_session_model 语义（providers.retain 到 z）+ z 无 heavy → 回退会话模型
    // model_routing.tier = None，route_source = Fallback，fallback_reason = Some(TierUnavailable(Heavy))
}
#[test] fn no_active_model_matches_legacy_selection() {
    // 无 active_model → 与旧行为一致，cross_provider = false
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib task::tests::routed_light_prefers_session_provider` 等 4 个
Expected: FAIL（仍按字典序选 a；`model_routing` 为 None）

- [x] **Step 3: 留待 Task 2.2 转绿**（本任务只产出测试；`git commit` 时先 `git stash` 或让 2.2 一起提交——**选择**：本任务与 2.2 合并为一个 commit，步骤顺序写测试→失败→2.2 实现→转绿）

- [x] **Step 4: 在 2.2 完成后运行**（见 2.2 Step 4）

- [x] **Step 5: 与 2.2 一起 commit**（见 2.2 Step 5）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 2.2: `task` 路径实现

**Files:**
- Modify: `src/tools/meta/task.rs:838,949-962,1006,1136`（含 classifier 分支 :886-947）
- Modify: `src/teams/subagent_loop.rs:1127,1258,1757,1841`（`SubagentObserver.model_routing` 透传 + `run_subagent_loop_with_permissions` 新参数，8 个调用点中 `task.rs` 正常 spawn 这 1 处）
- Modify: `src/progress.rs`（新增 `pub type ProgressPatcher = Arc<dyn Fn(&str, &ModelRoutingInfo) + Send + Sync>;`，给 3.3 用）

**Interfaces:**
- Consumes: 1.1 `ModelRoutingInfo`、1.2 `endpoint_for_tier_affine`
- Produces: `ModelRoutingInfo` 的 `provider` 解析规则（`matched_provider` → `session_provider()` → `"legacy"`）
- Produces: `run_subagent_loop_with_permissions(..., model_routing: Option<ModelRoutingInfo>, progress_patcher: Option<ProgressPatcher>)` 签名（其余 7 个调用点在 2.5 / 3.2 补 `None, None`）

- [x] **Step 1: 完成 2.1 的失败测试并确认失败**（见 2.1）

- [x] **Step 2: 实现 `task.rs` 的路由信息构造**

```rust
// :949 替换 tier_endpoint 计算
let resolution = match tier {
    Some(t) => Some(models.endpoint_for_tier_affine(t)),
    None => None,
};
let tier_endpoint = resolution.as_ref().map(|r| r.endpoint.clone())
    .unwrap_or_else(|| models.main.clone());
let routing_info = ModelRoutingInfo {
    provider: resolution.as_ref().and_then(|r| r.matched_provider.clone())
        .or_else(|| models.session_provider().map(str::to_string))
        .unwrap_or_else(|| "legacy".to_string()),
    model: tier_endpoint.name.clone(),
    tier,
    route_source: source,
    fallback_reason,
    cross_provider: resolution.as_ref().map(|r| r.cross_provider).unwrap_or(false),
    score,
    returned_to_session: false,
};
```

- [x] **Step 3: 接入三处**

1. :953 `tracing::debug!` 加 `provider = %routing_info.provider, cross_provider = %routing_info.cross_provider`。
2. :1006 `SubagentProgress { ..., model_routing: Some(routing_info.clone()) }`。
3. :838 `SpawnChildRequest::new(description).with_node_type(node_type.clone()).with_model_routing(routing_info.clone())`（builder 由 2.3 提供；**先完成 2.3 的 builder 签名**再写这里，否则编译失败——执行顺序：2.3 → 2.2）。
4. `SubagentObserver` 加 `model_routing: Option<ModelRoutingInfo>` 字段；`run_subagent_loop_with_permissions` 加两个尾参数；`task.rs` 正常 spawn 调用传 `Some(routing_info)` + `Some(patcher)`（patcher 由 3.3 实现，本任务先传 `None`）；interception-1（:465）传 `None, None`。**注**：为了让本任务独立编译，2.5 与 3.2 的调用点必须**在本任务内**一并补 `None, None`（否则 cargo build 失败）。这与"每组顺序"不矛盾——补参数是机械改动，行为由后续任务实现。

- [x] **Step 4: 运行转绿**

Run: `cargo test --lib task::` && `cargo build`
Expected: 2.1 的 4 个测试 PASS；既有 `spawned_tier_model_stays_inside_session_override_provider` 继续通过

- [x] **Step 5: Commit**

```bash
git add src/tools/meta/task.rs src/tools/meta/task/tests.rs src/teams/subagent_loop.rs src/progress.rs src/tools/meta/rlm/ src/tools/meta/run_script.rs
git commit -m "feat(task): 子代理路由写入 model_routing 并挂到 SpawnChildRequest"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 2.3: coordinator 的 `model_routing` 链路

**Files:**
- Modify: `src/agent/coordinator.rs:34-62,224-242,281-290,522,759,996-1050,1109,1724-1748,1793,2091`

**Interfaces:**
- Produces: `SpawnChildRequest::with_model_routing(info: ModelRoutingInfo) -> Self`（`#[must_use]`）
- Produces: `ChildResult.model_routing: Option<ModelRoutingInfo>`（`#[serde(default, skip_serializing_if = "Option::is_none")]`）
- Produces: `Coordinator::attach_model_routing(&self, session_id: &SessionId, result: &mut ChildResult)`（私有）

- [x] **Step 1: 写失败测试**（`coordinator.rs` 测试模块，参考现有 `spawn_child_request_with_node_type_overrides_default` :2209 与 `join_children` 的测试构造）

```rust
#[tokio::test]
async fn child_result_carries_model_routing_after_failure() {
    // reserve_child(with_model_routing(info)) → finish_child(Failed) → join_children
    // → results[0].model_routing == Some(info)
}
#[tokio::test]
async fn child_result_without_model_routing_is_none() { /* … */ }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib coordinator::tests::child_result_carries_model_routing_after_failure`
Expected: FAIL（`with_model_routing` 未定义）

- [x] **Step 3: 实现**（严格按 Design Doc §2.3）

1. `SpawnChildRequest` 加 `pub model_routing: Option<ModelRoutingInfo>`，`new()` 置 `None`，加 `#[must_use] pub fn with_model_routing(mut self, info) -> Self`。
2. `ScopeState`（:281）加 `model_routing: Option<ModelRoutingInfo>`；:759 `reserve_child` 的 `ScopeState { ... }` 加 `model_routing: request.model_routing.clone()`；:522 `register_root` 的 root scope 加 `model_routing: None`。
3. `ChildResult`（:224）加字段；`sanitize_child_result`（:1109）置 `None`。
4. 新增私有 `async fn attach_model_routing(&self, session_id: &SessionId, result: &mut ChildResult)`：`scopes.read().await.get(&(session_id.clone(), result.child_id.clone())).and_then(|s| s.model_routing.clone())`，存在则写入。
5. `child_result_from_terminal`（:1724）改实例方法 `fn child_result_from_terminal(&self, session_id: &SessionId, child_id: &AgentId, terminal: &ChildTerminal) -> ChildResult`，构造后 `self.attach_model_routing(...)` 需要 `&mut result` + `await` → 改 `async fn`，两处调用点（:1793、:2091）改 `self.child_result_from_terminal(&child.session_id, &child.agent_id, &terminal).await`。
6. `record_mapped_child_result`（:996）：在 `self.node_types.write().await.remove(&child_key)` **之前**构造 `let mut result` 并 `self.attach_model_routing(&child.session_id, &mut result).await`（注意 result 当前的构造顺序：`with_diagnostic(sanitize_child_result(...), terminal.failure_diagnostic())` 之后再 attach；group-less early return :1015 不影响——那条路径由 `child_result_from_terminal` 覆盖）。

- [x] **Step 4: 运行转绿**

Run: `cargo test --lib coordinator::`
Expected: 新测试 + 既有 coordinator 测试全绿

- [x] **Step 5: Commit**

```bash
git add src/agent/coordinator.rs
git commit -m "feat(coordinator): model_routing 随 SpawnChildRequest → ScopeState → ChildResult 传递"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 2.4: `delegate` 路径的失败测试

**Files:**
- Test: `src/tools/meta/rlm/pipeline.rs` 测试模块（复用 :1383 的 `fn settings_with_providers` 风格）

**Interfaces:**
- Produces（供 2.5 断言）：`subtask_client(...)` 返回的 `(ApiClient, ModelRoutingInfo)`、`planner_endpoint(...)` 返回的 `TierResolution`

- [x] **Step 1: 写 2 个失败测试**

```rust
#[test] fn subtask_client_uses_override_provider_light() {
    // settings.models.providers 经 retain 只剩 z（模拟 resolve_session_model）
    // z/light 与 k/light 原本都有（保留前）→ 现在只剩 z → subtask_client 用 z/light
}
#[test] fn subtask_client_cross_provider_heavy_marks_flag() {
    // 全局 active_model = z，z 无 heavy，仅 k/heavy → subtask_client 的 info.cross_provider = true
}
#[test] fn planner_endpoint_affine_prefers_session_provider_heavy() {
    // active_model = z，z/heavy 与 a/heavy → planner_endpoint(...).endpoint.name = z 的 heavy
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib rlm::pipeline::tests::subtask_client_cross_provider_heavy_marks_flag`
Expected: FAIL（`subtask_client` 仍返回 `ApiClient`）

- [x] **Step 3: 与 2.5 合并 commit**（同 2.1 / 2.2 的处理）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 2.5: `pipeline.rs` 实现

**Files:**
- Modify: `src/tools/meta/rlm/pipeline.rs:40-105,120-127,142-189,300,356,401,433,493,516,675,739,774,793,817`（`planner_endpoint` / `tier_for_subtask` / `subtask_client` / `build_sub_progress` / 两处 `SpawnChildRequest` / 3 处 `run_subagent_loop_with_permissions`）

**Interfaces:**
- Consumes: 1.2 `TierResolution`、2.3 `with_model_routing`、2.2 的新签名
- Produces: `planner_endpoint(settings: &Settings) -> TierResolution`（`pub(crate)`）
- Produces: `tier_for_subtask(...) -> (Option<ModelTier>, RouteSource, Option<FallbackReason>, Option<f64>)`
- Produces: `subtask_client(...) -> (ApiClient, ModelRoutingInfo)`
- Produces: `build_sub_progress(progress_store, root_node_id, node_id, label, max_rounds, routing: Option<ModelRoutingInfo>)`

- [x] **Step 1: 完成 2.4 的失败测试并确认失败**

- [x] **Step 2: 实现 `tier_for_subtask` 的 `FallbackReason`**

```rust
TierRequest::Explicit(t) if settings.models.has_tier(t) =>
    (Some(t), RouteSource::Explicit, None, None),
TierRequest::Explicit(t) =>
    (None, RouteSource::Fallback, Some(FallbackReason::TierUnavailable(t)), None),
TierRequest::Unspecified => {
    let score = judgment_score(prompt);
    let tier = score_only_tier(prompt, &settings.models.routing, |t| settings.models.has_tier(t));
    let (source, reason) = match tier {
        Some(_) => (RouteSource::Scored, None),
        None if !settings.models.routing.enabled =>
            (RouteSource::Fallback, Some(FallbackReason::RoutingDisabled)),
        None if score >= settings.models.routing.boundary_low
             && score <= settings.models.routing.boundary_high =>
            (RouteSource::Fallback, Some(FallbackReason::Borderline)),
        None => (RouteSource::Fallback, Some(FallbackReason::NoTierModels)),
    };
    (tier, source, reason, Some(score))
}
```

（边界带用**闭区间** `>= low && <= high`，与 `score_only_tier` 的 `< low` / `> high` 互补）

- [x] **Step 3: 实现 `planner_endpoint` / `subtask_client` / `build_sub_progress`**

- `planner_endpoint`：`has_tier(Heavy)` → `endpoint_for_tier_affine(Heavy)`；否则 `TierResolution { endpoint: models.main.clone(), cross_provider: false, matched_provider: None }`。两个调用点（:220、:675）解构 `.endpoint`。
- `subtask_client`：`(tier, source, fallback_reason, score)` → `endpoint_for_tier_affine`（`None` 时用 `main`）→ 构造 `ModelRoutingInfo`（`provider` 规则与 `task.rs` 一致）→ `(client_for_endpoint(...), info)`。
- `build_sub_progress` 新增 `routing` 参数写入 `model_routing`；三处调用 :401 → `None`、:493 → `Some(info.clone())`、:793 → `Some(info.clone())`。
- :356、:774 两处 `SpawnChildRequest::new(&prompt).with_node_type(GeneralPurpose)` 后链 `.with_model_routing(info.clone())`。
- :300、:739 `let client = subtask_client(...)` 改为 `let (client, routing_info) = subtask_client(...)`；注意 :300 的元组构造 `(idx, tool_registry, client, prompt, allowed)` 需要把 `routing_info` 一并携带到 :493 的调用（`level_data` 元组扩展为 6 元组）。
- :185、:933 路由日志加 `provider` / `cross_provider` / `fallback_reason`。
- 3 处 `run_subagent_loop_with_permissions`（:433 → `None, None`；:516 → `Some(info)`、`None`；:817 → `Some(info)`、`None`）。

- [x] **Step 4: 运行转绿 + 现有 4 个 `tier_for_subtask_*` 测试按新元组调整**

Run: `cargo test --lib rlm::pipeline::`
Expected: 全绿（含 :1412, :1420, :1435, :1471, :1484 的断言更新）

- [x] **Step 5: Commit**

```bash
git add src/tools/meta/rlm/pipeline.rs
git commit -m "feat(rlm): planner/sub-task 亲和路由 + FallbackReason 补齐 + build_sub_progress 携带路由"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 2.6: `RlmDelegateTool` 接 session resolver + planner 路由挂 root node

**Files:**
- Modify: `src/tools/meta/rlm/mod.rs:32-58,99-175`
- Modify: `src/daemon/state.rs:1364-1371`

**Interfaces:**
- Consumes: `pipeline::planner_endpoint`（`pub(crate)`）
- Produces: `RlmDelegateTool::with_session_settings_resolver(resolver: SessionSettingsResolver) -> Self`
- delegate root node `SubagentProgress.model_routing = Some(planner_info)`

- [x] **Step 1: 写失败测试**（`rlm/mod.rs` 测试模块）

```rust
#[tokio::test]
async fn resolver_err_falls_back_to_global_settings() {
    // session_settings_resolver 返回 Err；构造的 delegate 应继续执行且用全局 settings
    // 断言：不 panic / 不返回 ToolError("session model override ... is unavailable")
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib rlm::tests::resolver_err_falls_back_to_global_settings`
Expected: FAIL（尚无 `with_session_settings_resolver`）

- [x] **Step 3: 实现**

1. `RlmDelegateTool` 加 `session_settings_resolver: Option<SessionSettingsResolver>`，`new()` 置 `None`，加 `#[must_use] pub fn with_session_settings_resolver(mut self, r) -> Self`。
2. `execute_with_context` 的 `settings_snapshot`（:149）改为：`self.session_settings_resolver.as_ref().and_then(|r| r(session_id.as_str()).ok()).unwrap_or_else(|| self.settings_handle.read().expect("lock poisoned: settings").clone())`；`Err` 时 `tracing::warn!`（delegate 不整体失败，避免孤儿 Running root node）。
3. :118 root node `SubagentProgress` 构造加 `model_routing: Some(planner_routing_info(&settings_snapshot))`；新增 `fn planner_routing_info(settings: &Settings) -> ModelRoutingInfo`：`let r = pipeline::planner_endpoint(settings)`；`tier = if r.matched_provider.is_some() { Some(ModelTier::Heavy) } else { None }`；`fallback_reason = if tier.is_none() { Some(FallbackReason::NoTierModels) } else { None }`；`route_source = RouteSource::Scored`；`cross_provider = r.cross_provider`；`model = r.endpoint.name`；`provider` 同 task 规则；`returned_to_session = false`。**注意**：`settings_snapshot` 的读取需上移到 root node 创建之前（现有代码 :118 root node → :149 settings_snapshot，需要交换顺序）。
4. **类型可见性**：`SessionSettingsResolver` 当前是 `task.rs:103` 的私有 `type`，改为 `pub(crate) type SessionSettingsResolver = Arc<dyn Fn(&str) -> anyhow::Result<Settings> + Send + Sync>;`；`task` 是文件模块（`task.rs` + 同名目录），路径 `crate::tools::meta::task::SessionSettingsResolver` 在改 `pub(crate)` 后直接可达，`rlm/mod.rs` 加 `use crate::tools::meta::task::SessionSettingsResolver;`，无需额外转发。
5. `state.rs:1364` 的 `RlmDelegateTool::new(...)` 后链 `.with_session_settings_resolver(session_settings_resolver.clone())`。

- [x] **Step 4: 运行转绿 + 2.4 的 delegate 测试**

Run: `cargo test --lib rlm::` && `cargo build`
Expected: 全绿

- [x] **Step 5: Commit**

```bash
git add src/tools/meta/rlm/mod.rs src/daemon/state.rs
git commit -m "feat(rlm): RlmDelegateTool 接入 session settings resolver，planner 路由挂 delegate root node"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 2.7: `resolve_session_model` 三条返回路径写 `session_model`

**Files:**
- Modify: `src/daemon/state.rs:2835-2877`

**Interfaces:**
- Consumes: 1.1 `ModelsConfig.session_model`
- Produces: `resolved.models.session_model = Some(resolved.models.main.clone())`（三条返回路径都有）

- [x] **Step 1: 写失败测试**（`state.rs` 测试模块，复用 `session_model_settings` :2955）

```rust
#[tokio::test]
async fn resolve_session_model_sets_session_model_on_all_paths() {
    // 无 session → session_model == models.main（global-model）
    // 有 session 无 override → 同上
    // 有 override → session_model == override 端点，且全局 settings handle 未被写入
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib resolve_session_model_sets_session_model_on_all_paths`
Expected: FAIL（`session_model == None`）

- [x] **Step 3: 实现**（`resolve_session_model` 的两个 early return `Ok(global)` 前 `global.models.session_model = Some(global.models.main.clone())`（`global` 改 `let mut global`）；末尾 `resolved.models.session_model = Some(resolved.models.main.clone())`）

- [x] **Step 4: 运行转绿 + 回归 `resolve_session_model_applies_override_without_global_write`**

- [x] **Step 5: Commit**

```bash
git add src/daemon/state.rs
git commit -m "feat(daemon): resolve_session_model 在全部返回路径保留根会话模型"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 3.1: interception-2 跨厂商回归的失败测试

**Files:**
- Test: `src/teams/subagent_loop.rs` 测试模块（复用 `make_synthesis` :2934 与 `make_ghost_context`）

**Interfaces:**
- Produces（供 3.2 断言）：`attempt_return_to_session` 的替换 `ChildResult`、`model_routing.returned_to_session`

- [x] **Step 1: 写 6 个失败测试**

```rust
#[tokio::test] async fn cross_provider_failure_returns_to_session_model() {
    // settings.models.main = kimi/heavy；settings.models.session_model = Some(zhipu/m2)
    // r.model_routing.cross_provider = true，fallback_eligible = ModelUnavailable
    // → 重派 settings.models.main.name == "zhipu-m2"；select_fallback_model 未被调用
    // → 替换结果 model_routing.returned_to_session = true，cross_provider = false
}
#[tokio::test] async fn return_failure_keeps_original_failure() { /* 不再二次重派，不查 fallback 链 */ }
#[tokio::test] async fn same_provider_failure_uses_fallback_chain() { /* cross = false → attempt_model_fallback */ }
#[tokio::test] async fn no_routing_info_uses_fallback_chain() { /* model_routing = None */ }
#[tokio::test] async fn nested_return_targets_root_session_model() {
    // settings.models.main = kimi/heavy（child_settings），session_model = Some(zhipu/m2) → 回归 zhipu/m2
}
#[tokio::test] async fn return_falls_back_to_main_when_session_model_none() { /* session_model = None → main */ }
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test --lib subagent_loop::tests::cross_provider_failure_returns_to_session_model`
Expected: FAIL（仍走 fallback 链）

- [x] **Step 3: 与 3.2 / 3.3 一起实现**

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 3.2: 抽 `redispatch_child` + `attempt_return_to_session` + 分支

**Files:**
- Modify: `src/teams/subagent_loop.rs:930-978,982-1140`

**Interfaces:**
- Produces: `SubagentSynthesis::redispatch_child(&self, failed: &ChildResult, redispatch_settings: Arc<Settings>, routing: Option<ModelRoutingInfo>, description: &str) -> Result<ChildResult, String>`
- Produces: `SubagentSynthesis::attempt_return_to_session(&self, failed: &ChildResult) -> Result<ChildResult, String>`

- [x] **Step 1: 抽公共 `redispatch_child`**（内容 = 原 `attempt_model_fallback` :998-1140 的步骤 2-6；`redispatch_settings` 替代 `fallback_settings`；返回的替换 `ChildResult.model_routing = routing`；`run_subagent_loop_with_permissions` 传 `routing` + `None` patcher）

- [x] **Step 2: `attempt_model_fallback` 退化为薄封装**（步骤 1 选模型 + `fallback_model_settings` + `redispatch_child(failed, settings, None, "model fallback")`）

- [x] **Step 3: 实现 `attempt_return_to_session`**（严格按 Design Doc §3.2：`target = self.settings.models.session_model.clone().unwrap_or_else(|| self.settings.models.main.clone())`；`updated` 保留 `route_source` / `score`，`tier: None`，`fallback_reason: Some(CrossProviderReturn)`，`cross_provider: false`，`returned_to_session: true`；`provider = self.settings.models.session_provider().map(str::to_string).unwrap_or_else(|| "legacy".into())`；成功后调 `progress_patcher`）

- [x] **Step 4: `apply_runtime_fallback` 分支**（:962 `mark_fallback_used` 之后）

```rust
let attempt = match r.model_routing.as_ref() {
    Some(info) if info.cross_provider => self.attempt_return_to_session(&r).await,
    _ => self.attempt_model_fallback(&r).await,
};
match attempt { Ok(n) => out.push(n), Err(reason) => { tracing::warn!(...); out.push(r); } }
```

- [x] **Step 5: 运行转绿**（3.1 的 6 个测试 + 既有 subagent_loop 53 个测试）

- [x] **Step 6: Commit**（与 3.3 合并）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 3.3: `ProgressPatcher` 通道

**Files:**
- Modify: `src/progress.rs`（`ProgressPatcher` 类型，2.2 已占位）
- Modify: `src/teams/subagent_loop.rs:758-770,1841,2934`
- Modify: `src/tools/meta/task.rs`（spawn 闭包构造 patcher，:1136 传 `Some`）

**Interfaces:**
- Produces: `ProgressPatcher = Arc<dyn Fn(&str, &ModelRoutingInfo) + Send + Sync>`（签名：`(child_id, info)`）
- `SubagentSynthesis.progress_patcher: Option<ProgressPatcher>`

- [x] **Step 1: 写失败测试**

```rust
#[tokio::test] async fn return_success_patches_original_child_progress() {
    // patcher 收到 (原 child_id, updated_info)，progress.model_routing.returned_to_session = true
}
#[tokio::test] async fn patcher_skips_missing_node() { /* 节点不存在 → 不报错 */ }
```

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（Design Doc §3.4：patcher 在 `TaskTool` spawn 闭包中构造，与 `make_progress_callback` 同源 store，捕获 `sid` + `nid`，`tokio::spawn` 里 `if let Some(p) = s.get_mut(&sid).and_then(|m| m.get_mut(&nid)) { p.model_routing = Some(info.clone()); }`，**不回拨 status**；`run_subagent_loop_with_permissions` 的 `progress_patcher` 参数 → `SubagentSynthesis`；`make_synthesis` 测试构造补 `progress_patcher: None`）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**

```bash
git add src/progress.rs src/teams/subagent_loop.rs src/tools/meta/task.rs
git commit -m "feat(subagent): interception-2 跨厂商回归会话模型 + ProgressPatcher 回写"
```

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 4.1: `trace_sink` 透出

**Files:**
- Modify: `src/teams/trace_sink.rs:119,178-240`

- [x] **Step 1: 写失败测试**（事件 JSON 含 `model_routing`；`None` 时不序列化）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（`SubagentProgressEvent` 加 `#[serde(default, skip_serializing_if = "Option::is_none")] pub model_routing: Option<ModelRoutingInfo>`；`from_progress` 加 `model_routing: p.model_routing.clone()`——terminal 与非 terminal 都透传）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(trace): SubagentProgressEvent 携带 model_routing"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 4.2: daemon API 透出

**Files:**
- Modify: `src/daemon/models.rs:408,439,482`
- Modify: `src/daemon/handlers/agents.rs:180-230,300-320`

- [x] **Step 1: 写失败测试**（`handlers/tests.rs`：目录条目与 `LocalAgentViewResponse.children[]` 携带 `model_routing`）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（三个 response 结构体加 `#[serde(default, skip_serializing_if = "Option::is_none")] pub model_routing: Option<ModelRoutingInfo>`；`assemble_local_view` 的 `DirectChildResponse { ..., model_routing: node.and_then(|p| p.model_routing.clone()) }` 与 `SelfAgentResponse { ..., model_routing: self_node.and_then(|p| p.model_routing.clone()) }`；`to_directory_entry` 同样）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(daemon): 子代理目录与详情响应携带 model_routing"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 4.3: TUI trace 透传

**Files:**
- Modify: `src/tui/app/server_side.rs:455-500`

- [x] **Step 1: 写失败测试**（`trace_event_to_progress` 透传 `model_routing`）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（`model_routing: ev.model_routing.clone()`）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(tui): server_side trace 事件透传 model_routing"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 4.4: `restore.rs` 确认

**Files:**
- Modify: `src/daemon/restore.rs:219`

- [x] **Step 1: 写失败测试**（恢复的 progress `model_routing == None`）

- [x] **Step 2: 运行确认失败**（字段已在 1.1 占位 `None`，此测试天然通过——**注意**：本任务是**验证性**任务，不需要先红；直接写测试并运行确认通过即可）

- [x] **Step 3: 实现**（无需改动；若发现恢复路径把 trace 的 model_routing 反序列化回来，改为显式 `None`）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "test(restore): 恢复的 progress 无 model_routing"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 5.1: Web 类型

**Files:**
- Modify: `web/src/api/types.ts:319,335,359`
- Modify: `web/src/state/subagentTraceStore.ts:13,80-100`

- [x] **Step 1: 写失败测试**（`subagentTraceStore.test.ts`：事件带 `model_routing` 时 `SubagentNode.model_routing` 更新；事件为空时保留旧值）

- [x] **Step 2: 运行确认失败**（`cd web && npx vitest run subagentTraceStore`）

- [x] **Step 3: 实现**

```ts
// types.ts
export type ModelTier = "light" | "medium" | "heavy";
export type RouteSource = "explicit" | "type_default" | "scored" | "classified" | "fallback";
export type FallbackReason =
  | "routing_disabled" | "no_tier_models" | "borderline" | "classifier_failed"
  | "cross_provider_return"
  | { tier_unavailable: ModelTier };
export interface ModelRoutingInfo {
  provider: string;
  model: string;
  tier: ModelTier | null;
  route_source: RouteSource;
  fallback_reason: FallbackReason | null;
  cross_provider: boolean;
  score: number | null;
  returned_to_session: boolean;
}
```

（serde 形态定案见 Task 1.1 Step 3：`RouteSource` / `FallbackReason` 用 `snake_case`；`TierUnavailable(ModelTier)` 是带参数的 enum variant，serde 默认外部标签形态为 `{"tier_unavailable":"heavy"}`，`ModelTier` 自身是 `lowercase`。Task 1.1 的 `cross_provider_return_variant_serializes_snake_case` 测试锁定该形态。）

- `SelfAgentResponse` / `DirectChildResponse` / `AgentDirectoryEntry` 加 `model_routing?: ModelRoutingInfo | null`。
- `SubagentNode` 加 `model_routing?: ModelRoutingInfo`；事件应用处 `model_routing: ev.model_routing ?? existing?.model_routing`。

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(web): ModelRoutingInfo 类型 + trace store 携带路由"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 5.2: `ModelRoutingBadge.tsx`

**Files:**
- Create: `web/src/features/panels/ModelRoutingBadge.tsx`
- Create: `web/src/features/panels/ModelRoutingBadge.test.tsx`

- [x] **Step 1: 写失败测试**（tier 为 null 不渲染 `TierBadge`；`cross_provider = true` 显示警示；`returned_to_session = true` 显示已回归）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（`TierBadge({ tier }: { tier: ModelTier | null })` → `null` 返回 `null`，否则 `<span className="...">{tier}</span>`；`CrossProviderTag` / `ReturnedToSessionTag` 各返回一个小标签，`title` 属性中文说明；颜色用面板现有 Tailwind token）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(web): ModelRoutingBadge（tier / 跨厂商 / 已回归）"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 5.3: `SubagentTreePanel` 行内徽章

**Files:**
- Modify: `web/src/features/panels/SubagentTreePanel.tsx:98,141`
- Modify: `web/src/features/panels/SubagentTreePanel.test.tsx`

- [x] **Step 1: 写 3 个失败测试**（有路由信息显示徽章与模型 / 无路由信息不显示 / 跨厂商显示警示标）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（行内 label 后渲染 `<TierBadge tier={routing?.tier ?? null} />` + `<span className="hidden xl:inline">{routing?.model}</span>` + `<CrossProviderTag />`（条件）；`routing = entry.model_routing ?? traceNodes[entry.agent_id]?.model_routing`）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(web): SubagentTreePanel 行内档位徽章与模型"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 5.4: `SubagentDetailPanel` 头部路由行

**Files:**
- Modify: `web/src/features/panels/SubagentDetailPanel.tsx`
- Modify: `web/src/features/panels/SubagentDetailPanel.test.tsx`

- [x] **Step 1: 写 2 个失败测试**（完整路由依据展示 / 回归重试标识）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（头部状态行（tokens / round 附近）加 `{routing.provider}/{routing.model}` + `<TierBadge>` + 来源文案（`route_source` 映射：explicit → 显式、type_default → 类型默认、scored → 打分、classified → 分类器、fallback → 回退；fallback_reason 非空时追加）+ `<CrossProviderTag>` / `<ReturnedToSessionTag>`；数据源 `self_view.model_routing ?? children.find(c => c.agent_id === nodeId)?.model_routing ?? traceNode?.model_routing`）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(web): SubagentDetailPanel 头部路由依据"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 5.5: Web 全量验证

- [x] **Step 1: 运行** `cd web && npm test`
- [x] **Step 2: 运行** `cd web && npm run lint`
- [x] **Step 3: 全绿后 Commit**（如有 lint 修复）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 6.1: TUI `subagent_status_bar` 档位短标

**Files:**
- Modify: `src/tui/components/subagent_status_bar.rs:80-170`
- Modify: `src/tui/components/subagent_tree.rs:350`（测试 helper 已在 1.1 补 `model_routing: None`）

- [x] **Step 1: 写失败测试**（`make_node` 的 progress 带 `model_routing { tier: Some(Light), model: "glm-5.3-flash", .. }` → 渲染的 label 含 `[L]`；`inner.width >= 100` 时含模型名）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（:86 的 `let label = &node.progress.label;` 之后构造 `let tier_tag = node.progress.model_routing.as_ref().and_then(|m| m.tier).map(|t| match t { ModelTier::Light => "[L]", ModelTier::Medium => "[M]", ModelTier::Heavy => "[H]" }).unwrap_or("")`；拼进 label；`inner.width >= 100` 时追加 `provider/model`，`cross_provider = true` 用 `Color::Rgb(250, 200, 120)`）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(tui): 子代理状态栏档位短标与模型"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 6.2: TUI `subagent_focus_view` 头部路由行

**Files:**
- Modify: `src/tui/components/subagent_focus_view.rs:376-420`

- [x] **Step 1: 写失败测试**（header 含 `provider/model · tier · 来源`，跨厂商 / 已回归标识）

- [x] **Step 2: 运行确认失败**

- [x] **Step 3: 实现**（header 块在现有 status / elapsed 行之后新增一行；`FocusViewState` 需要持有 `model_routing`——`FocusViewState::build` 从 `subagent_tree` 的 progress 读取）

- [x] **Step 4: 运行转绿**

- [x] **Step 5: Commit**（`git commit -m "feat(tui): focus view 头部路由依据"`）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 6.3: TUI 宽度阈值手动验证

- [x] **Step 1: 在 80 / 100 / 120 列终端下观察状态栏与 focus view**
- [x] **Step 2: 若 80 列挤压 label，把阈值从 100 调高或去掉模型名**
- [x] **Step 3: 在 `tasks.md` 的 6.3 勾选说明中记录最终阈值**

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 7.1: `cargo fmt` + `clippy`

- [x] **Step 1:** `cargo fmt -- --check`（零 warning）
- [x] **Step 2:** `cargo clippy --all-targets -- -D warnings`（零 warning）
- [x] **Step 3: Commit**（如有修复）

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 7.2: `cargo test --all` + 回归

- [x] **Step 1:** `cargo test --all`（全绿）
- [x] **Step 2: 特别确认三个回归测试**：`spawned_tier_model_stays_inside_session_override_provider`、`resolve_session_model_applies_override_without_global_write`、`endpoint_for_tier_cross_provider_deterministic`

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 7.3: 手动验证（端到端）

- [x] **Step 1:** 配置 Zhipu（有 light 无 heavy）+ Kimi（有 heavy）+ 全局 `active_model` 指向 Zhipu，派发 `plan` 子代理 → Web 面板显示 Kimi/heavy + 跨厂商标
- [x] **Step 2:** 模拟 Kimi 402 → 子代理回归 Zhipu 会话模型并显示「已回归」
- [x] **Step 3:** TUI focus view 同步展示

> **验证方式说明（用户决定）**：未做真实 provider 端到端。本机 `active_model` 为 Zhipu-Max/glm-5.4 且该厂商有 heavy，无法在不改写用户真实 `settings.json`、不消耗 Kimi 额度的前提下复现跨厂商场景。三项场景由已有自动化测试覆盖并全绿：跨厂商亲和 `config/tests.rs::affine_cross_provider_when_session_provider_missing_tier`、`task/tests.rs::heavy_falls_back_cross_provider_when_session_lacks_tier`、`rlm/pipeline.rs::subtask_client_cross_provider_heavy_marks_flag`；回归重派 `teams/subagent_loop.rs::cross_provider_failure_returns_to_session_model`；面板显示 `SubagentTreePanel.test.tsx`（跨厂商警示）/ `SubagentDetailPanel.test.tsx`（回归标识）/ TUI `subagent_focus_view` 路由行测试。

archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
---

### Task 7.4: 文档

- [x] **Step 1:** 更新 `CHANGELOG.md`（`feat(routing): ...`）
- [x] **Step 2:** 更新 `README` 中「sub-agent models auto-routed」段落的厂商亲和说明
