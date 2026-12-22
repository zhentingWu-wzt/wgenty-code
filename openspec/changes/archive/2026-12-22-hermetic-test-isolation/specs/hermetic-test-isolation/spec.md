# Spec Delta: hermetic-test-isolation

## Purpose

为 daemon 构造链提供可注入的路径解析（测试与真实 `~/.wgenty-code/` 完全隔离），并为配置测试提供进程级环境隔离的标准化守卫，使测试永不触碰开发者真实配置且并行安全。

## ADDED Requirements

### Requirement: 构造链路径注入

`AppState` SHALL 支持注入 `AppPaths`； 必须支持注入 `AppPaths`（含 `config_dir`），daemon 构造链中所有用户级持久状态路径（projects.json、permission-modes.json、global memory、daemon.token、daemon.json、sessions fallback）必须派生自注入的 `AppPaths`，而非直接读取 `WGENTY_HOME` 或 `utils::config_dir()`。生产默认（`AppState::new`）行为与现状完全一致。

#### Scenario: 测试构造 daemon 不触碰真实配置目录
- **WHEN** 以 `AppState::with_paths(settings, tempdir_paths)` 构造 `DaemonState`
- **THEN** `projects` 注册表持久化文件、`PermissionModeStore` 持久化文件均位于 tempdir 之下；真实 `~/.wgenty-code/` 无任何新建或修改文件

#### Scenario: 生产构造行为不变
- **WHEN** 以 `AppState::new(settings)` 构造（未设 `WGENTY_HOME`）
- **THEN** 全部派生路径与改动前的 `utils::home_dir()` 解析结果一致

### Requirement: config 测试环境隔离守卫

所有触碰 SHALL 标记 serial；所有触碰 `WGENTY_HOME`、`Settings::set` 或 `Settings::save` 的测试必须标记 `#[serial_test::serial]`，且环境变量的设置/恢复必须通过 panic-safe 的 RAII guard（Drop 时恢复先前值）完成。

#### Scenario: 测试 panic 不泄漏环境变量
- **WHEN** 一个设置了 `WGENTY_HOME` 的测试在断言处 panic
- **THEN** guard Drop 恢复先前值，同进程后续测试不受污染

#### Scenario: 并行测试不竞态
- **WHEN** `cargo test` 以默认并行度运行，任一测试调用 `Settings::set`/`save`
- **THEN** 该测试持有 serial 锁，同进程内其他触碰全局环境的测试不与其并发执行

### Requirement: 全量测试对真实配置只读隔离

全量测试 MUST 保证：在存在真实 `~/.wgenty-code/settings.json` 的开发机上运行全量 `cargo test`，测试前后该文件及 `projects.json`、`permission-modes.json` 必须 byte 级不变（无新建、无修改）。

#### Scenario: 全量测试后真实配置 byte 级不变
- **WHEN** 记录真实配置文件的 hash 后运行全量 `cargo test`，再对比 hash
- **THEN** settings.json、projects.json、permission-modes.json 的 hash 全部一致

### Requirement: settings 写入兜底拒绝（机制性防线）

测试编译产物 MUST 实现真实路径判定拦截：在测试编译产物（`#[cfg(test)]`）中，`Settings::save` 必须在创建目标目录前校验目标路径——若目标路径等于绕过 `WGENTY_HOME` 的默认解析路径（`dirs::home_dir()/.wgenty-code/settings.json`）且该文件已存在，写入必须被拒绝并 panic（信息含目标路径）。该兜底独立于路径注入纪律生效——任何遗漏迁移的调用点、未来新增的绕过注入的代码，在测试中写入真实配置时都会直接失败；`WGENTY_HOME` 已设置（指向任意测试目录）时解析路径偏离默认路径，天然放行。生产编译产物（`#[cfg(not(test))]`）不含此检查，行为零变化。

#### Scenario: 未隔离调用点被兜底拦截
- **WHEN** 测试进程未设置 `WGENTY_HOME`，任一代码路径触发 `Settings::save`，且默认解析路径上的 `settings.json` 已存在
- **THEN** 写入被拒绝、测试 panic，panic 信息包含被拒绝的目标路径；真实 settings.json 未被修改

#### Scenario: 测试目标目录正常写入
- **WHEN** 测试通过 RAII guard 设置 `WGENTY_HOME` 指向 tempdir 后触发 `Settings::save`（含同一 tempdir 内的重复写入）
- **THEN** 写入正常完成，解析路径偏离默认路径，不触发拦截

#### Scenario: 生产路径不受兜底影响
- **WHEN** 生产二进制执行 `wgenty-code config set ...`（`#[cfg(not(test))]`）
- **THEN** 写入行为与改动前完全一致，无拦截检查开销
