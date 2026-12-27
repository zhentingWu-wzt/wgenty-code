# Proposal

## Why

Orca 式 bot 要求宿主机上的 agent 服务**常驻**，用户不在时自动化才能按时触发。目前 daemon 是"按需拉起 + 空闲退出"模型：unowned daemon 在 `THIN_CLIENT_IDLE_TIMEOUT_SECS` 无活动后自退，client-bound daemon（`--spawned-by web|tui|desktop`）在最后一个客户端离开 `CLIENT_BOUND_GRACE_SECS` 后自退；没有任何 launchd/systemd 安装能力，机器重启后不会自动拉起。此外睡眠/唤醒会导致进行中的流式请求中断，当前只表现为通用 `turn_error`，没有区分"睡眠中断"与其他错误，也没有唤醒后的心跳自愈。参考 `docs/design/2026-12-27-orca-bots-reference.md` Phase A.4–A.5 与开放问题 5/6。

## What Changes

- **`daemon install-service` / `uninstall-service` / `service-status`**：生成并加载系统服务单元——macOS LaunchAgent（`~/Library/LaunchAgents/<bundle-id>.daemon.plist`，`gui/<uid>` 域，`KeepAlive`，显式 `EnvironmentVariables` 继承安装时的 PATH/HOME/WGENTY_HOME 等，**不带** `--spawned-by`）；Linux systemd user unit（`~/.config/systemd/user/<unit>.service`，`Restart=on-failure`，`loginctl enable-linger` 提示）；Windows 本 change 不做（文档说明手动方式）。服务以 `wgenty-code daemon serve --service` 启动。
- **`daemon serve --service` 模式**：禁用 idle auto-exit 与 client-bound 退出，只响应 `daemon stop`/SIGTERM；服务模式下仍遵守 `hosted_web` 等既有逻辑。
- **电源：run 期间防空闲睡眠**：daemon 持有一个"活动 run 计数"，从 0 → 1 时获取电源断言（macOS：`caffeinate -dims -w <pid>` 子进程或 `IOReturn` 断言，Linux：`systemd-inhibit --what=sleep --who=wgenty-code --why="agent run in progress" --mode=block` 子进程），回到 0 时释放。合盖仍睡（文档说明）。
- **睡眠中断识别**：`run_session_turn` 检测"流式请求在无数据状态下超过阈值且系统单调时钟/墙钟出现大跳变"或 reqwest 的连接被系统挂起后重置，归类为 `turn_error` 的 `kind: "sleep_interrupted"`（事件载荷新增可选 `kind` 字段），不同于普通网络错误。
- **唤醒自愈**：discovery 心跳写入前检查墙钟与上次心跳差值，若超过 2× 心跳周期则视为刚唤醒——立即重写发现文件并刷新 `heartbeat_at`；进行中的 run 若因睡眠中断结束，`Stop` hook（`daemon-turn-host-alignment` 已引入）的 `stop_reason = "error"`，且 `turn_error` 的 `kind = "sleep_interrupted"`，供后续自动化记录 missed run。
- **不变**：现有 idle 退出策略在非服务模式下完全不变；发现文件格式不变；`--spawned-by` 语义不变。

## Capabilities

### New Capabilities

- `daemon-service-lifecycle`: 把 daemon 安装为 OS 级常驻服务（LaunchAgent / systemd user unit）、卸载、查询状态；服务模式下的退出策略；run 期间的防空闲睡眠断言。

### Modified Capabilities

- `daemon-session-orchestration`: 「daemon 可发现部署」补充——唤醒后 SHALL 立即刷新发现文件心跳；「向后兼容」补充——`--service` 模式 MUST NOT 改变非服务模式行为。
- `hook-lifecycle-complete`: 「Stop」条目补充——睡眠中断导致的 turn 结束 SHALL 触发 `Stop` 且 `stop_reason = "error"`、上下文 `error_summary` 标明 sleep interrupted（依赖 `daemon-turn-host-alignment` 先落地）。

## Impact

- **后端**：新增 `src/daemon/service.rs`（单元文件生成、安装/卸载、状态）、`src/daemon/power.rs`（活动 run 计数 + 平台电源断言子进程）、`src/daemon/mod.rs`（`--service` 模式分支、活动计数接入 `RunRegistry` claim/finish）、`src/daemon/run_loop.rs`（睡眠中断分类）、`src/utils/discovery.rs`（唤醒检测）、`src/cli/daemon_admin.rs` + `src/cli/args.rs`（3 个子命令）。
- **依赖**：无新 crate；macOS 调用系统 `caffeinate`，Linux 调用 `systemd-inhibit`（不存在时 `tracing::warn` 并跳过，不失败）。
- **平台**：macOS/Linux 实现并测试；Windows 本 change 输出文档（手动任务计划程序）。
- **安全**：plist/unit 中不写 token；daemon 启动后仍按现有逻辑生成 `daemon.token`（0600）。服务以当前用户身份运行（LaunchAgent `gui/<uid>` / systemd `user`），不提权。
- **风险**：`KeepAlive` + 配置错误会导致无限重启循环——安装时先以 `--service --check-config` 前置校验 settings 可加载，unit 中加 `ThrottleInterval=10`（macOS）/ `RestartSec=5`（Linux）。
