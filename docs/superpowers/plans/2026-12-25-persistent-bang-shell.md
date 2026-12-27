---
change: persistent-bang-shell
design-doc: docs/superpowers/specs/2026-12-25-persistent-bang-shell-design.md
base-ref: 47b35a6b1cc18baafa69ccfa6af67863c1dbc32c
---

# 持久 `!` Shell（daemon 化流式 bash 模式）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把 `! <command>` bash 模式从「TUI 本地一次性 spawn + 120s 超时 + 全量输出」重构为 daemon 执行：每条命令一个进程、输出流式推送、可中断、工作目录跨命令传递，TUI 与 Web 双端行为一致。

**Architecture:** 新增 `src/daemon/shell.rs` 的 `SessionShellManager`（per-session `ShellState { cwd, generation, running }`），经既有 `CommandSessionManager` spawn 进程，reader 循环 `read_incremental(150ms, max_chars=0)` 并通过新辅助函数 `publish_session_event`（`run_loop.rs`）发布 `SessionEventKind::ShellOutput` 到全局 `session_event_hub` + per-session 重放 buffer。命令用 POSIX wrap 保留 `$?` 并尾打 `\x01CWD:<path>\x03` sentinel 回传结束目录；cwd 三规则（0 退出且在根内→采纳 / 非 0→不变 / 0 退出越界→重置）在 daemon 判定。HTTP 新增 `POST /sessions/:id/shell` 与 `/shell/cancel`。TUI 删除本地 `run_bang_command`，改为调 API 并靠 session-event SSE reader 建 `AppEvent::ShellOutput` 块；Web 经 WS `subscribeSession` 归块渲染。

**Tech Stack:** Rust（tokio、axum、serde）、既有 `src/tools/execution/session_manager.rs` / `src/sandbox`；TUI（ratatui/crossterm）；Web TypeScript + React + zustand + vitest。无新 crate 依赖。

**设计文档：** `docs/superpowers/specs/2026-12-25-persistent-bang-shell-design.md`（canonical spec：`openspec/changes/persistent-bang-shell/specs/`；任务边界：`openspec/changes/persistent-bang-shell/tasks.md`，29 项 / 6 组）

## Global Constraints

- 无新 crate 依赖；无 breaking API 变更（两个 shell 端点均为新增）。
- `!` 不走 agent：不经权限策略/guardian/hook 链路，输出不进对话上下文、不持久化到 transcript、不计 usage（设计 §11）。
- `CommandSessionManager::read_incremental` 的 `max_output_chars` **必须传 `0`**（非零会注入 "truncated" 提示文本污染输出）；`combined` 字段用 `\n` 拼接 stdout/stderr，**解析 sentinel 必须用 `chunk.stdout`**。
- `read_incremental` 在 `finished && drained && readers_done` 时自动 reap（从 map 删除），之后再 `kill_session` 会返回 `session_not_found`——`cancel` 必须容错。
- sentinel 只有一个职责：回传结束目录。`exit_code` 只来自进程状态，不从文本解析。
- `SessionEventKind` 新变体 `ShellOutput` 序列化为 `shell_output`（`rename_all = "snake_case"`）。载荷字段固定：`generation`(u64)、`command`(string，**每个事件都带**，便于客户端漏掉首事件时仍能建块)、`chunk`(string)、`exit_code`(i32|null)、`cancelled`(bool，缺省 false)、`cwd_reset`(string|null)。
- `publish_session_event` 是 `run_loop.rs` 内的 `pub(crate)` 同步函数：`seq = session_seq_counter(sid).fetch_add(1)`，`run_id` 为空串，先 `session_event_hub.send` 再 `session_buffer(sid).write().push`，与 `DaemonEventSink::publish` 同一并发模型，不持锁跨 `.await`。
- `SessionShellManager` **不持有** `Arc<DaemonState>`（避免与 `DaemonState { pub shell: Arc<SessionShellManager> }` 形成 Arc 环）；`run_command` 以参数接收 `&Arc<DaemonState>`，仅 reader task 持有其 clone。
- sandbox 模式取 `state.effective_permission(sid).await.effective_mode`（`PermissionModeEntry.effective_mode: EffectiveMode`；tasks.md 2.1 写的 `root_mode` 是 `RootPermissionMode` 类型，不能直接传给 `CommandSessionManager::spawn`，以 `effective_mode` 为准）。`SessionShellManager` 的 `CommandSessionManager` 与 `ToolRegistry::with_project_root`（`src/tools/mod.rs:223-224`）同样挂 `with_sandbox(Arc::new(SandboxManager::new()))`；沙箱 profile 的 `workdir` 由 `resolve_for_context(mode, Some(cwd), None)` 设为传入 cwd，因此 cwd 在 sandbox 路径同样生效。
- 外层 shell 为 `CommandSessionManager` 固定的 `sh -c`；POSIX 下 `wrap_bang_command` 再 `exec "$SHELL" -c '<inner>'` 执行用户登录 shell。`$SHELL` 缺失或不可执行 → 发布 `shell_output`（`exit_code: -1`，`chunk` 为可读错误），**不静默回退 `/bin/sh`**（设计 §4）。已知边界：`$SHELL` 指向非 POSIX shell（如 fish）时 inner 脚本语法不兼容，不在本 change 范围。
- Windows 非目标：`!` 必须执行并显示输出，但**不传递 cwd**——`cfg!(windows)` 时 `wrap_bang_command` 不注入 sentinel、不 `exec $SHELL`，`split_cwd_sentinel` 不解析，每条命令以工作根为起始目录。
- 起始 cwd 初值 = `state.effective_session_root(sid)`（async），修复原 `std::env::current_dir()` 的 worktree bug。越界判定：双方 `canonicalize`（失败则原样）后 `starts_with`。只认工作根，不含「附加工作目录」。（Task 2 审查勘误：实际实现为「canonicalize 最长存在祖先再拼回不存在尾部」——`unwrap_or(raw)` 在一侧存在一侧不存在时不对称，macOS `/var→/private/var` 下相同前缀会误判；行为严格更优，Task 3 的 `is_within_root` 语义以此为准。`resolve_login_shell` 按约束补了可执行位检查。）
- TUI **client-side 模式下 session-event SSE reader 默认不运行**（只在 `/server-side` 模式或 server-side run 时创建）。`!` 分支必须先确保 reader 存在（`session_event_reader.is_none()` 时 `respawn_session_event_reader(Some(ready))`），并等 `ready` 后再 `POST /shell`，否则事件无人接收。
- Web 端 `handleEvent`（`sessionRunner.ts`）只在 turn 生命周期内被调用；`shell_output` 的唯一消费者是常驻 hook `useShellOutput`（`wsChannel.subscribeSession(activeDaemonId)`），turn 内的 `case "shell_output"` 为 no-op，避免双写。
- 路由 `POST /shell` **不校验 session 是否已存在**：TUI 本地生成 session id，daemon 在首次 PUT save 前不认识该 session；未知 session 的 `effective_session_root` 自然回退到主工作根。
- 工作树中有 3 处与本 change 无关的改动（`web/dist/.gitkeep` 删除、`web/src/features/usage/UsageStatsView.tsx`、`UsageStatsView.test.tsx`），**不得触碰**。每个 Task 的 commit 只 `git add` 本 Task 列出的文件，**禁止 `git add -A` / `git add .`**。
- 提交信息使用英文 conventional commit（如 `feat(daemon): ...`），代码注释可中文。
- 每个 Task 完成后运行其验证命令并 commit；最终验证门槛：`cargo fmt` + `cargo clippy --all-targets -- -D warnings`；`cargo test --all`；`cd web && npx vitest run && npx tsc --noEmit`；`openspec validate persistent-bang-shell --strict`。
- TUI 删除项（Task 6）：`run_bang_command`、`format_bang_output`、`BANG_COMMAND_TIMEOUT_SECS` 及 `format_bang_output_*` 五个单测与 `shell_output` 测试辅助；保留 `is_bang_input` / `parse_bang_command` 及其单测。

## File Structure

| 文件 | 职责 | 操作 |
|---|---|---|
| `src/daemon/run_loop.rs` | 新增 `SessionEventKind::ShellOutput`；新增 `pub(crate) fn publish_session_event(state, sid, kind, data) -> SessionEvent`；单测 seq 单调 + `after=N` 重放 | Modify |
| `src/tui/app/server_side.rs` | `SessionEventKind::ShellOutput` → `AppEvent::ShellOutput` 映射（唯一的穷举 match 点；Task 1 先加空映射让编译通过，Task 5 换成真实映射） | Modify |
| `src/daemon/shell.rs` | `SessionShellManager` / `ShellState`、`bang_inner_script` / `wrap_bang_command` / `split_cwd_sentinel` / `holdback_len` / `decide_cwd` 纯函数、`run_command` + reader 循环、`cancel`、`cleanup`、axum handler `post_shell_command` / `post_shell_cancel`、单测 | Create |
| `src/daemon/mod.rs` | `pub mod shell;` | Modify |
| `src/daemon/state.rs` | `DaemonState` 新增 `pub shell: Arc<SessionShellManager>` | Modify |
| `src/daemon/routes.rs` | 注册 `POST /api/v1/sessions/:id/shell` 与 `/shell/cancel` | Modify |
| `src/daemon/handlers/sessions.rs` | `delete_session` 开头调用 `state.shell.cleanup(&id)` | Modify |
| `src/daemon/session_admin.rs` | `set_archived` 在 `body.archived` 为 true 时调用 `state.shell.cleanup(&id)` | Modify |
| `src/daemon/handlers/tests.rs` | 路由契约测试：鉴权、空命令 400、SSE 可订阅 `shell_output`、`after=N` 重放、并行 generation 不串、cancel | Modify |
| `src/tui/client.rs` | `ShellRunResponse` DTO、`post_shell_command`、`post_shell_cancel` | Modify |
| `src/tui/app/types.rs` | `AppEvent::ShellOutput { generation, command, chunk, exit_code, cancelled, cwd_reset }`；`App` 新增 `shell_blocks: HashMap<u64, ShellBlock>` | Modify |
| `src/tui/util.rs` | `agent_phase_from_event` 把 `ShellOutput` 归入「不改 phase」组 | Modify |
| `src/tui/app/input.rs` | bang 分支改为 `start_bang_command`；删除本地执行代码；`/clear` 清空 `shell_blocks` | Modify |
| `src/tui/app/event.rs` | `AppEvent::ShellOutput` 处理：按 generation 建块 / 累加 / 完成行 / 完成后忽略 | Modify |
| `src/tui/app/event_key.rs` | ESC：无活跃 turn 但有运行中 bang 时 cancel 并标 `^C`；Ctrl+L 清空 `shell_blocks` | Modify |
| `web/src/api/types.ts` | `SessionEventKind` 加 `"shell_output"`；`ShellOutputData`、`ShellRunResponse` | Modify |
| `web/src/api/client.ts` | `postShellCommand`、`postShellCancel` | Modify |
| `web/src/state/sessionStore.ts` | `ShellBlock` 类型、`DisplayMessage.shell`、`shellBlocks` 状态与 4 个 action | Modify |
| `web/src/agent/sessionRunner.ts` | 导出纯函数 `applyShellOutput(store, data)`；`case "shell_output"` 调用（幂等） | Modify |
| `web/src/hooks/useShellOutput.ts` | 常驻订阅 active session 的 `shell_output` 事件 → store | Create |
| `web/src/App.tsx` | 挂载 `useShellOutput`；Composer 的 `onShell` / `onShellUsage`；`onStop` 增加 cancel 运行中 shell 块 | Modify |
| `web/src/features/chat/bangCommand.ts` | `parseBangCommand` 纯函数（首行 `!` 规则） | Create |
| `web/src/features/chat/Composer.tsx` | 识别 `!` 前缀 → `onShell`；Stop 按钮覆盖运行中 shell | Modify |
| `web/src/features/chat/ShellBlockCard.tsx` | shell 块渲染（等宽、`^C`、exit code、cwd reset 提示） | Create |
| `web/src/features/chat/ChatView.tsx` | `MessageRow` 优先渲染 `m.shell` → `ShellBlockCard` | Modify |
| `web/src/features/chat/bangCommand.test.ts` | `parseBangCommand` 分流测试 | Create |
| `web/src/agent/sessionRunner.test.ts` | `applyShellOutput` 建块/累加/完成/并行不串 | Modify |
| `web/src/features/chat/Composer.test.tsx` | `!ls` / `! ls` / 裸 `!` / 非首行 `!` 分流 | Modify |
| `CHANGELOG.md`、`WGENTY.md` | 变更记录与 `!` 命令文档 | Modify |

---

### Task 1: `SessionEventKind::ShellOutput` + `publish_session_event` 辅助函数（覆盖 1.1 / 1.2）

- [x] Task 1 complete: `SessionEventKind::ShellOutput` + `publish_session_event` 辅助函数（双审查通过，commit f6116305）

**Files:**
- Modify: `src/daemon/run_loop.rs`（`SessionEventKind` 枚举 41-78 行；`DaemonEventSink::publish` 242 行之后新增自由函数；文件末尾测试模块追加）
- Modify: `src/tui/app/server_side.rs`（`session_event_to_app_events` match 50-272 行末尾加占位 arm，让 TUI crate 编译通过；Task 5 替换为真实映射）

**Interfaces:**
- Consumes: `DaemonState::session_seq_counter(&self, sid) -> Arc<AtomicU64>`（`state.rs:2896`，同步，起始值 1）、`DaemonState::session_buffer(&self, sid) -> Arc<std::sync::RwLock<SessionEventBuffer>>`（`state.rs:2919`，同步）、`pub session_event_hub: SessionEventHub`（`state.rs:865`）、`SessionEventBuffer::push`（`pub(crate)`）、`SessionEvent { seq, session_id, run_id, kind, data }`（`run_loop.rs:27`）。
- Produces:
  - `SessionEventKind::ShellOutput`（`Copy` 枚举新变体，序列化为 `"shell_output"`）
  - `pub(crate) fn publish_session_event(state: &DaemonState, session_id: &str, kind: SessionEventKind, data: serde_json::Value) -> SessionEvent` — 同步；返回已发布事件（含分配的 `seq`），`run_id` 为 `String::new()`。

- [x] **Step 1: 写失败测试**

在 `src/daemon/run_loop.rs` 末尾（已有 `#[cfg(test)] mod ...` 之外新建一个测试模块）追加：

```rust
#[cfg(test)]
mod publish_session_event_tests {
    use super::*;
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;

    async fn test_state() -> (std::sync::Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let app = AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        (
            std::sync::Arc::new(DaemonState::new(app).await),
            temp,
        )
    }

    /// run 外事件与 run 内事件共用同一 seq 空间：先发布两条 run 外事件，
    /// 再用一个 DaemonEventSink 发布一条 run 内事件，三条 seq 必须严格单调。
    #[tokio::test]
    async fn publish_session_event_shares_seq_with_runs_and_is_monotonic() {
        let (state, _temp) = test_state().await;
        let sid = "sess-shell-1";

        let a = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 1 }),
        );
        let b = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 2 }),
        );
        assert_eq!(a.run_id, "");
        assert_eq!(b.run_id, "");
        assert!(b.seq > a.seq, "seq must be monotonic: {} > {}", b.seq, a.seq);

        let mut rx = state.session_event_hub.subscribe();
        let c = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 3 }),
        );
        let got = rx.try_recv().expect("hub subscriber receives the event");
        assert_eq!(got.seq, c.seq);
        assert_eq!(got.kind, SessionEventKind::ShellOutput);
        assert_eq!(got.data["generation"], 3);
    }

    /// `after=N` 重放包含 run 外事件：buffer 里能看到全部三条，seq 连续。
    #[tokio::test]
    async fn publish_session_event_is_replayable_after_n() {
        let (state, _temp) = test_state().await;
        let sid = "sess-shell-2";
        let first = publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 1 }),
        );
        publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 2 }),
        );
        publish_session_event(
            &state,
            sid,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "generation": 3 }),
        );

        let buffer = state.session_buffer(sid);
        let events: Vec<SessionEvent> = buffer
            .read()
            .expect("buffer lock")
            .events_after(first.seq)
            .cloned()
            .filter(|e| e.session_id == sid && e.kind == SessionEventKind::ShellOutput)
            .collect();
        assert_eq!(events.len(), 2, "after=first.seq replays the two later events");
        assert_eq!(events[0].data["generation"], 2);
        assert_eq!(events[1].data["generation"], 3);
    }
}
```

（`SessionEventBuffer::events_after(after)` 是既有重放 API（`run_loop.rs:129`），`after=seq` 返回 seq **之后**的事件，与 `get_session_events` 的 `after=` 语义一致。）

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib publish_session_event 2>&1 | tail -20`
Expected: 编译失败：`no variant named ShellOutput` 与 `cannot find function publish_session_event`。

- [x] **Step 3: 新增枚举变体与辅助函数**

`SessionEventKind` 枚举（在 `QueueUpdate` 之后、枚举闭合 `}` 之前）追加：

```rust
    /// `! <command>` bang shell output (daemon-owned persistent shell).
    /// Published **outside** any agent run (`run_id` is empty) via
    /// [`publish_session_event`]. Payload: `{generation, command, chunk,
    /// exit_code, cancelled, cwd_reset}`; `command` is repeated on every
    /// event so a client that missed the first one can still build its
    /// block; `exit_code` is non-null only on the terminal event.
    ShellOutput,
```

在 `DaemonEventSink::publish`（约 242-260 行）之后新增自由函数：

```rust
/// Publish a run-independent [`SessionEvent`] for `session_id`: allocates the
/// next seq from the shared per-session counter, broadcasts on the global
/// hub, and dual-writes into the per-session replay buffer — the same
/// contract as [`DaemonEventSink::publish`], minus the run context
/// (`run_id` is empty). Synchronous: the two locks taken (buffer write,
/// broadcast send) are never held across an `.await`. Used by the bang
/// shell manager (see `daemon::shell`). Returns the published event.
pub(crate) fn publish_session_event(
    state: &crate::daemon::state::DaemonState,
    session_id: &str,
    kind: SessionEventKind,
    data: serde_json::Value,
) -> SessionEvent {
    let seq = state
        .session_seq_counter(session_id)
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let event = SessionEvent {
        seq,
        session_id: session_id.to_string(),
        run_id: String::new(),
        kind,
        data,
    };
    // No subscribers is normal (no client attached); broadcast::Sender::send
    // only errors in that case, so ignore it.
    let _ = state.session_event_hub.send(event.clone());
    state
        .session_buffer(session_id)
        .write()
        .expect("session buffer lock poisoned")
        .push(event.clone());
    event
}
```

`src/tui/app/server_side.rs` 的 `session_event_to_app_events` match 末尾（`SessionEventKind::PhaseChanged => { ... }` arm 之后、闭合 `}` 之前）加占位 arm（Task 5 替换为真实映射）：

```rust
        // Bang shell output: mapped in Task 5 of the persistent-bang-shell
        // plan; placeholder keeps this exhaustive match compiling.
        SessionEventKind::ShellOutput => Vec::new(),
```

- [x] **Step 4: 运行测试确认通过 + 全 crate 编译**

Run: `cargo test -p wgenty-code --lib publish_session_event 2>&1 | tail -20 && cargo check -p wgenty-code --all-targets 2>&1 | tail -5`
Expected: 2 个新测试 PASS；`cargo check` 无错误（若其他地方出现 `non-exhaustive pattern` 错误，按编译器提示在该 match 加 `SessionEventKind::ShellOutput => Vec::new()` / 等价的无操作 arm，并在提交信息中列出位置——预期只有 `server_side.rs` 一处）。

- [x] **Step 5: Commit**

```bash
git add src/daemon/run_loop.rs src/tui/app/server_side.rs
git commit -m "feat(daemon): add SessionEventKind::ShellOutput and publish_session_event helper"
```

---

### Task 2: `shell.rs` 纯函数：wrap / sentinel 解析 / 跨 chunk 保留 / cwd 三规则（覆盖 2.2 / 2.4 的纯函数部分）

**Files:**
- Create: `src/daemon/shell.rs`（本 Task 只写纯函数 + 单测；Task 3 追加 manager 与 handler）
- Modify: `src/daemon/mod.rs`（`pub mod run_loop;` 之后加 `pub mod shell;`）

**Interfaces:**
- Consumes: 无（纯函数模块）。
- Produces（全部 `pub(crate)`，供 Task 3 / Task 4 使用）：
  - `pub(crate) const CWD_SENTINEL_PREFIX: &str = "\n\x01CWD:"` 与 `pub(crate) const CWD_SENTINEL_SUFFIX: char = '\x03'`
  - `pub(crate) fn bang_inner_script(command: &str) -> String` — POSIX：`{ <cmd>\n}\n__c=$?\nprintf '\n\x01CWD:%s\x03\n' "$PWD"\nexit $__c`；Windows：`{ <cmd>\n}\nexit $?`（不注入 sentinel）
  - `pub(crate) fn sh_single_quote(s: &str) -> String` — `'…'` 包裹，内部 `'` → `'\''`
  - `pub(crate) fn wrap_bang_command(command: &str) -> String` — POSIX：`exec "$SHELL" -c '<inner>'`；Windows：`<inner>`
  - `pub(crate) fn resolve_login_shell() -> Result<PathBuf, String>` — 读 `$SHELL`，非空且 `is_file()` 才 Ok；否则 Err(可读错误)。Windows 恒 Ok(`/bin/sh` 占位，不被使用)
  - `pub(crate) fn split_cwd_sentinel(text: &str) -> (String, Option<std::path::PathBuf>)` — 匹配**最后一个** `\n\x01CWD:…\x03`，剥离后返回 body；无完整 sentinel → `(text.to_string(), None)`
  - `pub(crate) fn sentinel_holdback_len(accumulated_stdout: &str) -> usize` — 返回末尾可能属于「未闭合 sentinel」的字节数，reader 不得发布这部分
  - `pub(crate) enum CwdDecision { Keep, Adopt(PathBuf), Reset(PathBuf) }`
  - `pub(crate) fn decide_cwd(exit_code: Option<i32>, cancelled: bool, end_cwd: Option<PathBuf>, root: &Path) -> CwdDecision`
  - `pub(crate) fn is_within_root(path: &Path, root: &Path) -> bool` — 双方 canonicalize（失败回退原路径）后 `starts_with`

- [x] **Step 1: 写失败测试**

`src/daemon/shell.rs` 末尾：

```rust
#[cfg(test)]
mod pure_tests {
    use super::*;

    #[test]
    fn inner_script_preserves_exit_status_and_multi_line_commands() {
        let s = bang_inner_script("cd /tmp\nfalse");
        assert!(s.starts_with("{ cd /tmp\nfalse\n}"), "got: {s:?}");
        #[cfg(not(windows))]
        {
            assert!(s.contains("__c=$?"));
            assert!(s.contains("exit $__c"));
            assert!(s.contains(r"printf '\n\x01CWD:%s\x03\n' \"$PWD\""));
        }
        #[cfg(windows)]
        assert!(s.contains("exit $?"));
    }

    #[cfg(not(windows))]
    #[test]
    fn wrap_executes_login_shell_with_single_quoted_inner() {
        let w = wrap_bang_command("echo 'it''s'");
        assert!(w.starts_with(r#"exec "$SHELL" -c '"#), "got: {w:?}");
        // 内层单引号被转义为 '\''
        assert!(w.contains(r"'\\''"), "inner quotes must be escaped: {w:?}");
        assert!(w.ends_with('\''));
    }

    #[test]
    fn single_quote_escapes_embedded_quotes() {
        assert_eq!(sh_single_quote("a'b"), "'a'\\''b'");
        assert_eq!(sh_single_quote("plain"), "'plain'");
    }

    #[test]
    fn split_sentinel_strips_last_occurrence_and_returns_cwd() {
        let (body, cwd) = split_cwd_sentinel("out1\n\x01CWD:/tmp\x03\n");
        assert_eq!(body, "out1\n");
        assert_eq!(cwd, Some(PathBuf::from("/tmp")));
    }

    /// 命令输出里含有 sentinel 字面量时，只取**最后一个**。
    #[test]
    fn split_sentinel_matches_only_the_last_occurrence() {
        let (body, cwd) =
            split_cwd_sentinel("fake \x01CWD:/etc\x03\nreal\n\x01CWD:/real/dir\x03\n");
        assert_eq!(body, "fake \x01CWD:/etc\x03\nreal\n");
        assert_eq!(cwd, Some(PathBuf::from("/real/dir")));
    }

    /// 截断的 sentinel（无闭合 \x03）视为无 sentinel，输出原样。
    #[test]
    fn split_sentinel_truncated_returns_text_unchanged() {
        let (body, cwd) = split_cwd_sentinel("partial\n\x01CWD:/tm");
        assert_eq!(body, "partial\n\x01CWD:/tm");
        assert_eq!(cwd, None);
    }

    #[test]
    fn split_sentinel_without_sentinel_returns_text_unchanged() {
        let (body, cwd) = split_cwd_sentinel("plain output\n");
        assert_eq!(body, "plain output\n");
        assert_eq!(cwd, None);
    }

    /// 跨 chunk：末尾若是未闭合 sentinel 或其前缀，必须被 hold back。
    #[test]
    fn holdback_keeps_unclosed_sentinel_and_partial_prefix() {
        assert_eq!(sentinel_holdback_len("hello\n"), 1, "trailing '\\n' may start a sentinel");
        assert_eq!(sentinel_holdback_len("hello\n\x01CW"), 5);
        assert_eq!(sentinel_holdback_len("hello\n\x01CWD:/tmp"), 15);
        assert_eq!(sentinel_holdback_len("hello\n\x01CWD:/tmp\x03\n"), 0, "closed sentinel needs no holdback");
        assert_eq!(sentinel_holdback_len("hello"), 0);
    }

    fn tmp(p: &str) -> PathBuf {
        std::env::temp_dir().join(p)
    }

    #[test]
    fn decide_cwd_adopts_only_on_success_inside_root() {
        let root = tmp("pbs-root");
        assert_eq!(
            decide_cwd(Some(0), false, Some(root.join("sub")), &root),
            CwdDecision::Adopt(root.join("sub"))
        );
        // 非 0 退出：不变
        assert_eq!(
            decide_cwd(Some(1), false, Some(root.join("sub")), &root),
            CwdDecision::Keep
        );
        // 被中断：不变
        assert_eq!(
            decide_cwd(Some(0), true, Some(root.join("sub")), &root),
            CwdDecision::Keep
        );
        // 信号退出（None）：不变
        assert_eq!(
            decide_cwd(None, false, Some(root.join("sub")), &root),
            CwdDecision::Keep
        );
        // 无 sentinel：不变
        assert_eq!(decide_cwd(Some(0), false, None, &root), CwdDecision::Keep);
    }

    #[test]
    fn decide_cwd_resets_to_root_when_escaping_on_success() {
        let root = tmp("pbs-root");
        assert_eq!(
            decide_cwd(Some(0), false, Some(tmp("elsewhere")), &root),
            CwdDecision::Reset(root.clone())
        );
        // `..` 越界：通过 canonicalize 判定
        assert_eq!(
            decide_cwd(Some(0), false, Some(root.join("..").join("outside")), &root),
            CwdDecision::Reset(root)
        );
    }

    #[test]
    fn is_within_root_rejects_sibling_prefix_and_dotdot() {
        let root = tmp("pbs-root");
        assert!(is_within_root(&root.join("a/b"), &root));
        assert!(!is_within_root(&tmp("pbs-root-other"), &root), "sibling with same prefix is outside");
        assert!(!is_within_root(&root.join(".."), &root));
    }
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib daemon::shell 2>&1 | tail -20`
Expected: 编译失败：`unresolved module shell`（mod.rs 尚未声明）。

- [x] **Step 3: 实现纯函数**

`src/daemon/mod.rs` 在 `pub mod run_loop;` 之后：

```rust
pub mod shell;
```

`src/daemon/shell.rs`（Task 2 部分）：

```rust
//! Daemon-owned bang shell (`! <command>`): per-session state, process
//! spawn via [`CommandSessionManager`], streaming `shell_output` events,
//! cwd carry-over and cancel. Pure helpers (script wrapping, sentinel
//! parsing, cwd decision) live here too so they are unit-testable without
//! a process. HTTP handlers are at the bottom.

use std::path::{Path, PathBuf};

/// Sentinel printed by the wrapped script after the user command so the
/// daemon learns the shell's final `$PWD`. `\x01`/`\x03` are chosen because
/// they essentially never occur in terminal output. Leading `\n` separates
/// it from the command's own last line.
pub(crate) const CWD_SENTINEL_PREFIX: &str = "\n\x01CWD:";
pub(crate) const CWD_SENTINEL_SUFFIX: char = '\x03';

/// Body run by the shell: `{ cmd }` preserves multi-line input semantics,
/// `$?` is captured and re-raised via `exit` so the daemon reads the real
/// exit status from the process (never from text). POSIX only: the sentinel
/// is appended; Windows gets no sentinel (cwd is not carried over).
pub(crate) fn bang_inner_script(command: &str) -> String {
    #[cfg(not(windows))]
    {
        format!(
            "{{ {command}\n}}\n__c=$?\nprintf '\\n\\x01CWD:%s\\x03\\n' \"$PWD\"\nexit $__c"
        )
    }
    #[cfg(windows)]
    {
        format!("{{ {command}\n}}\nexit $?")
    }
}

/// POSIX single-quote `s` for safe embedding in `sh -c`.
pub(crate) fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Full command handed to `CommandSessionManager::spawn` (which runs it via
/// `sh -c`). POSIX: `exec` the user's login shell so aliases/rc semantics
/// match an interactive terminal; Windows: the inner script as-is.
pub(crate) fn wrap_bang_command(command: &str) -> String {
    #[cfg(not(windows))]
    {
        format!("exec \"$SHELL\" -c {}", sh_single_quote(&bang_inner_script(command)))
    }
    #[cfg(windows)]
    {
        bang_inner_script(command)
    }
}

/// Resolve `$SHELL`. Design §4: a missing/unusable login shell is an error
/// that is surfaced to the user, never a silent fallback to `/bin/sh`.
pub(crate) fn resolve_login_shell() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        Ok(PathBuf::from("/bin/sh"))
    }
    #[cfg(not(windows))]
    {
        let raw = std::env::var("SHELL").unwrap_or_default();
        let shell = PathBuf::from(raw.trim());
        if shell.as_os_str().is_empty() {
            return Err("$SHELL is not set; set it to your login shell to use `!`".to_string());
        }
        if !shell.is_file() {
            return Err(format!("$SHELL points to a missing file: {}", shell.display()));
        }
        Ok(shell)
    }
}

/// Strip the **last** complete sentinel from `text`. Returns the body and
/// the parsed path. An incomplete sentinel (no closing `\x03`) is treated
/// as "no sentinel": the text is returned unchanged. Even if the command's
/// own output contains the sentinel literal, only the last occurrence is
/// removed — the worst case is a wrong cwd that the three-rule policy
/// then keeps or resets; completion and exit code never depend on it.
pub(crate) fn split_cwd_sentinel(text: &str) -> (String, Option<PathBuf>) {
    let Some(start) = text.rfind(CWD_SENTINEL_PREFIX) else {
        return (text.to_string(), None);
    };
    let after = &text[start + CWD_SENTINEL_PREFIX.len()..];
    let Some(end_rel) = after.find(CWD_SENTINEL_SUFFIX) else {
        return (text.to_string(), None);
    };
    let path = PathBuf::from(&after[..end_rel]);
    let mut body = String::with_capacity(text.len());
    body.push_str(&text[..start]);
    // Skip the sentinel's trailing "\n" (printf adds it) if present.
    let rest = &after[end_rel + CWD_SENTINEL_SUFFIX.len_utf8()..];
    body.push_str(rest.strip_prefix('\n').unwrap_or(rest));
    (body, Some(path))
}

/// Number of trailing **bytes** of `accumulated_stdout` that may belong to a
/// not-yet-complete sentinel and therefore must not be streamed to clients.
/// Zero once the sentinel is closed (it is removed from the body on finish
/// via [`split_cwd_sentinel`]).
pub(crate) fn sentinel_holdback_len(accumulated_stdout: &str) -> usize {
    if let Some(open) = accumulated_stdout.rfind(CWD_SENTINEL_PREFIX) {
        let tail = &accumulated_stdout[open..];
        if !tail.contains(CWD_SENTINEL_SUFFIX) {
            return tail.len();
        }
        return 0;
    }
    // Longest suffix of the text that is a proper prefix of the sentinel
    // marker (so a chunk boundary splitting "\n\x01CWD:" is still held).
    let marker = &CWD_SENTINEL_PREFIX[..CWD_SENTINEL_PREFIX.len() - 1]; // "\n\x01CWD" (prefix without ':')
    (1..=marker.len())
        .rev()
        .find(|&n| accumulated_stdout.ends_with(&marker[..n]))
        .unwrap_or(0)
}

/// Outcome of the three cwd rules (design §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CwdDecision {
    Keep,
    Adopt(PathBuf),
    Reset(PathBuf),
}

/// 0 exit + end cwd inside root → adopt; 0 exit + outside → reset to root;
/// anything else (non-zero, cancelled, signal, no sentinel) → keep.
pub(crate) fn decide_cwd(
    exit_code: Option<i32>,
    cancelled: bool,
    end_cwd: Option<PathBuf>,
    root: &Path,
) -> CwdDecision {
    if exit_code != Some(0) || cancelled {
        return CwdDecision::Keep;
    }
    let Some(end) = end_cwd else {
        return CwdDecision::Keep;
    };
    if is_within_root(&end, root) {
        CwdDecision::Adopt(end)
    } else {
        CwdDecision::Reset(root.to_path_buf())
    }
}

/// Canonicalize both sides (falling back to the raw path when canonicalize
/// fails, e.g. the dir vanished) and test `starts_with`.
pub(crate) fn is_within_root(path: &Path, root: &Path) -> bool {
    fn norm(p: &Path) -> PathBuf {
        p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
    }
    norm(path).starts_with(norm(root))
}
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib daemon::shell 2>&1 | tail -25`
Expected: `pure_tests` 全部 PASS（含 cfg 门控的 POSIX 用例）。若 `holdback_keeps_unclosed_sentinel_and_partial_prefix` 的字节数断言与实际 `"\x01CWD:/tmp"` 长度不符，以 `CWD_SENTINEL_PREFIX.len() + "/tmp".len()` 为准修正期望值（不是改实现）。

- [x] **Step 5: Commit**

```bash
git add src/daemon/shell.rs src/daemon/mod.rs
git commit -m "feat(daemon): add bang shell pure helpers (wrap, cwd sentinel, cwd rules)"
```

---

- [x] Task 2 complete: shell.rs 纯函数（wrap / sentinel / holdback / decide_cwd）（双审查通过，commits 88c88484 + cf2bd31e + 0cf186d1 merge dev）

### Task 3: `SessionShellManager`：run_command / reader 循环 / cancel / cleanup + `DaemonState` 挂载（覆盖 2.1 / 2.3 / 2.5 / 2.6 / 2.7）

- [x] Task 3 complete: SessionShellManager + DaemonState 挂载（双审查通过，commit 47343579）

**Files:**
- Modify: `src/daemon/shell.rs`（在 `use` 之后、`#[cfg(test)] mod pure_tests` 之前插入 manager；测试模块新增 `manager_tests`）
- Modify: `src/daemon/state.rs`（结构体字段区 747 行起；`new()` 构造 1620 行附近，`session_buffers: ...` 之后）
- Modify: `src/daemon/handlers/sessions.rs`（`delete_session` 222 行）
- Modify: `src/daemon/session_admin.rs`（`set_archived` 123 行）

**Interfaces:**
- Consumes: Task 1 `publish_session_event(&state, sid, SessionEventKind::ShellOutput, json)`；Task 2 全部纯函数；`CommandSessionManager::spawn(&self, command: &str, workdir: Option<PathBuf>, mode: EffectiveMode) -> Result<u64, ToolError>`、`read_incremental(&self, sid: u64, yield_time_ms: u64, max_output_chars: usize) -> Result<SessionChunk, ToolError>`（`SessionChunk { session_id, stdout, stderr, combined, exit_code: Option<i32>, finished: bool }`）、`kill_session(&self, sid: u64) -> Result<ToolOutput, ToolError>`；`DaemonState::effective_permission(&self, sid) -> PermissionModeEntry`（async）、`effective_session_root(&self, sid) -> PathBuf`（async）；`crate::sandbox::{SandboxManager, EffectiveMode}`。
- Produces:
  - `pub struct SessionShellManager { states: std::sync::RwLock<HashMap<String, Arc<ShellState>>>, sessions: Arc<CommandSessionManager>, cancelled: std::sync::Mutex<HashSet<u64>> }` + `pub fn new() -> Self`
  - `struct ShellState { root: PathBuf, cwd: std::sync::RwLock<PathBuf>, generation: AtomicU64, running: std::sync::Mutex<HashMap<u64 /*gen*/, u64 /*proc*/>> }`
  - `pub async fn run_command(self: &Arc<Self>, state: &Arc<DaemonState>, session_id: &str, command: &str) -> Result<u64, String>` — 返回 generation；失败（`$SHELL` 不可用 / spawn 两次失败）时**已发布** `exit_code: -1` 的 `shell_output` 并返回 `Err(message)`
  - `pub fn cancel(&self, session_id: &str, generation: Option<u64>) -> bool` — `None` 取最新 generation；成功投递 kill 返回 true（`session_not_found` 视为已结束，返回 false）
  - `pub async fn cleanup(&self, session_id: &str)` — kill 全部运行中进程并移除 `ShellState`
  - `pub fn running_generations(&self, session_id: &str) -> Vec<u64>`（测试 / 调试用）
  - `DaemonState` 新字段 `pub shell: Arc<SessionShellManager>`

- [x] **Step 1: 写失败测试**

`src/daemon/shell.rs` 新增测试模块：

```rust
#[cfg(test)]
mod manager_tests {
    use super::*;
    use crate::daemon::run_loop::SessionEventKind;
    use crate::daemon::state::DaemonState;
    use crate::state::AppState;
    use std::sync::Arc;
    use std::time::Duration;

    async fn test_state() -> (Arc<DaemonState>, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut settings = crate::config::Settings::default();
        settings.storage.working_dir = temp.path().to_path_buf();
        settings
            .integrations
            .codegraph
            .dismissed_paths
            .push(temp.path().to_path_buf());
        let app = AppState::with_paths(
            settings,
            crate::utils::AppPaths {
                config_dir: temp.path().join(".wgenty-code"),
            },
        );
        (Arc::new(DaemonState::new(app).await), temp)
    }

    /// 收集某个 session 的全部 shell_output 事件直到出现终态（exit_code 非空
    /// 或 cancelled），最多等 15s。返回 (事件列表, 终态事件)。
    async fn drain_until_terminal(
        rx: &mut tokio::sync::broadcast::Receiver<crate::daemon::run_loop::SessionEvent>,
        sid: &str,
        generation: u64,
    ) -> (Vec<crate::daemon::run_loop::SessionEvent>, crate::daemon::run_loop::SessionEvent) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let mut events = Vec::new();
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("timed out waiting for terminal shell_output")
                .expect("hub open");
            if ev.session_id != sid || ev.data["generation"].as_u64() != Some(generation) {
                continue;
            }
            let terminal = !ev.data["exit_code"].is_null() || ev.data["cancelled"] == true;
            events.push(ev.clone());
            if terminal {
                return (events, ev);
            }
        }
    }

    fn joined_chunks(events: &[crate::daemon::run_loop::SessionEvent]) -> String {
        events
            .iter()
            .map(|e| e.data["chunk"].as_str().unwrap_or(""))
            .collect()
    }

    /// 起始 cwd = effective_session_root（= working_dir），成功后采纳子目录，
    /// 下一条命令在子目录里执行；`cd ..` 回到根。覆盖 2.3 / 2.4 / 2.7「起始 cwd」。
    #[tokio::test]
    async fn cwd_is_carried_over_between_successful_commands() {
        let (state, temp) = test_state().await;
        let sid = "sess-cwd-carry";
        let mut rx = state.session_event_hub.subscribe();

        let gen = state
            .shell
            .run_command(&state, sid, "mkdir -p sub && cd sub && pwd")
            .await
            .expect("spawn");
        let (evs, terminal) = drain_until_terminal(&mut rx, sid, gen).await;
        assert_eq!(terminal.data["exit_code"], 0);
        let out = joined_chunks(&evs);
        assert!(
            out.contains("sub"),
            "first command must run at the session root and print the subdir: {out:?}"
        );
        assert!(!out.contains('\u{1}'), "sentinel must never reach clients: {out:?}");

        let gen2 = state.shell.run_command(&state, sid, "pwd").await.expect("spawn 2");
        let (evs2, terminal2) = drain_until_terminal(&mut rx, sid, gen2).await;
        assert_eq!(terminal2.data["exit_code"], 0);
        assert!(joined_chunks(&evs2).contains("sub"), "second command inherits the subdir");
        assert_eq!(state.shell.running_generations(sid), Vec::<u64>::new());

        let gen3 = state
            .shell
            .run_command(&state, sid, "cd .. && pwd")
            .await
            .expect("spawn 3");
        let (_, terminal3) = drain_until_terminal(&mut rx, sid, gen3).await;
        assert_eq!(terminal3.data["exit_code"], 0);
        let cwd = state.shell.current_cwd(sid).expect("state exists");
        assert_eq!(cwd.canonicalize().unwrap(), temp.path().canonicalize().unwrap());
    }

    /// 非 0 退出不采纳 cwd（即使命令 cd 到了子目录）。
    #[tokio::test]
    async fn non_zero_exit_keeps_previous_cwd() {
        let (state, temp) = test_state().await;
        let sid = "sess-cwd-nonzero";
        let mut rx = state.session_event_hub.subscribe();
        let gen = state
            .shell
            .run_command(&state, sid, "cd / && false")
            .await
            .expect("spawn");
        let (_, terminal) = drain_until_terminal(&mut rx, sid, gen).await;
        assert_eq!(terminal.data["exit_code"], 1);
        assert!(terminal.data["cwd_reset"].is_null());
        assert_eq!(
            state.shell.current_cwd(sid).unwrap().canonicalize().unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }

    /// 0 退出但越出工作根 → cwd 重置为工作根，终态事件带 cwd_reset。
    #[tokio::test]
    async fn escaping_root_on_success_resets_cwd_with_notice() {
        let (state, temp) = test_state().await;
        let sid = "sess-cwd-escape";
        let mut rx = state.session_event_hub.subscribe();
        let gen = state.shell.run_command(&state, sid, "cd / && pwd").await.expect("spawn");
        let (_, terminal) = drain_until_terminal(&mut rx, sid, gen).await;
        assert_eq!(terminal.data["exit_code"], 0);
        assert_eq!(terminal.data["cwd_reset"], temp.path().canonicalize().unwrap().to_string_lossy());
        assert_eq!(
            state.shell.current_cwd(sid).unwrap().canonicalize().unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }

    /// 两个 session 的 cwd 互不影响。
    #[tokio::test]
    async fn sessions_are_isolated() {
        let (state, temp) = test_state().await;
        let mut rx = state.session_event_hub.subscribe();
        let a = state.shell.run_command(&state, "iso-a", "mkdir -p a && cd a").await.unwrap();
        drain_until_terminal(&mut rx, "iso-a", a).await;
        let b = state.shell.run_command(&state, "iso-b", "true").await.unwrap();
        drain_until_terminal(&mut rx, "iso-b", b).await;
        assert_eq!(
            state.shell.current_cwd("iso-a").unwrap().canonicalize().unwrap(),
            temp.path().join("a").canonicalize().unwrap()
        );
        assert_eq!(
            state.shell.current_cwd("iso-b").unwrap().canonicalize().unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }

    /// cancel 精确终止一条命令，按「被中断」处理：终态事件 cancelled=true，
    /// exit_code 为 null，cwd 不变；另一条并行命令不受影响。覆盖 2.5。
    #[tokio::test]
    async fn cancel_marks_terminal_event_cancelled_and_keeps_cwd() {
        let (state, temp) = test_state().await;
        let sid = "sess-cancel";
        let mut rx = state.session_event_hub.subscribe();
        let long = state
            .shell
            .run_command(&state, sid, "cd / && sleep 30")
            .await
            .expect("spawn long");
        let quick = state.shell.run_command(&state, sid, "true").await.expect("spawn quick");
        drain_until_terminal(&mut rx, sid, quick).await;

        assert!(state.shell.cancel(sid, Some(long)), "cancel must find the running proc");
        let (_, terminal) = drain_until_terminal(&mut rx, sid, long).await;
        assert_eq!(terminal.data["cancelled"], true);
        assert!(terminal.data["exit_code"].is_null());
        assert_eq!(
            state.shell.current_cwd(sid).unwrap().canonicalize().unwrap(),
            temp.path().canonicalize().unwrap()
        );
        // 已结束/不存在的 generation：容错返回 false，不 panic
        assert!(!state.shell.cancel(sid, Some(9999)));
    }

    /// cleanup 终止全部运行中命令并移除状态；对不存在的 session 是 no-op。覆盖 2.6。
    #[tokio::test]
    async fn cleanup_kills_running_commands_and_drops_state() {
        let (state, _temp) = test_state().await;
        let sid = "sess-cleanup";
        let mut rx = state.session_event_hub.subscribe();
        let g1 = state.shell.run_command(&state, sid, "sleep 30").await.unwrap();
        let g2 = state.shell.run_command(&state, sid, "sleep 30").await.unwrap();
        assert_eq!(state.shell.running_generations(sid).len(), 2);

        state.shell.cleanup(sid).await;
        assert!(state.shell.current_cwd(sid).is_none());
        assert!(state.shell.running_generations(sid).is_empty());
        let (t1, _) = (drain_until_terminal(&mut rx, sid, g1).await.1, ());
        let t2 = drain_until_terminal(&mut rx, sid, g2).await.1;
        assert_eq!(t1.data["cancelled"], true);
        assert_eq!(t2.data["cancelled"], true);
        state.shell.cleanup("never-seen").await; // no-op, no panic
    }

    /// 惰性清理（2.7 / 设计 §4）：同一 session id 被重新绑定到另一个工作根
    /// （`/clear` 后复用或 worktree 重绑）时，下次 `!` 重置 cwd 到新根并
    /// 终止旧根下仍在运行的命令。
    #[tokio::test]
    async fn rebinding_session_to_new_root_resets_state_lazily() {
        let (state, temp) = test_state().await;
        let sid = "sess-rebind";
        let mut rx = state.session_event_hub.subscribe();
        let stale = state.shell.run_command(&state, sid, "sleep 30").await.unwrap();
        let g = state.shell.run_command(&state, sid, "mkdir -p a && cd a").await.unwrap();
        drain_until_terminal(&mut rx, sid, g).await;

        let other = temp.path().join("other-root");
        std::fs::create_dir_all(&other).unwrap();
        state.bind_session_worktree(sid, other.clone());
        let g2 = state.shell.run_command(&state, sid, "pwd").await.unwrap();
        let (_, terminal) = drain_until_terminal(&mut rx, sid, g2).await;
        assert_eq!(terminal.data["exit_code"], 0);
        assert!(state.shell.current_cwd(sid).unwrap().canonicalize().unwrap().starts_with(other.canonicalize().unwrap()));
        // 旧根下运行中的命令被终止
        let stale_terminal = drain_until_terminal(&mut rx, sid, stale).await.1;
        assert_eq!(stale_terminal.data["cancelled"], true);
    }
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib daemon::shell::manager_tests 2>&1 | tail -20`
Expected: 编译失败：`no struct named SessionShellManager` / `no field shell on DaemonState`。

- [x] **Step 3: 实现 manager 并挂载到 `DaemonState`**

`src/daemon/shell.rs` 在 `use` 区之后插入：

```rust
use crate::daemon::run_loop::{publish_session_event, SessionEventKind};
use crate::daemon::state::DaemonState;
use crate::sandbox::{EffectiveMode, SandboxManager};
use crate::tools::execution::session_manager::CommandSessionManager;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Poll cadence of the per-command reader loop.
const SHELL_READ_YIELD_MS: u64 = 150;

/// Per-session bang shell state. Created lazily on the first `!` and removed
/// by [`SessionShellManager::cleanup`]. Locks are std: every critical
/// section is a single map/path op and is never held across an `.await`.
struct ShellState {
    /// Working root the state was created for; a different root on the next
    /// `run_command` (session re-bound / reused after `/clear`) resets state.
    root: PathBuf,
    cwd: RwLock<PathBuf>,
    /// Monotonic per command; `fetch_add` returns the generation to use.
    generation: AtomicU64,
    /// generation → CommandSessionManager proc id.
    running: Mutex<HashMap<u64, u64>>,
}

/// Daemon-wide owner of per-session bang shell state. Holds no reference to
/// `DaemonState` (which owns this manager) to avoid an `Arc` cycle; callers
/// pass `&Arc<DaemonState>` per call and only the spawned reader keeps a
/// clone for its lifetime.
pub struct SessionShellManager {
    states: RwLock<HashMap<String, Arc<ShellState>>>,
    /// Mirrors `ToolRegistry::with_project_root` (`src/tools/mod.rs:223`):
    /// sandboxed so `!` honours the session's permission mode like the agent
    /// shell tools do. The policy's `workdir` is the spawn cwd.
    sessions: Arc<CommandSessionManager>,
    /// Generations for which `cancel` was requested; the reader marks the
    /// terminal event `cancelled: true` so clients render `^C`.
    cancelled: Mutex<HashSet<(String, u64)>>,
}

impl Default for SessionShellManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionShellManager {
    pub fn new() -> Self {
        Self {
            states: RwLock::new(HashMap::new()),
            sessions: Arc::new(
                CommandSessionManager::new()
                    .with_sandbox(Arc::new(SandboxManager::new())),
            ),
            cancelled: Mutex::new(HashSet::new()),
        }
    }

    /// Spawn `command` for `session_id` and return its generation. Streaming
    /// output is published as `shell_output` events from a detached reader
    /// task. Failures that happen before a process exists are published as a
    /// terminal event (`exit_code: -1`) so the user sees why, then returned
    /// as `Err` for the HTTP layer.
    pub async fn run_command(
        self: &Arc<Self>,
        state: &Arc<DaemonState>,
        session_id: &str,
        command: &str,
    ) -> Result<u64, String> {
        let root = state.effective_session_root(session_id).await;
        let shell_state = self.state_for(session_id, root.clone()).await;

        // Design §4: `$SHELL` problems are surfaced, never silently ignored.
        // The wrapper re-reads `$SHELL` inside `sh -c` (`exec "$SHELL"`), so
        // this pre-check only decides whether to refuse early with a clean
        // error; the value itself is not passed through.
        if let Err(message) = resolve_login_shell() {
            let generation = shell_state.generation.fetch_add(1, Ordering::Relaxed);
            publish_shell_output(
                state,
                session_id,
                generation,
                command,
                &format!("! shell unavailable: {message}"),
                Some(-1),
                false,
                None,
            );
            return Err(message);
        }

        let mode: EffectiveMode = state.effective_permission(session_id).await.effective_mode;
        let generation = shell_state.generation.fetch_add(1, Ordering::Relaxed);
        let cwd = shell_state.cwd.read().expect("shell cwd lock").clone();
        let wrapped = wrap_bang_command(command);

        // spawn 失败（典型：cwd 已被删除）→ 以工作根重试一次。
        let proc = match self
            .sessions
            .spawn(&wrapped, Some(cwd.clone()), mode)
            .await
        {
            Ok(proc) => proc,
            Err(first_err) => {
                tracing::warn!(
                    session_id,
                    cwd = %cwd.display(),
                    error = %first_err,
                    "bang shell spawn failed at cwd; retrying at the session root"
                );
                match self.sessions.spawn(&wrapped, Some(root.clone()), mode).await {
                    Ok(proc) => {
                        *shell_state.cwd.write().expect("shell cwd lock") = root.clone();
                        proc
                    }
                    Err(second_err) => {
                        publish_shell_output(
                            state,
                            session_id,
                            generation,
                            command,
                            &format!("! failed to start: {second_err}"),
                            Some(-1),
                            false,
                            None,
                        );
                        return Err(second_err.to_string());
                    }
                }
            }
        };
        shell_state
            .running
            .lock()
            .expect("shell running lock")
            .insert(generation, proc);

        tokio::spawn(read_shell_output(
            self.clone(),
            state.clone(),
            session_id.to_string(),
                shell_state,
            generation,
            command.to_string(),
            proc,
        ));
        Ok(generation)
    }

    /// Get-or-create the session's state; lazily reset it when the session's
    /// effective root changed (session reuse after `/clear`, worktree
    /// re-bind), killing anything still running under the old root.
    async fn state_for(&self, session_id: &str, root: PathBuf) -> Arc<ShellState> {
        let existing = self
            .states
            .read()
            .expect("shell states lock")
            .get(session_id)
            .cloned();
        if let Some(existing) = existing {
            if existing.root == root {
                return existing;
            }
            // Different root: tear the stale state down, then fall through
            // to create a fresh one below.
            self.kill_running(session_id, &existing).await;
            self.states
                .write()
                .expect("shell states lock")
                .remove(session_id);
        }
        let fresh = Arc::new(ShellState {
            root: root.clone(),
            cwd: RwLock::new(root),
            generation: AtomicU64::new(1),
            running: Mutex::new(HashMap::new()),
        });
        let mut map = self.states.write().expect("shell states lock");
        map.entry(session_id.to_string())
            .or_insert_with(|| fresh.clone())
            .clone()
    }

    /// Interrupt one command (`None` = the newest running generation).
    /// Returns true when a kill was delivered; a proc that already finished
    /// and was reaped by `read_incremental` yields false (nothing to do).
    pub fn cancel(&self, session_id: &str, generation: Option<u64>) -> bool {
        let Some(shell_state) = self
            .states
            .read()
            .expect("shell states lock")
            .get(session_id)
            .cloned()
        else {
            return false;
        };
        let (generation, proc) = {
            let running = shell_state.running.lock().expect("shell running lock");
            let Some(generation) = generation.or_else(|| running.keys().copied().max()) else {
                return false;
            };
            match running.get(&generation) {
                Some(proc) => (generation, *proc),
                None => return false,
            }
        };
        self.cancelled
            .lock()
            .expect("cancelled lock")
            .insert((session_id.to_string(), generation));
        match self.sessions.kill_session(proc) {
            Ok(_) => true,
            // read_incremental already reaped it: the command is done.
            Err(e) if e.code.as_deref() == Some("session_not_found") => false,
            Err(e) => {
                tracing::warn!(session_id, generation, error = %e, "bang shell kill failed");
                false
            }
        }
    }

    /// Running generations (ascending) — used by tests and debugging.
    pub fn running_generations(&self, session_id: &str) -> Vec<u64> {
        let Some(shell_state) = self
            .states
            .read()
            .expect("shell states lock")
            .get(session_id)
        else {
            return Vec::new();
        };
        let mut gens: Vec<u64> = shell_state
            .running
            .lock()
            .expect("shell running lock")
            .keys()
            .copied()
            .collect();
        gens.sort_unstable();
        gens
    }

    /// Current carried-over cwd for diagnostics/tests.
    pub fn current_cwd(&self, session_id: &str) -> Option<PathBuf> {
        self.states
            .read()
            .expect("shell states lock")
            .get(session_id)
            .map(|s| s.cwd.read().expect("shell cwd lock").clone())
    }

    /// Session deleted / archived: kill every running command and drop state.
    pub async fn cleanup(&self, session_id: &str) {
        let existing = self
            .states
            .write()
            .expect("shell states lock")
            .remove(session_id);
        if let Some(existing) = existing {
            self.kill_running(session_id, &existing).await;
        }
    }

    async fn kill_running(&self, session_id: &str, shell_state: &ShellState) {
        let procs: Vec<(u64, u64)> = shell_state
            .running
            .lock()
            .expect("shell running lock")
            .iter()
            .map(|(g, p)| (*g, *p))
            .collect();
        {
            let mut cancelled = self.cancelled.lock().expect("cancelled lock");
            for (generation, _) in &procs {
                cancelled.insert((session_id.to_string(), *generation));
            }
        }
        for (_, proc) in procs {
            // Tolerate session_not_found: read_incremental may have reaped it.
            if let Err(e) = self.sessions.kill_session(proc).await {
                if e.code.as_deref() != Some("session_not_found") {
                    tracing::warn!(session_id, proc, error = %e, "bang shell cleanup kill failed");
                }
            }
        }
    }
}

/// Build and publish one `shell_output` event. `command` is repeated on
/// every event so a client that missed the first one can still build its
/// block. `exit_code` is `Some` only on the terminal event; `cancelled` is
/// set there when the user interrupted the command.
#[allow(clippy::too_many_arguments)]
fn publish_shell_output(
    state: &DaemonState,
    session_id: &str,
    generation: u64,
    command: &str,
    chunk: &str,
    exit_code: Option<i32>,
    cancelled: bool,
    cwd_reset: Option<&Path>,
) {
    publish_session_event(
        state,
        session_id,
        SessionEventKind::ShellOutput,
        serde_json::json!({
            "generation": generation,
            "command": command,
            "chunk": chunk,
            "exit_code": exit_code,
            "cancelled": cancelled,
            "cwd_reset": cwd_reset.map(|p| p.to_string_lossy().to_string()),
        }),
    );
}

/// Reader loop for one command. Streams stdout (minus any held-back
/// sentinel tail) and stderr as they arrive; on finish strips the sentinel,
/// applies the three cwd rules, and publishes the terminal event.
///
/// `read_incremental(…, max_output_chars = 0)`: a non-zero cap would inject
/// a "truncated" notice into the stream. The sentinel is parsed from
/// `chunk.stdout` only — `chunk.combined` joins stderr with `\n` and would
/// corrupt it.
async fn read_shell_output(
    manager: Arc<SessionShellManager>,
    state: Arc<DaemonState>,
    session_id: String,
    shell_state: Arc<ShellState>,
    generation: u64,
    command: String,
    proc: u64,
) {
    let mut published_stdout_len: usize = 0;
    let mut stdout_acc = String::new();
    let mut first = true;

    loop {
        let chunk = match manager
            .sessions
            .read_incremental(proc, SHELL_READ_YIELD_MS, 0)
            .await
        {
            Ok(chunk) => chunk,
            Err(e) => {
                // Process vanished under us (reaped): treat as a failed
                // start so the client block closes instead of hanging.
                tracing::warn!(session_id, generation, error = %e, "bang shell read failed");
                finish_shell_command(
                    &manager,
                    &state,
                    &session_id,
                    &shell_state,
                    generation,
                    &command,
                    "",
                    Some(-1),
                    false,
                    None,
                );
                return;
            }
        };

        stdout_acc.push_str(&chunk.stdout);
        let hold = sentinel_holdback_len(&stdout_acc);
        let safe_end = stdout_acc.len() - hold;
        let mut text: String = if safe_end > published_stdout_len {
            let s = stdout_acc[published_stdout_len..safe_end].to_string();
            published_stdout_len = safe_end;
            s
        } else {
            String::new()
        };
        if !chunk.stderr.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&chunk.stderr);
        }
        if first || !text.is_empty() {
            // 首事件即使为空也发布：客户端据此立刻以 command 建块。
            publish_shell_output(
                &state,
                &session_id,
                generation,
                &command,
                &text,
                None,
                false,
                None,
            );
            first = false;
        }

        if chunk.finished {
            let cancelled = {
                let mut set = manager.cancelled.lock().expect("cancelled lock");
                set.remove(&(session_id.clone(), generation))
            };
            #[cfg(not(windows))]
            let (body, end_cwd) = split_cwd_sentinel(&stdout_acc);
            #[cfg(windows)]
            let (body, end_cwd) = (stdout_acc.clone(), None);
            // 终态事件携带尚未发布的 stdout 尾部（sentinel 已剥离）。
            let tail = if body.len() > published_stdout_len {
                body[published_stdout_len..].to_string()
            } else {
                String::new()
            };
            finish_shell_command(
                &manager,
                &state,
                &session_id,
                &shell_state,
                generation,
                &command,
                &tail,
                chunk.exit_code,
                cancelled,
                end_cwd,
            );
            return;
        }
    }
}

/// Publish the terminal event, apply the cwd decision and forget the proc.
#[allow(clippy::too_many_arguments)]
fn finish_shell_command(
    manager: &Arc<SessionShellManager>,
    state: &Arc<DaemonState>,
    session_id: &str,
    shell_state: &Arc<ShellState>,
    generation: u64,
    command: &str,
    tail: &str,
    exit_code: Option<i32>,
    cancelled: bool,
    end_cwd: Option<PathBuf>,
) {
    shell_state
        .running
        .lock()
        .expect("shell running lock")
        .remove(&generation);
    let cwd_reset = match decide_cwd(exit_code, cancelled, end_cwd, &shell_state.root) {
        CwdDecision::Keep => None,
        CwdDecision::Adopt(path) => {
            *shell_state.cwd.write().expect("shell cwd lock") = path;
            None
        }
        CwdDecision::Reset(root) => {
            *shell_state.cwd.write().expect("shell cwd lock") = root.clone();
            Some(root)
        }
    };
    publish_shell_output(
        state,
        session_id,
        generation,
        command,
        tail,
        exit_code,
        cancelled,
        cwd_reset.as_deref(),
    );
    let _ = manager;
}
```

`src/daemon/state.rs`：`DaemonState` 结构体中 `pub session_event_hub: ...` 字段之后新增

```rust
    /// Daemon-owned `! <command>` bang shell state (per-session cwd /
    /// generation / running procs). Owns its own sandboxed
    /// `CommandSessionManager`; holds no back-reference to `self`.
    pub shell: Arc<crate::daemon::shell::SessionShellManager>,
```

`new()` 构造体里 `session_buffers: ...` 之后新增

```rust
            shell: Arc::new(crate::daemon::shell::SessionShellManager::new()),
```

`src/daemon/handlers/sessions.rs` `delete_session` 开头（`let mgr = match ...` 之前）：

```rust
    // 终止该 session 下所有运行中的 `!` 命令并释放 shell 状态（cwd/generation）。
    state.shell.cleanup(&id).await;
```

`src/daemon/session_admin.rs` `set_archived`：`if body.archived { ... }` 分支改为

```rust
    if body.archived {
        // 归档即不再可见：终止运行中的 `!` 命令并释放 shell 状态。
        state.shell.cleanup(&id).await;
        mgr.archive(&id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    } else {
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib daemon::shell 2>&1 | tail -30 && cargo clippy -p wgenty-code --all-targets -- -D warnings 2>&1 | tail -5`
Expected: `manager_tests` 7 个 + `pure_tests` 全部 PASS；clippy 零 warning。注意：`manager_tests` 会真实 spawn 子进程（`sleep`/`mkdir`/`cd`），依赖 `$SHELL` 已设置——若测试环境无 `$SHELL`，`resolve_login_shell` 会按设计报错导致 spawn 用例失败；在 CI 配置里设置 `SHELL=/bin/sh`，**不要**在实现里加回退。

- [x] **Step 5: Commit**

```bash
git add src/daemon/shell.rs src/daemon/state.rs src/daemon/handlers/sessions.rs src/daemon/session_admin.rs
git commit -m "feat(daemon): add SessionShellManager with streaming reader, cwd carry-over, cancel and cleanup"
```

---

### Task 4: HTTP 路由 `POST /sessions/:id/shell` + `/shell/cancel` + 契约测试（覆盖 3.1 / 3.2 / 3.3）

- [x] Task 4 complete: HTTP 路由 + 契约测试（双审查通过，commit d7362b70）

**Files:**
- Modify: `src/daemon/shell.rs`（文件末尾追加 handler + DTO）
- Modify: `src/daemon/routes.rs`（`/api/v1/sessions/:id/events` 路由 277 行之后）
- Modify: `src/daemon/handlers/tests.rs`（文件末尾新增测试模块）

**Interfaces:**
- Consumes: Task 3 `state.shell.run_command(&state, &id, &cmd).await -> Result<u64, String>`、`state.shell.cancel(&id, Option<u64>) -> bool`；Task 1 事件载荷。
- Produces:
  - `POST /api/v1/sessions/:id/shell` body `{"command": string}` → `200 {"generation": u64}`；空命令/缺字段 → `400`；启动失败 → `500` 文本为错误信息（错误本身也已作为 `shell_output` 事件发布）
  - `POST /api/v1/sessions/:id/shell/cancel` body 可选 `{"generation": u64}` → `204`（无论是否命中运行中命令；幂等）
  - `pub(crate) struct ShellRunRequest { pub command: String }`、`pub(crate) struct ShellRunResponse { pub generation: u64 }`、`pub(crate) struct ShellCancelRequest { pub generation: Option<u64> }`

- [x] **Step 1: 写失败测试**

`src/daemon/handlers/tests.rs` 末尾新增：

```rust
// ── Bang shell endpoints (persistent-bang-shell Task 4) ───────────────────

/// 搭建带 token 鉴权的完整 router；返回 (base_url, client-with-auth)。
async fn shell_test_server(
) -> (String, reqwest::Client, Arc<DaemonState>, tempfile::TempDir) {
    let (state, temp) = test_app_state_default().await;
    let state = Arc::new(state);
    let (health, protected) =
        crate::daemon::routes::create_routers(state.clone(), "shell-token".to_string());
    let app = health.merge(protected);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "authorization",
        reqwest::header::HeaderValue::from_str("Bearer shell-token").unwrap(),
    );
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();
    (format!("http://{addr}"), client, state, temp)
}

/// 读取一行 SSE `data:` 载荷为 SessionEvent（跳过 keep-alive 空行）。
async fn next_session_event(
    body: &mut reqwest::Response,
) -> crate::daemon::run_loop::SessionEvent {
    let bytes = body.chunk().await.unwrap().unwrap();
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        if let Some(json) = line.strip_prefix("data:") {
            if let Ok(ev) = serde_json::from_str(json.trim()) {
                return ev;
            }
        }
    }
    panic!("no session event in SSE chunk: {text:?}");
}

#[tokio::test]
async fn shell_endpoints_require_bearer_auth() {
    let (base, _authed, _state, _temp) = shell_test_server().await;
    let anon = reqwest::Client::new();
    let resp = anon
        .post(format!("{base}/api/v1/sessions/s1/shell"))
        .json(&serde_json::json!({ "command": "true" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = anon
        .post(format!("{base}/api/v1/sessions/s1/shell/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn shell_endpoint_rejects_empty_command() {
    let (base, client, _state, _temp) = shell_test_server().await;
    let resp = client
        .post(format!("{base}/api/v1/sessions/s1/shell"))
        .json(&serde_json::json!({ "command": "   " }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = client
        .post(format!("{base}/api/v1/sessions/s1/shell"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// SSE 可订阅 shell_output；`after=N` 重放包含它；两条并行命令 generation 不串。
#[tokio::test]
async fn shell_output_streams_over_sse_replays_and_keeps_generations_apart() {
    let (base, client, state, _temp) = shell_test_server().await;
    let sid = "shell-sse";

    // 先订阅（live），再发起两条命令。
    let mut sse = client
        .get(format!("{base}/api/v1/sessions/{sid}/events"))
        .send()
        .await
        .unwrap();
    assert_eq!(sse.status(), StatusCode::OK);

    let g1: serde_json::Value = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell"))
        .json(&serde_json::json!({ "command": "sleep 20" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let g2: serde_json::Value = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell"))
        .json(&serde_json::json!({ "command": "echo two" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (g1, g2) = (g1["generation"].as_u64().unwrap(), g2["generation"].as_u64().unwrap());
    assert_ne!(g1, g2, "each command gets its own generation");
    assert_eq!(g2, g1 + 1, "generations are monotonic");

    // 收集事件直到 g2 终态；校验 kind 与 generation 归属。
    let mut seen_g2_terminal = false;
    let mut first_g1_seq = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut by_gen: HashMap<u64, Vec<serde_json::Value>> = HashMap::new();
    while !seen_g2_terminal {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for g2 terminal");
        let ev = tokio::time::timeout_at(deadline, next_session_event(&mut sse))
            .await
            .unwrap();
        if ev.session_id != sid {
            continue;
        }
        assert_eq!(ev.kind, crate::daemon::run_loop::SessionEventKind::ShellOutput);
        assert_eq!(ev.run_id, "");
        let generation = ev.data["generation"].as_u64().unwrap();
        assert!(generation == g1 || generation == g2, "no cross-talk: {generation}");
        assert!(ev.data["command"].is_string(), "command is repeated on every event");
        if generation == g1 && first_g1_seq.is_none() {
            first_g1_seq = Some(ev.seq);
        }
        if generation == g2 && !ev.data["exit_code"].is_null() {
            seen_g2_terminal = true;
            assert_eq!(ev.data["exit_code"], 0);
        }
        by_gen.entry(generation).or_default().push(ev.data);
    }
    let g2_text: String = by_gen[&g2]
        .iter()
        .map(|d| d["chunk"].as_str().unwrap_or(""))
        .collect();
    assert!(g2_text.contains("two"), "g2 output: {g2_text:?}");
    assert!(!g2_text.contains('\u{1}'), "sentinel never reaches the client");

    // after=N 重放：从 g1 首事件之前重放，必须包含 g1 的事件。
    let after = first_g1_seq.unwrap() - 1;
    let mut replay = client
        .get(format!(
            "{base}/api/v1/sessions/{sid}/events?after={after}"
        ))
        .send()
        .await
        .unwrap();
    let ev = next_session_event(&mut replay).await;
    assert_eq!(ev.session_id, sid);
    assert_eq!(ev.kind, crate::daemon::run_loop::SessionEventKind::ShellOutput);
    assert_eq!(ev.data["generation"].as_u64().unwrap(), g1);

    // cancel 幂等：命中返回 204，再取消同 generation 仍 204。
    let resp = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell/cancel"))
        .json(&serde_json::json!({ "generation": g1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = client
        .post(format!("{base}/api/v1/sessions/{sid}/shell/cancel"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(state.shell.running_generations(sid).is_empty(), "g1 was cancelled, g2 finished");
}
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib shell_ 2>&1 | tail -20`
Expected: 4 个新测试失败：鉴权测试因路由不存在返回 `404`（非 `401`）；其余因 `404` 导致断言失败。

- [x] **Step 3: 实现 handler 与路由**

`src/daemon/shell.rs` 末尾追加：

```rust
// ── HTTP handlers ──────────────────────────────────────────────────────────

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(crate) struct ShellRunRequest {
    #[serde(default)]
    pub command: String,
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct ShellRunResponse {
    pub generation: u64,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ShellCancelRequest {
    #[serde(default)]
    pub generation: Option<u64>,
}

/// `POST /api/v1/sessions/:id/shell` — run one `!` command. The session
/// need not exist yet (the TUI mints ids locally and the daemon learns them
/// on first save); an unknown session simply runs at the main working root.
pub(crate) async fn post_shell_command(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    Json(body): Json<ShellRunRequest>,
) -> Response {
    let command = body.command.trim();
    if command.is_empty() {
        return (StatusCode::BAD_REQUEST, "command must not be empty").into_response();
    }
    match state.shell.run_command(&state, &id, command).await {
        Ok(generation) => Json(ShellRunResponse { generation }).into_response(),
        // The failure reason was already published as a terminal
        // `shell_output` so the user sees it in the chat; mirror it here.
        Err(message) => (StatusCode::INTERNAL_SERVER_ERROR, message).into_response(),
    }
}

/// `POST /api/v1/sessions/:id/shell/cancel` — interrupt one command (or the
/// newest when `generation` is omitted). Idempotent: 204 either way.
pub(crate) async fn post_shell_cancel(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<String>,
    body: Option<Json<ShellCancelRequest>>,
) -> StatusCode {
    let generation = body.and_then(|Json(b)| b.generation);
    state.shell.cancel(&id, generation);
    StatusCode::NO_CONTENT
}
```

`src/daemon/routes.rs` 在 `"/api/v1/sessions/:id/events"` 路由之后追加：

```rust
        // Daemon-owned `!` bang shell: run / cancel (streaming output and cwd
        // carry-over arrive on the session events stream above).
        .route(
            "/api/v1/sessions/:id/shell",
            post(crate::daemon::shell::post_shell_command),
        )
        .route(
            "/api/v1/sessions/:id/shell/cancel",
            post(crate::daemon::shell::post_shell_cancel),
        )
```

（若 `routes.rs` 顶部已 `use crate::daemon::{...}` 形成统一导入，则把 `shell` 加入该列表并用 `shell::post_shell_command`。）

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib shell_ 2>&1 | tail -25 && cargo clippy -p wgenty-code --all-targets -- -D warnings 2>&1 | tail -5`
Expected: 4 个新测试 PASS；clippy 零 warning。若 `next_session_event` 因 SSE 分块把 `data:` 行切断而 panic，改为累积缓冲直到出现 `\n\n` 再解析（与 `tests.rs` 中既有 SSE 测试的读取方式保持一致）。

- [x] **Step 5: Commit**

```bash
git add src/daemon/shell.rs src/daemon/routes.rs src/daemon/handlers/tests.rs
git commit -m "feat(daemon): add POST /sessions/:id/shell and /shell/cancel endpoints with contract tests"
```

---

### Task 5: TUI client + `AppEvent::ShellOutput` + `server_side` 映射（覆盖 4.1 / 4.2 / 4.3）

- [x] Task 5 complete: TUI client + AppEvent::ShellOutput + server_side 映射（双审查通过，commit 4dd9d6f0）

**Files:**
- Modify: `src/tui/client.rs`（`cancel_run` 770 行附近追加两个方法；DTO 放在文件内既有 `pub struct *Dto` 区域）
- Modify: `src/tui/app/types.rs`（`AppEvent` 枚举 `BackgroundTaskCompleted` 之后）
- Modify: `src/tui/util.rs`（`agent_phase_from_event` 733 行，「Events that don't change phase」组 778 行）
- Modify: `src/tui/app/server_side.rs`（替换 Task 1 的占位 arm；测试模块 `ev()` 辅助 1043 行附近追加用例）

**Interfaces:**
- Consumes: Task 4 端点契约；`DaemonClient::send_with_auth_retry` / `http_tools()` / `urlencode`（`client.rs:272/274`）。
- Produces:
  - `#[derive(Debug, Clone, serde::Deserialize)] pub struct ShellRunResponseDto { pub generation: u64 }`（`client.rs`）
  - `pub async fn post_shell_command(&self, session_id: &str, command: &str) -> anyhow::Result<u64>`
  - `pub async fn post_shell_cancel(&self, session_id: &str, generation: Option<u64>) -> anyhow::Result<()>`
  - `AppEvent::ShellOutput { generation: u64, command: String, chunk: String, exit_code: Option<i32>, cancelled: bool, cwd_reset: Option<String> }`
  - `server_side.rs`：`SessionEventKind::ShellOutput` → `vec![AppEvent::ShellOutput { .. }]`（载荷字段缺失时取默认：`chunk` 缺失为空串、`exit_code`/`cwd_reset` 为 None、`cancelled` 为 false；`generation` 缺失或非数字 → `Vec::new()`）

- [x] **Step 1: 写失败测试**

`src/tui/app/server_side.rs` 测试模块追加：

```rust
    #[test]
    fn shell_output_maps_to_app_event_with_full_payload() {
        let ev = ev(
            11,
            SessionEventKind::ShellOutput,
            serde_json::json!({
                "generation": 7,
                "command": "ls -la",
                "chunk": "total 0\n",
                "exit_code": null,
                "cancelled": false,
                "cwd_reset": null
            }),
        );
        let out = session_event_to_app_events(ev);
        assert_eq!(out.len(), 1);
        match &out[0] {
            AppEvent::ShellOutput {
                generation,
                command,
                chunk,
                exit_code,
                cancelled,
                cwd_reset,
            } => {
                assert_eq!(*generation, 7);
                assert_eq!(command, "ls -la");
                assert_eq!(chunk, "total 0\n");
                assert_eq!(*exit_code, None);
                assert!(!*cancelled);
                assert!(cwd_reset.is_none());
            }
            other => panic!("expected ShellOutput, got {other:?}"),
        }
    }

    #[test]
    fn shell_output_terminal_event_parses_exit_cancel_and_cwd_reset() {
        let ev = ev(
            12,
            SessionEventKind::ShellOutput,
            serde_json::json!({
                "generation": 8,
                "command": "cd /",
                "chunk": "",
                "exit_code": 0,
                "cancelled": false,
                "cwd_reset": "/work/root"
            }),
        );
        match session_event_to_app_events(ev).pop().unwrap() {
            AppEvent::ShellOutput {
                exit_code,
                cwd_reset,
                ..
            } => {
                assert_eq!(exit_code, Some(0));
                assert_eq!(cwd_reset.as_deref(), Some("/work/root"));
            }
            other => panic!("expected ShellOutput, got {other:?}"),
        }

        let ev = ev(
            13,
            SessionEventKind::ShellOutput,
            serde_json::json!({
                "generation": 9,
                "command": "sleep 30",
                "chunk": "",
                "exit_code": null,
                "cancelled": true,
                "cwd_reset": null
            }),
        );
        match session_event_to_app_events(ev).pop().unwrap() {
            AppEvent::ShellOutput {
                cancelled,
                exit_code,
                ..
            } => {
                assert!(cancelled);
                assert_eq!(exit_code, None);
            }
            other => panic!("expected ShellOutput, got {other:?}"),
        }
    }

    #[test]
    fn shell_output_without_generation_is_dropped() {
        let ev = ev(
            14,
            SessionEventKind::ShellOutput,
            serde_json::json!({ "command": "x", "chunk": "y" }),
        );
        assert!(session_event_to_app_events(ev).is_empty());
    }
```

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib tui::app::server_side::tests::shell_output 2>&1 | tail -20`
Expected: 编译失败：`no variant ShellOutput found for AppEvent`。

- [x] **Step 3: 实现 DTO / client 方法 / AppEvent / 映射 / phase 归组**

`src/tui/client.rs`（DTO 区）：

```rust
/// `POST /sessions/:id/shell` response (persistent-bang-shell).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ShellRunResponseDto {
    pub generation: u64,
}
```

`cancel_run` 之后：

```rust
    /// `POST /sessions/:id/shell` — run one `!` command on the daemon
    /// (streaming output arrives on the session events stream). Returns the
    /// generation the `shell_output` events are keyed by.
    pub async fn post_shell_command(&self, session_id: &str, command: &str) -> anyhow::Result<u64> {
        let encoded = urlencode(session_id);
        let url = format!("{}/api/v1/sessions/{}/shell", self.base_url, encoded);
        let resp = self
            .send_with_auth_retry(|c| {
                c.http_tools()
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .json(&serde_json::json!({ "command": command }))
            })
            .await?
            .error_for_status()
            .context("post shell command")?;
        let dto: ShellRunResponseDto = resp.json().await.context("decode shell run response")?;
        Ok(dto.generation)
    }

    /// `POST /sessions/:id/shell/cancel` — interrupt one bang command
    /// (`None` = the newest running one). Idempotent on the daemon side.
    pub async fn post_shell_cancel(
        &self,
        session_id: &str,
        generation: Option<u64>,
    ) -> anyhow::Result<()> {
        let encoded = urlencode(session_id);
        let url = format!("{}/api/v1/sessions/{}/shell/cancel", self.base_url, encoded);
        self.send_with_auth_retry(|c| {
            c.http_tools()
                .post(&url)
                .header("Content-Type", "application/json")
                .json(&serde_json::json!({ "generation": generation }))
        })
        .await?
        .error_for_status()
        .context("cancel shell command")?;
        Ok(())
    }
```

`src/tui/app/types.rs` `AppEvent`（`BackgroundTaskCompleted(...)` 之后）：

```rust
    /// Daemon-owned `!` bang shell output (server-side persistent shell).
    /// Keyed by `generation`: the first event for a generation builds the
    /// block, later ones append `chunk`; the terminal event carries
    /// `exit_code` (None when killed by signal) and/or `cancelled`, plus an
    /// optional `cwd_reset` notice. `command` is repeated on every event.
    ShellOutput {
        generation: u64,
        command: String,
        chunk: String,
        exit_code: Option<i32>,
        cancelled: bool,
        cwd_reset: Option<String>,
    },
```

`src/tui/util.rs` 「Events that don't change phase」组追加一个 arm：

```rust
        | AppEvent::ShellOutput { .. }
```

`src/tui/app/server_side.rs` 替换 Task 1 占位 arm：

```rust
        // Daemon-owned bang shell stream: keyed by generation so the client
        // builds one block per command. Missing `generation` (malformed
        // payload) is dropped rather than rendered as garbage.
        SessionEventKind::ShellOutput => ev
            .data
            .get("generation")
            .and_then(serde_json::Value::as_u64)
            .map(|generation| {
                let str_field = |key: &str| {
                    ev.data
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string()
                };
                vec![AppEvent::ShellOutput {
                    generation,
                    command: str_field("command"),
                    chunk: str_field("chunk"),
                    exit_code: ev.data.get("exit_code").and_then(serde_json::Value::as_i64).map(|c| c as i32),
                    cancelled: ev
                        .data
                        .get("cancelled")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                    cwd_reset: ev
                        .data
                        .get("cwd_reset")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                }]
            })
            .unwrap_or_default(),
```

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib tui::app::server_side 2>&1 | tail -15 && cargo clippy -p wgenty-code --all-targets -- -D warnings 2>&1 | tail -5`
Expected: 3 个新测试 PASS，既有 server_side 测试不回归；clippy 零 warning。若其他 `match AppEvent` 处因穷举报错，按编译器提示补 `AppEvent::ShellOutput { .. }` 无操作 arm（Task 6 会在 `event.rs` 写真实处理；`util.rs` 已在 Step 3 处理）。

- [x] **Step 5: Commit**

```bash
git add src/tui/client.rs src/tui/app/types.rs src/tui/util.rs src/tui/app/server_side.rs
git commit -m "feat(tui): add shell client calls, AppEvent::ShellOutput and server-side mapping"
```

---

### Task 6: TUI 接入：`!` 分发 / 建块渲染 / ESC 中断 / 清理（覆盖 4.4 / 4.5 / 4.6 / 4.7 / 4.8）

- [x] Task 6 complete: TUI 接入（! 分发 / 建块 / ESC / 清理）（round1 修复后双审通过，commits 54ea6bd4 + e1ae29ef）

**Files:**
- Modify: `src/tui/app/mod.rs`（`App` 结构体 `tool_run_expanded` 96 行之后新增字段；`new()` 构造处 `server_side_loop: false` 469 行附近新增初始化；`/clear` 清理点）
- Modify: `src/tui/app/input.rs`（bang 分支 25-40 行；删除 446-482 行 `run_bang_command`、484 行常量、510-541 行 `format_bang_output`；删除测试 814-875 行 `shell_output` 辅助与 5 个 `format_bang_output_*` 测试；新增 `start_bang_command` 与测试）
- Modify: `src/tui/app/event.rs`（`SystemNotice` 分支 1278 行附近新增 `ShellOutput` 分支；测试模块新增用例）
- Modify: `src/tui/app/event_key.rs`（ESC 处理 561 行之后；Ctrl+L 清屏 592 行附近）

**Interfaces:**
- Consumes: Task 5 `DaemonClient::post_shell_command/post_shell_cancel`、`AppEvent::ShellOutput`；既有 `App::respawn_session_event_reader(&mut self, ready: Option<oneshot::Sender<()>>)`（`mod.rs:546`，私有但 `input.rs` 为子模块可访问）、`App::push_system_message`、`App::has_running_turn`、`committed_messages: Vec<UIMessage>`、`UIMessage { role, content, tool_name, tool_args, content_collapsed, tool_collapsed, tool_running, diff_data, tool_metadata }`。
- Produces:
  - `App.shell_blocks: HashMap<u64, ShellBlock>`，`pub struct ShellBlock { pub msg_index: usize, pub done: bool }`
  - `pub(super) fn start_bang_command(&mut self, command: String)`（input.rs）
  - `pub(super) fn latest_running_shell_generation(&self) -> Option<u64>` 与 `pub(super) fn cancel_shell_block(&mut self, generation: u64)`（event.rs）
  - `pub(super) fn clear_shell_blocks(&mut self)`

- [x] **Step 1: 写失败测试（event.rs 建块逻辑）**

`src/tui/app/event.rs` 测试模块追加：

```rust
    fn shell_ev(gen: u64, command: &str, chunk: &str) -> AppEvent {
        AppEvent::ShellOutput {
            generation: gen,
            command: command.to_string(),
            chunk: chunk.to_string(),
            exit_code: None,
            cancelled: false,
            cwd_reset: None,
        }
    }

    fn shell_done(
        gen: u64,
        command: &str,
        exit_code: Option<i32>,
        cancelled: bool,
        cwd_reset: Option<&str>,
    ) -> AppEvent {
        AppEvent::ShellOutput {
            generation: gen,
            command: command.to_string(),
            chunk: String::new(),
            exit_code,
            cancelled,
            cwd_reset: cwd_reset.map(str::to_string),
        }
    }

    fn system_contents(app: &App) -> Vec<String> {
        app.committed_messages
            .iter()
            .filter(|m| m.role == MessageRole::System)
            .map(|m| m.content.clone())
            .collect()
    }

    #[tokio::test]
    async fn shell_output_builds_one_block_per_generation_and_appends_chunks() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(1, "ls", "a\n")).await;
        app.handle_event(shell_ev(1, "ls", "b\n")).await;
        app.handle_event(shell_ev(2, "pwd", "/x\n")).await; // 并行命令，独立块
        app.handle_event(shell_ev(1, "ls", "c\n")).await;

        let msgs = &app.committed_messages[base..];
        assert_eq!(msgs.len(), 2, "one block per generation");
        assert_eq!(msgs[0].role, MessageRole::System);
        assert_eq!(msgs[0].content, "$ ls\na\nb\nc\n");
        assert_eq!(msgs[1].content, "$ pwd\n/x\n");
        assert!(!app.has_running_turn(), "bang output never marks a turn running");
    }

    #[tokio::test]
    async fn shell_output_terminal_appends_exit_line_and_ignores_later_events() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(3, "false", "")).await;
        app.handle_event(shell_done(3, "false", Some(1), false, None)).await;
        app.handle_event(shell_ev(3, "false", "late\n")).await; // 完成后忽略
        app.handle_event(shell_done(3, "false", Some(1), false, None)).await;

        assert_eq!(app.committed_messages[base].content, "$ false\n[exit code 1]");
        assert_eq!(app.committed_messages.len(), base + 1);
    }

    #[tokio::test]
    async fn shell_output_cancelled_renders_ctrl_c_and_cwd_reset_notice() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(4, "sleep 9", "")).await;
        app.handle_event(shell_done(4, "sleep 9", None, true, None)).await;
        assert_eq!(app.committed_messages[base].content, "$ sleep 9\n^C");

        app.handle_event(shell_ev(5, "cd /", "")).await;
        app.handle_event(shell_done(5, "cd /", Some(0), false, Some("/root"))).await;
        assert_eq!(
            app.committed_messages[base + 1].content,
            "$ cd /\n[exit code 0]\nShell cwd was reset to /root"
        );
    }

    #[tokio::test]
    async fn shell_output_signal_death_renders_terminated_line() {
        let mut app = build_app();
        let base = app.committed_messages.len();
        app.handle_event(shell_ev(6, "kill -9 $$", "")).await;
        app.handle_event(shell_done(6, "kill -9 $$", None, false, None)).await;
        assert_eq!(
            app.committed_messages[base].content,
            "$ kill -9 $$\n[terminated by signal]"
        );
    }

    #[tokio::test]
    async fn esc_cancels_running_shell_block_without_active_turn() {
        let mut app = build_app();
        app.handle_event(shell_ev(7, "sleep 30", "")).await;
        assert_eq!(app.latest_running_shell_generation(), Some(7));
        assert!(!app.has_running_turn());

        app.handle_key_event(KeyCode::Esc.into());
        assert_eq!(app.latest_running_shell_generation(), None);
        assert_eq!(app.committed_messages.last().unwrap().content, "$ sleep 30\n^C");
    }

    #[tokio::test]
    async fn clear_shell_blocks_drops_blocks_without_touching_messages() {
        let mut app = build_app();
        app.handle_event(shell_ev(8, "sleep 30", "")).await;
        app.clear_shell_blocks();
        assert!(app.latest_running_shell_generation().is_none());
        // 清理后再来同 gen 事件：建新块（索引已失效，不能写坏旧消息）
        app.handle_event(shell_ev(8, "sleep 30", "x\n")).await;
        assert!(app.committed_messages.iter().any(|m| m.content == "$ sleep 30\nx\n"));
    }
```

（`MessageRole`、`KeyCode` 需在测试模块 `use` 中可见；`build_app()` 已存在于 `event.rs` 测试模块 1575 行。）

- [x] **Step 2: 运行测试确认失败**

Run: `cargo test -p wgenty-code --lib tui::app::event::tests::shell_output tui::app::event::tests::esc_cancels tui::app::event::tests::clear_shell 2>&1 | tail -20`
Expected: 编译失败：`no method shell_blocks` / `latest_running_shell_generation` / `clear_shell_blocks`。

- [x] **Step 3: 实现字段、建块、分发、ESC、清理**

`src/tui/app/mod.rs` `App` 结构体（`tool_run_expanded` 之后）：

```rust
    /// Live `!` bang shell blocks (daemon-owned persistent shell), keyed by
    /// the daemon's generation: which `committed_messages` index renders the
    /// block and whether it is finished (later events for a finished
    /// generation are ignored). Cleared whenever `committed_messages` is
    /// cleared (`/clear`, Ctrl+L) so indices never go stale.
    pub shell_blocks: HashMap<u64, ShellBlock>,
```

同文件 `types.rs` 或 `mod.rs` 顶层定义：

```rust
/// Bookkeeping for one rendered bang shell block (see `App::shell_blocks`).
#[derive(Debug, Clone)]
pub struct ShellBlock {
    pub msg_index: usize,
    pub done: bool,
}
```

`App::new()` 构造体中 `server_side_loop: false,` 之后加 `shell_blocks: HashMap::new(),`。

`src/tui/app/event.rs` 在 `AppEvent::SystemNotice(notice) => { ... }` 分支之后新增：

```rust
            AppEvent::ShellOutput {
                generation,
                command,
                chunk,
                exit_code,
                cancelled,
                cwd_reset,
            } => {
                // 终态：exit_code 有值（含 -1 启动失败）或被中断。
                let terminal = exit_code.is_some() || cancelled;
                let mut line = String::new();
                if terminal {
                    if cancelled {
                        line.push_str("\n^C");
                    } else {
                        match exit_code {
                            Some(code) => line.push_str(&format!("\n[exit code {code}]")),
                            None => line.push_str("\n[terminated by signal]"),
                        }
                    }
                    if let Some(root) = cwd_reset {
                        line.push_str(&format!("\nShell cwd was reset to {root}"));
                    }
                }
                match self.shell_blocks.get_mut(&generation) {
                    Some(block) if block.done => {}
                    Some(block) => {
                        if let Some(msg) = self.committed_messages.get_mut(block.msg_index) {
                            msg.content.push_str(&chunk);
                            msg.content.push_str(&line);
                        }
                        block.done = terminal;
                    }
                    None => {
                        // 首个事件：以 `$ command` 建块（System 消息）。
                        let mut content = format!("$ {command}");
                        if !chunk.is_empty() {
                            content.push('\n');
                            content.push_str(&chunk);
                        }
                        content.push_str(&line);
                        self.committed_messages.push(UIMessage {
                            role: MessageRole::System,
                            content,
                            tool_name: None,
                            tool_args: None,
                            content_collapsed: false,
                            tool_collapsed: false,
                            tool_running: false,
                            diff_data: None,
                            tool_metadata: None,
                        });
                        self.shell_blocks.insert(
                            generation,
                            ShellBlock {
                                msg_index: self.committed_messages.len() - 1,
                                done: terminal,
                            },
                        );
                    }
                }
                // 与 ContentDelta 一致：用户未手动上滚时自动跟随到底部。
                if !self.user_scrolled {
                    self.scroll_offset = 0;
                }
            }
```

同文件 `impl App` 内（`push_system_message` 附近或 `event.rs` 顶部）新增：

```rust
    /// Newest generation of a still-running bang shell block, if any.
    pub(super) fn latest_running_shell_generation(&self) -> Option<u64> {
        self.shell_blocks
            .iter()
            .filter(|(_, b)| !b.done)
            .map(|(g, _)| *g)
            .max()
    }

    /// User pressed ESC on a running bang command: mark the block `^C`
    /// immediately (the daemon's terminal event is then ignored as the
    /// block is done) and ask the daemon to kill the process.
    pub(super) fn cancel_shell_block(&mut self, generation: u64) {
        if let Some(block) = self.shell_blocks.get_mut(&generation) {
            if !block.done {
                if let Some(msg) = self.committed_messages.get_mut(block.msg_index) {
                    msg.content.push_str("\n^C");
                }
                block.done = true;
            }
        }
        let client = self.daemon_client.clone();
        let session_id = self.session_id.clone();
        tokio::spawn(async move {
            if let Err(e) = client.post_shell_cancel(&session_id, Some(generation)).await {
                tracing::debug!(error = %e, generation, "bang shell cancel request failed");
            }
        });
    }

    /// Drop every block bookkeeping entry (call whenever `committed_messages`
    /// is cleared so stored indices cannot point at unrelated messages).
    pub(super) fn clear_shell_blocks(&mut self) {
        self.shell_blocks.clear();
    }
```

`src/tui/app/event_key.rs`：把现有

```rust
        // ESC interrupts a running turn instead of quitting.
        if key.code == KeyCode::Esc && self.current_turn_handle.is_some() {
            self.interrupt_running_turn();
            return;
        }
```

改为

```rust
        // ESC interrupts a running turn instead of quitting.
        if key.code == KeyCode::Esc && self.current_turn_handle.is_some() {
            self.interrupt_running_turn();
            return;
        }
        // ESC with no active turn but a running `!` command interrupts that
        // command (newest generation) and marks the block `^C`.
        if key.code == KeyCode::Esc {
            if let Some(generation) = self.latest_running_shell_generation() {
                self.cancel_shell_block(generation);
                return;
            }
        }
```

Ctrl+L 清屏分支（`self.committed_messages.clear();` 之后）追加：

```rust
            self.clear_shell_blocks();
```

`src/tui/app/input.rs`：
(a) `/clear` 分支「Clear visible state immediately」处（`self.committed_messages.clear()` 附近，约 60-80 行）追加 `self.clear_shell_blocks();`。
(b) bang 分支 `Some(command) => self.run_bang_command(command),` 改为 `Some(command) => self.start_bang_command(command),`。
(c) 删除 `run_bang_command` 整个方法（含 doc 注释，446-482 行）、`BANG_COMMAND_TIMEOUT_SECS` 常量及其 doc（约 483-484 行）、`format_bang_command` 之外的 `format_bang_output` 函数及 doc（约 510-541 行）。保留 `is_bang_input` / `parse_bang_command`。
(d) 新增方法：

```rust
    /// Run a bang command on the daemon (persistent shell: streaming output,
    /// interruptible, cwd carried between commands). The block is created by
    /// the first `AppEvent::ShellOutput`, nothing is pushed locally.
    ///
    /// In client-side mode the session-event SSE reader is normally absent
    /// (it only exists for server-side runs), so make sure it is running and
    /// wait for its subscription to be live BEFORE posting — otherwise the
    /// first events would have no receiver.
    pub(super) fn start_bang_command(&mut self, command: String) {
        if self.session_event_reader.is_none() {
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            self.respawn_session_event_reader(Some(ready_tx));
            let client = self.daemon_client.clone();
            let session_id = self.session_id.clone();
            let tx = self.event_tx.clone();
            tokio::spawn(async move {
                let subscribed = tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
                    .await
                    .map(|r| r.is_ok())
                    .unwrap_or(false);
                if !subscribed {
                    tracing::warn!("session event reader not ready before bang command; posting anyway");
                }
                if let Err(e) = client.post_shell_command(&session_id, &command).await {
                    let _ = tx.send(AppEvent::SystemNotice(format!(
                        "! `{command}` failed to start: {e:#}"
                    )));
                }
            });
            return;
        }
        let client = self.daemon_client.clone();
        let session_id = self.session_id.clone();
        let tx = self.event_tx.clone();
        tokio::spawn(async move {
            if let Err(e) = client.post_shell_command(&session_id, &command).await {
                let _ = tx.send(AppEvent::SystemNotice(format!(
                    "! `{command}` failed to start: {e:#}"
                )));
            }
        });
    }
```

(e) 测试模块：删除 `shell_output` 辅助函数与 5 个 `format_bang_output_*` 测试（约 814-875 行）；保留 `is_bang_input_*` / `parse_bang_*` 测试。新增一个分发测试：

```rust
    /// bang 分发不再本地 push 消息：块由首个 ShellOutput 事件建立。
    #[tokio::test]
    async fn bang_command_does_not_push_a_local_message() {
        let mut app = build_app();
        let before = app.committed_messages.len();
        app.start_bang_command("echo hi".to_string());
        // 给 spawn 的任务一个调度机会；它只会发 HTTP（连不上会 SystemNotice），
        // 绝不会 push `$ echo hi`。
        tokio::task::yield_now().await;
        assert!(
            !app.committed_messages[before..]
                .iter()
                .any(|m| m.content.starts_with("$ echo hi")),
            "no local `$ cmd` block"
        );
        if let Some(handle) = app.session_event_reader.take() {
            handle.abort();
        }
    }
```

（`build_app()` 已存在于 `input.rs` 测试模块，`App::new(client, "test-…", settings)` 形式；若该模块的 `build_app` 签名不同，沿用其现有写法。）

- [x] **Step 4: 运行测试确认通过**

Run: `cargo test -p wgenty-code --lib tui::app 2>&1 | tail -25 && cargo clippy -p wgenty-code --all-targets -- -D warnings 2>&1 | tail -5`
Expected: 新增 7 个测试 PASS；`is_bang_input_*` / `parse_bang_*` 保留测试 PASS；`format_bang_output_*` 不再存在；clippy 零 warning（`start_bang_command` 两分支若被提示重复，可抽一个 `spawn_post_shell(client, session_id, command, tx)` 内部 async 块）。

- [x] **Step 5: Commit**

```bash
git add src/tui/app/mod.rs src/tui/app/types.rs src/tui/app/input.rs src/tui/app/event.rs src/tui/app/event_key.rs
git commit -m "feat(tui): route bang commands through the daemon and render streaming shell blocks"
```

---

### Task 7: Web：类型 / client / store / `applyShellOutput` / 常驻订阅 hook（覆盖 5.1 / 5.2 / 5.3 / 5.6 的 runner 部分）

- [x] Task 7 complete: Web 类型 / client / store / useShellOutput hook（Approved + fix round 1，commits 750c8aef + b9bbe5f5）

**Files:**
- Modify: `web/src/api/types.ts`（`SessionEventKind` 681-708 行；其后新增载荷与响应类型）
- Modify: `web/src/api/client.ts`（`cancelRun` 1014 行之后）
- Modify: `web/src/state/sessionStore.ts`（`DisplayMessage` 28 行；`ShellBlock` 类型；`SessionState` 225 行；actions 签名区 293 行起；`createSessionStore` 初始状态 434 行附近与 action 实现 459 行附近；`clearMessages`/重置处 776 行附近）
- Modify: `web/src/agent/sessionRunner.ts`（新增导出函数 `applyShellOutput`；`handleEvent` switch 913 行 `case "save"` 附近新增 `case "shell_output"`)
- Create: `web/src/hooks/useShellOutput.ts`
- Modify: `web/src/agent/sessionRunner.test.ts`（新增 `describe("applyShellOutput")`）
- Modify: `web/src/App.tsx`（hooks 区挂载 `useShellOutput(client)`）

**Interfaces:**
- Consumes: Task 4 端点；`DaemonClient.authedFetch` / `jsonOrThrow`（`client.ts:81/176`）；`wsChannel.subscribeSession(sessionId, handler, opts?)`（`wsChannel.ts:285`，返回 `{ unsubscribe }`）；`useSessionManager`（entries[id].daemonId / activeId）；`SessionStore.pushLoadedMessage(m)`。
- Produces:
  - TS：`SessionEventKind` 加 `"shell_output"`；`export interface ShellOutputData { generation: number; command: string; chunk: string; exit_code: number | null; cancelled?: boolean; cwd_reset: string | null }`；`export interface ShellRunResponse { generation: number }`
  - `DaemonClient.postShellCommand(sessionId: string, command: string): Promise<ShellRunResponse>`；`DaemonClient.postShellCancel(sessionId: string, generation?: number): Promise<void>`
  - `DisplayMessage.shell?: { generation: number }`（role 为 `"tool"`，仅作时间线锚点）
  - `ShellBlock { generation: number; msgId: string; command: string; content: string; exitCode: number | null; cancelled: boolean; cwdReset: string | null; running: boolean }`
  - `SessionState.shellBlocks: Record<string, ShellBlock>`（键为 `String(generation)`）
  - `SessionState.applyShellOutput(data: ShellOutputData): void` — 幂等建块/累加/完成（running=false 后忽略）
  - `SessionState.clearShellBlocks(): void`
  - `export function applyShellOutput(store: SessionStore, data: ShellOutputData): void`（sessionRunner.ts，薄封装 `store.getState().applyShellOutput(data)`，供 hook 与测试使用）
  - `export function useShellOutput(client: DaemonClient | null): void`

- [x] **Step 1: 写失败测试**

`web/src/agent/sessionRunner.test.ts` 末尾新增（不依赖 ws mock，纯 store）：

```ts
import { applyShellOutput } from "./sessionRunner";
import { createSessionStore } from "../state/sessionStore";
import type { ShellOutputData } from "../api/types";

describe("applyShellOutput", () => {
  const ev = (p: Partial<ShellOutputData> & { generation: number; command: string }): ShellOutputData => ({
    chunk: "",
    exit_code: null,
    cancelled: false,
    cwd_reset: null,
    ...p,
  });

  it("builds one block per generation and appends chunks in order", () => {
    const store = createSessionStore();
    applyShellOutput(store, ev({ generation: 1, command: "ls", chunk: "a\n" }));
    applyShellOutput(store, ev({ generation: 2, command: "pwd", chunk: "/x\n" }));
    applyShellOutput(store, ev({ generation: 1, command: "ls", chunk: "b\n" }));
    const s = store.getState();
    expect(s.shellBlocks["1"].content).toBe("a\nb\n");
    expect(s.shellBlocks["1"].running).toBe(true);
    expect(s.shellBlocks["2"].content).toBe("/x\n");
    // 时间线里有两个锚点消息，顺序 = 首次出现顺序
    const anchors = s.messages.filter((m) => m.shell);
    expect(anchors.map((m) => m.shell!.generation)).toEqual([1, 2]);
    expect(anchors.every((m) => m.role === "tool")).toBe(true);
  });

  it("closes the block with exit code / ^C / cwd reset and ignores later events", () => {
    const store = createSessionStore();
    applyShellOutput(store, ev({ generation: 3, command: "false" }));
    applyShellOutput(store, ev({ generation: 3, command: "false", exit_code: 1 }));
    expect(store.getState().shellBlocks["3"]).toMatchObject({ running: false, exitCode: 1, cancelled: false });
    applyShellOutput(store, ev({ generation: 3, command: "false", chunk: "late" }));
    expect(store.getState().shellBlocks["3"].content).toBe("");

    applyShellOutput(store, ev({ generation: 4, command: "sleep 9", cancelled: true }));
    expect(store.getState().shellBlocks["4"]).toMatchObject({ running: false, cancelled: true, exitCode: null });

    applyShellOutput(store, ev({ generation: 5, command: "cd /", exit_code: 0, cwd_reset: "/root" }));
    expect(store.getState().shellBlocks["5"]).toMatchObject({ running: false, exitCode: 0, cwdReset: "/root" });
  });

  it("is idempotent for a replayed event (same generation, same chunk)", () => {
    const store = createSessionStore();
    applyShellOutput(store, ev({ generation: 6, command: "echo", chunk: "x" }));
    applyShellOutput(store, ev({ generation: 6, command: "echo", chunk: "x" }));
    expect(store.getState().shellBlocks["6"].content).toBe("x");
  });

  it("clearShellBlocks drops every block", () => {
    const store = createSessionStore();
    applyShellOutput(store, ev({ generation: 7, command: "sleep" }));
    store.getState().clearShellBlocks();
    expect(store.getState().shellBlocks).toEqual({});
  });
});
```

（第 3 个用例的幂等性：实现里用 `lastChunk` 去重——见 Step 3 说明。）

- [x] **Step 2: 运行测试确认失败**

Run: `cd web && npx vitest run src/agent/sessionRunner.test.ts 2>&1 | tail -20`
Expected: 失败：`applyShellOutput` 不是 `./sessionRunner` 的导出；`shellBlocks` 为 `undefined`。

- [x] **Step 3: 实现类型、client、store、runner、hook**

`web/src/api/types.ts`：`SessionEventKind` 末尾

```ts
  /** Daemon-owned `!` bang shell stream (run-independent, empty run_id).
   *  Keyed by data.generation; the terminal event carries exit_code and/or
   *  cancelled plus an optional cwd_reset. */
  | "shell_output";

/** `shell_output` event payload (src/daemon/shell.rs). `command` is repeated
 *  on every event so a late subscriber can still build the block. */
export interface ShellOutputData {
  generation: number;
  command: string;
  chunk: string;
  exit_code: number | null;
  cancelled?: boolean;
  cwd_reset: string | null;
}

/** POST /sessions/:id/shell response. */
export interface ShellRunResponse {
  generation: number;
}
```

`web/src/api/client.ts` `cancelRun` 之后：

```ts
  /** POST /sessions/:id/shell — run one `!` command on the daemon (persistent
   *  shell; output streams back as `shell_output` session events). */
  async postShellCommand(sessionId: string, command: string): Promise<ShellRunResponse> {
    return jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/shell`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ command }),
      }),
    );
  }

  /** POST /sessions/:id/shell/cancel — interrupt one bang command (newest
   *  when `generation` is omitted). Idempotent. */
  async postShellCancel(sessionId: string, generation?: number): Promise<void> {
    await jsonOrThrow(
      await this.authedFetch(`${this.base}/sessions/${encodeURIComponent(sessionId)}/shell/cancel`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ generation: generation ?? null }),
      }),
    );
  }
```

（`ShellRunResponse` 并入顶部 `import type { ... } from "./types"` 列表。）

`web/src/state/sessionStore.ts`：

`DisplayMessage` 新增字段

```ts
  /** Anchor for a daemon-owned `!` shell block (role "tool"): the block's
   *  live state lives in `shellBlocks[generation]`; the card reads it from
   *  the store so streaming updates do not rewrite the message list. */
  shell?: { generation: number };
```

新类型（`BackgroundTask` 之前）

```ts
/** One `!` bang shell command block (daemon-owned persistent shell),
 *  mirrored from `shell_output` session events. Keyed by generation. */
export interface ShellBlock {
  generation: number;
  /** Timeline anchor message id (DisplayMessage with `shell: { generation }`). */
  msgId: string;
  command: string;
  content: string;
  exitCode: number | null;
  cancelled: boolean;
  cwdReset: string | null;
  running: boolean;
  /** Last applied (chunk, terminal) pair — replayed events are no-ops. */
  lastChunk: string;
  lastTerminal: boolean;
}
```

`SessionState` 新增

```ts
  /** Live `!` shell blocks keyed by String(generation). */
  shellBlocks: Record<string, ShellBlock>;
```

actions 签名

```ts
  /** Apply one `shell_output` event: build / append / finish the block. */
  applyShellOutput: (data: ShellOutputData) => void;
  clearShellBlocks: () => void;
```

初始状态 `shellBlocks: {},`；实现（`completeBackgroundTask` 附近）

```ts
      applyShellOutput: (data) =>
        set((s) => {
          const key = String(data.generation);
          const terminal = data.exit_code !== null || data.cancelled === true;
          const existing = s.shellBlocks[key];
          if (existing) {
            if (!existing.running) return {}; // block finished: ignore late events
            if (existing.lastTerminal) return {};
            // 幂等：同一事件被 WS 重放（after 游标重叠）时不重复追加。
            if (existing.lastChunk === data.chunk && existing.lastTerminal === terminal) return {};
            const next: ShellBlock = {
              ...existing,
              content: existing.content + data.chunk,
              exitCode: data.exit_code,
              cancelled: data.cancelled === true,
              cwdReset: data.cwd_reset ?? null,
              running: !terminal,
              lastChunk: data.chunk,
              lastTerminal: terminal,
            };
            return { shellBlocks: { ...s.shellBlocks, [key]: next } };
          }
          const msgId = `shell-${key}-${Date.now()}`;
          const block: ShellBlock = {
            generation: data.generation,
            msgId,
            command: data.command,
            content: data.chunk,
            exitCode: data.exit_code,
            cancelled: data.cancelled === true,
            cwdReset: data.cwd_reset ?? null,
            running: !terminal,
            lastChunk: data.chunk,
            lastTerminal: terminal,
          };
          const anchor: DisplayMessage = {
            id: msgId,
            role: "tool",
            content: "",
            shell: { generation: data.generation },
          };
          flushDeltas();
          return {
            messages: [...s.messages, anchor],
            shellBlocks: { ...s.shellBlocks, [key]: block },
          };
        }),
      clearShellBlocks: () => set({ shellBlocks: {} }),
```

在 `messages: []` 的会话重置处（约 776 行 `backgroundTasks: []` 同一处）加 `shellBlocks: {},`。`ShellOutputData` 类型以 `import type` 从 `../api/types` 引入。

`web/src/agent/sessionRunner.ts`：

```ts
/** Apply one `shell_output` session event to the owning session's store.
 *  Thin wrapper so the live subscription (`useShellOutput`) and tests share
 *  one entry point. */
export function applyShellOutput(store: SessionStore, data: ShellOutputData): void {
  store.getState().applyShellOutput(data);
}
```

`handleEvent` switch 新增（紧挨 `case "save":`）：

```ts
    case "shell_output":
      // Bang shell blocks are owned by the always-on `useShellOutput`
      // subscription (they must render while no turn is running). Doing it
      // here as well would double-apply during a turn; the hook is the single
      // consumer and `applyShellOutput` is replay-idempotent anyway.
      break;
```

`ShellOutputData` 并入该文件 `import type { ... } from "../api/types"`。

`web/src/hooks/useShellOutput.ts`：

```ts
import { useEffect } from "react";
import type { DaemonClient } from "../api/client";
import type { ShellOutputData } from "../api/types";
import { wsChannel } from "../api/wsChannel";
import { applyShellOutput } from "../agent/sessionRunner";
import { useSessionManager } from "../state/sessionManager";

/**
 * Always-on consumer of `shell_output` session events for the ACTIVE session.
 *
 * `handleEvent` (sessionRunner) only runs inside a turn, but `!` commands run
 * while the session is idle, so this hook subscribes to the session's WS
 * channel independently of any turn and routes every `shell_output` event
 * into the store. It is the single consumer: `handleEvent` ignores the kind.
 *
 * Subscribe happens on mount / active-session change — before the user can
 * type a `!` command — so the first event is never missed in practice. The
 * daemon repeats `command` on every event, so even a late subscriber builds a
 * correct block.
 */
export function useShellOutput(client: DaemonClient | null): void {
  const activeId = useSessionManager((s) => s.activeId);
  const daemonId = useSessionManager(
    (s) => (activeId ? (s.entries[activeId]?.daemonId ?? null) : null),
  );
  useEffect(() => {
    if (!client || !daemonId) return;
    const entry = useSessionManager.getState().entries[activeId!];
    const store = entry?.store;
    if (!store) return;
    const unsub = wsChannel.subscribeSession(daemonId, (ev) => {
      if (ev.kind !== "shell_output") return;
      applyShellOutput(store, ev.data as unknown as ShellOutputData);
    });
    wsChannel.connect();
    return unsub;
  }, [client, daemonId, activeId]);
}
```

`web/src/App.tsx`：在既有 `useBackgroundResults(client)` 调用旁加 `useShellOutput(client);` 并补 import。

- [x] **Step 4: 运行测试确认通过**

Run: `cd web && npx vitest run src/agent/sessionRunner.test.ts 2>&1 | tail -15 && npx tsc --noEmit 2>&1 | tail -10`
Expected: `applyShellOutput` 4 个用例 PASS；tsc 无输出。

- [x] **Step 5: Commit**

```bash
git add web/src/api/types.ts web/src/api/client.ts web/src/state/sessionStore.ts web/src/agent/sessionRunner.ts web/src/hooks/useShellOutput.ts web/src/agent/sessionRunner.test.ts web/src/App.tsx
git commit -m "feat(web): add shell_output event type, client calls, store blocks and live subscription"
```

---

### Task 8: Web UI：Composer `!` 识别 + Stop 取消 + `ShellBlockCard` 渲染（覆盖 5.4 / 5.5 / 5.6 的 Composer 部分）

- [x] Task 8 complete: Web UI（Composer ! 识别 + Stop 取消 + ShellBlockCard 渲染）（coordinator 接管审查后通过，commits 0fa32ead + fbf6f242）

**Files:**
- Create: `web/src/features/chat/bangCommand.ts`
- Create: `web/src/features/chat/bangCommand.test.ts`
- Modify: `web/src/features/chat/Composer.tsx`（props 13-22 行；`send()` 68-90 行；Stop 按钮 188-200 行）
- Modify: `web/src/features/chat/Composer.test.tsx`
- Create: `web/src/features/chat/ShellBlockCard.tsx`
- Modify: `web/src/features/chat/ChatView.tsx`（`MessageRow` 225 行起，`m.backgroundReceipt` 判断之前）
- Modify: `web/src/App.tsx`（Composer `onShell` / `onShellUsage` / `onStop` 644-654 行）

**Interfaces:**
- Consumes: Task 7 `client.postShellCommand/postShellCancel`、`SessionState.shellBlocks`、`DisplayMessage.shell`；`App.tsx` 的 `setComposerNotice({ key, kind, text })`。
- Produces:
  - `export function parseBangCommand(text: string): string | null` — 首行（trim 后）以 `!` 开头：裸 `!` 返回 `""`；否则返回去 `!` 并 ltrim 的命令；非 bang（含非首行 `!`）返回 `null`
  - `Composer` 新 props：`onShell: (command: string) => void`、`onShellUsage: () => void`
  - `ShellBlockCard({ generation }: { generation: number })`（从 store 读块）

- [x] **Step 1: 写失败测试**

`web/src/features/chat/bangCommand.test.ts`：

```ts
import { describe, expect, it } from "vitest";
import { parseBangCommand } from "./bangCommand";

describe("parseBangCommand", () => {
  it("accepts !ls and ! ls equivalently", () => {
    expect(parseBangCommand("!ls")).toBe("ls");
    expect(parseBangCommand("! ls -la")).toBe("ls -la");
    expect(parseBangCommand("  !echo hi")).toBe("echo hi");
  });
  it("returns '' for a bare bang (usage hint)", () => {
    expect(parseBangCommand("!")).toBe("");
    expect(parseBangCommand("   !   ")).toBe("");
  });
  it("returns null for non-bang input, including ! on a non-first line", () => {
    expect(parseBangCommand("ls")).toBeNull();
    expect(parseBangCommand("/clear")).toBeNull();
    expect(parseBangCommand("hello\n!ls")).toBeNull();
    expect(parseBangCommand("")).toBeNull();
  });
  it("keeps the rest of a multi-line first command", () => {
    expect(parseBangCommand("!echo a\necho b")).toBe("echo a\necho b");
  });
});
```

`web/src/features/chat/Composer.test.tsx` 在 `describe("Composer")` 内追加：

```tsx
  it("routes !ls and ! ls to onShell (not onSend) and clears the input", async () => {
    const onSend = vi.fn();
    const onShell = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, undefined, undefined, undefined, onShell);
    const input = screen.getByRole("textbox");
    await user.type(input, "!ls -la{Enter}");
    expect(onShell).toHaveBeenCalledWith("ls -la");
    await user.type(input, "! pwd{Enter}");
    expect(onShell).toHaveBeenLastCalledWith("pwd");
    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("");
  });

  it("shows the usage hint for a bare ! without calling onShell", async () => {
    const onSend = vi.fn();
    const onShell = vi.fn();
    const onShellUsage = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, undefined, undefined, undefined, onShell, onShellUsage);
    await user.type(screen.getByRole("textbox"), "!{Enter}");
    expect(onShell).not.toHaveBeenCalled();
    expect(onShellUsage).toHaveBeenCalledTimes(1);
    expect(onSend).not.toHaveBeenCalled();
  });

  it("treats ! on a non-first line as a normal message", async () => {
    const onSend = vi.fn();
    const onShell = vi.fn();
    const user = userEvent.setup();
    renderComposer(onSend, undefined, undefined, undefined, undefined, onShell);
    await user.type(screen.getByRole("textbox"), "hello{Shift+Enter}!ls{Enter}");
    expect(onSend).toHaveBeenCalledTimes(1);
    expect(onShell).not.toHaveBeenCalled();
  });

  it("shows Stop while a shell block is running even when no turn is active", () => {
    const store = createSessionStore();
    store.getState().applyShellOutput({
      generation: 1,
      command: "sleep 30",
      chunk: "",
      exit_code: null,
      cancelled: false,
      cwd_reset: null,
    });
    renderComposer(vi.fn(), store);
    expect(screen.getByRole("button", { name: /stop/i })).toBeInTheDocument();
  });
```

并把 `renderComposer` 扩展为接受 `onShell` / `onShellUsage` 并传给 `<Composer>`。

- [x] **Step 2: 运行测试确认失败**

Run: `cd web && npx vitest run src/features/chat/bangCommand.test.ts src/features/chat/Composer.test.tsx 2>&1 | tail -25`
Expected: `bangCommand.test.ts` 模块不存在；Composer 4 个新用例失败（`onShell` 未被调用 / 无 Stop 按钮）。

- [x] **Step 3: 实现 parse / Composer / Card / ChatView / App**

`web/src/features/chat/bangCommand.ts`：

```ts
/**
 * `! <command>` detection — identical to the TUI rule (`is_bang_input` /
 * `parse_bang_command` in src/tui/app/input.rs):
 *  - only the FIRST line (after trim) decides;
 *  - `!ls` and `! ls` are equivalent (strip `!`, then left-trim);
 *  - a bare `!` yields "" so the caller shows the usage hint;
 *  - anything else (including `!` on a later line) is a normal message.
 */
export function parseBangCommand(text: string): string | null {
  const firstLine = text.split("\n")[0] ?? "";
  const trimmedStart = firstLine.trimStart();
  if (!trimmedStart.startsWith("!")) return null;
  const command = trimmedStart.slice(1).trimStart();
  if (command === "") return "";
  // 多行输入：首行 `!` 后的内容 + 其余行整体作为命令交给 daemon。
  const restLines = text.split("\n").slice(1);
  return [command, ...restLines].join("\n");
}
```

`web/src/features/chat/Composer.tsx`：

props

```ts
interface ComposerProps {
  onSend: (text: string) => void;
  /** Stop the active server-side run (POST /cancel) or running `!` shell blocks. */
  onStop: () => void;
  onCommand: (cmd: SlashCommand) => void;
  onSteer: (index: number) => void;
  /** Run a `!` bang command on the daemon (streaming shell block). */
  onShell: (command: string) => void;
  /** Bare `!` with no command: show the usage hint. */
  onShellUsage: () => void;
}
```

组件内

```ts
  const hasRunningShell = useSessionStore((s) =>
    Object.values(s.shellBlocks).some((b) => b.running),
  );
  const showStop = isRunning || hasRunningShell;
```

`send()` 开头（slash 判定之前）

```ts
    const bang = parseBangCommand(trimmed);
    if (bang !== null) {
      if (bang === "") onShellUsage();
      else onShell(bang);
      setText("");
      return;
    }
```

Stop 按钮渲染处 `isRunning ? (` → `showStop ? (`（按钮内容与 `onStop` 不变；`isRunning` 的其他用途保持）。

`web/src/features/chat/ShellBlockCard.tsx`：

```tsx
import { useSessionStore } from "../../state/sessionContext";

/**
 * Terminal-style card for one daemon-owned `!` shell command. Reads the live
 * block from `shellBlocks[generation]` so chunk appends re-render without
 * touching the message list. Status line mirrors the TUI block: `^C` when the
 * user interrupted it, `[exit code N]` otherwise (`[terminated by signal]`
 * when killed by a signal), plus the cwd reset notice when present.
 */
export function ShellBlockCard({ generation }: { generation: number }) {
  const block = useSessionStore((s) => s.shellBlocks[String(generation)]);
  if (!block) return null;
  const status = block.running
    ? null
    : block.cancelled
      ? "^C"
      : block.exitCode !== null
        ? `[exit code ${block.exitCode}]`
        : "[terminated by signal]";
  return (
    <div className="w-full rounded-md border border-border bg-muted/30 font-mono text-[12px]">
      <div className="flex items-center gap-2 border-b border-border px-3 py-1 text-muted-foreground">
        <span className="select-none">$</span>
        <span className="truncate">{block.command}</span>
        {block.running && <span className="ml-auto animate-pulse text-primary">running…</span>}
      </div>
      <pre className="max-h-80 overflow-auto px-3 py-2 whitespace-pre-wrap [overflow-wrap:anywhere]">
        {block.content || (block.running ? "" : "(no output)")}
      </pre>
      {status && <div className="px-3 pb-2 text-muted-foreground">{status}</div>}
      {block.cwdReset && (
        <div className="px-3 pb-2 text-warning">Shell cwd was reset to {block.cwdReset}</div>
      )}
    </div>
  );
}
```

`web/src/features/chat/ChatView.tsx` `MessageRow` 的三元链最前面加一支：

```tsx
        {m.shell ? (
          <ShellBlockCard generation={m.shell.generation} />
        ) : m.backgroundReceipt ? (
```

并 `import { ShellBlockCard } from "./ShellBlockCard";`；`MessageRow` 外层 `items-end` 条件已排除非 user role，无需改。

`web/src/App.tsx` `<Composer>` 新增 props：

```tsx
                      onShell={(command) => {
                        if (!activeId) return;
                        setComposerNotice(null);
                        void client.postShellCommand(activeId, command).catch((e) => {
                          setComposerNotice({
                            key: composerNoticeKey,
                            kind: "error",
                            text: `Shell 启动失败：${e instanceof Error ? e.message : String(e)}`,
                          });
                        });
                      }}
                      onShellUsage={() =>
                        setComposerNotice({
                          key: composerNoticeKey,
                          kind: "info",
                          text: "用法：! <command> —— 直接在会话工作目录执行 shell 命令，输出实时显示，ESC/Stop 可中断。",
                        })
                      }
```

`onStop` 末尾（`if (activeId) void stopSessionTurn(client, activeId);` 之后，同一非 child 分支）：

```tsx
                        // 同时中断该会话所有运行中的 `!` 命令（无 turn 时 Stop 亦可见）。
                        if (activeId) {
                          const store = useSessionManager.getState().entries[activeId]?.store;
                          for (const b of Object.values(store?.getState().shellBlocks ?? {})) {
                            if (b.running) void client.postShellCancel(activeId, b.generation);
                          }
                        }
```

- [x] **Step 4: 运行测试确认通过**

Run: `cd web && npx vitest run src/features/chat 2>&1 | tail -20 && npx vitest run 2>&1 | tail -8 && npx tsc --noEmit 2>&1 | tail -10`
Expected: `bangCommand` 4 个、Composer 新增 4 个用例 PASS；全量 vitest 全绿；tsc 无输出。

- [x] **Step 5: Commit**

```bash
git add web/src/features/chat/bangCommand.ts web/src/features/chat/bangCommand.test.ts web/src/features/chat/Composer.tsx web/src/features/chat/Composer.test.tsx web/src/features/chat/ShellBlockCard.tsx web/src/features/chat/ChatView.tsx web/src/App.tsx
git commit -m "feat(web): route ! commands to the daemon shell and render streaming shell blocks"
```

---

### Task 9: 全量验证 + 文档 + tasks.md 勾选（覆盖 6.1 / 6.2 / 6.3）

- [x] Task 9 complete: 全量验证 + CHANGELOG / WGENTY（coordinator 接管执行）

**Files:**
- Modify: `CHANGELOG.md`
- Modify: `WGENTY.md`
- Modify: `openspec/changes/persistent-bang-shell/tasks.md`

**Interfaces:**
- Consumes: 全部前置任务。
- Produces: 绿色验证门槛 + 文档 + tasks.md 勾选。

- [x] **Step 1: Rust 格式、clippy、测试**

Run: `cargo fmt && cargo clippy --all-targets -- -D warnings 2>&1 | tail -10 && cargo test --all 2>&1 | tail -30`
Expected: fmt 无残留 diff；clippy 零 warning；`cargo test --all` 无新增失败（若 base-ref 上已有失败项，`git stash` 后对比基线确认不回归，然后 `git stash pop`）。

- [x] **Step 2: Web 验证**

Run: `cd web && npx vitest run 2>&1 | tail -10 && npx tsc --noEmit`
Expected: 全绿；tsc 无输出。

- [x] **Step 3: openspec 校验**

Run: `openspec validate persistent-bang-shell --strict`
Expected: 通过。

- [x] **Step 4: 更新 CHANGELOG.md 与 WGENTY.md**

`CHANGELOG.md` 顶部新增条目（沿用文件既有格式，若无 `Unreleased` 节则新建）：

```markdown
## Unreleased

- `feat(tui,web,daemon)`: streaming bang shell with cwd carry-over — `! <command>` now runs on the daemon (one process per command, live output, ESC/Stop to interrupt, working directory carried between successful commands, reset when a command escapes the session root); TUI and Web share one implementation via `POST /sessions/:id/shell` + `shell_output` session events. The old 120s timeout is gone.
```

`WGENTY.md` 中 `!` 命令文档（若已有该命令小节则替换；否则在斜杠命令/快捷键说明附近新增）：

```markdown
### `! <command>` — 直接执行 shell 命令

- 输入以 `!` 开头（首行）即分流到 daemon 执行：`!ls` 与 `! ls` 等价；裸 `!` 显示用法提示。
- 每条命令一个进程，输出**实时**显示在聊天区（TUI 与 Web 一致），命令不经过模型、不计入上下文与用量。
- 可随时中断：TUI 按 `ESC`，Web 点 `Stop`；中断显示 `^C`。
- 工作目录在命令之间传递：成功（退出 0）且结束时仍在会话工作根内 → 下一条命令从该目录开始；失败或被中断 → 目录不变；成功但离开工作根 → 重置为工作根并提示 `Shell cwd was reset to …`。
- 不保留环境变量；Windows 下执行但始终从工作根开始。
```

- [x] **Step 5: 勾选 tasks.md 并提交**

将 `openspec/changes/persistent-bang-shell/tasks.md` 中 1.1–6.3 各项 `- [ ]` 改为 `- [x]`（若有未完成子项，保持未勾选并在提交信息中说明）。

```bash
git add CHANGELOG.md WGENTY.md openspec/changes/persistent-bang-shell/tasks.md
git commit -m "docs: document the daemon-owned bang shell and mark persistent-bang-shell tasks complete"
```

- [x] **Step 6: 最终核对工作树**

Run: `git status --short`
Expected: 仅剩 3 处与本 change 无关的既有改动（`web/dist/.gitkeep` 删除、`UsageStatsView.tsx`、`UsageStatsView.test.tsx`）与本 plan / design doc / `openspec/changes/persistent-bang-shell/` 的未跟踪文件；没有误 add 其他文件。

---

## Self-Review 记录

- **Spec 覆盖**（tasks.md 29 项）：1.1/1.2 → Task 1；2.2/2.4（纯函数）→ Task 2；2.1/2.3/2.5/2.6/2.7 → Task 3（cleanup 接入 `delete_session` 与 `set_archived`，惰性清理以「root 变化即重置」实现，覆盖 `/clear` 复用与 worktree 重绑）；3.1/3.2/3.3 → Task 4；4.1/4.2/4.3 → Task 5；4.4–4.8 → Task 6（删除 `run_bang_command`/`format_bang_output`/`BANG_COMMAND_TIMEOUT_SECS`，保留识别函数与 usage 提示）；5.1/5.2/5.3/5.6（runner）→ Task 7；5.4/5.5/5.6（Composer）→ Task 8；6.1–6.3 → Task 9。设计 §4 全部错误路径（空命令 400、spawn 失败重试一次并可诊断、`$SHELL` 不可用报错、sentinel 缺失透传、删除/归档清理、惰性清理）均有对应步骤；§8 Windows 降级通过 `cfg!` 在 `bang_inner_script`/`wrap_bang_command`/`read_shell_output` 三处守卫；§11「明确不做」均未引入（无 env 保留、无历史、不进上下文/usage、无 stdin、未改 agent 侧 shell 工具）。
- **与设计文档的有意偏差**（均为实现层细化，不改变 spec 语义）：① 载荷新增 `cancelled: bool`，且 `command` 在每个事件重复（设计 §2.2 写「首事件带 command」）——为了让晚订阅的客户端也能建块、并区分「用户中断 → `^C`」与「信号退出 → `[terminated by signal]`」；② tasks.md 2.1 的 `root_mode` 改用 `effective_permission(sid).effective_mode`（类型匹配 `EffectiveMode`）；③ TUI 在 client-side 模式需先拉起 session-event reader（`respawn_session_event_reader` + `ready`）再 POST，这是主会话核实时发现的既有架构事实；④ Web 以常驻 hook `useShellOutput` 作为 `shell_output` 唯一消费者，turn 内 `handleEvent` 对该 kind 为 no-op。
- **类型一致性**：`publish_session_event`（Task 1）→ `publish_shell_output`（Task 3，内部）→ HTTP/SSE JSON `{generation, command, chunk, exit_code, cancelled, cwd_reset}` → `AppEvent::ShellOutput`（Task 5）→ `ShellBlock`（Task 6）；Web 同一 JSON → `ShellOutputData` → `applyShellOutput` → `ShellBlock`（Task 7）→ `ShellBlockCard`（Task 8）。`SessionShellManager::run_command(self: &Arc<Self>, state: &Arc<DaemonState>, sid, cmd) -> Result<u64, String>` 在 Task 3 定义、Task 4 调用；`cancel(&self, sid, Option<u64>) -> bool` 同理。`App::cancel_shell_block` / `latest_running_shell_generation` / `clear_shell_blocks` 在 Task 6 定义并在 `event_key.rs` 使用。TUI 与 Web 的 `ShellBlock` 同名但分属不同 crate/语言，字段语义一致（`done`↔`running` 取反）。
- **已知实现注意点**（已在任务内标注）：`sentinel_holdback_len` 的字节数断言以常量长度为准（Task 2）；`manager_tests` 真实 spawn 子进程，CI 需设置 `$SHELL`（Task 3）；SSE 测试读行可能需累积缓冲（Task 4）；`respawn_session_event_reader` 为私有方法但 `input.rs` 是 `tui::app` 子模块可访问（Task 6）；`$SHELL` 指向非 POSIX shell（fish）时 inner 脚本不兼容，记录在 Global Constraints 作为已知边界。
- **占位符扫描**：无 TBD/TODO；每个代码步骤均含完整代码或精确删除范围与验证命令。
