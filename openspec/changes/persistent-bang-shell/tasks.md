## 1. Daemon：事件种类与发布

- [x] 1.1 在 `src/daemon/run_loop.rs` 新增 `SessionEventKind::ShellOutput` 变体，补齐所有 match 穷举点（含测试）
- [x] 1.2 在 `src/daemon/mod.rs` 或 `state.rs` 新增 `publish_session_event(state, session_id, kind, data)` 辅助函数：组合 `session_seq_counter` / `session_buffer` / `session_event_hub`（全局单实例，`run_id` 为空串）；单测：run 外事件与 run 内事件共用 seq 且单调、`after=N` 重放包含 run 外事件

## 2. Daemon：Shell 命令管理器

- [x] 2.1 新建 `src/daemon/shell.rs`，定义 `SessionShellManager`（`states: RwLock<HashMap<session_id, ShellState>>`，`ShellState { cwd: RwLock<PathBuf>, generation: AtomicU64, running: Mutex<HashMap<u64 /*gen*/, u64 /*proc*/>> }`），挂载到 `DaemonState`，sandbox 模式取自 `effective_permission(sid).root_mode`
- [x] 2.2 实现纯函数 `wrap_bang_command(command) -> String`（`{ cmd\n}\n__c=$?\nprintf '\n\x01CWD:%s\x03\n' "$PWD"\nexit $__c`）与 `split_cwd_sentinel(text) -> (body, Option<PathBuf>)`；单测覆盖：`$?` 保留、多行命令、输出含 `\x01CWD:` 字面量、sentinel 截断、无 sentinel
- [x] 2.3 实现 `run_command(sid, command) -> u64`：分配 generation、取 `state.cwd`（初值 `effective_session_root(sid)`）、`CommandSessionManager::spawn`、spawn 失败时以工作根重试一次、`tokio::spawn` reader 循环 `read_incremental(150ms, max_chars=0)` 并发布 `shell_output`（首事件带 `command`）
- [x] 2.4 实现工作目录三规则：退出 0 且 cwd 在工作根内 → 采纳；非 0 → 不变；退出 0 但越界 → 重置为工作根并在末事件带 `cwd_reset`
- [x] 2.5 实现 `cancel(sid, generation)`：`kill_session(proc)`；中断的命令按非零退出处理（不采纳 cwd）
- [x] 2.6 实现 `cleanup(sid)`：终止该 session 全部运行中命令并移除 `ShellState`；接入 `delete_session` 与 `set_archived`
- [x] 2.7 单测：cwd 三规则、两会话隔离、起始 cwd 取 `effective_session_root`、cleanup 终止进程、`/clear` 后旧 session 惰性清理

## 3. Daemon：HTTP 路由

- [x] 3.1 新增 `POST /api/v1/sessions/:id/shell`（body `{command}`）→ 校验非空、调用 `run_command`、返回 `{generation}`；空命令 400
- [x] 3.2 新增 `POST /api/v1/sessions/:id/shell/cancel`（body `{generation}` 可选，缺省取消最新）→ 调用 `cancel`
- [x] 3.3 集成测试：路由鉴权、空命令 400、SSE 可订阅 `shell_output`、`after=N` 重放包含 `shell_output`、两条并行命令的 generation 不串

## 4. TUI 接入

- [x] 4.1 `src/tui/client.rs` 新增 `post_shell_command(session_id, command)` 与 `post_shell_cancel(session_id, generation)`
- [x] 4.2 `src/tui/app/types.rs` 新增 `AppEvent::ShellOutput { generation, command, chunk, exit_code, cwd_reset }`；补齐 `util.rs` phase 映射穷举
- [x] 4.3 `src/tui/app/server_side.rs` 将 `SessionEventKind::ShellOutput` 映射为 `AppEvent::ShellOutput`；单测覆盖映射与载荷解析
- [x] 4.4 `src/tui/app/input.rs` bang 分支改为：调 `post_shell_command`（不本地 push 消息，块由首个 `ShellOutput` 事件建立）；移除 `run_bang_command` / `format_bang_output` / `BANG_COMMAND_TIMEOUT_SECS`；保留 `is_bang_input` / `parse_bang_command` / usage 提示
- [x] 4.5 `src/tui/app/event.rs` 处理 `ShellOutput`：维护 `shell_blocks: HashMap<u64, usize>`（gen → 消息索引），首次建块（`$ {command}`）、累加 chunk、完成时追加 `[exit code N]` / `Shell cwd was reset to …`、块完成后忽略同 gen、自动滚动
- [x] 4.6 `src/tui/app/event_key.rs` ESC：无活跃 turn 但有运行中 bang 命令时调用 cancel 并标记 `^C`
- [x] 4.7 `/clear` 时清空 `shell_blocks`（daemon 侧由 session 键控自动隔离）
- [x] 4.8 单测：按 gen 建块、累加、退出码、cwd_reset 提示、完成后忽略、两条并行不串块

## 5. Web 接入

- [x] 5.1 `web/src/api/client.ts` 新增 `postShellCommand` / `postShellCancel`；`web/src/api/types.ts` 补 `shell_output` 事件类型
- [x] 5.2 `web/src/state/sessionStore.ts` 新增 `shellBlocks: Record<generation, { command, content, exitCode, cwdReset, running }>`
- [x] 5.3 `web/src/agent/sessionRunner.ts` 新增 `case "shell_output"`：按 generation 建块/累加/完成
- [x] 5.4 `web/src/features/chat/Composer.tsx` 识别 `!` 前缀（trim 首行规则与 TUI 一致）→ 调 `postShellCommand`；Stop 按钮在有运行中 bang 时调 cancel
- [x] 5.5 `web/src/features/chat/ChatView.tsx` 渲染 shell 块（等宽字体、`^C`、`[exit code N]`、cwd reset 提示）
- [x] 5.6 测试：Composer 对 `!ls` / `! ls` / 裸 `!` / 非首行 `!` 的分流；sessionRunner 建块/累加/完成/并行不串块

## 6. 收尾

- [x] 6.1 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning
- [x] 6.2 `cargo test --all` 与 `cd web && npx vitest run` 全绿
- [x] 6.3 更新 `CHANGELOG.md`（`feat(tui,web,daemon): streaming bang shell with cwd carry-over`）与 `WGENTY.md` 命令文档
