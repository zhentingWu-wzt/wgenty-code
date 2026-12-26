## 1. 类型与签名（编译期强制）

- [ ] 1.1 在 `src/teams/subagent_loop.rs` 新增 `pub(crate) enum RoutingDisclosure { Routed(ModelRoutingInfo), Unrouted }`（含文档注释，写明 `Unrouted` 对应主 spec「未经自动路由派发的子代理路由信息 SHALL 为空」）；`run_subagent_loop_with_permissions` 的 `model_routing: Option<ModelRoutingInfo>` 参数改为 `RoutingDisclosure`，函数内解包为 `Option` 赋给 `SubagentObserver.model_routing`（observer 与 progress 回调路径不改）；`cargo check -p wgenty_code --all-targets` 应在全部 8 个调用点报类型错误（作为「无遗漏」的证据记录）
- [ ] 1.2 新增单测：`RoutingDisclosure::Routed(x)` 解包得 `Some(x)`、`Unrouted` 解包得 `None`；现有 `progress.model_routing` 透传测试（`subagent_loop.rs:2483` 一带）保持通过

## 2. 调用点表态

- [ ] 2.1 `src/tools/meta/rlm/pipeline.rs:574`（delegate 主执行路径）改为 `RoutingDisclosure::Routed(routing.clone())`——复用 `build_sub_progress` 已使用的同一 `routing`；新增回归测试：RLM 子任务执行期间发出的 progress 事件 `model_routing` 与 `subtask_client` 返回的 routing 一致且不为空
- [ ] 2.2 `src/teams/subagent_loop.rs:1120`（`redispatch_child`）改为 `RoutingDisclosure::Routed(routing)` 并把 `progress_patcher` 由 `None` 改为 `self.progress_patcher.clone()`；扩展现有 `return_success_patches_original_child_progress` 测试，断言重派 loop 的 progress 回调也到达 patcher 且 `returned_to_session == true`
- [ ] 2.3 `src/tools/meta/task.rs:1190` 与 `pipeline.rs:880` 改为 `RoutingDisclosure::Routed(..)`（行为不变）
- [ ] 2.4 `task.rs:488`、`pipeline.rs:488`（深度限制 ghost）与 `run_script.rs:183`、`:245` 改为 `RoutingDisclosure::Unrouted`（行为不变，遵守 spec「结构性回退叶子节点无路由信息」）

## 3. 验证收尾

- [ ] 3.1 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code subagent_loop` / `rlm` / `task::` 全绿；`cargo test --all` 全绿
- [ ] 3.2 `openspec validate fix-subagent-model-routing-coverage --strict` 通过；更新 `CHANGELOG.md`（`fix(subagent): carry model routing through delegate pipeline and cross-provider redispatch`）
