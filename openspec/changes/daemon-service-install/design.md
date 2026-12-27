# Design

## Context

见 proposal.md「Why」。与实现直接相关的现状：

- **退出策略集中在 `daemon::run` 的 `shutdown_signal`**（`src/daemon/mod.rs:222`–）：`hosted_web`（unowned + `web/dist`）→ 只 Ctrl-C；client-bound（`spawned_by`）→ 客户端清零后 `CLIENT_BOUND_GRACE_SECS` 退出；否则 → `THIN_CLIENT_IDLE_TIMEOUT_SECS` 无活动退出。
- **daemon 入口**：`Commands::Daemon { host, port, spawned_by }`（`src/cli/args.rs:90`），`daemon_admin.rs` 有 `status/stop/kill_predecessor`。
- **发现文件**：`crate::utils::discovery::spawn_discovery_writer(port, token)` 每 30s 写 `~/.wgenty-code/daemon.json`，干净退出时删除。
- **活动 run**：`RunRegistry`（`run_loop.rs:982`）有 `claim/finish/cancel/is_active/active_run_id`，天然可挂 0→1/1→0 回调。
- **流中断**：`ApiLlmPort` 走 `stream_with_retry`（`agent/runtime/stream.rs:40`），有 `stream_idle_timeout_secs`；超时分类为 `StreamIdleTimeout` 一类 `RuntimeError`，`run_session_turn` 统一 `publish_turn_error(error.to_string())`。
- **turn_error 载荷**：`SessionEventKind::TurnError`，载荷目前只有 `message`。
- **平台**：macOS 有 `caffeinate`（系统自带）；Linux `systemd-inhibit` 随 systemd；Windows 本 change 不做。

## Goals / Non-Goals

**Goals:**
- 一条命令安装/卸载/查询常驻服务，机器重启后自动拉起，不提权、不写 token。
- 服务模式下退出语义简单可预期。
- run 期间防空闲睡眠，helper 缺失不致命。
- 睡眠中断可被识别并标记，唤醒后 UI 立即可连。

**Non-Goals:**
- 不做 Windows 服务安装。
- 不做"合盖不睡"（需要外部电源与 clamshell 模式，OS 限制）。
- 不做远程唤醒、跨主机。
- 不改变非服务模式的任何退出策略。

## Decisions

### D1. 服务模式用显式标志 `daemon serve --service`，而非推断"由 launchd/systemd 启动"

**选择**：`DaemonCommands` 新增 `Serve { service: bool }`（或 `Daemon { ..., service: bool }`），`--service` 传给 `daemon::run` 的新参数 `service_mode: bool`；`shutdown_signal` 中 `service_mode` 优先于 `hosted_web`/client-bound/idle 三条分支，只监听 Ctrl-C/SIGTERM 与 `shutdown_notify`。

**理由**：显式标志可被 `ps` 看到、可在日志中确认、可在手动测试时复现；靠环境变量（launchd 会设 `XPC_SERVICE_NAME`）推断脆弱且不可测。

**备选**：*检测 `XPC_SERVICE_NAME` / `INVOCATION_ID`*。否决：不可显式覆盖，测试困难。

### D2. 单元文件模板放在 `src/daemon/service.rs`，路径与 label 固定

**选择**：
- macOS：label `dev.wgenty.code.daemon`，路径 `~/Library/LaunchAgents/dev.wgenty.code.daemon.plist`；`ProgramArguments[0]` = `std::env::current_exe()` 的绝对路径；`EnvironmentVariables` = 安装时 shell 的 `PATH`/`HOME`/`WGENTY_HOME`/`HTTP(S)_PROXY`/`NO_PROXY`/`LANG`（白名单，不是全量 env）；`KeepAlive { SuccessfulExit: false }`、`RunAtLoad true`、`ThrottleInterval 10`、`StandardOutPath/ErrorPath` = `~/.wgenty-code/logs/daemon-service.{out,err}.log`。安装 = 写文件 + `launchctl bootout`（忽略不存在）+ `launchctl bootstrap gui/<uid> <plist>`。
- Linux：unit `wgenty-code-daemon.service`，路径 `~/.config/systemd/user/`；`ExecStart=<exe> daemon serve --service --host 127.0.0.1`；`Restart=on-failure`、`RestartSec=5`；`systemctl --user daemon-reload && enable --now`；提示 `loginctl enable-linger`。
- 安装前：`Settings::load_read_only()` 校验；`current_exe` 解析失败则报错。
- 卸载：bootout/disable + 删文件；不碰 `~/.wgenty-code/`。
- 状态：`launchctl print` / `systemctl --user show` 解析 pid 与 state；文件不存在 → `not installed`。

**理由**：label 固定便于卸载与 `KillPredecessor` 共存；`SuccessfulExit: false` 让 `daemon stop`（正常退出）不会立即被拉起，而非零退出会；`EnvironmentVariables` 白名单避免把安装 shell 的敏感变量整体写入文件。

**备选**：*写入完整 env*。否决：可能含 API key。

### D3. 电源断言用子进程而非 FFI

**选择**：`src/daemon/power.rs` 的 `SleepInhibitor::acquire() -> Option<Child>`：macOS `caffeinate -dims -w <daemon_pid>`（不持有 stdin，daemon 退出即随之退出）；Linux `systemd-inhibit --what=sleep --who=wgenty-code --why="agent run in progress" --mode=block -- true`（长驻子进程，kill 即释放）。`RunRegistry` 增加 `on_active_count_change: Arc<dyn Fn(usize) + Send + Sync>`，`PowerGuard`（`Arc<Mutex<Option<Child>>>`）在 0→1 时 acquire、1→0 时 `kill()`。`Child` 退出（helper 被人 kill）时 `try_wait` 清理，下次 0→1 重新 acquire。

**理由**：无新 crate、无 unsafe FFI、跨平台一致；子进程生命周期由 daemon 控制。

**备选**：*macOS 用 `IOReturn`/`IOPMAssertionDeclareUserActivity` FFI*。否决：需要 `core-foundation` 依赖与 unsafe，收益不大。

### D4. 睡眠中断判定 = 墙钟跳变 + 流错误

**选择**：`run_session_turn` 在 `run_agent_loop` 前记录 `last_tick = Instant::now()`/`last_wall = SystemTime::now()`；`DaemonEventSink` 在每个 runtime 事件（含 text delta）更新这两个值。当 `run_agent_loop` 返回 `Err(RuntimeError::Stream{..})` 且 **最近一次事件之后** `SystemTime` 相对 `Instant` 的差值跳变 > 阈值（取 `max(60s, stream_idle_timeout_secs)`）时，分类为 `sleep_interrupted`。实现为 `fn classify_sleep_interrupt(last: (Instant, SystemTime), now_wall: SystemTime) -> bool`（纯函数，可单测）。

**理由**：`Instant` 在 macOS/Linux 睡眠时是否前进不一致（macOS 不含睡眠时间，Linux `CLOCK_MONOTONIC` 不含），用两者差值能可靠检测跳变。

### D5. `turn_error` 载荷新增 `kind`，并复用 `Stop` hook 的 `error_summary`

**选择**：`publish_turn_error` 增加 `publish_turn_error_kind(msg, kind: Option<&str>)`，载荷 `{"message", "kind"}`；普通错误 `kind` 省略。`Stop` hook 的 `error_summary` 写 `"sleep_interrupted: <msg>"`。

**理由**：向后兼容（新增可选字段）；后续自动化据此记 missed run。

### D6. 唤醒检测放在 discovery writer

**选择**：`spawn_discovery_writer` 的循环里记录 `last_write: SystemTime`；tick 时若 `now - last_write > 2 * HEARTBEAT` → `tracing::info!("clock jump detected; refreshing discovery")` 并立即写。其实每个 tick 都写，所以本条主要是**把 tick 间隔从 `interval(30s)` 改为 `loop { sleep(30s); write() }` 以避免 tokio `interval` 的 burst catch-up（默认 `MissedTickBehavior::Burst` 会在唤醒后连发多次）；设 `MissedTickBehavior::Skip`（或 `Delay`）。

**理由**：唤醒后 burst 写入无意义且日志噪声；单次立即写已足够。

## Risks / Trade-offs

- [`KeepAlive` 遇配置损坏 → 无限重启] → 安装前校验 settings；`ThrottleInterval=10`/`RestartSec=5`；`SuccessfulExit=false`；日志落盘便于排查。
- [`current_exe` 在 npm 安装的 shim 场景指向 shim 而非真实二进制] → 安装时解析 `current_exe` 并 `canonicalize`；若结果是 shell shim（npm `bin/wgenty-code`），`launchctl` 下 shim 可能找不到 node——文档说明并要求 `install-service` 打印解析到的路径让用户确认。
- [caffeinate 子进程残留] → `-w <pid>` 绑定 daemon pid；`Drop` 时 kill；测试断言 run 结束后子进程退出。
- [systemd-inhibit 在无 systemd 会话环境（如 SSH 无 logind）失败] → `acquire` 返回 `None` 并 warn。
- [睡眠判定误报：NTP 大幅校正时钟] → 阈值 60s 起；误报只影响 `kind` 标签，不影响错误处理路径。
- [服务模式与 `kill_predecessor` 冲突：TUI 启动时发现文件失效会 kill 旧 daemon？] → `kill_predecessor` 只在用户显式 `daemon start` 时调用；TUI 复用逻辑走发现文件。`daemon stop` 对服务模式 daemon 发 SIGTERM 后 launchd 会因 `SuccessfulExit=false` 不重启——符合预期；但用户若希望"停止但保留开机自启"，需 `uninstall-service` 或 `launchctl disable`，文档说明。

## Migration Plan

- 无数据迁移。`install-service` 幂等：重复运行 = 覆盖 unit + 重新 bootstrap。
- 回滚：`uninstall-service`。

## Open Questions

- 无。
