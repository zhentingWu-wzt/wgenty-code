# Design: persistent-bang-shell

## Context

动机见 `proposal.md`。本节只列约束现状。

**现有可复用件**

- `CommandSessionManager`（`src/tools/execution/session_manager.rs`）：已提供 `spawn` / `read_incremental` / `write_stdin` / `kill_session`，内建 sandbox 策略解析、stdio 捕获、idle session 回收。agent 工具 `start_shell_session` 基于它实现。
- Session 事件流：`DaemonEventSink` / `SessionEventBuffer`（`src/daemon/run_loop.rs`）提供 per-session 单调 `seq`、定长重放缓冲、`broadcast` hub。TUI（`server_side.rs: spawn_session_event_reader`）与 Web（`sessionRunner.ts`）均已常驻订阅 `GET /sessions/:id/events` 并按 `seq` 去重。
- `DaemonState`（`src/daemon/state.rs:747`）已持有 `background_manager`、`effective_mode` 等共享资源，是新管理器的自然挂载点。

**硬约束（调研确认）**

| # | 约束 | 来源 |
|---|---|---|
| C1 | 子进程 stdio 为 pipe，无 TTY | `configure_captured_stdio` |
| C2 | 每命令一进程 → `read_incremental().finished` / `exit_code` 直接可用 | `SessionState.exit_status` |
| C3 | `cmd.exe` 无 `$?` / `$(...)` / `printf` | 平台差异 |
| C4 | 命令结束目录需回传给 daemon（进程退出后无法再查询） | 需 sentinel |
| C5 | 同一 session 可能同时有 TUI 与 Web 两个订阅者 | 多端架构 |

## Goals / Non-Goals

**Goals**

- 命令执行的全部复杂度（spawn、cwd 追踪、sandbox、流式、回收）只存在于 daemon 一份。
- TUI 与 Web 只做三件事：识别 `!`、调两个 API、渲染一种事件。
- 复用既有 `CommandSessionManager` 与 session 事件流，不引入新依赖、新通道。

**Non-Goals**

- 不修改 agent 侧 `start_shell_session` / `run_shell_command` 的行为或签名。
- 不实现环境变量跨命令保留（含 `CLAUDE_ENV_FILE` 等价机制）。这是与 Claude Code 对齐的显式取舍，不是遗漏。
- 不把 bang 输出写入对话历史 / transcript / usage 统计（不做 Claude Code 的「自动解释命令输出」）。
- 不做 REPL 式交互（命令运行中向其 stdin 写入）。
- 不做命令历史（↑ 回溯）。

## Decisions

### D1：逻辑放在 daemon，而非 TUI 本地

**选择**：新建 `src/daemon/shell.rs`，由 daemon 持有 per-session 持久 shell；TUI 与 Web 均通过 HTTP + SSE 接入。

**备选 A**：TUI 本地实现（原型已验证可行），Web 另做一份。→ 两份实现、两份 bug、行为漂移；且 Web 端本就只能经 daemon。**否决**。

**备选 B**：作为 agent 工具暴露，由 `execute_tool` 调用。→ 会经过权限策略/guardian 链路，与「`!` 不走 agent」的语义冲突。**否决**。

### D2：每命令一进程，而非持久 shell

**选择**：每条 `!` 命令经 `CommandSessionManager::spawn(wrap(cmd), cwd, mode)` 启动独立进程；命令结束后进程退出，`read_incremental().finished` 与 `exit_code` 直接可用。

**理由**：Claude Code 官方文档明确「Environment variables don't persist」，且每条命令在独立 non-interactive shell 中运行。持久 shell 带来的全部复杂度（sentinel 判完成、中断需 kill+重建、输出归属依赖 sentinel 可靠性）都是为了换取 env 保留——而这个收益 Claude Code 自己都没做。

**备选 A**：持久 shell + sentinel 判完成 + 中断 kill+重建。→ 中断丢 env；sentinel 误判会级联卡死 reader；并发需排队。**否决**（用户决策）。

**备选 B**：持久 shell + 每命令 PID 文件精确 kill。→ 复杂度高一个数量级，Windows 仍需降级。**否决**。

### D3：工作目录传递规则对齐 Claude Code

**选择**：

```
命令退出 0 且结束目录 ∈ 工作根（或附加工作目录）  → state.cwd = 新 cwd
命令退出 非 0                                     → state.cwd 不变
命令退出 0 但越出工作根                            → state.cwd = 工作根，输出追加
                                                     "Shell cwd was reset to <root>"
```

起始 cwd 初值 = `state.effective_session_root(session_id)`（修现有实现用 `std::env::current_dir()` 导致绑定 worktree 的 session 跑错目录）。

**理由**：`cd foo && rm -rf x` 失败时不应把 cwd 留在 `foo`；无限制传递会让 `cd /` 后的命令在意外位置执行。这两条规则直接来自 Claude Code 的既有实践。

**cwd 回传**：进程退出后无法再查询其 cwd，因此 wrap 命令在结尾打印 sentinel：

```sh
{ <command>
}
__c=$?
printf '\n\x01CWD:%s\x03\n' "$PWD"
exit $__c
```

sentinel **只承担 cwd 回传一个职责**。退出码来自进程状态，不从文本解析——即使 `cat file.bin` 输出里碰巧含 `\x01CWD:`，最坏结果是 cwd 取错（退回上次值），不会影响完成判定。

### D4：事件走既有 session SSE，新增 `SessionEventKind::ShellOutput`

**选择**：新增 `shell_output` 事件种类，由 shell 管理器直接向 session 的 buffer + hub 发布，复用同一 `seq` 空间。

**理由**：多订阅者要求（TUI 与 Web 同时在线）；既有通道已具备重放、去重、断线续传。

**实现要点**：`state.session_event_hub` 是**全局单实例**（所有 session 共用，客户端按 `session_id` 过滤），因此 run 外发布只需组合三个既有访问器：

```rust
let seq = state.session_seq_counter(sid).fetch_add(1, Relaxed);
let event = SessionEvent { seq, session_id, run_id: String::new(), kind, data };
let _ = state.session_event_hub.send(event.clone());
state.session_buffer(sid).write().unwrap().push(event);
```

**无需重构 `DaemonEventSink`**，无需抽 `SessionEventPublisher`。

**备选**：复用全局事件流 `GET /api/v1/events`。→ 需要 per-session 过滤信封；Web 端 `global_event_to_app_events` 目前只处理 todos/background。**否决**。

### D5：`generation` 按 generation 归块，而非丢弃不匹配

**选择**：daemon 每条命令入队时分配单调 `generation`，随事件下发；客户端按 `generation` **建立/归入输出块**——首次见到某 gen 时以事件携带的 `command` 建块，其后同 gen 的事件追加到该块。

**理由**：TUI 与 Web 可同时连接同一会话，Web 必须能看到 TUI 发起的命令输出（spec「双端共享起始目录」）。若客户端只「接受本地发起的 gen」，另一端的命令就不可见。按 gen 归块同时解决了并行命令不串块的问题。

**并发**：每命令独立进程 + 独立 reader task，`read_incremental` 的 offset 天然 per-process，无需排队、无需 sentinel 归属。

**中断**：`kill_session(proc_id)` 精确到单条命令，不影响并行命令，不改变起始目录（中断视为非零退出）。

### D6：Windows 列为非目标，回退一次性执行

**选择**：Windows 上 `!` 正常执行并流式显示输出，但**不传递工作目录**（每条命令均以工作根为起始目录），wrap 不注入 sentinel。

**理由**：C3 使 POSIX wrap 格式在 `cmd.exe` 上不可用；为 Windows 设计等价 wrap/parse（`echo %ERRORLEVEL%` + `cd` 输出解析）需要独立实现和独立测试矩阵，超出本 change 范围。执行与输出仍必须工作，保证「不静默失败」。

## Risks / Trade-offs

- [放弃环境变量保留] → 与 Claude Code 一致，用户明确选择。若后续确有需求，可在独立 change 引入 `CLAUDE_ENV_FILE` 等价机制（每命令执行前 source 一个 env 快照文件）。
- [cwd sentinel 误判] → sentinel 只负责 cwd 回传；最坏结果是该次 cwd 取错并退回上次值，不影响完成判定与退出码（二者来自进程状态）。
- [`cd` 到已删除目录导致下条命令 spawn 失败] → spawn 失败时以工作根重试一次，并向聊天区报错（spec「失败可诊断」）。
- [多端同时 `!`] → 每命令独立进程，天然并行；generation 归块保证不串块。起始目录的采纳按完成顺序串行化（见 Open Questions）。
- [run 外事件发布与 run 内 seq 竞争] → `session_seq_counter` 是 `AtomicU64`，buffer 写入持 `RwLock`，与 `DaemonEventSink` 现有做法一致。
- [长时间运行的命令占用资源] → 流式 + 可中断 + `CommandSessionManager` 的 idle reap（15 min）兜底；不再有 120s 固定超时。
- [旧 session 的 ShellState 残留] → 跟随 session 删除清理；`/clear` 产生的旧 session 若未删除，靠惰性清理（下次访问同名 session 时重置），不加定时器。

## Migration Plan

1. 新增 daemon shell 管理器 + 2 路由 + 事件种类（纯增量，不影响既有路径）。
2. TUI `!` 分发切换到 API；移除本地 `run_bang_command`。
3. Web `Composer` 接入 `!`。
4. 回滚：三处均为独立改动，revert 对应提交即可；无数据迁移、无 schema 变更。

## Open Questions

- **并行命令的起始目录采纳顺序**：A=`cd a`、B=`cd b` 并行时，谁后完成谁的 cwd 生效。这与 shell 串行语义不同，但并行是用户显式行为（连续快速输入两条 `!`）。build 期按「完成顺序」实现并在 UI 无特殊提示；若实际使用中出现困惑，可改为「仅采纳最后发起且成功的那条」。不改变 spec。
- `$SHELL` 不可用时是否回退到 `/bin/sh` 而非报错？当前选择报错（spec「启动失败可见」）。build 期可调整，不影响 spec。
