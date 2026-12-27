# Proposal: fix-subagent-model-routing-coverage

## Why

`subagent-model-visibility-provider-affinity` 已归档并合入 dev，但 Web/TUI 子代理树只在走 `task` 工具主路径时显示路由徽章。根因：`run_subagent_loop_with_permissions` 的 `model_routing: Option<ModelRoutingInfo>` 参数在 8 个调用点中有 6 个传 `None`，其中 **`delegate` 流水线主执行路径**（`src/tools/meta/rlm/pipeline.rs:574`）作用域内已有 `routing` 却未传入，`SubagentObserver` 首次 progress 回调把 progress store 里已有的路由信息**覆盖成 `None`**——这是实现 bug，与主 spec「`delegate` 流水线的规划节点与每个子任务节点 SHALL 同样携带路由信息」直接矛盾。另有跨厂商回归重派路径（`subagent_loop.rs:1120`）传了 routing 但漏传 `progress_patcher`，导致「已回归」标记无法更新到原节点。

## What Changes

- **修复 RLM 主执行路径丢路由**：`pipeline.rs:574` 把已在作用域内的 `routing` 传入 `run_subagent_loop_with_permissions`，使 `delegate` 子任务节点在运行期间即携带档位/跨厂商/回退信息，与规划节点一致。
- **修复跨厂商回归重派的进度回写**：`subagent_loop.rs:1120`（`redispatch_child`）传入 `self.progress_patcher.clone()`，使回归重派成功后原节点的路由信息被更新为「已回归」。
- **参数类型改为编译期强制**：`run_subagent_loop_with_permissions` 的 `model_routing: Option<ModelRoutingInfo>` 替换为 `model_routing: RoutingDisclosure`（crate 内枚举：`Routed(ModelRoutingInfo)` | `Unrouted`）。每个调用点必须显式表态，`None` 不再可写；`Unrouted` 仅允许未经自动路由的路径（深度限制 ghost 自执行、`run_script`）使用。
- **不变**：`progress_patcher` 保持 `Option`（ghost 与 `run_script` 路径没有 progress store 可回写）。路由决策逻辑（`tier_for_subtask` / `endpoint_for_tier_affine`）、`SubagentObserver` 的透传语义、Web/TUI 渲染均不动。
- **不动**：深度限制 ghost 路径（`task.rs:488`、`pipeline.rs:488`）与 `run_script` 两处保持「无路由信息」，遵守主 spec「结构性回退叶子节点无路由信息」与「未经自动路由派发的子代理路由信息 SHALL 为空」。

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

- `subagent-model-routing-visibility`: 补充验收场景——`delegate` 子任务节点在**运行期间**（非仅终态）即携带与规划节点一致的路由信息；跨厂商回归重派成功后原节点的重试标记 SHALL 更新为「已回归」。现有「结构性回退叶子节点无路由信息」场景保持不变。

## Impact

- **后端**：`src/teams/subagent_loop.rs`（新枚举 `RoutingDisclosure`、签名变更、`redispatch_child` 补 patcher、单测）、`src/tools/meta/rlm/pipeline.rs`（3 处调用点表态 + 回归测试）、`src/tools/meta/task.rs`（2 处调用点表态）、`src/tools/meta/run_script.rs`（2 处调用点表态）。无新 crate 依赖。
- **接口**：`run_subagent_loop_with_permissions` 为 crate 内函数，签名变更不外泄；HTTP/WS/SSE 载荷格式不变。
- **风险**：`Unrouted` 被误用于本应路由的路径时，表现为与现状相同的「无徽章」，不会产生错误数据。
