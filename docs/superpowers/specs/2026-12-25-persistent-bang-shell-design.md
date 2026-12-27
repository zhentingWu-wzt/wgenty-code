---
comet_change: persistent-bang-shell
role: technical-design
canonical_spec: openspec
---

# Design Doc: persistent-bang-shell

`! <command>` bash 模式的 daemon 化重构：每条命令一个进程、流式输出、可中断、工作目录跨命令传递、TUI/Web 双端一致。canonical spec 见 `openspec/changes/persistent-bang-shell/specs/`。

## 1. 现状与问题

`!` 模式目前只存在于 TUI，且是「一次性 spawn + 等全量输出」：

- `src/tui/app/input.rs` 的 `run_bang_command`：`tokio::spawn` + `shell_command_captured` + 120s 固定超时，输出作为 System 消息一次性展示 → 不流式、不可中断
- 起始目录取 daemon 进程 CWD（`std::env::current_dir()`）→ 绑定 worktree 的 session 会在错误目录执行
- Web 端完全没有该功能

用户期望的是 Claude Code 式 bash 模式：输出边跑边出、可随时打断、工作目录在命令间传递、TUI 与 Web 行为一致。

## 2. 架构

```
TUI / Web ──"! ls"──▶ POST /api/v1/sessions/:id/shell {command}
                          │ 校验非空 → SessionShellManager::run_command(sid, cmd)
                          │   ├─ gen = generation.fetch_add(1)
                          │   ├─ cwd = state.cwd（初值 effective_session_root(sid)）
                          │   ├─ CommandSessionManager::spawn(wrap_bang_command(cmd), cwd, mode)
                          │   └─ tokio::spawn(reader)
                          ▼                                    │
                   {generation} ◀──┐                          │ read_incremental(150ms, max_chars=0)
                                    │                          │ publish shell_output{gen, command, chunk}
                                    │                          ▼
   GET /sessions/:id/events ◀── session_event_hub ◀── SessionEvent{seq, kind: ShellOutput}
        │                                                          ▲
        │  TUI server_side.rs → AppEvent::ShellOutput             │  进程退出：
        │  Web sessionRunner.ts → shellBlocks[gen]                │  exit_code 来自进程状态
        ▼                                                          │  cwd 来自 sentinel（仅此职责）
   按 generation 建块 → 累加 chunk → [exit code N] ────────────────┘
```

### 2.1 组件与职责

| 单元 | 职责 | 依赖 |
|---|---|---|
| `SessionShellManager`（`src/daemon/shell.rs`，新增） | per-session `ShellState`（cwd / generation / running）、spawn、reader 循环、cwd 三规则、cancel、cleanup | `CommandSessionManager`、`DaemonState` 访问器 |
| `wrap_bang_command` / `split_cwd_sentinel`（shell.rs，纯函数） | POSIX wrap：保留 `$?`、尾打印 `\x01CWD:<path>\x03`；解析时剥离 sentinel 还原 body | 无 |
| `publish_session_event`（daemon 内辅助函数） | run 外发布：`session_seq_counter` + `session_buffer` + `session_event_hub`（全局单实例，`run_id` 空串） | `DaemonState` 既有访问器 |
| `SessionEventKind::ShellOutput`（run_loop.rs） | 新事件变体；载荷 `{generation, command, chunk, exit_code, cwd_reset}` | — |
| `POST /api/v1/sessions/:id/shell` 与 `/shell/cancel`（routes.rs） | 执行 / 中断；空命令 400；返回 `{generation}` | `SessionShellManager` |
| TUI：`input.rs` 分发、`client.rs` 2 方法、`server_side.rs` 映射、`event.rs` 建块、`event_key.rs` ESC | 只做识别 `!`、调 API、按 generation 建块渲染 | tui client |
| Web：`Composer.tsx` 识别、`client.ts` 2 方法、`sessionRunner.ts` 归块、`sessionStore.ts` 状态、`ChatView.tsx` 渲染 | 同上 | `DaemonClient` |

### 2.2 关键数据结构

```rust
// src/daemon/shell.rs
pub struct SessionShellManager {
    states: RwLock<HashMap<String, ShellState>>,
}
struct ShellState {
    cwd: RwLock<PathBuf>,                 // 初值 effective_session_root(sid)
    generation: AtomicU64,                // 每命令 +1，单调
    running: Mutex<HashMap<u64, u64>>,    // generation → proc_id
}

// 载荷（shell_output 事件 data）
{
  "generation": 3,
  "command": "ls -la",
  "chunk": "total 0\n",
  "exit_code": null,       // 首个/中间事件为 null；结束事件携带
  "cwd_reset": null        // 仅越界重置时携带，值为重置后的 root 路径
}
```

### 2.3 wrap 与 sentinel

```sh
{ <command>
}
__c=$?
printf '\n\x01CWD:%s\x03\n' "$PWD"
exit $__c
```

- `{ … }` 组合命令保留多行输入的语义；`__c=$?` 捕获原始退出码后由 `exit $__c` 透传 → daemon 从**进程状态**读 `exit_code`，不从文本解析
- sentinel 只有一个职责：把结束时的 `$PWD` 带回 daemon。即使命令输出含 `\x01CWD:` 字面量，`split_cwd_sentinel` 只匹配**最后一个** `\x01CWD:…\x03`，最坏结果是 cwd 取错并退回上次值，不影响完成判定与退出码

## 3. 工作目录传递规则（对齐 Claude Code）

| 情形 | `state.cwd` 变化 | 客户端提示 |
|---|---|---|
| 退出 0 且结束目录 ∈ 工作根（或附加工作目录） | 采纳为新起始目录 | 无 |
| 退出 非 0（含被中断） | 不变 | 无 |
| 退出 0 但越出工作根 | 重置为工作根 | 结束事件带 `cwd_reset: "<root>"` |

- 起始 cwd 初值 = `state.effective_session_root(session_id)`，修复现有 `std::env::current_dir()` 的 worktree bug
- 越界判定用 `canonicalize` 后的 `starts_with`；比较双方先规范化，避免 symlink 与 `..` 误判
- 中断（`cancel`）视为非零退出：不采纳 cwd

## 4. 错误处理

- **空命令**：路由层 400，不进 manager
- **spawn 失败**（典型：`cd` 到已删除目录）：以工作根为起始目录重试一次；仍失败则发布 `shell_output`（`exit_code: -1`、`chunk` 为可读错误）而非静默吞掉（spec「失败可诊断」）
- **`$SHELL` 不可用**：报错（spec「启动失败可见」），不静默回退 `/bin/sh`；build 期可调整，不影响 spec
- **sentinel 缺失**（Windows 或异常退出）：cwd 不变，输出原样透传
- **session 删除 / 归档**：`cleanup(sid)` 终止全部运行中命令并移除 `ShellState`
- **`/clear` 产生旧 session 残留**：惰性清理——下次访问同名 session 时重置，不加定时器

## 5. 并发与生命周期

- **并行命令**：每命令独立进程 + 独立 reader task；`read_incremental` offset 天然 per-process，无需排队
- **多端同时 `!`**：两端各自调 API，事件经全局 hub 广播；客户端**按 generation 归块**（不是「只接受本地发起的 gen」），保证 TUI 发起的命令在 Web 也可见
- **中断**：`kill_session(proc_id)` 精确到单条命令，不影响并行命令
- **长时间运行**：流式 + 可中断 + `CommandSessionManager` idle reap（15 min）兜底；**移除 120s 固定超时**
- **seq 竞争**：`session_seq_counter` 是 `AtomicU64`，buffer 写入持 `RwLock`，与 `DaemonEventSink` 现有做法一致；run 内外事件共用同一 seq 空间，`after=N` 重放自然包含 `shell_output`
- **`ShellState` 生命周期**：首次 `!` 惰性创建；随 session 删除清理

## 6. TUI / Web 接入

### 6.1 `!` 识别（两端一致）

- 输入 trim 后以 `!` 开头即判定；`!ls` 与 `! ls` 等价（去 `!` 后 ltrim）
- 裸 `!`（无命令）→ 显示用法提示，不调 API
- 只有**首行**以 `!` 开头才分流；非首行的 `!` 视为普通文本

### 6.2 渲染（按 generation 建块）

- 首个某 generation 的事件到达时以 `command` 建块（`$ {command}`）
- 后续同 gen 事件追加 `chunk`，原地累加
- 结束事件：追加 `[exit code N]`；被中断显示 `^C`；`cwd_reset` 存在时追加 `Shell cwd was reset to …`
- 块完成后忽略同 gen 的后续事件

## 7. 测试策略

| 层 | 内容 |
|---|---|
| daemon 纯函数 | `wrap_bang_command`：`$?` 保留、多行命令；`split_cwd_sentinel`：正常、输出含 `\x01CWD:` 字面量、sentinel 截断、无 sentinel |
| daemon manager | cwd 三规则、两会话隔离、起始 cwd 取 `effective_session_root`、spawn 失败回退重试、cleanup 终止进程、`/clear` 后旧 session 惰性清理 |
| daemon 事件 | `publish_session_event`：run 外与 run 内事件共用 seq 且单调、`after=N` 重放包含 run 外事件 |
| daemon 路由 | 鉴权、空命令 400、SSE 可订阅 `shell_output`、`after=N` 重放、两条并行命令 generation 不串 |
| TUI | `server_side` 映射与载荷解析；`event.rs` 按 gen 建块/累加/退出码/`^C`/cwd_reset/完成后忽略/并行不串块 |
| Web | Composer 对 `!ls` / `! ls` / 裸 `!` / 非首行 `!` 的分流；sessionRunner 建块/累加/完成/并行不串块 |
| 门槛 | `cargo fmt` + `cargo clippy --all-targets -- -D warnings`；`cargo test --all`；web `vitest` + `tsc --noEmit`；`openspec validate --strict` |

## 8. 平台边界

- **POSIX**：完整支持（执行、流式、cwd 传递、中断）
- **Windows**：非目标。`!` 必须执行并显示输出（不静默失败），但**不传递工作目录**——wrap 不注入 sentinel，每条命令均以工作根为起始目录
- 平台分支在 `wrap_bang_command` 的调用点（是否注入 sentinel）与 `split_cwd_sentinel` 的调用点（是否解析）两处 `cfg!` 守卫

## 9. 已推翻方案记录

| 方案 | 否决原因 |
|---|---|
| TUI 本地持久 shell（原型已跑通） | 两端两份实现、行为漂移；Web 端本就只能经 daemon |
| 作为 agent 工具暴露 | 经过权限策略/guardian 链路，与「`!` 不走 agent」语义冲突 |
| 持久 shell + sentinel 判完成 + 中断 kill+重建 | 全部复杂度只为换 env 保留，而 Claude Code 官方明确 env 不跨命令保留；sentinel 误判会级联卡死 reader |
| 持久 shell + 每命令 PID 文件精确 kill | 复杂度高一个数量级，Windows 仍需降级 |
| 复用全局事件流 `GET /api/v1/events` | 需要 per-session 过滤信封；Web 端 `global_event_to_app_events` 目前只处理 todos/background |

## 10. 风险与缓解

- [放弃 env 保留] → 与 Claude Code 一致，用户明确选择；后续如需可在独立 change 引入 `CLAUDE_ENV_FILE` 等价机制
- [sentinel 误判] → sentinel 只负责 cwd 回传；最坏结果是该次 cwd 取错并退回上次值，不影响完成判定与退出码
- [`cd` 到已删除目录] → spawn 失败以工作根重试一次并向聊天区报错
- [多端同时 `!`] → 每命令独立进程；generation 归块保证不串块
- [run 外事件发布与 run 内 seq 竞争] → 与 `DaemonEventSink` 同一并发模型，无新锁序
- [长时间运行占用资源] → 流式 + 可中断 + idle reap 兜底
- [并行命令 cwd 采纳顺序] → 按「完成顺序」实现；并行是用户显式行为，若实际使用中产生困惑可改为「仅采纳最后发起且成功的那条」，不改变 spec

## 11. 明确不做

- 环境变量跨命令保留（含 `CLAUDE_ENV_FILE` 等价机制）
- bang 命令历史（↑）
- 输出进对话上下文 / 持久化到 transcript / usage 统计
- REPL 式 stdin 交互
- 修改 agent 侧 `start_shell_session` / `run_shell_command` 行为

## 12. Implementation Divergence（verify 阶段记录，用户选项 A，2026-12-27）

实现与 delta spec 的两处偏差，均为实现层改进，归档时同步主 spec 措辞：

1. **`command` 字段携带频率**：设计 §2.2 与 delta spec 写「仅首事件携带」，实现为**每个事件都携带**——让晚于命令启动才订阅的客户端（Web 常驻 hook / TUI 重连）也能建立输出块。final review 确认为有意超集。
2. **载荷新增 `cancelled: bool`**：设计未包含；实现新增以区分「用户中断 → `^C`」与「信号死亡 → `[terminated by signal]`」（后者经 `session_manager.rs` 的 `unwrap_or(-1)` 归一后实际不可达，字段为防御性契约）。

delta spec `daemon-session-orchestration` 的载荷句已按上述更新；`generation` 补「同一会话内不归零」契约（final review I-1 修复时在 `routes.rs` 注释中固化的语义）。
