# Proposal: subagent-model-visibility-provider-affinity

## Why

子代理档位路由（`has_tier` / `endpoint_for_tier`）在全局 `models.providers` 上按 `(provider_key, model_name)` 字典序取第一个匹配，不感知会话当前模型属于哪个厂商。结果是主 agent 用 Zhipu 而 light 子代理被派到 Kimi/k3.2-flash：凭据、计费、数据边界都和会话不一致，`delegate` 路径甚至完全跳过会话级 settings 解析。同时路由结果只存在于 `tracing::debug`，用户在子代理面板上看不到一个子代理到底用了哪个厂商的哪个模型、是按什么依据选的、有没有跨厂商。

## What Changes

- **优先亲和会话厂商**：`task`（含 borderline classifier）与 `delegate`（planner + sub-task）三条路径的档位候选集统一先在会话当前 provider（`session.model_override.provider` > `models.active_model.provider`）内查找。
- **跨厂商兜底替代「回退会话模型」**：会话厂商内没有该档位时，允许选用其他厂商的同档位模型（保持字典序），并标记 `cross_provider`。这是对 `subagent-tier-routing` 现有「SHALL NOT 跨厂商补档位」条款的**有意修改**。
- **跨厂商失败回归本厂商**：跨厂商派发的子代理遭遇 `ModelUnavailable` 时，interception-2 先用「会话厂商的会话模型」重派一次；失败则保留原失败、降级到父模型。同厂商失败继续走现有 `fallback_models` 链。
- **`delegate` 接入会话 settings 解析**：`RlmDelegateTool` 通过 `session_settings_resolver` 取 session-resolved settings，不再直接读全局 handle。
- **路由信息结构化**：`SubagentProgress` 新增 `model_routing`（provider / model / tier / route_source / fallback_reason / cross_provider / score / 重试标记），随 trace / directory 透出到 daemon API。
- **可见性 UI**：Web `SubagentTreePanel`（行内 tier 徽章 + model）与 `SubagentDetailPanel`（头部状态行 provider/model + tier + 跨厂商警示标）；TUI 子代理树与 focus view 同等展示。

**不拆分说明**：亲和路由、跨厂商重试、可见性三块共享同一条 `model_routing` 数据链（UI 的数据源 = 重试的判断依据），拆成独立 change 会让可见性 change 没有数据源，故保持单一 change。

## Capabilities

### New Capabilities

- `subagent-model-routing-visibility`: 子代理路由结果（厂商 / 模型 / 档位 / 判定来源 / 回退原因 / 是否跨厂商 / 重试标记）作为子代理进度的一部分暴露给 UI（Web 子代理树与详情面板、TUI 子代理树与 focus view），并规定跨厂商的视觉标注。

### Modified Capabilities

- `subagent-tier-routing`: 「档位判定优先级」中的「SHALL NOT 跨厂商补档位」改为「优先会话厂商，无匹配时允许跨厂商同档位兜底并标记」；「路由依据可追溯」从仅日志扩展为结构化字段；新增「会话厂商亲和」与「delegate 流水线使用会话级 settings」要求。
- `subagent-dispatch-fallback`: 「Fallback model selection」新增跨厂商派发失败的首选回退路径（会话厂商的会话模型），同厂商失败与结构性失败的行为不变；单次约束覆盖新路径。

## Impact

- **Rust 配置层**：`src/config/models.rs`（`has_tier` / `endpoint_for_tier` 增加 provider 亲和与 `cross_provider` 输出；新增会话当前 provider 的推导），`src/config/mod.rs`（`small_model_settings` 跟随亲和）。
- **Rust 派发层**：`src/tools/meta/task.rs`、`src/tools/meta/task/routing.rs`、`src/tools/meta/rlm/mod.rs`、`src/tools/meta/rlm/pipeline.rs`（接 session resolver、写 `model_routing`）。
- **Rust 失败处理**：`src/teams/subagent_loop.rs`（interception-2 跨厂商回退分支）。
- **Rust 进度 / API**：`src/progress.rs`、`src/daemon/models.rs`、`src/daemon/handlers/*`、`src/daemon/restore.rs`（新增字段透出与恢复）。
- **TUI**：`src/tui/components/subagent_tree.rs`、`subagent_focus_view.rs`、`subagent_status_bar.rs`。
- **Web**：`web/src/features/panels/SubagentTreePanel.tsx`、`SubagentDetailPanel.tsx` 及对应类型 / 测试。
- **不涉及**：`/model` picker 展示范围、`task` 工具 acknowledgement metadata、`judgment_score` / classifier 算法、`ApiClient` 429 重试策略、`agent.subagent.fallback_models` 配置形态、settings.json 的 tier 声明。
- **兼容性**：仅有 `models.main` 的极旧配置（无 `active_model`）没有亲和基准，路由行为与现状完全一致；所有新字段均为 `Option` / `#[serde(default)]`，旧 trace 数据可读。
