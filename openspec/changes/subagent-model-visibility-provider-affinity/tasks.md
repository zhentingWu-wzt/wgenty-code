## 1. 数据结构与亲和解析（纯函数层，无 I/O）

- [x] 1.1 在 `src/progress.rs` 定义 `ModelRoutingInfo`（provider / model / tier / route_source / fallback_reason / cross_provider / score / returned_to_session；因 `score: Option<f64>` 只 derive `PartialEq` 不 derive `Eq`），把 `RouteSource` / `FallbackReason` 从 `tools/meta/task/routing.rs` 迁到 `progress.rs`（两者原本**没有** `Serialize`，迁移时补 `Serialize, Deserialize` derive）并在 `routing.rs` 用 `pub use crate::progress::{FallbackReason, RouteSource}` 转发；`FallbackReason` 新增 `CrossProviderReturn` 变体；`SubagentProgress` 新增 `#[serde(default, skip_serializing_if = "Option::is_none")] model_routing: Option<ModelRoutingInfo>`；`ModelsConfig` 新增 `#[serde(skip)] session_model: Option<ModelEndpoint>`（`Default` 补 `None`；唯一的 struct literal `models.rs:1169` 已用 `..Default::default()`，无需改动）；逐处补全 13 个文件中的 `SubagentProgress { .. }` 构造点（不加 `Default`），并给 `SubagentObserver`（`subagent_loop.rs`）新增 `model_routing` 字段在每次回调构造时透传（否则首次回调会把 `task.rs` 写入的值覆盖成 `None`）；确认 `cargo build` 通过
- [x] 1.2 TDD：在 `src/config/models.rs` 为 `session_provider()` 与 `endpoint_for_tier_affine()` 写单测（会话厂商有/无该档位、无 `active_model` 退化、跨厂商标记、多候选确定性顺序、legacy profiles 路径、Light→small→main 兜底），再实现两个函数与 `TierResolution` 结构；现有 `endpoint_for_tier` 单测全部保留并通过
- [x] 1.3 `Settings::small_model_settings()`（`src/config/mod.rs`）改调 `endpoint_for_tier_affine(Light).endpoint`；补一个单测断言 classifier 用的 light 端点跟随 `active_model.provider`

## 2. 三条派发路径写入路由信息

- [x] 2.1 TDD：`src/tools/meta/task/tests.rs` 新增用例——`active_model` 指向 Z 时 light 选 Z/light（而非字母序更前的 A/light）；Z 无 heavy 时选 K/heavy 且 `cross_provider=true`；有 session 覆盖且 Z 无 heavy 时回退会话模型（`FallbackReason::TierUnavailable`）；无 `active_model` 时选择与旧行为一致。先写测试确认失败
- [x] 2.2 `src/tools/meta/task.rs`：`tier_endpoint` 改用 `endpoint_for_tier_affine`，构造 `ModelRoutingInfo`（含 classifier 分支的 `Classified` 来源与分数；`provider` 取 `matched_provider`，兜底路径取 `session_provider()`，均无则 `"legacy"`），写入 `SubagentProgress.model_routing` 并通过 `SpawnChildRequest::with_model_routing` 挂到 coordinator；`run_subagent_loop_with_permissions` 调用处传入 `model_routing`；路由日志加 `provider` / `cross_provider` 字段；`has_light` / `has_heavy` / `decide` 的 `has_tier` 闭包不改；2.1 的测试转绿
- [x] 2.3 `src/agent/coordinator.rs`：`SpawnChildRequest` 新增 `model_routing` + builder；`ScopeState` 新增 `model_routing` 字段（`reserve_child` 内的 `ScopeState` 字面量加字段；`reserve_child_in_group` 委托 `reserve_child` 无需处理；root scope 保持 `None`）；`ChildResult` 新增 `#[serde(default)] model_routing`，`sanitize_child_result` 置 `None`；新增 `attach_model_routing(&self, session_id, &mut result)` 从 `scopes` 读出（scope 条目 terminal 后不删除，与会在 terminal 时 remove 的 `node_types` 不同），在 `record_mapped_child_result` 的 `node_types.remove` 之前调用，并把 `child_result_from_terminal` 改为实例方法调用它（覆盖 group-less 子代理的 join 路径）；补单测「with_model_routing 的 child 失败后 ChildResult 携带路由信息」与「无 model_routing 时为 None」
- [x] 2.4 TDD：`src/tools/meta/rlm/` 新增用例——有 session 覆盖时 delegate 子任务用覆盖厂商的 light；无覆盖、全局偏好 Z、仅 K 有 heavy 时用 K/heavy 且 `cross_provider=true`。先写测试确认失败
- [x] 2.5 `src/tools/meta/rlm/pipeline.rs`：`planner_endpoint` 改为返回 `TierResolution`（两处调用点解构 `.endpoint`，并提升为 `pub(crate)` 供 `rlm/mod.rs` 构造 planner 路由信息）；`tier_for_subtask` 返回类型扩展为含 `Option<FallbackReason>`（显式档位不可用 → `TierUnavailable(t)`；routing disabled → `RoutingDisabled`；边界带 → `Borderline`；否则 `NoTierModels`），现有 4 个 `tier_for_subtask_*` 测试按新元组调整；`subtask_client` 改用 `endpoint_for_tier_affine` 并返回 `(ApiClient, ModelRoutingInfo)`（两处调用点解构）；`build_sub_progress` 新增 `routing: Option<ModelRoutingInfo>` 参数（三处调用点：depth-limit ghost 传 `None`，正常与 replan 路径传 `Some(info)`）；两处 sub-task 预留链式 `.with_model_routing(..)`；三处 `run_subagent_loop_with_permissions` 补新参数；路由日志补 `provider` / `cross_provider` / `fallback_reason` 字段
- [x] 2.6 `src/tools/meta/rlm/mod.rs` + `src/daemon/state.rs`：`RlmDelegateTool` 新增 `session_settings_resolver` + `with_session_settings_resolver`，`execute_with_context` 优先用 resolver 取 session-resolved settings，resolver 返回 `Err` 时 `warn!` 并回退全局 handle（delegate 不因 override 不可用而整体失败，避免留下孤儿 Running root node）；创建 delegate root node `delegate: {task}` 时写入 planner 的 `model_routing`（planner 无独立 progress node，root node 即规划节点的载体）；`state.rs` 构造 `rlm_tool` 时接入同一个 `session_settings_resolver.clone()`；2.4 的测试转绿；补单测「resolver 返回 Err → 使用全局 settings」
- [x] 2.7 `src/daemon/state.rs::resolve_session_model` 三条返回路径（session 不存在 / 无 override / 有 override）均写入 `models.session_model = Some(models.main.clone())`；补单测断言有覆盖 / 无覆盖两种路径下 `session_model` 均等于 `models.main`，且全局 settings handle 不被写入

## 3. 跨厂商失败回归会话厂商（interception-2）

- [x] 3.1 TDD：`src/teams/subagent_loop.rs` 新增用例——(a) 跨厂商 child `ModelUnavailable` → 用 `settings.models.session_model` 重派一次，`select_fallback_model` 不被调用，替换结果的 `model_routing.returned_to_session=true` 且 `cross_provider=false`；(b) 回归重派再失败 → 保留原失败、不尝试 fallback 链、不二次重派；(c) 同厂商 child `ModelUnavailable` → 仍走 `attempt_model_fallback`；(d) `model_routing=None` 的 child → 走原路径；(e) **嵌套场景**：`settings.models.main = Kimi/heavy` 但 `session_model = Zhipu/m2` → 回归目标为 Zhipu/m2；(f) `session_model=None` → 回归目标回退为 `models.main`。先写测试确认失败
- [x] 3.2 实现：从 `attempt_model_fallback` 抽出 `redispatch_child(failed, redispatch_settings, routing, description)`（transcript 取 prompt、ghost context、`run_subagent_loop_with_permissions`、transcript 保存、结果投递；返回的替换 `ChildResult.model_routing = routing`），新增 `attempt_return_to_session`（回归目标 = `settings.models.session_model`，`None` 时回退 `models.main`；更新后的 info 保留原 `route_source` / `score`，`tier: None`，`fallback_reason: Some(CrossProviderReturn)`，`returned_to_session: true`，`cross_provider: false`）；`apply_runtime_fallback` 在 `mark_fallback_used` 之后按 `r.model_routing.cross_provider` 分支；fallback 链重派的 ghost 传 `None` 路由信息；3.1 的测试转绿
- [x] 3.3 新增 `ProgressPatcher` 类型（`src/progress.rs`，`Arc<dyn Fn(&str, &ModelRoutingInfo) + Send + Sync>`），`SubagentSynthesis` 新增 `progress_patcher` 字段，`run_subagent_loop_with_permissions` 新增 `progress_patcher` 参数（8 个调用点：仅 `task.rs` 正常 spawn 传 `Some`，其余传 `None`——delegate 子任务的 patch 因 node_id 不匹配会跳过，记录为已知限制）；`TaskTool` 在 spawn 闭包中构造 patcher（与 `make_progress_callback` 同源 store，按 child node_id 字段级更新 `model_routing`，节点不存在则跳过，**不回拨 status**）；`attempt_return_to_session` 成功后调用 patcher；补单测「回归成功后原 child 的 progress.model_routing 更新为 returned_to_session」与「节点不存在时跳过不报错」

## 4. 透出层（daemon API + trace 事件 + TUI 重建）

- [x] 4.1 `src/teams/trace_sink.rs`：`SubagentProgressEvent` 新增 `model_routing` 字段，`from_progress` 透传；补单测断言事件 JSON 含 `model_routing` 且 `None` 时不序列化
- [x] 4.2 `src/daemon/models.rs` + `src/daemon/handlers/agents.rs`：`SelfAgentResponse` / `DirectChildResponse` / `AgentDirectoryEntry` 新增 `#[serde(default, skip_serializing_if = "Option::is_none")] model_routing`，`assemble_local_view`（self 与 children 的 `cumulative_tokens` 交叉填充处）与 `to_directory_entry` 同步填充；补 handler 测试断言目录条目与详情携带路由信息
- [x] 4.3 `src/tui/app/server_side.rs`：事件→progress 转换处透传 `model_routing`；补单测
- [x] 4.4 `src/daemon/restore.rs`：确认恢复的 progress `model_routing: None`（spec 允许为空）；补单测断言恢复不报错且字段为空

## 5. Web 子代理面板

- [x] 5.1 `web/src/api/types.ts`：新增 `ModelTier` / `RouteSource` / `FallbackReason`（判别联合）/ `ModelRoutingInfo` 类型，`AgentDirectoryEntry` / `DirectChildResponse` / `SelfAgentResponse` 新增 `model_routing?: ModelRoutingInfo | null`；`web/src/state/subagentTraceStore.ts` 的 `SubagentNode` 新增 `model_routing?`，trace 事件应用处 `model_routing: ev.model_routing ?? existing?.model_routing`（事件为空时保留旧值）
- [x] 5.2 新建 `web/src/features/panels/ModelRoutingBadge.tsx`：`TierBadge`（light/medium/heavy）+ `CrossProviderTag` + `ReturnedToSessionTag`；配套 `.test.tsx` 断言 tier 为空时不渲染徽章
- [x] 5.3 `SubagentTreePanel.tsx`：行内 label 后渲染 `TierBadge` + 模型名（模型名用 `hidden xl:inline` 控制宽度，徽章始终显示），跨厂商时 `CrossProviderTag`；数据优先取 directory entry 的 `model_routing`，为空时回落同 `agent_id` 的 trace node；`SubagentTreePanel.test.tsx` 新增「有路由信息显示徽章与模型 / 无路由信息不显示 / 跨厂商显示警示标」三个用例
- [x] 5.4 `SubagentDetailPanel.tsx`：头部状态行加 `provider/model`、`TierBadge`、判定来源文案、`CrossProviderTag` / `ReturnedToSessionTag`；数据取 `LocalAgentViewResponse` 的 `self_view` / `children[].model_routing`，为空时回落 trace node；`SubagentDetailPanel.test.tsx` 新增「完整路由依据展示」与「回归重试标识」两个用例
- [x] 5.5 运行 `npm test` 与 `npm run lint`（web 目录）确认全绿

## 6. TUI 子代理视图

- [x] 6.1 `src/tui/components/subagent_status_bar.rs`（子代理行的实际渲染处；`subagent_tree.rs` 是纯数据结构，只需给测试 helper `make_progress` 补 `model_routing: None`）：在 label 后加档位短标 `[L]` / `[M]` / `[H]`，`inner.width >= 100` 时追加 `provider/model`（跨厂商用警示色）；`progress.model_routing` 已由 `server_side.rs` 透传；补渲染单测
- [x] 6.2 `src/tui/components/subagent_focus_view.rs`：头部新增一行 `provider/model · tier · 来源 [跨厂商] [已回归]`；补单测
- [x] 6.3 手动验证 6.1 的宽度阈值（初始 100）在常见终端宽度下不挤压 label，必要时调整并记录在 tasks 勾选说明中（真实 TestBackend buffer 验证 80/100/120 列：80 隐藏 provider/model，100/120 完整显示；最终阈值维持 `inner.width >= 100`，focus Route 与 Error 可同时显示）

## 7. 全量验证

- [x] 7.1 `cargo fmt -- --check` 与 `cargo clippy --all-targets -- -D warnings` 零 warning
- [x] 7.2 `cargo test --all` 全绿；特别确认 `spawned_tier_model_stays_inside_session_override_provider`、`resolve_session_model_applies_override_without_global_write` 与 `config/tests.rs::endpoint_for_tier_cross_provider_deterministic` 继续通过
- [x] 7.3 手动验证：配置 Zhipu（有 light 无 heavy）+ Kimi（有 heavy）+ 全局 `active_model` 指向 Zhipu，派发 `plan` 子代理 → web 面板显示 Kimi/heavy + 跨厂商标；模拟 Kimi 402 → 子代理回归 Zhipu 会话模型并显示「已回归」（用户决定跳过真实 provider 端到端，本机配置无法复现跨厂商且会消耗额度；由 `affine_cross_provider_when_session_provider_missing_tier`、`heavy_falls_back_cross_provider_when_session_lacks_tier`、`subtask_client_cross_provider_heavy_marks_flag`、`cross_provider_failure_returns_to_session_model` 及 Web/TUI 面板测试覆盖，全绿）
- [x] 7.4 更新 `CHANGELOG.md`（`feat(routing): ...`）与 `README` 中「sub-agent models auto-routed」段落的厂商亲和说明
