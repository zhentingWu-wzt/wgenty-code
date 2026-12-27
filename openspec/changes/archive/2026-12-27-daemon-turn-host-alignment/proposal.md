# Proposal

## Why

Orca 式 bot 的前提是 daemon 能作为**合格的 turn 宿主**在无人值守时跑 turn。目前 TUI 默认走客户端 loop（`server_side_loop: false`），且 server-side 路径的 `RootToolPort::execute` 直接调用 `registry.execute_with_context`，**绕过了 `execute_with_hooks`**——主 spec `hook-lifecycle-complete` 要求的 `Stop` 在 daemon 路径不触发，`PreToolUse`/`PostToolUse` 在 server-side 路径也无任何触发点（`run_loop.rs:2965` 处"HookManager already handles PreToolUse/PostToolUse"的注释与事实不符）。这导致用户配置的安全 hook（如 `worktree-escape-guard.sh`）在 server-side 模式下形同虚设，后续的 Needs you 通知、自动化 run 结束通知也都缺少触发点。参考 `docs/design/2026-12-27-orca-bots-reference.md` Phase A.1–A.2。

## What Changes

- **TUI 默认 server-side**：`server_side_loop` 默认开启；保留客户端 loop 作回退（`/server-side` 切换、客户端 loop 代码路径不删除）。TUI 独有能力（`/undo`、plan mode、subagent 可见性、权限/提问 UI）在 server-side 下行为不变。
- **daemon 路径补 PreToolUse/PostToolUse**：`RootToolPort::execute` 在策略校验通过后、registry 执行前触发 `PreToolUse`（支持阻断与 `InjectContext`），执行后触发 `PostToolUse`；与旧 `/tools/execute` 路径共用 `HookManager` 语义。
- **daemon 路径补 Stop**：`run_session_turn` 在正常完成、cancel、error 三条路径均触发 `Stop`（含 cancel/error 路径，hook 上下文携带 `stop_reason`）。
- **daemon 路径补 Notification**：`RootToolPort::resolve_ask` 需要人审批时触发 `Notification`（subtype `permission_prompt`）；`InteractionPort::ask_user_question` 阻塞时触发（subtype `idle_prompt`）。
- **修正误导性注释**：`run_loop.rs:2965` 一带的注释改为准确描述 server-side 路径实际触发的 hook 事件。
- **不变**：客户端 loop 的 hook 行为、`HookEvent` 枚举、`HookAction` 枚举、`cc_adapter` 格式兼容、Comet guard 在 `PreToolUse` 之前的顺序。

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

- `hook-lifecycle-complete`: 「Stop」条目补充 cancel/error 路径与 server-side 场景；「Notification」条目补充 `permission_prompt` / `idle_prompt` 子类型；**新增**「PreToolUse 与 PostToolUse 环绕每次工具执行」requirement（主 spec 目前只定义了 `PreToolUse` 的 guard 顺序，没有工具执行前后触发的要求）。
- `daemon-session-orchestration`: 「向后兼容」条目补充——TUI **默认**模式切换为 server-side 后，client-side 路径 MUST 仍可通过 `/server-side` 切换使用，两种模式行为均不变。

## Impact

- **后端**：`src/daemon/run_loop.rs`（`RootToolPort::execute` 接入 hooks、`run_session_turn` 三条路径补 `Stop`、`resolve_ask`/`ask_user_question` 补 `Notification`）、`src/tools/executor.rs`（如需抽出可复用的 pre/post hook 执行片段）、`src/tui/app/mod.rs`（默认值）。无新 crate 依赖。
- **接口**：HTTP/WS/SSE 载荷格式不变；hook 载荷沿用 `HookContext` 现有字段，`Stop` 新增 `stop_reason` 变量。
- **风险**：server-side 路径新增 hook 调用会增加每次工具执行的延迟（hook 超时沿用 `FIRE_TIMEOUT_SECS`）；TUI 默认切换可能暴露 server-side 模式下未对齐的边角能力，需逐项验证 `/undo`、plan mode、subagent 面板。
