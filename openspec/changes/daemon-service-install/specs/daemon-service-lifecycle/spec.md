# Spec Delta

## Purpose

把 daemon 安装为操作系统级常驻服务，使自动化在用户不在场时也能按时触发；服务模式不因空闲退出，run 期间防止空闲睡眠，唤醒后自愈。

## ADDED Requirements

### Requirement: Install as a user-level service

`wgenty-code daemon install-service` SHALL generate and load a per-user service unit that runs `wgenty-code daemon serve --service` (no `--spawned-by`), running as the installing user without privilege escalation. Installation SHALL first validate that settings load and MUST NOT write the API token into the unit. Windows is out of scope; the command SHALL print manual instructions instead.

#### Scenario: Install refuses when settings are broken

- **WHEN** `settings.json` fails to load
- **THEN** `install-service` exits non-zero before writing any unit file
- **AND** prints the load error

#### Scenario: Windows prints manual guidance

- **WHEN** the user runs `install-service` on Windows
- **THEN** the command exits 0 after printing Task Scheduler instructions
- **AND** no file is written outside the wgenty data directory

### Requirement: Service unit layout per platform

On macOS the unit SHALL be a LaunchAgent plist under `~/Library/LaunchAgents/` (`gui/<uid>` domain, `KeepAlive`, explicit `EnvironmentVariables` carrying the installing shell's `PATH`/`HOME`/`WGENTY_HOME`/proxy variables, `ThrottleInterval`). On Linux it SHALL be a systemd user unit under `~/.config/systemd/user/` (`Restart=on-failure`, `RestartSec`, `WantedBy=default.target`) and the output SHALL advise `loginctl enable-linger`.

#### Scenario: Install on macOS

- **WHEN** the user runs `wgenty-code daemon install-service` on macOS
- **THEN** a LaunchAgent plist is written and loaded
- **AND** `launchctl print gui/<uid>/<label>` shows the daemon running under `wgenty-code daemon serve --service`
- **AND** the plist contains no `--spawned-by` and no token value

#### Scenario: Install on Linux

- **WHEN** the user runs `wgenty-code daemon install-service` on Linux with systemd available
- **THEN** a user unit is written, enabled and started
- **AND** the output advises running `loginctl enable-linger <user>`

### Requirement: Uninstall and status

`daemon uninstall-service` SHALL stop and remove the unit it installed (by its label/unit name) and leave user data untouched. `daemon service-status` SHALL report installed/running/pid/last-exit for the unit.

#### Scenario: Uninstall removes the unit

- **WHEN** the user runs `uninstall-service`
- **THEN** the unit file is removed and the daemon process started by it is stopped
- **AND** `~/.wgenty-code/` contents are untouched

#### Scenario: Status reflects the unit

- **WHEN** the service is installed and running
- **THEN** `service-status` prints `installed`, `running`, and the daemon pid

### Requirement: Service mode never idles out

When started with `--service`, the daemon SHALL NOT apply the thin-client idle timeout nor the client-bound grace exit; it SHALL stop only on `daemon stop`, SIGTERM/SIGINT, or fatal error. Without `--service`, existing idle/owner-follow exit behavior SHALL be unchanged.

#### Scenario: Service daemon survives an idle night

- **WHEN** the daemon runs with `--service` and no client connects for 8 hours
- **THEN** the daemon is still running

#### Scenario: Non-service daemon behavior unchanged

- **WHEN** the daemon runs without `--service` under the existing unowned or `--spawned-by` modes
- **THEN** idle timeout and client-bound exit behave exactly as before

### Requirement: Keep the machine awake while a run is in progress

While at least one session run is active, the daemon SHALL hold a power assertion that prevents idle system sleep (macOS: `caffeinate -dims -w <pid>`; Linux: `systemd-inhibit --what=sleep --mode=block`), acquired on the 0→1 transition and released on 1→0. Closing the lid MAY still sleep the machine. If the platform helper is unavailable the daemon SHALL log a warning and continue without the assertion.

#### Scenario: Assertion held during a run

- **WHEN** a run starts and the daemon has no other active runs
- **THEN** a power-assertion child process is spawned
- **AND** it is terminated when the last active run finishes

#### Scenario: Missing helper does not fail runs

- **WHEN** `caffeinate` / `systemd-inhibit` is not on `PATH`
- **THEN** the daemon logs a warning and runs proceed normally

### Requirement: Sleep interruption is classified

When a streaming turn is interrupted because the machine slept (detected by a wall-clock jump exceeding 2× the heartbeat interval during an open request, or by a connection reset immediately after such a jump), the daemon SHALL end the turn with a `turn_error` whose payload carries `kind: "sleep_interrupted"`; other errors SHALL NOT carry this kind.

#### Scenario: Sleep during streaming

- **WHEN** the machine sleeps for minutes while a turn is streaming and wakes
- **THEN** the turn ends with `turn_error` and `kind == "sleep_interrupted"`

#### Scenario: Ordinary network error is not misclassified

- **WHEN** the provider returns a 500 during streaming with no wall-clock jump
- **THEN** `turn_error` carries no `sleep_interrupted` kind

### Requirement: Discovery heartbeat self-heals after wake

Before writing a heartbeat, the daemon SHALL compare the wall clock with the previous heartbeat timestamp; if the gap exceeds 2× the heartbeat interval it SHALL immediately rewrite the discovery file with a fresh `heartbeat_at`, so UI clients validating liveness right after wake do not reject a stale heartbeat.

#### Scenario: Wake refreshes heartbeat

- **WHEN** the machine wakes after 30 minutes and the heartbeat task next ticks
- **THEN** the discovery file is rewritten with a current `heartbeat_at`
- **AND** a TUI started immediately after connects to the existing daemon
