# Tasks

## 1. ToolExecutor 暴露带 hook 的原始执行入口

- [x] 1.1 在 `src/tools/executor.rs` 新增 `pub async fn execute_with_hooks_raw(&self, context, tool_call_id, tool_name, args) -> Result<ToolOutput, ToolError>`：把现有 `execute_with_hooks` 的 pre-hook（含 `when_state` 过滤、`continue_execution:false` 时 `record_denial("hook_blocked")` + 异步 `Notification`）→ `registry.execute_with_context` → post-hook 逻辑搬入；hook 阻断返回 `Err(ToolError { code: "hook_blocked", message })`。现有 `execute_with_hooks` 改为调用它并把 `Ok` 包装成 `{"success":true,"output_type","content","metadata"}`、`Err` 包装成 `{"success":false,"error":{...}}` 的 `ChatMessage`，**输出字节级不变**。验证：现有 `executor.rs` 单测（`test_execute_with_hooks_blocked_by_when_state_matching` 等）不改断言全部通过；新增单测断言 raw 入口在阻断时返回 `code == "hook_blocked"`；新增快照/黄金字符串单测断言 `execute_with_hooks` 输出与改动前逐字节一致。
- [x] 1.2 `execute_with_hooks_raw` 从 `ToolExecutor` 现有 `state_handle: Option<Arc<RwLock<String>>>` 读取工作流状态用于 `when_state` 过滤；`state_handle` 为 `None` 时 `state = None`（等价于现有无状态路径，daemon 侧即为这种情况，本 change 不改 daemon 的句柄接入）。验证：单测设置 `state_handle = Some("build")` 时 `when_state: "design"` 的 hook 不触发、`when_state: "build"` 的触发；`state_handle = None` 时带 `when_state` 的 hook 均不触发。

## 2. RootToolPort 接入 PreToolUse / PostToolUse

- [x] 2.1 `RootToolPort::execute` 步骤 4 由 `registry.execute_with_context` 改为 `ToolExecutor::execute_with_hooks_raw`。`ToolExecutor` **不新增字段**：经已有的 `state: Option<Weak<DaemonState>>` 升级后借用 `state.tool_executor`（与 `session_rules` 同源）；`state = None`（现有测试构造器）时回退到 `registry.execute_with_context`（即现状行为）。新增一个带 `hook_manager` 的测试构造路径，使 hook 分支可在不构造完整 `DaemonState` 的情况下单测。`Ok(output)` 沿用现有 `ToolResponse` 映射（content/metadata 无损），`Err(e)` 沿用 `Self::fail(code, message)` 路径。验证：`cargo check -p wgenty_code --all-targets` 通过；新增单测：配置 `PreToolUse` deny hook 时 `RootToolPort::execute(file_write)` 返回 `success:false` 且 `code == "hook_blocked"`、文件未写入；无 hook 配置时返回值与改动前逐字段一致。
- [x] 2.2 在 `RootToolPort::execute` 的 doc comment 中记录：policy → guardian → `task_management` 路由 → PreToolUse → registry → PostToolUse 的顺序，以及 `task_management` 分支不触发 hook 的有意差异（见 design D1）。验证：`cargo doc --no-deps -p wgenty_code` 无 warning。

## 3. daemon 路径 Stop / Notification hook

- [x] 3.1 新增 `src/daemon/run_hook_helpers.rs`（或放入 `run_loop.rs` 私有模块）：`fn stop_hook_context(session_id, cwd, stop_reason: &str, error_summary: Option<&str>) -> HookContext`（`tool_name = None`、`tool_input = None`、`variables` 含 `stop_reason`、可选 `error_summary` 及通用键 `session_id`/`event`）与 `async fn fire_stop(state, ctx)`（`tokio::time::timeout(FIRE_TIMEOUT_SECS, hook_manager.fire(Stop, ctx, None, None))`，超时/失败 `tracing::warn` 不返回错误，同步 await）。验证：单测断言 `variables["stop_reason"]` 与 `error_summary` 正确写入、`tool_input` 为 `None`、`error_summary` 超过 500 字符时被截断。
- [x] 3.2 `run_session_turn` 接入 `fire_stop`，位置：`tokio::select!` 结果确定后 → final save → `fire_stop` → steer restore → TurnContext。`stop_reason` 唯一来源是 `select!` 结果：`Ok(())` → `"stop"`；`Err(RuntimeError::MaxRoundsExceeded)` → `"aborted"`；其他 `Err(e)` → `"error"` + `error_summary = truncate(e.to_string(), 500)`；`cancelled` 分支 → `"cancelled"`。`turn_error` 事件先于 `fire_stop` 发布。**前置失败路径**（session 消失/history 转换/settings 加载/root context 失败 → `publish_turn_error` + `return false`，尚未进入 loop）**不触发** `Stop`。每条进入 loop 的路径**恰好一次**。验证：新增集成测试（用 `tests/` 中已有的 daemon 测试 harness）：正常 turn 后 `Stop` 计数 1 且 `stop_reason=="stop"`；`post_cancel` 后计数 1 且 `=="cancelled"`；注入 provider 错误后计数 1 且 `=="error"`、`turn_error` 事件序号小于 hook 触发；`MaxRoundsExceeded` 后 `=="aborted"`；前置失败路径计数 0。
- [x] 3.3 `RootToolPort::resolve_ask` 决定走 bridge 等人前 `tokio::spawn(fire(Notification, subtype="permission_prompt"))`，`tool_name = Some(req.name)`、`variables["permission"]` 为权限描述、`session_id` 为真实 session；`InteractionPort::ask_user_question` 在 `publish_event(AskUser)` 后、`bridge.request` 前 `tokio::spawn(fire(Notification, subtype="idle_prompt"))`，`tool_input = Some(question)`。两处 `hook_manager` 经 `state` Weak 升级获取，`state = None` 时跳过；均为异步 fire、不阻塞 waiter。验证：单测——配置 `Notification` hook 后，触发 `resolve_ask` 的 bridge 等待时 recording hook manager 在 waiter resolve 之前已收到 `subtype=="permission_prompt"` 且 `tool_name` 正确；`ask_user_question` 时收到 `idle_prompt` 且 `tool_input` 为问题文本。
- [x] 3.4 修正 `run_loop.rs:2965` 一带的注释：说明 PreToolUse/PostToolUse 由 `RootToolPort::execute` 经 `ToolExecutor::execute_with_hooks_raw` 触发，`Stop` 由 `run_session_turn::fire_stop` 触发，`Notification(permission_prompt/idle_prompt)` 由 `resolve_ask`/`ask_user_question` 触发。验证：`grep -n "already handles" src/daemon/run_loop.rs` 无结果。

## 4. 变量展开与 TUI 默认

- [x] 4.1 `src/runtime/hooks/matching.rs`（或 `expand_hook_variables` 所在文件）扩展签名：`expand_hook_variables(cmd, tool, input, variables: &HashMap<String,String>)`——先展开 `%tool%`/`%input%`（不变），再对 `variables` 每个键展开 `%<key>%`（值经 `shell_escape`）；现有调用点传 `&ctx.variables`。`HookManager` 的 `pre_tool_context`/`post_tool_context`/`notification_context` 及新增 Stop 上下文构造时填充通用键（`event`、`session_id`、`tool_name`，Stop 额外 `stop_reason`/`error_summary`），**不得**写入 `tool`/`input` 键（doc comment 说明命名空间共用）。验证：单测——`"echo %stop_reason% %session_id%"` 展开含真实值且 shell-escaped；`%tool%`/`%input%` 行为不变；构造函数产出的 `variables` 不含 `tool`/`input` 键。
- [x] 4.2 `src/tui/app/mod.rs:500` `server_side_loop` 默认值改为 `!settings.agent.client_side_loop`（新键 `agent.client_side_loop: bool`，默认 `false`，与 `agent.plan_mode` 同级）；`/server-side` 切换（`input.rs:325`）与 `event.rs` 现有按会话状态设置 `server_side_loop` 的分支不动（`event.rs:2338–2435` 的 `false` 均在测试函数内，无需改）。在 `settings.json.example` 与 `docs/API.md`（配置节）补该键说明。验证：新增配置单测——键缺省时 `App::new` 后 `server_side_loop == true`；键为 `true` 时为 `false`。
<!-- 4.3 已显式移出 build 阶段：真实 TUI 交互的手动验收无法在 subagent/headless 环境执行，经用户确认（2026-12-27）转为 verify 阶段的正式手动验收项，见下方第 6 节。 -->
- [x] 4.4 `CHANGELOG.md` 新增 `feat(tui): default to server-side loop with client-side fallback` 条目，说明默认值变化、回退开关 `agent.client_side_loop` 与 `/server-side`。

## 5. 集成验证

- [x] 5.1 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code executor` / `run_loop` / `daemon` / `app::` 全绿；`cargo test --all` 全绿。验证：命令输出零 error。
- [x] 5.2 `openspec validate daemon-turn-host-alignment --strict` 通过；对照 delta spec（含 Spec Patch 新增的 Stop 前置失败/aborted 场景、REQ-HEA-003 `%<key>%` 场景）的每个 Scenario 在 1–4 组的单测/集成测试中有对应覆盖（在 PR 描述中列出映射）。验证：validate 输出通过；PR 描述含映射表。

## 6. verify 阶段手动验收（自 build 阶段移入）

> 以下项需真实 TUI 交互，subagent/headless 环境无法执行。经用户确认（2026-12-27），
> 这些手动验收项从 build 阶段（原 4.3）移出，作为 verify 阶段的正式验收内容，
> 不属 build 任务（故不以 build checkbox 形式列出）。verify 阶段逐项记录观察结果；
> 任何一项不通过则新增修复任务。

默认 server-side 模式下需逐项验证的 TUI 独有能力（详见 `docs/design/2026-12-27-daemon-turn-host-alignment-verification.md` 的 4.3 节清单）：

1. `/undo` 列出并回滚本 turn 文件改动
2. plan mode 阻止写工具并展示计划
3. `task` 子代理运行时 subagent 面板显示进度与路由徽章
4. 权限弹窗与 `ask_user_question` 弹窗正常弹出并可答
5. `/clear` 后新 turn 仍走 server-side
6. `/server-side` 切 OFF 后客户端 loop 正常
7. 全程观察 Stop hook 不再双触发（final review Fix 1 的修复点）
