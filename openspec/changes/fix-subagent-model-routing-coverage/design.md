# Design: fix-subagent-model-routing-coverage

## Context

动机见 `proposal.md`。本节只列约束现状。

**路由信息的运行时链路**

```
调用方构造 ModelRoutingInfo
   │
   ├─▶ coordinator.reserve_child_in_group(.with_model_routing(routing))   → ScopeState.model_routing（终态回填 ChildResult）
   ├─▶ build_sub_progress(.., Some(routing))                              → progress store 节点初始 routing
   └─▶ run_subagent_loop_with_permissions(.., model_routing, ..)          → SubagentObserver.model_routing
                                                                            │
   每次 progress 回调：cb(SubagentProgress { model_routing: self.model_routing.clone(), .. })
                                                                            │
                                                                            ▼
                                                              TraceEvent::from_progress → trace 文件 / SSE → Web / TUI
```

**硬约束**

| # | 约束 | 来源 |
|---|---|---|
| C1 | `SubagentObserver` 每次回调都用自身 `model_routing` 覆盖 progress 中的该字段；参数为 `None` 时首次回调即清空 store 里已有的路由 | `subagent_loop.rs` `SubagentObserver.model_routing` 字段注释 |
| C2 | 主 spec 规定结构性回退叶子节点与未经自动路由的子代理路由信息 SHALL 为空 | `openspec/specs/subagent-model-routing-visibility/spec.md` |
| C3 | `run_script` 直接使用全局 settings 主模型，没有路由决策，也没有 progress store | `run_script.rs:76-125` |
| D1 | ghost 自执行路径（`task.rs:488`、`pipeline.rs:488`）没有 progress store 可回写，`progress_patcher` 必须允许为空 | 现状 |
| C4 | `pipeline.rs:574` 作用域内已有 `routing`（第 212 行 `subtask_client` 构造），`build_sub_progress` 也用了它 | 现状 |

## Goals / Non-Goals

**Goals**

- `delegate` 子任务节点运行期间每条进度记录都携带路由信息（修 `pipeline.rs:574`）。
- 跨厂商回归重派成功后，原节点路由更新为「已回归」（修 `subagent_loop.rs:1120` 补 patcher）。
- 让「本应路由却没传」在**编译期**失败，而不是靠 reviewer 记忆。

**Non-Goals**

- 不改路由决策逻辑（`tier_for_subtask` / `endpoint_for_tier_affine`）。
- 不改 `SubagentObserver` 的覆盖语义（C1 是现有契约，靠调用方传对来修）。
- 不给 ghost / `run_script` 补路由信息（C2）。
- 不改 Web/TUI 渲染与事件载荷格式。

## Decisions

### D1：用 `RoutingDisclosure` 枚举替代 `Option<ModelRoutingInfo>`

**选择**：在 `subagent_loop.rs` 新增 crate 内枚举，并替换参数类型。

```rust
/// 调用方对「本次子代理执行是否经自动路由」的显式表态。
/// 取代 `Option<ModelRoutingInfo>`：`None` 不再可写，每个调用点必须二选一。
#[derive(Clone)]
pub(crate) enum RoutingDisclosure {
    /// 经自动路由派发：每次进度回调携带该路由信息。
    Routed(ModelRoutingInfo),
    /// 未经自动路由（深度限制 ghost 自执行、`run_script`）：进度路由信息为空，
    /// 对应主 spec「未经自动路由派发的子代理路由信息 SHALL 为空」。
    Unrouted,
}
```

`SubagentObserver.model_routing` 保持 `Option<ModelRoutingInfo>`，由 `RoutingDisclosure` 解包得到（`Routed(x) => Some(x)`，`Unrouted => None`）。observer 与 progress 回调路径零改动。

**理由**：把「忘了传」从运行时静默退化（`None`）变成编译错误；`Unrouted` 的名字和文档把 spec 边界写在类型里。

**备选 A**：保留 `Option`，加契约测试 grep 所有调用点。→ 脆弱（grep 字符串）、新增调用点时测试不一定被同步更新。**否决**。

**备选 B**：改为非 Option 的 `ModelRoutingInfo`，ghost/run_script 造一个 `RouteSource::Unrouted` 哨兵值。→ 违反 C2：spec 要求这些节点路由信息**为空**，哨兵值会序列化进 trace 并被 Web 渲染成徽章。**否决**。

### D2：`progress_patcher` 保持 `Option`

**选择**：只改 `model_routing` 参数类型，`progress_patcher` 不动。

**理由**：D1 约束下 ghost/run_script 没有可回写的目标，强制非 Option 没有意义；且 patcher 漏传的后果（回归标记不更新）只影响已 `Routed` 的路径，review 时可见。

### D3：`pipeline.rs:574` 直接复用作用域内的 `routing`

**选择**：把 `None, // model_routing` 改为 `RoutingDisclosure::Routed(routing.clone())`。

**理由**：该 `routing` 已被 `build_sub_progress` 写进 progress store 作为节点初始值，observer 传同一个值才能保证运行期不被清空。不新造 routing，避免两处判定不一致。

### D4：`redispatch_child` 透传 `self.progress_patcher.clone()`

**选择**：`subagent_loop.rs:1120` 的 `progress_patcher` 参数由 `None` 改为 `self.progress_patcher.clone()`。

**理由**：`apply_runtime_fallback` 在重派成功后已调用 `patch(failed.child_id, &updated)` 更新原节点（`subagent_loop.rs:1055-1057`），但重派 loop 本身的回调缺少 patcher 时，原节点的**运行期**进度仍显示旧路由；传入后 `task.rs:1087` 创建的 patcher 能同时覆盖两条路径。ghost 的 `child_id` 是新生成的，不会误写到原节点。

## Risks / Trade-offs

- [`Unrouted` 被误用于本应路由的路径] → 表现与现状相同（无徽章），不产生错误数据；枚举名与文档把 spec 边界写明，review 时一眼可见。
- [签名变更触及 8 个调用点 + 测试] → 全部为 crate 内函数，编译器逐一报错定位，无遗漏风险。
- [`redispatch_child` 传入 patcher 后对同一节点双重回写] → 两次写入的值一致（`updated` 与 observer 携带的 routing 同源），幂等。
- [`SubagentObserver.model_routing` 仍是 `Option`] → 内部字段，不外泄；`RoutingDisclosure` 在构造处解包一次即可。

## Migration Plan

1. 新增 `RoutingDisclosure` + 改签名（编译报错定位全部调用点）。
2. 逐点表态：`task.rs:1190` / `pipeline.rs:880` → `Routed`；`pipeline.rs:574` → `Routed(routing)`；`subagent_loop.rs:1120` → `Routed` + patcher；`task.rs:488` / `pipeline.rs:488` / `run_script.rs:183,245` → `Unrouted`。
3. 回滚：单一提交 revert 即可；无数据迁移、无载荷格式变更。
