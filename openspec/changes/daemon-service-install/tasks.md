# Tasks

## 1. 服务模式与 CLI

- [ ] 1.1 `src/cli/args.rs`：`DaemonCommands` 新增 `Serve { service: bool }`（或在现有 `Daemon` 变体加 `--service` flag）；`daemon::run` 增加 `service_mode: bool` 参数，`shutdown_signal` 中 `service_mode` 分支只监听 Ctrl-C/SIGTERM 与 `shutdown_notify`，跳过 idle/client-bound 逻辑。验证：集成测试——以 `service_mode=true` 启动、不发任何请求、把 `THIN_CLIENT_IDLE_TIMEOUT_SECS` 调小，daemon 仍存活；`false` 时行为与现状一致（现有测试通过）。
- [ ] 1.2 `src/daemon/service.rs`：`fn plist_path() -> PathBuf`、`fn unit_path() -> PathBuf`、`fn render_plist(exe: &Path, env: &BTreeMap<String,String>, log_dir: &Path) -> String`、`fn render_unit(exe: &Path, env: &BTreeMap<String,String>) -> String`、`fn install_env_allowlist() -> BTreeMap<String,String>`（`PATH/HOME/WGENTY_HOME/HTTP_PROXY/HTTPS_PROXY/NO_PROXY/LANG`）；`pub fn install() -> Result<ServiceInstallReport>`（校验 `Settings::load_read_only()`、`current_exe().canonicalize()`、按平台写文件 + `launchctl bootout`/`bootstrap` 或 `systemctl --user daemon-reload/enable --now`；Windows 打印手动说明返回 Ok）；`pub fn uninstall() -> Result<()>`；`pub fn status() -> Result<ServiceStatus>`。验证：单测——渲染的 plist 含 `KeepAlive`、`ThrottleInterval`、`ProgramArguments[0]` 为绝对路径、`EnvironmentVariables` 只含白名单键、不含 `daemon.token` 内容；渲染的 unit 含 `Restart=on-failure` 与 `daemon serve --service`；settings 损坏时 `install` 返回 Err 且未写文件（用临时 `WGENTY_HOME`）。
- [ ] 1.3 `src/cli/args.rs` + `daemon_admin.rs`：新增 `DaemonCommands::{InstallService, UninstallService, ServiceStatus}` 接到 1.2；输出路径、label、解析到的 exe 与（Linux）`loginctl enable-linger` 提示。验证：`cargo check`；`wgenty-code daemon service-status` 在未安装时输出 `not installed`。

## 2. 电源断言

- [ ] 2.1 `src/daemon/power.rs`：`pub struct SleepInhibitor` 持 `Mutex<Option<Child>>`；`fn acquire(daemon_pid: u32) -> Option<Child>`（macOS `caffeinate -dims -w pid`；Linux `systemd-inhibit --what=sleep --who=wgenty-code --why=... --mode=block -- true`；其他平台/命令缺失 → `None` + warn）；`pub fn on_active_count_change(&self, n: usize)`：0→1 acquire、1→0 kill；`Drop` 时 kill。验证：单测（macOS）——`on_active_count_change(1)` 后有子进程、`(0)` 后子进程退出；`PATH` 清空时 acquire 返回 None 不 panic。
- [ ] 2.2 `RunRegistry` 新增 `set_active_count_hook(Arc<dyn Fn(usize) + Send + Sync>)`，在 `claim`/`finish`/`cancel` 后以当前活跃数调用；`DaemonState` 构造时把 `SleepInhibitor` 接上。验证：单测——两次 claim 一次 finish 触发 `2,1`，再 finish 触发 `0`；集成——`POST /sessions/:id/run` 后 `pgrep -f caffeinate.*-w <daemon_pid>` 存在，turn 结束后消失。

## 3. 睡眠中断与唤醒自愈

- [ ] 3.1 `src/daemon/run_loop.rs`：新增纯函数 `pub(crate) fn classify_sleep_interrupt(last_event: (Instant, SystemTime), now: SystemTime, threshold: Duration) -> bool`（墙钟差 − 单调差 > threshold）；`DaemonEventSink` 记录最近事件时刻；`run_session_turn` 在 `Err(RuntimeError::Stream*)` 分支调用分类，命中则 `publish_turn_error_kind(msg, Some("sleep_interrupted"))` 并让 `Stop` hook 的 `error_summary = "sleep_interrupted: ..."`（依赖 `daemon-turn-host-alignment` 的 `fire_stop` 已存在；若该 change 尚未落地，本任务只做 `turn_error.kind`，hook 部分留 TODO 并在本 change 的 tasks 中注明）。验证：单测——`last=(t0, w0)`，`now = w0 + 10min` 而单调只过 1s → true；墙钟与单调同步 → false；`SystemTime` 回拨 → false。
- [ ] 3.2 `publish_turn_error` 增加 `kind: Option<&str>` 变体，载荷 `{"message", "kind"?}`；前端 `web/src/api/types.ts` 的 `TurnError` 事件类型加可选 `kind`。验证：集成——注入 provider 500 时 `turn_error.kind` 缺省；模拟睡眠（测试中手动推进 `SystemTime` 依赖）时 `kind == "sleep_interrupted"`。
- [ ] 3.3 `src/utils/discovery.rs`：heartbeat 循环改用 `MissedTickBehavior::Skip`（或 `Delay`）避免唤醒后 burst；tick 时若 `now - last_write > 2 × HEARTBEAT` 则 `tracing::info!` 并立即写入。验证：单测——用 `tokio::time::pause` 跳过多个周期后只发生 1 次写入而非 N 次。

## 4. 文档与验证

- [ ] 4.1 `docs/API.md` 或新 `docs/DAEMON-SERVICE.md`：安装/卸载/状态命令、服务模式语义、电源策略（合盖仍睡、常驻需机器不睡）、Windows 手动步骤、日志路径、与 `daemon stop`/`kill_predecessor` 的关系。`CHANGELOG.md` 新增 `feat(daemon): install as LaunchAgent/systemd user service with sleep inhibition and wake self-heal`。验证：文档存在且命令可复制执行。
- [ ] 4.2 macOS 手动场景：`install-service` → `launchctl print` 显示运行 → 重启机器 → 登录后 daemon 自动拉起且发现文件心跳新鲜 → 发起一个 run 期间 `caffeinate` 存在 → `daemon stop` 后不被拉起 → `uninstall-service` 清理干净。验证：每步命令输出记录在 PR 描述。
- [ ] 4.3 `cargo fmt` + `cargo clippy --all-targets -- -D warnings` 零 warning；`cargo test -p wgenty_code daemon::service` / `daemon::power` / `discovery` / `run_loop` 全绿；`cargo test --all` 全绿。`openspec validate daemon-service-install --strict` 通过。验证：命令零 error。
