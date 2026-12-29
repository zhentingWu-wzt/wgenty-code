# Task 10 报告：headless 子代理权限继承（F1）

## 结论

已实现 `SubagentPermissionSeed` 和权限继承构建器，将 Propose root 的权限模式、审批 bridge、session rules、Propose approval cache 穿透到 RLM delegate、RunScript `task()`、模型 fallback 三条 headless 子代理路径。

修复前这些路径使用 `SubagentPermissionContext::headless()`，无条件得到 `Normal/Normal + bridge=None + 私有空 cache`；修复后生产装配点显式传入调用方权限快照。无 bridge 的 Propose 调用保持 fail-closed，不降级为 Normal。

## 实现内容

### 1. 权限上下文和 seed

`src/teams/guarding_tool_port.rs`：

- 新增 `SubagentPermissionSeed { root_mode, effective_mode, bridge, session_rules, propose_cache }`。
- 新增 `SubagentPermissionContext::headless_with_seed(workspace, agent_id, seed)`。
- 新增 `with_inherited_mode`、`with_bridge`、`with_session_rules`、`with_propose_cache`。
- 新增 `permission_seed()`，用于模型 fallback 从当前子代理权限上下文克隆共享句柄。
- `headless()` 本身保持原行为，兼容其他独立/测试调用者；没有 seed 的旧测试装配仍使用默认 Normal/无 bridge。

### 2. RLM 工具与 pipeline

`src/tools/meta/rlm/mod.rs`、`src/tools/meta/rlm/pipeline.rs`、`src/daemon/state.rs`：

- `RlmDelegateTool` 增加 permission bridge/session rules/propose cache、permission mode store、session permission resolver 字段及 builder。
- `execute_with_context` 构造 seed 并传给 `run_rlm_pipeline`。
- pipeline 的三个执行位置（普通 child、结构 fallback ghost、replan replacement child）全部使用 `headless_with_seed`。
- Daemon 使用与 `TaskTool` 相同的 `permission_bridge`、`shared_session_rules`、`propose_cache` 和 `permission_modes` 注入 RLM。

### 3. RunScript 工具

`src/tools/meta/run_script.rs`、`src/daemon/state.rs`：

- `RunScriptTool` 增加同一组权限句柄和 resolver 字段及 builder。
- `execute_with_context` 为每次 `task()` 闭包捕获同一权限 seed；正常 child 和结构 fallback ghost 两处均使用 `headless_with_seed`。
- Daemon 注入方式与 TaskTool/RLM 一致。
- 未改动 `exec` 裸命令路径，也未改动 Rhai 同步回调的 runtime 架构（Task 11 范围）。

### 4. 模型 fallback

`src/teams/subagent_loop.rs`：

- `SubagentSynthesis` 增加 `permission_seed: Option<SubagentPermissionSeed>`。
- `run_subagent_loop_with_permissions` 在创建 synthesis 前从 `permission` 提取 seed。
- `redispatch_child` 优先 `headless_with_seed`；旧的手工 synthesis 测试装配为 `None` 时保留旧 headless 行为。

### 5. 根模式解析

RLM 和 RunScript 与 `TaskTool::permission_entry_for_session` 采用同一优先级：

1. Daemon 注入的 `session_permission_resolver(session_id)`（session override > project store > default）。
2. 没有 resolver 时，若存在 `context.workdir`，使用 `PermissionModeStore::get(workdir)`。
3. 无 resolver 且无 workdir，回退 `RootPermissionMode::Normal`。

`effective_mode` 从可信 `ToolContext.effective_mode` 取得，避免用可能不同的全局快照覆盖本次调用。

`SessionPermissionResolver` 的类型可见性从私有提升为 `pub(crate)`，供同 crate 的 RLM/RunScript 复用；没有引入 `teams -> daemon` 依赖，也没有改变 `validate_tool_call`/`validate_tool_call_shared` 签名或增加 `_ =>` 通配分支。

## 测试与证据

### RED（修复前）

在原始 HEAD `b2ec41e5` 上先添加 `propose_headless_subagent_write_requires_bridge_approval`，以 Propose 的预期运行 headless 子代理工具调用：

```text
cargo test -p wgenty_code --lib propose_headless_subagent_write_requires_bridge_approval -- --nocapture

thread 'teams::guarding_tool_port::tests::propose_headless_subagent_write_requires_bridge_approval' panicked:
Propose headless child must publish a bridge pending ask, not run as Normal
test result: FAILED. 0 passed; 1 failed; ... finished in 1.05s
```

bridge 一直没有 pending，调用被当作 Normal 直接执行。实现 builder/seed 后，同一测试使用 `headless_with_seed` 并主动拒绝审批，变为通过。

### GREEN：新增端到端/安全测试

- RLM 真实 `RlmDelegateTool -> run_rlm_pipeline -> run_subagent_loop_with_permissions -> GuardingToolPort`：
  - `propose_rlm_child_file_write_publishes_bridge_pending`
  - `propose_rlm_child_memory_add_publishes_bridge_pending`
- RunScript 真实 Rhai `task()` 子代理：
  - `propose_run_script_child_file_write_publishes_bridge_pending`
  - `propose_run_script_child_memory_add_publishes_bridge_pending`
- 模型 fallback 真实 `SubagentSynthesis::redispatch_child`：
  - `propose_model_fallback_file_write_publishes_bridge_pending`
  - `propose_model_fallback_memory_add_publishes_bridge_pending`
- `propose_headless_subagent_write_requires_bridge_approval`：通用 headless seed 的 pending + deny + 无副作用。
- `propose_seed_without_bridge_denies_non_read_only_tool`：Propose 无 bridge 返回 `approval_unavailable`，文件不写入。
- `propose_seed_reuses_shared_approval_cache`：root 预批准同参数后，无 bridge 也可通过共享 cache 执行。
- `non_propose_seed_preserves_headless_policy_behavior`：默认 seed 与原 headless 一致，工作区内写入仍要求审批、无 bridge fail-closed。

端到端测试均使用本地 mock model 驱动真实工具调用；等待 bridge 出现 `propose:<tool>:` pending 后主动 deny，再断言副作用不存在，避免只检查最终 pending 列表造成误判。

### 默认特征定向结果

- `cargo test -p wgenty_code propose_`：lib 29 passed；集成与 wiring targets 也通过。
- `cargo test -p wgenty_code rlm`：lib 54 passed；相关 wiring tests 3 passed。
- `cargo test -p wgenty_code run_script`：默认特征未启用 Rhai，lib 0 tests；`run_script_terminal_construction_uses_tiered_summary_not_500_char_truncation` 1 passed。
- `cargo test -p wgenty_code subagent_loop`：lib 66 passed。
- `cargo clippy -p wgenty_code --all-targets -- -D warnings`：通过。
- `cargo test -p wgenty_code --lib -- --test-threads=1`：**2731 passed, 0 failed, 1 ignored**（232.22s）。

### RunScript 特征的独立验证（不扩大修复范围）

仓库默认 feature 不含 `scripting`。显式 `--features scripting` 编译 lib tests 时，被任务范围外既有错误阻断：

```text
src/agent/runtime/compaction.rs:832:29: cannot add `&std::string::String` to `std::string::String`
```

为验证本任务代码，在临时 worktree `/tmp/task10-scripting-verify` 复制本任务 diff，仅对范围外这一处做临时 `as_str()` 编译修补（该修补不进入提交），运行：

```text
cargo test --manifest-path /tmp/task10-scripting-verify/Cargo.toml \
  -p wgenty_code --lib --features scripting propose_run_script_child -- --nocapture
```

结果：2 passed, 0 failed（0.66s）。临时 worktree 的 runtime/test 驱动调试不属于生产改动；生产 `Handle::block_on` 保持原样。用户已确认 RunScript 原 runtime 问题先跳过。

## 范围与关注点

- 仅修改 brief 允许的 7 个源文件；报告为本文件。既有未跟踪 `.wgenty-code/sdd-archive/` 不纳入提交。
- `teams/` 没有依赖 `daemon/`。
- 非 Propose 的权限算法和 tool policy 未改；仅新增共享 bridge/rules/cache 的可选继承，以及本应是同一 root 的 mode 快照。
- RunScript `exec` 裸命令仍按原样，属于 Task 11，不在本任务修复。
- RunScript Rhai 回调的 `Handle::block_on` runtime 行为未改；本次只验证权限继承，不处理该独立问题。
- 本仓库 `--features scripting` 的 lib test 存在上述范围外编译阻断；默认 feature 的完整测试和 clippy 不受影响。
