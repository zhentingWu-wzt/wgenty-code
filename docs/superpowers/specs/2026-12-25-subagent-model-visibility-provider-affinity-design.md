---
comet_change: subagent-model-visibility-provider-affinity
role: technical-design
canonical_spec: openspec
archived-with: 2026-12-25-subagent-model-visibility-provider-affinity
status: final
---

# 子代理模型可见性与厂商亲和路由 — 技术设计

日期：2026-12-25
Change：`openspec/changes/subagent-model-visibility-provider-affinity/`（proposal / design / tasks / delta specs 为 canonical 需求源；高层选型 D1–D8 见该目录下 `design.md`，本文不重复理由，只给落地细节，并**修正**核对源码后发现的与 D1–D8 描述不符之处）。

## 0. 与高层设计的差异（核对源码后的修正）

| # | `design.md` 原描述 | 源码实际 | 本文定案 |
|---|---|---|---|
| F1 | `RouteSource` / `FallbackReason` 已是 `Copy + Serialize`，直接复用 | `src/tools/meta/task/routing.rs:51,63` 只 derive `Debug, Clone, Copy, PartialEq, Eq`，**无** `Serialize` | 迁移时补 `Serialize, Deserialize`（§1.2） |
| F2 | `with_model_routing` 写入 "child scope state"，与 `node_type` 同构 | `node_type` 不在 `ScopeState`，而在独立注册表 `node_types`（`coordinator.rs:394`），`record_mapped_child_result` 在 terminal 时 **remove**（`coordinator.rs:1012`）；`scopes` 从不 remove | `model_routing` 放 `ScopeState`（terminal 后仍可读），在 universal chokepoint `record_mapped_child_result` 读出填入 `ChildResult`（§2.3） |
| F3 | 3.3 "通过 `progress_store` 按 child_id 查找并更新" | `SubagentSynthesis` 不持有 `progress_store`；`run_subagent_loop_with_permissions` 也没有 store 参数，progress 经 `on_progress: ProgressCallback`（`Arc<dyn Fn(SubagentProgress)>`，整条记录覆盖）写出 | 给 `SubagentSynthesis` 新增 `progress_patcher: Option<ProgressPatcher>`（`Arc<dyn Fn(&str, &ModelRoutingInfo) + Send + Sync>`），由 `TaskTool` 在 spawn 时注入（§3.4） |
| F4 | "`delegate` 流水线的规划节点 SHALL 同样携带路由信息" | planner 阶段无 coordinator child、无 progress node；但 `RlmDelegateTool::execute_with_context` 在 pipeline 之前创建 root node `delegate: {task}`（`rlm/mod.rs:118-145`） | planner 路由信息写入 delegate root node（§2.6） |
| F5 | `subtask_client` 返回 `ModelRoutingInfo` 含 `fallback_reason` | `tier_for_subtask` 只返回 `(tier, source, score)`，`Fallback` 时无 reason | `tier_for_subtask` 返回类型扩展为含 `Option<FallbackReason>`（§2.6） |
| F6 | "`child_result_from_terminal` 改实例方法从 ScopeState 读" | 两个调用点（`join_children` 1793、`join_children_failfast` 2091）均为 `&self`；但 group 路径的结果由 `record_mapped_child_result` 写入 `task_groups`，不经 `child_result_from_terminal` | 统一在 `record_mapped_child_result` 填充；`child_result_from_terminal` 改实例方法也填充（覆盖无 group 的 join 路径）。两处共用 `Self::attach_model_routing(&self, child_id, session_id, result)`（§2.3） |

其余 D1–D8 决策不变。

## 1. 数据结构（`src/progress.rs`，`src/config/models.rs`）

### 1.1 `ModelRoutingInfo`

```rust
// src/progress.rs
use crate::config::models::ModelTier;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteSource { Explicit, TypeDefault, Scored, Classified, Fallback }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FallbackReason {
    RoutingDisabled,
    NoTierModels,
    TierUnavailable(ModelTier),
    Borderline,
    ClassifierFailed,
    /// 新增：跨厂商子代理 ModelUnavailable 后回归会话模型重派。
    CrossProviderReturn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoutingInfo {
    pub provider: String,
    pub model: String,
    pub tier: Option<ModelTier>,
    pub route_source: RouteSource,
    pub fallback_reason: Option<FallbackReason>,
    pub cross_provider: bool,
    /// `f64` 不实现 `Eq`；若坚持 `PartialEq, Eq` 整体 derive 会编译失败。
    /// 定案：`score: Option<f64>` 且结构体只 derive `PartialEq`，不 derive `Eq`。
    pub score: Option<f64>,
    #[serde(default)]
    pub returned_to_session: bool,
}
```

- `ModelTier` 已 derive `Serialize, Deserialize`（`models.rs`），无需改动。
- `provider` 的来源：`ModelEndpoint` 没有 provider 字段。`TierResolution.matched_provider` 给出 provider key；兜底（small/main）路径的 provider 由 `settings.models.session_provider()` 给出，`None` 时写 `"legacy"`（与 `/model` picker 对 legacy profiles 的称呼一致）。

### 1.2 `RouteSource` / `FallbackReason` 迁移

- 从 `src/tools/meta/task/routing.rs:50-73` 剪切到 `src/progress.rs`（带文档注释）。
- `routing.rs` 顶部加 `pub use crate::progress::{FallbackReason, RouteSource};`，**所有现有 `routing::RouteSource` 导入零改动**（`task.rs`、`pipeline.rs`、`task/tests.rs`）。
- `progress.rs` 新增 `use crate::config::models::ModelTier;`——`config` 是 `progress` 的上游（`progress.rs:9` 已 `use crate::api::ChatMessage`，`config` 无对 `progress` 的依赖），不引入环。

### 1.3 `SubagentProgress.model_routing`

```rust
// src/progress.rs:145  SubagentProgress 新增末尾字段
    /// 本次派发的模型路由结果；未经自动路由的记录（结构性回退叶子、
    /// 父代理自执行、从旧 trace 恢复）为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<ModelRoutingInfo>,
```

13 个文件含 `SubagentProgress { .. }` 字面量（`grep -rl "SubagentProgress {" src/`），生产代码 7 处 + 测试若干；**不用 `..Default::default()`**（`SubagentProgress` 无 `Default`，且加 `Default` 会掩盖遗漏），逐处加 `model_routing: None`。清单：

| 文件 | 位置 | 初始值 |
|---|---|---|
| `src/tools/meta/task.rs` | :1006 | `Some(info.clone())` |
| `src/tools/meta/rlm/mod.rs` | :118（delegate root） | `Some(planner_info)`（§2.6） |
| `src/tools/meta/rlm/pipeline.rs` | `build_sub_progress` :57 | 新增参数 `routing: Option<ModelRoutingInfo>` |
| `src/teams/subagent_loop.rs` | :1258（observer 回调） | **保留上一次的值**：observer 需持有 `model_routing: Option<ModelRoutingInfo>` 字段，每次构造 `SubagentProgress` 时透传（否则第一次回调就把 task.rs 写入的 `model_routing` 覆盖成 `None`） |
| `src/teams/trace_sink.rs` | 测试 :277,:316,:359,:698 | `None` |
| `src/daemon/restore.rs` | :219 | `None`（spec 允许） |
| `src/daemon/run_loop.rs` | grep 定位 | `None` |
| `src/daemon/handlers/tests.rs` | 测试 | `None` |
| `src/tui/app/server_side.rs` | `trace_event_to_progress` :471 | `ev.model_routing.clone()`（§4.1） |
| `src/tui/components/*` | 测试 helper | `None` |

### 1.4 `ModelsConfig` 新增

```rust
// src/config/models.rs:430  ModelsConfig 新增
    /// 根会话生效模型。由 `DaemonState::resolve_session_model` 写入，
    /// `#[serde(skip)]` 不落盘；随 `child_settings = settings.clone()` 保留，
    /// 让嵌套子代理（root→child→grandchild）的 interception-2 仍能回归
    /// 根会话模型。`None`（无 resolver 的路径）时回退 `main`。
    #[serde(skip)]
    pub session_model: Option<ModelEndpoint>,

    /// 亲和基准：全局当前选中模型的厂商。无 `active_model` → `None`。
    pub fn session_provider(&self) -> Option<&str> {
        self.active_model.as_ref().map(|r| r.provider.as_str())
    }

    pub fn endpoint_for_tier_affine(&self, tier: ModelTier) -> TierResolution { ... }
```

- `impl Default for ModelsConfig`（:493）加 `session_model: None`。
- `ModelsConfig` 的 struct literal 仅 `models.rs:1169` 测试 1 处，且已用 `..Default::default()` 覆盖，**无需改动**。
- `resolve_session_model`（`state.rs:2835`）两个 early-return（session 不存在 / 无 override）返回 global 前补 `global.models.session_model = Some(global.models.main.clone())`；末尾 `resolved.models.session_model = Some(resolved.models.main.clone())`。三条返回路径都写，保证有/无 override 均有值。

### 1.5 `TierResolution` 与 `endpoint_for_tier_affine`

```rust
pub struct TierResolution {
    pub endpoint: ModelEndpoint,
    pub cross_provider: bool,
    /// 命中的 provider key；`None` = 走了 legacy profiles / small / main 兜底。
    pub matched_provider: Option<String>,
}

impl ModelsConfig {
    pub fn endpoint_for_tier_affine(&self, tier: ModelTier) -> TierResolution {
        let session_provider = self.session_provider();
        // 1. provider 候选，排序与 endpoint_for_tier :660-672 完全一致
        let mut matching: Vec<(&String, &ProviderModel)> = self.providers.iter()
            .flat_map(|(provider, group)| group.models.iter()
                .filter(move |m| m.tier == Some(tier))
                .map(move |m| (provider, m)))
            .collect();
        matching.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.name.cmp(&b.1.name)));
        // 亲和：先找 session_provider 的候选，否则取字典序第一个
        let pick = match session_provider {
            Some(p) => matching.iter().find(|(k, _)| k.as_str() == p).or(matching.first()),
            None => matching.first(),
        };
        if let Some((provider, model)) = pick {
            if let Some(endpoint) = self.resolve_endpoint(provider, &model.name) {
                let cross = session_provider.is_some_and(|p| p != provider.as_str());
                return TierResolution { endpoint, cross_provider: cross,
                                        matched_provider: Some(provider.clone()) };
            }
        }
        // 2. legacy profiles（与 :679-695 一致，含多候选 warn）
        // 3. small / main 兜底（与 :696-703 一致）
        //    返回 cross_provider=false, matched_provider=None
    }
}
```

**边界**：步骤 1 中若 `session_provider` 命中的候选 `resolve_endpoint` 返回 `None`（配置损坏），当前实现会掉到 legacy profiles 而非尝试其他 provider 候选。这与 `endpoint_for_tier` 现有行为（`.first()` 后 `resolve_endpoint` 失败即掉 profiles）一致，**保持一致**，不额外处理；用单测锁定。

`has_tier` 不改（D1）。

## 2. 三条派发路径

### 2.1 `task` 路径（`src/tools/meta/task.rs`）

改动点（行号为当前 worktree）：

- :950 `let tier_endpoint = match tier {...}` →
  ```rust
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
  注意 `tier == None`（Fallback）时 `provider` 取 `session_provider()`：spec「回退到会话模型的子代理」场景要求模型为会话当前模型名；provider 字段在该场景 spec 未规定，取会话厂商最自然。**会话覆盖场景下** `session_provider()` = 覆盖厂商（`resolve_session_model` 已把 `active_model` 设为 override，`state.rs:2875`）。
- :953 `tracing::debug!(target: "routing", ...)` 加 `provider = %routing_info.provider, cross_provider = %routing_info.cross_provider`。
- :1006 `SubagentProgress { ... }` 加 `model_routing: Some(routing_info.clone())`。
- :838 `SpawnChildRequest::new(description).with_node_type(node_type.clone())` 后链 `.with_model_routing(routing_info.clone())`。
- :873-883 `has_light` / `has_heavy` / `decide` 的 `has_tier` 闭包**不改**（D1）。
- :895 classifier client 仍用 `settings.small_model_settings()`，由 1.6 让它内部改调 affine。

### 2.2 `small_model_settings`（`src/config/mod.rs:274`）

```rust
pub fn small_model_settings(&self) -> Self {
    let mut s = self.clone();
    s.models.main = self.models.endpoint_for_tier_affine(ModelTier::Light).endpoint;
    s
}
```

### 2.3 coordinator（`src/agent/coordinator.rs`）

```rust
// :34 SpawnChildRequest
    pub model_routing: Option<crate::progress::ModelRoutingInfo>,
// new(): model_routing: None
    #[must_use]
    pub fn with_model_routing(mut self, info: crate::progress::ModelRoutingInfo) -> Self { ... }

// :281 ScopeState 新增
    model_routing: Option<crate::progress::ModelRoutingInfo>,

// :759 reserve_child 内 scopes.insert 的 ScopeState 字面量加字段。
// reserve_child_in_group(:895) 委托 reserve_child(:901)，无需单独处理；
// :522 register_root 的 root scope 不需要路由信息，保持 None。
    model_routing: request.model_routing.clone(),

// :224 ChildResult 新增
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_routing: Option<crate::progress::ModelRoutingInfo>,
// sanitize_child_result :1109 构造处
    model_routing: None,

// 新增：从 scope 读出并挂到 result（scope 条目 terminal 后不删除，可安全读）
    async fn attach_model_routing(&self, session_id: &SessionId, result: &mut ChildResult) {
        let scopes = self.scopes.read().await;
        if let Some(info) = scopes.get(&(session_id.clone(), result.child_id.clone()))
            .and_then(|s| s.model_routing.clone()) {
            result.model_routing = Some(info);
        }
    }
```

填充点（两处，覆盖全部 result 构造路径）：

- `record_mapped_child_result`（:996）：在 `self.node_types.write().await.remove(&child_key)` **之前**调用 `attach_model_routing(&child.session_id, &mut result)`——注意该方法内持有 `group_operations` 锁，`attach` 只取 `scopes.read()`，与 `node_types` 无锁序冲突。该方法是 universal terminal chokepoint（group 与非 group、`finish_child` 与 finish-failure 均到达），但 **group-less 子代理在 `record_result` 之前就 early return**（:1015 `let Some(group_id) ... else return Ok(())`），所以 attach 必须放在 early return 之前——但 group-less 时 result 没有去处（只用于 group 记录），因此 **group-less 路径由 `child_result_from_terminal` 覆盖**。
- `child_result_from_terminal`（:1724）改实例方法 `fn child_result_from_terminal(&self, session_id: &SessionId, child_id: &AgentId, terminal) -> ChildResult`，构造后调用 `attach_model_routing`。两处调用点（:1793、:2091）改为 `self.child_result_from_terminal(&child.session_id, &child.agent_id, &terminal)`。

锁序核对：`scopes.read()` 在 `group_operations` 之后获取；现有代码 `reserve_child` 锁序为 `group_operations → node_types`，`reserve_child_in_group` :1011 注释"held since entry → node_types, matching reserve_child"；`scopes.write()` 在 :948 已于 `group_operations` 内使用。`scopes.read()` 是更弱的锁，无新增逆序。

### 2.4 `ChildResult` 的 `Clone + Serialize` 要求

`ChildResult` derive `Debug, Clone, Serialize, Deserialize`，`ModelRoutingInfo` 同样 derive 这四个（§1.1），满足。

### 2.5 observer 透传（`src/teams/subagent_loop.rs`）

`SubagentObserver`（:1127）新增字段 `model_routing: Option<ModelRoutingInfo>`；`run_subagent_loop_with_permissions`（:1757）新增两个尾参数 `model_routing: Option<ModelRoutingInfo>` 与 `progress_patcher: Option<ProgressPatcher>`（§3.4，放在 `background_result_source` 之后，:1841 附近构造 `SubagentSynthesis` 时写入 `progress_patcher`）；:1258 构造 `SubagentProgress` 时 `model_routing: self.model_routing.clone()`（`observer.on_progress` 为 `&self`，直接读字段）。

`run_subagent_loop_with_permissions` 当前有 **8 个外部调用点**，全部需要补两个参数：

| 调用点 | `model_routing` | `progress_patcher` |
|---|---|---|
| `task.rs:1136`（正常 spawn） | `Some(routing_info.clone())` | `Some(patcher)`（§3.4） |
| `task.rs:465`（interception-1 结构性回退 ghost） | `None` | `None` |
| `pipeline.rs:516`（正常 sub-task） | `Some(info.clone())` | `None`（§3.4 已知限制） |
| `pipeline.rs:433`（depth-limit ghost） | `None` | `None` |
| `pipeline.rs:817`（replan 后 sub-task） | `Some(info.clone())` | `None` |
| `run_script.rs:183`、`:243` | `None` | `None` |
| `subagent_loop.rs:1051`（interception-2 redispatch，由 §3.2 的 `redispatch_child` 封装） | 回归：`Some(updated)`；fallback 链：`None` | `None`（ghost 不再嵌套派发） |

**决策**：fallback 链重派的 ghost 不写路由信息（传 `None`），与「结构性回退叶子节点无路由信息」一致；回归重派的 ghost 传更新后的 info 以便 UI 看到最终模型。

### 2.6 `delegate` 路径（`src/tools/meta/rlm/`）

**`pipeline.rs`**

- `planner_endpoint(settings) -> ModelEndpoint`（:120）改为 `-> TierResolution`：`has_tier(Heavy)` 时 `endpoint_for_tier_affine(Heavy)`，否则 `TierResolution { endpoint: main.clone(), cross_provider: false, matched_provider: None }`。两个调用点 :220、:675 改为 `client_for_endpoint(settings, planner_endpoint(settings).endpoint, ...)`；:220 处额外构造 `planner_info` 返回给调用者（见下）。
- `tier_for_subtask`（:142）返回类型改为 `(Option<ModelTier>, RouteSource, Option<FallbackReason>, Option<f64>)`：
  - `Explicit(t) if has_tier(t)` → `(Some(t), Explicit, None, None)`
  - `Explicit(_)` → `(None, Fallback, Some(TierUnavailable(t)), None)`
  - `Unspecified` 且 routing disabled → `(None, Fallback, Some(RoutingDisabled), Some(score))`
  - `Unspecified` 且 `score_only_tier` 命中 → `(Some(t), Scored, None, Some(score))`
  - `Unspecified` 且未命中 → `(None, Fallback, Some(BorderLINE_OR_NO_TIER), Some(score))`，其中 `score` 在 `(boundary_low, boundary_high)` 内为 `Borderline`，否则 `NoTierModels`。
  - 现有测试 :1420、:1435、:1471、:1484 的断言按新元组调整。
- `subtask_client`（:170）改为 `-> (ApiClient, ModelRoutingInfo)`，内部调 `endpoint_for_tier_affine`；两个调用点 :300、:739 解构。
- `run_rlm_pipeline` 签名新增返回值：`Result<(RlmResult, ModelRoutingInfo), String>`——`ModelRoutingInfo` 为 planner 的路由信息，由 `rlm/mod.rs` 写入 delegate root node。或者更简单：`run_rlm_pipeline` 新增参数 `root_progress: Option<ProgressCallback>`，由 `rlm/mod.rs` 把 root node 的回调传入，pipeline 在 planner 阶段 `cb(SubagentProgress { model_routing: Some(planner_info), ..root 的快照 })`。**定案：后者**（与 sub-task 的 `build_sub_progress` 模式一致，且不改变 `run_rlm_pipeline` 的 Result 形状）。但 root node 的完整快照在 `rlm/mod.rs`，pipeline 重建需要 label 等——改为 `rlm/mod.rs` 在创建 root node 时**先用 planner_endpoint 解析一次**写入 `model_routing`，pipeline 内部再解析一次（纯函数，两次结果一致；用单测锁定幂等）。**最终定案**：`planner_endpoint` 提升为 `pub(crate)`，`rlm/mod.rs` 在 :118 创建 root node 时直接调用并写入 `model_routing`，pipeline 不感知 root node。重复解析一次的成本是 O(providers × models) 字典序排序，可忽略。
- `build_sub_progress`（:40）新增参数 `routing: Option<ModelRoutingInfo>`，写入 `SubagentProgress.model_routing`；三个调用点 :401（structural fallback ghost → `None`）、:493（正常路径 → `Some(info)`）、:793（replan 后路径 → `Some(info)`）。
- :356、:774 两处 `SpawnChildRequest::new(&prompt).with_node_type(GeneralPurpose)` 后链 `.with_model_routing(info.clone())`。
- :185、:933 等 `tracing::debug!(target: "routing", ...)` 加 `provider` / `cross_provider` 字段。

**`rlm/mod.rs`**

- :32 `RlmDelegateTool` 新增 `session_settings_resolver: Option<SessionSettingsResolver>`；`new()` 初始化 `None`；新增 `#[must_use] pub fn with_session_settings_resolver(mut self, r) -> Self`。
- :149 `settings_snapshot` 改为：
  ```rust
  let settings_snapshot = self.session_settings_resolver
      .as_ref()
      .and_then(|r| r(session_id.as_str()).ok())
      .unwrap_or_else(|| self.settings_handle.read().expect("lock poisoned: settings").clone());
  ```
  resolver 失败（override 不可用 → `resolve_session_model` bail）时回退全局并 `tracing::warn!`——与 `TaskTool::settings_for_session`（`task.rs:188`）的 `?` 传播不同，delegate 选择降级而非失败，因为 `TaskTool` 的错误会让整次 task 调用失败，而 delegate 已注册 root node，直接失败会留下孤儿 Running 节点。**用单测锁定"resolver 返回 Err → 用全局 settings"。**
- :118 root node `SubagentProgress { ... }` 加 `model_routing: Some(planner_routing_info(&settings_snapshot))`，其中 `planner_routing_info` 在 `pipeline.rs` 内基于 `planner_endpoint` 构造（`route_source: Scored`，因为 planner 固定选 heavy；`tier: Some(Heavy)` 仅当 `matched_provider.is_some()`，否则 `None` + `fallback_reason: Some(NoTierModels)`）。
- :156 `run_rlm_pipeline` 调用不变。

**`daemon/state.rs:1364`**：`RlmDelegateTool::new(...)` 后链 `.with_session_settings_resolver(session_settings_resolver.clone())`。

## 3. interception-2 跨厂商回归（`src/teams/subagent_loop.rs`）

### 3.1 分支（`apply_runtime_fallback` :930）

```rust
// :962 mark_fallback_used 之后
let attempt: Result<ChildResult, String> = match r.model_routing.as_ref() {
    Some(info) if info.cross_provider => self.attempt_return_to_session(&r).await,
    _ => self.attempt_model_fallback(&r).await,
};
match attempt { Ok(n) => out.push(n), Err(_) => out.push(r) }
```

### 3.2 抽公共 `redispatch_child`

从 `attempt_model_fallback`（:982-1140）抽出：

```rust
async fn redispatch_child(
    &self,
    failed: &ChildResult,
    redispatch_settings: Arc<crate::config::Settings>,  // models.main 已设为目标端点
    routing: Option<ModelRoutingInfo>,                  // 传给 observer
    description: &str,
) -> Result<ChildResult, String>
```

内容 = 原 :998-1140（transcript 取 prompt → usage ctx → ApiClient → allowed tools（剔除 task/delegate）→ ghost context → timeout/workdir/permission → `run_subagent_loop_with_permissions(..., Some(routing), ...)` → transcript 保存 → tiered summary → 构造 Completed `ChildResult`）。`attempt_model_fallback` 退化为：选 fallback model → `fallback_model_settings` → `redispatch_child(failed, settings, None, "model fallback")`。新函数 `attempt_return_to_session`：

```rust
async fn attempt_return_to_session(&self, failed: &ChildResult) -> Result<ChildResult, String> {
    let Some(info) = failed.model_routing.as_ref() else {
        return Err("no routing info".into());  // 不可达：调用方已判 cross_provider
    };
    // 回归目标：根会话模型（D4b），None 时退回 main（无 resolver 路径）
    let target = self.settings.models.session_model.clone()
        .unwrap_or_else(|| self.settings.models.main.clone());
    let target_provider = self.settings.models.session_provider().map(str::to_string)
        .unwrap_or_else(|| "legacy".to_string());
    tracing::info!(fallback = "interception2", kind = "cross_provider_return",
        child_id = %failed.child_id, failed_model = %info.model,
        return_model = %target.name, "Cross-provider child failed; re-dispatching on session model");
    let mut s = (*self.settings).clone();
    s.models.main = target.clone();
    let updated = ModelRoutingInfo {
        provider: target_provider,
        model: target.name,
        tier: None,
        route_source: info.route_source,          // 保留原判定来源
        fallback_reason: Some(FallbackReason::CrossProviderReturn),
        cross_provider: false,
        score: info.score,
        returned_to_session: true,
    };
    let result = self.redispatch_child(failed, Arc::new(s), Some(updated.clone()), "session return").await?;
    // 成功后更新原 child 的 progress（§3.4）
    if let Some(patch) = self.progress_patcher.as_ref() {
        patch(failed.child_id.as_str(), &updated);
    }
    Ok(result)
}
```

`redispatch_child` 返回的替换 `ChildResult.model_routing = routing`（回归时为 `Some(updated)`；fallback 链时 `None`）。

**`self.settings` 的语义**：`SubagentSynthesis.settings` 是**该循环**的 settings（root 循环 = session-resolved；child 循环 = `child_settings`）。`session_model` 在两条路径下都指向根会话模型（D4b）。`session_provider()` 在 child 循环下读的是 `child_settings.models.active_model`——`task.rs:968` 的 `child_settings = settings.clone()` 未改 `active_model`，所以仍是会话厂商 ✓。

### 3.3 单次约束

`mark_fallback_used` 位置不变（:962），回归与 fallback 链共享配额；回归失败 `Err` → `out.push(r)` 保留原失败，不二次尝试。

### 3.4 progress patch 通道

```rust
// src/progress.rs
/// 按 child_id 更新已有 progress 记录的 model_routing（字段级 patch，
/// 不覆盖 status / messages 等其他字段）。节点不存在则跳过。
pub type ProgressPatcher = Arc<dyn Fn(&str, &ModelRoutingInfo) + Send + Sync>;

// src/teams/subagent_loop.rs
pub struct SubagentSynthesis { ..., progress_patcher: Option<ProgressPatcher> }
// run_subagent_loop_with_permissions 新增参数 progress_patcher: Option<ProgressPatcher>
//   （见 §2.5 的 8 个调用点表；仅 task.rs:1136 传 Some）
```

`TaskTool` 在 `task.rs` spawn 闭包中构造 patcher（与 `make_progress_callback` 同源 store）：

```rust
let patcher: ProgressPatcher = {
    let store = self.progress_store.clone();
    let sid = session_id.clone();
    let nid = subagent_node_id.clone();
    Arc::new(move |_child_id, info| {
        let store = store.clone(); let sid = sid.clone(); let nid = nid.clone();
        let info = info.clone();
        tokio::spawn(async move {
            let mut s = store.write().await;
            if let Some(p) = s.get_mut(&sid).and_then(|m| m.get_mut(&nid)) {
                p.model_routing = Some(info);
                // 回归重派仍在运行：状态回到 Running 以免 UI 沿用 Failed
                if p.status.is_terminal() { p.status = SubagentStatus::Running; }
            }
        });
    })
};
```

**决策**：terminal → Running 的状态回拨**不做**。`make_progress_callback` 的 `regress` 守卫会拒绝后续非 terminal 快照覆盖 terminal 记录，而回归重派的 ghost 用的是**新 agent_id**（`redispatch_child` 内 `Uuid::new_v4()`），其 progress 回调写的是新 node_id，不会写到原 node。原 node 保持 `Failed` 终态 + `model_routing` 更新为回归后信息；父代理收到的 `ChildResult` 是 Completed。UI 上原行显示「Failed · 已回归 glm-5.3」，与 spec「路由信息更新为会话厂商/会话模型、记录回归重试标记」一致。spec 未要求改 status。**在 Design Doc 记录，不改 status。**

`pipeline.rs` 三处 `run_subagent_loop_with_permissions` 调用的 `progress_patcher` 传 `None`：delegate 子任务是 coordinator 直接 child，其 interception-2 由 **delegate 调用者所在循环**的 `SubagentSynthesis` 处理，该循环的 patcher 绑定的是它自己的 `task` 子代理 node_id（闭包捕获 `nid`），对 delegate 子 child_id 不匹配 → 跳过。**记录为已知限制**：delegate 子任务的回归重试不会更新 progress 的 `model_routing`，但 `ChildResult` 携带正确信息且替换结果正确。

测试 helper `make_synthesis`（`subagent_loop.rs:2934`）与 `:1841` 生产构造处各补 `progress_patcher: None` / `progress_patcher`。

### 3.5 嵌套场景

root（Zhipu）→ child A（Kimi/heavy, cross）→ grandchild B（跨厂商失败）。B 的 interception-2 运行在 **A 的循环**的 `SubagentSynthesis`，`self.settings = A.child_settings`，`session_model = Zhipu 端点`（D4b 随 clone 保留）→ 回归到 Zhipu ✓。单测 `nested_cross_provider_return_targets_root_session_model` 锁定。

## 4. 透出层

### 4.1 trace（`src/teams/trace_sink.rs`）

- `SubagentProgressEvent`（:119 `llm_phase` 之后）加 `#[serde(default, skip_serializing_if = "Option::is_none")] pub model_routing: Option<ModelRoutingInfo>`。
- `from_progress`（:178）加 `model_routing: p.model_routing.clone()`（terminal 与非 terminal 都透传——路由信息在 terminal 后仍需展示）。
- 测试 :277、:316、:359、:698 构造处加 `model_routing: None`。

### 4.2 daemon API（`src/daemon/models.rs`，`src/daemon/handlers/agents.rs`）

- `SelfAgentResponse`（:408）、`DirectChildResponse`（:439）、`AgentDirectoryEntry`（:482）各加 `#[serde(default, skip_serializing_if = "Option::is_none")] pub model_routing: Option<ModelRoutingInfo>`。
- `to_directory_entry`（:300）加 `model_routing: node.and_then(|p| p.model_routing.clone())`。
- `assemble_local_view` / self / children 构造处同样交叉填充（grep `cumulative_tokens:` 在 `agents.rs` 中的位置即交叉填充点）。

### 4.3 TUI（`src/tui/app/server_side.rs`，`src/tui/components/`）

- `server_side.rs:471` `trace_event_to_progress` 加 `model_routing: ev.model_routing.clone()`。
- **树渲染实际在 `subagent_status_bar.rs::render`**（:19），不在 `subagent_tree.rs`（纯数据结构）。在 :86-104 的 `detail` 构造前加档位短标：`let tier_tag = node.progress.model_routing.as_ref().and_then(|m| m.tier).map(|t| match t { Light => "[L]", Medium => "[M]", Heavy => "[H]" }).unwrap_or("")`，拼在 label 后；`inner.width >= 100` 时再追加 `provider/model`（跨厂商时 `text_warning` 等价的 `Color::Rgb(250, 200, 120)`）。宽度阈值 100 为初始值，6.3 手动验证后调整。
- `subagent_focus_view.rs::render`（:376）头部加一行：`provider/model · tier · source · [跨厂商] [已回归]`。
- `subagent_tree.rs` 测试 helper `make_progress`（:350）加 `model_routing: None`。

### 4.4 restore（`src/daemon/restore.rs:219`）

`model_routing: None`，不改。

## 5. Web

- `web/src/api/types.ts`：新增 `ModelRoutingInfo`、`RouteSource`、`FallbackReason`（`{ tier: 'light'|'medium'|'heavy' } | 'routing_disabled' | ...` 判别联合）、`ModelTier`；`SelfAgentResponse` / `DirectChildResponse` / `AgentDirectoryEntry` 加 `model_routing?: ModelRoutingInfo | null`。
- `web/src/state/subagentTraceStore.ts:13` `SubagentNode` 加 `model_routing?: ModelRoutingInfo`，:80-100 事件应用处 `model_routing: ev.model_routing ?? existing?.model_routing`（trace 事件 `None` 时保留旧值，避免非 terminal 事件把路由信息冲掉）。
- `web/src/features/panels/ModelRoutingBadge.tsx`（新建）：`TierBadge`（tier 为 null 不渲染）、`CrossProviderTag`、`ReturnedToSessionTag`。
- `SubagentTreePanel.tsx`：行渲染处（:98 / :141 附近的 entry 渲染）在 label 后渲染 `<TierBadge>` + `model_routing.model`，优先用 directory entry 的 `model_routing`，为空时回落到同 `agent_id` 的 trace node。宽度：用 Tailwind `hidden xl:inline` 控制模型名，徽章始终显示。
- `SubagentDetailPanel.tsx`：头部状态行加 `provider/model · <TierBadge> · 来源文案 · <CrossProviderTag/> · <ReturnedToSessionTag/>`；数据源 `LocalAgentViewResponse.self_view/children[].model_routing`，回落 trace node。
- 文案：沿用硬编码英文 + `title` 中文说明。

## 6. 测试策略（与 tasks.md 对应）

| 层 | 用例 | 锁定的行为 |
|---|---|---|
| `config/models.rs` | `affine_prefers_session_provider` / `affine_cross_provider_when_missing` / `affine_without_active_model_matches_legacy` / `affine_deterministic_across_providers` / `affine_falls_through_to_profiles` / `affine_light_to_small_to_main` / `affine_after_override_retain_only_one_provider` | D1 + D8 |
| `config/mod.rs` | `small_model_settings_follows_session_provider` | §2.2 |
| `task/tests.rs` | Z-light 优先 / Z 无 heavy → K/heavy cross / 覆盖 + Z 无 heavy → main + TierUnavailable / 无 active_model 与旧一致 / `model_routing` 字段值 | §2.1 |
| `coordinator.rs` | `with_model_routing_child_failed_result_carries_routing`（reserve → finish Failed → join） / `without_model_routing_result_is_none` | §2.3 |
| `rlm/pipeline.rs` | `tier_for_subtask_*` 调整 + `planner_endpoint_affine` + `subtask_client_cross_provider` | §2.6 |
| `rlm/mod.rs` | `resolver_err_falls_back_to_global_settings` | §2.6 |
| `subagent_loop.rs` | (a) 跨厂商回归成功 (b) 再失败保留原失败 (c) 同厂商走 fallback 链 (d) `None` 走原路径 (e) 嵌套回归根会话模型 (f) `select_fallback_model` 不被调用 | §3 |
| `trace_sink.rs` | JSON 含 `model_routing` / `None` 不序列化 | §4.1 |
| `handlers/tests.rs` | 目录条目与详情携带路由信息 | §4.2 |
| `server_side.rs` | 事件→progress 透传 | §4.3 |
| `restore.rs` | 恢复后 `model_routing: None` | §4.4 |
| `subagent_status_bar.rs` / `subagent_focus_view.rs` | 渲染含 `[L]` / `provider/model` | §4.3 |
| Web vitest | `ModelRoutingBadge` 1 + Tree 3 + Detail 2 | §5 |
| 回归 | `spawned_tier_model_stays_inside_session_override_provider` / `resolve_session_model_applies_override_without_global_write` / `endpoint_for_tier_cross_provider_deterministic` | 不变 |

## 7. 风险

- **observer 覆盖**（§1.3）：`SubagentObserver` 每轮回调都整条重建 `SubagentProgress`，若漏传 `model_routing`，task.rs 写入的值会在第一次回调后被 `None` 覆盖——这是最容易被遗漏的点，单测 `observer_preserves_model_routing_across_callbacks` 锁定。
- **`record_mapped_child_result` 的 group-less early return**：group-less 子代理的 result 不存入 task_groups，仅由 `join_children` 路径构造，故 `child_result_from_terminal` 实例化 + attach 是必要的，不是冗余。
- **`resolve_session_model` 三条返回路径**：漏写任一条会让 `session_model = None`，回归退化为「父模型」（无 resolver 路径的既有语义），不致崩溃但不符合 spec 嵌套场景。
- **delegate 子任务 progress patch 不生效**（§3.4）：已知限制，`ChildResult` 正确。
