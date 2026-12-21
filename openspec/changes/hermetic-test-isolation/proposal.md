# Proposal: hermetic-test-isolation

## Why

测试进程与开发者真实的 `~/.wgenty-code/` 之间没有系统性隔离：`DaemonState::new` 的 56 个测试调用点全部经由 `load_default` 读写真实的 `projects.json` / `permission-modes.json`，config 测试依赖进程级 `WGENTY_HOME` 环境变量（64 个测试仅 18 个 `#[serial]`，非 panic-safe）。任何并行测试、漏标 serial 的测试、或 panic 中断都会覆盖开发者真实配置或产生环境依赖的 flake。已发生过真实事故（`global_event_test_state` 读取真实 projects.json 导致断言环境依赖并超时）。

## What Changes

- 新增测试专用的路径注入机制：`AppState`/`DaemonState` 构造链支持注入 `config_dir`/`data_dir`（默认仍解析 `utils::home_dir()`，生产行为不变），`projects.json`、`permission-modes.json`、memory 路由等派生路径全部从注入点取
- `DaemonState::new` 的全部 56 个测试调用点迁移到注入构造器，删除 `global_event_test_state` 中"构造后替换 ProjectRegistry"的补丁模式
- `src/config/tests.rs` 补齐所有触碰 `WGENTY_HOME` / `Settings::set` / `Settings::save` 的测试的 `#[serial_test::serial]`，并将 set/remove 环境变量改为 RAII guard（panic-safe）
- 保持 `WGENTY_HOME` 语义与生产写入路径完全不变（`wgenty-code config set` 仍写真实目录）

## Capabilities

### New Capabilities

- `hermetic-test-isolation`: daemon 构造链的路径注入与配置测试的进程级环境隔离

### Modified Capabilities

- 无（不改变任何既有能力的外部行为）
