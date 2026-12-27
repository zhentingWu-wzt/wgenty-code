# Proposal: persistent-bang-shell

## Why

`! <command>` 目前只在 TUI 中实现为「一次性 spawn + 等全量输出」（`src/tui/app/input.rs`）：输出不流式、无法中断、起始目录取 daemon 进程 CWD（绑定 worktree 的 session 会跑错目录），且 Web 端完全没有该功能。用户期望的是 Claude Code 式 bash 模式：输出边跑边出、可随时打断、工作目录在命令间传递、TUI 与 Web 行为一致。

## What Changes

- **新增 daemon 侧 shell 命令管理器**：每条 `!` 命令在独立进程中执行，复用既有 `CommandSessionManager`（sandbox 策略、stdio 捕获、idle reap、流式读取）。仅工作目录跨命令传递，环境变量不保留——与 Claude Code 的 Bash 工具语义一致（见 `docs/tools-reference#what-persists-between-commands`）。
- **新增 2 个 HTTP 路由**：`POST /api/v1/sessions/:id/shell`（执行一条 bang 命令，立即返回）与 `POST /api/v1/sessions/:id/shell/cancel`（中断当前命令）。
- **新增 `shell_output` session 事件类型**：通过既有 `GET /sessions/:id/events` SSE 通道推流，载荷含 `generation`、`command`、`chunk`、`exit_code`、`cwd_reset`。客户端按 `generation` 归块。
- **工作目录传递规则**（对齐 Claude Code）：命令退出 0 且结束目录仍在工作根内 → 采纳为新起始目录；退出非 0 → 不变；退出 0 但越出工作根 → 重置为工作根并在输出追加提示。
- **TUI 接入**：`!` 前缀改为调用 daemon API；`server_side.rs` 将 `shell_output` 映射为新的 `AppEvent::ShellOutput`；聊天区按 generation 建块、原地累加；ESC 中断当前命令。
- **Web 接入**：`Composer` 识别 `!` 前缀并调用同一 API；`sessionRunner` 新增 `case "shell_output"`；聊天区以本地消息卡片流式渲染；Stop 按钮中断当前命令。
- **中断语义**：精确 kill 被中断的那条命令进程，不影响并行命令，不改变起始目录。
- **多端一致**：TUI 与 Web 可同时连接同一会话；任一端发起的命令，其输出在两端均可见（按 generation 归块）。
- **移除** TUI 侧现有的本地一次性 `run_bang_command` 实现与 120s 固定超时。

## Capabilities

### New Capabilities

- `bang-shell-mode`: `! <command>` bash 模式的行为契约——`!` 识别与分流、工作目录跨命令传递、流式输出、退出码上报、中断语义、session 隔离与生命周期、TUI/Web 双端一致性、平台边界。

### Modified Capabilities

- `daemon-session-orchestration`: 新增 `shell_output` 事件类型——由 run 外发布的 session 级事件，需在「会话事件流重放与续传」契约中登记其载荷与适用范围。

## Impact

- **后端**：`src/daemon/` 新增 shell 命令管理模块 + `routes.rs` 2 路由 + `run_loop.rs` 的 `SessionEventKind` 新变体；复用 `src/tools/execution/session_manager.rs`。
- **TUI**：`src/tui/app/input.rs`（bang 分发改为 API 调用）、`server_side.rs`（事件映射）、`types.rs`（`AppEvent::ShellOutput`）、`event.rs`（渲染）、`client.rs`（2 个 API 方法）。
- **Web**：`web/src/features/chat/Composer.tsx`（`!` 识别）、`web/src/agent/sessionRunner.ts`（事件消费）、`web/src/api/client.ts`（2 个 API 方法）、`sessionStore.ts`（shell 输出消息状态）。
- **平台**：POSIX 完整支持。Windows 列为非目标——`!` 必须执行并显示输出，但不保证工作目录传递（见 design 的平台边界）。
- **不做**：环境变量跨命令保留（含 `CLAUDE_ENV_FILE` 等价机制）、bang 命令历史（↑）、输出进对话上下文/持久化到 transcript、REPL 式 stdin 交互、修改 agent 侧 `start_shell_session` 工具行为。
