# 验证报告：subagent-model-visibility-provider-affinity

- 日期：2026-12-25
- 阶段：Comet verify（full 模式：29 任务 / 3 delta spec / 85 文件）
- 基线：`0242e4a7`（dev merge-base）→ HEAD（分支 `subagent-model-visibility-provider-affinity`，45 commits，+6955 / −560）
- 验证人：主会话（用户决定剩余任务由主 agent 直接执行，最终审查独立性弱于全新 subagent，见「审查方式说明」）
- 执行方式：第 1–3 组主会话直做；4.1–7.2 由 `subagent-driven-development` 逐任务 implementer + 独立 spec/quality reviewer；7.3–7.4 与最终审查由主会话直做

## 1. 总结

| 维度 | 结果 |
|---|---|
| 完整性 | tasks.md 29/29 `[x]`；plan 全部 Step `[x]`（L9 为模板说明文字）；14 条 Requirement 全部有实现落点 |
| 正确性 | 本 change 新增 30 个场景全部有对应自动化测试；4 个既有 fallback 约束场景由既有测试覆盖 |
| 一致性 | 高层 design D1–D8 全部遵循；技术设计 F1–F6 差异表全部按设计落地；delta spec 与 design doc 无矛盾 |
| 门禁 | `cargo fmt --check` ✅ · `cargo clippy --all-targets -D warnings` ✅ · `cargo test --all` 2711/0 ✅ · `npm test` 509/509 ✅ · `npm run lint` 0/0 ✅ · `tsc --noEmit` ✅ · `npm run build` ✅ |

**结论：无 CRITICAL、无 WARNING。可进入归档。**

## 2. 新鲜验证证据（verify 阶段重跑）

| 命令 | 结果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --all-targets -- -D warnings` | exit 0，`Finished` 无诊断 |
| `cargo test --all`（Task 7.2，commit c445f29c 时点） | 2711 passed / 0 failed / 4 ignored（lib 2480 + integration 223 + 其他 8） |
| 三个指定回归测试（单独运行） | `spawned_tier_model_stays_inside_session_override_provider` ✅ · `resolve_session_model_applies_override_without_global_write` ✅ · `endpoint_for_tier_cross_provider_deterministic` ✅ |
| `cd web && npm test`（Task 5.5 修复后） | 62 files / 509 tests passed |
| `cd web && npm run lint` | 0 errors / 0 warnings |
| `cd web && npx tsc --noEmit` | exit 0 |
| `cd web && npm run build` | exit 0（chunk size 警告为基线既有，与 dev 一致） |
| 10fea158 后聚焦复跑 | `daemon::restore` 7 passed · `tui::components::subagent_status_bar` 23 passed |

注：`cargo test --all` 在 10fea158（minor 清理：注释、测试断言加强）之前运行；该提交只改注释与测试断言，生产代码零改动，且所涉两个测试模块已在 10fea158 后单独复跑通过。

## 3. Requirement → 实现 → 测试映射

### 3.1 `subagent-tier-routing`（Modified）

| Requirement | 实现 | 测试 |
|---|---|---|
| 会话厂商亲和（7 场景） | `config/models.rs::endpoint_for_tier_affine` / `session_provider`（D1）；`resolve_session_model` 的 `providers.retain` 保留（D8） | `config/tests.rs::affine_*`（7 个）+ `endpoint_for_tier_cross_provider_deterministic`；`task/tests.rs::routed_light_prefers_session_provider` / `heavy_falls_back_cross_provider_when_session_lacks_tier` / `session_override_lacking_tier_uses_session_model` / `no_active_model_matches_legacy_selection`；`daemon/state.rs::spawned_tier_model_stays_inside_session_override_provider` |
| 分类器用会话厂商 light | `config/mod.rs::small_model_settings` 改调 affine | `config/tests.rs::small_model_settings_follows_session_provider` |
| delegate 流水线使用会话级设置（3 场景） | `RlmDelegateTool::with_session_settings_resolver`；`planner_endpoint` 返回 `TierResolution`；`subtask_client` 返回路由信息 | `rlm/mod.rs::resolver_err_falls_back_to_global_settings` / `planner_routing_marks_cross_provider_fallback`；`rlm/pipeline.rs::planner_endpoint_affine_prefers_session_provider_heavy` / `subtask_client_cross_provider_heavy_marks_flag` |
| 档位判定优先级 / 显式档位 / 类型默认 / 判断密度 / delegate 档位（既有） | `routing::decide` 签名与语义未动（`has_tier` 不做亲和过滤，D1 决策） | 既有 `routing::decide` 20+ 单测全部保留，`cargo test --all` 全绿 |
| 路由依据可追溯（日志 + 结构化字段） | `tracing::debug!(target: "routing", provider, cross_provider)`（D7）；`ModelRoutingInfo` 结构化 | `trace_sink.rs::from_progress_serializes_model_routing_in_json` |

### 3.2 `subagent-dispatch-fallback`（Modified）

| Requirement | 实现 | 测试 |
|---|---|---|
| 跨厂商派发失败时回归会话厂商（5 场景） | `subagent_loop.rs::attempt_return_to_session`（D5）+ `redispatch_child` 抽取；`apply_runtime_fallback` 按 `cross_provider` 分支；`ModelsConfig.session_model`（D4b） | `cross_provider_failure_returns_to_session_model` · `same_provider_failure_uses_fallback_chain` · `no_routing_info_uses_fallback_chain` · `nested_return_targets_root_session_model` · `return_falls_back_to_main_when_session_model_none` · `return_failure_keeps_original_failure` |
| Fallback single-shot / non-recursive / 不链入 fallback 列表 / per-task（既有 4 场景） | `mark_fallback_used` 在分支判断之前调用，两种路径共享配额；回归分支不调用 `select_fallback_model` | `coordinator.rs::fallback_used_tests`（4 个）；`cross_provider_failure_returns_to_session_model` 断言 `select_fallback_model` 不被调用 |
| 既有 model/structural failure 行为不变 | `attempt_model_fallback` 退化为 `redispatch_child` 薄封装 | 既有 53 个 `subagent_loop` 测试全绿 |

### 3.3 `subagent-model-routing-visibility`（New）

| Requirement | 实现 | 测试 |
|---|---|---|
| 子代理进度携带路由信息（6 场景） | `progress.rs::ModelRoutingInfo`（D2）；三条路径写入（D3）；`SpawnChildRequest::with_model_routing` → `ScopeState` → `ChildResult`（D4） | `task/tests.rs`（路由信息断言）· `rlm/pipeline.rs`（planner/subtask）· `subagent_loop.rs`（回归后 `returned_to_session=true`、嵌套指向根会话厂商）· `coordinator.rs::child_result_carries_model_routing_after_failure` / `task_group_result_carries_model_routing` / `child_result_without_model_routing_is_none` |
| 路由信息随子代理视图透出（3 场景） | `daemon/models.rs` 三个 response 结构 `#[serde(default, skip_serializing_if)]`；`assemble_local_view` / `to_directory_entry` 交叉填充（D6）；`restore.rs` 显式 `None` | `daemon/handlers/tests.rs::assemble_local_view_carries_model_routing_for_self_and_children` / `to_directory_entry_carries_model_routing_and_omits_none`；`restore.rs::restored_progress_has_no_model_routing` |
| Web 子代理树显示档位与模型（3 场景） | `SubagentTreePanel.tsx`：directory 优先、trace 回落；`TierBadge` + `hidden xl:inline` 模型 + `CrossProviderTag` | `SubagentTreePanel.test.tsx`（有路由 / 无路由 / 跨厂商）· `ModelRoutingBadge.test.tsx`（9 个） |
| Web 子代理详情显示路由依据（2 场景） | `SubagentDetailPanel.tsx`：`self_view → children → trace` 三级；五值来源映射 + 六值回退原因 | `SubagentDetailPanel.test.tsx`（完整依据 / 回归标识 / children 回落 / trace 回落 / `cross_provider_return` 文案） |
| TUI 子代理视图显示档位与模型（2 场景） | `subagent_status_bar.rs`：`[L]/[M]/[H]` 前缀 + `inner.width >= 100` 显示 `provider/model`；`subagent_focus_view.rs::routing_line` + 动态 header 高度 | status_bar 23 个（含 80/100/120 宽度矩阵）· focus_view 47 个（含路由行、无路由错误行可见、文案对齐 Web） |

## 4. 设计一致性

### 4.1 高层 design.md（D1–D8）

| 决策 | 遵循情况 |
|---|---|
| D1 亲和解析放 `ModelsConfig`，`active_model.provider` 为基准 | ✅ `session_provider()` + `endpoint_for_tier_affine()`；`has_tier` 不过滤（decide 签名不变） |
| D2 `ModelRoutingInfo` 定义在 `progress.rs` | ✅ `progress.rs:51`；`RouteSource` / `FallbackReason` 从 `task/routing.rs` 迁入并补 `Serialize` |
| D3 三条路径统一 helper | ✅ `task.rs::tier_endpoint` 走 affine；`pipeline.rs::planner_endpoint` / `subtask_client`；`rlm/mod.rs` 接 resolver |
| D4 `SpawnChildRequest` → `ScopeState` → `ChildResult` | ✅ `coordinator.rs:779` 写入，`attach_model_routing` 两处回填 |
| D5 interception-2 跨厂商回归分支 | ✅ `apply_runtime_fallback` 按 `cross_provider` 分支；`attempt_return_to_session` 用 `session_model`，`tier: None`，`fallback_reason: CrossProviderReturn` |
| D4b `ModelsConfig.session_model` `#[serde(skip)]` | ✅ `resolve_session_model` 三条返回路径均写入 |
| D6 透出层 | ✅ `trace_sink` / `daemon/models.rs` / TUI `server_side.rs` |
| D7 路由日志升级 | ✅ 三处 `tracing::debug!` 加 `provider` / `cross_provider` |
| D8 `providers.retain` 保留（覆盖硬锁） | ✅ 未动；`spawned_tier_model_stays_inside_session_override_provider` 通过 |

### 4.2 技术设计 F1–F6（核对源码后的修正）

| 差异 | 落地情况 |
|---|---|
| F1 补 `Serialize, Deserialize` | ✅ `progress.rs:19,32` |
| F2 `model_routing` 放 `ScopeState` 而非 `node_types` 注册表 | ✅ `coordinator.rs:250` |
| F3 `ProgressPatcher` 回调替代 store 查找 | ✅ `progress.rs:71` 类型；`task.rs:361` 构造；`subagent_loop.rs:772` 持有 |
| F4 planner 路由挂 delegate root node | ✅ `rlm/mod.rs:88,199` |
| F5 `tier_for_subtask` 扩展返回 `Option<FallbackReason>` | ✅ `pipeline.rs:155-162` |
| F6 在 `record_mapped_child_result` 与 `child_result_from_terminal` 两处共用 `attach_model_routing` | ✅ `coordinator.rs:1055,1780` |

### 4.3 Spec 漂移

Build 阶段未对 delta spec 做增量修改；design doc 与 delta spec 无矛盾。无需 "Implementation Divergence" 节。

## 5. 已知局限与用户决策记录

| 项 | 说明 |
|---|---|
| 7.3 端到端手动验证 | **用户决定跳过真实 provider 端到端**。本机 `active_model` 为 Zhipu-Max/glm-5.4 且该厂商有 heavy，无法在不改写用户真实配置、不消耗 Kimi 额度的前提下复现跨厂商场景。三项场景由已有自动化测试覆盖（见 §3）。 |
| Web lint 基线清理 | `npm run lint` 原有 5 errors / 17 warnings 全部为基线既有问题。**用户决定先修复全部 lint**（扩大范围），涉及 34 个 Web 文件、hooks 生命周期调整。修复经双审查 + 竞态修复复审通过。可见行为变化：统计页 pending 新请求时显示 Loading 而非保留旧 summary；ChangesTab 最新成功才清旧错误。 |
| `event_key` 并行偶发失败 | `loading_selected_session_restarts_session_scoped_readers` 在并行测试中偶发隔离失败（单跑通过）。本次 `cargo test --all` 首次全量 2711/0 未触发。属既有测试隔离问题，不在本 change 范围。 |
| TUI 宽度验证方式 | 6.3 以 Ratatui TestBackend buffer 渲染代替肉眼观察（用户已确认）。CJK 全角字符在真实终端占 2 列，buffer 按字符计数，极端长 CJK label 的观感可能略有差异，不影响按列数的阈值结论。 |
| 7.1 报告措辞 | 原 task-7.1-report 称 clamp 改动由 rlm routing 测试覆盖，不准确；协调者已补跑 `tui::components::subagent_focus_view` 47 passed 并追加报告说明。 |

## 6. 审查方式说明

- 第 4.1–7.2 组的每个任务都经过全新 implementer + 独立 spec reviewer + 独立 quality reviewer；5.2 / 5.4 / 6.2 / 5.5-lint 各经 1 轮修复后 scoped 复审通过。
- 最终全分支审查由主会话直接执行（用户决定不再派发 subagent）。审查覆盖：`progress.rs` 类型定义、`models.rs` 亲和解析、`subagent_loop.rs` interception-2 分支与 `redispatch_child`、`coordinator.rs` 链路、`task.rs` / `rlm/*` child_settings 保留、Web 三个面板组件、TUI `routing_line` 与 header 行预算、daemon/trace serde 形态。无阻塞发现；4 个延后 minor（`types.ts` 注释路径、restore 测试 node_id 断言、status_bar 同厂商色精确断言、EOF 空行）已在 10fea158 / 39b0e2b3 清理。
- 独立性弱于全新 subagent 审查，结论中已如实标注。

## 7. 安全

无硬编码密钥；无新增 `unsafe`；无 `#[allow]` 绕过 lint/clippy；无 eslint-disable 新增（Web lint 修复净增减为 0）。所有新序列化字段均 `#[serde(default)]`，旧 trace 可读。

## 8. 分支处理（用户决定：先同步 dev 再本地合并）

- 合并前 `dev` 领先 merge-base 41 个提交（mcp-hot-reload 归档、remove-toast 合并、background task cancel、stuck detector 哈希）。
- `git merge dev`：13 个重叠文件中 12 个自动合并；唯一冲突 `src/daemon/handlers/tests.rs` 为"两边均在 `mod tests` 末尾追加测试"（本分支 3 个 `model_routing` 测试 vs dev 4 个 mcp reload 测试），两组无关，全部保留。
- **顺手修复 dev 带入的 14 个 clippy 错误**（用户决定）：全部位于 `src/mcp/mod.rs`（mcp-hot-reload 新增，本分支从未触碰），模式 `&[x.clone()]` → `std::slice::from_ref(&x)`；两个被调函数参数均为 `&[McpConfig]` 不可变借用、内部只读比较，语义等价。纯 `dev` 在该修复前 clippy 门禁为红。
- **合并树门禁（新鲜证据）**：`cargo fmt --check` ✅ · `cargo clippy --all-targets -D warnings` 0 · `cargo test --all` **2755 passed / 0 failed / 4 ignored** · `npm run lint` 0/0 · `tsc --noEmit` ✅ · `npm test` **63 files / 534 passed** · `npm run build` ✅。
- 合并提交 `310fb4b3`；`dev` fast-forward 到同一提交（`git merge --ff-only`），主工作区干净。
- 本地 `dev` 领先 `origin/dev`，未推送（用户未要求）。
