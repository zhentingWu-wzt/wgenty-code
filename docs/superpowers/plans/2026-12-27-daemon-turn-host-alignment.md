---
change: daemon-turn-host-alignment
design-doc: docs/superpowers/specs/2026-12-27-daemon-turn-host-alignment-design.md
base-ref: aa7d49f164c4d4e9db18103d7fc5e456e5e1c1c9
archived-with: 2026-12-27-daemon-turn-host-alignment
---

# Daemon Turn Host Alignment 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: 使用 superpowers:subagent-driven-development（推荐）或 superpowers:executing-plans 逐任务实施。步骤用 `- [ ]` 复选框跟踪。

**Goal:** 让 daemon 成为合格的 turn 宿主——server-side 路径补齐 `PreToolUse`/`PostToolUse`/`Stop`/`Notification` 四类 hook，TUI 默认走 server-side loop 并保留客户端 loop 回退。

**Architecture:** 把 `ToolExecutor` 现有的带 hook 执行逻辑抽出一个返回原始 `ToolOutput` 的入口 `execute_with_hooks_raw`，旧 `execute_with_hooks` 变薄包装（字节级不变）；daemon 的 `RootToolPort::execute` 经已有 `Weak<DaemonState>` 借用该入口；`run_session_turn` 三条出口接入 `fire_stop`；`resolve_ask`/`ask_user_question` 异步触发 `Notification`；`expand_hook_variables` 扩展支持 `%<variables-key>%`。

**Tech Stack:** Rust（crate `wgenty_code`）、tokio、axum、serde_json；测试用 `cargo test`。

## Global Constraints

- 依赖方向：`tools/` 不依赖 `agent/`；`daemon` 可依赖 `tools`（AGENTS.md）。
- hook 超时统一 `FIRE_TIMEOUT_SECS`（`src/runtime/hooks/mod.rs:18` = 10s）。
- Comet guard（guardian）必须在 `PreToolUse` 之前（REQ-HEA-005）。
- 旧 `/tools/execute` 路径（`handlers/tools.rs`）的 `execute_with_hooks` 行为**字节级不变**。
- 不加新 crate 依赖；不改 `HookEvent`/`HookAction` 枚举。
- 命名空间：`HookContext.variables` 构造函数**不得**写入键 `tool` 或 `input`。

## 已核实的关键代码事实（实施前必读）

- `ToolExecutor { registry, policy, session_rules, hook_manager, guardian, state_handle: Option<Arc<RwLock<String>>> }`（`src/tools/executor.rs:11`）。已有 `set_state_handle(&mut self, Option<Arc<RwLock<String>>>)`（`:158`）、`session_rules_handle()`（`:405`）、`with_hooks()`（`:416`）。
- `execute_with_hooks`（`executor.rs:284`）：读 state → `pre_tool_context` → `fire(PreToolUse)` → 阻断时 `record_denial("hook_blocked")` + spawn Notification + 返回 `ChatMessage::tool(id, {"success":false,"error":{...}})` → `registry.execute_with_context` → 包装 `{"success":true,"output_type","content","metadata"}` → `post_tool_context` → `fire(PostToolUse)` → 返回 `ChatMessage::tool(id, content)`。
- `ToolOutput { output_type, content, metadata }`（`src/tools/mod.rs:89`），`model_metadata() -> serde_json::Value`（`:110`）。`ToolError`（`src/tools/mod.rs:168`，字段 `message`、`code: Option<String>`）。
- `RootToolPort::execute`（`src/daemon/run_loop.rs:826`）：① policy（`validate_tool_call_shared`，`:835`）② `resolve_ask`（`:746`，`:847`）③ `guardian_block`（`:805`）③b `task_management` 路由（`:865`）④ registry 执行（`:895`，**这是唯一改动点**）。`Ok(output)` → `ToolResponse{content:output.content, success:true, metadata:serde_json::to_value(output.metadata)}`；`Err(e)` → `ToolResponse{content:format!("Error: {}",e.message), success:false, metadata:None}`。
- `RootToolPort` 持 `state: Option<Weak<DaemonState>>`（`new` 在 `:612`），`DaemonState.tool_executor: ToolExecutor`（`src/daemon/state.rs:770`）。
- `run_session_turn`（`run_loop.rs:2796`）：前置失败 4 处 `publish_turn_error + return false`（`:2827/2834/2851/2880/2903`），尚未进入 loop。进入 loop 后：`tokio::select!`（`:3119`）→ `cancelled` 分支 `publish_turn_error("run cancelled")`（`:3122`）；`loop_future` 分支 `Err(e) → publish_turn_error(format!("run failed: {e}"))`（`:3126`）。`run_agent_loop` 返回 `Result<String, RuntimeError>`（`src/agent/runtime/loop_.rs:258`），`RuntimeError::MaxRoundsExceeded{max_rounds}`（`src/agent/runtime/error.rs:18`）。final save（`:3140`）→ steer restore（`:3159`）→ TurnContext（`:3182`）。
- `HookManager::fire(&self, event:&HookEvent, ctx:&HookContext, state:Option<&str>, notification_subtype:Option<&str>) -> Vec<HookOutcome>`（`src/runtime/hooks/mod.rs:103`）。context 构造函数：`pre_tool_context`（`:317`）、`post_tool_context`（`:339`）、`notification_context`（`:399`）。
- `HookContext`（`src/runtime/hooks/types.rs:142`）：`event, tool_name, tool_input, tool_result, session_id, working_directory:String, timestamp, comet_phase, workflow_state, variables:HashMap<String,String>`。
- `expand_hook_variables(command, tool_name:Option<&str>, tool_input:Option<&str>) -> String`（`src/runtime/hooks/matching.rs:42`）；`shell_escape`（`:58`）。
- `InteractionPort::ask_user_question`（`run_loop.rs:928`）：`publish_event(AskUser)` 后 `interaction_bridge.request(payload)`。
- `resolve_ask` 在 `bridge.request_indefinite(approval)`（`:783`）前等待——`Notification(permission_prompt)` 插在 `publish_event(PermissionRequired)`（`:773`）之后、`.await` 之前。
- TUI：`server_side_loop: false`（`src/tui/app/mod.rs:500`），同函数读 `settings.agent.plan_mode`（`:319/:494`）。`AgentConfig{ plan_mode:bool, ... }`（`src/config/agent.rs:283`）——新键加在这里。
- `event.rs:2338–2435` 的 `server_side_loop=false` 均在测试内，不改。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

## 任务依赖

- Task 1 无依赖（基础）。
- Task 2 依赖 Task 1（用 `execute_with_hooks_raw`）。
- Task 3 依赖 Task 4（`stop_reason` 等变量展开依赖 Task 4 的 context 通用键）；可与 Task 1/2 并行。
- Task 4 无依赖。
- Task 5 无依赖（TUI 独立）。
- Task 6 依赖全部。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

### Task 1: `ToolExecutor::execute_with_hooks_raw`

**Files:**
- Modify: `src/tools/executor.rs`（`:284` 重构）
- Test: `src/tools/executor.rs`（`#[cfg(test)] mod tests`）

**Interfaces:**
- Produces: `pub async fn execute_with_hooks_raw(&self, context:&ToolContext<'_>, tool_call_id:&str, tool_name:&str, args:serde_json::Value) -> Result<ToolOutput, crate::tools::ToolError>`
- Produces: 重构后 `pub async fn execute_with_hooks(...) -> ChatMessage`（薄包装，输出字节级不变）

- [x] **Step 1: 写失败测试——raw 入口在 hook 阻断时返回 `hook_blocked`**

在 `mod tests` 新增：

```rust
#[tokio::test]
async fn raw_entry_returns_hook_blocked_error() {
    use crate::runtime::hooks::{HookAction, HookDefinition};
    let mut hm = HookManager::new();
    hm.register(HookDefinition {
        matcher: "file_write".into(),
        event: HookEvent::PreToolUse,
        action: HookAction::Command { command: "deny".into(), ..Default::default() },
        when_state: None,
        // 通过 existing test helper 构造一个 continue_execution=false 的 outcome
        ..Default::default()
    });
    let exec = make_executor(Arc::new(hm));
    let ctx = /* existing test ToolContext builder */;
    let err = exec
        .execute_with_hooks_raw(&ctx, "call1", "file_write", serde_json::json!({}))
        .await
        .expect_err("hook should block");
    assert_eq!(err.code.as_deref(), Some("hook_blocked"));
}
```

> 注：`HookManager`/`HookDefinition` 的真实构造以 `executor.rs` 现有测试（如 `test_execute_with_hooks_blocked_by_when_state_matching`）为准；若现有测试用 recording hook，本测试复用同一 helper。实施时先读现有测试，照搬其构造方式。

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty_code raw_entry_returns_hook_blocked_error`
Expected: 编译失败 `no method named execute_with_hooks_raw`

- [x] **Step 3: 实现——把 `execute_with_hooks` 的 pre→exec→post 逻辑搬入 `execute_with_hooks_raw`**

要点：
- `execute_with_hooks_raw` 返回 `Result<ToolOutput, ToolError>`。
- pre-hook 阻断分支：`record_denial("hook_blocked")` + spawn Notification（逻辑不变），返回 `Err(ToolError{ message: format!("Tool '{}' blocked by hook: {}", tool_name, reason), code: Some("hook_blocked".into()) })`。
- 正常分支：`registry.execute_with_context(...).await`（返回 `Result<ToolOutput,ToolError>`），然后 `post_tool_context` 的 `tool_result` 参数需要 content 字符串——用与旧 `execute_with_hooks` 相同的包装 JSON 字符串构造（保证 PostToolUse 看到的 content 与旧路径一致），fire 后返回原始 `result`。
- `execute_with_hooks` 改为：调用 raw，把 `Ok(r)` 包装成 `{"success":true,"output_type":r.output_type,"content":r.content,"metadata":r.model_metadata()}`，`Err(e)` 包装成 `{"success":false,"error":{"message":e.message,"code":e.code}}`，返回 `ChatMessage::tool`。**注意**：PostToolUse 已在 raw 内 fire，包装层不得再 fire。

- [x] **Step 4: 运行测试确认通过 + 旧测试全绿**

Run: `cargo test -p wgenty_code executor`
Expected: 全部 PASS（含既有 `test_execute_with_hooks_blocked_by_when_state_matching` 等，断言不改）

- [x] **Step 5: 新增字节级一致性测试（execute_with_hooks 包装输出与 raw 组合一致）**

```rust
#[tokio::test]
async fn execute_with_hooks_wrapping_is_lossless() {
    // 用一个返回固定 ToolOutput 的 stub registry，比较
    // execute_with_hooks(...) 的 ChatMessage content 与手工构造的
    // serde_json::json!({"success":true,"output_type":..,"content":..,"metadata":..}).to_string()
    // 完全相等。
}
```

Run: `cargo test -p wgenty_code execute_with_hooks_wrapping_is_lossless`

- [x] **Step 6: Commit**

```bash
git add src/tools/executor.rs
git commit -m "refactor(tools): expose execute_with_hooks_raw returning raw ToolOutput"
```

完成后勾选 `tasks.md` 1.1、1.2（`state_handle` 的 when_state 读取逻辑随 raw 搬迁，既有 `test_state_handle_setter`/when_state 测试已覆盖；若需补 `state_handle=None` 时不匹配 when_state 的显式断言，在此补一个单测）。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

### Task 2: `RootToolPort::execute` 接入 PreToolUse/PostToolUse

**Files:**
- Modify: `src/daemon/run_loop.rs`（`:895` 步骤4、`:805-822` doc comment、`:612` `new`）
- Test: `src/daemon/run_loop.rs` `#[cfg(test)]`

**Interfaces:**
- Consumes: `ToolExecutor::execute_with_hooks_raw`（Task 1）
- Produces: `RootToolPort` 步骤4 改调 raw；不新增字段；新增测试构造路径带 hook_manager

- [x] **Step 1: 写失败测试——配置 deny hook 时 `RootToolPort::execute(file_write)` 返回 `success:false` 且 code `hook_blocked`、文件未写入**

需要 `RootToolPort` 能拿到 `ToolExecutor`。设计决策：**经 `state: Option<Weak<DaemonState>>` 升级借用 `state.tool_executor`**。测试构造时若 `state=None`，则回退 registry（现状）。为让测试覆盖 hook 分支，新增一个测试构造器，例如：

```rust
#[cfg(test)]
impl RootToolPort {
    fn with_executor_for_test(mut self, exec: Arc<ToolExecutor>) -> Self {
        self.test_executor = Some(exec); // #[cfg(test)] 字段，仅测试用
        self
    }
}
```

> 决策点：生产路径用 `Weak<DaemonState>` 借用；测试无法构造完整 `DaemonState`，故加一个 `#[cfg(test)]` 的 `test_executor: Option<Arc<ToolExecutor>>` 字段 + 构造器，execute 时优先用它。生产行为不受 test 字段影响。

- [x] **Step 2: 运行测试确认失败（当前 execute 走 registry，不触发 hook）**

Run: `cargo test -p wgenty_code root_tool_port_pre_tool_use_blocks`
Expected: FAIL（文件被写入 / success=true）

- [x] **Step 3: 实现——步骤4 改调 raw，Ok/Err 沿用现有映射**

```rust
// 4. Registry execution (now with Pre/PostToolUse hooks) with the session's
//    effective root as workdir.
let inv_id = ...;
let tool_context = ToolContext { ... }; // 不变
let exec_result = if let Some(exec) = self.executor_for_execution() {
    exec.execute_with_hooks_raw(&tool_context, &inv_id, &req.name, req.arguments).await
} else {
    self.registry.execute_with_context(&tool_context, &req.name, req.arguments).await
};
match exec_result {
    Ok(output) => ToolResponse {
        content: output.content,
        success: true,
        metadata: Some(serde_json::to_value(output.metadata).unwrap_or_default()),
    },
    Err(e) => Self::fail(e.code.as_deref().unwrap_or("tool_error"), format!("Error: {}", e.message)),
}
```

`executor_for_execution()` 优先级：`#[cfg(test)] test_executor` > `state.upgrade().map(|s| &s.tool_executor)` > `None`（回退 registry）。注意借用生命周期：`state.upgrade()` 得到 `Arc<DaemonState>`，需在 match 期间持有——把 upgrade 结果绑定到局部变量再借用。

> **行为变化说明**：`Err` 分支现在走 `Self::fail(code, "Error: {message}")`，`Self::fail`（`:694`）产生 `ToolResponse{content, success:false, metadata:None}`。与旧 `format!("Error: {}",e.message)` 的 content 一致（`Self::fail` 直接把 message 作为 content——实施时核对 `Self::fail` 是否已带 `Error:` 前缀，避免双前缀；若 `Self::fail` 不加前缀，则 content 传 `format!("Error: {}", e.message)`）。

- [x] **Step 4: 运行测试确认通过 + 无 hook 配置时行为不变**

Run: `cargo test -p wgenty_code root_tool_port`
Expected: PASS；无 hook 时 `ToolResponse` 与改动前逐字段一致

- [x] **Step 5: doc comment——在 `execute` 上方记录执行顺序与 `task_management` 不触发 hook 的差异**

- [x] **Step 6: Commit**

```bash
git add src/daemon/run_loop.rs
git commit -m "feat(daemon): route RootToolPort execution through Pre/PostToolUse hooks"
```

完成后勾选 `tasks.md` 2.1、2.2。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

### Task 4: 变量展开 `%<variables-key>%`（提前，供 Task 3 依赖）

**Files:**
- Modify: `src/runtime/hooks/matching.rs`（`:42` `expand_hook_variables` 签名扩展）
- Modify: `src/runtime/hooks/mod.rs`（context 构造函数填充通用键）
- Test: `src/runtime/hooks/matching.rs` tests

**Interfaces:**
- Produces: `pub fn expand_hook_variables(command:&str, tool_name:Option<&str>, tool_input:Option<&str>, variables:&HashMap<String,String>) -> String`
- Produces: context 构造函数填充 `event`/`session_id`/`tool_name`（不写 `tool`/`input`）

- [x] **Step 1: 写失败测试**

```rust
#[test]
fn expands_variables_keys_with_shell_escape() {
    let mut vars = HashMap::new();
    vars.insert("stop_reason".into(), "error".into());
    vars.insert("session_id".into(), "sess-1".into());
    let out = expand_hook_variables("echo %stop_reason% %session_id%", None, None, &vars);
    assert_eq!(out, format!("echo {} {}", shell_escape("error"), shell_escape("sess-1")));
}

#[test]
fn tool_and_input_expansion_unchanged() {
    let vars = HashMap::new();
    let out = expand_hook_variables("run %tool% %input%", Some("file_write"), Some("a\"b"), &vars);
    assert!(out.contains(&shell_escape("file_write")));
    assert!(out.contains(&shell_escape("a\"b")));
}
```

- [x] **Step 2: 运行确认编译失败（签名多了一个参数）**

Run: `cargo test -p wgenty_code expands_variables_keys_with_shell_escape`

- [x] **Step 3: 实现——扩展 `expand_hook_variables`，更新所有调用点**

先展开 `%tool%`/`%input%`，再遍历 `variables` 做 `result.replace(&format!("%{}%", k), &shell_escape(v))`。`grep -rn "expand_hook_variables" src/` 找到调用点，统一传 `&ctx.variables`。

- [x] **Step 4: context 构造函数填充通用键**

`pre_tool_context`/`post_tool_context`/`notification_context` 中：

```rust
let mut variables = HashMap::new();
variables.insert("event".into(), "PreToolUse".into()); // 各事件名
if let Some(s) = session_id { variables.insert("session_id".into(), s.into()); }
variables.insert("tool_name".into(), tool_name.into()); // 仅 pre/post
// 不写 tool / input 键
```

- [x] **Step 5: 运行测试**

Run: `cargo test -p wgenty_code hooks`
Expected: PASS；新增测试断言 context 的 `variables` 不含 `tool`/`input` 键

- [x] **Step 6: Commit**

```bash
git add src/runtime/hooks/matching.rs src/runtime/hooks/mod.rs
git commit -m "feat(hooks): expand %<variables-key>% and populate common context keys"
```

完成后勾选 `tasks.md` 4.1。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

### Task 3: daemon 路径 Stop / Notification hook

**Files:**
- Create: `src/daemon/run_hook_helpers.rs`（`stop_hook_context`、`fire_stop`）
- Modify: `src/daemon/run_loop.rs`（`run_session_turn` 出口、`resolve_ask`、`ask_user_question`、`:2964` 注释）
- Modify: `src/daemon/mod.rs`（挂 `mod run_hook_helpers;`）
- Test: 上述文件 tests

**Interfaces:**
- Consumes: Task 4 的 context 通用键
- Produces: `fn stop_hook_context(session_id:&str, cwd:&str, stop_reason:&str, error_summary:Option<&str>) -> HookContext`；`async fn fire_stop(hook_manager:&Arc<HookManager>, ctx:HookContext)`（同步 await + timeout）

- [x] **Step 1: 写失败测试——`stop_hook_context` 正确填充 variables、error_summary 截断**

```rust
#[test]
fn stop_context_carries_reason_and_truncated_error() {
    let long = "x".repeat(600);
    let ctx = stop_hook_context("sess-1", "/root", "error", Some(&long));
    assert_eq!(ctx.event, "Stop");
    assert!(ctx.tool_name.is_none());
    assert!(ctx.tool_input.is_none());
    assert_eq!(ctx.variables.get("stop_reason").unwrap(), "error");
    assert!(ctx.variables.get("error_summary").unwrap().len() <= 500);
    assert_eq!(ctx.variables.get("session_id").unwrap(), "sess-1");
}
```

- [x] **Step 2: 运行确认失败**

Run: `cargo test -p wgenty_code stop_context_carries_reason_and_truncated_error`

- [x] **Step 3: 实现 `stop_hook_context` + `fire_stop`**

`stop_hook_context` 构造 `HookContext{ event:"Stop", tool_name:None, tool_input:None, tool_result:None, session_id:Some(..), working_directory:cwd, timestamp, variables:{stop_reason, error_summary?, session_id, event:"Stop"}, .. }`。`fire_stop`：

```rust
pub async fn fire_stop(hook_manager: &Arc<HookManager>, ctx: HookContext) {
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(crate::runtime::hooks::FIRE_TIMEOUT_SECS),
        hook_manager.fire(&crate::runtime::hooks::HookEvent::Stop, &ctx, None, None),
    ).await;
    if res.is_err() { tracing::warn!("Stop hook timed out"); }
}
```

- [x] **Step 4: `run_session_turn` 接入——`select!` 后、final save 后、steer restore 前插入 fire_stop**

位置：在 `:3149`（`final_save_succeeded` 判定后）与 `:3159`（steer restore）之间。`stop_reason` 由 `select!` 结果决定——需要把 `select!` 各分支的结果记录到一个局部变量：

```rust
let mut stop_reason = "stop";
let mut error_summary: Option<String> = None;
tokio::select! {
    biased;
    _ = &mut cancelled => {
        sink.publish_turn_error("run cancelled");
        stop_reason = "cancelled";
    }
    result = &mut loop_future => {
        match result {
            Err(e) => {
                sink.publish_turn_error(format!("run failed: {e}"));
                match &e {
                    RuntimeError::MaxRoundsExceeded { .. } => { stop_reason = "aborted"; }
                    _ => { stop_reason = "error"; error_summary = Some(truncate(&e.to_string(), 500)); }
                }
            }
            Ok(_) => {}
        }
    }
}
// final save ...
let stop_ctx = stop_hook_context(&session_id, &cwd_str, stop_reason, error_summary.as_deref());
fire_stop(&state.hook_manager, stop_ctx).await;
// steer restore ...
```

> 前置失败路径（`return false` 处）不插入 fire_stop——它们 `return` 早于 loop。
> 确认 `state.hook_manager` 可访问（`DaemonState` 是否暴露 `hook_manager`；若经 `state.tool_executor` 持有，则新增 `DaemonState::hook_manager()` 访问器或直接用 `state.tool_executor` 的 hook——实施时核实，必要时给 `ToolExecutor` 加 `pub fn hook_manager(&self) -> &Arc<HookManager>`）。

- [x] **Step 5: `resolve_ask` 与 `ask_user_question` 插入异步 Notification**

`resolve_ask` 在 `publish_event(PermissionRequired)` 之后、`bridge.request_indefinite(...).await` 之前：

```rust
let mut nctx = HookManager::notification_context(None, Some(&self.session_id));
nctx.tool_name = Some(perm.tool_name.clone());
nctx.variables.insert("permission".into(), perm.reason.clone());
nctx.variables.insert("subtype".into(), "permission_prompt".into());
let hm = /* state upgrade 拿 hook_manager */;
tokio::spawn(async move { hm.fire(&HookEvent::Notification, &nctx, None, Some("permission_prompt")).await; });
```

`ask_user_question` 在 `publish_event(AskUser)` 后、`interaction_bridge.request(payload).await` 前，类似插入 `subtype="idle_prompt"`、`tool_input=Some(question)`。`state=None` 时跳过（测试构造）。

- [x] **Step 6: 修正 `:2964-2968` 注释**

改为说明：PreToolUse/PostToolUse 由 `RootToolPort::execute` 经 `execute_with_hooks_raw` 触发；`Stop` 由 `run_session_turn::fire_stop` 触发；`Notification(permission_prompt/idle_prompt)` 由 `resolve_ask`/`ask_user_question` 触发。`grep -n "already handles" src/daemon/run_loop.rs` 应无结果。

- [x] **Step 7: 运行测试（含集成测试）**

Run: `cargo test -p wgenty_code run_loop`、`cargo test -p wgenty_code run_hook_helpers`
Expected: PASS。集成测试（正常 turn Stop 计数1 reason=stop；cancel reason=cancelled；provider error reason=error 且 turn_error 先于 Stop；MaxRoundsExceeded reason=aborted；前置失败计数0）复用 `run_loop.rs` 现有 daemon 测试 harness。

- [x] **Step 8: Commit**

```bash
git add src/daemon/run_hook_helpers.rs src/daemon/run_loop.rs src/daemon/mod.rs
git commit -m "feat(daemon): fire Stop and Notification hooks on server-side turn paths"
```

完成后勾选 `tasks.md` 3.1、3.2、3.3、3.4。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

### Task 5: TUI 默认 server-side + 回退键

**Files:**
- Modify: `src/config/agent.rs`（`AgentConfig` 加 `client_side_loop: bool`，`#[serde(default)]`）
- Modify: `src/tui/app/mod.rs`（`:500`）
- Modify: `settings.json.example`、`docs/API.md`、`CHANGELOG.md`
- Test: `src/tui/app/mod.rs` tests / `src/config/agent.rs` tests

**Interfaces:**
- Produces: `AgentConfig.client_side_loop: bool`（默认 `false`）；`App::new` 用 `!settings.agent.client_side_loop`

- [x] **Step 1: 写失败测试——键缺省时 `server_side_loop==true`，为 `true` 时为 `false`**

```rust
#[test]
fn server_side_loop_defaults_true_unless_client_side_loop_set() {
    let mut settings = Settings::default();
    assert!(App::server_side_loop_from_settings(&settings)); // client_side_loop 缺省 false → !false = true
    settings.agent.client_side_loop = true;
    assert!(!App::server_side_loop_from_settings(&settings));
}
```

> 用一个 `pub(crate) fn server_side_loop_from_settings(settings:&Settings) -> bool { !settings.agent.client_side_loop }` 便于单测，不必构造完整 `App`。

- [x] **Step 2: 运行确认失败（`AgentConfig` 无该字段）**

Run: `cargo test -p wgenty_code server_side_loop_defaults_true_unless_client_side_loop_set`

- [x] **Step 3: 实现——`AgentConfig` 加字段、`mod.rs:500` 改默认值**

`AgentConfig` 中 `plan_mode` 旁加：

```rust
/// When true, the TUI defaults to the client-side loop (legacy). Default
/// false = server-side loop. The `/server-side` command toggles per session.
#[serde(default)]
pub client_side_loop: bool,
```

`mod.rs:500`：`server_side_loop: !settings.agent.client_side_loop,`。`event.rs` 测试分支不动。

- [x] **Step 4: 运行测试**

Run: `cargo test -p wgenty_code server_side_loop`
Expected: PASS

- [x] **Step 5: 文档——`settings.json.example` 加 `"client_side_loop": false`（带注释），`docs/API.md` 配置节说明，`CHANGELOG.md` 加 `feat(tui): default to server-side loop with client-side fallback`**

- [x] **Step 6: 手动验证（记录在 `docs/design/` 新文档或本 change 验证记录）**

逐项：默认 server-side 下 `/undo`、plan mode 阻止写工具、subagent 面板进度、权限弹窗、`ask_user_question` 弹窗、`/clear` 后仍 server-side、`/server-side` 切 OFF 后客户端 loop 正常。每项记录观察结果；不通过则新增修复任务、本项不勾选。

- [x] **Step 7: Commit**

```bash
git add src/config/agent.rs src/tui/app/mod.rs settings.json.example docs/API.md CHANGELOG.md
git commit -m "feat(tui): default to server-side loop with client-side fallback"
```

完成后勾选 `tasks.md` 4.2、4.3、4.4。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

### Task 6: 集成验证

- [x] **Step 1: 格式化 + lint**

Run: `cargo fmt && cargo clippy --all-targets -- -D warnings`
Expected: 零 warning

- [x] **Step 2: 全量测试**

Run: `cargo test --all`
Expected: 全绿

- [x] **Step 3: spec 校验**

Run: `openspec validate daemon-turn-host-alignment --strict`
Expected: valid

- [x] **Step 4: Scenario → 测试映射表（写入 PR 描述）**

| Delta Scenario | 覆盖测试 |
|---|---|
| Stop on normal completion | `run_loop` 集成：正常 turn Stop 计数1 reason=stop |
| Stop on cancel | 集成：cancel reason=cancelled |
| Stop on error | 集成：provider error reason=error + turn_error 先于 Stop |
| Stop aborted on MaxRoundsExceeded | 集成：reason=aborted |
| Stop 不在前置失败触发 | 集成：前置失败计数0 |
| turn_error 先于 Stop | 集成：事件序号比较 |
| PreToolUse blocks server-side tool | `root_tool_port_pre_tool_use_blocks` |
| PostToolUse fires after server-side tool | executor/root_tool_port 测试 |
| Hooks 不在旧端点双触发 | `execute_with_hooks_wrapping_is_lossless` + 旧 tools 测试 |
| REQ-HEA-003 `%<key>%` 展开 | `expands_variables_keys_with_shell_escape` |
| REQ-HEA-003 不遮蔽 tool/input | `tool_and_input_expansion_unchanged` + context 无 tool/input 键断言 |
| TUI 默认 server-side | `server_side_loop_defaults_true_unless_client_side_loop_set` |
| 回退键 client_side_loop=true | 同上第二断言 |

- [x] **Step 5: Commit（如需）**

```bash
git add -A
git commit -m "chore(daemon-turn-host-alignment): integration verification and scenario mapping"
```

完成后勾选 `tasks.md` 5.1、5.2。

archived-with: 2026-12-27-daemon-turn-host-alignment
---

## ⚠ 设计偏差（实施时注意）

1. **`Self::fail` 的 content 前缀**：Task 2 步骤3 用 `Self::fail(code, format!("Error: {}", e.message))` 替换原 `ToolResponse{content:format!("Error: {}",e.message),..}`——需先确认 `Self::fail`（`:694`）是否已加 `Error:` 前缀，避免重复。若 `Self::fail` 不加前缀，直接传 `format!("Error: {}", e.message)`；若加，则只传 `e.message`。
2. **daemon `hook_manager` 访问路径**：`fire_stop` 需要 `Arc<HookManager>`。`DaemonState` 是否直接暴露 `hook_manager` 字段未核实——若只经 `tool_executor` 持有，需给 `ToolExecutor` 加 `pub fn hook_manager(&self) -> &Arc<HookManager>` 访问器。实施 Task 3 时先确认。
3. **`RootToolPort` 测试用 executor 注入**：生产经 `Weak<DaemonState>` 借用；测试无法构造完整 `DaemonState`，故加 `#[cfg(test)] test_executor` 字段（Task 2 步骤1）。这是测试专用，不影响生产行为。
4. **`run_agent_loop` 返回 `Result<String, RuntimeError>`**：`Ok` 携带 `String`（summary），`stop_reason` 判定只看 `Ok(_)`/`Err` 变体，与 summary 内容无关。
