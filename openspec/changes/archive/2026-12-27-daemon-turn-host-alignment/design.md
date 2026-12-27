# Design

## Context

见 proposal.md「Why」。与实现直接相关的现状：

- **两条工具执行路径**：`ToolExecutor::execute_with_hooks`（`src/tools/executor.rs:284`）已完整实现 `PreToolUse`（含 `continue_execution: false` 阻断、`record_denial("hook_blocked")`、触发 `Notification`）→ 执行 → `PostToolUse`，返回 `ChatMessage`。它目前只被旧的 `POST /tools/execute` 代理（`src/daemon/handlers/tools.rs:118/176`）使用。server-side 的 `RootToolPort::execute`（`src/daemon/run_loop.rs:825`）自己做 policy → guardian → `task_management` 路由 → `registry.execute_with_context`，返回 `ToolResponse { content, success, metadata }`。
- **hook 触发点**：daemon 内只有 `UserPromptSubmit` 一处 `hook_manager.fire`（`run_loop.rs:2983`）。`HookManager::fire(event, ctx, state, notification_subtype)` 的 `state` 用于 `when_state` 过滤；`ToolExecutor` 用 `state_handle: Option<Arc<RwLock<Option<String>>>>` 读工作流状态，`RootToolPort` 目前没有这个句柄。
- **turn 结束路径**：`run_session_turn`（`run_loop.rs:2796`）由 `post_run` → `spawn_claimed_session_turn` → `run_under_claim` 调用，内部跑 `run_agent_loop`；cancel 走 `post_cancel` → `RunRegistry::cancel`；error 走 `RuntimeError` 返回。
- **TUI 默认值**：`App::new` 中 `server_side_loop: false`（`src/tui/app/mod.rs:500`）。TUI 的 `record_turn_start`（`/undo` 记录）与 `plan_mode` 读取在 `server_side_loop` 分支判断**之前**执行（`turn.rs:187/198`），`start_server_side_run` 已传 `plan_mode`（`turn.rs:141`）。
- **约束**：`AGENTS.md` 要求 `tools/` 不依赖 `agent/`、`daemon` 可依赖 `tools`；hook 超时沿用 `FIRE_TIMEOUT_SECS`；主 spec `hook-event-alignment` REQ-HEA-005 要求 Comet guard 在 `PreToolUse` 之前。

## Goals / Non-Goals

**Goals:**
- server-side 路径的 hook 行为与客户端 loop **语义等价**（同一套 `HookManager`、同一份 `settings.json`、同样的 `when_state` 过滤）。
- `Stop` 在完成/cancel/error 三条路径各触发**恰好一次**。
- `Notification` 的 `permission_prompt` / `idle_prompt` 子类型在 server-side 路径可被用户 hook 消费（为后续 Needs you 与自动化通知提供触发点）。
- TUI 默认 server-side，`/server-side` 可切回客户端 loop，两边能力不回退。

**Non-Goals:**
- 不改 `HookEvent` / `HookAction` 枚举，不加 `Webhook` action（属于 `automation-event-triggers`）。
- 不改 hook 配置格式、`cc_adapter`、变量展开。
- 不改客户端 loop 的 hook 时序。
- 不做 hook 结果的持久化或 UI 展示。

## Decisions

### D1. 在 `RootToolPort::execute` 中复用 `ToolExecutor::execute_with_hooks`，而非在 `RootToolPort` 内手写 pre/post hook 调用

**选择**：`RootToolPort` 持有 `Arc<ToolExecutor>`（或 `ToolExecutor` 所需的 `hook_manager` + `registry` + `state_handle`），在现有步骤 4（registry 执行）处改为调用 `execute_with_hooks`，并把返回的 `ChatMessage` 适配回 `ToolResponse`（解析 content 中的结构化 `success:false` → `success: false`；否则 `success: true`）。

**理由**：`execute_with_hooks` 已经包含阻断时的 `record_denial("hook_blocked")`、结构化错误体与 `Notification` 触发，手写一份会制造第二个真源，且旧 `/tools/execute` 路径和 server-side 路径的行为会漂移。

**备选**：
- *在 `RootToolPort` 里直接调 `hook_manager.fire(PreToolUse/PostToolUse)`*：需要复制阻断逻辑与 `record_denial` 归因，两处维护。否决。
- *把 `execute_with_hooks` 拆成 pre/post 两个函数供 `RootToolPort` 在 `registry.execute_with_context` 前后调用*：可行但需要改 `ToolExecutor` 的公共接口；本 change 选择最小改动，若后续 `ToolResponse` 适配出现信息丢失再拆。

**注意**：policy 校验（步骤 1–2）、guardian（步骤 3）、`task_management` 路由（步骤 3b）保持在 hooks **之前**，与 REQ-HEA-005「Comet guard 先于 PreToolUse」一致；`task_management` 分支 return 早于 hooks，故不触发 PreToolUse/PostToolUse（与旧 `/tools/execute` 路径对 `task_management` 的处理保持一致——旧路径同样不特殊路由该工具，此处是**有意差异**：server-side 的 `task_management` 是项目级路由，不走 registry）。文档化此差异，不额外触发 hook。

**返回值适配（关键）**：`execute_with_hooks` 返回的 `ChatMessage::tool` 的 content 是**包装 JSON** `{"success","output_type","content","metadata"}` 或 `{"success":false,"error":{...}}`（旧 `/tools/execute` 路径把整个包装体交给前端）。而 `RootToolPort::execute` 现状返回 `ToolResponse { content: output.content（裸文本）, success, metadata }`，模型看到的 tool result 是裸文本。**不能**把包装 JSON 直接当 content 返回，否则 server-side 模式下所有 tool result 格式变化，影响模型行为与现有会话回放。适配层按以下规则解析：
- content 可解析为对象且含 `"error"` 且 `success == false` → `ToolResponse { content: error.message, success: false, metadata: None }`（与现状 `Err(e)` 分支的 `format!("Error: {}", e.message)` 对齐，由 build 时决定是否保留 `Error:` 前缀——现状是保留）。
- content 可解析为对象且 `success == true` → `ToolResponse { content: 内层 content 字符串, success: true, metadata: 内层 metadata }`。`metadata` 已由 `r.model_metadata()` 序列化进包装体，可无损取回。
- content 不是 JSON 对象（hook 阻断时 `execute_with_hooks` 直接返回的也是包装体，故不会出现；但防御性处理）→ 原样作为 content、`success: true`。
- 在 `ToolExecutor` 内新增 `pub async fn execute_with_hooks_raw(&self, ctx, id, name, args) -> Result<ToolOutput, ToolError>`（pre/post hook 包裹，返回 registry 的原始 `ToolOutput`），`execute_with_hooks` 改为调用它并包装成 `ChatMessage`。**优先采用此方式**：它从根上消除格式适配，旧路径行为不变，`RootToolPort` 拿到原始 `ToolOutput` 后沿用现有映射。hook 阻断时返回 `Err(ToolError { code: "hook_blocked", message })`，与 policy 拒绝走同一错误通道，`record_denial("hook_blocked")` 与 `Notification` 仍在 `ToolExecutor` 内完成。前述"解析包装体"方案作为 `ToolOutput` 不可用时的回退。

### D2. `stop_reason` 通过 `HookContext.variables` 传递

**选择**：`run_session_turn` 的三条路径构造 `HookContext` 时，`variables` 中放入 `stop_reason`（`stop` / `aborted` / `cancelled` / `error`）与 `error_summary`（仅 error），`tool_input` 为 `None`，`working_directory`/`session_id` 与 `UserPromptSubmit` 处一致。

**理由**：`HookContext.variables` 已是 hook 变量展开的通用通道（REQ-HEA-003），不新增字段即不破坏序列化兼容。

**触发位置**：
- 完成/aborted：`run_agent_loop` 返回 `Ok` 后、`RunClaimGuard` drop 之前。
- error：`run_agent_loop` 返回 `Err` 后、发布 `turn_error` 事件之后（hook 失败不吞掉 error 事件）。
- cancelled：`post_cancel` 置 cancel 标志后由 loop 自然退出走 `aborted`/`cancelled` 分支，而不是在 `post_cancel` 处直接 fire——避免与 loop 退出路径双触发。`RunRegistry` 的 claim guard 保证一个 run 只有一个退出点。

**备选**：*在 `LoopHooks::on_completed/on_failed` 里 fire*。否决：`LoopHooks` 是 runtime 层 trait，不应依赖 `runtime/hooks` 的 `HookManager`；且 cancel 不一定经过 `on_failed`。

### D3. `Notification` 的触发点放在 `RootToolPort::resolve_ask` 与 `InteractionPort::ask_user_question`

**选择**：
- `resolve_ask` 决定走 bridge 等人时，`fire(Notification, subtype=permission_prompt)`，上下文 `tool_name = Some(req.name)`，`variables` 含 `permission` 描述。
- `ask_user_question` 在 `publish_event(AskUser)` 之后、`interaction_bridge.request` 之前，`fire(Notification, subtype=idle_prompt)`，`tool_input = Some(question)`。

**理由**：这两处是 server-side 路径"需要人"的唯二入口（见 `server-interaction-tools` spec），在此处触发可覆盖自动化 run 的所有等待场景。hook fire 超时走 `FIRE_TIMEOUT_SECS` 并 `tracing::warn`，不阻塞 bridge。

**备选**：*在 `InteractionBridge::request` 内部 fire*。否决：`InteractionBridge` 是协议层，不应知道 hook 系统；且 `PermissionBridge` 在 `teams` 层，依赖方向不对。

### D4. TUI 默认值改为 `server_side_loop: true`，客户端 loop 代码路径完整保留

**选择**：仅改 `mod.rs:500` 默认值；`/server-side` 切换逻辑、`event.rs` 中按恢复会话/新建会话/`/clear` 设置 `server_side_loop` 的现有分支不动（它们已是 `true`）。补一个 settings 键 `agent.tui.client_side_loop_default: bool = false` 作为回退开关（读取处与现有 `server_side_loop` 初始化同位置）。

**理由**：默认值翻转是产品决策，回退开关是运维需要（server-side 出问题时不改代码可回退）。`event.rs:2338–2435` 中若干 `server_side_loop = false` 分支需要逐一核对：它们是客户端 loop 的固有能力（如 `/clear` 后重建本地 loop），不应被默认值翻转影响。

**备选**：*删掉客户端 loop*。否决：proposal 明确保留回退；且 `daemon-session-orchestration` 的向后兼容条目要求两种模式并存。

### D5. 修正 `run_loop.rs:2965` 注释

把"The daemon's HookManager already handles PreToolUse/PostToolUse for tool execution"改为准确描述：PreToolUse/PostToolUse 由 `RootToolPort::execute` 经 `ToolExecutor::execute_with_hooks` 触发（本 change 起），`Stop`/`Notification` 由 `run_session_turn` / `resolve_ask` / `ask_user_question` 触发。

## Risks / Trade-offs

- [server-side 工具执行新增 2 次 hook fire，慢 hook 拖慢每个工具调用] → 沿用 `FIRE_TIMEOUT_SECS` 超时；无 hook 配置时 `HookManager::fire` 应是 O(配置数) 的空操作，在 PR 中附 `cargo test` 的 hook-free 路径基准对比。
- [`execute_with_hooks` 返回 `ChatMessage`，适配回 `ToolResponse` 可能丢失 `metadata`] → 在适配层解析 content：若为结构化 `{"success":false,...}` 则映射 `success=false`；否则 `success=true` 且 `metadata` 从 `ChatMessage.tool_result.metadata` 透传（若 `ChatMessage` 无 metadata，则 `metadata: None`——与现状 `RootToolPort` 把 `output.metadata` 序列化相比是**退化**，需在 build 时确认 `ChatMessage` 是否承载 metadata；若不承载，改用 D1 备选方案的拆分方式保留 metadata）。
- [TUI 默认翻转后暴露 server-side 模式未对齐的边角能力] → tasks 中逐项验证 `/undo`、plan mode、subagent 面板、权限弹窗、`/clear`；任何一项不通过则该 task 不勾选，不以"默认翻转"换取回退。
- [`Stop` 在 cancel 路径双触发] → 以 `RunClaimGuard` 的唯一退出点为准，补单测断言 cancel 后 `Stop` 恰好一次。
- [hook 阻断后的 `record_denial` 归因 workdir 与 `RootToolPort` 原有 `record_denial` 重复计数] → `execute_with_hooks` 的归因使用 `context.workdir`（`Some(root)`），`RootToolPort` 原有 `record_denial` 只在 policy 拒绝时调用，两者事件类型不同（`hook_blocked` vs `policy_error`），不重复。

## Migration Plan

- 纯代码变更，无数据迁移。settings 新增键可选、默认关闭回退。
- 回滚：`agent.tui.client_side_loop_default=true` 可立即恢复旧行为；hook 对齐代码路径在无 hook 配置时无行为差异，可随版本回滚。

## Open Questions

- `Stop` hook 的 `stop_reason = "error"` 场景下，是否应在 hook 上下文里携带完整错误（可能含 provider 响应片段）还是仅摘要？本 design 取摘要；若后续 Needs you 需要完整错误，由 `needs-you-inbox` 自行从 session 事件读取，不影响本 change。
